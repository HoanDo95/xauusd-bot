"""Unit tests for swing_ftmo_variant research simulator."""
import unittest

import swing_ftmo_variant as sv


def trade(side="BUY", entry=2000.0, sl=None, tp1=None, tp2=None, risk=15.0):
    if side == "BUY":
        if sl is None:
            sl = entry - risk
        if tp1 is None:
            tp1 = entry + 2 * (entry - sl)
        if tp2 is None:
            tp2 = entry + 3 * (entry - sl)
    else:
        if sl is None:
            sl = entry + risk
        if tp1 is None:
            tp1 = entry - 2 * (sl - entry)
        if tp2 is None:
            tp2 = entry - 3 * (sl - entry)
    return {
        "signal_type": side,
        "entry_price": entry,
        "stop_loss": sl,
        "take_profit_1": tp1,
        "take_profit_2": tp2,
    }


def bar(t, o, h, l, c):
    return {"t": t, "o": o, "h": h, "l": l, "c": c}


class SwingFtmoVariantTests(unittest.TestCase):
    def test_build_levels_filter_and_fixed(self):
        self.assertIsNone(sv.build_levels(trade(risk=14.9), "filter_struct_15_20"))
        self.assertIsNotNone(sv.build_levels(trade(risk=15.0), "filter_struct_15_20"))
        self.assertIsNotNone(sv.build_levels(trade(risk=20.0), "filter_struct_15_20"))
        self.assertIsNone(sv.build_levels(trade(risk=20.1), "filter_struct_15_20"))

        lv = sv.build_levels(trade(risk=11.0), "fixed_sl_15")
        self.assertAlmostEqual(lv["risk"], 15.0, places=6)
        self.assertAlmostEqual(lv["tp1_r"], 2.0, places=6)
        self.assertAlmostEqual(lv["tp2_r"], 3.0, places=6)

        lv = sv.build_levels(trade(risk=11.0), "clamp_15_20")
        self.assertAlmostEqual(lv["risk"], 15.0, places=6)
        lv = sv.build_levels(trade(risk=44.0), "clamp_15_20")
        self.assertAlmostEqual(lv["risk"], 20.0, places=6)
        self.assertEqual(lv["side"], 1)

        lv = sv.build_levels(trade(side="SELL", risk=25.0), "fixed_sl_15")
        self.assertEqual(lv["side"], -1)
        self.assertGreater(lv["sl"], lv["entry"])
        self.assertLess(lv["tp2"], lv["tp1"])

    def test_standard_sl_priority_same_bar(self):
        bars = [
            bar(0, 2000, 2001, 1999, 2000),
            bar(sv.BAR_MS, 2000, 2046, 1984, 2000),  # touches both SL 1985 and TP2 2045
            bar(2 * sv.BAR_MS, 2000, 2001, 1999, 2000),
        ]
        lv = sv.build_levels(trade(), "baseline")
        res = sv.simulate_trade(bars, 0, lv, "standard", 0.30)
        self.assertEqual(res["outcome"], "SL")
        self.assertAlmostEqual(res["gross_r"], -1.0, places=9)

    def test_standard_tp1_then_sl_settles_tp1(self):
        bars = [
            bar(0, 2000, 2001, 1999, 2000),
            bar(sv.BAR_MS, 2000, 2031, 1999, 2030),  # TP1 2030
            bar(2 * sv.BAR_MS, 2030, 2031, 1984, 1985),  # SL after TP1
        ]
        lv = sv.build_levels(trade(), "baseline")
        res = sv.simulate_trade(bars, 0, lv, "standard", 0.30)
        self.assertEqual(res["outcome"], "TP1")
        self.assertAlmostEqual(res["gross_r"], 2.0, places=6)
        self.assertAlmostEqual(res["net_r"], 2.0 - 0.30 / 15.0, places=9)

    def test_scale50_be(self):
        # TP1 hit then BE -> 50% at 2R + 50% at 0 = 1R.
        bars = [
            bar(0, 2000, 2001, 1999, 2000),
            bar(sv.BAR_MS, 2000, 2031, 1999, 2030),
            bar(2 * sv.BAR_MS, 2030, 2031, 1999, 2000),
        ]
        lv = sv.build_levels(trade(), "baseline")
        res = sv.simulate_trade(bars, 0, lv, "scale50_be", 0.0)
        self.assertEqual(res["outcome"], "BE")
        self.assertAlmostEqual(res["gross_r"], 1.0, places=6)

        # TP1 then TP2 -> 0.5*2R + 0.5*3R = 2.5R.
        bars = [
            bar(0, 2000, 2001, 1999, 2000),
            bar(sv.BAR_MS, 2000, 2031, 1999, 2030),
            bar(2 * sv.BAR_MS, 2030, 2046, 2029, 2045),
        ]
        res = sv.simulate_trade(bars, 0, lv, "scale50_be", 0.0)
        self.assertEqual(res["outcome"], "TP2")
        self.assertAlmostEqual(res["gross_r"], 2.5, places=6)

    def test_live_split_session_hours(self):
        # 2026-12-21 Monday 07:59 VN = 00:59 UTC -> excluded; 08:00 VN = 01:00 UTC -> included.
        ms_0759 = int(sv.dt.datetime(2026, 12, 21, 0, 59, tzinfo=sv.dt.timezone.utc).timestamp() * 1000)
        ms_0800 = int(sv.dt.datetime(2026, 12, 21, 1, 0, tzinfo=sv.dt.timezone.utc).timestamp() * 1000)
        self.assertFalse(sv.in_live_split_session(ms_0759))
        self.assertTrue(sv.in_live_split_session(ms_0800))
        # Saturday 2026-12-19 10:00 VN -> weekend excluded.
        ms_sat = int(sv.dt.datetime(2026, 12, 19, 3, 0, tzinfo=sv.dt.timezone.utc).timestamp() * 1000)
        self.assertFalse(sv.in_live_split_session(ms_sat))

    def test_overlay_concurrent_and_daily_loss(self):
        def mk(entry_ts, exit_ts, net_r, risk=15.0, side=1):
            return {
                "entry_ts": entry_ts,
                "exit_ts": exit_ts,
                "exit_bar_close_ts": exit_ts + sv.BAR_MS,
                "net_r": net_r,
                "risk_distance": risk,
                "side": side,
            }
        base = int(sv.dt.datetime(2026, 12, 21, 2, 0, tzinfo=sv.dt.timezone.utc).timestamp() * 1000)
        # Second trade overlaps first -> concurrent block.
        trades = [mk(base, base + 4 * sv.BAR_MS, -1.0), mk(base + 2 * sv.BAR_MS, base + 6 * sv.BAR_MS, 2.0)]
        accepted, blocked = sv.apply_overlay(trades)
        self.assertEqual(len(accepted), 1)
        self.assertEqual(blocked.get("concurrent"), 1)

        # Two losses close before third trade same Prague day -> third blocked by daily_loss (-2R).
        # Entries are spaced >60m apart to isolate the daily-loss gate from cooldown.
        d = base
        trades = [
            mk(d, d + 1 * sv.BAR_MS, -1.0),
            mk(d + 5 * sv.BAR_MS, d + 6 * sv.BAR_MS, -1.0),
            mk(d + 10 * sv.BAR_MS, d + 11 * sv.BAR_MS, 2.0, side=-1),
        ]
        accepted, blocked = sv.apply_overlay(trades)
        self.assertEqual(len(accepted), 2)
        self.assertEqual(blocked.get("daily_loss"), 1)


if __name__ == "__main__":
    unittest.main()
