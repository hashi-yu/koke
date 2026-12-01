use super::*;
use crate::config::parse_config;
use crate::rules::analyze_document;
use crate::rules::tests::{path, snapshot_with};

const PACKAGE: (&str, &str) = (
    "package.json",
    r#"{"scripts": {"build": "tsc", "test": "vitest", "lint:fix": "eslint ."},
        "devDependencies": {"eslint": "9", "@biomejs/biome": "1"}}"#,
);
const MAKEFILE: (&str, &str) = ("Makefile", ".PHONY: test\nbuild:\n\tcc main.c\ntest:\n");
const JUSTFILE: (&str, &str) = (
    "justfile",
    "alias b := build\nbuild:\n\tcargo build\nlint:\n",
);
const CARGO: (&str, &str) = ("Cargo.toml", "[package]\nname = \"tool\"\n");

/// Checks `doc` (named `README.md` unless `files` names it first) with `config`.
fn run_with(files: &[(&str, &str)], source: &str, config: &Config) -> Vec<Diagnostic> {
    run_doc_with("README.md", files, source, config)
}

fn run_doc_with(
    name: &str,
    files: &[(&str, &str)],
    source: &str,
    config: &Config,
) -> Vec<Diagnostic> {
    let mut all = files.to_vec();
    all.push((name, source));
    let snapshot = snapshot_with(&all, &[]);
    check(&snapshot.documents[&path(name)], &snapshot, config)
}

fn run(files: &[(&str, &str)], source: &str) -> Vec<Diagnostic> {
    run_with(files, source, &Config::default())
}

fn messages(diagnostics: &[Diagnostic]) -> Vec<&str> {
    diagnostics.iter().map(|d| d.message.as_str()).collect()
}

/// Wraps `lines` in a `sh` code block.
fn sh(lines: &str) -> String {
    format!("```sh\n{lines}\n```\n")
}

#[test]
fn package_scripts_are_checked_for_every_package_manager() {
    let source = sh(
        "npm run build\nnpm run deploy\nnpm run-script lint\npnpm run test\n\
                     pnpm run release\nyarn run lint:fix\nyarn run bundle\nbun run test\nbun run serve",
    );
    let diagnostics = run(&[PACKAGE], &source);
    assert_eq!(
        messages(&diagnostics),
        [
            "command `npm run deploy` is not defined in `package.json`",
            "command `npm run lint` is not defined in `package.json`",
            "command `pnpm run release` is not defined in `package.json`",
            "command `yarn run bundle` is not defined in `package.json`",
            "command `bun run serve` is not defined in `package.json`",
        ]
    );
    let first = &diagnostics[0];
    assert_eq!(first.rule, RuleId::StaleCommand);
    assert_eq!(first.severity, Severity::Error);
    assert_eq!(first.fix, None);
    assert_eq!(
        first.evidence,
        Evidence::CommandMissing {
            manifest: path("package.json"),
            runner: "npm".to_owned(),
            command: "deploy".to_owned(),
        }
    );
    assert_eq!(
        &source[first.span.byte_start..first.span.byte_end],
        "npm run deploy"
    );
    assert_eq!(
        first.span.start,
        crate::types::LineCol { line: 3, column: 1 }
    );
}

#[test]
fn package_commands_that_pick_another_package_are_skipped() {
    let source = sh(
        "npm run x -w web\nnpm --workspace=web run x\nnpm run x --workspaces\n\
                     npm --prefix web run x\nnpm -C web run x\nnpm run --if-present x\n\
                     pnpm -F web run x\npnpm --filter=web run x\npnpm -r run x\n\
                     pnpm --recursive run x\npnpm -C web run x\npnpm --dir web run x\n\
                     yarn --cwd web run x\nyarn workspace web run x\nbun run --cwd web x\n\
                     bun --filter web run x\nnpm --loglevel warn run x\nnpm run --unknown x\n\
                     pnpm x\nnpm test\nyarn x\nnpm run\nnpm run -- x",
    );
    assert_eq!(messages(&run(&[PACKAGE], &source)), [] as [&str; 0]);
}

