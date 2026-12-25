import type {
  ActionViewResponse,
  AiDecision,
  AiSignalReview,
  BotConfig,
  Candle,
  CandlesResponse,
  DailyMacroReport,
  DivergenceAlertsResponse,
  EconomicEvent,
  EntryCheckResult,
  LiveViewResponse,
  MacroBias,
  MacroFlowResponse,
  MarketContext,
  MarketOutlook,
  NewsCalendarData,
  NewsImpactResponse,
  Rsi50SwingResponse,
  SwingShadowResponse,
  SwingFtmoShadowResponse,
  TopdownPaResponse,
  WorkflowEventsResponse,
  ScenarioResponse,
  Signal,
  StrategistView,
  TrendBias,
  TradingViewWebhookPayload,
} from '../types';

export type SimulateSetupType = 'BUY_PINBAR' | 'SELL_PINBAR' | 'RANDOM_CANDLE';

export interface HtfCandlesResponse {
  timeframe: string;
  candles: Candle[];
}

export interface SignalsResponse {
  total: number;
  signals: Signal[];
  signalsToday: number;
  maxSignalsPerDay: number;
  /** Optional daily cap state (default false = unlimited). */
  dailyQuotaEnabled?: boolean;
  dailyQuotaReached: boolean;
}

export interface ConfigResponse {
  status: string;
  message: string;
  config: BotConfig;
}

/** POST /api/scanner/start — enables the scanner and sends the reference scenario view. */
export interface StartScannerResponse {
  status: string;
  telegramSent: boolean;
  telegramError?: string;
  liveView: LiveViewResponse;
  scenarios: ScenarioResponse;
  /** DECISION mode only: AI verdict; null when disabled/unavailable. */
  aiDecision?: AiDecision | null;
  /** Present when DECISION mode was enabled but AI was unavailable. */
  aiError?: string | null;
}

/** POST /api/scanner/stop — pauses the scanner without touching quota/signals. */
export interface StopScannerResponse {
  status: string;
}

/** POST /api/scenarios/telegram — manual reference-scenario snapshot send. */
export interface ScenarioTelegramResponse {
  status: string;
  telegramSent: boolean;
  message?: string;
}

export interface SetupInboxItem {
  setup_id: string;
  scenario_id: string;
  name: string;
  role: string;
  bias: string;
  status: string;
  valid: boolean;
  confidence: number;
  trigger_price: number | null;
  trigger_direction: string;
  entry: number | null;
  stop_loss: number | null;
  take_profit_1: number | null;
  take_profit_2: number | null;
  invalidation: string;
  distance_now: number | null;
  distance_atr: number | null;
  watch_distance: number;
  stale: boolean;
  session: string;
  flags: string[];
  pre_alerted: boolean;
  last_event_bar: number | null;
  created_at: string;
  updated_at: string;
}

export interface InboxSignal {
  id: string;
  source: 'SETUP_ENGINE' | 'SCANNER' | 'SCANNER_SCENARIO' | 'SIMULATION' | string;
  side: string;
  entry: number;
  stop_loss: number;
  take_profit_1: number;
  take_profit_2: number;
  status: string;
  created_at: string;
  outcome_at: string | null;
  dedup_key: string;
  ai_verdict: string | null;
  ai_confidence: number | null;
  telegram_message_id: number | null;
  is_simulated: boolean;
}

export interface SetupInboxEvent {
  event: string;
  setup_id?: string | null;
  scenario_id?: string | null;
  scenario_name?: string | null;
  created_at?: string | null;
  candle_timestamp?: number | null;
  reason?: string | null;
  signal_id?: string | null;
  [key: string]: unknown;
}

export interface SetupInboxResponse {
  generatedAt: string;
  lastBar: number | null;
  price: number | null;
  session: string;
  quietMode: boolean;
  watchDistance: number;
  h4Atr: number;
  setups: SetupInboxItem[];
  signals: InboxSignal[];
  events: SetupInboxEvent[];
}

