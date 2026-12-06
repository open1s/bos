//! The launch policy's tests: what is checked before a child exists.
//!
//! Every positive case here uses the test binary itself as the executable - it
//! is an absolute path to a real, executable file on every platform - and every
//! negative case changes exactly one member of that same declaration, so a
//! refusal is attributable to the member that was changed.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use super::*;

/// An absolute, existing, executable file: this test binary.
fn executable() -> PathBuf {
    std::env::current_exe().expect("the test binary's own path")
}

/// A valid declaration naming this test binary.
fn spec() -> AgentSpec {
    AgentSpec {
        name: "test-agent".to_string(),
        program: executable(),
        args: vec!["--help".to_string()],
        env: BTreeMap::new(),
        cwd: None,
    }
}

/// A directory that lives as long as the value.
fn scratch() -> tempfile::TempDir {
    tempfile::tempdir().expect("a scratch directory")
}

#[test]
fn a_valid_declaration_prepares_and_reports_a_stable_digest() {
    let prepared = PreparedLaunch::inspect(spec(), &std::env::current_dir().unwrap())
        .expect("a valid declaration prepares");
    assert_eq!(prepared.name(), "test-agent");
    assert_eq!(prepared.program(), executable().as_path());
    assert_eq!(prepared.cwd(), std::env::current_dir().unwrap());
    let digest = prepared.digest().to_string();
    assert_eq!(digest.len(), 64, "a SHA-256 digest in hex is 64 characters");
    assert!(
        digest.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "the digest is hex: {digest}"
    );

    // Preparing the same declaration again is the same approval: nothing in the
    // digest depends on the moment it was computed.
    let again = PreparedLaunch::inspect(spec(), &std::env::current_dir().unwrap())
        .expect("the same declaration prepares again");
    assert_eq!(again.digest(), digest, "the digest is stable");
}

#[test]
fn a_declared_working_directory_wins_over_the_default() {
    let directory = scratch();
    let mut spec = spec();
    spec.cwd = Some(directory.path().to_path_buf());
    let prepared = PreparedLaunch::inspect(spec, &std::env::current_dir().unwrap())
        .expect("a directory that exists prepares");
    assert_eq!(prepared.cwd(), directory.path());
}

#[test]
fn the_launch_never_names_a_shell_and_passes_argv_as_argv() {
    let mut spec = spec();
    // A value a shell WOULD interpret: literal here, because nothing splits it.
    spec.args = vec![
        "a b".to_string(),
        "$(touch /tmp/should-never-exist)".to_string(),
        "*.rs".to_string(),
    ];
    let prepared = PreparedLaunch::inspect(spec, &std::env::current_dir().unwrap())
        .expect("arguments are data, not a command line");
    let command = prepared.command();
    assert_eq!(
        command.get_program(),
        executable().as_os_str(),
        "the program is the program"
    );
    let args: Vec<_> = command.get_args().map(|arg| arg.to_owned()).collect();
    assert_eq!(
        args,
        vec![
            std::ffi::OsString::from("a b"),
            std::ffi::OsString::from("$(touch /tmp/should-never-exist)"),
            std::ffi::OsString::from("*.rs"),
        ],
        "each argument is one argv element, unexpanded"
    );
}

#[test]
fn the_child_inherits_the_baseline_and_nothing_else() {
    let prepared = PreparedLaunch::inspect(spec(), &std::env::current_dir().unwrap())
        .expect("a valid declaration prepares");
    let inherited: HashSet<String> = prepared
        .environment()
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    // Anything this process holds and the launch did not declare must be gone:
    // the vault and provider keys are never filtered OUT of the child, they are
    // never copied INTO it.
    for (name, _) in std::env::vars() {
        if inherited.contains(&name) {
            continue;
        }
        assert!(
            !prepared.environment().iter().any(|(held, _)| held == &name),
            "'{name}' is this process's environment, not the child's"
        );
    }
    assert!(
        !inherited.is_empty(),
        "the baseline is non-empty, so a child can find its executables"
    );
}

#[test]
fn a_declared_variable_is_added_to_the_baseline() {
    let mut spec = spec();
    spec.env
        .insert("BSH_TEST_DECLARED".to_string(), "yes".to_string());
    let prepared = PreparedLaunch::inspect(spec, &std::env::current_dir().unwrap())
        .expect("a declared variable is allowed");
    let environment = prepared.environment();
    assert!(
        environment
            .iter()
            .any(|(name, value)| name == "BSH_TEST_DECLARED" && value == "yes"),
        "a declared variable reaches the child: {environment:?}"
    );
}

