//! File move / rename refactoring: reference updates from the language
//! servers, the move itself (one undoable step) and its undo.
use crate::Host;
use ide_command::command;

use ide_core::{FileEdit, IdeResult, IpcPath, Range, RequestId, WorkspaceEdit};
use ide_language::Syntax;
use ide_lsp::types::FileRenameEdits;
use ide_workspace::Documents;
use ide_workspace::file_moves::read_text;
use ide_workspace::{FileMove, UndoOutcome};
use parking_lot::Mutex;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use super::blocking;
pub(crate) use ide_code::moves::{is_python, pairs, python_import_edits, python_module, python_package};

/// Tells the version control backend of each destination about the moves: a checkout
/// (Subversion) records them so history follows the files, Git moves their index entries when
/// both ends are in the same repository (a nested one owns its files, not the enclosing one).
/// `companions` (a Unity asset's `.meta`) reach Git only. With `only`, Git moves just the entries
/// at those paths. Returns where Git's entries went.
pub(crate) fn record_moves(
    project: &crate::Project,
    moves: &[(PathBuf, PathBuf)],
    companions: &[(PathBuf, PathBuf)],
    only: Option<&HashSet<PathBuf>>,
) -> HashSet<PathBuf> {
    let mut moved = HashSet::new();
    let all = moves.iter().map(|m| (m, false)).chain(companions.iter().map(|m| (m, true)));
    for ((from, to), companion) in all {
        let source = project.with_backend_of(from, |r| Ok(r.root().to_path_buf())).ok();
        let Ok(recorded) = project.with_backend_of(to, |r| {
            Ok(match r.as_git() {
                Some(git) if project.is_trusted() && source.as_deref() == Some(r.root()) => {
                    git.move_index_entries(from, to, only)
                }
                Some(_) => Ok(Vec::new()),
                None if companion => Ok(Vec::new()),
                None => r.file_moved(from, to).map(|()| Vec::new()),
            })
        }) else {
            continue;
        };
        match recorded {
            Ok(paths) => moved.extend(paths),
            Err(e) => {
                tracing::warn!("vcs file_moved {} → {}: {e}", from.display(), to.display());
                project.sink.emit(ide_core::IdeEvent::Notify {
                    level: ide_core::event::NotifyLevel::Error,
                    title: "Could not update version control for the moved files".into(),
                    body: Some(e.message),
                });
            }
        }
    }
    moved
}

/// The files that go along with `moves` (a Unity asset's `.meta`), read before the move.
pub(crate) fn companions(moves: &[FileMove]) -> Vec<(PathBuf, PathBuf)> {
    let expanded = ide_workspace::file_ops::expand_moves(moves).unwrap_or_default();
    let primary = pairs(moves);
    pairs(&expanded).into_iter().filter(|m| !primary.iter().any(|o| o.0 == m.0)).collect()
}

/// `workspace/willRenameFiles` on every interested server (before the move), plus the
/// Python import updates the IDE makes itself. Cancellable.
#[command(trust = always)]
pub async fn refactor_file_move_edits(
    host: &Host,
    window: &str,
    request: RequestId,
    moves: Vec<FileMove>,
) -> IdeResult<FileRenameEdits> {
    let project = host.project(window)?;
    let token = host.begin_request(request);
    let syntax = host.syntax();
    let result = async {
        let mut result = project.lsp.will_rename_files(&pairs(&moves), token.clone()).await?;
        blocking(move || {
            // basedpyright has no `workspace/willRenameFiles`; a Python server that answered wins.
            if !result.edit.files.iter().any(|f| matches!(f, FileEdit::Edit { path, .. } if is_python(path))) {
                let python = python_import_edits(
                    &project.root,
                    &project.roots(),
                    &project.exclude_globs(),
                    &project.documents,
                    &syntax,
                    &moves,
                    &|| token.is_cancelled(),
                );
                result.edit.files.extend(python.files);
            }
            if token.is_cancelled() {
                return Err(ide_core::IdeError::cancelled());
            }
            project.documents.prepare_workspace_edit(&mut result.edit)?;
            Ok(result)
        })
        .await
    }
    .await;
    host.end_request(request);
    result
}

