#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod autopause;
mod config;
mod desktop;
mod player;
mod tray;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT,
    WPARAM,
};
use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, GetMessageW,
    GWLP_USERDATA, GetWindowLongPtrW, KillTimer, MSG, PostQuitMessage, RegisterClassExW,
    RegisterWindowMessageW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, SetTimer, SetWindowLongPtrW,
    TranslateMessage, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_DISPLAYCHANGE, WM_LBUTTONDBLCLK,
    WM_POWERBROADCAST, WM_RBUTTONUP, WM_TIMER, WM_WTSSESSION_CHANGE, WNDCLASSEXW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_OVERLAPPED,
};
use windows::core::{Error, PCWSTR, Result, w};

const MUTEX_NAME: PCWSTR = w!("Local\\LiveWallpaper_SingleInstance_Mutex");
const CONTROL_WINDOW_CLASS: PCWSTR = w!("LiveWallpaperControlWindow");
const DEFAULT_VIDEO_REL: &str = "assets/test-loop.mp4";
const APP_TITLE: &str = "Live Wallpaper";
const TIMER_CROSSFADE_DONE: usize = 1;
const CROSSFADE_RELEASE_MS: u32 = 450;

enum CliAction {
    Quit,
    Run(Option<PathBuf>),
}

struct MutexGuard(HANDLE);

impl Drop for MutexGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: `self.0` is an open mutex handle created by `CreateMutexW`.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct ComGuard;

impl Drop for ComGuard {
    fn drop(&mut self) {
        // SAFETY: Matches successful `CoInitializeEx` on this thread.
        unsafe { CoUninitialize() };
    }
}

struct MfGuard;

impl Drop for MfGuard {
    fn drop(&mut self) {
        // SAFETY: Matches successful `MFStartup` after all Media Foundation objects are dropped.
        unsafe {
            let _ = MFShutdown();
        }
    }
}

struct AppState {
    control_hwnd: HWND,
    taskbar_created_msg: u32,
    desktop_windows: Vec<desktop::DesktopWindow>,
    gfx: player::GraphicsContext,
    active_player: Option<player::VideoPlayer>,
    incoming_player: Option<player::VideoPlayer>,
    incoming_path: Option<PathBuf>,
    incoming_save: bool,
    fading_out_player: Option<player::VideoPlayer>,
    crossfade_timer_active: bool,
    next_player_id: u32,
    auto_pause: autopause::AutoPause,
    tray: tray::TrayIcon,
    config: config::Config,
    modal_open: bool,
}

impl AppState {
    fn alloc_player_id(&mut self) -> u32 {
        let id = self.next_player_id;
        self.next_player_id = self.next_player_id.wrapping_add(1).max(1);
        id
    }

    fn effective_paused(&self) -> bool {
        self.config.paused || self.auto_pause.should_pause()
    }

    fn start_loading_video(&mut self, path: PathBuf, save_on_success: bool) -> Result<()> {
        // Drop any previously pending incoming player without disturbing active playback.
        self.incoming_player = None;
        self.incoming_path = None;
        self.incoming_save = false;

        let id = self.alloc_player_id();
        let mut incoming = player::VideoPlayer::new(id, &self.gfx, self.control_hwnd)?;
        incoming.set_paused(self.effective_paused())?;
        incoming.set_source(&path)?;

        self.incoming_player = Some(incoming);
        self.incoming_path = Some(path);
        self.incoming_save = save_on_success;
        Ok(())
    }

    fn finish_crossfade_now(&mut self) {
        if self.crossfade_timer_active {
            kill_timer(self.control_hwnd, TIMER_CROSSFADE_DONE);
            self.crossfade_timer_active = false;
        }
        if let (Some(mut old), Some(active)) = (
            self.fading_out_player.take(),
            self.active_player.as_mut(),
        ) {
            let _ = self.gfx.finish_crossfade(&mut old, active);
            drop(old);
        }
    }

