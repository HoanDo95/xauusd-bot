#!/usr/bin/env node
/**
 * Read-only Exness Trading API exporter.
 *
 * Replaces the MT5 terminal + MetaTrader5 Python exporter as the data source
 * for the XAUUSD bot, while writing the exact same JSON feed contract:
 *   - <out>/xauusd_bars.json : M15/H1/H4/D1 closed bars (500 each) + tick
 *   - <out>/xauusd_m1.json   : M1 closed bars (1000)
 *
 * Uses only read-only Trading API scope:
 *   - Signed REST: GET /v1/configuration/accounts/{id}/... and
 *                  GET /v1/market-data/accounts/{id}/candles
 *   - Signed WebSocket: /v1/server-events/accounts/{id}/ws/ticks
 *
 * Credentials are loaded from ~/.exness/api.env (outside the repo); secrets are
 * never logged. No trading/order endpoints are called.
 *
 * Options:
 *   --once                 fetch candles (+ a short tick sample), write files, exit
 *   --env=<path>           credentials env file
 *   --out-dir=<path>       output directory (default C:\mt5-jason\MQL5\Files or EXNESS_API_OUT_DIR)
 */
import { createHash, createPrivateKey, createPublicKey, sign } from 'node:crypto';
import { existsSync, mkdirSync, readFileSync, renameSync, unlinkSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import WebSocket from 'ws';

const USER_AGENT = 'xauusd-exness-api-exporter/1.0 (read-only)';
const EMPTY_BODY_HASH = '47DEQpj8HBSa-_TImW-5JCeuQeRkm5NMpJWZG3hSuFU';
const DEFAULT_ENV_FILE = path.join(os.homedir(), '.exness', 'api.env');
const DEFAULT_OUT_DIR = process.env.EXNESS_API_OUT_DIR || 'C:\\mt5-jason\\MQL5\\Files';
const REFRESH_SECS = Math.max(5, Number(process.env.EXNESS_API_REFRESH_SECS || 10));
const M1_EVERY_SECS = Math.max(30, Number(process.env.EXNESS_API_M1_EVERY_SECS || 60));
const CANDLE_MIN_INTERVAL_MS = 650; // API limit: 2 getCandleHistory requests / second
const MAX_TICK_AGE_MS = 60_000;

const TFS = [
  { tf: 'M15', secs: 15 * 60, want: 500 },
  { tf: 'H1', secs: 60 * 60, want: 500 },
  { tf: 'H4', secs: 4 * 60 * 60, want: 500 },
  { tf: 'D1', secs: 24 * 60 * 60, want: 500 },
];
const M1_TF = { tf: 'M1', secs: 60, want: 1000 };

const args = new Set(process.argv.slice(2));
const envArg = process.argv.find((a) => a.startsWith('--env='));
const outDirArg = process.argv.find((a) => a.startsWith('--out-dir='));
const onceMode = args.has('--once');

function stamp() {
  return new Date().toISOString().replace(/\.\d{3}Z$/, 'Z');
}

function log(message) {
  console.log(`${stamp()} ${message}`);
}

function safeError(error) {
  const message = error?.message || String(error);
  return message.length > 500 ? `${message.slice(0, 500)}...` : message;
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, Math.max(0, ms)));

function formatUtc(sec) {
  const d = new Date(sec * 1000);
  const pad = (n) => String(n).padStart(2, '0');
  return `${d.getUTCFullYear()}.${pad(d.getUTCMonth() + 1)}.${pad(d.getUTCDate())} ${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())}:${pad(d.getUTCSeconds())}`;
}

function iso(sec) {
  return new Date(sec * 1000).toISOString();
}

// ---------------------------------------------------------------------------
// Credentials & signing
// ---------------------------------------------------------------------------

