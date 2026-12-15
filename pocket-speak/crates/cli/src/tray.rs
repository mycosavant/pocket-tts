//! `pocket-speak tray`: the resident reader on Windows. One process, started
//! at logon, that is the reader (`serve`, the model kept loaded), holds the
//! read-aloud keys, and shows an icon in the notification area with a menu
//! and notes. Nothing it does starts another process, except Explorer for
//! "Open log folder".
//!
//! Threads: the UI thread owns the window, the icon, the keys and the menu;
//! a worker carries out [`Action`]s (reading the selection can wait on
//! another app for up to 2 s, which must not freeze the menu); the reader
//! runs `serve::serve`, restarted if it ends (`pocket-speak quit`, or
//! another reader held the pipe). Everything reaches the reader through its
//! pipe, as any client does, so hooks, WSL and `pocket-speak say` share it.
//!
//! Files: `run\tray.log` (the reader's and the tray's diagnostics, rotated
//! past 64 KiB, so under 128 KiB), `run\state.json` (one object, rewritten
//! in place). The config and auto-speak state are read on every action, so
//! an edit takes effect at the next key; `model` and `threads` at the next
//! reader start (`pocket-speak quit` restarts it).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
};
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_INFO, NIIF_NOSOUND, NIIF_WARNING,
    NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW, ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, HICON, HMENU,
    ICONINFO, KillTimer, MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, MSG,
    PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SW_SHOWNORMAL,
    SetForegroundWindow, SetTimer, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu,
    TranslateMessage, WM_APP, WM_COMMAND, WM_DESTROY, WM_HOTKEY, WM_LBUTTONUP, WM_NULL,
    WM_RBUTTONUP, WM_TIMER, WNDCLASSW,
};

use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetWindowThreadProcessId, WM_CLOSE,
};

use crate::actions::{self, Action, Desk, KEYS, Source};
use crate::kit::Kit;
use crate::serve::{self, Event, ServeOptions};

/// The window class, also how a test finds the window to post a key to.
pub const CLASS: &str = "pocket-speak-tray";
const WM_TRAY: u32 = WM_APP + 1;
const WM_WAKE: u32 = WM_APP + 2;
/// Menu command ids: actions from 100, voices from 200.
const CMD_VOICE: usize = 200;

pub struct TrayArgs {
    pub home: Option<PathBuf>,
    /// Hold no keys (for a second, test instance beside the real one).
    pub no_keys: bool,
    /// Ask the kit's running tray to quit, and wait for its process to exit.
    pub stop: bool,
}

pub fn parse_args(args: Vec<String>) -> Result<TrayArgs, String> {
    let mut tray = TrayArgs {
        home: None,
        no_keys: false,
        stop: false,
    };
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--home" => tray.home = Some(PathBuf::from(args.next().ok_or("--home needs a value")?)),
            "--no-keys" => tray.no_keys = true,
            "--stop" => tray.stop = true,
            other => return Err(format!("unknown tray argument {other:?}")),
        }
    }
    Ok(tray)
}

/// What the other threads tell the UI thread.
enum ToUi {
    State {
        speaking: bool,
        queued: usize,
    },
    Ready,
    Note {
        title: String,
        body: String,
        warning: bool,
    },
}

static WINDOW: AtomicIsize = AtomicIsize::new(0);
static QUITTING: AtomicBool = AtomicBool::new(false);
/// The worker's inbox, outside the UI state: a key pressed while the menu
/// is open (and the state borrowed) still gets through.
static WORKER: std::sync::OnceLock<Mutex<Sender<Action>>> = std::sync::OnceLock::new();

fn send_to_worker(action: Action) {
    if let Some(worker) = WORKER.get()
        && let Ok(worker) = worker.lock()
    {
        let _ = worker.send(action);
    }
}

