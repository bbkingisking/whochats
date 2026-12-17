use super::Status;
use anyhow::{Context, Result, ensure};
use reqwest::blocking::Client;
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
    time::Duration,
};

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    digest: Option<String>,
}

fn select(release: Release, current: &Version) -> Result<Option<(Version, Asset)>> {
    let version = Version::parse(
        release
            .tag_name
            .strip_prefix('v')
            .context("Expected a v-prefixed tag")?,
    )?;
    if !version.pre.is_empty() || !version.cmp_precedence(current).is_gt() {
        return Ok(None);
    }
    let name = format!("whochats-{version}-linux-aarch64");
    let asset = release
        .assets
        .into_iter()
        .find(|a| a.name == name)
        .context("Missing Linux ARM64 executable")?;
    ensure!(
        (1..=512 * 1024 * 1024).contains(&asset.size),
        "Invalid executable size"
    );
    Ok(Some((version, asset)))
}

pub(super) fn run(repo: &str, path: std::path::PathBuf) -> Result<Status> {
    let client = Client::builder()
        .https_only(true)
        .user_agent(concat!("whochats/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(600))
        .build()?;
    let response = client
        .get(format!(
            "https://api.github.com/repos/{repo}/releases/latest"
        ))
        .timeout(Duration::from_secs(30))
        .send()?
        .error_for_status()?;
    let Some((version, asset)) = select(
        response.json()?,
        &Version::parse(env!("CARGO_PKG_VERSION"))?,
    )?
    else {
        return Ok(Status::Idle);
    };
    let running = fs::metadata("/proc/self/exe")?;
    let download = client
        .get(format!(
            "https://github.com/{repo}/releases/download/v{version}/{}",
            asset.name
        ))
        .send()?
        .error_for_status()?;
    replace(&path, &running, &asset, download)?;
    Ok(Status::Ready(version.to_string()))
}

fn replace(path: &Path, running: &fs::Metadata, asset: &Asset, source: impl Read) -> Result<()> {
    let digest = asset.digest.as_deref().context("Missing release digest")?;
    let mut file =
        tempfile::NamedTempFile::new_in(path.parent().context("Missing install directory")?)?;
    let mut hash = Sha256::new();
    let mut input = source.take(asset.size + 1);
    let mut buffer = [0; 65536];
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        file.write_all(&buffer[..n])?;
        hash.update(&buffer[..n]);
    }
    ensure!(
        input.limit() == 1 && format!("sha256:{:x}", hash.finalize()) == digest,
        "Release verification failed"
    );
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(running.mode() & 0o755))?;
    file.as_file().sync_all()?;
    let installed = fs::symlink_metadata(path)?;
    ensure!(
        (installed.dev(), installed.ino()) == (running.dev(), running.ino()),
        "Executable changed during update"
    );
    file.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn asset() -> Asset {
        Asset {
            name: "whochats-1.10.0-linux-aarch64".into(),
            size: 3,
            digest: Some(format!("sha256:{:x}", Sha256::digest(b"new"))),
        }
    }

    #[test]
    fn only_newer_stable_matching_assets() {
        let current = Version::new(1, 9, 0);
        let release = |tag: &str| Release {
            tag_name: tag.into(),
            assets: vec![asset()],
        };
        for tag in ["v1.8.0", "v1.9.0", "v2.0.0-beta.1"] {
            assert!(select(release(tag), &current).unwrap().is_none());
        }
        assert!(select(release("v1.10.0"), &current).unwrap().is_some());
        assert!(select(release("v1.11.0"), &current).is_err());
    }

    #[test]
    fn verifies_before_replacing_and_preserves_a_later_install() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("whochats");
        fs::write(&path, b"old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o750)).unwrap();
        let running = fs::metadata(&path).unwrap();
        for bad in ["ne", "bad", "new!"] {
            assert!(replace(&path, &running, &asset(), bad.as_bytes()).is_err());
            assert_eq!(fs::read(&path).unwrap(), b"old");
        }
        replace(&path, &running, &asset(), &b"new"[..]).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o750);
        assert!(replace(&path, &running, &asset(), &b"new"[..]).is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
