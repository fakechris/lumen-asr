//! `eval` — the audio side of the `lumen-eval` quality harness (INV-1805).
//!
//! Subcommands:
//! - `eval synth` — synthesize the corpus clips locally with macOS `say`
//!   (license-safe: nothing but text ships in the repo, audio is generated
//!   on your machine);
//! - `eval asr` — transcribe the clips with a local engine, print a JSON
//!   report, and gate it against `crates/lumen-eval/data/baselines.json`
//!   (or `--baseline <file>`); exit code 1 on a gated breach;
//! - `eval corrector` — run the text-only corrector cases through the
//!   dictation cleanup exactly as the app builds it (prompt, dictionary,
//!   post-processing) and report which expectations hold. Report-only
//!   until baselines exist; exit code 1 when no case got a model answer;
//! - `eval selftest` — validate the corpus/baselines and prove the gate
//!   catches an injected cleanup regression and a diarization speaker
//!   collapse (no audio, no models — what CI runs).
//!
//! Typical local loop:
//! ```text
//! lumen-asr-desktop eval synth --out-dir eval-clips
//! lumen-asr-desktop eval asr --engine qwen --clips-dir eval-clips \
//!   --record-baseline baselines.local.json   # first run
//! lumen-asr-desktop eval asr --engine qwen --clips-dir eval-clips  # gate
//! lumen-asr-desktop eval corrector                           # cleanup only
//! ```

use std::path::{Path, PathBuf};
use std::time::Instant;

use lumen_dictionary::DictionaryEntry;
use lumen_eval::corpus::EvalSet;
use lumen_eval::corrector::{
    corrector_checks, CorrectorCaseOutcome, CorrectorCases, CorrectorReport,
};
use lumen_eval::report::{compare_with_baselines, Baselines, EvalReport, Hypothesis};
use lumen_eval::{Corpus, BASELINES_JSON};
use lumen_prompts::IntentSpec;

use crate::config::{AppConfig, CorrectorConfig};
use crate::corrector_svc::{
    effective_base_url, effective_model, run_correct_with_intent_and_context,
};
use crate::headless::{build_engine, EngineChoice};

const USAGE: &str = "eval <synth|asr|corrector|selftest> [options]
  synth      --out-dir <dir> [--voice-zh <name>] [--voice-en <name>]
  asr        --engine <sensevoice|qwen|whisper|mlx-whisper> [--clips-dir <dir>]
             [--set <name>]... [--lang <hint>] [--baseline <file>]
             [--out <report.json>] [--record-baseline <file>]
  corrector  [--provider <id>] [--model <id>] [--base-url <url>]
             [--cleanup <light|medium|strong>] [--cases <file>]
             [--set <name>]... [--case <id>]... [--repeat <n>] [--out <report.json>]
             local Ollama by default; --provider uses that provider's own
             address and model, and a key for it from LUMEN_EVAL_CORRECTOR_API_KEY
  selftest";

/// The only key `eval corrector` may send. The app's own key
/// (`LUMEN_CORRECTOR_API_KEY`) is never read: a run takes its destination
/// from the command line, and a key meant for the configured one must not
/// follow it there.
const EVAL_KEY_ENV: &str = "LUMEN_EVAL_CORRECTOR_API_KEY";

pub fn run_eval(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("synth") => run_synth(&args[1..]),
        Some("asr") => run_asr(&args[1..]),
        Some("corrector") => run_corrector(&args[1..]),
        Some("selftest") => run_selftest(),
        _ => {
            eprintln!("eval: expected a subcommand\n{USAGE}");
            2
        }
    }
}

fn flag_value(args: &[String], flag: &str) -> Option<String> {
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        if a == flag {
            return iter.next().cloned();
        }
    }
    None
}

fn flag_set_values(args: &[String], flag: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        if a == flag {
            if let Some(v) = iter.next() {
                out.push(v.clone());
            }
        }
    }
    out
}

fn run_selftest() -> i32 {
    match lumen_eval::selftest::run() {
        Ok(performed) => {
            for line in performed {
                println!("eval selftest: {line}");
            }
            0
        }
        Err(error) => {
            eprintln!("eval selftest: FAILED — {error}");
            1
        }
    }
}

