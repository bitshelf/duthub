use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetObjectW, HBITMAP, HBRUSH, HGDIOBJ,
    SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Controls::{LIM_SMALL, LoadIconMetric};
use windows::Win32::UI::Shell::{
    NIF_GUID, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_NONE,
    NIIF_RESPECT_QUIET_TIME, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETFOCUS, NIM_SETVERSION,
    NIN_BALLOONHIDE, NIN_BALLOONTIMEOUT, NIN_BALLOONUSERCLICK, NIN_SELECT, NOTIFYICON_VERSION_4,
    NOTIFYICONDATAW, NOTIFYICONIDENTIFIER, QUNS_ACCEPTS_NOTIFICATIONS, QUNS_QUIET_TIME,
    SHQueryUserNotificationState, Shell_NotifyIconGetRect, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DI_NORMAL, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, DrawIconEx, FLASHW_ALL, FLASHW_STOP,
    FLASHW_TIMERNOFG, FLASHWINFO, FlashWindowEx, GetCursorPos, GetIconInfo, GetMenuItemCount,
    GetMenuItemID, GetMessageW, HCURSOR, HICON, HMENU, ICONINFO, IsIconic, IsWindow,
    IsWindowVisible, KillTimer, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage,
    PostThreadMessageW, RegisterClassW, RegisterWindowMessageW, SPI_GETCLIENTAREAANIMATION,
    SW_HIDE, SW_SHOW, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetForegroundWindow, SetTimer,
    ShowWindowAsync, SystemParametersInfoW, TPM_BOTTOMALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenuEx, TranslateMessage, WM_APP, WM_CANCELMODE, WM_CONTEXTMENU, WM_DESTROY,
    WM_LBUTTONUP, WM_NULL, WM_QUIT, WM_RBUTTONUP, WM_SETTINGCHANGE, WM_TIMER, WNDCLASS_STYLES,
    WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{BOOL, GUID, PCWSTR};

use crate::tray::{
    self as tray_ui, FLASH_INTERVAL_MS, FLASH_MAX_MS, NotificationGate, SHAKE_INTERVAL_MS,
    TrayBackend, TrayError, TrayEvent, TrayNotification, TrayNotifyLevel, TrayOptions, TrayProbe,
};
use crate::window::WindowHandle;

/// Tray icon resource id (`assets/images/app-icon.ico`). `build.rs` embeds it as ID 1.
const RESOURCE_APP_ICON: u16 = 1;
/// Alert icon resource id expected from `assets/images/tray-alert.ico`, ID 2.
///
/// That resource is **not embedded yet** (`build.rs` only ships ID 1), so
/// [`load_alert_icon`] currently falls back to a private copy of the system
/// warning icon; the resource wins automatically once it exists.
const RESOURCE_ALERT_ICON: u16 = 2;

/// Icon callback message (`NOTIFYICON_VERSION_4` event packing).
const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
/// Re-aligns the shell with the shared desired state and drains pending
/// commands. Idempotent, so it is safe to post liberally.
const WM_TRAY_POKE: u32 = WM_APP + 2;

/// Blink timer id.
const FLASH_TIMER_ID: usize = 1;

/// `NIN_KEYSELECT` is not exported by `windows 0.62.2`; the value is stable in
/// `shellapi.h` (`NIN_SELECT + 1`).
const NIN_KEYSELECT: u32 = 1025;

/// Character budgets: the shell stores the title in a 64-unit buffer and the
/// body in a 256-unit buffer, both including the terminating NUL.
const TITLE_MAX_UNITS: usize = 48;
const BODY_MAX_UNITS: usize = 200;
const TIP_MAX_UNITS: usize = 127;

/// How long a caller waits for the tray thread to answer one command. The tray
/// thread answers immediately unless it is inside the popup-menu modal loop,
/// which still dispatches posted messages — so this only trips if the thread is
/// wedged.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(2);
/// Upper bound for tray thread start-up.
const INIT_TIMEOUT: Duration = Duration::from_secs(5);
/// Upper bound for joining the tray thread during shutdown.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);
/// Cap on the pending UI event queue; events are idempotent hints, so dropping
/// the oldest under a flood is safe.
const MAX_EVENTS: usize = 64;

/// A tray icon, the thread that owns it and the main window handle.
///
/// Dropping the handle removes the icon and stops the tray thread; `remove` is
/// idempotent so an explicit call before the process exits is also fine.
#[derive(Debug)]
pub struct TrayHandle {
    main_hwnd: isize,
    enabled: bool,
    shared: Arc<Shared>,
    commands: Option<Sender<TrayCommand>>,
    thread: Mutex<Option<JoinHandle<()>>>,
    done: Mutex<Option<Receiver<()>>>,
}

#[derive(Debug)]
struct Shared {
    guid: GUID,
    tray_hwnd: AtomicIsize,
    tray_tid: AtomicU32,
    taskbar_created_msg: AtomicU32,
    icon_added: AtomicBool,
    version_4: AtomicBool,
    alerting: AtomicBool,
    balloons_sent: AtomicU32,
    quit_requested: AtomicBool,
    removed: AtomicBool,
    tooltip: Mutex<String>,
    /// Popup-menu labels `(show, quit)`, read on every popup so a language
    /// switch after [`install`] does not leave the menu in the old language.
    menu_labels: Mutex<(String, String)>,
    events: Mutex<VecDeque<TrayEvent>>,
}

impl Shared {
    fn new(guid: GUID, tooltip: String, menu_labels: (String, String)) -> Self {
        Self {
            guid,
            tray_hwnd: AtomicIsize::new(0),
            tray_tid: AtomicU32::new(0),
            taskbar_created_msg: AtomicU32::new(0),
            icon_added: AtomicBool::new(false),
            version_4: AtomicBool::new(false),
            alerting: AtomicBool::new(false),
            balloons_sent: AtomicU32::new(0),
            quit_requested: AtomicBool::new(false),
            removed: AtomicBool::new(false),
            tooltip: Mutex::new(tooltip),
            menu_labels: Mutex::new(menu_labels),
            events: Mutex::new(VecDeque::new()),
        }
    }
}

/// Work the UI thread hands to the tray thread.
enum TrayCommand {
    SetIconVisible {
        visible: bool,
        reply: SyncSender<Result<(), String>>,
    },
    SetTooltip {
        text: String,
    },
    SetAlert {
        alerting: bool,
    },
    Notify {
        notification: TrayNotification,
    },
    Remove {
        reply: SyncSender<()>,
    },
}

/// State owned by the tray thread (and by the `WndProc` that runs on it).
struct TrayCtx {
    shared: Arc<Shared>,
    base_icon: HICON,
    shake_icons: [Option<HICON>; 2],
    alert_icon: Option<HICON>,
    flash_started: Mutex<Option<Instant>>,
    flash_step: AtomicU32,
    commands: Mutex<Option<Receiver<TrayCommand>>>,
    menu_active: AtomicBool,
}

thread_local! {
    /// Set on the tray thread before the host window exists. Cloned out before
    /// use so no borrow guard is ever held across a call that can pump messages
    /// (`TrackPopupMenuEx` re-enters the `WndProc`).
    static TRAY_CTX: RefCell<Option<Rc<TrayCtx>>> = const { RefCell::new(None) };
}

/// Whether the process was started with `--self-test`.
///
/// The smoke test renders a few frames and exits; it must not leave a
/// notification icon behind, so `install_with_handle` refuses to start a tray thread in
/// that mode and returns an inert handle instead.
#[must_use]
pub fn self_test_requested() -> bool {
    std::env::args_os().any(|arg| arg.to_str() == Some("--self-test"))
}

/// Installs the tray host and returns a handle for the main window.
///
/// Only the window handle is taken from `window`; no icon is created yet (see
/// Install the Windows notification-area tray icon attached to `handle`.
pub fn install_with_handle(
    handle: WindowHandle,
    options: TrayOptions,
) -> Result<TrayHandle, TrayError> {
    install_with_hwnd(handle.raw(), options)
}

/// Low-level installer taking a raw `HWND` integer (tests and [`install_with_handle`]).
#[doc(hidden)]
pub fn install_with_hwnd(main_hwnd: isize, options: TrayOptions) -> Result<TrayHandle, TrayError> {
    if main_hwnd == 0 {
        return Err(TrayError::WindowCreate(
            "main window handle is null".to_string(),
        ));
    }
    let exe_path =
        std::env::current_exe().map_or_default(|path| path.to_string_lossy().into_owned());
    let guid = guid_from_bytes(tray_ui::identity_guid_bytes(&exe_path));
    let shared = Arc::new(Shared::new(
        guid,
        options.tooltip,
        (options.show_label, options.quit_label),
    ));

    if self_test_requested() {
        // --self-test only renders frames; installing a tray would leave an
        // icon behind after the test process exits.
        eprintln!("[tray] --self-test: tray installation skipped");
        return Ok(TrayHandle {
            main_hwnd,
            enabled: false,
            shared,
            commands: None,
            thread: Mutex::new(None),
            done: Mutex::new(None),
        });
    }

    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let (done_tx, done_rx) = mpsc::sync_channel(1);
    let thread_shared = Arc::clone(&shared);
    let spawned = std::thread::Builder::new()
        .name("duthub-tray".to_string())
        .spawn(move || tray_thread_main(&thread_shared, cmd_rx, &ready_tx, &done_tx));
    let thread = match spawned {
        Ok(thread) => thread,
        Err(err) => return Err(TrayError::ThreadSpawn(err.to_string())),
    };

    match ready_rx.recv_timeout(INIT_TIMEOUT) {
        Ok(Ok(())) => Ok(TrayHandle {
            main_hwnd,
            enabled: true,
            shared,
            commands: Some(cmd_tx),
            thread: Mutex::new(Some(thread)),
            done: Mutex::new(Some(done_rx)),
        }),
        Ok(Err(err)) => {
            let _ = thread.join();
            Err(err)
        }
        Err(err) => {
            // The thread never reported readiness. Ask it to stop and give it a
            // bounded chance to exit, so no bare thread is left behind.
            let tid = shared.tray_tid.load(Ordering::SeqCst);
            if tid != 0 {
                // SAFETY: `tid` is the Win32 thread id published by the tray thread
                // before entering its message loop; `PostThreadMessageW` safely
                // returns an error if the thread has already exited.
                unsafe {
                    let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
                }
            }
            if done_rx.recv_timeout(SHUTDOWN_TIMEOUT).is_ok() {
                let _ = thread.join();
            } else {
                eprintln!("[tray] tray thread did not shut down after init failure: {err}");
            }
            Err(TrayError::WindowCreate(format!(
                "tray initialisation did not complete: {err}"
            )))
        }
    }
}

fn guid_from_bytes(bytes: [u8; 16]) -> GUID {
    GUID::from_u128(u128::from_be_bytes(bytes))
}

impl TrayHandle {
    /// Hides the main window and shows the notification icon.
    ///
    /// Returns `false` when the icon could not be added; in that case the
    /// window is **left visible** (the icon is added before the window is
    /// hidden), so the caller must not mark the app as hidden.
    pub fn hide_main(&self) -> bool {
        if !self.enabled || !self.main_window_valid() {
            return false;
        }
        // Add the icon first: if the shell refuses it, nothing was hidden yet
        // and the "no hidden window without a way back" invariant holds without
        // an asynchronous rollback.
        if !self.set_icon_visible(true) {
            return false;
        }
        // SAFETY: `main_window_valid()` verified the HWND is live; `ShowWindowAsync`
        // is safe to call from any thread and posts the hide command asynchronously.
        unsafe {
            let _ = ShowWindowAsync(self.main_window(), SW_HIDE);
        }
        true
    }

    /// Shows the main window again.
    ///
    /// Uses `SW_SHOW`, not `SW_SHOWNORMAL`: the latter restores the original
    /// size and would drop a maximized window back to windowed.
    pub fn show_main(&self) -> bool {
        if !self.enabled || !self.main_window_valid() {
            return false;
        }
        // SAFETY: `main_window_valid()` verified the HWND is live; `ShowWindowAsync`
        // is thread-safe and posts the show command asynchronously.
        unsafe {
            let _ = ShowWindowAsync(self.main_window(), SW_SHOW);
        }
        true
    }

    /// Whether the main window is currently visible.
    pub fn main_visible(&self) -> bool {
        // SAFETY: `main_window_valid()` checked the HWND is non-null and valid;
        // `IsWindowVisible` is safe for any HWND and returns `FALSE` if destroyed concurrently.
        self.main_window_valid() && unsafe { IsWindowVisible(self.main_window()).as_bool() }
    }

    /// Whether the main window is currently minimized to the taskbar.
    pub fn main_minimized(&self) -> bool {
        // SAFETY: `main_window_valid()` checked the HWND is non-null and valid;
        // `IsIconic` is safe for any HWND and returns `FALSE` if destroyed concurrently.
        self.main_window_valid() && unsafe { IsIconic(self.main_window()).as_bool() }
    }

    /// Flashes the main window's taskbar button until the window comes to
    /// the foreground, and shakes the system-tray icon concurrently.
    pub fn flash_taskbar(&self) {
        self.set_alert(true);
        if !self.main_window_valid() {
            return;
        }
        let info = FLASHWINFO {
            cbSize: u32::try_from(std::mem::size_of::<FLASHWINFO>())
                .expect("the fixed Win32 structure size fits in u32"),
            hwnd: self.main_window(),
            dwFlags: FLASHW_ALL | FLASHW_TIMERNOFG,
            uCount: 0,
            dwTimeout: 0,
        };
        // SAFETY: `info` is fully initialized with its exact `cbSize`, refers to
        // a validated HWND, and lives for the entire synchronous `FlashWindowEx` call.
        unsafe {
            let _ = FlashWindowEx(&raw const info);
        }
    }

    /// Stops any active taskbar button flash and tray-icon shake on the main window.
    pub fn stop_taskbar_flash(&self) {
        self.set_alert(false);
        if !self.main_window_valid() {
            return;
        }
        let info = FLASHWINFO {
            cbSize: u32::try_from(std::mem::size_of::<FLASHWINFO>())
                .expect("the fixed Win32 structure size fits in u32"),
            hwnd: self.main_window(),
            dwFlags: FLASHW_STOP,
            uCount: 0,
            dwTimeout: 0,
        };
        // SAFETY: `info` is fully initialized with its exact `cbSize`, refers to
        // a validated HWND, and lives for the entire synchronous `FlashWindowEx` call.
        unsafe {
            let _ = FlashWindowEx(&raw const info);
        }
    }

    /// Adds or removes the notification icon.
    ///
    /// `true` means the desired state took effect. Adding reports the real
    /// `NIM_ADD` result (the caller must fall back to a visible window on
    /// `false`); removing is best effort but always leaves the desired state at
    /// "no icon" so a stale shell entry can never block a later hide.
    pub fn set_icon_visible(&self, visible: bool) -> bool {
        if !self.enabled {
            return false;
        }
        let Some(sender) = self.commands.as_ref() else {
            return false;
        };
        let (reply, answer) = mpsc::sync_channel(1);
        if sender
            .send(TrayCommand::SetIconVisible { visible, reply })
            .is_err()
        {
            return false;
        }
        self.request_command_drain();
        match answer.recv_timeout(COMMAND_TIMEOUT) {
            Ok(Ok(())) => true,
            Ok(Err(err)) => {
                eprintln!("[tray] set_icon_visible({visible}) failed: {err}");
                false
            }
            Err(_) => {
                eprintln!("[tray] set_icon_visible({visible}) timed out");
                false
            }
        }
    }

    /// Replaces the icon tooltip text (fire and forget).
    pub fn set_tooltip(&self, text: &str) {
        if let Ok(mut tooltip) = self.shared.tooltip.lock() {
            *tooltip = text.to_string();
        }
        if !self.enabled {
            return;
        }
        if let Some(sender) = self.commands.as_ref()
            && sender
                .send(TrayCommand::SetTooltip {
                    text: text.to_string(),
                })
                .is_ok()
        {
            self.request_command_drain();
        }
    }

    /// Replaces the popup-menu labels.
    ///
    /// The labels are captured once at `install_with_handle`; call this when the UI
    /// language changes so the context menu is not stuck in the old one.
    /// The tray thread reads them when the menu opens, so no round trip is
    /// needed and a popup that is already open keeps its labels.
    pub fn set_menu_labels(&self, show_label: &str, quit_label: &str) {
        if let Ok(mut labels) = self.shared.menu_labels.lock() {
            *labels = (show_label.to_string(), quit_label.to_string());
        }
    }

    /// The popup-menu labels the next popup will use.
    #[doc(hidden)]
    pub fn test_menu_labels(&self) -> (String, String) {
        self.shared
            .menu_labels
            .lock()
            .map_or_default(|labels| labels.clone())
    }

    /// Starts (`true`) or stops (`false`) the blinking alert state.
    ///
    /// Blinking is capped at [`FLASH_MAX_MS`] by the tray thread itself and is
    /// skipped while the system animation preference is off or no alert icon is
    /// available — the balloon is then the only channel.
    pub fn set_alert(&self, alerting: bool) {
        if !self.enabled {
            return;
        }
        if let Some(sender) = self.commands.as_ref()
            && sender.send(TrayCommand::SetAlert { alerting }).is_ok()
        {
            self.request_command_drain();
        }
    }

    /// Shows a balloon with `title` (≤48 chars) and `body` (≤200 chars).
    ///
    /// The caller owns the wording: pass the alert's real detail/summary as the
    /// body rather than reusing the title. The shell shows one balloon at a
    /// time, so a newer call replaces a balloon that is still visible; merging
    /// and rate limiting belong to the alert queue, not here.
    ///
    /// This compatibility wrapper respects Windows quiet time; critical
    /// alerts go through [`Self::notify_balloon`] with
    /// `respect_quiet_time = false` instead.
    pub fn notify(&self, title: &str, body: &str, level: TrayNotifyLevel) {
        self.notify_balloon(&TrayNotification {
            title: title.to_string(),
            body: body.to_string(),
            level,
            respect_quiet_time: true,
        });
    }

    /// Shows (or replaces) the alert balloon.
    ///
    /// `notification.respect_quiet_time == false` omits
    /// `NIIF_RESPECT_QUIET_TIME`, which is the only way a critical alert can
    /// appear during Windows quiet time (the shell would drop it otherwise).
    pub fn notify_balloon(&self, notification: &TrayNotification) {
        if !self.enabled {
            return;
        }
        if let Some(sender) = self.commands.as_ref()
            && sender
                .send(TrayCommand::Notify {
                    notification: notification.clone(),
                })
                .is_ok()
        {
            self.request_command_drain();
        }
    }

    /// Drains queued `Show`/`Quit`/`IconLost` events.
    pub fn drain_events(&self) -> Vec<TrayEvent> {
        let mut events = Vec::new();
        if let Ok(mut queue) = self.shared.events.lock() {
            events.extend(queue.drain(..));
        }
        events
    }

    /// Removes the icon and stops the tray thread. Safe to call twice.
    pub fn remove(&self) {
        if self.shared.removed.swap(true, Ordering::SeqCst) {
            return;
        }
        if self.enabled {
            let tray_hwnd = self.shared.tray_hwnd.load(Ordering::SeqCst);
            if tray_hwnd != 0 {
                // Cancel any open modal `TrackPopupMenuEx` loop before draining commands
                // so the tray thread can exit promptly even if a popup menu is active.
                // SAFETY: `tray_hwnd` is the tray host window; `PostMessageW` is
                // thread-safe and returns cleanly if the window was already destroyed.
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(tray_hwnd as *mut c_void)),
                        WM_CANCELMODE,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
            if let Some(sender) = self.commands.as_ref() {
                let (reply, answer) = mpsc::sync_channel(1);
                if sender.send(TrayCommand::Remove { reply }).is_ok() {
                    self.request_command_drain();
                    let _ = answer.recv_timeout(COMMAND_TIMEOUT);
                }
            }
            let tid = self.shared.tray_tid.load(Ordering::SeqCst);
            if tid != 0 {
                // SAFETY: `tid` is the Win32 thread id of the tray message-loop thread;
                // `PostThreadMessageW` is thread-safe and ignores an already-exited thread.
                unsafe {
                    let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
                }
            }
        }

        let thread = self.thread.lock().ok().and_then(|mut slot| slot.take());
        let done = self.done.lock().ok().and_then(|mut slot| slot.take());
        let Some(thread) = thread else {
            return;
        };
        // The tray thread owns both `HICON`s and destroys them in its epilogue,
        // so a timeout must leak the thread rather than free icons it may still
        // be using.
        let exited = match done {
            Some(answer) => answer.recv_timeout(SHUTDOWN_TIMEOUT).is_ok(),
            None => true,
        };
        if exited {
            let _ = thread.join();
        } else {
            eprintln!(
                "[tray] tray thread did not exit within {SHUTDOWN_TIMEOUT:?}; leaving it to process teardown"
            );
        }
    }

    /// Diagnostic snapshot. For the Win32 integration tests and acceptance
    /// scripts only.
    #[doc(hidden)]
    pub fn test_probe(&self) -> TrayProbe {
        let tray_hwnd = self.shared.tray_hwnd.load(Ordering::SeqCst);
        let icon_visible = self.shared.icon_added.load(Ordering::SeqCst);
        TrayProbe {
            hwnd: tray_hwnd,
            taskbar_created_msg: self.shared.taskbar_created_msg.load(Ordering::SeqCst),
            icon_rect: if icon_visible && tray_hwnd != 0 {
                query_icon_rect(tray_hwnd, self.shared.guid)
            } else {
                None
            },
            icon_visible,
            main_visible: self.main_visible(),
            alerting: self.shared.alerting.load(Ordering::SeqCst),
            balloons_sent: self.shared.balloons_sent.load(Ordering::SeqCst),
        }
    }

    /// The tooltip text the tray is trying to show (desired state, not a shell
    /// read-back).
    #[doc(hidden)]
    pub fn test_tooltip(&self) -> String {
        self.shared
            .tooltip
            .lock()
            .map_or_default(|tooltip| tooltip.clone())
    }

    fn main_window(&self) -> HWND {
        HWND(self.main_hwnd as *mut c_void)
    }

    fn main_window_valid(&self) -> bool {
        // SAFETY: `IsWindow` accepts any non-null HWND value and safely reports
        // whether the kernel still recognizes it as a live window.
        self.main_hwnd != 0 && unsafe { IsWindow(Some(self.main_window())).as_bool() }
    }

    fn request_command_drain(&self) {
        let tray_hwnd = self.shared.tray_hwnd.load(Ordering::SeqCst);
        if tray_hwnd != 0 {
            // SAFETY: `tray_hwnd` is the tray host window created on the tray thread;
            // `PostMessageW` is thread-safe and fails cleanly if the window was destroyed.
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(tray_hwnd as *mut c_void)),
                    WM_TRAY_POKE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.remove();
    }
}

/// The Win32 handle behind [`TrayBackend`].
///
/// Every method delegates to the inherent API above; the trait exists so the
/// lifecycle executor and its tests depend on the port, not on this type.
impl TrayBackend for TrayHandle {
    fn hide_main(&self) -> bool {
        TrayHandle::hide_main(self)
    }

    fn show_main(&self) -> bool {
        TrayHandle::show_main(self)
    }

    fn set_visible(&self, visible: bool) -> bool {
        self.set_icon_visible(visible)
    }

    fn set_tooltip(&self, text: &str) {
        TrayHandle::set_tooltip(self, text);
    }

    fn notify_balloon(&self, notification: &TrayNotification) {
        TrayHandle::notify_balloon(self, notification);
    }

    fn start_flash(&self) {
        self.set_alert(true);
    }

    fn stop_flash(&self) {
        self.set_alert(false);
    }

    fn drain_events(&self) -> Vec<TrayEvent> {
        TrayHandle::drain_events(self)
    }

    fn remove(&self) {
        TrayHandle::remove(self);
    }
}

// ---------------------------------------------------------------------------
// Single instance (design §2.3)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// System integration queries
// ---------------------------------------------------------------------------

/// Whether client-area animations are enabled (`SPI_GETCLIENTAREAANIMATION`).
///
/// A failed query is treated as "enabled": the balloon is unaffected either way
/// and a missing blink is less bad than silently dropping the alert motion for
/// people who did not turn it off.
#[must_use]
pub fn animations_enabled() -> bool {
    let mut enabled = BOOL(1);
    // SAFETY: `SPI_GETCLIENTAREAANIMATION` writes a single `BOOL` to the
    // `pvParam` out-pointer; `enabled` is uniquely borrowed and properly aligned.
    let result = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(std::ptr::from_mut(&mut enabled).cast::<c_void>()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    match result {
        Ok(()) => enabled.as_bool(),
        Err(_) => true,
    }
}

/// Whether the OS currently allows notification balloons
/// (`SHQueryUserNotificationState`).
///
/// Anything other than "accepts notifications" and "quiet time" — busy,
/// presentation mode, full-screen D3D, locked/screen-saver, unknown — maps to
/// [`NotificationGate::Blocked`], which suppresses the balloon and keeps the
/// alert queued.
#[must_use]
pub fn notification_gate() -> NotificationGate {
    // SAFETY: `SHQueryUserNotificationState` takes an out-pointer managed by the
    // `windows` crate wrapper and has no caller preconditions.
    match unsafe { SHQueryUserNotificationState() } {
        Ok(state) if state == QUNS_ACCEPTS_NOTIFICATIONS => NotificationGate::Allowed,
        Ok(state) if state == QUNS_QUIET_TIME => NotificationGate::QuietTime,
        _ => NotificationGate::Blocked,
    }
}

// ---------------------------------------------------------------------------
// Tray thread
// ---------------------------------------------------------------------------

fn tray_thread_main(
    shared: &Arc<Shared>,
    commands: Receiver<TrayCommand>,
    ready: &SyncSender<Result<(), TrayError>>,
    done: &SyncSender<()>,
) {
    // SAFETY: Called once on the dedicated tray thread before any message loop starts.
    let setup = unsafe { tray_setup(shared, commands) };
    match setup {
        Ok(ctx) => {
            let _ = ready.send(Ok(()));
            // SAFETY: `ctx` was created by `tray_setup` on this exact thread and its
            // `HWND` and `HICON` handles are owned exclusively by this thread.
            unsafe { tray_run(&ctx) };
        }
        Err(err) => {
            let _ = ready.send(Err(err));
        }
    }
    let _ = done.send(());
}

/// Registers the hidden tray host window class, creates the host window, loads
/// tray icons, and installs the thread-local [`TrayCtx`].
///
/// # Safety
///
/// Must be called on the dedicated tray thread (at most once per thread) before
/// [`tray_run`]. The returned `Rc<TrayCtx>` owns thread-affine Win32 `HWND` and
/// `HICON` handles that must only be used and destroyed on this same thread.
unsafe fn tray_setup(
    shared: &Arc<Shared>,
    commands: Receiver<TrayCommand>,
) -> Result<Rc<TrayCtx>, TrayError> {
    // SAFETY: Passing `PCWSTR::null()` queries the current executable module handle.
    let hmodule = unsafe { GetModuleHandleW(PCWSTR::null()) }
        .map_err(|err| TrayError::WindowCreate(format!("GetModuleHandleW: {err}")))?;
    let hinst = HINSTANCE(hmodule.0);
    let class_name = windows::core::w!("DuthubTrayHost");
    let wnd_class = WNDCLASSW {
        style: WNDCLASS_STYLES(0),
        lpfnWndProc: Some(tray_wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst,
        hIcon: HICON::default(),
        hCursor: HCURSOR::default(),
        hbrBackground: HBRUSH::default(),
        lpszMenuName: PCWSTR::null(),
        lpszClassName: class_name,
    };
    // A zero atom usually means the class already exists (a second install
    // in this process); CreateWindowExW below reports a real failure.
    // SAFETY: `wnd_class` holds a valid static wide class name, current module
    // instance, and `tray_wndproc` callback with the matching system ABI.
    if unsafe { RegisterClassW(&raw const wnd_class) } == 0 {
        eprintln!("[tray] RegisterClassW returned 0; assuming the class is already registered");
    }

    // Top-level (not HWND_MESSAGE) so broadcasts such as TaskbarCreated
    // reach it; tool window + popup keeps it out of the taskbar.
    // SAFETY: `class_name` and window title are static NUL-terminated UTF-16
    // literals, `hinst` is the current module, and `tray_wndproc` handles
    // messages safely even before `TRAY_CTX` is populated.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class_name,
            windows::core::w!("duthub tray host"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst),
            None,
        )
    }
    .map_err(|err| TrayError::WindowCreate(format!("CreateWindowExW: {err}")))?;

    // `TaskbarCreated` must be registered before the first NIM_ADD, which
    // happens later on this same thread.
    // SAFETY: Static NUL-terminated UTF-16 message name.
    let taskbar_created = unsafe { RegisterWindowMessageW(windows::core::w!("TaskbarCreated")) };
    if taskbar_created == 0 {
        eprintln!(
            "[tray] RegisterWindowMessageW(TaskbarCreated) failed; icon loss cannot be recovered"
        );
    }

    // SAFETY: `hinst` is the valid module handle for this executable; returned
    // `HICON`s are stored in `TrayCtx` and destroyed in `tray_run`.
    let Some(base_icon) = (unsafe { load_icon(hinst, RESOURCE_APP_ICON, true) }) else {
        // SAFETY: CreateWindowExW returned this window on the current thread.
        // No tray context has been published, and this is the only owner.
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return Err(TrayError::IconAdd(format!(
            "resource {RESOURCE_APP_ICON} failed to load"
        )));
    };
    // SAFETY: Same module handle invariant; optional alert and shake icons are destroyed in `tray_run`.
    let alert_icon = unsafe { load_alert_icon(hinst) };
    // SAFETY: `base_icon` is a valid `HICON` just loaded above; the returned shake
    // handles are exclusively owned by `TrayCtx` and destroyed in `tray_run`.
    let shake_icons = unsafe {
        [
            create_shifted_icon(base_icon, -2, -1),
            create_shifted_icon(base_icon, 2, 1),
        ]
    };

    shared.tray_hwnd.store(hwnd.0 as isize, Ordering::SeqCst);
    // SAFETY: `GetCurrentThreadId` has no preconditions and always succeeds.
    shared
        .tray_tid
        .store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
    shared
        .taskbar_created_msg
        .store(taskbar_created, Ordering::SeqCst);

    let ctx = Rc::new(TrayCtx {
        shared: Arc::clone(shared),
        base_icon,
        shake_icons,
        alert_icon,
        flash_started: Mutex::new(None),
        flash_step: AtomicU32::new(0),
        commands: Mutex::new(Some(commands)),
        menu_active: AtomicBool::new(false),
    });
    TRAY_CTX.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&ctx)));
    Ok(ctx)
}

