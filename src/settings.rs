use gpui_kit::{App, AppContext, Entity, Global, component::Theme, px};
use lucille_settings::{SettingChoice, Store};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SettingChoice)]
#[serde(rename_all = "snake_case")]
pub enum Closing {
    /// Stay in the background when the app can be reopened.
    #[choice(label = "Keep running")]
    KeepRunning,
    /// Quit the application.
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SettingChoice)]
#[serde(rename_all = "lowercase")]
pub enum ReduceMotion {
    /// Follow the operating system.
    System,
    /// Reduce motion.
    On,
    /// Allow motion.
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SettingChoice)]
#[serde(rename_all = "lowercase")]
pub enum Updates {
    /// Install hourly and show a restart prompt.
    Notify,
    /// Install hourly without a prompt.
    Quiet,
    /// Check only on request.
    Off,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, lucille_settings::Settings)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// What happens when you close the main window.
    #[setting(default = Closing::KeepRunning)]
    pub closing: Closing,

    /// The base text size in pixels.
    #[setting(default = 14, range = 11..=20)]
    pub font_size: u8,

    /// Whether to reduce motion.
    #[setting(default = ReduceMotion::System)]
    pub reduce_motion: ReduceMotion,

    /// Automatic updates for Linux ARM64 release builds.
    #[setting(default = Updates::Notify)]
    pub updates: Updates,
}

pub type Preferences = Store<Settings>;

struct GlobalPreferences(Entity<Preferences>);
impl Global for GlobalPreferences {}

pub fn store(cx: &App) -> &Entity<Preferences> {
    &cx.global::<GlobalPreferences>().0
}

impl Settings {
    pub fn get(cx: &App) -> &Self {
        store(cx).read(cx).get()
    }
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

pub fn path() -> Option<PathBuf> {
    config_path(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

pub fn install(preferences: Preferences, cx: &mut App) {
    let store = cx.new(|_| preferences);
    cx.observe(&store, |_, cx| apply(cx)).detach();
    cx.set_global(GlobalPreferences(store));
    apply(cx);
}

pub fn reload(cx: &mut App) {
    let _ = lucille_settings_gpui::edit(&store(cx).clone(), cx, Store::reload);
}

fn apply(cx: &mut App) {
    use gpui_kit::base::{ReduceMotionPreference, set_reduce_motion_preference};
    let preferences = store(cx).read(cx);
    if let Some(problem) = preferences.problem() {
        log::warn!("Preferences: {problem}");
    }
    let settings = preferences.get().clone();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn documented_defaults_match_the_rust_contract() {
        use lucille_settings::Settings as _;
        assert_eq!(
            Settings::defaults_yaml().unwrap(),
            include_str!("../settings/default.yaml"),
            "Regenerate settings/default.yaml with `make settings-defaults`"
        );
    }

    #[test]
    fn legacy_yaml_and_manual_edits_use_the_whochats_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.yaml");
        std::fs::write(&path, "closing: quit\nfont_size: 18\nreduce_motion: on\n").unwrap();
        let mut store = Store::<Settings>::open(&path).unwrap();
        assert_eq!(store.problem(), None);
        assert_eq!(
            store.get(),
            &Settings {
                closing: Closing::Quit,
                font_size: 18,
                reduce_motion: ReduceMotion::On,
                updates: Updates::Notify,
            }
        );
        for invalid in [
            "font_size: 10",
            "font_size: 21",
            "closing: hide_forever",
            "reduce_motion: true",
        ] {
            std::fs::write(&path, invalid).unwrap();
            assert!(store.reload().is_err());
            assert!(store.reset().is_err());
            assert_eq!(store.get().font_size, 18);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), invalid);
        }
        std::fs::write(&path, "reduce_motion: off").unwrap();
        store.reload().unwrap();
        assert_eq!(store.get().reduce_motion, ReduceMotion::Off);
        assert_eq!(store.get().closing, Closing::KeepRunning);
        assert_eq!(store.get().font_size, 14);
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
