use std::process::Command;

use agent_protocol::{
    BeforeAfterPreview, CliExecuteResponse, CliToolsManifest, DemoAccountInfo, Permission, Role,
    ToolRiskLevel, CLI_EXIT_FORBIDDEN, CLI_EXIT_OK, CLI_EXIT_VALIDATION_ERROR,
    CLI_EXIT_VERSION_CONFLICT,
};
use mock_finance_cli::{
    compute_five_line_snapshot, fetch_tools_manifest, list_demo_accounts, open_in_memory_db,
    run_execute, run_preview, CliError, DEFAULT_BOOK_ID, DEFAULT_BUSINESS_DATE,
};
use serde_json::json;
use uuid::Uuid;

#[test]
fn seed_baseline_matches_spec_exact_cents() {
    let mut conn = open_in_memory_db().expect("open in-memory db");

    // 4 demo accounts
    let demo_accounts = list_demo_accounts(&conn).expect("list demo accounts");
    assert_eq!(demo_accounts.len(), 4);
    assert_eq!(demo_accounts[0].actor_id, "u_cashier_01");
    assert_eq!(demo_accounts[0].actor_name, "李明");
    assert_eq!(demo_accounts[0].role, Role::Cashier);
    assert_eq!(demo_accounts[1].actor_id, "u_accountant_01");
    assert_eq!(demo_accounts[1].actor_name, "张静");
    assert_eq!(demo_accounts[1].role, Role::Accountant);
    assert_eq!(demo_accounts[2].actor_id, "u_lead_01");
    assert_eq!(demo_accounts[2].actor_name, "周敏");
    assert_eq!(demo_accounts[2].role, Role::FinanceLead);
    assert_eq!(demo_accounts[3].actor_id, "u_boss_01");
    assert_eq!(demo_accounts[3].actor_name, "王志远");
    assert_eq!(demo_accounts[3].role, Role::Boss);

    // Exact 2026-12-15 five-line baseline
    let snap = compute_five_line_snapshot(&conn, DEFAULT_BOOK_ID, DEFAULT_BUSINESS_DATE)
        .expect("compute snapshot");
    assert_eq!(snap.daily_revenue_cents, 2_901_734);
    assert_eq!(snap.cash_bank_balance_cents, 80_074_653);
    assert_eq!(snap.platform_transit_cents, 2_780_490);
    assert_eq!(
        snap.cash_bank_balance_cents + snap.platform_transit_cents,
        82_855_143
    );
    assert_eq!(snap.member_principal_cents, 43_402_250);
    assert_eq!(snap.credit_receivable_cents, 16_052_600);

    // 15 accounts (11 cash_bank + 4 clearing_transit)
    let acc_resp = run_execute(
        &mut conn,
        "u_cashier_01",
        None,
        "list_accounts",
        &json!({}),
        None,
        None,
        "cli",
    )
    .expect("list_accounts");
    let res = acc_resp.result.unwrap();
    assert_eq!(res["count"].as_u64(), Some(15));
    assert_eq!(res["cash_bank_total_cents"].as_i64(), Some(80_074_653));
    assert_eq!(res["platform_transit_total_cents"].as_i64(), Some(2_780_490));
    assert_eq!(res["grand_total_cents"].as_i64(), Some(82_855_143));

    // Seed counterparties include all 4 required names
    let cp_resp = run_execute(
        &mut conn,
        "u_cashier_01",
        None,
        "list_counterparties",
        &json!({}),
        None,
        None,
        "cli",
    )
    .expect("list_counterparties");
    let cp_text = cp_resp.result.unwrap().to_string();
    for expected in [
        "华东包装材料厂",
        "云帆零售有限公司",
        "顺达物流华东分部",
        "鲜汇生鲜配送",
    ] {
        assert!(cp_text.contains(expected), "missing counterparty {expected}");
    }
}

