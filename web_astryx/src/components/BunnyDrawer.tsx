import {useState} from 'react';
import {Drawer} from '@astryxdesign/core/Drawer';
import {HStack, VStack, StackItem} from '@astryxdesign/core/Layout';
import {Text, Heading} from '@astryxdesign/core/Text';
import {Badge} from '@astryxdesign/core/Badge';
import {Banner} from '@astryxdesign/core/Banner';
import {StatusDot} from '@astryxdesign/core/StatusDot';
import {Button} from '@astryxdesign/core/Button';
import {Card} from '@astryxdesign/core/Card';
import {TextInput} from '@astryxdesign/core/TextInput';
import {Switch} from '@astryxdesign/core/Switch';
import {List, ListItem} from '@astryxdesign/core/List';
import {Token} from '@astryxdesign/core/Token';
import {Divider} from '@astryxdesign/core/Divider';
import {CodeBlock} from '@astryxdesign/core/CodeBlock';
import {Markdown} from '@astryxdesign/core/Markdown';
import {Icon} from '@astryxdesign/core/Icon';
import {
  SegmentedControl,
  SegmentedControlItem,
} from '@astryxdesign/core/SegmentedControl';
import {useToast} from '@astryxdesign/core/Toast';
import {
  ArrowPathIcon,
  CheckIcon,
  PaperAirplaneIcon,
  PlusIcon,
  ShieldCheckIcon,
  SparklesIcon,
  XMarkIcon,
} from '@heroicons/react/24/outline';
import {
  api,
  type AssignmentView,
  type BtwResponse,
  type BunnyOverview,
  type CandidateView,
  type CompactionStatus,
  type LedgerKind,
  type LedgerOverview,
  type OutboxEvent,
  type SpaceView,
} from '../api';

export type BunnyTab = 'spaces' | 'gate' | 'ledger' | 'btw';

const BRIEF_SECTIONS: Array<{
  key: keyof SpaceView['brief'];
  heading: string;
  locked: boolean;
  hint: string;
}> = [
  {key: 'latest_progress', heading: '最新进展', locked: true, hint: '锁定 · ≤30字一句话态'},
  {key: 'next_suggestion', heading: '推进建议', locked: true, hint: '锁定 · ≤2行×30字'},
  {key: 'conventions', heading: '约定', locked: true, hint: '锁定 · 自动注入全部 Worker'},
  {key: 'decided', heading: '已定事项', locked: false, hint: '可归档 · 12k 软上限'},
  {key: 'progress', heading: '进展', locked: false, hint: '可归档'},
  {key: 'open_questions', heading: '待定问题', locked: true, hint: '锁定 · 不压缩'},
  {key: 'next_steps', heading: '下一步', locked: false, hint: '可归档'},
];

interface Props {
  isOpen: boolean;
  onOpenChange: (open: boolean) => void;
  sseConnected: boolean;
  overview: BunnyOverview | null;
  spaces: SpaceView[];
  assignments: AssignmentView[];
  outbox: OutboxEvent[];
  ledger: LedgerOverview | null;
  candidates: CandidateView[];
  compaction: CompactionStatus | null;
  onRefresh: () => Promise<void>;
}

