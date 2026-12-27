# Privacy Policy

**Last updated:** December 28, 2026

This privacy policy describes exactly what **LivEWallPAPERV1** (`Sakai-.LivEWallPAPERV1`) stores, reads, and sends, based on its source code.

## Data Sent Over the Network

**None.** The app does not connect to the internet, does not include analytics, telemetry, advertising, or crash-reporting libraries, and initializes Windows Media Foundation with `MFSTARTUP_NOSOCKET`.

## Data Stored Locally

The app stores only one small plain-text settings file on your device:

- **Location:** `%APPDATA%\LiveWallpaper\config.txt` (when installed from the MSIX package, Windows redirects this path to the app's package-private `LocalCache\Roaming` folder).
- **Contents:**
  - `video=` — the local file path of the video you selected via the tray menu.
  - `paused=` — `true` or `false` (your manual pause toggle).

If you toggle **Start with Windows**, the app asks Windows to enable or disable its MSIX startup task (`LiveWallpaperStartup`) via the standard `Windows.ApplicationModel.StartupTask` API. That setting is managed directly by Windows.

The app does **not** write to the Windows Registry and does **not** change your system wallpaper setting.

## Data Read Locally (In Memory Only)

To play your wallpaper and pause automatically, the app reads the following locally in memory without storing, logging, or transmitting it:

- **Video files & CLI arguments:** Reads the bundled sample video (`Assets\test-loop.mp4`) or the local video file you pick using the Windows file picker (`GetOpenFileNameW`) or pass on the command line.
- **Window & system state (for auto-pause):**
  - Window visibility, minimized/maximized state, cloaked state (`DWMWA_CLOAKED`), screen bounds (`DWMWA_EXTENDED_FRAME_BOUNDS` / `GetWindowRect`), window styles, and window class name of top-level windows.
  - When a visible top-level window covers an entire monitor, the app opens that process with `PROCESS_QUERY_LIMITED_INFORMATION` solely to read its executable filename (`QueryFullProcessImageNameW`) in memory so it can ignore Smooth's bar windows.
  - Fullscreen notification state (`SHQueryUserNotificationState`), session lock/unlock notifications (`WTSRegisterSessionNotification`), and display-off / battery-saver notifications (`RegisterPowerSettingNotification`).
- **Single-instance coordination:** Creates a local named mutex (`Local\LiveWallpaper_SingleInstance_Mutex`) so only one copy runs at a time.

## Deleting Your Data

- Delete `%APPDATA%\LiveWallpaper\config.txt` (or uninstall the app from Windows Settings, which removes its package data and startup task).

## Contact

For questions about this privacy policy, open an issue in the project repository:
https://github.com/aribmashrafi753-cmyk/live-wallpaper/issues
