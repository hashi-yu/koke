use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

const TIMEOUT: Duration = Duration::from_secs(30);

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

struct Repo {
    dir: TempDir,
}

impl Repo {
    fn new() -> Self {
        let repo = Self {
            dir: TempDir::new().unwrap(),
        };
        repo.git(&["init", "--quiet"]);
        repo
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn write(&self, relative: &str, contents: &str) {
        let path = self.root().join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn git(&self, args: &[&str]) {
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
    }

    fn commit(&self, message: &str) {
        self.git(&["add", "--all"]);
        self.git(&["commit", "--quiet", "--message", message]);
    }

    fn uncanonicalized_uri(&self, relative: &str) -> String {
        format!("file://{}/{relative}", self.root().display())
    }
}

const README: &str =
    "# Demo\n\n日本語 😀 [guide](guide.md)\nRun `src/old.rs` first.\nSee [setup](setup.md).\n";

/// `日本語 😀 ` before the link is three one-unit characters, a space, a two-unit emoji, and a
/// space: 7 UTF-16 units but 16 bytes.
const LINK_UTF16_START: u32 = 7;

fn renamed_repo() -> Repo {
    let repo = Repo::new();
    repo.write("guide.md", "# Guide\n\nHow to use the demo.\n");
    repo.write("src/old.rs", "fn main() {\n    println!(\"demo\");\n}\n");
    repo.write("README.md", "# Demo\n");
    repo.commit("initial");
    repo.git(&["mv", "guide.md", "manual.md"]);
    repo.git(&["mv", "src/old.rs", "src/new.rs"]);
    repo.commit("rename");
    repo.write("README.md", README);
    repo.write("docs/other.md", "[home](../README.md) [gone](missing.md)\n");
    repo.commit("docs");
    repo
}

struct Lsp {
    child: Child,
    stdin: ChildStdin,
    incoming: Receiver<Value>,
    backlog: VecDeque<Value>,
    next_id: i64,
}

impl Lsp {
    fn spawn() -> Self {
        let mut child = hermetic(Command::new(env!("CARGO_BIN_EXE_koke")))
            .arg("lsp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let (sender, incoming) = mpsc::channel();
        thread::spawn(move || {
            while let Some(message) = read_message(&mut stdout) {
                if sender.send(message).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin,
            incoming,
            backlog: VecDeque::new(),
            next_id: 1,
        }
    }

    fn start(root: &Path) -> (Self, Value) {
        Self::start_with_capabilities(root, &json!({}))
    }

    fn start_with_capabilities(root: &Path, capabilities: &Value) -> (Self, Value) {
        let mut lsp = Self::spawn();
        let uri = format!("file://{}", root.display());
        let result = lsp.request(
            "initialize",
            json!({
                "processId": null,
                "capabilities": capabilities,
                "workspaceFolders": [{"uri": uri, "name": "repo"}],
            }),
        );
        lsp.notify("initialized", json!({}));
        (lsp, result)
    }

    fn send(&mut self, message: &Value) {
        let body = message.to_string();
        write!(self.stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        self.stdin.flush().unwrap();
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(&message(None, method, params));
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&message(Some(id), method, params));
        let mut skipped = Vec::new();
        loop {
            let message = self.recv();
            if message["id"] == id && message.get("method").is_none() {
                assert_eq!(message.get("error"), None, "{method} failed");
                self.backlog.extend(skipped);
                return message["result"].clone();
            }
            skipped.push(message);
        }
    }

    fn recv(&mut self) -> Value {
        if let Some(message) = self.backlog.pop_front() {
            return message;
        }
        self.incoming
            .recv_timeout(TIMEOUT)
            .expect("koke lsp sent nothing within the timeout")
    }

    /// Returns the next message that `wanted` accepts, keeping the others in the backlog.
    fn next_matching(&mut self, wanted: impl Fn(&Value) -> bool) -> Value {
        let mut skipped = Vec::new();
        loop {
            let message = self.recv();
            if wanted(&message) {
                for message in skipped.into_iter().rev() {
                    self.backlog.push_front(message);
                }
                return message;
            }
            skipped.push(message);
        }
    }

    fn diagnostics(&mut self, uri: &str) -> (Value, Value) {
        let message = self.next_matching(|message| {
            message["method"] == "textDocument/publishDiagnostics"
                && message["params"]["uri"] == uri
        });
        let params = &message["params"];
        (params["diagnostics"].clone(), params["version"].clone())
    }

    /// Waits for the server to send a `method` request and answers it with a null result.
    fn answer_server_request(&mut self, method: &str) -> Value {
        let request = self
            .next_matching(|message| message["method"] == method && message.get("id").is_some());
        self.send(&json!({"jsonrpc": "2.0", "id": request["id"], "result": null}));
        request["params"].clone()
    }

    fn open(&mut self, uri: &str, version: i64, text: &str) {
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument": {
                "uri": uri, "languageId": "markdown", "version": version, "text": text,
            }}),
        );
    }

    fn change(&mut self, uri: &str, version: i64, text: &str) {
        self.notify(
            "textDocument/didChange",
            json!({
                "textDocument": {"uri": uri, "version": version},
                "contentChanges": [{"text": text}],
            }),
        );
    }

    fn save(&mut self, uri: &str) {
        self.notify(
            "textDocument/didSave",
            json!({"textDocument": {"uri": uri}}),
        );
    }

    fn code_actions(
        &mut self,
        uri: &str,
        start: (u32, u32),
        end: (u32, u32),
        only: Option<&[&str]>,
    ) -> Value {
        let params = code_action_params(uri, start, end, only);
        self.request("textDocument/codeAction", params)
    }

    fn shutdown_leaving_stdin_open(mut self) -> ExitStatus {
        assert_eq!(self.request("shutdown", Value::Null), Value::Null);
        self.exit_leaving_stdin_open()
    }

    fn exit_leaving_stdin_open(mut self) -> ExitStatus {
        self.notify("exit", Value::Null);
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "koke lsp did not exit");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Lsp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn message(id: Option<i64>, method: &str, params: Value) -> Value {
    let mut message = json!({"jsonrpc": "2.0", "method": method});
    if let Some(id) = id {
        message["id"] = json!(id);
    }
    if !params.is_null() {
        message["params"] = params;
    }
    message
}

fn read_message(reader: &mut impl BufRead) -> Option<Value> {
    let mut length = None;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).ok()? == 0 {
            return None;
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some(value) = header.strip_prefix("Content-Length: ") {
            length = Some(value.parse().unwrap());
        }
    }
    let mut body = vec![0; length?];
    reader.read_exact(&mut body).ok()?;
    Some(serde_json::from_slice(&body).unwrap())
}

fn code_action_params(
    uri: &str,
    start: (u32, u32),
    end: (u32, u32),
    only: Option<&[&str]>,
) -> Value {
    let mut context = json!({"diagnostics": []});
    if let Some(only) = only {
        context["only"] = json!(only);
    }
    json!({
        "textDocument": {"uri": uri},
        "range": range(start, end),
        "context": context,
    })
}

fn range(start: (u32, u32), end: (u32, u32)) -> Value {
    json!({
        "start": {"line": start.0, "character": start.1},
        "end": {"line": end.0, "character": end.1},
    })
}

fn diagnostic(code: &str, message: &str, start: (u32, u32), end: (u32, u32)) -> Value {
    json!({
        "range": range(start, end),
        "severity": 1,
        "code": code,
        "source": "koke",
        "message": message,
    })
}

fn guide_renamed() -> Value {
    diagnostic(
        "broken-link",
        "link target `guide.md` was renamed to `manual.md`",
        (2, LINK_UTF16_START),
        (2, 24),
    )
}

fn old_rs_renamed() -> Value {
    diagnostic(
        "stale-path",
        "path `src/old.rs` was renamed to `src/new.rs`",
        (3, 4),
        (3, 16),
    )
}

fn setup_missing() -> Value {
    diagnostic(
        "broken-link",
        "link target `setup.md` does not exist",
        (4, 4),
        (4, 21),
    )
}

fn quick_fix(uri: &str, diagnostic: &Value, edit: ((u32, u32), (u32, u32)), text: &str) -> Value {
    json!({
        "title": format!("Replace with `{text}`"),
        "kind": "quickfix",
        "diagnostics": [diagnostic],
        "edit": {"changes": {uri: [{"range": range(edit.0, edit.1), "newText": text}]}},
        "isPreferred": true,
    })
}

#[test]
fn handshake_advertises_capabilities_and_server_info() {
    let repo = renamed_repo();
    let (_lsp, result) = Lsp::start(repo.root());
    assert_eq!(
        result,
        json!({
            "capabilities": {
                "textDocumentSync": {
                    "openClose": true,
                    "change": 1,
                    "save": {"includeText": false},
                },
                "codeActionProvider": {"codeActionKinds": ["quickfix"]},
            },
            "serverInfo": {"name": "koke", "version": env!("CARGO_PKG_VERSION")},
        })
    );
}

#[test]
fn did_open_publishes_diagnostics_with_utf16_ranges() {
    let repo = renamed_repo();
    let (mut lsp, _) = Lsp::start(repo.root());
    let uri = repo.uncanonicalized_uri("README.md");

    lsp.open(&uri, 1, README);

    assert_eq!(
        lsp.diagnostics(&uri),
        (
            json!([guide_renamed(), old_rs_renamed(), setup_missing()]),
            json!(1)
        )
    );
}

#[test]
fn code_action_offers_quick_fixes_for_fixable_diagnostics_in_range() {
    let repo = renamed_repo();
    let (mut lsp, _) = Lsp::start(repo.root());
    let uri = repo.uncanonicalized_uri("README.md");
    lsp.open(&uri, 1, README);
    lsp.diagnostics(&uri);
    let guide_fix = quick_fix(&uri, &guide_renamed(), ((2, 15), (2, 23)), "manual.md");
    let old_rs_fix = quick_fix(&uri, &old_rs_renamed(), ((3, 5), (3, 15)), "src/new.rs");

    let mut actions = |start, end, only| lsp.code_actions(&uri, start, end, only);

    assert_eq!(actions((2, 10), (2, 10), None), json!([guide_fix]));
    assert_eq!(actions((2, 24), (2, 24), None), json!([guide_fix]));
    assert_eq!(actions((3, 4), (3, 4), None), json!([old_rs_fix]));
    assert_eq!(
        actions((2, 0), (3, 6), None),
        json!([guide_fix, old_rs_fix])
    );
    assert_eq!(
        actions((2, 10), (2, 10), Some(&["quickfix"])),
        json!([guide_fix])
    );
    // Elsewhere on the line, on a diagnostic without a fix, and with a filter that excludes
    // Quick Fixes.
    assert_eq!(actions((2, 3), (2, 3), None), json!([]));
    assert_eq!(actions((4, 8), (4, 8), None), json!([]));
    assert_eq!(actions((2, 10), (2, 10), Some(&["source"])), json!([]));
    assert_eq!(
        actions((2, 10), (2, 10), Some(&["refactor", "source.fixAll"])),
        json!([])
    );
}

#[test]
fn did_change_rechecks_unsaved_text_without_touching_disk() {
    let repo = renamed_repo();
    let (mut lsp, _) = Lsp::start(repo.root());
    let uri = repo.uncanonicalized_uri("README.md");
    lsp.open(&uri, 1, README);
    lsp.diagnostics(&uri);

    let fixed = README
        .replace("(guide.md)", "(manual.md)")
        .replace("src/old.rs", "src/new.rs");
    lsp.change(&uri, 2, &fixed);
    assert_eq!(lsp.diagnostics(&uri), (json!([setup_missing()]), json!(2)));
    // Quick Fixes address the latest text: the fixed link has none.
    assert_eq!(lsp.code_actions(&uri, (2, 18), (2, 18), None), json!([]));

    // Headings that exist only in the buffer count as anchor targets.
    let extended = format!("{fixed}\n## Usage\n\n[usage](#usage) [nope](#nope)\n");
    lsp.change(&uri, 3, &extended);
    let (diagnostics, version) = lsp.diagnostics(&uri);
    assert_eq!(version, json!(3));
    assert_eq!(
        diagnostics,
        json!([
            setup_missing(),
            diagnostic(
                "broken-link",
                "heading `#nope` does not exist in `README.md`",
                (8, 16),
                (8, 29),
            ),
        ])
    );

    assert_eq!(
        fs::read_to_string(repo.root().join("README.md")).unwrap(),
        README
    );
}

const REMOVALS_README: &str = "# Demo\n\nSet `OLD_API_KEY` first.\nCall `load_snapshot()`.\n";

/// A repository whose README predates removing `OLD_API_KEY` from `.env.example` and
/// `load_snapshot` from `src/lib.rs`.
fn removals_repo() -> Repo {
    let repo = Repo::new();
    repo.write(".env.example", "OLD_API_KEY=\nPORT_NUMBER=\n");
    repo.write(
        "src/lib.rs",
        "pub fn load_snapshot() {}\n\npub fn keep_going() {}\n",
    );
    repo.write("README.md", REMOVALS_README);
    repo.commit("initial");
    repo.write(".env.example", "PORT_NUMBER=\n");
    repo.write("src/lib.rs", "pub fn keep_going() {}\n");
    repo.commit("remove");
    repo
}

#[test]
fn unsaved_lines_inserted_above_keep_stale_env_and_stale_symbol_diagnostics() {
    let repo = removals_repo();
    let (mut lsp, _) = Lsp::start(repo.root());
    let uri = repo.uncanonicalized_uri("README.md");
    let stale = |line| {
        json!([
            diagnostic(
                "stale-env",
                "environment variable `OLD_API_KEY` was removed from `.env.example`",
                (line, 4),
                (line, 17),
            ),
            diagnostic(
                "stale-symbol",
                "symbol `load_snapshot` was removed from `src/lib.rs`",
                (line + 1, 5),
                (line + 1, 22),
            ),
        ])
    };

    lsp.open(&uri, 1, REMOVALS_README);
    assert_eq!(lsp.diagnostics(&uri), (stale(2), json!(1)));

    lsp.change(&uri, 2, &format!("\n\n{REMOVALS_README}"));
    assert_eq!(lsp.diagnostics(&uri), (stale(4), json!(2)));
}

#[test]
fn did_save_reloads_the_repository_for_every_open_document() {
    let repo = renamed_repo();
    let (mut lsp, _) = Lsp::start(repo.root());
    let readme = repo.uncanonicalized_uri("README.md");
    let other = repo.uncanonicalized_uri("docs/other.md");
    lsp.open(&readme, 1, README);
    lsp.open(
        &other,
        7,
        &fs::read_to_string(repo.root().join("docs/other.md")).unwrap(),
    );
    lsp.diagnostics(&readme);
    let (diagnostics, _) = lsp.diagnostics(&other);
    assert_eq!(
        diagnostics,
        json!([diagnostic(
            "broken-link",
            "link target `docs/missing.md` does not exist",
            (0, 21),
            (0, 39),
        )])
    );

    repo.write("setup.md", "# Setup\n");
    repo.write("docs/missing.md", "# Found\n");
    repo.write("koke.toml", "[rules]\nstale-path = false\n");
    lsp.save(&readme);

    assert_eq!(
        lsp.diagnostics(&readme),
        (json!([guide_renamed()]), json!(1))
    );
    assert_eq!(lsp.diagnostics(&other), (json!([]), json!(7)));
}

#[test]
fn registered_file_watchers_recheck_open_documents() {
    let repo = renamed_repo();
    let capabilities =
        json!({"workspace": {"didChangeWatchedFiles": {"dynamicRegistration": true}}});
    let (mut lsp, _) = Lsp::start_with_capabilities(repo.root(), &capabilities);

    let params = lsp.answer_server_request("client/registerCapability");
    let registrations = params["registrations"].as_array().unwrap();
    assert_eq!(registrations.len(), 1);
    assert_eq!(
        registrations[0]["method"],
        "workspace/didChangeWatchedFiles"
    );
    let watchers = registrations[0]["registerOptions"]["watchers"]
        .as_array()
        .unwrap();
    let create_change_delete = 7;
    let create_delete = 5;
    for expected in [
        json!({"globPattern": "koke.toml", "kind": create_change_delete}),
        json!({"globPattern": "**/*.md", "kind": create_change_delete}),
        json!({"globPattern": "**/*.markdown", "kind": create_change_delete}),
        json!({"globPattern": "**/package.json", "kind": create_change_delete}),
        json!({"globPattern": "**/Makefile", "kind": create_change_delete}),
        json!({"globPattern": "**/.env.example", "kind": create_change_delete}),
        json!({"globPattern": "**/*.rs", "kind": create_change_delete}),
        json!({"globPattern": "**/*", "kind": create_delete}),
    ] {
        assert!(
            watchers.contains(&expected),
            "{expected} not in {watchers:?}"
        );
    }

    let uri = repo.uncanonicalized_uri("README.md");
    lsp.open(&uri, 1, README);
    assert_eq!(lsp.diagnostics(&uri).0.as_array().unwrap().len(), 3);

    repo.write("setup.md", "# Setup\n");
    lsp.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes": [{"uri": repo.uncanonicalized_uri("setup.md"), "type": 1}]}),
    );
    assert_eq!(
        lsp.diagnostics(&uri),
        (json!([guide_renamed(), old_rs_renamed()]), json!(1))
    );
}

