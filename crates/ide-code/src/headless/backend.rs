//! The tools' requests answered from a headless project's own parts: its language servers,
//! syntax trees, index and documents.

use super::Headless;
use crate::formatter::{FormatEnv, NoHooks};
use crate::project::{Backend, BoxFuture, OnFile, blocking};
use crate::setup;
use ide_core::error::ErrorKind;
use ide_core::{
    DocId, FileEdit, FileMove, IdeError, IdeResult, Location, OutlineItem, Pos, Range, RequestId, TextEdit,
    WorkspaceEdit,
};
use ide_lsp::types::{
    CallHierarchy, CodeAction, CodeActionQuery, FileRenameEdits, FormatOptions, GotoKind, HierarchyDirection,
    HierarchyItem, References, Renamed, WorkspaceSymbol,
};
use ide_search::{SearchQuery, SearchScope, SearchSummary};
use ide_syntax::IdentifierOccurrence;
use ide_vfs::FileEntry;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const ORGANIZE_IMPORTS: &str = "source.organizeImports";

impl Headless {
    fn format_env(&self) -> FormatEnv {
        FormatEnv {
            root: self.root.clone(),
            languages: self.languages.clone(),
            settings: self.settings.clone(),
            documents: self.documents.clone(),
            lsp: self.lsp.clone(),
            trusted: true,
            local_data_dir: self.home.data_dir.clone(),
            data_dir: self.home.data_dir.clone(),
            syntax: self.syntax.clone(),
            sink: self.sink.clone(),
            hooks: Arc::new(NoHooks),
        }
    }

    /// `work` under `request`: cancelled by [`Backend::cancel_request`] until it ends.
    async fn requested<T>(
        &self,
        request: RequestId,
        work: impl AsyncFnOnce(ide_core::CancellationToken) -> IdeResult<T>,
    ) -> IdeResult<T> {
        let cancel = self.begin_request(request);
        let result = work(cancel).await;
        self.end_request(request);
        result
    }

    /// The document a request at `pos` goes to: `doc`, or a language injected there.
    async fn position_document(&self, doc: DocId, pos: Pos) -> IdeResult<DocId> {
        self.lsp.refresh_injections(doc).await?;
        Ok(self.lsp.injected_document(doc, pos))
    }

    /// Pins the edits of `actions` to the version of `doc` they were computed for.
    async fn prepare_actions(
        &self,
        doc: DocId,
        version: u32,
        mut actions: Vec<CodeAction>,
    ) -> IdeResult<Vec<CodeAction>> {
        let documents = self.documents.clone();
        blocking(move || {
            if documents.version(doc)? != version {
                return Err(IdeError::new(
                    ErrorKind::OutOfSync,
                    "document changed while computing code actions; request them again",
                ));
            }
            for action in &mut actions {
                if let Some(edit) = &mut action.edit {
                    documents.prepare_workspace_edit(edit)?;
                }
            }
            Ok(actions)
        })
        .await
    }

    /// Ruff's Optimize Imports for a Python file no language server organizes.
    async fn ruff_organize_imports(
        &self,
        doc: DocId,
        cancel: ide_core::CancellationToken,
    ) -> IdeResult<Option<CodeAction>> {
        let (edit, disabled_reason) = match crate::formatter::python_import_edits(&self.format_env(), doc, cancel).await
        {
            Ok(None) => return Ok(None),
            Ok(Some((path, edits))) => {
                let files = vec![FileEdit::Edit { path, edits, version: None }];
                (Some(WorkspaceEdit { files, preconditions: Vec::new() }), None)
            }
            Err(e) if matches!(e.data, Some(ide_core::error::ErrorData::Tool { missing: true, .. })) => {
                (None, Some("Install Ruff to optimize imports in Python files".to_owned()))
            }
            Err(e) => return Err(e),
        };
        Ok(Some(CodeAction {
            title: "Optimize Imports (Ruff)".into(),
            diagnostics: Vec::new(),
            original_diagnostics: None,
            kind: Some(crate::tools::edit::RUFF_ORGANIZE_IMPORTS.into()),
            is_preferred: true,
            disabled_reason,
            edit,
            command: None,
            data: None,
            server: ide_core::ServerId(0),
        }))
    }

