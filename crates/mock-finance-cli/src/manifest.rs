use agent_protocol::{
    has_permission, role_label, role_permissions, ActorContext, CliToolsManifest,
    DynamicToolDescriptor, Permission, Role, ToolRiskLevel,
};
use serde_json::json;

use crate::error::CliError;

/// Concise role-specific Chinese operating guidance embedded in `CliToolsManifest`.
pub fn role_guide_for(role: Role) -> &'static str {
    match role {
        Role::Cashier => {
            "【出纳职责边界】仅可办理日常资金收支、实盘核对、平台结算核销、会员预存充值、挂账混合回款（G01）及未复核非分组流水改零留档。严禁越权复核审批或查阅管理层审计/看板；所有写操作必须先经预览并由人工确认。"
        }
        Role::Accountant => {
            "【会计职责边界】可查询资金流水与账户余额、登记收支、办理平台结算/预存/挂账回款及设置付款费用分摊。严格遵守职责分离：无流水改零（cashbook:zero）权限，无复核审批（cashbook:review）权限。"
        }
        Role::FinanceLead => {
            "【财务负责人职责边界】持有全部13项权限，可对出纳流水执行复核通过或撤回复核、查阅经营看板与全量审计日志，并可调用受控 Python 沙盒进行只读资金分析。涉及写账/复核/改零操作仍需先预览后确认。"
        }
        Role::Boss => {
            "【总经理/老板只读边界】严格只读角色！仅可查阅五线联动快照、经营看板、账户余额、资金流水与审计追踪，并可调用受控 Python 沙盒执行只读分析。严禁执行任何写账、改零、结算或复核操作。"
        }
    }
}

