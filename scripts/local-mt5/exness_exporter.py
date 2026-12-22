#!/usr/bin/env python3
"""Read-only Exness MT5 exporter using the official MetaTrader5 Python API.

Connects to the already running, logged-in Exness MT5 terminal and writes:
  - <MT5_FILES_DIR>/xauusd_bars.json  (M15/H1/H4/D1 closed bars + tick)
  - <MT5_FILES_DIR>/xauusd_m1.json    (M1 closed bars, monitor/research)

Never places orders. No account password is stored here.
"""
import json
import os
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path

BASE = Path(__file__).resolve().parent
sys.path.insert(0, str(BASE / "pylibs"))

import MetaTrader5 as mt5  # noqa: E402

OUT_DIR = Path(os.environ.get("MT5_FILES_DIR", r"C:\mt5-jason\MQL5\Files"))
SYMBOLS = [s.strip() for s in os.environ.get("EXNESS_SYMBOL", "XAUUSDm,XAUUSD").split(",") if s.strip()]
INTERVAL = max(2, int(os.environ.get("EXPORT_INTERVAL_SECS", "10")))
OFFSET_FILE = BASE / ".exness_server_offset"

TFS = [
    ("M15", mt5.TIMEFRAME_M15, 500, 15 * 60),
    ("H1", mt5.TIMEFRAME_H1, 500, 60 * 60),
    ("H4", mt5.TIMEFRAME_H4, 500, 4 * 60 * 60),
    ("D1", mt5.TIMEFRAME_D1, 500, 24 * 60 * 60),
]
M1 = ("M1", mt5.TIMEFRAME_M1, 1000, 60)

_state = {"symbol": None, "server": None, "offset": None, "last_m1": 0.0}


def log(msg):
    ts = datetime.now(timezone.utc).strftime("%Y-%m-%d %H:%M:%S")
    print(f"{ts}Z {msg}", flush=True)


def load_saved_offset():
    try:
        return int(OFFSET_FILE.read_text(encoding="utf-8").strip())
    except Exception:
        return None


def save_offset(offset):
    try:
        OFFSET_FILE.write_text(str(int(offset)), encoding="utf-8")
    except Exception:
        pass


def compute_offset(tick):
    """Exness server time -> UTC offset (seconds), rounded to 15 minutes."""
    now = time.time()
    if tick is not None and getattr(tick, "time", 0):
        diff = int(tick.time) - int(now)
        # Broker/terminal timezone offsets can be up to +-14h; the MT5 Python
        # API here returns server wall-clock epoch while `now` is UTC epoch.
        if abs(diff) <= 14 * 3600:
            return int(round(diff / 900.0)) * 900
    saved = load_saved_offset()
    if saved is not None and abs(saved) <= 14 * 3600:
        return saved
    return 2 * 3600


def pick_symbol():
    for sym in SYMBOLS:
        info = mt5.symbol_info(sym)
        if info is None:
            continue
        if not info.visible:
            mt5.symbol_select(sym, True)
        return sym
    return None


def ensure_connected():
    term = mt5.terminal_info()
    if term is not None and getattr(term, "connected", False):
        return True
    if not mt5.initialize():
        log(f"MT5 initialize failed: {mt5.last_error()}")
        return False
    return True


def closed_bars(symbol, mt5_tf, count, tf_secs, server_now):
    raw = mt5.copy_rates_from_pos(symbol, mt5_tf, 0, count + 10)
    if raw is None or len(raw) == 0:
        return None
    rows = sorted(raw, key=lambda r: int(r["time"]))
    closed = [r for r in rows if int(r["time"]) + tf_secs <= server_now]
    if not closed:
        return None
    return closed[-count:]


def bar_list(closed, offset):
    out = []
    for r in closed:
        out.append(
            {
                "t": int(r["time"]) - offset,
                "o": float(r["open"]),
                "h": float(r["high"]),
                "l": float(r["low"]),
                "c": float(r["close"]),
                "v": int(r["tick_volume"]),
            }
        )
    return out


