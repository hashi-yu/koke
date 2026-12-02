//! Git deletion and rename history for paths that no longer exist.

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Write};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::LoadError;
use crate::markdown::ParsedDocument;
use crate::snapshot::is_markdown;
use crate::symbols::{
    DefinedSymbols, SourceLanguage, SymbolRef, extract_defined_symbols, extract_symbol_candidates,
    source_pathspecs,
};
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

/// File names of the env templates whose history `stale-env` reads, such as `.env.example`.
pub const ENV_TEMPLATE_NAMES: [&str; 3] = [".env.example", ".env.sample", ".env.template"];

/// The commit that removed an environment variable from an env template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedEnvKey {
    /// The template's current path. `git log --follow` reads its history across renames.
    pub env_file: RepoPath,
    pub commit: String,
}

type StaleLinesByLine<K> = BTreeMap<usize, BTreeSet<K>>;
type StaleLinesByDoc<K> = BTreeMap<RepoPath, StaleLinesByLine<K>>;

const GIT_BINARY_SNIFF_BYTES: u64 = 8000;

/// Names `K` that Git history shows were removed, each with the removal `R` that proves it,
/// together with the Markdown lines that name them and that Git blame dates before the removal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovalHistory<K, R> {
    removed: BTreeMap<K, R>,
    stale_lines: StaleLinesByDoc<K>,
}

/// Environment variables that Git history shows were removed from an env template, that no live
/// env template defines, even in a comment, and that no live file other than Markdown names.
pub type EnvKeyHistory = RemovalHistory<String, RemovedEnvKey>;

/// Code symbols whose definition Git history shows was removed from a source file, and whose
/// name no live file other than Markdown contains.
pub type SymbolHistory = RemovalHistory<SymbolRef, RemovedSymbol>;

impl<K, R> Default for RemovalHistory<K, R> {
    fn default() -> Self {
        Self {
            removed: BTreeMap::new(),
            stale_lines: BTreeMap::new(),
        }
    }
}

impl<K: Ord, R> RemovalHistory<K, R> {
    #[must_use]
    pub fn new(removed: BTreeMap<K, R>, stale_lines: StaleLinesByDoc<K>) -> Self {
        Self {
            removed,
            stale_lines,
        }
    }

    /// Returns where and when `name` was removed, if history records it.
    #[must_use]
    pub fn get<Q: Ord + ?Sized>(&self, name: &Q) -> Option<&R>
    where
        K: Borrow<Q>,
    {
        self.removed.get(name)
    }

    /// Returns whether no document line names a name that was removed after the line was
    /// written.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.stale_lines.is_empty()
    }

    /// Returns whether some line of `doc` names a name that was removed after the line was
    /// written.
    #[must_use]
    pub fn has_stale_lines(&self, doc: &RepoPath) -> bool {
        self.stale_lines.contains_key(doc)
    }

    /// Returns this history for an edited copy of `doc`: each of its stale lines moves to the
    /// line `saved_to_edited` maps it to, and a line it does not map is no longer stale.
    #[must_use]
    pub fn remap_document_lines(
        &self,
        doc: &RepoPath,
        saved_to_edited: &BTreeMap<usize, usize>,
    ) -> Self
    where
        K: Clone,
        R: Clone,
    {
        let mut remapped = self.clone();
        if let Some(lines) = remapped.stale_lines.remove(doc) {
            let moved: StaleLinesByLine<K> = lines
                .into_iter()
                .filter_map(|(line, names)| Some((*saved_to_edited.get(&line)?, names)))
                .collect();
            if !moved.is_empty() {
                remapped.stale_lines.insert(doc.clone(), moved);
            }
        }
        remapped
    }

    /// Returns whether one of `lines` of `doc` names `name` and was last changed before `name`
    /// was removed.
    #[must_use]
    pub fn predates_removal<Q: Ord + ?Sized>(
        &self,
        doc: &RepoPath,
        lines: RangeInclusive<usize>,
        name: &Q,
    ) -> bool
    where
        K: Borrow<Q>,
    {
        self.stale_lines
            .get(doc)
            .is_some_and(|stale| stale.range(lines).any(|(_, names)| names.contains(name)))
    }
}

