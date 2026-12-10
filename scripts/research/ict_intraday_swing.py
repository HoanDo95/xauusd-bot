#!/usr/bin/env python3
"""ICT intraday-swing research backtest (pre-registered 2026-11-30).

Model: liquidity sweep -> displacement -> FVG/OB retest -> M15 close entry
-> SL beyond sweep -> TP1 1R (50%, BE+1) -> TP2 opposite liquidity.

Research only. No live code, no Telegram, no signal. The rules are fixed in
`docs/codexminimal/idsd/2026-11-30-ict-intraday-swing-shadow-intent.md`.
Do not tune thresholds after seeing the result.

Usage:
  python3 scripts/research/ict_intraday_swing.py \
    --input rust-backend/data/backtest/XAUUSDm_M5.json \
    --start 2022-08-25 --end 2026-11-16 \
    --cost-usd 1.0
"""
from __future__ import annotations

import argparse
import bisect
import json
from collections import defaultdict
from datetime import datetime, timezone
from zoneinfo import ZoneInfo

LONDON = ZoneInfo("Europe/London")
NEW_YORK = ZoneInfo("America/New_York")
M5 = 300
M15 = 900
H1 = 3600
H4 = 14400
D1 = 86400

# Pre-registered parameters (do not tune after results).
SWEEP_BUFFER_ATR = 0.05
MIN_POOL_DISTANCE_ATR = 0.25
MAX_POOL_DISTANCE_ATR = 2.0
DISPLACEMENT_BODY_ATR = 0.60
DISPLACEMENT_MAX_BARS = 3
RETEST_MAX_BARS = 12
SL_BUFFER_ATR = 0.25
MIN_RISK_ATR = 0.20
MAX_RISK_ATR = 1.50
TP2_MIN_R = 1.50
MAX_HOLD_BARS = 96


def parse_args():
    p = argparse.ArgumentParser()
    p.add_argument("--input", default="rust-backend/data/backtest/XAUUSDm_M5.json")
    p.add_argument("--start", default="2022-08-25")
    p.add_argument("--end", default="2026-11-16")
    p.add_argument("--cost-usd", type=float, default=1.0)
    p.add_argument("--bias", choices=["loose", "strict"], default="loose")
    p.add_argument("--side", choices=["both", "buy", "sell"], default="both")
    p.add_argument("--session", choices=["both", "london", "ny"], default="both")
    p.add_argument("--out", default="rust-backend/data/backtest/ict_intraday_swing_2022_2026")
    return p.parse_args()


def parse_day(value: str) -> int:
    return int(datetime.strptime(value, "%Y-%m-%d").replace(tzinfo=timezone.utc).timestamp())


def load_bars(path: str):
    with open(path) as fh:
        data = json.load(fh)
    bars = data["bars"] if isinstance(data, dict) else data
    return [
        {"t": int(b["t"]), "o": float(b["o"]), "h": float(b["h"]), "l": float(b["l"]), "c": float(b["c"]), "v": float(b.get("v", 0))}
        for b in bars
    ]


def aggregate(bars, step: int):
    out = []
    cur = None
    for b in bars:
        bucket = b["t"] // step * step
        if cur is None or cur["t"] != bucket:
            if cur is not None:
                out.append(cur)
            cur = {"t": bucket, "o": b["o"], "h": b["h"], "l": b["l"], "c": b["c"], "v": b["v"]}
        else:
            cur["h"] = max(cur["h"], b["h"])
            cur["l"] = min(cur["l"], b["l"])
            cur["c"] = b["c"]
            cur["v"] += b["v"]
    if cur is not None:
        out.append(cur)
    return out


def ema(values, period: int) -> float | None:
    if not values:
        return None
    period = max(1, min(period, len(values)))
    seed = sum(values[:period]) / period
    alpha = 2.0 / (period + 1.0)
    result = seed
    for value in values[period:]:
        result = value * alpha + result * (1.0 - alpha)
    return result


def bias_from_candles(candles, end_ms: int, period: int = 200):
    # Last `period` closed candles, oldest -> newest.
    idx = bisect.bisect_right([c["t"] for c in candles], end_ms - 1)
    if idx <= 0:
        return "NEUTRAL"
    window = candles[max(0, idx - period):idx]
    closes = [c["c"] for c in window]
    if len(closes) < 50:
        return "NEUTRAL"
    e50 = ema(closes, 50)
    e200 = ema(closes, 200)
    if e50 is None or e200 is None:
        return "NEUTRAL"
    if e50 > e200 * 1.0001:
        return "BULLISH"
    if e50 < e200 * 0.9999:
        return "BEARISH"
    return "NEUTRAL"


