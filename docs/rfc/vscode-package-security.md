# RFC: VSIX Package Integration, Provenance and Security

- **Status:** Draft
- **Parent:** [Extension Platform Integration](extension-platform-integration.md)
- **Decision class:** Packaging / Supply Chain / Security

## 1. Purpose

Define how a VS Code extension package enters the Ferris-managed BSH extension store and how provenance, integrity and execution risk are represented.

A VSIX is executable code, not a trusted declarative Ferris package. Importing it does not make it safe, and mapping metadata into Ferris does not grant it BSH capabilities.

## 2. Package representation

The importer produces a BSH-owned wrapper around an immutable copy of the original VSIX payload.

Illustrative layout:

```text
<extension-store>/
  <ferris-package-id>/
    extension.toml             # BSH/Ferris wrapper manifest
    vscode/
      package.json              # Original upstream manifest
      extension/                # Original extension payload
    import.json                 # Source, hashes and compatibility metadata
    package.sig                 # BSH signature, if locally signed
```

The exact store layout must follow Ferris package store conventions. The importer must not assume arbitrary nested layouts are accepted by the current store.

The original payload is immutable after import. Any execution transformation must be a deterministic derived artifact with source and output hashes.

## 3. Identity mapping

Use structured identity, not display-name parsing:
- Ferris package identity: stable BSH package ID.
- VS Code identity: original publisher plus extension name as defined by upstream manifest.
- Version: original upstream version.
- Source identity: Marketplace/Gallery, Open VSX, local VSIX or managed repository.
- Payload identity: cryptographic digest of original archive and extracted manifest.

A collision or publisher mismatch fails import. Display name is never a security identity.

## 4. Import pipeline

1. Accept a supported source (local VSIX first; registry download later).
2. Enforce compressed size limit before reading the archive.
3. Inspect entries without extracting.
4. Reject absolute paths, parent traversal, duplicate normalized paths, symlink escapes, unsupported file types and excessive entry counts.
5. Enforce per-file and total expanded-size limits.
6. Validate archive structure and require the expected extension manifest.
7. Parse required VS Code manifest fields.
8. Preserve publisher, name, version, engine compatibility, entry points, activation events and contribution metadata.
9. Compute archive and extracted-payload hashes.
10. Create BSH wrapper and import record.
11. Run static checks and compatibility classification.
12. Commit to Ferris store atomically; incomplete imports are not visible as installed packages.

Protect against ZIP bombs, path traversal, symlink attacks, case-folding collisions and resource exhaustion. Limits must be configurable within safe hard ceilings.

## 5. Trust and provenance

Represent these dimensions separately:
- **Publisher identity:** what the package claims to be.
- **Source provenance:** where BSH obtained it.
- **Integrity:** whether bytes match a verified digest/signature.
- **Trust decision:** whether the user/workspace permits execution.
- **Compatibility:** whether the pinned BSH host/API profile can run it.

A valid hash proves byte identity, not publisher trust. A registry source is provenance, not proof that an extension is safe. A signature is meaningful only when signer and trust chain are verified.

Do not label a package "verified" solely because it downloaded successfully.

## 6. Runtime security model

### 6.1 Ferris capability policy is not an OS sandbox

Ferris capability policy governs operations performed through BSH-provided services and adapters. Arbitrary Node.js extension code may use Node APIs and native modules directly.

The RSCode source audit confirms that compatibility-host patches such as its UNC path guard and inert telemetry modules are narrow runtime adaptations, not a process sandbox. Microsoft's [extension runtime security guidance](https://code.visualstudio.com/docs/configure/extensions/extension-runtime-security) states that extensions have the same permissions as the editor process, including file, network and process access. BSH must not infer confinement from using the upstream Extension Host or from mediating selected VS Code API calls.

Therefore:
- Enforce process isolation with OS controls where available.
- Do not co-locate restricted/untrusted and trusted extensions.
- Constrain workspace file access at the process boundary, not only through bridge methods.
- Restrict network access by platform policy if the product claims it is restricted.
- Disable or constrain process execution for untrusted packages where supported.
- If a platform cannot enforce a declared isolation profile, downgrade the security claim or refuse execution under that profile.

### 6.2 Environment and secrets

- Launch from an explicit environment allowlist.
- Do not inherit the entire parent environment.
- Never pass GitHub tokens, cloud credentials, model-provider keys, signing keys or unrelated secrets by default.
- Secrets access, if introduced, uses a brokered API with per-extension authorization and does not expose the secret-store root.
- Avoid shell interpolation; pass executable and arguments separately.
- Protect IPC endpoints against other local users/processes with platform-appropriate permissions and peer authentication.

### 6.3 Workspace boundaries

A host profile is scoped to a canonical workspace identity. Resolve symlinks and verify path containment at the OS boundary. A path string supplied by an extension is not proof that it belongs to the authorized workspace.

Cross-workspace host sharing is prohibited in the first release.

## 7. Marketplace and source policy

The first implementation should support local VSIX import. Add a registry source only after legal, API and integrity review. Marketplace integration must respect provider terms, rate limits and distribution rules.

Open VSX may be evaluated as an initial open registry source, but registry choice is not settled here. BSH must not scrape a marketplace or redistribute packages without confirming applicable terms.

Source is provenance metadata, not executable identity.

## 8. Update and rollback

- Install new versions side-by-side in immutable package directories.
- Keep the previous version until the new version passes import and activation checks.
- Switch active version through Ferris package management.
- Restart only affected Host Profiles when required upstream.
- If activation fails, restore the prior desired version and record the failure.
- Never overwrite files while a live process may still load them.
- Garbage collection removes a package only after no host membership or recovery record references it.

## 9. Security test requirements

ZIP path traversal and absolute path rejection; symlink escape and duplicate path rejection; ZIP bomb/expanded-size/entry-count limits; malformed manifest and version constraints; publisher collision; archive hash mismatch; interrupted atomic import; environment allowlist; IPC peer authentication; workspace path escape; restricted/trusted profile separation; secret non-inheritance; host crash and update rollback.

## 10. Open questions

- Which registry sources are legally and technically supportable?
- What signature/provenance mechanisms are available from each source?
- Which sandbox primitives can be enforced on macOS, Linux and Windows?
- Does the selected upstream host require writable extension directories or other exceptions?
- Which extension categories are excluded from the initial trust tier?

## 11. Acceptance criteria

An imported VSIX is immutable, traceable to its source and digest, validated before extraction commit, represented in Ferris without losing original identity, and not executable until an explicit trust/policy decision permits it. The security UI distinguishes source, integrity, compatibility and trust instead of collapsing them into one badge.