/// Applies `edit` (from [`refactor_file_move_edits`], possibly empty), moves the
/// files and notifies the servers. Returns the id for [`refactor_undo_file_move`].
#[command(trust = always)]
pub async fn refactor_move_files(
    host: &Host,
    window: &str,
    moves: Vec<FileMove>,
    edit: WorkspaceEdit,
    label: String,
) -> IdeResult<u32> {
    let project = host.project(window)?;
    let p = project.clone();
    let moved = moves.clone();
    let primary = pairs(&moves);
    let companions = companions(&moves);
    let id = blocking(move || {
        let apply = |e: &WorkspaceEdit| p.documents.apply_file_move_edits(e);
        p.moves.perform(&p.documents, Some(&p.history), &moved, &edit, &label, &apply)
    })
    .await?;
    let p = project.clone();
    blocking(move || {
        let moved = record_moves(&p, &primary, &companions, None);
        let mut index_moves = p.index_moves.lock();
        index_moves.insert(id, moved);
        index_moves.retain(|id, _| p.moves.can_undo(*id));
        Ok(())
    })
    .await?;
    project.lsp.did_rename_files(&pairs(&moves));
    Ok(id)
}

/// Undoes a file move: moves back and reverts the reference updates.
#[command(trust = always)]
pub async fn refactor_undo_file_move(host: &Host, window: &str, id: u32) -> IdeResult<UndoOutcome> {
    let project = host.project(window)?;
    let p = project.clone();
    let outcome = blocking(move || {
        let outcome = p.moves.undo(&p.documents, id)?;
        // The moves made to take them back (`from` is where the refactoring put the file). Only
        // the index entries the refactoring carried go back: one already at `from` stays.
        let carried = p.index_moves.lock().remove(&id).unwrap_or_default();
        record_moves(&p, &pairs(&outcome.moves), &[], Some(&carried));
        Ok(outcome)
    })
    .await?;
    project.lsp.did_rename_files(&pairs(&outcome.moves));
    Ok(outcome)
}

/// "Search in comments and strings": textual occurrences of the moved files'
/// names, qualified names and paths (before the move). Cancellable.
#[command(trust = always)]
pub async fn refactor_file_move_text_edits(
    host: &Host,
    window: &str,
    request: RequestId,
    moves: Vec<FileMove>,
) -> IdeResult<WorkspaceEdit> {
    let project = host.project(window)?;
    let token = host.begin_request(request);
    let cancel = token.clone();
    let result = blocking(move || {
        let replacements = ide_workspace::text_refs::move_replacements(&project.root, &project.roots(), &moves);
        let mut edit = ide_workspace::text_refs::find_text_occurrences(
            &project.root,
            &project.exclude_globs(),
            &replacements,
            &|| cancel.is_cancelled(),
        );
        if cancel.is_cancelled() {
            return Err(ide_core::IdeError::cancelled());
        }
        project.documents.prepare_workspace_edit(&mut edit)?;
        Ok(edit)
    })
    .await;
    host.end_request(request);
    result
}

/// A comment or string match added to a rename, with its line for the preview.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct PythonMention {
    pub path: IpcPath,
    pub range: Range,
    pub line: String,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, specta::Type)]
pub struct PythonMentionEdits {
    /// The server's edit with the mentions merged in.
    pub edit: WorkspaceEdit,
    /// What was merged in, so the preview can show and drop each one.
    pub mentions: Vec<PythonMention>,
}

