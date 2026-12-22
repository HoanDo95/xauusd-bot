#!/usr/bin/env node
// Fetch read-only Exness historical XAUUSD candles into the local backtest cache.
// Usage: node fetch_history.mjs [--out-dir=C:\...\exness_xauusd]
import { createHash, createPrivateKey, createPublicKey, sign } from 'node:crypto';
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';

const ENV_FILE = path.join(os.homedir(), '.exness', 'api.env');
const CACHE_FILE = path.join(os.homedir(), '.exness', 'access_point_28000184816.json');
const outArg = process.argv.find((a) => a.startsWith('--out-dir='));
const OUT_DIR = outArg
  ? outArg.slice('--out-dir='.length)
  : path.resolve(import.meta.dirname, '..', '..', 'rust-backend', 'data', 'backtest', 'exness_xauusd');
const sleep = (ms) => new Promise((r) => setTimeout(r, Math.max(0, ms)));

function parseEnvFile(file) {
  const text = readFileSync(file, 'utf8').replace(/^\uFEFF/, '');
  const env = {};
  const lines = text.split(/\r?\n/);
  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i].trim();
    if (!line || line.startsWith('#')) continue;
    const eq = line.indexOf('=');
    if (eq < 0) continue;
    const k = line.slice(0, eq).trim();
    let v = line.slice(eq + 1).trim();
    if ((v.startsWith('"') && v.endsWith('"')) || (v.startsWith("'") && v.endsWith("'"))) v = v.slice(1, -1);
    env[k] = v;
  }
  return env;
}

function loadSigningKey(text) {
  const input = String(text || '').trim();
  if (input.startsWith('-----BEGIN PRIVATE KEY-----')) {
    const b64 = input.split(/\r?\n/).filter((l) => !l.startsWith('-----')).join('');
    const der = Buffer.from(b64, 'base64');
    return createPrivateKey({ key: der, format: 'der', type: 'pkcs8' });
  }
  if (!/^[0-9a-fA-F]{128}$/.test(input)) throw new Error('EXN_PRIVATE_KEY must be 128 hex chars or PEM');
  const raw = Buffer.from(input, 'hex');
  const key = createPrivateKey({
    key: Buffer.concat([Buffer.from('302e020100300506032b657004220420', 'hex'), raw.subarray(0, 32)]),
    format: 'der',
    type: 'pkcs8',
  });
  const pub = createPublicKey(key).export({ format: 'jwk' }).x;
  if (!Buffer.from(pub || '', 'base64url').equals(raw.subarray(32))) throw new Error('private key mismatch');
  return key;
}

