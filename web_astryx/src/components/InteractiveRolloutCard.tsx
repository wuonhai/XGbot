import {useEffect, useRef, useState} from 'react';
import {HStack, VStack, StackItem} from '@astryxdesign/core/Layout';
import {Card} from '@astryxdesign/core/Card';
import {ClickableCard} from '@astryxdesign/core/ClickableCard';
import {Text, Heading} from '@astryxdesign/core/Text';
import {Badge} from '@astryxdesign/core/Badge';
import {Button} from '@astryxdesign/core/Button';
import {Slider} from '@astryxdesign/core/Slider';
import {Switch} from '@astryxdesign/core/Switch';
import {ProgressBar} from '@astryxdesign/core/ProgressBar';
import {Divider} from '@astryxdesign/core/Divider';
import {Icon} from '@astryxdesign/core/Icon';
import {useToast} from '@astryxdesign/core/Toast';
import {
  ArrowDownTrayIcon,
  PencilSquareIcon,
  PaperAirplaneIcon,
} from '@heroicons/react/24/outline';
import {api} from '../api';

const BATCH_OPTIONS = [4, 6, 8, 10, 12, 16];
const TOTAL_INSTANCES = 48;

interface Props {
  sessionId?: string;
  scopeKey?: string;
  onFillDraft: (text: string) => void;
  onFollowUp: (text: string) => void;
}

