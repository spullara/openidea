use crate::{Host, Project};
use ide_core::{CancellationToken, IdeError, IdeResult};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) use ide_code::tool::{
    Output, PROJECT_PATH, Param, ParamType, attached_projects, ensure_inside, project_path, request_id, resolve_inside,
};

/// A tool of the host: its handler takes the host's [`Call`].
pub type Tool = ide_code::Tool<Call>;

pub struct Call {
    pub client: String,
    pub caller_session: Option<ide_agent::McpCallerSession>,
    pub tool: String,
    pub host: Arc<Host>,
    pub project: Arc<Project>,
    pub window: String,
    pub args: Value,
    pub cancel: CancellationToken,
}

impl ide_code::Args for Call {
    fn args(&self) -> &Value {
        &self.args
    }
}

impl ide_code::InProject for Call {
    fn root(&self) -> &Path {
        &self.project.root
    }
    fn content_roots(&self) -> Vec<PathBuf> {
        self.project.content_roots()
    }
}

impl Call {
    pub fn opt_str(&self, name: &str) -> IdeResult<Option<String>> {
        ide_code::Args::opt_str(self, name)
    }
    pub fn str_map(&self, name: &str) -> IdeResult<Vec<(String, String)>> {
        ide_code::Args::str_map(self, name)
    }
    pub fn resolve_inside(&self, path: &str) -> IdeResult<PathBuf> {
        resolve_inside(self.root(), path).or_else(|e| {
            // An absolute path may name a trusted attached project, wherever it is.
            let absolute = path.starts_with("file://") || Path::new(path).is_absolute();
            let attached = if absolute { self.trusted_attachments() } else { Vec::new() };
            attached.iter().find_map(|root| resolve_inside(root, path).ok()).ok_or(e)
        })
    }
    /// The projects attached to this one that the user trusts (each is trusted on its own).
    fn trusted_attachments(&self) -> Vec<PathBuf> {
        trusted_attachments(&self.host.trust, self.root())
    }
    pub async fn ask(&self, request: ide_core::event::McpUiRequest) -> IdeResult<()> {
        self.host.mcp_requests.ask(self, request).await
    }
    /// A window request that answers with a value, e.g. the debug session it started.
    pub async fn ask_value(&self, request: ide_core::event::McpUiRequest) -> IdeResult<Option<String>> {
        self.host.mcp_requests.ask_value(self, request).await
    }
    /// Whether the project has a window to show what the tool starts (not one loaded for MCP alone).
    pub fn has_window(&self) -> bool {
        self.host.mcp_requests.window_ready(&self.window)
    }
    /// Asks the user before a tool changes the project or starts a process, unless brave mode
    /// is on — read from the IDE's own settings only, which a project's settings can't set.
    pub async fn confirm(&self, subject: &str, detail: Option<String>) -> IdeResult<()> {
        if self.host.global_settings.effective().mcp_server.run_without_confirmation {
            return self.project.require_trust();
        }
        self.confirm_always(subject, detail).await
    }
    /// Always asks the user in an open trusted project window, even when brave mode
    /// (`mcpServer.runWithoutConfirmation`) is enabled. Used for persistent schedule mutations
    /// and unattended-automation actions so prompt injection cannot silently install schedules.
    pub async fn confirm_always(&self, subject: &str, detail: Option<String>) -> IdeResult<()> {
        self.project.require_trust()?;
        self.ask(ide_core::event::McpUiRequest::Confirm {
            client: self.client.clone(),
            tool: self.tool.clone(),
            subject: subject.into(),
            project: ide_core::ipc_path::to_ipc(self.root()),
            detail,
            background: !Host::is_project_window(&self.window),
        })
        .await?;
        self.project.require_trust()
    }
    /// Refuses a tool that works through the project's window (its editors, Problems view, Run
    /// tool window or breakpoints) when the project is served in the background without one.
    pub fn needs_window(&self) -> IdeResult<()> {
        if Host::is_project_window(&self.window) {
            return Ok(());
        }
        let (tool, root) = (&self.tool, self.root().display());
        Err(IdeError::unavailable(format!(
            "{tool} needs the project open in a window: {root} is served in the background."
        )))
    }
    pub fn host(&self) -> Arc<Host> {
        self.host.clone()
    }
    pub fn project(&self) -> &Arc<Project> {
        &self.project
    }
    pub fn root(&self) -> &Path {
        &self.project.root
    }
    pub fn window(&self) -> &str {
        &self.window
    }
    pub fn str(&self, name: &str) -> IdeResult<String> {
        ide_code::Args::str(self, name)
    }
    pub fn opt_i64(&self, name: &str) -> IdeResult<Option<i64>> {
        ide_code::Args::opt_i64(self, name)
    }
    pub fn flag(&self, name: &str, default: bool) -> IdeResult<bool> {
        ide_code::Args::flag(self, name, default)
    }
    pub fn str_list(&self, name: &str) -> IdeResult<Vec<String>> {
        ide_code::Args::str_list(self, name)
    }
    pub fn display(&self, path: &Path) -> String {
        path.strip_prefix(self.root()).unwrap_or(path).to_string_lossy().replace('\\', "/")
    }
    pub async fn resolve_readable(&self, path: &str) -> IdeResult<PathBuf> {
        let root = self.root().to_path_buf();
        let mut roots = Vec::new();
        if self.project.is_trusted() {
            roots = self.project.content_roots();
            roots.extend(self.host.mcp_reports.libraries(&self.host.windows_for_root(self.root())));
            roots.extend(
                self.project
                    .settings
                    .effective()
                    .project_structure
                    .libraries
                    .iter()
                    .flat_map(|l| l.sources.iter().chain(&l.classes).chain(&l.javadocs))
                    .map(|p| self.root().join(p)),
            );
        }
        let path = path.to_owned();
        self.host.blocking(move || ide_code::tool::readable_path(&root, roots, &path)).await
    }
}

/// The projects attached to the one at `root` that the user trusts (each is trusted on its own).
pub(crate) fn trusted_attachments(trust: &crate::trust::TrustStore, root: &Path) -> Vec<PathBuf> {
    attached_projects(root).into_iter().filter(|p| trust.trusted(p).unwrap_or(false)).collect()
}
