use gpui_kit::{App, BorrowAppContext, Global, SharedString, component::Theme, px};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    io::Write,
    path::{Path, PathBuf},
};

pub const FONT_SIZES: std::ops::RangeInclusive<u8> = 11..=20;
pub const DEFAULT_FILE: &str = include_str!("../settings/default.yaml");
const HEADER: &str = "# Whochats preferences. Changes apply when a window is activated.\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Closing {
    #[default]
    KeepRunning,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReduceMotion {
    #[default]
    System,
    On,
    Off,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub closing: Closing,
    pub font_size: u8,
    pub reduce_motion: ReduceMotion,
}

const DEFAULTS: Settings = Settings {
    closing: Closing::KeepRunning,
    font_size: 14,
    reduce_motion: ReduceMotion::System,
};

impl Default for Settings {
    fn default() -> Self {
        DEFAULTS.clone()
    }
}

/// File errors never replace a usable in-memory configuration.
pub struct Preferences {
    settings: Settings,
    path: Option<PathBuf>,
    pub problem: Option<SharedString>,
}
impl Global for Preferences {}

impl Preferences {
    #[cfg(test)]
    pub(crate) fn for_test(path: PathBuf) -> Self {
        Self::read(path)
    }

    fn read(path: PathBuf) -> Self {
        let mut preferences = Self {
            settings: Settings::default(),
            path: Some(path),
            problem: None,
        };
        preferences.reload();
        preferences
    }

    fn reload(&mut self) {
        let Some(path) = self.path.as_ref() else {
            return;
        };
        match read(path) {
            Ok(settings) => {
                self.settings = settings;
                self.problem = None;
            }
            Err(error) => self.problem = Some(error.into()),
        }
    }

    fn change(&mut self, change: impl FnOnce(&mut Settings)) -> Result<(), String> {
        // Check the disk again: a hand edit since activation must not be lost.
        self.reload();
        if let Some(problem) = &self.problem {
            return Err(problem.to_string());
        }
        let mut next = self.settings.clone();
        change(&mut next);
        next.validate()?;
        let path = self
            .path
            .as_ref()
            .ok_or("Could not resolve the settings directory")?;
        if next != self.settings {
            save(path, &next)?;
        }
        self.settings = next;
        Ok(())
    }
}

impl Settings {
    pub fn get(cx: &App) -> &Self {
        cx.try_global::<Preferences>()
            .map(|preferences| &preferences.settings)
            .unwrap_or(&DEFAULTS)
    }

    pub fn defaults() -> &'static Self {
        &DEFAULTS
    }

    fn validate(&self) -> Result<(), String> {
        if !FONT_SIZES.contains(&self.font_size) {
            return Err("font_size must be between 11 and 20 pixels".into());
        }
        Ok(())
    }

    pub fn update(cx: &mut App, change: impl FnOnce(&mut Self)) {
        cx.update_global::<Preferences, _>(|preferences, _| {
            if let Err(error) = preferences.change(change) {
                preferences.problem = Some(error.into());
            }
        });
        apply(cx);
    }
}

fn parse(text: &str) -> Result<Settings, String> {
    let blank = text
        .lines()
        .all(|line| line.trim().is_empty() || line.trim_start().starts_with('#'));
    let settings = if blank {
        Settings::default()
    } else {
        serde_saphyr::from_str::<Settings>(text).map_err(|error| error.to_string())?
    };
    settings.validate()?;
    Ok(settings)
}

fn read(path: &Path) -> Result<Settings, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse(&text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
        Err(error) => Err(format!("Could not read settings.yaml: {error}")),
    }
}

fn save(path: &Path, settings: &Settings) -> Result<(), String> {
    let yaml = serde_saphyr::to_string(settings).map_err(|error| error.to_string())?;
    write_file(path, &format!("{HEADER}\n{yaml}"), false)
}

fn write_file(path: &Path, text: &str, readonly: bool) -> Result<(), String> {
    let written = (|| -> anyhow::Result<()> {
        let directory = path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("Settings file needs a directory"))?;
        std::fs::create_dir_all(directory)?;
        let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
        temporary.write_all(text.as_bytes())?;
        temporary.as_file().sync_all()?;
        if readonly {
            let mut permissions = temporary.as_file().metadata()?.permissions();
            permissions.set_readonly(true);
            temporary.as_file().set_permissions(permissions)?;
        }
        temporary.persist(path)?;
        Ok(())
    })();
    written.map_err(|error| format!("Could not save {}: {error}", path.display()))
}

