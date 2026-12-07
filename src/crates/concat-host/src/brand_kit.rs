// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Rizky Zaneva

//! Team Brand Kit synchronization: fetches a shared `brand-kit.json` manifest
//! and installs team caption styles, fonts, logos, and sound effects locally.
//!
//! Assets are verified against their SHA-256 digests when provided, cached by
//! content hash to avoid redundant downloads, and tracked atomically in
//! `brand-kit-state.json`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::dirs::AppDirs;
use crate::updates::Version;

/// Default URL for the team Brand Kit manifest.
pub const DEFAULT_BRAND_KIT_URL: &str =
    "https://raw.githubusercontent.com/rizkyzaneva-sukses/Concat/main/brand-kit.json";

/// One downloadable asset inside a team Brand Kit manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrandAsset {
    /// Stable identifier for the asset (for caption styles, used as the folder name).
    pub id: String,
    /// Human-readable display name shown in the UI.
    pub name: String,
    /// HTTPS or HTTP URL where the asset bytes are hosted.
    pub url: String,
    /// Optional lowercase hex SHA-256 digest used to verify the download.
    #[serde(default)]
    pub sha256: Option<String>,
    /// File name stored on disk (for fonts, logos, and sounds).
    pub filename: String,
}

/// Top-level schema of a team `brand-kit.json` manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrandKitManifest {
    /// Manifest version string (for example, `"1.0.0"` or `"2026.04"`).
    pub version: String,
    /// Name of the team or brand owning this kit.
    pub team_name: String,
    /// Last update timestamp or date string, if provided.
    #[serde(default)]
    pub updated_at: String,
    /// Caption style TOML packages installed under `<dirs.caption_styles()>/<id>/caption.toml`.
    #[serde(default)]
    pub caption_styles: Vec<BrandAsset>,
    /// Team font files installed under `<brand_kit_dir>/fonts/<filename>`.
    #[serde(default)]
    pub fonts: Vec<BrandAsset>,
    /// Team logo files installed under `<brand_kit_dir>/logos/<filename>`.
    #[serde(default)]
    pub logos: Vec<BrandAsset>,
    /// Team audio and SFX files installed under `<brand_kit_dir>/sounds/<filename>`.
    #[serde(default)]
    pub sounds: Vec<BrandAsset>,
    /// Optional default caption style ID recommended by the team.
    #[serde(default)]
    pub default_caption_style: Option<String>,
    /// Optional team accent color hex string (for example, `"#CBF53F"`).
    #[serde(default)]
    pub accent_color: Option<String>,
}

/// Persisted local sync state stored in `brand-kit-state.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrandKitState {
    /// Manifest URL that produced this state.
    pub manifest_url: String,
    /// Synced manifest version.
    pub version: String,
    /// Synced team name.
    pub team_name: String,
    /// Last update string from the synced manifest.
    #[serde(default)]
    pub updated_at: String,
    /// Optional default caption style ID from the manifest.
    #[serde(default)]
    pub default_caption_style: Option<String>,
    /// Optional team accent color from the manifest.
    #[serde(default)]
    pub accent_color: Option<String>,
    /// Installed asset SHA-256 digests keyed by `<category>:<key>`.
    #[serde(default)]
    pub installed_hashes: BTreeMap<String, String>,
}

/// Summary returned after a successful [`sync_brand_kit`] run.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrandKitSyncReport {
    /// Synced manifest version.
    pub version: String,
    /// Synced team name.
    pub team_name: String,
    /// Last update string from the synced manifest.
    pub updated_at: String,
    /// Number of assets freshly downloaded during this sync.
    pub downloaded: usize,
    /// Number of assets already present and up to date on disk.
    pub skipped: usize,
    /// Total caption styles declared in the manifest.
    pub caption_styles: usize,
    /// Total fonts declared in the manifest.
    pub fonts: usize,
    /// Total logos declared in the manifest.
    pub logos: usize,
    /// Total sounds declared in the manifest.
    pub sounds: usize,
    /// Optional default caption style ID from the manifest.
    pub default_caption_style: Option<String>,
    /// Optional team accent color from the manifest.
    pub accent_color: Option<String>,
}

