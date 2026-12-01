# koke

High-precision Markdown documentation rot checker — CLI + LSP.

`koke` (苔 — moss) detects stale file paths, broken links and heading anchors, outdated commands, and removed environment variables across `README.md`, `docs/`, `AGENTS.md`, `CLAUDE.md`, `SKILL.md`, and other repository documentation.

## Design Principles

- **Zero false positives first**: Cross-reference live files, manifests, and Git history (deleted/renamed paths) so placeholder examples like `path/to/file.ts` are never falsely flagged.
- **Multi-language & lightweight**: Works across polyglot repositories without invoking heavy language compilers.
- **LSP-ready core**: Analysis engine (`koke-core`) is decoupled from CLI I/O (`koke-cli`) to power future Language Server integration (`koke-lsp`).

## Usage

```bash
koke check [PATH] [--format human|json] [--config <FILE>]
```

`koke check` checks every Markdown file under `PATH` (default `.`) with these rules:

- `broken-link`: relative links, images, and `#heading` anchors whose target is missing. When Git history shows that a target was renamed or deleted, the report names the commit and, for renames, the replacement path.
- `stale-path`: file paths in inline code, such as `` `src/old.rs:42` ``, that Git history shows were renamed or deleted. Rename fixes keep the original spelling and line reference. A path with no rename or deletion history is never reported, so placeholders like `path/to/file.ts` are ignored. Bare file names (`requirements.txt`) and paths in hidden directories (`.cargo/config`) usually name a kind of file, so they are checked only when written as `./name` or `/name`.

Exit codes: `0` no problems, `1` problems found, `2` usage, configuration, or I/O error.

Silence the next line with `<!-- koke-ignore-next-line -->`, or only some rules with `<!-- koke-ignore-next-line broken-link stale-path -->`.

In a shallow clone, koke warns that rename and deletion evidence may be incomplete, and `stale-path` cannot see paths removed before the clone depth. Fetch full history (`fetch-depth: 0` in `actions/checkout`) in CI.

### Configuration

`koke check` reads `koke.toml` from `PATH` when it exists, or the file given with `--config`. Unknown keys are errors.

```toml
# Markdown files to skip. They still count as link targets.
exclude = ["docs/archive/**"]

# Every rule runs unless set to false.
[rules]
broken-link = true
stale-path = true

[stale-path]
# Files where stale-path is off. These are the defaults; `exclude = []` checks every file.
exclude = ["CHANGELOG.md", "CHANGES.md", "HISTORY.md", "RELEASE_NOTES.md"]
```

Patterns follow `.gitignore` conventions and ignore case. A pattern without a `/` (other than a trailing one) matches a name at any depth, so `CHANGELOG.md` also matches `crates/core/CHANGELOG.md`. A pattern that matches a directory matches every path below it.

## Workspace Layout

- `crates/koke-core` — Pure analysis engine, repository indexers, rules, and diagnostics
- `crates/koke-cli` — Command-line interface (`koke`)

## Development

```bash
cargo check
cargo test
```

To audit precision on real repositories, run `scripts/verify-corpus.sh REPO...`. It builds `koke`, checks each repository, and prints a summary table plus every `broken-link` and `stale-path` finding with its source line.
