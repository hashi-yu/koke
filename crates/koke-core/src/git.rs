//! Git deletion and rename history for paths that no longer exist.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};

use crate::LoadError;
use crate::types::{HistoryState, RepoPath};

const COMMIT_MARKER: &[u8] = b"COMMIT";

/// The fate of a path that is absent from the working tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathHistory {
    /// Moved, possibly over several commits, to a path that exists now. `commit` moved this path.
    Renamed { to: RepoPath, commit: String },
    /// Deleted in `commit`, directly or after being renamed.
    Deleted { commit: String },
}

/// Latest known fate of every path that Git history shows was renamed or deleted.
///
/// [`load_git_history`] leaves out paths that `.gitignore` rules ignore now: a build output or
/// `.env` file that was once committed and later ignored is absent on purpose. It also leaves out
/// paths below a directory that is now a symlink, which Git cannot address.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitPathHistory(BTreeMap<RepoPath, PathHistory>);

impl GitPathHistory {
    /// Returns what happened to `path`, if history records it.
    #[must_use]
    pub fn get(&self, path: &RepoPath) -> Option<&PathHistory> {
        self.0.get(path)
    }
}

impl FromIterator<(RepoPath, PathHistory)> for GitPathHistory {
    fn from_iter<I: IntoIterator<Item = (RepoPath, PathHistory)>>(entries: I) -> Self {
        Self(entries.into_iter().collect())
    }
}

/// Parses `git log --name-status --diff-filter=RD -M -z --format=%x00COMMIT%x00%H%x00`
/// output, newest commit first.
///
/// Rename chains collapse onto their final live path (`a -> b -> c` maps `a` to `c`), and a
/// chain that ends in a deletion maps to that deletion. Paths that exist in `live_files` are
/// skipped, as are renames whose destination is neither live nor recorded.
#[must_use]
pub fn parse_name_status_z(bytes: &[u8], live_files: &BTreeSet<RepoPath>) -> GitPathHistory {
    let mut history: BTreeMap<RepoPath, PathHistory> = BTreeMap::new();
    let mut tokens = bytes.split(|&byte| byte == 0);
    let mut commit: Option<String> = None;

    while let Some(token) = tokens.next() {
        let status = token.strip_prefix(b"\n").unwrap_or(token);
        match status {
            [] => {}
            COMMIT_MARKER => {
                commit = tokens
                    .next()
                    .and_then(|hash| std::str::from_utf8(hash).ok())
                    .map(str::to_owned);
            }
            [b'R' | b'C', ..] => {
                let (old, new) = (next_path(&mut tokens), next_path(&mut tokens));
                if let (b'R', Some(old), Some(new), Some(commit)) = (status[0], old, new, &commit) {
                    record_rename(&mut history, live_files, old, &new, commit);
                }
            }
            _ => {
                let path = next_path(&mut tokens);
                if let (b"D", Some(path), Some(commit)) = (status, path, &commit)
                    && !live_files.contains(&path)
                {
                    history.entry(path).or_insert_with(|| PathHistory::Deleted {
                        commit: commit.clone(),
                    });
                }
            }
        }
    }
    GitPathHistory(history)
}

fn next_path<'a>(tokens: &mut impl Iterator<Item = &'a [u8]>) -> Option<RepoPath> {
    tokens
        .next()
        .and_then(|token| std::str::from_utf8(token).ok())
        .and_then(RepoPath::parse)
}

fn record_rename(
    history: &mut BTreeMap<RepoPath, PathHistory>,
    live_files: &BTreeSet<RepoPath>,
    old: RepoPath,
    new: &RepoPath,
    commit: &str,
) {
    if live_files.contains(&old) || history.contains_key(&old) {
        return;
    }
    let fate = if live_files.contains(new) {
        PathHistory::Renamed {
            to: new.clone(),
            commit: commit.to_owned(),
        }
    } else {
        match history.get(new) {
            Some(PathHistory::Renamed { to, .. }) => PathHistory::Renamed {
                to: to.clone(),
                commit: commit.to_owned(),
            },
            Some(deleted @ PathHistory::Deleted { .. }) => deleted.clone(),
            None => return,
        }
    };
    history.insert(old, fate);
}

