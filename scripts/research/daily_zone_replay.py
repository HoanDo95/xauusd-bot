#!/usr/bin/env python3
"""Replay the live Daily View zone levels (SL20/TP20/TP40-50) on the
scenario-engine trade set, using the same entries.

Compares:
  structural              — scenario-engine structural SL/TP (already costed)
  zone_no_invalidation    — live zone levels, no invalidation exit
  zone_invalidation       — live zone levels + M15 close back through entry

The invalidation level is proxied by the entry/trigger level; the live plan
uses the broken S/R level, which can be slightly different. This is a risk-model
ablation, not a full live replay.
"""
from __future__ import annotations

import bisect
import json
from datetime import datetime
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DATA = ROOT / "rust-backend" / "data" / "backtest"
SCEN = DATA / "scenarios_current_20261210.json"
M15 = DATA / "XAUUSDm_M15.jsonl"
OUT_JSON = DATA / "daily_zone_replay.json"
OUT_MD = DATA / "daily_zone_replay.md"
COST_R = 0.08
MAX_BARS = 384


def parse_ms(value: str) -> int:
    return int(datetime.fromisoformat(value.replace("Z", "+00:00")).timestamp() * 1000)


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
                    "h": float(r["high"]),
                    "l": float(r["low"]),
                    "c": float(r["close"]),
                }
            )
    bars.sort(key=lambda x: x["t"])
    return bars


def stats(trades: list[dict]) -> dict:
    n = len(trades)
    wins = sum(1 for t in trades if t["r"] > 0)
    total = sum(t["r"] for t in trades)
    gw = sum(t["r"] for t in trades if t["r"] > 0)
    gl = -sum(t["r"] for t in trades if t["r"] < 0)
    eq = peak = dd = 0.0
    for t in trades:
        eq += t["r"]
        peak = max(peak, eq)
        dd = max(dd, peak - eq)
    return {
        "trades": n,
        "wins": wins,
        "losses": n - wins,
        "win_rate": round(wins / n, 4) if n else 0.0,
        "total_r": round(total, 3),
        "avg_r": round(total / n, 4) if n else 0.0,
        "profit_factor": round(gw / gl, 3) if gl else (999.0 if gw else 0.0),
        "max_drawdown_r": round(dd, 2),
    }


def simulate(t: dict, bars: list[dict], keys: list[int], with_invalidation: bool) -> dict | None:
    side = 1 if t["direction"] == "BUY" else -1
    entry = float(t["entry"])
    fill_ms = parse_ms(t["fill_time"])
    i = bisect.bisect_right(keys, fill_ms)
    if i >= len(bars):
        return None
    tp2_dist = abs(float(t.get("take_profit_2", entry + side * 50.0)) - entry)
    tp2_dist = min(50.0, max(40.0, tp2_dist))
    sl = entry - side * 20.0
    tp1 = entry + side * 20.0
    tp2 = entry + side * tp2_dist
    runner_stop = entry + side * 1.0
    invalidation = t.get("invalidation_price")
    if invalidation is None:
        invalidation = entry
    else:
        invalidation = float(invalidation)
        if (side == 1 and invalidation >= entry) or (side == -1 and invalidation <= entry):
            invalidation = entry
    status = "ACTIVE"
    exit_r = None
    invalidated = False
    for b in bars[i : i + MAX_BARS]:
        hit_sl = b["l"] <= sl if side == 1 else b["h"] >= sl
        hit_tp1 = b["h"] >= tp1 if side == 1 else b["l"] <= tp1
        hit_tp2 = b["h"] >= tp2 if side == 1 else b["l"] <= tp2
        if status == "ACTIVE":
            if hit_sl:
                exit_r = -1.0
                break
            if hit_tp1:
                status = "TP1"
                continue
            if with_invalidation:
                crossed = b["c"] < invalidation if side == 1 else b["c"] > invalidation
                if crossed:
                    exit_r = (b["c"] - entry) * side / 20.0
                    invalidated = True
                    break
        if status == "TP1":
            runner_hit = b["l"] <= runner_stop if side == 1 else b["h"] >= runner_stop
            if runner_hit:
                exit_r = 1.0
                break
            if hit_tp2:
                exit_r = tp2_dist / 20.0
                break
    if exit_r is None:
        last = bars[min(i + MAX_BARS - 1, len(bars) - 1)]
        exit_r = (last["c"] - entry) * side / 20.0
    return {
        "r": exit_r - COST_R,
        "time": fill_ms,
        "side": t["direction"],
        "invalidation_exit": invalidated,
    }


def main() -> None:
    d = json.load(open(SCEN))
    source = d["variants"]["current"]["trades"]
    bars = load_m15()
    keys = [b["t"] for b in bars]
    structural = []
    zone_no_inv = []
    zone_inv = []
    for t in source:
        fill_ms = parse_ms(t["fill_time"])
        structural.append(
            {"r": float(t["r_multiple"]), "time": fill_ms, "side": t["direction"]}
        )
        a = simulate(t, bars, keys, False)
        b = simulate(t, bars, keys, True)
        if a:
            zone_no_inv.append(a)
        if b:
            zone_inv.append(b)

    report = {
        "source": str(SCEN),
        "note": "Same entries; structural R from scenario engine vs live zone SL20/TP20/TP40-50 with the scenario S/R invalidation.",
        "cost_r": COST_R,
        "structural": stats(sorted(structural, key=lambda x: x["time"])),
        "zone_no_invalidation": stats(sorted(zone_no_inv, key=lambda x: x["time"])),
        "zone_invalidation": stats(sorted(zone_inv, key=lambda x: x["time"])),
        "zone_invalidation_exits": sum(1 for t in zone_inv if t["invalidation_exit"]),
    }
    OUT_JSON.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n")

    md = [
        "# Daily View zone-view replay",
        "",
        f"Source: `{SCEN.name}` · same entries as the scenario `current` variant.",
        f"Cost: {COST_R}R per trade. Invalidation proxy: M15 close back through entry.",
        "",
        "| Variant | Trades | Win rate | Avg net R | Total R | PF | Max DD R |",
        "|---|---:|---:|---:|---:|---:|---:|",
    ]
    for name in ("structural", "zone_no_invalidation", "zone_invalidation"):
        s = report[name]
        md.append(
            f"| {name} | {s['trades']} | {s['win_rate']:.3f} | {s['avg_r']:+.3f} | "
            f"{s['total_r']:+.1f} | {s['profit_factor']:.3f} | {s['max_drawdown_r']:.1f} |"
        )
    md += [
        "",
        f"Invalidation exits: {report['zone_invalidation_exits']} / {report['zone_invalidation']['trades']}.",
        "",
        "> The invalidation level is proxied by entry; the live plan uses the broken",
        "> S/R level. This is a risk-model ablation, not a full live replay.",
        "",
    ]
    OUT_MD.write_text("\n".join(md))
    print(json.dumps(report, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
