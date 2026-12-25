'use client';

import React from 'react';
import { Activity, Radio, ShieldCheck, Target } from 'lucide-react';
import { Rsi50SwingResponse } from '../types';

interface Props {
  data: Rsi50SwingResponse | null;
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
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return value;
  return date.toLocaleString('vi-VN', {
    day: '2-digit',
    month: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
  });
}

function skipLabel(reason?: string | null): string {
  switch (reason) {
    case 'NO_H1_H4_DIVERGENCE':
      return 'Chưa có H4 divergence mới';
    case 'HTF_OPPOSITE':
      return 'HTF đang ngược hướng';
    case 'MACRO_COUNTER':
      return 'Macro COUNTER';
    case 'EXPIRED':
      return 'Setup hết hạn';
    case 'DAILY_OPPOSITE_ACTIVE':
      return 'Daily View đang active ngược chiều';
    default:
      return reason ?? 'Đang chờ setup';
  }
}

export const Rsi50SwingCard: React.FC<Props> = ({ data }) => {
  const summary = data?.summary;
  const active = data?.active;
  const recent = data?.recent ?? [];

  return (
    <div className="rounded-xl border border-cyan-500/30 bg-cyan-500/[0.03] p-4 flex flex-col gap-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <div className="w-8 h-8 rounded-lg border border-cyan-500/30 bg-cyan-500/10 flex items-center justify-center">
            <Radio className="w-4 h-4 text-cyan-300" />
          </div>
          <div>
            <div className="flex items-center gap-2">
              <span className="text-xs font-bold uppercase tracking-wider text-white">
                RSI50 Swing — Live View
              </span>
              <span className="px-1.5 py-0.5 rounded border border-cyan-500/30 bg-cyan-500/10 text-[9px] font-mono font-bold uppercase text-cyan-300">
                View-only
              </span>
            </div>
            <p className="text-[10px] text-neutral-500 mt-0.5">
              H4 divergence → M15 RSI 45–55 → EMA/S-R rejection · structural SL/TP · no time cap
            </p>
          </div>
        </div>
        <div className="flex flex-wrap items-center gap-1.5 text-[9px] font-mono">
          <span className={`px-1.5 py-0.5 rounded border ${data?.enabled ? 'border-emerald-500/30 bg-emerald-500/10 text-emerald-300' : 'border-neutral-700 bg-neutral-900 text-neutral-500'}`}>
            {data?.enabled ? 'ON' : 'OFF'}
          </span>
          <span className={`px-1.5 py-0.5 rounded border ${data?.telegramEnabled ? 'border-sky-500/30 bg-sky-500/10 text-sky-300' : 'border-neutral-700 bg-neutral-900 text-neutral-500'}`}>
            Telegram {data?.telegramEnabled ? 'ON' : 'OFF'}
          </span>
          <span className={`px-1.5 py-0.5 rounded border ${data?.directionLock ? 'border-amber-500/30 bg-amber-500/10 text-amber-300' : 'border-neutral-700 bg-neutral-900 text-neutral-500'}`}>
            Daily lock {data?.directionLock ? 'ON' : 'OFF'}
          </span>
        </div>
      </div>

      {active ? (
        <div className="rounded-lg border border-cyan-500/25 bg-neutral-950/60 p-3 flex flex-col gap-2 text-[11px] font-mono">
          <div className="flex flex-wrap items-center gap-2">
            <span className="px-1.5 py-0.5 rounded border border-cyan-500/30 bg-cyan-500/10 text-[9px] font-bold text-cyan-300">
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
          </div>
          {active.status === 'Target1Hit' && (
            <div className="text-[10px] text-amber-300">
              TP1 +2R đã khớp · SL gốc {num(active.stop_loss)} giữ nguyên · runner chờ TP2{' '}
              {num(active.take_profit_2)}
            </div>
          )}
          <div className="text-[10px] text-neutral-500 line-clamp-2">{active.notes}</div>
        </div>
      ) : (
        <div className="rounded-lg border border-dashed border-neutral-800 bg-neutral-950/40 p-3 flex flex-col gap-1.5">
          <div className="flex items-center gap-2 text-[11px] text-neutral-300">
            <Activity className="w-3.5 h-3.5 text-cyan-300" />
            Chưa có signal RSI50 Swing
          </div>
          <div className="text-[10px] font-mono text-neutral-500">
            Lý do gần nhất: <span className="text-neutral-300">{skipLabel(data?.lastSkipReason)}</span>
            {data?.lastSkipAt ? ` · ${timeLabel(data.lastSkipAt)}` : ''}
          </div>
          <div className="text-[10px] text-neutral-600">
            Worker vẫn đang chạy; signal chỉ xuất hiện khi H4 divergence + RSI pullback + rejection đủ điều kiện.
          </div>
        </div>
      )}

      <div className="grid grid-cols-2 md:grid-cols-5 gap-2">
        <div className="rounded-lg border border-neutral-800 bg-neutral-950/60 px-3 py-2">
          <div className="text-[9px] font-mono uppercase tracking-wider text-neutral-500">Records</div>
          <div className="text-sm font-bold font-mono text-white tabular-nums">{summary?.records ?? 0}</div>
        </div>
        <div className="rounded-lg border border-neutral-800 bg-neutral-950/60 px-3 py-2">
          <div className="text-[9px] font-mono uppercase tracking-wider text-neutral-500">Closed</div>
          <div className="text-sm font-bold font-mono text-white tabular-nums">
            {summary?.closed ?? 0}
            <span className="text-[10px] text-neutral-500 font-normal"> ({summary?.wins ?? 0}W / {summary?.losses ?? 0}L)</span>
          </div>
        </div>
        <div className="rounded-lg border border-neutral-800 bg-neutral-950/60 px-3 py-2">
          <div className="text-[9px] font-mono uppercase tracking-wider text-neutral-500">Win rate</div>
          <div className="text-sm font-bold font-mono text-white tabular-nums">{pct(summary?.winRate)}</div>
        </div>
        <div className="rounded-lg border border-neutral-800 bg-neutral-950/60 px-3 py-2">
          <div className="text-[9px] font-mono uppercase tracking-wider text-neutral-500">Avg / Total R</div>
          <div className="text-sm font-bold font-mono text-white tabular-nums">
            {signed(summary?.avgR)} / <span className="text-cyan-300">{signed(summary?.totalR)}</span>
          </div>
        </div>
        <div className="rounded-lg border border-neutral-800 bg-neutral-950/60 px-3 py-2">
          <div className="text-[9px] font-mono uppercase tracking-wider text-neutral-500">Profit factor</div>
          <div className="text-sm font-bold font-mono text-white tabular-nums">{num(summary?.profitFactor)}</div>
        </div>
      </div>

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
                <th className="py-1.5 pr-2 font-medium text-right">TP2</th>
                <th className="py-1.5 pr-2 font-medium text-right">R</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-neutral-900">
              {recent.slice(0, 8).map((signal) => (
                <tr key={signal.id} className="text-neutral-300">
                  <td className="py-1.5 pr-2 whitespace-nowrap text-neutral-500">{timeLabel(signal.created_at)}</td>
                  <td className="py-1.5 pr-2">{signal.side}</td>
                  <td className="py-1.5 pr-2">{signal.status}</td>
                  <td className="py-1.5 pr-2 text-right tabular-nums">{num(signal.entry)}</td>
                  <td className="py-1.5 pr-2 text-right tabular-nums text-rose-300">{num(signal.stop_loss)}</td>
                  <td className="py-1.5 pr-2 text-right tabular-nums text-emerald-300">{num(signal.take_profit_1)}</td>
                  <td className="py-1.5 pr-2 text-right tabular-nums text-emerald-200">{num(signal.take_profit_2)}</td>
                  <td className={`py-1.5 pr-2 text-right tabular-nums ${(signal.r_multiple ?? 0) >= 0 ? 'text-emerald-300' : 'text-rose-300'}`}>
                    {signed(signal.r_multiple)}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      ) : (
        <div className="text-[10px] text-neutral-500">
          Chưa có signal nào. Đây là stream live view-only, không phải journal shadow.
        </div>
      )}

      <div className="flex items-start gap-2 rounded-lg border border-cyan-500/20 bg-cyan-500/5 px-3 py-2 text-[10px] leading-relaxed text-cyan-200/80">
        <ShieldCheck className="w-3.5 h-3.5 shrink-0 mt-0.5" />
        <span>
          {data?.note ?? 'Live view-only; no lot/risk/auto-trade.'} Signal dùng title riêng
          <span className="text-cyan-100 font-mono"> RSI50 SWING SIGNAL</span> và gửi scalp Telegram.
        </span>
      </div>
    </div>
  );
};