export interface HealthResponse {
  status: string;
  symbol: string;
  timeframe: string;
  signalsCount: number;
  candlesCount: number;
  isActive: boolean;
  signalsToday: number;
  maxSignalsPerDay: number;
  /** Optional daily cap state (default false = unlimited). */
  dailyQuotaEnabled?: boolean;
  dailyQuotaReached: boolean;
  dataSource: string;
  dataSourceLabel: string;
  volumeSource?: string;
  priceSource?: string;
  spotPrice?: number | null;
  spotBasis?: number | null;
  livePrice?: number | null;
  ema50?: number;
  trendBias?: TrendBias;
  killSwitchActive?: boolean;
  /** Optional H4 trend filter state (default false). */
  h4FilterEnabled?: boolean;
  /** AI review enabled (default true for new configs). */
  aiReviewEnabled?: boolean;
  /** DECISION | VETO_ONLY */
  aiReviewMode?: 'DECISION' | 'VETO_ONLY' | string;
  /** Optional Volume Delta/CVD gate state (default false). */
  volumeDeltaFilterEnabled?: boolean;
  /** Optional hard RSI gate state (default false). */
  rsiFilterEnabled?: boolean;
  /** Standalone RSI divergence alert worker state (default true). */
  divergenceAlertEnabled?: boolean;
  /** PRIMARY-scenario trigger Telegram alert state (default true). */
  actionTriggerAlertEnabled?: boolean;
  /** 08:00 Daily Plan Telegram state (default true). */
  dailyPlanEnabled?: boolean;
  /** True only when the live feed is fresh and not a fallback seed. */
  feedOk?: boolean;
  /** Age of the last scanner tick in seconds (null before the first scan). */
  lastScanAgeSecs?: number | null;
  /** True when a Telegram bot token is configured (never returned). */
  telegramConfigured?: boolean;
  /** True when a webhook passphrase is configured (never returned). */
  webhookPassphraseConfigured?: boolean;
}

export interface AiReviewResponse {
  status: 'success' | 'disabled' | 'unavailable' | 'error';
  review?: AiSignalReview;
  message?: string;
}

/**
 * POST /api/ai/entry-check response. This is an on-demand check, not a trade
 * signal: it never sends Telegram, inserts a signal, consumes quota or trades.
 */
export interface AiEntryCheckResponse {
  status: 'ok' | 'unavailable';
  /** Always false: the manual entry check is a market view, not a trade signal. */
  is_signal?: boolean;
  /** "MANUAL_ENTRY_CHECK" when returned by the backend. */
  source?: string;
  result?: EntryCheckResult;
  message?: string;
}

export interface MacroBiasResponse {
  macro_bias: MacroBias;
  effective_bias: TrendBias;
  ema50?: number;
  trend_bias?: TrendBias;
  daily_report: DailyMacroReport | null;
  is_kill_switch_active: boolean;
  active_blocking_event: EconomicEvent | null;
  kill_switch_enabled: boolean;
}

export interface DailyMacroTriggerResponse {
  status: string;
  message: string;
  report: DailyMacroReport;
  events_synced: number;
}

export interface SimulateSetupResponse {
  status: 'signal_triggered' | 'candle_added';
  simulated?: boolean;
  candle?: Candle;
  signal?: Signal;
  message?: string;
}

export interface TelegramTestResponse {
  status: 'success' | 'error';
  message: string;
}

export interface TradingViewWebhookResponse {
  status: string;
  action_taken?: string;
  message?: string;
  reason?: string;
  signal?: Signal;
}

export interface LotCalculationResponse {
  lotSize: number;
  riskAmountUsd: number;
  potentialProfitTp1Usd: number;
  potentialProfitTp2Usd: number;
  estimatedMarginUsd: number;
  riskAssessment: string;
}

async function request<T>(path: string, init?: RequestInit): Promise<T> {
  const res = await fetch(path, {
    ...init,
    headers: {
      'Content-Type': 'application/json',
      ...(init?.headers as Record<string, string> | undefined),
    },
  });

  const payload = (await res.json().catch(() => ({}))) as { message?: string } & T;
  if (!res.ok) {
    throw new Error(payload?.message || `API request failed: ${path} (${res.status})`);
  }
  return payload as T;
}

/** GET /api/candles — live closed OHLCV candles + dynamic S/R + EMA trend. */
export function fetchCandles(): Promise<CandlesResponse> {
  return request<CandlesResponse>('/api/candles');
}

/**
 * GET /api/context — read-only D1/H4/H1 market context.
 * The Rust engine returns 204 until the higher-timeframe feed is ready;
 * the Express fallback has no context endpoint, so resolve to null.
 */
