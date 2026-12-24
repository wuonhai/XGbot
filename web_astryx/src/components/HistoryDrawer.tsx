import {useState} from 'react';
import {Drawer} from '@astryxdesign/core/Drawer';
import {HStack, VStack, StackItem} from '@astryxdesign/core/Layout';
import {Text, Heading} from '@astryxdesign/core/Text';
import {TextInput} from '@astryxdesign/core/TextInput';
import {Button} from '@astryxdesign/core/Button';
import {Icon} from '@astryxdesign/core/Icon';
import {List, ListItem} from '@astryxdesign/core/List';
import {Badge} from '@astryxdesign/core/Badge';
import {Divider} from '@astryxdesign/core/Divider';
import {
  ArrowPathIcon,
  ChatBubbleLeftRightIcon,
  PlusIcon,
  TrashIcon,
  XMarkIcon,
} from '@heroicons/react/24/outline';
import type {SessionInfo} from '../api';

interface Props {
  isOpen: boolean;
  onOpenChange: (open: boolean) => void;
  sessions: SessionInfo[];
  activeSessionId?: string;
  mainSessionId?: string;
  onSelectSession: (session: SessionInfo) => void;
  onNewSession: () => void;
  onReturnMain: () => void;
  onRefresh: () => void;
  onDeleteSession: (id: string) => void;
}

export function HistoryDrawer({
  isOpen,
  onOpenChange,
  sessions,
  activeSessionId,
  mainSessionId,
  onSelectSession,
  onNewSession,
  onReturnMain,
  onRefresh,
  onDeleteSession,
}: Props) {
  const [query, setQuery] = useState('');

  const q = query.trim().toLowerCase();
  const filtered = q
    ? sessions.filter(
        s =>
          s.name.toLowerCase().includes(q) ||
          s.id.toLowerCase().includes(q) ||
          s.model.toLowerCase().includes(q),
      )
    : sessions;

  const taskSessions = filtered.filter(s => s.id.startsWith('blood-task-') || s.name.startsWith('任务:'));
  const chatSessions = filtered.filter(s => !s.id.startsWith('blood-task-') && !s.name.startsWith('任务:'));

  return (
    <Drawer
      isOpen={isOpen}
      onOpenChange={onOpenChange}
      side="start"
      width={340}
      padding={3}
      label="历史会话侧栏">
      <VStack gap={3} height="100%">
        <HStack gap={2} vAlign="center" hAlign="between">
          <Heading level={3} accessibilityLevel={2}>
            历史聊天
          </Heading>
          <HStack gap={1}>
            <Button
              label="刷新会话"
              size="sm"
              variant="ghost"
              icon={<Icon icon={ArrowPathIcon} size="sm" />}
              isIconOnly
              onClick={onRefresh}
            />
            <Button
              label="收起侧栏"
              size="sm"
              variant="ghost"
              icon={<Icon icon={XMarkIcon} size="sm" />}
              isIconOnly
              onClick={() => onOpenChange(false)}
            />
          </HStack>
        </HStack>

        <TextInput
          label="筛选历史聊天"
          isLabelHidden
          type="search"
          size="sm"
          placeholder="搜索聊天..."
          value={query}
          onChange={v => setQuery(v)}
          hasClear
        />

        <StackItem size="fill">
          <VStack gap={3}>
            {chatSessions.length > 0 && (
              <List
                density="compact"
                hasDividers
                header={
                  <Text type="supporting" color="secondary" weight="semibold">
                    对话会话 ({chatSessions.length})
                  </Text>
                }>
                {chatSessions.map(s => (
                  <ListItem
                    key={s.id}
                    itemKey={s.id}
                    label={s.name}
                    description={`${s.provider}/${s.model} · ${s.permission_mode}`}
                    isSelected={s.id === activeSessionId}
                    onClick={() => {
                      onSelectSession(s);
                      onOpenChange(false);
                    }}
                    endContent={
                      <HStack gap={1} vAlign="center">
                        {s.id === mainSessionId && <Badge label="主" variant="blue" />}
                        {sessions.length > 1 && (
                          <Button
                            label={`删除 ${s.name}`}
                            size="sm"
                            variant="ghost"
                            icon={<Icon icon={TrashIcon} size="sm" />}
                            isIconOnly
                            onClick={e => {
                              e.stopPropagation();
                              onDeleteSession(s.id);
                            }}
                          />
                        )}
                      </HStack>
                    }
                  />
                ))}
              </List>
            )}

            {taskSessions.length > 0 && (
              <List
                density="compact"
                hasDividers
                header={
                  <Text type="supporting" color="secondary" weight="semibold">
                    任务会话 ({taskSessions.length})
                  </Text>
                }>
                {taskSessions.map(s => (
                  <ListItem
                    key={s.id}
                    itemKey={s.id}
                    label={s.name}
                    description={s.id}
                    isSelected={s.id === activeSessionId}
                    onClick={() => {
                      onSelectSession(s);
                      onOpenChange(false);
                    }}
                    endContent={<Badge label="任务" variant="purple" />}
                  />
                ))}
              </List>
            )}

            {filtered.length === 0 && (
              <Text type="supporting" color="secondary">
                没有匹配的历史聊天。
              </Text>
            )}
          </VStack>
        </StackItem>

        <Divider />

        <HStack gap={2}>
          <StackItem size="fill">
            <Button
              label="回到主聊天"
              size="sm"
              variant="secondary"
              icon={<Icon icon={ChatBubbleLeftRightIcon} size="sm" />}
              onClick={() => {
                onReturnMain();
                onOpenChange(false);
              }}
            />
          </StackItem>
          <Button
            label="新会话"
            size="sm"
            variant="primary"
            icon={<Icon icon={PlusIcon} size="sm" />}
            onClick={() => {
              onNewSession();
              onOpenChange(false);
            }}
          />
        </HStack>
      </VStack>
    </Drawer>
  );
}