/// Returns the default URL for the team Brand Kit manifest.
pub fn default_brand_kit_url() -> &'static str {
    DEFAULT_BRAND_KIT_URL
}

/// Returns the root directory where team Brand Kit files and state are stored.
pub fn brand_kit_dir(dirs: &AppDirs) -> PathBuf {
    dirs.library().join("brand-kit")
}

/// Path to the persisted Brand Kit sync state file.
fn state_path(dirs: &AppDirs) -> PathBuf {
    brand_kit_dir(dirs).join("brand-kit-state.json")
}

/// Reads the last saved local [`BrandKitState`], if present and valid JSON.
pub fn read_local_state(dirs: &AppDirs) -> Option<BrandKitState> {
    let text = std::fs::read_to_string(state_path(dirs)).ok()?;
    serde_json::from_str(&text).ok()
}

/// Parses and validates a `brand-kit.json` manifest string.
///
/// Rejects malformed JSON, empty identifiers, path traversal attempts in asset
/// `id` or `filename` fields, unsupported URL schemes, and malformed SHA-256
/// hex digests.
pub fn parse_manifest(json: &str) -> Result<BrandKitManifest, String> {
    let manifest: BrandKitManifest = serde_json::from_str(json)
        .map_err(|error| format!("the brand kit manifest does not read as JSON: {error}"))?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

/// Downloads the manifest from `manifest_url`, installs or updates every asset
/// declared inside it, and atomically records `brand-kit-state.json`.
pub fn sync_brand_kit(dirs: &AppDirs, manifest_url: &str) -> Result<BrandKitSyncReport, String> {
    let url = manifest_url.trim();
    validate_url("manifest_url", url)?;
    let body = get_text(url)?;
    let manifest = parse_manifest(&body)?;
    let previous = read_local_state(dirs);

    let root = brand_kit_dir(dirs);
    let mut hashes = BTreeMap::new();
    let mut downloaded = 0usize;
    let mut skipped = 0usize;

    for asset in &manifest.caption_styles {
        let target = dirs.caption_styles().join(&asset.id).join("caption.toml");
        let cache_key = format!("caption_style:{}", asset.id);
        let (hash, fetched) = sync_one_asset(
            asset,
            &target,
            &cache_key,
            &manifest.version,
            previous.as_ref(),
        )?;
        hashes.insert(cache_key, hash);
        if fetched {
            downloaded += 1;
        } else {
            skipped += 1;
        }
    }

    let asset_groups: [(&str, &[BrandAsset]); 3] = [
        ("fonts", &manifest.fonts),
        ("logos", &manifest.logos),
        ("sounds", &manifest.sounds),
    ];
    for (folder, assets) in asset_groups {
        let dir = root.join(folder);
        for asset in assets {
            let target = dir.join(&asset.filename);
            let cache_key = format!("{folder}:{}", asset.filename);
            let (hash, fetched) = sync_one_asset(
                asset,
                &target,
                &cache_key,
                &manifest.version,
                previous.as_ref(),
            )?;
            hashes.insert(cache_key, hash);
            if fetched {
                downloaded += 1;
            } else {
                skipped += 1;
            }
        }
    }

    let state = BrandKitState {
        manifest_url: url.to_owned(),
        version: manifest.version.clone(),
        team_name: manifest.team_name.clone(),
        updated_at: manifest.updated_at.clone(),
        default_caption_style: manifest.default_caption_style.clone(),
        accent_color: manifest.accent_color.clone(),
        installed_hashes: hashes,
    };
    write_local_state(dirs, &state)?;

    Ok(BrandKitSyncReport {
        version: manifest.version,
        team_name: manifest.team_name,
        updated_at: manifest.updated_at,
        downloaded,
        skipped,
        caption_styles: manifest.caption_styles.len(),
        fonts: manifest.fonts.len(),
        logos: manifest.logos.len(),
        sounds: manifest.sounds.len(),
        default_caption_style: manifest.default_caption_style,
        accent_color: manifest.accent_color,
    })
}

/// Synchronizes one asset, skipping the download when the local copy matches
/// the manifest's SHA-256 digest or the previously verified cache entry.
fn sync_one_asset(
    asset: &BrandAsset,
    target: &Path,
    cache_key: &str,
    manifest_version: &str,
    previous: Option<&BrandKitState>,
) -> Result<(String, bool), String> {
    let expected = normalized_sha256(asset.sha256.as_deref());
    if target.is_file()
        && let Ok(actual) = sha256_file(target)
    {
        if let Some(expected_hash) = expected.as_deref() {
            if actual == expected_hash {
                return Ok((actual, false));
            }
        } else if let Some(prev) = previous
            && prev.version == manifest_version
            && prev.installed_hashes.get(cache_key) == Some(&actual)
        {
            return Ok((actual, false));
        }
    }
    let actual = download_asset(&asset.url, target, expected.as_deref())?;
    Ok((actual, true))
}

/// Validates every asset inside a parsed manifest.
fn validate_manifest(manifest: &BrandKitManifest) -> Result<(), String> {
    if manifest.version.trim().is_empty() {
        return Err("the brand kit manifest has an empty version".to_owned());
    }
    if manifest.team_name.trim().is_empty() {
        return Err("the brand kit manifest has an empty team_name".to_owned());
    }
    for asset in &manifest.caption_styles {
        validate_asset("caption_styles", asset)?;
    }
    for asset in &manifest.fonts {
        validate_asset("fonts", asset)?;
    }
    for asset in &manifest.logos {
        validate_asset("logos", asset)?;
    }
    for asset in &manifest.sounds {
        validate_asset("sounds", asset)?;
    }
    Ok(())
}

/// Validates one asset's identifier, filename, URL, and optional SHA-256 digest.
fn validate_asset(category: &str, asset: &BrandAsset) -> Result<(), String> {
    validate_segment(&format!("{category}.id"), &asset.id)?;
    validate_segment(&format!("{category}.filename"), &asset.filename)?;
    validate_url(&format!("{category}.url"), asset.url.trim())?;
    if let Some(raw) = asset.sha256.as_deref() {
        let trimmed = raw.trim();
        if !trimmed.is_empty()
            && (trimmed.len() != 64 || !trimmed.bytes().all(|byte| byte.is_ascii_hexdigit()))
        {
            return Err(format!(
                "invalid sha256 for {category} asset {:?}: expected 64 hex characters",
                asset.id
            ));
        }
    }
    Ok(())
}

/// Rejects empty names, dot-prefixed names, parent references, and path separators.
fn validate_segment(label: &str, value: &str) -> Result<(), String> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.starts_with('.')
        || value.contains("..")
        || value.contains(['/', '\\', ':', '\0'])
    {
        return Err(format!(
            "invalid {label} {value:?}: must be a single safe path segment"
        ));
    }
    Ok(())
}