export async function fetchMarketContext(): Promise<MarketContext | null> {
  const res = await fetch('/api/context');
  if (res.status === 204) return null;
  if (!res.ok) throw new Error(`API request failed: /api/context (${res.status})`);
  const contentType = res.headers.get('content-type') || '';
  if (!contentType.includes('application/json')) return null;
  return (await res.json()) as MarketContext;
}

/**
 * GET /api/htf-candles — closed H4/D1 candles for the "view toàn cảnh" chart.
 * The Express dev fallback has no HTF endpoint; resolve to an empty list there.
 */
export async function fetchHtfCandles(
  timeframe: 'H4' | 'D1' = 'H4',
  limit = 120
): Promise<HtfCandlesResponse> {
  const params = new URLSearchParams({
    timeframe,
    limit: String(limit),
  });
  const res = await fetch(`/api/htf-candles?${params.toString()}`);
  if (!res.ok) return { timeframe, candles: [] };
  const contentType = res.headers.get('content-type') || '';
  if (!contentType.includes('application/json')) return { timeframe, candles: [] };
  const payload = (await res.json()) as Partial<HtfCandlesResponse>;
  return {
    timeframe: payload.timeframe || timeframe,
    candles: Array.isArray(payload.candles) ? payload.candles : [],
  };
}

/**
 * GET /api/divergence-alerts — standalone RSI divergence warnings.
 * The Express dev fallback has no endpoint; resolve to a safe empty payload.
 */
export async function fetchDivergenceAlerts(): Promise<DivergenceAlertsResponse> {
  const empty: DivergenceAlertsResponse = { enabled: false, timeframes: [], alerts: [] };
  try {
    const res = await fetch('/api/divergence-alerts');
    if (!res.ok) return empty;
    const contentType = res.headers.get('content-type') || '';
    if (!contentType.includes('application/json')) return empty;
    const payload = (await res.json()) as Partial<DivergenceAlertsResponse>;
    return {
      enabled: payload.enabled === true,
      timeframes: Array.isArray(payload.timeframes) ? payload.timeframes : [],
      alerts: Array.isArray(payload.alerts) ? payload.alerts : [],
    };
  } catch {
    return empty;
  }
}

/**
 * GET /api/macro-flow — read-only macro/flow snapshot.
 * The Express dev fallback has no endpoint; resolve to a safe loading state.
 */
export async function fetchMacroFlow(): Promise<MacroFlowResponse> {
  try {
    const res = await fetch('/api/macro-flow');
    if (!res.ok) return { status: 'loading' };
    const contentType = res.headers.get('content-type') || '';
    if (!contentType.includes('application/json')) return { status: 'loading' };
    const payload = (await res.json()) as Partial<MacroFlowResponse>;
    if (payload.status === 'ok' && payload.snapshot) {
      return { status: 'ok', snapshot: payload.snapshot };
    }
    if (payload.status === 'disabled') return { status: 'disabled' };
    return { status: 'loading' };
  } catch {
    return { status: 'loading' };
  }
}

/** GET /api/swing-ftmo-shadow — read-only shadow for the two passing FTMO 0.05-lot variants. */
export async function fetchSwingFtmoShadow(limit = 50): Promise<SwingFtmoShadowResponse | null> {
  try {
    const res = await fetch(`/api/swing-ftmo-shadow?limit=${Math.max(1, Math.min(200, limit))}`);
    if (!res.ok) return null;
    const contentType = res.headers.get('content-type') || '';
    if (!contentType.includes('application/json')) return null;
    return (await res.json()) as SwingFtmoShadowResponse;
  } catch {
    return null;
  }
}

/** GET /api/topdown-pa — read-only shadow journal for the Top-Down PA v1 engine. */
export async function fetchTopdownPa(limit = 20): Promise<TopdownPaResponse | null> {
  try {
    const res = await fetch(`/api/topdown-pa?limit=${Math.max(1, Math.min(200, limit))}`);
    if (!res.ok) return null;
    const contentType = res.headers.get('content-type') || '';
    if (!contentType.includes('application/json')) return null;
    return (await res.json()) as TopdownPaResponse;
  } catch {
    return null;
  }
}

/**
 * GET /api/live-view — read-only preview of the current scanner setup.
 * Never sends Telegram, stores a signal, or consumes the daily quota.
 * The Express dev fallback has no endpoint; resolve to a safe no-data payload.
 */