#[test]
fn rbac_manifest_filtering_and_forbidden_exit_3() {
    let mut conn = open_in_memory_db().unwrap();

    let cashier = fetch_tools_manifest(&conn, "u_cashier_01", None).unwrap();
    let accountant = fetch_tools_manifest(&conn, "u_accountant_01", None).unwrap();
    let lead = fetch_tools_manifest(&conn, "u_lead_01", None).unwrap();
    let boss = fetch_tools_manifest(&conn, "u_boss_01", None).unwrap();

    let has = |m: &CliToolsManifest, name: &str| m.tools.iter().any(|t| t.name == name);

    assert_eq!(cashier.tools.len(), 11);
    assert!(has(&cashier, "zero_cash_movement"));
    assert!(!has(&cashier, "review_cash_movement"));
    assert!(!has(&cashier, "get_boss_dashboard"));
    assert!(!has(&cashier, "list_audit_logs"));
    assert!(!has(&cashier, "run_python_analysis"));

    assert_eq!(accountant.tools.len(), 10);
    assert!(!has(&accountant, "zero_cash_movement"));
    assert!(!has(&accountant, "review_cash_movement"));
    assert!(!has(&accountant, "run_python_analysis"));

    assert_eq!(lead.tools.len(), 15);
    assert!(has(&lead, "review_cash_movement"));
    assert!(has(&lead, "run_python_analysis"));
    let py_tool = lead
        .tools
        .iter()
        .find(|t| t.name == "run_python_analysis")
        .unwrap();
    assert_eq!(py_tool.risk_level, ToolRiskLevel::Read);
    assert_eq!(py_tool.required_permission, Permission::AgentSandboxPython);

    assert_eq!(boss.tools.len(), 7);
    assert!(boss.tools.iter().all(|t| t.risk_level == ToolRiskLevel::Read));
    assert!(has(&boss, "run_python_analysis"));
    assert!(has(&boss, "get_boss_dashboard"));
    assert!(has(&boss, "list_audit_logs"));

    // Cashier forbidden from review_cash_movement & list_audit_logs
    let err = run_execute(
        &mut conn,
        "u_cashier_01",
        None,
        "review_cash_movement",
        &json!({"movement_id": "mov_001", "action": "approve"}),
        None,
        None,
        "agent",
    )
    .unwrap_err();
    assert_eq!(err.exit_code(), CLI_EXIT_FORBIDDEN);

    let err_audit = run_execute(
        &mut conn,
        "u_cashier_01",
        None,
        "list_audit_logs",
        &json!({}),
        None,
        None,
        "agent",
    )
    .unwrap_err();
    assert_eq!(err_audit.exit_code(), CLI_EXIT_FORBIDDEN);

    // Accountant forbidden from zero_cash_movement
    let err_zero = run_preview(
        &mut conn,
        "u_accountant_01",
        None,
        "zero_cash_movement",
        &json!({"movement_id": "mov_001", "reason": "测试"}),
        None,
        None,
    )
    .unwrap_err();
    assert_eq!(err_zero.exit_code(), CLI_EXIT_FORBIDDEN);

    // Boss forbidden from all writes
    let err_boss = run_execute(
        &mut conn,
        "u_boss_01",
        None,
        "create_cash_movement",
        &json!({"account_id": "acc_bank_main", "direction": "out", "amount_cents": 1000}),
        None,
        None,
        "agent",
    )
    .unwrap_err();
    assert_eq!(err_boss.exit_code(), CLI_EXIT_FORBIDDEN);
}

#[test]
fn preview_dry_run_computes_exact_delta_without_mutating_db() {
    let mut conn = open_in_memory_db().unwrap();
    let before_snap =
        compute_five_line_snapshot(&conn, DEFAULT_BOOK_ID, DEFAULT_BUSINESS_DATE).unwrap();
    let before_movs: i64 = conn
        .query_row("SELECT COUNT(1) FROM cash_movements", [], |r| r.get(0))
        .unwrap();
    let before_audits: i64 = conn
        .query_row("SELECT COUNT(1) FROM audit_logs", [], |r| r.get(0))
        .unwrap();

    let preview = run_preview(
        &mut conn,
        "u_cashier_01",
        None,
        "create_cash_movement",
        &json!({
            "business_date": "2026-12-15",
            "account_id": "acc_bank_main",
            "direction": "out",
            "amount_cents": 1_850_000,
            "category": "供应商货款",
            "counterparty_name": "鲜汇生鲜配送"
        }),
        None,
        Some("idem_preview_01"),
    )
    .expect("preview should succeed");

    assert_eq!(preview.before, before_snap);
    assert_eq!(preview.delta.cash_bank_balance_cents, -1_850_000);
    assert_eq!(preview.delta.daily_revenue_cents, 0);
    assert_eq!(
        preview.after.cash_bank_balance_cents,
        before_snap.cash_bank_balance_cents - 1_850_000
    );
    assert_eq!(preview.target_id.as_deref(), Some("acc_bank_main"));
    assert_eq!(preview.expected_version, Some(1));
    assert_eq!(preview.idempotency_key, "idem_preview_01");
    assert!(!preview.field_changes.is_empty());

    // Persistent DB MUST remain completely unchanged after preview!
    let after_snap =
        compute_five_line_snapshot(&conn, DEFAULT_BOOK_ID, DEFAULT_BUSINESS_DATE).unwrap();
    let after_movs: i64 = conn
        .query_row("SELECT COUNT(1) FROM cash_movements", [], |r| r.get(0))
        .unwrap();
    let after_audits: i64 = conn
        .query_row("SELECT COUNT(1) FROM audit_logs", [], |r| r.get(0))
        .unwrap();

    assert_eq!(after_snap, before_snap);
    assert_eq!(after_movs, before_movs);
    assert_eq!(after_audits, before_audits);
}

