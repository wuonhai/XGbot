use agent_protocol::{
    compute_five_line_delta, format_cents_yuan, ActorContext, BeforeAfterPreview,
    CliExecuteResponse, ConflictPayload, FieldChange, FiveLineDelta, FiveLineSnapshot,
    ToolRiskLevel,
};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::error::CliError;
use crate::manifest::authorize_tool;
use crate::seed::DEFAULT_BUSINESS_DATE;

/// Resolves canonical account IDs while accepting legacy/short aliases seamlessly.
pub fn resolve_account_id(raw: &str) -> &str {
    match raw.trim() {
        "acc_wechat" => "acc_wechat_biz",
        "acc_alipay" => "acc_alipay_biz",
        "acc_transit_old_qr" => "acc_old_pos_transit",
        "acc_transit_new_qr" => "acc_pos_transit",
        "acc_transit_meituan" => "acc_meituan_transit",
        "acc_transit_douyin" => "acc_douyin_transit",
        other => other,
    }
}

fn short_id(prefix: &str) -> String {
    let raw = Uuid::new_v4().simple().to_string();
    format!("{prefix}_{}", &raw[..10])
}

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339()
}

fn get_str<'a>(args: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for k in keys {
        if let Some(s) = args.get(*k).and_then(|v| v.as_str()) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

fn get_i64(args: &Value, keys: &[&str]) -> Option<i64> {
    for k in keys {
        if let Some(n) = args.get(*k).and_then(|v| v.as_i64()) {
            return Some(n);
        }
    }
    None
}

fn get_u64(args: &Value, keys: &[&str]) -> Option<u64> {
    for k in keys {
        if let Some(n) = args.get(*k).and_then(|v| v.as_u64()) {
            return Some(n);
        }
    }
    None
}

/// Computes the exact integer-cents Five-Line Snapshot for `(book_id, business_date)`.
pub fn compute_five_line_snapshot(
    conn: &Connection,
    book_id: &str,
    business_date: &str,
) -> Result<FiveLineSnapshot, CliError> {
    let daily_revenue_cents: i64 = conn.query_row(
        "SELECT COALESCE(SUM(amount_cents), 0) FROM daily_revenues WHERE book_id = ?1 AND business_date = ?2",
        params![book_id, business_date],
        |r| r.get(0),
    )?;
    let cash_bank_balance_cents: i64 = conn.query_row(
        "SELECT COALESCE(SUM(balance_cents), 0) FROM accounts WHERE book_id = ?1 AND account_type = 'cash_bank'",
        params![book_id],
        |r| r.get(0),
    )?;
    let platform_transit_cents: i64 = conn.query_row(
        "SELECT COALESCE(SUM(balance_cents), 0) FROM accounts WHERE book_id = ?1 AND account_type = 'clearing_transit'",
        params![book_id],
        |r| r.get(0),
    )?;
    let member_principal_cents: i64 = conn.query_row(
        "SELECT COALESCE(SUM(principal_cents), 0) FROM member_prepaid_accounts WHERE book_id = ?1",
        params![book_id],
        |r| r.get(0),
    )?;
    let credit_receivable_cents: i64 = conn.query_row(
        "SELECT COALESCE(SUM(receivable_cents), 0) FROM credit_accounts WHERE book_id = ?1",
        params![book_id],
        |r| r.get(0),
    )?;

    Ok(FiveLineSnapshot {
        daily_revenue_cents,
        cash_bank_balance_cents,
        platform_transit_cents,
        member_principal_cents,
        credit_receivable_cents,
    })
}

fn get_book_name(conn: &Connection, book_id: &str) -> Result<String, CliError> {
    let name: Option<String> = conn
        .query_row("SELECT name FROM books WHERE id = ?1", params![book_id], |r| {
            r.get(0)
        })
        .optional()?;
    name.ok_or_else(|| CliError::Validation(format!("账套不存在: {book_id}")))
}

#[derive(Debug, Clone)]
struct AccountRow {
    id: String,
    name: String,
    account_type: String,
    balance_cents: i64,
    actual_balance_cents: i64,
    version: u64,
    reconciled_at: Option<String>,
}

fn load_account(conn: &Connection, book_id: &str, raw_id: &str) -> Result<AccountRow, CliError> {
    let resolved = resolve_account_id(raw_id);
    let row = conn
        .query_row(
            "SELECT id, name, account_type, balance_cents, actual_balance_cents, version, reconciled_at
             FROM accounts WHERE book_id = ?1 AND id = ?2",
            params![book_id, resolved],
            |r| {
                Ok(AccountRow {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    account_type: r.get(2)?,
                    balance_cents: r.get(3)?,
                    actual_balance_cents: r.get(4)?,
                    version: r.get::<_, i64>(5)? as u64,
                    reconciled_at: r.get(6)?,
                })
            },
        )
        .optional()?;
    row.ok_or_else(|| CliError::Validation(format!("资金账户不存在: {raw_id}")))
}

fn account_row_to_json(a: &AccountRow) -> Value {
    json!({
        "id": a.id,
        "name": a.name,
        "account_type": a.account_type,
        "balance_cents": a.balance_cents,
        "actual_balance_cents": a.actual_balance_cents,
        "diff_cents": a.actual_balance_cents - a.balance_cents,
        "version": a.version,
        "reconciled_at": a.reconciled_at,
    })
}

#[derive(Debug, Clone)]
struct MovementRow {
    id: String,
    business_date: String,
    actual_date: String,
    account_id: String,
    direction: String,
    amount_cents: i64,
    original_amount_cents: i64,
    category: String,
    counterparty_name: Option<String>,
    summary: String,
    source: String,
    group_id: Option<String>,
    review_status: String,
    reviewed_by: Option<String>,
    reviewed_at: Option<String>,
    review_note: Option<String>,
    is_zeroed: bool,
    zero_reason: Option<String>,
    version: u64,
    created_by: String,
    created_at: String,
}

fn load_movement(conn: &Connection, book_id: &str, id: &str) -> Result<MovementRow, CliError> {
    let row = conn
        .query_row(
            "SELECT id, business_date, actual_date, account_id, direction, amount_cents, original_amount_cents,
                    category, counterparty_name, summary, source, group_id, review_status, reviewed_by, reviewed_at,
                    review_note, is_zeroed, zero_reason, version, created_by, created_at
             FROM cash_movements WHERE book_id = ?1 AND id = ?2",
            params![book_id, id],
            |r| {
                Ok(MovementRow {
                    id: r.get(0)?,
                    business_date: r.get(1)?,
                    actual_date: r.get(2)?,
                    account_id: r.get(3)?,
                    direction: r.get(4)?,
                    amount_cents: r.get(5)?,
                    original_amount_cents: r.get(6)?,
                    category: r.get(7)?,
                    counterparty_name: r.get(8)?,
                    summary: r.get(9)?,
                    source: r.get(10)?,
                    group_id: r.get(11)?,
                    review_status: r.get(12)?,
                    reviewed_by: r.get(13)?,
                    reviewed_at: r.get(14)?,
                    review_note: r.get(15)?,
                    is_zeroed: r.get::<_, i64>(16)? != 0,
                    zero_reason: r.get(17)?,
                    version: r.get::<_, i64>(18)? as u64,
                    created_by: r.get(19)?,
                    created_at: r.get(20)?,
                })
            },
        )
        .optional()?;
    row.ok_or_else(|| CliError::Validation(format!("资金流水不存在: {id}")))
}

fn movement_row_to_json(m: &MovementRow) -> Value {
    json!({
        "id": m.id,
        "business_date": m.business_date,
        "actual_date": m.actual_date,
        "account_id": m.account_id,
        "direction": m.direction,
        "amount_cents": m.amount_cents,
        "original_amount_cents": m.original_amount_cents,
        "category": m.category,
        "counterparty_name": m.counterparty_name,
        "summary": m.summary,
        "source": m.source,
        "group_id": m.group_id,
        "review_status": m.review_status,
        "reviewed_by": m.reviewed_by,
        "reviewed_at": m.reviewed_at,
        "review_note": m.review_note,
        "is_zeroed": m.is_zeroed,
        "zero_reason": m.zero_reason,
        "version": m.version,
        "created_by": m.created_by,
        "created_at": m.created_at,
    })
}

fn resolve_movement_id(
    conn: &Connection,
    book_id: &str,
    raw_id: &str,
    mode: &str,
) -> Result<String, CliError> {
    if raw_id != "mov_latest" {
        return Ok(raw_id.to_string());
    }
    let sql = match mode {
        "zero" => {
            "SELECT id FROM cash_movements
             WHERE book_id = ?1 AND is_zeroed = 0 AND review_status = 'unreviewed' AND group_id IS NULL
             ORDER BY created_at DESC, id DESC LIMIT 1"
        }
        "review_approve" => {
            "SELECT id FROM cash_movements
             WHERE book_id = ?1 AND review_status = 'unreviewed'
             ORDER BY created_at DESC, id DESC LIMIT 1"
        }
        "review_revoke" => {
            "SELECT id FROM cash_movements
             WHERE book_id = ?1 AND review_status = 'reviewed'
             ORDER BY created_at DESC, id DESC LIMIT 1"
        }
        _ => {
            "SELECT id FROM cash_movements
             WHERE book_id = ?1 AND is_zeroed = 0 AND review_status = 'unreviewed'
             ORDER BY created_at DESC, id DESC LIMIT 1"
        }
    };
    let found: Option<String> = conn.query_row(sql, params![book_id], |r| r.get(0)).optional()?;
    found.ok_or_else(|| CliError::Validation("当前账套没有符合条件的可操作流水记录".into()))
}

fn check_version(
    target_id: &str,
    expected: Option<u64>,
    current: u64,
    latest_record: Value,
) -> Result<(), CliError> {
    if let Some(exp) = expected {
        if exp != current {
            return Err(CliError::Conflict(Box::new(ConflictPayload {
                code: "VERSION_CONFLICT".into(),
                target_id: Some(target_id.to_string()),
                expected_version: Some(exp),
                latest_version: current,
                message: format!(
                    "乐观锁版本冲突：记录 {target_id} 期望版本 v{exp}，当前最新版本已变更为 v{current}，请刷新后重试"
                ),
                latest_record: Some(latest_record),
            })));
        }
    }
    Ok(())
}

