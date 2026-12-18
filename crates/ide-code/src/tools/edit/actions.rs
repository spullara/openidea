//! `code_actions`: the refactorings and quick fixes a language server offers at a position or
//! range (extract method or variable, inline, add import, implement methods…), listed, then
//! applied by number or title with a unified diff of what changed.

use super::diff::{ChangedFileText, MAX_DIFF_LINES, build_unified_diff};
use super::open_document;
use crate::project::blocking;
use crate::tool::{Call, CallTool as Tool, Output, Param, ParamType};
use ide_core::{DocId, FileEdit, IdeError, IdeResult, Pos, Range, WorkspaceEdit};
use ide_lsp::types::CodeAction;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub(super) fn code_actions() -> Tool {
    Tool::new(
        "code_actions",
        "Lists the refactorings and quick fixes the language server offers at a position or range: extract method, \
variable or constant, inline, convert, add an import, implement methods, fix a compile error. Select code with \
endLine/endColumn to extract it. Without `apply` it lists them, numbered; `apply` with a number or the exact \
title runs one and returns a unified diff of the changed files (`preview` shows the diff and changes nothing). \
Positions are 1-based UTF-16; the range end is exclusive.",
        run,
    )
    .write()
    .param(Param::required("filePath", ParamType::String, "Path relative to the project root"))
    .param(Param::required("line", ParamType::Integer, "1-based line"))
    .param(Param::required("column", ParamType::Integer, "1-based UTF-16 column"))
    .param(Param::optional("endLine", ParamType::Integer, "1-based line where the selection ends (default: line)"))
    .param(Param::optional(
        "endColumn",
        ParamType::Integer,
        "1-based UTF-16 column where the selection ends, exclusive (default: column)",
    ))
    .param(Param::optional(
        "kind",
        ParamType::String,
        "Only actions of this kind or below it, e.g. refactor, refactor.extract, refactor.inline, quickfix",
    ))
    .param(Param::optional("apply", ParamType::String, "The number or the exact title of the action to run"))
    .param(Param::optional(
        "name",
        ParamType::String,
        "With apply of an extract action: the name of the new method, variable, field or constant, instead of the \
server's (`extracted`); renamed with rename_refactoring's checks",
    ))
    .param(Param::optional(
        "preview",
        ParamType::Boolean,
        "With apply: return the diff and change nothing (actions the server runs as a command cannot be previewed)",
    ))
}

async fn run(call: Call) -> IdeResult<Output> {
    let path = call.resolve_readable(&call.str("filePath")?).await?;
    let applying = call.opt_str("apply")?;
    if applying.is_some() {
        call.check_writable(&path).await?;
    }
    let (project, p) = (call.project().clone(), path.clone());
    let (doc, transient) = blocking(move || {
        project.documents.on_disk_changed(std::slice::from_ref(&p));
        open_document(&project, &p)
    })
    .await?;
    let result = actions(&call, &path, doc, applying).await;
    if transient {
        call.project().documents.close(doc);
    }
    result
}

