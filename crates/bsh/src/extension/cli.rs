//! The developer CLI behind `bsh ext`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::extension::host::{DiagnosticsReport, ExtensionHost, ExtensionStatus, HostConfig};
use ferris_sdk::capability::{Capability, GrantScope};
use ferris_sdk::core_manifest::MANIFEST_FILE;
use ferris_sdk::host_runtime::declarative::{DeclarativeRuntime, load_contributions};
use ferris_sdk::host_runtime::mcp::McpRuntime;
use ferris_sdk::host_runtime::process::ProcessRuntime;
use ferris_sdk::package::{ExtensionStore, Package, is_ignored, package_hash, package_hash_at_rev};
use ferris_sdk::resolver;
use ferris_sdk::signing::{
    SignatureVerification, TrustStore, generate_key, sign_package, verify_package,
};
use ferris_sdk::sources::{self, RegistryList};
use ferris_sdk::types::{ExtensionId, ExtensionSource, RuntimeKind, TrustLevel};

const USAGE: &str = "bsh ext <command> [options]

Commands:
  new <id> [--dir <path>] [--force]   scaffold a declarative extension package
  validate <path>                     parse and validate a package
  migrate <path> [--write]            print or write a manifest 2.0 migration
  hash <path> [--rev <rev>]           print the canonical package hash (working tree, or one Git revision)
  build <path> [--out <dir>]          validate and build a .tar.gz release
  package <path> [--out <dir>]        alias for build
  test <path>                         validate the package and its contributions
  mock <path> [tool] [json]           run one tool against a permissive mock host
  install <path|archive|git+url>      install a package into the managed store
              [--registry <name|url> <id>[@version]]
  uninstall <id> [--purge-data]       remove a package; keep data by default
  list                                list installed and built-in extensions
  plan [--json]                       print the manager's activation order
  graph [--json]                      print the declared service/dependency graph
  why <id>                            explain why an extension is or is not applied
  effects <id>                        list the declared effect surface of one extension
  reload <id>                         rebuild the host's view of one extension
  mount <file>                        apply a Cordis/profile patch to installed packages
  info <id>                           show one extension in detail
  enable <id>                         enable an extension
  disable <id>                        disable an extension
  versions <id>                      list installed versions and the active one
  reproduce <lock>                    reinstall exactly the locked versions
  update <path>                      install a new version and activate it
  rollback <id>                      activate the previous installed version
  retry <id>                         clear a persisted failure and reload
  quarantine <id> [--reason <text>]  move code to quarantine and disable it
  grant <id> <capability> [options]   grant a capability (--scope, --note)
  revoke <id> <capability>            revoke a capability
  capabilities                        list the capability vocabulary
  logs <id>                           show the audit and runtime logs for an id
  config <id> [set <json|file>|schema]
                                      read or write an extension's configuration
  metrics                             print call, event and subscriber counters
  providers                           list model and agent provider descriptors
  languages                           list declared language services
  integrations                        list declared external integrations
  language-check <id> <lang> <path>   run a language service's diagnostics tool
  integrate <id> <integration> [json] run an integration's tool or command
  market [query]                      search the Git and VS Code markets
  market install <id> [version]       install from the Git or VS Code market
  doctor                              check the store, hashes, dependencies and policy
  keygen <publisher> [--out <path>]   create an Ed25519 publisher key pair
  sign <path> --publisher <name> --key <file-or-base64>
                                      write package.sig over id, version and hash
  verify <path>                       verify a package signature against the trust store
  trust <publisher> <public-key>      trust a publisher key
  untrust <publisher>                 remove a trusted publisher
  publishers                          list trusted publishers
  registry add <name> <url>           add an official or private registry
  registry list                       list configured registries
  registry remove <name>              remove a registry
  search [query] [--registry <name>]  search configured registries

Global options:
  --root <path>   override the managed extension root ($BSH_EXTENSION_ROOT)
  --json          machine-readable output where supported

Exit codes: 0 success, 1 failure, 2 usage.";

/// Run the CLI and return the process exit code.
pub(crate) fn run(args: &[String]) -> i32 {
    let mut rest = Vec::new();
    let mut json = false;
    let mut root: Option<PathBuf> = None;
    let mut index = 0;
    while index < args.len() {
        let current = args[index].clone();
        if current == "--json" {
            json = true;
        } else if current == "--root" {
            index += 1;
            let Some(value) = args.get(index) else {
                eprintln!("--root needs a path");
                return 2;
            };
            root = Some(PathBuf::from(value));
        } else if let Some(value) = current.strip_prefix("--root=") {
            root = Some(PathBuf::from(value));
        } else {
            rest.push(current);
        }
        index += 1;
    }
    let Some(command) = rest.first().cloned() else {
        println!("{USAGE}");
        return 2;
    };
    if rest[1..]
        .iter()
        .any(|arg| arg == "--help" || arg == "-h" || arg == "help")
    {
        print!("{}", command_usage(&command));
        return 0;
    }
    let result = match command.as_str() {
        "help" | "--help" | "-h" => {
            println!("{USAGE}");
            return 0;
        }
        "new" => command_new(&rest[1..]),
        "validate" => command_validate(&rest[1..]),
        "migrate" => command_migrate(&rest[1..]),
        "hash" => command_hash(&rest[1..]),
        "build" | "package" => command_package(&rest[1..]),
        "test" => command_test(&rest[1..]),
        "mock" => command_mock(&rest[1..]),
        "install" => command_install(&rest[1..], root.clone()),
        "uninstall" => command_uninstall(&rest[1..], root.clone()),
        "list" => command_list(root.clone(), json),
        "plan" => command_plan(root.clone(), json),
        "graph" => command_graph(root.clone(), json),
        "why" => command_why(&rest[1..], root.clone(), json),
        "effects" => command_effects(&rest[1..], root.clone(), json),
        "reload" => command_reload(&rest[1..], root.clone(), json),
        "mount" => command_mount(&rest[1..], root.clone(), json),
        "info" => command_info(&rest[1..], root.clone(), json),
        "enable" | "disable" => command_toggle(&command, &rest[1..], root.clone()),
        "versions" => command_versions(&rest[1..], root.clone()),
        "reproduce" => command_reproduce(&rest[1..], root.clone()),
        "update" => command_install(&rest[1..], root.clone()),
        "rollback" => command_rollback(&rest[1..], root.clone()),
        "retry" => command_retry(&rest[1..], root.clone()),
        "quarantine" => command_quarantine(&rest[1..], root.clone()),
        "grant" => command_grant(&rest[1..], root.clone()),
        "revoke" => command_revoke(&rest[1..], root.clone()),
        "capabilities" => command_capabilities(),
        "logs" => command_logs(&rest[1..], root.clone()),
        "config" => command_config(&rest[1..], root.clone()),
        "doctor" => command_doctor(root.clone(), json),
        "metrics" => command_metrics(root.clone()),
        "providers" => command_providers(root.clone()),
        "languages" => command_languages(root.clone()),
        "integrations" => command_integrations(root.clone()),
        "language-check" => command_language_check(&rest[1..], root.clone()),
        "integrate" => command_integrate(&rest[1..], root.clone()),
        "market" => command_market(&rest[1..], root.clone()),
        "keygen" => command_keygen(&rest[1..]),
        "sign" => command_sign(&rest[1..]),
        "verify" => command_verify(&rest[1..], root.clone()),
        "trust" => command_trust(&rest[1..], root.clone()),
        "untrust" => command_untrust(&rest[1..], root.clone()),
        "publishers" => command_publishers(root.clone()),
        "registry" => command_registry(&rest[1..], root.clone()),
        "search" => command_search(&rest[1..], root.clone()),
        other => {
            eprintln!("unknown command {other:?}");
            println!("{USAGE}");
            return 2;
        }
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error}");
            1
        }
    }
}

/// The usage text for one command: its own line, or the whole block.
fn command_usage(command: &str) -> String {
    let header = format!("  {command}");
    for line in USAGE.lines() {
        let Some(rest) = line.strip_prefix(&header) else {
            continue;
        };
        if rest.starts_with(' ') {
            return format!("bsh ext {command}\n\n{line}\n");
        }
    }
    format!("{USAGE}\n")
}

fn config(root: Option<PathBuf>) -> HostConfig {
    let root = root
        .or_else(|| {
            std::env::var_os("BSH_EXTENSION_ROOT")
                .map(|raw| crate::settings::resolve_root_override(Some(raw), ".bos/bsh/extensions"))
        })
        .unwrap_or_else(|| crate::settings::dir().join("extensions"));
    HostConfig {
        root,
        workspace: std::env::current_dir().ok(),
        disabled: BTreeSet::new(),
        preset_allowed: None,
        memory: None,
    }
}

fn open_host(root: Option<PathBuf>) -> Result<ExtensionHost, Box<dyn std::error::Error>> {
    Ok(ExtensionHost::open(config(root))?)
}

fn one_argument(args: &[String], usage: &str) -> Result<String, String> {
    args.first()
        .cloned()
        .ok_or_else(|| format!("usage: {usage}"))
}

