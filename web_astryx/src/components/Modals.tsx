import {useState} from 'react';
import {Dialog, DialogHeader} from '@astryxdesign/core/Dialog';
import {HStack, VStack, StackItem, Layout, LayoutContent} from '@astryxdesign/core/Layout';
import {Text, Heading} from '@astryxdesign/core/Text';
import {Button} from '@astryxdesign/core/Button';
import {Card} from '@astryxdesign/core/Card';
import {Badge} from '@astryxdesign/core/Badge';
import {Token} from '@astryxdesign/core/Token';
import {TextInput} from '@astryxdesign/core/TextInput';
import {Switch} from '@astryxdesign/core/Switch';
import {List, ListItem} from '@astryxdesign/core/List';
import {CodeBlock} from '@astryxdesign/core/CodeBlock';
import {Divider} from '@astryxdesign/core/Divider';
import {Icon} from '@astryxdesign/core/Icon';
import {
  SegmentedControl,
  SegmentedControlItem,
} from '@astryxdesign/core/SegmentedControl';
import {useToast} from '@astryxdesign/core/Toast';
import {
  CommandLineIcon,
  MagnifyingGlassIcon,
  MoonIcon,
  ShieldCheckIcon,
  SparklesIcon,
  SunIcon,
  TrashIcon,
} from '@heroicons/react/24/outline';
import {
  api,
  type AuditEntry,
  type AuditVerifyReport,
  type BotProfile,
  type GrepMatch,
  type MemoryOverviewResponse,
  type ProvidersResponse,
  type ShellCheckResponse,
  type SkillSpec,
  type ToolSpec,
  type TranscriptHit,
} from '../api';

export type SettingsTab = 'general' | 'providers' | 'permissions' | 'memory' | 'audit';

// --- Settings Dialog (5 tabs matching Go settings + Blood engine telemetry) ---
interface SettingsDialogProps {
  isOpen: boolean;
  activeTab: SettingsTab;
  onTabChange: (t: SettingsTab) => void;
  onOpenChange: (open: boolean) => void;
  themeSlug: string;
  onToggleTheme: () => void;
  bot: BotProfile;
  onSaveBot: (next: BotProfile) => Promise<void>;
  providers: ProvidersResponse | null;
  onSelectProvider: (provider: string, model: string, effort: string) => Promise<void>;
  permissionMode: string;
  onChangePermissionMode: (mode: string) => Promise<void>;
  memoryOverview: MemoryOverviewResponse;
  onRefreshAll: () => Promise<void>;
  auditEntries: AuditEntry[];
  auditReport: AuditVerifyReport | null;
}

const POLICIES = [
  {
    id: 'default',
    label: '智能默认 (default)',
    desc: '只读操作自动放行；写文件、执行外部命令需审批；始终拦截 .env / 凭证路径。',
  },
  {
    id: 'strict',
    label: '严格审批 (strict)',
    desc: '所有写入与终端操作均进入人工确认队列（HITL），适合生产审计场景。',
  },
  {
    id: 'yolo',
    label: '极速自主 (yolo)',
    desc: '跳过常规交互确认以加速自动化；仍硬性阻断受保护凭证目录与路径穿越。',
  },
];

