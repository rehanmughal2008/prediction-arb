mod controls;
mod dashboard;
mod markets;
mod paper;
use anyhow::{ensure, Context, Result};
use markets::{Api, Book, Estimate, Market, Venue, ONE};
use serde_json::{json, Value};
use std::{
    env,
    fs::{self, OpenOptions},
    io::Write,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
type Live = Arc<Mutex<Value>>;
const SCAN_INTERVAL_SECS: u64 = 5;
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn money(n: i128) -> String {
    format!(
        "{}{}.{:06}",
        if n < 0 { "-" } else { "" },
        n.unsigned_abs() / ONE as u128,
        n.unsigned_abs() % ONE as u128
    )
}
fn clean(s: &str) -> String {
    s.replace([',', '\r', '\n'], " ")
}
fn log(path: &str, header: &str, line: &str) -> Result<()> {
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    if f.metadata()?.len() == 0 {
        writeln!(f, "{header}")?;
    }
    writeln!(f, "{line}")?;
    f.flush()?;
    Ok(())
}
fn set_live(live: &Live, v: Value) {
    if let Ok(mut x) = live.lock() {
        *x = v;
    }
}
#[derive(Clone, Debug)]
struct Match {
    kalshi: Market,
    poly: Market,
    aligned: bool,
    kmult: u64,
    reviewed: bool,
}
fn approved(k: &Market, p: &Market, config: &Value) -> Option<Match> {
    if !markets::compatible_target(k, p) {
        return None;
    }
    let entries = config.as_array()?;
    for row in entries {
        if row.get("kalshi_id").and_then(Value::as_str) != Some(k.id.as_str())
            || row.get("poly_id").and_then(Value::as_str) != Some(p.id.as_str())
        {
            continue;
        }
        let explicit = row.get("reviewed_binary_payout").and_then(Value::as_bool) == Some(true)
            && row
                .get("review_note")
                .and_then(Value::as_str)
                .is_some_and(|n| n.trim().len() >= 10);
        let exact = !k.rules.is_empty()
            && !p.rules.is_empty()
            && !k.close.is_empty()
            && !p.close.is_empty()
            && row.get("kalshi_rules").and_then(Value::as_str) == Some(k.rules.as_str())
            && row.get("poly_rules").and_then(Value::as_str) == Some(p.rules.as_str())
            && row.get("kalshi_close").and_then(Value::as_str) == Some(k.close.as_str())
            && row.get("poly_close").and_then(Value::as_str) == Some(p.close.as_str());
        let aligned = row
            .get("poly_long_matches_kalshi_yes")
            .and_then(Value::as_bool)?;
        let kmult = row
            .get("kalshi_fee_multiplier_milli")
            .and_then(Value::as_u64)?;
        if explicit && exact && kmult <= 10_000 {
            return Some(Match {
                kalshi: k.clone(),
                poly: p.clone(),
                aligned,
                kmult,
                reviewed: true,
            });
        }
    }
    None
}
fn normalize_rule_template(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_num = false;
    let mut last_space = true;
    for ch in s.chars().flat_map(char::to_lowercase) {
        if ch.is_ascii_digit() {
            if !in_num {
                out.push('#');
                in_num = true;
                last_space = false;
            }
        } else if in_num && matches!(ch, ':' | '-' | '.' | ',' | '/' | 't' | 'z') {
            continue;
        } else if ch.is_whitespace() {
            in_num = false;
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            in_num = false;
            out.push(ch);
            last_space = false;
        }
    }
    out.trim_end().to_owned()
}
fn template_hash(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in normalize_rule_template(s).as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}
fn approved_by_template(k: &Market, p: &Market, templates: &Value) -> Option<Match> {
    if !markets::compatible_target(k, p) || k.rules.is_empty() || p.rules.is_empty() {
        return None;
    }
    let kh = template_hash(&k.rules);
    let ph = template_hash(&p.rules);
    let entries = templates.as_array()?;
    for row in entries {
        if row.get("asset").and_then(Value::as_str) != Some(k.asset.name()) {
            continue;
        }
        let explicit = row.get("reviewed_binary_payout").and_then(Value::as_bool) == Some(true)
            && row
                .get("review_note")
                .and_then(Value::as_str)
                .is_some_and(|n| n.trim().len() >= 10);
        let hash_match = row.get("kalshi_template_hash").and_then(Value::as_str) == Some(kh.as_str())
            && row.get("poly_template_hash").and_then(Value::as_str) == Some(ph.as_str());
        let aligned = row
            .get("poly_long_matches_kalshi_yes")
            .and_then(Value::as_bool)?;
        let kmult = row
            .get("kalshi_fee_multiplier_milli")
            .and_then(Value::as_u64)?;
        if explicit && hash_match && kmult <= 10_000 {
            return Some(Match {
                kalshi: k.clone(),
                poly: p.clone(),
                aligned,
                kmult,
                reviewed: true,
            });
        }
    }
    None
}
fn read_approvals() -> Value {
    fs::read_to_string("approved-pairs.json")
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(json!([]))
}
fn read_templates() -> Value {
    fs::read_to_string("approved-templates.json")
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(json!([]))
}
fn auto_paper_enabled() -> bool {
    env::var("PRED_AUTO_PAPER").map_or(true, |v| v != "0")
}
fn min_secs_before_close() -> u64 {
    env::var("PRED_MIN_SECS_BEFORE_CLOSE")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(60)
}
fn utc_seconds(s: &str) -> Option<u64> {
    if !s.is_ascii()
        || s.len() < 20
        || !s.ends_with('Z')
        || &s[4..5] != "-"
        || &s[7..8] != "-"
        || &s[10..11] != "T"
        || &s[13..14] != ":"
        || &s[16..17] != ":"
    {
        return None;
    }
    let tail = &s[19..s.len() - 1];
    if !tail.is_empty()
        && (!tail.starts_with('.')
            || tail.len() < 2
            || !tail[1..].bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let y: i64 = s[..4].parse().ok()?;
    let m: i64 = s[5..7].parse().ok()?;
    let d: i64 = s[8..10].parse().ok()?;
    let h: i64 = s[11..13].parse().ok()?;
    let mi: i64 = s[14..16].parse().ok()?;
    let sec: i64 = s[17..19].parse().ok()?;
    if !(1970..=2100).contains(&y)
        || !(1..=12).contains(&m)
        || !(0..24).contains(&h)
        || !(0..60).contains(&mi)
        || !(0..60).contains(&sec)
    {
        return None;
    }
    let leap = |a: i64| a % 4 == 0 && (a % 100 != 0 || a % 400 == 0);
    let months = [
        31,
        if leap(y) { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if d < 1 || d > months[(m - 1) as usize] {
        return None;
    }
    let days = (1970..y)
        .map(|x| if leap(x) { 366 } else { 365 })
        .sum::<i64>()
        + months[..(m - 1) as usize].iter().sum::<i64>()
        + d
        - 1;
    u64::try_from(days * 86400 + h * 3600 + mi * 60 + sec).ok()
}
fn timing(k: &Book, p: &Book) -> bool {
    let skew = if k.received >= p.received {
        k.received.duration_since(p.received)
    } else {
        p.received.duration_since(k.received)
    };
    skew <= Duration::from_millis(750)
        && k.received.elapsed() <= Duration::from_secs(2)
        && p.received.elapsed() <= Duration::from_secs(2)
        && p.server_time
            .as_deref()
            .and_then(utc_seconds)
            .is_some_and(|t| now().abs_diff(t) <= 10)
}
#[test]
fn parses_strict_utc() {
    assert_eq!(utc_seconds("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(utc_seconds("1970-01-02T00:00:00.123Z"), Some(86400));
    assert_eq!(utc_seconds("2025-02-29T00:00:00Z"), None);
}
fn sides<'a>(
    k: &'a Book,
    p: &'a Book,
    m: &Match,
    reverse: bool,
) -> (&'a [markets::Level], &'a [markets::Level], Venue, Venue) {
    if !reverse {
        (
            &k.yes,
            if m.aligned { &p.no } else { &p.yes },
            Venue::Kalshi,
            Venue::Poly,
        )
    } else {
        (
            if m.aligned { &p.yes } else { &p.no },
            &k.no,
            Venue::Poly,
            Venue::Kalshi,
        )
    }
}
fn cross_directions(k: &Book, p: &Book, m: &Match, budget: u64) -> [Option<Estimate>; 2] {
    [false, true].map(|reverse| {
        let (y, n, v1, v2) = sides(k, p, m, reverse);
        markets::optimize(y, n, v1, v2, m.kmult, budget, 10_000)
    })
}
fn best_cross(directions: [Option<Estimate>; 2]) -> Option<(Estimate, bool)> {
    directions
        .into_iter()
        .enumerate()
        .filter_map(|(i, e)| e.map(|x| (x, i == 1)))
        .max_by_key(|x| x.0.net)
}
fn direction_label(m: &Match, reverse: bool) -> String {
    match (m.aligned, reverse) {
        (true, false) => "Kalshi YES + Polymarket NO",
        (true, true) => "Polymarket YES + Kalshi NO",
        (false, false) => "Kalshi YES + Polymarket YES",
        (false, true) => "Polymarket NO + Kalshi NO",
    }
    .to_owned()
}
fn direction_json(e: Option<Estimate>, label: String) -> Value {
    json!({
        "label":label,
        "net":e.map(|x|x.net as f64/ONE as f64),
        "qty":e.map(|x|x.qty),
        "yes_price":e.filter(|x|x.qty>0).map(|x|x.yes_cost as f64/ONE as f64/x.qty as f64),
        "no_price":e.filter(|x|x.qty>0).map(|x|x.no_cost as f64/ONE as f64/x.qty as f64),
        "cost":e.map(|x|(x.yes_cost+x.no_cost) as f64/ONE as f64),
        "fees":e.map(|x|x.fees as f64/ONE as f64),
        "buffer":e.map(|x|x.buffer as f64/ONE as f64)
    })
}
fn record(label: &str, event: &str, route: &str, e: Estimate, ms: u64, status: &str) -> Result<()> {
    let line = format!(
        "{},{},{},{},{},{},{},{},{},{},{},{},{}",
        now(),
        label,
        clean(event),
        e.qty,
        money(e.yes_cost as i128),
        money(e.no_cost as i128),
        money((e.yes_cost + e.no_cost) as i128),
        money(e.fees as i128),
        money(e.buffer as i128),
        money(e.net),
        ms,
        status,
        clean(route)
    );
    log("btc-eth-15m-markets.csv","unix_time,venue,event,contracts,yes_cost,no_cost,acquisition,fees,buffer,net,latency_ms,status,route",&line)
}
#[derive(Clone)]
struct Pending {
    pair: Match,
    reverse: bool,
    qty: u64,
    initial: i128,
}
struct Scanner {
    kalshi: Vec<Market>,
    poly: Vec<Market>,
    discovery: Vec<Value>,
    pairs: Vec<Match>,
    catalog_at: Option<Instant>,
    catalog_status: (String, String),
    pending: Vec<Pending>,
}
impl Scanner {
    fn new() -> Self {
        Self {
            kalshi: vec![],
            poly: vec![],
            discovery: vec![],
            pairs: vec![],
            catalog_at: None,
            catalog_status: ("Waiting".into(), "Waiting".into()),
            pending: vec![],
        }
    }
    async fn refresh(&mut self, api: &Api) -> Result<(String, String)> {
        let (k, p) = tokio::join!(api.catalog(Venue::Kalshi), api.catalog(Venue::Poly));
        let ks = match k {
            Ok(x) => {
                self.kalshi = x.markets;
                x.summary
            }
            Err(e) => {
                self.kalshi.clear();
                format!("Unavailable: {e:#}")
            }
        };
        let ps = match p {
            Ok(x) => {
                self.poly = x.markets;
                x.summary
            }
            Err(e) => {
                self.poly.clear();
                format!("Unavailable: {e:#}")
            }
        };
        self.catalog_status = (ks.clone(), ps.clone());
        self.catalog_at = Some(Instant::now());
        self.discovery = markets::discovery(&self.kalshi, &self.poly);
        self.pairs.clear();
        let approvals = read_approvals();
        let templates = read_templates();
        for k in &self.kalshi {
            for p in &self.poly {
                if !markets::compatible_target(k, p) {
                    continue;
                }
                self.pairs.push(
                    approved(k, p, &approvals)
                        .or_else(|| approved_by_template(k, p, &templates))
                        .unwrap_or_else(|| Match {
                            kalshi: k.clone(),
                            poly: p.clone(),
                            aligned: true,
                            kmult: 1000,
                            reviewed: false,
                        }),
                );
            }
        }
        println!("Catalog | Kalshi: {ks} | Polymarket US: {ps} | {} same-window candidates, {} equal-target pairs",self.discovery.len(),self.pairs.len());
        Ok((ks, ps))
    }
    async fn scan(
        &mut self,
        api: &Api,
        control: &controls::Shared,
        revision: u64,
        budget: u64,
        live: &Live,
        force: bool,
    ) -> Result<()> {
        let start = Instant::now();
        let t = now();
        let expired = self
            .kalshi
            .iter()
            .chain(&self.poly)
            .any(|m| !m.active_at(t));
        let missing = self.kalshi.len() < 2 || self.poly.len() < 2;
        let unknown = self
            .kalshi
            .iter()
            .chain(&self.poly)
            .any(|m| m.target.is_none());
        let refresh_every = if missing || unknown { 10 } else { 30 };
        if force
            || expired
            || self
                .catalog_at
                .map_or(true, |x| x.elapsed() >= Duration::from_secs(refresh_every))
        {
            self.refresh(api).await?;
        }
        let mut tasks = tokio::task::JoinSet::new();
        for m in self
            .kalshi
            .iter()
            .chain(&self.poly)
            .filter(|m| m.active_at(now()))
            .cloned()
        {
            let api = api.clone();
            tasks.spawn(async move {
                let b = api.book(&m).await;
                (m, b)
            });
        }
        let mut books = vec![];
        let mut health = vec![];
        let mut failed = 0;
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok((m, Ok(b))) => {
                    health.push(format!(
                        "{} {}: {}ms, {} YES / {} NO levels",
                        m.venue.name(),
                        m.asset.name(),
                        b.elapsed,
                        b.yes.len(),
                        b.no.len()
                    ));
                    books.push((m, b));
                }
                Ok((m, Err(e))) => {
                    failed += 1;
                    health.push(format!("{} {}: {e:#}", m.venue.name(), m.asset.name()));
                }
                Err(e) => {
                    failed += 1;
                    health.push(format!("Order-book task error: {e}"));
                }
            }
        }
        let mut guard = controls::lock_revision(control, revision)?;
        let get = |m: &Market| {
            books
                .iter()
                .find(|(x, _)| x.venue == m.venue && x.id == m.id && x.active_at(now()))
                .map(|(_, b)| b)
        };
        // Reuse the exact same current snapshots for forward validation and both route directions.
        for pending in self.pending.drain(..) {
            let still_reviewed = self.pairs.iter().any(|p| {
                p.reviewed
                    && p.kalshi.id == pending.pair.kalshi.id
                    && p.poly.id == pending.pair.poly.id
                    && p.kalshi.target == pending.pair.kalshi.target
                    && p.poly.target == pending.pair.poly.target
                    && p.aligned == pending.pair.aligned
                    && p.kmult == pending.pair.kmult
            });
            let recheck = match (get(&pending.pair.kalshi), get(&pending.pair.poly)) {
                (Some(k), Some(p)) if still_reviewed && timing(k, p) => {
                    let (y, n, v1, v2) = sides(k, p, &pending.pair, pending.reverse);
                    markets::estimate_exact(
                        y,
                        n,
                        v1,
                        v2,
                        pending.pair.kmult,
                        budget,
                        10_000,
                        pending.qty,
                    )
                    .map(|e| e.net)
                }
                _ => None,
            };
            let status = if recheck.is_some_and(|n| n >= 20_000) {
                "SURVIVED_MODEL_ONLY"
            } else if recheck.is_some() {
                "BELOW_THRESHOLD"
            } else {
                "UNAVAILABLE_OR_STALE"
            };
            log(
                "btc-eth-15m-forward.csv",
                "unix_time,kalshi,poly,qty,initial_net,forward_net,status",
                &format!(
                    "{},{},{},{},{},{},{}",
                    now(),
                    pending.pair.kalshi.id,
                    pending.pair.poly.id,
                    pending.qty,
                    money(pending.initial),
                    recheck.map(money).unwrap_or_default(),
                    status
                ),
            )?;
        }
        let mut found = 0;
        let mut latest = vec![];
        let mut comparisons = vec![];
        for (m, b) in &books {
            if !m.active_at(now()) || b.received.elapsed() > Duration::from_secs(2) {
                continue;
            }
            if let (Some(y), Some(n)) = (b.yes.first(), b.no.first()) {
                let _ = log(
                    "btc-eth-15m-prices.csv",
                    "unix_time,asset,venue,market_id,yes_ask,no_ask",
                    &format!(
                        "{},{},{},{},{},{}",
                        now(),
                        m.asset.name(),
                        m.venue.name(),
                        m.id,
                        money(y.price as i128),
                        money(n.price as i128)
                    ),
                );
            }
            if let Some(e) =
                markets::optimize(&b.yes, &b.no, m.venue, m.venue, 1000, budget, 10_000)
            {
                record(
                    m.venue.name(),
                    &m.title,
                    &format!("{} YES + NO", m.id),
                    e,
                    b.elapsed,
                    "SAME_BOOK_DIAGNOSTIC",
                )?;
                found += 1;
            }
        }
        // Refresh live mark-to-market profit for all open paper trades every 5s scan.
        let open_list = guard.ledger.open_trades();
        for t in open_list {
            let kb = books
                .iter()
                .find(|(m, _)| m.venue == Venue::Kalshi && m.id == t.kalshi_id)
                .map(|(_, b)| b);
            let pb = books
                .iter()
                .find(|(m, _)| m.venue == Venue::Poly && m.id == t.poly_id)
                .map(|(_, b)| b);
            if let (Some(k), Some(p)) = (kb, pb) {
                let k_opp = if t.kalshi_side_yes { &k.no } else { &k.yes };
                let p_opp = if t.poly_side_yes { &p.no } else { &p.yes };
                if let (Some(k_exit), Some(p_exit)) = (
                    markets::exit_proceeds(k_opp, t.qty),
                    markets::exit_proceeds(p_opp, t.qty),
                ) {
                    let current_net =
                        i128::from(k_exit.saturating_add(p_exit)) - i128::from(t.total());
                    guard.ledger.update_mark(t.key, current_net);
                }
            }
        }
        for pair in &self.pairs {
            let asset = pair.kalshi.asset.name();
            match (get(&pair.kalshi), get(&pair.poly)) {
                (Some(k), Some(p))
                    if timing(k, p) && markets::compatible_target(&pair.kalshi, &pair.poly) =>
                {
                    let directions = cross_directions(k, p, pair, budget);
                    comparisons.push(json!({"asset":asset,"event":pair.kalshi.title,"reviewed":pair.reviewed,"routes":[direction_json(directions[0],direction_label(pair,false)),direction_json(directions[1],direction_label(pair,true))],"best":best_cross(directions).map(|(_,r)|if r{1}else{0})}));
                    if let Some((e, reverse)) = best_cross(directions) {
                        let status = if pair.reviewed && e.net >= 20_000 {
                            "REVIEWED_ESTIMATE"
                        } else if pair.reviewed {
                            "BELOW_THRESHOLD"
                        } else {
                            "UNVERIFIED_MATCH"
                        };
                        record(
                            "Cross-venue",
                            &pair.kalshi.title,
                            &format!(
                                "{} + {} ({})",
                                pair.kalshi.id,
                                pair.poly.id,
                                direction_label(pair, reverse)
                            ),
                            e,
                            k.elapsed.max(p.elapsed),
                            status,
                        )?;
                        found += 1;
                        latest.push(format!("{asset} {status}: {} USD", money(e.net)));
                        let cutoff = min_secs_before_close();
                        let secs_left = pair.kalshi.window_end.saturating_sub(now());
                        let auto_paper = auto_paper_enabled()
                            && status == "UNVERIFIED_MATCH"
                            && e.net >= 20_000;
                        if (status == "REVIEWED_ESTIMATE" || auto_paper) && secs_left >= cutoff {
                            // Paper only; resize to currently uncommitted cash and never reuse a window.
                            let key = format!("{}:{}", asset, pair.kalshi.window_start);
                            if !guard.ledger.seen(&key) {
                                let available = guard.ledger.cash();
                                if let Some((fill, fill_reverse)) =
                                    best_cross(cross_directions(k, p, pair, available))
                                {
                                    let route = if pair.reviewed {
                                        direction_label(pair, fill_reverse)
                                    } else {
                                        format!("{} [UNVERIFIED]", direction_label(pair, fill_reverse))
                                    };
                                    let kalshi_side_yes = !fill_reverse;
                                    let poly_side_yes = if pair.aligned {
                                        fill_reverse
                                    } else {
                                        !fill_reverse
                                    };
                                    if pair.kalshi.active_at(now())
                                        && pair.poly.active_at(now())
                                        && timing(k, p)
                                        && guard.ledger.open(
                                            key,
                                            asset.to_string(),
                                            route,
                                            pair.kalshi.id.clone(),
                                            pair.poly.id.clone(),
                                            kalshi_side_yes,
                                            poly_side_yes,
                                            now(),
                                            pair.kalshi.window_end,
                                            fill,
                                        )?
                                    {
                                        latest.push(format!(
                                            "{asset}: paper position opened{}; modeled net {}",
                                            if pair.reviewed { "" } else { " [UNVERIFIED]" },
                                            money(fill.net)
                                        ));
                                    }
                                }
                            }
                            self.pending.push(Pending {
                                pair: pair.clone(),
                                reverse,
                                qty: e.qty,
                                initial: e.net,
                            });
                        }
                    }
                }
                (Some(k), Some(p)) => {
                    failed += 1;
                    latest.push(format!(
                        "{asset}: freshness rejected ({}ms / {}ms; PM timestamp {})",
                        k.elapsed,
                        p.elapsed,
                        p.server_time.as_deref().unwrap_or("missing")
                    ));
                }
                _ => {
                    failed += 1;
                    latest.push(format!("{asset}: cross book unavailable"));
                }
            }
        }
        let cross_status = if self.discovery.is_empty() {
            "No equal-window BTC/ETH contract candidates".to_owned()
        } else if self.pairs.is_empty() {
            self.discovery
                .iter()
                .map(|d| {
                    format!(
                        "{}: {} (Kalshi target {}, PM target {})",
                        d["scope"].as_str().unwrap_or_default(),
                        d["status"].as_str().unwrap_or_default(),
                        d["kalshi_target"].as_str().unwrap_or_default(),
                        d["poly_target"].as_str().unwrap_or_default()
                    )
                })
                .collect::<Vec<_>>()
                .join(" | ")
        } else {
            latest.join(" | ")
        };
        let src = &self.catalog_status;
        set_live(
            live,
            json!({"status":if found>0{"Research scan completed"}else{"No eligible quotes"},"scanned":found,"failed":failed,"scan_ms":start.elapsed().as_millis(),"kalshi":src.0,"poly":src.1,"candidates":self.discovery,"reviewed_pairs":self.pairs.iter().filter(|p|p.reviewed).count(),"latest":latest.join(" | "),"cross":comparisons,"book_health":health,"cross_status":cross_status,"candidate_count":self.discovery.len()}),
        );
        println!(
            "{} | {} estimates | {} unavailable | {}ms | {}",
            now(),
            found,
            failed,
            start.elapsed().as_millis(),
            cross_status
        );
        Ok(())
    }
}
#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args == ["--help"] {
        println!("prediction-arb [--dashboard | --dashboard-only | --once | --watch | --demo | --diagnose]");
        return Ok(());
    }
    if args == ["--diagnose"] {
        let api = Api::new()?;
        let mut scanner = Scanner::new();
        scanner.refresh(&api).await?;
        for (venue, items) in [
            (Venue::Kalshi, &scanner.kalshi),
            (Venue::Poly, &scanner.poly),
        ] {
            let mut usable = 0;
            for m in items.iter().take(12) {
                match api.book(m).await {
                    Ok(b) => {
                        usable += 1;
                        println!(
                            "{} {} | {}: OK, {}ms, {} YES and {} NO levels, timestamp {:?}",
                            venue.name(),
                            m.id,
                            m.title,
                            b.elapsed,
                            b.yes.len(),
                            b.no.len(),
                            b.server_time
                        );
                    }
                    Err(e) => println!("{} {} | {}: {e:#}", venue.name(), m.id, m.title),
                }
                if usable >= 3 {
                    break;
                }
            }
            println!(
                "{} usable books in diagnostic sample: {}",
                venue.name(),
                usable
            );
        }
        println!(
            "{} unverified discovery candidates, {} reviewed pairs",
            scanner.discovery.len(),
            scanner.pairs.iter().filter(|p| p.reviewed).count()
        );
        for d in scanner.discovery.iter().take(10) {
            println!(
                "Candidate: {} | {} | {}",
                d["kalshi_title"], d["poly_title"], d["status"]
            );
        }
        for pair in scanner.pairs.iter().take(3) {
            println!(
                "Template hashes ({}): kalshi={} poly={}",
                pair.kalshi.asset.name(),
                template_hash(&pair.kalshi.rules),
                template_hash(&pair.poly.rules)
            );
            let (k, p) = tokio::join!(api.book(&pair.kalshi), api.book(&pair.poly));
            match (k, p) {
                (Ok(k), Ok(p)) => println!(
                    "Pair books: {} / {} | local freshness pass={} | manual review={}",
                    pair.kalshi.id,
                    pair.poly.id,
                    timing(&k, &p),
                    pair.reviewed
                ),
                (k, p) => println!(
                    "Pair books: {} / {} | Kalshi: {} | Polymarket US: {}",
                    pair.kalshi.id,
                    pair.poly.id,
                    k.err().map(|e| format!("{e:#}")).unwrap_or("OK".into()),
                    p.err().map(|e| format!("{e:#}")).unwrap_or("OK".into())
                ),
            }
        }
        return Ok(());
    }
    if args == ["--demo"] {
        let y = [markets::Level {
            price: 420_000,
            qty: 20,
        }];
        let n = [markets::Level {
            price: 450_000,
            qty: 20,
        }];
        let e = markets::optimize(&y, &n, Venue::Kalshi, Venue::Poly, 1000, 10 * ONE, 10_000)
            .context("demo")?;
        println!(
            "SYNTHETIC ONLY: {} matched contracts, net ${}",
            e.qty,
            money(e.net)
        );
        return Ok(());
    }
    let gui = args.is_empty() || args == ["--dashboard"] || args == ["--dashboard-only"];
    let history = args == ["--dashboard-only"];
    let once = args == ["--once"];
    ensure!(gui || once || args == ["--watch"], "unknown arguments");
    let balance = env::var("PRED_INPUT_USD")
        .ok()
        .map(|x| controls::parse_balance(&x))
        .transpose()?
        .unwrap_or(10_000_000);
    let controls = Arc::new(Mutex::new(controls::Controls::new(
        &env::current_dir()?,
        balance,
        env::var("PRED_INPUT_USD").is_ok(),
    )?));
    let live = Arc::new(Mutex::new(
        json!({"status":if history{"History only"}else{"Connecting to public markets"}}),
    ));
    if gui {
        dashboard::start(live.clone(), controls.clone(), 20_000, SCAN_INTERVAL_SECS)?;
    }
    if history {
        tokio::signal::ctrl_c().await?;
        return Ok(());
    }
    let api = Api::new()?;
    let mut scanner = Scanner::new();
    let mut revision = 0;
    let mut ticker = tokio::time::interval(Duration::from_secs(SCAN_INTERVAL_SECS));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {s=tokio::signal::ctrl_c()=>{s?;break;},_=ticker.tick()=>{}}
        let due = {
            let c = controls.lock().unwrap();
            c.ledger.open_due(now())
        };
        for t in due {
            let t_now = now();
            let (actual_payout, source) = if !t.kalshi_id.is_empty() && !t.poly_id.is_empty() {
                let (k_res, p_res) = tokio::join!(
                    api.settled_yes(Venue::Kalshi, &t.kalshi_id),
                    api.settled_yes(Venue::Poly, &t.poly_id)
                );
                match (k_res, p_res) {
                    (Some(k_yes), Some(p_yes)) => {
                        let k_win = if t.kalshi_side_yes { k_yes } else { !k_yes };
                        let p_win = if t.poly_side_yes { p_yes } else { !p_yes };
                        let payout = (u64::from(k_win) + u64::from(p_win)) * t.qty * ONE;
                        (Some(payout), "ACTUAL")
                    }
                    _ if t_now.saturating_sub(t.matures) >= 300 => (None, "MODEL_ASSUMED"),
                    _ => continue,
                }
            } else {
                (None, "MODEL_ASSUMED")
            };
            let mut c = controls.lock().unwrap();
            if c.ledger.open_trades().iter().any(|o| o.key == t.key) {
                c.ledger.settle_one(&t.key, t_now, actual_payout, source)?;
            }
        }
        let (r, budget) = {
            let c = controls.lock().unwrap();
            (c.revision, c.ledger.equity())
        };
        if r != revision {
            revision = r;
            scanner = Scanner::new();
        }
        let result = tokio::select! {r=scanner.scan(&api,&controls,revision,budget,&live,once)=>r,s=tokio::signal::ctrl_c()=>{s?;break;}};
        if let Err(e) = result {
            if controls.lock().unwrap().revision == revision {
                set_live(
                    &live,
                    json!({"status":"Scan unavailable","error":e.to_string()}),
                );
                eprintln!("{e:#}");
                if once {
                    return Err(e);
                }
            }
        }
        if once {
            break;
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn requires_exact_rules_and_explicit_review() {
        let k = Market {
            venue: Venue::Kalshi,
            asset: markets::Asset::Btc,
            window_start: 0,
            window_end: 900,
            target: Some(100_000_000),
            id: "K".into(),
            title: "event".into(),
            rules: "rule".into(),
            close: "date".into(),
        };
        let p = Market {
            venue: Venue::Poly,
            asset: markets::Asset::Btc,
            window_start: 0,
            window_end: 900,
            target: Some(100_000_000),
            id: "p".into(),
            title: "event".into(),
            rules: "rule2".into(),
            close: "date2".into(),
        };
        assert!(approved(&k, &p, &json!([])).is_none());
        let yes = json!([{"kalshi_id":"K","poly_id":"p","kalshi_rules":"rule","poly_rules":"rule2","kalshi_close":"date","poly_close":"date2","reviewed_binary_payout":true,"review_note":"Manual check of rules","poly_long_matches_kalshi_yes":true,"kalshi_fee_multiplier_milli":1000}]);
        assert!(approved(&k, &p, &yes).is_some());
        let mut changed = p;
        changed.rules = "changed".into();
        assert!(approved(&k, &changed, &yes).is_none());
    }
    #[test]
    fn picks_profitable_reverse_from_same_books() {
        let make_market = |venue| Market {
            asset: markets::Asset::Btc,
            window_start: 0,
            window_end: 900,
            target: Some(100_000_000),
            venue,
            id: "id".into(),
            title: "event".into(),
            rules: "rule".into(),
            close: "date".into(),
        };
        let m = Match {
            kalshi: make_market(Venue::Kalshi),
            poly: make_market(Venue::Poly),
            aligned: true,
            kmult: 1000,
            reviewed: true,
        };
        let book = |y, n| Book {
            yes: vec![markets::Level { price: y, qty: 100 }],
            no: vec![markets::Level { price: n, qty: 100 }],
            elapsed: 1,
            received: Instant::now(),
            server_time: None,
        };
        let k = book(650_000, 360_000);
        let p = book(450_000, 560_000);
        let d = cross_directions(&k, &p, &m, 10 * ONE);
        assert!(d[0].unwrap().net < 0);
        assert!(d[1].unwrap().net > 0);
        assert!(best_cross(d).unwrap().1);
        let d = cross_directions(
            &book(510_000, 510_000),
            &book(510_000, 510_000),
            &m,
            10 * ONE,
        );
        assert!(d.iter().all(|x| x.unwrap().net < 0));
        assert!(best_cross(d).unwrap().0.net < 0);
    }
    #[test]
    fn template_hash_matches_across_windows_and_rejects_rule_changes() {
        let r1 = "Resolves YES if BTC >= $100,000.25 at 2026-12-30T00:15:00Z.";
        let r2 = "Resolves YES if BTC >= $99,500.00 at 2026-12-30T00:30:00Z.";
        let changed = "Resolves YES if BTC > $99,500.00 at 2026-12-30T00:30:00Z.";
        assert_eq!(template_hash(r1), template_hash(r2));
        assert_ne!(template_hash(r1), template_hash(changed));
        let k = Market {
            venue: Venue::Kalshi,
            asset: markets::Asset::Btc,
            window_start: 0,
            window_end: 900,
            target: Some(100_000_000),
            id: "K".into(),
            title: "event".into(),
            rules: r1.into(),
            close: "2026-12-30T00:15:00Z".into(),
        };
        let p = Market {
            venue: Venue::Poly,
            asset: markets::Asset::Btc,
            window_start: 0,
            window_end: 900,
            target: Some(100_000_000),
            id: "p".into(),
            title: "event".into(),
            rules: "Up or down above $100,000.25 at 2026-12-30T00:15:00Z.".into(),
            close: "2026-12-30T00:15:00Z".into(),
        };
        let tpl = json!([{
            "asset":"BTC",
            "kalshi_template_hash":template_hash(r2),
            "poly_template_hash":template_hash("Up or down above $99,500.00 at 2026-12-30T00:30:00Z."),
            "reviewed_binary_payout":true,
            "review_note":"Reviewed BTC 15m template rules",
            "poly_long_matches_kalshi_yes":true,
            "kalshi_fee_multiplier_milli":1000
        }]);
        assert!(approved_by_template(&k, &p, &tpl).is_some());
        let mut bad = k;
        bad.rules = changed.into();
        assert!(approved_by_template(&bad, &p, &tpl).is_none());
    }
}
