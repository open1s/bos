//! The folders bsh owns in a workspace, kept out of the reader's git.
//!
//! A workspace carries three of them: `.bsh` (settings, sessions, policy
//! templates), `.bsh-run` (the scratch directories `run_code` executes in) and
//! `.bsh-spill` (tool output the model cap cut, kept for `read_file`). They are
//! bsh's own state, none of it belongs in a commit, and each one appeared in
//! `git status` as an untracked folder the moment bsh created it.
//!
//! Every folder now carries its own `.gitignore` from the moment bsh creates
//! it, so the checkout stays clean without the reader maintaining a rule in the
//! repository root - which also covers a workspace that sits below the top of
//! its repository, where a root rule would have to spell out the nested path.
//!
//! The rule is `*`: it matches every name at every depth below the folder that
//! carries it, so the ignore file ignores itself too and git reports nothing at
//! all - not even the directory. A `.gitignore` that already exists is the
//! reader's and is never rewritten.

use std::path::Path;

/// The ignore file git reads in a directory.
pub(crate) const GITIGNORE: &str = ".gitignore";

/// The body written into a folder bsh owns: a note saying who wrote it, then
/// every name at every depth.
pub(crate) const IGNORE_EVERYTHING: &str =
    "# bsh keeps this folder and everything under it out of version control.\n*\n";

/// Create `dir` and leave a `.gitignore` in it that hides the folder and its
/// contents from git.
///
/// Idempotent and cheap: an existing ignore file is left untouched, so a reader
/// who narrows or extends the rule keeps their version. A folder bsh cannot
/// write is reported, and every caller treats that as the logging it is - the
/// work the folder exists for must not fail over a version-control file.
pub(crate) fn keep_untracked(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let file = dir.join(GITIGNORE);
    if file.exists() {
        return Ok(());
    }
    std::fs::write(file, IGNORE_EVERYTHING)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::Command;

    /// A scratch workspace under target/, removed on the way in.
    fn scratch(label: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/bsh-untracked")
            .join(format!("{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch workspace");
        dir
    }

    /// Run git in `root` and return its stdout.
    fn git(root: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    #[test]
    fn the_rule_hides_the_folder_and_everything_under_it() {
        let root = scratch("hidden");
        let dir = root.join(".bsh-run");
        keep_untracked(&dir).expect("the folder");
        std::fs::create_dir_all(dir.join("session").join("deeper")).expect("a nested folder");
        std::fs::write(dir.join("session").join("deeper").join("code-0.py"), "")
            .expect("a scratch file");
        git(&root, &["init", "-q"]);
        // git is the judge: nothing in the repository is untracked, and the
        // ignore file itself is ignored with the rest of the folder.
        assert_eq!(git(&root, &["status", "--porcelain"]), "");
        assert_eq!(
            git(&root, &["check-ignore", ".bsh-run/.gitignore"]),
            ".bsh-run/.gitignore\n"
        );
    }

    #[test]
    fn a_workspace_below_the_repository_top_is_covered_by_its_own_folder() {
        let repo = scratch("nested");
        let workspace = repo.join("crates").join("app");
        std::fs::create_dir_all(&workspace).expect("the workspace");
        keep_untracked(&workspace.join(".bsh")).expect("the folder");
        std::fs::write(workspace.join(".bsh").join("annotations.json"), "{}").expect("a file");
        git(&repo, &["init", "-q"]);
        assert_eq!(git(&repo, &["status", "--porcelain"]), "");
    }

    #[test]
    fn an_existing_ignore_file_is_the_readers_and_stays() {
        let root = scratch("kept");
        let dir = root.join(".bsh-spill");
        std::fs::create_dir_all(&dir).expect("the folder");
        std::fs::write(dir.join(GITIGNORE), "!../keep.json\n").expect("the reader's rules");
        keep_untracked(&dir).expect("the folder");
        assert_eq!(
            std::fs::read_to_string(dir.join(GITIGNORE)).expect("the rules"),
            "!../keep.json\n"
        );
    }

    #[test]
    fn the_folder_is_created_when_it_is_missing() {
        let root = scratch("created");
        let dir = root.join(".bsh").join("settings");
        keep_untracked(&dir).expect("the folder");
        assert!(dir.is_dir());
        assert_eq!(
            std::fs::read_to_string(dir.join(GITIGNORE)).expect("the rules"),
            IGNORE_EVERYTHING
        );
    }
}
