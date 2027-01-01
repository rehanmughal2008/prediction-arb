//! Cross-venue & spot lead-lag ("Leading") paper-trading strategy for 15-minute crypto markets.
//!
//! When Coinbase spot or one prediction venue reprices sharply while the paired equal-target
//! venue lags behind by more than fees + slippage stress, this module evaluates a single-leg
//! IOC paper entry on the lagging venue, confirmed over a short 500ms + latency window.

use crate::execution;
use crate::markets::{self, Book, Market, Venue, ONE};
use anyhow::{ensure, Result};
use serde_json::{json, Value};
use std::time::Duration;

pub const WINDOW_SECS_15M: u64 = 900;
pub const SETTLEMENT_DELAY: u64 = 60;
pub const CONFIRM_DELAY: Duration = Duration::from_millis(250);
/// Minimum Take-Profit floor (15.0%) for unhedged Leading trades to avoid negative-skew scalping.
pub const MIN_TP_BPS: u64 = 1500;
/// Minimum Take-Profit floor (25.0%) for higher-volatility HYPE Leading breakouts.
pub const HYPE_MIN_TP_BPS: u64 = 2500;
/// Stop-Loss threshold (-25.0% of committed capital) for open Leading trades.
pub const STOP_LOSS_BPS: u64 = 2500;
/// Wider Stop-Loss threshold (-45.0%) for smaller-size HYPE Leading trades to avoid spread whipsaws.
pub const HYPE_STOP_LOSS_BPS: u64 = 4500;
pub fn min_tp_bps(asset: &str) -> u64 {
    if asset == "HYPE" {
        HYPE_MIN_TP_BPS
    } else {
        MIN_TP_BPS
    }
}
pub fn stop_loss_bps(asset: &str) -> u64 {
    if asset == "HYPE" {
        HYPE_STOP_LOSS_BPS
    } else {
        STOP_LOSS_BPS
    }
}
/// Maximum downward price drop per contract (2.0c) allowed during the fill delay before aborting as a falling knife.
pub const MAX_DROP_PER_CONTRACT_MICRO: i64 = 20_000;

#[derive(Clone, Copy, Debug)]
pub struct LeadPolicy {
    pub enabled: bool,
    /// Minimum cross-venue ask gap (microdollars) required to flag a lagging venue.
    pub min_gap_micro: u64,
    /// Minimum pure cross-venue gap when spot impulse is unavailable or neutral.
    pub pure_cross_gap_micro: u64,
    /// Minimum short-horizon Coinbase spot impulse (bps) confirming direction.
    pub min_spot_impulse_bps: i64,
    /// Require confirming Coinbase spot impulse (blocks blind altcoin / stale-book cross-lag trades).
    pub require_spot_impulse: bool,
    /// Allowed lagging-venue ask band (microdollars).
    pub min_price: u64,
    pub max_price: u64,
    /// Time remaining window (seconds) — stays outside near-expiry bonding (<120s).
    pub min_secs_left: u64,
    pub max_secs_left: u64,
    /// Risk caps per lead trade.
    pub max_trade_usd: u64,
    pub max_venue_pct: u64,
}

impl Default for LeadPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            min_gap_micro: 40_000, // 4.0c lead-lag gap with spot confirmation
            pure_cross_gap_micro: 60_000, // 6.0c pure cross-venue lag when spot requirement is disabled
            min_spot_impulse_bps: 12,     // 0.12% short-horizon spot impulse
            require_spot_impulse: true,
            min_price: 200_000,     // 20c floor
            max_price: 650_000,     // 65c ceiling (balanced risk/reward)
            min_secs_left: 120,     // stay clear of 120s near-expiry bonding window
            max_secs_left: 840,     // skip first 60s of window discovery
            max_trade_usd: 5 * ONE, // $5.00 max commitment per lead event
            max_venue_pct: 10,      // max 10% of lagging venue cash per trade
        }
    }
}

