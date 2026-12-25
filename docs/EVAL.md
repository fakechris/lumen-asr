# ASR 质量回归评测（`lumen-eval`）

一套固定的评测语料 + 归一化错误率 + 基线门禁，让听写引擎与清理规则的质量变化可测、可比、可拦截（INV-1805）。设计参考业界「合成 clip 集 + 指标门禁」的做法：**仓库只入库文本语料，音频在你本机合成**（macOS `say`，license 安全），模型用你已安装的本地引擎。

## 组成

| 位置 | 职责 |
|---|---|
| `crates/lumen-eval` | 纯指标库：归一化（全半角/大小写/中文数字→阿拉伯/英文数词/标点与语气词免计）、CER/WER（中文按字、英文按词、混合双语）、词条命中、清理检查（语气词残留/丢句/凭空发明/语言漂移）、说话人数守卫（防日记单说话人塌缩）、基线比对；纠正层的文本用例与检查 |
| `crates/lumen-eval/data/asr-corpus.json` | 23 段语料：zh-filler(5) / zh-plain(3) / en(4) / mix(4) / dict(5) / long(2，由源 clip 以 0.8s 静音拼接) |
| `crates/lumen-eval/data/corrector-cases.json` | 46 条纯文本用例：zh-filler(5) / zh-plain(3) / en(4) / mix(5) / dict(5) / number(7) / spacing(4) / instruction(4) / control(4) / long(1) / translate(4)。给听写整理和翻译打分，不需要音频 |
| `crates/lumen-eval/data/baselines.json` | 各引擎门禁阈值（当前为维护者机器上的 provisional 基线） |
| `lumen-asr-desktop eval` | CLI：`synth` / `asr` / `corrector` / `selftest` |

## 本地完整流程

```bash
cd apps/desktop && npm run build && cd -   # 或任意已构建状态
cargo build -p lumen-asr-desktop

# 1. 合成语料音频（macOS only；列出声音：say -v ?）
./target/debug/lumen-asr-desktop eval synth --out-dir eval-clips

# 2. 跑分（JSON 报告到 stdout；--out 另存文件）
./target/debug/lumen-asr-desktop eval asr --engine sensevoice --clips-dir eval-clips

# 3. 首次/引擎变化后：录制基线，review 后粘进 crates/lumen-eval/data/baselines.json
./target/debug/lumen-asr-desktop eval asr --engine sensevoice --clips-dir eval-clips \
  --record-baseline baselines.local.json
```

- 引擎：`sensevoice` | `qwen` | `whisper` | `mlx-whisper`（复用 `meeting process` 的引擎装配）。
- 退出码：`0` 通过（含 report-only），`1` 门禁超标，`2` 用法错误。
- 无基线的引擎是 report-only：只报数不拦截；`--set <name>` 可只跑某分集。

## 指标语义

- **错误率**：hypothesis 与该 clip 的**期望清理文本**（`clean`）做归一化后按 token（中文=字，英文=词）算编辑距离。语气词、标点、全半角、数字写法在归一化中免计；自我修正残留（如说完改口的“下周二”）计入——清理层应当去掉它们。
- **词条命中**：clip `terms` 里有多少在 hypothesis 中精确（归一化后）出现。
- **清理检查**：`must` 短语必须保留、`must_not` 必须消失；凭空发明 >1 个 token、中文占比漂移 >30 个百分点都算失败。原始 ASR 输出（无清理层）会自然残留语气词，所以 CLI 模式的基线把观测到的残留数记为 `allow_check_failures`；端到端（含清理）评测应为 0。
- **说话人数守卫**：clip 声明 `speakers: N` 时比对管线报告的发现数（INV-153 单说话人塌缩的回归防线）。

## 纠正层评测（`eval corrector`）

识别之后的整理和翻译由模型完成，这一层单独用文本用例打分：输入是识别器可能写出的原文，输出是管线最终会插入的文本。用例走的是应用自己的纠正管线——同一套 prompt、词典选择、请求和输出校验——所以 prompt 或后处理的改动都能在这里看出结果。

评分用的归一化会抹掉空格和数字写法，而这两样正是整理层最在意的，所以每条期望都写明自己有多严：

- `must` / `must_not`：归一化后必须出现 / 必须消失，和音频语料一样；
- `numbers`：数值不变，汉字数字按数值读（“百分之三十”和 `30%` 都算对，“下午两点半”写成 `14:30` 算错）；
- `exact`：逐字出现，空格也算；
- 另外每条输出都要保持输入的语言（翻译用例除外），汉字与英文、数字之间不能粘连。

```bash
cargo build -p lumen-asr-desktop
./target/debug/lumen-asr-desktop eval corrector                         # 默认 Ollama，qwen3.5:9b
./target/debug/lumen-asr-desktop eval corrector --cleanup light        # 指定整理强度
./target/debug/lumen-asr-desktop eval corrector --set mix --set spacing --out corrector.json
./target/debug/lumen-asr-desktop eval corrector --provider <id> --model <model>   # 云端纠正器
LUMEN_EVAL_CORRECTOR_API_KEY=<key> ./target/debug/lumen-asr-desktop eval corrector --provider deepseek
```

- 用的是默认配置，不读你的设置和钥匙串，也不读应用自己的 key（`LUMEN_CORRECTOR_API_KEY`）。`--provider` 换纠正器：用它自己的地址和默认模型，`--model` / `--base-url` 再覆盖；需要 key 的 provider 只从 `LUMEN_EVAL_CORRECTOR_API_KEY` 读，key 只发给命令行点名的目的地。`--cases <file>` 换用例集，`--case <id>` 只跑一条，`--repeat <n>` 每条重复几次。
- 报告逐条给出输出、模型输出是否被采用、回退原因、告警、耗时和没满足的期望；`passed` 要求模型输出被采用且期望全部满足。报告的 `endpoint` 是请求实际发往的地址，`engine` 是实际请求的模型。
- 目前没有基线，只报数不拦截。退出码：`0` 跑完，`1` 没有任何用例拿到模型回答（纠正器没起来或配置不对，数字没有意义），`2` 用法错误。模型回答了但输出被校验拒掉的算回答到了，仍是 `0`，逐条的 `answer_refused` 会标出来。
- 本地模型内存吃紧时会大面积超时。看到回退原因几乎都是 `timeout`，就换一台机器或云端模型再跑。

## CI

`ci-macos.yml` 运行 `cargo run -p lumen-asr-desktop -- eval selftest`：校验语料与基线文件，并注入两个故障（清理规则回归、说话人塌缩）证明门禁能拦；同时校验纠正层用例自洽，且能拦住未清理的语气词、被改动的数字和粘连的中英文。音频+模型的完整跑分在本地执行（CI 不装模型）。

## 新增 clip

在 `asr-corpus.json` 加一条：`text`（说出的原文）、`clean`（完美清理后的样子）、`must`/`must_not`（分语种短语，拉丁短语按词边界匹配）、`terms`（词典词条）、可选 `speakers`。长音频用 `source_clip_ids` + `gap_seconds` 引用其他 clip。改完跑 `eval selftest`——语料自洽性（must 在 clean 中、must_not 不在）有测试兜底。

## 当前基线要点（维护者机器，provisional）

- SenseVoice：zh-plain 最好（mean err ≈0.09 门限），en/mix/dict 中等；长音频是弱项。
- Qwen3-ASR (sherpa)：**>100s 拼接长音频错误率 ≈1.0（引擎只回 "language"）**——这正是 INV-1807（长口述停顿切段后台识别）要解决的问题，基线如实记录，改进会直接体现在该门限下。
