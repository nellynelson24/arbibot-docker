use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{Value, json};

use super::maker_live::LiveMaker;
use super::orders::{ceil_to, floor_to, side_id};
use super::taker::books_fresh;
use super::totals::Kind;
use super::{BYBIT, Engine, OKX, REMAINDER_SLIPPAGE, VENUES, clock, price};
use crate::book::{Book, Trade};
use crate::inventory::Wallet;
use crate::ledger::now_ms;
use crate::paper::{Fill, Side};

const HEDGE_SLIPPAGE: f64 = 0.005;
const MAX_FAILED_HEDGES: u32 = 3;
const REST_SLACK_BPS: f64 = 1e-6;
const NET_LIMIT_SLACK: f64 = 0.01;
const TOPUP_MARGIN: f64 = 0.01;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Spent {
    Resting,
    Margin,
    Skew,
    Funds,
    Other,
}

impl Spent {
    const ALL: [Spent; 5] = [
        Spent::Resting,
        Spent::Margin,
        Spent::Skew,
        Spent::Funds,
        Spent::Other,
    ];

    pub(crate) fn id(self) -> &'static str {
        match self {
            Spent::Resting => "resting",
            Spent::Margin => "margin",
            Spent::Skew => "skew",
            Spent::Funds => "funds",
            Spent::Other => "other",
        }
    }
}

pub(super) struct Resting {
    pub(super) price: f64,
    pub(super) qty: f64,
    queue_ahead: f64,
    pub(super) id: Option<String>,
    active_from: Option<Instant>,
}

pub(super) struct Ghost {
    pub(super) side: usize,
    pub(super) order: Resting,
    until: Instant,
}

#[derive(Default)]
pub(super) struct Maker {
    size: f64,
    min_bps: f64,
    requote: Duration,
    rest: bool,
    latency: Option<Duration>,
    net: Option<Duration>,
    pub(super) ghosts: Vec<Ghost>,
    secs: [[f64; 5]; 2],
    spent_since: [Option<(Spent, Instant)>; 2],
    pub(super) quotes: [Option<Resting>; 2],
    last_quoted: [Option<Instant>; 2],
    pub(super) unhedged: [f64; 2],
    pub(super) unhedged_cash: [f64; 2],
    pub(super) filled_at: [Option<Instant>; 2],
    pub(super) live: Option<LiveMaker>,
}

impl Maker {
    pub(super) fn new(size: f64, min_bps: f64, requote_ms: u64, rest: bool) -> Self {
        Maker {
            size,
            min_bps,
            requote: Duration::from_millis(requote_ms),
            rest,
            ..Maker::default()
        }
    }

    pub(super) fn simulate(self, latency: Option<Duration>, net: Option<Duration>) -> Self {
        Maker {
            latency,
            net,
            ..self
        }
    }

    pub(super) fn reset(&mut self) {
        *self = Maker {
            size: self.size,
            min_bps: self.min_bps,
            requote: self.requote,
            rest: self.rest,
            latency: self.latency,
            net: self.net,
            ..Maker::default()
        };
    }

    pub(super) fn replace(&mut self, i: usize, quote: Option<Resting>, placed: bool, now: Instant) {
        self.ghosts.retain(|g| g.until > now);
        let old = std::mem::replace(&mut self.quotes[i], quote);
        if let (Some(order), Some(latency)) = (old, self.latency)
            && (placed || self.quotes[i].is_none())
            && order.qty > 0.0
        {
            self.ghosts.push(Ghost {
                side: i,
                order,
                until: now + latency,
            });
        }
    }

    pub(super) fn match_trade(
        &mut self,
        price: f64,
        qty: f64,
        now: Instant,
    ) -> Vec<(Side, f64, f64)> {
        self.ghosts.retain(|g| g.until > now);
        let mut fills = Vec::new();
        for side in [Side::Buy, Side::Sell] {
            let i = index(side);
            let mut orders: Vec<(Option<usize>, f64)> = self
                .ghosts
                .iter()
                .enumerate()
                .filter(|(_, g)| g.side == i)
                .map(|(k, g)| (Some(k), g.order.price))
                .collect();
            if let Some(q) = &self.quotes[i]
                && q.active_from.is_none_or(|t| t <= now)
            {
                orders.push((None, q.price));
            }
            orders.sort_by(|a, b| match side {
                Side::Buy => b.1.total_cmp(&a.1),
                Side::Sell => a.1.total_cmp(&b.1),
            });
            let mut left = qty;
            for (id, _) in orders {
                let order = match id {
                    Some(k) => &mut self.ghosts[k].order,
                    None => self.quotes[i].as_mut().expect("checked above"),
                };
                let filled = match_trade(order, side, price, left);
                if filled <= 0.0 {
                    continue;
                }
                left -= filled;
                fills.push((side, filled, order.price));
                if id.is_none() && order.qty <= f64::EPSILON * filled {
                    self.quotes[i] = None;
                }
            }
        }
        self.ghosts.retain(|g| g.order.qty > 0.0);
        fills
    }

    pub(super) fn record_fill(&mut self, i: usize, qty: f64, cash: f64, now: Instant) {
        self.unhedged[i] += qty;
        self.unhedged_cash[i] += cash;
        self.filled_at[i].get_or_insert(now);
    }

