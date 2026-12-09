//! Bounded source loading and syntax-fact extraction pipeline.
//!
//! Connects inventory, deterministic classification, capability-based source
//! reads, shared byte reservations, and language providers. This operation is
//! synchronous; embedding hosts must invoke it on a bounded worker.

use std::collections::BTreeSet;
use std::path::PathBuf;

use crate::{
    IgnorePolicy, ScanBudget, ScanBudgetError,
    classification::{FileCategory, LanguageId, classify_entry},
    fs::{WorkspaceEntryKind, WorkspaceFs},
    scanner::{ScanStatus, WorkspaceScanReport, scan_workspace_with_policy},
    syntax::{LanguageProvider, ParseControl, ParseInput, ParseLimits, ParseResult, ProviderError},
};

/// Outcome of processing one source file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceFileStatus {
    /// Parsed without syntax errors.
    Parsed,
    /// Parser recovered from malformed syntax and returned partial facts.
    Recovered,
    /// No installed provider supports the classified language.
    Unsupported,
    /// Parsing stopped at a configured per-file output limit.
    Limited,
    /// The file could not be safely read or parsed.
    Failed,
}

/// Why source processing did not produce a complete parse result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SourceIndexDiagnosticKind {
    /// The path was not classified as a source file.
    NotSource,
    /// No provider is registered for this language.
    UnsupportedLanguage(LanguageId),
    /// Inventory metadata did not provide a safe size estimate.
    MissingSize,
    /// A shared resource budget denied the read.
    Budget(ScanBudgetError),
    /// A confined filesystem read failed.
    Filesystem(String),
    /// The provider rejected the input.
    Provider(String),
}

/// A source-processing diagnostic. Messages must not include source contents.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceIndexDiagnostic {
    /// Workspace-relative file path.
    pub path: PathBuf,
    /// Failure or omission category.
    pub kind: SourceIndexDiagnosticKind,
}

/// Overall source-index coverage state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceIndexStatus {
    /// Every supported source file was parsed without recovery.
    Complete,
    /// Some source files were unsupported, failed, or required parser recovery.
    Partial,
    /// The shared budget cancelled the operation.
    Cancelled,
    /// The workspace inventory itself failed.
    Failed,
}

/// Per-file processing result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceFileResult {
    /// Workspace-relative path.
    pub path: PathBuf,
    /// Classified language, if known.
    pub language: Option<LanguageId>,
    /// Processing outcome.
    pub status: SourceFileStatus,
    /// Syntax facts and diagnostics when parsing produced a result.
    pub parse: Option<ParseResult>,
}

/// Result of one inventory and source parsing pass.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceIndexReport {
    /// Overall source-index coverage state.
    pub status: SourceIndexStatus,
    /// Original inventory report, including completeness and diagnostics.
    pub scan: WorkspaceScanReport,
    /// Per-source-file results, ordered by workspace-relative path.
    pub files: Vec<SourceFileResult>,
    /// Source-stage diagnostics.
    pub diagnostics: Vec<SourceIndexDiagnostic>,
    /// Successfully read and parsed files, including recovered parses.
    pub parsed_files: u64,
    /// Source files without a matching provider.
    pub unsupported_files: u64,
    /// Files parsed with error recovery.
    pub recovered_files: u64,
    /// Files whose extraction reached a configured parser output limit.
    pub limited_files: u64,
    /// Files that failed during source loading or parsing.
    pub failed_files: u64,
}

/// Scan a workspace and parse source files using the supplied providers.
///
/// Every file is read through WorkspaceFs. Its no-follow metadata size is
/// reserved against the shared aggregate byte budget before reading. The read
/// limit is the reserved size, so a file that grows between enumeration and
/// reading is rejected rather than silently exceeding the reservation.
///
/// This operation is synchronous and sequential. Hosts should run it on a
/// bounded background worker. The Rust provider checks cancellation and the
/// shared deadline through Tree-sitter's parse-progress callback and during
/// syntax-tree projection. Providers that rely on the default trait method
/// are only checked before and after their parse call. Per-file node, fact,
/// and diagnostic output limits are enforced by providers that implement
/// controlled parsing. No project commands, build scripts, compilers, or
/// package managers are executed.
pub fn index_workspace(
    workspace: &WorkspaceFs,
    budget: &ScanBudget,
    ignore: &IgnorePolicy,
    providers: &[&dyn LanguageProvider],
) -> SourceIndexReport {
    index_workspace_with_limits(
        workspace,
        budget,
        ignore,
        providers,
        &ParseLimits::default(),
    )
}

