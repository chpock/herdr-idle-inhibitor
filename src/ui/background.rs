use ratatui::style::Color;
use serde::Deserialize;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

pub(super) fn load() -> (Color, &'static str) {
    match read(&config_path(|key| std::env::var_os(key))) {
        Ok(background) => background,
        Err(reason) => (Color::Reset, reason),
    }
}

fn config_path(get: impl Fn(&str) -> Option<OsString>) -> PathBuf {
    if let Some(path) = get("HERDR_CONFIG_PATH") {
        return path.into();
    }
    if let Some(path) = get("XDG_CONFIG_HOME") {
        return PathBuf::from(path).join("herdr/config.toml");
    }
    #[cfg(windows)]
    {
        if let Some(path) = get("APPDATA") {
            return PathBuf::from(path).join("herdr/config.toml");
        }
        if let Some(path) = get("USERPROFILE") {
            return PathBuf::from(path).join("AppData/Roaming/herdr/config.toml");
        }
    }
    get("HOME")
        .map(|home| PathBuf::from(home).join(".config/herdr/config.toml"))
        .unwrap_or_else(|| std::env::temp_dir().join("herdr/config.toml"))
}

fn read(path: &Path) -> Result<(Color, &'static str), &'static str> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => parse(""),
        Err(_) => Err("Herdr theme unreadable; terminal background"),
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Document {
    theme: Theme,
}
#[derive(Default, Deserialize)]
#[serde(default)]
struct Theme {
    name: Option<String>,
    auto_switch: bool,
    custom: Custom,
}
#[derive(Default, Deserialize)]
#[serde(default)]
struct Custom {
    panel_bg: Option<String>,
}

fn parse(text: &str) -> Result<(Color, &'static str), &'static str> {
    let doc: Document = toml::from_str(text.strip_prefix('\u{feff}').unwrap_or(text))
        .map_err(|_| "Herdr theme invalid; terminal background")?;
    let theme = doc.theme;
    let (color, mut notice) = match theme.custom.panel_bg {
        Some(value) => custom_color(&value)
            .map(|color| (color, ""))
            .unwrap_or((Color::Cyan, "Unknown panel_bg; using cyan background")),
        None => named_background(theme.name.as_deref().unwrap_or("catppuccin"))
            .map(|color| (color, ""))
            .unwrap_or((
                Color::Rgb(24, 24, 37),
                "Unknown Herdr theme; Catppuccin background",
            )),
    };
    if theme.auto_switch {
        notice = if notice.is_empty() {
            "Herdr auto_switch: background may differ"
        } else {
            "Herdr theme fallback; auto_switch may differ"
        };
    }
    Ok((color, notice))
}

// Only panel_bg from Herdr 0.9.3, not a second full theme system.
// https://github.com/herdrdev/herdr/blob/7b116c05bfda646af39d2524c54e70c751f57ee8/src/app/state.rs
fn named_background(name: &str) -> Option<Color> {
    Some(
        match name.to_lowercase().replace([' ', '_'], "-").as_str() {
            "catppuccin-latte" | "latte" | "light" => Color::Rgb(239, 241, 245),
            "terminal" => Color::Reset,
            "tokyo-night" | "tokyonight" => Color::Rgb(26, 27, 38),
            "tokyo-night-day" | "tokyo-day" | "tokyonight-day" => Color::Rgb(225, 226, 231),
            "dracula" => Color::Rgb(40, 42, 54),
            "nord" => Color::Rgb(46, 52, 64),
            "gruvbox" | "gruvbox-dark" => Color::Rgb(40, 40, 40),
            "gruvbox-light" => Color::Rgb(251, 241, 199),
            "one-dark" | "onedark" => Color::Rgb(40, 44, 52),
            "one-light" | "onelight" => Color::Rgb(250, 250, 250),
            "solarized" | "solarized-dark" => Color::Rgb(0, 43, 54),
            "solarized-light" => Color::Rgb(253, 246, 227),
            "kanagawa" => Color::Rgb(31, 31, 40),
            "kanagawa-lotus" | "lotus" => Color::Rgb(242, 236, 188),
            "rose-pine" | "rosepine" => Color::Rgb(25, 23, 36),
            "rose-pine-dawn" | "rosepine-dawn" | "dawn" => Color::Rgb(250, 244, 237),
            "vesper" => Color::Rgb(26, 26, 26),
            "catppuccin" | "catppuccin-mocha" => Color::Rgb(24, 24, 37),
            _ => return None,
        },
    )
}

// Match Herdr's config/theme.rs syntax and its cyan fallback for invalid colors.
fn custom_color(value: &str) -> Option<Color> {
    let value = value.trim().to_lowercase();
    if let Some(hex) = value.strip_prefix('#') {
        if hex.is_ascii()
            && hex.len() == 6
            && let Ok(rgb) = u32::from_str_radix(hex, 16)
        {
            return Some(Color::Rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8));
        }
        if hex.is_ascii()
            && hex.len() == 3
            && let Ok(rgb) = u16::from_str_radix(hex, 16)
        {
            return Some(Color::Rgb(
                ((rgb >> 8) & 15) as u8 * 17,
                ((rgb >> 4) & 15) as u8 * 17,
                (rgb & 15) as u8 * 17,
            ));
        }
    }
    if let Some(inner) = value.strip_prefix("rgb(").and_then(|s| s.strip_suffix(')')) {
        let parts: Vec<_> = inner.split(',').map(|p| p.trim().parse::<u8>()).collect();
        if let [Ok(r), Ok(g), Ok(b)] = parts.as_slice() {
            return Some(Color::Rgb(*r, *g, *b));
        }
    }
    Some(match value.as_str() {
        "reset" | "default" | "none" | "transparent" => Color::Reset,
        "black" => Color::Black,
        "red" => Color::Red,
        "green" => Color::Green,
        "yellow" => Color::Yellow,
        "blue" => Color::Blue,
        "cyan" => Color::Cyan,
        "magenta" | "purple" => Color::Magenta,
        "white" => Color::White,
        "gray" | "grey" => Color::Gray,
        "darkgray" | "darkgrey" => Color::DarkGray,
        "lightred" => Color::LightRed,
        "lightgreen" => Color::LightGreen,
        "lightyellow" => Color::LightYellow,
        "lightblue" => Color::LightBlue,
        "lightmagenta" => Color::LightMagenta,
        "lightcyan" => Color::LightCyan,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Herdr 0.9.3, 7b116c05: src/app/state.rs::Palette and config/theme.rs.
    #[test]
    fn all_herdr_093_panel_backgrounds_and_aliases_match() {
        for (name, color) in [
            ("catppuccin", Color::Rgb(24, 24, 37)),
            ("catppuccin-latte", Color::Rgb(239, 241, 245)),
            ("terminal", Color::Reset),
            ("tokyo-night", Color::Rgb(26, 27, 38)),
            ("tokyo-night-day", Color::Rgb(225, 226, 231)),
            ("dracula", Color::Rgb(40, 42, 54)),
            ("nord", Color::Rgb(46, 52, 64)),
            ("gruvbox", Color::Rgb(40, 40, 40)),
            ("gruvbox-light", Color::Rgb(251, 241, 199)),
            ("one-dark", Color::Rgb(40, 44, 52)),
            ("one-light", Color::Rgb(250, 250, 250)),
            ("solarized", Color::Rgb(0, 43, 54)),
            ("solarized-light", Color::Rgb(253, 246, 227)),
            ("kanagawa", Color::Rgb(31, 31, 40)),
            ("kanagawa-lotus", Color::Rgb(242, 236, 188)),
            ("rose-pine", Color::Rgb(25, 23, 36)),
            ("rose-pine-dawn", Color::Rgb(250, 244, 237)),
            ("vesper", Color::Rgb(26, 26, 26)),
            ("CATPPUCCIN_MOCHA", Color::Rgb(24, 24, 37)),
            ("latte", Color::Rgb(239, 241, 245)),
            ("light", Color::Rgb(239, 241, 245)),
            ("tokyonight", Color::Rgb(26, 27, 38)),
            ("tokyo-day", Color::Rgb(225, 226, 231)),
            ("tokyonight-day", Color::Rgb(225, 226, 231)),
            ("gruvbox-dark", Color::Rgb(40, 40, 40)),
            ("onedark", Color::Rgb(40, 44, 52)),
            ("onelight", Color::Rgb(250, 250, 250)),
            ("solarized-dark", Color::Rgb(0, 43, 54)),
            ("lotus", Color::Rgb(242, 236, 188)),
            ("rosepine", Color::Rgb(25, 23, 36)),
            ("rosepine-dawn", Color::Rgb(250, 244, 237)),
            ("dawn", Color::Rgb(250, 244, 237)),
            ("TokYo Night", Color::Rgb(26, 27, 38)),
        ] {
            assert_eq!(
                parse(&format!("[theme]\nname = '{name}'")).unwrap(),
                (color, ""),
                "{name}"
            );
        }
        assert_eq!(parse("").unwrap().0, Color::Rgb(24, 24, 37));
        assert_eq!(
            parse("[theme]\nname = 'typo'").unwrap(),
            (
                Color::Rgb(24, 24, 37),
                "Unknown Herdr theme; Catppuccin background"
            )
        );
    }

    #[test]
    fn overrides_use_herdr_color_syntax_and_ignore_other_colors() {
        for (text, color) in [
            ("#123abc", Color::Rgb(18, 58, 188)),
            ("#aBc", Color::Rgb(170, 187, 204)),
            ("rgb(1, 2, 255)", Color::Rgb(1, 2, 255)),
            ("PURPLE", Color::Magenta),
            ("darkgrey", Color::DarkGray),
            ("lightred", Color::LightRed),
            ("white", Color::White),
            ("reset", Color::Reset),
            ("default", Color::Reset),
            ("none", Color::Reset),
            ("transparent", Color::Reset),
            ("CYAN", Color::Cyan),
        ] {
            let input = format!(
                "[theme]\nname = 'gruvbox'\n[theme.custom]\npanel_bg = '{text}'\ntext = '#ffffff'\naccent = '#ff0000'"
            );
            assert_eq!(parse(&input).unwrap(), (color, ""), "{text}");
        }
        assert_eq!(
            parse("[theme]\nname = 'gruvbox'\n[theme.custom.light]\npanel_bg = '#ffffff'").unwrap(),
            (Color::Rgb(40, 40, 40), "")
        );
        let auto = "[theme]\nname = 'gruvbox'\nauto_switch = true\nlight_name = 'one-light'";
        assert_eq!(
            parse(auto).unwrap(),
            (
                Color::Rgb(40, 40, 40),
                "Herdr auto_switch: background may differ"
            )
        );
        for invalid in ["bad-color", "#ééé", "rgb(256,0,0)", "#12gg44"] {
            let source = format!("[theme.custom]\npanel_bg = '{invalid}'");
            assert_eq!(
                parse(&source).unwrap(),
                (Color::Cyan, "Unknown panel_bg; using cyan background")
            );
        }
        assert_eq!(
            parse("[theme]\nname = 'private/path'\nauto_switch = true").unwrap(),
            (
                Color::Rgb(24, 24, 37),
                "Herdr theme fallback; auto_switch may differ"
            )
        );
        assert!(parse("[theme]\nname = 1").is_err());
        assert!(parse("[theme.custom]\npanel_bg = 1").is_err());
        assert!(parse("[theme\n").is_err());
        assert_eq!(
            parse("\u{feff}[theme]\nname = 'gruvbox'").unwrap().0,
            Color::Rgb(40, 40, 40)
        );
    }

    #[test]
    fn config_path_matches_herdr_precedence() {
        use std::ffi::OsString;
        let env = |pairs: &[(&str, &str)]| {
            config_path(|key| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| OsString::from(v))
            })
        };
        assert_eq!(
            env(&[
                ("HERDR_CONFIG_PATH", "/custom/config.toml"),
                ("XDG_CONFIG_HOME", "/xdg"),
                ("HOME", "/home/test")
            ]),
            std::path::PathBuf::from("/custom/config.toml")
        );
        assert_eq!(
            env(&[
                ("XDG_CONFIG_HOME", "/xdg"),
                ("HOME", "/home/test"),
                ("APPDATA", "/roaming")
            ]),
            std::path::PathBuf::from("/xdg/herdr/config.toml")
        );
        assert_eq!(
            env(&[("HOME", "/home/test")]),
            std::path::PathBuf::from("/home/test/.config/herdr/config.toml")
        );
        #[cfg(windows)]
        {
            assert_eq!(
                env(&[("APPDATA", "/roaming"), ("USERPROFILE", "/profile")]),
                std::path::PathBuf::from("/roaming/herdr/config.toml")
            );
            assert_eq!(
                env(&[("USERPROFILE", "/profile")]),
                std::path::PathBuf::from("/profile/AppData/Roaming/herdr/config.toml")
            );
        }
    }

    #[test]
    fn reading_never_writes_config_and_reopening_loads_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert_eq!(read(&path).unwrap().0, Color::Rgb(24, 24, 37));
        assert!(!path.exists());
        let source = "[theme]\nname = 'gruvbox'";
        std::fs::write(&path, source).unwrap();
        let opened = read(&path).unwrap();
        std::fs::write(&path, "[theme]\nname = 'one-light'").unwrap();
        assert_eq!(opened.0, Color::Rgb(40, 40, 40));
        assert_eq!(read(&path).unwrap().0, Color::Rgb(250, 250, 250));
        std::fs::write(&path, "[broken\n").unwrap();
        assert!(read(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[broken\n");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(read(&path).is_err());
    }
}
