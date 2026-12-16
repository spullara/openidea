//! The project the tools work on: its documents, language servers and index, and the
//! [`Backend`] that answers for it — the desktop host (with its plugins) or the headless
//! project of the `openidea-code` command.

use ide_core::{
    DocId, FileMove, IdeError, IdeResult, Location, OutlineItem, Pos, Range, RequestId, TextEdit, WorkspaceEdit,
};
use ide_index::ProjectIndex;
use ide_language::LanguageRegistry;
use ide_lsp::LspManager;
use ide_lsp::types::{
    CallHierarchy, CodeAction, CodeActionQuery, FileRenameEdits, FormatOptions, GotoKind, HierarchyDirection,
    HierarchyItem, References, Renamed, WorkspaceSymbol,
};
use ide_search::{FileMatches, SearchQuery, SearchSummary};
use ide_syntax::IdentifierOccurrence;
use ide_vfs::FileEntry;
use ide_workspace::{Documents, SettingsStore};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

/// Why a tool that writes or runs refuses a project the user hasn't trusted.
pub const RESTRICTED_MODE: &str = "Project is in Restricted Mode. Trust the project to enable execution.";

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Find in Files' results, one file at a time.
pub type OnFile = Box<dyn Fn(FileMatches) + Send + Sync>;

/// A project as the tools see it.
pub struct Project {
    pub root: PathBuf,
    /// The app's language definitions with this project's File Types applied.
    pub languages: Arc<LanguageRegistry>,
    pub settings: Arc<SettingsStore>,
    pub documents: Arc<Documents>,
    pub index: Arc<ProjectIndex>,
    pub lsp: Arc<LspManager>,
    pub backend: Arc<dyn Backend>,
}

impl Project {
    pub fn is_trusted(&self) -> bool {
        self.backend.is_trusted()
    }

    pub fn require_trust(&self) -> IdeResult<()> {
        if self.is_trusted() { Ok(()) } else { Err(IdeError::unavailable(RESTRICTED_MODE)) }
    }

    /// Project Structure content roots besides the project folder (existing directories).
    pub fn content_roots(&self) -> Vec<PathBuf> {
        self.backend.content_roots()
    }

    /// The Find in Files exclusions for paths below `dir` (the project folder or a content root).
    pub fn search_excludes_in(&self, dir: &Path) -> Vec<String> {
        self.backend.search_excludes_in(dir)
    }

    /// Where `path`'s exclusions are matched from.
    pub fn root_of(&self, path: &Path) -> PathBuf {
        self.backend.root_of(path)
    }

    /// Current text of `path`: the open buffer when available, else the file on disk.
    pub fn text_of(&self, path: &Path) -> IdeResult<String> {
        match self.documents.text_of(path) {
            Some(text) => Ok(text),
            None => Ok(ide_text::normalize_line_endings(&self.documents.load_file(path)?.text).into_owned()),
        }
    }
}

/// What the tools ask of the IDE beyond the project's parts. Requests with a [`RequestId`] stop
/// early on [`Backend::cancel_request`].
pub trait Backend: Send + Sync {
    fn is_trusted(&self) -> bool;
    fn content_roots(&self) -> Vec<PathBuf>;
    fn search_excludes_in(&self, dir: &Path) -> Vec<String>;
    fn root_of(&self, path: &Path) -> PathBuf;
    /// The projects attached to this one that the user trusts.
    fn trusted_attachments(&self) -> Vec<PathBuf>;
    /// Library roots the project's windows reported, readable besides the content roots.
    fn libraries(&self) -> Vec<PathBuf> {
        Vec::new()
    }
    fn cancel_request(&self, request: RequestId);