#[test]
fn boolean_options_do_not_hide_the_script() {
    let source = sh("npm -s run x\nnpm run --silent y\npnpm -w run z\nbun run --bun w");
    assert_eq!(
        messages(&run(&[PACKAGE], &source)),
        [
            "command `npm run x` is not defined in `package.json`",
            "command `npm run y` is not defined in `package.json`",
            "command `pnpm run z` is not defined in `package.json`",
            "command `bun run w` is not defined in `package.json`",
        ]
    );
}

#[test]
fn yarn_and_bun_may_run_dependency_binaries_and_files() {
    let files = [PACKAGE, ("serve.ts", "")];
    let source = sh("yarn run eslint\nyarn run biome\nbun run eslint\n\
                     bun run src/index.ts\nbun run index.tsx\nbun run serve\nnpm run eslint");
    assert_eq!(
        messages(&run(&files, &source)),
        ["command `npm run eslint` is not defined in `package.json`"]
    );
}

#[test]
fn builtin_scripts_are_not_reported() {
    let source = sh("npm run env\nnpm run start");
    let files = [PACKAGE, ("server.js", "")];
    assert_eq!(messages(&run(&files, &source)), [] as [&str; 0]);
    assert_eq!(
        messages(&run(&[PACKAGE], &source)),
        ["command `npm run start` is not defined in `package.json`"]
    );
}

#[test]
fn malformed_package_json_disables_package_checks() {
    let source = sh("npm run anything");
    assert_eq!(run(&[("package.json", "{ not json")], &source), []);
}

#[test]
fn make_targets_are_checked_after_options_and_assignments() {
    let source = sh(
        "make\nmake build test\nmake -j 4 release\nmake -j4 -k CC=clang install\n\
                     make --jobs=2 -I include docs\nmake -o build -W main.c all",
    );
    assert_eq!(
        messages(&run(&[MAKEFILE], &source)),
        [
            "target `release` is not defined in `Makefile`",
            "target `install` is not defined in `Makefile`",
            "target `docs` is not defined in `Makefile`",
            "target `all` is not defined in `Makefile`",
        ]
    );
}

#[test]
fn make_commands_that_read_another_makefile_are_skipped() {
    let source = sh(
        "make -C sub x\nmake -Csub x\nmake --directory=sub x\nmake -f other.mk x\n\
                     make --file other.mk x\nmake -sf other.mk x\nmake -h\nmake --version\n\
                     make --eval='x:' x",
    );
    assert_eq!(run(&[MAKEFILE], &source), []);
}

#[test]
fn make_file_targets_and_implicit_rules_are_skipped() {
    let files = [MAKEFILE, ("hello.c", ""), ("dist/app.js", "")];
    let source = sh("make main.o\nmake out/app\nmake hello\nmake dist\nmake gone");
    assert_eq!(
        messages(&run(&files, &source)),
        ["target `gone` is not defined in `Makefile`"]
    );
}

#[test]
fn incomplete_makefile_is_not_checked() {
    let source = sh("make anything");
    assert_eq!(run(&[("Makefile", "include common.mk\n")], &source), []);
    assert_eq!(run(&[("Makefile", "run-%:\n")], &source), []);
}

#[test]
fn just_checks_the_first_recipe_only() {
    let source = sh("just\njust build release\njust b\njust lint\njust fmt\n\
                     just --dry-run -v test\njust --set mode fast bench\njust MODE=x docs\n\
                     just --color always check");
    assert_eq!(
        messages(&run(&[JUSTFILE], &source)),
        [
            "recipe `fmt` is not defined in `justfile`",
            "recipe `test` is not defined in `justfile`",
            "recipe `bench` is not defined in `justfile`",
            "recipe `docs` is not defined in `justfile`",
            "recipe `check` is not defined in `justfile`",
        ]
    );
}