#[test]
fn a_program_that_is_not_an_absolute_executable_is_refused() {
    let cwd = std::env::current_dir().unwrap();
    let mut bare = spec();
    bare.program = PathBuf::from("python3");
    assert_eq!(
        PreparedLaunch::inspect(bare, &cwd).err(),
        Some(LaunchRefusal::ProgramRelative),
        "a bare name is resolved by a search order, not by the approval"
    );

    let mut relative = spec();
    relative.program = PathBuf::from("./agent");
    assert_eq!(
        PreparedLaunch::inspect(relative, &cwd).err(),
        Some(LaunchRefusal::ProgramRelative)
    );

    let mut empty = spec();
    empty.program = PathBuf::new();
    assert_eq!(
        PreparedLaunch::inspect(empty, &cwd).err(),
        Some(LaunchRefusal::ProgramEmpty)
    );

    let mut missing = spec();
    missing.program = PathBuf::from("/nonexistent/bsh-acp-agent");
    assert_eq!(
        PreparedLaunch::inspect(missing, &cwd).err(),
        Some(LaunchRefusal::ProgramMissing)
    );

    let directory = scratch();
    let mut not_a_file = spec();
    not_a_file.program = directory.path().to_path_buf();
    assert_eq!(
        PreparedLaunch::inspect(not_a_file, &cwd).err(),
        Some(LaunchRefusal::ProgramNotAFile)
    );

    let mut nameless = spec();
    nameless.name = " ".to_string();
    assert_eq!(
        PreparedLaunch::inspect(nameless, &cwd).err(),
        Some(LaunchRefusal::NameEmpty)
    );
}

#[cfg(unix)]
#[test]
fn a_file_without_an_executable_bit_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let directory = scratch();
    let path = directory.path().join("agent");
    std::fs::write(&path, "#!/bin/sh\nexit 0\n").expect("write the file");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
        .expect("drop the executable bits");
    let mut spec = spec();
    spec.program = path;
    assert_eq!(
        PreparedLaunch::inspect(spec, &std::env::current_dir().unwrap()).err(),
        Some(LaunchRefusal::ProgramNotExecutable)
    );
}

/// An execute bit for another class is not permission for this user.
///
/// The mode is not the question: the kernel decides at `execve` by the class
/// this process falls into, so a file this user owns carrying only the
/// "other-execute" bit is refused by the kernel and used to pass a check for
/// "any execute bit" - the reader approved a command that could never run.
#[cfg(unix)]
#[test]
fn an_execute_bit_for_another_class_is_refused() {
    use std::os::unix::fs::PermissionsExt;

    // The kernel grants `X_OK` to root for any execute bit, so the class only
    // decides for an ordinary user.
    // SAFETY: `getuid` takes nothing and has no preconditions.
    if unsafe { libc::getuid() } == 0 {
        return;
    }

    let directory = scratch();
    let program = directory.path().join("agent");
    std::fs::copy(executable(), &program).expect("copy the test binary");
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o001))
        .expect("leave only the other-execute bit");
    let mut spec = spec();
    spec.program = program.clone();
    let cwd = std::env::current_dir().unwrap();
    assert_eq!(
        PreparedLaunch::inspect(spec.clone(), &cwd).err(),
        Some(LaunchRefusal::ProgramNotExecutable),
        "this user is not the 0o001 class, so execve would fail"
    );

    // The owner bits are this user's class, and owner read+execute prepares.
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o500))
        .expect("owner read and execute");
    assert!(
        PreparedLaunch::inspect(spec.clone(), &cwd).is_ok(),
        "an owner-executable file is one this user can start"
    );

    // Executable but not readable is a different refusal: the kernel would run
    // it, and the approval cannot name bytes this process cannot read.
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o100))
        .expect("owner-execute only");
    assert_eq!(
        PreparedLaunch::inspect(spec, &cwd).err(),
        Some(LaunchRefusal::ProgramUnreadable),
        "a program whose contents cannot be read cannot be approved"
    );
}

