# XAUUSD Bot — Sniper Signal Engine

A production-oriented XAU/USD signal engine with **100% free market data**,
Telegram delivery, a trader dashboard, and **unlimited signals/day by default**
(optional 1–5/day cap).

> **Risk disclaimer:** This software is for research and signal automation only.
> It is **not financial advice**. Leveraged gold trading can lose more than your
> deposit. Verify every signal yourself and never risk money you cannot afford
> to lose.

## What it does

- **Rust engine** (`rust-backend/`): Tokio + Axum, scans closed M15/H1 candles 24/7.
- **Selectable data source**: Binance `PAXGUSDT` (default, native volume) or
  TwelveData XAU/USD OHLC with Yahoo GC=F volume (fallback PAXG → NONE); RSI is
  computed locally from the selected closes.
- **Dynamic S/R zones**: swing-high/low clustering, not fixed lines.
- **Pinbar + volume absorption**: rejection wick + volume ≥ 1.5× MA20.
- **EMA50/200 trend filter**: `BULLISH`, `BEARISH`, `NEUTRAL`, or `AUTO`.
- **Entry / SL / TP1 / TP2 / R:R / lot size**: SL buffer 5–25 USD, TP1 at min R:R
  (default 1:2), TP2 at 1:3, lot size scaled to the risk %.
- **Entry execution modes** (dashboard config): `MARKET` uses the live price when it
  is within `max_entry_drift_points` (default 2.5 USD) of the last closed candle;
  `LIMIT_RETEST` waits for the S/R retest; `BREAKOUT` places a stop entry 0.5 USD
  beyond the signal candle. `broker_price_offset` shifts every price to match your
  broker feed.
- **Freshness & isolation guards**: stale closed candles are rejected
  (`max_candle_age_secs`, default 120s); `FALLBACK_SEED` data is never analysed or
  tracked; simulated signals never consume the daily quota and are excluded from
  stats and outcome Telegram alerts.
- **Session pre-alerts**: Telegram briefing **30 minutes after the Daily View** (so Daily View always comes first); London 08:00 / New York 09:30 local open
  (DST-aware), no weekend alerts, persisted dedup so a restart does not resend.
- **Daily Plan 07:00**: read-only Telegram summary with macro/news context and
  the PRIMARY/ALTERNATE/WATCHLIST view; never consumes quota or inserts a signal.
- **Daily quota (optional)**: **unlimited by default** — every setup that passes
  AI Decision, hard risk, session/news and per-candle dedup is sent. Turn on
  `daily_quota_enabled` to cap real signals at `max_signals_per_day` (1–5) per
  Vietnam trading day (`UTC+7`). Per-candle dedup still prevents duplicate alerts.
- **Outcome tracking**: automatically updates `Active → Target1Hit / Target2Hit /
  StopLossHit` from subsequent closed candles, with conservative same-candle
  handling.
- **Performance stats**: live win rate, average R, net R, profit factor; simulated
  signals are excluded.
- **Telegram alerts**: HTML format with entry, SL, TP1, TP2, R:R, lot size, volume
  rationale, and a risk warning.
- **Alert delivery**: alerts always go to the dashboard notification center. Set
  `TELEGRAM_DELIVERY_ENABLED=true` to send them to Telegram as well and enable the
  Telegram commands; the default (`false`) is dashboard-only. Restart to apply.
- **Telegram commands**: authorized admin chat can use `/start`, `/stop`, `/view`,
  `/start-entry`, `/status`, `/help`; `/start` sends the reference scenario view
  without spending quota, and `/start-entry` runs a manual AI entry check (no
  signal, no quota, no auto-trade). Set `TELEGRAM_ADMIN_CHAT_ID` (falls back to a
  numeric `TELEGRAM_CHAT_ID`).
- **Outcome alerts**: follow-up Telegram messages when TP1, TP2, or SL is hit.
- **Dashboard**: dark trading UI, live candles, quota status, signal history,
  config, TradingView webhook sandbox.

## Thuật ngữ

- **Sniper Signal Stream** — chỉ hiển thị **trade signal đã xác nhận** (đã qua
  đủ filter và được ghi vào danh sách tín hiệu). Kịch bản tham khảo không xuất
  hiện trong stream này.
- **Action View** — trả lời câu hỏi “có nên vào lệnh bây giờ?” với một trong bốn
  verdict `BUY` / `SELL` / `WAIT` / `NO_TRADE`. Đây là view read-only, không phải
  lệnh tự động.
- **Scenario View** — các kế hoạch tham khảo `PRIMARY` / `ALTERNATE` /
  `WATCHLIST`, kèm trigger, Entry/SL/TP và R:R. Không phải trade signal.
- **Trigger** — điều kiện kích hoạt kịch bản, ví dụ `M15 close < 3916.51`
  (ABOVE/BELOW dùng giá đóng nến, TOUCH dùng biên độ râu nến).
- **Entry / SL / TP1 / TP2 / R:R** — giá vào, stop loss, hai mục tiêu chốt lời và
  tỷ lệ lợi nhuận/rủi ro.
- **Macro / Flow** — bối cảnh vĩ mô (FRED/Yahoo/CFTC) và dòng tiền; chỉ tư vấn,
  không phải bộ lọc cứng.
- **Divergence** — phân kỳ RSI giữa giá và động lượng; cảnh báo độc lập, không
  phải tín hiệu vào lệnh.
- **Volume proxy** — volume Yahoo GC=F (COMEX futures) hoặc PAXG dùng thay cho
  tick volume XAU/USD thật; chỉ nên xem là tương đối.

## Free data sources (no paid API keys)

| Data | Source | Key |
|---|---|---|
| Gold OHLCV + volume (default) | Binance `PAXGUSDT` public API | none |
| Gold OHLC + futures volume proxy | TwelveData `time_series` XAU/USD + Yahoo `GC=F` volume (fallback PAXG) | optional `TWELVEDATA_API_KEY` |
| Gold OHLC + volume proxy | TwelveData `time_series` XAU/USD + Binance `PAXGUSDT` volume | optional `TWELVEDATA_API_KEY` |
| Gold OHLC + tick volume | OANDA v20 `XAU_USD` candles (`volume` = tick volume) | optional `OANDA_API_TOKEN` |
| Spot `XAU/USD` reference (basis only) | TwelveData free `/price`, fallback `gold-api.com` | optional |
| US high-impact calendar | ForexFactory public JSON | none |
| Trend | EMA50/200 computed locally | none |
| Daily macro commentary (optional) | OpenCode Go (default), Gemini or OpenRouter | optional |
| AI decision layer (default `DECISION`, legacy `VETO_ONLY`) | OpenCode Go, default `gemini-4-argon` | optional (key required) |
| Alerts | Telegram Bot API | `@BotFather` token |

### PAXG → XAU/USD spot basis calibration

By default, Binance `PAXGUSDT` is the OHLCV + volume source, but PAXG can trade at a
**$5–$11 premium/discount** versus spot XAU/USD. With
`use_auto_spot_basis` enabled (default true), each Binance-mode scan:

1. Fetches the spot reference from TwelveData
   `https://api.twelvedata.com/price?symbol=XAU/USD&apikey=...` when
   `TWELVEDATA_API_KEY` is set.
2. Falls back to the free `https://api.gold-api.com/price/XAU` endpoint if
   TwelveData is missing or fails.
3. Computes `basis = spot − (live PAXG − broker_price_offset)`, clamps it to
   ±100 USD, and shifts every closed OHLC candle plus the live price by that
   basis (rounded to 2 decimals).
4. Logs `🌐 Spot basis: spot=4111.17, basis=+5.07` and exposes
   `spotPrice`, `spotBasis` and `priceSource` on `/api/health` and
   `/api/candles`.

