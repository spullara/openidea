---
name: openidea-code
description: Search and refactor a codebase with the OpenIDEA engine from the shell — text/regex/symbol/file search, symbol info, find references, call hierarchy, language-server diagnostics, semantic rename, file moves that update imports, reformat, optimize imports and patches. Use instead of grep + manual edits when you rename or move code, look for every usage of a symbol, or check files after an edit.
---

# openidea-code

`openidea-code` runs the OpenIDEA IDE tools (the same ones its MCP server gives agents) without the
app. It opens the project, its index and its language servers in a headless backend.

## Set up

1. Get the binary. Use the one on `PATH` if there is one. Else install it with Homebrew
   (`brew install spullara/tap/openidea-code`), or download the latest release
   (Apple Silicon Mac, or Linux x86_64 or aarch64):

   ```sh
   tag=$(gh release list -R spullara/openidea --json tagName -q '[.[].tagName | select(startswith("code-cli-v"))][0]')
   os=$(uname -s | sed 's/Darwin/macos/;s/Linux/linux/'); arch=$(uname -m | sed 's/arm64/aarch64/')
   mkdir -p ~/.local/bin && gh release download "$tag" -R spullara/openidea \
     -p "openidea-code-$os-$arch.tar.gz" -O - | tar xz -C ~/.local/bin
   ```

   In this repository you can also build it: `cargo build -p ide-code --bin openidea-code`,
   then use `target/debug/openidea-code`.
2. Start the project's daemon once per session. It keeps the index and the language servers warm,
   so later calls take milliseconds instead of a cold start:

   ```sh
   openidea-code daemon start            # in the project, or: openidea-code -C <dir> daemon start
   ```

   Every call then goes to the daemon automatically. It exits after 30 idle minutes
   (`--idle-minutes N`). `daemon status` and `daemon stop` do what they say. Without a daemon (or
   with `--no-daemon`) each call opens the project in its own process, which is slow for
   language-server tools and can return `incomplete` results.
3. Language servers come from `~/.openidea` (`OPENIDEA_SERVER_HOME`), shared with
   `openidea-server` and remote development. If a tool reports `serverUnavailable` or `missing`,
   the language server is not installed: tell the user, and use a build or compiler meanwhile.

The project is `-C <dir>`, else the Git root above the current folder. Paths are relative to it.

## Commands

| Alias     | Tool                  | Use it to                                                         |
| --------- | --------------------- | ----------------------------------------------------------------- |
| `text`    | `search_text`         | find a substring                                                  |
| `regex`   | `search_regex`        | find a Rust-syntax regex (`(?i)` ignores case)                    |
| `symbol`  | `search_symbol`       | find classes, functions, fields by name fragment                  |
| `files`   | `search_file`         | find files by glob                                                |
| `info`    | `get_symbol_info`     | hover docs, signature and declaration at a position               |
| `refs`    | `find_references`     | every usage of the symbol at a position                           |
| `calls`   | `get_call_hierarchy`  | callers (`--direction incoming`) or callees (`outgoing`)          |
| `check`   | `check_files`         | fresh language-server diagnostics for files                       |
| `rename`  | `rename_refactoring`  | rename a symbol and all its references (edits)                    |
| `move`    | `move_files`          | move/rename files or folders and update imports (edits)           |
| `format`  | `reformat_file`       | reformat files; prints the diff (edits)                           |
| `imports` | `optimize_imports`    | remove unused and sort imports; prints the diff (edits)           |
| `patch`   | `apply_patch`         | apply a unified diff or Codex `*** Begin Patch` (stdin) (edits)   |
| `create`  | `create_new_file`     | create a file (`--text -` reads stdin) (edits)                    |
| `read`    | `read_file`           | read a file, also inside a library jar or archive                 |
| `tree`    | `list_directory_tree` | list a folder as a tree                                           |

`openidea-code help <alias>` prints a tool's full description and parameters.
`openidea-code tools` prints every tool's JSON schema.

### Arguments

- Required parameters can be positional, in order. Others are flags: `--limit 20`,
  `--context 2`. A flag name may be camelCase or kebab-case (`--include-declaration`).
- A position is `path:line:column`, 1-based, the column in UTF-16 units. Copy positions from
  `symbol`/`text` output, which uses the same numbering.
- Booleans: `--preview`, `--no-include-declaration`. Lists: repeat the flag
  (`--paths 'src/**' --paths '!**/test/**'`).
- `-` as a value reads stdin. `call <tool> '<json>'` passes raw JSON arguments.
- Output is compact JSON (or text) on stdout. A position is `"at": "path:line:column"`,
  relative to the project and in the form the commands take, so pass it straight to `refs`,
  `info`, `calls` or `rename`. `text` is the matched line (a long one cut around the match).
  `--full` prints the tools' own JSON; `--pretty` indents. Errors go to stderr with
  exit code 1 (2 for a bad command line). A result with `ok: false` (a refused rename, with
  `candidates`, `conflicts` or an `error.hint`) is printed on stdout and also exits 1.

## Workflows

**Find a symbol, then its usages**

```sh
openidea-code symbol UserService --limit 5
openidea-code refs src/main/java/app/UserService.java:12:14 --paths 'src/**'
openidea-code calls src/lib.rs:40:8 --direction outgoing
```

**Rename safely** — preview, read `affects` and `conflicts`, then apply. Point at the symbol with
a position (or `--context-snippet '<unique fragment>'`). Read `applied`: it is the only success
signal. On `candidates`, repeat the same call with `--target-index N`.

```sh
openidea-code rename src/lib.rs:40:8 parse_config load_config --preview
openidea-code rename src/lib.rs:40:8 parse_config load_config
```

**Move a file and fix imports**

```sh
openidea-code move src/utils/date.ts src/time/ --preview    # editedFiles lists what changes
openidea-code move src/utils/date.ts src/utils/legacy.ts src/time/
```

**Edit, then verify**

```sh
openidea-code patch < change.diff
openidea-code imports src/app.ts
openidea-code check src/app.ts src/time/date.ts --no-errors-only
```

## Rules

- Prefer `rename` and `move` over text replacement: they follow the language server, so they
  update references a regex misses and skip unrelated matches.
- Always `--preview` a rename or a move that touches many files, and show the user the plan.
- Read `incomplete` / `status` fields. When analysis is still running, call again; do not
  report partial results as complete.
- Run `check` on the files you changed before you report the work as done.
- `rename` refuses a new name that a declaration beside the symbol already has (same class,
  module or file; overloads with other parameters are allowed), and for a method, one that a
  project supertype or subtype declares with the same parameters (it would override or be
  overridden). It does not check library types such as `java.lang.Object`: build after a rename.
- `affects.usages` can count files, not usages. Use `refs` (`total`) for the usage count.
- `imports` and `format` follow the language server's defaults (jdtls merges five or more
  imports into `.*`), not the project's formatter. Run the project's own formatter after them.
- A Java project's daemon runs jdtls, which compiles into the build's output folder
  (`target/classes`). Do not run `mvn clean` or a Maven build in the same folder at the same
  time: build a copy, or stop the daemon first.
- The tools change files inside the project only, and never `.git`.
