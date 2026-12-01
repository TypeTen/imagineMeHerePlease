//! Personalised Developer Disk Image (DDI) handling for iOS 17+.
//!
//! The instruments location service only exists once Apple's developer disk
//! image is mounted. On iOS 17+ the image is *personalised*: Apple's TSS
//! server signs it for the specific device (ECID) before it can be mounted.
//!
//! Image sources, in order:
//! 1. `--ddi <DIR>` / `IMHP_DDI`
//! 2. Xcode's copy under `/Library/Developer/DeveloperDiskImages/iOS_DDI`
//! 3. imhp's cache, populated by `imhp ddi fetch` (pinned + SHA-256 verified)

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use idevice::IdeviceService;
use idevice::mobile_image_mounter::ImageMounter;
use idevice::provider::IdeviceProvider;
use sha2::{Digest, Sha256};

use crate::device;

/// Pinned upstream copy of Xcode's personalised DDI
/// (github.com/doronz88/DeveloperDiskImage). Bump commit + hashes together.
const FETCH_COMMIT: &str = "a9ae4c1c47105d195d860badf04c0e2a835b99d8";
const FETCH_DIR: &str = "PersonalizedImages/Xcode_iOS_DDI_Personalized";
const FETCH_FILES: &[(&str, &str)] = &[
    ("BuildManifest.plist", "3c4eee2be4a0a853044dc32dbbd62699302b1dfd317aaf4f1cf36368b7639bb0"),
    ("Image.dmg", "0de55b0ccde9d5790c9c9f4e1a413225443fce7ea75acb503aca11e7d8156646"),
    ("Image.dmg.trustcache", "f0fb56da2829f69b8aae113584349635738e68d77c82a726ed72040890f16bf4"),
];

const XCODE_DDI: &str = "/Library/Developer/DeveloperDiskImages/iOS_DDI";

pub fn cache_dir() -> Result<PathBuf> {
    let dirs = directories::ProjectDirs::from("", "", "imhp").context("could not determine a cache directory")?;
    Ok(dirs.cache_dir().join("ddi").join(FETCH_COMMIT))
}

/// Files needed to mount a personalised image.
#[derive(Debug)]
pub struct DdiFiles {
    pub manifest: PathBuf,
    pub image: PathBuf,
    pub trust_cache: PathBuf,
}

/// Locates the manifest/image/trustcache inside `dir`, accepting both the
/// Xcode layout (`<dir>/Restore/...`) and a flat layout.
pub fn locate(dir: &Path) -> Result<DdiFiles> {
    let base = [dir.join("Restore"), dir.to_path_buf()]
        .into_iter()
        .find(|d| d.join("BuildManifest.plist").is_file())
        .with_context(|| format!("no BuildManifest.plist in {} (or its Restore/ subdir)", dir.display()))?;
    let manifest = base.join("BuildManifest.plist");

    // Prefer the paths named by the manifest itself.
    let named = (|| -> Option<(String, String)> {
        let v = plist::Value::from_file(&manifest).ok()?;
        let id = v.as_dictionary()?.get("BuildIdentities")?.as_array()?.first()?.as_dictionary()?;
        let m = id.get("Manifest")?.as_dictionary()?;
        let path_of = |k: &str| -> Option<String> {
            m.get(k)?.as_dictionary()?.get("Info")?.as_dictionary()?.get("Path")?.as_string().map(str::to_owned)
        };
        Some((path_of("PersonalizedDMG")?, path_of("LoadableTrustCache")?))
    })();
    let (img, tc) = named.unwrap_or_else(|| ("Image.dmg".into(), "Image.dmg.trustcache".into()));

    let safe_join = |rel: &str| -> Result<PathBuf> {
        let p = Path::new(rel);
        if p.is_absolute() || p.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
            bail!("refusing suspicious path {rel:?} in BuildManifest");
        }
        let full = base.join(p);
        if !full.is_file() {
            bail!("{} is missing", full.display());
        }
        Ok(full)
    };
    Ok(DdiFiles { image: safe_join(&img)?, trust_cache: safe_join(&tc)?, manifest })
}

fn find_source(explicit: Option<&Path>) -> Result<DdiFiles> {
    if let Some(dir) = explicit {
        return locate(dir);
    }
    for dir in [PathBuf::from(XCODE_DDI), cache_dir()?] {
        if let Ok(files) = locate(&dir) {
            tracing::debug!("using DDI from {}", dir.display());
            return Ok(files);
        }
    }
    bail!(
        "no Developer Disk Image found. Either install Xcode, pass --ddi <DIR>, \
         or run `imhp ddi fetch` to download a pinned, hash-verified copy"
    )
}

/// Returns `true` if a personalised image is already mounted.
pub async fn is_mounted(provider: &dyn IdeviceProvider) -> Result<bool> {
    let mut mounter = ImageMounter::connect(provider).await.context("connecting to mobile_image_mounter")?;
    let dev_mode = mounter.query_developer_mode_status().await.context("querying Developer Mode status")?;
    if !dev_mode {
        bail!(
            "Developer Mode is off. Reveal the setting (the app's \"Reveal Developer Mode setting\" button, or \
             `imhp devmode reveal`), then on the phone: Settings -> Privacy & Security -> Developer Mode -> On \
             (the phone restarts; confirm after unlocking)"
        );
    }
    Ok(mounter.lookup_image("Personalized").await.is_ok())
}

