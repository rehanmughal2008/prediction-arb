use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::{collections::VecDeque, path::Path};

pub const FILE: &str = "research-logs.db";
pub const PRICE_HISTORY_SECS: u64 = 3600;

pub struct MarketRow {
    pub unix_time: u64,
    pub venue: String,
    pub event: String,
    pub contracts: u64,
    pub yes_cost: f64,
    pub no_cost: f64,
    pub acquisition: f64,
    pub fees: f64,
    pub buffer: f64,
    pub net: f64,
    pub latency_ms: u64,
    pub status: String,
    pub route: String,
}

pub struct PriceRow {
    pub unix_time: u64,
    pub asset: String,
    pub venue: String,
    pub market_id: String,
    pub yes_ask: Option<f64>,
    pub no_ask: Option<f64>,
}

pub struct ForwardRow {
    pub unix_time: u64,
    pub kalshi: String,
    pub poly: String,
    pub qty: u64,
    pub initial_net: f64,
    pub forward_net: Option<f64>,
    pub status: String,
}

fn open_db(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path).context("open SQLite research database")?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 5000;
         PRAGMA temp_store = MEMORY;
         CREATE TABLE IF NOT EXISTS markets (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             unix_time INTEGER NOT NULL,
             venue TEXT NOT NULL,
             event TEXT NOT NULL,
             contracts INTEGER NOT NULL,
             yes_cost REAL NOT NULL,
             no_cost REAL NOT NULL,
             acquisition REAL NOT NULL,
             fees REAL NOT NULL,
             buffer REAL NOT NULL,
             net REAL NOT NULL,
             latency_ms INTEGER NOT NULL,
             status TEXT NOT NULL,
             route TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_markets_time ON markets(unix_time);
         CREATE TABLE IF NOT EXISTS prices (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             unix_time INTEGER NOT NULL,
             asset TEXT NOT NULL,
             venue TEXT NOT NULL,
             market_id TEXT NOT NULL,
             yes_ask REAL,
             no_ask REAL
         );
         CREATE INDEX IF NOT EXISTS idx_prices_time ON prices(unix_time);
         CREATE TABLE IF NOT EXISTS forward (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             unix_time INTEGER NOT NULL,
             kalshi TEXT NOT NULL,
             poly TEXT NOT NULL,
             qty INTEGER NOT NULL,
             initial_net REAL NOT NULL,
             forward_net REAL,
             status TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS observed_markets (
             market_id TEXT PRIMARY KEY,
             venue TEXT NOT NULL,
             asset TEXT NOT NULL,
             timeframe TEXT NOT NULL,
             window_start INTEGER NOT NULL,
             window_end INTEGER NOT NULL,
             target_usd REAL,
             outcome_yes INTEGER,
             resolved_at INTEGER,
             attempts INTEGER NOT NULL DEFAULT 0,
             last_checked INTEGER NOT NULL DEFAULT 0
         );
         CREATE INDEX IF NOT EXISTS idx_observed_pending ON observed_markets(outcome_yes, window_end);",
    )
    .context("initialize SQLite research schema")?;
    Ok(conn)
}

#[derive(Clone, Debug)]
pub struct ObservedMarketRow {
    pub market_id: String,
    pub venue: String,
    pub asset: String,
    pub timeframe: String,
    pub window_start: u64,
    pub window_end: u64,
    pub target_usd: Option<f64>,
}

pub fn record_observed_markets(path: &Path, rows: &[ObservedMarketRow]) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let _io = crate::controls::RESEARCH_IO
        .lock()
        .map_err(|_| anyhow::anyhow!("research storage unavailable"))?;
    let mut conn = open_db(path)?;
    let tx = conn
        .transaction()
        .context("start observed_markets transaction")?;
    {
        let mut stmt = tx.prepare(
            "INSERT OR IGNORE INTO observed_markets (market_id, venue, asset, timeframe, window_start, window_end, target_usd)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        for r in rows {
            stmt.execute(params![
                r.market_id,
                r.venue,
                r.asset,
                r.timeframe,
                r.window_start as i64,
                r.window_end as i64,
                r.target_usd,
            ])?;
        }
    }
    tx.commit().context("commit observed_markets batch")?;
    Ok(())
}

