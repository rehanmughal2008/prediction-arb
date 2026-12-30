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
fn read_rows() -> Vec<Value> {
    let Ok(data) = fs::read_to_string("btc-eth-15m-markets.csv") else {
        return vec![];
    };
    let mut rows: Vec<Value> = data.lines().skip(1).filter_map(parse_row).collect();
    if rows.len() > 1000 {
        rows.drain(0..rows.len() - 1000);
    }
    rows
}
const PRICE_HISTORY_SECS: u64 = 3600;
fn read_prices() -> Vec<Value> {
    let Ok(data) = fs::read_to_string("btc-eth-15m-prices.csv") else {
        return vec![];
    };
    price_window(&data, crate::now())
}
fn price_window(data: &str, now: u64) -> Vec<Value> {
    let cutoff = now.saturating_sub(PRICE_HISTORY_SECS);
    data.lines()
        .skip(1)
        .filter_map(|line| {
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
        })
        .collect()
}
fn forward_stats() -> Value {
    let data = fs::read_to_string("btc-eth-15m-forward.csv").unwrap_or_default();
    let mut total = 0;
    let mut survived = 0;
    let mut available = 0;
    for line in data.lines().skip(1) {
        let f: Vec<_> = line.split(',').collect();
        if f.len() == 7 {
            total += 1;
            if f[6] == "SURVIVED_MODEL_ONLY" {
                survived += 1;
            }
            if !f[5].is_empty() {
                available += 1;
            }
        }
    }
    json!({"total":total,"survived":survived,"available":available})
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
        json!({"ok":true,"count":count,"archive":archive,"message":"Research CSV logs archived; paper portfolio and journals preserved"})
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
fn serve(
    mut stream: TcpStream,
    live: &Arc<Mutex<Value>>,
    controls: &crate::controls::Shared,
    threshold: u128,
    interval: u64,
) -> Result<()> {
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
                let state = live
                    .lock()
                    .map(|x| x.clone())
                    .unwrap_or(json!({"status":"Unavailable"}));
                ("200 OK","application/json",json!({"mode":"NO LIVE TRADING","paper_balance":c.paper as f64/1_000_000.0,"revision":c.revision,"threshold":threshold as f64/1_000_000.0,"interval":state["polling"]["interval_secs"].as_u64().unwrap_or(interval),"live":state,"rows":read_rows(),"prices":read_prices(),"forward":forward_stats(),"paper":paper,"telemetry":crate::telemetry::recent_summary(paper["history"][0]["time"].as_u64())}).to_string())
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
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let live = Arc::clone(&live);
            let controls = Arc::clone(&controls);
            std::thread::spawn(move || {
                let _ = serve(stream, &live, &controls, threshold, interval);
            });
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
