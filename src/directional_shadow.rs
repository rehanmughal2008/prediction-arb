//! Read-only, paper-only experimental directional shadow engine (15-minute Kalshi & Polymarket US).
//!
//! Strategies (each tracked independently with Flat + Sized ledgers):
//! - `momentum_cont` (Strategy A): 10s/30s/60s momentum alignment + volume acceleration + OBI +
//!   volatility-adjusted entry thresholds.
//! - `mean_reversion` (Strategy B): 20m Bollinger Bands + 14m RSI + 60m VWAP distance + rolling
//!   15m/60m support & resistance + buying/selling pressure exhaustion.
//! - `prob_mispricing` (Strategy C): Zero-drift log-normal probability `Phi(ln(S/K) / (sigma * sqrt(t)))`
//!   vs market ask + exact venue fee + 0.1c slippage, with full calibration telemetry.
//!
//! Markets: Kalshi and Polymarket US 15-minute crypto markets for BTC, ETH, SOL, XRP.
//! Execution: `execution::delay()` (250ms) -> fresh REST book -> IOC at `signal_ask + 1c` with
//! `0.1c` slippage (`execution::stressed`) and exact venue fee (`markets::single_leg_capped`).
//! Max 1 fill per market per `(strategy, ledger)`. Holds to official settlement while also
//! tracking live WS early-exit counterfactuals (+5c / +10c TP).
//!
//! Ledgers per strategy:
//! - `flat`: 1 contract per signal (pure signal EV & calibration measurement; no risk halts).
//! - `sized`: $100 start, 1% of `(cash + open_cost)` whole contracts capped by displayed size and
//!   5% per-window risk cap. Never spends unsettled winnings. Enforces daily loss limit (5% UTC day),
//!   consecutive-loss protection (3 losses -> 30m pause), and 15% peak-to-trough drawdown halt.
//!
//! Persistence: replays `directional-shadow.jsonl` on startup. Never mutates `paper::Ledger` or
//! any existing live strategy.

use crate::markets::{self, utc_format, Api, Asset, Book, Market, Venue, ONE, TARGET_SCALE};
use crate::ws::{WsBookUpdate, WsHub, WsSpotUpdate};
use crate::{execution, now, telemetry};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

pub const FILE: &str = "directional-shadow.jsonl";

pub const ASSETS: [Asset; 4] = [Asset::Btc, Asset::Eth, Asset::Sol, Asset::Xrp];
pub const WINDOW_SECS: u64 = 900;
pub const LIMIT_PAD_MICRO: u64 = 10_000; // +1c IOC limit pad
pub const MAX_SPREAD_MICRO: u64 = 40_000; // 4c max spread
pub const FLAT_QTY: u64 = 1;

// Strategy A (Momentum continuation) thresholds
pub const MOM_START_OFFSET_SECS: u64 = 60;
pub const MOM_END_BEFORE_CLOSE_SECS: u64 = 90;
pub const MOM_MIN_VOL_ACCEL: f64 = 1.5;
pub const MOM_MIN_OBI: f64 = 0.15;
pub const MOM_MIN_ASK_MICRO: u64 = 150_000;
pub const MOM_MAX_ASK_MICRO: u64 = 850_000;

// Strategy B (Mean reversion) thresholds
pub const MR_START_OFFSET_SECS: u64 = 90;
pub const MR_END_BEFORE_CLOSE_SECS: u64 = 120;
pub const MR_BB_Z_THRESH: f64 = 2.0;
pub const MR_RSI_HIGH: f64 = 70.0;
pub const MR_RSI_LOW: f64 = 30.0;
pub const MR_SR_EXTREME: f64 = 0.90;
pub const MR_MIN_ASK_MICRO: u64 = 150_000;
pub const MR_MAX_ASK_MICRO: u64 = 850_000;

// Strategy C (Probability mispricing) thresholds
pub const PM_START_OFFSET_SECS: u64 = 60;
pub const PM_END_BEFORE_CLOSE_SECS: u64 = 60;
pub const PM_MIN_EV_MICRO: i64 = 50_000; // +5c/contract after fee + slip
pub const PM_MIN_ASK_MICRO: u64 = 100_000;
pub const PM_MAX_ASK_MICRO: u64 = 900_000;

// Sized ledger risk parameters
pub const SIZED_START_CASH_MICRO: u64 = 100 * ONE; // $100.00
pub const STAKE_BPS: u64 = 100; // 1.00% of equity per trade
pub const WINDOW_CAP_BPS: u64 = 500; // 5.00% of equity per 15m window
pub const DAILY_LOSS_LIMIT_BPS: u64 = 500; // 5.00% daily loss limit
pub const CONSEC_LOSS_LIMIT: u32 = 3; // 3 consecutive losses -> cooldown
pub const CONSEC_LOSS_COOLDOWN_SECS: u64 = 1800; // 30 minutes
pub const DRAWDOWN_STOP_BPS: u64 = 1500; // 15.00% peak-to-trough halt

// Early-exit counterfactual targets (micro-dollars above entry price per contract)
pub const EARLY_TP5_MICRO: u64 = 50_000;
pub const EARLY_TP10_MICRO: u64 = 100_000;

// Volatility & feature buffer constants
const VOL_FLOOR_BPS_PER_MIN: f64 = 1.5;
const VOL_SAMPLE_GAP_SECS: u64 = 15;
const VOL_WINDOW_SECS: u64 = 900;
const VOL_MIN_INTERVALS: usize = 5;
const RETRY_COOLDOWN_MS: u64 = 3_000;
const SETTLEMENT_POLL_DELAY_SECS: u64 = 90;
const MAX_SETTLEMENT_ATTEMPTS: u32 = 25;
const UNRESOLVED_TIMEOUT_SECS: u64 = 1800;

static LOG_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StrategyId {
    MomentumCont,
    MeanReversion,
    ProbMispricing,
}

impl StrategyId {
    pub const ALL: [Self; 3] = [
        Self::MomentumCont,
        Self::MeanReversion,
        Self::ProbMispricing,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::MomentumCont => "momentum_cont",
            Self::MeanReversion => "mean_reversion",
            Self::ProbMispricing => "prob_mispricing",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "momentum_cont" => Some(Self::MomentumCont),
            "mean_reversion" => Some(Self::MeanReversion),
            "prob_mispricing" => Some(Self::ProbMispricing),
            _ => None,
        }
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

fn venue_str(v: Venue) -> &'static str {
    match v {
        Venue::Kalshi => "kalshi",
        Venue::Poly => "poly",
    }
}

