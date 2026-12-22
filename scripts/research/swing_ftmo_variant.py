#!/usr/bin/env python3
"""Research backtest for the FTMO 10K trial variant.

Takes an existing `htf_h4_d1` backtest trade log (Swing Live legacy analyzer),
re-simulates pre-registered SL/TP/management variants on the same M15 bars,
applies the FTMO guardrail overlay and reports R + fixed-0.05-lot USD metrics.

This script is offline research only: it never touches live state, config,
signals, notifications or quota.
"""
from __future__ import annotations

import argparse
import datetime as dt
import json
import math
from collections import Counter, defaultdict
from pathlib import Path

VN = dt.timezone(dt.timedelta(hours=7))
BAR_MS = 15 * 60 * 1000
LOT = 0.05
CONTRACT_OZ_PER_LOT = 100.0
USD_PER_PRICE_UNIT = LOT * CONTRACT_OZ_PER_LOT  # 0.05 lot => $5 per 1 price unit
START_BALANCE = 10_000.0
RISK07_USD_PER_R = 70.0

VARIANTS = [
    "baseline",
    "filter_struct_15_20",
    "clamp_15_20",
    "fixed_sl_15",
    "fixed_sl_20",
]
MANAGEMENTS = ["standard", "scale50_be"]
COSTS = [0.30, 0.50, 1.00]


def parse_ms(value: str) -> int:
    return int(dt.datetime.fromisoformat(value.replace("Z", "+00:00")).timestamp() * 1000)


def round2(value: float) -> float:
    return round(value + 1e-12, 2)


def utc_dt(ms: int) -> dt.datetime:
    return dt.datetime.fromtimestamp(ms / 1000.0, tz=dt.timezone.utc)


def vn_dt(ms: int) -> dt.datetime:
    return utc_dt(ms).astimezone(VN)


def _last_sunday(year: int, month: int) -> dt.date:
    d = dt.date(year, month, 31)
    while d.weekday() != 6:
        d -= dt.timedelta(days=1)
    return d


def _prague_dst_active(utc: dt.datetime) -> bool:
    """EU DST rule: last Sunday March 01:00 UTC -> last Sunday October 01:00 UTC."""
    start = dt.datetime.combine(_last_sunday(utc.year, 3), dt.time(1, 0), tzinfo=dt.timezone.utc)
    end = dt.datetime.combine(_last_sunday(utc.year, 10), dt.time(1, 0), tzinfo=dt.timezone.utc)
    return start <= utc < end


def prague_date(ms: int) -> str:
    utc = utc_dt(ms)
    offset = 2 if _prague_dst_active(utc) else 1
    return (utc + dt.timedelta(hours=offset)).date().isoformat()


def load_m15(path: Path) -> list[dict]:
    raw = path.read_text(encoding="utf-8")
    stripped = raw.lstrip()
    bars: list[dict] = []
    first_line = stripped.splitlines()[0] if stripped else ""
    is_jsonl = '"timestamp"' in first_line
    if not is_jsonl and stripped.startswith("{"):
        data = json.loads(raw)
        if "bars" in data:
            for b in data["bars"]:
                bars.append({"t": int(b["t"]) * 1000, "o": float(b["o"]), "h": float(b["h"]), "l": float(b["l"]), "c": float(b["c"])})
        elif "candles" in data:
            for b in data["candles"]:
                bars.append({"t": int(b["timestamp"]), "o": float(b["open"]), "h": float(b["high"]), "l": float(b["low"]), "c": float(b["close"])})
        else:
            raise ValueError(f"unrecognized JSON bars file: {path}")
    else:
        with path.open(encoding="utf-8") as fh:
            for line in fh:
                if not line.strip():
                    continue
                b = json.loads(line)
                bars.append({"t": int(b["timestamp"]), "o": float(b["open"]), "h": float(b["high"]), "l": float(b["low"]), "c": float(b["close"])})
    bars.sort(key=lambda x: x["t"])
    # Deduplicate timestamps defensively (keep last); report via manifest if duplicates exist.
    dedup = {}
    for b in bars:
        dedup[b["t"]] = b
    return [dedup[t] for t in sorted(dedup)]


