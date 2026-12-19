use std::fs;
use std::path::Path;

use rusqlite::Connection;

use crate::error::CliError;
use crate::seed::seed_if_empty;

pub const DEFAULT_DB_PATH: &str = "data/mock_finance.db";

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS books (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    default_business_date TEXT NOT NULL,
    version INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS demo_users (
    actor_id TEXT PRIMARY KEY,
    actor_name TEXT NOT NULL,
    role TEXT NOT NULL,
    book_id TEXT NOT NULL,
    description TEXT NOT NULL,
    FOREIGN KEY(book_id) REFERENCES books(id)
);

CREATE TABLE IF NOT EXISTS accounts (
    id TEXT PRIMARY KEY,
    book_id TEXT NOT NULL,
    name TEXT NOT NULL,
    account_type TEXT NOT NULL CHECK(account_type IN ('cash_bank', 'clearing_transit')),
    balance_cents INTEGER NOT NULL,
    actual_balance_cents INTEGER NOT NULL,
    version INTEGER NOT NULL DEFAULT 1,
    reconciled_at TEXT,
    updated_at TEXT NOT NULL,
    FOREIGN KEY(book_id) REFERENCES books(id)
);

CREATE TABLE IF NOT EXISTS daily_revenues (
    id TEXT PRIMARY KEY,
    book_id TEXT NOT NULL,
    business_date TEXT NOT NULL,
    channel TEXT NOT NULL,
    channel_label TEXT NOT NULL,
    amount_cents INTEGER NOT NULL,
    created_at TEXT NOT NULL,
    FOREIGN KEY(book_id) REFERENCES books(id)
);

CREATE TABLE IF NOT EXISTS counterparties (
    id TEXT PRIMARY KEY,
    book_id TEXT NOT NULL,
    name TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('supplier', 'customer', 'both')),
    contact TEXT,
    created_at TEXT NOT NULL,
    FOREIGN KEY(book_id) REFERENCES books(id)
);

CREATE TABLE IF NOT EXISTS member_prepaid_accounts (
    id TEXT PRIMARY KEY,
    book_id TEXT NOT NULL,
    member_name TEXT NOT NULL,
    principal_cents INTEGER NOT NULL,
    gift_cents INTEGER NOT NULL DEFAULT 0,
    version INTEGER NOT NULL DEFAULT 1,
    updated_at TEXT NOT NULL,
    UNIQUE(book_id, member_name),
    FOREIGN KEY(book_id) REFERENCES books(id)
);

CREATE TABLE IF NOT EXISTS member_prepaid_events (
    id TEXT PRIMARY KEY,
    book_id TEXT NOT NULL,
    business_date TEXT NOT NULL,
    member_name TEXT NOT NULL,
    event_type TEXT NOT NULL CHECK(event_type IN ('topup', 'offset', 'consume')),
    account_id TEXT,
    principal_delta_cents INTEGER NOT NULL,
    gift_delta_cents INTEGER NOT NULL DEFAULT 0,
    receipt_no TEXT,
    group_id TEXT,
    note TEXT,
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    FOREIGN KEY(book_id) REFERENCES books(id)
);

CREATE TABLE IF NOT EXISTS credit_accounts (
    id TEXT PRIMARY KEY,
    book_id TEXT NOT NULL,
    customer_name TEXT NOT NULL,
    receivable_cents INTEGER NOT NULL,
    version INTEGER NOT NULL DEFAULT 1,
    updated_at TEXT NOT NULL,
    UNIQUE(book_id, customer_name),
    FOREIGN KEY(book_id) REFERENCES books(id)
);

CREATE TABLE IF NOT EXISTS credit_repayments (
    id TEXT PRIMARY KEY,
    book_id TEXT NOT NULL,
    business_date TEXT NOT NULL,
    customer_name TEXT NOT NULL,
    cash_account_id TEXT,
    cash_amount_cents INTEGER NOT NULL DEFAULT 0,
    transit_account_id TEXT,
    transit_amount_cents INTEGER NOT NULL DEFAULT 0,
    prepaid_offset_cents INTEGER NOT NULL DEFAULT 0,
    prepaid_receipt_no TEXT,
    total_repaid_cents INTEGER NOT NULL,
    group_id TEXT NOT NULL,
    note TEXT,
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    FOREIGN KEY(book_id) REFERENCES books(id)
);

