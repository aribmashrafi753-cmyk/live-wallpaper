use std::path::PathBuf;

use windows::ApplicationModel::{StartupTask, StartupTaskState};
use windows::Win32::Foundation::{APPMODEL_ERROR_NO_PACKAGE, HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, IDI_APPLICATION, LoadIconW,
    MB_ICONERROR, MB_OK, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MessageBoxW,
    PostMessageW, SetForegroundWindow, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenu, WM_APP, WM_NULL,
};
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

pub const WM_APP_TRAY: u32 = WM_APP + 3;
pub const STARTUP_TASK_ID: &str = "LiveWallpaperStartup";

const TRAY_ICON_ID: u32 = 1;
const ID_CHOOSE_VIDEO: usize = 1001;
const ID_TOGGLE_PAUSE: usize = 1002;
const ID_TOGGLE_STARTUP: usize = 1003;
const ID_QUIT: usize = 1004;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ChooseVideo,
    TogglePause,
    ToggleStartup,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupStatus {
    Unpackaged,
    Disabled,
    DisabledByUser,
    Enabled,
    DisabledByPolicy,
    EnabledByPolicy,
}

impl StartupStatus {
    pub fn is_checked(self) -> bool {
        matches!(self, Self::Enabled | Self::EnabledByPolicy)
    }

    pub fn is_toggleable(self) -> bool {
        !matches!(self, Self::Unpackaged)
    }
}

/// System tray icon bound to the hidden control window.
pub struct TrayIcon {
    hwnd: HWND,
    added: bool,
}

impl TrayIcon {
    /// Adds the Live Wallpaper icon to the Windows notification area.
    pub fn new(hwnd: HWND) -> Self {
        let mut tray = Self { hwnd, added: false };
        tray.add();
        tray
    }

    /// Re-adds the tray icon after Explorer restarts (`TaskbarCreated`).
    pub fn readd(&mut self) {
        self.added = false;
        self.add();
    }

    /// Removes the tray icon while `hwnd` is still valid.
    pub fn remove(&mut self) {
        if !self.added {
            return;
        }
        let nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ICON_ID,
            ..Default::default()
        };
        // SAFETY: `nid` has `cbSize`, `hWnd`, and `uID` initialized for `NIM_DELETE`.
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        }
        self.added = false;
    }

    fn add(&mut self) {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ICON_ID,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_APP_TRAY,
            hIcon: load_default_icon(),
            ..Default::default()
        };
        write_wide_tip(&mut nid.szTip, "Live Wallpaper");

        // SAFETY: `nid` is fully initialized with a valid HWND and tip buffer.
        self.added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool();
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        self.remove();
    }
}

/// Shows the tray context menu at the cursor position and returns the chosen action.
pub fn show_tray_menu(
    hwnd: HWND,
    user_paused: bool,
    startup_status: StartupStatus,
) -> Option<TrayAction> {
    // SAFETY: Creating a temporary popup menu owned by this thread.
    let menu = unsafe { CreatePopupMenu() }.ok()?;

    let pause_label = if user_paused {
        w!("Resume")
    } else {
        w!("Pause")
    };
    let startup_flags = if !startup_status.is_toggleable() {
        MF_STRING | MF_GRAYED
    } else if startup_status.is_checked() {
        MF_STRING | MF_CHECKED
    } else {
        MF_STRING | MF_UNCHECKED
    };

    // SAFETY: All strings are static null-terminated UTF-16 literals and `menu` is valid.
    unsafe {
        let _ = AppendMenuW(menu, MF_STRING, ID_CHOOSE_VIDEO, w!("Choose video..."));
        let _ = AppendMenuW(menu, MF_STRING, ID_TOGGLE_PAUSE, pause_label);
        let _ = AppendMenuW(menu, startup_flags, ID_TOGGLE_STARTUP, w!("Start with Windows"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, ID_QUIT, w!("Quit"));
    }

    let mut pt = POINT::default();
    // SAFETY: `pt` is a valid mutable `POINT`.
    unsafe {
        let _ = GetCursorPos(&mut pt);
        // Required so clicking outside dismisses the tray popup menu.
        let _ = SetForegroundWindow(hwnd);
    }

    // SAFETY: `TrackPopupMenu` runs with `TPM_RETURNCMD` and returns the chosen command ID (or 0).
    let cmd = unsafe {
        TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            None,
            hwnd,
            None,
        )
    };

    // SAFETY: Classic Win32 fix so the menu closes cleanly, followed by menu cleanup.
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
    }

    match cmd.0 as usize {
        ID_CHOOSE_VIDEO => Some(TrayAction::ChooseVideo),
        ID_TOGGLE_PAUSE => Some(TrayAction::TogglePause),
        ID_TOGGLE_STARTUP => Some(TrayAction::ToggleStartup),
        ID_QUIT => Some(TrayAction::Quit),
        _ => None,
    }
}

