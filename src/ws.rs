use crate::bonding::SpotVolTracker;
use crate::markets::{Asset, Book, Level, Venue, ONE};
use anyhow::{anyhow, ensure, Context, Result};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, Notify};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, http::HeaderValue, Message};

const COINBASE_WS_URL: &str = "wss://ws-feed.exchange.coinbase.com";
const KALSHI_WS_URL: &str = "wss://external-api-ws.kalshi.com/trade-api/ws/v2";
const KALSHI_WS_PATH: &str = "/trade-api/ws/v2";
const POLY_WS_URL: &str = "wss://api.polymarket.us/v1/ws/markets";
const POLY_WS_PATH: &str = "/v1/ws/markets";
pub const KEYS_FILE: &str = "ws-keys.json";

#[derive(Clone, Default)]
struct KalshiLadder {
    // Stored in centi-contracts (x100) so fixed-point delta_fp updates never drift.
    yes_bids: BTreeMap<u64, u64>,
    no_bids: BTreeMap<u64, u64>,
    updated: Option<Instant>,
}

impl KalshiLadder {
    fn to_book(&self) -> Option<Book> {
        let received = self.updated?;
        // A NO bid at p is a YES ask at (ONE - p); a YES bid at p is a NO ask at (ONE - p).
        let mut yes: Vec<Level> = self
            .no_bids
            .iter()
            .filter_map(|(&p, &q_fp)| {
                let qty = q_fp / 100;
                (p > 0 && p < ONE && qty > 0).then_some(Level {
                    price: ONE - p,
                    qty: qty.min(100_000),
                })
            })
            .collect();
        yes.sort_by_key(|l| l.price);

        let mut no: Vec<Level> = self
            .yes_bids
            .iter()
            .filter_map(|(&p, &q_fp)| {
                let qty = q_fp / 100;
                (p > 0 && p < ONE && qty > 0).then_some(Level {
                    price: ONE - p,
                    qty: qty.min(100_000),
                })
            })
            .collect();
        no.sort_by_key(|l| l.price);

        // Safety invariant: a single-venue binary book cannot be crossed (yes_ask + no_ask < $1).
        if let (Some(y), Some(n)) = (yes.first(), no.first()) {
            if y.price.saturating_add(n.price) < ONE {
                return None;
            }
        }

        Some(Book {
            yes,
            no,
            elapsed: 0,
            received,
            server_time: None,
        })
    }
}

#[derive(Clone, Default)]
struct StoredKeys {
    kalshi_api_key: Option<String>,
    kalshi_private_key_pem: Option<String>,
    poly_us_api_key: Option<String>,
    poly_us_api_secret: Option<String>,
}

fn clean_opt(v: Option<&str>) -> Option<String> {
    v.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn read_keys_file(path: &Path) -> StoredKeys {
    let Ok(raw) = fs::read_to_string(path) else {
        return StoredKeys::default();
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else {
        return StoredKeys::default();
    };
    StoredKeys {
        kalshi_api_key: clean_opt(v.get("kalshi_api_key").and_then(Value::as_str)),
        kalshi_private_key_pem: clean_opt(v.get("kalshi_private_key_pem").and_then(Value::as_str)),
        poly_us_api_key: clean_opt(v.get("poly_us_api_key").and_then(Value::as_str)),
        poly_us_api_secret: clean_opt(v.get("poly_us_api_secret").and_then(Value::as_str)),
    }
}

fn write_keys_file(path: &Path, keys: &StoredKeys) -> Result<()> {
    let empty = keys.kalshi_api_key.is_none()
        && keys.kalshi_private_key_pem.is_none()
        && keys.poly_us_api_key.is_none()
        && keys.poly_us_api_secret.is_none();
    if empty {
        if path.exists() {
            let _ = fs::remove_file(path);
        }
        return Ok(());
    }
    let payload = json!({
        "kalshi_api_key": keys.kalshi_api_key,
        "kalshi_private_key_pem": keys.kalshi_private_key_pem,
        "poly_us_api_key": keys.poly_us_api_key,
        "poly_us_api_secret": keys.poly_us_api_secret,
    });
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_string_pretty(&payload)?)
        .context("failed to write temporary ws-keys file")?;
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(&tmp, path).context("failed to save ws-keys.json")?;
    Ok(())
}

fn mask_key(key: &str) -> String {
    let t = key.trim();
    let chars: Vec<char> = t.chars().collect();
    if chars.len() <= 8 {
        return "••••".to_owned();
    }
    let prefix: String = chars[..4].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}…{suffix}")
}

#[derive(Default)]
struct Prints {
    events: std::collections::VecDeque<Value>,
    dropped: u64,
}
impl Prints {
    fn add(&mut self, venue: &str, id: &str, trade: &Value) {
        if self.events.len() >= 512 {
            self.events.pop_front();
            self.dropped += 1;
        }
        self.events.push_back(
            json!({"venue":venue,"market_id":id,"received_ms":unix_ms() as u64,"trade":trade}),
        );
    }
    fn take(&mut self) -> Value {
        json!({"dropped":std::mem::take(&mut self.dropped),"events":std::mem::take(&mut self.events)})
    }
}
struct WsState {
    prints: Prints,
    spots: HashMap<Asset, (f64, String, Instant)>,
    vol: SpotVolTracker,
    proxy: crate::risk::Proxy,
    kalshi_books: HashMap<String, KalshiLadder>,
    kalshi_wanted: HashSet<String>,
    poly_books: HashMap<String, Book>,
    poly_wanted: HashMap<String, Instant>,
    kalshi_creds: Option<(String, String)>,
    poly_creds: Option<(String, String)>,
    kalshi_gen: u64,
    poly_gen: u64,
    coinbase_connected: bool,
    kalshi_connected: bool,
    poly_connected: bool,
    poly_last_rx: Option<Instant>,
    kalshi_error: Option<String>,
    poly_error: Option<String>,
    ws_disabled: bool,
}

