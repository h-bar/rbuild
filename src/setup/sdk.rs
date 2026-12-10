//! Apple macOS SDK inspection, Command Line Tools extraction, and cached SDK packaging.
use std::env;
use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;
use tempfile::TempDir;
use walkdir::WalkDir;

use super::sha256::Sha256;
use super::ssh::run_checked;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SdkInfo {
    pub path: PathBuf,
    pub version: String,
    pub minimum: String,
}

#[derive(Debug, Deserialize)]
struct SdkSettings {
    #[serde(rename = "Version")]
    version: String,
    #[serde(rename = "SupportedTargets")]
    supported_targets: Option<SupportedTargets>,
}

#[derive(Debug, Deserialize)]
struct SupportedTargets {
    macosx: Option<MacOsTarget>,
}

#[derive(Debug, Deserialize)]
struct MacOsTarget {
    #[serde(rename = "MinimumDeploymentTarget")]
    minimum_deployment_target: Option<String>,
}

pub(super) fn resolve_deployment_target(requested: Option<&str>, sdk: &SdkInfo) -> Result<String> {
    let min_ver = parse_version(&sdk.minimum)?;
    let max_ver = parse_version(&sdk.version)?;
    let default_ver = std::cmp::max((11, 0, 0), min_ver);
    let chosen = match requested {
        Some(value) => value.to_owned(),
        None => {
            if default_ver == (11, 0, 0) {
                "11.0".to_owned()
            } else {
                sdk.minimum.clone()
            }
        }
    };
    let chosen_ver = parse_version(&chosen)?;
    ensure!(
        min_ver <= chosen_ver && chosen_ver <= max_ver,
        "deployment target {chosen} must be within the SDK's supported version range ({}..={})",
        sdk.minimum,
        sdk.version
    );
    Ok(chosen)
}

pub(super) fn parse_version(value: &str) -> Result<(u32, u32, u32)> {
    let parts: Vec<&str> = value.split('.').collect();
    ensure!(
        (1..=3).contains(&parts.len())
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())),
        "invalid SDK/deployment version: {value:?}"
    );
    let major: u32 = parts[0].parse()?;
    let minor: u32 = parts.get(1).copied().unwrap_or("0").parse()?;
    let patch: u32 = parts.get(2).copied().unwrap_or("0").parse()?;
    Ok((major, minor, patch))
}

pub(super) fn read_sdk_info(path: &Path) -> Result<SdkInfo> {
    let resolved =
        fs::canonicalize(path).with_context(|| format!("resolve SDK path {}", path.display()))?;
    let settings_path = resolved.join("SDKSettings.json");
    let raw = fs::read_to_string(&settings_path)
        .with_context(|| format!("read {}", settings_path.display()))?;
    let settings: SdkSettings =
        serde_json::from_str(&raw).with_context(|| format!("parse {}", settings_path.display()))?;
    let version = settings.version;
    let parsed_version = parse_version(&version)?;
    ensure!(
        parsed_version >= (11, 0, 0),
        "setup requires a macOS 11 or newer Apple SDK"
    );
    let macosx = settings
        .supported_targets
        .and_then(|t| t.macosx)
        .ok_or_else(|| anyhow!("not an Apple macOS SDK: {}", resolved.display()))?;
    ensure!(
        resolved.join("usr/lib/libSystem.tbd").exists(),
        "not an Apple macOS SDK: {}",
        resolved.display()
    );
    ensure!(
        !resolved.join("OpenSDK.json").exists(),
        "setup requires an Apple SDK, not the OSXCross Open SDK"
    );
    let minimum = macosx
        .minimum_deployment_target
        .unwrap_or_else(|| "11.0".to_owned());
    parse_version(&minimum)?;
    Ok(SdkInfo {
        path: resolved,
        version,
        minimum,
    })
}

pub(super) struct CltExtraction {
    _temp: TempDir,
    mount_point: Option<PathBuf>,
    pub sdk: SdkInfo,
}

