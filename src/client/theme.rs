//! Client-side cache for the optional theme package advertised by a server.
//!
//! The server publishes `theme.hash` in its manifest and serves the package at
//! `GET /theme/{hash}`. Packages are immutable: the hash is the cache key, so a
//! cached package never needs to be revalidated.

use std::{
    io::{Cursor, Read},
    path::{Component, Path, PathBuf},
};

use syncraft_protocol::{ThemeDescriptor, ThemeInfo};
use zip::ZipArchive;

use crate::Error;

/// Cache root, relative to the game directory.
pub const CACHE_DIR: &str = ".syncraft/themes";

/// Descriptor file at the package root.
pub const DESCRIPTOR: &str = "theme.json";

/// A package that is already on disk.
#[derive(Debug, Clone)]
pub struct CachedTheme {
    pub dir: PathBuf,
    pub descriptor: ThemeDescriptor,
}

pub fn cache_root(game_dir: &Path) -> PathBuf {
    game_dir.join(CACHE_DIR)
}

fn valid_hash(hash: &str) -> bool {
    hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit())
}

/// Read an already cached package without touching the network.
pub fn cached(game_dir: &Path, hash: &str) -> Option<CachedTheme> {
    if !valid_hash(hash) {
        return None;
    }

    let dir = cache_root(game_dir).join(hash);
    let text = std::fs::read_to_string(dir.join(DESCRIPTOR)).ok()?;
    let descriptor = serde_json::from_str(&text).ok()?;
    Some(CachedTheme { dir, descriptor })
}

/// Ensure the package is cached, downloading it when necessary.
pub async fn ensure(base: &str, game_dir: &Path, info: &ThemeInfo) -> Result<CachedTheme, Error> {
    if let Some(cached) = cached(game_dir, &info.hash) {
        return Ok(cached);
    }
    if !valid_hash(&info.hash) {
        return Err(Error::Other(format!(
            "server advertised an invalid theme hash: {}",
            info.hash
        )));
    }

    let url = format!("{}/theme/{}", base.trim_end_matches('/'), info.hash);
    let response = reqwest::Client::new()
        .get(&url)
        .send()
        .await
        .map_err(Error::Network)?;
    if !response.status().is_success() {
        return Err(Error::Other(format!(
            "failed to download theme: {}",
            response.status()
        )));
    }
    let bytes = response.bytes().await.map_err(Error::Network)?;

    let actual = blake3::hash(&bytes).to_hex().to_string();
    if actual != info.hash.to_ascii_lowercase() {
        return Err(Error::Other(format!(
            "theme package hash mismatch (expected {}, got {actual})",
            info.hash
        )));
    }

    let root = cache_root(game_dir);
    std::fs::create_dir_all(&root)?;
    let target = root.join(&info.hash);
    let staging = root.join(format!(".{}-{}", info.hash, std::process::id()));

    if staging.exists() {
        std::fs::remove_dir_all(&staging)?;
    }
    extract(&bytes, &staging)?;

    if !staging.join(DESCRIPTOR).is_file() {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(Error::Other("theme package is missing theme.json".into()));
    }

    if target.exists() {
        std::fs::remove_dir_all(&target)?;
    }
    std::fs::rename(&staging, &target)?;

    cached(game_dir, &info.hash)
        .ok_or_else(|| Error::Other("theme package was downloaded but could not be read".into()))
}

fn extract(bytes: &[u8], dir: &Path) -> Result<(), Error> {
    let mut archive = ZipArchive::new(Cursor::new(bytes))?;
    std::fs::create_dir_all(dir)?;

    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let Some(relative) = entry.enclosed_name() else {
            continue;
        };
        if relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
        {
            continue;
        }

        let out = dir.join(&relative);
        if entry.is_dir() {
            std::fs::create_dir_all(&out)?;
            continue;
        }

        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::File::create(&out)?;
        std::io::copy(&mut entry, &mut file)?;
    }

    Ok(())
}

/// Resolve a package-relative asset path, refusing anything outside the package.
pub fn asset_path(package: &Path, relative: &str) -> Option<PathBuf> {
    let relative = Path::new(relative);
    if relative.is_absolute() {
        return None;
    }
    if relative
        .components()
        .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
    {
        return None;
    }
    let path = package.join(relative);
    path.is_file().then_some(path)
}

/// Read a package file, returning its extension lowercased alongside the bytes.
pub fn read_asset(package: &Path, relative: &str) -> Option<(Vec<u8>, String)> {
    let path = asset_path(package, relative)?;
    let bytes = std::fs::read(&path).ok()?;
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
        .unwrap_or_default();
    Some((bytes, extension))
}

/// Read a text asset (the extra stylesheet).
pub fn read_text(package: &Path, relative: &str) -> Option<String> {
    let path = asset_path(package, relative)?;
    std::fs::read_to_string(path).ok()
}

/// Read a zip entry as text, used by tests and by callers that do not unpack.
pub fn read_entry_text(bytes: &[u8], name: &str) -> Result<String, Error> {
    let mut archive = ZipArchive::new(Cursor::new(bytes))?;
    let mut entry = archive.by_name(name)?;
    let mut text = String::new();
    entry.read_to_string(&mut text)?;
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    fn package(descriptor: &str) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file("theme.json", SimpleFileOptions::default())
            .unwrap();
        writer.write_all(descriptor.as_bytes()).unwrap();
        writer
            .start_file("css/extra.css", SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b":root{--paper:#fff}").unwrap();
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn extracts_package_and_reads_assets() {
        let root = std::env::temp_dir().join(format!("syncraft-theme-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bytes = package(r#"{"name":"Aurora","css":"css/extra.css"}"#);
        let dir = root.join("pkg");
        extract(&bytes, &dir).unwrap();

        let cached = CachedTheme {
            dir: dir.clone(),
            descriptor: serde_json::from_str(
                &std::fs::read_to_string(dir.join(DESCRIPTOR)).unwrap(),
            )
            .unwrap(),
        };
        assert_eq!(cached.descriptor.name.as_deref(), Some("Aurora"));
        assert_eq!(
            read_text(&dir, "css/extra.css").as_deref(),
            Some(":root{--paper:#fff}")
        );
        assert!(asset_path(&dir, "../theme.json").is_none());
        assert!(asset_path(&dir, "/etc/passwd").is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hash_validation_rejects_traversal() {
        assert!(!valid_hash("../x"));
        assert!(!valid_hash(&"a".repeat(63)));
        assert!(valid_hash(&"a".repeat(64)));
    }
}
