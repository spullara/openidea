//! `openidea-code`: the IDE's search, code insight and refactoring tools from a shell.
//!
//! Each tool takes its arguments as `--name value` flags, its required ones also positionally;
//! `file:line:column` stands for a file and a position. A project's daemon (`daemon start`, Unix)
//! keeps its index and language servers warm between calls; without one, each call opens the
//! project in this process.

use ide_code::cli::{self, Session};
use ide_code::headless::Home;
use ide_code::tool::ToolInfo;
use ide_core::{CancellationToken, IdeError};
use ide_language::LanguageRegistry;
use serde_json::{Map, Value, json};
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};

/// Short names for the tools, in the order the usage lists them.
const ALIASES: &[(&str, &str)] = &[
    ("text", "search_text"),
    ("regex", "search_regex"),
    ("symbol", "search_symbol"),
    ("files", "search_file"),
    ("info", "get_symbol_info"),
    ("def", "go_to_definition"),
    ("refs", "find_references"),
    ("impl", "find_implementations"),
    ("calls", "get_call_hierarchy"),
    ("types", "get_type_hierarchy"),
    ("check", "check_files"),
    ("rename", "rename_refactoring"),
    ("move", "move_files"),
    ("actions", "code_actions"),
    ("format", "reformat_file"),
    ("imports", "optimize_imports"),
    ("patch", "apply_patch"),
    ("create", "create_new_file"),
    ("read", "read_file"),
    ("tree", "list_directory_tree"),
];

/// The release's version (the release build sets it from its `code-cli-v*` tag), else the
/// workspace's, marked as a development build.
const VERSION: &str = match option_env!("OPENIDEA_CODE_VERSION") {
    Some(version) => version,
    None => concat!(env!("CARGO_PKG_VERSION"), "-dev"),
};

/// Minutes a daemon waits for a call before it exits.
const DEFAULT_IDLE_MINUTES: u64 = 30;

struct Options {
    project: Option<PathBuf>,
    pretty: bool,
    no_daemon: bool,
    /// The tools' own output instead of the compact form.
    full: bool,
    /// Lines of text instead of JSON, where the result lists things.
    text: bool,
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(match run(args) {
        Ok(code) => code,
        Err(Failure::Usage(message)) => {
            eprintln!("error: {message}\nRun `openidea-code help` for usage.");
            2
        }
        Err(Failure::Tool(message)) => {
            eprintln!("error: {message}");
            1
        }
    });
}

enum Failure {
    Usage(String),
    Tool(String),
}

fn usage_error(message: impl Into<String>) -> Failure {
    Failure::Usage(message.into())
}

fn run(args: Vec<String>) -> Result<i32, Failure> {
    let mut options = Options { project: None, pretty: false, no_daemon: false, full: false, text: false };
    let mut rest = args.into_iter().peekable();
    while let Some(arg) = rest.peek() {
        match arg.as_str() {
            "-C" | "--project" => {
                rest.next();
                options.project = Some(rest.next().ok_or_else(|| usage_error("missing value for --project"))?.into());
            }
            a if a.starts_with("--project=") => {
                options.project = Some(a["--project=".len()..].into());
                rest.next();
            }
            "--pretty" => {
                options.pretty = true;
                rest.next();
            }
            "--no-daemon" => {
                options.no_daemon = true;
                rest.next();
            }
            "--full" => {
                options.full = true;
                rest.next();
            }
            "--text" => {
                options.text = true;
                rest.next();
            }
            "-h" | "--help" => {
                print_usage();
                return Ok(0);
            }
            "--version" => {
                println!("openidea-code {VERSION}");
                return Ok(0);
            }
            _ => break,
        }
    }
    let Some(command) = rest.next() else {
        print_usage();
        return Ok(2);
    };
    // No tool has these parameters: they may follow the command too.
    let mut words = Vec::new();
    for word in rest {
        match word.as_str() {
            "--pretty" => options.pretty = true,
            "--no-daemon" => options.no_daemon = true,
            "--full" => options.full = true,
            "--text" => options.text = true,
            _ => words.push(word),
        }
    }
    let rest = words;
    match command.as_str() {
        "help" => {
            match rest.first() {
                Some(name) => print_tool_help(&find_tool(name)?),
                None => print_usage(),
            }
            Ok(0)
        }
        "tools" => {
            let tools: Vec<Value> = cli::tools()
                .into_iter()
                .map(|t| {
                    json!({ "name": t.name, "alias": alias_of(&t.name), "readOnly": t.read_only,
                            "description": t.description, "inputSchema": strip_project_path(t.input_schema) })
                })
                .collect();
            print_output(&serde_json::to_string(&tools).unwrap_or_default(), options.pretty);
            Ok(0)
        }
        "daemon" => daemon(&options, &rest),
        "__serve" => serve(&rest),
        "call" => {
            let [name, rest @ ..] = rest.as_slice() else {
                return Err(usage_error("usage: openidea-code call <tool> [<json-arguments> | -]"));
            };
            let tool = find_tool(name)?;
            let args = match rest {
                [] => json!({}),
                [raw] => serde_json::from_str(&read_value(raw)?)
                    .map_err(|e| usage_error(format!("arguments are not JSON: {e}")))?,
                _ => return Err(usage_error("call takes one JSON object")),
            };
            execute(&options, &tool.name, args)
        }
        name => {
            let tool = find_tool(name)?;
            let args = tool_args(&tool, &rest)?;
            execute(&options, &tool.name, args)
        }
    }
}

