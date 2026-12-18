---
name: openidea-code
description: Search and refactor a codebase with the OpenIDEA engine from the shell — text/regex/symbol/file search, go to definition, find references and implementations, call and type hierarchy, language-server diagnostics, semantic rename, extract method/variable/constant and other code actions, file moves that update imports, reformat, optimize imports and patches. Use instead of grep + manual edits when you rename, move or extract code, look for every usage or implementation of a symbol, or check files after an edit.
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
2. The first call in a project starts its daemon, which keeps the index and the language servers
   warm, so later calls take milliseconds. It exits after 30 idle minutes. `daemon start
   [--idle-minutes N]`, `daemon status` and `daemon stop` control it by hand. `--no-daemon` runs a
   call in its own process: slow for language-server tools, and it can return `incomplete`
   results. A language server needs some seconds after the daemon starts (jdtls about 15 s for a
   mid-size Maven project): run `check` on a file first, which waits until the servers answer.
3. Language servers come from `~/.openidea` (`OPENIDEA_SERVER_HOME`), shared with
   `openidea-server` and remote development. If a tool reports `serverUnavailable` or `missing`,
   the language server is not installed: tell the user, and use a build or compiler meanwhile.

The project is `-C <dir>`, else the Git root above the current folder. Paths are relative to it.

## Commands

| Alias     | Tool                  | Use it to                                                         |
| --------- | --------------------- | ----------------------------------------------------------------- |
| `text`    | `search_text`         | find a substring                                                  |
| `regex`   | `search_regex`        | find a Rust-syntax regex (`(?i)` ignores case)                    |
| `symbol`  | `search_symbol`       | find classes, functions, fields by name (exact, else fuzzy)       |
| `files`   | `search_file`         | find files by glob                                                |
| `info`    | `get_symbol_info`     | hover docs, signature and declaration at a position               |
| `def`     | `go_to_definition`    | where the symbol at a position is defined (`--kind type`)         |
| `refs`    | `find_references`     | every usage of the symbol at a position (`--line-text`)           |
| `impl`    | `find_implementations`| implementations of an interface/abstract type or method           |
| `calls`   | `get_call_hierarchy`  | callers (`--direction incoming`) or callees (`outgoing`)          |
| `types`   | `get_type_hierarchy`  | subtypes (default) or supertypes (`--direction supertypes`)       |
| `check`   | `check_files`         | fresh language-server diagnostics for files                       |
| `rename`  | `rename_refactoring`  | rename a symbol and all its references (edits)                    |
| `actions` | `code_actions`        | list/apply extract method, variable, constant, field, inline, quick fixes (edits) |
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
  `--text` prints one line per result instead, `path:line:column  name  text`, like `grep -n`,
  with a last `# total=… more=… nextOffset=…` line; it is the cheapest form for lists. For
  results that list nothing, `--text` prints JSON. `--full` prints the tools' own JSON;
  `--pretty` indents. Errors go to stderr with
  exit code 1 (2 for a bad command line). A result with `ok: false` (a refused rename, with
  `candidates`, `conflicts` or an `error.hint`) is printed on stdout and also exits 1.

## Workflows

**Find a symbol, then its usages**

```sh
openidea-code symbol UserService --text           # exact name; --no-exact for fragments
openidea-code refs src/main/java/app/UserService.java:12:14 --paths 'src/**' --line-text --text
openidea-code impl src/main/java/app/Store.java:20:10 --text    # who implements this method
openidea-code types src/main/java/app/Store.java:5:18 --text    # who implements this interface
openidea-code def src/app/Main.java:88:22 --text                 # jump from a call to its declaration
openidea-code calls src/lib.rs:40:8 --direction outgoing --text  # project callees; --include-external for all
```

`symbol` with a plain identifier returns only symbols of exactly that name (`exact=true` in the
result) when there are any; otherwise, or with `--no-exact`, partial and fuzzy matches. `calls`
shows 3 call sites per item (`--call-sites N`) and leaves library functions out
(`externalOmitted` counts them).

**Rename safely** — preview, read `affects` and `conflicts`, then apply. Point at the symbol with
a position (or `--context-snippet '<unique fragment>'`). Read `applied`: it is the only success
signal. On `candidates`, repeat the same call with `--target-index N`.

```sh
openidea-code rename src/lib.rs:40:8 parse_config load_config --preview
openidea-code rename src/lib.rs:40:8 parse_config load_config
```

**Extract code** — select it with a start and an end (exclusive), list what the server offers,
then apply one by number or title. `--name` names the new method, variable, field or constant
(through `rename`, with its checks); `--preview` prints the diff and changes nothing.

```sh
openidea-code actions src/app/Cart.java:42:20 --end-line 42 --end-column 51 --text
openidea-code actions src/app/Cart.java:42:20 --end-line 42 --end-column 51 \
  --apply "Extract to method" --name taxFor --text
openidea-code actions src/app/Cart.java:42:20 --kind quickfix --text    # fixes for an error there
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
- Prefer `actions` (extract, inline, introduce parameter) over hand edits for those refactorings:
  the server computes the parameters, the return value and every replaced occurrence.
- For "who implements / overrides this", use `impl` or `types`, not a text search for the name:
  they skip unrelated classes with a method of the same name.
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