/// Computes a real dry-run `BeforeAfterPreview` inside `BEGIN IMMEDIATE` + `ROLLBACK`.
/// Guarantees zero persistent mutation to SQLite.
pub fn preview_tool(
    conn: &mut Connection,
    actor: &ActorContext,
    tool_name: &str,
    args: &Value,
    expected_version_flag: Option<u64>,
    idempotency_key_flag: Option<&str>,
) -> Result<BeforeAfterPreview, CliError> {
    let desc = authorize_tool(actor, tool_name)?;
    let business_date = get_str(args, &["business_date", "settlement_date", "date"])
        .unwrap_or(DEFAULT_BUSINESS_DATE)
        .to_string();

    if desc.risk_level == ToolRiskLevel::Read {
        let snap = compute_five_line_snapshot(conn, &actor.book_id, &business_date)?;
        return Ok(BeforeAfterPreview {
            summary: format!("只读工具 {}（无账务写入变动）", desc.title),
            target_id: None,
            expected_version: None,
            idempotency_key: idempotency_key_flag
                .map(|s| s.to_string())
                .unwrap_or_else(|| short_id("read")),
            before: snap,
            after: snap,
            delta: FiveLineDelta::default(),
            field_changes: Vec::new(),
        });
    }

    let expected_version = expected_version_flag.or_else(|| get_u64(args, &["expected_version"]));
    let idem_key = idempotency_key_flag
        .map(|s| s.to_string())
        .or_else(|| get_str(args, &["idempotency_key"]).map(|s| s.to_string()))
        .unwrap_or_else(|| short_id("idem"));

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let before = compute_five_line_snapshot(&tx, &actor.book_id, &business_date)?;
    let outcome = apply_write_mutation(&tx, actor, tool_name, args, expected_version, &idem_key)?;
    let after = compute_five_line_snapshot(&tx, &actor.book_id, &business_date)?;
    let delta = compute_five_line_delta(before, after);

    // Explicitly rollback dry-run transaction so persistent DB state is untouched!
    tx.rollback()?;

    Ok(BeforeAfterPreview {
        summary: outcome.summary,
        target_id: outcome.target_id,
        expected_version: outcome.target_version_before,
        idempotency_key: idem_key,
        before,
        after,
        delta,
        field_changes: outcome.field_changes,
    })
}

/// Executes a read or write tool with RBAC, ACID transaction, idempotency replay,
/// optimistic lock version check, and audit logging.
pub fn execute_tool(
    conn: &mut Connection,
    actor: &ActorContext,
    tool_name: &str,
    args: &Value,
    expected_version_flag: Option<u64>,
    idempotency_key_flag: Option<&str>,
    channel: &str,
) -> Result<CliExecuteResponse, CliError> {
    let desc = authorize_tool(actor, tool_name)?;

    if desc.risk_level == ToolRiskLevel::Read {
        let result = execute_read_tool(conn, actor, tool_name, args)?;
        return Ok(CliExecuteResponse::success(result));
    }

    let business_date = get_str(args, &["business_date", "settlement_date", "date"])
        .unwrap_or(DEFAULT_BUSINESS_DATE)
        .to_string();
    let expected_version = expected_version_flag.or_else(|| get_u64(args, &["expected_version"]));
    let idem_key = idempotency_key_flag
        .map(|s| s.to_string())
        .or_else(|| get_str(args, &["idempotency_key"]).map(|s| s.to_string()))
        .unwrap_or_else(|| short_id("idem"));

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

    // 1. Idempotency replay check BEFORE optimistic lock check
    let cached: Option<String> = tx
        .query_row(
            "SELECT response_json FROM idempotency_keys WHERE book_id = ?1 AND idempotency_key = ?2",
            params![&actor.book_id, &idem_key],
            |r| r.get(0),
        )
        .optional()?;

    if let Some(raw_cached) = cached {
        tx.rollback()?;
        let mut val: Value = serde_json::from_str(&raw_cached)?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert("idempotent_replay".into(), json!(true));
        }
        return Ok(CliExecuteResponse::success(val));
    }

    // 2. Capture before snapshot and apply ACID mutation
    let before = compute_five_line_snapshot(&tx, &actor.book_id, &business_date)?;
    let outcome = apply_write_mutation(&tx, actor, tool_name, args, expected_version, &idem_key)?;
    let after = compute_five_line_snapshot(&tx, &actor.book_id, &business_date)?;
    let delta = compute_five_line_delta(before, after);

    // 3. Persist audit log
    let audit_id = short_id("aud");
    let ts = now_rfc3339();
    tx.execute(
        "INSERT INTO audit_logs
         (id, book_id, actor_id, actor_name, actor_role, channel, tool_name, target_id,
          idempotency_key, summary, before_json, after_json, delta_json, args_json, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
        params![
            &audit_id,
            &actor.book_id,
            &actor.actor_id,
            &actor.actor_name,
            actor.role.as_str(),
            channel,
            tool_name,
            &outcome.target_id,
            &idem_key,
            &outcome.summary,
            serde_json::to_string(&before)?,
            serde_json::to_string(&after)?,
            serde_json::to_string(&delta)?,
            serde_json::to_string(args)?,
            &ts
        ],
    )?;

    // 4. Assemble response payload and cache in idempotency_keys
    let mut payload = outcome.result_payload;
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("summary".into(), json!(outcome.summary));
        obj.insert("target_id".into(), json!(outcome.target_id));
        obj.insert("idempotency_key".into(), json!(idem_key));
        obj.insert("idempotent_replay".into(), json!(false));
        obj.insert("audit_log_id".into(), json!(audit_id));
        obj.insert("before".into(), serde_json::to_value(before)?);
        obj.insert("after".into(), serde_json::to_value(after)?);
        obj.insert("delta".into(), serde_json::to_value(delta)?);
        obj.insert("snapshot".into(), serde_json::to_value(after)?);
    }

    tx.execute(
        "INSERT INTO idempotency_keys (book_id, idempotency_key, tool_name, actor_id, response_json, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            &actor.book_id,
            &idem_key,
            tool_name,
            &actor.actor_id,
            serde_json::to_string(&payload)?,
            &ts
        ],
    )?;

    tx.commit()?;
    Ok(CliExecuteResponse::success(payload))
}

// ─── Read tools ───────────────────────────────────────────────────────────────

fn execute_read_tool(
    conn: &Connection,
    actor: &ActorContext,
    tool_name: &str,
    args: &Value,
) -> Result<Value, CliError> {
    match tool_name {
        "get_five_line_snapshot" => read_five_line_snapshot(conn, actor, args),
        "list_cash_movements" => read_list_cash_movements(conn, actor, args),
        "list_accounts" => read_list_accounts(conn, actor, args),
        "list_counterparties" => read_list_counterparties(conn, actor, args),
        "get_boss_dashboard" => read_boss_dashboard(conn, actor, args),
        "list_audit_logs" => read_list_audit_logs(conn, actor, args),
        "run_python_analysis" => read_python_analysis_stub(conn, actor, args),
        other => Err(CliError::Validation(format!("未知只读工具: {other}"))),
    }
}

fn read_five_line_snapshot(
    conn: &Connection,
    actor: &ActorContext,
    args: &Value,
) -> Result<Value, CliError> {
    let business_date =
        get_str(args, &["business_date", "date"]).unwrap_or(DEFAULT_BUSINESS_DATE);
    let book_name = get_book_name(conn, &actor.book_id)?;
    let snap = compute_five_line_snapshot(conn, &actor.book_id, business_date)?;

    let mut rev_stmt = conn.prepare(
        "SELECT id, channel, channel_label, amount_cents
         FROM daily_revenues WHERE book_id = ?1 AND business_date = ?2 ORDER BY amount_cents DESC",
    )?;
    let revenues: Vec<Value> = rev_stmt
        .query_map(params![&actor.book_id, business_date], |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "channel": r.get::<_, String>(1)?,
                "channel_label": r.get::<_, String>(2)?,
                "amount_cents": r.get::<_, i64>(3)?,
            }))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(json!({
        "book_id": actor.book_id,
        "book_name": book_name,
        "business_date": business_date,
        "daily_revenue_cents": snap.daily_revenue_cents,
        "cash_bank_balance_cents": snap.cash_bank_balance_cents,
        "platform_transit_cents": snap.platform_transit_cents,
        "member_principal_cents": snap.member_principal_cents,
        "credit_receivable_cents": snap.credit_receivable_cents,
        "total_funds_cents": snap.cash_bank_balance_cents + snap.platform_transit_cents,
        "snapshot": snap,
        "revenues": revenues,
    }))
}