/// Ensures an asset or manifest URL uses `https://` or `http://`.
fn validate_url(label: &str, url: &str) -> Result<(), String> {
    if url.starts_with("https://") || url.starts_with("http://") {
        Ok(())
    } else {
        Err(format!("invalid {label} {url:?}: expected an http(s) URL"))
    }
}

/// Returns a normalized lowercase SHA-256 string when non-empty.
fn normalized_sha256(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_ascii_lowercase)
}

/// Writes `state` atomically to `brand-kit-state.json`.
fn write_local_state(dirs: &AppDirs, state: &BrandKitState) -> Result<(), String> {
    let target = state_path(dirs);
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let staged = temp_sibling(&target, "tmp");
    let json = serde_json::to_string_pretty(state)
        .map_err(|error| format!("could not serialize brand kit state: {error}"))?;
    std::fs::write(&staged, json)
        .map_err(|error| format!("could not write {}: {error}", staged.display()))?;
    if let Err(error) = replace_file(&staged, &target) {
        let _ = std::fs::remove_file(&staged);
        return Err(error);
    }
    Ok(())
}

/// Fetches a UTF-8 response body using [`crate::net::get`].
fn get_text(url: &str) -> Result<String, String> {
    let agent = format!("Concat/{}", Version::current());
    let response = crate::net::get(
        url,
        Duration::from_secs(20),
        Duration::from_secs(30),
        crate::net::Trust::System,
        &|request| request.set("User-Agent", &agent),
    )
    .map_err(|failure| format!("{url} did not answer: {failure}"))?;
    response
        .into_string()
        .map_err(|error| format!("{url} was cut short: {error}"))
}

