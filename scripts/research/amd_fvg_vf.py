#!/usr/bin/env python3
"""AMD-FVG-VF research backtest (pre-registered 2026-12-04).

Rules: docs/AMD-FVG-VF.md v2.
Pre-registration: docs/codexminimal/research/2026-12-04-amd-fvg-vf-preregistration.md

Research only. No live code, Telegram, signal or quota. The output is a
journal of hypothetical trades and rejection diagnostics.

Usage:
  python3 scripts/research/amd_fvg_vf.py \
    --input rust-backend/data/backtest/XAUUSDm_M5.json \
    --start 2022-08-25 --end 2026-11-16 --cost-usd 1.0
"""
from __future__ import annotations

import argparse
import bisect
import json
import math
from collections import Counter, defaultdict
from datetime import datetime, timezone
from zoneinfo import ZoneInfo

VN = ZoneInfo("Asia/Ho_Chi_Minh")
LONDON = ZoneInfo("Europe/London")
NEW_YORK = ZoneInfo("America/New_York")

M5 = 300
M15 = 900
H1 = 3600
D1 = 86400

# ---------------------------------------------------------------------------
# Fixed v2 defaults (docs/AMD-FVG-VF.md section 12)
# ---------------------------------------------------------------------------
ATR_PERIOD = 14
ADR_PERIOD = 14
SPREAD_P90_PROXY = 0.35

ASIA_RANGE_MAX_ADR = 0.45
TREND_DAY_MOVE_ADR = 0.80
VP_TICK_MIN = 0.50
VP_SMOOTH_BINS = 3
VP_VALUE_AREA = 0.70
VP_HVN_RATIO = 1.5
VP_LVN_RATIO = 0.4
VP_NAKED_POC_DAYS = 5

SWEEP_MIN_PEN_ATR_M15 = 0.10
SWEEP_MAX_PEN_ATR_H1 = 1.0
SWEEP_RECLAIM_BARS = 6
SWEEP_TOL_ATR_M15 = 0.35
SWEEP_TOL_MIN_ABS = 1.5

MSS_FRACTAL_N = 2
MSS_SWING_MIN_AMP_ATR_M5 = 0.5
MSS_REF_LOOKBACK = 30
MSS_DISP_BODY_ATR_M5 = 0.8
MSS_TIMEOUT_BARS = 18

FVG_MIN_GAP_ATR_M15 = 0.15
FVG_C2_BODY_ATR_M5 = 1.0
FVG_C2_BODY_RATIO = 0.6
FVG_TTL_BARS = 24
ENTRY_RATIO = 0.5
FILL_PENETRATION = 0.10
FVG_FALLBACK_MSS_RETEST = True

RISK_SL_ATR_M15 = 0.25
RISK_SL_SPREAD_MULT = 2.0
RISK_SL_MIN = 1.0
RISK_MIN_ATR_M15 = 0.6
RISK_MAX_ATR_H1 = 1.5
RR_MIN = 1.5
TP2_RR = 2.5
ROOM_MAX_ADR = 0.8
BE_TRIGGER_R = 1.0
TIME_STOP_BARS_M15 = 12
MAX_HOLD_BARS = 96

SCORE_MIN = 3
SCORE_MIN_COUNTER = 4
PRIME_MINUTES = 90

CAPS_PER_WINDOW = 2
CAPS_PER_DAY = 4
COOLDOWN_AFTER_SL_MIN = 60
MAX_CONSECUTIVE_LOSSES = 3
DAILY_LOSS_LIMIT_R = 3.0

# H1 swing/bias
H1_FRACTAL_N = 3
H1_SWING_MIN_AMP_ATR = 0.5
H1_SWING_LOOKBACK = 100


def parse_args():
    p = argparse.ArgumentParser()
    p.add_argument("--input", default="rust-backend/data/backtest/XAUUSDm_M5.json")
    p.add_argument("--start", default="2022-08-25")
    p.add_argument("--end", default="2026-11-16")
    p.add_argument("--cost-usd", type=float, default=1.0)
    p.add_argument("--side", choices=["both", "buy", "sell"], default="both")
    p.add_argument("--session", choices=["both", "london", "ny"], default="both")
    p.add_argument("--min-score", type=int, default=SCORE_MIN)
    p.add_argument("--counter-score", type=int, default=SCORE_MIN_COUNTER)
    p.add_argument("--rr-min", type=float, default=RR_MIN)
    p.add_argument("--entry-ratio", type=float, default=ENTRY_RATIO)
    p.add_argument("--no-vp", action="store_true")
    p.add_argument("--no-fallback", action="store_true")
    p.add_argument("--no-fvg", action="store_true")
    p.add_argument("--score-mode", choices=["full", "no"], default="full")
    p.add_argument(
        "--ignore-component",
        action="append",
        choices=["vp", "htf", "major", "bias", "prime"],
        default=[],
        help="Ablate a confluence component by treating it as always true.",
    )
    p.add_argument("--ignore-counter", action="store_true")
    p.add_argument("--ignore-trend", action="store_true")
    p.add_argument("--ignore-risk-range", action="store_true")
    p.add_argument("--ignore-caps", action="store_true")
    p.add_argument("--label", default="primary")
    p.add_argument("--out", default="")
    return p.parse_args()


def parse_day(value: str) -> int:
    return int(datetime.strptime(value, "%Y-%m-%d").replace(tzinfo=timezone.utc).timestamp())


def utc_date(ts: int):
    return datetime.fromtimestamp(ts, tz=timezone.utc).date()


def day_start_ts(value) -> int:
    return int(datetime(value.year, value.month, value.day, tzinfo=timezone.utc).timestamp())


def load_bars(path: str):
    with open(path) as fh:
        data = json.load(fh)
    bars = data["bars"] if isinstance(data, dict) else data
    out = [
        {
            "t": int(b["t"]),
            "o": float(b["o"]),
            "h": float(b["h"]),
            "l": float(b["l"]),
            "c": float(b["c"]),
            "v": float(b.get("v", 0.0)),
        }
        for b in bars
    ]
    out.sort(key=lambda b: b["t"])
    return out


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


def atr_series(bars):
    trs = []
    for i, b in enumerate(bars):
        if i == 0:
            trs.append(b["h"] - b["l"])
        else:
            pc = bars[i - 1]["c"]
            trs.append(max(b["h"] - b["l"], abs(b["h"] - pc), abs(b["l"] - pc)))
    out = []
    for i in range(len(bars)):
        start = max(0, i - ATR_PERIOD + 1)
        window = trs[start : i + 1]
        out.append(sum(window) / len(window) if window else 0.0)
    return out


def body(b):
    return abs(b["c"] - b["o"])


def candle_range(b):
    return max(b["h"] - b["l"], 1e-9)


# ---------------------------------------------------------------------------
# Trading day, sessions and pools
# ---------------------------------------------------------------------------
def trading_window(day) -> tuple[int, int]:
    """07:00 VN -> 05:00 VN = 00:00 -> 22:00 UTC on the same UTC date."""
    start = day_start_ts(day)
    return start, start + 22 * 3600


def london_open_utc(day) -> int:
    local = datetime(day.year, day.month, day.day, 8, 0, tzinfo=LONDON)
    return int(local.astimezone(timezone.utc).timestamp())


def london_watch_bounds(day):
    start = datetime(day.year, day.month, day.day, 7, 30, tzinfo=LONDON)
    end = datetime(day.year, day.month, day.day, 11, 0, tzinfo=LONDON)
    return int(start.astimezone(timezone.utc).timestamp()), int(end.astimezone(timezone.utc).timestamp())


def ny_watch_bounds(day):
    start = datetime(day.year, day.month, day.day, 7, 30, tzinfo=NEW_YORK)
    end = datetime(day.year, day.month, day.day, 11, 30, tzinfo=NEW_YORK)
    return int(start.astimezone(timezone.utc).timestamp()), int(end.astimezone(timezone.utc).timestamp())