/// Ensures the personalised DDI is mounted, mounting it if necessary.
pub async fn ensure_mounted(provider: &dyn IdeviceProvider, ddi_dir: Option<&Path>) -> Result<()> {
    if is_mounted(provider).await? {
        tracing::debug!("developer disk image already mounted");
        return Ok(());
    }
    let files = find_source(ddi_dir)?;
    eprintln!("Mounting Developer Disk Image (one-time per boot; needs internet to reach Apple's signing server)...");

    let image = tokio::fs::read(&files.image).await?;
    let trust_cache = tokio::fs::read(&files.trust_cache).await?;
    let manifest = tokio::fs::read(&files.manifest).await?;
    let ecid = device::unique_chip_id(provider).await.context("reading device ECID")?;

    let mut mounter = ImageMounter::connect(provider).await?;
    mounter
        .mount_personalized(provider, image, trust_cache, &manifest, None, ecid)
        .await
        .context("mounting personalised DDI")?;
    eprintln!("Developer Disk Image mounted.");
    Ok(())
}

/// Downloads the pinned DDI into the cache dir, verifying every file's SHA-256
/// before it's moved into place. Nothing unverified is ever left on disk.
pub async fn fetch() -> Result<PathBuf> {
    let dest = cache_dir()?;
    if locate(&dest).is_ok() && verify_dir(&dest).is_ok() {
        return Ok(dest);
    }
    tokio::fs::create_dir_all(&dest).await?;
    let client =
        reqwest::Client::builder().https_only(true).user_agent(concat!("imhp/", env!("CARGO_PKG_VERSION"))).build()?;

    for (name, want) in FETCH_FILES {
        let url =
            format!("https://raw.githubusercontent.com/doronz88/DeveloperDiskImage/{FETCH_COMMIT}/{FETCH_DIR}/{name}");
        eprintln!("Downloading {name}...");
        let bytes = client.get(&url).send().await?.error_for_status()?.bytes().await?;
        let got = hex(&Sha256::digest(&bytes));
        if got != *want {
            bail!("SHA-256 mismatch for {name}: expected {want}, got {got}. Refusing to use it");
        }
        let tmp = dest.join(format!("{name}.part"));
        tokio::fs::write(&tmp, &bytes).await?;
        tokio::fs::rename(&tmp, dest.join(name)).await?;
    }
    Ok(dest)
}

fn verify_dir(dir: &Path) -> Result<()> {
    for (name, want) in FETCH_FILES {
        let got = hex(&Sha256::digest(std::fs::read(dir.join(name))?));
        if got != *want {
            bail!("{name} in cache failed verification");
        }
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locate_flat_layout_with_manifest_paths() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = plist::Value::Dictionary(
            [(
                "BuildIdentities".to_string(),
                plist::Value::Array(vec![plist::Value::Dictionary(
                    [(
                        "Manifest".to_string(),
                        plist::Value::Dictionary(
                            [("PersonalizedDMG", "a.dmg"), ("LoadableTrustCache", "a.tc")]
                                .into_iter()
                                .map(|(k, p)| {
                                    let info: plist::Dictionary =
                                        [("Path".to_string(), plist::Value::String(p.into()))].into_iter().collect();
                                    let entry: plist::Dictionary =
                                        [("Info".to_string(), plist::Value::Dictionary(info))].into_iter().collect();
                                    (k.to_string(), plist::Value::Dictionary(entry))
                                })
                                .collect(),
                        ),
                    )]
                    .into_iter()
                    .collect(),
                )]),
            )]
            .into_iter()
            .collect(),
        );
        manifest.to_file_xml(dir.path().join("BuildManifest.plist")).unwrap();
        std::fs::write(dir.path().join("a.dmg"), b"x").unwrap();
        std::fs::write(dir.path().join("a.tc"), b"x").unwrap();

        let f = locate(dir.path()).unwrap();
        assert!(f.image.ends_with("a.dmg"));
        assert!(f.trust_cache.ends_with("a.tc"));
    }

    #[test]
    fn locate_rejects_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let mk = |p: &str| {
            let info: plist::Dictionary = [("Path".to_string(), plist::Value::String(p.into()))].into_iter().collect();
            let e: plist::Dictionary = [("Info".to_string(), plist::Value::Dictionary(info))].into_iter().collect();
            plist::Value::Dictionary(e)
        };
        let m: plist::Dictionary =
            [("PersonalizedDMG".to_string(), mk("../evil.dmg")), ("LoadableTrustCache".to_string(), mk("x"))]
                .into_iter()
                .collect();
        let id: plist::Dictionary = [("Manifest".to_string(), plist::Value::Dictionary(m))].into_iter().collect();
        let root: plist::Dictionary =
            [("BuildIdentities".to_string(), plist::Value::Array(vec![plist::Value::Dictionary(id)]))]
                .into_iter()
                .collect();
        plist::Value::Dictionary(root).to_file_xml(dir.path().join("BuildManifest.plist")).unwrap();
        assert!(locate(dir.path()).unwrap_err().to_string().contains("suspicious"));
    }
}