/// Opens the native Windows file picker for selecting a wallpaper video.
pub fn pick_video_file(hwnd: HWND) -> Option<PathBuf> {
    let mut file_buf = vec![0u16; 4096];
    let filter: Vec<u16> =
        "Video files (*.mp4;*.mkv;*.mov;*.wmv;*.avi;*.webm)\0*.mp4;*.mkv;*.mov;*.wmv;*.avi;*.webm\0All files (*.*)\0*.*\0\0"
            .encode_utf16()
            .collect();

    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(file_buf.as_mut_ptr()),
        nMaxFile: file_buf.len() as u32,
        lpstrTitle: w!("Choose Wallpaper Video"),
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };

    // SAFETY: `ofn` points to live `filter` and `file_buf` allocations for the duration of the modal dialog.
    let ok = unsafe { GetOpenFileNameW(&mut ofn) }.as_bool();
    if !ok {
        return None;
    }

    let len = file_buf
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(file_buf.len());
    if len == 0 {
        None
    } else {
        Some(PathBuf::from(String::from_utf16_lossy(&file_buf[..len])))
    }
}

/// Displays a native error dialog without crashing the application.
pub fn show_error_message(hwnd: HWND, title: &str, message: &str) {
    let title_w = HSTRING::from(title);
    let message_w = HSTRING::from(message);
    let owner = (!hwnd.0.is_null()).then_some(hwnd);
    // SAFETY: `title_w` and `message_w` are valid null-terminated UTF-16 strings.
    unsafe {
        let _ = MessageBoxW(owner, &message_w, &title_w, MB_OK | MB_ICONERROR);
    }
}

/// Returns true when running inside an MSIX package identity.
pub fn is_packaged() -> bool {
    let mut len = 0u32;
    // SAFETY: Passing `None` queries the required buffer size; `APPMODEL_ERROR_NO_PACKAGE` means unpackaged.
    let err = unsafe { GetCurrentPackageFullName(&mut len, None) };
    err != APPMODEL_ERROR_NO_PACKAGE
}

/// Queries the current state of the MSIX `StartupTask`.
pub fn get_startup_status() -> StartupStatus {
    if !is_packaged() {
        return StartupStatus::Unpackaged;
    }
    run_on_mta(|| {
        let task_id = HSTRING::from(STARTUP_TASK_ID);
        let task = StartupTask::GetAsync(&task_id).ok()?.join().ok()?;
        let state = task.State().ok()?;
        Some(map_startup_state(state))
    })
    .unwrap_or(StartupStatus::Unpackaged)
}

