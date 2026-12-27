# Live Wallpaper

A lightweight, hardware-accelerated live video wallpaper engine for Windows 11 written in Rust.

No Electron, WebView, UI framework, bundled FFmpeg, or software decoding — playback runs directly through Media Foundation (`IMFMediaEngineEx`) and DirectComposition on the GPU.

## Features

- **Native desktop integration**
  - Supports Windows 11 24H2+ raised desktop (`Progman` with `WS_EX_NOREDIRECTIONBITMAP`) using layered child windows below `SHELLDLL_DefView`.
  - Falls back to the legacy `WorkerW` hierarchy on older Windows builds.
  - Per-monitor-v2 DPI aware, click-through desktop icons, and automatic re-attach after Explorer restarts (`TaskbarCreated`).
- **Low-overhead GPU playback**
  - Single D3D11 hardware device with video support and multithread protection shared across monitors.
  - `IMFMediaEngineEx` in windowless swapchain mode feeding DirectComposition visuals.
  - Loops seamlessly, muted, with aspect-fill scaling per monitor.
- **Event-driven auto-pause** (zero polling loops)
  - Pauses when every monitor is covered by a maximized or fullscreen window (`SetWinEventHook`), ignoring desktop, cloaked, minimized, shell, and Smooth bar windows.
  - Pauses during exclusive fullscreen games (`SHQueryUserNotificationState`), session lock (`WTSRegisterSessionNotification`), display off, and battery saver (`RegisterPowerSettingNotification`).
- **System tray & settings**
  - Tray menu: **Choose video...**, **Pause / Resume**, **Start with Windows** (`HKCU\...\Run`), and **Quit**.
  - Saves settings to `%APPDATA%\LiveWallpaper\config.txt`.
  - Friendly error dialogs for missing or unplayable files (reverts to the previous working video).
- **Polish**
  - 400 ms DirectComposition opacity crossfade when switching videos; releases the old player afterwards.
  - One window per monitor; handles display changes (`WM_DISPLAYCHANGE`).
- **Single instance** enforced with a named mutex; `--quit` cleanly stops the running copy.

## Download

Pre-built binaries are available on the [Releases page](https://github.com/aribmashrafi753-cmyk/live-wallpaper/releases/latest).

1. Download the latest `.zip` release and extract it to a folder of your choice (keep the `assets` folder next to `live-wallpaper.exe`).
2. Run `live-wallpaper.exe` — no Rust or Visual Studio installation required.
3. Right-click the tray icon to choose a video, pause/resume, enable **Start with Windows**, or quit.

## Requirements

### Running (Pre-built Release)

- Windows 11 (x64; Windows 8+ for layered child windows)
- No Rust, Visual Studio, or separate VC++ Redistributable required (statically linked CRT)

### Building from Source

- Windows 11 (or Windows 8+ for layered child windows)
- Rust (MSVC toolchain) and Visual Studio Build Tools with C++ support

## Usage

Run with the default bundled video (`assets/test-loop.mp4`):

```powershell
.\live-wallpaper.exe
```

Pass a video path to override the default:

```powershell
.\live-wallpaper.exe "C:\path\to\video.mp4"
```

Stop the running instance:

```powershell
.\live-wallpaper.exe --quit
```

## Build from Source

```powershell
cargo build --release
.\target\release\live-wallpaper.exe
```

### Configuration

Settings are stored in `%APPDATA%\LiveWallpaper\config.txt`:

```ini
video=C:\path\to\video.mp4
paused=false
```

Video selection order on startup: CLI argument → saved `config.txt` → `assets/test-loop.mp4`.

### Development Checks

```powershell
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

To measure CPU and private memory usage over 15 seconds while `live-wallpaper.exe` is running:

```powershell
.\tools\measure-cpu.ps1
```

## License

MIT — see [LICENSE](LICENSE).
