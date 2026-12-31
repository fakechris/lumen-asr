//! macOS text injection.
//!
//! Strategy (Auto):
//! 1. **Unicode CGEvent type** into the current key focus (no app activate)
//! 2. **Clipboard + ⌘V** fallback (after modifiers clear)
//!
//! Rules:
//! - Do not `open -a` / activate unless our app accidentally became frontmost
//! - Wait until Alt/Shift/Ctrl are physically up before synthesizing keys
//!   (hotkey chord still held would turn ⌘V into ⌥⇧⌘V)
//! - Clipboard restore snapshots every pasteboard item and type (images, rich
//!   text, file URLs — not just plain text) and only restores while the
//!   pasteboard still holds our write, so a copy made during the paste window
//!   is never clobbered
//! - When the focused field exposes its contents through Accessibility, check
//!   that the paste changed it; retry once, and if it still did not land leave
//!   the text on the clipboard (no restore) and report `NotLanded`. Fields
//!   that cannot be read keep the old behavior: unknown is not failed

#[cfg(target_os = "macos")]
use crate::paste_landing::FocusedField;
use crate::paste_landing::{next_paste_step, Landing, PasteStep};
use async_trait::async_trait;
use lumen_inject::{InjectError, TextInjectorBackend};
#[cfg(target_os = "macos")]
use objc2::rc::Retained;
#[cfg(target_os = "macos")]
use objc2::runtime::ProtocolObject;
#[cfg(target_os = "macos")]
use objc2_app_kit::{
    NSPasteboard, NSPasteboardItem, NSPasteboardType, NSPasteboardTypeString, NSPasteboardWriting,
};
#[cfg(target_os = "macos")]
use objc2_foundation::{NSArray, NSData, NSString};
use std::thread;
use std::time::{Duration, Instant};

pub struct MacTextInjectorBackend;

impl MacTextInjectorBackend {
    pub fn secure_field_focused() -> bool {
        FocusedField::secure()
    }

    pub fn for_process(pid: Option<u32>) -> impl TextInjectorBackend {
        ProcessInjector(pid)
    }
}

struct ProcessInjector(Option<u32>);

#[async_trait]
impl TextInjectorBackend for ProcessInjector {
    async fn paste_with_restore(&self, text: &str, preserve: bool) -> Result<(), InjectError> {
        paste_with_restore_sync(text, preserve, self.0, None).map(|_| ())
    }

    async fn paste_receipt(
        &self,
        text: &str,
        preserve: bool,
    ) -> Result<lumen_inject::PasteReceipt, InjectError> {
        paste_with_restore_sync(text, preserve, self.0, None)
    }

    async fn ax_insert(&self, text: &str) -> Result<(), InjectError> {
        MacTextInjectorBackend.ax_insert(text).await
    }

    async fn type_unicode(&self, text: &str) -> Result<(), InjectError> {
        type_unicode_sync(text, self.0)
    }

    async fn copy_only(&self, text: &str) -> Result<(), InjectError> {
        MacTextInjectorBackend.copy_only(text).await
    }
}

#[async_trait]
impl TextInjectorBackend for MacTextInjectorBackend {
    async fn paste_with_restore(&self, text: &str, preserve: bool) -> Result<(), InjectError> {
        paste_with_restore_sync(text, preserve, None, None).map(|_| ())
    }

    async fn paste_receipt(
        &self,
        text: &str,
        preserve: bool,
    ) -> Result<lumen_inject::PasteReceipt, InjectError> {
        paste_with_restore_sync(text, preserve, None, None)
    }

    async fn ax_insert(&self, text: &str) -> Result<(), InjectError> {
        // Terminal apps rarely expose AXValue for the shell — use type/paste.
        let _ = text;
        Err(InjectError::NotSupported(
            "AX insert not used; prefer type/paste".into(),
        ))
    }

    async fn type_unicode(&self, text: &str) -> Result<(), InjectError> {
        type_unicode_sync(text, None)
    }

    async fn copy_only(&self, text: &str) -> Result<(), InjectError> {
        set_clipboard(text).map(|_| ())
    }
}

