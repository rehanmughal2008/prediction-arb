use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
pub const ONE: u64 = 1_000_000;
pub const TARGET_SCALE: u64 = 100_000_000;
pub const K: &str = "https://external-api-read.kalshi.com/trade-api/v2";
pub const P: &str = "https://gateway.polymarket.us/v1";
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Venue {
    Kalshi,
    Poly,
}
impl Venue {
    pub fn name(self) -> &'static str {
        if self == Self::Kalshi {
            "Kalshi"
        } else {
            "Polymarket US"
        }
    }
    pub fn coefficient(self) -> u64 {
        if self == Self::Kalshi {
            70_000
        } else {
            69_500
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Asset {
    Btc,
    Eth,
    Sol,
    Hype,
    Xrp,
    Doge,
    Zec,
}
impl Asset {
    /// Cross-venue 15m Arb + Kalshi + Leading universe (intentionally excludes XRP/DOGE/ZEC).
    pub const ALL: [Self; 4] = [Self::Btc, Self::Eth, Self::Sol, Self::Hype];
    /// Polymarket US Bonding universe (5m & 15m) with live Coinbase spot feeds.
    pub const BOND_ALL: [Self; 7] = [
        Self::Btc,
        Self::Eth,
        Self::Sol,
        Self::Hype,
        Self::Xrp,
        Self::Doge,
        Self::Zec,
    ];
    /// Bonding-only 15m extras (fetched separately so cross-venue Arb stays strictly on Asset::ALL).
    pub const BOND_15M_EXTRA: [Self; 3] = [Self::Xrp, Self::Doge, Self::Zec];
    /// Polymarket US 1-hour Up/Down Bonding universe.
    pub const BOND_1H: [Self; 5] = [Self::Btc, Self::Eth, Self::Sol, Self::Xrp, Self::Zec];
    pub fn name(self) -> &'static str {
        match self {
            Self::Btc => "BTC",
            Self::Eth => "ETH",
            Self::Sol => "SOL",
            Self::Hype => "HYPE",
            Self::Xrp => "XRP",
            Self::Doge => "DOGE",
            Self::Zec => "ZEC",
        }
    }
    pub fn from_name(s: &str) -> Option<Self> {
        match s.to_ascii_uppercase().as_str() {
            "BTC" => Some(Self::Btc),
            "ETH" => Some(Self::Eth),
            "SOL" => Some(Self::Sol),
            "HYPE" => Some(Self::Hype),
            "XRP" => Some(Self::Xrp),
            "DOGE" => Some(Self::Doge),
            "ZEC" => Some(Self::Zec),
            _ => None,
        }
    }
    pub fn is_core(self) -> bool {
        matches!(self, Self::Btc | Self::Eth)
    }
    fn series(self) -> &'static str {
        match self {
            Self::Btc => "KXBTC15M",
            Self::Eth => "KXETH15M",
            Self::Sol => "KXSOL15M",
            Self::Hype => "KXHYPE15M",
            Self::Xrp => "KXXRP15M",
            Self::Doge => "KXDOGE15M",
            Self::Zec => "KXZEC15M",
        }
    }
    fn poly_query(self) -> &'static str {
        match self {
            Self::Btc => "BTC Up or Down 15 min",
            Self::Eth => "ETH Up or Down 15 min",
            Self::Sol => "SOL Up or Down 15 min",
            Self::Hype => "HYPE Up or Down 15 min",
            Self::Xrp => "XRP Up or Down 15 min",
            Self::Doge => "DOGE Up or Down 15 min",
            Self::Zec => "ZEC Up or Down 15 min",
        }
    }
    fn poly_query_5m(self) -> &'static str {
        match self {
            Self::Btc => "BTC Up or Down 5m",
            Self::Eth => "ETH Up or Down 5m",
            Self::Sol => "SOL Up or Down 5m",
            Self::Hype => "HYPE Up or Down 5m",
            Self::Xrp => "XRP Up or Down 5m",
            Self::Doge => "DOGE Up or Down 5m",
            Self::Zec => "ZEC Up or Down 5m",
        }
    }
    fn poly_query_1h(self) -> &'static str {
        match self {
            Self::Btc => "BTC Up or Down Hourly",
            Self::Eth => "ETH Up or Down Hourly",
            Self::Sol => "SOL Up or Down Hourly",
            Self::Hype => "HYPE Up or Down Hourly",
            Self::Xrp => "XRP Up or Down Hourly",
            Self::Doge => "DOGE Up or Down Hourly",
            Self::Zec => "ZEC Up or Down Hourly",
        }
    }
    fn poly_slug_prefix(self) -> &'static str {
        match self {
            Self::Btc => "cpc-btc-updown",
            Self::Eth => "cpceth-eth-updown",
            Self::Sol => "cpcsol-sol-updown",
            Self::Hype => "cpchype-hype-updown",
            Self::Xrp => "cpcxrp-xrp-updown",
            Self::Doge => "cpcdoge-doge-updown",
            Self::Zec => "cpczec-zec-updown",
        }
    }
    pub(crate) fn poly_slug(self, window_start: u64, window_secs: u64) -> String {
        let ts = utc_format(window_start);
        let span = if window_secs == 3600 {
            "1h".to_string()
        } else {
            format!("{}m", window_secs / 60)
        };
        format!(
            "{}-{span}-{}-{}{}z",
            self.poly_slug_prefix(),
            &ts[0..10],
            &ts[11..13],
            &ts[14..16]
        )
    }
}
#[derive(Clone, Debug)]
pub struct Market {
    pub venue: Venue,
    pub asset: Asset,
    pub id: String,
    pub title: String,
    pub rules: String,
    pub close: String,
    pub window_start: u64,
    pub window_end: u64,
    pub target: Option<u64>,
}
impl Market {
    pub fn active_at(&self, now: u64) -> bool {
        self.window_start <= now && now.saturating_add(2) < self.window_end
    }
}
pub fn same_window(k: &Market, p: &Market) -> bool {
    k.asset == p.asset && k.window_start == p.window_start && k.window_end == p.window_end
}
pub fn compatible_target(k: &Market, p: &Market) -> bool {
    same_window(k, p) && k.target.is_some() && k.target == p.target
}
pub fn target_status(k: &Market, p: &Market) -> &'static str {
    if !same_window(k, p) {
        "WINDOW MISMATCH"
    } else if k.target.is_none() || p.target.is_none() {
        "TARGET UNKNOWN"
    } else if k.target != p.target {
        "TARGET MISMATCH"
    } else {
        "REVIEW REQUIRED"
    }
}
pub fn target_display(m: &Market) -> String {
    m.target
        .map(|t| {
            let full = format!("{:08}", t % TARGET_SCALE);
            let trimmed = full.trim_end_matches('0');
            let frac = if trimmed.len() < 2 {
                &full[..2]
            } else {
                trimmed
            };
            format!("{}.{frac}", t / TARGET_SCALE)
        })
        .unwrap_or("unknown".into())
}
#[derive(Clone, Copy, Debug)]
pub struct Level {
    pub price: u64,
    pub qty: u64,
}
#[derive(Clone, Debug)]
pub struct Book {
    pub yes: Vec<Level>,
    pub no: Vec<Level>,
    pub elapsed: u64,
    pub received: Instant,
    pub server_time: Option<String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Liquidity {
    TwoSided,
    OneSided,
    Empty,
}
impl Liquidity {
    pub fn label(self) -> &'static str {
        match self {
            Self::TwoSided => "TWO_SIDED",
            Self::OneSided => "ONE_SIDED_LIQUIDITY",
            Self::Empty => "NO_LIQUIDITY",
        }
    }
}
impl Book {
    pub fn liquidity(&self) -> Liquidity {
        match (self.yes.is_empty(), self.no.is_empty()) {
            (false, false) => Liquidity::TwoSided,
            (true, true) => Liquidity::Empty,
            _ => Liquidity::OneSided,
        }
    }
}
#[derive(Default)]
struct RequestMetrics {
    total: u64,
    success: u64,
    not_found: u64,
    failed: u64,
    limited: u64,
    retries: u64,
    cache_rejected: u64,
    duration_ms: u64,
    peak_ms: u64,
    last_success: Option<u64>,
    last_http_status: Option<u16>,
    recent: std::collections::VecDeque<Instant>,
}
struct Attempt<'a> {
    metrics: &'a Mutex<[RequestMetrics; 2]>,
    venue: usize,
    started: Instant,
    ok: bool,
    not_found: bool,
    status_code: Option<u16>,
}
impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        if let Ok(mut all) = self.metrics.lock() {
            let m = &mut all[self.venue];
            let elapsed = self.started.elapsed().as_millis() as u64;
            m.duration_ms = m.duration_ms.saturating_add(elapsed);
            m.peak_ms = m.peak_ms.max(elapsed);
            if let Some(code) = self.status_code {
                m.last_http_status = Some(code);
            }
            if self.ok {
                m.success += 1;
                m.last_success = Some(crate::now());
            } else if self.not_found {
                m.not_found += 1;
            } else {
                m.failed += 1;
            }
        }
    }
}
#[derive(Clone)]
pub struct Api {
    client: reqwest::Client,
    missing: Arc<Mutex<std::collections::HashMap<String, Instant>>>,
    background: Arc<[tokio::sync::Semaphore; 2]>,
    rate_limit_until: Arc<Mutex<[Instant; 2]>>,
    metrics: Arc<Mutex<[RequestMetrics; 2]>>,
    ws: Arc<crate::ws::WsHub>,
}
fn text(v: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|k| {
            v.get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or("")
        .to_owned()
}
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 250
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}
fn decimal(v: &Value, scale: u64) -> Option<u64> {
    let s = if let Some(x) = v.as_str() {
        x.to_owned()
    } else if v.is_number() {
        v.to_string()
    } else {
        return None;
    };
    let (a, b) = s.split_once('.').unwrap_or((&s, ""));
    if a.is_empty()
        || !a.bytes().all(|x| x.is_ascii_digit())
        || !b.bytes().all(|x| x.is_ascii_digit())
        || b.len() > 12
        || a.len() > 12
    {
        return None;
    }
    let w = a.parse::<u64>().ok()?.checked_mul(scale)?;
    let f = if b.is_empty() {
        0
    } else {
        let n = b.parse::<u128>().ok()?;
        u64::try_from(n.checked_mul(scale as u128)? / 10u128.pow(b.len() as u32)).ok()?
    };
    w.checked_add(f)
}
fn level(price: &Value, qty: &Value, complement: bool) -> Option<Level> {
    let p = decimal(price, ONE)?;
    let q = decimal(qty, 1)?;
    if p == 0 || p >= ONE || q == 0 {
        return None;
    }
    Some(Level {
        price: if complement { ONE - p } else { p },
        qty: q.min(100_000),
    })
}
fn sorted(mut levels: Vec<Level>) -> Vec<Level> {
    levels.sort_by_key(|x| x.price);
    levels
}
pub fn parse_k(v: &Value) -> Result<(Vec<Level>, Vec<Level>)> {
    let ob = v.get("orderbook_fp").context("missing orderbook_fp")?;
    let asks = |key: &str| -> Result<Vec<Level>> {
        let rows = ob
            .get(key)
            .and_then(Value::as_array)
            .context("missing bid array")?;
        Ok(sorted(
            rows.iter()
                .filter_map(|x| level(x.get(0)?, x.get(1)?, true))
                .collect(),
        ))
    };
    Ok((asks("no_dollars")?, asks("yes_dollars")?))
}
pub fn parse_p(v: &Value, id: &str) -> Result<(Vec<Level>, Vec<Level>, Option<String>)> {
    let ob = v.get("marketData").context("missing marketData")?;
    ensure!(
        ob.get("marketSlug").and_then(Value::as_str) == Some(id),
        "book market identity mismatch"
    );
    ensure!(
        ob.get("state").and_then(Value::as_str) == Some("MARKET_STATE_OPEN"),
        "market not open"
    );
    let asks = |key: &str, inv| -> Result<Vec<Level>> {
        let a = ob
            .get(key)
            .and_then(Value::as_array)
            .context("missing orderbook side")?;
        Ok(sorted(
            a.iter()
                .filter_map(|x| {
                    let px = x.get("px")?;
                    if px.get("currency").and_then(Value::as_str) != Some("USD") {
                        return None;
                    }
                    level(px.get("value")?, x.get("qty")?, inv)
                })
                .collect(),
        ))
    };
    Ok((
        asks("offers", false)?,
        asks("bids", true)?,
        ob.get("transactTime")
            .and_then(Value::as_str)
            .map(str::to_owned),
    ))
}
pub struct Catalog {
    pub incomplete: bool,
    pub markets: Vec<Market>,
    pub summary: String,
}
pub fn utc_format(secs: u64) -> String {
    let mut days = secs / 86400;
    let rem = secs % 86400;
    let mut y = 1970u64;
    let leap = |y: u64| y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    loop {
        let n = if leap(y) { 366 } else { 365 };
        if days < n {
            break;
        }
        days -= n;
        y += 1;
    }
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
    let mut m = 0;
    while days >= months[m] {
        days -= months[m];
        m += 1;
    }
    format!(
        "{y:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        m + 1,
        days + 1,
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}
fn price_target(v: &Value) -> Option<u64> {
    let raw = if v.is_object() {
        if v.get("currency").and_then(Value::as_str) != Some("USD") {
            return None;
        }
        v.get("value")?
    } else {
        v
    };
    let s = if let Some(x) = raw.as_str() {
        x.to_owned()
    } else if raw.is_number() {
        raw.to_string()
    } else {
        return None;
    };
    if s.split_once('.')
        .is_some_and(|(_, d)| d.trim_end_matches('0').len() > 8)
    {
        return None;
    }
    decimal(raw, TARGET_SCALE).filter(|p| *p > 0)
}
fn kalshi_market(x: &Value, asset: Asset, now: u64) -> Option<Market> {
    let id = text(x, &["ticker"]);
    let event = text(x, &["event_ticker"]);
    if !valid_id(&id)
        || !id.starts_with(&format!("{}-", asset.series()))
        || (!event.is_empty() && !event.starts_with(&format!("{}-", asset.series())))
        || x.get("market_type").and_then(Value::as_str) != Some("binary")
        || !matches!(
            x.get("status").and_then(Value::as_str),
            Some("active" | "open")
        )
    {
        return None;
    }
    let close = text(x, &["close_time"]);
    let end = crate::utc_seconds(&close)?;
    let start = end.checked_sub(900)?;
    if end % 900 != 0 || start > now || now.saturating_add(2) >= end {
        return None;
    }
    if let Some(open) = x
        .get("open_time")
        .and_then(Value::as_str)
        .and_then(crate::utc_seconds)
    {
        if open > now {
            return None;
        }
    }
    let title = text(x, &["title", "yes_sub_title"]);
    let mut rules = text(x, &["rules_primary"]);
    let secondary = text(x, &["rules_secondary"]);
    if !secondary.is_empty() {
        rules.push_str(&format!("\n{secondary}"));
    }
    let target = x
        .get("floor_strike")
        .and_then(price_target)
        .or_else(|| x.get("strike").and_then(price_target));
    if !rules.is_empty() {
        rules.push_str(&format!(
            "\nSeries: {}; UTC window: {} to {}; target (USD micro): {:?}",
            asset.series(),
            utc_format(start),
            utc_format(end),
            target
        ));
    }
    Some(Market {
        venue: Venue::Kalshi,
        asset,
        id,
        title: format!(
            "{} 15-minute | {} | {} to {}",
            asset.name(),
            title,
            utc_format(start),
            utc_format(end)
        ),
        rules,
        close,
        window_start: start,
        window_end: end,
        target,
    })
}
#[cfg(test)]
fn poly_market(x: &Value, now: u64) -> Option<Market> {
    poly_market_window(x, now, 900)
}
fn poly_market_window(x: &Value, now: u64, window_secs: u64) -> Option<Market> {
    let id = text(x, &["slug"]);
    if !valid_id(&id)
        || x.get("active").and_then(Value::as_bool) != Some(true)
        || x.get("closed").and_then(Value::as_bool) == Some(true)
        || x.get("archived").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    if x.get("marketSides")
        .and_then(Value::as_array)
        .is_some_and(|s| s.len() != 2)
    {
        return None;
    }
    let terms = x.get("assetPriceTerms")?;
    if terms.pointer("/asset/assetClass").and_then(Value::as_str) != Some("ASSET_CLASS_CRYPTO") {
        return None;
    }
    let asset = Asset::from_name(terms.pointer("/asset/symbol").and_then(Value::as_str)?)?;
    let start = crate::utc_seconds(terms.get("windowStart")?.as_str()?)?;
    let end = crate::utc_seconds(terms.get("windowEnd")?.as_str()?)?;
    if end.checked_sub(start) != Some(window_secs)
        || end % window_secs != 0
        || start > now
        || now.saturating_add(2) >= end
    {
        return None;
    }
    let kind = text(terms, &["marketType"]).to_ascii_lowercase();
    let title = text(x, &["question", "title", "name"]);
    let title_lower = title.to_ascii_lowercase();
    if !(kind.contains("direction")
        || kind.contains("up_down")
        || kind.contains("up_or_down")
        || title_lower.contains("up or down")
        || title_lower.contains("up/down")
        || title_lower.contains("price up"))
    {
        return None;
    }
    if kind.contains("range")
        || terms.get("rangeLower").and_then(price_target).is_some()
        || terms.get("rangeUpper").and_then(price_target).is_some()
    {
        return None;
    }
    let target = terms.get("priceToBeat").and_then(price_target);
    let mut rules = text(x, &["description", "rules", "resolutionRules"]);
    if !rules.is_empty() {
        rules.push_str(&format!("\nAsset: {}; UTC window: {} to {}; target (USD micro): {:?}; index: {}; direction: {}; market type: {}",asset.name(),utc_format(start),utc_format(end),target,text(terms,&["indexSymbol"]),text(terms,&["direction"]),text(terms,&["marketType"])));
    }
    let close = utc_format(end);
    let span = if window_secs == 3600 {
        "1-hour".to_string()
    } else {
        format!("{}-minute", window_secs / 60)
    };
    Some(Market {
        venue: Venue::Poly,
        asset,
        id,
        title: format!(
            "{} {span} | {} | {} to {}",
            asset.name(),
            title,
            utc_format(start),
            utc_format(end)
        ),
        rules,
        close,
        window_start: start,
        window_end: end,
        target,
    })
}
pub fn scope_counts(markets: &[Market]) -> String {
    Asset::ALL
        .map(|a| {
            format!(
                "{} 15m={}",
                a.name(),
                markets.iter().filter(|m| m.asset == a).count()
            )
        })
        .join(", ")
}
fn select_current(mut out: Vec<Market>) -> Vec<Market> {
    // Search can expose multiple distinct contracts for the same asset/window.
    // Do not choose an arbitrary lexicographically first slug and discard the others.
    let mut selected = Vec::<Market>::new();
    out.sort_by_key(|m| (m.asset, m.window_end, m.target.is_none(), m.id.clone()));
    for m in out {
        if selected.iter().any(|x| x.venue == m.venue && x.id == m.id) {
            continue;
        }
        let cap = if m.venue == Venue::Poly { 3 } else { 1 };
        if selected
            .iter()
            .filter(|x| x.venue == m.venue && x.asset == m.asset)
            .count()
            < cap
        {
            selected.push(m);
        }
    }
    selected
}
impl Api {
    pub fn new() -> Result<Self> {
        Self::new_with_ws(crate::ws::WsHub::start())
    }
    pub fn new_with_ws(ws: Arc<crate::ws::WsHub>) -> Result<Self> {
        Ok(Self {
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .redirect(reqwest::redirect::Policy::none())
                .user_agent("PredictionArbResearch/2.3")
                .build()?,
            missing: Default::default(),
            background: Arc::new(std::array::from_fn(|_| tokio::sync::Semaphore::new(3))),
            rate_limit_until: Arc::new(Mutex::new([Instant::now(); 2])),
            metrics: Arc::new(Mutex::new(Default::default())),
            ws,
        })
    }
    pub fn projected(&self, asset: Asset, end: u64, at: u64, spot: f64) -> Option<f64> {
        self.ws.projected(asset, end, at, spot)
    }
    pub fn sigma_1m_bps(&self, asset: Asset) -> Option<f64> {
        self.ws.sigma_1m_bps(asset)
    }
    pub fn drain_prints(&self) -> Value {
        self.ws.drain_prints()
    }
    pub fn ws_status(&self) -> Value {
        let s = self.ws.status_summary();
        json!({
            "coinbase_ws": s["coinbase_ws"],
            "kalshi_ws": s["kalshi_ws"],
            "kalshi_error": s["kalshi_error"],
            "poly_ws": s["poly_ws"],
            "poly_error": s["poly_error"],
        })
    }
    pub fn metrics(&self) -> Value {
        let cooldown = *self.rate_limit_until.lock().unwrap();
        let mut metrics = self.metrics.lock().unwrap();
        json!([Venue::Kalshi,Venue::Poly].iter().enumerate().map(|(i,v)| {
            let m=&mut metrics[i];
            m.recent.retain(|t| t.elapsed() < Duration::from_secs(60));
            let completed=m.success+m.not_found+m.failed;
            json!({"venue":v.name(),"total":m.total,"per_minute":m.recent.len(),"success":m.success,"not_found":m.not_found,"failed":m.failed,"last_http_status":m.last_http_status,"rate_limited":m.limited,"retries":m.retries,"cache_rejected":m.cache_rejected,"average_ms":m.duration_ms.checked_div(completed),"peak_ms":m.peak_ms,"last_success":m.last_success,"cooldown_secs":cooldown[i].saturating_duration_since(Instant::now()).as_secs()})
        }).collect::<Vec<_>>())
    }
    // Metadata is not an executable quote. Validate identity/window and finality separately.
    async fn get(&self, url: &str) -> Result<Value> {
        self.get_optional(url, 120, false)
            .await?
            .context("market API HTTP 404 Not Found")
    }
    async fn get_optional(&self, url: &str, max_age: u64, quote: bool) -> Result<Option<Value>> {
        let venue = usize::from(url.starts_with(P));
        // Never cache or defer execution books.
        // Bound catalog and settlement fanout across cloned clients. Quotes bypass the queue.
        let _permit = if quote {
            None
        } else {
            Some(self.background[venue].acquire().await?)
        };
        if !quote
            && self
                .missing
                .lock()
                .unwrap()
                .get(url)
                .is_some_and(|t| t.elapsed() < Duration::from_secs(5))
        {
            return Ok(None);
        }
        for attempt in 0..2 {
            {
                let until = self.rate_limit_until.lock().unwrap()[venue];
                ensure!(
                    until <= Instant::now(),
                    "venue rate-limit cooldown active ({}s remaining)",
                    until.saturating_duration_since(Instant::now()).as_secs() + 1
                );
            }
            // Retry Polymarket books using a fresh cache key; the public endpoint
            // may ignore unknown query parameters, so still enforce Age and server time.
            let request_url = quote_request_url(url, quote && venue == 1 && attempt > 0)?;
            {
                let mut all = self.metrics.lock().unwrap();
                let m = &mut all[venue];
                m.total += 1;
                m.retries += u64::from(attempt > 0);
                m.recent.retain(|t| t.elapsed() < Duration::from_secs(60));
                m.recent.push_back(Instant::now());
            }
            let mut audit = Attempt {
                metrics: &self.metrics,
                venue,
                started: Instant::now(),
                ok: false,
                not_found: false,
                status_code: None,
            };
            let res = self
                .client
                .get(request_url)
                .timeout(Duration::from_millis(if quote { 850 } else { 2500 }))
                .header(
                    reqwest::header::CACHE_CONTROL,
                    "no-cache, no-store, max-age=0",
                )
                .header(reqwest::header::PRAGMA, "no-cache")
                .send()
                .await
                .map_err(|e| e.without_url());
            let res = match res {
                Ok(r) => r,
                Err(_) if attempt == 0 => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
                Err(e) => return Err(e).context("public GET connection failed"),
            };
            audit.status_code = Some(res.status().as_u16());
            if res.status() == reqwest::StatusCode::NOT_FOUND {
                audit.not_found = true;
                if !quote {
                    let mut missing = self.missing.lock().unwrap();
                    missing.retain(|_, t| t.elapsed() < Duration::from_secs(5));
                    if missing.len() < 512 {
                        missing.insert(url.to_owned(), Instant::now());
                    }
                }
                if quote && attempt == 0 {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
                return Ok(None);
            }
            if res.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
                self.metrics.lock().unwrap()[venue].limited += 1;
                let delay = res
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(30)
                    .clamp(1, 3600);
                let mut cooldown = self.rate_limit_until.lock().unwrap();
                cooldown[venue] = cooldown[venue].max(Instant::now() + Duration::from_secs(delay));
                anyhow::bail!("market API HTTP 429; venue cooldown {delay}s");
            }
            if res.status().is_server_error() && attempt == 0 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
            ensure!(
                res.status().is_success(),
                "market API HTTP {}",
                res.status()
            );
            if let Err(e) = validate_cache_age(res.headers().get(reqwest::header::AGE), max_age) {
                self.metrics.lock().unwrap()[venue].cache_rejected += 1;
                if attempt == 0 {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
                return if quote && venue == 1 {
                    Err(e).context("cache-key refresh retry still returned a stale/invalid quote")
                } else {
                    Err(e)
                };
            }
            let body: Value = res
                .json()
                .await
                .map_err(|e| e.without_url())
                .context("invalid public API JSON")?;
            if quote && venue == 1 {
                let timestamp = body
                    .pointer("/marketData/transactTime")
                    .and_then(Value::as_str);
                if !timestamp
                    .and_then(crate::utc_seconds)
                    .is_some_and(|t| crate::now().abs_diff(t) <= 10)
                {
                    if attempt == 0 {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                    anyhow::bail!("Polymarket timestamp missing or stale even after cache-key refresh: {timestamp:?}");
                }
            }
            audit.ok = true;
            return Ok(Some(body));
        }
        unreachable!()
    }
    async fn kalshi_series(&self, asset: Asset) -> Result<Vec<Market>> {
        let mut u = reqwest::Url::parse(&format!("{K}/markets"))?;
        u.query_pairs_mut()
            .append_pair("status", "open")
            .append_pair("series_ticker", asset.series())
            .append_pair("limit", "100");
        let body = self.get(u.as_str()).await?;
        let arr = body
            .get("markets")
            .and_then(Value::as_array)
            .context("missing Kalshi markets")?;
        Ok(arr
            .iter()
            .filter_map(|x| kalshi_market(x, asset, crate::now()))
            .collect())
    }
    async fn poly_nearby(&self) -> Result<Vec<Market>> {
        self.poly_nearby_window(900, &Asset::ALL).await
    }
    async fn poly_nearby_window(
        &self,
        window_secs: u64,
        expected: &[Asset],
    ) -> Result<Vec<Market>> {
        let now = crate::now();
        let mut out = vec![];
        for page in 0..2 {
            let mut u = reqwest::Url::parse(&format!("{P}/markets"))?;
            u.query_pairs_mut()
                .append_pair("active", "true")
                .append_pair("closed", "false")
                .append_pair("endDateMin", &utc_format(now))
                .append_pair("endDateMax", &utc_format(now + window_secs * 2))
                .append_pair("limit", "100")
                .append_pair("offset", &(page * 100).to_string());
            let body = self.get(u.as_str()).await?;
            let arr = body
                .get("markets")
                .and_then(Value::as_array)
                .context("missing Polymarket markets")?;
            out.extend(
                arr.iter()
                    .filter_map(|x| poly_market_window(x, crate::now(), window_secs)),
            );
            if arr.len() < 100 || expected.iter().all(|a| out.iter().any(|m| m.asset == *a)) {
                break;
            }
        }
        Ok(out)
    }
    async fn poly_search(&self, q: &str) -> Result<Vec<Market>> {
        self.poly_search_window(q, 900).await
    }
    async fn poly_search_window(&self, q: &str, window_secs: u64) -> Result<Vec<Market>> {
        let mut u = reqwest::Url::parse(&format!("{P}/search"))?;
        u.query_pairs_mut()
            .append_pair("query", q)
            .append_pair("limit", "20");
        let body = self.get(u.as_str()).await?;
        let events = body
            .get("events")
            .and_then(Value::as_array)
            .context("missing search events")?;
        let mut out = vec![];
        for e in events {
            if let Some(ms) = e.get("markets").and_then(Value::as_array) {
                out.extend(
                    ms.iter()
                        .filter_map(|x| poly_market_window(x, crate::now(), window_secs)),
                );
            }
        }
        Ok(out)
    }
    async fn poly_by_slug(
        &self,
        asset: Asset,
        window_start: u64,
        window_secs: u64,
    ) -> Result<Option<Market>> {
        let slug = asset.poly_slug(window_start, window_secs);
        let url = format!("{P}/market/slug/{slug}");
        let Some(body) = self.get_optional(&url, 0, false).await? else {
            return Ok(None);
        };
        let Some(market_val) = body.get("market") else {
            return Ok(None);
        };
        Ok(poly_market_window(market_val, crate::now(), window_secs))
    }
    async fn poly_bond_window_catalog(
        &self,
        window_secs: u64,
        assets: &[Asset],
        label: &str,
    ) -> Result<Vec<Market>> {
        let mut out = vec![];
        let mut ok_count = 0usize;
        let mut last_err: Option<anyhow::Error> = None;
        match self.poly_nearby_window(window_secs, assets).await {
            Ok(v) => {
                ok_count += 1;
                out.extend(v);
            }
            Err(e) => last_err = Some(e),
        }
        let mut search_set = tokio::task::JoinSet::new();
        for &asset in assets {
            let api = self.clone();
            let q = match window_secs {
                3600 => asset.poly_query_1h(),
                900 => asset.poly_query(),
                _ => asset.poly_query_5m(),
            };
            search_set.spawn(async move { api.poly_search_window(q, window_secs).await });
        }
        while let Some(res) = search_set.join_next().await {
            match res {
                Ok(Ok(v)) => {
                    ok_count += 1;
                    out.extend(v);
                }
                Ok(Err(e)) => last_err = Some(e),
                Err(e) => last_err = Some(anyhow::anyhow!("{e}")),
            }
        }
        let now = crate::now();
        out.retain(|m| assets.contains(&m.asset) && m.active_at(now));
        // Direct deterministic slug fallback for any asset missing from search indexing.
        let window_start = (now / window_secs) * window_secs;
        let mut fb_set = tokio::task::JoinSet::new();
        for &asset in assets {
            if !out.iter().any(|m| m.asset == asset) {
                let api = self.clone();
                fb_set
                    .spawn(async move { api.poly_by_slug(asset, window_start, window_secs).await });
            }
        }
        while let Some(res) = fb_set.join_next().await {
            match res {
                Ok(Ok(Some(m))) => {
                    ok_count += 1;
                    out.push(m);
                }
                Ok(Ok(None)) => {}
                Ok(Err(e)) => last_err = Some(e),
                Err(e) => last_err = Some(anyhow::anyhow!("{e}")),
            }
        }
        if ok_count == 0 {
            return Err(last_err.unwrap_or_else(|| {
                anyhow::anyhow!("all Polymarket {label} catalog requests failed")
            }));
        }
        out.retain(|m| assets.contains(&m.asset) && m.active_at(crate::now()));
        let mut selected = select_current(out);
        let mut by_asset = Vec::<Market>::new();
        for m in selected.drain(..) {
            if !by_asset.iter().any(|x| x.asset == m.asset) {
                by_asset.push(m);
            }
        }
        Ok(by_asset)
    }
    pub async fn poly_5m_catalog(&self) -> Result<Vec<Market>> {
        self.poly_bond_window_catalog(300, &Asset::BOND_ALL, "5m")
            .await
    }
    pub async fn poly_15m_bond_extras(&self) -> Result<Vec<Market>> {
        self.poly_bond_window_catalog(900, &Asset::BOND_15M_EXTRA, "15m extra")
            .await
    }
    pub async fn poly_1h_catalog(&self) -> Result<Vec<Market>> {
        self.poly_bond_window_catalog(3600, &Asset::BOND_1H, "1h")
            .await
    }
    pub async fn poly_15m_catalog(&self, assets: &[Asset]) -> Result<Vec<Market>> {
        self.poly_bond_window_catalog(900, assets, "15m").await
    }
    pub async fn kalshi_15m_catalog(&self, assets: &[Asset]) -> Result<Vec<Market>> {
        let mut set = tokio::task::JoinSet::new();
        for &asset in assets {
            let api = self.clone();
            set.spawn(async move { (asset, api.kalshi_series(asset).await) });
        }
        let mut out = Vec::new();
        let mut ok_count = 0usize;
        let mut last_err = None;
        while let Some(res) = set.join_next().await {
            match res {
                Ok((_, Ok(v))) => {
                    ok_count += 1;
                    out.extend(v);
                }
                Ok((_, Err(e))) => last_err = Some(e),
                Err(e) => last_err = Some(anyhow::anyhow!("{e}")),
            }
        }
        if ok_count == 0 {
            return Err(last_err.unwrap_or_else(|| {
                anyhow::anyhow!("all Kalshi 15m catalog requests failed")
            }));
        }
        out.retain(|m| assets.contains(&m.asset) && m.active_at(crate::now()));
        let mut selected = select_current(out);
        let mut by_asset = Vec::<Market>::new();
        for m in selected.drain(..) {
            if !by_asset.iter().any(|x| x.asset == m.asset) {
                by_asset.push(m);
            }
        }
        Ok(by_asset)
    }
    pub async fn catalog(&self, venue: Venue) -> Result<Catalog> {
        let mut out = vec![];
        let mut notes = vec![];
        if venue == Venue::Kalshi {
            let (btc, eth, sol, hype) = tokio::join!(
                self.kalshi_series(Asset::Btc),
                self.kalshi_series(Asset::Eth),
                self.kalshi_series(Asset::Sol),
                self.kalshi_series(Asset::Hype)
            );
            for (asset, r) in [
                (Asset::Btc, btc),
                (Asset::Eth, eth),
                (Asset::Sol, sol),
                (Asset::Hype, hype),
            ] {
                match r {
                    Ok(v) => {
                        notes.push(format!("{} series: {} eligible", asset.name(), v.len()));
                        out.extend(v)
                    }
                    Err(e) => notes.push(format!("{} series error: {e:#}", asset.name())),
                }
            }
        } else {
            match self.poly_nearby().await {
                Ok(v) => {
                    notes.push(format!("close-window catalog: {}", v.len()));
                    out.extend(v)
                }
                Err(e) => notes.push(format!("close-window catalog error: {e:#}")),
            }
            // Always sample targeted search as a fallback, even when nearby catalog has a slug.
            {
                let (btc, eth, sol, hype) = tokio::join!(
                    self.poly_search(Asset::Btc.poly_query()),
                    self.poly_search(Asset::Eth.poly_query()),
                    self.poly_search(Asset::Sol.poly_query()),
                    self.poly_search(Asset::Hype.poly_query())
                );
                for (asset, r) in [
                    (Asset::Btc, btc),
                    (Asset::Eth, eth),
                    (Asset::Sol, sol),
                    (Asset::Hype, hype),
                ] {
                    let q = asset.name();
                    match r {
                        Ok(v) => {
                            notes.push(format!("{q} targeted search: {}", v.len()));
                            out.extend(v)
                        }
                        Err(e) => notes.push(format!("{q} search error: {e:#}")),
                    }
                }
            }
            // Direct deterministic slug fallback for any 15m asset not yet indexed by /v1/search.
            let now = crate::now();
            out.retain(|m| m.active_at(now));
            let window_start = (now / 900) * 900;
            let need_btc = !out.iter().any(|m| m.asset == Asset::Btc);
            let need_eth = !out.iter().any(|m| m.asset == Asset::Eth);
            let need_sol = !out.iter().any(|m| m.asset == Asset::Sol);
            let need_hype = !out.iter().any(|m| m.asset == Asset::Hype);
            let (fb_btc, fb_eth, fb_sol, fb_hype) = tokio::join!(
                async {
                    if need_btc {
                        self.poly_by_slug(Asset::Btc, window_start, 900).await
                    } else {
                        Ok(None)
                    }
                },
                async {
                    if need_eth {
                        self.poly_by_slug(Asset::Eth, window_start, 900).await
                    } else {
                        Ok(None)
                    }
                },
                async {
                    if need_sol {
                        self.poly_by_slug(Asset::Sol, window_start, 900).await
                    } else {
                        Ok(None)
                    }
                },
                async {
                    if need_hype {
                        self.poly_by_slug(Asset::Hype, window_start, 900).await
                    } else {
                        Ok(None)
                    }
                }
            );
            for (asset, r) in [
                (Asset::Btc, fb_btc),
                (Asset::Eth, fb_eth),
                (Asset::Sol, fb_sol),
                (Asset::Hype, fb_hype),
            ] {
                let q = asset.name();
                match r {
                    Ok(Some(m)) => {
                        notes.push(format!("{q} slug fallback: 1"));
                        out.push(m);
                    }
                    Ok(None) => {}
                    Err(e) => notes.push(format!("{q} slug fallback error: {e:#}")),
                }
            }
        }
        // Keep cross-venue 15m catalog strictly on Asset::ALL so Bonding-only assets never leak into Arb/Leading.
        out.retain(|m| Asset::ALL.contains(&m.asset) && m.active_at(crate::now()));
        let out = select_current(out);
        Ok(Catalog {
            incomplete: notes.iter().any(|note| note.contains(" error:")),
            summary: format!("{} | {}", scope_counts(&out), notes.join("; ")),
            markets: out,
        })
    }
    pub async fn book(&self, market: &Market) -> Result<Book> {
        ensure!(valid_id(&market.id), "invalid market id");
        ensure!(
            market.active_at(crate::now()),
            "contract is outside its active window"
        );
        if let Some(ws_book) = self.ws.get_book(market.venue, &market.id) {
            return Ok(ws_book);
        }
        self.book_rest(market).await
    }
    /// Fetch a fresh live orderbook directly via REST, bypassing the WebSocket cache.
    /// Used at simulated fill time for Bond and Lead/Lag executions.
    pub async fn book_rest(&self, market: &Market) -> Result<Book> {
        ensure!(valid_id(&market.id), "invalid market id");
        ensure!(
            market.active_at(crate::now()),
            "contract is outside its active window"
        );
        let start = Instant::now();
        let url = if market.venue == Venue::Kalshi {
            format!("{K}/markets/{}/orderbook?depth=10", market.id)
        } else {
            format!("{P}/markets/{}/book", market.id)
        };
        let v = self
            .get_optional(&url, 0, true)
            .await?
            .context("market book HTTP 404 (discovered slug has no available book)")?;
        let (yes, no, server_time) = if market.venue == Venue::Kalshi {
            let (y, n) = parse_k(&v)?;
            (y, n, None)
        } else {
            parse_p(&v, &market.id)?
        };
        if market.venue == Venue::Poly {
            ensure!(
                server_time.as_deref().is_some_and(crate::source_fresh),
                "Polymarket exchange book timestamp missing or stale: {:?}",
                server_time
            );
        }
        let elapsed = start.elapsed().as_millis() as u64;
        ensure!(elapsed <= 1000, "book request exceeded 1 second");
        // A valid empty/one-sided book is a liquidity observation, not a transport error.
        Ok(Book {
            yes,
            no,
            elapsed,
            received: Instant::now(),
            server_time,
        })
    }
    async fn coinbase_spot(&self, asset: Asset) -> Option<(f64, String, Instant)> {
        let url = format!(
            "https://api.exchange.coinbase.com/products/{}-USD/ticker",
            asset.name()
        );
        let res = self
            .client
            .get(url)
            .timeout(Duration::from_millis(850))
            .send()
            .await
            .ok()?;
        if !res.status().is_success() {
            return None;
        }
        let v: Value = res.json().await.ok()?;
        let stamp = v.get("time")?.as_str()?;
        if !crate::spot_source_fresh(asset, stamp) {
            return None;
        }
        v.get("price")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|p| p.is_finite() && *p > 0.0)
            .map(|price| (price, stamp.to_owned(), Instant::now()))
    }
    pub async fn spot_prices(&self) -> std::collections::HashMap<Asset, (f64, String, Instant)> {
        let out = self.ws.fresh_spots();
        if Asset::BOND_ALL.iter().all(|a| out.contains_key(a)) {
            return out;
        }
        let mut set = tokio::task::JoinSet::new();
        for &asset in &Asset::BOND_ALL {
            if !out.contains_key(&asset) {
                let api = self.clone();
                set.spawn(async move { (asset, api.coinbase_spot(asset).await) });
            }
        }
        while let Some(result) = set.join_next().await {
            if let Ok((asset, Some((price, stamp, recv)))) = result {
                self.ws.record_spot(asset, price, stamp, recv);
            }
        }
        self.ws.fresh_spots()
    }
    pub async fn settlement_diagnostic(&self, venue: Venue, id: &str) -> Result<Option<bool>> {
        ensure!(valid_id(id), "invalid settlement id");
        match venue {
            Venue::Kalshi => {
                let live = self
                    .get_optional(&format!("{K}/markets/{id}"), 120, false)
                    .await?;
                if let Some(v) = live {
                    return Ok(parse_kalshi_settlement(&v, id));
                }
                let historical = self
                    .get_optional(&format!("{K}/historical/markets/{id}"), 120, false)
                    .await?;
                Ok(historical
                    .as_ref()
                    .and_then(|v| parse_kalshi_settlement(v, id)))
            }
            Venue::Poly => {
                let metadata_url = format!("{P}/market/slug/{id}");
                let price_url = format!("{P}/markets/{id}/settlement");
                let metadata = self
                    .get_optional(&metadata_url, 120, false)
                    .await
                    .context("market metadata lookup")?;
                let Some(metadata) = metadata else {
                    anyhow::bail!("market metadata HTTP 404; exact slug unavailable");
                };
                ensure!(
                    metadata.pointer("/market/slug").and_then(Value::as_str) == Some(id),
                    "settlement metadata identity mismatch"
                );
                if metadata.pointer("/market/closed").and_then(Value::as_bool) != Some(true) {
                    return Ok(None);
                }
                let price = self
                    .get_optional(&price_url, 120, false)
                    .await
                    .context("market settlement lookup")?;
                let Some(price) = price else {
                    anyhow::bail!("settlement HTTP 404 for closed market; outcome not published or unavailable; retry later");
                };
                Ok(parse_poly_settlement(&metadata, &price, id))
            }
        }
    }
}
fn quote_request_url(url: &str, refresh: bool) -> Result<reqwest::Url> {
    let mut parsed = reqwest::Url::parse(url)?;
    if refresh {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let nonce = format!(
            "{nanos}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        parsed
            .query_pairs_mut()
            .append_pair("_pred_cache_refresh", &nonce);
    }
    Ok(parsed)
}
fn validate_cache_age(age: Option<&reqwest::header::HeaderValue>, max_age: u64) -> Result<()> {
    if let Some(age) = age {
        let seconds = age
            .to_str()
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .context("invalid HTTP Age header")?;
        ensure!(
            seconds <= max_age,
            "HTTP cache Age={seconds}s exceeds {max_age}s limit"
        );
    }
    Ok(())
}
fn binary_price(v: &Value) -> Option<bool> {
    // Require an exact decimal 0 or 1. Never round a fractional/cancelled payout.
    let s = v
        .as_str()
        .map(str::to_owned)
        .or_else(|| v.is_number().then(|| v.to_string()))?;
    let (whole, fraction) = s.split_once('.').unwrap_or((&s, ""));
    if !fraction.bytes().all(|b| b == b'0') {
        return None;
    }
    match whole {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}
fn parse_kalshi_settlement(v: &Value, id: &str) -> Option<bool> {
    let m = v.get("market")?;
    if m["ticker"].as_str() != Some(id)
        || m["market_type"].as_str() != Some("binary")
        || !matches!(m["status"].as_str(), Some("finalized" | "settled"))
    {
        return None;
    }
    let result = match m["result"].as_str()? {
        "yes" => true,
        "no" => false,
        _ => return None,
    };
    if binary_price(&m["settlement_value_dollars"])? != result {
        return None;
    }
    Some(result)
}
fn parse_poly_settlement(metadata: &Value, price: &Value, id: &str) -> Option<bool> {
    let m = metadata.get("market")?;
    if m["slug"].as_str() != Some(id)
        || m["closed"].as_bool() != Some(true)
        || price["slug"].as_str() != Some(id)
    {
        return None;
    }
    binary_price(&price["settlement"])
}
#[derive(Clone, Copy, Debug)]
pub struct ExitQuote {
    pub gross: u64,
    pub fee: u64,
}
impl ExitQuote {
    pub fn net(self) -> i128 {
        i128::from(self.gross) - i128::from(self.fee)
    }
}
pub fn exit_quote(opp_levels: &[Level], q: u64, venue: Venue, kmult: u64) -> Option<ExitQuote> {
    // Complementary asks imply the bids for the held outcome. Require full depth.
    let (cost, fee) = leg(
        opp_levels,
        q,
        venue.coefficient(),
        if venue == Venue::Kalshi { kmult } else { 1000 },
    )?;
    Some(ExitQuote {
        gross: q.checked_mul(ONE)?.checked_sub(cost)?,
        fee,
    })
}
#[cfg(test)]
pub fn exit_proceeds(opp_levels: &[Level], q: u64, venue: Venue, kmult: u64) -> Option<i128> {
    Some(exit_quote(opp_levels, q, venue, kmult)?.net())
}
#[derive(Clone, Copy, Debug)]
pub struct Estimate {
    pub qty: u64,
    pub yes_cost: u64,
    pub no_cost: u64,
    pub fees: u64,
    pub yes_fee: u64,
    pub no_fee: u64,
    pub buffer: u64,
    pub net: i128,
}
fn ceil(n: u128, d: u128) -> Option<u64> {
    u64::try_from(n / d + u128::from(!n.is_multiple_of(d))).ok()
}
fn leg(levels: &[Level], q: u64, coef: u64, mult: u64) -> Option<(u64, u64)> {
    let mut rem = q;
    let mut cost = 0u64;
    let mut fee_num = 0u128;
    for l in levels {
        let take = rem.min(l.qty);
        if take == 0 {
            continue;
        }
        cost = cost.checked_add(l.price.checked_mul(take)?)?;
        let num = (coef as u128)
            .checked_mul(mult as u128)?
            .checked_mul(take as u128)?
            .checked_mul(l.price as u128)?
            .checked_mul((ONE - l.price) as u128)?;
        fee_num = fee_num.checked_add(num)?;
        rem -= take;
        if rem == 0 {
            let fee =
                ceil(fee_num, ONE as u128 * ONE as u128 * 1000 * 10_000)?.checked_mul(10_000)?;
            return Some((cost, fee));
        }
    }
    None
}
pub fn single_leg_capped(
    levels: &[Level],
    q: u64,
    venue: Venue,
    kmult: u64,
    max_price: u64,
) -> Option<(u64, u64)> {
    let capped: Vec<Level> = levels
        .iter()
        .copied()
        .take_while(|l| l.price <= max_price)
        .collect();
    leg(
        &capped,
        q,
        venue.coefficient(),
        if venue == Venue::Kalshi { kmult } else { 1000 },
    )
}
pub fn optimize(
    yes: &[Level],
    no: &[Level],
    v1: Venue,
    v2: Venue,
    kmult: u64,
    budget: u64,
    buffer_per_pair: u64,
) -> Option<Estimate> {
    let (cap1, cap2) = if v1 != v2 {
        (budget / 2, budget - budget / 2)
    } else {
        (budget, budget)
    };
    optimize_with_caps(yes, no, v1, v2, kmult, budget, buffer_per_pair, cap1, cap2)
}
#[allow(clippy::too_many_arguments)]
pub fn optimize_with_caps(
    yes: &[Level],
    no: &[Level],
    v1: Venue,
    v2: Venue,
    kmult: u64,
    budget: u64,
    buffer_per_pair: u64,
    cap1: u64,
    cap2: u64,
) -> Option<Estimate> {
    let mut best: Option<Estimate> = None;
    let cross = v1 != v2;
    let max = 1000;
    for q in 1..=max {
        let (y, yf) = match leg(
            yes,
            q,
            v1.coefficient(),
            if v1 == Venue::Kalshi { kmult } else { 1000 },
        ) {
            Some(x) => x,
            None => break,
        };
        let (n, nf) = match leg(
            no,
            q,
            v2.coefficient(),
            if v2 == Venue::Kalshi { kmult } else { 1000 },
        ) {
            Some(x) => x,
            None => break,
        };
        let fees = yf.checked_add(nf)?;
        let reserve = q.checked_mul(buffer_per_pair)?;
        let total = y.checked_add(n)?.checked_add(fees)?.checked_add(reserve)?;
        if total > budget
            || cross && (y + yf + reserve / 2 > cap1 || n + nf + reserve - reserve / 2 > cap2)
        {
            break;
        }
        let net = i128::from(q * ONE) - i128::from(total);
        let e = Estimate {
            qty: q,
            yes_cost: y,
            no_cost: n,
            fees,
            yes_fee: yf,
            no_fee: nf,
            buffer: reserve,
            net,
        };
        if best.is_none_or(|b| net > b.net) {
            best = Some(e);
        }
    }
    best
}
#[allow(clippy::too_many_arguments)]
pub fn estimate_exact(
    yes: &[Level],
    no: &[Level],
    v1: Venue,
    v2: Venue,
    kmult: u64,
    budget: u64,
    buffer_per_pair: u64,
    q: u64,
) -> Option<Estimate> {
    let (cap1, cap2) = if v1 != v2 {
        (budget / 2, budget - budget / 2)
    } else {
        (budget, budget)
    };
    estimate_exact_with_caps(
        yes,
        no,
        v1,
        v2,
        kmult,
        budget,
        buffer_per_pair,
        q,
        cap1,
        cap2,
    )
}
#[allow(clippy::too_many_arguments)]
pub fn estimate_exact_with_caps(
    yes: &[Level],
    no: &[Level],
    v1: Venue,
    v2: Venue,
    kmult: u64,
    budget: u64,
    buffer_per_pair: u64,
    q: u64,
    cap1: u64,
    cap2: u64,
) -> Option<Estimate> {
    if q == 0 || q > 1000 {
        return None;
    }
    let (y, yf) = leg(
        yes,
        q,
        v1.coefficient(),
        if v1 == Venue::Kalshi { kmult } else { 1000 },
    )?;
    let (n, nf) = leg(
        no,
        q,
        v2.coefficient(),
        if v2 == Venue::Kalshi { kmult } else { 1000 },
    )?;
    let fees = yf.checked_add(nf)?;
    let reserve = q.checked_mul(buffer_per_pair)?;
    let total = y.checked_add(n)?.checked_add(fees)?.checked_add(reserve)?;
    if total > budget
        || v1 != v2 && (y + yf + reserve / 2 > cap1 || n + nf + reserve - reserve / 2 > cap2)
    {
        return None;
    }
    Some(Estimate {
        qty: q,
        yes_cost: y,
        no_cost: n,
        fees,
        yes_fee: yf,
        no_fee: nf,
        buffer: reserve,
        net: i128::from(q * ONE) - i128::from(total),
    })
}
pub fn discovery(a: &[Market], b: &[Market]) -> Vec<Value> {
    let mut found = vec![];
    for k in a {
        for p in b {
            if same_window(k, p) {
                found.push(json!({"scope":k.asset.name(),"kalshi_id":k.id,"poly_id":p.id,"kalshi_title":k.title,"poly_title":p.title,"kalshi_rules":k.rules,"poly_rules":p.rules,"kalshi_close":k.close,"poly_close":p.close,"kalshi_target":target_display(k),"poly_target":target_display(p),"window_start":utc_format(k.window_start),"window_end":utc_format(k.window_end),"score":1.0,"status":target_status(k,p)}));
            }
        }
    }
    found
}
#[cfg(test)]
mod tests {
    use super::*;
    const START: u64 = 1798581600;
    fn k(asset: Asset, end: u64) -> Value {
        json!({"ticker":format!("{}-TEST",asset.series()),"event_ticker":format!("{}-TEST",asset.series()),"market_type":"binary","status":"active","close_time":utc_format(end),"rules_primary":"Dummy source rules","floor_strike":100000.25})
    }
    fn p(symbol: &str, start: u64, end: u64, target: f64) -> Value {
        json!({"slug":"test","question":"Up or Down","active":true,"closed":false,"description":"Dummy source rules","assetPriceTerms":{"asset":{"assetClass":"ASSET_CLASS_CRYPTO","symbol":symbol},"marketType":"ASSET_PRICE_MARKET_TYPE_UP_DOWN","windowStart":utc_format(start),"windowEnd":utc_format(end),"priceToBeat":{"currency":"USD","value":target}}})
    }
    #[test]
    fn checks_scope_and_windows() {
        let start = START / 900 * 900;
        let now = start + 10;
        assert!(kalshi_market(&k(Asset::Btc, start + 900), Asset::Btc, now).is_some());
        assert!(kalshi_market(&k(Asset::Btc, start + 900), Asset::Eth, now).is_none());
        assert!(kalshi_market(&k(Asset::Btc, start + 900), Asset::Btc, start + 900).is_none());
        assert!(poly_market(&p("eth", start, start + 900, 100000.25), now).is_some());
        assert!(poly_market(&p("sol", start, start + 900, 100000.25), now).is_some());
        assert!(poly_market(&p("hype", start, start + 900, 100000.25), now).is_some());
        assert!(poly_market(&p("doge", start, start + 900, 100000.25), now).is_some());
        assert!(poly_market(&p("xrp", start, start + 900, 100000.25), now).is_some());
        assert!(poly_market(&p("zec", start, start + 900, 100000.25), now).is_some());
        assert!(
            !Asset::ALL.contains(&Asset::Doge)
                && !Asset::ALL.contains(&Asset::Xrp)
                && !Asset::ALL.contains(&Asset::Zec)
        );
        assert!(poly_market(&p("bnb", start, start + 900, 100000.25), now).is_none());
        assert!(poly_market(&p("btc", start, start + 300, 100000.25), now).is_none());
        assert!(poly_market(&p("btc", start, start + 3600, 100000.25), now).is_none());
        assert!(poly_market(&p("btc", start + 900, start + 1800, 100000.25), now).is_none());
    }
    #[test]
    fn compares_exact_asset_window_and_target() {
        let start = START / 900 * 900;
        let now = start + 10;
        let k = kalshi_market(&k(Asset::Btc, start + 900), Asset::Btc, now).unwrap();
        let same = poly_market(&p("btc", start, start + 900, 100000.25), now).unwrap();
        let diff = poly_market(&p("btc", start, start + 900, 100000.26), now).unwrap();
        assert!(compatible_target(&k, &same));
        assert!(!compatible_target(&k, &diff));
        assert_eq!(target_status(&k, &diff), "TARGET MISMATCH");
        assert_eq!(
            discovery(std::slice::from_ref(&k), &[diff])[0]["status"],
            "TARGET MISMATCH"
        );
        let mut other = same.clone();
        other.asset = Asset::Eth;
        assert!(!same_window(&k, &other));
        let mut later = same.clone();
        later.window_start += 900;
        later.window_end += 900;
        assert!(!same_window(&k, &later));
        let mut unknown = same;
        unknown.target = None;
        assert!(!compatible_target(&k, &unknown));
        let mut kh_val = tests::k(Asset::Hype, start + 900);
        kh_val["floor_strike"] = json!(64.8115);
        let kh = kalshi_market(&kh_val, Asset::Hype, now).unwrap();
        let ph = poly_market(&p("hype", start, start + 900, 64.8115), now).unwrap();
        assert!(compatible_target(&kh, &ph));
        assert_eq!(target_display(&kh), "64.8115");
        assert!(price_target(&json!("0.123456789")).is_none());
    }
    #[test]
    fn utc_round_trip() {
        for x in [0, 86400, START, 1798581601, 1800000000] {
            assert_eq!(crate::utc_seconds(&utc_format(x)), Some(x));
        }
    }
    #[test]
    fn poly_slug_matches_polymarket_us_format() {
        let start = crate::utc_seconds("2026-12-30T08:00:00Z").unwrap();
        assert_eq!(
            Asset::Btc.poly_slug(start, 900),
            "cpc-btc-updown-15m-2026-12-30-0800z"
        );
        assert_eq!(
            Asset::Eth.poly_slug(start, 900),
            "cpceth-eth-updown-15m-2026-12-30-0800z"
        );
        assert_eq!(
            Asset::Sol.poly_slug(start, 300),
            "cpcsol-sol-updown-5m-2026-12-30-0800z"
        );
        assert_eq!(
            Asset::Hype.poly_slug(start, 300),
            "cpchype-hype-updown-5m-2026-12-30-0800z"
        );
    }
    #[test]
    fn explicitly_empty_book_sides_preserve_only_real_quotes() {
        let (y, n) =
            parse_k(&json!({"orderbook_fp":{"yes_dollars":[["0.99","9"]],"no_dollars":[]}}))
                .unwrap();
        assert!(y.is_empty());
        assert_eq!(n[0].price, 10_000);
        assert!(parse_k(&json!({"orderbook_fp":{"yes_dollars":[]}})).is_err());
        let mut v = json!({"marketData":{"marketSlug":"x","state":"MARKET_STATE_OPEN","bids":[{"px":{"value":"0.9900","currency":"USD"},"qty":"10"}],"offers":[]}});
        let (y, n, _) = parse_p(&v, "x").unwrap();
        assert!(y.is_empty());
        assert_eq!(n[0].price, 10_000);
        v["marketData"]["bids"] = json!([]);
        let (y, n, _) = parse_p(&v, "x").unwrap();
        assert!(y.is_empty() && n.is_empty());
        assert!(exit_quote(&y, 1, Venue::Poly, 1000).is_none());
        v["marketData"]["offers"] = json!(null);
        assert!(parse_p(&v, "x").is_err());
    }
    #[test]
    fn complementary_orderbook() {
        let (y, n) = parse_k(
            &json!({"orderbook_fp":{"yes_dollars":[["0.40","9.90"]],"no_dollars":[["0.50","5"]]}}),
        )
        .unwrap();
        assert_eq!(y[0].price, 500_000);
        assert_eq!(n[0].qty, 9);
    }
    #[test]
    fn book_identity_and_state() {
        let mut b = json!({"marketData":{"marketSlug":"x","state":"MARKET_STATE_OPEN","bids":[{"px":{"value":0.4,"currency":"USD"},"qty":"10"}],"offers":[{"px":{"value":0.5,"currency":"USD"},"qty":"10"}]}});
        assert!(parse_p(&b, "x").is_ok());
        assert!(parse_p(&b, "other").is_err());
        b["marketData"]["state"] = json!("MARKET_STATE_CLOSED");
        assert!(parse_p(&b, "x").is_err());
    }
    #[test]
    fn costs_respect_cap_and_depth() {
        let a = [Level {
            price: 450_000,
            qty: 5,
        }];
        let b = [Level {
            price: 470_000,
            qty: 4,
        }];
        let e = optimize(&a, &b, Venue::Kalshi, Venue::Poly, 1000, 10 * ONE, 10_000).unwrap();
        assert!(e.qty <= 4);
        assert!(e.yes_cost + e.no_cost + e.fees + e.buffer <= 10 * ONE);
        assert!(e.net > 0);
    }
    #[test]
    fn settlement_requires_identity_finality_and_exact_binary_payout() {
        let mut k = json!({"market":{"ticker":"K","market_type":"binary","status":"finalized","result":"yes","settlement_value_dollars":"1.0000"}});
        assert_eq!(parse_kalshi_settlement(&k, "K"), Some(true));
        assert_eq!(parse_kalshi_settlement(&k, "X"), None);
        k["market"]["status"] = json!("closed");
        assert_eq!(parse_kalshi_settlement(&k, "K"), None);
        let mut p = json!({"market":{"slug":"p","closed":true}});
        assert_eq!(
            parse_poly_settlement(&p, &json!({"slug":"p","settlement":0}), "p"),
            Some(false)
        );
        assert_eq!(
            parse_poly_settlement(&p, &json!({"slug":"p","settlement":0.5}), "p"),
            None
        );
        assert_eq!(
            parse_poly_settlement(&p, &json!({"slug":"other","settlement":1}), "p"),
            None
        );
        p["market"]["closed"] = json!(false);
        assert_eq!(
            parse_poly_settlement(&p, &json!({"slug":"p","settlement":1}), "p"),
            None
        );
    }
    #[test]
    fn cache_refresh_keeps_original_market_path_and_uses_unique_query() {
        let original = format!("{P}/markets/cpc-btc-updown-15m-test/book?existing=1");
        let plain = quote_request_url(&original, false).unwrap();
        let first = quote_request_url(&original, true).unwrap();
        let second = quote_request_url(&original, true).unwrap();
        assert_eq!(plain.as_str(), original);
        assert_eq!(first.host_str(), plain.host_str());
        assert_eq!(first.path(), plain.path());
        assert!(first
            .query_pairs()
            .any(|(k, v)| k == "existing" && v == "1"));
        assert!(first.query_pairs().any(|(k, _)| k == "_pred_cache_refresh"));
        assert_ne!(first, second);
    }
    #[test]
    fn cache_age_policy_keeps_metadata_and_rejects_stale_quotes() {
        use reqwest::header::HeaderValue;
        let age =
            |v: &'static str, max| validate_cache_age(Some(&HeaderValue::from_static(v)), max);
        assert!(validate_cache_age(None, 0).is_ok());
        assert!(age("30", 120).is_ok());
        assert!(age("2", 2).is_ok());
        assert!(age("3", 2).is_err());
        assert!(age("1", 0).is_err());
        assert!(age("121", 120).is_err());
        assert!(age("unknown", 120).is_err());
    }
    #[test]
    fn catalog_keeps_distinct_alternate_polymarket_slugs() {
        let start = START / 900 * 900;
        let mut a = poly_market(&p("btc", start, start + 900, 100_000.25), start + 1).unwrap();
        a.id = "cpc-btc".into();
        let mut b = a.clone();
        b.id = "cpcbtc-btc".into();
        let mut eth = poly_market(&p("eth", start, start + 900, 100_000.25), start + 1).unwrap();
        eth.id = "eth".into();
        let selected = select_current(vec![a.clone(), a, b, eth]);
        assert_eq!(selected.len(), 3);
        assert_eq!(selected.iter().filter(|m| m.asset == Asset::Btc).count(), 2);
    }
    #[test]
    fn asymmetric_funding_and_exit_fees() {
        let a = [Level {
            price: 200_000,
            qty: 100,
        }];
        let b = [Level {
            price: 650_000,
            qty: 100,
        }];
        let e = optimize_with_caps(
            &a,
            &b,
            Venue::Kalshi,
            Venue::Poly,
            1000,
            10 * ONE,
            10_000,
            ONE,
            9 * ONE,
        )
        .unwrap();
        assert!(e.yes_cost + e.yes_fee + e.buffer / 2 <= ONE);
        assert!(e.no_cost + e.no_fee + e.buffer - e.buffer / 2 <= 9 * ONE);
        assert!(exit_proceeds(&a, 1, Venue::Kalshi, 1000).unwrap() < 800_000);
        assert_eq!(exit_proceeds(&a, 101, Venue::Kalshi, 1000), None);
    }
    #[test]
    fn rounds_fee_once_per_leg_across_levels() {
        let levels = [
            Level {
                price: 100_000,
                qty: 1,
            },
            Level {
                price: 110_000,
                qty: 1,
            },
        ];
        // At 0.10 and 0.11 with Kalshi coef 70_000/1e6 and mult 1000:
        // raw fees are 0.0063 + 0.006853 = 0.013153 -> ceil to $0.02 (not $0.01 + $0.01 -> still 0.02 here)
        // Use 3 tiny levels at 0.02: 3 * 0.07 * 0.02 * 0.98 = 0.004116 -> ceil once to $0.01 (per-level would be $0.03).
        let tiny = [
            Level {
                price: 20_000,
                qty: 1,
            },
            Level {
                price: 20_000,
                qty: 1,
            },
            Level {
                price: 20_000,
                qty: 1,
            },
        ];
        let (cost, fee) = leg(&tiny, 3, Venue::Kalshi.coefficient(), 1000).unwrap();
        assert_eq!(cost, 60_000);
        assert_eq!(fee, 10_000);
        let (_, fee2) = leg(&levels, 2, Venue::Kalshi.coefficient(), 1000).unwrap();
        assert_eq!(fee2, 20_000);
    }
}
