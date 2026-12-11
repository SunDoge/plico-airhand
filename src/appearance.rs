use std::{fs, io, path::Path};

use plico::{Color, Metrics, Theme};

const LIGHT_SURFACE: u32 = 0xf6f6f7;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Appearance {
    Light,
    #[default]
    Dark,
}

impl Appearance {
    pub fn load(config_path: Option<&str>) -> Self {
        let Some(config_path) = config_path else {
            return Self::default();
        };
        match fs::read_to_string(Self::preference_path(config_path)).as_deref() {
            Ok("light") => Self::Light,
            _ => Self::default(),
        }
    }

    pub fn save(self, config_path: &str) -> io::Result<()> {
        let value = match self {
            Self::Light => "light",
            Self::Dark => "dark",
        };
        fs::write(Self::preference_path(config_path), value)
    }

    fn preference_path(config_path: &str) -> std::path::PathBuf {
        Path::new(config_path).with_file_name("plico-appearance")
    }

    pub fn theme(self) -> Theme {
        Theme {
            metrics: Metrics {
                radius: 11,
                font_size: 14,
                label_size: 12,
                title_size: 24,
                control_height: 32,
                ..Metrics::default()
            },
            ..match self {
                Self::Light => Theme {
                    foreground: 0x18181b,
                    surface: LIGHT_SURFACE,
                    accent: 0x18181b,
                    on_accent: 0xfafafa,
                    muted: 0x52525b,
                    panel: 0xffffff,
                    control: 0xf1f1f3,
                    selection: 0xe4e4e7,
                    border: 0xd4d4d8,
                    control_hover: 0xececee,
                    control_pressed: 0xe0e0e3,
                    accent_hover: 0x34343a,
                    accent_pressed: 0x44444a,
                    focus: 0x52525b,
                    info: 0x1d4ed8,
                    success: 0x15803d,
                    warning: 0x9a4509,
                    danger: 0xc92323,
                    ..Theme::light()
                },
                Self::Dark => Theme {
                    foreground: 0xf4f4f5,
                    surface: 0x111113,
                    accent: 0xf4f4f5,
                    on_accent: 0x18181b,
                    muted: 0xa1a1aa,
                    panel: 0x19191c,
                    control: 0x1d1d21,
                    selection: 0x2c2c31,
                    border: 0x27272b,
                    control_hover: 0x2c2c31,
                    control_pressed: 0x38383e,
                    accent_hover: 0xdcdce0,
                    accent_pressed: 0xc2c2c8,
                    focus: 0xa1a1aa,
                    info: 0x64c9ff,
                    success: 0x35d49a,
                    warning: 0xf5b84a,
                    danger: 0xff6573,
                    ..Theme::dark()
                },
            }
        }
    }
}

/// The title and session bars use a separate surface from cards and controls.
pub fn chrome(theme: Theme) -> Color {
    if theme.surface == LIGHT_SURFACE {
        Color::Literal(0xececee)
    } else {
        Color::Literal(0x0b0b0c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appearance_survives_reopen_in_the_same_config_directory() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("plico-appearance-{}-{nonce}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let config = dir.join("config.toml");
        let config = config.to_str().unwrap();

        assert_eq!(Appearance::load(Some(config)), Appearance::Dark);
        Appearance::Light.save(config).unwrap();
        assert_eq!(Appearance::load(Some(config)), Appearance::Light);
        Appearance::Dark.save(config).unwrap();
        assert_eq!(Appearance::load(Some(config)), Appearance::Dark);
        assert!(!Path::new(config).exists());

        fs::remove_file(Appearance::preference_path(config)).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