fn command_new(args: &[String]) -> Result<i32, String> {
    let id = one_argument(args, "bsh ext new <id> [--dir <path>] [--force]")?;
    let id = ExtensionId::parse(id).map_err(|error| error.to_string())?;
    let mut directory = PathBuf::from(id.as_str());
    let mut force = false;
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--dir" => {
                directory = PathBuf::from(
                    args.get(index + 1)
                        .ok_or_else(|| "--dir needs a path".to_string())?,
                );
                index += 2;
            }
            "--force" => {
                force = true;
                index += 1;
            }
            other => return Err(format!("unknown option {other:?}")),
        }
    }
    if directory.exists() && !force {
        return Err(format!(
            "{} already exists; pass --force to scaffold into it",
            directory.display()
        ));
    }
    std::fs::create_dir_all(directory.join("tools")).map_err(|error| error.to_string())?;
    std::fs::create_dir_all(directory.join("commands")).map_err(|error| error.to_string())?;
    let name = title_case(id.namespace());
    let manifest = format!(
        r#"schema_version = "2.0"

[extension]
id = "{id}"
name = "{name}"
version = "0.1.0"
description = "A BSH extension"

[compatibility]
host = ">=3.0.0, <4.0.0"
extension_api = "^1.0"

[runtime]
kind = "declarative"

[capabilities]
required = ["agent.tools.register"]

[[contribution]]
kind = "tool"
id = "echo"

[[contribution]]
kind = "command"
id = "refresh"

[resources]
max_execution_ms = 5000
"#
    );
    std::fs::write(directory.join(MANIFEST_FILE), manifest).map_err(|error| error.to_string())?;
    std::fs::write(
        directory.join("tools/echo.json"),
        r#"{
  "description": "Echo the arguments back to the model",
  "input_schema": {
    "type": "object",
    "properties": {}
  },
  "implementation": { "kind": "echo_arguments" }
}
"#,
    )
    .map_err(|error| error.to_string())?;
    std::fs::write(
        directory.join("commands/refresh.md"),
        "---\ndescription: Refresh the extension\n---\nRefresh the view.\n",
    )
    .map_err(|error| error.to_string())?;
    std::fs::write(
        directory.join("README.md"),
        format!(
            "# {name}\n\nA BSH extension. Run 'bsh ext validate {}' before installing it.\n",
            directory.display()
        ),
    )
    .map_err(|error| error.to_string())?;
    println!("created {} for {id}", directory.display());
    println!("next: bsh ext validate {}", directory.display());
    Ok(0)
}

fn title_case(raw: &str) -> String {
    raw.split(['-', '_'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut characters = part.chars();
            match characters.next() {
                Some(first) => {
                    let mut word = first.to_uppercase().to_string();
                    word.push_str(characters.as_str());
                    word
                }
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn command_migrate(args: &[String]) -> Result<i32, String> {
    let write = args.iter().any(|arg| arg == "--write");
    let positional: Vec<&String> = args
        .iter()
        .filter(|arg| arg.as_str() != "--write")
        .collect();
    let Some(raw) = positional.first() else {
        return Err("usage: bsh ext migrate <path> [--write]".to_string());
    };
    let path = PathBuf::from(raw.as_str());
    if write {
        let manifest = ferris_sdk::manifest_v2::write_migrated_package(&path)
            .map_err(|error| error.to_string())?;
        println!("migrated: {}", manifest.display());
        println!("backup:   {}", path.join("extension.toml.v1").display());
    } else {
        let manifest = ferris_sdk::manifest_v2::migrate_package_manifest(&path)
            .map_err(|error| error.to_string())?;
        print!("{}", manifest.to_toml().map_err(|error| error.to_string())?);
    }
    Ok(0)
}

fn command_validate(args: &[String]) -> Result<i32, String> {
    let path = PathBuf::from(one_argument(args, "bsh ext validate <path>")?);
    let package = Package::load(&path, ExtensionSource::Development, TrustLevel::Local)
        .map_err(|error| error.to_string())?;
    println!("id:      {}", package.manifest.extension.id);
    println!("version: {}", package.manifest.extension.version);
    println!("runtime: {}", package.manifest.runtime.kind);
    if let Ok(v2) = ferris_sdk::manifest_v2::ManifestV2::load(&path) {
        println!("schema:  {}", v2.schema_version);
        println!("contributions: {}", v2.contributions.len());
    }
    if package.hash.is_empty() {
        println!("hash:    (not computed while the manifest is invalid)");
    } else {
        println!("hash:    {}", package.hash);
        // The market index must carry the commit's digest. Name it when the
        // checkout differs, so a publisher cannot paste the wrong one.
        if let Ok(committed) = package_hash_at_rev(&path, "HEAD")
            && committed != package.hash
        {
            println!("commit:  {committed} (a market index must carry this one)");
        }
    }
    for warning in &package.report.warnings {
        println!("warning: {warning}");
    }
    for error in &package.report.errors {
        println!("error:   {error}");
    }
    let mut valid = package.report.is_valid();
    if valid && let Err(error) = validate_runtime(&package) {
        println!("error:   {error}");
        valid = false;
    }
    if valid {
        println!("valid");
        Ok(0)
    } else {
        println!("invalid");
        Ok(1)
    }
}

/// A throwaway advisory policy for validation paths.
fn validation_policy() -> std::sync::Arc<ferris_sdk::capability::PolicyEngine> {
    let dir = std::env::temp_dir().join(format!("bsh-ext-validate-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    std::sync::Arc::new(
        ferris_sdk::capability::PolicyEngine::open(
            dir.join("grants.toml"),
            dir.join("audit.jsonl"),
            ferris_sdk::capability::PolicyMode::Advisory,
        )
        .expect("a validation policy opens"),
    )
}

/// Load the runtime's contribution files without activating anything.
fn validate_runtime(package: &Package) -> Result<(), String> {
    match package.manifest.runtime.kind {
        RuntimeKind::Declarative => DeclarativeRuntime::new(&package.root, &package.manifest)
            .map(|_| ())
            .map_err(|error| error.to_string()),
        RuntimeKind::Process => {
            ProcessRuntime::new(&package.manifest, &package.root)
                .map_err(|error| error.to_string())?;
            load_contributions(&package.root, &package.manifest)
                .map(|_| ())
                .map_err(|error| error.to_string())
        }
        RuntimeKind::Mcp => McpRuntime::new(
            &package.manifest,
            &package.root,
            "{}".to_string(),
            validation_policy(),
            TrustLevel::Local,
            ferris_sdk::events::EventBus::new(),
        )
        .map(|_| ())
        .map_err(|error| error.to_string()),
        RuntimeKind::Extism => {
            let entry = package
                .manifest
                .runtime
                .entry
                .as_deref()
                .ok_or_else(|| "runtime.entry is missing".to_string())?;
            if !package.root.join(entry).is_file() {
                return Err(format!("runtime.entry {entry} is missing"));
            }
            ferris_sdk::host_runtime::load_tool_descriptors(&package.root, &package.manifest)
                .map_err(|error| error.to_string())?;
            load_contributions(&package.root, &package.manifest)
                .map(|_| ())
                .map_err(|error| error.to_string())
        }
        RuntimeKind::WasmComponent => {
            let entry = package
                .manifest
                .runtime
                .entry
                .as_deref()
                .ok_or_else(|| "runtime.entry is missing".to_string())?;
            if !package.root.join(entry).is_file() {
                return Err(format!("runtime.entry {entry} is missing"));
            }
            load_contributions(&package.root, &package.manifest)
                .map(|_| ())
                .map_err(|error| error.to_string())
        }
        RuntimeKind::Cordis => {
            let entry = package
                .manifest
                .runtime
                .entry
                .as_deref()
                .ok_or_else(|| "runtime.entry is missing".to_string())?;
            if !package.root.join(entry).is_file() {
                return Err(format!("runtime.entry {entry} is missing"));
            }
            if agent::extensions::bridge::find_interpreter().is_none() {
                return Err("the Cordis runtime needs a Node interpreter".to_string());
            }
            load_contributions(&package.root, &package.manifest)
                .map(|_| ())
                .map_err(|error| error.to_string())
        }
        RuntimeKind::Vscode => {
            let entry = package
                .manifest
                .runtime
                .entry
                .as_deref()
                .ok_or_else(|| "runtime.entry is missing".to_string())?;
            if !package.root.join(entry).is_file() {
                return Err(format!("runtime.entry {entry} is missing"));
            }
            #[cfg(unix)]
            {
                ferris_sdk::host_runtime::vscode::VscodeRuntime::new(
                    &package.manifest,
                    &package.root,
                    &std::env::temp_dir().join("bsh-ext-validate-vscode"),
                    None,
                )
                .map(|_| ())
                .map_err(|error| error.to_string())
            }
            #[cfg(not(unix))]
            {
                Err("the VS Code runtime needs a Unix host".to_string())
            }
        }
        RuntimeKind::Builtin => Err(
            "the builtin runtime is linked into the host; a package may not claim it".to_string(),
        ),
    }
}

fn command_hash(args: &[String]) -> Result<i32, String> {
    let mut path: Option<PathBuf> = None;
    let mut rev: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--rev" => {
                rev = Some(
                    args.get(index + 1)
                        .ok_or_else(|| "--rev needs a revision".to_string())?
                        .clone(),
                );
                index += 2;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option {other:?}"));
            }
            other => {
                if path.is_some() {
                    return Err("bsh ext hash takes one path".to_string());
                }
                path = Some(PathBuf::from(other));
                index += 1;
            }
        }
    }
    let path = path.ok_or_else(|| "usage: bsh ext hash <path> [--rev <rev>]".to_string())?;
    let hash = match &rev {
        Some(rev) => package_hash_at_rev(&path, rev),
        None => package_hash(&path),
    }
    .map_err(|error| error.to_string())?;
    println!("{hash}");
    Ok(0)
}

fn command_install(args: &[String], root: Option<PathBuf>) -> Result<i32, String> {
    let mut spec = one_argument(args, "bsh ext install <path|archive|git+url>")?;
    let store = ExtensionStore::open(config(root).root).map_err(|error| error.to_string())?;
    let mut registry: Option<String> = None;
    let mut requested_version: Option<String> = None;
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--registry" => {
                registry = Some(
                    args.get(index + 1)
                        .ok_or_else(|| "--registry needs a name or URL".to_string())?
                        .clone(),
                );
                spec = args
                    .get(index + 2)
                    .cloned()
                    .ok_or_else(|| "--registry needs a package id".to_string())?;
                index += 3;
            }
            "--version" => {
                requested_version = Some(
                    args.get(index + 1)
                        .ok_or_else(|| "--version needs a value".to_string())?
                        .clone(),
                );
                index += 2;
            }
            other => return Err(format!("unknown option {other:?}")),
        }
    }
    let fetched = match registry {
        Some(registry) => {
            let url = if registry.starts_with("http://") || registry.starts_with("https://") {
                registry
            } else {
                RegistryList::load(&store.state_root())
                    .map_err(|error| error.to_string())?
                    .registries
                    .get(&registry)
                    .map(|entry| entry.url.clone())
                    .ok_or_else(|| format!("unknown registry {registry:?}"))?
            };
            let (id, version) = match spec.split_once('@') {
                Some((id, version)) => (id.to_string(), Some(version.to_string())),
                None => (spec, requested_version),
            };
            sources::fetch_index_package(&url, &id, version.as_deref(), &store.cache_root())
                .map_err(|error| error.to_string())?
        }
        None => sources::resolve(&spec, &store.cache_root()).map_err(|error| error.to_string())?,
    };
    let candidate = Package::load(&fetched.root, fetched.origin.clone(), TrustLevel::Local)
        .map_err(|error| error.to_string())?;
    if !candidate.report.is_valid() {
        return Err(format!(
            "manifest is invalid: {}",
            candidate.error_message()
        ));
    }
    validate_runtime(&candidate)?;
    let (installed, _) = store.scan_installed().map_err(|error| error.to_string())?;
    let mut available = installed;
    available.push(candidate.clone());
    let roots = vec![candidate.id().clone()];
    if let Err(error) = resolver::resolve(&available, &roots) {
        return Err(format!("dependencies do not resolve: {error}"));
    }
    let manager = crate::extension::framework::manager_for(store.root().to_path_buf(), None)
        .map_err(|error| error.to_string())?;
    let package = manager
        .install_package(&fetched.root, fetched.origin.clone())
        .map_err(|error| error.to_string())?;
    println!("installed {} {}", package.id(), package.version());
    println!("source:  {}", fetched.origin.label());
    println!("hash:    {}", package.hash);
    println!("path:    {}", package.root.display());
    Ok(0)
}