export function BunnyDrawer({
  isOpen,
  onOpenChange,
  sseConnected,
  overview,
  spaces,
  assignments,
  outbox,
  ledger,
  candidates,
  compaction,
  onRefresh,
}: Props) {
  const showToast = useToast();
  const [tab, setTab] = useState<BunnyTab>('spaces');

  // Space editor state
  const [selectedSlug, setSelectedSlug] = useState<string>('xgbot-core');
  const [newSpaceTitle, setNewSpaceTitle] = useState('');
  const [editSection, setEditSection] = useState<string>('latest_progress');
  const [editContent, setEditContent] = useState('');

  // Assignment & acceptance state
  const [asgnTitle, setAsgnTitle] = useState('');
  const [strictGate, setStrictGate] = useState(false);
  const [deliverText, setDeliverText] = useState(
    '结论：完成代际 Vec Arena + 常驻 WAL SQLite 压测，高并发低延迟且无占位遗漏。\n\n详细记录：50k 双列 CJK FTS5 亚毫秒检索、60% 提前软压缩与 2s 批合并唤醒均验证通过。',
  );

  // 70/30 Ledger state
  const [ledgerKind, setLedgerKind] = useState<LedgerKind>('constraint');
  const [ledgerContent, setLedgerContent] = useState('');

  // /btw side lane state
  const [btwInput, setBtwInput] = useState('');
  const [btwLoading, setBtwLoading] = useState(false);
  const [btwHistory, setBtwHistory] = useState<BtwResponse[]>([]);

  const activeSpace = spaces.find(s => s.slug === selectedSlug) ?? spaces[0] ?? null;

  const handleCreateSpace = async () => {
    const t = newSpaceTitle.trim();
    if (!t) return;
    try {
      const sp = await api.bunnyCreateSpace(t);
      setSelectedSlug(sp.slug);
      setNewSpaceTitle('');
      await onRefresh();
      showToast({body: `已创建事项空间 ${sp.slug}（已落盘 .xgbot/bunny/spaces/）`, uniqueID: 'sp-new'});
    } catch (e) {
      showToast({body: `创建失败: ${(e as Error).message}`, uniqueID: 'sp-err'});
    }
  };

  const handleSaveSection = async () => {
    if (!activeSpace || !editContent.trim()) return;
    try {
      const updated = await api.bunnyUpdateBrief(
        activeSpace.slug,
        activeSpace.revision,
        editSection,
        editContent.trim(),
      );
      setEditContent('');
      await onRefresh();
      showToast({body: `已更新简报并同步 Markdown (rev ${updated.revision})`, uniqueID: 'sp-upd'});
    } catch (e) {
      showToast({body: `乐观锁更新失败: ${(e as Error).message}`, uniqueID: 'sp-conflict'});
    }
  };

  const handleCreateAssignment = async () => {
    const t = asgnTitle.trim();
    if (!t) return;
    try {
      const a = await api.bunnyCreateAssignment(
        activeSpace?.slug ?? 'xgbot-core',
        t,
        `执行任务：${t}`,
        strictGate,
      );
      setAsgnTitle('');
      await onRefresh();
      showToast({
        body: `已派发 ${a.title}（${a.status} · 注入全局/空间约定）`,
        uniqueID: 'asgn-new',
      });
    } catch (e) {
      showToast({body: `派发失败: ${(e as Error).message}`, uniqueID: 'asgn-err'});
    }
  };

  const handleDeliver = async (assignmentId: string, withPlaceholder = false) => {
    try {
      const text = withPlaceholder
        ? '草稿交付：核心模块还差 TODO 待补充。'
        : deliverText.trim();
      const res = await api.bunnyDeliver(assignmentId, text);
      await onRefresh();
      showToast({
        body: `双步验收结果：${res.action} (${res.gate_level}) · 首段省 ${res.token_savings_pct.toFixed(0)}% Token`,
        uniqueID: `deliv-${assignmentId}`,
      });
    } catch (e) {
      showToast({body: `验收提交失败: ${(e as Error).message}`, uniqueID: 'deliv-err'});
    }
  };

  const handleClaimVerdict = async (assignmentId: string, revision: string) => {
    try {
      await api.bunnyClaimVerdict(assignmentId, revision);
      await onRefresh();
      showToast({body: `已通过 claim_verdict (rev ${revision}) 关闭任务`, uniqueID: 'claim-ok'});
    } catch (e) {
      showToast({body: `签收拒绝: ${(e as Error).message}`, uniqueID: 'claim-err'});
    }
  };

  const handleSimulateBurst = async () => {
    const slug = activeSpace?.slug ?? 'xgbot-core';
    await Promise.all([
      api.bunnyEnqueueInbox('worker-1', slug, '', 'worker_report', '编译零 GC 代际 Vec Arena 模块完成'),
      api.bunnyEnqueueInbox('worker-2', slug, '', 'worker_report', 'SQLite WAL 50k 检索压测亚毫秒达标'),
      api.bunnyEnqueueInbox('worker-3', slug, '', 'worker_report', 'Astryx Doctor 0 warn / 0 fail'),
    ]);
    await api.bunnyFlushInbox();
    await onRefresh();
    showToast({body: '3 条密集回报已合并为 1 轮唤醒并推送至 L1 流', uniqueID: 'burst-ok'});
  };

  const handleAddLedger = async () => {
    const c = ledgerContent.trim();
    if (!c) return;
    await api.bunnyAddLedger(
      ledgerKind,
      c,
      activeSpace ? `space:${activeSpace.slug}` : 'global',
    );
    setLedgerContent('');
    await onRefresh();
    showToast({body: '已写入 70/30 工作态账本', uniqueID: 'ldg-add'});
  };

  const handleAskBtw = async () => {
    const q = btwInput.trim();
    if (!q || btwLoading) return;
    setBtwLoading(true);
    try {
      const resp = await api.bunnyBtw(q, activeSpace?.slug);
      setBtwHistory(prev => [resp, ...prev]);
      setBtwInput('');
    } catch (e) {
      showToast({body: `/btw 失败: ${(e as Error).message}`, uniqueID: 'btw-err'});
    } finally {
      setBtwLoading(false);
    }
  };

  return (
    <Drawer
      isOpen={isOpen}
      onOpenChange={onOpenChange}
      side="end"
      width={520}
      padding={3}
      label="XGbot Bunny 注意力协调台">
      <VStack gap={3}>
        <HStack gap={2} hAlign="between" vAlign="center">
          <HStack gap={2} vAlign="center">
            <Icon icon={SparklesIcon} size="md" color="primary" />
            <VStack gap={0}>
              <Heading level={3} accessibilityLevel={2}>
                Bunny 协调与持久化工作台
              </Heading>
              <Text type="supporting" color="secondary">
                {overview?.engine?.includes('blood')
                  ? 'Blood 0.0.22 零 GC · 代际 Vec 竞技场 · 混合 WAL SQLite + Markdown'
                  : 'Tokio 单所有权 Actor · Vec 代数竞技场 · 混合 SQLite + Markdown'}
              </Text>
            </VStack>
          </HStack>
          <HStack gap={1} vAlign="center">
            <Button
              label="刷新"
              size="sm"
              variant="ghost"
              isIconOnly
              icon={<Icon icon={ArrowPathIcon} size="sm" />}
              onClick={() => void onRefresh()}
            />
            <Button
              label="关闭"
              size="sm"
              variant="ghost"
              isIconOnly
              icon={<Icon icon={XMarkIcon} size="sm" />}
              onClick={() => onOpenChange(false)}
            />
          </HStack>
        </HStack>

        {/* Live Telemetry Bar */}
        <Card variant="muted" padding={2}>
          <HStack gap={2} wrap="wrap" vAlign="center" hAlign="between">
            <HStack gap={2} vAlign="center" wrap="wrap">
              <StatusDot
                variant={sseConnected ? 'success' : 'warning'}
                label={sseConnected ? 'SSE 实时流在线' : 'SSE 重连中'}
              />
              <Token label={`并发槽位 ${overview?.active_slots_used ?? 0}/${overview?.max_active_slots ?? 20}`} />
              <Token label={`L0 静默 ${overview?.l0_silent_count ?? 0}`} />
              <Token label={`L1 ${overview?.l1_count ?? 0}`} />
              <Token label={`L2 ${overview?.l2_count ?? 0}`} />
            </HStack>
            {overview?.zero_token_idle && <Token label="空闲 0 Token 休眠" />}
          </HStack>
        </Card>

        <SegmentedControl
          label="Bunny 视图切换"
          value={tab}
          onChange={v => setTab(v as BunnyTab)}>
          <SegmentedControlItem value="spaces" label="事项空间" />
          <SegmentedControlItem value="gate" label="门控验收" />
          <SegmentedControlItem value="ledger" label="70/30 账本" />
          <SegmentedControlItem value="btw" label="/btw 支线" />
        </SegmentedControl>

        {/* TAB 1: ITEM SPACES & 7-SECTION BRIEF */}
        {tab === 'spaces' && (
          <VStack gap={3}>
            <HStack gap={2} vAlign="end">
              <StackItem grow={1}>
                <TextInput
                  label="新建事项空间"
                  placeholder="输入新工作线名称（同步生成 .xgbot/bunny/spaces/...）"
                  value={newSpaceTitle}
                  onChange={setNewSpaceTitle}
                />
              </StackItem>
              <Button
                label="创建"
                size="sm"
                variant="primary"
                icon={<Icon icon={PlusIcon} size="sm" />}
                onClick={() => void handleCreateSpace()}
              />
            </HStack>

            <HStack gap={1} wrap="wrap">
              {spaces.map(sp => (
                <Button
                  key={sp.slug}
                  label={`${sp.slug} (${sp.revision.slice(0, 6)})`}
                  size="sm"
                  variant={activeSpace?.slug === sp.slug ? 'primary' : 'secondary'}
                  onClick={() => setSelectedSlug(sp.slug)}
                />
              ))}
            </HStack>

            {activeSpace && (
              <VStack gap={2}>
                <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
                  <Text type="label" weight="semibold">
                    {activeSpace.title}
                  </Text>
                  <HStack gap={1}>
                    <Token label={`rev ${activeSpace.revision}`} />
                    <Token label={`${activeSpace.char_len}/12000 字`} />
                    <Token label={`Vec Slot ${activeSpace.slot_id}`} />
                  </HStack>
                </HStack>

                <List aria-label="7段事项空间简报">
                  {BRIEF_SECTIONS.map(sec => (
                    <ListItem
                      key={sec.key}
                      label={`## ${sec.heading}`}
                      description={activeSpace.brief[sec.key] || '（暂无内容）'}
                      endContent={
                        <HStack gap={1} vAlign="center">
                          <Token label={sec.locked ? '锁定' : '可归档'} />
                          <Button
                            label="编辑"
                            size="sm"
                            variant="ghost"
                            onClick={() => {
                              setEditSection(sec.key);
                              setEditContent(activeSpace.brief[sec.key] || '');
                            }}
                          />
                        </HStack>
                      }
                    />
                  ))}
                </List>

                <Divider />
                <VStack gap={2}>
                  <Text type="supporting" color="secondary">
                    乐观锁段落编辑（目标：{editSection} · 校验 rev={activeSpace.revision}）
                  </Text>
                  <HStack gap={2} vAlign="center">
                    <StackItem grow={1}>
                      <TextInput
                        label="段落内容"
                        placeholder="输入更新内容，将带 SHA-256 乐观锁写入 brief.md"
                        value={editContent}
                        onChange={setEditContent}
                      />
                    </StackItem>
                    <Button
                      label="保存段落"
                      size="sm"
                      variant="primary"
                      icon={<Icon icon={CheckIcon} size="sm" />}
                      onClick={() => void handleSaveSection()}
                    />
                  </HStack>
                </VStack>
              </VStack>
            )}
          </VStack>
        )}

        {/* TAB 2: L0/L1/L2 GATE, 60% COMPACTION, ACCEPTANCE & CANDIDATES */}
        {tab === 'gate' && (
          <VStack gap={3}>
            {compaction && (
              <Card variant="muted" padding={2}>
                <VStack gap={1}>
                  <HStack gap={2} hAlign="between" vAlign="center">
                    <Text type="label" weight="semibold">
                      60% 软压缩保鲜线
                    </Text>
                    <Token
                      label={`${compaction.utilization_pct.toFixed(1)}% · ${compaction.level}`}
                    />
                  </HStack>
                  <Text type="supporting" color="secondary">
                    软线 {compaction.thresholds.soft_line.toLocaleString()} / 硬线{' '}
                    {compaction.thresholds.hard_line.toLocaleString()} tokens · 256 KiB 工具水位线 ·
                    6 分区预算（头部 58% / 保留 42%）
                  </Text>
                </VStack>
              </Card>
            )}

            <VStack gap={2}>
              <HStack gap={2} hAlign="between" vAlign="center">
                <Text type="label" weight="semibold">
                  并行派发与双步只读验收
                </Text>
                <Button
                  label="模拟 3 条批合并"
                  size="sm"
                  variant="secondary"
                  onClick={() => void handleSimulateBurst()}
                />
              </HStack>

              <HStack gap={2} vAlign="center">
                <StackItem grow={1}>
                  <TextInput
                    label="新任务标题"
                    placeholder="派发隔离 Worker（自动注入 500-token 约束）"
                    value={asgnTitle}
                    onChange={setAsgnTitle}
                  />
                </StackItem>
                <Button
                  label="派发"
                  size="sm"
                  variant="primary"
                  onClick={() => void handleCreateAssignment()}
                />
              </HStack>

              <Switch
                label="启用严格 claim_verdict 强门控（必须匹配 revision 签收）"
                size="sm"
                value={strictGate}
                onChange={setStrictGate}
              />

              <TextInput
                label="模拟交付正文"
                placeholder="输入交付报告正文以测试双步验收与首段 Token 压缩"
                value={deliverText}
                onChange={setDeliverText}
              />

              {assignments.length > 0 && (
                <List aria-label="Bunny 任务列表">
                  {assignments.slice(0, 5).map(a => (
                    <ListItem
                      key={a.id}
                      label={`${a.title} [${a.status}]`}
                      description={`${a.purpose} · 复工 ${a.rework_count}/2${
                        a.token_savings_pct > 0
                          ? ` · 首段省 ${a.token_savings_pct.toFixed(0)}% Token`
                          : ''
                      }`}
                      endContent={
                        <HStack gap={1}>
                          {a.status === 'running' && (
                            <>
                              <Button
                                label="测 L0 复工"
                                size="sm"
                                variant="ghost"
                                onClick={() => void handleDeliver(a.id, true)}
                              />
                              <Button
                                label="交付验收"
                                size="sm"
                                variant="secondary"
                                onClick={() => void handleDeliver(a.id, false)}
                              />
                            </>
                          )}
                          {a.status === 'awaiting_claim' && a.last_verdict && (
                            <Button
                              label="签收关闭"
                              size="sm"
                              variant="primary"
                              icon={<Icon icon={ShieldCheckIcon} size="sm" />}
                              onClick={() =>
                                void handleClaimVerdict(a.id, a.last_verdict!.revision)
                              }
                            />
                          )}
                        </HStack>
                      }
                    />
                  ))}
                </List>
              )}
            </VStack>

            <Divider />

            <VStack gap={2}>
              <HStack gap={2} hAlign="between" vAlign="center">
                <Text type="label" weight="semibold">
                  L1 / L2 注意力门控输出流
                </Text>
                <Badge label={`${outbox.length}`} variant="blue" />
              </HStack>
              {outbox.length === 0 ? (
                <Text type="supporting" color="secondary">
                  暂无通知，系统处于静默低打扰状态。
                </Text>
              ) : (
                <VStack gap={2}>
                  {outbox.slice(0, 6).map(ev => (
                    <Banner
                      key={ev.id}
                      status={ev.level === 'l2_interrupt' ? 'warning' : 'info'}
                      title={`[${ev.level === 'l2_interrupt' ? 'L2 裁决' : 'L1 简报'}] ${ev.title}`}
                      description={ev.body}
                      endContent={
                        !ev.acknowledged ? (
                          <Button
                            label="已知悉"
                            size="sm"
                            variant="ghost"
                            onClick={() => {
                              void api.bunnyAckOutbox(ev.id).then(onRefresh);
                            }}
                          />
                        ) : (
                          <Token label="已确认" />
                        )
                      }
                    />
                  ))}
                </VStack>
              )}
            </VStack>

            {candidates.length > 0 && (
              <VStack gap={2}>
                <Divider />
                <Text type="label" weight="semibold">
                  重复工作流（&gt;2×）SKILL.md 候选池
                </Text>
                <List aria-label="技能候选列表">
                  {candidates.map(c => (
                    <ListItem
                      key={c.slug}
                      label={`${c.title}（${c.occurrences}次 · ${c.status}）`}
                      description={c.draft_path || c.trigger_pattern}
                      endContent={
                        <HStack gap={1}>
                          <Button
                            label="确认"
                            size="sm"
                            variant="primary"
                            onClick={() =>
                              void api.bunnyActCandidate(c.slug, 'confirm').then(onRefresh)
                            }
                          />
                          <Button
                            label="冷静7天"
                            size="sm"
                            variant="ghost"
                            onClick={() =>
                              void api.bunnyActCandidate(c.slug, 'cooldown').then(onRefresh)
                            }
                          />
                          <Button
                            label="忽略"
                            size="sm"
                            variant="ghost"
                            onClick={() =>
                              void api.bunnyActCandidate(c.slug, 'dismiss').then(onRefresh)
                            }
                          />
                        </HStack>
                      }
                    />
                  ))}
                </List>
              </VStack>
            )}
          </VStack>
        )}

        {/* TAB 3: 70/30 WORK-STATE LEDGER */}
        {tab === 'ledger' && (
          <VStack gap={3}>
            <Card variant="muted" padding={2}>
              <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
                <Text type="label" weight="semibold">
                  预算配比：{ledger?.rules_budget_pct ?? 70}% 约束/纠偏 ·{' '}
                  {ledger?.questions_budget_pct ?? 30}% 待定问题
                </Text>
                <HStack gap={1}>
                  <Token label={`活跃约束 ${ledger?.active_rules_count ?? 0}`} />
                  <Token label={`待定问题 ${ledger?.active_questions_count ?? 0}`} />
                </HStack>
              </HStack>
            </Card>

            <SegmentedControl
              label="账本条目类型"
              value={ledgerKind}
              onChange={v => setLedgerKind(v as LedgerKind)}>
              <SegmentedControlItem value="constraint" label="约束 (70%)" />
              <SegmentedControlItem value="correction" label="纠偏 (70%)" />
              <SegmentedControlItem value="open_question" label="待定 (30%)" />
              <SegmentedControlItem value="context_gap" label="缺口 (30%)" />
            </SegmentedControl>

            <HStack gap={2} vAlign="center">
              <StackItem grow={1}>
                <TextInput
                  label="新增账本条目"
                  placeholder="只增不删（支持 superseded/done 状态流转）"
                  value={ledgerContent}
                  onChange={setLedgerContent}
                />
              </StackItem>
              <Button
                label="记录"
                size="sm"
                variant="primary"
                onClick={() => void handleAddLedger()}
              />
            </HStack>

            <List aria-label="工作态账本列表">
              {(ledger?.entries ?? []).slice(0, 12).map(entry => (
                <ListItem
                  key={entry.id}
                  label={`[${entry.kind} · ${entry.status}] ${entry.scope}`}
                  description={entry.content}
                  endContent={
                    entry.status === 'active' ? (
                      <Button
                        label="结案"
                        size="sm"
                        variant="ghost"
                        onClick={() =>
                          void api.bunnyTransitionLedger(entry.id, 'done').then(onRefresh)
                        }
                      />
                    ) : (
                      <Token label={entry.status} />
                    )
                  }
                />
              ))}
            </List>

            {ledger?.worker_constraint_excerpt && (
              <VStack gap={1}>
                <Text type="supporting" color="secondary">
                  Worker 派发自动注入的 500-token 约束摘录：
                </Text>
                <CodeBlock
                  title="worker-constraints.md"
                  language="markdown"
                  code={ledger.worker_constraint_excerpt}
                />
              </VStack>
            )}
          </VStack>
        )}

        {/* TAB 4: /btw EPHEMERAL SIDE-QUESTION LANE */}
        {tab === 'btw' && (
          <VStack gap={3}>
            <Banner
              status="info"
              title="/btw 隔离支线问答"
              description="临时查资料、问概念或查当前事项状态，绝不写入主对话历史，不破坏 60% 软压缩前缀缓存。"
            />

            <HStack gap={2} vAlign="center">
              <StackItem grow={1}>
                <TextInput
                  label="输入 /btw 支线问题"
                  placeholder="例如：当前主线约定有哪些？或查历史罕见词..."
                  value={btwInput}
                  onChange={setBtwInput}
                />
              </StackItem>
              <Button
                label={btwLoading ? '处理中' : '发送'}
                size="sm"
                variant="primary"
                icon={<Icon icon={PaperAirplaneIcon} size="sm" />}
                isDisabled={btwLoading}
                onClick={() => void handleAskBtw()}
              />
            </HStack>

            {btwHistory.length === 0 ? (
              <Text type="supporting" color="secondary">
                也可在主聊天输入框直接以 `/btw ` 开头提问。
              </Text>
            ) : (
              <VStack gap={2}>
                {btwHistory.map((item, i) => (
                  <Card key={`${item.question}-${i}`} variant="muted" padding={3}>
                    <VStack gap={2}>
                      <HStack gap={2} hAlign="between" vAlign="center">
                        <Text type="label" weight="semibold">
                          Q: {item.question}
                        </Text>
                        <HStack gap={1}>
                          <Token label="主线零污染" />
                          <Token label={`${item.latency_ms}ms`} />
                        </HStack>
                      </HStack>
                      <Markdown density="compact">{item.answer}</Markdown>
                    </VStack>
                  </Card>
                ))}
              </VStack>
            )}
          </VStack>
        )}
      </VStack>
    </Drawer>
  );
}
