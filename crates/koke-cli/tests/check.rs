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

    fn read(&self, relative: &str) -> String {
        fs::read_to_string(self.root().join(relative)).unwrap()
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

fn json_fix_report(root: &Path) -> (i32, Value) {
    let output = koke(root, &["--fix", "--format", "json"]);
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
fn stale_path_reports_renamed_file_with_fix() {
    let repo = Fixture::repo();
    repo.write("src/old.rs", "fn main() {}\n");
    repo.write(
        "docs/guide.md",
        "# Guide\n\nStart in `src/old.rs:3` and `../src/old.rs#L1`.\n",
    );
    repo.commit("initial");
    repo.git(&["mv", "src/old.rs", "src/main.rs"]);
    let rename_commit = repo.commit("rename");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1);
    let diagnostics = report["diagnostics"].as_array().unwrap();
    assert_eq!(diagnostics.len(), 2);
    let diagnostic = &diagnostics[0];
    assert_eq!(diagnostic["rule"], "stale-path");
    assert_eq!(diagnostic["file"], "docs/guide.md");
    assert_eq!(
        diagnostic["span"]["start"],
        json!({"line": 3, "column": 10})
    );
    assert_eq!(
        diagnostic["evidence"],
        json!({
            "kind": "path_renamed",
            "old_path": "src/old.rs",
            "new_path": "src/main.rs",
            "commit": rename_commit,
        })
    );
    assert_eq!(diagnostic["fix"]["replacement"], "src/main.rs:3");
    assert_eq!(diagnostics[1]["fix"]["replacement"], "../src/main.rs#L1");

    let output = koke(repo.root(), &[]);
    let root = repo.root().display();
    assert!(stdout(&output).starts_with(&format!(
        "{root}/docs/guide.md:3:10 [stale-path] path `src/old.rs` was renamed to \
         `src/main.rs`\n  = renamed in {}; fix: replace with `src/main.rs:3`\n",
        &rename_commit[..7]
    )));
}

#[test]
fn stale_path_follows_multi_hop_renames_and_reports_deletions() {
    let repo = Fixture::repo();
    repo.write("notes/a.txt", "a\n");
    repo.write("scripts/setup.sh", "echo\n");
    repo.write(
        "README.md",
        "See `notes/a.txt` and run `scripts/setup.sh`.\n",
    );
    repo.commit("initial");
    repo.git(&["mv", "notes/a.txt", "notes/b.txt"]);
    let first_rename = repo.commit("a to b");
    fs::create_dir(repo.root().join("docs")).unwrap();
    repo.git(&["mv", "notes/b.txt", "docs/notes.txt"]);
    repo.git(&["rm", "--quiet", "scripts/setup.sh"]);
    let delete_commit = repo.commit("b to notes, drop setup");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1);
    assert_eq!(
        evidence(&report),
        [
            &json!({
                "kind": "path_renamed",
                "old_path": "notes/a.txt",
                "new_path": "docs/notes.txt",
                "commit": first_rename,
            }),
            &json!({"kind": "path_deleted", "path": "scripts/setup.sh", "commit": delete_commit}),
        ]
    );
    assert_eq!(
        report["diagnostics"][0]["fix"]["replacement"],
        "docs/notes.txt"
    );
    assert_eq!(report["diagnostics"][1]["fix"], Value::Null);
}

#[test]
fn stale_path_ignores_placeholders_and_ambiguous_names() {
    let repo = Fixture::repo();
    repo.write("main.rs", "fn main() {}\n");
    repo.write("src/lib.rs", "\n");
    repo.write("build", "#!/bin/sh\n");
    repo.commit("initial");
    repo.git(&["rm", "--quiet", "main.rs", "src/lib.rs", "build"]);
    // Different contents, so Git records deletions rather than renames.
    repo.write("crates/app/src/main.rs", "fn main() { app::run() }\n");
    repo.write("crates/app/src/lib.rs", "pub fn run() {}\n");
    repo.write(
        "README.md",
        "Put code in `path/to/file.ts`, `src/<name>.rs`, or `main.rs`; see `src/lib.rs`.\n\
         Run `build` or `cargo run --bin main.rs`.\n\n```sh\ncat src/lib.rs\n```\n\n\
         Root-anchored spellings are unambiguous: `/main.rs` `/src/lib.rs` `/build`.\n",
    );
    repo.commit("move into a workspace");

    // History records every deletion; only the root-anchored spellings are reported.
    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1, "{report}");
    let deleted: Vec<&Value> = evidence(&report)
        .into_iter()
        .map(|evidence| &evidence["path"])
        .collect();
    assert_eq!(deleted, ["main.rs", "src/lib.rs", "build"]);
    assert!(
        report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .all(|d| d["span"]["start"]["line"] == 8)
    );
}

#[test]
fn stale_path_ignores_paths_that_are_now_gitignored() {
    let repo = Fixture::repo();
    repo.write("dist/app.js", "built\n");
    repo.write(".env", "KEY=1\n");
    repo.commit("track build output");
    repo.git(&["rm", "--quiet", "--cached", "dist/app.js", ".env"]);
    repo.write(".gitignore", "dist/\n.env\n");
    repo.write(
        "README.md",
        "The build writes `dist/app.js`. Put secrets in `.env`; [env](.env).\n",
    );
    repo.commit("stop tracking build output");
    fs::remove_dir_all(repo.root().join("dist")).unwrap();

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1, "{report}");
    assert_eq!(
        evidence(&report),
        [&json!({"kind": "link_target_missing", "target": ".env"})]
    );
}

/// `git check-ignore` refuses paths beyond a symlink or inside a submodule; neither may fail the
/// check.
#[cfg(unix)]
#[test]
fn history_below_a_symlink_or_submodule_is_not_an_error() {
    let library = Fixture::repo();
    library.write("lib.txt", "library\n");
    library.commit("library");

    let repo = Fixture::repo();
    repo.write("lib/a.txt", "a\n");
    repo.write("real/b.txt", "b\n");
    repo.write("vendor/v.txt", "v\n");
    repo.commit("initial");
    repo.git(&["rm", "--quiet", "-r", "lib", "vendor"]);
    std::os::unix::fs::symlink("real", repo.root().join("lib")).unwrap();
    let url = format!("file://{}", library.root().display());
    repo.git(&[
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "add",
        "--quiet",
        &url,
        "vendor",
    ]);
    repo.write("README.md", "`/lib/a.txt` `/vendor/v.txt`\n");
    let delete_commit = repo.commit("replace with a symlink and a submodule");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1, "{report}");
    assert_eq!(
        evidence(&report),
        [&json!({"kind": "path_deleted", "path": "vendor/v.txt", "commit": delete_commit})]
    );
}

