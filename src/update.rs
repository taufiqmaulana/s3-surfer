//! Self-update from GitHub releases. UI-independent: `app` decides when to
//! check and always asks the user before `download` + `install`.
//!
//! A release must carry `ASSET` and `ASSET.sig`, an Ed25519 signature of the
//! exe made by `.github/workflows/release.yml` with the private half of
//! `UPDATE_PUBLIC_KEY`. Anything that does not verify is refused.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use http_body_util::BodyExt;
use semver::Version;
use serde::Deserialize;

use crate::config::Verify;
use crate::http::TlsHttpClient;
use crate::s3::Transfer;

const REPO: &str = "taufiqmaulana/s3-surfer";
const ASSET: &str = "s3surfer-windows-x86_64.exe";
/// Raw Ed25519 public key matching the `UPDATE_SIGNING_KEY` repository secret.
const UPDATE_PUBLIC_KEY: [u8; 32] = [
    0x49, 0xca, 0x38, 0x34, 0x5b, 0x8b, 0xf7, 0xf1, 0xeb, 0x96, 0x4e, 0x12, 0x5d, 0x64, 0x74, 0xab, //
    0x40, 0x25, 0x88, 0xea, 0x2c, 0x09, 0x0f, 0x4a, 0x51, 0xa5, 0xd5, 0xc0, 0x57, 0x1f, 0x5a, 0x1e,
];
/// Automatic checks run at most this often.
pub const CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;
/// Refuse absurd downloads (the exe is ~15 MB).
const MAX_SIZE: u64 = 200 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: Version,
    pub notes: String,
    /// the release page on github.com, for updating by hand
    pub page: String,
    exe_url: String,
    sig_url: String,
    size: u64,
}

pub fn current_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).expect("crate version is semver")
}

pub fn repo_page() -> String {
    format!("https://github.com/{REPO}")
}

pub fn releases_page() -> String {
    format!("https://github.com/{REPO}/releases/latest")
}

/// True when an automatic check is due, given the unix time of the last one.
pub fn is_due(last_check: u64, now: u64) -> bool {
    now.saturating_sub(last_check) >= CHECK_INTERVAL_SECS || last_check > now
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<ApiAsset>,
}

#[derive(Deserialize)]
struct ApiAsset {
    name: String,
    browser_download_url: String,
    size: u64,
}

/// Picks the update out of a `releases/latest` response; `None` when it is not
/// newer than `current` or lacks the signed Windows asset.
fn parse_release(json: &[u8], current: &Version) -> Result<Option<Release>> {
    let r: ApiRelease = serde_json::from_slice(json).context("Unexpected response from GitHub")?;
    let Ok(version) = Version::parse(r.tag_name.trim_start_matches('v')) else { return Ok(None) };
    if r.draft || r.prerelease || !version.pre.is_empty() || version <= *current {
        return Ok(None);
    }
    let url = |name: &str| r.assets.iter().find(|a| a.name == name);
    let (Some(exe), Some(sig)) = (url(ASSET), url(&format!("{ASSET}.sig"))) else { return Ok(None) };
    Ok(Some(Release {
        version,
        notes: r.body.unwrap_or_default().replace("\r\n", "\n").trim().to_string(),
        page: r.html_url,
        exe_url: exe.browser_download_url.clone(),
        sig_url: sig.browser_download_url.clone(),
        size: exe.size,
    }))
}

fn client() -> Result<TlsHttpClient> {
    TlsHttpClient::new(Verify::System)
}

/// GETs `url`, following redirects (release assets redirect to a CDN), and
/// streams the body into memory, reporting progress to `t` if given.
async fn fetch(http: &TlsHttpClient, url: &str, accept: &str, t: Option<&Transfer>) -> Result<Vec<u8>> {
    let mut url = url.to_string();
    for _ in 0..6 {
        let resp = tokio::time::timeout(Duration::from_secs(30), http.get(&url, accept))
            .await
            .context("GitHub did not respond in time")??;
        let status = resp.status();
        if status.is_redirection() {
            let loc = resp.headers().get(http::header::LOCATION).and_then(|v| v.to_str().ok());
            url = loc.context("Redirect without a location")?.to_string();
            if !url.starts_with("https://") {
                bail!("Refusing to follow a non-HTTPS redirect");
            }
            continue;
        }
        if !status.is_success() {
            bail!("GitHub answered {status} for {url}");
        }
        let mut body = resp.into_body();
        let mut out = Vec::new();
        while let Some(frame) = tokio::time::timeout(Duration::from_secs(60), body.frame()).await.context("Download stalled")? {
            if let Some(t) = t {
                t.check()?;
            }
            if let Ok(data) = frame?.into_data() {
                out.extend_from_slice(&data);
                if out.len() as u64 > MAX_SIZE {
                    bail!("Download is larger than expected");
                }
                if let Some(t) = t {
                    t.add(data.len() as u64);
                }
            }
        }
        return Ok(out);
    }
    bail!("Too many redirects")
}

/// Asks GitHub for the latest published release.
pub async fn check() -> Result<Option<Release>> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let json = match fetch(&client()?, &url, "application/vnd.github+json", None).await {
        // no published release yet
        Err(e) if e.to_string().contains("404") => return Ok(None),
        r => r?,
    };
    parse_release(&json, &current_version())
}

/// Downloads the new exe and verifies its signature.
pub async fn download(rel: &Release, t: &Transfer) -> Result<Vec<u8>> {
    let http = client()?;
    t.set_label(format!("Downloading S3 Surfer {}", rel.version));
    t.total.store(rel.size, std::sync::atomic::Ordering::Relaxed);
    let sig = fetch(&http, &rel.sig_url, "application/octet-stream", None).await?;
    let exe = fetch(&http, &rel.exe_url, "application/octet-stream", Some(t)).await?;
    verify(&exe, &sig)?;
    Ok(exe)
}