CREATE TABLE IF NOT EXISTS cash_movements (
    id TEXT PRIMARY KEY,
    book_id TEXT NOT NULL,
    business_date TEXT NOT NULL,
    actual_date TEXT NOT NULL,
    account_id TEXT NOT NULL,
    direction TEXT NOT NULL CHECK(direction IN ('in', 'out')),
    amount_cents INTEGER NOT NULL,
    original_amount_cents INTEGER NOT NULL,
    category TEXT NOT NULL,
    counterparty_name TEXT,
    summary TEXT NOT NULL,
    source TEXT NOT NULL,
    group_id TEXT,
    review_status TEXT NOT NULL DEFAULT 'unreviewed' CHECK(review_status IN ('unreviewed', 'reviewed')),
    reviewed_by TEXT,
    reviewed_at TEXT,
    review_note TEXT,
    is_zeroed INTEGER NOT NULL DEFAULT 0,
    zero_reason TEXT,
    version INTEGER NOT NULL DEFAULT 1,
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    FOREIGN KEY(book_id) REFERENCES books(id),
    FOREIGN KEY(account_id) REFERENCES accounts(id)
);

CREATE TABLE IF NOT EXISTS payment_allocations (
    id TEXT PRIMARY KEY,
    book_id TEXT NOT NULL,
    movement_id TEXT NOT NULL,
    expense_month TEXT,
    category TEXT,
    cost_center TEXT,
    counterparty_name TEXT,
    amount_cents INTEGER NOT NULL,
    note TEXT,
    created_at TEXT NOT NULL,
    FOREIGN KEY(book_id) REFERENCES books(id),
    FOREIGN KEY(movement_id) REFERENCES cash_movements(id)
);

CREATE TABLE IF NOT EXISTS platform_settlements (
    id TEXT PRIMARY KEY,
    book_id TEXT NOT NULL,
    settlement_date TEXT NOT NULL,
    platform_account_id TEXT NOT NULL,
    bank_account_id TEXT NOT NULL,
    net_received_cents INTEGER NOT NULL,
    fee_cents INTEGER NOT NULL,
    gross_settled_cents INTEGER NOT NULL,
    day_allocations_json TEXT,
    group_id TEXT NOT NULL,
    note TEXT,
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    FOREIGN KEY(book_id) REFERENCES books(id)
);

CREATE TABLE IF NOT EXISTS audit_logs (
    id TEXT PRIMARY KEY,
    book_id TEXT NOT NULL,
    actor_id TEXT NOT NULL,
    actor_name TEXT NOT NULL,
    actor_role TEXT NOT NULL,
    channel TEXT NOT NULL,
    tool_name TEXT NOT NULL,
    target_id TEXT,
    idempotency_key TEXT,
    summary TEXT NOT NULL,
    before_json TEXT,
    after_json TEXT,
    delta_json TEXT,
    args_json TEXT,
    created_at TEXT NOT NULL,
    FOREIGN KEY(book_id) REFERENCES books(id)
);

CREATE TABLE IF NOT EXISTS idempotency_keys (
    book_id TEXT NOT NULL,
    idempotency_key TEXT NOT NULL,
    tool_name TEXT NOT NULL,
    actor_id TEXT NOT NULL,
    response_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY(book_id, idempotency_key)
);

CREATE INDEX IF NOT EXISTS idx_movements_book_date ON cash_movements(book_id, business_date);
CREATE INDEX IF NOT EXISTS idx_movements_review ON cash_movements(book_id, review_status);
CREATE INDEX IF NOT EXISTS idx_audit_book_created ON audit_logs(book_id, created_at DESC);
"#;

/// Opens (or creates) the SQLite database with WAL + foreign keys and seeds `book_longlin` if empty.
pub fn open_db(path: Option<&Path>) -> Result<Connection, CliError> {
    let conn = match path {
        Some(p) if p.to_str() == Some(":memory:") => Connection::open_in_memory()?,
        Some(p) => {
            if let Some(parent) = p.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent).map_err(|e| {
                        CliError::Internal(format!(
                            "failed to create database directory {}: {e}",
                            parent.display()
                        ))
                    })?;
                }
            }
            Connection::open(p)?
        }
        None => {
            let default_path = Path::new(DEFAULT_DB_PATH);
            if let Some(parent) = default_path.parent() {
                fs::create_dir_all(parent).map_err(|e| {
                    CliError::Internal(format!(
                        "failed to create database directory {}: {e}",
                        parent.display()
                    ))
                })?;
            }
            Connection::open(default_path)?
        }
    };

    configure_and_init(&conn)?;
    Ok(conn)
}

/// Opens an isolated in-memory database initialized with schema and baseline seed (for tests).
pub fn open_in_memory_db() -> Result<Connection, CliError> {
    let conn = Connection::open_in_memory()?;
    configure_and_init(&conn)?;
    Ok(conn)
}

fn configure_and_init(conn: &Connection) -> Result<(), CliError> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;",
    )?;
    conn.execute_batch(SCHEMA_SQL)?;
    seed_if_empty(conn)?;
    Ok(())
}
