//! The recycle bin.
//!
//! A delete that cannot be undone is a delete nobody dares to use, so both
//! destructive actions - a chat and a workspace row - PARK what they removed here
//! instead of unlinking it. One JSON envelope per item, under the settings root so
//! a scratch configuration gets a scratch bin:
//!
//! ```text
//! ~/.bos/bsh/trash/session-<unix>-<id>.json
//! ~/.bos/bsh/trash/workspace-<unix>-<id>.json
//! ```
//!
//! The envelope carries the payload itself (the whole `Session`, or the
//! `WorkspaceRef`), not a pointer to the original file, so restoring cannot depend
//! on a workspace that may have moved or a file somebody edited in between.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// What was deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A chat.
    Session,
    /// A workspace row.
    Workspace,
}

impl Kind {
    /// The word the file name and the envelope use.
    pub(crate) fn key(self) -> &'static str {
        match self {
            Kind::Session => "session",
            Kind::Workspace => "workspace",
        }
    }

    /// Parse the label back; an unknown one is ignored rather than guessed.
    pub(crate) fn from_key(key: &str) -> Option<Self> {
        match key {
            "session" => Some(Kind::Session),
            "workspace" => Some(Kind::Workspace),
            _ => None,
        }
    }
}

/// One parked item, exactly as it sits on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Envelope {
    /// `session` or `workspace`.
    pub(crate) kind: String,
    /// Unix seconds the delete happened.
    pub(crate) deleted_at: u64,
    /// The workspace the item lived in (a session) or its own id (a workspace).
    pub(crate) workspace: String,
    /// The workspace's display name, so the row can say where the item came from
    /// even after that workspace is gone.
    pub(crate) workspace_name: String,
    /// The row's own label: a chat title or a workspace name.
    pub(crate) name: String,
    /// The directory a parked transcript log was moved into, relative to the bin.
    ///
    /// A session's messages live in Parquet pages beside its document, not inside
    /// it, so the envelope alone would restore a chat with no transcript. The
    /// park moves those pages next to the envelope and records the name here; an
    /// envelope without it (a workspace, or a chat saved before the log existed)
    /// simply has no pages to put back.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) log: String,
    /// The thing itself.
    pub(crate) payload: serde_json::Value,
}

/// A parked item and where its envelope lives.
#[derive(Debug, Clone)]
pub(crate) struct Entry {
    /// The envelope file.
    pub(crate) path: PathBuf,
    /// What it holds.
    pub(crate) envelope: Envelope,
}

impl Entry {
    /// The kind, if the envelope names one this build knows.
    pub(crate) fn kind(&self) -> Option<Kind> {
        Kind::from_key(&self.envelope.kind)
    }
}

/// Park an item: write its envelope and return the path.
///
/// A name that cannot be written is an error the caller reports; the delete then
/// does not happen, because losing the copy is worse than refusing the delete.
pub(crate) fn stash(dir: &Path, envelope: &Envelope) -> std::io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    // The unix stamp keeps the list ordered newest-first by file name, and the
    // payload id keeps two deletes in the same second apart.
    let id = envelope
        .payload
        .get("id")
        .and_then(|id| id.as_str())
        .unwrap_or("item");
    let stem = format!("{}-{}-{}", envelope.kind, envelope.deleted_at, id);
    let text = serde_json::to_string_pretty(envelope)?;
    // A restored session can be deleted again while an older copy is still in
    // the bin. Never overwrite that earlier recovery point.
    for suffix in 0_u64.. {
        let filename = if suffix == 0 {
            format!("{stem}.json")
        } else {
            format!("{stem}-{suffix}.json")
        };
        let path = dir.join(filename);
        let mut file = match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        if let Err(error) = file
            .write_all(text.as_bytes())
            .and_then(|()| file.sync_all())
        {
            drop(file);
            let _ = fs::remove_file(&path);
            return Err(error);
        }
        return Ok(path);
    }
    unreachable!("the envelope filename suffix space is exhausted")
}

