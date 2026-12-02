//! `koke` command-line interface.

use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use koke_core::config::load_config;
use koke_core::fix::{FixSummary, apply_edits, collect_fixes};
use koke_core::markdown::parse_markdown;
use koke_core::rules::analyze_repository;
use koke_core::snapshot::{RepositorySnapshot, load_snapshot};
use koke_core::types::{CheckReport, Diagnostic, Evidence, ReportWarning};
use serde::Serialize;
use tempfile::NamedTempFile;

/// High-precision Markdown documentation rot checker.
#[derive(Parser)]
#[command(name = "koke", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check Markdown files for broken links, heading anchors, stale file paths, commands that
    /// the repository's manifests no longer define, and environment variables removed from env
    /// templates such as `.env.example`.
    ///
    /// With `--fix`, rewrites links and paths whose target was renamed, then reports the problems
    /// that remain.
    ///
    /// Exits 0 when no problems are found, 1 when problems are found, and 2 on errors.
    Check {
        /// Repository root to check.
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Output format.
        #[arg(long, value_enum, default_value_t = Format::Human)]
        format: Format,
        /// Configuration file. Defaults to `koke.toml` in PATH when it exists.
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,
        /// Rewrite renamed link targets and paths in place before reporting.
        #[arg(long)]
        fix: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Human,
    Json,
}

fn main() -> ExitCode {
    let Command::Check {
        path,
        format,
        config,
        fix,
    } = Cli::parse().command;
    match check(&path, format, config.as_deref(), fix) {
        Ok(report) if report.diagnostics.is_empty() => ExitCode::SUCCESS,
        Ok(_) => ExitCode::from(1),
        Err(error) => {
            eprintln!("koke: error: {error}");
            ExitCode::from(2)
        }
    }
}

/// The `--fix --format json` output: the report with a `fixes` field added.
#[derive(Serialize)]
struct FixedReport<'a> {
    #[serde(flatten)]
    report: &'a CheckReport,
    fixes: &'a FixSummary,
}

fn check(
    root: &Path,
    format: Format,
    config: Option<&Path>,
    fix: bool,
) -> Result<CheckReport, Box<dyn Error>> {
    let config = load_config(root, config)?;
    let mut snapshot = load_snapshot(root, &config)?;
    let mut report = analyze_repository(&snapshot, &config);
    let fixes = if fix {
        let fixes = apply_fixes(root, &mut snapshot, &report)?;
        // Spans of the remaining diagnostics moved, and a fixed link may now reach a heading
        // its new target lacks.
        if fixes.applied_edits > 0 {
            report = analyze_repository(&snapshot, &config);
        }
        Some(fixes)
    } else {
        None
    };
    let mut stdout = io::stdout().lock();
    match format {
        Format::Human => {
            for ReportWarning::ShallowGitHistory { message } in &report.warnings {
                eprintln!("koke: warning: {message}");
            }
            write_human(&mut stdout, root, &report, fixes.as_ref())?;
        }
        Format::Json => {
            match &fixes {
                Some(fixes) => serde_json::to_writer_pretty(
                    &mut stdout,
                    &FixedReport {
                        report: &report,
                        fixes,
                    },
                )?,
                None => serde_json::to_writer_pretty(&mut stdout, &report)?,
            }
            writeln!(stdout)?;
        }
    }
    Ok(report)
}

/// Applies every fix in `report` to disk and re-parses the fixed documents into `snapshot`.
///
/// Every file is edited in memory before any is written, so an edit that cannot be applied
/// leaves the repository untouched.
fn apply_fixes(
    root: &Path,
    snapshot: &mut RepositorySnapshot,
    report: &CheckReport,
) -> Result<FixSummary, Box<dyn Error>> {
    let plan = collect_fixes(&report.diagnostics);
    let mut fixed = Vec::with_capacity(plan.len());
    for (path, edits) in &plan {
        let full_path = root.join(path.as_str());
        let source = fs::read_to_string(&full_path)
            .map_err(|error| format!("cannot read {}: {error}", full_path.display()))?;
        let updated = apply_edits(&source, edits)
            .map_err(|error| format!("cannot fix {}: {error}", full_path.display()))?;
        fixed.push((path, full_path, updated));
    }
    for (path, full_path, updated) in fixed {
        write_atomically(&full_path, &updated)
            .map_err(|error| format!("cannot write {}: {error}", full_path.display()))?;
        snapshot
            .documents
            .insert(path.clone(), parse_markdown(path.clone(), &updated));
    }
    Ok(FixSummary {
        applied_edits: plan.values().map(Vec::len).sum(),
        modified_files: plan.into_keys().collect(),
    })
}

/// Replaces `path` with `contents` through a rename, keeping its permissions.
fn write_atomically(path: &Path, contents: &str) -> io::Result<()> {
    let permissions = fs::metadata(path)?.permissions();
    let mut file = NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
    file.write_all(contents.as_bytes())?;
    file.as_file().set_permissions(permissions)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

fn write_human(
    out: &mut impl Write,
    root: &Path,
    report: &CheckReport,
    fixes: Option<&FixSummary>,
) -> io::Result<()> {
    for diagnostic in &report.diagnostics {
        write_diagnostic(out, root, diagnostic)?;
    }
    let checked = plural(report.checked_files, "Markdown file");
    let problem_files = report
        .diagnostics
        .iter()
        .map(|diagnostic| &diagnostic.file)
        .collect::<BTreeSet<_>>()
        .len();
    if let Some(fixes) = fixes.filter(|fixes| fixes.applied_edits > 0) {
        let remaining = if report.diagnostics.is_empty() {
            "no problems remaining".to_owned()
        } else {
            format!(
                "{} remaining in {}",
                plural(report.diagnostics.len(), "problem"),
                plural(problem_files, "file"),
            )
        };
        return writeln!(
            out,
            "koke: applied {} to {}; {remaining} ({checked} checked)",
            plural(fixes.applied_edits, "edit"),
            plural(fixes.modified_files.len(), "file"),
        );
    }
    if report.diagnostics.is_empty() {
        return writeln!(out, "koke: no problems found ({checked} checked)");
    }
    writeln!(
        out,
        "koke: {} in {} ({checked} checked)",
        plural(report.diagnostics.len(), "problem"),
        plural(problem_files, "file"),
    )
}

fn write_diagnostic(out: &mut impl Write, root: &Path, diagnostic: &Diagnostic) -> io::Result<()> {
    let file = if root == Path::new(".") {
        PathBuf::from(diagnostic.file.as_str())
    } else {
        root.join(diagnostic.file.as_str())
    };
    let start = diagnostic.span.start;
    writeln!(
        out,
        "{}:{}:{} [{}] {}",
        file.display(),
        start.line,
        start.column,
        diagnostic.rule,
        diagnostic.message
    )?;
    match (&diagnostic.evidence, &diagnostic.fix) {
        (Evidence::PathRenamed { commit, .. }, Some(fix)) => writeln!(
            out,
            "  = renamed in {}; fix: replace with `{}`",
            short_sha(commit),
            fix.replacement
        ),
        (Evidence::PathRenamed { commit, .. }, None) => {
            writeln!(out, "  = renamed in {}", short_sha(commit))
        }
        (Evidence::PathDeleted { commit, .. }, _) => {
            writeln!(out, "  = deleted in {}", short_sha(commit))
        }
        (Evidence::EnvKeyRemoved { commit, .. }, _) => {
            writeln!(out, "  = removed in {}", short_sha(commit))
        }
        _ => Ok(()),
    }
}

fn short_sha(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}
