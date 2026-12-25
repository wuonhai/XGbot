import {
  useCallback,
  useEffect,
  useRef,
  useState,
  type ChangeEvent,
  type CSSProperties,
} from 'react';

import {
  HStack,
  VStack,
  StackItem,
  Layout,
  LayoutContent,
} from '@astryxdesign/core/Layout';
import {Text, Heading} from '@astryxdesign/core/Text';
import {
  ChatComposer,
  ChatComposerInput,
  ChatLayout,
  ChatMessage,
  ChatMessageBubble,
  ChatMessageList,
  ChatMessageMetadata,
  ChatSystemMessage,
  ChatToolCalls,
} from '@astryxdesign/core/Chat';
import {Avatar} from '@astryxdesign/core/Avatar';
import {Badge} from '@astryxdesign/core/Badge';
import {Banner} from '@astryxdesign/core/Banner';
import {Card} from '@astryxdesign/core/Card';
import {ClickableCard} from '@astryxdesign/core/ClickableCard';
import {Markdown} from '@astryxdesign/core/Markdown';
import {CodeBlock} from '@astryxdesign/core/CodeBlock';
import {Timestamp} from '@astryxdesign/core/Timestamp';
import {Token} from '@astryxdesign/core/Token';
import {Button} from '@astryxdesign/core/Button';
import {Icon} from '@astryxdesign/core/Icon';
import {DropdownMenu} from '@astryxdesign/core/DropdownMenu';
import {Switch} from '@astryxdesign/core/Switch';
import {StatusDot} from '@astryxdesign/core/StatusDot';
import {Toolbar} from '@astryxdesign/core/Toolbar';
import {useToast} from '@astryxdesign/core/Toast';
import {VisuallyHidden} from '@astryxdesign/core/VisuallyHidden';

import {
  Bars3Icon,
  ChatBubbleLeftRightIcon,
  ChevronDownIcon,
  EllipsisHorizontalIcon,
  PlayIcon,
  PlusIcon,
  PaperClipIcon,
  ShieldCheckIcon,
  SparklesIcon,
  QueueListIcon,
  ArrowPathIcon,
  CheckIcon,
  XMarkIcon,
} from '@heroicons/react/24/outline';

import {
  api,
  type AssignmentView,
  type AuditEntry,
  type AuditVerifyReport,
  type BotProfile,
  type BunnyOverview,
  type CandidateView,
  type CompactionStatus,
  type HealthResponse,
  type LedgerOverview,
  type MemoryOverviewResponse,
  type OutboxEvent,
  type ProvidersResponse,
  type ScheduleRecord,
  type SessionInfo,
  type SkillSpec,
  type SpaceView,
  type TaskRecord,
  type ToolCallTrace,
  type ToolSpec,
  type TopicItem,
} from '../api';

import {HistoryDrawer} from '../components/HistoryDrawer';
import {BotProfileDrawer} from '../components/BotProfileDrawer';
import {BunnyDrawer} from '../components/BunnyDrawer';
import {InteractiveRolloutCard} from '../components/InteractiveRolloutCard';
import {
  AppsDialog,
  DocumentsDialog,
  IdeasDialog,
  SearchDialog,
  SettingsDialog,
  ShortcutsDialog,
  type SettingsTab,
} from '../components/Modals';

const rootStyle: CSSProperties = {
  height: '100dvh',
  width: '100%',
};
const chatLayoutStyle: CSSProperties = {
  flex: 1,
  minHeight: 0,
};
const welcomeContainerStyle: CSSProperties = {
  maxWidth: 740,
  marginInline: 'auto',
  paddingInline: 'var(--spacing-4)',
  paddingBlock: 'var(--spacing-6)',
};
const hiddenFileInputStyle: CSSProperties = {
  display: 'none',
};

const WELCOME_SUGGESTIONS = [
  {
    label: '帮我梳理项目结构和核心模块',
    prompt: '帮我梳理当前项目的目录结构与核心模块，画出它们之间的关系。',
  },
  {
    label: '调研近期行业动态，附上来源',
    prompt: '帮我联网检索近期的行业动态，归纳主要趋势，并附上信息来源。',
  },
  {
    label: '用交互图表对比不同方案',
    prompt: '帮我做一份交互式数据分析，用图表展示不同方案的关键差异。',
  },
];

const PERM_SHORT_LABELS: Record<string, string> = {
  default: '智能默认',
  strict: '严格审批',
  yolo: '极速自主',
};

interface ChatEntry {
  id: string;
  sender: 'user' | 'assistant';
  text: string;
  timestamp: string;
  thinking?: string;
  tools?: ToolCallTrace[];
  diffCode?: string;
  showRolloutCard?: boolean;
  latencyMs?: number;
  prefixHash?: string;
}

interface PendingApproval {
  toolCallId: string;
  toolName: string;
  target: string;
  diffPreview: string;
  resolve: (decision: 'approve' | 'deny') => void;
}

interface Props {
  themeSlug: string;
  onToggleTheme: () => void;
}

const DEFAULT_BOT: BotProfile = {
  name: 'XGbot',
  bio: '零 GC 个人智能体工作台 · Blood 0.0.22 + Meta Astryx',
  greeting: '你好，我是 XGbot。我可以陪你梳理项目、查找资料，也可以把想法整理成一份文档。',
  system_prompt: 'You are XGbot running on Blood zero-GC runtime.',
  thinking_effort: 'medium',
  web_search: true,
};