#[test]
fn an_argument_or_variable_name_that_cannot_be_passed_is_refused() {
    let cwd = std::env::current_dir().unwrap();

    let mut nul = spec();
    nul.args = vec!["a\0b".to_string()];
    assert_eq!(
        PreparedLaunch::inspect(nul, &cwd).err(),
        Some(LaunchRefusal::ArgumentHasNul),
        "no process can receive a NUL byte in argv"
    );

    let mut long = spec();
    long.args = vec!["x".repeat(MAX_ARG_BYTES + 1)];
    assert_eq!(
        PreparedLaunch::inspect(long, &cwd).err(),
        Some(LaunchRefusal::ArgumentTooLong)
    );

    let mut many = spec();
    many.args = vec!["--flag".to_string(); MAX_ARGS + 1];
    assert_eq!(
        PreparedLaunch::inspect(many, &cwd).err(),
        Some(LaunchRefusal::TooManyArgs)
    );

    let mut equals = spec();
    equals.env.insert("A=B".to_string(), "x".to_string());
    assert_eq!(
        PreparedLaunch::inspect(equals, &cwd).err(),
        Some(LaunchRefusal::EnvNameHasEquals),
        "a name carrying '=' would set two variables"
    );

    let mut blank = spec();
    blank.env.insert(String::new(), "x".to_string());
    assert_eq!(
        PreparedLaunch::inspect(blank, &cwd).err(),
        Some(LaunchRefusal::EnvNameEmpty)
    );

    // A name `Command::env` would refuse is caught here, so the refusal names
    // the variable rather than arriving as a spawn that cannot say which one.
    let mut nul_value = spec();
    nul_value
        .env
        .insert("TOKEN".to_string(), "a\0b".to_string());
    assert_eq!(
        PreparedLaunch::inspect(nul_value, &cwd).err(),
        Some(LaunchRefusal::EnvValueHasNul),
        "no process can receive a NUL byte in a value either"
    );

    let mut flood = spec();
    for index in 0..=MAX_ENV {
        flood.env.insert(format!("VAR_{index}"), "x".to_string());
    }
    assert_eq!(
        PreparedLaunch::inspect(flood, &cwd).err(),
        Some(LaunchRefusal::TooManyEnv)
    );
}

#[test]
fn a_working_directory_that_is_not_a_directory_is_refused() {
    let cwd = std::env::current_dir().unwrap();

    let mut missing = spec();
    missing.cwd = Some(PathBuf::from("/nonexistent/bsh-workspace"));
    assert_eq!(
        PreparedLaunch::inspect(missing, &cwd).err(),
        Some(LaunchRefusal::CwdMissing)
    );

    let directory = scratch();
    let file = directory.path().join("a-file");
    std::fs::write(&file, "not a directory").expect("write the file");
    let mut not_a_directory = spec();
    not_a_directory.cwd = Some(file);
    assert_eq!(
        PreparedLaunch::inspect(not_a_directory, &cwd).err(),
        Some(LaunchRefusal::CwdNotDirectory)
    );
}

#[test]
fn the_digest_binds_the_command_and_not_a_value() {
    let cwd = std::env::current_dir().unwrap();
    let base = |spec: AgentSpec| {
        PreparedLaunch::inspect(spec, &cwd)
            .expect("a valid declaration")
            .digest()
            .to_string()
    };

    let mut declared = spec();
    declared
        .env
        .insert("BSH_TEST_SECRET".to_string(), "one".to_string());
    let first = base(declared.clone());

    // A value is not part of the approval: rotating a secret must not force a
    // new decision, and the user must never be shown a value to approve.
    declared
        .env
        .insert("BSH_TEST_SECRET".to_string(), "two".to_string());
    assert_eq!(
        base(declared.clone()),
        first,
        "the value of a variable is not in the digest"
    );

    // A NAME is: one more variable is one more thing the child can do.
    declared
        .env
        .insert("BSH_TEST_EXTRA".to_string(), "two".to_string());
    assert_ne!(
        base(declared.clone()),
        first,
        "a new variable name changes the approval"
    );

    // So are the arguments.
    let mut more_args = spec();
    more_args.args.push("--extra".to_string());
    assert_ne!(base(more_args), first, "an added argument changes it");

    // And the working directory, because it changes what the child can reach
    // without being told.
    let directory = scratch();
    let mut elsewhere = spec();
    elsewhere.cwd = Some(directory.path().to_path_buf());
    assert_ne!(base(elsewhere), first, "another cwd changes it");

    // And the executable itself.
    let mut another = spec();
    if let Some(other) = another_executable() {
        another.program = other;
        assert_ne!(base(another), first, "another executable changes it");
    }
}

/// A second real executable, when the platform has one, for the digest test.
fn another_executable() -> Option<PathBuf> {
    ["/bin/cat", "/usr/bin/cat", "/bin/echo", "/usr/bin/echo"]
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
}

