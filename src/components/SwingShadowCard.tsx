'use client';

import React from 'react';
import { Activity, ShieldAlert } from 'lucide-react';
import { SwingShadowResponse } from '../types';

interface Props {
  data: SwingShadowResponse | null;
}

function pct(value?: number | null): string {
  if (typeof value !== 'number' || !Number.isFinite(value)) return 'n/a';
  return `${(value * 100).toFixed(1)}%`;
}

function num(value?: number | null, digits = 2): string {
  if (typeof value !== 'number' || !Number.isFinite(value)) return 'n/a';
  return value.toFixed(digits);
}

function signed(value?: number | null, digits = 2): string {
  if (typeof value !== 'number' || !Number.isFinite(value)) return 'n/a';
  return `${value >= 0 ? '+' : ''}${value.toFixed(digits)}`;
}

function timeLabel(value?: string | null): string {
  if (!value) return '—';
  const parsed = new Date(value);
  if (Number.isNaN(parsed.getTime())) return value;
  return parsed.toLocaleString('vi-VN', {
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
  });
}

function statusTone(status?: string): string {
  switch ((status || '').toUpperCase()) {
    case 'ACTIVE':
      return 'bg-amber-500/15 text-amber-300 border-amber-500/40';
    case 'TARGET1HIT':
    case 'TARGET2HIT':
      return 'bg-emerald-500/15 text-emerald-300 border-emerald-500/40';
    case 'STOPLOSSHIT':
      return 'bg-rose-500/15 text-rose-300 border-rose-500/40';
    default:
      return 'bg-neutral-800 text-neutral-300 border-neutral-700';
  }
}

