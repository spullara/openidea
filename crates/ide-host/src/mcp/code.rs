//! The search, code insight and refactoring tools of [`ide_code`], answered by a window's
//! project through the host's operations: plugins' navigation, formatters and code actions
//! included.

use super::tool::{Call, Tool};
use crate::Host;
use ide_code::project::{BoxFuture, OnFile};
use ide_core::{DocId, FileMove, IdeResult, Location, OutlineItem, Pos, Range, RequestId, TextEdit, WorkspaceEdit};
use ide_lsp::types::{
    CallHierarchy, CodeAction, CodeActionQuery, FileRenameEdits, FormatOptions, GotoKind, HierarchyDirection,
    HierarchyItem, References, Renamed, WorkspaceSymbol,
};
use ide_search::{SearchQuery, SearchSummary};
use ide_syntax::IdentifierOccurrence;
use ide_vfs::FileEntry;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A tool of [`ide_code`] as the host serves it.
fn host_tool(tool: ide_code::tool::CallTool) -> Tool {
    tool.map_call(|call: Call| Ok(code_call(call)))
}

pub(super) fn host_tools(tools: Vec<ide_code::tool::CallTool>) -> Vec<Tool> {
    tools.into_iter().map(host_tool).collect()
}

fn code_call(call: Call) -> ide_code::Call {
    let project = &call.project;
    let backend =
        Arc::new(HostBackend { host: call.host.clone(), window: call.window.clone(), project: project.clone() });
    ide_code::Call {
        client: call.client,
        tool: call.tool,
        project: Arc::new(ide_code::Project {
            root: project.root.clone(),
            languages: project.languages.clone(),
            settings: project.settings.clone(),
            documents: project.documents.clone(),
            index: project.index.clone(),
            lsp: project.lsp.clone(),
            backend,
        }),
        args: call.args,
        cancel: call.cancel,
    }
}

/// A window's project for the [`ide_code`] tools.
struct HostBackend {
    host: Arc<Host>,
    window: String,
    project: Arc<crate::Project>,
}

impl ide_code::Backend for HostBackend {
    fn is_trusted(&self) -> bool {
        self.project.is_trusted()
    }

    fn content_roots(&self) -> Vec<PathBuf> {
        self.project.content_roots()
    }

    fn search_excludes_in(&self, dir: &Path) -> Vec<String> {
        self.project.search_excludes_in(dir)
    }

    fn root_of(&self, path: &Path) -> PathBuf {
        self.project.root_of(path)
    }

    fn trusted_attachments(&self) -> Vec<PathBuf> {
        super::tool::trusted_attachments(&self.host.trust, &self.project.root)
    }

    fn libraries(&self) -> Vec<PathBuf> {
        self.host.mcp_reports.libraries(&self.host.windows_for_root(&self.project.root))
    }

    fn cancel_request(&self, request: RequestId) {
        self.host.cancel_request(request);
    }

