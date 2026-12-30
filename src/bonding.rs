use crate::markets::{self, Book, Market, Venue, ONE};
use anyhow::{ensure, Result};
use std::time::Duration;

pub const WINDOW_SECS: u64 = 300;
pub const DEFAULT_WINDOW_SECS: u64 = 60;
pub const DEFAULT_MAX_POLY_ALLOC_PCT: u64 = 25;
pub const DEFAULT_MIN_MOVE_BPS: u64 = 10;
pub const SETTLEMENT_DELAY: u64 = 60;
const MIN_NET: i128 = 10_000;
const MIN_SECS_FLOOR: u64 = 5;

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
}

impl Default for BondPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            window_secs: DEFAULT_WINDOW_SECS,
            min_price: 930_000,
            max_price: 980_000,
            max_poly_alloc_pct: DEFAULT_MAX_POLY_ALLOC_PCT,
            min_move_bps: DEFAULT_MIN_MOVE_BPS,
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
}

impl Bond {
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
            "bonding is restricted to Polymarket US 5-minute markets"
        );
        ensure!(
            markets::Asset::from_name(&self.asset).is_some()
                && self.key == format!("P5M:{}:{}", self.asset, self.window_start),
            "invalid bond key"
        );
        ensure!(markets::valid_id(&self.market_id), "invalid bond market id");
        ensure!(
            self.window_start.is_multiple_of(WINDOW_SECS)
                && self.window_start <= self.opened
                && self.opened < self.window_start.saturating_add(WINDOW_SECS)
                && self.matures
                    == self
                        .window_start
                        .saturating_add(WINDOW_SECS + SETTLEMENT_DELAY),
            "invalid 5-minute bond maturity"
        );
        ensure!(
            (1..=1000).contains(&self.qty)
                && self.cost > 0
                && self.cost <= 1000 * ONE
                && self.fee <= 1000 * ONE,
            "invalid bond amounts"
        );
        ensure!(self.est_net() >= MIN_NET, "nonprofitable bond estimate");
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
    format!("P5M:{}:{}", market.asset.name(), market.window_start)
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
    if market.venue != Venue::Poly
        || market.window_end.saturating_sub(market.window_start) != WINDOW_SECS
    {
        return Err("INVALID_MARKET");
    }
    if book.received.elapsed() > Duration::from_secs(2) {
        return Err("STALE_BOOK");
    }
    let secs_left = market.window_end.saturating_sub(now);
    if secs_left < MIN_SECS_FLOOR || secs_left > policy.window_secs {
        return Err("OUTSIDE_WINDOW");
    }
    let max_spend = policy.available_budget(poly_cash, bonds_locked);
    if max_spend < ONE {
        return Err("INSUFFICIENT_BUDGET");
    }
    let move_bps = spot_move_bps(market, spot_usd);
    if policy.min_move_bps > 0 && move_bps.is_none() {
        return Err("SPOT_OR_TARGET_MISSING");
    }

    let mut best: Option<Bond> = None;
    let mut reject_rank: u8 = 0;
    let mut reject_reason = "NO_TOP_OF_BOOK";
    for (side_yes, levels) in [(true, &book.yes), (false, &book.no)] {
        let Some(top) = levels.first() else {
            continue;
        };
        if top.price < policy.min_price || top.price > policy.max_price {
            if reject_rank < 1 {
                reject_rank = 1;
                reject_reason = "PRICE_OUT_OF_BAND";
            }
            continue;
        }
        if policy.min_move_bps > 0 {
            let req = policy.min_move_bps as i64;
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
                markets::single_leg_capped(levels, q, Venue::Poly, 1000, policy.max_price)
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
                matures: market.window_start + WINDOW_SECS + SETTLEMENT_DELAY,
                qty,
                cost,
                fee,
                spot_move_bps: move_bps,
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
        let policy = BondPolicy::default(); // 60s window, 25% PM cash cap, 0.10% (10 bps) min move
        let b = sample_book(950_000, 60_000);

        // Too early (100s left)
        assert!(
            find_candidate(&m, &b, 50 * ONE, 0, policy, start + 200, Some(100_350.0)).is_none()
        );
        // Too late (3s left)
        assert!(
            find_candidate(&m, &b, 50 * ONE, 0, policy, start + 297, Some(100_350.0)).is_none()
        );
        // Inside final 60s (30s left) with $50 PM cash -> 25% cap = $12.50 -> buys 13 @ 95c (13*0.95=12.35 + fee)
        let cand =
            find_candidate(&m, &b, 50 * ONE, 0, policy, start + 270, Some(100_350.0)).unwrap();
        assert!(cand.side_yes);
        assert!(cand.total() <= 12_500_000);
        assert_eq!(cand.spot_move_bps, Some(35));
        assert!(cand.est_net() >= MIN_NET);

        // Rejects Kalshi and 15m markets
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
        let mut m15 = m.clone();
        m15.window_end = start + 900;
        assert!(
            find_candidate(&m15, &b, 50 * ONE, 0, policy, start + 870, Some(100_350.0)).is_none()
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

        // Below 10 bps (+5 bps) is rejected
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
        // 10, 11, 12, 13, 14, 15+ bps are all valid under the default 10 bps floor
        for bps in 10..=15 {
            let spot = 100_000.0 * (1.0 + bps as f64 / 10_000.0);
            let c = find_candidate(&m, &yes_book, 50 * ONE, 0, policy, start + 270, Some(spot))
                .unwrap();
            assert_eq!(c.spot_move_bps, Some(bps));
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
}
