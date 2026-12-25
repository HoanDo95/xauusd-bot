'use client';

import React, { useState } from 'react';
import { MarketOutlook, OutlookScenario } from '../types';
import { isReferenceOnlyScenario } from '../lib/scenarioQuality';
import { ZONE_PLAN } from '../lib/zonePlan';

interface Props {
  data: MarketOutlook | null;
  /** Manual read-only AI strategist refresh (no Telegram/signal/quota). */
  onRefreshStrategist?: () => Promise<void>;
}

function price(value: number | null | undefined): string {
  if (typeof value !== 'number' || !Number.isFinite(value)) return '—';
  return `$${value.toFixed(2)}`;
}

function level(value: number | null | undefined): string {
  if (typeof value !== 'number' || !Number.isFinite(value)) return '—';
  return value.toFixed(2);
}

function timeLabel(value?: string): string {
  if (!value) return '—';
  const parsed = new Date(value);
  if (Number.isNaN(parsed.getTime())) return '—';
  return parsed.toLocaleTimeString('vi-VN', {
    hour: '2-digit',
    minute: '2-digit',
  });
}

function stateTone(state: string): string {
  switch (state) {
    case 'NO_TRADE':
      return 'border-rose-500/40 bg-rose-500/10 text-rose-200';
    case 'SNIPER_TRIGGER':
      return 'border-amber-500/40 bg-amber-500/10 text-amber-200';
    case 'MARKET_VIEW':
      return 'border-emerald-500/40 bg-emerald-500/10 text-emerald-200';
    default:
      return 'border-neutral-700 bg-neutral-800 text-neutral-300';
  }
}

function actionLabel(action: string): string {
  switch (action) {
    case 'WATCH_SELL':
      return 'CANH SELL';
    case 'WATCH_BUY':
      return 'CANH BUY';
    case 'STAND_ASIDE':
      return 'ĐỨNG NGOÀI';
    default:
      return action;
  }
}

function planStatusTone(status: string): string {
  switch (status) {
    case 'TRIGGERED':
      return 'border-amber-500/40 bg-amber-500/10 text-amber-200';
    case 'RETEST_WINDOW':
      return 'border-sky-500/40 bg-sky-500/10 text-sky-200';
    case 'INVALIDATED':
      return 'border-rose-500/40 bg-rose-500/10 text-rose-200';
    case 'STALE_PREVIEW':
      return 'border-amber-500/40 bg-amber-500/10 text-amber-200';
    case 'NO_TRADE':
      return 'border-neutral-700 bg-neutral-900 text-neutral-400';
    default:
      return 'border-emerald-500/40 bg-emerald-500/10 text-emerald-200';
  }
}

function h1StatusTone(status: string): string {
  switch ((status || '').toUpperCase()) {
    case 'CONFIRMED':
      return 'border-emerald-500/40 bg-emerald-500/10 text-emerald-200';
    case 'PENDING':
      return 'border-amber-500/40 bg-amber-500/10 text-amber-200';
    case 'INVALID':
      return 'border-rose-500/40 bg-rose-500/10 text-rose-200';
    default:
      return 'border-neutral-700 bg-neutral-900 text-neutral-400';
  }
}

