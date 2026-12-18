# openidea-code

The search, code insight and refactoring engine of [OpenIDEA](https://github.com/l0ng-ai/openidea)
as a command-line tool, for coding agents and shells. It opens a project headless — index, language
servers, documents — and runs the same tools the IDE gives agents over MCP:

- search: text, regex, symbols, files
- code insight: symbol info, go to definition, references, implementations, call and type
  hierarchy, fresh diagnostics
- refactoring: semantic rename (refuses name clashes, including inherited methods), extract
  method / variable / constant / field and the server's other code actions, file and folder
  moves that update imports, reformat, optimize imports, patches

## Install

```sh
brew install spullara/tap/openidea-code      # Apple Silicon Mac or Linux
```

Or download an archive from the [releases](https://github.com/spullara/openidea/releases)
(`code-cli-v*`). The macOS binary is signed and notarized.

## Use

```sh
openidea-code symbol UserService --text     # the first call starts the project's daemon
openidea-code refs src/app/UserService.java:12:14 --line-text --text
openidea-code impl src/app/Store.java:20:10 --text
openidea-code rename src/lib.rs:40:8 parse_config load_config --preview
openidea-code actions src/app/Cart.java:42:20 --end-line 42 --end-column 51 \
  --apply "Extract to method" --name taxFor
openidea-code move src/utils/date.ts src/time/
openidea-code check src/lib.rs
openidea-code help rename                   # every tool's parameters
```

Language servers are found on `PATH` or under `~/.openidea` (`OPENIDEA_SERVER_HOME`). The agent
skill in [`.agents/skills/openidea-code`](.agents/skills/openidea-code/SKILL.md) explains the
commands and the rules for using them well.

## Build

```sh
cargo build -p ide-code --bin openidea-code            # target/debug/openidea-code
cargo build -p ide-code --profile release-cli          # what releases ship
```

A release is a `code-cli-v<version>` tag; `.github/workflows/code-cli-release.yml` builds Linux
(x86_64, aarch64) and macOS (Apple Silicon), and updates spullara/homebrew-tap as it publishes.

## Origin

This repository is a fork of OpenIDEA cut down to the CLI and the crates it needs; the desktop
app, frontend and other crates are in the history before the cut. Apache-2.0, see `LICENSE` and
`NOTICE`.
