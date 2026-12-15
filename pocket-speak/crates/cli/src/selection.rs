//! The selection and the clipboard on Windows, read in process.
//!
//! **The selection** comes from UI Automation first: the focused element's
//! TextPattern (or the nearest ancestor's that has one) gives its selected
//! ranges, read without touching the clipboard or sending a key; an empty
//! answer from a TextPattern means nothing is selected, and a call that
//! fails (a hung app) is an error, with no key sent. Only when no element
//! has a TextPattern (or UI Automation is missing), and `copy_key` is not `none`, does
//! it fall back to a copy: it sends ctrl+insert (or ctrl+c) to the focused
//! window, waits for the clipboard to change, reads it, and puts back what
//! was there. Ctrl+insert, not ctrl+c, by default: in a terminal with
//! nothing selected ctrl+c interrupts the program, ctrl+insert does not.
//! If the clipboard has not changed within 800 ms, nothing is put back; a
//! copy an app makes later than that is not undone. OLE's own formats
//! ("DataObject", "Ole Private Data") are not saved, and the restore is
//! marked to stay out of clipboard history; the copied selection itself
//! may still appear there (Win+V).
//!
//! **A hung clipboard owner.** Reading a format its owner renders only on
//! demand (delayed rendering) sends the owner WM_RENDERFORMAT and waits for
//! it with no timeout, so an owner that hangs would hang the worker (and a
//! Stop queued behind it). The owner is first asked to answer a WM_NULL
//! within 500 ms; if it does not, the clipboard is not read: the copy goes
//! ahead unsaved, its selection left on the clipboard and nothing put back,
//! and a read of the clipboard is an error. An owner that answers and then
//! hangs while rendering can still hold the worker; there is no way to
//! tell an unrendered format from a rendered one without asking for it.
//!
//! **Terminals.** A program in Windows Terminal can draw a selection of its
//! own (Claude Code's fullscreen view, tmux or vim with the mouse on), which
//! the terminal does not know of: its TextPattern then says, truly, that
//! nothing is selected (RAN 2026-12-12: a selection Windows Terminal holds
//! is read through UI Automation). Such programs copy the selection when the
//! mouse is let go (Claude Code's `copyOnSelect`), so a terminal with
//! nothing selected reads the clipboard if it changed in the last 15 s
//! ([`crate::actions::terminal_copy_counts`]); the worker notes when it
//! changes ([`Reader::watch_clipboard`]). No key is sent to a terminal:
//! with no selection of its own, Windows Terminal passes the copy key on to
//! the program as input. A copy marked private (a password manager's:
//! `ExcludeClipboardContentFromMonitorProcessing`, `Clipboard Viewer
//! Ignore`, or `CanIncludeInClipboardHistory` 0) is not read this way.
//!
//! UI Automation runs on the calling thread, which must be the tray's
//! worker (a COM apartment of its own). Each call to a hung app times out
//! after 2 s; a read makes up to a dozen, so a hung app can hold the worker
//! (and a Stop queued behind it) for longer than that.

use std::time::{Duration, Instant};

use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomation2, IUIAutomationElement, IUIAutomationTextPattern,
    TreeScope_Subtree, UIA_E_TIMEOUT, UIA_TextPatternId,
};
use windows::core::Interface;
use windows_sys::Win32::Foundation::{GlobalFree, HWND};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    GetClipboardFormatNameW, GetClipboardOwner, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY, VK_C, VK_CONTROL, VK_INSERT, VK_LWIN, VK_MENU,
    VK_RWIN, VK_SHIFT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, HWND_MESSAGE, IsWindow, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_NULL,
};

/// What a selection read found, and where.
pub struct Found {
    pub text: String,
    /// `uia FRAMEWORK/CLASS`, or `clipboard`.
    pub how: String,
}

/// UI Automation, made once per thread.
pub struct Reader {
    automation: Option<IUIAutomation>,
    /// The clipboard's sequence number when last looked at, and when it was
    /// first seen to change (None: not since the Reader was made).
    clipboard_seen: std::cell::Cell<(u32, Option<Instant>)>,
    /// A message-only window to own the clipboard while restoring it
    /// (EmptyClipboard with no owner makes SetClipboardData fail).
    owner: HWND,
}

