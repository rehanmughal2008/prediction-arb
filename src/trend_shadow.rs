//! Read-only, paper-only forward-test shadow engine for:
//! - `trend3_hold` & `trend3_control` (majority of previous 3 official 5m results; all 3 required)
//! - `trend6_hold` & `trend6_control` (majority of previous 6 official 5m results; >=4 required, ties skipped)
//!
//! Markets: all Polymarket US 5-minute crypto markets (`Asset::BOND_ALL`).
//!
//! Entry:
//! - 30s after window open until 60s before close (`[window_start + 30, window_end - 60]`)
//! - Trend side mid `(bid + ask) / 2` in `60c..=85c`, spread `ask - bid <= 2c`
//! - Applies the exact same trigger moment to the paired control, which buys the opposite side
//!   using `opposite_signal_ask + 1c` as its IOC limit.
//! - After `execution::delay()`, fetches a fresh REST book, simulates IOC at `signal_ask + 1c`
//!   with `0.1c` slippage (`execution::stressed`) and exact Polymarket US fee
//!   (`markets::single_leg_capped`). Max 1 fill per market per `(strategy, ledger)`.
//! - Hold to official settlement (no TP, no stop).
//!
//! Two independent ledgers per strategy:
//! - `flat`: 1 contract every signal (measures raw signal EV).
//! - `sized`: starts at $100; stakes 1% of `(cash + open_positions_at_cost)`, whole contracts,
//!   capped by displayed ask size and a 5% per-window risk cap across coins. Never spends
//!   unsettled winnings. Skips if stake can't buy 1 contract. Halts new Sized trades after a
//!   >=15% drawdown from peak equity until manually reviewed.
//!
//! Persistence: replays `trend-shadow.jsonl` on startup so outcomes, fill guards, open fills,
//! balances, peaks, and drawdown halts survive restarts. Never mutates `paper::Ledger` or live strategies.

use crate::markets::{self, utc_format, Api, Asset, Book, Market, Venue, ONE};
use crate::ws::{WsBookUpdate, WsHub};
use crate::{execution, now, telemetry};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

pub const FILE: &str = "trend-shadow.jsonl";

pub const WINDOW_SECS: u64 = 300;
pub const ENTRY_START_OFFSET_SECS: u64 = 30;
pub const ENTRY_END_BEFORE_CLOSE_SECS: u64 = 60;
pub const MID_MIN_MICRO: u64 = 600_000; // 60c
pub const MID_MAX_MICRO: u64 = 850_000; // 85c
pub const MAX_SPREAD_MICRO: u64 = 20_000; // 2c
pub const LIMIT_PAD_MICRO: u64 = 10_000; // +1c
pub const FLAT_QTY: u64 = 1;

pub const SIZED_START_CASH_MICRO: u64 = 100 * ONE; // $100.00
pub const STAKE_BPS: u64 = 100; // 1.00% of equity
pub const WINDOW_CAP_BPS: u64 = 500; // 5.00% of equity at risk per 5m window
pub const DRAWDOWN_STOP_BPS: u64 = 1500; // 15.00% drop from peak equity

const RETRY_COOLDOWN_MS: u64 = 2_000;
const SETTLEMENT_POLL_DELAY_SECS: u64 = 90;
const MAX_SETTLEMENT_ATTEMPTS: u32 = 25;
const UNRESOLVED_TIMEOUT_SECS: u64 = 1200;
const OUTCOME_TIMEOUT_SECS: u64 = 2400;

static LOG_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StrategyId {
    Trend3Hold,
    Trend3Control,
    Trend6Hold,
    Trend6Control,
}

impl StrategyId {
    pub const ALL: [Self; 4] = [
        Self::Trend3Hold,
        Self::Trend3Control,
        Self::Trend6Hold,
        Self::Trend6Control,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Trend3Hold => "trend3_hold",
            Self::Trend3Control => "trend3_control",
            Self::Trend6Hold => "trend6_hold",
            Self::Trend6Control => "trend6_control",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "trend3_hold" => Some(Self::Trend3Hold),
            "trend3_control" => Some(Self::Trend3Control),
            "trend6_hold" => Some(Self::Trend6Hold),
            "trend6_control" => Some(Self::Trend6Control),
            _ => None,
        }
    }

    pub fn is_control(self) -> bool {
        matches!(self, Self::Trend3Control | Self::Trend6Control)
    }

    pub fn is_trend6(self) -> bool {
        matches!(self, Self::Trend6Hold | Self::Trend6Control)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LedgerKind {
    Flat,
    Sized,
}

impl LedgerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Flat => "flat",
            Self::Sized => "sized",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "flat" => Some(Self::Flat),
            "sized" => Some(Self::Sized),
            _ => None,
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn day_utc_from_secs(secs: u64) -> String {
    let iso = utc_format(secs);
    iso.get(..10).unwrap_or("1970-01-01").to_string()
}

fn append_log_to(path: &str, record: &Value) {
    let Ok(_guard) = LOG_LOCK.lock() else {
        return;
    };
    let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };
    let _ = writeln!(f, "{record}");
}