    /// The text of `path`, unsaved editor changes included.
    fn read_text(&self, path: PathBuf) -> BoxFuture<'_, IdeResult<String>>;
    /// The entries of `dir`, flagged as the Project view flags them. Blocks.
    fn read_dir(&self, dir: &Path) -> IdeResult<Vec<FileEntry>>;
    /// Find in Files over the project; the project's exclusions are added unless the query
    /// includes excluded files.
    fn search(
        &self,
        request: RequestId,
        query: SearchQuery,
        on_file: OnFile,
    ) -> BoxFuture<'_, IdeResult<SearchSummary>>;
    fn references(
        &self,
        request: RequestId,
        doc: DocId,
        pos: Pos,
        include_declaration: bool,
    ) -> BoxFuture<'_, IdeResult<References>>;
    fn workspace_symbols(&self, request: RequestId, query: String) -> BoxFuture<'_, IdeResult<Vec<WorkspaceSymbol>>>;
    fn call_hierarchy(
        &self,
        request: RequestId,
        doc: DocId,
        pos: Pos,
        direction: HierarchyDirection,
    ) -> BoxFuture<'_, IdeResult<CallHierarchy>>;
    fn type_hierarchy(
        &self,
        request: RequestId,
        doc: DocId,
        pos: Pos,
        direction: HierarchyDirection,
    ) -> BoxFuture<'_, IdeResult<Vec<HierarchyItem>>>;
    fn outline(&self, doc: DocId) -> BoxFuture<'_, IdeResult<Vec<OutlineItem>>>;
    fn goto(
        &self,
        doc: DocId,
        pos: Pos,
        kind: GotoKind,
        exact: Option<bool>,
    ) -> BoxFuture<'_, IdeResult<Vec<Location>>>;
    fn prepare_rename(&self, doc: DocId, pos: Pos) -> BoxFuture<'_, IdeResult<Option<Range>>>;
    fn rename(&self, request: RequestId, doc: DocId, pos: Pos, new_name: String) -> BoxFuture<'_, IdeResult<Renamed>>;
    /// The identifiers named `name` in the syntax tree of `doc`.
    fn identifiers(&self, doc: DocId, name: String) -> BoxFuture<'_, IdeResult<Vec<IdentifierOccurrence>>>;
    /// Reformat Code: the formatter the document's settings select.
    fn format(
        &self,
        doc: DocId,
        range: Option<Range>,
        options: FormatOptions,
    ) -> BoxFuture<'_, IdeResult<Vec<TextEdit>>>;
    fn code_action_query(
        &self,
        request: RequestId,
        doc: DocId,
        range: Range,
        only: Vec<String>,
    ) -> BoxFuture<'_, IdeResult<CodeActionQuery>>;
    fn resolve_code_action(&self, doc: DocId, action: CodeAction) -> BoxFuture<'_, IdeResult<CodeAction>>;
    fn apply_code_action(&self, doc: DocId, action: CodeAction) -> BoxFuture<'_, IdeResult<()>>;
    /// Pins the versions of the open documents `edit` changes.
    fn prepare_workspace_edit(&self, edit: WorkspaceEdit) -> BoxFuture<'_, IdeResult<WorkspaceEdit>>;
    /// Applies an agent's edit: open documents in place, other files on disk.
    fn apply_workspace_edit(&self, edit: WorkspaceEdit) -> BoxFuture<'_, IdeResult<()>>;
    /// The reference updates of moving files, before the move.
    fn file_move_edits(&self, request: RequestId, moves: Vec<FileMove>) -> BoxFuture<'_, IdeResult<FileRenameEdits>>;
    /// Applies `edit`, moves the files and tells the servers.
    fn move_files(&self, moves: Vec<FileMove>, edit: WorkspaceEdit, label: String) -> BoxFuture<'_, IdeResult<u32>>;
}

/// Runs blocking work on the runtime's blocking pool.
pub async fn blocking<T: Send + 'static>(f: impl FnOnce() -> IdeResult<T> + Send + 'static) -> IdeResult<T> {
    tokio::task::spawn_blocking(f).await.map_err(|e| {
        if e.is_cancelled() { IdeError::cancelled() } else { IdeError::internal(format!("task panicked: {e}")) }
    })?
}