#[test]
fn just_commands_that_do_not_run_a_root_recipe_are_skipped() {
    let source = sh(
        "just -d sub x\njust --working-directory sub x\njust -f other x\n\
                     just --justfile other x\njust -l\njust --list x\njust --summary\n\
                     just --choose\njust --evaluate x\njust --dump\njust --show x\n\
                     just --fmt\njust --init\njust -h\njust --help\njust -V\njust --version\n\
                     just -g x\njust --unknown x\njust sub/x",
    );
    assert_eq!(run(&[JUSTFILE], &source), []);
    let incomplete = ("justfile", "import 'common.just'\nbuild:\n");
    assert_eq!(run(&[incomplete], &sh("just missing")), []);
    let module = ("justfile", "mod docs\nbuild:\n");
    assert_eq!(run(&[module], &sh("just missing")), []);
}

#[test]
fn cargo_run_bins_are_checked() {
    let files = [CARGO, ("src/main.rs", ""), ("src/bin/helper.rs", "")];
    let source = sh(
        "cargo run --bin tool\ncargo run --release --bin=helper\ncargo run --bin old\n\
                     cargo +nightly run -p tool --bin=gone\ncargo r --bin short\n\
                     cargo --locked run --bin locked\ncargo run -- --bin args\ncargo run\n\
                     cargo build --bin built",
    );
    let diagnostics = run(&files, &source);
    assert_eq!(
        messages(&diagnostics),
        [
            "binary `old` is not defined in `Cargo.toml`",
            "binary `gone` is not defined in `Cargo.toml`",
            "binary `short` is not defined in `Cargo.toml`",
            "binary `locked` is not defined in `Cargo.toml`",
        ]
    );
    let gone = &diagnostics[1];
    assert_eq!(
        &source[gone.span.byte_start..gone.span.byte_end],
        "cargo +nightly run -p tool --bin=gone"
    );
}

#[test]
fn cargo_commands_for_other_manifests_or_examples_are_skipped() {
    let files = [CARGO, ("src/main.rs", "")];
    let source = sh(
        "cargo run --manifest-path x/Cargo.toml --bin x\ncargo run --example demo\n\
                     cargo run --example=demo --bin x\ncargo -C sub run --bin x\ncargo run --bin",
    );
    assert_eq!(run(&files, &source), []);
    let incomplete = ("Cargo.toml", "[workspace]\nmembers = [\"generated/*\"]\n");
    assert_eq!(run(&[incomplete], &sh("cargo run --bin x")), []);
}

#[test]
fn absent_manifests_are_not_checked() {
    let source = sh("npm run a\nmake b\njust c\ncargo run --bin d");
    assert_eq!(run(&[], &source), []);
}

#[test]
fn placeholders_variables_and_quoted_names_are_skipped() {
    let source = sh(
        "npm run <script>\nnpm run {name}\nnpm run $SCRIPT\nnpm run 'build'\n\
                     npm run \"x\"\nnpm run build:*\nnpm run test?\nmake [target]\nmake ...\n\
                     make foo...\nnpm run `x`\nmake %\njust RECIPE\nmake TARGET\nnpm run SCRIPT_NAME\n\
         npm run dev/build/preview",
    );
    assert_eq!(run(&[PACKAGE, MAKEFILE, JUSTFILE], &source), []);
}

#[test]
fn prompts_limit_checks_to_prompted_lines() {
    let source = "```console\n$ make build\nmake: *** No rule to make target 'gone'\n\
                  $ make gone\nnpm run output\n```\n\n\
                  ```console\nnpm run no-prompt-is-output\n```\n";
    assert_eq!(
        messages(&run(&[MAKEFILE, PACKAGE], source)),
        ["target `gone` is not defined in `Makefile`"]
    );
}

#[test]
fn changing_directory_skips_the_rest_of_the_block() {
    let source = "```sh\nmake gone-a\ncd web && make gone-b\nmake gone-c\n```\n\n\
                  ```sh\nmake gone-d\n```\n";
    assert_eq!(
        messages(&run(&[MAKEFILE], source)),
        [
            "target `gone-a` is not defined in `Makefile`",
            "target `gone-d` is not defined in `Makefile`",
        ]
    );
}

#[test]
fn comments_heredocs_and_continuations_are_handled() {
    let source = sh(
        "# make commented\nmake build # make trailing\ncat <<EOF\nmake heredoc\nEOF\n\
                     make \\\n  -C sub gone\nmake \\\n  gone",
    );
    let diagnostics = run(&[MAKEFILE], &source);
    assert_eq!(
        messages(&diagnostics),
        ["target `gone` is not defined in `Makefile`"]
    );
    let span = diagnostics[0].span;
    assert_eq!(&source[span.byte_start..span.byte_end], "make \\\n  gone");
    assert_eq!(span.start.line, 9);
}

