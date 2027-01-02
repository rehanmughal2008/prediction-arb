use crate::bonding::{self, Bond, BondPolicy, SettledBond};
use crate::leading::{LeadTrade, SettledLead};
use crate::markets::{self, Estimate, Venue, ONE};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
};

pub const FILE: &str = "paper-trades-v2.jsonl";
const MIN_NET: i128 = 20_000;
const SETTLEMENT_DELAY: u64 = 60;
const MARK_TTL: u64 = 5;
pub const DEFAULT_TAKE_PROFIT_BPS: u64 = 300;
pub const MAX_TAKE_PROFIT_BPS: u64 = 10_000;
pub const REENTRY_COOLDOWN_SECS: u64 = 25;
pub const UNWIND_RETRY_COOLDOWN_SECS: u64 = 120;
pub const MAX_WINDOW_UNWIND_LOCKOUT: usize = 2;
pub const MAX_CONCURRENT_ARB_TRANCHES: usize = 2;
pub fn valid_window_key(key: &str, base: &str) -> bool {
    if key == base {
        return true;
    }
    key.strip_prefix(base)
        .and_then(|rest| rest.strip_prefix('#'))
        .and_then(|n| n.parse::<u32>().ok())
        .is_some_and(|n| (2..=100).contains(&n))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TakeProfitPolicy {
    pub enabled: bool,
    pub bps: u64,
}
impl Default for TakeProfitPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            bps: DEFAULT_TAKE_PROFIT_BPS,
        }
    }
}
impl TakeProfitPolicy {
    pub fn meets(self, total: u64, net: i128) -> bool {
        self.enabled
            && self.bps > 0
            && self.bps <= MAX_TAKE_PROFIT_BPS
            && total > 0
            && net > 0
            && net * 10_000 >= i128::from(total) * i128::from(self.bps)
    }
}

