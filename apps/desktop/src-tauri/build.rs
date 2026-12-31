fn main() {
    emit_build_info();
    generate_windows_icon();

    tauri_build::build()
}

/// Embed a visible build identity (git short sha + build time) so a running
/// build can be traced back to the exact source it came from. Degrades
/// gracefully when git is unavailable (packaging, CI without a checkout).
fn emit_build_info() {
    use std::path::Path;

    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
    println!("cargo:rerun-if-env-changed=LUMEN_OFFICIAL_BUILD");
    println!("cargo:rerun-if-env-changed=TAURI_CLI_VERBOSITY");
    println!("cargo:rerun-if-env-changed=TAURI_CONFIG");
    println!("cargo:rerun-if-changed=tauri.conf.json");
    println!("cargo:rerun-if-changed=src");
    let version = desktop_version();
    println!("cargo:rustc-env=LUMEN_DESKTOP_VERSION={version}");

    // Re-run whenever the checkout moves (commit, checkout, reset) so the
    // embedded sha never goes stale on incremental dev builds. A commit updates
    // the current branch's ref file, not `HEAD`, so we must track that ref too;
    // refs may also be packed into `packed-refs`. `git rev-parse --git-path`
    // resolves each against the right location, including linked worktrees
    // (HEAD is per-worktree; branch refs / packed-refs live in the common dir).
    let mut watch = vec![
        git_path("HEAD"),
        git_path("packed-refs"),
        git_path("refs/tags"),
    ];
    if let Some(branch_ref) = git_output(&["symbolic-ref", "-q", "HEAD"]) {
        // e.g. refs/heads/feat/build-info — the loose file bumped on commit.
        watch.push(git_path(&branch_ref));
    }
    for path in watch.into_iter().flatten() {
        if Path::new(&path).exists() {
            println!("cargo:rerun-if-changed={path}");
        }
    }

    let sha =
        git_output(&["rev-parse", "--short", "HEAD"]).unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=LUMEN_GIT_SHA={sha}");

    println!("cargo:rustc-env=LUMEN_BUILD_TIME={}", build_timestamp());
}

// The Tauri CLI sets TAURI_CLI_VERBOSITY even without an explicit --config.
// In that case the bundle uses tauri.conf.json. Release packaging writes the
// version there before invoking the CLI. Only plain Cargo builds infer a tag.
fn desktop_version() -> String {
    if let Ok(overrides) = std::env::var("TAURI_CONFIG") {
        let config: serde_json::Value =
            serde_json::from_str(&overrides).expect("invalid TAURI_CONFIG");
        if let Some(version) = config["version"].as_str() {
            return version.to_owned();
        }
    } else if std::env::var_os("TAURI_CLI_VERBOSITY").is_none()
        && std::env::var_os("LUMEN_OFFICIAL_BUILD").is_none()
    {
        if let Some(version) = local_version() {
            return version;
        }
    }
    let config: serde_json::Value = serde_json::from_str(include_str!("tauri.conf.json"))
        .expect("invalid desktop configuration");
    config["version"]
        .as_str()
        .expect("missing desktop version")
        .to_owned()
}

fn local_version() -> Option<String> {
    // Git globs also match suffixes like "rc1" and extra version components.
    // Give describe only validated tag names so it can find a stable ancestor.
    let tags = git_output(&["tag", "--list", "v[0-9]*.[0-9]*.[0-9]*"])?;
    let mut args = vec!["describe", "--tags", "--abbrev=0"];
    for tag in tags.lines().filter(|tag| stable_version(tag).is_some()) {
        args.extend(["--match", tag]);
    }
    if args.len() == 3 {
        return None;
    }
    git_output(&args)?.strip_prefix('v').map(str::to_owned)
}

fn stable_version(tag: &str) -> Option<&str> {
    let version = tag.strip_prefix('v')?;
    let mut parts = version.split('.');
    for _ in 0..3 {
        let part = parts.next()?;
        if part.is_empty()
            || (part.len() > 1 && part.starts_with('0'))
            || !part.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
    }
    parts.next().is_none().then_some(version)
}

/// Resolve `name` (e.g. `HEAD`, `packed-refs`, `refs/heads/x`) to its on-disk
/// path via `git rev-parse --git-path`, relative to the crate root (the build
/// script's working dir), or `None` when git is unavailable.
fn git_path(name: &str) -> Option<String> {
    git_output(&["rev-parse", "--git-path", name])
}

/// Run `git <args>` and return trimmed non-empty stdout, or `None` if git is
/// missing or the command fails (e.g. not a git checkout).
fn git_output(args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?.trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// UTC build timestamp. Honors `SOURCE_DATE_EPOCH` for reproducible builds,
/// otherwise uses wall-clock time at compile.
fn build_timestamp() -> String {
    let dt = std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .and_then(|secs| chrono::DateTime::from_timestamp(secs, 0))
        .unwrap_or_else(chrono::Utc::now);
    dt.format("%Y-%m-%d %H:%M UTC").to_string()
}

fn generate_windows_icon() {
    use std::fs::File;
    use std::path::Path;

    let output = Path::new("icons/icon.ico");
    if output.exists() {
        return;
    }

    let mut icon = ico::IconDir::new(ico::ResourceType::Icon);
    for source in ["icons/32x32.png", "icons/128x128.png"] {
        let image = ico::IconImage::read_png(File::open(source).unwrap_or_else(|error| {
            panic!("failed to open Windows icon source {source}: {error}")
        }))
        .unwrap_or_else(|error| panic!("failed to decode Windows icon source {source}: {error}"));
        icon.add_entry(
            ico::IconDirEntry::encode(&image)
                .unwrap_or_else(|error| panic!("failed to encode {source} into ICO: {error}")),
        );
    }

    icon.write(
        File::create(output)
            .unwrap_or_else(|error| panic!("failed to create {}: {error}", output.display())),
    )
    .unwrap_or_else(|error| panic!("failed to write {}: {error}", output.display()));
}