/// How many reserved files one parallel parse batch covers.
///
/// Parsing is the expensive phase of an index pass and it is pure per file, so
/// a batch of reserved files is parsed concurrently and its results are applied
/// in scan order: the report stays deterministic while the CPU-bound work
/// overlaps instead of running one file at a time.
const PARSE_BATCH: usize = 32;

/// Tally of per-file outcomes the report is built from.
#[derive(Default)]
struct FileCounters {
    parsed: u64,
    unsupported: u64,
    recovered: u64,
    limited: u64,
    failed: u64,
}

/// One source file whose byte budget is reserved and whose parse is pending.
struct PendingFile<'a> {
    path: PathBuf,
    language: LanguageId,
    provider: &'a dyn LanguageProvider,
    max_bytes: usize,
}

/// Outcome of reading and parsing one reserved file.
enum PendingOutcome {
    /// The provider produced facts; the result carries its own status.
    Parsed(ParseResult),
    /// The read or the parse failed, and this is the diagnostic that says why.
    Failed(SourceIndexDiagnosticKind),
}

/// Read and parse one already-reserved file against the shared budget.
fn parse_pending_file(
    workspace: &WorkspaceFs,
    budget: &ScanBudget,
    parse_limits: &ParseLimits,
    file: &PendingFile<'_>,
) -> PendingOutcome {
    let source = match workspace.read_file(&file.path, file.max_bytes) {
        Ok(source) => source,
        Err(error) => {
            return PendingOutcome::Failed(SourceIndexDiagnosticKind::Filesystem(
                error.to_string(),
            ));
        }
    };
    match file.provider.parse_with_control(
        ParseInput {
            workspace_id: workspace.workspace_id(),
            relative_path: &file.path,
            source: &source,
        },
        &ParseControl::new(budget, parse_limits),
    ) {
        Ok(parse) => PendingOutcome::Parsed(parse),
        Err(error) => PendingOutcome::Failed(match &error {
            ProviderError::Budget(error) => SourceIndexDiagnosticKind::Budget(*error),
            _ => SourceIndexDiagnosticKind::Provider(error.to_string()),
        }),
    }
}

/// Parse every pending file in parallel and apply the results in scan order.
///
/// Returns `true` when the batch hit cancellation or the shared deadline, which
/// ends the pass where the sequential loop ended: the files after the
/// interrupted one are left unparsed.
fn flush_pending_files(
    workspace: &WorkspaceFs,
    budget: &ScanBudget,
    parse_limits: &ParseLimits,
    pending: &mut Vec<PendingFile<'_>>,
    files: &mut Vec<SourceFileResult>,
    diagnostics: &mut Vec<SourceIndexDiagnostic>,
    counters: &mut FileCounters,
) -> bool {
    use rayon::prelude::*;

    let mut batch = std::mem::take(pending);
    if batch.is_empty() {
        return false;
    }
    let outcomes: Vec<PendingOutcome> = batch
        .par_iter()
        .map(|file| parse_pending_file(workspace, budget, parse_limits, file))
        .collect();

    let mut interrupted = false;
    for (file, outcome) in batch.drain(..).zip(outcomes) {
        match outcome {
            PendingOutcome::Parsed(parse) => {
                let status = match parse.status {
                    crate::ParseStatus::Complete => SourceFileStatus::Parsed,
                    crate::ParseStatus::Recovered => SourceFileStatus::Recovered,
                    crate::ParseStatus::Limited => SourceFileStatus::Limited,
                    crate::ParseStatus::Failed => SourceFileStatus::Failed,
                };
                if status == SourceFileStatus::Failed {
                    counters.failed = counters.failed.saturating_add(1);
                } else {
                    counters.parsed = counters.parsed.saturating_add(1);
                    if status == SourceFileStatus::Recovered {
                        counters.recovered = counters.recovered.saturating_add(1);
                    }
                    if status == SourceFileStatus::Limited {
                        counters.limited = counters.limited.saturating_add(1);
                    }
                }
                files.push(SourceFileResult {
                    path: file.path,
                    language: Some(file.language),
                    status,
                    parse: Some(parse),
                });
            }
            PendingOutcome::Failed(kind) => {
                interrupted = matches!(
                    kind,
                    SourceIndexDiagnosticKind::Budget(
                        ScanBudgetError::Cancelled | ScanBudgetError::DeadlineExceeded
                    )
                );
                diagnostics.push(SourceIndexDiagnostic {
                    path: file.path.clone(),
                    kind,
                });
                counters.failed = counters.failed.saturating_add(1);
                files.push(SourceFileResult {
                    path: file.path,
                    language: Some(file.language),
                    status: SourceFileStatus::Failed,
                    parse: None,
                });
                if interrupted {
                    break;
                }
            }
        }
    }
    interrupted
}

