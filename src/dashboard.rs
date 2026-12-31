use crate::research_db::ResearchCache;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
    time::Duration,
};
const HTML: &str = include_str!("dashboard.html");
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
        anyhow::ensure!(bytes.len() <= 32768, "request too large");
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = std::str::from_utf8(&bytes[..end])?;
            let length = header(head, "Content-Length")
                .map(|s| s.parse::<usize>())
                .transpose()?
                .unwrap_or(0);
            anyhow::ensure!(length <= 16384, "body too large");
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
    } else if path == "POST /api/bonding HTTP/1.1" {
        let value: Value = serde_json::from_str(body)?;
        let enabled = value["enabled"]
            .as_bool()
            .context("missing bonding enabled flag")?;
        let window_secs = value["window_secs"]
            .as_u64()
            .context("missing bonding window seconds")?;
        let min_cents = value["min_cents"]
            .as_f64()
            .context("missing bonding min cents")?;
        let max_cents = value["max_cents"]
            .as_f64()
            .context("missing bonding max cents")?;
        let max_poly_alloc_pct = value
            .get("max_poly_alloc_pct")
            .or_else(|| value.get("max_stake_pct"))
            .and_then(Value::as_u64)
            .context("missing bonding Polymarket cash cap pct")?;
        let min_move_pct = value
            .get("min_move_pct")
            .and_then(Value::as_f64)
            .unwrap_or(crate::bonding::DEFAULT_MIN_MOVE_BPS as f64 / 100.0);
        let early_tier_enabled = value
            .get("early_tier_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(crate::bonding::DEFAULT_EARLY_TIER_ENABLED);
        ensure!(
            min_cents.is_finite()
                && max_cents.is_finite()
                && min_move_pct.is_finite()
                && min_cents >= 0.0
                && max_cents >= 0.0
                && min_move_pct >= 0.0,
            "invalid bonding price or distance bounds"
        );
        let policy = crate::bonding::BondPolicy {
            enabled,
            window_secs,
            min_price: (min_cents * 10_000.0).round() as u64,
            max_price: (max_cents * 10_000.0).round() as u64,
            max_poly_alloc_pct,
            min_move_bps: (min_move_pct * 100.0).round() as u64,
            early_tier_enabled,
        };
        c.set_bonding_policy(policy)?;
        json!({"ok":true,"message":"Polymarket 5m bonding settings updated"})
    } else if path == "POST /api/strategies HTTP/1.1" {
        let value: Value = serde_json::from_str(body)?;
        let arb_enabled = match value.get("arb_enabled") {
            Some(v) => Some(v.as_bool().context("arb_enabled must be a boolean")?),
            None => None,
        };
        let bond_enabled = match value.get("bond_enabled") {
            Some(v) => Some(v.as_bool().context("bond_enabled must be a boolean")?),
            None => None,
        };
        let lead_enabled = match value.get("lead_enabled") {
            Some(v) => Some(v.as_bool().context("lead_enabled must be a boolean")?),
            None => None,
        };
        c.set_strategies(arb_enabled, bond_enabled, lead_enabled)?;
        let arb_now = c.ledger.arb_enabled();
        let bond_now = c.ledger.bond_policy().enabled;
        let lead_now = c.ledger.lead_enabled();
        json!({
            "ok":true,
            "arb_enabled":arb_now,
            "bond_enabled":bond_now,
            "lead_enabled":lead_now,
            "message":format!("15m Arb {} · Bonding {} · Leading {}", if arb_now {"running"} else {"paused"}, if bond_now {"running"} else {"paused"}, if lead_now {"running"} else {"paused"})
        })
    } else if path == "POST /api/scanner HTTP/1.1" {
        let value: Value = serde_json::from_str(body)?;
        let running = value["running"]
            .as_bool()
            .context("missing scanner running flag")?;
        c.set_scanner_running(running)?;
        json!({
            "ok":true,
            "running":c.scanner_running,
            "message":if c.scanner_running {"Scanner started"} else {"Scanner paused (no scans or new entries)"}
        })
    } else if path == "POST /api/rebalance HTTP/1.1" {
        let value: Value = serde_json::from_str(body)?;
        let mut policy = c.ledger.rebalance_policy();
        if let Some(enabled) = value.get("enabled") {
            policy.enabled = enabled.as_bool().context("enabled must be a boolean")?;
        }
        if let Some(t) = value.get("threshold_pct") {
            policy.threshold_pct = t.as_u64().context("threshold_pct must be an integer")?;
        }
        if let Some(r) = value.get("rail") {
            policy.rail =
                crate::paper::RebalanceRail::parse(r.as_str().context("rail must be a string")?)?;
        }
        c.set_rebalance_policy(policy)?;
        json!({
            "ok":true,
            "message":format!("Auto-rebalance {} ({}/{}% via {})", if policy.enabled {"enabled"} else {"disabled"}, policy.threshold_pct, 100 - policy.threshold_pct, policy.rail.label())
        })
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
                if f.len() > 7
                    || f.iter().any(|v| {
                        !matches!(
                            *v,
                            "open"
                                | "closed"
                                | "awaiting"
                                | "positive"
                                | "negative"
                                | "arb"
                                | "bond"
                        )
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
fn apply_ws_keys(body: &str, ws: &Arc<crate::ws::WsHub>) -> Result<Value> {
    let value: Value = serde_json::from_str(body)?;
    let venue = value
        .get("venue")
        .and_then(Value::as_str)
        .context("missing venue")?;
    let action = value
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("save");
    match (venue, action) {
        ("kalshi", "save") => {
            let api_key = value
                .get("api_key")
                .and_then(Value::as_str)
                .context("missing Kalshi API key ID")?;
            let pem = value
                .get("private_key_pem")
                .and_then(Value::as_str)
                .context("missing Kalshi private key PEM")?;
            ws.set_kalshi_keys(api_key, pem)?;
            Ok(
                json!({"ok":true,"ws":ws.status_summary(),"message":"Kalshi WebSocket key saved — connecting live"}),
            )
        }
        ("kalshi", "clear") => {
            ws.clear_kalshi_keys()?;
            Ok(
                json!({"ok":true,"ws":ws.status_summary(),"message":"Kalshi WebSocket key removed — using REST fallback"}),
            )
        }
        ("poly", "save") => {
            let api_key = value
                .get("api_key")
                .and_then(Value::as_str)
                .context("missing Polymarket US API key ID")?;
            let secret = value
                .get("api_secret")
                .and_then(Value::as_str)
                .context("missing Polymarket US secret key")?;
            ws.set_poly_keys(api_key, secret)?;
            Ok(
                json!({"ok":true,"ws":ws.status_summary(),"message":"Polymarket US WebSocket key saved — connecting live"}),
            )
        }
        ("poly", "clear") => {
            ws.clear_poly_keys()?;
            Ok(
                json!({"ok":true,"ws":ws.status_summary(),"message":"Polymarket US WebSocket key removed — using REST fallback"}),
            )
        }
        _ => anyhow::bail!("Unsupported WebSocket key action"),
    }
}
fn serve(
    mut stream: TcpStream,
    live: &Arc<Mutex<Value>>,
    controls: &crate::controls::Shared,
    ws: &Arc<crate::ws::WsHub>,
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
                let bonding = c.ledger.bonding_snapshot();
                let paper_balance = c.paper;
                let revision = c.revision;
                let scanner_running = c.scanner_running;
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
                                .load(std::sync::atomic::Ordering::Acquire),
                        )
                        .err()
                        .map(|e| format!("{e:#}"));
                    (cache.snapshot(), error)
                };
                ("200 OK","application/json",json!({"mode":"NO LIVE TRADING","scanner_running":scanner_running,"paper_balance":paper_balance as f64/1_000_000.0,"revision":revision,"threshold":threshold as f64/1_000_000.0,"interval":state["polling"]["interval_secs"].as_u64().unwrap_or(interval),"live":state,"ws":ws.status_summary(),"rows":data["rows"],"prices":data["prices"],"forward":data["forward"],"paper":paper,"bonding":bonding,"storage_error":storage_error,"process_memory_bytes":process_memory_bytes(),"active_log_bytes":crate::controls::LOGS.iter().filter_map(|p| fs::metadata(p).ok().map(|m|m.len())).sum::<u64>(),"dashboard_ms":request_started.elapsed().as_millis(),"telemetry":crate::telemetry::recent_summary(paper["history"][0]["time"].as_u64())}).to_string())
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
            "POST /api/ws-keys HTTP/1.1" => {
                if !authorized_action(&head) {
                    ("403 Forbidden","application/json",json!({"ok":false,"message":"Only the local dashboard can change settings"}).to_string())
                } else {
                    match apply_ws_keys(&body, ws) {
                        Ok(v) => ("200 OK", "application/json", v.to_string()),
                        Err(e) => (
                            "400 Bad Request",
                            "application/json",
                            json!({"ok":false,"message":e.to_string()}).to_string(),
                        ),
                    }
                }
            }
            "POST /api/balance HTTP/1.1"
            | "POST /api/clear HTTP/1.1"
            | "POST /api/take-profit HTTP/1.1"
            | "POST /api/bonding HTTP/1.1"
            | "POST /api/strategies HTTP/1.1"
            | "POST /api/scanner HTTP/1.1"
            | "POST /api/rebalance HTTP/1.1" => {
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
    ws: Arc<crate::ws::WsHub>,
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
        let (live, controls, ws, receiver, cache) = (
            live.clone(),
            controls.clone(),
            ws.clone(),
            receiver.clone(),
            cache.clone(),
        );
        std::thread::spawn(move || loop {
            let stream = match receiver.lock().unwrap().recv() {
                Ok(s) => s,
                Err(_) => break,
            };
            let _ = serve(stream, &live, &controls, &ws, threshold, interval, &cache);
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
        let ws = crate::ws::WsHub::start();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let worker = std::thread::spawn(move || {
            let cache = Mutex::new(ResearchCache::default());
            for _ in 0..2 {
                let (stream, _) = listener.accept().unwrap();
                serve(stream, &live, &controls, &ws, 20_000, 5, &cache).unwrap();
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
    fn strategies_endpoint_toggles_arb_and_bonding_independently() {
        let root = std::env::temp_dir().join(format!(
            "pred-strat-api-{}-{}",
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
        let route = "POST /api/strategies HTTP/1.1";
        assert_eq!(
            controls.lock().unwrap().ledger.snapshot()["arb_enabled"],
            true
        );
        assert!(apply_action(route, r#"{"arb_enabled":false}"#, &controls, &live).is_ok());
        assert_eq!(controls.lock().unwrap().ledger.arb_enabled(), false);
        assert_eq!(controls.lock().unwrap().ledger.bond_policy().enabled, true);
        assert!(apply_action(
            route,
            r#"{"bond_enabled":false,"lead_enabled":false}"#,
            &controls,
            &live
        )
        .is_ok());
        assert_eq!(controls.lock().unwrap().ledger.arb_enabled(), false);
        assert_eq!(controls.lock().unwrap().ledger.bond_policy().enabled, false);
        assert_eq!(controls.lock().unwrap().ledger.lead_enabled(), false);
        assert!(apply_action(
            route,
            r#"{"arb_enabled":true,"bond_enabled":true,"lead_enabled":true}"#,
            &controls,
            &live
        )
        .is_ok());
        assert_eq!(controls.lock().unwrap().ledger.arb_enabled(), true);
        assert_eq!(controls.lock().unwrap().ledger.bond_policy().enabled, true);
        assert_eq!(controls.lock().unwrap().ledger.lead_enabled(), true);
        assert!(apply_action(route, r#"{}"#, &controls, &live).is_err());
        let scan_route = "POST /api/scanner HTTP/1.1";
        assert!(apply_action(scan_route, r#"{"running":false}"#, &controls, &live).is_ok());
        assert_eq!(controls.lock().unwrap().scanner_running, false);
        assert_eq!(
            controls.lock().unwrap().ledger.snapshot()["scanner_running"],
            false
        );
        assert!(apply_action(scan_route, r#"{"running":true}"#, &controls, &live).is_ok());
        assert_eq!(controls.lock().unwrap().scanner_running, true);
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