    fn promote_incoming(&mut self) -> Option<config::Config> {
        let mut incoming = self.incoming_player.take()?;
        let path = self.incoming_path.take();
        let should_save = self.incoming_save;
        self.incoming_save = false;

        let effective_paused = self.effective_paused();
        let _ = incoming.set_paused(effective_paused);

        // If a previous crossfade is still finishing, release its old player immediately.
        self.finish_crossfade_now();

        if let Some(mut old) = self.active_player.take() {
            if self.gfx.start_crossfade(&mut old, &mut incoming).is_ok() {
                self.fading_out_player = Some(old);
                self.active_player = Some(incoming);
                start_one_shot_timer(
                    self.control_hwnd,
                    TIMER_CROSSFADE_DONE,
                    CROSSFADE_RELEASE_MS,
                );
                self.crossfade_timer_active = true;
            } else {
                // Fall back to immediate swap if animation creation failed.
                drop(old);
                let _ = self.gfx.show_single(&mut incoming);
                self.active_player = Some(incoming);
            }
        } else {
            let _ = self.gfx.show_single(&mut incoming);
            self.active_player = Some(incoming);
        }

        if should_save {
            if let Some(loaded_path) = path {
                self.config.video = Some(loaded_path);
                return Some(self.config.clone());
            }
        }
        None
    }

    fn rebuild_monitor_windows(&mut self) {
        self.finish_crossfade_now();
        self.desktop_windows.clear();

        match desktop::attach_all_monitors() {
            Ok(windows) => {
                let targets = windows_to_targets(&windows);
                if let Err(err) = self.gfx.rebind_targets(&targets) {
                    eprintln!("Failed to rebind DirectComposition targets: {err}");
                } else if let Some(active) = self.active_player.as_mut() {
                    if let Err(err) = self.gfx.show_single(active) {
                        eprintln!("Failed to re-attach active player after display change: {err}");
                    }
                }
                self.desktop_windows = windows;
            }
            Err(err) => {
                eprintln!("Failed to attach monitor windows: {err}");
            }
        }
    }
}

fn main() -> ExitCode {
    set_per_monitor_v2_dpi();

    let action = match parse_args() {
        Ok(action) => action,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::FAILURE;
        }
    };

    match action {
        CliAction::Quit => match quit_running_instance() {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) => {
                eprintln!("No running live-wallpaper instance found.");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("Failed to quit running instance: {err}");
                ExitCode::FAILURE
            }
        },
        CliAction::Run(path_arg) => match run_wallpaper(path_arg) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("live-wallpaper failed: {err}");
                tray::show_error_message(HWND::default(), APP_TITLE, &err.to_string());
                ExitCode::FAILURE
            }
        },
    }
}

fn parse_args() -> std::result::Result<CliAction, String> {
    let mut video_path: Option<PathBuf> = None;
    for arg in std::env::args_os().skip(1) {
        if arg == "--quit" {
            return Ok(CliAction::Quit);
        }
        if video_path.is_none() {
            video_path = Some(PathBuf::from(arg));
        } else {
            return Err("Usage: live-wallpaper [--quit | <video-path>]".to_string());
        }
    }
    Ok(CliAction::Run(video_path))
}

