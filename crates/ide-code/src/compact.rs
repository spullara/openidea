//! The CLI's compact form of a tool result, for agents that pay for every token: a position is
//! one `"at": "path:line:column"`, paths are relative to the project, `refs` lists each location
//! once, and null fields are left out. `--full` prints the tools' own form.
use serde_json::{Map, Value};
use std::path::Path;

/// `value` in compact form; paths under `root` become relative to it.
pub fn compact(value: Value, root: &Path) -> Value {
    let prefix = format!("{}/", root.to_string_lossy().trim_end_matches('/'));
    walk(value, &prefix)
}

fn walk(value: Value, prefix: &str) -> Value {
    match value {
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
    map.into_iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k, walk(v, prefix))).collect()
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
