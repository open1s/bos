//! Editor surfaces a runtime asks the host to open.
//!
//! A VS Code extension never draws a diff itself: it runs a workbench command
//! (`vscode.diff`, `_workbench.openMultiDiffEditor`) and the editor shows the
//! two sides. A host with its own comparison surface renders the same request
//! from the two documents, so the runtime hands over the texts rather than the
//! URIs it read them from.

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
