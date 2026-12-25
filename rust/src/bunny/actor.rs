//! Single-Owner Tokio `BunnyActor` backed by Generational `Vec<Slot<T>>` Arenas.
//!
//! Concurrency architecture following Rust / Tokio best practices (Alice Ryhl "Actors with Tokio"
//! + Catherine West Data-Oriented Generational Arenas):
//! - **ZERO `Arc<Mutex<Node>>` linked lists**: All Item Spaces, Assignments, Work-State Ledger entries,
//!   and Skill Candidates live inside contiguous `Arena<T>` vectors linked by 8-byte `Copy` `SlotId`s
//!   and intrusive `IndexList` chains.
//! - **Single-owner mutable state**: Only `BunnyActor` mutates `BunnyWorld`, completely eliminating
//!   lock contention and deadlock cycles. Callers communicate via bounded `mpsc` + non-blocking `oneshot`.
//! - **Zero-Token Idle & 2,000 ms Batch Coalescing**: When no inbox reports are pending, the actor
//!   parks on `cmd_rx.recv()` with 0 CPU wakeups and 0 tokens. Dense report bursts arm a single
//!   2,000 ms coalescing timer (capped at max 3 wakeups / 60s), respect busy-coordinator & user-typing
//!   deferral, and support user steering preemption.

use crate::arena::{Arena, IndexList, IntrusiveLinked, LinkNode, SlotId};
use crate::audit::sha256_hex;
use crate::bunny::acceptance::{
    DoneWhenCheck, FIRST_PARAGRAPH_MAX_TOKENS, MAX_SILENT_REWORK_ROUNDS, Step1Report,
    VerdictDecision, VerifierVerdict, first_paragraph_slice, format_l2_pyramid_report,
    measure_first_paragraph_savings, run_deterministic_verifier, run_step1_machine_checks,
};
use crate::bunny::compaction::{
    CompactedContext, CompactionInput, CompactionStatus, evaluate_and_compact,
};
use crate::bunny::disk::{
    BriefSection, BunnyDisk, SpaceBrief, SpaceMetaDisk, estimate_tokens_fast,
};
use crate::store::normalize_slug;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc, oneshot};