impl WsState {
    fn accept_spot(&mut self, asset: Asset, price: f64, stamp: String, received: Instant) -> bool {
        let Some(ts) = crate::utc_seconds(&stamp) else {
            return false;
        };
        if !price.is_finite()
            || price <= 0.0
            || !crate::source_fresh_within(&stamp, 3000)
            || ts > crate::now()
            || self.spots.get(&asset).is_some_and(|(_, old, _)| {
                crate::source_millis(old) >= crate::source_millis(&stamp)
            })
        {
            return false;
        }
        self.vol.record(asset, ts, price);
        self.proxy.record(asset, ts, price);
        self.spots.insert(asset, (price, stamp, received));
        true
    }
}
impl Default for WsState {
    fn default() -> Self {
        Self {
            prints: Default::default(),
            spots: HashMap::new(),
            vol: SpotVolTracker::default(),
            proxy: Default::default(),
            kalshi_books: HashMap::new(),
            kalshi_wanted: HashSet::new(),
            poly_books: HashMap::new(),
            poly_wanted: HashMap::new(),
            kalshi_creds: None,
            poly_creds: None,
            kalshi_gen: 0,
            poly_gen: 0,
            coinbase_connected: false,
            kalshi_connected: false,
            poly_connected: false,
            poly_last_rx: None,
            kalshi_error: None,
            poly_error: None,
            ws_disabled: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct WsBookUpdate {
    pub venue: Venue,
    pub market_id: String,
    pub book: Book,
    pub ts_ms: u64,
}

#[derive(Clone, Debug)]
pub struct WsSpotUpdate {
    pub asset: Asset,
    pub price: f64,
    pub exchange_time: String,
    pub ts_ms: u64,
    pub last_size: Option<f64>,
    pub trade_side_buy: Option<bool>,
    pub best_bid_size: Option<f64>,
    pub best_ask_size: Option<f64>,
}

pub struct WsHub {
    state: Arc<Mutex<WsState>>,
    kalshi_notify: Arc<Notify>,
    poly_notify: Arc<Notify>,
    book_tx: broadcast::Sender<WsBookUpdate>,
    spot_tx: broadcast::Sender<WsSpotUpdate>,
}

impl WsHub {
    pub fn start() -> Arc<Self> {
        let ws_disabled = env::var("PRED_DISABLE_WS").is_ok_and(|v| v == "1");
        let saved = read_keys_file(Path::new(KEYS_FILE));
        let kalshi_creds = match (saved.kalshi_api_key, saved.kalshi_private_key_pem) {
            (Some(k), Some(p)) => Some((k, p)),
            _ => load_kalshi_env_creds(),
        };
        let poly_creds = match (saved.poly_us_api_key, saved.poly_us_api_secret) {
            (Some(k), Some(s)) => Some((k, s)),
            _ => load_poly_env_creds(),
        };

        let mut init = WsState::default();
        init.ws_disabled = ws_disabled;
        init.kalshi_creds = kalshi_creds;
        init.poly_creds = poly_creds;

        let (book_tx, _) = broadcast::channel(2048);
        let (spot_tx, _) = broadcast::channel(2048);
        let hub = Arc::new(Self {
            state: Arc::new(Mutex::new(init)),
            kalshi_notify: Arc::new(Notify::new()),
            poly_notify: Arc::new(Notify::new()),
            book_tx,
            spot_tx,
        });

        // Only spawn background tasks if a Tokio runtime is active (safe in sync unit tests).
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            if !ws_disabled {
                let st = Arc::clone(&hub.state);
                let tx_s = hub.spot_tx.clone();
                handle.spawn(async move { run_coinbase_ws(st, tx_s).await });

                let st_k = Arc::clone(&hub.state);
                let notify_k = Arc::clone(&hub.kalshi_notify);
                let tx_k = hub.book_tx.clone();
                handle.spawn(async move { run_kalshi_ws(st_k, notify_k, tx_k).await });

                let st_p = Arc::clone(&hub.state);
                let notify_p = Arc::clone(&hub.poly_notify);
                let tx_p = hub.book_tx.clone();
                handle.spawn(async move { run_poly_ws(st_p, notify_p, tx_p).await });
            }
        }

        hub
    }

    pub fn subscribe_book_updates(&self) -> broadcast::Receiver<WsBookUpdate> {
        self.book_tx.subscribe()
    }

    pub fn subscribe_spot_updates(&self) -> broadcast::Receiver<WsSpotUpdate> {
        self.spot_tx.subscribe()
    }

    pub fn set_kalshi_keys(&self, api_key: &str, private_key_pem: &str) -> Result<()> {
        let key = api_key.trim();
        let pem = private_key_pem.trim();
        ensure!(!key.is_empty(), "Kalshi API Key ID is required");
        ensure!(!pem.is_empty(), "Kalshi Private Key PEM is required");
        // Validate PEM + signing immediately before saving.
        sign_kalshi_ws(pem, unix_ms(), KALSHI_WS_PATH)
            .context("Invalid Kalshi private key (paste full Ed25519 or RSA PEM block)")?;

        let mut stored = read_keys_file(Path::new(KEYS_FILE));
        stored.kalshi_api_key = Some(key.to_owned());
        stored.kalshi_private_key_pem = Some(pem.to_owned());
        write_keys_file(Path::new(KEYS_FILE), &stored)?;

        {
            let mut g = self.state.lock().unwrap();
            g.kalshi_creds = Some((key.to_owned(), pem.to_owned()));
            g.kalshi_gen = g.kalshi_gen.wrapping_add(1);
            g.kalshi_connected = false;
            g.kalshi_books.clear();
            g.kalshi_error = None;
        }
        self.kalshi_notify.notify_one();
        Ok(())
    }

    pub fn clear_kalshi_keys(&self) -> Result<()> {
        let mut stored = read_keys_file(Path::new(KEYS_FILE));
        stored.kalshi_api_key = None;
        stored.kalshi_private_key_pem = None;
        write_keys_file(Path::new(KEYS_FILE), &stored)?;

        {
            let mut g = self.state.lock().unwrap();
            g.kalshi_creds = None;
            g.kalshi_gen = g.kalshi_gen.wrapping_add(1);
            g.kalshi_connected = false;
            g.kalshi_books.clear();
            g.kalshi_error = None;
        }
        self.kalshi_notify.notify_one();
        Ok(())
    }

    pub fn set_poly_keys(&self, api_key: &str, api_secret: &str) -> Result<()> {
        let key = api_key.trim();
        let secret = api_secret.trim();
        ensure!(!key.is_empty(), "Polymarket US API Key ID is required");
        ensure!(!secret.is_empty(), "Polymarket US Secret Key is required");
        // Validate base64 Ed25519 secret immediately before saving.
        sign_poly_ws(secret, unix_ms(), POLY_WS_PATH)
            .context("Invalid Polymarket US secret key (expected base64 Ed25519 secret)")?;

        let mut stored = read_keys_file(Path::new(KEYS_FILE));
        stored.poly_us_api_key = Some(key.to_owned());
        stored.poly_us_api_secret = Some(secret.to_owned());
        write_keys_file(Path::new(KEYS_FILE), &stored)?;

        {
            let mut g = self.state.lock().unwrap();
            g.poly_creds = Some((key.to_owned(), secret.to_owned()));
            g.poly_gen = g.poly_gen.wrapping_add(1);
            g.poly_connected = false;
            g.poly_books.clear();
            g.poly_error = None;
        }
        self.poly_notify.notify_one();
        Ok(())
    }

    pub fn clear_poly_keys(&self) -> Result<()> {
        let mut stored = read_keys_file(Path::new(KEYS_FILE));
        stored.poly_us_api_key = None;
        stored.poly_us_api_secret = None;
        write_keys_file(Path::new(KEYS_FILE), &stored)?;

        {
            let mut g = self.state.lock().unwrap();
            g.poly_creds = None;
            g.poly_gen = g.poly_gen.wrapping_add(1);
            g.poly_connected = false;
            g.poly_books.clear();
            g.poly_error = None;
        }
        self.poly_notify.notify_one();
        Ok(())
    }

    pub fn record_spot(&self, asset: Asset, price: f64, stamp: String, received: Instant) {
        self.state
            .lock()
            .unwrap()
            .accept_spot(asset, price, stamp, received);
    }

    pub fn fresh_spots(&self) -> HashMap<Asset, (f64, String, Instant)> {
        let g = self.state.lock().unwrap();
        g.spots
            .iter()
            .filter(|(&a, (_, stamp, recv))| {
                recv.elapsed() <= crate::spot_fresh_duration(a)
                    && crate::spot_source_fresh(a, stamp)
            })
            .map(|(&a, v)| (a, v.clone()))
            .collect()
    }

    pub fn drain_prints(&self) -> Value {
        self.state.lock().unwrap().prints.take()
    }
    pub fn projected(&self, asset: Asset, end: u64, at: u64, spot: f64) -> Option<f64> {
        self.state
            .lock()
            .unwrap()
            .proxy
            .projected(asset, end, at, spot)
    }
    pub fn sigma_1m_bps(&self, asset: Asset) -> Option<f64> {
        self.state.lock().unwrap().vol.sigma_1m_bps(asset)
    }

    pub fn get_book(&self, venue: Venue, id: &str) -> Option<Book> {
        match venue {
            Venue::Kalshi => {
                let mut g = self.state.lock().unwrap();
                if g.kalshi_creds.is_none() || g.ws_disabled {
                    return None;
                }
                let inserted = g.kalshi_wanted.insert(id.to_owned());
                if g.kalshi_wanted.len() > 64 {
                    g.kalshi_wanted.retain(|k| k == id);
                }
                let book = if g.kalshi_connected {
                    g.kalshi_books
                        .get(id)
                        .and_then(KalshiLadder::to_book)
                        .filter(|b| b.received.elapsed() <= Duration::from_secs(5))
                } else {
                    None
                };
                drop(g);
                if inserted {
                    self.kalshi_notify.notify_one();
                }
                book
            }
            Venue::Poly => {
                let mut g = self.state.lock().unwrap();
                if g.poly_creds.is_none() || g.ws_disabled {
                    return None;
                }
                let now_inst = Instant::now();
                let inserted = g.poly_wanted.insert(id.to_owned(), now_inst).is_none();
                let before_len = g.poly_wanted.len();
                g.poly_wanted
                    .retain(|_, last| now_inst.duration_since(*last) <= Duration::from_secs(240));
                while g.poly_wanted.len() > 48 {
                    let Some(oldest) = g
                        .poly_wanted
                        .iter()
                        .min_by_key(|(_, last)| **last)
                        .map(|(k, _)| k.clone())
                    else {
                        break;
                    };
                    g.poly_wanted.remove(&oldest);
                }
                let pruned = g.poly_wanted.len() < before_len;
                let poly_alive = g.poly_connected
                    && g.poly_last_rx
                        .is_some_and(|t| t.elapsed() <= Duration::from_secs(60));
                let book = if poly_alive {
                    g.poly_books
                        .get(id)
                        .cloned()
                        .filter(|b| {
                            b.received.elapsed() <= Duration::from_secs(15)
                                && b.server_time
                                    .as_deref()
                                    .is_some_and(crate::ws_book_source_fresh)
                        })
                        .map(|mut b| {
                            // Keep real exchange server_time intact (arb_fresh_book still enforces 2.5s),
                            // while marking local observation time fresh from the live connected WS.
                            b.received = Instant::now();
                            b
                        })
                } else {
                    None
                };
                drop(g);
                if inserted || pruned {
                    self.poly_notify.notify_one();
                }
                book
            }
        }
    }

    pub fn status_summary(&self) -> Value {
        let g = self.state.lock().unwrap();
        let coinbase_status = if g.ws_disabled {
            "disabled"
        } else if g.coinbase_connected {
            "connected"
        } else {
            "connecting"
        };
        let kalshi_status = if g.ws_disabled {
            "disabled"
        } else if g.kalshi_creds.is_none() {
            "rest_fallback"
        } else if g.kalshi_connected {
            "connected"
        } else if let Some(err) = g.kalshi_error.as_deref() {
            if is_ws_auth_error(err) {
                "auth_error"
            } else {
                "reconnecting"
            }
        } else {
            "connecting"
        };
        let poly_status = if g.ws_disabled {
            "disabled"
        } else if g.poly_creds.is_none() {
            "rest_fallback"
        } else if g.poly_connected {
            "connected"
        } else if let Some(err) = g.poly_error.as_deref() {
            if is_ws_auth_error(err) {
                "auth_error"
            } else {
                "reconnecting"
            }
        } else {
            "connecting"
        };
        json!({
            "coinbase_ws": coinbase_status,
            "kalshi_ws": kalshi_status,
            "kalshi_configured": g.kalshi_creds.is_some(),
            "kalshi_key_hint": g.kalshi_creds.as_ref().map(|(k, _)| mask_key(k)),
            "kalshi_error": g.kalshi_error,
            "poly_ws": poly_status,
            "poly_configured": g.poly_creds.is_some(),
            "poly_key_hint": g.poly_creds.as_ref().map(|(k, _)| mask_key(k)),
            "poly_error": g.poly_error,
        })
    }
}

fn is_ws_auth_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("401")
        || lower.contains("403")
        || lower.contains("unauthorized")
        || lower.contains("forbidden")
        || lower.contains("auth")
        || lower.contains("signature")
        || lower.contains("invalid key")
        || lower.contains("pem")
        || lower.contains("base64")
}

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn load_kalshi_env_creds() -> Option<(String, String)> {
    let key = env::var("KALSHI_API_KEY")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())?;
    let pem = env::var("KALSHI_PRIVATE_KEY_PEM")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            let path = env::var("KALSHI_PRIVATE_KEY_PATH").ok()?;
            fs::read_to_string(path.trim()).ok()
        })?;
    Some((key, pem))
}