def atomic_write_json(path: Path, payload):
    path.parent.mkdir(parents=True, exist_ok=True)
    text = json.dumps(payload, separators=(",", ":"), ensure_ascii=False)
    fd, tmp = tempfile.mkstemp(prefix=path.name + ".", suffix=".tmp", dir=str(path.parent))
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(text)
        os.replace(tmp, path)
    finally:
        try:
            if os.path.exists(tmp):
                os.remove(tmp)
        except OSError:
            pass


def write_snapshot(symbol, server, tick, offset, now_ts):
    server_now = int(tick.time) if tick and getattr(tick, "time", 0) else int(now_ts + offset)
    timeframes = {}
    for name, mt5_tf, count, tf_secs in TFS:
        closed = closed_bars(symbol, mt5_tf, count, tf_secs, server_now)
        if not closed:
            raise RuntimeError(f"no closed {name} bars for {symbol}")
        timeframes[name] = bar_list(closed, offset)

    updated_at = datetime.fromtimestamp(now_ts, tz=timezone.utc).strftime("%Y.%m.%d %H:%M:%S")
    bid = float(tick.bid) if tick else 0.0
    ask = float(tick.ask) if tick else 0.0
    tick_time = int(tick.time) - offset if tick and getattr(tick, "time", 0) else int(now_ts)
    payload = {
        "symbol": symbol,
        "server": server,
        "updated_at": updated_at,
        "tick": {"bid": bid, "ask": ask, "time": tick_time},
        "timeframes": timeframes,
    }
    atomic_write_json(OUT_DIR / "xauusd_bars.json", payload)

    # M1 file is optional and written less often (every 60s).
    if now_ts - _state["last_m1"] >= 60:
        name, mt5_tf, count, tf_secs = M1
        closed = closed_bars(symbol, mt5_tf, count, tf_secs, server_now)
        if closed:
            m1 = {
                "symbol": symbol,
                "server": server,
                "updated_at": updated_at,
                "bars": bar_list(closed, offset),
            }
            atomic_write_json(OUT_DIR / "xauusd_m1.json", m1)
            _state["last_m1"] = now_ts


def acquire_single_instance():
    if os.name != "nt":
        return None
    import msvcrt

    lock_path = BASE / "exporter.lock"
    fh = open(lock_path, "w")
    try:
        msvcrt.locking(fh.fileno(), msvcrt.LK_NBLCK, 1)
    except OSError:
        log("another exporter instance is already running")
        sys.exit(0)
    return fh


def main():
    lock = acquire_single_instance()
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    if not mt5.initialize():
        log(f"MT5 initialize failed: {mt5.last_error()} (enable Algo Trading / allow algo trading in MT5)")
        sys.exit(1)
    log(f"connected to MT5: terminal={getattr(mt5.terminal_info(), 'name', None)}")
    try:
        while True:
            try:
                if not ensure_connected():
                    time.sleep(5)
                    continue
                acc = mt5.account_info()
                term = mt5.terminal_info()
                if acc is None:
                    raise RuntimeError(f"account_info unavailable: {mt5.last_error()}")
                symbol = pick_symbol()
                if not symbol:
                    raise RuntimeError(f"none of symbols {SYMBOLS} available")
                server = str(acc.server)
                tick = mt5.symbol_info_tick(symbol)
                if tick is None:
                    raise RuntimeError(f"no tick for {symbol}: {mt5.last_error()}")
                now_ts = time.time()
                offset = compute_offset(tick)
                _state["offset"] = offset
                save_offset(offset)
                write_snapshot(symbol, server, tick, offset, now_ts)
                _state["symbol"] = symbol
                _state["server"] = server
                if getattr(term, "connected", True) is False:
                    log("terminal reports disconnected; retrying")
            except Exception as exc:
                log(f"export error: {exc}")
            time.sleep(INTERVAL)
    finally:
        try:
            mt5.shutdown()
        except Exception:
            pass
        if lock is not None:
            try:
                lock.close()
            except Exception:
                pass


if __name__ == "__main__":
    main()