#[test]
fn stale_path_skips_changelogs_unless_configured() {
    let repo = Fixture::repo();
    repo.write("scripts/old.sh", "\n");
    repo.commit("initial");
    repo.git(&["rm", "--quiet", "scripts/old.sh"]);
    repo.write("CHANGELOG.md", "- Removed `scripts/old.sh`.\n");
    repo.commit("drop old.sh");

    let (code, _) = json_report(repo.root());
    assert_eq!(code, 0);

    repo.write("koke.toml", "[stale-path]\nexclude = []\n");
    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1);
    assert_eq!(report["diagnostics"][0]["rule"], "stale-path");
}

#[test]
fn stale_path_is_silent_in_a_shallow_clone() {
    let origin = Fixture::repo();
    origin.write("src/old.rs", "\n");
    origin.commit("add old");
    origin.git(&["mv", "src/old.rs", "src/new.rs"]);
    origin.commit("rename");
    origin.write("README.md", "Edit `src/old.rs`.\n");
    origin.commit("mention old path");
    let clone = origin.shallow_clone();
    let root = clone.root().join("clone");

    let (code, report) = json_report(&root);
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["history_state"], "shallow");
    let message = report["warnings"][0]["message"].as_str().unwrap();
    assert!(message.contains("file paths in inline code"), "{message}");
    assert_eq!(json_report(origin.root()).0, 1);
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

/// A repository whose manifests define `build` everywhere: a `package.json` script, a Makefile
/// target, a justfile recipe, and a Cargo binary.
fn repo_with_manifests() -> Fixture {
    let repo = Fixture::repo();
    repo.write("package.json", r#"{"scripts": {"build": "tsc"}}"#);
    repo.write("Makefile", ".PHONY: build\nbuild:\n\tcargo build\n");
    repo.write("justfile", "build:\n    cargo build\n");
    repo.write(
        "Cargo.toml",
        "[package]\nname = \"build\"\nversion = \"0.1.0\"\n",
    );
    repo.write("src/main.rs", "fn main() {}\n");
    repo
}

#[test]
fn stale_command_reports_commands_missing_from_each_manifest() {
    let repo = repo_with_manifests();
    repo.write(
        "README.md",
        "# Project\n\n```sh\nnpm run build\nnpm run deploy\nmake build release\njust lint\n\
         cargo run --bin build\ncargo run --bin old-cli\n```\n\nThen run `pnpm run serve`.\n",
    );
    repo.commit("initial");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1, "{report}");
    let diagnostics = report["diagnostics"].as_array().unwrap();
    assert!(diagnostics.iter().all(|d| d["rule"] == "stale-command"));
    assert_eq!(
        evidence(&report),
        [
            &json!({"kind": "command_missing", "manifest": "package.json", "runner": "npm", "command": "deploy"}),
            &json!({"kind": "command_missing", "manifest": "Makefile", "runner": "make", "command": "release"}),
            &json!({"kind": "command_missing", "manifest": "justfile", "runner": "just", "command": "lint"}),
            &json!({"kind": "command_missing", "manifest": "Cargo.toml", "runner": "cargo", "command": "old-cli"}),
            &json!({"kind": "command_missing", "manifest": "package.json", "runner": "pnpm", "command": "serve"}),
        ]
    );
    assert_eq!(
        diagnostics[1]["span"]["start"],
        json!({"line": 6, "column": 1})
    );
    assert_eq!(
        diagnostics[1]["span"]["end"],
        json!({"line": 6, "column": 19})
    );
    assert_eq!(diagnostics[1]["severity"], "error");
    assert_eq!(diagnostics[1]["fix"], Value::Null);

    let output = koke(repo.root(), &[]);
    let root = repo.root().display();
    let stdout = stdout(&output);
    for line in [
        format!(
            "{root}/README.md:5:1 [stale-command] command `npm run deploy` is not defined in `package.json`"
        ),
        format!(
            "{root}/README.md:6:1 [stale-command] target `release` is not defined in `Makefile`"
        ),
        format!("{root}/README.md:7:1 [stale-command] recipe `lint` is not defined in `justfile`"),
        format!(
            "{root}/README.md:9:1 [stale-command] binary `old-cli` is not defined in `Cargo.toml`"
        ),
        format!(
            "{root}/README.md:12:10 [stale-command] command `pnpm run serve` is not defined in `package.json`"
        ),
    ] {
        assert!(stdout.contains(&format!("{line}\n")), "{line}\n{stdout}");
    }
}

#[test]
fn stale_command_honors_exclude_suppression_and_rule_switch() {
    let repo = repo_with_manifests();
    repo.write("CHANGELOG.md", "- Removed `make release`.\n");
    repo.write(
        "docs/upstream.md",
        "Run `make install` in the vendored library.\n",
    );
    repo.write(
        "README.md",
        "<!-- koke-ignore-next-line stale-command -->\n```sh\nmake release\n```\n\n\
         <!-- koke-ignore-next-line stale-command -->\nRun `just lint`.\n\n`npm run deploy`\n",
    );
    repo.commit("initial");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1);
    assert_eq!(
        evidence(&report),
        [
            &json!({"kind": "command_missing", "manifest": "package.json", "runner": "npm", "command": "deploy"}),
            &json!({"kind": "command_missing", "manifest": "Makefile", "runner": "make", "command": "install"}),
        ]
    );

    repo.write(
        "koke.toml",
        "[stale-command]\nexclude = [\"docs/upstream.md\", \"README.md\"]\n",
    );
    let (code, report) = json_report(repo.root());
    assert_eq!(
        evidence(&report),
        [
            &json!({"kind": "command_missing", "manifest": "Makefile", "runner": "make", "command": "release"})
        ],
        "an explicit list replaces the changelog default"
    );
    assert_eq!(code, 1);

    repo.write("koke.toml", "[rules]\nstale-command = false\n");
    let (code, report) = json_report(repo.root());
    assert_eq!(code, 0, "{report}");
}

fn repo_with_removed_env_keys(files: &[(&str, &str)]) -> (Fixture, String) {
    let repo = Fixture::repo();
    repo.write(
        ".env.example",
        "API_URL=http://localhost\nOLD_API_KEY=\nLEGACY_DB_URL=postgres://\nSENTRY_DSN=\n",
    );
    for (path, contents) in files {
        repo.write(path, contents);
    }
    repo.commit("add env template and docs");
    repo.write(
        ".env.example",
        "API_URL=https://example.com\n# SENTRY_DSN=\nNEW_API_KEY=\n",
    );
    let removed = repo.commit("drop old keys");
    (repo, removed)
}