/// Index a workspace with explicit per-file syntax extraction limits.
pub fn index_workspace_with_limits(
    workspace: &WorkspaceFs,
    budget: &ScanBudget,
    ignore: &IgnorePolicy,
    providers: &[&dyn LanguageProvider],
    parse_limits: &ParseLimits,
) -> SourceIndexReport {
    index_workspace_filtered(workspace, budget, ignore, providers, parse_limits, None)
}

/// Index a workspace whose inventory walk already ran.
///
/// A load that had to fingerprint the tree before it could ask the store - and
/// a patch that already knows which files moved - hold an inventory and would
/// otherwise walk the workspace a second time for this pass alone. Passing the
/// walk in makes one load one walk, and one budget: the entries and files the
/// walk counted are the same entries and files this pass reads, so the limits
/// are spent once instead of once per stage.
///
/// The scan is copied into the returned report, so the caller keeps the
/// inventory it passed; a copy of the entries is cheaper than the walk it
/// replaces.
pub fn index_workspace_scanned(
    workspace: &WorkspaceFs,
    budget: &ScanBudget,
    scan: &WorkspaceScanReport,
    providers: &[&dyn LanguageProvider],
) -> SourceIndexReport {
    index_scanned(
        workspace,
        budget,
        scan,
        providers,
        &ParseLimits::default(),
        None,
    )
}

/// Index only the named source files of a workspace whose walk already ran.
///
/// The sibling of [`index_workspace_subset`] for a caller that holds the
/// inventory: a patch diffs a fresh walk against the per-file manifest, and the
/// files it must re-parse are named by that diff. Every file outside `only` is
/// skipped before it is classified, read or parsed.
pub fn index_workspace_scanned_subset(
    workspace: &WorkspaceFs,
    budget: &ScanBudget,
    scan: &WorkspaceScanReport,
    providers: &[&dyn LanguageProvider],
    only: &BTreeSet<PathBuf>,
) -> SourceIndexReport {
    index_scanned(
        workspace,
        budget,
        scan,
        providers,
        &ParseLimits::default(),
        Some(only),
    )
}

/// Index only the named source files of a workspace.
///
/// An incremental refresh re-parses the files whose metadata moved and reuses
/// the stored graph for everything else, so the parse phase must be able to
/// cover a subset. The scan still walks the whole tree: the inventory it returns
/// is what lets resolvers place an import into a file this pass did not read.
/// Every file outside `only` is skipped before it is classified, read or
/// parsed, and contributes nothing to the returned counters.
pub fn index_workspace_subset(
    workspace: &WorkspaceFs,
    budget: &ScanBudget,
    ignore: &IgnorePolicy,
    providers: &[&dyn LanguageProvider],
    only: &BTreeSet<PathBuf>,
) -> SourceIndexReport {
    index_workspace_filtered(
        workspace,
        budget,
        ignore,
        providers,
        &ParseLimits::default(),
        Some(only),
    )
}

fn index_workspace_filtered(
    workspace: &WorkspaceFs,
    budget: &ScanBudget,
    ignore: &IgnorePolicy,
    providers: &[&dyn LanguageProvider],
    parse_limits: &ParseLimits,
    only: Option<&BTreeSet<PathBuf>>,
) -> SourceIndexReport {
    let scan = scan_workspace_with_policy(workspace, budget, ignore);
    index_scanned(workspace, budget, &scan, providers, parse_limits, only)
}