The spot quote is cached for **300 seconds** (~288 calls/day, safely inside the
TwelveData free tier of 800/day). In `BINANCE_PAXG` mode, TwelveData
`time_series` is only a fallback for the signal-timeframe feed when Binance
fails. In `TWELVEDATA` mode, OHLC comes from `time_series`
(`15min` / `1h` / `4h` / `1day`, `timezone=UTC`, `order=ASC`) and volume is
merged from Yahoo GC=F (COMEX futures) by matching candle timestamps, with
Binance PAXG as fallback; RSI is computed locally from the TwelveData closes.
Yahoo uses `period1/period2` (the `range=` endpoint returns HTTP 429 from the
production network), a 10-minute cache, retry/backoff and a 30-minute circuit
breaker after three consecutive failures. Set
`YAHOO_FUTURES_VOLUME_ENABLED=false` in `rust-backend/.env` for a hard startup
kill, or toggle `yahoo_futures_volume_enabled` in the dashboard for a runtime
kill. The feed reports `volumeSource = "YAHOO_FUTURES_PROXY"` when Yahoo
matches, `"BINANCE_PAXG_PROXY"` when it falls back, and `"NONE"` when neither
matches. TwelveData responses are cached per timeframe (M15 300s, H1/H4 900s,
D1 3600s), keeping usage at roughly 500 requests/day on the free tier. If the proxy has no matching timestamps, the feed reports
`volumeSource = "NONE"`; turn off `volume_filter_enabled` in the dashboard if
you want signals without volume. A persisted `data_source` is preserved on
startup; only empty/unknown values fall back to `BINANCE_PAXG`. The manual
`broker_price_offset` remains supported and is applied before the auto basis;
turn `use_auto_spot_basis` off to use only the manual offset. If both spot
providers fail, the engine keeps Binance PAXG candles with the manual offset
and reports `spotBasis: null`. Defaults remain `data_source = "BINANCE_PAXG"`
and `volume_filter_enabled = true`.

In `OANDA` mode, OHLC and volume come from the OANDA v20 `XAU_USD` candles
(`granularity=M15/H1/H4/D`, `price=M`, `order=A`). OANDA exposes **tick
volume**, not consolidated real volume, and has no taker buy/sell split, so
`volumeSource = "OANDA_TICK"` and delta/CVD is disabled; the AI uses it only as
relative volume/surge context. Responses are cached per timeframe (M15 300s,
H1/H4 900s, D1 3600s). Set `OANDA_API_TOKEN` and `OANDA_ENV=practice` (default)
or `live`. If OANDA is unavailable, the feed falls back to TwelveData when its
key exists, then Binance PAXG.

### AI provider chain (switch and fallback)

Every AI call used for signals — AI Decision, AI Risk Officer, Market
Strategist and News Impact Analyst — goes through `rust-backend/src/ai_providers.rs`.
`AI_PROVIDERS` lists providers in order; the first one that answers wins, the
rest are fallbacks:

```env
AI_PROVIDERS="claude_cli:claude-sonnet-5-5,codex_cli:gpt-6.3-astra,antigravity_cli,opencode_go"
```

| Entry | Calls | Auth |
|---|---|---|
| `claude_cli[:model]` | `claude -p --output-format json` (tools off) | logged-in Claude Code CLI |
| `codex_cli[:model]` | `codex exec -s read-only --ephemeral` | logged-in Codex CLI |
| `antigravity_cli[:model]` | `agy -p --output-format json` | logged-in Antigravity CLI |
| `opencode_go[:model]` | OpenCode Go HTTP (429 retry + fallback model) | `OPENCODE_GO_API_KEY` |

- Switch provider or model by editing the list and restarting the bot. Empty
  `AI_PROVIDERS` keeps the old `opencode_go`-only behaviour; `opencode_go` is
  skipped when its key is missing.
- CLI providers need the CLI installed on `PATH` (or `CLAUDE_CLI_PATH`,
  `CODEX_CLI_PATH`, `ANTIGRAVITY_CLI_PATH`) and signed in on the machine that
  runs the bot. They run in an empty temp folder and are asked for JSON only.
- Timeouts: `AI_CLI_TIMEOUT_SECS` (default 60) per CLI call,
  `AI_CHAIN_BUDGET_SECS` (default 150) for the whole chain. A provider that
  fails is skipped for `AI_PROVIDER_COOLDOWN_SECS` (default 300) unless every
  provider is cooling down. `CODEX_CLI_REASONING_EFFORT` defaults to `low`.
- The startup log shows the resolved chain
  (`🤖 AI providers (thứ tự fallback): ...`) and each answer logs which
  provider replied. The `provider`/`model` fields of AI decisions record it too.
- Measured on Windows: Claude haiku ~2 s, Codex `gpt-6.3-astra` (low) ~7 s,
  Antigravity default model ~7 s for a short prompt.
- The 07:00 macro report keeps its own `AI_PROVIDER` setting below.

### Optional AI macro report

AI is **optional** and only decorates the once-a-day (07:00) macro report. Core
signal generation — EMA50/200 trend, S/R zones, pinbar, volume and the optional
daily quota — never calls an AI API.

- `AI_PROVIDER` is optional and case-insensitive: `OPENCODE_GO`, `GEMINI`,
  `OPENROUTER`, or `NONE`. Leave it empty to auto-detect:
  `OPENCODE_GO_API_KEY` → OpenCode Go, else `GEMINI_API_KEY` → Gemini, else
  `OPENROUTER_API_KEY` → OpenRouter, else no AI. `NONE` forces the free path.
- **OpenCode Go** (recommended) uses the OpenAI-compatible endpoint
  `https://opencode.ai/inference/go/openai/v1` (override with
  `OPENCODE_GO_BASE_URL`) and `OPENCODE_GO_MODEL` (default `gemini-4-argon`,
  best reasoning). Tested alternatives: `deepseek-v4.1-flash`
  (cheap/reasoning) and `glm-5.3-flash` (fast/cheap). Requests send
  `User-Agent: xauusd-bot/1.0` and a per-day
  `x-opencode-session: xauusd-macro-<UTC date>` header.
- Gemini uses its OpenAI-compatible endpoint
  (`https://generativelanguage.googleapis.com/v1beta/openai`) with
  `GEMINI_MODEL` (default `gemini-2.5-flash`).
- OpenRouter is supported with `OPENROUTER_MODEL` (default
  `anthropic/claude-3.5-sonnet`, the previous behaviour).
- The scheduled AI report is **one call per day** at 07:00 (the manual Daily
  Cron trigger makes one extra call if pressed). No key or a failed AI call =
  deterministic EMA50/200 report. Signals never depend on the AI provider.
- The key lives only in the environment / `rust-backend/.env`; it is never
  logged or committed.
- The daily report bias is **advisory only**. The cron never writes it into
  `config.macro_bias`, so `AUTO` keeps following EMA50/200 dynamically; an
  explicit `BULLISH`/`BEARISH`/`NEUTRAL` choice is preserved.

### AI Decision Mode (default) + legacy VETO_ONLY

`ai_signal_review_enabled` defaults to **ON** for new/default configs; an
existing `data/bot_state.json` that explicitly stored `false` stays off until
you change it. `ai_review_mode` defaults to **`DECISION`** and accepts
`DECISION` or `VETO_ONLY` (invalid values sanitize to `DECISION`).

**`DECISION` — AI is the primary decision layer.** The Rust engine still owns
every hard risk rule; the AI chooses the direction:

- Candidate discovery is deliberately **relaxed**: `volume_filter_enabled=false`
  and `macro_bias="NEUTRAL"` for the analysis pass, so AI can review setups that
  the old soft filters would have rejected.
- The AI receives the full collected brief: current price/source/volume caveat,
  D1/H4/H1 bias/EMA/channel/ATR/S-R, Macro & Flow scorecard (real yield, DXY,
  gold, GLD/IAU, COT, VIX/GVZ, MMF), RSI M15/H1/H4, Volume Delta/CVD with the
  PAXG-proxy warning, PRIMARY/ALTERNATE/WATCHLIST scenarios, the candidate
  setup, upcoming High-Impact USD events, and Vietnam session time.
- It returns `BUY`, `SELL` or `STANDBY`, `confidence_score`, a selected
  scenario and a short reason. A `STANDBY`, opposite direction, or confidence
  below `ai_signal_review_min_confidence` means **no trade signal**.
- After AI approval, the soft HTF/Volume Delta/RSI filters are **skipped** (the
  AI already weighed them as context). Hard checks still run: SL/TP ordering,
  minimum R:R, risk budget, optional daily quota, session window, news kill
  switch and dedup. The AI never sets or changes live SL/TP.