function parseEnvFile(file) {
  const text = readFileSync(file, 'utf8').replace(/^\uFEFF/, '');
  const lines = text.split(/\r?\n/);
  const env = {};
  let i = 0;
  while (i < lines.length) {
    const line = lines[i].trim();
    i += 1;
    if (!line || line.startsWith('#')) continue;
    const eq = line.indexOf('=');
    if (eq < 0) continue;
    const key = line.slice(0, eq).trim();
    let value = line.slice(eq + 1).trim();
    if (
      (value.startsWith('"') && value.endsWith('"')) ||
      (value.startsWith("'") && value.endsWith("'"))
    ) {
      value = value.slice(1, -1);
    }
    if (value.startsWith('-----BEGIN') && !value.includes('-----END')) {
      while (i < lines.length && !value.includes('-----END')) {
        value += `\n${lines[i].trim()}`;
        i += 1;
      }
    }
    env[key] = value;
  }
  return env;
}

function loadSigningKey(text) {
  const input = String(text ?? '').trim();
  let key;
  if (input.startsWith('-----BEGIN PRIVATE KEY-----')) {
    key = createPrivateKey(input);
  } else {
    if (!/^[0-9a-fA-F]{128}$/.test(input)) {
      throw new Error('EXN_PRIVATE_KEY must be 128 hex chars or an unencrypted PKCS#8 PEM key');
    }
    const raw = Buffer.from(input, 'hex');
    key = createPrivateKey({
      key: Buffer.concat([
        Buffer.from('302e020100300506032b657004220420', 'hex'),
        raw.subarray(0, 32),
      ]),
      format: 'der',
      type: 'pkcs8',
    });
    const publicJwk = createPublicKey(key).export({ format: 'jwk' });
    if (!Buffer.from(publicJwk.x ?? '', 'base64url').equals(raw.subarray(32))) {
      throw new Error('Private key public half does not match its seed');
    }
  }
  if (key.asymmetricKeyType !== 'ed25519') {
    throw new Error('Expected an Ed25519 private key');
  }
  return key;
}

function loadCredentials() {
  const envFile = envArg ? envArg.slice('--env='.length) : process.env.EXNESS_API_ENV_FILE || DEFAULT_ENV_FILE;
  if (!existsSync(envFile)) throw new Error(`Credentials file not found: ${envFile}`);
  const env = parseEnvFile(envFile);
  const apiKey = (env.EXN_API_KEY || '').trim();
  const accountId = (env.EXN_ACCOUNT_ID || '').trim();
  let discoveryRaw = (env.EXN_DISCOVERY_BASE_URL || '').trim();
  if (discoveryRaw && !/^[a-z][a-z0-9+.-]*:\/\//i.test(discoveryRaw)) {
    discoveryRaw = `https://${discoveryRaw}`;
  }
  let privateKeyText = (env.EXN_PRIVATE_KEY || '').trim();
  if (!privateKeyText && env.EXN_PRIVATE_KEY_FILE) {
    const keyFile = env.EXN_PRIVATE_KEY_FILE.trim();
    if (!existsSync(keyFile)) throw new Error(`EXN_PRIVATE_KEY_FILE not found: ${keyFile}`);
    privateKeyText = readFileSync(keyFile, 'utf8').trim();
  }
  if (!apiKey) throw new Error('EXN_API_KEY is missing');
  if (!/^[1-9][0-9]*$/.test(accountId) || BigInt(accountId) > 18446744073709551615n) {
    throw new Error('EXN_ACCOUNT_ID must be a positive uint64 decimal string');
  }
  if (!privateKeyText) throw new Error('EXN_PRIVATE_KEY (or EXN_PRIVATE_KEY_FILE) is missing');
  let url;
  try {
    url = new URL(discoveryRaw);
  } catch {
    throw new Error('EXN_DISCOVERY_BASE_URL is not a valid URL');
  }
  if (
    url.protocol !== 'https:' ||
    url.username ||
    url.password ||
    url.pathname !== '/' ||
    url.search ||
    url.hash
  ) {
    throw new Error('EXN_DISCOVERY_BASE_URL must be an HTTPS origin without credentials/path/query');
  }
  return {
    envFile,
    apiKey,
    accountId,
    discoveryOrigin: url.origin,
    privateKey: loadSigningKey(privateKeyText),
    symbol: (env.EXN_INSTRUMENT || process.env.EXNESS_API_SYMBOL || 'XAUUSD').trim(),
  };
}