// --- synth -----------------------------------------------------------------

fn run_synth(args: &[String]) -> i32 {
    if !cfg!(target_os = "macos") {
        eprintln!("eval synth: needs macOS `say`; synthesize clips on a Mac");
        return 2;
    }
    let out_dir =
        PathBuf::from(flag_value(args, "--out-dir").unwrap_or_else(|| "eval-clips".into()));
    let voice_zh = flag_value(args, "--voice-zh").unwrap_or_else(|| "Tingting".into());
    let voice_en = flag_value(args, "--voice-en").unwrap_or_else(|| "Samantha".into());
    let corpus = match Corpus::embedded() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("eval synth: {e}");
            return 2;
        }
    };
    if let Err(e) = std::fs::create_dir_all(&out_dir) {
        eprintln!("eval synth: cannot create {}: {e}", out_dir.display());
        return 2;
    }

    let mut ok = 0;
    for clip in corpus.base_clips() {
        let (text, _) = match corpus.resolved_text(clip) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("eval synth: {e}");
                return 2;
            }
        };
        let voice = if clip.lang == "en" {
            &voice_en
        } else {
            &voice_zh
        };
        let path = out_dir.join(format!("{}.wav", clip.id));
        let status = std::process::Command::new("say")
            .arg("-v")
            .arg(voice)
            .arg("-o")
            .arg(&path)
            .arg("--data-format=LEI16@16000")
            .arg(&text)
            .status();
        match status {
            Ok(s) if s.success() => {
                ok += 1;
                println!("eval synth: {} (voice {voice})", path.display());
            }
            _ => {
                eprintln!(
                    "eval synth: `say` failed for {} with voice {voice} — list voices with `say -v ?`",
                    clip.id
                );
                return 1;
            }
        }
    }

    // Long clips: concatenate the source wavs with the configured gap of
    // silence, matching how the corpus expects them joined.
    for clip in corpus
        .clips
        .iter()
        .filter(|c| !c.source_clip_ids.is_empty())
    {
        let gap = clip.gap_seconds.unwrap_or(0.8);
        let mut samples: Vec<f32> = Vec::new();
        let silence = (gap * 16_000.0).round() as usize;
        for (index, source_id) in clip.source_clip_ids.iter().enumerate() {
            if index > 0 {
                samples.extend(std::iter::repeat_n(0.0, silence));
            }
            let path = out_dir.join(format!("{source_id}.wav"));
            match read_wav_mono_16k(&path) {
                Ok(s) => samples.extend(s),
                Err(e) => {
                    eprintln!("eval synth: {e}");
                    return 1;
                }
            }
        }
        let path = out_dir.join(format!("{}.wav", clip.id));
        let bytes = lumen_asr::pcm_to_wav_bytes(&samples, 16_000);
        if let Err(e) = std::fs::write(&path, bytes) {
            eprintln!("eval synth: cannot write {}: {e}", path.display());
            return 1;
        }
        println!(
            "eval synth: {} ({} sources, {gap}s gaps)",
            path.display(),
            clip.source_clip_ids.len()
        );
        ok += 1;
    }

    println!(
        "eval synth: {ok} clips under {} — run `eval asr` next",
        out_dir.display()
    );
    0
}