- **Fail-closed on AI failure**: if `OPENCODE_GO_API_KEY` is missing, the
  provider errors/times out, or the JSON is malformed, there is no trade signal
  in `DECISION` mode regardless of `ai_signal_review_fail_open`.
- **Start** runs one AI decision and sends an `AI MARKET BRIEF` to Telegram with
  the action/confidence/selected scenario/reason plus the compact scenario body.
  Start still never inserts a signal or consumes quota. If AI is unavailable it
  sends the scenario summary and returns `aiError`; it does not block Start.
  The response includes `aiDecision` and `aiError`, and `/api/action-view`
  exposes the latest decision as `aiDecision`.
- **Early entry at 90% confluence:** when the pinbar analyzer finds no
  candidate, the scanner may build a pending signal from a valid
  `PRIMARY`/`ALTERNATE` scenario whose `confidence >= early_entry_min_confidence`
  (default `90`). The AI still has to approve `BUY`/`SELL`. The entry remains the
  scenario trigger (`BREAKOUT`/`LIMIT`, shown as `PENDING`), never a market
  chase. Set `early_entry_enabled=false` to disable this path.
- **Anti-chase filter (default ON):** if the daily change is at or below
  `anti_chase_daily_change_pct` (default `-2.0%`) and RSI H1 is below
  `anti_chase_rsi_h1` (default `25`) or M15 has a Bullish divergence, bearish
  breakout/breakdown scenarios are invalidated and the pullback/rejection
  scenario is promoted. The bullish mirror uses `+2.0%` and RSI H1 `>75`.
- **Confidence cap:** a scenario may reach `>=90%` only when macro/D1/H4 agree,
  RSI H1 is `30–65`, and there is no opposite M15 divergence. Otherwise the
  confluence score is capped at 85/75/65. This score is **not** a win
  probability.
- **Structural SL:** breakout/breakdown SL is anchored beyond the recent M15
  swing high/low plus a structural buffer. If the structural SL is wider than
  the 45-point maximum risk, the scenario is invalid rather than tightened into
  the retest zone.
- **Pullback max overshoot:** a `LIMIT` entry is cancelled instead of filled
  when the fill candle overshoots entry by more than `0.5R` without closing back
  through the level. The bot waits for a recalculated S/R zone rather than
  entering at the top of a spike near the SL.
- **Pullback confirmation:** `bearish_rejection` with RSI M15 `>=70` at
  resistance (mirror: `bullish_bounce` with RSI M15 `<=30` at support) receives
  a +10 confluence bonus and can reach `>=90` when macro/D1-H4 and RSI H1 are
  healthy. This is confirmation of an exhausted pullback, not a breakout chase.
- **PAXG volume is a weak proxy:** it is weighted below 10% in the AI brief and
  never used as the main reason for a signal. Yahoo GC=F futures volume is
  weighted below 20% and is also confirmation-only. True XAU/USD tick volume
  requires a paid OANDA/FXCM/CME feed.
- One AI decision call per real signal attempt. Multiple signals per day are
  possible by default; each still goes through AI Decision + hard risk +
  session/news + per-candle dedup. Simulated setups never call the AI and never
  consume quota.
- Accepted signals carry `ai_verdict`, `ai_confidence` and `ai_reason`.

**`VETO_ONLY` — legacy behaviour.** The AI reviews each real deterministic
signal and may only approve, contradict or return `STANDBY`; an opposite
direction or low confidence blocks the signal. `ai_signal_review_fail_open`
(default `true`) applies **only** here: AI error/timeout lets the deterministic
signal proceed, and setting it to `false` makes VETO_ONLY fail-closed. Start
keeps sending the plain scenario summary.

**RSI 70/30 meaning:** `RSI >= 70` is **Overbought** and `RSI <= 30` is
**Oversold**. These flag an extended move, not an automatic reversal; a
bullish/bearish divergence is a warning, not an entry. RSI remains context/AI
input unless the optional hard `rsi_filter_enabled` gate is explicitly turned
on.

Manual test endpoint: `POST /api/ai/review-signal` with
`{"signal": {...}, "context": {...}}` (or a raw signal). It returns
`{"status":"success","review":{...}}`, sends no Telegram and consumes no quota.

**Manual AI Entry Check (`/start-entry` / `POST /api/ai/entry-check`).** This is
an on-demand "what would the AI do right now?" check. It builds the same brief as
Scanner Start, asks for one BUY/SELL/STANDBY decision, and returns a **reference**
entry plan derived from the deterministic candidate or the selected scenario
(`CANDIDATE` / `PRIMARY` / `ALTERNATE` / `WATCHLIST`). Levels are validated with
the same SL/TP ordering, R:R and risk-budget checks as a live signal; an unsafe
plan is returned with `valid=false` and the reason. It never inserts or sends a
trade signal, never sends Telegram by itself, never consumes quota and never
trades. AI STANDBY may still return the PRIMARY scenario as a clearly-labelled
reference plan. When a scenario clears the early-entry threshold before its M15
trigger confirms, the plan is marked `readiness=<confidence>` and
`early_entry=true`; the entry is still the scenario trigger (a pending order).
The endpoint returns `{"status":"ok","result":{...}}` or HTTP 503
`{"status":"unavailable","message":"..."}`. The Telegram command is admin-only
and rate-limited to once per 30 seconds per chat.

### Portfolio risk guardrails

Per-trade risk is not enough when the bot can send multiple signals per day, so
the final signal gate also checks portfolio exposure:

| Config | Default | Meaning |
|---|---|---|
| `risk_guardrails_enabled` | `true` | Enable the portfolio checks |
| `max_concurrent_signals` | `2` | Max live `Active`/`Target1Hit` signals (`0` = unlimited) |
| `max_daily_risk_percent` | `3.0` | Max total risk USD sent per VN day, as % of account (`0` = unlimited) |
| `max_daily_loss_r` | `2.0` | Stop new signals after realized loss reaches `-2R` (`0` = unlimited) |
| `same_direction_cooldown_minutes` | `60` | Cooldown between same-direction signals (`0` = off) |

The checks run atomically at the final signal gate for the scanner and both
webhook paths. A blocked signal is logged and never sent to Telegram. Simulated
signals are ignored. `/api/health` exposes `riskGuardrailsEnabled`,
`maxConcurrentSignals`, `maxDailyRiskPercent`, `maxDailyLossR` and
`sameDirectionCooldownMinutes`.

After TP1, the tracker attaches a `management_note` to the outcome alert:
move SL to break-even for the remaining position, consider taking 50% at TP1,
and trail by M15 structure. The bot still never places or modifies orders.

**Backtest-derived strategy filters (2025 PAXG proxy):**

| Config | Default | Meaning |
|---|---|---|
| `counter_macro_filter_enabled` | `true` | Skip entries whose macro/flow alignment is `COUNTER` (backtest: -0.50R/trade) |
| `bearish_rejection_enabled` | `false` | Enable the `bearish_rejection` scenario (backtest: -0.57R/trade) |
| `min_rsi_h1_for_buy` | `30.0` | Block BUY entries when RSI H1 is below this value (0 = off; backtest <30: -0.32R) |
| `htf_levels_enabled` | `true` | Merge H4/H1/D1 S/R into the scenario level set; a level confirmed by 2+ HTF timeframes is preferred for breakout/breakdown triggers |
| `structural_sl_atr_cap` | `1.0` | Cap a breakout/breakdown structural stop at N × H4 ATR from the broken level (0 = off) |

COUNTER-macro PRIMARY scenarios are no longer promoted: the ranking prefers an
`ALIGNED` scenario for PRIMARY. If no aligned scenario exists, the counter
scenario is shown as non-tradable and Action View returns `NO_TRADE`.

