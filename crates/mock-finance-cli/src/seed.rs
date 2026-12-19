use agent_protocol::{ActorContext, DemoAccountInfo, Role};
use rusqlite::{params, Connection};

use crate::error::CliError;

pub const DEFAULT_BOOK_ID: &str = "book_longlin";
pub const DEFAULT_BOOK_NAME: &str = "龙鳞小馆 · 独立账套";
pub const DEFAULT_BUSINESS_DATE: &str = "2026-12-15";

/// Static list of the 4 demo accounts representing Separation of Duties (SoD).
pub fn default_demo_accounts() -> Vec<DemoAccountInfo> {
    vec![
        DemoAccountInfo::new(
            "u_cashier_01",
            "李明",
            Role::Cashier,
            DEFAULT_BOOK_ID,
            "出纳 · 负责日常资金收支录入、平台结算核销、会员预存充值、挂账混合回款与改零留档（无复核权限）",
        ),
        DemoAccountInfo::new(
            "u_accountant_01",
            "张静",
            Role::Accountant,
            DEFAULT_BOOK_ID,
            "会计 · 负责流水查阅、收支核算与付款归属分摊（无改零与复核审批权限）",
        ),
        DemoAccountInfo::new(
            "u_lead_01",
            "周敏",
            Role::FinanceLead,
            DEFAULT_BOOK_ID,
            "财务负责人 · 具备全部13项权限，负责出纳流水复核/撤回、经营看板、审计日志与Python分析",
        ),
        DemoAccountInfo::new(
            "u_boss_01",
            "王志远",
            Role::Boss,
            DEFAULT_BOOK_ID,
            "总经理 · 只读经营看板、五线快照、资金流水与审计追踪查阅及受控Python数据分析（严格禁止写账）",
        ),
    ]
}

/// Resolves an actor from the database (falling back to built-in demo accounts if needed).
pub fn resolve_actor(
    conn: &Connection,
    actor_id: &str,
    book_override: Option<&str>,
) -> Result<ActorContext, CliError> {
    let mut stmt = conn.prepare(
        "SELECT actor_id, actor_name, role, book_id FROM demo_users WHERE actor_id = ?1",
    )?;
    let row = stmt.query_row(params![actor_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    });

    match row {
        Ok((id, name, role_str, default_book)) => {
            let role: Role = role_str
                .parse()
                .map_err(|e| CliError::Internal(format!("invalid stored role: {e}")))?;
            let book_id = book_override.unwrap_or(&default_book).to_string();
            ensure_book_exists(conn, &book_id)?;
            Ok(ActorContext {
                actor_id: id,
                actor_name: name,
                role,
                book_id,
                active_view: None,
                selected_record_id: None,
            })
        }
        Err(rusqlite::Error::QueryReturnedNoRows) => Err(CliError::Validation(format!(
            "未知的操作人账号: {actor_id}（请先通过 accounts 命令查看可用演示账号）"
        ))),
        Err(e) => Err(CliError::Database(e)),
    }
}

fn ensure_book_exists(conn: &Connection, book_id: &str) -> Result<(), CliError> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(1) FROM books WHERE id = ?1",
        params![book_id],
        |r| r.get(0),
    )?;
    if exists == 0 {
        return Err(CliError::Validation(format!("未知的账套编号: {book_id}")));
    }
    Ok(())
}

