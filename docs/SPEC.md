# Spec

## Step 1: video behind the icons
- Per-monitor-v2 DPI aware. Single instance (named mutex). `--quit` closes the running copy.
- Default video: `assets/test-loop.mp4`; a path argument overrides it. Loop, muted.
- Attach: send message 0x052C to `Progman`.
  - Windows 11 24H2+ (Progman has WS_EX_NOREDIRECTIONBITMAP): create a layered child of Progman (alpha 255), z-ordered below `SHELLDLL_DefView` and above `WorkerW`.
  - Older: parent the window to the `WorkerW` behind the icons.
- Play: IMFMediaEngineEx with an IMFDXGIDeviceManager (D3D11 device with video support, multithread protected). Use windowless swapchain mode, pass the swapchain handle to a DirectComposition visual, size it with UpdateVideoStream.
- Re-attach after Explorer restarts (`TaskbarCreated`).
- Done when: icons are clickable on top, the loop has no visible stutter, quit leaves the desktop as before.

## Step 2: auto-pause (event driven)
- Pause when every monitor is covered by a maximized or fullscreen window (SetWinEventHook). Ignore desktop, cloaked, minimized and Smooth's own bar windows.
- Also on: fullscreen game (SHQueryUserNotificationState), session lock (WTS notifications), display off and battery saver (RegisterPowerSettingNotification).
- Target: under 2% CPU playing 1080p30, about 0% paused.

## Step 3: tray
- Menu: Choose video, Pause/Resume, Start with Windows (HKCU Run key), Quit.
- Save settings in `%APPDATA%\LiveWallpaper\config.txt`.
- Handle missing or unplayable files with a message, not a crash.

## Step 4: polish
- 400 ms crossfade between videos using DirectComposition opacity animation; release the old player afterwards.
- One window per monitor; handle display changes.
