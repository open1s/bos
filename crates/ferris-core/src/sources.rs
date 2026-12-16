//! Package sources: local directories and archives, Git checkouts, and
//! official/private HTTP registry indexes.

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use flate2::read::{DeflateDecoder, GzDecoder};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tar::Archive;

use super::capability::unix_now;
use super::manifest::MANIFEST_FILE;
use super::package::{ExtensionStore, Package, write_atomic};
use super::types::{ExtensionError, ExtensionSource};

/// The largest archive or index this build downloads.
const MAX_DOWNLOAD_BYTES: usize = 256 * 1024 * 1024;

/// A fetched package directory and the source it came from.
#[derive(Debug, Clone)]
pub struct Fetched {
    /// The package root inside the cache.
    pub root: PathBuf,
    /// The source label recorded on install.
    pub origin: ExtensionSource,
}

/// One package entry in a registry index.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexEntry {
    /// Extension id.
    pub id: String,
    /// Exact version.
    pub version: String,
    /// Archive URL, when the package is distributed as a tar.gz.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Git repository URL, when the package is distributed from Git.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// Git revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// Package path inside the repository or archive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Expected SHA-256 of the archive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// A registry index document.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexDocument {
    /// Format generation.
    #[serde(default = "index_format")]
    pub format: u32,
    /// Index title.
    #[serde(default)]
    pub title: String,
    /// Packages.
    #[serde(default)]
    pub packages: Vec<IndexEntry>,
}

fn index_format() -> u32 {
    1
}

/// A named registry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Registry {
    /// Index URL.
    pub url: String,
}

/// The configured registries.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RegistryList {
    /// Format generation.
    #[serde(default = "index_format")]
    pub format: u32,
    /// name -> registry.
    #[serde(default)]
    pub registries: BTreeMap<String, Registry>,
}

impl RegistryList {
    /// Load the list from the state root.
    pub fn load(state_root: &Path) -> Result<Self, ExtensionError> {
        let path = state_root.join("sources.toml");
        if !path.is_file() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(&path).map_err(|source| ExtensionError::Io {
            path: path.clone(),
            source,
        })?;
        toml::from_str(&text).map_err(|error| ExtensionError::Corrupt {
            path,
            message: error.to_string(),
        })
    }

    /// Persist the list.
    pub fn save(&self, state_root: &Path) -> Result<(), ExtensionError> {
        let text = toml::to_string_pretty(self).map_err(|error| ExtensionError::Corrupt {
            path: state_root.join("sources.toml"),
            message: error.to_string(),
        })?;
        write_atomic(&state_root.join("sources.toml"), text.as_bytes())
    }

    /// Add or replace a named registry.
    pub fn add(&mut self, name: &str, url: &str) {
        self.registries.insert(
            name.to_string(),
            Registry {
                url: url.to_string(),
            },
        );
    }
}

/// Resolve a local directory, archive path, Git URL or HTTP archive.
pub fn resolve(spec: &str, cache_root: &Path) -> Result<Fetched, ExtensionError> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err(ExtensionError::Corrupt {
            path: PathBuf::from("<source>"),
            message: "source is empty".to_string(),
        });
    }
    if let Some(git) = spec.strip_prefix("git+") {
        let (url, revision) = split_fragment(git);
        return fetch_git(url, revision, None, cache_root);
    }
    let local = Path::new(spec);
    if local.is_dir() {
        return Ok(Fetched {
            root: local.to_path_buf(),
            origin: ExtensionSource::Development,
        });
    }
    if local.is_file() {
        let root = extract_archive(local, cache_root)?;
        return Ok(Fetched {
            root,
            origin: ExtensionSource::Installed,
        });
    }
    if spec.starts_with("https://") || spec.starts_with("http://") {
        let (url, hash) = split_hash(spec);
        let archive = download(url, cache_root, hash)?;
        let root = extract_archive(&archive, cache_root)?;
        return Ok(Fetched {
            root,
            origin: ExtensionSource::Registry {
                url: url.to_string(),
            },
        });
    }
    Err(ExtensionError::Corrupt {
        path: PathBuf::from(spec),
        message: "source is not a directory, archive, Git URL or HTTP URL".to_string(),
    })
}

fn split_fragment(raw: &str) -> (&str, Option<&str>) {
    match raw.split_once('#') {
        Some((url, revision)) if !revision.is_empty() => (url, Some(revision)),
        _ => (raw, None),
    }
}

fn split_hash(raw: &str) -> (&str, Option<&str>) {
    match raw.split_once("#sha256=") {
        Some((url, hash)) if !hash.is_empty() => (url, Some(hash)),
        _ => (raw, None),
    }
}