export const SwingShadowCard: React.FC<Props> = ({ data }) => {
  const summary = data?.summary;
  const active = data?.active;
  const recent = data?.recent ?? [];

  return (
    <div className="rounded-xl border border-sky-500/30 bg-sky-500/[0.03] p-4 flex flex-col gap-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <Activity className="w-4 h-4 text-sky-300" />
          <span className="text-xs font-bold uppercase tracking-wider text-white">
            Legacy Gold Signal — Swing Shadow
          </span>
          <span className="px-1.5 py-0.5 rounded border border-sky-500/30 bg-sky-500/10 text-[9px] font-mono font-bold uppercase text-sky-300">
            {data?.mode ?? 'Structural'} · Simulated
          </span>
        </div>
        <span className="text-[10px] text-neutral-500">
          {data?.enabled ? 'Journal-only · không Telegram/live signal' : 'Đang tắt'}
        </span>
      </div>

      <div className="flex items-start gap-2 rounded-lg border border-sky-500/20 bg-sky-500/5 px-3 py-2 text-[10px] leading-relaxed text-sky-200/80">
        <ShieldAlert className="w-3.5 h-3.5 shrink-0 mt-0.5" />
        <span>
          Dùng lại scanner cũ strict (pinbar/volume/S-R + AI/risk gates), nhưng chỉ ghi simulated
          signal với <strong>structural SL/TP</strong> để trace. Không gửi Telegram, không trộn
          stats với Daily Zone.
        </span>
      </div>

      <div className="grid grid-cols-2 md:grid-cols-4 gap-2">
        <div className="rounded-lg border border-neutral-800 bg-neutral-950/60 px-3 py-2">
          <div className="text-[9px] font-mono uppercase tracking-wider text-neutral-500">
            Closed
          </div>
          <div className="text-lg font-bold font-mono text-white tabular-nums">
            {summary?.closed ?? 0}
            <span className="text-[10px] text-neutral-500 font-normal">
              {' '}
              ({summary?.wins ?? 0}W / {summary?.losses ?? 0}L)
            </span>
          </div>
        </div>
        <div className="rounded-lg border border-neutral-800 bg-neutral-950/60 px-3 py-2">
          <div className="text-[9px] font-mono uppercase tracking-wider text-neutral-500">
            Win rate
          </div>
          <div className="text-sm font-bold font-mono text-white tabular-nums">
            {pct(summary?.winRate)}
          </div>
        </div>
        <div className="rounded-lg border border-neutral-800 bg-neutral-950/60 px-3 py-2">
          <div className="text-[9px] font-mono uppercase tracking-wider text-neutral-500">
            Avg R / Total R
          </div>
          <div className="text-sm font-bold font-mono text-white tabular-nums">
            {signed(summary?.avgR)} / <span className="text-sky-300">{signed(summary?.totalR)}</span>
          </div>
        </div>
        <div className="rounded-lg border border-neutral-800 bg-neutral-950/60 px-3 py-2">
          <div className="text-[9px] font-mono uppercase tracking-wider text-neutral-500">
            Profit factor
          </div>
          <div className="text-sm font-bold font-mono text-white tabular-nums">
            {num(summary?.profitFactor)}
          </div>
        </div>
      </div>

      {active ? (
        <div className="rounded-lg border border-amber-500/30 bg-neutral-950/60 p-3 flex flex-col gap-2 text-[11px] font-mono">
          <div className="flex flex-wrap items-center gap-2">
            <span className={`px-1.5 py-0.5 rounded border text-[9px] font-bold ${statusTone(active.status)}`}>
              {active.status}
            </span>
            <span className="text-white font-bold">{active.id}</span>
            <span className="text-neutral-400">{active.side}</span>
            <span className="text-neutral-500">{timeLabel(active.created_at)}</span>
          </div>
          <div className="flex flex-wrap gap-x-4 gap-y-1 text-neutral-400">
            <span>Entry {num(active.entry)}</span>
            <span>SL {num(active.stop_loss)}</span>
            <span>TP1 {num(active.take_profit_1)}</span>
            <span>TP2 {num(active.take_profit_2)}</span>
            <span>R:R 1:{num(active.risk_reward_ratio)}</span>
            <span>Risk {num(active.risk_points)} pts</span>
            <span>Giá gần nhất {num(active.current_price)}</span>
            <span>Còn {num(active.tp2_distance)} pts tới TP2</span>
          </div>
          {active.status === 'Target1Hit' && (
            <div className="text-[10px] text-amber-300 font-mono">
              TP1 +2R đã khớp · runner vẫn mở tới TP2 {num(active.take_profit_2)}
            </div>
          )}
          <div className="text-[10px] text-neutral-500 line-clamp-2">{active.notes}</div>
        </div>
      ) : (
        <p className="text-[11px] text-neutral-500">
          Chưa có swing shadow signal active. Scanner cũ vẫn chạy strict gates; nếu pass sẽ ghi
          simulated record ở đây.
        </p>
      )}

      {recent.length > 0 ? (
        <div className="overflow-x-auto">
          <table className="w-full text-left text-[10px] font-mono">
            <thead>
              <tr className="text-neutral-500 border-b border-neutral-800">
                <th className="py-1.5 pr-2 font-medium">Thời gian</th>
                <th className="py-1.5 pr-2 font-medium">Side</th>
                <th className="py-1.5 pr-2 font-medium">Status</th>
                <th className="py-1.5 pr-2 font-medium text-right">Entry</th>
                <th className="py-1.5 pr-2 font-medium text-right">SL</th>
                <th className="py-1.5 pr-2 font-medium text-right">TP1</th>
                <th className="py-1.5 pr-2 font-medium text-right">R</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-neutral-900">
              {recent.slice(0, 10).map((signal) => (
                <tr key={signal.id} className="text-neutral-300">
                  <td className="py-1.5 pr-2 whitespace-nowrap text-neutral-500">
                    {timeLabel(signal.created_at)}
                  </td>
                  <td className="py-1.5 pr-2">{signal.side}</td>
                  <td className="py-1.5 pr-2">{signal.status}</td>
                  <td className="py-1.5 pr-2 text-right tabular-nums">{num(signal.entry)}</td>
                  <td className="py-1.5 pr-2 text-right tabular-nums text-rose-300">
                    {num(signal.stop_loss)}
                  </td>
                  <td className="py-1.5 pr-2 text-right tabular-nums text-emerald-300">
                    {num(signal.take_profit_1)}
                  </td>
                  <td
                    className={`py-1.5 pr-2 text-right tabular-nums ${
                      (signal.r_multiple ?? 0) >= 0 ? 'text-emerald-300' : 'text-rose-300'
                    }`}
                  >
                    {signed(signal.r_multiple)}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      ) : null}

      {data?.mode && data.mode !== 'AI_DECISION' && (
        <p className="text-[9px] font-mono text-neutral-500">
          Mode {data.mode} từ 30/11 — summary gồm cả 4 record AI-mode cũ.
        </p>
      )}
      <p className="text-[10px] text-neutral-500">
        {data?.note ?? 'Read-only swing shadow.'} Backtest phải dương trước khi bật live parallel.
      </p>
    </div>
  );
};
