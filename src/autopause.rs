use std::cell::Cell;

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromWindow,
};
use windows::Win32::System::Power::{
    HPOWERNOTIFY, POWERBROADCAST_SETTING, RegisterPowerSettingNotification,
    UnregisterPowerSettingNotification,
};
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows::Win32::System::SystemServices::{
    GUID_CONSOLE_DISPLAY_STATE, GUID_POWER_SAVING_STATUS,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Shell::{
    QUNS_NOT_PRESENT, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DEVICE_NOTIFY_WINDOW_HANDLE, EVENT_OBJECT_CLOAKED, EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE,
    EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND,
    EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, EnumWindows, GWL_EXSTYLE, GWL_STYLE,
    GetClassNameW, GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible, IsZoomed, OBJID_WINDOW, PBT_POWERSETTINGCHANGE, PostMessageW, WM_APP,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WS_CHILD, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};
use windows::core::{BOOL, PWSTR, Result};

pub const WM_APP_REEVALUATE: u32 = WM_APP + 2;

const SHELL_WINDOW_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "SHELLDLL_DefView",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "DV2ControlHost",
    "TopLevelWindowForOverflowXamlIsland",
    "SystemTray_Main",
];

thread_local! {
    static NOTIFY_HWND: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    static EVAL_PENDING: Cell<bool> = const { Cell::new(false) };
}

/// Event-driven auto-pause controller.
///
/// Tracks window coverage (`SetWinEventHook`), exclusive fullscreen games
/// (`SHQueryUserNotificationState`), session lock (`WTSRegisterSessionNotification`),
/// and display-off / battery-saver state (`RegisterPowerSettingNotification`).
pub struct AutoPause {
    notify_hwnd: HWND,
    hooks: Vec<HWINEVENTHOOK>,
    power_handles: Vec<HPOWERNOTIFY>,
    wts_registered: bool,
    session_locked: bool,
    display_off: bool,
    battery_saver: bool,
    unregistered: bool,
}