const env = parseEnvFile(ENV_FILE);
const apiKey = (env.EXN_API_KEY || '').trim();
const accountId = (env.EXN_ACCOUNT_ID || '').trim();
const privateKey = loadSigningKey(env.EXN_PRIVATE_KEY || '');
let gateway = (env.EXN_DISCOVERY_BASE_URL || '').trim();
if (gateway && !/^https?:\/\//i.test(gateway)) gateway = `https://${gateway}`;
const symbol = (env.EXN_INSTRUMENT || 'XAUUSD').trim();

function signedHeaders(method, pathWithQuery, body = '', idempotencyKey = '') {
  const timestamp = Date.now();
  const bodyHash = createHash('sha256').update(Buffer.from(body, 'utf8')).digest('base64url');
  const payload = Buffer.from(
    JSON.stringify({
      api_key: apiKey,
      idempotency_key: idempotencyKey,
      timestamp,
      sign_version: 1,
      method,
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

async function requestJson(host, pathWithQuery) {
  const res = await fetch(host + pathWithQuery, {
    headers: { ...signedHeaders('GET', pathWithQuery), 'User-Agent': 'xauusd-backtest-fetch/1.0' },
    redirect: 'error',
    signal: AbortSignal.timeout(25000),
  });
  const text = await res.text();
  if (!res.ok) throw new Error(`HTTP ${res.status} ${text.slice(0, 200)}`);
  return JSON.parse(text);
}

async function resolveAccessPoint() {
  try {
    const cached = JSON.parse(readFileSync(CACHE_FILE, 'utf8'));
    if (cached?.account_id === accountId && /^https:\/\//.test(cached.access_point || '')) return cached.access_point;
  } catch {}
  const j = await requestJson(gateway, `/v1/trading/access-point?account_id=${accountId}`);
  return j.access_point;
}

let lastCandleReq = 0;
async function candleRequest(host, pathWithQuery) {
  const wait = 650 - (Date.now() - lastCandleReq);
  if (wait > 0) await sleep(wait);
  lastCandleReq = Date.now();
  for (let attempt = 0; attempt < 4; attempt += 1) {
    try {
      return await requestJson(host, pathWithQuery);
    } catch (e) {
      const msg = String(e.message || e);
      const m = msg.match(/HTTP (\d+)/);
      const status = m ? Number(m[1]) : 0;
      if (!(status === 0 || status === 429 || status >= 500) || attempt === 3) throw e;
      console.error(`retry ${attempt + 1} after ${msg}`);
      await sleep(status === 429 ? 1500 : 1000);
    }
  }
}

function iso(sec) { return new Date(sec * 1000).toISOString(); }

async function fetchRange(host, tf, secs, startIso, endSec) {
  let from = Math.floor(Date.parse(startIso) / 1000);
  const byTime = new Map();
  let requests = 0;
  for (;;) {
    const pathQ = `/v1/market-data/accounts/${accountId}/candles?instrument=${encodeURIComponent(symbol)}&price_type=bid&timeframe=${tf}&from=${encodeURIComponent(iso(from))}&count=1000`;
    const json = await candleRequest(host, pathQ);
    requests += 1;
    const candles = Array.isArray(json?.candles) ? json.candles : [];
    if (candles.length === 0) break;
    let maxT = 0;
    for (const c of candles) {
      const t = Math.floor(Date.parse(c.time) / 1000);
      if (!Number.isFinite(t)) continue;
      if (t > maxT) maxT = t;
      if (t + secs > endSec) continue; // drop forming bar
      byTime.set(t, {
        t,
        o: Math.round(Number(c.open) * 1000) / 1000,
        h: Math.round(Number(c.high) * 1000) / 1000,
        l: Math.round(Number(c.low) * 1000) / 1000,
        c: Math.round(Number(c.close) * 1000) / 1000,
        v: Math.round(Number(c.volume || 0)),
      });
    }
    if (maxT === 0) break;
    const nextFrom = maxT + secs;
    if (nextFrom <= from) break;
    from = nextFrom;
    if (from >= endSec) break;
    if (candles.length < 1000 && maxT + secs * 2 >= endSec) break;
    if (requests > 300) throw new Error('too many requests');
    if (requests % 10 === 0) console.error(`${tf}: ${byTime.size} bars, at ${iso(from)}`);
  }
  const bars = [...byTime.values()].sort((a, b) => a.t - b.t);
  return { bars, requests };
}

(async () => {
  mkdirSync(OUT_DIR, { recursive: true });
  const ap = await resolveAccessPoint();
  console.log(`Access Point ${ap}; output ${OUT_DIR}`);
  const nowSec = Math.floor(Date.now() / 1000);
  const jobs = [
    { tf: 'M15', secs: 900, start: '2023-12-20T00:00:00Z' },
    { tf: 'H1', secs: 3600, start: '2022-01-01T00:00:00Z' },
    { tf: 'H4', secs: 14400, start: '2021-01-01T00:00:00Z' },
  ];
  for (const job of jobs) {
    const { bars, requests } = await fetchRange(ap, job.tf, job.secs, job.start, nowSec);
    const file = path.join(OUT_DIR, `${job.tf}.json`);
    writeFileSync(file, JSON.stringify({ symbol, timeframe: job.tf, bars }), 'utf8');
    console.log(`${job.tf}: ${bars.length} bars (${requests} req) first=${bars[0]?.t ? iso(bars[0].t) : 'n/a'} last=${bars.length ? iso(bars[bars.length - 1].t) : 'n/a'} -> ${file}`);
  }
})().catch((e) => {
  console.error('FETCH FAILED:', e?.message || e);
  process.exitCode = 1;
});
