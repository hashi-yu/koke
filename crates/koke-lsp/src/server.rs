use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use koke_core::config::{CONFIG_FILE, Config, load_config};
use koke_core::git::ENV_TEMPLATE_NAMES;
use koke_core::manifest::{CARGO_TOML, JUSTFILE_NAMES, MAKEFILE_NAMES, PACKAGE_JSON};
use koke_core::rules::analyze_unsaved_document;
use koke_core::snapshot::{RepositorySnapshot, is_markdown, load_snapshot};
use koke_core::symbols::SourceLanguage;
use koke_core::types::{Diagnostic, HistoryState, RepoPath};
use tokio::sync::Mutex;
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{
    CodeActionKind, CodeActionOptions, CodeActionOrCommand, CodeActionParams,
    CodeActionProviderCapability, CodeActionResponse, DidChangeTextDocumentParams,
    DidChangeWatchedFilesParams, DidChangeWatchedFilesRegistrationOptions,
    DidCloseTextDocumentParams, DidOpenTextDocumentParams, DidSaveTextDocumentParams,
    FileChangeType, FileEvent, FileSystemWatcher, GlobPattern, InitializeParams, InitializeResult,
    InitializedParams, MessageType, Registration, SaveOptions, ServerCapabilities, ServerInfo,
    TextDocumentSyncCapability, TextDocumentSyncKind, TextDocumentSyncOptions,
    TextDocumentSyncSaveOptions, Url, WatchKind,
};
use tower_lsp::{Client, LanguageServer};

use crate::convert::{ranges_overlap, span_to_lsp_range, to_lsp_diagnostic, to_quick_fix};

/// Serves one client. Every handler that reads or changes `workspace` holds it through its
/// reloads and publishing, so updates apply and publish in the order the handlers acquire it.
pub struct Backend {
    client: Client,
    workspace: Mutex<Workspace>,
}

#[derive(Default)]
struct Workspace {
    root: Option<PathBuf>,
    supports_dynamic_watch: bool,
    loaded: Option<LoadedWorkspace>,
    open_docs: BTreeMap<Url, OpenDocument>,
}

struct LoadedWorkspace {
    config: Config,
    snapshot: RepositorySnapshot,
}

impl LoadedWorkspace {
    fn analyze(&self, path: &RepoPath, text: &str) -> Vec<Diagnostic> {
        if self.config.is_document_excluded(path) {
            return Vec::new();
        }
        analyze_unsaved_document(path, text, &self.snapshot, &self.config)
    }
}

struct OpenDocument {
    repo_path: RepoPath,
    version: i32,
    text: String,
    diagnostics: Vec<Diagnostic>,
}

impl OpenDocument {
    fn new(
        repo_path: RepoPath,
        version: i32,
        text: String,
        loaded: Option<&LoadedWorkspace>,
    ) -> Self {
        let mut doc = Self {
            repo_path,
            version,
            text,
            diagnostics: Vec::new(),
        };
        doc.recheck(loaded);
        doc
    }

    fn replace_text(&mut self, version: i32, text: String, loaded: Option<&LoadedWorkspace>) {
        self.version = version;
        self.text = text;
        self.recheck(loaded);
    }

    fn recheck(&mut self, loaded: Option<&LoadedWorkspace>) {
        self.diagnostics = loaded.map_or_else(Vec::new, |loaded| {
            loaded.analyze(&self.repo_path, &self.text)
        });
    }
}

