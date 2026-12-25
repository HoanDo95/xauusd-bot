'use client';

import React from 'react';
import { SwingFtmoRecord, SwingFtmoShadowResponse, SwingFtmoVariantSummary } from '../types';

interface Props {
  data: SwingFtmoShadowResponse | null;
}

const VARIANT_ORDER = ['filter_struct_15_20', 'fixed_sl_15', 'cap_struct_15'];
const VARIANT_LABEL: Record<string, string> = {
  filter_struct_15_20: 'Filter SL cấu trúc 15–20',
  fixed_sl_15: 'Fixed SL 15',
  cap_struct_15: 'Cap SL cấu trúc ≤ 15',
};
const VARIANT_SHORT: Record<string, string> = {
  filter_struct_15_20: 'F15–20',
  fixed_sl_15: 'FIX15',
  cap_struct_15: 'CAP15',
};

const fmtPrice = (v?: number | null) =>
  typeof v === 'number' && Number.isFinite(v) ? v.toFixed(2) : '—';
const fmtR = (v?: number | null) =>
  typeof v === 'number' && Number.isFinite(v) ? `${v >= 0 ? '+' : ''}${v.toFixed(2)}R` : '—';
const fmtUsd = (v?: number | null) =>
  typeof v === 'number' && Number.isFinite(v)
    ? `${v >= 0 ? '+' : '-'}$${Math.abs(v).toFixed(2)}`
    : '—';
const fmtTime = (iso?: string | null) => {
  if (!iso) return '—';
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  return d.toLocaleString('vi-VN', { hour12: false });
};

const statusTone = (status: string, accepted: boolean) => {
  if (!accepted) return 'border-amber-500/40 bg-amber-500/10 text-amber-200';
  if (status === 'TP1' || status === 'TP2') return 'border-emerald-500/40 bg-emerald-500/10 text-emerald-300';
  if (status === 'SL') return 'border-rose-500/40 bg-rose-500/10 text-rose-300';
  return 'border-violet-500/40 bg-violet-500/10 text-violet-200';
};

const statusLabel = (r: SwingFtmoRecord) => {
  if (!r.accepted) return r.status === 'OPEN' ? `BLOCKED${r.blockedReason ? ` · ${r.blockedReason}` : ''}` : `RAW ${r.status}`;
  return r.status;
};

const MetricCell: React.FC<{ label: string; value: React.ReactNode; tone?: string }> = ({ label, value, tone }) => (
  <div className="rounded-lg border border-neutral-800 bg-neutral-950/70 px-2 py-1.5">
    <div className="text-[9px] font-mono uppercase tracking-wide text-neutral-500">{label}</div>
    <div className={`text-[12px] font-mono font-bold ${tone ?? 'text-neutral-100'}`}>{value}</div>
  </div>
);

const VariantSummaryBox: React.FC<{ variant: string; summary?: SwingFtmoVariantSummary }> = ({ variant, summary }) => {
  if (!summary) return null;
  const g = summary.guarded;
  const s = summary.guardedStress;
  const pf = g.profitFactor == null ? '∞' : g.profitFactor.toFixed(2);
  const spf = s.profitFactor == null ? '∞' : s.profitFactor.toFixed(2);
  return (
    <div className="rounded-xl border border-neutral-800 bg-neutral-950/60 p-3 flex flex-col gap-2">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div>
          <div className="text-xs font-bold text-white">{VARIANT_LABEL[variant] ?? variant}</div>
          <div className="text-[10px] font-mono text-neutral-500">
            guarded · 0.05 lot · TP1 2R / TP2 3R · open {summary.acceptedOpen}
            {summary.blocked > 0 ? ` · blocked ${summary.blocked}` : ''}
          </div>
        </div>
        <span className="px-2 py-0.5 rounded-full border border-violet-500/30 bg-violet-500/10 text-[10px] font-mono font-bold text-violet-200">
          SHADOW
        </span>
      </div>
      <div className="grid grid-cols-2 sm:grid-cols-3 xl:grid-cols-6 gap-1.5">
        <MetricCell label="Closed" value={g.trades} />
        <MetricCell label="Win rate" value={g.winRate == null ? '—' : `${(g.winRate * 100).toFixed(1)}%`} />
        <MetricCell
          label="Net R"
          value={fmtR(g.netR)}
          tone={g.netR >= 0 ? 'text-emerald-300' : 'text-rose-300'}
        />
        <MetricCell label="PF" value={pf} />
        <MetricCell label="Max DD" value={`${g.maxDrawdownR.toFixed(2)}R · ${g.maxDrawdownPct.toFixed(1)}%`} />
        <MetricCell
          label="P&L 0.05"
          value={fmtUsd(g.netUsd)}
          tone={g.netUsd >= 0 ? 'text-emerald-300' : 'text-rose-300'}
        />
      </div>
      <div className="text-[10px] font-mono text-neutral-500">
        Stress cost 0.50 USD/oz: netR {fmtR(s.netR)} · PF {spf} · DD {s.maxDrawdownR.toFixed(2)}R ({s.maxDrawdownPct.toFixed(1)}%)
      </div>
    </div>
  );
};