/// Loads a small icon resource from `hinst` by integer resource ID.
///
/// # Safety
///
/// `hinst` must be a valid module handle for the current process. The caller
/// takes ownership of the returned `HICON` and must release it with `DestroyIcon`.
unsafe fn load_icon(hinst: HINSTANCE, resource_id: u16, log_error: bool) -> Option<HICON> {
    // MAKEINTRESOURCEW: the low word carries the resource id, no string table.
    let name = PCWSTR(resource_id as usize as *const u16);
    // SAFETY: `hinst` is guaranteed valid by the caller and `name` is an integer
    // resource identifier (`MAKEINTRESOURCEW`) accepted by `LoadIconMetric`.
    match unsafe { LoadIconMetric(Some(hinst), name, LIM_SMALL) } {
        Ok(icon) => Some(icon),
        Err(err) => {
            if log_error {
                eprintln!("[tray] LoadIconMetric({resource_id}) failed: {err}");
            }
            None
        }
    }
}

/// Loads the optional dedicated alert icon (`assets/tray-alert.ico`, id 2).
///
/// Never falls back to the Win32 system warning triangle (`IDI_WARNING` / ⚠️):
/// Windows taskbar attention uses `FlashWindowEx` and modern balloons keep the
/// normal app icon instead of flashing a warning triangle.
///
/// # Safety
///
/// `hinst` must be a valid module handle for the current process. The caller
/// takes ownership of the returned `HICON` and must release it with `DestroyIcon`.
unsafe fn load_alert_icon(hinst: HINSTANCE) -> Option<HICON> {
    // Resource ID 2 is optional until a dedicated alert icon is embedded;
    // avoid noisy startup stderr logs when absent.
    // SAFETY: `hinst` is guaranteed valid by the caller.
    unsafe { load_icon(hinst, RESOURCE_ALERT_ICON, false) }
}