impl crate::SelectionTarget {
    pub fn replace(self, text: &str) -> Result<lumen_inject::PasteReceipt, InjectError> {
        self.replace_with_policy(text, true)
    }

    pub fn replace_with_policy(
        self,
        text: &str,
        preserve: bool,
    ) -> Result<lumen_inject::PasteReceipt, InjectError> {
        paste_with_restore_sync(text, preserve, Some(self.pid), Some(&self))
    }
}

fn paste_with_restore_sync(
    text: &str,
    preserve: bool,
    expected: Option<u32>,
    selection: Option<&crate::SelectionTarget>,
) -> Result<lumen_inject::PasteReceipt, InjectError> {
    let mut receipt = lumen_inject::PasteReceipt::default();
    if text.is_empty() {
        return Ok(receipt);
    }

    let target =
        expected.or_else(|| crate::frontmost_target_native().and_then(|app| app.process_id));
    wait_hotkey_modifiers_clear(Duration::from_millis(400));

    if FocusedField::secure() {
        return Err(InjectError::SecureField);
    }
    if selection.is_some_and(|s| s.current_text().is_none()) {
        return Err(InjectError::Other("selection changed".into()));
    }
    let previous = preserve.then(ClipboardSnapshot::capture);

    let our_change = set_clipboard(text)?;
    // A successful synchronous string write is ready for a directly
    // addressed editor. Keep the compatibility delay for generic HID.
    let written = Instant::now();
    // Read the focused field right before the paste so the comparison sees
    // only what the paste changed.
    let field = FocusedField::capture();
    let current = crate::frontmost_target_native().and_then(|app| app.process_id);
    let route = paste_route(target, current, field.as_ref().and_then(FocusedField::pid));
    let (route, single_dispatch) = dispatch_policy(route, target, selection.is_some(), is_electron);
    if matches!(route, Some(PasteRoute::Hid)) {
        thread::sleep(Duration::from_millis(40).saturating_sub(written.elapsed()));
    }
    let check_secure = || {
        if !FocusedField::secure() {
            return Ok(());
        }
        if clipboard_change_count() == our_change {
            if let Some(snapshot) = previous.as_ref() {
                if let Err(error) = snapshot.restore() {
                    tracing::warn!(%error, "clipboard restore failed");
                }
            } else {
                #[cfg(target_os = "macos")]
                NSPasteboard::generalPasteboard().clearContents();
            }
        }
        Err(InjectError::SecureField)
    };
    check_secure()?;
    // A PID alone cannot distinguish two editors in the same window.
    // Compare observable contents and selection again before dispatch.
    let changed = (selection.is_some() && field.is_none())
        || selection.is_some_and(|s| s.current_text().is_none())
        || field
            .as_ref()
            .is_some_and(|field| field.check() != Landing::NotLanded);
    if clipboard_change_count() != our_change {
        return Err(InjectError::ClipboardChanged);
    }
    if changed {
        return Err(InjectError::NotLanded(
            "field or selection changed before paste".into(),
        ));
    }
    let Some(route) = route.filter(|_| {
        target.is_none()
            || target == crate::frontmost_target_native().and_then(|app| app.process_id)
    }) else {
        return Err(InjectError::NotLanded("focus changed before paste".into()));
    };
    simulate_cmd_v(route, target)?;

    if let Some(field) = field.as_ref() {
        // A replacement must never dispatch a second paste.
        let mut retried = single_dispatch;
        loop {
            let (landing, confirmed) = await_landing(field, text);
            receipt.confirmed = confirmed;
            let clipboard_ours = clipboard_change_count() == our_change;
            if landing == Landing::NotLanded && !clipboard_ours {
                // The replacement was dispatched. Do not claim it was blocked,
                // retry the paste or restore over a newer clipboard.
                if selection.is_some() {
                    return Ok(lumen_inject::PasteReceipt::default());
                }
                return Err(InjectError::ClipboardChanged);
            }
            match next_paste_step(landing, clipboard_ours, retried) {
                PasteStep::Finish => {
                    tracing::debug!(?landing, retried, "paste landing check done");
                    break;
                }
                PasteStep::Retry => {
                    retried = true;
                    // A delayed first paste or a focus change must not
                    // turn into a second write to another editor.
                    let current = crate::frontmost_target_native().and_then(|app| app.process_id);
                    let Some(route) = paste_route(target, current, field.pid()) else {
                        return Err(InjectError::NotLanded("focus changed before retry".into()));
                    };
                    if field.check() != Landing::NotLanded {
                        break;
                    }
                    check_secure()?;
                    if clipboard_change_count() != our_change {
                        return Err(InjectError::ClipboardChanged);
                    }
                    tracing::warn!(
                        ?route,
                        "paste did not change the focused field; retrying once"
                    );
                    simulate_cmd_v(route, target)?;
                }
                PasteStep::KeepTextOnClipboard => {
                    // Restoring now would erase the only copy of the dictation
                    // outside our history; the user can paste it by hand.
                    return Err(InjectError::NotLanded(
                        "focused field unchanged after paste".into(),
                    ));
                }
            }
        }
    } else {
        thread::sleep(PASTE_SETTLE);
    }

    if let Some(previous) = previous {
        match restore_decision(our_change, clipboard_change_count()) {
            RestoreDecision::Restore => match previous.restore() {
                Ok(()) => receipt.restored = true,
                Err(e) => tracing::warn!(error = %e, "clipboard restore failed"),
            },
            RestoreDecision::KeepNewerContents => {
                tracing::info!(
                    "pasteboard changed by another writer during paste; keeping the newer contents"
                );
            }
        }
    }
    Ok(receipt)
}

