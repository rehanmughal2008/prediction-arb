//! Read-only, paper-only "random opening entry" shadow experiment.
//!
//! - Tracks every 5m (300s) and 15m (900s) market on Kalshi and Polymarket US.
//! - At 5 seconds after market open, records a virtual 1-contract buy for YES and,
//!   separately, for NO, filling from a fresh REST book after `execution::delay()`
//!   using a fixed limit of `signal_ask + 1c` (`10_000` micro).
//! - Logs both sides' bid, ask, and sizes on every WebSocket update for the full window.
//! - Independently tests take-profit targets of +2c, +3c, +5c, +10c, and +20c against
//!   real bid size after delay (with fees and slippage); otherwise holds to official settlement.
//! - Preserves unfilled, partial, and unresolved attempts in `random-open-shadow.jsonl`.
//! - Never mutates `paper::Ledger` or any live strategy.

use crate::markets::{utc_format, Api, Asset, Book, ExitQuote, Market, Venue, ONE};
use crate::ws::{WsBookUpdate, WsHub, WsSpotUpdate};
use crate::{bonding, execution, fresh_book, now, telemetry};
use flate2::{write::GzEncoder, Compression};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

pub const FILE: &str = "random-open-shadow.jsonl";
pub const HISTORY_FILE: &str = "random-open-shadow-history.jsonl.gz";
pub const ENTRY_OFFSET_SECS: u64 = 5;
pub const LATE_DISCOVERY_GRACE_SECS: u64 = 20;
pub const ENTRY_LIMIT_PAD_MICRO: u64 = 10_000; // +1c
pub const ENTRY_QTY: u64 = 1;
pub const TP_TARGETS_MICRO: [u64; 5] = [20_000, 30_000, 50_000, 100_000, 200_000];
const DEFAULT_KMULT: u64 = 1000;
const MAX_SETTLEMENT_ATTEMPTS: u32 = 15;
const POLY_SETTLEMENT_DELAY_SECS: u64 = 120; // Polymarket publishes outcomes ~2-3m after close
const UNRESOLVED_TIMEOUT_SECS: u64 = 1200; // 20 minutes past window_end
const ROTATE_BYTES: u64 = 50 * 1024 * 1024; // 50 MB rotation cap
const SIZE_ONLY_THROTTLE_MS: u64 = 500; // throttle size-only top-of-book twitches

static LOG_LOCK: Mutex<()> = Mutex::new(());
static HISTORY_LOCK: Mutex<()> = Mutex::new(());

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn timeframe_label(window_secs: u64) -> Option<&'static str> {
    match window_secs {
        300 => Some("5m"),
        900 => Some("15m"),
        _ => None,
    }
}

fn poly_scheduled_markets(window_start: u64, window_secs: u64) -> Vec<Market> {
    let close = utc_format(window_start + window_secs);
    let span = if window_secs == 300 { "5m" } else { "15m" };
    Asset::BOND_ALL
        .into_iter()
        .map(|asset| Market {
            venue: Venue::Poly,
            asset,
            id: asset.poly_slug(window_start, window_secs),
            title: format!("{} Up or Down {span}", asset.name()),
            rules: String::new(),
            close: close.clone(),
            window_start,
            window_end: window_start + window_secs,
            target: None,
        })
        .collect()
}

/// Compress `rotated_path` into a standalone gzip member and append it to `history_path`.
/// Deletes `rotated_path` only after the compressed member is flushed into `history_path`.
fn append_rotated_to_history(rotated_path: &str, history_path: &str) -> std::io::Result<()> {
    let part_path = format!("{rotated_path}.gz.part");
    let res = (|| -> std::io::Result<()> {
        {
            let mut src = BufReader::new(File::open(rotated_path)?);
            let part_file = File::create(&part_path)?;
            let mut enc = GzEncoder::new(BufWriter::new(part_file), Compression::default());
            std::io::copy(&mut src, &mut enc)?;
            let mut w = enc.finish()?;
            w.flush()?;
        }
        {
            let _guard = HISTORY_LOCK
                .lock()
                .map_err(|_| std::io::Error::other("history lock poisoned"))?;
            let mut part_in = BufReader::new(File::open(&part_path)?);
            let mut hist = OpenOptions::new()
                .create(true)
                .append(true)
                .open(history_path)?;
            std::io::copy(&mut part_in, &mut hist)?;
            hist.flush()?;
        }
        let _ = fs::remove_file(&part_path);
        let _ = fs::remove_file(rotated_path);
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&part_path);
    }
    res
}