/// Synthesizes a pixel-shifted copy of `source` so tray alert notifications can
/// shake the existing app icon without swapping to a system warning triangle.
///
/// # Safety
///
/// `source` must be a valid `HICON` handle owned by the caller or process. The
/// caller takes ownership of the returned `HICON` and must release it with
/// `DestroyIcon`.
unsafe fn create_shifted_icon(source: HICON, dx: i32, dy: i32) -> Option<HICON> {
    let mut icon_info = ICONINFO::default();
    // SAFETY: `source` is guaranteed valid by the caller; `icon_info` is a stack struct.
    unsafe { GetIconInfo(source, &raw mut icon_info) }.ok()?;

    let mut width = 16_i32;
    let mut height = 16_i32;
    let query_bmp = if icon_info.hbmColor.is_invalid() {
        icon_info.hbmMask
    } else {
        icon_info.hbmColor
    };
    if !query_bmp.is_invalid() {
        let mut bmp = BITMAP::default();
        let bytes = i32::try_from(std::mem::size_of::<BITMAP>()).unwrap_or(0);
        // SAFETY: `query_bmp` is a valid HBITMAP returned by `GetIconInfo`; `bmp` is sized accordingly.
        let read = unsafe {
            GetObjectW(
                HGDIOBJ::from(query_bmp),
                bytes,
                Some((&raw mut bmp).cast::<c_void>()),
            )
        };
        if read > 0 && bmp.bmWidth > 0 && bmp.bmHeight > 0 {
            let measured_h = if icon_info.hbmColor.is_invalid() {
                (bmp.bmHeight / 2).max(1)
            } else {
                bmp.bmHeight
            };
            width = bmp.bmWidth.clamp(1, 256);
            height = measured_h.clamp(1, 256);
        }
    }
    // SAFETY: `GetIconInfo` creates independent bitmap copies that the caller must free.
    unsafe {
        if !icon_info.hbmColor.is_invalid() {
            let _ = DeleteObject(HGDIOBJ::from(icon_info.hbmColor));
        }
        if !icon_info.hbmMask.is_invalid() {
            let _ = DeleteObject(HGDIOBJ::from(icon_info.hbmMask));
        }
    }

    // SAFETY: Creates a memory DC compatible with the screen; checked via `.is_invalid()`.
    let hdc = unsafe { CreateCompatibleDC(None) };
    if hdc.is_invalid() {
        return None;
    }

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: u32::try_from(std::mem::size_of::<BITMAPINFOHEADER>()).unwrap_or(40),
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = std::ptr::null_mut();
    // SAFETY: `hdc` is a valid memory DC and `bmi` describes a top-down 32bpp DIB;
    // Windows zero-initializes the backing buffer.
    let color_bmp: HBITMAP = match unsafe {
        CreateDIBSection(
            Some(hdc),
            &raw const bmi,
            DIB_RGB_COLORS,
            &raw mut bits,
            None,
            0,
        )
    } {
        Ok(bmp) if !bmp.is_invalid() => bmp,
        _ => {
            // SAFETY: `hdc` was created above and has no active custom bitmap selected.
            unsafe {
                let _ = DeleteDC(hdc);
            }
            return None;
        }
    };

    // SAFETY: Selects `color_bmp` into `hdc`, draws `source` offset by `(dx, dy)`,
    // then immediately restores the prior GDI object and deletes `hdc`.
    let drawn = unsafe {
        let prev = SelectObject(hdc, HGDIOBJ::from(color_bmp));
        let ok = DrawIconEx(hdc, dx, dy, source, width, height, 0, None, DI_NORMAL).is_ok();
        let _ = SelectObject(hdc, prev);
        let _ = DeleteDC(hdc);
        ok
    };
    if !drawn {
        // SAFETY: `color_bmp` is no longer selected into any DC.
        unsafe {
            let _ = DeleteObject(HGDIOBJ::from(color_bmp));
        }
        return None;
    }

    // SAFETY: Creates a 1bpp mask bitmap for `CreateIconIndirect` (32bpp DIB carries alpha).
    let mask_bmp = unsafe { CreateBitmap(width, height, 1, 1, None) };
    if mask_bmp.is_invalid() {
        // SAFETY: `color_bmp` is owned locally and unused elsewhere.
        unsafe {
            let _ = DeleteObject(HGDIOBJ::from(color_bmp));
        }
        return None;
    }

    let shifted_info = ICONINFO {
        fIcon: BOOL(1),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask_bmp,
        hbmColor: color_bmp,
    };
    // SAFETY: `shifted_info` points to valid `mask_bmp` and `color_bmp`; `CreateIconIndirect`
    // duplicates both bitmaps so we immediately free our local GDI handles afterward.
    let result = unsafe { CreateIconIndirect(&raw const shifted_info) }.ok();
    // SAFETY: Both bitmaps are owned exclusively by this function and unused after `CreateIconIndirect`.
    unsafe {
        let _ = DeleteObject(HGDIOBJ::from(mask_bmp));
        let _ = DeleteObject(HGDIOBJ::from(color_bmp));
    }
    result
}

