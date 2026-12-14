//! The search, code insight and refactoring tools without a window or an MCP client, for the
//! `openidea-code` command: a project opened in this process answers them.
use super::tool::{Call, Output, Param, ParamType, Tool};
use crate::{Host, Project};
use ide_core::{CancellationToken, IdeError, IdeResult};
use ide_workspace::FileMove;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The client name tool calls from the command report.
const CLIENT: &str = "openidea-code";

/// Tools that need a window or only describe the MCP connection.
const LEFT_OUT: &[&str] = &["open_file_in_editor", "get_workspace_roots"];

fn builtin() -> Vec<Tool> {
    let mut tools: Vec<Tool> = super::files::tools();
    tools.extend(super::search::tools());
    tools.extend([
        super::check::check_files(),
        super::symbols::get_symbol_info(),
        super::symbols::find_references(),
        super::symbols::get_call_hierarchy(),
    ]);
    tools.extend(super::edit::tools());
    tools.push(move_files());
    tools.retain(|t| !LEFT_OUT.contains(&t.metadata.name.as_str()));
    tools
}

/// What the command offers, in the order it lists them.
pub fn tools() -> Vec<ide_mcp::Tool> {
    builtin().into_iter().map(|t| t.metadata).collect()
}

/// A project open in this process for tool calls. Opening trusts its root for this process only:
/// naming the folder on the command line is the user's decision to work in it.
pub struct Session {
    host: Arc<Host>,
    window: String,
    project: Arc<Project>,
}

impl Session {
    pub fn open(host: Arc<Host>, root: &Path) -> IdeResult<Self> {
        let root = dunce::canonicalize(root)?;
        if !root.is_dir() {
            return Err(IdeError::invalid(format!("{} is not a directory", root.display())));
        }
        host.trust.inherit(&root)?;
        let window = super::BackgroundProjects::key(&root);
        let project = host.open_project(&window, &root)?;
        Ok(Self { host, window, project })
    }

    pub fn root(&self) -> &Path {
        &self.project.root
    }

    pub async fn call(&self, name: &str, args: Value, cancel: CancellationToken) -> IdeResult<String> {
        let tool = builtin()
            .into_iter()
            .find(|t| t.metadata.name == name)
            .ok_or_else(|| IdeError::not_found(format!("unknown tool: {name}")))?;
        if !args.is_object() {
            return Err(IdeError::invalid("arguments must be a JSON object"));
        }
        let call = Call {
            host: self.host.clone(),
            project: self.project.clone(),
            window: self.window.clone(),
            args,
            cancel: cancel.clone(),
            client: CLIENT.into(),
            caller_session: None,
            tool: name.into(),
        };
        let result = tokio::select! {
            result = (tool.handler)(call) => result,
            _ = cancel.cancelled() => Err(IdeError::cancelled()),
        };
        result.map(|out| out.0)
    }

    pub fn close(self) {
        self.host.close_project(&self.window);
    }
}

fn move_files() -> Tool {
    Tool::new(
        "move_files",
        "Move or rename files and folders and update the references to them: imports, module paths and package \
declarations, as the language servers and the IDE's own Python support compute them.
With several sources, `to` is the folder they move into. With one, `to` is its new path (or an existing folder to \
move it into). Set preview=true to list the files the move would edit and change nothing.",
        |call| async move { run_move(&call).await },
    )
    .write()
    .param(Param::required("from", ParamType::StringList, "Files or folders to move, relative to the project root"))
    .param(Param::required("to", ParamType::String, "Destination path or folder, relative to the project root"))
    .param(Param::optional(
        "preview",
        ParamType::Boolean,
        "Optional. Report the files whose references would change and move nothing. The default is false.",
    ))
}

async fn run_move(call: &Call) -> IdeResult<Output> {
    let sources = call.str_list("from")?;
    if sources.is_empty() {
        return Err(IdeError::invalid("from must name at least one path"));
    }
    let to = call.resolve_writable(&call.str("to")?).await?;
    let into_folder = sources.len() > 1 || to.is_dir();
    let mut moves = Vec::with_capacity(sources.len());
    for source in &sources {
        let from = call.resolve_writable(source).await?;
        if from == call.root() {
            return Err(IdeError::invalid("the project root cannot be moved"));
        }
        let dest = match from.file_name() {
            Some(name) if into_folder => to.join(name),
            _ => to.clone(),
        };
        if dest.exists() {
            return Err(IdeError::invalid(format!("{} already exists", call.display(&dest))));
        }
        moves.push(FileMove { from: from.into(), to: dest.into() });
    }
    let request = super::tool::request_id();
    let edits =
        crate::ops::refactor::refactor_file_move_edits(&call.host, &call.window, request, moves.clone()).await?;
    let edited: Vec<String> = edits
        .edit
        .files
        .iter()
        .filter_map(|f| match f {
            ide_core::FileEdit::Edit { path, .. } => Some(call.display(path)),
            _ => None,
        })
        .collect();
    let moved: Vec<Value> =
        moves.iter().map(|m| json!({ "from": call.display(&m.from.0), "to": call.display(&m.to.0) })).collect();
    let report = |applied: bool| {
        Output::json(json!({
            "applied": applied,
            "moves": moved,
            "editedFiles": edited,
            "serverErrors": edits.errors,
        }))
    };
    if call.flag("preview", false)? {
        return report(false);
    }
    let label = match sources.as_slice() {
        [one] => format!("Move {one}"),
        many => format!("Move {} items", many.len()),
    };
    crate::ops::refactor::refactor_move_files(&call.host, &call.window, moves.clone(), edits.edit.clone(), label)
        .await?;
    report(true)
}

/// Where a project's `openidea-code` daemon listens under `data_dir`.
pub fn socket_path(data_dir: &Path, root: &Path) -> PathBuf {
    let key = blake3::hash(root.to_string_lossy().as_bytes()).to_hex();
    data_dir.join("code").join(format!("{}.sock", &key[..16]))
}