/// Time for the target app to consume the pasteboard after ⌘V.
const PASTE_SETTLE: Duration = Duration::from_millis(350);
/// Extra time some apps take to publish the change through Accessibility.
/// Declaring "not landed" too early would paste twice on the retry.
const LANDING_GRACE: Duration = Duration::from_millis(300);
const LANDING_POLL: Duration = Duration::from_millis(50);

/// Poll the field until it shows the paste or the grace period runs out.
fn await_landing(field: &FocusedField, text: &str) -> (Landing, bool) {
    let posted = Instant::now();
    thread::sleep(Duration::from_millis(35));
    if field.confirmed_insert(text) {
        return (Landing::Landed, true);
    }
    // Preserve the full settle and retry windows on ambiguous observations.
    thread::sleep(PASTE_SETTLE.saturating_sub(posted.elapsed()));
    let deadline = Instant::now() + LANDING_GRACE;
    loop {
        let landing = field.check();
        if landing != Landing::NotLanded || Instant::now() >= deadline {
            return (
                landing,
                landing == Landing::Landed && field.confirmed_insert(text),
            );
        }
        thread::sleep(LANDING_POLL);
    }
}

#[cfg(not(target_os = "macos"))]
struct FocusedField;

#[cfg(not(target_os = "macos"))]
impl FocusedField {
    fn secure() -> bool {
        false
    }

    fn capture() -> Option<Self> {
        None
    }

    fn confirmed_insert(&self, _: &str) -> bool {
        false
    }

    fn check(&self) -> Landing {
        Landing::Unknown
    }

    fn pid(&self) -> Option<i32> {
        None
    }
}

/// Whether to put the user's previous clipboard back after our paste.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestoreDecision {
    /// The pasteboard still holds our write — restore the snapshot.
    Restore,
    /// Another writer (the user copying, a clipboard manager, another app)
    /// replaced our contents during the paste window; restoring would destroy
    /// that newer copy.
    KeepNewerContents,
}

/// `our_change` is the pasteboard change count right after our own write;
/// `current` is the count when the paste window closes. Any difference means
/// someone else wrote in between.
fn restore_decision(our_change: isize, current: isize) -> RestoreDecision {
    if current == our_change {
        RestoreDecision::Restore
    } else {
        RestoreDecision::KeepNewerContents
    }
}

/// Every item on a pasteboard with the data of each of its types, so non-text
/// contents (images, RTF, file URLs) survive a paste.
#[cfg(target_os = "macos")]
struct ClipboardSnapshot {
    items: Vec<Vec<(Retained<NSPasteboardType>, Retained<NSData>)>>,
}