export async function fetchLiveView(): Promise<LiveViewResponse> {
  const unavailable: LiveViewResponse = {
    status: 'no_data',
    message: 'Live view chưa sẵn sàng từ backend.',
    candles: 0,
  };
  try {
    const res = await fetch('/api/live-view');
    if (!res.ok) return unavailable;
    const contentType = res.headers.get('content-type') || '';
    if (!contentType.includes('application/json')) return unavailable;
    return (await res.json()) as LiveViewResponse;
  } catch {
    return unavailable;
  }
}

/**
 * GET /api/action-view — one read-only "Should I enter now?" verdict.
 * Never sends Telegram, stores a signal, consumes quota or auto-trades. The
 * Express dev fallback has no endpoint; resolve to a safe no-data payload.
 */
export async function fetchActionView(): Promise<ActionViewResponse> {
  const unavailable: ActionViewResponse = {
    verdict: 'NO_TRADE',
    headline: 'Chưa đủ dữ liệu',
    reason: 'Action view chưa sẵn sàng từ backend.',
    caution: null,
    signal: null,
    primaryScenario: null,
    macroFlow: null,
    volumeQuality: 'NONE',
    volumeWarning: null,
    source: '',
    volumeSource: '',
    generated_at: '',
  };
  try {
    const res = await fetch('/api/action-view');
    if (!res.ok) return unavailable;
    const contentType = res.headers.get('content-type') || '';
    if (!contentType.includes('application/json')) return unavailable;
    return (await res.json()) as ActionViewResponse;
  } catch {
    return unavailable;
  }
}

/**
 * GET /api/market-view — always-available H1 Market Outlook.
 * Read-only: never sends Telegram, inserts a signal or consumes quota.
 */
export async function fetchMarketView(): Promise<MarketOutlook | null> {
  try {
    const res = await fetch('/api/market-view');
    if (!res.ok) return null;
    const contentType = res.headers.get('content-type') || '';
    if (!contentType.includes('application/json')) return null;
    return (await res.json()) as MarketOutlook;
  } catch {
    return null;
  }
}

/**
 * POST /api/market-view/strategist — manual read-only AI strategist refresh.
 * No Telegram, signal or quota. Returns the cached/parsed view or null.
 */
export async function refreshMarketStrategist(): Promise<StrategistView | null> {
  try {
    const res = await fetch('/api/market-view/strategist', { method: 'POST' });
    if (!res.ok) return null;
    return (await res.json()) as StrategistView | null;
  } catch {
    return null;
  }
}

/**
 * GET /api/scenarios — four read-only reference scenarios for the current market.
 * Never sends Telegram, stores a signal, or consumes the daily quota. The Express
 * dev fallback has no endpoint; resolve to a safe no-data payload.
 */
export async function fetchScenarios(): Promise<ScenarioResponse> {
  const unavailable: ScenarioResponse = {
    status: 'no_data',
    generated_at: '',
    price: null,
    source: '',
    volume_source: '',
    market: null,
    scenarios: [],
    warnings: ['Scenario view chưa sẵn sàng từ backend.'],
  };
  try {
    const res = await fetch('/api/scenarios');
    if (!res.ok) return unavailable;
    const contentType = res.headers.get('content-type') || '';
    if (!contentType.includes('application/json')) return unavailable;
    return (await res.json()) as ScenarioResponse;
  } catch {
    return unavailable;
  }
}

/** POST /api/scanner/start — enable the scanner and send the reference scenario view. */
export function startScanner(): Promise<StartScannerResponse> {
  return request<StartScannerResponse>('/api/scanner/start', {
    method: 'POST',
  });
}

/** POST /api/scanner/stop — pause the scanner (only flips `is_active`). */
export function stopScanner(): Promise<StopScannerResponse> {
  return request<StopScannerResponse>('/api/scanner/stop', {
    method: 'POST',
  });
}

/** POST /api/scenarios/telegram — send the manual reference-scenario snapshot. */
export function sendScenariosTelegram(): Promise<ScenarioTelegramResponse> {
  return request<ScenarioTelegramResponse>('/api/scenarios/telegram', {
    method: 'POST',
  });
}

