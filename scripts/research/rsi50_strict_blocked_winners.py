#!/usr/bin/env python3
"""Pure-filter analysis of the RSI50 strict H4/H1 rule on the baseline trades.

Baseline: rsi50_swing_levels_swing_sr_384.json (regime none).
Rule: SELL blocked when H4 != BEARISH and H1 == BULLISH; BUY blocked when
H4 != BULLISH and H1 == BEARISH. This is the live strict filter.
"""
from __future__ import annotations

import json
from collections import defaultdict
from datetime import datetime
from pathlib import Path

import daily_guardrails_replay as replay

ROOT = Path(__file__).resolve().parents[2]
DATA = ROOT / "rust-backend" / "data" / "backtest"
BASE = DATA / "rsi50_swing_levels_swing_sr_384.json"
M15 = DATA / "XAUUSDm_M15.jsonl"
OUT_JSON = DATA / "rsi50_strict_blocked_winners.json"
OUT_MD = DATA / "rsi50_strict_blocked_winners.md"


def main() -> None:
    base = json.load(open(BASE))["trades"]
    bars = replay.load_m15()
    h1 = replay.ema_bias(replay.resample(bars, 3600))
    h4 = replay.ema_bias(replay.resample(bars, 4 * 3600))

    rows = []
    for t in base:
        ts = replay.parse_ms(t["trigger_at"])
        side = t["direction"]
        h1b = replay.bias_at(h1, ts)
        h4b = replay.bias_at(h4, ts)
        blocked = (
            (side == "SELL" and h4b != "BEARISH" and h1b == "BULLISH")
            or (side == "BUY" and h4b != "BULLISH" and h1b == "BEARISH")
        )
        rows.append(
            {
                "year": t["trigger_at"][:4],
                "side": side,
                "h1": h1b,
                "h4": h4b,
                "blocked": blocked,
                "r": float(t["net_r"]),
                "win": float(t["net_r"]) > 0,
            }
        )

    def summary(items):
        n = len(items)
        wins = sum(1 for x in items if x["win"])
        total = sum(x["r"] for x in items)
        gw = sum(x["r"] for x in items if x["r"] > 0)
        gl = -sum(x["r"] for x in items if x["r"] < 0)
        return {
            "trades": n,
            "wins": wins,
            "losses": n - wins,
            "win_rate": round(wins / n, 4) if n else 0.0,
            "total_r": round(total, 3),
            "avg_r": round(total / n, 4) if n else 0.0,
            "profit_factor": round(gw / gl, 3) if gl else (999.0 if gw else 0.0),
        }

    blocked = [x for x in rows if x["blocked"]]
    allowed = [x for x in rows if not x["blocked"]]
    by_year = {}
    for year in sorted({x["year"] for x in rows}):
        by_year[year] = {
            "blocked": summary([x for x in blocked if x["year"] == year]),
            "allowed": summary([x for x in allowed if x["year"] == year]),
        }
    by_regime = defaultdict(lambda: {"blocked": [], "allowed": []})
    for x in rows:
        key = f"H4={x['h4']}|H1={x['h1']}"
        by_regime[key]["blocked" if x["blocked"] else "allowed"].append(x)

    report = {
        "source": str(BASE),
        "rule": "SELL blocked when H4 != BEARISH and H1 == BULLISH; BUY mirror.",
        "baseline": summary(rows),
        "allowed": summary(allowed),
        "blocked": summary(blocked),
        "by_year": by_year,
        "by_regime": {
            k: {"blocked": summary(v["blocked"]), "allowed": summary(v["allowed"])}
            for k, v in sorted(by_regime.items())
        },
    }
    OUT_JSON.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n")

    lines = [
        "# RSI50 strict filter — blocked winners analysis",
        "",
        f"Baseline: `{BASE.name}` · {report['baseline']['trades']} trades.",
        "",
        "| Set | Trades | Wins | Losses | Win rate | Avg R | Total R | PF |",
        "|---|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for name in ("baseline", "allowed", "blocked"):
        s = report[name]
        lines.append(
            f"| {name} | {s['trades']} | {s['wins']} | {s['losses']} | {s['win_rate']:.3f} | "
            f"{s['avg_r']:+.3f} | {s['total_r']:+.1f} | {s['profit_factor']:.3f} |"
        )
    lines += ["", "## By year", "", "| Year | Blocked n / wins / R | Allowed n / wins / R |", "|---|---|---|"]
    for year, v in by_year.items():
        b, a = v["blocked"], v["allowed"]
        lines.append(f"| {year} | {b['trades']} / {b['wins']} / {b['total_r']:+.1f} | {a['trades']} / {a['wins']} / {a['total_r']:+.1f} |")
    lines += ["", "## Blocked by H4/H1 regime", "", "| Regime | Blocked n / wins / R | Allowed n / wins / R |", "|---|---|---|"]
    for key, v in report["by_regime"].items():
        b, a = v["blocked"], v["allowed"]
        if b["trades"]:
            lines.append(f"| {key} | {b['trades']} / {b['wins']} / {b['total_r']:+.1f} | {a['trades']} / {a['wins']} / {a['total_r']:+.1f} |")
    OUT_MD.write_text("\n".join(lines))
    print(json.dumps({k: report[k] for k in ("baseline", "allowed", "blocked")}, ensure_ascii=False, indent=2))
    print("blocked by year:", {y: v["blocked"]["total_r"] for y, v in by_year.items()})


if __name__ == "__main__":
    main()