#[test]
fn optimistic_lock_conflict_returns_exit_2_with_payload() {
    let mut conn = open_in_memory_db().unwrap();

    // Preview review on mov_001 -> v1
    let preview = run_preview(
        &mut conn,
        "u_lead_01",
        None,
        "review_cash_movement",
        &json!({"movement_id": "mov_001", "action": "approve"}),
        None,
        None,
    )
    .unwrap();
    assert_eq!(preview.expected_version, Some(1));

    // Commit review with v1 -> succeeds and bumps mov_001 to v2
    let ok_resp = run_execute(
        &mut conn,
        "u_lead_01",
        None,
        "review_cash_movement",
        &json!({"movement_id": "mov_001", "action": "approve"}),
        Some(1),
        Some("idem_rev_1"),
        "agent",
    )
    .unwrap();
    assert!(ok_resp.ok);
    assert_eq!(ok_resp.result.unwrap()["version"].as_u64(), Some(2));

    // Stale concurrent revoke with expected_version=1 & different idempotency key -> Conflict (exit 2)
    let err = run_execute(
        &mut conn,
        "u_lead_01",
        None,
        "review_cash_movement",
        &json!({"movement_id": "mov_001", "action": "revoke"}),
        Some(1),
        Some("idem_rev_stale"),
        "agent",
    )
    .unwrap_err();
    assert_eq!(err.exit_code(), CLI_EXIT_VERSION_CONFLICT);
    match &err {
        CliError::Conflict(payload) => {
            assert_eq!(payload.code, "VERSION_CONFLICT");
            assert_eq!(payload.target_id.as_deref(), Some("mov_001"));
            assert_eq!(payload.expected_version, Some(1));
            assert_eq!(payload.latest_version, 2);
            assert!(payload.latest_record.is_some());
        }
        other => panic!("expected Conflict, got {other:?}"),
    }

    // Also test optimistic lock on update_actual_balance
    let _ = run_execute(
        &mut conn,
        "u_cashier_01",
        None,
        "update_actual_balance",
        &json!({"account_id": "acc_bank_main", "actual_balance_cents": 36_500_000}),
        Some(1),
        Some("idem_act_1"),
        "cli",
    )
    .unwrap();

    let err_acc = run_execute(
        &mut conn,
        "u_cashier_01",
        None,
        "update_actual_balance",
        &json!({"account_id": "acc_bank_main", "actual_balance_cents": 36_510_000}),
        Some(1),
        Some("idem_act_2"),
        "cli",
    )
    .unwrap_err();
    assert_eq!(err_acc.exit_code(), CLI_EXIT_VERSION_CONFLICT);
}

#[test]
fn idempotency_replay_prevents_duplicate_writes_and_false_conflicts() {
    let mut conn = open_in_memory_db().unwrap();
    let before =
        compute_five_line_snapshot(&conn, DEFAULT_BOOK_ID, DEFAULT_BUSINESS_DATE).unwrap();

    let args = json!({
        "business_date": "2026-12-15",
        "account_id": "acc_bank_main",
        "direction": "out",
        "amount_cents": 500_000,
        "category": "供应商货款",
        "counterparty_name": "鲜汇生鲜配送"
    });

    let first = run_execute(
        &mut conn,
        "u_cashier_01",
        None,
        "create_cash_movement",
        &args,
        Some(1),
        Some("idem_dup_001"),
        "agent",
    )
    .unwrap();
    assert!(first.ok);
    let first_res = first.result.unwrap();
    assert_eq!(first_res["idempotent_replay"].as_bool(), Some(false));
    let first_mov_id = first_res["movement_id"].as_str().unwrap().to_string();

    let mid_snap =
        compute_five_line_snapshot(&conn, DEFAULT_BOOK_ID, DEFAULT_BUSINESS_DATE).unwrap();
    assert_eq!(
        mid_snap.cash_bank_balance_cents,
        before.cash_bank_balance_cents - 500_000
    );

    // Retry with same idempotency_key (even with original expected_version=1) -> replays cached result!
    let second = run_execute(
        &mut conn,
        "u_cashier_01",
        None,
        "create_cash_movement",
        &args,
        Some(1),
        Some("idem_dup_001"),
        "agent",
    )
    .unwrap();
    assert!(second.ok);
    let second_res = second.result.unwrap();
    assert_eq!(second_res["idempotent_replay"].as_bool(), Some(true));
    assert_eq!(second_res["movement_id"].as_str(), Some(first_mov_id.as_str()));

    let after_snap =
        compute_five_line_snapshot(&conn, DEFAULT_BOOK_ID, DEFAULT_BUSINESS_DATE).unwrap();
    assert_eq!(after_snap, mid_snap);
}