pub const DEFAULT_REBALANCE_THRESHOLD_PCT: u64 = 70;
const USDC_GAS_FEE_MICRO: u64 = 100_000; // $0.10 estimated on-chain USDC gas
const USDC_PM_DEPOSIT_BPS: u64 = 5; // 0.05% Polymarket US stablecoin deposit fee
const CARD_DEPOSIT_BPS: u64 = 200; // 2.00% debit/card deposit fee

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum RebalanceRail {
    #[default]
    Usdc,
    Ach,
    Card,
}
impl RebalanceRail {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Usdc => "usdc",
            Self::Ach => "ach",
            Self::Card => "card",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Usdc => "USDC (0.05% PM + $0.10 gas)",
            Self::Ach => "ACH ($0)",
            Self::Card => "Card (2.00%)",
        }
    }
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "usdc" | "crypto" => Ok(Self::Usdc),
            "ach" | "bank" => Ok(Self::Ach),
            "card" | "debit" => Ok(Self::Card),
            _ => anyhow::bail!("Rebalance rail must be usdc, ach, or card"),
        }
    }
    pub fn fee_micro(self, amount: u64, to_poly: bool) -> u64 {
        match self {
            Self::Usdc => {
                let pct = if to_poly {
                    ((u128::from(amount) * u128::from(USDC_PM_DEPOSIT_BPS)) / 10_000) as u64
                } else {
                    0
                };
                pct.saturating_add(USDC_GAS_FEE_MICRO)
            }
            Self::Ach => 0,
            Self::Card => ((u128::from(amount) * u128::from(CARD_DEPOSIT_BPS)) / 10_000) as u64,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RebalancePolicy {
    pub enabled: bool,
    pub threshold_pct: u64,
    pub rail: RebalanceRail,
}
impl Default for RebalancePolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold_pct: DEFAULT_REBALANCE_THRESHOLD_PCT,
            rail: RebalanceRail::Usdc,
        }
    }
}
impl RebalancePolicy {
    pub fn validate(self) -> Result<()> {
        ensure!(
            (55..=95).contains(&self.threshold_pct),
            "Rebalance threshold must be between 55% and 95%"
        );
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct RebalanceRecord {
    pub time: u64,
    pub from_kalshi: bool,
    pub amount: u64,
    pub fee: u64,
    pub rail: RebalanceRail,
}

// Arrays are always [Kalshi, Polymarket]. Proceeds are net of sale fees.
#[derive(Clone, Copy, Debug, Default)]
pub struct Execution {
    pub filled: [u64; 2],
    pub left: [u64; 2],
    pub proceeds: [u64; 2],
    pub fees: [u64; 2],
    pub slip: i64,
}
impl Execution {
    pub fn full(q: u64) -> Self {
        Self {
            filled: [q; 2],
            left: [q; 2],
            ..Default::default()
        }
    }
    pub fn json(self) -> Value {
        json!({"filled":self.filled,"left":self.left,"proceeds":self.proceeds,"fees":self.fees,"slip":self.slip})
    }
    fn parse(v: &Value) -> Result<Self> {
        let arr = |k: &str| -> Result<[u64; 2]> {
            Ok([
                v[k][0].as_u64().context("missing Kalshi execution")?,
                v[k][1].as_u64().context("missing Poly execution")?,
            ])
        };
        Ok(Self {
            filled: arr("filled")?,
            left: arr("left")?,
            proceeds: arr("proceeds")?,
            fees: arr("fees")?,
            slip: v["slip"].as_i64().context("missing slippage")?,
        })
    }
    fn validate(self, q: u64) -> Result<()> {
        ensure!(
            self.filled != [0, 0] && self.slip.unsigned_abs() <= 5000 * ONE,
            "invalid fill"
        );
        for i in 0..2 {
            ensure!(
                self.filled[i] <= q
                    && self.left[i] <= self.filled[i]
                    && self.proceeds[i]
                        .checked_add(self.fees[i])
                        .is_some_and(|g| g <= (self.filled[i] - self.left[i]) * ONE),
                "invalid execution amounts"
            );
        }
        Ok(())
    }
}
#[derive(Clone, Debug)]
pub struct Trade {
    pub exec: Execution,
    pub key: String,
    pub asset: String,
    pub route: String,
    pub kalshi_id: String,
    pub poly_id: String,
    pub kalshi_side_yes: bool,
    pub poly_side_yes: bool,
    pub kmult: u64,
    pub opened: u64,
    pub window_start: u64,
    pub matures: u64,
    pub qty: u64,
    pub kalshi_cost: u64,
    pub poly_cost: u64,
    pub kalshi_fee: u64,
    pub poly_fee: u64,
    pub kalshi_reserve: u64,
    pub poly_reserve: u64,
}
impl Trade {
    pub fn impaired(&self) -> bool {
        self.exec.left != [self.qty; 2]
    }
    fn basis(&self, i: usize) -> u64 {
        let paid = if i == 0 {
            self.kalshi_total()
        } else {
            self.poly_total()
        };
        paid * self.exec.left[i] / self.exec.filled[i].max(1)
    }
    fn locked_basis(&self) -> u64 {
        let raw = self.basis(0) + self.basis(1);
        if self.impaired() {
            let recovered = self.exec.proceeds[0].saturating_add(self.exec.proceeds[1]);
            raw.min(self.total().saturating_sub(recovered))
        } else {
            raw
        }
    }
    fn venue_locked_basis(&self) -> (u64, u64) {
        let (b0, b1) = (self.basis(0), self.basis(1));
        if !self.impaired() {
            return (b0, b1);
        }
        let target = self.locked_basis();
        let raw = b0 + b1;
        if raw == 0 || target >= raw {
            return (b0, b1);
        }
        let k = (u128::from(b0) * u128::from(target) / u128::from(raw)) as u64;
        (k, target.saturating_sub(k))
    }
    fn kalshi_total(&self) -> u64 {
        self.kalshi_cost + self.kalshi_fee + self.kalshi_reserve
    }
    fn poly_total(&self) -> u64 {
        self.poly_cost + self.poly_fee + self.poly_reserve
    }
    pub fn total(&self) -> u64 {
        self.kalshi_total() + self.poly_total()
    }
    pub fn payout(&self) -> u64 {
        self.qty * ONE
    }
    pub fn estimated_settlement_net(&self) -> i128 {
        i128::from(self.payout()) - i128::from(self.total())
    }
    pub fn meets_arb_tp(&self, policy: TakeProfitPolicy, net: i128) -> bool {
        policy.meets(self.total(), net) && net >= self.estimated_settlement_net()
    }
    fn cost(&self) -> u64 {
        self.kalshi_cost + self.poly_cost
    }
    fn fees(&self) -> u64 {
        self.kalshi_fee + self.poly_fee
    }
    fn reserve(&self) -> u64 {
        self.kalshi_reserve + self.poly_reserve
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            markets::Asset::from_name(&self.asset).is_some()
                && valid_window_key(&self.key, &format!("{}:{}", self.asset, self.window_start)),
            "invalid asset/window key"
        );
        ensure!(
            markets::valid_id(&self.kalshi_id)
                && markets::valid_id(&self.poly_id)
                && !self.route.contains("UNVERIFIED")
                && self.kmult > 0
                && self.kmult <= 10_000,
            "unreviewed or invalid trade identity"
        );
        ensure!(
            self.window_start % 900 == 0
                && self.window_start <= self.opened
                && self.opened < self.window_start.saturating_add(900)
                && self.matures == self.window_start.saturating_add(900 + SETTLEMENT_DELAY),
            "invalid paper maturity"
        );
        ensure!(
            (1..=1000).contains(&self.qty)
                && [
                    self.kalshi_cost,
                    self.poly_cost,
                    self.kalshi_fee,
                    self.poly_fee,
                    self.kalshi_reserve,
                    self.poly_reserve
                ]
                .iter()
                .all(|x| *x <= 1000 * ONE),
            "invalid trade amounts"
        );
        self.exec.validate(self.qty)?;
        for (i, cost) in [self.kalshi_cost, self.poly_cost].into_iter().enumerate() {
            ensure!(
                cost <= self.exec.filled[i] * ONE && (cost > 0) == (self.exec.filled[i] > 0),
                "invalid filled cost"
            );
        }
        ensure!(
            self.impaired() || i128::from(self.payout()) - i128::from(self.total()) >= MIN_NET,
            "nonprofitable estimate"
        );
        Ok(())
    }
}
#[derive(Clone, Debug)]
enum Event {
    Reduce {
        key: String,
        time: u64,
        exec: Execution,
    },
    TakeProfitPolicy {
        enabled: bool,
        bps: u64,
    },
    TakeProfit {
        key: String,
        time: u64,
        first_observed: u64,
        slip: i64,
        first_net: u64,
        bps: u64,
        kalshi_gross: u64,
        kalshi_fee: u64,
        poly_gross: u64,
        poly_fee: u64,
    },
    Reset {
        time: u64,
        starting: u64,
    },
    Open {
        trade: Trade,
    },
    Settle {
        key: String,
        time: u64,
        kalshi_yes: bool,
        poly_yes: bool,
    },
    BondPolicy {
        policy: BondPolicy,
    },
    BondOpen {
        bond: Bond,
    },
    BondSettle {
        key: String,
        time: u64,
        outcome_yes: bool,
    },
    ArbPolicy {
        enabled: bool,
    },
    Runtime {
        secs: u64,
    },
    RebalancePolicy {
        policy: RebalancePolicy,
    },
    Rebalance {
        time: u64,
        from_kalshi: bool,
        amount: u64,
        fee: u64,
        rail: RebalanceRail,
    },
    LeadOpen {
        trade: LeadTrade,
    },
    LeadSettle {
        key: String,
        time: u64,
        outcome_yes: bool,
    },
    LeadPolicy {
        enabled: bool,
    },
    LeadTakeProfit {
        key: String,
        time: u64,
        gross: u64,
        fee: u64,
        bps: u64,
    },
    LeadStopLoss {
        key: String,
        time: u64,
        gross: u64,
        fee: u64,
        bps: u64,
    },
}
impl Event {
    fn to_json(&self) -> Value {
        match self {
            Self::Reduce { key, time, exec } => {
                json!({"kind":"reduce","key":key,"time":time,"exec":exec.json()})
            }
            Self::TakeProfitPolicy { enabled, bps } => {
                json!({"kind":"take_profit_policy","enabled":enabled,"bps":bps})
            }
            Self::TakeProfit {
                key,
                time,
                first_observed,
                slip,
                first_net,
                bps,
                kalshi_gross,
                kalshi_fee,
                poly_gross,
                poly_fee,
            } => {
                json!({"kind":"take_profit","slip":slip,"key":key,"time":time,"first_observed":first_observed,"first_net":first_net,"bps":bps,
                    "kalshi_gross":kalshi_gross,"kalshi_fee":kalshi_fee,"poly_gross":poly_gross,"poly_fee":poly_fee})
            }
            Self::Reset { time, starting } => {
                json!({"kind":"reset","time":time,"starting":starting})
            }
            Self::Open { trade: t } => {
                json!({"kind":"execution_open","trade":{"exec":t.exec.json(),
                    "key":t.key,"asset":t.asset,"route":t.route,"kalshi_id":t.kalshi_id,"poly_id":t.poly_id,
                    "kalshi_side_yes":t.kalshi_side_yes,"poly_side_yes":t.poly_side_yes,"kmult":t.kmult,"opened":t.opened,
                    "window_start":t.window_start,"matures":t.matures,"qty":t.qty,"kalshi_cost":t.kalshi_cost,"poly_cost":t.poly_cost,
                    "kalshi_fee":t.kalshi_fee,"poly_fee":t.poly_fee,"kalshi_reserve":t.kalshi_reserve,"poly_reserve":t.poly_reserve
                }})
            }
            Self::Settle {
                key,
                time,
                kalshi_yes,
                poly_yes,
            } => {
                json!({"kind":"settle","key":key,"time":time,"kalshi_yes":kalshi_yes,"poly_yes":poly_yes})
            }
            Self::BondPolicy { policy } => json!({
                "kind":"bond_policy",
                "enabled":policy.enabled,
                "window_secs":policy.window_secs,
                "min_price":policy.min_price,
                "max_price":policy.max_price,
                "max_poly_alloc_pct":policy.max_poly_alloc_pct,
                "min_move_bps":policy.min_move_bps,
                "early_tier_enabled":policy.early_tier_enabled
            }),
            Self::BondOpen { bond: b } => json!({"kind":"bond_open","bond":{
                "key":b.key,"venue":if b.venue == Venue::Kalshi {"kalshi"} else {"poly"},
                "asset":b.asset,"market_id":b.market_id,"side_yes":b.side_yes,
                "opened":b.opened,"secs_left":b.secs_left,"window_start":b.window_start,
                "matures":b.matures,"qty":b.qty,"cost":b.cost,"fee":b.fee,
                "spot_move_bps":b.spot_move_bps,"tier":b.tier
            }}),
            Self::BondSettle {
                key,
                time,
                outcome_yes,
            } => json!({
                "kind":"bond_settle",
                "key":key,
                "time":time,
                "outcome_yes":outcome_yes
            }),
            Self::ArbPolicy { enabled } => json!({
                "kind":"arb_policy",
                "enabled":enabled
            }),
            Self::Runtime { secs } => json!({
                "kind":"runtime",
                "secs":secs
            }),
            Self::RebalancePolicy { policy } => json!({
                "kind":"rebalance_policy",
                "enabled":policy.enabled,
                "threshold_pct":policy.threshold_pct,
                "rail":policy.rail.as_str()
            }),
            Self::Rebalance {
                time,
                from_kalshi,
                amount,
                fee,
                rail,
            } => json!({
                "kind":"rebalance",
                "time":time,
                "from_kalshi":from_kalshi,
                "amount":amount,
                "fee":fee,
                "rail":rail.as_str()
            }),
            Self::LeadOpen { trade } => json!({
                "kind":"lead_open",
                "trade":trade.to_json()
            }),
            Self::LeadSettle {
                key,
                time,
                outcome_yes,
            } => json!({
                "kind":"lead_settle",
                "key":key,
                "time":time,
                "outcome_yes":outcome_yes
            }),
            Self::LeadPolicy { enabled } => json!({
                "kind":"lead_policy",
                "enabled":enabled
            }),
            Self::LeadTakeProfit {
                key,
                time,
                gross,
                fee,
                bps,
            } => json!({
                "kind":"lead_take_profit",
                "key":key,
                "time":time,
                "gross":gross,
                "fee":fee,
                "bps":bps
            }),
            Self::LeadStopLoss {
                key,
                time,
                gross,
                fee,
                bps,
            } => json!({
                "kind":"lead_stop_loss",
                "key":key,
                "time":time,
                "gross":gross,
                "fee":fee,
                "bps":bps
            }),
        }
    }
    fn from_json(v: Value) -> Result<Self> {
        fn n(v: &Value, k: &str) -> Result<u64> {
            v[k].as_u64()
                .with_context(|| format!("invalid journal field {k}"))
        }
        fn s(v: &Value, k: &str) -> Result<String> {
            v[k].as_str()
                .map(str::to_owned)
                .with_context(|| format!("invalid journal field {k}"))
        }
        fn b(v: &Value, k: &str) -> Result<bool> {
            v[k].as_bool()
                .with_context(|| format!("invalid journal field {k}"))
        }
        match v["kind"].as_str() {
            Some("reduce") => Ok(Self::Reduce {
                key: s(&v, "key")?,
                time: n(&v, "time")?,
                exec: Execution::parse(&v["exec"])?,
            }),
            Some("take_profit_policy") => Ok(Self::TakeProfitPolicy {
                enabled: b(&v, "enabled")?,
                bps: n(&v, "bps")?,
            }),
            Some("arb_policy") => Ok(Self::ArbPolicy {
                enabled: b(&v, "enabled")?,
            }),
            Some("runtime") => Ok(Self::Runtime {
                secs: n(&v, "secs")?,
            }),
            Some("take_profit") => Ok(Self::TakeProfit {
                slip: v["slip"].as_i64().unwrap_or_default(),
                key: s(&v, "key")?,
                time: n(&v, "time")?,
                first_observed: n(&v, "first_observed")?,
                first_net: n(&v, "first_net")?,
                bps: n(&v, "bps")?,
                kalshi_gross: n(&v, "kalshi_gross")?,
                kalshi_fee: n(&v, "kalshi_fee")?,
                poly_gross: n(&v, "poly_gross")?,
                poly_fee: n(&v, "poly_fee")?,
            }),
            Some("reset") => Ok(Self::Reset {
                time: n(&v, "time")?,
                starting: n(&v, "starting")?,
            }),
            Some("open" | "execution_open") => {
                let t = &v["trade"];
                Ok(Self::Open {
                    trade: Trade {
                        exec: if v["kind"] == "open" {
                            Execution::full(n(t, "qty")?)
                        } else {
                            Execution::parse(&t["exec"])?
                        },
                        key: s(t, "key")?,
                        asset: s(t, "asset")?,
                        route: s(t, "route")?,
                        kalshi_id: s(t, "kalshi_id")?,
                        poly_id: s(t, "poly_id")?,
                        kalshi_side_yes: b(t, "kalshi_side_yes")?,
                        poly_side_yes: b(t, "poly_side_yes")?,
                        kmult: n(t, "kmult")?,
                        opened: n(t, "opened")?,
                        window_start: n(t, "window_start")?,
                        matures: n(t, "matures")?,
                        qty: n(t, "qty")?,
                        kalshi_cost: n(t, "kalshi_cost")?,
                        poly_cost: n(t, "poly_cost")?,
                        kalshi_fee: n(t, "kalshi_fee")?,
                        poly_fee: n(t, "poly_fee")?,
                        kalshi_reserve: n(t, "kalshi_reserve")?,
                        poly_reserve: n(t, "poly_reserve")?,
                    },
                })
            }
            Some("settle") => Ok(Self::Settle {
                key: s(&v, "key")?,
                time: n(&v, "time")?,
                kalshi_yes: b(&v, "kalshi_yes")?,
                poly_yes: b(&v, "poly_yes")?,
            }),
            Some("bond_policy") => Ok(Self::BondPolicy {
                policy: BondPolicy {
                    enabled: b(&v, "enabled")?,
                    window_secs: n(&v, "window_secs")?,
                    min_price: n(&v, "min_price")?,
                    max_price: n(&v, "max_price")?,
                    max_poly_alloc_pct: v
                        .get("max_poly_alloc_pct")
                        .and_then(Value::as_u64)
                        .unwrap_or(bonding::DEFAULT_MAX_POLY_ALLOC_PCT),
                    min_move_bps: v
                        .get("min_move_bps")
                        .and_then(Value::as_u64)
                        .unwrap_or(bonding::DEFAULT_MIN_MOVE_BPS),
                    early_tier_enabled: v
                        .get("early_tier_enabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(bonding::DEFAULT_EARLY_TIER_ENABLED),
                },
            }),
            Some("bond_open") => {
                let bd = &v["bond"];
                let key = s(bd, "key")?;
                let venue = match bd.get("venue").and_then(Value::as_str) {
                    Some("kalshi") | Some("Kalshi") => Venue::Kalshi,
                    Some("poly") | Some("Polymarket US") => Venue::Poly,
                    _ if key.starts_with("K15M:") => Venue::Kalshi,
                    _ => Venue::Poly,
                };
                Ok(Self::BondOpen {
                    bond: Bond {
                        key,
                        venue,
                        asset: s(bd, "asset")?,
                        market_id: s(bd, "market_id")?,
                        side_yes: b(bd, "side_yes")?,
                        opened: n(bd, "opened")?,
                        secs_left: n(bd, "secs_left")?,
                        window_start: n(bd, "window_start")?,
                        matures: n(bd, "matures")?,
                        qty: n(bd, "qty")?,
                        cost: n(bd, "cost")?,
                        fee: n(bd, "fee")?,
                        spot_move_bps: bd.get("spot_move_bps").and_then(Value::as_i64),
                        tier: bd
                            .get("tier")
                            .and_then(Value::as_u64)
                            .map(|t| t as u8)
                            .unwrap_or(2),
                    },
                })
            }
            Some("bond_settle") => Ok(Self::BondSettle {
                key: s(&v, "key")?,
                time: n(&v, "time")?,
                outcome_yes: b(&v, "outcome_yes")?,
            }),
            Some("rebalance_policy") => Ok(Self::RebalancePolicy {
                policy: RebalancePolicy {
                    enabled: b(&v, "enabled")?,
                    threshold_pct: n(&v, "threshold_pct")?,
                    rail: v
                        .get("rail")
                        .and_then(Value::as_str)
                        .map(RebalanceRail::parse)
                        .transpose()?
                        .unwrap_or(RebalanceRail::Usdc),
                },
            }),
            Some("rebalance") => Ok(Self::Rebalance {
                time: n(&v, "time")?,
                from_kalshi: b(&v, "from_kalshi")?,
                amount: n(&v, "amount")?,
                fee: n(&v, "fee")?,
                rail: v
                    .get("rail")
                    .and_then(Value::as_str)
                    .map(RebalanceRail::parse)
                    .transpose()?
                    .unwrap_or(RebalanceRail::Usdc),
            }),
            Some("lead_open") => Ok(Self::LeadOpen {
                trade: LeadTrade::from_json(&v["trade"])?,
            }),
            Some("lead_settle") => Ok(Self::LeadSettle {
                key: s(&v, "key")?,
                time: n(&v, "time")?,
                outcome_yes: b(&v, "outcome_yes")?,
            }),
            Some("lead_policy") => Ok(Self::LeadPolicy {
                enabled: b(&v, "enabled")?,
            }),
            Some("lead_take_profit") => Ok(Self::LeadTakeProfit {
                key: s(&v, "key")?,
                time: n(&v, "time")?,
                gross: n(&v, "gross")?,
                fee: n(&v, "fee")?,
                bps: n(&v, "bps")?,
            }),
            Some("lead_stop_loss") => Ok(Self::LeadStopLoss {
                key: s(&v, "key")?,
                time: n(&v, "time")?,
                gross: n(&v, "gross")?,
                fee: n(&v, "fee")?,
                bps: n(&v, "bps")?,
            }),
            _ => anyhow::bail!("unknown v2 journal event"),
        }
    }
}
#[derive(Clone)]
struct SettledTrade {
    trade: Trade,
    closed: u64,
    kalshi_payout: u64,
    poly_payout: u64,
    source: &'static str,
    exit_fee: u64,
    target_bps: Option<u64>,
}
#[derive(Clone, Default)]
struct State {
    starting: u64,
    kalshi_cash: u64,
    poly_cash: u64,
    open: Vec<Trade>,
    settled: Vec<SettledTrade>,
    bonds_open: Vec<Bond>,
    bonds_settled: Vec<SettledBond>,
    leads_open: Vec<LeadTrade>,
    leads_settled: Vec<SettledLead>,
    history: Vec<(u64, u64)>,
    take_profit: TakeProfitPolicy,
    bond_policy: BondPolicy,
    rebalance_policy: RebalancePolicy,
    rebalances: Vec<RebalanceRecord>,
    arb_disabled: bool,
    lead_disabled: bool,
    run_secs: u64,
}
impl State {
    fn bonds_locked_by_venue(&self) -> (u64, u64) {
        let k: u64 = self
            .bonds_open
            .iter()
            .filter(|b| b.venue == Venue::Kalshi)
            .map(Bond::total)
            .sum();
        let p: u64 = self
            .bonds_open
            .iter()
            .filter(|b| b.venue == Venue::Poly)
            .map(Bond::total)
            .sum();
        (k, p)
    }
    fn bonds_locked(&self) -> u64 {
        let (k, p) = self.bonds_locked_by_venue();
        k + p
    }
    fn leads_locked_by_venue(&self) -> (u64, u64) {
        let k: u64 = self
            .leads_open
            .iter()
            .filter(|l| l.venue == Venue::Kalshi)
            .map(LeadTrade::total)
            .sum();
        let p: u64 = self
            .leads_open
            .iter()
            .filter(|l| l.venue == Venue::Poly)
            .map(LeadTrade::total)
            .sum();
        (k, p)
    }
    fn leads_locked(&self) -> u64 {
        let (k, p) = self.leads_locked_by_venue();
        k + p
    }
    fn arb_locked(&self) -> u64 {
        self.open.iter().map(Trade::locked_basis).sum::<u64>()
    }
    fn venue_locked(&self) -> (u64, u64) {
        let (kl, pl) = self.leads_locked_by_venue();
        let (kb, pb) = self.bonds_locked_by_venue();
        let (ka, pa) = self.open.iter().fold((0u64, 0u64), |(ak, ap), t| {
            let (tk, tp) = t.venue_locked_basis();
            (ak + tk, ap + tp)
        });
        (ka + kb + kl, pa + pb + pl)
    }
    fn locked(&self) -> u64 {
        self.arb_locked() + self.bonds_locked() + self.leads_locked()
    }
    fn cash(&self) -> u64 {
        self.kalshi_cash + self.poly_cash
    }
    fn equity(&self) -> u64 {
        self.cash() + self.locked()
    }
    fn venue_totals(&self) -> (u64, u64) {
        let (k_locked, p_locked) = self.venue_locked();
        (
            self.kalshi_cash.saturating_add(k_locked),
            self.poly_cash.saturating_add(p_locked),
        )
    }
    fn venue_pcts(&self) -> (f64, f64) {
        let (k, p) = self.venue_totals();
        let total = k.saturating_add(p);
        if total == 0 {
            (50.0, 50.0)
        } else {
            let kp = k as f64 / total as f64 * 100.0;
            (kp, 100.0 - kp)
        }
    }
    fn needs_rebalance(&self) -> bool {
        if !self.rebalance_policy.enabled {
            return false;
        }
        let (k, p) = self.venue_totals();
        let total = u128::from(k) + u128::from(p);
        if total == 0 {
            return false;
        }
        let thresh = u128::from(self.rebalance_policy.threshold_pct);
        u128::from(k) * 100 >= total * thresh || u128::from(p) * 100 >= total * thresh
    }
    fn rebalance_ready(&self) -> bool {
        self.needs_rebalance()
            && self.open.is_empty()
            && self.bonds_open.is_empty()
            && self.leads_open.is_empty()
    }
    fn seen(&self, key: &str) -> bool {
        self.open.iter().any(|t| t.key == key) || self.settled.iter().any(|s| s.trade.key == key)
    }
    fn seen_bond(&self, key: &str) -> bool {
        self.bonds_open.iter().any(|b| b.key == key)
            || self.bonds_settled.iter().any(|s| s.bond.key == key)
    }
    fn seen_lead(&self, key: &str) -> bool {
        self.leads_open.iter().any(|l| l.key == key)
            || self.leads_settled.iter().any(|s| s.trade.key == key)
    }
    // Validate on a small working state; settled records and chart history are
    // immutable for non-reset events and need not be cloned for each commit.
    fn validate_event(&self, event: &Event) -> Result<()> {
        if let Event::Open { trade } = event {
            ensure!(!self.seen(&trade.key), "duplicate or uninitialized trade");
        }
        if let Event::BondOpen { bond } = event {
            ensure!(
                !self.seen_bond(&bond.key),
                "duplicate or uninitialized bond"
            );
        }
        if let Event::LeadOpen { trade } = event {
            ensure!(
                !self.seen_lead(&trade.key),
                "duplicate or uninitialized lead trade"
            );
        }
        let mut probe = Self {
            starting: self.starting,
            kalshi_cash: self.kalshi_cash,
            poly_cash: self.poly_cash,
            open: self.open.clone(),
            bonds_open: self.bonds_open.clone(),
            leads_open: self.leads_open.clone(),
            take_profit: self.take_profit,
            bond_policy: self.bond_policy,
            rebalance_policy: self.rebalance_policy,
            arb_disabled: self.arb_disabled,
            lead_disabled: self.lead_disabled,
            run_secs: self.run_secs,
            ..Default::default()
        };
        probe.apply(event)
    }
    fn apply(&mut self, event: &Event) -> Result<()> {
        match event {
            Event::Reduce { key, time, exec } => {
                let i = self
                    .open
                    .iter()
                    .position(|t| &t.key == key)
                    .context("missing trade")?;
                let t = &mut self.open[i];
                exec.validate(t.qty)?;
                ensure!(
                    !t.impaired()
                        && exec.filled == [t.qty; 2]
                        && exec.left != exec.filled
                        && *time > t.opened
                        && *time < t.window_start + 900,
                    "invalid exit fill"
                );
                t.exec = *exec;
                self.kalshi_cash += exec.proceeds[0];
                self.poly_cash += exec.proceeds[1];
                if exec.left == [0, 0] {
                    let trade = self.open.remove(i);
                    self.settled.push(SettledTrade {
                        trade,
                        closed: *time,
                        kalshi_payout: exec.proceeds[0],
                        poly_payout: exec.proceeds[1],
                        exit_fee: exec.fees.iter().sum(),
                        target_bps: None,
                        source: "EXECUTION_EXIT",
                    });
                }
                self.history.push((*time, self.equity()));
            }
            Event::TakeProfitPolicy { enabled, bps } => {
                ensure!(
                    (1..=MAX_TAKE_PROFIT_BPS).contains(bps),
                    "take-profit target must be 0.01% to 100%"
                );
                self.take_profit = TakeProfitPolicy {
                    enabled: *enabled,
                    bps: *bps,
                };
            }
            Event::ArbPolicy { enabled } => {
                self.arb_disabled = !*enabled;
            }
            Event::LeadPolicy { enabled } => {
                self.lead_disabled = !*enabled;
            }
            Event::Runtime { secs } => {
                self.run_secs = self.run_secs.saturating_add(*secs);
            }
            Event::RebalancePolicy { policy } => {
                policy.validate()?;
                self.rebalance_policy = *policy;
            }
            Event::Rebalance {
                time,
                from_kalshi,
                amount,
                fee,
                rail,
            } => {
                ensure!(
                    self.starting > 0 && self.open.is_empty() && self.bonds_open.is_empty(),
                    "cannot rebalance with open positions"
                );
                ensure!(
                    *amount > 0 && *fee < *amount,
                    "invalid rebalance amount or fee"
                );
                let credit = amount - fee;
                if *from_kalshi {
                    ensure!(
                        *amount <= self.kalshi_cash,
                        "insufficient Kalshi cash for rebalance"
                    );
                    self.kalshi_cash -= *amount;
                    self.poly_cash = self
                        .poly_cash
                        .checked_add(credit)
                        .context("Polymarket cash overflow")?;
                } else {
                    ensure!(
                        *amount <= self.poly_cash,
                        "insufficient Polymarket cash for rebalance"
                    );
                    self.poly_cash -= *amount;
                    self.kalshi_cash = self
                        .kalshi_cash
                        .checked_add(credit)
                        .context("Kalshi cash overflow")?;
                }
                self.rebalances.push(RebalanceRecord {
                    time: *time,
                    from_kalshi: *from_kalshi,
                    amount: *amount,
                    fee: *fee,
                    rail: *rail,
                });
                self.history.push((*time, self.equity()));
            }
            Event::TakeProfit {
                key,
                time,
                first_observed,
                slip,
                first_net,
                bps,
                kalshi_gross,
                kalshi_fee,
                poly_gross,
                poly_fee,
            } => {
                let i = self
                    .open
                    .iter()
                    .position(|t| &t.key == key)
                    .context("paper position absent")?;
                let t = &self.open[i];
                ensure!(!t.impaired(), "residual cannot exit twice");
                let rebalance_exit = *bps == 0;
                if rebalance_exit {
                    ensure!(
                        self.needs_rebalance(),
                        "rebalance exit without active rebalance"
                    );
                } else {
                    ensure!(
                        self.take_profit.enabled && self.take_profit.bps == *bps,
                        "take-profit policy changed"
                    );
                }
                ensure!(
                    *first_observed >= t.opened
                        && *time > *first_observed
                        && time - first_observed <= 15
                        && *time < t.window_start + 900,
                    "invalid exit confirmation or closed market"
                );
                ensure!(
                    *kalshi_gross <= t.payout()
                        && *poly_gross <= t.payout()
                        && kalshi_fee <= kalshi_gross
                        && poly_fee <= poly_gross,
                    "invalid exit proceeds"
                );
                if rebalance_exit {
                    ensure!(
                        *first_net > 0
                            && i128::from(*first_net)
                                <= i128::from(t.payout()) * 2 - i128::from(t.total()),
                        "first rebalance exit observation not profitable"
                    );
                } else {
                    ensure!(
                        self.take_profit.meets(t.total(), i128::from(*first_net))
                            && i128::from(*first_net)
                                <= i128::from(t.payout()) * 2 - i128::from(t.total()),
                        "first take-profit observation below target"
                    );
                }
                let kp = kalshi_gross - kalshi_fee;
                let pp = poly_gross - poly_fee;
                let net = i128::from(kp) + i128::from(pp) - i128::from(t.total());
                if rebalance_exit {
                    ensure!(net > 0, "rebalance exit not profitable");
                } else {
                    ensure!(
                        self.take_profit.meets(t.total(), net),
                        "take-profit target not met"
                    );
                }
                let next_kalshi_cash = self
                    .kalshi_cash
                    .checked_add(kp)
                    .context("Kalshi cash overflow")?;
                let next_poly_cash = self
                    .poly_cash
                    .checked_add(pp)
                    .context("Polymarket cash overflow")?;
                self.kalshi_cash = next_kalshi_cash;
                self.poly_cash = next_poly_cash;
                let mut t = self.open.remove(i);
                ensure!(slip.unsigned_abs() <= 2000 * ONE, "invalid exit slippage");
                t.exec.slip += slip;
                self.settled.push(SettledTrade {
                    trade: t,
                    closed: *time,
                    kalshi_payout: kp,
                    poly_payout: pp,
                    source: if rebalance_exit {
                        "REBALANCE_EXIT"
                    } else {
                        "TAKE_PROFIT"
                    },
                    exit_fee: kalshi_fee + poly_fee,
                    target_bps: if rebalance_exit { None } else { Some(*bps) },
                });
                self.history.push((*time, self.equity()));
            }
            Event::Reset { time, starting } => {
                ensure!(
                    (ONE..=100_000 * ONE).contains(starting),
                    "invalid starting balance"
                );
                *self = Self {
                    starting: *starting,
                    kalshi_cash: starting / 2,
                    poly_cash: starting - starting / 2,
                    history: vec![(*time, *starting)],
                    take_profit: self.take_profit,
                    bond_policy: self.bond_policy,
                    rebalance_policy: self.rebalance_policy,
                    arb_disabled: self.arb_disabled,
                    lead_disabled: self.lead_disabled,
                    ..Default::default()
                };
            }
            Event::Open { trade: t } => {
                t.validate()?;
                ensure!(
                    self.starting > 0 && !self.seen(&t.key),
                    "duplicate or uninitialized trade"
                );
                ensure!(
                    t.kalshi_total() <= self.kalshi_cash && t.poly_total() <= self.poly_cash,
                    "insufficient per-venue funds"
                );
                self.kalshi_cash -= t.kalshi_total();
                self.poly_cash -= t.poly_total();
                self.kalshi_cash += t.exec.proceeds[0];
                self.poly_cash += t.exec.proceeds[1];
                if t.exec.left == [0, 0] {
                    self.settled.push(SettledTrade {
                        trade: t.clone(),
                        closed: t.opened,
                        kalshi_payout: t.exec.proceeds[0],
                        poly_payout: t.exec.proceeds[1],
                        exit_fee: t.exec.fees.iter().sum(),
                        target_bps: None,
                        source: "HEDGE_UNWIND",
                    });
                } else {
                    self.open.push(t.clone());
                }
                self.history.push((t.opened, self.equity()));
            }
            Event::Settle {
                key,
                time,
                kalshi_yes,
                poly_yes,
            } => {
                let i = self
                    .open
                    .iter()
                    .position(|t| &t.key == key)
                    .context("paper position absent")?;
                ensure!(*time >= self.open[i].matures, "settlement before maturity");
                let t = &self.open[i];
                let kp = if t.kalshi_side_yes == *kalshi_yes {
                    t.exec.left[0] * ONE
                } else {
                    0
                };
                let pp = if t.poly_side_yes == *poly_yes {
                    t.exec.left[1] * ONE
                } else {
                    0
                };
                let next_kalshi_cash = self
                    .kalshi_cash
                    .checked_add(kp)
                    .context("Kalshi cash overflow")?;
                let next_poly_cash = self
                    .poly_cash
                    .checked_add(pp)
                    .context("Polymarket cash overflow")?;
                self.kalshi_cash = next_kalshi_cash;
                self.poly_cash = next_poly_cash;
                let t = self.open.remove(i);
                self.settled.push(SettledTrade {
                    kalshi_payout: kp + t.exec.proceeds[0],
                    poly_payout: pp + t.exec.proceeds[1],
                    exit_fee: t.exec.fees.iter().sum(),
                    trade: t,
                    closed: *time,
                    source: "VENUE_RESULTS",
                    target_bps: None,
                });
                self.history.push((*time, self.equity()));
            }
            Event::BondPolicy { policy } => {
                policy.validate()?;
                self.bond_policy = *policy;
            }
            Event::BondOpen { bond } => {
                bond.validate()?;
                ensure!(
                    self.starting > 0 && !self.seen_bond(&bond.key),
                    "duplicate or uninitialized bond"
                );
                if bond.is_15m() {
                    ensure!(
                        !self
                            .open
                            .iter()
                            .any(|t| t.asset == bond.asset && t.window_start == bond.window_start),
                        "15m arbitrage trade already open for window"
                    );
                }
                let total = bond.total();
                let (kb, pb) = self.bonds_locked_by_venue();
                match bond.venue {
                    Venue::Kalshi => {
                        let avail = self.bond_policy.available_budget(self.kalshi_cash, kb);
                        ensure!(
                            total <= self.kalshi_cash && total <= avail,
                            "Kalshi bonding allocation cap exceeded"
                        );
                        self.kalshi_cash -= total;
                    }
                    Venue::Poly => {
                        let avail = self.bond_policy.available_budget(self.poly_cash, pb);
                        ensure!(
                            total <= self.poly_cash && total <= avail,
                            "bonding allocation cap exceeded"
                        );
                        self.poly_cash -= total;
                    }
                }
                self.bonds_open.push(bond.clone());
                self.history.push((bond.opened, self.equity()));
            }
            Event::BondSettle {
                key,
                time,
                outcome_yes,
            } => {
                let i = self
                    .bonds_open
                    .iter()
                    .position(|b| &b.key == key)
                    .context("open bond absent")?;
                let bond = self.bonds_open.remove(i);
                let payout = if *outcome_yes == bond.side_yes {
                    bond.payout()
                } else {
                    0
                };
                match bond.venue {
                    Venue::Kalshi => {
                        self.kalshi_cash = self
                            .kalshi_cash
                            .checked_add(payout)
                            .context("Kalshi cash overflow")?;
                    }
                    Venue::Poly => {
                        self.poly_cash = self
                            .poly_cash
                            .checked_add(payout)
                            .context("Polymarket cash overflow")?;
                    }
                }
                self.bonds_settled.push(SettledBond {
                    bond,
                    closed: *time,
                    outcome_yes: *outcome_yes,
                    payout,
                });
                self.history.push((*time, self.equity()));
            }
            Event::LeadOpen { trade } => {
                trade.validate()?;
                ensure!(
                    self.starting > 0 && !self.seen_lead(&trade.key),
                    "duplicate or uninitialized lead trade"
                );
                let total = trade.total();
                match trade.venue {
                    Venue::Kalshi => {
                        ensure!(
                            total <= self.kalshi_cash,
                            "insufficient Kalshi cash for lead"
                        );
                        self.kalshi_cash -= total;
                    }
                    Venue::Poly => {
                        ensure!(
                            total <= self.poly_cash,
                            "insufficient Polymarket cash for lead"
                        );
                        self.poly_cash -= total;
                    }
                }
                self.leads_open.push(trade.clone());
                self.history.push((trade.opened, self.equity()));
            }
            Event::LeadSettle {
                key,
                time,
                outcome_yes,
            } => {
                let i = self
                    .leads_open
                    .iter()
                    .position(|l| &l.key == key)
                    .context("open lead trade absent")?;
                let trade = self.leads_open.remove(i);
                let payout = if *outcome_yes == trade.side_yes {
                    trade.est_payout()
                } else {
                    0
                };
                match trade.venue {
                    Venue::Kalshi => {
                        self.kalshi_cash = self
                            .kalshi_cash
                            .checked_add(payout)
                            .context("Kalshi cash overflow")?;
                    }
                    Venue::Poly => {
                        self.poly_cash = self
                            .poly_cash
                            .checked_add(payout)
                            .context("Polymarket cash overflow")?;
                    }
                }
                self.leads_settled.push(SettledLead {
                    trade,
                    closed: *time,
                    outcome_yes: *outcome_yes,
                    payout,
                    source: "LEAD_LAG",
                    exit_fee: 0,
                    target_bps: None,
                });
                self.history.push((*time, self.equity()));
            }
            Event::LeadTakeProfit {
                key,
                time,
                gross,
                fee,
                bps,
            } => {
                let i = self
                    .leads_open
                    .iter()
                    .position(|l| &l.key == key)
                    .context("open lead trade absent")?;
                let trade = self.leads_open.remove(i);
                ensure!(*fee <= *gross, "lead exit fee exceeds gross");
                let payout = *gross - *fee;
                match trade.venue {
                    Venue::Kalshi => {
                        self.kalshi_cash = self
                            .kalshi_cash
                            .checked_add(payout)
                            .context("Kalshi cash overflow")?;
                    }
                    Venue::Poly => {
                        self.poly_cash = self
                            .poly_cash
                            .checked_add(payout)
                            .context("Polymarket cash overflow")?;
                    }
                }
                self.leads_settled.push(SettledLead {
                    trade,
                    closed: *time,
                    outcome_yes: false,
                    payout,
                    source: "TAKE_PROFIT",
                    exit_fee: *fee,
                    target_bps: Some(*bps),
                });
                self.history.push((*time, self.equity()));
            }
            Event::LeadStopLoss {
                key,
                time,
                gross,
                fee,
                bps,
            } => {
                let i = self
                    .leads_open
                    .iter()
                    .position(|l| &l.key == key)
                    .context("open lead trade absent")?;
                let trade = self.leads_open.remove(i);
                ensure!(*fee <= *gross, "lead exit fee exceeds gross");
                let payout = *gross - *fee;
                match trade.venue {
                    Venue::Kalshi => {
                        self.kalshi_cash = self
                            .kalshi_cash
                            .checked_add(payout)
                            .context("Kalshi cash overflow")?;
                    }
                    Venue::Poly => {
                        self.poly_cash = self
                            .poly_cash
                            .checked_add(payout)
                            .context("Polymarket cash overflow")?;
                    }
                }
                self.leads_settled.push(SettledLead {
                    trade,
                    closed: *time,
                    outcome_yes: false,
                    payout,
                    source: "STOP_LOSS",
                    exit_fee: *fee,
                    target_bps: Some(*bps),
                });
                self.history.push((*time, self.equity()));
            }
        }
        Ok(())
    }
}
pub struct Ledger {
    file: File,
    state: State,
    live_marks: HashMap<String, (u64, i128)>,
    run_started_at: u64,
    running: bool,
    faulted: bool,
    legacy_present: bool,
}
impl Ledger {
    pub fn load(root: &Path, starting: u64, time: u64) -> Result<Self> {
        let path = root.join(FILE);
        if let Ok(meta) = fs::symlink_metadata(&path) {
            ensure!(
                meta.file_type().is_file(),
                "paper ledger not a regular file"
            );
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        file.try_lock()
            .context("paper ledger already open; stop the other scanner")?;
        let mut data = String::new();
        file.read_to_string(&mut data)?;
        let mut ledger = Self {
            file,
            state: State::default(),
            live_marks: HashMap::new(),
            run_started_at: time,
            running: true,
            faulted: false,
            legacy_present: root.join("paper-trades.jsonl").is_file(),
        };
        if data.is_empty() {
            ledger.reset(starting, time)?;
        } else {
            ensure!(
                data.ends_with('\n'),
                "incomplete journal; inspect before restarting"
            );
            for line in data.lines() {
                ledger.state.apply(&Event::from_json(
                    serde_json::from_str::<Value>(line).context("invalid v2 journal")?,
                )?)?;
            }
            ensure!(
                ledger.state.starting > 0,
                "journal missing starting balance"
            );
        }
        Ok(ledger)
    }
    fn commit(&mut self, event: Event) -> Result<()> {
        ensure!(
            !self.faulted,
            "paper ledger write failed; restart after inspecting"
        );
        self.state.validate_event(&event)?;
        let mut line = serde_json::to_vec(&event.to_json())?;
        line.push(b'\n');
        let result = (|| -> Result<()> {
            self.file.seek(SeekFrom::End(0))?;
            self.file.write_all(&line)?;
            self.file.sync_data()?;
            Ok(())
        })();
        if result.is_err() {
            self.faulted = true;
        }
        result?;
        if let Err(e) = self.state.apply(&event) {
            self.faulted = true;
            return Err(e).context("durable event could not be applied; restart after inspection");
        }
        Ok(())
    }
    pub fn reset(&mut self, starting: u64, time: u64) -> Result<()> {
        self.commit(Event::Reset { starting, time })?;
        self.live_marks.clear();
        self.run_started_at = time;
        Ok(())
    }
    pub fn active_run_secs(&self, now: u64) -> u64 {
        if self.running {
            self.state
                .run_secs
                .saturating_add(now.saturating_sub(self.run_started_at))
        } else {
            self.state.run_secs
        }
    }
    pub fn set_running(&mut self, running: bool, now: u64) -> Result<()> {
        if self.running && !running {
            let delta = now.saturating_sub(self.run_started_at);
            if delta > 0 {
                self.commit(Event::Runtime { secs: delta })?;
            }
            self.running = false;
        } else if !self.running && running {
            self.run_started_at = now;
            self.running = true;
        }
        Ok(())
    }
    pub fn checkpoint_runtime(&mut self, now: u64) -> Result<()> {
        if !self.running {
            return Ok(());
        }
        let delta = now.saturating_sub(self.run_started_at);
        if delta >= 60 {
            self.commit(Event::Runtime { secs: delta })?;
            self.run_started_at = now;
        }
        Ok(())
    }
    pub fn starting(&self) -> u64 {
        self.state.starting
    }
    pub fn equity(&self) -> u64 {
        self.state.equity()
    }
    #[cfg(test)]
    pub fn cash(&self) -> u64 {
        self.state.cash()
    }
    pub fn cash_by_venue(&self) -> (u64, u64) {
        (self.state.kalshi_cash, self.state.poly_cash)
    }
    /// Caps each 15m arb entry to 30% of available venue cash (with a $5 floor for small accounts)
    /// so a single stale-cache unwind cannot risk the entire venue balance.
    pub fn arb_entry_cash(&self) -> (u64, u64) {
        let cap = |c: u64| (c.saturating_mul(30) / 100).max(5 * ONE).min(c);
        (cap(self.state.kalshi_cash), cap(self.state.poly_cash))
    }
    pub fn seen(&self, key: &str) -> bool {
        self.state.seen(key)
    }
    pub fn arb_window_open_qty(&self, asset: &str, window_start: u64) -> u64 {
        self.state
            .open
            .iter()
            .filter(|t| t.asset == asset && t.window_start == window_start)
            .map(|t| t.qty)
            .sum()
    }
    pub fn next_arb_key(&self, asset: &str, window_start: u64, now: u64) -> Option<String> {
        let mut open_count = 0usize;
        let mut open_qty = 0u64;
        let mut latest_open = 0u64;
        for t in self
            .state
            .open
            .iter()
            .filter(|t| t.asset == asset && t.window_start == window_start)
        {
            open_count += 1;
            open_qty = open_qty.saturating_add(t.qty);
            latest_open = latest_open.max(t.opened);
        }
        if open_count >= MAX_CONCURRENT_ARB_TRANCHES || open_qty >= crate::priority::MAX_ARB_QTY {
            return None;
        }
        if open_count > 0 && now < latest_open.saturating_add(REENTRY_COOLDOWN_SECS) {
            return None;
        }
        let mut settled_count = 0usize;
        let mut unwind_count = 0usize;
        let mut latest_tp_closed = 0u64;
        let mut latest_unwind_closed = 0u64;
        for s in self
            .state
            .settled
            .iter()
            .filter(|s| s.trade.asset == asset && s.trade.window_start == window_start)
        {
            let net = i128::from(s.kalshi_payout) + i128::from(s.poly_payout)
                - i128::from(s.trade.total());
            settled_count += 1;
            if s.source == "TAKE_PROFIT" && net > 0 {
                latest_tp_closed = latest_tp_closed.max(s.closed);
            } else if s.source == "HEDGE_UNWIND" {
                unwind_count += 1;
                latest_unwind_closed = latest_unwind_closed.max(s.closed);
            } else {
                return None;
            }
        }
        if unwind_count >= MAX_WINDOW_UNWIND_LOCKOUT {
            return None;
        }
        if latest_tp_closed > 0 && now < latest_tp_closed.saturating_add(REENTRY_COOLDOWN_SECS) {
            return None;
        }
        if latest_unwind_closed > 0
            && now < latest_unwind_closed.saturating_add(UNWIND_RETRY_COOLDOWN_SECS)
        {
            return None;
        }
        let total = open_count + settled_count;
        if total == 0 {
            return Some(format!("{asset}:{window_start}"));
        }
        Some(format!("{asset}:{window_start}#{}", total + 1))
    }
    pub fn open_trades(&self) -> Vec<Trade> {
        self.state.open.clone()
    }
    pub fn open_due(&self, time: u64) -> Vec<Trade> {
        self.state
            .open
            .iter()
            .filter(|t| t.matures <= time)
            .cloned()
            .collect()
    }
    pub fn remove_mark(&mut self, key: &str) {
        self.live_marks.remove(key);
    }
    pub fn clear_marks(&mut self) {
        self.live_marks.clear();
    }
    pub fn update_mark(&mut self, key: String, mark_net: i128) {
        self.live_marks.insert(key, (crate::now(), mark_net));
    }
    pub fn reduce(&mut self, key: &str, time: u64, exec: Execution) -> Result<()> {
        self.commit(Event::Reduce {
            key: key.into(),
            time,
            exec,
        })?;
        self.remove_mark(key);
        Ok(())
    }
    pub fn bond_conflict(&self, asset: &str, start: u64) -> bool {
        self.state
            .bonds_open
            .iter()
            .any(|b| b.is_15m() && b.asset == asset && b.window_start == start)
    }
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        &mut self,
        key: String,
        asset: String,
        route: String,
        kalshi_id: String,
        poly_id: String,
        kalshi_side_yes: bool,
        poly_side_yes: bool,
        kmult: u64,
        opened: u64,
        window_end: u64,
        e: Estimate,
        reverse: bool,
        exec: Execution,
    ) -> Result<bool> {
        if self.seen(&key)
            || self.bond_conflict(&asset, window_end.saturating_sub(900))
            || (exec.left == [e.qty; 2] && e.net < MIN_NET)
            || opened >= window_end
        {
            return Ok(false);
        }
        let first = (e.yes_cost, e.yes_fee, e.buffer / 2);
        let second = (e.no_cost, e.no_fee, e.buffer - e.buffer / 2);
        let (k, p) = if reverse {
            (second, first)
        } else {
            (first, second)
        };
        let trade = Trade {
            exec,
            key,
            asset,
            route,
            kalshi_id,
            poly_id,
            kalshi_side_yes,
            poly_side_yes,
            kmult,
            opened,
            window_start: window_end.checked_sub(900).context("window underflow")?,
            matures: window_end.saturating_add(SETTLEMENT_DELAY),
            qty: e.qty,
            kalshi_cost: k.0,
            poly_cost: p.0,
            kalshi_fee: k.1,
            poly_fee: p.1,
            kalshi_reserve: if exec.filled == [e.qty; 2] {
                k.2
            } else {
                exec.filled[0] * crate::PAIR_RESERVE / 2
            },
            poly_reserve: if exec.filled == [e.qty; 2] {
                p.2
            } else {
                exec.filled[1] * crate::PAIR_RESERVE / 2
            },
        };
        if trade.kalshi_total() > self.state.kalshi_cash
            || trade.poly_total() > self.state.poly_cash
        {
            return Ok(false);
        }
        self.commit(Event::Open { trade })?;
        Ok(true)
    }
    pub fn settle_one(
        &mut self,
        key: &str,
        time: u64,
        kalshi_yes: bool,
        poly_yes: bool,
    ) -> Result<()> {
        self.commit(Event::Settle {
            key: key.to_owned(),
            time,
            kalshi_yes,
            poly_yes,
        })?;
        self.live_marks.remove(key);
        Ok(())
    }
    pub fn take_profit_policy(&self) -> TakeProfitPolicy {
        self.state.take_profit
    }
    pub fn set_take_profit(&mut self, enabled: bool, bps: u64) -> Result<()> {
        self.commit(Event::TakeProfitPolicy { enabled, bps })
    }
    pub fn arb_enabled(&self) -> bool {
        !self.state.arb_disabled
    }
    pub fn set_arb_enabled(&mut self, enabled: bool) -> Result<()> {
        self.commit(Event::ArbPolicy { enabled })
    }
    pub fn lead_enabled(&self) -> bool {
        !self.state.lead_disabled
    }
    pub fn set_lead_enabled(&mut self, enabled: bool) -> Result<()> {
        self.commit(Event::LeadPolicy { enabled })
    }
    pub fn bond_policy(&self) -> BondPolicy {
        self.state.bond_policy
    }
    pub fn set_bond_policy(&mut self, policy: BondPolicy) -> Result<()> {
        policy.validate()?;
        self.commit(Event::BondPolicy { policy })
    }
    pub fn seen_bond(&self, key: &str) -> bool {
        self.state.seen_bond(key)
    }
    pub fn has_open_arb_for_window(&self, asset: &str, window_start: u64) -> bool {
        self.state
            .open
            .iter()
            .any(|t| t.asset == asset && t.window_start == window_start)
    }
    pub fn bonds_locked_by_venue(&self) -> (u64, u64) {
        self.state.bonds_locked_by_venue()
    }
    pub fn open_bond(&mut self, bond: Bond) -> Result<()> {
        self.commit(Event::BondOpen { bond })
    }
    pub fn open_bonds_due(&self, time: u64) -> Vec<Bond> {
        self.state
            .bonds_open
            .iter()
            .filter(|b| b.matures <= time)
            .cloned()
            .collect()
    }
    pub fn settle_bond(
        &mut self,
        key: &str,
        time: u64,
        outcome_yes: bool,
    ) -> Result<Option<SettledBond>> {
        self.commit(Event::BondSettle {
            key: key.to_owned(),
            time,
            outcome_yes,
        })?;
        Ok(self.state.bonds_settled.last().cloned())
    }
    #[allow(dead_code)]
    pub fn seen_lead(&self, key: &str) -> bool {
        self.state.seen_lead(key)
    }
    #[allow(dead_code)]
    pub fn has_lead_for_window(&self, asset: &str, window_start: u64) -> bool {
        self.state
            .leads_open
            .iter()
            .any(|l| l.asset == asset && l.window_start == window_start)
            || self
                .state
                .leads_settled
                .iter()
                .any(|s| s.trade.asset == asset && s.trade.window_start == window_start)
    }
    pub fn can_enter_lead_window(&self, asset: &str, window_start: u64, now: u64) -> bool {
        self.next_lead_key(Venue::Poly, asset, window_start, now)
            .is_some()
    }
    pub fn next_lead_key(
        &self,
        venue: Venue,
        asset: &str,
        window_start: u64,
        now: u64,
    ) -> Option<String> {
        if self
            .state
            .leads_open
            .iter()
            .any(|l| l.asset == asset && l.window_start == window_start)
        {
            return None;
        }
        let mut count = 0usize;
        let mut latest_closed = 0u64;
        for s in self
            .state
            .leads_settled
            .iter()
            .filter(|s| s.trade.asset == asset && s.trade.window_start == window_start)
        {
            if s.source != "TAKE_PROFIT" || s.net() <= 0 {
                return None;
            }
            count += 1;
            latest_closed = latest_closed.max(s.closed);
        }
        let base = crate::leading::lead_key(venue, asset, window_start);
        if count == 0 {
            return Some(base);
        }
        if now < latest_closed.saturating_add(REENTRY_COOLDOWN_SECS) {
            return None;
        }
        Some(format!("{base}#{}", count + 1))
    }
    pub fn open_lead(&mut self, trade: LeadTrade) -> Result<()> {
        self.commit(Event::LeadOpen { trade })
    }
    pub fn open_leads(&self) -> Vec<LeadTrade> {
        self.state.leads_open.clone()
    }
    pub fn open_leads_due(&self, time: u64) -> Vec<LeadTrade> {
        self.state
            .leads_open
            .iter()
            .filter(|l| l.matures <= time)
            .cloned()
            .collect()
    }
    pub fn settle_lead(
        &mut self,
        key: &str,
        time: u64,
        outcome_yes: bool,
    ) -> Result<Option<SettledLead>> {
        self.commit(Event::LeadSettle {
            key: key.to_owned(),
            time,
            outcome_yes,
        })?;
        self.live_marks.remove(key);
        Ok(self.state.leads_settled.last().cloned())
    }
    pub fn take_profit_lead(
        &mut self,
        key: &str,
        time: u64,
        gross: u64,
        fee: u64,
        bps: u64,
    ) -> Result<Option<SettledLead>> {
        self.commit(Event::LeadTakeProfit {
            key: key.to_owned(),
            time,
            gross,
            fee,
            bps,
        })?;
        self.live_marks.remove(key);
        Ok(self.state.leads_settled.last().cloned())
    }
    pub fn stop_loss_lead(
        &mut self,
        key: &str,
        time: u64,
        gross: u64,
        fee: u64,
        bps: u64,
    ) -> Result<Option<SettledLead>> {
        self.commit(Event::LeadStopLoss {
            key: key.to_owned(),
            time,
            gross,
            fee,
            bps,
        })?;
        self.live_marks.remove(key);
        Ok(self.state.leads_settled.last().cloned())
    }
    pub fn take_profit_close(
        &mut self,
        key: &str,
        time: u64,
        first_observed: u64,
        first_net: u64,
        k: markets::ExitQuote,
        p: markets::ExitQuote,
        slip: i64,
    ) -> Result<()> {
        self.commit(Event::TakeProfit {
            slip,
            key: key.into(),
            time,
            first_observed,
            first_net,
            bps: self.state.take_profit.bps,
            kalshi_gross: k.gross,
            kalshi_fee: k.fee,
            poly_gross: p.gross,
            poly_fee: p.fee,
        })?;
        self.live_marks.remove(key);
        Ok(())
    }
    pub fn rebalance_profit_close(
        &mut self,
        key: &str,
        time: u64,
        first_observed: u64,
        first_net: u64,
        k: markets::ExitQuote,
        p: markets::ExitQuote,
        slip: i64,
    ) -> Result<()> {
        self.commit(Event::TakeProfit {
            slip,
            key: key.into(),
            time,
            first_observed,
            first_net,
            bps: 0,
            kalshi_gross: k.gross,
            kalshi_fee: k.fee,
            poly_gross: p.gross,
            poly_fee: p.fee,
        })?;
        self.live_marks.remove(key);
        Ok(())
    }
    pub fn rebalance_policy(&self) -> RebalancePolicy {
        self.state.rebalance_policy
    }
    pub fn set_rebalance_policy(&mut self, policy: RebalancePolicy) -> Result<()> {
        policy.validate()?;
        self.commit(Event::RebalancePolicy { policy })
    }
    pub fn needs_rebalance(&self) -> bool {
        self.state.needs_rebalance()
    }
    pub fn rebalance_ready(&self) -> bool {
        self.state.rebalance_ready()
    }
    pub fn execute_rebalance(&mut self, time: u64) -> Result<Option<RebalanceRecord>> {
        if !self.state.rebalance_ready() {
            return Ok(None);
        }
        let from_kalshi = self.state.kalshi_cash > self.state.poly_cash;
        let amount = self.state.kalshi_cash.abs_diff(self.state.poly_cash) / 2;
        let rail = self.state.rebalance_policy.rail;
        let fee = rail.fee_micro(amount, from_kalshi);
        if amount <= fee {
            return Ok(None);
        }
        self.commit(Event::Rebalance {
            time,
            from_kalshi,
            amount,
            fee,
            rail,
        })?;
        Ok(self.state.rebalances.last().cloned())
    }
    fn trade_rows(&self, closed_limit: Option<usize>) -> Vec<Value> {
        let s = &self.state;
        let now = crate::now();
        let usd = |x: u64| x as f64 / ONE as f64;
        let usdi = |x: i128| x as f64 / ONE as f64;
        let bond_route = |b: &Bond| {
            let venue = if b.venue == Venue::Kalshi {
                "Kalshi"
            } else {
                "Polymarket"
            };
            let side = if b.side_yes { "YES" } else { "NO" };
            let tf = b.timeframe_label();
            let avg_cents = b.cost as f64 / (b.qty as f64 * ONE as f64) * 100.0;
            let mv = b
                .spot_move_bps
                .map(|m| format!(", move {:+.2}%", m as f64 / 100.0))
                .unwrap_or_default();
            format!(
                "{venue} {tf} {side} @ {avg_cents:.1}c ({}s left{mv})",
                b.secs_left
            )
        };
        let mut open: Vec<Value> = s
            .open
            .iter()
            .map(|t| {
                let mark = self
                    .live_marks
                    .get(&t.key)
.filter(|(at,_)| !t.impaired() && now<t.window_start+900 && now.saturating_sub(*at)<=MARK_TTL)
                    .map(|(_, n)| usdi(*n));
                json!({"execution":t.exec.json(),"strategy":"arb","asset":t.asset,"route":t.route,"opened":t.opened,"matures":t.matures,"closed":Value::Null,"qty":t.qty,"cost":usd(t.cost()),"fees":usd(t.fees()),"reserve":usd(t.reserve()),"payout":Value::Null,"net":Value::Null,"estimated_net":(!t.impaired()).then(||usdi(i128::from(t.payout())-i128::from(t.total()))),"current_net":mark,"current_return_pct":mark.map(|n| n / usd(t.total()) * 100.0),"settlement_source":Value::Null,"awaiting_settlement":now>=t.matures})
            })
            .collect();
        open.extend(s.bonds_open.iter().map(|b| {
            json!({"strategy":"bond","asset":b.asset,"route":bond_route(b),"opened":b.opened,"matures":b.matures,"closed":Value::Null,"qty":b.qty,"cost":usd(b.cost),"fees":usd(b.fee),"reserve":0.0,"payout":Value::Null,"net":Value::Null,"estimated_net":usdi(b.est_net()),"current_net":Value::Null,"current_return_pct":Value::Null,"settlement_source":Value::Null,"awaiting_settlement":now>=b.window_start+b.window_secs(),"won":Value::Null})
        }));
        let lead_route = |l: &LeadTrade| -> String {
            let v = if l.venue == Venue::Kalshi {
                "Kalshi"
            } else {
                "Polymarket"
            };
            let side = if l.side_yes { "YES" } else { "NO" };
            let avg_cents = l.cost as f64 / (l.qty as f64 * ONE as f64) * 100.0;
            let gap_cents = l.lead_gap_micro as f64 / 10_000.0;
            format!(
                "Lead ({}) -> {v} {side} @ {avg_cents:.1}c (+{gap_cents:.1}c lag)",
                l.lead_source
            )
        };
        open.extend(s.leads_open.iter().map(|l| {
            let mark = self
                .live_marks
                .get(&l.key)
                .filter(|(at, _)| now < l.window_start + 900 && now.saturating_sub(*at) <= MARK_TTL)
                .map(|(_, n)| usdi(*n));
            json!({"strategy":"lead","asset":l.asset,"route":lead_route(l),"opened":l.opened,"matures":l.matures,"closed":Value::Null,"qty":l.qty,"cost":usd(l.cost),"fees":usd(l.fee),"reserve":0.0,"payout":Value::Null,"net":Value::Null,"estimated_net":usdi(l.est_net()),"current_net":mark,"current_return_pct":mark.map(|n| n / usd(l.total()) * 100.0),"settlement_source":Value::Null,"awaiting_settlement":now>=l.window_start+900,"won":Value::Null})
        }));
        let mut settled: Vec<Value> = s
            .settled
            .iter()
            .map(|st| {
                let t = &st.trade;
                let payout = st.kalshi_payout + st.poly_payout;
                json!({"execution":t.exec.json(),"strategy":"arb","asset":t.asset,"route":t.route,"opened":t.opened,"matures":t.matures,"closed":st.closed,"qty":t.qty,"cost":usd(t.cost()),"fees":usd(t.fees()),"reserve":usd(t.reserve()),"payout":usd(payout),"net":usdi(i128::from(payout)-i128::from(t.total())),"current_net":Value::Null,"settlement_source":st.source,"exit_fees":usd(st.exit_fee),"target_pct":st.target_bps.map(|v|v as f64/100.0),"return_pct":usdi(i128::from(payout)-i128::from(t.total()))/usd(t.total())*100.0})
            })
            .collect();
        settled.extend(s.bonds_settled.iter().map(|st| {
            let b = &st.bond;
            let prefix = if b.venue == Venue::Kalshi { "KALSHI" } else { "POLY" };
            let src = if b.is_1h() {
                format!("{prefix}_1H_BOND")
            } else if b.is_15m() {
                format!("{prefix}_15M_BOND")
            } else {
                format!("{prefix}_5M_BOND")
            };
            json!({"strategy":"bond","asset":b.asset,"route":bond_route(b),"opened":b.opened,"matures":b.matures,"closed":st.closed,"qty":b.qty,"cost":usd(b.cost),"fees":usd(b.fee),"reserve":0.0,"payout":usd(st.payout),"net":usdi(st.net()),"current_net":Value::Null,"settlement_source":src,"return_pct":usdi(st.net())/usd(b.total())*100.0,"won":st.won()})
        }));
        settled.extend(s.leads_settled.iter().map(|st| {
            let l = &st.trade;
            json!({"strategy":"lead","asset":l.asset,"route":lead_route(l),"opened":l.opened,"matures":l.matures,"closed":st.closed,"qty":l.qty,"cost":usd(l.cost),"fees":usd(l.fee),"reserve":0.0,"payout":usd(st.payout),"net":usdi(st.net()),"current_net":Value::Null,"settlement_source":st.source,"exit_fees":usd(st.exit_fee),"target_pct":st.target_bps.map(|v|v as f64/100.0),"return_pct":usdi(st.net())/usd(l.total())*100.0,"won":st.won()})
        }));
        settled.sort_by(|a, b| {
            b["closed"]
                .as_u64()
                .cmp(&a["closed"].as_u64())
                .then_with(|| b["opened"].as_u64().cmp(&a["opened"].as_u64()))
        });
        if let Some(limit) = closed_limit {
            settled.truncate(limit);
        }
        open.extend(settled);
        open
    }