fn append_log(record: &Value) {
    let Ok(_guard) = LOG_LOCK.lock() else {
        return;
    };
    if let Ok(meta) = fs::metadata(FILE) {
        if meta.len() >= ROTATE_BYTES {
            let ts = now();
            let rotated = format!("random-open-shadow.{ts}.jsonl");
            if fs::rename(FILE, &rotated).is_ok() {
                std::thread::spawn(move || {
                    let _ = append_rotated_to_history(&rotated, HISTORY_FILE);
                });
            }
        }
    }
    let Ok(mut f) = OpenOptions::new().create(true).append(true).open(FILE) else {
        return;
    };
    let _ = writeln!(f, "{record}");
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BookSides {
    pub yes_bid: Option<(u64, u64)>,
    pub yes_ask: Option<(u64, u64)>,
    pub no_bid: Option<(u64, u64)>,
    pub no_ask: Option<(u64, u64)>,
}

impl BookSides {
    fn same_prices(&self, other: &Self) -> bool {
        self.yes_bid.map(|x| x.0) == other.yes_bid.map(|x| x.0)
            && self.yes_ask.map(|x| x.0) == other.yes_ask.map(|x| x.0)
            && self.no_bid.map(|x| x.0) == other.no_bid.map(|x| x.0)
            && self.no_ask.map(|x| x.0) == other.no_ask.map(|x| x.0)
    }
}

/// Extract both sides' best bid/ask and top sizes from a binary prediction market book.
/// In binary books, a NO ask at `p` implies a YES bid at `ONE - p` with the same size,
/// and a YES ask at `p` implies a NO bid at `ONE - p` with the same size.
pub fn book_sides(book: &Book) -> BookSides {
    let yes_ask = book.yes.first().map(|l| (l.price, l.qty));
    let no_ask = book.no.first().map(|l| (l.price, l.qty));
    let yes_bid = no_ask
        .filter(|(p, q)| *p > 0 && *p < ONE && *q > 0)
        .map(|(p, q)| (ONE - p, q));
    let no_bid = yes_ask
        .filter(|(p, q)| *p > 0 && *p < ONE && *q > 0)
        .map(|(p, q)| (ONE - p, q));
    BookSides {
        yes_bid,
        yes_ask,
        no_bid,
        no_ask,
    }
}

/// Simulate a 1-contract IOC buy against a fresh book using `signal_ask + 1c` fixed limit
/// with slippage stress and venue fees.
pub fn simulate_entry_fill(
    signal_ask: u64,
    fresh_book: &Book,
    venue: Venue,
    side_yes: bool,
    kmult: u64,
) -> (u64, execution::Leg) {
    let limit_price = signal_ask
        .saturating_add(ENTRY_LIMIT_PAD_MICRO)
        .min(ONE - 1);
    let stressed = execution::stressed(fresh_book);
    let levels = execution::side(&stressed, side_yes);
    let fill = execution::sweep(
        levels,
        venue,
        kmult,
        ENTRY_QTY,
        limit_price,
        u64::MAX,
        signal_ask,
    );
    (limit_price, fill)
}

/// Simulate selling a held position against real bid size after delay, with slippage stress
/// and venue fees (selling YES = sweeping NO asks; selling NO = sweeping YES asks).
pub fn simulate_tp_exit(
    fresh_book: &Book,
    venue: Venue,
    side_yes: bool,
    qty: u64,
    kmult: u64,
) -> Option<(execution::Leg, ExitQuote)> {
    if qty == 0 {
        return None;
    }
    let stressed = execution::stressed(fresh_book);
    let opp_levels = execution::side(&stressed, !side_yes);
    let top = opp_levels.first()?;
    let leg = execution::sweep(
        opp_levels,
        venue,
        kmult,
        qty,
        ONE - 1,
        u64::MAX,
        top.price.saturating_sub(execution::slip()),
    );
    if leg.qty == 0 {
        return None;
    }
    let quote = leg.quote();
    if quote.net() <= 0 {
        return None;
    }
    Some((leg, quote))
}

/// Official settlement net P&L in micro-USD for a held virtual position.
pub fn settlement_pnl_micro(
    side_yes: bool,
    outcome_yes: bool,
    qty: u64,
    entry_cost: u64,
    entry_fee: u64,
) -> i128 {
    let payout = if side_yes == outcome_yes {
        i128::from(qty) * i128::from(ONE)
    } else {
        0
    };
    payout - i128::from(entry_cost) - i128::from(entry_fee)
}

#[derive(Clone, Debug)]
enum TpArmState {
    Open,
    ExitPending,
    ClosedTp {
        exit_qty: u64,
        exit_net_micro: i128,
        net_pnl_micro: i128,
    },
    PartialTp {
        exit_qty: u64,
        remaining_qty: u64,
        exit_net_micro: i128,
    },
}

#[derive(Clone, Debug)]
struct VirtualPosition {
    side_yes: bool,
    qty: u64,
    fill_price_micro: u64,
    cost_micro: u64,
    fee_micro: u64,
    arms: [TpArmState; 5],
}

impl VirtualPosition {
    fn new(side_yes: bool, qty: u64, cost_micro: u64, fee_micro: u64) -> Self {
        let fill_price_micro = cost_micro / qty.max(1);
        Self {
            side_yes,
            qty,
            fill_price_micro,
            cost_micro,
            fee_micro,
            arms: std::array::from_fn(|_| TpArmState::Open),
        }
    }
}

#[derive(Clone, Debug)]
struct TrackedMarket {
    market: Market,
    timeframe: &'static str,
    yes_pos: Option<VirtualPosition>,
    no_pos: Option<VirtualPosition>,
    last_sides: Option<BookSides>,
    last_quote_ts_ms: u64,
    entry_status_yes: &'static str,
    entry_status_no: &'static str,
    settlement_attempts: u32,
    settled: bool,
}

pub struct RandomOpenShadow {
    api: Api,
    ws: Arc<WsHub>,
    state: Arc<Mutex<HashMap<String, TrackedMarket>>>,
}

impl RandomOpenShadow {
    pub fn start(api: Api, ws: Arc<WsHub>) -> Arc<Self> {
        let shadow = Arc::new(Self {
            api,
            ws: ws.clone(),
            state: Arc::new(Mutex::new(HashMap::new())),
        });

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            // 1. WebSocket quote logger & TP monitor
            let rx = ws.subscribe_book_updates();
            let s_ws = Arc::clone(&shadow);
            handle.spawn(async move {
                s_ws.run_ws_loop(rx).await;
            });

            // 2. Official settlement & WS subscription keepalive loop
            let s_settle = Arc::clone(&shadow);
            handle.spawn(async move {
                s_settle.run_settlement_loop().await;
            });

            // 3. Proactive 5m/15m window-open scheduler for Polymarket slugs and Kalshi catalog
            let s_sched = Arc::clone(&shadow);
            handle.spawn(async move {
                s_sched.run_schedule_loop().await;
            });

            // 4. Full-window Coinbase spot tick logger (BTC, DOGE, HYPE with exchange timestamps)
            let spot_rx = ws.subscribe_spot_updates();
            handle.spawn(async move {
                run_spot_tick_loop(spot_rx).await;
            });
        }

        shadow
    }

    /// Register newly discovered 5m and 15m markets on both venues.
    pub fn observe_markets<'a>(&self, markets: impl Iterator<Item = &'a Market>) {
        let cur = now();
        let mut to_spawn = Vec::new();
        {
            let mut g = self.state.lock().unwrap();
            for m in markets {
                let dur = m.window_end.saturating_sub(m.window_start);
                let Some(tf) = timeframe_label(dur) else {
                    continue;
                };
                if cur >= m.window_end || g.contains_key(&m.id) {
                    continue;
                }
                // Subscribe to WS updates for the full window.
                let _ = self.ws.get_book(m.venue, &m.id);

                let late = cur > m.window_start.saturating_add(LATE_DISCOVERY_GRACE_SECS);
                g.insert(
                    m.id.clone(),
                    TrackedMarket {
                        market: m.clone(),
                        timeframe: tf,
                        yes_pos: None,
                        no_pos: None,
                        last_sides: None,
                        last_quote_ts_ms: 0,
                        entry_status_yes: if late { "SKIPPED_LATE" } else { "PENDING" },
                        entry_status_no: if late { "SKIPPED_LATE" } else { "PENDING" },
                        settlement_attempts: 0,
                        settled: false,
                    },
                );
                if late {
                    append_log(&json!({
                        "schema": 1,
                        "version": env!("CARGO_PKG_VERSION"),
                        "git_commit": telemetry::GIT_COMMIT,
                        "kind": "entry_skipped",
                        "ts_ms": now_ms(),
                        "venue": m.venue.name(),
                        "market_id": m.id,
                        "asset": m.asset.name(),
                        "timeframe": tf,
                        "window_start": m.window_start,
                        "window_end": m.window_end,
                        "reason": "DISCOVERED_AFTER_OPEN_WINDOW",
                        "secs_after_open": cur.saturating_sub(m.window_start),
                    }));
                } else {
                    to_spawn.push((m.clone(), tf));
                }
            }
        }

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            for (market, tf) in to_spawn {
                let api = self.api.clone();
                let ws = self.ws.clone();
                let state = Arc::clone(&self.state);
                handle.spawn(async move {
                    execute_opening_entries(api, ws, state, market, tf).await;
                });
            }
        }
    }

    async fn run_ws_loop(self: Arc<Self>, mut rx: broadcast::Receiver<WsBookUpdate>) {
        loop {
            match rx.recv().await {
                Ok(upd) => self.handle_ws_update(upd),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    }

    fn handle_ws_update(&self, upd: WsBookUpdate) {
        let cur_secs = upd.ts_ms / 1000;
        let sides = book_sides(&upd.book);

        let mut triggers: Vec<(Market, &'static str, bool, usize, u64, u64, u64, u64, u64)> =
            Vec::new();
        let quote_log: Option<Value> = {
            let mut g = self.state.lock().unwrap();
            let Some(tm) = g.get_mut(&upd.market_id) else {
                return;
            };
            if tm.market.venue != upd.venue || cur_secs > tm.market.window_end {
                return;
            }
            // Deduplicate deep-ladder updates that do not change top-of-book bid/ask/size.
            if tm.last_sides == Some(sides) {
                return;
            }
            let price_changed = tm.last_sides.map_or(true, |prev| !prev.same_prices(&sides));
            let should_log = price_changed
                || upd.ts_ms.saturating_sub(tm.last_quote_ts_ms) >= SIZE_ONLY_THROTTLE_MS;
            tm.last_sides = Some(sides);

            // Check TP arms on both YES and NO virtual positions against current real bid.
            for (pos_opt, bid_opt) in [
                (&mut tm.yes_pos, sides.yes_bid),
                (&mut tm.no_pos, sides.no_bid),
            ] {
                if let (Some(pos), Some((bid_px, bid_sz))) = (pos_opt.as_mut(), bid_opt) {
                    if bid_sz == 0 {
                        continue;
                    }
                    for (idx, &tp_micro) in TP_TARGETS_MICRO.iter().enumerate() {
                        if matches!(pos.arms[idx], TpArmState::Open)
                            && bid_px >= pos.fill_price_micro.saturating_add(tp_micro)
                        {
                            pos.arms[idx] = TpArmState::ExitPending;
                            triggers.push((
                                tm.market.clone(),
                                tm.timeframe,
                                pos.side_yes,
                                idx,
                                tp_micro,
                                bid_px,
                                pos.qty,
                                pos.cost_micro,
                                pos.fee_micro,
                            ));
                        }
                    }
                }
            }

            if should_log {
                tm.last_quote_ts_ms = upd.ts_ms;
                Some(json!({
                    "schema": 1,
                    "kind": "ws_quote",
                    "ts_ms": upd.ts_ms,
                    "venue": upd.venue.name(),
                    "market_id": upd.market_id,
                    "asset": tm.market.asset.name(),
                    "timeframe": tm.timeframe,
                    "window_start": tm.market.window_start,
                    "window_end": tm.market.window_end,
                    "yes_bid_micro": sides.yes_bid.map(|x| x.0),
                    "yes_bid_size": sides.yes_bid.map(|x| x.1),
                    "yes_ask_micro": sides.yes_ask.map(|x| x.0),
                    "yes_ask_size": sides.yes_ask.map(|x| x.1),
                    "no_bid_micro": sides.no_bid.map(|x| x.0),
                    "no_bid_size": sides.no_bid.map(|x| x.1),
                    "no_ask_micro": sides.no_ask.map(|x| x.0),
                    "no_ask_size": sides.no_ask.map(|x| x.1),
                }))
            } else {
                None
            }
        };

        if let Some(rec) = quote_log {
            append_log(&rec);
        }

        if !triggers.is_empty() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                for (market, tf, side_yes, arm_idx, tp_micro, trigger_bid, qty, cost, fee) in
                    triggers
                {
                    let api = self.api.clone();
                    let state = Arc::clone(&self.state);
                    handle.spawn(async move {
                        execute_tp_exit(
                            api,
                            state,
                            market,
                            tf,
                            side_yes,
                            arm_idx,
                            tp_micro,
                            trigger_bid,
                            qty,
                            cost,
                            fee,
                        )
                        .await;
                    });
                }
            }
        }
    }

    async fn run_settlement_loop(self: Arc<Self>) {
        let mut timer = tokio::time::interval(Duration::from_secs(30));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            let cur = now();
            let mut due_markets = Vec::new();
            let mut keepalive = Vec::new();
            {
                let g = self.state.lock().unwrap();
                for tm in g.values() {
                    let settle_delay = match tm.market.venue {
                        Venue::Poly => POLY_SETTLEMENT_DELAY_SECS,
                        Venue::Kalshi => bonding::SETTLEMENT_DELAY,
                    };
                    if !tm.settled && cur < tm.market.window_end {
                        keepalive.push((tm.market.venue, tm.market.id.clone()));
                    } else if !tm.settled
                        && cur >= tm.market.window_end.saturating_add(settle_delay)
                    {
                        due_markets.push(tm.market.clone());
                    }
                }
            }
            for (venue, id) in keepalive {
                let _ = self.ws.get_book(venue, &id);
            }
            for market in due_markets {
                let res = self
                    .api
                    .settlement_diagnostic(market.venue, &market.id)
                    .await;
                let checked_at = now();
                let mut log_rec: Option<Value> = None;
                {
                    let mut g = self.state.lock().unwrap();
                    let Some(tm) = g.get_mut(&market.id) else {
                        continue;
                    };
                    if tm.settled {
                        continue;
                    }
                    tm.settlement_attempts += 1;
                    match res {
                        Ok(Some(outcome_yes)) => {
                            tm.settled = true;
                            log_rec = Some(build_settlement_record(
                                tm,
                                "SETTLED",
                                Some(outcome_yes),
                                checked_at,
                            ));
                        }
                        _ => {
                            let timed_out = checked_at
                                >= tm.market.window_end.saturating_add(UNRESOLVED_TIMEOUT_SECS)
                                || tm.settlement_attempts >= MAX_SETTLEMENT_ATTEMPTS;
                            if timed_out {
                                tm.settled = true;
                                log_rec = Some(build_settlement_record(
                                    tm,
                                    "UNRESOLVED",
                                    None,
                                    checked_at,
                                ));
                            }
                        }
                    }
                    if tm.settled {
                        g.remove(&market.id);
                    }
                }
                if let Some(rec) = log_rec {
                    append_log(&rec);
                }
            }
        }
    }

    /// Proactively registers Polymarket 5m/15m slugs and fetches Kalshi 15m catalog right at
    /// window open so `open + 5s` virtual entries fire on time without waiting for bonding/arb scans.
    /// Retries Kalshi catalog every 3s within the first 15s of a 15m window until all 4 core
    /// series (`Asset::ALL`) are registered, avoiding missed opens when Kalshi lists a series late.
    async fn run_schedule_loop(self: Arc<Self>) {
        let mut last_w5: u64 = 0;
        let mut last_w15: u64 = 0;
        let mut kalshi_w15_done: u64 = 0;
        let mut kalshi_last_poll: u64 = 0;
        let mut timer = tokio::time::interval(Duration::from_secs(2));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            let cur = now();
            let w5 = (cur / 300) * 300;
            let w15 = (cur / 900) * 900;
            if w5 != last_w5 && cur.saturating_sub(w5) <= LATE_DISCOVERY_GRACE_SECS {
                last_w5 = w5;
                let poly5 = poly_scheduled_markets(w5, 300);
                self.observe_markets(poly5.iter());
            }
            if w15 != last_w15 && cur.saturating_sub(w15) <= LATE_DISCOVERY_GRACE_SECS {
                last_w15 = w15;
                let poly15 = poly_scheduled_markets(w15, 900);
                self.observe_markets(poly15.iter());
            }
            if kalshi_w15_done != w15 && cur.saturating_sub(w15) <= 15 {
                let found_core = {
                    let g = self.state.lock().unwrap();
                    Asset::ALL
                        .iter()
                        .filter(|&&asset| {
                            g.values().any(|tm| {
                                tm.market.venue == Venue::Kalshi
                                    && tm.market.asset == asset
                                    && tm.market.window_start == w15
                            })
                        })
                        .count()
                };
                if found_core >= Asset::ALL.len() {
                    kalshi_w15_done = w15;
                } else if cur.saturating_sub(kalshi_last_poll) >= 3 {
                    kalshi_last_poll = cur;
                    if let Ok(kalshi) = self.api.catalog(Venue::Kalshi).await {
                        self.observe_markets(kalshi.markets.iter());
                    }
                }
            }
        }
    }
}