fn command_uninstall(args: &[String], root: Option<PathBuf>) -> Result<i32, String> {
    let id = ExtensionId::parse(one_argument(args, "bsh ext uninstall <id> [--purge-data]")?)
        .map_err(|error| error.to_string())?;
    let purge = args.iter().any(|arg| arg == "--purge-data");
    let manager = crate::extension::framework::manager_for(config(root).root, None)
        .map_err(|error| error.to_string())?;
    manager
        .uninstall(id.as_str(), purge)
        .map_err(|error| error.to_string())?;
    println!(
        "uninstalled {id}{}",
        if purge { " and purged its data" } else { "" }
    );
    Ok(0)
}

fn command_list(root: Option<PathBuf>, json: bool) -> Result<i32, String> {
    let host = open_host(root).map_err(|error| error.to_string())?;
    let statuses = host.statuses();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&statuses).unwrap_or_default()
        );
        return Ok(0);
    }
    println!("root: {}", host.root().display());
    println!(
        "{:<34} {:<10} {:<12} {:<10} {:<8} TOOLS",
        "ID", "VERSION", "STATE", "TRUST", "APPLIED"
    );
    for status in statuses {
        println!(
            "{:<34} {:<10} {:<12} {:<10} {:<8} {}",
            status.id,
            status.version,
            status.state.as_str(),
            status.trust,
            if status.applied { "yes" } else { "no" },
            status.tools.join(", ")
        );
    }
    Ok(0)
}

fn command_plan(root: Option<PathBuf>, json: bool) -> Result<i32, String> {
    let manager = crate::extension::framework::manager_for(config(root).root, None)
        .map_err(|error| error.to_string())?;
    let plan = manager.plan().map_err(|error| error.to_string())?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "order": plan.order }))
                .unwrap_or_default()
        );
    } else if plan.order.is_empty() {
        println!("no installed extensions");
    } else {
        for (index, id) in plan.order.iter().enumerate() {
            println!("{}. {id}", index + 1);
        }
    }
    Ok(0)
}

fn command_graph(root: Option<PathBuf>, json: bool) -> Result<i32, String> {
    let host = open_host(root).map_err(|error| error.to_string())?;
    let graph = host.graph();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&graph).unwrap_or_default()
        );
        return Ok(0);
    }
    println!(
        "{:<34} {:<12} {:<10} {:<8} PROVIDES -> REQUIRES",
        "ID", "STATE", "RUNTIME", "APPLIED"
    );
    for node in graph {
        println!(
            "{:<34} {:<12} {:<10} {:<8} {} -> {}",
            node.id,
            node.state,
            node.runtime,
            if node.applied { "yes" } else { "no" },
            node.provides.join(", "),
            node.requires.join(", ")
        );
    }
    Ok(0)
}

fn command_why(args: &[String], root: Option<PathBuf>, json: bool) -> Result<i32, String> {
    let id = one_argument(args, "bsh ext why <id>")?;
    let host = open_host(root).map_err(|error| error.to_string())?;
    let Some(why) = host.why(&id) else {
        return Err(format!("extension {id} is not installed"));
    };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "id": id, "why": why }))
                .unwrap_or_default()
        );
        return Ok(0);
    }
    println!("{id}: {why}");
    Ok(0)
}

fn command_mount(args: &[String], root: Option<PathBuf>, json: bool) -> Result<i32, String> {
    let path = one_argument(args, "bsh ext mount <file>")?;
    let mut host = open_host(root).map_err(|error| error.to_string())?;
    let mounted = host
        .mount_profile(Path::new(&path))
        .map_err(|error| error.to_string())?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "mounted": mounted }))
                .unwrap_or_default()
        );
    } else if mounted.is_empty() {
        println!("no installed package matched the profile rows");
    } else {
        for id in mounted {
            println!("{id}: mounted");
        }
    }
    Ok(0)
}

fn command_effects(args: &[String], root: Option<PathBuf>, json: bool) -> Result<i32, String> {
    let id = one_argument(args, "bsh ext effects <id>")?;
    let host = open_host(root).map_err(|error| error.to_string())?;
    let Some(node) = host.graph().into_iter().find(|node| node.id == id) else {
        return Err(format!("extension {id} is not installed"));
    };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&node.effects).unwrap_or_default()
        );
        return Ok(0);
    }
    for effect in node.effects {
        println!("{effect}");
    }
    Ok(0)
}

fn command_reload(args: &[String], root: Option<PathBuf>, json: bool) -> Result<i32, String> {
    let id = one_argument(args, "bsh ext reload <id>")?;
    let mut host = open_host(root).map_err(|error| error.to_string())?;
    host.retry(&id).map_err(|error| error.to_string())?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "id": id, "reloaded": true }))
                .unwrap_or_default()
        );
    } else {
        println!("{id}: reloaded");
    }
    Ok(0)
}

fn command_info(args: &[String], root: Option<PathBuf>, json: bool) -> Result<i32, String> {
    let id = one_argument(args, "bsh ext info <id>")?;
    let host = open_host(root).map_err(|error| error.to_string())?;
    let Some(status) = host.statuses().into_iter().find(|status| status.id == id) else {
        return Err(format!("extension {id} is not installed"));
    };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&status).unwrap_or_default()
        );
        return Ok(0);
    }
    print_status(&status);
    Ok(0)
}

