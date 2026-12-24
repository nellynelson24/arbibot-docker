mod compare;
mod live;
mod makers;
mod market;
mod stats;
mod strategy;

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use std::time::Duration;

use anyhow::{Context, Result};
use chrono::DateTime;
use serde_json::Value;
use tokio::time::sleep;
use venues::{Book, Venue};

use crate::ledger::now_ms;
use crate::telegram::Telegram;
use compare::{agreement_section, switch_section, variants_section};
use live::live_section;
use makers::{Scan, rank_range, scanner_maker_section};
use market::market_section;
use stats::pl_hour;
pub use stats::pl_time;
use strategy::{calibration_section, maker_section};

const HOUR_MS: f64 = 3_600_000.0;
const SAME_SIGNAL_MS: f64 = 5_000.0;
const MIN_CASES: usize = 8;
const TELEGRAM_LIMIT: usize = 3_900;
const DAILY_HOUR_PL: i64 = 8;
const DAILY_CHECK: Duration = Duration::from_secs(30);

#[derive(clap::Args)]
pub struct Args {
    #[arg(long, default_value_t = 24.0)]
    #[arg(help = "Okno raportu w godzinach, wstecz od teraz")]
    hours: f64,
    #[arg(long, default_value = "data")]
    #[arg(help = "Katalog danych skanera i botów")]
    data_dir: PathBuf,
    #[arg(long)]
    #[arg(help = "Wyślij skrót raportu na Telegram (Tobie i widzom)")]
    telegram: bool,
    #[arg(long)]
    #[arg(help = "Działaj stale i rób raport codziennie o 8:00 czasu polskiego")]
    daily: bool,
}

pub struct Report {
    pub full: String,
    pub short: String,
}

pub async fn run(args: Args) -> Result<()> {
    if args.daily {
        return daily(args).await;
    }
    let until = now_ms();
    let books = books().await;
    let report = build(
        &args.data_dir,
        until - args.hours * HOUR_MS,
        until,
        books.as_ref(),
    )?;
    let path = save(&args.data_dir, &report, until)?;
    println!("{}\nZapisano: {}", report.full, path.display());
    if args.telegram {
        Telegram::load()?.send_report(&report.short).await;
    }
    Ok(())
}

async fn daily(args: Args) -> Result<()> {
    let telegram = match args.telegram {
        true => Some(Telegram::load()?),
        false => None,
    };
    println!("Raport codziennie o {DAILY_HOUR_PL}:00 czasu polskiego.");
    loop {
        let now = now_ms();
        if let Some(marker) = daily_due(&args.data_dir, now) {
            let books = books().await;
            match build(
                &args.data_dir,
                now - args.hours * HOUR_MS,
                now,
                books.as_ref(),
            ) {
                Ok(report) => {
                    let path = save(&args.data_dir, &report, now)?;
                    if let Some(telegram) = &telegram {
                        telegram.send_report(&report.short).await;
                    }
                    println!("{} raport: {}", pl_time(now, "%d.%m %H:%M"), path.display());
                }
                Err(e) => println!("{} raport nieudany: {e:#}", pl_time(now, "%d.%m %H:%M")),
            }
            fs::write(&marker, "").with_context(|| format!("zapis {}", marker.display()))?;
        }
        sleep(DAILY_CHECK).await;
    }
}

async fn books() -> Option<[Book; 3]> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .ok()?;
    let (okx, bybit, bitvavo) = tokio::join!(
        Venue::Okx.fetch_quotes(&http),
        Venue::Bybit.fetch_quotes(&http),
        Venue::Bitvavo.fetch_quotes(&http)
    );
    let bitvavo = bitvavo.unwrap_or_else(|e| {
        println!("Notowania Bitvavo niedostępne: {e:#}");
        Book::new()
    });
    match okx.and_then(|okx| Ok((okx, bybit?))) {
        Ok((okx, bybit)) => Some([okx, bybit, bitvavo]),
        Err(e) => {
            println!("Notowania giełd niedostępne, raport bez filtrów płynności: {e:#}");
            None
        }
    }
}