/// Downloads `url` to a temporary sibling file, verifies SHA-256 when provided,
/// and atomically moves it into `target`. Returns the lowercase hex SHA-256.
fn download_asset(
    url: &str,
    target: &Path,
    expected_sha256: Option<&str>,
) -> Result<String, String> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let agent = format!("Concat/{}", Version::current());
    let response = crate::net::get(
        url,
        Duration::from_secs(20),
        Duration::from_secs(60),
        crate::net::Trust::System,
        &|request| request.set("User-Agent", &agent),
    )
    .map_err(|failure| format!("{url} did not answer: {failure}"))?;

    let staged = temp_sibling(target, "part");
    let mut reader = response.into_reader();
    let mut file = std::fs::File::create(&staged)
        .map_err(|error| format!("could not write {}: {error}", staged.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];

    let copy_result = loop {
        match reader.read(&mut buffer) {
            Ok(0) => break Ok(()),
            Ok(read) => {
                hasher.update(&buffer[..read]);
                if let Err(error) = file.write_all(&buffer[..read]) {
                    break Err(format!("could not write {}: {error}", staged.display()));
                }
            }
            Err(error) => break Err(format!("{url} stopped partway: {error}")),
        }
    };
    if let Err(error) = copy_result {
        drop(file);
        let _ = std::fs::remove_file(&staged);
        return Err(error);
    }
    if let Err(error) = file.flush() {
        drop(file);
        let _ = std::fs::remove_file(&staged);
        return Err(format!("could not flush {}: {error}", staged.display()));
    }
    drop(file);

    let actual = hex(&hasher.finalize());
    if let Some(expected) = expected_sha256
        && actual != expected
    {
        let _ = std::fs::remove_file(&staged);
        return Err(format!(
            "{} sha256 mismatch: expected {expected}, got {actual}",
            target.display()
        ));
    }

    if let Err(error) = replace_file(&staged, target) {
        let _ = std::fs::remove_file(&staged);
        return Err(error);
    }
    Ok(actual)
}

/// Computes the lowercase hex SHA-256 digest of a file on disk.
fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = std::fs::File::open(path)
        .map_err(|error| format!("could not read {}: {error}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("could not read {}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex(&hasher.finalize()))
}

/// Encodes bytes as lowercase hexadecimal.
fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

/// Builds a temporary sibling path beside `target` with `.suffix` appended.
fn temp_sibling(target: &Path, suffix: &str) -> PathBuf {
    let mut name = target.as_os_str().to_os_string();
    name.push(".");
    name.push(suffix);
    PathBuf::from(name)
}