/// Runs the tray thread's Win32 message loop until `WM_QUIT`, then tears down
/// the tray icon, hidden host window, and owned `HICON` handles.
///
/// # Safety
///
/// Must be called on the same thread that created `ctx` via [`tray_setup`], and
/// at most once per `ctx`. After this function returns, `ctx`'s `HWND` and
/// `HICON` handles have been destroyed and must not be reused.
unsafe fn tray_run(ctx: &TrayCtx) {
    let mut msg = MSG::default();
    loop {
        // SAFETY: `msg` is uniquely borrowed and properly aligned; `GetMessageW`
        // pumps the current thread's message queue.
        let received = unsafe { GetMessageW(&raw mut msg, None, 0, 0) };
        if received.0 == 0 || received.0 == -1 {
            break;
        }
        // SAFETY: `msg` was populated by `GetMessageW` on this thread.
        unsafe {
            let _ = TranslateMessage(&raw const msg);
            DispatchMessageW(&raw const msg);
        }
    }

    // Detach the context before touching the window: DestroyWindow below sends
    // messages that must not reach a WndProc whose icons are being freed.
    let taken = TRAY_CTX.with(|slot| slot.borrow_mut().take());
    let hwnd = HWND(ctx.shared.tray_hwnd.load(Ordering::SeqCst) as *mut c_void);
    // SAFETY: Runs exclusively on the tray thread after detaching `TRAY_CTX` so
    // `tray_wndproc` cannot observe destroyed icons during `DestroyWindow`.
    // `hwnd`, `base_icon`, and `alert_icon` are owned by this thread and freed once.
    unsafe {
        let _ = KillTimer(Some(hwnd), FLASH_TIMER_ID);
        if ctx.shared.icon_added.load(Ordering::SeqCst) {
            let nid = ctx.nid_with_flags(NIF_GUID);
            let _ = Shell_NotifyIconW(NIM_DELETE, &raw const nid);
            ctx.shared.icon_added.store(false, Ordering::SeqCst);
        }
        let _ = DestroyWindow(hwnd);
        // Only the tray thread owns these HICONs; freeing them here (rather
        // than after a join from the UI thread) means a wedged thread can never
        // free an icon it is still painting with.
        let _ = DestroyIcon(ctx.base_icon);
        for icon in ctx.shake_icons.into_iter().flatten() {
            let _ = DestroyIcon(icon);
        }
        if let Some(alert_icon) = ctx.alert_icon {
            let _ = DestroyIcon(alert_icon);
        }
    }
    drop(taken);
}