pub fn daily_due(data_dir: &Path, now: f64) -> Option<PathBuf> {
    daily_due_after(data_dir, now, 0.0)
}

pub fn daily_due_after(data_dir: &Path, now: f64, grace_ms: f64) -> Option<PathBuf> {
    if pl_hour(now) != DAILY_HOUR_PL || now.rem_euclid(HOUR_MS) < grace_ms {
        return None;
    }
    let dir = data_dir.join("reports");
    fs::create_dir_all(&dir).ok()?;
    let marker = dir.join(format!(".telegram-{}", pl_time(now, "%Y-%m-%d")));
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&marker)
        .ok()?;
    Some(marker)
}

pub fn save(data_dir: &Path, report: &Report, until: f64) -> Result<PathBuf> {
    let dir = data_dir.join("reports");
    fs::create_dir_all(&dir).with_context(|| format!("katalog {}", dir.display()))?;
    let stamp = DateTime::from_timestamp_millis(until as i64)
        .map(|t| t.format("%Y-%m-%d_%H%M").to_string())
        .unwrap_or_default();
    let path = dir.join(format!("{stamp}.md"));
    fs::write(&path, &report.full).with_context(|| format!("zapis {}", path.display()))?;
    Ok(path)
}

struct Run {
    label: String,
    live: bool,
    start: Option<Value>,
    prior_start: Option<Value>,
    rows: Vec<Value>,
}

impl Run {
    fn of(&self, kind: &str) -> Vec<&Value> {
        self.rows.iter().filter(|v| v["type"] == kind).collect()
    }

    fn trades(&self) -> Vec<&Value> {
        self.of("trade")
    }

    fn sum(&self, kind: &str, key: &str) -> f64 {
        self.of(kind)
            .iter()
            .map(|v| num(v, key))
            .fold(0.0, |a, b| a + b)
    }

    fn rebalance_cost(&self) -> f64 {
        self.sum("rebalance", "cost") - self.sum("rebalance_trade", "pnl")
    }

    fn total(&self) -> f64 {
        self.sum("trade", "pnl") + self.sum("maker_hedge", "pnl")
            - self.rebalance_cost()
            - self.sum("switch", "cost")
    }

    fn setting(&self, key: &str) -> Option<f64> {
        self.start.as_ref().and_then(|s| s[key].as_f64())
    }

    fn pair(&self) -> Option<String> {
        self.start
            .as_ref()
            .and_then(|s| s["pair"].as_str())
            .map(str::to_owned)
    }

    fn usdc_rate(&self) -> Option<f64> {
        let pair = self.pair()?;
        let (base, quote) = pair.split_once('/')?;
        if quote == "USDC" {
            return Some(1.0);
        }
        if base != "USDC" {
            return None;
        }
        let mid = self
            .rows
            .iter()
            .rev()
            .filter(|r| r["type"] == "status")
            .find_map(|r| r["mid"].as_f64())
            .or_else(|| self.setting("mid"))?;
        (mid > 0.0).then(|| 1.0 / mid)
    }

    fn usdc(&self) -> f64 {
        self.usdc_rate().unwrap_or(1.0)
    }