/// Moves `staged` into `target`, replacing any existing file cleanly on all platforms.
fn replace_file(staged: &Path, target: &Path) -> Result<(), String> {
    if std::fs::rename(staged, target).is_ok() {
        return Ok(());
    }
    if target.exists() {
        std::fs::remove_file(target)
            .map_err(|error| format!("could not replace {}: {error}", target.display()))?;
    }
    std::fs::rename(staged, target)
        .map_err(|error| format!("could not write {}: {error}", target.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_MANIFEST: &str = r##"{
        "version": "1.2.0",
        "team_name": "Zaneva Creative",
        "updated_at": "2026-10-05",
        "default_caption_style": "zaneva.bold",
        "accent_color": "#CBF53F",
        "caption_styles": [
            {
                "id": "zaneva.bold",
                "name": "Zaneva Bold",
                "url": "https://cdn.example.com/styles/zaneva-bold.toml",
                "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                "filename": "caption.toml"
            }
        ],
        "fonts": [
            {
                "id": "brand-sans",
                "name": "Brand Sans Bold",
                "url": "https://cdn.example.com/fonts/BrandSans-Bold.ttf",
                "filename": "BrandSans-Bold.ttf"
            }
        ],
        "logos": [
            {
                "id": "logo-white",
                "name": "Logo White",
                "url": "https://cdn.example.com/logos/logo-white.png",
                "filename": "logo-white.png"
            }
        ],
        "sounds": [
            {
                "id": "whoosh",
                "name": "Transition Whoosh",
                "url": "https://cdn.example.com/sounds/whoosh.wav",
                "filename": "whoosh.wav"
            }
        ]
    }"##;

    #[test]
    fn parses_valid_brand_kit_manifest() {
        let manifest = parse_manifest(SAMPLE_MANIFEST).expect("valid manifest");
        assert_eq!(manifest.version, "1.2.0");
        assert_eq!(manifest.team_name, "Zaneva Creative");
        assert_eq!(manifest.updated_at, "2026-10-05");
        assert_eq!(
            manifest.default_caption_style.as_deref(),
            Some("zaneva.bold")
        );
        assert_eq!(manifest.accent_color.as_deref(), Some("#CBF53F"));
        assert_eq!(manifest.caption_styles.len(), 1);
        assert_eq!(manifest.fonts.len(), 1);
        assert_eq!(manifest.logos.len(), 1);
        assert_eq!(manifest.sounds.len(), 1);
        assert_eq!(default_brand_kit_url(), DEFAULT_BRAND_KIT_URL);
    }

    #[test]
    fn rejects_path_traversal_and_invalid_digests() {
        let bad_filename = r#"{
            "version": "1.0.0",
            "team_name": "Team",
            "fonts": [
                {
                    "id": "f1",
                    "name": "Bad Font",
                    "url": "https://cdn.example.com/bad.ttf",
                    "filename": "../evil.ttf"
                }
            ]
        }"#;
        let err = parse_manifest(bad_filename).expect_err("path traversal rejected");
        assert!(err.contains("safe path segment"), "{err}");

        let bad_id = r#"{
            "version": "1.0.0",
            "team_name": "Team",
            "caption_styles": [
                {
                    "id": "nested/style",
                    "name": "Bad Style",
                    "url": "https://cdn.example.com/caption.toml",
                    "filename": "caption.toml"
                }
            ]
        }"#;
        let err = parse_manifest(bad_id).expect_err("slash in id rejected");
        assert!(err.contains("safe path segment"), "{err}");

        let bad_sha = r#"{
            "version": "1.0.0",
            "team_name": "Team",
            "logos": [
                {
                    "id": "logo",
                    "name": "Logo",
                    "url": "https://cdn.example.com/logo.png",
                    "sha256": "not-a-valid-hex-digest",
                    "filename": "logo.png"
                }
            ]
        }"#;
        let err = parse_manifest(bad_sha).expect_err("bad sha256 rejected");
        assert!(err.contains("64 hex characters"), "{err}");
    }

    #[test]
    fn state_round_trips_atomically() {
        let temp = tempfile::tempdir().expect("temp dir");
        let dirs = AppDirs::under(temp.path());
        assert_eq!(brand_kit_dir(&dirs), temp.path().join("brand-kit"));
        assert_eq!(read_local_state(&dirs), None);

        let mut hashes = BTreeMap::new();
        hashes.insert("fonts:BrandSans-Bold.ttf".to_owned(), "a".repeat(64));
        let state = BrandKitState {
            manifest_url: default_brand_kit_url().to_owned(),
            version: "1.2.0".to_owned(),
            team_name: "Zaneva Creative".to_owned(),
            updated_at: "2026-10-05".to_owned(),
            default_caption_style: Some("zaneva.bold".to_owned()),
            accent_color: Some("#CBF53F".to_owned()),
            installed_hashes: hashes,
        };
        write_local_state(&dirs, &state).expect("writes state");
        let loaded = read_local_state(&dirs).expect("reads state");
        assert_eq!(loaded, state);
    }
}