fn env_keys(report: &Value) -> Vec<&str> {
    report["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["evidence"]["key"].as_str().unwrap())
        .collect()
}

#[test]
fn stale_env_reports_keys_removed_from_env_template() {
    let (repo, removed) = repo_with_removed_env_keys(&[(
        "README.md",
        "# Setup\n\nSet `OLD_API_KEY` and `API_URL`.\n\n```sh\nexport LEGACY_DB_URL=x\n\
         SENTRY_DSN=1 NEW_API_KEY=1 cargo run\n```\n\n```diff\n-OLD_API_KEY=\n```\n",
    )]);

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1, "{report}");
    assert_eq!(
        evidence(&report),
        [
            &json!({"kind": "env_key_removed", "key": "OLD_API_KEY", "env_file": ".env.example", "commit": removed}),
            &json!({"kind": "env_key_removed", "key": "LEGACY_DB_URL", "env_file": ".env.example", "commit": removed}),
        ]
    );
    let diagnostics = report["diagnostics"].as_array().unwrap();
    assert!(diagnostics.iter().all(|d| d["rule"] == "stale-env"));
    assert_eq!(
        diagnostics[1]["span"]["start"],
        json!({"line": 6, "column": 8})
    );
    assert_eq!(
        diagnostics[1]["span"]["end"],
        json!({"line": 6, "column": 21})
    );

    let output = koke(repo.root(), &[]);
    let root = repo.root().display();
    let expected = format!(
        "{root}/README.md:3:5 [stale-env] environment variable `OLD_API_KEY` was removed from `.env.example`\n  = removed in {}\n",
        &removed[..7]
    );
    assert!(
        stdout(&output).starts_with(&expected),
        "{}",
        stdout(&output)
    );
}

#[test]
fn stale_env_ignores_lines_written_in_or_after_the_removing_commit() {
    let (repo, _) = repo_with_removed_env_keys(&[(
        "README.md",
        "Set `OLD_API_KEY`.\n\nSet `LEGACY_DB_URL`.\n",
    )]);
    repo.write(".env.example", "API_URL=https://example.com\n");
    repo.write("docs/migrate.md", "Do not set `OLD_API_KEY` any more.\n");
    repo.commit("drop the remaining keys and explain why");
    repo.write(
        "README.md",
        "Set `OLD_API_KEY`.\n\n`LEGACY_DB_URL` is gone; use `API_URL`.\n",
    );
    repo.commit("explain the removed database key");
    repo.write("docs/notes.md", "`LEGACY_DB_URL` was removed.\n");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1, "{report}");
    assert_eq!(env_keys(&report), ["OLD_API_KEY"]);
    assert_eq!(report["diagnostics"][0]["file"], "README.md");
    assert_eq!(report["diagnostics"][0]["span"]["start"]["line"], 1);

    repo.write(
        "README.md",
        "Set `OLD_API_KEY` (uncommitted edit).\n\n`LEGACY_DB_URL` is gone.\n",
    );
    let (code, report) = json_report(repo.root());
    assert_eq!(code, 0, "{report}");
}

#[test]
fn stale_env_follows_env_template_renames() {
    let (repo, removed) = repo_with_removed_env_keys(&[("README.md", "Set `OLD_API_KEY`.\n")]);
    repo.git(&["mv", ".env.example", ".env.template"]);
    repo.commit("rename env template");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1, "{report}");
    assert_eq!(
        evidence(&report),
        [
            &json!({"kind": "env_key_removed", "key": "OLD_API_KEY", "env_file": ".env.template", "commit": removed})
        ]
    );
}

#[test]
fn stale_env_ignores_keys_another_live_template_defines() {
    let (repo, _) = repo_with_removed_env_keys(&[
        ("api/.env.sample", "# OLD_API_KEY=optional\n"),
        ("README.md", "Set `OLD_API_KEY` and `LEGACY_DB_URL`.\n"),
    ]);

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1, "{report}");
    assert_eq!(env_keys(&report), ["LEGACY_DB_URL"]);
}

#[test]
fn stale_env_honors_exclude_and_suppression() {
    let (repo, _) = repo_with_removed_env_keys(&[
        ("CHANGELOG.md", "- Uses `OLD_API_KEY`.\n"),
        (
            "README.md",
            "<!-- koke-ignore-next-line stale-env -->\n```sh\nOLD_API_KEY=1 make\n```\n\n\
             <!-- koke-ignore-next-line stale-env -->\nUse `LEGACY_DB_URL`.\n",
        ),
        ("docs/upgrade.md", "Set `OLD_API_KEY`.\n"),
    ]);

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1, "{report}");
    assert_eq!(report["diagnostics"].as_array().unwrap().len(), 1);
    assert_eq!(report["diagnostics"][0]["file"], "docs/upgrade.md");

    repo.write(
        "koke.toml",
        "[stale-env]\nexclude = [\"docs/upgrade.md\"]\n",
    );
    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1, "{report}");
    assert_eq!(report["diagnostics"][0]["file"], "CHANGELOG.md");

    repo.write("koke.toml", "[rules]\nstale-env = false\n");
    let (code, report) = json_report(repo.root());
    assert_eq!(code, 0, "{report}");
}

#[test]
fn stale_env_is_silent_in_a_shallow_clone() {
    let (origin, _) = repo_with_removed_env_keys(&[("README.md", "Set `OLD_API_KEY`.\n")]);
    origin.write("CONTRIBUTING.md", "# Contributing\n");
    origin.commit("later commit");
    let clone = origin.shallow_clone();
    let root = clone.root().join("clone");

    let output = koke(&root, &[]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(stderr(&output).contains("Environment variables removed from env templates"));
    let (code, report) = json_report(&root);
    assert_eq!(code, 0);
    assert_eq!(report["history_state"], "shallow");
}

#[test]
fn stale_env_handles_repositories_without_history() {
    let dir = Fixture::plain();
    dir.write(".env.example", "NEW_API_KEY=\n");
    dir.write("README.md", "Set `OLD_API_KEY`.\n");
    assert_eq!(json_report(dir.root()).0, 0);

    let repo = Fixture::repo();
    repo.write(".env.example", "NEW_API_KEY=\n");
    repo.write("README.md", "Set `OLD_API_KEY`.\n");
    let (code, report) = json_report(repo.root());
    assert_eq!(code, 0, "{report}");
}

#[test]
fn stale_env_ignores_removed_keys_that_files_other_than_markdown_still_name() {
    let (repo, _) = repo_with_removed_env_keys(&[
        ("docs/notes.md", "`OLD_API_KEY` is gone.\n"),
        ("README.md", "Set `OLD_API_KEY` and `LEGACY_DB_URL`.\n"),
    ]);
    repo.write(
        "src/config.ts",
        "export const url = process.env.LEGACY_DB_URL;\nconst OLD_API_KEY_V2 = 1;\n",
    );
    repo.write("scripts/setup.sh", "echo \"$OLD_API_KEY\"\n");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 0, "{report}");

    fs::remove_file(repo.root().join("scripts/setup.sh")).unwrap();
    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1, "{report}");
    assert_eq!(env_keys(&report), ["OLD_API_KEY", "OLD_API_KEY"]);
}

#[test]
fn stale_env_skips_when_another_env_template_is_not_utf8() {
    let (repo, _) = repo_with_removed_env_keys(&[("README.md", "Set `OLD_API_KEY`.\n")]);
    let other = repo.root().join("apps/web/.env.example");
    fs::create_dir_all(other.parent().unwrap()).unwrap();
    fs::write(&other, [0xff, 0xfe, b'O', b'L', b'D', b'=', b'1']).unwrap();

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 0, "{report}");
}