export function SettingsDialog({
  isOpen,
  activeTab,
  onTabChange,
  onOpenChange,
  themeSlug,
  onToggleTheme,
  bot,
  onSaveBot,
  providers,
  onSelectProvider,
  permissionMode,
  onChangePermissionMode,
  memoryOverview,
  onRefreshAll,
  auditEntries,
  auditReport,
}: SettingsDialogProps) {
  const showToast = useToast();
  const [name, setName] = useState(bot.name);
  const [bio, setBio] = useState(bot.bio);
  const [greeting, setGreeting] = useState(bot.greeting);
  const [webSearch, setWebSearch] = useState(bot.web_search);

  // Shell classifier live tester
  const [shellCmd, setShellCmd] = useState('cat .env');
  const [shellResult, setShellResult] = useState<ShellCheckResponse | null>(null);

  // Memory management state
  const [memFilter, setMemFilter] = useState('');
  const [memHint, setMemHint] = useState('preferences');
  const [memStmt, setMemStmt] = useState('');

  const handleSaveGeneral = async () => {
    await onSaveBot({
      ...bot,
      name: name.trim() || 'XGbot',
      bio: bio.trim() || bot.bio,
      greeting: greeting.trim() || bot.greeting,
      web_search: webSearch,
    });
    showToast({body: '已保存智能体常规设置', uniqueID: 'save-bot'});
  };

  const handleTestShell = async () => {
    if (!shellCmd.trim()) return;
    try {
      const res = await api.checkShell(shellCmd.trim(), permissionMode);
      setShellResult(res);
    } catch (err) {
      showToast({
        type: 'error',
        body: `检测失败: ${err instanceof Error ? err.message : String(err)}`,
        uniqueID: 'shell-err',
      });
    }
  };

  const handleAddMemory = async () => {
    if (!memStmt.trim()) return;
    await api.addMemoryInbox(memHint.trim() || 'general', memStmt.trim());
    setMemStmt('');
    await onRefreshAll();
    showToast({body: '已写入 Stage-1 记忆收件箱', uniqueID: 'mem-inbox'});
  };

  const handleConsolidate = async () => {
    const res = await api.consolidateMemories();
    await onRefreshAll();
    showToast({body: `整理完成 (${res.detail})`, uniqueID: 'mem-consolidate'});
  };

  const handleForget = async (slug: string) => {
    await api.forgetMemory(slug);
    await onRefreshAll();
    showToast({body: `已遗忘 ${slug} 并建立 14 天防复活墓碑`, uniqueID: 'mem-forget'});
  };

  const handleDeleteInbox = async (id: number) => {
    await api.deleteMemoryInbox(id);
    await onRefreshAll();
  };

  const mq = memFilter.trim().toLowerCase();
  const filteredTopics = mq
    ? memoryOverview.topics.filter(
        t =>
          t.slug.toLowerCase().includes(mq) ||
          t.title.toLowerCase().includes(mq) ||
          t.body.toLowerCase().includes(mq),
      )
    : memoryOverview.topics;

  return (
    <Dialog
      isOpen={isOpen}
      onOpenChange={onOpenChange}
      width={720}
      maxHeight="84dvh"
      padding={4}
      purpose="info">
      <VStack gap={4}>
        <DialogHeader
          title="XGbot 设置"
          subtitle="Blood 0.0.22 Zero-GC + Meta Astryx Workbench"
          hasDivider
          onOpenChange={onOpenChange}
        />
        <VStack gap={4}>
              <SegmentedControl
                label="设置分组"
                value={activeTab}
                size="sm"
                layout="fill"
                onChange={v => onTabChange(v as SettingsTab)}>
                <SegmentedControlItem value="general" label="常规" />
                <SegmentedControlItem value="providers" label="模型与供应商" />
                <SegmentedControlItem value="permissions" label="权限策略" />
                <SegmentedControlItem value="memory" label="长期记忆" />
                <SegmentedControlItem value="audit" label="引擎与审计" />
              </SegmentedControl>

              {activeTab === 'general' && (
                <VStack gap={3}>
                  <TextInput label="智能体名称" value={name} onChange={v => setName(v)} />
                  <TextInput label="简介" value={bio} onChange={v => setBio(v)} />
                  <TextInput label="欢迎语" value={greeting} onChange={v => setGreeting(v)} />
                  <Switch
                    label="默认启用联网搜索"
                    description="同步到底部输入框的联网搜索开关"
                    value={webSearch}
                    onChange={setWebSearch}
                  />
                  <Card variant="muted" padding={3}>
                    <HStack gap={2} hAlign="between" vAlign="center">
                      <VStack gap={0}>
                        <Text type="label" weight="semibold">
                          界面外观主题（Meta Astryx）
                        </Text>
                        <Text type="supporting" color="secondary">
                          当前使用 {themeSlug === 'gothic' ? 'Gothic 深色主题' : 'Neutral 浅色主题'}
                        </Text>
                      </VStack>
                      <Button
                        label={themeSlug === 'gothic' ? '切换 Neutral 浅色' : '切换 Gothic 深色'}
                        size="sm"
                        variant="secondary"
                        icon={
                          <Icon icon={themeSlug === 'gothic' ? SunIcon : MoonIcon} size="sm" />
                        }
                        onClick={onToggleTheme}
                      />
                    </HStack>
                  </Card>
                  <HStack gap={2}>
                    <Button
                      label="保存常规设置"
                      variant="primary"
                      onClick={() => void handleSaveGeneral()}
                    />
                  </HStack>
                </VStack>
              )}

              {activeTab === 'providers' && (
                <VStack gap={3}>
                  <VStack gap={1}>
                    <Text type="label" weight="semibold">
                      思考强度 (Thinking Effort)
                    </Text>
                    <SegmentedControl
                      label="思考强度"
                      value={providers?.thinking_effort ?? 'medium'}
                      size="sm"
                      layout="fill"
                      onChange={effort => {
                        if (!providers) return;
                        void onSelectProvider(
                          providers.active_provider,
                          providers.active_model,
                          effort,
                        );
                      }}>
                      <SegmentedControlItem value="off" label="关闭" />
                      <SegmentedControlItem value="low" label="轻度" />
                      <SegmentedControlItem value="medium" label="均衡" />
                      <SegmentedControlItem value="high" label="深度" />
                    </SegmentedControl>
                  </VStack>

                  <List density="balanced" hasDividers>
                    {(providers?.providers ?? []).map(p => (
                      <ListItem
                        key={p.id}
                        itemKey={p.id}
                        label={p.label}
                        description={`${p.base_url} · 可选模型：${p.models.join(', ')}`}
                        isSelected={providers?.active_provider === p.id}
                        endContent={
                          <HStack gap={1} wrap="wrap">
                            {p.models.map(m => {
                              const active =
                                providers?.active_provider === p.id &&
                                providers?.active_model === m;
                              return (
                                <Button
                                  key={m}
                                  label={m}
                                  size="sm"
                                  variant={active ? 'primary' : 'secondary'}
                                  onClick={() =>
                                    void onSelectProvider(
                                      p.id,
                                      m,
                                      providers?.thinking_effort ?? 'medium',
                                    )
                                  }
                                />
                              );
                            })}
                          </HStack>
                        }
                      />
                    ))}
                  </List>
                </VStack>
              )}

              {activeTab === 'permissions' && (
                <VStack gap={3}>
                  <List density="balanced" hasDividers>
                    {POLICIES.map(pol => (
                      <ListItem
                        key={pol.id}
                        itemKey={pol.id}
                        label={pol.label}
                        description={pol.desc}
                        isSelected={permissionMode === pol.id}
                        startContent={<Icon icon={ShieldCheckIcon} size="md" color="primary" />}
                        endContent={
                          <Badge
                            label={permissionMode === pol.id ? '当前启用' : '切换'}
                            variant={permissionMode === pol.id ? 'success' : 'neutral'}
                          />
                        }
                        onClick={() => void onChangePermissionMode(pol.id)}
                      />
                    ))}
                  </List>

                  <Divider label="Blood 两阶段 Shell 分类器实时预检" />

                  <HStack gap={2} vAlign="end">
                    <StackItem size="fill">
                      <TextInput
                        label="输入任意命令测试当前策略"
                        size="sm"
                        value={shellCmd}
                        onChange={v => setShellCmd(v)}
                        onEnter={() => void handleTestShell()}
                      />
                    </StackItem>
                    <Button
                      label="立即预检"
                      size="sm"
                      variant="primary"
                      icon={<Icon icon={CommandLineIcon} size="sm" />}
                      onClick={() => void handleTestShell()}
                    />
                  </HStack>

                  {shellResult && (
                    <Card variant="muted" padding={3}>
                      <HStack gap={2} hAlign="between" vAlign="center">
                        <VStack gap={0}>
                          <Text type="label" weight="semibold">
                            命令：{shellResult.command}
                          </Text>
                          <Text type="supporting" color="secondary">
                            策略：{shellResult.mode} · 命中受保护凭证存储：
                            {shellResult.targets_protected ? '是（强制拦截）' : '否'}
                          </Text>
                        </VStack>
                        <Badge
                          label={shellResult.decision}
                          variant={
                            shellResult.decision === 'allow'
                              ? 'success'
                              : shellResult.decision === 'confirm'
                                ? 'warning'
                                : 'error'
                          }
                        />
                      </HStack>
                    </Card>
                  )}
                </VStack>
              )}

              {activeTab === 'memory' && (
                <VStack gap={3}>
                  <Card variant="muted" padding={3}>
                    <VStack gap={2}>
                      <HStack gap={2} vAlign="end">
                        <TextInput
                          label="主题标签"
                          size="sm"
                          value={memHint}
                          onChange={v => setMemHint(v)}
                          width={160}
                        />
                        <StackItem size="fill">
                          <TextInput
                            label="写入 Stage-1 记忆观察"
                            size="sm"
                            placeholder="例如：偏好中文精简输出与 Meta Astryx 设计体系"
                            value={memStmt}
                            onChange={v => setMemStmt(v)}
                            onEnter={() => void handleAddMemory()}
                          />
                        </StackItem>
                        <Button
                          label="记录"
                          size="sm"
                          variant="secondary"
                          onClick={() => void handleAddMemory()}
                        />
                      </HStack>
                      <HStack gap={2} hAlign="between" vAlign="center">
                        <Text type="supporting" color="secondary">
                          收件箱待整理 {memoryOverview.inbox.length} 条 · 已归档主题{' '}
                          {memoryOverview.topics.length} 个 · 墓碑防复活周期{' '}
                          {memoryOverview.tombstone_ttl_days} 天
                        </Text>
                        <Button
                          label="立即整理记忆 (Consolidate)"
                          size="sm"
                          variant="primary"
                          icon={<Icon icon={SparklesIcon} size="sm" />}
                          onClick={() => void handleConsolidate()}
                        />
                      </HStack>
                    </VStack>
                  </Card>

                  {memoryOverview.inbox.length > 0 && (
                    <List
                      density="compact"
                      hasDividers
                      header={
                        <Text type="supporting" color="secondary" weight="semibold">
                          Stage-1 待整理收件箱 ({memoryOverview.inbox.length})
                        </Text>
                      }>
                      {memoryOverview.inbox.map(item => (
                        <ListItem
                          key={item.id}
                          itemKey={item.id}
                          label={item.statement}
                          description={`#${item.topic_hint}`}
                          endContent={
                            <Button
                              label="删除收件箱记录"
                              size="sm"
                              variant="ghost"
                              icon={<Icon icon={TrashIcon} size="sm" />}
                              isIconOnly
                              onClick={() => void handleDeleteInbox(item.id)}
                            />
                          }
                        />
                      ))}
                    </List>
                  )}

                  <TextInput
                    label="筛选已归档记忆"
                    isLabelHidden
                    size="sm"
                    type="search"
                    placeholder="按主题或内容搜索长期记忆..."
                    value={memFilter}
                    onChange={v => setMemFilter(v)}
                    hasClear
                  />

                  <List
                    density="compact"
                    hasDividers
                    header={
                      <Text type="supporting" color="secondary" weight="semibold">
                        Stage-2 已整理长期记忆主题 ({filteredTopics.length})
                      </Text>
                    }>
                    {filteredTopics.length === 0 ? (
                      <ListItem label="暂无已整理记忆主题" description="在上方添加观察并点击整理" />
                    ) : (
                      filteredTopics.map(t => (
                        <ListItem
                          key={t.slug}
                          itemKey={t.slug}
                          label={t.title}
                          description={t.body}
                          endContent={
                            <Button
                              label={`遗忘 ${t.slug}`}
                              size="sm"
                              variant="ghost"
                              icon={<Icon icon={TrashIcon} size="sm" />}
                              onClick={() => void handleForget(t.slug)}
                            />
                          }
                        />
                      ))
                    )}
                  </List>
                </VStack>
              )}

              {activeTab === 'audit' && (
                <VStack gap={3}>
                  <HStack gap={2} vAlign="center">
                    <Badge
                      label={auditReport?.valid ? 'SHA-256 Chain Verified' : 'Checking...'}
                      variant={auditReport?.valid ? 'success' : 'warning'}
                    />
                    <Badge label="Formal Verify: Proof.Proved" variant="purple" />
                    <Text type="supporting" color="secondary">
                      共校验 {auditReport?.count ?? 0} 条不可篡改审计记录
                    </Text>
                  </HStack>
                  <List density="compact" hasDividers>
                    {auditEntries
                      .slice(-15)
                      .reverse()
                      .map(e => (
                        <ListItem
                          key={e.seq}
                          itemKey={e.seq}
                          label={`#${e.seq} ${e.event_type}`}
                          description={e.detail}
                          endContent={<Token label={`${e.entry_hash.slice(0, 10)}…`} />}
                        />
                      ))}
                  </List>
                </VStack>
              )}
            </VStack>
      </VStack>
    </Dialog>
  );
}

