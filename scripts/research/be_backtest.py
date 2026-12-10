#!/usr/bin/env python3
"""Pre-registered breakeven backtest for RSI50 Swing.

Thresholds: 0.70R, 0.75R, 0.80R. BE activates at the close of the bar that
first reaches the threshold; effective next bar. Primary rule: BE-first when
BE and TP1 are touched in the same bar after activation.
"""
from __future__ import annotations

import bisect
import json
from pathlib import Path

import daily_guardrails_replay as replay

ROOT = Path(__file__).resolve().parents[2]
DATA = ROOT / "rust-backend" / "data" / "backtest"
BASE = DATA / "rsi50_swing_levels_swing_sr_384.json"
M15 = DATA / "XAUUSDm_M15.jsonl"
OUT_JSON = DATA / "be_backtest_rsi50.json"
OUT_MD = DATA / "be_backtest_rsi50.md"
COST = 0.05
THRESHOLDS = [0.70, 0.75, 0.80]
MAX_BARS = 384


def simulate(
    trade: dict, threshold: float, be_first: bool, bars: list[dict], keys: list[int]
) -> tuple[float, str]:
    side = 1 if trade["direction"] == "BUY" else -1
    entry = float(trade["entry"])
    sl = float(trade["stop_loss"])
    tp1 = float(trade["take_profit_1"])
    tp2 = float(trade["take_profit_2"])
    risk = abs(float(trade.get("risk_points", entry - sl)))
    original = float(trade["net_r"])
    trigger_ms = replay.parse_ms(trade["trigger_at"])
    i = bisect.bisect_right(keys, trigger_ms)
    if i >= len(bars):
        return original, "NO_DATA"
    be_active = False
    mfe = 0.0
    for b in bars[i : i + MAX_BARS]:
        hit_sl = b["l"] <= sl if side == 1 else b["h"] >= sl
        hit_tp1 = b["h"] >= tp1 if side == 1 else b["l"] <= tp1
        hit_tp2 = b["h"] >= tp2 if side == 1 else b["l"] <= tp2
        hit_be = be_active and (b["l"] <= entry if side == 1 else b["h"] >= entry)
        if be_active and hit_be and (be_first or not hit_tp1):
            return -COST, "BE"
        if not be_active and hit_sl:
            return -1.0 - COST, "SL"
        if hit_tp1:
            return original, "TP1"
        if hit_tp2:
            return original, "TP2"
        if be_active and hit_be:
            return -COST, "BE"
        fav = (b["h"] - entry) * side if side == 1 else (entry - b["l"]) * side
        mfe = max(mfe, fav / risk)
        if mfe >= threshold:
            be_active = True
    return original, "TIMEOUT"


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


def main() -> None:
    trades = json.load(open(BASE))["trades"]
    bars = replay.load_m15()
    keys = [b["t"] for b in bars]
    base_items = [
        {"r": float(t["net_r"]), "time": replay.parse_ms(t["trigger_at"]), "side": t["direction"]}
        for t in trades
    ]
    report = {
        "source": str(BASE),
        "cost_r": COST,
        "thresholds": THRESHOLDS,
        "baseline": stats(base_items),
        "variants": {},
    }
    for threshold in THRESHOLDS:
        for be_first in (True, False):
            items = []
            reasons = {}
            for t in trades:
                r, reason = simulate(t, threshold, be_first, bars, keys)
                items.append(
                    {
                        "r": r,
                        "time": replay.parse_ms(t["trigger_at"]),
                        "side": t["direction"],
                        "reason": reason,
                    }
                )
                reasons[reason] = reasons.get(reason, 0) + 1
            s = stats(items)
            s["reasons"] = reasons
            s["delta_vs_baseline"] = round(s["total_r"] - report["baseline"]["total_r"], 3)
            report["variants"][f"{threshold:.2f}_{'be_first' if be_first else 'tp_first'}"] = s

    OUT_JSON.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n")
    md = [
        "# RSI50 breakeven backtest",
        "",
        f"Baseline: `{BASE.name}` · cost {COST}R · pre-registered thresholds 0.70/0.75/0.80R.",
        "",
        "| Variant | Trades | Win rate | Avg net R | Total R | PF | Max DD R | BE exits | Delta vs baseline |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    b = report["baseline"]
    md.append(f"| baseline | {b['trades']} | {b['win_rate']:.3f} | {b['avg_r']:+.3f} | {b['total_r']:+.1f} | {b['profit_factor']:.3f} | {b['max_drawdown_r']:.1f} | 0 | 0 |")
    for name, s in report["variants"].items():
        md.append(
            f"| {name} | {s['trades']} | {s['win_rate']:.3f} | {s['avg_r']:+.3f} | {s['total_r']:+.1f} | "
            f"{s['profit_factor']:.3f} | {s['max_drawdown_r']:.1f} | {s['reasons'].get('BE',0)} | {s['delta_vs_baseline']:+.1f} |"
        )
    md += ["", "> BE-first is the conservative primary rule; TP-first is a sensitivity check.", ""]
    OUT_MD.write_text("\n".join(md))
    print(json.dumps({k: report[k] for k in ("baseline", "variants")}, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