fn print_status(status: &ExtensionStatus) {
    println!("id:          {}", status.id);
    println!("name:        {}", status.name);
    println!("version:     {}", status.version);
    println!("runtime:     {}", status.runtime);
    println!("trust:       {}", status.trust);
    println!("source:      {}", status.source);
    println!("root:        {}", status.root);
    println!(
        "hash:        {}",
        if status.hash.is_empty() {
            "(built-in)"
        } else {
            &status.hash
        }
    );
    println!("signature:   {}", status.signature);
    if let Some(publisher) = &status.publisher {
        println!("publisher:   {publisher}");
    }
    println!("state:       {}", status.state);
    println!("health:      {}", status.health.as_str());
    println!("configured:  {}", status.configured);
    println!("applied:     {}", status.applied);
    if !status.tools.is_empty() {
        println!("tools:       {}", status.tools.join(", "));
    }
    if !status.commands.is_empty() {
        println!("commands:    {}", status.commands.join(", "));
    }
    if !status.panels.is_empty() {
        println!("panels:      {}", status.panels.join(", "));
    }
    if !status.dependencies.is_empty() {
        println!("depends on:  {}", status.dependencies.join(", "));
    }
    if let Some(error) = &status.error {
        println!("error:       {error}");
    }
    for capability in &status.capabilities {
        let decision = if capability.allowed {
            capability
                .scope
                .as_deref()
                .map(|scope| format!("allowed ({scope})"))
                .unwrap_or_else(|| "allowed".to_string())
        } else {
            format!(
                "denied ({})",
                capability.reason.as_deref().unwrap_or("no reason")
            )
        };
        println!(
            "capability:  {} [{}] {decision}",
            capability.capability, capability.risk
        );
    }
}

fn command_toggle(command: &str, args: &[String], root: Option<PathBuf>) -> Result<i32, String> {
    let id = ExtensionId::parse(one_argument(args, "bsh ext enable|disable <id>")?)
        .map_err(|error| error.to_string())?;
    let manager = crate::extension::framework::manager_for(config(root).root, None)
        .map_err(|error| error.to_string())?;
    let enabled = command == "enable";
    manager
        .set_enabled(id.as_str(), enabled)
        .map_err(|error| error.to_string())?;
    println!("{command}d {id}");
    Ok(0)
}

fn command_grant(args: &[String], root: Option<PathBuf>) -> Result<i32, String> {
    let id = ExtensionId::parse(args.first().ok_or_else(|| {
        "usage: bsh ext grant <id> <capability> [--scope s] [--note n]".to_string()
    })?)
    .map_err(|error| error.to_string())?;
    let capability: Capability = args
        .get(1)
        .ok_or_else(|| "usage: bsh ext grant <id> <capability> [--scope s] [--note n]".to_string())?
        .parse()
        .map_err(|error: ferris_sdk::types::ExtensionError| error.to_string())?;
    let mut scope = default_scope(capability);
    let mut note = None;
    let mut index = 2;
    while index < args.len() {
        match args[index].as_str() {
            "--scope" => {
                let raw = args
                    .get(index + 1)
                    .ok_or_else(|| "--scope needs a value".to_string())?;
                scope = raw
                    .parse::<GrantScope>()
                    .map_err(|error| error.to_string())?;
                index += 2;
            }
            "--note" => {
                note = Some(
                    args.get(index + 1)
                        .ok_or_else(|| "--note needs a value".to_string())?
                        .clone(),
                );
                index += 2;
            }
            other => return Err(format!("unknown option {other:?}")),
        }
    }
    let host = open_host(root).map_err(|error| error.to_string())?;
    host.policy()
        .grant(id.as_str(), capability, scope.clone(), note)
        .map_err(|error| error.to_string())?;
    println!("granted {capability} to {id} ({scope})");
    Ok(0)
}

fn default_scope(capability: Capability) -> GrantScope {
    match capability {
        Capability::WorkspaceRead | Capability::WorkspaceWrite => GrantScope::Workspace,
        _ => GrantScope::Any,
    }
}

fn command_revoke(args: &[String], root: Option<PathBuf>) -> Result<i32, String> {
    let id = ExtensionId::parse(
        args.first()
            .ok_or_else(|| "usage: bsh ext revoke <id> <capability>".to_string())?,
    )
    .map_err(|error| error.to_string())?;
    let capability: Capability = args
        .get(1)
        .ok_or_else(|| "usage: bsh ext revoke <id> <capability>".to_string())?
        .parse()
        .map_err(|error: ferris_sdk::types::ExtensionError| error.to_string())?;
    let host = open_host(root).map_err(|error| error.to_string())?;
    let removed = host
        .policy()
        .revoke(id.as_str(), capability)
        .map_err(|error| error.to_string())?;
    println!(
        "{} {capability} from {id}",
        if removed { "revoked" } else { "no grant for" }
    );
    Ok(0)
}

fn command_capabilities() -> Result<i32, String> {
    println!("{:<26} {:<10} DESCRIPTION", "CAPABILITY", "RISK");
    for capability in Capability::ALL {
        println!(
            "{:<26} {:<10} {}",
            capability.as_str(),
            capability.risk().as_str(),
            capability.description()
        );
    }
    Ok(0)
}

fn command_logs(args: &[String], root: Option<PathBuf>) -> Result<i32, String> {
    let id = ExtensionId::parse(one_argument(args, "bsh ext logs <id>")?)
        .map_err(|error| error.to_string())?;
    let store = ExtensionStore::open(config(root).root).map_err(|error| error.to_string())?;
    let audit = store.audit_path();
    if audit.is_file() {
        let text = std::fs::read_to_string(&audit).map_err(|error| error.to_string())?;
        let needle = format!("\"extension\":\"{id}\"");
        let mut printed = 0usize;
        for line in text.lines().rev() {
            if line.contains(&needle) {
                println!("{line}");
                printed += 1;
                if printed >= 200 {
                    break;
                }
            }
        }
        if printed == 0 {
            println!("no audit entries for {id}");
        }
    } else {
        println!("no audit log yet at {}", audit.display());
    }
    let directory = store.log_dir(&id);
    if directory.is_dir()
        && let Ok(entries) = std::fs::read_dir(&directory)
    {
        let mut files: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_file())
            .collect();
        files.sort();
        for file in files {
            if let Ok(text) = std::fs::read_to_string(&file) {
                println!("--- {} ---", file.display());
                let lines: Vec<&str> = text.lines().collect();
                for line in lines
                    .iter()
                    .rev()
                    .take(200)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                {
                    println!("{line}");
                }
            }
        }
    }
    Ok(0)
}

fn command_doctor(root: Option<PathBuf>, json: bool) -> Result<i32, String> {
    let host = open_host(root).map_err(|error| error.to_string())?;
    let report: DiagnosticsReport = host.doctor();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_default()
        );
        return Ok(
            if report.issues.iter().any(|issue| issue.severity == "error") {
                1
            } else {
                0
            },
        );
    }
    println!(
        "host:      {} (extension API {})",
        report.host_version, report.extension_api
    );
    println!("root:      {}", report.root);
    println!("extensions: {}", report.extensions.len());
    for issue in &report.issues {
        match &issue.extension {
            Some(extension) => println!("{:<8} {extension}: {}", issue.severity, issue.message),
            None => println!("{:<8} {}", issue.severity, issue.message),
        }
    }
    let errors = report
        .issues
        .iter()
        .filter(|issue| issue.severity == "error")
        .count();
    let warnings = report
        .issues
        .iter()
        .filter(|issue| issue.severity == "warning")
        .count();
    println!("{errors} error(s), {warnings} warning(s)");
    Ok(if errors > 0 { 1 } else { 0 })
}

fn command_keygen(args: &[String]) -> Result<i32, String> {
    let publisher = one_argument(args, "bsh ext keygen <publisher> [--out <path>]")?;
    let mut output = PathBuf::from(format!("{publisher}.key"));
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--out" => {
                output = PathBuf::from(
                    args.get(index + 1)
                        .ok_or_else(|| "--out needs a path".to_string())?,
                );
                index += 2;
            }
            other => return Err(format!("unknown option {other:?}")),
        }
    }
    let (secret, public) = generate_key();
    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    std::fs::write(&output, format!("{secret}\n")).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&output, std::fs::Permissions::from_mode(0o600));
    }
    println!("publisher: {publisher}");
    println!("secret:    {} (keep it private)", output.display());
    println!("public:    {public}");
    println!("next:      bsh ext trust {publisher} {public}");
    Ok(0)
}

fn command_sign(args: &[String]) -> Result<i32, String> {
    let path = PathBuf::from(one_argument(
        args,
        "bsh ext sign <path> --publisher <name> --key <file-or-base64>",
    )?);
    let mut publisher = None;
    let mut key = None;
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--publisher" => {
                publisher = Some(
                    args.get(index + 1)
                        .ok_or_else(|| "--publisher needs a name".to_string())?
                        .clone(),
                );
                index += 2;
            }
            "--key" => {
                key = Some(
                    args.get(index + 1)
                        .ok_or_else(|| "--key needs a file or base64 seed".to_string())?
                        .clone(),
                );
                index += 2;
            }
            other => return Err(format!("unknown option {other:?}")),
        }
    }
    let publisher = publisher.ok_or_else(|| "--publisher is required".to_string())?;
    let key = key.ok_or_else(|| "--key is required".to_string())?;
    let key = if std::path::Path::new(&key).is_file() {
        std::fs::read_to_string(&key)
            .map_err(|error| error.to_string())?
            .trim()
            .to_string()
    } else {
        key
    };
    let signature = sign_package(&path, &publisher, &key).map_err(|error| error.to_string())?;
    println!("signed {publisher}");
    println!("algorithm: {}", signature.algorithm);
    println!("public:    {}", signature.public_key);
    Ok(0)
}