/// Win32 window procedure for the hidden tray host window.
///
/// # Safety
///
/// Invoked only by the Windows message dispatcher (`DispatchMessageW` /
/// `SendMessageW`) on the tray thread with valid Win32 window-procedure
/// arguments (`hwnd`, `msg`, `wparam`, `lparam`).
unsafe extern "system" fn tray_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ctx = TRAY_CTX.with(|slot| slot.borrow().clone());
    if let Some(ctx) = ctx
        && let Some(result) = ctx.handle_message(hwnd, msg, wparam, lparam)
    {
        return result;
    }
    // SAFETY: Forwards unhandled messages to Win32's default window procedure
    // using the exact arguments provided by the OS dispatcher.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

impl TrayCtx {
    fn handle_message(
        &self,
        _hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Option<LRESULT> {
        let taskbar_created = self.shared.taskbar_created_msg.load(Ordering::SeqCst);
        if taskbar_created != 0 && msg == taskbar_created {
            self.replay_icon();
            return Some(LRESULT(0));
        }
        match msg {
            WM_TRAY_CALLBACK => {
                // NOTIFYICON_VERSION_4: low word of lParam = event, high word =
                // icon id; wParam carries the anchor point for that event.
                let [low, high, ..] = lparam.0.to_le_bytes();
                self.on_icon_callback(wparam, u32::from(u16::from_le_bytes([low, high])));
                Some(LRESULT(0))
            }
            WM_TIMER if wparam.0 == FLASH_TIMER_ID => {
                self.on_flash_timer();
                Some(LRESULT(0))
            }
            WM_TRAY_POKE => {
                self.run_commands();
                self.realign();
                Some(LRESULT(0))
            }
            WM_SETTINGCHANGE => {
                // SPI_SETCLIENTAREAANIMATION arrives as this broadcast.
                self.on_settings_changed();
                Some(LRESULT(0))
            }
            WM_DESTROY => {
                // SAFETY: Called on the tray thread while its host window is being
                // destroyed; posts `WM_QUIT` to terminate the thread's `GetMessageW` loop.
                unsafe { PostQuitMessage(0) };
                Some(LRESULT(0))
            }
            _ => None,
        }
    }

    /// Stops an in-flight blink when the user turns client-area animations
    /// off mid-episode. The balloon channel is unaffected.
    fn on_settings_changed(&self) {
        let flash_active = self
            .flash_started
            .lock()
            .is_ok_and(|started| started.is_some());
        if tray_ui::flash_stops_for_animation_change(flash_active, animations_enabled()) {
            self.stop_flash();
        }
    }

    fn tray_hwnd(&self) -> Option<HWND> {
        let raw = self.shared.tray_hwnd.load(Ordering::SeqCst);
        if raw == 0 {
            None
        } else {
            Some(HWND(raw as *mut c_void))
        }
    }

    /// Current popup-menu labels `(show, quit)`.
    fn menu_labels(&self) -> (String, String) {
        self.shared
            .menu_labels
            .lock()
            .map_or_default(|labels| labels.clone())
    }

    /// Bottom-left corner of the hosted icon, used to place the menu when the
    /// callback carries no anchor (keyboard-invoked popup).
    fn icon_anchor(&self) -> Option<(i32, i32)> {
        let hwnd = self.tray_hwnd()?;
        query_icon_rect(hwnd.0 as isize, self.shared.guid).map(|rect| (rect[0], rect[3]))
    }

    fn nid_with_flags(
        &self,
        flags: windows::Win32::UI::Shell::NOTIFY_ICON_DATA_FLAGS,
    ) -> NOTIFYICONDATAW {
        // GUID-identified icons always use uID 0.
        let mut nid = NOTIFYICONDATAW {
            cbSize: u32::try_from(std::mem::size_of::<NOTIFYICONDATAW>())
                .expect("the fixed Win32 structure size fits in u32"),
            hWnd: self.tray_hwnd().unwrap_or_default(),
            uID: 0,
            uFlags: flags,
            uCallbackMessage: WM_TRAY_CALLBACK,
            hIcon: self.base_icon,
            guidItem: self.shared.guid,
            ..Default::default()
        };
        if let Ok(tooltip) = self.shared.tooltip.lock() {
            copy_utf16(&mut nid.szTip, &tooltip, TIP_MAX_UNITS);
        }
        nid
    }

    fn on_icon_callback(&self, wparam: WPARAM, event: u32) {
        match event {
            NIN_SELECT | NIN_KEYSELECT | WM_LBUTTONUP => self.push_event(TrayEvent::Show),
            WM_CONTEXTMENU => {
                // Use the anchor the shell sent: for a keyboard-invoked menu
                // it is the icon's corner, while the mouse may be anywhere.
                let anchor = tray_ui::callback_anchor(event, wparam.0);
                self.show_menu(anchor);
            }
            WM_RBUTTONUP => {
                // Under `NOTIFYICON_VERSION_4`, right-clicking delivers both
                // `WM_RBUTTONUP` and `WM_CONTEXTMENU`. Only fall back to
                // `WM_RBUTTONUP` when `NIM_SETVERSION(4)` failed.
                if !self.shared.version_4.load(Ordering::SeqCst) {
                    let anchor = tray_ui::callback_anchor(event, wparam.0);
                    self.show_menu(anchor);
                }
            }
            NIN_BALLOONUSERCLICK => {
                self.stop_flash();
                self.push_event(TrayEvent::Show);
            }
            NIN_BALLOONTIMEOUT | NIN_BALLOONHIDE => self.stop_flash(),
            _ => {}
        }
    }

    fn show_menu(&self, anchor: Option<(i32, i32)>) {
        if self.shared.removed.load(Ordering::SeqCst)
            || self.shared.quit_requested.load(Ordering::SeqCst)
        {
            return;
        }
        if self.menu_active.swap(true, Ordering::SeqCst) {
            return;
        }
        let Some(hwnd) = self.tray_hwnd() else {
            self.menu_active.store(false, Ordering::SeqCst);
            return;
        };
        // Clone the labels and drop the guard: the popup below runs a modal
        // loop that re-enters this WndProc.
        let (show_label, quit_label) = self.menu_labels();
        let Some(menu) = build_tray_menu(&show_label, &quit_label) else {
            self.menu_active.store(false, Ordering::SeqCst);
            return;
        };
        let (x, y) = anchor
            .or_else(|| self.icon_anchor())
            .unwrap_or_else(cursor_position);
        // SAFETY: `hwnd` is the live tray host window owned by this thread;
        // setting it foreground is required by Win32 before `TrackPopupMenuEx`.
        unsafe {
            let _ = SetForegroundWindow(hwnd);
        }
        // SAFETY: `menu` is a valid `HMENU` built by `build_tray_menu`, `hwnd` is
        // the live tray host window on this thread, and `menu_active` prevents
        // re-entrant popup invocation.
        let command = unsafe {
            TrackPopupMenuEx(
                menu,
                (TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_RETURNCMD).0,
                x,
                y,
                hwnd,
                None,
            )
        };
        // SAFETY: `hwnd` is the tray host window and `menu` is exclusively owned
        // by this function and destroyed once after `TrackPopupMenuEx` returns.
        unsafe {
            // Required so the menu closes when the user clicks elsewhere.
            let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);
        }
        if command.0 == 0 {
            // Dismissed: hand focus back to the notification area.
            let nid = self.nid_with_flags(NIF_GUID);
            // SAFETY: `nid` is fully initialized with `cbSize` and valid `hWnd`/GUID
            // and remains alive for the synchronous `Shell_NotifyIconW` call.
            unsafe {
                let _ = Shell_NotifyIconW(NIM_SETFOCUS, &raw const nid);
            }
        } else if let Some(event) = usize::try_from(command.0).ok().and_then(menu_command_event) {
            if event == TrayEvent::Quit {
                self.shared.quit_requested.store(true, Ordering::SeqCst);
            }
            self.push_event(event);
        }
        self.menu_active.store(false, Ordering::SeqCst);
    }