/// Park one session document and its history, returning the envelope path.
///
/// This function owns only filesystem work: the caller may run it on a
/// background executor and apply the in-memory removal after it succeeds.
pub(crate) fn park_session(
    session: &crate::model::Session,
    workspace_name: &str,
    dir: &Path,
    log_from: &Path,
) -> std::io::Result<PathBuf> {
    park_session_entry(session, workspace_name, dir, log_from).map(|(path, _)| path)
}

/// Park one session and hand its envelope back with the path it was written to.
///
/// The envelope is what a caller needs to UNDO a park it has to abandon, which
/// is why parking a whole workspace's chats goes through here: a delete that
/// fails halfway must put back exactly what it had already taken.
fn park_session_entry(
    session: &crate::model::Session,
    workspace_name: &str,
    dir: &Path,
    log_from: &Path,
) -> std::io::Result<(PathBuf, Envelope)> {
    let payload = serde_json::to_value(session)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default();
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default();
    let envelope = Envelope {
        kind: Kind::Session.key().to_string(),
        deleted_at: stamp,
        workspace: session.workspace.clone(),
        workspace_name: workspace_name.to_string(),
        name: session.title.clone(),
        log: format!("log-{}-{millis}", session.id),
        payload,
    };
    let parked = log_dir(dir, &envelope);
    let had_log = log_from.exists();
    park_log(dir, log_from, &envelope)?;
    match stash(dir, &envelope) {
        Ok(path) => Ok((path, envelope)),
        Err(error) => {
            if had_log && let Some(parent) = log_from.parent() {
                let _ = std::fs::create_dir_all(parent);
                let _ = std::fs::rename(&parked, log_from);
            }
            Err(error)
        }
    }
}

/// Park one workspace record, returning the envelope path.
pub(crate) fn park_workspace(
    record: &crate::settings::global::WorkspaceRef,
    name: &str,
    dir: &Path,
) -> std::io::Result<PathBuf> {
    let payload = serde_json::to_value(record)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default();
    let envelope = Envelope {
        kind: Kind::Workspace.key().to_string(),
        deleted_at: stamp,
        workspace: record.id.clone(),
        workspace_name: name.to_string(),
        name: name.to_string(),
        log: String::new(),
        payload,
    };
    stash(dir, &envelope)
}

/// Park a workspace AND the chats that lived in it, as one undoable delete.
///
/// A workspace's chats belong to it. Parking only the row let the chats survive
/// the delete as if they had spilled into whichever workspace happened to be
/// active next - history the reader never put there, under a workspace they did
/// not choose. They leave WITH the row instead: each chat is parked as its own
/// envelope (so one can come back on its own), and the workspace record is
/// parked only once every chat is in the bin. A failure puts the moved logs back
/// and drops the envelopes already written, so a refused delete leaves the tree
/// exactly as it was.
///
/// `sessions` pairs each chat with the log directory its pages live in, because
/// the pages sit beside the document and the park has to move them along with
/// it.
pub(crate) fn park_workspace_with_sessions(
    record: &crate::settings::global::WorkspaceRef,
    sessions: &[(crate::model::Session, PathBuf)],
    dir: &Path,
) -> std::io::Result<PathBuf> {
    let mut parked: Vec<(PathBuf, Envelope, PathBuf)> = Vec::new();
    for (session, from) in sessions {
        match park_session_entry(session, &record.name, dir, from) {
            Ok((path, envelope)) => parked.push((path, envelope, from.clone())),
            Err(error) => {
                unpark(dir, parked);
                return Err(error);
            }
        }
    }
    match park_workspace(record, &record.name, dir) {
        Ok(path) => Ok(path),
        Err(error) => {
            unpark(dir, parked);
            Err(error)
        }
    }
}

/// Undo a park that could not finish: put every moved log back and drop the
/// envelope that described it.
///
/// A source that has reappeared since the park is left alone - the caller's own
/// data wins over a rollback it did not ask for.
fn unpark(dir: &Path, parked: Vec<(PathBuf, Envelope, PathBuf)>) {
    for (path, envelope, from) in parked {
        let moved = log_dir(dir, &envelope);
        if moved.exists() && !from.exists() {
            let _ = fs::create_dir_all(from.parent().unwrap_or(Path::new(".")));
            let _ = fs::rename(&moved, &from);
        }
        purge(&path);
    }
}