#[test]
fn g01_three_way_mixed_repayment_and_missing_receipt_full_acid_rollback() {
    let mut conn = open_in_memory_db().unwrap();
    let baseline =
        compute_five_line_snapshot(&conn, DEFAULT_BOOK_ID, DEFAULT_BUSINESS_DATE).unwrap();
    let baseline_mov_count: i64 = conn
        .query_row("SELECT COUNT(1) FROM cash_movements", [], |r| r.get(0))
        .unwrap();

    // 1. Missing prepaid_receipt_no with cash + transit + prepaid_offset -> MUST REJECT & ROLLBACK ALL 3 LEGS!
    let bad_args = json!({
        "business_date": "2026-12-15",
        "customer_name": "张总",
        "cash_account_id": "acc_bank_main",
        "cash_amount_cents": 1_000_000,
        "transit_account_id": "acc_pos_transit",
        "transit_amount_cents": 500_000,
        "prepaid_offset_cents": 800_000
    });
    let err = run_execute(
        &mut conn,
        "u_cashier_01",
        None,
        "record_credit_repayment",
        &bad_args,
        None,
        Some("idem_g01_fail"),
        "agent",
    )
    .unwrap_err();
    assert_eq!(err.exit_code(), CLI_EXIT_VALIDATION_ERROR);

    // Verify 100% ACID rollback: NO partial cash or transit mutation!
    let after_fail =
        compute_five_line_snapshot(&conn, DEFAULT_BOOK_ID, DEFAULT_BUSINESS_DATE).unwrap();
    let after_fail_mov_count: i64 = conn
        .query_row("SELECT COUNT(1) FROM cash_movements", [], |r| r.get(0))
        .unwrap();
    assert_eq!(after_fail, baseline);
    assert_eq!(after_fail_mov_count, baseline_mov_count);

    // 2. Valid 3-way mixed repayment WITH prepaid_receipt_no -> commits all 3 legs atomically!
    let good_args = json!({
        "business_date": "2026-12-15",
        "customer_name": "张总",
        "cash_account_id": "acc_bank_main",
        "cash_amount_cents": 1_000_000,
        "transit_account_id": "acc_pos_transit",
        "transit_amount_cents": 500_000,
        "prepaid_offset_cents": 800_000,
        "prepaid_receipt_no": "RCP-20261215-088"
    });
    let ok = run_execute(
        &mut conn,
        "u_cashier_01",
        None,
        "record_credit_repayment",
        &good_args,
        None,
        Some("idem_g01_ok"),
        "agent",
    )
    .unwrap();
    assert!(ok.ok);

    let after_ok =
        compute_five_line_snapshot(&conn, DEFAULT_BOOK_ID, DEFAULT_BUSINESS_DATE).unwrap();
    assert_eq!(after_ok.daily_revenue_cents, baseline.daily_revenue_cents);
    assert_eq!(
        after_ok.cash_bank_balance_cents,
        baseline.cash_bank_balance_cents + 1_000_000
    );
    assert_eq!(
        after_ok.platform_transit_cents,
        baseline.platform_transit_cents + 500_000
    );
    assert_eq!(
        after_ok.member_principal_cents,
        baseline.member_principal_cents - 800_000
    );
    assert_eq!(
        after_ok.credit_receivable_cents,
        baseline.credit_receivable_cents - 2_300_000
    );
}