    fn run_commands(&self) {
        let mut pending = Vec::new();
        let mut disconnected = false;
        if let Ok(guard) = self.commands.lock()
            && let Some(receiver) = guard.as_ref()
        {
            loop {
                match receiver.try_recv() {
                    Ok(command) => pending.push(command),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        for command in pending {
            self.apply_command(command);
        }
        if disconnected {
            // The UI side dropped its handle without removing the tray; end the
            // loop instead of spinning on a dead channel.
            // SAFETY: Runs on the tray thread; posts `WM_QUIT` to exit its message loop.
            unsafe { PostQuitMessage(0) };
        }
    }

    fn apply_command(&self, command: TrayCommand) {
        match command {
            TrayCommand::SetIconVisible { visible, reply } => {
                let _ = reply.send(self.apply_icon_visible(visible));
            }
            TrayCommand::SetTooltip { text } => {
                if let Ok(mut tooltip) = self.shared.tooltip.lock() {
                    *tooltip = text;
                }
                self.apply_tooltip();
            }
            TrayCommand::SetAlert { alerting } => self.apply_alert(alerting),
            TrayCommand::Notify { notification } => self.apply_notify(&notification),
            TrayCommand::Remove { reply } => {
                let _ = self.apply_icon_visible(false);
                let _ = reply.send(());
            }
        }
    }

    fn apply_icon_visible(&self, visible: bool) -> Result<(), String> {
        if visible == self.shared.icon_added.load(Ordering::SeqCst) {
            return Ok(());
        }
        if visible {
            if !self.try_add_icon() {
                return Err("Shell_NotifyIconW(NIM_ADD) failed".to_string());
            }
            self.shared.icon_added.store(true, Ordering::SeqCst);
            if self.shared.alerting.load(Ordering::SeqCst) {
                self.sync_flash_timer();
            }
            Ok(())
        } else {
            self.stop_flash();
            let deleted = self.delete_icon();
            // Even if the delete failed (the shell may have dropped the icon
            // already), the desired state is "no icon": keeping it at "added"
            // would let a later hide skip the add and strand the window.
            self.shared.icon_added.store(false, Ordering::SeqCst);
            if deleted {
                Ok(())
            } else {
                Err("Shell_NotifyIconW(NIM_DELETE) failed".to_string())
            }
        }
    }

    /// Adds the icon and applies `NOTIFYICON_VERSION_4` (the version setting
    /// does not survive a logon or an explorer restart, so it is always paired
    /// with the add).
    fn try_add_icon(&self) -> bool {
        let nid = self.nid_with_flags(NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_GUID | NIF_SHOWTIP);
        // SAFETY: `nid` is initialized with `cbSize`, a live tray `hWnd`, valid
        // `HICON`, and NUL-terminated UTF-16 `szTip` for the synchronous call.
        if !unsafe { Shell_NotifyIconW(NIM_ADD, &raw const nid) }.as_bool() {
            return false;
        }
        let mut version = self.nid_with_flags(NIF_GUID);
        version.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        // SAFETY: `version` is initialized with `cbSize` and `NIF_GUID` for the call.
        let v4_ok = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &raw const version) }.as_bool();
        self.shared.version_4.store(v4_ok, Ordering::SeqCst);
        true
    }

    fn delete_icon(&self) -> bool {
        let nid = self.nid_with_flags(NIF_GUID);
        // SAFETY: `nid` is initialized with `cbSize` and `NIF_GUID` for the call.
        unsafe { Shell_NotifyIconW(NIM_DELETE, &raw const nid) }.as_bool()
    }

    fn apply_alert(&self, alerting: bool) {
        self.shared.alerting.store(alerting, Ordering::SeqCst);
        if alerting {
            self.sync_flash_timer();
        } else {
            self.stop_flash();
        }
    }

    fn sync_flash_timer(&self) {
        let Some(hwnd) = self.tray_hwnd() else {
            return;
        };
        if !self.shared.icon_added.load(Ordering::SeqCst) {
            return;
        }
        // A user who turned client-area animations off must not get a blinking
        // icon; the balloon still carries the alert. The UI already filters
        // this via `tray_ui::alert_presentation`, so this is a second guard for
        // any other caller.
        if !animations_enabled() {
            return;
        }
        let running = self
            .flash_started
            .lock()
            .is_ok_and(|started| started.is_some());
        if running {
            return;
        }
        if let Ok(mut started) = self.flash_started.lock() {
            *started = Some(Instant::now());
        }
        self.flash_step.store(0, Ordering::SeqCst);
        let interval_ms = if matches!(self.shake_icons, [Some(_), Some(_)]) {
            SHAKE_INTERVAL_MS
        } else {
            FLASH_INTERVAL_MS
        };
        // SAFETY: `hwnd` is the live tray host window owned by this thread;
        // `None` timer proc delivers `WM_TIMER` to `tray_wndproc`.
        unsafe {
            SetTimer(
                Some(hwnd),
                FLASH_TIMER_ID,
                u32::try_from(interval_ms).expect("the flash timer interval fits in u32"),
                None,
            );
        }
    }

    fn stop_flash(&self) {
        self.shared.alerting.store(false, Ordering::SeqCst);
        if let Some(hwnd) = self.tray_hwnd() {
            // SAFETY: `hwnd` is the live tray host window owned by this thread.
            unsafe {
                let _ = KillTimer(Some(hwnd), FLASH_TIMER_ID);
            }
        }
        if let Ok(mut started) = self.flash_started.lock() {
            *started = None;
        }
        self.flash_step.store(0, Ordering::SeqCst);
        if self.shared.icon_added.load(Ordering::SeqCst) {
            self.modify_icon(self.base_icon);
        }
    }

    fn on_flash_timer(&self) {
        let started = self.flash_started.lock().ok().and_then(|started| *started);
        let Some(started) = started else {
            if let Some(hwnd) = self.tray_hwnd() {
                // SAFETY: `hwnd` is the live tray host window owned by this thread.
                unsafe {
                    let _ = KillTimer(Some(hwnd), FLASH_TIMER_ID);
                }
            }
            return;
        };
        if started.elapsed() >= Duration::from_millis(FLASH_MAX_MS) {
            self.stop_flash();
            return;
        }
        let step = self.flash_step.fetch_add(1, Ordering::SeqCst);
        // Prefer shaking the existing app icon rather than swapping to a system warning triangle.
        if let [Some(left), Some(right)] = self.shake_icons {
            let icon = match step % 4 {
                0 => left,
                2 => right,
                _ => self.base_icon,
            };
            self.modify_icon(icon);
        } else if let Some(alert_icon) = self.alert_icon {
            let icon = if step.is_multiple_of(2) {
                alert_icon
            } else {
                self.base_icon
            };
            self.modify_icon(icon);
        }
    }

    fn modify_icon(&self, icon: HICON) {
        if !self.shared.icon_added.load(Ordering::SeqCst) {
            return;
        }
        let mut nid = self.nid_with_flags(NIF_ICON | NIF_GUID);
        nid.hIcon = icon;
        // SAFETY: `nid` is fully initialized with a live `HICON` owned by `TrayCtx`
        // on this thread and valid `cbSize`.
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &raw const nid);
        }
    }

    fn apply_tooltip(&self) {
        if !self.shared.icon_added.load(Ordering::SeqCst) {
            return;
        }
        let nid = self.nid_with_flags(NIF_TIP | NIF_SHOWTIP | NIF_GUID);
        // SAFETY: `nid` is initialized with `cbSize` and NUL-terminated `szTip`.
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &raw const nid);
        }
    }

    fn apply_notify(&self, notification: &TrayNotification) {
        if !self.shared.icon_added.load(Ordering::SeqCst) {
            return;
        }
        let mut nid = self.nid_with_flags(NIF_INFO | NIF_GUID);
        // Omit legacy Win32 warning/error triangles so Windows 11 renders
        // a clean modern toast with the app's own brand icon in the header.
        let mut flags = NIIF_NONE;
        if notification.respect_quiet_time {
            flags |= NIIF_RESPECT_QUIET_TIME;
        }
        nid.dwInfoFlags = flags;
        copy_utf16(&mut nid.szInfoTitle, &notification.title, TITLE_MAX_UNITS);
        copy_utf16(&mut nid.szInfo, &notification.body, BODY_MAX_UNITS);
        // SAFETY: `nid` is initialized with `cbSize` and NUL-terminated UTF-16
        // `szInfoTitle` and `szInfo` buffers.
        if unsafe { Shell_NotifyIconW(NIM_MODIFY, &raw const nid) }.as_bool() {
            self.shared.balloons_sent.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn replay_icon(&self) {
        if !self.shared.icon_added.load(Ordering::SeqCst) {
            return;
        }
        // After a real explorer restart the icon is gone and NIM_ADD succeeds.
        // A stale registration for the same GUID (a spurious broadcast) makes
        // NIM_ADD fail, so drop the entry and retry once before giving up.
        let added = self.try_add_icon() || {
            let _ = self.delete_icon();
            self.try_add_icon()
        };
        if !added {
            // Without the icon a hidden window could never be restored, so stop
            // pretending: clear the state and let the UI bring the window back.
            self.shared.icon_added.store(false, Ordering::SeqCst);
            eprintln!("[tray] icon replay after TaskbarCreated failed; reporting IconLost");
            self.push_event(TrayEvent::IconLost);
            return;
        }
        self.apply_tooltip();
        if self.shared.alerting.load(Ordering::SeqCst) {
            self.sync_flash_timer();
        } else {
            self.modify_icon(self.base_icon);
        }
    }

    fn realign(&self) {
        if !self.shared.icon_added.load(Ordering::SeqCst) {
            return;
        }
        self.apply_tooltip();
        if self.shared.alerting.load(Ordering::SeqCst) {
            self.sync_flash_timer();
        } else {
            self.modify_icon(self.base_icon);
        }
    }

    fn push_event(&self, event: TrayEvent) {
        if let Ok(mut queue) = self.shared.events.lock() {
            if queue.len() >= MAX_EVENTS {
                queue.pop_front();
            }
            queue.push_back(event);
        }
    }
}

fn build_tray_menu(show_label: &str, quit_label: &str) -> Option<HMENU> {
    // SAFETY: `CreatePopupMenu` has no preconditions; the returned `HMENU` is
    // owned by the caller (or destroyed below on failure).
    let menu = unsafe { CreatePopupMenu() }.ok()?;
    let show: Vec<u16> = show_label
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let quit: Vec<u16> = quit_label
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `menu` is a live `HMENU` created above; `show` and `quit` are
    // NUL-terminated UTF-16 buffers that outlive the `AppendMenuW` calls.
    let built = unsafe {
        AppendMenuW(menu, MF_STRING, MENU_SHOW_ID, PCWSTR(show.as_ptr())).is_ok()
            && AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()).is_ok()
            && AppendMenuW(menu, MF_STRING, MENU_QUIT_ID, PCWSTR(quit.as_ptr())).is_ok()
    };
    if !built {
        // SAFETY: `menu` is exclusively owned here and not returned on failure.
        unsafe {
            let _ = DestroyMenu(menu);
        }
        return None;
    }
    Some(menu)
}