    /// Read-only pagination of the current simulation, independent of the recent-trades snapshot.
    pub fn history_page(&self, page: usize, filters: &[&str]) -> Value {
        let mut rows = self.trade_rows(None);
        rows.retain(|row| history_matches(row, filters));
        paginate_history(rows, page)
    }
    pub fn snapshot(&self) -> Value {
        let s = &self.state;
        let usd = |x: u64| x as f64 / ONE as f64;
        let usdi = |x: i128| x as f64 / ONE as f64;
        let percent = |x: u64| (x as f64 / s.starting as f64 - 1.0) * 100.0;
        let mut wins = 0;
        let mut losses = 0;
        let mut breakeven = 0;
        for st in &s.settled {
            let net = i128::from(st.kalshi_payout + st.poly_payout) - i128::from(st.trade.total());
            if net > 0 {
                wins += 1
            } else if net < 0 {
                losses += 1
            } else {
                breakeven += 1
            }
        }
        for sb in &s.bonds_settled {
            let net = sb.net();
            if net > 0 {
                wins += 1
            } else if net < 0 {
                losses += 1
            } else {
                breakeven += 1
            }
        }
        for sl in &s.leads_settled {
            let net = sl.net();
            if net > 0 {
                wins += 1
            } else if net < 0 {
                losses += 1
            } else {
                breakeven += 1
            }
        }
        let realized_by_source = |source: &str| -> f64 {
            usdi(
                s.settled
                    .iter()
                    .filter(|st| st.source == source)
                    .map(|st| {
                        i128::from(st.kalshi_payout + st.poly_payout) - i128::from(st.trade.total())
                    })
                    .sum(),
            )
        };
        let bond_settlement_profit = usdi(s.bonds_settled.iter().map(SettledBond::net).sum());
        let lead_tp_profit = usdi(
            s.leads_settled
                .iter()
                .filter(|l| l.source == "TAKE_PROFIT")
                .map(SettledLead::net)
                .sum(),
        );
        let lead_settlement_profit = usdi(
            s.leads_settled
                .iter()
                .filter(|l| l.source != "TAKE_PROFIT")
                .map(SettledLead::net)
                .sum(),
        );
        let lead_total_profit = lead_tp_profit + lead_settlement_profit;
        let mut history = s
            .history
            .iter()
            .rev()
            .take(499)
            .copied()
            .collect::<Vec<_>>();
        history.reverse();
        if history.first() != s.history.first() {
            history.insert(0, s.history[0]);
        }
        let sampled_at = crate::now();
        let (k_pct, p_pct) = s.venue_pcts();
        let rebal_fees: u64 = s.rebalances.iter().map(|r| r.fee).sum();
        let last_rebal = s.rebalances.last().map(|r| {
            json!({
                "time": r.time,
                "from": if r.from_kalshi { "Kalshi" } else { "Polymarket" },
                "to": if r.from_kalshi { "Polymarket" } else { "Kalshi" },
                "amount": usd(r.amount),
                "fee": usd(r.fee),
                "rail": r.rail.as_str()
            })
        });
        let rebalance = json!({
            "enabled": s.rebalance_policy.enabled,
            "threshold_pct": s.rebalance_policy.threshold_pct,
            "rail": s.rebalance_policy.rail.as_str(),
            "rail_label": s.rebalance_policy.rail.label(),
            "active": s.needs_rebalance(),
            "open_positions": s.open.len() + s.bonds_open.len() + s.leads_open.len(),
            "kalshi_pct": k_pct,
            "poly_pct": p_pct,
            "count": s.rebalances.len(),
            "total_fees": usd(rebal_fees),
            "last": last_rebal
        });
        let lead_wins = s.leads_settled.iter().filter(|l| l.won()).count();
        let lead_losses = s.leads_settled.len() - lead_wins;
        let leading = json!({
            "open_count": s.leads_open.len(),
            "wins": lead_wins,
            "losses": lead_losses,
            "locked": usd(s.leads_locked()),
            "realized_profit": lead_total_profit,
            "win_rate": (!s.leads_settled.is_empty()).then(|| lead_wins as f64 / s.leads_settled.len() as f64 * 100.0)
        });
        let arb = s.open.iter().chain(s.settled.iter().map(|x| &x.trade));
        let stats = json!({"unhedged":s.open.iter().map(|t|t.exec.left[0].abs_diff(t.exec.left[1])).sum::<u64>(),
"partial_entries":arb.clone().filter(|t|t.exec.filled!=[t.qty;2]).count(),
"execution_pnl":realized_by_source("HEDGE_UNWIND")+realized_by_source("EXECUTION_EXIT"),
"fees":usd(arb.clone().map(|t|t.fees()).sum::<u64>()+s.open.iter().flat_map(|t|t.exec.fees).sum::<u64>()+s.settled.iter().map(|x|x.exit_fee).sum::<u64>()+s.bonds_open.iter().map(|b|b.fee).sum::<u64>()+s.bonds_settled.iter().map(|x|x.bond.fee).sum::<u64>()+s.leads_open.iter().map(|l|l.fee).sum::<u64>()+s.leads_settled.iter().map(|x|x.trade.fee+x.exit_fee).sum::<u64>()),
"arb_slippage":usdi(arb.map(|t|i128::from(t.exec.slip)).sum())});
        let lead_tp_count = s
            .leads_settled
            .iter()
            .filter(|l| l.source == "TAKE_PROFIT")
            .count();
        let lead_settled_count = s.leads_settled.len() - lead_tp_count;
        let (k_locked, p_locked) = s.venue_locked();
        let locked_breakdown = json!({
            "arb": usd(s.arb_locked()),
            "bond": usd(s.bonds_locked()),
            "lead": usd(s.leads_locked()),
            "kalshi": usd(k_locked),
            "poly": usd(p_locked)
        });
        json!({"execution":stats,"leading":leading,"starting":usd(s.starting),"cash":usd(s.cash()),"kalshi_cash":usd(s.kalshi_cash),"poly_cash":usd(s.poly_cash),"locked":usd(s.locked()),"locked_breakdown":locked_breakdown,"balance":usd(s.equity()),"profit":usd(s.equity())-usd(s.starting),"return_pct":percent(s.equity()),"open_count":s.open.len()+s.bonds_open.len()+s.leads_open.len(),"pending_count":s.open.iter().filter(|t|sampled_at>=t.matures).count()+s.bonds_open.iter().filter(|b|sampled_at>=b.matures).count()+s.leads_open.iter().filter(|l|sampled_at>=l.matures).count(),"settled_count":s.settled.iter().filter(|t|t.source=="VENUE_RESULTS").count()+s.bonds_settled.len()+lead_settled_count,"closed_count":s.settled.len()+s.bonds_settled.len()+s.leads_settled.len(),"take_profit_count":s.settled.iter().filter(|t|t.source=="TAKE_PROFIT"||t.source=="REBALANCE_EXIT").count()+lead_tp_count,"take_profit_profit":realized_by_source("TAKE_PROFIT")+realized_by_source("REBALANCE_EXIT")+lead_tp_profit,"settlement_profit":realized_by_source("VENUE_RESULTS")+bond_settlement_profit+lead_settlement_profit,"take_profit_enabled":s.take_profit.enabled,"take_profit_pct":s.take_profit.bps as f64/100.0,"arb_enabled":!s.arb_disabled,"lead_enabled":!s.lead_disabled,"scanner_running":self.running,"run_secs":self.active_run_secs(sampled_at),"run_sampled_at":sampled_at,"rebalance":rebalance,"total_opened":s.open.len()+s.settled.len()+s.bonds_open.len()+s.bonds_settled.len()+s.leads_open.len()+s.leads_settled.len(),"wins":wins,"losses":losses,"breakeven":breakeven,"trades":self.trade_rows(Some(100)),"history":history.iter().map(|(time,equity)|json!({"time":time,"balance":usd(*equity),"return_pct":percent(*equity)})).collect::<Vec<_>>(),"faulted":self.faulted,"legacy_present":self.legacy_present})
    }
    pub fn bonding_snapshot(&self) -> Value {
        let s = &self.state;
        let now = crate::now();
        let usd = |x: u64| x as f64 / ONE as f64;
        let usdi = |x: i128| x as f64 / ONE as f64;
        let wins = s.bonds_settled.iter().filter(|b| b.won()).count();
        let losses = s.bonds_settled.len() - wins;
        let realized: i128 = s.bonds_settled.iter().map(SettledBond::net).sum();
        let win_rate = if s.bonds_settled.is_empty() {
            None
        } else {
            Some(wins as f64 / s.bonds_settled.len() as f64 * 100.0)
        };
        let (_, poly_locked) = s.bonds_locked_by_venue();
        let locked = s.bonds_locked();
        let cap = s.bond_policy.poly_cap(s.poly_cash, poly_locked);
        let available = s.bond_policy.available_budget(s.poly_cash, poly_locked);
        let arb_reserve = s.poly_cash.saturating_sub(available);
        let pending = s
            .bonds_open
            .iter()
            .filter(|b| now >= b.window_start + b.window_secs())
            .count();
        let mut rows: Vec<Value> = Vec::new();
        for b in s.bonds_open.iter().rev() {
            let avg_price = b.cost as f64 / (b.qty as f64 * ONE as f64);
            let tf = b.timeframe_label();
            rows.push(json!({
                "key": b.key,
                "venue": format!("{} {tf}", b.venue.name()),
                "timeframe": tf,
                "asset": b.asset,
                "market_id": b.market_id,
                "side": if b.side_yes { "YES" } else { "NO" },
                "opened": b.opened,
                "secs_left": b.secs_left,
                "matures": b.matures,
                "qty": b.qty,
                "entry_price": avg_price,
                "move_pct": b.spot_move_bps.map(|m| m as f64 / 100.0),
                "tier": b.tier,
                "cost": usd(b.cost),
                "fee": usd(b.fee),
                "est_net": usdi(b.est_net()),
                "net": Value::Null,
                "closed": Value::Null,
                "awaiting_settlement": now >= b.window_start + b.window_secs(),
                "won": Value::Null,
            }));
        }
        for st in s.bonds_settled.iter().rev().take(20) {
            let b = &st.bond;
            let avg_price = b.cost as f64 / (b.qty as f64 * ONE as f64);
            let tf = b.timeframe_label();
            rows.push(json!({
                "key": b.key,
                "venue": format!("{} {tf}", b.venue.name()),
                "timeframe": tf,
                "asset": b.asset,
                "market_id": b.market_id,
                "side": if b.side_yes { "YES" } else { "NO" },
                "opened": b.opened,
                "secs_left": b.secs_left,
                "matures": b.matures,
                "qty": b.qty,
                "entry_price": avg_price,
                "move_pct": b.spot_move_bps.map(|m| m as f64 / 100.0),
                "tier": b.tier,
                "cost": usd(b.cost),
                "fee": usd(b.fee),
                "est_net": usdi(b.est_net()),
                "net": usdi(st.net()),
                "closed": st.closed,
                "awaiting_settlement": false,
                "won": st.won(),
            }));
        }
        let p = s.bond_policy;
        json!({
            "poly_cash": usd(s.poly_cash),
            "locked": usd(locked),
            "cap_usd": usd(cap),
            "available_usd": usd(available),
            "arb_reserve_usd": usd(arb_reserve),
            "profit": usdi(realized),
            "wins": wins,
            "losses": losses,
            "win_rate": win_rate,
            "open_count": s.bonds_open.len(),
            "settled_count": s.bonds_settled.len(),
            "pending_count": pending,
            "policy": {
                "enabled": p.enabled,
                "window_secs": p.window_secs,
                "min_cents": p.min_price as f64 / 10_000.0,
                "max_cents": p.max_price as f64 / 10_000.0,
                "max_poly_alloc_pct": p.max_poly_alloc_pct,
                "min_move_pct": p.min_move_bps as f64 / 100.0,
                "early_tier_enabled": p.early_tier_enabled,
            },
            "bonds": rows,
        })
    }
}
fn history_matches(row: &Value, filters: &[&str]) -> bool {
    let closed = !row["closed"].is_null();
    let strategy = match row["strategy"].as_str() {
        Some("bond") => "bond",
        Some("lead") => "lead",
        _ => "arb",
    };
    let state = if closed {
        "closed"
    } else if row["awaiting_settlement"].as_bool() == Some(true) {
        "awaiting"
    } else {
        "open"
    };
    let net = if closed {
        row["net"].as_f64()
    } else {
        row["current_net"].as_f64()
    };
    let strategy_filter = filters
        .iter()
        .any(|f| matches!(*f, "arb" | "bond" | "lead"));
    let status_filter = filters
        .iter()
        .any(|f| matches!(*f, "open" | "closed" | "awaiting"));
    let sign_filter = filters
        .iter()
        .any(|f| matches!(*f, "positive" | "negative"));
    (!strategy_filter || filters.contains(&strategy))
        && (!status_filter || filters.contains(&state))
        && (!sign_filter
            || net.is_some_and(|v| {
                (v > 0.0 && filters.contains(&"positive"))
                    || (v < 0.0 && filters.contains(&"negative"))
            }))
}
fn paginate_history(mut rows: Vec<Value>, requested: usize) -> Value {
    const PAGE_SIZE: usize = 10;
    // A paper entry is ordered by its original opening time, even after closing.
    rows.sort_by(|a, b| {
        b["opened"]
            .as_u64()
            .cmp(&a["opened"].as_u64())
            .then_with(|| b["closed"].as_u64().cmp(&a["closed"].as_u64()))
    });
    let total = rows.len();
    let pages = total.div_ceil(PAGE_SIZE).max(1);
    let page = requested.clamp(1, pages);
    let offset = (page - 1) * PAGE_SIZE;
    let trades: Vec<_> = rows.into_iter().skip(offset).take(PAGE_SIZE).collect();
    json!({"page":page,"pages":pages,"total":total,"trades":trades,"page_size":PAGE_SIZE})
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paper_history_pages_all_records_and_clamps_invalid_pages() {
        let rows: Vec<_> = (1..=125)
            .map(|i| json!({"opened":i,"closed":i+1000,"net":1.0}))
            .collect();
        let p = paginate_history(rows.clone(), 1);
        assert_eq!(p["pages"], 13);
        assert_eq!(p["total"], 125);
        assert_eq!(p["trades"][0]["opened"], 125);
        assert_eq!(p["trades"][9]["opened"], 116);
        let p = paginate_history(rows.clone(), 2);
        assert_eq!(p["trades"][0]["opened"], 115);
        assert_eq!(p["trades"][9]["opened"], 106);
        let last = paginate_history(rows, usize::MAX);
        assert_eq!(last["page"], 13);
        assert_eq!(last["trades"].as_array().unwrap().len(), 5);
        let empty = paginate_history(vec![], 0);
        assert_eq!(empty["page"], 1);
        assert_eq!(empty["total"], 0);
    }
    #[test]
    fn paper_history_filters_match_status_and_actual_profit() {
        let active = json!({"closed":null,"current_net":1.0,"estimated_net":-1.0,"awaiting_settlement":false});
        let pending = json!({"closed":null,"current_net":null,"estimated_net":1.0,"awaiting_settlement":true});
        let closed = json!({"closed":5,"net":-1.0,"current_net":1.0});
        assert!(history_matches(&active, &["open", "positive"]));
        assert!(!history_matches(&active, &["closed", "positive"]));
        assert!(history_matches(&pending, &["awaiting"]));
        assert!(!history_matches(&pending, &["positive"]));
        assert!(history_matches(&closed, &["closed", "negative"]));
        assert!(!history_matches(&closed, &["positive"]));
        assert!(history_matches(&closed, &["open", "closed", "negative"]));
    }
    fn root() -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "paper-v2-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&p).unwrap();
        p
    }
    fn estimate() -> Estimate {
        Estimate {
            qty: 5,
            yes_cost: 2 * ONE,
            no_cost: 2 * ONE,
            fees: 100_000,
            yes_fee: 50_000,
            no_fee: 50_000,
            buffer: 50_000,
            net: 850_000,
        }
    }
    fn open(p: &mut Ledger, key: &str, asset: &str, e: Estimate) -> Result<bool> {
        p.open(
            key.into(),
            asset.into(),
            "Reviewed route".into(),
            "K1".into(),
            "P1".into(),
            true,
            false,
            1000,
            10,
            900,
            e,
            false,
            Execution::full(e.qty),
        )
    }
    #[test]
    fn lifecycle_actual_results_and_separate_cash() {
        let r = root();
        fs::write(r.join("paper-trades.jsonl"), "old simulated profits").unwrap();
        let mut p = Ledger::load(&r, 10 * ONE, 1).unwrap();
        assert_eq!(p.cash_by_venue(), (5 * ONE, 5 * ONE));
        assert!(open(&mut p, "BTC:0", "BTC", estimate()).unwrap());
        assert_eq!(p.cash_by_venue(), (2_925_000, 2_925_000));
        assert_eq!(p.equity(), 10 * ONE);
        assert!(!open(&mut p, "BTC:0", "BTC", estimate()).unwrap());
        assert!(p.settle_one("BTC:0", 959, true, false).is_err());
        assert_eq!(p.open_due(960).len(), 1);
        assert!(Ledger::load(&r, 10 * ONE, 1).is_err());
        drop(p);
        let mut p = Ledger::load(&r, 99 * ONE, 2).unwrap();
        assert_eq!(p.open_due(960).len(), 1);
        // Both legs lose: this must record a loss, not credit a fictional $1/pair.
        p.settle_one("BTC:0", 960, false, true).unwrap();
        assert_eq!(p.cash(), 5_850_000);
        assert_eq!(p.snapshot()["losses"], 1);
        assert_eq!(p.snapshot()["legacy_present"], true);
        assert_eq!(
            fs::read_to_string(r.join("paper-trades.jsonl")).unwrap(),
            "old simulated profits"
        );
        p.reset(20 * ONE, 1000).unwrap();
        assert_eq!(p.cash_by_venue(), (10 * ONE, 10 * ONE));
        drop(p);
        fs::remove_file(r.join(FILE)).unwrap();
        fs::remove_file(r.join("paper-trades.jsonl")).unwrap();
        fs::remove_dir(r).unwrap();
    }
    #[test]
    fn take_profit_closes_full_pair_with_fees_and_replays_without_double_credit() {
        let r = root();
        let mut p = Ledger::load(&r, 10 * ONE, 1).unwrap();
        assert_eq!(
            p.take_profit_policy(),
            TakeProfitPolicy {
                enabled: true,
                bps: 300
            }
        );
        assert!(open(&mut p, "BTC:0", "BTC", estimate()).unwrap());
        let k = markets::ExitQuote {
            gross: 2_200_000,
            fee: 30_000,
        };
        let poly = markets::ExitQuote {
            gross: 2_200_000,
            fee: 30_000,
        };
        let low = markets::ExitQuote {
            gross: 2_000_000,
            fee: 30_000,
        };
        // Reject first observation below target, same timestamp, stale confirmation,
        // insufficient proceeds, market expiry and a disabled policy.
        assert!(p
            .take_profit_close("BTC:0", 20, 15, 124_499, k, poly, 0)
            .is_err());
        assert!(p
            .take_profit_close("BTC:0", 20, 20, 124_500, k, poly, 0)
            .is_err());
        assert!(p
            .take_profit_close("BTC:0", 40, 20, 124_500, k, poly, 0)
            .is_err());
        assert!(p
            .take_profit_close("BTC:0", 20, 15, 124_500, low, poly, 0)
            .is_err());
        assert!(p
            .take_profit_close("BTC:0", 900, 895, 124_500, k, poly, 0)
            .is_err());
        p.set_take_profit(false, 300).unwrap();
        assert!(p
            .take_profit_close("BTC:0", 20, 15, 124_500, k, poly, 0)
            .is_err());
        p.set_take_profit(true, 300).unwrap();
        assert!(p.take_profit_policy().meets(4_150_000, 124_500));
        assert!(!p.take_profit_policy().meets(4_150_000, 124_499));
        p.take_profit_close("BTC:0", 20, 15, 124_500, k, poly, 0)
            .unwrap();
        assert_eq!(p.cash_by_venue(), (5_095_000, 5_095_000));
        assert_eq!(p.equity(), 10_190_000);
        assert_eq!(p.snapshot()["take_profit_count"], 1);
        assert_eq!(p.snapshot()["settled_count"], 0);
        assert_eq!(
            p.snapshot()["trades"][0]["settlement_source"],
            "TAKE_PROFIT"
        );
        assert_eq!(p.snapshot()["trades"][0]["exit_fees"], 0.06);
        assert!(p.open_due(960).is_empty());
        assert!(!open(&mut p, "BTC:0", "BTC", estimate()).unwrap());
        assert!(p
            .take_profit_close("BTC:0", 25, 20, 124_500, k, poly, 0)
            .is_err());
        assert!(p.settle_one("BTC:0", 960, true, false).is_err());
        p.set_take_profit(false, 425).unwrap();
        drop(p);
        let mut p = Ledger::load(&r, 99 * ONE, 30).unwrap();
        assert_eq!(p.cash_by_venue(), (5_095_000, 5_095_000));
        assert_eq!(p.snapshot()["take_profit_count"], 1);
        assert_eq!(
            p.take_profit_policy(),
            TakeProfitPolicy {
                enabled: false,
                bps: 425
            }
        );
        p.reset(20 * ONE, 1000).unwrap();
        assert_eq!(
            p.take_profit_policy(),
            TakeProfitPolicy {
                enabled: false,
                bps: 425
            }
        );
        drop(p);
        fs::remove_file(r.join(FILE)).unwrap();
        fs::remove_dir(r).unwrap();
    }
    #[test]
    fn partial_exit_replays_only_remaining_contracts() {
        let r = root();
        let mut p = Ledger::load(&r, 10 * ONE, 1).unwrap();
        open(&mut p, "BTC:0", "BTC", estimate()).unwrap();
        let mut x = Execution::full(5);
        x.left = [2, 5];
        x.proceeds = [1_400_000, 0];
        x.fees = [10_000, 0];
        p.reduce("BTC:0", 20, x).unwrap();
        assert!(p.reduce("BTC:0", 21, x).is_err());
        drop(p);
        let mut p = Ledger::load(&r, 10 * ONE, 1).unwrap();
        assert_eq!(p.snapshot()["execution"]["unhedged"], 3);
        p.settle_one("BTC:0", 960, true, true).unwrap();
        assert_eq!(p.cash_by_venue(), (6_325_000, 2_925_000));
        assert_eq!(p.equity(), 9_250_000);
        drop(p);
        fs::remove_dir_all(r).unwrap();
    }
    #[test]
    fn partial_exit_does_not_inflate_equity_or_history() {
        let r = root();
        let mut p = Ledger::load(&r, 10 * ONE, 1).unwrap();
        open(&mut p, "BTC:0", "BTC", estimate()).unwrap();
        let total = p.state.open[0].total();
        // Winning Poly leg sells for $3.50 (above its ~$2.075 basis, below total ~$4.15)
        // while Kalshi leg fails to sell: equity must NOT inflate above starting $10.
        let mut x = Execution::full(5);
        x.left = [5, 0];
        x.proceeds = [0, 3_500_000];
        x.fees = [0, 20_000];
        p.reduce("BTC:0", 20, x).unwrap();
        assert_eq!(p.equity(), 10 * ONE);
        assert_eq!(p.state.history.last().unwrap().1, 10 * ONE);
        // Verify replay produces identical non-inflated equity and history.
        drop(p);
        let mut p = Ledger::load(&r, 10 * ONE, 1).unwrap();
        assert_eq!(p.equity(), 10 * ONE);
        assert_eq!(p.state.history.last().unwrap().1, 10 * ONE);
        // When remaining Kalshi leg settles at $0, equity drops cleanly by unrecovered basis.
        p.settle_one("BTC:0", 960, false, true).unwrap();
        assert_eq!(p.equity(), 10 * ONE - total + 3_500_000);
        drop(p);
        fs::remove_dir_all(r).unwrap();
    }
    #[test]
    fn legacy_open_replays_as_full_and_malformed_recovery_fails() {
        let r = root();
        let mut p = Ledger::load(&r, 10 * ONE, 1).unwrap();
        open(&mut p, "BTC:0", "BTC", estimate()).unwrap();
        let mut event = Event::Open {
            trade: p.state.open[0].clone(),
        }
        .to_json();
        event["kind"] = json!("open");
        event["trade"].as_object_mut().unwrap().remove("exec");
        let Event::Open { trade } = Event::from_json(event).unwrap() else {
            panic!()
        };
        assert!(!trade.impaired());
        let mut x = Execution::full(5);
        x.proceeds = [ONE, 0];
        assert!(p.reduce("BTC:0", 20, x).is_err());
        drop(p);
        fs::remove_dir_all(r).unwrap();
    }
    #[test]
    fn funding_failure_and_stale_mark() {
        let r = root();
        let mut p = Ledger::load(&r, 5 * ONE, 1).unwrap();
        let e = Estimate {
            yes_cost: 3 * ONE,
            no_cost: ONE,
            ..estimate()
        };
        assert!(!open(&mut p, "BTC:0", "BTC", e).unwrap());
        assert!(open(&mut p, "BTC:0", "BTC", estimate()).unwrap());
        p.live_marks.insert("BTC:0".into(), (0, 100_000));
        assert!(p.snapshot()["trades"][0]["current_net"].is_null());
        p.update_mark("BTC:0".into(), 100_000);
        assert!(p.snapshot()["trades"][0]["current_net"].is_null()); // expired window
        p.state.open[0].window_start = crate::now();
        let snap = p.snapshot();
        assert_eq!(snap["trades"][0]["current_net"], 0.1);
        let lb = &snap["locked_breakdown"];
        assert_eq!(lb["arb"].as_f64(), snap["locked"].as_f64());
        assert_eq!(lb["bond"].as_f64(), Some(0.0));
        assert_eq!(lb["lead"].as_f64(), Some(0.0));
        assert!(
            ((lb["kalshi"].as_f64().unwrap() + lb["poly"].as_f64().unwrap())
                - snap["locked"].as_f64().unwrap())
            .abs()
                < 1e-6
        );
        drop(p);
        fs::remove_file(r.join(FILE)).unwrap();
        fs::remove_dir(r).unwrap();
    }
    #[test]
    fn lead_trade_opens_settles_and_replays_for_both_venues() {
        let r = root();
        let mut p = Ledger::load(&r, 100 * ONE, 1).unwrap();
        let start = 1_798_660_800;
        let lt = LeadTrade {
            key: format!("LEAD:K:BTC:{start}"),
            venue: Venue::Kalshi,
            lead_source: "SPOT+POLY".into(),
            asset: "BTC".into(),
            market_id: "KXBTC15M-TEST".into(),
            side_yes: true,
            kmult: 1000,
            opened: start + 300,
            secs_left: 600,
            window_start: start,
            matures: start + 960,
            qty: 5,
            cost: 3_000_000,
            fee: 100_000,
            lead_gap_micro: 60_000,
            spot_move_bps: Some(20),
            slip: 5_000,
        };
        p.open_lead(lt.clone()).unwrap();
        assert_eq!(p.cash_by_venue(), (46_900_000, 50 * ONE));
        assert_eq!(p.equity(), 100 * ONE);
        assert_eq!(p.snapshot()["open_count"].as_u64(), Some(1));
        assert_eq!(p.snapshot()["leading"]["open_count"].as_u64(), Some(1));
        let settled = p.settle_lead(&lt.key, start + 965, true).unwrap().unwrap();
        assert!(settled.won());
        assert_eq!(settled.net(), 1_900_000);
        assert_eq!(p.cash_by_venue(), (51_900_000, 50 * ONE));
        drop(p);
        let replay = Ledger::load(&r, 99 * ONE, start + 1000).unwrap();
        let snap = replay.snapshot();
        assert_eq!(replay.cash_by_venue(), (51_900_000, 50 * ONE));
        assert_eq!(snap["wins"].as_u64(), Some(1));
        assert_eq!(snap["leading"]["wins"].as_u64(), Some(1));
        assert_eq!(snap["closed_count"].as_u64(), Some(1));
        drop(replay);
        fs::remove_file(r.join(FILE)).unwrap();
        fs::remove_dir(r).unwrap();
    }
    #[test]
    fn bonding_shares_main_poly_cash_with_allocation_cap_and_replays() {
        let r = root();
        // $100 starting -> $50 Kalshi, $50 Polymarket; default 10% cap = $5.00 max for bonding
        let mut p = Ledger::load(&r, 100 * ONE, 1).unwrap();
        let start = 1_798_581_600;
        let b1 = Bond {
            key: format!("P5M:BTC:{start}"),
            venue: Venue::Poly,
            asset: "BTC".into(),
            market_id: "cpc-btc-updown-5m-test".into(),
            side_yes: true,
            opened: start + 270,
            secs_left: 30,
            window_start: start,
            matures: start + bonding::WINDOW_SECS + bonding::SETTLEMENT_DELAY,
            qty: 5,
            cost: 4_750_000,
            fee: 10_000,
            spot_move_bps: Some(35),
            tier: 2,
        };
        p.open_bond(b1.clone()).unwrap();
        // Kalshi cash untouched ($50), Polymarket cash reduced by $4.76, equity unchanged ($100)
        assert_eq!(p.cash_by_venue(), (50 * ONE, 45_240_000));
        assert_eq!(p.bonds_locked_by_venue(), (0, 4_760_000));
        assert_eq!(p.equity(), 100 * ONE);
        // Second bond of $0.96 would exceed $5.00 (10% of $50) cap -> rejected to protect arb cash
        let b2 = Bond {
            key: format!("P5M:ETH:{start}"),
            asset: "ETH".into(),
            market_id: "cpc-eth-updown-5m-test".into(),
            qty: 1,
            cost: 950_000,
            fee: 10_000,
            ..b1.clone()
        };
        assert!(p.open_bond(b2).is_err());
        // Settle win -> credits $5 back to main Polymarket cash (+$0.24 net profit)
        let settled = p.settle_bond(&b1.key, start + 365, true).unwrap().unwrap();
        assert!(settled.won());
        assert_eq!(p.cash_by_venue(), (50 * ONE, 50_240_000));
        assert_eq!(p.equity(), 100_240_000);
        assert_eq!(p.bonds_locked_by_venue(), (0, 0));
        drop(p);
        // Replay from disk preserves main balance and bonding stats
        let p = Ledger::load(&r, 99 * ONE, start + 400).unwrap();
        assert_eq!(p.cash_by_venue(), (50 * ONE, 50_240_000));
        assert_eq!(p.bonding_snapshot()["wins"].as_u64(), Some(1));
        let snap = p.snapshot();
        assert_eq!(snap["wins"].as_u64(), Some(1));
        assert_eq!(snap["losses"].as_u64(), Some(0));
        assert_eq!(snap["closed_count"].as_u64(), Some(1));
        assert_eq!(snap["settled_count"].as_u64(), Some(1));
        assert_eq!(snap["total_opened"].as_u64(), Some(1));
        drop(p);
        fs::remove_file(r.join(FILE)).unwrap();
        fs::remove_dir(r).unwrap();
    }
    #[test]
    fn fifteen_min_bond_blocked_when_arb_trade_is_open() {
        let r = root();
        let mut p = Ledger::load(&r, 100 * ONE, 1).unwrap();
        let start = 0; // divisible by 900
        assert!(open(&mut p, "BTC:0", "BTC", estimate()).unwrap());
        assert!(p.has_open_arb_for_window("BTC", start));
        assert!(!p.has_open_arb_for_window("ETH", start));
        let btc_15m = Bond {
            key: format!("P15M:BTC:{start}"),
            venue: Venue::Poly,
            asset: "BTC".into(),
            market_id: "cpc-btc-updown-15m-test".into(),
            side_yes: true,
            opened: start + 870,
            secs_left: 30,
            window_start: start,
            matures: start + bonding::WINDOW_SECS_15M + bonding::SETTLEMENT_DELAY,
            qty: 5,
            cost: 4_750_000,
            fee: 10_000,
            spot_move_bps: Some(35),
            tier: 2,
        };
        // Blocked because BTC has an open 15m arb trade in the same window
        assert!(p.open_bond(btc_15m.clone()).is_err());
        // Allowed for ETH in the same 15m window since ETH has no open arb trade
        let eth_15m = Bond {
            key: format!("P15M:ETH:{start}"),
            asset: "ETH".into(),
            market_id: "cpc-eth-updown-15m-test".into(),
            ..btc_15m
        };
        p.open_bond(eth_15m.clone()).unwrap();
        let settled = p
            .settle_bond(
                &eth_15m.key,
                start + bonding::WINDOW_SECS_15M + bonding::SETTLEMENT_DELAY + 5,
                true,
            )
            .unwrap()
            .unwrap();
        assert!(settled.won());
        assert_eq!(p.bonding_snapshot()["wins"].as_u64(), Some(1));
        drop(p);
        fs::remove_file(r.join(FILE)).unwrap();
        fs::remove_dir(r).unwrap();
    }
    #[test]
    fn auto_rebalance_triggers_at_70_30_with_realistic_usdc_fee_and_replays() {
        let r = root();
        // Start with $100 ($50 K / $50 PM) -> balanced (50/50)
        let mut p = Ledger::load(&r, 100 * ONE, 1).unwrap();
        assert!(!p.needs_rebalance());
        // Simulate Kalshi winning a large arb settlement so Kalshi reaches >70% ($75 K / $25 PM)
        p.state.kalshi_cash = 75 * ONE;
        p.state.poly_cash = 25 * ONE;
        assert!(p.needs_rebalance());
        assert!(p.rebalance_ready());
        // Execute USDC rebalance: transfers $25.00 from Kalshi -> Polymarket
        // Fee = 0.05% of $25 ($0.0125 = 12_500 micro) + $0.10 gas (100_000 micro) = $0.1125 (112_500)
        let rec = p.execute_rebalance(500).unwrap().unwrap();
        assert!(rec.from_kalshi);
        assert_eq!(rec.amount, 25 * ONE);
        assert_eq!(rec.fee, 112_500);
        assert_eq!(p.cash_by_venue(), (50 * ONE, 50 * ONE - 112_500));
        assert!(!p.needs_rebalance());
        // Verify ACH rail has $0 fee and Card rail has 2% fee
        assert_eq!(RebalanceRail::Ach.fee_micro(25 * ONE, true), 0);
        assert_eq!(RebalanceRail::Card.fee_micro(25 * ONE, true), 500_000);
        drop(p);
        fs::remove_file(r.join(FILE)).unwrap();
        fs::remove_dir(r).unwrap();
    }
    #[test]
    fn reentry_allowed_after_profitable_take_profit_cooldown_and_blocked_after_unwind() {
        let r = root();
        let mut p = Ledger::load(&r, 100 * ONE, 1).unwrap();
        assert_eq!(p.next_arb_key("BTC", 0, 10), Some("BTC:0".into()));
        assert!(open(&mut p, "BTC:0", "BTC", estimate()).unwrap());
        assert_eq!(p.arb_window_open_qty("BTC", 0), 5);
        // Inside 25s tranche cooldown while open -> blocked.
        assert_eq!(p.next_arb_key("BTC", 0, 34), None);
        // After 25s cooldown with open_qty < MAX_ARB_QTY -> 2nd concurrent tranche allowed.
        assert_eq!(p.next_arb_key("BTC", 0, 35), Some("BTC:0#2".into()));
        assert!(open(&mut p, "BTC:0#2", "BTC", estimate()).unwrap());
        assert_eq!(p.arb_window_open_qty("BTC", 0), 10);
        // 3rd concurrent tranche blocked.
        assert_eq!(p.next_arb_key("BTC", 0, 100), None);
        // Close both via profitable TAKE_PROFIT at t=40.
        let k = markets::ExitQuote {
            gross: 2_300_000,
            fee: 20_000,
        };
        let poly = markets::ExitQuote {
            gross: 2_300_000,
            fee: 20_000,
        };
        p.take_profit_close("BTC:0", 40, 38, 200_000, k, poly, 0)
            .unwrap();
        p.take_profit_close("BTC:0#2", 40, 38, 200_000, k, poly, 0)
            .unwrap();
        // Inside 25s post-TP cooldown -> blocked.
        assert_eq!(p.next_arb_key("BTC", 0, 64), None);
        // After 25s cooldown -> #3 key granted.
        assert_eq!(p.next_arb_key("BTC", 0, 65), Some("BTC:0#3".into()));
        assert!(open(&mut p, "BTC:0#3", "BTC", estimate()).unwrap());
        // Separate window with HEDGE_UNWIND allows 1 retry after 120s, then locks after 2nd unwind.
        let unwind_exec = Execution {
            filled: [5, 0],
            left: [0, 0],
            proceeds: [1_900_000, 0],
            fees: [20_000, 0],
            slip: 0,
        };
        let unwind_est = Estimate {
            no_cost: 0,
            no_fee: 0,
            fees: 50_000,
            ..estimate()
        };
        assert!(p
            .open(
                "ETH:0".into(),
                "ETH".into(),
                "Kalshi YES + Polymarket NO".into(),
                "KXETH-TEST".into(),
                "cpc-eth-test".into(),
                true,
                false,
                1000,
                20,
                900,
                unwind_est,
                false,
                unwind_exec.clone(),
            )
            .unwrap());
        // Inside 120s unwind retry cooldown -> blocked.
        assert_eq!(p.next_arb_key("ETH", 0, 139), None);
        // After 120s -> 1 retry (#2) granted.
        assert_eq!(p.next_arb_key("ETH", 0, 140), Some("ETH:0#2".into()));
        assert!(p
            .open(
                "ETH:0#2".into(),
                "ETH".into(),
                "Kalshi YES + Polymarket NO".into(),
                "KXETH-TEST".into(),
                "cpc-eth-test".into(),
                true,
                false,
                1000,
                140,
                900,
                unwind_est,
                false,
                unwind_exec,
            )
            .unwrap());
        // After 2nd unwind -> locked for the rest of the window.
        assert_eq!(p.next_arb_key("ETH", 0, 500), None);
        drop(p);
        // Replay from disk must accept BTC:0, BTC:0#2, BTC:0#3, ETH:0, and ETH:0#2.
        let replay = Ledger::load(&r, 100 * ONE, 200).unwrap();
        assert_eq!(replay.open_trades().len(), 1);
        assert_eq!(replay.open_trades()[0].key, "BTC:0#3");
        drop(replay);
        fs::remove_file(r.join(FILE)).unwrap();
        fs::remove_dir(r).unwrap();
    }
    #[test]
    fn kalshi_bond_preserves_venue_across_replay_and_legacy_k15m_entries() {
        let r = root();
        let mut p = Ledger::load(&r, 100 * ONE, 1).unwrap();
        let bond = Bond {
            key: "K15M:SOL:900".into(),
            venue: Venue::Kalshi,
            asset: "SOL".into(),
            market_id: "KXSOL15M-TEST".into(),
            side_yes: false,
            opened: 1700,
            secs_left: 100,
            window_start: 900,
            matures: 1860,
            qty: 5,
            cost: 4_505_000,
            fee: 40_000,
            spot_move_bps: Some(-12),
            tier: 1,
        };
        p.open_bond(bond).unwrap();
        assert_eq!(p.cash_by_venue(), (50 * ONE - 4_545_000, 50 * ONE));
        assert_eq!(p.bonds_locked_by_venue(), (4_545_000, 0));
        drop(p);

        // Replay from disk must keep Venue::Kalshi and Kalshi cash/lock balances.
        let mut replay = Ledger::load(&r, 100 * ONE, 2000).unwrap();
        assert_eq!(replay.cash_by_venue(), (50 * ONE - 4_545_000, 50 * ONE));
        assert_eq!(replay.bonds_locked_by_venue(), (4_545_000, 0));
        let due = replay.open_bonds_due(2000);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].venue, Venue::Kalshi);
        let settled = replay
            .settle_bond("K15M:SOL:900", 2005, false)
            .unwrap()
            .unwrap();
        assert_eq!(settled.net(), 455_000);
        assert_eq!(replay.cash_by_venue(), (50 * ONE + 455_000, 50 * ONE));
        drop(replay);