fn run_wallpaper(path_arg: Option<PathBuf>) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let Some(_mutex) = acquire_single_instance_mutex()? else {
        eprintln!("live-wallpaper is already running.");
        return Ok(());
    };

    let _com = init_com().map_err(|e| format!("CoInitializeEx failed: {e}"))?;
    let _mf = init_media_foundation().map_err(|e| format!("MFStartup failed: {e}"))?;

    desktop::register_wallpaper_class()
        .map_err(|e| format!("register_wallpaper_class failed: {e}"))?;
    let control_hwnd =
        create_control_window().map_err(|e| format!("create_control_window failed: {e}"))?;
    let taskbar_created_msg = register_taskbar_created_message();

    let desktop_windows = desktop::attach_all_monitors()?;
    let targets = windows_to_targets(&desktop_windows);
    let gfx = player::GraphicsContext::new(&targets)
        .map_err(|e| format!("GraphicsContext::new failed: {e}"))?;

    let auto_pause = autopause::AutoPause::new(control_hwnd)
        .map_err(|e| format!("AutoPause::new failed: {e}"))?;
    let tray = tray::TrayIcon::new(control_hwnd);
    let config = config::Config::load();

    let (initial_video, startup_warning) =
        select_initial_video(path_arg.as_deref(), config.video.as_deref());

    let mut state = Box::new(AppState {
        control_hwnd,
        taskbar_created_msg,
        desktop_windows,
        gfx,
        active_player: None,
        incoming_player: None,
        incoming_path: None,
        incoming_save: false,
        fading_out_player: None,
        crossfade_timer_active: false,
        next_player_id: 1,
        auto_pause,
        tray,
        config,
        modal_open: false,
    });

    if let Some(warning) = startup_warning {
        tray::show_error_message(control_hwnd, APP_TITLE, &warning);
    }
    if let Some(video) = initial_video {
        if let Err(err) = state.start_loading_video(video.clone(), false) {
            tray::show_error_message(
                control_hwnd,
                APP_TITLE,
                &format!("Could not open video:\n{}\n\n{err}", video.display()),
            );
        }
    }

    set_control_user_data(control_hwnd, Some(&mut *state));
    let loop_res = run_message_loop();
    set_control_user_data(control_hwnd, None);

    drop(state);
    loop_res?;
    Ok(())
}

fn windows_to_targets(windows: &[desktop::DesktopWindow]) -> Vec<player::MonitorTarget> {
    windows
        .iter()
        .map(|w| player::MonitorTarget {
            hwnd: w.hwnd,
            width: w.width,
            height: w.height,
        })
        .collect()
}

fn select_initial_video(
    cli_arg: Option<&Path>,
    configured: Option<&Path>,
) -> (Option<PathBuf>, Option<String>) {
    let default_video = find_default_video();

    if let Some(explicit) = cli_arg {
        match validate_video_file(explicit) {
            Ok(abs) => return (Some(abs), None),
            Err(msg) => {
                let note = if default_video.is_some() {
                    format!("{msg}\n\nFalling back to the default video.")
                } else {
                    msg
                };
                return (default_video, Some(note));
            }
        }
    }

    if let Some(saved) = configured {
        match validate_video_file(saved) {
            Ok(abs) => return (Some(abs), None),
            Err(msg) => {
                let note = if default_video.is_some() {
                    format!(
                        "Saved video could not be found:\n{msg}\n\nFalling back to the default video."
                    )
                } else {
                    format!("Saved video could not be found:\n{msg}")
                };
                return (default_video, Some(note));
            }
        }
    }

    if let Some(def) = default_video {
        (Some(def), None)
    } else {
        (
            None,
            Some(format!(
                "Default video not found ({DEFAULT_VIDEO_REL}). Right-click the tray icon to choose a video."
            )),
        )
    }
}

fn validate_video_file(path: &Path) -> std::result::Result<PathBuf, String> {
    let abs = to_plain_absolute(path)
        .map_err(|e| format!("Invalid video path '{}': {e}", path.display()))?;
    if !abs.is_file() {
        return Err(format!("Video file not found: {}", abs.display()));
    }
    Ok(abs)
}

fn find_default_video() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join(DEFAULT_VIDEO_REL));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(DEFAULT_VIDEO_REL));
            if let Some(parent) = dir.parent().and_then(|p| p.parent()) {
                candidates.push(parent.join(DEFAULT_VIDEO_REL));
            }
        }
    }
    candidates
        .into_iter()
        .find(|p| p.is_file())
        .and_then(|p| to_plain_absolute(&p).ok())
}

fn to_plain_absolute(path: &Path) -> std::io::Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let s = abs.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        Ok(PathBuf::from(stripped))
    } else {
        Ok(abs)
    }
}