fn append_log(record: &Value) {
    append_log_to(FILE, record);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutcomeRecord {
    pub asset: Asset,
    pub window_start: u64,
    pub market_id: String,
    pub outcome_yes: bool,
    pub arrived_ts_ms: u64,
}

impl OutcomeRecord {
    fn to_json(&self) -> Value {
        json!({
            "window_start": self.window_start,
            "market_id": self.market_id,
            "outcome_yes": self.outcome_yes,
            "arrived_ts_ms": self.arrived_ts_ms,
        })
    }
}

fn results_to_json(arr: &[Option<OutcomeRecord>]) -> Value {
    Value::Array(
        arr.iter()
            .map(|o| match o {
                Some(r) => r.to_json(),
                None => Value::Null,
            })
            .collect(),
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignalEval {
    Ready {
        trend_yes: bool,
        results: Vec<Option<OutcomeRecord>>,
    },
    ResultsPending {
        results: Vec<Option<OutcomeRecord>>,
    },
    Tie {
        results: Vec<Option<OutcomeRecord>>,
    },
}

/// Evaluate `trend3` (lookback=3, min_required=3) or `trend6` (lookback=6, min_required=4).
/// Strictly uses only outcomes with `arrived_ts_ms <= signal_ts_ms`. Skips ties.
pub fn evaluate_trend(
    outcomes: &HashMap<(Asset, u64), OutcomeRecord>,
    asset: Asset,
    window_start: u64,
    signal_ts_ms: u64,
    lookback: usize,
    min_required: usize,
) -> SignalEval {
    let mut results = Vec::with_capacity(lookback);
    let mut yes_count = 0usize;
    let mut no_count = 0usize;
    for mult in 1..=lookback {
        let rec_opt = window_start
            .checked_sub(WINDOW_SECS * (mult as u64))
            .and_then(|w| outcomes.get(&(asset, w)))
            .filter(|r| r.arrived_ts_ms <= signal_ts_ms)
            .cloned();
        if let Some(ref r) = rec_opt {
            if r.outcome_yes {
                yes_count += 1;
            } else {
                no_count += 1;
            }
        }
        results.push(rec_opt);
    }
    let available = yes_count + no_count;
    if available < min_required {
        return SignalEval::ResultsPending { results };
    }
    if yes_count == no_count {
        return SignalEval::Tie { results };
    }
    SignalEval::Ready {
        trend_yes: yes_count > no_count,
        results,
    }
}

pub fn evaluate_trend3(
    outcomes: &HashMap<(Asset, u64), OutcomeRecord>,
    asset: Asset,
    window_start: u64,
    signal_ts_ms: u64,
) -> SignalEval {
    evaluate_trend(outcomes, asset, window_start, signal_ts_ms, 3, 3)
}

pub fn evaluate_trend6(
    outcomes: &HashMap<(Asset, u64), OutcomeRecord>,
    asset: Asset,
    window_start: u64,
    signal_ts_ms: u64,
) -> SignalEval {
    evaluate_trend(outcomes, asset, window_start, signal_ts_ms, 6, 4)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuoteSnapshot {
    pub bid_px: u64,
    pub bid_sz: u64,
    pub ask_px: u64,
    pub ask_sz: u64,
    pub mid_px: u64,
    pub spread_px: u64,
}

/// Extract best `(bid, ask)` with sizes for a given side (`side_yes`) from a binary book.
pub fn side_bid_ask(book: &Book, side_yes: bool) -> (Option<(u64, u64)>, Option<(u64, u64)>) {
    let ask = if side_yes {
        book.yes.first().map(|l| (l.price, l.qty))
    } else {
        book.no.first().map(|l| (l.price, l.qty))
    };
    let opp_ask = if side_yes {
        book.no.first().map(|l| (l.price, l.qty))
    } else {
        book.yes.first().map(|l| (l.price, l.qty))
    };
    let bid = opp_ask.and_then(|(p, q)| (p < ONE && q > 0).then_some((ONE - p, q)));
    (bid, ask)
}

/// Check entry filters on the **trend side**:
/// - Time in `[window_start + 30s, window_end - 60s]`
/// - Two-sided quote with size >= 1 and `ask >= bid`
/// - Spread `ask - bid <= 2c` (`20_000` micro)
/// - Mid `(bid + ask) / 2` in `60c..=85c` (`600_000..=850_000` micro)
pub fn check_trend_entry_filters(
    window_start: u64,
    window_end: u64,
    ts_ms: u64,
    trend_bid: Option<(u64, u64)>,
    trend_ask: Option<(u64, u64)>,
) -> Result<QuoteSnapshot, &'static str> {
    let ts_sec = ts_ms / 1000;
    let start_ok = window_start.saturating_add(ENTRY_START_OFFSET_SECS);
    let end_ok = window_end.saturating_sub(ENTRY_END_BEFORE_CLOSE_SECS);
    if ts_sec < start_ok || ts_sec > end_ok {
        return Err("OUTSIDE_ENTRY_WINDOW");
    }
    let (Some((bid_px, bid_sz)), Some((ask_px, ask_sz))) = (trend_bid, trend_ask) else {
        return Err("MISSING_TWO_SIDED_QUOTE");
    };
    if bid_sz == 0 || ask_sz == 0 {
        return Err("ZERO_TOP_SIZE");
    }
    if ask_px < bid_px {
        return Err("CROSSED_BOOK");
    }
    let spread_px = ask_px - bid_px;
    if spread_px > MAX_SPREAD_MICRO {
        return Err("SPREAD_TOO_WIDE");
    }
    let mid_px = (bid_px + ask_px) / 2;
    if !(MID_MIN_MICRO..=MID_MAX_MICRO).contains(&mid_px) {
        return Err("MID_OUT_OF_BAND");
    }
    Ok(QuoteSnapshot {
        bid_px,
        bid_sz,
        ask_px,
        ask_sz,
        mid_px,
        spread_px,
    })
}

/// Estimate cost (price + Polymarket fee) for 1 contract at `price_micro`.
pub fn est_unit_cost_micro(price_micro: u64) -> u64 {
    let lvl = [markets::Level {
        price: price_micro,
        qty: 1,
    }];
    markets::single_leg_capped(&lvl, 1, Venue::Poly, 1000, price_micro)
        .map(|(cost, fee)| cost.saturating_add(fee))
        .unwrap_or(price_micro.saturating_add(20_000))
}

/// Simulate Polymarket US IOC fill up to `target_qty` contracts at fixed limit `signal_ask + 1c`
/// with repo slippage (`execution::stressed`) and repo Polymarket fee (`markets::single_leg_capped`).
pub fn simulate_ioc_fill(
    signal_ask: u64,
    fresh: &Book,
    side_yes: bool,
    target_qty: u64,
    budget_micro: u64,
) -> (u64, execution::Leg) {
    let limit = signal_ask
        .saturating_add(LIMIT_PAD_MICRO)
        .min(ONE.saturating_sub(1));
    let stressed = execution::stressed(fresh);
    let levels = execution::side(&stressed, side_yes);
    let leg = execution::sweep(
        levels,
        Venue::Poly,
        1000,
        target_qty,
        limit,
        budget_micro,
        signal_ask,
    );
    (limit, leg)
}

/// Official binary settlement net P&L in micro-dollars.
pub fn settlement_pnl_micro(
    side_yes: bool,
    outcome_yes: bool,
    qty: u64,
    total_cost_micro: u64,
    fee_micro: u64,
) -> i64 {
    let payout = if side_yes == outcome_yes {
        qty.saturating_mul(ONE) as i64
    } else {
        0
    };
    payout - (total_cost_micro as i64) - (fee_micro as i64)
}

/// Independent Sized Ledger per strategy:
/// - Starts at $100 cash, peak_equity = $100.
/// - `equity = cash + open_positions_at_cost` (never spends unsettled winnings).
/// - Stakes 1% of equity, whole contracts, capped by displayed size and 5% per-window risk cap.
/// - Halts new trades permanently (until manual review) if equity drops >= 15% from peak.
#[derive(Clone, Debug)]
pub struct SizedLedger {
    pub cash_micro: u64,
    pub open_cost_micro: u64,
    pub reserved_micro: u64,
    pub peak_equity_micro: u64,
    pub halted: bool,
    /// Total open + reserved cost per `window_start` across all coins for this strategy.
    pub window_risk_micro: HashMap<u64, u64>,
}

impl Default for SizedLedger {
    fn default() -> Self {
        Self {
            cash_micro: SIZED_START_CASH_MICRO,
            open_cost_micro: 0,
            reserved_micro: 0,
            peak_equity_micro: SIZED_START_CASH_MICRO,
            halted: false,
            window_risk_micro: HashMap::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SizeDecision {
    Allow {
        qty: u64,
        reserve_micro: u64,
        budget_micro: u64,
    },
    Skip(&'static str),
}

impl SizedLedger {
    /// Book equity = cash + open positions at cost (+ in-flight reservations, which are still cash).
    pub fn equity_micro(&self) -> u64 {
        self.cash_micro
            .saturating_add(self.open_cost_micro)
            .saturating_add(self.reserved_micro)
    }

    pub fn update_peak_and_drawdown(&mut self) -> bool {
        let eq = self.equity_micro();
        if eq > self.peak_equity_micro {
            self.peak_equity_micro = eq;
        }
        // Halt if equity <= peak * (10000 - 1500) / 10000 (i.e. >= 15% drop from peak).
        let floor = self
            .peak_equity_micro
            .saturating_mul(10_000 - DRAWDOWN_STOP_BPS)
            / 10_000;
        if !self.halted && eq <= floor {
            self.halted = true;
            return true;
        }
        false
    }

    /// Compute whole-contract order size and reserve funds + window risk while in-flight.
    pub fn plan_and_reserve(
        &mut self,
        window_start: u64,
        signal_ask: u64,
        displayed_size: u64,
    ) -> SizeDecision {
        self.update_peak_and_drawdown();
        if self.halted {
            return SizeDecision::Skip("DRAWDOWN_HALTED");
        }
        if displayed_size == 0 {
            return SizeDecision::Skip("ZERO_DISPLAYED_SIZE");
        }

        let eq = self.equity_micro();
        let stake_budget = eq.saturating_mul(STAKE_BPS) / 10_000;
        let window_cap = eq.saturating_mul(WINDOW_CAP_BPS) / 10_000;
        let used_window = *self.window_risk_micro.get(&window_start).unwrap_or(&0);
        if used_window >= window_cap {
            return SizeDecision::Skip("WINDOW_CAP_REACHED");
        }
        let rem_window = window_cap.saturating_sub(used_window);

        let limit_px = signal_ask
            .saturating_add(LIMIT_PAD_MICRO)
            .min(ONE.saturating_sub(1));
        let unit_cost = est_unit_cost_micro(limit_px);
        if unit_cost == 0 {
            return SizeDecision::Skip("INVALID_PRICE");
        }

        // Check if 1% stake itself can buy at least 1 contract.
        if stake_budget < unit_cost {
            return SizeDecision::Skip("STAKE_TOO_SMALL");
        }
        // Check if remaining 5% window cap can fit at least 1 contract.
        if rem_window < unit_cost {
            return SizeDecision::Skip("WINDOW_CAP_REACHED");
        }
        // Check available free cash (never spend unsettled winnings).
        if self.cash_micro < unit_cost {
            return SizeDecision::Skip("INSUFFICIENT_CASH");
        }

        let effective_budget = stake_budget.min(rem_window).min(self.cash_micro);
        let qty = (effective_budget / unit_cost).min(displayed_size);
        if qty == 0 {
            return SizeDecision::Skip("STAKE_TOO_SMALL");
        }

        let reserve_micro = qty.saturating_mul(unit_cost).min(self.cash_micro);
        self.cash_micro -= reserve_micro;
        self.reserved_micro += reserve_micro;
        *self.window_risk_micro.entry(window_start).or_insert(0) += reserve_micro;

        SizeDecision::Allow {
            qty,
            reserve_micro,
            budget_micro: effective_budget,
        }
    }

    /// Reconcile an in-flight reservation after execution completes (`actual_total_cost = cost + fee`, 0 if unfilled).
    pub fn commit_fill(
        &mut self,
        window_start: u64,
        reserve_micro: u64,
        actual_total_cost_micro: u64,
    ) {
        self.reserved_micro = self.reserved_micro.saturating_sub(reserve_micro);
        self.cash_micro = self.cash_micro.saturating_add(reserve_micro);
        if let Some(w) = self.window_risk_micro.get_mut(&window_start) {
            *w = w.saturating_sub(reserve_micro);
        }

        if actual_total_cost_micro > 0 {
            let spend = actual_total_cost_micro.min(self.cash_micro);
            self.cash_micro -= spend;
            self.open_cost_micro += spend;
            *self.window_risk_micro.entry(window_start).or_insert(0) += spend;
        }
    }

    /// Settle a filled position: remove open cost from open_cost & window_risk, credit payout to cash,
    /// then update peak equity and check 15% drawdown stop. Returns `true` if drawdown halt just triggered.
    pub fn settle_fill(
        &mut self,
        window_start: u64,
        total_cost_micro: u64,
        payout_micro: u64,
    ) -> bool {
        self.open_cost_micro = self.open_cost_micro.saturating_sub(total_cost_micro);
        if let Some(w) = self.window_risk_micro.get_mut(&window_start) {
            *w = w.saturating_sub(total_cost_micro);
            if *w == 0 {
                self.window_risk_micro.remove(&window_start);
            }
        }
        self.cash_micro = self.cash_micro.saturating_add(payout_micro);
        self.update_peak_and_drawdown()
    }

    /// Release an UNRESOLVED fill's open cost back to cash without booking a phantom loss
    /// or triggering the 15% drawdown stop.
    pub fn release_unresolved(&mut self, window_start: u64, total_cost_micro: u64) {
        self.open_cost_micro = self.open_cost_micro.saturating_sub(total_cost_micro);
        if let Some(w) = self.window_risk_micro.get_mut(&window_start) {
            *w = w.saturating_sub(total_cost_micro);
            if *w == 0 {
                self.window_risk_micro.remove(&window_start);
            }
        }
        self.cash_micro = self.cash_micro.saturating_add(total_cost_micro);
    }

    pub fn snapshot_json(&self) -> Value {
        json!({
            "cash_micro": self.cash_micro,
            "open_cost_micro": self.open_cost_micro,
            "equity_micro": self.equity_micro(),
            "peak_equity_micro": self.peak_equity_micro,
            "halted": self.halted,
        })
    }
}

fn poly_5m_market(asset: Asset, window_start: u64) -> Market {
    let window_end = window_start + WINDOW_SECS;
    Market {
        venue: Venue::Poly,
        asset,
        id: asset.poly_slug(window_start, WINDOW_SECS),
        title: format!("{} Up or Down 5m", asset.name()),
        rules: String::new(),
        close: utc_format(window_end),
        window_start,
        window_end,
        target: None,
    }
}

#[derive(Clone, Debug)]
pub struct OpenFill {
    pub strategy: StrategyId,
    pub ledger: LedgerKind,
    pub market: Market,
    pub side_yes: bool,
    pub qty: u64,
    pub cost_micro: u64,
    pub fee_micro: u64,
    pub slippage_micro: i64,
    pub prev_results: Vec<Option<OutcomeRecord>>,
    pub fill_ts_ms: u64,
    pub settlement_attempts: u32,
}

#[derive(Clone, Copy, Debug, Default)]
struct SlotState {
    in_flight: bool,
    filled: bool,
    last_attempt_ms: u64,
    skip_logged: bool,
}

#[derive(Clone, Debug)]
struct TrackedMarket {
    market: Market,
    pending_skip_t3: bool,
    pending_skip_t6: bool,
    tie_skip_t6: bool,
    slots: HashMap<(StrategyId, LedgerKind), SlotState>,
}

impl TrackedMarket {
    fn new(market: Market, filled_keys: &HashSet<(String, StrategyId, LedgerKind)>) -> Self {
        let mut slots = HashMap::new();
        for s in StrategyId::ALL {
            for l in [LedgerKind::Flat, LedgerKind::Sized] {
                let filled = filled_keys.contains(&(market.id.clone(), s, l));
                slots.insert(
                    (s, l),
                    SlotState {
                        filled,
                        ..Default::default()
                    },
                );
            }
        }
        Self {
            market,
            pending_skip_t3: false,
            pending_skip_t6: false,
            tie_skip_t6: false,
            slots,
        }
    }
}

#[derive(Clone, Debug)]
struct PendingOutcomePoll {
    asset: Asset,
    window_start: u64,
    market_id: String,
    attempts: u32,
}

pub struct PersistedState {
    pub outcomes: HashMap<(Asset, u64), OutcomeRecord>,
    pub open_fills: HashMap<(String, StrategyId, LedgerKind), OpenFill>,
    pub filled_keys: HashSet<(String, StrategyId, LedgerKind)>,
    pub sized_ledgers: HashMap<StrategyId, SizedLedger>,
}

impl Default for PersistedState {
    fn default() -> Self {
        let mut sized_ledgers = HashMap::new();
        for s in StrategyId::ALL {
            sized_ledgers.insert(s, SizedLedger::default());
        }
        Self {
            outcomes: HashMap::new(),
            open_fills: HashMap::new(),
            filled_keys: HashSet::new(),
            sized_ledgers,
        }
    }
}

/// Replay `trend-shadow.jsonl` on startup so outcomes, fill guards, open fills,
/// Sized balances, peak equity, and drawdown halts survive restarts cleanly.
pub fn load_persisted_state(path: &str) -> PersistedState {
    let mut ps = PersistedState::default();
    let Ok(f) = File::open(path) else {
        return ps;
    };
    let reader = BufReader::new(f);
    for line in reader.lines().map_while(Result::ok) {
        let s = line.trim();
        if s.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(s) else {
            continue;
        };
        let Some(kind) = v.get("kind").and_then(Value::as_str) else {
            continue;
        };
        match kind {
            "outcome" => {
                let (Some(asset_s), Some(ws), Some(mid), Some(oy), Some(arr)) = (
                    v.get("asset").and_then(Value::as_str),
                    v.get("window_start").and_then(Value::as_u64),
                    v.get("market_id").and_then(Value::as_str),
                    v.get("outcome_yes").and_then(Value::as_bool),
                    v.get("arrived_ts_ms").and_then(Value::as_u64),
                ) else {
                    continue;
                };
                if let Some(asset) = Asset::from_name(asset_s) {
                    ps.outcomes.insert(
                        (asset, ws),
                        OutcomeRecord {
                            asset,
                            window_start: ws,
                            market_id: mid.to_string(),
                            outcome_yes: oy,
                            arrived_ts_ms: arr,
                        },
                    );
                }
            }
            "fill" => {
                let (
                    Some(strat_s),
                    Some(led_s),
                    Some(asset_s),
                    Some(ws),
                    Some(mid),
                    Some(side_s),
                    Some(qty),
                    Some(cost),
                    Some(fee),
                    Some(ts_ms),
                ) = (
                    v.get("strategy").and_then(Value::as_str),
                    v.get("ledger").and_then(Value::as_str),
                    v.get("asset").and_then(Value::as_str),
                    v.get("window_start").and_then(Value::as_u64),
                    v.get("market_id").and_then(Value::as_str),
                    v.get("side").and_then(Value::as_str),
                    v.get("qty").and_then(Value::as_u64),
                    v.get("cost_micro").and_then(Value::as_u64),
                    v.get("fee_micro").and_then(Value::as_u64),
                    v.get("ts_ms").and_then(Value::as_u64),
                )
                else {
                    continue;
                };
                let (Some(strategy), Some(ledger), Some(asset)) = (
                    StrategyId::from_str(strat_s),
                    LedgerKind::from_str(led_s),
                    Asset::from_name(asset_s),
                ) else {
                    continue;
                };
                let slip = v.get("slippage_micro").and_then(Value::as_i64).unwrap_or(0);
                let mut prev = Vec::new();
                if let Some(arr) = v.get("prev_results").and_then(Value::as_array) {
                    for item in arr {
                        if let (Some(pws), Some(pmid), Some(poy), Some(parr)) = (
                            item.get("window_start").and_then(Value::as_u64),
                            item.get("market_id").and_then(Value::as_str),
                            item.get("outcome_yes").and_then(Value::as_bool),
                            item.get("arrived_ts_ms").and_then(Value::as_u64),
                        ) {
                            prev.push(Some(OutcomeRecord {
                                asset,
                                window_start: pws,
                                market_id: pmid.to_string(),
                                outcome_yes: poy,
                                arrived_ts_ms: parr,
                            }));
                        } else {
                            prev.push(None);
                        }
                    }
                }
                let key = (mid.to_string(), strategy, ledger);
                ps.filled_keys.insert(key.clone());
                ps.open_fills.insert(
                    key,
                    OpenFill {
                        strategy,
                        ledger,
                        market: poly_5m_market(asset, ws),
                        side_yes: side_s == "YES",
                        qty,
                        cost_micro: cost,
                        fee_micro: fee,
                        slippage_micro: slip,
                        prev_results: prev,
                        fill_ts_ms: ts_ms,
                        settlement_attempts: 0,
                    },
                );
                if ledger == LedgerKind::Sized {
                    if let Some(sl) = ps.sized_ledgers.get_mut(&strategy) {
                        sl.commit_fill(ws, 0, cost.saturating_add(fee));
                    }
                }
            }
            "settlement" => {
                let (Some(strat_s), Some(led_s), Some(mid), Some(status)) = (
                    v.get("strategy").and_then(Value::as_str),
                    v.get("ledger").and_then(Value::as_str),
                    v.get("market_id").and_then(Value::as_str),
                    v.get("status").and_then(Value::as_str),
                ) else {
                    continue;
                };
                let (Some(strategy), Some(ledger)) =
                    (StrategyId::from_str(strat_s), LedgerKind::from_str(led_s))
                else {
                    continue;
                };
                let key = (mid.to_string(), strategy, ledger);
                if let Some(fill) = ps.open_fills.remove(&key) {
                    if ledger == LedgerKind::Sized {
                        if let Some(sl) = ps.sized_ledgers.get_mut(&strategy) {
                            let total_cost = fill.cost_micro.saturating_add(fill.fee_micro);
                            if status == "SETTLED" {
                                let won = v.get("won").and_then(Value::as_bool).unwrap_or(false);
                                let payout = if won { fill.qty.saturating_mul(ONE) } else { 0 };
                                sl.settle_fill(fill.market.window_start, total_cost, payout);
                            } else {
                                // Unresolved: release open cost without counting as a loss.
                                sl.release_unresolved(fill.market.window_start, total_cost);
                            }
                        }
                    }
                }
            }
            "drawdown_halt" => {
                if let Some(strat_s) = v.get("strategy").and_then(Value::as_str) {
                    if let Some(strategy) = StrategyId::from_str(strat_s) {
                        if let Some(sl) = ps.sized_ledgers.get_mut(&strategy) {
                            sl.halted = true;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    ps
}

struct SharedState {
    outcomes: HashMap<(Asset, u64), OutcomeRecord>,
    pending_outcomes: HashMap<(Asset, u64), PendingOutcomePoll>,
    markets: HashMap<String, TrackedMarket>,
    open_fills: HashMap<(String, StrategyId, LedgerKind), OpenFill>,
    filled_keys: HashSet<(String, StrategyId, LedgerKind)>,
    sized_ledgers: HashMap<StrategyId, SizedLedger>,
}

pub struct TrendShadow {
    api: Api,
    ws: Arc<WsHub>,
    state: Arc<Mutex<SharedState>>,
}

struct PlannedExec {
    strategy: StrategyId,
    ledger: LedgerKind,
    market: Market,
    side_yes: bool,
    target_qty: u64,
    reserve_micro: u64,
    budget_micro: u64,
    signal_bid: Option<(u64, u64)>,
    signal_ask: (u64, u64),
    trend_snap: QuoteSnapshot,
    prev_results: Vec<Option<OutcomeRecord>>,
    quote_age_ms: u64,
    balance_json: Value,
}

impl TrendShadow {
    pub fn start(api: Api, ws: Arc<WsHub>) -> Arc<Self> {
        let persisted = load_persisted_state(FILE);
        // Re-queue any recent or open-fill outcome polls immediately on startup so restarts
        // never drop pending results.
        let mut pending_outcomes = HashMap::new();
        let cur_w5 = (now() / WINDOW_SECS) * WINDOW_SECS;
        for asset in Asset::BOND_ALL {
            for mult in 1..=6 {
                if let Some(prev_w) = cur_w5.checked_sub(WINDOW_SECS * mult) {
                    let key = (asset, prev_w);
                    if !persisted.outcomes.contains_key(&key) {
                        pending_outcomes.insert(
                            key,
                            PendingOutcomePoll {
                                asset,
                                window_start: prev_w,
                                market_id: asset.poly_slug(prev_w, WINDOW_SECS),
                                attempts: 0,
                            },
                        );
                    }
                }
            }
        }
        for fill in persisted.open_fills.values() {
            let key = (fill.market.asset, fill.market.window_start);
            if !persisted.outcomes.contains_key(&key) && !pending_outcomes.contains_key(&key) {
                pending_outcomes.insert(
                    key,
                    PendingOutcomePoll {
                        asset: fill.market.asset,
                        window_start: fill.market.window_start,
                        market_id: fill.market.id.clone(),
                        attempts: 0,
                    },
                );
            }
        }
        let shadow = Arc::new(Self {
            api,
            ws: ws.clone(),
            state: Arc::new(Mutex::new(SharedState {
                outcomes: persisted.outcomes,
                pending_outcomes,
                markets: HashMap::new(),
                open_fills: persisted.open_fills,
                filled_keys: persisted.filled_keys,
                sized_ledgers: persisted.sized_ledgers,
            })),
        });

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let rx = ws.subscribe_book_updates();
            let s_ws = Arc::clone(&shadow);
            handle.spawn(async move {
                s_ws.run_ws_loop(rx).await;
            });

            let s_sched = Arc::clone(&shadow);
            handle.spawn(async move {
                s_sched.run_schedule_loop().await;
            });

            let s_settle = Arc::clone(&shadow);
            handle.spawn(async move {
                s_settle.run_settlement_loop().await;
            });
        }

        shadow
    }

    fn ensure_5m_window_registered(&self, w5: u64) {
        let mut to_sub = Vec::new();
        {
            let mut g = self.state.lock().unwrap();
            for asset in Asset::BOND_ALL {
                // Queue the preceding 6 windows for official outcome polling if unknown.
                for mult in 1..=6 {
                    if let Some(prev_w) = w5.checked_sub(WINDOW_SECS * mult) {
                        let key = (asset, prev_w);
                        if !g.outcomes.contains_key(&key) && !g.pending_outcomes.contains_key(&key)
                        {
                            g.pending_outcomes.insert(
                                key,
                                PendingOutcomePoll {
                                    asset,
                                    window_start: prev_w,
                                    market_id: asset.poly_slug(prev_w, WINDOW_SECS),
                                    attempts: 0,
                                },
                            );
                        }
                    }
                }
                let market = poly_5m_market(asset, w5);
                if !g.markets.contains_key(&market.id) {
                    to_sub.push(market.id.clone());
                    let tm = TrackedMarket::new(market.clone(), &g.filled_keys);
                    g.markets.insert(market.id, tm);
                }
            }
        }
        for id in to_sub {
            let _ = self.ws.get_book(Venue::Poly, &id);
        }
    }

    async fn run_schedule_loop(self: Arc<Self>) {
        let mut last_w5: u64 = 0;
        let mut timer = tokio::time::interval(Duration::from_secs(2));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            let cur = now();
            let w5 = (cur / WINDOW_SECS) * WINDOW_SECS;
            if w5 != last_w5 {
                last_w5 = w5;
                self.ensure_5m_window_registered(w5);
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
        if upd.venue != Venue::Poly {
            return;
        }
        let ts_ms = upd.ts_ms;
        let ts_sec = ts_ms / 1000;
        let quote_age_ms = upd.book.received.elapsed().as_millis() as u64;

        let mut logs_to_emit: Vec<Value> = Vec::new();
        let mut planned: Vec<PlannedExec> = Vec::new();

        {
            let mut g = self.state.lock().unwrap();
            let Some(market) = g.markets.get(&upd.market_id).map(|tm| tm.market.clone()) else {
                return;
            };
            if ts_sec < market.window_start.saturating_add(ENTRY_START_OFFSET_SECS)
                || ts_sec
                    > market
                        .window_end
                        .saturating_sub(ENTRY_END_BEFORE_CLOSE_SECS)
            {
                return;
            }

            let eval3 = evaluate_trend3(&g.outcomes, market.asset, market.window_start, ts_ms);
            let eval6 = evaluate_trend6(&g.outcomes, market.asset, market.window_start, ts_ms);
            let (y_bid, y_ask) = side_bid_ask(&upd.book, true);
            let (n_bid, n_ask) = side_bid_ask(&upd.book, false);

            // Process both families (trend3 and trend6).
            for (is_t6, eval, pair) in [
                (
                    false,
                    eval3,
                    [StrategyId::Trend3Hold, StrategyId::Trend3Control],
                ),
                (
                    true,
                    eval6,
                    [StrategyId::Trend6Hold, StrategyId::Trend6Control],
                ),
            ] {
                match eval {
                    SignalEval::ResultsPending { results } => {
                        let already = {
                            let tm = g.markets.get_mut(&upd.market_id).unwrap();
                            let flag = if is_t6 {
                                &mut tm.pending_skip_t6
                            } else {
                                &mut tm.pending_skip_t3
                            };
                            let prev = *flag;
                            *flag = true;
                            prev
                        };
                        if !already {
                            for strat in pair {
                                logs_to_emit.push(json!({
                                    "schema": 1,
                                    "version": env!("CARGO_PKG_VERSION"),
                                    "git_commit": telemetry::GIT_COMMIT,
                                    "kind": "skip",
                                    "strategy": strat.as_str(),
                                    "ledger": "both",
                                    "reason": "RESULTS_PENDING",
                                    "ts_ms": ts_ms,
                                    "day_utc": day_utc_from_secs(market.window_start),
                                    "venue": Venue::Poly.name(),
                                    "market_id": market.id,
                                    "asset": market.asset.name(),
                                    "timeframe": "5m",
                                    "window_start": market.window_start,
                                    "window_end": market.window_end,
                                    "prev_results": results_to_json(&results),
                                    "bid_micro": y_bid.map(|x| x.0),
                                    "bid_size": y_bid.map(|x| x.1),
                                    "ask_micro": y_ask.map(|x| x.0),
                                    "ask_size": y_ask.map(|x| x.1),
                                    "quote_age_ms": quote_age_ms,
                                }));
                            }
                        }
                    }
                    SignalEval::Tie { results } => {
                        let already = {
                            let tm = g.markets.get_mut(&upd.market_id).unwrap();
                            let prev = tm.tie_skip_t6;
                            tm.tie_skip_t6 = true;
                            prev
                        };
                        if !already {
                            for strat in pair {
                                logs_to_emit.push(json!({
                                    "schema": 1,
                                    "version": env!("CARGO_PKG_VERSION"),
                                    "git_commit": telemetry::GIT_COMMIT,
                                    "kind": "skip",
                                    "strategy": strat.as_str(),
                                    "ledger": "both",
                                    "reason": "TREND_TIE",
                                    "ts_ms": ts_ms,
                                    "day_utc": day_utc_from_secs(market.window_start),
                                    "venue": Venue::Poly.name(),
                                    "market_id": market.id,
                                    "asset": market.asset.name(),
                                    "timeframe": "5m",
                                    "window_start": market.window_start,
                                    "window_end": market.window_end,
                                    "prev_results": results_to_json(&results),
                                    "bid_micro": y_bid.map(|x| x.0),
                                    "bid_size": y_bid.map(|x| x.1),
                                    "ask_micro": y_ask.map(|x| x.0),
                                    "ask_size": y_ask.map(|x| x.1),
                                    "quote_age_ms": quote_age_ms,
                                }));
                            }
                        }
                    }
                    SignalEval::Ready { trend_yes, results } => {
                        // Entry filter is evaluated on the TREND side; paired control triggers
                        // at the exact same moment on the opposite side.
                        let (t_bid, t_ask) = if trend_yes {
                            (y_bid, y_ask)
                        } else {
                            (n_bid, n_ask)
                        };
                        let Ok(trend_snap) = check_trend_entry_filters(
                            market.window_start,
                            market.window_end,
                            ts_ms,
                            t_bid,
                            t_ask,
                        ) else {
                            continue;
                        };

                        for strat in pair {
                            let side_yes = if strat.is_control() {
                                !trend_yes
                            } else {
                                trend_yes
                            };
                            let (s_bid, s_ask_opt) = if side_yes {
                                (y_bid, y_ask)
                            } else {
                                (n_bid, n_ask)
                            };
                            let Some(s_ask) = s_ask_opt.filter(|x| x.1 > 0) else {
                                continue;
                            };

                            for ledger in [LedgerKind::Flat, LedgerKind::Sized] {
                                let can_try = {
                                    let tm = g.markets.get(&upd.market_id).unwrap();
                                    let sl =
                                        tm.slots.get(&(strat, ledger)).copied().unwrap_or_default();
                                    !sl.filled
                                        && !sl.in_flight
                                        && ts_ms.saturating_sub(sl.last_attempt_ms)
                                            >= RETRY_COOLDOWN_MS
                                };
                                if !can_try {
                                    continue;
                                }

                                let (target_qty, reserve_micro, budget_micro, balance_json) =
                                    match ledger {
                                        LedgerKind::Flat => (FLAT_QTY, 0, u64::MAX, Value::Null),
                                        LedgerKind::Sized => {
                                            let sl_ref = g.sized_ledgers.get_mut(&strat).unwrap();
                                            match sl_ref.plan_and_reserve(
                                                market.window_start,
                                                s_ask.0,
                                                s_ask.1,
                                            ) {
                                                SizeDecision::Allow {
                                                    qty,
                                                    reserve_micro,
                                                    budget_micro,
                                                } => (
                                                    qty,
                                                    reserve_micro,
                                                    budget_micro,
                                                    sl_ref.snapshot_json(),
                                                ),
                                                SizeDecision::Skip(reason) => {
                                                    let bal = sl_ref.snapshot_json();
                                                    let already_logged = {
                                                        let tm = g
                                                            .markets
                                                            .get_mut(&upd.market_id)
                                                            .unwrap();
                                                        let slot = tm
                                                            .slots
                                                            .entry((strat, ledger))
                                                            .or_default();
                                                        let prev = slot.skip_logged;
                                                        slot.skip_logged = true;
                                                        slot.last_attempt_ms = ts_ms;
                                                        prev
                                                    };
                                                    if !already_logged {
                                                        logs_to_emit.push(json!({
                                                            "schema": 1,
                                                            "version": env!("CARGO_PKG_VERSION"),
                                                            "git_commit": telemetry::GIT_COMMIT,
                                                            "kind": "skip",
                                                            "strategy": strat.as_str(),
                                                            "ledger": ledger.as_str(),
                                                            "reason": reason,
                                                            "ts_ms": ts_ms,
                                                            "day_utc": day_utc_from_secs(market.window_start),
                                                            "venue": Venue::Poly.name(),
                                                            "market_id": market.id,
                                                            "asset": market.asset.name(),
                                                            "timeframe": "5m",
                                                            "window_start": market.window_start,
                                                            "window_end": market.window_end,
                                                            "side": if side_yes { "YES" } else { "NO" },
                                                            "prev_results": results_to_json(&results),
                                                            "bid_micro": s_bid.map(|x| x.0),
                                                            "bid_size": s_bid.map(|x| x.1),
                                                            "ask_micro": s_ask.0,
                                                            "ask_size": s_ask.1,
                                                            "quote_age_ms": quote_age_ms,
                                                            "balance": bal,
                                                        }));
                                                    }
                                                    continue;
                                                }
                                            }
                                        }
                                    };

                                {
                                    let tm = g.markets.get_mut(&upd.market_id).unwrap();
                                    let slot = tm.slots.entry((strat, ledger)).or_default();
                                    slot.in_flight = true;
                                    slot.last_attempt_ms = ts_ms;
                                }

                                planned.push(PlannedExec {
                                    strategy: strat,
                                    ledger,
                                    market: market.clone(),
                                    side_yes,
                                    target_qty,
                                    reserve_micro,
                                    budget_micro,
                                    signal_bid: s_bid,
                                    signal_ask: s_ask,
                                    trend_snap,
                                    prev_results: results.clone(),
                                    quote_age_ms,
                                    balance_json,
                                });
                            }
                        }
                    }
                }
            }
        }

        for rec in logs_to_emit {
            append_log(&rec);
        }

        if !planned.is_empty() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                for p in planned {
                    let limit_micro = p
                        .signal_ask
                        .0
                        .saturating_add(LIMIT_PAD_MICRO)
                        .min(ONE.saturating_sub(1));
                    append_log(&json!({
                        "schema": 1,
                        "version": env!("CARGO_PKG_VERSION"),
                        "git_commit": telemetry::GIT_COMMIT,
                        "kind": "signal",
                        "strategy": p.strategy.as_str(),
                        "ledger": p.ledger.as_str(),
                        "ts_ms": ts_ms,
                        "day_utc": day_utc_from_secs(p.market.window_start),
                        "venue": Venue::Poly.name(),
                        "market_id": p.market.id,
                        "asset": p.market.asset.name(),
                        "timeframe": "5m",
                        "window_start": p.market.window_start,
                        "window_end": p.market.window_end,
                        "side": if p.side_yes { "YES" } else { "NO" },
                        "target_qty": p.target_qty,
                        "prev_results": results_to_json(&p.prev_results),
                        "bid_micro": p.signal_bid.map(|x| x.0),
                        "bid_size": p.signal_bid.map(|x| x.1),
                        "ask_micro": p.signal_ask.0,
                        "ask_size": p.signal_ask.1,
                        "trend_mid_micro": p.trend_snap.mid_px,
                        "trend_spread_micro": p.trend_snap.spread_px,
                        "quote_age_ms": p.quote_age_ms,
                        "limit_micro": limit_micro,
                        "balance": p.balance_json,
                    }));

                    let api = self.api.clone();
                    let state = Arc::clone(&self.state);
                    handle.spawn(async move {
                        execute_entry(api, state, p).await;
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
            let mut keepalive = Vec::new();
            let mut due_outcomes = Vec::new();
            let mut due_fills = Vec::new();

            {
                let mut g = self.state.lock().unwrap();
                let closed_ids: Vec<String> = g
                    .markets
                    .values()
                    .filter(|tm| cur >= tm.market.window_end)
                    .map(|tm| tm.market.id.clone())
                    .collect();
                for id in closed_ids {
                    if let Some(tm) = g.markets.remove(&id) {
                        let key = (tm.market.asset, tm.market.window_start);
                        if !g.outcomes.contains_key(&key) && !g.pending_outcomes.contains_key(&key)
                        {
                            g.pending_outcomes.insert(
                                key,
                                PendingOutcomePoll {
                                    asset: tm.market.asset,
                                    window_start: tm.market.window_start,
                                    market_id: tm.market.id,
                                    attempts: 0,
                                },
                            );
                        }
                    }
                }

                for tm in g.markets.values() {
                    if cur < tm.market.window_end {
                        keepalive.push(tm.market.id.clone());
                    }
                }

                let mut expired_keys = Vec::new();
                for (&key, p) in g.pending_outcomes.iter() {
                    let window_end = p.window_start + WINDOW_SECS;
                    if cur >= window_end.saturating_add(OUTCOME_TIMEOUT_SECS)
                        || p.attempts >= MAX_SETTLEMENT_ATTEMPTS
                    {
                        expired_keys.push(key);
                    } else if cur >= window_end.saturating_add(SETTLEMENT_POLL_DELAY_SECS) {
                        due_outcomes.push((p.asset, p.window_start, p.market_id.clone()));
                    }
                }
                for key in expired_keys {
                    g.pending_outcomes.remove(&key);
                }

                for ((mid, strat, led), fill) in g.open_fills.iter() {
                    if cur
                        >= fill
                            .market
                            .window_end
                            .saturating_add(SETTLEMENT_POLL_DELAY_SECS)
                    {
                        due_fills.push((mid.clone(), *strat, *led, fill.market.clone()));
                    }
                }
            }

            for id in keepalive {
                let _ = self.ws.get_book(Venue::Poly, &id);
            }

            // 1. Poll official outcomes for closed 5m windows.
            for (asset, window_start, market_id) in due_outcomes {
                let res = self
                    .api
                    .settlement_diagnostic(Venue::Poly, &market_id)
                    .await;
                let arrived_ms = now_ms();
                let mut outcome_log = None;
                {
                    let mut g = self.state.lock().unwrap();
                    let key = (asset, window_start);
                    if let Some(p) = g.pending_outcomes.get_mut(&key) {
                        p.attempts += 1;
                    }
                    if let Ok(Some(outcome_yes)) = res {
                        g.pending_outcomes.remove(&key);
                        if !g.outcomes.contains_key(&key) {
                            g.outcomes.insert(
                                key,
                                OutcomeRecord {
                                    asset,
                                    window_start,
                                    market_id: market_id.clone(),
                                    outcome_yes,
                                    arrived_ts_ms: arrived_ms,
                                },
                            );
                            outcome_log = Some(json!({
                                "schema": 1,
                                "version": env!("CARGO_PKG_VERSION"),
                                "git_commit": telemetry::GIT_COMMIT,
                                "kind": "outcome",
                                "ts_ms": arrived_ms,
                                "arrived_ts_ms": arrived_ms,
                                "day_utc": day_utc_from_secs(window_start),
                                "venue": Venue::Poly.name(),
                                "market_id": market_id,
                                "asset": asset.name(),
                                "timeframe": "5m",
                                "window_start": window_start,
                                "window_end": window_start + WINDOW_SECS,
                                "outcome_yes": outcome_yes,
                            }));
                        }
                    }
                }
                if let Some(rec) = outcome_log {
                    append_log(&rec);
                }
            }

            // 2. Settle open fills and update Sized ledgers + drawdown halts.
            for (market_id, strategy, ledger, market) in due_fills {
                let known_outcome = {
                    let g = self.state.lock().unwrap();
                    g.outcomes
                        .get(&(market.asset, market.window_start))
                        .map(|r| r.outcome_yes)
                };
                let outcome_res = match known_outcome {
                    Some(oy) => Ok(Some(oy)),
                    None => {
                        self.api
                            .settlement_diagnostic(Venue::Poly, &market_id)
                            .await
                    }
                };
                let checked_ms = now_ms();
                let checked_sec = checked_ms / 1000;
                let mut logs = Vec::new();
                {
                    let mut g = self.state.lock().unwrap();
                    let key = (market_id.clone(), strategy, ledger);
                    let Some(fill) = g.open_fills.get_mut(&key) else {
                        continue;
                    };
                    fill.settlement_attempts += 1;
                    match outcome_res {
                        Ok(Some(outcome_yes)) => {
                            let fill_done = g.open_fills.remove(&key).unwrap();
                            let okey = (fill_done.market.asset, fill_done.market.window_start);
                            if !g.outcomes.contains_key(&okey) {
                                g.outcomes.insert(
                                    okey,
                                    OutcomeRecord {
                                        asset: fill_done.market.asset,
                                        window_start: fill_done.market.window_start,
                                        market_id: fill_done.market.id.clone(),
                                        outcome_yes,
                                        arrived_ts_ms: checked_ms,
                                    },
                                );
                                logs.push(json!({
                                    "schema": 1,
                                    "version": env!("CARGO_PKG_VERSION"),
                                    "git_commit": telemetry::GIT_COMMIT,
                                    "kind": "outcome",
                                    "ts_ms": checked_ms,
                                    "arrived_ts_ms": checked_ms,
                                    "day_utc": day_utc_from_secs(fill_done.market.window_start),
                                    "venue": Venue::Poly.name(),
                                    "market_id": fill_done.market.id,
                                    "asset": fill_done.market.asset.name(),
                                    "timeframe": "5m",
                                    "window_start": fill_done.market.window_start,
                                    "window_end": fill_done.market.window_end,
                                    "outcome_yes": outcome_yes,
                                }));
                            }
                            let won = fill_done.side_yes == outcome_yes;
                            let payout = if won {
                                fill_done.qty.saturating_mul(ONE)
                            } else {
                                0
                            };
                            let net_pnl = settlement_pnl_micro(
                                fill_done.side_yes,
                                outcome_yes,
                                fill_done.qty,
                                fill_done.cost_micro,
                                fill_done.fee_micro,
                            );
                            let (bal_json, just_halted) = if ledger == LedgerKind::Sized {
                                let sl = g.sized_ledgers.get_mut(&strategy).unwrap();
                                let halted_now = sl.settle_fill(
                                    fill_done.market.window_start,
                                    fill_done.cost_micro.saturating_add(fill_done.fee_micro),
                                    payout,
                                );
                                (sl.snapshot_json(), halted_now)
                            } else {
                                (Value::Null, false)
                            };
                            logs.push(json!({
                                "schema": 1,
                                "version": env!("CARGO_PKG_VERSION"),
                                "git_commit": telemetry::GIT_COMMIT,
                                "kind": "settlement",
                                "strategy": strategy.as_str(),
                                "ledger": ledger.as_str(),
                                "status": "SETTLED",
                                "ts_ms": checked_ms,
                                "day_utc": day_utc_from_secs(fill_done.market.window_start),
                                "venue": Venue::Poly.name(),
                                "market_id": fill_done.market.id,
                                "asset": fill_done.market.asset.name(),
                                "timeframe": "5m",
                                "window_start": fill_done.market.window_start,
                                "window_end": fill_done.market.window_end,
                                "side": if fill_done.side_yes { "YES" } else { "NO" },
                                "qty": fill_done.qty,
                                "fill_price_micro": fill_done.cost_micro / fill_done.qty.max(1),
                                "cost_micro": fill_done.cost_micro,
                                "fee_micro": fill_done.fee_micro,
                                "slippage_micro": fill_done.slippage_micro,
                                "outcome_yes": outcome_yes,
                                "won": won,
                                "net_pnl_micro": net_pnl,
                                "balance": bal_json,
                                "prev_results": results_to_json(&fill_done.prev_results),
                                "settlement_attempts": fill_done.settlement_attempts,
                            }));
                            if just_halted {
                                logs.push(json!({
                                    "schema": 1,
                                    "version": env!("CARGO_PKG_VERSION"),
                                    "git_commit": telemetry::GIT_COMMIT,
                                    "kind": "drawdown_halt",
                                    "strategy": strategy.as_str(),
                                    "ledger": "sized",
                                    "ts_ms": checked_ms,
                                    "day_utc": day_utc_from_secs(checked_sec),
                                    "reason": "DRAWDOWN_15PCT_FROM_PEAK",
                                    "balance": g.sized_ledgers.get(&strategy).unwrap().snapshot_json(),
                                }));
                            }
                        }
                        _ => {
                            let timed_out = checked_sec
                                >= fill
                                    .market
                                    .window_end
                                    .saturating_add(UNRESOLVED_TIMEOUT_SECS)
                                || fill.settlement_attempts >= MAX_SETTLEMENT_ATTEMPTS;
                            if timed_out {
                                let fill_done = g.open_fills.remove(&key).unwrap();
                                let bal_json = if ledger == LedgerKind::Sized {
                                    let sl = g.sized_ledgers.get_mut(&strategy).unwrap();
                                    sl.release_unresolved(
                                        fill_done.market.window_start,
                                        fill_done.cost_micro.saturating_add(fill_done.fee_micro),
                                    );
                                    sl.snapshot_json()
                                } else {
                                    Value::Null
                                };
                                logs.push(json!({
                                    "schema": 1,
                                    "version": env!("CARGO_PKG_VERSION"),
                                    "git_commit": telemetry::GIT_COMMIT,
                                    "kind": "settlement",
                                    "strategy": strategy.as_str(),
                                    "ledger": ledger.as_str(),
                                    "status": "UNRESOLVED",
                                    "ts_ms": checked_ms,
                                    "day_utc": day_utc_from_secs(fill_done.market.window_start),
                                    "venue": Venue::Poly.name(),
                                    "market_id": fill_done.market.id,
                                    "asset": fill_done.market.asset.name(),
                                    "timeframe": "5m",
                                    "window_start": fill_done.market.window_start,
                                    "window_end": fill_done.market.window_end,
                                    "side": if fill_done.side_yes { "YES" } else { "NO" },
                                    "qty": fill_done.qty,
                                    "fill_price_micro": fill_done.cost_micro / fill_done.qty.max(1),
                                    "cost_micro": fill_done.cost_micro,
                                    "fee_micro": fill_done.fee_micro,
                                    "slippage_micro": fill_done.slippage_micro,
                                    "outcome_yes": Value::Null,
                                    "won": Value::Null,
                                    "net_pnl_micro": Value::Null,
                                    "balance": bal_json,
                                    "prev_results": results_to_json(&fill_done.prev_results),
                                    "settlement_attempts": fill_done.settlement_attempts,
                                }));
                            }
                        }
                    }
                }
                for rec in logs {
                    append_log(&rec);
                }
            }
        }
    }
}

async fn execute_entry(api: Api, state: Arc<Mutex<SharedState>>, p: PlannedExec) {
    let delay = execution::delay();
    let delay_ms = delay.as_millis() as u64;
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }

    // Never cancel because price or signal changed during the delay.
    let fresh_res = api.book_rest(&p.market).await;
    let exec_ts_ms = now_ms();
    let day_utc = day_utc_from_secs(p.market.window_start);

    let Ok(book) = fresh_res else {
        let bal = {
            let mut g = state.lock().unwrap();
            if p.ledger == LedgerKind::Sized {
                if let Some(sl) = g.sized_ledgers.get_mut(&p.strategy) {
                    sl.commit_fill(p.market.window_start, p.reserve_micro, 0);
                }
            }
            if let Some(tm) = g.markets.get_mut(&p.market.id) {
                let slot = tm.slots.entry((p.strategy, p.ledger)).or_default();
                slot.in_flight = false;
                slot.last_attempt_ms = exec_ts_ms;
            }
            if p.ledger == LedgerKind::Sized {
                g.sized_ledgers
                    .get(&p.strategy)
                    .map(|s| s.snapshot_json())
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            }
        };
        append_log(&json!({
            "schema": 1,
            "version": env!("CARGO_PKG_VERSION"),
            "git_commit": telemetry::GIT_COMMIT,
            "kind": "attempt",
            "strategy": p.strategy.as_str(),
            "ledger": p.ledger.as_str(),
            "status": "UNFILLED",
            "reason": "FRESH_BOOK_ERROR",
            "ts_ms": exec_ts_ms,
            "day_utc": day_utc,
            "delay_ms": delay_ms,
            "venue": Venue::Poly.name(),
            "market_id": p.market.id,
            "asset": p.market.asset.name(),
            "timeframe": "5m",
            "window_start": p.market.window_start,
            "window_end": p.market.window_end,
            "side": if p.side_yes { "YES" } else { "NO" },
            "target_qty": p.target_qty,
            "prev_results": results_to_json(&p.prev_results),
            "signal_ask_micro": p.signal_ask.0,
            "limit_micro": p.signal_ask.0.saturating_add(LIMIT_PAD_MICRO).min(ONE.saturating_sub(1)),
            "bid_micro": Value::Null,
            "bid_size": Value::Null,
            "ask_micro": Value::Null,
            "ask_size": Value::Null,
            "quote_age_ms": Value::Null,
            "fill_price_micro": Value::Null,
            "fee_micro": Value::Null,
            "outcome_yes": Value::Null,
            "net_pnl_micro": Value::Null,
            "balance": bal,
        }));
        return;
    };

    let quote_age_ms = book.received.elapsed().as_millis() as u64;
    let (fresh_bid, fresh_ask) = side_bid_ask(&book, p.side_yes);
    let (limit, leg) = simulate_ioc_fill(
        p.signal_ask.0,
        &book,
        p.side_yes,
        p.target_qty,
        p.budget_micro,
    );

    if leg.qty >= 1 {
        let fill_price_micro = leg.cost / leg.qty;
        let bal = {
            let mut g = state.lock().unwrap();
            if p.ledger == LedgerKind::Sized {
                if let Some(sl) = g.sized_ledgers.get_mut(&p.strategy) {
                    sl.commit_fill(
                        p.market.window_start,
                        p.reserve_micro,
                        leg.cost.saturating_add(leg.fee),
                    );
                }
            }
            let key = (p.market.id.clone(), p.strategy, p.ledger);
            g.filled_keys.insert(key.clone());
            if let Some(tm) = g.markets.get_mut(&p.market.id) {
                let slot = tm.slots.entry((p.strategy, p.ledger)).or_default();
                slot.in_flight = false;
                slot.filled = true;
                slot.last_attempt_ms = exec_ts_ms;
            }
            g.open_fills.insert(
                key,
                OpenFill {
                    strategy: p.strategy,
                    ledger: p.ledger,
                    market: p.market.clone(),
                    side_yes: p.side_yes,
                    qty: leg.qty,
                    cost_micro: leg.cost,
                    fee_micro: leg.fee,
                    slippage_micro: leg.slip,
                    prev_results: p.prev_results.clone(),
                    fill_ts_ms: exec_ts_ms,
                    settlement_attempts: 0,
                },
            );
            if p.ledger == LedgerKind::Sized {
                g.sized_ledgers
                    .get(&p.strategy)
                    .map(|s| s.snapshot_json())
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            }
        };
        append_log(&json!({
            "schema": 1,
            "version": env!("CARGO_PKG_VERSION"),
            "git_commit": telemetry::GIT_COMMIT,
            "kind": "fill",
            "strategy": p.strategy.as_str(),
            "ledger": p.ledger.as_str(),
            "status": "FILLED",
            "ts_ms": exec_ts_ms,
            "day_utc": day_utc,
            "delay_ms": delay_ms,
            "venue": Venue::Poly.name(),
            "market_id": p.market.id,
            "asset": p.market.asset.name(),
            "timeframe": "5m",
            "window_start": p.market.window_start,
            "window_end": p.market.window_end,
            "side": if p.side_yes { "YES" } else { "NO" },
            "qty": leg.qty,
            "target_qty": p.target_qty,
            "prev_results": results_to_json(&p.prev_results),
            "signal_ask_micro": p.signal_ask.0,
            "limit_micro": limit,
            "bid_micro": fresh_bid.map(|x| x.0),
            "bid_size": fresh_bid.map(|x| x.1),
            "ask_micro": fresh_ask.map(|x| x.0),
            "ask_size": fresh_ask.map(|x| x.1),
            "quote_age_ms": quote_age_ms,
            "fill_price_micro": fill_price_micro,
            "cost_micro": leg.cost,
            "fee_micro": leg.fee,
            "slippage_micro": leg.slip,
            "outcome_yes": Value::Null,
            "net_pnl_micro": Value::Null,
            "balance": bal,
        }));
    } else {
        let bal = {
            let mut g = state.lock().unwrap();
            if p.ledger == LedgerKind::Sized {
                if let Some(sl) = g.sized_ledgers.get_mut(&p.strategy) {
                    sl.commit_fill(p.market.window_start, p.reserve_micro, 0);
                }
            }
            if let Some(tm) = g.markets.get_mut(&p.market.id) {
                let slot = tm.slots.entry((p.strategy, p.ledger)).or_default();
                slot.in_flight = false;
                slot.last_attempt_ms = exec_ts_ms;
            }
            if p.ledger == LedgerKind::Sized {
                g.sized_ledgers
                    .get(&p.strategy)
                    .map(|s| s.snapshot_json())
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            }
        };
        append_log(&json!({
            "schema": 1,
            "version": env!("CARGO_PKG_VERSION"),
            "git_commit": telemetry::GIT_COMMIT,
            "kind": "attempt",
            "strategy": p.strategy.as_str(),
            "ledger": p.ledger.as_str(),
            "status": "UNFILLED",
            "reason": "NO_EXECUTABLE_DEPTH_AT_LIMIT",
            "ts_ms": exec_ts_ms,
            "day_utc": day_utc,
            "delay_ms": delay_ms,
            "venue": Venue::Poly.name(),
            "market_id": p.market.id,
            "asset": p.market.asset.name(),
            "timeframe": "5m",
            "window_start": p.market.window_start,
            "window_end": p.market.window_end,
            "side": if p.side_yes { "YES" } else { "NO" },
            "target_qty": p.target_qty,
            "prev_results": results_to_json(&p.prev_results),
            "signal_ask_micro": p.signal_ask.0,
            "limit_micro": limit,
            "bid_micro": fresh_bid.map(|x| x.0),
            "bid_size": fresh_bid.map(|x| x.1),
            "ask_micro": fresh_ask.map(|x| x.0),
            "ask_size": fresh_ask.map(|x| x.1),
            "quote_age_ms": quote_age_ms,
            "fill_price_micro": Value::Null,
            "fee_micro": Value::Null,
            "outcome_yes": Value::Null,
            "net_pnl_micro": Value::Null,
            "balance": bal,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markets::Level;
    use std::time::Instant;

    fn mk_out(asset: Asset, ws: u64, oy: bool, arr_ms: u64) -> OutcomeRecord {
        OutcomeRecord {
            asset,
            window_start: ws,
            market_id: asset.poly_slug(ws, WINDOW_SECS),
            outcome_yes: oy,
            arrived_ts_ms: arr_ms,
        }
    }

    fn mk_book(yes: Vec<Level>, no: Vec<Level>) -> Book {
        Book {
            yes,
            no,
            elapsed: 0,
            received: Instant::now(),
            server_time: None,
        }
    }

    #[test]
    fn trend3_and_trend6_majority_ties_and_missing_results() {
        let w = 1_800_000_000u64;
        let sig = (w + 45) * 1000;
        let mut m = HashMap::new();

        // Only 2 of 3 -> trend3 RESULTS_PENDING
        m.insert(
            (Asset::Btc, w - 300),
            mk_out(Asset::Btc, w - 300, true, sig - 1000),
        );
        m.insert(
            (Asset::Btc, w - 600),
            mk_out(Asset::Btc, w - 600, true, sig - 2000),
        );
        assert!(matches!(
            evaluate_trend3(&m, Asset::Btc, w, sig),
            SignalEval::ResultsPending { .. }
        ));

        // 3rd arrived AFTER signal -> still RESULTS_PENDING (zero lookahead)
        m.insert(
            (Asset::Btc, w - 900),
            mk_out(Asset::Btc, w - 900, false, sig + 1),
        );
        assert!(matches!(
            evaluate_trend3(&m, Asset::Btc, w, sig),
            SignalEval::ResultsPending { .. }
        ));

        // 3rd arrived before signal -> 2 YES / 1 NO => YES
        m.insert(
            (Asset::Btc, w - 900),
            mk_out(Asset::Btc, w - 900, false, sig - 3000),
        );
        assert!(matches!(
            evaluate_trend3(&m, Asset::Btc, w, sig),
            SignalEval::Ready {
                trend_yes: true,
                ..
            }
        ));

        // trend6 with only 3 available -> RESULTS_PENDING (needs >= 4)
        assert!(matches!(
            evaluate_trend6(&m, Asset::Btc, w, sig),
            SignalEval::ResultsPending { .. }
        ));

        // Add 4th result = NO -> 2 YES / 2 NO => Tie
        m.insert(
            (Asset::Btc, w - 1200),
            mk_out(Asset::Btc, w - 1200, false, sig - 4000),
        );
        assert!(matches!(
            evaluate_trend6(&m, Asset::Btc, w, sig),
            SignalEval::Tie { .. }
        ));

        // Add 5th result = NO -> 2 YES / 3 NO => NO
        m.insert(
            (Asset::Btc, w - 1500),
            mk_out(Asset::Btc, w - 1500, false, sig - 5000),
        );
        assert!(matches!(
            evaluate_trend6(&m, Asset::Btc, w, sig),
            SignalEval::Ready {
                trend_yes: false,
                ..
            }
        ));

        // Add 6th result = YES -> 3 YES / 3 NO => Tie
        m.insert(
            (Asset::Btc, w - 1800),
            mk_out(Asset::Btc, w - 1800, true, sig - 6000),
        );
        assert!(matches!(
            evaluate_trend6(&m, Asset::Btc, w, sig),
            SignalEval::Tie { .. }
        ));
    }

    #[test]
    fn entry_filters_and_ioc_limit_fills() {
        let ws = 1_800_000_000u64;
        let we = ws + 300;
        let ts = (ws + 60) * 1000;

        assert!(
            check_trend_entry_filters(ws, we, ts, Some((700_000, 5)), Some((720_000, 5))).is_ok()
        );
        assert_eq!(
            check_trend_entry_filters(
                ws,
                we,
                (ws + 29) * 1000,
                Some((700_000, 5)),
                Some((720_000, 5))
            ),
            Err("OUTSIDE_ENTRY_WINDOW")
        );
        assert_eq!(
            check_trend_entry_filters(
                ws,
                we,
                (we - 59) * 1000,
                Some((700_000, 5)),
                Some((720_000, 5))
            ),
            Err("OUTSIDE_ENTRY_WINDOW")
        );
        assert_eq!(
            check_trend_entry_filters(ws, we, ts, Some((700_000, 5)), Some((730_000, 5))),
            Err("SPREAD_TOO_WIDE")
        );
        assert_eq!(
            check_trend_entry_filters(ws, we, ts, Some((580_000, 5)), Some((600_000, 5))),
            Err("MID_OUT_OF_BAND")
        );

        let b = mk_book(
            vec![Level {
                price: 705_000,
                qty: 3,
            }],
            vec![Level {
                price: 295_000,
                qty: 3,
            }],
        );
        let (lim, leg) = simulate_ioc_fill(700_000, &b, true, 2, u64::MAX);
        assert_eq!(lim, 710_000);
        assert_eq!(leg.qty, 2);
        assert_eq!(leg.cost, 2 * 706_000);
        assert!(leg.fee > 0);

        // Fresh ask above limit -> 0 fill
        let b_hi = mk_book(
            vec![Level {
                price: 710_000,
                qty: 3,
            }],
            vec![],
        );
        let (_, miss) = simulate_ioc_fill(700_000, &b_hi, true, 1, u64::MAX);
        assert_eq!(miss.qty, 0);
    }

    #[test]
    fn sized_ledger_1pct_stake_window_cap_unsettled_and_drawdown_stop() {
        let mut sl = SizedLedger::default();
        let w = 1_800_000_000u64;

        // Equity = $100 -> 1% stake = $1.00. At signal ask 70c (limit 71c + 2c fee = 73c), buys 1 contract.
        let d1 = sl.plan_and_reserve(w, 700_000, 10);
        let SizeDecision::Allow {
            qty, reserve_micro, ..
        } = d1
        else {
            panic!("expected Allow");
        };
        assert_eq!(qty, 1);
        sl.commit_fill(w, reserve_micro, 730_000);
        // Equity still $100 (cash $99.27 + open_cost $0.73), unsettled winnings NOT added.
        assert_eq!(sl.equity_micro(), 100 * ONE);
        assert_eq!(sl.cash_micro, 100 * ONE - 730_000);

        // If signal ask is 25c (limit 26c + 2c fee = 28c), $1.00 stake -> 3 contracts, capped by displayed_size=2.
        let d2 = sl.plan_and_reserve(w, 250_000, 2);
        let SizeDecision::Allow {
            qty: q2,
            reserve_micro: r2,
            ..
        } = d2
        else {
            panic!("expected Allow capped by displayed size");
        };
        assert_eq!(q2, 2);
        sl.commit_fill(w, r2, 560_000);

        // Test 5% per-window cap ($5.00): fill up remaining window budget
        let mut used = *sl.window_risk_micro.get(&w).unwrap();
        assert_eq!(used, 730_000 + 560_000);
        // Push window risk close to $5.00
        *sl.window_risk_micro.get_mut(&w).unwrap() = 4_800_000;
        assert_eq!(
            sl.plan_and_reserve(w, 700_000, 5),
            SizeDecision::Skip("WINDOW_CAP_REACHED")
        );

        // Test STAKE_TOO_SMALL: drop equity to $60 -> 1% stake = $0.60 < 73c unit cost
        let mut sl_small = SizedLedger::default();
        sl_small.cash_micro = 60 * ONE;
        sl_small.peak_equity_micro = 60 * ONE;
        assert_eq!(
            sl_small.plan_and_reserve(w, 700_000, 5),
            SizeDecision::Skip("STAKE_TOO_SMALL")
        );

        // Test 15% drawdown stop: start $100, lose $15 -> equity $85 <= $85 floor -> halted!
        let mut sl_dd = SizedLedger::default();
        sl_dd.commit_fill(w, 0, 15 * ONE);
        let halted_now = sl_dd.settle_fill(w, 15 * ONE, 0);
        assert!(halted_now);
        assert!(sl_dd.halted);
        assert_eq!(
            sl_dd.plan_and_reserve(w + 300, 500_000, 5),
            SizeDecision::Skip("DRAWDOWN_HALTED")
        );
    }

    #[test]
    fn settlement_and_restart_persistence_restore_outcomes_balances_and_halt() {
        assert_eq!(
            settlement_pnl_micro(true, true, 2, 1_440_000, 40_000),
            520_000
        );
        assert_eq!(
            settlement_pnl_micro(true, false, 2, 1_440_000, 40_000),
            -1_480_000
        );

        let path = std::env::temp_dir()
            .join(format!("trend-shadow-test-{}.jsonl", now_ms()))
            .to_string_lossy()
            .to_string();
        let w = 1_800_000_000u64;
        let mid = Asset::Btc.poly_slug(w, 300);

        append_log_to(
            &path,
            &json!({
                "kind": "outcome",
                "asset": "BTC",
                "window_start": w - 300,
                "market_id": Asset::Btc.poly_slug(w - 300, 300),
                "outcome_yes": true,
                "arrived_ts_ms": (w + 10) * 1000,
            }),
        );
        append_log_to(
            &path,
            &json!({
                "kind": "fill",
                "strategy": "trend3_hold",
                "ledger": "sized",
                "asset": "BTC",
                "window_start": w,
                "market_id": mid,
                "side": "YES",
                "qty": 1,
                "cost_micro": 720_000,
                "fee_micro": 20_000,
                "slippage_micro": 1_000,
                "ts_ms": (w + 45) * 1000,
                "prev_results": [],
            }),
        );
        append_log_to(
            &path,
            &json!({
                "kind": "drawdown_halt",
                "strategy": "trend6_control",
                "ledger": "sized",
            }),
        );

        let ps = load_persisted_state(&path);
        assert_eq!(
            ps.outcomes.get(&(Asset::Btc, w - 300)).unwrap().outcome_yes,
            true
        );
        assert!(ps.open_fills.contains_key(&(
            mid.clone(),
            StrategyId::Trend3Hold,
            LedgerKind::Sized
        )));
        let sl3 = ps.sized_ledgers.get(&StrategyId::Trend3Hold).unwrap();
        assert_eq!(sl3.open_cost_micro, 740_000);
        assert_eq!(sl3.cash_micro, 100 * ONE - 740_000);
        assert!(
            ps.sized_ledgers
                .get(&StrategyId::Trend6Control)
                .unwrap()
                .halted
        );

        let _ = std::fs::remove_file(&path);
    }
}