/// Delete one parked item from disk.
///
/// The bin is already gone from the caller's point of view; this function only
/// removes the pages and workspace state. It is safe to run on a background
/// executor because it touches no in-memory state.
pub(crate) fn purge_entry(entry: &Entry, session_dir: Option<&Path>) {
    // The park MOVED the pages next to the envelope, so the copy to unlink is
    // the one in the bin: removing only `workspace/history/<id>` left every
    // purged chat's transcript and trajectory sitting in the bin for good.
    if !entry.envelope.log.is_empty()
        && let Some(bin) = entry.path.parent()
    {
        let _ = std::fs::remove_dir_all(log_dir(bin, &entry.envelope));
    }
    if let Some(session) =
        serde_json::from_value::<crate::model::Session>(entry.envelope.payload.clone()).ok()
        && let Some(session_dir) = session_dir
    {
        let dir = crate::history::History::dir_for(session_dir, &session.id);
        let _ = std::fs::remove_dir_all(dir);
    }
    if let Ok(workspace) = serde_json::from_value::<crate::settings::global::WorkspaceRef>(
        entry.envelope.payload.clone(),
    ) {
        let root = Path::new(&workspace.root);
        if !root.as_os_str().is_empty() {
            let _ = std::fs::remove_dir_all(root.join(".bsh"));
        }
    }
    purge(&entry.path);
}

/// The directory a parked item's log lives in, inside the bin.
pub(crate) fn log_dir(dir: &Path, envelope: &Envelope) -> PathBuf {
    dir.join(&envelope.log)
}

/// Move a session's Parquet log into the bin, returning the name it took.
///
/// A copy would double every transcript on disk and a delete would leave the
/// pages orphaned where nothing can find them again, so the park MOVES them:
/// the bin then holds the chat entire, and restoring is a second move.
pub(crate) fn park_log(dir: &Path, from: &Path, envelope: &Envelope) -> std::io::Result<()> {
    if !from.exists() {
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    let into = log_dir(dir, envelope);
    // Refuse collisions instead of deleting a previously parked transcript.
    // The caller can then leave the source session untouched.
    if into.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "a parked session log already exists",
        ));
    }
    fs::rename(from, &into)
}

/// Every parked item, newest first. An unreadable envelope is skipped, not fatal:
/// one bad file must not hide the rest of the bin.
pub(crate) fn entries(dir: &Path) -> Vec<Entry> {
    let Ok(read) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<Entry> = read
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().map(|ext| ext == "json").unwrap_or(false))
        .filter_map(|path| {
            let text = fs::read_to_string(&path).ok()?;
            let envelope: Envelope = serde_json::from_str(&text).ok()?;
            Some(Entry { path, envelope })
        })
        .collect();
    // Newest first. Two deletes land in the same second often enough - a
    // workspace takes its chats with it - so the name breaks the tie: without a
    // second key the order of equal stamps is whatever read_dir hands back, and
    // the rows swap places between draws. The later name wins, which puts the
    // workspace row above the chats it parked.
    found.sort_by(|left, right| {
        right
            .envelope
            .deleted_at
            .cmp(&left.envelope.deleted_at)
            .then_with(|| right.path.cmp(&left.path))
    });
    found
}