function ScenarioBlock({
  label,
  scenario,
  tone,
}: {
  label: string;
  scenario: OutlookScenario;
  tone: 'primary' | 'alternative';
}) {
  const referenceOnly = isReferenceOnlyScenario(scenario.scenario_id);
  const border =
    tone === 'primary'
      ? 'border-emerald-500/30 bg-emerald-500/5'
      : 'border-amber-500/30 bg-amber-500/5';
  const actionTone =
    scenario.action === 'WATCH_SELL'
      ? 'text-rose-300'
      : scenario.action === 'WATCH_BUY'
        ? 'text-emerald-300'
        : 'text-neutral-300';
  return (
    <div className={`rounded-xl border ${border} p-4 flex flex-col gap-3`}>
      <div className="flex flex-wrap items-center justify-between gap-2">
        <span className="text-[10px] font-mono font-bold uppercase tracking-wider text-neutral-400">
          {label}
        </span>
        <span className="flex items-center gap-2">
          {referenceOnly && (
            <span className="px-1.5 py-0.5 rounded border text-[9px] font-mono font-bold bg-amber-500/10 text-amber-300 border-amber-500/30">
              REFERENCE ONLY
            </span>
          )}
          <span className={`text-xs font-black font-mono tracking-wider ${actionTone}`}>
            {actionLabel(scenario.action)}
          </span>
        </span>
      </div>
      <div className="flex items-baseline gap-2">
        <span className="text-[10px] uppercase tracking-wider text-neutral-500">Zone</span>
        <span className="text-lg font-black font-mono text-white tabular-nums">
          {level(scenario.zone_low)} – {level(scenario.zone_high)}
        </span>
      </div>
      <p className="text-[11px] text-neutral-300 leading-relaxed">{scenario.trigger}</p>
      {referenceOnly && (
        <p className="text-[9px] text-amber-300/90 leading-relaxed">
          Reference only — backtest 2022–2026 âm; không phải qualified PRIMARY.
        </p>
      )}
      {scenario.h1_confirmation ? (
        <div
          className={`rounded-lg border px-3 py-2 flex flex-col gap-1 ${h1StatusTone(
            scenario.h1_confirmation.status
          )}`}
        >
          <div className="flex flex-wrap items-center justify-between gap-2">
            <span className="text-[9px] font-mono font-bold uppercase tracking-wider">
              H1 confirmation
            </span>
            <span className="text-[10px] font-mono font-black">
              {scenario.h1_confirmation.status}
            </span>
          </div>
          <div className="text-[10px] font-mono opacity-90">
            H1 bias {scenario.h1_confirmation.bias}
            {' · '}
            momentum{' '}
            {typeof scenario.h1_confirmation.momentum_atr === 'number'
              ? `${scenario.h1_confirmation.momentum_atr.toFixed(2)}×ATR`
              : 'n/a'}
          </div>
          <div className="text-[10px] opacity-90">
            M15 entry:{' '}
            <span className="font-mono">
              {level(scenario.h1_confirmation.m15_entry_zone_low)} –{' '}
              {level(scenario.h1_confirmation.m15_entry_zone_high)}
            </span>
          </div>
          <p className="text-[10px] leading-relaxed opacity-80">
            {scenario.h1_confirmation.note}
          </p>
          <p className="text-[9px] leading-relaxed opacity-70">
            {scenario.h1_confirmation.m15_entry_note}
          </p>
        </div>
      ) : null}
      <div className="grid grid-cols-3 gap-2 text-[10px]">
        <div>
          <div className="text-neutral-500 uppercase tracking-wider">SL {ZONE_PLAN.sl}</div>
          <div className="font-mono font-bold text-rose-300">{level(scenario.stop_loss)}</div>
        </div>
        <div>
          <div className="text-neutral-500 uppercase tracking-wider">TP1 {ZONE_PLAN.tp1}</div>
          <div className="font-mono font-bold text-emerald-300">
            {level(scenario.take_profit_1)}
          </div>
        </div>
        <div>
          <div className="text-neutral-500 uppercase tracking-wider">TP2 {ZONE_PLAN.tp2}</div>
          <div className="font-mono font-bold text-emerald-300">
            {level(scenario.take_profit_2)}
          </div>
        </div>
      </div>
      <div className="flex flex-wrap items-center justify-between gap-2 text-[10px] text-neutral-500">
        <span>
          Confidence <span className="font-mono text-neutral-300">{scenario.confidence}%</span>
        </span>
        <span className="text-right">
          Invalidation: <span className="text-neutral-300">{scenario.invalidation}</span>
        </span>
      </div>
    </div>
  );
}

/**
 * Always-available H1 Market View. Read-only: never an entry, never a signal.
 * The primary/alternative zones come from the deterministic scenario builder.
 */