fn command_verify(args: &[String], root: Option<PathBuf>) -> Result<i32, String> {
    let path = PathBuf::from(one_argument(args, "bsh ext verify <path>")?);
    let manifest =
        ferris_sdk::manifest_v2::load_package_manifest(&path).map_err(|error| error.to_string())?;
    let hash = package_hash(&path).map_err(|error| error.to_string())?;
    let store = ExtensionStore::open(config(root).root).map_err(|error| error.to_string())?;
    let trust = TrustStore::load(store.trust_path()).map_err(|error| error.to_string())?;
    let verification = verify_package(
        &path,
        manifest.id().as_str(),
        &manifest.version().to_string(),
        &hash,
        &trust,
    );
    println!("signature: {}", verification.label());
    match &verification {
        SignatureVerification::Verified { publisher } => println!("publisher: {publisher}"),
        SignatureVerification::Untrusted { publisher, reason } => {
            println!("publisher: {publisher}");
            println!("reason:    {reason}");
        }
        SignatureVerification::Invalid { reason } => println!("reason:    {reason}"),
        SignatureVerification::Missing => {}
    }
    Ok(
        if matches!(verification, SignatureVerification::Invalid { .. }) {
            1
        } else {
            0
        },
    )
}

fn command_trust(args: &[String], root: Option<PathBuf>) -> Result<i32, String> {
    let publisher = one_argument(args, "bsh ext trust <publisher> <public-key>")?;
    let public_key = args
        .get(1)
        .ok_or_else(|| "usage: bsh ext trust <publisher> <public-key>".to_string())?
        .clone();
    let note = args
        .windows(2)
        .find(|pair| pair[0] == "--note")
        .map(|pair| pair[1].clone());
    let store = ExtensionStore::open(config(root).root).map_err(|error| error.to_string())?;
    let mut trust = TrustStore::load(store.trust_path()).map_err(|error| error.to_string())?;
    trust
        .trust(&publisher, &public_key, note)
        .map_err(|error| error.to_string())?;
    println!("trusted {publisher}");
    Ok(0)
}

fn command_untrust(args: &[String], root: Option<PathBuf>) -> Result<i32, String> {
    let publisher = one_argument(args, "bsh ext untrust <publisher>")?;
    let store = ExtensionStore::open(config(root).root).map_err(|error| error.to_string())?;
    let mut trust = TrustStore::load(store.trust_path()).map_err(|error| error.to_string())?;
    let removed = trust
        .revoke(&publisher)
        .map_err(|error| error.to_string())?;
    println!(
        "{} {publisher}",
        if removed { "untrusted" } else { "no trust for" }
    );
    Ok(0)
}

fn command_publishers(root: Option<PathBuf>) -> Result<i32, String> {
    let store = ExtensionStore::open(config(root).root).map_err(|error| error.to_string())?;
    let trust = TrustStore::load(store.trust_path()).map_err(|error| error.to_string())?;
    let publishers = trust.publishers();
    if publishers.is_empty() {
        println!("no trusted publishers");
        return Ok(0);
    }
    for (name, publisher) in publishers {
        println!("{name}\t{}", publisher.public_key);
    }
    Ok(0)
}

fn command_versions(args: &[String], root: Option<PathBuf>) -> Result<i32, String> {
    let id = ExtensionId::parse(one_argument(args, "bsh ext versions <id>")?)
        .map_err(|error| error.to_string())?;
    let manager = crate::extension::framework::manager_for(config(root).root, None)
        .map_err(|error| error.to_string())?;
    let versions = manager
        .versions(id.as_str())
        .map_err(|error| error.to_string())?;
    let active = manager
        .active_version(id.as_str())
        .map_err(|error| error.to_string())?;
    for version in versions {
        println!(
            "{version}{}",
            if active.as_deref() == Some(version.as_str()) {
                " (active)"
            } else {
                ""
            }
        );
    }
    Ok(0)
}

fn command_rollback(args: &[String], root: Option<PathBuf>) -> Result<i32, String> {
    let id = ExtensionId::parse(one_argument(args, "bsh ext rollback <id>")?)
        .map_err(|error| error.to_string())?;
    let manager = crate::extension::framework::manager_for(config(root).root, None)
        .map_err(|error| error.to_string())?;
    let target = manager
        .rollback(id.as_str())
        .map_err(|error| error.to_string())?;
    println!("activated {id} {target}");
    Ok(0)
}

fn command_retry(args: &[String], root: Option<PathBuf>) -> Result<i32, String> {
    let id = ExtensionId::parse(one_argument(args, "bsh ext retry <id>")?)
        .map_err(|error| error.to_string())?;
    let config = config(root);
    let manager = crate::extension::framework::manager_for(config.root.clone(), None)
        .map_err(|error| error.to_string())?;
    manager
        .clear_failure(id.as_str())
        .map_err(|error| error.to_string())?;
    let mut host = ExtensionHost::open(config).map_err(|error| error.to_string())?;
    host.retry(id.as_str()).map_err(|error| error.to_string())?;
    let status = host
        .statuses()
        .into_iter()
        .find(|status| status.id == id.as_str())
        .ok_or_else(|| format!("{id} is not installed"))?;
    if let Some(error) = status.error {
        println!("{id} failed: {error}");
        return Ok(1);
    }
    println!("{id} {}", status.state.as_str());
    Ok(0)
}
fn command_quarantine(args: &[String], root: Option<PathBuf>) -> Result<i32, String> {
    let id = ExtensionId::parse(one_argument(args, "bsh ext quarantine <id>")?)
        .map_err(|error| error.to_string())?;
    let reason = args
        .windows(2)
        .find(|pair| pair[0] == "--reason")
        .map(|pair| pair[1].clone())
        .unwrap_or_else(|| "reader requested".to_string());
    let manager = crate::extension::framework::manager_for(config(root).root, None)
        .map_err(|error| error.to_string())?;
    let destination = manager
        .quarantine(id.as_str(), &reason)
        .map_err(|error| error.to_string())?;
    println!("quarantined {id} at {}", destination.display());
    Ok(0)
}

fn command_registry(args: &[String], root: Option<PathBuf>) -> Result<i32, String> {
    let action = args
        .first()
        .cloned()
        .ok_or_else(|| "usage: bsh ext registry add|list|remove ...".to_string())?;
    let store = ExtensionStore::open(config(root).root).map_err(|error| error.to_string())?;
    let mut registries =
        RegistryList::load(&store.state_root()).map_err(|error| error.to_string())?;
    match action.as_str() {
        "add" => {
            let name = args
                .get(1)
                .ok_or_else(|| "usage: bsh ext registry add <name> <url>".to_string())?;
            let url = args
                .get(2)
                .ok_or_else(|| "usage: bsh ext registry add <name> <url>".to_string())?;
            registries.add(name, url);
            registries
                .save(&store.state_root())
                .map_err(|error| error.to_string())?;
            println!("added registry {name} -> {url}");
        }
        "list" => {
            if registries.registries.is_empty() {
                println!("no registries");
            }
            for (name, registry) in registries.registries {
                println!("{name}\t{}", registry.url);
            }
        }
        "remove" => {
            let name = args
                .get(1)
                .ok_or_else(|| "usage: bsh ext registry remove <name>".to_string())?;
            registries.registries.remove(name);
            registries
                .save(&store.state_root())
                .map_err(|error| error.to_string())?;
            println!("removed registry {name}");
        }
        other => return Err(format!("unknown registry action {other:?}")),
    }
    Ok(0)
}

fn command_search(args: &[String], root: Option<PathBuf>) -> Result<i32, String> {
    let query = args
        .first()
        .filter(|value| !value.starts_with("--"))
        .cloned()
        .unwrap_or_default();
    let only = args
        .windows(2)
        .find(|pair| pair[0] == "--registry")
        .map(|pair| pair[1].clone());
    let store = ExtensionStore::open(config(root).root).map_err(|error| error.to_string())?;
    let registries = RegistryList::load(&store.state_root()).map_err(|error| error.to_string())?;
    let mut found = 0usize;
    for (name, registry) in registries.registries {
        if only.as_deref().is_some_and(|only| only != name) {
            continue;
        }
        let index = sources::fetch_index(&registry.url).map_err(|error| error.to_string())?;
        for package in index.packages {
            if !query.is_empty()
                && !package.id.contains(&query)
                && !package
                    .name
                    .as_deref()
                    .is_some_and(|name| name.contains(&query))
            {
                continue;
            }
            println!(
                "{}\t{}\t{}\t{}",
                package.id,
                package.version,
                package.name.unwrap_or_default(),
                package.description.unwrap_or_default()
            );
            found += 1;
        }
    }
    if found == 0 {
        println!("no matching packages");
    }
    Ok(0)
}