/// Read and parse the source files one inventory walk accepted.
///
/// The walk is an argument rather than a step here: a load fingerprints the
/// tree before it can ask the store, and a patch diffs a fresh walk against the
/// per-file manifest, so both already hold the inventory this pass reads.
fn index_scanned(
    workspace: &WorkspaceFs,
    budget: &ScanBudget,
    scan: &WorkspaceScanReport,
    providers: &[&dyn LanguageProvider],
    parse_limits: &ParseLimits,
    only: Option<&BTreeSet<PathBuf>>,
) -> SourceIndexReport {
    let mut files = Vec::new();
    let mut diagnostics = Vec::new();
    let mut counters = FileCounters::default();
    let mut pending: Vec<PendingFile<'_>> = Vec::new();

    'entries: for entry in scan
        .entries
        .iter()
        .filter(|entry| entry.kind == WorkspaceEntryKind::File)
    {
        if let Some(only) = only
            && !only.contains(&entry.relative_path)
        {
            continue;
        }
        if let Err(error) = budget.check() {
            diagnostics.push(SourceIndexDiagnostic {
                path: entry.relative_path.clone(),
                kind: SourceIndexDiagnosticKind::Budget(error),
            });
            counters.failed = counters.failed.saturating_add(1);
            break 'entries;
        }

        let Some(classification) = classify_entry(entry) else {
            continue;
        };
        if classification.category != FileCategory::Source {
            continue;
        }
        let Some(language) = classification.language else {
            diagnostics.push(SourceIndexDiagnostic {
                path: entry.relative_path.clone(),
                kind: SourceIndexDiagnosticKind::NotSource,
            });
            counters.failed = counters.failed.saturating_add(1);
            files.push(SourceFileResult {
                path: entry.relative_path.clone(),
                language: None,
                status: SourceFileStatus::Failed,
                parse: None,
            });
            continue;
        };

        let Some(provider) = providers
            .iter()
            .copied()
            .find(|provider| provider.language() == language)
        else {
            diagnostics.push(SourceIndexDiagnostic {
                path: entry.relative_path.clone(),
                kind: SourceIndexDiagnosticKind::UnsupportedLanguage(language),
            });
            counters.unsupported = counters.unsupported.saturating_add(1);
            files.push(SourceFileResult {
                path: entry.relative_path.clone(),
                language: Some(language),
                status: SourceFileStatus::Unsupported,
                parse: None,
            });
            continue;
        };

        let Some(size_bytes) = entry.size_bytes else {
            diagnostics.push(SourceIndexDiagnostic {
                path: entry.relative_path.clone(),
                kind: SourceIndexDiagnosticKind::MissingSize,
            });
            counters.failed = counters.failed.saturating_add(1);
            files.push(SourceFileResult {
                path: entry.relative_path.clone(),
                language: Some(language),
                status: SourceFileStatus::Failed,
                parse: None,
            });
            continue;
        };

        let max_bytes = match usize::try_from(size_bytes) {
            Ok(value) => value,
            Err(_) => {
                diagnostics.push(SourceIndexDiagnostic {
                    path: entry.relative_path.clone(),
                    kind: SourceIndexDiagnosticKind::Budget(ScanBudgetError::FileTooLarge),
                });
                counters.failed = counters.failed.saturating_add(1);
                files.push(SourceFileResult {
                    path: entry.relative_path.clone(),
                    language: Some(language),
                    status: SourceFileStatus::Failed,
                    parse: None,
                });
                continue;
            }
        };

        if let Err(error) = budget.reserve_file_bytes(size_bytes) {
            diagnostics.push(SourceIndexDiagnostic {
                path: entry.relative_path.clone(),
                kind: SourceIndexDiagnosticKind::Budget(error),
            });
            counters.failed = counters.failed.saturating_add(1);
            files.push(SourceFileResult {
                path: entry.relative_path.clone(),
                language: Some(language),
                status: SourceFileStatus::Failed,
                parse: None,
            });
            if matches!(
                error,
                ScanBudgetError::Cancelled | ScanBudgetError::DeadlineExceeded
            ) {
                break 'entries;
            }
            continue;
        }

        pending.push(PendingFile {
            path: entry.relative_path.clone(),
            language,
            provider,
            max_bytes,
        });
        if pending.len() >= PARSE_BATCH
            && flush_pending_files(
                workspace,
                budget,
                parse_limits,
                &mut pending,
                &mut files,
                &mut diagnostics,
                &mut counters,
            )
        {
            break 'entries;
        }
    }

    let _ = flush_pending_files(
        workspace,
        budget,
        parse_limits,
        &mut pending,
        &mut files,
        &mut diagnostics,
        &mut counters,
    );

    files.sort_unstable_by(|left, right| left.path.cmp(&right.path));
    diagnostics.sort_unstable_by(|left, right| left.path.cmp(&right.path));

    let was_cancelled = scan.status == ScanStatus::Cancelled
        || diagnostics.iter().any(|diagnostic| {
            diagnostic.kind == SourceIndexDiagnosticKind::Budget(ScanBudgetError::Cancelled)
        });
    let status = if was_cancelled {
        SourceIndexStatus::Cancelled
    } else {
        match scan.status {
            ScanStatus::Cancelled => SourceIndexStatus::Cancelled,
            ScanStatus::Failed => SourceIndexStatus::Failed,
            ScanStatus::Partial => SourceIndexStatus::Partial,
            ScanStatus::Complete
                if counters.failed > 0
                    || counters.unsupported > 0
                    || counters.recovered > 0
                    || counters.limited > 0 =>
            {
                SourceIndexStatus::Partial
            }
            ScanStatus::Complete => SourceIndexStatus::Complete,
        }
    };

    SourceIndexReport {
        status,
        scan: scan.clone(),
        files,
        diagnostics,
        parsed_files: counters.parsed,
        unsupported_files: counters.unsupported,
        recovered_files: counters.recovered,
        limited_files: counters.limited,
        failed_files: counters.failed,
    }
}

