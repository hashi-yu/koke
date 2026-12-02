# koke

High-precision Markdown documentation rot checker — CLI + LSP.

`koke` (苔 — moss) detects stale file paths, broken links and heading anchors, outdated commands, and removed environment variables across `README.md`, `docs/`, `AGENTS.md`, `CLAUDE.md`, `SKILL.md`, and other repository documentation.

## Design Principles

- **Zero false positives first**: Cross-reference live files, manifests, and Git history (deleted/renamed paths) so placeholder examples like `path/to/file.ts` are never falsely flagged.
- **Multi-language & lightweight**: Works across polyglot repositories without invoking heavy language compilers.
- **One core, two front ends**: The analysis engine (`koke-core`) is decoupled from I/O, so the CLI (`koke-cli`) and the Language Server (`koke-lsp`) report the same diagnostics.

## Usage

```bash
koke check [PATH] [--format human|json|sarif] [--config <FILE>] [--fix]
```

`koke check` checks every Markdown file under `PATH` (default `.`) with these rules:

- `broken-link`: relative links, images, and `#heading` anchors whose target is missing. When Git history shows that a target was renamed or deleted, the report names the commit and, for renames, the replacement path.
- `stale-path`: file paths in inline code, such as `` `src/old.rs:42` ``, that Git history shows were renamed or deleted. Rename fixes keep the original spelling and line reference. A path with no rename or deletion history is never reported, so placeholders like `path/to/file.ts` are ignored. Bare file names (`requirements.txt`) and paths in hidden directories (`.cargo/config`) usually name a kind of file, so they are checked only when written as `./name` or `/name`.
- `stale-command`: commands in shell code blocks and inline code that run a script, target, recipe, or binary the repository does not define: `npm`, `pnpm`, `yarn`, or `bun run <script>`, `make <target>`, `just <recipe>`, and `cargo run --bin <name>`. A name counts as defined when any manifest of its kind in the repository defines it. In a block with `$ ` prompts, only prompted lines are commands, and a `cd` ends the block. A command is skipped when it may run elsewhere or resolve the name another way: an option such as `-C` or `--filter`, a placeholder such as `<script>` or `TARGET`, any Makefile with `include` or justfile with `import` in the repository, a nearer manifest of the same kind, or an example manifest shown in the same document. Prompt-less `console` blocks (output), Markdown under `fixtures/` or `testdata/`, a runner's own repository (such as Bun's for `bun run`), and `yarn run` or `bun run` names that may be dependency binaries are skipped too.
- `stale-env`: environment variables in inline code and code blocks, such as `` `$OLD_API_KEY` ``, that Git history shows were removed from a `.env.example`, `.env.sample`, or `.env.template` file. A key is reported only when a commit removed it, no live template still defines it, even as a commented-out `# KEY=` line, and no file other than Markdown still names it, so a variable that code still reads is never reported. The line that names it must also be older than the removal: `git blame` must date it to a commit before the removing one, so a migration note written with or after the removal is not reported. Editing a value or commenting a key out is not a removal. Names without such history, such as `PATH` or `NODE_ENV`, are never reported, and neither are single words like `PORT`. `diff` and `patch` blocks and Markdown under `fixtures/` or `testdata/` are skipped.
- `stale-symbol`: code symbols in inline code, such as `` `load_snapshot()` ``, `` `OldStruct::build_report` ``, or `` `UserService.createUser` ``, whose definition Git history shows was removed from a Rust, TypeScript, or JavaScript file. Only compound ASCII names of five or more characters are checked, such as `load_snapshot`, `parseConfig`, or `TextEdit`. Single words like `Config`, all-caps names like `MAX_SIZE`, paths, placeholders, and malformed text such as `example-key.load_snapshot()` are never checked, and neither is `name.ext` without `()` when `ext` has no `_` and one letter case, which reads as a file name such as `report_snapshot.pdf`. A qualified reference counts only for its owner: `OtherClient.fetchData()` is not reported when `ActualClient` loses `fetchData`. Paths of three or more segments are checked only when they start with `crate`, `self`, or `super`, so `tokio::task::spawn_blocking()` is never reported. A symbol is reported only when no file other than Markdown still contains its name, counting every file Git tracks even outside the checked directory or under `.gitignore`, so a symbol that code still uses, defines elsewhere, or imports from a dependency is never reported. Tree-sitter must also find its definition (a function, method, type, constant, module, macro, or top-level `const`/`let`/`var`) in a source file before a commit and not after it, among the newest 20 non-merge commits that change how often the name occurs. Removing a comment, a string, a call site, or a local variable is not a removal. As with `stale-env`, `git blame` must date the line that names it before the removal. Fenced code blocks and Markdown under `fixtures/` or `testdata/` are skipped.

Exit codes: `0` no problems, `1` problems found, `2` usage, configuration, or I/O error.