/// Whether `name` is specific enough to be an environment variable koke checks: upper-case
/// ASCII letters, digits, and `_`, starting with a letter, at least three characters, and with
/// at least one `_`. Single words such as `PORT` or `DEBUG` mean too many other things.
#[must_use]
pub fn is_env_key(name: &str) -> bool {
    is_env_key_bytes(name.as_bytes())
}

fn is_env_key_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= 3
        && bytes[0].is_ascii_uppercase()
        && bytes.contains(&b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
}

fn env_line_key(line: &str) -> Option<&str> {
    let line = line.trim_start();
    let line = line.strip_prefix('#').map_or(line, str::trim_start);
    let line = line
        .strip_prefix("export")
        .filter(|rest| rest.starts_with([' ', '\t']))
        .map_or(line, str::trim_start);
    let (key, _) = line.split_once('=')?;
    let key = key.trim_end();
    is_env_key(key).then_some(key)
}

/// Every key that an env template defines, commented out or not.
#[must_use]
pub fn parse_env_keys(source: &str) -> BTreeSet<String> {
    source
        .lines()
        .filter_map(env_line_key)
        .map(str::to_owned)
        .collect()
}

/// Parses `git log --follow --patch -U0 --no-color --format='COMMIT %H' -- <env_file>` output,
/// newest commit first, into the keys each commit removed.
///
/// A key counts as removed when a commit deletes a line that defines it and adds none, so
/// editing a value or commenting a key out is not a removal. Keys in `live_keys` are skipped,
/// and the newest removal wins.
#[must_use]
pub fn parse_env_history_patch(
    env_file: &RepoPath,
    bytes: &[u8],
    live_keys: &BTreeSet<String>,
) -> BTreeMap<String, RemovedEnvKey> {
    let mut removed_keys = BTreeMap::new();
    let mut record = |commit: Option<String>, removed: BTreeSet<String>, added: &BTreeSet<_>| {
        let Some(commit) = commit else { return };
        for key in removed.difference(added) {
            if !live_keys.contains(key) {
                removed_keys
                    .entry(key.clone())
                    .or_insert_with(|| RemovedEnvKey {
                        env_file: env_file.clone(),
                        commit: commit.clone(),
                    });
            }
        }
    };

    let mut commit = None;
    let (mut removed, mut added) = (BTreeSet::new(), BTreeSet::new());
    let mut in_hunk = false;
    for line in bytes.split(|&byte| byte == b'\n') {
        let line = String::from_utf8_lossy(line);
        if let Some(hash) = line.strip_prefix("COMMIT ") {
            record(commit.take(), std::mem::take(&mut removed), &added);
            added.clear();
            commit = Some(hash.trim().to_owned());
            in_hunk = false;
        } else if line.starts_with("diff ") {
            in_hunk = false;
        } else if line.starts_with("@@") {
            in_hunk = true;
        } else if in_hunk {
            let (set, content) = match line.split_at_checked(1) {
                Some(("-", content)) => (&mut removed, content),
                Some(("+", content)) => (&mut added, content),
                _ => continue,
            };
            set.extend(env_line_key(content).map(str::to_owned));
        }
    }
    record(commit, removed, &added);
    removed_keys
}

