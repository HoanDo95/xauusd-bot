'use client';

import React, { useEffect, useMemo, useState } from 'react';
import { fetchWorkflowEvents } from '../lib/api';
import {
  Activity,
  ArrowRight,
  Check,
  ChevronRight,
  Circle,
  Clock,
  Filter,
  GitBranch,
  LayoutDashboard,
  Radio,
  RefreshCw,
  ShieldCheck,
  Signal as SignalIcon,
  X,
} from 'lucide-react';
import { Signal, WorkflowEvent } from '../types';
import {
  activeNodeOf,
  applyWorkflowEvents,
  buildWorkflow,
  isOpenSignalStatus,
  telegramStatusText,
  workflowKind,
  workflowKindLabel,
  type WorkflowNode,
  type WorkflowNodeState,
} from '../lib/signalWorkflow';

type StreamFilter = 'all' | 'daily' | 'rsi50' | 'swing' | 'other';
type StatusFilter = 'all' | 'active' | 'tp1' | 'tp2' | 'sl';

interface Props {
  signals: Signal[];
  onRefresh: () => void;
  liveConnected?: boolean;
  selectedSignalId?: string | null;
  onSelectSignal?: (id: string) => void;
}

const STATE_LABEL: Record<WorkflowNodeState, string> = {
  done: 'Xong',
  active: 'Đang chạy',
  waiting: 'Chờ',
  blocked: 'Chặn',
};

const STATE_BADGE: Record<WorkflowNodeState, string> = {
  done: 'border-emerald-500/30 bg-emerald-500/10 text-emerald-300',
  active: 'border-amber-400/40 bg-amber-500/10 text-amber-300',
  waiting: 'border-neutral-700 bg-neutral-900 text-neutral-400',
  blocked: 'border-rose-500/30 bg-rose-500/10 text-rose-300',
};

const STATE_DOT: Record<WorkflowNodeState, string> = {
  done: 'bg-emerald-400',
  active: 'bg-amber-400 animate-pulse',
  waiting: 'bg-neutral-600',
  blocked: 'bg-rose-400',
};

const FILTERS: Array<{ id: StreamFilter; label: string }> = [
  { id: 'all', label: 'Tất cả' },
  { id: 'daily', label: 'Daily View' },
  { id: 'rsi50', label: 'RSI50 Swing' },
  { id: 'swing', label: 'Swing Shadow' },
  { id: 'other', label: 'Khác' },
];

const STATUS_FILTERS: Array<{ id: StatusFilter; label: string }> = [
  { id: 'all', label: 'Mọi trạng thái' },
  { id: 'active', label: 'Active' },
  { id: 'tp1', label: 'TP1' },
  { id: 'tp2', label: 'TP2' },
  { id: 'sl', label: 'SL / Huỷ' },
];

function streamOf(signal: Signal): StreamFilter {
  const kind = workflowKind(signal);
  if (kind === 'daily') return 'daily';
  if (kind === 'rsi50') return 'rsi50';
  if (kind === 'swing') return 'swing';
  return 'other';
}

function statusOf(signal: Signal): StatusFilter {
  if (signal.status === 'Active') return 'active';
  if (signal.status === 'Target1Hit' || signal.status === 'Target1Closed') return 'tp1';
  if (signal.status === 'Target2Hit') return 'tp2';
  if (signal.status === 'StopLossHit' || signal.status === 'Cancelled') return 'sl';
  return 'all';
}

function stateCardClass(state: WorkflowNodeState, selected: boolean): string {
  const base =
    state === 'done'
      ? 'border-emerald-500/35 bg-emerald-500/[0.035]'
      : state === 'active'
        ? 'border-amber-400/60 bg-amber-500/[0.07] shadow-[0_0_24px_rgba(251,191,36,0.10)]'
        : state === 'blocked'
          ? 'border-rose-500/35 bg-rose-500/[0.035]'
          : 'border-neutral-800 bg-neutral-950/45 opacity-80';
  return `${base} ${selected ? 'ring-2 ring-amber-400/50 ring-offset-2 ring-offset-neutral-950' : ''}`;
}