def load_trade_log(path: Path, variant_name: str = "htf_h4_d1") -> list[dict]:
    data = json.loads(path.read_text(encoding="utf-8"))
    variants = data.get("variants")
    if not isinstance(variants, list):
        raise ValueError(f"unexpected backtest JSON format: {path}")
    for v in variants:
        if v.get("name") == variant_name:
            log = v.get("trade_log")
            if not isinstance(log, list):
                raise ValueError("variant has no trade_log")
            return log
    raise ValueError(f"variant {variant_name} not found in {path}")


def in_live_split_session(ms: int) -> bool:
    local = vn_dt(ms)
    if local.weekday() >= 5:
        return False
    hour = local.hour
    return (8 <= hour < 24) or (hour < 5)


def filter_session(trades: list[dict], mode: str) -> list[dict]:
    if mode == "all":
        return list(trades)
    if mode == "live_08_05":
        return [t for t in trades if in_live_split_session(int(t["entry_timestamp"]))]
    raise ValueError(f"unknown session mode: {mode}")


def build_levels(trade: dict, variant: str) -> dict | None:
    side = 1 if trade["signal_type"] == "BUY" else -1
    entry = float(trade["entry_price"])
    orig_sl = float(trade["stop_loss"])
    orig_risk = abs(entry - orig_sl)
    if orig_risk <= 1e-9:
        return None
    if variant == "baseline":
        sl = orig_sl
        tp1 = float(trade["take_profit_1"])
        tp2 = float(trade["take_profit_2"])
    elif variant == "filter_struct_15_20":
        if orig_risk < 15.0 - 1e-9 or orig_risk > 20.0 + 1e-9:
            return None
        sl = orig_sl
        tp1 = entry + side * 2.0 * orig_risk
        tp2 = entry + side * 3.0 * orig_risk
    elif variant == "clamp_15_20":
        d = min(max(orig_risk, 15.0), 20.0)
        sl = round2(entry - side * d)
        risk = abs(entry - sl)
        tp1 = round2(entry + side * 2.0 * risk)
        tp2 = round2(entry + side * 3.0 * risk)
    elif variant == "fixed_sl_15":
        d = 15.0
        sl = round2(entry - side * d)
        risk = abs(entry - sl)
        tp1 = round2(entry + side * 2.0 * risk)
        tp2 = round2(entry + side * 3.0 * risk)
    elif variant == "fixed_sl_20":
        d = 20.0
        sl = round2(entry - side * d)
        risk = abs(entry - sl)
        tp1 = round2(entry + side * 2.0 * risk)
        tp2 = round2(entry + side * 3.0 * risk)
    else:
        raise ValueError(f"unknown variant {variant}")
    risk = abs(entry - sl)
    if risk <= 1e-9:
        return None
    if side * (entry - sl) <= 0 or side * (tp1 - entry) <= 0 or side * (tp2 - tp1) <= 0:
        return None
    return {
        "side": side,
        "entry": entry,
        "sl": sl,
        "tp1": tp1,
        "tp2": tp2,
        "risk": risk,
        "tp1_r": abs(tp1 - entry) / risk,
        "tp2_r": abs(tp2 - entry) / risk,
    }


def _hit_stop(bar: dict, side: int, price: float) -> bool:
    return bar["l"] <= price if side == 1 else bar["h"] >= price


def _hit_target(bar: dict, side: int, price: float) -> bool:
    return bar["h"] >= price if side == 1 else bar["l"] <= price


