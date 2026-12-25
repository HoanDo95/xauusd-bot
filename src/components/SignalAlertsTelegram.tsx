'use client';

import React, { useMemo, useState } from 'react';
import {
  Rsi50SwingResponse,
  Signal,
  SwingFtmoRecord,
  SwingFtmoShadowResponse,
  SwingShadowResponse,
  TopdownPaResponse,
  TopdownPaRecord,
} from '../types';
import {
  buildWorkflow,
  isOpenSignalStatus,
  isOpenTopdownRecord,
  workflowKindLabel,
  type WorkflowNode,
} from '../lib/signalWorkflow';
import { TELEGRAM_WALLPAPER_URL } from '../lib/telegramTheme';
import { WorkflowPanel } from './WorkflowPanel';

type ChatId = 'live' | 'shadow_ftmo' | 'swing_shadow' | 'rsi50' | 'topdown' | 'workflow';
type FolderId = 'all' | 'live' | 'shadow' | 'swing';

interface Props {
  signals: Signal[];
  swingFtmoShadow: SwingFtmoShadowResponse | null;
  swingShadow: SwingShadowResponse | null;
  rsi50Swing: Rsi50SwingResponse | null;
  topdownPa: TopdownPaResponse | null;
  liveConnected: boolean;
  selectedSignalId: string | null;
  onSelectSignal: (id: string) => void;
  onRefresh: () => void;
  onInspectSignal: (signal: Signal) => void;
}

interface ChatMeta {
  id: ChatId;
  folder: Exclude<FolderId, 'all'>;
  label: string;
  subtitle: string;
  icon: string;
  avatar: string;
}

const CHAT_META: ChatMeta[] = [
  {
    id: 'live',
    folder: 'live',
    label: 'Live Signals',
    subtitle: 'Daily View · RSI50 Swing · Swing FTMO 0.01 · Top-Down V2.2 · view-only',
    icon: '⚡',
    avatar: 'from-emerald-500 to-teal-700',
  },
  {
    id: 'shadow_ftmo',
    folder: 'shadow',
    label: 'Shadow FTMO 0.05',
    subtitle: 'Research snapshot 0.05 lot · 3 variants (filter_struct_15_20 · fixed_sl_15 · cap_struct_15) (live chạy 0.01 lot)',
    icon: '✦',
    avatar: 'from-violet-500 to-indigo-700',
  },
  {
    id: 'swing_shadow',
    folder: 'shadow',
    label: 'Swing Shadow',
    subtitle: 'Legacy deterministic swing shadow · structural SL/TP · journal-only',
    icon: 'S',
    avatar: 'from-sky-500 to-cyan-700',
  },
  {
    id: 'rsi50',
    folder: 'swing',
    label: 'RSI50 Swing',
    subtitle: 'H4 divergence → M15 RSI 45–55 → EMA/S-R rejection · view-only',
    icon: 'R',
    avatar: 'from-cyan-500 to-blue-700',
  },
  {
    id: 'topdown',
    folder: 'shadow',
    label: 'Top-Down PA',
    subtitle: 'Research snapshot · Breakout VA single TP · strong trend · min risk ATR 1.0 (live ở Live Signals)',
    icon: 'TD',
    avatar: 'from-amber-500 to-orange-700',
  },
  {
    id: 'workflow',
    folder: 'live',
    label: 'Workflow Live',
    subtitle: 'Sơ đồ từng bước của tín hiệu live đang chọn',
    icon: '🧭',
    avatar: 'from-fuchsia-500 to-purple-700',
  },
];

const FOLDERS: Array<{ id: FolderId; label: string }> = [
  { id: 'all', label: 'Tất cả' },
  { id: 'live', label: 'Live' },
  { id: 'shadow', label: 'Shadow' },
  { id: 'swing', label: 'Swing' },
];

const SHADOW_VARIANT_LABEL: Record<string, string> = {
  filter_struct_15_20: 'Filter SL cấu trúc 15–20',
  fixed_sl_15: 'Fixed SL 15',
  cap_struct_15: 'Cap SL cấu trúc ≤ 15',
};

function fmt(v?: number | null, d = 2): string {
  return typeof v === 'number' && Number.isFinite(v) ? v.toFixed(d) : '—';
}
function fmtR(v?: number | null): string {
  return typeof v === 'number' && Number.isFinite(v) ? `${v >= 0 ? '+' : ''}${v.toFixed(2)}R` : '—';
}
function fmtUsd(v?: number | null): string {
  return typeof v === 'number' && Number.isFinite(v)
    ? `${v >= 0 ? '+' : '-'}$${Math.abs(v).toFixed(2)}`
    : '—';
}
function fmtTime(iso?: string | null): string {
  if (!iso) return '—';
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  return d.toLocaleString('vi-VN', { hour12: false });
}
function shortTime(iso?: string | null): string {
  if (!iso) return '';
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return '';
  const today = new Date();
  if (d.toDateString() === today.toDateString()) {
    return d.toLocaleTimeString('vi-VN', { hour: '2-digit', minute: '2-digit', hour12: false });
  }
  return d.toLocaleDateString('vi-VN', { day: '2-digit', month: '2-digit' });
}

const statusTone = (status?: string) => {
  const s = (status || '').toUpperCase();
  if (s.includes('ACTIVE') || s.includes('ARMED') || s === 'OPEN') return 'border-amber-400/40 bg-amber-500/15 text-amber-200';
  if (s.includes('TARGET') || s.includes('TP1') || s.includes('TP2')) return 'border-emerald-400/40 bg-emerald-500/15 text-emerald-300';
  if (s.includes('STOP') || s.includes('SL') || s.includes('CANCEL') || s.includes('INVALID')) return 'border-rose-400/40 bg-rose-500/15 text-rose-300';
  return 'border-neutral-600 bg-neutral-800 text-neutral-300';
};

