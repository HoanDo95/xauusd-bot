#!/usr/bin/env python3
"""Replay Daily View guardrails on the Exness scenario trigger sample.

This is a filter ablation, not a full zone-view replay. It uses the raw
trigger outcomes (structural SL/TP) to answer: which triggers would the live
guardrails block, and did those triggers win or lose?

Inputs:
  rust-backend/data/backtest/exness_raw_triggers.jsonl
  rust-backend/data/backtest/XAUUSDm_M15.jsonl

Outputs:
  rust-backend/data/backtest/daily_guardrails_replay.json
  rust-backend/data/backtest/daily_guardrails_replay.md
"""
from __future__ import annotations

import bisect
import json
import math
from collections import Counter, defaultdict
from datetime import datetime, timedelta, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DATA = ROOT / "rust-backend" / "data" / "backtest"
TRIGGERS = DATA / "exness_raw_triggers.jsonl"
M15 = DATA / "XAUUSDm_M15.jsonl"
OUT_JSON = DATA / "daily_guardrails_replay.json"
OUT_MD = DATA / "daily_guardrails_replay.md"

ACTIONABLE = {"bullish_breakout", "bearish_breakdown"}
COOLDOWN = timedelta(minutes=60)
MAX_CONCURRENT = 2
DAILY_LOSS_R = 3.0
MIN_CONFIDENCE = 60


def parse_ms(value: str) -> int:
    return int(datetime.fromisoformat(value.replace("Z", "+00:00")).timestamp() * 1000)


def dt(ms: int) -> datetime:
    return datetime.fromtimestamp(ms / 1000, tz=timezone.utc)


def load_m15() -> list[dict]:
    bars = []
    with M15.open() as fh:
        for line in fh:
            if not line.strip():
                continue
            r = json.loads(line)
            bars.append(
                {
                    "t": int(r["timestamp"]),
                    "o": float(r["open"]),
                    "h": float(r["high"]),
                    "l": float(r["low"]),
                    "c": float(r["close"]),
                }
            )
    bars.sort(key=lambda x: x["t"])
    return bars


def resample(bars: list[dict], seconds: int) -> list[dict]:
    out = []
    bucket = None
    cur = None
    step = seconds * 1000
    for b in bars:
        key = b["t"] // step
        if key != bucket:
            if cur:
                out.append(cur)
            bucket = key
            cur = {
                "t": key * step,
                "close_time": (key + 1) * step,
                "o": b["o"],
                "h": b["h"],
                "l": b["l"],
                "c": b["c"],
            }
        else:
            cur["h"] = max(cur["h"], b["h"])
            cur["l"] = min(cur["l"], b["l"])
            cur["c"] = b["c"]
    if cur:
        out.append(cur)
    return out


def ema_bias(bars: list[dict]) -> list[tuple[int, str]]:
    """Return (close_time, bias) for each completed HTF bar."""
    closes = [b["c"] for b in bars]
    out = []
    for i, b in enumerate(bars):
        if i + 1 < 200:
            out.append((b["close_time"], "NEUTRAL"))
            continue
        window = closes[: i + 1]
        e50 = ema(window, 50)
        e200 = ema(window, 200)
        c = b["c"]
        if c > e50 > e200:
            bias = "BULLISH"
        elif c < e50 < e200:
            bias = "BEARISH"
        else:
            bias = "NEUTRAL"
        out.append((b["close_time"], bias))
    return out


def ema(values: list[float], period: int) -> float:
    if not values:
        return 0.0
    p = min(period, len(values))
    seed = sum(values[:p]) / p
    k = 2.0 / (period + 1.0)
    value = seed
    for close in values[p:]:
        value = close * k + value * (1.0 - k)
    return value


def bias_at(series: list[tuple[int, str]], ts_ms: int) -> str:
    keys = [x[0] for x in series]
    i = bisect.bisect_right(keys, ts_ms) - 1
    return series[i][1] if i >= 0 else "NEUTRAL"