async fn actions(call: &Call, path: &Path, doc: DocId, applying: Option<String>) -> IdeResult<Output> {
    let text = call.project().documents.text_snapshot(doc)?.text;
    let start = position(&text, call.opt_i64("line")?, call.opt_i64("column")?)?;
    let end = match (call.opt_i64("endLine")?, call.opt_i64("endColumn")?) {
        (None, None) => start,
        (line, column) => position(&text, line.or(Some(start.line as i64 + 1)), column)?,
    };
    if end < start {
        return Err(IdeError::invalid("the selection ends before it starts"));
    }
    let kind = call.opt_str("kind")?.filter(|k| !k.is_empty());
    let request = crate::tool::request_id();
    let only = kind.iter().cloned().collect();
    let query = tokio::select! {
        r = call.backend().code_action_query(request, doc, Range::new(start, end), only) => r?,
        _ = call.cancel.cancelled() => {
            call.backend().cancel_request(request);
            return Err(IdeError::cancelled());
        }
    };
    let offered: Vec<CodeAction> = query
        .actions
        .into_iter()
        .filter(|a| {
            kind.as_deref()
                .is_none_or(|k| a.kind.as_deref().is_some_and(|ak| ak == k || ak.starts_with(&format!("{k}."))))
        })
        .collect();
    let Some(wanted) = applying else {
        let listed: Vec<Value> = offered
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let mut item = json!({ "n": i + 1, "title": a.title });
                if let Some(kind) = &a.kind {
                    item["kind"] = kind.clone().into();
                }
                if let Some(reason) = &a.disabled_reason {
                    item["disabled"] = reason.clone().into();
                }
                item
            })
            .collect();
        return Output::json(json!({ "actions": listed }));
    };
    let action = choose(offered, &wanted)?;
    if let Some(reason) = &action.disabled_reason {
        return Err(IdeError::invalid(format!("{}: {reason}", action.title)));
    }
    let title = action.title.clone();
    let action = call.backend().resolve_code_action(doc, action).await?;
    let preview = call.flag("preview", false)?;
    let files = action.edit.as_ref().map(edited_files).unwrap_or_default();
    let read = |paths: Vec<PathBuf>| {
        let project = call.project().clone();
        blocking(move || Ok(paths.into_iter().map(|p| (project.text_of(&p).ok(), p)).collect::<Vec<_>>()))
    };
    let before = read(files.clone()).await?;
    // Where the extracted code started, once the action's edits are in.
    let new_symbol_at = action.edit.as_ref().map_or(start, |e| map_position(start, &super::edits_for(e, path)));
    if preview {
        let Some(edit) = &action.edit else {
            return Err(IdeError::invalid(format!(
                "{title}: the server runs this action as a command; it cannot be previewed"
            )));
        };
        let changed = before
            .into_iter()
            .map(|(text, p)| {
                let after = previewed(edit, &p, text.as_deref());
                ChangedFileText { path: call.display(&p), before: text, after }
            })
            .collect::<Vec<_>>();
        return report(&title, &changed, false);
    }
    // Server commands edit open documents through `workspace/applyEdit`; their files are the
    // documents left unsaved, compared with the disk.
    call.backend().apply_code_action(doc, action).await?;
    let project = call.project().clone();
    let before = blocking(move || {
        let mut before = before;
        for d in project.documents.open_documents() {
            if !project.documents.is_dirty(d).unwrap_or(false) {
                continue;
            }
            let (p, _) = project.documents.identity(d)?;
            if !before.iter().any(|(_, known)| *known == p) {
                let disk = project.documents.load_file(&p).ok();
                before.push((disk.map(|t| ide_text::normalize_line_endings(&t.text).into_owned()), p));
            }
        }
        project.documents.save_all()?;
        Ok(before)
    })
    .await?;
    let mut out = serde_json::Map::new();
    if let Some(name) = call.opt_str("name")?.filter(|n| !n.is_empty()) {
        let renamed = rename_new_symbol(call, path, (&text, start, end), new_symbol_at, &name).await?;
        out.insert("rename".into(), renamed);
    }
    let project = call.project().clone();
    let changed = blocking(move || {
        Ok(before
            .into_iter()
            .filter_map(|(text, p)| {
                let after = project.text_of(&p).ok();
                (after != text).then_some((p, text, after))
            })
            .collect::<Vec<_>>())
    })
    .await?;
    let changed: Vec<ChangedFileText> = changed
        .into_iter()
        .map(|(p, before, after)| ChangedFileText { path: call.display(&p), before, after })
        .collect();
    let Value::Object(report) = report_value(&title, &changed, true) else { unreachable!() };
    out.extend(report);
    Output::json(out)
}