fn alias_of(tool: &str) -> Option<&'static str> {
    ALIASES.iter().find(|(_, t)| *t == tool).map(|(a, _)| *a)
}

fn find_tool(name: &str) -> Result<ToolInfo, Failure> {
    let name = ALIASES.iter().find(|(a, _)| *a == name).map_or(name, |(_, t)| t);
    cli::tools()
        .into_iter()
        .find(|t| t.name == name)
        .ok_or_else(|| usage_error(format!("unknown command or tool: {name}")))
}

fn strip_project_path(mut schema: Value) -> Value {
    if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        props.remove("projectPath");
    }
    schema
}

fn print_usage() {
    let mut tools = String::new();
    for t in cli::tools() {
        let alias = alias_of(&t.name).unwrap_or("");
        let first = t.description.lines().next().unwrap_or("");
        let summary = first.split(". ").next().unwrap_or(first).split(':').next().unwrap_or(first);
        let summary = summary.trim_end_matches('.');
        let edits = if t.read_only { "" } else { " [edits]" };
        tools.push_str(&format!("  {alias:<9}{:<21}{summary}{edits}\n", t.name));
    }
    println!(
        "\
openidea-code — the OpenIDEA search, code insight and refactoring tools from a shell

usage:
  openidea-code [options] <tool|alias> [args...] [--param value...]
  openidea-code [options] call <tool> '<json>' | -
  openidea-code help <tool|alias>     the tool's parameters
  openidea-code tools                 every tool with its JSON schema
  openidea-code daemon start|stop|status [--idle-minutes N]

options:
  -C, --project <dir>   the project (default: the Git root above the current folder, or the folder)
  --pretty              indent JSON output
  --text                one line per result (`path:line:column  ...`), like grep, where the
                        result lists things; JSON otherwise
  --full                the tools' own JSON: absolute paths, start and end positions, nulls
  --no-daemon           run in this process; without it the first call starts the project's
                        daemon, which keeps the index and language servers warm

tools:
{tools}
Required parameters may come positionally, in order; a file position may be written
`path:line:column` (1-based, UTF-16 column). Booleans: `--flag`, `--no-flag`. Lists:
repeat the flag. A value `-` reads standard input; `patch` reads it when piped.
Paths are relative to the project root. Output is compact JSON: a position is
`\"at\": \"path:line:column\"`, the format the commands take."
    );
}

fn print_tool_help(tool: &ToolInfo) {
    let alias = alias_of(&tool.name).map(|a| format!(" (alias: {a})")).unwrap_or_default();
    println!("{}{alias}{}\n\n{}\n", tool.name, if tool.read_only { "" } else { " — edits files" }, tool.description);
    let required = required_params(tool);
    let schema = strip_project_path(tool.input_schema.clone());
    if let Some(props) = schema["properties"].as_object() {
        println!("parameters:");
        let mut names: Vec<&String> = props.keys().collect();
        names.sort_by_key(|n| (!required.contains(n), required.iter().position(|r| r == *n)));
        for name in names {
            let p = &props[name];
            let kind = match p["type"].as_str() {
                Some("array") => "string, repeatable",
                Some("object") => "key=value, repeatable",
                Some(other) => other,
                None => "json",
            };
            let req = if required.contains(name) { ", required" } else { "" };
            let description = p["description"].as_str().unwrap_or("").replace('\n', " ");
            println!("  --{name} <{kind}{req}>\n      {description}");
        }
    }
}