def simulate_trade(
    bars: list[dict],
    entry_index: int,
    levels: dict,
    management: str,
    cost_usd: float,
) -> dict:
    side = levels["side"]
    entry = levels["entry"]
    sl = levels["sl"]
    tp1 = levels["tp1"]
    tp2 = levels["tp2"]
    risk = levels["risk"]
    tp1_r = levels["tp1_r"]
    tp2_r = levels["tp2_r"]
    cost_r = cost_usd / risk
    tp1_hit = False
    last_index = len(bars) - 1

    for i in range(entry_index + 1, len(bars)):
        bar = bars[i]
        if management == "standard":
            if _hit_stop(bar, side, sl):
                if tp1_hit:
                    gross_r, outcome, exit_price = tp1_r, "TP1", tp1
                else:
                    gross_r, outcome, exit_price = -1.0, "SL", sl
                return _make_result(levels, i, bar, outcome, gross_r, exit_price, cost_r)
            if _hit_target(bar, side, tp2):
                return _make_result(levels, i, bar, "TP2", tp2_r, tp2, cost_r)
            if _hit_target(bar, side, tp1):
                tp1_hit = True
        elif management == "scale50_be":
            current_stop = entry if tp1_hit else sl
            if _hit_stop(bar, side, current_stop):
                if tp1_hit:
                    gross_r, outcome, exit_price = 0.5 * tp1_r, "BE", entry
                else:
                    gross_r, outcome, exit_price = -1.0, "SL", sl
                return _make_result(levels, i, bar, outcome, gross_r, exit_price, cost_r)
            if not tp1_hit and _hit_target(bar, side, tp1):
                tp1_hit = True
            if tp1_hit and _hit_target(bar, side, tp2):
                return _make_result(levels, i, bar, "TP2", 0.5 * tp1_r + 0.5 * tp2_r, tp2, cost_r)
        else:
            raise ValueError(f"unknown management: {management}")

    # End of data.
    last_close = bars[last_index]["c"]
    close_r = side * (last_close - entry) / risk
    if management == "standard":
        if tp1_hit:
            return _make_result(levels, last_index, bars[last_index], "TP1", tp1_r, tp1, cost_r)
        return _make_result(levels, last_index, bars[last_index], "TIME_EXIT", close_r, last_close, cost_r)
    if tp1_hit:
        return _make_result(
            levels, last_index, bars[last_index], "TIME_EXIT", 0.5 * tp1_r + 0.5 * close_r, last_close, cost_r
        )
    return _make_result(levels, last_index, bars[last_index], "TIME_EXIT", close_r, last_close, cost_r)


def _make_result(levels: dict, exit_index: int, bar: dict, outcome: str, gross_r: float, exit_price: float, cost_r: float) -> dict:
    return {
        "side": levels["side"],
        "entry": levels["entry"],
        "sl": levels["sl"],
        "tp1": levels["tp1"],
        "tp2": levels["tp2"],
        "risk_distance": levels["risk"],
        "tp1_r": levels["tp1_r"],
        "tp2_r": levels["tp2_r"],
        "exit_index": exit_index,
        "exit_ts": int(bar["t"]),
        "exit_bar_close_ts": int(bar["t"]) + BAR_MS,
        "exit_price": exit_price,
        "outcome": outcome,
        "gross_r": gross_r,
        "cost_r": cost_r,
        "net_r": gross_r - cost_r,
    }


def apply_overlay(trades: list[dict]) -> tuple[list[dict], dict]:
    """Apply FTMO guardrail overlay on simulated trades (chronological by entry)."""
    accepted: list[dict] = []
    blocked = Counter()
    accepted_today = defaultdict(int)
    risk_today = defaultdict(float)
    last_accepted_entry: dict[int, int] = {}
    open_until = 0
    for t in sorted(trades, key=lambda x: (x["entry_ts"], x["entry_ts"])):
        decision_ts = int(t["entry_ts"]) + BAR_MS
        entry_day = prague_date(decision_ts)
        # 1) max concurrent 1
        if open_until > decision_ts:
            blocked["concurrent"] += 1
            continue
        # 2) daily realized loss <= -2.0R (Prague day of exits)
        realized_today = sum(
            a["net_r"]
            for a in accepted
            if prague_date(int(a["exit_bar_close_ts"])) == entry_day
            and int(a["exit_bar_close_ts"]) <= decision_ts
        )
        if realized_today <= -2.0 + 1e-9:
            blocked["daily_loss"] += 1
            continue
        # 3) quota 3 accepted signals/day
        if accepted_today[entry_day] >= 3:
            blocked["quota"] += 1
            continue
        # 4) same-direction cooldown 60m
        prev_same = last_accepted_entry.get(t["side"])
        if prev_same is not None and decision_ts - prev_same < 60 * 60 * 1000:
            blocked["cooldown"] += 1
            continue
        # 5) max daily risk 3.0% (fixed 0.05 lot risk)
        risk_pct = t["risk_distance"] * USD_PER_PRICE_UNIT / START_BALANCE * 100.0
        if risk_today[entry_day] + risk_pct > 3.0 + 1e-9:
            blocked["risk_budget"] += 1
            continue
        accepted.append(t)
        accepted_today[entry_day] += 1
        risk_today[entry_day] += risk_pct
        last_accepted_entry[t["side"]] = decision_ts
        open_until = int(t["exit_bar_close_ts"])
    return accepted, dict(blocked)