/** GET /api/signals — signal history plus today's Sniper quota counters. */
export function fetchSignals(): Promise<SignalsResponse> {
  return request<SignalsResponse>('/api/signals');
}

/** GET /api/config — current bot configuration. */
export function fetchConfig(): Promise<BotConfig> {
  return request<BotConfig>('/api/config');
}

/** POST /api/config — persist bot configuration to disk. */
export function saveConfig(config: BotConfig): Promise<ConfigResponse> {
  return request<ConfigResponse>('/api/config', {
    method: 'POST',
    body: JSON.stringify(config),
  });
}

/** GET /api/news-calendar — ForexFactory USD events + Kill Switch state. */
export function fetchNewsCalendar(): Promise<NewsCalendarData> {
  return request<NewsCalendarData>('/api/news-calendar');
}

export interface NewsRefreshResponse {
  status: string;
  currentEvents: number;
  nextWeekEvents: number;
  touched: number;
  updatedAt?: string | null;
  message?: string;
}

/** POST /api/news/refresh — sync this week + next week ForexFactory calendar. */
export function refreshNewsCalendar(): Promise<NewsRefreshResponse> {
  return request<NewsRefreshResponse>('/api/news/refresh', { method: 'POST' });
}

/** GET /api/news-impact — advisory news classification + post-event gold reaction. */
export function fetchNewsImpact(limit = 50): Promise<NewsImpactResponse> {
  return request<NewsImpactResponse>(`/api/news-impact?limit=${limit}`);
}


/** GET /api/rsi50-swing — live view-only RSI50 Swing status/journal. */
export function fetchRsi50Swing(): Promise<Rsi50SwingResponse> {
  return request<Rsi50SwingResponse>('/api/rsi50-swing');
}

/** GET /api/swing-shadow — structural/swing shadow of the legacy strict scanner. */
export function fetchSwingShadow(): Promise<SwingShadowResponse> {
  return request<SwingShadowResponse>('/api/swing-shadow');
}

/** GET /api/workflow-events — exact workflow timestamps for one signal. */
export function fetchWorkflowEvents(signalId: string): Promise<WorkflowEventsResponse> {
  return request<WorkflowEventsResponse>(
    `/api/workflow-events?signal_id=${encodeURIComponent(signalId)}`
  );
}

/** GET /api/health — engine, feed, quota and trend status. */
export function fetchHealth(): Promise<HealthResponse> {
  return request<HealthResponse>('/api/health');
}

/** GET /api/macro-bias/latest — latest macro report & effective EMA trend. */
export function fetchMacroBias(): Promise<MacroBiasResponse> {
  return request<MacroBiasResponse>('/api/macro-bias/latest');
}

/** POST /api/cron/trigger-daily-macro — sync ForexFactory and rebuild the EMA report. */
export function triggerDailyMacroScan(): Promise<DailyMacroTriggerResponse> {
  return request<DailyMacroTriggerResponse>('/api/cron/trigger-daily-macro', {
    method: 'POST',
  });
}

/** POST /api/simulate-setup — manual test setup; never consumes the daily quota. */
export function simulateSetup(type: SimulateSetupType): Promise<SimulateSetupResponse> {
  return request<SimulateSetupResponse>('/api/simulate-setup', {
    method: 'POST',
    body: JSON.stringify({ type }),
  });
}

/** POST /api/telegram/test — send a Telegram test ping. */
export function testTelegram(token: string, chatId: string): Promise<TelegramTestResponse> {
  return request<TelegramTestResponse>('/api/telegram/test', {
    method: 'POST',
    body: JSON.stringify({ token, chatId }),
  });
}

/** POST /api/telegram/send-signal — dispatch one specific signal alert. */
export function sendSignalTelegram(
  signal: Signal,
  token: string,
  chatId: string
): Promise<TelegramTestResponse & { messageId?: number }> {
  return request<TelegramTestResponse & { messageId?: number }>('/api/telegram/send-signal', {
    method: 'POST',
    body: JSON.stringify({ signal, token, chatId }),
  });
}

/**
 * POST /api/ai/review-signal — manual AI Chief Risk Officer review.
 * Veto-only and side-effect free: never sends Telegram or consumes the daily quota.
 */
export function reviewSignal(
  signal: Signal,
  context?: MarketContext | null
): Promise<AiReviewResponse> {
  return request<AiReviewResponse>('/api/ai/review-signal', {
    method: 'POST',
    body: JSON.stringify(context ? { signal, context } : { signal }),
  });
}