/// Complete catalog of tools exposed by the mock finance external app CLI.
pub fn all_tool_descriptors() -> Vec<DynamicToolDescriptor> {
    vec![
        // ─── Read tools ──────────────────────────────────────────────────────────
        DynamicToolDescriptor {
            name: "get_five_line_snapshot".into(),
            title: "五线联动快照".into(),
            description: "查询指定营业日的五线联动经营快照（当日营收、现金与银行余额、平台在途资金、会员预存本金、挂账应收余额）及营收清分明细。".into(),
            required_permission: Permission::CashbookRead,
            risk_level: ToolRiskLevel::Read,
            role_guide: "只读查询，返回整数分五线快照与当日营收构成。".into(),
            json_schema: json!({
                "type": "object",
                "properties": {
                    "business_date": { "type": "string", "description": "营业日期 YYYY-MM-DD，默认 2026-12-15" }
                }
            }),
        },
        DynamicToolDescriptor {
            name: "list_cash_movements".into(),
            title: "查询资金流水明细".into(),
            description: "按营业日期、复核状态、账户或收支方向查询资金流水明细（含版本号与分组标识）。".into(),
            required_permission: Permission::CashbookRead,
            risk_level: ToolRiskLevel::Read,
            role_guide: "只读查询，可用于查看待复核（unreviewed）或已复核（reviewed）流水。".into(),
            json_schema: json!({
                "type": "object",
                "properties": {
                    "date": { "type": "string", "description": "营业日期 YYYY-MM-DD（可选）" },
                    "business_date": { "type": "string", "description": "营业日期别名 YYYY-MM-DD（可选）" },
                    "review_status": { "type": "string", "enum": ["unreviewed", "reviewed"] },
                    "account_id": { "type": "string" },
                    "direction": { "type": "string", "enum": ["in", "out"] },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200, "default": 20 }
                }
            }),
        },
        DynamicToolDescriptor {
            name: "list_accounts".into(),
            title: "账户余额列表".into(),
            description: "查询全部15个实有资金账户（cash_bank）与平台在途账户（clearing_transit）的账面余额、实盘余额、差异及乐观锁版本号。".into(),
            required_permission: Permission::CashbookRead,
            risk_level: ToolRiskLevel::Read,
            role_guide: "只读查询，用于核对实有资金与平台在途分布。".into(),
            json_schema: json!({
                "type": "object",
                "properties": {
                    "account_type": { "type": "string", "enum": ["cash_bank", "clearing_transit"] }
                }
            }),
        },
        DynamicToolDescriptor {
            name: "list_counterparties".into(),
            title: "往来单位列表".into(),
            description: "查询账套内登记的供应商与客户往来单位名单。".into(),
            required_permission: Permission::CashbookRead,
            risk_level: ToolRiskLevel::Read,
            role_guide: "只读查询，辅助核对付款与回款往来单位。".into(),
            json_schema: json!({
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "enum": ["supplier", "customer", "both"] },
                    "search": { "type": "string" }
                }
            }),
        },
        DynamicToolDescriptor {
            name: "get_boss_dashboard".into(),
            title: "实时经营看板".into(),
            description: "获取管理层实时经营看板（五线快照、现金与在途结构、当日收支、待复核笔数与挂账客户明细）。".into(),
            required_permission: Permission::DashboardRead,
            risk_level: ToolRiskLevel::Read,
            role_guide: "仅财务负责人与老板可访问的经营总览只读视图。".into(),
            json_schema: json!({
                "type": "object",
                "properties": {
                    "period": { "type": "string", "enum": ["day", "month", "year"], "default": "month" },
                    "date": { "type": "string", "description": "基准日期 YYYY-MM-DD，默认 2026-12-15" }
                }
            }),
        },
        DynamicToolDescriptor {
            name: "list_audit_logs".into(),
            title: "查询审计日志".into(),
            description: "查询账套写操作审计追踪日志（含操作人、角色、渠道、工具、前后五线变动与幂等键）。".into(),
            required_permission: Permission::AuditRead,
            risk_level: ToolRiskLevel::Read,
            role_guide: "仅财务负责人与老板可查阅的不可篡改审计追踪记录。".into(),
            json_schema: json!({
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200, "default": 20 },
                    "tool_name": { "type": "string" },
                    "actor_id": { "type": "string" }
                }
            }),
        },
        DynamicToolDescriptor {
            name: "run_python_analysis".into(),
            title: "受控 Python 数据分析沙盒".into(),
            description: "在隔离只读沙盒中运行 Python 财务指标分析（资金结构占比、挂账回收风险、收支趋势测算），由 Agent Runtime 本地拦截执行。".into(),
            required_permission: Permission::AgentSandboxPython,
            risk_level: ToolRiskLevel::Read,
            role_guide: "仅财务负责人与老板可用的只读数据分析沙盒，绝不修改数据库。".into(),
            json_schema: json!({
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "分析问题或测算目标" },
                    "period": { "type": "string", "enum": ["day", "month", "year"], "default": "month" },
                    "code": { "type": "string", "description": "可选的受控只读 Python 分析脚本" }
                },
                "required": ["prompt"]
            }),
        },
        // ─── WriteConfirm tools ──────────────────────────────────────────────────
        DynamicToolDescriptor {
            name: "create_cash_movement".into(),
            title: "登记资金收支/内部调拨".into(),
            description: "录入一笔手工资金收入/支出流水，或在指定 to_account_id 时原子创建成对内部调拨分组流水。".into(),
            required_permission: Permission::CashbookWrite,
            risk_level: ToolRiskLevel::WriteConfirm,
            role_guide: "写操作，必须先通过 preview 展示五线变动并获确认。".into(),
            json_schema: json!({
                "type": "object",
                "properties": {
                    "business_date": { "type": "string", "default": "2026-12-15" },
                    "actual_date": { "type": "string" },
                    "account_id": { "type": "string", "description": "主资金账户ID，如 acc_bank_main" },
                    "to_account_id": { "type": "string", "description": "内部调拨转入账户ID（提供时自动成对入账）" },
                    "direction": { "type": "string", "enum": ["in", "out", "transfer"] },
                    "amount_cents": { "type": "integer", "minimum": 1, "description": "金额（整数分）" },
                    "category": { "type": "string" },
                    "counterparty_name": { "type": "string" },
                    "summary": { "type": "string" },
                    "source": { "type": "string", "default": "agent" },
                    "idempotency_key": { "type": "string" }
                },
                "required": ["account_id", "direction", "amount_cents"]
            }),
        },
        DynamicToolDescriptor {
            name: "zero_cash_movement".into(),
            title: "流水改零留档".into(),
            description: "对未复核且非分组联动的普通流水执行改零留档（保留原金额与原因并回冲账户余额），禁止对已复核或分组流水改零。".into(),
            required_permission: Permission::CashbookZero,
            risk_level: ToolRiskLevel::WriteConfirm,
            role_guide: "仅出纳与财务负责人可执行，严格校验乐观锁版本号与非分组/未复核约束。".into(),
            json_schema: json!({
                "type": "object",
                "properties": {
                    "movement_id": { "type": "string", "description": "流水ID（或 mov_latest 指向最新可改零流水）" },
                    "reason": { "type": "string", "description": "改零原因（必填）" },
                    "expected_version": { "type": "integer", "minimum": 1 },
                    "idempotency_key": { "type": "string" }
                },
                "required": ["movement_id", "reason"]
            }),
        },
        DynamicToolDescriptor {
            name: "set_payment_allocations".into(),
            title: "设置付款费用分摊".into(),
            description: "为指定资金流水设置费用归属分摊明细，所有分摊项 amount_cents 之和必须严格等于流水金额。".into(),
            required_permission: Permission::CashbookWrite,
            risk_level: ToolRiskLevel::WriteConfirm,
            role_guide: "写操作，严格校验分摊总额与流水金额一致及乐观锁版本号。".into(),
            json_schema: json!({
                "type": "object",
                "properties": {
                    "movement_id": { "type": "string" },
                    "allocations": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "expense_month": { "type": "string" },
                                "category": { "type": "string" },
                                "cost_center": { "type": "string" },
                                "counterparty_name": { "type": "string" },
                                "amount_cents": { "type": "integer", "minimum": 1 },
                                "note": { "type": "string" }
                            },
                            "required": ["amount_cents"]
                        }
                    },
                    "expected_version": { "type": "integer", "minimum": 1 },
                    "idempotency_key": { "type": "string" }
                },
                "required": ["movement_id", "allocations"]
            }),
        },
        DynamicToolDescriptor {
            name: "record_platform_settlement".into(),
            title: "平台到账结算核销".into(),
            description: "核销平台在途资金到银行账户：银行账户 += 净到账金额，在途账户 -= (净到账 + 手续费)，严禁超额核销。".into(),
            required_permission: Permission::CashbookWrite,
            risk_level: ToolRiskLevel::WriteConfirm,
            role_guide: "原子分组写操作，不影响当日营收，仅在实有资金与在途资金间结转并扣减手续费。".into(),
            json_schema: json!({
                "type": "object",
                "properties": {
                    "platform_account_id": { "type": "string", "description": "在途账户ID，如 acc_meituan_transit" },
                    "bank_account_id": { "type": "string", "description": "收款银行账户ID，如 acc_bank_main" },
                    "settlement_date": { "type": "string", "default": "2026-12-15" },
                    "net_received_cents": { "type": "integer", "minimum": 1 },
                    "fee_cents": { "type": "integer", "minimum": 0, "default": 0 },
                    "day_allocations": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "business_date": { "type": "string" },
                                "settled_cents": { "type": "integer", "minimum": 1 }
                            },
                            "required": ["business_date", "settled_cents"]
                        }
                    },
                    "note": { "type": "string" },
                    "expected_version": { "type": "integer", "minimum": 1 },
                    "idempotency_key": { "type": "string" }
                },
                "required": ["platform_account_id", "bank_account_id", "net_received_cents"]
            }),
        },
        DynamicToolDescriptor {
            name: "record_prepaid_topup".into(),
            title: "会员预存充值".into(),
            description: "记录会员预存本金与赠金充值（支持现金/银行或在途账户入账），增加会员预存本金负债，绝不重复计入当日营收。".into(),
            required_permission: Permission::CashbookWrite,
            risk_level: ToolRiskLevel::WriteConfirm,
            role_guide: "写操作，严格区分预存本金负债与经营营收（daily_revenue_cents 变动恒为 0）。".into(),
            json_schema: json!({
                "type": "object",
                "properties": {
                    "business_date": { "type": "string", "default": "2026-12-15" },
                    "member_name": { "type": "string" },
                    "account_id": { "type": "string", "description": "收款账户ID（支持 cash_bank 或 clearing_transit）" },
                    "principal_cents": { "type": "integer", "minimum": 1, "description": "充值本金（整数分）" },
                    "gift_cents": { "type": "integer", "minimum": 0, "default": 0, "description": "赠金（整数分，不计入本金与营收）" },
                    "receipt_no": { "type": "string" },
                    "note": { "type": "string" },
                    "idempotency_key": { "type": "string" }
                },
                "required": ["member_name", "account_id", "principal_cents"]
            }),
        },
        DynamicToolDescriptor {
            name: "record_credit_repayment".into(),
            title: "挂账混合回款（G01）".into(),
            description: "原子执行挂账客户三路混合回款：实收现金/银行 + 平台在途 + 会员预存本金冲抵。当 prepaid_offset_cents > 0 时必须提供 prepaid_receipt_no，否则整笔事务回滚。".into(),
            required_permission: Permission::CashbookWrite,
            risk_level: ToolRiskLevel::WriteConfirm,
            role_guide: "G01 核心原子事务，三路回款同成同败，不计入当日营收。".into(),
            json_schema: json!({
                "type": "object",
                "properties": {
                    "business_date": { "type": "string", "default": "2026-12-15" },
                    "customer_name": { "type": "string" },
                    "cash_account_id": { "type": "string" },
                    "cash_amount_cents": { "type": "integer", "minimum": 0, "default": 0 },
                    "transit_account_id": { "type": "string" },
                    "transit_amount_cents": { "type": "integer", "minimum": 0, "default": 0 },
                    "prepaid_offset_cents": { "type": "integer", "minimum": 0, "default": 0 },
                    "prepaid_receipt_no": { "type": "string", "description": "预存冲抵收据号（prepaid_offset_cents > 0 时必填）" },
                    "note": { "type": "string" },
                    "expected_version": { "type": "integer", "minimum": 1 },
                    "idempotency_key": { "type": "string" }
                },
                "required": ["customer_name"]
            }),
        },
        DynamicToolDescriptor {
            name: "update_actual_balance".into(),
            title: "更新账户实盘余额".into(),
            description: "录入银行对账单或现金盘点后的实盘余额，计算账实差异并递增账户版本号。".into(),
            required_permission: Permission::CashbookWrite,
            risk_level: ToolRiskLevel::WriteConfirm,
            role_guide: "写操作，受乐观锁保护，用于每日盘点核对。".into(),
            json_schema: json!({
                "type": "object",
                "properties": {
                    "account_id": { "type": "string" },
                    "actual_balance_cents": { "type": "integer" },
                    "reason": { "type": "string" },
                    "expected_version": { "type": "integer", "minimum": 1 },
                    "idempotency_key": { "type": "string" }
                },
                "required": ["account_id", "actual_balance_cents"]
            }),
        },
        DynamicToolDescriptor {
            name: "review_cash_movement".into(),
            title: "复核/撤回资金流水".into(),
            description: "由财务负责人对出纳资金流水执行复核通过（approve）或撤回复核（revoke），递增流水版本号。".into(),
            required_permission: Permission::CashbookReview,
            risk_level: ToolRiskLevel::WriteConfirm,
            role_guide: "依据职责分离（SoD）原则，仅财务负责人具备此权限。".into(),
            json_schema: json!({
                "type": "object",
                "properties": {
                    "movement_id": { "type": "string", "description": "流水ID（或 mov_latest）" },
                    "action": { "type": "string", "enum": ["approve", "revoke"], "default": "approve" },
                    "reason": { "type": "string" },
                    "expected_version": { "type": "integer", "minimum": 1 },
                    "idempotency_key": { "type": "string" }
                },
                "required": ["movement_id"]
            }),
        },
    ]
}