/// Reads rename and deletion history for the repository containing `root`, without paths that
/// are ignored now or lie below a symlink.
///
/// Paths are relative to `root`, which may be a subdirectory of the work tree. A directory
/// outside any work tree, or a machine without `git`, yields [`HistoryState::NoGit`]. A
/// repository without commits yields empty history.
///
/// # Errors
///
/// Returns [`LoadError::Git`] when `git` cannot be started or a history query fails.
pub fn load_git_history(
    root: &Path,
    live_files: &BTreeSet<RepoPath>,
) -> Result<(HistoryState, GitPathHistory), LoadError> {
    let no_git = Ok((HistoryState::NoGit, GitPathHistory::default()));
    let inside = match git(root, &["rev-parse", "--is-inside-work-tree"]) {
        Ok(output) => output,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return no_git,
        Err(error) => return Err(git_error(&["rev-parse"], error.to_string())),
    };
    if !inside.status.success() || inside.stdout.trim_ascii() != b"true" {
        return no_git;
    }

    let shallow = git_stdout(root, &["rev-parse", "--is-shallow-repository"])?;
    let state = if shallow.trim_ascii() == b"true" {
        HistoryState::Shallow
    } else {
        HistoryState::Complete
    };

    let has_commits = git(root, &["rev-parse", "--quiet", "--verify", "HEAD"])
        .is_ok_and(|output| output.status.success());
    if !has_commits {
        return Ok((state, GitPathHistory::default()));
    }

    let log = git_stdout(
        root,
        &[
            "log",
            "--relative",
            "--name-status",
            "--diff-filter=RD",
            "-M",
            "-z",
            "--no-color",
            "--format=%x00COMMIT%x00%H%x00",
        ],
    )?;
    let mut history = parse_name_status_z(&log, live_files);
    // `git check-ignore` rejects paths below a symlink, so drop those first.
    let symlinks = symlinked_dirs(root, history.0.keys());
    history
        .0
        .retain(|path, _| !path.ancestors().any(|dir| symlinks.contains(&dir)));
    let ignored = ignored_paths(root, history.0.keys())?;
    history.0.retain(|path, _| !ignored.contains(path));
    Ok((state, history))
}

/// Ancestor directories of `paths` that are symlinks on disk.
fn symlinked_dirs<'a>(
    root: &Path,
    paths: impl Iterator<Item = &'a RepoPath>,
) -> BTreeSet<RepoPath> {
    let dirs: BTreeSet<RepoPath> = paths.flat_map(RepoPath::ancestors).collect();
    dirs.into_iter()
        .filter(|dir| {
            fs::symlink_metadata(root.join(dir.as_str()))
                .is_ok_and(|metadata| metadata.file_type().is_symlink())
        })
        .collect()
}

/// Returns the members of `paths` that `.gitignore` rules ignore. `--no-index` lets paths inside
/// a submodule through instead of failing the whole query.
fn ignored_paths<'a>(
    root: &Path,
    paths: impl Iterator<Item = &'a RepoPath>,
) -> Result<BTreeSet<RepoPath>, LoadError> {
    const ARGS: [&str; 4] = ["check-ignore", "-z", "--no-index", "--stdin"];
    let input: Vec<u8> = paths
        .flat_map(|path| path.as_str().bytes().chain([0]))
        .collect();
    if input.is_empty() {
        return Ok(BTreeSet::new());
    }
    let spawn_error = |error: io::Error| git_error(&ARGS, error.to_string());
    let mut child = git_command(root)
        .args(ARGS)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(spawn_error)?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    // Write from another thread so a full stdout pipe cannot deadlock the two processes.
    let output = std::thread::scope(|scope| {
        scope.spawn(move || stdin.write_all(&input));
        child.wait_with_output()
    })
    .map_err(spawn_error)?;
    // Exit status 1 means no path is ignored.
    if !matches!(output.status.code(), Some(0 | 1)) {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(git_error(&ARGS, stderr));
    }
    Ok(output
        .stdout
        .split(|&byte| byte == 0)
        .filter_map(|path| std::str::from_utf8(path).ok())
        .filter_map(RepoPath::parse)
        .collect())
}

fn git_command(root: &Path) -> Command {
    let mut command = Command::new("git");
    command.arg("-C").arg(root).args([
        "-c",
        "core.quotepath=false",
        "-c",
        "log.showSignature=false",
    ]);
    command
}

fn git(root: &Path, args: &[&str]) -> io::Result<Output> {
    git_command(root).args(args).output()
}

fn git_stdout(root: &Path, args: &[&str]) -> Result<Vec<u8>, LoadError> {
    let output = git(root, args).map_err(|error| git_error(args, error.to_string()))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        Err(git_error(args, stderr))
    }
}

