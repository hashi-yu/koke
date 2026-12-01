# koke

High-precision Markdown documentation rot checker — CLI + LSP.

`koke` (苔 — moss) detects stale file paths, broken links and heading anchors, outdated commands, and removed environment variables across `README.md`, `docs/`, `AGENTS.md`, `CLAUDE.md`, `SKILL.md`, and other repository documentation.

## Design Principles

- **Zero false positives first**: Cross-reference live files, manifests, and Git history (deleted/renamed paths) so placeholder examples like `path/to/file.ts` are never falsely flagged.
- **Multi-language & lightweight**: Works across polyglot repositories without invoking heavy language compilers.
- **LSP-ready core**: Analysis engine (`koke-core`) is decoupled from CLI I/O (`koke-cli`) to power future Language Server integration (`koke-lsp`).

## Usage

```bash
koke check [PATH] [--format human|json]
```

`koke check` verifies relative links, images, and `#heading` anchors in every Markdown file under `PATH` (default `.`). When Git history shows that a target was renamed or deleted, the report names the commit and, for renames, the replacement path.

- Exit codes: `0` no problems, `1` problems found, `2` usage or I/O error.
- Silence the next line with `<!-- koke-ignore-next-line -->`, or only some rules with `<!-- koke-ignore-next-line broken-link -->`.
- In a shallow clone, koke warns that rename and deletion evidence may be incomplete. Fetch full history (`fetch-depth: 0` in `actions/checkout`) in CI.

## Workspace Layout

- `crates/koke-core` — Pure analysis engine, repository indexers, rules, and diagnostics
- `crates/koke-cli` — Command-line interface (`koke`)

## Development

```bash
cargo check
cargo test
```