fn config_path(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    xdg.map(Path::new)
        .filter(|path| path.is_absolute())
        .map(Path::to_path_buf)
        .or_else(|| {
            home.map(Path::new)
                .filter(|path| path.is_absolute())
                .map(|home| home.join(".config"))
        })
        .map(|directory| directory.join("whochats/settings.yaml"))
}

pub fn path(cx: &App) -> Option<&Path> {
    cx.try_global::<Preferences>()?.path.as_deref()
}

pub fn init(cx: &mut App) {
    log::debug!("Loading application preferences");
    let preferences = match config_path(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    ) {
        Some(path) => Preferences::read(path),
        None => Preferences {
            settings: Settings::default(),
            path: None,
            problem: Some(
                "An absolute XDG_CONFIG_HOME or HOME is required to save preferences".into(),
            ),
        },
    };
    log::debug!(
        "Preferences loaded (using_defaults_or_retained_values={})",
        preferences.problem.is_some()
    );
    cx.set_global(preferences);
    apply(cx);
}

pub fn reload(cx: &mut App) {
    log::debug!("Reloading application preferences");
    cx.update_global::<Preferences, _>(|preferences, _| preferences.reload());
    apply(cx);
}

fn apply(cx: &mut App) {
    use gpui_kit::base::{ReduceMotionPreference, set_reduce_motion_preference};
    let settings = Settings::get(cx).clone();
    Theme::update(cx, |theme| theme.font_size = px(settings.font_size.into()));
    set_reduce_motion_preference(
        match settings.reduce_motion {
            ReduceMotion::System => ReduceMotionPreference::System,
            ReduceMotion::On => ReduceMotionPreference::Reduce,
            ReduceMotion::Off => ReduceMotionPreference::Allow,
        },
        cx,
    );
    cx.refresh_windows();
}

pub fn edit_file(cx: &mut App) {
    let Some(path) = path(cx).map(Path::to_owned) else {
        return;
    };
    if !path.exists() {
        if let Err(error) = save(&path, Settings::get(cx)) {
            cx.update_global::<Preferences, _>(|preferences, _| {
                preferences.problem = Some(error.into())
            });
            return;
        }
    }
    cx.open_url(
        &url::Url::from_file_path(path)
            .expect("absolute settings path")
            .to_string(),
    );
}

pub fn open_defaults(cx: &mut App) {
    let Some(path) = path(cx)
        .and_then(Path::parent)
        .map(|directory| directory.join("default-settings.yaml"))
    else {
        return;
    };
    match write_file(&path, DEFAULT_FILE, true) {
        Ok(()) => cx.open_url(
            &url::Url::from_file_path(path)
                .expect("absolute settings path")
                .to_string(),
        ),
        Err(error) => cx.update_global::<Preferences, _>(|preferences, _| {
            preferences.problem = Some(error.into())
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_yaml_and_partial_edits_are_validated() {
        assert_eq!(parse(DEFAULT_FILE).unwrap(), Settings::default());
        assert_eq!(parse("# preferences\n").unwrap(), Settings::default());
        assert_eq!(
            parse("reduce_motion: on\n").unwrap().reduce_motion,
            ReduceMotion::On
        );
        for invalid in [
            "font_size: 99",
            "font_size: -1",
            "closing: hide_forever",
            "unknown: true",
            "font_size: [",
        ] {
            assert!(parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn malformed_edits_keep_last_good_settings_and_are_never_overwritten() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.yaml");
        std::fs::write(&path, "font_size: 18\n").unwrap();
        let mut preferences = Preferences::read(path.clone());
        assert_eq!(preferences.settings.font_size, 18);
        let malformed = "font_size: [broken\n";
        std::fs::write(&path, malformed).unwrap();
        preferences.reload();
        assert_eq!(preferences.settings.font_size, 18);
        assert!(preferences.problem.is_some());
        assert!(
            preferences
                .change(|settings| settings.closing = Closing::Quit)
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), malformed);
        std::fs::write(&path, "font_size: 16\n").unwrap();
        preferences
            .change(|settings| settings.closing = Closing::Quit)
            .unwrap();
        assert_eq!(read(&path).unwrap().closing, Closing::Quit);
        assert_eq!(read(&path).unwrap().font_size, 16);
        assert!(preferences.problem.is_none());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn config_directory_is_account_independent_and_requires_absolute_paths() {
        assert_eq!(
            config_path(Some(OsStr::new("/tmp/config")), None).unwrap(),
            PathBuf::from("/tmp/config/whochats/settings.yaml")
        );
        assert_eq!(
            config_path(Some(OsStr::new("relative")), Some(OsStr::new("/tmp/home"))).unwrap(),
            PathBuf::from("/tmp/home/.config/whochats/settings.yaml")
        );
        assert_eq!(config_path(None, None), None);
    }
}
