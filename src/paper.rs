use crate::bonding::{self, Bond, BondPolicy, SettledBond};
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
const MARK_TTL: u64 = 7;
pub const DEFAULT_TAKE_PROFIT_BPS: u64 = 300;
pub const MAX_TAKE_PROFIT_BPS: u64 = 10_000;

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

#[derive(Clone, Debug)]
pub struct Trade {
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
                && self.key == format!("{}:{}", self.asset, self.window_start),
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
        ensure!(
            i128::from(self.payout()) - i128::from(self.total()) >= MIN_NET,
            "nonprofitable estimate"
        );
        Ok(())
    }
}
#[derive(Clone, Debug)]
enum Event {
    TakeProfitPolicy {
        enabled: bool,
        bps: u64,
    },
    TakeProfit {
        key: String,
        time: u64,
        first_observed: u64,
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
}
impl Event {
    fn to_json(&self) -> Value {
        match self {
            Self::TakeProfitPolicy { enabled, bps } => {
                json!({"kind":"take_profit_policy","enabled":enabled,"bps":bps})
            }
            Self::TakeProfit {
                key,
                time,
                first_observed,
                first_net,
                bps,
                kalshi_gross,
                kalshi_fee,
                poly_gross,
                poly_fee,
            } => {
                json!({"kind":"take_profit","key":key,"time":time,"first_observed":first_observed,"first_net":first_net,"bps":bps,
                    "kalshi_gross":kalshi_gross,"kalshi_fee":kalshi_fee,"poly_gross":poly_gross,"poly_fee":poly_fee})
            }
            Self::Reset { time, starting } => {
                json!({"kind":"reset","time":time,"starting":starting})
            }
            Self::Open { trade: t } => json!({"kind":"open","trade":{
                "key":t.key,"asset":t.asset,"route":t.route,"kalshi_id":t.kalshi_id,"poly_id":t.poly_id,
                "kalshi_side_yes":t.kalshi_side_yes,"poly_side_yes":t.poly_side_yes,"kmult":t.kmult,"opened":t.opened,
                "window_start":t.window_start,"matures":t.matures,"qty":t.qty,"kalshi_cost":t.kalshi_cost,"poly_cost":t.poly_cost,
                "kalshi_fee":t.kalshi_fee,"poly_fee":t.poly_fee,"kalshi_reserve":t.kalshi_reserve,"poly_reserve":t.poly_reserve
            }}),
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
                "key":b.key,"asset":b.asset,"market_id":b.market_id,"side_yes":b.side_yes,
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
            Some("open") => {
                let t = &v["trade"];
                Ok(Self::Open {
                    trade: Trade {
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
                Ok(Self::BondOpen {
                    bond: Bond {
                        key: s(bd, "key")?,
                        venue: Venue::Poly,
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
    history: Vec<(u64, u64)>,
    take_profit: TakeProfitPolicy,
    bond_policy: BondPolicy,
    arb_disabled: bool,
    run_secs: u64,
}
impl State {
    fn bonds_locked(&self) -> u64 {
        self.bonds_open.iter().map(Bond::total).sum()
    }
    fn locked(&self) -> u64 {
        self.open.iter().map(Trade::total).sum::<u64>() + self.bonds_locked()
    }
    fn cash(&self) -> u64 {
        self.kalshi_cash + self.poly_cash
    }
    fn equity(&self) -> u64 {
        self.cash() + self.locked()
    }
    fn seen(&self, key: &str) -> bool {
        self.open.iter().any(|t| t.key == key) || self.settled.iter().any(|s| s.trade.key == key)
    }
    fn seen_bond(&self, key: &str) -> bool {
        self.bonds_open.iter().any(|b| b.key == key)
            || self.bonds_settled.iter().any(|s| s.bond.key == key)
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
        let mut probe = Self {
            starting: self.starting,
            kalshi_cash: self.kalshi_cash,
            poly_cash: self.poly_cash,
            open: self.open.clone(),
            bonds_open: self.bonds_open.clone(),
            take_profit: self.take_profit,
            bond_policy: self.bond_policy,
            arb_disabled: self.arb_disabled,
            run_secs: self.run_secs,
            ..Default::default()
        };
        probe.apply(event)
    }
    fn apply(&mut self, event: &Event) -> Result<()> {
        match event {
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
            Event::Runtime { secs } => {
                self.run_secs = self.run_secs.saturating_add(*secs);
            }
            Event::TakeProfit {
                key,
                time,
                first_observed,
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
                ensure!(
                    self.take_profit.enabled && self.take_profit.bps == *bps,
                    "take-profit policy changed"
                );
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
                ensure!(
                    self.take_profit.meets(t.total(), i128::from(*first_net))
                        && i128::from(*first_net)
                            <= i128::from(t.payout()) * 2 - i128::from(t.total()),
                    "first take-profit observation below target"
                );
                let kp = kalshi_gross - kalshi_fee;
                let pp = poly_gross - poly_fee;
                let net = i128::from(kp) + i128::from(pp) - i128::from(t.total());
                ensure!(
                    self.take_profit.meets(t.total(), net),
                    "take-profit target not met"
                );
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
                    trade: t,
                    closed: *time,
                    kalshi_payout: kp,
                    poly_payout: pp,
                    source: "TAKE_PROFIT",
                    exit_fee: kalshi_fee + poly_fee,
                    target_bps: Some(*bps),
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
                    arb_disabled: self.arb_disabled,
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
                self.open.push(t.clone());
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
                    t.payout()
                } else {
                    0
                };
                let pp = if t.poly_side_yes == *poly_yes {
                    t.payout()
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
                    trade: t,
                    closed: *time,
                    kalshi_payout: kp,
                    poly_payout: pp,
                    source: "VENUE_RESULTS",
                    exit_fee: 0,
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
                let total = bond.total();
                let locked = self.bonds_locked();
                let avail = self.bond_policy.available_budget(self.poly_cash, locked);
                ensure!(
                    total <= self.poly_cash && total <= avail,
                    "bonding allocation cap exceeded"
                );
                self.poly_cash -= total;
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
                self.poly_cash = self
                    .poly_cash
                    .checked_add(payout)
                    .context("Polymarket cash overflow")?;
                self.bonds_settled.push(SettledBond {
                    bond,
                    closed: *time,
                    outcome_yes: *outcome_yes,
                    payout,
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
    pub fn seen(&self, key: &str) -> bool {
        self.state.seen(key)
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
    ) -> Result<bool> {
        if self.seen(&key) || e.net < MIN_NET || opened >= window_end {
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
            kalshi_reserve: k.2,
            poly_reserve: p.2,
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
    pub fn bonds_locked(&self) -> u64 {
        self.state.bonds_locked()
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
    pub fn take_profit_close(
        &mut self,
        key: &str,
        time: u64,
        first_observed: u64,
        first_net: u64,
        k: markets::ExitQuote,
        p: markets::ExitQuote,
    ) -> Result<()> {
        self.commit(Event::TakeProfit {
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
    fn trade_rows(&self, closed_limit: Option<usize>) -> Vec<Value> {
        let s = &self.state;
        let now = crate::now();
        let usd = |x: u64| x as f64 / ONE as f64;
        let usdi = |x: i128| x as f64 / ONE as f64;
        let bond_route = |b: &Bond| {
            let side = if b.side_yes { "YES" } else { "NO" };
            let avg_cents = b.cost as f64 / (b.qty as f64 * ONE as f64) * 100.0;
            let mv = b
                .spot_move_bps
                .map(|m| format!(", move {:+.2}%", m as f64 / 100.0))
                .unwrap_or_default();
            format!(
                "Polymarket 5m {side} @ {avg_cents:.1}c ({}s left{mv})",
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
                    .filter(|(at, _)| now.saturating_sub(*at) <= MARK_TTL)
                    .map(|(_, n)| usdi(*n));
                json!({"strategy":"arb","asset":t.asset,"route":t.route,"opened":t.opened,"matures":t.matures,"closed":Value::Null,"qty":t.qty,"cost":usd(t.cost()),"fees":usd(t.fees()),"reserve":usd(t.reserve()),"payout":Value::Null,"net":Value::Null,"estimated_net":usdi(i128::from(t.payout())-i128::from(t.total())),"current_net":mark,"current_return_pct":mark.map(|n| n / usd(t.total()) * 100.0),"settlement_source":Value::Null,"awaiting_settlement":now>=t.matures})
            })
            .collect();
        open.extend(s.bonds_open.iter().map(|b| {
            json!({"strategy":"bond","asset":b.asset,"route":bond_route(b),"opened":b.opened,"matures":b.matures,"closed":Value::Null,"qty":b.qty,"cost":usd(b.cost),"fees":usd(b.fee),"reserve":0.0,"payout":Value::Null,"net":Value::Null,"estimated_net":usdi(b.est_net()),"current_net":Value::Null,"current_return_pct":Value::Null,"settlement_source":Value::Null,"awaiting_settlement":now>=b.window_start+bonding::WINDOW_SECS,"won":Value::Null})
        }));
        let mut settled: Vec<Value> = s
            .settled
            .iter()
            .map(|st| {
                let t = &st.trade;
                let payout = st.kalshi_payout + st.poly_payout;
                json!({"strategy":"arb","asset":t.asset,"route":t.route,"opened":t.opened,"matures":t.matures,"closed":st.closed,"qty":t.qty,"cost":usd(t.cost()),"fees":usd(t.fees()),"reserve":usd(t.reserve()),"payout":usd(payout),"net":usdi(i128::from(payout)-i128::from(t.total())),"current_net":Value::Null,"settlement_source":st.source,"exit_fees":usd(st.exit_fee),"target_pct":st.target_bps.map(|v|v as f64/100.0),"return_pct":usdi(i128::from(payout)-i128::from(t.total()))/usd(t.total())*100.0})
            })
            .collect();
        settled.extend(s.bonds_settled.iter().map(|st| {
            let b = &st.bond;
            json!({"strategy":"bond","asset":b.asset,"route":bond_route(b),"opened":b.opened,"matures":b.matures,"closed":st.closed,"qty":b.qty,"cost":usd(b.cost),"fees":usd(b.fee),"reserve":0.0,"payout":usd(st.payout),"net":usdi(st.net()),"current_net":Value::Null,"settlement_source":"POLY_5M_BOND","return_pct":usdi(st.net())/usd(b.total())*100.0,"won":st.won()})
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
        json!({"starting":usd(s.starting),"cash":usd(s.cash()),"kalshi_cash":usd(s.kalshi_cash),"poly_cash":usd(s.poly_cash),"locked":usd(s.locked()),"balance":usd(s.equity()),"profit":usd(s.equity())-usd(s.starting),"return_pct":percent(s.equity()),"open_count":s.open.len(),"pending_count":s.open.iter().filter(|t|sampled_at>=t.matures).count(),"settled_count":s.settled.iter().filter(|t|t.source=="VENUE_RESULTS").count(),"closed_count":s.settled.len(),"take_profit_count":s.settled.iter().filter(|t|t.source=="TAKE_PROFIT").count(),"take_profit_profit":realized_by_source("TAKE_PROFIT"),"settlement_profit":realized_by_source("VENUE_RESULTS"),"take_profit_enabled":s.take_profit.enabled,"take_profit_pct":s.take_profit.bps as f64/100.0,"arb_enabled":!s.arb_disabled,"scanner_running":self.running,"run_secs":self.active_run_secs(sampled_at),"run_sampled_at":sampled_at,"total_opened":s.open.len()+s.settled.len(),"wins":wins,"losses":losses,"breakeven":breakeven,"trades":self.trade_rows(Some(100)),"history":history.iter().map(|(time,equity)|json!({"time":time,"balance":usd(*equity),"return_pct":percent(*equity)})).collect::<Vec<_>>(),"faulted":self.faulted,"legacy_present":self.legacy_present})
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
        let locked = s.bonds_locked();
        let cap = s.bond_policy.poly_cap(s.poly_cash, locked);
        let available = s.bond_policy.available_budget(s.poly_cash, locked);
        let arb_reserve = s.poly_cash.saturating_sub(available);
        let pending = s
            .bonds_open
            .iter()
            .filter(|b| now >= b.window_start + bonding::WINDOW_SECS)
            .count();
        let mut rows: Vec<Value> = Vec::new();
        for b in s.bonds_open.iter().rev() {
            let avg_price = b.cost as f64 / (b.qty as f64 * ONE as f64);
            rows.push(json!({
                "key": b.key,
                "venue": "Polymarket US 5m",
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
                "awaiting_settlement": now >= b.window_start + bonding::WINDOW_SECS,
                "won": Value::Null,
            }));
        }
        for st in s.bonds_settled.iter().rev().take(20) {
            let b = &st.bond;
            let avg_price = b.cost as f64 / (b.qty as f64 * ONE as f64);
            rows.push(json!({
                "key": b.key,
                "venue": "Polymarket US 5m",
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
    let strategy_filter = filters.iter().any(|f| matches!(*f, "arb" | "bond"));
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
            .take_profit_close("BTC:0", 20, 15, 124_499, k, poly)
            .is_err());
        assert!(p
            .take_profit_close("BTC:0", 20, 20, 124_500, k, poly)
            .is_err());
        assert!(p
            .take_profit_close("BTC:0", 40, 20, 124_500, k, poly)
            .is_err());
        assert!(p
            .take_profit_close("BTC:0", 20, 15, 124_500, low, poly)
            .is_err());
        assert!(p
            .take_profit_close("BTC:0", 900, 895, 124_500, k, poly)
            .is_err());
        p.set_take_profit(false, 300).unwrap();
        assert!(p
            .take_profit_close("BTC:0", 20, 15, 124_500, k, poly)
            .is_err());
        p.set_take_profit(true, 300).unwrap();
        assert!(p.take_profit_policy().meets(4_150_000, 124_500));
        assert!(!p.take_profit_policy().meets(4_150_000, 124_499));
        p.take_profit_close("BTC:0", 20, 15, 124_500, k, poly)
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
            .take_profit_close("BTC:0", 25, 20, 124_500, k, poly)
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
        assert_eq!(p.snapshot()["trades"][0]["current_net"], 0.1);
        drop(p);
        fs::remove_file(r.join(FILE)).unwrap();
        fs::remove_dir(r).unwrap();
    }
    #[test]
    fn bonding_shares_main_poly_cash_with_allocation_cap_and_replays() {
        let r = root();
        // $100 starting -> $50 Kalshi, $50 Polymarket; default 25% cap = $12.50 max for bonding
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
            qty: 10,
            cost: 9_500_000,
            fee: 10_000,
            spot_move_bps: Some(35),
            tier: 2,
        };
        p.open_bond(b1.clone()).unwrap();
        // Kalshi cash untouched ($50), Polymarket cash reduced by $9.51, equity unchanged ($100)
        assert_eq!(p.cash_by_venue(), (50 * ONE, 40_490_000));
        assert_eq!(p.bonds_locked(), 9_510_000);
        assert_eq!(p.equity(), 100 * ONE);
        // Second bond of $5 would exceed $12.50 (25% of $50) cap -> rejected to protect arb cash
        let b2 = Bond {
            key: format!("P5M:ETH:{start}"),
            asset: "ETH".into(),
            market_id: "cpc-eth-updown-5m-test".into(),
            qty: 5,
            cost: 4_750_000,
            fee: 10_000,
            ..b1.clone()
        };
        assert!(p.open_bond(b2).is_err());
        // Settle win -> credits $10 back to main Polymarket cash (+$0.49 net profit)
        let settled = p.settle_bond(&b1.key, start + 365, true).unwrap().unwrap();
        assert!(settled.won());
        assert_eq!(p.cash_by_venue(), (50 * ONE, 50_490_000));
        assert_eq!(p.equity(), 100_490_000);
        assert_eq!(p.bonds_locked(), 0);
        drop(p);
        // Replay from disk preserves main balance and bonding stats
        let p = Ledger::load(&r, 99 * ONE, start + 400).unwrap();
        assert_eq!(p.cash_by_venue(), (50 * ONE, 50_490_000));
        assert_eq!(p.bonding_snapshot()["wins"].as_u64(), Some(1));
        drop(p);
        fs::remove_file(r.join(FILE)).unwrap();
        fs::remove_dir(r).unwrap();
    }
}
