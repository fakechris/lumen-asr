## Lumen ASR v0.5.0 — 2026-12-29

### Dictation

- Choose two-pass recognition or adaptive correction in the Volcengine realtime settings. Adaptive mode uses pauses to start correcting text before you release the hotkey.
- When a correction times out or changes a protected fact, Lumen can keep verified sentences and use the original transcript for the remaining text.
- Corrections now check the order of quantities, dates and negations. A short change in the last phrase can reuse a checked result when the earlier text still matches.
- On macOS, enable selection rewriting and automatic insertion, then choose Auto or Paste. Select text in a short, readable, non-password field and start a dictation instruction with “改写选区，”. Lumen checks the target before pasting and reports when it cannot confirm insertion.

### Meetings and settings

- Resume interrupted meetings, ask questions during a meeting and review generated minutes.
- Save multiple language model profiles and refresh the models available for each profile.

## Desktop installation notes

Download only from the official
[Lumen ASR GitHub Releases](https://github.com/fakechris/lumen-asr/releases)
page and verify the matching entry in `SHA256SUMS.txt`.

### Windows

Download `Lumen-ASR-<version>-windows-x64-setup.exe`. The installer is a
per-user NSIS package and can be removed from Windows Settings.

The project is applying to SignPath Foundation. **Free code signing provided
by [SignPath.io](https://signpath.io/), certificate by
[SignPath Foundation](https://signpath.org/).** Until the application is
accepted and the release workflow is connected, Windows downloads are
explicitly marked unsigned and Windows may display SmartScreen or Smart App
Control warnings.

Microsoft Store MSIX packages use a separate Partner Center submission and
Microsoft signing path. They are not signed with the SignPath Foundation
certificate.

### macOS

- Apple Silicon: download the `arm64.dmg`.
- Intel Mac builds are not provided.

Current DMGs use ad-hoc code signing and are not notarized with an Apple
Developer ID. On first launch, macOS may require approval under
**System Settings → Privacy & Security**. After launch, follow the onboarding
instructions for Microphone and Accessibility permissions. Meetings that capture
the other side of a call ask for system audio recording when they start.

### Privacy and source provenance

Lumen ASR is local-first. Optional cloud speech recognition, correction, minutes
and meeting questions send data only to endpoints configured by the user. See the
[privacy policy](https://github.com/fakechris/lumen-asr/blob/main/PRIVACY.md)
and
[code signing policy](https://github.com/fakechris/lumen-asr/blob/main/CODE_SIGNING_POLICY.md).
