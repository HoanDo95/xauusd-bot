'use client';

import React, { useCallback, useEffect, useMemo, useState } from 'react';
import {
  fetchNotifications,
  markNotificationsRead,
  NotificationRecord,
} from '../lib/api';
import { TELEGRAM_WALLPAPER_URL } from '../lib/telegramTheme';

type ChatId = 'primary' | 'scalp';

interface ChatDef {
  id: ChatId;
  channel: 'primary' | 'scalp';
  label: string;
  subtitle: string;
  icon: string;
  avatar: string;
  matches: (item: NotificationRecord) => boolean;
}

// Noti chỉ có đúng 2 kênh: Primary và Scalp. Signal streams/shadow có mục riêng ở tab Signal Alerts.
const CHATS: ChatDef[] = [
  {
    id: 'primary',
    channel: 'primary',
    label: 'Primary Channel',
    subtitle: 'Daily View · Briefs · Kế hoạch ngày · Divergence · Legacy Signal',
    icon: 'P',
    avatar: 'from-amber-400 to-orange-700',
    matches: (item) => item.channel === 'primary',
  },
  {
    id: 'scalp',
    channel: 'scalp',
    label: 'Scalp Channel',
    subtitle: 'Daily Signal · RSI50/Swing · TP/SL outcomes · News Impact · Shadow alerts',
    icon: 'S',
    avatar: 'from-rose-400 to-pink-700',
    matches: (item) => item.channel === 'scalp',
  },
];

const CATEGORY_LABELS: Record<string, string> = {
  signal: 'TÍN HIỆU',
  outcome: 'KẾT QUẢ',
  daily_view: 'DAILY VIEW',
  daily_plan: 'KẾ HOẠCH NGÀY',
  weekend_brief: 'WEEKEND BRIEF',
  session: 'SESSION BRIEF',
  news_impact: 'NEWS IMPACT',
  divergence: 'PHÂN KỲ',
  setup: 'SETUP',
  scenario: 'KỊCH BẢN',
  entry_check: 'START ENTRY',
  ai_brief: 'AI BRIEF',
  shadow: 'SHADOW',
  shadow_outcome: 'SHADOW OUTCOME',
  message: 'THÔNG BÁO',
};

function timeLabel(iso: string): string {
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  return d.toLocaleTimeString('vi-VN', { hour: '2-digit', minute: '2-digit', hour12: false });
}

function listTimeLabel(iso?: string): string {
  if (!iso) return '';
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return '';
  const today = new Date();
  if (d.toDateString() === today.toDateString()) return timeLabel(iso);
  return d.toLocaleDateString('vi-VN', { day: '2-digit', month: '2-digit' });
}

function dateKey(iso: string): string {
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  return d.toLocaleDateString('vi-VN');
}

function dateLabel(iso: string): string {
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  const today = new Date();
  const yesterday = new Date(today);
  yesterday.setDate(today.getDate() - 1);
  if (d.toDateString() === today.toDateString()) return 'Hôm nay';
  if (d.toDateString() === yesterday.toDateString()) return 'Hôm qua';
  return d.toLocaleDateString('vi-VN', { weekday: 'short', day: '2-digit', month: '2-digit', year: 'numeric' });
}

function bubbleTone(severity: string, category: string): string {
  if (category === 'shadow') return 'border-violet-400/25 bg-[#1c1b33]';
  if (category === 'shadow_outcome') {
    if (severity === 'success') return 'border-emerald-400/25 bg-[#12261f]';
    if (severity === 'danger') return 'border-rose-400/25 bg-[#2a171b]';
    return 'border-violet-400/25 bg-[#1c1b33]';
  }
  if (severity === 'success' || category === 'outcome') return 'border-emerald-400/25 bg-[#12261f]';
  if (severity === 'danger') return 'border-rose-400/25 bg-[#2a171b]';
  if (severity === 'warning' || category === 'divergence' || category === 'news_impact' || category === 'setup') {
    return 'border-amber-400/25 bg-[#2a2217]';
  }
  if (category === 'signal') return 'border-indigo-400/25 bg-[#171c33]';
  return 'border-white/5 bg-[#212121]';
}