impl Reader {
    /// Joins the calling thread to the multithreaded apartment.
    pub fn new() -> Reader {
        // SAFETY: plain COM initialisation on this thread; S_FALSE (already
        // initialised) is fine.
        let automation = unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()
        };
        if let Some(automation) = &automation
            && let Ok(two) = automation.cast::<IUIAutomation2>()
        {
            // SAFETY: setters on a live interface.
            unsafe {
                let _ = two.SetConnectionTimeout(2000);
                let _ = two.SetTransactionTimeout(2000);
            }
        }
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        // SAFETY: a message-only STATIC window, destroyed with the thread.
        let owner = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                std::ptr::null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        // SAFETY: plain FFI.
        let sequence = unsafe { GetClipboardSequenceNumber() };
        Reader {
            automation,
            clipboard_seen: std::cell::Cell::new((sequence, None)),
            owner,
        }
    }

    /// Notes whether the clipboard changed since last asked; called often
    /// (the tray's worker, every 200 ms while idle), so a copy's time is
    /// known to within that.
    pub fn watch_clipboard(&self) {
        // SAFETY: plain FFI.
        let now = unsafe { GetClipboardSequenceNumber() };
        let (seen, _) = self.clipboard_seen.get();
        if now != seen {
            self.clipboard_seen.set((now, Some(Instant::now())));
        }
    }

    /// How long ago the clipboard last changed, if it has since the Reader
    /// was made.
    fn copied_ago(&self) -> Option<Duration> {
        self.watch_clipboard();
        self.clipboard_seen.get().1.map(|at| at.elapsed())
    }

    /// The focused window's selection: UI Automation, else (with a copy
    /// key) a copy through the clipboard.
    pub fn selection(&self, copy_key: Option<&str>) -> Result<Found, String> {
        let answer = self.focused_selection();
        self.decide(answer, copy_key)
    }

    /// What a key reads, given what UI Automation answered.
    fn decide(
        &self,
        answer: Result<Option<Found>, String>,
        copy_key: Option<&str>,
    ) -> Result<Found, String> {
        // An element with a TextPattern answers for the selection, empty
        // or not: an app that speaks UI Automation is not sent a key.
        // A UI Automation call that fails (a hung app timing out) is an
        // error, not a reason to send that app a key; only UI Automation
        // missing altogether falls back to the copy.
        match answer {
            Ok(Some(found))
                if crate::actions::terminal_copy_counts(
                    &found.how,
                    &found.text,
                    self.copied_ago(),
                ) =>
            {
                if self.private_clipboard() {
                    crate::log("pocket-speak: the recent copy is marked private; not read");
                    return Ok(found);
                }
                let ago = self.copied_ago().unwrap_or_default().as_millis();
                return Ok(Found {
                    text: self.clipboard()?,
                    how: format!("{} empty; a copy {ago} ms ago", found.how),
                });
            }
            Ok(Some(found)) => return Ok(found),
            Ok(None) => {}
            Err(e) if self.automation.is_some() => {
                return Err(format!("the focused app did not answer: {e}"));
            }
            Err(e) => crate::log(&format!("pocket-speak: ui automation: {e}")),
        }
        let Some(key) = copy_key else {
            return Ok(Found {
                text: String::new(),
                how: "uia (no copy_key)".into(),
            });
        };
        let text = self.copy_selection(key)?;
        Ok(Found {
            text,
            how: format!("clipboard ({key})"),
        })
    }

    fn automation(&self) -> Result<&IUIAutomation, String> {
        self.automation
            .as_ref()
            .ok_or_else(|| "UI Automation is not available".to_string())
    }

    /// The selection of the focused element, or of the nearest of its three
    /// ancestors that has a TextPattern. None: no TextPattern answered with a selection.
    pub fn focused_selection(&self) -> Result<Option<Found>, String> {
        let automation = self.automation()?;
        // SAFETY: COM calls on live interfaces; errors come back as Results.
        unsafe {
            let focused = automation.GetFocusedElement().map_err(|e| e.to_string())?;
            let walker = automation.ControlViewWalker().map_err(|e| e.to_string())?;
            let name = format!(
                "{}/{}",
                focused
                    .CurrentFrameworkId()
                    .map(|b| b.to_string())
                    .unwrap_or_default(),
                focused
                    .CurrentClassName()
                    .map(|b| b.to_string())
                    .unwrap_or_default()
            );
            let mut element = Some(focused);
            for _ in 0..4 {
                let Some(current) = element else { break };
                if let Some(found) = selection_of(&current)? {
                    return Ok(Some(found));
                }
                element = match walker.GetParentElement(&current) {
                    Ok(parent) => Some(parent),
                    Err(e) if timed_out(&e) => return Err(e.to_string()),
                    // The root (no parent), or one gone meanwhile.
                    Err(_) => None,
                };
            }
            crate::log(&format!(
                "pocket-speak: the focused element ({name}) and its parents have no TextPattern"
            ));
        }
        Ok(None)
    }

    /// The first selection found in `hwnd`'s element tree: for testing
    /// against a window of one's own without focusing it.
    pub fn window_selection(&self, hwnd: isize) -> Result<Option<Found>, String> {
        let automation = self.automation()?;
        // SAFETY: as above; the handle is only passed to UI Automation.
        unsafe {
            let root = automation
                .ElementFromHandle(windows::Win32::Foundation::HWND(hwnd as *mut _))
                .map_err(|e| e.to_string())?;
            let all = root
                .FindAll(
                    TreeScope_Subtree,
                    &automation
                        .CreateTrueCondition()
                        .map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?;
            for i in 0..all.Length().unwrap_or(0) {
                if let Ok(element) = all.GetElement(i)
                    && let Some(found) = selection_of(&element)?
                    && !found.text.trim().is_empty()
                {
                    return Ok(Some(found));
                }
            }
        }
        Ok(None)
    }

    /// The element of `hwnd`'s tree a key would find were it focused: its
    /// terminal if it has one (a tab's title is a TextPattern too), else
    /// the first with a TextPattern; and its selection, empty or not.
    fn window_pattern(&self, hwnd: isize) -> Result<Option<Found>, String> {
        let automation = self.automation()?;
        // SAFETY: as above.
        unsafe {
            let root = automation
                .ElementFromHandle(windows::Win32::Foundation::HWND(hwnd as *mut _))
                .map_err(|e| e.to_string())?;
            let all = root
                .FindAll(
                    TreeScope_Subtree,
                    &automation
                        .CreateTrueCondition()
                        .map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?;
            let mut first = None;
            for i in 0..all.Length().unwrap_or(0) {
                if let Ok(element) = all.GetElement(i)
                    && let Some(found) = selection_of(&element)?
                {
                    if crate::actions::is_terminal(&found.how) {
                        return Ok(Some(found));
                    }
                    first.get_or_insert(found);
                }
            }
            Ok(first)
        }
    }

    /// Which elements of `hwnd`'s tree have a TextPattern: their count and
    /// the first one's `FRAMEWORK/CLASS`. Reads no text.
    pub fn probe(&self, hwnd: isize) -> Result<(usize, String), String> {
        let automation = self.automation()?;
        let mut count = 0;
        let mut first = String::new();
        // SAFETY: as above.
        unsafe {
            let root = automation
                .ElementFromHandle(windows::Win32::Foundation::HWND(hwnd as *mut _))
                .map_err(|e| e.to_string())?;
            let all = root
                .FindAll(
                    TreeScope_Subtree,
                    &automation
                        .CreateTrueCondition()
                        .map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?;
            for i in 0..all.Length().unwrap_or(0) {
                let Ok(element) = all.GetElement(i) else {
                    continue;
                };
                if element
                    .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
                    .is_ok()
                {
                    count += 1;
                    if first.is_empty() {
                        first = format!(
                            "{}/{}",
                            element
                                .CurrentFrameworkId()
                                .map(|b| b.to_string())
                                .unwrap_or_default(),
                            element
                                .CurrentClassName()
                                .map(|b| b.to_string())
                                .unwrap_or_default()
                        );
                    }
                }
            }
        }
        Ok((count, first))
    }

    /// Copies the selection with `key` and gives the clipboard back (when
    /// its owner answered, so that it could be saved).
    fn copy_selection(&self, key: &str) -> Result<String, String> {
        wait_for_modifiers_up(Duration::from_secs(1));
        let saved = if owner_answers() {
            Some(Clipboard::open(self.owner)?.save())
        } else {
            crate::log(
                "pocket-speak: the clipboard's owner is not answering; \
                 the clipboard is not saved, nor put back",
            );
            None
        };
        // SAFETY: plain FFI.
        let before = unsafe { GetClipboardSequenceNumber() };
        send_copy(if key == "ctrl+c" { VK_C } else { VK_INSERT });
        let started = Instant::now();
        // SAFETY: plain FFI.
        while unsafe { GetClipboardSequenceNumber() } == before {
            if started.elapsed() > Duration::from_millis(800) {
                // Nothing was copied: the clipboard is as it was.
                return Ok(String::new());
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        // The copying app may set several formats in turn.
        std::thread::sleep(Duration::from_millis(40));
        let clipboard = Clipboard::open(self.owner)?;
        let text = clipboard.text();
        if let Some(saved) = &saved {
            clipboard.restore(saved);
        }
        drop(clipboard);
        // Our own copy and restore are not a copy the person made.
        // SAFETY: plain FFI.
        self.clipboard_seen
            .set((unsafe { GetClipboardSequenceNumber() }, None));
        Ok(text)
    }

    /// The clipboard's text, without changing it.
    pub fn clipboard(&self) -> Result<String, String> {
        if !owner_answers() {
            return Err("the program that owns the clipboard is not answering".into());
        }
        Ok(Clipboard::open(self.owner)?.text())
    }

    /// Whether the clipboard's content asks to be kept from monitors and
    /// history (a password manager's copy). Unsure (its marker unreadable)
    /// counts as private.
    fn private_clipboard(&self) -> bool {
        let format = |name: &str| {
            let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
            // SAFETY: a NUL-terminated name.
            unsafe { RegisterClipboardFormatW(name.as_ptr()) }
        };
        // SAFETY: plain FFI; needs no open clipboard.
        let present =
            |format: u32| format != 0 && unsafe { IsClipboardFormatAvailable(format) } != 0;
        if present(format("ExcludeClipboardContentFromMonitorProcessing"))
            || present(format("Clipboard Viewer Ignore"))
        {
            return true;
        }
        let history = format("CanIncludeInClipboardHistory");
        if !present(history) {
            return false;
        }
        // A DWORD: 0 keeps the content out of history.
        if !owner_answers() {
            return true;
        }
        let Ok(_clipboard) = Clipboard::open(self.owner) else {
            return true;
        };
        match global_bytes(history) {
            Some(bytes) if bytes.len() >= 4 => {
                u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) == 0
            }
            _ => true,
        }
    }
}

/// Whether the clipboard's owner answers a WM_NULL within 500 ms, so a
/// format it renders on demand can be asked for (see the module's doc). No
/// owner, or one gone, has nothing left to render.
fn owner_answers() -> bool {
    // SAFETY: plain FFI; the window is only sent WM_NULL.
    unsafe {
        let owner = GetClipboardOwner();
        if owner.is_null() || IsWindow(owner) == 0 {
            return true;
        }
        let mut result = 0;
        SendMessageTimeoutW(owner, WM_NULL, 0, 0, SMTO_ABORTIFHUNG, 500, &mut result) != 0
    }
}

/// Whether a UI Automation call failed because the app did not answer in
/// time (UIA_E_TIMEOUT), rather than for want of what was asked.
fn timed_out(error: &windows::core::Error) -> bool {
    error.code() == windows::core::HRESULT(UIA_E_TIMEOUT as i32)
}

/// The selected text of `element`'s TextPattern, if it has one. An app
/// that does not answer whether it has one is an error, not "none" (which
/// would send it the copy key); so is any failure reading the selection of
/// a TextPattern it has.
unsafe fn selection_of(element: &IUIAutomationElement) -> Result<Option<Found>, String> {
    let error = |e: windows::core::Error| e.to_string();
    // SAFETY: COM calls on a live interface.
    unsafe {
        let pattern =
            match element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) {
                Ok(pattern) => pattern,
                Err(e) if timed_out(&e) => return Err(e.to_string()),
                // No TextPattern (a null answer), or an element gone meanwhile.
                Err(_) => return Ok(None),
            };
        let ranges = pattern.GetSelection().map_err(error)?;
        let mut text = String::new();
        for i in 0..ranges.Length().map_err(error)? {
            let part = ranges
                .GetElement(i)
                .and_then(|range| range.GetText(-1))
                .map_err(error)?;
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&part.to_string());
        }
        let framework = element
            .CurrentFrameworkId()
            .map(|b| b.to_string())
            .unwrap_or_default();
        let class = element
            .CurrentClassName()
            .map(|b| b.to_string())
            .unwrap_or_default();
        Ok(Some(Found {
            text,
            how: format!("uia {framework}/{class}"),
        }))
    }
}

/// Waits until no modifier is held, so the copy key is not read as, say,
/// shift+ctrl+insert.
fn wait_for_modifiers_up(limit: Duration) {
    let started = Instant::now();
    let held = || {
        [VK_SHIFT, VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN]
            .iter()
            // SAFETY: plain FFI.
            .any(|&vk| unsafe { GetAsyncKeyState(vk as i32) } < 0)
    };
    while held() && started.elapsed() < limit {
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn key(vk: VIRTUAL_KEY, up: bool) -> INPUT {
    let mut flags = if up { KEYEVENTF_KEYUP } else { 0 };
    if vk == VK_INSERT {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn send_copy(vk: VIRTUAL_KEY) {
    let inputs = [
        key(VK_CONTROL, false),
        key(vk, false),
        key(vk, true),
        key(VK_CONTROL, true),
    ];
    // SAFETY: a valid array of INPUTs and its size.
    unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            size_of::<INPUT>() as i32,
        )
    };
}

/// The clipboard, open until dropped.
struct Clipboard;

/// Formats whose data is not an HGLOBAL (bitmaps, metafiles, palettes,
/// owner display, private GDI objects): not saved, so not restored.
fn is_handle_format(format: u32) -> bool {
    matches!(format, 2 | 3 | 9 | 14 | 0x80 | 0x82 | 0x83 | 0x8E)
        || (0x300..=0x3FF).contains(&format)
}

/// OLE's bookkeeping formats, which describe a data object that no longer
/// backs the clipboard once it is emptied.
fn is_ole_format(format: u32) -> bool {
    if format < 0xC000 {
        return false;
    }
    let mut name = [0u16; 64];
    // SAFETY: a buffer of the length passed.
    let n = unsafe { GetClipboardFormatNameW(format, name.as_mut_ptr(), name.len() as i32) };
    let name = String::from_utf16_lossy(&name[..n.max(0) as usize]);
    matches!(
        name.as_str(),
        "DataObject" | "Ole Private Data" | "OleClipboardPersistOnFlush"
    )
}

/// At most this much of the clipboard is saved; a bigger format is dropped.
const MAX_SAVED: usize = 64 << 20;

impl Clipboard {
    fn open(owner: HWND) -> Result<Clipboard, String> {
        for _ in 0..20 {
            // SAFETY: plain FFI; closed in Drop.
            if unsafe { OpenClipboard(owner) } != 0 {
                return Ok(Clipboard);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        Err("the clipboard is held by another program".into())
    }

    fn save(&self) -> Vec<(u32, Vec<u8>)> {
        let mut saved = Vec::new();
        let mut total = 0;
        let mut format = 0;
        loop {
            // SAFETY: the clipboard is open.
            format = unsafe { EnumClipboardFormats(format) };
            if format == 0 {
                break;
            }
            if is_handle_format(format) || is_ole_format(format) {
                continue;
            }
            if let Some(bytes) = global_bytes(format)
                && total + bytes.len() <= MAX_SAVED
            {
                total += bytes.len();
                saved.push((format, bytes));
            }
        }
        saved
    }

    fn text(&self) -> String {
        let Some(bytes) = global_bytes(CF_UNICODETEXT as u32) else {
            return String::new();
        };
        let wide: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .take_while(|&c| c != 0)
            .collect();
        String::from_utf16_lossy(&wide)
    }

    fn restore(&self, saved: &[(u32, Vec<u8>)]) {
        // SAFETY: the clipboard is open with our window as its owner.
        unsafe {
            EmptyClipboard();
            for (format, bytes) in saved {
                let handle = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1));
                if handle.is_null() {
                    continue;
                }
                let pointer = GlobalLock(handle);
                if pointer.is_null() {
                    GlobalFree(handle);
                    continue;
                }
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer.cast::<u8>(), bytes.len());
                GlobalUnlock(handle);
                if SetClipboardData(*format, handle).is_null() {
                    GlobalFree(handle);
                }
            }
            // Keep the restored copy out of clipboard history: a DWORD 0.
            let name: Vec<u16> = "CanIncludeInClipboardHistory\0".encode_utf16().collect();
            let format = RegisterClipboardFormatW(name.as_ptr());
            let handle = GlobalAlloc(GMEM_MOVEABLE, 4);
            if format != 0 && !handle.is_null() {
                let pointer = GlobalLock(handle);
                if !pointer.is_null() {
                    pointer.cast::<u32>().write_unaligned(0);
                    GlobalUnlock(handle);
                    if SetClipboardData(format, handle).is_null() {
                        GlobalFree(handle);
                    }
                } else {
                    GlobalFree(handle);
                }
            }
        }
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        // SAFETY: opened in Clipboard::open.
        unsafe { CloseClipboard() };
    }
}

/// A copy of one clipboard format's HGLOBAL data (the clipboard is open).
fn global_bytes(format: u32) -> Option<Vec<u8>> {
    // SAFETY: the clipboard is open; the handle is locked while copied.
    unsafe {
        let handle = GetClipboardData(format);
        if handle.is_null() {
            return None;
        }
        let size = GlobalSize(handle);
        let pointer = GlobalLock(handle);
        if pointer.is_null() {
            return None;
        }
        let bytes = std::slice::from_raw_parts(pointer.cast::<u8>(), size).to_vec();
        GlobalUnlock(handle);
        Some(bytes)
    }
}

/// `pocket-speak selection [--window HWND [--probe | --key SECS]]`: prints how the
/// selection was found and its length, then the text; with --probe, only
/// which elements of the window have a TextPattern, and no text. Without --window it reads the
/// focused window's selection by UI Automation only, never by a copy.
pub fn command(args: Vec<String>) -> Result<(), String> {
    let mut window = None;
    let mut probe = false;
    let mut key = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--window" => {
                let value = args.next().ok_or("--window needs a handle")?;
                let parsed = match value.strip_prefix("0x") {
                    Some(hex) => isize::from_str_radix(hex, 16),
                    None => value.parse(),
                };
                window = Some(parsed.map_err(|e| format!("--window: {e}"))?);
            }
            "--probe" => probe = true,
            "--key" => {
                let value = args.next().ok_or("--key needs seconds")?;
                key = Some(value.parse::<u64>().map_err(|e| format!("--key: {e}"))?);
            }
            other => return Err(format!("unknown selection argument {other:?}")),
        }
    }
    let reader = Reader::new();
    let started = Instant::now();
    if probe {
        let hwnd = window.ok_or("--probe needs --window")?;
        let (count, first) = reader.probe(hwnd)?;
        println!(
            "textpattern elements: {count} | first: {first} | {} ms",
            started.elapsed().as_millis()
        );
        return Ok(());
    }
    if let Some(seconds) = key {
        // As a key would, with --window's first TextPattern standing in for
        // the focused element; the clipboard is watched for SECONDS first,
        // as the tray's worker watches it. Never copies.
        let hwnd = window.ok_or("--key needs --window")?;
        let until = Instant::now() + Duration::from_secs(seconds);
        while Instant::now() < until {
            reader.watch_clipboard();
            std::thread::sleep(Duration::from_millis(50));
        }
        let found = reader.decide(reader.window_pattern(hwnd), None)?;
        println!("{} | {} chars", found.how, found.text.chars().count());
        println!("{}", found.text);
        return Ok(());
    }
    let found = match window {
        Some(hwnd) => reader.window_selection(hwnd)?,
        None => reader.focused_selection()?,
    };
    let ms = started.elapsed().as_millis();
    match found {
        Some(found) => {
            println!(
                "{} | {} chars | {ms} ms",
                found.how,
                found.text.chars().count()
            );
            println!("{}", found.text);
        }
        None => println!("none | 0 chars | {ms} ms"),
    }
    Ok(())
}