function buildSignedHeaders({
  apiKey,
  privateKey,
  method,
  pathWithQuery,
  body = Buffer.alloc(0),
  idempotencyKey = '',
  timestamp = Date.now(),
}) {
  const bodyBuf = Buffer.isBuffer(body) ? body : Buffer.from(body ?? '', 'utf8');
  const bodyHash = createHash('sha256').update(bodyBuf).digest('base64url');
  const payload = Buffer.from(
    JSON.stringify({
      api_key: apiKey,
      idempotency_key: idempotencyKey,
      timestamp,
      sign_version: 1,
      method: method.toUpperCase(),
      path: pathWithQuery,
      body_hash: bodyHash,
    }),
    'utf8'
  );
  return {
    'EXN-API-KEY': apiKey,
    'EXN-IDEMPOTENCY-KEY': idempotencyKey,
    'EXN-TIMESTAMP': String(timestamp),
    'EXN-SIGN-VERSION': '1',
    'EXN-DATA': payload.toString('base64url'),
    'EXN-SIGN': sign(null, payload, privateKey).toString('base64url'),
  };
}

class ApiError extends Error {
  constructor(message, status, retryAfterMs = 0) {
    super(message);
    this.status = status;
    this.retryAfterMs = retryAfterMs;
  }
}

async function requestJson(creds, host, pathWithQuery, timeoutMs = 20000) {
  if (host !== creds.discoveryOrigin && host !== creds.accessPoint) {
    throw new Error('Refusing to send signed headers to an unexpected host');
  }
  const headers = buildSignedHeaders({
    apiKey: creds.apiKey,
    privateKey: creds.privateKey,
    method: 'GET',
    pathWithQuery,
    body: Buffer.alloc(0),
    idempotencyKey: '',
  });
  let response;
  try {
    response = await fetch(host + pathWithQuery, {
      method: 'GET',
      headers: { ...headers, 'User-Agent': USER_AGENT },
      redirect: 'error',
      signal: AbortSignal.timeout(timeoutMs),
    });
  } catch (error) {
    const cause = error?.cause?.code || error?.cause?.message || error?.message || 'fetch failed';
    throw new ApiError(`Network error: ${String(cause).slice(0, 200)}`, 0);
  }
  const text = await response.text();
  if (!response.ok) {
    let detail = '';
    try {
      const json = JSON.parse(text);
      detail = json.error_message || json.message || json.code || '';
      if (json.description) detail = `${detail} ${json.description}`.trim();
    } catch {
      detail = text.replace(/\s+/g, ' ').trim().slice(0, 200);
    }
    const retryAfterRaw = response.headers.get('retry-after');
    let retryAfterMs = 0;
    if (retryAfterRaw) {
      const secs = Number(retryAfterRaw);
      if (Number.isFinite(secs) && secs > 0) retryAfterMs = Math.min(60_000, secs * 1000);
    }
    throw new ApiError(`HTTP ${response.status}${detail ? ` ${detail}` : ''}`, response.status, retryAfterMs);
  }
  try {
    return text ? JSON.parse(text) : null;
  } catch {
    throw new ApiError('Invalid JSON response', response.status);
  }
}

// ---------------------------------------------------------------------------
// Access Point discovery (cached)
// ---------------------------------------------------------------------------

function cacheFilePath(creds) {
  const dir = process.env.EXNESS_API_CACHE_DIR || path.join(os.homedir(), '.exness');
  return path.join(dir, `access_point_${creds.accountId}.json`);
}