pub const MAX_ACTIVE_ASSIGNMENTS: usize = 20;
pub const DEFAULT_COALESCE_MS: u64 = 2_000;
pub const WAKEUP_WINDOW_MS: i64 = 60_000;
pub const MAX_WAKEUPS_PER_WINDOW: usize = 3;
pub const WORKER_CONSTRAINT_BUDGET_TOKENS: usize = 500;
pub const CANDIDATE_COOLDOWN_MS: i64 = 7 * 86_400_000; // 7 days

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateLevel {
    L0Silent,
    L1Acknowledged,
    L2Interrupt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssignmentStatus {
    Queued,
    Running,
    WaitingApproval,
    WaitingAnswer,
    Reviewing,
    AwaitingClaim,
    Completed,
    Failed,
}

impl AssignmentStatus {
    /// Per `minimax-code`: ONLY `Running` consumes an active admission slot (max 20).
    /// `WaitingApproval`, `WaitingAnswer`, `Reviewing`, etc. hold 0 slots!
    #[inline]
    pub const fn holds_active_slot(self) -> bool {
        matches!(self, Self::Running)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LedgerKind {
    Correction,
    Constraint,
    OpenQuestion,
    ContextGap,
}

impl LedgerKind {
    #[inline]
    pub const fn is_rule(self) -> bool {
        matches!(self, Self::Correction | Self::Constraint)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LedgerStatus {
    Active,
    Superseded,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateStatus {
    Tracking,
    Proposed,
    Confirmed,
    Cooldown,
    Dismissed,
}

// ============================================================================
// Arena-stored Entities (contiguous Vec<Slot<T>> + intrusive IndexList links!)
// ============================================================================

#[derive(Clone, Debug)]
pub struct SpaceNode {
    pub id: String,
    pub slug: String,
    pub title: String,
    pub status: String,
    pub brief: SpaceBrief,
    pub revision: String,
    pub archive_count: u32,
    pub created_ms: i64,
    pub updated_ms: i64,
    /// Intrusive list of `AssignmentNode`s belonging to this Space (zero Vec allocs per link!).
    pub assignments: IndexList,
    /// Intrusive list of `LedgerNode`s scoped to this Space.
    pub ledger_items: IndexList,
}

#[derive(Clone, Debug)]
pub struct AssignmentNode {
    pub id: String,
    pub purpose: String, // "bunny-assignment:<coord_id>"
    pub space_slot: Option<SlotId>,
    pub space_slug: String,
    pub title: String,
    pub prompt: String,
    pub injected_constraints: String,
    pub status: AssignmentStatus,
    pub strict_verdict_gate: bool,
    pub rework_count: u8,
    pub done_when: Vec<DoneWhenCheck>,
    pub last_step1: Option<Step1Report>,
    pub last_verdict: Option<VerifierVerdict>,
    pub delivery_digest: String,
    pub full_report: String,
    pub first_para_digest: String,
    pub token_savings_pct: f64,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub link: LinkNode,
}

impl IntrusiveLinked for AssignmentNode {
    fn link(&self) -> &LinkNode {
        &self.link
    }
    fn link_mut(&mut self) -> &mut LinkNode {
        &mut self.link
    }
}

#[derive(Clone, Debug)]
pub struct LedgerNode {
    pub id: String,
    pub operation_id: String,
    pub scope: String, // "global" or "space:<slug>"
    pub space_slot: Option<SlotId>,
    pub kind: LedgerKind,
    pub status: LedgerStatus,
    pub content: String,
    pub superseded_by: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub link: LinkNode,
}

impl IntrusiveLinked for LedgerNode {
    fn link(&self) -> &LinkNode {
        &self.link
    }
    fn link_mut(&mut self) -> &mut LinkNode {
        &mut self.link
    }
}

#[derive(Clone, Debug)]
pub struct SkillCandidateNode {
    pub slug: String,
    pub title: String,
    pub signature: String,
    pub trigger_pattern: String,
    pub steps: Vec<String>,
    pub occurrences: u32,
    pub status: CandidateStatus,
    pub cooldown_until_ms: i64,
    pub draft_path: String,
    pub updated_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InboxEvent {
    pub id: u64,
    pub origin: String,
    pub space_slug: String,
    pub assignment_id: String,
    pub kind: String, // "worker_report" | "heartbeat" | "approval_needed" | "user_steering"
    pub summary: String,
    pub delivery_mode: String, // "full" | "delta"
    pub created_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OutboxEvent {
    pub id: u64,
    pub level: GateLevel,
    pub kind: String,
    pub space_slug: String,
    pub assignment_id: String,
    pub title: String,
    pub body: String,
    pub delivery_mode: String,
    pub coalesced_count: usize,
    pub created_ms: i64,
    pub acknowledged: bool,
}

// ============================================================================
// External DTOs (Serialized for Axum JSON & SSE)
// ============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpaceView {
    pub id: String,
    pub slot_id: String,
    pub slug: String,
    pub title: String,
    pub status: String,
    pub revision: String,
    pub brief: SpaceBrief,
    pub brief_markdown: String,
    pub char_len: usize,
    pub archive_count: u32,
    pub assignment_count: u32,
    pub ledger_count: u32,
    pub updated_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AssignmentView {
    pub id: String,
    pub slot_id: String,
    pub purpose: String,
    pub space_slug: String,
    pub title: String,
    pub status: AssignmentStatus,
    pub strict_verdict_gate: bool,
    pub rework_count: u8,
    pub injected_constraints: String,
    pub last_step1: Option<Step1Report>,
    pub last_verdict: Option<VerifierVerdict>,
    pub first_para_digest: String,
    pub token_savings_pct: f64,
    pub created_ms: i64,
    pub updated_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LedgerView {
    pub id: String,
    pub slot_id: String,
    pub operation_id: String,
    pub scope: String,
    pub kind: LedgerKind,
    pub status: LedgerStatus,
    pub content: String,
    pub superseded_by: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LedgerOverview {
    pub rules_budget_pct: u8,
    pub questions_budget_pct: u8,
    pub active_rules_count: usize,
    pub active_questions_count: usize,
    pub worker_constraint_excerpt: String,
    pub entries: Vec<LedgerView>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CandidateView {
    pub slug: String,
    pub title: String,
    pub trigger_pattern: String,
    pub steps: Vec<String>,
    pub occurrences: u32,
    pub status: CandidateStatus,
    pub cooldown_until_ms: i64,
    pub draft_path: String,
    pub updated_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BunnyOverview {
    pub engine: String,
    pub arena_spaces_len: usize,
    pub arena_assignments_len: usize,
    pub arena_ledger_len: usize,
    pub arena_candidates_len: usize,
    pub active_slots_used: usize,
    pub max_active_slots: usize,
    pub queued_assignments: usize,
    pub pending_coalesce_inbox: usize,
    pub coalesce_window_ms: u64,
    pub wakeups_total: u64,
    pub wakeups_in_60s: usize,
    pub l0_silent_count: u64,
    pub l1_count: u64,
    pub l2_count: u64,
    pub coordinator_busy: bool,
    pub user_typing: bool,
    pub steering_preemptions: u64,
    pub zero_token_idle: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BunnySseEvent {
    pub event_type: String,
    pub level: GateLevel,
    pub payload: serde_json::Value,
    pub timestamp_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SubmitDeliverableResult {
    pub assignment: AssignmentView,
    pub step1: Step1Report,
    pub verdict: VerifierVerdict,
    pub gate_level: GateLevel,
    pub action: String, // "accepted_l2" | "awaiting_claim" | "silent_rework_l0" | "escalated_l2"
    pub report_preview: String,
    pub full_report_tokens: usize,
    pub injected_tokens: usize,
    pub token_savings_pct: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CoalesceFlushReport {
    pub merged_events: usize,
    pub wakeups_triggered: usize,
    pub rate_limited: bool,
    pub deferred_reason: Option<String>,
    pub outbox_event: Option<OutboxEvent>,
}

// ============================================================================
// Actor Commands
// ============================================================================

pub enum BunnyCmd {
    GetOverview(oneshot::Sender<BunnyOverview>),
    ListSpaces(oneshot::Sender<Vec<SpaceView>>),
    CreateSpace {
        title: String,
        slug: Option<String>,
        conventions: Option<String>,
        reply: oneshot::Sender<Result<SpaceView, String>>,
    },
    UpdateSpaceBrief {
        slug: String,
        expected_revision: String,
        section: Option<String>,
        content: String,
        reply: oneshot::Sender<Result<SpaceView, (u16, String)>>,
    },
    ListAssignments(oneshot::Sender<Vec<AssignmentView>>),
    CreateAssignment {
        space_slug: String,
        title: String,
        prompt: String,
        strict_verdict_gate: bool,
        done_when: Vec<DoneWhenCheck>,
        reply: oneshot::Sender<Result<AssignmentView, String>>,
    },
    SetAssignmentStatus {
        assignment_id: String,
        status: AssignmentStatus,
        reply: oneshot::Sender<Result<AssignmentView, String>>,
    },
    SubmitDeliverable {
        assignment_id: String,
        deliverable_text: String,
        verifier_override_output: Option<String>,
        reply: oneshot::Sender<Result<SubmitDeliverableResult, String>>,
    },
    ClaimVerdict {
        assignment_id: String,
        expected_revision: String,
        reply: oneshot::Sender<Result<AssignmentView, (u16, String)>>,
    },
    EnqueueInbox {
        origin: String,
        space_slug: String,
        assignment_id: String,
        kind: String,
        summary: String,
        reply: oneshot::Sender<InboxEvent>,
    },
    FlushCoalesceNow {
        reply: oneshot::Sender<CoalesceFlushReport>,
    },
    SetCoordinatorState {
        busy: Option<bool>,
        user_typing: Option<bool>,
        reply: oneshot::Sender<BunnyOverview>,
    },
    UserSteering {
        message: String,
        reply: oneshot::Sender<CoalesceFlushReport>,
    },
    ListOutbox {
        limit: usize,
        reply: oneshot::Sender<Vec<OutboxEvent>>,
    },
    AckOutbox {
        id: u64,
        reply: oneshot::Sender<bool>,
    },
    ListLedger {
        scope: Option<String>,
        reply: oneshot::Sender<LedgerOverview>,
    },
    AddLedgerEntry {
        operation_id: Option<String>,
        scope: String,
        kind: LedgerKind,
        content: String,
        reply: oneshot::Sender<LedgerView>,
    },
    TransitionLedger {
        id: String,
        status: LedgerStatus,
        superseded_by: Option<String>,
        reply: oneshot::Sender<Result<LedgerView, String>>,
    },
    RecordWorkflow {
        title: String,
        trigger_pattern: String,
        steps: Vec<String>,
        reply: oneshot::Sender<CandidateView>,
    },
    ListCandidates(oneshot::Sender<Vec<CandidateView>>),
    ActCandidate {
        slug: String,
        action: String, // "confirm" | "cooldown" | "dismiss"
        reply: oneshot::Sender<Result<CandidateView, String>>,
    },
    RunCompaction {
        input: CompactionInput,
        reply: oneshot::Sender<CompactedContext>,
    },
    GetCompactionStatus {
        used_tokens: usize,
        context_window: usize,
        reply: oneshot::Sender<CompactionStatus>,
    },
}

// ============================================================================
// Owned World State (100% Flat Vec Arenas, ZERO inner locks!)
// ============================================================================

pub struct BunnyWorld {
    workspace_root: PathBuf,
    disk: BunnyDisk,
    spaces: Arena<SpaceNode>,
    space_by_slug: HashMap<String, SlotId>,
    assignments: Arena<AssignmentNode>,
    assignment_by_id: HashMap<String, SlotId>,
    queued_assignments: VecDeque<SlotId>,
    ledger: Arena<LedgerNode>,
    ledger_by_id: HashMap<String, SlotId>,
    ledger_by_op: HashMap<String, SlotId>,
    candidates: Arena<SkillCandidateNode>,
    candidate_by_slug: HashMap<String, SlotId>,
    pending_inbox: VecDeque<InboxEvent>,
    outbox: VecDeque<OutboxEvent>,
    wakeup_timestamps_ms: VecDeque<i64>,
    seq: u64,
    wakeups_total: u64,
    l0_silent_count: u64,
    l1_count: u64,
    l2_count: u64,
    steering_preemptions: u64,
    coordinator_busy: bool,
    background_turn_inflight: bool,
    background_visible_output: bool,
    user_typing: bool,
    coalesce_ms: u64,
    sse_tx: broadcast::Sender<BunnySseEvent>,
}

impl BunnyWorld {
    pub fn new(
        workspace_root: PathBuf,
        coalesce_ms: u64,
        sse_tx: broadcast::Sender<BunnySseEvent>,
    ) -> Self {
        let disk = BunnyDisk::new(&workspace_root);
        let _ = disk.ensure_dirs();
        let mut world = Self {
            workspace_root,
            disk,
            spaces: Arena::with_capacity(16),
            space_by_slug: HashMap::new(),
            assignments: Arena::with_capacity(64),
            assignment_by_id: HashMap::new(),
            queued_assignments: VecDeque::with_capacity(32),
            ledger: Arena::with_capacity(64),
            ledger_by_id: HashMap::new(),
            ledger_by_op: HashMap::new(),
            candidates: Arena::with_capacity(16),
            candidate_by_slug: HashMap::new(),
            pending_inbox: VecDeque::with_capacity(64),
            outbox: VecDeque::with_capacity(128),
            wakeup_timestamps_ms: VecDeque::with_capacity(8),
            seq: 1,
            wakeups_total: 0,
            l0_silent_count: 0,
            l1_count: 0,
            l2_count: 0,
            steering_preemptions: 0,
            coordinator_busy: false,
            background_turn_inflight: false,
            background_visible_output: false,
            user_typing: false,
            coalesce_ms,
            sse_tx,
        };
        world.seed_default_space_if_empty();
        world
    }

    fn next_seq(&mut self) -> u64 {
        let s = self.seq;
        self.seq += 1;
        s
    }

    fn emit_sse(&self, event_type: &str, level: GateLevel, payload: serde_json::Value) {
        let _ = self.sse_tx.send(BunnySseEvent {
            event_type: event_type.to_string(),
            level,
            payload,
            timestamp_ms: now_ms(),
        });
    }

    fn seed_default_space_if_empty(&mut self) {
        if !self.spaces.is_empty() {
            return;
        }
        let slug = "xgbot-core".to_string();
        let existing_brief = self.disk.read_space_brief(&slug);
        let brief = existing_brief.unwrap_or_else(|| {
            let mut b = SpaceBrief::default();
            b.set(BriefSection::LatestProgress, "Tokio+Vec竞技场+Bunny持久化已就绪".into());
            b.set(
                BriefSection::NextSuggestion,
                "新建并行任务线并体验双步验收\n使用 /btw 支线提问避免污染主线".into(),
            );
            b.set(
                BriefSection::Conventions,
                "- 领域实体一律使用 Vec<Slot<T>> 代数槽位竞技场，禁用 Arc<Mutex<Node>> 链表\n- 所有对外交付报告遵循 <450 字倒金字塔与双步只读验收".into(),
            );
            b.set(
                BriefSection::Decided,
                "- 混合持久化：SQLite WAL FTS5 索引 + .xgbot/bunny/ Markdown 人类可读文件\n- 60% 软压缩 + 95% 硬线 + 256 KiB 工具结果水位线".into(),
            );
            b.set(
                BriefSection::Progress,
                "- 已完成 Tokio + Axum/Hyper 异步引擎迁移\n- 已内化 MiniMax Bunny 四大机制与 4 组形式化 BFS 证明".into(),
            );
            b.set(
                BriefSection::OpenQuestions,
                "- 是否对高风险发布任务默认开启严格 claim_verdict 强门控？".into(),
            );
            b.set(
                BriefSection::NextSteps,
                "- 执行全维度性能压测并推送 rust-refactoring 分支".into(),
            );
            b
        });
        let ts = now_ms();
        let rev = brief.revision();
        let node = SpaceNode {
            id: "space-xgbot-core".to_string(),
            slug: slug.clone(),
            title: "XGbot Rust Bunny 主工作线".to_string(),
            status: "active".to_string(),
            brief: brief.clone(),
            revision: rev.clone(),
            archive_count: 0,
            created_ms: ts,
            updated_ms: ts,
            assignments: IndexList::new(),
            ledger_items: IndexList::new(),
        };
        let slot = self.spaces.insert(node);
        self.space_by_slug.insert(slug.clone(), slot);
        let _ = self.disk.write_space(
            &SpaceMetaDisk {
                id: "space-xgbot-core".into(),
                slug,
                title: "XGbot Rust Bunny 主工作线".into(),
                revision: rev,
                status: "active".into(),
                updated_ms: ts,
                archive_count: 0,
            },
            &brief,
            None,
        );

        // Seed 70/30 Work-State Ledger entries idempotently
        self.add_ledger_entry(
            Some("seed-rule-vec-arena".into()),
            "global".into(),
            LedgerKind::Constraint,
            "使用 Vec<Slot<T>> 代数槽位竞技场组织领域状态，禁止野蛮 Arc<Mutex<Node>> 链表".into(),
        );
        self.add_ledger_entry(
            Some("seed-rule-veto-recall".into()),
            "space:xgbot-core".into(),
            LedgerKind::Correction,
            "历史检索命中提案时必须调用 conversation_read(around=3) 回查前后三轮原文，防止遗漏否决".into(),
        );
        self.add_ledger_entry(
            Some("seed-q-strict-gate".into()),
            "space:xgbot-core".into(),
            LedgerKind::OpenQuestion,
            "生产发布类任务是否需要默认强制启用 claim_verdict 强门控？".into(),
        );
    }

    fn active_slots_used(&self) -> usize {
        self.assignments
            .iter()
            .filter(|(_, a)| a.status.holds_active_slot())
            .count()
    }

    fn prune_wakeup_window(&mut self, now: i64) {
        while let Some(&ts) = self.wakeup_timestamps_ms.front() {
            if now.saturating_sub(ts) > WAKEUP_WINDOW_MS {
                self.wakeup_timestamps_ms.pop_front();
            } else {
                break;
            }
        }
    }

    fn overview(&mut self) -> BunnyOverview {
        let now = now_ms();
        self.prune_wakeup_window(now);
        let active_used = self.active_slots_used();
        let idle = self.pending_inbox.is_empty() && !self.coordinator_busy && active_used == 0;
        BunnyOverview {
            engine: "xgbot-rust-tokio-bunny-0.3".to_string(),
            arena_spaces_len: self.spaces.len(),
            arena_assignments_len: self.assignments.len(),
            arena_ledger_len: self.ledger.len(),
            arena_candidates_len: self.candidates.len(),
            active_slots_used: active_used,
            max_active_slots: MAX_ACTIVE_ASSIGNMENTS,
            queued_assignments: self.queued_assignments.len(),
            pending_coalesce_inbox: self.pending_inbox.len(),
            coalesce_window_ms: self.coalesce_ms,
            wakeups_total: self.wakeups_total,
            wakeups_in_60s: self.wakeup_timestamps_ms.len(),
            l0_silent_count: self.l0_silent_count,
            l1_count: self.l1_count,
            l2_count: self.l2_count,
            coordinator_busy: self.coordinator_busy,
            user_typing: self.user_typing,
            steering_preemptions: self.steering_preemptions,
            zero_token_idle: idle,
        }
    }

    fn space_view(&self, slot: SlotId, s: &SpaceNode) -> SpaceView {
        let md = s.brief.to_markdown();
        SpaceView {
            id: s.id.clone(),
            slot_id: slot.to_string(),
            slug: s.slug.clone(),
            title: s.title.clone(),
            status: s.status.clone(),
            revision: s.revision.clone(),
            brief: s.brief.clone(),
            char_len: md.chars().count(),
            brief_markdown: md,
            archive_count: s.archive_count,
            assignment_count: s.assignments.len,
            ledger_count: s.ledger_items.len,
            updated_ms: s.updated_ms,
        }
    }

    fn assignment_view(&self, slot: SlotId, a: &AssignmentNode) -> AssignmentView {
        AssignmentView {
            id: a.id.clone(),
            slot_id: slot.to_string(),
            purpose: a.purpose.clone(),
            space_slug: a.space_slug.clone(),
            title: a.title.clone(),
            status: a.status,
            strict_verdict_gate: a.strict_verdict_gate,
            rework_count: a.rework_count,
            injected_constraints: a.injected_constraints.clone(),
            last_step1: a.last_step1.clone(),
            last_verdict: a.last_verdict.clone(),
            first_para_digest: a.first_para_digest.clone(),
            token_savings_pct: a.token_savings_pct,
            created_ms: a.created_ms,
            updated_ms: a.updated_ms,
        }
    }

    fn ledger_view(&self, slot: SlotId, l: &LedgerNode) -> LedgerView {
        LedgerView {
            id: l.id.clone(),
            slot_id: slot.to_string(),
            operation_id: l.operation_id.clone(),
            scope: l.scope.clone(),
            kind: l.kind,
            status: l.status,
            content: l.content.clone(),
            superseded_by: l.superseded_by.clone(),
            created_ms: l.created_ms,
            updated_ms: l.updated_ms,
        }
    }

    fn candidate_view(c: &SkillCandidateNode) -> CandidateView {
        CandidateView {
            slug: c.slug.clone(),
            title: c.title.clone(),
            trigger_pattern: c.trigger_pattern.clone(),
            steps: c.steps.clone(),
            occurrences: c.occurrences,
            status: c.status,
            cooldown_until_ms: c.cooldown_until_ms,
            draft_path: c.draft_path.clone(),
            updated_ms: c.updated_ms,
        }
    }

    pub fn create_space(
        &mut self,
        title: String,
        slug_opt: Option<String>,
        conventions: Option<String>,
    ) -> Result<SpaceView, String> {
        let base_slug = normalize_slug(slug_opt.as_deref().unwrap_or(&title));
        if self.space_by_slug.contains_key(&base_slug) {
            return Err(format!("space `{base_slug}` already exists"));
        }
        let ts = now_ms();
        let n = self.next_seq();
        let mut brief = SpaceBrief::default();
        if let Some(conv) = conventions {
            if !conv.trim().is_empty() {
                brief.set(BriefSection::Conventions, conv);
            }
        }
        let rev = brief.revision();
        let node = SpaceNode {
            id: format!("space-{ts}-{n}"),
            slug: base_slug.clone(),
            title: title.clone(),
            status: "active".to_string(),
            brief: brief.clone(),
            revision: rev.clone(),
            archive_count: 0,
            created_ms: ts,
            updated_ms: ts,
            assignments: IndexList::new(),
            ledger_items: IndexList::new(),
        };
        let slot = self.spaces.insert(node);
        self.space_by_slug.insert(base_slug.clone(), slot);
        let s = self.spaces.get(slot).unwrap();
        let _ = self.disk.write_space(
            &SpaceMetaDisk {
                id: s.id.clone(),
                slug: s.slug.clone(),
                title: s.title.clone(),
                revision: rev,
                status: s.status.clone(),
                updated_ms: ts,
                archive_count: 0,
            },
            &brief,
            None,
        );
        let view = self.space_view(slot, s);
        self.emit_sse("space.created", GateLevel::L1Acknowledged, serde_json::to_value(&view).unwrap_or_default());
        Ok(view)
    }

    pub fn update_space_brief(
        &mut self,
        slug: &str,
        expected_revision: &str,
        section: Option<&str>,
        content: String,
    ) -> Result<SpaceView, (u16, String)> {
        let norm = normalize_slug(slug);
        let Some(&slot) = self.space_by_slug.get(&norm) else {
            return Err((404, format!("space `{norm}` not found")));
        };
        let ts = now_ms();
        let (meta_disk, brief_clone, archived_chunk, view) = {
            let s = self.spaces.get_mut(slot).ok_or((404, "stale space slot".into()))?;
            if !expected_revision.is_empty() && s.revision != expected_revision {
                return Err((
                    409,
                    format!(
                        "optimistic concurrency conflict: expected revision `{}`, current `{}`",
                        expected_revision, s.revision
                    ),
                ));
            }
            if let Some(sec_name) = section {
                let sec = BriefSection::from_heading_or_key(sec_name)
                    .ok_or((400, format!("unknown brief section `{sec_name}`")))?;
                s.brief.set(sec, content);
            } else {
                s.brief = SpaceBrief::from_markdown(&content);
            }
            let archived = s.brief.tidy_if_needed();
            if archived.is_some() {
                s.archive_count += 1;
            }
            s.revision = s.brief.revision();
            s.updated_ms = ts;
            let meta = SpaceMetaDisk {
                id: s.id.clone(),
                slug: s.slug.clone(),
                title: s.title.clone(),
                revision: s.revision.clone(),
                status: s.status.clone(),
                updated_ms: ts,
                archive_count: s.archive_count,
            };
            let bc = s.brief.clone();
            let v = SpaceView {
                id: s.id.clone(),
                slot_id: slot.to_string(),
                slug: s.slug.clone(),
                title: s.title.clone(),
                status: s.status.clone(),
                revision: s.revision.clone(),
                brief: s.brief.clone(),
                char_len: s.brief.char_len(),
                brief_markdown: s.brief.to_markdown(),
                archive_count: s.archive_count,
                assignment_count: s.assignments.len,
                ledger_count: s.ledger_items.len,
                updated_ms: s.updated_ms,
            };
            (meta, bc, archived, v)
        };
        let _ = self
            .disk
            .write_space(&meta_disk, &brief_clone, archived_chunk.as_deref());
        self.emit_sse("space.updated", GateLevel::L1Acknowledged, serde_json::to_value(&view).unwrap_or_default());
        Ok(view)
    }

    /// Builds the 500-token global + space constraint excerpt injected into every worker task.
    pub fn build_worker_constraint_excerpt(&self, space_slug: &str) -> String {
        let mut out = String::new();
        let mut used = 0usize;
        if let Some(&slot) = self.space_by_slug.get(&normalize_slug(space_slug)) {
            if let Some(sp) = self.spaces.get(slot) {
                let conv = sp.brief.conventions.trim();
                if !conv.is_empty() {
                    let block = format!("[Space {} 约定]\n{conv}\n", sp.slug);
                    let t = estimate_tokens_fast(&block);
                    if used + t <= WORKER_CONSTRAINT_BUDGET_TOKENS {
                        out.push_str(&block);
                        used += t;
                    }
                }
            }
        }
        let target_scope = format!("space:{}", normalize_slug(space_slug));
        for (_, l) in self.ledger.iter() {
            if l.status == LedgerStatus::Active
                && l.kind.is_rule()
                && (l.scope == "global" || l.scope == target_scope)
            {
                let line = format!("- [{:?}] {}\n", l.kind, l.content);
                let t = estimate_tokens_fast(&line);
                if used + t > WORKER_CONSTRAINT_BUDGET_TOKENS {
                    break;
                }
                out.push_str(&line);
                used += t;
            }
        }
        out
    }

    pub fn create_assignment(
        &mut self,
        space_slug: String,
        title: String,
        prompt: String,
        strict_verdict_gate: bool,
        done_when: Vec<DoneWhenCheck>,
    ) -> Result<AssignmentView, String> {
        let norm_slug = normalize_slug(&space_slug);
        let space_slot = self.space_by_slug.get(&norm_slug).copied();
        let injected = self.build_worker_constraint_excerpt(&norm_slug);
        let active_used = self.active_slots_used();
        let status = if active_used < MAX_ACTIVE_ASSIGNMENTS {
            AssignmentStatus::Running
        } else {
            AssignmentStatus::Queued
        };
        let ts = now_ms();
        let n = self.next_seq();
        let id = format!("asgn-{ts}-{n}");
        let purpose = format!("bunny-assignment:coord-{norm_slug}");
        let node = AssignmentNode {
            id: id.clone(),
            purpose,
            space_slot,
            space_slug: norm_slug,
            title,
            prompt,
            injected_constraints: injected,
            status,
            strict_verdict_gate,
            rework_count: 0,
            done_when,
            last_step1: None,
            last_verdict: None,
            delivery_digest: String::new(),
            full_report: String::new(),
            first_para_digest: String::new(),
            token_savings_pct: 0.0,
            created_ms: ts,
            updated_ms: ts,
            link: LinkNode::default(),
        };
        let slot = self.assignments.insert(node);
        self.assignment_by_id.insert(id, slot);
        if let Some(sp_slot) = space_slot {
            // Link into Space's intrusive assignment IndexList (0 heap allocs!)
            if let Some(sp) = self.spaces.get_mut(sp_slot) {
                let mut list = sp.assignments;
                list.push_back(&mut self.assignments, slot);
                sp.assignments = list;
            }
        }
        if status == AssignmentStatus::Queued {
            self.queued_assignments.push_back(slot);
        }
        let view = self.assignment_view(slot, self.assignments.get(slot).unwrap());
        self.emit_sse("assignment.created", GateLevel::L1Acknowledged, serde_json::to_value(&view).unwrap_or_default());
        Ok(view)
    }

    fn promote_queued_assignments(&mut self) {
        while self.active_slots_used() < MAX_ACTIVE_ASSIGNMENTS {
            let Some(slot) = self.queued_assignments.pop_front() else {
                break;
            };
            if let Some(a) = self.assignments.get_mut(slot) {
                if a.status == AssignmentStatus::Queued {
                    a.status = AssignmentStatus::Running;
                    a.updated_ms = now_ms();
                }
            }
        }
    }

    pub fn set_assignment_status(
        &mut self,
        assignment_id: &str,
        status: AssignmentStatus,
    ) -> Result<AssignmentView, String> {
        let Some(&slot) = self.assignment_by_id.get(assignment_id) else {
            return Err(format!("assignment `{assignment_id}` not found"));
        };
        let mut released_slot = false;
        if let Some(a) = self.assignments.get_mut(slot) {
            if a.status.holds_active_slot() && !status.holds_active_slot() {
                released_slot = true;
            }
            a.status = status;
            a.updated_ms = now_ms();
        }
        if released_slot {
            self.promote_queued_assignments();
        }
        let view = self.assignment_view(slot, self.assignments.get(slot).unwrap());
        self.emit_sse("assignment.status", GateLevel::L0Silent, serde_json::to_value(&view).unwrap_or_default());
        Ok(view)
    }

    pub fn submit_deliverable(
        &mut self,
        assignment_id: &str,
        deliverable_text: String,
        verifier_override_output: Option<String>,
    ) -> Result<SubmitDeliverableResult, String> {
        let Some(&slot) = self.assignment_by_id.get(assignment_id) else {
            return Err(format!("assignment `{assignment_id}` not found"));
        };
        let (checks, title, space_slug, strict_gate, prev_rework) = {
            let a = self.assignments.get(slot).ok_or("stale assignment")?;
            (
                a.done_when.clone(),
                a.title.clone(),
                a.space_slug.clone(),
                a.strict_verdict_gate,
                a.rework_count,
            )
        };

        // Step 1: Zero-token deterministic machine checks
        let step1 = run_step1_machine_checks(&self.workspace_root, &checks, &deliverable_text);

        // Step 2: Read-Only Verifier (backwards fenced-JSON parser defeating prompt injection!)
        let digest = &sha256_hex(deliverable_text.as_bytes())[..12];
        let verdict = if let Some(raw_v) = verifier_override_output {
            crate::bunny::acceptance::parse_verdict_backwards(&raw_v, digest)
                .unwrap_or_else(|| run_deterministic_verifier(&step1, &deliverable_text))
        } else {
            run_deterministic_verifier(&step1, &deliverable_text)
        };

        let (full_toks, inj_toks, savings_pct) = measure_first_paragraph_savings(&deliverable_text);
        let first_para = first_paragraph_slice(&deliverable_text, FIRST_PARAGRAPH_MAX_TOKENS).to_string();

        let ts = now_ms();
        let (action, gate_level, report_preview) = match verdict.decision {
            VerdictDecision::Pass => {
                if strict_gate {
                    if let Some(a) = self.assignments.get_mut(slot) {
                        a.status = AssignmentStatus::AwaitingClaim;
                        a.last_step1 = Some(step1.clone());
                        a.last_verdict = Some(verdict.clone());
                        a.full_report = deliverable_text;
                        a.first_para_digest = first_para.clone();
                        a.token_savings_pct = savings_pct;
                        a.updated_ms = ts;
                    }
                    self.promote_queued_assignments();
                    let preview = format!(
                        "只读验收通过（revision={}），等待严格门控 claim_verdict 确认关闭。",
                        verdict.revision
                    );
                    self.push_outbox(
                        GateLevel::L1Acknowledged,
                        "verdict_ready",
                        &space_slug,
                        assignment_id,
                        &format!("待签收验收：{title}"),
                        &preview,
                        "delta",
                        1,
                    );
                    ("awaiting_claim".to_string(), GateLevel::L1Acknowledged, preview)
                } else {
                    if let Some(a) = self.assignments.get_mut(slot) {
                        a.status = AssignmentStatus::Completed;
                        a.last_step1 = Some(step1.clone());
                        a.last_verdict = Some(verdict.clone());
                        a.full_report = deliverable_text;
                        a.first_para_digest = first_para.clone();
                        a.token_savings_pct = savings_pct;
                        a.updated_ms = ts;
                    }
                    self.promote_queued_assignments();
                    let pyramid = format_l2_pyramid_report(
                        &format!("验收通过 · {title}"),
                        &first_para,
                        &[
                            format!("Step-1 机检通过（级别 {:?}）", step1.tier),
                            format!("首段注入节省 {:.1}% Token（{inj_toks}/{full_toks}）", savings_pct),
                        ],
                        "查看完整交付或继续推进下一阶段",
                    );
                    self.push_outbox(
                        GateLevel::L2Interrupt,
                        "deliverable_accepted",
                        &space_slug,
                        assignment_id,
                        &format!("交付完成：{title}"),
                        &pyramid,
                        "full",
                        1,
                    );
                    ("accepted_l2".to_string(), GateLevel::L2Interrupt, pyramid)
                }
            }
            VerdictDecision::Fail => {
                let next_rework = prev_rework.saturating_add(1);
                if next_rework <= MAX_SILENT_REWORK_ROUNDS {
                    if let Some(a) = self.assignments.get_mut(slot) {
                        a.status = AssignmentStatus::Running;
                        a.rework_count = next_rework;
                        a.last_step1 = Some(step1.clone());
                        a.last_verdict = Some(verdict.clone());
                        a.updated_ms = ts;
                    }
                    self.l0_silent_count += 1;
                    let msg = format!(
                        "L0 静默复工（第 {next_rework}/{MAX_SILENT_REWORK_ROUNDS} 轮）：{}",
                        verdict.reason
                    );
                    self.emit_sse(
                        "acceptance.rework_l0",
                        GateLevel::L0Silent,
                        serde_json::json!({ "assignment_id": assignment_id, "rework_count": next_rework, "reason": verdict.reason }),
                    );
                    ("silent_rework_l0".to_string(), GateLevel::L0Silent, msg)
                } else {
                    if let Some(a) = self.assignments.get_mut(slot) {
                        a.status = AssignmentStatus::WaitingAnswer;
                        a.rework_count = next_rework;
                        a.last_step1 = Some(step1.clone());
                        a.last_verdict = Some(verdict.clone());
                        a.updated_ms = ts;
                    }
                    self.promote_queued_assignments();
                    let pyramid = format_l2_pyramid_report(
                        &format!("需人工裁决 · {title}"),
                        &format!("连续复工 {} 轮仍未通过验收：{}", MAX_SILENT_REWORK_ROUNDS, verdict.reason),
                        &verdict.missing,
                        "请补充约束或直接接管修改",
                    );
                    self.push_outbox(
                        GateLevel::L2Interrupt,
                        "acceptance_escalated",
                        &space_slug,
                        assignment_id,
                        &format!("验收升级交人：{title}"),
                        &pyramid,
                        "delta",
                        1,
                    );
                    ("escalated_l2".to_string(), GateLevel::L2Interrupt, pyramid)
                }
            }
            VerdictDecision::NeedsHuman => {
                if let Some(a) = self.assignments.get_mut(slot) {
                    a.status = AssignmentStatus::WaitingApproval;
                    a.last_step1 = Some(step1.clone());
                    a.last_verdict = Some(verdict.clone());
                    a.updated_ms = ts;
                }
                self.promote_queued_assignments();
                let pyramid = format_l2_pyramid_report(
                    &format!("决策分叉 · {title}"),
                    &verdict.reason,
                    &verdict.missing,
                    "请确认处理方向",
                );
                self.push_outbox(
                    GateLevel::L2Interrupt,
                    "needs_human",
                    &space_slug,
                    assignment_id,
                    &format!("需要确认：{title}"),
                    &pyramid,
                    "delta",
                    1,
                );
                ("escalated_l2".to_string(), GateLevel::L2Interrupt, pyramid)
            }
        };

        let assignment = self.assignment_view(slot, self.assignments.get(slot).unwrap());
        Ok(SubmitDeliverableResult {
            assignment,
            step1,
            verdict,
            gate_level,
            action,
            report_preview,
            full_report_tokens: full_toks,
            injected_tokens: inj_toks,
            token_savings_pct: savings_pct,
        })
    }

    /// Strict two-step verdict gate close: ONLY succeeds if `verdict == PASS` AND `expected_revision` matches!
    pub fn claim_verdict(
        &mut self,
        assignment_id: &str,
        expected_revision: &str,
    ) -> Result<AssignmentView, (u16, String)> {
        let Some(&slot) = self.assignment_by_id.get(assignment_id) else {
            return Err((404, format!("assignment `{assignment_id}` not found")));
        };
        let (title, space_slug, first_para) = {
            let a = self.assignments.get_mut(slot).ok_or((404, "stale slot".into()))?;
            let Some(v) = &a.last_verdict else {
                return Err((409, "no verifier verdict present".into()));
            };
            if v.decision != VerdictDecision::Pass {
                return Err((409, "cannot claim non-PASS verdict".into()));
            }
            if v.revision != expected_revision {
                return Err((
                    409,
                    format!(
                        "verdict revision mismatch: expected `{}`, stored `{}`",
                        expected_revision, v.revision
                    ),
                ));
            }
            a.status = AssignmentStatus::Completed;
            a.updated_ms = now_ms();
            (a.title.clone(), a.space_slug.clone(), a.first_para_digest.clone())
        };
        self.promote_queued_assignments();
        let pyramid = format_l2_pyramid_report(
            &format!("严格验收签收 · {title}"),
            &first_para,
            &[format!("已通过 claim_verdict revision={expected_revision}")],
            "任务已归档关闭",
        );
        self.push_outbox(
            GateLevel::L2Interrupt,
            "verdict_claimed",
            &space_slug,
            assignment_id,
            &format!("已签收：{title}"),
            &pyramid,
            "full",
            1,
        );
        Ok(self.assignment_view(slot, self.assignments.get(slot).unwrap()))
    }

    pub fn enqueue_inbox(
        &mut self,
        origin: String,
        space_slug: String,
        assignment_id: String,
        kind: String,
        summary: String,
    ) -> InboxEvent {
        let id = self.next_seq();
        let ts = now_ms();
        let digest = sha256_hex(summary.as_bytes())[..12].to_string();
        let delivery_mode = if let Some(&slot) = self.assignment_by_id.get(&assignment_id) {
            if let Some(a) = self.assignments.get_mut(slot) {
                if a.delivery_digest.is_empty() {
                    a.delivery_digest = digest;
                    "full".to_string()
                } else {
                    a.delivery_digest = digest;
                    "delta".to_string()
                }
            } else {
                "full".to_string()
            }
        } else {
            "full".to_string()
        };

        let ev = InboxEvent {
            id,
            origin,
            space_slug,
            assignment_id,
            kind,
            summary,
            delivery_mode,
            created_ms: ts,
        };
        self.pending_inbox.push_back(ev.clone());
        ev
    }

    /// Flushes coalesced inbox reports into a single wakeup, honoring busy-coordinator non-interruption,
    /// user-typing deferral, and the 3-wakeups-per-60s sliding-window rate cap!
    pub fn flush_coalesced(&mut self, from_user_steering: bool) -> CoalesceFlushReport {
        if self.pending_inbox.is_empty() {
            return CoalesceFlushReport {
                merged_events: 0,
                wakeups_triggered: 0,
                rate_limited: false,
                deferred_reason: None,
                outbox_event: None,
            };
        }
        if !from_user_steering {
            if self.coordinator_busy {
                return CoalesceFlushReport {
                    merged_events: 0,
                    wakeups_triggered: 0,
                    rate_limited: false,
                    deferred_reason: Some("coordinator_busy".into()),
                    outbox_event: None,
                };
            }
            if self.user_typing {
                return CoalesceFlushReport {
                    merged_events: 0,
                    wakeups_triggered: 0,
                    rate_limited: false,
                    deferred_reason: Some("user_typing_deferred".into()),
                    outbox_event: None,
                };
            }
        }

        let now = now_ms();
        self.prune_wakeup_window(now);
        if !from_user_steering && self.wakeup_timestamps_ms.len() >= MAX_WAKEUPS_PER_WINDOW {
            return CoalesceFlushReport {
                merged_events: 0,
                wakeups_triggered: 0,
                rate_limited: true,
                deferred_reason: Some("wakeup_rate_cap_3_per_60s".into()),
                outbox_event: None,
            };
        }

        let count = self.pending_inbox.len();
        let mut lines = Vec::with_capacity(count);
        let mut has_interrupt = false;
        let mut space_slug = "xgbot-core".to_string();
        let mut last_asgn = String::new();
        let mut mode = "delta".to_string();

        while let Some(ev) = self.pending_inbox.pop_front() {
            if ev.kind == "approval_needed" {
                has_interrupt = true;
            }
            if ev.delivery_mode == "full" {
                mode = "full".to_string();
            }
            if !ev.space_slug.is_empty() {
                space_slug = ev.space_slug;
            }
            if !ev.assignment_id.is_empty() {
                last_asgn = ev.assignment_id;
            }
            lines.push(format!("- [{}|{}] {}", ev.origin, ev.delivery_mode, ev.summary));
        }

        self.wakeups_total += 1;
        self.wakeup_timestamps_ms.push_back(now);

        let level = if has_interrupt {
            GateLevel::L2Interrupt
        } else {
            GateLevel::L1Acknowledged
        };
        let title = if count > 1 {
            format!("批量合并回报（{count} 条事件合并为 1 轮唤醒）")
        } else {
            "任务状态同步".to_string()
        };
        let body = lines.join("\n");
        let out = self.push_outbox(
            level,
            "coalesced_brief",
            &space_slug,
            &last_asgn,
            &title,
            &body,
            &mode,
            count,
        );
        CoalesceFlushReport {
            merged_events: count,
            wakeups_triggered: 1,
            rate_limited: false,
            deferred_reason: None,
            outbox_event: Some(out),
        }
    }

    pub fn handle_user_steering(&mut self, message: &str) -> CoalesceFlushReport {
        if self.background_turn_inflight && !self.background_visible_output {
            self.background_turn_inflight = false;
            self.steering_preemptions += 1;
        }
        self.user_typing = false;
        self.enqueue_inbox(
            "user".into(),
            "xgbot-core".into(),
            String::new(),
            "user_steering".into(),
            format!("用户抢占转向：{message}"),
        );
        self.flush_coalesced(true)
    }

    #[allow(clippy::too_many_arguments)]
    fn push_outbox(
        &mut self,
        level: GateLevel,
        kind: &str,
        space_slug: &str,
        assignment_id: &str,
        title: &str,
        body: &str,
        delivery_mode: &str,
        coalesced_count: usize,
    ) -> OutboxEvent {
        match level {
            GateLevel::L0Silent => self.l0_silent_count += 1,
            GateLevel::L1Acknowledged => self.l1_count += 1,
            GateLevel::L2Interrupt => self.l2_count += 1,
        }
        let ev = OutboxEvent {
            id: self.next_seq(),
            level,
            kind: kind.to_string(),
            space_slug: space_slug.to_string(),
            assignment_id: assignment_id.to_string(),
            title: title.to_string(),
            body: body.to_string(),
            delivery_mode: delivery_mode.to_string(),
            coalesced_count,
            created_ms: now_ms(),
            acknowledged: false,
        };
        if self.outbox.len() >= 200 {
            self.outbox.pop_front();
        }
        self.outbox.push_back(ev.clone());
        self.emit_sse("outbox.push", level, serde_json::to_value(&ev).unwrap_or_default());
        ev
    }

    pub fn add_ledger_entry(
        &mut self,
        operation_id: Option<String>,
        scope: String,
        kind: LedgerKind,
        content: String,
    ) -> LedgerView {
        let op_id = operation_id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("op-{}", sha256_hex(format!("{scope}:{kind:?}:{content}").as_bytes())[..12].to_string()));
        if let Some(&existing_slot) = self.ledger_by_op.get(&op_id) {
            if let Some(existing) = self.ledger.get(existing_slot) {
                return self.ledger_view(existing_slot, existing);
            }
        }
        let ts = now_ms();
        let n = self.next_seq();
        let id = format!("ldg-{ts}-{n}");
        let space_slot = scope
            .strip_prefix("space:")
            .and_then(|s| self.space_by_slug.get(&normalize_slug(s)).copied());
        let node = LedgerNode {
            id: id.clone(),
            operation_id: op_id.clone(),
            scope,
            space_slot,
            kind,
            status: LedgerStatus::Active,
            content,
            superseded_by: None,
            created_ms: ts,
            updated_ms: ts,
            link: LinkNode::default(),
        };
        let slot = self.ledger.insert(node);
        self.ledger_by_id.insert(id, slot);
        self.ledger_by_op.insert(op_id, slot);
        if let Some(sp_slot) = space_slot {
            if let Some(sp) = self.spaces.get_mut(sp_slot) {
                let mut list = sp.ledger_items;
                list.push_back(&mut self.ledger, slot);
                sp.ledger_items = list;
            }
        }
        let view = self.ledger_view(slot, self.ledger.get(slot).unwrap());
        self.emit_sse("ledger.added", GateLevel::L0Silent, serde_json::to_value(&view).unwrap_or_default());
        view
    }

    pub fn transition_ledger(
        &mut self,
        id: &str,
        status: LedgerStatus,
        superseded_by: Option<String>,
    ) -> Result<LedgerView, String> {
        let Some(&slot) = self.ledger_by_id.get(id) else {
            return Err(format!("ledger entry `{id}` not found"));
        };
        if let Some(l) = self.ledger.get_mut(slot) {
            l.status = status;
            if superseded_by.is_some() {
                l.superseded_by = superseded_by;
            }
            l.updated_ms = now_ms();
        }
        Ok(self.ledger_view(slot, self.ledger.get(slot).unwrap()))
    }

    pub fn list_ledger(&self, scope_filter: Option<&str>) -> LedgerOverview {
        let mut entries = Vec::new();
        let mut active_rules = 0usize;
        let mut active_questions = 0usize;
        for (slot, l) in self.ledger.iter() {
            if let Some(sf) = scope_filter {
                if !sf.is_empty() && l.scope != sf && l.scope != "global" {
                    continue;
                }
            }
            if l.status == LedgerStatus::Active {
                if l.kind.is_rule() {
                    active_rules += 1;
                } else {
                    active_questions += 1;
                }
            }
            entries.push(self.ledger_view(slot, l));
        }
        entries.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms));
        let space_hint = scope_filter
            .and_then(|s| s.strip_prefix("space:"))
            .unwrap_or("xgbot-core");
        LedgerOverview {
            rules_budget_pct: 70,
            questions_budget_pct: 30,
            active_rules_count: active_rules,
            active_questions_count: active_questions,
            worker_constraint_excerpt: self.build_worker_constraint_excerpt(space_hint),
            entries,
        }
    }

    /// Tracks repeated workflows; once `occurrences >= 3` (>2×), generates `.xgbot/bunny/skills/candidates/<slug>.md`
    /// and piggybacks an L1 candidate proposal unless in cooldown or permanently dismissed!
    pub fn record_workflow(
        &mut self,
        title: String,
        trigger_pattern: String,
        steps: Vec<String>,
    ) -> CandidateView {
        let slug = normalize_slug(&title);
        let sig = sha256_hex(format!("{slug}:{}", trigger_pattern.trim().to_ascii_lowercase()).as_bytes())[..16].to_string();
        let ts = now_ms();
        let slot = if let Some(&existing) = self.candidate_by_slug.get(&slug) {
            if let Some(c) = self.candidates.get_mut(existing) {
                c.occurrences += 1;
                c.updated_ms = ts;
                if !steps.is_empty() {
                    c.steps = steps.clone();
                }
            }
            existing
        } else {
            let node = SkillCandidateNode {
                slug: slug.clone(),
                title: title.clone(),
                signature: sig,
                trigger_pattern: trigger_pattern.clone(),
                steps: if steps.is_empty() {
                    vec!["分析上下文与约束".into(), "执行核心步骤并运行检验".into()]
                } else {
                    steps.clone()
                },
                occurrences: 1,
                status: CandidateStatus::Tracking,
                cooldown_until_ms: 0,
                draft_path: String::new(),
                updated_ms: ts,
            };
            let s = self.candidates.insert(node);
            self.candidate_by_slug.insert(slug.clone(), s);
            s
        };

        let should_propose = {
            let c = self.candidates.get(slot).unwrap();
            c.occurrences >= 3
                && c.status != CandidateStatus::Dismissed
                && c.status != CandidateStatus::Confirmed
                && ts >= c.cooldown_until_ms
        };

        if should_propose {
            let (t, trig, st, occ) = {
                let c = self.candidates.get(slot).unwrap();
                (c.title.clone(), c.trigger_pattern.clone(), c.steps.clone(), c.occurrences)
            };
            let draft_path = self
                .disk
                .write_skill_candidate_draft(&slug, &t, &trig, &st, occ)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            if let Some(c) = self.candidates.get_mut(slot) {
                c.status = CandidateStatus::Proposed;
                c.draft_path = draft_path.clone();
            }
            self.push_outbox(
                GateLevel::L1Acknowledged,
                "skill_candidate",
                "xgbot-core",
                "",
                &format!("发现重复工作流（已出现 {occ} 次）：{t}"),
                &format!(
                    "已自动生成 SKILL.md 草案 `{draft_path}`。你可以选择：确认沉淀为常驻技能 / 冷静期 7 天 / 永久忽略。"
                ),
                "delta",
                1,
            );
        }

        Self::candidate_view(self.candidates.get(slot).unwrap())
    }

    pub fn act_candidate(&mut self, slug: &str, action: &str) -> Result<CandidateView, String> {
        let norm = normalize_slug(slug);
        let Some(&slot) = self.candidate_by_slug.get(&norm) else {
            return Err(format!("candidate `{norm}` not found"));
        };
        let ts = now_ms();
        if let Some(c) = self.candidates.get_mut(slot) {
            match action {
                "confirm" => c.status = CandidateStatus::Confirmed,
                "cooldown" => {
                    c.status = CandidateStatus::Cooldown;
                    c.cooldown_until_ms = ts + CANDIDATE_COOLDOWN_MS;
                }
                "dismiss" => c.status = CandidateStatus::Dismissed,
                other => return Err(format!("unknown candidate action `{other}`")),
            }
            c.updated_ms = ts;
        }
        Ok(Self::candidate_view(self.candidates.get(slot).unwrap()))
    }
}

// ============================================================================
// Tokio Actor Loop + Clone-able BunnyHandle
// ============================================================================

#[derive(Clone)]
pub struct BunnyHandle {
    cmd_tx: mpsc::Sender<BunnyCmd>,
    sse_tx: broadcast::Sender<BunnySseEvent>,
}

impl BunnyHandle {
    pub fn spawn(workspace_root: PathBuf, coalesce_ms: u64) -> Self {
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<BunnyCmd>(128);
        let (sse_tx, _) = broadcast::channel::<BunnySseEvent>(64);
        let sse_tx_actor = sse_tx.clone();

        tokio::spawn(async move {
            let mut world = BunnyWorld::new(workspace_root, coalesce_ms, sse_tx_actor);
            let mut timer_armed = false;
            let sleep = tokio::time::sleep(Duration::from_secs(3600));
            tokio::pin!(sleep);

            loop {
                tokio::select! {
                    biased;
                    maybe_cmd = cmd_rx.recv() => {
                        let Some(cmd) = maybe_cmd else {
                            break;
                        };
                        let had_inbox = !world.pending_inbox.is_empty();
                        handle_cmd(&mut world, cmd);
                        let has_inbox = !world.pending_inbox.is_empty();
                        if !had_inbox && has_inbox {
                            sleep.as_mut().reset(tokio::time::Instant::now() + Duration::from_millis(world.coalesce_ms.max(10)));
                            timer_armed = true;
                        } else if !has_inbox {
                            timer_armed = false;
                        }
                    }
                    _ = &mut sleep, if timer_armed => {
                        timer_armed = false;
                        let report = world.flush_coalesced(false);
                        if !world.pending_inbox.is_empty() && report.deferred_reason.is_some() {
                            // Backoff slightly if deferred due to busy/typing/rate-cap
                            sleep.as_mut().reset(tokio::time::Instant::now() + Duration::from_millis(world.coalesce_ms.max(250)));
                            timer_armed = true;
                        }
                    }
                }
            }
        });

        Self { cmd_tx, sse_tx }
    }

    pub fn subscribe_sse(&self) -> broadcast::Receiver<BunnySseEvent> {
        self.sse_tx.subscribe()
    }

    pub async fn overview(&self) -> Result<BunnyOverview, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx.send(BunnyCmd::GetOverview(tx)).await.map_err(|_| "actor closed".to_string())?;
        rx.await.map_err(|_| "actor dropped".to_string())
    }

    pub async fn list_spaces(&self) -> Result<Vec<SpaceView>, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx.send(BunnyCmd::ListSpaces(tx)).await.map_err(|_| "actor closed".to_string())?;
        rx.await.map_err(|_| "actor dropped".to_string())
    }

    pub async fn create_space(
        &self,
        title: String,
        slug: Option<String>,
        conventions: Option<String>,
    ) -> Result<SpaceView, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(BunnyCmd::CreateSpace { title, slug, conventions, reply: tx })
            .await
            .map_err(|_| "actor closed".to_string())?;
        rx.await.map_err(|_| "actor dropped".to_string())?
    }

    pub async fn update_space_brief(
        &self,
        slug: String,
        expected_revision: String,
        section: Option<String>,
        content: String,
    ) -> Result<SpaceView, (u16, String)> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(BunnyCmd::UpdateSpaceBrief {
                slug,
                expected_revision,
                section,
                content,
                reply: tx,
            })
            .await
            .map_err(|_| (500, "actor closed".to_string()))?;
        rx.await.map_err(|_| (500, "actor dropped".to_string()))?
    }

    pub async fn list_assignments(&self) -> Result<Vec<AssignmentView>, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx.send(BunnyCmd::ListAssignments(tx)).await.map_err(|_| "actor closed".to_string())?;
        rx.await.map_err(|_| "actor dropped".to_string())
    }

    pub async fn create_assignment(
        &self,
        space_slug: String,
        title: String,
        prompt: String,
        strict_verdict_gate: bool,
        done_when: Vec<DoneWhenCheck>,
    ) -> Result<AssignmentView, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(BunnyCmd::CreateAssignment {
                space_slug,
                title,
                prompt,
                strict_verdict_gate,
                done_when,
                reply: tx,
            })
            .await
            .map_err(|_| "actor closed".to_string())?;
        rx.await.map_err(|_| "actor dropped".to_string())?
    }

    pub async fn set_assignment_status(
        &self,
        assignment_id: String,
        status: AssignmentStatus,
    ) -> Result<AssignmentView, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(BunnyCmd::SetAssignmentStatus { assignment_id, status, reply: tx })
            .await
            .map_err(|_| "actor closed".to_string())?;
        rx.await.map_err(|_| "actor dropped".to_string())?
    }

    pub async fn submit_deliverable(
        &self,
        assignment_id: String,
        deliverable_text: String,
        verifier_override_output: Option<String>,
    ) -> Result<SubmitDeliverableResult, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(BunnyCmd::SubmitDeliverable {
                assignment_id,
                deliverable_text,
                verifier_override_output,
                reply: tx,
            })
            .await
            .map_err(|_| "actor closed".to_string())?;
        rx.await.map_err(|_| "actor dropped".to_string())?
    }

    pub async fn claim_verdict(
        &self,
        assignment_id: String,
        expected_revision: String,
    ) -> Result<AssignmentView, (u16, String)> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(BunnyCmd::ClaimVerdict { assignment_id, expected_revision, reply: tx })
            .await
            .map_err(|_| (500, "actor closed".to_string()))?;
        rx.await.map_err(|_| (500, "actor dropped".to_string()))?
    }

    pub async fn enqueue_inbox(
        &self,
        origin: String,
        space_slug: String,
        assignment_id: String,
        kind: String,
        summary: String,
    ) -> Result<InboxEvent, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(BunnyCmd::EnqueueInbox {
                origin,
                space_slug,
                assignment_id,
                kind,
                summary,
                reply: tx,
            })
            .await
            .map_err(|_| "actor closed".to_string())?;
        rx.await.map_err(|_| "actor dropped".to_string())
    }

    pub async fn flush_coalesce_now(&self) -> Result<CoalesceFlushReport, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx.send(BunnyCmd::FlushCoalesceNow { reply: tx }).await.map_err(|_| "actor closed".to_string())?;
        rx.await.map_err(|_| "actor dropped".to_string())
    }

    pub async fn set_coordinator_state(
        &self,
        busy: Option<bool>,
        user_typing: Option<bool>,
    ) -> Result<BunnyOverview, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(BunnyCmd::SetCoordinatorState { busy, user_typing, reply: tx })
            .await
            .map_err(|_| "actor closed".to_string())?;
        rx.await.map_err(|_| "actor dropped".to_string())
    }

    pub async fn user_steering(&self, message: String) -> Result<CoalesceFlushReport, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(BunnyCmd::UserSteering { message, reply: tx })
            .await
            .map_err(|_| "actor closed".to_string())?;
        rx.await.map_err(|_| "actor dropped".to_string())
    }

    pub async fn list_outbox(&self, limit: usize) -> Result<Vec<OutboxEvent>, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(BunnyCmd::ListOutbox { limit, reply: tx })
            .await
            .map_err(|_| "actor closed".to_string())?;
        rx.await.map_err(|_| "actor dropped".to_string())
    }

    pub async fn ack_outbox(&self, id: u64) -> Result<bool, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(BunnyCmd::AckOutbox { id, reply: tx })
            .await
            .map_err(|_| "actor closed".to_string())?;
        rx.await.map_err(|_| "actor dropped".to_string())
    }

    pub async fn list_ledger(&self, scope: Option<String>) -> Result<LedgerOverview, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(BunnyCmd::ListLedger { scope, reply: tx })
            .await
            .map_err(|_| "actor closed".to_string())?;
        rx.await.map_err(|_| "actor dropped".to_string())
    }

    pub async fn add_ledger_entry(
        &self,
        operation_id: Option<String>,
        scope: String,
        kind: LedgerKind,
        content: String,
    ) -> Result<LedgerView, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(BunnyCmd::AddLedgerEntry { operation_id, scope, kind, content, reply: tx })
            .await
            .map_err(|_| "actor closed".to_string())?;
        rx.await.map_err(|_| "actor dropped".to_string())
    }

    pub async fn transition_ledger(
        &self,
        id: String,
        status: LedgerStatus,
        superseded_by: Option<String>,
    ) -> Result<LedgerView, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(BunnyCmd::TransitionLedger { id, status, superseded_by, reply: tx })
            .await
            .map_err(|_| "actor closed".to_string())?;
        rx.await.map_err(|_| "actor dropped".to_string())?
    }

    pub async fn record_workflow(
        &self,
        title: String,
        trigger_pattern: String,
        steps: Vec<String>,
    ) -> Result<CandidateView, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(BunnyCmd::RecordWorkflow { title, trigger_pattern, steps, reply: tx })
            .await
            .map_err(|_| "actor closed".to_string())?;
        rx.await.map_err(|_| "actor dropped".to_string())
    }

    pub async fn list_candidates(&self) -> Result<Vec<CandidateView>, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx.send(BunnyCmd::ListCandidates(tx)).await.map_err(|_| "actor closed".to_string())?;
        rx.await.map_err(|_| "actor dropped".to_string())
    }

    pub async fn act_candidate(&self, slug: String, action: String) -> Result<CandidateView, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(BunnyCmd::ActCandidate { slug, action, reply: tx })
            .await
            .map_err(|_| "actor closed".to_string())?;
        rx.await.map_err(|_| "actor dropped".to_string())?
    }

    pub async fn run_compaction(&self, input: CompactionInput) -> Result<CompactedContext, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(BunnyCmd::RunCompaction { input, reply: tx })
            .await
            .map_err(|_| "actor closed".to_string())?;
        rx.await.map_err(|_| "actor dropped".to_string())
    }

    pub async fn compaction_status(
        &self,
        used_tokens: usize,
        context_window: usize,
    ) -> Result<CompactionStatus, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(BunnyCmd::GetCompactionStatus { used_tokens, context_window, reply: tx })
            .await
            .map_err(|_| "actor closed".to_string())?;
        rx.await.map_err(|_| "actor dropped".to_string())
    }
}

