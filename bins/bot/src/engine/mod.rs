mod args;
mod live;
mod maker;
mod maker_live;
mod market;
mod orders;
mod rebalance;
mod status;
mod switch;
mod taker;
mod totals;
mod transfer;

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::AtomicU32;
use std::time::{Duration, Instant};

use account::{Bybit, Credentials, Fees, Okx, Scope};
use anyhow::{Context, Result, bail};
use chrono::DateTime;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::time::{interval, interval_at, sleep};
use venues::Venue;

use crate::book::{self, Book, Trade};
use crate::inventory::Inventory;
use crate::ledger::{Ledger, now_ms};
use crate::paper::Side;
use crate::selector;
use crate::telegram::{Notifier, Telegram};

pub use args::{Args, LiveArgs};
pub use live::live;
use maker::Maker;
use market::load_market;
pub use transfer::{TransferArgs, transfer};

const VENUES: [Venue; 2] = [Venue::Okx, Venue::Bybit];
const OKX: usize = 0;
const BYBIT: usize = 1;
const STATUS_EVERY: Duration = Duration::from_secs(60);
const STOP_FILE: &str = "STOP";
const DRY_JOURNAL: &str = "bot";
const MAX_ROUTE_COST: f64 = 0.01;
const REMAINDER_SLIPPAGE: f64 = 0.01;
const INVENTORY_SLIPPAGE: f64 = 0.003;
const SIZE_MARGIN: f64 = 0.01;

struct Accounts {
    okx: Okx,
    bybit: Bybit,
}

struct Market {
    base: String,
    quote: String,
    fees: [Fees; 2],
    tick: [f64; 2],
    step: f64,
    min_qty: f64,
    min_notional: f64,
    base_fee: [Option<f64>; 2],
    quote_fee: [Option<f64>; 2],
}

struct Plan {
    qty: f64,
    buy_limit: f64,
    sell_limit: f64,
    expected_bps: f64,
}

#[derive(Default)]
struct Stats {
    signals: u32,
    no_funds: u32,
    trades: u32,
    matched: u32,
    with_remainder: u32,
    unfilled: u32,
    pnl: f64,
    rebalances: u32,
    rebalance_cost: f64,
    switches: u32,
    switch_cost: f64,
    rebalance_trades: u32,
    rebalance_trade_pnl: f64,
    maker_fills: u32,
    maker_hedges: u32,
    maker_pnl: f64,
    hedge_misses: u32,
    outside_change: f64,
}

struct Holding {
    account: &'static str,
    asset: String,
    qty: f64,
    usd: Option<f64>,
}

struct Engine {
    market: Market,
    outside: [Vec<Holding>; 2],
    accounts: Accounts,
    live: Option<Accounts>,
    order_seq: AtomicU32,
    orders: Mutex<Vec<serde_json::Value>>,
    slack_bps: f64,
    sequential: bool,
    trade_rebalance: bool,
    restore_min_bps: f64,
    skew_bps: f64,
    lazy_rebalance: bool,
    hedge_while_paused: bool,
    hedge_topup: bool,
    hedge_leftovers: bool,
    fee_scale: f64,
    last_paused_hedge: Option<Instant>,
    rebalance_strict: bool,
    missed_since: [Option<Instant>; 2],
    day_rebalances: u32,
    day_failed_hedges: u32,
    totals: totals::Totals,
    blocked_since: [Option<Instant>; 2],
    rebalance_max_cost_bps: f64,
    last_trade_rebalance: Option<Instant>,
    http: reqwest::Client,
    data_dir: PathBuf,
    selection: market::Selection,
    switching: bool,
    pending_switch: Option<(String, u32)>,
    telegram: Option<Notifier>,
    last_blocked: String,
    day_trades: u32,
    maker: Option<Maker>,
    trades: Option<mpsc::UnboundedReceiver<Trade>>,
    maker_events: Option<mpsc::UnboundedReceiver<maker_live::Event>>,
    auto: Option<transfer::AutoTransfer>,
    books: [watch::Receiver<Book>; 2],
    latency: [Duration; 2],
    size: f64,
    min_bps: f64,
    daily_loss_limit: f64,
    transfer: Duration,
    inventory: Inventory,
    ledger: Ledger,
    stop_file: PathBuf,
    armed: [bool; 2],
    paused_until: Option<Instant>,
    halted: Option<String>,
    last_tick_ms: f64,
    last_report: Option<String>,
    day: String,
    day_pnl: f64,
    start_equity: f64,
    started: Instant,
    stats: Stats,
}

pub async fn dry_run(args: Args) -> Result<()> {
    run(args, None).await
}

