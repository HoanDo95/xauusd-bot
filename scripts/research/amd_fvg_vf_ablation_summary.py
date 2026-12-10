#!/usr/bin/env python3
"""Summarize AMD-FVG-VF filter-ablation runs.

Usage:
  python3 scripts/research/amd_fvg_vf_ablation_summary.py \
    --glob 'rust-backend/data/backtest/amd_fvg_vf_ablate_*.json' \
    --out ../docs/AMD_FVG_VF_ABLATION_2026-12-04.md
"""
from __future__ import annotations

import argparse
import glob
import json
import os


def fmt(bucket, key="avg_r"):
    if not bucket or not bucket.get("n"):
        return "—"
    return f"{bucket[key]:+.3f}"


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--glob", default="rust-backend/data/backtest/amd_fvg_vf_ablate_*.json")
    p.add_argument("--out", default="")
    args = p.parse_args()

    rows = []
    for path in sorted(glob.glob(args.glob)):
        with open(path) as fh:
            r = json.load(fh)
        params = r.get("params", {})
        overall = r.get("overall", {})
        oos = r.get("oos", {})
        trimmed = r.get("oos_trimmed_5pct", {})
        vol = r.get("by_volatility", {})
        high = vol.get("high", {})
        low = vol.get("low", {})
        flags = []
        if params.get("score_mode") == "no":
            flags.append("no-score")
        if params.get("min_score") == 2:
            flags.append("score>=2")
        if params.get("ignore_components"):
            flags.append("ignore=" + ",".join(params["ignore_components"]))
        if params.get("ignore_counter"):
            flags.append("no-counter-penalty")
        if params.get("ignore_trend"):
            flags.append("no-trend")
        if params.get("ignore_risk_range"):
            flags.append("no-risk-range")
        if params.get("ignore_caps"):
            flags.append("no-caps")
        if params.get("no_fvg"):
            flags.append("no-fvg")
        if not flags:
            flags.append("baseline")
        trades = r.get("trades", [])
        gross = sum(t["gross_r"] for t in trades) / len(trades) if trades else 0.0
        oos_trades = [
            t
            for t in trades
            if t.get("created_ts", 0) >= 1735689600  # 2025-01-01 UTC
        ]
        oos_gross = (
            sum(t["gross_r"] for t in oos_trades) / len(oos_trades) if oos_trades else 0.0
        )
        rows.append(
            {
                "label": r.get("label", os.path.basename(path)),
                "flags": " · ".join(flags),
                "n": overall.get("n", 0),
                "gross": gross,
                "avg": overall.get("avg_r", 0.0),
                "pf": overall.get("pf", 0.0),
                "dd": overall.get("max_dd", 0.0),
                "oos_n": oos.get("n", 0),
                "oos_gross": oos_gross,
                "oos_avg": oos.get("avg_r", 0.0),
                "oos_pf": oos.get("pf", 0.0),
                "trim_avg": trimmed.get("avg_r", 0.0),
                "high": high.get("avg_r", 0.0),
                "low": low.get("avg_r", 0.0),
            }
        )

    lines = [
        "# AMD-FVG-VF — Filter Ablation",
        "",
        "Exploratory only; same data/cost/engine as the parent primary.",
        "Do not promote any row without a new pre-registration and forward data.",
        "",
        "| Variant | Relaxation | n | Gross R | Avg R | PF | DD | OOS n | OOS gross | OOS Avg R | OOS PF | OOS trim | High-vol | Low-vol |",
        "|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for r in rows:
        lines.append(
            f"| {r['label']} | {r['flags']} | {r['n']} | {r['gross']:+.3f} | {r['avg']:+.3f} | {r['pf']:.2f} | "
            f"{r['dd']:.1f} | {r['oos_n']} | {r['oos_gross']:+.3f} | {r['oos_avg']:+.3f} | {r['oos_pf']:.2f} | "
            f"{r['trim_avg']:+.3f} | {r['high']:+.3f} | {r['low']:+.3f} |"
        )
    lines += ["", "Research only. Not a live signal.", ""]
    text = "\n".join(lines)
    print(text)
    if args.out:
        with open(args.out, "w") as fh:
            fh.write(text)


if __name__ == "__main__":
    main()
