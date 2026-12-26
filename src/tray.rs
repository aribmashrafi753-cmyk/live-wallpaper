use std::path::PathBuf;

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HWND, LPARAM, POINT, WPARAM};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegDeleteValueW,
    RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, IDI_APPLICATION, LoadIconW,
    MB_ICONERROR, MB_OK, MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MessageBoxW,
    PostMessageW, SetForegroundWindow, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenu, WM_APP, WM_NULL,
};
use windows::core::{Error, HSTRING, PCWSTR, PWSTR, Result, w};

pub const WM_APP_TRAY: u32 = WM_APP + 3;

const TRAY_ICON_ID: u32 = 1;
const ID_CHOOSE_VIDEO: usize = 1001;
const ID_TOGGLE_PAUSE: usize = 1002;
const ID_TOGGLE_STARTUP: usize = 1003;
const ID_QUIT: usize = 1004;

const RUN_KEY_PATH: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const RUN_VALUE_NAME: PCWSTR = w!("LiveWallpaper");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ChooseVideo,
    TogglePause,
    ToggleStartup,
    Quit,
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
pub fn show_tray_menu(hwnd: HWND, user_paused: bool, startup_enabled: bool) -> Option<TrayAction> {
    // SAFETY: Creating a temporary popup menu owned by this thread.
    let menu = unsafe { CreatePopupMenu() }.ok()?;

    let pause_label = if user_paused {
        w!("Resume")
    } else {
        w!("Pause")
    };
    let startup_flags = if startup_enabled {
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

/// Checks whether the `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\LiveWallpaper` value exists.
pub fn is_startup_enabled() -> bool {
    let Some(hkey) = open_run_key(KEY_READ) else {
        return false;
    };
    // SAFETY: Queries value existence with null output buffer on the open `hkey`.
    let status = unsafe { RegQueryValueExW(hkey, RUN_VALUE_NAME, None, None, None, None) };
    close_key(hkey);
    status == ERROR_SUCCESS
}

/// Adds or removes the `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\LiveWallpaper` entry.
pub fn set_startup_enabled(enabled: bool) -> Result<()> {
    let hkey = open_run_key(KEY_SET_VALUE)
        .ok_or_else(|| Error::new(windows::Win32::Foundation::E_FAIL, "Failed to open Run key"))?;

    let status = if enabled {
        let exe = std::env::current_exe().map_err(|_| {
            Error::new(
                windows::Win32::Foundation::E_FAIL,
                "Failed to determine executable path",
            )
        })?;
        let quoted = format!("\"{}\"", exe.to_string_lossy());
        let wide: Vec<u16> = quoted.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is null-terminated UTF-16; casting to `&[u8]` preserves exact byte length.
        let bytes =
            unsafe { std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), wide.len() * 2) };
        // SAFETY: `hkey` is open with `KEY_SET_VALUE` and `bytes` holds valid `REG_SZ` UTF-16 data.
        unsafe { RegSetValueExW(hkey, RUN_VALUE_NAME, None, REG_SZ, Some(bytes)) }
    } else {
        // SAFETY: `hkey` is open with `KEY_SET_VALUE`.
        unsafe { RegDeleteValueW(hkey, RUN_VALUE_NAME) }
    };

    close_key(hkey);

    if status == ERROR_SUCCESS || (!enabled && status == ERROR_FILE_NOT_FOUND) {
        Ok(())
    } else {
        Err(Error::from(status.to_hresult()))
    }
}

fn open_run_key(access: windows::Win32::System::Registry::REG_SAM_FLAGS) -> Option<HKEY> {
    let mut hkey = HKEY::default();
    // SAFETY: `RUN_KEY_PATH` is a static null-terminated UTF-16 string and `hkey` is a valid out-pointer.
    let status = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY_PATH, None, access, &mut hkey) };
    (status == ERROR_SUCCESS).then_some(hkey)
}

fn close_key(hkey: HKEY) {
    // SAFETY: `hkey` was returned by `RegOpenKeyExW`.
    unsafe {
        let _ = RegCloseKey(hkey);
    }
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