fn read_list_cash_movements(
    conn: &Connection,
    actor: &ActorContext,
    args: &Value,
) -> Result<Value, CliError> {
    let date_filter = get_str(args, &["date", "business_date"]);
    let review_filter = get_str(args, &["review_status"]);
    let account_filter = get_str(args, &["account_id"]).map(resolve_account_id);
    let direction_filter = get_str(args, &["direction"]);
    let limit = get_i64(args, &["limit"]).unwrap_or(50).clamp(1, 200);

    let mut stmt = conn.prepare(
        "SELECT id, business_date, actual_date, account_id, direction, amount_cents, original_amount_cents,
                category, counterparty_name, summary, source, group_id, review_status, reviewed_by, reviewed_at,
                review_note, is_zeroed, zero_reason, version, created_by, created_at
         FROM cash_movements
         WHERE book_id = ?1
           AND (?2 IS NULL OR business_date = ?2)
           AND (?3 IS NULL OR review_status = ?3)
           AND (?4 IS NULL OR account_id = ?4)
           AND (?5 IS NULL OR direction = ?5)
         ORDER BY created_at DESC, id DESC
         LIMIT ?6",
    )?;

    let rows: Vec<MovementRow> = stmt
        .query_map(
            params![
                &actor.book_id,
                date_filter,
                review_filter,
                account_filter,
                direction_filter,
                limit
            ],
            |r| {
                Ok(MovementRow {
                    id: r.get(0)?,
                    business_date: r.get(1)?,
                    actual_date: r.get(2)?,
                    account_id: r.get(3)?,
                    direction: r.get(4)?,
                    amount_cents: r.get(5)?,
                    original_amount_cents: r.get(6)?,
                    category: r.get(7)?,
                    counterparty_name: r.get(8)?,
                    summary: r.get(9)?,
                    source: r.get(10)?,
                    group_id: r.get(11)?,
                    review_status: r.get(12)?,
                    reviewed_by: r.get(13)?,
                    reviewed_at: r.get(14)?,
                    review_note: r.get(15)?,
                    is_zeroed: r.get::<_, i64>(16)? != 0,
                    zero_reason: r.get(17)?,
                    version: r.get::<_, i64>(18)? as u64,
                    created_by: r.get(19)?,
                    created_at: r.get(20)?,
                })
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;

    let mut total_in_cents = 0i64;
    let mut total_out_cents = 0i64;
    let movements: Vec<Value> = rows
        .iter()
        .map(|m| {
            if !m.is_zeroed {
                if m.direction == "in" {
                    total_in_cents += m.amount_cents;
                } else {
                    total_out_cents += m.amount_cents;
                }
            }
            movement_row_to_json(m)
        })
        .collect();

    Ok(json!({
        "book_id": actor.book_id,
        "count": movements.len(),
        "total_in_cents": total_in_cents,
        "total_out_cents": total_out_cents,
        "movements": movements,
    }))
}

fn read_list_accounts(
    conn: &Connection,
    actor: &ActorContext,
    args: &Value,
) -> Result<Value, CliError> {
    let type_filter = get_str(args, &["account_type"]);
    let mut stmt = conn.prepare(
        "SELECT id, name, account_type, balance_cents, actual_balance_cents, version, reconciled_at
         FROM accounts
         WHERE book_id = ?1 AND (?2 IS NULL OR account_type = ?2)
         ORDER BY account_type ASC, balance_cents DESC",
    )?;
    let rows: Vec<AccountRow> = stmt
        .query_map(params![&actor.book_id, type_filter], |r| {
            Ok(AccountRow {
                id: r.get(0)?,
                name: r.get(1)?,
                account_type: r.get(2)?,
                balance_cents: r.get(3)?,
                actual_balance_cents: r.get(4)?,
                version: r.get::<_, i64>(5)? as u64,
                reconciled_at: r.get(6)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut cash_bank_total_cents = 0i64;
    let mut platform_transit_total_cents = 0i64;
    let accounts: Vec<Value> = rows
        .iter()
        .map(|a| {
            if a.account_type == "cash_bank" {
                cash_bank_total_cents += a.balance_cents;
            } else {
                platform_transit_total_cents += a.balance_cents;
            }
            account_row_to_json(a)
        })
        .collect();

    Ok(json!({
        "book_id": actor.book_id,
        "count": accounts.len(),
        "cash_bank_total_cents": cash_bank_total_cents,
        "platform_transit_total_cents": platform_transit_total_cents,
        "grand_total_cents": cash_bank_total_cents + platform_transit_total_cents,
        "accounts": accounts,
    }))
}

fn read_list_counterparties(
    conn: &Connection,
    actor: &ActorContext,
    args: &Value,
) -> Result<Value, CliError> {
    let kind_filter = get_str(args, &["kind"]);
    let search_filter = get_str(args, &["search"]).map(|s| format!("%{s}%"));

    let mut stmt = conn.prepare(
        "SELECT id, name, kind, contact, created_at
         FROM counterparties
         WHERE book_id = ?1
           AND (?2 IS NULL OR kind = ?2)
           AND (?3 IS NULL OR name LIKE ?3)
         ORDER BY name ASC",
    )?;
    let items: Vec<Value> = stmt
        .query_map(params![&actor.book_id, kind_filter, search_filter], |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "name": r.get::<_, String>(1)?,
                "kind": r.get::<_, String>(2)?,
                "contact": r.get::<_, Option<String>>(3)?,
                "created_at": r.get::<_, String>(4)?,
            }))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(json!({
        "book_id": actor.book_id,
        "count": items.len(),
        "counterparties": items,
    }))
}

fn read_boss_dashboard(
    conn: &Connection,
    actor: &ActorContext,
    args: &Value,
) -> Result<Value, CliError> {
    let period = get_str(args, &["period"]).unwrap_or("month");
    let date = get_str(args, &["date", "business_date"]).unwrap_or(DEFAULT_BUSINESS_DATE);
    let book_name = get_book_name(conn, &actor.book_id)?;
    let snap = compute_five_line_snapshot(conn, &actor.book_id, date)?;

    let unreviewed_count: i64 = conn.query_row(
        "SELECT COUNT(1) FROM cash_movements WHERE book_id = ?1 AND review_status = 'unreviewed' AND is_zeroed = 0",
        params![&actor.book_id],
        |r| r.get(0),
    )?;
    let daily_inflow_cents: i64 = conn.query_row(
        "SELECT COALESCE(SUM(amount_cents), 0) FROM cash_movements
         WHERE book_id = ?1 AND business_date = ?2 AND direction = 'in' AND is_zeroed = 0",
        params![&actor.book_id, date],
        |r| r.get(0),
    )?;
    let daily_outflow_cents: i64 = conn.query_row(
        "SELECT COALESCE(SUM(amount_cents), 0) FROM cash_movements
         WHERE book_id = ?1 AND business_date = ?2 AND direction = 'out' AND is_zeroed = 0",
        params![&actor.book_id, date],
        |r| r.get(0),
    )?;

    let mut acc_stmt = conn.prepare(
        "SELECT id, name, account_type, balance_cents FROM accounts
         WHERE book_id = ?1 ORDER BY balance_cents DESC LIMIT 6",
    )?;
    let top_accounts: Vec<Value> = acc_stmt
        .query_map(params![&actor.book_id], |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "name": r.get::<_, String>(1)?,
                "account_type": r.get::<_, String>(2)?,
                "balance_cents": r.get::<_, i64>(3)?,
            }))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut cr_stmt = conn.prepare(
        "SELECT id, customer_name, receivable_cents, version FROM credit_accounts
         WHERE book_id = ?1 ORDER BY receivable_cents DESC",
    )?;
    let credit_customers: Vec<Value> = cr_stmt
        .query_map(params![&actor.book_id], |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "customer_name": r.get::<_, String>(1)?,
                "receivable_cents": r.get::<_, i64>(2)?,
                "version": r.get::<_, i64>(3)?,
            }))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let total_funds = snap.cash_bank_balance_cents + snap.platform_transit_cents;
    let summary = format!(
        "{book_name} ({date} / {period})：总资金 {}（实有资金 {} + 平台在途 {}），当日营收 {}，会员预存本金 {}，挂账应收 {}，待复核流水 {} 笔。",
        format_cents_yuan(total_funds),
        format_cents_yuan(snap.cash_bank_balance_cents),
        format_cents_yuan(snap.platform_transit_cents),
        format_cents_yuan(snap.daily_revenue_cents),
        format_cents_yuan(snap.member_principal_cents),
        format_cents_yuan(snap.credit_receivable_cents),
        unreviewed_count
    );

    Ok(json!({
        "book_id": actor.book_id,
        "book_name": book_name,
        "period": period,
        "date": date,
        "summary": summary,
        "snapshot": snap,
        "total_funds_cents": total_funds,
        "daily_inflow_cents": daily_inflow_cents,
        "daily_outflow_cents": daily_outflow_cents,
        "unreviewed_movement_count": unreviewed_count,
        "top_accounts": top_accounts,
        "credit_customers": credit_customers,
    }))
}

fn read_list_audit_logs(
    conn: &Connection,
    actor: &ActorContext,
    args: &Value,
) -> Result<Value, CliError> {
    let limit = get_i64(args, &["limit"]).unwrap_or(20).clamp(1, 200);
    let tool_filter = get_str(args, &["tool_name"]);
    let actor_filter = get_str(args, &["actor_id"]);

    let mut stmt = conn.prepare(
        "SELECT id, actor_id, actor_name, actor_role, channel, tool_name, target_id,
                idempotency_key, summary, before_json, after_json, delta_json, created_at
         FROM audit_logs
         WHERE book_id = ?1
           AND (?2 IS NULL OR tool_name = ?2)
           AND (?3 IS NULL OR actor_id = ?3)
         ORDER BY created_at DESC, id DESC
         LIMIT ?4",
    )?;
    let logs: Vec<Value> = stmt
        .query_map(
            params![&actor.book_id, tool_filter, actor_filter, limit],
            |r| {
                let before_raw: Option<String> = r.get(9)?;
                let after_raw: Option<String> = r.get(10)?;
                let delta_raw: Option<String> = r.get(11)?;
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "actor_id": r.get::<_, String>(1)?,
                    "actor_name": r.get::<_, String>(2)?,
                    "actor_role": r.get::<_, String>(3)?,
                    "channel": r.get::<_, String>(4)?,
                    "tool_name": r.get::<_, String>(5)?,
                    "target_id": r.get::<_, Option<String>>(6)?,
                    "idempotency_key": r.get::<_, Option<String>>(7)?,
                    "summary": r.get::<_, String>(8)?,
                    "before": before_raw.and_then(|s| serde_json::from_str::<Value>(&s).ok()),
                    "after": after_raw.and_then(|s| serde_json::from_str::<Value>(&s).ok()),
                    "delta": delta_raw.and_then(|s| serde_json::from_str::<Value>(&s).ok()),
                    "created_at": r.get::<_, String>(12)?,
                }))
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(json!({
        "book_id": actor.book_id,
        "count": logs.len(),
        "logs": logs,
    }))
}

fn read_python_analysis_stub(
    conn: &Connection,
    actor: &ActorContext,
    args: &Value,
) -> Result<Value, CliError> {
    let prompt = get_str(args, &["prompt"]).unwrap_or("五线资金结构与风险分析");
    let snap = compute_five_line_snapshot(conn, &actor.book_id, DEFAULT_BUSINESS_DATE)?;
    let total_funds = snap.cash_bank_balance_cents + snap.platform_transit_cents;
    let cash_ratio = if total_funds > 0 {
        (snap.cash_bank_balance_cents as f64 / total_funds as f64) * 100.0
    } else {
        0.0
    };
    let prepaid_coverage = if snap.member_principal_cents > 0 {
        snap.cash_bank_balance_cents as f64 / snap.member_principal_cents as f64
    } else {
        0.0
    };
    let stdout = format!(
        "[readonly-cli-fallback] 分析主题: {prompt}\n总资金: {} | 实有资金占比: {:.2}% | 实有资金对会员预存覆盖倍数: {:.2}x | 挂账应收: {}",
        format_cents_yuan(total_funds),
        cash_ratio,
        prepaid_coverage,
        format_cents_yuan(snap.credit_receivable_cents)
    );
    Ok(json!({
        "mode": "cli_readonly_summary",
        "note": "run_python_analysis 通常由 agent-runtime 在隔离沙盒中拦截执行；直接调用 CLI 返回只读指标摘要。",
        "stdout": stdout,
        "snapshot": snap,
    }))
}