    /// The Find in Files exclusions for `dir`, as the host computes them for a project search.
    fn search_excludes(&self, dir: &Path) -> Vec<String> {
        let scope = SearchScope::Project;
        let own = self.member_excludes.read().get(dir).cloned();
        let mut out = match own {
            Some(own) => scope.project_path_masks(dir, &own),
            None => {
                let mut folders = self.roots().excluded_globs();
                folders.extend(setup::nested_member_globs(&self.root, &self.member_excludes.read()));
                scope.project_path_masks(&self.root, &folders)
            }
        };
        let settings = self.settings.effective();
        let names =
            settings.files.ignored_names.iter().cloned().chain(settings.project_structure.exclude_file_patterns());
        for name in names {
            let name = name.trim();
            if !name.is_empty() && !name.contains(['/', ',']) {
                out.push(name.to_owned());
                out.push(format!("**/{name}/**"));
            }
        }
        out
    }

    /// Find in Files over the project folder and the content roots its walk does not cover.
    fn search_project(
        &self,
        mut query: SearchQuery,
        cancel: &ide_core::CancellationToken,
        emit: &(dyn Fn(ide_search::FileMatches) + Sync),
    ) -> IdeResult<SearchSummary> {
        if !query.include_excluded {
            query.exclude.extend(self.search_excludes(&self.root));
        }
        let root = &self.root;
        let workspace = ide_workspace::workspace::Workspace::load(root)?.is_some_and(|w| w.is_container(root));
        let content_roots: Vec<PathBuf> = self
            .content_roots()
            .into_iter()
            .filter(|r| !(query.include_excluded && !workspace && r.starts_with(root)))
            .collect();
        let literals = |path: &Path, text: &str| {
            let language = self.languages.detect(path, text.lines().next());
            Some(self.syntax.literals(&language, text)?.into_iter().map(setup::literal_range).collect())
        };
        let fallback = |path: &Path| self.documents.configured_encoding_for(path);
        let mut total = SearchSummary::default();
        for dir in std::iter::once(root).filter(|_| !workspace).chain(&content_roots) {
            let mut remaining = query.clone();
            let prefix = (dir != root).then(|| match dir.strip_prefix(root) {
                Ok(rel) if !workspace => rel.to_string_lossy().replace('\\', "/"),
                _ => dir.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            });
            if let Some(prefix) = &prefix {
                remaining.include = setup::rebase_masks(&query.include, prefix);
                remaining.exclude = setup::rebase_masks(&query.exclude, prefix);
                if !query.include_excluded && self.member_excludes.read().contains_key(dir) {
                    remaining.exclude.extend(self.search_excludes(dir));
                }
                if remaining.include.is_empty() && !query.include.is_empty() {
                    continue;
                }
            }
            let max = if query.max_matches == 0 { 10_000 } else { query.max_matches };
            remaining.max_matches = max.saturating_sub(total.matches).max(1);
            let summary = ide_search::search_in_context(
                dir,
                &remaining,
                None,
                Some(&literals),
                ide_search::TextSource { overlay: &|p| self.documents.search_text_of(p), fallback: &fallback },
                cancel,
                &|mut file| {
                    if let Some(prefix) = &prefix {
                        file.rel_path = format!("{prefix}/{}", file.rel_path);
                    }
                    emit(file);
                },
            )?;
            total.files += summary.files;
            total.matches += summary.matches;
            total.elapsed_ms += summary.elapsed_ms;
            total.limit_hit |= summary.limit_hit || total.matches >= max;
            total.cancelled |= summary.cancelled;
            if total.limit_hit || total.cancelled {
                break;
            }
        }
        Ok(total)
    }
}

impl Backend for Headless {
    fn is_trusted(&self) -> bool {
        true
    }

    fn content_roots(&self) -> Vec<PathBuf> {
        setup::content_roots(&self.settings.effective(), &self.root, &self.build_cache, true)
    }

    fn search_excludes_in(&self, dir: &Path) -> Vec<String> {
        self.search_excludes(dir)
    }

    fn root_of(&self, path: &Path) -> PathBuf {
        let members = self.member_excludes.read();
        let outside = members.keys().filter(|r| !r.starts_with(&self.root) && path.starts_with(r));
        outside.max_by_key(|r| r.components().count()).cloned().unwrap_or_else(|| self.root.clone())
    }

    fn trusted_attachments(&self) -> Vec<PathBuf> {
        // Every project the command was pointed at is trusted, attached ones too.
        crate::tool::attached_projects(&self.root)
    }

    fn cancel_request(&self, request: RequestId) {
        if let Some(token) = self.requests.lock().get(&request) {
            token.cancel();
        }
    }