#[test]
fn did_close_publishes_empty_diagnostics() {
    let repo = renamed_repo();
    let (mut lsp, _) = Lsp::start(repo.root());
    let uri = repo.uncanonicalized_uri("README.md");
    lsp.open(&uri, 1, README);
    lsp.diagnostics(&uri);

    lsp.notify(
        "textDocument/didClose",
        json!({"textDocument": {"uri": uri}}),
    );

    assert_eq!(lsp.diagnostics(&uri), (json!([]), Value::Null));
    assert_eq!(lsp.code_actions(&uri, (2, 10), (2, 10), None), Value::Null);
}

#[test]
fn non_markdown_and_out_of_workspace_documents_are_ignored() {
    let repo = renamed_repo();
    let outside = TempDir::new().unwrap();
    fs::write(outside.path().join("notes.md"), "[x](missing.md)\n").unwrap();
    let (mut lsp, _) = Lsp::start(repo.root());
    let source = repo.uncanonicalized_uri("src/new.rs");
    let notes = format!("file://{}/notes.md", outside.path().display());

    let uri = repo.uncanonicalized_uri("README.md");

    lsp.open(&source, 1, "// [x](missing.md)\n");
    lsp.open(&notes, 1, "[x](missing.md)\n");
    lsp.open("untitled:Untitled-1", 1, "[x](missing.md)\n");
    lsp.open(&uri, 1, README);

    let first_published = loop {
        let message = lsp.recv();
        if message["method"] == "textDocument/publishDiagnostics" {
            break message;
        }
    };
    assert_eq!(first_published["params"]["uri"], uri);
    assert_eq!(
        first_published["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(lsp.code_actions(&notes, (0, 5), (0, 5), None), Value::Null);
}

#[test]
fn shutdown_and_exit_end_the_process_with_code_0() {
    let repo = renamed_repo();
    let (lsp, _) = Lsp::start(repo.root());
    assert_eq!(lsp.shutdown_leaving_stdin_open().code(), Some(0));
}

#[test]
fn exit_without_shutdown_ends_the_process_with_code_1() {
    let repo = renamed_repo();
    let (lsp, _) = Lsp::start(repo.root());
    assert_eq!(lsp.exit_leaving_stdin_open().code(), Some(1));
}
