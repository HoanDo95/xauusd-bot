import { Signal, TopdownPaRecord, WorkflowEvent } from '../types';
import { closedRMultiple, isSingleTpSignal, signalStatusLabel } from './pnl';

export type WorkflowNodeState = 'done' | 'active' | 'waiting' | 'blocked';

export interface WorkflowNode {
  id: string;
  title: string;
  detail: string;
  time?: string;
  state: WorkflowNodeState;
}

const TERMINAL = new Set(['Target1Closed', 'Target2Hit', 'StopLossHit', 'Cancelled']);

export function isTerminalStatus(status: Signal['status']): boolean {
  return TERMINAL.has(status);
}

export function isOpenSignalStatus(status: Signal['status']): boolean {
  return !isTerminalStatus(status);
}

export function isOpenTopdownRecord(
  record: Pick<TopdownPaRecord, 'decision' | 'status'>,
): boolean {
  return (
    record.decision === 'TRIGGERED' &&
    (record.status === 'PENDING' || record.status === 'OPEN')
  );
}

export function workflowKind(
  signal?: Signal | null
): 'daily' | 'rsi50' | 'swing' | 'swing_live' | 'swing_ftmo' | 'topdown' | 'generic' {
  if (!signal) return 'daily';
  if (signal.dedup_key?.startsWith('DAILY_')) return 'daily';
  if (signal.dedup_key?.startsWith('RSI50SWING_')) return 'rsi50';
  if (signal.dedup_key?.startsWith('SWINGLIVE_')) return 'swing_live';
  if (signal.dedup_key?.startsWith('SWFTMO_')) return 'swing_ftmo';
  if (signal.dedup_key?.startsWith('TOPDOWN_')) return 'topdown';
  if (signal.dedup_key?.startsWith('SWING_')) return 'swing';
  return 'generic';
}

export function workflowKindLabel(signal?: Signal | null): string {
  switch (workflowKind(signal)) {
    case 'daily':
      return 'DAILY VIEW';
    case 'rsi50':
      return 'RSI50-SWING';
    case 'swing_live':
      return 'SWING VIEW';
    case 'swing_ftmo':
      return 'SWING FTMO 0.01';
    case 'topdown':
      return 'TOPDOWN V2.2';
    case 'swing':
      return 'SWING-SHADOW';
    default:
      return 'SIGNAL';
  }
}

function fmtIso(value?: string | null): string | undefined {
  if (!value) return undefined;
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return undefined;
  return date.toLocaleString('vi-VN', {
    day: '2-digit',
    month: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
  });
}

function fmtMs(value?: number | null): string | undefined {
  if (!value || !Number.isFinite(value)) return undefined;
  return fmtIso(new Date(value).toISOString());
}

function firstLine(value?: string | null): string {
  return (value ?? '').split('\n').find((line) => line.trim().length > 0)?.trim() ?? '';
}

function levels(signal: Signal): string {
  return `E ${signal.entry_price.toFixed(2)} · SL ${signal.stop_loss.toFixed(2)} · TP1 ${signal.take_profit_1.toFixed(2)} · TP2 ${signal.take_profit_2.toFixed(2)}`;
}

function telegramNode(signal: Signal, title = 'Gửi Telegram scalp'): WorkflowNode {
  const sent = (signal.telegram_message_id ?? 0) > 0;
  if (signal.is_simulated) {
    return {
      id: 'telegram',
      title,
      detail: 'SIMULATION - không gửi Telegram',
      state: 'waiting',
    };
  }
  if (sent) {
    return {
      id: 'telegram',
      title,
      detail: `Đã gửi · message ${signal.telegram_message_id}`,
      time: fmtIso(signal.created_at),
      state: 'done',
    };
  }
  if (isTerminalStatus(signal.status)) {
    return {
      id: 'telegram',
      title,
      detail: 'Dashboard-only · không gửi Telegram',
      state: 'done',
    };
  }
  return {
    id: 'telegram',
    title,
    detail: 'Chưa có message id',
    state: 'active',
  };
}