// ─── Write tools (executed inside BEGIN IMMEDIATE transaction) ────────────────

struct WriteOutcome {
    summary: String,
    target_id: Option<String>,
    target_version_before: Option<u64>,
    field_changes: Vec<FieldChange>,
    result_payload: Value,
}

fn apply_write_mutation(
    tx: &Transaction<'_>,
    actor: &ActorContext,
    tool_name: &str,
    args: &Value,
    expected_version: Option<u64>,
    idempotency_key: &str,
) -> Result<WriteOutcome, CliError> {
    match tool_name {
        "create_cash_movement" => {
            write_create_cash_movement(tx, actor, args, expected_version, idempotency_key)
        }
        "zero_cash_movement" => write_zero_cash_movement(tx, actor, args, expected_version),
        "set_payment_allocations" => {
            write_set_payment_allocations(tx, actor, args, expected_version)
        }
        "record_platform_settlement" => {
            write_record_platform_settlement(tx, actor, args, expected_version)
        }
        "record_prepaid_topup" => write_record_prepaid_topup(tx, actor, args, expected_version),
        "record_credit_repayment" => {
            write_record_credit_repayment(tx, actor, args, expected_version)
        }
        "update_actual_balance" => write_update_actual_balance(tx, actor, args, expected_version),
        "review_cash_movement" => write_review_cash_movement(tx, actor, args, expected_version),
        other => Err(CliError::Validation(format!("未知写工具: {other}"))),
    }
}

fn write_create_cash_movement(
    tx: &Transaction<'_>,
    actor: &ActorContext,
    args: &Value,
    expected_version: Option<u64>,
    _idempotency_key: &str,
) -> Result<WriteOutcome, CliError> {
    let business_date = get_str(args, &["business_date", "date"]).unwrap_or(DEFAULT_BUSINESS_DATE);
    let actual_date = get_str(args, &["actual_date"]).unwrap_or(business_date);
    let raw_account_id = get_str(args, &["account_id"])
        .ok_or_else(|| CliError::Validation("缺少必填参数 account_id".into()))?;
    let raw_to_account = get_str(args, &["to_account_id"]);
    let direction = get_str(args, &["direction"]).unwrap_or(if raw_to_account.is_some() {
        "transfer"
    } else {
        "out"
    });
    let amount_cents = get_i64(args, &["amount_cents"])
        .ok_or_else(|| CliError::Validation("缺少必填参数 amount_cents".into()))?;
    if amount_cents <= 0 {
        return Err(CliError::Validation("amount_cents 必须大于 0（单位：分）".into()));
    }

    let source = get_str(args, &["source"]).unwrap_or("agent");
    let counterparty_name = get_str(args, &["counterparty_name"]).map(|s| s.to_string());
    let ts = now_rfc3339();

    let from_acc = load_account(tx, &actor.book_id, raw_account_id)?;
    check_version(
        &from_acc.id,
        expected_version,
        from_acc.version,
        account_row_to_json(&from_acc),
    )?;

    // Paired internal transfer
    if direction == "transfer" || raw_to_account.is_some() {
        let to_raw = raw_to_account
            .ok_or_else(|| CliError::Validation("内部调拨（transfer）必须提供 to_account_id".into()))?;
        let to_acc = load_account(tx, &actor.book_id, to_raw)?;
        if from_acc.id == to_acc.id {
            return Err(CliError::Validation("内部调拨转出账户与转入账户不能相同".into()));
        }

        let category = get_str(args, &["category"]).unwrap_or("内部调拨");
        let summary_text = get_str(args, &["summary"]).map(|s| s.to_string()).unwrap_or_else(|| {
            format!(
                "内部调拨：{} -> {} ({})",
                from_acc.name,
                to_acc.name,
                format_cents_yuan(amount_cents)
            )
        });
        let group_id = short_id("grp_xfer");
        let out_id = short_id("mov");
        let in_id = short_id("mov");

        let new_from_bal = from_acc.balance_cents - amount_cents;
        let new_to_bal = to_acc.balance_cents + amount_cents;

        tx.execute(
            "UPDATE accounts SET balance_cents = ?1, version = version + 1, updated_at = ?2 WHERE id = ?3",
            params![new_from_bal, &ts, &from_acc.id],
        )?;
        tx.execute(
            "UPDATE accounts SET balance_cents = ?1, version = version + 1, updated_at = ?2 WHERE id = ?3",
            params![new_to_bal, &ts, &to_acc.id],
        )?;

        tx.execute(
            "INSERT INTO cash_movements
             (id, book_id, business_date, actual_date, account_id, direction, amount_cents, original_amount_cents,
              category, counterparty_name, summary, source, group_id, review_status, is_zeroed, version, created_by, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'out', ?6, ?6, ?7, ?8, ?9, ?10, ?11, 'unreviewed', 0, 1, ?12, ?13, ?13)",
            params![
                &out_id,
                &actor.book_id,
                business_date,
                actual_date,
                &from_acc.id,
                amount_cents,
                category,
                &counterparty_name,
                format!("{summary_text} [转出]"),
                source,
                &group_id,
                &actor.actor_id,
                &ts
            ],
        )?;
        tx.execute(
            "INSERT INTO cash_movements
             (id, book_id, business_date, actual_date, account_id, direction, amount_cents, original_amount_cents,
              category, counterparty_name, summary, source, group_id, review_status, is_zeroed, version, created_by, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'in', ?6, ?6, ?7, ?8, ?9, ?10, ?11, 'unreviewed', 0, 1, ?12, ?13, ?13)",
            params![
                &in_id,
                &actor.book_id,
                business_date,
                actual_date,
                &to_acc.id,
                amount_cents,
                category,
                &counterparty_name,
                format!("{summary_text} [转入]"),
                source,
                &group_id,
                &actor.actor_id,
                &ts
            ],
        )?;

        return Ok(WriteOutcome {
            summary: format!(
                "内部调拨成对入账：{} → {} 金额 {}（分组 {}）",
                from_acc.name,
                to_acc.name,
                format_cents_yuan(amount_cents),
                group_id
            ),
            target_id: Some(from_acc.id.clone()),
            target_version_before: Some(from_acc.version),
            field_changes: vec![
                FieldChange {
                    label: format!("转出账户「{}」余额", from_acc.name),
                    before: Some(format_cents_yuan(from_acc.balance_cents)),
                    after: format_cents_yuan(new_from_bal),
                },
                FieldChange {
                    label: format!("转入账户「{}」余额", to_acc.name),
                    before: Some(format_cents_yuan(to_acc.balance_cents)),
                    after: format_cents_yuan(new_to_bal),
                },
            ],
            result_payload: json!({
                "group_id": group_id,
                "out_movement_id": out_id,
                "in_movement_id": in_id,
                "from_account_id": from_acc.id,
                "to_account_id": to_acc.id,
                "amount_cents": amount_cents,
            }),
        });
    }

    // Single manual income / expense movement
    if direction != "in" && direction != "out" {
        return Err(CliError::Validation(format!(
            "无效的收支方向 direction={direction}（仅支持 in / out / transfer）"
        )));
    }
    let signed_delta = if direction == "in" {
        amount_cents
    } else {
        -amount_cents
    };
    let new_balance = from_acc.balance_cents + signed_delta;
    let mov_id = short_id("mov");
    let category = get_str(args, &["category"]).unwrap_or(if direction == "in" {
        "其他收款"
    } else {
        "日常费用"
    });
    let summary_text = get_str(args, &["summary"]).map(|s| s.to_string()).unwrap_or_else(|| {
        format!(
            "{} {} {}",
            if direction == "in" { "收款" } else { "付款" },
            category,
            format_cents_yuan(amount_cents)
        )
    });

    tx.execute(
        "UPDATE accounts SET balance_cents = ?1, version = version + 1, updated_at = ?2 WHERE id = ?3",
        params![new_balance, &ts, &from_acc.id],
    )?;
    tx.execute(
        "INSERT INTO cash_movements
         (id, book_id, business_date, actual_date, account_id, direction, amount_cents, original_amount_cents,
          category, counterparty_name, summary, source, group_id, review_status, is_zeroed, version, created_by, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8, ?9, ?10, ?11, NULL, 'unreviewed', 0, 1, ?12, ?13, ?13)",
        params![
            &mov_id,
            &actor.book_id,
            business_date,
            actual_date,
            &from_acc.id,
            direction,
            amount_cents,
            category,
            &counterparty_name,
            &summary_text,
            source,
            &actor.actor_id,
            &ts
        ],
    )?;

    let dir_label = if direction == "in" { "收入" } else { "支出" };
    let mut changes = vec![
        FieldChange {
            label: format!("账户「{}」余额", from_acc.name),
            before: Some(format_cents_yuan(from_acc.balance_cents)),
            after: format_cents_yuan(new_balance),
        },
        FieldChange {
            label: "新增流水".into(),
            before: None,
            after: format!(
                "{dir_label} {} · {category}",
                format_cents_yuan(amount_cents)
            ),
        },
    ];
    if let Some(ref cp) = counterparty_name {
        changes.push(FieldChange {
            label: "往来单位".into(),
            before: None,
            after: cp.clone(),
        });
    }

    Ok(WriteOutcome {
        summary: format!(
            "登记{}流水（{}）：{} {}（{}）",
            dir_label,
            from_acc.name,
            format_cents_yuan(amount_cents),
            category,
            counterparty_name.as_deref().unwrap_or("未指定往来")
        ),
        target_id: Some(from_acc.id.clone()),
        target_version_before: Some(from_acc.version),
        field_changes: changes,
        result_payload: json!({
            "movement_id": mov_id,
            "account_id": from_acc.id,
            "direction": direction,
            "amount_cents": amount_cents,
            "category": category,
            "counterparty_name": counterparty_name,
            "account_version": from_acc.version + 1,
            "movement_version": 1,
        }),
    })
}