**Scenario geometry (2026-11-16):** the old scenario builder read S/R only from
the M15 window, so a breakdown trigger could sit 18 points below the real H4
support while carrying a 44-point stop (5.25× H4 ATR). The builder now merges
M15 zones with H4/H1/D1 S/R and EMA levels, counts distinct HTF timeframes as
confluence, and caps the structural stop. Example on the live 3855.55 market:
breakdown trigger moved from 3837.09 / SL 3881.52 (risk 44.43) to 3851.15 /
SL 3861.74 (risk 10.59). Cost-adjusted A/B (0.05R per trade): PAXG 2025
+0.037R → +0.110R; Dukascopy 2025 +0.096R → +0.141R; Dukascopy 2022–2023
-0.043R → +0.031R. The 2022–2023 result is still not statistically
significant (95% CI [-0.077, +0.140]); forward-testing remains required.

These filters are based on backtests without a full spread/commission model and
should be revalidated on true XAU/USD data.

### RSI context (Phase R1/R2)

RSI is **advisory/context first**. The Rust engine computes Wilder RSI on
closed candles and exposes it everywhere the bot makes or explains a decision:

- `GET /api/context` returns `rsi_m15`, `rsi_h1`, `rsi_h4` and `rsi_d1`
  snapshots (`value`, `state`, `divergence`). The dashboard "View toàn cảnh"
  panel shows M15/H1/H4/D1 with Oversold/Overbought colouring and divergence
  badges. The AI prompt also receives the D1 RSI line.
- Every real signal carries `rsi_value`, `rsi_state` and `rsi_divergence`; they
  are shown in the signal modal and appended to Telegram alerts.
- Both AI modes receive the RSI block plus the 3-layer rules (H4/H1
  supply/demand confluence + RSI extreme/divergence + volume confirmation).
  Missing or contradictory layers should push the AI to `STANDBY`. In
  `DECISION` mode RSI is context the AI weighs; in `VETO_ONLY` it can still only
  veto. Neither mode ever sets live SL/TP.
- The optional hard gate (`rsi_filter_enabled`) is **OFF by default**, so live
  behaviour is unchanged. When enabled it supports `EXTREME`, `DIVERGENCE` or
  `BOTH` and only applies to real signals; simulations skip it.

Phase R0 backtest evidence (why the default stays OFF):

| Variant | Trades | Net R | Profit factor |
|---|---|---|---|
| `rsi_extreme` (70/30 at trigger candle) | 0/871 | — | — |
| `rsi_extreme_65_35` | 1 | — | — |
| `rsi_divergence` | 69 | −4.76R | 0.94 |
| `htf_h4_d1_rsi_both` | 42 | +7.93R | 1.31 |

`htf_h4_d1_rsi_both` was profitable in-sample (+7.93R, PF 1.31) and OOS
(+5.78R, PF 2.00), but that is a single variant and not enough to change the
default. **Recommendation:** keep RSI as context/AI input; do not enable the
hard filter without new forward-test evidence.

Phase R1 then tested whether the RSI extreme should be measured over a recent
window instead of the trigger candle, plus regime/slope variants:

| Variant | Trades | Net R | PF | MaxDD | OOS Net R | OOS PF |
|---|---:|---:|---:|---:|---:|---:|
| `rsi_recent_extreme_10` | 10 | −2.28 | 0.75 | 6.17 | +1.94 | 3.00 |
| `rsi_recent_extreme_20` | 30 | −7.79 | 0.71 | 18.57 | +6.90 | 8.00 |
| `rsi_recent_extreme_10_65_35` | 26 | +8.29 | 1.53 | 5.13 | +4.92 | 6.00 |
| `rsi_recent_extreme_20_65_35` | 78 | −6.06 | 0.93 | 20.00 | +9.69 | 2.67 |
| `rsi_regime_cross_50` | 376 | +54.01 | 1.25 | 38.00 | +47.52 | 2.53 |
| `htf_h4_d1_rsi_regime_50` | 204 | +53.69 | 1.44 | 16.00 | +14.40 | 2.07 |
| `htf_h4_d1` (reference) | 541 | +209.85 | 1.66 | 31.00 | +54.93 | 2.14 |

Recent-extreme unlocks trades but does not create a robust edge: 10→20 lookback
adds trades at negative marginal expectancy, and 70/30 vs 65/35 is not stable.
Regime/slope variants are momentum-aligned and cut 57–64% of trades while
lowering expectancy and raising full-sample drawdown. `htf_h4_d1` remains the
best quality/return profile; no RSI gate beats it on net R or PF. **Phase R1
conclusion: keep RSI context/AI-only.** If a drawdown-reduction experiment is
wanted, `htf_h4_d1_rsi_regime_50` / `_regime_cross_50` can be forward-tested with
the explicit expectation of lower profit and lower PF.

**2026-11-27 swing + RSI50 re-test:** the current swing baseline still wins on net R,
OOS and 5/5 window consistency. `rsi_regime_50` improves PF/avg R and cuts drawdown but
loses ~39% net R and is weaker OOS; the RSI50 divergence-pullback stream overlaps swing
too little to be a confluence filter. See `docs/SWING_RSI50_COMBINE_2026-11-27.md`. No
config, signal or Telegram change.

### Macro & Flow (Phase M1/M2, read-only/advisory)

The dashboard has a **Macro & Flow** card that answers the top-down questions
before a technical setup:

- **Macro context/regime**: FRED DGS10, DGS2, DFII10 real yield, 2s10s curve,
  broad dollar, VIX, MMF assets.
- **Capital flows**: Yahoo DXY, gold futures, GLD/IAU (ETF price/volume proxy),
  TLT, SPY, VIX, GVZ.
- **COT**: CFTC COMEX gold non-commercial net, weekly change, open interest.
- **Scorecard**: macro bias, confidence (max 95%), score, direction, driver,
  flow quality, risk/rate/USD/volatility regimes, and Vietnamese notes.

The card is **read-only**: it never changes signal generation, quota or Telegram
trade alerts. ETF flow is a price/volume proxy (not issuer holdings); COT is
weekly and lagged; GVZ/VIX is an options-skew proxy, not full skew.

Phase M2 adds **advisory alignment** to real signals and the Live Setup preview:

```text
BUY  + macro BULLISH  → ALIGNED
BUY  + macro BEARISH  → COUNTER
SELL + macro BEARISH  → ALIGNED
SELL + macro BULLISH  → COUNTER
```

- Every real signal carries `macro_flow_alignment` / `macro_flow_note`; Telegram
  and the signal modal show them.
- The AI prompt includes the macro/flow block and may lower confidence or choose
  `STANDBY` when the setup is counter-macro.
- `GET /api/live-view` returns the same alignment in its `macroFlow` block; the
  Live Setup card shows an ALIGNED/COUNTER/MIXED/UNKNOWN chip.
- **No hard macro filter**: alignment is advisory only; it does not block a
  signal in code. AI veto remains the only macro-related block.

### Scenario View + Start-to-Telegram (Phase C4)

The dashboard has a **Scenario View** card with four reference scenarios even
when the strict signal engine says `no_setup`:

```text
Bullish breakout · Bearish breakdown · Bullish bounce · Bearish rejection
```

The API ranks them transparently instead of showing four equal ideas:

- `priority = confidence`
  `+100` when `valid`, `+30`/`-30` for macro ALIGNED/COUNTER, `+20` when the
  scenario bias matches H4, `+10` for R:R ≥ `min_risk_reward`, and `+10` when
  price is within `1.5 × ATR` of the entry.
- Sorted by priority, then confidence, then validity.
- `PRIMARY` is the highest-priority scenario. `ALTERNATE` is the first
  subsequent scenario with the opposite bias (or the second scenario). All
  remaining ideas are `WATCHLIST`.
- Every scenario still shows trigger, entry, SL, TP1/TP2, R:R, invalidation,
  confidence, macro/flow alignment and `VALID`/`NOT VIABLE`. The card shows
  PRIMARY/ALTERNATE as two large cards and WATCHLIST as a compact expandable
  list. This is read-only reference planning, not a confirmed signal; the card
  never inserts a signal or consumes quota.

Pressing **Start** now:

1. Enables `is_active`.
2. Builds the live view + scenario view immediately.
3. In `DECISION` mode, runs one AI decision from the full brief. In `VETO_ONLY`
   mode it does not call the AI on Start (legacy behaviour).