/** Human label for the Signal Snapshot Telegram field. */
export function telegramStatusText(signal: Signal, events: WorkflowEvent[]): string {
  if (signal.is_simulated) return 'SIM';
  if ((signal.telegram_message_id ?? 0) > 0) return `#${signal.telegram_message_id}`;
  const telegramEvent = events
    .filter((event) => event.stage.toUpperCase() === 'TELEGRAM')
    .at(-1);
  if (telegramEvent) {
    const status = telegramEvent.status.toLowerCase();
    if (status.includes('fail') || status.includes('error') || status.includes('blocked')) {
      return 'failed';
    }
    if (status.includes('skip') || status.includes('dashboard') || status === 'done') {
      return 'dashboard-only';
    }
  }
  return isTerminalStatus(signal.status) ? 'dashboard-only' : 'pending';
}

/** Pick the current station. A closed signal never has an active station. */
export function activeNodeOf(
  nodes: WorkflowNode[],
  signal?: Signal | null,
): WorkflowNode | undefined {
  if (nodes.length === 0) return undefined;
  if (signal && isTerminalStatus(signal.status)) {
    return [...nodes].reverse().find((node) => node.state === 'done') ?? nodes[nodes.length - 1];
  }
  return (
    nodes.find((node) => node.state === 'active') ??
    [...nodes].reverse().find((node) => node.state === 'done') ??
    nodes[nodes.length - 1]
  );
}

function tp1Node(signal: Signal, daily: boolean): WorkflowNode {
  const status = signal.status;
  const singleTp = isSingleTpSignal(signal);
  const tp1Hit =
    status === 'Target1Hit' ||
    status === 'Target1Closed' ||
    status === 'Target2Hit' ||
    signal.tp1_hit_candle_timestamp != null;
  const blocked = status === 'StopLossHit' || status === 'Cancelled';
  return {
    id: 'tp1',
    title: singleTp ? 'TP (single)' : daily ? 'TP1 +2R (30 giá)' : 'TP1 +2R',
    detail: tp1Hit
      ? `Đã chạm ${signal.take_profit_1.toFixed(2)}`
      : blocked
        ? status === 'Cancelled'
          ? 'Signal bị huỷ trước TP1'
          : 'SL trước TP1'
        : 'Đang chờ giá chạm TP1',
    time: status === 'Target1Hit' || status === 'Target1Closed' ? fmtIso(signal.outcome_at) : undefined,
    state: tp1Hit ? 'done' : blocked ? 'blocked' : 'active',
  };
}

function runnerNode(signal: Signal, daily: boolean): WorkflowNode {
  const status = signal.status;
  // The RSI50 worker keeps the original stop after TP1; other signals move it to TP1.
  const isRsi50 = signal.dedup_key?.startsWith('RSI50SWING_');
  if (isSingleTpSignal(signal) && (status === 'Target1Closed' || status === 'Target2Hit')) {
    return {
      id: 'runner',
      title: 'TP HIT (single TP)',
      detail: `TP hit ${signal.take_profit_1.toFixed(2)}`,
      time: fmtIso(signal.outcome_at),
      state: 'done',
    };
  }
  if (status === 'Target2Hit') {
    return {
      id: 'runner',
      title: daily ? 'TP2 +3R (45 giá)' : 'Runner TP2 / kết thúc',
      detail: `TP2 hit ${signal.take_profit_2.toFixed(2)}`,
      time: fmtIso(signal.outcome_at),
      state: 'done',
    };
  }
  if (status === 'StopLossHit') {
    return {
      id: 'runner',
      title: daily ? 'TP2 / SL' : 'Runner TP2 / kết thúc',
      detail: `SL hit ${signal.stop_loss.toFixed(2)} · ${(closedRMultiple(signal) ?? -1).toFixed(2)}R`,
      time: fmtIso(signal.outcome_at),
      state: 'blocked',
    };
  }
  if (status === 'Cancelled') {
    return {
      id: 'runner',
      title: 'Kết thúc',
      detail: signal.cancel_reason || 'Signal bị huỷ',
      time: fmtIso(signal.outcome_at),
      state: 'blocked',
    };
  }
  if (status === 'Target1Closed') {
    return {
      id: 'runner',
      title: daily ? 'Runner TP2' : 'Runner TP2 / kết thúc',
      detail: isRsi50
        ? 'Chạm TP1 2R - runner dừng ở SL gốc, sổ giữ +2R'
        : 'Chạm TP1 2R - runner dừng tại TP1',
      time: fmtIso(signal.outcome_at),
      state: 'done',
    };
  }
  if (status === 'Target1Hit') {
    return {
      id: 'runner',
      title: daily ? 'Runner TP2' : 'Runner TP2 / kết thúc',
      detail: isRsi50
        ? 'Chạm TP1 2R - SL giữ ở mức gốc, chờ TP2'
        : 'Chạm TP1 2R - khóa stop tại TP1, chờ TP2 3R',
      state: 'active',
    };
  }
  return {
    id: 'runner',
      title: daily ? 'TP2 +3R (45 giá)' : 'Runner TP2 / kết thúc',
    detail: 'Chờ TP1 trước',
    state: 'waiting',
  };
}