fn venue_from_str(s: &str) -> Option<Venue> {
    match s {
        "kalshi" => Some(Venue::Kalshi),
        "poly" => Some(Venue::Poly),
        _ => None,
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

/// Standard normal CDF via Abramowitz & Stegun 7.1.26 (max error < 1.5e-7).
pub fn normal_cdf(x: f64) -> f64 {
    if !x.is_finite() {
        return if x.is_sign_positive() { 1.0 } else { 0.0 };
    }
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let z = x.abs() / std::f64::consts::SQRT_2;
    let t = 1.0 / (1.0 + 0.3275911 * z);
    let poly = t
        * (0.254829592
            + t * (-0.284496736 + t * (1.421413741 + t * (-1.453152027 + t * 1.061405429))));
    let erf = 1.0 - poly * (-z * z).exp();
    (0.5 * (1.0 + sign * erf)).clamp(0.0, 1.0)
}

/// Zero-drift log-normal probability that spot finishes above `target_usd` at expiry.
pub fn model_prob_above(
    spot: f64,
    target_usd: f64,
    secs_left: u64,
    sigma_1m_bps: f64,
) -> Option<(f64, f64)> {
    if !spot.is_finite()
        || !target_usd.is_finite()
        || spot <= 0.0
        || target_usd <= 0.0
        || secs_left == 0
        || !sigma_1m_bps.is_finite()
        || sigma_1m_bps <= 0.0
    {
        return None;
    }
    let sigma_1m = sigma_1m_bps.max(VOL_FLOOR_BPS_PER_MIN) / 10_000.0;
    let t_min = secs_left as f64 / 60.0;
    let denom = sigma_1m * t_min.sqrt();
    if denom <= 1e-12 {
        return None;
    }
    let z = (spot / target_usd).ln() / denom;
    let p_yes = normal_cdf(z);
    Some((p_yes, z))
}

#[derive(Clone, Copy, Debug)]
struct TickSample {
    ts_sec: u64,
    price: f64,
    size: f64,
    is_buy: Option<bool>,
}

#[derive(Clone, Copy, Debug)]
struct MinuteBar {
    minute_id: u64,
    close: f64,
    high: f64,
    low: f64,
    pv_sum: f64,
    vol_sum: f64,
}

#[derive(Clone, Debug, Default)]
pub struct FeatureSnapshot {
    pub price: f64,
    pub ts_sec: u64,
    pub ret_10s_bps: Option<f64>,
    pub ret_30s_bps: Option<f64>,
    pub ret_60s_bps: Option<f64>,
    pub sigma_1m_bps: Option<f64>,
    pub vol_accel: Option<f64>,
    pub spot_obi: Option<f64>,
    pub bb_mid: Option<f64>,
    pub bb_z: Option<f64>,
    pub rsi_14: Option<f64>,
    pub vwap_60m: Option<f64>,
    pub vwap_dist_bps: Option<f64>,
    pub high_15m: Option<f64>,
    pub low_15m: Option<f64>,
    pub high_60m: Option<f64>,
    pub low_60m: Option<f64>,
    pub pos_15m: Option<f64>,
    pub pos_60m: Option<f64>,
    pub flow_10s_ratio: Option<f64>,
    pub flow_30s_ratio: Option<f64>,
}

impl FeatureSnapshot {
    pub fn to_json(&self) -> Value {
        json!({
            "price": self.price,
            "ts_sec": self.ts_sec,
            "ret_10s_bps": self.ret_10s_bps,
            "ret_30s_bps": self.ret_30s_bps,
            "ret_60s_bps": self.ret_60s_bps,
            "sigma_1m_bps": self.sigma_1m_bps,
            "vol_accel": self.vol_accel,
            "spot_obi": self.spot_obi,
            "bb_mid": self.bb_mid,
            "bb_z": self.bb_z,
            "rsi_14": self.rsi_14,
            "vwap_60m": self.vwap_60m,
            "vwap_dist_bps": self.vwap_dist_bps,
            "high_15m": self.high_15m,
            "low_15m": self.low_15m,
            "high_60m": self.high_60m,
            "low_60m": self.low_60m,
            "pos_15m": self.pos_15m,
            "pos_60m": self.pos_60m,
            "flow_10s_ratio": self.flow_10s_ratio,
            "flow_30s_ratio": self.flow_30s_ratio,
        })
    }
}

/// Zero-lookahead rolling Coinbase feature tracker for one asset.
#[derive(Default)]
pub struct AssetFeatureTracker {
    ticks: VecDeque<TickSample>,
    vol_samples: VecDeque<(u64, f64)>,
    minute_bars: VecDeque<MinuteBar>,
    last_spot_obi: Option<f64>,
    last_price: Option<f64>,
    last_ts_sec: u64,
}

impl AssetFeatureTracker {
    pub fn record(
        &mut self,
        ts_sec: u64,
        price: f64,
        last_size: Option<f64>,
        trade_side_buy: Option<bool>,
        best_bid_size: Option<f64>,
        best_ask_size: Option<f64>,
    ) {
        if !price.is_finite() || price <= 0.0 || ts_sec < self.last_ts_sec {
            return;
        }
        let size = last_size
            .filter(|s| s.is_finite() && *s > 0.0)
            .unwrap_or(0.0);
        self.last_price = Some(price);
        self.last_ts_sec = ts_sec;

        if let (Some(b), Some(a)) = (best_bid_size, best_ask_size) {
            let denom = b + a;
            if denom > 0.0 && denom.is_finite() {
                self.last_spot_obi = Some(((b - a) / denom).clamp(-1.0, 1.0));
            }
        }

        // Raw tick ring (keep last 180s for 10s/30s/60s momentum, volume accel, flow exhaustion).
        self.ticks.push_back(TickSample {
            ts_sec,
            price,
            size,
            is_buy: trade_side_buy,
        });
        while self
            .ticks
            .front()
            .is_some_and(|t| ts_sec.saturating_sub(t.ts_sec) > 180)
        {
            self.ticks.pop_front();
        }

        // 15s-spaced samples for 15m realized volatility.
        if self
            .vol_samples
            .back()
            .is_none_or(|&(last_ts, _)| ts_sec.saturating_sub(last_ts) >= VOL_SAMPLE_GAP_SECS)
        {
            self.vol_samples.push_back((ts_sec, price));
        }
        while self.vol_samples.len() > 2
            && ts_sec.saturating_sub(self.vol_samples[0].0) > VOL_WINDOW_SECS + 300
        {
            self.vol_samples.pop_front();
        }

        // 1-minute bars (keep 65 minutes for BB(20), RSI(14), 60m VWAP, 15m/60m H/L).
        let minute_id = ts_sec / 60;
        let bar_vol = if size > 0.0 { size } else { 1e-6 };
        if let Some(back) = self.minute_bars.back_mut() {
            if back.minute_id == minute_id {
                back.close = price;
                if price > back.high {
                    back.high = price;
                }
                if price < back.low {
                    back.low = price;
                }
                back.pv_sum += price * bar_vol;
                back.vol_sum += bar_vol;
            } else if minute_id > back.minute_id {
                self.minute_bars.push_back(MinuteBar {
                    minute_id,
                    close: price,
                    high: price,
                    low: price,
                    pv_sum: price * bar_vol,
                    vol_sum: bar_vol,
                });
            }
        } else {
            self.minute_bars.push_back(MinuteBar {
                minute_id,
                close: price,
                high: price,
                low: price,
                pv_sum: price * bar_vol,
                vol_sum: bar_vol,
            });
        }
        while self
            .minute_bars
            .front()
            .is_some_and(|b| minute_id.saturating_sub(b.minute_id) > 65)
        {
            self.minute_bars.pop_front();
        }
    }

    fn price_lookback(&self, ts_sec: u64, lookback_secs: u64) -> Option<f64> {
        let target_ts = ts_sec.checked_sub(lookback_secs)?;
        // Find the latest tick at or before target_ts (within reasonable tolerance).
        let mut best: Option<&TickSample> = None;
        for t in &self.ticks {
            if t.ts_sec <= target_ts {
                best = Some(t);
            } else {
                break;
            }
        }
        best.filter(|t| target_ts.saturating_sub(t.ts_sec) <= lookback_secs)
            .map(|t| t.price)
    }

    fn sigma_1m_bps(&self) -> Option<f64> {
        if self.vol_samples.len() < VOL_MIN_INTERVALS + 1 {
            return None;
        }
        let latest_ts = self.vol_samples.back()?.0;
        let mut sum_var_per_min = 0.0;
        let mut n = 0usize;
        for i in 1..self.vol_samples.len() {
            let (t0, p0) = self.vol_samples[i - 1];
            let (t1, p1) = self.vol_samples[i];
            let dt = t1.saturating_sub(t0);
            if (VOL_SAMPLE_GAP_SECS..=120).contains(&dt)
                && latest_ts.saturating_sub(t1) <= VOL_WINDOW_SECS
                && p0 > 0.0
                && p1 > 0.0
            {
                let r_bps = (p1 / p0).ln() * 10_000.0;
                sum_var_per_min += (r_bps * r_bps) * (60.0 / dt as f64);
                n += 1;
            }
        }
        if n < VOL_MIN_INTERVALS {
            return None;
        }
        Some(
            (sum_var_per_min / n as f64)
                .sqrt()
                .max(VOL_FLOOR_BPS_PER_MIN),
        )
    }

    fn volume_accel(&self, ts_sec: u64) -> Option<f64> {
        let mut vol_10s = 0.0;
        let mut vol_60s = 0.0;
        for t in self.ticks.iter().rev() {
            let age = ts_sec.saturating_sub(t.ts_sec);
            if age > 60 {
                break;
            }
            vol_60s += t.size;
            if age <= 10 {
                vol_10s += t.size;
            }
        }
        let avg_10s = vol_60s / 6.0;
        if avg_10s > 1e-12 {
            Some(vol_10s / avg_10s)
        } else {
            None
        }
    }

    fn flow_ratio(&self, ts_sec: u64, window_secs: u64) -> Option<f64> {
        let mut buy_v = 0.0;
        let mut sell_v = 0.0;
        for t in self.ticks.iter().rev() {
            if ts_sec.saturating_sub(t.ts_sec) > window_secs {
                break;
            }
            let w = if t.size > 0.0 { t.size } else { 1.0 };
            match t.is_buy {
                Some(true) => buy_v += w,
                Some(false) => sell_v += w,
                None => {}
            }
        }
        let tot = buy_v + sell_v;
        if tot > 0.0 {
            Some((buy_v - sell_v) / tot)
        } else {
            None
        }
    }

    fn bollinger_20(&self, current_price: f64) -> Option<(f64, f64)> {
        if self.minute_bars.len() < 20 {
            return None;
        }
        let slice_start = self.minute_bars.len() - 20;
        let mut sum = 0.0;
        for b in self.minute_bars.iter().skip(slice_start) {
            sum += b.close;
        }
        let mean = sum / 20.0;
        let mut var = 0.0;
        for b in self.minute_bars.iter().skip(slice_start) {
            let d = b.close - mean;
            var += d * d;
        }
        let std = (var / 20.0).sqrt();
        if std > 1e-12 {
            Some((mean, (current_price - mean) / std))
        } else {
            None
        }
    }

    fn rsi_14(&self) -> Option<f64> {
        if self.minute_bars.len() < 15 {
            return None;
        }
        let start = self.minute_bars.len() - 15;
        let mut gains = 0.0;
        let mut losses = 0.0;
        for i in (start + 1)..self.minute_bars.len() {
            let diff = self.minute_bars[i].close - self.minute_bars[i - 1].close;
            if diff > 0.0 {
                gains += diff;
            } else if diff < 0.0 {
                losses += -diff;
            }
        }
        let avg_gain = gains / 14.0;
        let avg_loss = losses / 14.0;
        if avg_loss <= 1e-12 {
            return Some(if avg_gain > 0.0 { 100.0 } else { 50.0 });
        }
        let rs = avg_gain / avg_loss;
        Some(100.0 - (100.0 / (1.0 + rs)))
    }

    fn range_and_vwap(
        &self,
        current_price: f64,
        now_min: u64,
    ) -> (
        Option<f64>,
        Option<f64>,
        Option<f64>,
        Option<f64>,
        Option<f64>,
    ) {
        let mut hi_15 = f64::NEG_INFINITY;
        let mut lo_15 = f64::INFINITY;
        let mut n15 = 0usize;
        let mut hi_60 = f64::NEG_INFINITY;
        let mut lo_60 = f64::INFINITY;
        let mut n60 = 0usize;
        let mut pv_60 = 0.0;
        let mut v_60 = 0.0;

        for b in &self.minute_bars {
            let age_min = now_min.saturating_sub(b.minute_id);
            if age_min <= 60 {
                if b.high > hi_60 {
                    hi_60 = b.high;
                }
                if b.low < lo_60 {
                    lo_60 = b.low;
                }
                pv_60 += b.pv_sum;
                v_60 += b.vol_sum;
                n60 += 1;
            }
            if age_min <= 15 {
                if b.high > hi_15 {
                    hi_15 = b.high;
                }
                if b.low < lo_15 {
                    lo_15 = b.low;
                }
                n15 += 1;
            }
        }
        let vwap = (n60 >= 5 && v_60 > 0.0).then_some(pv_60 / v_60);
        let h15 = (n15 >= 5 && hi_15.is_finite()).then_some(hi_15.max(current_price));
        let l15 = (n15 >= 5 && lo_15.is_finite()).then_some(lo_15.min(current_price));
        let h60 = (n60 >= 15 && hi_60.is_finite()).then_some(hi_60.max(current_price));
        let l60 = (n60 >= 15 && lo_60.is_finite()).then_some(lo_60.min(current_price));
        (vwap, h15, l15, h60, l60)
    }

    pub fn snapshot(&self, now_sec: u64) -> Option<FeatureSnapshot> {
        let price = self.last_price?;
        if now_sec.saturating_sub(self.last_ts_sec) > 30 {
            return None;
        }
        let ts = self.last_ts_sec;
        let ret = |secs| {
            self.price_lookback(ts, secs)
                .map(|p0| (price - p0) / p0 * 10_000.0)
        };
        let (bb_mid, bb_z) = match self.bollinger_20(price) {
            Some((m, z)) => (Some(m), Some(z)),
            None => (None, None),
        };
        let (vwap_60m, high_15m, low_15m, high_60m, low_60m) = self.range_and_vwap(price, ts / 60);
        let vwap_dist_bps = vwap_60m.map(|v| (price - v) / v * 10_000.0);
        let pos_15m = match (high_15m, low_15m) {
            (Some(h), Some(l)) if h > l => Some(((price - l) / (h - l)).clamp(0.0, 1.0)),
            _ => None,
        };
        let pos_60m = match (high_60m, low_60m) {
            (Some(h), Some(l)) if h > l => Some(((price - l) / (h - l)).clamp(0.0, 1.0)),
            _ => None,
        };

        Some(FeatureSnapshot {
            price,
            ts_sec: ts,
            ret_10s_bps: ret(10),
            ret_30s_bps: ret(30),
            ret_60s_bps: ret(60),
            sigma_1m_bps: self.sigma_1m_bps(),
            vol_accel: self.volume_accel(ts),
            spot_obi: self.last_spot_obi,
            bb_mid,
            bb_z,
            rsi_14: self.rsi_14(),
            vwap_60m,
            vwap_dist_bps,
            high_15m,
            low_15m,
            high_60m,
            low_60m,
            pos_15m,
            pos_60m,
            flow_10s_ratio: self.flow_ratio(ts, 10),
            flow_30s_ratio: self.flow_ratio(ts, 30),
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SideQuote {
    pub bid: u64,
    pub ask: u64,
    pub bid_size: u64,
    pub ask_size: u64,
    pub spread: u64,
}

pub fn side_quote(book: &Book, buy_yes: bool) -> Option<SideQuote> {
    let (ask_lv, opp_lv) = if buy_yes {
        (book.yes.first()?, book.no.first()?)
    } else {
        (book.no.first()?, book.yes.first()?)
    };
    let bid = ONE.checked_sub(opp_lv.price)?;
    let ask = ask_lv.price;
    if bid == 0 || ask == 0 || ask >= ONE || ask < bid {
        return None;
    }
    Some(SideQuote {
        bid,
        ask,
        bid_size: opp_lv.qty,
        ask_size: ask_lv.qty,
        spread: ask - bid,
    })
}

/// Top-3 prediction-market order-book imbalance for YES side in [-1, +1].
pub fn book_yes_obi(book: &Book) -> Option<f64> {
    let yes_ask_depth: u64 = book.yes.iter().take(3).map(|l| l.qty).sum();
    let yes_bid_depth: u64 = book.no.iter().take(3).map(|l| l.qty).sum();
    let tot = yes_ask_depth + yes_bid_depth;
    if tot == 0 {
        return None;
    }
    Some((yes_bid_depth as f64 - yes_ask_depth as f64) / tot as f64)
}

#[derive(Clone, Debug)]
pub struct SignalDecision {
    pub strategy: StrategyId,
    pub buy_yes: bool,
    pub signal_ask: u64,
    pub signal_bid: u64,
    pub signal_spread: u64,
    pub displayed_ask_size: u64,
    pub model_prob: Option<f64>,
    pub model_z: Option<f64>,
    pub ev_micro: Option<i64>,
    pub book_obi: Option<f64>,
}

/// Evaluate Strategy A: Momentum Continuation.
pub fn evaluate_momentum(
    market: &Market,
    book: &Book,
    feat: &FeatureSnapshot,
    now_sec: u64,
) -> Option<SignalDecision> {
    let start = market.window_start.saturating_add(MOM_START_OFFSET_SECS);
    let end = market.window_end.saturating_sub(MOM_END_BEFORE_CLOSE_SECS);
    if now_sec < start || now_sec > end {
        return None;
    }
    let r10 = feat.ret_10s_bps?;
    let r30 = feat.ret_30s_bps?;
    let r60 = feat.ret_60s_bps?;
    let sigma = feat.sigma_1m_bps?;
    let accel = feat.vol_accel?;
    if accel < MOM_MIN_VOL_ACCEL {
        return None;
    }

    let thresh_30 = 1.25 * sigma * 0.5_f64.sqrt();
    let thresh_60 = 1.50 * sigma;
    let book_obi = book_yes_obi(book);
    let obi = feat.spot_obi.or(book_obi)?;

    let buy_yes = if r10 > 0.0 && r30 >= thresh_30 && r60 >= thresh_60 && obi >= MOM_MIN_OBI {
        true
    } else if r10 < 0.0 && r30 <= -thresh_30 && r60 <= -thresh_60 && obi <= -MOM_MIN_OBI {
        false
    } else {
        return None;
    };

    let q = side_quote(book, buy_yes)?;
    if q.spread > MAX_SPREAD_MICRO || q.ask < MOM_MIN_ASK_MICRO || q.ask > MOM_MAX_ASK_MICRO {
        return None;
    }

    Some(SignalDecision {
        strategy: StrategyId::MomentumCont,
        buy_yes,
        signal_ask: q.ask,
        signal_bid: q.bid,
        signal_spread: q.spread,
        displayed_ask_size: q.ask_size,
        model_prob: None,
        model_z: None,
        ev_micro: None,
        book_obi,
    })
}

/// Evaluate Strategy B: Mean Reversion.
pub fn evaluate_mean_reversion(
    market: &Market,
    book: &Book,
    feat: &FeatureSnapshot,
    now_sec: u64,
) -> Option<SignalDecision> {
    let start = market.window_start.saturating_add(MR_START_OFFSET_SECS);
    let end = market.window_end.saturating_sub(MR_END_BEFORE_CLOSE_SECS);
    if now_sec < start || now_sec > end {
        return None;
    }
    let bb_z = feat.bb_z?;
    let rsi = feat.rsi_14?;
    let vwap_dist = feat.vwap_dist_bps?;
    let sigma = feat.sigma_1m_bps?;
    let r10 = feat.ret_10s_bps?;

    let near_high = feat.pos_15m.is_some_and(|p| p >= MR_SR_EXTREME)
        || feat.pos_60m.is_some_and(|p| p >= MR_SR_EXTREME);
    let near_low = feat.pos_15m.is_some_and(|p| p <= 1.0 - MR_SR_EXTREME)
        || feat.pos_60m.is_some_and(|p| p <= 1.0 - MR_SR_EXTREME);

    let buy_exhaustion = match (feat.flow_10s_ratio, feat.flow_30s_ratio) {
        (Some(f10), Some(f30)) => f10 < f30 || r10 <= 0.0,
        _ => r10 <= 0.0,
    };
    let sell_exhaustion = match (feat.flow_10s_ratio, feat.flow_30s_ratio) {
        (Some(f10), Some(f30)) => f10 > f30 || r10 >= 0.0,
        _ => r10 >= 0.0,
    };

    let buy_yes = if bb_z >= MR_BB_Z_THRESH
        && rsi >= MR_RSI_HIGH
        && vwap_dist >= sigma
        && near_high
        && buy_exhaustion
    {
        false // Overbought -> fade by buying NO
    } else if bb_z <= -MR_BB_Z_THRESH
        && rsi <= MR_RSI_LOW
        && vwap_dist <= -sigma
        && near_low
        && sell_exhaustion
    {
        true // Oversold -> fade by buying YES
    } else {
        return None;
    };

    let q = side_quote(book, buy_yes)?;
    if q.spread > MAX_SPREAD_MICRO || q.ask < MR_MIN_ASK_MICRO || q.ask > MR_MAX_ASK_MICRO {
        return None;
    }

    Some(SignalDecision {
        strategy: StrategyId::MeanReversion,
        buy_yes,
        signal_ask: q.ask,
        signal_bid: q.bid,
        signal_spread: q.spread,
        displayed_ask_size: q.ask_size,
        model_prob: None,
        model_z: None,
        ev_micro: None,
        book_obi: book_yes_obi(book),
    })
}

/// Evaluate Strategy C: Probability Mispricing (with exact fee + slippage EV check).
pub fn evaluate_prob_mispricing(
    market: &Market,
    book: &Book,
    feat: &FeatureSnapshot,
    now_sec: u64,
) -> Option<SignalDecision> {
    let start = market.window_start.saturating_add(PM_START_OFFSET_SECS);
    let end = market.window_end.saturating_sub(PM_END_BEFORE_CLOSE_SECS);
    if now_sec < start || now_sec > end {
        return None;
    }
    let target_raw = market.target?;
    let target_usd = target_raw as f64 / TARGET_SCALE as f64;
    let secs_left = market.window_end.checked_sub(now_sec)?;
    let sigma = feat.sigma_1m_bps?;
    let (p_yes, z) = model_prob_above(feat.price, target_usd, secs_left, sigma)?;
    let slip = execution::slip();

    let mut best: Option<SignalDecision> = None;
    for (buy_yes, p_side) in [(true, p_yes), (false, 1.0 - p_yes)] {
        let Some(q) = side_quote(book, buy_yes) else {
            continue;
        };
        if q.spread > MAX_SPREAD_MICRO || q.ask < PM_MIN_ASK_MICRO || q.ask > PM_MAX_ASK_MICRO {
            continue;
        }
        let stressed_ask = q.ask.saturating_add(slip);
        if stressed_ask >= ONE {
            continue;
        }
        let single_lv = [markets::Level {
            price: stressed_ask,
            qty: 1,
        }];
        let Some((cost, fee)) =
            markets::single_leg_capped(&single_lv, 1, market.venue, 1000, stressed_ask)
        else {
            continue;
        };
        let total_cost = cost.saturating_add(fee);
        let fair_micro = (p_side * ONE as f64).round() as i64;
        let ev_micro = fair_micro - total_cost as i64;
        if ev_micro >= PM_MIN_EV_MICRO {
            if best
                .as_ref()
                .is_none_or(|b| ev_micro > b.ev_micro.unwrap_or(i64::MIN))
            {
                best = Some(SignalDecision {
                    strategy: StrategyId::ProbMispricing,
                    buy_yes,
                    signal_ask: q.ask,
                    signal_bid: q.bid,
                    signal_spread: q.spread,
                    displayed_ask_size: q.ask_size,
                    model_prob: Some(p_side),
                    model_z: Some(z),
                    ev_micro: Some(ev_micro),
                    book_obi: book_yes_obi(book),
                });
            }
        }
    }
    best
}

/// Official binary settlement net P&L in micro-dollars.
pub fn settlement_pnl_micro(
    buy_yes: bool,
    outcome_yes: bool,
    qty: u64,
    fill_cost: u64,
    fee: u64,
) -> i64 {
    let won = buy_yes == outcome_yes;
    let payout: i64 = if won { (qty * ONE) as i64 } else { 0 };
    payout - fill_cost as i64 - fee as i64
}

/// Per-strategy Sized ledger with 1% stake, 5% window cap, 5% daily loss limit,
/// 3-consecutive-loss 30m cooldown, and 15% drawdown stop.
#[derive(Clone, Debug)]
pub struct SizedLedger {
    pub cash_micro: u64,
    pub open_cost_micro: u64,
    pub peak_equity_micro: u64,
    pub halted: bool,
    pub halt_reason: Option<String>,
    pub window_risk_micro: HashMap<u64, u64>,
    pub current_day: String,
    pub day_start_equity_micro: u64,
    pub daily_realized_pnl_micro: i64,
    pub consec_losses: u32,
    pub cooldown_until_sec: u64,
}

impl Default for SizedLedger {
    fn default() -> Self {
        Self {
            cash_micro: SIZED_START_CASH_MICRO,
            open_cost_micro: 0,
            peak_equity_micro: SIZED_START_CASH_MICRO,
            halted: false,
            halt_reason: None,
            window_risk_micro: HashMap::new(),
            current_day: String::new(),
            day_start_equity_micro: SIZED_START_CASH_MICRO,
            daily_realized_pnl_micro: 0,
            consec_losses: 0,
            cooldown_until_sec: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SizingDecision {
    Allow { qty: u64, budget_micro: u64 },
    Skip(&'static str),
}

impl SizedLedger {
    pub fn equity_micro(&self) -> u64 {
        self.cash_micro.saturating_add(self.open_cost_micro)
    }

    fn maybe_roll_day(&mut self, day: &str) {
        if self.current_day != day {
            self.current_day = day.to_string();
            self.day_start_equity_micro = self.equity_micro();
            self.daily_realized_pnl_micro = 0;
        }
    }

    pub fn update_drawdown_check(&mut self) -> bool {
        let eq = self.equity_micro();
        if eq > self.peak_equity_micro {
            self.peak_equity_micro = eq;
        }
        if !self.halted && self.peak_equity_micro > 0 {
            let drop_bps = ((self.peak_equity_micro.saturating_sub(eq)) as u128 * 10_000)
                / (self.peak_equity_micro as u128);
            if drop_bps >= DRAWDOWN_STOP_BPS as u128 {
                self.halted = true;
                self.halt_reason = Some(format!(
                    "DRAWDOWN_STOP: equity {} dropped {:.2}% from peak {}",
                    eq,
                    drop_bps as f64 / 100.0,
                    self.peak_equity_micro
                ));
                return true;
            }
        }
        false
    }

    /// Returns a risk-guard skip reason if this Sized ledger cannot open new trades right now.
    pub fn active_block_reason(&mut self, window_start: u64, now_sec: u64) -> Option<&'static str> {
        let day = day_utc_from_secs(now_sec);
        self.maybe_roll_day(&day);

        if self.halted {
            return Some("DRAWDOWN_HALTED");
        }
        if now_sec < self.cooldown_until_sec {
            return Some("CONSEC_LOSS_COOLDOWN");
        }
        let daily_limit = ((self.day_start_equity_micro as u128) * (DAILY_LOSS_LIMIT_BPS as u128)
            / 10_000) as i64;
        if daily_limit > 0 && self.daily_realized_pnl_micro <= -daily_limit {
            return Some("DAILY_LOSS_LIMIT");
        }
        let eq = self.equity_micro();
        let window_cap = ((eq as u128) * (WINDOW_CAP_BPS as u128) / 10_000) as u64;
        let used_in_window = self
            .window_risk_micro
            .get(&window_start)
            .copied()
            .unwrap_or(0);
        if window_cap.saturating_sub(used_in_window) == 0 {
            return Some("WINDOW_RISK_CAP");
        }
        None
    }

    pub fn size_order(
        &mut self,
        window_start: u64,
        now_sec: u64,
        venue: Venue,
        est_unit_price: u64,
        displayed_size: u64,
    ) -> SizingDecision {
        if let Some(reason) = self.active_block_reason(window_start, now_sec) {
            return SizingDecision::Skip(reason);
        }

        let eq = self.equity_micro();
        let stake_target = ((eq as u128) * (STAKE_BPS as u128) / 10_000) as u64;
        let window_cap = ((eq as u128) * (WINDOW_CAP_BPS as u128) / 10_000) as u64;
        let used_in_window = self
            .window_risk_micro
            .get(&window_start)
            .copied()
            .unwrap_or(0);
        let rem_window = window_cap.saturating_sub(used_in_window);

        let budget = stake_target.min(rem_window).min(self.cash_micro);
        if budget == 0 {
            return SizingDecision::Skip("INSUFFICIENT_CASH");
        }
        if displayed_size == 0 || est_unit_price == 0 || est_unit_price >= ONE {
            return SizingDecision::Skip("NO_DISPLAYED_SIZE");
        }

        let single_lv = [markets::Level {
            price: est_unit_price,
            qty: displayed_size,
        }];
        let mut best_qty = 0u64;
        let max_try = (budget / est_unit_price).min(displayed_size);
        for q in 1..=max_try {
            if let Some((cost, fee)) =
                markets::single_leg_capped(&single_lv, q, venue, 1000, est_unit_price)
            {
                if cost.saturating_add(fee) <= budget {
                    best_qty = q;
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        if best_qty == 0 {
            return SizingDecision::Skip("STAKE_BELOW_1_CONTRACT");
        }
        SizingDecision::Allow {
            qty: best_qty,
            budget_micro: budget,
        }
    }

    pub fn record_fill(&mut self, window_start: u64, total_cost_micro: u64) {
        self.cash_micro = self.cash_micro.saturating_sub(total_cost_micro);
        self.open_cost_micro = self.open_cost_micro.saturating_add(total_cost_micro);
        *self.window_risk_micro.entry(window_start).or_insert(0) += total_cost_micro;
    }

    pub fn record_settlement(
        &mut self,
        now_sec: u64,
        total_cost_micro: u64,
        payout_micro: u64,
        won: bool,
    ) -> bool {
        let day = day_utc_from_secs(now_sec);
        self.maybe_roll_day(&day);
        self.open_cost_micro = self.open_cost_micro.saturating_sub(total_cost_micro);
        self.cash_micro = self.cash_micro.saturating_add(payout_micro);
        let pnl = payout_micro as i64 - total_cost_micro as i64;
        self.daily_realized_pnl_micro += pnl;
        if won {
            self.consec_losses = 0;
        } else {
            self.consec_losses += 1;
            if self.consec_losses >= CONSEC_LOSS_LIMIT {
                self.cooldown_until_sec = now_sec.saturating_add(CONSEC_LOSS_COOLDOWN_SECS);
                self.consec_losses = 0;
            }
        }
        self.update_drawdown_check()
    }
}

#[derive(Clone, Debug)]
struct OpenFill {
    market: Market,
    strategy: StrategyId,
    ledger: LedgerKind,
    buy_yes: bool,
    qty: u64,
    fill_cost: u64,
    fee: u64,
    unit_fill_price: u64,
    model_prob: Option<f64>,
    model_z: Option<f64>,
    ev_micro: Option<i64>,
    max_bid_micro: u64,
    tp5_hit_ts_ms: Option<u64>,
    tp10_hit_ts_ms: Option<u64>,
    settlement_attempts: u32,
}

#[derive(Clone, Debug)]
struct TrackedMarket {
    market: Market,
    in_flight: HashSet<StrategyId>,
    last_attempt_ms: HashMap<StrategyId, u64>,
    sized_skip_logged: HashSet<(StrategyId, &'static str)>,
}

impl TrackedMarket {
    fn new(market: Market) -> Self {
        Self {
            market,
            in_flight: HashSet::new(),
            last_attempt_ms: HashMap::new(),
            sized_skip_logged: HashSet::new(),
        }
    }
}

struct SharedState {
    features: HashMap<Asset, AssetFeatureTracker>,
    markets: HashMap<(Venue, String), TrackedMarket>,
    filled_keys: HashSet<(Venue, String, StrategyId, LedgerKind)>,
    open_fills: HashMap<(Venue, String, StrategyId, LedgerKind), OpenFill>,
    sized: HashMap<StrategyId, SizedLedger>,
}

impl Default for SharedState {
    fn default() -> Self {
        let mut sized = HashMap::new();
        for s in StrategyId::ALL {
            sized.insert(s, SizedLedger::default());
        }
        let mut features = HashMap::new();
        for a in ASSETS {
            features.insert(a, AssetFeatureTracker::default());
        }
        Self {
            features,
            markets: HashMap::new(),
            filled_keys: HashSet::new(),
            open_fills: HashMap::new(),
            sized,
        }
    }
}

impl SharedState {
    fn load_from_log(&mut self, path: &str) {
        let Ok(file) = File::open(path) else {
            return;
        };
        let reader = BufReader::new(file);
        for line in reader.lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let kind = v.get("kind").and_then(Value::as_str).unwrap_or("");
            match kind {
                "fill" => {
                    let Some(venue) = v
                        .get("venue")
                        .and_then(Value::as_str)
                        .and_then(venue_from_str)
                    else {
                        continue;
                    };
                    let Some(market_id) = v.get("market_id").and_then(Value::as_str) else {
                        continue;
                    };
                    let Some(asset) = v
                        .get("asset")
                        .and_then(Value::as_str)
                        .and_then(Asset::from_name)
                    else {
                        continue;
                    };
                    let Some(strategy) = v
                        .get("strategy")
                        .and_then(Value::as_str)
                        .and_then(StrategyId::from_str)
                    else {
                        continue;
                    };
                    let Some(ledger) = v
                        .get("ledger")
                        .and_then(Value::as_str)
                        .and_then(LedgerKind::from_str)
                    else {
                        continue;
                    };
                    let Some(window_start) = v.get("window_start").and_then(Value::as_u64) else {
                        continue;
                    };
                    let Some(window_end) = v.get("window_end").and_then(Value::as_u64) else {
                        continue;
                    };
                    let Some(buy_yes) = v.get("buy_yes").and_then(Value::as_bool) else {
                        continue;
                    };
                    let Some(qty) = v.get("qty").and_then(Value::as_u64) else {
                        continue;
                    };
                    let Some(fill_cost) = v.get("fill_cost_micro").and_then(Value::as_u64) else {
                        continue;
                    };
                    let Some(fee) = v.get("fee_micro").and_then(Value::as_u64) else {
                        continue;
                    };
                    let unit_fill_price = v
                        .get("fill_price_micro")
                        .and_then(Value::as_u64)
                        .unwrap_or_else(|| if qty > 0 { fill_cost / qty } else { 0 });

                    let key = (venue, market_id.to_string(), strategy, ledger);
                    self.filled_keys.insert(key.clone());
                    if ledger == LedgerKind::Sized {
                        if let Some(sl) = self.sized.get_mut(&strategy) {
                            sl.record_fill(window_start, fill_cost.saturating_add(fee));
                        }
                    }
                    let mkt = Market {
                        venue,
                        asset,
                        id: market_id.to_string(),
                        title: format!("{} 15m", asset.name()),
                        rules: String::new(),
                        close: utc_format(window_end),
                        window_start,
                        window_end,
                        target: v.get("target_raw").and_then(Value::as_u64),
                    };
                    self.open_fills.insert(
                        key,
                        OpenFill {
                            market: mkt,
                            strategy,
                            ledger,
                            buy_yes,
                            qty,
                            fill_cost,
                            fee,
                            unit_fill_price,
                            model_prob: v.get("model_prob").and_then(Value::as_f64),
                            model_z: v.get("model_z").and_then(Value::as_f64),
                            ev_micro: v.get("ev_micro").and_then(Value::as_i64),
                            max_bid_micro: 0,
                            tp5_hit_ts_ms: None,
                            tp10_hit_ts_ms: None,
                            settlement_attempts: 0,
                        },
                    );
                }
                "settlement" => {
                    let Some(venue) = v
                        .get("venue")
                        .and_then(Value::as_str)
                        .and_then(venue_from_str)
                    else {
                        continue;
                    };
                    let Some(market_id) = v.get("market_id").and_then(Value::as_str) else {
                        continue;
                    };
                    let Some(strategy) = v
                        .get("strategy")
                        .and_then(Value::as_str)
                        .and_then(StrategyId::from_str)
                    else {
                        continue;
                    };
                    let Some(ledger) = v
                        .get("ledger")
                        .and_then(Value::as_str)
                        .and_then(LedgerKind::from_str)
                    else {
                        continue;
                    };
                    let ts_sec = v.get("ts_ms").and_then(Value::as_u64).unwrap_or(0) / 1000;
                    let key = (venue, market_id.to_string(), strategy, ledger);
                    if let Some(fill) = self.open_fills.remove(&key) {
                        if ledger == LedgerKind::Sized {
                            let resolved =
                                v.get("status").and_then(Value::as_str) == Some("RESOLVED");
                            let won = v.get("won").and_then(Value::as_bool).unwrap_or(false);
                            let total_cost = fill.fill_cost.saturating_add(fill.fee);
                            let payout = if resolved && won { fill.qty * ONE } else { 0 };
                            if let Some(sl) = self.sized.get_mut(&strategy) {
                                if resolved {
                                    sl.record_settlement(ts_sec, total_cost, payout, won);
                                } else {
                                    // Unresolved timeout: release open cost without counting as win/loss.
                                    sl.open_cost_micro =
                                        sl.open_cost_micro.saturating_sub(total_cost);
                                    sl.cash_micro = sl.cash_micro.saturating_add(total_cost);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

pub struct DirectionalShadow {
    api: Api,
    ws: Arc<WsHub>,
    state: Arc<Mutex<SharedState>>,
    log_path: String,
}

impl DirectionalShadow {
    pub fn start(api: Api, ws: Arc<WsHub>) -> Arc<Self> {
        let mut st = SharedState::default();
        st.load_from_log(FILE);

        let shadow = Arc::new(Self {
            api,
            ws: ws.clone(),
            state: Arc::new(Mutex::new(st)),
            log_path: FILE.to_string(),
        });

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let spot_rx = ws.subscribe_spot_updates();
            let s_spot = Arc::clone(&shadow);
            handle.spawn(async move {
                s_spot.run_spot_loop(spot_rx).await;
            });

            let book_rx = ws.subscribe_book_updates();
            let s_book = Arc::clone(&shadow);
            handle.spawn(async move {
                s_book.run_book_loop(book_rx).await;
            });

            let s_cat = Arc::clone(&shadow);
            handle.spawn(async move {
                s_cat.run_catalog_loop().await;
            });

            let s_settle = Arc::clone(&shadow);
            handle.spawn(async move {
                s_settle.run_settlement_loop().await;
            });
        }

        shadow
    }

    async fn run_spot_loop(self: Arc<Self>, mut rx: broadcast::Receiver<WsSpotUpdate>) {
        loop {
            match rx.recv().await {
                Ok(tick) => {
                    if !ASSETS.contains(&tick.asset) {
                        continue;
                    }
                    let ts_sec = tick.ts_ms / 1000;
                    let mut g = self.state.lock().unwrap();
                    if let Some(tracker) = g.features.get_mut(&tick.asset) {
                        tracker.record(
                            ts_sec,
                            tick.price,
                            tick.last_size,
                            tick.trade_side_buy,
                            tick.best_bid_size,
                            tick.best_ask_size,
                        );
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    }

    async fn run_catalog_loop(self: Arc<Self>) {
        let mut timer = tokio::time::interval(Duration::from_secs(15));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            let (k_res, p_res) = tokio::join!(
                self.api.kalshi_15m_catalog(&ASSETS),
                self.api.poly_15m_catalog(&ASSETS)
            );
            let mut discovered = Vec::new();
            if let Ok(v) = k_res {
                discovered.extend(v);
            }
            if let Ok(v) = p_res {
                discovered.extend(v);
            }
            let cur = now();
            let active_subs: Vec<(Venue, String)> = {
                let mut g = self.state.lock().unwrap();
                // Prune expired markets no longer active.
                g.markets
                    .retain(|_, tm| tm.market.window_end.saturating_add(60) > cur);
                for m in discovered {
                    let key = (m.venue, m.id.clone());
                    if let Some(existing) = g.markets.get_mut(&key) {
                        if existing.market.target.is_none() && m.target.is_some() {
                            existing.market.target = m.target;
                        }
                    } else {
                        g.markets.insert(key, TrackedMarket::new(m));
                    }
                }
                // Refresh every active tracked market on each 15s tick so ws.rs poly_wanted
                // (240s TTL) never unsubscribes 15m markets mid-window.
                g.markets.keys().cloned().collect()
            };
            for (venue, id) in active_subs {
                let _ = self.ws.get_book(venue, &id);
            }
        }
    }

    async fn run_book_loop(self: Arc<Self>, mut rx: broadcast::Receiver<WsBookUpdate>) {
        loop {
            match rx.recv().await {
                Ok(upd) => self.on_book_update(upd),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    }

    fn on_book_update(self: &Arc<Self>, upd: WsBookUpdate) {
        let cur_ms = upd.ts_ms;
        let cur_sec = cur_ms / 1000;
        let mut to_spawn: Vec<(Market, SignalDecision, FeatureSnapshot)> = Vec::new();
        let mut pre_skip_logs: Vec<Value> = Vec::new();

        {
            let mut g = self.state.lock().unwrap();

            // 1. Update live early-exit counterfactuals on open fills for this market.
            for ((v, mid, _, _), fill) in g.open_fills.iter_mut() {
                if *v == upd.venue && *mid == upd.market_id {
                    if let Some(q) = side_quote(&upd.book, fill.buy_yes) {
                        if q.bid > fill.max_bid_micro {
                            fill.max_bid_micro = q.bid;
                        }
                        if fill.tp5_hit_ts_ms.is_none()
                            && q.bid >= fill.unit_fill_price.saturating_add(EARLY_TP5_MICRO)
                        {
                            fill.tp5_hit_ts_ms = Some(cur_ms);
                        }
                        if fill.tp10_hit_ts_ms.is_none()
                            && q.bid >= fill.unit_fill_price.saturating_add(EARLY_TP10_MICRO)
                        {
                            fill.tp10_hit_ts_ms = Some(cur_ms);
                        }
                    }
                }
            }

            // 2. Evaluate all 3 directional strategies if this is a tracked 15m market.
            let mkey = (upd.venue, upd.market_id.clone());
            let Some(market) = g.markets.get(&mkey).map(|tm| tm.market.clone()) else {
                return;
            };
            let Some(feat) = g
                .features
                .get(&market.asset)
                .and_then(|f| f.snapshot(cur_sec))
            else {
                return;
            };

            let evals = [
                evaluate_momentum(&market, &upd.book, &feat, cur_sec),
                evaluate_mean_reversion(&market, &upd.book, &feat, cur_sec),
                evaluate_prob_mispricing(&market, &upd.book, &feat, cur_sec),
            ];

            for sig in evals.into_iter().flatten() {
                let s = sig.strategy;
                let flat_filled =
                    g.filled_keys
                        .contains(&(market.venue, market.id.clone(), s, LedgerKind::Flat));
                let sized_filled = g.filled_keys.contains(&(
                    market.venue,
                    market.id.clone(),
                    s,
                    LedgerKind::Sized,
                ));
                if flat_filled && sized_filled {
                    continue;
                }
                // If Flat is already filled and Sized is blocked by a risk guard (cooldown,
                // daily loss limit, window cap, or drawdown halt), skip without hitting REST.
                if flat_filled && !sized_filled {
                    let block_info = g.sized.get_mut(&s).and_then(|sl| {
                        sl.active_block_reason(market.window_start, cur_sec)
                            .map(|reason| (reason, sl.cash_micro, sl.equity_micro()))
                    });
                    if let Some((reason, cash_micro, equity_micro)) = block_info {
                        let should_log = g
                            .markets
                            .get_mut(&mkey)
                            .is_some_and(|tm| tm.sized_skip_logged.insert((s, reason)));
                        if should_log {
                            pre_skip_logs.push(json!({
                                "kind": "skip",
                                "ts_ms": cur_ms,
                                "day_utc": day_utc_from_secs(cur_sec),
                                "venue": venue_str(market.venue),
                                "asset": market.asset.name(),
                                "market_id": market.id,
                                "window_start": market.window_start,
                                "window_end": market.window_end,
                                "strategy": s.as_str(),
                                "ledger": LedgerKind::Sized.as_str(),
                                "buy_yes": sig.buy_yes,
                                "reason": reason,
                                "signal_ask_micro": sig.signal_ask,
                                "limit_cap_micro": sig.signal_ask.saturating_add(LIMIT_PAD_MICRO).min(ONE - 1),
                                "cash_micro": cash_micro,
                                "equity_micro": equity_micro,
                                "model_prob": sig.model_prob,
                                "ev_micro": sig.ev_micro,
                                "git_commit": telemetry::GIT_COMMIT,
                            }));
                        }
                        continue;
                    }
                }
                let Some(tm) = g.markets.get_mut(&mkey) else {
                    continue;
                };
                if tm.in_flight.contains(&s) {
                    continue;
                }
                if tm
                    .last_attempt_ms
                    .get(&s)
                    .is_some_and(|&last| cur_ms.saturating_sub(last) < RETRY_COOLDOWN_MS)
                {
                    continue;
                }
                tm.in_flight.insert(s);
                tm.last_attempt_ms.insert(s, cur_ms);
                to_spawn.push((market.clone(), sig, feat.clone()));
            }
        }

        for rec in pre_skip_logs {
            append_log_to(&self.log_path, &rec);
        }

        for (market, sig, feat) in to_spawn {
            let shadow = Arc::clone(self);
            tokio::spawn(async move {
                shadow.execute_signal(market, sig, feat, cur_ms).await;
            });
        }
    }

    async fn execute_signal(
        self: Arc<Self>,
        market: Market,
        sig: SignalDecision,
        feat: FeatureSnapshot,
        signal_ts_ms: u64,
    ) {
        let strategy = sig.strategy;
        let delay = execution::delay();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let fresh_res = self.api.book_rest(&market).await;
        let exec_ts_ms = now_ms();
        let exec_sec = exec_ts_ms / 1000;
        let limit_cap = sig.signal_ask.saturating_add(LIMIT_PAD_MICRO).min(ONE - 1);

        let mut logs: Vec<Value> = Vec::new();
        {
            let mut g = self.state.lock().unwrap();
            if let Some(tm) = g.markets.get_mut(&(market.venue, market.id.clone())) {
                tm.in_flight.remove(&strategy);
            }

            let Ok(fresh_book) = fresh_res else {
                logs.push(json!({
                    "kind": "skip",
                    "ts_ms": exec_ts_ms,
                    "day_utc": day_utc_from_secs(exec_sec),
                    "venue": venue_str(market.venue),
                    "asset": market.asset.name(),
                    "market_id": market.id,
                    "window_start": market.window_start,
                    "window_end": market.window_end,
                    "strategy": strategy.as_str(),
                    "buy_yes": sig.buy_yes,
                    "reason": "REST_BOOK_ERROR",
                    "signal_ask_micro": sig.signal_ask,
                    "limit_cap_micro": limit_cap,
                    "features": feat.to_json(),
                    "git_commit": telemetry::GIT_COMMIT,
                }));
                drop(g);
                for rec in logs {
                    append_log_to(&self.log_path, &rec);
                }
                return;
            };

            let stressed = execution::stressed(&fresh_book);
            let levels = execution::side(&stressed, sig.buy_yes);
            let fresh_top = levels.first().copied();

            for ledger in [LedgerKind::Flat, LedgerKind::Sized] {
                let fkey = (market.venue, market.id.clone(), strategy, ledger);
                if g.filled_keys.contains(&fkey) {
                    continue;
                }

                let desired_qty = match ledger {
                    LedgerKind::Flat => FLAT_QTY,
                    LedgerKind::Sized => {
                        let est_price = fresh_top.map(|l| l.price).unwrap_or(limit_cap);
                        let disp_sz = fresh_top.map(|l| l.qty).unwrap_or(0);
                        let (decision, cash_micro, equity_micro) = {
                            let sl = g.sized.get_mut(&strategy).unwrap();
                            let d = sl.size_order(
                                market.window_start,
                                exec_sec,
                                market.venue,
                                est_price,
                                disp_sz,
                            );
                            (d, sl.cash_micro, sl.equity_micro())
                        };
                        match decision {
                            SizingDecision::Allow { qty, .. } => qty,
                            SizingDecision::Skip(reason) => {
                                let should_log = g
                                    .markets
                                    .get_mut(&(market.venue, market.id.clone()))
                                    .map_or(true, |tm| {
                                        tm.sized_skip_logged.insert((strategy, reason))
                                    });
                                if should_log {
                                    logs.push(json!({
                                        "kind": "skip",
                                        "ts_ms": exec_ts_ms,
                                        "day_utc": day_utc_from_secs(exec_sec),
                                        "venue": venue_str(market.venue),
                                        "asset": market.asset.name(),
                                        "market_id": market.id,
                                        "window_start": market.window_start,
                                        "window_end": market.window_end,
                                        "strategy": strategy.as_str(),
                                        "ledger": ledger.as_str(),
                                        "buy_yes": sig.buy_yes,
                                        "reason": reason,
                                        "signal_ask_micro": sig.signal_ask,
                                        "limit_cap_micro": limit_cap,
                                        "cash_micro": cash_micro,
                                        "equity_micro": equity_micro,
                                        "model_prob": sig.model_prob,
                                        "ev_micro": sig.ev_micro,
                                        "git_commit": telemetry::GIT_COMMIT,
                                    }));
                                }
                                continue;
                            }
                        }
                    }
                };

                let fill_opt =
                    markets::single_leg_capped(levels, desired_qty, market.venue, 1000, limit_cap);

                let Some((fill_cost, fee)) = fill_opt else {
                    logs.push(json!({
                        "kind": "skip",
                        "ts_ms": exec_ts_ms,
                        "day_utc": day_utc_from_secs(exec_sec),
                        "venue": venue_str(market.venue),
                        "asset": market.asset.name(),
                        "market_id": market.id,
                        "window_start": market.window_start,
                        "window_end": market.window_end,
                        "strategy": strategy.as_str(),
                        "ledger": ledger.as_str(),
                        "buy_yes": sig.buy_yes,
                        "reason": "IOC_LIMIT_UNFILLED",
                        "signal_ask_micro": sig.signal_ask,
                        "limit_cap_micro": limit_cap,
                        "fresh_ask_micro": fresh_top.map(|l| l.price),
                        "fresh_ask_size": fresh_top.map(|l| l.qty),
                        "model_prob": sig.model_prob,
                        "ev_micro": sig.ev_micro,
                        "git_commit": telemetry::GIT_COMMIT,
                    }));
                    continue;
                };

                let unit_fill_price = fill_cost / desired_qty;
                let total_cost = fill_cost.saturating_add(fee);
                g.filled_keys.insert(fkey.clone());
                let (cash_after, eq_after) = if ledger == LedgerKind::Sized {
                    let sl = g.sized.get_mut(&strategy).unwrap();
                    sl.record_fill(market.window_start, total_cost);
                    (Some(sl.cash_micro), Some(sl.equity_micro()))
                } else {
                    (None, None)
                };

                g.open_fills.insert(
                    fkey,
                    OpenFill {
                        market: market.clone(),
                        strategy,
                        ledger,
                        buy_yes: sig.buy_yes,
                        qty: desired_qty,
                        fill_cost,
                        fee,
                        unit_fill_price,
                        model_prob: sig.model_prob,
                        model_z: sig.model_z,
                        ev_micro: sig.ev_micro,
                        max_bid_micro: sig.signal_bid,
                        tp5_hit_ts_ms: None,
                        tp10_hit_ts_ms: None,
                        settlement_attempts: 0,
                    },
                );

                logs.push(json!({
                    "kind": "fill",
                    "ts_ms": exec_ts_ms,
                    "signal_ts_ms": signal_ts_ms,
                    "day_utc": day_utc_from_secs(exec_sec),
                    "venue": venue_str(market.venue),
                    "asset": market.asset.name(),
                    "market_id": market.id,
                    "window_start": market.window_start,
                    "window_end": market.window_end,
                    "secs_left": market.window_end.saturating_sub(exec_sec),
                    "target_raw": market.target,
                    "target_usd": market.target.map(|t| t as f64 / TARGET_SCALE as f64),
                    "strategy": strategy.as_str(),
                    "ledger": ledger.as_str(),
                    "buy_yes": sig.buy_yes,
                    "qty": desired_qty,
                    "signal_bid_micro": sig.signal_bid,
                    "signal_ask_micro": sig.signal_ask,
                    "signal_spread_micro": sig.signal_spread,
                    "limit_cap_micro": limit_cap,
                    "fill_price_micro": unit_fill_price,
                    "fill_cost_micro": fill_cost,
                    "fee_micro": fee,
                    "model_prob": sig.model_prob,
                    "model_z": sig.model_z,
                    "ev_micro": sig.ev_micro,
                    "book_obi": sig.book_obi,
                    "cash_micro": cash_after,
                    "equity_micro": eq_after,
                    "features": feat.to_json(),
                    "git_commit": telemetry::GIT_COMMIT,
                }));
            }
        }

        for rec in logs {
            append_log_to(&self.log_path, &rec);
        }
    }

    async fn run_settlement_loop(self: Arc<Self>) {
        let mut timer = tokio::time::interval(Duration::from_secs(20));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            let cur = now();
            let due: Vec<(Venue, String, StrategyId, LedgerKind)> = {
                let g = self.state.lock().unwrap();
                g.open_fills
                    .iter()
                    .filter(|(_, f)| {
                        cur >= f
                            .market
                            .window_end
                            .saturating_add(SETTLEMENT_POLL_DELAY_SECS)
                    })
                    .map(|(k, _)| k.clone())
                    .collect()
            };

            let mut outcome_cache: HashMap<(Venue, String), Option<bool>> = HashMap::new();
            for key in due {
                let (venue, market_id, strategy, ledger) = key.clone();
                let outcome_res =
                    if let Some(cached) = outcome_cache.get(&(venue, market_id.clone())) {
                        Ok(*cached)
                    } else {
                        let res = self.api.settlement_diagnostic(venue, &market_id).await;
                        if let Ok(opt) = res {
                            outcome_cache.insert((venue, market_id.clone()), opt);
                        }
                        res
                    };

                let checked_ms = now_ms();
                let checked_sec = checked_ms / 1000;
                let mut log_rec: Option<Value> = None;

                {
                    let mut g = self.state.lock().unwrap();
                    let Some(fill) = g.open_fills.get_mut(&key) else {
                        continue;
                    };
                    fill.settlement_attempts += 1;

                    match outcome_res {
                        Ok(Some(outcome_yes)) => {
                            let f = g.open_fills.remove(&key).unwrap();
                            let won = f.buy_yes == outcome_yes;
                            let net_pnl = settlement_pnl_micro(
                                f.buy_yes,
                                outcome_yes,
                                f.qty,
                                f.fill_cost,
                                f.fee,
                            );
                            let total_cost = f.fill_cost.saturating_add(f.fee);
                            let payout = if won { f.qty * ONE } else { 0 };
                            let (cash_after, eq_after, halted) = if ledger == LedgerKind::Sized {
                                let sl = g.sized.get_mut(&strategy).unwrap();
                                let newly_halted =
                                    sl.record_settlement(checked_sec, total_cost, payout, won);
                                (
                                    Some(sl.cash_micro),
                                    Some(sl.equity_micro()),
                                    Some(sl.halted || newly_halted),
                                )
                            } else {
                                (None, None, None)
                            };

                            log_rec = Some(json!({
                                "kind": "settlement",
                                "status": "RESOLVED",
                                "ts_ms": checked_ms,
                                "day_utc": day_utc_from_secs(f.market.window_start),
                                "venue": venue_str(venue),
                                "asset": f.market.asset.name(),
                                "market_id": market_id,
                                "window_start": f.market.window_start,
                                "window_end": f.market.window_end,
                                "strategy": strategy.as_str(),
                                "ledger": ledger.as_str(),
                                "buy_yes": f.buy_yes,
                                "outcome_yes": outcome_yes,
                                "won": won,
                                "qty": f.qty,
                                "fill_price_micro": f.unit_fill_price,
                                "fill_cost_micro": f.fill_cost,
                                "fee_micro": f.fee,
                                "net_pnl_micro": net_pnl,
                                "model_prob": f.model_prob,
                                "model_z": f.model_z,
                                "ev_micro": f.ev_micro,
                                "max_bid_micro": f.max_bid_micro,
                                "tp5_hit": f.tp5_hit_ts_ms.is_some(),
                                "tp10_hit": f.tp10_hit_ts_ms.is_some(),
                                "cash_micro": cash_after,
                                "equity_micro": eq_after,
                                "halted": halted,
                                "settlement_attempts": f.settlement_attempts,
                                "git_commit": telemetry::GIT_COMMIT,
                            }));
                        }
                        _ => {
                            let timed_out = checked_sec
                                >= fill
                                    .market
                                    .window_end
                                    .saturating_add(UNRESOLVED_TIMEOUT_SECS)
                                || fill.settlement_attempts >= MAX_SETTLEMENT_ATTEMPTS;
                            if timed_out {
                                let f = g.open_fills.remove(&key).unwrap();
                                if ledger == LedgerKind::Sized {
                                    let total_cost = f.fill_cost.saturating_add(f.fee);
                                    if let Some(sl) = g.sized.get_mut(&strategy) {
                                        sl.open_cost_micro =
                                            sl.open_cost_micro.saturating_sub(total_cost);
                                        sl.cash_micro = sl.cash_micro.saturating_add(total_cost);
                                    }
                                }
                                log_rec = Some(json!({
                                    "kind": "settlement",
                                    "status": "UNRESOLVED_TIMEOUT",
                                    "ts_ms": checked_ms,
                                    "day_utc": day_utc_from_secs(f.market.window_start),
                                    "venue": venue_str(venue),
                                    "asset": f.market.asset.name(),
                                    "market_id": market_id,
                                    "window_start": f.market.window_start,
                                    "window_end": f.market.window_end,
                                    "strategy": strategy.as_str(),
                                    "ledger": ledger.as_str(),
                                    "buy_yes": f.buy_yes,
                                    "qty": f.qty,
                                    "fill_cost_micro": f.fill_cost,
                                    "fee_micro": f.fee,
                                    "settlement_attempts": f.settlement_attempts,
                                    "git_commit": telemetry::GIT_COMMIT,
                                }));
                            }
                        }
                    }
                }

                if let Some(rec) = log_rec {
                    append_log_to(&self.log_path, &rec);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markets::Level;
    use std::time::Instant;

    fn mk_book(yes_ask: u64, yes_qty: u64, no_ask: u64, no_qty: u64) -> Book {
        Book {
            yes: vec![Level {
                price: yes_ask,
                qty: yes_qty,
            }],
            no: vec![Level {
                price: no_ask,
                qty: no_qty,
            }],
            elapsed: 0,
            received: Instant::now(),
            server_time: None,
        }
    }

    fn mk_market(venue: Venue, target_usd: Option<f64>) -> Market {
        Market {
            venue,
            asset: Asset::Btc,
            id: "test-btc-15m".to_string(),
            title: "BTC 15m".to_string(),
            rules: String::new(),
            close: utc_format(1_700_000_900),
            window_start: 1_700_000_000,
            window_end: 1_700_000_900,
            target: target_usd.map(|u| (u * TARGET_SCALE as f64).round() as u64),
        }
    }

    #[test]
    fn normal_cdf_and_model_prob_are_accurate() {
        assert!((normal_cdf(0.0) - 0.5).abs() < 1e-6);
        assert!((normal_cdf(1.959964) - 0.975).abs() < 1e-4);
        assert!((normal_cdf(-1.959964) - 0.025).abs() < 1e-4);

        // Spot $90,045 vs target $90,000 (+5 bps), 4 minutes left, 5 bps/min vol => z = +0.5 => ~69.15%
        let (p_yes, z) = model_prob_above(90_045.0, 90_000.0, 240, 5.0).unwrap();
        assert!(z > 0.45 && z < 0.55);
        assert!(p_yes > 0.67 && p_yes < 0.71);
    }

    #[test]
    fn strategy_a_momentum_continuation_triggers_and_filters() {
        let m = mk_market(Venue::Kalshi, Some(90_000.0));
        let book = mk_book(550_000, 50, 470_000, 50); // YES ask 55c, bid 53c, spread 2c
        let mut feat = FeatureSnapshot {
            price: 90_100.0,
            ts_sec: 1_700_000_200,
            ret_10s_bps: Some(5.0),
            ret_30s_bps: Some(12.0),
            ret_60s_bps: Some(18.0),
            sigma_1m_bps: Some(8.0),
            vol_accel: Some(2.0),
            spot_obi: Some(0.35),
            ..Default::default()
        };
        let sig = evaluate_momentum(&m, &book, &feat, 1_700_000_200).expect("should trigger YES");
        assert!(sig.buy_yes);
        assert_eq!(sig.signal_ask, 550_000);

        // Fails if volume acceleration is below 1.5x
        feat.vol_accel = Some(1.1);
        assert!(evaluate_momentum(&m, &book, &feat, 1_700_000_200).is_none());
    }

    #[test]
    fn strategy_b_mean_reversion_fades_overbought_and_oversold() {
        let m = mk_market(Venue::Poly, Some(90_000.0));
        let book = mk_book(620_000, 40, 400_000, 40); // NO ask 40c, bid 38c, spread 2c
        let overbought = FeatureSnapshot {
            price: 90_300.0,
            ts_sec: 1_700_000_300,
            ret_10s_bps: Some(-1.0),
            sigma_1m_bps: Some(6.0),
            bb_z: Some(2.4),
            rsi_14: Some(76.0),
            vwap_dist_bps: Some(12.0),
            pos_15m: Some(0.95),
            flow_10s_ratio: Some(-0.1),
            flow_30s_ratio: Some(0.4),
            ..Default::default()
        };
        let sig = evaluate_mean_reversion(&m, &book, &overbought, 1_700_000_300)
            .expect("overbought should buy NO");
        assert!(!sig.buy_yes);
        assert_eq!(sig.signal_ask, 400_000);

        // Oversold mirror -> buys YES
        let oversold = FeatureSnapshot {
            price: 89_700.0,
            ts_sec: 1_700_000_300,
            ret_10s_bps: Some(1.0),
            sigma_1m_bps: Some(6.0),
            bb_z: Some(-2.3),
            rsi_14: Some(24.0),
            vwap_dist_bps: Some(-11.0),
            pos_15m: Some(0.05),
            flow_10s_ratio: Some(0.1),
            flow_30s_ratio: Some(-0.4),
            ..Default::default()
        };
        let sig_yes = evaluate_mean_reversion(&m, &book, &oversold, 1_700_000_300)
            .expect("oversold should buy YES");
        assert!(sig_yes.buy_yes);
    }

    #[test]
    fn strategy_c_prob_mispricing_checks_ev_after_fees_and_slip() {
        let m = mk_market(Venue::Kalshi, Some(90_000.0));
        // YES ask 42c, NO ask 60c -> YES bid 40c, spread 2c
        let book = mk_book(420_000, 100, 600_000, 100);
        let feat = FeatureSnapshot {
            price: 90_045.0,
            ts_sec: 1_700_000_660, // 240s (4m) left
            sigma_1m_bps: Some(5.0),
            ..Default::default()
        };
        let sig = evaluate_prob_mispricing(&m, &book, &feat, 1_700_000_660)
            .expect("should detect +EV YES mispricing");
        assert!(sig.buy_yes);
        assert!(sig.model_prob.unwrap() > 0.65);
        assert!(sig.ev_micro.unwrap() >= PM_MIN_EV_MICRO);

        // If market already prices YES at 70c, no +5c EV mispricing exists
        let fair_book = mk_book(700_000, 100, 320_000, 100);
        assert!(evaluate_prob_mispricing(&m, &fair_book, &feat, 1_700_000_660).is_none());
    }

    #[test]
    fn sized_ledger_enforces_window_cap_consec_losses_daily_limit_and_drawdown() {
        let mut sl = SizedLedger::default();
        // 1% of $100 = $1.00 budget -> at 45c + fee, buys 2 contracts (~94c)
        let d = sl.size_order(1_700_000_000, 1_700_000_100, Venue::Poly, 450_000, 10);
        assert_eq!(
            d,
            SizingDecision::Allow {
                qty: 2,
                budget_micro: 1_000_000
            }
        );

        // Consecutive loss cooldown after 3 losses
        for i in 0..3 {
            sl.record_fill(1_700_000_000, 1_000_000);
            sl.record_settlement(1_700_000_100 + i * 10, 1_000_000, 0, false);
        }
        assert_eq!(
            sl.size_order(1_700_000_900, 1_700_000_200, Venue::Poly, 450_000, 10),
            SizingDecision::Skip("CONSEC_LOSS_COOLDOWN")
        );

        // Daily loss limit (5% = $5 on $100): after 2 more $1.50 losses ($6 total same UTC day)
        sl.record_fill(1_700_003_600, 3_000_000);
        sl.record_settlement(1_700_003_700, 3_000_000, 0, false);
        assert_eq!(
            sl.size_order(1_700_004_500, 1_700_004_600, Venue::Poly, 450_000, 10),
            SizingDecision::Skip("DAILY_LOSS_LIMIT")
        );

        // 15% drawdown stop
        sl.record_fill(1_700_100_000, 10_000_000);
        let halted = sl.record_settlement(1_700_100_100, 10_000_000, 0, false);
        assert!(halted && sl.halted);
        assert_eq!(
            sl.size_order(1_700_200_000, 1_700_200_100, Venue::Poly, 450_000, 10),
            SizingDecision::Skip("DRAWDOWN_HALTED")
        );
    }

    #[test]
    fn feature_tracker_computes_momentum_bb_rsi_vwap_and_sr() {
        let mut tr = AssetFeatureTracker::default();
        let base_ts = 1_700_000_000u64;
        // Feed 25 minutes of rising prices (1 tick every 15s)
        for i in 0..100u64 {
            let ts = base_ts + i * 15;
            let px = 100.0 + (i as f64) * 0.1;
            tr.record(ts, px, Some(2.0), Some(true), Some(10.0), Some(5.0));
        }
        let snap = tr.snapshot(base_ts + 99 * 15).unwrap();
        assert!(snap.ret_30s_bps.unwrap() > 0.0);
        assert!(snap.ret_60s_bps.unwrap() > 0.0);
        assert!(snap.sigma_1m_bps.unwrap() >= VOL_FLOOR_BPS_PER_MIN);
        assert!(snap.bb_z.unwrap() > 1.0);
        assert!(snap.rsi_14.unwrap() > 80.0);
        assert!(snap.vwap_60m.unwrap() < snap.price);
        assert!(snap.pos_15m.unwrap() > 0.9);
        assert!((snap.spot_obi.unwrap() - (5.0 / 15.0)).abs() < 1e-6);
    }

    #[test]
    fn restart_replay_restores_open_fills_and_sized_balances() {
        let path = std::env::temp_dir().join(format!("directional-shadow-test-{}.jsonl", now_ms()));
        let pstr = path.to_string_lossy().to_string();
        append_log_to(
            &pstr,
            &json!({
                "kind": "fill",
                "ts_ms": 1_700_000_100_000u64,
                "venue": "kalshi",
                "asset": "BTC",
                "market_id": "KXBTC15M-1",
                "window_start": 1_700_000_000u64,
                "window_end": 1_700_000_900u64,
                "strategy": "prob_mispricing",
                "ledger": "sized",
                "buy_yes": true,
                "qty": 2u64,
                "fill_price_micro": 450_000u64,
                "fill_cost_micro": 900_000u64,
                "fee_micro": 40_000u64,
                "model_prob": 0.65
            }),
        );
        append_log_to(
            &pstr,
            &json!({
                "kind": "settlement",
                "status": "RESOLVED",
                "ts_ms": 1_700_001_000_000u64,
                "venue": "kalshi",
                "asset": "BTC",
                "market_id": "KXBTC15M-1",
                "strategy": "prob_mispricing",
                "ledger": "sized",
                "won": true
            }),
        );

        let mut st = SharedState::default();
        st.load_from_log(&pstr);
        let _ = std::fs::remove_file(&path);

        assert!(st.filled_keys.contains(&(
            Venue::Kalshi,
            "KXBTC15M-1".to_string(),
            StrategyId::ProbMispricing,
            LedgerKind::Sized
        )));
        assert!(st.open_fills.is_empty());
        let sl = st.sized.get(&StrategyId::ProbMispricing).unwrap();
        // Started $100, spent $0.94, won $2.00 -> $101.06
        assert_eq!(sl.cash_micro, 101_060_000);
        assert_eq!(sl.open_cost_micro, 0);
    }
}
