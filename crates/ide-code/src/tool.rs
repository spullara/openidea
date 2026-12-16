//! A tool: its description, its parameters and the handler that runs a [`Call`].

use crate::project::{Backend, Project, blocking};
use ide_core::{CancellationToken, IdeError, IdeResult};
use serde::Serialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The argument that names the project a call is for; the server routes the call by it.
pub const PROJECT_PATH: &str = "projectPath";

/// The schema of [`PROJECT_PATH`], which every tool takes.
pub fn project_path() -> Value {
    json!({ "type": "string", "description": "Any directory inside a project that is open in a window or served in the background. Defaults to the connection's project (`?project=`) or the only one open in a window." })
}

/// A tool as clients list it (MCP's `tools/list` entry).
#[derive(Clone, Debug)]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    /// A JSON Schema of the `arguments` object.
    pub input_schema: Value,
    pub output_schema: Option<Value>,
    /// Only reads.
    pub read_only: bool,
    /// May destroy data.
    pub destructive: bool,
}

/// Typed access to a call's JSON arguments.
pub trait Args {
    fn args(&self) -> &Value;

    fn str(&self, name: &str) -> IdeResult<String> {
        self.args()
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| IdeError::invalid(format!("missing or invalid argument `{name}`")))
    }
    fn opt_str(&self, name: &str) -> IdeResult<Option<String>> {
        self.args()
            .get(name)
            .filter(|v| !v.is_null())
            .map(|v| v.as_str().map(str::to_owned).ok_or_else(|| IdeError::invalid(format!("{name} must be a string"))))
            .transpose()
    }
    fn opt_i64(&self, name: &str) -> IdeResult<Option<i64>> {
        self.args()
            .get(name)
            .map(|v| v.as_i64().ok_or_else(|| IdeError::invalid(format!("{name} must be an integer"))))
            .transpose()
    }
    fn flag(&self, name: &str, default: bool) -> IdeResult<bool> {
        self.args()
            .get(name)
            .map(|v| v.as_bool().ok_or_else(|| IdeError::invalid(format!("{name} must be a boolean"))))
            .unwrap_or(Ok(default))
    }
    fn str_list(&self, name: &str) -> IdeResult<Vec<String>> {
        match self.args().get(name) {
            None => Ok(Vec::new()),
            Some(Value::Array(values)) => values
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| IdeError::invalid(format!("{name} must contain strings")))
                })
                .collect(),
            _ => Err(IdeError::invalid(format!("{name} must be an array"))),
        }
    }
    fn str_map(&self, name: &str) -> IdeResult<Vec<(String, String)>> {
        self.args()
            .get(name)
            .and_then(Value::as_object)
            .ok_or_else(|| IdeError::invalid(format!("{name} must be an object")))?
            .iter()
            .map(|(k, v)| {
                v.as_str()
                    .map(|v| (k.clone(), v.to_owned()))
                    .ok_or_else(|| IdeError::invalid(format!("{name} must contain strings")))
            })
            .collect()
    }
}

/// A call's project, for the arguments that name places in it (`paths`).
pub trait InProject: Args {
    fn root(&self) -> &Path;
    fn content_roots(&self) -> Vec<PathBuf>;
}

pub struct Call {
    /// The client the call came from.
    pub client: String,
    pub tool: String,
    pub project: Arc<Project>,
    pub args: Value,
    pub cancel: CancellationToken,
}

impl Args for Call {
    fn args(&self) -> &Value {
        &self.args
    }
}

impl InProject for Call {
    fn root(&self) -> &Path {
        &self.project.root
    }
    fn content_roots(&self) -> Vec<PathBuf> {
        self.project.content_roots()
    }
}