fn amount(x: f64, decimals: usize) -> String {
    let text = format!("{x:.decimals$}");
    match text.strip_prefix('-') {
        Some(rest) if rest.chars().all(|c| c == '0' || c == '.') => rest.to_owned(),
        _ => text,
    }
}

fn price(x: f64) -> String {
    let digits = if x.abs() > 0.0 {
        5 - x.abs().log10().floor() as i32
    } else {
        0
    };
    let decimals = digits.max(6) as usize;
    format!("{x:.decimals$}")
}

fn http() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()?)
}

struct LiveStart {
    accounts: Accounts,
    buy_inventory: bool,
    confirmed: bool,
    hedge_leftovers: bool,
}

async fn run(args: Args, live: Option<LiveStart>) -> Result<()> {
    if !(0.0..=2.0).contains(&args.fee_scale) {
        bail!("--fee-scale musi być od 0 do 2 (podano {})", args.fee_scale);
    }
    if live.is_some() && (args.maker_latency || args.maker_net_secs.is_some()) {
        bail!("--maker-latency i --maker-net-secs działają tylko na sucho");
    }
    let http = http()?;
    let accounts = Accounts {
        okx: Okx::new(http.clone(), Credentials::load(Venue::Okx, Scope::Read)?),
        bybit: Bybit::new(http.clone(), Credentials::load(Venue::Bybit, Scope::Read)?),
    };
    let market = load_market(&args, &http, &accounts).await?;
    let (live, buy_inventory, confirmed, hedge_leftovers) = match live {
        Some(s) => (
            Some(s.accounts),
            s.buy_inventory,
            s.confirmed,
            s.hedge_leftovers,
        ),
        None => (None, false, true, false),
    };
    let (books, trades) = open_books(&market, args.maker && live.is_none());
    let mid = wait_for_books(&books).await?;
    let inventory = Inventory::new(args.capital, mid);
    let (label, journal) = match live {
        Some(_) => ("NA ŻYWO", "live"),
        None => ("na sucho", DRY_JOURNAL),
    };
    let telegram = match args.telegram {
        true => Some(Telegram::load()?.start(label, args.data_dir.join(STOP_FILE))),
        false => None,
    };
    let mut engine = Engine {
        outside: [Vec::new(), Vec::new()],
        start_equity: inventory.equity(mid),
        inventory,
        accounts,
        live,
        order_seq: AtomicU32::new(0),
        orders: Mutex::new(Vec::new()),
        slack_bps: args.slack_bps,
        sequential: args.sequential,
        trade_rebalance: args.trade_rebalance,
        restore_min_bps: args.restore_min_bps,
        skew_bps: args.skew_bps,
        lazy_rebalance: args.lazy_rebalance,
        hedge_while_paused: args.hedge_while_paused,
        hedge_topup: args.hedge_topup,
        hedge_leftovers,
        fee_scale: args.fee_scale,
        last_paused_hedge: None,
        rebalance_strict: args.rebalance_strict,
        missed_since: [None, None],
        day_rebalances: 0,
        day_failed_hedges: 0,
        totals: totals::Totals::default(),
        blocked_since: [None, None],
        rebalance_max_cost_bps: args.rebalance_max_cost_bps,
        last_trade_rebalance: None,
        http,
        data_dir: args.data_dir.clone(),
        selection: market::Selection::of(&args),
        switching: args.switch,
        pending_switch: None,
        telegram,
        last_blocked: String::new(),
        day_trades: 0,
        maker: args.maker.then(|| {
            let size = args.maker_size.unwrap_or(args.size);
            Maker::new(size, args.maker_min_bps, args.requote_ms, args.maker_rest).simulate(
                args.maker_latency
                    .then(|| Duration::from_millis(args.okx_latency_ms)),
                args.maker_net_secs.map(Duration::from_secs),
            )
        }),
        trades,
        maker_events: None,
        auto: None,
        books,
        latency: [
            Duration::from_millis(args.okx_latency_ms),
            Duration::from_millis(args.bybit_latency_ms),
        ],
        size: args.size,
        min_bps: args.min_bps,
        daily_loss_limit: args.daily_loss_limit,
        transfer: Duration::from_secs(args.transfer_mins * 60),
        ledger: Ledger::new(args.data_dir.join(journal))?,
        stop_file: args.data_dir.join(STOP_FILE),
        armed: [true; 2],
        paused_until: None,
        halted: None,
        last_tick_ms: now_ms(),
        last_report: None,
        day: selector::utc_date(now_ms()),
        day_pnl: 0.0,
        started: Instant::now(),
        stats: Stats::default(),
        market,
    };

    let result = engine.work(&args, mid, buy_inventory, confirmed).await;
    engine.stop_live_maker().await;
    if let Err(e) = &result {
        engine.tell(format!("BŁĄD, bot kończy pracę: {e:#}"));
    }
    let summary = engine.summary();
    if let Some(telegram) = engine.telegram.take() {
        telegram.close().await;
    }
    result.and(summary)
}