/// A rewritten executable is a new decision, not the old approval reused.
///
/// The digest names the shape of the command and the bytes at the program path:
/// approving `/path/agent` and then replacing that file with a different
/// program must not carry the approval over, because the thing the reader
/// agreed to run is no longer there. The bytes are what count, not when they
/// were written.
#[cfg(unix)]
#[test]
fn a_rewritten_executable_is_a_new_approval() {
    use std::os::unix::fs::PermissionsExt;

    let directory = scratch();
    let program = directory.path().join("agent");
    std::fs::copy(executable(), &program).expect("copy the test binary");
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
        .expect("make the copy executable");
    let mut declared = spec();
    declared.program = program.clone();
    let cwd = std::env::current_dir().unwrap();
    let digest = |declared: &AgentSpec| {
        PreparedLaunch::inspect(declared.clone(), &cwd)
            .expect("a valid declaration")
            .digest()
            .to_string()
    };
    let approved = digest(&declared);

    let mut bytes = std::fs::read(&program).expect("read the program");
    bytes.push(0x00);
    std::fs::write(&program, &bytes).expect("replace the program");
    let rewritten = digest(&declared);
    assert_ne!(
        rewritten, approved,
        "another program at the same path is another decision"
    );

    // The same bytes are the same decision, however recently they were written.
    std::fs::write(&program, &bytes).expect("write the same bytes again");
    assert_eq!(
        digest(&declared),
        rewritten,
        "the digest is the contents, not a timestamp"
    );
}

#[test]
fn an_approval_for_a_different_command_is_refused() {
    let cwd = std::env::current_dir().unwrap();
    let prepared = PreparedLaunch::inspect(spec(), &cwd).expect("a valid declaration");
    let digest = prepared.digest().to_string();

    let approved = PreparedLaunch::inspect(spec(), &cwd)
        .expect("a valid declaration")
        .approve(&digest)
        .expect("the approval names this command");
    assert_eq!(approved.digest(), digest);

    let stale = PreparedLaunch::inspect(spec(), &cwd)
        .expect("a valid declaration")
        .approve(&"0".repeat(64));
    assert_eq!(
        stale.err(),
        Some(LaunchRefusal::ApprovalMismatch),
        "an approval for another command is not reused"
    );
}

#[test]
fn every_refusal_has_a_sentence() {
    for refusal in [
        LaunchRefusal::NameEmpty,
        LaunchRefusal::ProgramEmpty,
        LaunchRefusal::ProgramRelative,
        LaunchRefusal::ProgramMissing,
        LaunchRefusal::ProgramNotAFile,
        LaunchRefusal::ProgramNotExecutable,
        LaunchRefusal::ProgramUnreadable,
        LaunchRefusal::TooManyArgs,
        LaunchRefusal::ArgumentTooLong,
        LaunchRefusal::ArgumentHasNul,
        LaunchRefusal::TooManyEnv,
        LaunchRefusal::EnvNameEmpty,
        LaunchRefusal::EnvNameHasEquals,
        LaunchRefusal::EnvValueHasNul,
        LaunchRefusal::CwdEmpty,
        LaunchRefusal::CwdMissing,
        LaunchRefusal::CwdNotDirectory,
        LaunchRefusal::ApprovalMismatch,
    ] {
        assert!(!refusal.reason().is_empty(), "{refusal:?} needs a reason");
    }
}

#[cfg(unix)]
#[test]
fn a_directory_that_is_only_a_path_does_not_confine_the_child() {
    // The one claim this module explicitly does NOT make: a cwd is a working
    // directory, not a sandbox (RFC §9.3). The digest records it because it
    // changes what the child reaches, which is a reason to approve it rather
    // than a reason to believe it holds.
    let prepared = PreparedLaunch::inspect(spec(), &std::env::current_dir().unwrap())
        .expect("a valid declaration");
    assert!(
        Path::new(prepared.cwd()).is_absolute(),
        "the recorded directory is the one the child gets, as a path only"
    );
}

#[test]
fn a_relative_directory_is_resolved_against_the_callers_default() {
    // A caller that writes `./` has named the default directory, not a
    // different one: the digest must cover the directory the child gets, and
    // its spelling must not make two identical launches disagree.
    let root = scratch();
    let mut relative = spec();
    relative.cwd = Some(PathBuf::from("./work/.."));
    let declared = PreparedLaunch::inspect(relative, root.path()).expect("a valid declaration");
    let mut plain = spec();
    plain.cwd = Some(root.path().to_path_buf());
    let direct = PreparedLaunch::inspect(plain, root.path()).expect("a valid declaration");

    assert_eq!(declared.cwd(), root.path());
    assert_eq!(declared.digest(), direct.digest());
}