fn wake() {
    let hwnd = WINDOW.load(Ordering::Acquire);
    if hwnd != 0 {
        // SAFETY: posting to our own window; a stale handle only fails.
        unsafe { PostMessageW(hwnd as HWND, WM_WAKE, 0, 0) };
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// Copies `text` into a fixed UTF-16 field, cut to fit with its NUL.
fn fill(field: &mut [u16], text: &str) {
    let units: Vec<u16> = text.encode_utf16().take(field.len() - 1).collect();
    field[..units.len()].copy_from_slice(&units);
    field[units.len()] = 0;
}

/// The tray window's title: one per kit, so `tray --stop` finds its own.
fn title(kit: &Kit) -> String {
    format!(
        "pocket-speak {}",
        crate::hook::short_hash(kit.root.to_string_lossy().to_lowercase().as_bytes())
    )
}

/// Whether the kit's tray has its window up.
pub fn running(kit: &Kit) -> bool {
    let class = wide(CLASS);
    let title = wide(&title(kit));
    // SAFETY: NUL-terminated strings.
    !unsafe { FindWindowW(class.as_ptr(), title.as_ptr()) }.is_null()
}

/// `tray --stop`: closes the kit's tray (as its menu's Quit does) and waits
/// up to 8 s for its process to exit. Not running is not an error.
fn stop(kit: &Kit) -> Result<(), String> {
    let class = wide(CLASS);
    let title = wide(&title(kit));
    // SAFETY: NUL-terminated strings; the process handle is closed below.
    unsafe {
        let hwnd = FindWindowW(class.as_ptr(), title.as_ptr());
        if hwnd.is_null() {
            println!("not running");
            return Ok(());
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        PostMessageW(hwnd, WM_CLOSE, 0, 0);
        if process.is_null() {
            return Err(format!("cannot wait for the tray (pid {pid})"));
        }
        let waited = WaitForSingleObject(process, 8000);
        CloseHandle(process);
        if waited != WAIT_OBJECT_0 {
            return Err(format!("the tray (pid {pid}) did not exit within 8 s"));
        }
    }
    println!("stopped");
    Ok(())
}

pub fn run(args: TrayArgs) -> Result<(), String> {
    let kit = Kit::locate(args.home)?;
    if args.stop {
        return stop(&kit);
    }
    std::fs::create_dir_all(kit.run_dir())
        .map_err(|e| format!("{}: {e}", kit.run_dir().display()))?;
    let log =
        crate::caplog::Rotating::open(&kit.run_dir().join("tray.log"), crate::caplog::LOG_MAX)
            .map_err(|e| format!("tray.log: {e}"))?;
    crate::set_log(Box::new(log));

    // One tray per kit.
    let name = wide(&format!("Local\\{}", title(&kit).replace(' ', "-")));
    // SAFETY: a named mutex held (by leaking its handle) for the process's life.
    let mutex = unsafe { CreateMutexW(std::ptr::null(), 1, name.as_ptr()) };
    // SAFETY: plain FFI.
    if mutex.is_null() || unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        crate::log("pocket-speak: tray: another tray is running for this kit; exiting");
        if !mutex.is_null() {
            // SAFETY: ours to close.
            unsafe { CloseHandle(mutex) };
        }
        return Ok(());
    }

    let config = kit.config();
    let no_keys = args.no_keys || config.get("keys") == Some("off");
    if config.null_output() {
        // SAFETY: no other thread is running yet.
        unsafe { std::env::set_var("POCKET_SPEAK_OUTPUT", "null") };
    }
    crate::log(&format!(
        "pocket-speak: tray {} starting for {} (pid {})",
        crate::version(),
        kit.root.display(),
        std::process::id()
    ));

    let (to_ui, from_others) = mpsc::channel::<ToUi>();
    let (to_worker, worker_inbox) = mpsc::channel::<Action>();

    // A reader already on the pipe (one speak.ps1 started) gives way: the
    // tray's own keeps the model loaded and reports to the icon.
    if let Ok(reply) = serve::request(&kit.socket(), "quit", "", Duration::ZERO) {
        crate::log(&format!(
            "pocket-speak: tray: asked the running reader to quit: {reply}"
        ));
    }

    let reader_kit = kit.clone();
    let reader_ui = to_ui.clone();
    let reader = std::thread::spawn(move || reader_loop(reader_kit, reader_ui));

    let worker_kit = kit.clone();
    let worker_ui = to_ui.clone();
    let worker = std::thread::spawn(move || worker_loop(worker_kit, worker_inbox, worker_ui));

    let _ = WORKER.set(Mutex::new(to_worker.clone()));
    drop(to_ui);
    let result = ui_loop(&kit, no_keys, from_others);

    QUITTING.store(true, Ordering::Release);
    drop(to_worker);
    let _ = serve::request(&kit.socket(), "quit", "", Duration::ZERO);
    let deadline = Instant::now() + Duration::from_secs(3);
    while !(reader.is_finished() && worker.is_finished()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    crate::log("pocket-speak: tray: quit");
    result
}

/// Runs the reader, again whenever it ends, until the tray quits.
fn reader_loop(kit: Kit, to_ui: Sender<ToUi>) {
    let mut failures = 0u32;
    while !QUITTING.load(Ordering::Acquire) {
        let config = kit.config();
        let ready = Arc::new(AtomicBool::new(false));
        let events: serve::Events = {
            let to_ui = Mutex::new(to_ui.clone());
            let ready = ready.clone();
            Arc::new(move |event: Event<'_>| {
                let message = match event {
                    Event::Ready => {
                        ready.store(true, Ordering::Release);
                        ToUi::Ready
                    }
                    Event::State { speaking, queued } => ToUi::State { speaking, queued },
                    Event::Failed(e) => ToUi::Note {
                        title: "Read aloud failed".into(),
                        body: e.to_string(),
                        warning: true,
                    },
                };
                if let Ok(to_ui) = to_ui.lock() {
                    let _ = to_ui.send(message);
                }
                wake();
            })
        };
        let options = ServeOptions {
            socket: kit.socket(),
            state: Some(kit.state_file()),
            // Resident: the model stays loaded.
            idle_exit: None,
            model: config.model(),
            model_dir: None,
            voice: config.voice(),
            threads: config.threads(),
            quantize: true,
            max_queue: config.queue_max(),
            on_error: None,
            log: None,
            events: Some(events),
            watch_selections: None,
        };
        let result = serve::serve(options);
        if QUITTING.load(Ordering::Acquire) {
            break;
        }
        let pause = match result {
            Ok(()) if ready.load(Ordering::Acquire) => {
                crate::log("pocket-speak: tray: the reader ended; starting it again");
                failures = 0;
                Duration::from_millis(200)
            }
            // The lock was held: another reader has the pipe. Wait for it.
            Ok(()) => Duration::from_secs(3),
            Err(e) => {
                failures += 1;
                crate::log(&format!("pocket-speak: tray: the reader failed: {e}"));
                if failures == 1 {
                    let _ = to_ui.send(ToUi::Note {
                        title: "The reader did not start".into(),
                        body: e.lines().next().unwrap_or("").to_string(),
                        warning: true,
                    });
                    wake();
                }
                Duration::from_secs(30)
            }
        };
        let until = Instant::now() + pause;
        while Instant::now() < until && !QUITTING.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// The platform under the actions, on the worker thread.
struct WinDesk {
    reader: crate::selection::Reader,
    to_ui: Sender<ToUi>,
}

impl Desk for WinDesk {
    fn selection(&mut self, copy_key: Option<&str>) -> Result<(String, String), String> {
        self.reader
            .selection(copy_key)
            .map(|found| (found.text, found.how))
    }
    fn clipboard(&mut self) -> Result<String, String> {
        self.reader.clipboard()
    }
    fn note(&mut self, title: &str, body: &str) {
        let warning = title.contains("failed") || title.starts_with("Could not");
        let _ = self.to_ui.send(ToUi::Note {
            title: title.into(),
            body: body.into(),
            warning,
        });
        wake();
    }
    /// On a short thread of its own in a single-threaded apartment, as
    /// ShellExecute asks (the worker's is multithreaded, for UI Automation).
    fn open_folder(&mut self, path: &std::path::Path) {
        let verb = wide("open");
        let file = wide(&path.to_string_lossy());
        std::thread::spawn(move || {
            use windows::Win32::System::Com::{
                COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
            };
            // SAFETY: COM joined and left on this thread; NUL-terminated
            // strings for the call's duration.
            unsafe {
                let joined =
                    CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_ok();
                ShellExecuteW(
                    std::ptr::null_mut(),
                    verb.as_ptr(),
                    file.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    SW_SHOWNORMAL,
                );
                if joined {
                    CoUninitialize();
                }
            }
        });
    }
}

fn worker_loop(kit: Kit, inbox: Receiver<Action>, to_ui: Sender<ToUi>) {
    let mut desk = WinDesk {
        reader: crate::selection::Reader::new(),
        to_ui,
    };
    loop {
        desk.reader.watch_clipboard();
        match inbox.recv_timeout(Duration::from_millis(200)) {
            Ok(action) => {
                crate::log(&format!("pocket-speak: tray: {action:?}"));
                actions::perform(&kit, &mut desk, &action);
            }
            Err(mpsc::RecvTimeoutError::Timeout) if !QUITTING.load(Ordering::Acquire) => {}
            Err(_) => break,
        }
    }
}

/// The UI thread's state, for the window procedure.
struct Ui {
    kit: Kit,
    hwnd: HWND,
    icons: [HICON; 3],
    speaking: bool,
    queued: usize,
    ready: bool,
    notes: bool,
    inbox: Receiver<ToUi>,
    taskbar_created: u32,
    /// Menu command id to action.
    commands: Vec<(usize, Action)>,
}

thread_local! {
    static UI: std::cell::RefCell<Option<Ui>> = const { std::cell::RefCell::new(None) };
}

fn ui_loop(kit: &Kit, no_keys: bool, inbox: Receiver<ToUi>) -> Result<(), String> {
    let class = wide(CLASS);
    // SAFETY: registering a class and making a hidden window of it, on this thread.
    let hwnd = unsafe {
        let instance = GetModuleHandleW(std::ptr::null());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        let title = wide(&title(kit));
        CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        return Err(format!(
            "CreateWindowEx: {}",
            std::io::Error::last_os_error()
        ));
    }
    WINDOW.store(hwnd as isize, Ordering::Release);
    let taskbar = wide("TaskbarCreated");
    // SAFETY: a NUL-terminated name.
    let taskbar_created = unsafe { RegisterWindowMessageW(taskbar.as_ptr()) };

    let ui = Ui {
        kit: kit.clone(),
        hwnd,
        icons: [
            icon(0x80, 0x80, 0x80),
            icon(0x2f, 0x6f, 0xd0),
            icon(0x2e, 0xa0, 0x43),
        ],
        speaking: false,
        queued: 0,
        ready: false,
        notes: kit.config().notes(),
        inbox,
        taskbar_created,
        commands: Vec::new(),
    };
    let _ = ui.add_icon();
    UI.with(|cell| *cell.borrow_mut() = Some(ui));

    if no_keys {
        crate::log("pocket-speak: tray: --no-keys: holding no keys");
    } else {
        let missing = take_keys(hwnd, true);
        if !missing.is_empty() {
            with_ui(|ui| {
                ui.note(
                    "Some read-aloud keys are taken",
                    &format!(
                        "{}: another program holds them. The tray keeps trying.",
                        missing.join(", ")
                    ),
                    true,
                )
            });
            // SAFETY: a timer on our own window.
            unsafe { SetTimer(hwnd, KEY_TIMER, 10_000, None) };
        }
    }

    // SAFETY: a standard message loop on the window's thread.
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if !no_keys {
            for (index, held) in HELD.iter().enumerate() {
                if held.load(Ordering::Acquire) {
                    UnregisterHotKey(hwnd, index as i32 + 1);
                }
            }
        }
    }
    UI.with(|cell| {
        if let Some(ui) = cell.borrow_mut().take() {
            ui.remove_icon();
            for icon in ui.icons {
                // SAFETY: icons we made.
                unsafe { DestroyIcon(icon) };
            }
        }
    });
    WINDOW.store(0, Ordering::Release);
    Ok(())
}

/// Which of [`KEYS`] this tray holds.
static HELD: [AtomicBool; KEYS.len()] = [const { AtomicBool::new(false) }; KEYS.len()];
const KEY_TIMER: usize = 1;
const ICON_TIMER: usize = 2;

/// Registers the keys not yet held; returns the names of those still
/// missing (another program has them: hotkeys.ps1, say, until it stops).
fn take_keys(hwnd: HWND, say_why: bool) -> Vec<&'static str> {
    let mut missing = Vec::new();
    for (index, key) in KEYS.iter().enumerate() {
        if HELD[index].load(Ordering::Acquire) {
            continue;
        }
        // SAFETY: our window, an id per key.
        let ok =
            unsafe { RegisterHotKey(hwnd, index as i32 + 1, key.modifiers | MOD_NOREPEAT, key.vk) };
        if ok != 0 {
            HELD[index].store(true, Ordering::Release);
            crate::log(&format!("pocket-speak: tray: holding {}", key.name));
        } else {
            if say_why {
                let e = std::io::Error::last_os_error();
                crate::log(&format!(
                    "pocket-speak: tray: could not take {}: {e}",
                    key.name
                ));
            }
            missing.push(key.name);
        }
    }
    missing
}

fn with_ui<R>(f: impl FnOnce(&mut Ui) -> R) -> Option<R> {
    UI.with(|cell| cell.try_borrow_mut().ok()?.as_mut().map(f))
}

impl Ui {
    fn data(&self) -> NOTIFYICONDATAW {
        // SAFETY: a plain C struct, zero is a valid start.
        let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = self.hwnd;
        data.uID = 1;
        data
    }

    fn tip(&self) -> String {
        let state = if !self.ready {
            "loading the voice".to_string()
        } else if self.speaking && self.queued > 0 {
            format!("reading, {} waiting", self.queued)
        } else if self.speaking {
            "reading".to_string()
        } else {
            "idle".to_string()
        };
        let auto = if self.kit.auto() {
            if self.kit.config().auto_full() {
                "auto-read on (whole replies)"
            } else {
                "auto-read on (first paragraph)"
            }
        } else {
            "auto-read off"
        };
        format!("Read aloud: {state}; {auto}")
    }

    fn current_icon(&self) -> HICON {
        if self.speaking {
            self.icons[2]
        } else if self.kit.auto() {
            self.icons[1]
        } else {
            self.icons[0]
        }
    }

    fn add_icon(&self) -> bool {
        let mut data = self.data();
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
        data.uCallbackMessage = WM_TRAY;
        data.hIcon = self.current_icon();
        fill(&mut data.szTip, &self.tip());
        // SAFETY: a filled-in NOTIFYICONDATAW.
        let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &data) };
        if ok != 0 {
            crate::log("pocket-speak: tray: icon added");
        } else {
            // Early at logon the taskbar may not take it yet: try again.
            crate::log("pocket-speak: tray: icon not added; retrying every 2 s");
            // SAFETY: a timer on our own window.
            unsafe { SetTimer(self.hwnd, ICON_TIMER, 2000, None) };
        }
        ok != 0
    }

    fn refresh(&self) {
        let mut data = self.data();
        data.uFlags = NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        data.hIcon = self.current_icon();
        fill(&mut data.szTip, &self.tip());
        // SAFETY: as above.
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }

    fn remove_icon(&self) {
        let data = self.data();
        // SAFETY: as above.
        unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
    }

    /// A balloon (a toast on Windows 10 and 11), with no sound; with
    /// `notes=off`, only the log.
    fn note(&self, title: &str, body: &str, warning: bool) {
        crate::log(&format!("pocket-speak: note: {title}: {body}"));
        if !self.notes {
            return;
        }
        let mut data = self.data();
        data.uFlags = NIF_INFO;
        fill(&mut data.szInfoTitle, title);
        fill(&mut data.szInfo, if body.is_empty() { " " } else { body });
        data.dwInfoFlags = (if warning { NIIF_WARNING } else { NIIF_INFO }) | NIIF_NOSOUND;
        // SAFETY: as above.
        if unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) } == 0 {
            crate::log("pocket-speak: tray: the note was not shown");
        }
    }

    fn drain(&mut self) {
        while let Ok(message) = self.inbox.try_recv() {
            match message {
                ToUi::State { speaking, queued } => {
                    self.speaking = speaking;
                    self.queued = queued;
                }
                ToUi::Ready => {
                    self.ready = true;
                    crate::log("pocket-speak: tray: the reader is ready");
                }
                ToUi::Note {
                    title,
                    body,
                    warning,
                } => self.note(&title, &body, warning),
            }
        }
        self.notes = self.kit.config().notes();
        self.refresh();
    }

    /// Builds the menu, its command ids in `commands`; [`track`] shows it.
    fn menu(&mut self) -> HMENU {
        self.commands.clear();
        let config = self.kit.config();
        let auto = self.kit.auto();
        let full = config.auto_full();
        // SAFETY: menus made, shown and destroyed here, on the window's thread.
        unsafe {
            let menu = CreatePopupMenu();
            let mut next = 100;
            let mut item = |ui: &mut Ui, menu: HMENU, flags: u32, label: &str, action: Action| {
                let label = match actions::key_for(&action) {
                    Some(key) => format!("{label}\t{key}"),
                    None => label.to_string(),
                };
                let text = wide(&label);
                AppendMenuW(menu, MF_STRING | flags, next, text.as_ptr());
                ui.commands.push((next, action));
                next += 1;
            };
            // No "read the selection": opening this menu moves the focus to
            // the taskbar, so there is no selection to read. F10 does it.
            item(
                self,
                menu,
                0,
                "Read the clipboard",
                Action::Read(Source::Clipboard),
            );
            item(
                self,
                menu,
                0,
                "Read the last Claude reply",
                Action::Read(Source::Claude),
            );
            let idle = if self.speaking { 0 } else { MF_GRAYED };
            item(self, menu, idle, "Stop", Action::Stop);
            item(self, menu, idle, "Skip to the next", Action::Skip);
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            item(
                self,
                menu,
                if auto { MF_CHECKED } else { 0 },
                "Read Claude replies as they land",
                Action::AutoToggle,
            );
            item(
                self,
                menu,
                if full { 0 } else { MF_CHECKED },
                "Only their first paragraph",
                Action::AutoLengthToggle,
            );
            let voices = CreatePopupMenu();
            let current = crate::cli::current_voice(&self.kit);
            let model_dir = self.kit.model_dir(&config.model());
            let mut any = false;
            for (index, (id, name)) in self.kit.voices().into_iter().enumerate() {
                if !crate::voice_path(&model_dir, &id).exists() {
                    continue;
                }
                any = true;
                let flags = MF_STRING | if id == current { MF_CHECKED } else { 0 };
                let text = wide(&name);
                AppendMenuW(voices, flags, CMD_VOICE + index, text.as_ptr());
                self.commands.push((CMD_VOICE + index, Action::Voice(id)));
            }
            let voice_label = wide("Voice");
            AppendMenuW(
                menu,
                MF_POPUP | if any { 0 } else { MF_GRAYED },
                voices as usize,
                voice_label.as_ptr(),
            );
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            // Which build is running, for a deploy to check: not a command.
            let version = wide(&format!("pocket-speak {}", crate::version()));
            AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, version.as_ptr());
            item(self, menu, 0, "Open the log folder", Action::OpenLogs);
            item(self, menu, 0, "Quit", Action::Quit);
            menu
        }
    }

    /// The action of the menu command `chosen`.
    fn command(&self, chosen: usize) -> Option<Action> {
        self.commands
            .iter()
            .find(|(id, _)| *id == chosen)
            .map(|(_, action)| action.clone())
    }
}