function badgeTone(severity: string, category: string): string {
  if (category === 'shadow') return 'bg-violet-500/20 text-violet-200 border-violet-400/40';
  if (category === 'shadow_outcome') {
    if (severity === 'success') return 'bg-emerald-500/20 text-emerald-300 border-emerald-400/40';
    if (severity === 'danger') return 'bg-rose-500/20 text-rose-300 border-rose-400/40';
    return 'bg-violet-500/20 text-violet-200 border-violet-400/40';
  }
  if (severity === 'success') return 'bg-emerald-500/20 text-emerald-300 border-emerald-400/40';
  if (severity === 'danger') return 'bg-rose-500/20 text-rose-300 border-rose-400/40';
  if (severity === 'warning') return 'bg-amber-500/15 text-amber-300 border-amber-400/30';
  if (category === 'signal') return 'bg-indigo-500/20 text-indigo-200 border-indigo-400/40';
  return 'bg-neutral-700/70 text-neutral-300 border-neutral-600';
}

function chatPreview(item?: NotificationRecord): string {
  if (!item) return 'Chưa có tin nhắn';
  const bodyLine = item.body.split('\n').find((line) => line.trim()) ?? item.title;
  return `${item.category === 'shadow' || item.category === 'shadow_outcome' ? '✦ ' : ''}${item.title} · ${bodyLine}`;
}

interface Props {
  className?: string;
}