    fn read_text(&self, path: PathBuf) -> BoxFuture<'_, IdeResult<String>> {
        Box::pin(crate::ops::fs::fs_read_text(&self.host, &self.window, path))
    }

    fn read_dir(&self, dir: &Path) -> IdeResult<Vec<FileEntry>> {
        tokio::runtime::Handle::current().block_on(crate::ops::fs::fs_read_dir(
            &self.host,
            &self.window,
            dir.to_path_buf(),
        ))
    }

    fn search(
        &self,
        request: RequestId,
        query: SearchQuery,
        on_file: OnFile,
    ) -> BoxFuture<'_, IdeResult<SearchSummary>> {
        Box::pin(async move {
            let done = Arc::new(parking_lot::Mutex::new(None));
            let emit = {
                let done = done.clone();
                crate::ops::Channel::new(move |event| match event {
                    crate::ops::search::SearchEvent::File { file } => on_file(file),
                    crate::ops::search::SearchEvent::Done { summary } => *done.lock() = Some(summary),
                })
            };
            crate::ops::search::search_start(&self.host, &self.window, request, query, emit).await?;
            let summary = done.lock().take().unwrap_or_default();
            Ok(summary)
        })
    }

    fn references(
        &self,
        request: RequestId,
        doc: DocId,
        pos: Pos,
        include_declaration: bool,
    ) -> BoxFuture<'_, IdeResult<References>> {
        Box::pin(crate::ops::lsp::lsp_references(
            &self.host,
            &self.window,
            request,
            doc,
            pos,
            include_declaration,
            true,
            false,
            crate::ops::Channel::new(|_| {}),
        ))
    }

    fn workspace_symbols(&self, request: RequestId, query: String) -> BoxFuture<'_, IdeResult<Vec<WorkspaceSymbol>>> {
        Box::pin(crate::ops::lsp::lsp_workspace_symbols(&self.host, &self.window, request, query))
    }

    fn call_hierarchy(
        &self,
        request: RequestId,
        doc: DocId,
        pos: Pos,
        direction: HierarchyDirection,
    ) -> BoxFuture<'_, IdeResult<CallHierarchy>> {
        Box::pin(crate::ops::lsp::lsp_call_hierarchy(&self.host, &self.window, request, doc, pos, direction))
    }

    fn type_hierarchy(
        &self,
        request: RequestId,
        doc: DocId,
        pos: Pos,
        direction: HierarchyDirection,
    ) -> BoxFuture<'_, IdeResult<Vec<HierarchyItem>>> {
        Box::pin(crate::ops::lsp::lsp_type_hierarchy(&self.host, &self.window, request, doc, pos, direction))
    }

    fn outline(&self, doc: DocId) -> BoxFuture<'_, IdeResult<Vec<OutlineItem>>> {
        Box::pin(crate::ops::doc::doc_outline(&self.host, &self.window, doc))
    }

    fn goto(
        &self,
        doc: DocId,
        pos: Pos,
        kind: GotoKind,
        exact: Option<bool>,
    ) -> BoxFuture<'_, IdeResult<Vec<Location>>> {
        Box::pin(crate::ops::lsp::lsp_goto(&self.host, &self.window, doc, pos, kind, exact))
    }

    fn prepare_rename(&self, doc: DocId, pos: Pos) -> BoxFuture<'_, IdeResult<Option<Range>>> {
        Box::pin(crate::ops::lsp::lsp_prepare_rename(&self.host, &self.window, doc, pos))
    }

    fn rename(&self, request: RequestId, doc: DocId, pos: Pos, new_name: String) -> BoxFuture<'_, IdeResult<Renamed>> {
        Box::pin(crate::ops::lsp::lsp_rename(&self.host, &self.window, request, doc, pos, new_name))
    }

    fn identifiers(&self, doc: DocId, name: String) -> BoxFuture<'_, IdeResult<Vec<IdentifierOccurrence>>> {
        Box::pin(crate::ops::syntax::syntax_identifiers(&self.host, &self.window, doc, name, None))
    }

    fn format(
        &self,
        doc: DocId,
        range: Option<Range>,
        options: FormatOptions,
    ) -> BoxFuture<'_, IdeResult<Vec<TextEdit>>> {
        Box::pin(crate::ops::lsp::lsp_format(&self.host, &self.window, doc, range, options))
    }

    fn code_action_query(
        &self,
        request: RequestId,
        doc: DocId,
        range: Range,
        only: Vec<String>,
    ) -> BoxFuture<'_, IdeResult<CodeActionQuery>> {
        Box::pin(crate::ops::lsp::lsp_code_action_query(&self.host, &self.window, request, doc, range, only))
    }

    fn resolve_code_action(&self, doc: DocId, action: CodeAction) -> BoxFuture<'_, IdeResult<CodeAction>> {
        Box::pin(crate::ops::lsp::lsp_resolve_code_action(&self.host, &self.window, doc, action))
    }

    fn apply_code_action(&self, doc: DocId, action: CodeAction) -> BoxFuture<'_, IdeResult<()>> {
        Box::pin(crate::ops::lsp::lsp_apply_code_action(&self.host, &self.window, doc, action))
    }

    fn prepare_workspace_edit(&self, edit: WorkspaceEdit) -> BoxFuture<'_, IdeResult<WorkspaceEdit>> {
        Box::pin(crate::ops::lsp::prepare_workspace_edit(&self.host, &self.window, edit))
    }

    fn apply_workspace_edit(&self, edit: WorkspaceEdit) -> BoxFuture<'_, IdeResult<()>> {
        Box::pin(crate::ops::lsp::apply_agent_workspace_edit(&self.host, &self.window, edit))
    }

    fn file_move_edits(&self, request: RequestId, moves: Vec<FileMove>) -> BoxFuture<'_, IdeResult<FileRenameEdits>> {
        Box::pin(crate::ops::refactor::refactor_file_move_edits(&self.host, &self.window, request, moves))
    }

    fn move_files(&self, moves: Vec<FileMove>, edit: WorkspaceEdit, label: String) -> BoxFuture<'_, IdeResult<u32>> {
        Box::pin(crate::ops::refactor::refactor_move_files(&self.host, &self.window, moves, edit, label))
    }
}