def killzone(ts: int):
    dt = datetime.fromtimestamp(ts, tz=timezone.utc)
    ld = dt.astimezone(LONDON)
    if ld.weekday() < 5 and 8 <= ld.hour < 11:
        return "L", ld.date()
    nd = dt.astimezone(NEW_YORK)
    if nd.weekday() < 5 and ((nd.hour == 9 and nd.minute >= 30) or (10 <= nd.hour < 12)):
        return "N", nd.date()
    return None, None


def atr_series(m15):
    trs = []
    for i, b in enumerate(m15):
        if i == 0:
            trs.append(b["h"] - b["l"])
        else:
            pc = m15[i - 1]["c"]
            trs.append(max(b["h"] - b["l"], abs(b["h"] - pc), abs(b["l"] - pc)))
    out = []
    for i in range(len(m15)):
        start = max(0, i - 13)
        window = trs[start:i + 1]
        out.append(sum(window) / len(window) if window else 0.0)
    return out


def pivots(m15, i: int, lookback: int = 50):
    """Pivot highs/lows confirmed at or before bar i; current bar excluded."""
    highs = []
    lows = []
    start = max(2, i - lookback)
    end = i - 2
    for j in range(start, end):
        if (
            m15[j]["h"] > m15[j - 1]["h"]
            and m15[j]["h"] > m15[j - 2]["h"]
            and m15[j]["h"] >= m15[j + 1]["h"]
            and m15[j]["h"] >= m15[j + 2]["h"]
        ):
            highs.append(m15[j]["h"])
        if (
            m15[j]["l"] < m15[j - 1]["l"]
            and m15[j]["l"] < m15[j - 2]["l"]
            and m15[j]["l"] <= m15[j + 1]["l"]
            and m15[j]["l"] <= m15[j + 2]["l"]
        ):
            lows.append(m15[j]["l"])
    return highs, lows


def pick_pool(levels, price, atr, sell: bool):
    if atr <= 0:
        return None
    if sell:
        candidates = [x for x in levels if price + atr * MIN_POOL_DISTANCE_ATR <= x <= price + atr * MAX_POOL_DISTANCE_ATR]
        return min(candidates) if candidates else None
    candidates = [x for x in levels if price - atr * MAX_POOL_DISTANCE_ATR <= x <= price - atr * MIN_POOL_DISTANCE_ATR]
    return max(candidates) if candidates else None


def entry_zone(m15, sweep_i: int, disp_i: int, side: str, atr: float):
    # FVG first: most recent 3-candle gap in [sweep_i, disp_i].
    zone = None
    for k in range(max(sweep_i + 2, disp_i - 2), disp_i + 1):
        a = m15[k - 2]
        c = m15[k]
        if side == "SELL" and a["l"] > c["h"] + atr * 0.10:
            zone = (c["h"], a["l"])
        elif side == "BUY" and a["h"] < c["l"] - atr * 0.10:
            zone = (a["h"], c["l"])
    if zone is not None and zone[1] > zone[0]:
        return zone
    # Fallback: last opposite-color OB body before/at displacement.
    for k in range(disp_i, sweep_i - 1, -1):
        b = m15[k]
        if side == "SELL" and b["c"] > b["o"]:
            lo, hi = min(b["o"], b["c"]), max(b["o"], b["c"])
        elif side == "BUY" and b["c"] < b["o"]:
            lo, hi = min(b["o"], b["c"]), max(b["o"], b["c"])
        else:
            continue
        if hi - lo < atr * 0.15:
            lo, hi = b["l"], b["h"]
        return (lo, hi)
    return None


def opposite_target(m15, i: int, entry: float, risk: float, side: str, pools):
    candidates = []
    if side == "SELL":
        for level in pools:
            if level <= entry - risk * TP2_MIN_R:
                candidates.append(level)
        if candidates:
            return max(candidates)
        return entry - risk * 2.0
    for level in pools:
        if level >= entry + risk * TP2_MIN_R:
            candidates.append(level)
    if candidates:
        return min(candidates)
    return entry + risk * 2.0