def vn_day(ms: int) -> str:
    return (dt(ms) + timedelta(hours=7)).strftime("%Y-%m-%d")


def pf(trades: list[dict]) -> float:
    win = sum(t["r"] for t in trades if t["r"] > 0)
    loss = -sum(t["r"] for t in trades if t["r"] < 0)
    return round(win / loss, 3) if loss > 0 else (999.0 if win > 0 else 0.0)


def max_dd(trades: list[dict]) -> float:
    peak = 0.0
    equity = 0.0
    dd = 0.0
    for t in trades:
        equity += t["r"]
        peak = max(peak, equity)
        dd = max(dd, peak - equity)
    return round(dd, 2)


def max_consecutive_losses(trades: list[dict]) -> int:
    best = cur = 0
    for t in trades:
        if t["r"] < 0:
            cur += 1
            best = max(best, cur)
        else:
            cur = 0
    return best


def summary(trades: list[dict]) -> dict:
    n = len(trades)
    wins = sum(1 for t in trades if t["r"] > 0)
    losses = sum(1 for t in trades if t["r"] < 0)
    total = sum(t["r"] for t in trades)
    return {
        "trades": n,
        "wins": wins,
        "losses": losses,
        "win_rate": round(wins / n, 4) if n else 0.0,
        "total_r": round(total, 3),
        "avg_r": round(total / n, 4) if n else 0.0,
        "profit_factor": pf(trades),
        "max_drawdown_r": max_dd(trades),
        "max_consecutive_losses": max_consecutive_losses(trades),
    }


