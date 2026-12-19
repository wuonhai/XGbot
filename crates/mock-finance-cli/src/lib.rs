//! Standalone Mock External Finance App CLI implementing the External App CLI Protocol
//! on bundled SQLite (`rusqlite`) with five-line accounting, RBAC Separation of Duties,
//! dry-run Before/After previews, ACID transactions, idempotency replay, and optimistic locking.

pub mod db;
pub mod error;
pub mod ledger;
pub mod manifest;
pub mod seed;

pub use agent_protocol;
pub use db::{open_db, open_in_memory_db, DEFAULT_DB_PATH};
pub use error::CliError;
pub use ledger::{compute_five_line_snapshot, execute_tool, preview_tool, resolve_account_id};
pub use manifest::{all_tool_descriptors, authorize_tool, build_tools_manifest, role_guide_for};
pub use seed::{
    default_demo_accounts, resolve_actor, DEFAULT_BOOK_ID, DEFAULT_BOOK_NAME,
    DEFAULT_BUSINESS_DATE,
};

use agent_protocol::{BeforeAfterPreview, CliExecuteResponse, CliToolsManifest, DemoAccountInfo};
use rusqlite::Connection;
use serde_json::Value;

/// Lists all demo accounts from the database (seeded with 4 SoD roles).
pub fn list_demo_accounts(conn: &Connection) -> Result<Vec<DemoAccountInfo>, CliError> {
    let mut stmt = conn.prepare(
        "SELECT actor_id, actor_name, role, book_id, description FROM demo_users ORDER BY rowid ASC",
    )?;
    let mut out = Vec::new();
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
        ))
    })?;
    for row in rows {
        let (actor_id, actor_name, role_str, book_id, description) = row?;
        let role = role_str
            .parse()
            .map_err(|e| CliError::Internal(format!("invalid stored role: {e}")))?;
        out.push(DemoAccountInfo::new(
            actor_id,
            actor_name,
            role,
            book_id,
            description,
        ));
    }
    Ok(out)
}

/// Fetches the role-scoped `CliToolsManifest` for `(actor_id, book_id)`.
pub fn fetch_tools_manifest(
    conn: &Connection,
    actor_id: &str,
    book_id: Option<&str>,
) -> Result<CliToolsManifest, CliError> {
    let actor = resolve_actor(conn, actor_id, book_id)?;
    Ok(build_tools_manifest(&actor))
}

/// Computes a zero-side-effect dry-run `BeforeAfterPreview`.
pub fn run_preview(
    conn: &mut Connection,
    actor_id: &str,
    book_id: Option<&str>,
    tool_name: &str,
    args: &Value,
    expected_version: Option<u64>,
    idempotency_key: Option<&str>,
) -> Result<BeforeAfterPreview, CliError> {
    let actor = resolve_actor(conn, actor_id, book_id)?;
    preview_tool(
        conn,
        &actor,
        tool_name,
        args,
        expected_version,
        idempotency_key,
    )
}

/// Executes a read or write tool with RBAC, ACID transaction, idempotency, optimistic lock, and audit log.
#[allow(clippy::too_many_arguments)]
pub fn run_execute(
    conn: &mut Connection,
    actor_id: &str,
    book_id: Option<&str>,
    tool_name: &str,
    args: &Value,
    expected_version: Option<u64>,
    idempotency_key: Option<&str>,
    channel: &str,
) -> Result<CliExecuteResponse, CliError> {
    let actor = resolve_actor(conn, actor_id, book_id)?;
    execute_tool(
        conn,
        &actor,
        tool_name,
        args,
        expected_version,
        idempotency_key,
        channel,
    )
}