/// Copies `text` into a NUL-terminated UTF-16 buffer, truncating to at most
/// `max_units` code units without ever splitting a surrogate pair.
fn copy_utf16(dst: &mut [u16], text: &str, max_units: usize) {
    let limit = max_units.min(dst.len().saturating_sub(1));
    let mut written = 0;
    for ch in text.chars() {
        let mut scratch = [0u16; 2];
        let units = ch.encode_utf16(&mut scratch);
        if written + units.len() > limit {
            break;
        }
        dst[written..written + units.len()].copy_from_slice(units);
        written += units.len();
    }
    if written < dst.len() {
        dst[written] = 0;
    }
}

/// Last-resort popup position when neither the callback nor the icon
/// rectangle gave one. A failed query leaves `(0, 0)`; the menu still opens
/// and the user can move it, so this is not worth aborting.
fn cursor_position() -> (i32, i32) {
    let mut cursor = POINT::default();
    // SAFETY: `cursor` is uniquely borrowed and properly aligned out-parameter.
    let _ = unsafe { GetCursorPos(&raw mut cursor) };
    (cursor.x, cursor.y)
}

fn query_icon_rect(tray_hwnd: isize, guid: GUID) -> Option<[i32; 4]> {
    let identifier = NOTIFYICONIDENTIFIER {
        cbSize: u32::try_from(std::mem::size_of::<NOTIFYICONIDENTIFIER>())
            .expect("the fixed Win32 structure size fits in u32"),
        hWnd: HWND(tray_hwnd as *mut c_void),
        uID: 0,
        guidItem: guid,
    };
    // SAFETY: `identifier` is initialized with `cbSize` and lives for the call.
    match unsafe { Shell_NotifyIconGetRect(&raw const identifier) } {
        Ok(rect) => Some([rect.left, rect.top, rect.right, rect.bottom]),
        Err(_) => None,
    }
}