/// Renames the symbol an extraction put where the extracted code was to `name`, with the
/// rename tool and its checks; that tool's answer. The symbol is on the line that still has
/// the text around the selection, nearest to `near`, between that text.
async fn rename_new_symbol(
    call: &Call,
    path: &Path,
    (old, start, end): (&str, Pos, Pos),
    near: Pos,
    name: &str,
) -> IdeResult<Value> {
    let old_lines: Vec<&str> = old.split('\n').collect();
    let utf16 = |line: &str| line.encode_utf16().collect::<Vec<u16>>();
    let first = utf16(old_lines.get(start.line as usize).copied().unwrap_or(""));
    let last = utf16(old_lines.get(end.line as usize).copied().unwrap_or(""));
    let prefix = &first[..(start.col as usize).min(first.len())];
    let suffix = &last[(end.col as usize).min(last.len())..];
    let text = call.project().text_of(path)?;
    let found = text
        .split('\n')
        .enumerate()
        .filter_map(|(i, line)| {
            let units = utf16(line);
            let fits =
                units.len() > prefix.len() + suffix.len() && units.starts_with(prefix) && units.ends_with(suffix);
            fits.then(|| (i, String::from_utf16_lossy(&units[prefix.len()..units.len() - suffix.len()])))
        })
        .min_by_key(|(i, _)| (*i as i64 - near.line as i64).abs());
    let word: String = found
        .as_ref()
        .map(|(_, middle)| middle.chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$').collect())
        .unwrap_or_default();
    let (Some((line, _)), false) = (found, word.is_empty()) else {
        return Ok(
            json!({ "ok": false, "hint": "the new symbol was not found where the code was; rename it with rename" }),
        );
    };
    if word == name {
        return Ok(name.into());
    }
    let at = Pos::new(line as u32, start.col);
    let args = json!({
        "pathInProject": call.display(path),
        "symbolName": word,
        "newName": name,
        "line": at.line + 1,
        "column": at.col + 1,
    });
    let rename = super::rename::rename_refactoring();
    let renamed = Call {
        client: call.client.clone(),
        tool: rename.metadata.name.clone(),
        project: call.project.clone(),
        args,
        cancel: call.cancel.clone(),
    };
    let out = (rename.handler)(renamed).await?;
    let answer: Value = serde_json::from_str(&out.0).unwrap_or(Value::String(out.0));
    // Done: what was renamed is all there is to say; otherwise the rename tool's whole answer.
    Ok(if answer["applied"] == true { format!("{word} -> {name}").into() } else { answer })
}

fn report(title: &str, changed: &[ChangedFileText], applied: bool) -> IdeResult<Output> {
    Output::json(report_value(title, changed, applied))
}

fn report_value(title: &str, changed: &[ChangedFileText], applied: bool) -> Value {
    let diff = build_unified_diff(changed, MAX_DIFF_LINES);
    let files: Vec<&str> = changed.iter().map(|c| c.path.as_str()).collect();
    json!({ "applied": applied, "action": title, "files": files, "diff": diff })
}

/// The action numbered `wanted` (1-based) or titled so; a title that is not exact must match
/// exactly one action, ignoring case.
fn choose(mut offered: Vec<CodeAction>, wanted: &str) -> IdeResult<CodeAction> {
    let wanted = wanted.trim();
    if let Ok(n) = wanted.parse::<usize>() {
        return match n {
            1.. if n <= offered.len() => Ok(offered.swap_remove(n - 1)),
            _ => Err(IdeError::invalid(format!("no action {n}: {} offered here", offered.len()))),
        };
    }
    if let Some(i) = offered.iter().position(|a| a.title == wanted) {
        return Ok(offered.swap_remove(i));
    }
    let lower = wanted.to_lowercase();
    let matching: Vec<usize> =
        (0..offered.len()).filter(|i| offered[*i].title.to_lowercase().contains(&lower)).collect();
    match matching.as_slice() {
        [i] => Ok(offered.swap_remove(*i)),
        [] => Err(IdeError::not_found(format!(
            "no action titled {wanted:?}; offered: {}",
            offered.iter().map(|a| format!("{:?}", a.title)).collect::<Vec<_>>().join(", ")
        ))),
        many => Err(IdeError::invalid(format!(
            "{wanted:?} matches {} actions: {}",
            many.len(),
            many.iter().map(|i| format!("{:?}", offered[*i].title)).collect::<Vec<_>>().join(", ")
        ))),
    }
}

/// `pos` after `edits`: those before it shift it; one at or after it does not.
fn map_position(pos: Pos, edits: &[ide_core::TextEdit]) -> Pos {
    let mut edits: Vec<&ide_core::TextEdit> =
        edits.iter().filter(|e| e.range.end <= pos && e.range.start < pos).collect();
    edits.sort_by_key(|e| e.range.start);
    let (mut line_shift, mut col): (i64, u32) = (0, pos.col);
    // The column only moves for edits ending on the position's line, the last of them last.
    for edit in &edits {
        let added = edit.new_text.matches('\n').count() as i64;
        line_shift += added - (edit.range.end.line - edit.range.start.line) as i64;
    }
    if let Some(last) = edits.iter().rev().find(|e| e.range.end.line == pos.line) {
        let tail = last.new_text.rsplit('\n').next().unwrap_or("").encode_utf16().count() as u32;
        // Earlier edits on the same line, ending before `last` starts, moved `last` too.
        let before: i64 = edits
            .iter()
            .filter(|e| e.range.end.line == pos.line && e.range.end <= last.range.start && !e.new_text.contains('\n'))
            .map(|e| e.new_text.encode_utf16().count() as i64 - (e.range.end.col - e.range.start.col) as i64)
            .sum();
        let lead = if last.new_text.contains('\n') { 0 } else { (last.range.start.col as i64 + before).max(0) as u32 };
        col = lead + tail + (pos.col - last.range.end.col);
    }
    Pos::new((pos.line as i64 + line_shift).max(0) as u32, col)
}

/// The files `edit` creates or changes, in order, once each.
fn edited_files(edit: &WorkspaceEdit) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for file in &edit.files {
        let path = match file {
            FileEdit::Edit { path, .. } | FileEdit::Create { path, .. } => path.0.clone(),
            _ => continue,
        };
        if !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

/// `text` of `path` with `edit`'s changes to it.
fn previewed(edit: &WorkspaceEdit, path: &Path, text: Option<&str>) -> Option<String> {
    let mut doc = ide_text::Document::new(text.unwrap_or(""));
    let edits = super::edits_for(edit, path);
    doc.apply_edits(&edits).ok()?;
    Some(doc.text())
}

/// The 0-based position of 1-based `line` and `column` in `text`.
fn position(text: &str, line: Option<i64>, column: Option<i64>) -> IdeResult<Pos> {
    let (Some(line), Some(column)) = (line, column) else {
        return Err(IdeError::invalid("a position needs a line and a column"));
    };
    if line < 1 || column < 1 || line > u32::MAX as i64 || column > u32::MAX as i64 {
        return Err(IdeError::invalid("line and column must be positive 1-based positions"));
    }
    let row = text.split('\n').nth((line - 1) as usize).ok_or_else(|| IdeError::invalid("line is out of bounds"))?;
    if column as usize > row.encode_utf16().count() + 1 {
        return Err(IdeError::invalid("column is out of bounds"));
    }
    Ok(Pos::new((line - 1) as u32, (column - 1) as u32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ide_core::TextEdit;

    fn edit(l1: u32, c1: u32, l2: u32, c2: u32, text: &str) -> TextEdit {
        TextEdit { range: Range::new(Pos::new(l1, c1), Pos::new(l2, c2)), new_text: text.into() }
    }

    #[test]
    fn positions_follow_the_edits_before_them() {
        let at = Pos::new(10, 20);
        // Extract method: the selection is replaced, the method goes below.
        let replaced = [edit(10, 20, 10, 40, "extracted(clock)"), edit(30, 0, 30, 0, "\n  long extracted() {}\n")];
        assert_eq!(map_position(at, &replaced), at);
        // Extract variable: a declaration line goes in above, on the same line's indentation.
        let declared = [edit(10, 8, 10, 8, "String id = x;\n        "), edit(10, 20, 10, 40, "id")];
        assert_eq!(map_position(at, &declared), Pos::new(11, 20));
        // An earlier edit on the same line moves the column.
        assert_eq!(map_position(at, &[edit(10, 2, 10, 5, "a")]), Pos::new(10, 18));
        // Lines removed above.
        assert_eq!(map_position(at, &[edit(2, 0, 5, 0, "")]), Pos::new(7, 20));
    }
}