#[test]
fn non_shell_blocks_are_ignored() {
    let source = "```\nmake gone\n```\n\n```text\nmake gone\n```\n\n    make gone\n";
    assert_eq!(run(&[MAKEFILE], source), []);
}

#[test]
fn inline_code_is_checked_as_one_command() {
    let source = "Run `npm run deploy` or `make gone` or `$ just fmt`, not `make a && make b` \
                  or `npm run`.\n";
    let diagnostics = run(&[PACKAGE, MAKEFILE, JUSTFILE], source);
    assert_eq!(
        messages(&diagnostics),
        [
            "command `npm run deploy` is not defined in `package.json`",
            "target `gone` is not defined in `Makefile`",
            "recipe `fmt` is not defined in `justfile`",
        ]
    );
    let span = diagnostics[0].span;
    assert_eq!(&source[span.byte_start..span.byte_end], "`npm run deploy`");
}

#[test]
fn documents_below_a_nearer_manifest_are_not_checked() {
    let files = [
        PACKAGE,
        MAKEFILE,
        ("packages/web/package.json", "{}"),
        ("docs/Makefile", "html:\n"),
    ];
    let source = sh("npm run gone\nmake gone");
    let config = Config::default();
    assert_eq!(
        run_doc_with("packages/web/README.md", &files, &source, &config).len(),
        1,
        "the root Makefile still governs packages/web"
    );
    assert_eq!(
        messages(&run_doc_with(
            "docs/sphinx/README.md",
            &files,
            &source,
            &config
        )),
        ["command `npm run gone` is not defined in `package.json`"]
    );
    assert_eq!(
        run_doc_with("guide/README.md", &files, &source, &config).len(),
        2
    );
}

#[test]
fn suppression_comments_silence_blocks_and_lines() {
    let source = "<!-- koke-ignore-next-line stale-command -->\n```sh\nmake gone-a\nmake gone-b\n```\n\n\
                  <!-- koke-ignore-next-line broken-link -->\n```sh\nmake gone-c\n```\n\n\
                  <!-- koke-ignore-next-line -->\n`make gone-d` and `make gone-e`\n\n`make gone-f`\n";
    let snapshot = snapshot_with(&[MAKEFILE, ("README.md", source)], &[]);
    let doc = &snapshot.documents[&path("README.md")];
    let diagnostics = analyze_document(doc, &snapshot, &Config::default());
    assert_eq!(
        messages(&diagnostics),
        [
            "target `gone-c` is not defined in `Makefile`",
            "target `gone-f` is not defined in `Makefile`",
        ]
    );
}

#[test]
fn excluded_documents_are_not_checked() {
    let source = "- Removed `make gone`.\n";
    for name in [
        "CHANGELOG.md",
        "pkg/HISTORY.md",
        "CHANGELOG-2024.md",
        "pkg/CHANGELOG-v4.md",
    ] {
        assert_eq!(
            run_doc_with(name, &[MAKEFILE], source, &Config::default()),
            [],
            "{name}"
        );
    }
    let config = parse_config("[stale-command]\nexclude = []\n").unwrap();
    assert_eq!(
        run_doc_with("CHANGELOG.md", &[MAKEFILE], source, &config).len(),
        1
    );
    let config = parse_config("[stale-command]\nexclude = [\"docs/upstream\"]\n").unwrap();
    assert_eq!(
        run_doc_with("docs/upstream/build.md", &[MAKEFILE], source, &config),
        []
    );
    assert_eq!(
        run_doc_with("CHANGELOG.md", &[MAKEFILE], source, &config).len(),
        1
    );
}