#[test]
fn platform_settlement_and_over_limit_guard() {
    let mut conn = open_in_memory_db().unwrap();
    let baseline =
        compute_five_line_snapshot(&conn, DEFAULT_BOOK_ID, DEFAULT_BUSINESS_DATE).unwrap();

    // Over-settlement guard: acc_meituan_transit has 896_440 cents; try settling 900_000 -> rejected!
    let over_err = run_execute(
        &mut conn,
        "u_cashier_01",
        None,
        "record_platform_settlement",
        &json!({
            "platform_account_id": "acc_transit_meituan", // also tests alias resolution!
            "bank_account_id": "acc_bank_main",
            "settlement_date": "2026-12-15",
            "net_received_cents": 880_000,
            "fee_cents": 20_000
        }),
        None,
        Some("idem_settle_over"),
        "agent",
    )
    .unwrap_err();
    assert_eq!(over_err.exit_code(), CLI_EXIT_VALIDATION_ERROR);

    // Valid settlement: net 480_000 + fee 20_000 = gross 500_000 <= 896_440
    let ok = run_execute(
        &mut conn,
        "u_cashier_01",
        None,
        "record_platform_settlement",
        &json!({
            "platform_account_id": "acc_transit_meituan",
            "bank_account_id": "acc_bank_main",
            "settlement_date": "2026-12-15",
            "net_received_cents": 480_000,
            "fee_cents": 20_000,
            "day_allocations": [{"business_date": "2026-12-15", "settled_cents": 500_000}]
        }),
        None,
        Some("idem_settle_ok"),
        "agent",
    )
    .unwrap();
    assert!(ok.ok);

    let after =
        compute_five_line_snapshot(&conn, DEFAULT_BOOK_ID, DEFAULT_BUSINESS_DATE).unwrap();
    assert_eq!(after.daily_revenue_cents, baseline.daily_revenue_cents);
    assert_eq!(
        after.cash_bank_balance_cents,
        baseline.cash_bank_balance_cents + 480_000
    );
    assert_eq!(
        after.platform_transit_cents,
        baseline.platform_transit_cents - 500_000
    );
}

#[test]
fn prepaid_topup_never_double_counts_daily_revenue() {
    let mut conn = open_in_memory_db().unwrap();
    let baseline =
        compute_five_line_snapshot(&conn, DEFAULT_BOOK_ID, DEFAULT_BUSINESS_DATE).unwrap();

    // Cash/wechat topup (using alias acc_wechat)
    let _ = run_execute(
        &mut conn,
        "u_cashier_01",
        None,
        "record_prepaid_topup",
        &json!({
            "business_date": "2026-12-15",
            "member_name": "李女士",
            "account_id": "acc_wechat",
            "principal_cents": 500_000,
            "gift_cents": 50_000,
            "receipt_no": "TOPUP-001"
        }),
        None,
        Some("idem_topup_cash"),
        "agent",
    )
    .unwrap();

    let after_cash =
        compute_five_line_snapshot(&conn, DEFAULT_BOOK_ID, DEFAULT_BUSINESS_DATE).unwrap();
    assert_eq!(after_cash.daily_revenue_cents, baseline.daily_revenue_cents);
    assert_eq!(
        after_cash.cash_bank_balance_cents,
        baseline.cash_bank_balance_cents + 500_000
    );
    assert_eq!(
        after_cash.member_principal_cents,
        baseline.member_principal_cents + 500_000
    );

    // Transit topup (POS)
    let _ = run_execute(
        &mut conn,
        "u_cashier_01",
        None,
        "record_prepaid_topup",
        &json!({
            "business_date": "2026-12-15",
            "member_name": "李女士",
            "account_id": "acc_pos_transit",
            "principal_cents": 300_000,
            "gift_cents": 0
        }),
        None,
        Some("idem_topup_transit"),
        "agent",
    )
    .unwrap();

    let after_transit =
        compute_five_line_snapshot(&conn, DEFAULT_BOOK_ID, DEFAULT_BUSINESS_DATE).unwrap();
    assert_eq!(
        after_transit.daily_revenue_cents,
        baseline.daily_revenue_cents
    );
    assert_eq!(
        after_transit.platform_transit_cents,
        baseline.platform_transit_cents + 300_000
    );
    assert_eq!(
        after_transit.member_principal_cents,
        baseline.member_principal_cents + 800_000
    );
}

#[test]
fn zero_cash_movement_protects_grouped_and_reviewed_records() {
    let mut conn = open_in_memory_db().unwrap();
    let baseline =
        compute_five_line_snapshot(&conn, DEFAULT_BOOK_ID, DEFAULT_BUSINESS_DATE).unwrap();

    // 1. Grouped unreviewed transfer mov_006 -> rejected!
    let err_grp = run_execute(
        &mut conn,
        "u_cashier_01",
        None,
        "zero_cash_movement",
        &json!({"movement_id": "mov_006", "reason": "尝试改零分组调拨"}),
        None,
        Some("idem_zero_grp"),
        "agent",
    )
    .unwrap_err();
    assert_eq!(err_grp.exit_code(), CLI_EXIT_VALIDATION_ERROR);

    // 2. Reviewed standalone mov_003 -> rejected!
    let err_rev = run_execute(
        &mut conn,
        "u_cashier_01",
        None,
        "zero_cash_movement",
        &json!({"movement_id": "mov_003", "reason": "尝试改零已复核流水"}),
        None,
        Some("idem_zero_rev"),
        "agent",
    )
    .unwrap_err();
    assert_eq!(err_rev.exit_code(), CLI_EXIT_VALIDATION_ERROR);

    // 3. Unreviewed standalone mov_001 (out 1_250_000 from acc_bank_main) -> succeeds and adds back 1_250_000!
    let ok = run_execute(
        &mut conn,
        "u_cashier_01",
        None,
        "zero_cash_movement",
        &json!({"movement_id": "mov_001", "reason": "重复录单改零留档"}),
        Some(1),
        Some("idem_zero_ok"),
        "agent",
    )
    .unwrap();
    assert!(ok.ok);
    let res = ok.result.unwrap();
    assert_eq!(res["amount_cents"].as_i64(), Some(0));
    assert_eq!(res["original_amount_cents"].as_i64(), Some(1_250_000));
    assert_eq!(res["is_zeroed"].as_bool(), Some(true));

    let after =
        compute_five_line_snapshot(&conn, DEFAULT_BOOK_ID, DEFAULT_BUSINESS_DATE).unwrap();
    assert_eq!(
        after.cash_bank_balance_cents,
        baseline.cash_bank_balance_cents + 1_250_000
    );
}