function StateIcon({ state }: { state: WorkflowNodeState }) {
  if (state === 'done') return <Check className="w-3.5 h-3.5 text-emerald-300" />;
  if (state === 'active') return <Radio className="w-3.5 h-3.5 text-amber-300" />;
  if (state === 'blocked') return <X className="w-3.5 h-3.5 text-rose-300" />;
  return <Circle className="w-3.5 h-3.5 text-neutral-600" />;
}

function fmtTime(value?: string): string {
  return value ?? '—';
}

function signalLabel(signal: Signal): string {
  const time = new Date(signal.created_at).toLocaleString('vi-VN', {
    day: '2-digit',
    month: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
  });
  return `${workflowKindLabel(signal)} · ${signal.signal_type} · ${time}`;
}

export const WorkflowPanel: React.FC<Props> = ({
  signals,
  onRefresh,
  liveConnected = false,
  selectedSignalId,
  onSelectSignal,
}) => {
  const [internalSelectedId, setInternalSelectedId] = useState<string | null>(null);
  const [selectedNodeId, setSelectedNodeId] = useState<string | null>(null);
  const [filter, setFilter] = useState<StreamFilter>('all');
  const [statusFilter, setStatusFilter] = useState<StatusFilter>('all');
  const [lastSync, setLastSync] = useState<number>(Date.now());
  const [events, setEvents] = useState<WorkflowEvent[]>([]);
  const [refreshTick, setRefreshTick] = useState(0);
  const [, setClock] = useState(0);

  const orderedSignals = useMemo(
    () =>
      [...signals].sort((a, b) => {
        const liveDelta = Number(Boolean(a.is_simulated)) - Number(Boolean(b.is_simulated));
        if (liveDelta !== 0) return liveDelta;
        return new Date(b.created_at).getTime() - new Date(a.created_at).getTime();
      }),
    [signals],
  );

  const counts = useMemo(() => {
    const result: Record<StreamFilter, number> = {
      all: orderedSignals.length,
      daily: 0,
      rsi50: 0,
      swing: 0,
      other: 0,
    };
    for (const signal of orderedSignals) result[streamOf(signal)] += 1;
    return result;
  }, [orderedSignals]);

  const statusCounts = useMemo(() => {
    const result: Record<StatusFilter, number> = {
      all: orderedSignals.length,
      active: 0,
      tp1: 0,
      tp2: 0,
      sl: 0,
    };
    for (const signal of orderedSignals) result[statusOf(signal)] += 1;
    return result;
  }, [orderedSignals]);

  const filteredSignals = useMemo(
    () =>
      orderedSignals.filter((signal) => {
        const streamMatch = filter === 'all' || streamOf(signal) === filter;
        const statusMatch = statusFilter === 'all' || statusOf(signal) === statusFilter;
        return streamMatch && statusMatch;
      }),
    [filter, orderedSignals, statusFilter],
  );

  const preferredId = filteredSignals[0]?.id ?? orderedSignals[0]?.id ?? null;
  const effectiveSelectedId =
    (selectedSignalId && signals.some((signal) => signal.id === selectedSignalId)
      ? selectedSignalId
      : null) ??
    (internalSelectedId && signals.some((signal) => signal.id === internalSelectedId)
      ? internalSelectedId
      : null);

  const selected = useMemo(
    () =>
      signals.find((signal) => signal.id === effectiveSelectedId) ??
      filteredSignals[0] ??
      orderedSignals[0] ??
      null,
    [effectiveSelectedId, filteredSignals, orderedSignals, signals],
  );

  useEffect(() => {
    setLastSync(Date.now());
  }, [signals]);

  useEffect(() => {
    const timer = setInterval(() => setClock((value) => value + 1), 30_000);
    return () => clearInterval(timer);
  }, []);

  useEffect(() => {
    if (!effectiveSelectedId && preferredId) {
      setInternalSelectedId(preferredId);
    }
  }, [effectiveSelectedId, preferredId]);

  // External selection (history table "Workflow" button) should reveal the
  // matching stream instead of being hidden by the active filter.
  useEffect(() => {
    if (!selectedSignalId) return;
    const signal = signals.find((item) => item.id === selectedSignalId);
    if (signal && filter !== 'all' && streamOf(signal) !== filter) {
      setFilter('all');
    }
    if (signal && statusFilter !== 'all' && statusOf(signal) !== statusFilter) {
      setStatusFilter('all');
    }
  }, [filter, selectedSignalId, signals, statusFilter]);

  useEffect(() => {
    if (!selected?.id) {
      setEvents([]);
      return;
    }
    let cancelled = false;
    let load = () => {
      const id = selected.id;
      fetchWorkflowEvents(id)
        .then((response) => {
          if (!cancelled) setEvents(response.events ?? []);
        })
        .catch(() => {
          if (!cancelled) setEvents([]);
        });
    };
    load();
    // Workers may append workflow events a moment after the signal SSE frame;
    // one delayed refetch catches that ordering window.
    const retry = window.setTimeout(load, 1500);
    return () => {
      cancelled = true;
      window.clearTimeout(retry);
    };
  }, [selected?.id, selected?.status, selected?.outcome_at, refreshTick]);

  const nodes = useMemo(
    () => applyWorkflowEvents(buildWorkflow(selected), events),
    [events, selected],
  );
  const selectedNode =
    nodes.find((node) => node.id === selectedNodeId) ?? activeNodeOf(nodes, selected);

  useEffect(() => {
    setSelectedNodeId(activeNodeOf(nodes, selected)?.id ?? null);
  }, [selected?.id, selected?.status, nodes]);

  const selectSignal = (id: string) => {
    setInternalSelectedId(id);
    onSelectSignal?.(id);
  };

  const applyFilter = (nextFilter: StreamFilter) => {
    setFilter(nextFilter);
    const list = orderedSignals.filter((signal) => {
      const streamMatch = nextFilter === 'all' || streamOf(signal) === nextFilter;
      const statusMatch = statusFilter === 'all' || statusOf(signal) === statusFilter;
      return streamMatch && statusMatch;
    });
    if (!list.some((signal) => signal.id === selected?.id)) {
      const next = list[0];
      if (next) selectSignal(next.id);
    }
  };

  const applyStatusFilter = (nextFilter: StatusFilter) => {
    setStatusFilter(nextFilter);
    const list = orderedSignals.filter((signal) => {
      const streamMatch = filter === 'all' || streamOf(signal) === filter;
      const statusMatch = nextFilter === 'all' || statusOf(signal) === nextFilter;
      return streamMatch && statusMatch;
    });
    if (!list.some((signal) => signal.id === selected?.id)) {
      const next = list[0];
      if (next) selectSignal(next.id);
    }
  };

  const moveStation = (delta: number) => {
    if (nodes.length === 0) return;
    const current = Math.max(
      0,
      nodes.findIndex((node) => node.id === selectedNode?.id),
    );
    const nextIndex = Math.min(Math.max(current + delta, 0), nodes.length - 1);
    const next = nodes[nextIndex];
    if (!next) return;
    setSelectedNodeId(next.id);
    requestAnimationFrame(() => {
      document
        .getElementById(`station-${next.id}`)
        ?.scrollIntoView({ behavior: 'smooth', inline: 'center', block: 'nearest' });
    });
  };

  const onStationKeyDown = (event: React.KeyboardEvent<HTMLDivElement>) => {
    if (event.key === 'ArrowRight' || event.key === 'ArrowDown') {
      event.preventDefault();
      moveStation(1);
    } else if (event.key === 'ArrowLeft' || event.key === 'ArrowUp') {
      event.preventDefault();
      moveStation(-1);
    } else if (event.key === 'Home') {
      event.preventDefault();
      moveStation(-nodes.length);
    } else if (event.key === 'End') {
      event.preventDefault();
      moveStation(nodes.length);
    }
  };

  return (
    <section
      id="signal-workflow"
      className="relative overflow-hidden rounded-2xl border border-neutral-800 bg-[#080b10] shadow-[0_24px_80px_rgba(0,0,0,0.35)]"
    >
      <div
        className="pointer-events-none absolute inset-0 opacity-[0.16]"
        style={{
          backgroundImage:
            'linear-gradient(rgba(148,163,184,0.16) 1px, transparent 1px), linear-gradient(90deg, rgba(148,163,184,0.16) 1px, transparent 1px)',
          backgroundSize: '28px 28px',
        }}
      />
      <div className="pointer-events-none absolute -top-24 right-0 h-56 w-56 rounded-full bg-amber-500/10 blur-3xl" />
      <div className="pointer-events-none absolute -bottom-24 left-1/3 h-48 w-48 rounded-full bg-cyan-500/[0.06] blur-3xl" />

      <div className="relative p-4 md:p-5 flex flex-col gap-4">
        <div className="flex flex-wrap items-start justify-between gap-3">
          <div className="flex items-start gap-3">
            <div className="w-10 h-10 rounded-xl border border-amber-500/30 bg-amber-500/10 flex items-center justify-center shrink-0 shadow-inner shadow-amber-500/10">
              <LayoutDashboard className="w-5 h-5 text-amber-300" />
            </div>
            <div>
              <div className="flex flex-wrap items-center gap-2">
                <span className="text-[9px] font-mono font-bold uppercase tracking-[0.24em] text-amber-300/70">
                  Operations Desk
                </span>
                <span className="text-[9px] font-mono text-neutral-600">/</span>
                <span className="text-[9px] font-mono font-bold uppercase tracking-[0.18em] text-neutral-500">
                  Signal Workflow
                </span>
              </div>
              <h3 className="text-base font-bold tracking-tight text-white mt-1">
                Signal Operations Center
              </h3>
              <p className="text-[11px] text-neutral-400 mt-1 max-w-2xl">
                Theo dõi một signal đi qua từng trạm: plan → trigger → gate → signal → Telegram → TP/SL.
                Chọn signal ở queue bên trái hoặc click node để xem chi tiết.
              </p>
            </div>
          </div>

          <div className="flex flex-wrap items-center gap-2">
            <div className="flex items-center gap-2 rounded-lg border border-neutral-800 bg-neutral-950/80 px-2.5 py-1.5">
              <span className={`w-1.5 h-1.5 rounded-full ${liveConnected ? 'bg-emerald-400 animate-pulse' : 'bg-amber-400'}`} />
              <span className="text-[10px] font-mono font-bold text-neutral-300">
                {liveConnected ? 'LIVE · SSE' : 'FALLBACK'}
              </span>
              <span className="text-[10px] font-mono text-neutral-600">·</span>
              <span className="text-[10px] font-mono text-neutral-500">
                {events.length > 0 ? `${events.length} event log` : 'inferred'}
              </span>
            </div>
            <button
              onClick={() => {
                onRefresh();
                setLastSync(Date.now());
                setRefreshTick((value) => value + 1);
              }}
              className="inline-flex items-center gap-1.5 rounded-lg border border-neutral-700 bg-neutral-950 px-2.5 py-1.5 text-[11px] font-mono text-neutral-300 hover:text-white hover:border-neutral-600 transition-colors cursor-pointer"
            >
              <RefreshCw className="w-3 h-3" />
              Refresh
            </button>
          </div>
        </div>

        <div className="grid grid-cols-1 xl:grid-cols-[300px_minmax(0,1fr)] gap-4">
          <aside className="rounded-xl border border-neutral-800 bg-neutral-950/70 flex flex-col min-h-0">
            <div className="flex items-center justify-between gap-2 border-b border-neutral-800 px-3 py-2.5">
              <div className="flex items-center gap-2">
                <SignalIcon className="w-3.5 h-3.5 text-amber-300" />
                <span className="text-[10px] font-mono font-bold uppercase tracking-wider text-neutral-300">
                  Signal Queue
                </span>
              </div>
              <span className="text-[10px] font-mono text-neutral-500">{filteredSignals.length}</span>
            </div>

            <div className="flex flex-wrap items-center gap-1 border-b border-neutral-800 px-2 py-2">
              <Filter className="w-3 h-3 text-neutral-600 ml-1 mr-1" />
              {FILTERS.map((item) => (
                <button
                  key={item.id}
                  onClick={() => applyFilter(item.id)}
                  className={`rounded-md px-2 py-1 text-[9px] font-mono transition-colors ${
                    filter === item.id
                      ? 'bg-amber-500/15 text-amber-200 border border-amber-500/25'
                      : 'text-neutral-500 hover:text-neutral-300 border border-transparent'
                  }`}
                >
                  {item.label} <span className="text-neutral-600">{counts[item.id]}</span>
                </button>
              ))}
            </div>

            <div className="flex flex-wrap items-center gap-1 border-b border-neutral-800 px-2 py-2">
              {STATUS_FILTERS.map((item) => (
                <button
                  key={item.id}
                  onClick={() => applyStatusFilter(item.id)}
                  className={`rounded-md px-2 py-1 text-[9px] font-mono transition-colors ${
                    statusFilter === item.id
                      ? 'bg-neutral-800 text-neutral-100 border border-neutral-600'
                      : 'text-neutral-500 hover:text-neutral-300 border border-transparent'
                  }`}
                >
                  {item.label} <span className="text-neutral-600">{statusCounts[item.id]}</span>
                </button>
              ))}
            </div>

            <div className="max-h-[380px] overflow-y-auto p-2 flex flex-col gap-1.5">
              {filteredSignals.length === 0 ? (
                <div className="rounded-lg border border-dashed border-neutral-800 p-3 text-[10px] font-mono text-neutral-500">
                  Chưa có signal trong nhóm này.
                </div>
              ) : (
                filteredSignals.map((signal) => {
                  const isSelected = signal.id === selected?.id;
                  const isLive = isOpenSignalStatus(signal.status);
                  return (
                    <button
                      key={signal.id}
                      onClick={() => selectSignal(signal.id)}
                      className={`w-full rounded-lg border px-2.5 py-2 text-left transition-colors ${
                        isSelected
                          ? 'border-amber-400/45 bg-amber-500/10'
                          : 'border-neutral-800 bg-neutral-950/50 hover:border-neutral-700 hover:bg-neutral-900/60'
                      }`}
                    >
                      <div className="flex items-center justify-between gap-2">
                        <span className={`text-[9px] font-mono font-bold ${
                          streamOf(signal) === 'daily'
                            ? 'text-amber-300'
                            : streamOf(signal) === 'rsi50'
                              ? 'text-cyan-300'
                              : streamOf(signal) === 'swing'
                                ? 'text-sky-300'
                                : 'text-neutral-400'
                        }`}>
                          {workflowKindLabel(signal)}
                        </span>
                        <span className={`w-1.5 h-1.5 rounded-full ${isLive ? 'bg-emerald-400' : 'bg-neutral-600'}`} />
                      </div>
                      <div className="mt-1 flex items-center justify-between gap-2">
                        <span className={`text-[11px] font-bold ${signal.signal_type === 'BUY' ? 'text-emerald-300' : 'text-rose-300'}`}>
                          {signal.signal_type}
                        </span>
                        <span className="text-[9px] font-mono text-neutral-500">
                          {new Date(signal.created_at).toLocaleTimeString('vi-VN', { hour: '2-digit', minute: '2-digit' })}
                        </span>
                      </div>
                      <div className="mt-0.5 flex items-center justify-between gap-2 text-[9px] font-mono text-neutral-500">
                        <span className="truncate">{signal.status}</span>
                        <span className="truncate">E {signal.entry_price.toFixed(2)}</span>
                      </div>
                    </button>
                  );
                })
              )}
            </div>
          </aside>

          <div className="min-w-0 rounded-xl border border-neutral-800 bg-neutral-950/55 p-3 md:p-4 flex flex-col gap-3">
            {selected ? (
              <>
                <div className="flex flex-wrap items-start justify-between gap-3">
                  <div className="min-w-0">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className={`rounded-md border px-2 py-0.5 text-[9px] font-mono font-bold ${
                        streamOf(selected) === 'daily'
                          ? 'border-amber-500/30 bg-amber-500/10 text-amber-300'
                          : streamOf(selected) === 'rsi50'
                            ? 'border-cyan-500/30 bg-cyan-500/10 text-cyan-300'
                            : streamOf(selected) === 'swing'
                              ? 'border-sky-500/30 bg-sky-500/10 text-sky-300'
                              : 'border-neutral-700 bg-neutral-900 text-neutral-400'
                      }`}>
                        {workflowKindLabel(selected)}
                      </span>
                      <span className={`text-[11px] font-bold ${selected.signal_type === 'BUY' ? 'text-emerald-300' : 'text-rose-300'}`}>
                        {selected.signal_type}
                      </span>
                      <span className="text-[10px] font-mono text-neutral-500 truncate">
                        {selected.id}
                      </span>
                    </div>
                    <div className="mt-1 flex flex-wrap items-center gap-x-3 gap-y-1 text-[10px] font-mono text-neutral-400">
                      <span>E <b className="text-white">{selected.entry_price.toFixed(2)}</b></span>
                      <span>SL <b className="text-rose-300">{selected.stop_loss.toFixed(2)}</b></span>
                      <span>TP1 <b className="text-emerald-300">{selected.take_profit_1.toFixed(2)}</b></span>
                      <span>TP2 <b className="text-emerald-200">{selected.take_profit_2.toFixed(2)}</b></span>
                      <span>R:R <b className="text-amber-300">1:{selected.risk_reward_ratio.toFixed(2)}</b></span>
                    </div>
                  </div>
                  <div className="flex flex-col items-end gap-1 text-[10px] font-mono text-neutral-500">
                    <span>{new Date(selected.created_at).toLocaleString('vi-VN', { day: '2-digit', month: '2-digit', hour: '2-digit', minute: '2-digit' })}</span>
                    <span className="inline-flex items-center gap-1.5">
                      <ShieldCheck className="w-3 h-3 text-emerald-400/70" />
                      view-only · không auto-trade
                      {(selected.recommended_lot_size ?? 0) > 0
                        ? ` · ref ${selected.recommended_lot_size!.toFixed(2)} lot`
                        : ''}
                      {(selected.risk_amount_usd ?? 0) > 0
                        ? ` · $${selected.risk_amount_usd!.toFixed(2)}`
                        : ''}
                    </span>
                  </div>
                </div>

                <div className="flex items-start gap-2 rounded-lg border border-neutral-800 bg-neutral-900/50 px-3 py-2">
                  <Activity className="w-3.5 h-3.5 text-amber-300 mt-0.5 shrink-0" />
                  <div className="min-w-0 text-[10px] font-mono text-neutral-400">
                    <span className="text-neutral-500">CURRENT STATION:</span>{' '}
                    <span className="text-white font-bold">{selectedNode?.title ?? '—'}</span>
                    <span className="text-neutral-600"> · </span>
                    <span className={selectedNode?.state === 'blocked' ? 'text-rose-300' : selectedNode?.state === 'active' ? 'text-amber-300' : 'text-neutral-300'}>
                      {selectedNode ? STATE_LABEL[selectedNode.state] : '—'}
                    </span>
                    <span className="text-neutral-700">·</span>
                    <span className="text-neutral-500">← → chuyển station</span>
                  </div>
                </div>

                <div
                  className="overflow-x-auto pb-1 outline-none focus-visible:ring-2 focus-visible:ring-amber-400/40 rounded-lg"
                  tabIndex={0}
                  role="toolbar"
                  aria-label="Workflow stations — dùng phím trái phải để di chuyển"
                  onKeyDown={onStationKeyDown}
                >
                  <div className="flex min-w-max items-stretch gap-0">
                    {nodes.map((node, index) => (
                      <React.Fragment key={node.id}>
                        <button
                          id={`station-${node.id}`}
                          onClick={() => setSelectedNodeId(node.id)}
                          aria-pressed={selectedNode?.id === node.id}
                          className={`w-[180px] shrink-0 rounded-lg border p-3 text-left flex flex-col gap-2 transition-all cursor-pointer ${stateCardClass(node.state, selectedNode?.id === node.id)}`}
                        >
                          <div className="flex items-center justify-between gap-2">
                            <div className="flex items-center gap-1.5 min-w-0">
                              <span className={`w-1.5 h-1.5 rounded-full shrink-0 ${STATE_DOT[node.state]}`} />
                              <span className="text-[9px] font-mono uppercase tracking-wider text-neutral-500">
                                STATION {String(index + 1).padStart(2, '0')}
                              </span>
                            </div>
                            <StateIcon state={node.state} />
                          </div>
                          <div className="text-[11px] font-bold text-white leading-snug">{node.title}</div>
                          <div className="text-[10px] text-neutral-400 leading-relaxed line-clamp-3 min-h-[30px]">
                            {node.detail}
                          </div>
                          <div className="mt-auto flex items-center justify-between gap-2 pt-1 border-t border-neutral-800/60">
                            <span className="text-[9px] font-mono text-neutral-500">{STATE_LABEL[node.state]}</span>
                            <span className="text-[9px] font-mono text-neutral-500 truncate">{fmtTime(node.time)}</span>
                          </div>
                        </button>
                        {index < nodes.length - 1 && (
                          <div className="flex w-8 shrink-0 items-center justify-center">
                            <div className={`h-px w-4 ${node.state === 'done' ? 'bg-emerald-500/50' : 'bg-neutral-800'}`} />
                            <ChevronRight className={`w-3.5 h-3.5 ${node.state === 'done' ? 'text-emerald-500/60' : 'text-neutral-700'}`} />
                          </div>
                        )}
                      </React.Fragment>
                    ))}
                  </div>
                </div>

                {selectedNode && (
                  <div className="grid grid-cols-1 md:grid-cols-[minmax(0,1fr)_220px] gap-3">
                    <div className="rounded-lg border border-neutral-800 bg-neutral-950/70 p-3">
                      <div className="flex items-center justify-between gap-2">
                        <div className="flex items-center gap-2">
                          <span className={`w-1.5 h-1.5 rounded-full ${STATE_DOT[selectedNode.state]}`} />
                          <span className="text-[10px] font-mono font-bold uppercase tracking-wider text-neutral-300">
                            Station detail
                          </span>
                        </div>
                        <span className={`rounded border px-1.5 py-0.5 text-[9px] font-mono font-bold ${STATE_BADGE[selectedNode.state]}`}>
                          {STATE_LABEL[selectedNode.state]}
                        </span>
                      </div>
                      <div className="mt-2 text-[12px] font-bold text-white">{selectedNode.title}</div>
                      <p className="mt-1 text-[10px] leading-relaxed text-neutral-400">{selectedNode.detail}</p>
                      <div className="mt-2 flex items-center gap-2 text-[9px] font-mono text-neutral-500">
                        <Clock className="w-3 h-3" />
                        {fmtTime(selectedNode.time)}
                        <span className="text-neutral-700">·</span>
                        Click node để đổi station
                      </div>
                    </div>
                    <div className="rounded-lg border border-neutral-800 bg-neutral-950/70 p-3">
                      <div className="text-[9px] font-mono font-bold uppercase tracking-wider text-neutral-500">
                        Signal snapshot
                      </div>
                      <div className="mt-2 grid grid-cols-2 gap-2 text-[10px] font-mono">
                        <div>
                          <div className="text-neutral-500">Status</div>
                          <div className="text-white font-bold">{selected.status}</div>
                        </div>
                        <div>
                          <div className="text-neutral-500">Telegram</div>
                          <div className={telegramStatusText(selected, events) === 'failed' ? 'text-rose-300' : telegramStatusText(selected, events) === 'pending' ? 'text-neutral-400' : 'text-emerald-300'}>
                            {telegramStatusText(selected, events)}
                          </div>
                        </div>
                        <div>
                          <div className="text-neutral-500">Trigger</div>
                          <div className="text-neutral-200">
                            {selected.candle_timestamp
                              ? new Date(selected.candle_timestamp + 15 * 60 * 1000).toLocaleTimeString('vi-VN', { hour: '2-digit', minute: '2-digit' })
                              : '—'}
                          </div>
                        </div>
                        <div>
                          <div className="text-neutral-500">Outcome</div>
                          <div className="text-neutral-200">
                            {selected.outcome_at ? new Date(selected.outcome_at).toLocaleTimeString('vi-VN', { hour: '2-digit', minute: '2-digit' }) : '—'}
                          </div>
                        </div>
                      </div>
                      <div className="mt-2 flex items-center gap-1.5 text-[9px] font-mono text-neutral-500">
                        <ArrowRight className="w-3 h-3" />
                        Dashboard sync: {Math.max(0, Math.round((Date.now() - lastSync) / 1000))}s ago
                      </div>
                    </div>
                  </div>
                )}
              </>
            ) : (
              <div className="rounded-lg border border-dashed border-neutral-800 p-5 text-center">
                <GitBranch className="w-6 h-6 text-neutral-600 mx-auto" />
                <p className="mt-2 text-xs font-semibold text-neutral-300">Chưa có signal</p>
                <p className="mt-1 text-[10px] text-neutral-500">
                  Pipeline Daily View đang chờ plan/trigger. Khi có signal, workflow sẽ tự chọn signal live mới nhất.
                </p>
              </div>
            )}
          </div>
        </div>

        <div className="rounded-xl border border-neutral-800 bg-neutral-950/60 p-3">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex items-center gap-2">
              <Clock className="w-3.5 h-3.5 text-neutral-500" />
              <h4 className="text-[10px] font-mono font-bold uppercase tracking-wider text-neutral-400">
                Workflow History
              </h4>
              {selected && (
                <span className="text-[9px] font-mono text-neutral-600 truncate">{selected.id}</span>
              )}
            </div>
            <span className="text-[9px] font-mono text-neutral-600">
              {events.length > 0
                ? 'Nguồn: workflow event log exact + suy ra cho bước còn thiếu'
                : 'Các bước trước signal được suy ra từ citation/state'}
            </span>
          </div>
          <div className="mt-2 grid grid-cols-1 md:grid-cols-2 gap-x-6 gap-y-1.5">
            {nodes.map((node, index) => (
              <button
                key={`history-${node.id}`}
                onClick={() => setSelectedNodeId(node.id)}
                className={`flex items-start gap-2 rounded px-1.5 py-1 text-left text-[10px] font-mono transition-colors hover:bg-neutral-900/80 ${
                  selectedNode?.id === node.id ? 'bg-neutral-900/80 ring-1 ring-neutral-700' : ''
                }`}
              >
                <span className="w-5 shrink-0 text-neutral-600">{String(index + 1).padStart(2, '0')}</span>
                <span className={`mt-1 w-1.5 h-1.5 rounded-full shrink-0 ${STATE_DOT[node.state]}`} />
                <span className="w-20 shrink-0 text-neutral-500">{fmtTime(node.time)}</span>
                <span className="w-32 shrink-0 text-neutral-200 font-semibold">{node.title}</span>
                <span className="text-neutral-500 leading-relaxed">{node.detail}</span>
              </button>
            ))}
          </div>
        </div>
      </div>
    </section>
  );
};