export function InteractiveRolloutCard({
  sessionId,
  scopeKey = 'demo:rollout-simulator',
  onFillDraft,
  onFollowUp,
}: Props) {
  const showToast = useToast();
  const [batchSize, setBatchSize] = useState<number>(8);
  const [autoRollback, setAutoRollback] = useState<boolean>(true);
  const [revision, setRevision] = useState<number>(0);
  const revisionRef = useRef<number>(0);

  useEffect(() => {
    if (!sessionId) return;
    let cancelled = false;
    void api
      .getUiState(sessionId)
      .then(rows => {
        if (cancelled) return;
        const found = rows.find(r => r.scope_key === scopeKey);
        if (!found) return;
        revisionRef.current = found.revision;
        setRevision(found.revision);
        try {
          const parsed = JSON.parse(found.payload) as {
            batchSize?: number;
            autoRollback?: boolean;
          };
          if (typeof parsed.batchSize === 'number') setBatchSize(parsed.batchSize);
          if (typeof parsed.autoRollback === 'boolean') setAutoRollback(parsed.autoRollback);
        } catch {
          // ignore malformed saved payload
        }
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [scopeKey, sessionId]);

  const persistState = async (nextBatch: number, nextRollback: boolean) => {
    if (!sessionId) return;
    const payload = JSON.stringify({batchSize: nextBatch, autoRollback: nextRollback});
    try {
      const saved = await api.putUiState(sessionId, scopeKey, revisionRef.current, payload);
      revisionRef.current = saved.revision;
      setRevision(saved.revision);
    } catch {
      // Reload revision on CAS conflict
      const rows = await api.getUiState(sessionId).catch(() => []);
      const cur = rows.find(r => r.scope_key === scopeKey);
      if (cur) {
        revisionRef.current = cur.revision;
        setRevision(cur.revision);
      }
    }
  };

  const handleBatchChange = (next: number) => {
    setBatchSize(next);
    void persistState(next, autoRollback);
  };

  const handleRollbackChange = (checked: boolean) => {
    setAutoRollback(checked);
    void persistState(batchSize, checked);
  };

  const batches = Math.ceil(TOTAL_INSTANCES / batchSize);
  const minutes = batches * (autoRollback ? 4 : 3);
  const maxMinutes = Math.ceil(TOTAL_INSTANCES / 4) * 4;

  const summaryText = `按灰度方案执行：共 ${TOTAL_INSTANCES} 个实例，每批 ${batchSize} 个，共 ${batches} 批，${autoRollback ? '开启单批异常自动回滚' : '人工确认推进'}，预计总耗时 ${minutes} 分钟。`;

  const handleExportCsv = () => {
    const header = '每批实例数,总批次数,策略,预计耗时(分钟)';
    const rows = BATCH_OPTIONS.map(s => {
      const b = Math.ceil(TOTAL_INSTANCES / s);
      const m = b * (autoRollback ? 4 : 3);
      return `${s},${b},${autoRollback ? '自动回滚' : '人工确认'},${m}`;
    });
    const blob = new Blob([[header, ...rows].join('\n')], {
      type: 'text/csv;charset=utf-8',
    });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = `xgbot-rollout-plan-rev${revision}.csv`;
    a.click();
    URL.revokeObjectURL(url);
    showToast({body: '已导出灰度方案对比表 CSV', uniqueID: 'export-csv'});
  };

  return (
    <Card variant="default" padding={4}>
      <VStack gap={3}>
        <HStack gap={2} vAlign="center" hAlign="between" wrap="wrap">
          <VStack gap={0}>
            <Heading level={3} accessibilityLevel={3}>
              灰度批处理与超时模拟
            </Heading>
            <Text type="supporting" color="secondary">
              Meta Astryx 原生交互卡片 · CAS 持久化 rev.{revision}
            </Text>
          </VStack>
          <HStack gap={2} vAlign="center">
            <Badge
              label={batches <= 6 ? '节奏紧凑' : '分批较细'}
              variant={batches <= 6 ? 'success' : 'warning'}
            />
            <Button
              label="导出 CSV"
              size="sm"
              variant="ghost"
              icon={<Icon icon={ArrowDownTrayIcon} size="sm" />}
              onClick={handleExportCsv}
            />
          </HStack>
        </HStack>

        <HStack gap={3} wrap="wrap">
          <StackItem size="fill">
            <Card variant="muted" padding={3}>
              <VStack gap={0}>
                <Text type="supporting" color="secondary">
                  总发布批次数
                </Text>
                <Heading level={2} accessibilityLevel={4}>
                  {batches} 批
                </Heading>
              </VStack>
            </Card>
          </StackItem>
          <StackItem size="fill">
            <Card variant="muted" padding={3}>
              <VStack gap={0}>
                <Text type="supporting" color="secondary">
                  每批实例数
                </Text>
                <Heading level={2} accessibilityLevel={4}>
                  {batchSize} 个
                </Heading>
              </VStack>
            </Card>
          </StackItem>
          <StackItem size="fill">
            <Card variant="muted" padding={3}>
              <VStack gap={0}>
                <Text type="supporting" color="secondary">
                  预计总耗时
                </Text>
                <Heading level={2} accessibilityLevel={4}>
                  {minutes} 分钟
                </Heading>
              </VStack>
            </Card>
          </StackItem>
        </HStack>

        <Slider
          label="每批灰度实例数"
          min={4}
          max={16}
          step={1}
          value={batchSize}
          valueDisplay="text"
          formatValue={v => `${v} 个/批`}
          onChange={(v: number | [number, number]) => {
            if (typeof v === 'number') handleBatchChange(v);
          }}
        />

        <Switch
          label="单批异常时自动回滚"
          description={
            autoRollback
              ? '自动回滚模式：每批校验约 4 分钟'
              : '人工确认模式：每批推进约 3 分钟'
          }
          value={autoRollback}
          onChange={handleRollbackChange}
        />

        <Divider label="不同每批规模总耗时对比（点击任意档位实时联动）" />

        <VStack gap={2}>
          {BATCH_OPTIONS.map(size => {
            const b = Math.ceil(TOTAL_INSTANCES / size);
            const m = b * (autoRollback ? 4 : 3);
            const isActive = size === batchSize;
            return (
              <ClickableCard
                key={size}
                label={`选择每批 ${size} 个，预计 ${m} 分钟`}
                variant={isActive ? 'default' : 'muted'}
                padding={2}
                onClick={() => handleBatchChange(size)}>
                <VStack gap={1} width="100%">
                  <HStack gap={2} hAlign="between" vAlign="center">
                    <Text type="label" weight={isActive ? 'semibold' : undefined}>
                      {size} 个/批（{b} 批）
                    </Text>
                    <Badge
                      label={`${m} 分钟`}
                      variant={isActive ? 'blue' : 'neutral'}
                    />
                  </HStack>
                  <ProgressBar
                    label={`${size} 个/批耗时`}
                    value={m}
                    max={maxMinutes}
                    variant={isActive ? 'accent' : 'neutral'}
                    isLabelHidden
                  />
                </VStack>
              </ClickableCard>
            );
          })}
        </VStack>

        <HStack gap={2} wrap="wrap">
          <Button
            label="填入草稿"
            size="sm"
            variant="secondary"
            icon={<Icon icon={PencilSquareIcon} size="sm" />}
            onClick={() => onFillDraft(summaryText)}
          />
          <Button
            label="按此方案追问"
            size="sm"
            variant="primary"
            icon={<Icon icon={PaperAirplaneIcon} size="sm" />}
            onClick={() => onFollowUp(summaryText)}
          />
        </HStack>
      </VStack>
    </Card>
  );
}
