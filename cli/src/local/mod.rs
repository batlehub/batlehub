//! Local-only logic the CLI runs on the operator's machine: client config
//! writers, project detection and lockfile parsing. Nothing here calls the API;
//! the HTTP client is `crate::api`.

pub mod client_setup;
pub mod ide;
pub mod mise_plan;
pub mod mise_tools;
pub mod publish_input;
pub mod setup;
pub mod suggest;
