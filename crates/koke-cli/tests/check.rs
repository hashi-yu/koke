//! End-to-end tests: real Git repositories in temporary directories, checked by the `koke`
//! binary.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

/// A temporary directory, optionally a Git repository, isolated from user Git config and from
/// any repository that encloses the temp directory.
struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn plain() -> Self {
        Self {
            dir: TempDir::new().unwrap(),
        }
    }

    fn repo() -> Self {
        let fixture = Self::plain();
        fixture.git(&["init", "--quiet"]);
        fixture
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn write(&self, relative: &str, contents: &str) {
        let path = self.root().join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn git(&self, args: &[&str]) -> String {
        let output = hermetic(Command::new("git"))
            .args([
                "-c",
                "user.name=koke",
                "-c",
                "user.email=koke@example.com",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .current_dir(self.root())
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// Stages everything, commits, and returns the new commit hash.
    fn commit(&self, message: &str) -> String {
        self.git(&["add", "--all"]);
        self.git(&["commit", "--quiet", "--message", message]);
        self.git(&["rev-parse", "HEAD"])
    }

    /// Clones this repository with `--depth 1`. A `file://` URL makes Git honor the depth.
    fn shallow_clone(&self) -> Fixture {
        let clone = Self::plain();
        let url = format!("file://{}", self.root().display());
        let target = clone.root().join("clone");
        self.git(&[
            "clone",
            "--quiet",
            "--depth",
            "1",
            &url,
            target.to_str().unwrap(),
        ]);
        Fixture { dir: clone.dir }
    }
}

/// Keeps Git from reading user config or discovering a repository that encloses the system
/// temp directory, where every fixture lives.
fn hermetic(mut command: Command) -> Command {
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CEILING_DIRECTORIES", std::env::temp_dir())
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE");
    command
}

fn koke(root: &Path, args: &[&str]) -> Output {
    hermetic(Command::new(env!("CARGO_BIN_EXE_koke")))
        .arg("check")
        .arg(root)
        .args(args)
        .output()
        .unwrap()
}

fn json_report(root: &Path) -> (i32, Value) {
    let output = koke(root, &["--format", "json"]);
    let report = serde_json::from_slice(&output.stdout).unwrap();
    (output.status.code().unwrap(), report)
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn evidence(report: &Value) -> Vec<&Value> {
    report["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|diagnostic| &diagnostic["evidence"])
        .collect()
}

#[test]
fn clean_repository_exits_zero() {
    let repo = Fixture::repo();
    repo.write(
        "README.md",
        "# Project\n\nRead the [guide](docs/guide.md#usage) and [CI](.github/workflows/ci.yml).\n",
    );
    repo.write("docs/guide.md", "# Guide\n\n## Usage\n");
    repo.write(".github/workflows/ci.yml", "on: push\n");
    repo.commit("initial");

    let output = koke(repo.root(), &[]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(stdout(&output).contains("no problems found (2 Markdown files checked)"));
    assert_eq!(stderr(&output), "");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 0);
    assert_eq!(
        report,
        json!({"history_state": "complete", "checked_files": 2, "warnings": [], "diagnostics": []})
    );
}

#[test]
fn renamed_link_target_reports_commit_and_fix() {
    let repo = Fixture::repo();
    repo.write("docs/old.md", "# Old\n\n## Usage\n");
    repo.write(
        "README.md",
        "# Project\n\nSee [usage](docs/old.md#usage).\n",
    );
    repo.commit("add docs");
    repo.git(&["mv", "docs/old.md", "docs/new.md"]);
    let rename_commit = repo.commit("rename docs");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1);
    let diagnostic = &report["diagnostics"][0];
    assert_eq!(diagnostic["file"], "README.md");
    assert_eq!(diagnostic["rule"], "broken-link");
    assert_eq!(diagnostic["severity"], "error");
    assert_eq!(diagnostic["span"]["start"], json!({"line": 3, "column": 5}));
    assert_eq!(
        diagnostic["evidence"],
        json!({
            "kind": "path_renamed",
            "old_path": "docs/old.md",
            "new_path": "docs/new.md",
            "commit": rename_commit,
        })
    );
    assert_eq!(diagnostic["fix"]["replacement"], "docs/new.md#usage");
    assert_eq!(report["diagnostics"].as_array().unwrap().len(), 1);

    let output = koke(repo.root(), &[]);
    assert_eq!(output.status.code(), Some(1));
    let root = repo.root().display();
    assert_eq!(
        stdout(&output),
        format!(
            "{root}/README.md:3:5 [broken-link] link target `docs/old.md` was renamed to \
             `docs/new.md`\n  = renamed in {}; fix: replace with `docs/new.md#usage`\n\
             koke: 1 problem in 1 file (2 Markdown files checked)\n",
            &rename_commit[..7]
        )
    );
}

#[test]
fn multi_hop_rename_points_at_final_path() {
    let repo = Fixture::repo();
    repo.write("a.md", "# A\n");
    repo.write("README.md", "[a](a.md)\n");
    repo.commit("add a");
    repo.git(&["mv", "a.md", "b.md"]);
    let first_rename = repo.commit("a to b");
    fs::create_dir(repo.root().join("docs")).unwrap();
    repo.git(&["mv", "b.md", "docs/c.md"]);
    repo.commit("b to c");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1);
    assert_eq!(
        evidence(&report),
        [&json!({
            "kind": "path_renamed",
            "old_path": "a.md",
            "new_path": "docs/c.md",
            "commit": first_rename,
        })]
    );
}

#[test]
fn deleted_link_target_reports_deleting_commit() {
    let repo = Fixture::repo();
    repo.write("docs/legacy.md", "# Legacy\n");
    repo.write(
        "README.md",
        "![diagram](docs/legacy.md)\n[missing](docs/never.md)\n",
    );
    repo.commit("add legacy");
    repo.git(&["rm", "--quiet", "docs/legacy.md"]);
    let delete_commit = repo.commit("drop legacy");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1);
    assert_eq!(
        evidence(&report),
        [
            &json!({"kind": "path_deleted", "path": "docs/legacy.md", "commit": delete_commit}),
            &json!({"kind": "link_target_missing", "target": "docs/never.md"}),
        ]
    );
    assert_eq!(report["diagnostics"][0]["fix"], Value::Null);
}

#[test]
fn missing_heading_suggests_nearest_anchor() {
    let repo = Fixture::repo();
    repo.write("README.md", "[install](docs/guide.md#instalation)\n");
    repo.write("docs/guide.md", "# Guide\n\n## Installation\n");
    repo.commit("initial");

    let output = koke(repo.root(), &[]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stdout(&output).contains(
        "README.md:1:1 [broken-link] heading `#instalation` does not exist in \
         `docs/guide.md`; did you mean `#installation`?"
    ));
}

#[test]
fn suppression_comment_silences_next_line() {
    let repo = Fixture::repo();
    repo.write(
        "README.md",
        "<!-- koke-ignore-next-line broken-link -->\n[planned](docs/planned.md)\n\n\
         ```md\n[example](not/checked.md)\n```\n",
    );
    repo.commit("initial");

    let output = koke(repo.root(), &[]);
    assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
}

#[test]
fn shallow_clone_warns_but_exits_zero_without_diagnostics() {
    let origin = Fixture::repo();
    origin.write("README.md", "# Project\n");
    origin.commit("first");
    origin.write("docs/guide.md", "# Guide\n");
    origin.write("README.md", "# Project\n\n[guide](docs/guide.md)\n");
    origin.commit("second");
    let clone = origin.shallow_clone();
    let root = clone.root().join("clone");

    let output = koke(&root, &[]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(stderr(&output).starts_with("koke: warning: Git history is shallow"));

    let (code, report) = json_report(&root);
    assert_eq!(code, 0);
    assert_eq!(report["history_state"], "shallow");
    assert_eq!(report["warnings"][0]["kind"], "shallow_git_history");
}

#[test]
fn shallow_clone_cannot_see_renames_before_its_depth() {
    let origin = Fixture::repo();
    origin.write("old.md", "# Old\n");
    origin.commit("add old");
    origin.git(&["mv", "old.md", "new.md"]);
    origin.commit("rename");
    origin.write("README.md", "[old](old.md)\n");
    origin.commit("link old path");
    let clone = origin.shallow_clone();

    let (code, report) = json_report(&clone.root().join("clone"));
    assert_eq!(code, 1);
    assert_eq!(report["history_state"], "shallow");
    assert_eq!(
        evidence(&report),
        [&json!({"kind": "link_target_missing", "target": "old.md"})]
    );
}

#[test]
fn directory_without_git_reports_missing_targets() {
    let dir = Fixture::plain();
    dir.write("README.md", "[a](docs/a.md) [b](docs/b.md)\n");
    dir.write("docs/a.md", "# A\n");

    let (code, report) = json_report(dir.root());
    assert_eq!(code, 1);
    assert_eq!(report["history_state"], "no_git");
    assert_eq!(
        evidence(&report),
        [&json!({"kind": "link_target_missing", "target": "docs/b.md"})]
    );
}

#[test]
fn repository_without_commits_is_checked() {
    let repo = Fixture::repo();
    repo.write("README.md", "[a](a.md)\n");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1);
    assert_eq!(report["history_state"], "complete");
    assert_eq!(
        evidence(&report),
        [&json!({"kind": "link_target_missing", "target": "a.md"})]
    );
}

#[test]
fn subdirectory_root_reads_history_relative_to_it() {
    let repo = Fixture::repo();
    repo.write("docs/index.md", "[setup](setup.md)\n");
    repo.write("docs/setup.md", "# Setup\n");
    repo.commit("initial");
    repo.git(&["mv", "docs/setup.md", "docs/getting-started.md"]);
    let rename_commit = repo.commit("rename");

    let (code, report) = json_report(&repo.root().join("docs"));
    assert_eq!(code, 1);
    assert_eq!(
        evidence(&report),
        [&json!({
            "kind": "path_renamed",
            "old_path": "setup.md",
            "new_path": "getting-started.md",
            "commit": rename_commit,
        })]
    );
}

#[test]
fn gitignored_markdown_is_not_checked() {
    let repo = Fixture::repo();
    repo.write(".gitignore", "build/\n");
    repo.write("build/generated.md", "[x](missing.md)\n");
    repo.write("README.md", "# Project\n");
    repo.commit("initial");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 0);
    assert_eq!(report["checked_files"], 1);
}

#[test]
fn koke_toml_in_root_is_discovered() {
    let repo = Fixture::repo();
    repo.write("README.md", "[a](missing.md)\n");
    repo.write("docs/archive/old.md", "[b](gone.md)\n");
    repo.write("koke.toml", "exclude = [\"docs/archive\"]\n");
    repo.commit("initial");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1);
    assert_eq!(report["checked_files"], 1);
    assert_eq!(
        evidence(&report),
        [&json!({"kind": "link_target_missing", "target": "missing.md"})]
    );

    repo.write("koke.toml", "[rules]\nbroken-link = false\n");
    let (code, report) = json_report(repo.root());
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["checked_files"], 2);
}