#[test]
fn stale_env_ignores_parallel_branch_note_after_merge() {
    let repo = Fixture::repo();
    repo.write(
        ".env.example",
        "API_URL=https://example.com\nOLD_API_KEY=secret\n",
    );
    repo.write("README.md", "# Project\n");
    repo.commit("initial");

    repo.git(&["checkout", "-b", "docs-note", "--quiet"]);
    repo.write("docs/migrate.md", "Do not set `OLD_API_KEY`.\n");
    repo.commit("add migration note on parallel branch");

    repo.git(&["checkout", "main", "--quiet"]);
    repo.write(".env.example", "API_URL=https://example.com\n");
    repo.commit("remove old key on main");

    repo.git(&[
        "merge",
        "--no-ff",
        "--quiet",
        "-m",
        "merge docs",
        "docs-note",
    ]);

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 0, "{report}");
}

fn symbols(report: &Value) -> Vec<(&str, &str)> {
    report["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| {
            assert_eq!(d["rule"], "stale-symbol", "{d}");
            (
                d["evidence"]["symbol"].as_str().unwrap(),
                d["evidence"]["source_file"].as_str().unwrap(),
            )
        })
        .collect()
}

#[test]
fn stale_symbol_reports_rust_items_deleted_or_renamed() {
    let repo = Fixture::repo();
    repo.write(
        "src/lib.rs",
        "pub mod legacy;\npub struct OldStruct;\nimpl OldStruct { pub fn new() -> Self { Self } }\n",
    );
    repo.write("src/legacy.rs", "pub fn load_snapshot() {}\n");
    repo.write(
        "README.md",
        "# API\n\nCall `load_snapshot()`, then build `OldStruct::new()`.\n",
    );
    repo.commit("initial");
    repo.write(
        "src/lib.rs",
        "pub struct RepoState;\nimpl RepoState { pub fn new() -> Self { Self } }\n",
    );
    let renamed = repo.commit("rename struct");
    repo.git(&["rm", "--quiet", "src/legacy.rs"]);
    let deleted = repo.commit("delete legacy module");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1, "{report}");
    assert_eq!(
        evidence(&report),
        [
            &json!({"kind": "symbol_removed", "symbol": "load_snapshot", "source_file": "src/legacy.rs", "commit": deleted}),
            &json!({"kind": "symbol_removed", "symbol": "OldStruct", "source_file": "src/lib.rs", "commit": renamed}),
        ]
    );

    let output = koke(repo.root(), &[]);
    let root = repo.root().display();
    let expected = format!(
        "{root}/README.md:3:6 [stale-symbol] symbol `load_snapshot` was removed from `src/legacy.rs`\n  = removed in {}\n",
        &deleted[..7]
    );
    assert!(
        stdout(&output).starts_with(&expected),
        "{}",
        stdout(&output)
    );
}

#[test]
fn stale_symbol_reports_typescript_and_javascript_definitions() {
    let repo = Fixture::repo();
    repo.write(
        "src/user.ts",
        "export interface UserProps { name: string }\n\
         export function createUser(): void {}\n\
         export const parseConfig = () => ({});\n\
         export function keep(): void {}\n",
    );
    repo.write(
        "web/client.js",
        "export class HttpClient {\n  fetchData() {}\n  close() {}\n}\n\
         export class ApiService {\n  postData() {}\n}\n",
    );
    repo.write(
        "README.md",
        "Use `UserProps`, `createUser()`, and `parseConfig`.\n\n\
         Call `HttpClient#fetchData` and `ApiService.postData()`.\n",
    );
    repo.commit("initial");
    repo.write("src/user.ts", "export function keep(): void {}\n");
    repo.write(
        "web/client.js",
        "export class HttpClient {\n  close() {}\n}\n",
    );
    repo.commit("drop old API");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1, "{report}");
    assert_eq!(
        symbols(&report),
        [
            ("UserProps", "src/user.ts"),
            ("createUser", "src/user.ts"),
            ("parseConfig", "src/user.ts"),
            ("HttpClient.fetchData", "web/client.js"),
            ("ApiService.postData", "web/client.js"),
            ("ApiService", "web/client.js"),
        ]
    );
}

#[test]
fn stale_symbol_skips_external_paths_and_other_owners() {
    let repo = Fixture::repo();
    repo.write(
        "src/lib.rs",
        "pub fn spawn_blocking() {}
pub fn kept() {}
",
    );
    repo.write(
        "web/client.ts",
        "export class ActualClient {\n  fetchData() {}\n  keep() {}\n}\n\
         export class OtherClient {\n  other() {}\n}\n",
    );
    repo.write(
        "README.md",
        "Call `tokio::task::spawn_blocking()`.\n\n\
         Call `OtherClient.fetchData()` or `ActualClient.fetchData()`.\n\n\
         Call `spawn_blocking()`.\n",
    );
    repo.commit("initial");
    repo.write("src/lib.rs", "pub fn kept() {}\n");
    repo.write(
        "web/client.ts",
        "export class ActualClient {\n  keep() {}\n}\n\
         export class OtherClient {\n  other() {}\n}\n",
    );
    repo.commit("drop spawn_blocking and fetchData");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1, "{report}");
    assert_eq!(
        symbols(&report),
        [
            ("ActualClient.fetchData", "web/client.ts"),
            ("spawn_blocking", "src/lib.rs"),
        ]
    );
    let starts: Vec<_> = report["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| {
            (
                d["span"]["start"]["line"].clone(),
                d["span"]["start"]["column"].clone(),
            )
        })
        .collect();
    assert_eq!(starts, [(json!(3), json!(35)), (json!(5), json!(6))]);
}

#[test]
fn stale_symbol_skips_malformed_inline_code() {
    let repo = Fixture::repo();
    repo.write(
        "src/lib.rs",
        "pub fn load_snapshot() {}\npub fn report_snapshot() {}\npub fn kept() {}\n",
    );
    repo.write(
        "README.md",
        "`example-key.load_snapshot()`, `1.2.load_snapshot`, `report_snapshot.pdf`, `load_snapshot..`\n\n\
         Call `load_snapshot()`.\n",
    );
    repo.commit("initial");
    repo.write("src/lib.rs", "pub fn kept() {}\n");
    repo.commit("drop loaders");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1, "{report}");
    assert_eq!(symbols(&report), [("load_snapshot", "src/lib.rs")]);
    assert_eq!(report["diagnostics"][0]["span"]["start"]["line"], 3);
}