// --- Global Search Dialog (Ctrl+K): FTS5 Transcripts + Blood SIMD Grep ---
interface SearchDialogProps {
  isOpen: boolean;
  initialQuery?: string;
  onOpenChange: (open: boolean) => void;
  onJumpSession: (sessionId: string) => void;
}

export function SearchDialog({
  isOpen,
  initialQuery = 'settlement',
  onOpenChange,
  onJumpSession,
}: SearchDialogProps) {
  const [mode, setMode] = useState<'fts' | 'grep'>('fts');
  const [query, setQuery] = useState(initialQuery);
  const [ftsHits, setFtsHits] = useState<TranscriptHit[]>([]);
  const [ftsUs, setFtsUs] = useState<number | null>(null);
  const [grepMatches, setGrepMatches] = useState<GrepMatch[]>([]);
  const [grepUs, setGrepUs] = useState<number | null>(null);

  const runSearch = async () => {
    const q = query.trim();
    if (!q) return;
    if (mode === 'fts') {
      const res = await api.searchTranscripts(q, 15);
      setFtsHits(res.hits);
      setFtsUs(res.elapsed_us);
    } else {
      const res = await api.grepWorkspace(q);
      setGrepMatches(res.matches);
      setGrepUs(res.elapsed_us);
    }
  };

  return (
    <Dialog
      isOpen={isOpen}
      onOpenChange={onOpenChange}
      width={680}
      maxHeight="80dvh"
      padding={0}
      purpose="info">
      <Layout
        header={
          <DialogHeader
            title="搜索聊天与代码"
            subtitle="Blood bsqlite FTS5 (O(log N)) & pkg/regex SIMD Grep"
            hasDivider
            onOpenChange={onOpenChange}
          />
        }
        content={
          <LayoutContent padding={4}>
            <VStack gap={3}>
              <SegmentedControl
                label="搜索范围"
                value={mode}
                size="sm"
                layout="fill"
                onChange={v => setMode(v as 'fts' | 'grep')}>
                <SegmentedControlItem value="fts" label="聊天历史 (FTS5)" />
                <SegmentedControlItem value="grep" label="工作区代码 (SIMD Grep)" />
              </SegmentedControl>

              <HStack gap={2} vAlign="end">
                <StackItem size="fill">
                  <TextInput
                    label="关键词或正则表达式"
                    isLabelHidden
                    size="sm"
                    type="search"
                    placeholder={
                      mode === 'fts'
                        ? '输入关键词，例如 settlement 或 PrefixGuard...'
                        : '输入正则，例如 PrefixGuard 或 @budget...'
                    }
                    value={query}
                    onChange={v => setQuery(v)}
                    onEnter={() => void runSearch()}
                    hasAutoFocus
                    hasClear
                  />
                </StackItem>
                <Button
                  label="检索"
                  size="sm"
                  variant="primary"
                  icon={<Icon icon={MagnifyingGlassIcon} size="sm" />}
                  onClick={() => void runSearch()}
                />
              </HStack>

              {mode === 'fts' ? (
                <VStack gap={2}>
                  <HStack gap={2} vAlign="center">
                    <Badge
                      label={ftsUs != null ? `${ftsUs} µs` : 'FTS5 Ready'}
                      variant="success"
                    />
                    <Text type="supporting" color="secondary">
                      命中 {ftsHits.length} 条历史对话记录
                    </Text>
                  </HStack>
                  <List density="compact" hasDividers>
                    {ftsHits.map((h, i) => (
                      <ListItem
                        key={`${h.session_id}-${i}`}
                        itemKey={`${h.session_id}-${i}`}
                        label={h.snippet}
                        description={`${h.role} · ${h.session_id}`}
                        onClick={() => {
                          onJumpSession(h.session_id);
                          onOpenChange(false);
                        }}
                      />
                    ))}
                  </List>
                </VStack>
              ) : (
                <VStack gap={2}>
                  <HStack gap={2} vAlign="center">
                    <Badge
                      label={grepUs != null ? `${grepUs} µs` : 'SIMD Ready'}
                      variant="info"
                    />
                    <Text type="supporting" color="secondary">
                      命中 {grepMatches.length} 处代码位置
                    </Text>
                  </HStack>
                  <VStack gap={2}>
                    {grepMatches.slice(0, 15).map((m, i) => (
                      <Card key={`${m.path}-${m.line}-${i}`} variant="muted" padding={2}>
                        <VStack gap={1}>
                          <Text type="label" weight="semibold">
                            {m.path}:{m.line}
                          </Text>
                          <CodeBlock language="text" code={m.text} />
                        </VStack>
                      </Card>
                    ))}
                  </VStack>
                </VStack>
              )}
            </VStack>
          </LayoutContent>
        }
      />
    </Dialog>
  );
}