impl CltExtraction {
    pub(super) fn extract(archive: &Path) -> Result<Self> {
        let temp = tempfile::Builder::new()
            .prefix("rbuild-clt-")
            .tempdir()
            .context("create temporary directory for CLT extraction")?;
        let mut guard = Self {
            mount_point: None,
            sdk: SdkInfo {
                path: PathBuf::new(),
                version: String::new(),
                minimum: String::new(),
            },
            _temp: temp,
        };
        let ext = archive
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        let package = match ext.as_deref() {
            Some("dmg") => {
                let mount = guard._temp.path().join("mount");
                fs::create_dir(&mount)?;
                run_checked(
                    "hdiutil",
                    &[
                        "attach",
                        "-readonly",
                        "-nobrowse",
                        "-mountpoint",
                        mount.to_str().context("non-UTF-8 mount path")?,
                        archive.to_str().context("non-UTF-8 archive path")?,
                    ],
                )?;
                guard.mount_point = Some(mount.clone());
                let pkgs: Vec<PathBuf> = fs::read_dir(&mount)?
                    .filter_map(Result::ok)
                    .map(|e| e.path())
                    .filter(|p| {
                        p.extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case("pkg"))
                    })
                    .collect();
                ensure!(
                    pkgs.len() == 1,
                    "CLT disk image must contain one top-level .pkg installer"
                );
                pkgs.into_iter().next().unwrap()
            }
            Some("pkg") => archive.to_path_buf(),
            _ => bail!("--clt-archive must be an Apple .dmg or .pkg"),
        };

        let expanded = guard._temp.path().join("expanded");
        run_checked(
            "pkgutil",
            &[
                "--expand-full",
                package.to_str().context("non-UTF-8 package path")?,
                expanded.to_str().context("non-UTF-8 expanded path")?,
            ],
        )?;

        let mut best: Option<SdkInfo> = None;
        for entry in WalkDir::new(&expanded).into_iter().filter_map(Result::ok) {
            if entry.file_name() == "SDKSettings.json"
                && let Some(parent) = entry.path().parent()
                && let Ok(info) = read_sdk_info(parent)
            {
                let replace = match &best {
                    None => true,
                    Some(current) => {
                        parse_version(&info.version)? > parse_version(&current.version)?
                    }
                };
                if replace {
                    best = Some(info);
                }
            }
        }
        guard.sdk =
            best.ok_or_else(|| anyhow!("no macOS SDK found in the Command Line Tools installer"))?;
        Ok(guard)
    }
}

impl Drop for CltExtraction {
    fn drop(&mut self) {
        if let Some(mount) = &self.mount_point {
            let _ = Command::new("hdiutil").arg("detach").arg(mount).status();
        }
    }
}

pub(super) fn package_sdk(info: &SdkInfo, cache_dir: &Path) -> Result<PathBuf> {
    let mut entries: Vec<PathBuf> = WalkDir::new(&info.path)
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("scan SDK {}", info.path.display()))?
        .into_iter()
        .map(|entry| entry.into_path())
        .collect();
    entries.sort();

    let mut hasher = Sha256::new();
    for path in entries {
        let meta =
            fs::symlink_metadata(&path).with_context(|| format!("stat {}", path.display()))?;
        let rel = path.strip_prefix(&info.path)?;
        let link = if meta.file_type().is_symlink() {
            fs::read_link(&path)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let record = format!(
            "{}\0{}\0{}\0{}\0{}\n",
            rel.to_string_lossy(),
            meta.len(),
            meta.mtime(),
            meta.mtime_nsec(),
            link
        );
        hasher.update(record.as_bytes());
    }
    let fingerprint = hasher.finalize_hex();
    let dir = cache_dir.join(fingerprint);
    let archive_name = format!("MacOSX{}.sdk.tar.gz", info.version);
    let archive = dir.join(&archive_name);
    if archive.exists() {
        return Ok(archive);
    }

    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let part = dir.join(format!("{archive_name}.part"));
    let expected_dir = format!("MacOSX{}.sdk", info.version);
    let mut command = Command::new("tar");
    command.env("COPYFILE_DISABLE", "1").env("GZIP", "-1");
    if cfg!(target_os = "macos") {
        command.arg("--no-xattrs");
    }
    let _stage_guard: Option<TempDir>;
    if info.path.file_name().and_then(|n| n.to_str()) == Some(expected_dir.as_str()) {
        _stage_guard = None;
        let parent = info
            .path
            .parent()
            .context("SDK path must have a parent directory")?;
        command
            .arg("-czf")
            .arg(&part)
            .arg("-C")
            .arg(parent)
            .arg(&expected_dir);
    } else if cfg!(target_os = "macos") {
        let stage = TempDir::new().context("create SDK staging directory")?;
        symlink(&info.path, stage.path().join(&expected_dir))
            .context("symlink SDK for tar packaging")?;
        command
            .arg("-H")
            .arg("-czf")
            .arg(&part)
            .arg("-C")
            .arg(stage.path())
            .arg(&expected_dir);
        _stage_guard = Some(stage);
    } else {
        _stage_guard = None;
        let parent = info
            .path
            .parent()
            .context("SDK path must have a parent directory")?;
        let base = info
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .context("invalid SDK directory name")?;
        command
            .arg("-czf")
            .arg(&part)
            .arg(format!("--transform=s|^[^/]*|{expected_dir}|"))
            .arg("-C")
            .arg(parent)
            .arg(base);
    }

    let status = command.status().context("run tar to package Apple SDK")?;
    if !status.success() {
        let _ = fs::remove_file(&part);
        bail!("tar failed while packaging Apple SDK ({status})");
    }
    fs::rename(&part, &archive)
        .with_context(|| format!("publish cached SDK archive {}", archive.display()))?;
    Ok(archive)
}

