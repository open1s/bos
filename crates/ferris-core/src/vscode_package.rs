//! Reading a VS Code extension's `package.json` into the standard manifest.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::capability::Capability;
use crate::manifest::{Compatibility, Identity, Manifest, RuntimeSpec, validate_relative_path};
use crate::types::{
    ExtensionError, ExtensionId, MANIFEST_SCHEMA_VERSION, Requirement, RuntimeKind, StartupPolicy,
};

/// The VS Code extension manifest file.
pub const VSCODE_PACKAGE_FILE: &str = "package.json";

/// Largest `package.json` accepted from an extension.
pub const MAX_PACKAGE_JSON_BYTES: u64 = 2 * 1024 * 1024;

/// The subset of a VS Code `package.json` the host understands.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VscodePackageJson {
    /// Extension publisher, used as the first segment of the extension id.
    pub publisher: String,
    /// Extension name, used as the second segment of the extension id.
    pub name: String,
    /// Extension version.
    pub version: String,
    /// Human-readable name.
    #[serde(default)]
    pub display_name: Option<String>,
    /// One-paragraph description.
    #[serde(default)]
    pub description: Option<String>,
    /// Package-relative JavaScript entry point.
    #[serde(default)]
    pub main: Option<String>,
    /// VS Code engine requirement.
    #[serde(default)]
    pub engines: Option<VscodeEngines>,
    /// Events that activate the extension.
    #[serde(default)]
    pub activation_events: Vec<String>,
    /// Declarative contributions, kept as JSON for the extension host.
    #[serde(default)]
    pub contributes: Option<Value>,
    /// Marketplace categories.
    #[serde(default)]
    pub categories: Vec<String>,
}

/// The `engines` block of a VS Code manifest.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VscodeEngines {
    /// Required VS Code API range.
    #[serde(default)]
    pub vscode: Option<String>,
}

impl VscodePackageJson {
    /// Read and parse `package.json` from an extension root.
    pub fn load(root: &Path) -> Result<Self, ExtensionError> {
        let path = root.join(VSCODE_PACKAGE_FILE);
        let metadata = std::fs::metadata(&path).map_err(|source| ExtensionError::Io {
            path: path.clone(),
            source,
        })?;
        if metadata.len() > MAX_PACKAGE_JSON_BYTES {
            return Err(ExtensionError::Limit {
                extension: root.display().to_string(),
                message: format!("package.json is larger than {MAX_PACKAGE_JSON_BYTES} bytes"),
            });
        }
        let text = std::fs::read_to_string(&path).map_err(|source| ExtensionError::Io {
            path: path.clone(),
            source,
        })?;
        serde_json::from_str(&text).map_err(|error| ExtensionError::Json {
            path,
            message: error.to_string(),
        })
    }

    /// The reverse-domain extension id.
    pub fn id(&self) -> Result<ExtensionId, ExtensionError> {
        let publisher = self.publisher.trim().to_ascii_lowercase();
        let name = self.name.trim().to_ascii_lowercase();
        ExtensionId::parse(format!("{publisher}.{name}"))
    }

    /// The package-relative entry point, normalized to the manifest grammar.
    pub fn entry(&self) -> Result<String, ExtensionError> {
        let raw = self.main.as_deref().unwrap_or("./extension.js").trim();
        let mut normalized = raw;
        while let Some(rest) = normalized.strip_prefix("./") {
            normalized = rest;
        }
        validate_relative_path(normalized).map_err(|reason| ExtensionError::Manifest {
            path: PathBuf::from(VSCODE_PACKAGE_FILE),
            message: format!("main: {reason}"),
        })?;
        Ok(normalized.to_string())
    }