def _basic_metrics(trades: list[dict]) -> dict:
    n = len(trades)
    if n == 0:
        return {
            "trades": 0,
            "wins": 0,
            "losses": 0,
            "breakeven": 0,
            "win_rate": None,
            "net_r": 0.0,
            "avg_r": None,
            "profit_factor": None,
            "max_drawdown_r": 0.0,
            "gross_profit_r": 0.0,
            "gross_loss_r": 0.0,
        }
    ordered = sorted(trades, key=lambda x: (x["exit_bar_close_ts"], x["entry_ts"]))
    rs = [t["net_r"] for t in ordered]
    wins = [r for r in rs if r > 0]
    losses = [r for r in rs if r < 0]
    be = n - len(wins) - len(losses)
    gp = sum(wins)
    gl = sum(losses)
    pf = gp / abs(gl) if gl < 0 else (None if gp > 0 else 0.0)
    eq = peak = dd = 0.0
    for r in rs:
        eq += r
        peak = max(peak, eq)
        dd = max(dd, peak - eq)
    return {
        "trades": n,
        "wins": len(wins),
        "losses": len(losses),
        "breakeven": be,
        "win_rate": len(wins) / n,
        "net_r": sum(rs),
        "avg_r": sum(rs) / n,
        "profit_factor": pf,
        "max_drawdown_r": dd,
        "gross_profit_r": gp,
        "gross_loss_r": gl,
    }


def _year_of(trade: dict) -> int:
    return utc_dt(int(trade["entry_ts"])).year


def _side_name(side: int) -> str:
    return "BUY" if side == 1 else "SELL"


def full_metrics(trades: list[dict]) -> dict:
    base = _basic_metrics(trades)
    ordered = sorted(trades, key=lambda x: (x["exit_bar_close_ts"], x["entry_ts"]))
    # Fixed 0.05 lot USD equity curve (ordered by close).
    equity = START_BALANCE
    peak = START_BALANCE
    max_dd_usd = 0.0
    daily_usd = defaultdict(float)
    daily_r = defaultdict(float)
    trade_dollars = []
    for t in ordered:
        usd = t["net_r"] * t["risk_distance"] * USD_PER_PRICE_UNIT
        trade_dollars.append(usd)
        equity += usd
        peak = max(peak, equity)
        max_dd_usd = max(max_dd_usd, peak - equity)
        day = prague_date(int(t["exit_bar_close_ts"]))
        daily_usd[day] += usd
        daily_r[day] += t["net_r"]
    worst_day_usd = min(daily_usd.values()) if daily_usd else 0.0
    worst_day_r = min(daily_r.values()) if daily_r else 0.0
    daily_breach_days = sum(1 for v in daily_usd.values() if v <= -500.0 + 1e-9)
    max_loss_breach = max_dd_usd >= 1000.0 - 1e-9 or equity <= 9000.0 + 1e-9
    risks_pct = [t["risk_distance"] * USD_PER_PRICE_UNIT / START_BALANCE * 100.0 for t in trades]

    years = {}
    for y in sorted({_year_of(t) for t in trades}):
        years[str(y)] = _basic_metrics([t for t in trades if _year_of(t) == y])
    sides = {}
    for side in (1, -1):
        sides[_side_name(side)] = _basic_metrics([t for t in trades if t["side"] == side])
    exits = {}
    for t in trades:
        ex = exits.setdefault(t["outcome"], {"trades": 0, "net_r": 0.0, "avg_r": 0.0})
        ex["trades"] += 1
        ex["net_r"] += t["net_r"]
    for ex in exits.values():
        ex["avg_r"] = ex["net_r"] / ex["trades"] if ex["trades"] else 0.0

    base.update(
        {
            "final_balance_005": equity,
            "return_pct_005": (equity - START_BALANCE) / START_BALANCE * 100.0,
            "max_drawdown_usd_005": max_dd_usd,
            "max_drawdown_pct_005": max_dd_usd / START_BALANCE * 100.0,
            "worst_day_usd_005": worst_day_usd,
            "worst_day_pct_005": worst_day_usd / START_BALANCE * 100.0,
            "worst_day_r": worst_day_r,
            "ftmo_daily_breach_days_005": daily_breach_days,
            "ftmo_max_loss_breach_005": bool(max_loss_breach),
            "avg_risk_pct_005": (sum(risks_pct) / len(risks_pct)) if risks_pct else None,
            "max_risk_pct_005": max(risks_pct) if risks_pct else None,
            "final_balance_risk07": START_BALANCE + base["net_r"] * RISK07_USD_PER_R,
            "return_pct_risk07": base["net_r"] * RISK07_USD_PER_R / START_BALANCE * 100.0,
            "max_drawdown_usd_risk07": base["max_drawdown_r"] * RISK07_USD_PER_R,
            "max_drawdown_pct_risk07": base["max_drawdown_r"] * RISK07_USD_PER_R / START_BALANCE * 100.0,
            "worst_day_usd_risk07": worst_day_r * RISK07_USD_PER_R,
            "years": years,
            "sides": sides,
            "exit_reasons": exits,
        }
    )
    return base