    pub(super) fn settle(&mut self, i: usize, hedged: f64) -> f64 {
        let share = if self.unhedged[i] > 0.0 {
            hedged / self.unhedged[i]
        } else {
            1.0
        };
        let cash = self.unhedged_cash[i] * share;
        self.unhedged[i] -= hedged;
        self.unhedged_cash[i] -= cash;
        cash
    }

    pub(super) fn net(&mut self) -> Option<(f64, [f64; 2])> {
        self.net?;
        let qty = self.unhedged[0].min(self.unhedged[1]);
        if qty <= 0.0 {
            return None;
        }
        let cash = [0, 1].map(|i| self.unhedged_cash[i] * (qty / self.unhedged[i]).min(1.0));
        for (i, part) in cash.iter().enumerate() {
            self.unhedged[i] -= qty;
            self.unhedged_cash[i] -= part;
        }
        Some((qty, cash))
    }

    pub(super) fn hedge_due(&self, i: usize, now: Instant) -> bool {
        let Some(window) = self.net else {
            return true;
        };
        if self.unhedged[i] <= 0.0 {
            return false;
        }
        let waited = self.filled_at[i].is_none_or(|t| now.saturating_duration_since(t) >= window);
        waited || self.unhedged_cash[i].abs() > self.size * (1.0 + NET_LIMIT_SLACK)
    }

    pub(super) fn spend(&mut self, i: usize, state: Spent, now: Instant) {
        if let Some((last, since)) = self.spent_since[i] {
            self.secs[i][last as usize] += now.saturating_duration_since(since).as_secs_f64();
        }
        self.spent_since[i] = Some((state, now));
    }

    pub(super) fn quote_time(&mut self, now: Instant) -> Value {
        for i in 0..2 {
            if let Some((state, _)) = self.spent_since[i] {
                self.spend(i, state, now);
            }
        }
        let side = |i: usize| -> Value {
            Spent::ALL
                .iter()
                .map(|s| {
                    (
                        s.id().to_owned(),
                        json!((self.secs[i][*s as usize] * 10.0).round() / 10.0),
                    )
                })
                .collect::<serde_json::Map<String, Value>>()
                .into()
        };
        json!({"buy": side(0), "sell": side(1)})
    }
}

pub(super) fn index(side: Side) -> usize {
    match side {
        Side::Buy => 0,
        Side::Sell => 1,
    }
}

fn opposite(side: Side) -> Side {
    match side {
        Side::Buy => Side::Sell,
        Side::Sell => Side::Buy,
    }
}

impl Engine {
    pub(super) fn refresh_quotes(&mut self) {
        let Some(maker) = &self.maker else {
            return;
        };
        let (size, min_bps, requote, rest) = (maker.size, maker.min_bps, maker.requote, maker.rest);
        let skew = self.skew();
        let connected = maker.live.as_ref().is_none_or(|l| l.connected);
        let old = [0, 1].map(|i| maker.quotes[i].as_ref().and_then(|q| q.id.clone()));
        let mut next: [Option<Option<Resting>>; 2] = [None, None];
        let mut placed = [false; 2];
        let mut spent = [Spent::Other; 2];
        let now = Instant::now();
        let (step, tick) = (self.market.step, self.market.tick[OKX]);
        {
            let okx = self.books[OKX].borrow();
            let bybit = self.books[BYBIT].borrow();
            let fresh = connected && books_fresh([&okx, &bybit], Instant::now());
            for side in [Side::Buy, Side::Sell] {
                let i = index(side);
                let levels = match side {
                    Side::Buy => &okx.bids,
                    Side::Sell => &okx.asks,
                };
                let Some(&(best, best_qty)) = levels.first().filter(|_| fresh) else {
                    next[i] = Some(None);
                    continue;
                };
                let maker = self.maker.as_ref().expect("checked above");
                let can_place = maker.last_quoted[i].is_none_or(|t| t.elapsed() >= requote);
                let threshold = min_bps - skew[i];
                let target = match rest {
                    true => self.rest_target(side, best, size, threshold, &bybit),
                    false => Some((best, floor_to(size / best, step))),
                };
                let mut current = maker.quotes[i]
                    .as_ref()
                    .map(|q| (q.price, q.qty, q.queue_ahead, q.id.clone(), q.active_from));

                if let Some((price, ..)) = current {
                    let moved = match (rest, target) {
                        (true, Some((target, _))) => (target - price).abs() > tick / 2.0,
                        (true, None) => false,
                        (false, _) => match side {
                            Side::Buy => best > price,
                            Side::Sell => best < price,
                        },
                    };
                    if moved && can_place {
                        current = None;
                    }
                }
                let (price, qty) = match (&current, target) {
                    (Some(q), _) => (q.0, floor_to(size / q.0, step)),
                    (None, Some(target)) => target,
                    (None, None) => {
                        next[i] = Some(None);
                        continue;
                    }
                };
                let sized = qty >= self.market.min_qty && qty * price >= self.market.min_notional;
                let slack = if rest { REST_SLACK_BPS } else { 0.0 };
                let reason = idle_reason(
                    self.maker_funded(side, price, qty, &bybit),
                    sized,
                    self.maker_edge(side, price, qty, &bybit),
                    min_bps,
                    threshold - slack,
                );
                next[i] = Some(match (reason, current) {
                    (Some(_), _) => None,
                    (None, Some((price, qty, queue_ahead, id, active_from))) => Some(Resting {
                        price,
                        qty,
                        queue_ahead,
                        id,
                        active_from,
                    }),
                    (None, None) if can_place => {
                        placed[i] = true;
                        Some(Resting {
                            price,
                            qty,
                            queue_ahead: if rest {
                                level_qty(levels, price)
                            } else {
                                best_qty
                            },
                            id: None,
                            active_from: maker.latency.map(|l| now + l),
                        })
                    }
                    (None, None) => None,
                });
                spent[i] = match (reason, &next[i]) {
                    (Some(reason), _) => reason,
                    (None, Some(Some(_))) => Spent::Resting,
                    _ => Spent::Other,
                };
            }
        }
        let maker = self.maker.as_mut().expect("checked above");
        for i in 0..2 {
            if let Some(quote) = next[i].take() {
                maker.replace(i, quote, placed[i], now);
            }
            if placed[i] {
                maker.last_quoted[i] = Some(now);
            }
            maker.spend(i, spent[i], now);
        }
        self.send_quotes(old, placed);
    }