function dailyNodes(signal: Signal): WorkflowNode[] {
  const status = signal.status;
  const role = /\b(PRIMARY|ALTERNATE)\b/.exec(signal.price_action_notes ?? '')?.[1] ?? 'DAILY';
  const citation = firstLine(signal.price_action_notes) || 'Daily View plan';
  return [
    {
      id: 'plan',
      title: 'Daily View plan',
      detail: citation,
      time: fmtIso(signal.created_at),
      state: 'done',
    },
    {
      id: 'arm',
      title: 'Arm PRIMARY/ALTERNATE',
      detail: `${role} · một chiều active`,
      state: 'done',
    },
    {
      id: 'trigger',
      title: 'M15 trigger xác nhận',
      detail: 'Nến M15 đóng xác nhận trigger',
      time: fmtMs(signal.candle_timestamp ? signal.candle_timestamp + 15 * 60 * 1000 : undefined),
      state: 'done',
    },
    {
      id: 'gates',
      title: 'Gates',
      detail: 'Active direction · stale 45m · news/session',
      state: 'done',
    },
    {
      id: 'signal',
      title: 'Tạo Signal',
      detail: levels(signal),
      time: fmtIso(signal.created_at),
      state: 'done',
    },
    telegramNode(signal),
    tp1Node(signal, true),
    runnerNode(signal, true),
  ];
}

function rsi50Nodes(signal: Signal): WorkflowNode[] {
  const citation = firstLine(signal.price_action_notes) || 'RSI50 Swing';
  return [
    {
      id: 'divergence',
      title: 'H4 RSI divergence',
      detail: citation,
      time: fmtMs(signal.candle_timestamp ? signal.candle_timestamp + 15 * 60 * 1000 : undefined),
      state: 'done',
    },
    {
      id: 'pullback',
      title: 'M15 RSI 45–55 pullback',
      detail: 'RSI M15 vào vùng pullback',
      state: 'done',
    },
    {
      id: 'rejection',
      title: 'Rejection EMA/S-R',
      detail: 'Nến M15 đóng rejection tại EMA50 hoặc S/R',
      state: 'done',
    },
    {
      id: 'gates',
      title: 'Gates',
      detail: 'HTF/macro/news/session + Daily direction lock',
      state: 'done',
    },
    {
      id: 'levels',
      title: 'Structural SL/TP',
      detail: levels(signal),
      state: 'done',
    },
    telegramNode(signal, 'Signal + Telegram scalp'),
    tp1Node(signal, false),
    runnerNode(signal, false),
  ];
}

function genericNodes(signal: Signal): WorkflowNode[] {
  const nodes: WorkflowNode[] = [
    {
      id: 'setup',
      title: 'Setup detected',
      detail: firstLine(signal.price_action_notes) || 'Signal source',
      time: fmtMs(signal.candle_timestamp ? signal.candle_timestamp + 15 * 60 * 1000 : undefined),
      state: 'done',
    },
    {
      id: 'signal',
      title: 'Signal created',
      detail: levels(signal),
      time: fmtIso(signal.created_at),
      state: 'done',
    },
  ];
  if (signal.entry_reason || signal.sl_reason) {
    nodes.push({
      id: 'reasons',
      title: 'Vì sao Entry / SL',
      detail: `Entry: ${signal.entry_reason || '—'} · SL: ${signal.sl_reason || '—'}`,
      state: 'done',
    });
  }
  nodes.push(
    telegramNode(signal),
    {
      id: 'tracking',
      title: 'Tracking TP/SL',
      detail: TERMINAL.has(signal.status) ? 'Đã kết thúc' : `Đang theo dõi · ${signal.status}`,
      time: fmtIso(signal.outcome_at),
      state: TERMINAL.has(signal.status) ? 'done' : 'active',
    },
    {
      id: 'outcome',
      title: 'Outcome',
      detail: TERMINAL.has(signal.status) ? signalStatusLabel(signal) : 'Chờ TP1/TP2/SL',
      time: fmtIso(signal.outcome_at),
      state: TERMINAL.has(signal.status) ? 'done' : 'waiting',
    }
  );
  return nodes;
}