        // Legacy journal line without "venue" field infers Kalshi from K15M: prefix.
        let legacy = json!({"kind":"bond_open","bond":{
            "key":"K15M:SOL:1800","asset":"SOL","market_id":"KXSOL15M-LEGACY","side_yes":false,
            "opened":2600,"secs_left":100,"window_start":1800,"matures":2760,"qty":5,
            "cost":4_505_000,"fee":40_000,"spot_move_bps":-12,"tier":1
        }});
        match Event::from_json(legacy).unwrap() {
            Event::BondOpen { bond } => assert_eq!(bond.venue, Venue::Kalshi),
            _ => panic!("expected BondOpen"),
        }
        fs::remove_file(r.join(FILE)).unwrap();
        fs::remove_dir(r).unwrap();
    }
    #[test]
    fn arb_tp_never_closes_below_estimated_settlement_net() {
        let r = root();
        let mut p = Ledger::load(&r, 100 * ONE, 1).unwrap();
        assert!(open(&mut p, "BTC:0", "BTC", estimate()).unwrap());
        let t = p.open_trades().pop().unwrap();
        // total = $4.15, payout = $5.00 -> estimated_settlement_net = +$0.85 (20.48%)
        assert_eq!(t.estimated_settlement_net(), 850_000);
        let policy = TakeProfitPolicy {
            enabled: true,
            bps: 350,
        };
        // +$0.40 clears 3.5% policy but is below +$0.85 settlement net -> hold
        assert!(policy.meets(t.total(), 400_000));
        assert!(!t.meets_arb_tp(policy, 400_000));
        // +$0.85 and +$0.95 match/beat settlement net -> take profit
        assert!(t.meets_arb_tp(policy, 850_000));
        assert!(t.meets_arb_tp(policy, 950_000));
        drop(p);
        fs::remove_file(r.join(FILE)).unwrap();
        fs::remove_dir(r).unwrap();
    }
}