impl AutoPause {
    /// Installs all event hooks and power/session notifications on `notify_hwnd`.
    pub fn new(notify_hwnd: HWND) -> Result<Self> {
        NOTIFY_HWND.with(|h| h.set(notify_hwnd));
        EVAL_PENDING.with(|p| p.set(false));

        let mut controller = Self {
            notify_hwnd,
            hooks: Vec::with_capacity(5),
            power_handles: Vec::with_capacity(2),
            wts_registered: false,
            session_locked: false,
            display_off: false,
            battery_saver: false,
            unregistered: false,
        };

        let ranges = [
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
            (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
            (EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE),
            (EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE),
            (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
        ];
        for (min, max) in ranges {
            if let Some(hook) = install_win_event_hook(min, max) {
                controller.hooks.push(hook);
            }
        }

        if register_session_notification(notify_hwnd).is_ok() {
            controller.wts_registered = true;
        }

        for guid in [&GUID_CONSOLE_DISPLAY_STATE, &GUID_POWER_SAVING_STATUS] {
            if let Ok(handle) = register_power_notification(notify_hwnd, guid) {
                controller.power_handles.push(handle);
            }
        }

        Ok(controller)
    }

    /// Clears the coalescing flag when handling `WM_APP_REEVALUATE`.
    pub fn clear_pending() {
        EVAL_PENDING.with(|p| p.set(false));
    }

    /// Handles `WM_WTSSESSION_CHANGE` (`WTS_SESSION_LOCK` / `WTS_SESSION_UNLOCK`).
    pub fn handle_session_change(&mut self, event: u32) -> bool {
        match event {
            WTS_SESSION_LOCK => {
                self.session_locked = true;
                true
            }
            WTS_SESSION_UNLOCK => {
                self.session_locked = false;
                true
            }
            _ => false,
        }
    }

    /// Handles `WM_POWERBROADCAST` (`PBT_POWERSETTINGCHANGE`).
    pub fn handle_power_broadcast(&mut self, wparam: usize, lparam: isize) -> bool {
        if wparam as u32 != PBT_POWERSETTINGCHANGE || lparam == 0 {
            return false;
        }
        let Some((guid, value)) = read_power_setting_dword(lparam) else {
            return false;
        };
        if guid == GUID_CONSOLE_DISPLAY_STATE {
            self.display_off = value == 0;
            true
        } else if guid == GUID_POWER_SAVING_STATUS {
            self.battery_saver = value != 0;
            true
        } else {
            false
        }
    }

    /// Computes whether playback should currently be paused.
    pub fn should_pause(&self) -> bool {
        if self.session_locked || self.display_off || self.battery_saver {
            return true;
        }
        if is_fullscreen_game_active() {
            return true;
        }
        are_all_monitors_covered()
    }

    /// Unregisters all hooks and window-bound notifications while `notify_hwnd` is still valid.
    pub fn unregister(&mut self) {
        if self.unregistered {
            return;
        }
        self.unregistered = true;

        for hook in self.hooks.drain(..) {
            unhook_win_event(hook);
        }
        for handle in self.power_handles.drain(..) {
            unregister_power_notification(handle);
        }
        if self.wts_registered {
            unregister_session_notification(self.notify_hwnd);
            self.wts_registered = false;
        }
        NOTIFY_HWND.with(|h| h.set(HWND(std::ptr::null_mut())));
        EVAL_PENDING.with(|p| p.set(false));
    }
}

impl Drop for AutoPause {
    fn drop(&mut self) {
        self.unregister();
    }
}

fn install_win_event_hook(event_min: u32, event_max: u32) -> Option<HWINEVENTHOOK> {
    // SAFETY: Out-of-context hook runs on this thread's message loop and skips our own process.
    let hook = unsafe {
        SetWinEventHook(
            event_min,
            event_max,
            None,
            Some(win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    if hook.is_invalid() { None } else { Some(hook) }
}

fn unhook_win_event(hook: HWINEVENTHOOK) {
    // SAFETY: `hook` is a valid handle returned by `SetWinEventHook` on this thread.
    unsafe {
        let _ = UnhookWinEvent(hook);
    }
}

fn register_session_notification(hwnd: HWND) -> Result<()> {
    // SAFETY: `hwnd` is a valid top-level window owned by this process.
    unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) }
}

fn unregister_session_notification(hwnd: HWND) {
    // SAFETY: Matches a prior `WTSRegisterSessionNotification` on the still-valid `hwnd`.
    unsafe {
        let _ = WTSUnRegisterSessionNotification(hwnd);
    }
}

fn register_power_notification(hwnd: HWND, guid: &windows::core::GUID) -> Result<HPOWERNOTIFY> {
    // SAFETY: `hwnd` is a valid window handle and `guid` is a static power setting GUID.
    unsafe {
        RegisterPowerSettingNotification(
            HANDLE(hwnd.0),
            guid,
            DEVICE_NOTIFY_WINDOW_HANDLE,
        )
    }
}

fn unregister_power_notification(handle: HPOWERNOTIFY) {
    // SAFETY: `handle` was returned by `RegisterPowerSettingNotification`.
    unsafe {
        let _ = UnregisterPowerSettingNotification(handle);
    }
}

fn read_power_setting_dword(lparam: isize) -> Option<(windows::core::GUID, u32)> {
    // SAFETY: For `PBT_POWERSETTINGCHANGE`, Windows guarantees `lparam` points to a valid
    // `POWERBROADCAST_SETTING` with `DataLength` bytes starting at `Data`.
    unsafe {
        let setting = &*(lparam as *const POWERBROADCAST_SETTING);
        if setting.DataLength < 4 {
            return None;
        }
        let data_ptr = setting.Data.as_ptr();
        let bytes = std::slice::from_raw_parts(data_ptr, 4);
        let value = u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        Some((setting.PowerSetting, value))
    }
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _id_event_thread: u32,
    _event_time: u32,
) {
    if id_object != OBJID_WINDOW.0 || id_child != 0 || hwnd.0.is_null() {
        return;
    }

    if event != EVENT_OBJECT_DESTROY && is_child_window(hwnd) {
        return;
    }

    let notify = NOTIFY_HWND.with(Cell::get);
    if notify.0.is_null() {
        return;
    }

    if !EVAL_PENDING.with(|p| p.replace(true)) {
        // SAFETY: Posts a coalesced re-evaluation message to our control window on this thread.
        unsafe {
            let _ = PostMessageW(Some(notify), WM_APP_REEVALUATE, WPARAM(0), LPARAM(0));
        }
    }
}

fn is_child_window(hwnd: HWND) -> bool {
    // SAFETY: `GetWindowLongW` safely reads window style bits (returns 0 if window is gone).
    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) as u32 };
    (style & WS_CHILD.0) != 0
}

fn is_fullscreen_game_active() -> bool {
    // SAFETY: `SHQueryUserNotificationState` takes no pointers and returns the current shell state.
    match unsafe { SHQueryUserNotificationState() } {
        Ok(state) => state == QUNS_RUNNING_D3D_FULL_SCREEN || state == QUNS_NOT_PRESENT,
        Err(_) => false,
    }
}

struct CoverageState {
    monitors: Vec<(HMONITOR, RECT, bool)>,
    own_pid: u32,
}

fn are_all_monitors_covered() -> bool {
    let mut state = CoverageState {
        monitors: enumerate_monitors(),
        own_pid: std::process::id(),
    };
    if state.monitors.is_empty() {
        return false;
    }

    let ptr = (&raw mut state) as isize;
    // SAFETY: `enum_windows_coverage` uses `lparam` strictly as `&mut CoverageState` for this call.
    let _ = unsafe { EnumWindows(Some(enum_windows_coverage), LPARAM(ptr)) };
    state.monitors.iter().all(|(_, _, covered)| *covered)
}

fn enumerate_monitors() -> Vec<(HMONITOR, RECT, bool)> {
    let mut monitors: Vec<(HMONITOR, RECT, bool)> = Vec::new();
    let ptr = (&raw mut monitors) as isize;
    // SAFETY: `enum_monitors_proc` uses `dwdata` strictly as `&mut Vec<_>` for this call.
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(enum_monitors_proc), LPARAM(ptr));
    }
    monitors
}