/// Read a 16-bit PCM mono WAV at any sample rate, resampled to 16 kHz.
/// Only the format `eval synth` writes; anything else is an error.
fn read_wav_mono_16k(path: &Path) -> Result<Vec<f32>, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(format!("{}: not a RIFF/WAVE file", path.display()));
    }
    let mut format: Option<(u16, u16, u32)> = None; // (channels, bits, sample_rate)
    let mut data: Option<(usize, usize)> = None; // (offset, len)
    let mut pos = 12;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        let body = pos + 8;
        match id {
            b"fmt " if size >= 16 => {
                let audio_format = u16::from_le_bytes([bytes[body], bytes[body + 1]]);
                let channels = u16::from_le_bytes([bytes[body + 2], bytes[body + 3]]);
                let rate = u32::from_le_bytes([
                    bytes[body + 4],
                    bytes[body + 5],
                    bytes[body + 6],
                    bytes[body + 7],
                ]);
                let bits = u16::from_le_bytes([bytes[body + 14], bytes[body + 15]]);
                if audio_format != 1 {
                    return Err(format!(
                        "{}: not PCM (format {audio_format})",
                        path.display()
                    ));
                }
                format = Some((channels, bits, rate));
            }
            b"data" => data = Some((body, size.min(bytes.len() - body))),
            _ => {}
        }
        pos = body + size + (size & 1);
    }
    let (channels, bits, rate) =
        format.ok_or_else(|| format!("{}: missing fmt chunk", path.display()))?;
    let (offset, len) = data.ok_or_else(|| format!("{}: missing data chunk", path.display()))?;
    if bits != 16 || channels != 1 {
        return Err(format!(
            "{}: expected 16-bit mono, found {bits}-bit {channels}ch",
            path.display()
        ));
    }
    let mut samples = Vec::with_capacity(len / 2);
    for chunk in bytes[offset..offset + len].chunks_exact(2) {
        let v = i16::from_le_bytes([chunk[0], chunk[1]]);
        samples.push(v as f32 / 32_768.0);
    }
    if rate == 16_000 {
        Ok(samples)
    } else {
        Ok(lumen_asr::resample_linear(&samples, rate, 16_000))
    }
}

// --- asr -------------------------------------------------------------------