#[test]
fn set_payment_allocations_enforces_exact_sum_and_paired_transfer() {
    let mut conn = open_in_memory_db().unwrap();

    // mov_001 amount_cents = 1_250_000; mismatched sum 1_000_000 -> rejected
    let bad = run_execute(
        &mut conn,
        "u_accountant_01",
        None,
        "set_payment_allocations",
        &json!({
            "movement_id": "mov_001",
            "allocations": [
                {"expense_month": "2026-12", "category": "生鲜食材", "amount_cents": 1_000_000}
            ]
        }),
        Some(1),
        Some("idem_alloc_bad"),
        "agent",
    )
    .unwrap_err();
    assert_eq!(bad.exit_code(), CLI_EXIT_VALIDATION_ERROR);

    // Exact sum 750_000 + 500_000 = 1_250_000 -> succeeds
    let ok = run_execute(
        &mut conn,
        "u_accountant_01",
        None,
        "set_payment_allocations",
        &json!({
            "movement_id": "mov_001",
            "allocations": [
                {"expense_month": "2026-11", "category": "生鲜食材", "amount_cents": 750_000},
                {"expense_month": "2026-12", "category": "生鲜食材", "amount_cents": 500_000}
            ]
        }),
        Some(1),
        Some("idem_alloc_ok"),
        "agent",
    )
    .unwrap();
    assert!(ok.ok);
    assert_eq!(
        ok.result.unwrap()["total_allocated_cents"].as_i64(),
        Some(1_250_000)
    );

    // Paired internal transfer between two cash_bank accounts -> net cash_bank delta == 0, grouped!
    let before =
        compute_five_line_snapshot(&conn, DEFAULT_BOOK_ID, DEFAULT_BUSINESS_DATE).unwrap();
    let xfer = run_execute(
        &mut conn,
        "u_cashier_01",
        None,
        "create_cash_movement",
        &json!({
            "account_id": "acc_bank_main",
            "to_account_id": "acc_bank_payroll",
            "direction": "transfer",
            "amount_cents": 2_000_000,
            "summary": "调拨资金至工资专户"
        }),
        None,
        Some("idem_xfer_01"),
        "cli",
    )
    .unwrap();
    assert!(xfer.ok);
    let xfer_res = xfer.result.unwrap();
    let out_mov_id = xfer_res["out_movement_id"].as_str().unwrap();

    let after =
        compute_five_line_snapshot(&conn, DEFAULT_BOOK_ID, DEFAULT_BUSINESS_DATE).unwrap();
    assert_eq!(
        after.cash_bank_balance_cents,
        before.cash_bank_balance_cents
    );

    // Trying to zero one leg of the paired transfer must be rejected
    let zero_xfer_err = run_execute(
        &mut conn,
        "u_cashier_01",
        None,
        "zero_cash_movement",
        &json!({"movement_id": out_mov_id, "reason": "尝试单边改零"}),
        None,
        Some("idem_zero_xfer"),
        "cli",
    )
    .unwrap_err();
    assert_eq!(zero_xfer_err.exit_code(), CLI_EXIT_VALIDATION_ERROR);
}