4. Sends Telegram: `DECISION` sends an **AI MARKET BRIEF** with the AI verdict
   plus the compact PRIMARY/ALTERNATE/WATCHLIST body; if AI is unavailable it
   sends the scenario summary and returns `aiError`. `VETO_ONLY` sends the plain
   scenario summary. Start never inserts a signal or consumes quota.
5. Returns the same view plus `aiDecision`/`aiError` to the dashboard.

The Scenario View card also has **Gửi Telegram** to resend the current snapshot
on demand. Stop only pauses the scanner; it does not close open signals or reset
quota.

### Action View — “Should I enter now?”

The monitor tab starts with an **Action View** card backed by
`GET /api/action-view`. It combines the live setup, the primary reference
scenario and the macro/flow snapshot into one read-only verdict:

| Verdict | Meaning |
|---|---|
| `BUY` / `SELL` | A live setup exists and the HTF/RSI/Delta display filters all pass. Entry, SL, TP1/TP2, R:R and lot size are shown. |
| `WAIT` | A setup exists but at least one filter is blocked (`FILTER_BLOCKED`), or `no_setup` with a valid primary scenario — wait for the trigger. |
| `NO_TRADE` | No valid scenario, or not enough candles (`no_data`). |

- `caution` is `COUNTER_MACRO` when macro/flow opposes the signal or primary
  scenario, `FILTER_BLOCKED` when a display filter blocks the setup, and
  `VOLUME_PROXY` for an actionable signal whose volume is a PAXG or GC=F proxy.
- `volumeQuality` maps `YAHOO_FUTURES_PROXY → FUTURES_PROXY`,
  `BINANCE_PAXG_PROXY → PAXG_PROXY`, `BINANCE_PAXG → PAXG`, `NONE → NONE`,
  otherwise `UNKNOWN`. For PAXG/PAXG proxy the API also returns: “Volume là
  proxy PAXG, không phải volume XAUUSD thật; chỉ nên xem là tương đối.” For
  GC=F it returns: “Volume là COMEX GC=F futures proxy, không phải tick volume
  spot XAU/USD; chỉ nên xem là tương đối.”
- Proximity fields: `distanceToTrigger` (USD), `distanceAtr` (H4 ATR units) and
  `proximity` (`NEAR` ≤ 0.5 ATR, `MID` ≤ 1.5 ATR, `FAR` > 1.5 ATR, `UNKNOWN`
  when price/trigger/ATR is missing). The card shows
  `Cách trigger: $25.46 · 0.85 ATR · MID` with green/amber/rose tones and the
  note “NEAR = có thể canh; MID/FAR = chờ trigger, không đuổi.”
- The **Sniper Signal Stream** empty state reuses Action View + the PRIMARY
  scenario to show what to wait for instead of a dead panel. It states that the
  stream only lists confirmed trade signals and points to Action View / Scenario
  View for reference plans.
- In `DECISION` mode the response also includes the latest cached
  `aiDecision` (action/confidence/selected scenario/reason). The Action Card
  shows it prominently but keeps the deterministic verdict visible; when the AI
  action differs from a `WAIT`/`NO_TRADE` verdict both labels are shown and the
  AI never silently overrides the code verdict.
- The endpoint is **read-only**: no Telegram, no signal insertion, no Sniper
  quota, no AI call (it only reads the last cached decision) and no
  auto-trading. It never blocks a real signal beyond the existing scanner
  filters; it only reports them. The card is labelled “View hành động — không
  phải lệnh tự động; bot không tự vào lệnh.”

### Daily Plan 07:00 (Telegram, read-only)

Once a day at **07:00 server local time**, after the news sync and macro report
update, the scheduler sends a read-only daily plan to Telegram when
`daily_plan_enabled` is true (default):

```text
📅 KẾ HOẠCH NGÀY 2026-11-12 · XAU/USD
Macro: BEARISH · 95% · CONFIRMING
D1 BEARISH · H4 BEARISH · H1 BEARISH · ATR H4 30.0
Tin đỏ USD: CPI 20:30 · NFP 21:30 (tối đa 4 tin)

🎯 PRIMARY — …
🔁 ALTERNATE — …
👀 Watchlist: …

Action: WAIT — chờ trigger của PRIMARY.
Đây là kế hoạch tham khảo, không phải trade signal đã xác nhận.
```

- Uses the `DailyMacroReport` already computed at 07:00 (date, macro bias,
  confidence, high-impact USD events) plus the current live view and scenarios.
- Reuses the same PRIMARY/ALTERNATE/WATCHLIST body as the Start-to-Telegram
  summary, escaped HTML and capped at 3,500 characters.
- **Read-only/advisory**: no quota consumption, no signal insertion, no scanner
  state change, no AI review and no auto-trading.
- Toggle: `daily_plan_enabled` (default true) in **Sniper & Risk Config**.
  `/api/health` exposes `dailyPlanEnabled`. With an empty Telegram token/chat the
  simulator returns `Ok(1001)` and logs that no message was sent.

### Daily View signal (experiment, scalp-only)

The Daily View is the primary live signal source in this phase. A separate
RSI50 Swing view-only stream was added on 2026-11-27 (see below); it does not
replace or modify Daily View:

- **3 slots, DST-aware**: 08:00 VN morning (fixed) + 30 minutes before London open +
  30 minutes before NYSE open. Winter **08:00 / 14:30 / 21:00 VN**; summer
  **08:00 / 13:30 / 20:00 VN** (see `daily_plan.rs`).
- PRIMARY + ALTERNATE from the frozen plan are armed. WATCHLIST/reference-only
  scenarios never signal.
- A closed M15 candle must confirm the trigger. TOUCH scenarios also need the
  close back in the bias direction.
- Entry is the M15 close that confirms the trigger, with fixed levels from that
  close: **SL 15 giá / TP1 30 giá (2R) / TP2 45 giá (3R)**; after TP1 the stop
  moves to TP1. Plan messages and dashboard cards use the same distances
  (`zone_plan.rs`), measured from the trigger. Signals are view-only (zero
  lot/risk). The structural scenario SL/TP remain trigger/invalidation context,
  not the displayed signal levels.
- One active direction at a time. Opposite triggers are logged as blocked
  references, never inserted. If the active signal hits SL/TP, the opposite
  scenario may trigger later in the same slot only on a fresh M15 close.
- If the next slot's PRIMARY+ALTERNATE match the previous plan (same ids and
  direction, trigger within `max(0.25×H4 ATR, 10 points)`), the untriggered plan
  carries; otherwise it expires.
- A triggered signal stays active until SL/TP; no early close at session end or
  on a warning candle.
- Signals go to the **scalp channel only** with citation:
  `Daily View 14:30 26/11/2026 (London brief) · PRIMARY · bearish_breakdown` plus
  slot and trigger-close time. Daily View/Brief and the 07:00 plan stay on the
  primary chat.
- Legacy `SETUP ENGINE` + `SCANNER SCENARIO` signal insertion/Telegram are off;
  the pinbar/volume scanner keeps running as reference only. Flags:
  `daily_plan_signal_enabled=true`,
  `scenario_auto_signal_enabled=false`,
  `scenario_alert_telegram_enabled=false`,
  `legacy_scanner_signal_enabled=false`.

### RSI50 divergence-pullback shadow (research only)

A separate forward-test journal evaluates:

- **H4 RSI divergence only** in the forward variant (H1 fallback is disabled because H1 was negative in the 2022–2026 backtest).
- M15 RSI pullback into **45–55**.
- Rejection at EMA50 H1/H4 or a dynamic support/resistance level.
- HTF D1/H4 not fully opposite and macro not `COUNTER`.
- Entry at M15 close, SL beyond the zone/swing, TP1 2R / TP2 3R, max risk 35 points.
- Expiry: 24 M15 bars to trigger; 48 M15 bars max trade; weekend/stale/news-window gates.