    fn settings(&self) -> String {
        let Some(s) = &self.start else {
            return "-".to_owned();
        };
        let pair = s["pair"].as_str().unwrap_or("?");
        let quote = pair.split_once('/').map_or("?", |(_, q)| q);
        let mut parts = vec![
            pair.to_owned(),
            format!("próg {}", num(s, "min_bps")),
            format!("{} {quote}", num(s, "size")),
        ];
        if num(s, "slack_bps") > 0.0 {
            parts.push(format!("zapas {}", num(s, "slack_bps")));
        }
        if s["maker"] == true {
            parts.push(format!("maker {}", num(s, "maker_min_bps")));
            if s["maker_rest"] == true {
                parts.push("maker po cenie progowej".to_owned());
            }
            if s["maker_latency"] == true {
                parts.push("maker z opóźnieniem".to_owned());
            }
            if let Some(secs) = s["maker_net_secs"].as_f64() {
                parts.push(format!("netowanie {secs} s"));
            }
            if s["hedge_topup"] == true {
                parts.push("reszty do minimum".to_owned());
            }
            if s["hedge_while_paused"] == true {
                parts.push("zabezpieczenia w pauzie".to_owned());
            }
            if s["hedge_leftovers"] == true {
                parts.push("zabezpieczanie reszt po starcie".to_owned());
            }
        }
        if s["switch"] == true {
            let every = s["review_hours"].as_f64().unwrap_or(24.0);
            parts.push(match s["switch_maker_hours"].as_f64() {
                Some(window) => match s["switch_confirm_days"].as_f64() {
                    Some(days) => format!(
                        "zmiana pary co {every} h (maker z {window} h, potwierdzenie z {days} dni)"
                    ),
                    None => format!("zmiana pary co {every} h (maker z {window} h)"),
                },
                None => format!("zmiana pary co {every} h"),
            });
        }
        if s["trade_rebalance"] == true {
            let cost = s["rebalance_max_cost_bps"].as_f64().unwrap_or(45.0);
            parts.push(match (s["lazy_rebalance"] == true, cost) {
                (_, c) if c <= 0.0 => "bez płatnego rebalansu".to_owned(),
                (true, c) => format!("leniwy rebalans ≤ {c} bp"),
                (false, c) => format!("rebalans ≤ {c} bp"),
            });
            if s["rebalance_strict"] == true {
                parts.push("ścisły rebalans".to_owned());
            }
        }
        if num(s, "skew_bps") > 0.0 {
            parts.push(format!("przechył {}", num(s, "skew_bps")));
        }
        if let Some(scale) = s["fee_scale"].as_f64().filter(|k| *k != 1.0) {
            parts.push(format!("prowizje ×{scale}"));
        }
        if let Some(latency) = s["latency_ms"].as_array()
            && !self.live
        {
            parts.push(format!(
                "opóźn. {}/{}",
                latency.first().and_then(Value::as_f64).unwrap_or(0.0),
                latency.get(1).and_then(Value::as_f64).unwrap_or(0.0)
            ));
        }
        match self.usdc_rate() {
            Some(r) if r != 1.0 => parts.push(format!("kwoty w USDC po {:.4} {quote}", 1.0 / r)),
            None => parts.push(format!("kwoty w {quote}")),
            _ => {}
        }
        parts.join(", ")
    }
}

fn book_gaps(statuses: &[&Value]) -> u64 {
    let counts =
        |s: &Value| -> [u64; 2] { [0, 1].map(|v| s["book_gaps"][v].as_u64().unwrap_or(0)) };
    let mut total = 0;
    let mut last = statuses.first().map_or([0, 0], |s| counts(s));
    for s in statuses.iter().skip(1) {
        let now = counts(s);
        for v in 0..2 {
            total += if now[v] >= last[v] {
                now[v] - last[v]
            } else {
                now[v]
            };
        }
        last = now;
    }
    total
}

fn num(v: &Value, key: &str) -> f64 {
    v[key].as_f64().unwrap_or(0.0)
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}

fn ts(v: &Value) -> f64 {
    num(v, "ts_ms")
}

fn executed(trade: &Value) -> bool {
    text(trade, "outcome") != "brak wypełnienia"
}

