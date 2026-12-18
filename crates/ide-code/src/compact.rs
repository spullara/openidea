//! The CLI's compact form of a tool result, for agents that pay for every token: a position is
//! one `"at": "path:line:column"`, paths are relative to the project, `refs` lists each location
//! once, null fields are left out, and library URIs lose their long query. `--full` prints the
//! tools' own form; `--text` prints [`text`].
use serde_json::{Map, Value};
use std::path::Path;

/// `value` in compact form; paths under `root` become relative to it.
pub fn compact(value: Value, root: &Path) -> Value {
    let prefix = format!("{}/", root.to_string_lossy().trim_end_matches('/'));
    walk(value, &prefix)
}

fn walk(value: Value, prefix: &str) -> Value {
    match value {
        Value::String(s) if s.starts_with("jdt://") => Value::String(short_uris(&s)),
        Value::String(s) => Value::String(s.strip_prefix(prefix).map(str::to_owned).unwrap_or(s)),
        Value::Array(items) => Value::Array(items.into_iter().map(|v| walk(v, prefix)).collect()),
        Value::Object(map) => Value::Object(object(map, prefix)),
        other => other,
    }
}

fn object(mut map: Map<String, Value>, prefix: &str) -> Map<String, Value> {
    // A search, symbol or call item: filePath + 1-based start (and end) position.
    if let (Some(Value::String(path)), Some(line)) = (map.get("filePath").cloned(), map.get("startLine").cloned()) {
        let column = map.get("startColumn").cloned().unwrap_or(Value::Null);
        for key in ["filePath", "startLine", "startColumn", "endLine", "endColumn"] {
            map.remove(key);
        }
        map.insert("at".into(), Value::String(position(&path, &line, &column, prefix)));
        if let Some(text) = map.remove("lineText") {
            map.insert("text".into(), text);
        }
    }
    // A reference location: path + range.start (already 1-based).
    if let (Some(Value::String(path)), Some(start)) =
        (map.get("path").cloned(), map.get("range").and_then(|r| r.get("start")).cloned())
    {
        map.remove("path");
        map.remove("range");
        map.insert("at".into(), Value::String(position(&path, &start["line"], &start["col"], prefix)));
    }
    // `classified` repeats `locations` when the server classified none of them.
    if map.get("classified").and_then(Value::as_array).is_some_and(|items| items.iter().all(unclassified)) {
        map.remove("classified");
    }
    // Hover documentation links to project files and library classes.
    if let Some(Value::String(doc)) = map.get_mut("documentation") {
        *doc = short_uris(&doc.replace(&format!("file://{prefix}"), "").replace(prefix, ""));
    }
    let mut map: Map<String, Value> =
        map.into_iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k, walk(v, prefix))).collect();
    // A located line's indentation costs tokens and says nothing.
    if map.contains_key("at")
        && let Some(Value::String(text)) = map.get_mut("text")
    {
        let trimmed = text.trim_start();
        if trimmed.len() != text.len() {
            *text = trimmed.to_owned();
        }
    }
    // A detail the line already shows (rust-analyzer's signatures).
    if let (Some(Value::String(detail)), Some(Value::String(text))) = (map.get("detail"), map.get("text"))
        && text.starts_with(detail.trim())
    {
        map.remove("detail");
    }
    // A call site at the item's own position (jdtls's callers) repeats it.
    if let (Some(Value::String(at)), Some(Value::Array(sites))) = (map.get("at"), map.get("callSites"))
        && let [site] = sites.as_slice()
        && site.get("at").and_then(Value::as_str) == Some(at.as_str())
    {
        map.remove("callSites");
    }
    map
}

/// `text` with the query of each `jdt://` URI left out: an encoded path to the library that
/// is most of its length, and nothing a reader needs.
fn short_uris(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("jdt://") {
        out.push_str(&rest[..at]);
        let uri = &rest[at..];
        let end = uri.find(|c: char| c.is_whitespace() || matches!(c, ')' | '"' | '>' | ']')).unwrap_or(uri.len());
        let kept = uri[..end].find('?').unwrap_or(end);
        out.push_str(&uri[..kept]);
        rest = &uri[end..];
    }
    out.push_str(rest);
    out
}

/// The compact `value` as lines of text, one per listed item, like `grep -n`:
/// `path:line:column  name  text`, nested call sites indented below their item, then a
/// `#` line with the list's counts. `None` when `value` lists nothing.
pub fn text(value: &Value) -> Option<String> {
    let map = value.as_object()?;
    let mut out = String::new();
    if let Some(root) = map.get("root") {
        out.push_str(&format!("# root {}\n", line(root)));
    }
    let mut listed = false;
    for key in ["items", "locations", "actions", "files", "editedFiles"] {
        if let Some(Value::Array(items)) = map.get(key) {
            listed = true;
            for item in items {
                out.push_str(&line(item));
                out.push('\n');
                for site in item.get("callSites").and_then(Value::as_array).into_iter().flatten() {
                    out.push_str(&format!("    {}\n", line(site)));
                }
            }
        }
    }
    if let Some(Value::String(diff)) = map.get("diff") {
        listed = true;
        out.push_str(diff);
        if !diff.ends_with('\n') {
            out.push('\n');
        }
    }
    if !listed {
        return None;
    }
    let rest: Vec<String> = map
        .iter()
        .filter(|(k, v)| {
            !matches!(k.as_str(), "root" | "items" | "locations" | "actions" | "files" | "editedFiles" | "diff")
                && !v.is_array()
        })
        .map(|(k, v)| format!("{k}={}", scalar(v)))
        .collect();
    if !rest.is_empty() {
        out.push_str(&format!("# {}\n", rest.join(" ")));
    }
    Some(out.trim_end().to_owned())
}

/// One item: its position, its name (with its container), its other plain fields, and its
/// line of text last.
fn line(item: &Value) -> String {
    let Some(map) = item.as_object() else { return scalar(item) };
    let mut parts: Vec<String> = Vec::new();
    if let Some(location) = map.get("location") {
        parts.push(line(location));
    }
    for key in ["at", "n", "title", "name"] {
        if let Some(value) = map.get(key) {
            parts.push(scalar(value));
        }
    }
    if let Some(container) = map.get("container") {
        parts.push(format!("({})", scalar(container)));
    }
    const SHOWN: &[&str] = &["location", "at", "n", "title", "name", "container", "text", "callSites"];
    for (key, value) in map {
        if SHOWN.contains(&key.as_str()) || value.is_array() || value.is_object() {
            continue;
        }
        match key.as_str() {
            "callSiteCount" => parts.push(format!("({} call sites)", scalar(value))),
            "disabled" => parts.push(format!("[disabled: {}]", scalar(value))),
            _ => parts.push(scalar(value)),
        }
    }
    if let Some(text) = map.get("text") {
        parts.push(scalar(text).trim().to_owned());
    }
    parts.retain(|p| !p.is_empty());
    parts.join("  ")
}

fn scalar(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn unclassified(item: &Value) -> bool {
    item["kind"] == "unknown" && item["access"] == "unknown" && item["text"].is_null()
}

fn position(path: &str, line: &Value, column: &Value, prefix: &str) -> String {
    let path = path.strip_prefix(prefix).unwrap_or(path);
    match column {
        Value::Null => format!("{path}:{line}"),
        column => format!("{path}:{line}:{column}"),
    }
}