fn write_zero_cash_movement(
    tx: &Transaction<'_>,
    actor: &ActorContext,
    args: &Value,
    expected_version: Option<u64>,
) -> Result<WriteOutcome, CliError> {
    let raw_id = get_str(args, &["movement_id"])
        .ok_or_else(|| CliError::Validation("缺少必填参数 movement_id".into()))?;
    let reason = get_str(args, &["reason"])
        .ok_or_else(|| CliError::Validation("流水改零留档必须提供非空的 reason 原因说明".into()))?;

    let mov_id = resolve_movement_id(tx, &actor.book_id, raw_id, "zero")?;
    let mov = load_movement(tx, &actor.book_id, &mov_id)?;

    check_version(
        &mov.id,
        expected_version,
        mov.version,
        movement_row_to_json(&mov),
    )?;

    if mov.is_zeroed {
        return Err(CliError::Validation(format!(
            "流水 {} 已处于改零留档状态，无需重复操作",
            mov.id
        )));
    }
    if let Some(ref grp) = mov.group_id {
        return Err(CliError::Validation(format!(
            "禁止改零：流水 {} 属于关联分组 {}（内部调拨/平台结算/挂账回款），分组联动流水禁止单独改零",
            mov.id, grp
        )));
    }
    if mov.review_status == "reviewed" {
        return Err(CliError::Validation(format!(
            "禁止改零：流水 {} 已由财务负责人复核通过，须先由财务负责人撤回复核后方可改零",
            mov.id
        )));
    }

    let acc = load_account(tx, &actor.book_id, &mov.account_id)?;
    // Reverse account balance impact: if original was 'in', subtract; if 'out', add back.
    let reverse_delta = if mov.direction == "in" {
        -mov.amount_cents
    } else {
        mov.amount_cents
    };
    let new_balance = acc.balance_cents + reverse_delta;
    let ts = now_rfc3339();

    tx.execute(
        "UPDATE accounts SET balance_cents = ?1, version = version + 1, updated_at = ?2 WHERE id = ?3",
        params![new_balance, &ts, &acc.id],
    )?;
    tx.execute(
        "UPDATE cash_movements
         SET amount_cents = 0, is_zeroed = 1, zero_reason = ?1, version = version + 1, updated_at = ?2
         WHERE id = ?3",
        params![reason, &ts, &mov.id],
    )?;

    Ok(WriteOutcome {
        summary: format!(
            "流水 {} 改零留档（原金额 {} → ¥0.00，回冲账户「{}」，原因：{}）",
            mov.id,
            format_cents_yuan(mov.amount_cents),
            acc.name,
            reason
        ),
        target_id: Some(mov.id.clone()),
        target_version_before: Some(mov.version),
        field_changes: vec![
            FieldChange {
                label: format!("流水 {} 金额", mov.id),
                before: Some(format_cents_yuan(mov.amount_cents)),
                after: "¥0.00（已改零留档）".into(),
            },
            FieldChange {
                label: format!("账户「{}」余额", acc.name),
                before: Some(format_cents_yuan(acc.balance_cents)),
                after: format_cents_yuan(new_balance),
            },
            FieldChange {
                label: "改零原因".into(),
                before: None,
                after: reason.to_string(),
            },
        ],
        result_payload: json!({
            "movement_id": mov.id,
            "original_amount_cents": mov.amount_cents,
            "amount_cents": 0,
            "is_zeroed": true,
            "zero_reason": reason,
            "version": mov.version + 1,
        }),
    })
}

fn write_set_payment_allocations(
    tx: &Transaction<'_>,
    actor: &ActorContext,
    args: &Value,
    expected_version: Option<u64>,
) -> Result<WriteOutcome, CliError> {
    let raw_id = get_str(args, &["movement_id"])
        .ok_or_else(|| CliError::Validation("缺少必填参数 movement_id".into()))?;
    let allocations = args
        .get("allocations")
        .and_then(|v| v.as_array())
        .ok_or_else(|| CliError::Validation("缺少必填数组参数 allocations".into()))?;
    if allocations.is_empty() {
        return Err(CliError::Validation("allocations 至少包含一条分摊明细".into()));
    }

    let mov_id = resolve_movement_id(tx, &actor.book_id, raw_id, "alloc")?;
    let mov = load_movement(tx, &actor.book_id, &mov_id)?;

    check_version(
        &mov.id,
        expected_version,
        mov.version,
        movement_row_to_json(&mov),
    )?;

    if mov.is_zeroed {
        return Err(CliError::Validation(format!(
            "已改零流水 {} 不允许设置费用分摊",
            mov.id
        )));
    }
    if mov.review_status == "reviewed" {
        return Err(CliError::Validation(format!(
            "已复核流水 {} 不允许修改费用分摊，请先撤回复核",
            mov.id
        )));
    }

    let mut total_alloc: i64 = 0;
    let mut parsed_items = Vec::with_capacity(allocations.len());
    for (idx, item) in allocations.iter().enumerate() {
        let amt = item
            .get("amount_cents")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| {
                CliError::Validation(format!("allocations[{idx}] 缺少整数 amount_cents"))
            })?;
        if amt <= 0 {
            return Err(CliError::Validation(format!(
                "allocations[{idx}].amount_cents 必须大于 0"
            )));
        }
        total_alloc += amt;
        parsed_items.push((
            item.get("expense_month")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            item.get("category")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            item.get("cost_center")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            item.get("counterparty_name")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            amt,
            item.get("note")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
        ));
    }

    if total_alloc != mov.amount_cents {
        return Err(CliError::Validation(format!(
            "费用分摊校验失败：分摊明细总额 {} 与流水 {} 金额 {} 不一致",
            format_cents_yuan(total_alloc),
            mov.id,
            format_cents_yuan(mov.amount_cents)
        )));
    }

    let prev_count: i64 = tx.query_row(
        "SELECT COUNT(1) FROM payment_allocations WHERE book_id = ?1 AND movement_id = ?2",
        params![&actor.book_id, &mov.id],
        |r| r.get(0),
    )?;

    let ts = now_rfc3339();
    tx.execute(
        "DELETE FROM payment_allocations WHERE book_id = ?1 AND movement_id = ?2",
        params![&actor.book_id, &mov.id],
    )?;

    let mut saved_ids = Vec::with_capacity(parsed_items.len());
    for (expense_month, category, cost_center, counterparty_name, amt, note) in &parsed_items {
        let alloc_id = short_id("alloc");
        tx.execute(
            "INSERT INTO payment_allocations
             (id, book_id, movement_id, expense_month, category, cost_center, counterparty_name, amount_cents, note, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                &alloc_id,
                &actor.book_id,
                &mov.id,
                expense_month,
                category,
                cost_center,
                counterparty_name,
                amt,
                note,
                &ts
            ],
        )?;
        saved_ids.push(alloc_id);
    }

    tx.execute(
        "UPDATE cash_movements SET version = version + 1, updated_at = ?1 WHERE id = ?2",
        params![&ts, &mov.id],
    )?;

    Ok(WriteOutcome {
        summary: format!(
            "为流水 {} 设置 {} 条费用归属分摊，总额 {} 与流水金额完全一致",
            mov.id,
            parsed_items.len(),
            format_cents_yuan(total_alloc)
        ),
        target_id: Some(mov.id.clone()),
        target_version_before: Some(mov.version),
        field_changes: vec![
            FieldChange {
                label: format!("流水 {} 分摊条数", mov.id),
                before: Some(format!("{prev_count} 条")),
                after: format!("{} 条（合计 {}）", parsed_items.len(), format_cents_yuan(total_alloc)),
            },
            FieldChange {
                label: "流水版本号".into(),
                before: Some(format!("v{}", mov.version)),
                after: format!("v{}", mov.version + 1),
            },
        ],
        result_payload: json!({
            "movement_id": mov.id,
            "allocation_ids": saved_ids,
            "allocation_count": parsed_items.len(),
            "total_allocated_cents": total_alloc,
            "version": mov.version + 1,
        }),
    })
}