This module is **journal-only**: no Signal, no Telegram, no quota, no Daily View
change. It writes `data/rsi50_shadow.jsonl` + `data/rsi50_shadow_state.json`.
Read-only API: `GET /api/rsi50-shadow`. The dashboard Advanced panel shows active
setup, skip reason, outcomes, win rate, avg R and profit factor. Toggles:
`rsi50_shadow_enabled` (default true) and `rsi50_shadow_h4_only` (default true). The 2022–2026 backtest is marginal
(+0.044R avg at 0.05R cost; CI includes zero; negative at 0.10R), so it remains
**shadow-only**. Do not promote until the forward sample is large enough and
positive after costs. See `docs/RSI50_SHADOW_BACKTEST_2026-11-26.md`.

**2026-11-27 structural-exit research:** replacing the RSI50 48-bar TP1-only exit with
legacy swing structural SL/TP does not improve at 48 bars (+12.40R vs +24.13R baseline).
With structural TP2 and no practical time cap, the journal-only research variant reaches
169 trades, +76.58R, PF 1.71, DD 12.80R, all years positive; OOS 2025–2026 is +32.63R /
PF 1.76, but the no-cap choice was post-hoc and live AI/news/risk gates are not replayed.
The current RSI50 shadow stays unchanged; a separate `RSI50 → Swing Exit` shadow would be
required. See `docs/RSI50_SWING_LEVELS_2026-11-27.md`.

### RSI50 Swing — live view-only signal (2026-11-27)

A second live stream runs alongside Daily View:

- **Entry:** H4 RSI divergence → M15 RSI 45–55 pullback → EMA50/S-R rejection.
- **Exit:** legacy swing structural SL (`trigger candle + nearest M15 S/R + 10`), TP1 2R,
  TP2 nearest opposite S/R or 3R, **no time cap**.
- **Title:** `⚡ RSI50 SWING SIGNAL — XAU/USD BUY/SELL` (separate from Daily View and GOLD SIGNAL).
- **Trace:** ID `SIG-RSI50SWING-...`, dedup `RSI50SWING_...`; dashboard badge `RSI50-SWING`.
- **Parallel safety:** one open RSI50 Swing trade; direction lock blocks it when an active
  Daily View signal is opposite (`rsi50_swing_direction_lock=true`).
- **View-only:** no lot/risk/account %, no auto-trade; scalp Telegram only.
- **Flags:** `rsi50_swing_enabled`, `rsi50_swing_telegram_enabled`,
  `rsi50_swing_direction_lock` (all default true).
- **Outcome semantics:** TP1 is a trailing milestone only (no partial booking, no 2R
  lock); the runner keeps the **original structural SL** until TP2 or the original
  SL is hit. Realized R is booked only when the trade closes, using the actual exit
  fill (`exit_price`): gap-through stops fill at the candle open. A runner stop at
  the original SL after TP1 closes as `StopLossHit` (not a TP1 win).
- The existing RSI50 journal shadow stays unchanged (48-bar TP1-only) for comparison.
- The **Signal Alerts** tab now has a dedicated **RSI50 Swing — Live View** card:
  enabled/Telegram/direction-lock flags, active signal or waiting state with last skip
  reason, summary stats and recent signals. The older RSI50 journal shadow remains in
  Advanced for comparison. `GET /api/rsi50-swing` is read-only.

Backtest basis: `docs/RSI50_SWING_LEVELS_2026-11-27.md`. This is a live pilot; forward
evidence starts with the first live signal.

### Signal Workflow tab (2026-11-27)

The **Signal Alerts** tab now shows an operations-desk workflow above the signal
history table:

- Daily View pipeline: plan → arm PRIMARY/ALTERNATE → M15 trigger → gates → signal →
  scalp Telegram → TP1 → TP2/outcome.
- RSI50 Swing pipeline: H4 divergence → M15 RSI pullback → EMA/S-R rejection → gates →
  structural SL/TP → signal + Telegram → TP1 milestone → runner keeps structural SL → TP2/outcome.
- Legacy/generic signals get a compact setup → signal → Telegram → tracking → outcome flow.
- **Signal Queue** on the left with **Daily / RSI50 Swing / Swing Shadow / Other** filters.
- Click a station to inspect its detail; the active station pulses. A **Signal snapshot**
  shows status, Telegram message, trigger/outcome times and levels.
- **Workflow History** below the stations; clicking a row in the signal history table has a
  **Workflow** button that jumps to the matching signal.
- **Status filters** in the queue: All / Active / TP1 / TP2 / SL-Cancelled.
- **Keyboard navigation**: focus the station rail and use `←/→` or `↑/↓` to move between
  stations; Home/End jumps to the first/last station.
- Exact timestamps for Daily plan/trigger/signal/Telegram/outcome, RSI50
  arm/pullback/trigger/levels/TP1/TP2/SL, and legacy/generic setup/signal/Telegram/outcome
  are persisted in `data/workflow_events.jsonl` and served by
  `GET /api/workflow-events?signal_id=...`. Legacy signals without events fall back to
  inferred timestamps.
- **SSE**: `GET /api/stream/signals` pushes a new signal snapshot as soon as the backend
  signal list changes; the dashboard uses `EventSource` for near-instant node updates.
  A 60s dashboard interval remains only for market/news data, not signal polling.

### Legacy Gold Signal — Swing shadow (structural)

The legacy strict scanner remains in the codebase but is shadow-only by default:

- `legacy_scanner_signal_enabled=false` — no live signal/Telegram.
- `legacy_swing_shadow_enabled=true` (default; runtime-enabled after the 2026-12-25
  review to forward-test the H4/D1-filtered shadow) — writes a **simulated** Signal
  with structural SL/TP, tagged `SWING_`, and no Telegram.
- `legacy_swing_shadow_deterministic=true` (2026-11-30) — bypasses AI DECISION and uses the
  deterministic HTF H4/D1 filters + analyzer levels (`htf_h4_d1` profile).
- `legacy_swing_shadow_rsi_regime_50=false` — optional M15 RSI regime-50 gate; when true it
  matches `htf_h4_d1_rsi_regime_50`.
- `legacy_swing_shadow_deterministic=false` restores the previous AI DECISION shadow.
- `legacy_swing_live_enabled=true` (2026-11-30) — emits **live view-only** `GOLD SIGNAL — SWING VIEW`
  to the scalp channel, with ID `SIG-SWINGLIVE-...`; structural levels and no lot/risk. The
  shadow record still exists for comparison but live takes precedence for the same candidate.
  Direction lock blocks an opposite active Daily/RSI50 Swing/Swing Live signal.
- It is intentionally separate from Daily Zone: separate IDs, stats, API and dashboard card.
- `GET /api/swing-shadow` returns closed/open records, separate stats and `mode`
  (`HTF_H4_D1`, `HTF_H4_D1_RSI50`, or `AI_DECISION`).
- The Swing Shadow card shows the active record with **TP1 +2R booked / runner open**,
  current price and remaining distance to TP2; status updates are pushed via the signal
  SSE stream and the 60s shadow refresh. TP1 is **not** treated as a full close while
  the runner is still open.
- Backtest 2026-11-30 (cost 0.5): `htf_h4_d1` 251 trades, +130.6R, PF 1.85, DD 10.72R,
  5/5 windows, OOS +42.2R/PF 2.47; `htf_h4_d1_rsi_regime_50` 120 trades, +80.3R,
  PF 2.18, 4/5 windows. See `docs/SWING_STRICT_VARIANTS_2026-11-30.md`.
- Only after a positive forward shadow should `legacy_scanner_signal_enabled` be enabled
  for live scalp alerts, with a `GOLD SIGNAL — SWING VIEW` title and a shared direction lock
  against Daily Zone.

### News calendar refresh (07:00 / 13:00 / 20:00 VN)

The **News & Webhook → News Cron** tab renders the ForexFactory USD calendar
directly: next High-Impact event with countdown, upcoming events, and a
**Đã qua** tab for recent past events. It shows `Cập nhật lúc ...` from the
backend `updatedAt`, and the **Refresh** button calls
`POST /api/news/refresh` to sync this week + next week (next week is merged from
Friday evening when ForexFactory publishes it). If the source has no upcoming
events, the tab says so instead of looking frozen. Calendar requests use a
browser User-Agent and retry HTTP 429 up to 3 times; the 07/13/20 VN worker
keeps the old calendar on source failure.

