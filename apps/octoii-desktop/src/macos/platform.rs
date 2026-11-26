use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
};

use objc2::{MainThreadMarker, rc::autoreleasepool};
use objc2_app_kit::{NSApplication, NSWorkspace};
use objc2_foundation::{NSArray, NSString, NSURL};
use octoii_daemon::launchd;
use octoii_ui::{
    BrowserNavigation, BrowserSnapshotCallback, PlatformBridge, WorkspaceDestination,
    theme::{ThemeSettings, ThemeVariant},
};

use super::browser;

pub(super) struct Desktop {
    directory: PathBuf,
    daemon: PathBuf,
}

impl Desktop {
    pub(super) fn new(directory: PathBuf, daemon: PathBuf) -> Self {
        Self { directory, daemon }
    }

    fn theme_path(&self) -> PathBuf {
        self.directory.join("appearance.json")
    }

    fn write_theme(&self, settings: &ThemeSettings) -> io::Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        serde_json::to_writer_pretty(&mut file, settings)?;
        file.as_file().sync_all()?;
        file.persist(self.theme_path())
            .map_err(|error| error.error)?;
        fs::File::open(&self.directory)?.sync_all()
    }
}

impl PlatformBridge for Desktop {
    fn system_theme(&self) -> ThemeVariant {
        let Some(main) = MainThreadMarker::new() else {
            return ThemeVariant::Light;
        };
        autoreleasepool(|_| {
            let light = objc2_foundation::ns_string!("NSAppearanceNameAqua");
            let dark = objc2_foundation::ns_string!("NSAppearanceNameDarkAqua");
            let appearance = NSApplication::sharedApplication(main).effectiveAppearance();
            let names = NSArray::from_slice(&[light, dark]);
            match appearance.bestMatchFromAppearancesWithNames(&names) {
                Some(name) if &*name == dark => ThemeVariant::Dark,
                _ => ThemeVariant::Light,
            }
        })
    }

    fn load_theme(&self) -> Option<ThemeSettings> {
        let path = self.theme_path();
        let result = fs::read(&path)
            .and_then(|bytes| serde_json::from_slice(&bytes).map_err(io::Error::from));
        match result {
            Ok(settings) => Some(settings),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => {
                eprintln!("octoii-desktop: cannot load {}: {error}", path.display());
                None
            }
        }
    }

    fn save_theme(&self, settings: &ThemeSettings) -> Result<(), String> {
        self.write_theme(settings)
            .map_err(|error| format!("cannot save {}: {error}", self.theme_path().display()))
    }

    fn native_browser(&self) -> bool {
        true
    }

    fn browser_navigation(&self, navigation: BrowserNavigation) -> Result<(), String> {
        browser::navigate(navigation)
    }

    fn browser_location(&self) -> Option<String> {
        browser::location()
    }

    fn snapshot_browser(&self, done: BrowserSnapshotCallback) {
        done(browser::snapshot());
    }

    fn open_workspace(&self, path: &Path, destination: WorkspaceDestination) -> Result<(), String> {
        let directory = path
            .canonicalize()
            .map_err(|error| format!("{}: {error}", path.display()))?;
        if !directory.is_dir() {
            return Err(format!("{} is not a directory", directory.display()));
        }
        let (name, bundle) = match destination {
            WorkspaceDestination::Folder => ("Finder", "com.apple.finder"),
            WorkspaceDestination::Editor => ("Visual Studio Code", "com.microsoft.VSCode"),
            WorkspaceDestination::Terminal => ("Terminal", "com.apple.Terminal"),
        };
        let output = Command::new("/usr/bin/open")
            .args(["-b", bundle])
            .arg(&directory)
            .output()
            .map_err(|error| format!("cannot open {} in {name}: {error}", directory.display()))?;
        if output.status.success() {
            return Ok(());
        }
        let detail = String::from_utf8_lossy(&output.stderr);
        Err(format!(
            "cannot open {} in {name}: {}",
            directory.display(),
            detail.trim()
        ))
    }

    fn open_url(&self, url: &str) -> Result<(), String> {
        let url = NSURL::URLWithString(&NSString::from_str(url))
            .ok_or_else(|| "invalid browser URL".to_string())?;
        if !browser::is_http_url(&url) {
            return Err("the external browser requires an HTTP or HTTPS URL".into());
        }
        if NSWorkspace::sharedWorkspace().openURL(&url) {
            Ok(())
        } else {
            Err("macOS could not open the URL in the default browser".into())
        }
    }

    fn launch_agent_installed(&self) -> Result<Option<bool>, String> {
        launchd::status_for(&self.directory)
            .map(|status| Some(status.installed))
            .map_err(|error| error.to_string())
    }

    fn install_launch_agent(&self) -> Result<(), String> {
        launchd::register(&self.directory, &self.daemon).map_err(|error| error.to_string())
    }

    fn uninstall_launch_agent(&self) -> Result<(), String> {
        launchd::uninstall_for(&self.directory).map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appearance_is_isolated_to_the_selected_profile() {
        let fixture = tempfile::tempdir().unwrap();
        let profile = Desktop::new(fixture.path().to_owned(), PathBuf::from("octoii"));
        assert!(profile.load_theme().is_none());
        let settings = ThemeSettings::default();
        profile.save_theme(&settings).unwrap();
        assert_eq!(profile.load_theme().unwrap(), settings);
        let other = tempfile::tempdir().unwrap();
        let other = Desktop::new(other.path().to_owned(), PathBuf::from("octoii"));
        assert!(other.load_theme().is_none());
    }
}
