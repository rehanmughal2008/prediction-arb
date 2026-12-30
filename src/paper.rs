use crate::markets::{Estimate, ONE};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
};

const FILE: &str = "paper-trades.jsonl";
const MIN_NET: i128 = 20_000;
const SETTLEMENT_DELAY: u64 = 60;

#[derive(Clone, Debug)]
pub struct Trade {
    pub key: String,
    pub asset: String,
    pub route: String,
    pub kalshi_id: String,
    pub poly_id: String,
    pub kalshi_side_yes: bool,
    pub poly_side_yes: bool,
    pub opened: u64,
    pub matures: u64,
    pub qty: u64,
    pub cost: u64,
    pub fees: u64,
    pub reserve: u64,
}
impl Trade {
    pub fn total(&self) -> u64 {
        self.cost + self.fees + self.reserve
    }
    pub fn payout(&self) -> u64 {
        self.qty * ONE
    }
}
#[derive(Clone, Debug)]
enum Event {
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
        actual_payout: Option<u64>,
        source: String,
    },
}
impl Event {
    fn to_json(&self) -> Value {
        match self {
            Self::Reset { time, starting } => {
                json!({"kind":"reset","time":time,"starting":starting})
            }
            Self::Open { trade: t } => {
                json!({
                    "kind":"open",
                    "trade":{
                        "key":t.key,
                        "asset":t.asset,
                        "route":t.route,
                        "kalshi_id":t.kalshi_id,
                        "poly_id":t.poly_id,
                        "kalshi_side_yes":t.kalshi_side_yes,
                        "poly_side_yes":t.poly_side_yes,
                        "opened":t.opened,
                        "matures":t.matures,
                        "qty":t.qty,
                        "cost":t.cost,
                        "fees":t.fees,
                        "reserve":t.reserve
                    }
                })
            }
            Self::Settle {
                key,
                time,
                actual_payout,
                source,
            } => {
                json!({"kind":"settle","key":key,"time":time,"actual_payout":actual_payout,"source":source})
            }
        }
    }
    fn from_json(v: Value) -> Result<Self> {
        fn n(v: &Value, k: &str) -> Result<u64> {
            v.get(k)
                .and_then(Value::as_u64)
                .with_context(|| format!("missing or invalid paper field {k}"))
        }
        fn s(v: &Value, k: &str) -> Result<String> {
            v.get(k)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .with_context(|| format!("missing or invalid paper field {k}"))
        }
        match v["kind"].as_str() {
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
                        kalshi_id: t
                            .get("kalshi_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        poly_id: t
                            .get("poly_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        kalshi_side_yes: t
                            .get("kalshi_side_yes")
                            .and_then(Value::as_bool)
                            .unwrap_or(true),
                        poly_side_yes: t
                            .get("poly_side_yes")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        opened: n(t, "opened")?,
                        matures: n(t, "matures")?,
                        qty: n(t, "qty")?,
                        cost: n(t, "cost")?,
                        fees: n(t, "fees")?,
                        reserve: n(t, "reserve")?,
                    },
                })
            }
            Some("settle") => Ok(Self::Settle {
                key: s(&v, "key")?,
                time: n(&v, "time")?,
                actual_payout: v.get("actual_payout").and_then(Value::as_u64),
                source: v
                    .get("source")
                    .and_then(Value::as_str)
                    .unwrap_or("MODEL_ASSUMED")
                    .to_owned(),
            }),
            _ => anyhow::bail!("unknown paper ledger record"),
        }
    }
}
#[derive(Clone)]
struct SettledTrade {
    trade: Trade,
    closed: u64,
    payout: u64,
    source: String,
}
#[derive(Clone, Default)]
struct State {
    starting: u64,
    cash: u64,
    open: Vec<Trade>,
    settled: Vec<SettledTrade>,
    history: Vec<(u64, u64)>,
}
impl State {
    fn locked(&self) -> u64 {
        self.open.iter().map(Trade::total).sum()
    }
    fn equity(&self) -> u64 {
        self.cash + self.locked()
    }
    fn seen(&self, key: &str) -> bool {
        self.open.iter().any(|t| t.key == key)
            || self.settled.iter().any(|s| s.trade.key == key)
    }
    fn apply(&mut self, event: &Event) -> Result<()> {
        match event {
            Event::Reset { time, starting } => {
                ensure!(
                    (ONE..=100_000 * ONE).contains(starting),
                    "invalid starting paper balance"
                );
                *self = Self {
                    starting: *starting,
                    cash: *starting,
                    history: vec![(*time, *starting)],
                    ..Default::default()
                };
            }
            Event::Open { trade: t } => {
                ensure!(
                    self.starting > 0 && !self.seen(&t.key),
                    "duplicate or uninitialized paper trade"
                );
                ensure!(
                    t.qty > 0
                        && t.qty <= 1000
                        && t.cost <= 1000 * ONE
                        && t.fees <= 1000 * ONE
                        && t.reserve <= 1000 * ONE,
                    "invalid paper trade amounts"
                );
                ensure!(
                    t.total() <= self.cash
                        && i128::from(t.payout()) - i128::from(t.total()) >= MIN_NET,
                    "insufficient cash or nonprofitable paper trade"
                );
                ensure!(t.matures > t.opened, "invalid paper maturity");
                self.cash -= t.total();
                self.open.push(t.clone());
                self.history.push((t.opened, self.equity()));
            }
            Event::Settle {
                key,
                time,
                actual_payout,
                source,
            } => {
                let i = self
                    .open
                    .iter()
                    .position(|t| &t.key == key)
                    .context("paper position absent")?;
                ensure!(
                    *time >= self.open[i].matures,
                    "paper settlement before maturity"
                );
                let t = self.open.remove(i);
                let payout = actual_payout.unwrap_or_else(|| t.payout());
                ensure!(
                    payout <= t.qty.saturating_mul(2 * ONE),
                    "invalid settlement payout"
                );
                self.cash = self
                    .cash
                    .checked_add(payout)
                    .context("paper cash overflow")?;
                self.settled.push(SettledTrade {
                    trade: t,
                    closed: *time,
                    payout,
                    source: source.clone(),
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
    live_marks: HashMap<String, i128>,
    faulted: bool,
}
impl Ledger {
    pub fn load(root: &Path, starting: u64, time: u64) -> Result<Self> {
        let path = root.join(FILE);
        if let Ok(meta) = fs::symlink_metadata(&path) {
            ensure!(
                meta.file_type().is_file(),
                "paper ledger is not a regular file"
            );
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&path)?;
        file.try_lock()
            .context("paper ledger already open; stop the other scanner")?;
        let mut data = String::new();
        file.read_to_string(&mut data)?;
        let mut ledger = Self {
            file,
            state: State::default(),
            live_marks: HashMap::new(),
            faulted: false,
        };
        if data.is_empty() {
            ledger.reset(starting, time)?;
        } else {
            ensure!(
                data.ends_with('\n'),
                "paper ledger incomplete; inspect before restarting"
            );
            for line in data.lines() {
                let event: Event = Event::from_json(
                    serde_json::from_str(line).context("invalid paper ledger record")?,
                )?;
                ledger.state.apply(&event)?;
            }
            ensure!(
                ledger.state.starting > 0,
                "paper ledger has no starting balance"
            );
        }
        Ok(ledger)
    }
    fn commit(&mut self, event: Event) -> Result<()> {
        ensure!(
            !self.faulted,
            "paper ledger write failed; restart after inspecting file"
        );
        let mut next = self.state.clone();
        next.apply(&event)?;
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
        self.state = next;
        Ok(())
    }
    pub fn reset(&mut self, starting: u64, time: u64) -> Result<()> {
        self.live_marks.clear();
        self.commit(Event::Reset { starting, time })
    }
    pub fn clear_and_archive(&mut self, archive_dir: &Path, starting: u64, time: u64) -> Result<()> {
        let mut data = Vec::new();
        self.file.seek(SeekFrom::Start(0))?;
        self.file.read_to_end(&mut data)?;
        if !data.is_empty() {
            fs::write(archive_dir.join(FILE), &data)?;
        }
        self.file.set_len(0)?;
        self.file.seek(SeekFrom::Start(0))?;
        self.file.sync_data()?;
        self.state = State::default();
        self.live_marks.clear();
        self.faulted = false;
        self.commit(Event::Reset { starting, time })
    }
    pub fn starting(&self) -> u64 {
        self.state.starting
    }
    pub fn equity(&self) -> u64 {
        self.state.equity()
    }
    pub fn cash(&self) -> u64 {
        self.state.cash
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
    pub fn update_mark(&mut self, key: String, mark_net: i128) {
        self.live_marks.insert(key, mark_net);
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
        opened: u64,
        window_end: u64,
        e: Estimate,
    ) -> Result<bool> {
        if self.seen(&key) || e.net < MIN_NET || opened >= window_end {
            return Ok(false);
        }
        let trade = Trade {
            key,
            asset,
            route,
            kalshi_id,
            poly_id,
            kalshi_side_yes,
            poly_side_yes,
            opened,
            matures: window_end.saturating_add(SETTLEMENT_DELAY),
            qty: e.qty,
            cost: e.yes_cost + e.no_cost,
            fees: e.fees,
            reserve: e.buffer,
        };
        if trade.total() > self.cash() {
            return Ok(false);
        }
        self.commit(Event::Open { trade })?;
        Ok(true)
    }
    pub fn settle_one(
        &mut self,
        key: &str,
        time: u64,
        actual_payout: Option<u64>,
        source: &str,
    ) -> Result<()> {
        self.commit(Event::Settle {
            key: key.to_owned(),
            time,
            actual_payout,
            source: source.to_owned(),
        })?;
        self.live_marks.remove(key);
        Ok(())
    }
    #[allow(dead_code)]
    pub fn settle_due(&mut self, time: u64) -> Result<()> {
        let keys: Vec<_> = self
            .state
            .open
            .iter()
            .filter(|t| t.matures <= time)
            .map(|t| t.key.clone())
            .collect();
        for key in keys {
            self.settle_one(&key, time, None, "MODEL_ASSUMED")?;
        }
        Ok(())
    }
    pub fn snapshot(&self) -> Value {
        let s = &self.state;
        let usd = |x: u64| x as f64 / ONE as f64;
        let usdi = |x: i128| x as f64 / ONE as f64;
        let percent = |x: u64| (x as f64 / s.starting as f64 - 1.0) * 100.0;
        let mut wins = 0u64;
        let mut losses = 0u64;
        let mut breakeven = 0u64;
        for st in &s.settled {
            let net = i128::from(st.payout) - i128::from(st.trade.total());
            if net > 0 {
                wins += 1;
            } else if net < 0 {
                losses += 1;
            } else {
                breakeven += 1;
            }
        }
        let open_rows = s.open.iter().map(|t| {
            let est_net = i128::from(t.payout()) - i128::from(t.total());
            let current_net = self.live_marks.get(&t.key).copied().map(usdi);
            json!({
                "asset": t.asset,
                "route": t.route,
                "opened": t.opened,
                "matures": t.matures,
                "closed": Value::Null,
                "qty": t.qty,
                "cost": usd(t.cost),
                "fees": usd(t.fees),
                "reserve": usd(t.reserve),
                "payout": usd(t.payout()),
                "net": usdi(est_net),
                "current_net": current_net,
                "settlement_source": Value::Null
            })
        });
        let settled_rows = s.settled.iter().rev().take(100).map(|st| {
            let t = &st.trade;
            let actual_net = i128::from(st.payout) - i128::from(t.total());
            json!({
                "asset": t.asset,
                "route": t.route,
                "opened": t.opened,
                "matures": t.matures,
                "closed": st.closed,
                "qty": t.qty,
                "cost": usd(t.cost),
                "fees": usd(t.fees),
                "reserve": usd(t.reserve),
                "payout": usd(st.payout),
                "net": usdi(actual_net),
                "current_net": Value::Null,
                "settlement_source": st.source
            })
        });
        let trades: Vec<Value> = open_rows.chain(settled_rows).collect();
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
        json!({
            "starting": usd(s.starting),
            "cash": usd(s.cash),
            "locked": usd(s.locked()),
            "balance": usd(s.equity()),
            "profit": usd(s.equity()) - usd(s.starting),
            "return_pct": percent(s.equity()),
            "open_count": s.open.len(),
            "settled_count": s.settled.len(),
            "total_opened": s.open.len() + s.settled.len(),
            "wins": wins,
            "losses": losses,
            "breakeven": breakeven,
            "trades": trades,
            "history": history.iter().map(|(time, equity)| {
                json!({"time": time, "balance": usd(*equity), "return_pct": percent(*equity)})
            }).collect::<Vec<_>>(),
            "faulted": self.faulted
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paper_ledger_lifecycle_and_restart() {
        let root = std::env::temp_dir().join(format!(
            "paper-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let mut p = Ledger::load(&root, 10 * ONE, 1).unwrap();
        let e = Estimate {
            qty: 5,
            yes_cost: 2 * ONE,
            no_cost: 2 * ONE,
            fees: 100_000,
            buffer: 50_000,
            net: 850_000,
        };
        assert!(p
            .open(
                "BTC:0".into(),
                "BTC".into(),
                "test".into(),
                "K1".into(),
                "P1".into(),
                true,
                false,
                10,
                900,
                e
            )
            .unwrap());
        p.update_mark("BTC:0".into(), 500_000);
        assert_eq!(p.snapshot()["trades"][0]["current_net"], 0.5);
        assert!(!p
            .open(
                "BTC:0".into(),
                "BTC".into(),
                "test".into(),
                "K1".into(),
                "P1".into(),
                true,
                false,
                11,
                900,
                e
            )
            .unwrap());
        assert!(!p
            .open(
                "ETH:0".into(),
                "ETH".into(),
                "test".into(),
                "K2".into(),
                "P2".into(),
                true,
                false,
                12,
                900,
                Estimate { net: -1, ..e }
            )
            .unwrap());
        assert!(Ledger::load(&root, 10 * ONE, 12).is_err());
        assert_eq!(p.cash(), 5_850_000);
        assert_eq!(p.snapshot()["balance"], 10.0);
        p.settle_due(959).unwrap();
        assert_eq!(p.snapshot()["settled_count"], 0);
        drop(p);
        let mut p = Ledger::load(&root, 99 * ONE, 50).unwrap();
        p.settle_one("BTC:0", 960, Some(5 * ONE), "ACTUAL").unwrap();
        assert_eq!(p.cash(), 10_850_000);
        assert_eq!(p.snapshot()["wins"], 1);
        assert_eq!(p.snapshot()["losses"], 0);
        assert_eq!(p.snapshot()["trades"][0]["settlement_source"], "ACTUAL");
        assert!((p.snapshot()["return_pct"].as_f64().unwrap() - 8.5).abs() < 1e-9);
        assert!(p.seen("BTC:0"));
        p.reset(20 * ONE, 1000).unwrap();
        assert_eq!(p.cash(), 20 * ONE);
        assert_eq!(p.snapshot()["settled_count"], 0);
        drop(p);
        fs::remove_file(root.join(FILE)).unwrap();
        fs::remove_dir(root).unwrap();
    }
}