impl LeadPolicy {
    pub fn for_asset(self, asset: markets::Asset) -> Self {
        if asset == markets::Asset::Hype {
            Self {
                min_gap_micro: self.min_gap_micro.max(60_000),
                min_spot_impulse_bps: self.min_spot_impulse_bps.max(20),
                min_price: self.min_price.max(400_000),
                max_trade_usd: self.max_trade_usd.min(2 * ONE),
                ..self
            }
        } else {
            self
        }
    }
    pub fn trade_budget(self, venue_cash: u64) -> u64 {
        let pct_cap = venue_cash.saturating_mul(self.max_venue_pct) / 100;
        pct_cap.min(self.max_trade_usd).min(venue_cash)
    }
}

#[derive(Clone, Debug)]
pub struct LeadTrade {
    pub key: String,
    pub venue: Venue,
    pub lead_source: String,
    pub asset: String,
    pub market_id: String,
    pub side_yes: bool,
    pub kmult: u64,
    pub opened: u64,
    pub secs_left: u64,
    pub window_start: u64,
    pub matures: u64,
    pub qty: u64,
    pub cost: u64,
    pub fee: u64,
    pub lead_gap_micro: u64,
    pub spot_move_bps: Option<i64>,
    pub slip: i64,
}

impl LeadTrade {
    pub fn total(&self) -> u64 {
        self.cost.saturating_add(self.fee)
    }
    pub fn est_payout(&self) -> u64 {
        self.qty.saturating_mul(ONE)
    }
    pub fn est_net(&self) -> i128 {
        i128::from(self.est_payout()) - i128::from(self.total())
    }
    pub fn validate(&self) -> Result<()> {
        let vtag = if self.venue == Venue::Kalshi {
            "K"
        } else {
            "P"
        };
        ensure!(
            markets::Asset::from_name(&self.asset).is_some()
                && crate::paper::valid_window_key(
                    &self.key,
                    &format!("LEAD:{vtag}:{}:{}", self.asset, self.window_start),
                ),
            "invalid lead trade key"
        );
        ensure!(
            !self.market_id.is_empty() && !self.lead_source.is_empty(),
            "missing lead market metadata"
        );
        ensure!(
            self.qty > 0
                && self.qty <= 10_000
                && self.cost > 0
                && self.cost < self.qty * ONE
                && self.total() < self.qty * ONE
                && self.fee <= self.qty * ONE
                && self.slip.unsigned_abs() <= 5_000 * ONE,
            "invalid lead trade amounts"
        );
        ensure!(
            self.window_start % WINDOW_SECS_15M == 0
                && self.opened >= self.window_start
                && self.opened < self.window_start + WINDOW_SECS_15M
                && self.matures == self.window_start + WINDOW_SECS_15M + SETTLEMENT_DELAY,
            "invalid lead trade timestamps"
        );
        Ok(())
    }
    pub fn to_json(&self) -> Value {
        json!({
            "key": self.key,
            "venue": if self.venue == Venue::Kalshi { "kalshi" } else { "poly" },
            "lead_source": self.lead_source,
            "asset": self.asset,
            "market_id": self.market_id,
            "side_yes": self.side_yes,
            "kmult": self.kmult,
            "opened": self.opened,
            "secs_left": self.secs_left,
            "window_start": self.window_start,
            "matures": self.matures,
            "qty": self.qty,
            "cost": self.cost,
            "fee": self.fee,
            "lead_gap_micro": self.lead_gap_micro,
            "spot_move_bps": self.spot_move_bps,
            "slip": self.slip,
        })
    }
    pub fn from_json(v: &Value) -> Result<Self> {
        let s = |k: &str| -> Result<String> {
            v[k].as_str()
                .map(ToOwned::to_owned)
                .ok_or_else(|| anyhow::anyhow!("missing lead field {k}"))
        };
        let n = |k: &str| -> Result<u64> {
            v[k].as_u64()
                .ok_or_else(|| anyhow::anyhow!("missing lead field {k}"))
        };
        let b = |k: &str| -> Result<bool> {
            v[k].as_bool()
                .ok_or_else(|| anyhow::anyhow!("missing lead field {k}"))
        };
        let venue = match s("venue")?.as_str() {
            "kalshi" => Venue::Kalshi,
            "poly" => Venue::Poly,
            other => anyhow::bail!("invalid lead venue {other}"),
        };
        Ok(Self {
            key: s("key")?,
            venue,
            lead_source: s("lead_source")?,
            asset: s("asset")?,
            market_id: s("market_id")?,
            side_yes: b("side_yes")?,
            kmult: v["kmult"].as_u64().unwrap_or(1000),
            opened: n("opened")?,
            secs_left: n("secs_left")?,
            window_start: n("window_start")?,
            matures: n("matures")?,
            qty: n("qty")?,
            cost: n("cost")?,
            fee: n("fee")?,
            lead_gap_micro: v["lead_gap_micro"].as_u64().unwrap_or(0),
            spot_move_bps: v["spot_move_bps"].as_i64(),
            slip: v["slip"].as_i64().unwrap_or(0),
        })
    }
}