/// Shows `menu` at the cursor, returns the command chosen (0: none), and
/// destroys it. Called with the UI state not borrowed: the menu runs its
/// own message loop, in which a wake or Explorer's TaskbarCreated must be
/// handled as it comes.
fn track(hwnd: HWND, menu: HMENU) -> usize {
    // SAFETY: a menu made on this thread, shown and destroyed here.
    unsafe {
        let mut point = POINT { x: 0, y: 0 };
        GetCursorPos(&mut point);
        // The menu closes when clicked away from only if the window is
        // in the foreground (a documented quirk), hence the dance.
        SetForegroundWindow(hwnd);
        let chosen = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
            point.x,
            point.y,
            0,
            hwnd,
            std::ptr::null(),
        );
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        chosen as usize
    }
}

/// Whether the menu is up: a click on the icon meanwhile opens no second.
static MENU_OPEN: AtomicBool = AtomicBool::new(false);

fn act(hwnd: HWND, action: Action) {
    if action == Action::Quit {
        QUITTING.store(true, Ordering::Release);
        // SAFETY: our window, on its thread.
        unsafe { DestroyWindow(hwnd) };
        return;
    }
    send_to_worker(action);
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_HOTKEY => {
            let index = wparam.wrapping_sub(1);
            if let Some(key) = KEYS.get(index) {
                crate::log(&format!("pocket-speak: tray: key {}", key.name));
                act(hwnd, key.action.clone());
            }
            0
        }
        WM_TRAY => {
            let event = (lparam & 0xFFFF) as u32;
            if (event == WM_RBUTTONUP || event == WM_LBUTTONUP)
                && !MENU_OPEN.swap(true, Ordering::AcqRel)
            {
                // Built with the state borrowed, shown without: see `track`.
                if let Some(menu) = with_ui(|ui| ui.menu()) {
                    let chosen = track(hwnd, menu);
                    if let Some(Some(action)) = with_ui(|ui| ui.command(chosen)) {
                        act(hwnd, action);
                    }
                }
                MENU_OPEN.store(false, Ordering::Release);
                with_ui(|ui| ui.drain());
            }
            0
        }
        WM_WAKE => {
            with_ui(|ui| ui.drain());
            0
        }
        WM_COMMAND => 0,
        WM_TIMER if wparam == ICON_TIMER => {
            // NIM_DELETE first: an icon half-added must not be added twice.
            let added = with_ui(|ui| {
                ui.remove_icon();
                ui.add_icon()
            });
            if added == Some(true) {
                // SAFETY: our timer.
                unsafe { KillTimer(hwnd, ICON_TIMER) };
            }
            0
        }
        WM_TIMER if wparam == KEY_TIMER => {
            let before = HELD.iter().filter(|h| h.load(Ordering::Acquire)).count();
            let missing = take_keys(hwnd, false);
            if missing.is_empty() {
                // SAFETY: our timer.
                unsafe { KillTimer(hwnd, KEY_TIMER) };
            }
            if HELD.iter().filter(|h| h.load(Ordering::Acquire)).count() > before {
                with_ui(|ui| {
                    let note = if missing.is_empty() {
                        "All the read-aloud keys are the tray's now.".to_string()
                    } else {
                        format!("Still taken: {}.", missing.join(", "))
                    };
                    ui.note("Read-aloud keys taken", &note, false)
                });
            }
            0
        }
        WM_DESTROY => {
            // The icon goes while the window still exists (the state may be
            // borrowed by an open menu, so not through it).
            // SAFETY: a plain C struct naming our icon; ends the message loop.
            unsafe {
                let mut data: NOTIFYICONDATAW = std::mem::zeroed();
                data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
                data.hWnd = hwnd;
                data.uID = 1;
                Shell_NotifyIconW(NIM_DELETE, &data);
                PostQuitMessage(0);
            }
            0
        }
        _ => {
            if with_ui(|ui| msg == ui.taskbar_created) == Some(true) {
                // Explorer restarted: the icon is gone with it.
                with_ui(|ui| ui.add_icon());
                return 0;
            }
            // SAFETY: the default for everything else.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

/// A small speech-bubble icon in one colour, drawn at run time (the binary
/// carries no resources): grey idle, blue with auto-read on, green reading.
fn icon(red: u8, green: u8, blue: u8) -> HICON {
    const SIZE: i32 = 32;
    // SAFETY: a 32-bit top-down DIB we write within its bounds, made into an
    // icon (which copies the bitmaps), then freed.
    unsafe {
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: SIZE,
            biHeight: -SIZE,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let color = CreateDIBSection(
            std::ptr::null_mut(),
            &info,
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        );
        if color.is_null() || bits.is_null() {
            return std::ptr::null_mut();
        }
        let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), (SIZE * SIZE) as usize);
        for y in 0..SIZE {
            for x in 0..SIZE {
                let alpha = bubble_alpha(x as f32 + 0.5, y as f32 + 0.5);
                let a = (alpha * 255.0) as u32;
                // BGRA, the colour not premultiplied.
                pixels[(y * SIZE + x) as usize] =
                    (a << 24) | ((red as u32) << 16) | ((green as u32) << 8) | blue as u32;
            }
        }
        let mask_bits = vec![0u8; (SIZE * SIZE / 8) as usize];
        let mask = CreateBitmap(SIZE, SIZE, 1, 1, mask_bits.as_ptr().cast());
        let info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        };
        let icon = CreateIconIndirect(&info);
        DeleteObject(color);
        DeleteObject(mask);
        icon
    }
}

/// Coverage of a round bubble with a tail at the lower left, and three
/// dots cut out of it, at pixel centre (x, y) of a 32-pixel square.
fn bubble_alpha(x: f32, y: f32) -> f32 {
    let edge = |d: f32| (0.5 - d).clamp(0.0, 1.0);
    // The bubble: an ellipse.
    let (cx, cy, rx, ry) = (16.0, 14.0, 14.5, 11.5);
    let d = (((x - cx) / rx).powi(2) + ((y - cy) / ry).powi(2)).sqrt();
    let mut a = edge((d - 1.0) * rx.min(ry));
    // The tail: a triangle down to the lower left.
    let inside_tail = y > 20.0
        && y < 30.0
        && x > 5.0
        && x < 14.0
        && (x - 5.0) > (y - 20.0) * 0.1
        && (14.0 - x) > (y - 20.0) * 0.9;
    if inside_tail {
        a = 1.0;
    }
    // Three dots, transparent.
    for dot_x in [9.0, 16.0, 23.0] {
        let r = ((x - dot_x).powi(2) + (y - 14.0).powi(2)).sqrt();
        a *= 1.0 - edge(r - 2.4);
    }
    a
}
