//! Recoverable macOS uninstall support for the Plico frontend.
//!
//! macOS has no package uninstaller for an `.app`.  Keep the destructive file
//! operations here, behind strict path validation, and let the UI own both the
//! confirmation and the final result dialog.

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::path::{Path, PathBuf};

pub const BUNDLE_ID: &str = "app.airhand.plico";
const SHARED_CONFIG_BUNDLE_ID: &str = "app.airhand.client";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Startup,
    Permissions,
    Configuration,
    Caches,
    CrashReports,
    Preferences,
    Application,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub step: Step,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub bundle: PathBuf,
    pub config_dir: Option<PathBuf>,
    pub executable_name: String,
}

impl Plan {
    pub fn current(config_file: Option<&str>) -> Option<Self> {
        let executable = std::env::current_exe().ok()?;
        Self::from_paths(&executable, config_file.map(Path::new))
    }

    fn from_paths(executable: &Path, config_file: Option<&Path>) -> Option<Self> {
        let bundle = installed_bundle(executable)?;
        let executable_name = executable.file_name()?.to_string_lossy().into_owned();
        Some(Self {
            bundle,
            config_dir: config_file.and_then(valid_shared_config_dir),
            executable_name,
        })
    }

    #[cfg(target_os = "macos")]
    pub fn run(&self) -> Vec<Failure> {
        let mut failures = Vec::new();
        let mut step = |kind, result: Result<(), String>| {
            if let Err(detail) = result {
                failures.push(Failure { step: kind, detail });
            }
        };

        step(
            Step::Startup,
            airhand_lib::native_frontend::prepare_uninstall(),
        );
        step(Step::Permissions, reset_permissions(BUNDLE_ID));
        if let Some(config_dir) = &self.config_dir {
            step(Step::Configuration, remove(config_dir));
        }
        step(Step::Caches, remove_caches(BUNDLE_ID));
        step(
            Step::CrashReports,
            remove_crash_reports(&self.executable_name),
        );
        step(Step::Preferences, remove_preferences(BUNDLE_ID));
        step(Step::Application, trash(&self.bundle));
        failures
    }
}

fn installed_bundle(executable: &Path) -> Option<PathBuf> {
    executable
        .ancestors()
        .find(|path| path.extension().is_some_and(|extension| extension == "app"))
        .map(Path::to_path_buf)
}

fn valid_shared_config_dir(config_file: &Path) -> Option<PathBuf> {
    if config_file.file_name()?.to_str()? != "config.toml" {
        return None;
    }
    let directory = config_file.parent()?;
    (directory.file_name()?.to_str()? == SHARED_CONFIG_BUNDLE_ID).then(|| directory.to_path_buf())
}

#[cfg(target_os = "macos")]
fn reset_permissions(bundle_id: &str) -> Result<(), String> {
    let output = std::process::Command::new("/usr/bin/tccutil")
        .args(["reset", "All", bundle_id])
        .output()
        .map_err(|error| format!("can't run tccutil: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "tccutil: {} {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

#[cfg(target_os = "macos")]
fn remove_caches(bundle_id: &str) -> Result<(), String> {
    let mut paths = Vec::new();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        paths.push(home.join("Library/Caches").join(bundle_id));
    }
    let temporary = std::env::temp_dir();
    if let Ok(entries) = std::fs::read_dir(&temporary) {
        paths.extend(entries.flatten().filter_map(|entry| {
            is_cache_of(&entry.file_name().to_string_lossy(), bundle_id).then(|| entry.path())
        }));
    }
    remove_all(paths)
}

fn is_cache_of(name: &str, bundle_id: &str) -> bool {
    name == bundle_id
        || name
            .strip_suffix(bundle_id)
            .is_some_and(|prefix| prefix.ends_with('+'))
}

#[cfg(target_os = "macos")]
fn remove_crash_reports(executable_name: &str) -> Result<(), String> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Ok(());
    };
    let mut paths = Vec::new();
    for directory in [
        home.join("Library/Logs/DiagnosticReports"),
        home.join("Library/Application Support/CrashReporter"),
    ] {
        if let Ok(entries) = std::fs::read_dir(directory) {
            paths.extend(entries.flatten().filter_map(|entry| {
                is_crash_report_of(&entry.file_name().to_string_lossy(), executable_name)
                    .then(|| entry.path())
            }));
        }
    }
    remove_all(paths)
}

fn is_crash_report_of(name: &str, executable_name: &str) -> bool {
    let Some(rest) = name.strip_prefix(executable_name) else {
        return false;
    };
    (rest.starts_with('-') && rest.ends_with(".ips"))
        || (rest.starts_with('_') && rest.ends_with(".plist"))
}

#[cfg(target_os = "macos")]
fn remove_preferences(bundle_id: &str) -> Result<(), String> {
    let output = std::process::Command::new("/usr/bin/defaults")
        .args(["delete", bundle_id])
        .output()
        .map_err(|error| format!("can't run defaults: {error}"))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() && !stderr.contains("not found") {
        return Err(format!("defaults: {} {}", output.status, stderr.trim()));
    }
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Ok(());
    };
    remove(&home.join(format!("Library/Preferences/{bundle_id}.plist")))
}

