'use client';

import React from 'react';
import { TopdownPaResponse } from '../types';

interface Props {
  data: TopdownPaResponse | null;
}

const decisionTone = (decision: string): string => {
  switch (decision) {
    case 'TRIGGERED':
      return 'text-emerald-300 bg-emerald-500/10 border-emerald-500/30';
    case 'ARMED':
      return 'text-amber-300 bg-amber-500/10 border-amber-500/30';
    case 'INVALIDATED':
    case 'EXPIRED':
      return 'text-rose-300 bg-rose-500/10 border-rose-500/30';
    default:
      return 'text-zinc-400 bg-zinc-800/60 border-zinc-700';
  }
};

const fmtPrice = (v: number | undefined | null) =>
  typeof v === 'number' && Number.isFinite(v) ? v.toFixed(2) : '—';

export const TopDownPaCard: React.FC<Props> = ({ data }) => {
  if (!data) return null;
  const records = data.records ?? [];
  const triggered = records.filter((r) => r.decision === 'TRIGGERED');
  const latest = triggered[0] ?? null;
  const state = data.state;
  const stateLabel =
    typeof state === 'string'
      ? state
      : state && 'reference_day' in state && state.reference_day
        ? `trading day ${state.reference_day}`
        : `${state?.state ?? 'IDLE'}${state?.side ? ` · ${state.side}` : ''}`;
  const summary = data.summary;

  return (
    <div className="bg-neutral-900 border border-neutral-800 rounded-xl p-5 flex flex-col gap-3">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h3 className="text-base font-bold text-white tracking-tight">Top-Down VP V2.2</h3>
          <p className="text-[11px] text-neutral-500">
            Shadow-only · Volume Profile Daily/Weekly · Breakout VA single TP · strong trend · min risk ATR 1.0 · không gửi tín hiệu live
          </p>
        </div>
        <div className="flex items-center gap-2 text-[10px] font-mono">
          <span className="px-2 py-1 rounded border border-violet-500/30 bg-violet-500/10 text-violet-300">
            SHADOW
          </span>
          <span className="px-2 py-1 rounded border border-neutral-700 bg-neutral-950 text-neutral-300">
            {stateLabel}
          </span>
          <span className="text-neutral-500">records={data.totalRecords}</span>
        </div>
      </div>

      {summary && (
        <div className="grid grid-cols-3 gap-2 text-[11px] font-mono text-neutral-300">
          <div>Triggered <span className="text-white">{summary.totalTriggered}</span></div>
          <div>Blocked <span className="text-white">{summary.totalBlocked}</span></div>
          <div>Closed <span className="text-white">{summary.totalClosed}</span></div>
        </div>
      )}

      {latest?.setup ? (
        <div className="rounded-lg border border-emerald-500/25 bg-emerald-500/5 p-3 text-[11px] font-mono">
          <div className="flex flex-wrap items-center gap-2 mb-2">
            <span className={`px-1.5 py-0.5 rounded text-[10px] font-bold border ${decisionTone('TRIGGERED')}`}>
              TRIGGERED · {latest.setup.side}
            </span>
            <span className="text-neutral-400">{latest.playbook ?? 'BREAKOUT_VA'} · {latest.setup.trigger_type}</span>
            <span className="text-neutral-500">{latest.evaluated_at}</span>
          </div>
          <div className="grid grid-cols-2 sm:grid-cols-4 gap-2 text-neutral-300">
            <div>Entry <span className="text-white">{fmtPrice(latest.setup.entry)}</span></div>
            <div>SL <span className="text-rose-300">{fmtPrice(latest.setup.stop_loss)}</span></div>
            <div>TP1 <span className="text-emerald-300">{fmtPrice(latest.setup.take_profit_1)}</span></div>
            <div>RR1 <span className="text-white">{fmtPrice(latest.setup.rr_tp1)}</span></div>
            <div>Risk <span className="text-white">${fmtPrice(latest.setup.risk_usd)}</span></div>
            <div>Lot <span className="text-white">{fmtPrice(latest.setup.lot)}</span></div>
            <div>Trend <span className="text-white">{latest.trend?.trend ?? '—'}</span></div>
            <div>Ref <span className="text-white">{latest.reference?.kind ?? '—'} {latest.reference?.reference_date_utc ?? ''}</span></div>
          </div>
        </div>
      ) : (
        <div className="rounded-lg border border-zinc-800 bg-zinc-950/60 p-3 text-[11px] text-zinc-400">
          Chưa có tín hiệu shadow nào được trigger.
        </div>
      )}

      <div className="overflow-x-auto">
        <table className="w-full text-left text-[10px] font-mono">
          <thead>
            <tr className="border-b border-neutral-800 text-neutral-500">
              <th className="py-1.5 pr-2 font-medium">Thời điểm</th>
              <th className="py-1.5 pr-2 font-medium">Decision</th>
              <th className="py-1.5 pr-2 font-medium">Side</th>
              <th className="py-1.5 pr-2 font-medium">Playbook</th>
              <th className="py-1.5 pr-2 font-medium">Failed gates</th>
            </tr>
          </thead>
          <tbody className="divide-y divide-neutral-900">
            {records.slice(0, 8).map((r) => (
              <tr key={r.id} className="text-neutral-300">
                <td className="py-1.5 pr-2 text-neutral-500 whitespace-nowrap">{r.evaluated_at.slice(0, 19).replace('T', ' ')}</td>
                <td className="py-1.5 pr-2">
                  <span className={`px-1.5 py-0.5 rounded text-[9px] font-bold border ${decisionTone(r.decision)}`}>
                    {r.decision}
                  </span>
                </td>
                <td className="py-1.5 pr-2">{r.side ?? '—'}</td>
                <td className="py-1.5 pr-2">{r.playbook ?? '—'}</td>
                <td className="py-1.5 pr-2 text-neutral-500 truncate max-w-[320px]">
                  {r.failed_gates.slice(0, 4).join(', ')}
                </td>
              </tr>
            ))}
            {records.length === 0 && (
              <tr>
                <td colSpan={5} className="py-3 text-neutral-500">
                  Chưa có record shadow.
                </td>
              </tr>
            )}
          </tbody>
        </table>
      </div>
    </div>
  );
};
