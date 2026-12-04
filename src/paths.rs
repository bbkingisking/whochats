use anyhow::{Context, Result};
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

pub(crate) fn data_dir() -> Result<PathBuf> {
    resolve_data_dir(
        std::env::var_os("XDG_DATA_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

fn resolve_data_dir(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Result<PathBuf> {
    // XDG requires absolute paths; empty and relative values use the default.
    let base = xdg
        .map(Path::new)
        .filter(|path| path.is_absolute())
        .map(Path::to_path_buf)
        .or_else(|| {
            home.map(Path::new)
                .filter(|path| path.is_absolute())
                .map(|home| home.join(".local/share"))
        })
        .context("An absolute XDG_DATA_HOME or HOME is required")?;
    Ok(base.join("whochats"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_xdg_data_home_does_not_require_home() {
        let root = std::env::temp_dir().join("whochats-xdg-test");
        assert_eq!(
            resolve_data_dir(Some(root.as_os_str()), None).unwrap(),
            root.join("whochats")
        );
    }

    #[test]
    fn unset_empty_and_relative_xdg_values_use_home() {
        let home = std::env::temp_dir().join("whochats-home-test");
        for xdg in [None, Some(OsStr::new("")), Some(OsStr::new("relative"))] {
            assert_eq!(
                resolve_data_dir(xdg, Some(home.as_os_str())).unwrap(),
                home.join(".local/share/whochats")
            );
        }
        assert!(resolve_data_dir(None, None).is_err());
        assert!(resolve_data_dir(None, Some(OsStr::new(""))).is_err());
    }
}