pub fn build(data_dir: &Path, since: f64, until: f64, books: Option<&[Book; 3]>) -> Result<Report> {
    let runs: Vec<Run> = sources(data_dir)
        .into_iter()
        .filter_map(|(label, dir, live)| load(label, &dir, live, since, until))
        .collect();
    let live = runs.iter().find(|r| r.live);
    let scan = Scan::read(data_dir, rank_range((since, until)));
    let mut full = String::new();
    let mut short = String::new();
    let mut advice = Vec::new();

    let _ = writeln!(
        full,
        "# Raport federbot: {} → {} (czas polski, {:.0} h)\n",
        pl_time(since, "%d.%m %H:%M"),
        pl_time(until, "%d.%m %H:%M"),
        (until - since) / HOUR_MS
    );
    let _ = writeln!(
        short,
        "Raport {:.0} h do {}",
        (until - since) / HOUR_MS,
        pl_time(until, "%d.%m %H:%M")
    );

    if let Some(live) = live {
        live_section(live, &mut full, &mut short, &mut advice);
    } else {
        let _ = writeln!(full, "## Na żywo\n\nBrak handlu na żywo w tym oknie.\n");
    }
    variants_section(&runs, &mut full, &mut short, &mut advice);
    switch_section(&runs, &mut full, &mut short);
    if let Some(live) = live {
        agreement_section(live, &runs, &mut full);
    }
    maker_section(&runs, &scan.counts((since, until)), &mut full, &mut advice);
    calibration_section(&runs, &mut full, &mut advice);
    if let Some(run) = live.or(runs.first()) {
        let gaps = book_gaps(&run.of("status"));
        let _ = writeln!(
            full,
            "## Książki zleceń\n\n- Luki i skrzyżowania ({}): {gaps}\n",
            run.label
        );
        if gaps > 0 {
            let _ = writeln!(short, "\nLuki w książkach ({}): {gaps}", run.label);
        }
    }
    market_section(
        (data_dir, books),
        live.or(runs.first()),
        &runs,
        (since, until),
        &mut full,
        &mut short,
        &mut advice,
    );
    scanner_maker_section(
        (&scan, books),
        live.or(runs.first()),
        (since, until),
        &mut full,
        &mut advice,
    );

    let _ = writeln!(full, "## Wnioski\n");
    if advice.is_empty() {
        let _ = writeln!(full, "- Za mało danych na wnioski w tym oknie.");
    }
    for a in &advice {
        let _ = writeln!(full, "- {a}");
    }
    let _ = writeln!(short, "\nWnioski:");
    for a in advice.iter().take(6) {
        let _ = writeln!(short, "• {a}");
    }
    if advice.is_empty() {
        let _ = writeln!(short, "• za mało danych");
    }
    if short.chars().count() > TELEGRAM_LIMIT {
        short = short.chars().take(TELEGRAM_LIMIT).collect::<String>() + "…";
    }
    Ok(Report { full, short })
}

fn sources(data_dir: &Path) -> Vec<(String, PathBuf, bool)> {
    let mut out = vec![
        ("na żywo".to_owned(), data_dir.join("live"), true),
        ("główny".to_owned(), data_dir.join("bot"), false),
    ];
    let mut ab: Vec<(String, PathBuf, bool)> = fs::read_dir(data_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with("ab-")
                .then(|| (name, e.path().join("bot"), false))
        })
        .collect();
    ab.sort_by(|a, b| a.0.cmp(&b.0));
    out.extend(ab);
    out
}

