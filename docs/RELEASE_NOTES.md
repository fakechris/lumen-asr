## Lumen ASR v0.5.1 — 2026-12-30

### Dictation performance

- Open Performance to compare live transcription, AI correction and text insertion over time. Filter by engine or model and inspect individual sessions. Older sessions may lack detailed timings. Token counts depend on the model provider reporting usage.
- On macOS, pasting into a supported terminal pane checks its identity before delivery and reads the pane contents in the background afterward. A slow observation no longer holds up completion.
- Fixed a macOS issue where dictation could fall back to the clipboard in apps with similar names even when focus stayed in place.

### Navigation

- Lumen restores the last tab and defaults to History when no saved tab is available.
- Reopening the window from the Dock keeps the current tab. If a meeting has finished, use the meeting banner to open it.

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