fn command_package(args: &[String]) -> Result<i32, String> {
    let path = PathBuf::from(one_argument(args, "bsh ext build <path> [--out <dir>]")?);
    let mut out = path.join("dist");
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--out" => {
                out = PathBuf::from(
                    args.get(index + 1)
                        .ok_or_else(|| "--out needs a directory".to_string())?,
                );
                index += 2;
            }
            other => return Err(format!("unknown option {other:?}")),
        }
    }
    let package = Package::load(&path, ExtensionSource::Development, TrustLevel::Local)
        .map_err(|error| error.to_string())?;
    if !package.report.is_valid() {
        return Err(format!("manifest is invalid: {}", package.error_message()));
    }
    validate_runtime(&package)?;
    let hash = package_hash(&path).map_err(|error| error.to_string())?;
    std::fs::create_dir_all(&out).map_err(|error| error.to_string())?;
    let archive_path = out.join(format!("{}-{}.tar.gz", package.id(), package.version()));
    let temporary = archive_path.with_extension("tar.gz.tmp");
    let file = std::fs::File::create(&temporary).map_err(|error| error.to_string())?;
    let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::best());
    let mut builder = tar::Builder::new(encoder);
    let prefix = format!("{}-{}", package.id(), package.version());
    append_tree(&mut builder, &path, Path::new(&prefix)).map_err(|error| error.to_string())?;
    let encoder = builder.into_inner().map_err(|error| error.to_string())?;
    encoder.finish().map_err(|error| error.to_string())?;
    std::fs::rename(&temporary, &archive_path).map_err(|error| error.to_string())?;
    println!("built {}", archive_path.display());
    println!("hash:  {hash}");
    Ok(0)
}

fn append_tree(
    builder: &mut tar::Builder<flate2::write::GzEncoder<std::fs::File>>,
    source: &Path,
    archive: &Path,
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if is_ignored(&path) {
            continue;
        }
        let relative = archive.join(name.as_ref());
        let metadata = entry.metadata()?;
        if metadata.is_dir() {
            builder.append_dir(&relative, &path)?;
            append_tree(builder, &path, &relative)?;
        } else if metadata.is_file() {
            builder.append_path_with_name(&path, &relative)?;
        }
    }
    Ok(())
}

fn command_test(args: &[String]) -> Result<i32, String> {
    let path = PathBuf::from(one_argument(args, "bsh ext test <path>")?);
    let package = Package::load(&path, ExtensionSource::Development, TrustLevel::Local)
        .map_err(|error| error.to_string())?;
    if !package.report.is_valid() {
        println!("invalid: {}", package.error_message());
        return Ok(1);
    }
    validate_runtime(&package)?;
    println!("valid {}", package.id());
    println!("version: {}", package.version());
    println!("runtime: {}", package.manifest.runtime.kind);
    println!("tools: {}", package.manifest.contributes.tools.len());
    println!("commands: {}", package.manifest.contributes.commands.len());
    println!("panels: {}", package.manifest.contributes.panels.len());
    println!(
        "workflows: {}",
        package.manifest.contributes.workflows.len()
    );
    Ok(0)
}

fn command_mock(args: &[String]) -> Result<i32, String> {
    let path = PathBuf::from(
        args.first()
            .ok_or_else(|| "usage: bsh ext mock <path> [tool] [json]".to_string())?,
    );
    let package = Package::load(&path, ExtensionSource::Development, TrustLevel::Local)
        .map_err(|error| error.to_string())?;
    if !package.report.is_valid() {
        return Err(format!("invalid: {}", package.error_message()));
    }
    let tool = args.get(1).cloned();
    let arguments = args
        .get(2)
        .map(|text| {
            serde_json::from_str::<serde_json::Value>(text)
                .map_err(|error| format!("arguments are not JSON: {error}"))
        })
        .transpose()?
        .unwrap_or_else(|| serde_json::json!({}));
    let root = std::env::temp_dir().join(format!(
        "bsh-ext-mock-{}-{}",
        std::process::id(),
        crate::settings::unix_now()
    ));
    let data_root = root.join("data");
    std::fs::create_dir_all(&data_root).map_err(|error| error.to_string())?;
    let policy = std::sync::Arc::new(
        ferris_sdk::capability::PolicyEngine::open(
            root.join("grants.toml"),
            root.join("audit.jsonl"),
            ferris_sdk::capability::PolicyMode::Enforce,
        )
        .map_err(|error| error.to_string())?,
    );
    for capability in Capability::ALL {
        policy
            .grant(package.id().as_str(), capability, GrantScope::Any, None)
            .map_err(|error| error.to_string())?;
    }
    let events = std::sync::Arc::new(ferris_sdk::events::EventBus::new());
    let id = package.id().clone();
    let config = serde_json::json!({ "mock": true }).to_string();
    let runtime: std::sync::Arc<dyn ferris_sdk::host_runtime::Runtime> =
        match package.manifest.runtime.kind {
            RuntimeKind::Declarative => std::sync::Arc::new(
                DeclarativeRuntime::new(&path, &package.manifest)
                    .map_err(|error| error.to_string())?,
            ),
            RuntimeKind::Process => std::sync::Arc::new(
                ProcessRuntime::new(&package.manifest, &path)
                    .map_err(|error| error.to_string())?
                    .with_config(config.clone())
                    .with_policy(std::sync::Arc::clone(&policy), TrustLevel::Local)
                    .with_data_root(Some(data_root.clone()))
                    .with_events(
                        std::sync::Arc::clone(&events),
                        &package.manifest.contributes.events,
                    ),
            ),
            RuntimeKind::Mcp => std::sync::Arc::new(
                McpRuntime::new(
                    &package.manifest,
                    &path,
                    config.clone(),
                    std::sync::Arc::clone(&policy),
                    TrustLevel::Local,
                    std::sync::Arc::clone(&events),
                )
                .map_err(|error| error.to_string())?,
            ),
            RuntimeKind::WasmComponent => std::sync::Arc::new(
                ferris_sdk::host_runtime::wasm::WasmRuntime::new(
                    &package.manifest,
                    &path,
                    &data_root,
                    std::sync::Arc::clone(&policy),
                    std::sync::Arc::clone(&events),
                    None,
                    config.clone(),
                    TrustLevel::Local,
                )
                .map_err(|error| error.to_string())?,
            ),
            RuntimeKind::Extism => std::sync::Arc::new(
                ferris_sdk::host_runtime::extism::ExtismRuntime::new(
                    &package.manifest,
                    &path,
                    &data_root,
                    std::sync::Arc::clone(&policy),
                    std::sync::Arc::clone(&events),
                    None,
                    config,
                    TrustLevel::Local,
                )
                .map_err(|error| error.to_string())?,
            ),
            RuntimeKind::Cordis => std::sync::Arc::new(
                ferris_sdk::host_runtime::cordis::CordisRuntime::new(
                    &package.manifest,
                    &path,
                    &data_root,
                    Arc::new(crate::extension::terminal::HostTerminal),
                )
                .map_err(|error| error.to_string())?
                .with_authorization(std::sync::Arc::clone(&policy), TrustLevel::Local),
            ),
            RuntimeKind::Vscode => {
                #[cfg(unix)]
                {
                    std::sync::Arc::new(
                        ferris_sdk::host_runtime::vscode::VscodeRuntime::new(
                            &package.manifest,
                            &path,
                            &data_root,
                            None,
                        )
                        .map_err(|error| error.to_string())?,
                    )
                }
                #[cfg(not(unix))]
                {
                    return Err("the VS Code runtime needs a Unix host".to_string());
                }
            }
            RuntimeKind::Builtin => {
                return Err("the built-in runtime has no development mock".to_string());
            }
        };
    let runtime_for_call = std::sync::Arc::clone(&runtime);
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?
        .block_on(async move {
            runtime_for_call
                .activate()
                .await
                .map_err(|error| error.to_string())?;
            let tools = runtime_for_call
                .tools()
                .await
                .map_err(|error| error.to_string())?;
            let tool_id = match tool {
                Some(tool) => tool,
                None => tools
                    .first()
                    .map(|tool| tool.id.as_str().to_string())
                    .ok_or_else(|| format!("{id} contributes no tools"))?,
            };
            if !tools.iter().any(|tool| tool.id.as_str() == tool_id) {
                return Err(format!("{id} has no tool {tool_id}"));
            }
            let context =
                ferris_sdk::host_runtime::CallContext::new(id.clone(), "mock", None, 30_000);
            let (progress_tx, mut progress_rx) =
                tokio::sync::mpsc::channel::<serde_json::Value>(32);
            let printer = tokio::spawn(async move {
                while let Some(value) = progress_rx.recv().await {
                    eprintln!("progress: {value}");
                }
            });
            let result = runtime_for_call
                .call_tool_progress(&tool_id, arguments, &context, Some(progress_tx))
                .await
                .map_err(|error| error.to_string())?;
            let _ = printer.await;
            runtime_for_call
                .shutdown()
                .await
                .map_err(|error| error.to_string())?;
            Ok::<_, String>(result.to_value())
        })?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).map_err(|error| error.to_string())?
    );
    let _ = std::fs::remove_dir_all(&root);
    Ok(0)
}
fn command_config(args: &[String], root: Option<PathBuf>) -> Result<i32, String> {
    let id = ExtensionId::parse(one_argument(
        args,
        "bsh ext config <id> [set <json|file>|schema]",
    )?)
    .map_err(|error| error.to_string())?;
    let store = ExtensionStore::open(config(root).root).map_err(|error| error.to_string())?;
    let version = store
        .active_version(&id)
        .or_else(|| {
            store
                .versions(&id)
                .ok()
                .and_then(|versions| versions.last().cloned())
        })
        .ok_or_else(|| format!("{id} is not installed"))?;
    let package_root = store.installed_root().join(id.as_str()).join(&version);
    let manifest = ferris_sdk::manifest_v2::load_package_manifest(&package_root)
        .map_err(|error| error.to_string())?;
    let data_root = store.data_dir(&id);
    let action = args.get(1).map(String::as_str);
    match action {
        Some("schema") => {
            let Some(schema) = manifest
                .configuration
                .as_ref()
                .and_then(|configuration| configuration.schema.as_deref())
            else {
                return Err("this extension declares no configuration schema".to_string());
            };
            let text = std::fs::read_to_string(package_root.join(schema))
                .map_err(|error| error.to_string())?;
            println!("{text}");
        }
        Some("set") => {
            let raw = args
                .get(2)
                .ok_or_else(|| "usage: bsh ext config <id> set <json|file>".to_string())?;
            let text = if std::path::Path::new(raw).is_file() {
                std::fs::read_to_string(raw).map_err(|error| error.to_string())?
            } else {
                raw.clone()
            };
            let value: serde_json::Value =
                serde_json::from_str(&text).map_err(|error| error.to_string())?;
            let saved = ferris_sdk::config::save(&manifest, &package_root, &data_root, value)
                .map_err(|error| error.to_string())?;
            crate::extension::publish(
                crate::extension::topics::CONFIG_CHANGED,
                serde_json::json!({"extension": id.as_str()}),
            );
            println!(
                "{}",
                serde_json::to_string_pretty(&saved.value).map_err(|error| error.to_string())?
            );
        }
        Some(other) => return Err(format!("unknown config action {other:?}")),
        None => {
            let loaded = ferris_sdk::config::load(&manifest, &package_root, &data_root)
                .map_err(|error| error.to_string())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&loaded.value).map_err(|error| error.to_string())?
            );
        }
    }
    Ok(0)
}