    fn rest_target(
        &self,
        side: Side,
        best: f64,
        size: f64,
        threshold: f64,
        bybit: &Book,
    ) -> Option<(f64, f64)> {
        let fees = (self.market.fees[OKX].maker, self.market.fees[BYBIT].taker);
        let (step, tick) = (self.market.step, self.market.tick[OKX]);
        let hedge_at = |qty: f64| match side {
            Side::Buy => bybit.sell_fill(qty).map(|f| f.0),
            Side::Sell => bybit.buy_fill(qty).map(|f| f.0),
        };
        let first = rest_price(
            side,
            hedge_at(floor_to(size / best, step))?,
            fees,
            threshold,
            best,
            tick,
        );
        let qty = floor_to(size / first, step);
        Some((
            rest_price(side, hedge_at(qty)?, fees, threshold, best, tick),
            qty,
        ))
    }

    fn fill_edge(&self, side: Side, price: f64, qty: f64) -> (Option<f64>, f64) {
        let min_bps = self.maker.as_ref().map_or(0.0, |m| m.min_bps);
        let threshold = min_bps - self.skew()[index(side)];
        let bybit = self.books[BYBIT].borrow();
        (self.maker_edge(side, price, qty, &bybit), threshold)
    }

    fn maker_edge(&self, side: Side, price: f64, qty: f64, bybit: &Book) -> Option<f64> {
        let (maker_fee, taker_fee) = (self.market.fees[OKX].maker, self.market.fees[BYBIT].taker);
        let net = match side {
            Side::Sell => price * (1.0 - maker_fee) / (bybit.buy_fill(qty)?.0 * (1.0 + taker_fee)),
            Side::Buy => bybit.sell_fill(qty)?.0 * (1.0 - taker_fee) / (price * (1.0 + maker_fee)),
        };
        Some((net - 1.0) * 1e4)
    }

    fn maker_funded(&self, side: Side, price: f64, qty: f64, bybit: &Book) -> bool {
        let hedge_fee = self.market.fees[BYBIT].taker;
        let [okx, hedge] = match &self.maker {
            Some(m) => reserve(
                self.inventory.wallets,
                &self.replaced_orders(),
                (m.unhedged, m.unhedged_cash),
                [self.market.fees[OKX].maker, hedge_fee],
            ),
            None => self.inventory.wallets,
        };
        match side {
            Side::Sell => {
                bybit.buy_fill(qty).is_some_and(|(_, worst)| {
                    hedge.quote >= qty * worst * (1.0 + HEDGE_SLIPPAGE) * (1.0 + hedge_fee)
                }) && okx.base >= qty
            }
            Side::Buy => {
                okx.quote >= qty * price * (1.0 + self.market.fees[OKX].maker) && hedge.base >= qty
            }
        }
    }

    pub(super) async fn on_trade(&mut self, trade: Trade) -> Result<()> {
        if self.halted.is_some() || self.live.is_some() {
            return Ok(());
        }
        let Some(maker) = &mut self.maker else {
            return Ok(());
        };
        let filled_sides = maker.match_trade(trade.price, trade.qty, Instant::now());
        for &(side, qty, price) in &filled_sides {
            self.book_maker_fill(
                side,
                qty,
                qty * price,
                ("trade", json!([trade.price, trade.qty])),
            )?;
        }
        if !filled_sides.is_empty() {
            self.net_maker()?;
        }
        for side in [Side::Buy, Side::Sell] {
            if filled_sides.iter().any(|f| f.0 == side) {
                self.hedge(side).await?;
            }
        }
        Ok(())
    }

    fn net_maker(&mut self) -> Result<()> {
        let (step, min_qty, min_notional) = (
            self.market.step,
            self.market.min_qty,
            self.market.min_notional,
        );
        let Some(maker) = &mut self.maker else {
            return Ok(());
        };
        let first = match maker.filled_at {
            [Some(buy), Some(sell)] if sell < buy => 1,
            _ => 0,
        };
        let Some((qty, cash)) = maker.net() else {
            return Ok(());
        };
        let prices = cash.map(|c| c.abs() / qty);
        for (i, &at) in prices.iter().enumerate() {
            if below_minimum(maker.unhedged[i], at, step, (min_qty, min_notional)) {
                maker.filled_at[i] = None;
            }
        }
        let pnl = cash[0] + cash[1];
        let notional = cash[first].abs();
        self.stats.maker_hedges += 1;
        self.stats.maker_pnl += pnl;
        self.stats.pnl += pnl;
        self.day_pnl += pnl;
        self.day_trades += 1;
        self.totals.add(Kind::Maker, pnl);
        println!(
            "[{}] maker: netowanie {qty:.4} {} kupna po {} i sprzedaży po {} na OKX EEA bez zabezpieczenia: wynik {pnl:+.4} {} ({:+.1} bp)",
            clock(),
            self.market.base,
            price(prices[0]),
            price(prices[1]),
            self.market.quote,
            pnl / notional * 1e4
        );
        self.ledger.write(json!({
            "type": "maker_hedge",
            "net": true,
            "side": side_id([Side::Buy, Side::Sell][first]),
            "qty": qty,
            "net_price": prices[1 - first],
            "pnl": pnl,
            "pnl_bps": pnl / notional * 1e4,
            "missed": 0.0,
        }))?;
        self.last_tick_ms = now_ms();
        self.check_loss_limit()
    }