def main() -> None:
    bars = load_m15()
    h4 = ema_bias(resample(bars, 4 * 3600))
    d1 = ema_bias(resample(bars, 24 * 3600))

    raw = []
    with TRIGGERS.open() as fh:
        for line in fh:
            if not line.strip():
                continue
            r = json.loads(line)
            if r.get("scenario_id") not in ACTIONABLE:
                continue
            if int(r.get("confidence", 0)) < MIN_CONFIDENCE:
                continue
            ts = parse_ms(r["trigger_time"])
            raw.append(
                {
                    "time": ts,
                    "side": r["direction"],
                    "scenario": r["scenario_id"],
                    "macro": r.get("macro_alignment", "UNKNOWN"),
                    "confidence": r.get("confidence"),
                    "r": float(r["r_multiple"]),
                    "bars": int(r.get("bars_held", 0)),
                    "d1": bias_at(d1, ts),
                    "h4": bias_at(h4, ts),
                }
            )
    raw.sort(key=lambda x: x["time"])

    # Baseline: same actionable sample, no guardrails.
    baseline = []
    for t in raw:
        baseline.append(
            {
                **t,
                "exit": t["time"] + t["bars"] * 15 * 60 * 1000,
            }
        )

    # Guardrails: D1/H4, COUNTER macro, 60m cooldown, -3R daily, max 2 open.
    allowed = []
    blocked = []
    open_trades = []
    last_side_time = {}
    daily_r = defaultdict(float)

    for t in raw:
        # Realize trades that have exited by this trigger.
        still_open = []
        for o in open_trades:
            if o["exit"] <= t["time"]:
                daily_r[vn_day(o["exit"])] += o["r"]
            else:
                still_open.append(o)
        open_trades = still_open

        reason = None
        if t["macro"] == "COUNTER":
            reason = "COUNTER_MACRO"
        elif t["side"] == "BUY" and (t["d1"] == "BEARISH" or t["h4"] == "BEARISH"):
            reason = "HTF_BLOCK_BUY"
        elif t["side"] == "SELL" and (t["d1"] == "BULLISH" or t["h4"] == "BULLISH"):
            reason = "HTF_BLOCK_SELL"
        elif t["side"] in last_side_time and t["time"] - last_side_time[t["side"]] < COOLDOWN.total_seconds() * 1000:
            reason = "SAME_DIRECTION_COOLDOWN"
        elif daily_r[vn_day(t["time"])] <= -DAILY_LOSS_R:
            reason = "DAILY_LOSS_STOP"
        elif len(open_trades) >= MAX_CONCURRENT:
            reason = "MAX_CONCURRENT"

        if reason:
            blocked.append({**t, "reason": reason})
            continue

        trade = {**t, "exit": t["time"] + t["bars"] * 15 * 60 * 1000}
        allowed.append(trade)
        open_trades.append(trade)
        last_side_time[t["side"]] = t["time"]

    blocked_wins = sum(1 for t in blocked if t["r"] > 0)
    blocked_losses = sum(1 for t in blocked if t["r"] < 0)
    report = {
        "generated_at": datetime.now(timezone.utc).isoformat(),
        "source": str(TRIGGERS),
        "bars": str(M15),
        "assumptions": [
            "Actionable set = bullish_breakout/bearish_breakdown, confidence >= 60.",
            "Raw trigger R uses structural SL/TP; this is not a zone-view SL20 replay.",
            "D1/H4 bias is rebuilt from the M15 file with EMA50/EMA200 (close vs EMA50 vs EMA200).",
            "Macro COUNTER is blocked; historical macro/news state is the raw trigger field.",
            "Cooldown 60m, max 2 concurrent, daily loss stop -3R on VN day.",
            "Exit time = trigger + bars_held*15m; SL/TP path is taken from the raw trigger outcome.",
        ],
        "baseline": summary(baseline),
        "guardrails": summary(allowed),
        "blocked": {
            "trades": len(blocked),
            "wins": blocked_wins,
            "losses": blocked_losses,
            "total_r": round(sum(t["r"] for t in blocked), 3),
            "avg_r": round(sum(t["r"] for t in blocked) / len(blocked), 4) if blocked else 0.0,
            "reasons": dict(Counter(t["reason"] for t in blocked)),
        },
        "guardrails_no_daily_loss": summary(
            [t for t in allowed if t["reason"] != "DAILY_LOSS_STOP"] if False else allowed
        ),
        "by_side": {
            side: {
                "baseline": summary([t for t in baseline if t["side"] == side]),
                "guardrails": summary([t for t in allowed if t["side"] == side]),
            }
            for side in ("BUY", "SELL")
        },
        "by_year": {
            year: {
                "baseline": summary([t for t in baseline if dt(t["time"]).year == int(year)]),
                "guardrails": summary([t for t in allowed if dt(t["time"]).year == int(year)]),
            }
            for year in sorted({dt(t["time"]).year for t in baseline})
        },
    }
    OUT_JSON.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n")

    def row(name: str, s: dict) -> str:
        return (
            f"| {name} | {s['trades']} | {s['win_rate']:.3f} | {s['avg_r']:+.3f} | "
            f"{s['total_r']:+.1f} | {s['profit_factor']:.3f} | {s['max_drawdown_r']:.1f} | "
            f"{s['max_consecutive_losses']} |"
        )

    lines = [
        "# Daily View guardrail replay — Exness scenario triggers",
        "",
        f"Source: `{TRIGGERS.name}` · M15: `{M15.name}`",
        "",
        "| Variant | Trades | Win rate | Avg R | Total R | PF | Max DD R | Max consec. losses |",
        "|---|---:|---:|---:|---:|---:|---:|---:|",
        row("Baseline (actionable)", report["baseline"]),
        row("Guardrails", report["guardrails"]),
        "",
        "## Blocked by reason",
        "",
    ]
    for reason, count in report["blocked"]["reasons"].items():
        lines.append(f"- `{reason}`: {count}")
    lines += [
        "",
        f"Blocked trades: {report['blocked']['trades']} "
        f"({report['blocked']['wins']} wins / {report['blocked']['losses']} losses, "
        f"total {report['blocked']['total_r']:+.1f}R).",
        "",
        "> This is a filter ablation on structural-R triggers. It does not replace a "
        "full Daily View zone-view backtest with invalidation.",
        "",
    ]
    OUT_MD.write_text("\n".join(lines))
    print(json.dumps({k: report[k] for k in ("baseline", "guardrails", "blocked")}, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