async function resolveAccessPoint(creds, { force = false } = {}) {
  const url = new URL(creds.discoveryOrigin);
  const cacheFile = cacheFilePath(creds);
  if (!force && existsSync(cacheFile)) {
    try {
      const cached = JSON.parse(readFileSync(cacheFile, 'utf8'));
      if (cached?.account_id === creds.accountId && typeof cached?.access_point === 'string') {
        const ap = new URL(cached.access_point);
        if (ap.protocol === 'https:' && !ap.username && !ap.password && ap.pathname === '/') {
          return ap.origin;
        }
      }
    } catch {
      // ignore corrupt cache and rediscover
    }
  }
  const discovery = await requestJson(
    creds,
    url.origin,
    `/v1/trading/access-point?account_id=${creds.accountId}`,
    15000
  );
  const apRaw = discovery?.access_point;
  if (typeof apRaw !== 'string' || !apRaw) throw new Error('Discovery response missing access_point');
  const ap = new URL(apRaw);
  if (ap.protocol !== 'https:' || ap.username || ap.password || ap.pathname !== '/') {
    throw new Error('Discovery returned unexpected access_point shape');
  }
  try {
    mkdirSync(path.dirname(cacheFile), { recursive: true });
    writeFileSync(
      cacheFile,
      JSON.stringify({ access_point: ap.origin, account_id: creds.accountId, saved_at: new Date().toISOString() }, null, 2) + '\n'
    );
  } catch (error) {
    log(`WARN could not write access point cache: ${safeError(error)}`);
  }
  return ap.origin;
}

// ---------------------------------------------------------------------------
// Candles
// ---------------------------------------------------------------------------

let lastCandleRequestAt = 0;

async function throttleCandleRequest() {
  const waitMs = CANDLE_MIN_INTERVAL_MS - (Date.now() - lastCandleRequestAt);
  if (waitMs > 0) await sleep(waitMs);
  lastCandleRequestAt = Date.now();
}

function normalizeCandle(c) {
  const t = Math.floor(Date.parse(c?.time) / 1000);
  const open = Number(c?.open);
  const high = Number(c?.high);
  const low = Number(c?.low);
  const close = Number(c?.close);
  const volume = Number(c?.volume ?? 0);
  if (
    !Number.isFinite(t) ||
    t <= 0 ||
    !Number.isFinite(open) ||
    !Number.isFinite(high) ||
    !Number.isFinite(low) ||
    !Number.isFinite(close) ||
    open <= 0 ||
    high <= 0 ||
    low <= 0 ||
    close <= 0 ||
    high < low
  ) {
    return null;
  }
  const round3 = (x) => Math.round(x * 1000) / 1000;
  return {
    t,
    o: round3(open),
    h: round3(high),
    l: round3(low),
    c: round3(close),
    v: Number.isFinite(volume) && volume >= 0 ? Math.round(volume) : 0,
  };
}