const sideTone = (side?: string) => {
  const s = (side || '').toUpperCase();
  if (s === 'BUY') return 'bg-emerald-500/20 text-emerald-300 border-emerald-400/30';
  if (s === 'SELL') return 'bg-rose-500/20 text-rose-300 border-rose-400/30';
  return 'bg-neutral-700/60 text-neutral-300 border-neutral-600';
};

const nodeDot = (state: WorkflowNode['state']) => {
  if (state === 'done') return 'bg-emerald-400';
  if (state === 'active') return 'bg-amber-400 animate-pulse';
  if (state === 'blocked') return 'bg-rose-400';
  return 'bg-neutral-600';
};

const nodeStateLabel = (state: WorkflowNode['state']) => {
  if (state === 'done') return 'Xong';
  if (state === 'active') return 'Đang chạy';
  if (state === 'blocked') return 'Chặn';
  return 'Chờ';
};

const Bubble: React.FC<{
  icon: string;
  avatar: string;
  children: React.ReactNode;
  onClick?: () => void;
  className?: string;
}> = ({ icon, avatar, children, onClick, className }) => (
  <div className="flex items-end gap-2 mb-1.5">
    <div className={`mb-0.5 h-8 w-8 shrink-0 rounded-full bg-gradient-to-br ${avatar} flex items-center justify-center text-[10px] font-bold text-white shadow`}>
      {icon}
    </div>
    <article
      onClick={onClick}
      className={`max-w-[88%] md:max-w-[76%] rounded-2xl rounded-bl-sm border border-white/5 bg-[#212121] px-3 py-2 shadow-lg ${className ?? ''}`}
    >
      {children}
    </article>
  </div>
);

const BubbleHeader: React.FC<{ badges: React.ReactNode; time?: string }> = ({ badges, time }) => (
  <div className="flex flex-wrap items-center gap-1.5 mb-1">
    {badges}
    <span className="ml-auto text-[9px] font-mono text-neutral-500">{time}</span>
  </div>
);

const LiveBubble: React.FC<{ signal: Signal; onInspect: () => void }> = ({ signal, onInspect }) => {
  const nodes = buildWorkflow(signal).filter((n) => n.id !== 'telegram');
  const kind = workflowKindLabel(signal);
  return (
    <Bubble icon={signal.signal_type === 'BUY' ? '▲' : '▼'} avatar="from-emerald-500 to-teal-700" onClick={onInspect} className="cursor-pointer hover:border-white/15">
      <BubbleHeader
        badges={
          <>
            <span className="px-1.5 py-0.5 rounded border border-indigo-400/35 bg-indigo-500/15 text-[9px] font-mono font-bold text-indigo-200">
              {kind}
            </span>
            <span className={`px-1.5 py-0.5 rounded border text-[9px] font-mono font-bold ${sideTone(signal.signal_type)}`}>
              {signal.signal_type}
            </span>
            <span className={`px-1.5 py-0.5 rounded border text-[9px] font-mono font-bold ${statusTone(signal.status)}`}>
              {signal.status}
            </span>
            {signal.is_simulated && (
              <span className="px-1.5 py-0.5 rounded border border-neutral-600 bg-neutral-800 text-[9px] font-mono text-neutral-400">SIM</span>
            )}
          </>
        }
        time={fmtTime(signal.created_at)}
      />
      <div className="text-[12px] font-bold text-white">
        {signal.symbol} · {signal.timeframe} · Entry {fmt(signal.entry_price)} · SL {fmt(signal.stop_loss)} · TP1 {fmt(signal.take_profit_1)} · TP2 {fmt(signal.take_profit_2)}
      </div>
      <div className="mt-0.5 text-[10px] font-mono text-neutral-400">
        R:R {fmt(signal.risk_reward_ratio)} · risk {fmt(signal.risk_points)} giá · confluence {signal.confluence_score ?? '—'}/100
      </div>
      {signal.price_action_notes && (
        <div className="mt-1 text-[11px] text-neutral-300 leading-relaxed">{signal.price_action_notes.split('\n')[0]}</div>
      )}
      {(signal.entry_reason || signal.sl_reason) && (
        <div className="mt-1.5 rounded-lg border border-white/5 bg-black/25 px-2.5 py-1.5 flex flex-col gap-1 text-[10px] leading-snug">
          {signal.entry_reason && (
            <div className="text-neutral-300">
              <span className="font-mono font-semibold text-emerald-300">Vì sao Entry:</span>{' '}
              {signal.entry_reason}
            </div>
          )}
          {signal.sl_reason && (
            <div className="text-neutral-300">
              <span className="font-mono font-semibold text-rose-300">Vì sao SL:</span>{' '}
              {signal.sl_reason}
            </div>
          )}
        </div>
      )}
      <div className="mt-2 rounded-xl border border-white/5 bg-black/25 px-2.5 py-2 flex flex-col gap-1">
        {nodes.map((node, idx) => (
          <div key={node.id} className="flex items-start gap-2 text-[10px] leading-snug">
            <span className={`mt-1.5 h-1.5 w-1.5 rounded-full shrink-0 ${nodeDot(node.state)}`} />
            <span className="text-neutral-300">
              <span className="font-mono text-neutral-500">{idx + 1}.</span>{' '}
              <span className="font-semibold text-neutral-100">{node.title}</span>
              <span className="text-neutral-400"> — {node.detail}</span>
              <span className="ml-1 font-mono text-[9px] text-neutral-500">[{nodeStateLabel(node.state)}]</span>
            </span>
          </div>
        ))}
      </div>
      <div className="mt-2 flex flex-wrap items-center gap-1 text-[9px] font-mono text-neutral-500">
        {['M15 CLOSE', 'PLAN', 'ARM', 'TRIGGER', 'GATES', 'SIGNAL', 'TP1', 'TP2/SL'].map((step, i) => (
          <React.Fragment key={step}>
            {i > 0 && <span className="text-neutral-600">→</span>}
            <span className="px-1.5 py-0.5 rounded bg-black/30 border border-white/5 text-neutral-300">{step}</span>
          </React.Fragment>
        ))}
      </div>
      <div className="mt-1.5 text-right text-[9px] font-mono text-neutral-500">Click bubble để mở chi tiết / Alert</div>
    </Bubble>
  );
};