The ForexFactory calendar refreshes at **07:00, 13:00 and 20:00 Vietnam time**.
07:00 is the daily scheduler (calendar + macro report + daily plan). 13:00 and
20:00 use `merge_event_details`, so forecast/previous/actual values already
collected are not wiped. `/api/news-calendar` also returns `effectiveBias` and
`ema50`, resolved with the same EMA50 rule as the signal engine when
`macro_bias=AUTO`, so the dashboard shows BULLISH/BEARISH instead of a permanent
`AUTO → NEUTRAL` fallback.

### News Impact Telegram alert (High-USD red news)

After a **High-Impact USD** event the bot sends an advisory alert to the scalp
channel only (the primary chat stays for Daily View/Brief):

- ~+15m: initial VÀNG / USD-DXY reaction with BULLISH/BEARISH/NEUTRAL labels.
- ~+60m: an update only if the measured direction changed; if the initial send
  was missed, the +60m final is sent instead.
- Dedup keys persist in `bot_state.json`; events older than 6 hours are not
  replayed after a restart.
- No Entry/SL/TP, no BUY/SELL instruction, no signal/quota/kill-switch effect.
- Toggle: `news_impact_alert_enabled` (default true) and
  `news_impact_alert_to_scalp` (default true) in **Sniper Config**;
  requires `news_reaction_enabled`.

### Weekend mode (Saturday/Sunday, Vietnam time)

Gold is closed on Saturday/Sunday, so the bot applies a hard weekend gate
independent of `session_filter_enabled`:

- **No trade signals** and no entry/action alerts: the scanner, action-trigger
  worker, divergence alerts and session briefings all skip weekends.
- `/start` still enables the scanner but sends only a short “market closed”
  message; `/view` and `/start-entry` reply that the market is closed. The API
  `POST /api/ai/entry-check` returns HTTP 503 with the same reason.
- At **07:00 Sat/Sun**, the scheduler sends a **weekend brief** instead of the
  daily plan: next week's High-Impact USD events, macro/flow, D1/H4/H1 context,
  RSI, key support/resistance and a weekly bias assessment. It contains **no
  entry/SL/TP** and is not a trade signal.
- Toggle: `weekend_brief_enabled` (default true). `/api/health` exposes
  `marketOpen=false` and `weekendBriefEnabled` on weekends.
- The weekend news sync uses ForexFactory `ff_calendar_nextweek.json` and
  updates the news filter for the coming week.

### Action Trigger alerts (Phase C7)

The PRIMARY reference scenario now carries a structured trigger
(`trigger_price`, `trigger_direction`, `trigger_timeframe`) and a read-only
worker checks the latest closed M15 candle every 30 seconds:

- `ABOVE` fires when the candle close is above the trigger price, `BELOW` when
  the close is below it, and `TOUCH` when the candle's wick range includes the
  level.
- Trigger levels match Scenario View: breakout/breakdown use the buffered entry
  level, while bounce/rejection use the nearest support/resistance.
- Only a `valid` PRIMARY scenario with a trigger price is eligible. Fallback or
  unavailable feeds are ignored, and a candle older than
  `max_candle_age_secs` after its close time is skipped.
- Dedup key: `{scenario_id}:{direction}:{trigger_price}`. The cooldown is
  `action_trigger_cooldown_minutes` (default 30, range 5–1440). State is kept in
  memory only (max 50 entries).
- Config toggles: `action_trigger_alert_enabled` (default true) and
  `action_trigger_cooldown_minutes` (default 30). `/api/health` exposes
  `actionTriggerAlertEnabled`, and `/api/action-view` exposes
  `triggerAlertEnabled` for the Action View card.
- The Telegram message states clearly that it is a **scenario trigger alert,
  not a confirmed trade signal**. It never inserts a signal, consumes Sniper
  quota, persists trade state, calls AI review or auto-trades.

### Telegram bot commands

The API runs a long-poll command worker. Commands are accepted only from the
admin chat:

```bash
# rust-backend/.env
TELEGRAM_ADMIN_CHAT_ID="-1001234567890"
```

If `TELEGRAM_ADMIN_CHAT_ID` is empty, a numeric `TELEGRAM_CHAT_ID` is used as the
fallback. When neither is available, the bot replies with the sender's chat ID
and the env line to add; it does not execute the command.

| Command | Behaviour |
|---|---|
| `/start` | Enable the scanner, send the scenario summary, then reply. Does **not** consume quota or insert a signal. |
| `/stop` | Pause the scanner. Open signals and quota are untouched. |
| `/view` | Re-send the current live view + scenario summary. |
| `/start-entry` | Manual AI entry check: AI action + reference plan. Admin-only, 30s cooldown, **no** signal/quota/auto-trade. |
| `/status` | Compact status: scanner, data/volume source, feed age, macro, quota, divergence, AI review. |
| `/help` | List commands. |

Commands support a `@botname` suffix (for example `/status@MyGoldBot`), are
rate-limited to one per 2 seconds per chat (except `/start-entry`, which is one
per 30 seconds), and unknown commands return `/help`.
The worker drains old pending updates on startup and advances the update offset
for every update so commands are not replayed.

### Entry execution (dashboard config)

| `entry_mode` | Behaviour |
|---|---|
| `MARKET` | Uses the live price if `|live − last close| ≤ max_entry_drift_points` (default 2.5 USD). If drift is larger, it does **not** chase: it waits at the candle close with a limit entry. If live price already crossed the SL, the signal is cancelled. |
| `LIMIT_RETEST` | Places a limit order at the detected support/resistance retest price. |
| `BREAKOUT` | Places a stop entry 0.5 USD beyond the signal candle high (buy) or low (sell). |

`broker_price_offset` (USD, −100…100) is added to candles, live price and signal
levels so the dashboard matches the broker feed; with `use_auto_spot_basis`, the
PAXG→spot basis is layered on top automatically. A closed candle older than
`max_candle_age_secs` (30–900s, default 120s) is rejected. When both market feeds
fail, the engine labels data `FALLBACK_SEED`, shows it for the UI, and **never**
analyses or tracks it. Simulated setups are stored with `is_simulated=true` and
never consume real quota or appear in stats/outcome alerts.

### Daily quota (dashboard config)

| `daily_quota_enabled` | Behaviour |
|---|---|
| `false` (**default**) | No daily cap. Every setup that passes AI Decision + hard risk + session/news + per-candle dedup is sent; multiple signals/day are possible. |
| `true` | Caps **real** signals at `max_signals_per_day` (1–5, default 1) per Vietnam trading day (`UTC+7`). Dedup still applies. |

`max_signals_per_day` is kept for backward compatibility and only has effect when
the toggle is on. Simulated signals never count toward the optional quota, and
`/api/health` / `/api/signals` expose `dailyQuotaEnabled` plus
`dailyQuotaReached` (always `false` when disabled).

### Session pre-alerts (dashboard config)

When `session_alerts_enabled` is true, the engine sends a Telegram briefing
**30 minutes after the Daily View slot** (so Daily View always arrives first).
`session_alert_lead_minutes` (15–120, default 60) remains the Daily View lead;
the brief uses `lead - 30` minutes and is therefore 30 minutes closer to the open.
Session clocks use `Europe/London` (08:00 local) and `America/New_York` (09:30
local, aligned with the Daily Plan), so DST is handled automatically. Alerts are
skipped on weekends, and the dedup key is persisted in `data/bot_state.json` so
restarting the API does not resend a briefing.

## Architecture

```text
GitHub push main
   │
   ▼
ci.yml (self-hosted)  →  build-push.yml (GHCR)  →  deploy.yml (self-hosted)
   │                         │                          │
   └─ cargo test             └─ api + web images        └─ docker compose pull/up
      npm lint/build                                       on xauusd-bot server
                                                               │
                                            ┌──────────────────┴──────────────────┐
                                            ▼                                     ▼
                                  xauusd-api (Rust Axum)                 xauusd-web (Nginx)
                                  scanner + Telegram + state             static dashboard + /api proxy
```

- `docker-compose.yml` — api + web, healthchecks, log rotation, memory limits.
- `docker-compose.ghcr.yml` — pull-only production overlay.
- `docker-compose.build.yml` — local build overlay.
- `docker-compose.observability.yml` — optional Dozzle log UI.

