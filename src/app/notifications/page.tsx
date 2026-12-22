'use client';

import React from 'react';
import { NotificationChat } from '../../components/NotificationChat';

export default function NotificationsPage() {
  return (
    <div className="min-h-screen bg-neutral-950 text-neutral-100">
      <header className="sticky top-0 z-30 border-b border-neutral-800 bg-neutral-950/95 backdrop-blur px-4 md:px-6 py-3 flex flex-wrap items-center justify-between gap-3">
        <div className="flex items-center gap-3">
          <a
            href="/"
            className="px-2.5 py-1.5 rounded-lg border border-neutral-700 bg-neutral-900 text-xs font-mono text-neutral-300 hover:text-white hover:border-neutral-600"
          >
            ← Dashboard
          </a>
          <div>
            <h1 className="text-sm font-bold uppercase tracking-wide text-white">Notification Center</h1>
            <p className="text-[10px] font-mono text-neutral-500">
              Telegram-style chat · dashboard-only · 2 channel Primary / Scalp · realtime SSE
            </p>
          </div>
        </div>
        <div className="flex items-center gap-2">
          <a
            href="/start-entry"
            className="px-2.5 py-1.5 rounded-lg border border-indigo-500/40 bg-indigo-500/10 text-[11px] font-mono font-bold text-indigo-200 hover:bg-indigo-500/20"
          >
            Start Entry thủ công
          </a>
        </div>
      </header>

      <main className="max-w-7xl mx-auto p-3 md:p-5">
        <NotificationChat />
      </main>
    </div>
  );
}