const ShadowFtmoSummary: React.FC<{ data: SwingFtmoShadowResponse }> = ({ data }) => {
  const variants = data.summary?.variants ?? {};
  return (
    <div className="flex items-end gap-2 mb-2">
      <div className="mb-0.5 h-8 w-8 shrink-0 rounded-full bg-gradient-to-br from-violet-500 to-indigo-700 flex items-center justify-center text-[11px] font-bold text-white shadow">✦</div>
      <div className="max-w-[88%] rounded-2xl rounded-bl-sm border border-violet-400/20 bg-[#1c1b33] px-3 py-2 shadow-lg">
        <div className="text-[11px] font-bold text-white mb-1.5">Shadow FTMO 0.05 — guarded summary (read-only)</div>
        <div className="grid grid-cols-1 sm:grid-cols-3 gap-1.5">
          {['filter_struct_15_20', 'fixed_sl_15', 'cap_struct_15'].map((variant) => {
            const s = variants[variant];
            if (!s) return null;
            const g = s.guarded;
            const st = s.guardedStress;
            return (
              <div key={variant} className="rounded-xl border border-white/5 bg-black/25 px-2.5 py-2 text-[10px] font-mono text-neutral-300">
                <div className="font-bold text-white">{SHADOW_VARIANT_LABEL[variant] ?? variant}</div>
                <div className="mt-0.5">
                  closed {g.trades} · WR {g.winRate == null ? '—' : `${(g.winRate * 100).toFixed(1)}%`} · netR {fmtR(g.netR)} · PF {g.profitFactor == null ? '∞' : g.profitFactor.toFixed(2)}
                </div>
                <div className="text-neutral-500">
                  DD {g.maxDrawdownR.toFixed(2)}R ({g.maxDrawdownPct.toFixed(1)}%) · P&L {fmtUsd(g.netUsd)} · stress netR {fmtR(st.netR)}
                </div>
              </div>
            );
          })}
        </div>
        <div className="mt-1.5 text-[9px] font-mono text-neutral-500">
          Workflow: M15 CLOSE → HTF H4/D1 → TRIGGER htf_h4_d1 → VARIANT SL/TP → GUARDRAIL → OPEN → TP1/TP2/SL
        </div>
      </div>
    </div>
  );
};

const ShadowFtmoRecordBubble: React.FC<{ record: SwingFtmoRecord }> = ({ record }) => {
  const riskUsd = record.riskPoints * 5;
  const riskPct = (riskUsd / 10000) * 100;
  const closed = record.status !== 'OPEN';
  const rawBlocked = !record.accepted;
  const netUsd = (record.netR ?? 0) * record.riskPoints * 5;
  const outcomeClass = rawBlocked
    ? 'border-amber-400/25 bg-[#2a2114]'
    : record.status === 'TP1' || record.status === 'TP2'
      ? 'border-emerald-400/25 bg-[#12261f]'
      : record.status === 'SL'
        ? 'border-rose-400/25 bg-[#2a171b]'
        : 'border-white/5 bg-[#212121]';
  return (
    <>
      <Bubble icon={record.side === 'BUY' ? '▲' : '▼'} avatar="from-violet-500 to-indigo-700">
        <BubbleHeader
          badges={
            <>
              <span className={`px-1.5 py-0.5 rounded border text-[9px] font-mono font-bold ${record.accepted ? 'border-violet-400/35 bg-violet-500/15 text-violet-200' : 'border-amber-400/35 bg-amber-500/15 text-amber-200'}`}>
                {record.accepted ? 'SHADOW OPEN' : `BLOCKED${record.blockedReason ? ` · ${record.blockedReason}` : ''}`}
              </span>
              <span className="text-[10px] font-bold text-white">{SHADOW_VARIANT_LABEL[record.variant] ?? record.variant}</span>
              <span className={`px-1.5 py-0.5 rounded border text-[9px] font-mono font-bold ${sideTone(record.side)}`}>{record.side}</span>
            </>
          }
          time={fmtTime(record.createdAt)}
        />
        <div className="flex flex-col gap-1 text-[10px] leading-relaxed text-neutral-200">
          <div><span className="text-violet-300 font-mono">1.</span> <span className="text-neutral-400">Quét M15:</span> tín hiệu htf_h4_d1 (một tín hiệu/ngày VN)</div>
          <div><span className="text-violet-300 font-mono">2.</span> <span className="text-neutral-400">HTF:</span> H4 {record.h4Bias ?? '—'} · D1 {record.d1Bias ?? '—'}</div>
          <div><span className="text-violet-300 font-mono">3.</span> <span className="text-neutral-400">Variant:</span> Entry {fmt(record.entry)} · SL {fmt(record.stopLoss)} · TP1 {fmt(record.takeProfit1)} ({record.tp1R.toFixed(1)}R) · TP2 {fmt(record.takeProfit2)} ({record.tp2R.toFixed(1)}R)</div>
          <div><span className="text-violet-300 font-mono">4.</span> <span className="text-neutral-400">Risk 0.05 lot:</span> {record.riskPoints.toFixed(2)} giá ≈ ${riskUsd.toFixed(2)} ({riskPct.toFixed(2)}%)</div>
          <div><span className="text-violet-300 font-mono">5.</span> <span className="text-neutral-400">Guardrail:</span> {record.accepted ? <span className="text-emerald-300 font-semibold">ACCEPTED</span> : <span className="text-amber-300 font-semibold">BLOCKED · {record.blockedReason ?? 'guardrail'}</span>}</div>
        </div>
        <div className="mt-1.5 text-[9px] font-mono text-neutral-500">
          Workflow: M15 CLOSE → HTF FILTER → TRIGGER → GUARDRAIL → OPEN → TP1/TP2/SL
        </div>
      </Bubble>
      {closed && (
        <div className="flex items-end gap-2 mb-1.5 ml-7">
          <div className="max-w-[82%] rounded-2xl rounded-bl-sm border px-3 py-2 shadow-lg bg-[#212121] border-white/5">
            <div className={`rounded-2xl border px-3 py-2 ${outcomeClass}`}>
              <div className="flex flex-wrap items-center gap-1.5 mb-1">
                <span className={`px-1.5 py-0.5 rounded border text-[9px] font-mono font-bold ${rawBlocked ? 'border-amber-400/40 bg-amber-500/10 text-amber-200' : statusTone(record.status)}`}>
                  {rawBlocked ? `RAW OUTCOME · ${record.status}` : `OUTCOME · ${record.status}`}
                </span>
                <span className="text-[10px] text-neutral-300">{record.side} · {SHADOW_VARIANT_LABEL[record.variant] ?? record.variant}</span>
                <span className="ml-auto text-[9px] font-mono text-neutral-500">{fmtTime(record.closedAt)}</span>
              </div>
              <div className="text-[10px] font-mono text-neutral-200 flex flex-wrap gap-x-3 gap-y-0.5">
                <span>gross <span className="text-white">{fmtR(record.grossR)}</span></span>
                <span>net <span className={rawBlocked ? 'text-amber-200' : record.status === 'SL' ? 'text-rose-300' : 'text-emerald-300'}>{fmtR(record.netR)}</span></span>
                <span>stress <span className="text-neutral-300">{fmtR(record.netRStress)}</span></span>
                <span>0.05 lot <span className={rawBlocked ? 'text-amber-200' : netUsd >= 0 ? 'text-emerald-300' : 'text-rose-300'}>{fmtUsd(netUsd)}</span></span>
              </div>
              {rawBlocked && (
                <div className="mt-1 text-[9px] font-mono text-amber-300/90">
                  Raw outcome của lệnh bị guardrail chặn — không tính vào guarded stats/P&amp;L.
                </div>
              )}
              <div className="mt-1 text-[9px] font-mono text-neutral-500">
                Workflow: {rawBlocked ? 'BLOCKED → RAW TRACK M15' : 'OPEN → THEO DÕI M15'} → {record.status} → ĐÓNG
              </div>
            </div>
          </div>
        </div>
      )}
    </>
  );
};