fn required_params(tool: &ToolInfo) -> Vec<String> {
    tool.input_schema["required"]
        .as_array()
        .map(|r| r.iter().filter_map(Value::as_str).filter(|n| *n != "projectPath").map(str::to_owned).collect())
        .unwrap_or_default()
}

fn read_value(raw: &str) -> Result<String, Failure> {
    if raw != "-" {
        return Ok(raw.to_owned());
    }
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text).map_err(|e| usage_error(format!("cannot read standard input: {e}")))?;
    Ok(text)
}

fn normalized(name: &str) -> String {
    name.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).collect()
}

/// `path:line:column` → its parts, when the last two are numbers.
fn split_position(raw: &str) -> Option<(&str, i64, i64)> {
    let mut parts = raw.rsplitn(3, ':');
    let column = parts.next()?.parse().ok()?;
    let line = parts.next()?.parse().ok()?;
    let path = parts.next().filter(|p| !p.is_empty())?;
    Some((path, line, column))
}

/// The JSON arguments of `tool` from command-line words, typed by its schema.
fn tool_args(tool: &ToolInfo, words: &[String]) -> Result<Value, Failure> {
    let schema = strip_project_path(tool.input_schema.clone());
    let empty = Map::new();
    let props = schema["properties"].as_object().unwrap_or(&empty);
    let lookup = |flag: &str| -> Option<(String, String)> {
        let want = normalized(flag);
        props
            .iter()
            .find(|(n, _)| normalized(n) == want || normalized(n) == format!("{want}s"))
            .map(|(n, p)| (n.clone(), p["type"].as_str().unwrap_or("").to_owned()))
    };
    let mut args = Map::new();
    let mut positional = Vec::new();
    let mut words = words.iter();
    while let Some(word) = words.next() {
        if word == "--" {
            positional.extend(words.by_ref().cloned());
            break;
        }
        let Some(flag) = word.strip_prefix("--").filter(|f| !f.is_empty()) else {
            positional.push(word.clone());
            continue;
        };
        let (flag, inline) = match flag.split_once('=') {
            Some((f, v)) => (f, Some(v.to_owned())),
            None => (flag, None),
        };
        let negated = flag.strip_prefix("no-").and_then(lookup).filter(|(_, kind)| kind == "boolean");
        if let Some((name, _)) = negated {
            args.insert(name, Value::Bool(false));
            continue;
        }
        let (name, kind) =
            lookup(flag).ok_or_else(|| usage_error(format!("{} has no parameter --{flag}", tool.name)))?;
        if kind == "boolean" {
            let value = match inline.as_deref() {
                None | Some("true") => true,
                Some("false") => false,
                Some(other) => return Err(usage_error(format!("--{flag} takes true or false, not {other}"))),
            };
            args.insert(name, Value::Bool(value));
            continue;
        }
        let raw = match inline {
            Some(v) => v,
            None => words.next().cloned().ok_or_else(|| usage_error(format!("missing value for --{flag}")))?,
        };
        insert(&mut args, &name, &kind, read_value(&raw)?)?;
    }

    let has = |n: &str| props.contains_key(n);
    if has("line")
        && has("column")
        && let Some(first) = positional.first().cloned()
        && let Some((path, line, column)) = split_position(&first)
    {
        positional[0] = path.to_owned();
        args.entry("line").or_insert(line.into());
        args.entry("column").or_insert(column.into());
    }

    let missing: Vec<String> = required_params(tool).into_iter().filter(|n| !args.contains_key(n)).collect();
    let mut positional = positional.into_iter().peekable();
    for (i, name) in missing.iter().enumerate() {
        let kind = props.get(name).and_then(|p| p["type"].as_str()).unwrap_or("string").to_owned();
        if kind == "array" {
            let left = positional.len().saturating_sub(missing.len() - i - 1);
            for value in positional.by_ref().take(left) {
                insert(&mut args, name, &kind, value)?;
            }
        } else if let Some(value) = positional.next() {
            insert(&mut args, name, &kind, read_value(&value)?)?;
        }
    }
    if let Some(extra) = positional.next() {
        return Err(usage_error(format!("unexpected argument {extra} for {}", tool.name)));
    }
    if tool.name == "apply_patch"
        && !args.contains_key("input")
        && !args.contains_key("patch")
        && !std::io::stdin().is_terminal()
    {
        args.insert("input".into(), read_value("-")?.into());
    }
    let names: Vec<String> =
        required_params(tool).into_iter().filter(|n| !args.contains_key(n)).map(|n| format!("--{n}")).collect();
    if !names.is_empty() {
        return Err(usage_error(format!(
            "{} needs {}; see `openidea-code help {}`",
            tool.name,
            names.join(", "),
            alias_of(&tool.name).unwrap_or(&tool.name)
        )));
    }
    Ok(Value::Object(args))
}