/// Rename's "Search in comments and strings" for Python: adds the whole-word mentions of
/// `old_name` to the server's rename `edit`, so they preview, apply and undo with it. A local
/// symbol or parameter is searched in its function, anything else in the project's Python files.
#[command(trust = always)]
pub async fn refactor_python_mention_edits(
    host: &Host,
    window: &str,
    request: RequestId,
    old_name: String,
    new_name: String,
    edit: WorkspaceEdit,
) -> IdeResult<PythonMentionEdits> {
    let project = host.project(window)?;
    let syntax = host.syntax().clone();
    let token = host.begin_request(request);
    let cancel = token.clone();
    let result = blocking(move || {
        let mut edit = edit;
        let found = python_mention_edits(
            &project.root,
            &project.exclude_globs(),
            &project.documents,
            &syntax,
            &old_name,
            &edit,
            &|| cancel.is_cancelled(),
        );
        if cancel.is_cancelled() {
            return Err(ide_core::IdeError::cancelled());
        }
        let mut mentions = Vec::new();
        for file in found {
            let path = IpcPath::from(file.path);
            let mut existing = edit.files.iter_mut().find_map(|f| match f {
                FileEdit::Edit { path: p, edits, .. } if **p == *path => Some(edits),
                _ => None,
            });
            let lines: Vec<&str> = file.text.split('\n').collect();
            let mut added = Vec::new();
            for range in file.ranges {
                // The server may have renamed it already (`__all__`, a quoted annotation).
                let renamed = existing
                    .as_ref()
                    .is_some_and(|e| e.iter().any(|e| e.range.start < range.end && range.start < e.range.end));
                if !renamed {
                    let line = lines.get(range.start.line as usize).copied().unwrap_or_default().to_owned();
                    mentions.push(PythonMention { path: path.clone(), range, line });
                    added.push(ide_core::TextEdit { range, new_text: new_name.clone() });
                }
            }
            if added.is_empty() {
                continue;
            }
            match &mut existing {
                Some(existing) => existing.extend(added),
                None => edit.files.push(FileEdit::Edit { path, edits: added, version: None }),
            }
            // Apply refuses when a searched file changed after it was read.
            edit.preconditions.extend(file.preconditions);
        }
        Ok(PythonMentionEdits { edit, mentions })
    })
    .await;
    host.end_request(request);
    result
}

struct Mentions {
    path: PathBuf,
    text: String,
    ranges: Vec<Range>,
    /// Captured before `text` was read.
    preconditions: Vec<ide_core::WorkspaceEditPrecondition>,
}

fn python_mention_edits(
    root: &Path,
    excludes: &[String],
    documents: &Documents,
    syntax: &Syntax,
    old: &str,
    edit: &WorkspaceEdit,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Vec<Mentions> {
    let renamed: Vec<(PathBuf, Vec<Range>)> = edit
        .files
        .iter()
        .filter_map(|f| match f {
            FileEdit::Edit { path, edits, .. } => Some((path.to_path_buf(), edits.iter().map(|e| e.range).collect())),
            _ => None,
        })
        .collect();
    if old.is_empty() || !renamed.iter().any(|(path, _)| is_python(path)) {
        return Vec::new();
    }
    let local: Vec<(PathBuf, Vec<Range>)> = renamed
        .iter()
        .filter(|(path, _)| is_python(path))
        .filter_map(|(path, ranges)| {
            let text = read_text(documents, path).ok()?;
            let scopes = syntax.python_rename_scope(&text, old, ranges, renamed.len() == 1);
            (!scopes.is_empty()).then(|| (path.clone(), scopes))
        })
        .collect();
    let Ok(real_root) = dunce::canonicalize(root) else { return Vec::new() };
    let found: Mutex<Vec<Mentions>> = Mutex::new(Vec::new());
    let search = |path: &Path, within: &[Range]| {
        // A symlink may lead out of the project.
        if !dunce::canonicalize(path).is_ok_and(|p| p.starts_with(&real_root)) {
            return;
        }
        // Cheap look first: most files never mention the name.
        let mentions = match documents.text_of(path) {
            Some(text) => text.contains(old),
            None => std::fs::read(path).is_ok_and(|b| String::from_utf8_lossy(&b).contains(old)),
        };
        if !mentions {
            return;
        }
        let mut guard = WorkspaceEdit {
            files: vec![FileEdit::Edit { path: path.into(), edits: Vec::new(), version: None }],
            ..Default::default()
        };
        if documents.prepare_workspace_edit(&mut guard).is_err() {
            return;
        }
        let Ok(text) = read_text(documents, path) else { return };
        let ranges = syntax.python_mentions(&text, old, within);
        if !ranges.is_empty() {
            let preconditions = guard.preconditions;
            found.lock().push(Mentions { path: path.to_path_buf(), text, ranges, preconditions });
        }
    };
    if local.is_empty() {
        ide_vfs::walk_files(root, excludes, |path| {
            if !cancelled() && is_python(path) {
                search(path, &[]);
            }
        });
    } else {
        for (path, scopes) in &local {
            search(path, scopes);
        }
    }
    let mut files = found.into_inner();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    files
}

ide_command::domain!(
    refactor:
    refactor_file_move_edits,
    refactor_file_move_text_edits,
    refactor_move_files,
    refactor_python_mention_edits,
    refactor_undo_file_move,
);
