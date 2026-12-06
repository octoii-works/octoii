//! The desktop owns client-local appearance and selected theme files.

use std::{
    fs, io,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use objc2::MainThreadMarker;
use objc2_app_kit::NSApplication;
use octara::prelude::ColorScheme;
use octoii_ui::design::appearance::{ClientAppearancePrefs, ImportedTheme};

pub(super) const MAX_THEME_BYTES: usize = 64 * 1024;
const MAX_APPEARANCE_BYTES: u64 = 128 * 1024;

pub(super) struct Appearance {
    path: PathBuf,
    prefs: ClientAppearancePrefs,
}

impl Appearance {
    pub(super) fn load(profile: &Path) -> io::Result<Self> {
        let path = profile.join("client-appearance.json");
        let mut prefs: ClientAppearancePrefs = match fs::File::open(&path) {
            Ok(file) => {
                let mut data = Vec::new();
                file.take(MAX_APPEARANCE_BYTES + 1).read_to_end(&mut data)?;
                if data.len() as u64 > MAX_APPEARANCE_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Client appearance is too large",
                    ));
                }
                serde_json::from_slice(&data)?
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                ClientAppearancePrefs::default()
            }
            Err(error) => return Err(error),
        };
        prefs.normalize();
        Ok(Self { path, prefs })
    }

    pub(super) fn prefs(&self) -> &ClientAppearancePrefs {
        &self.prefs
    }

    pub(super) fn save(&mut self, mut prefs: ClientAppearancePrefs) -> io::Result<bool> {
        prefs.normalize();
        if self.prefs == prefs {
            return Ok(false);
        }
        let profile = self
            .path
            .parent()
            .expect("appearance file has a profile root");
        let mut file = tempfile::NamedTempFile::new_in(profile)?;
        serde_json::to_writer(file.as_file_mut(), &prefs)?;
        file.as_file().sync_all()?;
        file.persist(&self.path).map_err(|error| error.error)?;
        self.prefs = prefs;
        Ok(true)
    }
}

pub(super) fn system_scheme() -> ColorScheme {
    let main = MainThreadMarker::new().expect("AppKit requires the main thread");
    let appearance = NSApplication::sharedApplication(main).effectiveAppearance();
    if appearance.name().to_string().contains("Dark") {
        ColorScheme::Dark
    } else {
        ColorScheme::Light
    }
}

pub(super) fn import_theme(name: String, bytes: Vec<u8>) -> Result<ImportedTheme, String> {
    if bytes.len() > MAX_THEME_BYTES {
        return Err("The selected palette exceeds 64 KiB.".into());
    }
    if bytes.starts_with(b"<?xml") || bytes.starts_with(b"bplist") {
        return plist_theme(name, bytes);
    }
    text_theme(name, &bytes)
}

fn text_theme(name: String, bytes: &[u8]) -> Result<ImportedTheme, String> {
    let source = std::str::from_utf8(bytes).map_err(|_| "The palette must be UTF-8.")?;
    let mut background = None;
    let mut foreground = None;
    let mut selection = None;
    let mut colors = [None; 16];
    for line in source.lines() {
        let Some((key, value)) = line.trim().split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key == "palette" {
            let (index, value) = value.split_once('=').ok_or("Invalid ANSI palette row.")?;
            let index: usize = index.trim().parse().map_err(|_| "Invalid ANSI index.")?;
            let target = colors
                .get_mut(index)
                .ok_or("ANSI index must be between 0 and 15.")?;
            *target = Some(hex_color(value)?);
        } else if let Some(target) = match key {
            "background" => Some(&mut background),
            "foreground" => Some(&mut foreground),
            "selection-background" => Some(&mut selection),
            _ => None,
        } {
            *target = Some(hex_color(value)?);
        }
    }
    finish_theme(name, background, foreground, selection, colors)
}

fn hex_color(value: &str) -> Result<u32, String> {
    let value = value.trim();
    let value = value.strip_prefix('#').unwrap_or(value);
    if value.len() == 6 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return u32::from_str_radix(value, 16).map_err(|_| "Invalid RGB color.".into());
    }
    Err("Use six hexadecimal digits per RGB color.".into())
}

fn plist_theme(name: String, bytes: Vec<u8>) -> Result<ImportedTheme, String> {
    let mut plutil = Command::new("/usr/bin/plutil")
        .args(["-convert", "json", "-o", "-", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    let keep = plutil.stdin.take().expect("pipe requested");
    // Drain output concurrently with input so neither pipe can block on a large palette.
    let feed = std::thread::spawn(move || (&keep).write_all(&bytes));
    let converted = plutil
        .wait_with_output()
        .map_err(|error| error.to_string())?;
    feed.join()
        .map_err(|_| "Could not read selected theme.")?
        .map_err(|_| "Could not read selected theme.")?;
    if !converted.status.success() || converted.stdout.len() > MAX_THEME_BYTES * 2 {
        return Err("The palette property list is invalid.".into());
    }
    let json: serde_json::Value = serde_json::from_slice(&converted.stdout)
        .map_err(|_| "The palette property list is invalid.")?;
    let color = |key: &str| -> Option<u32> {
        let color = json.get(key)?;
        ["Red Component", "Green Component", "Blue Component"]
            .into_iter()
            .try_fold(0, |rgb, channel| {
                let value = color.get(channel)?.as_f64()?;
                (0. ..=1.)
                    .contains(&value)
                    .then(|| (rgb << 8) | (value * 255.).round() as u32)
            })
    };
    finish_theme(
        name,
        color("Background Color"),
        color("Foreground Color"),
        color("Selection Color"),
        std::array::from_fn(|index| color(&format!("Ansi {index} Color"))),
    )
}

fn finish_theme(
    name: String,
    background: Option<u32>,
    foreground: Option<u32>,
    selection: Option<u32>,
    palette: [Option<u32>; 16],
) -> Result<ImportedTheme, String> {
    if palette.contains(&None) {
        return Err("The palette must specify all 16 ANSI colors.".into());
    }
    Ok(ImportedTheme {
        name: name
            .chars()
            .filter(|ch| !ch.is_control())
            .take(64)
            .collect(),
        background: background.ok_or("The palette must specify a background color.")?,
        foreground: foreground.ok_or("The palette must specify a foreground color.")?,
        selection,
        palette: palette.map(Option::unwrap_or_default),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_ui::design::appearance::ToolbarLayout;

    #[test]
    fn writes_only_client_appearance_and_restores_it() {
        let scratch = tempfile::tempdir().unwrap();
        let mut appearance = Appearance::load(scratch.path()).unwrap();
        let mut prefs = appearance.prefs().clone();
        prefs.toolbar_layout = ToolbarLayout::Below;
        prefs.sidebar_width = 255;
        assert!(appearance.save(prefs).unwrap());
        let restored = Appearance::load(scratch.path()).unwrap();
        assert_eq!(restored.prefs().toolbar_layout, ToolbarLayout::Below);
        assert_eq!(restored.prefs().sidebar_width, 254);
        assert_eq!(fs::read_dir(scratch.path()).unwrap().count(), 1);
    }

    #[test]
    fn accepts_complete_palettes_and_rejects_invalid_rows() {
        let mut source = String::from("background = #121314\nforeground = #ebecec\n");
        for index in 0..16 {
            source.push_str(&format!("palette = {index}=#{index:06x}\n"));
        }
        assert_eq!(
            text_theme("Night".into(), source.as_bytes())
                .unwrap()
                .palette[15],
            15
        );
        source.push_str("palette = 16=#444444\n");
        assert!(text_theme("Night".into(), source.as_bytes()).is_err());
    }
}