#[cfg(target_os = "macos")]
impl ClipboardSnapshot {
    fn capture() -> Self {
        Self::capture_from(&NSPasteboard::generalPasteboard())
    }

    fn capture_from(pasteboard: &NSPasteboard) -> Self {
        let mut items = Vec::new();
        let mut unreadable = 0usize;
        if let Some(pb_items) = pasteboard.pasteboardItems() {
            for item in pb_items.iter() {
                let mut entries = Vec::new();
                for ty in item.types().iter() {
                    match item.dataForType(&ty) {
                        Some(data) => entries.push((ty, data)),
                        None => unreadable += 1,
                    }
                }
                if !entries.is_empty() {
                    items.push(entries);
                }
            }
        }
        // A type can be unreadable when its data is provided lazily by an app
        // that has since quit, or when the provider times out. Restoring the
        // readable remainder still beats leaving the dictated text in place of
        // the user's clipboard, but say so instead of dropping it silently.
        if unreadable > 0 {
            tracing::warn!(
                unreadable,
                "some pasteboard types could not be read; they will not be restored"
            );
        }
        Self { items }
    }

    fn restore(&self) -> Result<(), InjectError> {
        self.restore_to(&NSPasteboard::generalPasteboard())
    }

    /// Replace the pasteboard contents with the snapshot; an empty snapshot
    /// leaves it cleared, which is what the user had before the paste.
    fn restore_to(&self, pasteboard: &NSPasteboard) -> Result<(), InjectError> {
        pasteboard.clearContents();
        if self.items.is_empty() {
            return Ok(());
        }
        let mut writers: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> =
            Vec::with_capacity(self.items.len());
        for entries in &self.items {
            let item = NSPasteboardItem::new();
            for (ty, data) in entries {
                if !item.setData_forType(data, ty) {
                    return Err(InjectError::Other(format!(
                        "failed to rebuild pasteboard item type {ty}"
                    )));
                }
            }
            writers.push(ProtocolObject::from_retained(item));
        }
        if pasteboard.writeObjects(&NSArray::from_retained_slice(&writers)) {
            Ok(())
        } else {
            Err(InjectError::Other(
                "failed to write previous contents back to pasteboard".into(),
            ))
        }
    }
}

#[cfg(not(target_os = "macos"))]
struct ClipboardSnapshot;

#[cfg(not(target_os = "macos"))]
impl ClipboardSnapshot {
    fn capture() -> Self {
        Self
    }

    fn restore(&self) -> Result<(), InjectError> {
        Err(InjectError::NotSupported("not macOS".into()))
    }
}

#[cfg(target_os = "macos")]
fn clipboard_change_count() -> isize {
    NSPasteboard::generalPasteboard().changeCount()
}

#[cfg(not(target_os = "macos"))]
fn clipboard_change_count() -> isize {
    0
}

/// Write `text` to the general pasteboard; returns the change count of our
/// write so the caller can later tell whether anyone else wrote after us.
#[cfg(target_os = "macos")]
fn set_clipboard(text: &str) -> Result<isize, InjectError> {
    set_pasteboard_text(&NSPasteboard::generalPasteboard(), text)
}

/// Returns the change count taken from `clearContents`, i.e. the count that
/// identifies our ownership. Reading `changeCount()` after the write instead
/// would misattribute a copy another app made in between.
#[cfg(target_os = "macos")]
fn set_pasteboard_text(pasteboard: &NSPasteboard, text: &str) -> Result<isize, InjectError> {
    let ours = pasteboard.clearContents();
    let value = NSString::from_str(text);
    let string_type = unsafe { NSPasteboardTypeString };
    if pasteboard.setString_forType(&value, string_type) {
        Ok(ours)
    } else {
        Err(InjectError::Other(
            "failed to write Unicode text to pasteboard".into(),
        ))
    }
}

#[cfg(not(target_os = "macos"))]
fn set_clipboard(text: &str) -> Result<isize, InjectError> {
    let _ = text;
    Err(InjectError::NotSupported("not macOS".into()))
}