fn set_per_monitor_v2_dpi() {
    // SAFETY: Calling `SetProcessDpiAwarenessContext` at startup before any windows are created.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

fn acquire_single_instance_mutex() -> Result<Option<MutexGuard>> {
    // SAFETY: `MUTEX_NAME` is a static null-terminated UTF-16 string.
    let handle = unsafe { CreateMutexW(None, false, MUTEX_NAME)? };
    // SAFETY: `GetLastError` checks whether `CreateMutexW` opened an existing mutex.
    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if already_exists {
        // SAFETY: Close duplicate handle to the existing mutex before exiting.
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Ok(None);
    }
    Ok(Some(MutexGuard(handle)))
}

fn quit_running_instance() -> Result<bool> {
    // SAFETY: `CONTROL_WINDOW_CLASS` is a static null-terminated UTF-16 string.
    let Ok(hwnd) = (unsafe { FindWindowW(CONTROL_WINDOW_CLASS, None) }) else {
        return Ok(false);
    };
    // SAFETY: Sends `WM_CLOSE` synchronously with timeout to ask the running copy to shut down.
    unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_CLOSE,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            3000,
            None,
        );
    }
    Ok(true)
}

fn init_com() -> Result<ComGuard> {
    // SAFETY: Initializes STA COM on the main UI thread.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
    Ok(ComGuard)
}

fn init_media_foundation() -> Result<MfGuard> {
    // SAFETY: Initializes Media Foundation platform with matching `MF_VERSION`.
    unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)? };
    Ok(MfGuard)
}

fn create_control_window() -> Result<HWND> {
    // SAFETY: Passing `None` retrieves the current executable's module handle.
    let hinstance: HINSTANCE = unsafe { GetModuleHandleW(None)? }.into();
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(control_wnd_proc),
        hInstance: hinstance,
        lpszClassName: CONTROL_WINDOW_CLASS,
        ..Default::default()
    };
    // SAFETY: `wc` is fully initialized with a static class name and valid `hInstance`.
    let atom = unsafe { RegisterClassExW(&wc) };
    if atom == 0 {
        return Err(Error::from_thread());
    }

    // SAFETY: Hidden top-level window receives `TaskbarCreated`, `WM_DISPLAYCHANGE`, tray, power, session, and `--quit`.
    unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            CONTROL_WINDOW_CLASS,
            w!(""),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        )
    }
}

fn register_taskbar_created_message() -> u32 {
    // SAFETY: Passing a static null-terminated UTF-16 string to `RegisterWindowMessageW`.
    unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) }
}

fn start_one_shot_timer(hwnd: HWND, id: usize, ms: u32) {
    // SAFETY: Starts a single one-shot timer on `hwnd` (killed immediately inside `WM_TIMER`).
    unsafe {
        let _ = SetTimer(Some(hwnd), id, ms, None);
    }
}

fn kill_timer(hwnd: HWND, id: usize) {
    // SAFETY: Cancels timer `id` on `hwnd` if active.
    unsafe {
        let _ = KillTimer(Some(hwnd), id);
    }
}

fn set_control_user_data(hwnd: HWND, state: Option<&mut AppState>) {
    let ptr = state.map_or(0, |s| (&raw mut *s) as isize);
    // SAFETY: Stores or clears the pointer to `AppState` (which outlives `run_message_loop`).
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr);
    }
}

/// Executes `f` with a short-lived `&mut AppState` borrow that must not span modal Win32 loops.
fn with_state<R>(hwnd: HWND, f: impl FnOnce(&mut AppState) -> R) -> Option<R> {
    // SAFETY: `GWLP_USERDATA` holds either 0 or a valid `*mut AppState` owned by `run_wallpaper`.
    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut AppState;
    if state_ptr.is_null() {
        return None;
    }
    // SAFETY: Short-lived non-reentrant mutable borrow on the single UI thread.
    Some(f(unsafe { &mut *state_ptr }))
}

