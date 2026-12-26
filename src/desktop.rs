use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MapWindowPoints, ValidateRect,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, EnumWindows, FindWindowExW, FindWindowW,
    GetClientRect, GetWindowLongW, GWL_EXSTYLE, HTTRANSPARENT, HWND_BOTTOM, IsWindow, LWA_ALPHA,
    RegisterClassExW, SMTO_NORMAL, SWP_NOACTIVATE, SWP_SHOWWINDOW, SendMessageTimeoutW,
    SetLayeredWindowAttributes, SetWindowPos, WINDOW_EX_STYLE, WINDOW_STYLE, WM_ERASEBKGND,
    WM_NCHITTEST, WM_PAINT, WNDCLASSEXW, WS_CHILD, WS_CLIPSIBLINGS, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
};
use windows::core::{BOOL, Error, PCWSTR, Result, w};

pub const WALLPAPER_WINDOW_CLASS: PCWSTR = w!("LiveWallpaperHostWindow");
const PROGMAN_SPAWN_WORKER_MSG: u32 = 0x052C;

/// Child window attached behind the desktop icons for a single monitor.
pub struct DesktopWindow {
    pub hwnd: HWND,
    pub width: i32,
    pub height: i32,
}

impl Drop for DesktopWindow {
    fn drop(&mut self) {
        destroy_window_if_valid(self.hwnd);
    }
}

/// Registers the window class used for the wallpaper child windows.
pub fn register_wallpaper_class() -> Result<()> {
    let hinstance = current_module_instance()?;
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wallpaper_wnd_proc),
        hInstance: hinstance,
        lpszClassName: WALLPAPER_WINDOW_CLASS,
        ..Default::default()
    };
    // SAFETY: `wc` is fully initialized with a static class name and valid `hInstance`.
    let atom = unsafe { RegisterClassExW(&wc) };
    if atom == 0 {
        return Err(Error::from_thread());
    }
    Ok(())
}

/// Attaches one wallpaper child window per monitor behind the desktop icons.
///
/// On Windows 11 24H2+ (`Progman` has `WS_EX_NOREDIRECTIONBITMAP`), creates layered children of
/// `Progman` (alpha 255) z-ordered below `SHELLDLL_DefView` and above `WorkerW`.
/// On older builds, parents the windows to the `WorkerW` behind the icons.
pub fn attach_all_monitors() -> std::result::Result<Vec<DesktopWindow>, String> {
    let progman = find_progman().map_err(|e| format!("FindWindowW(Progman) failed: {e}"))?;
    send_spawn_worker_message(progman, WPARAM(0x0D), LPARAM(0x01));

    let ex_style = get_window_ex_style(progman);
    let is_raised_desktop = (ex_style & WS_EX_NOREDIRECTIONBITMAP.0) != 0;

    if is_raised_desktop {
        let insert_after = find_child_window(progman, w!("SHELLDLL_DefView")).unwrap_or(HWND_BOTTOM);
        let child_ex_style = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
        create_monitor_windows(progman, ex_style, insert_after, child_ex_style, true)
    } else {
        let worker_w = match find_legacy_worker_w() {
            Some(hwnd) => hwnd,
            None => {
                // Some pre-24H2 Explorer builds respond to zero parameters for 0x052C.
                send_spawn_worker_message(progman, WPARAM(0), LPARAM(0));
                find_legacy_worker_w().ok_or_else(|| {
                    format!(
                        "No legacy WorkerW found behind SHELLDLL_DefView (Progman={progman:?}, ex=0x{ex_style:08X})"
                    )
                })?
            }
        };
        let child_ex_style = WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
        create_monitor_windows(worker_w, ex_style, HWND_BOTTOM, child_ex_style, false)
    }
}