fn start_options(args: &Args, hedge_leftovers: bool) -> Value {
    json!({
        "capital": args.capital,
        "size": args.size,
        "min_bps": args.min_bps,
        "slack_bps": args.slack_bps,
        "sequential": args.sequential,
        "trade_rebalance": args.trade_rebalance,
        "restore_min_bps": args.restore_min_bps,
        "skew_bps": args.skew_bps,
        "lazy_rebalance": args.lazy_rebalance,
        "rebalance_max_cost_bps": args.rebalance_max_cost_bps,
        "rebalance_strict": args.rebalance_strict,
        "maker": args.maker,
        "maker_min_bps": args.maker_min_bps,
        "maker_size": args.maker_size.unwrap_or(args.size),
        "maker_rest": args.maker_rest,
        "latency_ms": [args.okx_latency_ms, args.bybit_latency_ms],
        "fee_scale": args.fee_scale,
        "switch": args.switch,
        "review_hours": args.review_hours,
        "switch_maker_hours": args.switch_maker_hours,
        "switch_confirm_days": args.switch_confirm_days,
        "switch_any_route": args.switch_any_route,
        "maker_latency": args.maker_latency,
        "maker_net_secs": args.maker_net_secs,
        "hedge_topup": args.hedge_topup,
        "hedge_while_paused": args.hedge_while_paused,
        "hedge_leftovers": hedge_leftovers,
    })
}

async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut term) => tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        },
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

impl Engine {
    async fn work(
        &mut self,
        args: &Args,
        mid: f64,
        buy_inventory: bool,
        confirmed: bool,
    ) -> Result<()> {
        self.check_stop_file()?;
        if self.live.is_some() {
            let buy_inventory = buy_inventory && self.halted.is_none();
            self.prepare_live(mid, buy_inventory, confirmed).await?;
            self.start_live_maker().await?;
            if args.auto_transfer {
                let (base, quote) = (self.market.base.clone(), self.market.quote.clone());
                let line = match transfer::Mover::new(&self.accounts, &base, &quote, true).await {
                    Ok(mover) => {
                        self.auto = Some(transfer::AutoTransfer::new(
                            mover,
                            args.max_transfers,
                            args.max_transfer_value,
                        ));
                        format!(
                            "Autorebalans włączony: do {} przelewów na dobę, do {} {quote} na przelew.",
                            args.max_transfers, args.max_transfer_value
                        )
                    }
                    Err(e) => format!("Autorebalans wyłączony ({e:#}); handel działa bez niego."),
                };
                println!("{line}");
                self.tell(line);
            }
            self.start_equity = self.inventory.equity(mid);
        }
        self.restore_day();
        let (mode, label) = match self.live {
            Some(_) => ("live", "NA ŻYWO"),
            None => ("dry-run", "na sucho"),
        };
        let mut row = start_options(args, self.hedge_leftovers);
        row["type"] = json!("start");
        row["mode"] = json!(mode);
        row["equity"] = json!(self.start_equity);
        row["mid"] = json!(mid);
        row["wallets"] = json!(self.inventory.wallets.map(|w| [w.base, w.quote]));
        row["pair"] = json!(format!("{}/{}", self.market.base, self.market.quote));
        row["auto_transfer"] = json!(self.auto.is_some());
        row["fees_taker"] = json!(self.market.fees.map(|f| f.taker));
        row["fees_maker"] = json!(self.market.fees.map(|f| f.maker));
        self.ledger.write(row)?;
        self.totals = totals::Totals::from_ledger(self.ledger.history());
        let started = self.start_text(args, label, mid);
        println!(
            "{started}\nZatrzymanie: Ctrl+C lub plik {}.\n",
            self.stop_file.display()
        );
        self.tell(started);
        self.check_loss_limit()?;
        self.check_stop_file()?;
        self.last_tick_ms = now_ms();

        let mut tick = interval(Duration::from_secs(1));
        let mut status = interval(STATUS_EVERY);
        status.tick().await;
        let review_every = Duration::from_secs_f64(args.review_hours.max(0.01) * 3600.0);
        let mut review = interval_at(tokio::time::Instant::now() + review_every, review_every);
        let mut transfers = interval(transfer::CHECK_EVERY);
        let mut sweep = interval(maker_live::SWEEP_EVERY);
        let shutdown = shutdown_signal();
        tokio::pin!(shutdown);
        'run: loop {
            let [mut okx_changes, mut bybit_changes] = self.books.clone();
            let mut trades = self.trades.take();
            let mut maker_events = self.maker_events.take();
            loop {
                tokio::select! {
                    _ = &mut shutdown => {
                        self.maker_events = maker_events.take();
                        break 'run;
                    }
                    Some(trade) = next(&mut trades) => self.on_trade(trade).await?,
                    Some(event) = next(&mut maker_events) => self.on_maker_event(event).await?,
                    changed = okx_changes.changed() => {
                        changed.context("feed OKX zakończony")?;
                        self.evaluate().await?;
                    }
                    changed = bybit_changes.changed() => {
                        changed.context("feed Bybit zakończony")?;
                        self.evaluate().await?;
                    }
                    _ = tick.tick() => self.tick()?,
                    _ = status.tick() => self.status()?,
                    _ = sweep.tick(), if self.live.is_some() => self.sweep_orders().await?,
                    _ = transfers.tick(), if self.auto.is_some() => self.transfer_step().await,
                    _ = review.tick(), if self.switching => match self.review().await {
                        Ok(true) => continue 'run,
                        Ok(false) => {}
                        Err(e) => println!("[{}] ocena par nieudana: {e:#}", clock()),
                    },
                }
            }
        }
        Ok(())
    }
}