pub fn due_observed_markets(
    path: &Path,
    at: u64,
    settle_delay: u64,
    limit: usize,
) -> Result<Vec<ObservedMarketRow>> {
    let _io = crate::controls::RESEARCH_IO
        .lock()
        .map_err(|_| anyhow::anyhow!("research storage unavailable"))?;
    let conn = open_db(path)?;
    let max_window_end = at.saturating_sub(settle_delay) as i64;
    let min_window_end = at.saturating_sub(7 * 86_400) as i64;
    let mut stmt = conn.prepare(
        "SELECT market_id, venue, asset, timeframe, window_start, window_end, target_usd
         FROM observed_markets
         WHERE outcome_yes IS NULL
           AND window_end <= ?1
           AND window_end >= ?2
         ORDER BY attempts ASC, last_checked ASC, window_end ASC
         LIMIT ?3",
    )?;
    let rows = stmt
        .query_map(params![max_window_end, min_window_end, limit as i64], |r| {
            Ok(ObservedMarketRow {
                market_id: r.get(0)?,
                venue: r.get(1)?,
                asset: r.get(2)?,
                timeframe: r.get(3)?,
                window_start: r.get::<_, i64>(4)?.max(0) as u64,
                window_end: r.get::<_, i64>(5)?.max(0) as u64,
                target_usd: r.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn update_observed_market(
    path: &Path,
    market_id: &str,
    outcome_yes: Option<bool>,
    checked_at: u64,
) -> Result<()> {
    let _io = crate::controls::RESEARCH_IO
        .lock()
        .map_err(|_| anyhow::anyhow!("research storage unavailable"))?;
    let conn = open_db(path)?;
    match outcome_yes {
        Some(v) => {
            conn.execute(
                "UPDATE observed_markets
                 SET outcome_yes = ?1, resolved_at = ?2, last_checked = ?2
                 WHERE market_id = ?3",
                params![i64::from(v), checked_at as i64, market_id],
            )?;
        }
        None => {
            conn.execute(
                "UPDATE observed_markets
                 SET attempts = attempts + 1, last_checked = ?1
                 WHERE market_id = ?2",
                params![checked_at as i64, market_id],
            )?;
        }
    }
    Ok(())
}

pub fn checkpoint(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let conn = Connection::open(path).context("open SQLite database for checkpoint")?;
    conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA wal_checkpoint(TRUNCATE);")
        .context("checkpoint SQLite WAL before archiving")?;
    Ok(())
}

pub fn insert_batch(
    path: &Path,
    markets: &[MarketRow],
    prices: &[PriceRow],
    forwards: &[ForwardRow],
) -> Result<()> {
    if markets.is_empty() && prices.is_empty() && forwards.is_empty() {
        return Ok(());
    }
    let mut conn = open_db(path)?;
    let tx = conn
        .transaction()
        .context("start SQLite research transaction")?;
    if !markets.is_empty() {
        let mut stmt = tx.prepare(
            "INSERT INTO markets (unix_time, venue, event, contracts, yes_cost, no_cost, acquisition, fees, buffer, net, latency_ms, status, route)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        )?;
        for r in markets {
            stmt.execute(params![
                r.unix_time as i64,
                &r.venue,
                &r.event,
                r.contracts as i64,
                r.yes_cost,
                r.no_cost,
                r.acquisition,
                r.fees,
                r.buffer,
                r.net,
                r.latency_ms as i64,
                &r.status,
                &r.route,
            ])?;
        }
    }
    if !prices.is_empty() {
        let mut stmt = tx.prepare(
            "INSERT INTO prices (unix_time, asset, venue, market_id, yes_ask, no_ask)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        for r in prices {
            if valid_price(r.yes_ask).is_none() || valid_price(r.no_ask).is_none() {
                continue;
            }
            stmt.execute(params![
                r.unix_time as i64,
                &r.asset,
                &r.venue,
                &r.market_id,
                r.yes_ask,
                r.no_ask,
            ])?;
        }
    }
    if !forwards.is_empty() {
        let mut stmt = tx.prepare(
            "INSERT INTO forward (unix_time, kalshi, poly, qty, initial_net, forward_net, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        for r in forwards {
            stmt.execute(params![
                r.unix_time as i64,
                &r.kalshi,
                &r.poly,
                r.qty as i64,
                r.initial_net,
                r.forward_net,
                &r.status,
            ])?;
        }
    }
    tx.commit().context("commit SQLite research batch")?;
    Ok(())
}

fn market_json(row: &rusqlite::Row<'_>) -> rusqlite::Result<(i64, Option<Value>)> {
    let id: i64 = row.get(0)?;
    let time = u64::try_from(row.get::<_, i64>(1)?).ok();
    let venue: String = row.get(2)?;
    let event: String = row.get(3)?;
    let qty = u64::try_from(row.get::<_, i64>(4)?).ok();
    let yes_cost: f64 = row.get(5)?;
    let no_cost: f64 = row.get(6)?;
    let cost: f64 = row.get(7)?;
    let fees: f64 = row.get(8)?;
    let buffer: f64 = row.get(9)?;
    let net: f64 = row.get(10)?;
    let latency = u64::try_from(row.get::<_, i64>(11)?).ok();
    let status: String = row.get(12)?;
    let route: String = row.get(13)?;
    let (Some(time), Some(qty), Some(latency)) = (time, qty, latency) else {
        return Ok((id, None));
    };
    if qty == 0
        || ![yes_cost, no_cost, cost, fees, buffer, net]
            .iter()
            .all(|n| n.is_finite())
    {
        return Ok((id, None));
    }
    Ok((
        id,
        Some(json!({
            "time": time,
            "venue": venue,
            "event": event,
            "qty": qty,
            "yes_price": yes_cost / qty as f64,
            "no_price": no_cost / qty as f64,
            "yes_cost": yes_cost,
            "no_cost": no_cost,
            "cost": cost,
            "fees": fees,
            "buffer": buffer,
            "net": net,
            "latency": latency,
            "status": status,
            "route": route,
            "signal": status == "REVIEWED_ESTIMATE"
        })),
    ))
}

fn valid_price(p: Option<f64>) -> Option<Option<f64>> {
    match p {
        None => Some(None),
        Some(v) if v.is_finite() && (0.0..=1.0).contains(&v) => Some(Some(v)),
        Some(_) => None,
    }
}

fn price_json(
    row: &rusqlite::Row<'_>,
    cutoff: u64,
    now: u64,
) -> rusqlite::Result<(i64, Option<Value>)> {
    let id: i64 = row.get(0)?;
    let time = u64::try_from(row.get::<_, i64>(1)?).ok();
    let asset: String = row.get(2)?;
    let venue: String = row.get(3)?;
    let market_id: String = row.get(4)?;
    let yes: Option<f64> = row.get(5)?;
    let no: Option<f64> = row.get(6)?;
    let Some(time) = time else {
        return Ok((id, None));
    };
    if !(cutoff..=now).contains(&time) {
        return Ok((id, None));
    }
    let (Some(yes), Some(no)) = (valid_price(yes), valid_price(no)) else {
        return Ok((id, None));
    };
    Ok((
        id,
        Some(json!({
            "time": time,
            "asset": asset,
            "venue": venue,
            "market_id": market_id,
            "yes": yes,
            "no": no
        })),
    ))
}

#[derive(Default)]
pub struct ResearchCache {
    epoch: u64,
    initialized: bool,
    last_market_id: i64,
    last_price_id: i64,
    last_forward_id: i64,
    pub rows: VecDeque<Value>,
    pub prices: VecDeque<Value>,
    pub forward: [u64; 3],
}

impl ResearchCache {
    fn reset(&mut self, epoch: u64) {
        *self = Self {
            epoch,
            ..Self::default()
        };
    }

    pub fn refresh(&mut self, root: &Path, now: u64, epoch: u64) -> Result<()> {
        if self.epoch != epoch {
            self.reset(epoch);
        }
        let _io = crate::controls::RESEARCH_IO
            .lock()
            .map_err(|_| anyhow::anyhow!("research storage unavailable"))?;
        let db_path = root.join(FILE);
        if !db_path.exists() {
            self.reset(epoch);
            return Ok(());
        }
        let conn = open_db(&db_path)?;
        let cutoff = now.saturating_sub(PRICE_HISTORY_SECS);

        if self.initialized {
            let max_m: i64 =
                conn.query_row("SELECT COALESCE(MAX(id), 0) FROM markets", [], |r| r.get(0))?;
            let max_p: i64 =
                conn.query_row("SELECT COALESCE(MAX(id), 0) FROM prices", [], |r| r.get(0))?;
            let max_f: i64 =
                conn.query_row("SELECT COALESCE(MAX(id), 0) FROM forward", [], |r| r.get(0))?;
            if max_m < self.last_market_id
                || max_p < self.last_price_id
                || max_f < self.last_forward_id
            {
                self.reset(epoch);
            }
        }

        if !self.initialized {
            // Cold load: indexed queries only (last 1,000 markets, 1-hour price window, SQL forward sums).
            let mut stmt = conn.prepare(
                "SELECT id, unix_time, venue, event, contracts, yes_cost, no_cost, acquisition, fees, buffer, net, latency_ms, status, route
                 FROM markets ORDER BY id DESC LIMIT 1000",
            )?;
            let mut fetched = Vec::new();
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let (id, val) = market_json(row)?;
                if id > self.last_market_id {
                    self.last_market_id = id;
                }
                if let Some(v) = val {
                    fetched.push(v);
                }
            }
            fetched.reverse();
            self.rows = fetched.into();

            let mut stmt = conn.prepare(
                "SELECT id, unix_time, asset, venue, market_id, yes_ask, no_ask
                 FROM prices WHERE unix_time >= ?1 AND unix_time <= ?2 ORDER BY id ASC",
            )?;
            let mut rows = stmt.query(params![cutoff as i64, now as i64])?;
            while let Some(row) = rows.next()? {
                let (_, val) = price_json(row, cutoff, now)?;
                if let Some(v) = val {
                    self.prices.push_back(v);
                }
            }
            self.last_price_id =
                conn.query_row("SELECT COALESCE(MAX(id), 0) FROM prices", [], |r| r.get(0))?;

            let (max_f, total, survived, available): (i64, i64, i64, i64) = conn.query_row(
                "SELECT COALESCE(MAX(id), 0), COUNT(*),
                        COALESCE(SUM(CASE WHEN status = 'SURVIVED_MODEL_ONLY' THEN 1 ELSE 0 END), 0),
                        COALESCE(SUM(CASE WHEN forward_net IS NOT NULL THEN 1 ELSE 0 END), 0)
                 FROM forward",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
            self.last_forward_id = max_f;
            self.forward = [
                total.max(0) as u64,
                survived.max(0) as u64,
                available.max(0) as u64,
            ];
            self.initialized = true;
        } else {
            // Incremental refresh: read only rows inserted since the last poll.
            let mut stmt = conn.prepare(
                "SELECT id, unix_time, venue, event, contracts, yes_cost, no_cost, acquisition, fees, buffer, net, latency_ms, status, route
                 FROM markets WHERE id > ?1 ORDER BY id ASC",
            )?;
            let mut rows = stmt.query(params![self.last_market_id])?;
            while let Some(row) = rows.next()? {
                let (id, val) = market_json(row)?;
                self.last_market_id = id;
                if let Some(v) = val {
                    self.rows.push_back(v);
                    if self.rows.len() > 1000 {
                        self.rows.pop_front();
                    }
                }
            }

            let mut stmt = conn.prepare(
                "SELECT id, unix_time, asset, venue, market_id, yes_ask, no_ask
                 FROM prices WHERE id > ?1 ORDER BY id ASC",
            )?;
            let mut rows = stmt.query(params![self.last_price_id])?;
            while let Some(row) = rows.next()? {
                let (id, val) = price_json(row, cutoff, now)?;
                self.last_price_id = id;
                if let Some(v) = val {
                    self.prices.push_back(v);
                }
            }
            self.prices
                .retain(|v| v["time"].as_u64().is_some_and(|t| t >= cutoff && t <= now));

            let (max_f, total, survived, available): (i64, i64, i64, i64) = conn.query_row(
                "SELECT COALESCE(MAX(id), ?1), COUNT(*),
                        COALESCE(SUM(CASE WHEN status = 'SURVIVED_MODEL_ONLY' THEN 1 ELSE 0 END), 0),
                        COALESCE(SUM(CASE WHEN forward_net IS NOT NULL THEN 1 ELSE 0 END), 0)
                 FROM forward WHERE id > ?1",
                params![self.last_forward_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
            self.last_forward_id = max_f;
            self.forward[0] += total.max(0) as u64;
            self.forward[1] += survived.max(0) as u64;
            self.forward[2] += available.max(0) as u64;
        }
        Ok(())
    }

    pub fn snapshot(&self) -> Value {
        json!({
            "rows": self.rows,
            "prices": self.prices,
            "forward": {
                "total": self.forward[0],
                "survived": self.forward[1],
                "available": self.forward[2]
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "arb-sqlite-{label}-{}-{}",
            std::process::id(),
            crate::now()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        dir
    }

    #[test]
    fn sqlite_cache_handles_large_tables_incremental_updates_and_archive_reset() {
        let root = temp_dir("cache");
        let db = root.join(FILE);
        let markets: Vec<MarketRow> = (1..=1500)
            .map(|n| MarketRow {
                unix_time: n,
                venue: "Cross-venue".into(),
                event: "BTC".into(),
                contracts: 2,
                yes_cost: 0.4,
                no_cost: 0.5,
                acquisition: 0.9,
                fees: 0.02,
                buffer: 0.01,
                net: 1.07,
                latency_ms: 10,
                status: "REVIEWED_ESTIMATE".into(),
                route: "route".into(),
            })
            .collect();
        let prices = vec![
            PriceRow {
                unix_time: 6300,
                asset: "BTC".into(),
                venue: "Kalshi".into(),
                market_id: "K".into(),
                yes_ask: Some(0.3),
                no_ask: Some(0.7),
            },
            PriceRow {
                unix_time: 10_000,
                asset: "ETH".into(),
                venue: "Kalshi".into(),
                market_id: "K".into(),
                yes_ask: Some(0.4),
                no_ask: Some(0.6),
            },
        ];
        let forwards = vec![ForwardRow {
            unix_time: 1,
            kalshi: "K".into(),
            poly: "P".into(),
            qty: 1,
            initial_net: 0.1,
            forward_net: Some(0.2),
            status: "SURVIVED_MODEL_ONLY".into(),
        }];
        insert_batch(&db, &markets, &prices, &forwards).unwrap();

        let mut c = ResearchCache::default();
        c.refresh(&root, 10_000, 0).unwrap();
        assert_eq!(c.rows.len(), 1000);
        assert_eq!(c.rows.front().unwrap()["time"], 501);
        assert_eq!(c.rows.back().unwrap()["time"], 1500);
        assert_eq!(c.prices.len(), 1);
        assert_eq!(c.forward, [1, 1, 1]);

        insert_batch(
            &db,
            &[MarketRow {
                unix_time: 1501,
                venue: "Cross-venue".into(),
                event: "BTC".into(),
                contracts: 2,
                yes_cost: 0.4,
                no_cost: 0.5,
                acquisition: 0.9,
                fees: 0.02,
                buffer: 0.01,
                net: 1.07,
                latency_ms: 10,
                status: "REVIEWED_ESTIMATE".into(),
                route: "route".into(),
            }],
            &[],
            &[ForwardRow {
                unix_time: 2,
                kalshi: "K".into(),
                poly: "P".into(),
                qty: 1,
                initial_net: 0.1,
                forward_net: None,
                status: "UNAVAILABLE_OR_STALE".into(),
            }],
        )
        .unwrap();

        c.refresh(&root, 13_601, 0).unwrap();
        assert_eq!(c.rows.len(), 1000);
        assert_eq!(c.rows.back().unwrap()["time"], 1501);
        assert!(c.prices.is_empty());
        assert_eq!(c.forward, [2, 1, 1]);

        checkpoint(&db).unwrap();
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).unwrap();
        c.refresh(&root, 13_601, 1).unwrap();
        assert!(c.rows.is_empty());
        assert_eq!(c.forward, [0, 0, 0]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn partially_missing_prices_are_null_not_zero_and_invalid_prices_filtered() {
        let root = temp_dir("prices");
        let db = root.join(FILE);
        insert_batch(
            &db,
            &[],
            &[
                PriceRow {
                    unix_time: 100,
                    asset: "BTC".into(),
                    venue: "Kalshi".into(),
                    market_id: "K".into(),
                    yes_ask: None,
                    no_ask: Some(0.01),
                },
                PriceRow {
                    unix_time: 101,
                    asset: "BTC".into(),
                    venue: "Polymarket US".into(),
                    market_id: "P".into(),
                    yes_ask: Some(0.99),
                    no_ask: None,
                },
                PriceRow {
                    unix_time: 102,
                    asset: "BTC".into(),
                    venue: "Kalshi".into(),
                    market_id: "K".into(),
                    yes_ask: None,
                    no_ask: None,
                },
                PriceRow {
                    unix_time: 103,
                    asset: "BTC".into(),
                    venue: "Kalshi".into(),
                    market_id: "K".into(),
                    yes_ask: Some(f64::NAN),
                    no_ask: Some(0.5),
                },
                PriceRow {
                    unix_time: 104,
                    asset: "BTC".into(),
                    venue: "Kalshi".into(),
                    market_id: "K".into(),
                    yes_ask: Some(1.5),
                    no_ask: Some(0.5),
                },
            ],
            &[],
        )
        .unwrap();
        let mut c = ResearchCache::default();
        c.refresh(&root, 104, 0).unwrap();
        assert_eq!(c.prices.len(), 3);
        assert!(c.prices[0]["yes"].is_null() && c.prices[0]["no"] == 0.01);
        assert!(c.prices[1]["no"].is_null() && c.prices[1]["yes"] == 0.99);
        assert!(c.prices[2]["yes"].is_null() && c.prices[2]["no"].is_null());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn shows_per_contract_prices_and_filters_zero_contracts() {
        let root = temp_dir("markets");
        let db = root.join(FILE);
        insert_batch(
            &db,
            &[
                MarketRow {
                    unix_time: 1,
                    venue: "Kalshi".into(),
                    event: "BTC".into(),
                    contracts: 2,
                    yes_cost: 0.008,
                    no_cost: 1.99,
                    acquisition: 1.998,
                    fees: 0.02,
                    buffer: 0.02,
                    net: -0.038,
                    latency_ms: 25,
                    status: "SAME_BOOK_DIAGNOSTIC".into(),
                    route: "YES + NO".into(),
                },
                MarketRow {
                    unix_time: 2,
                    venue: "Kalshi".into(),
                    event: "BTC".into(),
                    contracts: 0,
                    yes_cost: 0.0,
                    no_cost: 0.0,
                    acquisition: 0.0,
                    fees: 0.0,
                    buffer: 0.0,
                    net: 0.0,
                    latency_ms: 25,
                    status: "DIAGNOSTIC".into(),
                    route: "YES + NO".into(),
                },
            ],
            &[],
            &[],
        )
        .unwrap();
        let mut c = ResearchCache::default();
        c.refresh(&root, 10, 0).unwrap();
        assert_eq!(c.rows.len(), 1);
        let row = &c.rows[0];
        assert_eq!(row["qty"], 2);
        assert_eq!(row["yes_price"], 0.004);
        assert_eq!(row["no_price"], 0.995);
        assert_eq!(row["cost"], 1.998);
        assert_eq!(row["fees"], 0.02);
        assert_eq!(row["buffer"], 0.02);
        assert_eq!(row["net"], -0.038);
        let _ = fs::remove_dir_all(&root);
    }
}