### Source layout (standardized)

```text
rust-backend/src/
  main.rs                 # thin bootstrap only
  worker.rs               # 60s scanner, 15m HTF, 07:00 cron, session alerts
  api/
    mod.rs                # AppState + router + shared filter helpers
    health.rs  signals.rs  market.rs  config.rs
    webhooks.rs  ai.rs  news.rs  telegram.rs  simulation.rs
  analyzer.rs  models.rs  storage.rs  market_feed.rs
  news_filter.rs  scheduler.rs  telegram.rs  risk_manager.rs
  telegram_commands.rs  market_context.rs  rsi.rs  volume_delta.rs  signal_review.rs
  tracker.rs  session_alerts.rs

src/app/
  layout.tsx  page.tsx  globals.css   # single Next.js App Router runtime
src/components/                       # dashboard client components
src/lib/api.ts                        # typed API client
server.ts                             # legacy Express fallback only
```

The dashboard is **Next.js App Router only**; the old Vite entrypoints were
removed. Production builds a static `out/` bundle (`npm run build:static`) and
nginx serves it while proxying `/api` to the Rust engine.

See **[DEPLOYMENT.md](DEPLOYMENT.md)** for the full server/runner/GHCR runbook.

## Run locally (no API keys)

```bash
npm install
npm run dev
# dashboard: http://localhost:3000

cd rust-backend
cp .env.example .env      # add Telegram token/chat id if you want alerts
cargo run --release       # API on :8090
```

Verify:

```bash
cd rust-backend && cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
cd .. && npm run lint && npm run build && npm run build:static
```

## Docker (local)

```bash
cp rust-backend/.env.example rust-backend/.env   # fill Telegram credentials
docker compose -f docker-compose.yml -f docker-compose.build.yml up -d --build
docker compose ps
curl -s http://127.0.0.1:3000/api/health
```

The API container runs as UID/GID `1000:1000` by default so it can write
`./data/bot_state.json`. Override with `HOST_UID`/`HOST_GID` if needed.

## Production

```bash
TAG=main docker compose -f docker-compose.yml -f docker-compose.ghcr.yml pull
TAG=main docker compose -f docker-compose.yml -f docker-compose.ghcr.yml up -d
```

The deploy workflow does this automatically with `TAG=<commit-sha>`, preserving
`rust-backend/.env` and `data/`. Rollback:

```bash
TAG=<old-sha> docker compose -f docker-compose.yml -f docker-compose.ghcr.yml up -d
```

## Key API endpoints

| Method | Endpoint | Purpose |
|---|---|---|
| `GET` | `/api/health` | Health, live price, feed/volume source, spot basis/price source, optional daily quota state, kill switch, `aiReviewMode` |
| `GET` | `/api/candles` | Live + last closed price, S/R zones, EMA50/200, trend, `dataSource`, `volumeSource`, `spotPrice`, `spotBasis`, `priceSource` |
| `GET` | `/api/context` | Read-only D1/H4/H1 context + `rsi_m15`/`rsi_h1`/`rsi_h4` (204 until HTF ready) |
| `GET` | `/api/signals` | Signal history + performance stats |
| `GET` | `/api/stats` | Win rate, avg R, net R, profit factor (real signals only) |
| `GET/POST` | `/api/config` | Read/update bot config (secrets redacted; blank keeps current) |
| `POST` | `/api/calculate-lot` | Lot size calculator; returns snake_case + camelCase fields |
| `GET` | `/api/news-calendar` | ForexFactory events + kill switch + `effectiveBias`/`ema50` |
| `GET` | `/api/news-impact` | Advisory gold + DXY reaction records and summary |
| `GET` | `/api/news-impact/preview?limit=5` | Read-only Telegram previews for latest High-USD events |
| `GET` | `/api/daily-signal/preview` | Read-only Daily View trigger status + hypothetical scalp message |
| `GET` | `/api/rsi50-shadow` | Read-only RSI50 divergence-pullback shadow journal/summary |
| `GET` | `/api/rsi50-swing` | Read-only RSI50 Swing live view-only status/journal |
| `GET` | `/api/swing-shadow` | Legacy strict scanner structural/swing shadow records |
| `GET` | `/api/workflow-events?signal_id=...` | Exact workflow timestamps for one signal |
| `GET` | `/api/stream/signals` | SSE stream of the signal snapshot for realtime workflow updates |
| `POST` | `/api/simulate-setup` | Simulated signal (never consumes live quota) |
| `POST` | `/api/ai/review-signal` | Manual AI Risk Officer review (no Telegram, no quota) |
| `POST` | `/api/ai/entry-check` | Manual AI decision + reference entry plan (no Telegram, no signal, no quota) |
| `GET` | `/api/scenarios` | Four ranked reference scenarios (`PRIMARY`/`ALTERNATE`/`WATCHLIST`); no quota |
| `GET` | `/api/live-view` | Read-only setup preview (Entry/SL/TP/R:R) or `no_setup`; no quota |
| `GET` | `/api/action-view` | Read-only BUY/SELL/WAIT/NO_TRADE verdict + PRIMARY proximity + latest `aiDecision`; no quota |
| `POST` | `/api/scanner/start` | Enable scanner + DECISION AI brief / VETO_ONLY scenario summary (no signal/quota) |
| `POST` | `/api/scanner/stop` | Pause scanner (does not close open signals or reset quota) |
| `POST` | `/api/scenarios/telegram` | Re-send the reference scenario snapshot (no quota) |
| `POST` | `/api/telegram/test` | Telegram connection test |
| `POST` | `/api/telegram/send-signal` | Send one existing signal to Telegram |
| `POST` | `/api/webhook/tradingview` | TradingView alert (optional passphrase) |

## Security notes

- `GET /api/config` and the `POST /api/config` response **redact** the Telegram
  bot token and webhook passphrase. They are never returned by the API.
- Leaving the Telegram token or webhook passphrase blank in the dashboard keeps
  the currently stored secret; enter a new value only when you want to rotate it.
- Set a long, random, non-empty `webhook_passphrase`; TradingView alerts must
  include the same `passphrase` field. Empty means the webhook check is disabled.
- Rotate the `@BotFather` token immediately if it was ever exposed (logs, chat,
  screenshot, public repo), then update it in the dashboard **and**
  `rust-backend/.env`.
- The dashboard is **Tailscale-only** by default; Tailscale remains the
  perimeter. For remote machines outside the tailnet, enable **Tailscale
  Funnel** (`tailscale funnel --bg 3000`) and keep Basic auth on: set
  `DASHBOARD_USER` and `DASHBOARD_PASSWORD` in the compose `.env` and restart
  `web`. Funnel is public, so use a long password and a non-empty
  `WEBHOOK_PASSPHRASE`. Health and TradingView webhook paths stay exempt
  (webhooks use the passphrase). The web UI ships an opaque `AuthShield` that
  covers the dashboard until `/api/health` succeeds; dashboard/API responses
  use `Cache-Control: no-store`, and 401 responses send
  `Clear-Site-Data: "cache"` so stale cached HTML cannot remain visible behind
  the browser login dialog.
- CI runs only on `push`/manual dispatch. Do not run fork/PR code on the
  self-hosted runner: it has Docker access and can read the deploy directory.
- The persistent state file is written with `0600` permissions on Unix, and
  backups use `umask 077` + `chmod 600`.
- Deploy workflow never overwrites `.env` or `data/`.

## Backup

```bash
bash scripts/backup-state.sh          # keeps the newest 14 state snapshots
systemctl --user enable --now xauusd-backup.timer
```

## License

Proprietary — all rights reserved. See [LICENSE](LICENSE).


## Trigger Journal (analysis)

See [`TRIGGER_JOURNAL_SPEC.md`](TRIGGER_JOURNAL_SPEC.md) for the append-only
`data/trigger_journal.jsonl` schema, outcome rules and the pre-registered
decision rule. Read-only endpoints: `GET /api/trigger-journal` and
`GET /api/trigger-journal/summary`. Report CLI:
`cargo run --bin trigger_report -- --path data/trigger_journal.jsonl`.
