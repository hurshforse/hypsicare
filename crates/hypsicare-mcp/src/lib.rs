//! `hypsicare-mcp`: a read-only MCP server for Hypsicare recordings (`docs/ARCHITECTURE.md` section 7).
//!
//! The server lets an AI client (Claude Desktop, Claude Code, ...) *read* what the user has chosen to share
//! and nothing else. It is structurally incapable of more: it depends only on `hypsicare-core`,
//! `hypsicare-store` and `hypsicare-analyze` (never engines, GPU, helper, recorder control, service
//! control or network tests), spawns no process and opens no path except the store, the sharing file, the
//! HTTP token file and the audit log. `tests/structural.rs` checks this from the manifest and the sources.
//!
//! # Design decisions
//!
//! * **Hand-written protocol core instead of `rmcp`.** The official Rust SDK needs an async runtime
//!   (tokio), procedural macros and a large dependency tree. This server needs four JSON-RPC methods
//!   (`initialize`, `ping`, `tools/list`, `tools/call`) and a handful of notifications, so the protocol is
//!   about 300 lines that can be read in one sitting ([`jsonrpc`], [`server`]) and fuzzed directly. Every
//!   byte that leaves the process goes through one function ([`shield::Shield::protect`]).
//! * **HTTP on `std::net` plus `httparse`.** The Streamable HTTP transport is POST/DELETE of single JSON
//!   messages; there is no streaming. A synchronous, bounded thread-per-connection server (about 400
//!   lines, [`http`]) with a mature parser (`httparse`, MIT/Apache) avoids pulling hyper, tokio and tower
//!   into a security-sensitive binary, and makes every limit (head size, body size, connections, rate)
//!   explicit. No TLS: remote use is a user-run tunnel or reverse proxy in front of the loopback listener.
//!
//! # Modules
//!
//! | module | contents |
//! |---|---|
//! | [`grants`] | `sharing.json` format and the typed read/write API the GUI uses ([`grants::GrantStore`]) |
//! | [`audit`] | the audit trail ([`audit::AuditLog`], [`audit::AuditEntry`]) with a reader for the GUI |
//! | [`access`] | the active grants merged into scopes for the query layer (views of one session are merged where one view can express the union) |
//! | [`hosts`] | hostnames of every session, read before its text is returned; an unreadable identity record refuses the session (fail closed) |
//! | [`server`] | [`server::McpServer`], [`server::Connection`]: protocol, authorization, redaction, audit |
//! | [`tools`] | the thirteen read-only tools and their schemas |
//! | [`stdio`] | newline-delimited JSON-RPC transport |
//! | [`http`] | Streamable HTTP transport (off by default; POST/DELETE, `Content-Length` or chunked bodies, no SSE stream) |
//! | [`token`] | the HTTP bearer token store (only a SHA-256 hash is kept; the token is shown once) |
//! | [`shield`] | redaction (per grant, [`grants::Redaction`]) and the untrusted-content marker |
//! | [`cli`] | the command line behind the binary, including `print-config` |

#![forbid(unsafe_code)]

pub mod access;
pub mod audit;
pub mod cli;
pub mod grants;
pub mod hosts;
pub mod http;
pub mod jsonrpc;
pub mod params;
pub mod server;
pub mod shield;
pub mod stdio;
pub mod token;
pub mod tools;

pub use audit::{AuditEntry, AuditLog, Outcome};
pub use grants::{Grant, GrantStore, GrantsError, Redaction, SharingFile};
pub use server::{Clock, Connection, McpServer, ServerConfig, Transport, system_clock};
pub use tools::Limits;