const ChatRecord: React.FC<{ record: SwingFtmoRecord }> = ({ record }) => {
  const riskUsd = record.riskPoints * 5;
  const riskPct = (riskUsd / 10000) * 100;
  const closed = record.status !== 'OPEN';
  const netUsd = (record.netR ?? 0) * record.riskPoints * 5;
  const outcomeTone = !record.accepted
    ? 'border-amber-500/35 bg-amber-950/30'
    : record.status === 'TP1' || record.status === 'TP2'
      ? 'border-emerald-500/35 bg-emerald-950/40'
      : record.status === 'SL'
        ? 'border-rose-500/35 bg-rose-950/30'
        : 'border-neutral-700 bg-neutral-900/70';
  const bubbleTone = record.accepted
    ? 'border-violet-500/25 bg-[#182533]'
    : 'border-amber-500/30 bg-[#2a2114]';
  return (
    <div className="flex items-start gap-2">
      <div className="mt-0.5 h-7 w-7 shrink-0 rounded-full bg-gradient-to-br from-violet-500 to-indigo-700 flex items-center justify-center text-[10px] font-mono font-bold text-white shadow">
        {VARIANT_SHORT[record.variant] ?? 'S'}
      </div>
      <div className="flex-1 min-w-0 flex flex-col gap-1.5">
        <div className={`max-w-[94%] rounded-2xl rounded-tl-md border px-3 py-2 shadow-sm ${bubbleTone}`}>
          <div className="flex flex-wrap items-center gap-1.5 mb-1.5">
            <span className={`px-1.5 py-0.5 rounded-md border text-[9px] font-mono font-bold uppercase ${statusTone(record.status, record.accepted)}`}>
              {statusLabel(record)}
            </span>
            <span className="text-[11px] font-bold text-white">{VARIANT_LABEL[record.variant] ?? record.variant}</span>
            <span className={`px-1.5 py-0.5 rounded text-[10px] font-mono font-bold ${record.side === 'BUY' ? 'bg-emerald-500/15 text-emerald-300' : 'bg-rose-500/15 text-rose-300'}`}>
              {record.side}
            </span>
            <span className="ml-auto text-[9px] font-mono text-neutral-500">{fmtTime(record.createdAt)}</span>
          </div>

          <div className="flex flex-col gap-1 text-[11px] leading-relaxed text-neutral-200">
            <div className="flex gap-1.5">
              <span className="text-violet-300 font-mono shrink-0">1.</span>
              <span><span className="text-neutral-400">Quét M15 đã đóng:</span> tín hiệu <span className="font-mono text-white">htf_h4_d1</span> · một tín hiệu/ngày VN</span>
            </div>
            <div className="flex gap-1.5">
              <span className="text-violet-300 font-mono shrink-0">2.</span>
              <span><span className="text-neutral-400">HTF filter:</span> H4 <span className="font-mono text-white">{record.h4Bias ?? '—'}</span> · D1 <span className="font-mono text-white">{record.d1Bias ?? '—'}</span></span>
            </div>
            <div className="flex gap-1.5">
              <span className="text-violet-300 font-mono shrink-0">3.</span>
              <span>
                <span className="text-neutral-400">Variant trigger:</span>{' '}
                <span className="font-mono">Entry {fmtPrice(record.entry)} · SL {fmtPrice(record.stopLoss)} · TP1 {fmtPrice(record.takeProfit1)} ({record.tp1R.toFixed(1)}R) · TP2 {fmtPrice(record.takeProfit2)} ({record.tp2R.toFixed(1)}R)</span>
              </span>
            </div>
            <div className="flex gap-1.5">
              <span className="text-violet-300 font-mono shrink-0">4.</span>
              <span><span className="text-neutral-400">Risk 0.05 lot:</span> <span className="font-mono">{record.riskPoints.toFixed(2)} giá ≈ ${riskUsd.toFixed(2)} ({riskPct.toFixed(2)}%)</span></span>
            </div>
            <div className="flex gap-1.5">
              <span className="text-violet-300 font-mono shrink-0">5.</span>
              <span>
                <span className="text-neutral-400">Guardrail:</span>{' '}
                {record.accepted ? (
                  <span className="text-emerald-300 font-semibold">ACCEPTED · mở shadow trade</span>
                ) : (
                  <span className="text-amber-300 font-semibold">BLOCKED · {record.blockedReason ?? 'guardrail'}</span>
                )}
              </span>
            </div>
          </div>

          <div className="mt-2 flex flex-wrap items-center gap-1 text-[9px] font-mono text-neutral-500">
            <span className="px-1.5 py-0.5 rounded bg-black/30 border border-white/5 text-violet-300">M15 CLOSE</span>
            <span>→</span>
            <span className="px-1.5 py-0.5 rounded bg-black/30 border border-white/5">HTF FILTER</span>
            <span>→</span>
            <span className="px-1.5 py-0.5 rounded bg-black/30 border border-white/5 text-violet-300">TRIGGER</span>
            <span>→</span>
            <span className="px-1.5 py-0.5 rounded bg-black/30 border border-white/5">GUARDRAIL</span>
            <span>→</span>
            <span className="px-1.5 py-0.5 rounded bg-black/30 border border-white/5 text-white">OPEN</span>
            <span>→</span>
            <span className="px-1.5 py-0.5 rounded bg-black/30 border border-white/5">TP1/TP2/SL</span>
          </div>
        </div>

        {closed && (
          <div className={`max-w-[88%] ml-3 rounded-2xl rounded-tl-md border px-3 py-2 shadow-sm ${outcomeTone}`}>
            <div className="flex flex-wrap items-center gap-1.5 mb-1">
              <span className={`px-1.5 py-0.5 rounded-md border text-[9px] font-mono font-bold ${statusTone(record.status, record.accepted)}`}>
                {record.accepted ? 'OUTCOME' : 'RAW OUTCOME'} · {record.status}
              </span>
              <span className="text-[10px] font-mono text-neutral-400">
                {record.side} · {VARIANT_LABEL[record.variant] ?? record.variant}
              </span>
              <span className="ml-auto text-[9px] font-mono text-neutral-500">{fmtTime(record.closedAt)}</span>
            </div>
            <div className="text-[11px] font-mono text-neutral-200 flex flex-wrap gap-x-3 gap-y-0.5">
              <span>gross <span className="text-white">{fmtR(record.grossR)}</span></span>
              <span>net <span className={!record.accepted ? 'text-amber-200' : record.status === 'SL' ? 'text-rose-300' : 'text-emerald-300'}>{fmtR(record.netR)}</span></span>
              <span>stress <span className="text-neutral-300">{fmtR(record.netRStress)}</span></span>
              <span>0.05 lot <span className={!record.accepted ? 'text-amber-200' : netUsd >= 0 ? 'text-emerald-300' : 'text-rose-300'}>{fmtUsd(netUsd)}</span></span>
            </div>
            {!record.accepted && (
              <div className="mt-1.5 text-[10px] font-mono text-amber-300/90">
                Raw outcome của lệnh bị guardrail chặn — không tính vào guarded stats/P&amp;L.
              </div>
            )}
            <div className="mt-1.5 text-[9px] font-mono text-neutral-500">
              Workflow: {record.accepted ? 'OPEN → THEO DÕI M15' : 'BLOCKED → RAW TRACK M15'} → {record.status} → ĐÓNG
            </div>
          </div>
        )}
      </div>
    </div>
  );
};