fn handle_cmd(world: &mut BunnyWorld, cmd: BunnyCmd) {
    match cmd {
        BunnyCmd::GetOverview(reply) => {
            let _ = reply.send(world.overview());
        }
        BunnyCmd::ListSpaces(reply) => {
            let mut list: Vec<SpaceView> = world
                .spaces
                .iter()
                .map(|(slot, s)| world.space_view(slot, s))
                .collect();
            list.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms));
            let _ = reply.send(list);
        }
        BunnyCmd::CreateSpace { title, slug, conventions, reply } => {
            let _ = reply.send(world.create_space(title, slug, conventions));
        }
        BunnyCmd::UpdateSpaceBrief { slug, expected_revision, section, content, reply } => {
            let _ = reply.send(world.update_space_brief(&slug, &expected_revision, section.as_deref(), content));
        }
        BunnyCmd::ListAssignments(reply) => {
            let mut list: Vec<AssignmentView> = world
                .assignments
                .iter()
                .map(|(slot, a)| world.assignment_view(slot, a))
                .collect();
            list.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms));
            let _ = reply.send(list);
        }
        BunnyCmd::CreateAssignment {
            space_slug,
            title,
            prompt,
            strict_verdict_gate,
            done_when,
            reply,
        } => {
            let _ = reply.send(world.create_assignment(
                space_slug,
                title,
                prompt,
                strict_verdict_gate,
                done_when,
            ));
        }
        BunnyCmd::SetAssignmentStatus { assignment_id, status, reply } => {
            let _ = reply.send(world.set_assignment_status(&assignment_id, status));
        }
        BunnyCmd::SubmitDeliverable {
            assignment_id,
            deliverable_text,
            verifier_override_output,
            reply,
        } => {
            let _ = reply.send(world.submit_deliverable(
                &assignment_id,
                deliverable_text,
                verifier_override_output,
            ));
        }
        BunnyCmd::ClaimVerdict { assignment_id, expected_revision, reply } => {
            let _ = reply.send(world.claim_verdict(&assignment_id, &expected_revision));
        }
        BunnyCmd::EnqueueInbox { origin, space_slug, assignment_id, kind, summary, reply } => {
            let _ = reply.send(world.enqueue_inbox(origin, space_slug, assignment_id, kind, summary));
        }
        BunnyCmd::FlushCoalesceNow { reply } => {
            let _ = reply.send(world.flush_coalesced(false));
        }
        BunnyCmd::SetCoordinatorState { busy, user_typing, reply } => {
            if let Some(b) = busy {
                world.coordinator_busy = b;
                world.background_turn_inflight = b;
            }
            if let Some(t) = user_typing {
                world.user_typing = t;
            }
            let _ = reply.send(world.overview());
        }
        BunnyCmd::UserSteering { message, reply } => {
            let _ = reply.send(world.handle_user_steering(&message));
        }
        BunnyCmd::ListOutbox { limit, reply } => {
            let cap = limit.clamp(1, 200);
            let list: Vec<OutboxEvent> = world.outbox.iter().rev().take(cap).cloned().collect();
            let _ = reply.send(list);
        }
        BunnyCmd::AckOutbox { id, reply } => {
            let mut found = false;
            for ev in world.outbox.iter_mut() {
                if ev.id == id {
                    ev.acknowledged = true;
                    found = true;
                    break;
                }
            }
            let _ = reply.send(found);
        }
        BunnyCmd::ListLedger { scope, reply } => {
            let _ = reply.send(world.list_ledger(scope.as_deref()));
        }
        BunnyCmd::AddLedgerEntry { operation_id, scope, kind, content, reply } => {
            let _ = reply.send(world.add_ledger_entry(operation_id, scope, kind, content));
        }
        BunnyCmd::TransitionLedger { id, status, superseded_by, reply } => {
            let _ = reply.send(world.transition_ledger(&id, status, superseded_by));
        }
        BunnyCmd::RecordWorkflow { title, trigger_pattern, steps, reply } => {
            let _ = reply.send(world.record_workflow(title, trigger_pattern, steps));
        }
        BunnyCmd::ListCandidates(reply) => {
            let mut list: Vec<CandidateView> = world
                .candidates
                .iter()
                .map(|(_, c)| BunnyWorld::candidate_view(c))
                .collect();
            list.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms));
            let _ = reply.send(list);
        }
        BunnyCmd::ActCandidate { slug, action, reply } => {
            let _ = reply.send(world.act_candidate(&slug, &action));
        }
        BunnyCmd::RunCompaction { input, reply } => {
            let _ = reply.send(evaluate_and_compact(&input));
        }
        BunnyCmd::GetCompactionStatus { used_tokens, context_window, reply } => {
            let th = crate::bunny::compaction::compute_thresholds(context_window, 16_000);
            let shares = crate::bunny::compaction::compute_shares(th.rebuild_budget);
            let level = if used_tokens >= th.hard_line {
                crate::bunny::compaction::CompactionLevel::HardEmergency
            } else if used_tokens >= th.soft_line {
                crate::bunny::compaction::CompactionLevel::SoftCompact
            } else {
                crate::bunny::compaction::CompactionLevel::Healthy
            };
            let util = (used_tokens as f64 / th.effective_window.max(1) as f64) * 100.0;
            let _ = reply.send(CompactionStatus {
                level,
                used_tokens,
                utilization_pct: util,
                thresholds: th,
                shares,
                oversized_tool_results: 0,
                saved_tokens: 0,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn actor_coalesces_dense_reports_and_enforces_admission_and_rework() {
        let tmp = std::env::temp_dir().join(format!("xgbot_bunny_test_{}", now_ms()));
        let handle = BunnyHandle::spawn(tmp.clone(), 40);
        let _ = handle.overview().await.unwrap();

        // 1. Coalescing: burst 5 worker reports -> merged into 1 single wakeup after 40ms!
        let mut sse_rx = handle.subscribe_sse();
        for i in 0..5 {
            handle
                .enqueue_inbox(
                    format!("worker-{i}"),
                    "xgbot-core".into(),
                    String::new(),
                    "worker_report".into(),
                    format!("subtask {i} finished"),
                )
                .await
                .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(90)).await;
        let ov = handle.overview().await.unwrap();
        assert_eq!(ov.wakeups_total, 1, "5 burst reports should coalesce into 1 wakeup!");
        assert_eq!(ov.pending_coalesce_inbox, 0);
        let sse = sse_rx.try_recv().expect("SSE outbox event should broadcast");
        assert_eq!(sse.event_type, "outbox.push");

        // 2. Admission cap (20 running, 21st queued, moving one to WaitingApproval frees slot!)
        let mut first_id = String::new();
        for i in 0..21 {
            let a = handle
                .create_assignment(
                    "xgbot-core".into(),
                    format!("Task #{i}"),
                    "run check".into(),
                    false,
                    vec![],
                )
                .await
                .unwrap();
            if i == 0 {
                first_id = a.id.clone();
            }
            if i < 20 {
                assert_eq!(a.status, AssignmentStatus::Running);
            } else {
                assert_eq!(a.status, AssignmentStatus::Queued);
            }
        }
        // WaitingApproval holds 0 active slots -> 21st auto-promotes!
        handle
            .set_assignment_status(first_id.clone(), AssignmentStatus::WaitingApproval)
            .await
            .unwrap();
        let ov2 = handle.overview().await.unwrap();
        assert_eq!(ov2.active_slots_used, 20);
        assert_eq!(ov2.queued_assignments, 0);

        // 3. L0 silent rework (TODO placeholder -> L0 silent bounce, clean report -> L2 accept!)
        let r_fail = handle
            .submit_deliverable(first_id.clone(), "这里还有 TODO 没写完".into(), None)
            .await
            .unwrap();
        assert_eq!(r_fail.gate_level, GateLevel::L0Silent);
        assert_eq!(r_fail.action, "silent_rework_l0");

        let r_pass = handle
            .submit_deliverable(
                first_id.clone(),
                "结论：完成全部架构优化并通过基准测试。\n\n详细数据：吞吐提升 4 倍，延迟降低 75%。".repeat(20),
                None,
            )
            .await
            .unwrap();
        assert_eq!(r_pass.gate_level, GateLevel::L2Interrupt);
        assert_eq!(r_pass.action, "accepted_l2");
        assert!(r_pass.token_savings_pct > 70.0);

        // 4. Repeated workflow (>2x) generates SKILL.md candidate draft on disk
        for _ in 0..3 {
            let _ = handle
                .record_workflow(
                    "每日构建压测".into(),
                    "daily benchmark".into(),
                    vec!["运行 cargo test".into(), "对比 RPS 与内存".into()],
                )
                .await
                .unwrap();
        }
        let cands = handle.list_candidates().await.unwrap();
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].status, CandidateStatus::Proposed);
        assert!(std::path::Path::new(&cands[0].draft_path).exists());

        let _ = std::fs::remove_dir_all(tmp);
    }
}