/// Clone a Git repository into the cache and return its package root.
pub fn fetch_git(
    repository: &str,
    revision: Option<&str>,
    subpath: Option<&str>,
    cache_root: &Path,
) -> Result<Fetched, ExtensionError> {
    std::fs::create_dir_all(cache_root).map_err(|source| ExtensionError::Io {
        path: cache_root.to_path_buf(),
        source,
    })?;
    let name = format!("git-{}-{}", sanitize(repository), unix_now());
    let destination = cache_root.join(name);
    let mut clone = Command::new("git");
    clone.args(["clone", "--quiet"]);
    if revision.is_none() {
        clone.args(["--depth", "1"]);
    }
    clone.arg(repository).arg(&destination);
    let output = clone.output().map_err(|source| ExtensionError::Io {
        path: destination.clone(),
        source,
    })?;
    if !output.status.success() {
        return Err(ExtensionError::Corrupt {
            path: destination,
            message: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    if let Some(revision) = revision {
        let checkout = Command::new("git")
            .args(["-C"])
            .arg(&destination)
            .args(["checkout", "--quiet", revision])
            .output()
            .map_err(|source| ExtensionError::Io {
                path: destination.clone(),
                source,
            })?;
        if !checkout.status.success() {
            return Err(ExtensionError::Corrupt {
                path: destination,
                message: String::from_utf8_lossy(&checkout.stderr).trim().to_string(),
            });
        }
    }
    let root = git_package_root(&destination, subpath)?;
    Ok(Fetched {
        root,
        origin: ExtensionSource::Git {
            repository: repository.to_string(),
            revision: revision.unwrap_or("HEAD").to_string(),
        },
    })
}

/// Select the package root inside a Git checkout (issue #322).
fn git_package_root(destination: &Path, subpath: Option<&str>) -> Result<PathBuf, ExtensionError> {
    let root = match subpath {
        Some(subpath) => {
            let components = hostkit::paths::validate_relative(subpath).map_err(|error| {
                ExtensionError::Corrupt {
                    path: destination.to_path_buf(),
                    message: format!(
                        "the Git package path {subpath:?} is not a safe relative path: {error}"
                    ),
                }
            })?;
            let mut root = destination.to_path_buf();
            for component in &components {
                root.push(component);
            }
            if !hostkit::paths::is_contained(destination, &root) {
                return Err(ExtensionError::Corrupt {
                    path: root,
                    message: format!(
                        "the Git package path {subpath:?} does not resolve inside the checkout"
                    ),
                });
            }
            root
        }
        None => destination.to_path_buf(),
    };
    let manifest = root.join(MANIFEST_FILE);
    if !manifest.is_file() {
        return Err(ExtensionError::Corrupt {
            path: root,
            message: "the Git checkout has no extension.toml".to_string(),
        });
    }
    if !hostkit::paths::is_contained(destination, &manifest) {
        return Err(ExtensionError::Corrupt {
            path: manifest,
            message: "the Git package manifest escapes the checkout".to_string(),
        });
    }
    Ok(root)
}

/// How long one transfer window may run. A blocking reqwest timeout bounds the
/// whole request, so a healthy transfer is never handed a longer deadline than
/// this: a slow link finishes across several resumed windows, and a dead socket
/// stops at the end of its window instead of holding the install forever.
const DOWNLOAD_WINDOW: std::time::Duration = std::time::Duration::from_secs(30);

/// How many windows in a row may bring no new byte before the download counts
/// as dead rather than slow.
const DOWNLOAD_STALL_WINDOWS: usize = 3;

/// Hard cap on windows, so a trickle of a few bytes per window still ends.
const DOWNLOAD_MAX_WINDOWS: usize = 200;

/// The blocking client every fetch shares: no request may wait forever on a
/// connection that never answers.
fn http_client(timeout: std::time::Duration) -> Result<reqwest::blocking::Client, reqwest::Error> {
    reqwest::blocking::Client::builder()
        .connect_timeout(timeout)
        .timeout(timeout)
        .build()
}

/// Download an archive into the cache.
///
/// The body streams to disk so a large archive (a VSIX is tens of megabytes)
/// never has to fit in memory, and a transport failure part-way through is
/// retried instead of surfacing as a corrupt package: the CDN drops slow
/// connections regularly. A retry asks only for the bytes still missing, so a
/// dropped connection does not restart an archive that is already most of the
/// way here. Each attempt runs under a deadline, so a socket that never answers
/// ends the install instead of hanging it; a transfer cut by that deadline is
/// resumed, which lets a link slower than the deadline still finish. A wrong
/// status, an oversized body and a hash mismatch are final.
pub fn download(
    url: &str,
    cache_root: &Path,
    expected_hash: Option<&str>,
) -> Result<PathBuf, ExtensionError> {
    download_with(url, cache_root, expected_hash, &mut |_, _| {})
}

/// Download an archive into the cache, reporting after every chunk how many
/// bytes are on disk and how large the server promised the archive to be, when
/// it named a size.
pub fn download_with(
    url: &str,
    cache_root: &Path,
    expected_hash: Option<&str>,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<PathBuf, ExtensionError> {
    download_in(url, cache_root, expected_hash, DOWNLOAD_WINDOW, progress)
}

/// The download loop with its transfer window named, so a test can prove a
/// silent socket ends the download without waiting out the production window.
fn download_in(
    url: &str,
    cache_root: &Path,
    expected_hash: Option<&str>,
    window: std::time::Duration,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<PathBuf, ExtensionError> {
    std::fs::create_dir_all(cache_root).map_err(|source| ExtensionError::Io {
        path: cache_root.to_path_buf(),
        source,
    })?;
    let target = cache_root.join(format!("download-{}-{}.tar.gz", sanitize(url), unix_now()));
    let part = target.with_extension("part");
    let client = http_client(window).map_err(|error| ExtensionError::Corrupt {
        path: target.clone(),
        message: error.to_string(),
    })?;
    let mut windows = 0;
    let mut stalled = 0;
    // Windows that brought new bytes are resumed at once; only a window that
    // brought nothing is a failure worth backing off from.
    let mut best = 0u64;
    loop {
        windows += 1;
        match fetch_archive(&client, url, &target, expected_hash, progress) {
            Ok(()) => return Ok(target),
            Err((error, retryable)) if retryable && windows < DOWNLOAD_MAX_WINDOWS => {
                let on_disk = std::fs::metadata(&part).map(|meta| meta.len()).unwrap_or(0);
                if on_disk > best {
                    best = on_disk;
                    stalled = 0;
                } else {
                    stalled += 1;
                }
                if stalled >= DOWNLOAD_STALL_WINDOWS {
                    let _ = std::fs::remove_file(&part);
                    return Err(error);
                }
                if stalled > 0 {
                    // Back off only when nothing arrived: a resumed transfer
                    // that is still moving should not wait.
                    let backoff = window.min(std::time::Duration::from_secs(stalled as u64));
                    std::thread::sleep(backoff);
                }
            }
            Err((error, _)) => {
                // A download that gave up leaves no half-written archive behind.
                let _ = std::fs::remove_file(&part);
                return Err(error);
            }
        }
    }
}

/// Stream one download attempt to `target`; the bool marks a transport failure
/// worth retrying. Bytes an earlier attempt left on disk are kept and asked
/// for with a `Range` header instead of being downloaded again.
fn fetch_archive(
    client: &reqwest::blocking::Client,
    url: &str,
    target: &Path,
    expected_hash: Option<&str>,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<(), (ExtensionError, bool)> {
    let corrupt = |message: String, retryable: bool| {
        (
            ExtensionError::Corrupt {
                path: target.to_path_buf(),
                message,
            },
            retryable,
        )
    };
    let part = target.with_extension("part");
    let already = std::fs::metadata(&part).map(|meta| meta.len()).unwrap_or(0);
    let mut request = client.get(url);
    if already > 0 {
        request = request.header(reqwest::header::RANGE, format!("bytes={already}-"));
    }
    let mut response = request
        .send()
        .map_err(|error| corrupt(error.to_string(), true))?;
    let status = response.status();
    // A server that ignores the range answers 200 with the whole archive, and
    // the bytes on disk are dropped; one that honours it answers 206 and names
    // in `Content-Range` where its body starts.
    let (mut written, total) = if already > 0 && status == reqwest::StatusCode::PARTIAL_CONTENT {
        match content_range(&response) {
            // A body that starts anywhere but where the file ends would leave
            // a hole, so the next attempt starts over instead.
            Some((start, total)) if start == already => (already, total),
            _ => {
                let _ = std::fs::remove_file(&part);
                return Err(corrupt(
                    format!("HTTP {status} answers an unusable range"),
                    true,
                ));
            }
        }
    } else if status.is_success() {
        (0, response.content_length())
    } else {
        return Err(corrupt(format!("HTTP {status}"), false));
    };
    let mut file = if written > 0 {
        std::fs::OpenOptions::new().append(true).open(&part)
    } else {
        std::fs::File::create(&part)
    }
    .map_err(|source| {
        (
            ExtensionError::Io {
                path: part.clone(),
                source,
            },
            false,
        )
    })?;
    progress(written, total);
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = response
            .read(&mut buffer)
            .map_err(|error| corrupt(error.to_string(), true))?;
        if read == 0 {
            break;
        }
        written += read as u64;
        if written > MAX_DOWNLOAD_BYTES as u64 {
            let _ = std::fs::remove_file(&part);
            return Err((
                ExtensionError::Limit {
                    extension: url.to_string(),
                    message: format!("download is larger than {MAX_DOWNLOAD_BYTES} bytes"),
                },
                false,
            ));
        }
        std::io::Write::write_all(&mut file, &buffer[..read]).map_err(|source| {
            (
                ExtensionError::Io {
                    path: part.clone(),
                    source,
                },
                false,
            )
        })?;
        progress(written, total);
    }
    drop(file);
    // A body shorter than the size the server named is a connection that died
    // mid-archive: what arrived stays on disk for the retry to resume from.
    if let Some(total) = total
        && written < total
    {
        return Err(corrupt(
            format!("download stopped after {written} of {total} bytes"),
            true,
        ));
    }
    if let Some(expected) = expected_hash {
        let digest = file_digest(&part).map_err(|source| {
            (
                ExtensionError::Io {
                    path: part.clone(),
                    source,
                },
                false,
            )
        })?;
        if !digest.eq_ignore_ascii_case(expected) {
            let _ = std::fs::remove_file(&part);
            return Err(corrupt(
                "archive hash does not match the index".to_string(),
                false,
            ));
        }
    }
    std::fs::rename(&part, target).map_err(|source| {
        (
            ExtensionError::Io {
                path: target.to_path_buf(),
                source,
            },
            false,
        )
    })?;
    Ok(())
}

/// Extract a tar.gz or ZIP archive into a cache directory and find its package root.
pub fn extract_archive(archive_path: &Path, cache_root: &Path) -> Result<PathBuf, ExtensionError> {
    const MAX_ZIP_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;

    let destination = cache_root.join(format!(
        "extract-{}-{}",
        sanitize(
            &archive_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
        ),
        unix_now()
    ));
    std::fs::create_dir_all(&destination).map_err(|source| ExtensionError::Io {
        path: destination.clone(),
        source,
    })?;
    let mut file = std::fs::File::open(archive_path).map_err(|source| ExtensionError::Io {
        path: archive_path.to_path_buf(),
        source,
    })?;
    let mut head = [0u8; 4];
    let head_len = file.read(&mut head).map_err(|source| ExtensionError::Io {
        path: archive_path.to_path_buf(),
        source,
    })?;
    let is_zip = is_zip_archive(archive_path, &head[..head_len]);
    if is_zip {
        let metadata = file.metadata().map_err(|source| ExtensionError::Io {
            path: archive_path.to_path_buf(),
            source,
        })?;
        if metadata.len() > MAX_ZIP_ARCHIVE_BYTES {
            return Err(ExtensionError::Limit {
                extension: archive_path.display().to_string(),
                message: format!("ZIP archive is larger than {MAX_ZIP_ARCHIVE_BYTES} bytes"),
            });
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        bytes.extend_from_slice(&head[..head_len]);
        file.read_to_end(&mut bytes)
            .map_err(|source| ExtensionError::Io {
                path: archive_path.to_path_buf(),
                source,
            })?;
        extract_zip(&bytes, archive_path, &destination)?;
    } else {
        file.seek(SeekFrom::Start(0))
            .map_err(|source| ExtensionError::Io {
                path: archive_path.to_path_buf(),
                source,
            })?;
        let decoder = GzDecoder::new(file);
        let mut archive = Archive::new(decoder);
        let entries = archive.entries().map_err(|error| ExtensionError::Corrupt {
            path: archive_path.to_path_buf(),
            message: error.to_string(),
        })?;
        for entry in entries {
            let mut entry = entry.map_err(|error| ExtensionError::Corrupt {
                path: archive_path.to_path_buf(),
                message: error.to_string(),
            })?;
            let path = entry
                .path()
                .map_err(|error| ExtensionError::Corrupt {
                    path: archive_path.to_path_buf(),
                    message: error.to_string(),
                })?
                .to_path_buf();
            if path.is_absolute()
                || path.components().any(|component| {
                    matches!(
                        component,
                        Component::ParentDir | Component::RootDir | Component::Prefix(_)
                    )
                })
            {
                return Err(ExtensionError::Corrupt {
                    path: archive_path.to_path_buf(),
                    message: format!("archive entry {} escapes the package", path.display()),
                });
            }
            let unpacked =
                entry
                    .unpack_in(&destination)
                    .map_err(|error| ExtensionError::Corrupt {
                        path: archive_path.to_path_buf(),
                        message: error.to_string(),
                    })?;
            if !unpacked {
                return Err(ExtensionError::Corrupt {
                    path: archive_path.to_path_buf(),
                    message: "archive entry could not be placed inside the package".to_string(),
                });
            }
        }
    }
    package_root_in(&destination)
}

fn is_zip_archive(archive_path: &Path, head: &[u8]) -> bool {
    if matches!(
        head,
        [0x50, 0x4b, 0x03, 0x04] | [0x50, 0x4b, 0x05, 0x06] | [0x50, 0x4b, 0x07, 0x08]
    ) {
        return true;
    }
    archive_path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("vsix") || extension.eq_ignore_ascii_case("zip")
        })
}

fn le_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn le_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn zip_error(archive_path: &Path, message: impl Into<String>) -> ExtensionError {
    ExtensionError::Corrupt {
        path: archive_path.to_path_buf(),
        message: message.into(),
    }
}

fn zip_limit_error(archive_path: &Path, message: impl Into<String>) -> ExtensionError {
    ExtensionError::Limit {
        extension: archive_path.display().to_string(),
        message: message.into(),
    }
}

struct ZipEntry {
    name: String,
    method: u16,
    compressed_size: u32,
    uncompressed_size: u32,
    local_offset: u32,
    external_attrs: u32,
}

fn find_zip_eocd(bytes: &[u8]) -> Option<usize> {
    let mut index = bytes.len().checked_sub(22)?;
    let minimum = bytes.len().saturating_sub(22 + 65_535);
    loop {
        if le_u32(bytes, index) == Some(0x0605_4b50) {
            let comment_len = le_u16(bytes, index + 20).unwrap_or(0) as usize;
            if index + 22 + comment_len <= bytes.len() {
                return Some(index);
            }
        }
        if index == minimum {
            return None;
        }
        index -= 1;
    }
}

fn zip_entries(bytes: &[u8], archive_path: &Path) -> Result<Vec<ZipEntry>, ExtensionError> {
    const MAX_ZIP_ENTRIES: usize = 100_000;
    let eocd = find_zip_eocd(bytes).ok_or_else(|| {
        zip_error(
            archive_path,
            "ZIP end of central directory record is missing",
        )
    })?;
    let disk = le_u16(bytes, eocd + 4).unwrap_or(u16::MAX);
    let cd_disk = le_u16(bytes, eocd + 6).unwrap_or(u16::MAX);
    let entries_on_disk = le_u16(bytes, eocd + 8).unwrap_or(u16::MAX);
    let total_entries = le_u16(bytes, eocd + 10).unwrap_or(u16::MAX);
    let cd_size = le_u32(bytes, eocd + 12).unwrap_or(u32::MAX);
    let cd_offset = le_u32(bytes, eocd + 16).unwrap_or(u32::MAX);
    if disk != 0 || cd_disk != 0 || entries_on_disk != total_entries {
        return Err(zip_error(
            archive_path,
            "multi-disk ZIP archives are not supported",
        ));
    }
    if total_entries == 0xFFFF
        || cd_size == u32::MAX
        || cd_offset == u32::MAX
        || (eocd >= 20 && le_u32(bytes, eocd - 20) == Some(0x0706_4b50))
    {
        return Err(zip_error(archive_path, "ZIP64 archives are not supported"));
    }
    let total = total_entries as usize;
    if total > MAX_ZIP_ENTRIES {
        return Err(zip_limit_error(
            archive_path,
            format!("ZIP archive has more than {MAX_ZIP_ENTRIES} entries"),
        ));
    }
    let start = cd_offset as usize;
    let end = start
        .checked_add(cd_size as usize)
        .filter(|end| *end <= bytes.len())
        .ok_or_else(|| zip_error(archive_path, "ZIP central directory is out of bounds"))?;
    let mut cursor = start;
    let mut entries = Vec::with_capacity(total);
    for _ in 0..total {
        if cursor + 46 > end || le_u32(bytes, cursor) != Some(0x0201_4b50) {
            return Err(zip_error(
                archive_path,
                "ZIP central directory entry is malformed",
            ));
        }
        let flags = le_u16(bytes, cursor + 8).unwrap_or(0);
        let method = le_u16(bytes, cursor + 10).unwrap_or(u16::MAX);
        let compressed_size = le_u32(bytes, cursor + 20).unwrap_or(u32::MAX);
        let uncompressed_size = le_u32(bytes, cursor + 24).unwrap_or(u32::MAX);
        let name_len = le_u16(bytes, cursor + 28).unwrap_or(0) as usize;
        let extra_len = le_u16(bytes, cursor + 30).unwrap_or(0) as usize;
        let comment_len = le_u16(bytes, cursor + 32).unwrap_or(0) as usize;
        let external_attrs = le_u32(bytes, cursor + 38).unwrap_or(0);
        let local_offset = le_u32(bytes, cursor + 42).unwrap_or(u32::MAX);
        if flags & 0x0001 != 0 || flags & 0x0040 != 0 {
            return Err(zip_error(
                archive_path,
                "encrypted ZIP entries are not supported",
            ));
        }
        if compressed_size == u32::MAX || uncompressed_size == u32::MAX || local_offset == u32::MAX
        {
            return Err(zip_error(archive_path, "ZIP64 entries are not supported"));
        }
        if method != 0 && method != 8 {
            return Err(zip_error(
                archive_path,
                format!("ZIP compression method {method} is not supported"),
            ));
        }
        let name_start = cursor + 46;
        let name_end = name_start
            .checked_add(name_len)
            .filter(|name_end| *name_end <= end)
            .ok_or_else(|| zip_error(archive_path, "ZIP entry name is out of bounds"))?;
        let name = String::from_utf8(bytes[name_start..name_end].to_vec())
            .map_err(|_| zip_error(archive_path, "ZIP entry name is not UTF-8"))?;
        cursor = name_end
            .checked_add(extra_len)
            .and_then(|value| value.checked_add(comment_len))
            .filter(|next| *next <= end)
            .ok_or_else(|| zip_error(archive_path, "ZIP central directory entry is truncated"))?;
        entries.push(ZipEntry {
            name,
            method,
            compressed_size,
            uncompressed_size,
            local_offset,
            external_attrs,
        });
    }
    Ok(entries)
}

fn zip_entry_target(
    destination: &Path,
    name: &str,
    archive_path: &Path,
) -> Result<PathBuf, ExtensionError> {
    let normalized = name.replace('\\', "/");
    hostkit::paths::validate_relative(&normalized).map_err(|error| {
        zip_error(
            archive_path,
            format!("archive entry {name} is not a safe path: {error}"),
        )
    })?;
    hostkit::paths::resolve_within(destination, &normalized).map_err(|error| {
        zip_error(
            archive_path,
            format!("archive entry {name} escapes the package: {error}"),
        )
    })
}

fn zip_entry_data(
    bytes: &[u8],
    entry: &ZipEntry,
    archive_path: &Path,
) -> Result<Vec<u8>, ExtensionError> {
    let local = entry.local_offset as usize;
    if le_u32(bytes, local) != Some(0x0403_4b50) {
        return Err(zip_error(
            archive_path,
            "ZIP local file header signature is invalid",
        ));
    }
    let name_len = le_u16(bytes, local + 26).unwrap_or(0) as usize;
    let extra_len = le_u16(bytes, local + 28).unwrap_or(0) as usize;
    let name_start = local + 30;
    let name_end = name_start
        .checked_add(name_len)
        .filter(|end| *end <= bytes.len())
        .ok_or_else(|| zip_error(archive_path, "ZIP local file header is truncated"))?;
    if bytes[name_start..name_end] != *entry.name.as_bytes() {
        return Err(zip_error(
            archive_path,
            "ZIP local file name does not match the central directory",
        ));
    }
    let data_start = name_end
        .checked_add(extra_len)
        .ok_or_else(|| zip_error(archive_path, "ZIP local file header is out of bounds"))?;
    let data_end = data_start
        .checked_add(entry.compressed_size as usize)
        .filter(|end| *end <= bytes.len())
        .ok_or_else(|| zip_error(archive_path, "ZIP entry data is out of bounds"))?;
    let compressed = &bytes[data_start..data_end];
    let expected = entry.uncompressed_size as usize;
    let data = match entry.method {
        0 => {
            if compressed.len() != expected {
                return Err(zip_error(
                    archive_path,
                    format!(
                        "stored ZIP entry {} size does not match the central directory",
                        entry.name
                    ),
                ));
            }
            compressed.to_vec()
        }
        8 => {
            let mut decoder = DeflateDecoder::new(compressed);
            let mut data = Vec::with_capacity(expected.min(1024 * 1024));
            decoder
                .by_ref()
                .take(expected as u64 + 1)
                .read_to_end(&mut data)
                .map_err(|error| {
                    zip_error(
                        archive_path,
                        format!("cannot inflate ZIP entry {}: {error}", entry.name),
                    )
                })?;
            if data.len() != expected {
                return Err(zip_error(
                    archive_path,
                    format!(
                        "inflated ZIP entry {} size does not match the central directory",
                        entry.name
                    ),
                ));
            }
            data
        }
        _ => {
            return Err(zip_error(
                archive_path,
                format!("ZIP compression method {} is not supported", entry.method),
            ));
        }
    };
    Ok(data)
}

fn extract_zip(
    bytes: &[u8],
    archive_path: &Path,
    destination: &Path,
) -> Result<(), ExtensionError> {
    const MAX_ZIP_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;
    let entries = zip_entries(bytes, archive_path)?;
    let mut extracted: u64 = 0;
    for entry in entries {
        let normalized = entry.name.replace('\\', "/");
        if normalized == "__MACOSX" || normalized.starts_with("__MACOSX/") {
            continue;
        }
        let mode = (entry.external_attrs >> 16) & 0xFFFF;
        let file_type = mode & 0o170000;
        if file_type == 0o120000 {
            return Err(zip_error(
                archive_path,
                format!("archive entry {} is a symbolic link", entry.name),
            ));
        }
        if file_type != 0 && file_type != 0o040000 && file_type != 0o100000 {
            return Err(zip_error(
                archive_path,
                format!("archive entry {} has an unsupported file type", entry.name),
            ));
        }
        let target = zip_entry_target(destination, &entry.name, archive_path)?;
        if entry.name.ends_with('/') || file_type == 0o040000 {
            std::fs::create_dir_all(&target).map_err(|source| ExtensionError::Io {
                path: target.clone(),
                source,
            })?;
            continue;
        }
        if entry.uncompressed_size as u64 > MAX_ZIP_EXTRACTED_BYTES.saturating_sub(extracted) {
            return Err(zip_limit_error(
                archive_path,
                format!("ZIP archive expands beyond {MAX_ZIP_EXTRACTED_BYTES} bytes"),
            ));
        }
        let data = zip_entry_data(bytes, &entry, archive_path)?;
        extracted += data.len() as u64;
        if extracted > MAX_ZIP_EXTRACTED_BYTES {
            return Err(zip_limit_error(
                archive_path,
                format!("ZIP archive expands beyond {MAX_ZIP_EXTRACTED_BYTES} bytes"),
            ));
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|source| ExtensionError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        std::fs::write(&target, &data).map_err(|source| ExtensionError::Io {
            path: target.clone(),
            source,
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let permissions = mode & 0o777;
            if permissions != 0 {
                std::fs::set_permissions(&target, std::fs::Permissions::from_mode(permissions))
                    .map_err(|source| ExtensionError::Io {
                        path: target.clone(),
                        source,
                    })?;
            }
        }
    }
    Ok(())
}

fn is_package_root(path: &Path) -> bool {
    path.join(MANIFEST_FILE).is_file() || crate::vscode_package::is_vscode_package(path)
}

fn package_root_in(directory: &Path) -> Result<PathBuf, ExtensionError> {
    if is_package_root(directory) {
        return Ok(directory.to_path_buf());
    }
    let mut directories: Vec<PathBuf> = std::fs::read_dir(directory)
        .map_err(|source| ExtensionError::Io {
            path: directory.to_path_buf(),
            source,
        })?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    directories.sort();
    let mut matching: Vec<PathBuf> = directories
        .into_iter()
        .filter(|path| is_package_root(path))
        .collect();
    if matching.len() == 1 {
        return Ok(matching.remove(0));
    }
    Err(ExtensionError::Corrupt {
        path: directory.to_path_buf(),
        message: "archive has no single extension.toml or VS Code package.json root".to_string(),
    })
}

/// Fetch and parse a registry index.
pub fn fetch_index(url: &str) -> Result<IndexDocument, ExtensionError> {
    let client = http_client(DOWNLOAD_WINDOW).map_err(|error| ExtensionError::Corrupt {
        path: PathBuf::from(url),
        message: error.to_string(),
    })?;
    let response = client
        .get(url)
        .send()
        .map_err(|error| ExtensionError::Corrupt {
            path: PathBuf::from(url),
            message: error.to_string(),
        })?;
    if !response.status().is_success() {
        return Err(ExtensionError::Corrupt {
            path: PathBuf::from(url),
            message: format!("HTTP {}", response.status()),
        });
    }
    let bytes = response.bytes().map_err(|error| ExtensionError::Corrupt {
        path: PathBuf::from(url),
        message: error.to_string(),
    })?;
    if bytes.len() > MAX_DOWNLOAD_BYTES {
        return Err(ExtensionError::Limit {
            extension: url.to_string(),
            message: "registry index is too large".to_string(),
        });
    }
    serde_json::from_slice(&bytes).map_err(|error| ExtensionError::Corrupt {
        path: PathBuf::from(url),
        message: error.to_string(),
    })
}

/// Resolve one package from a registry index and fetch it.
pub fn fetch_index_package(
    index_url: &str,
    id: &str,
    version: Option<&str>,
    cache_root: &Path,
) -> Result<Fetched, ExtensionError> {
    let index = fetch_index(index_url)?;
    let mut matches: Vec<&IndexEntry> = index
        .packages
        .iter()
        .filter(|entry| entry.id == id)
        .filter(|entry| version.is_none_or(|version| entry.version == version))
        .collect();
    matches.sort_by(|left, right| left.version.cmp(&right.version));
    let entry = matches
        .pop()
        .ok_or_else(|| ExtensionError::NoMatchingVersion {
            id: id.to_string(),
            requirement: version.unwrap_or("*").to_string(),
        })?;
    if let Some(repository) = &entry.repository {
        let mut fetched = fetch_git(
            repository,
            entry.revision.as_deref(),
            entry.path.as_deref(),
            cache_root,
        )?;
        fetched.origin = ExtensionSource::Git {
            repository: repository.clone(),
            revision: entry.revision.clone().unwrap_or_else(|| "HEAD".to_string()),
        };
        return Ok(fetched);
    }
    let Some(url) = &entry.url else {
        return Err(ExtensionError::Corrupt {
            path: PathBuf::from(index_url),
            message: format!(
                "{id} {version:?} has neither url nor repository",
                version = entry.version
            ),
        });
    };
    let archive = download(url, cache_root, entry.sha256.as_deref())?;
    let root = extract_archive(&archive, cache_root)?;
    Ok(Fetched {
        root,
        origin: ExtensionSource::Registry {
            url: index_url.to_string(),
        },
    })
}

/// Install a fetched package through the store.
pub fn install_fetched(
    store: &ExtensionStore,
    fetched: &Fetched,
) -> Result<Package, ExtensionError> {
    store.install_with(&fetched.root, fetched.origin.clone())
}

fn sanitize(raw: &str) -> String {
    let sanitized: String = raw
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
                character
            } else {
                '-'
            }
        })
        .collect();
    sanitized.trim_matches('-').chars().take(80).collect()
}

fn hex_digest(bytes: impl AsRef<[u8]>) -> String {
    use std::fmt::Write;
    let bytes = bytes.as_ref();
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Where a partial response starts and how large its archive is, read from
/// `Content-Range: bytes <start>-<end>/<total>`. A `*` size means the server
/// did not name one, and the range's own end is all that is known.
fn content_range(response: &reqwest::blocking::Response) -> Option<(u64, Option<u64>)> {
    let value = response
        .headers()
        .get(reqwest::header::CONTENT_RANGE)?
        .to_str()
        .ok()?;
    let (range, size) = value.trim().strip_prefix("bytes ")?.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end: u64 = end.trim().parse().ok()?;
    if end < start {
        return None;
    }
    let size = match size.trim() {
        "*" => Some(end + 1),
        named => Some(named.parse().ok()?),
    };
    Some((start, size))
}

/// The SHA-256 of a file on disk, in lowercase hex.
fn file_digest(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex_digest(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::{DeflateEncoder, GzEncoder};
    use std::io::Write;

    fn scratch(label: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("bsh-ext-source-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("scratch");
        path
    }

    fn package(directory: &Path) {
        std::fs::create_dir_all(directory.join("tools")).expect("tools");
        std::fs::write(
            directory.join(MANIFEST_FILE),
            r#"
schema_version = "1.0"

[extension]
id = "com.example.archive"
name = "Archive"
version = "1.0.0"
description = "An archived test package"

[compatibility]
bsh = ">=3.0.0, <4.0.0"
extension_api = "^1.0"

[runtime]
kind = "declarative"

[contributes]
tools = ["echo"]
"#,
        )
        .expect("manifest");
        std::fs::write(directory.join("tools/echo.json"), "{}").expect("tool");
    }

    #[test]
    fn an_archive_extracts_to_its_package_root() {
        let root = scratch("archive");
        let source = root.join("source");
        package(&source);
        let archive_path = root.join("package.tar.gz");
        let file = std::fs::File::create(&archive_path).expect("archive file");
        let encoder = GzEncoder::new(file, Compression::default());
        let mut archive = tar::Builder::new(encoder);
        archive.append_dir_all("package", &source).expect("append");
        let encoder = archive.into_inner().expect("tar");
        encoder.finish().expect("finish");
        let fetched =
            resolve(archive_path.to_str().expect("path"), &root.join("cache")).expect("fetch");
        assert!(fetched.root.join(MANIFEST_FILE).is_file());
        assert!(fetched.root.ends_with("package") || fetched.root == source);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_archive_without_a_single_package_root_is_refused() {
        let root = scratch("rootless");
        let empty = root.join("empty");
        std::fs::create_dir_all(&empty).expect("empty");
        assert!(package_root_in(&empty).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    fn zip_crc32(bytes: &[u8]) -> u32 {
        let mut crc = flate2::Crc::new();
        crc.update(bytes);
        crc.sum()
    }

    fn build_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data, deflate) in entries {
            let name_bytes = name.as_bytes();
            let compressed = if *deflate {
                let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
                encoder.write_all(data).expect("deflate");
                encoder.finish().expect("deflate finish")
            } else {
                data.to_vec()
            };
            let method: u16 = if *deflate { 8 } else { 0 };
            let offset = out.len() as u32;
            let crc = zip_crc32(data);
            let mode: u32 = if name.ends_with('/') {
                0o040755
            } else {
                0o100644
            };
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&compressed);
            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&0x031Eu16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&method.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&(mode << 16).to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }
        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        let count = entries.len() as u16;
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
    fn a_vsix_zip_archive_extracts_to_its_extension_root() {
        let root = scratch("vsix");
        let package_json = r#"{
            "publisher": "visualjj",
            "name": "visualjj",
            "version": "0.38.1",
            "main": "./dist/extension.js"
        }"#;
        let bytes = build_zip(&[
            ("extension/", b"", false),
            ("extension/package.json", package_json.as_bytes(), true),
            (
                "extension/dist/extension.js",
                b"module.exports = {};",
                false,
            ),
        ]);
        let archive_path = root.join("sample.vsix");
        std::fs::write(&archive_path, bytes).expect("write archive");
        let fetched =
            resolve(archive_path.to_str().expect("path"), &root.join("cache")).expect("fetch");
        assert!(fetched.root.ends_with("extension"));
        assert!(fetched.root.join("package.json").is_file());
        assert!(fetched.root.join("dist/extension.js").is_file());
        let manifest =
            crate::vscode_package::load_vscode_manifest(&fetched.root).expect("vscode manifest");
        assert_eq!(manifest.id().as_str(), "visualjj.visualjj");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_zip_entry_that_escapes_the_package_is_refused() {
        let root = scratch("zip-escape");
        let bytes = build_zip(&[("../escape.txt", b"escaped", false)]);
        let archive_path = root.join("evil.vsix");
        std::fs::write(&archive_path, bytes).expect("write archive");
        let error = resolve(archive_path.to_str().expect("path"), &root.join("cache"))
            .expect_err("escaping entry must be refused");
        assert!(
            matches!(error, ExtensionError::Corrupt { .. }),
            "escaping entry must be corrupt, got {error:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A checkout with a legitimate nested package, for issue #322 tests.
    fn git_checkout(label: &str) -> PathBuf {
        let root = scratch(label);
        let checkout = root.join("checkout");
        package(&checkout.join("packages").join("hello"));
        checkout
    }

    #[test]
    fn git_subpath_escape_forms_are_refused_before_the_manifest_check() {
        let checkout = git_checkout("git-escape");
        for subpath in [
            "/etc/passwd",
            r"C:\Windows\system32",
            "C:relative",
            "C:",
            r"\\server\share",
            "//server/share",
            r"\\.\PhysicalDrive0",
            r"\\?\C:\",
            "..",
            "../outside",
            "packages/../../outside",
            r"packages\..\..\outside",
            "packages/hello/extension.toml:stream",
            "CON",
        ] {
            let error = git_package_root(&checkout, Some(subpath))
                .expect_err(&format!("{subpath:?} must be refused"));
            assert!(
                matches!(error, ExtensionError::Corrupt { .. }),
                "{subpath:?} must be refused as corrupt, got {error:?}"
            );
        }
        let _ = std::fs::remove_dir_all(checkout.parent().expect("root"));
    }

    #[test]
    fn a_valid_nested_git_package_path_still_resolves() {
        let checkout = git_checkout("git-nested");
        for subpath in ["packages/hello", "./packages/hello", "packages\\hello"] {
            let root = git_package_root(&checkout, Some(subpath)).expect("nested package");
            assert_eq!(root, checkout.join("packages").join("hello"));
            assert!(root.join(MANIFEST_FILE).is_file());
        }
        // No subpath selects the checkout root itself when it has a manifest.
        package(&checkout);
        let root = git_package_root(&checkout, None).expect("checkout root");
        assert_eq!(root, checkout);
        let _ = std::fs::remove_dir_all(checkout.parent().expect("root"));
    }

    #[test]
    fn a_git_subpath_without_a_manifest_is_refused() {
        let checkout = git_checkout("git-manifestless");
        std::fs::create_dir_all(checkout.join("empty")).expect("empty dir");
        assert!(git_package_root(&checkout, Some("empty")).is_err());
        assert!(git_package_root(&checkout, Some("missing")).is_err());
        let _ = std::fs::remove_dir_all(checkout.parent().expect("root"));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_git_subpath_cannot_escape_the_checkout() {
        let root = scratch("git-symlink");
        let checkout = root.join("checkout");
        let outside = root.join("outside");
        package(&outside.join("pkg"));
        std::fs::create_dir_all(&checkout).expect("checkout");
        // A symlinked intermediate directory that walks out of the checkout.
        std::os::unix::fs::symlink(&outside, checkout.join("escape")).expect("symlink");
        assert!(git_package_root(&checkout, Some("escape/pkg")).is_err());
        assert!(git_package_root(&checkout, Some("escape")).is_err());
        // A symlinked manifest pointing outside the checkout is refused too,
        // even when the package directory itself is legitimate.
        let inside = checkout.join("packages").join("hello");
        std::fs::create_dir_all(&inside).expect("inside");
        std::os::unix::fs::symlink(
            outside.join("pkg").join(MANIFEST_FILE),
            inside.join(MANIFEST_FILE),
        )
        .expect("manifest symlink");
        assert!(git_package_root(&checkout, Some("packages/hello")).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    fn git_command(root: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?} failed");
    }

    /// End-to-end through fetch_git: a local repository with a nested package
    /// installs, and a traversing subpath is refused for the direct caller
    /// exactly as it is for a registry index (both go through fetch_git).
    #[test]
    fn fetch_git_confines_the_package_to_the_checkout() {
        let root = scratch("git-fetch");
        let repo = root.join("repo");
        package(&repo.join("packages").join("hello"));
        git_command(&repo, &["init", "--quiet"]);
        git_command(&repo, &["add", "."]);
        git_command(
            &repo,
            &[
                "-c",
                "user.name=ferris-test",
                "-c",
                "user.email=ferris-test@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "init",
            ],
        );
        // An attractive target outside the checkout.
        package(&root.join("outside"));

        let cache = root.join("cache");
        let repository = repo.to_str().expect("repo path");
        let fetched = fetch_git(repository, None, Some("packages/hello"), &cache)
            .expect("the nested package fetches");
        assert!(fetched.root.ends_with("packages/hello"));
        assert!(fetched.root.join(MANIFEST_FILE).is_file());
        let checkout = fetched
            .root
            .parent()
            .and_then(Path::parent)
            .expect("the checkout directory");
        assert!(hostkit::paths::is_contained(checkout, &fetched.root));

        for subpath in ["../outside", "/etc", "C:relative", r"\\server\share"] {
            assert!(
                fetch_git(repository, None, Some(subpath), &cache).is_err(),
                "{subpath:?} must be refused end-to-end"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    fn read_head(stream: &mut std::net::TcpStream) -> String {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if std::io::Read::read(stream, &mut byte).unwrap_or(0) == 0 {
                break;
            }
            head.push(byte[0]);
        }
        String::from_utf8_lossy(&head).to_string()
    }

    /// One scripted HTTP answer, written to the connection that asked for it.
    type Responder = Box<dyn Fn(&str) -> Vec<u8> + Send + 'static>;

    /// A local server answering one scripted response per connection, so a test
    /// can play a stalled CDN and the retry that follows it.
    fn serve_scripted(responses: Vec<Responder>) -> (String, std::sync::mpsc::Receiver<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let (head_tx, head_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for answer in responses {
                let (mut stream, _) = listener.accept().expect("request");
                let head = read_head(&mut stream);
                let _ = stream.write_all(&answer(&head));
                let _ = stream.flush();
                let _ = head_tx.send(head);
            }
        });
        (address.to_string(), head_rx)
    }

    /// A server that accepts connections and never answers, the way an edge
    /// that lost its backend behaves while the client waits on a response.
    fn serve_silent(connections: usize) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for _ in 0..connections {
                if let Ok((stream, _)) = listener.accept() {
                    held.push(stream);
                }
            }
            // Hold the sockets open longer than the client's own deadline, so
            // the deadline is what ends the attempt rather than the server.
            std::thread::sleep(std::time::Duration::from_secs(10));
            drop(held);
        });
        address.to_string()
    }

    #[test]
    fn a_socket_that_never_answers_ends_the_download() {
        let root = scratch("silent");
        let address = serve_silent(DOWNLOAD_STALL_WINDOWS);
        let started = std::time::Instant::now();
        let error = download_in(
            &format!("http://{address}/package.tar.gz"),
            &root,
            None,
            std::time::Duration::from_millis(200),
            &mut |_, _| {},
        )
        .expect_err("a server that never answers must fail the download");
        assert!(
            matches!(error, ExtensionError::Corrupt { .. }),
            "a stalled download must report a corrupt fetch, got {error:?}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "the download ended on its own deadline instead of hanging: {:?}",
            started.elapsed()
        );
        assert!(
            std::fs::read_dir(&root).expect("cache").next().is_none(),
            "a failed download leaves nothing in the cache"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The body of an archive large enough that the stalled half stays below
    /// the read buffer of a single chunk.
    fn resumable_body() -> Vec<u8> {
        (0..200_000u32).map(|index| (index % 251) as u8).collect()
    }

    #[test]
    fn a_dropped_download_resumes_from_the_bytes_on_disk() {
        let root = scratch("resume");
        let body = resumable_body();
        let half = body.len() / 2;
        let (first, second) = (body.clone(), body.clone());
        let (address, heads) = serve_scripted(vec![
            Box::new(move |_head: &str| {
                let mut answer = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    first.len()
                )
                .into_bytes();
                answer.extend_from_slice(&first[..half]);
                answer
            }),
            Box::new(move |_head: &str| {
                let rest = &second[half..];
                let mut answer = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {half}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    second.len() - 1,
                    second.len(),
                    rest.len()
                )
                .into_bytes();
                answer.extend_from_slice(rest);
                answer
            }),
        ]);

        let archive = download(&format!("http://{address}/package.tar.gz"), &root, None)
            .expect("the download resumes and completes");
        assert_eq!(std::fs::read(&archive).expect("archive"), body);
        let _first = heads
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the first request arrives");
        let retry = heads
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the retry request arrives");
        assert!(
            retry
                .to_ascii_lowercase()
                .contains(&format!("range: bytes={half}-")),
            "the retry must ask only for the missing bytes: {retry}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_server_that_ignores_the_range_restarts_from_zero() {
        let root = scratch("no-range");
        let body = resumable_body();
        let half = body.len() / 2;
        let (first, second) = (body.clone(), body.clone());
        let (address, heads) = serve_scripted(vec![
            Box::new(move |_head: &str| {
                let mut answer = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    first.len()
                )
                .into_bytes();
                answer.extend_from_slice(&first[..half]);
                answer
            }),
            Box::new(move |_head: &str| {
                let mut answer = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    second.len()
                )
                .into_bytes();
                answer.extend_from_slice(&second);
                answer
            }),
        ]);

        let archive = download(&format!("http://{address}/package.tar.gz"), &root, None)
            .expect("the second attempt starts over and completes");
        assert_eq!(std::fs::read(&archive).expect("archive"), body);
        let _ = heads
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("both requests arrive");
        let _ = std::fs::remove_dir_all(&root);
    }
}
