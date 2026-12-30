use crate::markets::{self, Book, Market, Venue, ONE};
use anyhow::{ensure, Result};
use std::time::Duration;

pub const WINDOW_SECS: u64 = 300;
pub const WINDOW_SECS_15M: u64 = 900;
pub const DEFAULT_WINDOW_SECS: u64 = 60;
pub const DEFAULT_MAX_POLY_ALLOC_PCT: u64 = 25;
pub const DEFAULT_MIN_MOVE_BPS: u64 = 8;
pub const DEFAULT_EARLY_TIER_ENABLED: bool = true;
pub const EARLY_TIER_WINDOW_SECS: u64 = 120;
pub const EARLY_TIER_MIN_PRICE: u64 = 850_000;
pub const EARLY_TIER_MAX_PRICE: u64 = 930_000;
pub const SETTLEMENT_DELAY: u64 = 60;
const MIN_NET: i128 = 10_000;
const MIN_SECS_FLOOR: u64 = 5;

pub fn supported_window_secs(duration: u64) -> bool {
    duration == WINDOW_SECS || duration == WINDOW_SECS_15M
}

pub fn bond_window_secs(key: &str) -> u64 {
    if key.starts_with("P15M:") {
        WINDOW_SECS_15M
    } else {
        WINDOW_SECS
    }
}

/// 2-Tier E per-asset Tier 1 (120s-61s) minimum spot move thresholds in bps.
pub fn early_tier_min_move_bps(asset: markets::Asset) -> u64 {
    match asset {
        markets::Asset::Btc => 15,
        markets::Asset::Eth => 12,
        markets::Asset::Sol => 12,
        markets::Asset::Hype => 29,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TierSpec {
    pub tier: u8,
    pub min_price: u64,
    pub max_price: u64,
    pub min_move_bps: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BondPolicy {
    pub enabled: bool,
    pub window_secs: u64,
    pub min_price: u64,
    pub max_price: u64,
    /// Maximum percentage of Polymarket virtual cash (`poly_cash + bonds_locked`)
    /// that may be locked in open 5-minute bonds at once. The remaining
    /// `100 - max_poly_alloc_pct` percent stays reserved for cross-venue arbitrage.
    pub max_poly_alloc_pct: u64,
    pub min_move_bps: u64,
    /// Enable 2-Tier E early window (120s..window_secs+1) capped at 85c-93c with
    /// per-asset minimum move thresholds (BTC 15 / ETH 12 / SOL 12 / HYPE 29 bps).
    pub early_tier_enabled: bool,
}

impl Default for BondPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            window_secs: DEFAULT_WINDOW_SECS,
            min_price: 900_000,
            max_price: 970_000,
            max_poly_alloc_pct: DEFAULT_MAX_POLY_ALLOC_PCT,
            min_move_bps: DEFAULT_MIN_MOVE_BPS,
            early_tier_enabled: DEFAULT_EARLY_TIER_ENABLED,
        }
    }
}

impl BondPolicy {
    pub fn validate(self) -> Result<()> {
        ensure!(
            (10..=120).contains(&self.window_secs),
            "Bonding window must be between 10 and 120 seconds for 5-minute markets"
        );
        ensure!(
            (800_000..=990_000).contains(&self.min_price)
                && (self.min_price..=990_000).contains(&self.max_price),
            "Bonding price band must be between 80c and 99c (min <= max)"
        );
        ensure!(
            (1..=80).contains(&self.max_poly_alloc_pct),
            "Bonding Polymarket cash cap must be between 1% and 80% (leaving at least 20% for arbitrage)"
        );
        ensure!(
            self.min_move_bps <= 500,
            "Bonding minimum move must be between 0% and 5%"
        );
        Ok(())
    }

    pub fn poly_cap(&self, poly_cash: u64, bonds_locked: u64) -> u64 {
        let pool = poly_cash.saturating_add(bonds_locked);
        pool.saturating_mul(self.max_poly_alloc_pct) / 100
    }

    pub fn available_budget(&self, poly_cash: u64, bonds_locked: u64) -> u64 {
        self.poly_cap(poly_cash, bonds_locked)
            .saturating_sub(bonds_locked)
            .min(poly_cash)
    }

    pub fn effective_window_secs(&self) -> u64 {
        if self.early_tier_enabled {
            self.window_secs.max(EARLY_TIER_WINDOW_SECS)
        } else {
            self.window_secs
        }
    }

