import {useState} from 'react';
import {Drawer} from '@astryxdesign/core/Drawer';
import {HStack, VStack, StackItem} from '@astryxdesign/core/Layout';
import {Text, Heading} from '@astryxdesign/core/Text';
import {Avatar} from '@astryxdesign/core/Avatar';
import {Badge} from '@astryxdesign/core/Badge';
import {StatusDot} from '@astryxdesign/core/StatusDot';
import {Button} from '@astryxdesign/core/Button';
import {Card} from '@astryxdesign/core/Card';
import {TextInput} from '@astryxdesign/core/TextInput';
import {List, ListItem} from '@astryxdesign/core/List';
import {Token} from '@astryxdesign/core/Token';
import {Divider} from '@astryxdesign/core/Divider';
import {Icon} from '@astryxdesign/core/Icon';
import {
  SegmentedControl,
  SegmentedControlItem,
} from '@astryxdesign/core/SegmentedControl';
import {
  ClockIcon,
  PencilIcon,
  PlusIcon,
  ShieldCheckIcon,
  SparklesIcon,
  TrashIcon,
  XMarkIcon,
} from '@heroicons/react/24/outline';
import type {
  AuditVerifyReport,
  BotProfile,
  HealthResponse,
  ProvidersResponse,
  ScheduleRecord,
  TaskRecord,
  TopicItem,
} from '../api';

export type ProfileTab = 'tasks' | 'topics' | 'permissions' | 'identity';

const PERM_LABELS: Record<string, {label: string; desc: string}> = {
  default: {label: '智能默认', desc: '只读自动放行，写入与外部命令需人工确认'},
  strict: {label: '严格审批', desc: '所有写操作、命令与敏感工具均需逐步审批'},
  yolo: {label: '极速自主', desc: '跳过常规确认，仍强制拦截 .env / 凭证 / 路径穿越'},
};

interface Props {
  isOpen: boolean;
  onOpenChange: (open: boolean) => void;
  bot: BotProfile;
  health: HealthResponse | null;
  providers: ProvidersResponse | null;
  permissionMode: string;
  tasks: TaskRecord[];
  schedules: ScheduleRecord[];
  topics: TopicItem[];
  auditReport: AuditVerifyReport | null;
  toolsCount: number;
  skillsCount: number;
  onCreateTask: (title: string) => Promise<void>;
  onOpenTaskSession: (sessionId: string) => void;
  onCreateSchedule: (name: string, cron: string, prompt: string) => Promise<void>;
  onDeleteSchedule: (id: string) => Promise<void>;
  onExtractTopics: () => Promise<void>;
  onOpenTopicQuery: (q: string) => void;
  onOpenSettings: (tab: 'general' | 'providers' | 'permissions' | 'memory' | 'audit') => void;
}

