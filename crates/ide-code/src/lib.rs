//! The IDE's search, code insight and refactoring tools on the core crates: files, Find in
//! Files, symbols, references, call hierarchy, diagnostics, patches, formatting, rename and file
//! moves. The desktop host serves them over MCP with its plugins ([`project::Backend`]); the
//! `openidea-code` command runs them on a [`headless`] project.

pub mod cli;
pub mod compact;
pub mod formatter;
pub mod headless;
pub mod metals;
pub mod moves;
pub mod page;
pub mod project;
pub mod setup;
pub mod tool;
pub mod tools;
pub mod ts_code_style;
pub mod util;

pub use project::{Backend, Project};
pub use tool::{Args, Call, InProject, Output, Param, ParamType, Tool, ToolInfo};