impl Call {
    pub fn project(&self) -> &Arc<Project> {
        &self.project
    }
    pub fn backend(&self) -> &Arc<dyn Backend> {
        &self.project.backend
    }
    pub fn root(&self) -> &Path {
        &self.project.root
    }
    pub fn str(&self, name: &str) -> IdeResult<String> {
        Args::str(self, name)
    }
    pub fn opt_str(&self, name: &str) -> IdeResult<Option<String>> {
        Args::opt_str(self, name)
    }
    pub fn opt_i64(&self, name: &str) -> IdeResult<Option<i64>> {
        Args::opt_i64(self, name)
    }
    pub fn flag(&self, name: &str, default: bool) -> IdeResult<bool> {
        Args::flag(self, name, default)
    }
    pub fn str_list(&self, name: &str) -> IdeResult<Vec<String>> {
        Args::str_list(self, name)
    }
    pub fn resolve_inside(&self, path: &str) -> IdeResult<PathBuf> {
        resolve_inside(self.root(), path).or_else(|e| {
            // An absolute path may name a trusted attached project, wherever it is.
            let absolute = path.starts_with("file://") || Path::new(path).is_absolute();
            let attached = if absolute { self.backend().trusted_attachments() } else { Vec::new() };
            attached.iter().find_map(|root| resolve_inside(root, path).ok()).ok_or(e)
        })
    }
    pub async fn resolve_writable(&self, path: &str) -> IdeResult<PathBuf> {
        let path = self.resolve_inside(path)?;
        self.check_writable(&path).await?;
        Ok(path)
    }
    pub async fn check_writable(&self, path: &Path) -> IdeResult<()> {
        self.project.require_trust()?;
        self.ensure_writable_place(path)
    }
    /// `path` is inside the project or a trusted project attached to it.
    pub fn ensure_writable_place(&self, path: &Path) -> IdeResult<()> {
        ensure_inside(self.root(), path).or_else(|e| {
            if self.backend().trusted_attachments().iter().any(|root| ensure_inside(root, path).is_ok()) {
                Ok(())
            } else {
                Err(e)
            }
        })
    }
    pub fn display(&self, path: &Path) -> String {
        path.strip_prefix(self.root()).unwrap_or(path).to_string_lossy().replace('\\', "/")
    }
    pub async fn resolve_readable(&self, path: &str) -> IdeResult<PathBuf> {
        let root = self.root().to_path_buf();
        let mut roots = Vec::new();
        if self.project.is_trusted() {
            roots = self.project.content_roots();
            roots.extend(self.backend().libraries());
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
        blocking(move || readable_path(&root, roots, &path)).await
    }
}

pub struct Output(pub String);
impl Output {
    pub fn text(text: impl Into<String>) -> Self {
        Self(text.into())
    }
    pub fn json(value: impl Serialize) -> IdeResult<Self> {
        serde_json::to_string(&value).map(Self).map_err(|e| IdeError::internal(e.to_string()))
    }
}

#[derive(Clone, Copy)]
pub enum ParamType {
    String,
    Integer,
    Boolean,
    StringList,
    StringMap,
}
pub struct Param {
    name: &'static str,
    kind: ParamType,
    description: &'static str,
    required: bool,
}
impl Param {
    pub fn required(name: &'static str, kind: ParamType, description: &'static str) -> Self {
        Self { name, kind, description, required: true }
    }
    pub fn optional(name: &'static str, kind: ParamType, description: &'static str) -> Self {
        Self { name, kind, description, required: false }
    }
}

type Handler<C> = Arc<dyn Fn(C) -> futures::future::BoxFuture<'static, IdeResult<Output>> + Send + Sync>;

/// A tool of this crate: its handler takes a [`Call`].
pub type CallTool = Tool<Call>;

/// A tool whose handler takes calls of type `C` (this crate's [`Call`], or a host's own).
pub struct Tool<C = Call> {
    pub metadata: ToolInfo,
    pub handler: Handler<C>,
}
impl<C: 'static> Tool<C> {
    pub fn new<F, Fut>(name: &str, description: &str, handler: F) -> Self
    where
        F: Fn(C) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = IdeResult<Output>> + Send + 'static,
    {
        Self {
            metadata: ToolInfo {
                name: name.into(),
                description: description.into(),
                read_only: true,
                destructive: false,
                output_schema: None,
                input_schema: json!({ "type": "object", "properties": { PROJECT_PATH: project_path() }, "required": [] }),
            },
            handler: Arc::new(move |call| Box::pin(handler(call))),
        }
    }
    pub fn write(mut self) -> Self {
        self.metadata.read_only = false;
        self
    }
    pub fn param(mut self, param: Param) -> Self {
        let mut schema = match param.kind {
            ParamType::String => json!({"type":"string"}),
            ParamType::Integer => json!({"type":"integer"}),
            ParamType::Boolean => json!({"type":"boolean"}),
            ParamType::StringMap => json!({"type":"object","additionalProperties":{"type":"string"}}),
            ParamType::StringList => json!({"type":"array","items":{"type":"string"}}),
        };
        schema["description"] = param.description.into();
        self.metadata.input_schema["properties"][param.name] = schema;
        if param.required {
            self.metadata.input_schema["required"].as_array_mut().unwrap().push(param.name.into());
        }
        self
    }
    pub fn schema_param(mut self, name: &'static str, required: bool, schema: Value) -> Self {
        self.metadata.input_schema["properties"][name] = schema;
        if required {
            self.metadata.input_schema["required"].as_array_mut().unwrap().push(name.into());
        }
        self
    }
    pub fn output(mut self, schema: Value) -> Self {
        self.metadata.output_schema = Some(schema);
        self
    }
    /// This tool with calls of another type, converted into `C` before the handler runs.
    pub fn map_call<D: 'static>(self, convert: impl Fn(D) -> IdeResult<C> + Send + Sync + 'static) -> Tool<D> {
        let handler = self.handler;
        Tool {
            metadata: self.metadata,
            handler: Arc::new(move |call: D| match convert(call) {
                Ok(call) => handler(call),
                Err(e) => Box::pin(async move { Err(e) }),
            }),
        }
    }
}

