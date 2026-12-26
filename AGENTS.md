# Project rules
Live video wallpaper for Windows 11, in Rust. Goal: smooth and almost no CPU.

- Read docs/SPEC.md first. Do only the step the user asks for, then stop.
- Use the `windows` crate version pinned in Cargo.toml. Add features as needed.
- No Electron, WebView, UI framework or bundled FFmpeg. No software decoding.
- No polling loops or timers where Windows sends an event.
- Keep `unsafe` in small functions, each with a `// SAFETY:` note.
- Never change the user's wallpaper setting, the registry (except Step 3 start-up) or system files.
- The user runs the Smooth shell (github.com/fursonek/smooth). Do not interfere with it, and do not copy its code (GPL-3.0).
- After each step run `cargo build --release` and `cargo clippy`. Report honestly what you could not test.
