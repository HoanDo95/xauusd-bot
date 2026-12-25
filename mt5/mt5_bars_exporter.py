"""Read-only MT5 -> data/exness_bars.json exporter for the Rust signal bot.

Attaches to a running MetaTrader 5 terminal through the official `MetaTrader5`
Python package and, every few seconds, writes the closed M15/H1/H4/D1 bars plus
the current bid/ask in the exact shape `rust-backend/src/exness_feed.rs` parses:

    {
      "symbol": "XAUUSDm", "server": "Exness-MT5Real",
      "updated_at": "YYYY.MM.DD HH:MM:SS",          # UTC
      "tick": {"bid": .., "ask": .., "time": <unix s UTC>},
      "timeframes": {"M15": [{"t","o","h","l","c","v"}, ...], "H1": [...], "H4": [...], "D1": [...]}
    }

It never sends orders and never logs in: the terminal must already be running
and connected to the broker account.
"""

from __future__ import annotations

import argparse
import json
import os
import signal
import sys
import time
from datetime import datetime, timezone
from pathlib import Path

import MetaTrader5 as mt5

TIMEFRAMES = (
    ("M15", mt5.TIMEFRAME_M15),
    ("H1", mt5.TIMEFRAME_H1),
    ("H4", mt5.TIMEFRAME_H4),
    ("D1", mt5.TIMEFRAME_D1),
)
DEFAULT_SYMBOLS = ("XAUUSDm", "XAUUSD", "XAUUSD.", "GOLD")
REPO_ROOT = Path(__file__).resolve().parent.parent
# Windows refuses to replace a file while another process (bot, antivirus,
# indexer) holds it open; such locks normally clear within milliseconds.
REPLACE_RETRY_DELAYS = (0.05, 0.1, 0.2, 0.4, 0.8)

_running = True


def log(msg: str) -> None:
    print(f"[{datetime.now().strftime('%H:%M:%S')}] {msg}", flush=True)


def _stop(*_args) -> None:
    global _running
    _running = False


def connect(terminal_path: str | None) -> bool:
    kwargs = {"path": terminal_path} if terminal_path else {}
    if mt5.initialize(**kwargs):
        info = mt5.terminal_info()
        account = mt5.account_info()
        log(
            f"Connected to MT5 {info.path if info else '?'} "
            f"(server={account.server if account else '?'}, connected={info.connected if info else '?'})"
        )
        return True
    log(f"MT5 initialize failed: {mt5.last_error()}")
    return False


def resolve_symbol(requested: str | None) -> str | None:
    if requested:
        candidates = [requested]
    else:
        # Exness suffixes depend on the account type (m = Standard, c = Cent,
        # none = Pro/Raw...), so fall back to any XAUUSD* symbol.
        found = mt5.symbols_get("XAUUSD*") or ()
        candidates = list(DEFAULT_SYMBOLS) + sorted(
            (s.name for s in found), key=lambda name: (len(name), name)
        )
    for name in candidates:
        if mt5.symbol_info(name) is not None and mt5.symbol_select(name, True):
            return name
    return None


def build_snapshot(symbol: str, bars: int, offset_secs: int) -> dict | None:
    tick = mt5.symbol_info_tick(symbol)
    if tick is None or tick.bid <= 0 or tick.ask < tick.bid:
        log(f"No valid tick for {symbol}: {mt5.last_error()}")
        return None
    info = mt5.symbol_info(symbol)
    digits = info.digits if info else 3
    account = mt5.account_info()

    timeframes: dict[str, list[dict]] = {}
    for label, tf in TIMEFRAMES:
        # start_pos=1 skips the forming bar; MT5 returns oldest first.
        rates = mt5.copy_rates_from_pos(symbol, tf, 1, bars)
        if rates is None or len(rates) == 0:
            log(f"No {label} history for {symbol} yet: {mt5.last_error()}")
            return None
        timeframes[label] = [
            {
                "t": int(r["time"]) - offset_secs,
                "o": round(float(r["open"]), digits),
                "h": round(float(r["high"]), digits),
                "l": round(float(r["low"]), digits),
                "c": round(float(r["close"]), digits),
                "v": int(r["tick_volume"]),
            }
            for r in rates
        ]

    return {
        "symbol": symbol,
        "server": account.server if account else "",
        "updated_at": datetime.now(timezone.utc).strftime("%Y.%m.%d %H:%M:%S"),
        "tick": {
            "bid": round(float(tick.bid), digits),
            "ask": round(float(tick.ask), digits),
            "time": int(tick.time) - offset_secs,
        },
        "timeframes": timeframes,
    }