/// Reads which keys every live env template lost over its Git history, then the lines of
/// `documents` that name one of them and that `git blame` dates before its removal.
///
/// A key that one of `other_files` still names is dropped first, such as one that code reads with
/// a default or that moved to a schema or compose file. The snapshot passes every live file
/// except Markdown as `other_files`, and the Markdown files that `stale-env` checks as
/// `documents`.
///
/// Returns empty history without running Git when there is no repository or no env template.
///
/// # Errors
///
/// Returns [`LoadError::Git`] when a history query fails.
pub fn load_env_history<'a>(
    root: &Path,
    history_state: HistoryState,
    env_files: &[RepoPath],
    other_files: impl IntoIterator<Item = &'a RepoPath>,
    documents: impl IntoIterator<Item = &'a RepoPath>,
) -> Result<EnvKeyHistory, LoadError> {
    if history_state == HistoryState::NoGit || env_files.is_empty() || !has_commits(root) {
        return Ok(EnvKeyHistory::default());
    }
    let mut live_keys = BTreeSet::new();
    for path in env_files {
        let full = root.join(path.as_str());
        match fs::read_to_string(&full) {
            Ok(source) => live_keys.extend(parse_env_keys(&source)),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                return Ok(EnvKeyHistory::default());
            }
            Err(source) => return Err(LoadError::Io { path: full, source }),
        }
    }
    let log = |env_file: &RepoPath| {
        git_stdout(
            root,
            &[
                "--literal-pathspecs",
                "log",
                "--follow",
                "--patch",
                "-U0",
                "--no-color",
                "--no-ext-diff",
                "--format=COMMIT %H",
                "--",
                env_file.as_str(),
            ],
        )
    };
    let mut history = BTreeMap::new();
    for (env_file, log) in env_files.iter().zip(parallel_map_ordered(env_files, log)) {
        for (key, removal) in parse_env_history_patch(env_file, &log?, &live_keys) {
            history.entry(key).or_insert(removal);
        }
    }
    if history.is_empty() {
        return Ok(EnvKeyHistory::default());
    }
    let other_files: Vec<PathBuf> = other_files
        .into_iter()
        .map(|path| root.join(path.as_str()))
        .collect();
    let named = named_in_files(&other_files, |word| {
        is_env_key(word) && history.contains_key(word)
    });
    history.retain(|key, _| !named.contains(key));
    if history.is_empty() {
        return Ok(EnvKeyHistory::default());
    }
    let stale_lines = stale_lines(
        root,
        &history,
        String::as_str,
        |removed| &removed.commit,
        documents,
    );
    Ok(EnvKeyHistory::new(history, stale_lines))
}

/// The commit that removed a symbol's definition from a source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedSymbol {
    /// The file that defined the symbol before `commit`, under the name it had then.
    pub source_file: RepoPath,
    pub commit: String,
}

const SYMBOL_COMMIT_LIMIT: &str = "--max-count=20";

/// Reads which symbols that `documents` refer to in inline code lost their definition in a Rust,
/// TypeScript, or JavaScript file over Git history, then the lines of `documents` that name one
/// of them and that `git blame` dates before its removal.
///
/// A symbol whose name a live file other than Markdown contains is dropped before its history
/// is read, which covers live, moved, generated, and external symbols that code still uses.
/// Live files are `other_files`, which the snapshot fills with every file it walked except
/// Markdown, plus every file Git tracks anywhere in the repository, even outside `root` or
/// under a `.gitignore` rule. For each remaining name, Git lists the newest 20 non-merge
/// commits that change how often the name occurs in a source file. The newest of them that
/// deletes a file defining the symbol, or leaves it without the definition, is its removal.
/// A member such as `ActualClient.fetchData()` counts only where its owner defines it, so the
/// same name under another owner is neither its definition nor its removal. Comments,
/// strings, and call sites are not definitions, so removing only those is not a removal.
///
/// Returns empty history without running Git when there is no repository or no candidate.
///
/// # Errors
///
/// Returns [`LoadError::Git`] when a history query fails.
pub fn load_symbol_history<'a>(
    root: &Path,
    history_state: HistoryState,
    other_files: impl IntoIterator<Item = &'a RepoPath>,
    documents: impl IntoIterator<Item = &'a ParsedDocument>,
) -> Result<SymbolHistory, LoadError> {
    let documents: Vec<&ParsedDocument> = documents.into_iter().collect();
    let candidates: BTreeSet<SymbolRef> = documents
        .iter()
        .flat_map(|doc| &doc.inline_codes)
        .flat_map(|code| extract_symbol_candidates(&code.text))
        .collect();
    if history_state == HistoryState::NoGit || candidates.is_empty() || !has_commits(root) {
        return Ok(SymbolHistory::default());
    }
    let location = git_stdout(root, &["rev-parse", "--show-cdup", "--show-prefix"])?;
    let location = String::from_utf8_lossy(&location);
    let mut location = location.lines();
    let top = root.join(location.next().unwrap_or_default());
    let prefix = location.next().unwrap_or_default();
    let tracked = git_stdout(&top, &["ls-files", "-z"])?;
    let tracked = tracked
        .split(|&byte| byte == 0)
        .filter_map(|path| std::str::from_utf8(path).ok())
        .filter_map(RepoPath::parse)
        .filter(|path| !is_markdown(path))
        .map(|path| path.as_str().to_owned());
    let live_files: BTreeSet<String> = other_files
        .into_iter()
        .map(|path| format!("{prefix}{path}"))
        .chain(tracked)
        .collect();
    let live_files: Vec<PathBuf> = live_files.iter().map(|path| top.join(path)).collect();
    let candidate_names: BTreeSet<&str> = candidates.iter().map(SymbolRef::name).collect();
    let named = named_in_files(&live_files, |word| candidate_names.contains(word));
    let mut by_name: BTreeMap<&str, Vec<&SymbolRef>> = BTreeMap::new();
    for reference in candidates.iter().filter(|r| !named.contains(r.name())) {
        by_name.entry(reference.name()).or_default().push(reference);
    }
    let by_name: Vec<_> = by_name.into_iter().collect();
    let removals = parallel_map_ordered(&by_name, |(name, references)| {
        symbol_removals(root, prefix, name, references)
    });
    let mut history = BTreeMap::new();
    for removals in removals {
        history.extend(removals?);
    }
    if history.is_empty() {
        return Ok(SymbolHistory::default());
    }
    let paths = documents.iter().map(|doc| &doc.path);
    let stale_lines = stale_lines(
        root,
        &history,
        SymbolRef::name,
        |removed| &removed.commit,
        paths,
    );
    Ok(SymbolHistory::new(history, stale_lines))
}