fn git_error(args: &[&str], detail: String) -> LoadError {
    LoadError::Git {
        command: args.join(" "),
        detail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(value: &str) -> RepoPath {
        RepoPath::parse(value).unwrap()
    }

    fn live(paths: &[&str]) -> BTreeSet<RepoPath> {
        paths.iter().map(|p| path(p)).collect()
    }

    /// Encodes commits (newest first) the way `git log -z` prints them.
    fn log(commits: &[(&str, &[&[&str]])]) -> Vec<u8> {
        let mut out = Vec::new();
        for (hash, changes) in commits {
            out.extend_from_slice(format!("\0COMMIT\0{hash}\0\0\n").as_bytes());
            for change in *changes {
                for field in *change {
                    out.extend_from_slice(field.as_bytes());
                    out.push(0);
                }
            }
            out.push(0);
        }
        out
    }

    fn renamed(to: &str, commit: &str) -> PathHistory {
        PathHistory::Renamed {
            to: path(to),
            commit: commit.to_owned(),
        }
    }

    fn deleted(commit: &str) -> PathHistory {
        PathHistory::Deleted {
            commit: commit.to_owned(),
        }
    }

    #[test]
    fn parses_real_git_output() {
        // Captured from `git log` on a repository with a two-hop rename, a rename to a
        // non-ASCII path, and a deletion.
        let bytes = b"\0COMMIT\x00291a11374ca83642bf9947048b8b9c8cf1bdd0e5\0\0\nD\0b.md\0\
            \0COMMIT\x002a45af065da9dc8dd1129d7ff8f9ee9401142679\0\0\nR100\0docs/a2.md\0other/a3.md\0\
            R100\0sp ace.md\0\xe6\x97\xa5\xe6\x9c\xac.md\0\
            \0COMMIT\x0027a1d0ed929733111e4f4ff728169cd00f51e92f\0\0\nR100\0docs/a.md\0docs/a2.md\0";
        let history = parse_name_status_z(bytes, &live(&["other/a3.md", "日本.md"]));
        let expected: GitPathHistory = [
            (
                path("b.md"),
                deleted("291a11374ca83642bf9947048b8b9c8cf1bdd0e5"),
            ),
            (
                path("docs/a2.md"),
                renamed("other/a3.md", "2a45af065da9dc8dd1129d7ff8f9ee9401142679"),
            ),
            (
                path("docs/a.md"),
                renamed("other/a3.md", "27a1d0ed929733111e4f4ff728169cd00f51e92f"),
            ),
            (
                path("sp ace.md"),
                renamed("日本.md", "2a45af065da9dc8dd1129d7ff8f9ee9401142679"),
            ),
        ]
        .into_iter()
        .collect();
        assert_eq!(history, expected);
    }

    #[test]
    fn multi_hop_rename_maps_to_final_live_path() {
        let bytes = log(&[
            ("c3", &[&["R100", "b.md", "c.md"]]),
            ("c2", &[&["R090", "a.md", "b.md"]]),
        ]);
        let history = parse_name_status_z(&bytes, &live(&["c.md"]));
        assert_eq!(history.get(&path("a.md")), Some(&renamed("c.md", "c2")));
        assert_eq!(history.get(&path("b.md")), Some(&renamed("c.md", "c3")));
    }

    #[test]
    fn rename_chain_ending_in_deletion_maps_to_deletion() {
        let bytes = log(&[
            ("c4", &[&["D", "c.md"]]),
            ("c3", &[&["R100", "b.md", "c.md"]]),
            ("c2", &[&["R100", "a.md", "b.md"]]),
        ]);
        let history = parse_name_status_z(&bytes, &live(&[]));
        for old in ["a.md", "b.md", "c.md"] {
            assert_eq!(history.get(&path(old)), Some(&deleted("c4")), "{old}");
        }
    }

    #[test]
    fn live_paths_are_never_recorded() {
        let bytes = log(&[
            ("c3", &[&["D", "back.md"]]),
            ("c2", &[&["R100", "again.md", "new.md"]]),
        ]);
        let history = parse_name_status_z(&bytes, &live(&["back.md", "again.md", "new.md"]));
        assert_eq!(history, GitPathHistory::default());
    }

    #[test]
    fn newest_event_wins() {
        let bytes = log(&[
            ("c5", &[&["D", "a.md"]]),
            ("c2", &[&["R100", "a.md", "b.md"]]),
        ]);
        let history = parse_name_status_z(&bytes, &live(&["b.md"]));
        assert_eq!(history.get(&path("a.md")), Some(&deleted("c5")));
    }

    #[test]
    fn rename_to_unknown_destination_is_skipped() {
        let bytes = log(&[("c1", &[&["R100", "a.md", "gone.md"]])]);
        assert_eq!(
            parse_name_status_z(&bytes, &live(&[])),
            GitPathHistory::default()
        );
    }

    #[test]
    fn copies_and_other_statuses_consume_their_paths() {
        let bytes = log(&[(
            "c1",
            &[&["C100", "src.md", "COMMIT"], &["M", "D"], &["D", "old.md"]],
        )]);
        let history = parse_name_status_z(&bytes, &live(&[]));
        let expected: GitPathHistory = [(path("old.md"), deleted("c1"))].into_iter().collect();
        assert_eq!(history, expected);
    }
}