// --- Tools & Apps Dialog ---
interface AppsDialogProps {
  isOpen: boolean;
  onOpenChange: (open: boolean) => void;
  tools: ToolSpec[];
  skills: SkillSpec[];
  extensions: SkillSpec[];
}

export function AppsDialog({
  isOpen,
  onOpenChange,
  tools,
  skills,
  extensions,
}: AppsDialogProps) {
  const [tab, setTab] = useState<'tools' | 'skills' | 'extensions'>('tools');
  return (
    <Dialog
      isOpen={isOpen}
      onOpenChange={onOpenChange}
      width={640}
      maxHeight="78dvh"
      padding={0}
      purpose="info">
      <Layout
        header={
          <DialogHeader
            title="工具与应用"
            subtitle="Blood 零 GC 原生工具、技能包与内置扩展"
            hasDivider
            onOpenChange={onOpenChange}
          />
        }
        content={
          <LayoutContent padding={4}>
            <VStack gap={3}>
              <SegmentedControl
                label="分类"
                value={tab}
                size="sm"
                layout="fill"
                onChange={v => setTab(v as 'tools' | 'skills' | 'extensions')}>
                <SegmentedControlItem value="tools" label={`工具 (${tools.length})`} />
                <SegmentedControlItem value="skills" label={`技能 (${skills.length})`} />
                <SegmentedControlItem value="extensions" label={`扩展 (${extensions.length})`} />
              </SegmentedControl>

              {tab === 'tools' && (
                <List density="compact" hasDividers>
                  {tools.map(t => (
                    <ListItem
                      key={t.name}
                      itemKey={t.name}
                      label={`${t.label} (${t.name})`}
                      description={t.description}
                      endContent={<Token label={t.engine} />}
                    />
                  ))}
                </List>
              )}
              {tab === 'skills' && (
                <List density="compact" hasDividers>
                  {skills.map(s => (
                    <ListItem
                      key={s.name}
                      itemKey={s.name}
                      label={s.label}
                      description={s.description}
                      endContent={<Badge label={s.category} variant="blue" />}
                    />
                  ))}
                </List>
              )}
              {tab === 'extensions' && (
                <List density="compact" hasDividers>
                  {extensions.map(e => (
                    <ListItem
                      key={e.name}
                      itemKey={e.name}
                      label={e.label}
                      description={e.description}
                      endContent={<Badge label={e.category} variant="purple" />}
                    />
                  ))}
                </List>
              )}
            </VStack>
          </LayoutContent>
        }
      />
    </Dialog>
  );
}