pub(super) fn default_macos_cache_dir() -> Result<PathBuf> {
    let home = env::var("HOME").context("HOME environment variable is unset")?;
    Ok(PathBuf::from(home).join("Library/Caches/rbuild/setup"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sdk_fixture(root: &Path, version: &str) -> PathBuf {
        let sdk = root.join(format!("MacOSX{version}.sdk"));
        fs::create_dir_all(sdk.join("usr/lib")).unwrap();
        fs::write(sdk.join("usr/lib/libSystem.B.tbd"), "test library stub").unwrap();
        symlink("libSystem.B.tbd", sdk.join("usr/lib/libSystem.tbd")).unwrap();
        fs::write(
            sdk.join("SDKSettings.json"),
            serde_json::json!({
                "Version": version,
                "SupportedTargets": { "macosx": { "MinimumDeploymentTarget": "12.0" } }
            })
            .to_string(),
        )
        .unwrap();
        sdk
    }

    #[test]
    fn sdk_packaging_preserves_symlinks_and_invalidates_cache() {
        let temp = TempDir::new().unwrap();
        let sdk = sdk_fixture(temp.path(), "27.2");
        let alias = temp.path().join("MacOSX.sdk");
        symlink(&sdk, &alias).unwrap();

        let info = read_sdk_info(&alias).unwrap();
        let cache = temp.path().join("cache");
        let archive = package_sdk(&info, &cache).unwrap();

        let listing = Command::new("tar")
            .args(["-tvzf"])
            .arg(&archive)
            .output()
            .unwrap();
        assert!(listing.status.success());
        let stdout = String::from_utf8_lossy(&listing.stdout);
        assert!(
            stdout.contains("MacOSX27.2.sdk/usr/lib/libSystem.tbd -> libSystem.B.tbd"),
            "unexpected tar listing:\n{stdout}"
        );

        assert_eq!(archive, package_sdk(&info, &cache).unwrap());
        fs::write(sdk.join("usr/lib/libSystem.B.tbd"), "changed stub contents").unwrap();
        assert_ne!(archive, package_sdk(&info, &cache).unwrap());
    }

    #[test]
    fn only_apple_macos_sdks_are_accepted() {
        let temp = TempDir::new().unwrap();
        let sdk = sdk_fixture(temp.path(), "27.2");
        fs::write(sdk.join("OpenSDK.json"), "{}").unwrap();
        let err = read_sdk_info(&sdk).unwrap_err();
        assert!(err.to_string().contains("Apple SDK"), "{err}");
    }

    #[test]
    fn deployment_target_validation_enforces_sdk_range() {
        let sdk = SdkInfo {
            path: PathBuf::from("/SDK"),
            version: "27.2".to_owned(),
            minimum: "12.0".to_owned(),
        };
        assert_eq!(resolve_deployment_target(None, &sdk).unwrap(), "12.0");
        assert_eq!(
            resolve_deployment_target(Some("15.0"), &sdk).unwrap(),
            "15.0"
        );
        let err = resolve_deployment_target(Some("10.15"), &sdk).unwrap_err();
        assert!(err.to_string().contains("supported version range"), "{err}");
    }
}