    /// The contributed VS Code commands, in declaration order.
    pub fn commands(&self) -> Vec<VscodeCommand> {
        self.contributes
            .as_ref()
            .and_then(|value| value.get("commands"))
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        let command = item.get("command")?.as_str()?.to_string();
                        let title = item
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or(command.as_str())
                            .to_string();
                        Some(VscodeCommand { command, title })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Convert this VS Code manifest into the standard Ferris manifest.
    pub fn to_manifest(&self) -> Result<Manifest, ExtensionError> {
        let id = self.id()?;
        let version = Version::parse(self.version.trim()).map_err(|error| {
            ExtensionError::InvalidVersion {
                value: self.version.clone(),
                reason: error.to_string(),
            }
        })?;
        let name = self
            .display_name
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| self.name.clone());
        let description = self
            .description
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| format!("{name} VS Code extension"));
        let description: String = description.chars().take(4096).collect();
        let publisher = self.publisher.trim().to_string();
        Ok(Manifest {
            schema_version: MANIFEST_SCHEMA_VERSION.to_string(),
            extension: Identity {
                id,
                name,
                version,
                description,
                authors: vec![publisher.clone()],
                license: None,
                repository: None,
                homepage: None,
            },
            compatibility: Compatibility {
                bsh: Requirement::parse(">=3.0.0, <4.0.0")?,
                extension_api: Requirement::parse("^1.0")?,
                ui_api: None,
            },
            runtime: RuntimeSpec {
                kind: RuntimeKind::Vscode,
                entry: Some(self.entry()?),
                args: Vec::new(),
                env: BTreeMap::new(),
                startup: StartupPolicy::OnDemand,
                protocol: None,
            },
            capabilities: crate::manifest::CapabilitiesSpec {
                required: vec![Capability::ProcessExecute],
                optional: Vec::new(),
            },
            contributes: crate::manifest::ContributesSpec::default(),
            configuration: None,
            resources: crate::manifest::ResourcesSpec::default(),
            dependencies: BTreeMap::new(),
            services: crate::manifest::ServicesSpec::default(),
        })
    }
}

/// One command declared by a VS Code extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VscodeCommand {
    /// VS Code command id.
    pub command: String,
    /// Human-readable command title.
    pub title: String,
}

/// Load a VS Code extension's `package.json` as a standard manifest.
pub fn load_vscode_manifest(root: &Path) -> Result<Manifest, ExtensionError> {
    VscodePackageJson::load(root)?.to_manifest()
}

/// Whether a directory looks like a VS Code extension package.
pub fn is_vscode_package(root: &Path) -> bool {
    root.join(VSCODE_PACKAGE_FILE).is_file() && !root.join(crate::manifest::MANIFEST_FILE).exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "ferris-vscode-package-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("scratch");
        path
    }

    #[test]
    fn a_package_json_becomes_a_vscode_manifest() {
        let root = scratch("ok");
        std::fs::write(
            root.join("package.json"),
            r#"{
                "publisher": "visualjj",
                "name": "visualjj",
                "version": "0.38.1",
                "displayName": "VisualJJ",
                "description": "Jujutsu version control",
                "main": "./dist/extension.js",
                "engines": { "vscode": "^1.86.0" },
                "activationEvents": ["onStartupFinished"],
                "contributes": { "commands": [{ "command": "visualjj.open-isl", "title": "Open" }] }
            }"#,
        )
        .expect("write");
        let manifest = load_vscode_manifest(&root).expect("manifest");
        assert_eq!(manifest.id().as_str(), "visualjj.visualjj");
        assert_eq!(manifest.runtime.kind, RuntimeKind::Vscode);
        assert_eq!(manifest.runtime.entry.as_deref(), Some("dist/extension.js"));
        assert!(manifest.validate().is_valid());
        let package = VscodePackageJson::load(&root).expect("package");
        assert_eq!(package.commands()[0].command, "visualjj.open-isl");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_missing_publisher_is_rejected() {
        let root = scratch("missing");
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"x","version":"1.0.0"}"#,
        )
        .expect("write");
        assert!(load_vscode_manifest(&root).is_err());
        let _ = std::fs::remove_dir_all(root);
    }
}