// ---------------------------------------------------------------------------
// Menu command mapping (shared with tests; no modal loop required)
// ---------------------------------------------------------------------------

/// Popup menu command id for "show main window".
#[doc(hidden)]
pub const MENU_SHOW_ID: usize = 1;
/// Popup menu command id for "quit".
#[doc(hidden)]
pub const MENU_QUIT_ID: usize = 2;

/// Maps a `TrackPopupMenuEx(TPM_RETURNCMD)` command id to a tray event.
///
/// `0` (dismissed) maps to `None`; the caller then returns focus to the
/// notification area instead of acting.
#[doc(hidden)]
#[must_use]
pub fn menu_command_event(command: usize) -> Option<TrayEvent> {
    match command {
        MENU_SHOW_ID => Some(TrayEvent::Show),
        MENU_QUIT_ID => Some(TrayEvent::Quit),
        _ => None,
    }
}

/// Builds the real popup menu and reports the command ids it contains.
///
/// Used by `tests/tray_win32.rs` to verify the menu wiring without opening a
/// modal menu (which needs a human). Returns `None` if the menu could not be
/// created.
#[doc(hidden)]
#[must_use]
pub fn test_menu_layout(options: &TrayOptions) -> Option<Vec<usize>> {
    let menu = build_tray_menu(&options.show_label, &options.quit_label)?;
    let mut ids = Vec::new();
    // SAFETY: `menu` is a valid `HMENU` exclusively owned by this function and
    // destroyed once after querying its item ids.
    unsafe {
        let count = GetMenuItemCount(Some(menu));
        for index in 0..count {
            ids.push(GetMenuItemID(menu, index) as usize);
        }
        let _ = DestroyMenu(menu);
    }
    Some(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongPtrW, WINDOW_EX_STYLE, WS_EX_TOPMOST,
    };

    /// Test window procedure that forwards every message to `DefWindowProcW`.
    ///
    /// # Safety
    ///
    /// `hwnd` must be a live window handle, as guaranteed by the Windows
    /// message dispatcher for the test window.
    unsafe extern "system" fn test_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // SAFETY: forwarding the live window's message to the default handler.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    #[test]
    #[cfg_attr(miri, ignore = "invokes Win32 window FFI")]
    fn topmost_flag_round_trips() {
        // SAFETY: PCWSTR::null() queries the current executable module handle.
        let hmodule = unsafe { GetModuleHandleW(PCWSTR::null()) }.expect("module handle");
        let hinst = HINSTANCE(hmodule.0);
        let class_name = windows::core::w!("DuthubTopmostTest");
        let wnd_class = WNDCLASSW {
            style: WNDCLASS_STYLES(0),
            lpfnWndProc: Some(test_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: HICON::default(),
            hCursor: HCURSOR::default(),
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: class_name,
        };
        // SAFETY: `wnd_class` holds a valid static class name, the current
        // module instance and the `DefWindowProcW` callback with the system ABI.
        let atom = unsafe { RegisterClassW(&raw const wnd_class) };
        assert_ne!(atom, 0, "RegisterClassW failed");
        // SAFETY: valid class name and instance; creates a hidden popup.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class_name,
                windows::core::w!("duthub topmost test"),
                WS_POPUP,
                0,
                0,
                100,
                100,
                None,
                None,
                Some(hinst),
                None,
            )
        }
        .expect("CreateWindowExW failed");
        // SAFETY: `hwnd` is the test window; showing it mirrors the real
        // float window, which is visible before the topmost flag is applied.
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindow(
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::SW_SHOWNA,
            );
        }

        let handle = WindowHandle::from_raw(hwnd.0 as isize);
        crate::window::set_topmost(handle, true).expect("set topmost");
        let topmost_bit = isize::try_from(WS_EX_TOPMOST.0).expect("WS_EX_TOPMOST fits in isize");
        // SAFETY: `hwnd` is live; read its extended style.
        let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
        assert_ne!(ex & topmost_bit, 0, "WS_EX_TOPMOST must be set");

        crate::window::set_topmost(handle, false).expect("clear topmost");
        // SAFETY: `hwnd` is live; read its extended style.
        let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
        assert_eq!(ex & topmost_bit, 0, "WS_EX_TOPMOST must be cleared");

        // SAFETY: destroys the window created above.
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "invokes Win32 GDI/icon FFI")]
    fn create_shifted_icon_builds_distinct_handles() {
        use windows::Win32::UI::WindowsAndMessaging::{IDI_APPLICATION, LoadIconW};

        // SAFETY: `IDI_APPLICATION` is a valid predefined system icon identifier.
        let base = unsafe { LoadIconW(None, IDI_APPLICATION) }.expect("system icon");
        // SAFETY: `base` is a valid shared icon handle; created copies are destroyed below.
        let (left, right) = unsafe {
            (
                create_shifted_icon(base, -2, -1).expect("left shifted icon"),
                create_shifted_icon(base, 2, 1).expect("right shifted icon"),
            )
        };
        assert!(!left.is_invalid());
        assert!(!right.is_invalid());
        assert_ne!(left.0, right.0);
        // SAFETY: `left` and `right` were created by `create_shifted_icon` and are owned here.
        unsafe {
            let _ = DestroyIcon(left);
            let _ = DestroyIcon(right);
        }
    }
}
