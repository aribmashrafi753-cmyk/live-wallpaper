use std::fs;
use std::path::{Path, PathBuf};

const CONFIG_DIR_NAME: &str = "LiveWallpaper";
const CONFIG_FILE_NAME: &str = "config.txt";

/// Persistent user settings stored in `%APPDATA%\LiveWallpaper\config.txt`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Config {
    pub video: Option<PathBuf>,
    pub paused: bool,
}

impl Config {
    /// Returns `%APPDATA%\LiveWallpaper\config.txt` when `APPDATA` is set.
    pub fn path() -> Option<PathBuf> {
        std::env::var_os("APPDATA")
            .map(|dir| PathBuf::from(dir).join(CONFIG_DIR_NAME).join(CONFIG_FILE_NAME))
    }

    /// Loads config from `%APPDATA%\LiveWallpaper\config.txt`, falling back to defaults.
    pub fn load() -> Self {
        let Some(path) = Self::path() else {
            return Self::default();
        };
        let Ok(contents) = fs::read_to_string(path) else {
            return Self::default();
        };
        Self::parse(&contents)
    }

    /// Saves config to `%APPDATA%\LiveWallpaper\config.txt`.
    pub fn save(&self) -> std::io::Result<()> {
        let Some(path) = Self::path() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "APPDATA environment variable is not set",
            ));
        };
        self.save_to(&path)
    }

    fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, self.serialize())
    }

    fn parse(contents: &str) -> Self {
        let mut config = Self::default();
        for raw_line in contents.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            let value = value.trim();
            match key {
                "video" if !value.is_empty() => config.video = Some(PathBuf::from(value)),
                "paused" => config.paused = matches!(value, "true" | "1" | "yes"),
                _ => {}
            }
        }
        config
    }

    fn serialize(&self) -> String {
        let mut out = String::new();
        if let Some(video) = &self.video {
            out.push_str("video=");
            out.push_str(&video.to_string_lossy());
            out.push('\n');
        }
        out.push_str("paused=");
        out.push_str(if self.paused { "true\n" } else { "false\n" });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_comments() {
        let cfg = Config {
            video: Some(PathBuf::from(r"C:\Videos\loop.mp4")),
            paused: true,
        };
        let text = format!("# LiveWallpaper config\n\n{}", cfg.serialize());
        assert_eq!(Config::parse(&text), cfg);
    }

    #[test]
    fn missing_or_malformed_lines_fall_back_cleanly() {
        let parsed = Config::parse("garbage\nvideo=\npaused=false\nunknown=123\n");
        assert_eq!(parsed, Config::default());
    }
}