impl Backend {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            workspace: Mutex::new(Workspace::default()),
        }
    }

    async fn reload(&self, workspace: &mut Workspace) {
        let Some(root) = workspace.root.clone() else {
            return;
        };
        let loaded = tokio::task::spawn_blocking(move || {
            let config = load_config(&root, None)?;
            let snapshot = load_snapshot(&root, &config)?;
            Ok::<_, koke_core::LoadError>((config, snapshot))
        })
        .await;
        match loaded {
            Ok(Ok((config, snapshot))) => {
                let was_shallow = workspace
                    .loaded
                    .as_ref()
                    .is_some_and(|old| old.snapshot.history_state == HistoryState::Shallow);
                if snapshot.history_state == HistoryState::Shallow && !was_shallow {
                    self.client
                        .log_message(
                            MessageType::WARNING,
                            "koke: Git history is shallow, so renamed or deleted paths, removed \
                             environment variables, and removed symbols older than the clone \
                             depth are not reported. Fetch full history for complete results.",
                        )
                        .await;
                }
                workspace.loaded = Some(LoadedWorkspace { config, snapshot });
            }
            Ok(Err(error)) => {
                self.client
                    .log_message(MessageType::ERROR, format!("koke: {error}"))
                    .await;
            }
            Err(error) => {
                self.client
                    .log_message(MessageType::ERROR, format!("koke: load failed: {error}"))
                    .await;
            }
        }
    }

    async fn reload_and_publish_all(&self, workspace: &mut Workspace) {
        self.reload(workspace).await;
        for (uri, doc) in &mut workspace.open_docs {
            doc.recheck(workspace.loaded.as_ref());
            self.publish(uri, doc).await;
        }
    }

    async fn publish(&self, uri: &Url, doc: &OpenDocument) {
        let diagnostics = doc
            .diagnostics
            .iter()
            .map(|diag| to_lsp_diagnostic(&doc.text, diag))
            .collect();
        self.client
            .publish_diagnostics(uri.clone(), diagnostics, Some(doc.version))
            .await;
    }
}

/// Watches every file in one glob, since clients disagree on glob syntax beyond `**/*`, and leaves
/// choosing the events that matter to [`should_reload_for_event`].
fn file_watch_registration() -> Registration {
    let watcher = FileSystemWatcher {
        glob_pattern: GlobPattern::String("**/*".to_owned()),
        kind: Some(WatchKind::all()),
    };
    Registration {
        id: "koke-watch".to_owned(),
        method: "workspace/didChangeWatchedFiles".to_owned(),
        register_options: Some(serde_json::json!(
            DidChangeWatchedFilesRegistrationOptions {
                watchers: vec![watcher]
            }
        )),
    }
}

/// Returns whether `event` can change a diagnostic: any file inside `root` but outside `.git` that
/// appears or disappears, since links and paths can name any file, or a change to a file whose
/// contents koke reads.
fn should_reload_for_event(root: &Path, event: &FileEvent) -> bool {
    if is_inside_git_dir(&event.uri) {
        return false;
    }
    let Some(path) = uri_to_repo_path_any(root, &event.uri) else {
        return false;
    };
    if event.typ != FileChangeType::CHANGED {
        return true;
    }
    let name = path.file_name();
    path.as_str() == CONFIG_FILE
        || is_markdown(&path)
        || SourceLanguage::from_path(&path).is_some()
        || [".gitignore", PACKAGE_JSON, CARGO_TOML]
            .into_iter()
            .chain(MAKEFILE_NAMES)
            .chain(JUSTFILE_NAMES)
            .chain(ENV_TEMPLATE_NAMES)
            .any(|known| known == name)
}

fn is_inside_git_dir(uri: &Url) -> bool {
    uri.path_segments()
        .is_some_and(|mut segments| segments.any(|segment| segment == ".git"))
}

/// The first local workspace folder, else the deprecated `rootUri`, canonicalized when possible.
fn workspace_root(params: &InitializeParams) -> Option<PathBuf> {
    #[allow(deprecated)]
    let root_uri = params.root_uri.as_ref();
    let path = params
        .workspace_folders
        .iter()
        .flatten()
        .find_map(|folder| folder.uri.to_file_path().ok())
        .or_else(|| root_uri?.to_file_path().ok())?;
    Some(path.canonicalize().unwrap_or(path))
}

/// Returns the repository path of the Markdown document at `uri` inside the canonical `root`,
/// even when `uri` spells a symlink such as macOS `/var` or names an unsaved file.
#[must_use]
pub fn uri_to_repo_path(root: &Path, uri: &Url) -> Option<RepoPath> {
    uri_to_repo_path_any(root, uri).filter(is_markdown)
}

