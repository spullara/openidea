# openidea-code — contributor guide

The OpenIDEA search, code insight and refactoring tools as a headless command-line tool
(`openidea-code`). This repository is a fork of OpenIDEA cut down to that tool; the desktop app
and its frontend are gone and out of scope.

## Layout

- `crates/ide-code` — the tools (`tools/`, `tools.rs`), the headless project (`headless.rs`,
  `project.rs`, `setup.rs`), the CLI and its daemon (`cli.rs`, `src/bin/openidea-code.rs`).
- Core crates it builds on: `ide-core` (shared types), `ide-text`, `ide-vfs`, `ide-workspace`
  (documents, workspace edits, file moves), `ide-language` (language definitions),
  `ide-syntax` (tree-sitter), `ide-index`, `ide-search`, `ide-lsp` + `ide-jsonrpc` (language
  servers), `ide-sdk` / `ide-tools` / `ide-build` / `ide-run` / `ide-jvm-inspect` /
  `ide-extension` (SDKs, tool discovery, JDKs, build models).
- `languages/<id>.toml` — language definitions (detection, comments, LSP), embedded at build time.
- `java/` — JDT LS extension bundles and the patched Lombok agent, embedded by `ide-sdk` / `ide-tools`.
- `fixtures/` — sample projects per language, for tests and manual checks.
- `.agents/skills/openidea-code` — the agent skill (`.claude/skills/` links to it).
- `.github/workflows/code-cli-release.yml` — releases on `code-cli-v*` tags.

## Rules

- Positions: 0-based lines and UTF-16 columns inside the crates (`ide-core::text`); the tools and
  the CLI speak 1-based lines and UTF-16 columns.
- Every fallible function returns `IdeResult<T>`; convert internal errors at the crate edge.
- Long work never blocks an async thread: use `spawn_blocking`/rayon, honour `CancellationToken`.
- The CLI surface (commands, aliases, flags, JSON output, exit codes) is what agents depend on:
  change it on purpose, and update the skill with it.
- Keep comments sparse and purposeful; match surrounding style.

## Commands

- `cargo build -p ide-code --bin openidea-code`
- `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo fmt --all --check` — run these before committing.
- `cargo build -p ide-code --profile release-cli` — the release build.
- End-to-end: copy a fixture (e.g. `fixtures/rust-app`) to a temp folder, `openidea-code daemon
  start` in it, then run the tools; the language server must be installed.

## Releases

Tag `code-cli-v<version>` and push the tag to `fork` (spullara/openidea). The workflow builds Linux
x86_64 and aarch64 on hosted runners and macOS aarch64 on the self-hosted Mac (`m1mac`), signs it
with rcodesign (no keychain), notarizes it, and publishes all archives together. The
`--version` output comes from the tag. The release then writes the formula in spullara/homebrew-tap (deploy key `HOMEBREW_TAP_DEPLOY_KEY`; it pushes only when the formula changed).