fn create_monitor_windows(
    parent: HWND,
    parent_ex_style: u32,
    insert_after: HWND,
    child_ex_style: WINDOW_EX_STYLE,
    layered: bool,
) -> std::result::Result<Vec<DesktopWindow>, String> {
    let style = WS_CHILD | WS_CLIPSIBLINGS;
    let monitor_rects = enumerate_monitor_rects();
    let placements: Vec<(i32, i32, i32, i32)> = if monitor_rects.is_empty() {
        let (w, h) = get_client_size(parent)
            .map_err(|e| format!("GetClientRect(parent={parent:?}) failed: {e}"))?;
        vec![(0, 0, w, h)]
    } else {
        monitor_rects
            .iter()
            .map(|r| screen_rect_to_client(parent, r))
            .collect()
    };

    let mut windows = Vec::with_capacity(placements.len());
    for (x, y, width, height) in placements {
        let hwnd = create_child_window(child_ex_style, style, x, y, width, height, parent)
            .map_err(|e| {
                format!(
                    "CreateWindowExW(parent={parent:?}, ex=0x{parent_ex_style:08X}, ({x},{y}) {width}x{height}) failed: {e}"
                )
            })?;
        if layered {
            if let Err(err) = set_layered_alpha(hwnd, 255) {
                destroy_window_if_valid(hwnd);
                return Err(format!(
                    "SetLayeredWindowAttributes(hwnd={hwnd:?}) failed: {err}"
                ));
            }
        }
        if let Err(err) = set_z_order_and_show(hwnd, insert_after, x, y, width, height) {
            destroy_window_if_valid(hwnd);
            return Err(format!(
                "SetWindowPos(hwnd={hwnd:?}, after={insert_after:?}, ({x},{y}) {width}x{height}) failed: {err}"
            ));
        }
        windows.push(DesktopWindow {
            hwnd,
            width,
            height,
        });
    }

    Ok(windows)
}

fn enumerate_monitor_rects() -> Vec<RECT> {
    let mut rects: Vec<RECT> = Vec::new();
    let ptr = (&raw mut rects) as isize;
    // SAFETY: `enum_monitors_proc` uses `dwdata` strictly as `&mut Vec<RECT>` during this call.
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(enum_monitors_proc), LPARAM(ptr));
    }
    rects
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
    // SAFETY: `hmonitor` is valid during enumeration and `info.cbSize` is initialized.
    if unsafe { GetMonitorInfoW(hmonitor, &mut info) }.as_bool() {
        // SAFETY: `dwdata` points to the stack-local `Vec<RECT>` in `enumerate_monitor_rects`.
        unsafe {
            let rects = &mut *(dwdata.0 as *mut Vec<RECT>);
            rects.push(info.rcMonitor);
        }
    }
    BOOL(1)
}

fn screen_rect_to_client(parent: HWND, screen_rect: &RECT) -> (i32, i32, i32, i32) {
    let mut pts = [
        POINT {
            x: screen_rect.left,
            y: screen_rect.top,
        },
        POINT {
            x: screen_rect.right,
            y: screen_rect.bottom,
        },
    ];
    // SAFETY: Converts screen coordinates to `parent` client coordinates (handles negative monitor origins).
    unsafe {
        let _ = MapWindowPoints(None, Some(parent), &mut pts);
    }
    client_points_to_placement(pts[0], pts[1])
}

fn client_points_to_placement(top_left: POINT, bottom_right: POINT) -> (i32, i32, i32, i32) {
    let width = (bottom_right.x - top_left.x).max(1);
    let height = (bottom_right.y - top_left.y).max(1);
    (top_left.x, top_left.y, width, height)
}

fn find_progman() -> Result<HWND> {
    // SAFETY: Passing a static null-terminated class name string to `FindWindowW`.
    unsafe { FindWindowW(w!("Progman"), None) }
}

fn send_spawn_worker_message(progman: HWND, wparam: WPARAM, lparam: LPARAM) {
    // SAFETY: `progman` is a valid top-level window handle; timeout prevents hanging if Explorer is busy.
    unsafe {
        let _ = SendMessageTimeoutW(
            progman,
            PROGMAN_SPAWN_WORKER_MSG,
            wparam,
            lparam,
            SMTO_NORMAL,
            1000,
            None,
        );
    }
}

fn get_window_ex_style(hwnd: HWND) -> u32 {
    // SAFETY: `hwnd` is a valid window handle obtained from `FindWindowW`.
    unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 }
}

fn find_child_window(parent: HWND, class_name: PCWSTR) -> Option<HWND> {
    // SAFETY: `parent` is a valid HWND and `class_name` is a static null-terminated UTF-16 string.
    unsafe { FindWindowExW(Some(parent), None, class_name, None) }.ok()
}

fn find_legacy_worker_w() -> Option<HWND> {
    let mut found = HWND::default();
    let ptr = (&raw mut found) as isize;
    // SAFETY: `enum_windows_for_worker_w` expects `lparam` to point to a valid `HWND` on the stack for this call's duration.
    let _ = unsafe { EnumWindows(Some(enum_windows_for_worker_w), LPARAM(ptr)) };
    if found.0.is_null() {
        None
    } else {
        Some(found)
    }
}