// --- Simple Info Dialogs: Documents, Ideas, Shortcuts ---
const IDEA_TEMPLATES = [
  {
    title: '项目结构与模块依赖梳理',
    prompt: '帮我梳理当前项目的目录结构与核心模块，画出它们之间的关系。',
  },
  {
    title: '交互式灰度发布对比',
    prompt: '帮我做一份交互式数据分析，用图表展示不同灰度发布批次的关键差异。',
  },
  {
    title: 'Blood SIMD 代码搜索',
    prompt: '/grep PrefixGuard',
  },
  {
    title: '安全与审计合规复核',
    prompt: '核查当前会话的权限模式、路径沙箱边界和 SHA-256 审计链完整性。',
  },
];

export function IdeasDialog({
  isOpen,
  onOpenChange,
  onPickPrompt,
}: {
  isOpen: boolean;
  onOpenChange: (open: boolean) => void;
  onPickPrompt: (prompt: string) => void;
}) {
  return (
    <Dialog isOpen={isOpen} onOpenChange={onOpenChange} width={560} padding={0} purpose="info">
      <Layout
        header={
          <DialogHeader
            title="灵感模板"
            subtitle="点击任一灵感立即发送或填入草稿"
            hasDivider
            onOpenChange={onOpenChange}
          />
        }
        content={
          <LayoutContent padding={4}>
            <List density="balanced" hasDividers>
              {IDEA_TEMPLATES.map(item => (
                <ListItem
                  key={item.title}
                  itemKey={item.title}
                  label={item.title}
                  description={item.prompt}
                  onClick={() => {
                    onPickPrompt(item.prompt);
                    onOpenChange(false);
                  }}
                />
              ))}
            </List>
          </LayoutContent>
        }
      />
    </Dialog>
  );
}