fn write_record_platform_settlement(
    tx: &Transaction<'_>,
    actor: &ActorContext,
    args: &Value,
    expected_version: Option<u64>,
) -> Result<WriteOutcome, CliError> {
    let raw_platform_id = get_str(args, &["platform_account_id"])
        .ok_or_else(|| CliError::Validation("缺少必填参数 platform_account_id".into()))?;
    let raw_bank_id = get_str(args, &["bank_account_id"])
        .ok_or_else(|| CliError::Validation("缺少必填参数 bank_account_id".into()))?;
    let settlement_date =
        get_str(args, &["settlement_date", "business_date"]).unwrap_or(DEFAULT_BUSINESS_DATE);
    let net_received_cents = get_i64(args, &["net_received_cents"])
        .ok_or_else(|| CliError::Validation("缺少必填参数 net_received_cents".into()))?;
    let fee_cents = get_i64(args, &["fee_cents"]).unwrap_or(0);
    let note = get_str(args, &["note", "summary"]).map(|s| s.to_string());

    if net_received_cents <= 0 {
        return Err(CliError::Validation("net_received_cents 必须大于 0".into()));
    }
    if fee_cents < 0 {
        return Err(CliError::Validation("fee_cents 不能为负数".into()));
    }
    let gross_settled_cents = net_received_cents + fee_cents;

    if let Some(day_allocs) = args.get("day_allocations").and_then(|v| v.as_array()) {
        if !day_allocs.is_empty() {
            let mut sum = 0i64;
            for item in day_allocs {
                let s = item
                    .get("settled_cents")
                    .and_then(|v| v.as_i64())
                    .ok_or_else(|| {
                        CliError::Validation("day_allocations 每项必须包含 settled_cents".into())
                    })?;
                if s <= 0 {
                    return Err(CliError::Validation(
                        "day_allocations.settled_cents 必须大于 0".into(),
                    ));
                }
                sum += s;
            }
            if sum != gross_settled_cents {
                return Err(CliError::Validation(format!(
                    "day_allocations 核销汇总 {} 与 (net_received + fee = {}) 不一致",
                    format_cents_yuan(sum),
                    format_cents_yuan(gross_settled_cents)
                )));
            }
        }
    }

    let platform_acc = load_account(tx, &actor.book_id, raw_platform_id)?;
    let bank_acc = load_account(tx, &actor.book_id, raw_bank_id)?;

    if platform_acc.account_type != "clearing_transit" {
        return Err(CliError::Validation(format!(
            "platform_account_id ({}) 必须是平台在途账户（clearing_transit）",
            platform_acc.id
        )));
    }
    if bank_acc.account_type != "cash_bank" {
        return Err(CliError::Validation(format!(
            "bank_account_id ({}) 必须是实有资金/银行账户（cash_bank）",
            bank_acc.id
        )));
    }

    check_version(
        &platform_acc.id,
        expected_version,
        platform_acc.version,
        account_row_to_json(&platform_acc),
    )?;

    // Over-settlement guard
    if gross_settled_cents > platform_acc.balance_cents {
        return Err(CliError::Validation(format!(
            "禁止超额核销：本次核销总额 {}（净到账 {} + 手续费 {}）超过在途账户「{}」当前余额 {}",
            format_cents_yuan(gross_settled_cents),
            format_cents_yuan(net_received_cents),
            format_cents_yuan(fee_cents),
            platform_acc.name,
            format_cents_yuan(platform_acc.balance_cents)
        )));
    }

    let new_platform_bal = platform_acc.balance_cents - gross_settled_cents;
    let new_bank_bal = bank_acc.balance_cents + net_received_cents;
    let group_id = short_id("grp_settle");
    let settle_id = short_id("settle");
    let bank_mov_id = short_id("mov");
    let transit_mov_id = short_id("mov");
    let ts = now_rfc3339();

    tx.execute(
        "UPDATE accounts SET balance_cents = ?1, version = version + 1, updated_at = ?2 WHERE id = ?3",
        params![new_platform_bal, &ts, &platform_acc.id],
    )?;
    tx.execute(
        "UPDATE accounts SET balance_cents = ?1, version = version + 1, updated_at = ?2 WHERE id = ?3",
        params![new_bank_bal, &ts, &bank_acc.id],
    )?;

    tx.execute(
        "INSERT INTO cash_movements
         (id, book_id, business_date, actual_date, account_id, direction, amount_cents, original_amount_cents,
          category, counterparty_name, summary, source, group_id, review_status, is_zeroed, version, created_by, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?3, ?4, 'in', ?5, ?5, '平台结算到账', ?6, ?7, 'agent', ?8, 'unreviewed', 0, 1, ?9, ?10, ?10)",
        params![
            &bank_mov_id,
            &actor.book_id,
            settlement_date,
            &bank_acc.id,
            net_received_cents,
            &platform_acc.name,
            format!(
                "{} 结算净到账 {}（扣手续费 {}）",
                platform_acc.name,
                format_cents_yuan(net_received_cents),
                format_cents_yuan(fee_cents)
            ),
            &group_id,
            &actor.actor_id,
            &ts
        ],
    )?;
    tx.execute(
        "INSERT INTO cash_movements
         (id, book_id, business_date, actual_date, account_id, direction, amount_cents, original_amount_cents,
          category, counterparty_name, summary, source, group_id, review_status, is_zeroed, version, created_by, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?3, ?4, 'out', ?5, ?5, '平台在途核销', ?6, ?7, 'agent', ?8, 'unreviewed', 0, 1, ?9, ?10, ?10)",
        params![
            &transit_mov_id,
            &actor.book_id,
            settlement_date,
            &platform_acc.id,
            gross_settled_cents,
            &bank_acc.name,
            format!(
                "在途核销 {} → {}（实收 {} + 手续费 {}）",
                platform_acc.name,
                bank_acc.name,
                format_cents_yuan(net_received_cents),
                format_cents_yuan(fee_cents)
            ),
            &group_id,
            &actor.actor_id,
            &ts
        ],
    )?;

    let day_alloc_json = args
        .get("day_allocations")
        .map(serde_json::to_string)
        .transpose()?;
    tx.execute(
        "INSERT INTO platform_settlements
         (id, book_id, settlement_date, platform_account_id, bank_account_id, net_received_cents,
          fee_cents, gross_settled_cents, day_allocations_json, group_id, note, created_by, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            &settle_id,
            &actor.book_id,
            settlement_date,
            &platform_acc.id,
            &bank_acc.id,
            net_received_cents,
            fee_cents,
            gross_settled_cents,
            day_alloc_json,
            &group_id,
            note,
            &actor.actor_id,
            &ts
        ],
    )?;

    Ok(WriteOutcome {
        summary: format!(
            "平台结算核销：{} 核销 {}（到账「{}」{}，手续费 {}）",
            platform_acc.name,
            format_cents_yuan(gross_settled_cents),
            bank_acc.name,
            format_cents_yuan(net_received_cents),
            format_cents_yuan(fee_cents)
        ),
        target_id: Some(platform_acc.id.clone()),
        target_version_before: Some(platform_acc.version),
        field_changes: vec![
            FieldChange {
                label: format!("收款银行「{}」余额", bank_acc.name),
                before: Some(format_cents_yuan(bank_acc.balance_cents)),
                after: format_cents_yuan(new_bank_bal),
            },
            FieldChange {
                label: format!("在途账户「{}」余额", platform_acc.name),
                before: Some(format_cents_yuan(platform_acc.balance_cents)),
                after: format_cents_yuan(new_platform_bal),
            },
            FieldChange {
                label: "平台手续费".into(),
                before: None,
                after: format_cents_yuan(fee_cents),
            },
        ],
        result_payload: json!({
            "settlement_id": settle_id,
            "group_id": group_id,
            "platform_account_id": platform_acc.id,
            "bank_account_id": bank_acc.id,
            "net_received_cents": net_received_cents,
            "fee_cents": fee_cents,
            "gross_settled_cents": gross_settled_cents,
            "bank_movement_id": bank_mov_id,
            "transit_movement_id": transit_mov_id,
            "platform_account_version": platform_acc.version + 1,
        }),
    })
}

