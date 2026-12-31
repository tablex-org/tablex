//! Generate Code: a table or view written as a type of a programming language (a Rust struct, a Go struct, a TypeScript interface, a
//! Python dataclass or pydantic model, a Java record, a C# record, a Kotlin data class) from the columns the driver describes.
//!
//! The types, the names, the template language and the templates tablex ships are `engine_agent::codegen` (shared with the MCP
//! server's `generate_code`); here is what is the app's own:
//!
//! * `store`: the templates the user edited, in the app data dir with a format version;
//! * [`render`] and [`context`], which take the app's connection kind.

pub(crate) mod store;

pub use engine_agent::codegen::{template_for, type_name_of, Column, Language, Naming, Table, Template, TemplateError};

use crate::connections::ConnectionKind;

/// Whether code can be written from a table of a `server` connection: the type names are the agent's.
// BigQuery: next — its driver id is not one the agent crate knows yet, so Generate Code is not offered there.
pub fn supports(server: ConnectionKind) -> bool {
    engine_agent::ConnectionKind::from_driver_id(server.driver_id()).is_some()
}

/// The agent's kind of the same server (for a kind [`supports`] says yes to).
fn agent_kind(server: ConnectionKind) -> engine_agent::ConnectionKind {
    engine_agent::ConnectionKind::from_driver_id(server.driver_id()).expect("offered only for a kind the agent knows")
}

/// The names a template can use for `table` on a server of `server`, written for `language` (see `engine_agent::codegen::context`).
#[allow(dead_code)]
pub fn context(table: &Table, server: ConnectionKind, language: Language, naming: Naming) -> engine_agent::codegen::Context {
    engine_agent::codegen::context(table, agent_kind(server), language, naming)
}

/// `table` written with `source` as the template.
pub fn render(table: &Table, server: ConnectionKind, language: Language, naming: Naming, source: &str) -> Result<String, TemplateError> {
    engine_agent::codegen::render(table, agent_kind(server), language, naming, source)
}