fn verify(exe: &[u8], sig: &[u8]) -> Result<()> {
    verify_with(&UPDATE_PUBLIC_KEY, exe, sig)
}

fn verify_with(key: &[u8], exe: &[u8], sig: &[u8]) -> Result<()> {
    use ring::signature::{ED25519, UnparsedPublicKey};
    UnparsedPublicKey::new(&ED25519, key)
        .verify(exe, sig)
        .map_err(|_| anyhow::anyhow!("The download's signature is invalid, so it was not installed."))?;
    if !exe.starts_with(b"MZ") {
        bail!("The download is not a Windows program.");
    }
    Ok(())
}

fn sibling(exe: &Path, suffix: &str) -> PathBuf {
    let mut name = exe.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    exe.with_file_name(name)
}

/// Replaces the running exe with `bytes` and returns its path, ready to be
/// relaunched. Windows lets a running exe be renamed but not overwritten, so
/// it is moved aside to `<exe>.old` (removed on the next start).
pub fn install(bytes: &[u8]) -> Result<PathBuf> {
    let exe = std::env::current_exe().context("Cannot locate the running program")?;
    let new = sibling(&exe, ".new");
    let old = sibling(&exe, ".old");
    std::fs::write(&new, bytes).with_context(|| format!("Cannot write to {}", exe.parent().unwrap_or(&exe).display()))?;
    let _ = std::fs::remove_file(&old);
    if let Err(e) = std::fs::rename(&exe, &old) {
        let _ = std::fs::remove_file(&new);
        return Err(e).context("Cannot replace the running program");
    }
    if let Err(e) = std::fs::rename(&new, &exe) {
        let _ = std::fs::rename(&old, &exe);
        let _ = std::fs::remove_file(&new);
        return Err(e).context("Cannot replace the running program");
    }
    Ok(exe)
}

/// Removes the `<exe>.old` left by an update. The previous process may still
/// be exiting, so retry for a few seconds in the background.
pub fn cleanup_old() {
    let Ok(exe) = std::env::current_exe() else { return };
    let old = sibling(&exe, ".old");
    if !old.exists() {
        return;
    }
    std::thread::spawn(move || {
        for _ in 0..20 {
            if std::fs::remove_file(&old).is_ok() || !old.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(tag: &str, assets: &[&str]) -> Vec<u8> {
        let assets: Vec<_> = assets
            .iter()
            .map(|n| serde_json::json!({"name": n, "browser_download_url": format!("https://x/{n}"), "size": 42}))
            .collect();
        serde_json::json!({"tag_name": tag, "body": "notes\r\n", "html_url": "https://page", "assets": assets})
            .to_string()
            .into_bytes()
    }

    const BOTH: &[&str] = &[ASSET, "s3surfer-windows-x86_64.exe.sig", "SHA256SUMS"];

    #[test]
    fn newer_release_is_offered() {
        let cur = Version::new(0, 1, 0);
        let r = parse_release(&json("v0.2.0", BOTH), &cur).unwrap().unwrap();
        assert_eq!(r.version, Version::new(0, 2, 0));
        assert_eq!(r.notes, "notes");
        assert_eq!(r.exe_url, format!("https://x/{ASSET}"));
        assert_eq!(r.sig_url, format!("https://x/{ASSET}.sig"));
        assert_eq!(r.size, 42);
    }

    #[test]
    fn same_older_unsigned_or_odd_releases_are_ignored() {
        let cur = Version::new(0, 2, 0);
        assert_eq!(parse_release(&json("v0.2.0", BOTH), &cur).unwrap(), None);
        assert_eq!(parse_release(&json("v0.1.9", BOTH), &cur).unwrap(), None);
        assert_eq!(parse_release(&json("v0.3.0-beta.1", BOTH), &cur).unwrap(), None);
        assert_eq!(parse_release(&json("nightly", BOTH), &cur).unwrap(), None);
        assert_eq!(parse_release(&json("v0.3.0", &[ASSET]), &cur).unwrap(), None);
        assert!(parse_release(b"not json", &cur).is_err());
    }

    #[test]
    fn check_interval() {
        assert!(is_due(0, 1_000_000));
        assert!(!is_due(1_000_000, 1_000_000 + 60));
        assert!(is_due(1_000_000, 1_000_000 + CHECK_INTERVAL_SECS));
        assert!(is_due(2_000_000, 1_000_000)); // clock went backwards
    }

    #[test]
    fn signatures_are_checked() {
        use ring::signature::{Ed25519KeyPair, KeyPair};
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let key = pair.public_key().as_ref();
        let exe = b"MZ not really a program";
        let sig = pair.sign(exe);
        assert!(verify_with(key, exe, sig.as_ref()).is_ok());
        assert!(verify_with(key, b"MZ tampered", sig.as_ref()).is_err());
        assert!(verify_with(key, b"PK", pair.sign(b"PK").as_ref()).is_err()); // not an exe
        assert!(verify(exe, sig.as_ref()).is_err()); // signed with another key
        assert!(verify(exe, b"short").is_err());
    }

    /// Talks to GitHub: `cargo test -- --ignored live_check`
    #[test]
    #[ignore]
    fn live_check() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        println!("{:?}", rt.block_on(check()).unwrap());
    }

    #[test]
    fn sibling_paths() {
        let exe = Path::new(r"C:\apps\s3surfer.exe");
        assert_eq!(sibling(exe, ".old"), Path::new(r"C:\apps\s3surfer.exe.old"));
    }
}