/**
 * POST /api/ai/entry-check — manual on-demand AI decision + reference entry plan.
 * Never sends Telegram, inserts a signal, consumes quota or auto-trades. A 503
 * response resolves to `status: 'unavailable'` so the card can show a compact
 * error without throwing.
 */
export async function runAiEntryCheck(): Promise<AiEntryCheckResponse> {
  try {
    const res = await fetch('/api/ai/entry-check', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
    });
    const payload = (await res.json().catch(() => ({}))) as Partial<AiEntryCheckResponse>;
    if (!res.ok || payload.status !== 'ok' || !payload.result) {
      return {
        status: 'unavailable',
        message: payload.message || `AI Entry Check không khả dụng (${res.status}).`,
      };
    }
    return payload as AiEntryCheckResponse;
  } catch {
    return {
      status: 'unavailable',
      message: 'AI Entry Check chưa sẵn sàng từ backend.',
    };
  }
}

/** GET /api/setup-inbox — read-only grouped setups, recent events and signals. */
export function fetchSetupInbox(): Promise<SetupInboxResponse> {
  return request<SetupInboxResponse>('/api/setup-inbox');
}

/** POST /api/calculate-lot — server-side position sizing. */
export function calculateLot(payload: {
  account_balance: number;
  risk_percentage: number;
  sl_distance: number;
  tp1_distance?: number;
  tp2_distance?: number;
  current_price?: number;
  leverage?: number;
}): Promise<LotCalculationResponse> {
  return request<LotCalculationResponse>('/api/calculate-lot', {
    method: 'POST',
    body: JSON.stringify(payload),
  });
}

/** POST /api/webhook/tradingview — forward a TradingView alert into the engine. */
export function sendTradingViewWebhook(
  payload: TradingViewWebhookPayload
): Promise<TradingViewWebhookResponse> {
  return request<TradingViewWebhookResponse>('/api/webhook/tradingview', {
    method: 'POST',
    body: JSON.stringify(payload),
  });
}

export interface NotificationRecord {
  id: string;
  created_at: string;
  channel: 'primary' | 'scalp' | string;
  category: string;
  severity: string;
  title: string;
  body: string;
  signal_id?: string | null;
  read: boolean;
}

export interface NotificationUnread {
  primary: number;
  scalp: number;
  total: number;
}

export interface NotificationListResponse {
  items: NotificationRecord[];
  total: number;
  unread: NotificationUnread;
  /** True when alerts are also sent to Telegram. */
  telegram_delivery?: boolean;
}

/** GET /api/notifications — persistent dashboard notification center archive. */
export async function fetchNotifications(params?: {
  channel?: 'primary' | 'scalp' | 'all';
  category?: string;
  unreadOnly?: boolean;
  q?: string;
  limit?: number;
}): Promise<NotificationListResponse> {
  const search = new URLSearchParams();
  if (params?.channel && params.channel !== 'all') search.set('channel', params.channel);
  if (params?.category && params.category !== 'all') search.set('category', params.category);
  if (params?.unreadOnly) search.set('unread_only', 'true');
  if (params?.q?.trim()) search.set('q', params.q.trim());
  if (params?.limit) search.set('limit', String(params.limit));
  const query = search.toString();
  const res = await fetch(`/api/notifications${query ? `?${query}` : ''}`, {
    cache: 'no-store',
    credentials: 'same-origin',
  });
  if (!res.ok) throw new Error(`API request failed: /api/notifications (${res.status})`);
  return (await res.json()) as NotificationListResponse;
}

/** POST /api/notifications/read — mark notifications read by id/channel/all. */
export async function markNotificationsRead(payload: {
  ids?: string[];
  channel?: 'primary' | 'scalp';
  all?: boolean;
}): Promise<{ status: string; updated: number; unread: NotificationUnread }> {
  const res = await fetch('/api/notifications/read', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'same-origin',
    body: JSON.stringify(payload),
  });
  if (!res.ok) throw new Error(`API request failed: /api/notifications/read (${res.status})`);
  return await res.json();
}

export function notificationsStreamUrl(channel?: 'primary' | 'scalp'): string {
  return `/api/notifications/stream${channel ? `?channel=${channel}` : ''}`;
}