#[derive(Clone, Debug)]
pub struct SettledLead {
    pub trade: LeadTrade,
    pub closed: u64,
    pub outcome_yes: bool,
    pub payout: u64,
    pub source: &'static str,
    pub exit_fee: u64,
    pub target_bps: Option<u64>,
}

impl SettledLead {
    pub fn won(&self) -> bool {
        if self.source == "TAKE_PROFIT" || self.source == "STOP_LOSS" {
            self.net() > 0
        } else {
            self.outcome_yes == self.trade.side_yes
        }
    }
    pub fn net(&self) -> i128 {
        i128::from(self.payout) - i128::from(self.trade.total())
    }
}

#[derive(Clone, Debug)]
pub struct LeadSignal {
    pub key: String,
    pub lag_market: Market,
    pub side_yes: bool,
    pub kmult: u64,
    pub lead_source: String,
    pub lead_gap_micro: u64,
    pub spot_move_bps: Option<i64>,
    pub qty: u64,
    pub limit_price: u64,
    pub reference_price: u64,
    pub est_cost: u64,
    pub est_fee: u64,
}

pub fn lead_key(venue: Venue, asset: &str, window_start: u64) -> String {
    let vtag = if venue == Venue::Kalshi { "K" } else { "P" };
    format!("LEAD:{vtag}:{asset}:{window_start}")
}

