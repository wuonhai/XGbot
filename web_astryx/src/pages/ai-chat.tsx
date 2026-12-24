import {useCallback, useEffect, useRef, useState, type CSSProperties} from 'react';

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
import {Card} from '@astryxdesign/core/Card';
import {ClickableCard} from '@astryxdesign/core/ClickableCard';
import {Section} from '@astryxdesign/core/Section';
import {Markdown} from '@astryxdesign/core/Markdown';
import {CodeBlock} from '@astryxdesign/core/CodeBlock';
import {Timestamp} from '@astryxdesign/core/Timestamp';
import {Token} from '@astryxdesign/core/Token';
import {Button} from '@astryxdesign/core/Button';
import {Icon} from '@astryxdesign/core/Icon';
import {Dialog, DialogHeader} from '@astryxdesign/core/Dialog';
import {DropdownMenu} from '@astryxdesign/core/DropdownMenu';
import {Toolbar} from '@astryxdesign/core/Toolbar';
import {TextInput} from '@astryxdesign/core/TextInput';
import {
  SegmentedControl,
  SegmentedControlItem,
} from '@astryxdesign/core/SegmentedControl';
import {useResizable, ResizeHandle} from '@astryxdesign/core/Resizable';
import {rtlStyles} from '@astryxdesign/core/utils';
import {useToast} from '@astryxdesign/core/Toast';
import {useClipboard} from '@astryxdesign/core/hooks';
import {VisuallyHidden} from '@astryxdesign/core/VisuallyHidden';

import {
  MagnifyingGlassIcon,
  ClipboardDocumentIcon,
  XMarkIcon,
  ChevronRightIcon,
  ShieldCheckIcon,
  CpuChipIcon,
  MoonIcon,
  SunIcon,
  PlusIcon,
  CommandLineIcon,
  SparklesIcon,
  TrashIcon,
} from '@heroicons/react/24/outline';

import {
  api,
  type AuditEntry,
  type AuditVerifyReport,
  type GrepMatch,
  type HealthResponse,
  type MemoryTopic,
  type SessionInfo,
  type ToolCallTrace,
  type TranscriptHit,
} from '../api';

const MOBILE_MAX_WIDTH = 767;

const rootStyle: CSSProperties = {
  height: '100dvh',
  width: '100%',
  containerType: 'inline-size',
  containerName: 'workbench',
};
const chatColumnStyle: CSSProperties = {
  flex: 1,
  width: '100%',
  minWidth: 0,
  height: '100%',
};
const chatLayoutStyle: CSSProperties = {
  flex: 1,
  minHeight: 0,
};
const inspectorScrollStyle: CSSProperties = {
  flex: 1,
  overflowY: 'auto',
};

const panelWidthVar = (size: number | string): CSSProperties =>
  ({
    '--inspector-panel-width': typeof size === 'number' ? `${size}px` : size,
  }) as CSSProperties;

const WORKBENCH_CSS = `
.xg-resize-handle {
  display: flex;
}
.xg-chat-beside-handle {
  padding-inline-end: var(--spacing-2);
}
.xg-inspector-panel {
  overflow: hidden;
  display: flex;
  flex-direction: column;
  width: var(--inspector-panel-width);
  flex-shrink: 0;
}
@container workbench (max-width: ${MOBILE_MAX_WIDTH}px) {
  .xg-resize-handle {
    display: none;
  }
  .xg-chat-beside-handle {
    padding-inline-end: 0;
  }
  .xg-inspector-panel {
    display: none;
    width: 100%;
    flex-shrink: 1;
  }
}
`;

interface ChatEntry {
  id: string;
  sender: 'user' | 'assistant';
  text: string;
  timestamp: string;
  tools?: ToolCallTrace[];
  latencyMs?: number;
  prefixHash?: string;
}

type InspectorTab = 'fts' | 'grep' | 'memory' | 'audit';

interface Props {
  themeSlug: string;
  onToggleTheme: () => void;
}