fn insert(args: &mut Map<String, Value>, name: &str, kind: &str, raw: String) -> Result<(), Failure> {
    let value = match kind {
        "integer" => {
            raw.parse::<i64>().map(Value::from).map_err(|_| usage_error(format!("--{name} takes a whole number")))?
        }
        "array" => {
            let list = args.entry(name).or_insert_with(|| Value::Array(Vec::new()));
            if let Some(list) = list.as_array_mut() {
                list.push(raw.into());
            }
            return Ok(());
        }
        "object" => {
            let (key, value) = raw.split_once('=').ok_or_else(|| usage_error(format!("--{name} takes key=value")))?;
            let map = args.entry(name).or_insert_with(|| Value::Object(Map::new()));
            if let Some(map) = map.as_object_mut() {
                map.insert(key.into(), value.into());
            }
            return Ok(());
        }
        _ => raw.into(),
    };
    args.insert(name.into(), value);
    Ok(())
}

fn print_output(output: &str, pretty: bool) {
    match serde_json::from_str::<Value>(output) {
        Ok(value) if pretty => println!("{}", serde_json::to_string_pretty(&value).unwrap_or_default()),
        _ => println!("{output}"),
    }
}

// --- the project and the host -------------------------------------------------------

/// The project: `--project`, else the Git root above the current folder, else the folder.
fn project_root(options: &Options) -> Result<PathBuf, Failure> {
    let start = match &options.project {
        Some(p) => p.clone(),
        None => std::env::current_dir().map_err(|e| usage_error(format!("no current folder: {e}")))?,
    };
    let start = dunce::canonicalize(&start).map_err(|e| usage_error(format!("{}: {e}", start.display())))?;
    if options.project.is_some() {
        return Ok(start);
    }
    Ok(start.ancestors().find(|a| a.join(".git").exists()).map_or(start.clone(), Path::to_path_buf))
}

/// The server's home, shared with `openidea-server`: the tools and language servers it installed.
fn server_home() -> PathBuf {
    let home = dirs::home_dir().unwrap_or_default();
    std::env::var_os("OPENIDEA_SERVER_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".openidea"))
}

fn init_process(base: &Path, level: &str) {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_env("OPENIDEA_LOG").unwrap_or_else(|_| level.into()))
        .init();
    ide_core::process::raise_open_file_limit();
    ide_core::shell_env::inherit_login_shell_env("openidea-code");
    let data_dir = base.join("data");
    ide_tools::extend_process_path(&data_dir);
    ide_sdk::java::add_jdk_root(&ide_tools::jdk::jdks_dir(&data_dir));
}

/// The command's home and the language definitions, with the user's own from its `config`.
fn open_home(base: &Path) -> Result<(Home, LanguageRegistry), Failure> {
    let home = Home::new(base).map_err(|e| Failure::Tool(e.message))?;
    let languages = LanguageRegistry::load(Some(&home.config_dir.join("languages")))
        .map_err(|e| Failure::Tool(format!("language definitions: {e}")))?;
    Ok((home, languages))
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime")
}

fn execute(options: &Options, tool: &str, args: Value) -> Result<i32, Failure> {
    let root = project_root(options)?;
    let base = server_home();
    #[cfg(unix)]
    if !options.no_daemon {
        let request = json!({ "tool": tool, "args": args });
        if let Some(reply) = daemon_request(&base, &root, &request) {
            return finish(reply, options, &root);
        }
        // The first call starts the daemon, so the next ones find the project warm.
        if start_daemon(&base, &root, DEFAULT_IDLE_MINUTES).is_ok()
            && let Some(reply) = daemon_request(&base, &root, &request)
        {
            return finish(reply, options, &root);
        }
    }
    init_process(&base, "warn");
    let (home, languages) = open_home(&base)?;
    let result = runtime().block_on(async {
        let session = Session::open(&home, &root, &languages, false).map_err(|e| Failure::Tool(e.message))?;
        let cancel = CancellationToken::new();
        let interrupt = cancel.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                interrupt.cancel();
            }
        });
        let result = session.call(tool, args, cancel).await;
        session.close().await;
        Ok::<_, Failure>(reply_of(result))
    })?;
    finish(result, options, &root)
}