#[test]
fn explicit_config_replaces_discovered_file() {
    let repo = Fixture::repo();
    repo.write("README.md", "[a](missing.md)\n");
    repo.write("koke.toml", "[rules]\nbroken-link = false\n");
    let other = Fixture::plain();
    other.write("strict.toml", "[rules]\nbroken-link = true\n");

    let config = other.root().join("strict.toml");
    let output = koke(repo.root(), &["--config", config.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(stdout(&output).contains("[broken-link] link target `missing.md` does not exist"));
}

#[test]
fn invalid_or_missing_config_exits_two() {
    let repo = Fixture::repo();
    repo.write("README.md", "# Project\n");
    repo.write("koke.toml", "[rules]\nbroken-links = false\n");

    let output = koke(repo.root(), &[]);
    assert_eq!(output.status.code(), Some(2));
    let message = stderr(&output);
    assert!(
        message.starts_with("koke: error: invalid config "),
        "{message}"
    );
    assert!(
        message.contains("unknown variant `broken-links`"),
        "{message}"
    );
    assert_eq!(stdout(&output), "");

    let missing = repo.root().join("missing.toml");
    let output = koke(repo.root(), &["--config", missing.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).starts_with("koke: error: cannot read"));
}

#[test]
fn errors_exit_two() {
    let dir = Fixture::plain();
    let missing = dir.root().join("missing");

    let output = koke(&missing, &[]);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).starts_with("koke: error: cannot read"));

    let output = koke(dir.root(), &["--format", "xml"]);
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn default_path_is_current_directory() {
    let repo = Fixture::repo();
    repo.write("README.md", "[a](a.md)\n");

    let output = hermetic(Command::new(env!("CARGO_BIN_EXE_koke")))
        .arg("check")
        .current_dir(repo.root())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(stdout(&output).starts_with("README.md:1:1 [broken-link]"));
}