async function fetchClosedBars(creds, tfConfig) {
  const { tf, secs, want } = tfConfig;
  const nowSec = Math.floor(Date.now() / 1000);
  const currentBarOpen = Math.floor(nowSec / secs) * secs;
  // count is bidirectional: negative = candles ending at `from` (inclusive).
  // Point `from` at the latest closed bar's open and ask for exactly `want`
  // bars backwards. No in-progress bar is included; abs(count) <= API max 1000.
  const lastClosedOpen = currentBarOpen - secs;
  const query = [
    `instrument=${encodeURIComponent(creds.symbol)}`,
    'price_type=bid',
    `timeframe=${encodeURIComponent(tf)}`,
    `from=${encodeURIComponent(iso(lastClosedOpen))}`,
    `count=${-Math.min(want, 1000)}`,
  ].join('&');
  const apiPath = `/v1/market-data/accounts/${creds.accountId}/candles?${query}`;

  let lastError = null;
  for (let attempt = 0; attempt < 3; attempt += 1) {
    try {
      await throttleCandleRequest();
      const json = await requestJson(creds, creds.accessPoint, apiPath, 20000);
      const raw = Array.isArray(json?.candles) ? json.candles : [];
      const byTime = new Map();
      for (const item of raw) {
        const bar = normalizeCandle(item);
        if (bar) byTime.set(bar.t, bar);
      }
      const sorted = [...byTime.values()].sort((a, b) => a.t - b.t);
      // Timestamps are UTC seconds; a bar is closed when open + timeframe <= now.
      const closed = sorted.filter((bar) => bar.t + secs <= nowSec);
      const bars = closed.slice(-want);
      if (bars.length === 0) throw new ApiError(`No closed ${tf} bars returned`, 0);
      if (bars.length < want) {
        log(`WARN ${tf}: only ${bars.length}/${want} closed bars returned`);
      }
      return bars;
    } catch (error) {
      lastError = error;
      if (error instanceof ApiError && error.status === 403) {
        // Access point may have rotated; try rediscovery once on the next attempt.
        try {
          const fresh = await resolveAccessPoint(creds, { force: true });
          if (fresh !== creds.accessPoint) {
            creds.accessPoint = fresh;
            log('Access Point refreshed after HTTP 403.');
          }
        } catch {
          // ignore, surface original error below after retries
        }
      }
      const retryable =
        error instanceof ApiError &&
        (error.status === 0 || error.status === 429 || error.status >= 500 || error.status === 403);
      if (!retryable || attempt === 2) break;
      const backoffMs = error.retryAfterMs || (error.status === 429 ? 1200 : 800 * (attempt + 1));
      log(`WARN ${tf} attempt ${attempt + 1} failed (${safeError(error)}); retrying in ${backoffMs}ms`);
      await sleep(backoffMs);
    }
  }
  throw lastError || new Error(`Failed to fetch ${tf} candles`);
}

// ---------------------------------------------------------------------------
// Feed building / writing
// ---------------------------------------------------------------------------

function writeJsonAtomic(filePath, payload) {
  mkdirSync(path.dirname(filePath), { recursive: true });
  const tmp = `${filePath}.${process.pid}.tmp`;
  try {
    writeFileSync(tmp, JSON.stringify(payload), 'utf8');
    renameSync(tmp, filePath);
  } catch (error) {
    try {
      if (existsSync(tmp)) unlinkSync(tmp);
    } catch {
      // ignore cleanup error
    }
    throw error;
  }
}

// ---------------------------------------------------------------------------
// Main exporter state machine
// ---------------------------------------------------------------------------

class Exporter {
  constructor(creds) {
    this.creds = creds;
    this.outDir = outDirArg
      ? outDirArg.slice('--out-dir='.length)
      : process.env.EXNESS_API_OUT_DIR || DEFAULT_OUT_DIR;
    this.bars = new Map(); // tf -> ExnessBar[]
    this.m1Bars = null;
    this.tick = null;
    this.lastTickReceivedAt = 0;
    this.lastM1FetchAt = 0;
    this.lastCandleSuccessAt = 0;
    this.ws = null;
    this.stopping = false;
    this.writeTimer = null;
    this.writeInFlight = false;
    this.writePending = false;
  }

  feedPayload(nowSec) {
    const timeframes = {};
    for (const { tf } of TFS) {
      if (this.bars.has(tf)) timeframes[tf] = this.bars.get(tf);
    }
    const tick =
      this.tick && Date.now() - this.lastTickReceivedAt <= MAX_TICK_AGE_MS
        ? { bid: this.tick.bid, ask: this.tick.ask, time: this.tick.time }
        : this.tick
          ? { bid: this.tick.bid, ask: this.tick.ask, time: this.tick.time }
          : undefined;
    return {
      symbol: this.creds.symbol,
      server: 'Exness-API',
      updated_at: formatUtc(nowSec),
      ...(tick ? { tick } : {}),
      timeframes,
    };
  }