export default function XgbotAstryxWorkbench({themeSlug, onToggleTheme}: Props) {
  const showToast = useToast();
  const fileInputRef = useRef<HTMLInputElement>(null);

  // Core backend state
  const [health, setHealth] = useState<HealthResponse | null>(null);
  const [isOffline, setIsOffline] = useState(false);
  const [bot, setBot] = useState<BotProfile>(DEFAULT_BOT);
  const [providers, setProviders] = useState<ProvidersResponse | null>(null);
  const [tools, setTools] = useState<ToolSpec[]>([]);
  const [skills, setSkills] = useState<SkillSpec[]>([]);
  const [extensions, setExtensions] = useState<SkillSpec[]>([]);

  // Sessions & messages
  const [sessions, setSessions] = useState<SessionInfo[]>([]);
  const [mainSessionId, setMainSessionId] = useState<string>('');
  const [activeSession, setActiveSession] = useState<SessionInfo | null>(null);
  const [permissionMode, setPermissionMode] = useState<string>('default');
  const [messages, setMessages] = useState<ChatEntry[]>([]);
  const [composerValue, setComposerValue] = useState<string>('');
  const [isSending, setIsSending] = useState<boolean>(false);
  const [isDemoMode, setIsDemoMode] = useState<boolean>(false);

  // Composer controls bar (matching Go #toolsBar)
  const [isToolsBarOpen, setIsToolsBarOpen] = useState<boolean>(true);
  const [webSearchEnabled, setWebSearchEnabled] = useState<boolean>(true);
  const [attachedFileName, setAttachedFileName] = useState<string>('');
  const [pendingApproval, setPendingApproval] = useState<PendingApproval | null>(null);

  // Right profile drawer & workspace data
  const [tasks, setTasks] = useState<TaskRecord[]>([]);
  const [schedules, setSchedules] = useState<ScheduleRecord[]>([]);
  const [topics, setTopics] = useState<TopicItem[]>([]);
  const [memoryOverview, setMemoryOverview] = useState<MemoryOverviewResponse>({
    topics: [],
    inbox: [],
    tombstone_ttl_days: 14,
  });
  const [auditEntries, setAuditEntries] = useState<AuditEntry[]>([]);
  const [auditReport, setAuditReport] = useState<AuditVerifyReport | null>(null);

  // Drawers & Modals (1:1 parity with Go UI + Full Bunny Workbench)
  const [isHistoryOpen, setIsHistoryOpen] = useState(false);
  const [isProfileOpen, setIsProfileOpen] = useState(false);
  const [isBunnyOpen, setIsBunnyOpen] = useState(false);
  const [sseConnected, setSseConnected] = useState(false);
  const [bunnyOverview, setBunnyOverview] = useState<BunnyOverview | null>(null);
  const [bunnySpaces, setBunnySpaces] = useState<SpaceView[]>([]);
  const [bunnyAssignments, setBunnyAssignments] = useState<AssignmentView[]>([]);
  const [bunnyOutbox, setBunnyOutbox] = useState<OutboxEvent[]>([]);
  const [bunnyLedger, setBunnyLedger] = useState<LedgerOverview | null>(null);
  const [bunnyCandidates, setBunnyCandidates] = useState<CandidateView[]>([]);
  const [bunnyCompaction, setBunnyCompaction] = useState<CompactionStatus | null>(null);
  const [isSettingsOpen, setIsSettingsOpen] = useState(false);
  const [settingsTab, setSettingsTab] = useState<SettingsTab>('general');
  const [isSearchOpen, setIsSearchOpen] = useState(false);
  const [searchSeed, setSearchSeed] = useState('settlement');
  const [isAppsOpen, setIsAppsOpen] = useState(false);
  const [isDocsOpen, setIsDocsOpen] = useState(false);
  const [isIdeasOpen, setIsIdeasOpen] = useState(false);
  const [isShortcutsOpen, setIsShortcutsOpen] = useState(false);

  const openSettings = useCallback((tab: SettingsTab = 'general') => {
    setSettingsTab(tab);
    setIsSettingsOpen(true);
  }, []);

  const loadSessionMessages = useCallback(async (session: SessionInfo) => {
    setActiveSession(session);
    setPermissionMode(session.permission_mode || 'default');
    setIsDemoMode(false);
    setPendingApproval(null);
    try {
      const records = await api.listMessages(session.id);
      setMessages(
        records.map(r => ({
          id: `db-${r.id}`,
          sender: r.role === 'user' ? 'user' : 'assistant',
          text: r.content,
          timestamp: new Date(r.created_ms || Date.now()).toISOString(),
        })),
      );
    } catch {
      setMessages([]);
    }
  }, []);

  const refreshBunny = useCallback(async () => {
    try {
      const [ov, sp, asgn, out, ldg, cands, comp] = await Promise.all([
        api.bunnyOverview(),
        api.bunnySpaces(),
        api.bunnyAssignments(),
        api.bunnyOutbox(30),
        api.bunnyLedger(),
        api.bunnyCandidates(),
        api.bunnyCompactionStatus(18400, 128000),
      ]);
      setBunnyOverview(ov);
      setBunnySpaces(sp);
      setBunnyAssignments(asgn);
      setBunnyOutbox(out);
      setBunnyLedger(ldg);
      setBunnyCandidates(cands);
      setBunnyCompaction(comp);
    } catch {
      // Backwards compatible with Go/Blood servers that do not expose /bunny/*
    }
  }, []);

  const refreshWorkspace = useCallback(async () => {
    try {
      const [mem, entries, verify, tl, scheds, tps, provs, botProf] = await Promise.all([
        api.memoriesOverview(),
        api.auditList(),
        api.auditVerify(),
        api.getTimeline(),
        api.listSchedules(),
        api.listTopics(),
        api.getProviders(),
        api.getBot(),
      ]);
      setMemoryOverview(mem);
      setAuditEntries(entries);
      setAuditReport(verify);
      setTasks(tl.tasks);
      if (tl.chat_session_id) setMainSessionId(tl.chat_session_id);
      setSchedules(scheds);
      setTopics(tps);
      setProviders(provs);
      setBot(botProf);
      setWebSearchEnabled(botProf.web_search);
      setIsOffline(false);
      await refreshBunny();
    } catch {
      setIsOffline(true);
    }
  }, [refreshBunny]);

  const refreshSessions = useCallback(async () => {
    const list = await api.listSessions();
    setSessions(list);
    return list;
  }, []);

  useEffect(() => {
    let cancelled = false;
    async function boot() {
      try {
        const [h, list, tList, sList, eList] = await Promise.all([
          api.health(),
          api.listSessions(),
          api.tools(),
          api.skills(),
          api.extensions(),
        ]);
        if (cancelled) return;
        setHealth(h);
        setIsOffline(false);
        setTools(tList);
        setSkills(sList);
        setExtensions(eList);

        let allSessions = list;
        if (allSessions.length === 0) {
          const created = await api.createSession('主聊天', 'default');
          allSessions = [created];
        }
        if (cancelled) return;
        setSessions(allSessions);
        setMainSessionId(allSessions[0].id);
        await loadSessionMessages(allSessions[0]);
        await refreshWorkspace();
      } catch (err) {
        if (!cancelled) {
          setIsOffline(true);
          showToast({
            type: 'error',
            body: `连接 XGbot 后端失败: ${err instanceof Error ? err.message : String(err)}`,
            uniqueID: 'boot-err',
          });
        }
      }
    }
    void boot();
    return () => {
      cancelled = true;
    };
  }, [loadSessionMessages, refreshWorkspace, showToast]);

  // Live Tokio SSE subscription for L0/L1/L2 Bunny Attention Gate
  useEffect(() => {
    if (!health?.bunny_enabled || typeof EventSource === 'undefined') return;
    const es = new EventSource('/bunny/events');
    es.onopen = () => setSseConnected(true);
    es.onerror = () => setSseConnected(false);
    es.addEventListener('outbox.push', evt => {
      void refreshBunny();
      try {
        const parsed = JSON.parse((evt as MessageEvent).data) as {
          level?: string;
          payload?: {title?: string};
        };
        if (parsed.level === 'l2_interrupt' && parsed.payload?.title) {
          showToast({
            body: `[Bunny L2] ${parsed.payload.title}`,
            uniqueID: `bunny-l2-${Date.now()}`,
          });
        }
      } catch {
        // ignore malformed event
      }
    });
    return () => {
      es.close();
      setSseConnected(false);
    };
  }, [health?.bunny_enabled, refreshBunny, showToast]);

  // Global keyboard shortcuts matching Go web/app.mjs (Ctrl+K, Ctrl+,, Ctrl+/)
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (!(e.ctrlKey || e.metaKey)) return;
      if (e.key.toLowerCase() === 'k') {
        e.preventDefault();
        setIsSearchOpen(true);
      } else if (e.key === ',') {
        e.preventDefault();
        openSettings('general');
      } else if (e.key === '/') {
        e.preventDefault();
        setIsShortcutsOpen(true);
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [openSettings]);

  const handleNewSession = async () => {
    const created = await api.createSession(`新会话 #${sessions.length + 1}`, permissionMode);
    setSessions(prev => [created, ...prev]);
    await loadSessionMessages(created);
    await refreshWorkspace();
    showToast({body: `已创建 ${created.name}`, uniqueID: 'new-sess'});
  };

  const handleReturnMain = async () => {
    const main = sessions.find(s => s.id === mainSessionId) ?? sessions[0];
    if (main) {
      await loadSessionMessages(main);
    } else {
      await handleNewSession();
    }
  };

  const handleDeleteSession = async (id: string) => {
    await api.deleteSession(id);
    const list = await refreshSessions();
    if (activeSession?.id === id && list.length > 0) {
      await loadSessionMessages(list[0]);
    }
    showToast({body: '已删除会话', uniqueID: 'del-sess'});
  };

  const handlePermissionChange = async (mode: string) => {
    setPermissionMode(mode);
    if (!activeSession) return;
    const res = await api.setPermissionMode(activeSession.id, mode);
    setPermissionMode(res.permissionMode);
    await refreshWorkspace();
    showToast({
      body: `权限策略已切换为 ${PERM_SHORT_LABELS[res.permissionMode] ?? res.permissionMode}`,
      uniqueID: 'perm-change',
    });
  };

  const handleSend = async (rawText: string) => {
    const text = rawText.trim();
    if (!text || isSending) return;
    let sess = activeSession;
    if (!sess) {
      sess = await api.createSession('主聊天', permissionMode);
      setSessions(prev => [sess!, ...prev]);
      setActiveSession(sess);
    }

    const userMsg: ChatEntry = {
      id: `u-${Date.now()}`,
      sender: 'user',
      text,
      timestamp: new Date().toISOString(),
    };
    setMessages(prev => [...prev, userMsg]);
    setComposerValue('');
    setAttachedFileName('');
    setIsSending(true);
    try {
      const res = await api.sendPrompt(sess.id, text);
      const wantsChart = /图表|交互|灰度|对比|方案/.test(text);
      setMessages(prev => [
        ...prev,
        {
          id: `a-${Date.now()}`,
          sender: 'assistant',
          text: res.reply,
          timestamp: new Date().toISOString(),
          tools: res.tools,
          showRolloutCard: wantsChart,
          latencyMs: res.latency_ms,
          prefixHash: res.prefix_hash,
        },
      ]);
      await refreshWorkspace();
    } catch (err) {
      showToast({
        type: 'error',
        body: `发送失败: ${err instanceof Error ? err.message : String(err)}`,
        uniqueID: 'send-err',
      });
    } finally {
      setIsSending(false);
    }
  };

  // Interactive Go web/demo.mjs parity playback (parallel read -> grep -> HITL edit approval -> bash -> linked Astryx rollout simulator!)
  const runInteractiveDemo = async () => {
    if (isSending) return;
    setIsDemoMode(true);
    setIsSending(true);
    setPendingApproval(null);

    const now = () => new Date().toISOString();
    const userMsg: ChatEntry = {
      id: `demo-u-${Date.now()}`,
      sender: 'user',
      text: '把 API 的默认请求超时从 15 秒改成 30 秒，再跑一下相关测试。',
      timestamp: now(),
    };
    const asstId = `demo-a-${Date.now()}`;
    const initialTools: ToolCallTrace[] = [
      {name: 'read', target: 'internal/client.go', status: 'running', duration_ms: 0, summary: ''},
      {name: 'read', target: 'internal/config.go', status: 'running', duration_ms: 0, summary: ''},
      {name: 'read', target: 'internal/client_test.go', status: 'running', duration_ms: 0, summary: ''},
    ];
    setMessages([
      userMsg,
      {
        id: asstId,
        sender: 'assistant',
        thinking: '查看客户端和配置文件，定位默认超时，再验证相关测试。',
        text: '正在并行读取客户端与配置源码并检索 `defaultTimeout` 引用…',
        timestamp: now(),
        tools: initialTools,
      },
    ]);

    await new Promise(r => setTimeout(r, 320));
    const afterReadTools: ToolCallTrace[] = [
      {name: 'read', target: 'internal/client.go', status: 'complete', duration_ms: 4, summary: 'loaded'},
      {name: 'read', target: 'internal/config.go', status: 'complete', duration_ms: 3, summary: 'defaultTimeout = 15s'},
      {name: 'read', target: 'internal/client_test.go', status: 'complete', duration_ms: 4, summary: 'loaded'},
      {name: 'grep', target: 'defaultTimeout (pkg/regex)', status: 'complete', duration_ms: 2, summary: '2 matches'},
      {name: 'edit', target: 'internal/config.go', status: 'running', duration_ms: 0, summary: 'awaiting HITL approval'},
    ];
    setMessages(prev =>
      prev.map(m =>
        m.id === asstId
          ? {
              ...m,
              tools: afterReadTools,
              text: '已定位 `internal/config.go` 中的默认超时设置，修改代码前等待你的 **HITL 人工审批**。',
            }
          : m,
      ),
    );

    // Pause for real HITL approval decision
    const decision = await new Promise<'approve' | 'deny'>(resolve => {
      setPendingApproval({
        toolCallId: 'demo-edit-1',
        toolName: 'edit',
        target: 'internal/config.go',
        diffPreview:
          '- const defaultTimeout = 15 * time.Second\n+ const defaultTimeout = 30 * time.Second',
        resolve,
      });
    });
    setPendingApproval(null);

    if (activeSession) {
      void api.confirmTool(activeSession.id, 'demo-edit-1', 'edit', decision).then(() => refreshWorkspace());
    }

    if (decision === 'deny') {
      setMessages(prev =>
        prev.map(m =>
          m.id === asstId
            ? {
                ...m,
                tools: afterReadTools.map(t =>
                  t.name === 'edit' ? {...t, status: 'error', duration_ms: 1, summary: 'denied'} : t,
                ),
                text: '已取消修改并记录到 **SHA-256 审计链**。超时设置仍为 **15 秒**，没有执行测试。',
              }
            : m,
        ),
      );
      setIsSending(false);
      return;
    }

    await new Promise(r => setTimeout(r, 260));
    const finalTools: ToolCallTrace[] = [
      ...afterReadTools.slice(0, 4),
      {name: 'edit', target: 'internal/config.go', status: 'complete', duration_ms: 6, summary: '1 block replaced'},
      {name: 'bash', target: 'go test ./internal/...', status: 'complete', duration_ms: 12, summary: 'PASS (2 tests)'},
    ];
    setMessages(prev =>
      prev.map(m =>
        m.id === asstId
          ? {
              ...m,
              tools: finalTools,
              diffCode:
                '- const defaultTimeout = 15 * time.Second\n+ const defaultTimeout = 30 * time.Second',
              text: '已将 `internal/config.go` 中的默认请求超时改为 **30 秒**，两项客户端测试均已通过，审批决策已写入 **SHA-256 审计账本**。\n\n你可以在下方直接拖动滑块或点击对比条，模拟不同灰度发布批次（状态自动通过 Blood 乐观锁 CAS 持久化，并支持导出 CSV 或回填草稿追问）：',
              showRolloutCard: true,
              latencyMs: 24,
              prefixHash: activeSession?.prefix_hash || '40720728',
            }
          : m,
      ),
    );
    setIsSending(false);
  };

  const handleExportChat = () => {
    const lines = messages.map(
      m => `## ${m.sender === 'user' ? 'User' : bot.name} (${m.timestamp})\n\n${m.text}\n`,
    );
    const blob = new Blob([`# ${activeSession?.name ?? 'XGbot Chat'}\n\n${lines.join('\n')}`], {
      type: 'text/markdown;charset=utf-8',
    });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = `${(activeSession?.name ?? 'xgbot-chat').replace(/\s+/g, '-')}.md`;
    a.click();
    URL.revokeObjectURL(url);
    showToast({body: '已导出当前会话 Markdown', uniqueID: 'export-md'});
  };

  const handleFileAttach = (e: ChangeEvent<HTMLInputElement>) => {
    const file = e.target.files?.[0];
    if (!file) return;
    const reader = new FileReader();
    reader.onload = () => {
      const content = String(reader.result ?? '').slice(0, 2000);
      setAttachedFileName(file.name);
      setComposerValue(prev => `${prev}${prev ? '\n\n' : ''}参考文件 \`${file.name}\`:\n\`\`\`\n${content}\n\`\`\``);
      showToast({body: `已插入文件 ${file.name}`, uniqueID: 'attach-ok'});
    };
    reader.readAsText(file);
    e.target.value = '';
  };

  const sessionDocs = messages
    .filter(m => m.showRolloutCard || m.diffCode)
    .map((m, idx) => ({
      title: m.showRolloutCard ? '灰度批处理与超时模拟卡片' : `代码变更补丁 #${idx + 1}`,
      summary: m.text.slice(0, 80),
    }));

  return (
    <VStack style={rootStyle}>
      <Layout
        height="fill"
        header={
          <Toolbar
            label="XGbot 顶部栏"
            dividers={['bottom']}
            startContent={
              <HStack gap={2} vAlign="center">
                <Button
                  label="历史"
                  size="sm"
                  variant="ghost"
                  icon={<Icon icon={Bars3Icon} size="sm" />}
                  onClick={() => setIsHistoryOpen(true)}
                />
                <Text type="label" weight="semibold">
                  {activeSession?.name ?? '新会话'}
                </Text>
              </HStack>
            }
            endContent={
              <HStack gap={2} vAlign="center">
                <Button
                  label={`Bunny 协调台${
                    bunnyOutbox.filter(e => !e.acknowledged && e.level === 'l2_interrupt').length > 0
                      ? ` (${bunnyOutbox.filter(e => !e.acknowledged && e.level === 'l2_interrupt').length})`
                      : ''
                  }`}
                  size="sm"
                  variant="secondary"
                  icon={<Icon icon={SparklesIcon} size="sm" />}
                  onClick={() => {
                    setIsBunnyOpen(true);
                    void refreshBunny();
                  }}
                />
                <Button
                  label={`${bot.name} ▾`}
                  size="sm"
                  variant="secondary"
                  icon={
                    <HStack gap={1} vAlign="center">
                      <StatusDot
                        variant={isOffline ? 'error' : 'success'}
                        label={isOffline ? '已断开' : '已连接'}
                      />
                      <Avatar name={bot.name} size="sm" />
                    </HStack>
                  }
                  onClick={() => setIsProfileOpen(true)}
                />
                <Button
                  label="主聊天"
                  size="sm"
                  variant="ghost"
                  icon={<Icon icon={ChatBubbleLeftRightIcon} size="sm" />}
                  onClick={() => void handleReturnMain()}
                />
                <DropdownMenu
                  button={{
                    label: '更多',
                    variant: 'ghost',
                    size: 'sm',
                    isIconOnly: true,
                    icon: <Icon icon={EllipsisHorizontalIcon} size="sm" />,
                  }}
                  items={[
                    {
                      label: '搜索聊天 (Ctrl K)',
                      onClick: () => setIsSearchOpen(true),
                    },
                    {
                      label: '文档',
                      onClick: () => setIsDocsOpen(true),
                    },
                    {
                      label: '灵感',
                      onClick: () => setIsIdeasOpen(true),
                    },
                    {
                      label: '工具与应用',
                      onClick: () => setIsAppsOpen(true),
                    },
                    {
                      label: '导出聊天',
                      onClick: handleExportChat,
                    },
                    {type: 'divider'},
                    {
                      label: '键盘快捷键 (Ctrl /)',
                      onClick: () => setIsShortcutsOpen(true),
                    },
                    {
                      label: '长期记忆',
                      onClick: () => openSettings('memory'),
                    },
                    {
                      label: '设置 (Ctrl ,)',
                      onClick: () => openSettings('general'),
                    },
                    {
                      label: themeSlug === 'gothic' ? '切换浅色主题 (Neutral)' : '切换深色主题 (Gothic)',
                      onClick: onToggleTheme,
                    },
                  ]}
                />
              </HStack>
            }
          />
        }
        content={
          <LayoutContent role="main" padding={0}>
            <VisuallyHidden as="h1">XGbot Personal Agent Workbench</VisuallyHidden>
            <VStack height="100%">
              {isOffline && (
                <Banner
                  status="error"
                  container="section"
                  title="服务连接已断开，请确认 Blood 本地服务正在运行。"
                />
              )}

              <ChatLayout
                density="spacious"
                style={chatLayoutStyle}
                composer={
                  <VStack gap={2}>
                    {pendingApproval && (
                      <Banner
                        status="warning"
                        title={`等待人工审批：${pendingApproval.toolName} (${pendingApproval.target})`}
                        description="Blood 两阶段审批网关已暂停执行，请确认下方补丁后再继续。"
                        endContent={
                          <HStack gap={2}>
                            <Button
                              label="拒绝"
                              size="sm"
                              variant="secondary"
                              icon={<Icon icon={XMarkIcon} size="sm" />}
                              onClick={() => pendingApproval.resolve('deny')}
                            />
                            <Button
                              label="允许本次"
                              size="sm"
                              variant="primary"
                              icon={<Icon icon={CheckIcon} size="sm" />}
                              onClick={() => pendingApproval.resolve('approve')}
                            />
                          </HStack>
                        }>
                        <CodeBlock language="diff" code={pendingApproval.diffPreview} />
                      </Banner>
                    )}

                    {isDemoMode && (
                      <HStack gap={2} vAlign="center" hAlign="center">
                        <Badge label="本地交互演示" variant="blue" />
                        <Button
                          label="重新播放"
                          size="sm"
                          variant="ghost"
                          icon={<Icon icon={ArrowPathIcon} size="sm" />}
                          onClick={() => void runInteractiveDemo()}
                        />
                        <Button
                          label="返回主聊天"
                          size="sm"
                          variant="ghost"
                          onClick={() => void handleReturnMain()}
                        />
                      </HStack>
                    )}

                    <input
                      ref={fileInputRef}
                      type="file"
                      accept="text/*,.md,.txt,.json,.go,.mjs,.js,.ts,.py,.rs,.blood,.toml,.yaml,.yml,.sql,.csv,.log"
                      style={hiddenFileInputStyle}
                      onChange={handleFileAttach}
                    />

                    <ChatComposer
                      value={composerValue}
                      onChange={setComposerValue}
                      isDisabled={isSending}
                      onSubmit={val => void handleSend(val)}
                      placeholder="消息（支持 /btw 隔离支线提问、/grep 关键词 SIMD 搜索，或 Ctrl+K 检索历史）"
                      input={<ChatComposerInput />}
                      drawer={
                        isToolsBarOpen ? (
                          <HStack gap={2} vAlign="center" wrap="wrap">
                            <Button
                              label="插入文件"
                              size="sm"
                              variant="ghost"
                              icon={<Icon icon={PaperClipIcon} size="sm" />}
                              onClick={() => fileInputRef.current?.click()}
                            />
                            <Button
                              label="/btw 支线"
                              size="sm"
                              variant="ghost"
                              icon={<Icon icon={SparklesIcon} size="sm" />}
                              onClick={() => setComposerValue(prev => (prev.startsWith('/btw ') ? prev : `/btw ${prev}`))}
                            />
                            <Switch
                              label="联网搜索"
                              size="sm"
                              value={webSearchEnabled}
                              onChange={setWebSearchEnabled}
                            />
                            <DropdownMenu
                              button={{
                                label: PERM_SHORT_LABELS[permissionMode] ?? permissionMode,
                                variant: 'ghost',
                                size: 'sm',
                                icon: <Icon icon={ShieldCheckIcon} size="sm" />,
                              }}
                              items={[
                                {
                                  label: '智能默认 (default)',
                                  onClick: () => void handlePermissionChange('default'),
                                },
                                {
                                  label: '严格审批 (strict)',
                                  onClick: () => void handlePermissionChange('strict'),
                                },
                                {
                                  label: '极速自主 (yolo)',
                                  onClick: () => void handlePermissionChange('yolo'),
                                },
                              ]}
                            />
                            <DropdownMenu
                              button={{
                                label: `${providers?.active_model ?? health?.model ?? 'deepseek-flash'} · ${providers?.thinking_effort ?? 'medium'}`,
                                variant: 'ghost',
                                size: 'sm',
                                icon: <Icon icon={SparklesIcon} size="sm" />,
                              }}
                              items={(providers?.providers ?? []).flatMap(p =>
                                p.models.map(m => ({
                                  label: `${p.label} / ${m}`,
                                  onClick: () =>
                                    void api
                                      .setActiveProvider(
                                        p.id,
                                        m,
                                        providers?.thinking_effort ?? 'medium',
                                      )
                                      .then(next => {
                                        setProviders(next);
                                        showToast({
                                          body: `已切换模型为 ${p.label} / ${m}`,
                                          uniqueID: 'model-sw',
                                        });
                                      }),
                                })),
                              )}
                            />
                            <Button
                              label="会话目录"
                              size="sm"
                              variant="ghost"
                              icon={<Icon icon={QueueListIcon} size="sm" />}
                              onClick={() =>
                                showToast({
                                  body: `当前会话共 ${messages.length} 条消息 · WAL 双列 FTS5 已索引`,
                                  uniqueID: 'outline',
                                })
                              }
                            />
                            {attachedFileName && <Token label={`📎 ${attachedFileName}`} />}
                          </HStack>
                        ) : undefined
                      }
                      headerActions={
                        <Button
                          label="附件与工具"
                          size="sm"
                          variant="ghost"
                          icon={<Icon icon={PlusIcon} size="sm" />}
                          isIconOnly
                          onClick={() => setIsToolsBarOpen(v => !v)}
                        />
                      }
                      headerContext={
                        <HStack gap={2} vAlign="center">
                          <Token
                            label={
                              health?.bunny_enabled
                                ? health?.engine?.startsWith('blood')
                                  ? 'Blood · Vec Arena · Bunny'
                                  : 'Tokio · Vec Arena · Bunny'
                                : health?.engine?.startsWith('rust')
                                  ? 'Rust Ultra Zero-GC'
                                  : 'Blood Zero-GC'
                            }
                          />
                          <Text type="supporting" color="secondary">
                            {auditReport?.valid
                              ? `Audit OK (${auditReport.count})`
                              : 'FTS5 Online'}
                          </Text>
                        </HStack>
                      }
                    />
                  </VStack>
                }>
                <ChatMessageList>
                  {messages.length === 0 ? (
                    <VStack gap={4} style={welcomeContainerStyle}>
                      <VStack gap={2}>
                        <Timestamp value={new Date().toISOString()} format="time" />
                        <Heading level={1} accessibilityLevel={2}>
                          你好，我是 {bot.name}。
                        </Heading>
                        <Text type="body" color="secondary">
                          {bot.greeting}
                        </Text>
                        <HStack gap={2} wrap="wrap">
                          <Token
                            label={
                              health?.bunny_enabled
                                ? health?.engine?.startsWith('blood')
                                  ? 'Blood 0.0.22 · Vec Arena · Bunny'
                                  : 'Rust Tokio · Vec Arena · Bunny'
                                : health?.engine?.startsWith('rust')
                                  ? 'Rust Ultra Zero-GC'
                                  : 'Blood 0.0.22 Zero-GC'
                            }
                          />
                          <Token label="SQLite WAL 双列 FTS5" />
                          <Token
                            label={
                              health?.engine?.startsWith('blood')
                                ? '4× pkg/verify Formal Verified'
                                : '4× BFS Formal Verified'
                            }
                          />
                        </HStack>
                      </VStack>

                      <VStack gap={2}>
                        {WELCOME_SUGGESTIONS.map(item => (
                          <ClickableCard
                            key={item.label}
                            label={item.label}
                            variant="muted"
                            padding={3}
                            onClick={() => void handleSend(item.prompt)}>
                            <Text type="label" weight="semibold">
                              {item.label}
                            </Text>
                          </ClickableCard>
                        ))}
                        <ClickableCard
                          label="体验工具调用与交互卡片"
                          variant="default"
                          padding={3}
                          onClick={() => void runInteractiveDemo()}>
                          <HStack gap={2} vAlign="center">
                            <Icon icon={PlayIcon} size="md" color="primary" />
                            <VStack gap={0}>
                              <Text type="label" weight="semibold">
                                体验工具调用与交互卡片
                              </Text>
                              <Text type="supporting" color="secondary">
                                完整演示并行 read / grep、HITL 人工审批、bash 测试与联动模拟卡片
                              </Text>
                            </VStack>
                          </HStack>
                        </ClickableCard>
                      </VStack>
                    </VStack>
                  ) : (
                    <>
                      <ChatSystemMessage variant="divider">
                        {health
                          ? `${health.engine} · ${providers?.active_provider ?? health.provider}/${providers?.active_model ?? health.model} · FTS5 + SHA-256`
                          : 'XGbot Blood Zero-GC'}
                      </ChatSystemMessage>
                      {messages.map(msg => (
                        <ChatMessage
                          key={msg.id}
                          sender={msg.sender}
                          avatar={
                            msg.sender === 'assistant' ? (
                              <Avatar name={bot.name} size="md" />
                            ) : undefined
                          }>
                          {msg.thinking && (
                            <Card variant="muted" padding={2}>
                              <Text type="supporting" color="secondary">
                                思考过程：{msg.thinking}
                              </Text>
                            </Card>
                          )}
                          {msg.tools && msg.tools.length > 0 && (
                            <ChatToolCalls
                              defaultIsExpanded
                              calls={msg.tools.map(t => ({
                                name: t.name,
                                target: t.target,
                                status: t.status,
                                duration: `${t.duration_ms}ms`,
                              }))}
                            />
                          )}
                          {msg.diffCode && (
                            <CodeBlock
                              title="internal/config.go"
                              language="diff"
                              code={msg.diffCode}
                            />
                          )}
                          <ChatMessageBubble
                            variant={msg.sender === 'assistant' ? 'ghost' : undefined}
                            metadata={
                              <ChatMessageMetadata
                                timestamp={<Timestamp value={msg.timestamp} format="time" />}
                                footer={
                                  msg.latencyMs != null ? (
                                    <Text type="supporting" color="secondary">
                                      Blood {msg.latencyMs}ms · prefix{' '}
                                      {msg.prefixHash?.slice(0, 8)}
                                    </Text>
                                  ) : undefined
                                }
                              />
                            }>
                            <Markdown density="compact">{msg.text}</Markdown>
                          </ChatMessageBubble>
                          {msg.showRolloutCard && (
                            <InteractiveRolloutCard
                              sessionId={activeSession?.id}
                              onFillDraft={draft => {
                                setComposerValue(draft);
                                showToast({body: '已将当前方案参数填入输入框', uniqueID: 'fill'});
                              }}
                              onFollowUp={prompt => void handleSend(prompt)}
                            />
                          )}
                        </ChatMessage>
                      ))}
                    </>
                  )}
                </ChatMessageList>
              </ChatLayout>
            </VStack>
          </LayoutContent>
        }
      />

      {/* Left History Sidebar Drawer (Go aside#sidebar parity) */}
      <HistoryDrawer
        isOpen={isHistoryOpen}
        onOpenChange={setIsHistoryOpen}
        sessions={sessions}
        activeSessionId={activeSession?.id}
        mainSessionId={mainSessionId}
        onSelectSession={s => void loadSessionMessages(s)}
        onNewSession={() => void handleNewSession()}
        onReturnMain={() => void handleReturnMain()}
        onRefresh={() => void refreshSessions()}
        onDeleteSession={id => void handleDeleteSession(id)}
      />

      {/* Right Bot Profile & Tasks Drawer (Go aside#profile parity) */}
      <BotProfileDrawer
        isOpen={isProfileOpen}
        onOpenChange={setIsProfileOpen}
        bot={bot}
        health={health}
        providers={providers}
        permissionMode={permissionMode}
        tasks={tasks}
        schedules={schedules}
        topics={topics}
        auditReport={auditReport}
        toolsCount={tools.length}
        skillsCount={skills.length}
        onCreateTask={async title => {
          const task = await api.createTask(title);
          const list = await refreshSessions();
          await refreshWorkspace();
          const target = list.find(s => s.id === task.session_id);
          if (target) await loadSessionMessages(target);
          showToast({body: `已创建任务会话：${task.title}`, uniqueID: 'new-task'});
        }}
        onOpenTaskSession={sid => {
          const found = sessions.find(s => s.id === sid);
          if (found) void loadSessionMessages(found);
        }}
        onCreateSchedule={async (name, cron, prompt) => {
          await api.createSchedule(name, cron, prompt);
          await refreshWorkspace();
          showToast({body: `已添加定时计划：${name}`, uniqueID: 'new-sched'});
        }}
        onDeleteSchedule={async id => {
          await api.deleteSchedule(id);
          await refreshWorkspace();
          showToast({body: '已删除定时计划', uniqueID: 'del-sched'});
        }}
        onExtractTopics={async () => {
          const list = await api.extractTopics();
          setTopics(list);
          showToast({body: `已归纳 ${list.length} 个主题`, uniqueID: 'topics-ok'});
        }}
        onOpenTopicQuery={q => {
          setSearchSeed(q);
          setIsSearchOpen(true);
        }}
        onOpenSettings={openSettings}
      />

      {/* Full MiniMax Bunny Persistence & Attention Harness Drawer */}
      <BunnyDrawer
        isOpen={isBunnyOpen}
        onOpenChange={setIsBunnyOpen}
        sseConnected={sseConnected}
        overview={bunnyOverview}
        spaces={bunnySpaces}
        assignments={bunnyAssignments}
        outbox={bunnyOutbox}
        ledger={bunnyLedger}
        candidates={bunnyCandidates}
        compaction={bunnyCompaction}
        onRefresh={refreshBunny}
      />

      {/* Go Account Menu Modals */}
      <SettingsDialog
        isOpen={isSettingsOpen}
        activeTab={settingsTab}
        onTabChange={setSettingsTab}
        onOpenChange={setIsSettingsOpen}
        themeSlug={themeSlug}
        onToggleTheme={onToggleTheme}
        bot={bot}
        onSaveBot={async next => {
          const saved = await api.putBot(next);
          setBot(saved);
          setWebSearchEnabled(saved.web_search);
          await refreshWorkspace();
        }}
        providers={providers}
        onSelectProvider={async (prov, mod, eff) => {
          const next = await api.setActiveProvider(prov, mod, eff);
          setProviders(next);
          await refreshWorkspace();
          showToast({body: `已切换至 ${prov}/${mod} (${eff})`, uniqueID: 'prov-ok'});
        }}
        permissionMode={permissionMode}
        onChangePermissionMode={handlePermissionChange}
        memoryOverview={memoryOverview}
        onRefreshAll={refreshWorkspace}
        auditEntries={auditEntries}
        auditReport={auditReport}
      />

      <SearchDialog
        isOpen={isSearchOpen}
        initialQuery={searchSeed}
        onOpenChange={setIsSearchOpen}
        onJumpSession={sid => {
          const found = sessions.find(s => s.id === sid);
          if (found) void loadSessionMessages(found);
        }}
      />

      <AppsDialog
        isOpen={isAppsOpen}
        onOpenChange={setIsAppsOpen}
        tools={tools}
        skills={skills}
        extensions={extensions}
      />

      <DocumentsDialog
        isOpen={isDocsOpen}
        onOpenChange={setIsDocsOpen}
        documents={sessionDocs}
        onRunDemo={() => void runInteractiveDemo()}
      />

      <IdeasDialog
        isOpen={isIdeasOpen}
        onOpenChange={setIsIdeasOpen}
        onPickPrompt={prompt => {
          setComposerValue(prompt);
          showToast({body: '已填入灵感模板，按回车即可发送', uniqueID: 'idea'});
        }}
      />

      <ShortcutsDialog isOpen={isShortcutsOpen} onOpenChange={setIsShortcutsOpen} />
    </VStack>
  );
}
