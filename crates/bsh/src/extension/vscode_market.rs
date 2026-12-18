//! The VS Code extension marketplace provider.
//!
//! The gallery answers searches and names the VSIX archive of each release.
//! The host turns those answers into market entries, so the Market tab lists
//! and installs VS Code extensions beside the native Ferris packages.

use std::path::PathBuf;

use ferris_sdk::package::{ExtensionStore, Package};
use ferris_sdk::types::{ExtensionError, ExtensionSource, TrustLevel};
use serde::Deserialize;

use super::market::{MarketEntry, MarketKind};

/// The gallery that serves searches and VSIX archives.
pub(crate) const MARKET_URL: &str = "https://marketplace.visualstudio.com";

/// The search endpoint of the gallery API.
const QUERY_URL: &str = "https://marketplace.visualstudio.com/_apis/public/gallery/extensionquery";

/// The gallery API version this client speaks.
const API_VERSION: &str = "3.0-preview.1";

/// The asset type of the installable archive.
const VSIX_ASSET: &str = "Microsoft.VisualStudio.Services.VSIXPackage";

/// The most entries one search lists.
pub(crate) const MAX_RESULTS: usize = 20;

#[derive(Debug, Deserialize)]
struct QueryResponse {
    #[serde(default)]
    results: Vec<QueryResult>,
}

#[derive(Debug, Deserialize)]
struct QueryResult {
    #[serde(default)]
    extensions: Vec<RawExtension>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawExtension {
    #[serde(default)]
    publisher: RawPublisher,
    #[serde(default)]
    extension_name: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    short_description: String,
    #[serde(default)]
    versions: Vec<RawVersion>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPublisher {
    #[serde(default)]
    publisher_name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawVersion {
    #[serde(default)]
    version: String,
    #[serde(default)]
    target_platform: Option<String>,
    #[serde(default)]
    files: Vec<RawFile>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFile {
    #[serde(default)]
    asset_type: String,
    #[serde(default)]
    source: String,
}

/// The gallery's name for this host's platform.
fn host_target() -> Option<String> {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        "linux" => "linux",
        _ => return None,
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        _ => return None,
    };
    Some(format!("{os}-{arch}"))
}

/// The archive one release offers, when the gallery lists one.
fn vsix_source(version: &RawVersion) -> Option<&str> {
    version
        .files
        .iter()
        .find(|file| file.asset_type == VSIX_ASSET)
        .map(|file| file.source.as_str())
        .filter(|source| !source.is_empty())
}

/// The release a host should install: the newest archive that runs here.
///
/// A release built for one platform (`darwin-arm64`) replaces the
/// platform-neutral one of the same version; a release for a different
/// platform is never offered.
fn select_release<'a>(
    versions: &'a [RawVersion],
    host: Option<&str>,
) -> Option<(&'a str, &'a str)> {
    let mut best: Option<(semver::Version, bool, &str, &str)> = None;
    for version in versions {
        let Some(url) = vsix_source(version) else {
            continue;
        };
        let Ok(parsed) = semver::Version::parse(version.version.trim()) else {
            continue;
        };
        let platform = version
            .target_platform
            .as_deref()
            .map(str::trim)
            .filter(|platform| !platform.is_empty() && *platform != "universal");
        let host_specific = match platform {
            Some(platform) if Some(platform) == host => true,
            Some(_) => continue,
            None => false,
        };
        let newer = best.as_ref().is_none_or(|(current, current_host, _, _)| {
            (parsed.clone(), host_specific) > (current.clone(), *current_host)
        });
        if newer {
            best = Some((parsed, host_specific, version.version.as_str(), url));
        }
    }
    best.map(|(_, _, version, url)| (version, url))
}

/// Turn one gallery answer into the entries a market lists.
pub(crate) fn entries_from(body: &str, limit: usize) -> Result<Vec<MarketEntry>, ExtensionError> {
    let response: QueryResponse =
        serde_json::from_str(body).map_err(|error| ExtensionError::Json {
            path: PathBuf::from(QUERY_URL),
            message: error.to_string(),
        })?;
    let host = host_target();
    let mut entries = Vec::new();
    for result in response.results {
        for extension in result.extensions {
            if entries.len() >= limit {
                return Ok(entries);
            }
            let id = format!(
                "{}.{}",
                extension.publisher.publisher_name.trim(),
                extension.extension_name.trim()
            )
            .to_ascii_lowercase();
            if ferris_sdk::types::validate_extension_id(&id).is_err() {
                continue;
            }
            // An extension with no archive for this host is not installable
            // here, so it is not offered.
            let Some((version, url)) = select_release(&extension.versions, host.as_deref()) else {
                continue;
            };
            let name = if extension.display_name.trim().is_empty() {
                extension.extension_name.trim().to_string()
            } else {
                extension.display_name.trim().to_string()
            };
            entries.push(MarketEntry {
                id,
                name,
                version: version.to_string(),
                description: extension.short_description.trim().to_string(),
                path: String::new(),
                hash: None,
                kind: Some(MarketKind::Vscode),
                vsix: Some(url.to_string()),
            });
        }
    }
    Ok(entries)
}

/// Search the gallery.
pub(crate) fn search(query: &str, limit: usize) -> Result<Vec<MarketEntry>, ExtensionError> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let body = serde_json::json!({
        "filters": [{
            "criteria": [{ "filterType": 10, "value": query }],
            "pageNumber": 1,
            "pageSize": limit.clamp(1, 50),
            "sortBy": 0,
            "sortOrder": 0,
        }],
        "assetTypes": [],
        "flags": 914,
    })
    .to_string();
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(25))
        .build()
        .map_err(|error| ExtensionError::Corrupt {
            path: PathBuf::from(MARKET_URL),
            message: error.to_string(),
        })?;
    let response = client
        .post(QUERY_URL)
        .header(
            reqwest::header::ACCEPT,
            format!("application/json;api-version={API_VERSION}"),
        )
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(reqwest::header::USER_AGENT, "BSH-Harness")
        .body(body)
        .send()
        .map_err(|error| ExtensionError::Corrupt {
            path: PathBuf::from(MARKET_URL),
            message: error.to_string(),
        })?;
    let status = response.status();
    if !status.is_success() {
        return Err(ExtensionError::Corrupt {
            path: PathBuf::from(MARKET_URL),
            message: format!("HTTP {status}"),
        });
    }
    let text = response.text().map_err(|error| ExtensionError::Corrupt {
        path: PathBuf::from(MARKET_URL),
        message: error.to_string(),
    })?;
    entries_from(&text, limit)
}