def run(args):
    start_ts = parse_day(args.start)
    end_ts = parse_day(args.end) + 86399
    bars = load_bars(args.input)
    m15 = [b for b in aggregate(bars, M15) if start_ts <= b["t"] + M15 <= end_ts]
    h1 = aggregate(bars, H1)
    h4 = aggregate(bars, H4)
    d1 = aggregate(bars, D1)
    atrs = atr_series(m15)
    trades = []

    h4_times = [b["t"] for b in h4]
    d1_times = [b["t"] for b in d1]
    h4_cache = {}
    d1_cache = {}
    pending = None
    open_trade = None
    session_key = None
    session_high = None
    session_low = None

    def context(ts):
        h4_idx = bisect.bisect_right(h4_times, ts - 1) - 1
        d1_idx = bisect.bisect_right(d1_times, ts - 1) - 1
        h4_bias = h4_cache.get(h4_idx)
        if h4_bias is None and h4_idx >= 0:
            h4_bias = bias_from_candles(h4, h4[h4_idx]["t"] + H4)
            h4_cache[h4_idx] = h4_bias
        d1_bias = d1_cache.get(d1_idx)
        if d1_bias is None and d1_idx >= 0:
            d1_bias = bias_from_candles(d1, d1[d1_idx]["t"] + D1)
            d1_cache[d1_idx] = d1_bias
        return h4_bias or "NEUTRAL", d1_bias or "NEUTRAL", d1_idx

    for i, bar in enumerate(m15):
        close_ts = bar["t"] + M15
        atr = atrs[i]
        kz, kz_date = killzone(close_ts)
        if args.session == "london" and kz != "L":
            kz, kz_date = None, None
        elif args.session == "ny" and kz != "N":
            kz, kz_date = None, None
        if kz is None:
            session_key = None
            session_high = None
            session_low = None
        else:
            key = (kz, kz_date)
            if key != session_key:
                session_key = key
                session_high = bar["h"]
                session_low = bar["l"]
            else:
                # Use previous session extremes for the decision, then update.
                pass

        h4_bias, d1_bias, d1_idx = context(close_ts)
        pdh = pdl = None
        if d1_idx >= 0:
            pdh = d1[d1_idx]["h"]
            pdl = d1[d1_idx]["l"]
        swing_highs, swing_lows = pivots(m15, i)

        # 1. Manage an open trade before looking for a new setup.
        if open_trade is not None:
            t = open_trade
            side = t["side"]
            entry = t["entry"]
            sl = t["sl"]
            tp1 = t["tp1"]
            tp2 = t["tp2"]
            risk = t["risk"]
            bars_held = i - t["entry_i"]
            closed = False
            gross = None
            outcome = None
            if side == "SELL":
                if not t["tp1_hit"] and bar["h"] >= sl:
                    gross, outcome = -1.0, "SL"
                    closed = True
                elif not t["tp1_hit"] and bar["l"] <= tp1:
                    t["tp1_hit"] = True
                    t["partial"] = 0.5
                    t["be_sl"] = entry - 1.0
                    if bar["l"] <= tp2:
                        gross = 0.5 + 0.5 * (entry - tp2) / risk
                        outcome = "TP2"
                        closed = True
                elif t["tp1_hit"] and bar["h"] >= t["be_sl"]:
                    gross, outcome = 0.5, "BE"
                    closed = True
                elif t["tp1_hit"] and bar["l"] <= tp2:
                    gross = 0.5 + 0.5 * (entry - tp2) / risk
                    outcome = "TP2"
                    closed = True
            else:
                if not t["tp1_hit"] and bar["l"] <= sl:
                    gross, outcome = -1.0, "SL"
                    closed = True
                elif not t["tp1_hit"] and bar["h"] >= tp1:
                    t["tp1_hit"] = True
                    t["partial"] = 0.5
                    t["be_sl"] = entry + 1.0
                    if bar["h"] >= tp2:
                        gross = 0.5 + 0.5 * (tp2 - entry) / risk
                        outcome = "TP2"
                        closed = True
                elif t["tp1_hit"] and bar["l"] <= t["be_sl"]:
                    gross, outcome = 0.5, "BE"
                    closed = True
                elif t["tp1_hit"] and bar["h"] >= tp2:
                    gross = 0.5 + 0.5 * (tp2 - entry) / risk
                    outcome = "TP2"
                    closed = True
            if not closed and bars_held >= MAX_HOLD_BARS:
                if t["tp1_hit"]:
                    gross = 0.5 + 0.5 * ((entry - bar["c"]) / risk if side == "SELL" else (bar["c"] - entry) / risk)
                else:
                    gross = (entry - bar["c"]) / risk if side == "SELL" else (bar["c"] - entry) / risk
                outcome = "TIMEOUT"
                closed = True
            if closed:
                cost_r = args.cost_usd / risk if risk > 0 else 0.0
                net = gross - cost_r
                trades.append({
                    "entry_ts": t["entry_ts"],
                    "exit_ts": close_ts,
                    "side": side,
                    "entry": entry,
                    "sl": sl,
                    "tp1": tp1,
                    "tp2": tp2,
                    "risk": risk,
                    "outcome": outcome,
                    "gross_r": gross,
                    "net_r": net,
                    "bars": bars_held,
                })
                open_trade = None

        # 2. Pending setup progression.
        if open_trade is None and pending is not None:
            if kz is None:
                pending = None
            elif pending["phase"] == "displacement":
                if i > pending["sweep_i"] + DISPLACEMENT_MAX_BARS:
                    pending = None
                else:
                    body = abs(bar["c"] - bar["o"])
                    if pending["side"] == "SELL":
                        displaced = body >= atr * DISPLACEMENT_BODY_ATR and bar["c"] < pending["sweep_extreme"]
                    else:
                        displaced = body >= atr * DISPLACEMENT_BODY_ATR and bar["c"] > pending["sweep_extreme"]
                    if displaced:
                        zone = entry_zone(m15, pending["sweep_i"], i, pending["side"], atr)
                        if zone is None:
                            pending = None
                        else:
                            pending.update({
                                "phase": "entry",
                                "disp_i": i,
                                "zone": zone,
                                "entry_deadline": i + RETEST_MAX_BARS,
                            })
            elif pending["phase"] == "entry":
                if i > pending["entry_deadline"]:
                    pending = None
                else:
                    zlo, zhi = pending["zone"]
                    mid = (zlo + zhi) / 2.0
                    side = pending["side"]
                    if side == "SELL":
                        touched = bar["h"] >= zlo and zlo - atr * 0.25 <= bar["c"] <= zhi
                        rejected = bar["c"] < mid and bar["c"] < bar["o"] and bar["c"] < pending["sweep_extreme"]
                    else:
                        touched = bar["l"] <= zhi and zlo <= bar["c"] <= zhi + atr * 0.25
                        rejected = bar["c"] > mid and bar["c"] > bar["o"] and bar["c"] > pending["sweep_extreme"]
                    if touched and rejected:
                        entry = bar["c"]
                        sl = pending["sweep_extreme"] + atr * SL_BUFFER_ATR if side == "SELL" else pending["sweep_extreme"] - atr * SL_BUFFER_ATR
                        risk = abs(sl - entry)
                        if atr * MIN_RISK_ATR <= risk <= atr * MAX_RISK_ATR:
                            pools = ([pdl, session_low] if side == "SELL" else [pdh, session_high]) + (swing_lows if side == "SELL" else swing_highs)
                            tp1 = entry - risk if side == "SELL" else entry + risk
                            tp2 = opposite_target(m15, i, entry, risk, side, [x for x in pools if x is not None])
                            open_trade = {
                                "side": side,
                                "entry": entry,
                                "sl": sl,
                                "tp1": tp1,
                                "tp2": tp2,
                                "risk": risk,
                                "entry_i": i,
                                "entry_ts": close_ts,
                                "tp1_hit": False,
                                "partial": 0.0,
                                "be_sl": None,
                            }
                            pending = None

        # 3. New sweep only when flat.
        if open_trade is None and pending is None and kz is not None and atr > 0:
            sell_level = pick_pool([x for x in (pdh, session_high) if x is not None] + swing_highs, bar["c"], atr, True)
            buy_level = pick_pool([x for x in (pdl, session_low) if x is not None] + swing_lows, bar["c"], atr, False)
            sell_sweep = sell_level is not None and bar["h"] > sell_level + atr * SWEEP_BUFFER_ATR and bar["c"] < sell_level
            buy_sweep = buy_level is not None and bar["l"] < buy_level - atr * SWEEP_BUFFER_ATR and bar["c"] > buy_level
            if args.side == "sell":
                buy_sweep = False
            elif args.side == "buy":
                sell_sweep = False
            side = None
            level = None
            if sell_sweep and buy_sweep:
                if d1_bias == "BEARISH":
                    side, level = "SELL", sell_level
                elif d1_bias == "BULLISH":
                    side, level = "BUY", buy_level
            elif sell_sweep:
                side, level = "SELL", sell_level
            elif buy_sweep:
                side, level = "BUY", buy_level
            if side is not None and level is not None:
                if args.bias == "strict":
                    bias_ok = (side == "SELL" and d1_bias == "BEARISH" and h4_bias == "BEARISH") or (
                        side == "BUY" and d1_bias == "BULLISH" and h4_bias == "BULLISH"
                    )
                else:
                    bias_ok = (side == "SELL" and d1_bias != "BULLISH" and h4_bias != "BULLISH") or (
                        side == "BUY" and d1_bias != "BEARISH" and h4_bias != "BEARISH"
                    )
                if bias_ok:
                    pending = {
                        "side": side,
                        "level": level,
                        "sweep_i": i,
                        "sweep_extreme": bar["h"] if side == "SELL" else bar["l"],
                        "phase": "displacement",
                    }

        # Update session extremes after the decision.
        if kz is not None and session_key is not None:
            session_high = max(session_high, bar["h"])
            session_low = min(session_low, bar["l"])

    report(trades, args, start_ts, end_ts)


