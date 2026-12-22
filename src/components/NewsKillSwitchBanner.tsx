'use client';

import React, { useEffect, useState } from 'react';
import { NewsCalendarData, NewsImpactResponse } from '../types';
import { directionTone, reactionDirection } from '../lib/newsImpact';

const CALENDAR_PAGE_SIZE = 10;

interface Props {
  newsData: NewsCalendarData | null;
  /** Optional measured reactions, joined to calendar events by event id. */
  newsImpact?: NewsImpactResponse | null;
  onToggleKillSwitch: () => void;
}

export const NewsKillSwitchBanner: React.FC<Props> = ({
  newsData,
  newsImpact,
  onToggleKillSwitch,
}) => {
  const [showCalendar, setShowCalendar] = useState(false);
  const [calendarPage, setCalendarPage] = useState(1);
  const calendarEventCount = newsData?.events?.length ?? 0;
  const calendarPageCount = Math.max(1, Math.ceil(calendarEventCount / CALENDAR_PAGE_SIZE));

  useEffect(() => {
    setCalendarPage(1);
  }, [showCalendar]);

  useEffect(() => {
    setCalendarPage((page) => Math.min(Math.max(1, page), calendarPageCount));
  }, [calendarPageCount]);

  if (!newsData) return null;

  const calendarEvents = newsData.events ?? [];
  const safeCalendarPage = Math.min(Math.max(1, calendarPage), calendarPageCount);
  const calendarStart = (safeCalendarPage - 1) * CALENDAR_PAGE_SIZE;
  const pagedCalendarEvents = calendarEvents.slice(calendarStart, calendarStart + CALENDAR_PAGE_SIZE);

  const isBlocked = newsData.isKillSwitchActive;
  const effectiveBias =
    newsData.effectiveBias ?? newsData.trendBias ?? (newsData.macroBias === 'AUTO' ? 'NEUTRAL' : newsData.macroBias);
  const impactByEvent = new Map(
    (newsImpact?.records ?? []).map((record) => [record.event_id, record])
  );
  const macroBiasColor = {
    BULLISH: 'text-emerald-400 bg-emerald-500/10 border-emerald-500/30',
    BEARISH: 'text-rose-400 bg-rose-500/10 border-rose-500/30',
    NEUTRAL: 'text-sky-400 bg-sky-500/10 border-sky-500/30',
  }[effectiveBias] || 'text-neutral-400 bg-neutral-800 border-neutral-700';

  return (
    <div className="flex flex-col gap-2">
      {/* Banner Strip */}
      <div
        className={`px-4 py-2.5 rounded-xl border flex flex-wrap items-center justify-between gap-3 text-xs transition-colors ${
          isBlocked
            ? 'bg-rose-950/40 border-rose-600/50 text-rose-200'
            : 'bg-neutral-900 border-neutral-800 text-neutral-300'
        }`}
      >
        {/* Left: Kill Switch Status */}
        <div className="flex items-center gap-3">
          <div className="flex items-center gap-2">
            <span
              className={`w-2 h-2 rounded-full ${
                isBlocked
                  ? 'bg-rose-500 animate-ping'
                  : newsData.killSwitchEnabled
                  ? 'bg-emerald-500'
                  : 'bg-neutral-500'
              }`}
            ></span>
            <span className="font-bold font-mono uppercase tracking-wider text-white">
              {isBlocked ? 'KILL SWITCH ACTIVE' : 'MACRO & NEWS SHIELD'}
            </span>
          </div>

          <span className="text-neutral-400 hidden sm:inline">|</span>

          <span className="text-neutral-300 line-clamp-1 font-mono text-[11px]">
            {newsData.killSwitchReason}
          </span>
        </div>

        {/* Right: Macro Bias Badge & Calendar Toggle */}
        <div className="flex items-center gap-3">
          <div className="flex items-center gap-1.5 font-mono text-[11px]">
            <span className="text-neutral-500">Macro Bias:</span>
            <span className={`px-2 py-0.5 rounded font-bold border ${macroBiasColor}`}>
              {newsData.macroBias === 'AUTO' ? `AUTO → ${effectiveBias}` : newsData.macroBias}
            </span>
            {typeof newsData.ema50 === 'number' && newsData.ema50 > 0 && (
              <span className="text-neutral-500 hidden md:inline">
                EMA50 ${newsData.ema50.toFixed(1)}
              </span>
            )}
          </div>

          <button
            onClick={() => setShowCalendar(!showCalendar)}
            className="text-amber-400 hover:text-amber-300 font-mono text-[11px] underline cursor-pointer"
          >
            {showCalendar ? 'Ẩn Lịch Tin' : 'Xem Lịch Tin Kinh Tế (CPI/NFP/FOMC)'}
          </button>
        </div>
      </div>

      {/* Expandable Economic Calendar Box */}
      {showCalendar && (
        <div className="bg-neutral-950 border border-neutral-800 rounded-xl p-4 flex flex-col gap-3 text-xs font-mono">
          <div className="flex items-center justify-between border-b border-neutral-850 pb-2">
            <span className="text-white font-bold">LỊCH SỰ KIỆN KINH TẾ QUAN TRỌNG (VÀNG/USD)</span>
            <span className="text-neutral-500 text-[11px]">
              BULLISH/BEARISH = phản ứng đo được sau tin · tạm dừng 30 phút trước/sau tin đỏ
            </span>
          </div>

          {newsData.nextHighImpactEvent ? (
            <div className="text-[11px] text-amber-300">
              Tin đỏ tiếp theo: <span className="font-bold">{newsData.nextHighImpactEvent.title}</span>{' '}
              ·{' '}
              {new Date(newsData.nextHighImpactEvent.scheduled_time).toLocaleString([], {
                month: 'numeric',
                day: 'numeric',
                hour: '2-digit',
                minute: '2-digit',
              })}
              {typeof newsData.nextHighImpactInMinutes === 'number'
                ? ` (sau ${newsData.nextHighImpactInMinutes} phút)`
                : ''}
            </div>
          ) : null}

          <div className="overflow-x-auto">
            <table className="w-full text-left">
              <thead>
                <tr className="text-neutral-500 border-b border-neutral-900 pb-1">
                  <th className="py-1">Sự kiện</th>
                  <th className="py-1">Thời gian</th>
                  <th className="py-1">Tác động</th>
                  <th className="py-1">Vàng</th>
                  <th className="py-1">USD</th>
                  <th className="py-1 text-right">Dự báo</th>
                  <th className="py-1 text-right">Trước đó</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-neutral-900">
                {pagedCalendarEvents.map((ev) => {
                  const evDate = new Date(ev.scheduled_time);
                  const isHigh = ev.impact === 'High';
                  const isPast = ev.status === 'PAST';
                  const isActive = ev.status === 'ACTIVE';
                  const impact = impactByEvent.get(ev.id);
                  const goldDirection = reactionDirection(impact?.reaction);
                  const usdDirection = reactionDirection(impact?.usd?.reaction);
                  return (
                    <tr
                      key={ev.id}
                      className={`text-neutral-300 ${isPast ? 'opacity-50' : ''}`}
                    >
                      <td className="py-2 font-medium text-white">{ev.title}</td>
                      <td className="py-2 text-neutral-400">
                        {evDate.toLocaleDateString([], { month: 'numeric', day: 'numeric' })}{' '}
                        {evDate.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' })}
                        {isPast ? (
                          <span className="text-neutral-600"> · đã qua</span>
                        ) : isActive ? (
                          <span className="text-rose-400"> · đang chặn</span>
                        ) : null}
                      </td>
                      <td className="py-2">
                        <span
                          className={`px-1.5 py-0.5 rounded text-[10px] font-bold ${
                            isHigh ? 'bg-rose-500/20 text-rose-400' : 'bg-amber-500/20 text-amber-400'
                          }`}
                        >
                          {ev.impact}
                        </span>
                      </td>
                      <td className="py-2">
                        <span
                          className={`px-1.5 py-0.5 rounded border text-[9px] font-bold ${directionTone(
                            goldDirection
                          )}`}
                        >
                          {goldDirection}
                        </span>
                      </td>
                      <td className="py-2">
                        <span
                          className={`px-1.5 py-0.5 rounded border text-[9px] font-bold ${directionTone(
                            usdDirection
                          )}`}
                        >
                          {usdDirection}
                        </span>
                      </td>
                      <td className="py-2 text-right text-neutral-400">{ev.forecast || '—'}</td>
                      <td className="py-2 text-right text-neutral-500">{ev.previous || '—'}</td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>

          {calendarPageCount > 1 && (
            <div className="flex flex-wrap items-center justify-between gap-2 pt-1 text-[10px] text-neutral-500">
              <span>
                Hiển thị {calendarStart + 1}–{Math.min(calendarStart + CALENDAR_PAGE_SIZE, calendarEvents.length)} /{' '}
                {calendarEvents.length} tin
              </span>
              <div className="flex items-center gap-1.5">
                <button
                  type="button"
                  disabled={safeCalendarPage <= 1}
                  onClick={() => setCalendarPage((page) => Math.max(1, page - 1))}
                  className="px-2 py-1 rounded border border-neutral-700 bg-neutral-900 text-neutral-300 hover:border-neutral-600 disabled:opacity-40 disabled:cursor-not-allowed cursor-pointer"
                >
                  ‹ Trước
                </button>
                <span className="px-2 text-neutral-400">
                  Trang {safeCalendarPage} / {calendarPageCount}
                </span>
                <button
                  type="button"
                  disabled={safeCalendarPage >= calendarPageCount}
                  onClick={() => setCalendarPage((page) => Math.min(calendarPageCount, page + 1))}
                  className="px-2 py-1 rounded border border-neutral-700 bg-neutral-900 text-neutral-300 hover:border-neutral-600 disabled:opacity-40 disabled:cursor-not-allowed cursor-pointer"
                >
                  Sau ›
                </button>
              </div>
            </div>
          )}
        </div>
      )}
    </div>
  );
};