/// The entry for one extension id, at the newest release or the pinned one.
pub(crate) fn entry(id: &str, version: Option<&str>) -> Result<MarketEntry, ExtensionError> {
    let entries = search(id, MAX_RESULTS)?;
    let id = id.trim().to_ascii_lowercase();
    let matching: Vec<MarketEntry> = entries.into_iter().filter(|entry| entry.id == id).collect();
    matching
        .iter()
        .find(|entry| version.is_none_or(|version| entry.version == version))
        .cloned()
        .ok_or_else(|| ExtensionError::Manifest {
            path: PathBuf::from(MARKET_URL),
            message: format!("{id} is not in the VS Code marketplace"),
        })
}

/// Download one advertised VSIX and install it as a community package,
/// reporting how many bytes of the archive have arrived and its size when the
/// gallery named one.
pub(crate) fn install(
    store: &ExtensionStore,
    entry: &MarketEntry,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<Package, ExtensionError> {
    let url = entry
        .vsix
        .as_deref()
        .filter(|url| !url.is_empty())
        .ok_or_else(|| ExtensionError::Manifest {
            path: PathBuf::from(MARKET_URL),
            message: format!("market entry {} names no VSIX archive", entry.id),
        })?;
    let cache = store.cache_root().join("vscode-market");
    let archive = ferris_sdk::sources::download_with(url, &cache, None, progress)?;
    install_archive(store, entry, &archive)
}

/// Install a VSIX that is already on disk.
pub(crate) fn install_archive(
    store: &ExtensionStore,
    entry: &MarketEntry,
    archive: &std::path::Path,
) -> Result<Package, ExtensionError> {
    let cache = store.cache_root().join("vscode-market");
    let root = ferris_sdk::sources::extract_archive(archive, &cache)?;
    let staged = Package::load(&root, ExtensionSource::Development, TrustLevel::Community)?;
    if staged.id().as_str() != entry.id || staged.version() != entry.version {
        return Err(ExtensionError::Manifest {
            path: root.join("package.json"),
            message: format!(
                "market entry {} {} does not match the package it names ({} {})",
                entry.id,
                entry.version,
                staged.id(),
                staged.version()
            ),
        });
    }
    store.install_community(
        &root,
        ExtensionSource::Registry {
            url: MARKET_URL.to_string(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gallery_body() -> String {
        serde_json::json!({
            "results": [{
                "extensions": [
                    {
                        "publisher": { "publisherName": "visualjj" },
                        "extensionName": "visualjj",
                        "displayName": "VisualJJ: Jujutsu (jj) version control",
                        "shortDescription": "Jujutsu GUI",
                        "versions": [
                            {
                                "version": "0.37.0",
                                "files": [
                                    { "assetType": VSIX_ASSET, "source": "https://example.invalid/0.37.0-neutral.vsix" }
                                ]
                            },
                            {
                                "version": "0.37.0",
                                "targetPlatform": "darwin-arm64",
                                "files": [
                                    { "assetType": VSIX_ASSET, "source": "https://example.invalid/0.37.0-darwin-arm64.vsix" }
                                ]
                            },
                            {
                                "version": "0.38.1",
                                "targetPlatform": "darwin-arm64",
                                "files": [
                                    { "assetType": VSIX_ASSET, "source": "https://example.invalid/0.38.1-darwin-arm64.vsix" }
                                ]
                            },
                            {
                                "version": "0.38.1",
                                "targetPlatform": "win32-x64",
                                "files": [
                                    { "assetType": VSIX_ASSET, "source": "https://example.invalid/0.38.1-win32-x64.vsix" }
                                ]
                            }
                        ]
                    },
                    {
                        "publisher": { "publisherName": "example" },
                        "extensionName": "no-archive",
                        "displayName": "No Archive",
                        "versions": [{ "version": "1.0.0", "files": [] }]
                    }
                ]
            }]
        })
        .to_string()
    }

    #[test]
    fn a_gallery_answer_becomes_installable_market_entries() {
        let entries = entries_from(&gallery_body(), MAX_RESULTS).expect("entries");
        assert_eq!(
            entries.len(),
            1,
            "an extension without an archive is dropped"
        );
        let entry = &entries[0];
        assert_eq!(entry.id, "visualjj.visualjj");
        assert_eq!(entry.name, "VisualJJ: Jujutsu (jj) version control");
        assert_eq!(entry.description, "Jujutsu GUI");
        assert_eq!(entry.kind, Some(MarketKind::Vscode));
        assert!(
            entry.path.is_empty(),
            "a gallery entry has no checkout path"
        );
        // A host with a 0.38.1 archive of its own gets it; any other host
        // falls back to the neutral 0.37.0, which runs everywhere.
        let host = host_target();
        let (version, expected) = match host.as_deref() {
            Some("darwin-arm64") => ("0.38.1", "https://example.invalid/0.38.1-darwin-arm64.vsix"),
            Some("win32-x64") => ("0.38.1", "https://example.invalid/0.38.1-win32-x64.vsix"),
            _ => ("0.37.0", "https://example.invalid/0.37.0-neutral.vsix"),
        };
        assert_eq!(entry.version, version);
        assert_eq!(entry.vsix.as_deref(), Some(expected));
    }

    #[test]
    fn a_platform_neutral_release_serves_every_host_and_a_foreign_one_none() {
        let versions: Vec<RawVersion> = serde_json::from_value(serde_json::json!([
            {
                "version": "1.0.0",
                "targetPlatform": "linux-x64",
                "files": [
                    { "assetType": VSIX_ASSET, "source": "https://example.invalid/linux.vsix" }
                ]
            }
        ]))
        .expect("versions");
        assert!(
            select_release(&versions, Some("darwin-arm64")).is_none(),
            "an archive built for another platform is not offered"
        );
        let neutral: Vec<RawVersion> = serde_json::from_value(serde_json::json!([
            {
                "version": "1.0.0",
                "files": [
                    { "assetType": VSIX_ASSET, "source": "https://example.invalid/neutral.vsix" }
                ]
            },
            {
                "version": "1.0.0",
                "targetPlatform": "linux-x64",
                "files": [
                    { "assetType": VSIX_ASSET, "source": "https://example.invalid/linux.vsix" }
                ]
            }
        ]))
        .expect("versions");
        let (version, url) = select_release(&neutral, Some("linux-x64")).expect("release");
        assert_eq!(version, "1.0.0");
        assert_eq!(url, "https://example.invalid/linux.vsix");
        let (version, url) = select_release(&neutral, Some("win32-x64")).expect("release");
        assert_eq!(version, "1.0.0");
        assert_eq!(url, "https://example.invalid/neutral.vsix");
    }

    /// A stored ZIP whose entries sit under `extension/`, matching the VSIX layout.
    fn stored_zip(files: &[(&str, &str)]) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        let mut central: Vec<u8> = Vec::new();
        for (name, data) in files {
            let offset = out.len() as u32;
            let name = name.as_bytes();
            let data = data.as_bytes();
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name);
            out.extend_from_slice(data);
            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&0x031Eu16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&(0o100644u32 << 16).to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name);
        }
        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        let count = files.len() as u16;
        out.extend_from_slice(&central);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn a_market_vsix_installs_as_a_vscode_package_and_a_mismatch_is_refused() {
        let root = std::env::temp_dir().join(format!(
            "bsh-vscode-market-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("scratch");
        let archive = root.join("hello.vsix");
        std::fs::write(
            &archive,
            stored_zip(&[
                (
                    "extension/package.json",
                    r#"{
                        "publisher": "example",
                        "name": "hello-vscode",
                        "version": "1.0.0",
                        "main": "./extension.js",
                        "engines": { "vscode": "^1.86.0" }
                    }"#,
                ),
                (
                    "extension/extension.js",
                    "module.exports = { activate() {}, deactivate() {} };\n",
                ),
            ]),
        )
        .expect("vsix");

        let entry = MarketEntry {
            id: "example.hello-vscode".to_string(),
            name: "Hello VS Code".to_string(),
            version: "1.0.0".to_string(),
            description: String::new(),
            path: String::new(),
            hash: None,
            kind: Some(MarketKind::Vscode),
            vsix: Some("https://example.invalid/hello.vsix".to_string()),
        };
        let store = ExtensionStore::open(root.join("installed-store")).expect("store");
        let installed = install_archive(&store, &entry, &archive).expect("installs");
        assert_eq!(installed.id().as_str(), "example.hello-vscode");
        assert_eq!(
            installed.manifest.runtime.kind,
            ferris_sdk::types::RuntimeKind::Vscode,
            "the installed package keeps the vscode runtime"
        );
        assert_eq!(installed.trust, TrustLevel::Community);
        assert_eq!(
            installed.source,
            ExtensionSource::Registry {
                url: MARKET_URL.to_string()
            },
            "the install records the marketplace as its origin"
        );

        let mut wrong = entry.clone();
        wrong.version = "2.0.0".to_string();
        let other = ExtensionStore::open(root.join("other-store")).expect("store");
        let error = install_archive(&other, &wrong, &archive)
            .expect_err("a version mismatch is refused")
            .to_string();
        assert!(error.contains("does not match"), "{error}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