/// Evaluates an equal-target 15m Kalshi/Polymarket pair for a cross-venue or spot-confirmed
/// lead-lag opportunity. Expects already-stressed fresh books (`execution::stressed`).
#[allow(clippy::too_many_arguments)]
pub fn evaluate_pair(
    kalshi: &Market,
    poly: &Market,
    aligned: bool,
    kmult: u64,
    k_book: &Book,
    p_book: &Book,
    cash: (u64, u64),
    policy: LeadPolicy,
    now: u64,
    spot_impulse_bps: Option<i64>,
) -> std::result::Result<LeadSignal, &'static str> {
    if !policy.enabled {
        return Err("LEAD_PAUSED");
    }
    if kalshi.window_start != poly.window_start
        || kalshi.window_end.saturating_sub(kalshi.window_start) != WINDOW_SECS_15M
    {
        return Err("INVALID_WINDOW");
    }
    if now < kalshi.window_start || now >= kalshi.window_end {
        return Err("WINDOW_INACTIVE");
    }
    let secs_left = kalshi.window_end.saturating_sub(now);
    if secs_left < policy.min_secs_left || secs_left > policy.max_secs_left {
        return Err("OUTSIDE_TIME_WINDOW");
    }
    let (Some(k_yes), Some(k_no), Some(p_yes), Some(p_no)) = (
        k_book.yes.first().map(|l| l.price),
        k_book.no.first().map(|l| l.price),
        p_book.yes.first().map(|l| l.price),
        p_book.no.first().map(|l| l.price),
    ) else {
        return Err("MISSING_LIQUIDITY");
    };

    // Align Polymarket prices to Kalshi's YES/NO direction.
    let (p_equiv_yes, p_equiv_no) = if aligned {
        (p_yes, p_no)
    } else {
        (p_no, p_yes)
    };

    // Check both directions (UP = Kalshi YES, DOWN = Kalshi NO) and pick the strongest valid lag.
    let mut best: Option<(u64, LeadSignal)> = None;
    for dir_up in [true, false] {
        let (k_ask, p_ask) = if dir_up {
            (k_yes, p_equiv_yes)
        } else {
            (k_no, p_equiv_no)
        };
        let (lag_venue, gap, lag_ask) = if k_ask > p_ask {
            (Venue::Poly, k_ask - p_ask, p_ask)
        } else if p_ask > k_ask {
            (Venue::Kalshi, p_ask - k_ask, k_ask)
        } else {
            continue;
        };

        let spot_agrees = spot_impulse_bps.is_some_and(|bps| {
            if dir_up {
                bps >= policy.min_spot_impulse_bps
            } else {
                bps <= -policy.min_spot_impulse_bps
            }
        });
        if policy.require_spot_impulse && !spot_agrees {
            continue;
        }
        let required_gap = if spot_agrees {
            policy.min_gap_micro
        } else {
            policy.pure_cross_gap_micro
        };
        if gap < required_gap {
            continue;
        }
        if lag_ask < policy.min_price || lag_ask > policy.max_price {
            continue;
        }

        let (lag_market, lag_side_yes, lag_book, venue_cash) = match lag_venue {
            Venue::Kalshi => (kalshi, dir_up, k_book, cash.0),
            Venue::Poly => (poly, if aligned { dir_up } else { !dir_up }, p_book, cash.1),
        };
        let budget = policy.trade_budget(venue_cash);
        if budget < lag_ask {
            continue;
        }
        let levels = execution::side(lag_book, lag_side_yes);
        let max_qty = (budget / lag_ask.max(1)).min(50);
        if max_qty == 0 {
            continue;
        }
        let fill = execution::sweep(
            levels,
            lag_venue,
            kmult,
            max_qty,
            policy.max_price,
            budget,
            lag_ask,
        );
        if fill.qty == 0 {
            continue;
        }
        // Require the cross-venue price lag to exceed per-contract fee + slippage stress.
        let fee_per = fill.fee / fill.qty;
        if gap <= fee_per + execution::slip() {
            continue;
        }
        let Some(limit_price) = execution::limit(levels, fill.qty) else {
            continue;
        };
        let lead_source = match (lag_venue, spot_agrees) {
            (Venue::Poly, true) => "SPOT+KALSHI",
            (Venue::Kalshi, true) => "SPOT+POLY",
            (Venue::Poly, false) => "KALSHI",
            (Venue::Kalshi, false) => "POLY",
        }
        .to_owned();
        let signal = LeadSignal {
            key: lead_key(lag_venue, lag_market.asset.name(), lag_market.window_start),
            lag_market: lag_market.clone(),
            side_yes: lag_side_yes,
            kmult,
            lead_source,
            lead_gap_micro: gap,
            spot_move_bps: spot_impulse_bps,
            qty: fill.qty,
            limit_price,
            reference_price: lag_ask,
            est_cost: fill.cost,
            est_fee: fill.fee,
        };
        if best.as_ref().is_none_or(|(g, _)| gap > *g) {
            best = Some((gap, signal));
        }
    }

    best.map(|(_, s)| s).ok_or("NO_LEAD_SIGNAL")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeadDiagnostic {
    pub reason: &'static str,
    pub lag_venue: Venue,
    pub lag_market_id: String,
    pub side_yes: bool,
    pub gap_micro: u64,
    pub lag_ask_micro: u64,
    pub lead_ask_micro: u64,
    pub spot_impulse_bps: Option<i64>,
    pub secs_left: u64,
}