fn load_poly_env_creds() -> Option<(String, String)> {
    let key = env::var("POLY_US_API_KEY")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())?;
    let secret = env::var("POLY_US_API_SECRET")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())?;
    Some((key, secret))
}

struct CoinbaseTick {
    asset: Asset,
    price: f64,
    time: String,
    last_size: Option<f64>,
    trade_side_buy: Option<bool>,
    best_bid_size: Option<f64>,
    best_ask_size: Option<f64>,
}

fn parse_pos_f64(v: &Value, key: &str) -> Option<f64> {
    v.get(key)
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|x| x.is_finite() && *x > 0.0)
}

fn parse_coinbase_ticker(v: &Value) -> Option<CoinbaseTick> {
    if v.get("type").and_then(Value::as_str) != Some("ticker") {
        return None;
    }
    let prod = v.get("product_id").and_then(Value::as_str)?;
    let (sym, quote) = prod.split_once('-')?;
    if !quote.eq_ignore_ascii_case("USD") {
        return None;
    }
    let asset = Asset::from_name(sym)?;
    let price = parse_pos_f64(v, "price")?;
    let time = v.get("time").and_then(Value::as_str)?.to_owned();
    let last_size = parse_pos_f64(v, "last_size");
    let trade_side_buy = v.get("side").and_then(Value::as_str).and_then(|s| {
        if s.eq_ignore_ascii_case("buy") {
            Some(true)
        } else if s.eq_ignore_ascii_case("sell") {
            Some(false)
        } else {
            None
        }
    });
    let best_bid_size = parse_pos_f64(v, "best_bid_size");
    let best_ask_size = parse_pos_f64(v, "best_ask_size");
    Some(CoinbaseTick {
        asset,
        price,
        time,
        last_size,
        trade_side_buy,
        best_bid_size,
        best_ask_size,
    })
}