fn reply_of(result: Result<String, IdeError>) -> Value {
    match result {
        Ok(output) => json!({ "ok": true, "output": output }),
        Err(e) => json!({ "ok": false, "error": e.message }),
    }
}

fn finish(reply: Value, options: &Options, root: &Path) -> Result<i32, Failure> {
    if reply["ok"].as_bool() == Some(true) {
        let output = reply["output"].as_str().unwrap_or("");
        let parsed = serde_json::from_str::<Value>(output).ok();
        // A tool that answers `ok: false` (a refused rename) prints why on stdout; still a failure.
        let refused = parsed.as_ref().is_some_and(|v| v["ok"] == false);
        match parsed {
            Some(value) if !options.full => {
                let value = ide_code::compact::compact(value, root);
                match ide_code::compact::text(&value).filter(|_| options.text) {
                    Some(text) => println!("{text}"),
                    None => print_output(&serde_json::to_string(&value).unwrap_or_default(), options.pretty),
                }
            }
            _ => print_output(output, options.pretty),
        }
        Ok(if refused { 1 } else { 0 })
    } else {
        Err(Failure::Tool(reply["error"].as_str().unwrap_or("the call failed").to_owned()))
    }
}

// --- the daemon ----------------------------------------------------------------------

#[cfg(not(unix))]
fn daemon(_: &Options, _: &[String]) -> Result<i32, Failure> {
    Err(usage_error("the daemon is available on macOS and Linux only; calls run in this process"))
}

#[cfg(not(unix))]
fn serve(_: &[String]) -> Result<i32, Failure> {
    daemon(&Options { project: None, pretty: false, no_daemon: true, full: false }, &[])
}

/// Sends one request to the project's daemon; `None` when no daemon answers.
#[cfg(unix)]
fn daemon_request(base: &Path, root: &Path, request: &Value) -> Option<Value> {
    use std::io::{BufRead, BufReader, Write};
    let mut stream = std::os::unix::net::UnixStream::connect(cli::socket_path(&base.join("data"), root)).ok()?;
    writeln!(stream, "{request}").ok()?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).ok()?;
    serde_json::from_str(&line).ok()
}

#[cfg(unix)]
fn daemon(options: &Options, args: &[String]) -> Result<i32, Failure> {
    let root = project_root(options)?;
    let base = server_home();
    let socket = cli::socket_path(&base.join("data"), &root);
    let running = || daemon_request(&base, &root, &json!({ "ping": true })).is_some();
    match args.first().map(String::as_str) {
        Some("start") => {
            let idle = match args.get(1..) {
                Some([flag, minutes]) if flag == "--idle-minutes" => {
                    minutes.parse::<u64>().map_err(|_| usage_error("--idle-minutes takes a whole number"))?
                }
                Some([]) => DEFAULT_IDLE_MINUTES,
                _ => return Err(usage_error("usage: openidea-code daemon start [--idle-minutes N]")),
            };
            if running() {
                println!("{}", json!({ "running": true, "project": root, "socket": socket }));
                return Ok(0);
            }
            let log = start_daemon(&base, &root, idle)?;
            println!("{}", json!({ "running": true, "project": root, "socket": socket, "log": log }));
            Ok(0)
        }
        Some("stop") => {
            let stopped = daemon_request(&base, &root, &json!({ "stop": true })).is_some();
            println!("{}", json!({ "stopped": stopped, "project": root }));
            Ok(0)
        }
        Some("status") => {
            println!("{}", json!({ "running": running(), "project": root, "socket": socket }));
            Ok(0)
        }
        _ => Err(usage_error("usage: openidea-code daemon start|stop|status")),
    }
}