    fn read_text(&self, path: PathBuf) -> BoxFuture<'_, IdeResult<String>> {
        let documents = self.documents.clone();
        Box::pin(blocking(move || match documents.text_of(&path) {
            Some(text) => Ok(text),
            None => Ok(ide_text::normalize_line_endings(&documents.load_file(&path)?.text).into_owned()),
        }))
    }

    fn read_dir(&self, dir: &Path) -> IdeResult<Vec<FileEntry>> {
        let root = self.root_of(dir);
        let globs = self.exclude_globs_in(&root);
        // Exclusions match relative to the enclosing repository: re-anchor root patterns.
        let repo = root.ancestors().find(|d| d.join(".git").exists()).map(Path::to_path_buf);
        let excludes =
            match repo.as_deref().and_then(|r| root.strip_prefix(r).ok()).filter(|rel| !rel.as_os_str().is_empty()) {
                Some(rel) => {
                    let rel = rel.to_string_lossy().replace('\\', "/");
                    globs.into_iter().map(|g| if g.starts_with('/') { format!("/{rel}{g}") } else { g }).collect()
                }
                None => globs,
            };
        if root == self.root
            && let Some(watcher) = self.watcher.lock().as_ref()
        {
            return watcher.read_dir(dir, &excludes);
        }
        ide_vfs::read_dir_in(dir, &root, &excludes)
    }

    fn search(
        &self,
        request: RequestId,
        query: SearchQuery,
        on_file: OnFile,
    ) -> BoxFuture<'_, IdeResult<SearchSummary>> {
        Box::pin(self.requested(request, async move |cancel| {
            // The engine walks the disk: borrowed for the walk, on the blocking pool.
            tokio::task::block_in_place(|| self.search_project(query, &cancel, &*on_file))
        }))
    }

    fn references(
        &self,
        request: RequestId,
        doc: DocId,
        pos: Pos,
        include_declaration: bool,
    ) -> BoxFuture<'_, IdeResult<References>> {
        Box::pin(self.requested(request, async move |cancel| {
            let target = self.position_document(doc, pos).await?;
            let result = self
                .lsp
                .references_streaming(target, pos, include_declaration, true, false, cancel.clone(), None)
                .await;
            if cancel.is_cancelled() {
                return Err(IdeError::cancelled());
            }
            result
        }))
    }

    fn workspace_symbols(&self, request: RequestId, query: String) -> BoxFuture<'_, IdeResult<Vec<WorkspaceSymbol>>> {
        Box::pin(self.requested(request, async move |cancel| self.lsp.workspace_symbols(&query, cancel).await))
    }

    fn call_hierarchy(
        &self,
        request: RequestId,
        doc: DocId,
        pos: Pos,
        direction: HierarchyDirection,
    ) -> BoxFuture<'_, IdeResult<CallHierarchy>> {
        Box::pin(
            self.requested(request, async move |cancel| self.lsp.call_hierarchy(doc, pos, direction, cancel).await),
        )
    }

    fn type_hierarchy(
        &self,
        request: RequestId,
        doc: DocId,
        pos: Pos,
        direction: HierarchyDirection,
    ) -> BoxFuture<'_, IdeResult<Vec<HierarchyItem>>> {
        Box::pin(
            self.requested(request, async move |cancel| self.lsp.type_hierarchy(doc, pos, direction, cancel).await),
        )
    }

    fn outline(&self, doc: DocId) -> BoxFuture<'_, IdeResult<Vec<OutlineItem>>> {
        Box::pin(async move {
            let lsp = self.lsp.document_symbols(doc).await.ok().flatten().filter(|v| !v.is_empty());
            let (documents, cache) = (self.documents.clone(), self.syntax_cache.clone());
            blocking(move || {
                let snap = match documents.text_snapshot(doc) {
                    Ok(snap) => snap,
                    Err(e) => return lsp.ok_or(e),
                };
                let syntax = || cache.outline(doc, &snap.language, snap.version, &snap.text);
                Ok(match lsp {
                    Some(mut items) => {
                        if !snap.large {
                            let syntax = syntax();
                            ide_language::merge_visibility(&mut items, &syntax);
                            ide_language::merge_kinds(&mut items, &syntax);
                            ide_language::merge_flavors(&mut items, &syntax);
                            ide_language::merge_impl_traits(&mut items, &syntax);
                        }
                        items
                    }
                    None if snap.large && !matches!(snap.language.as_str(), "markdown" | "mdx") => Vec::new(),
                    None => Arc::unwrap_or_clone(syntax()),
                })
            })
            .await
        })
    }

    fn goto(
        &self,
        doc: DocId,
        pos: Pos,
        kind: GotoKind,
        _exact: Option<bool>,
    ) -> BoxFuture<'_, IdeResult<Vec<Location>>> {
        Box::pin(async move {
            let target = self.position_document(doc, pos).await?;
            self.lsp.goto(target, pos, kind).await
        })
    }

    fn prepare_rename(&self, doc: DocId, pos: Pos) -> BoxFuture<'_, IdeResult<Option<Range>>> {
        Box::pin(async move { self.lsp.prepare_rename(doc, pos).await })
    }

    fn rename(&self, request: RequestId, doc: DocId, pos: Pos, new_name: String) -> BoxFuture<'_, IdeResult<Renamed>> {
        Box::pin(self.requested(request, async move |cancel| {
            let documents = self.documents.clone();
            let version = blocking({
                let documents = documents.clone();
                move || documents.version(doc)
            })
            .await?;
            let mut renamed = self.lsp.rename(doc, pos, new_name, cancel.clone()).await?;
            if cancel.is_cancelled() {
                return Err(IdeError::cancelled());
            }
            blocking(move || {
                if documents.version(doc)? != version {
                    return Err(IdeError::new(
                        ErrorKind::OutOfSync,
                        "document changed while computing rename; request it again",
                    ));
                }
                documents.prepare_workspace_edit(&mut renamed.edit)?;
                Ok(renamed)
            })
            .await
        }))
    }

    fn identifiers(&self, doc: DocId, name: String) -> BoxFuture<'_, IdeResult<Vec<IdentifierOccurrence>>> {
        let (documents, structure) = (self.documents.clone(), self.structure.clone());
        Box::pin(blocking(move || {
            let snap = documents.text_snapshot(doc)?;
            if snap.large {
                return Err(IdeError::unavailable("file is too large for syntax analysis"));
            }
            let s = ide_syntax::Snapshot::doc(doc, snap.version, &snap.language, &snap.text);
            Ok(structure.identifiers_named(&s, &name, &ide_core::CancellationToken::new())?)
        }))
    }

    fn format(
        &self,
        doc: DocId,
        range: Option<Range>,
        options: FormatOptions,
    ) -> BoxFuture<'_, IdeResult<Vec<TextEdit>>> {
        Box::pin(async move { crate::formatter::format(&self.format_env(), doc, range, options).await })
    }

    fn code_action_query(
        &self,
        request: RequestId,
        doc: DocId,
        range: Range,
        only: Vec<String>,
    ) -> BoxFuture<'_, IdeResult<CodeActionQuery>> {
        Box::pin(self.requested(request, async move |cancel| {
            let documents = self.documents.clone();
            let version = blocking(move || documents.version(doc)).await?;
            let target = self.position_document(doc, range.start).await?;
            let range = self.lsp.injected_request_range(target, range);
            let (mut actions, advertised_kinds) =
                match self.lsp.code_action_query(target, range, only.clone(), cancel.clone()).await {
                    Ok(query) => (Ok(query.actions), query.advertised_kinds),
                    Err(e) => (Err(e), None),
                };
            let organizes = |a: &CodeAction| {
                a.kind.as_deref().is_some_and(|k| k == ORGANIZE_IMPORTS || k.starts_with("source.organizeImports."))
            };
            let fallback = only.iter().any(|k| k == ORGANIZE_IMPORTS)
                && !actions.as_ref().is_ok_and(|a| a.iter().any(organizes))
                && actions
                    .as_ref()
                    .err()
                    .is_none_or(|e| matches!(e.kind, ErrorKind::NotFound | ErrorKind::Unavailable));
            if fallback && let Some(action) = self.ruff_organize_imports(doc, cancel).await? {
                let mut list = actions.unwrap_or_default();
                list.push(action);
                actions = Ok(list);
            }
            let actions = self.prepare_actions(doc, version, actions?).await?;
            Ok(CodeActionQuery { actions, advertised_kinds })
        }))
    }

    fn resolve_code_action(&self, doc: DocId, action: CodeAction) -> BoxFuture<'_, IdeResult<CodeAction>> {
        Box::pin(async move {
            if action.edit.is_some() {
                return Ok(action);
            }
            let documents = self.documents.clone();
            let version = blocking(move || documents.version(doc)).await?;
            let action = self.lsp.resolve_code_action(doc, action).await?;
            Ok(self.prepare_actions(doc, version, vec![action]).await?.remove(0))
        })
    }

    fn apply_code_action(&self, doc: DocId, action: CodeAction) -> BoxFuture<'_, IdeResult<()>> {
        Box::pin(async move {
            let action = if action.edit.is_none() && (action.command.is_none() || action.data.is_some()) {
                self.resolve_code_action(doc, action).await?
            } else {
                action
            };
            if let Some(reason) = &action.disabled_reason {
                return Err(IdeError::invalid(reason.clone()));
            }
            if let Some(edit) = &action.edit {
                let (documents, edit) = (self.documents.clone(), edit.clone());
                blocking(move || documents.apply_workspace_edit(&edit)).await?;
            }
            if let Some(command) = action.command
                && (action.edit.is_none() || self.lsp.provides_command(doc, None, &command.command).await)
            {
                self.lsp.execute_command(doc, command).await?;
            }
            Ok(())
        })
    }

    fn prepare_workspace_edit(&self, mut edit: WorkspaceEdit) -> BoxFuture<'_, IdeResult<WorkspaceEdit>> {
        let documents = self.documents.clone();
        Box::pin(blocking(move || {
            documents.prepare_workspace_edit(&mut edit)?;
            Ok(edit)
        }))
    }

    fn apply_workspace_edit(&self, edit: WorkspaceEdit) -> BoxFuture<'_, IdeResult<()>> {
        let documents = self.documents.clone();
        Box::pin(blocking(move || documents.apply_agent_workspace_edit(&edit)))
    }

    fn file_move_edits(&self, request: RequestId, moves: Vec<FileMove>) -> BoxFuture<'_, IdeResult<FileRenameEdits>> {
        Box::pin(self.requested(request, async move |token| {
            let pairs = crate::moves::pairs(&moves);
            // jdtls computes a package move only into a folder it knows: a missing target folder
            // exists, and the servers hear of it, while they compute the edits.
            let created = missing_parents(&pairs);
            for dir in &created {
                std::fs::create_dir(dir)?;
            }
            if !created.is_empty() {
                self.lsp.watched_files_changed(&created, &[], &[], &[]);
            }
            let asked = self.lsp.will_rename_files(&pairs, token.clone()).await;
            for dir in created.iter().rev() {
                let _ = std::fs::remove_dir(dir);
            }
            if !created.is_empty() {
                self.lsp.watched_files_changed(&[], &[], &created, &[]);
            }
            let mut result = asked?;
            let roots = self.roots();
            let excludes = self.exclude_globs_in(&self.root);
            let (root, documents, syntax) = (self.root.clone(), self.documents.clone(), self.syntax.clone());
            blocking(move || {
                // basedpyright has no `workspace/willRenameFiles`; a Python server that answered wins.
                if !result
                    .edit
                    .files
                    .iter()
                    .any(|f| matches!(f, FileEdit::Edit { path, .. } if crate::moves::is_python(path)))
                {
                    let python = crate::moves::python_import_edits(
                        &root,
                        &roots,
                        &excludes,
                        &documents,
                        &syntax,
                        &moves,
                        &|| token.is_cancelled(),
                    );
                    result.edit.files.extend(python.files);
                }
                if token.is_cancelled() {
                    return Err(IdeError::cancelled());
                }
                documents.prepare_workspace_edit(&mut result.edit)?;
                Ok(result)
            })
            .await
        }))
    }

    fn move_files(&self, moves: Vec<FileMove>, edit: WorkspaceEdit, label: String) -> BoxFuture<'_, IdeResult<u32>> {
        Box::pin(async move {
            let pairs = crate::moves::pairs(&moves);
            let documents = self.documents.clone();
            let id = tokio::task::block_in_place(|| {
                let apply = |e: &WorkspaceEdit| documents.apply_file_move_edits(e);
                self.moves.perform(&documents, None, &moves, &edit, &label, &apply)
            })?;
            self.lsp.did_rename_files(&pairs);
            Ok(id)
        })
    }
}

/// The folders that `moves` move into and that do not exist yet, outermost first.
fn missing_parents(moves: &[(PathBuf, PathBuf)]) -> Vec<PathBuf> {
    let mut missing = Vec::new();
    for (_, to) in moves {
        let mut dirs: Vec<PathBuf> =
            to.ancestors().skip(1).take_while(|dir| !dir.exists()).map(Path::to_path_buf).collect();
        dirs.reverse();
        for dir in dirs {
            if !missing.contains(&dir) {
                missing.push(dir);
            }
        }
    }
    missing
}