fn command_metrics(root: Option<PathBuf>) -> Result<i32, String> {
    let store = ExtensionStore::open(config(root).root).map_err(|error| error.to_string())?;
    let host = ExtensionHost::open(HostConfig {
        root: store.root().to_path_buf(),
        workspace: None,
        disabled: BTreeSet::new(),
        preset_allowed: None,
        memory: None,
    })
    .map_err(|error| error.to_string())?;
    let metrics = host.metrics();
    println!(
        "{}",
        serde_json::to_string_pretty(&metrics).map_err(|error| error.to_string())?
    );
    Ok(0)
}

fn command_providers(root: Option<PathBuf>) -> Result<i32, String> {
    let store = ExtensionStore::open(config(root).root).map_err(|error| error.to_string())?;
    let host = ExtensionHost::open(HostConfig {
        root: store.root().to_path_buf(),
        workspace: None,
        disabled: BTreeSet::new(),
        preset_allowed: None,
        memory: None,
    })
    .map_err(|error| error.to_string())?;
    let providers = host.provider_descriptors();
    println!(
        "{}",
        serde_json::to_string_pretty(&providers).map_err(|error| error.to_string())?
    );
    Ok(0)
}

fn command_languages(root: Option<PathBuf>) -> Result<i32, String> {
    let store = ExtensionStore::open(config(root).root).map_err(|error| error.to_string())?;
    let host = ExtensionHost::open(HostConfig {
        root: store.root().to_path_buf(),
        workspace: None,
        disabled: BTreeSet::new(),
        preset_allowed: None,
        memory: None,
    })
    .map_err(|error| error.to_string())?;
    for entry in host.languages() {
        let tool = entry.contribution.tool.as_str();
        println!(
            "{}\t{}\t{}\t{}\t{}",
            entry.owner,
            entry.contribution.id,
            entry.contribution.name,
            entry.contribution.extensions.join(","),
            tool
        );
    }
    Ok(0)
}

fn command_integrations(root: Option<PathBuf>) -> Result<i32, String> {
    let store = ExtensionStore::open(config(root).root).map_err(|error| error.to_string())?;
    let host = ExtensionHost::open(HostConfig {
        root: store.root().to_path_buf(),
        workspace: None,
        disabled: BTreeSet::new(),
        preset_allowed: None,
        memory: None,
    })
    .map_err(|error| error.to_string())?;
    for entry in host.integrations() {
        let action = entry.contribution.action.as_str();
        println!(
            "{}\t{}\t{}\t{}\t{}",
            entry.owner,
            entry.contribution.id,
            entry.contribution.name,
            entry.contribution.kind,
            action
        );
    }
    Ok(0)
}

fn command_language_check(args: &[String], root: Option<PathBuf>) -> Result<i32, String> {
    let owner = args
        .first()
        .ok_or_else(|| "usage: bsh ext language-check <id> <language> <path>".to_string())?;
    let language = args
        .get(1)
        .ok_or_else(|| "usage: bsh ext language-check <id> <language> <path>".to_string())?;
    let path = args
        .get(2)
        .ok_or_else(|| "usage: bsh ext language-check <id> <language> <path>".to_string())?;
    let store = ExtensionStore::open(config(root).root).map_err(|error| error.to_string())?;
    let host = ExtensionHost::open(HostConfig {
        root: store.root().to_path_buf(),
        workspace: Some(std::env::current_dir().unwrap_or_default()),
        disabled: BTreeSet::new(),
        preset_allowed: None,
        memory: None,
    })
    .map_err(|error| error.to_string())?;
    let value = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?
        .block_on(host.language_check(owner, language, std::path::Path::new(path)))
        .map_err(|error| error.to_string())?;
    println!(
        "{}",
        serde_json::to_string_pretty(&value).map_err(|error| error.to_string())?
    );
    Ok(0)
}