/// Finds a tool descriptor by exact snake_case name.
pub fn find_tool_descriptor(name: &str) -> Option<DynamicToolDescriptor> {
    all_tool_descriptors().into_iter().find(|t| t.name == name)
}

/// Validates that the tool exists and that the actor's role holds its required permission.
pub fn authorize_tool(
    actor: &ActorContext,
    tool_name: &str,
) -> Result<DynamicToolDescriptor, CliError> {
    let desc = find_tool_descriptor(tool_name)
        .ok_or_else(|| CliError::Validation(format!("未知的工具名称: {tool_name}")))?;
    if !has_permission(actor.role, desc.required_permission) {
        return Err(CliError::Forbidden(format!(
            "权限不足：角色「{}」({}) 缺少 {} 权限，禁止调用工具 {}",
            role_label(actor.role),
            actor.role.as_str(),
            desc.required_permission.as_str(),
            tool_name
        )));
    }
    Ok(desc)
}

/// Builds the role-filtered `CliToolsManifest` for `<cli> --actor <id> tools`.
pub fn build_tools_manifest(actor: &ActorContext) -> CliToolsManifest {
    let perms = role_permissions(actor.role);
    let tools = all_tool_descriptors()
        .into_iter()
        .filter(|t| perms.contains(&t.required_permission))
        .collect();

    CliToolsManifest {
        actor: actor.clone(),
        role: actor.role,
        role_label: role_label(actor.role).to_string(),
        role_guide: role_guide_for(actor.role).to_string(),
        permissions: perms.to_vec(),
        tools,
    }
}