#[test]
fn stale_symbol_reads_source_files_with_upper_case_extensions() {
    let repo = Fixture::repo();
    repo.write(
        "src/lib.RS",
        "pub fn upper_case_fn() {}\npub fn kept() {}\n",
    );
    repo.write("README.md", "Call `upper_case_fn()`.\n");
    repo.commit("initial");
    repo.write("src/lib.RS", "pub fn kept() {}\n");
    let removed = repo.commit("drop upper_case_fn");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1, "{report}");
    assert_eq!(
        evidence(&report),
        [
            &json!({"kind": "symbol_removed", "symbol": "upper_case_fn", "source_file": "src/lib.RS", "commit": removed})
        ]
    );
}

#[test]
fn stale_symbol_counts_tracked_files_outside_the_root_or_gitignored() {
    let repo = Fixture::repo();
    repo.write(
        "sub/src/lib.rs",
        "pub fn moved_entry() {}\npub fn ignored_entry() {}\npub fn old_entry() {}\n",
    );
    repo.write(
        "sub/README.md",
        "Call `moved_entry()`, then `ignored_entry()`.\n\nCall `old_entry()`.\n",
    );
    repo.write(
        "sub/generated/use.rs",
        "pub fn call() { ignored_entry(); }\n",
    );
    repo.commit("initial");
    repo.write("sub/.gitignore", "generated/\n");
    repo.write("sub/src/lib.rs", "pub fn new_entry() {}\n");
    repo.write("shared/live.rs", "pub fn moved_entry() {}\n");
    repo.commit("move, generate, and drop entries");
    assert_eq!(
        repo.git(&["ls-files", "sub/generated"]),
        "sub/generated/use.rs"
    );

    let (code, report) = json_report(&repo.root().join("sub"));
    assert_eq!(code, 1, "{report}");
    assert_eq!(symbols(&report), [("old_entry", "src/lib.rs")]);
    assert_eq!(report["diagnostics"][0]["span"]["start"]["line"], 3);
}

#[test]
fn stale_symbol_ignores_symbols_that_are_not_removed_definitions() {
    let repo = Fixture::repo();
    repo.write(
        "src/lib.rs",
        "pub fn moved_helper() {}\npub fn still_used() {}\n\
         // TODO: replace legacy_comment_name\npub fn run() { let local_value = 1; }\n",
    );
    repo.write(
        "src/app.ts",
        "export function runApp() { const tempBuffer = 1; }\n",
    );
    repo.write(
        "README.md",
        "`moved_helper`, `still_used()`, `legacy_comment_name`, `local_value`, `tempBuffer`.\n",
    );
    repo.commit("initial");
    repo.write("src/lib.rs", "pub fn run() {}\n");
    repo.write("src/app.ts", "export function runApp() {}\n");
    repo.write(
        "src/moved.rs",
        "pub fn moved_helper() {}\npub fn caller() { crate::still_used(); }\n",
    );
    repo.commit("move, inline, and tidy");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 0, "{report}");
}

#[test]
fn stale_symbol_checks_only_specific_symbol_references() {
    let repo = Fixture::repo();
    repo.write(
        "src/lib.rs",
        "pub fn old_loader() {}\npub struct Server;\npub const MAX_SIZE: u8 = 1;\n\
         pub fn old_block_fn() {}\npub fn kept() {}\n",
    );
    repo.write(
        "README.md",
        "Call `old_loader()`.\n\n\
         Not symbols: `old_loader.rs`, `<old_loader>`, `$old_loader`, `src/old_loader`,\n\
         `Server`, `MAX_SIZE`, and old_loader in prose.\n\n```rust\nold_block_fn();\n```\n",
    );
    repo.commit("initial");
    repo.write("src/lib.rs", "pub fn kept() {}\n");
    repo.commit("drop old items");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1, "{report}");
    assert_eq!(symbols(&report), [("old_loader", "src/lib.rs")]);
    assert_eq!(report["diagnostics"][0]["span"]["start"]["line"], 1);
}

#[test]
fn stale_symbol_never_blames_a_commit_that_kept_the_definition() {
    let repo = Fixture::repo();
    repo.write(
        "src/lib.rs",
        "pub fn legacy_fn() {}\npub fn run() { legacy_fn(); }\n",
    );
    repo.write("README.md", "Call `legacy_fn()`.\n");
    repo.commit("initial");
    repo.write("src/lib.rs", "pub fn legacy_fn() {}\npub fn run() {}\n");
    repo.commit("drop the call");
    // Swapping the definition for a string keeps the occurrence count, so `git log -S` cannot
    // see the commit that removed the definition.
    repo.write(
        "src/lib.rs",
        "pub fn run() {}\nconst NOTE: &str = \"legacy_fn\";\n",
    );
    repo.commit("replace the definition with a note");
    repo.write("src/lib.rs", "pub fn run() {}\n");
    repo.commit("drop the note");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 0, "{report}");
}

#[test]
fn stale_symbol_ignores_lines_written_in_or_after_the_removing_commit() {
    let repo = Fixture::repo();
    repo.write(
        "src/lib.rs",
        "pub fn old_loader() {}\npub fn old_parser() {}\n",
    );
    repo.write("README.md", "Call `old_loader()`.\n");
    repo.commit("initial");
    repo.write("src/lib.rs", "pub fn new_loader() {}\n");
    repo.write(
        "docs/migrate.md",
        "`old_loader()` and `old_parser()` became `new_loader()`.\n",
    );
    repo.commit("replace loaders and explain");
    repo.write("docs/later.md", "`old_parser` was removed.\n");
    repo.commit("later note");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1, "{report}");
    assert_eq!(symbols(&report), [("old_loader", "src/lib.rs")]);
    assert_eq!(report["diagnostics"][0]["file"], "README.md");
}

#[test]
fn stale_symbol_checks_a_subdirectory_root() {
    let repo = Fixture::repo();
    repo.write("sub/src/lib.rs", "pub fn old_entry() {}\n");
    repo.write("sub/README.md", "Call `old_entry()`.\n");
    repo.write("other/lib.rs", "pub fn other_entry() {}\n");
    repo.commit("initial");
    repo.write("sub/src/lib.rs", "pub fn new_entry() {}\n");
    let removed = repo.commit("rename entry");

    let (code, report) = json_report(&repo.root().join("sub"));
    assert_eq!(code, 1, "{report}");
    assert_eq!(
        evidence(&report),
        [
            &json!({"kind": "symbol_removed", "symbol": "old_entry", "source_file": "src/lib.rs", "commit": removed})
        ]
    );
}

#[test]
fn stale_symbol_follows_renamed_source_files() {
    let repo = Fixture::repo();
    let body = "pub fn kept_one() {}\npub fn kept_two() {}\npub fn kept_three() {}\n";
    repo.write("src/old.rs", &format!("{body}pub fn dropped_fn() {{}}\n"));
    repo.write("README.md", "Call `dropped_fn()`.\n");
    repo.commit("initial");
    repo.git(&["mv", "src/old.rs", "src/new.rs"]);
    repo.write("src/new.rs", body);
    let removed = repo.commit("rename and drop");
    assert!(
        repo.git(&["show", "--name-status", "--format=", "HEAD"])
            .starts_with('R')
    );

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1, "{report}");
    assert_eq!(
        evidence(&report),
        [
            &json!({"kind": "symbol_removed", "symbol": "dropped_fn", "source_file": "src/old.rs", "commit": removed})
        ]
    );
}