def write_atomic(path: Path, payload: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(f"{path.name}.tmp.{os.getpid()}")
    tmp.write_text(json.dumps(payload, separators=(",", ":")), encoding="utf-8")
    for delay in REPLACE_RETRY_DELAYS:
        try:
            os.replace(tmp, path)
            return
        except PermissionError:
            time.sleep(delay)
    os.replace(tmp, path)


def try_write(path: Path, payload: dict) -> bool:
    """Write one snapshot; a failed write is logged and retried next interval."""
    try:
        write_atomic(path, payload)
        return True
    except OSError as err:
        log(f"Could not write {path}: {err}; retrying on the next interval.")
        return False


_offset_warned = False


def check_server_offset(tick_time: int, offset_secs: int) -> None:
    """Warn once if the latest tick looks like it is in a different time zone."""
    global _offset_warned
    if _offset_warned:
        return
    drift = (tick_time - offset_secs) - int(time.time())
    # A fresh tick on a server ahead of UTC (e.g. GMT+2/+3) sits near a
    # whole-hour offset in the future. Old ticks (market closed) are in the
    # past, so only a future drift is a reliable sign.
    near_hour = min(drift % 3600, 3600 - drift % 3600) < 120
    if 3000 <= drift <= 14 * 3600 and near_hour:
        hours = round(drift / 3600)
        log(
            f"WARNING: tick time is {drift}s from UTC; the server looks like GMT{hours:+d}. "
            f"Restart with --server-utc-offset {hours + offset_secs // 3600}."
        )
        _offset_warned = True


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--terminal-path", default=os.environ.get("MT5_TERMINAL_PATH") or None,
                        help="terminal64.exe of the terminal to attach to")
    parser.add_argument("--symbol", default=os.environ.get("MT5_SYMBOL") or None,
                        help="symbol to export (default: XAUUSDm/XAUUSD/..., else any XAUUSD* symbol)")
    parser.add_argument("--out", default=str(REPO_ROOT / "data" / "exness_bars.json"))
    parser.add_argument("--bars", type=int, default=500, help="closed bars per timeframe")
    parser.add_argument("--interval", type=float, default=15.0, help="seconds between writes")
    parser.add_argument("--server-utc-offset", type=float,
                        default=float(os.environ.get("MT5_SERVER_UTC_OFFSET") or 0),
                        help="broker server time zone in hours (Exness = 0)")
    parser.add_argument("--once", action="store_true", help="write one snapshot and exit")
    args = parser.parse_args()

    out = Path(args.out)
    offset_secs = int(args.server_utc_offset * 3600)
    signal.signal(signal.SIGINT, _stop)
    signal.signal(signal.SIGTERM, _stop)

    connected = False
    wrote = False
    symbol: str | None = None
    while _running:
        if not connected:
            connected = connect(args.terminal_path)
            symbol = resolve_symbol(args.symbol) if connected else None
            if connected and symbol is None:
                log(f"Symbol {args.symbol or 'XAUUSD*'} not found on this account.")
                mt5.shutdown()
                connected = False
            elif connected:
                log(f"Exporting {symbol} ({args.bars} bars x {len(TIMEFRAMES)} TF) -> {out}")

        snapshot = None
        if connected and symbol:
            snapshot = build_snapshot(symbol, args.bars, offset_secs)
            if snapshot is None:
                info = mt5.terminal_info()
                if info is None:
                    log("Lost the MT5 terminal; reconnecting.")
                    mt5.shutdown()
                    connected = False
            elif try_write(out, snapshot):
                wrote = True
                check_server_offset(snapshot["tick"]["time"] + offset_secs, offset_secs)
                if args.once:
                    log(f"Wrote {out} (updated_at={snapshot['updated_at']} UTC).")
                    break

        if args.once:
            break
        deadline = time.monotonic() + max(2.0, args.interval if connected else 10.0)
        while _running and time.monotonic() < deadline:
            time.sleep(0.5)

    mt5.shutdown()
    return 0 if (wrote or not args.once) else 1


if __name__ == "__main__":
    sys.exit(main())
