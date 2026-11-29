//! Developer Disk Image (DDI) cache and downloader.
//!
//! iOS 17-26 uses a personalized image, iOS 27 and later a Cryptex1 image.
//! The files are downloaded once into the user cache and reused offline.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const DEFAULT_DDI_BASE_URL: &str =
    "https://raw.githubusercontent.com/doronz88/DeveloperDiskImage/main";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Personalized,
    Cryptex,
}

impl Kind {
    pub fn for_version(version: &str) -> Option<Self> {
        let major: u32 = version.split('.').next()?.trim().parse().ok()?;
        match major {
            0..=16 => None,
            17..=26 => Some(Self::Personalized),
            _ => Some(Self::Cryptex),
        }
    }

    pub fn folder(self) -> &'static str {
        match self {
            Self::Personalized => "Xcode_iOS_DDI_Personalized",
            Self::Cryptex => "Xcode_iOS_DDI_Cryptex",
        }
    }

    pub fn files(self) -> &'static [&'static str] {
        match self {
            Self::Personalized => &["BuildManifest.plist", "Image.dmg", "Image.dmg.trustcache"],
            Self::Cryptex => &[
                "BuildManifest.plist",
                "Image.dmg",
                "Image.dmg.trustcache",
                "Image.dmg.cryptex_info",
                "Image.dmg.root_hash",
            ],
        }
    }
}

fn cache_root() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("iphone-link")
        .join("ddi")
}

pub fn cache_dir(kind: Kind) -> PathBuf {
    cache_root().join(kind.folder())
}

fn search_dirs(kind: Kind) -> Vec<PathBuf> {
    let mut dirs = vec![cache_dir(kind)];
    if let Some(home) = dirs::home_dir() {
        dirs.push(home.join(".pymobiledevice3").join(kind.folder()));
    }
    dirs
}

fn non_empty(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

fn valid_dir(kind: Kind, dir: &Path) -> bool {
    if !kind.files().iter().all(|f| non_empty(&dir.join(f))) {
        return false;
    }
    plist::from_file::<_, plist::Value>(dir.join("BuildManifest.plist"))
        .ok()
        .and_then(|v| v.into_dictionary())
        .is_some()
}

pub fn find(kind: Kind) -> Option<PathBuf> {
    search_dirs(kind).into_iter().find(|d| valid_dir(kind, d))
}

fn download(
    client: &reqwest::blocking::Client,
    url: &str,
    dest: &Path,
    mut progress: impl FnMut(u8, &str),
) -> Result<(), String> {
    let part = dest.with_extension(format!(
        "{}.part",
        dest.extension()
            .and_then(|e| e.to_str())
            .unwrap_or("download")
    ));
    let response = client
        .get(url)
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("download failed: {e}"))?;
    let total = response.content_length();
    let mut file =
        fs::File::create(&part).map_err(|e| format!("cannot create {}: {e}", part.display()))?;
    let mut reader = response;
    let mut buf = [0u8; 64 * 1024];
    let mut written: u64 = 0;
    let mut last_report = 0u64;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("download read failed: {e}"))?;
        if n == 0 {
            break;
        }
        use std::io::Write;
        file.write_all(&buf[..n])
            .map_err(|e| format!("cannot write {}: {e}", part.display()))?;
        written += n as u64;
        if written.saturating_sub(last_report) >= 512 * 1024 {
            last_report = written;
            let pct = total
                .filter(|t| *t > 0)
                .map(|t| ((written.min(t) * 100) / t) as u8)
                .unwrap_or(0);
            progress(
                pct,
                &format!(
                    "Downloading {} - {:.1} MB",
                    dest.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
                    written as f64 / 1_048_576.0
                ),
            );
        }
    }
    drop(file);
    fs::rename(&part, dest).map_err(|e| format!("cannot finalize {}: {e}", dest.display()))?;
    Ok(())
}

/// Returns a directory containing all DDI files, downloading them when needed.
pub fn ensure_downloaded(
    kind: Kind,
    mut progress: impl FnMut(u8, &str),
) -> Result<PathBuf, String> {
    if let Some(found) = find(kind) {
        progress(100, "Developer image is ready.");
        return Ok(found);
    }

    let dir = cache_dir(kind);
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let base = std::env::var("IPHONE_LINK_DDI_BASE_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_DDI_BASE_URL.to_string());
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(120))
        .user_agent("iphone-link/0.1")
        .build()
        .map_err(|e| e.to_string())?;

    let files = kind.files();
    for (index, name) in files.iter().enumerate() {
        let dest = dir.join(name);
        let present = if *name == "BuildManifest.plist" {
            plist::from_file::<_, plist::Value>(&dest)
                .ok()
                .and_then(|v| v.into_dictionary())
                .is_some()
        } else {
            non_empty(&dest)
        };
        if present {
            continue;
        }
        let url = format!("{base}/PersonalizedImages/{}/{name}", kind.folder());
        let offset = (index * 90 / files.len()) as u8;
        progress(offset, &format!("Downloading {name}"));
        download(&client, &url, &dest, |pct, msg| {
            let scaled =
                offset.saturating_add(pct.saturating_mul(90 / files.len().max(1) as u8) / 100);
            progress(scaled.min(99), msg);
        })?;
    }

    if !valid_dir(kind, &dir) {
        return Err(format!(
            "downloaded image is incomplete in {}",
            dir.display()
        ));
    }
    progress(100, "Developer image is ready.");
    Ok(dir)
}

pub struct Files {
    pub build_manifest: Vec<u8>,
    pub image: Vec<u8>,
    pub trustcache: Vec<u8>,
    pub cryptex_info: Vec<u8>,
    pub root_hash: Vec<u8>,
}

pub fn read(kind: Kind, dir: &Path) -> std::io::Result<Files> {
    let one = |name: &str| fs::read(dir.join(name));
    let cryptex = kind == Kind::Cryptex;
    Ok(Files {
        build_manifest: one("BuildManifest.plist")?,
        image: one("Image.dmg")?,
        trustcache: one("Image.dmg.trustcache")?,
        cryptex_info: if cryptex {
            one("Image.dmg.cryptex_info")?
        } else {
            Vec::new()
        },
        root_hash: if cryptex {
            one("Image.dmg.root_hash")?
        } else {
            Vec::new()
        },
    })
}

#[cfg(test)]
mod tests {
    use super::Kind;

    #[test]
    fn version_selects_image_kind() {
        assert_eq!(Kind::for_version("16.7.10"), None);
        assert_eq!(Kind::for_version("17.0"), Some(Kind::Personalized));
        assert_eq!(Kind::for_version("26.1"), Some(Kind::Personalized));
        assert_eq!(Kind::for_version("27.0"), Some(Kind::Cryptex));
        assert_eq!(Kind::for_version("27.2"), Some(Kind::Cryptex));
        assert_eq!(Kind::for_version("28.0"), Some(Kind::Cryptex));
        assert_eq!(Kind::for_version(""), None);
        assert_eq!(Kind::for_version("unknown"), None);
    }
}