def bucket(trades):
    if not trades:
        return {"n": 0, "wins": 0, "win_pct": 0.0, "avg_r": 0.0, "net_r": 0.0, "pf": 0.0, "max_dd": 0.0}
    net = [t["net_r"] for t in trades]
    wins = [x for x in net if x > 0]
    losses = [x for x in net if x < 0]
    equity = 0.0
    peak = 0.0
    dd = 0.0
    for r in net:
        equity += r
        peak = max(peak, equity)
        dd = max(dd, peak - equity)
    gross_w = sum(wins)
    gross_l = abs(sum(losses))
    return {
        "n": len(trades),
        "wins": len(wins),
        "win_pct": 100.0 * len(wins) / len(trades),
        "avg_r": sum(net) / len(net),
        "net_r": sum(net),
        "pf": gross_w / gross_l if gross_l else 0.0,
        "max_dd": dd,
    }


def report(trades, args, start_ts, end_ts):
    overall = bucket(trades)
    by_year = {}
    for t in trades:
        year = datetime.fromtimestamp(t["entry_ts"], tz=timezone.utc).strftime("%Y")
        by_year.setdefault(year, []).append(t)
    by_side = defaultdict(list)
    for t in trades:
        by_side[t["side"]].append(t)
    oos = [t for t in trades if t["entry_ts"] >= int(datetime(2025, 1, 1, tzinfo=timezone.utc).timestamp())]
    oos_bucket = bucket(oos)
    lines = [
        "# ICT Intraday Swing — Backtest",
        "",
        f"- Period: {args.start} → {args.end}",
        f"- Cost: {args.cost_usd:.2f} USD/oz",
        f"- Bias: {args.bias} · Side: {args.side} · Session: {args.session}",
        f"- Trades: {overall['n']}",
        f"- Win rate: {overall['win_pct']:.1f}%",
        f"- Avg net R: {overall['avg_r']:+.3f}",
        f"- Total net R: {overall['net_r']:+.2f}",
        f"- PF: {overall['pf']:.2f}",
        f"- Max drawdown: {overall['max_dd']:.2f}R",
        f"- OOS 2025–2026: n={oos_bucket['n']}, avgR={oos_bucket['avg_r']:+.3f}, PF={oos_bucket['pf']:.2f}",
        "",
        "## By year",
        "",
        "| Year | n | Win% | Avg R | Net R | PF | Max DD |",
        "|---|---:|---:|---:|---:|---:|---:|",
    ]
    for year in sorted(by_year):
        b = bucket(by_year[year])
        lines.append(f"| {year} | {b['n']} | {b['win_pct']:.1f} | {b['avg_r']:+.3f} | {b['net_r']:+.2f} | {b['pf']:.2f} | {b['max_dd']:.2f} |")
    lines += [
        "",
        "## By side",
        "",
        "| Side | n | Win% | Avg R | Net R | PF | Max DD |",
        "|---|---:|---:|---:|---:|---:|---:|",
    ]
    for side in sorted(by_side):
        b = bucket(by_side[side])
        lines.append(f"| {side} | {b['n']} | {b['win_pct']:.1f} | {b['avg_r']:+.3f} | {b['net_r']:+.2f} | {b['pf']:.2f} | {b['max_dd']:.2f} |")
    gate = (
        overall["n"] >= 80
        and overall["avg_r"] > 0
        and overall["pf"] >= 1.2
        and overall["max_dd"] <= 20.0
        and oos_bucket["avg_r"] > 0
    )
    lines += ["", f"**Gate: {'PASS' if gate else 'FAIL'}**"]
    text = "\n".join(lines)
    print(text)
    with open(args.out + ".md", "w") as fh:
        fh.write(text + "\n")
    with open(args.out + ".json", "w") as fh:
        json.dump({"overall": overall, "by_year": {k: bucket(v) for k, v in by_year.items()}, "by_side": {k: bucket(v) for k, v in by_side.items()}, "oos": oos_bucket, "gate": gate, "trades": trades}, fh, indent=2)


if __name__ == "__main__":
    run(parse_args())