    pub(super) fn book_maker_fill(
        &mut self,
        side: Side,
        qty: f64,
        value: f64,
        (key, detail): (&str, Value),
    ) -> Result<()> {
        let (expected, threshold) = self.fill_edge(side, value / qty, qty);
        let fee = self.market.fees[OKX].maker;
        let cash = self.inventory.wallets[OKX].book(side, qty, value, fee);
        if let Some(maker) = &mut self.maker {
            maker.record_fill(index(side), qty, cash, Instant::now());
        }
        self.stats.maker_fills += 1;
        let mut line = json!({
            "type": "maker_fill",
            "side": side_id(side),
            "price": value / qty,
            "qty": qty,
            "expected_bps": expected,
            "threshold_bps": threshold,
        });
        line[key] = detail;
        self.ledger.write(line)
    }

    pub(super) async fn hedge(&mut self, side: Side) -> Result<()> {
        let i = index(side);
        let Some(maker) = &self.maker else {
            return Ok(());
        };
        if !maker.hedge_due(i, Instant::now()) {
            return Ok(());
        }
        let m = &self.market;
        let unhedged = maker.unhedged[i];
        let since_fill_ms = maker.filled_at[i].map(|t| t.elapsed().as_secs_f64() * 1e3);
        let hedge_side = opposite(side);
        let (top, book_age_ms) = {
            let book = self.books[BYBIT].borrow();
            let top = match hedge_side {
                Side::Buy => book.asks.first().map(|l| l.0),
                Side::Sell => book.bids.first().map(|l| l.0),
            };
            (top, book.updated.map(|t| t.elapsed().as_secs_f64() * 1e3))
        };
        let Some(top) = top else {
            return Ok(());
        };
        let Some(qty) = hedge_qty(
            unhedged,
            top,
            m.step,
            (m.min_qty, m.min_notional),
            self.hedge_topup,
        ) else {
            return Ok(());
        };
        let limit = match hedge_side {
            Side::Buy => top * (1.0 + HEDGE_SLIPPAGE),
            Side::Sell => top * (1.0 - HEDGE_SLIPPAGE),
        };
        let mut probe =
            json!({"top": top, "book_age_ms": book_age_ms, "since_fill_ms": since_fill_ms});
        if topped_up(qty, unhedged, m.step) {
            probe["topup_from"] = json!(unhedged);
        }
        let fill = match self.ioc(BYBIT, hedge_side, qty, limit).await {
            Ok(fill) => fill,
            Err(e) if self.live.is_some() && may_flatten(&e, self.day_failed_hedges) => {
                self.day_failed_hedges += 1;
                return self.flatten(side, qty, format!("{e:#}"), probe).await;
            }
            Err(e) if self.live.is_some() => {
                self.halt_once(format!(
                    "błąd zabezpieczenia makera na Bybit ({e:#}) — sprawdź salda na giełdach"
                ))?;
                self.last_tick_ms = now_ms();
                return self.resync().await;
            }
            Err(e) => return Err(e),
        };
        if fill.qty <= 0.0 {
            self.stats.hedge_misses += 1;
            let mut miss = probe;
            miss["type"] = json!("hedge_miss");
            miss["side"] = json!(side_id(side));
            miss["qty"] = json!(qty);
            miss["orders"] = json!(self.take_orders());
            return self.ledger.write(miss);
        }
        self.book_hedge(side, BYBIT, qty, fill, probe).await
    }

    async fn flatten(&mut self, side: Side, qty: f64, reason: String, probe: Value) -> Result<()> {
        let close = opposite(side);
        let limit = {
            let book = self.books[OKX].borrow();
            match close {
                Side::Sell => book.bids.first().map(|l| l.0 * (1.0 - REMAINDER_SLIPPAGE)),
                Side::Buy => book.asks.first().map(|l| l.0 * (1.0 + REMAINDER_SLIPPAGE)),
            }
        };
        let line = format!(
            "maker: zabezpieczenie na Bybit EU odrzucone ({reason}) — domykam {qty} {} na OKX EEA",
            self.market.base
        );
        println!("[{}] {line}", clock());
        self.tell(line);
        let fill = match limit {
            Some(limit) => self.ioc(OKX, close, qty, limit).await,
            None => Err(anyhow::anyhow!("brak ceny na OKX EEA")),
        };
        match fill {
            Ok(fill) if fill.qty > 0.0 => {
                let mut probe = probe;
                probe["flatten"] = json!(reason);
                self.book_hedge(side, OKX, qty, fill, probe).await
            }
            Ok(_) => Ok(()),
            Err(e) => {
                self.halt_once(format!(
                    "zabezpieczenie makera odrzucone na Bybit ({reason}), a domknięcie na OKX nieudane ({e:#}) — sprawdź salda na giełdach"
                ))?;
                self.last_tick_ms = now_ms();
                self.resync().await
            }
        }
    }