/// Starts the daemon of `root` and waits until it answers; its log's path.
#[cfg(unix)]
fn start_daemon(base: &Path, root: &Path, idle: u64) -> Result<PathBuf, Failure> {
    let socket = cli::socket_path(&base.join("data"), root);
    let dir = socket.parent().expect("socket folder");
    std::fs::create_dir_all(dir).map_err(|e| Failure::Tool(format!("{}: {e}", dir.display())))?;
    let log = socket.with_extension("log");
    let stderr = std::fs::File::create(&log).map_err(|e| Failure::Tool(format!("{}: {e}", log.display())))?;
    let exe = std::env::current_exe().map_err(|e| Failure::Tool(e.to_string()))?;
    use std::os::unix::process::CommandExt;
    std::process::Command::new(exe)
        .arg("__serve")
        .arg(root)
        .arg(idle.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(stderr)
        .process_group(0)
        .spawn()
        .map_err(|e| Failure::Tool(format!("cannot start the daemon: {e}")))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while std::time::Instant::now() < deadline {
        if daemon_request(base, root, &json!({ "ping": true })).is_some() {
            return Ok(log);
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    Err(Failure::Tool(format!("the daemon did not start; see {}", log.display())))
}

/// The daemon itself: `__serve <root> <idle-minutes>`, started by `daemon start`.
#[cfg(unix)]
fn serve(args: &[String]) -> Result<i32, Failure> {
    use std::sync::Arc;
    let [root, idle] = args else {
        return Err(usage_error("usage: openidea-code __serve <root> <idle-minutes>"));
    };
    let root = PathBuf::from(root);
    let idle = std::time::Duration::from_secs(idle.parse::<u64>().unwrap_or(DEFAULT_IDLE_MINUTES).max(1) * 60);
    let base = server_home();
    // Two first calls at once each start one; the later one leaves.
    if daemon_request(&base, &root, &json!({ "ping": true })).is_some() {
        return Ok(0);
    }
    init_process(&base, "info");
    let (home, languages) = open_home(&base)?;
    runtime().block_on(async move {
        let session = Arc::new(Session::open(&home, &root, &languages, true).map_err(|e| Failure::Tool(e.message))?);
        let socket = cli::socket_path(&base.join("data"), session.root());
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(&socket)
            .map_err(|e| Failure::Tool(format!("cannot listen at {}: {e}", socket.display())))?;
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600));
        tracing::info!("openidea-code daemon for {} at {}", session.root().display(), socket.display());

        let state = Arc::new(DaemonState::default());
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(10));
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    tokio::spawn(answer(stream, session.clone(), state.clone()));
                }
                _ = state.stop.notified() => break,
                _ = tick.tick() => {
                    if state.in_flight.load(std::sync::atomic::Ordering::Acquire) == 0
                        && state.last_used.lock().elapsed() > idle
                    {
                        tracing::info!("idle; exiting");
                        break;
                    }
                }
            }
        }
        let _ = std::fs::remove_file(&socket);
        drop(listener);
        if let Ok(session) = Arc::try_unwrap(session) {
            session.close().await;
        }
        Ok(0)
    })
}

#[cfg(unix)]
struct DaemonState {
    stop: tokio::sync::Notify,
    in_flight: std::sync::atomic::AtomicUsize,
    last_used: parking_lot::Mutex<std::time::Instant>,
}

#[cfg(unix)]
impl Default for DaemonState {
    fn default() -> Self {
        Self {
            stop: tokio::sync::Notify::new(),
            in_flight: std::sync::atomic::AtomicUsize::new(0),
            last_used: parking_lot::Mutex::new(std::time::Instant::now()),
        }
    }
}

#[cfg(unix)]
async fn answer(stream: tokio::net::UnixStream, session: std::sync::Arc<Session>, state: std::sync::Arc<DaemonState>) {
    use std::sync::atomic::Ordering;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (read, mut write) = stream.into_split();
    let mut line = String::new();
    if BufReader::new(read).read_line(&mut line).await.is_err() {
        return;
    }
    let request: Value = serde_json::from_str(&line).unwrap_or_default();
    *state.last_used.lock() = std::time::Instant::now();
    let reply = if request["stop"] == true {
        state.stop.notify_one();
        json!({ "ok": true, "output": "" })
    } else if request["ping"] == true {
        json!({ "ok": true, "output": "" })
    } else if let Some(tool) = request["tool"].as_str() {
        state.in_flight.fetch_add(1, Ordering::AcqRel);
        let result = session.call(tool, request["args"].clone(), CancellationToken::new()).await;
        state.in_flight.fetch_sub(1, Ordering::AcqRel);
        *state.last_used.lock() = std::time::Instant::now();
        reply_of(result)
    } else {
        json!({ "ok": false, "error": "a request names a tool" })
    };
    let _ = write.write_all(format!("{reply}\n").as_bytes()).await;
}