def simulate_dataset(
    label: str,
    trade_log_path: Path,
    m15_path: Path,
    session_mode: str,
    holdout_start_ms: int | None = None,
    costs: list[float] | None = None,
) -> dict:
    if costs is None:
        costs = COSTS
    bars = load_m15(m15_path)
    bar_index = {b["t"]: i for i, b in enumerate(bars)}
    raw_log = load_trade_log(trade_log_path)
    trades = filter_session(raw_log, session_mode)
    # Attach entry timestamp/index.
    for t in trades:
        entry_ts = int(t.get("entry_timestamp", t.get("signal_timestamp")))
        t["_entry_ts"] = entry_ts
        t["_entry_index"] = bar_index.get(entry_ts)
        if t["_entry_index"] is None:
            raise ValueError(f"entry timestamp {entry_ts} not found in M15 bars for {label}")
        t["_signal_type"] = t["signal_type"]

    results = {"input_trades": len(raw_log), "session_filtered_trades": len(trades), "variants": {}}

    for variant in VARIANTS:
        variant_trades = []
        filtered_out = 0
        for t in trades:
            levels = build_levels(t, variant)
            if levels is None:
                filtered_out += 1
                continue
            variant_trades.append((t, levels))
        mgmt_results = {}
        for management in MANAGEMENTS:
            cost_results = {}
            for cost_usd in costs:
                raw_sim = []
                for t, levels in variant_trades:
                    res = simulate_trade(bars, t["_entry_index"], levels, management, cost_usd)
                    res["entry_ts"] = int(t["_entry_ts"])
                    res["entry_index"] = int(t["_entry_index"])
                    res["signal_type"] = t["signal_type"]
                    res["trigger_type"] = t.get("outcome", "")
                    raw_sim.append(res)
                raw_sim.sort(key=lambda x: (x["entry_ts"], x["exit_ts"]))
                guarded, blocked = apply_overlay(raw_sim)
                cell = {
                    "raw": full_metrics(raw_sim),
                    "guarded": full_metrics(guarded),
                    "blocked": blocked,
                }
                if holdout_start_ms is not None:
                    cell["holdout_guarded"] = full_metrics(
                        [t for t in guarded if int(t["entry_ts"]) >= holdout_start_ms]
                    )
                    cell["holdout_raw"] = full_metrics(
                        [t for t in raw_sim if int(t["entry_ts"]) >= holdout_start_ms]
                    )
                cost_results[f"{cost_usd:.2f}"] = cell
            mgmt_results[management] = cost_results
        results["variants"][variant] = {
            "input_signals": len(trades),
            "rejected_by_variant": filtered_out,
            "management": mgmt_results,
        }
    return results