/// Finds the newest commit that removed the definition of each of `references`, which all
/// share `name`, from a source file. `prefix` is the path from the work tree root to `root`,
/// which `git cat-file` needs.
fn symbol_removals(
    root: &Path,
    prefix: &str,
    name: &str,
    references: &[&SymbolRef],
) -> Result<Vec<(SymbolRef, RemovedSymbol)>, LoadError> {
    let pickaxe = format!("-S{name}");
    let pathspecs: Vec<String> = source_pathspecs().collect();
    let mut args = vec![
        "log",
        "--relative",
        "--no-merges",
        "--name-status",
        "-M",
        "-z",
        "--no-color",
        "--format=%x00COMMIT%x00%H%x00",
        SYMBOL_COMMIT_LIMIT,
        &pickaxe,
        "--",
    ];
    args.extend(pathspecs.iter().map(String::as_str));
    let log = git_stdout(root, &args)?;
    // A root commit has no parent and a shallow boundary hides it, so its blob cannot be read.
    let definitions = |rev: &str, path: &RepoPath| -> Option<DefinedSymbols> {
        let lang = SourceLanguage::from_path(path)?;
        let output = git(
            root,
            &["cat-file", "blob", &format!("{rev}:{prefix}{path}")],
        )
        .ok()?;
        let source = String::from_utf8(output.stdout).ok()?;
        output
            .status
            .success()
            .then(|| extract_defined_symbols(lang, &source))
    };
    let mut pending = references.to_vec();
    let mut removals = Vec::new();
    for change in parse_source_changes(&log) {
        let Some(before) = definitions(&format!("{}^", change.commit), &change.path_in_parent)
        else {
            continue;
        };
        if !pending.iter().any(|reference| before.contains(reference)) {
            continue;
        }
        let after = match &change.path_in_commit {
            None => DefinedSymbols::default(),
            Some(path) => match definitions(&change.commit, path) {
                Some(after) => after,
                None => continue,
            },
        };
        pending.retain(|reference| {
            let removed = before.contains(reference) && !after.contains(reference);
            if removed {
                let removal = RemovedSymbol {
                    source_file: change.path_in_parent.clone(),
                    commit: change.commit.clone(),
                };
                removals.push(((*reference).clone(), removal));
            }
            !removed
        });
        if pending.is_empty() {
            break;
        }
    }
    Ok(removals)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SourceChange {
    commit: String,
    path_in_parent: RepoPath,
    /// `None` when the commit deleted the file.
    path_in_commit: Option<RepoPath>,
}

/// Parses the `git log` output that [`symbol_removals`] reads, where each commit is
/// `\0COMMIT\0<hash>\0` followed by NUL-separated status letters and paths, into the files
/// each commit modified, renamed, or deleted, newest commit first. Other statuses, such as
/// added, copied, and type-changed files, are skipped.
fn parse_source_changes(bytes: &[u8]) -> Vec<SourceChange> {
    let mut changes = Vec::new();
    let mut tokens = bytes.split(|&byte| byte == 0);
    let mut commit: Option<String> = None;
    while let Some(token) = tokens.next() {
        let status = token.strip_prefix(b"\n").unwrap_or(token);
        let (path_in_parent, path_in_commit) = match status {
            [] => continue,
            COMMIT_MARKER => {
                commit = tokens
                    .next()
                    .and_then(|hash| std::str::from_utf8(hash).ok())
                    .map(str::to_owned);
                continue;
            }
            [b'R' | b'C', ..] => {
                let (old, new) = (next_path(&mut tokens), next_path(&mut tokens));
                match (status[0], old, new) {
                    (b'R', Some(old), Some(new)) => (old, Some(new)),
                    _ => continue,
                }
            }
            _ => match (status, next_path(&mut tokens)) {
                (b"M", Some(path)) => (path.clone(), Some(path)),
                (b"D", Some(path)) => (path, None),
                _ => continue,
            },
        };
        if let Some(commit) = &commit {
            changes.push(SourceChange {
                commit: commit.clone(),
                path_in_parent,
                path_in_commit,
            });
        }
    }
    changes
}

/// Runs `f` on every item, as many at a time as the machine has cores.
fn parallel_map_ordered<T: Sync, U: Send>(items: &[T], f: impl Fn(&T) -> U + Sync) -> Vec<U> {
    let batch = std::thread::available_parallelism().map_or(4, usize::from);
    let f = &f;
    items
        .chunks(batch)
        .flat_map(|chunk| {
            std::thread::scope(|scope| {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|item| scope.spawn(move || f(item)))
                    .collect();
                handles
                    .into_iter()
                    .map(|handle| {
                        handle
                            .join()
                            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect()
}

/// The lines of `documents` that contain the name of a key of `history`, as `name_of` spells
/// it, and that `git blame` dates before the key's removal.
fn stale_lines<'a, K: Ord + Clone, R>(
    root: &Path,
    history: &BTreeMap<K, R>,
    name_of: impl Fn(&K) -> &str,
    commit_of: impl Fn(&R) -> &str,
    documents: impl IntoIterator<Item = &'a RepoPath>,
) -> StaleLinesByDoc<K> {
    let mut keys_by_name: BTreeMap<&str, Vec<&K>> = BTreeMap::new();
    for key in history.keys() {
        keys_by_name.entry(name_of(key)).or_default().push(key);
    }
    let mut ancestry_cache: BTreeMap<(String, String), Ancestry> = BTreeMap::new();
    let mut stale = BTreeMap::new();
    for doc in documents {
        let Ok(source) = fs::read_to_string(root.join(doc.as_str())) else {
            continue;
        };
        let mentions: BTreeMap<usize, BTreeSet<&K>> = source
            .lines()
            .enumerate()
            .map(|(index, line)| {
                let keys = ascii_identifiers(line)
                    .filter_map(|(_, word)| keys_by_name.get(word))
                    .flatten()
                    .copied();
                (index + 1, keys.collect::<BTreeSet<_>>())
            })
            .filter(|(_, keys)| !keys.is_empty())
            .collect();
        if mentions.is_empty() {
            continue;
        }
        let mut args = vec!["blame".to_owned(), "--porcelain".to_owned()];
        args.extend(mentions.keys().map(|line| format!("-L{line},{line}")));
        args.extend(["--".to_owned(), doc.as_str().to_owned()]);
        let Ok(output) = git_command(root).args(&args).output() else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        let blamed = parse_blame_porcelain(&output.stdout);
        let mut doc_stale: StaleLinesByLine<K> = BTreeMap::new();
        for (line, keys) in mentions {
            let Some(line_commit) = blamed.get(&line).filter(|c| !is_null_commit(c)) else {
                continue;
            };
            for key in keys {
                let removal = commit_of(&history[key]);
                if line_commit == removal {
                    continue;
                }
                let relation = *ancestry_cache
                    .entry((line_commit.clone(), removal.to_owned()))
                    .or_insert_with(|| ancestry(root, line_commit, removal));
                if relation == Ancestry::Ancestor {
                    doc_stale.entry(line).or_default().insert(key.clone());
                }
            }
        }
        if !doc_stale.is_empty() {
            stale.insert(doc.clone(), doc_stale);
        }
    }
    stale
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ancestry {
    Ancestor,
    NotAncestor,
    Unknown,
}

fn ancestry(root: &Path, ancestor: &str, commit: &str) -> Ancestry {
    let Ok(output) = git(root, &["merge-base", "--is-ancestor", ancestor, commit]) else {
        return Ancestry::Unknown;
    };
    match output.status.code() {
        Some(0) => Ancestry::Ancestor,
        Some(1) => Ancestry::NotAncestor,
        _ => Ancestry::Unknown,
    }
}

/// The hash `git blame` gives lines that are not committed yet.
fn is_null_commit(commit: &str) -> bool {
    commit.bytes().all(|byte| byte == b'0')
}

/// Parses `git blame --porcelain` output into the commit that last changed each one-based line.
#[must_use]
pub fn parse_blame_porcelain(bytes: &[u8]) -> BTreeMap<usize, String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .filter(|line| !line.starts_with('\t'))
        .filter_map(|line| {
            let mut fields = line.split(' ');
            let commit = fields.next()?;
            let is_hash = commit.len() >= 40 && commit.bytes().all(|b| b.is_ascii_hexdigit());
            let final_line = fields.nth(1)?.parse().ok()?;
            is_hash.then(|| (final_line, commit.to_owned()))
        })
        .collect()
}

fn is_ascii_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// The runs of ASCII letters, digits, and `_` in `text`, with their byte ranges.
pub(crate) fn ascii_identifiers(
    text: &str,
) -> impl Iterator<Item = (std::ops::Range<usize>, &str)> {
    let bytes = text.as_bytes();
    let mut at = 0;
    std::iter::from_fn(move || {
        let start = at
            + bytes[at..]
                .iter()
                .position(|&byte| is_ascii_word_byte(byte))?;
        let end = bytes[start..]
            .iter()
            .position(|&byte| !is_ascii_word_byte(byte))
            .map_or(bytes.len(), |length| start + length);
        at = end;
        Some((start..end, &text[start..end]))
    })
}

/// The words of the text files among `files` for which `is_name` holds. A word is a run of
/// ASCII letters, digits, and `_`.
fn named_in_files(files: &[PathBuf], is_name: impl Fn(&str) -> bool + Sync) -> BTreeSet<String> {
    let named_in = |file: &PathBuf| -> BTreeSet<String> {
        let Some(bytes) = read_text(file) else {
            return BTreeSet::new();
        };
        bytes
            .split(|&byte| !is_ascii_word_byte(byte))
            .filter(|word| !word.is_empty())
            .filter_map(|word| std::str::from_utf8(word).ok())
            .filter(|word| is_name(word))
            .map(str::to_owned)
            .collect()
    };
    let threads = std::thread::available_parallelism().map_or(4, usize::from);
    let chunk = files.len().div_ceil(threads).max(1);
    std::thread::scope(|scope| {
        let handles: Vec<_> = files
            .chunks(chunk)
            .map(|files| scope.spawn(move || files.iter().flat_map(&named_in).collect()))
            .collect();
        handles
            .into_iter()
            .flat_map(
                |handle: std::thread::ScopedJoinHandle<'_, BTreeSet<String>>| {
                    handle
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                },
            )
            .collect()
    })
}

fn read_text(path: &Path) -> Option<Vec<u8>> {
    let mut file = fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    (&mut file)
        .take(GIT_BINARY_SNIFF_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.contains(&0) {
        return None;
    }
    file.read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// The live env templates, in path order.
#[must_use]
pub fn env_template_files(live_files: &BTreeSet<RepoPath>) -> Vec<RepoPath> {
    live_files
        .iter()
        .filter(|path| ENV_TEMPLATE_NAMES.contains(&path.file_name()))
        .cloned()
        .collect()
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

fn has_commits(root: &Path) -> bool {
    git(root, &["rev-parse", "--quiet", "--verify", "HEAD"])
        .is_ok_and(|output| output.status.success())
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

    fn keys(values: &[&str]) -> BTreeSet<String> {
        values.iter().map(|&key| key.to_owned()).collect()
    }

    fn removed_in(env_file: &str, commit: &str) -> RemovedEnvKey {
        RemovedEnvKey {
            env_file: path(env_file),
            commit: commit.to_owned(),
        }
    }

    fn patch(commits: &[(&str, &[&str])]) -> Vec<u8> {
        let mut out = String::new();
        for (hash, lines) in commits {
            out.push_str("COMMIT ");
            out.push_str(hash);
            out.push_str(
                "\n\ndiff --git a/.env.example b/.env.example\n\
                 --- a/.env.example\n+++ b/.env.example\n@@ -1 +1 @@\n",
            );
            for line in *lines {
                out.push_str(line);
                out.push('\n');
            }
        }
        out.into_bytes()
    }

    #[test]
    fn parse_env_keys_reads_active_exported_and_commented_keys() {
        let source = "# Database\nDATABASE_URL=postgres://localhost\n\
                      export API_TOKEN=\"a=b\"\n  # SENTRY_DSN=\n#export OPT_FLAG=1\n\
                      #  SPACED_KEY = 1\nWIN_KEY=1\r\n\
                      PORT=3000\nDEBUG=true\nX_=1\nlower_key=1\nMixed_Key=1\n\
                      # Set NOT_A_KEY to configure\nexport=1\nexportFOO_BAR=1\n";
        assert_eq!(
            parse_env_keys(source),
            keys(&[
                "API_TOKEN",
                "DATABASE_URL",
                "OPT_FLAG",
                "SENTRY_DSN",
                "SPACED_KEY",
                "WIN_KEY",
            ])
        );
    }

    #[test]
    fn env_history_parses_real_git_output() {
        let bytes = b"COMMIT 4d203aacc326d77c4a6023ee9789084560364920\n\n\
            diff --git a/.env.template b/.env.template\nindex 6323006..fa03558 100644\n\
            --- a/.env.template\n+++ b/.env.template\n@@ -1,0 +2 @@ A_KEY=9\n+NEW_KEY=1\n\
            COMMIT 6244c0afd4d60970f7d1a129bff814317c3c2ee0\n\n\
            diff --git a/.env.example b/.env.template\nsimilarity index 100%\n\
            rename from .env.example\nrename to .env.template\n\
            COMMIT 958ed3577c0e45960d811e5272ef9d7173f9aab6\n\n\
            diff --git a/.env.example b/.env.example\nindex e7bdbaf..6323006 100644\n\
            --- a/.env.example\n+++ b/.env.example\n@@ -1,3 +1 @@\n\
            -A_KEY=1\n-OLD_KEY=2\n-# OPT_KEY=3\n+A_KEY=9\n\
            COMMIT 8b12b5ecc95b9d8744f77d098e0bb94dfe0357ea\n\n\
            diff --git a/.env.example b/.env.example\nnew file mode 100644\n\
            index 0000000..e7bdbaf\n--- /dev/null\n+++ b/.env.example\n@@ -0,0 +1,3 @@\n\
            +A_KEY=1\n+OLD_KEY=2\n+# OPT_KEY=3\n";
        let env_file = path(".env.template");
        let removed = parse_env_history_patch(&env_file, bytes, &keys(&["A_KEY", "NEW_KEY"]));
        let commit = "958ed3577c0e45960d811e5272ef9d7173f9aab6";
        assert_eq!(
            removed,
            BTreeMap::from([
                ("OLD_KEY".to_owned(), removed_in(".env.template", commit)),
                ("OPT_KEY".to_owned(), removed_in(".env.template", commit)),
            ])
        );
    }

    #[test]
    fn value_edits_and_commenting_out_are_not_removals() {
        let bytes = patch(&[
            ("c3", &["-API_URL=http://a", "+API_URL=http://b"]),
            ("c2", &["-SENTRY_DSN=x", "+# SENTRY_DSN=x"]),
            ("c1", &["-# EXPORT_ME=1", "+export EXPORT_ME=1"]),
        ]);
        let removed = parse_env_history_patch(&path(".env.example"), &bytes, &keys(&[]));
        assert_eq!(removed, BTreeMap::new());
    }

    #[test]
    fn live_keys_and_diff_headers_are_never_removals() {
        let bytes = b"COMMIT c2\n\ndiff --git a/.env.example b/.env.example\n\
            --- a/OLD_HEADER=1\n+++ b/.env.example\n@@ -1,2 +0,0 @@\n-BACK_AGAIN=1\n-GONE_KEY=1\n";
        let removed = parse_env_history_patch(&path(".env.example"), bytes, &keys(&["BACK_AGAIN"]));
        assert_eq!(
            removed.keys().collect::<Vec<_>>(),
            ["GONE_KEY"],
            "a key re-added later or defined in another live template is not reported"
        );
    }

    #[test]
    fn newest_removal_wins() {
        let bytes = patch(&[
            ("c4", &["-OLD_KEY=2"]),
            ("c3", &["+OLD_KEY=2"]),
            ("c2", &["-OLD_KEY=1"]),
        ]);
        let removed = parse_env_history_patch(&path("app/.env.sample"), &bytes, &keys(&[]));
        assert_eq!(
            removed,
            BTreeMap::from([("OLD_KEY".to_owned(), removed_in("app/.env.sample", "c4"))])
        );
    }

    #[test]
    fn env_template_files_match_by_file_name() {
        let files = live(&[
            ".env.example",
            "api/.env.sample",
            "web/.env.template",
            ".env",
            ".env.local.example",
            "docs/env.example",
        ]);
        let found: Vec<_> = env_template_files(&files)
            .iter()
            .map(|p| p.as_str().to_owned())
            .collect();
        assert_eq!(
            found,
            [".env.example", "api/.env.sample", "web/.env.template"]
        );
    }

    #[test]
    fn named_in_files_matches_whole_words_in_text_files() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::write(root.join("a.ts"), "process.env.OLD_KEY ?? MY_GONE_KEY_V2").unwrap();
        let mut binary = b"\0".to_vec();
        binary.extend_from_slice(b" BINARY_KEY");
        fs::write(root.join("b.bin"), binary).unwrap();
        let removed: BTreeMap<String, RemovedEnvKey> = ["OLD_KEY", "GONE_KEY", "BINARY_KEY"]
            .into_iter()
            .map(|key| (key.to_owned(), removed_in(".env.example", "c1")))
            .collect();
        let files = ["a.ts", "b.bin", "missing.ts"].map(|file| root.join(file));
        assert_eq!(
            named_in_files(&files, |word| removed.contains_key(word)),
            keys(&["OLD_KEY"])
        );
    }

    #[test]
    fn source_changes_keep_modifications_renames_and_deletions() {
        let bytes = log(&[
            (
                "c2",
                &[
                    &["M", "src/lib.rs"],
                    &["A", "src/new.rs"],
                    &["R087", "src/old.ts", "src/new.ts"],
                    &["C100", "a.js", "b.js"],
                    &["D", "web/app.jsx"],
                ],
            ),
            ("c1", &[&["T", "x.rs"], &["M", "y.rs"]]),
        ]);
        let change = |commit: &str, before: &str, after: Option<&str>| SourceChange {
            commit: commit.to_owned(),
            path_in_parent: path(before),
            path_in_commit: after.map(path),
        };
        assert_eq!(
            parse_source_changes(&bytes),
            [
                change("c2", "src/lib.rs", Some("src/lib.rs")),
                change("c2", "src/old.ts", Some("src/new.ts")),
                change("c2", "web/app.jsx", None),
                change("c1", "y.rs", Some("y.rs")),
            ]
        );
    }

    #[test]
    fn parses_real_blame_porcelain_output() {
        let bytes = b"ae8aeefa2fd4b97fe93a49294af6992b879d0931 1 1 1\nauthor a\n\
            author-mail <a@b>\nauthor-time 1796145497\nauthor-tz +0900\ncommitter a\n\
            committer-mail <a@b>\ncommitter-time 1796145497\ncommitter-tz +0900\nsummary one\n\
            boundary\nfilename README.md\n\tone OLD_KEY\n\
            0000000000000000000000000000000000000000 3 3 1\nauthor Not Committed Yet\n\
            author-mail <not.committed.yet>\nauthor-time 1796145497\nauthor-tz +0900\n\
            committer Not Committed Yet\ncommitter-mail <not.committed.yet>\n\
            committer-time 1796145497\ncommitter-tz +0900\n\
            summary Version of README.md from README.md\n\
            previous 2b0f0210692cc3e7808e7fa1df03fbffead5b886 README.md\n\
            filename README.md\n\tthree OLD_KEY dirty\n";
        let blamed = parse_blame_porcelain(bytes);
        assert_eq!(
            blamed,
            BTreeMap::from([
                (1, "ae8aeefa2fd4b97fe93a49294af6992b879d0931".to_owned()),
                (3, "0000000000000000000000000000000000000000".to_owned()),
            ])
        );
        assert!(is_null_commit(&blamed[&3]));
        assert!(!is_null_commit(&blamed[&1]));
    }
}
