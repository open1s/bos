//! The manual trigger for the workspace's code index.
//!
//! The `codel` tool builds a workspace's graph the first time a session asks for
//! it, and then reuses the stored generation while the source manifest still
//! matches. That is the right default - a reader who never asks pays nothing -
//! but it leaves no way to say "index this workspace now". The `/` palette's
//! Index row is that way: it drops the stored generation, parses every source
//! file again, and answers with what the build found.
//!
//! Everything here is the plumbing the tool uses, so a manual build and an
//! automatic one write the same files:
//!
//! ```text
//! <root>/.codel/workspace-id  this checkout's codel identity
//! <root>/.codel/store/<id>/graph.shard/  the graph, as segments plus a manifest
//! ```
//!
//! Both are codel's own state inside the worktree, so `.codel` carries its own
//! ignore file and never reaches the reader's `git status`.

use std::path::{Path, PathBuf};

use codel_mcp::codel::WorkspaceId;
use codel_mcp::workspace::{HostContext, rebuild_workspace};

/// The folder codel keeps its state in, below the workspace root.
const CODEL_DIR: &str = ".codel";

/// Where the store roots live, below [`CODEL_DIR`].
const STORE_DIR: &str = "store";

/// The file holding this checkout's codel identity.
const ID_FILE: &str = "workspace-id";

/// What one manual build found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IndexReport {
    /// Nodes the graph holds.
    pub(crate) nodes: usize,
    /// Edges between them.
    pub(crate) edges: usize,
    /// Source files the build parsed.
    pub(crate) parsed_files: u64,
    /// Files the build could not load or parse.
    pub(crate) failed_files: u64,
    /// The directory the build was written to.
    pub(crate) store: PathBuf,
}

impl IndexReport {
    /// The report for a build of `root` that produced `graph`.
    pub(crate) fn of(root: &Path, graph: &codel_mcp::workspace::WorkspaceGraph) -> Self {
        Self {
            nodes: graph.graph.nodes().count(),
            edges: graph.graph.edges().len(),
            parsed_files: graph.parsed_files,
            failed_files: graph.failed_files,
            store: store_root(root).join(graph.graph.workspace_id().to_string()),
        }
    }
}

/// The store root every codel build for `root` writes below.
pub(crate) fn store_root(root: &Path) -> PathBuf {
    root.join(CODEL_DIR).join(STORE_DIR)
}

/// This workspace's codel identity, created once and reused after that.
///
/// The id lives inside the worktree, so two worktrees of one repository keep
/// separate graphs. It is also what the `codel` tool reads, which is why the
/// manual build and the tool's own build land on the same store.
pub(crate) fn workspace_id(root: &Path) -> WorkspaceId {
    let directory = root.join(CODEL_DIR);
    let path = directory.join(ID_FILE);
    if let Ok(text) = std::fs::read_to_string(&path)
        && let Ok(id) = text.trim().parse()
    {
        // Read-only here on purpose: an existing marker is not rewritten, but
        // the folder still gets its ignore file, which is what makes an
        // already-indexed worktree clean in `git status`.
        let _ = codel_mcp::codel::store::keep_untracked(&directory);
        return id;
    }
    let id = WorkspaceId::new();
    let _ = codel_mcp::codel::store::keep_untracked(&directory);
    let _ = std::fs::write(&path, id.to_string());
    id
}

/// Rebuild `root`'s index from source, ignoring any stored generation, and hand
/// back the graph the build produced.
///
/// The graph is the caller's to keep: the `codel` tool's `index` action installs
/// it as its cached workspace, so the search that follows the rebuild answers
/// from the sources it just parsed instead of the generation it held before.
///
/// # Errors
///
/// Returns the reader-facing reason when the workspace cannot be opened, the
/// stored generation cannot be dropped, or the build fails. The index is left
/// as it was unless the new generation was published.
pub(crate) fn rebuild_graph(root: &Path) -> Result<codel_mcp::workspace::WorkspaceGraph, String> {
    let id = workspace_id(root);
    let host = HostContext {
        workspace_id: id,
        root: Some(root.to_path_buf()),
        store_root: Some(store_root(root)),
    };
    rebuild_workspace(&host, root)
}

/// Rebuild `root`'s index from source and report what the build found.
///
/// # Errors
///
/// The same failures [rebuild_graph] reports.
pub(crate) fn rebuild(root: &Path) -> Result<IndexReport, String> {
    let graph = rebuild_graph(root)?;
    Ok(IndexReport::of(root, &graph))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch workspace under target/, removed on the way in.
    fn scratch(label: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/bsh-codel-index")
            .join(format!("{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).expect("a scratch workspace");
        std::fs::write(dir.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n")
            .expect("a source file");
        dir
    }

    #[test]
    fn the_identity_is_created_once_and_reused() {
        let root = scratch("identity");
        let first = workspace_id(&root);
        let second = workspace_id(&root);
        assert_eq!(first, second, "the marker is reused, not regenerated");
        assert_eq!(
            std::fs::read_to_string(root.join(".codel/workspace-id")).expect("the marker"),
            first.to_string()
        );
        assert!(
            root.join(".codel/.gitignore").is_file(),
            "the folder carries the ignore file that keeps git quiet"
        );
    }

    #[test]
    fn a_build_writes_the_graph_and_reports_it() {
        let root = scratch("build");
        let report = rebuild(&root).expect("a build");
        assert!(report.nodes > 0, "the source file is in the graph");
        assert_eq!(
            report.store,
            store_root(&root).join(workspace_id(&root).to_string())
        );
        assert!(
            report.store.join("graph.shard/manifest.json").is_file(),
            "the build published a generation"
        );
        assert_eq!(report.parsed_files, 1, "the one source file was parsed");
        assert_eq!(report.failed_files, 0);
    }

    #[test]
    fn a_second_build_parses_again_instead_of_reusing_the_store() {
        let root = scratch("rebuild");
        let first = rebuild(&root).expect("the first build");
        // `load_workspace` would reuse this generation: the manual trigger must
        // not, so the parse count is the witness.
        let second = rebuild(&root).expect("the second build");
        assert_eq!(first.nodes, second.nodes);
        assert_eq!(
            second.parsed_files, 1,
            "the manual trigger parses instead of loading the stored graph"
        );
    }
}