fn load(label: String, dir: &Path, live: bool, since: f64, until: f64) -> Option<Run> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
        .collect();
    files.sort();
    let mut start = None;
    let mut prior_start = None;
    let mut rows = Vec::new();
    for file in files {
        let Ok(content) = fs::read_to_string(&file) else {
            continue;
        };
        for v in content
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        {
            let t = ts(&v);
            if t > until {
                continue;
            }
            if v["type"] == "start" {
                start = Some(v.clone());
                if t < since {
                    prior_start = Some(v.clone());
                }
            }
            if t >= since {
                rows.push(v);
            }
        }
    }
    (!rows.is_empty()).then_some(Run {
        label,
        live,
        start,
        prior_start,
        rows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_show_the_safety_options_and_the_switch_confirmation() {
        let settings = |extra: Value| {
            let mut start = serde_json::json!({"type": "start", "pair": "ARB/USDC", "size": 40.0,
                "min_bps": 40.0, "maker": true, "maker_min_bps": 20.0, "trade_rebalance": true,
                "switch": true, "review_hours": 1.0, "switch_maker_hours": 12.0});
            for (key, value) in extra.as_object().unwrap() {
                start[key] = value.clone();
            }
            Run {
                label: "ab".to_owned(),
                live: true,
                start: Some(start),
                prior_start: None,
                rows: Vec::new(),
            }
            .settings()
        };
        let all = settings(
            serde_json::json!({"hedge_while_paused": true, "hedge_leftovers": true,
            "rebalance_strict": true, "switch_confirm_days": 7.0}),
        );
        assert_eq!(
            all,
            "ARB/USDC, próg 40, 40 USDC, maker 20, zabezpieczenia w pauzie, zabezpieczanie reszt po starcie, zmiana pary co 1 h (maker z 12 h, potwierdzenie z 7 dni), rebalans ≤ 45 bp, ścisły rebalans"
        );
        let old = settings(serde_json::json!({}));
        assert_eq!(
            old,
            "ARB/USDC, próg 40, 40 USDC, maker 20, zmiana pary co 1 h (maker z 12 h), rebalans ≤ 45 bp"
        );
    }

    #[test]
    fn variants_in_another_quote_are_shown_in_usdc() {
        let run = Run {
            label: "ab-usdc-pln".to_owned(),
            live: false,
            start: Some(
                serde_json::json!({"type": "start", "pair": "USDC/PLN", "size": 160.0, "min_bps": 40.0, "mid": 4.1}),
            ),
            prior_start: None,
            rows: vec![
                serde_json::json!({"type": "maker_hedge", "pnl": 4.0, "pnl_bps": 25.0}),
                serde_json::json!({"type": "status", "mid": 4.0}),
            ],
        };
        assert_eq!(run.usdc_rate(), Some(0.25));
        assert!(run.settings().starts_with("USDC/PLN, próg 40, 160 PLN"));
        assert!(run.settings().ends_with("kwoty w USDC po 4.0000 PLN"));
        let (mut full, mut short, mut advice) = (String::new(), String::new(), Vec::new());
        variants_section(&[run], &mut full, &mut short, &mut advice);
        assert!(
            full.contains("| +1.0000 | 0.0000 | **+1.0000** |"),
            "{full}"
        );
        assert!(short.contains("ab-usdc-pln: +1.000"), "{short}");

        let eur = Run {
            label: "x".to_owned(),
            live: false,
            start: Some(serde_json::json!({"type": "start", "pair": "BTC/EUR", "size": 40.0})),
            prior_start: None,
            rows: Vec::new(),
        };
        assert_eq!(eur.usdc_rate(), None);
        assert!(eur.settings().ends_with("kwoty w EUR"));
    }

    #[test]
    fn book_gaps_count_increments_across_restarts() {
        let statuses = [
            serde_json::json!({"book_gaps": [2, 1]}),
            serde_json::json!({"book_gaps": [3, 1]}),
            serde_json::json!({"book_gaps": [0, 2]}),
            serde_json::json!({"book_gaps": [1, 2]}),
        ];
        let refs: Vec<&Value> = statuses.iter().collect();
        assert_eq!(book_gaps(&refs), 3);
        assert_eq!(book_gaps(&[]), 0);
    }

    #[test]
    fn daily_report_once_at_eight_polish_time() {
        let dir = std::env::temp_dir().join(format!("arbibot-daily-{}", std::process::id()));
        let eight = 1_791_784_800_000.0;
        let marker = daily_due(&dir, eight).expect("8:00 czasu polskiego");
        assert!(marker.exists());
        assert!(daily_due(&dir, eight + 60_000.0).is_none());
        assert!(daily_due_after(&dir, eight + 11.0 * 60_000.0, 600_000.0).is_none());
        assert!(daily_due(&dir, eight - HOUR_MS).is_none());
        fs::remove_dir_all(&dir).unwrap();

        let fallback = dir.with_extension("fallback");
        assert!(daily_due_after(&fallback, eight + 5.0 * 60_000.0, 600_000.0).is_none());
        assert!(daily_due_after(&fallback, eight + 11.0 * 60_000.0, 600_000.0).is_some());
        fs::remove_dir_all(&fallback).unwrap();
    }
}
