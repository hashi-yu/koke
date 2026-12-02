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
    /// the repository's manifests no longer define, environment variables removed from env
    /// templates such as `.env.example`, and code symbols whose definition was removed from Rust,
    /// TypeScript, or JavaScript files.
    ///
    /// With `--fix`, rewrites the links and paths whose target was renamed and that koke can
    /// rewrite safely, then reports the problems that remain.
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
        /// Rewrite renamed link targets and paths in place, where safe, before reporting.
        #[arg(long)]
        fix: bool,
    },
    /// Run the Language Server over stdin and stdout.
    ///
    /// Publishes diagnostics for Markdown files open in the editor as they are opened, edited,
    /// and saved, and offers Quick Fixes for renamed link targets and paths. The first local
    /// workspace folder, else `rootUri`, is the repository root, and its `koke.toml` applies.
    Lsp,
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Human,
    Json,
    Sarif,
}

fn main() -> ExitCode {
    match Cli::parse().command {
        Command::Check {
            path,
            format,
            config,
            fix,
        } => match check(&path, format, config.as_deref(), fix) {
            Ok(report) if report.diagnostics.is_empty() => ExitCode::SUCCESS,
            Ok(_) => ExitCode::from(1),
            Err(error) => {
                eprintln!("koke: error: {error}");
                ExitCode::from(2)
            }
        },
        Command::Lsp => match koke_lsp::run_stdio() {
            Ok(koke_lsp::ExitStatus::Clean) => ExitCode::SUCCESS,
            Ok(koke_lsp::ExitStatus::ExitedWithoutShutdown) => ExitCode::from(1),
            Err(error) => {
                eprintln!("koke: error: {error}");
                ExitCode::from(2)
            }
        },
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
    let snapshot = load_snapshot(root, &config)?;
    let initial_report = analyze_repository(&snapshot, &config);
    let (report, fixes) = if fix {
        let prepared = prepare_fixes(root, &snapshot, &initial_report)?;
        write_prepared_fixes(&prepared.fixed_files)?;
        let report = if prepared.summary.applied_edits > 0 {
            let post_fix_snapshot = load_snapshot(root, &config)?;
            analyze_repository(&post_fix_snapshot, &config)
        } else {
            initial_report
        };
        (report, Some(prepared.summary))
    } else {
        (initial_report, None)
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
        Format::Sarif => {
            serde_json::to_writer_pretty(&mut stdout, &koke_core::sarif::to_sarif(&report))?;
            writeln!(stdout)?;
        }
    }
    Ok(report)
}

struct PreparedFixes {
    summary: FixSummary,
    fixed_files: Vec<(PathBuf, String)>,
}

fn prepare_fixes(
    root: &Path,
    snapshot: &RepositorySnapshot,
    report: &CheckReport,
) -> Result<PreparedFixes, Box<dyn Error>> {
    let plan = collect_fixes(&report.diagnostics);
    let mut fixed_files = Vec::with_capacity(plan.len());
    for (path, edits) in &plan {
        let full_path = root.join(path.as_str());
        let source = fs::read_to_string(&full_path)
            .map_err(|error| format!("cannot read {}: {error}", full_path.display()))?;
        if snapshot.document_sources.get(path) != Some(&source) {
            return Err(format!(
                "cannot fix {}: file changed on disk while koke was running",
                full_path.display()
            )
            .into());
        }
        let fixed = apply_edits(&source, edits)
            .map_err(|error| format!("cannot fix {}: {error}", full_path.display()))?;
        fixed_files.push((full_path, fixed));
    }
    let summary = FixSummary {
        applied_edits: plan.values().map(Vec::len).sum(),
        modified_files: plan.into_keys().collect(),
    };
    Ok(PreparedFixes {
        summary,
        fixed_files,
    })
}

fn write_prepared_fixes(fixed_files: &[(PathBuf, String)]) -> Result<(), Box<dyn Error>> {
    for (path, contents) in fixed_files {
        write_atomically(path, contents)
            .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    }
    Ok(())
}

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
        (Evidence::EnvKeyRemoved { commit, .. } | Evidence::SymbolRemoved { commit, .. }, _) => {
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

#[cfg(test)]
mod tests {
    use koke_core::config::Config;
    use koke_core::types::{
        HistoryState, LineCol, RepoPath, RuleId, Severity, SourceSpan, TextEdit,
    };
    use tempfile::TempDir;

    use super::*;

    const LINK: &str = "[a](old.md)\n";

    fn renamed_link(file: &str) -> Diagnostic {
        let start = LineCol { line: 1, column: 5 };
        let span = SourceSpan {
            byte_start: 4,
            byte_end: 10,
            start,
            end: LineCol {
                line: 1,
                column: 11,
            },
        };
        Diagnostic {
            file: RepoPath::parse(file).unwrap(),
            rule: RuleId::BrokenLink,
            severity: Severity::Error,
            span,
            message: String::new(),
            evidence: Evidence::PathRenamed {
                old_path: RepoPath::parse("old.md").unwrap(),
                new_path: RepoPath::parse("new.md").unwrap(),
                commit: "c1".to_owned(),
            },
            fix: Some(TextEdit {
                span,
                replacement: "new.md".to_owned(),
            }),
        }
    }

    #[test]
    fn fixes_write_nothing_when_a_file_changed_after_the_snapshot() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::write(root.join("a.md"), LINK).unwrap();
        fs::write(root.join("b.md"), LINK).unwrap();
        let snapshot = load_snapshot(root, &Config::default()).unwrap();
        let report = CheckReport {
            history_state: HistoryState::Complete,
            checked_files: 2,
            warnings: Vec::new(),
            diagnostics: vec![renamed_link("a.md"), renamed_link("b.md")],
        };
        let edited = format!("Edited meanwhile.\n{LINK}");
        fs::write(root.join("b.md"), &edited).unwrap();

        let result = prepare_fixes(root, &snapshot, &report)
            .and_then(|prepared| write_prepared_fixes(&prepared.fixed_files));

        assert_eq!(
            result.unwrap_err().to_string(),
            format!(
                "cannot fix {}: file changed on disk while koke was running",
                root.join("b.md").display()
            )
        );
        assert_eq!(fs::read_to_string(root.join("a.md")).unwrap(), LINK);
        assert_eq!(fs::read_to_string(root.join("b.md")).unwrap(), edited);
    }
}