export const NotificationChat: React.FC<Props> = ({ className }) => {
  const [items, setItems] = useState<NotificationRecord[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [chatId, setChatId] = useState<ChatId>('primary');
  const [query, setQuery] = useState('');
  const [category, setCategory] = useState('all');
  const [unreadOnly, setUnreadOnly] = useState(false);
  const [telegramOn, setTelegramOn] = useState(false);

  const load = useCallback(async (silent = false) => {
    if (!silent) setLoading(true);
    try {
      const res = await fetchNotifications({ limit: 500 });
      setItems(res.items);
      setTelegramOn(res.telegram_delivery === true);
      setError(null);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      if (!silent) setLoading(false);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  // Realtime SSE: prepend new notifications without waiting for refresh.
  useEffect(() => {
    let source: EventSource | null = null;
    let stopped = false;
    const connect = () => {
      if (stopped) return;
      source = new EventSource('/api/notifications/stream');
      source.addEventListener('notification', (event) => {
        try {
          const record = JSON.parse((event as MessageEvent).data) as NotificationRecord;
          setItems((prev) => {
            if (prev.some((item) => item.id === record.id)) return prev;
            return [record, ...prev].slice(0, 500);
          });
        } catch {
          void load(true);
        }
      });
      source.onerror = () => {
        source?.close();
        if (!stopped) window.setTimeout(connect, 5000);
      };
    };
    connect();
    return () => {
      stopped = true;
      source?.close();
    };
  }, [load]);

  const activeChat = CHATS.find((c) => c.id === chatId) ?? CHATS[0];

  const itemsForChat = useCallback(
    (id: ChatId) => {
      const def = CHATS.find((c) => c.id === id) ?? CHATS[0];
      return items.filter((item) => def.matches(item));
    },
    [items]
  );

  const activeAll = useMemo(() => itemsForChat(activeChat.id), [itemsForChat, activeChat.id]);
  const categories = useMemo(() => {
    const set = new Set<string>();
    activeAll.forEach((item) => set.add(item.category));
    return Array.from(set).sort();
  }, [activeAll]);

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    return activeAll.filter((item) => {
      if (category !== 'all' && item.category !== category) return false;
      if (unreadOnly && item.read) return false;
      if (!q) return true;
      return (
        item.title.toLowerCase().includes(q) ||
        item.body.toLowerCase().includes(q) ||
        item.category.toLowerCase().includes(q) ||
        (item.signal_id ?? '').toLowerCase().includes(q)
      );
    });
  }, [activeAll, category, unreadOnly, query]);

  const chronological = useMemo(() => [...filtered].reverse(), [filtered]);
  const groups = useMemo(() => {
    const out: Array<{ key: string; label: string; items: NotificationRecord[] }> = [];
    for (const item of chronological) {
      const key = dateKey(item.created_at);
      const last = out[out.length - 1];
      if (last && last.key === key) last.items.push(item);
      else out.push({ key, label: dateLabel(item.created_at), items: [item] });
    }
    return out;
  }, [chronological]);

  const unreadCount = useCallback(
    (id: ChatId) => itemsForChat(id).filter((item) => !item.read).length,
    [itemsForChat]
  );

  const markRead = async (ids?: string[], all = false) => {
    setBusy(true);
    try {
      if (all) {
        if (activeAll.every((item) => item.read)) return;
        await markNotificationsRead({ channel: activeChat.channel, all: true });
      } else if (ids && ids.length > 0) {
        const first = items.find((item) => item.id === ids[0]);
        await markNotificationsRead({
          ids,
          channel: first?.channel === 'primary' ? 'primary' : 'scalp',
        });
      }
      await load(true);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  };

  const selectChat = (id: ChatId) => {
    setChatId(id);
    setCategory('all');
  };

  return (
    <div className={`flex rounded-2xl overflow-hidden border border-neutral-800 bg-[#181818] text-neutral-100 shadow-2xl ${className ?? 'h-[calc(100vh-170px)] min-h-[640px]'}`}>
      {/* Telegram-style left sidebar */}
      <aside className="w-[330px] xl:w-[360px] shrink-0 flex-col border-r border-black/50 bg-[#212121] hidden md:flex">
        <div className="px-3 pt-3 pb-2 flex items-center gap-2">
          <button
            type="button"
            className="h-10 w-10 rounded-full hover:bg-white/5 flex items-center justify-center text-neutral-400 text-lg"
            title="Menu"
          >
            ☰
          </button>
          <div className="flex-1 flex items-center gap-2 rounded-full bg-[#2c2c2c] px-3 py-2">
            <span className="text-neutral-500 text-sm">⌕</span>
            <input
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              placeholder="Search"
              className="w-full bg-transparent text-xs text-neutral-100 placeholder:text-neutral-500 outline-none"
            />
            {query && (
              <button type="button" onClick={() => setQuery('')} className="text-neutral-500 hover:text-white text-xs">
                ✕
              </button>
            )}
          </div>
        </div>

        <div className="flex-1 overflow-y-auto py-2 px-1.5 flex flex-col gap-1">
          {CHATS.map((chat) => {
            const chatItems = itemsForChat(chat.id);
            const latest = chatItems[0];
            const unread = unreadCount(chat.id);
            const active = chat.id === chatId;
            return (
              <button
                key={chat.id}
                type="button"
                onClick={() => selectChat(chat.id)}
                className={`w-full text-left rounded-xl px-2.5 py-2 flex items-center gap-3 transition-colors ${
                  active ? 'bg-[#8774e1] text-white shadow' : 'hover:bg-white/5'
                }`}
              >
                <div className={`h-12 w-12 shrink-0 rounded-full bg-gradient-to-br ${chat.avatar} flex items-center justify-center text-base font-bold text-white shadow-inner`}>
                  {chat.icon}
                </div>
                <div className="min-w-0 flex-1">
                  <div className="flex items-center justify-between gap-2">
                    <span className={`text-[13px] font-bold truncate ${active ? 'text-white' : 'text-neutral-100'}`}>
                      {chat.label}
                    </span>
                    <span className={`text-[10px] font-mono shrink-0 ${active ? 'text-white/80' : 'text-neutral-500'}`}>
                      {listTimeLabel(latest?.created_at)}
                    </span>
                  </div>
                  <div className="mt-0.5 flex items-center justify-between gap-2">
                    <span className={`text-[11px] truncate ${active ? 'text-white/85' : 'text-neutral-400'}`}>
                      {chatPreview(latest)}
                    </span>
                    {unread > 0 && (
                      <span className={`shrink-0 min-w-[18px] h-[18px] px-1 rounded-full text-[10px] font-mono font-bold flex items-center justify-center ${
                        active ? 'bg-white text-[#8774e1]' : 'bg-[#8774e1] text-white'
                      }`}>
                        {unread > 99 ? '99+' : unread}
                      </span>
                    )}
                  </div>
                </div>
              </button>
            );
          })}
        </div>

        <div className="border-t border-black/30 px-3 py-2.5 flex flex-col gap-2">
          <div className="flex items-center gap-2">
            <select
              value={category}
              onChange={(e) => setCategory(e.target.value)}
              className="flex-1 bg-[#2c2c2c] border border-white/5 rounded-lg px-2 py-1.5 text-[11px] text-neutral-200 outline-none"
            >
              <option value="all">Tất cả loại</option>
              {categories.map((cat) => (
                <option key={cat} value={cat}>
                  {CATEGORY_LABELS[cat] || cat}
                </option>
              ))}
            </select>
            <label className="flex items-center gap-1.5 text-[10px] text-neutral-400 cursor-pointer select-none whitespace-nowrap">
              <input
                type="checkbox"
                checked={unreadOnly}
                onChange={(e) => setUnreadOnly(e.target.checked)}
                className="accent-[#8774e1]"
              />
              Chưa đọc
            </label>
          </div>
          <div className="flex items-center justify-between text-[10px] font-mono text-neutral-500">
            <span>{telegramOn ? 'Dashboard + Telegram' : 'Dashboard-only · Telegram off'}</span>
            <button
              type="button"
              disabled={busy || unreadCount(activeChat.id) === 0}
              onClick={() => void markRead(undefined, true)}
              className="text-[#b7a8ff] hover:text-white disabled:opacity-40"
            >
              Đọc tất cả
            </button>
          </div>
        </div>
      </aside>

      {/* Telegram-style chat panel */}
      <section className="flex-1 min-w-0 flex flex-col bg-[#0b0b10]">
        <header className="h-[60px] shrink-0 px-3 md:px-4 flex items-center justify-between gap-3 bg-[#212121] border-b border-black/50">
          <div className="flex items-center gap-3 min-w-0">
            <div className={`h-10 w-10 shrink-0 rounded-full bg-gradient-to-br ${activeChat.avatar} flex items-center justify-center text-sm font-bold text-white shadow`}>
              {activeChat.icon}
            </div>
            <div className="min-w-0">
              <div className="text-sm font-bold text-white truncate">{activeChat.label}</div>
              <div className="text-[10px] text-neutral-400 truncate">
                {activeChat.subtitle} · {activeAll.length} tin · {unreadCount(activeChat.id)} chưa đọc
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
                {CHATS.map((c) => (
                  <option key={c.id} value={c.id}>
                    {c.label}
                  </option>
                ))}
              </select>
            </div>
            <button
              type="button"
              onClick={() => void load(true)}
              className="h-9 px-2.5 rounded-full hover:bg-white/5 text-neutral-400 hover:text-white text-xs"
              title="Làm mới"
            >
              ⟳
            </button>
            <button
              type="button"
              disabled={busy || unreadCount(activeChat.id) === 0}
              onClick={() => void markRead(undefined, true)}
              className="h-9 px-3 rounded-full bg-[#8774e1] text-white text-[11px] font-semibold hover:bg-[#7663d6] disabled:opacity-40"
            >
              Đánh dấu đã đọc
            </button>
          </div>
        </header>

        {error && (
          <div className="mx-4 mt-3 rounded-lg border border-rose-500/30 bg-rose-500/10 px-3 py-2 text-xs font-mono text-rose-300">
            ⚠ {error}
          </div>
        )}

        <div
          className="flex-1 overflow-y-auto px-3 md:px-6 py-4"
          style={{ backgroundImage: TELEGRAM_WALLPAPER_URL, backgroundSize: '220px 220px', backgroundColor: '#0b0b10' }}
        >
          {loading ? (
            <div className="mx-auto w-fit rounded-full bg-black/50 px-4 py-2 text-xs font-mono text-neutral-300">
              Đang tải thông báo...
            </div>
          ) : groups.length === 0 ? (
            <div className="mx-auto mt-8 w-fit max-w-[85%] rounded-2xl rounded-bl-sm bg-[#212121] border border-white/5 px-4 py-3 text-xs text-neutral-300 shadow">
              {query || category !== 'all' || unreadOnly
                ? 'Không có tin nhắn khớp bộ lọc.'
                : 'Chưa có tin nhắn trong chat này. Bot sẽ gửi thông báo vào đây khi có tín hiệu / kết quả.'}
            </div>
          ) : (
            <div className="flex flex-col gap-1.5">
              {groups.map((group) => (
                <React.Fragment key={group.key}>
                  <div className="sticky top-0 z-10 flex justify-center py-2">
                    <span className="px-3 py-1 rounded-full bg-black/55 border border-white/10 text-[10px] font-mono text-neutral-300 backdrop-blur">
                      {group.label}
                    </span>
                  </div>
                  {group.items.map((item) => (
                    <div key={item.id} className="flex items-end gap-2 mb-1.5">
                      <div className={`mb-0.5 h-8 w-8 shrink-0 rounded-full bg-gradient-to-br ${activeChat.avatar} flex items-center justify-center text-[11px] font-bold text-white shadow`}>
                        {activeChat.icon}
                      </div>
                      <article
                        className={`max-w-[86%] md:max-w-[72%] rounded-2xl rounded-bl-sm border px-3 py-2 shadow-lg ${bubbleTone(item.severity, item.category)} ${
                          item.read ? 'opacity-90' : ''
                        }`}
                      >
                        <div className="flex flex-wrap items-center gap-1.5 mb-1">
                          <span className={`px-1.5 py-0.5 rounded border text-[9px] font-mono font-bold uppercase ${badgeTone(item.severity, item.category)}`}>
                            {CATEGORY_LABELS[item.category] || item.category}
                          </span>
                          {item.signal_id && (
                            <span className="text-[9px] font-mono text-neutral-500 truncate max-w-[180px]">{item.signal_id}</span>
                          )}
                          <span className="ml-auto text-[9px] font-mono text-neutral-500">{timeLabel(item.created_at)}</span>
                        </div>
                        <h2 className="text-[13px] font-bold text-white leading-snug">{item.title}</h2>
                        <pre className="mt-1.5 whitespace-pre-wrap break-words font-sans text-[12px] leading-relaxed text-neutral-200">
                          {item.body}
                        </pre>
                        <div className="mt-1.5 flex items-center justify-end gap-2 text-[9px] font-mono text-neutral-500">
                          {item.read ? (
                            <span className="text-[#9c8ff0]">✓✓</span>
                          ) : (
                            <>
                              <span className="w-1.5 h-1.5 rounded-full bg-[#8774e1]" />
                              <button
                                type="button"
                                disabled={busy}
                                onClick={() => void markRead([item.id])}
                                className="px-1.5 py-0.5 rounded border border-white/10 text-neutral-300 hover:text-white hover:border-white/25"
                              >
                                Đã đọc
                              </button>
                            </>
                          )}
                        </div>
                      </article>
                    </div>
                  ))}
                </React.Fragment>
              ))}
            </div>
          )}
        </div>

        {/* Telegram-style read-only composer bar */}
        <div className="shrink-0 px-3 md:px-4 py-2.5 bg-[#212121] border-t border-black/50">
          <div className="flex items-center gap-3 rounded-full bg-[#2c2c2c] px-4 py-2">
            <span className="text-neutral-400 text-lg leading-none">📎</span>
            <input
              readOnly
              value=""
              placeholder="Message — read-only notification center (không gửi Telegram)"
              className="flex-1 bg-transparent text-xs text-neutral-300 placeholder:text-neutral-500 outline-none cursor-default"
              aria-label="Read-only message composer"
            />
            <span className="text-neutral-400 text-lg leading-none">☺</span>
            <span className="h-8 w-8 rounded-full bg-[#8774e1] text-white flex items-center justify-center text-sm">🎙</span>
          </div>
        </div>
      </section>
    </div>
  );
};