const SummaryBubble: React.FC<{
  icon: string;
  avatar: string;
  title: string;
  lines: string[];
  workflow?: string;
}> = ({ icon, avatar, title, lines, workflow }) => (
  <Bubble icon={icon} avatar={avatar}>
    <div className="text-[11px] font-bold text-white mb-1">{title}</div>
    <div className="flex flex-col gap-0.5 text-[10px] font-mono text-neutral-300">
      {lines.map((line) => (
        <div key={line}>{line}</div>
      ))}
    </div>
    {workflow && <div className="mt-1.5 text-[9px] font-mono text-neutral-500">Workflow: {workflow}</div>}
  </Bubble>
);

const SimpleSignalBubble: React.FC<{
  signal: {
    id: string;
    side: string;
    status: string;
    entry: number;
    stop_loss: number;
    take_profit_1: number;
    take_profit_2: number;
    risk_points: number;
    risk_reward_ratio: number;
    created_at: string;
    outcome_at?: string | null;
    r_multiple?: number | null;
    notes?: string;
    cancel_reason?: string | null;
  };
  title: string;
  icon: string;
  avatar: string;
  workflow: string;
}> = ({ signal, title, icon, avatar, workflow }) => (
  <Bubble icon={icon} avatar={avatar}>
    <BubbleHeader
      badges={
        <>
          <span className={`px-1.5 py-0.5 rounded border text-[9px] font-mono font-bold ${sideTone(signal.side)}`}>{signal.side}</span>
          <span className={`px-1.5 py-0.5 rounded border text-[9px] font-mono font-bold ${statusTone(signal.status)}`}>{signal.status}</span>
          <span className="text-[10px] font-bold text-white">{title}</span>
        </>
      }
      time={fmtTime(signal.created_at)}
    />
    <div className="text-[11px] font-mono text-neutral-200">
      Entry {fmt(signal.entry)} · SL {fmt(signal.stop_loss)} · TP1 {fmt(signal.take_profit_1)} · TP2 {fmt(signal.take_profit_2)}
    </div>
    <div className="mt-0.5 text-[10px] font-mono text-neutral-400">
      risk {fmt(signal.risk_points)} giá · R:R {fmt(signal.risk_reward_ratio)}
      {signal.r_multiple != null ? ` · kết quả ${fmtR(signal.r_multiple)}` : ''}
      {signal.cancel_reason ? ` · ${signal.cancel_reason}` : ''}
    </div>
    {signal.notes && <div className="mt-1 text-[11px] text-neutral-300 leading-relaxed">{signal.notes.split('\n')[0]}</div>}
    <div className="mt-1.5 text-[9px] font-mono text-neutral-500">
      Workflow: {workflow}
      {signal.outcome_at ? ` · đóng lúc ${fmtTime(signal.outcome_at)}` : ''}
    </div>
  </Bubble>
);