    pub fn tier_for_secs_left(&self, secs_left: u64, asset: markets::Asset) -> Option<TierSpec> {
        if secs_left < MIN_SECS_FLOOR {
            return None;
        }
        if secs_left <= self.window_secs {
            return Some(TierSpec {
                tier: 2,
                min_price: self.min_price,
                max_price: self.max_price,
                min_move_bps: self.min_move_bps,
            });
        }
        if self.early_tier_enabled && secs_left <= EARLY_TIER_WINDOW_SECS {
            let max_price = EARLY_TIER_MAX_PRICE.min(self.max_price);
            let min_price = EARLY_TIER_MIN_PRICE.min(max_price);
            return Some(TierSpec {
                tier: 1,
                min_price,
                max_price,
                min_move_bps: early_tier_min_move_bps(asset),
            });
        }
        None
    }
}

#[derive(Clone, Debug)]
pub struct Bond {
    pub key: String,
    pub venue: Venue,
    pub asset: String,
    pub market_id: String,
    pub side_yes: bool,
    pub opened: u64,
    pub secs_left: u64,
    pub window_start: u64,
    pub matures: u64,
    pub qty: u64,
    pub cost: u64,
    pub fee: u64,
    pub spot_move_bps: Option<i64>,
    pub tier: u8,
}

impl Bond {
    pub fn window_secs(&self) -> u64 {
        bond_window_secs(&self.key)
    }
    pub fn is_15m(&self) -> bool {
        self.window_secs() == WINDOW_SECS_15M
    }
    pub fn timeframe_label(&self) -> &'static str {
        if self.is_15m() {
            "15m"
        } else {
            "5m"
        }
    }
    pub fn total(&self) -> u64 {
        self.cost + self.fee
    }
    pub fn payout(&self) -> u64 {
        self.qty * ONE
    }
    pub fn est_net(&self) -> i128 {
        i128::from(self.payout()) - i128::from(self.total())
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.venue == Venue::Poly,
            "bonding is restricted to Polymarket US 5-minute and 15-minute markets"
        );
        let dur = self.window_secs();
        let prefix = if dur == WINDOW_SECS_15M {
            "P15M"
        } else {
            "P5M"
        };
        ensure!(
            markets::Asset::from_name(&self.asset).is_some()
                && self.key == format!("{prefix}:{}:{}", self.asset, self.window_start),
            "invalid bond key"
        );
        ensure!(markets::valid_id(&self.market_id), "invalid bond market id");
        ensure!(
            self.window_start.is_multiple_of(dur)
                && self.window_start <= self.opened
                && self.opened < self.window_start.saturating_add(dur)
                && self.matures == self.window_start.saturating_add(dur + SETTLEMENT_DELAY),
            "invalid bond maturity"
        );
        ensure!(
            (1..=1000).contains(&self.qty)
                && self.cost > 0
                && self.cost <= 1000 * ONE
                && self.fee <= 1000 * ONE,
            "invalid bond amounts"
        );
        ensure!(self.est_net() >= MIN_NET, "nonprofitable bond estimate");
        ensure!(matches!(self.tier, 1 | 2), "invalid bond tier");
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct SettledBond {
    pub bond: Bond,
    pub closed: u64,
    pub outcome_yes: bool,
    pub payout: u64,
}

impl SettledBond {
    pub fn net(&self) -> i128 {
        i128::from(self.payout) - i128::from(self.bond.total())
    }
    pub fn won(&self) -> bool {
        self.outcome_yes == self.bond.side_yes
    }
}

pub fn bond_key(market: &Market) -> String {
    let prefix = if market.window_end.saturating_sub(market.window_start) == WINDOW_SECS_15M {
        "P15M"
    } else {
        "P5M"
    };
    format!("{prefix}:{}:{}", market.asset.name(), market.window_start)
}

pub fn spot_move_bps(market: &Market, spot_usd: Option<f64>) -> Option<i64> {
    let spot = spot_usd.filter(|s| s.is_finite() && *s > 0.0)?;
    let target_raw = market.target?;
    if target_raw == 0 {
        return None;
    }
    let target = target_raw as f64 / markets::TARGET_SCALE as f64;
    let bps = ((spot - target) / target * 10_000.0).round();
    if !bps.is_finite() {
        return None;
    }
    Some(bps as i64)
}