const FLAG_SHIFT: u64 = 0x0002_0000;
const FLAG_CONTROL: u64 = 0x0004_0000;
const FLAG_ALTERNATE: u64 = 0x0008_0000;
const HOTKEY_MODS: u64 = FLAG_SHIFT | FLAG_CONTROL | FLAG_ALTERNATE; // not Command

#[cfg(target_os = "macos")]
#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventSourceFlagsState(state_id: u32) -> u64;
}

/// Wait until physical Alt/Shift/Ctrl are up so synthetic ⌘V is not remapped.
fn wait_hotkey_modifiers_clear(timeout: Duration) {
    #[cfg(target_os = "macos")]
    {
        let start = Instant::now();
        loop {
            let flags = unsafe { CGEventSourceFlagsState(1) }; // HID system
            if flags & HOTKEY_MODS == 0 {
                // Extra beat after clear — OS keyboard state lag.
                thread::sleep(Duration::from_millis(20));
                return;
            }
            if start.elapsed() >= timeout {
                tracing::warn!(
                    flags = format!("{:#x}", flags),
                    "modifiers still down before inject — continuing"
                );
                return;
            }
            thread::sleep(Duration::from_millis(12));
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = timeout;
    }
}

/// Where a synthetic ⌘V is delivered.
#[derive(Debug, Clone, Copy)]
enum PasteRoute {
    /// The HID event tap: reaches whatever has key focus.
    Hid,
    /// Directly to one process.
    Pid(i32),
}

// Route directly only when the editable field and the frontmost app
// agree. Web content can be owned by another process.
fn paste_route(
    target: Option<u32>,
    current: Option<u32>,
    field: Option<i32>,
) -> Option<PasteRoute> {
    if target.is_some() && target != current {
        return None;
    }
    match field {
        Some(pid) if pid > 0 && Some(pid as u32) == current => Some(PasteRoute::Pid(pid)),
        _ => Some(PasteRoute::Hid),
    }
}

// A browser shell can own the AX element while routing keyboard input
// through a renderer. Use normal keyboard delivery once, only for a
// verified foreground PID. Delayed renderer updates make repeats unsafe.
fn dispatch_policy(
    route: Option<PasteRoute>,
    target: Option<u32>,
    replacing: bool,
    browser_shell: impl FnOnce(i32) -> bool,
) -> (Option<PasteRoute>, bool) {
    if !replacing {
        if let Some(PasteRoute::Pid(pid)) = route {
            if target == Some(pid as u32) && browser_shell(pid) {
                return (Some(PasteRoute::Hid), true);
            }
        }
    }
    (route, replacing)
}

#[cfg(target_os = "macos")]
fn is_electron(pid: i32) -> bool {
    objc2_app_kit::NSWorkspace::sharedWorkspace()
        .frontmostApplication()
        .filter(|app| app.processIdentifier() == pid)
        .and_then(|app| app.bundleURL())
        .and_then(|url| url.path())
        .is_some_and(|path| {
            std::path::Path::new(&path.to_string())
                .join("Contents/Frameworks/Electron Framework.framework")
                .is_dir()
        })
}

#[cfg(not(target_os = "macos"))]
fn is_electron(_: i32) -> bool {
    false
}

#[test]
fn browser_keyboard_delivery_requires_verified_target_and_never_repeats() {
    use PasteRoute::*;
    let route = Some(Pid(4));
    assert!(matches!(
        dispatch_policy(route, Some(4), false, |_| true),
        (Some(Hid), true)
    ));
    assert!(matches!(
        dispatch_policy(route, Some(4), true, |_| true),
        (Some(Pid(4)), true)
    ));
    assert!(matches!(
        dispatch_policy(route, Some(4), false, |_| false),
        (Some(Pid(4)), false)
    ));
    assert!(matches!(
        dispatch_policy(None, Some(4), false, |_| panic!()),
        (None, _)
    ));
    assert!(matches!(
        dispatch_policy(route, None, false, |_| panic!()),
        (Some(Pid(4)), _)
    ));
}

#[cfg(any(target_os = "macos", test))]
fn can_post_paste(
    route: PasteRoute,
    target: Option<u32>,
    current: impl FnOnce() -> Option<u32>,
) -> bool {
    !matches!(route, PasteRoute::Hid) || target.is_none() || current() == target
}

#[test]
fn targeted_hid_rechecks_focus_at_dispatch() {
    use PasteRoute::*;
    assert!(!can_post_paste(Hid, Some(4), || Some(5)));
    assert!(!can_post_paste(Hid, Some(4), || None));
    assert!(can_post_paste(Hid, Some(4), || Some(4)));
    assert!(can_post_paste(Hid, None, || panic!()));
    assert!(can_post_paste(Pid(4), Some(4), || panic!()));
}

/// Simulate ⌘V via CGEvent (requires Accessibility).
fn simulate_cmd_v(route: PasteRoute, target: Option<u32>) -> Result<(), InjectError> {
    #[cfg(target_os = "macos")]
    {
        use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation, CGKeyCode};
        use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

        const KEY_V: CGKeyCode = 0x09; // kVK_ANSI_V

        let source = CGEventSource::new(CGEventSourceStateID::CombinedSessionState)
            .or_else(|_| CGEventSource::new(CGEventSourceStateID::HIDSystemState))
            .map_err(|_| InjectError::Other("CGEventSource failed".into()))?;

        let post = |event: &CGEvent| match route {
            PasteRoute::Hid => event.post(CGEventTapLocation::HID),
            PasteRoute::Pid(pid) => event.post_to_pid(pid),
        };

        let down = CGEvent::new_keyboard_event(source.clone(), KEY_V, true)
            .map_err(|_| InjectError::Other("key down failed".into()))?;
        down.set_flags(CGEventFlags::CGEventFlagCommand);
        let up = CGEvent::new_keyboard_event(source, KEY_V, false)
            .map_err(|_| InjectError::Other("key up failed".into()))?;
        up.set_flags(CGEventFlags::CGEventFlagCommand);
        if !can_post_paste(route, target, || {
            crate::frontmost_target_native().and_then(|app| app.process_id)
        }) {
            return Err(InjectError::NotLanded(
                "focus changed before key down".into(),
            ));
        }
        post(&down);
        thread::sleep(Duration::from_millis(8));
        post(&up);

        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (route, target);
        Err(InjectError::NotSupported("not macOS".into()))
    }
}