#[cfg(target_os = "macos")]
fn trash(path: &Path) -> Result<(), String> {
    use objc2_foundation::{NSFileManager, NSString, NSURL};

    let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
    NSFileManager::defaultManager()
        .trashItemAtURL_resultingItemURL_error(&url, None)
        .map_err(|error| {
            format!(
                "can't move {} to the Trash: {} {} ({})",
                path.display(),
                error.domain(),
                error.code(),
                error.localizedDescription()
            )
        })
}

#[cfg(target_os = "macos")]
fn remove_all(paths: impl IntoIterator<Item = PathBuf>) -> Result<(), String> {
    let errors = paths
        .into_iter()
        .filter_map(|path| remove(&path).err())
        .collect::<Vec<_>>();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

#[cfg(target_os = "macos")]
fn remove(path: &Path) -> Result<(), String> {
    let result = if path.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    match result {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_installed_app_bundle_is_offered_for_uninstall() {
        let plan = Plan::from_paths(
            Path::new("/Applications/Airhand.app/Contents/MacOS/Airhand"),
            Some(Path::new(
                "/Users/test/Library/Application Support/app.airhand.client/config.toml",
            )),
        )
        .unwrap();
        assert_eq!(plan.bundle, Path::new("/Applications/Airhand.app"));
        assert_eq!(
            plan.config_dir.as_deref(),
            Some(Path::new(
                "/Users/test/Library/Application Support/app.airhand.client"
            ))
        );
        assert!(Plan::from_paths(Path::new("/tmp/plico-airhand"), None).is_none());
    }

    #[test]
    fn refuses_to_delete_an_unexpected_configuration_directory() {
        for path in [
            "/Users/test/Library/Application Support/other/config.toml",
            "/Users/test/Library/Application Support/app.airhand.client/other.toml",
            "/Users/test/Library/Application Support/config.toml",
        ] {
            assert!(valid_shared_config_dir(Path::new(path)).is_none(), "{path}");
        }
    }

    #[test]
    fn cache_and_crash_filters_do_not_match_other_apps() {
        assert!(is_cache_of("app.airhand.plico", BUNDLE_ID));
        assert!(is_cache_of(
            "com.apple.WebKit.GPU+app.airhand.plico",
            BUNDLE_ID
        ));
        assert!(!is_cache_of("app.airhand.plico.other", BUNDLE_ID));
        assert!(is_crash_report_of("Airhand-2026-11-18.ips", "Airhand"));
        assert!(is_crash_report_of("Airhand_ABC.plist", "Airhand"));
        assert!(!is_crash_report_of("Airhand.ips", "Airhand"));
        assert!(!is_crash_report_of("Other-2026-11-18.ips", "Airhand"));
    }
}