/// `path` (project-relative, absolute, a `file://` URL or an archive entry) resolved, when it
/// lies in `root` or one of `roots`. Blocks.
pub fn readable_path(root: &Path, roots: Vec<PathBuf>, path: &str) -> IdeResult<PathBuf> {
    let path = if path.starts_with("file://") {
        ide_lsp::uri_to_path(path).ok_or_else(|| IdeError::invalid("invalid file URL"))?
    } else {
        PathBuf::from(path)
    };
    let path = if path.is_absolute() { path } else { root.join(path) };
    let (local, entry) = ide_vfs::split_archive_path(&path).map_or((path.clone(), None), |(p, e)| (p, Some(e)));
    let real = if let Ok(real) = dunce::canonicalize(&local) {
        real
    } else {
        let parent = local.ancestors().find(|p| p.exists()).ok_or_else(|| IdeError::not_found("path not found"))?;
        normalize(
            &dunce::canonicalize(parent)?
                .join(local.strip_prefix(parent).map_err(|e| IdeError::invalid(e.to_string()))?),
        )
    };
    if !std::iter::once(root.to_path_buf()).chain(roots).any(|r| {
        let r = ide_vfs::split_archive_path(&r).map_or(r.clone(), |(archive, _)| archive);
        dunce::canonicalize(r).is_ok_and(|r| real.starts_with(r))
    }) {
        return Err(IdeError::invalid(
            "path is outside the project's content roots: ask the user before reading anything else outside the project",
        ));
    }
    Ok(entry.map_or_else(|| real.clone(), |entry| PathBuf::from(format!("{}!/{entry}", real.display()))))
}

pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            p => out.push(p.as_os_str()),
        }
    }
    out
}

pub fn request_id() -> ide_core::RequestId {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x8000_0000);
    ide_core::RequestId(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

/// Resolve existing ancestors too, so symlinks cannot escape the project.
pub fn resolve_inside(root: &Path, raw: &str) -> IdeResult<PathBuf> {
    let path = if raw.starts_with("file://") {
        ide_lsp::uri_to_path(raw).ok_or_else(|| IdeError::invalid("invalid file URL"))?
    } else {
        PathBuf::from(raw)
    };
    let path = if path.is_absolute() { path } else { root.join(path) };
    if path.components().any(|c| c.as_os_str().to_string_lossy().eq_ignore_ascii_case(".git")) {
        return Err(IdeError::invalid("VCS metadata cannot be changed"));
    }
    let path = normalize(&path);
    let ancestor =
        path.ancestors().find(|p| p.exists()).ok_or_else(|| IdeError::invalid("path has no existing parent"))?;
    let mut real = dunce::canonicalize(ancestor)?;
    let suffix = path.strip_prefix(ancestor).map_err(|e| IdeError::invalid(e.to_string()))?;
    if !suffix.as_os_str().is_empty() {
        real.push(suffix);
    }
    let root = dunce::canonicalize(root)?;
    if !real.starts_with(&root) {
        return Err(IdeError::invalid(
            "path is outside the project: these tools change files inside it only; ask the user before touching anything outside it",
        ));
    }
    if real
        .strip_prefix(&root)
        .unwrap()
        .components()
        .any(|c| c.as_os_str().to_string_lossy().eq_ignore_ascii_case(".git"))
    {
        return Err(IdeError::invalid("VCS metadata cannot be changed"));
    }
    Ok(real)
}
pub fn ensure_inside(root: &Path, path: &Path) -> IdeResult<()> {
    resolve_inside(root, &path.to_string_lossy()).map(|_| ())
}

/// The projects attached to the one at `root` (its workspace members), `root` itself left out.
pub fn attached_projects(root: &Path) -> Vec<PathBuf> {
    ide_workspace::workspace::Workspace::load(root)
        .ok()
        .flatten()
        .map(|w| w.projects.into_iter().filter(|p| p != root).collect())
        .unwrap_or_default()
}