    async fn book_hedge(
        &mut self,
        side: Side,
        venue: usize,
        qty: f64,
        fill: Fill,
        mut detail: Value,
    ) -> Result<()> {
        let i = index(side);
        let close = opposite(side);
        let fee = self.market.fees[venue].taker;
        let cash = self.inventory.wallets[venue].book(close, fill.qty, fill.value(), fee);
        let (step, min_qty, min_notional) = (
            self.market.step,
            self.market.min_qty,
            self.market.min_notional,
        );
        let maker = self.maker.as_mut().expect("checked above");
        let maker_cash = maker.settle(i, fill.qty);
        if below_minimum(
            maker.unhedged[i],
            fill.avg_price,
            step,
            (min_qty, min_notional),
        ) {
            maker.filled_at[i] = None;
        }
        let pnl = maker_cash + cash;
        let missed = shortfall(qty, fill.qty, step);
        if missed > 0.0 {
            self.stats.hedge_misses += 1;
        }
        self.stats.maker_hedges += 1;
        self.stats.maker_pnl += pnl;
        self.stats.pnl += pnl;
        self.day_pnl += pnl;
        self.day_trades += 1;
        self.totals.add(Kind::Maker, pnl);
        let notional = maker_cash.abs();
        let line = format!(
            "maker: {} {:.4} {} na OKX EEA, {} na {} po {}: wynik {:+.4} {} ({:+.1} bp)",
            match side {
                Side::Buy => "kupno",
                Side::Sell => "sprzedaż",
            },
            fill.qty,
            self.market.base,
            if venue == OKX {
                "domknięcie"
            } else {
                "zabezpieczenie"
            },
            VENUES[venue].name(),
            price(fill.avg_price),
            pnl,
            self.market.quote,
            pnl / notional * 1e4
        );
        println!("[{}] {line}", clock());
        if self.live.is_some() {
            self.tell(line);
        }
        detail["type"] = json!("maker_hedge");
        detail["side"] = json!(side_id(side));
        detail["qty"] = json!(fill.qty);
        detail["hedge_price"] = json!(fill.avg_price);
        detail["pnl"] = json!(pnl);
        detail["pnl_bps"] = json!(pnl / notional * 1e4);
        detail["missed"] = json!(missed);
        detail["orders"] = json!(self.take_orders());
        self.ledger.write(detail)?;
        if self.live.is_some() {
            self.resync().await?;
        }
        self.last_tick_ms = now_ms();
        self.check_loss_limit()
    }
}

pub(super) fn hedge_qty(
    unhedged: f64,
    price: f64,
    step: f64,
    (min_qty, min_notional): (f64, f64),
    topup: bool,
) -> Option<f64> {
    let qty = floor_to(unhedged, step);
    if qty >= min_qty && qty * price >= min_notional {
        return Some(qty);
    }
    if !topup || unhedged <= 0.0 {
        return None;
    }
    let worst = price * (1.0 - HEDGE_SLIPPAGE);
    let need =
        ceil_to(min_notional * (1.0 + TOPUP_MARGIN) / worst, step).max(ceil_to(min_qty, step));
    (unhedged >= need / 2.0).then_some(need)
}

fn topped_up(qty: f64, unhedged: f64, step: f64) -> bool {
    qty > floor_to(unhedged, step)
}

fn idle_reason(
    funded: bool,
    sized: bool,
    edge: Option<f64>,
    min_bps: f64,
    threshold: f64,
) -> Option<Spent> {
    if !funded {
        return Some(Spent::Funds);
    }
    if !sized {
        return Some(Spent::Other);
    }
    match edge {
        None => Some(Spent::Other),
        Some(e) if e >= threshold => None,
        Some(e) if e >= min_bps => Some(Spent::Skew),
        Some(_) => Some(Spent::Margin),
    }
}

pub(super) fn rest_price(
    side: Side,
    hedge: f64,
    (maker_fee, taker_fee): (f64, f64),
    threshold_bps: f64,
    best: f64,
    tick: f64,
) -> f64 {
    let margin = 1.0 + threshold_bps / 1e4;
    match side {
        Side::Buy => floor_to(
            hedge * (1.0 - taker_fee) / ((1.0 + maker_fee) * margin),
            tick,
        )
        .min(best),
        Side::Sell => {
            ceil_to(hedge * (1.0 + taker_fee) * margin / (1.0 - maker_fee), tick).max(best)
        }
    }
}

fn level_qty(levels: &[(f64, f64)], price: f64) -> f64 {
    levels
        .iter()
        .find(|l| (l.0 - price).abs() <= price * 1e-9)
        .map_or(0.0, |l| l.1)
}

fn match_trade(quote: &mut Resting, side: Side, price: f64, qty: f64) -> f64 {
    let tolerance = quote.price * 1e-9;
    let through = match side {
        Side::Sell => price > quote.price + tolerance,
        Side::Buy => price < quote.price - tolerance,
    };
    let reaching = if through {
        qty
    } else if (price - quote.price).abs() <= tolerance {
        let reaching = qty - quote.queue_ahead;
        quote.queue_ahead = (quote.queue_ahead - qty).max(0.0);
        reaching.max(0.0)
    } else {
        0.0
    };
    let filled = reaching.min(quote.qty);
    quote.qty -= filled;
    filled
}