fn run_message_loop() -> Result<()> {
    let mut msg = MSG::default();
    loop {
        // SAFETY: `msg` is a valid mutable `MSG` struct on the stack.
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 == -1 {
            return Err(Error::from_thread());
        }
        if ret.0 == 0 {
            return Ok(());
        }
        // SAFETY: Standard Win32 message dispatch on the thread's message queue.
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn sync_pause_state(state: &mut AppState) {
    let paused = state.effective_paused();
    if let Some(active) = state.active_player.as_mut() {
        if let Err(err) = active.set_paused(paused) {
            eprintln!("Failed to update pause state ({paused}): {err}");
        }
    }
}

fn save_config_or_warn(hwnd: HWND, cfg: &config::Config) {
    if let Err(err) = cfg.save() {
        tray::show_error_message(
            hwnd,
            APP_TITLE,
            &format!("Could not save settings:\n{err}"),
        );
    }
}

fn handle_tray_click(hwnd: HWND) {
    let Some(user_paused) = with_state(hwnd, |state| {
        if state.modal_open {
            return None;
        }
        state.modal_open = true;
        Some(state.config.paused)
    })
    .flatten() else {
        return;
    };

    let startup_enabled = tray::is_startup_enabled();
    let action = tray::show_tray_menu(hwnd, user_paused, startup_enabled);

    match action {
        Some(tray::TrayAction::ChooseVideo) => {
            let picked = tray::pick_video_file(hwnd);
            if let Some(path) = picked {
                let err_msg = with_state(hwnd, |state| match validate_video_file(&path) {
                    Ok(abs) => state
                        .start_loading_video(abs.clone(), true)
                        .err()
                        .map(|err| format!("Could not open video:\n{}\n\n{err}", abs.display())),
                    Err(msg) => Some(msg),
                })
                .flatten();

                if let Some(msg) = err_msg {
                    tray::show_error_message(hwnd, APP_TITLE, &msg);
                }
            }
        }
        Some(tray::TrayAction::TogglePause) => {
            let to_save = with_state(hwnd, |state| {
                state.config.paused = !state.config.paused;
                sync_pause_state(state);
                state.config.clone()
            });
            if let Some(cfg) = to_save {
                save_config_or_warn(hwnd, &cfg);
            }
        }
        Some(tray::TrayAction::ToggleStartup) => {
            if let Err(err) = tray::set_startup_enabled(!startup_enabled) {
                tray::show_error_message(
                    hwnd,
                    APP_TITLE,
                    &format!("Could not update Start with Windows setting:\n{err}"),
                );
            }
        }
        Some(tray::TrayAction::Quit) => {
            with_state(hwnd, |state| state.modal_open = false);
            // SAFETY: Triggers clean shutdown via `WM_CLOSE`.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return;
        }
        None => {}
    }

    with_state(hwnd, |state| state.modal_open = false);
}

fn handle_media_event(hwnd: HWND, wparam: WPARAM, param1: usize) {
    let (player_id, event) = player::unpack_media_event(wparam);

    let outcome = with_state(hwnd, |state| {
        if state
            .incoming_player
            .as_ref()
            .is_some_and(|p| p.id == player_id)
        {
            let res = state
                .incoming_player
                .as_mut()
                .unwrap()
                .handle_media_event(&state.gfx, event, param1, true);
            match res {
                Ok(player::MediaEventOutcome::FirstFrameReady) => {
                    return (state.promote_incoming(), None);
                }
                Ok(player::MediaEventOutcome::Loaded) => {
                    // When playing, wait for FIRSTFRAMEREADY so there is no black flash before fade-in.
                    // When paused, MF may not emit FIRSTFRAMEREADY until Play() is called, so promote now.
                    let ready = state
                        .incoming_player
                        .as_ref()
                        .is_some_and(player::VideoPlayer::is_first_frame_ready);
                    if ready || state.effective_paused() {
                        return (state.promote_incoming(), None);
                    }
                    return (None, None);
                }
                Ok(player::MediaEventOutcome::Error(code)) => {
                    state.incoming_player = None;
                    let failed_display = state
                        .incoming_path
                        .take()
                        .map_or_else(|| "the selected video".to_string(), |p| p.display().to_string());
                    state.incoming_save = false;
                    return (
                        None,
                        Some(format!(
                            "Could not play video:\n{failed_display}\n\nMedia error code: {code}"
                        )),
                    );
                }
                Ok(player::MediaEventOutcome::None) => return (None, None),
                Err(err) => {
                    state.incoming_player = None;
                    state.incoming_path = None;
                    state.incoming_save = false;
                    return (None, Some(format!("Playback error: {err}")));
                }
            }
        }

        if state
            .active_player
            .as_ref()
            .is_some_and(|p| p.id == player_id)
        {
            let res = state
                .active_player
                .as_mut()
                .unwrap()
                .handle_media_event(&state.gfx, event, param1, true);
            if let Ok(player::MediaEventOutcome::Error(code)) = res {
                return (
                    None,
                    Some(format!("Playback error (media error code: {code})")),
                );
            } else if let Err(err) = res {
                return (None, Some(format!("Playback error: {err}")));
            }
        }

        (None, None)
    });

    if let Some((save_cfg, error_msg)) = outcome {
        if let Some(cfg) = save_cfg {
            save_config_or_warn(hwnd, &cfg);
        }
        if let Some(msg) = error_msg {
            tray::show_error_message(hwnd, APP_TITLE, &msg);
        }
    }
}

unsafe extern "system" fn control_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        player::WM_APP_MEDIA_EVENT => {
            handle_media_event(hwnd, wparam, lparam.0 as usize);
            return LRESULT(0);
        }
        tray::WM_APP_TRAY => {
            let tray_msg = lparam.0 as u32;
            if matches!(tray_msg, WM_RBUTTONUP | WM_CONTEXTMENU | WM_LBUTTONDBLCLK) {
                handle_tray_click(hwnd);
            }
            return LRESULT(0);
        }
        WM_TIMER if wparam.0 == TIMER_CROSSFADE_DONE => {
            with_state(hwnd, AppState::finish_crossfade_now);
            return LRESULT(0);
        }
        WM_DISPLAYCHANGE => {
            with_state(hwnd, |state| {
                state.rebuild_monitor_windows();
                sync_pause_state(state);
            });
            return LRESULT(0);
        }
        autopause::WM_APP_REEVALUATE => {
            autopause::AutoPause::clear_pending();
            with_state(hwnd, sync_pause_state);
            return LRESULT(0);
        }
        WM_WTSSESSION_CHANGE => {
            with_state(hwnd, |state| {
                if state.auto_pause.handle_session_change(wparam.0 as u32) {
                    sync_pause_state(state);
                }
            });
            return LRESULT(0);
        }
        WM_POWERBROADCAST => {
            with_state(hwnd, |state| {
                if state.auto_pause.handle_power_broadcast(wparam.0, lparam.0) {
                    sync_pause_state(state);
                }
            });
            return LRESULT(0);
        }
        WM_CLOSE => {
            // SAFETY: Destroying our control window exits the message loop cleanly.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return LRESULT(0);
        }
        WM_DESTROY => {
            with_state(hwnd, |state| {
                state.finish_crossfade_now();
                state.auto_pause.unregister();
                state.tray.remove();
            });
            // SAFETY: Posts `WM_QUIT` to terminate `GetMessageW`.
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }
        _ => {}
    }

    let handled_taskbar = with_state(hwnd, |state| {
        if state.taskbar_created_msg != 0 && msg == state.taskbar_created_msg {
            state.rebuild_monitor_windows();
            state.tray.readd();
            sync_pause_state(state);
            true
        } else {
            false
        }
    })
    .unwrap_or(false);

    if handled_taskbar {
        return LRESULT(0);
    }

    // SAFETY: Standard fallback for unhandled window messages.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}