#[cfg(test)]
pub fn find_candidate(
    market: &Market,
    book: &Book,
    poly_cash: u64,
    bonds_locked: u64,
    policy: BondPolicy,
    now: u64,
    spot_usd: Option<f64>,
) -> Option<Bond> {
    evaluate_candidate(market, book, poly_cash, bonds_locked, policy, now, spot_usd).ok()
}

pub fn evaluate_candidate(
    market: &Market,
    book: &Book,
    poly_cash: u64,
    bonds_locked: u64,
    policy: BondPolicy,
    now: u64,
    spot_usd: Option<f64>,
) -> std::result::Result<Bond, &'static str> {
    if !policy.enabled {
        return Err("BOND_DISABLED");
    }
    let duration = market.window_end.saturating_sub(market.window_start);
    if market.venue != Venue::Poly || !supported_window_secs(duration) {
        return Err("INVALID_MARKET");
    }
    if book.received.elapsed() > Duration::from_secs(1) {
        return Err("STALE_BOOK");
    }
    let secs_left = market.window_end.saturating_sub(now);
    let spec = policy
        .tier_for_secs_left(secs_left, market.asset)
        .ok_or("OUTSIDE_WINDOW")?;
    let max_spend = policy.available_budget(poly_cash, bonds_locked);
    if max_spend < ONE {
        return Err("INSUFFICIENT_BUDGET");
    }
    let move_bps = spot_move_bps(market, spot_usd);
    if spec.min_move_bps > 0 && move_bps.is_none() {
        return Err("SPOT_OR_TARGET_MISSING");
    }

    let mut best: Option<Bond> = None;
    let mut reject_rank: u8 = 0;
    let mut reject_reason = "NO_TOP_OF_BOOK";
    for (side_yes, levels) in [(true, &book.yes), (false, &book.no)] {
        let Some(top) = levels.first() else {
            continue;
        };
        if top.price < spec.min_price || top.price > spec.max_price {
            if reject_rank < 1 {
                reject_rank = 1;
                reject_reason = "PRICE_OUT_OF_BAND";
            }
            continue;
        }
        if spec.min_move_bps > 0 {
            let req = spec.min_move_bps as i64;
            let m = move_bps.ok_or("SPOT_OR_TARGET_MISSING")?;
            let clear = if side_yes { m >= req } else { m <= -req };
            if !clear {
                if reject_rank < 2 {
                    reject_rank = 2;
                    reject_reason = "MOVE_BELOW_THRESHOLD";
                }
                continue;
            }
        }
        let mut best_fill: Option<(u64, u64, u64)> = None;
        for q in 1..=100u64 {
            let Some((cost, fee)) =
                markets::single_leg_capped(levels, q, Venue::Poly, 1000, spec.max_price)
            else {
                break;
            };
            let Some(total) = cost.checked_add(fee) else {
                break;
            };
            if total > max_spend {
                break;
            }
            let net = i128::from(q * ONE) - i128::from(total);
            if net >= MIN_NET {
                best_fill = Some((q, cost, fee));
            }
        }
        if let Some((qty, cost, fee)) = best_fill {
            let candidate = Bond {
                key: bond_key(market),
                venue: Venue::Poly,
                asset: market.asset.name().to_owned(),
                market_id: market.id.clone(),
                side_yes,
                opened: now,
                secs_left,
                window_start: market.window_start,
                matures: market.window_start + duration + SETTLEMENT_DELAY,
                qty,
                cost,
                fee,
                spot_move_bps: move_bps,
                tier: spec.tier,
            };
            if best
                .as_ref()
                .is_none_or(|b| candidate.est_net() > b.est_net())
            {
                best = Some(candidate);
            }
        } else if reject_rank < 3 {
            reject_rank = 3;
            reject_reason = "INSUFFICIENT_DEPTH_OR_BUDGET";
        }
    }
    best.ok_or(reject_reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markets::{Asset, Level};
    use std::time::Instant;

    fn sample_poly_5m(start: u64) -> Market {
        Market {
            venue: Venue::Poly,
            asset: Asset::Btc,
            id: "cpc-btc-updown-5m-test".into(),
            title: "BTC 5-minute | BTC Up or Down 5m".into(),
            rules: "rules".into(),
            close: markets::utc_format(start + WINDOW_SECS),
            window_start: start,
            window_end: start + WINDOW_SECS,
            target: Some(100_000 * markets::TARGET_SCALE),
        }
    }

    fn sample_book(yes_ask: u64, no_ask: u64) -> Book {
        Book {
            yes: vec![Level {
                price: yes_ask,
                qty: 50,
            }],
            no: vec![Level {
                price: no_ask,
                qty: 50,
            }],
            elapsed: 40,
            received: Instant::now(),
            server_time: None,
        }
    }

    #[test]
    fn finds_poly_5m_bond_in_final_window_and_rejects_kalshi_or_15m() {
        let start = 1_798_581_600;
        let m = sample_poly_5m(start);
        let policy = BondPolicy::default(); // 2-Tier E: 120s-61s (85-93c) + 60s-5s (90-97c, 8 bps)
        let b = sample_book(950_000, 60_000);

        // Too early for Tier 1 (>120s left -> 150s left)
        assert!(
            find_candidate(&m, &b, 50 * ONE, 0, policy, start + 150, Some(100_350.0)).is_none()
        );
        // At 100s left (Tier 1), 95c ask is rejected because Tier 1 caps at 93c
        assert_eq!(
            evaluate_candidate(&m, &b, 50 * ONE, 0, policy, start + 200, Some(100_350.0))
                .unwrap_err(),
            "PRICE_OUT_OF_BAND"
        );
        // Too late (3s left)
        assert!(
            find_candidate(&m, &b, 50 * ONE, 0, policy, start + 297, Some(100_350.0)).is_none()
        );
        // Inside final 60s (30s left -> Tier 2) with $50 PM cash -> 25% cap = $12.50 -> buys 13 @ 95c
        let cand =
            find_candidate(&m, &b, 50 * ONE, 0, policy, start + 270, Some(100_350.0)).unwrap();
        assert!(cand.side_yes);
        assert_eq!(cand.tier, 2);
        assert!(cand.total() <= 12_500_000);
        assert_eq!(cand.spot_move_bps, Some(35));
        assert!(cand.est_net() >= MIN_NET);

        // Rejects Kalshi and unsupported durations (e.g. 1h), while accepting Polymarket 15m
        let mut kalshi = m.clone();
        kalshi.venue = Venue::Kalshi;
        assert!(find_candidate(
            &kalshi,
            &b,
            50 * ONE,
            0,
            policy,
            start + 270,
            Some(100_350.0)
        )
        .is_none());
        let start_15m = 1_798_581_600; // divisible by 900
        let mut m15 = m.clone();
        m15.id = "cpc-btc-updown-15m-test".into();
        m15.window_start = start_15m;
        m15.window_end = start_15m + WINDOW_SECS_15M;
        let cand15 = find_candidate(
            &m15,
            &b,
            50 * ONE,
            0,
            policy,
            start_15m + 870,
            Some(100_350.0),
        )
        .unwrap();
        assert!(cand15.is_15m());
        assert_eq!(cand15.key, format!("P15M:BTC:{start_15m}"));
        assert_eq!(
            cand15.matures,
            start_15m + WINDOW_SECS_15M + SETTLEMENT_DELAY
        );
        assert!(cand15.validate().is_ok());
        let mut m60 = m.clone();
        m60.window_end = start + 3600;
        assert!(
            find_candidate(&m60, &b, 50 * ONE, 0, policy, start + 3570, Some(100_350.0)).is_none()
        );
    }

    #[test]
    fn enforces_poly_cash_cap_leaving_arbitrage_reserve() {
        let start = 1_798_581_600;
        let m = sample_poly_5m(start);
        let policy = BondPolicy {
            max_poly_alloc_pct: 25,
            ..BondPolicy::default()
        };
        let b = sample_book(950_000, 60_000);

        // $40 free PM cash + $10 already locked in bonds = $50 pool -> cap $12.50 -> only $2.50 left
        let cand = find_candidate(
            &m,
            &b,
            40 * ONE,
            10 * ONE,
            policy,
            start + 270,
            Some(100_350.0),
        )
        .unwrap();
        assert!(cand.total() <= 2_500_000);

        // $38 free PM cash + $12 already locked in bonds = $50 pool -> cap $12.50 -> only $0.50 left (< $1) -> blocked
        assert!(find_candidate(
            &m,
            &b,
            38 * ONE,
            12 * ONE,
            policy,
            start + 270,
            Some(100_350.0)
        )
        .is_none());
    }

    #[test]
    fn rejects_bond_too_close_or_wrong_side_of_breakeven() {
        let start = 1_798_581_600;
        let m = sample_poly_5m(start);
        let policy = BondPolicy::default();
        let yes_book = sample_book(950_000, 60_000);
        let no_book = sample_book(60_000, 950_000);

        // Below 8 bps (+5 bps) is rejected in Tier 2
        assert!(find_candidate(
            &m,
            &yes_book,
            50 * ONE,
            0,
            policy,
            start + 270,
            Some(100_050.0)
        )
        .is_none());
        // 8..=15 bps are all valid under the default 8 bps Tier 2 floor
        for bps in 8..=15 {
            let spot = 100_000.0 * (1.0 + bps as f64 / 10_000.0);
            let c = find_candidate(&m, &yes_book, 50 * ONE, 0, policy, start + 270, Some(spot))
                .unwrap();
            assert_eq!(c.spot_move_bps, Some(bps));
            assert_eq!(c.tier, 2);
        }
        assert!(find_candidate(
            &m,
            &yes_book,
            50 * ONE,
            0,
            policy,
            start + 270,
            Some(99_600.0)
        )
        .is_none());
        let no_cand = find_candidate(
            &m,
            &no_book,
            50 * ONE,
            0,
            policy,
            start + 270,
            Some(99_600.0),
        )
        .unwrap();
        assert!(!no_cand.side_yes);
        assert_eq!(no_cand.spot_move_bps, Some(-40));
        assert!(find_candidate(&m, &yes_book, 50 * ONE, 0, policy, start + 270, None).is_none());
        let no_filter = BondPolicy {
            min_move_bps: 0,
            ..policy
        };
        assert!(find_candidate(&m, &yes_book, 50 * ONE, 0, no_filter, start + 270, None).is_some());
    }

    #[test]
    fn two_tier_e_applies_per_asset_early_thresholds_and_93c_cap() {
        let start = 1_798_581_600;
        let policy = BondPolicy::default();
        let early_book = sample_book(920_000, 80_000); // 92c ask (inside 85c-93c Tier 1 band)

        // BTC at 100s left: 14 bps rejected, 15 bps accepted as Tier 1
        let btc = sample_poly_5m(start);
        assert_eq!(
            evaluate_candidate(
                &btc,
                &early_book,
                50 * ONE,
                0,
                policy,
                start + 200,
                Some(100_140.0)
            )
            .unwrap_err(),
            "MOVE_BELOW_THRESHOLD"
        );
        let btc_t1 = find_candidate(
            &btc,
            &early_book,
            50 * ONE,
            0,
            policy,
            start + 200,
            Some(100_150.0),
        )
        .unwrap();
        assert_eq!(btc_t1.tier, 1);

        // ETH at 100s left: 12 bps accepted as Tier 1
        let mut eth = sample_poly_5m(start);
        eth.asset = Asset::Eth;
        eth.id = "cpceth-eth-updown-5m-test".into();
        let eth_t1 = find_candidate(
            &eth,
            &early_book,
            50 * ONE,
            0,
            policy,
            start + 200,
            Some(100_120.0),
        )
        .unwrap();
        assert_eq!(eth_t1.tier, 1);

        // HYPE at 100s left: 20 bps rejected, 29 bps accepted as Tier 1; 8 bps accepted in Tier 2 (30s left)
        let mut hype = sample_poly_5m(start);
        hype.asset = Asset::Hype;
        hype.id = "cpchype-hype-updown-5m-test".into();
        assert_eq!(
            evaluate_candidate(
                &hype,
                &early_book,
                50 * ONE,
                0,
                policy,
                start + 200,
                Some(100_200.0)
            )
            .unwrap_err(),
            "MOVE_BELOW_THRESHOLD"
        );
        let hype_t1 = find_candidate(
            &hype,
            &early_book,
            50 * ONE,
            0,
            policy,
            start + 200,
            Some(100_290.0),
        )
        .unwrap();
        assert_eq!(hype_t1.tier, 1);
        let hype_t2 = find_candidate(
            &hype,
            &early_book,
            50 * ONE,
            0,
            policy,
            start + 270,
            Some(100_080.0),
        )
        .unwrap();
        assert_eq!(hype_t2.tier, 2);

        // Disabling early_tier_enabled rejects 100s left as OUTSIDE_WINDOW
        let one_tier = BondPolicy {
            early_tier_enabled: false,
            ..policy
        };
        assert_eq!(
            evaluate_candidate(
                &btc,
                &early_book,
                50 * ONE,
                0,
                one_tier,
                start + 200,
                Some(100_350.0)
            )
            .unwrap_err(),
            "OUTSIDE_WINDOW"
        );
    }
}