  writeFeedNow() {
    if (this.writeInFlight) {
      this.writePending = true;
      return;
    }
    const hasAnyBars = TFS.some(({ tf }) => this.bars.has(tf));
    if (!hasAnyBars) return;
    this.writeInFlight = true;
    try {
      const nowSec = Math.floor(Date.now() / 1000);
      writeJsonAtomic(path.join(this.outDir, 'xauusd_bars.json'), this.feedPayload(nowSec));
      if (this.m1Bars) {
        writeJsonAtomic(path.join(this.outDir, 'xauusd_m1.json'), {
          symbol: this.creds.symbol,
          server: 'Exness-API',
          updated_at: formatUtc(nowSec),
          bars: this.m1Bars,
        });
      }
    } catch (error) {
      log(`ERROR writing feed: ${safeError(error)}`);
    } finally {
      this.writeInFlight = false;
      if (this.writePending && !this.stopping) {
        this.writePending = false;
        this.scheduleWrite(150);
      }
    }
  }

  scheduleWrite(delayMs = 250) {
    if (this.stopping || this.writeTimer) return;
    this.writeTimer = setTimeout(() => {
      this.writeTimer = null;
      this.writeFeedNow();
    }, delayMs);
  }

  async refreshCandles({ includeM1 = false } = {}) {
    const started = Date.now();
    let okCount = 0;
    for (const tfConfig of TFS) {
      try {
        const bars = await fetchClosedBars(this.creds, tfConfig);
        this.bars.set(tfConfig.tf, bars);
        okCount += 1;
      } catch (error) {
        log(`ERROR ${tfConfig.tf}: ${safeError(error)}`);
      }
    }
    if (includeM1 || Date.now() / 1000 - this.lastM1FetchAt >= M1_EVERY_SECS) {
      try {
        this.m1Bars = await fetchClosedBars(this.creds, M1_TF);
        this.lastM1FetchAt = Math.floor(Date.now() / 1000);
      } catch (error) {
        log(`ERROR M1: ${safeError(error)}`);
      }
    }
    if (okCount > 0) {
      this.lastCandleSuccessAt = Date.now();
      this.writeFeedNow();
    }
    const counts = TFS.map(({ tf }) => `${tf}=${this.bars.get(tf)?.length ?? 0}`).join(' ');
    log(`candles refreshed in ${Date.now() - started}ms (${counts}${this.m1Bars ? ` M1=${this.m1Bars.length}` : ''})`);
    return okCount === TFS.length;
  }