export default function XgbotAstryxWorkbench({themeSlug, onToggleTheme}: Props) {
  const showToast = useToast();
  const {copy} = useClipboard({announce: 'Copied'});
  const rootRef = useRef<HTMLElement>(null);

  const [health, setHealth] = useState<HealthResponse | null>(null);
  const [sessions, setSessions] = useState<SessionInfo[]>([]);
  const [activeSession, setActiveSession] = useState<SessionInfo | null>(null);
  const [permissionMode, setPermissionMode] = useState<string>('default');
  const [composerValue, setComposerValue] = useState<string>('');
  const [isSending, setIsSending] = useState<boolean>(false);

  const [messages, setMessages] = useState<ChatEntry[]>([
    {
      id: 'welcome',
      sender: 'assistant',
      text: `欢迎使用 **XGbot · Blood Zero-GC + Meta Astryx Workbench**。

- **零 GC 原生内核**：基于 Blood 0.0.22（线性类型 + \`@budget(max_heap_allocs: 0)\` + 代际引用安全）
- **O(log N) 历史检索**：\`pkg/bsqlite\` FTS5 倒排索引替代线性 JSONL 扫描
- **形式化验证**：\`pkg/verify\` 穷尽证明 HITL 审批状态机与 14 天记忆墓碑防复活不变量
- **Meta Astryx UI**：基于 \`@astryxdesign/core\` 与 Neutral / Gothic 主题体系，零手写样式覆盖

试试直接输入问题，或输入 \`/grep PrefixGuard\` 触发 Blood SIMD 正则搜索。`,
      timestamp: new Date().toISOString(),
      tools: [
        {
          name: 'verify',
          target: 'TurnHitlModel + TombstoneModel',
          status: 'complete',
          duration_ms: 1,
          summary: 'Proof.Proved (exhaustive)',
        },
        {
          name: 'search_transcripts',
          target: 'bsqlite FTS5 index ready',
          status: 'complete',
          duration_ms: 0,
          summary: 'O(log N) inverted index online',
        },
      ],
    },
  ]);

  // Inspector panel state
  const [isInspectorOpen, setIsInspectorOpen] = useState<boolean>(true);
  const [isInspectorDialogOpen, setIsInspectorDialogOpen] = useState<boolean>(false);
  const [inspectorTab, setInspectorTab] = useState<InspectorTab>('fts');

  // FTS5 search state
  const [ftsQuery, setFtsQuery] = useState<string>('settlement');
  const [ftsHits, setFtsHits] = useState<TranscriptHit[]>([]);
  const [ftsUs, setFtsUs] = useState<number | null>(null);

  // Grep state
  const [grepQuery, setGrepQuery] = useState<string>('PrefixGuard');
  const [grepMatches, setGrepMatches] = useState<GrepMatch[]>([]);
  const [grepUs, setGrepUs] = useState<number | null>(null);

  // Memory state
  const [memoryTopics, setMemoryTopics] = useState<MemoryTopic[]>([]);
  const [memHint, setMemHint] = useState<string>('architecture');
  const [memStmt, setMemStmt] = useState<string>('');

  // Audit state
  const [auditEntries, setAuditEntries] = useState<AuditEntry[]>([]);
  const [auditReport, setAuditReport] = useState<AuditVerifyReport | null>(null);

  const inspectorResize = useResizable({
    defaultSize: 480,
    minSize: 360,
    maxSize: 760,
    autoSaveId: 'xgbot-astryx-inspector',
  });

  const refreshAuditAndMemory = useCallback(async () => {
    try {
      const [mem, entries, verify] = await Promise.all([
        api.memoriesOverview(),
        api.auditList(),
        api.auditVerify(),
      ]);
      setMemoryTopics(mem.topics);
      setAuditEntries(entries);
      setAuditReport(verify);
    } catch {
      // Backend might be restarting; toast only on explicit user actions
    }
  }, []);

  useEffect(() => {
    let cancelled = false;
    async function boot() {
      try {
        const [h, list] = await Promise.all([api.health(), api.listSessions()]);
        if (cancelled) return;
        setHealth(h);
        let currentList = list;
        if (currentList.length === 0) {
          const created = await api.createSession('Blood 工作台主会话', 'default');
          currentList = [created];
        }
        if (cancelled) return;
        setSessions(currentList);
        setActiveSession(currentList[0]);
        setPermissionMode(currentList[0].permission_mode || 'default');
        await refreshAuditAndMemory();
      } catch (err) {
        if (!cancelled) {
          showToast({
            type: 'error',
            body: `连接 Blood 后端失败: ${err instanceof Error ? err.message : String(err)}`,
            uniqueID: 'boot-err',
          });
        }
      }
    }
    void boot();
    return () => {
      cancelled = true;
    };
  }, [refreshAuditAndMemory, showToast]);

  const openInspector = (tab?: InspectorTab) => {
    if (tab) setInspectorTab(tab);
    const width = rootRef.current?.offsetWidth ?? Infinity;
    if (width <= MOBILE_MAX_WIDTH) {
      setIsInspectorDialogOpen(true);
    } else {
      setIsInspectorOpen(true);
    }
  };

  const handleNewSession = async () => {
    try {
      const created = await api.createSession(`会话 #${sessions.length + 1}`, permissionMode);
      setSessions(prev => [created, ...prev]);
      setActiveSession(created);
      await refreshAuditAndMemory();
      showToast({body: `已创建会话 ${created.name}`, uniqueID: 'new-sess'});
    } catch (err) {
      showToast({
        type: 'error',
        body: `创建会话失败: ${err instanceof Error ? err.message : String(err)}`,
        uniqueID: 'new-sess-err',
      });
    }
  };

  const handlePermissionChange = async (mode: string) => {
    setPermissionMode(mode);
    if (!activeSession) return;
    try {
      const res = await api.setPermissionMode(activeSession.id, mode);
      setPermissionMode(res.permissionMode);
      await refreshAuditAndMemory();
      showToast({
        body: `权限模式已切换为 ${res.permissionMode}`,
        uniqueID: 'perm-mode',
      });
    } catch (err) {
      showToast({
        type: 'error',
        body: `切换权限模式失败: ${err instanceof Error ? err.message : String(err)}`,
        uniqueID: 'perm-err',
      });
    }
  };

  const handleSend = async (rawText: string) => {
    const text = rawText.trim();
    if (!text || isSending) return;
    let sess = activeSession;
    if (!sess) {
      sess = await api.createSession('Blood 工作台主会话', permissionMode);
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
    setIsSending(true);
    try {
      const res = await api.sendPrompt(sess.id, text);
      setMessages(prev => [
        ...prev,
        {
          id: `a-${Date.now()}`,
          sender: 'assistant',
          text: res.reply,
          timestamp: new Date().toISOString(),
          tools: res.tools,
          latencyMs: res.latency_ms,
          prefixHash: res.prefix_hash,
        },
      ]);
      if (res.hits.length > 0) {
        setFtsHits(res.hits);
      }
      await refreshAuditAndMemory();
    } catch (err) {
      showToast({
        type: 'error',
        body: `请求失败: ${err instanceof Error ? err.message : String(err)}`,
        uniqueID: 'send-err',
      });
    } finally {
      setIsSending(false);
    }
  };

  const runFtsSearch = async () => {
    if (!ftsQuery.trim()) return;
    try {
      const res = await api.searchTranscripts(ftsQuery.trim(), 12);
      setFtsHits(res.hits);
      setFtsUs(res.elapsed_us);
    } catch (err) {
      showToast({
        type: 'error',
        body: `FTS5 检索失败: ${err instanceof Error ? err.message : String(err)}`,
        uniqueID: 'fts-err',
      });
    }
  };

  const runGrep = async () => {
    if (!grepQuery.trim()) return;
    try {
      const res = await api.grepWorkspace(grepQuery.trim());
      setGrepMatches(res.matches);
      setGrepUs(res.elapsed_us);
    } catch (err) {
      showToast({
        type: 'error',
        body: `Grep 失败: ${err instanceof Error ? err.message : String(err)}`,
        uniqueID: 'grep-err',
      });
    }
  };

  const handleAddMemory = async () => {
    if (!memStmt.trim()) return;
    try {
      await api.addMemoryInbox(memHint.trim() || 'general', memStmt.trim());
      await api.consolidateMemories();
      setMemStmt('');
      await refreshAuditAndMemory();
      showToast({body: '已写入两阶段长期记忆并完成整理', uniqueID: 'mem-add'});
    } catch (err) {
      showToast({
        type: 'error',
        body: `写入记忆失败: ${err instanceof Error ? err.message : String(err)}`,
        uniqueID: 'mem-err',
      });
    }
  };

  const handleForgetMemory = async (slug: string) => {
    try {
      await api.forgetMemory(slug);
      await refreshAuditAndMemory();
      showToast({
        body: `已对 ${slug} 建立 14 天防复活墓碑`,
        uniqueID: 'mem-forget',
      });
    } catch (err) {
      showToast({
        type: 'error',
        body: `遗忘失败: ${err instanceof Error ? err.message : String(err)}`,
        uniqueID: 'mem-forget-err',
      });
    }
  };

  const inspectorBody = (
    <Section variant="transparent" style={inspectorScrollStyle}>
      <VStack gap={3}>
        <SegmentedControl
          label="Inspector panels"
          value={inspectorTab}
          size="sm"
          layout="fill"
          onChange={v => setInspectorTab(v as InspectorTab)}>
          <SegmentedControlItem value="fts" label="FTS5 检索" />
          <SegmentedControlItem value="grep" label="SIMD Grep" />
          <SegmentedControlItem value="memory" label="记忆墓碑" />
          <SegmentedControlItem value="audit" label="SHA256 审计" />
        </SegmentedControl>

        {inspectorTab === 'fts' && (
          <VStack gap={3}>
            <HStack gap={2} vAlign="end">
              <StackItem size="fill">
                <TextInput
                  label="FTS5 历史对话检索"
                  placeholder="输入关键词，例如 settlement 或 Blood..."
                  value={ftsQuery}
                  onChange={v => setFtsQuery(v)}
                  onEnter={() => void runFtsSearch()}
                  size="sm"
                />
              </StackItem>
              <Button
                label="检索"
                size="sm"
                variant="primary"
                icon={<Icon icon={MagnifyingGlassIcon} size="sm" />}
                onClick={() => void runFtsSearch()}
              />
            </HStack>
            <HStack gap={2} vAlign="center">
              <Badge
                label={ftsUs != null ? `${ftsUs} µs` : 'O(log N) Ready'}
                variant="success"
              />
              <Text type="supporting" color="secondary">
                bsqlite FTS5 倒排索引 · 命中 {ftsHits.length} 条
              </Text>
            </HStack>
            <VStack gap={2}>
              {ftsHits.length === 0 ? (
                <Text type="supporting" color="secondary">
                  暂无命中结果。点击“检索”或在左侧发送对话自动建立 FTS5 索引。
                </Text>
              ) : (
                ftsHits.map((h, idx) => (
                  <Card key={`${h.session_id}-${idx}`} variant="muted" padding={3}>
                    <VStack gap={1}>
                      <HStack gap={2} vAlign="center">
                        <Token label={h.role} />
                        <Text type="supporting" color="secondary">
                          {h.session_id}
                        </Text>
                      </HStack>
                      <Text type="body">{h.snippet}</Text>
                    </VStack>
                  </Card>
                ))
              )}
            </VStack>
          </VStack>
        )}

        {inspectorTab === 'grep' && (
          <VStack gap={3}>
            <HStack gap={2} vAlign="end">
              <StackItem size="fill">
                <TextInput
                  label="工作区正则搜索 (pkg/walk + pkg/regex)"
                  placeholder="输入正则，例如 PrefixGuard 或 @budget"
                  value={grepQuery}
                  onChange={v => setGrepQuery(v)}
                  onEnter={() => void runGrep()}
                  size="sm"
                />
              </StackItem>
              <Button
                label="搜索"
                size="sm"
                variant="primary"
                icon={<Icon icon={CommandLineIcon} size="sm" />}
                onClick={() => void runGrep()}
              />
            </HStack>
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
              {grepMatches.slice(0, 20).map((m, idx) => (
                <Card key={`${m.path}-${m.line}-${idx}`} variant="muted" padding={2}>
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

        {inspectorTab === 'memory' && (
          <VStack gap={3}>
            <TextInput
              label="主题标签 (slug)"
              value={memHint}
              onChange={v => setMemHint(v)}
              size="sm"
            />
            <HStack gap={2} vAlign="end">
              <StackItem size="fill">
                <TextInput
                  label="记录新记忆事实"
                  placeholder="例如：偏好 Blood 零 GC + Meta Astryx 前端"
                  value={memStmt}
                  onChange={v => setMemStmt(v)}
                  onEnter={() => void handleAddMemory()}
                  size="sm"
                />
              </StackItem>
              <Button
                label="保存并整理"
                size="sm"
                variant="primary"
                icon={<Icon icon={SparklesIcon} size="sm" />}
                onClick={() => void handleAddMemory()}
              />
            </HStack>
            <HStack gap={2} vAlign="center">
              <Badge label="14-Day Tombstone Proved" variant="purple" />
              <Text type="supporting" color="secondary">
                共 {memoryTopics.length} 个已整理主题
              </Text>
            </HStack>
            <VStack gap={2}>
              {memoryTopics.map(t => (
                <Card key={t.slug} variant="muted" padding={3}>
                  <HStack gap={2} vAlign="center" width="100%">
                    <StackItem size="fill">
                      <VStack gap={1}>
                        <Text type="label" weight="semibold">
                          {t.slug}
                        </Text>
                        <Text type="supporting" color="secondary">
                          {t.summary}
                        </Text>
                      </VStack>
                    </StackItem>
                    <Button
                      label="遗忘"
                      size="sm"
                      variant="ghost"
                      icon={<Icon icon={TrashIcon} size="sm" />}
                      isIconOnly
                      onClick={() => void handleForgetMemory(t.slug)}
                    />
                  </HStack>
                </Card>
              ))}
            </VStack>
          </VStack>
        )}

        {inspectorTab === 'audit' && (
          <VStack gap={3}>
            <HStack gap={2} vAlign="center">
              <Badge
                label={auditReport?.valid ? 'SHA-256 Chain Verified' : 'Checking...'}
                variant={auditReport?.valid ? 'success' : 'warning'}
              />
              <Text type="supporting" color="secondary">
                已校验 {auditReport?.count ?? 0} 条不可篡改记录
              </Text>
            </HStack>
            <VStack gap={2}>
              {auditEntries.slice(-12).reverse().map(e => (
                <Card key={e.seq} variant="muted" padding={2}>
                  <VStack gap={1}>
                    <HStack gap={2} vAlign="center">
                      <Token label={`#${e.seq} ${e.event_type}`} />
                      <Text type="supporting" color="secondary">
                        {e.entry_hash.slice(0, 14)}…
                      </Text>
                    </HStack>
                    <Text type="supporting">{e.detail}</Text>
                  </VStack>
                </Card>
              ))}
            </VStack>
          </VStack>
        )}
      </VStack>
    </Section>
  );

  return (
    <VStack ref={rootRef} style={rootStyle}>
      <style>{WORKBENCH_CSS}</style>
      <Layout
        height="fill"
        header={
          <Toolbar
            label="XGbot Workbench header"
            dividers={['bottom']}
            startContent={
              <HStack gap={2} vAlign="center">
                <Icon icon={CpuChipIcon} size="md" color="primary" />
                <Heading level={2} accessibilityLevel={1}>
                  XGbot · Blood
                </Heading>
                <Badge
                  label={health?.zero_gc ? 'Zero-GC' : 'Connecting'}
                  variant={health?.zero_gc ? 'success' : 'neutral'}
                />
                {health?.formal_verify && (
                  <Badge label="Formal Verified" variant="blue" />
                )}
              </HStack>
            }
            endContent={
              <HStack gap={2} vAlign="center">
                <DropdownMenu
                  button={{
                    label: activeSession?.name ?? '会话',
                    variant: 'ghost',
                    size: 'sm',
                  }}
                  items={sessions.map(s => ({
                    label: s.name,
                    onClick: () => {
                      setActiveSession(s);
                      setPermissionMode(s.permission_mode || 'default');
                    },
                  }))}
                />
                <Button
                  label="新会话"
                  size="sm"
                  variant="ghost"
                  icon={<Icon icon={PlusIcon} size="sm" />}
                  onClick={() => void handleNewSession()}
                />
                <Button
                  label={themeSlug === 'gothic' ? 'Neutral' : 'Gothic'}
                  size="sm"
                  variant="ghost"
                  icon={
                    <Icon
                      icon={themeSlug === 'gothic' ? SunIcon : MoonIcon}
                      size="sm"
                    />
                  }
                  onClick={onToggleTheme}
                />
                <Button
                  label="检视面板"
                  size="sm"
                  variant="secondary"
                  icon={<Icon icon={ShieldCheckIcon} size="sm" />}
                  onClick={() => openInspector()}
                />
              </HStack>
            }
          />
        }
        content={
          <LayoutContent role="main" padding={0}>
            <VisuallyHidden as="h1">XGbot Blood Astryx Workbench</VisuallyHidden>
            <HStack height="100%">
              <VStack
                style={chatColumnStyle}
                className={isInspectorOpen ? 'xg-chat-beside-handle' : undefined}>
                <ChatLayout
                  density="spacious"
                  style={chatLayoutStyle}
                  composer={
                    <ChatComposer
                      value={composerValue}
                      onChange={setComposerValue}
                      isDisabled={isSending}
                      onSubmit={val => void handleSend(val)}
                      placeholder="输入指令，或使用 /grep PrefixGuard 调用 Blood SIMD 搜索..."
                      input={<ChatComposerInput />}
                      footerActions={
                        <DropdownMenu
                          button={{
                            label: `权限: ${permissionMode}`,
                            variant: 'ghost',
                            size: 'sm',
                          }}
                          items={[
                            {
                              label: 'default (两阶段审批)',
                              onClick: () => void handlePermissionChange('default'),
                            },
                            {
                              label: 'strict (严格审批)',
                              onClick: () => void handlePermissionChange('strict'),
                            },
                            {
                              label: 'yolo (仅跳过确认，仍拦截敏感路径)',
                              onClick: () => void handlePermissionChange('yolo'),
                            },
                          ]}
                        />
                      }
                    />
                  }>
                  <ChatMessageList>
                    <ChatSystemMessage variant="divider">
                      {health
                        ? `${health.engine} · ${health.provider}/${health.model} · FTS5 + SHA-256 Audit`
                        : 'Connecting to Blood zero-GC runtime...'}
                    </ChatSystemMessage>

                    {messages.map(msg => (
                      <ChatMessage
                        key={msg.id}
                        sender={msg.sender}
                        avatar={
                          msg.sender === 'assistant' ? (
                            <Avatar name="XGbot" size="md" />
                          ) : undefined
                        }>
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
                        <ChatMessageBubble
                          variant={msg.sender === 'assistant' ? 'ghost' : undefined}
                          metadata={
                            <ChatMessageMetadata
                              timestamp={
                                <Timestamp value={msg.timestamp} format="time" />
                              }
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
                        {msg.id === 'welcome' && (
                          <ClickableCard
                            label="打开 Blood 引擎检视面板"
                            onClick={() => openInspector('fts')}
                            variant="muted"
                            padding={3}
                            maxWidth={380}>
                            <HStack gap={3} vAlign="center" width="100%">
                              <Icon
                                icon={ShieldCheckIcon}
                                size="md"
                                color="secondary"
                              />
                              <StackItem size="fill">
                                <VStack gap={0}>
                                  <Text type="label" weight="semibold">
                                    Blood Zero-GC 引擎检视台
                                  </Text>
                                  <Text type="supporting" color="secondary">
                                    FTS5 · SIMD Grep · 14 天记忆墓碑 · SHA-256 审计
                                  </Text>
                                </VStack>
                              </StackItem>
                              <Icon
                                icon={ChevronRightIcon}
                                size="sm"
                                color="secondary"
                                xstyle={rtlStyles.mirror}
                              />
                            </HStack>
                          </ClickableCard>
                        )}
                      </ChatMessage>
                    ))}
                  </ChatMessageList>
                </ChatLayout>
              </VStack>

              {isInspectorOpen && (
                <>
                  <ResizeHandle
                    direction="horizontal"
                    resizable={inspectorResize.props}
                    isReversed
                    pillPlacement="start"
                    hasDivider
                    label="Resize inspector panel"
                    className="xg-resize-handle"
                  />
                  <Card
                    variant="transparent"
                    height="100%"
                    className="xg-inspector-panel"
                    style={panelWidthVar(inspectorResize.size)}>
                    <Toolbar
                      label="Inspector actions"
                      dividers={['bottom']}
                      startContent={
                        <HStack gap={2} vAlign="center">
                          <Icon icon={ShieldCheckIcon} size="sm" color="secondary" />
                          <VStack gap={0}>
                            <Text type="label" weight="semibold">
                              Blood 内核检视台
                            </Text>
                            <Text type="supporting" color="secondary">
                              {auditReport?.valid
                                ? `Audit OK (${auditReport.count})`
                                : 'Live Telemetry'}
                            </Text>
                          </VStack>
                        </HStack>
                      }
                      endContent={
                        <HStack gap={1}>
                          <Button
                            label="复制前缀哈希"
                            variant="ghost"
                            size="sm"
                            icon={<Icon icon={ClipboardDocumentIcon} size="sm" />}
                            isIconOnly
                            onClick={() => {
                              const hash = activeSession?.prefix_hash ?? 'none';
                              void copy(hash).then(() =>
                                showToast({
                                  body: `已复制 KV-Cache 前缀哈希: ${hash.slice(0, 12)}…`,
                                  uniqueID: 'copy-hash',
                                }),
                              );
                            }}
                          />
                          <Button
                            label="关闭检视面板"
                            variant="ghost"
                            size="sm"
                            icon={<Icon icon={XMarkIcon} size="sm" />}
                            isIconOnly
                            onClick={() => setIsInspectorOpen(false)}
                          />
                        </HStack>
                      }
                    />
                    {inspectorBody}
                  </Card>
                </>
              )}
            </HStack>
          </LayoutContent>
        }
      />

      <Dialog
        isOpen={isInspectorDialogOpen}
        onOpenChange={setIsInspectorDialogOpen}
        purpose="info"
        variant="fullscreen">
        <Layout
          header={
            <DialogHeader
              title="Blood 内核检视台"
              subtitle="FTS5 · SIMD Grep · 记忆墓碑 · SHA-256 审计"
              hasDivider
              onOpenChange={setIsInspectorDialogOpen}
            />
          }
          content={<LayoutContent padding={0}>{inspectorBody}</LayoutContent>}
        />
      </Dialog>
    </VStack>
  );
}