#[test]
fn subprocess_cli_protocol_smoke_tests() {
    let bin = env!("CARGO_BIN_EXE_mock-finance-cli");
    let db_path = std::env::temp_dir().join(format!("xgbot_mock_cli_test_{}.db", Uuid::new_v4()));
    let db_str = db_path.to_str().unwrap().to_string();

    // 1. accounts
    let out = Command::new(bin)
        .args(["--db", &db_str, "accounts"])
        .output()
        .expect("run accounts");
    assert_eq!(out.status.code(), Some(CLI_EXIT_OK));
    let accounts: Vec<DemoAccountInfo> =
        serde_json::from_slice(&out.stdout).expect("stdout must be valid DemoAccountInfo[] JSON");
    assert_eq!(accounts.len(), 4);

    // 2. tools (Boss)
    let out = Command::new(bin)
        .args([
            "--db",
            &db_str,
            "--actor",
            "u_boss_01",
            "--book",
            "book_longlin",
            "tools",
        ])
        .output()
        .expect("run tools");
    assert_eq!(out.status.code(), Some(CLI_EXIT_OK));
    let manifest: CliToolsManifest =
        serde_json::from_slice(&out.stdout).expect("stdout must be valid CliToolsManifest JSON");
    assert_eq!(manifest.role, Role::Boss);
    assert!(manifest
        .tools
        .iter()
        .any(|t| t.name == "run_python_analysis"));

    // 3. Boss write -> exit 3 (CLI_EXIT_FORBIDDEN) + JSON error on stdout
    let out = Command::new(bin)
        .args([
            "--db",
            &db_str,
            "--actor",
            "u_boss_01",
            "execute",
            "--tool",
            "create_cash_movement",
            "--args",
            r#"{"account_id":"acc_bank_main","direction":"out","amount_cents":1000}"#,
        ])
        .output()
        .expect("run boss forbidden");
    assert_eq!(out.status.code(), Some(CLI_EXIT_FORBIDDEN));
    let resp: CliExecuteResponse =
        serde_json::from_slice(&out.stdout).expect("forbidden stdout must be JSON");
    assert!(!resp.ok);
    assert!(resp.error.is_some());

    // 4. Preview -> exit 0 + BeforeAfterPreview JSON
    let out = Command::new(bin)
        .args([
            "--db",
            &db_str,
            "--actor",
            "u_cashier_01",
            "preview",
            "--tool",
            "create_cash_movement",
            "--args",
            r#"{"account_id":"acc_bank_main","direction":"out","amount_cents":120000,"category":"日常费用"}"#,
        ])
        .output()
        .expect("run preview");
    assert_eq!(out.status.code(), Some(CLI_EXIT_OK));
    let preview: BeforeAfterPreview =
        serde_json::from_slice(&out.stdout).expect("preview stdout must be BeforeAfterPreview JSON");
    assert_eq!(preview.delta.cash_bank_balance_cents, -120_000);
    assert_eq!(preview.expected_version, Some(1));

    // 5. Execute with preview's expected_version and idempotency_key -> exit 0
    let out = Command::new(bin)
        .args([
            "--db",
            &db_str,
            "--actor",
            "u_cashier_01",
            "execute",
            "--tool",
            "create_cash_movement",
            "--args",
            r#"{"account_id":"acc_bank_main","direction":"out","amount_cents":120000,"category":"日常费用"}"#,
            "--expected-version",
            "1",
            "--idempotency-key",
            &preview.idempotency_key,
            "--channel",
            "agent",
        ])
        .output()
        .expect("run execute");
    assert_eq!(out.status.code(), Some(CLI_EXIT_OK));
    let exec_resp: CliExecuteResponse =
        serde_json::from_slice(&out.stdout).expect("execute stdout must be CliExecuteResponse JSON");
    assert!(exec_resp.ok);

    // 6. Stale optimistic lock -> exit 2 (CLI_EXIT_VERSION_CONFLICT) + ConflictPayload JSON
    let out = Command::new(bin)
        .args([
            "--db",
            &db_str,
            "--actor",
            "u_lead_01",
            "execute",
            "--tool",
            "review_cash_movement",
            "--args",
            r#"{"movement_id":"mov_001","action":"approve"}"#,
            "--expected-version",
            "99",
            "--idempotency-key",
            "idem_cli_conflict",
        ])
        .output()
        .expect("run conflict");
    assert_eq!(out.status.code(), Some(CLI_EXIT_VERSION_CONFLICT));
    let conflict_resp: CliExecuteResponse =
        serde_json::from_slice(&out.stdout).expect("conflict stdout must be JSON");
    assert!(!conflict_resp.ok);
    let conflict = conflict_resp.conflict.expect("conflict payload required");
    assert_eq!(conflict.latest_version, 1);
    assert_eq!(conflict.expected_version, Some(99));

    // 7. G01 missing receipt_no -> exit 4 (CLI_EXIT_VALIDATION_ERROR)
    let out = Command::new(bin)
        .args([
            "--db",
            &db_str,
            "--actor",
            "u_cashier_01",
            "execute",
            "--tool",
            "record_credit_repayment",
            "--args",
            r#"{"customer_name":"张总","cash_amount_cents":10000,"prepaid_offset_cents":20000}"#,
        ])
        .output()
        .expect("run validation error");
    assert_eq!(out.status.code(), Some(CLI_EXIT_VALIDATION_ERROR));
    let val_resp: CliExecuteResponse =
        serde_json::from_slice(&out.stdout).expect("validation stdout must be JSON");
    assert!(!val_resp.ok);

    // 8. FinanceLead reads audit logs -> sees our committed agent write
    let out = Command::new(bin)
        .args([
            "--db",
            &db_str,
            "--actor",
            "u_lead_01",
            "execute",
            "--tool",
            "list_audit_logs",
            "--args",
            r#"{"limit":10}"#,
        ])
        .output()
        .expect("run list_audit_logs");
    assert_eq!(out.status.code(), Some(CLI_EXIT_OK));
    let audit_resp: CliExecuteResponse = serde_json::from_slice(&out.stdout).unwrap();
    assert!(audit_resp.ok);
    let logs = audit_resp.result.unwrap()["logs"].as_array().unwrap().clone();
    assert!(logs
        .iter()
        .any(|l| l["idempotency_key"].as_str() == Some(preview.idempotency_key.as_str())));

    // Clean up temp db + WAL/SHM files
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(format!("{db_str}-wal"));
    let _ = std::fs::remove_file(format!("{db_str}-shm"));
}