  connectTicks() {
    if (this.stopping) return;
    const wsPath = `/v1/server-events/accounts/${this.creds.accountId}/ws/ticks`;
    const wsBase = this.creds.accessPoint.replace(/^https:/, 'wss:');
    const headers = {
      ...buildSignedHeaders({
        apiKey: this.creds.apiKey,
        privateKey: this.creds.privateKey,
        method: 'GET',
        pathWithQuery: wsPath,
        body: Buffer.alloc(0),
        idempotencyKey: '',
      }),
      'User-Agent': USER_AGENT,
    };
    let backoffMs = 1000;
    const open = () => {
      if (this.stopping) return;
      const ws = new WebSocket(`${wsBase}${wsPath}`, 'exness-ws-protocol', {
        headers,
        handshakeTimeout: 12000,
        perMessageDeflate: false,
      });
      this.ws = ws;
      ws.on('open', () => {
        backoffMs = 1000;
        log('ticks WebSocket connected');
        ws.send(
          JSON.stringify({
            id: `ticks-${this.creds.symbol}-${Date.now()}`,
            subscribe: {
              event: 'ticks',
              instruments: [this.creds.symbol],
              'send-last-ticks-on-subscribe': true,
            },
          })
        );
      });
      ws.on('message', (raw) => {
        let msg;
        try {
          msg = JSON.parse(raw.toString());
        } catch {
          return;
        }
        if (!msg || typeof msg !== 'object') return;
        if (msg.code !== undefined && msg.bid === undefined) return; // ack/error frame
        if (typeof msg.bid !== 'number' || typeof msg.ask !== 'number' || !(msg.bid > 0) || !(msg.ask > 0)) {
          return;
        }
        const parsedTime = Date.parse(msg.timestamp);
        const time = Number.isFinite(parsedTime) ? Math.floor(parsedTime / 1000) : Math.floor(Date.now() / 1000);
        this.tick = { bid: msg.bid, ask: msg.ask, time };
        this.lastTickReceivedAt = Date.now();
        this.scheduleWrite(200);
      });
      let closedLogged = false;
      const scheduleReconnect = (reason) => {
        if (closedLogged || this.stopping) return;
        closedLogged = true;
        log(`ticks WebSocket ${reason}; reconnecting in ${backoffMs}ms`);
        setTimeout(() => {
          if (!this.stopping) open();
        }, backoffMs);
        backoffMs = Math.min(30_000, backoffMs * 2);
      };
      ws.on('error', (error) => {
        scheduleReconnect(`error: ${safeError(error)}`);
      });
      ws.on('close', (code, reason) => {
        scheduleReconnect(`closed code=${code}${reason?.length ? ` reason=${reason.toString().slice(0, 120)}` : ''}`);
      });
    };
    open();
  }

  async startOnce() {
    this.creds.accessPoint = await resolveAccessPoint(this.creds);
    await this.refreshCandles({ includeM1: true });
    // Grab a tick sample for up to 6s so staging output includes a live tick.
    await new Promise((resolve) => {
      this.connectTicks();
      const startedAt = Date.now();
      const timer = setInterval(() => {
        if (this.lastTickReceivedAt > 0 || Date.now() - startedAt >= 6000) {
          clearInterval(timer);
          resolve();
        }
      }, 100);
    });
    this.writeFeedNow();
    this.stop();
    const counts = TFS.map(({ tf }) => `${tf}=${this.bars.get(tf)?.length ?? 0}`).join(' ');
    log(`once complete -> ${path.join(this.outDir, 'xauusd_bars.json')} (${counts} M1=${this.m1Bars?.length ?? 0})`);
  }

  async run() {
    this.creds.accessPoint = await resolveAccessPoint(this.creds);
    log(`started: account=${this.creds.accountId} symbol=${this.creds.symbol} out=${this.outDir} refresh=${REFRESH_SECS}s`);
    this.connectTicks();
    let cycles = 0;
    while (!this.stopping) {
      const cycleStart = Date.now();
      await this.refreshCandles();
      cycles += 1;
      if (cycles === 1 && !this.bars.has('M15') && !this.bars.has('H1')) {
        log('WARN first candle cycle fetched no bars; will retry next cycle');
      }
      const elapsed = Date.now() - cycleStart;
      const waitMs = Math.max(500, REFRESH_SECS * 1000 - elapsed);
      await sleep(waitMs);
    }
  }

  stop() {
    this.stopping = true;
    if (this.writeTimer) {
      clearTimeout(this.writeTimer);
      this.writeTimer = null;
    }
    try {
      this.ws?.close();
    } catch {
      // ignore
    }
  }
}

(async () => {
  let exporter = null;
  try {
    const creds = loadCredentials();
    exporter = new Exporter(creds);
    const onSignal = () => {
      exporter?.stop();
      setTimeout(() => process.exit(0), 200);
    };
    process.on('SIGINT', onSignal);
    process.on('SIGTERM', onSignal);
    if (onceMode) {
      await exporter.startOnce();
    } else {
      await exporter.run();
    }
  } catch (error) {
    log(`FATAL: ${safeError(error)}`);
    exporter?.stop();
    process.exitCode = 1;
  }
})();