export function buildWorkflow(signal?: Signal | null): WorkflowNode[] {
  if (!signal) {
    return [
      {
        id: 'plan',
        title: 'Daily View plan',
        detail: 'Chờ slot Daily View và plan PRIMARY/ALTERNATE',
        state: 'waiting',
      },
      {
        id: 'arm',
        title: 'Arm scenario',
        detail: 'PRIMARY + ALTERNATE được armed',
        state: 'waiting',
      },
      {
        id: 'trigger',
        title: 'M15 trigger',
        detail: 'Chờ nến M15 đóng xác nhận trigger',
        state: 'waiting',
      },
      {
        id: 'gates',
        title: 'Gates',
        detail: 'Direction · stale · news/session',
        state: 'waiting',
      },
      {
        id: 'signal',
        title: 'Tạo Signal',
        detail: 'Entry tại M15 close / SL 15 / TP 2R-3R',
        state: 'waiting',
      },
      {
        id: 'telegram',
        title: 'Telegram scalp',
        detail: 'Title DAILY VIEW SIGNAL',
        state: 'waiting',
      },
      {
        id: 'tp1',
        title: 'TP1',
        detail: 'Chờ TP1 2R',
        state: 'waiting',
      },
      {
        id: 'runner',
        title: 'TP2 / kết thúc',
        detail: 'Chờ TP2 hoặc SL',
        state: 'waiting',
      },
    ];
  }
  switch (workflowKind(signal)) {
    case 'daily':
      return dailyNodes(signal);
    case 'rsi50':
      return rsi50Nodes(signal);
    case 'swing_live':
    case 'swing_ftmo':
    case 'topdown':
    case 'swing':
    case 'generic':
      return genericNodes(signal);
  }
}

const STAGE_TO_NODE: Record<string, string[]> = {
  PLAN: ['plan'],
  SETUP: ['setup'],
  ARMED: ['arm', 'divergence'],
  DIVERGENCE: ['divergence'],
  PULLBACK: ['pullback'],
  TRIGGER: ['trigger', 'rejection'],
  REJECTION: ['rejection'],
  GATES: ['gates'],
  SIGNAL: ['signal', 'levels'],
  LEVELS: ['levels'],
  TELEGRAM: ['telegram'],
  TP1: ['tp1', 'tracking'],
  TP2: ['runner', 'outcome'],
  SL: ['runner', 'outcome', 'tracking'],
  RUNNER_STOP: ['runner', 'outcome'],
  CANCELLED: ['runner', 'outcome', 'tracking'],
};

function eventTime(value: string): string | undefined {
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return undefined;
  return date.toLocaleString('vi-VN', {
    day: '2-digit',
    month: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
  });
}

/**
 * Overlay persisted workflow events on inferred nodes. Event timestamps are
 * exact (plan/trigger/Telegram/outcome); nodes without an event keep the
 * inferred timestamp.
 */
export function applyWorkflowEvents(
  nodes: WorkflowNode[],
  events: WorkflowEvent[],
): WorkflowNode[] {
  if (events.length === 0) return nodes;
  const next = nodes.map((node) => ({ ...node }));
  for (const event of events) {
    const candidates = STAGE_TO_NODE[event.stage.toUpperCase()] ?? [];
    const node = candidates
      .map((id) => next.find((item) => item.id === id))
      .find((item): item is WorkflowNode => Boolean(item));
    if (!node) continue;
    node.time = eventTime(event.at) ?? node.time;
    if (event.detail.trim().length > 0) node.detail = event.detail;
    const status = event.status.trim().toLowerCase();
    if (
      status === 'done' ||
      status === 'skipped' ||
      status === 'dashboard_only' ||
      status === 'dashboard-only'
    ) {
      node.state = 'done';
    } else if (
      status === 'blocked' ||
      status === 'failed' ||
      status === 'error' ||
      status === 'cancelled'
    ) {
      node.state = 'blocked';
    }
  }
  return next;
}