impl Engine {
    fn start_text(&self, args: &Args, label: &str, mid: f64) -> String {
        let (base, q) = (&self.market.base, &self.market.quote);
        let mut lines = vec![format!("Start {label}: {base}/{q}")];
        if args.maker {
            lines.push(format!(
                "• maker: zlecenia po {} {q} na {}, marża od {} bp, zabezpieczenie na {}",
                args.maker_size.unwrap_or(args.size),
                VENUES[OKX].name(),
                args.maker_min_bps,
                VENUES[BYBIT].name()
            ));
        }
        lines.push(format!(
            "• taker: transakcja {} {q}, próg {} bp",
            args.size, args.min_bps
        ));
        lines.push(match args.trade_rebalance {
            false => "• rebalans handlem: wyłączony".to_owned(),
            true => format!(
                "• rebalans handlem: {}, koszt najwyżej {} bp",
                if args.lazy_rebalance {
                    "tylko po straconym sygnale"
                } else {
                    "po 15 min blokady"
                },
                args.rebalance_max_cost_bps
            ),
        });
        if args.maker && args.maker_rest {
            lines.push(
                "• maker po cenie progowej: zlecenie stoi tam, gdzie marża równa się progowi"
                    .to_owned(),
            );
        }
        if args.skew_bps > 0.0 {
            lines.push(format!(
                "• przechył progów według sald: {} bp",
                args.skew_bps
            ));
        }
        if args.rebalance_strict {
            lines.push(
                "• rebalans ścisły: reszta z limitem z planu, puste próby nie zużywają limitu"
                    .to_owned(),
            );
        }
        if args.fee_scale != 1.0 {
            lines.push(format!(
                "• prowizje ×{} (test): maker OKX {:.3}%, taker Bybit {:.3}%",
                args.fee_scale,
                self.market.fees[OKX].maker * 100.0,
                self.market.fees[BYBIT].taker * 100.0
            ));
        }
        if args.maker && args.hedge_topup {
            lines.push(
                "• reszty makera poniżej minimum giełdy zabezpieczane od razu ilością podniesioną do minimum"
                    .to_owned(),
            );
        }
        if args.hedge_while_paused {
            lines.push("• zabezpieczenia makera także w pauzie i po zatrzymaniu".to_owned());
        }
        lines.push(format!(
            "• dzienny limit straty: {} {q}",
            args.daily_loss_limit
        ));
        lines.push(String::new());
        lines.extend(self.capital_lines(self.start_equity, mid));
        lines.extend(self.outside_section(mid));
        lines.push(String::new());
        lines.push(self.totals.summary(
            q,
            Some(self.start_equity),
            Some((self.day_pnl, self.day_trades)),
        ));
        lines.join("\n")
    }

    async fn evaluate(&mut self) -> Result<()> {
        if self.halted.is_some() || self.paused_until.is_some_and(|t| Instant::now() < t) {
            self.cancel_quotes();
            if self.maker.is_some()
                && paused_hedge_due(
                    self.hedge_while_paused,
                    self.last_paused_hedge,
                    Instant::now(),
                )
            {
                self.last_paused_hedge = Some(Instant::now());
                for side in [Side::Buy, Side::Sell] {
                    self.hedge(side).await?;
                }
            }
            return Ok(());
        }
        if self.maker.is_some() {
            for side in [Side::Buy, Side::Sell] {
                self.hedge(side).await?;
            }
        }
        self.taker().await?;
        if self.trade_rebalance {
            self.rebalance_by_trade().await?;
        }
        self.refresh_quotes();
        Ok(())
    }

