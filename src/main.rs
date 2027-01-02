mod bonding;
mod console;
mod controls;
mod dashboard;
mod directional_shadow;
mod execution;
mod leading;
mod markets;
mod paper;
mod priority;
mod random_open;
mod research_db;
mod risk;
mod telemetry;
mod trend_shadow;
mod ws;
use anyhow::{ensure, Context, Result};
use markets::{Api, Book, Estimate, Market, Venue, ONE};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    env, fs,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
type Live = Arc<Mutex<Value>>;
fn interval_secs(name: &str, default: u64, minimum: u64, maximum: u64) -> u64 {
    env::var(name)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(default)
        .clamp(minimum, maximum)
}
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
struct ResearchBatch {
    markets: Vec<research_db::MarketRow>,
    prices: Vec<research_db::PriceRow>,
    forwards: Vec<research_db::ForwardRow>,
    control: controls::Shared,
    revision: u64,
}
impl ResearchBatch {
    fn new(control: &controls::Shared, revision: u64) -> Self {
        Self {
            markets: Vec::new(),
            prices: Vec::new(),
            forwards: Vec::new(),
            control: control.clone(),
            revision,
        }
    }
    fn push_market(&mut self, row: research_db::MarketRow) {
        self.markets.push(row);
    }
    fn push_price(&mut self, row: research_db::PriceRow) {
        self.prices.push(row);
    }
    fn push_forward(&mut self, row: research_db::ForwardRow) {
        self.forwards.push(row);
    }
    fn flush(&mut self) -> Result<()> {
        if self.markets.is_empty() && self.prices.is_empty() && self.forwards.is_empty() {
            return Ok(());
        }
        // Take ownership once: a partial write is reported, never automatically duplicated.
        let markets = std::mem::take(&mut self.markets);
        let prices = std::mem::take(&mut self.prices);
        let forwards = std::mem::take(&mut self.forwards);
        let guard = controls::lock_revision(&self.control, self.revision)?;
        let _io = controls::RESEARCH_IO
            .lock()
            .map_err(|_| anyhow::anyhow!("research storage unavailable"))?;
        drop(guard);
        research_db::insert_batch(
            std::path::Path::new(research_db::FILE),
            &markets,
            &prices,
            &forwards,
        )
    }
}
impl Drop for ResearchBatch {
    fn drop(&mut self) {
        // Ctrl+C can cancel a pending priority confirmation. Preserve research
        // already collected, but never execute the canceled paper trade.
        if let Err(e) = self.flush() {
            console::warning(&format!("Interrupted research batch: {e:#}"));
        }
    }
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
        if explicit && exact && (1..=10_000).contains(&kmult) {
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
// US Eastern daylight saving since 2007. Unknown older dates produce no
// reusable template; the exact per-market approval remains available.
fn eastern_window_phrases(utc: u64) -> Option<Vec<String>> {
    let utc_string = markets::utc_format(utc);
    let year: u32 = utc_string.get(..4)?.parse().ok()?;
    if !(2007..=2100).contains(&year) {
        return None;
    }
    let first_sunday = |month: u32| -> Option<u32> {
        let t = utc_seconds(&format!("{year:04}-{month:02}-01T00:00:00Z"))?;
        Some(1 + ((7 - (t / 86400 + 4) % 7) % 7) as u32)
    };
    let mar = first_sunday(3)? + 7;
    let nov = first_sunday(11)?;
    let dst = utc >= utc_seconds(&format!("{year:04}-03-{mar:02}T07:00:00Z"))?
        && utc < utc_seconds(&format!("{year:04}-11-{nov:02}T06:00:00Z"))?;
    let local = markets::utc_format(utc.checked_sub(if dst { 4 * 3600 } else { 5 * 3600 })?);
    let yr = local.get(..4)?;
    let mo: usize = local.get(5..7)?.parse().ok()?;
    let day: u32 = local.get(8..10)?.parse().ok()?;
    let hour: u32 = local.get(11..13)?.parse().ok()?;
    let minute = local.get(14..16)?;
    let names = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    let month = *names.get(mo.checked_sub(1)?)?;
    let clock = format!("{}:{minute}", if hour % 12 == 0 { 12 } else { hour % 12 });
    let meridiem = if hour < 12 { "AM" } else { "PM" };
    let mut values = vec![];
    for zone in ["ET", if dst { "EDT" } else { "EST" }] {
        for name in [month, &month[..3]] {
            for space in ["", " "] {
                values.push(format!(
                    "{clock}{space}{meridiem} {zone} on {name} {day}, {yr}"
                ));
            }
        }
    }
    values.sort_by_key(|x| std::cmp::Reverse(x.len()));
    values.dedup();
    Some(values)
}
fn normalize_rule_template(m: &Market) -> Option<String> {
    // Normalize exact boundary phrases and machine-generated window/target metadata.
    // Other digits and punctuation in exchange rules (including averaging periods) survive.
    let (body, meta) = m.rules.rsplit_once('\n')?;
    let prefix = if m.venue == Venue::Kalshi {
        "Series: "
    } else {
        "Asset: "
    };
    if body.is_empty() || !meta.starts_with(prefix) {
        return None;
    }
    let dynamic = format!(
        "UTC window: {} to {}; target (USD micro): {:?}",
        markets::utc_format(m.window_start),
        markets::utc_format(m.window_end),
        m.target
    );
    if !meta.contains(&dynamic) {
        return None;
    }
    let mut normalized = body.to_owned();
    // Replace only exact, validated Eastern boundary phrases. Wrong dates, DST, start/end
    // swaps, averaging durations, thresholds and numerical clauses are never wildcarded.
    for (at, marker) in [(m.window_end, "<END_ET>"), (m.window_start, "<START_ET>")] {
        if let Some(phrases) = eastern_window_phrases(at) {
            for phrase in phrases {
                normalized = normalized.replace(&phrase, marker);
            }
        }
    }
    Some(format!(
        "{}\n{}",
        normalized,
        meta.replacen(
            &dynamic,
            "UTC window: <WINDOW>; target (USD micro): <TARGET>",
            1
        )
    ))
}
fn approved_by_template(k: &Market, p: &Market, templates: &Value) -> Option<Match> {
    if !markets::compatible_target(k, p) {
        return None;
    }
    let kr = normalize_rule_template(k)?;
    let pr = normalize_rule_template(p)?;
    for row in templates.as_array()? {
        if row["schema_version"].as_u64() != Some(3)
            || row["asset"].as_str() != Some(k.asset.name())
        {
            continue;
        }
        let explicit = row["reviewed_binary_payout"].as_bool() == Some(true)
            && row["review_note"]
                .as_str()
                .is_some_and(|n| n.trim().len() >= 10);
        let exact = row["kalshi_template"].as_str() == Some(kr.as_str())
            && row["poly_template"].as_str() == Some(pr.as_str());
        if let (Some(aligned), Some(kmult)) = (
            row["poly_long_matches_kalshi_yes"].as_bool(),
            row["kalshi_fee_multiplier_milli"].as_u64(),
        ) {
            if explicit && exact && (1..=10_000).contains(&kmult) {
                return Some(Match {
                    kalshi: k.clone(),
                    poly: p.clone(),
                    aligned,
                    kmult,
                    reviewed: true,
                });
            }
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
    env::var("PRED_AUTO_PAPER").map_or(true, |v| v == "1")
}
fn min_secs_before_close() -> u64 {
    env::var("PRED_MIN_SECS_BEFORE_CLOSE")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(60)
        .max(60)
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
fn strict_exchange_timestamps() -> bool {
    env::var("PRED_REQUIRE_EXCHANGE_TIMESTAMP").is_ok_and(|v| v == "1")
}
fn source_millis(s: &str) -> Option<u128> {
    let sec = utc_seconds(s)?;
    let mut ms = 0u128;
    for (i, c) in s.as_bytes()[19..]
        .iter()
        .skip(1)
        .take_while(|c| c.is_ascii_digit())
        .take(3)
        .enumerate()
    {
        ms += u128::from(c - b'0') * [100, 10, 1][i];
    }
    Some(u128::from(sec) * 1000 + ms)
}
fn source_fresh_within(s: &str, max_age_ms: u128) -> bool {
    let Some(at) = source_millis(s) else {
        return false;
    };
    let local = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    at <= local + 1500 && local <= at + max_age_ms
}
fn source_fresh(s: &str) -> bool {
    source_fresh_within(s, 15_000)
}
pub(crate) fn ws_book_source_fresh(s: &str) -> bool {
    source_fresh_within(s, 15_000)
}
fn arb_source_fresh(s: &str) -> bool {
    source_fresh_within(s, 2_500)
}
pub(crate) fn spot_fresh_duration(asset: markets::Asset) -> Duration {
    match asset {
        markets::Asset::Btc | markets::Asset::Eth | markets::Asset::Sol => Duration::from_secs(15),
        markets::Asset::Hype | markets::Asset::Doge | markets::Asset::Xrp | markets::Asset::Zec => {
            Duration::from_secs(30)
        }
    }
}
pub(crate) fn spot_source_fresh(asset: markets::Asset, s: &str) -> bool {
    source_fresh_within(s, spot_fresh_duration(asset).as_millis())
}
fn bond_spot_fresh_duration(_asset: markets::Asset) -> Duration {
    Duration::from_secs(3)
}
fn bond_spot_source_fresh(asset: markets::Asset, s: &str) -> bool {
    source_fresh_within(s, bond_spot_fresh_duration(asset).as_millis())
}
fn fresh_book(b: &Book, venue: Venue) -> bool {
    let check = if b.elapsed == 0 {
        ws_book_source_fresh
    } else {
        source_fresh
    };
    b.elapsed <= 1000
        && b.received.elapsed() <= Duration::from_secs(1)
        && b.server_time.as_deref().map_or(
            venue == Venue::Kalshi && !strict_exchange_timestamps(),
            check,
        )
}
fn arb_fresh_book(b: &Book, venue: Venue) -> bool {
    b.elapsed <= 1000
        && b.received.elapsed() <= Duration::from_secs(1)
        && b.server_time.as_deref().map_or(
            venue == Venue::Kalshi && !strict_exchange_timestamps(),
            arb_source_fresh,
        )
}
fn timing(k: &Book, p: &Book) -> bool {
    k.received
        .max(p.received)
        .duration_since(k.received.min(p.received))
        <= Duration::from_millis(500)
        && arb_fresh_book(k, Venue::Kalshi)
        && arb_fresh_book(p, Venue::Poly)
}
fn leading_timing(k: &Book, p: &Book) -> bool {
    timing(k, p)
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
const PAIR_RESERVE: u64 = 5_000;
fn cross_directions(k: &Book, p: &Book, m: &Match, budget: u64) -> [Option<Estimate>; 2] {
    [false, true].map(|reverse| {
        let (y, n, v1, v2) = sides(k, p, m, reverse);
        markets::optimize(y, n, v1, v2, m.kmult, budget, PAIR_RESERVE)
    })
}
fn paper_directions(k: &Book, p: &Book, m: &Match, cash: (u64, u64)) -> [Option<Estimate>; 2] {
    [false, true].map(|reverse| {
        let (y, n, v1, v2) = sides(k, p, m, reverse);
        let (first, second) = if reverse { (cash.1, cash.0) } else { cash };
        markets::optimize_with_caps(
            y,
            n,
            v1,
            v2,
            m.kmult,
            cash.0 + cash.1,
            PAIR_RESERVE,
            first,
            second,
        )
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
fn record(
    batch: &mut ResearchBatch,
    label: &str,
    event: &str,
    route: &str,
    e: Estimate,
    ms: u64,
    status: &str,
) -> Result<()> {
    batch.push_market(research_db::MarketRow {
        unix_time: now(),
        venue: label.to_owned(),
        event: event.replace(['\r', '\n'], " "),
        contracts: e.qty,
        yes_cost: e.yes_cost as f64 / ONE as f64,
        no_cost: e.no_cost as f64 / ONE as f64,
        acquisition: (e.yes_cost + e.no_cost) as f64 / ONE as f64,
        fees: e.fees as f64 / ONE as f64,
        buffer: e.buffer as f64 / ONE as f64,
        net: e.net as f64 / ONE as f64,
        latency_ms: ms,
        status: status.to_owned(),
        route: route.replace(['\r', '\n'], " "),
    });
    Ok(())
}
#[derive(Clone)]
struct Pending {
    pair: Match,
    reverse: bool,
    qty: u64,
    initial: i128,
    observed: u64,
}
fn same_approved_pair(a: &Match, b: &Match) -> bool {
    a.reviewed
        && b.reviewed
        && a.kalshi.id == b.kalshi.id
        && a.poly.id == b.poly.id
        && a.kalshi.rules == b.kalshi.rules
        && a.poly.rules == b.poly.rules
        && a.kalshi.target == b.kalshi.target
        && a.poly.target == b.poly.target
        && a.aligned == b.aligned
        && a.kmult == b.kmult
}
#[derive(Default)]
struct LiquidityPolling {
    streak: u32,
    slowed: bool,
}
impl LiquidityPolling {
    fn observe(&mut self, impaired: bool, recovered: bool) {
        if impaired {
            self.streak = self.streak.saturating_add(1);
            if self.streak >= 3 {
                self.slowed = true;
            }
        } else if recovered {
            self.streak = 0;
            self.slowed = false;
        } else {
            // API errors/unknown liquidity interrupt a consecutive streak, but cannot prove recovery.
            self.streak = 0;
        }
    }
    fn interval(&self, base: u64) -> u64 {
        if self.slowed {
            base.max(10)
        } else {
            base
        }
    }
}
fn route_has_liquidity(k: &Book, p: &Book, pair: &Match, reverse: bool) -> bool {
    let (first, second, _, _) = sides(k, p, pair, reverse);
    !first.is_empty() && !second.is_empty()
}
fn route_view(e: Option<Estimate>, k: &Book, p: &Book, pair: &Match, reverse: bool) -> Value {
    let mut v = direction_json(e, direction_label(pair, reverse));
    v["status"] = json!(if e.is_some() {
        "ESTIMATED"
    } else if !route_has_liquidity(k, p, pair, reverse) {
        "INSUFFICIENT_LIQUIDITY"
    } else {
        "INSUFFICIENT_DEPTH_OR_BUDGET"
    });
    v
}
fn update_catalog(current: &mut Vec<Market>, result: Result<markets::Catalog>, at: u64) -> String {
    current.retain(|m| m.active_at(at));
    match result {
        Ok(mut catalog) => {
            if catalog.incomplete {
                // Preserve only assets omitted by a partially failed refresh. Fresh catalog
                // metadata always wins over the previous contract's metadata.
                let retained: Vec<_> = current
                    .iter()
                    .filter(|m| !catalog.markets.iter().any(|n| n.asset == m.asset))
                    .cloned()
                    .collect();
                let count = retained.len();
                catalog.markets.extend(retained);
                if count > 0 {
                    catalog.summary.push_str(&format!(
                        " | retained {count} active contracts (partial refresh)"
                    ));
                }
            }
            *current = catalog.markets;
            catalog.summary
        }
        Err(e) => format!(
            "Unavailable: {e:#} | retained {} active contracts",
            current.len()
        ),
    }
}
struct Scanner {
    polling: LiquidityPolling,
    base_interval: u64,
    kalshi: Vec<Market>,
    poly: Vec<Market>,
    poly_5m: Vec<Market>,
    poly_5m_refreshed: Option<Instant>,
    poly_15m_extra: Vec<Market>,
    poly_15m_extra_refreshed: Option<Instant>,
    poly_1h: Vec<Market>,
    poly_1h_refreshed: Option<Instant>,
    discovery: Vec<Value>,
    pairs: Vec<Match>,
    catalog_at: Option<Instant>,
    catalog_status: (String, String),
    pending: Vec<Pending>,
    priority: Vec<priority::Candidate>,
    consecutive_book_gaps: u64,
    last_spots:
        std::collections::HashMap<markets::Asset, std::collections::VecDeque<(f64, Instant)>>,
    random_open: Option<Arc<random_open::RandomOpenShadow>>,
}
impl Scanner {
    fn new() -> Self {
        Self {
            polling: LiquidityPolling::default(),
            base_interval: 2,
            kalshi: vec![],
            poly: vec![],
            poly_5m: vec![],
            poly_5m_refreshed: None,
            poly_15m_extra: vec![],
            poly_15m_extra_refreshed: None,
            poly_1h: vec![],
            poly_1h_refreshed: None,
            discovery: vec![],
            pairs: vec![],
            catalog_at: None,
            catalog_status: ("Waiting".into(), "Waiting".into()),
            pending: vec![],
            priority: vec![],
            consecutive_book_gaps: 0,
            last_spots: std::collections::HashMap::new(),
            random_open: None,
        }
    }
    async fn refresh(&mut self, api: &Api) -> Result<(String, String)> {
        let (k, p) = tokio::join!(api.catalog(Venue::Kalshi), api.catalog(Venue::Poly));
        let ks = update_catalog(&mut self.kalshi, k, now());
        let ps = update_catalog(&mut self.poly, p, now());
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
        // Expose exact review text and safe reusable template in dashboard.
        for d in &mut self.discovery {
            if let Some(pair) = self.pairs.iter().find(|x| {
                d["kalshi_id"].as_str() == Some(x.kalshi.id.as_str())
                    && d["poly_id"].as_str() == Some(x.poly.id.as_str())
            }) {
                d["kalshi_template"] = json!(normalize_rule_template(&pair.kalshi));
                d["poly_template"] = json!(normalize_rule_template(&pair.poly));
                if pair.reviewed {
                    d["status"] = json!("APPROVED");
                } else {
                    d["review_diagnostic"] = json!(template_review_diagnostic(pair, &templates));
                }
            }
        }
        console::catalog(&ks, &ps, self.discovery.len(), self.pairs.len());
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
        let mut audit = telemetry::ScanAudit::new(revision);
        let mut batch = ResearchBatch::new(control, revision);
        let mut result = self
            .scan_inner(
                api, control, revision, budget, live, force, &mut audit, &mut batch,
            )
            .await;
        if result.is_ok() && !force {
            // Run 15m arbitrage priority entries/exits first so 15m bonding only enters
            // when no current 15m arbitrage trade is open for that asset/window.
            let candidates = std::mem::take(&mut self.priority);
            result = priority::run(api, control, revision, live, candidates, &mut audit).await;
            if result.is_ok() {
                let mut bond_records = Vec::new();
                let mut lead_records = Vec::new();
                tokio::join!(
                    Self::scan_bonds(
                        &self.kalshi,
                        &self.poly,
                        &mut self.poly_5m,
                        &mut self.poly_5m_refreshed,
                        &mut self.poly_15m_extra,
                        &mut self.poly_15m_extra_refreshed,
                        &mut self.poly_1h,
                        &mut self.poly_1h_refreshed,
                        api,
                        control,
                        revision,
                        &mut bond_records,
                    ),
                    Self::scan_leading(
                        &self.pairs,
                        &mut self.last_spots,
                        api,
                        control,
                        revision,
                        &mut lead_records,
                    ),
                );
                if let Some(ro) = self.random_open.as_ref() {
                    ro.observe_markets(
                        self.poly_5m
                            .iter()
                            .chain(self.kalshi.iter())
                            .chain(self.poly.iter())
                            .chain(self.poly_15m_extra.iter()),
                    );
                }
                console::bond_scan(&bond_records);
                for rec in bond_records {
                    audit.push("bonds", rec);
                }
                for rec in lead_records {
                    audit.push("leads", rec);
                }
            }
        }
        if let Err(e) = tokio::task::spawn_blocking(move || batch.flush())
            .await
            .context("research writer task")?
        {
            audit.value["research_write_error"] = json!(format!("{e:#}"));
            console::warning(&format!("Research log batch: {e:#}"));
            if result.is_ok() {
                result = Err(e);
            }
        }
        if let Ok(mut g) = controls::lock_revision(control, revision) {
            maybe_execute_rebalance(&mut g.ledger, Some(&mut audit));
            audit_portfolio(&g.ledger, &mut audit);
            audit.value["config_tag"] = json!(telemetry::config_tag(
                g.ledger.bond_policy(),
                leading::LeadPolicy::default(),
                g.ledger.take_profit_policy().bps,
                execution::delay().as_millis() as u64,
                execution::slip(),
            ));
        }
        audit.value["api_usage"] = api.metrics();
        audit.value["trade_prints"] = api.drain_prints();
        audit.value["ws"] = api.ws_status();
        if let Ok(mut state) = live.lock() {
            state["api_usage"] = audit.value["api_usage"].clone();
        }
        console::portfolio(&audit.value["portfolio"]);
        let status = if result.is_ok() { "COMPLETE" } else { "ERROR" };
        let error = result.as_ref().err().map(|e| format!("{e:#}"));
        audit.finish(status, error)?;
        result
    }
    #[allow(clippy::too_many_arguments)]
    async fn scan_inner(
        &mut self,
        api: &Api,
        control: &controls::Shared,
        revision: u64,
        budget: u64,
        live: &Live,
        force: bool,
        audit: &mut telemetry::ScanAudit,
        batch: &mut ResearchBatch,
    ) -> Result<()> {
        let start = Instant::now();
        self.priority.clear();
        let t = now();
        let expired = self
            .kalshi
            .iter()
            .chain(&self.poly)
            .any(|m| !m.active_at(t));
        let missing = markets::Asset::ALL.iter().any(|a| {
            !self.kalshi.iter().any(|m| m.asset == *a) || !self.poly.iter().any(|m| m.asset == *a)
        });
        let unknown = self
            .kalshi
            .iter()
            .chain(&self.poly)
            .any(|m| m.target.is_none());
        let recovery = self.consecutive_book_gaps >= 2;
        let refresh_every = if missing || unknown {
            10
        } else if recovery {
            15
        } else {
            30
        };
        if force
            || expired
            || self
                .catalog_at
                .is_none_or(|x| x.elapsed() >= Duration::from_secs(refresh_every))
        {
            self.refresh(api).await?;
            audit.value["catalog_refresh"] = json!(if force {
                "FORCED"
            } else if expired {
                "ROLLOVER"
            } else if recovery {
                "BOOK_RECOVERY"
            } else {
                "PERIODIC"
            });
        }
        audit.value["catalog"] = json!({"kalshi":self.catalog_status.0,"poly":self.catalog_status.1,"candidates":self.discovery,"equal_target_pairs":self.pairs.len()});
        let mut tasks = tokio::task::JoinSet::new();
        let mut requested: Vec<Market> = self
            .kalshi
            .iter()
            .chain(&self.poly)
            .filter(|m| m.active_at(now()))
            .cloned()
            .collect();
        // Monitor exact held market IDs even when discovery temporarily omits them.
        let held = controls::lock_revision(control, revision)?
            .ledger
            .open_trades();
        for t in held {
            let Some(asset) = markets::Asset::from_name(&t.asset) else {
                continue;
            };
            let end = t.window_start + 900;
            if now() >= end {
                continue;
            }
            for (venue, id) in [(Venue::Kalshi, t.kalshi_id), (Venue::Poly, t.poly_id)] {
                if requested.iter().any(|m| m.venue == venue && m.id == id) {
                    continue;
                }
                requested.push(Market {
                    venue,
                    asset,
                    id,
                    title: format!("{} held position", t.asset),
                    rules: String::new(),
                    close: markets::utc_format(end),
                    window_start: t.window_start,
                    window_end: end,
                    target: None,
                });
            }
        }
        for m in requested {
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
                        "{} {} ({}): {}ms, {} YES / {} NO levels; {}; timestamp: {}",
                        m.venue.name(),
                        m.asset.name(),
                        m.id,
                        b.elapsed,
                        b.yes.len(),
                        b.no.len(),
                        b.liquidity().label(),
                        b.server_time
                            .as_deref()
                            .unwrap_or("not provided; local receipt only")
                    ));
                    let mut entry = telemetry::market_fields(&m, now());
                    entry["status"] = json!("RECEIVED");
                    entry["liquidity"] = json!(b.liquidity().label());
                    entry["latency_ms"] = json!(b.elapsed);
                    entry["server_time"] = json!(b.server_time);
                    entry["yes_levels"] = json!(b.yes.len());
                    entry["no_levels"] = json!(b.no.len());
                    audit.push("books", entry);
                    books.push((m, b));
                }
                Ok((m, Err(e))) => {
                    let mut entry = telemetry::market_fields(&m, now());
                    entry["status"] = json!("BOOK_REJECTED");
                    entry["error"] = json!(format!("{e:#}"));
                    audit.push("books", entry);
                    failed += 1;
                    health.push(format!(
                        "{} {} ({}): {e:#}",
                        m.venue.name(),
                        m.asset.name(),
                        m.id
                    ));
                }
                Err(e) => {
                    failed += 1;
                    health.push(format!("Order-book task error: {e}"));
                    audit.push(
                        "books",
                        json!({"status":"TASK_ERROR","error":e.to_string()}),
                    );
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
        // Track all venue/asset slots; scope global liquidity backoff to core BTC/ETH
        // so thinner altcoin books do not slow down BTC/ETH scan cadence.
        let at = now();
        let mut gaps = 0;
        let mut liquidity_impaired = false;
        let mut all_two_sided = true;
        for venue in [Venue::Kalshi, Venue::Poly] {
            for asset in markets::Asset::ALL {
                let catalog = if venue == Venue::Kalshi {
                    &self.kalshi
                } else {
                    &self.poly
                };
                let markets: Vec<_> = catalog
                    .iter()
                    .filter(|m| m.asset == asset && m.active_at(at))
                    .collect();
                let fresh = |b: &Book| fresh_book(b, venue);
                let available: Vec<_> = markets
                    .iter()
                    .filter_map(|m| get(m))
                    .filter(|b| fresh(b))
                    .collect();
                let status = if available
                    .iter()
                    .any(|b| b.liquidity() == markets::Liquidity::TwoSided)
                {
                    "USABLE"
                } else if available
                    .iter()
                    .any(|b| b.liquidity() == markets::Liquidity::OneSided)
                {
                    "ONE_SIDED_LIQUIDITY"
                } else if !available.is_empty() {
                    "NO_LIQUIDITY"
                } else if markets.is_empty() {
                    "MISSING_CATALOG"
                } else if markets.iter().any(|m| get(m).is_some()) {
                    "LOCAL_OR_TIMESTAMP_STALE"
                } else {
                    "BOOK_REJECTED"
                };
                if asset.is_core() {
                    liquidity_impaired |= matches!(status, "ONE_SIDED_LIQUIDITY" | "NO_LIQUIDITY");
                    all_two_sided &= status == "USABLE";
                }
                // Catalog recovery targets transport/discovery failures, not ordinary thin markets.
                if matches!(
                    status,
                    "MISSING_CATALOG" | "LOCAL_OR_TIMESTAMP_STALE" | "BOOK_REJECTED"
                ) {
                    gaps += 1;
                }
                let left = markets
                    .first()
                    .map_or(900 - at % 900, |m| m.window_end.saturating_sub(at));
                audit.push("slots",json!({"venue":venue.name(),"asset":asset.name(),"status":status,"seconds_remaining":left,"phase":telemetry::phase(left)}));
            }
        }
        self.consecutive_book_gaps = if gaps == 0 {
            0
        } else {
            self.consecutive_book_gaps.saturating_add(1)
        };
        let previous_interval = self.polling.interval(self.base_interval);
        self.polling.observe(liquidity_impaired, all_two_sided);
        let next_interval = self.polling.interval(self.base_interval);
        audit.value["polling"] = json!({"previous_interval_secs":previous_interval,"interval_secs":next_interval,
            "base_interval_secs":self.base_interval,"liquidity_streak":self.polling.streak,"slowed":self.polling.slowed,
            "liquidity_impaired":liquidity_impaired,"all_two_sided":all_two_sided});
        if previous_interval != next_interval {
            console::warning(&format!(
                "Liquidity polling: {previous_interval}s -> {next_interval}s ({})",
                if self.polling.slowed {
                    "three consecutive impaired scans"
                } else {
                    "fresh two-sided books recovered"
                }
            ));
        }
        // Reuse the exact same current snapshots for forward validation and both route directions.
        for pending in self.pending.drain(..) {
            let still_reviewed = self.pairs.iter().any(|p| {
                p.reviewed
                    && p.kalshi.id == pending.pair.kalshi.id
                    && p.poly.id == pending.pair.poly.id
                    && p.kalshi.target == pending.pair.kalshi.target
                    && p.poly.target == pending.pair.poly.target
                    && p.kalshi.rules == pending.pair.kalshi.rules
                    && p.poly.rules == pending.pair.poly.rules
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
                        PAIR_RESERVE,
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
            audit.push("forward",json!({"kalshi":pending.pair.kalshi.id,"poly":pending.pair.poly.id,"qty":pending.qty,"initial_observed":pending.observed,"initial_net_micro":pending.initial,"forward_net_micro":recheck,"status":status}));
            batch.push_forward(research_db::ForwardRow {
                unix_time: now(),
                kalshi: pending.pair.kalshi.id.clone(),
                poly: pending.pair.poly.id.clone(),
                qty: pending.qty,
                initial_net: pending.initial as f64 / ONE as f64,
                forward_net: recheck.map(|n| n as f64 / ONE as f64),
                status: status.to_owned(),
            });
        }
        let mut found = 0;
        let mut latest = vec![];
        let mut comparisons = vec![];
        let mut route_failures = 0;
        for (m, b) in &books {
            if !m.active_at(now()) || b.received.elapsed() > Duration::from_secs(2) {
                continue;
            }
            // Record each observed ask independently; None means no executable price.
            batch.push_price(research_db::PriceRow {
                unix_time: now(),
                asset: m.asset.name().to_owned(),
                venue: m.venue.name().to_owned(),
                market_id: m.id.clone(),
                yes_ask: b.yes.first().map(|l| l.price as f64 / ONE as f64),
                no_ask: b.no.first().map(|l| l.price as f64 / ONE as f64),
            });
            if m.rules.is_empty() {
                continue;
            }
            if let Some(e) = markets::optimize(
                &b.yes,
                &b.no,
                m.venue,
                m.venue,
                self.pairs
                    .iter()
                    .filter(|p| p.reviewed && m.venue == Venue::Kalshi && p.kalshi.id == m.id)
                    .map(|p| p.kmult)
                    .max()
                    .unwrap_or(1000),
                budget,
                PAIR_RESERVE,
            ) {
                record(
                    batch,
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
        // Checkpoint active simulation runtime and refresh marks for open paper trades.
        let _ = guard.ledger.checkpoint_runtime(now());
        guard.ledger.clear_marks();
        let open_list = guard.ledger.open_trades();
        for t in open_list {
            if t.impaired() {
                audit.push("marks",json!({"trade_key":t.key,"status":"RESIDUAL_AWAITING_SETTLEMENT","remaining":t.exec.left}));
                continue;
            }
            let kb = books
                .iter()
                .find(|(m, _)| m.venue == Venue::Kalshi && m.id == t.kalshi_id)
                .map(|(_, b)| b);
            let pb = books
                .iter()
                .find(|(m, _)| m.venue == Venue::Poly && m.id == t.poly_id)
                .map(|(_, b)| b);
            if let (Some(k), Some(p)) = (kb, pb) {
                if !timing(k, p) {
                    audit.push("marks",json!({"trade_key":t.key,"asset":t.asset,"status":"FRESHNESS_REJECTED","seconds_remaining":t.window_start.saturating_add(900).saturating_sub(now())}));
                    continue;
                }
                let k_opp = if t.kalshi_side_yes { &k.no } else { &k.yes };
                let p_opp = if t.poly_side_yes { &p.no } else { &p.yes };
                if k_opp.is_empty() || p_opp.is_empty() {
                    audit.push("marks",json!({"trade_key":t.key,"asset":t.asset,"status":"INSUFFICIENT_EXIT_LIQUIDITY","net_micro":Value::Null,"kalshi_exit_levels":k_opp.len(),"poly_exit_levels":p_opp.len()}));
                    continue;
                }
                let k_adj = execution::adjust(k_opp);
                let p_adj = execution::adjust(p_opp);
                let (k_opp, p_opp) = (&k_adj, &p_adj);
                if let (Some(k_exit), Some(p_exit)) = (
                    markets::exit_quote(k_opp, t.qty, Venue::Kalshi, t.kmult),
                    markets::exit_quote(p_opp, t.qty, Venue::Poly, t.kmult),
                ) {
                    let current_net = k_exit.net() + p_exit.net() - i128::from(t.total());
                    guard.ledger.update_mark(t.key.clone(), current_net);
                    audit.push("marks",json!({"trade_key":t.key,"asset":t.asset,"status":"MARKED","seconds_remaining":t.window_start.saturating_add(900).saturating_sub(now()),"net_micro":current_net,"committed_micro":t.total(),"return_pct":current_net as f64/t.total() as f64*100.0,"kalshi_gross":k_exit.gross,"kalshi_exit_fee":k_exit.fee,"poly_gross":p_exit.gross,"poly_exit_fee":p_exit.fee}));
                    // Hold hedged 15m arb pairs to settlement: avoids double exit fees and asymmetric
                    // partial-exit leg risk (subject to cross-venue oracle divergence; Lead/Lag TP/SL stays active).
                    const ARB_EARLY_EXIT_ENABLED: bool = false;
                    let policy = guard.ledger.take_profit_policy();
                    let rebalancing = guard.ledger.needs_rebalance();
                    let at = now();
                    if ARB_EARLY_EXIT_ENABLED
                        && k_exit.net() >= 0
                        && p_exit.net() >= 0
                        && at.saturating_add(180) < t.window_start + 900
                        && arb_fresh_book(k, Venue::Kalshi)
                        && arb_fresh_book(p, Venue::Poly)
                        && timing(k, p)
                        && !force
                    {
                        if t.meets_arb_tp(policy, current_net) {
                            self.priority.push(priority::Candidate::exit(
                                t.clone(),
                                policy,
                                current_net as u64,
                                k_exit,
                                p_exit,
                            ));
                        } else if rebalancing && current_net > 0 {
                            // During an auto-rebalance drain, close open arb positions as soon as they are in profit.
                            self.priority.push(priority::Candidate::rebalance_exit(
                                t.clone(),
                                policy,
                                current_net as u64,
                                k_exit,
                                p_exit,
                            ));
                        }
                    }
                }
            }
        }
        // Mark open cross-venue leading trades against their live venue bids.
        let mut lead_exit_candidates: Vec<(
            leading::LeadTrade,
            Market,
            paper::TakeProfitPolicy,
            bool,
            bool,
        )> = Vec::new();
        for l in guard.ledger.open_leads() {
            if let Some((m, b)) = books
                .iter()
                .find(|(m, _)| m.venue == l.venue && m.id == l.market_id)
            {
                if !fresh_book(b, l.venue) {
                    audit.push("marks",json!({"trade_key":l.key,"asset":l.asset,"status":"FRESHNESS_REJECTED","seconds_remaining":l.window_start.saturating_add(900).saturating_sub(now())}));
                    continue;
                }
                let opp = if l.side_yes { &b.no } else { &b.yes };
                if opp.is_empty() {
                    audit.push("marks",json!({"trade_key":l.key,"asset":l.asset,"status":"INSUFFICIENT_EXIT_LIQUIDITY","net_micro":Value::Null,"exit_levels":0}));
                    continue;
                }
                let adj = execution::adjust(opp);
                if let Some(exit) = markets::exit_quote(&adj, l.qty, l.venue, l.kmult) {
                    let current_net = exit.net() - i128::from(l.total());
                    guard.ledger.update_mark(l.key.clone(), current_net);
                    audit.push("marks",json!({"trade_key":l.key,"asset":l.asset,"status":"MARKED","seconds_remaining":l.window_start.saturating_add(900).saturating_sub(now()),"net_micro":current_net,"committed_micro":l.total(),"return_pct":current_net as f64/l.total() as f64*100.0,"exit_gross":exit.gross,"exit_fee":exit.fee}));
                    let raw_policy = guard.ledger.take_profit_policy();
                    let lead_tp_policy = paper::TakeProfitPolicy {
                        enabled: raw_policy.enabled,
                        bps: raw_policy.bps.max(leading::min_tp_bps(&l.asset)),
                    };
                    let rebalancing = guard.ledger.needs_rebalance();
                    let sl_bps = leading::stop_loss_bps(&l.asset);
                    let stop_threshold = -(i128::from(l.total()) * i128::from(sl_bps) / 10_000);
                    let hit_stop = current_net <= stop_threshold;
                    let hit_tp = lead_tp_policy.meets(l.total(), current_net)
                        || (rebalancing && current_net > 0);
                    let at = now();
                    if exit.net() >= 0
                        && at.saturating_add(2) < l.window_start + 900
                        && !force
                        && (hit_tp || hit_stop)
                    {
                        lead_exit_candidates.push((
                            l.clone(),
                            m.clone(),
                            lead_tp_policy,
                            rebalancing,
                            hit_stop && !hit_tp,
                        ));
                    }
                }
            }
        }
        // Ensure an unavailable market never appears as a zero-valued mark.
        for t in guard.ledger.open_trades() {
            if !audit.value["marks"]
                .as_array()
                .is_some_and(|a| a.iter().any(|m| m["trade_key"] == t.key))
            {
                audit.push("marks",json!({"trade_key":t.key,"asset":t.asset,"status":"BOOK_OR_DEPTH_UNAVAILABLE","seconds_remaining":t.window_start.saturating_add(900).saturating_sub(now()),"net_micro":Value::Null}));
            }
        }
        for l in guard.ledger.open_leads() {
            if !audit.value["marks"]
                .as_array()
                .is_some_and(|a| a.iter().any(|m| m["trade_key"] == l.key))
            {
                audit.push("marks",json!({"trade_key":l.key,"asset":l.asset,"status":"BOOK_OR_DEPTH_UNAVAILABLE","seconds_remaining":l.window_start.saturating_add(900).saturating_sub(now()),"net_micro":Value::Null}));
            }
        }
        for pair in &self.pairs {
            let asset = pair.kalshi.asset.name();
            match (get(&pair.kalshi), get(&pair.poly)) {
                (Some(k), Some(p))
                    if timing(k, p) && markets::compatible_target(&pair.kalshi, &pair.poly) =>
                {
                    let directions = cross_directions(k, p, pair, budget);
                    comparisons.push(json!({"asset":asset,"event":pair.kalshi.title,"reviewed":pair.reviewed,"routes":[route_view(directions[0],k,p,pair,false),route_view(directions[1],k,p,pair,true)],"best":best_cross(directions).map(|(_,r)|if r{1}else{0})}));
                    if let Some((e, reverse)) = best_cross(directions) {
                        let status = if pair.reviewed && e.net >= 20_000 {
                            "REVIEWED_ESTIMATE"
                        } else if pair.reviewed {
                            "BELOW_THRESHOLD"
                        } else {
                            "UNVERIFIED_MATCH"
                        };
                        record(
                            batch,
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
                        let arb_enabled = guard.ledger.arb_enabled();
                        let rebalancing = guard.ledger.needs_rebalance();
                        let mut decision = if !pair.reviewed {
                            "UNREVIEWED"
                        } else if !auto_paper_enabled() {
                            "AUTO_DISABLED"
                        } else if rebalancing {
                            "REBALANCE_PAUSED"
                        } else if !arb_enabled {
                            "ARB_PAUSED"
                        } else if pair.kalshi.window_end.saturating_sub(now()) < cutoff {
                            "TOO_CLOSE_TO_EXPIRY"
                        } else {
                            "WAITING_OR_BELOW_THRESHOLD"
                        };
                        let secs_left = pair.kalshi.window_end.saturating_sub(now());
                        if status == "REVIEWED_ESTIMATE" {
                            audit.push("forward",json!({"status":"INITIAL_CANDIDATE","kalshi":pair.kalshi.id,"poly":pair.poly.id,"qty":e.qty,"initial_net_micro":e.net,"initial_observed":now()}));
                            self.pending.push(Pending {
                                pair: pair.clone(),
                                reverse,
                                qty: e.qty,
                                initial: e.net,
                                observed: now(),
                            });
                        }
                        // Only the priority sequence may commit a paper fill.
                        if pair.reviewed
                            && auto_paper_enabled()
                            && arb_enabled
                            && !rebalancing
                            && secs_left >= cutoff
                        {
                            if pair.kalshi.asset == markets::Asset::Hype {
                                decision = "ASSET_EXCLUDED_FROM_ARB";
                            } else if guard
                                .ledger
                                .next_arb_key(asset, pair.kalshi.window_start, now())
                                .is_none()
                            {
                                decision = "ALREADY_TRADED_WINDOW";
                            } else if force {
                                decision = "RESEARCH_ONLY";
                            } else if !priority::tight_arb_spread(k)
                                || !priority::tight_arb_spread(p)
                            {
                                decision = "SPREAD_TOO_WIDE";
                            } else if let Some((candidate, reverse)) = best_cross(paper_directions(
                                k,
                                p,
                                pair,
                                guard.ledger.arb_entry_cash(),
                            )) {
                                if candidate.net >= priority::MIN_NET && timing(k, p) {
                                    decision = "PRIORITY_QUEUED";
                                    self.priority.push(priority::Candidate::entry(
                                        pair.clone(),
                                        reverse,
                                        candidate,
                                    ));
                                } else {
                                    decision = "ENTRY_BELOW_THRESHOLD_OR_STALE";
                                }
                            } else {
                                decision = "ENTRY_DEPTH_OR_VENUE_FUNDS";
                            }
                        }
                        audit.push("decisions",json!({"asset":asset,"kalshi":pair.kalshi.id,"poly":pair.poly.id,"status":decision,"route_liquidity":[route_has_liquidity(k,p,pair,false),route_has_liquidity(k,p,pair,true)],
                          "estimated_net_micro":e.net,"quantity":e.qty,"seconds_remaining":secs_left,"phase":telemetry::phase(secs_left),"reviewed":pair.reviewed,"venue_cash_micro":guard.ledger.cash_by_venue()}));
                    } else {
                        let reason = if !route_has_liquidity(k, p, pair, false)
                            && !route_has_liquidity(k, p, pair, true)
                        {
                            "INSUFFICIENT_LIQUIDITY"
                        } else {
                            "NO_DEPTH_OR_RESEARCH_BUDGET"
                        };
                        audit.push("decisions",json!({"asset":asset,"kalshi":pair.kalshi.id,"poly":pair.poly.id,"status":reason,"route_liquidity":[route_has_liquidity(k,p,pair,false),route_has_liquidity(k,p,pair,true)],"seconds_remaining":pair.kalshi.window_end.saturating_sub(now())}));
                        latest.push(format!("{asset}: {}", reason.replace('_', " ")));
                    }
                }
                (Some(k), Some(p)) => {
                    audit.push("decisions",json!({"asset":asset,"kalshi":pair.kalshi.id,"poly":pair.poly.id,"status":"FRESHNESS_REJECTED","kalshi_latency_ms":k.elapsed,"poly_latency_ms":p.elapsed,"poly_time":p.server_time,"seconds_remaining":pair.kalshi.window_end.saturating_sub(now())}));
                    route_failures += 1;
                    latest.push(format!(
                        "{asset}: freshness rejected ({}ms / {}ms; PM timestamp {})",
                        k.elapsed,
                        p.elapsed,
                        p.server_time.as_deref().unwrap_or("missing")
                    ));
                }
                _ => {
                    route_failures += 1;
                    let mut missing = vec![];
                    if get(&pair.kalshi).is_none() {
                        missing.push("Kalshi")
                    }
                    if get(&pair.poly).is_none() {
                        missing.push("Polymarket US")
                    }
                    audit.push("decisions",json!({"asset":asset,"kalshi":pair.kalshi.id,"poly":pair.poly.id,"status":"CROSS_BOOK_UNAVAILABLE","missing":missing,"seconds_remaining":pair.kalshi.window_end.saturating_sub(now())}));
                    latest.push(format!(
                        "{asset}: cross book unavailable ({})",
                        missing.join(", ")
                    ));
                }
            }
        }
        drop(guard);
        if !lead_exit_candidates.is_empty() {
            tokio::time::sleep(execution::delay()).await;
            for (l, market, policy, rebalancing, is_stop) in lead_exit_candidates {
                // Bypass WS cache and fetch a fresh live REST book for exit fill simulation.
                let Ok(raw_book) = api.book_rest(&market).await else {
                    audit.push("leads", json!({"key": l.key, "status": if is_stop { "SL_BOOK_ERROR" } else { "TP_BOOK_ERROR" }}));
                    continue;
                };
                if !fresh_book(&raw_book, l.venue) {
                    audit.push("leads", json!({"key": l.key, "status": if is_stop { "SL_STALE_BOOK" } else { "TP_STALE_BOOK" }}));
                    continue;
                }
                let opp = if l.side_yes {
                    &raw_book.no
                } else {
                    &raw_book.yes
                };
                let adj = execution::adjust(opp);
                let Some(exit) = markets::exit_quote(&adj, l.qty, l.venue, l.kmult) else {
                    audit.push(
                        "leads",
                        json!({"key": l.key, "status": if is_stop { "SL_INSUFFICIENT_DEPTH" } else { "TP_INSUFFICIENT_DEPTH" }}),
                    );
                    continue;
                };
                let current_net = exit.net() - i128::from(l.total());
                let sl_bps = leading::stop_loss_bps(&l.asset);
                let stop_threshold = -(i128::from(l.total()) * i128::from(sl_bps) / 10_000);
                let sl_recovered_during_delay = is_stop && current_net > stop_threshold;
                let still_valid = if is_stop {
                    // Once a stop-loss is triggered and sent, it executes at the post-delay live bid
                    // rather than getting a free look-ahead cancel if price ticks back during delay.
                    exit.net() >= 0
                } else {
                    exit.net() >= 0
                        && (policy.meets(l.total(), current_net)
                            || (rebalancing && current_net > 0))
                };
                if !still_valid {
                    let status = if is_stop {
                        "SL_NEGATIVE_PROCEEDS"
                    } else {
                        "TP_BELOW_TARGET"
                    };
                    audit.push("leads", json!({"key": l.key, "asset": l.asset, "status": status, "net_micro": current_net}));
                    continue;
                }
                let Ok(mut g) = controls::lock_revision(control, revision) else {
                    continue;
                };
                let res = if is_stop {
                    g.ledger
                        .stop_loss_lead(&l.key, now(), exit.gross, exit.fee, sl_bps)
                } else {
                    g.ledger
                        .take_profit_lead(&l.key, now(), exit.gross, exit.fee, policy.bps)
                };
                if let Ok(Some(settled)) = res {
                    let net_usd = settled.net() as f64 / ONE as f64;
                    let ret_pct = net_usd / (l.total() as f64 / ONE as f64) * 100.0;
                    console::lead_closed(&settled);
                    audit.push(
                        "leads",
                        json!({
                            "key": l.key,
                            "asset": l.asset,
                            "status": if is_stop { "STOP_LOSS" } else { "TAKE_PROFIT" },
                            "gross_micro": exit.gross,
                            "exit_fee_micro": exit.fee,
                            "net_micro": settled.net(),
                            "return_pct": ret_pct,
                            "target_pct": if is_stop { -(sl_bps as f64 / 100.0) } else { policy.bps as f64 / 100.0 },
                            "exit_latency_ms": raw_book.elapsed,
                            "sl_recovered_during_delay": sl_recovered_during_delay,
                        }),
                    );
                    maybe_execute_rebalance(&mut g.ledger, Some(&mut *audit));
                }
            }
        }
        let cross_status = if self.discovery.is_empty() {
            "No equal-window 15-minute crypto contract candidates".to_owned()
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
        audit.value["counts"] = json!({"estimates":found,"failed":failed,"route_failures":route_failures,"reviewed_pairs":self.pairs.iter().filter(|p|p.reviewed).count()});
        let src = &self.catalog_status;
        set_live(
            live,
            json!({"status":if found>0{"Research scan completed"}else{"No eligible quotes"},"scanned":found,"failed":failed,"route_failures":route_failures,"scan_ms":start.elapsed().as_millis(),"kalshi":src.0,"poly":src.1,"candidates":self.discovery,"reviewed_pairs":self.pairs.iter().filter(|p|p.reviewed).count(),"latest":latest.join(" | "),"cross":comparisons,"book_health":health,"cross_status":cross_status,"candidate_count":self.discovery.len(),"polling":audit.value["polling"]}),
        );
        console::scan(
            &audit.value,
            found,
            failed,
            start.elapsed().as_millis(),
            &cross_status,
        );
        Ok(())
    }
    async fn scan_bonds(
        kalshi: &[Market],
        poly: &[Market],
        poly_5m: &mut Vec<Market>,
        poly_5m_refreshed: &mut Option<Instant>,
        poly_15m_extra: &mut Vec<Market>,
        poly_15m_extra_refreshed: &mut Option<Instant>,
        poly_1h: &mut Vec<Market>,
        poly_1h_refreshed: &mut Option<Instant>,
        api: &Api,
        control: &controls::Shared,
        revision: u64,
        records: &mut Vec<Value>,
    ) {
        if !auto_paper_enabled() {
            return;
        }
        let bond_policy = {
            let Ok(guard) = controls::lock_revision(control, revision) else {
                return;
            };
            guard.ledger.bond_policy()
        };
        let at_now = now();
        let secs_left_5m = bonding::WINDOW_SECS - (at_now % bonding::WINDOW_SECS);
        let secs_left_15m = bonding::WINDOW_SECS_15M - (at_now % bonding::WINDOW_SECS_15M);
        let secs_left_1h = bonding::WINDOW_SECS_1H - (at_now % bonding::WINDOW_SECS_1H);
        let effective_window_secs = bond_policy.effective_window_secs();
        let in_5m_window = (5..=effective_window_secs).contains(&secs_left_5m);
        let in_15m_window = (5..=effective_window_secs).contains(&secs_left_15m);
        let in_1h_window = (5..=effective_window_secs).contains(&secs_left_1h);
        if !in_5m_window && !in_15m_window && !in_1h_window {
            return;
        }
        if in_5m_window {
            let current_5m_end = at_now + secs_left_5m;
            let refresh_5m = poly_5m.is_empty()
                || poly_5m
                    .iter()
                    .any(|m| m.window_end != current_5m_end || !m.active_at(at_now))
                || (poly_5m.len() < markets::Asset::BOND_ALL.len()
                    && poly_5m_refreshed.is_none_or(|t| t.elapsed() >= Duration::from_secs(10)))
                || poly_5m_refreshed.is_none_or(|t| t.elapsed() >= Duration::from_secs(60));
            if refresh_5m {
                match api.poly_5m_catalog().await {
                    Ok(ms) => {
                        *poly_5m = ms;
                        *poly_5m_refreshed = Some(Instant::now());
                    }
                    Err(e) => {
                        let msg = format!("{e:#}");
                        console::warning(&format!("Polymarket 5m catalog refresh failed: {msg}"));
                        records.push(json!({"timeframe":"5m","status":"CATALOG_ERROR","error":msg,"seconds_remaining":secs_left_5m}));
                    }
                }
            }
        }
        if in_15m_window {
            let current_15m_end = at_now + secs_left_15m;
            let refresh_15m_extra = poly_15m_extra.is_empty()
                || poly_15m_extra
                    .iter()
                    .any(|m| m.window_end != current_15m_end || !m.active_at(at_now))
                || (poly_15m_extra.len() < markets::Asset::BOND_15M_EXTRA.len()
                    && poly_15m_extra_refreshed
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(10)))
                || poly_15m_extra_refreshed.is_none_or(|t| t.elapsed() >= Duration::from_secs(60));
            if refresh_15m_extra {
                match api.poly_15m_bond_extras().await {
                    Ok(ms) => {
                        *poly_15m_extra = ms;
                        *poly_15m_extra_refreshed = Some(Instant::now());
                    }
                    Err(e) => {
                        let msg = format!("{e:#}");
                        console::warning(&format!(
                            "Polymarket 15m extra bond catalog refresh failed: {msg}"
                        ));
                        records.push(json!({"timeframe":"15m","status":"CATALOG_ERROR","error":msg,"seconds_remaining":secs_left_15m}));
                    }
                }
            }
        }
        if in_1h_window {
            let current_1h_end = at_now + secs_left_1h;
            let refresh_1h = poly_1h.is_empty()
                || poly_1h
                    .iter()
                    .any(|m| m.window_end != current_1h_end || !m.active_at(at_now))
                || (poly_1h.len() < markets::Asset::BOND_1H.len()
                    && poly_1h_refreshed.is_none_or(|t| t.elapsed() >= Duration::from_secs(10)))
                || poly_1h_refreshed.is_none_or(|t| t.elapsed() >= Duration::from_secs(60));
            if refresh_1h {
                match api.poly_1h_catalog().await {
                    Ok(ms) => {
                        *poly_1h = ms;
                        *poly_1h_refreshed = Some(Instant::now());
                    }
                    Err(e) => {
                        let msg = format!("{e:#}");
                        console::warning(&format!("Polymarket 1h catalog refresh failed: {msg}"));
                        records.push(json!({"timeframe":"1h","status":"CATALOG_ERROR","error":msg,"seconds_remaining":secs_left_1h}));
                    }
                }
            }
        }
        let at_bond = now();
        let (eligible_5m, seen_5m, eligible_15m, skipped_15m_arb, eligible_1h): (
            Vec<Market>,
            usize,
            Vec<Market>,
            Vec<(Market, u64)>,
            Vec<Market>,
        ) = {
            let g = control.lock().unwrap();
            let mut seen = 0usize;
            let mut e5 = Vec::new();
            if in_5m_window {
                for m in poly_5m.iter() {
                    if g.ledger.seen_bond(&bonding::bond_key(m)) {
                        seen += 1;
                    } else if (5..=effective_window_secs)
                        .contains(&m.window_end.saturating_sub(at_bond))
                    {
                        e5.push(m.clone());
                    }
                }
            }
            let mut e15 = Vec::new();
            let mut skipped_arb = Vec::new();
            if in_15m_window {
                for m in kalshi
                    .iter()
                    .chain(poly.iter())
                    .chain(poly_15m_extra.iter())
                {
                    if m.window_end.saturating_sub(m.window_start) != bonding::WINDOW_SECS_15M {
                        continue;
                    }
                    let left = m.window_end.saturating_sub(at_bond);
                    if !(5..=effective_window_secs).contains(&left) {
                        continue;
                    }
                    if g.ledger.seen_bond(&bonding::bond_key(m)) {
                        continue;
                    }
                    if g.ledger
                        .has_open_arb_for_window(m.asset.name(), m.window_start)
                    {
                        skipped_arb.push((m.clone(), left));
                    } else {
                        e15.push(m.clone());
                    }
                }
            }
            let mut e1h = Vec::new();
            if in_1h_window {
                for m in poly_1h.iter() {
                    if m.window_end.saturating_sub(m.window_start) != bonding::WINDOW_SECS_1H {
                        continue;
                    }
                    let left = m.window_end.saturating_sub(at_bond);
                    if !(5..=effective_window_secs).contains(&left) {
                        continue;
                    }
                    if g.ledger.seen_bond(&bonding::bond_key(m)) {
                        continue;
                    }
                    e1h.push(m.clone());
                }
            }
            (e5, seen, e15, skipped_arb, e1h)
        };
        record_observed_markets_batch(
            poly_5m
                .iter()
                .chain(kalshi.iter())
                .chain(poly.iter())
                .chain(poly_15m_extra.iter())
                .chain(poly_1h.iter())
                .filter(|m| {
                    bonding::supported_window_secs(m.window_end.saturating_sub(m.window_start))
                }),
        );
        for (m, left) in skipped_15m_arb {
            records.push(json!({
                "timeframe": "15m",
                "asset": m.asset.name(),
                "poly": m.id,
                "status": "ACTIVE_ARB_TRADE",
                "seconds_remaining": left,
            }));
        }
        if in_5m_window && eligible_5m.is_empty() {
            let status = if !poly_5m.is_empty() && seen_5m == poly_5m.len() {
                "ALL_5M_ALREADY_TRADED"
            } else {
                "NO_ELIGIBLE_5M_MARKETS"
            };
            records.push(json!({"timeframe":"5m","status":status,"catalog_count":poly_5m.len(),"seen_count":seen_5m,"seconds_remaining":secs_left_5m}));
        }
        if eligible_5m.is_empty() && eligible_15m.is_empty() && eligible_1h.is_empty() {
            return;
        }
        let mut requested: Vec<_> = eligible_5m
            .into_iter()
            .chain(eligible_15m)
            .chain(eligible_1h)
            .collect();
        let mut prior =
            std::collections::HashMap::<String, (bool, u64, u64, u8, Option<i64>)>::new();
        let mut anchor = Instant::now();
        for stage in 0..=3u32 {
            if requested.is_empty() {
                break;
            }
            if stage == 3 {
                tokio::time::sleep(execution::delay()).await
            } else if stage > 0 {
                tokio::time::sleep_until(tokio::time::Instant::from_std(
                    anchor + Duration::from_millis(500 * u64::from(stage)),
                ))
                .await;
            }
            let mut next = vec![];
            let mut bond_books = tokio::task::JoinSet::new();
            for m in requested {
                let api = api.clone();
                bond_books.spawn(async move {
                    // Use WS for stages 0-2 candidate detection, fresh REST for stage 3 fills.
                    let b = if stage == 3 {
                        api.book_rest(&m).await
                    } else {
                        api.book(&m).await
                    };
                    (m, b)
                });
            }
            let mut fetched_bonds: Vec<(Market, Book)> = Vec::new();
            // Always fetch spot prices during bond scans so spot_usd and spot_move_bps are logged for backtesting.
            let spots = api.spot_prices().await;
            while let Some(res) = bond_books.join_next().await {
                match res {
                    Ok((m, Ok(b))) => fetched_bonds.push((m, b)),
                    Ok((m, Err(e))) => {
                        let tf = match m.window_end.saturating_sub(m.window_start) {
                            bonding::WINDOW_SECS_1H => "1h",
                            bonding::WINDOW_SECS_15M => "15m",
                            _ => "5m",
                        };
                        let mut rec = json!({
                            "stage": stage,
                            "timeframe": tf,
                            "asset": m.asset.name(),
                            "poly": m.id,
                            "status": "BOOK_REJECTED",
                            "error": format!("{e:#}"),
                            "seconds_remaining": m.window_end.saturating_sub(now()),
                        });
                        if stage == 3 {
                            if let Some(&(p_side, p_qty, p_cap, _, _)) = prior.get(&m.id) {
                                rec["fixed_limit_fill"] = json!({
                                    "side": if p_side { "YES" } else { "NO" },
                                    "submitted_qty": p_qty,
                                    "limit_price_micro": p_cap,
                                    "status": "UNRESOLVED",
                                    "reason": "BOOK_REJECTED",
                                });
                            }
                        }
                        records.push(rec);
                    }
                    Err(e) => records.push(
                        json!({"stage": stage, "status": "TASK_ERROR", "error": e.to_string()}),
                    ),
                }
            }
            if stage == 0 {
                anchor = Instant::now();
            }
            let mut guard = control.lock().unwrap();
            if guard.revision != revision {
                return;
            }
            {
                let bond_policy = guard.ledger.bond_policy();
                for (market, book) in &fetched_bonds {
                    let at = now();
                    let dur = market.window_end.saturating_sub(market.window_start);
                    let is_15m = dur == bonding::WINDOW_SECS_15M;
                    let tf = match dur {
                        bonding::WINDOW_SECS_1H => "1h",
                        bonding::WINDOW_SECS_15M => "15m",
                        _ => "5m",
                    };
                    let venue_name = if market.venue == Venue::Kalshi {
                        "Kalshi"
                    } else {
                        "Polymarket US"
                    };
                    if !arb_fresh_book(book, market.venue)
                        || !market.active_at(at)
                        || (stage == 1 || stage == 2)
                            && anchor.elapsed() >= Duration::from_secs(u64::from(stage) + 1)
                    {
                        let mut rec = json!({"venue":venue_name,"timeframe":tf,"asset":market.asset.name(),"poly":market.id,"stage":stage,"status":"STALE_OR_LATE"});
                        if stage == 3 {
                            if let Some(&(p_side, p_qty, p_cap, _, _)) = prior.get(&market.id) {
                                rec["fixed_limit_fill"] = json!({
                                    "side": if p_side { "YES" } else { "NO" },
                                    "submitted_qty": p_qty,
                                    "limit_price_micro": p_cap,
                                    "status": "UNRESOLVED",
                                    "reason": "STALE_OR_LATE",
                                });
                            }
                        }
                        records.push(rec);
                        continue;
                    }
                    let raw_book = book;
                    let adjusted = execution::stressed(book);

                    let book = &adjusted;
                    let key = bonding::bond_key(market);
                    if guard.ledger.seen_bond(&key) {
                        continue;
                    }
                    if is_15m
                        && guard
                            .ledger
                            .has_open_arb_for_window(market.asset.name(), market.window_start)
                    {
                        records.push(json!({
                            "venue": venue_name,
                            "timeframe": tf,
                            "asset": market.asset.name(),
                            "poly": market.id,
                            "status": "ACTIVE_ARB_TRADE",
                            "seconds_remaining": market.window_end.saturating_sub(at),
                        }));
                        continue;
                    }
                    let (kalshi_cash, poly_cash) = guard.ledger.cash_by_venue();
                    let (k_locked, p_locked) = guard.ledger.bonds_locked_by_venue();
                    let (venue_cash, bonds_locked) = if market.venue == Venue::Kalshi {
                        (kalshi_cash, k_locked)
                    } else {
                        (poly_cash, p_locked)
                    };
                    let risk_cap = risk::budget(guard.ledger.equity(), market.asset);
                    let available_budget = bond_policy
                        .available_budget(venue_cash, bonds_locked)
                        .min(risk_cap);
                    let spot = spots
                        .get(&market.asset)
                        .filter(|(_, stamp, received)| {
                            bond_spot_source_fresh(market.asset, stamp)
                                && received.elapsed() <= bond_spot_fresh_duration(market.asset)
                        })
                        .map(|x| x.0);
                    let target_usd = market
                        .target
                        .map(|t| t as f64 / markets::TARGET_SCALE as f64);
                    let move_bps = bonding::spot_move_bps(market, spot);
                    let yes_ask = raw_book.yes.first().map(|l| l.price);
                    let no_ask = raw_book.no.first().map(|l| l.price);
                    let yes_top_qty = raw_book.yes.first().map(|l| l.qty);
                    let no_top_qty = raw_book.no.first().map(|l| l.qty);
                    let top_levels = |lv: &[markets::Level]| -> Vec<[u64; 2]> {
                        lv.iter().take(5).map(|l| [l.price, l.qty]).collect()
                    };
                    let secs_left = market.window_end.saturating_sub(at);
                    let tier_spec = bond_policy.tier_for_secs_left(secs_left, market.asset);
                    let mut entry = json!({
                        "stage":stage,"spot_timestamp":spots.get(&market.asset).map(|x|&x.1),
                        "venue": venue_name,
                        "timeframe": tf,
                        "asset": market.asset.name(),
                        "poly": market.id,
                        "seconds_remaining": secs_left,
                        "tier": tier_spec.map(|t| t.tier),
                        "early_tier_enabled": bond_policy.early_tier_enabled,
                        "yes_ask_micro": yes_ask,
                        "no_ask_micro": no_ask,
                        "yes_top_qty": yes_top_qty,
                        "no_top_qty": no_top_qty,
                        "yes_book": top_levels(&raw_book.yes),
                        "no_book": top_levels(&raw_book.no),
                        "yes_levels": raw_book.yes.len(),
                        "no_levels": raw_book.no.len(),
                        "latency_ms": book.elapsed,
                        "server_time": book.server_time,
                        "target_usd": target_usd,
                        "spot_usd": spot,
                        "spot_move_bps": move_bps,
                        "poly_cash_micro": poly_cash,
                        "venue_cash_micro": venue_cash,
                        "bonds_locked_micro": bonds_locked,
                        "available_budget_micro": available_budget,
                        "policy_min_price_micro": tier_spec.map(|t| t.min_price).unwrap_or(bond_policy.min_price),
                        "policy_max_price_micro": tier_spec.map(|t| t.max_price).unwrap_or(bond_policy.max_price),
                        "policy_min_move_bps": tier_spec.map(|t| t.min_move_bps).unwrap_or(bond_policy.min_move_bps),
                    });
                    if stage == 3 {
                        // Execute the submitted stage-2 IOC limit order directly on the post-delay
                        // book without hindsight cancellation if spot reversed or price dropped.
                        let Some(&(p_side, p_qty, p_cap, p_tier, p_move)) = prior.get(&market.id)
                        else {
                            continue;
                        };
                        let stressed_levels = execution::side(&adjusted, p_side);
                        let stressed_ref =
                            stressed_levels.first().map(|l| l.price).unwrap_or(p_cap);
                        let fill = execution::sweep(
                            stressed_levels,
                            market.venue,
                            1000,
                            p_qty,
                            p_cap,
                            available_budget,
                            stressed_ref,
                        );
                        let raw_levels = execution::side(raw_book, p_side);
                        let raw_ref = raw_levels.first().map(|l| l.price).unwrap_or(p_cap);
                        let raw_fill = execution::sweep(
                            raw_levels,
                            market.venue,
                            1000,
                            p_qty,
                            p_cap,
                            available_budget,
                            raw_ref,
                        );
                        let est_net = |f: execution::Leg| -> i128 {
                            i128::from(f.qty) * i128::from(markets::ONE)
                                - i128::from(f.cost + f.fee)
                        };
                        let fill_status = if fill.qty == p_qty {
                            "FULL_FILL"
                        } else if fill.qty > 0 {
                            "PARTIAL_FILL"
                        } else {
                            "NO_FILL"
                        };
                        entry["fixed_limit_fill"] = json!({
                            "side": if p_side { "YES" } else { "NO" },
                            "submitted_qty": p_qty,
                            "limit_price_micro": p_cap,
                            "status": fill_status,
                            "filled_qty": fill.qty,
                            "cost_micro": fill.cost,
                            "fee_micro": fill.fee,
                            "est_net_micro": est_net(fill),
                            "raw_filled_qty": raw_fill.qty,
                            "raw_cost_micro": raw_fill.cost,
                            "raw_fee_micro": raw_fill.fee,
                            "raw_est_net_micro": est_net(raw_fill),
                            "filled": fill.qty > 0,
                            "full_fill": fill.qty == p_qty,
                        });
                        entry["side"] = json!(if p_side { "YES" } else { "NO" });
                        entry["tier"] = json!(p_tier);
                        entry["qty"] = json!(fill.qty);
                        entry["slip_per_contract_micro"] = json!(execution::slip());
                        entry["delay_ms"] = json!(execution::delay().as_millis());
                        if fill.qty == 0 {
                            entry["status"] = json!("NO_FILL");
                        } else {
                            let dur = market.window_end.saturating_sub(market.window_start);
                            let bond = bonding::Bond {
                                key: key.clone(),
                                venue: market.venue,
                                asset: market.asset.name().into(),
                                market_id: market.id.clone(),
                                side_yes: p_side,
                                opened: at,
                                secs_left,
                                window_start: market.window_start,
                                matures: market
                                    .window_start
                                    .saturating_add(dur + bonding::SETTLEMENT_DELAY),
                                qty: fill.qty,
                                cost: fill.cost,
                                fee: fill.fee,
                                spot_move_bps: move_bps.or(p_move),
                                tier: p_tier,
                            };
                            entry["slippage_micro"] = json!(
                                i128::from(bond.cost)
                                    - i128::from(bond.qty)
                                        * i128::from(
                                            if bond.side_yes { yes_ask } else { no_ask }
                                                .unwrap_or(0)
                                        )
                            );
                            entry["cost_micro"] = json!(bond.cost);
                            entry["fee_micro"] = json!(bond.fee);
                            entry["est_net_micro"] = json!(bond.est_net());
                            if let Err(e) = guard.ledger.open_bond(bond.clone()) {
                                let msg = format!("{e:#}");
                                console::warning(&format!("Bond open failed: {msg}"));
                                entry["status"] = json!("OPEN_FAILED");
                                entry["error"] = json!(msg);
                            } else {
                                entry["status"] = json!("OPENED");
                                console::bond_open(&bond);
                            }
                        }
                        records.push(entry);
                        continue;
                    }
                    if spot.is_none() {
                        records.push(
                            json!({"venue":venue_name,"timeframe":tf,"poly":market.id,"asset":market.asset.name(),"stage":stage,"status":"MISSING_OR_STALE_SPOT"}),
                        );
                        continue;
                    }
                    let sigma_1m = api.sigma_1m_bps(market.asset);
                    if let Some(s) = sigma_1m {
                        entry["sigma_1m_bps"] = json!((s * 100.0).round() / 100.0);
                    }
                    let mut eval_policy = bond_policy;
                    eval_policy.enabled = true;
                    match bonding::evaluate_capped(
                        market,
                        book,
                        venue_cash,
                        bonds_locked,
                        eval_policy,
                        at,
                        spot,
                        sigma_1m,
                        risk_cap,
                    ) {
                        Ok(bond) => {
                            let side = if bond.side_yes { "YES" } else { "NO" };
                            let tier = bond.tier;
                            let qty = bond.qty;
                            entry["side"] = json!(side);
                            entry["tier"] = json!(tier);
                            entry["qty"] = json!(qty);
                            entry["slippage_micro"] = json!(
                                i128::from(bond.cost)
                                    - i128::from(qty)
                                        * i128::from(
                                            if bond.side_yes { yes_ask } else { no_ask }
                                                .unwrap_or(0)
                                        )
                            );
                            entry["slip_per_contract_micro"] = json!(execution::slip());
                            entry["delay_ms"] = json!(execution::delay().as_millis());
                            entry["cost_micro"] = json!(bond.cost);
                            entry["fee_micro"] = json!(bond.fee);
                            entry["est_net_micro"] = json!(bond.est_net());
                            let rules = market.rules.to_ascii_lowercase();
                            let averaged = rules.contains("average")
                                && (rules.contains("60 ") || rules.contains("sixty "))
                                && rules.contains("minute");
                            let proxy = spot.and_then(|s| {
                                api.projected(market.asset, market.window_end, at, s)
                            });
                            let score = proxy.zip(target_usd).zip(sigma_1m).and_then(
                                |((p, target), sigma)| {
                                    risk::score(p, target, bond.side_yes, sigma, secs_left)
                                },
                            );
                            let limit = execution::limit(execution::side(book, bond.side_yes), qty)
                                .unwrap_or(0);
                            let worst = markets::single_leg_capped(
                                &[markets::Level { price: limit, qty }],
                                qty,
                                market.venue,
                                1000,
                                limit,
                            )
                            .map(|(c, f)| c + f);
                            entry["risk_v1"] = json!({"at":at,"end":market.window_end,"proxy":proxy,"average_rule_hint":averaged,"score":score,"worst_micro":worst,"cap_micro":risk_cap});
                            if market.asset == markets::Asset::Hype {
                                entry["status"] = json!("HYPE_SHADOW_ONLY");
                            } else if !averaged {
                                entry["status"] = json!("UNKNOWN_AVERAGING_RULE");
                            } else if proxy.is_none() {
                                entry["status"] = json!("PROXY_GAP");
                            } else if !score.zip(worst).is_some_and(|(s, c)| {
                                c <= available_budget && risk::clears(s, c, qty)
                            }) {
                                entry["status"] = json!("STRESS_EDGE_TOO_LOW");
                            } else if guard.ledger.needs_rebalance() {
                                entry["status"] = json!("REBALANCE_PAUSED");
                            } else if !bond_policy.enabled {
                                entry["status"] = json!("BOND_PAUSED");
                            } else if prior
                                .get(&market.id)
                                .is_some_and(|&(side, _, _, _, _)| side != bond.side_yes)
                            {
                                entry["status"] = json!("SIDE_SIZE_OR_LIMIT_CHANGED");
                            } else {
                                let cap = limit;
                                prior.insert(
                                    market.id.clone(),
                                    (bond.side_yes, bond.qty, cap, bond.tier, bond.spot_move_bps),
                                );
                                next.push(market.clone());
                                entry["status"] =
                                    json!(["DISCOVERED", "VERIFIED", "SUBMITTED"][stage as usize]);
                            }
                        }
                        Err(reason) => {
                            entry["status"] = if guard.ledger.needs_rebalance() {
                                json!("REBALANCE_PAUSED")
                            } else if bond_policy.enabled {
                                json!(reason)
                            } else {
                                json!("BOND_PAUSED")
                            };
                        }
                    }
                    records.push(entry);
                }
            }
            requested = next;
        }
    }
    fn record_spot_impulse(
        history: &mut std::collections::VecDeque<(f64, Instant)>,
        price: f64,
        received: Instant,
    ) -> Option<i64> {
        const SPOT_IMPULSE_WINDOW: Duration = Duration::from_secs(10);
        while history
            .front()
            .is_some_and(|&(_, at)| received.saturating_duration_since(at) > SPOT_IMPULSE_WINDOW)
        {
            history.pop_front();
        }
        if history.back().is_some_and(|(_, at)| received <= *at) {
            return None;
        }
        let impulse = history.front().and_then(|&(prev_price, _)| {
            (prev_price > 0.0)
                .then(|| ((price - prev_price) / prev_price * 10_000.0).round() as i64)
        });
        history.push_back((price, received));
        while history.len() > 16 {
            history.pop_front();
        }
        impulse
    }
    async fn scan_leading(
        pairs: &[Match],
        last_spots: &mut std::collections::HashMap<
            markets::Asset,
            std::collections::VecDeque<(f64, Instant)>,
        >,
        api: &Api,
        control: &controls::Shared,
        revision: u64,
        records: &mut Vec<Value>,
    ) {
        let policy = leading::LeadPolicy::default();
        if !policy.enabled || pairs.is_empty() {
            return;
        }
        let at = now();
        let (lead_enabled, rebalancing, cash, equity, candidates) = {
            let Ok(g) = controls::lock_revision(control, revision) else {
                return;
            };
            let lead_on = g.ledger.lead_enabled();
            let rebal = g.ledger.needs_rebalance();
            let cash = g.ledger.cash_by_venue();
            let pairs: Vec<Match> = pairs
                .iter()
                .filter(|pair| {
                    let left = pair.kalshi.window_end.saturating_sub(at);
                    pair.reviewed
                        && pair.kalshi.active_at(at)
                        && pair.poly.active_at(at)
                        && left >= policy.min_secs_left
                        && left <= policy.max_secs_left
                        && !g.ledger.has_open_arb_for_window(
                            pair.kalshi.asset.name(),
                            pair.kalshi.window_start,
                        )
                        && !g
                            .ledger
                            .bond_conflict(pair.kalshi.asset.name(), pair.kalshi.window_start)
                        && g.ledger.can_enter_lead_window(
                            pair.kalshi.asset.name(),
                            pair.kalshi.window_start,
                            at,
                        )
                })
                .cloned()
                .collect();
            (lead_on, rebal, cash, g.ledger.equity(), pairs)
        };
        if candidates.is_empty() {
            return;
        }
        let spots = api.spot_prices().await;
        let mut impulses = std::collections::HashMap::<markets::Asset, i64>::new();
        for (&asset, &(price, ref stamp, received)) in &spots {
            if bond_spot_source_fresh(asset, stamp)
                && received.elapsed() <= bond_spot_fresh_duration(asset)
            {
                let history = last_spots.entry(asset).or_default();
                if let Some(bps) = Self::record_spot_impulse(history, price, received) {
                    impulses.insert(asset, bps);
                }
            }
        }
        let mut book_tasks = tokio::task::JoinSet::new();
        for pair in &candidates {
            for m in [&pair.kalshi, &pair.poly] {
                let api = api.clone();
                let m = m.clone();
                book_tasks.spawn(async move {
                    let b = api.book(&m).await;
                    (m, b)
                });
            }
        }
        let mut fetched = Vec::new();
        while let Some(res) = book_tasks.join_next().await {
            if let Ok((m, Ok(b))) = res {
                fetched.push((m, b));
            }
        }
        let mut signals = Vec::new();
        for pair in &candidates {
            let kb = fetched
                .iter()
                .find(|(m, _)| m.venue == Venue::Kalshi && m.id == pair.kalshi.id)
                .map(|(_, b)| b)
                .filter(|b| fresh_book(b, Venue::Kalshi));
            let pb = fetched
                .iter()
                .find(|(m, _)| m.venue == Venue::Poly && m.id == pair.poly.id)
                .map(|(_, b)| b)
                .filter(|b| fresh_book(b, Venue::Poly));
            let (Some(kb), Some(pb)) = (kb, pb) else {
                continue;
            };
            if !leading_timing(kb, pb) {
                continue;
            }
            let ks = execution::stressed(kb);
            let ps = execution::stressed(pb);
            let impulse = impulses.get(&pair.kalshi.asset).copied().filter(|_| {
                spots
                    .get(&pair.kalshi.asset)
                    .is_some_and(|(_, stamp, received)| {
                        source_fresh_within(stamp, 3000)
                            && received.elapsed() <= Duration::from_secs(3)
                    })
            });
            let mut asset_policy = policy.for_asset(pair.kalshi.asset);
            asset_policy.max_trade_usd = asset_policy
                .max_trade_usd
                .min(risk::budget(equity, pair.kalshi.asset));
            let eval_now = now();
            if impulse.is_some_and(|b| b.unsigned_abs() >= 6) {
                for threshold in [6, 8, 10, 12] {
                    let trial = leading::LeadPolicy {
                        min_spot_impulse_bps: threshold,
                        ..asset_policy
                    };
                    if let Ok(s) = leading::evaluate_pair(
                        &pair.kalshi,
                        &pair.poly,
                        pair.aligned,
                        pair.kmult,
                        &ks,
                        &ps,
                        cash,
                        trial,
                        eval_now,
                        impulse,
                    ) {
                        records.push(json!({"status":"IMPULSE_SHADOW","threshold_bps":threshold,"at":eval_now,"asset":pair.kalshi.asset.name(),"market_id":s.lag_market.id,"venue":s.lag_market.venue.name(),"side":if s.side_yes{"YES"}else{"NO"},"qty":s.qty,"cost_micro":s.est_cost,"fee_micro":s.est_fee,"spot_impulse_bps":impulse,"end":s.lag_market.window_end}));
                    }
                }
            }
            match leading::evaluate_pair(
                &pair.kalshi,
                &pair.poly,
                pair.aligned,
                pair.kmult,
                &ks,
                &ps,
                cash,
                asset_policy,
                eval_now,
                impulse,
            ) {
                Ok(sig) => {
                    if pair.kalshi.asset == markets::Asset::Hype {
                        records.push(json!({"status":"HYPE_SHADOW_ONLY","asset":"HYPE","market_id":sig.lag_market.id}));
                        continue;
                    }
                    if rebalancing || !lead_enabled || !auto_paper_enabled() {
                        let vname = if sig.lag_market.venue == Venue::Kalshi {
                            "Kalshi"
                        } else {
                            "Polymarket"
                        };
                        records.push(json!({
                            "asset": pair.kalshi.asset.name(),
                            "key": sig.key,
                            "venue": vname,
                            "market_id": sig.lag_market.id,
                            "side": if sig.side_yes { "YES" } else { "NO" },
                            "lead_source": sig.lead_source,
                            "lead_gap_micro": sig.lead_gap_micro,
                            "lag_ask_micro": sig.reference_price,
                            "spot_impulse_bps": sig.spot_move_bps,
                            "secs_left": sig.lag_market.window_end.saturating_sub(eval_now),
                            "status": if rebalancing { "REBALANCE_PAUSED" } else { "LEAD_PAUSED" },
                        }));
                    } else {
                        signals.push(sig);
                    }
                }
                Err(reason) => {
                    if reason == "NO_LEAD_SIGNAL" {
                        if let Some(d) = leading::diagnose_pair(
                            &pair.kalshi,
                            &pair.poly,
                            pair.aligned,
                            pair.kmult,
                            &ks,
                            &ps,
                            cash,
                            asset_policy,
                            eval_now,
                            impulse,
                        ) {
                            let vname = if d.lag_venue == Venue::Kalshi {
                                "Kalshi"
                            } else {
                                "Polymarket"
                            };
                            records.push(json!({
                                "asset": pair.kalshi.asset.name(),
                                "venue": vname,
                                "market_id": d.lag_market_id,
                                "side": if d.side_yes { "YES" } else { "NO" },
                                "lead_gap_micro": d.gap_micro,
                                "lag_ask_micro": d.lag_ask_micro,
                                "lead_ask_micro": d.lead_ask_micro,
                                "spot_impulse_bps": d.spot_impulse_bps,
                                "secs_left": d.secs_left,
                                "status": d.reason,
                            }));
                        }
                    } else {
                        records.push(json!({
                            "asset": pair.kalshi.asset.name(),
                            "status": reason,
                            "spot_impulse_bps": impulse,
                        }));
                    }
                }
            }
        }
        if signals.is_empty() {
            return;
        }
        // Fast 500ms confirmation + simulated IOC latency delay (~750ms total).
        tokio::time::sleep(leading::CONFIRM_DELAY + execution::delay()).await;
        let mut fill_tasks = tokio::task::JoinSet::new();
        for sig in signals {
            let api = api.clone();
            fill_tasks.spawn(async move {
                // Bypass WS cache and fetch a fresh live REST book for Lead/Lag entry fill.
                let b = api.book_rest(&sig.lag_market).await;
                (sig, b)
            });
        }
        while let Some(res) = fill_tasks.join_next().await {
            let Ok((sig, book_res)) = res else {
                continue;
            };
            let vname = if sig.lag_market.venue == Venue::Kalshi {
                "Kalshi"
            } else {
                "Polymarket"
            };
            let side = if sig.side_yes { "YES" } else { "NO" };
            let secs_left_now = sig.lag_market.window_end.saturating_sub(now());
            let Ok(raw_book) = book_res else {
                records.push(json!({
                    "key": sig.key,
                    "asset": sig.lag_market.asset.name(),
                    "venue": vname,
                    "market_id": sig.lag_market.id,
                    "side": side,
                    "lead_source": sig.lead_source,
                    "lead_gap_micro": sig.lead_gap_micro,
                    "lag_ask_micro": sig.reference_price,
                    "spot_impulse_bps": sig.spot_move_bps,
                    "secs_left": secs_left_now,
                    "status": "FILL_BOOK_ERROR",
                }));
                continue;
            };
            if !arb_fresh_book(&raw_book, sig.lag_market.venue) {
                records.push(json!({
                    "key": sig.key,
                    "asset": sig.lag_market.asset.name(),
                    "venue": vname,
                    "market_id": sig.lag_market.id,
                    "side": side,
                    "lead_source": sig.lead_source,
                    "lead_gap_micro": sig.lead_gap_micro,
                    "lag_ask_micro": sig.reference_price,
                    "spot_impulse_bps": sig.spot_move_bps,
                    "secs_left": secs_left_now,
                    "status": "STALE_FILL_BOOK",
                }));
                continue;
            }
            let stressed = execution::stressed(&raw_book);
            let levels = execution::side(&stressed, sig.side_yes);
            let Ok(mut guard) = controls::lock_revision(control, revision) else {
                continue;
            };
            if guard.ledger.needs_rebalance()
                || !guard.ledger.lead_enabled()
                || guard
                    .ledger
                    .bond_conflict(sig.lag_market.asset.name(), sig.lag_market.window_start)
            {
                continue;
            }
            let Some(lead_key) = guard.ledger.next_lead_key(
                sig.lag_market.venue,
                sig.lag_market.asset.name(),
                sig.lag_market.window_start,
                now(),
            ) else {
                continue;
            };
            let (k_cash, p_cash) = guard.ledger.cash_by_venue();
            let venue_cash = if sig.lag_market.venue == Venue::Kalshi {
                k_cash
            } else {
                p_cash
            };
            let budget = policy
                .for_asset(sig.lag_market.asset)
                .trade_budget(venue_cash)
                .min(risk::budget(guard.ledger.equity(), sig.lag_market.asset));
            let fill = execution::sweep(
                levels,
                sig.lag_market.venue,
                sig.kmult,
                sig.qty,
                sig.limit_price,
                budget,
                sig.reference_price,
            );
            if fill.qty == 0 {
                records.push(json!({
                    "key": sig.key,
                    "asset": sig.lag_market.asset.name(),
                    "venue": vname,
                    "market_id": sig.lag_market.id,
                    "side": side,
                    "lead_source": sig.lead_source,
                    "lead_gap_micro": sig.lead_gap_micro,
                    "lag_ask_micro": sig.reference_price,
                    "spot_impulse_bps": sig.spot_move_bps,
                    "secs_left": secs_left_now,
                    "status": "NO_EXECUTABLE_DEPTH",
                }));
                continue;
            }
            // Record the fill rather than aborting on post-delay price drops: a real IOC
            // order already in flight would have filled. Flag falling_knife for analysis.
            let drop_per_contract_micro = fill.slip / fill.qty.max(1) as i64;
            let falling_knife =
                fill.slip < -(leading::MAX_DROP_PER_CONTRACT_MICRO * fill.qty as i64);
            let opened = now();
            let secs_left = sig.lag_market.window_end.saturating_sub(opened);
            let trade = leading::LeadTrade {
                key: lead_key,
                venue: sig.lag_market.venue,
                lead_source: sig.lead_source.clone(),
                asset: sig.lag_market.asset.name().into(),
                market_id: sig.lag_market.id.clone(),
                side_yes: sig.side_yes,
                kmult: sig.kmult,
                opened,
                secs_left,
                window_start: sig.lag_market.window_start,
                matures: sig.lag_market.window_start
                    + leading::WINDOW_SECS_15M
                    + leading::SETTLEMENT_DELAY,
                qty: fill.qty,
                cost: fill.cost,
                fee: fill.fee,
                lead_gap_micro: sig.lead_gap_micro,
                spot_move_bps: sig.spot_move_bps,
                slip: fill.slip,
            };
            match guard.ledger.open_lead(trade.clone()) {
                Ok(()) => {
                    console::lead_open(&trade);
                    records.push(json!({
                        "key": trade.key,
                        "asset": trade.asset,
                        "venue": vname,
                        "market_id": trade.market_id,
                        "side": side,
                        "lead_source": trade.lead_source,
                        "lead_gap_micro": trade.lead_gap_micro,
                        "lag_ask_micro": sig.reference_price,
                        "spot_impulse_bps": trade.spot_move_bps,
                        "secs_left": trade.secs_left,
                        "qty": trade.qty,
                        "cost_micro": trade.cost,
                        "fee_micro": trade.fee,
                        "signal_cost_micro": sig.est_cost,
                        "signal_fee_micro": sig.est_fee,
                        "slippage_micro": trade.slip,
                        "drop_per_contract_micro": drop_per_contract_micro,
                        "falling_knife": falling_knife,
                        "delay_ms": (leading::CONFIRM_DELAY + execution::delay()).as_millis(),
                        "status": "OPENED",
                    }));
                }
                Err(e) => {
                    records.push(json!({
                        "key": sig.key,
                        "asset": sig.lag_market.asset.name(),
                        "venue": vname,
                        "market_id": sig.lag_market.id,
                        "side": side,
                        "lead_source": sig.lead_source,
                        "lead_gap_micro": sig.lead_gap_micro,
                        "lag_ask_micro": sig.reference_price,
                        "spot_impulse_bps": sig.spot_move_bps,
                        "secs_left": secs_left,
                        "status": "OPEN_FAILED",
                        "error": format!("{e:#}"),
                    }));
                }
            }
        }
    }
}
fn maybe_execute_rebalance(ledger: &mut paper::Ledger, audit: Option<&mut telemetry::ScanAudit>) {
    if !ledger.rebalance_ready() {
        return;
    }
    match ledger.execute_rebalance(now()) {
        Ok(Some(rec)) => {
            let (from, to) = if rec.from_kalshi {
                ("Kalshi", "Polymarket")
            } else {
                ("Polymarket", "Kalshi")
            };
            let (k_cash, p_cash) = ledger.cash_by_venue();
            println!(
                "[REBALANCE] {from} -> {to} {} USD (fee {} USD via {}) | Kalshi {} / Polymarket {}",
                money(i128::from(rec.amount)),
                money(i128::from(rec.fee)),
                rec.rail.label(),
                money(i128::from(k_cash)),
                money(i128::from(p_cash)),
            );
            let payload = json!({
                "status": "EXECUTED",
                "from": from,
                "to": to,
                "amount_micro": rec.amount,
                "fee_micro": rec.fee,
                "rail": rec.rail.as_str(),
                "kalshi_cash_micro": k_cash,
                "poly_cash_micro": p_cash,
            });
            if let Some(a) = audit {
                a.value["rebalance"] = payload;
            } else if let Err(e) = telemetry::append(&json!({
                "schema": 1,
                "kind": "rebalance",
                "time": rec.time,
                "status": "EXECUTED",
                "from": from,
                "to": to,
                "amount_micro": rec.amount,
                "fee_micro": rec.fee,
                "rail": rec.rail.as_str(),
                "kalshi_cash_micro": k_cash,
                "poly_cash_micro": p_cash,
            })) {
                console::warning(&format!("Rebalance telemetry: {e:#}"));
            }
        }
        Ok(None) => {}
        Err(e) => console::warning(&format!("Auto-rebalance failed: {e:#}")),
    }
}
fn audit_portfolio(ledger: &paper::Ledger, audit: &mut telemetry::ScanAudit) {
    let snap = ledger.snapshot();
    let open: Vec<_> = snap["trades"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["closed"].is_null())
        .collect();
    let all_marked = ledger.open_trades().iter().all(|t| {
        audit.value["marks"].as_array().is_some_and(|a| {
            a.iter()
                .any(|m| m["trade_key"] == t.key && m["status"] == "MARKED")
        })
    }) && open.iter().all(|t| t["current_net"].as_f64().is_some());
    let liquidation = if all_marked {
        snap["balance"].as_f64().map(|v| {
            v + open
                .iter()
                .filter_map(|t| t["current_net"].as_f64())
                .sum::<f64>()
        })
    } else {
        None
    };
    audit.value["portfolio"] = json!({"session_started":snap["history"][0]["time"],"book_usd":snap["balance"],"cash_usd":snap["cash"],"realized_usd":snap["profit"],"open_count":snap["open_count"],"liquidation_usd":liquidation,"all_positions_marked":all_marked});
}
static OBSERVED_CACHE: std::sync::OnceLock<Mutex<HashSet<String>>> = std::sync::OnceLock::new();
fn observed_cache() -> &'static Mutex<HashSet<String>> {
    OBSERVED_CACHE.get_or_init(|| Mutex::new(HashSet::new()))
}
fn record_observed_markets_batch<'a>(markets: impl Iterator<Item = &'a Market>) {
    let mut fresh = Vec::new();
    let Ok(mut cache) = observed_cache().lock() else {
        return;
    };
    if cache.len() > 8192 {
        cache.clear();
    }
    for m in markets {
        if !matches!(m.venue, Venue::Poly | Venue::Kalshi) || !cache.insert(m.id.clone()) {
            continue;
        }
        let tf = match m.window_end.saturating_sub(m.window_start) {
            bonding::WINDOW_SECS_1H => "1h",
            bonding::WINDOW_SECS_15M => "15m",
            _ => "5m",
        };
        fresh.push(research_db::ObservedMarketRow {
            market_id: m.id.clone(),
            venue: m.venue.name().into(),
            asset: m.asset.name().into(),
            timeframe: tf.into(),
            window_start: m.window_start,
            window_end: m.window_end,
            target_usd: m.target.map(|t| t as f64 / markets::TARGET_SCALE as f64),
        });
    }
    drop(cache);
    if !fresh.is_empty() {
        let _ = research_db::record_observed_markets(Path::new(research_db::FILE), &fresh);
    }
}
async fn settle_batch(api: &Api, controls: &controls::Shared, cursor: &mut usize) -> Result<()> {
    let (revision, mut due) = {
        let c = controls.lock().unwrap();
        (c.revision, c.ledger.open_due(now()))
    };
    if !due.is_empty() {
        let n = due.len();
        due.rotate_left(*cursor % n);
        *cursor = (*cursor + 8) % n;
    }
    let mut tasks = tokio::task::JoinSet::new();
    for t in due.into_iter().take(8) {
        let api = api.clone();
        tasks.spawn(async move {
            let (k, p) = tokio::join!(
                api.settlement_diagnostic(Venue::Kalshi, &t.kalshi_id),
                api.settlement_diagnostic(Venue::Poly, &t.poly_id)
            );
            (t, k, p)
        });
    }
    while let Some(task) = tasks.join_next().await {
        let (t, k, p) = task?;
        let outcome = |r: &Result<Option<bool>>| match r {
            Ok(Some(v)) => json!({"status":"FINAL","yes":v}),
            Ok(None) => json!({"status":"PENDING"}),
            Err(e) => json!({"status":"ERROR","error":format!("{e:#}")}),
        };
        if let Err(e) = telemetry::append(
            &json!({"schema":1,"version":env!("CARGO_PKG_VERSION"),"git_commit":telemetry::GIT_COMMIT,"kind":"settlement_check","time":now(),"trade_key":t.key,"kalshi":t.kalshi_id,"poly":t.poly_id,"kalshi_result":outcome(&k),"poly_result":outcome(&p)}),
        ) {
            console::warning(&format!("Settlement telemetry: {e:#}"));
        }
        match (k, p) {
            (Ok(Some(k)), Ok(Some(p))) => {
                let settled = {
                    let mut c = controls.lock().unwrap();
                    if c.revision == revision
                        && c.ledger.open_trades().iter().any(|o| o.key == t.key)
                    {
                        c.ledger.settle_one(&t.key, now(), k, p)?;
                        true
                    } else {
                        false
                    }
                };
                if settled {
                    console::settled(&t, k, p);
                }
            }
            (k, p) => console::warning(&format!(
                "Settlement pending {} / {} | Kalshi: {:?} | Polymarket: {:?}",
                t.kalshi_id, t.poly_id, k, p
            )),
        }
    }
    let (bond_rev, mut due_bonds) = {
        let c = controls.lock().unwrap();
        (c.revision, c.ledger.open_bonds_due(now()))
    };
    static BOND_CURSOR: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = due_bonds.len();
    if n > 8 {
        due_bonds.rotate_left(BOND_CURSOR.fetch_add(8, std::sync::atomic::Ordering::Relaxed) % n);
    }
    let mut bond_tasks = tokio::task::JoinSet::new();
    for b in due_bonds.into_iter().take(8) {
        let api = api.clone();
        bond_tasks.spawn(async move {
            let r = api.settlement_diagnostic(b.venue, &b.market_id).await;
            (b, r)
        });
    }
    while let Some(task) = bond_tasks.join_next().await {
        let (b, r) = task?;
        match r {
            Ok(Some(outcome_yes)) => {
                let settled = {
                    let mut c = controls.lock().unwrap();
                    if c.revision == bond_rev {
                        c.ledger.settle_bond(&b.key, now(), outcome_yes)?
                    } else {
                        None
                    }
                };
                if let Some(s) = settled {
                    console::bond_settled(&s);
                }
            }
            other => console::warning(&format!(
                "Bond settlement pending {} {} {}: {:?}",
                b.venue.name(),
                b.timeframe_label(),
                b.market_id,
                other
            )),
        }
    }
    let (lead_rev, due_leads) = {
        let c = controls.lock().unwrap();
        (c.revision, c.ledger.open_leads_due(now()))
    };
    let mut lead_tasks = tokio::task::JoinSet::new();
    for l in due_leads.into_iter().take(8) {
        let api = api.clone();
        lead_tasks.spawn(async move {
            let r = api.settlement_diagnostic(l.venue, &l.market_id).await;
            (l, r)
        });
    }
    while let Some(task) = lead_tasks.join_next().await {
        let (l, r) = task?;
        match r {
            Ok(Some(outcome_yes)) => {
                let settled = {
                    let mut c = controls.lock().unwrap();
                    if c.revision == lead_rev {
                        c.ledger.settle_lead(&l.key, now(), outcome_yes)?
                    } else {
                        None
                    }
                };
                if let Some(s) = settled {
                    console::lead_closed(&s);
                }
            }
            other => console::warning(&format!(
                "Lead settlement pending {} {}: {:?}",
                l.venue.name(),
                l.market_id,
                other
            )),
        }
    }
    let due_obs = research_db::due_observed_markets(
        Path::new(research_db::FILE),
        now(),
        bonding::SETTLEMENT_DELAY,
        8,
    )
    .unwrap_or_default();
    let mut obs_tasks = tokio::task::JoinSet::new();
    for m in due_obs {
        let api = api.clone();
        obs_tasks.spawn(async move {
            let venue = if m.venue == Venue::Kalshi.name() {
                Venue::Kalshi
            } else {
                Venue::Poly
            };
            let r = api.settlement_diagnostic(venue, &m.market_id).await;
            (m, r)
        });
    }
    while let Some(task) = obs_tasks.join_next().await {
        let (m, r) = task?;
        let checked_at = now();
        match r {
            Ok(Some(outcome_yes)) => {
                let _ = research_db::update_observed_market(
                    Path::new(research_db::FILE),
                    &m.market_id,
                    Some(outcome_yes),
                    checked_at,
                );
                let _ = telemetry::append(&json!({
                    "schema": 1,
                    "version": env!("CARGO_PKG_VERSION"),
                    "git_commit": telemetry::GIT_COMMIT,
                    "kind": "market_outcome",
                    "time": checked_at,
                    "venue": m.venue,
                    "market_id": m.market_id,
                    "asset": m.asset,
                    "timeframe": m.timeframe,
                    "window_start": m.window_start,
                    "window_end": m.window_end,
                    "target_usd": m.target_usd,
                    "outcome_yes": outcome_yes,
                }));
            }
            _ => {
                let _ = research_db::update_observed_market(
                    Path::new(research_db::FILE),
                    &m.market_id,
                    None,
                    checked_at,
                );
            }
        }
    }
    if let Ok(mut c) = controls.lock() {
        maybe_execute_rebalance(&mut c.ledger, None);
    }
    Ok(())
}
fn template_review_diagnostic(pair: &Match, templates: &Value) -> String {
    let kr = normalize_rule_template(&pair.kalshi);
    let pr = normalize_rule_template(&pair.poly);
    let Some(rows) = templates.as_array() else {
        return "approval file is not an array".into();
    };
    let mut notes = vec![];
    for row in rows.iter().filter(|r| {
        r["schema_version"] == 3 && r["asset"].as_str() == Some(pair.kalshi.asset.name())
    }) {
        let diff = |actual: Option<&str>, expected: Option<&str>| match (actual, expected) {
            (Some(a), Some(e)) if a == e => "exact".to_string(),
            (Some(a), Some(e)) => {
                let i = a.chars().zip(e.chars()).take_while(|(x, y)| x == y).count();
                format!(
                    "first difference at character {i}: actual {:?}; stored {:?}",
                    a.chars()
                        .skip(i.saturating_sub(12))
                        .take(70)
                        .collect::<String>(),
                    e.chars()
                        .skip(i.saturating_sub(12))
                        .take(70)
                        .collect::<String>()
                )
            }
            _ => "missing normalized or stored rule".to_string(),
        };
        notes.push(format!(
            "Kalshi {}; Polymarket {}; reviewed flag {:?}, alignment {:?}, fee multiplier {:?}",
            diff(kr.as_deref(), row["kalshi_template"].as_str()),
            diff(pr.as_deref(), row["poly_template"].as_str()),
            row["reviewed_binary_payout"],
            row["poly_long_matches_kalshi_yes"],
            row["kalshi_fee_multiplier_milli"]
        ));
    }
    if notes.is_empty() {
        "no schema-3 template for asset".into()
    } else {
        notes.join(" | ")
    }
}
#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args == ["--help"] {
        println!("prediction-arb [--dashboard | --dashboard-only | --once | --watch | --demo | --diagnose | --diagnose-settlement TICKER SLUG]");
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("--diagnose-settlement") {
        ensure!(
            args.len() == 3,
            "usage: --diagnose-settlement KALSHI_TICKER POLYMARKET_SLUG"
        );
        let api = Api::new()?;
        let (k, p) = tokio::join!(
            api.settlement_diagnostic(Venue::Kalshi, &args[1]),
            api.settlement_diagnostic(Venue::Poly, &args[2])
        );
        println!(
            "Read-only settlement diagnostic | Kalshi {}: {:?} | Polymarket {}: {:?}",
            args[1], k, args[2], p
        );
        if !matches!(k, Ok(Some(_))) || !matches!(p, Ok(Some(_))) {
            println!("Pending/unsupported/unavailable result. No payout assumed; retry after both venues finalize.");
        } else {
            println!("Both venues returned binary outcomes. No journal changed.");
        }
        return Ok(());
    }
    if args == ["--diagnose"] {
        println!("Kalshi REST book does not document an exchange timestamp; local receipt checks are not exchange quote age. Strict timestamp mode: {}",strict_exchange_timestamps());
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
                        if b.liquidity() != markets::Liquidity::Empty {
                            usable += 1;
                        }
                        println!(
                            "{} {} | {}: {}, {}ms, {} YES and {} NO levels, timestamp {:?}",
                            venue.name(),
                            m.id,
                            m.title,
                            b.liquidity().label(),
                            b.elapsed,
                            b.yes.len(),
                            b.no.len(),
                            b.server_time
                        );
                    }
                    Err(e) => println!("{} {} | {}: {e:#}", venue.name(), m.id, m.title),
                }
            }
            println!(
                "{} usable books in diagnostic sample: {}",
                venue.name(),
                usable
            );
        }
        println!(
            "{} discovery candidates, {} reviewed pairs",
            scanner.discovery.len(),
            scanner.pairs.iter().filter(|p| p.reviewed).count()
        );
        for d in scanner.discovery.iter().take(10) {
            println!(
                "Candidate: {} | {} | {}",
                d["kalshi_title"], d["poly_title"], d["status"]
            );
            if matches!(
                d["status"].as_str(),
                Some("TARGET MISMATCH" | "TARGET UNKNOWN")
            ) {
                println!(
                    "  targets: Kalshi={} | Polymarket={}",
                    d["kalshi_target"], d["poly_target"]
                );
            }
        }
        let templates = read_templates();
        println!(
            "Approval templates: {} | {} entries",
            env::current_dir()?
                .join("approved-templates.json")
                .display(),
            templates.as_array().map_or(0, |v| v.len())
        );
        for pair in scanner.pairs.iter().take(8) {
            if !pair.reviewed {
                println!(
                    "Review mismatch ({}): {}",
                    pair.kalshi.asset.name(),
                    template_review_diagnostic(pair, &templates)
                );
            }
            println!(
                "Safe schema-3 templates ({}): Kalshi={:?} Polymarket={:?}",
                pair.kalshi.asset.name(),
                normalize_rule_template(&pair.kalshi),
                normalize_rule_template(&pair.poly)
            );
            let (k, p) = tokio::join!(api.book(&pair.kalshi), api.book(&pair.poly));
            match (k, p) {
                (Ok(k), Ok(p)) => println!(
                    "Pair books: {} / {} | local/request freshness pass={} | manual review={} (Kalshi exchange quote age may be unknown)",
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
    let remote_flag = args.iter().any(|a| a == "--remote");
    let args: Vec<String> = args.into_iter().filter(|a| a != "--remote").collect();
    if remote_flag {
        env::set_var("PRED_REMOTE_ACCESS", "1");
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
    let scan_secs = interval_secs("PRED_SCAN_SECS", 2, 1, 60);
    console::banner(scan_secs, history);
    let ws = ws::WsHub::start();
    if gui {
        dashboard::start(
            live.clone(),
            controls.clone(),
            ws.clone(),
            20_000,
            scan_secs,
        )?;
    }
    if history {
        tokio::signal::ctrl_c().await?;
        return Ok(());
    }
    if let Ok(c) = controls.lock() {
        let _ = telemetry::log_session_start(
            c.revision,
            scan_secs,
            c.ledger.bond_policy(),
            leading::LeadPolicy::default(),
            c.ledger.arb_enabled(),
            c.ledger.lead_enabled(),
            c.ledger.take_profit_policy().bps,
            execution::delay().as_millis() as u64,
            execution::slip(),
        );
    }
    let api = Api::new_with_ws(ws.clone())?;
    let random_open = if once {
        None
    } else {
        Some(random_open::RandomOpenShadow::start(
            api.clone(),
            ws.clone(),
        ))
    };
    let _trend_shadow = if once {
        None
    } else {
        Some(trend_shadow::TrendShadow::start(api.clone(), ws.clone()))
    };
    let _directional_shadow = if once {
        None
    } else {
        Some(directional_shadow::DirectionalShadow::start(
            api.clone(),
            ws,
        ))
    };
    let mut scanner = Scanner::new();
    scanner.base_interval = scan_secs;
    scanner.random_open = random_open.clone();
    let mut revision = 0;
    let mut settlement_cursor = 0usize;
    let settlement_worker = if once {
        None
    } else {
        let api = api.clone();
        let controls = controls.clone();
        Some(tokio::spawn(async move {
            let mut cursor = 0;
            let mut timer = tokio::time::interval(Duration::from_secs(interval_secs(
                "PRED_SETTLEMENT_SECS",
                30,
                15,
                300,
            )));
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                timer.tick().await;
                if let Err(e) = settle_batch(&api, &controls, &mut cursor).await {
                    console::warning(&format!("Settlement batch error: {e:#}"));
                }
            }
        }))
    };
    let mut current_interval = scan_secs;
    let mut ticker = tokio::time::interval(Duration::from_secs(scan_secs));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {s=tokio::signal::ctrl_c()=>{s?;break;},_=ticker.tick()=>{}}
        if once {
            settle_batch(&api, &controls, &mut settlement_cursor).await?;
        }
        let (r, budget, running) = {
            let c = controls.lock().unwrap();
            (c.revision, c.ledger.equity(), c.scanner_running)
        };
        if r != revision {
            revision = r;
            scanner = Scanner::new();
            scanner.base_interval = scan_secs;
            scanner.random_open = random_open.clone();
        }
        if !running && !once {
            set_live(
                &live,
                json!({"status":"Scanner paused","api_usage":api.metrics(),"polling":{"interval_secs":scan_secs,"base_interval_secs":scan_secs,"liquidity_streak":0,"slowed":false}}),
            );
            continue;
        }
        let result = tokio::select! {r=scanner.scan(&api,&controls,revision,budget,&live,once)=>r,s=tokio::signal::ctrl_c()=>{s?;break;}};
        if let Err(e) = result {
            if controls.lock().unwrap().revision == revision {
                set_live(
                    &live,
                    json!({"status":"Scan unavailable","error":e.to_string(),"api_usage":api.metrics(),"polling":{"interval_secs":scanner.polling.interval(scan_secs),"base_interval_secs":scan_secs,"liquidity_streak":scanner.polling.streak,"slowed":scanner.polling.slowed}}),
                );
                console::warning(&format!("{e:#}"));
                if once {
                    return Err(e);
                }
            }
        }
        if once {
            break;
        }
        let desired = scanner.polling.interval(scan_secs);
        if desired != current_interval {
            current_interval = desired;
            let delay = Duration::from_secs(desired);
            ticker = tokio::time::interval_at(tokio::time::Instant::now() + delay, delay);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        }
    }
    if let Some(worker) = settlement_worker {
        worker.abort();
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn catalog_survives_transient_failure_but_never_retains_expired_or_replaced_market() {
        let m = |asset, id: &str, start| Market {
            venue: Venue::Kalshi,
            asset,
            id: id.into(),
            title: String::new(),
            rules: String::new(),
            close: String::new(),
            window_start: start,
            window_end: start + 900,
            target: Some(100),
        };
        let mut active = vec![
            m(markets::Asset::Btc, "old", 900),
            m(markets::Asset::Eth, "expired", 0),
        ];
        let note = update_catalog(&mut active, Err(anyhow::anyhow!("timeout")), 1000);
        assert_eq!(active.len(), 1);
        assert!(note.contains("retained 1"));
        let partial = markets::Catalog {
            incomplete: true,
            summary: "ETH ok; BTC error".into(),
            markets: vec![m(markets::Asset::Eth, "new", 900)],
        };
        update_catalog(&mut active, Ok(partial), 1000);
        assert_eq!(active.len(), 2);
        let complete = markets::Catalog {
            incomplete: false,
            summary: "ok".into(),
            markets: vec![m(markets::Asset::Btc, "replacement", 900)],
        };
        update_catalog(&mut active, Ok(complete), 1000);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, "replacement");
        update_catalog(&mut active, Err(anyhow::anyhow!("timeout")), 1800);
        assert!(active.is_empty());
    }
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
    fn adaptive_polling_requires_three_consecutive_liquidity_scans_and_recovers() {
        let mut p = LiquidityPolling::default();
        p.observe(true, false);
        p.observe(true, false);
        assert_eq!(p.interval(5), 5);
        p.observe(false, false); // transport failure: does not count as liquidity
        p.observe(true, false);
        p.observe(true, false);
        assert_eq!(p.interval(5), 5);
        p.observe(true, false);
        assert_eq!(p.interval(5), 10);
        assert_eq!(p.interval(20), 20);
        p.observe(false, false); // unknown books cannot prove recovery
        assert_eq!(p.interval(5), 10);
        p.observe(false, true);
        assert_eq!(p.interval(5), 5);
        assert_eq!(p.streak, 0);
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
        // Keep just the exact sides of the profitable reverse direction.
        let mut k_one = k.clone();
        k_one.yes.clear();
        let mut p_one = p.clone();
        p_one.no.clear();
        assert_eq!(k_one.liquidity(), markets::Liquidity::OneSided);
        assert_eq!(p_one.liquidity(), markets::Liquidity::OneSided);
        assert!(!route_has_liquidity(&k_one, &p_one, &m, false));
        assert!(route_has_liquidity(&k_one, &p_one, &m, true));
        let partial = cross_directions(&k_one, &p_one, &m, 10 * ONE);
        assert!(partial[0].is_none());
        assert!(partial[1].unwrap().net > 0);
        let funded = paper_directions(&k_one, &p_one, &m, (5 * ONE, 5 * ONE));
        assert!(funded[0].is_none() && funded[1].unwrap().net > 0);
        assert_eq!(
            route_view(partial[0], &k_one, &p_one, &m, false)["status"],
            "INSUFFICIENT_LIQUIDITY"
        );
        p_one.yes.clear();
        assert_eq!(p_one.liquidity(), markets::Liquidity::Empty);
        assert!(best_cross(cross_directions(&k_one, &p_one, &m, 10 * ONE)).is_none());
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
    fn eastern_rollover_normalizes_only_exact_endpoints() {
        let make = |start: &str, body: &str| {
            let start = utc_seconds(start).unwrap();
            Market {
                venue: Venue::Kalshi,
                asset: markets::Asset::Btc,
                id: "K".into(),
                title: "test".into(),
                window_start: start,
                window_end: start + 900,
                target: Some(100),
                close: markets::utc_format(start + 900),
                rules: format!(
                    "{body}\nSeries: KXBTC15M; UTC window: {} to {}; target (USD micro): Some(100)",
                    markets::utc_format(start),
                    markets::utc_format(start + 900)
                ),
            }
        };
        let first = make(
            "2026-12-30T01:30:00Z",
            "60 seconds before 8:45 PM EST on Dec 29, 2026 versus 8:30 PM EST on December 29, 2026",
        );
        let next = make(
            "2026-12-30T01:45:00Z",
            "60 seconds before 9:00 PM EST on Dec 29, 2026 versus 8:45 PM EST on December 29, 2026",
        );
        assert_eq!(
            normalize_rule_template(&first),
            normalize_rule_template(&next)
        );
        let wrong = make(
            "2026-12-30T01:45:00Z",
            "60 seconds before 9:15 PM EST on Dec 29, 2026 versus 8:45 PM EST on December 29, 2026",
        );
        assert_ne!(
            normalize_rule_template(&wrong),
            normalize_rule_template(&next)
        );
        let summer = make(
            "2026-07-01T03:45:00Z",
            "60 seconds before 12:00 AM EDT on July 1, 2026 versus 11:45 PM EDT on June 30, 2026",
        );
        assert_eq!(
            normalize_rule_template(&summer),
            normalize_rule_template(&next)
        );
        let changed = make(
            "2026-12-30T01:45:00Z",
            "30 seconds before 9:00 PM EST on Dec 29, 2026 versus 8:45 PM EST on December 29, 2026",
        );
        assert_ne!(
            normalize_rule_template(&changed),
            normalize_rule_template(&next)
        );
    }
    #[test]
    fn actual_eth_diagnostic_templates_match_shipped_review() {
        let templates: Value =
            serde_json::from_str(include_str!("../approved-templates.json")).unwrap();
        let k = "If the simple average of the sixty seconds of CF Benchmarks' ETHUSDRTI before <END_ET> is at least the simple average of the sixty seconds of CF Benchmarks' ETHUSDRTI before <START_ET>, then the market resolves to Yes.\nNot all cryptocurrency price data is the same. While checking a source like Google or Coinbase may help guide your decision, the price used to determine this market is based on CF Benchmarks' corresponding Real Time Index (RTI). At the last minute before expiration, 60 RTI prices are collected. The official and final value is the average of these prices, rounded to the nearest 2 decimal places.\nSeries: KXETH15M; UTC window: <WINDOW>; target (USD micro): <TARGET>";
        let p = "This market will settle to Up if the Ethereum price at <END_ET> is greater than or equal to the price at <START_ET>. Otherwise, this market will settle to Down. Outcome sourced from CF Benchmarks' Ether-Dollar Real-Time Index (ETHUSD_RTI), available at https://www.cfbenchmarks.com/data/indices/ETHUSD_RTI. The price at the beginning and at the end of the time range is determined the same way: in the last minute before each of those two times, 60 ETHUSD_RTI prices are collected. The official value for that time is the simple average of these prices, rounded to the nearest 2 decimal places. Please note that this market is about the price according to CF Benchmarks' ETHUSD_RTI, not according to other sources or spot markets.\nAsset: ETH; UTC window: <WINDOW>; target (USD micro): <TARGET>; index: ETHUSD_RTI; direction: ASSET_PRICE_DIRECTION_UNSPECIFIED; market type: ASSET_PRICE_MARKET_TYPE_UP_DOWN";
        let start = utc_seconds("2026-12-30T01:30:00Z").unwrap();
        let make = |venue, rule: &str| Market {
            venue,
            asset: markets::Asset::Eth,
            id: "fixture".into(),
            title: "ETH".into(),
            window_start: start,
            window_end: start + 900,
            target: Some(100),
            close: markets::utc_format(start + 900),
            rules: rule
                .replace("<END_ET>", "8:45 PM EST on Dec 29, 2026")
                .replace("<START_ET>", "8:30 PM EST on December 29, 2026")
                .replace("<WINDOW>", "2026-12-30T01:30:00Z to 2026-12-30T01:45:00Z")
                .replace("<TARGET>", "Some(100)"),
        };
        let kalshi = make(Venue::Kalshi, k);
        let poly = make(Venue::Poly, p);
        assert!(approved_by_template(&kalshi, &poly, &templates).is_some());
        let mut changed = poly.clone();
        changed.rules = changed
            .rules
            .replace("60 ETHUSD_RTI prices", "30 ETHUSD_RTI prices");
        assert!(approved_by_template(&kalshi, &changed, &templates).is_none());
    }
    #[test]
    fn shipped_rule_templates_match_rollovers_and_reject_drift() {
        let templates: Value =
            serde_json::from_str(include_str!("../approved-templates.json")).unwrap();
        for row in templates
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["schema_version"] == 3)
        {
            let asset = match row["asset"].as_str().unwrap() {
                "BTC" => markets::Asset::Btc,
                "ETH" => markets::Asset::Eth,
                "SOL" => markets::Asset::Sol,
                "HYPE" => markets::Asset::Hype,
                other => panic!("unexpected template asset: {other}"),
            };
            for start in ["2026-12-30T01:30:00Z", "2026-12-30T01:45:00Z"] {
                let start = utc_seconds(start).unwrap();
                let make = |venue: Venue, key: &str| {
                    let rules = row[key]
                        .as_str()
                        .unwrap()
                        .replace("<START_ET>", &eastern_window_phrases(start).unwrap()[0])
                        .replace("<END_ET>", &eastern_window_phrases(start + 900).unwrap()[0])
                        .replace(
                            "<WINDOW>",
                            &format!(
                                "{} to {}",
                                markets::utc_format(start),
                                markets::utc_format(start + 900)
                            ),
                        )
                        .replace("<TARGET>", "Some(100)");
                    Market {
                        venue,
                        asset,
                        id: "test".into(),
                        title: "test".into(),
                        window_start: start,
                        window_end: start + 900,
                        target: Some(100),
                        close: markets::utc_format(start + 900),
                        rules,
                    }
                };
                let k = make(Venue::Kalshi, "kalshi_template");
                let mut p = make(Venue::Poly, "poly_template");
                assert!(approved_by_template(&k, &p, &templates).is_some());
                p.rules = p.rules.replace("last minute", "last two minutes");
                assert!(approved_by_template(&k, &p, &templates).is_none());
                let mut p = make(Venue::Poly, "poly_template");
                p.target = Some(101);
                assert!(approved_by_template(&k, &p, &templates).is_none());
            }
        }
    }
    #[test]
    fn template_v3_keeps_numeric_settlement_rules_and_rejects_legacy() {
        let create = |venue, start, period| {
            let prefix = if venue == Venue::Kalshi {
                "Series: KXBTC15M"
            } else {
                "Asset: BTC"
            };
            Market{venue,asset:markets::Asset::Btc,window_start:start,window_end:start+900,target:Some(100_000_000),id:"market".into(),title:"event".into(),rules:format!("Uses {period} seconds average and ties YES.\n{prefix}; UTC window: {} to {}; target (USD micro): Some(100000000)",markets::utc_format(start),markets::utc_format(start+900)),close:markets::utc_format(start+900)}
        };
        let k = create(Venue::Kalshi, 0, 60);
        let p = create(Venue::Poly, 0, 60);
        let legacy = json!([{"asset":"BTC","kalshi_template_hash":"old","poly_template_hash":"old","reviewed_binary_payout":true,"review_note":"Legacy template","poly_long_matches_kalshi_yes":true,"kalshi_fee_multiplier_milli":1000}]);
        assert!(approved_by_template(&k, &p, &legacy).is_none());
        let tpl = json!([{"schema_version":3,"asset":"BTC","kalshi_template":normalize_rule_template(&k),"poly_template":normalize_rule_template(&p),"reviewed_binary_payout":true,"review_note":"Manually reviewed template","poly_long_matches_kalshi_yes":true,"kalshi_fee_multiplier_milli":1000}]);
        assert!(approved_by_template(
            &create(Venue::Kalshi, 900, 60),
            &create(Venue::Poly, 900, 60),
            &tpl
        )
        .is_some());
        assert!(approved_by_template(
            &create(Venue::Kalshi, 900, 30),
            &create(Venue::Poly, 900, 60),
            &tpl
        )
        .is_none());
    }
}