fn uri_to_repo_path_any(root: &Path, uri: &Url) -> Option<RepoPath> {
    let path = canonicalize_existing_prefix(&uri.to_file_path().ok()?);
    let segments = path
        .strip_prefix(root)
        .ok()?
        .components()
        .map(|component| match component {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    RepoPath::parse(&segments.join("/"))
}

fn canonicalize_existing_prefix(path: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut prefix = path;
    loop {
        if let Ok(canonical) = prefix.canonicalize() {
            return missing
                .iter()
                .rev()
                .fold(canonical, |acc, name| acc.join(name));
        }
        match (prefix.parent(), prefix.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name);
                prefix = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

fn allows_quick_fix(only: Option<&[CodeActionKind]>) -> bool {
    only.is_none_or(|kinds| {
        kinds
            .iter()
            .any(|kind| *kind == CodeActionKind::EMPTY || *kind == CodeActionKind::QUICKFIX)
    })
}

#[tower_lsp::async_trait]
impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        let supports_dynamic_watch = params
            .capabilities
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.did_change_watched_files)
            .and_then(|watch| watch.dynamic_registration)
            == Some(true);
        {
            let mut workspace = self.workspace.lock().await;
            workspace.root = workspace_root(&params);
            workspace.supports_dynamic_watch = supports_dynamic_watch;
        }
        Ok(InitializeResult {
            server_info: Some(ServerInfo {
                name: "koke".to_owned(),
                version: Some(koke_core::version().to_owned()),
            }),
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Options(
                    TextDocumentSyncOptions {
                        open_close: Some(true),
                        change: Some(TextDocumentSyncKind::FULL),
                        save: Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions {
                            include_text: Some(false),
                        })),
                        ..TextDocumentSyncOptions::default()
                    },
                )),
                code_action_provider: Some(CodeActionProviderCapability::Options(
                    CodeActionOptions {
                        code_action_kinds: Some(vec![CodeActionKind::QUICKFIX]),
                        ..CodeActionOptions::default()
                    },
                )),
                ..ServerCapabilities::default()
            },
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        let mut workspace = self.workspace.lock().await;
        if workspace.root.is_none() {
            self.client
                .log_message(
                    MessageType::WARNING,
                    "koke: no file:// workspace folder, so no document is checked",
                )
                .await;
        }
        self.reload_and_publish_all(&mut workspace).await;
        let watch_files = workspace.root.is_some() && workspace.supports_dynamic_watch;
        // The client may send requests before it answers, and their handlers need the lock.
        drop(workspace);
        if watch_files
            && let Err(error) = self
                .client
                .register_capability(vec![file_watch_registration()])
                .await
        {
            self.client
                .log_message(
                    MessageType::WARNING,
                    format!("koke: cannot watch files, so only saves recheck: {error}"),
                )
                .await;
        }
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let document = params.text_document;
        let mut workspace = self.workspace.lock().await;
        let Some(repo_path) = workspace
            .root
            .as_deref()
            .and_then(|root| uri_to_repo_path(root, &document.uri))
        else {
            return;
        };
        if workspace.loaded.is_none() {
            self.reload(&mut workspace).await;
        }
        let doc = OpenDocument::new(
            repo_path,
            document.version,
            document.text,
            workspace.loaded.as_ref(),
        );
        self.publish(&document.uri, &doc).await;
        workspace.open_docs.insert(document.uri, doc);
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let Some(change) = params.content_changes.into_iter().next_back() else {
            return;
        };
        let mut workspace = self.workspace.lock().await;
        let Workspace {
            loaded, open_docs, ..
        } = &mut *workspace;
        let uri = params.text_document.uri;
        let Some(doc) = open_docs.get_mut(&uri) else {
            return;
        };
        if params.text_document.version < doc.version {
            return;
        }
        doc.replace_text(params.text_document.version, change.text, loaded.as_ref());
        self.publish(&uri, doc).await;
    }

    async fn did_save(&self, _: DidSaveTextDocumentParams) {
        self.reload_and_publish_all(&mut *self.workspace.lock().await)
            .await;
    }

    async fn did_change_watched_files(&self, params: DidChangeWatchedFilesParams) {
        let mut workspace = self.workspace.lock().await;
        if workspace.root.as_deref().is_some_and(|root| {
            params
                .changes
                .iter()
                .any(|event| should_reload_for_event(root, event))
        }) {
            self.reload_and_publish_all(&mut workspace).await;
        }
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        let uri = params.text_document.uri;
        let mut workspace = self.workspace.lock().await;
        if workspace.open_docs.remove(&uri).is_some() {
            self.client.publish_diagnostics(uri, Vec::new(), None).await;
        }
    }

    async fn code_action(&self, params: CodeActionParams) -> Result<Option<CodeActionResponse>> {
        let workspace = self.workspace.lock().await;
        let uri = &params.text_document.uri;
        let Some(doc) = workspace.open_docs.get(uri) else {
            return Ok(None);
        };
        if !allows_quick_fix(params.context.only.as_deref()) {
            return Ok(Some(Vec::new()));
        }
        let actions = doc
            .diagnostics
            .iter()
            .filter(|diag| ranges_overlap(params.range, span_to_lsp_range(&doc.text, diag.span)))
            .filter_map(|diag| to_quick_fix(uri, &doc.text, diag))
            .map(CodeActionOrCommand::CodeAction)
            .collect();
        Ok(Some(actions))
    }

    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    fn quickfix_filter(kinds: &[&str]) -> Vec<CodeActionKind> {
        kinds
            .iter()
            .map(|kind| CodeActionKind::from((*kind).to_owned()))
            .collect()
    }

    #[test]
    fn quick_fixes_pass_only_filters_that_admit_quickfix() {
        assert!(allows_quick_fix(None));
        assert!(allows_quick_fix(Some(&quickfix_filter(&["quickfix"]))));
        assert!(allows_quick_fix(Some(&quickfix_filter(&["source", ""]))));
        assert!(!allows_quick_fix(Some(&quickfix_filter(&["source"]))));
        assert!(!allows_quick_fix(Some(&quickfix_filter(&["quickfix.foo"]))));
        assert!(!allows_quick_fix(Some(&[])));
    }

    #[test]
    fn file_watchers_cover_every_file_with_one_glob() {
        assert_eq!(
            file_watch_registration().register_options,
            Some(serde_json::json!({"watchers": [{"globPattern": "**/*", "kind": 7}]}))
        );
    }

    #[test]
    fn watched_events_reload_only_for_files_koke_reads_or_files_that_come_and_go() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let event = |relative: &str, typ: FileChangeType| FileEvent {
            uri: Url::from_file_path(root.join(relative)).unwrap(),
            typ,
        };
        let reloads = |relative: &str, typ: FileChangeType| {
            should_reload_for_event(&root, &event(relative, typ))
        };

        for path in [
            "koke.toml",
            "README.md",
            "TARGET.MD",
            "docs/Guide.Markdown",
            "src/ACTIVE.RS",
            "web/App.TsX",
            "package.json",
            "tools/Makefile",
            ".env.example",
            ".gitignore",
        ] {
            assert!(
                reloads(path, FileChangeType::CHANGED),
                "change to {path} ignored"
            );
        }
        assert!(reloads("assets/logo.png", FileChangeType::CREATED));
        assert!(reloads("assets/logo.png", FileChangeType::DELETED));

        assert!(!reloads("assets/logo.png", FileChangeType::CHANGED));
        assert!(!reloads("sub/koke.toml", FileChangeType::CHANGED));
        for typ in [
            FileChangeType::CREATED,
            FileChangeType::CHANGED,
            FileChangeType::DELETED,
        ] {
            assert!(!reloads(".git/index", typ));
            assert!(!reloads(".git/refs/heads/new.md", typ));
            assert!(!should_reload_for_event(
                &root.join("docs"),
                &event("README.md", typ)
            ));
        }
    }

    #[test]
    fn git_dir_detection_matches_only_the_git_directory() {
        let inside = |path: &str| is_inside_git_dir(&Url::parse(path).unwrap());
        assert!(inside("file:///repo/.git/index.lock"));
        assert!(inside("file:///repo/.git"));
        assert!(inside("file:///repo/vendor/lib/.git/HEAD"));
        assert!(!inside("file:///repo/.gitignore"));
        assert!(!inside("file:///repo/docs/.github/guide.md"));
        assert!(!inside("file:///repo/README.md"));
    }

    #[test]
    fn uri_to_repo_path_accepts_markdown_inside_the_root_only() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir(root.join("docs")).unwrap();
        let uri = |relative: &str| Url::from_file_path(dir.path().join(relative)).unwrap();

        assert_eq!(
            uri_to_repo_path(&root, &uri("docs/Guide.MD")),
            RepoPath::parse("docs/Guide.MD")
        );
        assert_eq!(
            uri_to_repo_path(&root, &uri("new/unsaved.markdown")),
            RepoPath::parse("new/unsaved.markdown")
        );
        assert_eq!(uri_to_repo_path(&root, &uri("src/main.rs")), None);
        assert_eq!(
            uri_to_repo_path(&root.join("docs"), &uri("README.md")),
            None
        );
        let untitled = Url::parse("untitled:Untitled-1").unwrap();
        assert_eq!(uri_to_repo_path(&root, &untitled), None);
    }
}
