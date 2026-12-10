#!/usr/bin/env python3
"""Daily zone + exact S/R invalidation + pre-TP1 breakeven.

Thresholds: 0.70R, 0.75R, 0.80R. BE activates at bar close; effective next bar.
"""
from __future__ import annotations

import bisect
import json
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DATA = ROOT / "rust-backend" / "data" / "backtest"
SCEN = DATA / "scenarios_current_20261210.json"
M15 = DATA / "XAUUSDm_M15.jsonl"
OUT_JSON = DATA / "daily_zone_be.json"
OUT_MD = DATA / "daily_zone_be.md"
COST = 0.08
THRESHOLDS = [0.70, 0.75, 0.80]
MAX_BARS = 384


def parse_ms(value: str) -> int:
    from datetime import datetime

    return int(datetime.fromisoformat(value.replace("Z", "+00:00")).timestamp() * 1000)


def load_m15() -> list[dict]:
    bars = []
    with M15.open() as fh:
        for line in fh:
            if not line.strip():
                continue
            r = json.loads(line)
            bars.append({"t": int(r["timestamp"]), "h": float(r["high"]), "l": float(r["low"]), "c": float(r["close"])})
    bars.sort(key=lambda x: x["t"])
    return bars


def stats(items: list[dict]) -> dict:
    n = len(items)
    total = sum(x["r"] for x in items)
    wins = sum(1 for x in items if x["r"] > 0)
    gw = sum(x["r"] for x in items if x["r"] > 0)
    gl = -sum(x["r"] for x in items if x["r"] < 0)
    eq = peak = dd = 0.0
    for x in sorted(items, key=lambda x: x["time"]):
        eq += x["r"]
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


def simulate(t: dict, bars: list[dict], keys: list[int], threshold: float | None) -> dict | None:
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
    be_active = False
    mfe = 0.0
    exit_r = None
    reason = "TIMEOUT"
    for b in bars[i : i + MAX_BARS]:
        hit_sl = b["l"] <= sl if side == 1 else b["h"] >= sl
        hit_tp1 = b["h"] >= tp1 if side == 1 else b["l"] <= tp1
        hit_tp2 = b["h"] >= tp2 if side == 1 else b["l"] <= tp2
        hit_be = be_active and (b["l"] <= entry if side == 1 else b["h"] >= entry)
        crossed_inv = b["c"] < invalidation if side == 1 else b["c"] > invalidation
        if status == "ACTIVE":
            if hit_sl:
                exit_r, reason = -1.0, "SL"
                break
            if hit_tp1:
                status = "TP1"
                continue
            if hit_be:
                exit_r, reason = 0.0, "BE"
                break
            if crossed_inv:
                exit_r, reason = (b["c"] - entry) * side / 20.0, "INVALIDATION"
                break
        if status == "TP1":
            runner_hit = b["l"] <= runner_stop if side == 1 else b["h"] >= runner_stop
            if runner_hit:
                exit_r, reason = 1.0, "TP1"
                break
            if hit_tp2:
                exit_r, reason = tp2_dist / 20.0, "TP2"
                break
        fav = (b["h"] - entry) * side if side == 1 else (entry - b["l"]) * side
        mfe = max(mfe, fav / 20.0)
        if threshold is not None and mfe >= threshold:
            be_active = True
    if exit_r is None:
        last = bars[min(i + MAX_BARS - 1, len(bars) - 1)]
        exit_r = (last["c"] - entry) * side / 20.0
    return {"r": exit_r - COST, "time": fill_ms, "side": t["direction"], "reason": reason}


def main() -> None:
    d = json.load(open(SCEN))
    source = d["variants"]["current"]["trades"]
    bars = load_m15()
    keys = [b["t"] for b in bars]
    report = {"source": str(SCEN), "cost_r": COST, "variants": {}}
    for threshold in [None, *THRESHOLDS]:
        items = [simulate(t, bars, keys, threshold) for t in source]
        items = [x for x in items if x]
        s = stats(items)
        s["reasons"] = {}
        for x in items:
            s["reasons"][x["reason"]] = s["reasons"].get(x["reason"], 0) + 1
        report["variants"][("baseline" if threshold is None else f"{threshold:.2f}")] = s
    OUT_JSON.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n")
    md = [
        "# Daily zone + invalidation + breakeven",
        "",
        f"Source: `{SCEN.name}` · cost {COST}R · exact S/R invalidation.",
        "",
        "| Variant | Trades | Win rate | Avg net R | Total R | PF | Max DD R | BE exits |",
        "|---|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for name, s in report["variants"].items():
        md.append(
            f"| {name} | {s['trades']} | {s['win_rate']:.3f} | {s['avg_r']:+.3f} | {s['total_r']:+.1f} | "
            f"{s['profit_factor']:.3f} | {s['max_drawdown_r']:.1f} | {s['reasons'].get('BE',0)} |"
        )
    OUT_MD.write_text("\n".join(md))
    print(json.dumps(report, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