fn run_asr(args: &[String]) -> i32 {
    let engine_flag = match flag_value(args, "--engine") {
        Some(v) => v,
        None => {
            eprintln!("eval asr: --engine is required\n{USAGE}");
            return 2;
        }
    };
    let choice = match EngineChoice::parse(&engine_flag) {
        Some(c) => c,
        None => {
            eprintln!("eval asr: unknown engine `{engine_flag}`\n{USAGE}");
            return 2;
        }
    };
    let clips_dir =
        PathBuf::from(flag_value(args, "--clips-dir").unwrap_or_else(|| "eval-clips".into()));
    let set_filters = flag_set_values(args, "--set");
    let mut sets: Option<Vec<EvalSet>> = None;
    for value in &set_filters {
        match EvalSet::parse(value) {
            Some(s) => {
                sets.get_or_insert_with(Vec::new).push(s);
            }
            None => {
                eprintln!("eval asr: unknown set `{value}` (zh-filler|zh-plain|en|mix|dict|long)");
                return 2;
            }
        }
    }
    let lang = flag_value(args, "--lang");
    let record_baseline = flag_value(args, "--record-baseline");

    let corpus = match Corpus::embedded() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("eval asr: {e}");
            return 2;
        }
    };

    // Every filtered clip needs its wav present.
    let selected: Vec<_> = corpus
        .clips
        .iter()
        .filter(|c| sets.as_ref().map(|s| s.contains(&c.set)).unwrap_or(true))
        .collect();
    if selected.is_empty() {
        eprintln!("eval asr: no clips selected");
        return 2;
    }
    let missing: Vec<String> = selected
        .iter()
        .map(|c| clips_dir.join(format!("{}.wav", c.id)))
        .filter(|p| !p.is_file())
        .map(|p| p.display().to_string())
        .collect();
    if !missing.is_empty() {
        eprintln!(
            "eval asr: {} clips missing under {} — run `eval synth` first: {}",
            missing.len(),
            clips_dir.display(),
            missing.join(", ")
        );
        return 2;
    }

    // No forced language: engines auto-detect unless --lang is given
    // (SenseVoice auto mode covers the mixed-script corpus).
    let engine = match build_engine(
        choice,
        lang.as_deref(),
        "mlx-community/whisper-large-v3-turbo",
    ) {
        Ok(e) => e,
        Err(error) => {
            eprintln!("eval asr: {error}");
            return 2;
        }
    };

    // Report only on the selected clips: a `--set` filter scopes the run.
    let mut corpus = corpus;
    corpus
        .clips
        .retain(|c| sets.as_ref().map(|s| s.contains(&c.set)).unwrap_or(true));

    let engine_errors = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let engine_label = choice.as_str().to_string();
    let report = EvalReport::run(&engine_label, &corpus, |clip, _text| {
        let path = clips_dir.join(format!("{}.wav", clip.id));
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("eval asr: {}: {e}", path.display());
                engine_errors.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return Hypothesis::text(String::new());
            }
        };
        let locale = match clip.lang.as_str() {
            "en" => "en-US",
            _ => "zh-CN",
        };
        match tauri::async_runtime::block_on(engine.transcribe_wav(&bytes, locale)) {
            Ok(result) => Hypothesis::text(result.text),
            Err(error) => {
                eprintln!("eval asr: {}: engine error: {error}", clip.id);
                engine_errors.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Hypothesis::text(String::new())
            }
        }
    });
    let mut report = match report {
        Ok(r) => r,
        Err(e) => {
            eprintln!("eval asr: {e}");
            return 2;
        }
    };

    if let Some(record_path) = record_baseline {
        let recorded = Baselines::from_report(&report, true);
        let payload = serde_json::to_string_pretty(&recorded).unwrap_or_default();
        if let Err(e) = std::fs::write(&record_path, payload) {
            eprintln!("eval asr: cannot write {record_path}: {e}");
            return 2;
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_default()
        );
        println!("eval asr: baselines recorded to {record_path} — review, then paste into crates/lumen-eval/data/baselines.json");
        return 0;
    }

    let baselines = match flag_value(args, "--baseline") {
        Some(path) => match Baselines::from_file(Path::new(&path)) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("eval asr: {e}");
                return 2;
            }
        },
        None => match serde_json::from_str::<Baselines>(BASELINES_JSON) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("eval asr: embedded baselines invalid: {e}");
                return 2;
            }
        },
    };
    let mut verdict = compare_with_baselines(&report, &baselines);
    // Transcription failures fail the run even when the numbers pass.
    let errors = engine_errors.load(std::sync::atomic::Ordering::Relaxed);
    if errors > 0 {
        verdict.pass = false;
        verdict
            .breaches
            .push(format!("{errors} clip transcription error(s)"));
    }
    // --out reports carry the evaluated mode, written after the verdict.
    report.mode = verdict.mode;
    if let Some(out) = flag_value(args, "--out") {
        let payload = serde_json::to_string_pretty(&report).unwrap_or_default();
        if let Err(e) = std::fs::write(&out, payload) {
            eprintln!("eval asr: cannot write {out}: {e}");
            return 2;
        }
    }
    let payload = serde_json::json!({
        "report": report,
        "verdict": verdict,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&payload).unwrap_or_default()
    );
    if verdict.pass {
        eprintln!("eval asr: gate passed ({})", verdict.mode.label());
        0
    } else {
        eprintln!("eval asr: gate FAILED");
        for breach in &verdict.breaches {
            eprintln!("eval asr: breach: {breach}");
        }
        1
    }
}

// --- corrector -------------------------------------------------------------

/// The corrector settings `eval corrector` runs with: the defaults with no
/// key in them, changed by the flags.
///
/// A provider named with `--provider` brings its own address and model, so
/// the ones the defaults hold — which belong to the default provider — are
/// dropped unless `--base-url` / `--model` give others. `eval_key` goes in
/// only for a provider named on the command line that asks for one: the
/// command line is what chooses the destination, so a key must not arrive
/// with anything else.
fn corrector_config(args: &[String], eval_key: &str) -> CorrectorConfig {
    let mut cfg = CorrectorConfig::default();
    cfg.api_key.clear();
    cfg.api_key_profile.clear();
    let provider = flag_value(args, "--provider");
    if let Some(provider) = &provider {
        cfg.provider = provider.clone();
        cfg.base_url.clear();
        cfg.model.clear();
    }
    if let Some(model) = flag_value(args, "--model") {
        cfg.model = model;
    }
    if let Some(base_url) = flag_value(args, "--base-url") {
        cfg.base_url = base_url;
    }
    let asks_for_key = provider.is_some_and(|provider| {
        crate::provider_presets::llm_preset_by_id(&provider)
            .is_none_or(|preset| preset.needs_api_key)
    });
    if asks_for_key && !eval_key.trim().is_empty() {
        cfg.api_key = eval_key.to_string();
        // Marked as the active profile's, which is what lets it be sent.
        cfg.api_key_profile = cfg.active_profile_id.clone();
    }
    cfg
}