def session_window(close_ts: int):
    dt = datetime.fromtimestamp(close_ts, tz=timezone.utc)
    ld = dt.astimezone(LONDON)
    if ld.weekday() < 5:
        start, end = london_watch_bounds(ld.date())
        if start <= close_ts < end:
            return "LONDON", start, ld.date()
    nd = dt.astimezone(NEW_YORK)
    if nd.weekday() < 5:
        start, end = ny_watch_bounds(nd.date())
        if start <= close_ts < end:
            return "NEW_YORK", start, nd.date()
    return None, None, None


def in_prime_window(window_start: int, confirm_ts: int) -> bool:
    return confirm_ts - window_start <= PRIME_MINUTES * 60


# ---------------------------------------------------------------------------
# Volume profile (M5 tick-volume proxy, triangular kernel)
# ---------------------------------------------------------------------------
def build_volume_profile(bars, start_idx: int, end_idx: int, tick_size: float):
    """Profile for bars[start_idx:end_idx] (end exclusive)."""
    if end_idx - start_idx < 10:
        return None
    highs = [bars[i]["h"] for i in range(start_idx, end_idx)]
    lows = [bars[i]["l"] for i in range(start_idx, end_idx)]
    hi = max(highs)
    lo = min(lows)
    if not math.isfinite(hi) or not math.isfinite(lo) or hi <= lo:
        return None
    span = hi - lo
    tick = max(float(tick_size), 0.01)
    nbins = max(1, min(600, int(span / tick) + 1))
    width = span / nbins
    buckets = [0.0] * nbins
    for i in range(start_idx, end_idx):
        b = bars[i]
        vol = b["v"]
        if vol <= 0:
            continue
        typical = (b["h"] + b["l"] + b["c"]) / 3.0
        first = max(0, min(nbins - 1, int((b["l"] - lo) / width)))
        last = max(0, min(nbins - 1, int((b["h"] - lo) / width)))
        if first == last:
            buckets[first] += vol
            continue
        weights = []
        bar_span = max(b["h"] - b["l"], width)
        for k in range(first, last + 1):
            center = lo + (k + 0.5) * width
            w = 1.0 - abs(center - typical) / max(bar_span, 1e-9)
            weights.append(max(0.0, w))
        total_w = sum(weights)
        if total_w <= 0:
            # fall back to uniform across intersecting bins
            share = vol / (last - first + 1)
            for k in range(first, last + 1):
                buckets[k] += share
        else:
            for offset, w in enumerate(weights):
                buckets[first + offset] += vol * w / total_w

    # Centered moving average, edge padded.
    half = max(0, int(VP_SMOOTH_BINS) // 2)
    smoothed = []
    for i in range(nbins):
        a = max(0, i - half)
        b = min(nbins, i + half + 1)
        smoothed.append(sum(buckets[a:b]) / (b - a))

    total = sum(smoothed)
    if total <= 0:
        return None
    poc_idx = max(range(nbins), key=lambda i: smoothed[i])
    poc = lo + (poc_idx + 0.5) * width

    # Value area 70%: compare the next two bins on each side.
    low_idx = high_idx = poc_idx
    acc = smoothed[poc_idx]
    target = total * VP_VALUE_AREA
    while acc < target and (low_idx > 0 or high_idx < nbins - 1):
        left_sum = sum(smoothed[max(0, low_idx - 2) : low_idx]) if low_idx > 0 else -1.0
        right_sum = sum(smoothed[high_idx + 1 : min(nbins, high_idx + 3)]) if high_idx < nbins - 1 else -1.0
        if right_sum >= left_sum and high_idx < nbins - 1:
            high_idx += 1
            acc += smoothed[high_idx]
        elif low_idx > 0:
            low_idx -= 1
            acc += smoothed[low_idx]
    val = lo + low_idx * width
    vah = lo + (high_idx + 1) * width

    # Bimodal POC: a second prominent local maximum separated from the POC.
    avg = total / nbins
    local_max = []
    for i in range(2, nbins - 2):
        if (
            smoothed[i] >= smoothed[i - 1]
            and smoothed[i] >= smoothed[i - 2]
            and smoothed[i] >= smoothed[i + 1]
            and smoothed[i] >= smoothed[i + 2]
            and smoothed[i] >= avg * VP_HVN_RATIO
        ):
            local_max.append(i)
    poc2 = None
    if local_max:
        others = [i for i in local_max if abs(i - poc_idx) >= max(3, nbins // 20)]
        if others:
            second = max(others, key=lambda i: smoothed[i])
            if smoothed[second] >= smoothed[poc_idx] * 0.55:
                poc2 = lo + (second + 0.5) * width

    return {
        "poc": round(poc, 3),
        "poc2": round(poc2, 3) if poc2 is not None else None,
        "vah": round(vah, 3),
        "val": round(val, 3),
        "high": round(hi, 3),
        "low": round(lo, 3),
        "bimodal": poc2 is not None,
        "bins": nbins,
        "tick": round(width, 4),
        "poc_volume": round(smoothed[poc_idx], 2),
        "total_volume": round(total, 2),
    }


# ---------------------------------------------------------------------------
# H1 structure / bias / FVG
# ---------------------------------------------------------------------------
def h1_context(h1, atr_h1):
    n = len(h1)
    swing_highs = []  # (confirmed_idx, price, bar_idx)
    swing_lows = []
    for j in range(H1_FRACTAL_N, n - H1_FRACTAL_N):
        left_hi = max(h1[k]["h"] for k in range(j - H1_FRACTAL_N, j))
        right_hi = max(h1[k]["h"] for k in range(j + 1, j + H1_FRACTAL_N + 1))
        left_lo = min(h1[k]["l"] for k in range(j - H1_FRACTAL_N, j))
        right_lo = min(h1[k]["l"] for k in range(j + 1, j + H1_FRACTAL_N + 1))
        amp = max(atr_h1[j] * H1_SWING_MIN_AMP_ATR, 1e-9)
        if h1[j]["h"] > left_hi and h1[j]["h"] >= right_hi and h1[j]["h"] - left_hi >= amp:
            swing_highs.append((j + H1_FRACTAL_N, h1[j]["h"], j))
        if h1[j]["l"] < left_lo and h1[j]["l"] <= right_lo and left_lo - h1[j]["l"] >= amp:
            swing_lows.append((j + H1_FRACTAL_N, h1[j]["l"], j))

    bias = []
    hi_ptr = 0
    lo_ptr = 0
    for k in range(n):
        while hi_ptr < len(swing_highs) and swing_highs[hi_ptr][0] <= k:
            hi_ptr += 1
        while lo_ptr < len(swing_lows) and swing_lows[lo_ptr][0] <= k:
            lo_ptr += 1
        highs = [p for _, p, _ in swing_highs[max(0, hi_ptr - 2) : hi_ptr]]
        lows = [p for _, p, _ in swing_lows[max(0, lo_ptr - 2) : lo_ptr]]
        if len(highs) >= 2 and len(lows) >= 2:
            hh = highs[-1] > highs[-2]
            hl = lows[-1] > lows[-2]
            if hh and hl:
                bias.append("BULL")
            elif not hh and not hl:
                bias.append("BEAR")
            else:
                bias.append("RANGE")
        else:
            bias.append("RANGE")

    # H1 FVGs: (created_idx, direction, bottom, top)
    fvgs = []
    for k in range(2, n):
        c1, c2, c3 = h1[k - 2], h1[k - 1], h1[k]
        gap = 0.0
        if c3["l"] > c1["h"]:
            gap = c3["l"] - c1["h"]
            if gap >= max(0.15 * atr_h1[k], 0.5):
                fvgs.append({"idx": k, "dir": "BULL", "bottom": c1["h"], "top": c3["l"]})
        if c3["h"] < c1["l"]:
            gap = c1["l"] - c3["h"]
            if gap >= max(0.15 * atr_h1[k], 0.5):
                fvgs.append({"idx": k, "dir": "BEAR", "bottom": c3["h"], "top": c1["l"]})

    return swing_highs, swing_lows, bias, fvgs


def h1_fvg_unfilled(fvgs, h1, k: int, direction: str, zone_low: float, zone_high: float):
    """An unfilled H1 FVG in `direction` that overlaps the sweep zone."""
    for fvg in reversed(fvgs):
        if fvg["idx"] > k:
            continue
        if fvg["dir"] != direction:
            continue
        # Filled if any later H1 close crossed the far edge.
        filled = False
        for m in range(fvg["idx"] + 1, k + 1):
            if direction == "BULL" and h1[m]["c"] < fvg["bottom"]:
                filled = True
                break
            if direction == "BEAR" and h1[m]["c"] > fvg["top"]:
                filled = True
                break
        if filled:
            continue
        if fvg["bottom"] <= zone_high and fvg["top"] >= zone_low:
            return fvg
    return None


# ---------------------------------------------------------------------------
# M5 swing / FVG
# ---------------------------------------------------------------------------
def m5_swing_high_before(bars, idx: int, atr_m5: float, lookback: int = MSS_REF_LOOKBACK):
    amp = max(atr_m5 * MSS_SWING_MIN_AMP_ATR_M5, 1e-9)
    start = max(MSS_FRACTAL_N, idx - lookback)
    best = None
    for j in range(start, idx):
        if j + MSS_FRACTAL_N > idx:
            break
        left = max(bars[k]["h"] for k in range(j - MSS_FRACTAL_N, j))
        right = max(bars[k]["h"] for k in range(j + 1, j + MSS_FRACTAL_N + 1))
        if bars[j]["h"] > left and bars[j]["h"] >= right and bars[j]["h"] - left >= amp:
            best = bars[j]["h"]
    return best


def m5_swing_low_before(bars, idx: int, atr_m5: float, lookback: int = MSS_REF_LOOKBACK):
    amp = max(atr_m5 * MSS_SWING_MIN_AMP_ATR_M5, 1e-9)
    start = max(MSS_FRACTAL_N, idx - lookback)
    best = None
    for j in range(start, idx):
        if j + MSS_FRACTAL_N > idx:
            break
        left = min(bars[k]["l"] for k in range(j - MSS_FRACTAL_N, j))
        right = min(bars[k]["l"] for k in range(j + 1, j + MSS_FRACTAL_N + 1))
        if bars[j]["l"] < left and bars[j]["l"] <= right and left - bars[j]["l"] >= amp:
            best = bars[j]["l"]
    return best


def valid_fvg(bars, k: int, side: str, atr_m15: float, atr_m5: float):
    if k < 2:
        return None
    c1, c2, c3 = bars[k - 2], bars[k - 1], bars[k]
    gap = 0.0
    if side == "BUY" and c3["l"] > c1["h"]:
        gap = c3["l"] - c1["h"]
        bottom, top = c1["h"], c3["l"]
    elif side == "SELL" and c3["h"] < c1["l"]:
        gap = c1["l"] - c3["h"]
        bottom, top = c3["h"], c1["l"]
    else:
        return None
    if gap < max(atr_m15 * FVG_MIN_GAP_ATR_M15, 0.01):
        return None
    c2_body = body(c2)
    c2_range = candle_range(c2)
    if c2_body < atr_m5 * FVG_C2_BODY_ATR_M5:
        return None
    if c2_body / c2_range < FVG_C2_BODY_RATIO:
        return None
    return {"bottom": bottom, "top": top, "gap": gap, "idx": k}


def find_entry_fvg(bars, sweep_idx: int, mss_idx: int, side: str, sweep_extreme: float, atr_m15: float, atr_m5: float):
    found = None
    start = max(sweep_idx + 2, 2)
    for k in range(start, mss_idx + 1):
        fvg = valid_fvg(bars, k, side, atr_m15, atr_m5)
        if fvg is None:
            continue
        if side == "BUY" and fvg["bottom"] <= sweep_extreme:
            continue
        if side == "SELL" and fvg["top"] >= sweep_extreme:
            continue
        found = fvg
    return found


def has_valid_fvg(bars, sweep_idx: int, mss_idx: int, side: str, atr_m15: float, atr_m5: float):
    return find_entry_fvg(bars, sweep_idx, mss_idx, side, -1e18 if side == "BUY" else 1e18, atr_m15, atr_m5) is not None


# ---------------------------------------------------------------------------
# Context / engine
# ---------------------------------------------------------------------------
class Engine:
    def __init__(self, bars, m15, h1, args):
        self.bars = bars
        self.m15 = m15
        self.h1 = h1
        self.args = args
        self.atr_m5 = atr_series(bars)
        self.atr_m15 = atr_series(m15)
        self.atr_h1 = atr_series(h1)
        self.m15_close = [b["t"] + M15 for b in m15]
        self.h1_close = [b["t"] + H1 for b in h1]
        self.h1_swing_highs, self.h1_swing_lows, self.h1_bias, self.h1_fvgs = h1_context(h1, self.atr_h1)
        self.day_ctx = self._build_day_contexts()
        self.rejects = Counter()
        self.diag = Counter()
        self.score_hist = Counter()
        self.trades = []
        self.window_stats = defaultdict(lambda: {"signals": 0, "consecutive_losses": 0})
        self.day_stats = defaultdict(
            lambda: {"signals": 0, "net_r": 0.0, "consecutive_losses": 0, "last_sl_side": None, "last_sl_ts": 0}
        )
        self.open_trade = None
        self.pending = None
        self.sweep = None
        self.naked_pocs = []
        self.current_day = None
        self.last_eval_ts = None
        self.used_window_keys = set()
        self._bar_index = -1
        self._last_window_key = None

    # -- context helpers -------------------------------------------------
    def m15_index(self, close_ts: int) -> int:
        return bisect.bisect_right(self.m15_close, close_ts) - 1

    def h1_index(self, close_ts: int) -> int:
        return bisect.bisect_right(self.h1_close, close_ts) - 1

    def atr_m15_at(self, close_ts: int) -> float:
        idx = self.m15_index(close_ts)
        return self.atr_m15[idx] if idx >= 0 else 0.0

    def atr_h1_at(self, close_ts: int) -> float:
        idx = self.h1_index(close_ts)
        return self.atr_h1[idx] if idx >= 0 else 0.0

    def _build_day_contexts(self):
        by_day = defaultdict(list)
        for i, b in enumerate(self.bars):
            by_day[utc_date(b["t"])].append(i)
        days = sorted(by_day)
        ctx = {}
        ranges = {}
        for day in days:
            idxs = by_day[day]
            if not idxs:
                continue
            start = day_start_ts(day)
            end = start + 22 * 3600
            idxs = [i for i in idxs if self.bars[i]["t"] < end]
            if len(idxs) < 20:
                continue
            lo = min(self.bars[i]["l"] for i in idxs)
            hi = max(self.bars[i]["h"] for i in idxs)
            ranges[day] = hi - lo
        # ADR from prior completed days.
        for day in days:
            idxs = by_day.get(day, [])
            if not idxs:
                continue
            start = day_start_ts(day)
            end = start + 22 * 3600
            idxs = [i for i in idxs if self.bars[i]["t"] < end]
            if len(idxs) < 20:
                continue
            prior = [ranges[d] for d in days if d < day and d in ranges][-ADR_PERIOD:]
            adr = sum(prior) / len(prior) if len(prior) >= 5 else None
            lo = min(self.bars[i]["l"] for i in idxs)
            hi = max(self.bars[i]["h"] for i in idxs)

            # VP from previous trading day.
            prev_days = [d for d in days if d < day and d in ranges]
            vp = None
            pdh = pdl = None
            if prev_days:
                prev = prev_days[-1]
                pstart = day_start_ts(prev)
                pend = pstart + 22 * 3600
                pidx = [i for i in by_day[prev] if self.bars[i]["t"] < pend]
                pdh = max(self.bars[i]["h"] for i in pidx)
                pdl = min(self.bars[i]["l"] for i in pidx)
                tick = max(VP_TICK_MIN, (adr or (pdh - pdl)) / 200.0)
                vp = build_volume_profile(self.bars, pidx[0], pidx[-1] + 1, tick)

            # Asia range: 00:00 UTC -> London open - 30m.
            lopen = london_open_utc(day)
            asia_end = lopen - 30 * 60
            aidx = [i for i in idxs if self.bars[i]["t"] < asia_end]
            asia_hi = max((self.bars[i]["h"] for i in aidx), default=None)
            asia_lo = min((self.bars[i]["l"] for i in aidx), default=None)

            # London H/L: 08:00-11:00 London.
            lstart, lend = london_watch_bounds(day)
            lidx = [i for i in idxs if lstart <= self.bars[i]["t"] < lend]
            london_hi = max((self.bars[i]["h"] for i in lidx), default=None)
            london_lo = min((self.bars[i]["l"] for i in lidx), default=None)

            day_open = self.bars[idxs[0]]["o"] if idxs else None

            def price_at(ts):
                prior = [i for i in idxs if self.bars[i]["t"] < ts]
                return self.bars[prior[-1]]["c"] if prior else day_open

            def trend_dir_at(ts):
                if adr is None or day_open is None:
                    return None
                p = price_at(ts)
                if p is None:
                    return None
                if abs(p - day_open) > TREND_DAY_MOVE_ADR * adr:
                    if p > day_open:
                        return "UP"
                    if p < day_open:
                        return "DOWN"
                    return None
                if asia_hi is not None and asia_lo is not None:
                    if (asia_hi - asia_lo) > ASIA_RANGE_MAX_ADR * adr:
                        return "UP" if p > day_open else "DOWN"
                return None

            nstart, _ = ny_watch_bounds(day)
            ctx[day] = {
                "start": start,
                "adr": adr,
                "vp": vp,
                "pdh": pdh,
                "pdl": pdl,
                "asia_high": asia_hi,
                "asia_low": asia_lo,
                "london_high": london_hi,
                "london_low": london_lo,
                "day_open": day_open,
                "trend_london": trend_dir_at(lstart),
                "trend_ny": trend_dir_at(nstart),
            }
        return ctx

    def _roll_day(self, day, close_ts: int):
        ctx = self.day_ctx.get(day)
        if ctx is None:
            self.naked_pocs = []
            return
        # Naked POCs from the last N prior completed days, not touched since.
        pocs = []
        days = sorted(d for d in self.day_ctx if d < day)
        times = self.bar_times
        for d in days[-VP_NAKED_POC_DAYS:]:
            vp = self.day_ctx[d].get("vp")
            if not vp:
                continue
            poc = vp["poc"]
            end = day_start_ts(d) + 22 * 3600
            a = bisect.bisect_left(times, end)
            b = bisect.bisect_left(times, ctx["start"])
            touched = any(self.bars[k]["l"] <= poc <= self.bars[k]["h"] for k in range(a, b))
            if not touched:
                pocs.append(poc)
        self.naked_pocs = pocs

    # -- scoring / setup -------------------------------------------------
    def score(self, side: str, pool_type: str, sweep_extreme: float, confirm_ts: int, window_start: int, day, prime_ts=None):
        ctx = self.day_ctx.get(day) or {}
        vp = ctx.get("vp") or {}
        atr_m15 = self.atr_m15_at(confirm_ts)
        tol = max(SWEEP_TOL_ATR_M15 * atr_m15, SWEEP_TOL_MIN_ABS)
        vp_levels = [vp.get("poc"), vp.get("vah"), vp.get("val"), vp.get("poc2")] + self.naked_pocs
        vp_confluence = any(level is not None and abs(sweep_extreme - level) <= tol for level in vp_levels)
        if self.args.no_vp:
            vp_confluence = False

        h1_idx = self.h1_index(confirm_ts)
        htf_bias = self.h1_bias[h1_idx] if h1_idx >= 0 else "RANGE"
        htf_dir = "BULL" if side == "BUY" else "BEAR"
        htf_overlap = False
        if h1_idx >= 0:
            fvg = h1_fvg_unfilled(
                self.h1_fvgs,
                self.h1,
                h1_idx,
                htf_dir,
                sweep_extreme - tol,
                sweep_extreme + tol,
            )
            htf_overlap = fvg is not None

        major_pool = pool_type in ("PDH", "PDL")
        aligned = (side == "BUY" and htf_bias == "BULL") or (side == "SELL" and htf_bias == "BEAR")
        prime = in_prime_window(window_start, prime_ts if prime_ts is not None else confirm_ts)
        ignore = set(getattr(self.args, "ignore_component", []) or [])
        if "vp" in ignore:
            vp_confluence = True
        if "htf" in ignore:
            htf_overlap = True
        if "major" in ignore:
            major_pool = True
        if "bias" in ignore:
            aligned = True
        if "prime" in ignore:
            prime = True
        points = {
            "vp_confluence": vp_confluence,
            "htf_fvg_ob": htf_overlap,
            "major_pool": major_pool,
            "htf_bias_aligned": aligned,
            "prime_window": prime,
        }
        return sum(1 for v in points.values() if v), points, htf_bias

    def targets(self, side: str, entry: float, day, h1_idx: int):
        ctx = self.day_ctx.get(day) or {}
        vp = ctx.get("vp") or {}
        levels = []
        if side == "BUY":
            levels += [ctx.get("pdh"), ctx.get("asia_high"), ctx.get("london_high")]
            levels += [vp.get("vah"), vp.get("poc"), vp.get("poc2")] + self.naked_pocs
            if h1_idx >= 0:
                levels += [p for _, p, _ in self.h1_swing_highs if _ <= h1_idx][-20:]
        else:
            levels += [ctx.get("pdl"), ctx.get("asia_low"), ctx.get("london_low")]
            levels += [vp.get("val"), vp.get("poc"), vp.get("poc2")] + self.naked_pocs
            if h1_idx >= 0:
                levels += [p for _, p, _ in self.h1_swing_lows if _ <= h1_idx][-20:]
        adr = ctx.get("adr")
        room = ROOM_MAX_ADR * adr if adr else None
        out = []
        for level in levels:
            if level is None or not math.isfinite(level):
                continue
            dist = level - entry if side == "BUY" else entry - level
            if dist <= 0:
                continue
            if room is not None and dist > room:
                continue
            out.append((dist, level))
        out.sort()
        return out

    def build_setup(self, side, pool_type, sweep_level, sweep_extreme, sweep_idx, mss_idx, ref_level, confirm_ts, window, window_start, day, sweep_confirm_ts=None):
        atr_m15 = self.atr_m15_at(confirm_ts)
        atr_m5 = self.atr_m5[mss_idx]
        h1_idx = self.h1_index(confirm_ts)
        atr_h1 = self.atr_h1[h1_idx] if h1_idx >= 0 else 0.0
        fvg = find_entry_fvg(self.bars, sweep_idx, mss_idx, side, sweep_extreme, atr_m15, atr_m5)
        if fvg is not None and not getattr(self.args, "no_fvg", False):
            bottom, top = fvg["bottom"], fvg["top"]
            entry = bottom + self.args.entry_ratio * (top - bottom)
            entry_mode = "FVG_CE"
            zone_low, zone_high = bottom, top
            entry_ref_idx = fvg["idx"]
        elif FVG_FALLBACK_MSS_RETEST and not self.args.no_fallback:
            width = 0.25 * atr_m15
            entry = ref_level
            entry_mode = "MSS_RETEST"
            zone_low, zone_high = ref_level - width / 2.0, ref_level + width / 2.0
            entry_ref_idx = mss_idx
        else:
            self.rejects["REJECT_NO_FVG"] += 1
            return None

        sl_buffer = max(RISK_SL_ATR_M15 * atr_m15, RISK_SL_SPREAD_MULT * SPREAD_P90_PROXY, RISK_SL_MIN)
        sl = sweep_extreme - sl_buffer if side == "BUY" else sweep_extreme + sl_buffer
        risk = entry - sl if side == "BUY" else sl - entry
        if risk <= 0:
            self.rejects["REJECT_RISK_RANGE"] += 1
            return None
        if not getattr(self.args, "ignore_risk_range", False) and not (
            RISK_MIN_ATR_M15 * atr_m15 <= risk <= RISK_MAX_ATR_H1 * atr_h1
        ):
            self.rejects["REJECT_RISK_RANGE"] += 1
            return None

        targets = self.targets(side, entry, day, h1_idx)
        tp1 = None
        tp2 = None
        for dist, level in targets:
            if tp1 is None and dist >= self.args.rr_min * risk:
                tp1 = level
                continue
            if tp1 is not None and dist >= TP2_RR * risk and (side == "BUY" and level > tp1 or side == "SELL" and level < tp1):
                tp2 = level
                break
        if tp1 is None:
            self.rejects["REJECT_NO_ROOM"] += 1
            return None
        if tp2 is None:
            tp2 = entry + TP2_RR * risk if side == "BUY" else entry - TP2_RR * risk
            tp2_synthetic = True
        else:
            tp2_synthetic = False

        score, points, htf_bias = self.score(
            side, pool_type, sweep_extreme, confirm_ts, window_start, day, prime_ts=sweep_confirm_ts
        )
        self.score_hist[score] += 1
        counter = (side == "BUY" and htf_bias == "BEAR") or (side == "SELL" and htf_bias == "BULL")
        if "bias" in set(getattr(self.args, "ignore_component", []) or []) or getattr(self.args, "ignore_counter", False):
            counter = False
        required = self.args.counter_score if counter else self.args.min_score
        self.diag["score_passed" if score >= required else "score_failed"] += 1
        if getattr(self.args, "score_mode", "full") != "no" and score < required:
            self.rejects["REJECT_COUNTER_BIAS" if counter else "REJECT_SCORE"] += 1
            return None
        if not getattr(self.args, "ignore_trend", False):
            trend = (self.day_ctx.get(day) or {}).get("trend_london" if window == "LONDON" else "trend_ny")
            if trend == "UP" and side == "SELL":
                self.rejects["REJECT_TREND_DAY"] += 1
                return None
            if trend == "DOWN" and side == "BUY":
                self.rejects["REJECT_TREND_DAY"] += 1
                return None

        return {
            "side": side,
            "pool_type": pool_type,
            "pool_level": round(sweep_level, 3),
            "sweep_extreme": round(sweep_extreme, 3),
            "sweep_idx": sweep_idx,
            "mss_idx": mss_idx,
            "entry_mode": entry_mode,
            "entry": round(entry, 3),
            "zone_low": round(zone_low, 3),
            "zone_high": round(zone_high, 3),
            "stop_loss": round(sl, 3),
            "tp1": round(tp1, 3),
            "tp2": round(tp2, 3),
            "risk": round(risk, 3),
            "rr_tp1": round(abs(tp1 - entry) / risk, 2),
            "rr_tp2": round(abs(tp2 - entry) / risk, 2),
            "tp2_synthetic": tp2_synthetic,
            "score": score,
            "score_points": points,
            "htf_bias": htf_bias,
            "window": window,
            "window_start": window_start,
            "created_ts": confirm_ts,
            "deadline_idx": entry_ref_idx + FVG_TTL_BARS,
            "filled": False,
            "mss_ref": round(ref_level, 3),
        }

    # -- stats -----------------------------------------------------------
    def bucket(self, trades):
        if not trades:
            return {"n": 0, "win_pct": 0.0, "avg_r": 0.0, "net_r": 0.0, "pf": 0.0, "max_dd": 0.0}
        net = [t["net_r"] for t in trades]
        wins = [x for x in net if x > 0]
        losses = [x for x in net if x < 0]
        equity = peak = dd = 0.0
        for r in net:
            equity += r
            peak = max(peak, equity)
            dd = max(dd, peak - equity)
        gross_w = sum(wins)
        gross_l = abs(sum(losses))
        return {
            "n": len(net),
            "win_pct": round(100.0 * len(wins) / len(net), 1),
            "avg_r": round(sum(net) / len(net), 4),
            "net_r": round(sum(net), 2),
            "pf": round(gross_w / gross_l, 3) if gross_l else 0.0,
            "max_dd": round(dd, 2),
        }

    def record_close(self, trade, outcome, gross_r, close_ts):
        risk = trade["risk"]
        cost_r = self.args.cost_usd / risk if risk > 0 else 0.0
        net = gross_r - cost_r
        trade.update(
            {
                "exit_ts": close_ts,
                "outcome": outcome,
                "gross_r": round(gross_r, 4),
                "net_r": round(net, 4),
                "cost_r": round(cost_r, 4),
                "bars": max(0, (close_ts - trade["entry_ts"]) // M5),
            }
        )
        self.trades.append(trade)
        day = utc_date(trade["created_ts"])
        wkey = (trade["window"], trade["window_day"])
        ds = self.day_stats[day]
        ds["net_r"] += net
        if net < 0:
            ds["consecutive_losses"] += 1
        else:
            ds["consecutive_losses"] = 0
        if outcome == "SL":
            ds["last_sl_side"] = trade["side"]
            ds["last_sl_ts"] = close_ts
        ws = self.window_stats[wkey]
        if net < 0:
            ws["consecutive_losses"] += 1
        else:
            ws["consecutive_losses"] = 0

    def can_take(self, side, window, window_day, ts):
        day = utc_date(ts)
        ds = self.day_stats[day]
        wkey = (window, str(window_day))
        if getattr(self.args, "ignore_caps", False):
            return True
        if self._last_window_key != wkey:
            self._last_window_key = wkey
            ds["consecutive_losses"] = 0
        if ds["signals"] >= CAPS_PER_DAY:
            self.rejects["REJECT_CAP"] += 1
            return False
        if ds["net_r"] <= -DAILY_LOSS_LIMIT_R:
            self.rejects["REJECT_DAILY_LOSS"] += 1
            return False
        if ds["consecutive_losses"] >= MAX_CONSECUTIVE_LOSSES:
            self.rejects["REJECT_CAP"] += 1
            return False
        if ds["last_sl_side"] == side and ts - ds["last_sl_ts"] < COOLDOWN_AFTER_SL_MIN * 60:
            self.rejects["REJECT_COOLDOWN"] += 1
            return False
        if self.window_stats[wkey]["signals"] >= CAPS_PER_WINDOW:
            self.rejects["REJECT_CAP"] += 1
            return False
        if self.window_stats[wkey]["consecutive_losses"] >= MAX_CONSECUTIVE_LOSSES:
            self.rejects["REJECT_CAP"] += 1
            return False
        return True

    # -- main loop -------------------------------------------------------
    def run(self):
        bars = self.bars
        self.bar_times = [b["t"] for b in bars]
        for i, bar in enumerate(bars):
            self._bar_index = i
            close_ts = bar["t"] + M5
            self.last_eval_ts = close_ts
            day = utc_date(bar["t"])
            if day != self.current_day:
                self.current_day = day
                self._roll_day(day, close_ts)
                self.pending = None
                self.sweep = None

            ctx = self.day_ctx.get(day)
            if ctx is None:
                continue

            # Touch naked POCs.
            self.naked_pocs = [p for p in self.naked_pocs if not (bar["l"] <= p <= bar["h"])]

            # 1. Manage an open trade.
            if self.open_trade is not None:
                self._manage_trade(bar, close_ts)
                if self.open_trade is not None:
                    continue

            # 2. Manage a pending entry (FVG limit).
            if self.pending is not None:
                self._manage_pending(bar, close_ts, i)
                if self.pending is not None and not self.pending.get("filled"):
                    continue
                if self.open_trade is not None:
                    # Filled this bar; do not create another setup on the same bar.
                    continue

            # 3. Manage a confirmed sweep waiting for MSS.
            if self.sweep is not None:
                self._manage_sweep(bar, close_ts, i, day)
                continue

            # 4. New sweep in a session window.
            window, window_start, window_day = session_window(close_ts)
            if window is None:
                continue
            if self.args.session == "london" and window != "LONDON":
                continue
            if self.args.session == "ny" and window != "NEW_YORK":
                continue
            atr_m15 = self.atr_m15_at(close_ts)
            atr_h1 = self.atr_h1_at(close_ts)
            if atr_m15 <= 0 or atr_h1 <= 0:
                continue
            pools = self._pools(window, day)
            if not pools:
                continue
            min_pen = SWEEP_MIN_PEN_ATR_M15 * atr_m15
            max_pen = SWEEP_MAX_PEN_ATR_H1 * atr_h1
            candidates = []
            for pool_type, level, kind in pools:
                if level is None:
                    continue
                # A BUY setup sweeps a sell-side low; a SELL setup sweeps a buy-side high.
                if kind == "low" and bar["l"] < level - min_pen and level - bar["l"] <= max_pen:
                    candidates.append(("BUY", pool_type, level, bar["l"]))
                if kind == "high" and bar["h"] > level + min_pen and bar["h"] - level <= max_pen:
                    candidates.append(("SELL", pool_type, level, bar["h"]))
            if not candidates:
                continue
            # Prefer the sweep nearest to the level; resolve two-sided ambiguity by HTF bias.
            buys = [c for c in candidates if c[0] == "BUY"]
            sells = [c for c in candidates if c[0] == "SELL"]
            h1_idx = self.h1_index(close_ts)
            bias = self.h1_bias[h1_idx] if h1_idx >= 0 else "RANGE"
            if buys and sells:
                if bias == "BULL":
                    sells = []
                elif bias == "BEAR":
                    buys = []
                else:
                    continue
            chosen = None
            if buys:
                chosen = min(buys, key=lambda c: abs(c[3] - c[2]))
            elif sells:
                chosen = min(sells, key=lambda c: abs(c[3] - c[2]))
            if chosen is None:
                continue
            side, pool_type, level, extreme = chosen
            if self.args.side == "buy" and side != "BUY":
                continue
            if self.args.side == "sell" and side != "SELL":
                continue
            if not self.can_take(side, window, window_day, close_ts):
                continue
            # Reclaim on the same bar confirms the sweep; otherwise wait.
            reclaimed = (side == "BUY" and bar["c"] > level) or (side == "SELL" and bar["c"] < level)
            self.diag["sweeps_detected"] += 1
            self.sweep = {
                "side": side,
                "pool_type": pool_type,
                "level": level,
                "extreme": extreme,
                "start_idx": i,
                "reclaim_deadline": i + SWEEP_RECLAIM_BARS,
                "confirmed": reclaimed,
                "confirm_idx": i if reclaimed else None,
                "window": window,
                "window_start": window_start,
                "window_day": window_day,
            }
            if reclaimed:
                self._confirm_sweep(bar, close_ts, i, day)
        return self.report()

    def _pools(self, window: str, day):
        ctx = self.day_ctx.get(day) or {}
        out = []
        if window == "LONDON":
            out = [("ASIA_HIGH", ctx.get("asia_high"), "high"), ("ASIA_LOW", ctx.get("asia_low"), "low"),
                   ("PDH", ctx.get("pdh"), "high"), ("PDL", ctx.get("pdl"), "low")]
        else:
            out = [("LONDON_HIGH", ctx.get("london_high"), "high"), ("LONDON_LOW", ctx.get("london_low"), "low"),
                   ("ASIA_HIGH", ctx.get("asia_high"), "high"), ("ASIA_LOW", ctx.get("asia_low"), "low"),
                   ("PDH", ctx.get("pdh"), "high"), ("PDL", ctx.get("pdl"), "low")]
        return [(t, l, kind) for t, l, kind in out if l is not None]

    def _confirm_sweep(self, bar, close_ts, i, day):
        s = self.sweep
        if s is None:
            return
        s["confirmed"] = True
        s["confirm_idx"] = i
        self.diag["sweeps_confirmed"] += 1
        # The confluence score is a setup filter (section 6.6), not a sweep filter.
        atr_m5 = self.atr_m5[i]
        if s["side"] == "BUY":
            ref = m5_swing_high_before(self.bars, i, atr_m5)
            if ref is None:
                prior = self.bars[max(0, i - 12) : i]
                ref = max((b["h"] for b in prior), default=None)
        else:
            ref = m5_swing_low_before(self.bars, i, atr_m5)
            if ref is None:
                prior = self.bars[max(0, i - 12) : i]
                ref = min((b["l"] for b in prior), default=None)
        if ref is None:
            self.sweep = None
            return
        s["ref"] = ref
        s["deadline_idx"] = i + MSS_TIMEOUT_BARS

    def _manage_sweep(self, bar, close_ts, i, day):
        s = self.sweep
        if s is None:
            return
        window_now, _, _ = session_window(close_ts)
        if window_now != s["window"]:
            self.rejects["REJECT_WINDOW_END"] += 1
            self.sweep = None
            return

        if not s["confirmed"]:
            if i > s["reclaim_deadline"]:
                self.rejects["REJECT_SWEEP_FAILED"] += 1
                self.sweep = None
                return
            atr_m15 = self.atr_m15_at(close_ts)
            atr_h1 = self.atr_h1_at(close_ts)
            max_pen = SWEEP_MAX_PEN_ATR_H1 * atr_h1
            if s["side"] == "BUY":
                s["extreme"] = min(s["extreme"], bar["l"])
                if s["level"] - s["extreme"] > max_pen:
                    self.rejects["REJECT_SWEEP_FAILED"] += 1
                    self.sweep = None
                    return
                if bar["c"] > s["level"]:
                    self._confirm_sweep(bar, close_ts, i, day)
            else:
                s["extreme"] = max(s["extreme"], bar["h"])
                if s["extreme"] - s["level"] > max_pen:
                    self.rejects["REJECT_SWEEP_FAILED"] += 1
                    self.sweep = None
                    return
                if bar["c"] < s["level"]:
                    self._confirm_sweep(bar, close_ts, i, day)
            return

        # Same-bar confirmation was already scored. Start looking for MSS next bar.
        if i <= (s["confirm_idx"] or i):
            return
        if i > s["deadline_idx"]:
            self.rejects["REJECT_MSS_TIMEOUT"] += 1
            self.sweep = None
            return
        sl_buffer = max(RISK_SL_ATR_M15 * self.atr_m15_at(close_ts), RISK_SL_SPREAD_MULT * SPREAD_P90_PROXY, RISK_SL_MIN)
        if s["side"] == "BUY" and bar["c"] < s["extreme"] - sl_buffer:
            self.rejects["REJECT_SWEEP_FAILED"] += 1
            self.sweep = None
            return
        if s["side"] == "SELL" and bar["c"] > s["extreme"] + sl_buffer:
            self.rejects["REJECT_SWEEP_FAILED"] += 1
            self.sweep = None
            return
        atr_m5 = self.atr_m5[i]
        mss = False
        if s["side"] == "BUY" and bar["c"] > s["ref"]:
            mss = body(bar) >= MSS_DISP_BODY_ATR_M5 * atr_m5 or has_valid_fvg(
                self.bars, s["start_idx"], i, "BUY", self.atr_m15_at(close_ts), atr_m5
            )
        elif s["side"] == "SELL" and bar["c"] < s["ref"]:
            mss = body(bar) >= MSS_DISP_BODY_ATR_M5 * atr_m5 or has_valid_fvg(
                self.bars, s["start_idx"], i, "SELL", self.atr_m15_at(close_ts), atr_m5
            )
        if not mss:
            return
        self.diag["mss_confirmed"] += 1
        sweep_confirm_ts = self.bars[s["confirm_idx"]]["t"] + M5
        setup = self.build_setup(
            s["side"], s["pool_type"], s["level"], s["extreme"], s["start_idx"], i, s["ref"],
            close_ts, s["window"], s["window_start"], day, sweep_confirm_ts,
        )
        self.sweep = None
        if setup is None:
            return
        setup["window_day"] = str(s["window_day"])
        self.diag["setups_created"] += 1
        self.pending = setup
        self.window_stats[(s["window"], str(s["window_day"]))]["signals"] += 1
        self.day_stats[utc_date(close_ts)]["signals"] += 1

    def _manage_pending(self, bar, close_ts, i):
        p = self.pending
        if p is None:
            return
        window_now, _, _ = session_window(close_ts)
        if window_now != p["window"]:
            self.rejects["REJECT_WINDOW_END"] += 1
            self.pending = None
            return
        if i > p["deadline_idx"]:
            self.rejects["REJECT_FVG_EXPIRED"] += 1
            self.pending = None
            return
        side = p["side"]
        # Limit fill with penetration happens before the end-of-bar invalidation.
        if i <= p["mss_idx"]:
            return
        if side == "BUY":
            filled = bar["l"] <= p["entry"] - FILL_PENETRATION
        else:
            filled = bar["h"] >= p["entry"] + FILL_PENETRATION
        if not filled:
            # No fill: a close through the far edge invalidates the pending FVG.
            if side == "BUY" and bar["c"] < p["zone_low"]:
                self.rejects["REJECT_FVG_INVALIDATED"] += 1
                self.pending = None
            elif side == "SELL" and bar["c"] > p["zone_high"]:
                self.rejects["REJECT_FVG_INVALIDATED"] += 1
                self.pending = None
            return
        p["filled"] = True
        p["entry_ts"] = bar["t"]
        p["fill_bar_idx"] = i
        p["be_moved"] = False
        p["be_sl"] = p["stop_loss"]
        p["tp1_hit"] = False
        self.diag["fills"] += 1
        self.open_trade = p
        self.pending = None
        # Conservative: if the fill bar also traded through the stop, book the loss now.
        if side == "BUY" and bar["l"] <= p["stop_loss"]:
            self.diag["fill_bar_sl"] += 1
            self.record_close(p, "SL", -1.0, close_ts)
            self.open_trade = None
        elif side == "SELL" and bar["h"] >= p["stop_loss"]:
            self.diag["fill_bar_sl"] += 1
            self.record_close(p, "SL", -1.0, close_ts)
            self.open_trade = None

    def _manage_trade(self, bar, close_ts):
        t = self.open_trade
        if t is None:
            return
        if t.get("fill_bar_idx") == self._bar_index:
            return
        side = t["side"]
        entry = t["entry"]
        sl = t["be_sl"]
        tp1 = t["tp1"]
        tp2 = t["tp2"]
        risk = t["risk"]
        bars_held = (bar["t"] - t["entry_ts"]) // M5
        closed = None
        gross = None

        if side == "BUY":
            # Conservative: stop first if the bar spans both.
            if bar["l"] <= sl:
                if t["tp1_hit"]:
                    closed, gross = "BE", 0.5 * t["rr_tp1"]
                elif t["be_moved"]:
                    closed, gross = "BE", 0.0
                else:
                    closed, gross = "SL", -1.0
            elif not t["tp1_hit"] and bar["h"] >= tp1:
                t["tp1_hit"] = True
                t["be_moved"] = True
                t["be_sl"] = entry
                if bar["h"] >= tp2:
                    closed, gross = "TP2", 0.5 * t["rr_tp1"] + 0.5 * t["rr_tp2"]
            elif t["tp1_hit"] and bar["h"] >= tp2:
                closed, gross = "TP2", 0.5 * t["rr_tp1"] + 0.5 * t["rr_tp2"]
            elif not t["be_moved"] and bar["h"] >= entry + BE_TRIGGER_R * risk:
                t["be_moved"] = True
                t["be_sl"] = entry
        else:
            if bar["h"] >= sl:
                if t["tp1_hit"]:
                    closed, gross = "BE", 0.5 * t["rr_tp1"]
                elif t["be_moved"]:
                    closed, gross = "BE", 0.0
                else:
                    closed, gross = "SL", -1.0
            elif not t["tp1_hit"] and bar["l"] <= tp1:
                t["tp1_hit"] = True
                t["be_moved"] = True
                t["be_sl"] = entry
                if bar["l"] <= tp2:
                    closed, gross = "TP2", 0.5 * t["rr_tp1"] + 0.5 * t["rr_tp2"]
            elif t["tp1_hit"] and bar["l"] <= tp2:
                closed, gross = "TP2", 0.5 * t["rr_tp1"] + 0.5 * t["rr_tp2"]
            elif not t["be_moved"] and bar["l"] <= entry - BE_TRIGGER_R * risk:
                t["be_moved"] = True
                t["be_sl"] = entry

        if closed is None and bars_held >= MAX_HOLD_BARS:
            if t["tp1_hit"]:
                runner = (bar["c"] - entry) / risk if side == "BUY" else (entry - bar["c"]) / risk
                gross = 0.5 * t["rr_tp1"] + 0.5 * runner
            else:
                gross = (bar["c"] - entry) / risk if side == "BUY" else (entry - bar["c"]) / risk
            closed = "TIMEOUT"

        if closed is not None:
            self.record_close(t, closed, gross, close_ts)
            self.open_trade = None

    def report(self):
        args = self.args
        trades = self.trades
        overall = self.bucket(trades)
        start_ts = parse_day(args.start)
        oos_ts = int(datetime(2025, 1, 1, tzinfo=timezone.utc).timestamp())
        is_trades = [t for t in trades if t["created_ts"] < oos_ts]
        oos = [t for t in trades if t["created_ts"] >= oos_ts]
        by_year = defaultdict(list)
        by_side = defaultdict(list)
        by_session = defaultdict(list)
        by_score = defaultdict(list)
        by_pool = defaultdict(list)
        by_entry = defaultdict(list)
        for t in trades:
            by_year[datetime.fromtimestamp(t["created_ts"], tz=timezone.utc).year].append(t)
            by_side[t["side"]].append(t)
            by_session[t["window"]].append(t)
            by_score[t["score"]].append(t)
            by_pool[t["pool_type"]].append(t)
            by_entry[t["entry_mode"]].append(t)

        # Drop the best 5% of OOS trades.
        oos_sorted = sorted(oos, key=lambda t: t["net_r"], reverse=True)
        drop_n = max(1, int(len(oos_sorted) * 0.05)) if oos_sorted else 0
        oos_trimmed = oos_sorted[drop_n:] if drop_n else oos
        trimmed = self.bucket(oos_trimmed)

        # Volatility regime split by ADR median (only OOS).
        adr_values = []
        for t in oos:
            ctx = self.day_ctx.get(utc_date(t["created_ts"])) or {}
            if ctx.get("adr"):
                adr_values.append(ctx["adr"])
        med = sorted(adr_values)[len(adr_values) // 2] if adr_values else None
        high_vol = [t for t in oos if (self.day_ctx.get(utc_date(t["created_ts"])) or {}).get("adr", 0) >= (med or 0)]
        low_vol = [t for t in oos if (self.day_ctx.get(utc_date(t["created_ts"])) or {}).get("adr", 0) < (med or 0)]

        return {
            "label": args.label,
            "params": {
                "start": args.start,
                "end": args.end,
                "cost_usd": args.cost_usd,
                "side": args.side,
                "session": args.session,
                "min_score": args.min_score,
                "counter_score": args.counter_score,
                "rr_min": args.rr_min,
                "entry_ratio": args.entry_ratio,
                "vp": not args.no_vp,
                "fallback": not args.no_fallback,
                "no_fvg": args.no_fvg,
                "score_mode": args.score_mode,
                "ignore_components": sorted(args.ignore_component or []),
                "ignore_counter": args.ignore_counter,
                "ignore_trend": args.ignore_trend,
                "ignore_risk_range": args.ignore_risk_range,
                "ignore_caps": args.ignore_caps,
            },
            "data": {
                "bars": len(self.bars),
                "start": datetime.fromtimestamp(self.bars[0]["t"], tz=timezone.utc).isoformat(),
                "end": datetime.fromtimestamp(self.bars[-1]["t"], tz=timezone.utc).isoformat(),
            },
            "overall": overall,
            "in_sample": self.bucket(is_trades),
            "oos": self.bucket(oos),
            "oos_trimmed_5pct": trimmed,
            "by_year": {str(k): self.bucket(v) for k, v in sorted(by_year.items())},
            "by_side": {k: self.bucket(v) for k, v in by_side.items()},
            "by_session": {k: self.bucket(v) for k, v in by_session.items()},
            "by_score": {str(k): self.bucket(v) for k, v in sorted(by_score.items())},
            "by_pool": {k: self.bucket(v) for k, v in by_pool.items()},
            "by_entry_mode": {k: self.bucket(v) for k, v in by_entry.items()},
            "by_volatility": {"high": self.bucket(high_vol), "low": self.bucket(low_vol), "adr_median": round(med, 2) if med else None},
            "rejects": dict(self.rejects),
            "diagnostics": dict(self.diag),
            "score_hist": {str(k): v for k, v in sorted(self.score_hist.items())},
            "trades": trades,
        }


def fmt_bucket(b):
    return f"{b['n']} | {b['win_pct']:.1f}% | {b['avg_r']:+.3f} | {b['net_r']:+.1f} | {b['pf']:.2f} | {b['max_dd']:.1f}"


def write_markdown(report, path):
    p = report["params"]
    lines = [
        f"# AMD-FVG-VF — Backtest ({report['label']})",
        "",
        f"- Period: {p['start']} → {p['end']}",
        f"- Cost: {p['cost_usd']:.2f} USD/oz round trip",
        f"- Side: {p['side']} · Session: {p['session']} · min_score {p['min_score']}/{p['counter_score']} · rr_min {p['rr_min']}",
        f"- VP: {'on' if p['vp'] else 'off'} · fallback: {'on' if p['fallback'] else 'off'} · no_fvg: {p.get('no_fvg', False)}",
        f"- Ablation: score_mode={p.get('score_mode', 'full')} · ignore={','.join(p.get('ignore_components', [])) or '-'} · counter={p.get('ignore_counter', False)} · trend={p.get('ignore_trend', False)} · risk_range={p.get('ignore_risk_range', False)} · caps={p.get('ignore_caps', False)}",
        f"- Data: {report['data']['start']} → {report['data']['end']} ({report['data']['bars']} M5 bars)",
        "",
        "| Bucket | n | Win | Avg R | Net R | PF | MaxDD |",
        "|---|---:|---:|---:|---:|---:|---:|",
        f"| Overall | {fmt_bucket(report['overall'])} |",
        f"| In-sample 2022-08→2024 | {fmt_bucket(report['in_sample'])} |",
        f"| OOS 2025→2026 | {fmt_bucket(report['oos'])} |",
        f"| OOS drop top 5% | {fmt_bucket(report['oos_trimmed_5pct'])} |",
        "",
        "## By year",
        "",
        "| Year | n | Win | Avg R | Net R | PF | MaxDD |",
        "|---|---:|---:|---:|---:|---:|---:|",
    ]
    for year, b in report["by_year"].items():
        lines.append(f"| {year} | {fmt_bucket(b)} |")
    lines += ["", "## By side / session / score / pool", "", "| Bucket | n | Win | Avg R | Net R | PF | MaxDD |", "|---|---:|---:|---:|---:|---:|---:|"]
    for key, group in (("Side", report["by_side"]), ("Session", report["by_session"]), ("Score", report["by_score"]), ("Pool", report["by_pool"]), ("Entry", report["by_entry_mode"])):
        for name, b in group.items():
            lines.append(f"| {key}: {name} | {fmt_bucket(b)} |")
    lines += ["", "## Volatility regimes (OOS)", "", "| Regime | n | Win | Avg R | Net R | PF | MaxDD |", "|---|---:|---:|---:|---:|---:|---:|"]
    for name, b in report["by_volatility"].items():
        if isinstance(b, dict):
            lines.append(f"| {name} | {fmt_bucket(b)} |")
    lines += ["", "## Funnel", "", "| Stage | Count |", "|---|---:|"]
    for name, count in report.get("diagnostics", {}).items():
        lines.append(f"| {name} | {count} |")
    lines += ["", "## Score histogram", "", "| Score | Count |", "|---|---:|"]
    for score, count in report.get("score_hist", {}).items():
        lines.append(f"| {score} | {count} |")
    lines += ["", "## Rejections", "", "| Code | Count |", "|---|---:|"]
    for code, count in sorted(report["rejects"].items(), key=lambda kv: -kv[1]):
        lines.append(f"| {code} | {count} |")

    def mini(values):
        if not values:
            return (0, 0.0, 0.0, 0.0, 0.0)
        wins = [v for v in values if v > 0]
        losses = [v for v in values if v < 0]
        eq = peak = dd = 0.0
        for v in values:
            eq += v
            peak = max(peak, eq)
            dd = max(dd, peak - eq)
        return (
            len(values),
            sum(values) / len(values),
            sum(values),
            (sum(wins) / abs(sum(losses))) if losses else 0.0,
            dd,
        )

    lines += ["", "## Cost sensitivity (same trades)", "", "| Cost USD/oz | n | Avg R | Net R | PF | MaxDD |", "|---:|---:|---:|---:|---:|---:|"]
    trades = report.get("trades", [])
    for cost in (0.3, 0.5, 0.6, 0.8, 1.0, 1.5, 2.0):
        vals = [t["gross_r"] - (cost / t["risk"] if t["risk"] > 0 else 0.0) for t in trades]
        n, avg, net, pf, dd = mini(vals)
        lines.append(f"| {cost:.2f} | {n} | {avg:+.3f} | {net:+.1f} | {pf:.2f} | {dd:.1f} |")

    lines += ["", "## Risk buckets", "", "| Risk USD | n | Avg R | Net R | PF | MaxDD |", "|---|---:|---:|---:|---:|---:|"]
    for lo, hi in ((0, 2), (2, 3), (3, 4), (4, 6), (6, 1e9)):
        vals = [t["net_r"] for t in trades if lo <= t["risk"] < hi]
        n, avg, net, pf, dd = mini(vals)
        label = f"{lo:g}–{hi:g}" if hi < 1e8 else f"{lo:g}+"
        lines.append(f"| {label} | {n} | {avg:+.3f} | {net:+.1f} | {pf:.2f} | {dd:.1f} |")

    lines += ["", "Research only. Not a live signal.", ""]
    with open(path, "w") as fh:
        fh.write("\n".join(lines))


def main():
    args = parse_args()
    start_ts = parse_day(args.start)
    end_ts = parse_day(args.end) + 86399
    bars_all = load_bars(args.input)
    bars = [b for b in bars_all if start_ts <= b["t"] <= end_ts]
    if not bars:
        raise SystemExit("no bars in range")
    m15 = [b for b in aggregate(bars_all, M15) if start_ts <= b["t"] <= end_ts]
    h1 = [b for b in aggregate(bars_all, H1) if start_ts - 7 * D1 <= b["t"] <= end_ts + H1]
    engine = Engine(bars, m15, h1, args)
    report = engine.run()
    out = args.out or f"rust-backend/data/backtest/amd_fvg_vf_{args.label}"
    with open(out + ".json", "w") as fh:
        json.dump(report, fh, indent=2)
    write_markdown(report, out + ".md")
    print(json.dumps({k: report[k] for k in ("label", "params", "overall", "in_sample", "oos", "oos_trimmed_5pct", "by_volatility", "rejects")}, indent=2))
    print(f"\nwrote {out}.json / .md")


if __name__ == "__main__":
    main()
