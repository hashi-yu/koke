//! `koke` command-line interface.

use std::error::Error;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use koke_core::config::load_config;
use koke_core::rules::analyze_repository;
use koke_core::snapshot::load_snapshot;
use koke_core::types::{CheckReport, Diagnostic, Evidence, ReportWarning};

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
    } = Cli::parse().command;
    match check(&path, format, config.as_deref()) {
        Ok(report) if report.diagnostics.is_empty() => ExitCode::SUCCESS,
        Ok(_) => ExitCode::from(1),
        Err(error) => {
            eprintln!("koke: error: {error}");
            ExitCode::from(2)
        }
    }
}

fn check(
    root: &Path,
    format: Format,
    config: Option<&Path>,
) -> Result<CheckReport, Box<dyn Error>> {
    let config = load_config(root, config)?;
    let snapshot = load_snapshot(root, &config)?;
    let report = analyze_repository(&snapshot, &config);
    let mut stdout = io::stdout().lock();
    match format {
        Format::Human => {
            for ReportWarning::ShallowGitHistory { message } in &report.warnings {
                eprintln!("koke: warning: {message}");
            }
            write_human(&mut stdout, root, &report)?;
        }
        Format::Json => {
            serde_json::to_writer_pretty(&mut stdout, &report)?;
            writeln!(stdout)?;
        }
    }
    Ok(report)
}

fn write_human(out: &mut impl Write, root: &Path, report: &CheckReport) -> io::Result<()> {
    for diagnostic in &report.diagnostics {
        write_diagnostic(out, root, diagnostic)?;
    }
    let checked = plural(report.checked_files, "Markdown file");
    if report.diagnostics.is_empty() {
        return writeln!(out, "koke: no problems found ({checked} checked)");
    }
    let files = report
        .diagnostics
        .iter()
        .map(|diagnostic| &diagnostic.file)
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    writeln!(
        out,
        "koke: {} in {} ({checked} checked)",
        plural(report.diagnostics.len(), "problem"),
        plural(files, "file"),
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
