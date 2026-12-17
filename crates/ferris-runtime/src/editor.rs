//! Editor surfaces a runtime asks the host to open.
//!
//! A VS Code extension never draws a file or diff itself: it runs a command
//! (`vscode.open`, `vscode.diff`, `_workbench.openMultiDiffEditor`) and the
//! editor shows the result. A host with its own file and comparison surfaces
//! renders the same request from the path or the two documents, so the runtime
//! hands over workspace-relative paths and texts rather than the URIs it read
//! them from.

/// A file an extension asked the workbench to open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorOpen {
    /// Workspace-relative path for a local file inside the open workspace;
    /// otherwise the absolute file path or URI string.
    pub path: String,
    /// Whether the request names a local file inside the open workspace.
    pub in_workspace: bool,
}

/// One side of a comparison: the label a reader sees and the file's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorDocument {
    /// The path or name this side is introduced by.
    pub label: String,
    /// The whole text of the side.
    pub text: String,
}

/// One file comparison inside an editor diff request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorDiffFile {
    /// The path the comparison is titled with, workspace-relative when the
    /// request lives inside the open workspace.
    pub path: String,
    /// The before-image; absent when the change only adds the file.
    pub original: Option<EditorDocument>,
    /// The after-image; absent when the change only removes the file.
    pub modified: Option<EditorDocument>,
}

/// A diff an extension asked the workbench to open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorDiff {
    /// The editor tab title: the command's title, or the file it compares.
    pub title: String,
    /// The comparisons, in the order the command listed them.
    pub files: Vec<EditorDiffFile>,
}