const TopdownBubble: React.FC<{ record: TopdownPaRecord }> = ({ record }) => {
  const setup = record.setup;
  const ref = record.reference;
  const trend = record.trend;
  return (
    <Bubble icon="TD" avatar="from-amber-500 to-orange-700">
      <BubbleHeader
        badges={
          <>
            <span className={`px-1.5 py-0.5 rounded border text-[9px] font-mono font-bold ${statusTone(record.decision)}`}>{record.decision}</span>
            {record.side && (
              <span className={`px-1.5 py-0.5 rounded border text-[9px] font-mono font-bold ${sideTone(record.side)}`}>{record.side}</span>
            )}
            {record.playbook && (
              <span className="px-1.5 py-0.5 rounded border border-amber-500/30 bg-amber-500/10 text-[9px] font-mono text-amber-200">
                {record.playbook}
              </span>
            )}
            {record.status && (
              <span className="px-1.5 py-0.5 rounded border border-neutral-700 bg-neutral-950 text-[9px] font-mono text-neutral-300">
                {record.status}
              </span>
            )}
          </>
        }
        time={fmtTime(record.evaluated_at)}
      />
      <div className="text-[10px] font-mono text-neutral-300 flex flex-col gap-0.5">
        {ref && (
          <div>
            Ref VP <span className="text-white">{ref.kind}</span> {ref.reference_date_utc} · POC {fmt(ref.poc)} · VAH {fmt(ref.vah)} · VAL {fmt(ref.val)} · bins {ref.bins} · bars {ref.bars_used}
          </div>
        )}
        {trend && (
          <div>
            Trend <span className="text-white">{trend.trend}</span> · H4 {trend.h4_bias} · H1 {trend.h1_bias} · ATR15 {fmt(record.atr14_m15)} · vol× {fmt(record.volume_ratio, 2)}
          </div>
        )}
        {setup && (
          <div className="text-neutral-200">
            Setup {setup.side} · {setup.trigger_type}{setup.confirmation ? ` · ${setup.confirmation}` : ''} · Entry {fmt(setup.entry)} · SL {fmt(setup.stop_loss)} · TP1 {fmt(setup.take_profit_1)} · TP2 {fmt(setup.take_profit_2)} · RR1 {fmt(setup.rr_tp1)} · RR2 {fmt(setup.rr_tp2)} · lot {fmt(setup.lot)}
          </div>
        )}
        {(record.entry_fill != null || record.outcome_r != null) && (
          <div className="text-neutral-300">
            {record.entry_fill != null ? `Fill ${fmt(record.entry_fill)}` : ''}
            {record.outcome_r != null ? ` · Outcome ${fmtR(record.outcome_r)}` : ''}
            {record.closed_at_ms ? ` · closed ${fmtTime(new Date(record.closed_at_ms).toISOString())}` : ''}
          </div>
        )}
        {record.failed_gates.length > 0 && (
          <div className="text-neutral-500">Gates: {record.failed_gates.join(', ')}</div>
        )}
      </div>
      <div className="mt-1.5 text-[9px] font-mono text-neutral-500">
        Workflow: M15 CLOSE → REF VP {ref?.kind ?? '—'} → TREND H4/H1 → {record.playbook ?? 'BREAKOUT_VA'} → {record.decision}{record.status ? ` → ${record.status}` : ''}
      </div>
    </Bubble>
  );
};

function signalText(s: Signal): string {
  return [
    s.id, s.symbol, s.signal_type, s.status, workflowKindLabel(s), s.price_action_notes,
    s.ledger_key, s.entry_reason, s.sl_reason,
    String(s.entry_price), String(s.stop_loss), String(s.take_profit_1), String(s.take_profit_2),
  ].join(' ').toLowerCase();
}

function shadowText(r: SwingFtmoRecord): string {
  return [r.id, r.variant, r.side, r.status, r.blockedReason, r.h4Bias, r.d1Bias].join(' ').toLowerCase();
}