#[test]
fn stale_symbol_honors_exclude_and_suppression() {
    let repo = Fixture::repo();
    repo.write("src/lib.rs", "pub fn old_loader() {}\n");
    repo.write("CHANGELOG.md", "- Added `old_loader`.\n");
    repo.write(
        "README.md",
        "<!-- koke-ignore-next-line stale-symbol -->\nCall `old_loader()`.\n",
    );
    repo.write("docs/api.md", "Call `old_loader()`.\n");
    repo.write("tests/fixtures/doc.md", "Call `old_loader()`.\n");
    repo.commit("initial");
    repo.write("src/lib.rs", "pub fn new_loader() {}\n");
    repo.commit("rename loader");

    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1, "{report}");
    assert_eq!(report["diagnostics"].as_array().unwrap().len(), 1);
    assert_eq!(report["diagnostics"][0]["file"], "docs/api.md");

    repo.write("koke.toml", "[stale-symbol]\nexclude = [\"docs/api.md\"]\n");
    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1, "{report}");
    assert_eq!(report["diagnostics"][0]["file"], "CHANGELOG.md");

    repo.write("koke.toml", "[rules]\nstale-symbol = false\n");
    let (code, report) = json_report(repo.root());
    assert_eq!(code, 0, "{report}");
}

#[test]
fn stale_symbol_is_silent_in_a_shallow_clone() {
    let origin = Fixture::repo();
    origin.write("src/lib.rs", "pub fn old_loader() {}\n");
    origin.write("README.md", "Call `old_loader()`.\n");
    origin.commit("initial");
    origin.write("src/lib.rs", "pub fn new_loader() {}\n");
    origin.commit("rename loader");
    let clone = origin.shallow_clone();
    let root = clone.root().join("clone");

    let output = koke(&root, &[]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(stderr(&output).contains("code symbols removed from source files"));
    assert_eq!(json_report(origin.root()).0, 1);
}

#[test]
fn stale_symbol_handles_repositories_without_history() {
    let dir = Fixture::plain();
    dir.write("src/lib.rs", "pub fn new_loader() {}\n");
    dir.write("README.md", "Call `old_loader()`.\n");
    assert_eq!(json_report(dir.root()).0, 0);

    let repo = Fixture::repo();
    repo.write("README.md", "Call `old_loader()`.\n");
    let (code, report) = json_report(repo.root());
    assert_eq!(code, 0, "{report}");
}

fn repo_with_renames(readme: &str) -> Fixture {
    let repo = Fixture::repo();
    repo.write("docs/old.md", "# Old\n\n## Usage\n");
    repo.write("src/old.rs", "fn main() {}\n");
    repo.write("README.md", readme);
    repo.commit("initial");
    repo.git(&["mv", "docs/old.md", "docs/new.md"]);
    repo.git(&["mv", "src/old.rs", "src/main.rs"]);
    repo.commit("rename");
    repo
}

#[test]
fn fix_rewrites_renamed_links_and_paths() {
    let repo = repo_with_renames(
        "# Project\n\nSee [usage](docs/old.md#usage) and [`src/old.rs`](src/old.rs).\n\n\
         Start in `src/old.rs:3`.\n",
    );

    let output = koke(repo.root(), &["--fix"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        stdout(&output),
        "koke: applied 4 edits to 1 file; no problems remaining (2 Markdown files checked)\n"
    );
    assert_eq!(stderr(&output), "");
    assert_eq!(
        repo.read("README.md"),
        "# Project\n\nSee [usage](docs/new.md#usage) and [`src/main.rs`](src/main.rs).\n\n\
         Start in `src/main.rs:3`.\n"
    );
}

#[test]
fn fix_is_idempotent() {
    let repo = repo_with_renames("[usage](docs/old.md#usage) `src/old.rs`\n");
    assert_eq!(koke(repo.root(), &["--fix"]).status.code(), Some(0));
    let fixed = repo.read("README.md");
    assert_eq!(fixed, "[usage](docs/new.md#usage) `src/main.rs`\n");

    let (code, report) = json_fix_report(repo.root());
    assert_eq!(code, 0, "{report}");
    assert_eq!(
        report["fixes"],
        json!({"applied_edits": 0, "modified_files": []})
    );
    assert_eq!(report["diagnostics"], json!([]));
    assert_eq!(repo.read("README.md"), fixed);

    let output = koke(repo.root(), &["--fix"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        stdout(&output),
        "koke: no problems found (2 Markdown files checked)\n"
    );
}

#[test]
fn fix_reports_problems_it_cannot_fix_at_their_new_position() {
    let repo = Fixture::repo();
    repo.write("old.md", "# Old\n");
    repo.write("gone.md", "# Gone\n");
    repo.write("README.md", "[a](old.md) [b](gone.md)\n");
    repo.commit("initial");
    repo.git(&["mv", "old.md", "renamed.md"]);
    repo.git(&["rm", "--quiet", "gone.md"]);
    let delete_commit = repo.commit("rename and delete");

    let output = koke(repo.root(), &["--fix"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(repo.read("README.md"), "[a](renamed.md) [b](gone.md)\n");
    let root = repo.root().display();
    assert_eq!(
        stdout(&output),
        format!(
            "{root}/README.md:1:17 [broken-link] link target `gone.md` was deleted\n  \
             = deleted in {}\n\
             koke: applied 1 edit to 1 file; 1 problem remaining in 1 file \
             (2 Markdown files checked)\n",
            &delete_commit[..7]
        )
    );

    let output = koke(repo.root(), &["--fix"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stdout(&output).ends_with("\nkoke: 1 problem in 1 file (2 Markdown files checked)\n"),
        "{output:?}"
    );
}

#[test]
fn fix_reports_a_heading_the_new_target_lacks() {
    let repo = Fixture::repo();
    repo.write("old.md", "# Old\n");
    repo.write("README.md", "[a](old.md#missing)\n");
    repo.commit("initial");
    repo.git(&["mv", "old.md", "new.md"]);
    repo.commit("rename");

    let (code, report) = json_fix_report(repo.root());
    assert_eq!(code, 1, "{report}");
    assert_eq!(repo.read("README.md"), "[a](new.md#missing)\n");
    assert_eq!(
        report["fixes"],
        json!({"applied_edits": 1, "modified_files": ["README.md"]})
    );
    assert_eq!(
        evidence(&report),
        [&json!({
            "kind": "heading_missing",
            "target_file": "new.md",
            "anchor": "missing",
            "suggestion": null,
        })]
    );
}

#[test]
fn fix_keeps_multi_byte_text_intact() {
    let repo = repo_with_renames("日本語の[リンク](docs/old.md)と`src/old.rs`です ✅\n");

    assert_eq!(koke(repo.root(), &["--fix"]).status.code(), Some(0));
    assert_eq!(
        repo.read("README.md"),
        "日本語の[リンク](docs/new.md)と`src/main.rs`です ✅\n"
    );
}

#[test]
fn fix_json_adds_fixes_to_the_report() {
    let repo = repo_with_renames("[usage](docs/old.md) [gone](missing.md)\n");
    repo.write("docs/guide.md", "Run `../src/old.rs`.\n");
    repo.commit("add guide");

    let (code, report) = json_fix_report(repo.root());
    assert_eq!(code, 1, "{report}");
    assert_eq!(
        report["fixes"],
        json!({"applied_edits": 2, "modified_files": ["README.md", "docs/guide.md"]})
    );
    assert_eq!(
        evidence(&report),
        [&json!({"kind": "link_target_missing", "target": "missing.md"})]
    );
    assert_eq!(report["checked_files"], 3);
    assert_eq!(repo.read("docs/guide.md"), "Run `../src/main.rs`.\n");
}

#[test]
fn json_output_shape_is_unchanged_without_fix() {
    let repo = Fixture::repo();
    repo.write("README.md", "# Project\n");
    repo.commit("initial");

    let output = koke(repo.root(), &["--format", "json"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        stdout(&output),
        "{\n  \"history_state\": \"complete\",\n  \"checked_files\": 1,\n  \
         \"warnings\": [],\n  \"diagnostics\": []\n}\n"
    );

    let output = koke(repo.root(), &["--fix", "--format", "json"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        stdout(&output),
        "{\n  \"history_state\": \"complete\",\n  \"checked_files\": 1,\n  \
         \"warnings\": [],\n  \"diagnostics\": [],\n  \"fixes\": {\n    \
         \"applied_edits\": 0,\n    \"modified_files\": []\n  }\n}\n"
    );
}

#[cfg(unix)]
#[test]
fn fix_preserves_file_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let repo = repo_with_renames("[usage](docs/old.md)\n");
    let readme = repo.root().join("README.md");
    fs::set_permissions(&readme, fs::Permissions::from_mode(0o640)).unwrap();

    assert_eq!(koke(repo.root(), &["--fix"]).status.code(), Some(0));
    assert_eq!(repo.read("README.md"), "[usage](docs/new.md)\n");
    let mode = fs::metadata(&readme).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o640);
}

#[test]
fn fix_leaves_inline_code_it_cannot_respell_safely() {
    let repo = Fixture::repo();
    repo.write("src/old.rs", "fn main() {}\n");
    repo.write("README.md", "Run `src/old.rs`.\n");
    repo.commit("initial");
    repo.git(&["mv", "src/old.rs", "src/a`b.rs"]);
    repo.commit("rename");

    let (code, report) = json_fix_report(repo.root());
    assert_eq!(code, 1, "{report}");
    assert_eq!(
        report["fixes"],
        json!({"applied_edits": 0, "modified_files": []})
    );
    let diagnostics = report["diagnostics"].as_array().unwrap();
    assert_eq!(diagnostics.len(), 1, "{report}");
    assert_eq!(
        diagnostics[0]["message"],
        "path `src/old.rs` was renamed to `src/a`b.rs`"
    );
    assert_eq!(diagnostics[0]["fix"], Value::Null);
    assert_eq!(repo.read("README.md"), "Run `src/old.rs`.\n");

    assert_eq!(json_fix_report(repo.root()), (code, report));
    assert_eq!(repo.read("README.md"), "Run `src/old.rs`.\n");
}

#[test]
fn fix_percent_encodes_characters_markdown_would_decode_in_a_link() {
    let repo = Fixture::repo();
    repo.write("docs/guide.md", "# Guide\n");
    repo.write("README.md", "[guide](docs/guide.md)\n");
    repo.commit("initial");
    repo.git(&["mv", "docs/guide.md", "docs/a&amp;b.md"]);
    repo.commit("rename");

    let output = koke(repo.root(), &["--fix"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(repo.read("README.md"), "[guide](docs/a%26amp;b.md)\n");

    let (code, report) = json_fix_report(repo.root());
    assert_eq!(code, 0, "{report}");
    assert_eq!(
        report["fixes"],
        json!({"applied_edits": 0, "modified_files": []})
    );
    assert_eq!(repo.read("README.md"), "[guide](docs/a%26amp;b.md)\n");
}

// Windows forbids `:` in file names.
#[cfg(unix)]
#[test]
fn fix_keeps_a_link_to_a_scheme_like_file_name_local() {
    let repo = Fixture::repo();
    repo.write("old.md", "# Guide\n");
    repo.write("README.md", "[guide](old.md)\n");
    repo.commit("initial");
    repo.git(&["mv", "--", "old.md", "https:guide.md"]);
    repo.commit("rename");

    let output = koke(repo.root(), &["--fix"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(repo.read("README.md"), "[guide](./https:guide.md)\n");

    let (code, report) = json_fix_report(repo.root());
    assert_eq!(code, 0, "{report}");
    assert_eq!(
        report["fixes"],
        json!({"applied_edits": 0, "modified_files": []})
    );
    assert_eq!(repo.read("README.md"), "[guide](./https:guide.md)\n");

    fs::remove_file(repo.root().join("https:guide.md")).unwrap();
    let (code, report) = json_report(repo.root());
    assert_eq!(code, 1, "{report}");
    assert_eq!(
        evidence(&report),
        [&json!({"kind": "link_target_missing", "target": "https:guide.md"})]
    );
}

#[test]
fn fix_report_matches_an_immediate_check() {
    let repo = Fixture::repo();
    repo.write(".env.example", "OLD_API_KEY=\n");
    repo.write("docs/old.md", "# Old\n");
    repo.write(
        "README.md",
        "Set `OLD_API_KEY` as [setup](docs/old.md) says.\n",
    );
    repo.commit("initial");
    repo.write(".env.example", "NEW_API_KEY=\n");
    repo.git(&["mv", "docs/old.md", "docs/new.md"]);
    repo.commit("rename setup and drop key");

    let (fix_code, fix_report) = json_fix_report(repo.root());
    assert_eq!(
        repo.read("README.md"),
        "Set `OLD_API_KEY` as [setup](docs/new.md) says.\n"
    );
    let (check_code, check_report) = json_report(repo.root());
    assert_eq!(
        (fix_code, &fix_report["diagnostics"]),
        (check_code, &check_report["diagnostics"]),
        "--fix: {fix_report}\ncheck: {check_report}"
    );
    assert_eq!((check_code, &check_report["diagnostics"]), (0, &json!([])));
}

fn sarif_report(root: &Path, args: &[&str]) -> (i32, Value) {
    let output = koke(root, &[args, &["--format", "sarif"]].concat());
    assert_eq!(stderr(&output), "");
    let log: Value = serde_json::from_slice(&output.stdout).unwrap();
    let keys: Vec<&String> = log.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["$schema", "runs", "version"]);
    assert_eq!(
        log["$schema"],
        "https://json.schemastore.org/sarif-2.1.0.json"
    );
    assert_eq!(log["version"], "2.1.0");
    assert_eq!(log["runs"].as_array().unwrap().len(), 1);
    assert_eq!(log["runs"][0]["columnKind"], "unicodeCodePoints");
    assert_eq!(
        log["runs"][0]["invocations"][0]["executionSuccessful"],
        true
    );
    (output.status.code().unwrap(), log)
}

#[derive(Debug, PartialEq, Eq)]
struct SarifResultSummary {
    rule_id: String,
    uri: String,
    region: [u64; 4],
}

fn checked_sarif_results(log: &Value) -> Vec<SarifResultSummary> {
    let run = &log["runs"][0];
    let rules = run["tool"]["driver"]["rules"].as_array().unwrap();
    run["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|result| {
            let index = usize::try_from(result["ruleIndex"].as_u64().unwrap()).unwrap();
            assert_eq!(rules[index]["id"], result["ruleId"], "{result}");
            assert_eq!(result["level"], "error", "{result}");
            assert_ne!(result["message"]["text"], "");
            let location = &result["locations"][0]["physicalLocation"];
            let region = &location["region"];
            SarifResultSummary {
                rule_id: result["ruleId"].as_str().unwrap().to_owned(),
                uri: location["artifactLocation"]["uri"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
                region: ["startLine", "startColumn", "endLine", "endColumn"]
                    .map(|key| region[key].as_u64().unwrap()),
            }
        })
        .collect()
}

fn summary(rule_id: &str, uri: &str, region: [u64; 4]) -> SarifResultSummary {
    SarifResultSummary {
        rule_id: rule_id.to_owned(),
        uri: uri.to_owned(),
        region,
    }
}

#[test]
fn sarif_reports_a_clean_repository() {
    let repo = Fixture::repo();
    repo.write(
        "README.md",
        "# Project\n\nRead the [guide](docs/guide.md).\n",
    );
    repo.write("docs/guide.md", "# Guide\n");
    repo.commit("initial");

    let (code, log) = sarif_report(repo.root(), &[]);
    assert_eq!(code, 0);
    let run = &log["runs"][0];
    assert_eq!(run["results"], json!([]));
    assert_eq!(run["invocations"], json!([{"executionSuccessful": true}]));
    assert_eq!(run["tool"]["driver"]["name"], "koke");
    let rule_ids: Vec<&Value> = run["tool"]["driver"]["rules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|rule| &rule["id"])
        .collect();
    assert_eq!(
        rule_ids,
        [
            "broken-link",
            "stale-path",
            "stale-command",
            "stale-env",
            "stale-symbol"
        ]
    );
}

#[test]
fn sarif_reports_every_rule_with_code_point_columns_and_encoded_uris() {
    let repo = Fixture::repo();
    repo.write("package.json", r#"{"scripts": {"build": "tsc"}}"#);
    repo.write(".env.example", "API_URL=\nOLD_API_KEY=\n");
    repo.write("src/old.rs", "fn main() {}\nfn load_snapshot() {}\n");
    repo.write(
        "my docs/read me.md",
        "# ガイド\n\n日本語の[リンク](missing.md)です。\n\n古いパス `src/old.rs` を参照。\n\n\
         ```sh\nnpm run deploy\n```\n\n環境変数 `OLD_API_KEY` を設定。\n\n関数 `load_snapshot()` を呼ぶ。\n",
    );
    repo.commit("initial");
    repo.git(&["mv", "src/old.rs", "src/new.rs"]);
    repo.write("src/new.rs", "fn main() {}\n");
    repo.write(".env.example", "API_URL=\n");
    repo.commit("rename source and drop key");

    let (code, log) = sarif_report(repo.root(), &[]);
    assert_eq!(code, 1, "{log}");
    let uri = "my%20docs/read%20me.md";
    assert_eq!(
        checked_sarif_results(&log),
        [
            summary("broken-link", uri, [3, 5, 3, 22]),
            summary("stale-path", uri, [5, 6, 5, 18]),
            summary("stale-command", uri, [8, 1, 8, 15]),
            summary("stale-env", uri, [11, 6, 11, 19]),
            summary("stale-symbol", uri, [13, 4, 13, 21]),
        ]
    );
}

#[test]
fn sarif_doubles_literal_braces_in_messages() {
    let repo = Fixture::repo();
    repo.write("README.md", "[brace](missing%7B0%7D.md)\n");
    repo.commit("initial");

    let (code, log) = sarif_report(repo.root(), &[]);
    assert_eq!(code, 1, "{log}");
    assert_eq!(
        log["runs"][0]["results"][0]["message"]["text"],
        "link target `missing{{0}}.md` does not exist"
    );
}

#[test]
fn sarif_puts_the_shallow_clone_warning_in_tool_notifications() {
    let origin = Fixture::repo();
    origin.write("README.md", "# Project\n");
    origin.commit("first");
    origin.write("README.md", "# Project\n\nMore.\n");
    origin.commit("second");
    let clone = origin.shallow_clone();

    let (code, log) = sarif_report(&clone.root().join("clone"), &[]);
    assert_eq!(code, 0);
    let notifications = log["runs"][0]["invocations"][0]["toolExecutionNotifications"]
        .as_array()
        .unwrap();
    assert_eq!(notifications.len(), 1);
    assert_eq!(notifications[0]["descriptor"]["id"], "shallow-git-history");
    assert_eq!(notifications[0]["level"], "warning");
    assert!(
        notifications[0]["message"]["text"]
            .as_str()
            .unwrap()
            .starts_with("Git history is shallow")
    );
}

#[test]
fn fix_with_sarif_reports_only_the_remaining_problems() {
    let repo = Fixture::repo();
    repo.write("old.md", "# Old\n");
    repo.write("gone.md", "# Gone\n");
    repo.write("README.md", "[a](old.md) [b](gone.md)\n");
    repo.commit("initial");
    repo.git(&["mv", "old.md", "renamed.md"]);
    repo.git(&["rm", "--quiet", "gone.md"]);
    repo.commit("rename and delete");

    let (code, log) = sarif_report(repo.root(), &["--fix"]);
    assert_eq!(code, 1, "{log}");
    assert_eq!(repo.read("README.md"), "[a](renamed.md) [b](gone.md)\n");
    assert_eq!(
        checked_sarif_results(&log),
        [summary("broken-link", "README.md", [1, 17, 1, 29])]
    );

    repo.write("README.md", "[a](old.md)\n");
    let (code, log) = sarif_report(repo.root(), &["--fix"]);
    assert_eq!(code, 0, "{log}");
    assert_eq!(repo.read("README.md"), "[a](renamed.md)\n");
    assert_eq!(log["runs"][0]["results"], json!([]));
}