export const MarketViewCard: React.FC<Props> = ({ data, onRefreshStrategist }) => {
  const [refreshing, setRefreshing] = useState(false);

  const handleRefresh = async () => {
    if (!onRefreshStrategist || refreshing) return;
    setRefreshing(true);
    try {
      await onRefreshStrategist();
    } finally {
      setRefreshing(false);
    }
  };

  if (!data) {
    return (
      <div className="bg-neutral-900 border border-neutral-800 rounded-xl p-4 flex flex-col gap-2">
        <h3 className="text-sm font-bold text-white tracking-tight uppercase font-mono">
          🧭 Market View — luôn có kịch bản
        </h3>
        <p className="text-xs text-neutral-500 font-mono">Đang tải market view...</p>
      </div>
    );
  }

  return (
    <div className="bg-neutral-900 border border-neutral-800 rounded-xl p-4 flex flex-col gap-4">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div className="flex flex-col gap-1">
          <h3 className="text-sm font-bold text-white tracking-tight uppercase font-mono">
            🧭 Market View — luôn có kịch bản
          </h3>
          <p className="text-[11px] text-neutral-500">
            H1 outlook · levels từ scenario builder · không phải entry
          </p>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <span
            className={`px-2.5 py-1 rounded-md border text-[10px] font-mono font-black tracking-wider ${stateTone(
              data.bot_state
            )}`}
          >
            {data.bot_state}
          </span>
          <span
            className={`px-2.5 py-1 rounded-md border text-[10px] font-mono font-black tracking-wider ${planStatusTone(
              data.plan_status ?? 'ACTIVE'
            )}`}
          >
            {data.plan_status ?? 'ACTIVE'}
          </span>
          <span className="text-[10px] text-neutral-500 font-mono">
            Slot {timeLabel(data.generated_at)} → {timeLabel(data.valid_until)}
            {data.data_as_of ? ` · Dữ liệu ${timeLabel(data.data_as_of)}` : ''}
            {data.daily_view_sent_at
              ? ` · Đã gửi ${timeLabel(data.daily_view_sent_at)}`
              : ''}
          </span>
          <button
            type="button"
            onClick={handleRefresh}
            disabled={refreshing || !onRefreshStrategist}
            className="px-2.5 py-1 rounded-md border border-indigo-500/40 bg-indigo-500/10 text-[10px] font-mono font-bold uppercase tracking-wider text-indigo-200 hover:bg-indigo-500/20 disabled:cursor-wait disabled:opacity-60 transition-colors"
          >
            {refreshing ? 'AI đang phân tích…' : 'AI Strategist'}
          </button>
        </div>
      </div>

      {data.plan_stale ? (
        <div className="rounded-lg border border-amber-500/40 bg-amber-500/10 px-3 py-2 text-xs text-amber-100">
          ⚠️ <strong>PLAN CARRY CŨ:</strong> từ{' '}
          <code>{data.plan_carried_from ?? 'slot trước'}</code> — quá 180 phút.
          {data.plan_preview
            ? ' Đang hiển thị preview dữ liệu mới (read-only); không phải Daily View signal.'
            : ' Levels có thể đã cũ; chờ plan mới.'}
        </div>
      ) : null}

      {data.no_trade_reason ? (
        <div className="rounded-lg border border-rose-500/40 bg-rose-500/10 px-3 py-2 text-xs text-rose-200">
          ⛔ <strong>NO_TRADE:</strong> {data.no_trade_reason}
        </div>
      ) : null}

      <div className="flex flex-wrap items-center gap-2 text-[10px] font-mono text-neutral-400">
        <span className="px-2 py-0.5 rounded border border-neutral-700 bg-neutral-800 text-neutral-200">
          {data.structure}
        </span>
        <span>D1 {data.d1_bias}</span>
        <span>·</span>
        <span>H4 {data.h4_bias}</span>
        <span>·</span>
        <span>H1 {data.h1_bias}</span>
        <span>·</span>
        <span>Giá {price(data.price)}</span>
        <span>·</span>
        <span>H4 ATR {level(data.h4_atr)}</span>
        <span>·</span>
        <span>Session {data.session}</span>
        {data.spread_proxy_atr != null ? (
          <>
            <span>·</span>
            <span>Spread proxy {data.spread_proxy_atr.toFixed(2)}×</span>
          </>
        ) : null}
      </div>

      <p className="text-xs text-neutral-200 leading-relaxed">{data.market_view}</p>

      {data.score ? (
        <div className="rounded-lg border border-neutral-800 bg-neutral-950 px-3 py-2 flex flex-col gap-1.5">
          <div className="flex items-center justify-between text-[10px] font-mono">
            <span className="uppercase tracking-wider text-neutral-500">Score 60/30/10</span>
            <span className="font-black text-white">{data.score.total}/100</span>
          </div>
          <div className="grid grid-cols-3 gap-2 text-[10px] text-neutral-400">
            <span>
              Structure{' '}
              <span className="font-mono text-neutral-200">{data.score.structure}/60</span>
            </span>
            <span>
              Trigger{' '}
              <span className="font-mono text-neutral-200">{data.score.trigger}/30</span>
            </span>
            <span>
              Macro{' '}
              <span className="font-mono text-neutral-200">{data.score.macro_score}/10</span>
            </span>
          </div>
          <div className="h-1.5 w-full rounded bg-neutral-800 overflow-hidden">
            <div
              className="h-1.5 rounded bg-emerald-500"
              style={{ width: `${Math.min(100, Math.max(0, data.score.total))}%` }}
            />
          </div>
        </div>
      ) : null}

      {data.strategist ? (
        <div className="rounded-lg border border-indigo-500/30 bg-indigo-500/5 px-3 py-2 flex flex-col gap-2">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <span className="text-[10px] font-mono font-bold uppercase tracking-wider text-indigo-300">
              🧠 AI Strategist
            </span>
            <span className="text-[10px] text-neutral-500 font-mono">
              {data.strategist.model} · {data.strategist.prompt_version} ·{' '}
              {data.strategist.structure}
            </span>
          </div>
          <p className="text-[11px] text-neutral-200 leading-relaxed">
            {data.strategist.market_view}
          </p>
          <div className="flex flex-wrap gap-2 text-[10px] font-mono text-neutral-400">
            {data.strategist.primary_scenario_id ? (
              <span>
                Chọn PRIMARY:{' '}
                <span className="text-indigo-200">{data.strategist.primary_scenario_id}</span>
                {data.strategist.primary_action
                  ? ` · ${data.strategist.primary_action}`
                  : ''}
              </span>
            ) : null}
            {data.strategist.alternative_scenario_id ? (
              <span>
                Chọn ALTERNATIVE:{' '}
                <span className="text-indigo-200">
                  {data.strategist.alternative_scenario_id}
                </span>
              </span>
            ) : null}
          </div>
          {data.strategist.risk_notes.length > 0 ? (
            <ul className="flex flex-col gap-1">
              {data.strategist.risk_notes.map((note, index) => (
                <li key={`${index}-${note}`} className="text-[10px] text-neutral-400">
                  • {note}
                </li>
              ))}
            </ul>
          ) : null}
        </div>
      ) : (
        <div className="text-[10px] text-neutral-600 font-mono">
          AI Strategist: chưa có (deterministic view).
        </div>
      )}

      <div className="grid grid-cols-1 lg:grid-cols-2 gap-3">
        {data.primary ? (
          <ScenarioBlock label="🎯 Primary" scenario={data.primary} tone="primary" />
        ) : (
          <div className="rounded-xl border border-neutral-800 bg-neutral-950 p-4 text-xs text-neutral-500">
            🎯 Chưa có PRIMARY hợp lệ — đứng ngoài, chờ cấu trúc mới.
          </div>
        )}
        {data.alternative ? (
          <ScenarioBlock label="🔄 Alternative" scenario={data.alternative} tone="alternative" />
        ) : (
          <div className="rounded-xl border border-neutral-800 bg-neutral-950 p-4 text-xs text-neutral-500">
            🔄 Chưa có ALTERNATIVE — chỉ theo dõi PRIMARY.
          </div>
        )}
      </div>

      <div className="rounded-lg border border-neutral-800 bg-neutral-950 px-3 py-2">
        <div className="text-[10px] font-mono font-bold uppercase tracking-wider text-neutral-500 mb-1">
          ⚠️ Risk notes
        </div>
        <ul className="flex flex-col gap-1">
          {data.risk_notes.map((note, index) => (
            <li key={`${index}-${note}`} className="text-[11px] text-neutral-400">
              • {note}
            </li>
          ))}
        </ul>
      </div>

      <div className="text-[10px] text-neutral-500 font-mono uppercase tracking-wider">
        Kế hoạch tham khảo — chưa phải entry. Bot không tự vào lệnh.
      </div>
    </div>
  );
};