#[test]
fn smart_fallback_argument_shapes_and_mov_latest_resolution() {
    let mut conn = open_in_memory_db().unwrap();

    // 1. list_cash_movements with date + review_status = unreviewed
    let list_resp = run_execute(
        &mut conn,
        "u_lead_01",
        None,
        "list_cash_movements",
        &json!({"date": "2026-12-15", "review_status": "unreviewed", "limit": 20}),
        None,
        None,
        "agent",
    )
    .unwrap();
    let movs = list_resp.result.unwrap()["movements"]
        .as_array()
        .unwrap()
        .clone();
    assert!(!movs.is_empty());
    assert!(movs.iter().all(|m| m["review_status"] == "unreviewed"));

    // 2. get_boss_dashboard + run_python_analysis fallback as Boss
    let dash = run_execute(
        &mut conn,
        "u_boss_01",
        None,
        "get_boss_dashboard",
        &json!({"period": "month", "date": "2026-12-15"}),
        None,
        None,
        "agent",
    )
    .unwrap();
    let dash_val = dash.result.unwrap();
    assert_eq!(dash_val["total_funds_cents"].as_i64(), Some(82_855_143));
    assert!(dash_val["summary"].as_str().unwrap().contains("龙鳞小馆"));

    let py = run_execute(
        &mut conn,
        "u_boss_01",
        None,
        "run_python_analysis",
        &json!({"prompt": "分析资金结构与挂账回收风险", "period": "month"}),
        None,
        None,
        "agent",
    )
    .unwrap();
    assert!(py.result.unwrap()["stdout"]
        .as_str()
        .unwrap()
        .contains("实有资金占比"));

    // 3. review_cash_movement with mov_latest approve -> resolves latest unreviewed (mov_001)
    let rev_preview = run_preview(
        &mut conn,
        "u_lead_01",
        None,
        "review_cash_movement",
        &json!({"movement_id": "mov_latest", "action": "approve"}),
        None,
        None,
    )
    .unwrap();
    assert_eq!(rev_preview.target_id.as_deref(), Some("mov_001"));

    let rev_ok = run_execute(
        &mut conn,
        "u_lead_01",
        None,
        "review_cash_movement",
        &json!({"movement_id": "mov_latest", "action": "approve"}),
        rev_preview.expected_version,
        Some(&rev_preview.idempotency_key),
        "agent",
    )
    .unwrap();
    assert_eq!(rev_ok.result.unwrap()["movement_id"].as_str(), Some("mov_001"));

    // 4. revoke review on mov_001 -> then zero_cash_movement with mov_latest succeeds!
    let revoke_ok = run_execute(
        &mut conn,
        "u_lead_01",
        None,
        "review_cash_movement",
        &json!({"movement_id": "mov_001", "action": "revoke", "reason": "金额待核实"}),
        Some(2),
        Some("idem_revoke_001"),
        "agent",
    )
    .unwrap();
    assert_eq!(
        revoke_ok.result.unwrap()["review_status"].as_str(),
        Some("unreviewed")
    );

    let zero_latest = run_execute(
        &mut conn,
        "u_cashier_01",
        None,
        "zero_cash_movement",
        &json!({"movement_id": "mov_latest", "reason": "撤回复核后改零"}),
        None,
        Some("idem_zero_latest"),
        "agent",
    )
    .unwrap();
    assert_eq!(
        zero_latest.result.unwrap()["movement_id"].as_str(),
        Some("mov_001")
    );
}