def parity_check(trade_log_path: Path, m15_path: Path, session_mode: str, cost_usd: float = 0.30) -> dict:
    """Check that baseline standard simulation reproduces the original trade log."""
    bars = load_m15(m15_path)
    bar_index = {b["t"]: i for i, b in enumerate(bars)}
    raw_log = load_trade_log(trade_log_path)
    trades = filter_session(raw_log, session_mode)
    checked = 0
    mismatches = []
    max_r_diff = 0.0
    for t in trades:
        entry_ts = int(t["entry_timestamp"])
        idx = bar_index.get(entry_ts)
        if idx is None:
            mismatches.append({"entry_ts": entry_ts, "reason": "missing_bar"})
            continue
        levels = build_levels(t, "baseline")
        if levels is None:
            mismatches.append({"entry_ts": entry_ts, "reason": "invalid_levels"})
            continue
        sim = simulate_trade(bars, idx, levels, "standard", cost_usd)
        checked += 1
        diff = abs(sim["net_r"] - float(t["net_r_multiple"]))
        max_r_diff = max(max_r_diff, diff)
        if sim["outcome"] != t["outcome"] or diff > 0.01:
            mismatches.append(
                {
                    "entry_ts": entry_ts,
                    "expected_outcome": t["outcome"],
                    "sim_outcome": sim["outcome"],
                    "expected_net_r": t["net_r_multiple"],
                    "sim_net_r": sim["net_r"],
                    "diff": diff,
                }
            )
    return {
        "checked": checked,
        "mismatches": len(mismatches),
        "max_abs_net_r_diff": max_r_diff,
        "examples": mismatches[:5],
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--dataset",
        action="append",
        required=True,
        help="label|trade_log_json|m15_path|session_mode(live_08_05|all)",
    )
    parser.add_argument("--out-json", required=True)
    parser.add_argument("--parity", action="store_true", help="Run baseline parity check for each dataset")
    parser.add_argument(
        "--holdout-start",
        default=None,
        help="UTC date YYYY-MM-DD for unseen holdout split (optional)",
    )
    parser.add_argument(
        "--costs",
        default="0.30,0.50,1.00",
        help="comma separated USD/oz cost levels (default: 0.30,0.50,1.00)",
    )
    args = parser.parse_args()
    costs = [float(x) for x in args.costs.split(",") if x.strip()]
    holdout_start_ms = None
    if args.holdout_start:
        d = dt.date.fromisoformat(args.holdout_start)
        holdout_start_ms = int(dt.datetime(d.year, d.month, d.day, tzinfo=dt.timezone.utc).timestamp() * 1000)

    datasets = []
    for spec in args.dataset:
        parts = spec.split("|")
        if len(parts) != 4:
            raise SystemExit(f"bad --dataset spec: {spec}")
        label, trade_json, m15_path, session_mode = parts
        datasets.append((label, Path(trade_json), Path(m15_path), session_mode))

    payload = {
        "generated_at": dt.datetime.now(dt.timezone.utc).isoformat(),
        "lot": LOT,
        "usd_per_price_unit": USD_PER_PRICE_UNIT,
        "start_balance": START_BALANCE,
        "variants": VARIANTS,
        "managements": MANAGEMENTS,
        "costs_usd_per_oz": costs,
        "holdout_start": args.holdout_start,
        "datasets": {},
    }
    for label, trade_json, m15_path, session_mode in datasets:
        print(f"=== dataset {label}: {trade_json.name} | {m15_path.name} | {session_mode}")
        payload["datasets"][label] = {
            "trade_log": str(trade_json),
            "m15": str(m15_path),
            "session_mode": session_mode,
        }
        if args.parity:
            parity = parity_check(trade_json, m15_path, session_mode)
            payload["datasets"][label]["parity"] = parity
            print(f"  parity checked={parity['checked']} mismatches={parity['mismatches']} max_abs_net_r_diff={parity['max_abs_net_r_diff']:.6f}")
            if parity["mismatches"]:
                print("  parity examples:", json.dumps(parity["examples"][:2]))
        payload["datasets"][label]["results"] = simulate_dataset(
            label, trade_json, m15_path, session_mode, holdout_start_ms, costs
        )
        # Compact console summary.
        for variant in VARIANTS:
            v = payload["datasets"][label]["results"]["variants"][variant]
            for management in MANAGEMENTS:
                g = v["management"][management]["0.30"]["guarded"]
                s = v["management"][management]["0.50"]["guarded"]
                print(
                    f"  {variant:18s} {management:10s} n={g['trades']:3d} wr={(g['win_rate'] or 0)*100:5.1f}% "
                    f"netR={g['net_r']:+7.2f} PF={(g['profit_factor'] or 0):.2f} DD_R={g['max_drawdown_r']:5.2f} "
                    f"$={g['final_balance_005']-START_BALANCE:+8.2f} DD%={g['max_drawdown_pct_005']:5.2f} | "
                    f"stress netR={s['net_r']:+7.2f} PF={(s['profit_factor'] or 0):.2f} DD%={s['max_drawdown_pct_005']:5.2f}"
                )
    out = Path(args.out_json)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(payload, indent=2, ensure_ascii=False), encoding="utf-8")
    print(f"saved {out} ({out.stat().st_size} bytes)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