/// Run the text-only corrector cases through the dictation cleanup the app
/// itself runs: same prompt builder, dictionary selection, request and
/// output checks. No audio and no recognizer are involved.
fn run_corrector(args: &[String]) -> i32 {
    let loaded = match flag_value(args, "--cases") {
        Some(path) => CorrectorCases::from_file(Path::new(&path)),
        None => CorrectorCases::embedded(),
    };
    let mut cases = match loaded {
        Ok(c) => c,
        Err(e) => {
            eprintln!("eval corrector: {e}");
            return 2;
        }
    };
    let sets = flag_set_values(args, "--set");
    let only = flag_set_values(args, "--case");
    for name in &sets {
        if !cases.cases.iter().any(|case| &case.set == name) {
            eprintln!("eval corrector: no case in set `{name}`\n{USAGE}");
            return 2;
        }
    }
    for id in &only {
        if cases.case(id).is_none() {
            eprintln!("eval corrector: no case `{id}`\n{USAGE}");
            return 2;
        }
    }
    if !only.is_empty() {
        cases.cases.retain(|case| only.contains(&case.id));
    } else if !sets.is_empty() {
        cases.cases.retain(|case| sets.contains(&case.set));
    }
    if cases.cases.is_empty() {
        eprintln!("eval corrector: no cases selected");
        return 2;
    }
    let repeat: usize = flag_value(args, "--repeat")
        .and_then(|value| value.parse().ok())
        .filter(|count| *count > 0)
        .unwrap_or(1);

    // The defaults, not the user's settings or keychain.
    let mut app = AppConfig {
        corrector: corrector_config(args, &std::env::var(EVAL_KEY_ENV).unwrap_or_default()),
        ..AppConfig::default()
    };
    if let Some(level) = flag_value(args, "--cleanup") {
        match lumen_prompts::CleanupLevel::parse(&level) {
            Some(parsed) if parsed.uses_model() => {
                app.output.cleanup = level.clone();
                app.output.qwen_cleanup = level;
            }
            _ => {
                eprintln!("eval corrector: cleanup must be light, medium or strong\n{USAGE}");
                return 2;
            }
        }
    }
    // Where the requests go is settled here, and reported, rather than left
    // to every case to fail the same way.
    let endpoint = match effective_base_url(&app.corrector) {
        Ok(endpoint) => endpoint,
        Err(e) => {
            eprintln!("eval corrector: {e}\n{USAGE}");
            return 2;
        }
    };
    let level = lumen_prompts::effective_cleanup(&app.corrector_prompt_input(IntentSpec::Default));
    let mut report = CorrectorReport {
        engine: format!(
            "{}:{}",
            app.corrector.provider,
            effective_model(&app.corrector)
        ),
        endpoint,
        cleanup: level.as_str().to_string(),
        temperature: Some(level.temperature() as f64),
        cases: Vec::new(),
    };
    eprintln!(
        "eval corrector: {} case(s) x{repeat} on {} at {} (cleanup {}, temperature {})",
        cases.cases.len(),
        report.engine,
        report.endpoint,
        report.cleanup,
        report.temperature.unwrap_or_default()
    );

    for case in &cases.cases {
        let intent = match &case.translate {
            Some(target) => IntentSpec::Translate {
                target_language: target.clone(),
                style: None,
            },
            None => IntentSpec::Default,
        };
        let entries: Vec<DictionaryEntry> = case
            .terms
            .iter()
            .map(|term| DictionaryEntry::term(term.clone()))
            .chain(
                case.replacements
                    .iter()
                    .map(|(from, to)| DictionaryEntry::replacement(from.clone(), to.clone())),
            )
            .collect();
        for _ in 0..repeat {
            let started = Instant::now();
            let outcome = tauri::async_runtime::block_on(run_correct_with_intent_and_context(
                &app,
                &case.input,
                &entries,
                intent.clone(),
                None,
            ));
            let result = outcome.result;
            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            let output = result.text.trim().to_string();
            let failures = corrector_checks(case, &output);
            let status = if result.model_applied && failures.is_empty() {
                "ok"
            } else {
                "FAIL"
            };
            let fallback = result
                .fallback_reason
                .as_ref()
                .map(|reason| format!(" [fallback: {}]", reason.as_str()))
                .unwrap_or_default();
            let warned = outcome
                .warnings
                .iter()
                .map(|warning| format!(" [warning: {}]", warning.as_str()))
                .collect::<Vec<_>>()
                .join("");
            eprintln!(
                "  {status:<4} {} ({elapsed_ms:.0} ms){fallback}{warned}",
                case.id
            );
            report.cases.push(CorrectorCaseOutcome {
                id: case.id.clone(),
                set: case.set.clone(),
                input: case.input.clone(),
                output,
                model_applied: result.model_applied,
                answer_refused: result
                    .fallback_reason
                    .is_some_and(|reason| reason.refused_output()),
                fallback_reason: result
                    .fallback_reason
                    .map(|reason| reason.as_str().to_string()),
                warnings: outcome
                    .warnings
                    .iter()
                    .map(|warning| warning.as_str().to_string())
                    .collect(),
                elapsed_ms,
                failures,
            });
        }
    }

    let sets = report.per_set();
    for set in &sets {
        eprintln!(
            "  {:<12} {}/{} passed, {} fallback",
            set.set, set.passed, set.total, set.fallbacks
        );
    }
    let mut timings: Vec<f64> = report
        .cases
        .iter()
        .filter(|case| case.model_applied)
        .map(|case| case.elapsed_ms)
        .collect();
    timings.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median_ms = timings.get(timings.len() / 2).copied().unwrap_or(0.0);
    eprintln!(
        "eval corrector: {}/{} passed, {} fallback(s), median {median_ms:.0} ms",
        report.passed(),
        report.cases.len(),
        report.fallbacks()
    );

    let payload = serde_json::json!({ "report": report, "sets": sets });
    let json = serde_json::to_string_pretty(&payload).unwrap_or_default();
    if let Some(out) = flag_value(args, "--out") {
        if let Err(e) = std::fs::write(&out, &json) {
            eprintln!("eval corrector: cannot write {out}: {e}");
            return 2;
        }
    }
    println!("{json}");
    if report.model_unreachable() {
        eprintln!("eval corrector: no case got a model answer — is the corrector running?");
        return 1;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn a_key_goes_only_to_the_provider_it_was_named_for() {
        // Nothing named: the local defaults, and no key however the
        // environment is set — the app's own key is never picked up.
        let cfg = corrector_config(&flags(&[]), "sk-eval");
        assert_eq!(cfg.provider, "ollama");
        assert_eq!(cfg.base_url, "http://127.0.0.1:11434/v1");
        assert!(!cfg.has_api_key());

        // A cloud provider gets the key, and its own address and model.
        let cfg = corrector_config(&flags(&["--provider", "deepseek"]), "sk-eval");
        assert_eq!(
            effective_base_url(&cfg).unwrap(),
            "https://api.deepseek.com/v1"
        );
        assert_eq!(effective_model(&cfg), "deepseek-chat");
        assert_eq!(cfg.effective_api_key(), "sk-eval");

        // Given an address and a model, those are used.
        let cfg = corrector_config(
            &flags(&[
                "--provider",
                "deepseek",
                "--base-url",
                "http://127.0.0.1:9/v1",
                "--model",
                "deepseek-v4-flash",
            ]),
            "sk-eval",
        );
        assert_eq!(cfg.base_url, "http://127.0.0.1:9/v1");
        assert_eq!(cfg.model, "deepseek-v4-flash");

        // No key offered is a run that will show its 401s, not a borrowed key.
        assert!(!corrector_config(&flags(&["--provider", "deepseek"]), "").has_api_key());
        // A local provider asks for no key and gets none.
        assert!(!corrector_config(&flags(&["--provider", "ollama"]), "sk-eval").has_api_key());
    }
}
