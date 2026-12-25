//! Replay every strategy of this repository on one Exness dataset.
//!
//! Usage: backtest_suite --data-dir <dir> --out <dir> [--strategy a,b|all]
//!   [--start 2022-01-01] [--end 2026-12-24] [--slippage 0.10] [--placebo 300]
//!   [--no-macro] [--external name=signals.json] [--divergence] [--plans]
//!
//! `daily_view@20:2:3` replays Daily View with a 20-point stop, TP1 2R, TP2 3R.
//!
//! Input: M5/M15/H1/H4/D1.json as `{"bars":[{t(sec),o,h,l,c,v,s(points)}]}` and
//! the FRED files DFII10.csv and DTWEXBGS.csv (unless `--no-macro`).

use chrono::{NaiveDate, TimeZone, Utc};
use gold_signal_bot::backtest_suite::{self as suite, Data, ExternalSignal, Trade};
use serde_json::json;
use std::path::PathBuf;

/// The broker serves only daily bars as intraday history before this date.
const INTRADAY_FROM: &str = "2021-07-01";
const POINT: f64 = 0.001;

fn day_ms(text: &str) -> Result<i64, String> {
    let date = NaiveDate::parse_from_str(text, "%Y-%m-%d").map_err(|e| format!("{text}: {e}"))?;
    let midnight = date.and_hms_opt(0, 0, 0).ok_or("bad date")?;
    Ok(Utc.from_utc_datetime(&midnight).timestamp_millis())
}

fn main() -> Result<(), String> {
    let mut data_dir = PathBuf::from("../data/backtest");
    let mut out = PathBuf::from("../data/backtest/out");
    let (mut start, mut end) = ("2022-01-01".to_string(), "2026-12-24".to_string());
    let mut names: Vec<String> = Vec::new();
    let mut external = Vec::new();
    let (mut slippage, mut reps, mut use_macro) = (0.10, 300usize, true);
    let (mut divergence, mut plans) = (false, false);
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--data-dir" => data_dir = value()?.into(),
            "--out" => out = value()?.into(),
            "--start" => start = value()?,
            "--end" => end = value()?,
            "--slippage" => slippage = value()?.parse().map_err(|_| "bad slippage")?,
            "--placebo" => reps = value()?.parse().map_err(|_| "bad placebo")?,
            "--strategy" => {
                names = match value()?.as_str() {
                    "all" => suite::STRATEGIES.iter().map(|s| s.to_string()).collect(),
                    list => list.split(',').map(str::to_string).collect(),
                }
            }
            "--external" => {
                let pair = value()?;
                let (name, path) = pair.split_once('=').ok_or("use name=path")?;
                external.push((name.to_string(), PathBuf::from(path)));
            }
            "--no-macro" => use_macro = false,
            "--divergence" => divergence = true,
            "--plans" => plans = true,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
    let data = Data::load(
        &data_dir,
        day_ms(INTRADAY_FROM)?,
        day_ms(&start)?,
        day_ms(&end)?,
        POINT,
        use_macro,
    )?;
    let save = |name: &str, trades: &[Trade]| -> Result<(), String> {
        let placebo = suite::placebo(&data, trades, reps, slippage, 20_261_224);
        let net: f64 = trades
            .iter()
            .filter(|t| !t.missed)
            .map(|t| t.r - (t.spread + slippage) / t.risk)
            .sum();
        println!(
            "{name:<20} signals={:<5} missed={:<4} net={net:+.1}R",
            trades.len(),
            trades.iter().filter(|t| t.missed).count()
        );
        let body = json!({"strategy": name, "start": start, "end": end, "slippage": slippage,
            "macro": use_macro, "trades": trades, "placebo": placebo});
        let file = format!("{}.json", name.replace(':', "-"));
        std::fs::write(out.join(file), body.to_string()).map_err(|e| e.to_string())
    };
    for name in &names {
        save(name, &suite::run(&data, name)?)?;
    }
    for (name, path) in &external {
        let raw = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let signals: Vec<ExternalSignal> =
            serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        save(name, &suite::run_external(&data, name, &signals))?;
    }
    if plans {
        let body = json!(suite::plans(&data)).to_string();
        std::fs::write(out.join("plans.json"), body).map_err(|e| e.to_string())?;
    }
    if divergence {
        let rows = suite::divergence_study(&data);
        let (d4, d24) = suite::drift(&data);
        println!(
            "divergence alerts={} drift4h={d4:+.4} drift24h={d24:+.4}",
            rows.len()
        );
        let body = json!({"rows": rows, "drift_4h": d4, "drift_24h": d24});
        std::fs::write(out.join("divergence.json"), body.to_string()).map_err(|e| e.to_string())?;
    }
    Ok(())
}