async fn run_coinbase_ws(
    state: Arc<Mutex<WsState>>,
    spot_tx: broadcast::Sender<WsSpotUpdate>,
) {
    let mut backoff = Duration::from_secs(1);
    loop {
        match tokio_tungstenite::connect_async(COINBASE_WS_URL).await {
            Ok((mut ws, _)) => {
                backoff = Duration::from_secs(1);
                let sub = json!({
                    "type": "subscribe",
                    "product_ids": [
                        "BTC-USD",
                        "ETH-USD",
                        "SOL-USD",
                        "HYPE-USD",
                        "XRP-USD",
                        "DOGE-USD",
                        "ZEC-USD"
                    ],
                    "channels": ["ticker", "heartbeat"],
                });
                if ws.send(Message::Text(sub.to_string())).await.is_ok() {
                    state.lock().unwrap().coinbase_connected = true;
                    let mut last_rx = Instant::now();
                    let mut ping_tick = tokio::time::interval(Duration::from_secs(25));
                    ping_tick.tick().await;
                    loop {
                        tokio::select! {
                            _ = ping_tick.tick() => {
                                if last_rx.elapsed() > Duration::from_secs(45) {
                                    let _ = ws.close(None).await;
                                    break;
                                }
                                if ws.send(Message::Ping(Vec::new())).await.is_err() {
                                    break;
                                }
                            }
                            msg = ws.next() => {
                                match msg {
                                    Some(Ok(Message::Text(txt))) => {
                                        last_rx = Instant::now();
                                        if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                                            if let Some(tick) = parse_coinbase_ticker(&v) {
                                                {
                                                    let mut g = state.lock().unwrap();
                                                    if !g.accept_spot(tick.asset, tick.price, tick.time.clone(), Instant::now()) { continue; }
                                                }
                                                let _ = spot_tx.send(WsSpotUpdate {
                                                    asset: tick.asset,
                                                    price: tick.price,
                                                    exchange_time: tick.time,
                                                    ts_ms: unix_ms() as u64,
                                                    last_size: tick.last_size,
                                                    trade_side_buy: tick.trade_side_buy,
                                                    best_bid_size: tick.best_bid_size,
                                                    best_ask_size: tick.best_ask_size,
                                                });
                                            }
                                        }
                                    }
                                    Some(Ok(Message::Pong(_))) => {
                                        last_rx = Instant::now();
                                    }
                                    Some(Ok(Message::Ping(payload))) => {
                                        last_rx = Instant::now();
                                        if ws.send(Message::Pong(payload)).await.is_err() {
                                            break;
                                        }
                                    }
                                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                state.lock().unwrap().coinbase_connected = false;
            }
            Err(_) => {
                state.lock().unwrap().coinbase_connected = false;
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(15));
    }
}

/// Extracts a 32-byte Ed25519 private seed from an RFC 8410 PKCS#8 PEM block if present.
fn extract_ed25519_seed_from_pem(pem: &str) -> Option<[u8; 32]> {
    let mut b64 = String::new();
    let mut inside = false;
    for line in pem.lines() {
        let l = line.trim();
        if l.starts_with("-----BEGIN") && l.contains("PRIVATE KEY") {
            inside = true;
            continue;
        }
        if l.starts_with("-----END") {
            break;
        }
        if inside {
            b64.push_str(l);
        }
    }
    if b64.is_empty() {
        return None;
    }
    let der = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    // RFC 8410 Ed25519 OID (1.3.101.112) + OCTET STRING wrapping 32-byte seed.
    const MARKER: [u8; 9] = [0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20];
    let pos = der.windows(MARKER.len()).position(|w| w == MARKER)?;
    let start = pos + MARKER.len();
    if der.len() < start + 32 {
        return None;
    }
    let mut seed = [0u8; 32];
    seed.copy_from_slice(&der[start..start + 32]);
    Some(seed)
}

fn sign_kalshi_ws(pem: &str, ts_ms: u128, path: &str) -> Result<String> {
    let msg = format!("{ts_ms}GET{path}");

    // 1. Try Ed25519 PKCS#8 PEM (Kalshi's default key type).
    if let Some(seed) = extract_ed25519_seed_from_pem(pem) {
        use ed25519_dalek::{Signer, SigningKey};
        let key = SigningKey::from_bytes(&seed);
        let sig = key.sign(msg.as_bytes()).to_bytes();
        return Ok(base64::engine::general_purpose::STANDARD.encode(sig));
    }

    // 2. Fallback to RSA PKCS#8 or PKCS#1 PEM (RSA-PSS with SHA-256).
    use rsa::pkcs1::DecodeRsaPrivateKey;
    use rsa::pkcs8::DecodePrivateKey;
    use rsa::pss::Pss;
    use rsa::RsaPrivateKey;
    use sha2::{Digest, Sha256};

    let key = RsaPrivateKey::from_pkcs8_pem(pem)
        .or_else(|_| RsaPrivateKey::from_pkcs1_pem(pem))
        .context("failed to parse Kalshi Ed25519 or RSA private key PEM")?;
    let digest = Sha256::digest(msg.as_bytes());
    let sig = key
        .sign_with_rng(&mut rand::thread_rng(), Pss::new::<Sha256>(), &digest)
        .context("failed to sign Kalshi WebSocket handshake")?;
    Ok(base64::engine::general_purpose::STANDARD.encode(sig))
}

fn parse_kalshi_price_micro(v: &Value) -> Option<u64> {
    if let Some(s) = v.as_str() {
        let (a, b) = s.split_once('.').unwrap_or((s, ""));
        let w = a.parse::<u64>().ok()?.checked_mul(ONE)?;
        let frac = if b.is_empty() {
            0
        } else {
            let mut scaled = b.chars().take(6).collect::<String>();
            while scaled.len() < 6 {
                scaled.push('0');
            }
            scaled.parse::<u64>().ok()?
        };
        w.checked_add(frac)
    } else if let Some(cents) = v.as_u64() {
        // Integer cents (1..=99) -> micro-dollars
        cents.checked_mul(10_000)
    } else if let Some(f) = v.as_f64() {
        if f.is_finite() && f > 0.0 && f < 1.0 {
            Some((f * ONE as f64).round() as u64)
        } else if f.is_finite() && (1.0..=99.0).contains(&f) {
            Some((f * 10_000.0).round() as u64)
        } else {
            None
        }
    } else {
        None
    }
}

/// Parses a Kalshi contract quantity or delta into centi-contracts (x100) for exact fp arithmetic.
fn parse_kalshi_qty_fp(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        n.checked_mul(100)
    } else if let Some(s) = v.as_str() {
        s.trim()
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .map(|f| (f * 100.0).round() as i64)
    } else {
        v.as_f64()
            .filter(|f| f.is_finite())
            .map(|f| (f * 100.0).round() as i64)
    }
}

fn apply_kalshi_ws_message(books: &mut HashMap<String, KalshiLadder>, v: &Value) -> Option<String> {
    let msg_type = v.get("type").and_then(Value::as_str)?;
    let msg = v.get("msg")?;
    let ticker = msg.get("market_ticker").and_then(Value::as_str)?;
    match msg_type {
        "orderbook_snapshot" => {
            let mut ladder = KalshiLadder::default();
            let load_side = |keys: &[&str], target: &mut BTreeMap<u64, u64>| {
                for key in keys {
                    if let Some(arr) = msg.get(*key).and_then(Value::as_array) {
                        for row in arr {
                            let Some(p) = row.get(0).and_then(parse_kalshi_price_micro) else {
                                continue;
                            };
                            let Some(q) = row.get(1).and_then(parse_kalshi_qty_fp) else {
                                continue;
                            };
                            if p > 0 && p < ONE && q > 0 {
                                target.insert(p, q as u64);
                            }
                        }
                        break;
                    }
                }
            };
            load_side(
                &["yes_dollars_fp", "yes_dollars", "yes"],
                &mut ladder.yes_bids,
            );
            load_side(&["no_dollars_fp", "no_dollars", "no"], &mut ladder.no_bids);
            ladder.updated = Some(Instant::now());
            books.insert(ticker.to_owned(), ladder);
            Some(ticker.to_owned())
        }
        "orderbook_delta" => {
            let ladder = books.get_mut(ticker)?;
            let side = msg.get("side").and_then(Value::as_str).unwrap_or("");
            let price = msg
                .get("price_dollars")
                .or_else(|| msg.get("price"))
                .and_then(parse_kalshi_price_micro);
            let delta = msg
                .get("delta_fp")
                .or_else(|| msg.get("delta"))
                .and_then(parse_kalshi_qty_fp);
            if let (Some(p), Some(d)) = (price, delta) {
                let map = if side.eq_ignore_ascii_case("yes") {
                    &mut ladder.yes_bids
                } else if side.eq_ignore_ascii_case("no") {
                    &mut ladder.no_bids
                } else {
                    return None;
                };
                let cur = *map.get(&p).unwrap_or(&0) as i64;
                let next = cur + d;
                if next <= 0 {
                    map.remove(&p);
                } else {
                    map.insert(p, next as u64);
                }
                ladder.updated = Some(Instant::now());
                return Some(ticker.to_owned());
            }
            None
        }
        _ => None,
    }
}

fn check_kalshi_seq(seq_by_sid: &mut HashMap<u64, u64>, v: &Value) -> Result<(), (u64, u64, u64)> {
    if let (Some(sid), Some(seq)) = (
        v.get("sid").and_then(|x| x.as_u64()),
        v.get("seq").and_then(|x| x.as_u64()),
    ) {
        if let Some(prev) = seq_by_sid.insert(sid, seq) {
            if seq != prev.saturating_add(1) {
                return Err((sid, prev, seq));
            }
        }
    }
    Ok(())
}

fn short_ws_err(err: &impl std::fmt::Display) -> String {
    let s = err.to_string();
    if s.len() > 100 {
        format!("{}…", &s[..100])
    } else {
        s
    }
}

async fn run_kalshi_ws(
    state: Arc<Mutex<WsState>>,
    notify: Arc<Notify>,
    book_tx: broadcast::Sender<WsBookUpdate>,
) {
    let mut backoff = Duration::from_secs(1);
    let mut sub_id: u64 = 1;
    loop {
        let (creds, gen) = {
            let g = state.lock().unwrap();
            (g.kalshi_creds.clone(), g.kalshi_gen)
        };
        let Some((key_id, pem)) = creds else {
            notify.notified().await;
            backoff = Duration::from_secs(1);
            continue;
        };

        let ts = unix_ms();
        let req = sign_kalshi_ws(&pem, ts, KALSHI_WS_PATH).and_then(|sig| {
            let mut r = KALSHI_WS_URL.into_client_request()?;
            let h = r.headers_mut();
            h.insert("KALSHI-ACCESS-KEY", HeaderValue::from_str(&key_id)?);
            h.insert(
                "KALSHI-ACCESS-TIMESTAMP",
                HeaderValue::from_str(&ts.to_string())?,
            );
            h.insert("KALSHI-ACCESS-SIGNATURE", HeaderValue::from_str(&sig)?);
            Ok(r)
        });
        let req = match req {
            Ok(r) => r,
            Err(e) => {
                {
                    let mut g = state.lock().unwrap();
                    g.kalshi_connected = false;
                    g.kalshi_error = Some(short_ws_err(&e));
                }
                tokio::select! {
                    _ = notify.notified() => { backoff = Duration::from_secs(1); }
                    _ = tokio::time::sleep(Duration::from_secs(15)) => {}
                }
                continue;
            }
        };

        match tokio_tungstenite::connect_async(req).await {
            Ok((mut ws, _)) => {
                backoff = Duration::from_secs(1);
                let mut subscribed: HashSet<String> = HashSet::new();
                let mut seq_by_sid: HashMap<u64, u64> = HashMap::new();
                {
                    let mut g = state.lock().unwrap();
                    g.kalshi_connected = true;
                    g.kalshi_error = None;
                }

                loop {
                    let (cur_gen, pending): (u64, Vec<String>) = {
                        let g = state.lock().unwrap();
                        (
                            g.kalshi_gen,
                            g.kalshi_wanted
                                .iter()
                                .filter(|t| !subscribed.contains(*t))
                                .cloned()
                                .collect(),
                        )
                    };
                    if cur_gen != gen {
                        let _ = ws.close(None).await;
                        break;
                    }
                    if !pending.is_empty() {
                        let cmd = json!({
                            "id": sub_id,
                            "cmd": "subscribe",
                            "params": {
                                "channels": ["orderbook_delta", "trade"],
                                "market_tickers": pending,
                            }
                        });
                        sub_id += 1;
                        if ws.send(Message::Text(cmd.to_string())).await.is_err() {
                            break;
                        }
                        for t in pending {
                            subscribed.insert(t);
                        }
                    }

                    tokio::select! {
                        _ = notify.notified() => {
                            if state.lock().unwrap().kalshi_gen != gen {
                                let _ = ws.close(None).await;
                                break;
                            }
                        }
                        msg = ws.next() => {
                            match msg {
                                Some(Ok(Message::Text(txt))) => {
                                    if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                                        if let Err((sid, prev, got)) = check_kalshi_seq(&mut seq_by_sid, &v) {
                                            {
                                                let mut g = state.lock().unwrap();
                                                g.kalshi_books.clear();
                                                g.kalshi_error = Some(format!(
                                                    "seq gap sid={sid} ({prev}->{got}); reconnecting"
                                                ));
                                            }
                                            let _ = ws.close(None).await;
                                            break;
                                        }
                                        if v["type"] == "trade" {
                                            if let Some(id) = v.pointer("/msg/market_ticker").and_then(Value::as_str).filter(|id| subscribed.contains(*id)) {
                                                state.lock().unwrap().prints.add("Kalshi", id, &v["msg"]);
                                            }
                                            continue;
                                        }
                                        let update = {
                                            let mut g = state.lock().unwrap();
                                            g.kalshi_error = None;
                                            apply_kalshi_ws_message(&mut g.kalshi_books, &v)
                                                .and_then(|ticker| {
                                                    g.kalshi_books
                                                        .get(&ticker)
                                                        .and_then(KalshiLadder::to_book)
                                                        .map(|book| (ticker, book))
                                                })
                                        };
                                        if let Some((market_id, book)) = update {
                                            let _ = book_tx.send(WsBookUpdate {
                                                venue: Venue::Kalshi,
                                                market_id,
                                                book,
                                                ts_ms: unix_ms() as u64,
                                            });
                                        }
                                    }
                                }
                                Some(Ok(Message::Ping(p))) => {
                                    if ws.send(Message::Pong(p)).await.is_err() {
                                        break;
                                    }
                                }
                                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                                _ => {}
                            }
                        }
                    }
                }
                {
                    let mut g = state.lock().unwrap();
                    g.kalshi_connected = false;
                    g.kalshi_books.clear();
                }
            }
            Err(e) => {
                let mut g = state.lock().unwrap();
                g.kalshi_connected = false;
                if g.kalshi_gen == gen {
                    g.kalshi_error = Some(short_ws_err(&e));
                }
            }
        }
        tokio::select! {
            _ = notify.notified() => { backoff = Duration::from_secs(1); }
            _ = tokio::time::sleep(backoff) => { backoff = (backoff * 2).min(Duration::from_secs(15)); }
        }
    }
}

fn sign_poly_ws(secret_b64: &str, ts_ms: u128, path: &str) -> Result<String> {
    use ed25519_dalek::{Signer, SigningKey};

    let raw = base64::engine::general_purpose::STANDARD
        .decode(secret_b64.trim())
        .context("failed to base64-decode POLY_US_API_SECRET")?;
    if raw.len() < 32 {
        return Err(anyhow!("POLY_US_API_SECRET decoded to fewer than 32 bytes"));
    }
    let mut seed = [0u8; 32];
    seed.copy_from_slice(&raw[..32]);
    let key = SigningKey::from_bytes(&seed);
    let msg = format!("{ts_ms}GET{path}");
    let sig = key.sign(msg.as_bytes()).to_bytes();
    Ok(base64::engine::general_purpose::STANDARD.encode(sig))
}

fn apply_poly_ws_message(books: &mut HashMap<String, Book>, v: &Value) -> Option<String> {
    let payload = if v.get("marketData").is_some() {
        v.clone()
    } else if v.get("marketSlug").is_some() {
        json!({ "marketData": v })
    } else {
        return None;
    };
    let slug = payload
        .pointer("/marketData/marketSlug")
        .and_then(Value::as_str)?;
    if let Ok((yes, no, server_time)) = crate::markets::parse_p(&payload, slug) {
        let Some(stamp) = server_time.filter(|t| crate::utc_seconds(t).is_some()) else {
            books.remove(slug);
            return None;
        };
        let server_time = Some(stamp);
        books.insert(
            slug.to_owned(),
            Book {
                yes,
                no,
                elapsed: 0,
                received: Instant::now(),
                server_time,
            },
        );
        return Some(slug.to_owned());
    }
    None
}

fn poly_subscribe_cmd(req_seq: u64, slugs: &[String]) -> Value {
    json!({
        "subscribe": {
            "requestId": format!("sub-{req_seq}"),
            "subscriptionType": "SUBSCRIPTION_TYPE_MARKET_DATA",
            "marketSlugs": slugs,
        }
    })
}

// Note: Polymarket US WS rejects `marketSlugs` unsubscribe frames with `invalid_message`.
// Stale slugs are pruned from local `poly_books` and the socket is recycled if > 64 slugs accumulate.

async fn run_poly_ws(
    state: Arc<Mutex<WsState>>,
    notify: Arc<Notify>,
    book_tx: broadcast::Sender<WsBookUpdate>,
) {
    let mut backoff = Duration::from_secs(1);
    let mut req_seq: u64 = 1;
    loop {
        let (creds, gen) = {
            let g = state.lock().unwrap();
            (g.poly_creds.clone(), g.poly_gen)
        };
        let Some((key_id, secret_b64)) = creds else {
            notify.notified().await;
            backoff = Duration::from_secs(1);
            continue;
        };

        let ts = unix_ms();
        let req = sign_poly_ws(&secret_b64, ts, POLY_WS_PATH).and_then(|sig| {
            let mut r = POLY_WS_URL.into_client_request()?;
            let h = r.headers_mut();
            h.insert("X-PM-Access-Key", HeaderValue::from_str(&key_id)?);
            h.insert("X-PM-Timestamp", HeaderValue::from_str(&ts.to_string())?);
            h.insert("X-PM-Signature", HeaderValue::from_str(&sig)?);
            Ok(r)
        });
        let req = match req {
            Ok(r) => r,
            Err(e) => {
                {
                    let mut g = state.lock().unwrap();
                    g.poly_connected = false;
                    g.poly_error = Some(short_ws_err(&e));
                }
                tokio::select! {
                    _ = notify.notified() => { backoff = Duration::from_secs(1); }
                    _ = tokio::time::sleep(Duration::from_secs(15)) => {}
                }
                continue;
            }
        };

        let mut immediate_reconnect = false;
        match tokio_tungstenite::connect_async(req).await {
            Ok((mut ws, _)) => {
                backoff = Duration::from_secs(1);
                let mut subscribed: HashSet<String> = HashSet::new();
                let mut last_rx = Instant::now();
                let mut last_data_rx = Instant::now();
                {
                    let mut g = state.lock().unwrap();
                    g.poly_connected = true;
                    g.poly_last_rx = Some(last_data_rx);
                    g.poly_error = None;
                }

                let mut disconnect_reason: Option<String> = None;
                let mut ping_tick = tokio::time::interval(Duration::from_secs(25));
                ping_tick.tick().await;

                loop {
                    let (cur_gen, pending, stale): (u64, Vec<String>, Vec<String>) = {
                        let mut g = state.lock().unwrap();
                        let now_inst = Instant::now();
                        g.poly_wanted.retain(|_, last| {
                            now_inst.duration_since(*last) <= Duration::from_secs(240)
                        });
                        let pending = g
                            .poly_wanted
                            .keys()
                            .filter(|s| !subscribed.contains(*s))
                            .cloned()
                            .collect();
                        let stale = subscribed
                            .iter()
                            .filter(|s| !g.poly_wanted.contains_key(*s))
                            .cloned()
                            .collect();
                        (g.poly_gen, pending, stale)
                    };
                    if cur_gen != gen {
                        let _ = ws.close(None).await;
                        break;
                    }
                    if !stale.is_empty() {
                        {
                            let mut g = state.lock().unwrap();
                            for s in &stale {
                                g.poly_books.remove(s);
                            }
                        }
                        // Active footprint is ~19 slugs (7x5m + 7x15m + 5x1h) and peaks at ~26-33
                        // across 5m/15m rollovers; only recycle once stale accumulation exceeds 36.
                        if subscribed.len() > 36 {
                            disconnect_reason =
                                Some("recycling socket to clear stale subscriptions".to_owned());
                            immediate_reconnect = true;
                            let _ = ws.close(None).await;
                            break;
                        }
                    }
                    if !pending.is_empty() {
                        let was_empty = subscribed.is_empty();
                        let cmd = poly_subscribe_cmd(req_seq, &pending);
                        req_seq += 1;
                        if let Err(e) = ws.send(Message::Text(cmd.to_string())).await {
                            disconnect_reason = Some(format!("sub send: {e}"));
                            break;
                        }
                        let mut trades = poly_subscribe_cmd(req_seq, &pending);
                        req_seq += 1;
                        trades["subscribe"]["subscriptionType"] = json!("SUBSCRIPTION_TYPE_TRADE");
                        if ws.send(Message::Text(trades.to_string())).await.is_err() {
                            break;
                        }
                        for s in pending {
                            subscribed.insert(s);
                        }
                        if was_empty {
                            last_data_rx = Instant::now();
                            state.lock().unwrap().poly_last_rx = Some(last_data_rx);
                        }
                    }

                    tokio::select! {
                        _ = notify.notified() => {
                            if state.lock().unwrap().poly_gen != gen {
                                let _ = ws.close(None).await;
                                break;
                            }
                        }
                        _ = ping_tick.tick() => {
                            if last_rx.elapsed() > Duration::from_secs(60) {
                                disconnect_reason = Some("idle timeout (no server frames > 60s)".to_owned());
                                let _ = ws.close(None).await;
                                break;
                            }
                            if !subscribed.is_empty() && last_data_rx.elapsed() > Duration::from_secs(45) {
                                disconnect_reason = Some("data stall (no marketData frames > 45s)".to_owned());
                                let _ = ws.close(None).await;
                                break;
                            }
                            if let Err(e) = ws.send(Message::Ping(Vec::new())).await {
                                disconnect_reason = Some(format!("ping failed: {e}"));
                                break;
                            }
                        }
                        msg = ws.next() => {
                            match msg {
                                Some(Ok(Message::Text(txt))) => {
                                    last_rx = Instant::now();
                                    let mut hit_sub_cap = false;
                                    let mut poly_update: Option<(String, Book)> = None;
                                    {
                                        let mut g = state.lock().unwrap();
                                        if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                                            if let Some(err_txt) = v.get("error").filter(|e| !e.is_null()) {
                                                let err_s = err_txt.to_string();
                                                if err_s.to_ascii_lowercase().contains("max subscriptions") {
                                                    hit_sub_cap = true;
                                                }
                                                g.poly_error = Some(err_s);
                                            }
                                            if let Some(trade) = v.get("trade").filter(|x| x.is_object()) {
                                                if let Some(id) = trade["marketSlug"].as_str().filter(|id| subscribed.contains(*id)) {
                                                    g.prints.add("Polymarket US", id, trade);
                                                }
                                            } else if let Some(slug) = apply_poly_ws_message(&mut g.poly_books, &v) {
                                                last_data_rx = last_rx;
                                                g.poly_last_rx = Some(last_data_rx);
                                                g.poly_error = None;
                                                if let Some(book) = g.poly_books.get(&slug).cloned() {
                                                    poly_update = Some((slug, book));
                                                }
                                            }
                                        }
                                    }
                                    if let Some((market_id, book)) = poly_update {
                                        let _ = book_tx.send(WsBookUpdate {
                                            venue: Venue::Poly,
                                            market_id,
                                            book,
                                            ts_ms: unix_ms() as u64,
                                        });
                                    }
                                    if hit_sub_cap {
                                        disconnect_reason = Some(
                                            "max subscriptions reached; recycling socket".to_owned(),
                                        );
                                        immediate_reconnect = true;
                                        let _ = ws.close(None).await;
                                        break;
                                    }
                                }
                                Some(Ok(Message::Pong(_))) => {
                                    last_rx = Instant::now();
                                }
                                Some(Ok(Message::Ping(p))) => {
                                    last_rx = Instant::now();
                                    if let Err(e) = ws.send(Message::Pong(p)).await {
                                        disconnect_reason = Some(format!("pong failed: {e}"));
                                        break;
                                    }
                                }
                                Some(Ok(Message::Close(frame))) => {
                                    disconnect_reason = Some(match frame {
                                        Some(f) => format!("closed ({}): {}", f.code, f.reason),
                                        None => "closed by server".to_owned(),
                                    });
                                    break;
                                }
                                Some(Err(e)) => {
                                    disconnect_reason = Some(format!("stream error: {e}"));
                                    break;
                                }
                                None => {
                                    disconnect_reason = Some("stream ended".to_owned());
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }
                }
                {
                    let mut g = state.lock().unwrap();
                    g.poly_connected = false;
                    g.poly_last_rx = None;
                    g.poly_books.clear();
                    if g.poly_gen == gen {
                        if let Some(reason) = disconnect_reason {
                            g.poly_error = Some(reason);
                        }
                    }
                }
            }
            Err(e) => {
                let mut g = state.lock().unwrap();
                g.poly_connected = false;
                if g.poly_gen == gen {
                    g.poly_error = Some(short_ws_err(&e));
                }
            }
        }
        if immediate_reconnect {
            backoff = Duration::from_secs(1);
            continue;
        }
        tokio::select! {
            _ = notify.notified() => { backoff = Duration::from_secs(1); }
            _ = tokio::time::sleep(backoff) => { backoff = (backoff * 2).min(Duration::from_secs(15)); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_coinbase_ticker_messages() {
        let v = json!({
            "type": "ticker",
            "product_id": "BTC-USD",
            "price": "98765.43",
            "last_size": "0.25",
            "side": "buy",
            "best_bid_size": "4.5",
            "best_ask_size": "1.5",
            "time": "2026-12-31T04:00:00.123456Z"
        });
        let tick = parse_coinbase_ticker(&v).unwrap();
        assert_eq!(tick.asset, Asset::Btc);
        assert!((tick.price - 98765.43).abs() < 1e-6);
        assert_eq!(tick.time, "2026-12-31T04:00:00.123456Z");
        assert!((tick.last_size.unwrap() - 0.25).abs() < 1e-9);
        assert_eq!(tick.trade_side_buy, Some(true));
        assert!((tick.best_bid_size.unwrap() - 4.5).abs() < 1e-9);
        assert!((tick.best_ask_size.unwrap() - 1.5).abs() < 1e-9);
    }

    #[test]
    fn maintains_kalshi_snapshot_and_delta_orderbook() {
        let mut books = HashMap::new();
        let snap = json!({
            "type": "orderbook_snapshot",
            "msg": {
                "market_ticker": "KXBTC15M-TEST",
                "yes_dollars_fp": [["0.4000", "25.00"]],
                "no_dollars_fp": [["0.5500", "15.50"]]
            }
        });
        apply_kalshi_ws_message(&mut books, &snap);
        let b1 = books.get("KXBTC15M-TEST").unwrap().to_book().unwrap();
        assert_eq!(b1.yes[0].price, 450_000); // 1.00 - 0.55 NO bid
        assert_eq!(b1.yes[0].qty, 15);
        assert_eq!(b1.no[0].price, 600_000); // 1.00 - 0.40 YES bid
        assert_eq!(b1.no[0].qty, 25);

        let delta = json!({
            "type": "orderbook_delta",
            "msg": {
                "market_ticker": "KXBTC15M-TEST",
                "side": "no",
                "price_dollars": "0.5500",
                "delta_fp": "-15.50"
            }
        });
        apply_kalshi_ws_message(&mut books, &delta);
        let b2 = books.get("KXBTC15M-TEST").unwrap().to_book().unwrap();
        assert!(b2.yes.is_empty());
        assert_eq!(b2.no.len(), 1);
    }

    #[test]
    fn rejects_crossed_kalshi_orderbook() {
        let mut books = HashMap::new();
        // YES bid 41c (NO ask 59c) + NO bid 79c (YES ask 21c) => 21c + 59c = 80c < $1 (crossed!)
        let snap = json!({
            "type": "orderbook_snapshot",
            "msg": {
                "market_ticker": "KXBTC15M-CROSSED",
                "yes_dollars_fp": [["0.4100", "10.00"]],
                "no_dollars_fp": [["0.7900", "10.00"]]
            }
        });
        apply_kalshi_ws_message(&mut books, &snap);
        assert!(books.get("KXBTC15M-CROSSED").unwrap().to_book().is_none());
    }

    #[test]
    fn detects_kalshi_ws_sequence_gap() {
        let mut seqs = HashMap::new();
        assert_eq!(
            check_kalshi_seq(&mut seqs, &json!({"sid": 1, "seq": 1})),
            Ok(())
        );
        assert_eq!(
            check_kalshi_seq(&mut seqs, &json!({"sid": 1, "seq": 2})),
            Ok(())
        );
        assert_eq!(
            check_kalshi_seq(&mut seqs, &json!({"sid": 1, "seq": 4})),
            Err((1, 2, 4))
        );
        assert_eq!(
            check_kalshi_seq(&mut seqs, &json!({"sid": 2, "seq": 10})),
            Ok(())
        );
    }

    #[test]
    fn signs_polymarket_us_ed25519_handshake() {
        let secret = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        let sig = sign_poly_ws(&secret, 1_798_690_000_000, POLY_WS_PATH).unwrap();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(sig)
            .unwrap();
        assert_eq!(decoded.len(), 64);
    }

    #[test]
    fn signs_kalshi_ed25519_pkcs8_pem() {
        let mut der = vec![
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ];
        der.extend_from_slice(&[9u8; 32]);
        let b64 = base64::engine::general_purpose::STANDARD.encode(der);
        let pem = format!("-----BEGIN PRIVATE KEY-----\n{b64}\n-----END PRIVATE KEY-----\n");
        let sig = sign_kalshi_ws(&pem, 1_798_690_000_000, KALSHI_WS_PATH).unwrap();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(sig)
            .unwrap();
        assert_eq!(decoded.len(), 64);
    }

    #[test]
    fn masks_api_key_hints_safely() {
        assert_eq!(
            mask_key("a952bcbe-ec3b-4b5b-b8f9-11dae589608c"),
            "a952…608c"
        );
        assert_eq!(mask_key("short"), "••••");
    }

    #[test]
    fn formats_polymarket_us_subscribe_envelope() {
        let cmd = poly_subscribe_cmd(1, &["cpc-btc-updown-15m-test".to_owned()]);
        assert_eq!(cmd["subscribe"]["requestId"], "sub-1");
        assert_eq!(
            cmd["subscribe"]["subscriptionType"],
            "SUBSCRIPTION_TYPE_MARKET_DATA"
        );
        assert_eq!(
            cmd["subscribe"]["marketSlugs"][0],
            "cpc-btc-updown-15m-test"
        );
    }

    #[test]
    fn classifies_ws_auth_errors_separately_from_reconnects() {
        assert!(is_ws_auth_error("HTTP error: 401 Unauthorized"));
        assert!(is_ws_auth_error("HTTP error: 403 Forbidden"));
        assert!(is_ws_auth_error("invalid PEM key"));
        assert!(!is_ws_auth_error(
            "recycling socket to clear stale subscriptions"
        ));
        assert!(!is_ws_auth_error("data stall (no marketData frames > 45s)"));
        assert!(!is_ws_auth_error("stream ended"));
    }
}

#[cfg(test)]
mod print_tests {
    use super::*;
    #[test]
    fn bounded_prints_report_loss_and_drain_once() {
        let mut p = Prints::default();
        for n in 0..513 {
            p.add("Kalshi", "m", &json!({"id":n}));
        }
        let batch = p.take();
        assert_eq!(batch["dropped"], 1);
        assert_eq!(batch["events"][0]["trade"]["id"], 1);
        assert_eq!(p.take(), json!({"events":[],"dropped":0}));
    }
    #[test]
    fn spot_replay_cannot_refresh_age() {
        let mut state = WsState::default();
        let ts = crate::markets::utc_format(crate::now());
        let received = Instant::now();
        assert!(state.accept_spot(Asset::Btc, 10., ts.clone(), received));
        assert!(!state.accept_spot(Asset::Btc, 12., ts, Instant::now()));
        assert_eq!(state.spots[&Asset::Btc].0, 10.);
    }
    #[test]
    fn no_synthetic_timestamp() {
        let mut books = HashMap::new();
        let v = json!({"marketData":{"marketSlug":"m","offers":[],"bids":[],"state":"MARKET_STATE_OPEN"}});
        assert!(apply_poly_ws_message(&mut books, &v).is_none());
        assert!(books.is_empty());
    }
}