export const SignalAlertsTelegram: React.FC<Props> = ({
  signals,
  swingFtmoShadow,
  swingShadow,
  rsi50Swing,
  topdownPa,
  liveConnected,
  selectedSignalId,
  onSelectSignal,
  onRefresh,
  onInspectSignal,
}) => {
  const [chatId, setChatId] = useState<ChatId>('live');
  const [folder, setFolder] = useState<FolderId>('all');
  const [query, setQuery] = useState('');

  const liveSignals = useMemo(
    () => [...signals].sort((a, b) => new Date(b.created_at).getTime() - new Date(a.created_at).getTime()),
    [signals]
  );
  const shadowRecords = swingFtmoShadow?.records ?? [];
  const swingRecent = swingShadow?.recent ?? [];
  const rsiRecent = rsi50Swing?.recent ?? [];
  const topdownRecords = topdownPa?.records ?? [];

  const q = query.trim().toLowerCase();

  const chatRows = useMemo(() => {
    const latestSignal = liveSignals[0];
    const latestShadow = shadowRecords[0];
    const latestSwing = swingRecent[0];
    const latestRsi = rsiRecent[0];
    const latestTd = topdownRecords[0];
    const activeLive = liveSignals.filter((s) => isOpenSignalStatus(s.status)).length;
    const openShadow = shadowRecords.filter((r) => r.status === 'OPEN' && r.accepted).length;
    const activeSwing = swingShadow?.active ? 1 : 0;
    const activeRsi = rsi50Swing?.active ? 1 : 0;
    return [
      {
        meta: CHAT_META[0],
        preview: latestSignal
          ? `${workflowKindLabel(latestSignal)} · ${latestSignal.signal_type} · E ${fmt(latestSignal.entry_price)}`
          : 'Chưa có tín hiệu live',
        time: shortTime(latestSignal?.created_at),
        badge: activeLive,
      },
      {
        meta: CHAT_META[1],
        preview: latestShadow
          ? `${SHADOW_VARIANT_LABEL[latestShadow.variant] ?? latestShadow.variant} · ${latestShadow.side} · ${latestShadow.accepted ? latestShadow.status : latestShadow.status === 'OPEN' ? `BLOCKED${latestShadow.blockedReason ? ` · ${latestShadow.blockedReason}` : ''}` : `RAW ${latestShadow.status}`}`
          : 'Shadow đang chạy · chờ tín hiệu htf_h4_d1',
        time: shortTime(latestShadow?.createdAt),
        badge: openShadow,
      },
      {
        meta: CHAT_META[2],
        preview: latestSwing
          ? `${latestSwing.side} · ${latestSwing.status} · E ${fmt(latestSwing.entry)}`
          : 'Chưa có swing shadow',
        time: shortTime(latestSwing?.created_at),
        badge: activeSwing,
      },
      {
        meta: CHAT_META[3],
        preview: latestRsi
          ? `${latestRsi.side} · ${latestRsi.status} · E ${fmt(latestRsi.entry)}`
          : 'Chưa có RSI50 swing',
        time: shortTime(latestRsi?.created_at),
        badge: activeRsi,
      },
      {
        meta: CHAT_META[4],
        preview: latestTd
          ? `${latestTd.decision}${latestTd.side ? ` · ${latestTd.side}` : ''} · ${latestTd.failed_gates.slice(0, 2).join(', ') || 'pass'}`
          : 'Chưa có record Top-Down',
        time: shortTime(latestTd?.evaluated_at),
        badge: topdownRecords.filter(isOpenTopdownRecord).length,
      },
      {
        meta: CHAT_META[5],
        preview: 'Sơ đồ từng bước của tín hiệu live đang chọn',
        time: '',
        badge: activeLive,
      },
    ];
  }, [liveSignals, shadowRecords, swingRecent, rsiRecent, topdownRecords, swingShadow?.active, rsi50Swing?.active]);

  const visibleChats = useMemo(() => {
    return chatRows.filter((row) => {
      // Folder tabs only filter the sidebar; selecting a chat never mutates folder.
      if (folder !== 'all' && row.meta.folder !== folder) return false;
      if (!q) return true;
      return `${row.meta.label} ${row.meta.subtitle} ${row.preview}`.toLowerCase().includes(q);
    });
  }, [chatRows, folder, q]);

  const activeMeta = CHAT_META.find((c) => c.id === chatId) ?? CHAT_META[0];
  const activeRow = chatRows.find((r) => r.meta.id === chatId);

  const filteredLive = useMemo(
    () => liveSignals.filter((s) => !q || signalText(s).includes(q)),
    [liveSignals, q]
  );
  const filteredShadow = useMemo(
    () => shadowRecords.filter((r) => !q || shadowText(r).includes(q)),
    [shadowRecords, q]
  );
  const filteredSwing = useMemo(
    () =>
      swingRecent.filter(
        (s) => !q || `${s.id} ${s.side} ${s.status} ${s.notes} ${s.cancel_reason ?? ''}`.toLowerCase().includes(q)
      ),
    [swingRecent, q]
  );
  const filteredRsi = useMemo(
    () =>
      rsiRecent.filter(
        (s) => !q || `${s.id} ${s.side} ${s.status} ${s.notes}`.toLowerCase().includes(q)
      ),
    [rsiRecent, q]
  );
  const filteredTd = useMemo(
    () =>
      topdownRecords.filter(
        (r) => !q || `${r.id} ${r.decision} ${r.side ?? ''} ${r.failed_gates.join(' ')}`.toLowerCase().includes(q)
      ),
    [topdownRecords, q]
  );

  // Chỉ đổi chat đang mở; KHÔNG tự đổi folder/tab sidebar để tránh danh sách chat nhảy loạn.
  const selectChat = (id: ChatId) => {
    setChatId(id);
  };

  const renderMessages = () => {
    if (chatId === 'live') {
      if (filteredLive.length === 0) {
        return <div className="mx-auto mt-8 w-fit rounded-2xl rounded-bl-sm border border-white/5 bg-[#212121] px-4 py-3 text-xs text-neutral-300">Chưa có tín hiệu live phù hợp.</div>;
      }
      return filteredLive.slice(0, 30).map((signal) => (
        <LiveBubble key={signal.id} signal={signal} onInspect={() => onInspectSignal(signal)} />
      ));
    }
    if (chatId === 'shadow_ftmo') {
      return (
        <>
          {swingFtmoShadow ? <ShadowFtmoSummary data={swingFtmoShadow} /> : null}
          {filteredShadow.length === 0 ? (
            <div className="mx-auto mt-4 w-fit rounded-2xl rounded-bl-sm border border-white/5 bg-[#212121] px-4 py-3 text-xs text-neutral-300">
              Shadow FTMO đang chạy read-only — chưa có trigger khớp 2 variant.
            </div>
          ) : (
            filteredShadow.slice(0, 20).map((record) => <ShadowFtmoRecordBubble key={record.id} record={record} />)
          )}
        </>
      );
    }
    if (chatId === 'swing_shadow') {
      const summary = swingShadow?.summary;
      return (
        <>
          {summary && (
            <SummaryBubble
              icon="S"
              avatar="from-sky-500 to-cyan-700"
              title="Legacy Swing Shadow — journal-only"
              lines={[
                `closed ${summary.closed} · W/L ${summary.wins}/${summary.losses} · WR ${summary.winRate == null ? '—' : `${(summary.winRate * 100).toFixed(1)}%`}`,
                `netR ${fmtR(summary.totalR)} · avgR ${fmtR(summary.avgR)} · PF ${summary.profitFactor == null ? '∞' : summary.profitFactor.toFixed(2)}`,
              ]}
              workflow="SCAN M15 → HTF → SIGNAL → OPEN → TP1/TP2/SL"
            />
          )}
          {swingShadow?.active && (
            <SimpleSignalBubble
              signal={swingShadow.active}
              title="ACTIVE SHADOW"
              icon="S"
              avatar="from-sky-500 to-cyan-700"
              workflow="SCAN M15 → HTF → SIGNAL → OPEN → TP1/TP2/SL"
            />
          )}
          {filteredSwing.slice(0, 20).map((s) => (
            <SimpleSignalBubble
              key={s.id}
              signal={s}
              title="SWING SHADOW"
              icon="S"
              avatar="from-sky-500 to-cyan-700"
              workflow="SCAN M15 → HTF → SIGNAL → OPEN → TP1/TP2/SL"
            />
          ))}
        </>
      );
    }
    if (chatId === 'rsi50') {
      const summary = rsi50Swing?.summary;
      return (
        <>
          {summary && (
            <SummaryBubble
              icon="R"
              avatar="from-cyan-500 to-blue-700"
              title="RSI50 Swing — view-only"
              lines={[
                `records ${summary.records} · closed ${summary.closed} · W/L ${summary.wins}/${summary.losses} · WR ${summary.winRate == null ? '—' : `${(summary.winRate * 100).toFixed(1)}%`}`,
                `netR ${fmtR(summary.totalR)} · avgR ${fmtR(summary.avgR)} · PF ${summary.profitFactor == null ? '∞' : summary.profitFactor.toFixed(2)}`,
              ]}
              workflow="H4 DIVERGENCE → M15 RSI 45–55 → REJECTION → STRUCTURAL SL/TP → OUTCOME"
            />
          )}
          {rsi50Swing?.active && (
            <SimpleSignalBubble
              signal={rsi50Swing.active}
              title="ACTIVE RSI50 SWING"
              icon="R"
              avatar="from-cyan-500 to-blue-700"
              workflow="H4 DIVERGENCE → M15 RSI 45–55 → REJECTION → STRUCTURAL SL/TP → OUTCOME"
            />
          )}
          {filteredRsi.slice(0, 20).map((s) => (
            <SimpleSignalBubble
              key={s.id}
              signal={s}
              title="RSI50 SWING"
              icon="R"
              avatar="from-cyan-500 to-blue-700"
              workflow="H4 DIVERGENCE → M15 RSI 45–55 → REJECTION → STRUCTURAL SL/TP → OUTCOME"
            />
          ))}
        </>
      );
    }
    if (chatId === 'topdown') {
      const summary = topdownPa?.summary;
      const state = topdownPa?.state;
      const stateLabel = typeof state === 'string'
        ? state
        : state && 'reference_day' in state && state.reference_day
          ? `trading day ${state.reference_day}`
          : `${state?.state ?? 'IDLE'}${state?.side ? ` · ${state.side}` : ''}`;
      const pbs = summary?.playbooks ?? {};
      const pbLines = ['BOUNCE_POC', 'INSIDE_VA', 'BREAKOUT_VA']
        .filter((k) => pbs[k])
        .map((k) => {
          const p = pbs[k];
          return `${k}: triggered ${p.triggered} · blocked ${p.blocked} · open ${p.open} · closed ${p.closed} · netR ${fmtR(p.netR)} · PF ${fmt(p.profitFactor)}`;
        });
      return (
        <>
          {topdownPa && (
            <SummaryBubble
              icon="TD"
              avatar="from-amber-500 to-orange-700"
              title={`Top-Down VP V2.2 — shadow-only · ${stateLabel}`}
              lines={[
                `mode ${topdownPa.mode} · enabled ${String(topdownPa.enabled)} · total records ${topdownPa.totalRecords}`,
                `Candidate: BREAKOUT_VA close · single TP · strong-trend-only · min risk ATR 1.0 (shadow read-only)`,
                summary
                  ? `triggered ${summary.totalTriggered} · blocked ${summary.totalBlocked} · closed ${summary.totalClosed}`
                  : 'Summary chưa khả dụng',
                ...pbLines,
              ]}
              workflow="M15 CLOSE → REF VP DAILY/WEEKLY → TREND H4/H1 STRONG → BREAKOUT VA → SL/TP1 → GUARDRAIL → OUTCOME"
            />
          )}
          {filteredTd.slice(0, 20).map((r) => (
            <TopdownBubble key={r.id} record={r} />
          ))}
          {filteredTd.length === 0 && (
            <div className="mx-auto mt-4 w-fit rounded-2xl rounded-bl-sm border border-white/5 bg-[#212121] px-4 py-3 text-xs text-neutral-300">
              Chưa có record Top-Down PA V2.
            </div>
          )}
        </>
      );
    }
    return (
      <div className="rounded-2xl border border-white/5 bg-[#141414] p-2 md:p-3">
        <WorkflowPanel
          signals={signals}
          liveConnected={liveConnected}
          selectedSignalId={selectedSignalId}
          onSelectSignal={onSelectSignal}
          onRefresh={onRefresh}
        />
      </div>
    );
  };

  return (
    <div className="flex rounded-2xl overflow-hidden border border-neutral-800 bg-[#181818] text-neutral-100 shadow-2xl h-[calc(100vh-190px)] min-h-[660px]">
      <aside className="w-[330px] xl:w-[360px] shrink-0 flex-col border-r border-black/50 bg-[#212121] hidden md:flex">
        <div className="px-3 pt-3 pb-2 flex items-center gap-2">
          <button type="button" className="h-10 w-10 rounded-full hover:bg-white/5 flex items-center justify-center text-neutral-400 text-lg" title="Signal streams">
            ☰
          </button>
          <div className="flex-1 flex items-center gap-2 rounded-full bg-[#2c2c2c] px-3 py-2">
            <span className="text-neutral-500 text-sm">⌕</span>
            <input
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              placeholder="Search signals / shadow..."
              className="w-full bg-transparent text-xs text-neutral-100 placeholder:text-neutral-500 outline-none"
            />
            {query && (
              <button type="button" onClick={() => setQuery('')} className="text-neutral-500 hover:text-white text-xs">
                ✕
              </button>
            )}
          </div>
        </div>

        <div className="px-2 pb-2 flex items-center gap-1.5 overflow-x-auto border-b border-black/30">
          {FOLDERS.map((f) => (
            <button
              key={f.id}
              type="button"
              onClick={() => setFolder(f.id)}
              className={`px-3 py-1.5 rounded-full text-[11px] font-semibold whitespace-nowrap transition-colors ${
                folder === f.id ? 'bg-[#8774e1] text-white shadow' : 'text-neutral-400 hover:bg-white/5 hover:text-neutral-200'
              }`}
            >
              {f.label}
            </button>
          ))}
        </div>

        <div className="flex-1 overflow-y-auto py-1.5 px-1.5 flex flex-col gap-1">
          {visibleChats.map(({ meta, preview, time, badge }) => {
            const active = meta.id === chatId;
            return (
              <button
                key={meta.id}
                type="button"
                onClick={() => selectChat(meta.id)}
                className={`w-full text-left rounded-xl px-2.5 py-2 flex items-center gap-3 transition-colors ${
                  active ? 'bg-[#8774e1] text-white shadow' : 'hover:bg-white/5'
                }`}
              >
                <div className={`h-12 w-12 shrink-0 rounded-full bg-gradient-to-br ${meta.avatar} flex items-center justify-center text-[12px] font-bold text-white shadow-inner`}>
                  {meta.icon}
                </div>
                <div className="min-w-0 flex-1">
                  <div className="flex items-center justify-between gap-2">
                    <span className={`text-[13px] font-bold truncate ${active ? 'text-white' : 'text-neutral-100'}`}>{meta.label}</span>
                    <span className={`text-[10px] font-mono shrink-0 ${active ? 'text-white/80' : 'text-neutral-500'}`}>{time}</span>
                  </div>
                  <div className="mt-0.5 flex items-center justify-between gap-2">
                    <span className={`text-[11px] truncate ${active ? 'text-white/85' : 'text-neutral-400'}`}>{preview}</span>
                    {badge > 0 && (
                      <span className={`shrink-0 min-w-[18px] h-[18px] px-1 rounded-full text-[10px] font-mono font-bold flex items-center justify-center ${
                        active ? 'bg-white text-[#8774e1]' : 'bg-[#8774e1] text-white'
                      }`}>
                        {badge > 99 ? '99+' : badge}
                      </span>
                    )}
                  </div>
                </div>
              </button>
            );
          })}
          {visibleChats.length === 0 && <div className="p-4 text-xs text-neutral-500">Không có chat phù hợp.</div>}
        </div>

        <div className="border-t border-black/30 px-3 py-2.5 flex flex-col gap-1.5 text-[10px] font-mono text-neutral-500">
          <div className="flex items-center justify-between">
            <span>Read-only · không gửi Telegram</span>
            <button type="button" onClick={onRefresh} className="text-[#b7a8ff] hover:text-white">
              Làm mới
            </button>
          </div>
          <div className="text-neutral-600">Live / Shadow / Swing streams · click bubble live để xem Alert</div>
        </div>
      </aside>

      <section className="flex-1 min-w-0 flex flex-col bg-[#0b0b10]">
        <header className="h-[60px] shrink-0 px-3 md:px-4 flex items-center justify-between gap-3 bg-[#212121] border-b border-black/50">
          <div className="flex items-center gap-3 min-w-0">
            <div className={`h-10 w-10 shrink-0 rounded-full bg-gradient-to-br ${activeMeta.avatar} flex items-center justify-center text-sm font-bold text-white shadow`}>
              {activeMeta.icon}
            </div>
            <div className="min-w-0">
              <div className="text-sm font-bold text-white truncate">{activeMeta.label}</div>
              <div className="text-[10px] text-neutral-400 truncate">
                {activeMeta.subtitle}
                {activeRow ? ` · ${activeRow.badge} active/open` : ''}
              </div>
            </div>
          </div>
          <div className="flex items-center gap-1.5">
            <div className="md:hidden">
              <select
                value={chatId}
                onChange={(e) => selectChat(e.target.value as ChatId)}
                className="bg-[#2c2c2c] border border-white/5 rounded-lg px-2 py-1.5 text-[11px] text-neutral-200"
              >
                {CHAT_META.map((c) => (
                  <option key={c.id} value={c.id}>
                    {c.label}
                  </option>
                ))}
              </select>
            </div>
            {chatId === 'live' && (
              <span className={`hidden sm:inline-flex items-center gap-1.5 px-2 py-1 rounded-full border text-[10px] font-mono ${
                liveConnected ? 'border-emerald-400/30 bg-emerald-500/10 text-emerald-300' : 'border-neutral-600 bg-neutral-800 text-neutral-400'
              }`}>
                <span className={`h-1.5 w-1.5 rounded-full ${liveConnected ? 'bg-emerald-400' : 'bg-neutral-500'}`} />
                SSE
              </span>
            )}
            <button
              type="button"
              onClick={onRefresh}
              className="h-9 px-3 rounded-full hover:bg-white/5 text-neutral-300 hover:text-white text-xs"
              title="Làm mới dữ liệu"
            >
              ⟳ Làm mới
            </button>
          </div>
        </header>

        <div
          className="flex-1 overflow-y-auto px-3 md:px-6 py-4"
          style={{ backgroundImage: TELEGRAM_WALLPAPER_URL, backgroundSize: '220px 220px', backgroundColor: '#0b0b10' }}
        >
          {renderMessages()}
        </div>

        <div className="shrink-0 px-3 md:px-4 py-2.5 bg-[#212121] border-t border-black/50">
          <div className="flex items-center gap-3 rounded-full bg-[#2c2c2c] px-4 py-2">
            <span className="text-neutral-400 text-lg leading-none">📎</span>
            <input
              readOnly
              value=""
              placeholder="Signal stream — read-only (click bubble live để xem Alert / Workflow Live để xem sơ đồ)"
              className="flex-1 bg-transparent text-xs text-neutral-300 placeholder:text-neutral-500 outline-none cursor-default"
              aria-label="Read-only signal composer"
            />
            <span className="text-neutral-400 text-lg leading-none">☺</span>
            <span className="h-8 w-8 rounded-full bg-[#8774e1] text-white flex items-center justify-center text-sm">🎙</span>
          </div>
        </div>
      </section>
    </div>
  );
};
