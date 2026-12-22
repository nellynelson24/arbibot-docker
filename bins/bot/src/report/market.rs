use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use serde_json::Value;
use venues::Book;

use super::stats::pl_hour;
use super::{MIN_CASES, Run, executed, num, text};
use crate::selector::{MAX_GAP_BPS, MAX_SPREAD_BPS, MIN_VOLUME_USD, liquidity_issue_on, utc_date};

const MIN_OFFER: f64 = 5.0;

fn quote(pair: &str) -> &str {
    pair.split_once('/').map_or(pair, |(_, q)| q)
}

pub(super) fn market_section(
    (data_dir, books): (&Path, Option<&[Book; 3]>),
    run: Option<&Run>,
    runs: &[Run],
    (since, until): (f64, f64),
    full: &mut String,
    short: &mut String,
    advice: &mut Vec<String>,
) {
    let Some(run) = run else {
        return;
    };
    let pair = run.pair().unwrap_or_else(|| "STRK/USDC".to_owned());
    let min_bps = run.setting("min_bps").unwrap_or(35.0);
    let size = run.setting("size").unwrap_or(20.0);
    let fee_bps = run
        .start
        .as_ref()
        .and_then(|s| s["fees_taker"].as_array())
        .map(|f| f.iter().filter_map(Value::as_f64).fold(0.0, |a, b| a + b) * 1e4)
        .unwrap_or(35.0);

    let mut per_pair: BTreeMap<String, (usize, f64)> = BTreeMap::new();
    let mut hours: BTreeMap<i64, usize> = BTreeMap::new();
    let mut day = since;
    while day <= until + 86_400_000.0 {
        let path = data_dir
            .join("opportunities")
            .join(format!("{}.jsonl", utc_date(day)));
        day += 86_400_000.0;
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };
        for v in content
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        {
            let start = num(&v, "start_ms");
            let venues = [text(&v, "buy"), text(&v, "sell")];
            if v["type"] != "episode"
                || start < since
                || start > until
                || num(&v, "duration_ms") < 100.0
                || !(venues == ["okx", "bybit"] || venues == ["bybit", "okx"])
            {
                continue;
            }

            let net = v["best_net_bps"]
                .as_f64()
                .unwrap_or_else(|| num(&v, "first_gross_bps") - fee_bps);
            if net < min_bps {
                continue;
            }
            let Some(offer) = v["best_size"]
                .as_f64()
                .or_else(|| v["first_size"].as_f64())
                .filter(|&o| o >= MIN_OFFER)
            else {
                continue;
            };
            let e = per_pair.entry(text(&v, "pair").to_owned()).or_default();
            e.0 += 1;
            e.1 += net / 1e4 * size.min(offer);
            if text(&v, "pair") == pair {
                *hours.entry(pl_hour(start)).or_default() += 1;
            }
        }
    }
    let ours = per_pair.get(&pair).copied().unwrap_or_default();
    let executed = run.trades().iter().filter(|t| executed(t)).count();
    let _ = writeln!(
        full,
        "## Rynek według skanera (OKX ↔ Bybit, okazje, które w szczycie miały ≥ {min_bps} bp na czysto, ≥ 100 ms)\n\n- {pair}: {} okazji, szacunek {:+.3} USDC przy {size} USD; {} ({}) wykonał {executed} transakcji",
        ours.0,
        ours.1,
        run.label,
        run.settings()
    );
    if !hours.is_empty() {
        let _ = writeln!(
            full,
            "- Godziny okazji {pair} (czas polski): {}",
            hours
                .iter()
                .map(|(h, n)| format!("{h:02}:00 {n}"))
                .collect::<Vec<_>>()
                .join(" | ")
        );
    }
    let mut ranked: Vec<(&String, &(usize, f64))> = per_pair.iter().collect();
    ranked.sort_by(|a, b| b.1.1.total_cmp(&a.1.1));
    let rejected: Vec<(String, String)> = books.map_or_else(Vec::new, |b| {
        ranked
            .iter()
            .filter_map(|(p, _)| {
                liquidity_issue_on(p, [&b[0], &b[1]], ["OKX", "Bybit"], MIN_VOLUME_USD)
                    .map(|r| ((*p).clone(), r))
            })
            .collect()
    });
    ranked.retain(|(p, _)| rejected.iter().all(|(r, _)| r != *p));
    if let Some((_, reason)) = rejected.iter().find(|(p, _)| *p == pair) {
        advice.push(format!(
            "Para {pair} nie przechodzi filtrów płynności ({reason}): rozważ inną parę."
        ));
    }
    let _ = writeln!(
        full,
        "\n| Para | okazje | szacunek USDC (szczyty luk, bez przelewów) |\n|---|---|---|"
    );
    for (p, (n, profit)) in ranked.iter().take(8) {
        let _ = writeln!(full, "| {p} | {n} | {profit:+.3} |");
    }
    let _ = writeln!(full);
    match books {
        Some(_) if !rejected.is_empty() => {
            let _ = writeln!(
                full,
                "Pominięte przez filtry płynności (obrót 24 h ≥ {:.0} tys. USD i spread ≤ {MAX_SPREAD_BPS} bp na obu giełdach, różnica cen ≤ {MAX_GAP_BPS} bp): {}\n",
                MIN_VOLUME_USD / 1e3,
                rejected
                    .iter()
                    .take(8)
                    .map(|(p, r)| format!("{p} ({r})"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        Some(_) => {}
        None => {
            let _ = writeln!(
                full,
                "Bez filtrów płynności: notowania giełd były niedostępne.\n"
            );
        }
    }
    let same_quote: Vec<String> = ranked
        .iter()
        .filter(|(p, _)| quote(p) == quote(&pair))
        .take(3)
        .map(|(p, (n, _))| format!("{p} {n}"))
        .collect();
    let _ = writeln!(
        short,
        "\nSkaner (≥ {min_bps} bp): {pair} {} okazji; najwięcej: {}",
        ours.0,
        if same_quote.is_empty() {
            "brak".to_owned()
        } else {
            same_quote.join(", ")
        }
    );
    if let Some((best, (n, profit))) = ranked.first()
        && **best != pair
        && quote(best) == quote(&pair)
        && *n >= MIN_CASES
        && *profit > 2.0 * ours.1
    {
        let tested = runs
            .iter()
            .find(|r| r.pair().as_deref() == Some(best.as_str()));
        let verdict = match tested {
            Some(r) if r.total() <= 0.0 => format!(
                "Na sucho ({}) {best} dał {:+.3} z kosztami przelewów: na razie się nie opłaca.",
                r.label,
                r.total()
            ),
            Some(r) => format!(
                "Na sucho ({}) {best} dał {:+.3} z kosztami przelewów. Jeśli powtórzy się kilka dni, rozważ go jako drugą parę.",
                r.label,
                r.total()
            ),
            None => "Sprawdź go najpierw na sucho.".to_owned(),
        };
        advice.push(format!(
            "Skaner: {best} miał {n} okazji (szacunek {profit:+.3} ze szczytów luk, bez przelewów) wobec {pair} ({:+.3}). {verdict}",
            ours.1
        ));
    }
}