export function BotProfileDrawer({
  isOpen,
  onOpenChange,
  bot,
  health,
  providers,
  permissionMode,
  tasks,
  schedules,
  topics,
  auditReport,
  toolsCount,
  skillsCount,
  onCreateTask,
  onOpenTaskSession,
  onCreateSchedule,
  onDeleteSchedule,
  onExtractTopics,
  onOpenTopicQuery,
  onOpenSettings,
}: Props) {
  const [tab, setTab] = useState<ProfileTab>('tasks');
  const [taskTitle, setTaskTitle] = useState('');
  const [schedName, setSchedName] = useState('');
  const [schedCron, setSchedCron] = useState('0 9 * * 1-5');
  const [schedPrompt, setSchedPrompt] = useState('');

  const permInfo = PERM_LABELS[permissionMode] ?? PERM_LABELS.default;

  const submitTask = async () => {
    const t = taskTitle.trim();
    if (!t) return;
    await onCreateTask(t);
    setTaskTitle('');
  };

  const submitSchedule = async () => {
    if (!schedName.trim() || !schedCron.trim() || !schedPrompt.trim()) return;
    await onCreateSchedule(schedName.trim(), schedCron.trim(), schedPrompt.trim());
    setSchedName('');
    setSchedPrompt('');
  };

  return (
    <Drawer
      isOpen={isOpen}
      onOpenChange={onOpenChange}
      side="end"
      width={420}
      padding={3}
      label="智能体面板">
      <VStack gap={3}>
        <HStack gap={2} hAlign="between" vAlign="center">
          <HStack gap={3} vAlign="center">
            <Avatar name={bot.name} size="lg" />
            <VStack gap={0}>
              <HStack gap={2} vAlign="center">
                <Heading level={3} accessibilityLevel={2}>
                  {bot.name}
                </Heading>
                <Button
                  label="编辑智能体资料"
                  size="sm"
                  variant="ghost"
                  icon={<Icon icon={PencilIcon} size="sm" />}
                  isIconOnly
                  onClick={() => {
                    onOpenChange(false);
                    onOpenSettings('general');
                  }}
                />
              </HStack>
              <HStack gap={2} vAlign="center">
                <StatusDot
                  variant={health?.zero_gc ? 'success' : 'warning'}
                  label={health?.zero_gc ? '已连接' : '连接中'}
                  isPulsing={!health}
                />
                <Text type="supporting" color="secondary">
                  {health ? `已连接 · ${health.engine}` : '连接中...'}
                </Text>
              </HStack>
            </VStack>
          </HStack>
          <Button
            label="关闭智能体面板"
            size="sm"
            variant="ghost"
            icon={<Icon icon={XMarkIcon} size="sm" />}
            isIconOnly
            onClick={() => onOpenChange(false)}
          />
        </HStack>

        <SegmentedControl
          label="智能体信息"
          value={tab}
          size="sm"
          layout="fill"
          onChange={v => setTab(v as ProfileTab)}>
          <SegmentedControlItem value="tasks" label="任务" />
          <SegmentedControlItem value="topics" label="主题" />
          <SegmentedControlItem value="permissions" label="权限" />
          <SegmentedControlItem value="identity" label="身份" />
        </SegmentedControl>

        {tab === 'tasks' && (
          <VStack gap={3}>
            <Card variant="muted" padding={3}>
              <VStack gap={2}>
                <Text type="label" weight="semibold">
                  新建任务会话
                </Text>
                <HStack gap={2} vAlign="end">
                  <StackItem size="fill">
                    <TextInput
                      label="任务标题"
                      isLabelHidden
                      size="sm"
                      placeholder="例如：审查 API 鉴权超时逻辑"
                      value={taskTitle}
                      onChange={v => setTaskTitle(v)}
                      onEnter={() => void submitTask()}
                    />
                  </StackItem>
                  <Button
                    label="创建"
                    size="sm"
                    variant="primary"
                    icon={<Icon icon={PlusIcon} size="sm" />}
                    onClick={() => void submitTask()}
                  />
                </HStack>
              </VStack>
            </Card>

            <List
              density="compact"
              hasDividers
              header={
                <Text type="supporting" color="secondary" weight="semibold">
                  并行任务 ({tasks.length})
                </Text>
              }>
              {tasks.length === 0 ? (
                <ListItem
                  label="暂无独立任务"
                  description="创建任务后将生成独立会话，随时切回主聊天"
                />
              ) : (
                tasks.map(t => (
                  <ListItem
                    key={t.id}
                    itemKey={t.id}
                    label={t.title}
                    description={t.summary}
                    onClick={() => {
                      onOpenTaskSession(t.session_id);
                      onOpenChange(false);
                    }}
                    endContent={<Badge label={t.status} variant="blue" />}
                  />
                ))
              )}
            </List>

            <Divider label="定时计划 (Cron Schedules)" />

            <Card variant="muted" padding={3}>
              <VStack gap={2}>
                <TextInput
                  label="名称"
                  size="sm"
                  width="100%"
                  placeholder="工作日早报"
                  value={schedName}
                  onChange={v => setSchedName(v)}
                />
                <TextInput
                  label="Cron 表达式"
                  size="sm"
                  width="100%"
                  placeholder="0 9 * * 1-5"
                  value={schedCron}
                  onChange={v => setSchedCron(v)}
                />
                <TextInput
                  label="执行指令"
                  size="sm"
                  width="100%"
                  placeholder="汇总昨日代码变更与审计状态"
                  value={schedPrompt}
                  onChange={v => setSchedPrompt(v)}
                />
                <HStack gap={2} hAlign="end">
                  <Button
                    label="添加定时计划"
                    size="sm"
                    variant="secondary"
                    icon={<Icon icon={ClockIcon} size="sm" />}
                    onClick={() => void submitSchedule()}
                  />
                </HStack>
              </VStack>
            </Card>

            {schedules.length > 0 && (
              <List density="compact" hasDividers>
                {schedules.map(sc => (
                  <ListItem
                    key={sc.id}
                    itemKey={sc.id}
                    label={sc.name}
                    description={`${sc.cron} · ${sc.prompt}`}
                    endContent={
                      <Button
                        label={`删除定时任务 ${sc.name}`}
                        size="sm"
                        variant="ghost"
                        icon={<Icon icon={TrashIcon} size="sm" />}
                        isIconOnly
                        onClick={() => void onDeleteSchedule(sc.id)}
                      />
                    }
                  />
                ))}
              </List>
            )}
          </VStack>
        )}

        {tab === 'topics' && (
          <VStack gap={3}>
            <HStack gap={2} hAlign="between" vAlign="center">
              <Text type="supporting" color="secondary">
                自动归纳当前工作区会话与记忆主题
              </Text>
              <Button
                label="重新归纳"
                size="sm"
                variant="secondary"
                icon={<Icon icon={SparklesIcon} size="sm" />}
                onClick={() => void onExtractTopics()}
              />
            </HStack>
            <List density="compact" hasDividers>
              {topics.length === 0 ? (
                <ListItem label="暂无已提取主题" description="发送对话或整理记忆后将自动聚合" />
              ) : (
                topics.map(t => (
                  <ListItem
                    key={t.id}
                    itemKey={t.id}
                    label={t.title}
                    description={t.sample}
                    onClick={() => {
                      onOpenTopicQuery(t.title);
                      onOpenChange(false);
                    }}
                    endContent={<Token label={`${t.count}`} />}
                  />
                ))
              )}
            </List>
          </VStack>
        )}

        {tab === 'permissions' && (
          <VStack gap={3}>
            <List density="balanced" hasDividers>
              <ListItem
                label={permInfo.label}
                description={permInfo.desc}
                startContent={<Icon icon={ShieldCheckIcon} size="md" color="primary" />}
                endContent={<Badge label={permissionMode} variant="blue" />}
                onClick={() => {
                  onOpenChange(false);
                  onOpenSettings('permissions');
                }}
              />
              <ListItem
                label="工作区路径沙箱 & SSRF 防护"
                description="自动阻断 ../ 路径穿越、.env / 凭证读取与内网元数据访问"
                endContent={<Badge label="Enforced" variant="success" />}
              />
              <ListItem
                label="SHA-256 防篡改审计链"
                description={
                  auditReport?.valid
                    ? `完整校验 ${auditReport.count} 条记录，无篡改`
                    : '正在校验审计账本...'
                }
                endContent={
                  <Badge
                    label={auditReport?.valid ? 'Verified' : 'Pending'}
                    variant={auditReport?.valid ? 'success' : 'warning'}
                  />
                }
                onClick={() => {
                  onOpenChange(false);
                  onOpenSettings('audit');
                }}
              />
              <ListItem
                label="形式化验证状态 (pkg/verify)"
                description="HITL 审批状态机与 14 天记忆墓碑防复活不变量穷尽证明"
                endContent={<Badge label="Proof.Proved" variant="purple" />}
              />
            </List>
          </VStack>
        )}

        {tab === 'identity' && (
          <VStack gap={3}>
            <Card variant="muted" padding={3}>
              <VStack gap={1}>
                <Text type="label" weight="semibold">
                  简介
                </Text>
                <Text type="supporting" color="secondary">
                  {bot.bio}
                </Text>
              </VStack>
            </Card>
            <List density="balanced" hasDividers>
              <ListItem
                label="当前模型与推理强度"
                description={`${providers?.active_provider ?? health?.provider ?? 'deepseek'} / ${providers?.active_model ?? health?.model ?? 'deepseek-flash'} · 思考 ${providers?.thinking_effort ?? bot.thinking_effort}`}
                onClick={() => {
                  onOpenChange(false);
                  onOpenSettings('providers');
                }}
              />
              <ListItem
                label="内置工具与技能"
                description={`${toolsCount} 个原生 Blood 工具 · ${skillsCount} 个技能包`}
              />
              <ListItem
                label="长期记忆"
                description="查看与维护两阶段记忆与 14 天防复活墓碑"
                onClick={() => {
                  onOpenChange(false);
                  onOpenSettings('memory');
                }}
              />
              <ListItem
                label="常规与系统设置"
                description="编辑智能体名称、简介、提示词与外观主题"
                onClick={() => {
                  onOpenChange(false);
                  onOpenSettings('general');
                }}
              />
            </List>
          </VStack>
        )}
      </VStack>
    </Drawer>
  );
}