/// Insert by synthesizing Unicode key events at the current key focus.
fn type_unicode_sync(text: &str, target: Option<u32>) -> Result<(), InjectError> {
    #[cfg(target_os = "macos")]
    {
        use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

        wait_hotkey_modifiers_clear(Duration::from_millis(400));

        let source = CGEventSource::new(CGEventSourceStateID::CombinedSessionState)
            .or_else(|_| CGEventSource::new(CGEventSourceStateID::HIDSystemState))
            .map_err(|_| InjectError::Other("CGEventSource failed".into()))?;

        // Type in small chunks for better compatibility (terminals, Electron).
        let mut buf = String::new();
        for ch in text.chars() {
            buf.push(ch);
            if ch.is_whitespace() || buf.chars().count() >= 8 {
                post_unicode_chunk(&source, &buf, target)?;
                buf.clear();
                if ch == '\n' {
                    thread::sleep(Duration::from_millis(4));
                }
            }
        }
        if !buf.is_empty() {
            post_unicode_chunk(&source, &buf, target)?;
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (text, target);
        Err(InjectError::NotSupported("not macOS".into()))
    }
}

#[cfg(target_os = "macos")]
fn post_unicode_chunk(
    source: &core_graphics::event_source::CGEventSource,
    chunk: &str,
    target: Option<u32>,
) -> Result<(), InjectError> {
    use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation};

    let event = CGEvent::new_keyboard_event(source.clone(), 0, true)
        .map_err(|_| InjectError::Other("unicode event failed".into()))?;
    let utf16: Vec<u16> = chunk.encode_utf16().collect();
    event.set_string_from_utf16_unchecked(&utf16);
    // Explicit empty flags so leftover Alt/Shift state is not applied.
    event.set_flags(CGEventFlags::empty());
    if FocusedField::secure() {
        return Err(InjectError::SecureField);
    }
    if let Some(pid) = target {
        if crate::frontmost_target_native().and_then(|app| app.process_id) != Some(pid) {
            return Err(InjectError::PartialInput("typing target changed".into()));
        }
        event.post_to_pid(pid as i32);
    } else {
        event.post(CGEventTapLocation::HID);
    }
    Ok(())
}