async fn run_spot_tick_loop(mut rx: broadcast::Receiver<WsSpotUpdate>) {
    let mut last_by_asset: HashMap<Asset, (u64, String)> = HashMap::new();
    loop {
        match rx.recv().await {
            Ok(upd) => {
                if !matches!(upd.asset, Asset::Btc | Asset::Doge | Asset::Hype) {
                    continue;
                }
                let price_bits = upd.price.to_bits();
                if last_by_asset
                    .get(&upd.asset)
                    .is_some_and(|(p, t)| *p == price_bits && *t == upd.exchange_time)
                {
                    continue;
                }
                last_by_asset.insert(upd.asset, (price_bits, upd.exchange_time.clone()));
                append_log(&json!({
                    "schema": 1,
                    "kind": "spot_tick",
                    "ts_ms": upd.ts_ms,
                    "asset": upd.asset.name(),
                    "price": upd.price,
                    "exchange_time": upd.exchange_time,
                }));
            }
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

async fn execute_opening_entries(
    api: Api,
    ws: Arc<WsHub>,
    state: Arc<Mutex<HashMap<String, TrackedMarket>>>,
    market: Market,
    timeframe: &'static str,
) {
    let target_ms = market.window_start.saturating_add(ENTRY_OFFSET_SECS) * 1000;
    let cur_ms = now_ms();
    if target_ms > cur_ms {
        tokio::time::sleep(Duration::from_millis(target_ms - cur_ms)).await;
    }

    // Grab signal book (prefer live WS book, fall back to fresh REST book).
    let signal_book = match ws.get_book(market.venue, &market.id) {
        Some(b) => Ok(b),
        None => api.book_rest(&market).await,
    };

    let (yes_sig_ask, no_sig_ask) = match &signal_book {
        Ok(b) => (
            b.yes.first().map(|l| l.price),
            b.no.first().map(|l| l.price),
        ),
        Err(_) => (None, None),
    };

    // Wait simulated IOC latency delay before fetching fresh book for fills.
    let delay = execution::delay();
    let delay_ms = delay.as_millis() as u64;
    if yes_sig_ask.is_some() || no_sig_ask.is_some() {
        tokio::time::sleep(delay).await;
    }

    let fresh = if yes_sig_ask.is_some() || no_sig_ask.is_some() {
        Some(api.book_rest(&market).await)
    } else {
        None
    };

    for (side_yes, sig_ask_opt) in [(true, yes_sig_ask), (false, no_sig_ask)] {
        let side_label = if side_yes { "YES" } else { "NO" };
        let Some(sig_ask) = sig_ask_opt else {
            mark_entry_status(&state, &market.id, side_yes, "UNFILLED", None);
            append_log(&json!({
                "schema": 1,
                "version": env!("CARGO_PKG_VERSION"),
                "git_commit": telemetry::GIT_COMMIT,
                "kind": "entry",
                "ts_ms": now_ms(),
                "venue": market.venue.name(),
                "market_id": market.id,
                "asset": market.asset.name(),
                "timeframe": timeframe,
                "window_start": market.window_start,
                "window_end": market.window_end,
                "side": side_label,
                "status": "UNFILLED",
                "reason": if signal_book.is_err() { "SIGNAL_BOOK_ERROR" } else { "NO_SIGNAL_ASK" },
            }));
            continue;
        };

        let Some(fresh_res) = fresh.as_ref() else {
            continue;
        };
        let Ok(fill_book) = fresh_res else {
            mark_entry_status(&state, &market.id, side_yes, "UNFILLED", None);
            append_log(&json!({
                "schema": 1,
                "version": env!("CARGO_PKG_VERSION"),
                "git_commit": telemetry::GIT_COMMIT,
                "kind": "entry",
                "ts_ms": now_ms(),
                "venue": market.venue.name(),
                "market_id": market.id,
                "asset": market.asset.name(),
                "timeframe": timeframe,
                "window_start": market.window_start,
                "window_end": market.window_end,
                "side": side_label,
                "signal_ask_micro": sig_ask,
                "limit_price_micro": sig_ask.saturating_add(ENTRY_LIMIT_PAD_MICRO).min(ONE - 1),
                "delay_ms": delay_ms,
                "status": "UNFILLED",
                "reason": "FILL_BOOK_ERROR",
            }));
            continue;
        };

        if !fresh_book(fill_book, market.venue) {
            mark_entry_status(&state, &market.id, side_yes, "UNFILLED", None);
            append_log(&json!({
                "schema": 1,
                "version": env!("CARGO_PKG_VERSION"),
                "git_commit": telemetry::GIT_COMMIT,
                "kind": "entry",
                "ts_ms": now_ms(),
                "venue": market.venue.name(),
                "market_id": market.id,
                "asset": market.asset.name(),
                "timeframe": timeframe,
                "window_start": market.window_start,
                "window_end": market.window_end,
                "side": side_label,
                "signal_ask_micro": sig_ask,
                "limit_price_micro": sig_ask.saturating_add(ENTRY_LIMIT_PAD_MICRO).min(ONE - 1),
                "delay_ms": delay_ms,
                "status": "UNFILLED",
                "reason": "STALE_FILL_BOOK",
            }));
            continue;
        }

        let (limit_price, fill) =
            simulate_entry_fill(sig_ask, fill_book, market.venue, side_yes, DEFAULT_KMULT);
        let status = if fill.qty == 0 {
            "UNFILLED"
        } else if fill.qty < ENTRY_QTY {
            "PARTIAL"
        } else {
            "FILLED"
        };

        let pos = if fill.qty > 0 {
            Some(VirtualPosition::new(
                side_yes, fill.qty, fill.cost, fill.fee,
            ))
        } else {
            None
        };
        mark_entry_status(&state, &market.id, side_yes, status, pos);

        append_log(&json!({
            "schema": 1,
            "version": env!("CARGO_PKG_VERSION"),
            "git_commit": telemetry::GIT_COMMIT,
            "kind": "entry",
            "ts_ms": now_ms(),
            "venue": market.venue.name(),
            "market_id": market.id,
            "asset": market.asset.name(),
            "timeframe": timeframe,
            "window_start": market.window_start,
            "window_end": market.window_end,
            "side": side_label,
            "signal_ask_micro": sig_ask,
            "limit_price_micro": limit_price,
            "requested_qty": ENTRY_QTY,
            "filled_qty": fill.qty,
            "fill_price_micro": if fill.qty > 0 { Some(fill.cost / fill.qty) } else { None },
            "cost_micro": fill.cost,
            "fee_micro": fill.fee,
            "slippage_micro": fill.slip,
            "delay_ms": delay_ms,
            "status": status,
            "reason": if fill.qty == 0 { Some("NO_EXECUTABLE_DEPTH_AT_LIMIT") } else { None },
        }));
    }
}

fn mark_entry_status(
    state: &Arc<Mutex<HashMap<String, TrackedMarket>>>,
    market_id: &str,
    side_yes: bool,
    status: &'static str,
    pos: Option<VirtualPosition>,
) {
    let mut g = state.lock().unwrap();
    if let Some(tm) = g.get_mut(market_id) {
        if side_yes {
            tm.entry_status_yes = status;
            tm.yes_pos = pos;
        } else {
            tm.entry_status_no = status;
            tm.no_pos = pos;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_tp_exit(
    api: Api,
    state: Arc<Mutex<HashMap<String, TrackedMarket>>>,
    market: Market,
    timeframe: &'static str,
    side_yes: bool,
    arm_idx: usize,
    tp_micro: u64,
    trigger_bid_micro: u64,
    qty: u64,
    entry_cost: u64,
    entry_fee: u64,
) {
    let delay = execution::delay();
    let delay_ms = delay.as_millis() as u64;
    tokio::time::sleep(delay).await;

    let side_label = if side_yes { "YES" } else { "NO" };
    let tp_cents = tp_micro / 10_000;

    let book_res = api.book_rest(&market).await;
    let Ok(book) = book_res else {
        revert_tp_arm(&state, &market.id, side_yes, arm_idx);
        append_log(&json!({
            "schema": 1,
            "kind": "tp_exit_attempt",
            "ts_ms": now_ms(),
            "venue": market.venue.name(),
            "market_id": market.id,
            "asset": market.asset.name(),
            "timeframe": timeframe,
            "side": side_label,
            "tp_cents": tp_cents,
            "trigger_bid_micro": trigger_bid_micro,
            "delay_ms": delay_ms,
            "status": "UNFILLED",
            "reason": "EXIT_BOOK_ERROR",
        }));
        return;
    };

    if !fresh_book(&book, market.venue) {
        revert_tp_arm(&state, &market.id, side_yes, arm_idx);
        append_log(&json!({
            "schema": 1,
            "kind": "tp_exit_attempt",
            "ts_ms": now_ms(),
            "venue": market.venue.name(),
            "market_id": market.id,
            "asset": market.asset.name(),
            "timeframe": timeframe,
            "side": side_label,
            "tp_cents": tp_cents,
            "trigger_bid_micro": trigger_bid_micro,
            "delay_ms": delay_ms,
            "status": "UNFILLED",
            "reason": "STALE_EXIT_BOOK",
        }));
        return;
    }

    let Some((leg, quote)) = simulate_tp_exit(&book, market.venue, side_yes, qty, DEFAULT_KMULT)
    else {
        revert_tp_arm(&state, &market.id, side_yes, arm_idx);
        append_log(&json!({
            "schema": 1,
            "kind": "tp_exit_attempt",
            "ts_ms": now_ms(),
            "venue": market.venue.name(),
            "market_id": market.id,
            "asset": market.asset.name(),
            "timeframe": timeframe,
            "side": side_label,
            "tp_cents": tp_cents,
            "trigger_bid_micro": trigger_bid_micro,
            "delay_ms": delay_ms,
            "status": "UNFILLED",
            "reason": "NO_BID_DEPTH_AFTER_DELAY",
        }));
        return;
    };

    let is_partial = leg.qty < qty;
    let status = if is_partial {
        "PARTIAL_TP"
    } else {
        "CLOSED_TP"
    };
    let net_pnl = quote.net() - i128::from(entry_cost) - i128::from(entry_fee);

    {
        let mut g = state.lock().unwrap();
        if let Some(tm) = g.get_mut(&market.id) {
            let pos = if side_yes {
                tm.yes_pos.as_mut()
            } else {
                tm.no_pos.as_mut()
            };
            if let Some(p) = pos {
                p.arms[arm_idx] = if is_partial {
                    TpArmState::PartialTp {
                        exit_qty: leg.qty,
                        remaining_qty: qty.saturating_sub(leg.qty),
                        exit_net_micro: quote.net(),
                    }
                } else {
                    TpArmState::ClosedTp {
                        exit_qty: leg.qty,
                        exit_net_micro: quote.net(),
                        net_pnl_micro: net_pnl,
                    }
                };
            }
        }
    }

    append_log(&json!({
        "schema": 1,
        "kind": "tp_exit",
        "ts_ms": now_ms(),
        "venue": market.venue.name(),
        "market_id": market.id,
        "asset": market.asset.name(),
        "timeframe": timeframe,
        "window_start": market.window_start,
        "window_end": market.window_end,
        "side": side_label,
        "tp_cents": tp_cents,
        "trigger_bid_micro": trigger_bid_micro,
        "exit_qty": leg.qty,
        "exit_gross_micro": quote.gross,
        "exit_fee_micro": quote.fee,
        "exit_net_micro": quote.net(),
        "exit_slippage_micro": leg.slip,
        "entry_cost_micro": entry_cost,
        "entry_fee_micro": entry_fee,
        "net_pnl_micro": net_pnl,
        "delay_ms": delay_ms,
        "status": status,
    }));
}

fn revert_tp_arm(
    state: &Arc<Mutex<HashMap<String, TrackedMarket>>>,
    market_id: &str,
    side_yes: bool,
    arm_idx: usize,
) {
    let mut g = state.lock().unwrap();
    if let Some(tm) = g.get_mut(market_id) {
        let pos = if side_yes {
            tm.yes_pos.as_mut()
        } else {
            tm.no_pos.as_mut()
        };
        if let Some(p) = pos {
            if matches!(p.arms[arm_idx], TpArmState::ExitPending) {
                p.arms[arm_idx] = TpArmState::Open;
            }
        }
    }
}

fn summarize_position(pos: Option<&VirtualPosition>, outcome_yes: Option<bool>) -> Value {
    let Some(p) = pos else {
        return Value::Null;
    };
    let mut arms_json = serde_json::Map::new();
    for (idx, &tp_micro) in TP_TARGETS_MICRO.iter().enumerate() {
        let key = format!("+{}c", tp_micro / 10_000);
        let val = match p.arms[idx] {
            TpArmState::ClosedTp {
                exit_qty,
                exit_net_micro,
                net_pnl_micro,
            } => json!({
                "outcome": "CLOSED_TP",
                "exit_qty": exit_qty,
                "exit_net_micro": exit_net_micro,
                "net_pnl_micro": net_pnl_micro,
            }),
            TpArmState::PartialTp {
                exit_qty,
                remaining_qty,
                exit_net_micro,
            } => {
                let final_pnl = outcome_yes.map(|o| {
                    let rem_payout = if p.side_yes == o {
                        i128::from(remaining_qty) * i128::from(ONE)
                    } else {
                        0
                    };
                    exit_net_micro + rem_payout - i128::from(p.cost_micro) - i128::from(p.fee_micro)
                });
                json!({
                    "outcome": if outcome_yes.is_some() { "PARTIAL_TP_SETTLED" } else { "PARTIAL_TP_UNRESOLVED" },
                    "exit_qty": exit_qty,
                    "remaining_qty": remaining_qty,
                    "net_pnl_micro": final_pnl,
                })
            }
            TpArmState::Open | TpArmState::ExitPending => {
                if let Some(o) = outcome_yes {
                    let pnl = settlement_pnl_micro(p.side_yes, o, p.qty, p.cost_micro, p.fee_micro);
                    json!({
                        "outcome": if p.side_yes == o { "SETTLED_WIN" } else { "SETTLED_LOSS" },
                        "net_pnl_micro": pnl,
                    })
                } else {
                    json!({
                        "outcome": "UNRESOLVED",
                        "net_pnl_micro": Value::Null,
                    })
                }
            }
        };
        arms_json.insert(key, val);
    }
    json!({
        "qty": p.qty,
        "fill_price_micro": p.fill_price_micro,
        "cost_micro": p.cost_micro,
        "fee_micro": p.fee_micro,
        "tp_arms": Value::Object(arms_json),
    })
}

fn build_settlement_record(
    tm: &TrackedMarket,
    status: &'static str,
    outcome_yes: Option<bool>,
    checked_at: u64,
) -> Value {
    json!({
        "schema": 1,
        "version": env!("CARGO_PKG_VERSION"),
        "git_commit": telemetry::GIT_COMMIT,
        "kind": "settlement",
        "ts_ms": checked_at * 1000,
        "venue": tm.market.venue.name(),
        "market_id": tm.market.id,
        "asset": tm.market.asset.name(),
        "timeframe": tm.timeframe,
        "window_start": tm.market.window_start,
        "window_end": tm.market.window_end,
        "status": status,
        "outcome_yes": outcome_yes,
        "settlement_attempts": tm.settlement_attempts,
        "yes_entry_status": tm.entry_status_yes,
        "no_entry_status": tm.entry_status_no,
        "yes": summarize_position(tm.yes_pos.as_ref(), outcome_yes),
        "no": summarize_position(tm.no_pos.as_ref(), outcome_yes),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markets::Level;
    use std::time::Instant;

    fn mk_book(yes: Vec<Level>, no: Vec<Level>) -> Book {
        Book {
            yes,
            no,
            elapsed: 10,
            received: Instant::now(),
            server_time: None,
        }
    }

    #[test]
    fn book_sides_derives_bids_and_asks_with_sizes() {
        let b = mk_book(
            vec![Level {
                price: 540_000,
                qty: 12,
            }],
            vec![Level {
                price: 480_000,
                qty: 9,
            }],
        );
        let s = book_sides(&b);
        assert_eq!(s.yes_ask, Some((540_000, 12)));
        assert_eq!(s.no_ask, Some((480_000, 9)));
        assert_eq!(s.yes_bid, Some((520_000, 9)));
        assert_eq!(s.no_bid, Some((460_000, 12)));
    }

    #[test]
    fn entry_fill_enforces_signal_plus_1c_fixed_limit() {
        // Signal YES ask = 50c -> limit = 51c.
        // Fresh ask = 50.5c + 0.1c default slip = 50.6c <= 51c -> FILLED.
        let ok_book = mk_book(
            vec![Level {
                price: 505_000,
                qty: 5,
            }],
            vec![Level {
                price: 500_000,
                qty: 5,
            }],
        );
        let (lim, fill) = simulate_entry_fill(500_000, &ok_book, Venue::Poly, true, 1000);
        assert_eq!(lim, 510_000);
        assert_eq!(fill.qty, 1);
        assert!(fill.cost <= 510_000);
        assert!(fill.fee > 0);

        // Fresh ask = 51.5c + slip > 51c -> UNFILLED (qty = 0).
        let moved_book = mk_book(
            vec![Level {
                price: 515_000,
                qty: 5,
            }],
            vec![Level {
                price: 490_000,
                qty: 5,
            }],
        );
        let (_, miss) = simulate_entry_fill(500_000, &moved_book, Venue::Poly, true, 1000);
        assert_eq!(miss.qty, 0);
    }

    #[test]
    fn tp_exit_requires_real_bid_size_and_applies_fees_and_slippage() {
        // Held YES, NO ask at 40c implies YES bid at 60c (with 4 contracts real size).
        let b = mk_book(
            vec![Level {
                price: 620_000,
                qty: 10,
            }],
            vec![Level {
                price: 400_000,
                qty: 4,
            }],
        );
        let (leg, quote) = simulate_tp_exit(&b, Venue::Poly, true, 1, 1000).unwrap();
        assert_eq!(leg.qty, 1);
        // Gross = $1 - (40c + 0.1c slip) = 59.9c; fee > 0 -> net < 59.9c.
        assert!(quote.gross < 600_000);
        assert!(quote.fee > 0);
        assert!(quote.net() < i128::from(quote.gross));

        // Empty opposite side (no real YES bid size) -> None (UNFILLED).
        let empty_bid = mk_book(
            vec![Level {
                price: 620_000,
                qty: 10,
            }],
            vec![],
        );
        assert!(simulate_tp_exit(&empty_bid, Venue::Poly, true, 1, 1000).is_none());
    }

    #[test]
    fn official_settlement_pnl_matches_binary_payout() {
        assert_eq!(
            settlement_pnl_micro(true, true, 1, 500_000, 17_000),
            483_000
        );
        assert_eq!(
            settlement_pnl_micro(true, false, 1, 500_000, 17_000),
            -517_000
        );
        assert_eq!(
            settlement_pnl_micro(false, false, 1, 480_000, 17_000),
            503_000
        );
    }

    #[test]
    fn multi_member_gzip_append_concatenates_cleanly() {
        use flate2::read::MultiGzDecoder;
        use std::io::Read;

        let dir = std::env::temp_dir();
        let tag = format!("random-open-test-{}", now_ms());
        let c1 = dir.join(format!("{tag}-1.jsonl"));
        let c2 = dir.join(format!("{tag}-2.jsonl"));
        let hist = dir.join(format!("{tag}-history.jsonl.gz"));

        fs::write(&c1, "{\"seq\":1}\n").unwrap();
        fs::write(&c2, "{\"seq\":2}\n").unwrap();

        append_rotated_to_history(c1.to_str().unwrap(), hist.to_str().unwrap()).unwrap();
        append_rotated_to_history(c2.to_str().unwrap(), hist.to_str().unwrap()).unwrap();

        assert!(!c1.exists());
        assert!(!c2.exists());

        let mut dec = MultiGzDecoder::new(File::open(&hist).unwrap());
        let mut out = String::new();
        dec.read_to_string(&mut out).unwrap();
        assert_eq!(out, "{\"seq\":1}\n{\"seq\":2}\n");

        let _ = fs::remove_file(&hist);
    }
}