unsafe extern "system" fn enum_windows_for_worker_w(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `FindWindowExW` checks for a direct `SHELLDLL_DefView` child of `hwnd`.
    let has_def_view =
        unsafe { FindWindowExW(Some(hwnd), None, w!("SHELLDLL_DefView"), None) }.is_ok();
    if has_def_view {
        // SAFETY: Finds the top-level `WorkerW` directly behind `hwnd` in z-order.
        if let Ok(worker_w) = unsafe { FindWindowExW(None, Some(hwnd), w!("WorkerW"), None) } {
            // SAFETY: `lparam` points to the stack-allocated `HWND` in `find_legacy_worker_w`.
            unsafe {
                *(lparam.0 as *mut HWND) = worker_w;
            }
            return BOOL(0);
        }
    }
    BOOL(1)
}

fn get_client_size(hwnd: HWND) -> Result<(i32, i32)> {
    let mut rect = RECT::default();
    // SAFETY: `hwnd` is a valid window and `rect` is a valid mutable `RECT`.
    unsafe { GetClientRect(hwnd, &mut rect)? };
    Ok((
        (rect.right - rect.left).max(1),
        (rect.bottom - rect.top).max(1),
    ))
}

fn current_module_instance() -> Result<windows::Win32::Foundation::HINSTANCE> {
    // SAFETY: Passing `None` retrieves the current process module handle.
    let hmodule = unsafe { GetModuleHandleW(None)? };
    Ok(hmodule.into())
}

fn create_child_window(
    ex_style: WINDOW_EX_STYLE,
    style: WINDOW_STYLE,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    parent: HWND,
) -> Result<HWND> {
    let hinstance = current_module_instance()?;
    // SAFETY: `WALLPAPER_WINDOW_CLASS` was registered with `hinstance`, and `parent` is a valid desktop window.
    unsafe {
        CreateWindowExW(
            ex_style,
            WALLPAPER_WINDOW_CLASS,
            w!(""),
            style,
            x,
            y,
            width,
            height,
            Some(parent),
            None,
            Some(hinstance),
            None,
        )
    }
}

fn set_layered_alpha(hwnd: HWND, alpha: u8) -> Result<()> {
    // SAFETY: `hwnd` was created with `WS_EX_LAYERED`.
    unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA) }
}

fn set_z_order_and_show(
    hwnd: HWND,
    insert_after: HWND,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> Result<()> {
    // SAFETY: `hwnd` is a valid child window and `insert_after` is either a sibling HWND or `HWND_BOTTOM`.
    unsafe {
        SetWindowPos(
            hwnd,
            Some(insert_after),
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        )
    }
}

fn destroy_window_if_valid(hwnd: HWND) {
    if hwnd.0.is_null() {
        return;
    }
    // SAFETY: Checking `IsWindow` before destroying avoids acting on windows already destroyed by Explorer restarts.
    unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = DestroyWindow(hwnd);
        }
    }
}

unsafe extern "system" fn wallpaper_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            // SAFETY: DirectComposition renders this window's content; validating prevents repeated WM_PAINT.
            unsafe {
                let _ = ValidateRect(Some(hwnd), None);
            }
            LRESULT(0)
        }
        // SAFETY: Standard fallback for unhandled window messages.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negative_monitor_origin_placement() {
        let p = client_points_to_placement(POINT { x: 0, y: 0 }, POINT { x: 1920, y: 1080 });
        assert_eq!(p, (0, 0, 1920, 1080));

        let p2 = client_points_to_placement(POINT { x: 1920, y: 120 }, POINT { x: 4480, y: 1560 });
        assert_eq!(p2, (1920, 120, 2560, 1440));
    }

    #[test]
    fn layered_child_window_creation() {
        register_wallpaper_class().expect("register_wallpaper_class");
        let hinst = current_module_instance().expect("hinst");
        // SAFETY: Creating a temporary top-level parent window for testing child creation.
        let parent = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                WALLPAPER_WINDOW_CLASS,
                w!("parent"),
                windows::Win32::UI::WindowsAndMessaging::WS_OVERLAPPEDWINDOW,
                0,
                0,
                200,
                200,
                None,
                None,
                Some(hinst),
                None,
            )
            .expect("create parent")
        };

        let ex_style = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
        let style = WS_CHILD | WS_CLIPSIBLINGS;
        let child = create_child_window(ex_style, style, 0, 0, 100, 100, parent);
        assert!(
            child.is_ok(),
            "layered child window creation failed: {child:?}"
        );
        let hwnd = child.unwrap();
        let alpha = set_layered_alpha(hwnd, 255);
        destroy_window_if_valid(hwnd);
        destroy_window_if_valid(parent);
        assert!(alpha.is_ok(), "set_layered_alpha failed: {alpha:?}");
    }
}