#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
    use super::{set_pasteboard_text, ClipboardSnapshot};
    use objc2_app_kit::{NSPasteboard, NSPasteboardTypePNG, NSPasteboardTypeString};
    use objc2_foundation::{NSData, NSString};

    fn pasteboard_text(pasteboard: &NSPasteboard) -> Option<String> {
        let string_type = unsafe { NSPasteboardTypeString };
        pasteboard.stringForType(string_type).map(|v| v.to_string())
    }

    #[test]
    fn clipboard_copy_preserves_unicode_for_native_consumers() {
        let pasteboard = NSPasteboard::pasteboardWithUniqueName();
        let expected = "中文剪贴板测试：你好，世界。🚀";

        set_pasteboard_text(&pasteboard, expected).expect("copy Unicode fixture");

        assert_eq!(pasteboard_text(&pasteboard).as_deref(), Some(expected));
    }

    #[test]
    fn snapshot_restores_non_text_types_alongside_text() {
        let pasteboard = NSPasteboard::pasteboardWithUniqueName();
        let png_type = unsafe { NSPasteboardTypePNG };
        let string_type = unsafe { NSPasteboardTypeString };
        let image_bytes = [0x89u8, b'P', b'N', b'G', 0, 1, 2, 3];
        pasteboard.clearContents();
        pasteboard.setData_forType(Some(&NSData::with_bytes(&image_bytes)), png_type);
        pasteboard.setString_forType(&NSString::from_str("caption"), string_type);

        let snapshot = ClipboardSnapshot::capture_from(&pasteboard);
        set_pasteboard_text(&pasteboard, "dictated text").expect("overwrite");
        snapshot.restore_to(&pasteboard).expect("restore");

        let restored = pasteboard
            .dataForType(png_type)
            .expect("image data restored")
            .to_vec();
        assert_eq!(restored, image_bytes);
        assert_eq!(pasteboard_text(&pasteboard).as_deref(), Some("caption"));
    }

    #[test]
    fn write_reports_the_change_count_it_owns() {
        let pasteboard = NSPasteboard::pasteboardWithUniqueName();
        let ours = set_pasteboard_text(&pasteboard, "dictated text").expect("write");
        assert_eq!(ours, pasteboard.changeCount());
    }

    #[test]
    fn empty_snapshot_restores_to_empty_pasteboard() {
        let pasteboard = NSPasteboard::pasteboardWithUniqueName();
        pasteboard.clearContents();

        let snapshot = ClipboardSnapshot::capture_from(&pasteboard);
        set_pasteboard_text(&pasteboard, "dictated text").expect("overwrite");
        snapshot.restore_to(&pasteboard).expect("restore");

        assert_eq!(pasteboard_text(&pasteboard), None);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn target_routing_checks_process_identity_before_posting() {
        use super::{paste_route, PasteRoute};
        assert!(matches!(
            paste_route(Some(10), Some(10), Some(10)),
            Some(PasteRoute::Pid(10))
        ));
        assert!(matches!(
            paste_route(Some(10), Some(10), Some(12)),
            Some(PasteRoute::Hid)
        ));
        assert!(paste_route(Some(10), Some(12), Some(12)).is_none());
        assert!(paste_route(Some(10), None, None).is_none());
    }

    use super::{restore_decision, RestoreDecision};

    #[test]
    fn restores_when_pasteboard_still_holds_our_write() {
        assert_eq!(restore_decision(42, 42), RestoreDecision::Restore);
    }

    #[test]
    fn keeps_contents_written_by_someone_else_during_paste() {
        assert_eq!(restore_decision(42, 43), RestoreDecision::KeepNewerContents);
        assert_eq!(restore_decision(42, 50), RestoreDecision::KeepNewerContents);
    }
}