unsafe extern "system" fn enum_monitors_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _clip: *mut RECT,
    dwdata: LPARAM,
) -> BOOL {
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `hmonitor` is valid during enumeration and `info` has `cbSize` initialized.
    if unsafe { GetMonitorInfoW(hmonitor, &mut info) }.as_bool() {
        // SAFETY: `dwdata` points to the stack-local `Vec` in `enumerate_monitors`.
        unsafe {
            let monitors = &mut *(dwdata.0 as *mut Vec<(HMONITOR, RECT, bool)>);
            monitors.push((hmonitor, info.rcMonitor, false));
        }
    }
    BOOL(1)
}

unsafe extern "system" fn enum_windows_coverage(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` points to the stack-local `CoverageState` in `are_all_monitors_covered`.
    let state = unsafe { &mut *(lparam.0 as *mut CoverageState) };
    if state.monitors.iter().all(|(_, _, covered)| *covered) {
        return BOOL(0);
    }

    if !is_candidate_window(hwnd, state.own_pid) {
        return BOOL(1);
    }

    let is_zoomed = is_window_zoomed(hwnd);
    let win_rect = if is_zoomed {
        None
    } else {
        get_window_visible_rect(hwnd)
    };

    let monitor = if is_zoomed {
        Some(monitor_for_window(hwnd))
    } else {
        None
    };

    let covers_any = state.monitors.iter().any(|(hmon, mon_rect, covered)| {
        if *covered {
            return false;
        }
        if is_zoomed {
            monitor == Some(*hmon)
        } else {
            win_rect.is_some_and(|r| rect_covers_monitor(&r, mon_rect))
        }
    });

    if !covers_any {
        return BOOL(1);
    }

    if is_smooth_window(hwnd) {
        return BOOL(1);
    }

    for (hmon, mon_rect, covered) in &mut state.monitors {
        if *covered {
            continue;
        }
        if is_zoomed {
            if monitor == Some(*hmon) {
                *covered = true;
            }
        } else if win_rect.is_some_and(|r| rect_covers_monitor(&r, mon_rect)) {
            *covered = true;
        }
    }

    if state.monitors.iter().all(|(_, _, covered)| *covered) {
        BOOL(0)
    } else {
        BOOL(1)
    }
}

fn is_candidate_window(hwnd: HWND, own_pid: u32) -> bool {
    if !is_window_visible(hwnd) || is_window_iconic(hwnd) || is_child_window(hwnd) {
        return false;
    }

    if window_process_id(hwnd) == own_pid {
        return false;
    }

    let ex_style = get_window_ex_style(hwnd);
    if (ex_style & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0)) != 0 {
        return false;
    }
    if (ex_style & WS_EX_LAYERED.0) != 0 && (ex_style & WS_EX_TRANSPARENT.0) != 0 {
        return false;
    }

    let class_name = get_window_class_name(hwnd);
    if SHELL_WINDOW_CLASSES.contains(&class_name.as_str()) {
        return false;
    }

    !is_window_cloaked(hwnd)
}

fn is_smooth_window(hwnd: HWND) -> bool {
    let class_name = get_window_class_name(hwnd);
    if is_smooth_name(&class_name) {
        return true;
    }
    let pid = window_process_id(hwnd);
    if pid == 0 {
        return false;
    }
    process_exe_basename(pid).is_some_and(|exe| is_smooth_name(&exe))
}

fn is_smooth_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "smooth.exe" || lower.contains("smooth")
}

fn rect_covers_monitor(win: &RECT, mon: &RECT) -> bool {
    win.left <= mon.left && win.top <= mon.top && win.right >= mon.right && win.bottom >= mon.bottom
}

fn is_window_visible(hwnd: HWND) -> bool {
    // SAFETY: `IsWindowVisible` accepts any HWND and returns false for invalid handles.
    unsafe { IsWindowVisible(hwnd) }.as_bool()
}

fn is_window_iconic(hwnd: HWND) -> bool {
    // SAFETY: `IsIconic` accepts any HWND.
    unsafe { IsIconic(hwnd) }.as_bool()
}

fn is_window_zoomed(hwnd: HWND) -> bool {
    // SAFETY: `IsZoomed` accepts any HWND.
    unsafe { IsZoomed(hwnd) }.as_bool()
}

fn get_window_ex_style(hwnd: HWND) -> u32 {
    // SAFETY: `GetWindowLongW` safely reads extended style bits.
    unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 }
}

fn window_process_id(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    // SAFETY: `pid` is a valid mutable `u32` pointer.
    unsafe {
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    pid
}

fn is_window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: `cloaked` is a valid 4-byte buffer matching `DWMWA_CLOAKED`.
    let res = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    };
    res.is_ok() && cloaked != 0
}

fn get_window_visible_rect(hwnd: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    // SAFETY: `rect` is a valid buffer matching `DWMWA_EXTENDED_FRAME_BOUNDS`.
    let dwm_ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
    }
    .is_ok();
    if dwm_ok {
        return Some(rect);
    }
    // SAFETY: Fallback to `GetWindowRect` if DWM extended frame bounds are unavailable.
    unsafe { GetWindowRect(hwnd, &mut rect) }.ok().map(|()| rect)
}

fn monitor_for_window(hwnd: HWND) -> HMONITOR {
    // SAFETY: `MonitorFromWindow` accepts any HWND and returns the nearest monitor handle.
    unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) }
}

fn get_window_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    // SAFETY: `buf` is a valid mutable UTF-16 buffer of length 128.
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

fn process_exe_basename(pid: u32) -> Option<String> {
    // SAFETY: Opens read-only limited query access to inspect the owning executable basename.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buf = [0u16; 260];
    let mut len = buf.len() as u32;
    // SAFETY: `handle` is open and `buf` has capacity `len`.
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }
    .is_ok();
    // SAFETY: Closes the process handle opened above.
    unsafe {
        let _ = CloseHandle(handle);
    }
    if !ok || len == 0 {
        return None;
    }
    let full = String::from_utf16_lossy(&buf[..len as usize]);
    full.rsplit(['\\', '/']).next().map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_coverage_checks_full_bounds() {
        let mon = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        assert!(rect_covers_monitor(&mon, &mon));
        assert!(rect_covers_monitor(
            &RECT {
                left: -8,
                top: -8,
                right: 1928,
                bottom: 1088,
            },
            &mon
        ));
        assert!(!rect_covers_monitor(
            &RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040,
            },
            &mon
        ));
    }

    #[test]
    fn smooth_name_detection() {
        assert!(is_smooth_name("smooth.exe"));
        assert!(is_smooth_name("Smooth.exe"));
        assert!(is_smooth_name("SmoothBarWindow"));
        assert!(!is_smooth_name("chrome.exe"));
        assert!(!is_smooth_name("WindowsTerminal.exe"));
    }

    #[test]
    fn session_and_power_state_transitions() {
        let mut ap = AutoPause {
            notify_hwnd: HWND(std::ptr::null_mut()),
            hooks: Vec::new(),
            power_handles: Vec::new(),
            wts_registered: false,
            session_locked: false,
            display_off: false,
            battery_saver: false,
            unregistered: true,
        };

        assert!(ap.handle_session_change(WTS_SESSION_LOCK));
        assert!(ap.session_locked);
        assert!(ap.should_pause());
        assert!(ap.handle_session_change(WTS_SESSION_UNLOCK));
        assert!(!ap.session_locked);

        #[repr(C)]
        struct TestSetting {
            guid: windows::core::GUID,
            data_len: u32,
            data: u32,
        }

        let display_off = TestSetting {
            guid: GUID_CONSOLE_DISPLAY_STATE,
            data_len: 4,
            data: 0,
        };
        assert!(ap.handle_power_broadcast(
            PBT_POWERSETTINGCHANGE as usize,
            (&raw const display_off) as isize
        ));
        assert!(ap.display_off);
        assert!(ap.should_pause());

        let display_on = TestSetting {
            guid: GUID_CONSOLE_DISPLAY_STATE,
            data_len: 4,
            data: 1,
        };
        assert!(ap.handle_power_broadcast(
            PBT_POWERSETTINGCHANGE as usize,
            (&raw const display_on) as isize
        ));
        assert!(!ap.display_off);

        let saver_on = TestSetting {
            guid: GUID_POWER_SAVING_STATUS,
            data_len: 4,
            data: 1,
        };
        assert!(ap.handle_power_broadcast(
            PBT_POWERSETTINGCHANGE as usize,
            (&raw const saver_on) as isize
        ));
        assert!(ap.battery_saver);
        assert!(ap.should_pause());

        let saver_off = TestSetting {
            guid: GUID_POWER_SAVING_STATUS,
            data_len: 4,
            data: 0,
        };
        assert!(ap.handle_power_broadcast(
            PBT_POWERSETTINGCHANGE as usize,
            (&raw const saver_off) as isize
        ));
        assert!(!ap.battery_saver);
    }
}