`--format sarif` prints a [SARIF 2.1.0](https://docs.oasis-open.org/sarif/sarif/v2.1.0/sarif-v2.1.0.html) log for GitHub Code Scanning and other SARIF tools. Columns count Unicode code points, and file URIs are relative to `PATH`. The shallow-clone warning appears in `runs[0].invocations[0].toolExecutionNotifications` instead of on stderr. With `--fix`, the log lists only the problems that remain.

`--fix` rewrites in place the links and paths whose target Git history shows was renamed and that have a safe automatic fix, then reports the problems that remain. Renamed links and paths without one stay reported, such as a link written with escapes like `old\_guide.md` or an inline code span that koke cannot edit in place safely. The exit code reflects those remaining problems. Before writing, koke validates every edit in memory and checks that each file it would rewrite still matches what it read. If any check fails, no file is written. Each modified file is replaced atomically and keeps its permissions. A second run changes nothing. With `--format json`, the report gains a `fixes` field with `applied_edits` and `modified_files`.

Silence the next line with `<!-- koke-ignore-next-line -->`, or only some rules with `<!-- koke-ignore-next-line broken-link stale-path -->`. A comment directly above a code block's opening fence silences the whole block.

In a shallow clone, koke warns that rename and deletion evidence may be incomplete, and `stale-path`, `stale-env`, and `stale-symbol` cannot see paths, variables, or symbols removed before the clone depth. Fetch full history (`fetch-depth: 0` in `actions/checkout`) in CI.

### Configuration

`koke check` reads `koke.toml` from `PATH` when it exists, or the file given with `--config`. Unknown keys are errors.

```toml
# Markdown files to skip. They still count as link targets.
exclude = ["docs/archive/**"]

# Every rule runs unless set to false.
[rules]
broken-link = true
stale-path = true
stale-command = true
stale-env = true
stale-symbol = true

[stale-path]
# Files where stale-path is off. These are the defaults; `exclude = []` checks every file.
exclude = ["CHANGELOG*.md", "CHANGES.md", "HISTORY.md", "RELEASE_NOTES.md"]

[stale-command]
# Files where stale-command is off, with the same defaults.
exclude = ["CHANGELOG*.md", "CHANGES.md", "HISTORY.md", "RELEASE_NOTES.md"]

[stale-env]
# Files where stale-env is off, with the same defaults.
exclude = ["CHANGELOG*.md", "CHANGES.md", "HISTORY.md", "RELEASE_NOTES.md"]

[stale-symbol]
exclude = ["CHANGELOG*.md", "CHANGES.md", "HISTORY.md", "RELEASE_NOTES.md"]
```

Patterns follow `.gitignore` conventions and ignore case. A pattern without a `/` (other than a trailing one) matches a name at any depth, so `CHANGELOG.md` also matches `crates/core/CHANGELOG.md`. A pattern that matches a directory matches every path below it.

## Editor Integration (LSP)

`koke lsp` runs a Language Server over stdin and stdout. koke ships no editor extension: configure an editor that can start any language server command to run `koke lsp` for Markdown files.

- Opening or editing a Markdown file checks the unsaved text and publishes diagnostics for it.
- Saving a Markdown file rereads `koke.toml`, the repository's files, and Git history, then re-checks every open Markdown file.
- When the editor supports dynamic file watching, as Neovim 0.11 and VS Code do, a change to `koke.toml`, Markdown, manifests, env templates, or source files, or a created or deleted file, does the same without a save. A Git commit alone changes only `.git/`, so it shows up after the next save or file change. Without file watching, other repository changes, such as a renamed heading in another file, show up after the next save.
- Each diagnostic with a safe fix, such as a link or path whose target was renamed, offers a preferred Quick Fix that replaces it with the new path.

The server treats the editor's first local workspace folder, or its `rootUri` when it sends no folder, as the repository root and applies its `koke.toml`. It ignores files outside that folder. Diagnostic ranges count UTF-16 code units, as the protocol requires.

Neovim 0.11 or later, in `init.lua`:

```lua
vim.lsp.config('koke', {
  cmd = { 'koke', 'lsp' },
  filetypes = { 'markdown' },
  root_markers = { 'koke.toml', '.git' },
})
vim.lsp.enable('koke')
```

Helix, in `languages.toml`:

```toml
[language-server.koke]
command = "koke"
args = ["lsp"]

[[language]]
name = "markdown"
language-servers = ["marksman", "koke"]
```

Zed's documentation describes adding a new language server only through a Zed extension, and koke does not ship one yet.

## Workspace Layout

- `crates/koke-core` — Pure analysis engine, repository indexers, rules, and diagnostics
- `crates/koke-cli` — Command-line interface (`koke`)
- `crates/koke-lsp` — Language Server (`koke lsp`)

## Development

```bash
cargo check
cargo test
```

To audit precision on real repositories, run `scripts/verify-corpus.sh REPO...`. It builds `koke`, checks each repository, and prints a summary table plus every `stale-path`, `stale-command`, `stale-env`, `stale-symbol`, and `broken-link` finding with its source line.