fn write_record_prepaid_topup(
    tx: &Transaction<'_>,
    actor: &ActorContext,
    args: &Value,
    expected_version: Option<u64>,
) -> Result<WriteOutcome, CliError> {
    let business_date = get_str(args, &["business_date", "date"]).unwrap_or(DEFAULT_BUSINESS_DATE);
    let member_name = get_str(args, &["member_name", "customer_name"])
        .ok_or_else(|| CliError::Validation("缺少必填参数 member_name".into()))?;
    let raw_account_id = get_str(args, &["account_id"])
        .ok_or_else(|| CliError::Validation("缺少必填参数 account_id".into()))?;
    let principal_cents = get_i64(args, &["principal_cents"])
        .ok_or_else(|| CliError::Validation("缺少必填参数 principal_cents".into()))?;
    let gift_cents = get_i64(args, &["gift_cents"]).unwrap_or(0);
    let receipt_no = get_str(args, &["receipt_no"]).map(|s| s.to_string());
    let note = get_str(args, &["note"]).map(|s| s.to_string());

    if principal_cents <= 0 {
        return Err(CliError::Validation("principal_cents 必须大于 0".into()));
    }
    if gift_cents < 0 {
        return Err(CliError::Validation("gift_cents 不能为负数".into()));
    }

    let acc = load_account(tx, &actor.book_id, raw_account_id)?;
    check_version(
        &acc.id,
        expected_version,
        acc.version,
        account_row_to_json(&acc),
    )?;

    let ts = now_rfc3339();
    let new_acc_bal = acc.balance_cents + principal_cents;
    let group_id = short_id("grp_topup");
    let mov_id = short_id("mov");
    let ev_id = short_id("mp_ev");

    // 1. Increase receiving account (cash_bank OR clearing_transit)
    tx.execute(
        "UPDATE accounts SET balance_cents = ?1, version = version + 1, updated_at = ?2 WHERE id = ?3",
        params![new_acc_bal, &ts, &acc.id],
    )?;

    // 2. Increase member prepaid principal (NEVER touches daily_revenues!)
    let existing_member: Option<(String, i64, i64)> = tx
        .query_row(
            "SELECT id, principal_cents, gift_cents FROM member_prepaid_accounts
             WHERE book_id = ?1 AND member_name = ?2",
            params![&actor.book_id, member_name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;

    let (prev_principal, new_principal) = match existing_member {
        Some((mp_id, prev_p, prev_g)) => {
            let np = prev_p + principal_cents;
            tx.execute(
                "UPDATE member_prepaid_accounts
                 SET principal_cents = ?1, gift_cents = ?2, version = version + 1, updated_at = ?3
                 WHERE id = ?4",
                params![np, prev_g + gift_cents, &ts, &mp_id],
            )?;
            (prev_p, np)
        }
        None => {
            let mp_id = short_id("mp");
            tx.execute(
                "INSERT INTO member_prepaid_accounts
                 (id, book_id, member_name, principal_cents, gift_cents, version, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)",
                params![&mp_id, &actor.book_id, member_name, principal_cents, gift_cents, &ts],
            )?;
            (0, principal_cents)
        }
    };

    // 3. Insert grouped movement & prepaid event
    tx.execute(
        "INSERT INTO cash_movements
         (id, book_id, business_date, actual_date, account_id, direction, amount_cents, original_amount_cents,
          category, counterparty_name, summary, source, group_id, review_status, is_zeroed, version, created_by, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?3, ?4, 'in', ?5, ?5, '会员预存充值', ?6, ?7, 'agent', ?8, 'unreviewed', 0, 1, ?9, ?10, ?10)",
        params![
            &mov_id,
            &actor.book_id,
            business_date,
            &acc.id,
            principal_cents,
            member_name,
            format!(
                "会员「{}」预存充值：本金 {}，赠金 {}（不计入当日营收）",
                member_name,
                format_cents_yuan(principal_cents),
                format_cents_yuan(gift_cents)
            ),
            &group_id,
            &actor.actor_id,
            &ts
        ],
    )?;

    tx.execute(
        "INSERT INTO member_prepaid_events
         (id, book_id, business_date, member_name, event_type, account_id, principal_delta_cents,
          gift_delta_cents, receipt_no, group_id, note, created_by, created_at)
         VALUES (?1, ?2, ?3, ?4, 'topup', ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            &ev_id,
            &actor.book_id,
            business_date,
            member_name,
            &acc.id,
            principal_cents,
            gift_cents,
            &receipt_no,
            &group_id,
            &note,
            &actor.actor_id,
            &ts
        ],
    )?;

    Ok(WriteOutcome {
        summary: format!(
            "会员「{}」预存充值入账「{}」：本金 {}，赠金 {}（当日营收不变）",
            member_name,
            acc.name,
            format_cents_yuan(principal_cents),
            format_cents_yuan(gift_cents)
        ),
        target_id: Some(acc.id.clone()),
        target_version_before: Some(acc.version),
        field_changes: vec![
            FieldChange {
                label: format!("收款账户「{}」余额", acc.name),
                before: Some(format_cents_yuan(acc.balance_cents)),
                after: format_cents_yuan(new_acc_bal),
            },
            FieldChange {
                label: format!("会员「{}」预存本金", member_name),
                before: Some(format_cents_yuan(prev_principal)),
                after: format_cents_yuan(new_principal),
            },
            FieldChange {
                label: "赠金备查（不计本金与营收）".into(),
                before: None,
                after: format_cents_yuan(gift_cents),
            },
        ],
        result_payload: json!({
            "event_id": ev_id,
            "movement_id": mov_id,
            "group_id": group_id,
            "member_name": member_name,
            "account_id": acc.id,
            "account_type": acc.account_type,
            "principal_cents": principal_cents,
            "gift_cents": gift_cents,
            "receipt_no": receipt_no,
        }),
    })
}

/// G01 3-way mixed atomic credit repayment:
/// cash_bank + clearing_transit + member prepaid offset (requiring `prepaid_receipt_no`).
fn write_record_credit_repayment(
    tx: &Transaction<'_>,
    actor: &ActorContext,
    args: &Value,
    expected_version: Option<u64>,
) -> Result<WriteOutcome, CliError> {
    let business_date = get_str(args, &["business_date", "date"]).unwrap_or(DEFAULT_BUSINESS_DATE);
    let customer_name = get_str(args, &["customer_name"])
        .ok_or_else(|| CliError::Validation("缺少必填参数 customer_name".into()))?;
    let cash_amount_cents = get_i64(args, &["cash_amount_cents"]).unwrap_or(0);
    let transit_amount_cents = get_i64(args, &["transit_amount_cents"]).unwrap_or(0);
    let prepaid_offset_cents = get_i64(args, &["prepaid_offset_cents"]).unwrap_or(0);
    let prepaid_receipt_no = get_str(args, &["prepaid_receipt_no", "receipt_no"]).map(|s| s.to_string());
    let note = get_str(args, &["note"]).map(|s| s.to_string());

    if cash_amount_cents < 0 || transit_amount_cents < 0 || prepaid_offset_cents < 0 {
        return Err(CliError::Validation("回款各分量金额不能为负数".into()));
    }
    let total_repaid_cents = cash_amount_cents + transit_amount_cents + prepaid_offset_cents;
    if total_repaid_cents <= 0 {
        return Err(CliError::Validation(
            "挂账回款总额必须大于 0（cash_amount_cents + transit_amount_cents + prepaid_offset_cents > 0）".into(),
        ));
    }

    // Locate credit receivable account (specific customer or fallback to general credit pool)
    let credit_row: Option<(String, String, i64, u64)> = tx
        .query_row(
            "SELECT id, customer_name, receivable_cents, version FROM credit_accounts
             WHERE book_id = ?1 AND customer_name = ?2",
            params![&actor.book_id, customer_name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? as u64)),
        )
        .optional()?;

    let (credit_id, credit_owner, prev_receivable, credit_version) = match credit_row {
        Some(row) => row,
        None => {
            let pool: Option<(String, String, i64, u64)> = tx
                .query_row(
                    "SELECT id, customer_name, receivable_cents, version FROM credit_accounts
                     WHERE book_id = ?1 AND customer_name = '零散企业挂账池'",
                    params![&actor.book_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? as u64)),
                )
                .optional()?;
            pool.ok_or_else(|| {
                CliError::Validation(format!("未找到客户「{customer_name}」的挂账应收账户"))
            })?
        }
    };

    check_version(
        &credit_id,
        expected_version,
        credit_version,
        json!({
            "id": credit_id,
            "customer_name": credit_owner,
            "receivable_cents": prev_receivable,
            "version": credit_version,
        }),
    )?;

    if total_repaid_cents > prev_receivable {
        return Err(CliError::Validation(format!(
            "回款总额 {} 超过挂账账户「{}」当前应收余额 {}",
            format_cents_yuan(total_repaid_cents),
            credit_owner,
            format_cents_yuan(prev_receivable)
        )));
    }

    let group_id = short_id("grp_repay");
    let repay_id = short_id("repay");
    let ts = now_rfc3339();
    let mut field_changes = Vec::new();
    let mut cash_account_used: Option<String> = None;
    let mut transit_account_used: Option<String> = None;
    let mut created_movement_ids: Vec<String> = Vec::new();

    // Leg 1: Cash / Bank inflow
    if cash_amount_cents > 0 {
        let raw_cash_acc = get_str(args, &["cash_account_id"]).unwrap_or("acc_bank_main");
        let cash_acc = load_account(tx, &actor.book_id, raw_cash_acc)?;
        if cash_acc.account_type != "cash_bank" {
            return Err(CliError::Validation(format!(
                "cash_account_id ({}) 必须是实有资金/银行账户（cash_bank）",
                cash_acc.id
            )));
        }
        let new_bal = cash_acc.balance_cents + cash_amount_cents;
        tx.execute(
            "UPDATE accounts SET balance_cents = ?1, version = version + 1, updated_at = ?2 WHERE id = ?3",
            params![new_bal, &ts, &cash_acc.id],
        )?;
        let mov_id = short_id("mov");
        tx.execute(
            "INSERT INTO cash_movements
             (id, book_id, business_date, actual_date, account_id, direction, amount_cents, original_amount_cents,
              category, counterparty_name, summary, source, group_id, review_status, is_zeroed, version, created_by, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?3, ?4, 'in', ?5, ?5, '挂账回款-实收', ?6, ?7, 'agent', ?8, 'unreviewed', 0, 1, ?9, ?10, ?10)",
            params![
                &mov_id,
                &actor.book_id,
                business_date,
                &cash_acc.id,
                cash_amount_cents,
                customer_name,
                format!(
                    "G01 客户「{}」挂账混合回款-实收 {}",
                    customer_name,
                    format_cents_yuan(cash_amount_cents)
                ),
                &group_id,
                &actor.actor_id,
                &ts
            ],
        )?;
        created_movement_ids.push(mov_id);
        field_changes.push(FieldChange {
            label: format!("实收账户「{}」余额", cash_acc.name),
            before: Some(format_cents_yuan(cash_acc.balance_cents)),
            after: format_cents_yuan(new_bal),
        });
        cash_account_used = Some(cash_acc.id);
    }

    // Leg 2: Platform / POS Transit inflow
    if transit_amount_cents > 0 {
        let raw_transit_acc = get_str(args, &["transit_account_id"]).unwrap_or("acc_pos_transit");
        let transit_acc = load_account(tx, &actor.book_id, raw_transit_acc)?;
        if transit_acc.account_type != "clearing_transit" {
            return Err(CliError::Validation(format!(
                "transit_account_id ({}) 必须是平台在途账户（clearing_transit）",
                transit_acc.id
            )));
        }
        let new_bal = transit_acc.balance_cents + transit_amount_cents;
        tx.execute(
            "UPDATE accounts SET balance_cents = ?1, version = version + 1, updated_at = ?2 WHERE id = ?3",
            params![new_bal, &ts, &transit_acc.id],
        )?;
        let mov_id = short_id("mov");
        tx.execute(
            "INSERT INTO cash_movements
             (id, book_id, business_date, actual_date, account_id, direction, amount_cents, original_amount_cents,
              category, counterparty_name, summary, source, group_id, review_status, is_zeroed, version, created_by, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?3, ?4, 'in', ?5, ?5, '挂账回款-在途', ?6, ?7, 'agent', ?8, 'unreviewed', 0, 1, ?9, ?10, ?10)",
            params![
                &mov_id,
                &actor.book_id,
                business_date,
                &transit_acc.id,
                transit_amount_cents,
                customer_name,
                format!(
                    "G01 客户「{}」挂账混合回款-在途 {}",
                    customer_name,
                    format_cents_yuan(transit_amount_cents)
                ),
                &group_id,
                &actor.actor_id,
                &ts
            ],
        )?;
        created_movement_ids.push(mov_id);
        field_changes.push(FieldChange {
            label: format!("在途账户「{}」余额", transit_acc.name),
            before: Some(format_cents_yuan(transit_acc.balance_cents)),
            after: format_cents_yuan(new_bal),
        });
        transit_account_used = Some(transit_acc.id);
    }

    // Leg 3: Member prepaid principal offset (G01 HARD GUARD: requires prepaid_receipt_no!)
    // Executed AFTER legs 1 & 2 inside the same ACID transaction so failure rolls back EVERYTHING!
    if prepaid_offset_cents > 0 {
        let receipt_no = prepaid_receipt_no.as_deref().filter(|s| !s.trim().is_empty()).ok_or_else(|| {
            CliError::Validation(
                "G01 校验失败：prepaid_offset_cents > 0 时必须提供有效预存收据号 prepaid_receipt_no，整笔三路回款已原子回滚".into(),
            )
        })?;

        let mp_row: Option<(String, String, i64)> = tx
            .query_row(
                "SELECT id, member_name, principal_cents FROM member_prepaid_accounts
                 WHERE book_id = ?1 AND member_name = ?2",
                params![&actor.book_id, customer_name],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;

        let (mp_id, mp_owner, prev_principal) = match mp_row {
            Some(row) => row,
            None => {
                let pool: Option<(String, String, i64)> = tx
                    .query_row(
                        "SELECT id, member_name, principal_cents FROM member_prepaid_accounts
                         WHERE book_id = ?1 AND member_name = '大众会员储值池'",
                        params![&actor.book_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()?;
                pool.ok_or_else(|| {
                    CliError::Validation(format!("未找到会员「{customer_name}」的预存本金账户"))
                })?
            }
        };

        if prepaid_offset_cents > prev_principal {
            return Err(CliError::Validation(format!(
                "预存冲抵金额 {} 超过账户「{}」可用本金 {}，整笔回款已回滚",
                format_cents_yuan(prepaid_offset_cents),
                mp_owner,
                format_cents_yuan(prev_principal)
            )));
        }

        let new_principal = prev_principal - prepaid_offset_cents;
        tx.execute(
            "UPDATE member_prepaid_accounts SET principal_cents = ?1, version = version + 1, updated_at = ?2 WHERE id = ?3",
            params![new_principal, &ts, &mp_id],
        )?;

        let mp_ev_id = short_id("mp_ev");
        tx.execute(
            "INSERT INTO member_prepaid_events
             (id, book_id, business_date, member_name, event_type, account_id, principal_delta_cents,
              gift_delta_cents, receipt_no, group_id, note, created_by, created_at)
             VALUES (?1, ?2, ?3, ?4, 'offset', NULL, ?5, 0, ?6, ?7, ?8, ?9, ?10)",
            params![
                &mp_ev_id,
                &actor.book_id,
                business_date,
                &mp_owner,
                -prepaid_offset_cents,
                receipt_no,
                &group_id,
                format!("G01 预存冲抵挂账（收据号 {receipt_no}）"),
                &actor.actor_id,
                &ts
            ],
        )?;

        field_changes.push(FieldChange {
            label: format!("会员「{mp_owner}」预存本金（收据 {receipt_no}）"),
            before: Some(format_cents_yuan(prev_principal)),
            after: format_cents_yuan(new_principal),
        });
    }

    // Leg 4: Reduce credit receivable & persist repayment record
    let new_receivable = prev_receivable - total_repaid_cents;
    tx.execute(
        "UPDATE credit_accounts SET receivable_cents = ?1, version = version + 1, updated_at = ?2 WHERE id = ?3",
        params![new_receivable, &ts, &credit_id],
    )?;

    tx.execute(
        "INSERT INTO credit_repayments
         (id, book_id, business_date, customer_name, cash_account_id, cash_amount_cents,
          transit_account_id, transit_amount_cents, prepaid_offset_cents, prepaid_receipt_no,
          total_repaid_cents, group_id, note, created_by, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
        params![
            &repay_id,
            &actor.book_id,
            business_date,
            customer_name,
            &cash_account_used,
            cash_amount_cents,
            &transit_account_used,
            transit_amount_cents,
            prepaid_offset_cents,
            &prepaid_receipt_no,
            total_repaid_cents,
            &group_id,
            &note,
            &actor.actor_id,
            &ts
        ],
    )?;

    field_changes.push(FieldChange {
        label: format!("挂账账户「{credit_owner}」应收余额"),
        before: Some(format_cents_yuan(prev_receivable)),
        after: format_cents_yuan(new_receivable),
    });

    Ok(WriteOutcome {
        summary: format!(
            "G01 客户「{}」挂账混合回款 {}（实收 {} + 在途 {} + 预存冲抵 {}）",
            customer_name,
            format_cents_yuan(total_repaid_cents),
            format_cents_yuan(cash_amount_cents),
            format_cents_yuan(transit_amount_cents),
            format_cents_yuan(prepaid_offset_cents)
        ),
        target_id: Some(credit_id.clone()),
        target_version_before: Some(credit_version),
        field_changes,
        result_payload: json!({
            "repayment_id": repay_id,
            "group_id": group_id,
            "customer_name": customer_name,
            "credit_account_id": credit_id,
            "cash_account_id": cash_account_used,
            "cash_amount_cents": cash_amount_cents,
            "transit_account_id": transit_account_used,
            "transit_amount_cents": transit_amount_cents,
            "prepaid_offset_cents": prepaid_offset_cents,
            "prepaid_receipt_no": prepaid_receipt_no,
            "total_repaid_cents": total_repaid_cents,
            "movement_ids": created_movement_ids,
            "credit_version": credit_version + 1,
        }),
    })
}

fn write_update_actual_balance(
    tx: &Transaction<'_>,
    actor: &ActorContext,
    args: &Value,
    expected_version: Option<u64>,
) -> Result<WriteOutcome, CliError> {
    let raw_account_id = get_str(args, &["account_id"])
        .ok_or_else(|| CliError::Validation("缺少必填参数 account_id".into()))?;
    let actual_balance_cents = get_i64(args, &["actual_balance_cents", "balance_cents"])
        .ok_or_else(|| CliError::Validation("缺少必填参数 actual_balance_cents".into()))?;
    let reason = get_str(args, &["reason", "note"]).unwrap_or("每日盘点/银行对账单核对");

    let acc = load_account(tx, &actor.book_id, raw_account_id)?;
    check_version(
        &acc.id,
        expected_version,
        acc.version,
        account_row_to_json(&acc),
    )?;

    let ts = now_rfc3339();
    tx.execute(
        "UPDATE accounts
         SET actual_balance_cents = ?1, reconciled_at = ?2, version = version + 1, updated_at = ?2
         WHERE id = ?3",
        params![actual_balance_cents, &ts, &acc.id],
    )?;

    let diff_cents = actual_balance_cents - acc.balance_cents;

    Ok(WriteOutcome {
        summary: format!(
            "更新账户「{}」实盘余额：{} → {}（账实差异 {}）",
            acc.name,
            format_cents_yuan(acc.actual_balance_cents),
            format_cents_yuan(actual_balance_cents),
            format_cents_yuan(diff_cents)
        ),
        target_id: Some(acc.id.clone()),
        target_version_before: Some(acc.version),
        field_changes: vec![
            FieldChange {
                label: format!("账户「{}」实盘余额", acc.name),
                before: Some(format_cents_yuan(acc.actual_balance_cents)),
                after: format_cents_yuan(actual_balance_cents),
            },
            FieldChange {
                label: "账实差异（实盘 - 账面）".into(),
                before: Some(format_cents_yuan(acc.actual_balance_cents - acc.balance_cents)),
                after: format_cents_yuan(diff_cents),
            },
            FieldChange {
                label: "盘点说明".into(),
                before: None,
                after: reason.to_string(),
            },
        ],
        result_payload: json!({
            "account_id": acc.id,
            "book_balance_cents": acc.balance_cents,
            "actual_balance_cents": actual_balance_cents,
            "diff_cents": diff_cents,
            "reason": reason,
            "version": acc.version + 1,
        }),
    })
}

fn write_review_cash_movement(
    tx: &Transaction<'_>,
    actor: &ActorContext,
    args: &Value,
    expected_version: Option<u64>,
) -> Result<WriteOutcome, CliError> {
    let raw_id = get_str(args, &["movement_id"])
        .ok_or_else(|| CliError::Validation("缺少必填参数 movement_id".into()))?;
    let action_raw = get_str(args, &["action"]).unwrap_or("approve");
    let action = match action_raw {
        "approve" => "approve",
        "revoke" | "reject" => "revoke",
        other => {
            return Err(CliError::Validation(format!(
                "无效的复核动作 action={other}（仅支持 approve / revoke）"
            )))
        }
    };
    let reason = get_str(args, &["reason", "note"]).map(|s| s.to_string());

    let mode = if action == "approve" {
        "review_approve"
    } else {
        "review_revoke"
    };
    let mov_id = resolve_movement_id(tx, &actor.book_id, raw_id, mode)?;
    let mov = load_movement(tx, &actor.book_id, &mov_id)?;

    check_version(
        &mov.id,
        expected_version,
        mov.version,
        movement_row_to_json(&mov),
    )?;

    let ts = now_rfc3339();
    if action == "approve" {
        if mov.review_status == "reviewed" {
            return Err(CliError::Validation(format!(
                "流水 {} 已处于已复核状态，无需重复复核",
                mov.id
            )));
        }
        tx.execute(
            "UPDATE cash_movements
             SET review_status = 'reviewed', reviewed_by = ?1, reviewed_at = ?2, review_note = ?3,
                 version = version + 1, updated_at = ?2
             WHERE id = ?4",
            params![&actor.actor_id, &ts, &reason, &mov.id],
        )?;
        Ok(WriteOutcome {
            summary: format!(
                "财务负责人「{}」复核通过流水 {}（{} {}）",
                actor.actor_name,
                mov.id,
                mov.category,
                format_cents_yuan(mov.amount_cents)
            ),
            target_id: Some(mov.id.clone()),
            target_version_before: Some(mov.version),
            field_changes: vec![
                FieldChange {
                    label: format!("流水 {} 复核状态", mov.id),
                    before: Some("待复核 (unreviewed)".into()),
                    after: format!("已复核 (reviewed · {})", actor.actor_name),
                },
                FieldChange {
                    label: "流水版本号".into(),
                    before: Some(format!("v{}", mov.version)),
                    after: format!("v{}", mov.version + 1),
                },
            ],
            result_payload: json!({
                "movement_id": mov.id,
                "action": "approve",
                "review_status": "reviewed",
                "reviewed_by": actor.actor_id,
                "reviewed_at": ts,
                "version": mov.version + 1,
            }),
        })
    } else {
        if mov.review_status != "reviewed" {
            return Err(CliError::Validation(format!(
                "流水 {} 当前为待复核状态，无法撤回复核",
                mov.id
            )));
        }
        tx.execute(
            "UPDATE cash_movements
             SET review_status = 'unreviewed', reviewed_by = NULL, reviewed_at = NULL, review_note = ?1,
                 version = version + 1, updated_at = ?2
             WHERE id = ?3",
            params![&reason, &ts, &mov.id],
        )?;
        Ok(WriteOutcome {
            summary: format!(
                "财务负责人「{}」撤回流水 {} 的复核状态（{}）",
                actor.actor_name,
                mov.id,
                reason.as_deref().unwrap_or("无附加说明")
            ),
            target_id: Some(mov.id.clone()),
            target_version_before: Some(mov.version),
            field_changes: vec![
                FieldChange {
                    label: format!("流水 {} 复核状态", mov.id),
                    before: Some("已复核 (reviewed)".into()),
                    after: "待复核 (unreviewed)".into(),
                },
                FieldChange {
                    label: "流水版本号".into(),
                    before: Some(format!("v{}", mov.version)),
                    after: format!("v{}", mov.version + 1),
                },
            ],
            result_payload: json!({
                "movement_id": mov.id,
                "action": "revoke",
                "review_status": "unreviewed",
                "review_note": reason,
                "version": mov.version + 1,
            }),
        })
    }
}