fn may_flatten(e: &anyhow::Error, failed_today: u32) -> bool {
    account::rejected(e) && failed_today < MAX_FAILED_HEDGES
}

pub(super) fn reserve(
    mut w: [Wallet; 2],
    orders: &[(Side, f64, f64)],
    (unhedged, unhedged_cash): ([f64; 2], [f64; 2]),
    [maker_fee, hedge_fee]: [f64; 2],
) -> [Wallet; 2] {
    let hedge_buy = |value: f64| value * (1.0 + HEDGE_SLIPPAGE) * (1.0 + hedge_fee);
    for &(side, open, price) in orders {
        match side {
            Side::Buy => {
                w[OKX].quote -= open * price * (1.0 + maker_fee);
                w[BYBIT].base -= open;
            }
            Side::Sell => {
                w[OKX].base -= open;
                w[BYBIT].quote -= hedge_buy(open * price);
            }
        }
    }
    w[BYBIT].base -= unhedged[index(Side::Buy)];
    w[BYBIT].quote -= hedge_buy(unhedged_cash[index(Side::Sell)].abs());
    w
}

pub(super) fn below_minimum(
    qty: f64,
    price: f64,
    step: f64,
    (min_qty, min_notional): (f64, f64),
) -> bool {
    let qty = floor_to(qty, step);
    qty < min_qty || qty * price < min_notional
}

