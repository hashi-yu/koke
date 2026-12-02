//! The LSP backend: workspace state and request handlers.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use koke_core::config::{Config, load_config};
use koke_core::markdown::parse_markdown;
use koke_core::rules::analyze_document;
use koke_core::snapshot::{RepositorySnapshot, is_markdown, load_snapshot};
use koke_core::types::{Diagnostic, HistoryState, RepoPath};
use tokio::sync::Mutex;
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::{
    CodeActionKind, CodeActionOptions, CodeActionOrCommand, CodeActionParams,
    CodeActionProviderCapability, CodeActionResponse, DidChangeTextDocumentParams,
    DidChangeWatchedFilesParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
    DidSaveTextDocumentParams, InitializeParams, InitializeResult, InitializedParams, MessageType,
    SaveOptions, ServerCapabilities, ServerInfo, TextDocumentSyncCapability, TextDocumentSyncKind,
    TextDocumentSyncOptions, TextDocumentSyncSaveOptions, Url,
};
use tower_lsp::{Client, LanguageServer};

use crate::convert::{ranges_overlap, span_to_lsp_range, to_lsp_diagnostic, to_quick_fix};

/// Serves one client. Every handler holds `workspace` for its whole run, including reloads and
/// publishing, so updates apply and publish in the order the handlers acquire it.
pub struct Backend {
    client: Client,
    workspace: Mutex<Workspace>,
}

#[derive(Default)]
struct Workspace {
    /// Canonicalized when possible. `None` when the client named no `file://` workspace, in which
    /// case every document is ignored.
    root: Option<PathBuf>,
    config: Config,
    /// The last successful load. A failed reload keeps it.
    snapshot: Option<RepositorySnapshot>,
    /// Markdown documents inside `root`, keyed by the URI the client sent.
    open_docs: BTreeMap<Url, OpenDocument>,
}

struct OpenDocument {
    repo_path: RepoPath,
    version: i32,
    text: String,
    /// Computed from `text`, whose byte offsets their spans address.
    diagnostics: Vec<Diagnostic>,
}

impl Backend {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            workspace: Mutex::new(Workspace::default()),
        }
    }

    /// Loads config and snapshot from disk off the async workers, logging failures to the client.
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
                    .snapshot
                    .as_ref()
                    .is_some_and(|old| old.history_state == HistoryState::Shallow);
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
                workspace.config = config;
                workspace.snapshot = Some(snapshot);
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

    /// Reloads from disk, then re-checks and publishes every open document's current text.
    async fn reload_and_publish_all(&self) {
        let mut workspace = self.workspace.lock().await;
        self.reload(&mut workspace).await;
        let Workspace {
            config,
            snapshot,
            open_docs,
            ..
        } = &mut *workspace;
        for (uri, doc) in open_docs.iter_mut() {
            doc.diagnostics = analyze(config, snapshot.as_ref(), &doc.repo_path, &doc.text);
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

/// Checks `text` as the document at `path`. Empty until a snapshot loads, and for documents the
/// config excludes.
fn analyze(
    config: &Config,
    snapshot: Option<&RepositorySnapshot>,
    path: &RepoPath,
    text: &str,
) -> Vec<Diagnostic> {
    match snapshot {
        Some(snapshot) if !config.is_document_excluded(path) => {
            analyze_document(&parse_markdown(path.clone(), text), snapshot, config)
        }
        _ => Vec::new(),
    }
}

/// Returns the first `file://` workspace folder, else the deprecated `rootUri`.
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

/// Returns the repository path of the Markdown document at `uri` when it lies inside `root`.
///
/// The longest existing prefix of the path is canonicalized so symlinked spellings (such as
/// macOS `/var` for `/private/var`) match a canonicalized `root`, even for unsaved new files.
#[must_use]
pub fn uri_to_repo_path(root: &Path, uri: &Url) -> Option<RepoPath> {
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
    RepoPath::parse(&segments.join("/")).filter(is_markdown)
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

/// Returns whether a `context.only` filter admits Quick Fixes: no filter, the empty kind, or
/// `quickfix` itself.
fn allows_quick_fix(only: Option<&[CodeActionKind]>) -> bool {
    only.is_none_or(|kinds| {
        kinds
            .iter()
            .any(|kind| kind.as_str().is_empty() || *kind == CodeActionKind::QUICKFIX)
    })
}

#[tower_lsp::async_trait]
impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        self.workspace.lock().await.root = workspace_root(&params);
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
        if self.workspace.lock().await.root.is_none() {
            self.client
                .log_message(
                    MessageType::WARNING,
                    "koke: no file:// workspace folder, so no document is checked",
                )
                .await;
        }
        self.reload_and_publish_all().await;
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
        if workspace.snapshot.is_none() {
            self.reload(&mut workspace).await;
        }
        let doc = OpenDocument {
            diagnostics: analyze(
                &workspace.config,
                workspace.snapshot.as_ref(),
                &repo_path,
                &document.text,
            ),
            repo_path,
            version: document.version,
            text: document.text,
        };
        self.publish(&document.uri, &doc).await;
        workspace.open_docs.insert(document.uri, doc);
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let Some(change) = params.content_changes.into_iter().next_back() else {
            return;
        };
        let mut workspace = self.workspace.lock().await;
        let Workspace {
            config,
            snapshot,
            open_docs,
            ..
        } = &mut *workspace;
        let uri = params.text_document.uri;
        let Some(doc) = open_docs.get_mut(&uri) else {
            return;
        };
        if params.text_document.version < doc.version {
            return;
        }
        doc.version = params.text_document.version;
        doc.text = change.text;
        doc.diagnostics = analyze(config, snapshot.as_ref(), &doc.repo_path, &doc.text);
        self.publish(&uri, doc).await;
    }

    async fn did_save(&self, _: DidSaveTextDocumentParams) {
        self.reload_and_publish_all().await;
    }

    async fn did_change_watched_files(&self, _: DidChangeWatchedFilesParams) {
        self.reload_and_publish_all().await;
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
    fn uri_to_repo_path_accepts_markdown_inside_the_root_only() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir(root.join("docs")).unwrap();
        // The URI spells the uncanonicalized temp path, as an editor might.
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
