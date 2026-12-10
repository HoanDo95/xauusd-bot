#!/usr/bin/env python3
"""Replay the Daily View zone rule on raw scenario triggers.

Rule: entry at the original trigger, SL20, TP1 +20 (50%, BE+1), TP2 from the
structural target clamped to 40..50, 96 M15 bars, SL first on the same bar.
This is research only: no AI/news/live-gate replay and no production change.

Example:
  python3 scripts/research/zone_rule_replay.py \
    --triggers rust-backend/data/backtest/exness_raw_triggers_v3.jsonl \
    --m15 rust-backend/data/backtest/XAUUSDm_M15.jsonl \
    --cost-usd 0.5 --out /tmp/zone_rule.json
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
from collections import defaultdict
from pathlib import Path

M15_MS = 15 * 60 * 1000
SL_POINTS = 20.0
TP1_POINTS = 20.0
TP2_MIN = 40.0
TP2_MAX = 50.0
MAX_BARS = 96


def parse_ts(value: str) -> int:
    return int(dt.datetime.fromisoformat(value.replace("Z", "+00:00")).timestamp() * 1000)


def load_m15(path: Path) -> tuple[list[dict], dict[int, int]]:
    bars: list[dict] = []
    with path.open() as handle:
        for line in handle:
            line = line.strip()
            if not line:
                continue
            bar = json.loads(line)
            bars.append(bar)
    bars.sort(key=lambda bar: bar["timestamp"])
    return bars, {bar["timestamp"]: index for index, bar in enumerate(bars)}


def stats(trades: list[dict]) -> dict:
    if not trades:
        return {"trades": 0}
    values = [trade["r"] for trade in trades]
    wins = sum(1 for value in values if value > 0)
    gross = sum(value for value in values if value > 0)
    loss = -sum(value for value in values if value < 0)
    equity = peak = drawdown = 0.0
    for value in values:
        equity += value
        peak = max(peak, equity)
        drawdown = max(drawdown, peak - equity)
    return {
        "trades": len(values),
        "win_rate": wins / len(values),
        "avg_r": sum(values) / len(values),
        "profit_factor": (gross / loss) if loss > 0 else None,
        "max_drawdown_r": drawdown,
        "total_r": sum(values),
    }


def simulate(trigger: dict, bars: list[dict], index: dict[int, int], cost_r: float) -> dict | None:
    close_ms = parse_ts(trigger["original_trigger_time"])
    start = index.get(close_ms - M15_MS)
    if start is None:
        return None
    side = 1 if trigger["direction"] == "BUY" else -1
    entry = float(trigger.get("original_entry") or trigger["entry"])
    stop = entry - SL_POINTS * side
    tp1 = entry + TP1_POINTS * side
    structural_tp2 = float(trigger.get("original_take_profit_2") or trigger["take_profit_2"])
    tp2_points = min(TP2_MAX, max(TP2_MIN, abs(structural_tp2 - entry)))
    tp2 = entry + tp2_points * side

    tp1_hit = False
    total = 0.0
    be = entry + 1.0 * side
    for bar in bars[start + 1 : start + 1 + MAX_BARS]:
        high, low = bar["high"], bar["low"]
        if not tp1_hit:
            if (side == 1 and low <= stop) or (side == -1 and high >= stop):
                total = -1.0
                break
            if (side == 1 and high >= tp1) or (side == -1 and low <= tp1):
                tp1_hit = True
                total += 0.5
                continue
        else:
            if (side == 1 and low <= be) or (side == -1 and high >= be):
                break
            if (side == 1 and high >= tp2) or (side == -1 and low <= tp2):
                total += 0.5 * (tp2_points / TP1_POINTS)
                break
    else:
        bar = bars[min(start + MAX_BARS, len(bars) - 1)]
        if tp1_hit:
            total += 0.5 * ((bar["close"] - entry) * side / TP1_POINTS)
        else:
            total = (bar["close"] - entry) * side / TP1_POINTS

    return {
        "trigger_time": trigger["original_trigger_time"],
        "scenario_id": trigger["scenario_id"],
        "direction": trigger["direction"],
        "r": total - cost_r,
    }


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--triggers", required=True)
    parser.add_argument("--m15", required=True)
    parser.add_argument("--cost-usd", type=float, default=0.5)
    parser.add_argument("--exclude", default="bullish_bounce")
    parser.add_argument("--out", default="/tmp/zone_rule_replay.json")
    args = parser.parse_args()

    bars, index = load_m15(Path(args.m15))
    excluded = {value.strip() for value in args.exclude.split(",") if value.strip()}
    triggers = []
    with Path(args.triggers).open() as handle:
        for line in handle:
            line = line.strip()
            if not line:
                continue
            trigger = json.loads(line)
            if trigger["scenario_id"] in excluded:
                continue
            triggers.append(trigger)

    cost_r = args.cost_usd / SL_POINTS
    trades = []
    for trigger in triggers:
        trade = simulate(trigger, bars, index, cost_r)
        if trade is not None:
            trades.append(trade)

    by_year: dict[str, list[dict]] = defaultdict(list)
    for trade in trades:
        by_year[trade["trigger_time"][:4]].append(trade)
    oos = [trade for trade in trades if trade["trigger_time"] >= "2025-01-01"]

    report = {
        "cost_usd": args.cost_usd,
        "cost_r": cost_r,
        "excluded": sorted(excluded),
        "overall": stats(trades),
        "oos_2025_2026": stats(oos),
        "by_year": {year: stats(rows) for year, rows in sorted(by_year.items())},
        "trades": trades,
    }
    Path(args.out).write_text(json.dumps(report, indent=2))
    print(json.dumps({k: report[k] for k in ("overall", "oos_2025_2026", "by_year")}, indent=2))


if __name__ == "__main__":
    main()