#[test]
fn tutorials_that_show_their_own_manifest_are_not_checked() {
    let source = "```just\nhello:\n  echo hi\n```\n\n```console\n$ just hello\n```\n\n\
                  ```make\nall:\n```\n\n```sh\nmake all\n```\n\n\
                  ```json\n{\"scripts\": {\"dev\": \"vite\"}}\n```\n\n`npm run dev`\n\n\
                  ```toml\n[[bin]]\nname = \"demo\"\n```\n\n`cargo run --bin demo`\n";
    let files = [PACKAGE, MAKEFILE, JUSTFILE, CARGO, ("src/main.rs", "")];
    assert_eq!(run(&files, source), []);
    let unrelated = "```json\n{\"compilerOptions\": {}}\n```\n\n```toml\n[dependencies]\n```\n\n\
                     `npm run dev` `cargo run --bin demo`\n";
    assert_eq!(run(&files, unrelated).len(), 2);
}

#[test]
fn fixture_documents_are_not_checked() {
    let source = sh("npm run dev");
    let config = Config::default();
    for name in [
        "tests/fixtures/readme.md",
        "crates/parser/benches/fixtures/real/readme-style.md",
        "src/__fixtures__/a.md",
        "pkg/testdata/doc.md",
    ] {
        assert_eq!(
            run_doc_with(name, &[PACKAGE], &source, &config),
            [],
            "{name}"
        );
    }
    assert_eq!(
        run_doc_with("tests/README.md", &[PACKAGE], &source, &config).len(),
        1
    );
}

#[test]
fn the_runners_own_repository_is_not_checked_for_that_runner() {
    let package = (
        "package.json",
        r#"{"name": "bun", "scripts": {"build": "make"}}"#,
    );
    let source = sh("bun run start\nnpm run start");
    assert_eq!(
        messages(&run(&[package], &source)),
        ["command `npm run start` is not defined in `package.json`"]
    );
    let cargo = ("Cargo.toml", "[package]\nname = \"just\"\n");
    let files = [cargo, ("src/main.rs", ""), JUSTFILE];
    assert_eq!(
        run(&files, &sh("just hello\ncargo run --bin gone")).len(),
        1
    );
}

#[test]
fn scripts_and_binaries_of_any_package_in_the_repository_are_not_reported() {
    let member = (
        "packages/a/package.json",
        r#"{"scripts": {"lintfix": "eslint --fix"}, "devDependencies": {"tsx": "4"}}"#,
    );
    let source = sh("yarn run lintfix\nnpm run lintfix\nyarn run tsx\nnpm run gone");
    assert_eq!(
        messages(&run(&[PACKAGE, member], &source)),
        ["command `npm run gone` is not defined in `package.json`"]
    );
}

#[test]
fn targets_and_recipes_of_nested_makefiles_and_justfiles_are_not_reported() {
    let files = [
        MAKEFILE,
        JUSTFILE,
        ("docs/Makefile", "html:\n"),
        ("tools/justfile", "release:\n"),
    ];
    let source = "```sh\ncd docs\n```\n\n```sh\nmake html\njust release\nmake gone\n```\n\n\
                  In `docs/`, run `make html`.\n";
    assert_eq!(
        messages(&run(&files, source)),
        ["target `gone` is not defined in `Makefile`"]
    );
}

#[test]
fn incomplete_nested_makefiles_and_justfiles_disable_the_check() {
    let sphinx = (
        "docs/Makefile",
        "help:\n%: Makefile\n\t@sphinx-build -M $@\n",
    );
    assert_eq!(run(&[MAKEFILE, sphinx], &sh("make html")), []);
    let imported = ("tools/justfile", "import 'more.just'\n");
    assert_eq!(run(&[JUSTFILE, imported], &sh("just release")), []);
}

#[test]
fn binaries_that_scripts_run_are_not_reported_for_yarn_and_bun() {
    let package = (
        "package.json",
        r#"{"scripts": {"check": "tsc --noEmit && cross-env CI=1 vitest run"},
            "devDependencies": {"typescript": "5"}}"#,
    );
    let source = sh("yarn run tsc\nbun run vitest\nyarn run gone\nnpm run tsc");
    assert_eq!(
        messages(&run(&[package], &source)),
        [
            "command `yarn run gone` is not defined in `package.json`",
            "command `npm run tsc` is not defined in `package.json`",
        ]
    );
}