fn command_integrate(args: &[String], root: Option<PathBuf>) -> Result<i32, String> {
    let owner = args
        .first()
        .ok_or_else(|| "usage: bsh ext integrate <id> <integration> [json]".to_string())?;
    let integration = args
        .get(1)
        .ok_or_else(|| "usage: bsh ext integrate <id> <integration> [json]".to_string())?;
    let arguments = match args.get(2) {
        Some(text) => serde_json::from_str(text)
            .map_err(|error| format!("integration arguments are not JSON: {error}"))?,
        None => serde_json::json!({}),
    };
    let store = ExtensionStore::open(config(root).root).map_err(|error| error.to_string())?;
    let host = ExtensionHost::open(HostConfig {
        root: store.root().to_path_buf(),
        workspace: Some(std::env::current_dir().unwrap_or_default()),
        disabled: BTreeSet::new(),
        preset_allowed: None,
        memory: None,
    })
    .map_err(|error| error.to_string())?;
    let value = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?
        .block_on(host.run_integration(owner, integration, arguments))
        .map_err(|error| error.to_string())?;
    println!(
        "{}",
        serde_json::to_string_pretty(&value).map_err(|error| error.to_string())?
    );
    Ok(0)
}
fn command_market(args: &[String], root: Option<PathBuf>) -> Result<i32, String> {
    let store = ExtensionStore::open(config(root).root).map_err(|error| error.to_string())?;
    let settings = crate::settings::Settings::load();
    let url = crate::extension::market::configured_url(&settings);
    let mut market = crate::extension::market::GitMarket::open(store.root(), &url);
    let index = market.sync().map_err(|error| error.to_string())?;
    if args.first().map(String::as_str) == Some("install") {
        let id = args
            .get(1)
            .ok_or_else(|| "usage: bsh ext market install <id> [version]".to_string())?;
        let version = args.get(2).map(String::as_str);
        let entry = match version {
            Some(version) => index.entry(id, version),
            None => index.newest(id),
        };
        if let Some(entry) = entry {
            let package = market
                .install(&store, entry)
                .map_err(|error| error.to_string())?;
            println!(
                "installed {} {} from {}",
                package.id(),
                package.version(),
                market.url()
            );
            return Ok(0);
        }
        // An id the Git index does not advertise may still be a VS Code
        // marketplace extension.
        let entry = crate::extension::vscode_market::entry(id, version)
            .map_err(|error| error.to_string())?;
        // A VSIX is tens of megabytes, so report how far the download has got:
        // otherwise a slow link looks like a command that hung.
        let mut shown = u64::MAX;
        let package =
            crate::extension::vscode_market::install(&store, &entry, &mut |received, total| {
                let step = match total {
                    Some(total) if total > 0 => (received.min(total) * 100 / total).min(100),
                    _ => received / (1024 * 1024),
                };
                if step != shown {
                    shown = step;
                    match total {
                        Some(total) => eprintln!(
                            "downloading {}: {step}% ({received}/{total} bytes)",
                            entry.id
                        ),
                        None => eprintln!("downloading {}: {received} bytes", entry.id),
                    }
                }
            })
            .map_err(|error| error.to_string())?;
        println!(
            "installed {} {} from {}",
            package.id(),
            package.version(),
            crate::extension::vscode_market::MARKET_URL
        );
        return Ok(0);
    }
    let query = args.join(" ");
    println!("ID\tVERSION\tKIND\tNAME\tSOURCE");
    let mut listed: Vec<String> = Vec::new();
    for entry in index.matching(&query) {
        let kind = crate::extension::market::detect_kind(market.path(), entry);
        println!(
            "{}\t{}\t{}\t{}\t{}",
            entry.id,
            entry.version,
            kind.label(),
            entry.name,
            entry.path
        );
        listed.push(entry.id.clone());
    }
    // The same text is searched in the VS Code marketplace. An id the index
    // already advertises is left out: that copy is hash-verified and installs
    // from the index's checkout.
    if !query.trim().is_empty() {
        let gallery = crate::extension::vscode_market::search(
            &query,
            crate::extension::vscode_market::MAX_RESULTS,
        )
        .map_err(|error| error.to_string())?;
        for entry in gallery
            .into_iter()
            .filter(|entry| !listed.contains(&entry.id))
        {
            println!(
                "{}\t{}\t{}\t{}\t{}",
                entry.id,
                entry.version,
                crate::extension::market::MarketKind::Vscode.label(),
                entry.name,
                entry.vsix.as_deref().unwrap_or("")
            );
        }
    }
    Ok(0)
}
fn command_reproduce(args: &[String], root: Option<PathBuf>) -> Result<i32, String> {
    let lock_path = PathBuf::from(one_argument(args, "bsh ext reproduce <lock>")?);
    let text = std::fs::read_to_string(&lock_path).map_err(|error| error.to_string())?;
    let lock: ferris_sdk::resolver::LockFile =
        toml::from_str(&text).map_err(|error| error.to_string())?;
    let store = ExtensionStore::open(config(root).root).map_err(|error| error.to_string())?;
    for locked in &lock.packages {
        let installed = store
            .versions(
                &ferris_sdk::types::ExtensionId::parse(locked.id.clone())
                    .map_err(|error| error.to_string())?,
            )
            .ok()
            .is_some_and(|versions| versions.iter().any(|version| version == &locked.version));
        if installed {
            // "present" is only true if the bytes are the locked bytes: the
            // lockfile's whole point is reproducibility, not a directory name.
            let id = ferris_sdk::types::ExtensionId::parse(locked.id.clone())
                .map_err(|error| error.to_string())?;
            let installed_root = store.version_root(&id, &locked.version);
            let package = Package::load(
                &installed_root,
                ExtensionSource::Installed,
                TrustLevel::Local,
            )
            .map_err(|error| error.to_string())?;
            if !locked.hash.is_empty() && package.hash != locked.hash {
                return Err(format!(
                    "installed {} {} does not match the locked hash; reinstall it",
                    locked.id, locked.version
                ));
            }
            println!("present {} {}", locked.id, locked.version);
            continue;
        }
        let id = ferris_sdk::types::ExtensionId::parse(locked.id.clone())
            .map_err(|error| error.to_string())?;
        let fetched = match &locked.source {
            ExtensionSource::Git {
                repository,
                revision,
            } => sources::fetch_git(repository, Some(revision), None, &store.cache_root())
                .map_err(|error| error.to_string())?,
            ExtensionSource::Registry { url } => sources::fetch_index_package(
                url,
                locked.id.as_str(),
                Some(&locked.version),
                &store.cache_root(),
            )
            .map_err(|error| error.to_string())?,
            ExtensionSource::Builtin => continue,
            ExtensionSource::Installed | ExtensionSource::Development => {
                let Some(path) = &locked.source_path else {
                    return Err(format!(
                        "{} {} is not installed and its lock has no source path",
                        locked.id, locked.version
                    ));
                };
                if !std::path::Path::new(path).exists() {
                    return Err(format!(
                        "{} {} source path {path} no longer exists",
                        locked.id, locked.version
                    ));
                }
                sources::resolve(path, &store.cache_root()).map_err(|error| error.to_string())?
            }
        };
        let manager = crate::extension::framework::manager_for(store.root().to_path_buf(), None)
            .map_err(|error| error.to_string())?;
        let package = manager
            .install_package(&fetched.root, fetched.origin.clone())
            .map_err(|error| error.to_string())?;
        if package.id() != &id || package.version() != locked.version {
            return Err(format!(
                "lock expected {} {} but the source provided {} {}",
                locked.id,
                locked.version,
                package.id(),
                package.version()
            ));
        }
        if !locked.hash.is_empty() && package.hash != locked.hash {
            return Err(format!(
                "{} {} hash {} does not match the lock {}",
                locked.id, locked.version, package.hash, locked.hash
            ));
        }
        println!("installed {} {}", locked.id, locked.version);
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::command_package;

    /// A help request reaches the command it is about. Measured cost of the
    /// old behaviour: a model probing the CLI spent two calls on
    /// "--help/extension.toml: No such file or directory" and
    /// "invalid extension id \"--help\"".
    #[test]
    fn a_subcommand_help_request_names_that_command() {
        let usage = super::command_usage("validate");
        assert!(usage.starts_with("bsh ext validate"), "{usage}");
        assert!(usage.contains("validate <path>"), "{usage}");

        let unknown = super::command_usage("no-such-command");
        assert!(
            unknown.contains("Commands:") && unknown.contains("bsh ext <command>"),
            "an unknown command still gets the whole block: {unknown}"
        );

        // The guard runs before the command parses its arguments, so the flag
        // is never handed on as a path or an id.
        assert_eq!(
            super::run(&["validate".to_string(), "--help".to_string()]),
            0
        );
        assert_eq!(
            super::run(&["new".to_string(), "-h".to_string()]),
            0,
            "the short flag is answered the same way"
        );
    }

    #[test]
    fn the_mock_host_runs_one_tool() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/extensions/hello");
        assert_eq!(
            super::command_mock(&[
                root.display().to_string(),
                "echo".to_string(),
                "{\"x\":1}".to_string()
            ])
            .expect("mock"),
            0
        );
    }

    #[test]
    fn an_installed_only_lock_reproduces_from_its_source_path() {
        let root = std::env::temp_dir().join(format!("bsh-cli-reproduce-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let source = root.join("source");
        std::fs::create_dir_all(source.join("tools")).expect("tools");
        std::fs::write(
            source.join("extension.toml"),
            r#"
schema_version = "2.0"

[extension]
id = "com.example.reproduced"
name = "Reproduced"
version = "1.0.0"
description = "A reproduced test package"

[compatibility]
host = ">=3.0.0, <4.0.0"
extension_api = "^1.0"

[runtime]
kind = "declarative"

[[contribution]]
kind = "tool"
id = "echo"
"#,
        )
        .expect("manifest");
        std::fs::write(
            source.join("tools/echo.json"),
            r#"{"description":"Echo","implementation":{"kind":"echo_arguments"}}"#,
        )
        .expect("tool");
        let hash = ferris_sdk::package::package_hash(&source).expect("hash");
        let source_path = source.display().to_string().replace('\\', "\\\\");
        let lock = format!(
            r#"
format = 1
host = "3.0.2"
extension_api = "1.0"

[[packages]]
id = "com.example.reproduced"
version = "1.0.0"
hash = "{hash}"
source = "installed"
source_path = "{source_path}"
"#
        );
        let lock_path = root.join("lock.toml");
        std::fs::write(&lock_path, lock).expect("lock");
        let target = root.join("target");
        super::command_reproduce(&[lock_path.display().to_string()], Some(target.clone()))
            .expect("reproduce");
        assert!(
            target
                .join("installed/com.example.reproduced/1.0.0/extension.toml")
                .is_file()
        );
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn a_package_builds_a_readable_tarball() {
        let root = std::env::temp_dir().join(format!("bsh-cli-package-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("tools")).expect("tools");
        std::fs::write(
            root.join("extension.toml"),
            r#"
schema_version = "2.0"

[extension]
id = "com.example.built"
name = "Built"
version = "1.0.0"
description = "A built test package"

[compatibility]
host = ">=3.0.0, <4.0.0"
extension_api = "^1.0"

[runtime]
kind = "declarative"

[[contribution]]
kind = "tool"
id = "echo"
"#,
        )
        .expect("manifest");
        std::fs::write(
            root.join("tools/echo.json"),
            r#"{"description":"Echo","input_schema":{"type":"object"},"implementation":{"kind":"echo_arguments"}}"#,
        )
        .expect("tool");
        let out = root.join("dist");
        command_package(&[
            root.display().to_string(),
            "--out".to_string(),
            out.display().to_string(),
        ])
        .expect("package");
        let archive = out.join("com.example.built-1.0.0.tar.gz");
        assert!(archive.is_file(), "{archive:?}");
        let file = std::fs::File::open(&archive).expect("archive");
        let decoder = flate2::read::GzDecoder::new(file);
        let mut tar = tar::Archive::new(decoder);
        let names: Vec<String> = tar
            .entries()
            .expect("entries")
            .filter_map(Result::ok)
            .filter_map(|entry| entry.path().ok().map(|path| path.display().to_string()))
            .collect();
        assert!(
            names.iter().any(|name| name.ends_with("extension.toml")),
            "{names:?}"
        );
        assert!(
            names.iter().any(|name| name.ends_with("tools/echo.json")),
            "{names:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