/// Enables or disables the MSIX `StartupTask`, returning a user-facing message on failure or policy block.
pub fn set_startup_enabled(enabled: bool) -> std::result::Result<(), String> {
    if !is_packaged() {
        return Err("Start with Windows is available when installed from the MSIX package.".to_string());
    }

    run_on_mta(move || {
        let task_id = HSTRING::from(STARTUP_TASK_ID);
        let task = StartupTask::GetAsync(&task_id)
            .map_err(|e| format!("Could not query startup task: {e}"))?
            .join()
            .map_err(|e| format!("Could not load startup task: {e}"))?;

        if enabled {
            let state = task
                .RequestEnableAsync()
                .map_err(|e| format!("Could not enable startup task: {e}"))?
                .join()
                .map_err(|e| format!("Could not enable startup task: {e}"))?;
            match state {
                StartupTaskState::Enabled | StartupTaskState::EnabledByPolicy => Ok(()),
                StartupTaskState::DisabledByUser => Err(
                    "Startup is disabled in Windows Settings. Re-enable Live Wallpaper under Settings > Apps > Startup."
                        .to_string(),
                ),
                StartupTaskState::DisabledByPolicy => {
                    Err("Startup is disabled by system policy.".to_string())
                }
                _ => Err("Could not enable startup task.".to_string()),
            }
        } else {
            let state = task
                .State()
                .map_err(|e| format!("Could not query startup task state: {e}"))?;
            if state == StartupTaskState::EnabledByPolicy {
                return Err("Startup is required by system policy and cannot be disabled.".to_string());
            }
            task.Disable()
                .map_err(|e| format!("Could not disable startup task: {e}"))
        }
    })
}

fn map_startup_state(state: StartupTaskState) -> StartupStatus {
    match state {
        StartupTaskState::Disabled => StartupStatus::Disabled,
        StartupTaskState::DisabledByUser => StartupStatus::DisabledByUser,
        StartupTaskState::Enabled => StartupStatus::Enabled,
        StartupTaskState::DisabledByPolicy => StartupStatus::DisabledByPolicy,
        StartupTaskState::EnabledByPolicy => StartupStatus::EnabledByPolicy,
        _ => StartupStatus::Disabled,
    }
}

/// Runs a WinRT `StartupTask` call on a short-lived MTA thread so blocking `.join()` cannot deadlock the UI STA.
fn run_on_mta<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> R {
    std::thread::spawn(move || {
        struct MtaGuard(bool);
        impl Drop for MtaGuard {
            fn drop(&mut self) {
                if self.0 {
                    // SAFETY: Balances a successful `CoInitializeEx` on this worker thread.
                    unsafe { CoUninitialize() };
                }
            }
        }
        // SAFETY: Initializes MTA COM on this dedicated worker thread.
        let init_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        let _guard = MtaGuard(init_ok);
        f()
    })
    .join()
    .expect("startup task worker thread panicked")
}

fn load_default_icon() -> windows::Win32::UI::WindowsAndMessaging::HICON {
    // SAFETY: Loads the standard system application icon (`IDI_APPLICATION`).
    unsafe { LoadIconW(None, IDI_APPLICATION) }.unwrap_or_default()
}

fn write_wide_tip(dst: &mut [u16; 128], tip: &str) {
    for (slot, ch) in dst.iter_mut().take(127).zip(tip.encode_utf16()) {
        *slot = ch;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_status_flags() {
        assert!(!StartupStatus::Unpackaged.is_toggleable());
        assert!(!StartupStatus::Unpackaged.is_checked());

        assert!(StartupStatus::Disabled.is_toggleable());
        assert!(!StartupStatus::Disabled.is_checked());

        assert!(StartupStatus::DisabledByUser.is_toggleable());
        assert!(!StartupStatus::DisabledByUser.is_checked());

        assert!(StartupStatus::Enabled.is_toggleable());
        assert!(StartupStatus::Enabled.is_checked());

        assert!(StartupStatus::EnabledByPolicy.is_toggleable());
        assert!(StartupStatus::EnabledByPolicy.is_checked());
    }

    #[test]
    fn unpackaged_test_binary_reports_unpackaged() {
        assert!(!is_packaged());
        assert_eq!(get_startup_status(), StartupStatus::Unpackaged);
    }
}
