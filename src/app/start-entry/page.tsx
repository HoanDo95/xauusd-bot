'use client';

import React, { useState } from 'react';
import { runAiEntryCheck } from '../../lib/api';
import type { EntryCheckResult } from '../../types';
import { ZONE_PLAN } from '../../lib/zonePlan';

function fmt(value: number | null | undefined, digits = 2): string {
  return value != null && Number.isFinite(value) ? value.toFixed(digits) : '—';
}

export default function StartEntryPage() {
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [result, setResult] = useState<EntryCheckResult | null>(null);
  const [generatedAt, setGeneratedAt] = useState<string | null>(null);

  const run = async () => {
    if (loading) return;
    setLoading(true);
    setError(null);
    try {
      const response = await runAiEntryCheck();
      if (response.status === 'ok' && response.result) {
        setResult(response.result);
        setGeneratedAt(new Date().toLocaleString('vi-VN', { hour12: false }));
      } else {
        setResult(null);
        setError(response.message || 'Start Entry không khả dụng.');
      }
    } catch (err) {
      setResult(null);
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setLoading(false);
    }
  };

  const decision = result?.decision;
  const action = (decision?.action || '').toUpperCase();
  const plan = result?.entry_plan ?? null;
  const conflicts = result?.conflicts ?? [];

  return (
    <div className="min-h-screen bg-neutral-950 text-neutral-100">
      <header className="sticky top-0 z-30 border-b border-neutral-800 bg-neutral-950/95 backdrop-blur px-4 md:px-6 py-3 flex flex-wrap items-center justify-between gap-3">
        <div className="flex items-center gap-3">
          <a href="/" className="px-2.5 py-1.5 rounded-lg border border-neutral-700 bg-neutral-900 text-xs font-mono text-neutral-300 hover:text-white hover:border-neutral-600">
            ← Dashboard
          </a>
          <div>
            <h1 className="text-sm font-bold uppercase tracking-wide text-white">Start Entry thủ công</h1>
            <p className="text-[10px] font-mono text-neutral-500">Market panorama + AI reference view · read-only · không tạo signal, không quota, không auto-trade</p>
          </div>
        </div>
        <div className="flex items-center gap-2">
          <a href="/notifications" className="px-2.5 py-1.5 rounded-lg border border-amber-500/40 bg-amber-500/10 text-[11px] font-mono font-bold text-amber-200 hover:bg-amber-500/20">
            Thông báo
          </a>
          <button
            type="button"
            onClick={() => void run()}
            disabled={loading}
            className="px-4 py-2 rounded-lg bg-indigo-500 hover:bg-indigo-400 disabled:opacity-60 text-xs font-bold text-white shadow-sm"
          >
            {loading ? 'Đang phân tích...' : 'Start Entry'}
          </button>
        </div>
      </header>

      <main className="max-w-6xl mx-auto p-4 md:p-6 flex flex-col gap-4">
        <div className="rounded-xl border border-neutral-800 bg-neutral-900 p-4 flex flex-col gap-2">
          <h2 className="text-sm font-bold text-white">Chạy Start Entry</h2>
          <p className="text-xs text-neutral-400 leading-relaxed">
            Bấm <strong className="text-indigo-300">Start Entry</strong> để gọi <code className="text-neutral-300">POST /api/ai/entry-check</code>.
            Kết quả là góc nhìn tham khảo thủ công (không phải trade signal), đồng thời được lưu vào Notification Center channel Primary.
          </p>
          {generatedAt && <p className="text-[10px] font-mono text-neutral-500">Lần chạy gần nhất: {generatedAt}</p>}
        </div>

        {error && (
          <div className="rounded-xl border border-rose-500/40 bg-rose-500/10 p-4 text-xs font-mono text-rose-200">
            ⚠️ {error}
          </div>
        )}

        {!result && !error && !loading && (
          <div className="rounded-xl border border-dashed border-neutral-800 bg-neutral-900/40 p-8 text-center text-xs font-mono text-neutral-500">
            Chưa có kết quả. Bấm Start Entry ở góc trên.
          </div>
        )}

        {result && decision && (
          <>
            <section className="rounded-xl border border-indigo-500/30 bg-indigo-500/5 p-4 flex flex-col gap-3">
              <div className="flex flex-wrap items-center gap-2">
                <span className={`px-3 py-1.5 rounded-lg border text-xl font-black font-mono ${
                  action === 'BUY'
                    ? 'border-emerald-500/40 bg-emerald-500/10 text-emerald-300'
                    : action === 'SELL'
                      ? 'border-rose-500/40 bg-rose-500/10 text-rose-300'
                      : 'border-amber-500/40 bg-amber-500/10 text-amber-300'
                }`}>
                  {action || 'STANDBY'}
                </span>
                <span className="px-2 py-1 rounded border border-neutral-700 bg-neutral-950 text-[11px] font-mono text-neutral-300">
                  AI confidence {Math.round((decision.confidence_score ?? 0) * 100)}%
                </span>
                {decision.selected_scenario && (
                  <span className="px-2 py-1 rounded border border-sky-500/40 bg-sky-500/10 text-[11px] font-mono text-sky-300">
                    Scenario: {decision.selected_scenario}
                  </span>
                )}
                {decision.model && <span className="text-[10px] font-mono text-neutral-500">model: {decision.model}</span>}
              </div>
              {decision.reason && (
                <p className="text-xs text-neutral-300 leading-relaxed whitespace-pre-wrap">{decision.reason}</p>
              )}
              <p className="text-[10px] font-mono text-neutral-500">
                Generated: {result.generated_at || '—'} · View-only, không phải trade signal.
              </p>
            </section>

            {conflicts.length > 0 && (
              <section className="rounded-xl border border-amber-500/40 bg-amber-500/10 p-4">
                <h2 className="text-xs font-bold uppercase tracking-wide text-amber-300">Conflicts / Advisories</h2>
                <ul className="mt-2 list-disc space-y-1 pl-5 text-xs text-amber-100">
                  {conflicts.map((line, idx) => <li key={`${idx}-${line}`}>{line}</li>)}
                </ul>
              </section>
            )}

            <section className="rounded-xl border border-neutral-800 bg-neutral-900 p-4 flex flex-col gap-3">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <h2 className="text-sm font-bold text-white">Entry Plan tham khảo (Zone view)</h2>
                {plan && (
                  <span className={`px-2 py-0.5 rounded border text-[10px] font-mono font-bold ${
                    plan.valid
                      ? 'border-emerald-500/40 bg-emerald-500/10 text-emerald-300'
                      : 'border-amber-500/40 bg-amber-500/10 text-amber-300'
                  }`}>
                    {plan.source} · {plan.side} · {plan.valid ? 'ZONE OK' : 'INVALID'}
                  </span>
                )}
              </div>
              {plan ? (
                <>
                  <div className="grid grid-cols-2 md:grid-cols-3 lg:grid-cols-6 gap-3">
                    {[
                      ['Entry', fmt(plan.entry)],
                      [`SL (${ZONE_PLAN.sl} giá)`, fmt(plan.stop_loss)],
                      [`TP1 (${ZONE_PLAN.tp1} giá)`, fmt(plan.take_profit_1)],
                      [`TP2 (${ZONE_PLAN.tp2} giá)`, fmt(plan.take_profit_2)],
                      ['R:R TP2', plan.risk_reward ? `1:${plan.risk_reward.toFixed(2)}` : '—'],
                      ['Readiness', plan.readiness != null ? `${plan.readiness}%` : '—'],
                    ].map(([label, value]) => (
                      <div key={label} className="rounded-lg border border-neutral-800 bg-neutral-950/60 px-3 py-2">
                        <div className="text-[9px] font-mono uppercase tracking-wider text-neutral-500">{label}</div>
                        <div className="mt-0.5 text-sm font-bold font-mono text-white tabular-nums">{value}</div>
                      </div>
                    ))}
                  </div>
                  <p className="text-[11px] text-neutral-400 leading-relaxed">{plan.note}</p>
                </>
              ) : (
                <p className="text-xs font-mono text-neutral-500">Không có entry plan tham khảo trong lần check này.</p>
              )}
            </section>

            {result.scenarios?.scenarios?.length > 0 && (
              <section className="rounded-xl border border-neutral-800 bg-neutral-900 p-4 flex flex-col gap-2">
                <h2 className="text-sm font-bold text-white">Scenarios</h2>
                <div className="flex flex-col gap-2">
                  {result.scenarios.scenarios.map((scenario) => (
                    <div key={scenario.id} className="rounded-lg border border-neutral-800 bg-neutral-950/60 p-3 text-xs">
                      <div className="flex flex-wrap items-center gap-2">
                        <span className="font-bold text-white">{scenario.name}</span>
                        <span className="px-1.5 py-0.5 rounded border border-neutral-700 text-[10px] font-mono text-neutral-400">{scenario.role}</span>
                        <span className="text-[10px] font-mono text-neutral-500">{scenario.bias} · conf {scenario.confidence}% · {scenario.valid ? 'VALID' : 'INVALID'}</span>
                      </div>
                      <p className="mt-1 text-neutral-400">{scenario.trigger}</p>
                      <p className="mt-1 font-mono text-[11px] text-neutral-300">
                        Entry {fmt(scenario.entry)} · SL {fmt(scenario.stop_loss)} · TP1 {fmt(scenario.take_profit_1)} · TP2 {fmt(scenario.take_profit_2)}
                      </p>
                    </div>
                  ))}
                </div>
              </section>
            )}
          </>
        )}
      </main>
    </div>
  );
}