export const SwingFtmoShadowCard: React.FC<Props> = ({ data }) => {
  if (!data) return null;
  const variants = data.summary?.variants ?? {};
  const records = data.records ?? [];
  return (
    <div className="bg-neutral-900 border border-violet-500/20 rounded-2xl p-4 md:p-5 flex flex-col gap-4">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div>
          <div className="flex flex-wrap items-center gap-2">
            <h3 className="text-base font-bold text-white tracking-tight">Shadow — FTMO 0.05 lot</h3>
            <span className="px-2 py-0.5 rounded-full border border-violet-500/30 bg-violet-500/10 text-[10px] font-mono font-bold text-violet-200">
              READ-ONLY · {data.mode}
            </span>
          </div>
          <p className="text-[11px] text-neutral-400 mt-1">
            Chỉ giữ 3 variant có rate tốt từ backtest 2026-12-21 · <span className="font-mono text-neutral-300">filter_struct_15_20</span>, <span className="font-mono text-neutral-300">fixed_sl_15</span> &amp; <span className="font-mono text-neutral-300">cap_struct_15</span> · TP1 2R / TP2 3R · không gửi Telegram, không chiếm quota live.
          </p>
        </div>
        <div className="flex items-center gap-2 text-[10px] font-mono text-neutral-500">
          <span>records: <span className="text-neutral-200">{data.totalRecords}</span></span>
          <span>·</span>
          <span>updated: <span className="text-neutral-300">{fmtTime(data.updatedAt)}</span></span>
        </div>
      </div>

      <div className="rounded-xl border border-neutral-800 bg-neutral-950/60 p-2.5 flex flex-wrap items-center gap-1.5 text-[10px] font-mono text-neutral-400">
        <span className="font-bold text-violet-300 mr-1">WORKFLOW</span>
        {['M15 CLOSE', 'HTF H4/D1', 'TRIGGER htf_h4_d1', 'VARIANT SL/TP', 'GUARDRAIL', 'OPEN', 'TP1/TP2/SL', 'OUTCOME'].map((step, i) => (
          <React.Fragment key={step}>
            {i > 0 && <span className="text-neutral-600">→</span>}
            <span className="px-1.5 py-0.5 rounded-md border border-neutral-700 bg-neutral-900 text-neutral-300">{step}</span>
          </React.Fragment>
        ))}
      </div>

      <div className="grid grid-cols-1 xl:grid-cols-3 gap-3">
        {VARIANT_ORDER.map((variant) => (
          <VariantSummaryBox key={variant} variant={variant} summary={variants[variant]} />
        ))}
      </div>

      <div className="rounded-2xl border border-neutral-800 bg-[#0b141a] overflow-hidden">
        <div className="flex flex-wrap items-center justify-between gap-2 px-4 py-2.5 border-b border-neutral-800 bg-[#17212b]">
          <div className="flex items-center gap-2">
            <div className="h-8 w-8 rounded-full bg-gradient-to-br from-violet-500 to-indigo-700 flex items-center justify-center text-sm">
              ✦
            </div>
            <div>
              <div className="text-xs font-bold text-white">Shadow Signals · Chat &amp; Workflow</div>
              <div className="text-[10px] font-mono text-neutral-400">Từng bước: quét M15 → HTF → trigger → variant → guardrail → outcome</div>
            </div>
          </div>
          <div className="flex items-center gap-1.5 text-[10px] font-mono text-neutral-400">
            <span className={`inline-block h-2 w-2 rounded-full ${data.enabled ? 'bg-emerald-400' : 'bg-neutral-600'}`} />
            {data.enabled ? 'shadow worker running' : 'shadow disabled'}
          </div>
        </div>

        <div className="p-3 md:p-4 flex flex-col gap-4 max-h-[720px] overflow-y-auto">
          {records.length === 0 ? (
            <div className="rounded-2xl rounded-tl-md border border-violet-500/20 bg-[#182533] px-4 py-3 text-xs text-neutral-300 max-w-[90%]">
              <div className="flex items-center gap-2 mb-1">
                <span className="h-2 w-2 rounded-full bg-violet-400 animate-pulse" />
                <span className="font-bold text-white">Shadow đang chạy</span>
              </div>
              Chưa có tín hiệu <span className="font-mono">htf_h4_d1</span> nào khớp 2 variant kể từ khi deploy. Bot sẽ ghi từng bước trigger, guardrail và outcome tại đây khi có tín hiệu M15 mới.
            </div>
          ) : (
            records.slice(0, 20).map((record) => <ChatRecord key={record.id} record={record} />)
          )}
        </div>
      </div>
    </div>
  );
};