/// Convenience entry point for the initial Rust-only provider set.
pub fn index_rust_workspace(
    workspace: &WorkspaceFs,
    budget: &ScanBudget,
    ignore: &IgnorePolicy,
) -> SourceIndexReport {
    let rust = crate::RustProvider;
    index_workspace(workspace, budget, ignore, &[&rust])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ScanLimits, WorkspaceDescriptor, WorkspaceId};
    use std::{fs, time::Duration};
    use tempfile::tempdir;

    fn limits() -> ScanLimits {
        ScanLimits {
            max_entries: 100,
            max_files: 100,
            max_total_bytes: 1024,
            max_file_bytes: 1024,
            max_depth: 8,
            max_duration: Duration::from_secs(10),
        }
    }

    #[test]
    fn scans_reads_and_parses_rust_sources_with_workspace_identity() {
        let root = tempdir().expect("create workspace");
        fs::create_dir(root.path().join("src")).expect("create src");
        let source = "pub fn answer() -> u8 { 42 }";
        fs::write(root.path().join("src/lib.rs"), source).expect("write Rust source");
        fs::write(root.path().join("README.md"), "# Example").expect("write documentation");

        let descriptor =
            WorkspaceDescriptor::new(WorkspaceId::new(), root.path()).expect("create descriptor");
        let workspace = WorkspaceFs::open(&descriptor).expect("open workspace");
        let budget = ScanBudget::new(limits());
        let report = index_rust_workspace(&workspace, &budget, &IgnorePolicy::default());

        assert_eq!(report.scan.status, ScanStatus::Complete);
        assert_eq!(report.status, SourceIndexStatus::Complete);
        assert_eq!(report.parsed_files, 1);
        assert_eq!(report.unsupported_files, 0);
        assert_eq!(report.failed_files, 0);
        assert_eq!(report.files.len(), 1);
        let parse = report.files[0].parse.as_ref().expect("parse result");
        assert_eq!(parse.workspace_id, workspace.workspace_id());
        assert_eq!(parse.relative_path, PathBuf::from("src/lib.rs"));
        assert!(parse.facts.iter().any(|fact| {
            fact.kind == crate::SyntaxFactKind::Function && fact.name.as_deref() == Some("answer")
        }));
        // The scanner accounts every accepted inventory file, including the
        // non-source README; only the Rust source is read and byte-reserved.
        assert_eq!(budget.usage().files, 2);
        assert_eq!(budget.usage().total_bytes, source.len() as u64);
    }

    #[test]
    fn preserves_explicit_cancellation_in_overall_index_status() {
        let root = tempdir().expect("create workspace");
        let descriptor =
            WorkspaceDescriptor::new(WorkspaceId::new(), root.path()).expect("create descriptor");
        let workspace = WorkspaceFs::open(&descriptor).expect("open workspace");
        let budget = ScanBudget::new(limits());
        budget.cancel();

        let report = index_rust_workspace(&workspace, &budget, &IgnorePolicy::default());

        assert_eq!(report.status, SourceIndexStatus::Cancelled);
        assert_eq!(report.scan.status, ScanStatus::Cancelled);
    }

    #[test]
    fn reports_unsupported_languages_without_dropping_inventory() {
        let root = tempdir().expect("create workspace");
        fs::write(root.path().join("main.py"), "print('hello')").expect("write Python source");
        let descriptor =
            WorkspaceDescriptor::new(WorkspaceId::new(), root.path()).expect("create descriptor");
        let workspace = WorkspaceFs::open(&descriptor).expect("open workspace");
        let budget = ScanBudget::new(limits());

        let report = index_rust_workspace(&workspace, &budget, &IgnorePolicy::default());

        assert_eq!(report.scan.entries.len(), 1);
        assert_eq!(report.unsupported_files, 1);
        assert_eq!(report.status, SourceIndexStatus::Partial);
        assert_eq!(report.files[0].status, SourceFileStatus::Unsupported);
        assert_eq!(budget.usage().total_bytes, 0);
    }

    #[test]
    fn refuses_to_read_files_over_per_file_or_aggregate_byte_limits() {
        let root = tempdir().expect("create workspace");
        fs::write(root.path().join("main.rs"), "fn main() {}").expect("write Rust source");
        let descriptor =
            WorkspaceDescriptor::new(WorkspaceId::new(), root.path()).expect("create descriptor");
        let workspace = WorkspaceFs::open(&descriptor).expect("open workspace");
        let budget = ScanBudget::new(ScanLimits {
            max_total_bytes: 4,
            max_file_bytes: 4,
            ..limits()
        });

        let report = index_rust_workspace(&workspace, &budget, &IgnorePolicy::default());

        assert_eq!(report.failed_files, 1);
        assert!(matches!(
            report.diagnostics[0].kind,
            SourceIndexDiagnosticKind::Budget(ScanBudgetError::FileTooLarge)
        ));
        assert_eq!(budget.usage().total_bytes, 0);
    }

    #[test]
    fn applies_per_file_fact_limits_and_marks_coverage_partial() {
        let root = tempdir().expect("create workspace");
        fs::write(
            root.path().join("main.rs"),
            "fn first() {} fn second() {} fn third() {}",
        )
        .expect("write Rust source");
        let descriptor =
            WorkspaceDescriptor::new(WorkspaceId::new(), root.path()).expect("create descriptor");
        let workspace = WorkspaceFs::open(&descriptor).expect("open workspace");
        let budget = ScanBudget::new(limits());
        let parse_limits = ParseLimits {
            max_nodes: 1000,
            max_facts: 1,
            max_diagnostics: 10,
        };

        let report = index_workspace_with_limits(
            &workspace,
            &budget,
            &IgnorePolicy::default(),
            &[&crate::RustProvider],
            &parse_limits,
        );

        assert_eq!(report.status, SourceIndexStatus::Partial);
        assert_eq!(report.limited_files, 1);
        assert_eq!(report.files[0].status, SourceFileStatus::Limited);
        let parse = report.files[0].parse.as_ref().expect("limited parse");
        assert_eq!(parse.facts.len(), 1);
        assert_eq!(parse.limit_reason, Some(crate::ParseLimitKind::Facts));
    }

    #[test]
    fn malformed_source_keeps_recovered_facts_and_is_counted_as_parsed() {
        let root = tempdir().expect("create workspace");
        fs::write(root.path().join("main.rs"), "fn good() {} fn broken( {")
            .expect("write malformed Rust source");
        let descriptor =
            WorkspaceDescriptor::new(WorkspaceId::new(), root.path()).expect("create descriptor");
        let workspace = WorkspaceFs::open(&descriptor).expect("open workspace");
        let budget = ScanBudget::new(limits());

        let report = index_rust_workspace(&workspace, &budget, &IgnorePolicy::default());

        assert_eq!(report.parsed_files, 1);
        assert_eq!(report.recovered_files, 1);
        assert_eq!(report.status, SourceIndexStatus::Partial);
        assert_eq!(report.files[0].status, SourceFileStatus::Recovered);
        assert!(
            report.files[0]
                .parse
                .as_ref()
                .is_some_and(|parse| !parse.diagnostics.is_empty())
        );
    }
}

// probe3

// probe6