fn shortfall(qty: f64, filled: f64, step: f64) -> f64 {
    let missed = qty - filled;
    if missed < step / 2.0 { 0.0 } else { missed }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leftovers_too_small_to_hedge_end_the_fill_timer() {
        assert!(below_minimum(0.1, 0.18, 0.1, (1.0, 1.0)));
        assert!(below_minimum(5.0, 0.18, 0.1, (1.0, 1.0)));
        assert!(!below_minimum(20.0, 0.18, 0.1, (1.0, 1.0)));
        assert!(below_minimum(0.06, 0.18, 0.1, (0.1, 1.0)));
    }

    #[test]
    fn a_leftover_below_the_exchange_minimum_is_topped_up_only_with_the_option() {
        let rules = (0.1, 5.0);
        let near = |q: Option<f64>, x: f64| q.is_some_and(|q| (q - x).abs() < 1e-9);
        assert!(near(hedge_qty(197.24, 0.1015, 0.1, rules, false), 197.2));
        assert_eq!(hedge_qty(39.924, 0.11549, 0.1, rules, false), None);
        let topped = hedge_qty(39.924, 0.11549, 0.1, rules, true).expect("dobicie");
        assert!(topped > 39.924);
        assert!(topped * 0.11549 * (1.0 - HEDGE_SLIPPAGE) >= 5.0);
        assert!(topped * 0.11549 < 5.2);
        assert_eq!(hedge_qty(10.0, 0.11549, 0.1, rules, true), None);
        assert_eq!(hedge_qty(-3.4, 0.11549, 0.1, rules, true), None);
        assert!(near(hedge_qty(197.24, 0.1015, 0.1, rules, true), 197.2));
    }

    #[test]
    fn only_a_real_top_up_is_marked_in_the_hedge_row() {
        let leftovers: Vec<f64> = (1..3000).map(|k| k as f64 * 0.1 - 1e-12).collect();
        assert!(leftovers.iter().any(|&v| floor_to(v, 0.1) > v));
        assert!(
            leftovers
                .iter()
                .all(|&v| !topped_up(floor_to(v, 0.1), v, 0.1))
        );
        let rules = (0.1, 5.0);
        let topped = hedge_qty(39.924, 0.11549, 0.1, rules, true).unwrap();
        assert!(topped_up(topped, 39.924, 0.1));
    }

    #[test]
    fn a_topped_up_hedge_carries_the_surplus_into_the_next_fill_at_the_maker_price() {
        let t0 = Instant::now();
        let mut maker = Maker::new(20.0, 20.0, 1_000, false);
        let price = 0.11549 * 1.0008;
        maker.record_fill(0, 39.924, -39.924 * price, t0);
        let first = maker.settle(0, 43.6);
        assert!((first + 43.6 * price).abs() < 1e-9);
        assert!((maker.unhedged[0] + 3.676).abs() < 1e-9);
        assert!((maker.unhedged_cash[0] - 3.676 * price).abs() < 1e-9);
        assert!(below_minimum(maker.unhedged[0], 0.115, 0.1, (0.1, 5.0)));

        maker.record_fill(0, 197.2, -197.2 * price, t0);
        let second = maker.settle(0, floor_to(maker.unhedged[0], 0.1));
        assert!((first + second + (39.924 + 197.2) * price).abs() < 0.1 * price);
        assert!(maker.unhedged[0].abs() < 0.1);
    }

    #[test]
    fn rounding_dust_is_not_a_partial_hedge() {
        assert_eq!(shortfall(119.8, 119.8 - 1.4210854715202004e-14, 0.1), 0.0);
        assert_eq!(shortfall(119.8, 119.8, 0.1), 0.0);
        assert!((shortfall(119.8, 119.5, 0.1) - 0.3).abs() < 1e-9);
    }

    #[test]
    fn only_refused_hedges_are_flattened_and_only_a_few_times_a_day() {
        let refused = anyhow::Error::from(account::Rejected("Bybit: kod 170131".to_owned()));
        let unknown = anyhow::anyhow!("Bybit EU: zlecenie bez wyniku po 5 s");
        assert!(may_flatten(&refused, 0));
        assert!(!may_flatten(&refused, MAX_FAILED_HEDGES));
        assert!(!may_flatten(&unknown, 0));
    }

    #[test]
    fn resting_orders_and_pending_fills_reserve_the_hedge_on_bybit() {
        let wallets = [
            Wallet {
                base: 100.0,
                quote: 50.0,
            },
            Wallet {
                base: 281.6,
                quote: 80.0,
            },
        ];
        let orders = [(Side::Buy, 97.2, 0.155), (Side::Sell, 50.0, 0.16)];
        let fees = [0.0008, 0.0025];
        let [okx, bybit] = reserve(wallets, &orders, ([10.0, 0.0], [-1.55, 0.0]), fees);
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        assert!(close(okx.quote, 50.0 - 97.2 * 0.155 * 1.0008));
        assert!(close(okx.base, 50.0));
        assert!(close(bybit.base, 281.6 - 97.2 - 10.0));
        assert!(close(bybit.quote, 80.0 - 50.0 * 0.16 * 1.005 * 1.0025));

        let [_, after_sell] = reserve(wallets, &[], ([0.0, 20.0], [0.0, 3.2]), fees);
        assert!(close(after_sell.quote, 80.0 - 3.2 * 1.005 * 1.0025));
        assert!(close(after_sell.base, 281.6));
    }

    #[test]
    fn a_side_without_an_order_says_why() {
        assert_eq!(idle_reason(true, true, Some(21.0), 20.0, 20.0), None);
        assert_eq!(idle_reason(true, true, Some(12.0), 20.0, 5.0), None);
        assert_eq!(
            idle_reason(true, true, Some(25.0), 20.0, 35.0),
            Some(Spent::Skew)
        );
        assert_eq!(
            idle_reason(true, true, Some(12.0), 20.0, 35.0),
            Some(Spent::Margin)
        );
        assert_eq!(
            idle_reason(false, true, Some(50.0), 20.0, 20.0),
            Some(Spent::Funds)
        );
        assert_eq!(
            idle_reason(true, false, Some(50.0), 20.0, 20.0),
            Some(Spent::Other)
        );
        assert_eq!(
            idle_reason(true, true, None, 20.0, 20.0),
            Some(Spent::Other)
        );
    }

    #[test]
    fn quote_time_adds_up_per_side_and_reason() {
        let mut maker = Maker::new(20.0, 20.0, 1_000, false);
        let t0 = Instant::now();
        maker.spend(0, Spent::Resting, t0);
        maker.spend(1, Spent::Funds, t0);
        maker.spend(0, Spent::Margin, t0 + Duration::from_secs(30));
        maker.spend(0, Spent::Resting, t0 + Duration::from_secs(40));
        let time = maker.quote_time(t0 + Duration::from_secs(100));
        assert_eq!(time["buy"]["resting"], 90.0);
        assert_eq!(time["buy"]["margin"], 10.0);
        assert_eq!(time["sell"]["funds"], 100.0);
        assert_eq!(time["sell"]["skew"], 0.0);
        let again = maker.quote_time(t0 + Duration::from_secs(160));
        assert_eq!(again["buy"]["resting"], 150.0);
    }

    #[test]
    fn resting_price_gives_exactly_the_threshold_and_never_beats_the_best() {
        let fees = (0.0008, 0.0018);
        let edge = |side: Side, price: f64, hedge: f64| match side {
            Side::Buy => (hedge * (1.0 - fees.1) / (price * (1.0 + fees.0)) - 1.0) * 1e4,
            Side::Sell => (price * (1.0 - fees.0) / (hedge * (1.0 + fees.1)) - 1.0) * 1e4,
        };
        let tick = 0.0001;
        let buy = rest_price(Side::Buy, 0.2000, fees, 20.0, 0.2100, tick);
        assert!(edge(Side::Buy, buy, 0.2000) >= 20.0);
        assert!(edge(Side::Buy, buy + tick, 0.2000) < 20.0);
        assert!(buy < 0.2000);
        let sell = rest_price(Side::Sell, 0.2000, fees, 20.0, 0.1900, tick);
        assert!(edge(Side::Sell, sell, 0.2000) >= 20.0);
        assert!(edge(Side::Sell, sell - tick, 0.2000) < 20.0);
        assert!(sell > 0.2000);

        assert_eq!(
            rest_price(Side::Buy, 0.2000, fees, 20.0, 0.1950, tick),
            0.1950
        );
        assert_eq!(
            rest_price(Side::Sell, 0.2000, fees, 20.0, 0.2050, tick),
            0.2050
        );
        let skewed = rest_price(Side::Buy, 0.2000, fees, 5.0, 0.2100, tick);
        assert!(skewed > buy);
    }

    #[test]
    fn queue_ahead_is_the_size_already_at_our_price() {
        let bids = [(0.2010, 500.0), (0.2005, 300.0), (0.2000, 900.0)];
        assert_eq!(level_qty(&bids, 0.2005), 300.0);
        assert_eq!(level_qty(&bids, 0.1990), 0.0);
    }

    fn resting(qty: f64, queue_ahead: f64) -> Resting {
        Resting {
            price: 1.0,
            qty,
            queue_ahead,
            id: None,
            active_from: None,
        }
    }

    #[test]
    fn with_latency_a_cancelled_order_still_fills_at_the_old_price_until_the_window_ends() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut maker = Maker::new(20.0, 20.0, 1_000, false).simulate(Some(ms(150)), None);
        maker.replace(0, Some(resting(10.0, 0.0)), true, t0);
        maker.replace(0, None, false, t0);
        assert!(maker.quotes[0].is_none());
        assert_eq!(
            maker.match_trade(1.0, 4.0, t0 + ms(100)),
            vec![(Side::Buy, 4.0, 1.0)]
        );
        assert!(maker.match_trade(1.0, 4.0, t0 + ms(200)).is_empty());
        assert!(maker.ghosts.is_empty());

        let late = Resting {
            active_from: Some(t0 + ms(150)),
            ..resting(10.0, 0.0)
        };
        maker.replace(1, Some(late), true, t0);
        assert!(maker.match_trade(1.0, 3.0, t0 + ms(100)).is_empty());
        assert_eq!(
            maker.match_trade(1.0, 3.0, t0 + ms(160)),
            vec![(Side::Sell, 3.0, 1.0)]
        );

        let mut instant = Maker::new(20.0, 20.0, 1_000, false);
        instant.replace(0, Some(resting(10.0, 0.0)), true, t0);
        instant.replace(0, None, false, t0);
        assert!(instant.match_trade(1.0, 4.0, t0).is_empty());
    }

    #[test]
    fn a_requoted_order_and_its_ghost_share_one_trade_by_price() {
        let t0 = Instant::now();
        let mut maker =
            Maker::new(20.0, 20.0, 1_000, false).simulate(Some(Duration::from_millis(150)), None);
        maker.replace(0, Some(resting(10.0, 0.0)), true, t0);
        let better = Resting {
            price: 1.01,
            ..resting(10.0, 0.0)
        };
        maker.replace(0, Some(better), true, t0);
        assert_eq!(
            maker.match_trade(0.99, 15.0, t0),
            vec![(Side::Buy, 10.0, 1.01), (Side::Buy, 5.0, 1.0)]
        );
        assert!(maker.quotes[0].is_none());
    }

    #[test]
    fn opposite_fills_inside_the_window_net_out_without_a_hedge() {
        let t0 = Instant::now();
        let s = Duration::from_secs;
        let mut maker = Maker::new(20.0, 20.0, 1_000, false).simulate(None, Some(s(60)));
        maker.record_fill(0, 100.0, -20.016, t0);
        assert!(!maker.hedge_due(0, t0 + s(10)));
        maker.record_fill(1, 100.0, 20.1, t0 + s(10));
        let (qty, cash) = maker.net().expect("netowanie");
        assert_eq!(qty, 100.0);
        assert!((cash[0] + cash[1] - 0.084).abs() < 1e-9);
        assert_eq!(maker.unhedged, [0.0, 0.0]);
        for i in 0..2 {
            assert!(!maker.hedge_due(i, t0 + s(11)));
            assert!(!maker.hedge_due(i, t0 + s(120)));
        }
        assert!(maker.net().is_none());

        let mut alone = Maker::new(20.0, 20.0, 1_000, false).simulate(None, Some(s(60)));
        alone.record_fill(0, 100.0, -20.016, t0);
        assert!(alone.net().is_none());
        assert!(!alone.hedge_due(0, t0 + s(59)));
        assert!(alone.hedge_due(0, t0 + s(61)));

        alone.record_fill(0, 100.0, -20.016, t0 + s(5));
        assert!(alone.hedge_due(0, t0 + s(6)));

        let mut partial = Maker::new(20.0, 20.0, 1_000, false).simulate(None, Some(s(60)));
        partial.record_fill(0, 100.0, -20.0, t0);
        partial.record_fill(1, 40.0, 8.2, t0 + s(1));
        let (qty, cash) = partial.net().expect("netowanie");
        assert_eq!(qty, 40.0);
        assert!((cash[0] + 8.0).abs() < 1e-9);
        assert!((partial.unhedged[0] - 60.0).abs() < 1e-9);
        assert!((partial.unhedged_cash[0] + 12.0).abs() < 1e-9);
        assert!(!partial.hedge_due(0, t0 + s(30)));
        assert!(partial.hedge_due(0, t0 + s(60)));

        let plain = Maker::new(20.0, 20.0, 1_000, false);
        assert!(plain.hedge_due(0, t0));
    }

    #[test]
    fn maker_order_fills_after_the_queue_or_by_a_trade_through() {
        let mut sell = resting(10.0, 5.0);

        assert_eq!(match_trade(&mut sell, Side::Sell, 1.0, 3.0), 0.0);
        assert_eq!(match_trade(&mut sell, Side::Sell, 1.0, 4.0), 2.0);

        assert_eq!(match_trade(&mut sell, Side::Sell, 1.01, 20.0), 8.0);
        assert_eq!(sell.qty, 0.0);

        assert_eq!(
            match_trade(&mut resting(10.0, 0.0), Side::Sell, 0.99, 5.0),
            0.0
        );
        assert_eq!(
            match_trade(&mut resting(10.0, 0.0), Side::Buy, 0.99, 4.0),
            4.0
        );
    }
}