/// Read-only diagnostic helper called only when `evaluate_pair` returns `Err("NO_LEAD_SIGNAL")`.
/// Reports the exact first filter that blocked the strongest cross-venue gap (>= 1c) without
/// changing any live evaluation rule.
#[allow(clippy::too_many_arguments)]
pub fn diagnose_pair(
    kalshi: &Market,
    poly: &Market,
    aligned: bool,
    kmult: u64,
    k_book: &Book,
    p_book: &Book,
    cash: (u64, u64),
    policy: LeadPolicy,
    now: u64,
    spot_impulse_bps: Option<i64>,
) -> Option<LeadDiagnostic> {
    const MIN_DIAG_GAP_MICRO: u64 = 10_000; // 1c minimum cross-venue gap to log
    if !policy.enabled
        || kalshi.window_start != poly.window_start
        || kalshi.window_end.saturating_sub(kalshi.window_start) != WINDOW_SECS_15M
        || now < kalshi.window_start
        || now >= kalshi.window_end
    {
        return None;
    }
    let secs_left = kalshi.window_end.saturating_sub(now);
    if secs_left < policy.min_secs_left || secs_left > policy.max_secs_left {
        return None;
    }
    let (Some(k_yes), Some(k_no), Some(p_yes), Some(p_no)) = (
        k_book.yes.first().map(|l| l.price),
        k_book.no.first().map(|l| l.price),
        p_book.yes.first().map(|l| l.price),
        p_book.no.first().map(|l| l.price),
    ) else {
        return None;
    };
    let (p_equiv_yes, p_equiv_no) = if aligned {
        (p_yes, p_no)
    } else {
        (p_no, p_yes)
    };

    let mut best: Option<LeadDiagnostic> = None;
    for dir_up in [true, false] {
        let (k_ask, p_ask) = if dir_up {
            (k_yes, p_equiv_yes)
        } else {
            (k_no, p_equiv_no)
        };
        let (lag_venue, gap, lag_ask, lead_ask) = if k_ask > p_ask {
            (Venue::Poly, k_ask - p_ask, p_ask, k_ask)
        } else if p_ask > k_ask {
            (Venue::Kalshi, p_ask - k_ask, k_ask, p_ask)
        } else {
            continue;
        };
        if gap < MIN_DIAG_GAP_MICRO {
            continue;
        }
        let (lag_market, lag_side_yes, lag_book, venue_cash) = match lag_venue {
            Venue::Kalshi => (kalshi, dir_up, k_book, cash.0),
            Venue::Poly => (poly, if aligned { dir_up } else { !dir_up }, p_book, cash.1),
        };
        let spot_agrees = spot_impulse_bps.is_some_and(|bps| {
            if dir_up {
                bps >= policy.min_spot_impulse_bps
            } else {
                bps <= -policy.min_spot_impulse_bps
            }
        });
        let reason = if policy.require_spot_impulse && !spot_agrees {
            "SPOT_IMPULSE_BELOW_MIN"
        } else {
            let required_gap = if spot_agrees {
                policy.min_gap_micro
            } else {
                policy.pure_cross_gap_micro
            };
            if gap < required_gap {
                "GAP_BELOW_MIN"
            } else if lag_ask < policy.min_price || lag_ask > policy.max_price {
                "PRICE_OUT_OF_BAND"
            } else {
                let budget = policy.trade_budget(venue_cash);
                let max_qty = (budget / lag_ask.max(1)).min(50);
                if budget < lag_ask || max_qty == 0 {
                    "INSUFFICIENT_BUDGET"
                } else {
                    let levels = execution::side(lag_book, lag_side_yes);
                    let fill = execution::sweep(
                        levels,
                        lag_venue,
                        kmult,
                        max_qty,
                        policy.max_price,
                        budget,
                        lag_ask,
                    );
                    if fill.qty == 0 {
                        "NO_SWEEP_DEPTH"
                    } else if gap <= (fill.fee / fill.qty) + execution::slip() {
                        "GAP_BELOW_FEE_PLUS_SLIP"
                    } else if execution::limit(levels, fill.qty).is_none() {
                        "NO_SWEEP_DEPTH"
                    } else {
                        continue;
                    }
                }
            }
        };
        let diag = LeadDiagnostic {
            reason,
            lag_venue,
            lag_market_id: lag_market.id.clone(),
            side_yes: lag_side_yes,
            gap_micro: gap,
            lag_ask_micro: lag_ask,
            lead_ask_micro: lead_ask,
            spot_impulse_bps,
            secs_left,
        };
        if best.as_ref().is_none_or(|b| diag.gap_micro > b.gap_micro) {
            best = Some(diag);
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markets::{Asset, Level};
    use std::time::Instant;

    fn sample_market(venue: Venue, id: &str, start: u64) -> Market {
        Market {
            venue,
            asset: Asset::Btc,
            id: id.into(),
            title: "BTC 15m".into(),
            rules: "rules".into(),
            close: markets::utc_format(start + WINDOW_SECS_15M),
            window_start: start,
            window_end: start + WINDOW_SECS_15M,
            target: Some(100_000 * markets::TARGET_SCALE),
        }
    }

    fn sample_book(yes: u64, no: u64, qty: u64) -> Book {
        Book {
            yes: vec![Level { price: yes, qty }],
            no: vec![Level { price: no, qty }],
            elapsed: 25,
            received: Instant::now(),
            server_time: None,
        }
    }

    #[test]
    fn detects_lagging_poly_with_spot_confirmation_and_caps_budget() {
        let start = 1_798_660_800;
        let km = sample_market(Venue::Kalshi, "KXBTC15M-TEST", start);
        let pm = sample_market(Venue::Poly, "cpc-btc-15m-test", start);
        // Kalshi repriced YES to 68c; Polymarket lags at 62c (6c gap > 4c)
        let kb = sample_book(680_000, 340_000, 20);
        let pb = sample_book(620_000, 400_000, 20);
        let sig = evaluate_pair(
            &km,
            &pm,
            true,
            1000,
            &kb,
            &pb,
            (50 * ONE, 50 * ONE),
            LeadPolicy::default(),
            start + 400,
            Some(18),
        )
        .unwrap();
        assert_eq!(sig.lag_market.venue, Venue::Poly);
        assert!(sig.side_yes);
        assert_eq!(sig.lead_source, "SPOT+KALSHI");
        assert_eq!(sig.lead_gap_micro, 60_000);
        assert!(sig.est_cost + sig.est_fee <= 5 * ONE);
    }

    #[test]
    fn rejects_inside_bonding_zone_and_small_gaps() {
        let start = 1_798_660_800;
        let km = sample_market(Venue::Kalshi, "KXBTC15M-TEST", start);
        let pm = sample_market(Venue::Poly, "cpc-btc-15m-test", start);
        let kb = sample_book(680_000, 340_000, 20);
        let pb = sample_book(620_000, 400_000, 20);
        // Inside 120s bonding zone -> rejected
        assert_eq!(
            evaluate_pair(
                &km,
                &pm,
                true,
                1000,
                &kb,
                &pb,
                (50 * ONE, 50 * ONE),
                LeadPolicy::default(),
                start + 820,
                Some(18),
            )
            .unwrap_err(),
            "OUTSIDE_TIME_WINDOW"
        );
        // Gap of 2c -> rejected
        let pb_tight = sample_book(660_000, 360_000, 20);
        assert_eq!(
            evaluate_pair(
                &km,
                &pm,
                true,
                1000,
                &kb,
                &pb_tight,
                (50 * ONE, 50 * ONE),
                LeadPolicy::default(),
                start + 400,
                Some(18),
            )
            .unwrap_err(),
            "NO_LEAD_SIGNAL"
        );
        // Missing or neutral spot impulse -> rejected by default guardrail
        assert_eq!(
            evaluate_pair(
                &km,
                &pm,
                true,
                1000,
                &kb,
                &pb,
                (50 * ONE, 50 * ONE),
                LeadPolicy::default(),
                start + 400,
                None,
            )
            .unwrap_err(),
            "NO_LEAD_SIGNAL"
        );
        // High-price entry (>65c) -> rejected by max_price cap
        let kb_hi = sample_book(820_000, 200_000, 20);
        let pb_hi = sample_book(760_000, 260_000, 20);
        assert_eq!(
            evaluate_pair(
                &km,
                &pm,
                true,
                1000,
                &kb_hi,
                &pb_hi,
                (50 * ONE, 50 * ONE),
                LeadPolicy::default(),
                start + 400,
                Some(18),
            )
            .unwrap_err(),
            "NO_LEAD_SIGNAL"
        );
    }
    #[test]
    fn hype_policy_tightens_breakout_filters_caps_size_and_widens_tp_sl() {
        let base = LeadPolicy::default();
        let hype = base.for_asset(markets::Asset::Hype);
        let btc = base.for_asset(markets::Asset::Btc);
        assert_eq!(hype.min_gap_micro, 60_000);
        assert_eq!(hype.min_spot_impulse_bps, 20);
        assert_eq!(hype.min_price, 400_000);
        assert_eq!(hype.max_trade_usd, 2 * ONE);
        assert_eq!(hype.trade_budget(50 * ONE), 2 * ONE);
        assert_eq!(min_tp_bps("HYPE"), 2500);
        assert_eq!(stop_loss_bps("HYPE"), 4500);
        assert_eq!(btc.min_gap_micro, 40_000);
        assert_eq!(btc.min_spot_impulse_bps, 12);
        assert_eq!(btc.min_price, 200_000);
        assert_eq!(btc.max_trade_usd, 5 * ONE);
        assert_eq!(min_tp_bps("BTC"), 1500);
        assert_eq!(stop_loss_bps("BTC"), 2500);
    }
    #[test]
    fn diagnose_pair_reports_exact_blocking_filter() {
        let start = 1_798_660_800;
        let km = sample_market(Venue::Kalshi, "KXBTC15M-TEST", start);
        let pm = sample_market(Venue::Poly, "cpc-btc-15m-test", start);
        let kb = sample_book(680_000, 340_000, 20);
        let pb = sample_book(620_000, 400_000, 20);

        // Missing/weak spot impulse -> SPOT_IMPULSE_BELOW_MIN
        let d_spot = diagnose_pair(
            &km,
            &pm,
            true,
            1000,
            &kb,
            &pb,
            (50 * ONE, 50 * ONE),
            LeadPolicy::default(),
            start + 400,
            Some(8),
        )
        .unwrap();
        assert_eq!(d_spot.reason, "SPOT_IMPULSE_BELOW_MIN");
        assert_eq!(d_spot.lag_venue, Venue::Poly);
        assert_eq!(d_spot.gap_micro, 60_000);
        assert_eq!(d_spot.lag_ask_micro, 620_000);

        // Strong spot impulse, 3c gap (< 4c) -> GAP_BELOW_MIN
        let pb_3c = sample_book(650_000, 370_000, 20);
        let d_gap = diagnose_pair(
            &km,
            &pm,
            true,
            1000,
            &kb,
            &pb_3c,
            (50 * ONE, 50 * ONE),
            LeadPolicy::default(),
            start + 400,
            Some(15),
        )
        .unwrap();
        assert_eq!(d_gap.reason, "GAP_BELOW_MIN");
        assert_eq!(d_gap.gap_micro, 30_000);

        // Strong spot impulse, 6c gap, lag ask 76c (> 65c) -> PRICE_OUT_OF_BAND
        let kb_hi = sample_book(820_000, 200_000, 20);
        let pb_hi = sample_book(760_000, 260_000, 20);
        let d_band = diagnose_pair(
            &km,
            &pm,
            true,
            1000,
            &kb_hi,
            &pb_hi,
            (50 * ONE, 50 * ONE),
            LeadPolicy::default(),
            start + 400,
            Some(18),
        )
        .unwrap();
        assert_eq!(d_band.reason, "PRICE_OUT_OF_BAND");
        assert_eq!(d_band.lag_ask_micro, 760_000);

        // Tiny gap (< 1c) -> None (not logged)
        let pb_same = sample_book(675_000, 345_000, 20);
        assert!(diagnose_pair(
            &km,
            &pm,
            true,
            1000,
            &kb,
            &pb_same,
            (50 * ONE, 50 * ONE),
            LeadPolicy::default(),
            start + 400,
            Some(18),
        )
        .is_none());
    }
}