    fn mid(&self) -> Option<f64> {
        let (sum, n) = self
            .books
            .iter()
            .filter_map(|b| b.borrow().mid())
            .fold((0.0, 0), |(sum, n), mid| (sum + mid, n + 1));
        (n > 0).then(|| sum / f64::from(n))
    }

    fn tell(&self, text: impl Into<String>) {
        if let Some(telegram) = &self.telegram {
            telegram.send(text);
        }
    }
}

const PAUSED_HEDGE_EVERY: Duration = Duration::from_secs(10);

fn paused_hedge_due(enabled: bool, last: Option<Instant>, now: Instant) -> bool {
    enabled && last.is_none_or(|t| now.saturating_duration_since(t) >= PAUSED_HEDGE_EVERY)
}

async fn wait_for_books(books: &[watch::Receiver<Book>; 2]) -> Result<f64> {
    for _ in 0..60 {
        let mids: Vec<f64> = books.iter().filter_map(|b| b.borrow().mid()).collect();
        if mids.len() == 2 {
            return Ok(mids.iter().sum::<f64>() / 2.0);
        }
        sleep(Duration::from_secs(1)).await;
    }
    bail!("brak książek obu giełd po 60 s")
}

fn open_books(
    market: &Market,
    with_trades: bool,
) -> (
    [watch::Receiver<Book>; 2],
    Option<mpsc::UnboundedReceiver<Trade>>,
) {
    let bybit = book::spawn(Venue::Bybit, &market.base, &market.quote);
    if with_trades {
        let (okx, trades) = book::spawn_with_trades(&market.base, &market.quote);
        ([okx, bybit], Some(trades))
    } else {
        (
            [book::spawn(Venue::Okx, &market.base, &market.quote), bybit],
            None,
        )
    }
}

async fn next<T>(rx: &mut Option<mpsc::UnboundedReceiver<T>>) -> Option<T> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

fn clock() -> String {
    DateTime::from_timestamp_millis(now_ms() as i64)
        .map(|t| t.format("%H:%M:%S UTC").to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_start_row_records_the_safety_and_switch_options() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            args: Args,
        }
        let options = |words: &[&str], leftovers: bool| {
            start_options(&Cli::try_parse_from(words).unwrap().args, leftovers)
        };
        let off = options(&["bot"], false);
        for key in ["hedge_while_paused", "hedge_leftovers", "rebalance_strict"] {
            assert_eq!(off[key], json!(false), "{key}");
        }
        assert_eq!(off["switch_confirm_days"], Value::Null);
        let words = [
            "bot",
            "--hedge-while-paused",
            "--rebalance-strict",
            "--switch-maker-hours",
            "12",
            "--switch-confirm-days",
            "7",
        ];
        let on = options(&words, true);
        for key in ["hedge_while_paused", "hedge_leftovers", "rebalance_strict"] {
            assert_eq!(on[key], json!(true), "{key}");
        }
        assert_eq!(on["switch_confirm_days"], json!(7.0));
        assert!(Cli::try_parse_from(["bot", "--switch-confirm-days", "7"]).is_err());
    }

    #[test]
    fn paused_hedges_are_opt_in_and_spaced_out() {
        let now = Instant::now();
        assert!(!paused_hedge_due(false, None, now));
        assert!(paused_hedge_due(true, None, now));
        assert!(!paused_hedge_due(
            true,
            Some(now - Duration::from_secs(3)),
            now
        ));
        assert!(paused_hedge_due(
            true,
            Some(now - Duration::from_secs(11)),
            now
        ));
    }

    #[test]
    fn amounts_never_show_negative_zero() {
        assert_eq!(amount(-0.0, 4), "0.0000");
        assert_eq!(amount(-0.00001, 4), "0.0000");
        assert_eq!(amount(-1.5, 2), "-1.50");
        assert_eq!(amount(151.70371, 4), "151.7037");
    }

    #[test]
    fn prices_of_tiny_coins_keep_six_significant_digits() {
        assert_eq!(price(0.18234567), "0.182346");
        assert_eq!(price(1.5), "1.500000");
        assert_eq!(price(0.0000103456789), "0.0000103457");
        assert_eq!(price(0.00000001234), "0.0000000123400");
        assert_eq!(price(0.0), "0.000000");
    }
}
