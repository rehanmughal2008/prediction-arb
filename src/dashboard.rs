use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    fs,
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
    time::Duration,
};
const HTML: &str = include_str!("dashboard.html");
fn parse_row(line: &str) -> Option<Value> {
    let v: Vec<_> = line.split(',').collect();
    if v.len() != 13 {
        return None;
    }
    let qty = v[3].parse::<u64>().ok()?;
    if qty == 0 {
        return None;
    }
    let yes_cost = v[4].parse::<f64>().ok()?;
    let no_cost = v[5].parse::<f64>().ok()?;
    let cost = v[6].parse::<f64>().ok()?;
    let fees = v[7].parse::<f64>().ok()?;
    let buffer = v[8].parse::<f64>().ok()?;
    let net = v[9].parse::<f64>().ok()?;
    if ![yes_cost, no_cost, cost, fees, buffer, net]
        .iter()
        .all(|n| n.is_finite())
    {
        return None;
    }
    Some(json!({
        "time":v[0].parse::<u64>().ok()?, "venue":v[1], "event":v[2], "qty":qty,
        "yes_price":yes_cost/qty as f64, "no_price":no_cost/qty as f64,
        "yes_cost":yes_cost, "no_cost":no_cost, "cost":cost, "fees":fees, "buffer":buffer,
        "net":net, "latency":v[10].parse::<u64>().ok()?, "status":v[11], "route":v[12],
        "signal":v[11]=="REVIEWED_ESTIMATE"
    }))
}
const PRICE_HISTORY_SECS: u64 = 3600;
#[cfg(test)]
fn price_window(data: &str, now: u64) -> Vec<Value> {
    data.lines()
        .skip(1)
        .filter_map(|line| parse_price(line, now))
        .collect()
}
fn parse_price(line: &str, now: u64) -> Option<Value> {
    let cutoff = now.saturating_sub(PRICE_HISTORY_SECS);
    let v: Vec<_> = line.split(',').collect();
    if v.len() != 6 {
        return None;
    }
    let time = v[0].parse::<u64>().ok()?;
    if !(cutoff..=now).contains(&time) {
        return None;
    }
    let price = |s: &str| -> Option<Option<f64>> {
        if s.is_empty() {
            return Some(None);
        }
        let p = s.parse::<f64>().ok()?;
        (p.is_finite() && (0.0..=1.0).contains(&p)).then_some(Some(p))
    };
    let yes = price(v[4])?;
    let no = price(v[5])?;
    Some(json!({
        "time": time,
        "asset": v[1],
        "venue": v[2],
        "market_id": v[3],
        "yes": yes,
        "no": no
    }))
}
#[derive(Default)]
struct Cursor {
    offset: u64,
}
impl Cursor {
    fn read(
        &mut self,
        path: &std::path::Path,
        mut reset: impl FnMut(),
        mut line: impl FnMut(&str),
    ) -> Result<()> {
        let f = match fs::File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.offset = 0;
                reset();
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        };
        if f.metadata()?.len() < self.offset {
            self.offset = 0;
            reset();
        }
        let mut reader = BufReader::new(f);
        reader.seek(SeekFrom::Start(self.offset))?;
        let mut bytes = Vec::new();
        loop {
            bytes.clear();
            let n = reader.read_until(b'\n', &mut bytes)?;
            if n == 0 || bytes.last() != Some(&b'\n') {
                break;
            }
            let header = self.offset == 0;
            self.offset += n as u64;
            if !header {
                if let Ok(s) = std::str::from_utf8(&bytes) {
                    line(s.trim_end_matches(['\r', '\n']));
                }
            }
        }
        Ok(())
    }
}
#[derive(Default)]
struct ResearchCache {
    epoch: u64,
    market_cursor: Cursor,
    price_cursor: Cursor,
    forward_cursor: Cursor,
    rows: VecDeque<Value>,
    prices: VecDeque<Value>,
    forward: [u64; 3],
}
impl ResearchCache {
    fn refresh(&mut self, root: &std::path::Path, now: u64, epoch: u64) -> Result<()> {
        if self.epoch != epoch {
            *self = Self {
                epoch,
                ..Self::default()
            };
        }
        // Cursor resets on truncation/missing files. Appending is linear in *new* bytes only.
        let mut market_reset = false;
        let mut market_new = VecDeque::new();
        self.market_cursor.read(
            &root.join("btc-eth-15m-markets.csv"),
            || market_reset = true,
            |s| {
                if let Some(v) = parse_row(s) {
                    market_new.push_back(v);
                    if market_new.len() > 1000 {
                        market_new.pop_front();
                    }
                }
            },
        )?;
        if market_reset {
            self.rows.clear();
        }
        self.rows.extend(market_new);
        while self.rows.len() > 1000 {
            self.rows.pop_front();
        }
        let mut price_reset = false;
        let mut price_new = VecDeque::new();
        self.price_cursor.read(
            &root.join("btc-eth-15m-prices.csv"),
            || price_reset = true,
            |s| {
                if let Some(v) = parse_price(s, now) {
                    price_new.push_back(v);
                }
            },
        )?;
        if price_reset {
            self.prices.clear();
        }
        self.prices.extend(price_new);
        self.prices.retain(|v| {
            v["time"]
                .as_u64()
                .is_some_and(|t| t >= now.saturating_sub(PRICE_HISTORY_SECS))
        });
        let mut forward_reset = false;
        let mut delta = [0u64; 3];
        self.forward_cursor.read(
            &root.join("btc-eth-15m-forward.csv"),
            || forward_reset = true,
            |s| {
                let f: Vec<_> = s.split(',').collect();
                if f.len() == 7 {
                    delta[0] += 1;
                    delta[1] += u64::from(f[6] == "SURVIVED_MODEL_ONLY");
                    delta[2] += u64::from(!f[5].is_empty());
                }
            },
        )?;
        if forward_reset {
            self.forward = [0; 3];
        }
        for (v, d) in self.forward.iter_mut().zip(delta) {
            *v += d;
        }
        Ok(())
    }
    fn snapshot(&self) -> Value {
        json!({"rows":self.rows,"prices":self.prices,"forward":{"total":self.forward[0],"survived":self.forward[1],"available":self.forward[2]}})
    }
}
fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines()
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim())
}
fn read_request(stream: &mut TcpStream) -> Result<(String, String)> {
    let mut bytes = Vec::new();
    let mut buf = [0; 2048];
    loop {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            anyhow::bail!("incomplete request");
        }
        bytes.extend_from_slice(&buf[..n]);
        anyhow::ensure!(bytes.len() <= 8192, "request too large");
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = std::str::from_utf8(&bytes[..end])?;
            let length = header(head, "Content-Length")
                .map(|s| s.parse::<usize>())
                .transpose()?
                .unwrap_or(0);
            anyhow::ensure!(length <= 1024, "body too large");
            if bytes.len() >= end + 4 + length {
                return Ok((
                    head.to_owned(),
                    std::str::from_utf8(&bytes[end + 4..end + 4 + length])?.to_owned(),
                ));
            }
        }
    }
}
fn local_host(head: &str) -> bool {
    matches!(
        header(head, "Host"),
        Some("127.0.0.1:8788" | "localhost:8788")
    )
}
fn authorized_action(head: &str) -> bool {
    local_host(head)
        && matches!(
            header(head, "Origin"),
            Some("http://127.0.0.1:8788" | "http://localhost:8788")
        )
        && header(head, "X-Prediction-Arb-Action") == Some("local-ui")
        && header(head, "Content-Type").is_some_and(|s| s.starts_with("application/json"))
}
fn apply_action(
    path: &str,
    body: &str,
    controls: &crate::controls::Shared,
    live: &Arc<Mutex<Value>>,
) -> Result<Value> {
    let mut c = controls
        .lock()
        .map_err(|_| anyhow::anyhow!("settings unavailable"))?;
    let result = if path == "POST /api/balance HTTP/1.1" {
        let value: Value = serde_json::from_str(body)?;
        let balance = crate::controls::parse_balance(
            value
                .get("balance")
                .and_then(Value::as_str)
                .context("missing starting balance")?,
        )?;
        ensure!(
            value.get("confirm_reset").and_then(Value::as_bool) == Some(true),
            "Confirm starting a new simulation"
        );
        c.set_balance(balance)?;
        json!({"ok":true,"paper_balance":c.paper as f64/1_000_000.0,"message":"New simulation started; previous session retained in journal"})
    } else if path == "POST /api/take-profit HTTP/1.1" {
        let value: Value = serde_json::from_str(body)?;
        let enabled = value["enabled"]
            .as_bool()
            .context("missing take-profit enabled flag")?;
        let bps = crate::controls::parse_take_profit(
            value["percent"]
                .as_str()
                .context("missing take-profit percentage")?,
        )?;
        c.set_take_profit(enabled, bps)?;
        json!({"ok":true,"message":"Take-profit updated; new confirmation required"})
    } else {
        let value: Value = serde_json::from_str(body)?;
        ensure!(
            value["confirm_archive"].as_bool() == Some(true),
            "Confirm archiving research logs"
        );
        let (count, archive) = c.archive_history()?;
        json!({"ok":true,"count":count,"archive":archive,"message":"Research logs archived (if present); paper portfolio and journals preserved"})
    };
    if let Ok(mut state) = live.lock() {
        *state = json!({"status":"Settings updated; awaiting next scan"});
    }
    Ok(result)
}
fn paper_history_query(line: &str) -> Option<(usize, Vec<&str>)> {
    let mut parts = line.split_whitespace();
    if parts.next()? != "GET" {
        return None;
    }
    let query = parts.next()?.strip_prefix("/api/paper-history?")?;
    if !matches!(parts.next()?, "HTTP/1.1" | "HTTP/1.0") || parts.next().is_some() {
        return None;
    }
    let mut page = None;
    let mut filters = None;
    for item in query.split('&') {
        let (key, value) = item.split_once('=')?;
        match key {
            "page" if page.is_none() => page = Some(value.parse::<usize>().ok()?),
            "filters" if filters.is_none() => {
                let f: Vec<_> = if value.is_empty() {
                    vec![]
                } else {
                    value.split(',').collect()
                };
                if f.len() > 5
                    || f.iter().any(|v| {
                        !matches!(*v, "open" | "closed" | "awaiting" | "positive" | "negative")
                    })
                {
                    return None;
                }
                filters = Some(f);
            }
            _ => return None,
        }
    }
    Some((page?, filters.unwrap_or_default()))
}
#[cfg(windows)]
fn process_memory_bytes() -> Option<u64> {
    #[repr(C)]
    struct Counters {
        cb: u32,
        faults: u32,
        peak: usize,
        working: usize,
        other: [usize; 6],
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn K32GetProcessMemoryInfo(
            handle: *mut std::ffi::c_void,
            counters: *mut Counters,
            size: u32,
        ) -> i32;
    }
    let size = std::mem::size_of::<Counters>() as u32;
    let mut counters = Counters {
        cb: size,
        faults: 0,
        peak: 0,
        working: 0,
        other: [0; 6],
    };
    // The pseudo-handle is for this process only; the repr(C) buffer matches
    // PROCESS_MEMORY_COUNTERS and is initialized for the duration of the call.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) };
    (ok != 0).then_some(counters.working as u64)
}
#[cfg(not(windows))]
fn process_memory_bytes() -> Option<u64> {
    fs::read_to_string("/proc/self/status")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)
}
fn serve(
    mut stream: TcpStream,
    live: &Arc<Mutex<Value>>,
    controls: &crate::controls::Shared,
    threshold: u128,
    interval: u64,
    cache: &Mutex<ResearchCache>,
) -> Result<()> {
    let request_started = std::time::Instant::now();
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let (head, body) = read_request(&mut stream)?;
    let path = head.lines().next().unwrap_or("");
    let (code, kind, body) = if !local_host(&head) {
        ("403 Forbidden", "text/plain", "Local dashboard only".into())
    } else {
        match path {
            "GET / HTTP/1.1" | "GET / HTTP/1.0" => {
                ("200 OK", "text/html; charset=utf-8", HTML.to_owned())
            }
            "GET /api/state HTTP/1.1" | "GET /api/state HTTP/1.0" => {
                let c = controls
                    .lock()
                    .map_err(|_| anyhow::anyhow!("settings unavailable"))?;
                let paper = c.ledger.snapshot();
                let paper_balance = c.paper;
                let revision = c.revision;
                let state = live
                    .lock()
                    .map(|x| x.clone())
                    .unwrap_or(json!({"status":"Unavailable"}));
                drop(c);
                let (data, storage_error) = {
                    let mut cache = cache
                        .lock()
                        .map_err(|_| anyhow::anyhow!("dashboard cache unavailable"))?;
                    let error = cache
                        .refresh(
                            std::path::Path::new("."),
                            crate::now(),
                            crate::controls::ARCHIVE_EPOCH
                                .load(std::sync::atomic::Ordering::Relaxed),
                        )
                        .err()
                        .map(|e| format!("{e:#}"));
                    (cache.snapshot(), error)
                };
                ("200 OK","application/json",json!({"mode":"NO LIVE TRADING","paper_balance":paper_balance as f64/1_000_000.0,"revision":revision,"threshold":threshold as f64/1_000_000.0,"interval":state["polling"]["interval_secs"].as_u64().unwrap_or(interval),"live":state,"rows":data["rows"],"prices":data["prices"],"forward":data["forward"],"paper":paper,"storage_error":storage_error,"process_memory_bytes":process_memory_bytes(),"active_log_bytes":crate::controls::LOGS.iter().filter_map(|p| fs::metadata(p).ok().map(|m|m.len())).sum::<u64>(),"dashboard_ms":request_started.elapsed().as_millis(),"telemetry":crate::telemetry::recent_summary(paper["history"][0]["time"].as_u64())}).to_string())
            }
            _ if path.starts_with("GET /api/paper-history?") => {
                if let Some((page, filters)) = paper_history_query(path) {
                    let c = controls
                        .lock()
                        .map_err(|_| anyhow::anyhow!("settings unavailable"))?;
                    (
                        "200 OK",
                        "application/json",
                        c.ledger.history_page(page, &filters).to_string(),
                    )
                } else {
                    (
                        "400 Bad Request",
                        "application/json",
                        json!({"error":"Invalid history request"}).to_string(),
                    )
                }
            }
            "POST /api/balance HTTP/1.1"
            | "POST /api/clear HTTP/1.1"
            | "POST /api/take-profit HTTP/1.1" => {
                if !authorized_action(&head) {
                    ("403 Forbidden","application/json",json!({"ok":false,"message":"Only the local dashboard can change settings"}).to_string())
                } else {
                    match apply_action(path, &body, controls, live) {
                        Ok(v) => ("200 OK", "application/json", v.to_string()),
                        Err(e) => (
                            "400 Bad Request",
                            "application/json",
                            json!({"ok":false,"message":e.to_string()}).to_string(),
                        ),
                    }
                }
            }
            _ => ("404 Not Found", "text/plain", "Not found".into()),
        }
    };
    write!(stream,"HTTP/1.1 {code}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nContent-Security-Policy: default-src 'self'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'\r\n\r\n",body.len())?;
    stream.write_all(body.as_bytes())?;
    Ok(())
}
pub fn start(
    live: Arc<Mutex<Value>>,
    controls: crate::controls::Shared,
    threshold: u128,
    interval: u64,
) -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:8788")
        .context("dashboard port 8788 unavailable; stop another dashboard first")?;
    // Four fixed workers and a bounded queue: slow or idle clients cannot create unlimited threads.
    let (sender, receiver) = std::sync::mpsc::sync_channel::<TcpStream>(8);
    let receiver = Arc::new(Mutex::new(receiver));
    let cache = Arc::new(Mutex::new(ResearchCache::default()));
    for _ in 0..4 {
        let (live, controls, receiver, cache) = (
            live.clone(),
            controls.clone(),
            receiver.clone(),
            cache.clone(),
        );
        std::thread::spawn(move || loop {
            let stream = match receiver.lock().unwrap().recv() {
                Ok(s) => s,
                Err(_) => break,
            };
            let _ = serve(stream, &live, &controls, threshold, interval, &cache);
        });
    }
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            // Excess clients can retry; normal dashboard polling never overlaps.
            let _ = sender.try_send(stream);
        }
    });
    println!("Dashboard: http://127.0.0.1:8788 (local only). Ctrl+C stops application.");
    #[cfg(windows)]
    {
        if std::env::var("PRED_DASHBOARD_NO_OPEN").is_err() {
            let _ = std::process::Command::new("explorer.exe")
                .arg("http://127.0.0.1:8788")
                .spawn();
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn localhost_http_serves_dashboard_and_history_with_ephemeral_port() {
        let root =
            std::env::temp_dir().join(format!("arb-http-{}-{}", std::process::id(), crate::now()));
        fs::create_dir(&root).unwrap();
        let controls = Arc::new(Mutex::new(
            crate::controls::Controls::new(&root, 10_000_000, true).unwrap(),
        ));
        let live = Arc::new(Mutex::new(json!({"status":"fixture"})));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let worker = std::thread::spawn(move || {
            let cache = Mutex::new(ResearchCache::default());
            for _ in 0..2 {
                let (stream, _) = listener.accept().unwrap();
                serve(stream, &live, &controls, 20_000, 5, &cache).unwrap();
            }
        });
        for (path, expected) in [
            ("/", "API usage"),
            ("/api/paper-history?page=1&filters=", "\"page_size\":10"),
        ] {
            let mut socket = TcpStream::connect(addr).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            write!(
                socket,
                "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:8788\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let mut response = String::new();
            socket.read_to_string(&mut response).unwrap();
            assert!(response.starts_with("HTTP/1.1 200 OK"));
            assert!(response.contains(expected));
        }
        worker.join().unwrap();
        #[cfg(windows)]
        assert!(process_memory_bytes().is_some_and(|n| n > 0));
        fs::remove_file(root.join(crate::paper::FILE)).unwrap();
        fs::remove_dir(root).unwrap();
    }
    #[test]
    fn research_cache_incremental_large_files_partial_lines_and_archive_reset() {
        let root = std::env::temp_dir().join(format!(
            "arb-research-cache-{}-{}",
            std::process::id(),
            crate::now()
        ));
        fs::create_dir(&root).unwrap();
        let market = root.join("btc-eth-15m-markets.csv");
        let prices = root.join("btc-eth-15m-prices.csv");
        let forward = root.join("btc-eth-15m-forward.csv");
        let row = |n| {
            format!("{n},Cross-venue,BTC,2,0.4,0.5,0.9,0.02,0.01,1.07,10,REVIEWED_ESTIMATE,route\n")
        };
        let mut data = String::from("header\n");
        for i in 1..=50000 {
            data.push_str(&row(i));
        }
        fs::write(&market, data).unwrap();
        fs::write(
            &prices,
            "header\n6300,BTC,Kalshi,K,0.3,0.7\n10000,ETH,Kalshi,K,0.4,0.6\n",
        )
        .unwrap();
        fs::write(&forward, "header\n1,K,P,1,0.1,0.2,SURVIVED_MODEL_ONLY\n").unwrap();
        let mut c = ResearchCache::default();
        c.refresh(&root, 10000, 0).unwrap();
        assert_eq!(c.rows.len(), 1000);
        assert_eq!(c.rows.front().unwrap()["time"], 49001);
        assert_eq!(c.prices.len(), 1);
        assert_eq!(c.forward, [1, 1, 1]);
        let offset = c.market_cursor.offset;
        c.refresh(&root, 10000, 0).unwrap();
        assert_eq!(c.market_cursor.offset, offset);
        let mut f = fs::OpenOptions::new().append(true).open(&market).unwrap();
        let line = row(50001);
        f.write_all(line.trim_end().as_bytes()).unwrap();
        f.flush().unwrap();
        c.refresh(&root, 10000, 0).unwrap();
        assert_eq!(c.market_cursor.offset, offset);
        f.write_all(b"\n").unwrap();
        f.flush().unwrap();
        drop(f);
        c.refresh(&root, 13601, 0).unwrap();
        assert_eq!(c.rows.back().unwrap()["time"], 50001);
        assert!(c.prices.is_empty());
        fs::write(&market, format!("header\n{}", row(1))).unwrap();
        fs::remove_file(&forward).unwrap();
        c.refresh(&root, 13601, 1).unwrap();
        assert_eq!(c.rows.len(), 1);
        assert_eq!(c.forward, [0, 0, 0]);
        fs::remove_file(market).unwrap();
        fs::remove_file(prices).unwrap();
        fs::remove_dir(root).unwrap();
    }
    #[test]
    fn paper_history_query_is_read_only_and_validated() {
        assert_eq!(
            paper_history_query("GET /api/paper-history?page=2&filters=open,positive HTTP/1.1"),
            Some((2, vec!["open", "positive"]))
        );
        assert_eq!(
            paper_history_query("GET /api/paper-history?page=1&filters= HTTP/1.0"),
            Some((1, vec![]))
        );
        assert!(paper_history_query("POST /api/paper-history?page=1 HTTP/1.1").is_none());
        assert!(
            paper_history_query("GET /api/paper-history?page=1&filters=invalid HTTP/1.1").is_none()
        );
        assert!(paper_history_query("GET /api/paper-history?page=1&page=2 HTTP/1.1").is_none());
    }
    #[test]
    fn partially_missing_prices_are_null_not_zero() {
        let csv="time,asset,venue,market,yes,no\n100,BTC,Kalshi,K,,0.01\n101,BTC,Polymarket US,P,0.99,\n102,BTC,Kalshi,K,,\n103,BTC,Kalshi,K,nan,0.5\n104,BTC,Kalshi,K,1.5,0.5\n";
        let rows = price_window(csv, 104);
        assert_eq!(rows.len(), 3);
        assert!(rows[0]["yes"].is_null() && rows[0]["no"] == 0.01);
        assert!(rows[1]["no"].is_null() && rows[1]["yes"] == 0.99);
        assert!(rows[2]["yes"].is_null() && rows[2]["no"].is_null());
    }
    #[test]
    fn price_history_keeps_the_full_hour_across_both_assets_and_venues() {
        let now = 10_000u64;
        let mut csv = String::from("unix_time,asset,venue,market_id,yes_ask,no_ask\n");
        csv.push_str("6399,BTC,Kalshi,old,0.4,0.6\n");
        for time in (6400..=now).step_by(5) {
            for asset in ["BTC", "ETH"] {
                for venue in ["Kalshi", "Polymarket US"] {
                    csv.push_str(&format!("{time},{asset},{venue},market,0.4,0.6\n"));
                }
            }
        }
        csv.push_str("10001,BTC,Kalshi,future,0.4,0.6\n");
        let rows = price_window(&csv, now);
        assert_eq!(rows.len(), 721 * 4);
        assert_eq!(rows.first().unwrap()["time"], 6400);
        assert_eq!(rows.last().unwrap()["time"], now);
        assert!(rows.iter().all(|v| v["market_id"] == "market"));
    }
    #[test]
    fn shows_per_contract_prices_and_total_costs() {
        let row = parse_row("1,Kalshi,BTC,2,0.008000,1.990000,1.998000,0.020000,0.020000,-0.038000,25,SAME_BOOK_DIAGNOSTIC,YES + NO").unwrap();
        assert_eq!(row["qty"], 2);
        assert_eq!(row["yes_price"], 0.004);
        assert_eq!(row["no_price"], 0.995);
        assert_eq!(row["cost"], 1.998);
        assert_eq!(row["fees"], 0.02);
        assert_eq!(row["buffer"], 0.02);
        assert_eq!(row["net"], -0.038);
        assert!(parse_row("1,Kalshi,BTC,0,0,0,0,0,0,0,25,DIAGNOSTIC,YES + NO").is_none());
    }
    #[test]
    fn take_profit_settings_endpoint_preserves_portfolio_and_validates_input() {
        let root = std::env::temp_dir().join(format!(
            "pred-exit-api-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let controls = Arc::new(Mutex::new(
            crate::controls::Controls::new(&root, 10_000_000, true).unwrap(),
        ));
        let live = Arc::new(Mutex::new(json!({})));
        let route = "POST /api/take-profit HTTP/1.1";
        let old = controls.lock().unwrap().ledger.snapshot();
        assert!(apply_action(
            route,
            r#"{"enabled":false,"percent":"2.50"}"#,
            &controls,
            &live
        )
        .is_ok());
        let current = controls.lock().unwrap().ledger.snapshot();
        assert_eq!(current["take_profit_enabled"], false);
        assert_eq!(current["take_profit_pct"], 2.5);
        assert_eq!(current["cash"], old["cash"]);
        assert_eq!(current["history"], old["history"]);
        assert!(
            apply_action(route, r#"{"enabled":true,"percent":"0"}"#, &controls, &live).is_err()
        );
        assert_eq!(
            controls.lock().unwrap().ledger.snapshot()["take_profit_enabled"],
            false
        );
        drop(controls);
        fs::remove_file(root.join(crate::paper::FILE)).unwrap();
        fs::remove_dir(root).unwrap();
    }
    #[test]
    fn rejects_cross_origin_actions() {
        let valid="POST /api/clear HTTP/1.1\r\nHost: 127.0.0.1:8788\r\nOrigin: http://127.0.0.1:8788\r\nX-Prediction-Arb-Action: local-ui\r\nContent-Type: application/json";
        assert!(authorized_action(valid));
        assert!(!authorized_action(&valid.replace(
            "Origin: http://127.0.0.1:8788",
            "Origin: https://example.com"
        )));
        assert!(!authorized_action(
            &valid.replace("Host: 127.0.0.1:8788", "Host: example.com")
        ));
    }
}