/// Idempotently seeds `book_longlin` matching Spec Section 2.1 baseline as of `2026-12-15`.
pub fn seed_if_empty(conn: &Connection) -> Result<(), CliError> {
    let book_count: i64 = conn.query_row("SELECT COUNT(1) FROM books", [], |r| r.get(0))?;
    if book_count > 0 {
        return Ok(());
    }

    let ts = "2026-12-15T09:00:00Z";

    conn.execute(
        "INSERT INTO books (id, name, default_business_date, version, created_at)
         VALUES (?1, ?2, ?3, 1, ?4)",
        params![DEFAULT_BOOK_ID, DEFAULT_BOOK_NAME, DEFAULT_BUSINESS_DATE, ts],
    )?;

    for acc in default_demo_accounts() {
        conn.execute(
            "INSERT INTO demo_users (actor_id, actor_name, role, book_id, description)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                acc.actor_id,
                acc.actor_name,
                acc.role.as_str(),
                acc.book_id,
                acc.description
            ],
        )?;
    }

    // 15 accounts:
    // - 11 cash_bank totaling 80_074_653 cents (¥800,746.53)
    // - 4 clearing_transit totaling 2_780_490 cents (¥27,804.90)
    // Grand total = 82_855_143 cents (¥828,551.43)
    let accounts: &[(&str, &str, &str, i64)] = &[
        ("acc_bank_main", "招行基本户", "cash_bank", 36_520_000),
        ("acc_bank_icbc", "工行一般户", "cash_bank", 14_850_000),
        ("acc_bank_ccb", "建行结算户", "cash_bank", 9_240_000),
        ("acc_bank_payroll", "工资专户", "cash_bank", 6_800_000),
        ("acc_bank_tax", "税费专户", "cash_bank", 3_150_000),
        ("acc_bank_reserve", "押金保证金户", "cash_bank", 2_500_000),
        ("acc_wechat_biz", "微信企业收款户", "cash_bank", 3_284_120),
        ("acc_wechat_petty", "采购微信", "cash_bank", 412_350),
        ("acc_alipay_biz", "支付宝企业户", "cash_bank", 2_168_183),
        ("acc_cash_safe", "现金保险箱", "cash_bank", 950_000),
        ("acc_cash_drawer", "前台备用金", "cash_bank", 200_000),
        ("acc_old_pos_transit", "旧系统聚合码在途", "clearing_transit", 185_200),
        ("acc_pos_transit", "新系统POS扫码在途", "clearing_transit", 1_142_850),
        ("acc_meituan_transit", "美团/点评团购在途", "clearing_transit", 896_440),
        ("acc_douyin_transit", "抖音团购在途", "clearing_transit", 556_000),
    ];

    for (id, name, kind, balance) in accounts {
        conn.execute(
            "INSERT INTO accounts
             (id, book_id, name, account_type, balance_cents, actual_balance_cents, version, reconciled_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, 1, ?6, ?6)",
            params![id, DEFAULT_BOOK_ID, name, kind, balance, ts],
        )?;
    }

    // 2026-12-15 revenues totaling 2_901_734 cents (¥29,017.34)
    let revenues: &[(&str, &str, &str, i64)] = &[
        ("rev_20261215_pos", "pos_dine_in", "POS堂食扫码收银", 1_482_600),
        ("rev_20261215_meituan", "meituan", "美团外卖与团购核销", 698_450),
        ("rev_20261215_douyin", "douyin", "抖音团购核销", 435_200),
        ("rev_20261215_direct", "direct_cash_wechat", "现金与微信直收堂食", 285_484),
    ];
    for (id, channel, label, amount) in revenues {
        conn.execute(
            "INSERT INTO daily_revenues
             (id, book_id, business_date, channel, channel_label, amount_cents, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![id, DEFAULT_BOOK_ID, DEFAULT_BUSINESS_DATE, channel, label, amount, ts],
        )?;
    }

    // Counterparties
    let counterparties: &[(&str, &str, &str, &str)] = &[
        ("cp_pack_hd", "华东包装材料厂", "supplier", "林经理 138-0001-2201"),
        ("cp_yunfan", "云帆零售有限公司", "customer", "赵总监 139-0002-3302"),
        ("cp_shunda", "顺达物流华东分部", "supplier", "钱调度 137-0003-4403"),
        ("cp_xianhui", "鲜汇生鲜配送", "supplier", "孙经理 136-0004-5504"),
        ("cp_zhang", "张总", "customer", "VIP协议挂账客户"),
    ];
    for (id, name, kind, contact) in counterparties {
        conn.execute(
            "INSERT INTO counterparties (id, book_id, name, kind, contact, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, DEFAULT_BOOK_ID, name, kind, contact, ts],
        )?;
    }

    // Member prepaid principal totaling 43_402_250 cents (¥434,022.50)
    let prepaid_accounts: &[(&str, &str, i64, i64)] = &[
        ("mp_zhang", "张总", 4_500_000, 450_000),
        ("mp_yunfan", "云帆零售有限公司", 6_200_000, 620_000),
        ("mp_chen", "陈总", 2_800_000, 280_000),
        ("mp_pool", "大众会员储值池", 29_902_250, 1_850_000),
    ];
    for (id, name, principal, gift) in prepaid_accounts {
        conn.execute(
            "INSERT INTO member_prepaid_accounts
             (id, book_id, member_name, principal_cents, gift_cents, version, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)",
            params![id, DEFAULT_BOOK_ID, name, principal, gift, ts],
        )?;
    }

    // Credit receivables totaling 16_052_600 cents (¥160,526.00)
    let credit_accounts: &[(&str, &str, i64)] = &[
        ("cr_zhang", "张总", 5_500_000),
        ("cr_yunfan", "云帆零售有限公司", 4_852_600),
        ("cr_chen", "陈总", 3_200_000),
        ("cr_pool", "零散企业挂账池", 2_500_000),
    ];
    for (id, name, receivable) in credit_accounts {
        conn.execute(
            "INSERT INTO credit_accounts
             (id, book_id, customer_name, receivable_cents, version, updated_at)
             VALUES (?1, ?2, ?3, ?4, 1, ?5)",
            params![id, DEFAULT_BOOK_ID, name, receivable, ts],
        )?;
    }

    // Sample cash movements (mix of unreviewed, reviewed, and grouped settlement/transfer)
    // Note: seed account balances already incorporate these historical movements.
    struct SeedMovement<'a> {
        id: &'a str,
        bdate: &'a str,
        account_id: &'a str,
        direction: &'a str,
        amount: i64,
        category: &'a str,
        counterparty: Option<&'a str>,
        summary: &'a str,
        group_id: Option<&'a str>,
        review_status: &'a str,
        reviewed_by: Option<&'a str>,
        reviewed_at: Option<&'a str>,
        version: i64,
        created_at: &'a str,
    }

    let movements = [
        SeedMovement {
            id: "mov_006",
            bdate: "2026-12-14",
            account_id: "acc_cash_safe",
            direction: "out",
            amount: 200_000,
            category: "内部调拨",
            counterparty: None,
            summary: "内部调拨：保险箱转出补充前台备用金",
            group_id: Some("grp_seed_xfer_01"),
            review_status: "unreviewed",
            reviewed_by: None,
            reviewed_at: None,
            version: 1,
            created_at: "2026-12-14T18:10:00Z",
        },
        SeedMovement {
            id: "mov_007",
            bdate: "2026-12-14",
            account_id: "acc_cash_drawer",
            direction: "in",
            amount: 200_000,
            category: "内部调拨",
            counterparty: None,
            summary: "内部调拨：前台备用金入账",
            group_id: Some("grp_seed_xfer_01"),
            review_status: "unreviewed",
            reviewed_by: None,
            reviewed_at: None,
            version: 1,
            created_at: "2026-12-14T18:10:00Z",
        },
        SeedMovement {
            id: "mov_003",
            bdate: "2026-12-15",
            account_id: "acc_bank_main",
            direction: "out",
            amount: 320_000,
            category: "物流配送费",
            counterparty: Some("顺达物流华东分部"),
            summary: "支付12月上旬冷链配送运费",
            group_id: None,
            review_status: "reviewed",
            reviewed_by: Some("u_lead_01"),
            reviewed_at: Some("2026-12-15T09:30:00Z"),
            version: 2,
            created_at: "2026-12-15T09:10:00Z",
        },
        SeedMovement {
            id: "mov_004",
            bdate: "2026-12-15",
            account_id: "acc_bank_main",
            direction: "in",
            amount: 480_000,
            category: "平台结算到账",
            counterparty: Some("美团/点评"),
            summary: "美团团购T+1结算实收到账（扣手续费¥200.00）",
            group_id: Some("grp_seed_settle_01"),
            review_status: "reviewed",
            reviewed_by: Some("u_lead_01"),
            reviewed_at: Some("2026-12-15T09:45:00Z"),
            version: 1,
            created_at: "2026-12-15T09:35:00Z",
        },
        SeedMovement {
            id: "mov_005",
            bdate: "2026-12-15",
            account_id: "acc_meituan_transit",
            direction: "out",
            amount: 500_000,
            category: "平台在途核销",
            counterparty: Some("美团/点评"),
            summary: "美团在途核销总额¥5000.00（到账¥4800.00+手续费¥200.00）",
            group_id: Some("grp_seed_settle_01"),
            review_status: "reviewed",
            reviewed_by: Some("u_lead_01"),
            reviewed_at: Some("2026-12-15T09:45:00Z"),
            version: 1,
            created_at: "2026-12-15T09:35:00Z",
        },
        SeedMovement {
            id: "mov_002",
            bdate: "2026-12-15",
            account_id: "acc_wechat_petty",
            direction: "out",
            amount: 186_000,
            category: "包装耗材",
            counterparty: Some("华东包装材料厂"),
            summary: "采购外卖打包盒与定制手提袋",
            group_id: None,
            review_status: "unreviewed",
            reviewed_by: None,
            reviewed_at: None,
            version: 1,
            created_at: "2026-12-15T10:15:00Z",
        },
        SeedMovement {
            id: "mov_008",
            bdate: "2026-12-15",
            account_id: "acc_bank_icbc",
            direction: "in",
            amount: 650_000,
            category: "客户回款",
            counterparty: Some("云帆零售有限公司"),
            summary: "收到云帆零售团餐阶段款",
            group_id: None,
            review_status: "unreviewed",
            reviewed_by: None,
            reviewed_at: None,
            version: 1,
            created_at: "2026-12-15T10:40:00Z",
        },
        SeedMovement {
            id: "mov_001",
            bdate: "2026-12-15",
            account_id: "acc_bank_main",
            direction: "out",
            amount: 1_250_000,
            category: "供应商货款",
            counterparty: Some("鲜汇生鲜配送"),
            summary: "支付鲜汇生鲜12月中旬食材采购货款",
            group_id: None,
            review_status: "unreviewed",
            reviewed_by: None,
            reviewed_at: None,
            version: 1,
            created_at: "2026-12-15T11:05:00Z",
        },
    ];

    for m in movements {
        conn.execute(
            "INSERT INTO cash_movements
             (id, book_id, business_date, actual_date, account_id, direction, amount_cents, original_amount_cents,
              category, counterparty_name, summary, source, group_id, review_status, reviewed_by, reviewed_at,
              review_note, is_zeroed, zero_reason, version, created_by, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?3, ?4, ?5, ?6, ?6, ?7, ?8, ?9, 'web', ?10, ?11, ?12, ?13, NULL, 0, NULL, ?14, 'u_cashier_01', ?15, ?15)",
            params![
                m.id,
                DEFAULT_BOOK_ID,
                m.bdate,
                m.account_id,
                m.direction,
                m.amount,
                m.category,
                m.counterparty,
                m.summary,
                m.group_id,
                m.review_status,
                m.reviewed_by,
                m.reviewed_at,
                m.version,
                m.created_at
            ],
        )?;
    }

    // Seed initial audit logs
    conn.execute(
        "INSERT INTO audit_logs
         (id, book_id, actor_id, actor_name, actor_role, channel, tool_name, target_id, idempotency_key, summary, before_json, after_json, delta_json, args_json, created_at)
         VALUES (?1, ?2, 'u_lead_01', '周敏', 'finance_lead', 'web', 'review_cash_movement', 'mov_003', 'seed_review_003',
                 '复核通过顺达物流华东分部运费流水 mov_003（¥3200.00）', NULL, NULL, NULL, '{\"movement_id\":\"mov_003\",\"action\":\"approve\"}', '2026-12-15T09:30:00Z')",
        params!["aud_seed_001", DEFAULT_BOOK_ID],
    )?;
    conn.execute(
        "INSERT INTO audit_logs
         (id, book_id, actor_id, actor_name, actor_role, channel, tool_name, target_id, idempotency_key, summary, before_json, after_json, delta_json, args_json, created_at)
         VALUES (?1, ?2, 'u_cashier_01', '李明', 'cashier', 'web', 'create_cash_movement', 'mov_001', 'seed_mov_001',
                 '登记鲜汇生鲜配送食材货款支出 mov_001（¥12500.00）', NULL, NULL, NULL, '{\"account_id\":\"acc_bank_main\",\"direction\":\"out\",\"amount_cents\":1250000}', '2026-12-15T11:05:00Z')",
        params!["aud_seed_002", DEFAULT_BOOK_ID],
    )?;

    Ok(())
}