/// Delete an envelope for good.
pub(crate) fn purge(path: &Path) -> bool {
    fs::remove_file(path).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("bsh-trash-{label}"));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn envelope(kind: Kind, id: &str, name: &str, at: u64) -> Envelope {
        Envelope {
            kind: kind.key().to_string(),
            deleted_at: at,
            workspace: "ws".to_string(),
            workspace_name: "bos".to_string(),
            name: name.to_string(),
            log: String::new(),
            payload: serde_json::json!({ "id": id, "title": name }),
        }
    }

    /// A parked item comes back exactly as it went in, and the bin is ordered
    /// newest-first so the row a reader just deleted is at the top.
    #[test]
    fn a_parked_item_is_listed_and_restored_from_its_envelope() {
        let dir = scratch("roundtrip");
        let older = stash(&dir, &envelope(Kind::Session, "a", "older", 10)).expect("parked");
        let newer = stash(&dir, &envelope(Kind::Workspace, "b", "newer", 20)).expect("parked");

        let listed = entries(&dir);
        assert_eq!(listed.len(), 2, "both envelopes are listed");
        assert_eq!(listed[0].path, newer, "newest first");
        assert_eq!(listed[1].path, older);
        assert_eq!(listed[0].kind(), Some(Kind::Workspace));
        assert_eq!(listed[1].kind(), Some(Kind::Session));
        assert_eq!(listed[1].envelope.name, "older");
        assert_eq!(
            listed[1]
                .envelope
                .payload
                .get("title")
                .and_then(|t| t.as_str()),
            Some("older"),
            "the payload travels with the envelope, not as a pointer"
        );

        assert!(purge(&newer), "purging removes the file");
        assert_eq!(entries(&dir).len(), 1, "and the bin shrinks");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Two deletes in the same second hold one order, whatever read_dir returns:
    /// a workspace parks its chats and itself under one stamp, and the bin must
    /// not reshuffle those rows between draws.
    #[test]
    fn same_second_deletes_keep_one_order() {
        let dir = scratch("tie");
        let chat = stash(&dir, &envelope(Kind::Session, "a", "chat", 30)).expect("parked");
        let workspace =
            stash(&dir, &envelope(Kind::Workspace, "b", "workspace", 30)).expect("parked");

        let listed = entries(&dir);
        assert_eq!(listed[0].path, workspace, "the workspace row sits above it");
        assert_eq!(listed[1].path, chat);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A workspace park takes the chats that lived in it, and each one is its own
    /// envelope so a single chat can still come back on its own.
    #[test]
    fn a_workspace_park_takes_its_chats() {
        let dir = scratch("workspace-tree");
        let sessions_dir = dir.join("sessions");
        let bin = dir.join("bin");
        let record = crate::settings::global::WorkspaceRef {
            id: "ws".to_string(),
            name: "ws".to_string(),
            root: dir.join("root").to_string_lossy().to_string(),
            created_at: 0,
            updated_at: 0,
        };
        let chat = crate::model::Session::new("ws", "chat");
        let log_from = crate::history::History::dir_for(&sessions_dir, &chat.id);
        fs::create_dir_all(&log_from).expect("the log directory");
        fs::write(log_from.join("msg-000.parquet"), b"page").expect("a transcript page");
        let sessions = vec![(chat.clone(), log_from.clone())];

        let parked = park_workspace_with_sessions(&record, &sessions, &bin).expect("parked");
        assert!(parked.is_file(), "the workspace envelope is written");
        let listed = entries(&bin);
        assert_eq!(
            listed.len(),
            2,
            "the workspace and its chat are both parked"
        );
        let chat_entry = listed
            .iter()
            .find(|entry| entry.kind() == Some(Kind::Session))
            .expect("the chat is parked");
        assert_eq!(chat_entry.envelope.workspace, "ws");
        assert_eq!(chat_entry.envelope.workspace_name, "ws");
        assert!(
            !log_from.exists(),
            "the pages moved into the bin with the document"
        );
        assert!(
            log_dir(&bin, &chat_entry.envelope).is_dir(),
            "so restoring the chat can move them back"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// An envelope a future build cannot read is skipped, not fatal: one bad file
    /// must not hide the rest of the bin.
    #[test]
    fn an_unreadable_envelope_does_not_hide_the_others() {
        let dir = scratch("skip");
        stash(&dir, &envelope(Kind::Session, "a", "good", 10)).expect("parked");
        fs::create_dir_all(&dir).expect("dir");
        fs::write(dir.join("session-1-broken.json"), b"not json").expect("write");

        let listed = entries(&dir);
        assert_eq!(listed.len(), 1, "the readable one survives");
        assert_eq!(listed[0].envelope.name, "good");
        let _ = fs::remove_dir_all(&dir);
    }
}