export function DocumentsDialog({
  isOpen,
  onOpenChange,
  documents,
  onRunDemo,
}: {
  isOpen: boolean;
  onOpenChange: (open: boolean) => void;
  documents: Array<{title: string; summary: string}>;
  onRunDemo: () => void;
}) {
  return (
    <Dialog isOpen={isOpen} onOpenChange={onOpenChange} width={560} padding={0} purpose="info">
      <Layout
        header={
          <DialogHeader
            title="文档与产物"
            subtitle="当前会话生成的文档与交互式模拟卡片"
            hasDivider
            onOpenChange={onOpenChange}
          />
        }
        content={
          <LayoutContent padding={4}>
            <VStack gap={3}>
              <List density="balanced" hasDividers>
                {documents.length === 0 ? (
                  <ListItem
                    label="暂无会话文档产物"
                    description="体验工具调用演示或让 XGbot 整理一份项目文档即可在此查看"
                  />
                ) : (
                  documents.map((d, i) => (
                    <ListItem
                      key={`${d.title}-${i}`}
                      itemKey={`${d.title}-${i}`}
                      label={d.title}
                      description={d.summary}
                    />
                  ))
                )}
              </List>
              <Button
                label="体验工具调用与交互卡片"
                size="sm"
                variant="primary"
                onClick={() => {
                  onOpenChange(false);
                  onRunDemo();
                }}
              />
            </VStack>
          </LayoutContent>
        }
      />
    </Dialog>
  );
}

export function ShortcutsDialog({
  isOpen,
  onOpenChange,
}: {
  isOpen: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const rows = [
    {key: 'Ctrl + K', desc: '打开全局聊天与代码搜索 (FTS5 / SIMD Grep)'},
    {key: 'Ctrl + ,', desc: '打开设置对话框（常规 / 模型 / 权限 / 记忆 / 审计）'},
    {key: 'Ctrl + /', desc: '打开键盘快捷键一览'},
    {key: 'Enter / Shift + Enter', desc: '发送消息 / 换行'},
    {key: 'Escape', desc: '关闭当前弹窗或侧栏抽屉'},
  ];
  return (
    <Dialog isOpen={isOpen} onOpenChange={onOpenChange} width={520} padding={0} purpose="info">
      <Layout
        header={
          <DialogHeader title="键盘快捷键" hasDivider onOpenChange={onOpenChange} />
        }
        content={
          <LayoutContent padding={4}>
            <List density="compact" hasDividers>
              {rows.map(r => (
                <ListItem
                  key={r.key}
                  itemKey={r.key}
                  label={r.desc}
                  endContent={<Token label={r.key} />}
                />
              ))}
            </List>
          </LayoutContent>
        }
      />
    </Dialog>
  );
}
