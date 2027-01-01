use crate::research_db::ResearchCache;
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use rand::RngCore;
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
const HTML: &str = include_str!("dashboard.html");
const SESSION_COOKIE: &str = "pred_arb_session";
const REMOTE_LOGIN_HTML: &str = r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Prediction Arb · Remote Unlock</title><style>body{margin:0;min-height:100dvh;display:grid;place-items:center;padding:20px;background:#0b0e13;color:#eef2f6;font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',sans-serif}.card{width:min(420px,100%);background:#12161f;border:1px solid rgba(255,255,255,0.1);border-radius:12px;padding:24px}h1{margin:0 0 8px;font-size:1.35rem}p{margin:0 0 16px;color:#9aa6b5;font-size:0.95rem;line-height:1.5}input,button{width:100%;box-sizing:border-box;font:inherit;border-radius:8px;padding:10px 12px}input{background:#0e121a;color:#eef2f6;border:1px solid rgba(255,255,255,0.18);margin-bottom:12px}button{background:#2dd4a8;color:#07241c;font-weight:600;border:0;cursor:pointer}</style></head><body><main class="card"><h1>Prediction Arb</h1><p>Open the full remote phone link from your desktop dashboard, or paste the active session token below to unlock.</p><form method="GET" action="/auth"><input name="token" type="password" autocomplete="off" placeholder="Session token" required><button type="submit">Unlock dashboard</button></form></main></body></html>"#;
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
fn ct_eq(a: &str, b: &str) -> bool {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
fn generate_remote_token() -> String {
    let mut bytes = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}
fn extract_tunnel_url(line: &str) -> Option<String> {
    let scheme = concat!("https", "://");
    let suffix = concat!(".", "trycloudflare", ".", "com");
    let idx = line.find(scheme)?;
    let rest = &line[idx..];
    let end = rest
        .find(|c: char| c.is_whitespace() || matches!(c, '|' | '"' | '\'' | ')' | ']' | '>'))
        .unwrap_or(rest.len());
    let candidate = rest[..end].trim_end_matches('/');
    if candidate.ends_with(suffix) && candidate.len() > scheme.len() + suffix.len() {
        Some(candidate.to_owned())
    } else {
        None
    }
}
fn host_from_url(url: &str) -> Option<String> {
    let rest = url
        .trim()
        .strip_prefix(concat!("https", "://"))
        .or_else(|| url.trim().strip_prefix(concat!("http", "://")))?;
    let host = rest.split('/').next()?.trim();
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}
fn cookie_value<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    let raw = header(head, "Cookie")?;
    for part in raw.split(';') {
        let Some((k, v)) = part.trim().split_once('=') else {
            continue;
        };
        if k.trim() == name {
            return Some(v.trim());
        }
    }
    None
}
fn auth_query_token(path: &str) -> Option<&str> {
    let mut parts = path.split_whitespace();
    if parts.next()? != "GET" {
        return None;
    }
    let query = parts.next()?.strip_prefix("/auth?")?;
    if !matches!(parts.next()?, "HTTP/1.1" | "HTTP/1.0") || parts.next().is_some() {
        return None;
    }
    let (k, v) = query.split_once('=')?;
    if k == "token" && !v.is_empty() && !v.contains('&') {
        Some(v)
    } else {
        None
    }
}
fn find_cloudflared() -> Option<String> {
    let mut candidates: Vec<String> = vec!["cloudflared".into()];
    #[cfg(windows)]
    {
        candidates.push(r"C:\Program Files (x86)\cloudflared\cloudflared.exe".into());
        candidates.push(r"C:\Program Files\cloudflared\cloudflared.exe".into());
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            candidates.push(format!(r"{local}\Microsoft\WinGet\Links\cloudflared.exe"));
        }
    }
    for bin in candidates {
        if Command::new(&bin)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
        {
            return Some(bin);
        }
    }
    None
}
struct RemoteAccess {
    enabled: bool,
    allow_controls: bool,
    token: Option<String>,
    public_url: Option<String>,
    allowed_host: Option<String>,
    status: String,
    error: Option<String>,
    child: Option<Child>,
    generation: u64,
}
impl Default for RemoteAccess {
    fn default() -> Self {
        Self {
            enabled: false,
            allow_controls: false,
            token: None,
            public_url: None,
            allowed_host: None,
            status: "Off".into(),
            error: None,
            child: None,
            generation: 0,
        }
    }
}
impl Drop for RemoteAccess {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
impl RemoteAccess {
    fn stop(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.enabled = false;
        self.token = None;
        self.public_url = None;
        self.allowed_host = None;
        self.status = "Off".into();
        self.error = None;
    }
    fn start(shared: &Arc<Mutex<Self>>, allow_controls: bool) -> Result<Value> {
        let token = generate_remote_token();
        let gen = {
            let mut r = shared
                .lock()
                .map_err(|_| anyhow::anyhow!("remote access unavailable"))?;
            r.stop();
            r.enabled = true;
            r.allow_controls = allow_controls;
            r.token = Some(token.clone());
            r.status = "Starting Cloudflare tunnel...".into();
            r.error = None;
            r.generation
        };
        if let Ok(custom_url) = std::env::var("PRED_REMOTE_URL") {
            let cleaned = custom_url.trim().trim_end_matches('/').to_owned();
            let host = host_from_url(&cleaned)
                .context("PRED_REMOTE_URL must start with https or http scheme")?;
            let mut r = shared
                .lock()
                .map_err(|_| anyhow::anyhow!("remote access unavailable"))?;
            if r.generation == gen {
                r.public_url = Some(cleaned.clone());
                r.allowed_host = Some(host);
                r.status = "Live (custom URL)".into();
                println!("Remote dashboard live: {cleaned}/auth?token={token}");
                return Ok(r.snapshot(false));
            }
        }
        let Some(bin) = find_cloudflared() else {
            let msg =
                "cloudflared not found — install once with: winget install Cloudflare.cloudflared";
            if let Ok(mut r) = shared.lock() {
                if r.generation == gen {
                    r.stop();
                    r.status = "cloudflared not installed".into();
                    r.error = Some(msg.into());
                }
            }
            anyhow::bail!(msg);
        };
        let mut child = Command::new(&bin)
            .args([
                "tunnel",
                "--url",
                concat!("http", "://127.0.0.1:8788"),
                "--no-autoupdate",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("failed to launch {bin}"))?;
        let stderr = child.stderr.take();
        let snap = {
            let mut r = shared
                .lock()
                .map_err(|_| anyhow::anyhow!("remote access unavailable"))?;
            if r.generation != gen {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(r.snapshot(false));
            }
            r.child = Some(child);
            r.snapshot(false)
        };
        if let Some(err_stream) = stderr {
            let shared_bg = shared.clone();
            let tok_bg = token;
            std::thread::spawn(move || {
                let mut found_url = false;
                for line in BufReader::new(err_stream).lines().map_while(Result::ok) {
                    if !found_url {
                        if let Some(url) = extract_tunnel_url(&line) {
                            if let Some(host) = host_from_url(&url) {
                                found_url = true;
                                if let Ok(mut r) = shared_bg.lock() {
                                    if r.generation == gen {
                                        r.public_url = Some(url.clone());
                                        r.allowed_host = Some(host);
                                        r.status = "Live".into();
                                        r.error = None;
                                        println!(
                                            "Remote dashboard live: {url}/auth?token={tok_bg}"
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                if let Ok(mut r) = shared_bg.lock() {
                    if r.generation == gen && r.enabled {
                        r.enabled = false;
                        r.token = None;
                        r.public_url = None;
                        r.allowed_host = None;
                        r.child = None;
                        r.status = "Tunnel stopped".into();
                        if !found_url {
                            r.error = Some("cloudflared exited before opening a tunnel".into());
                        }
                    }
                }
            });
        }
        Ok(snap)
    }
    fn snapshot(&self, is_remote: bool) -> Value {
        if is_remote {
            return json!({
                "is_remote": true,
                "enabled": self.enabled,
                "allow_controls": self.allow_controls
            });
        }
        let phone_url = match (&self.public_url, &self.token) {
            (Some(u), Some(t)) => Some(format!("{u}/auth?token={t}")),
            _ => None,
        };
        json!({
            "is_remote": false,
            "enabled": self.enabled,
            "allow_controls": self.allow_controls,
            "status": self.status,
            "error": self.error,
            "public_url": self.public_url,
            "phone_url": phone_url,
            "token": self.token
        })
    }
}
enum RequestAuth {
    Local,
    RemoteUnauth,
    RemoteAuthed { host: String, allow_controls: bool },
    Forbidden,
}
fn local_host(head: &str) -> bool {
    matches!(
        header(head, "Host"),
        Some("127.0.0.1:8788" | "localhost:8788")
    )
}
fn classify_request(head: &str, remote: &Arc<Mutex<RemoteAccess>>) -> RequestAuth {
    if local_host(head) {
        return RequestAuth::Local;
    }
    let Some(host) = header(head, "Host").map(|h| h.trim().to_ascii_lowercase()) else {
        return RequestAuth::Forbidden;
    };
    let Ok(r) = remote.lock() else {
        return RequestAuth::Forbidden;
    };
    if !r.enabled {
        return RequestAuth::Forbidden;
    }
    if r.allowed_host.as_deref() != Some(host.as_str()) {
        return RequestAuth::Forbidden;
    }
    let authed = match (cookie_value(head, SESSION_COOKIE), r.token.as_deref()) {
        (Some(c), Some(t)) => ct_eq(c, t),
        _ => false,
    };
    if authed {
        RequestAuth::RemoteAuthed {
            host,
            allow_controls: r.allow_controls,
        }
    } else {
        RequestAuth::RemoteUnauth
    }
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
fn authorized_action_for(head: &str, auth: &RequestAuth, allow_remote: bool) -> bool {
    match auth {
        RequestAuth::Local => authorized_action(head),
        RequestAuth::RemoteAuthed {
            host,
            allow_controls,
        } if allow_remote && *allow_controls => {
            let origin_ok = header(head, "Origin").is_some_and(|o| {
                let o = o.trim().to_ascii_lowercase();
                o == format!("{}{host}", concat!("https", "://"))
                    || o == format!("{}{host}", concat!("http", "://"))
            });
            origin_ok
                && header(head, "X-Prediction-Arb-Action") == Some("local-ui")
                && header(head, "Content-Type").is_some_and(|s| s.starts_with("application/json"))
        }
        _ => false,
    }
}
fn apply_remote_action(body: &str, remote: &Arc<Mutex<RemoteAccess>>) -> Result<Value> {
    let value: Value = serde_json::from_str(body)?;
    let action = value
        .get("action")
        .and_then(Value::as_str)
        .context("missing remote action")?;
    match action {
        "start" | "rotate" => {
            let allow_controls = value
                .get("allow_controls")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let snap = RemoteAccess::start(remote, allow_controls)?;
            Ok(json!({
                "ok": true,
                "remote": snap,
                "message": if action == "rotate" {"Rotating remote phone link..."} else {"Starting remote phone tunnel..."}
            }))
        }
        "stop" => {
            let mut r = remote
                .lock()
                .map_err(|_| anyhow::anyhow!("remote access unavailable"))?;
            r.stop();
            Ok(json!({
                "ok": true,
                "remote": r.snapshot(false),
                "message": "Remote phone access stopped"
            }))
        }
        "controls" => {
            let allow_controls = value
                .get("allow_controls")
                .and_then(Value::as_bool)
                .context("missing allow_controls boolean")?;
            let mut r = remote
                .lock()
                .map_err(|_| anyhow::anyhow!("remote access unavailable"))?;
            r.allow_controls = allow_controls;
            Ok(json!({
                "ok": true,
                "remote": r.snapshot(false),
                "message": if allow_controls {"Remote phone controls enabled"} else {"Remote phone set to read-only"}
            }))
        }
        _ => anyhow::bail!("Unsupported remote access action"),
    }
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
    remote: &Arc<Mutex<RemoteAccess>>,
) -> Result<()> {
    let request_started = std::time::Instant::now();
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let (head, body) = read_request(&mut stream)?;
    let path = head.lines().next().unwrap_or("");
    let auth = classify_request(&head, remote);
    let mut extra_headers = String::new();
    let (code, kind, body) = match &auth {
        RequestAuth::Forbidden => ("403 Forbidden", "text/plain", "Local dashboard only".into()),
        _ if path.starts_with("GET /auth?") => {
            let valid = auth_query_token(path).is_some_and(|supplied| {
                remote
                    .lock()
                    .ok()
                    .and_then(|r| {
                        r.enabled
                            .then(|| r.token.as_deref().is_some_and(|t| ct_eq(supplied, t)))
                    })
                    .unwrap_or(false)
            });
            if valid {
                let tok = auth_query_token(path).unwrap_or("");
                let secure = if matches!(auth, RequestAuth::Local) {
                    ""
                } else {
                    "; Secure"
                };
                extra_headers.push_str(&format!(
                    "Location: /\r\nSet-Cookie: {SESSION_COOKIE}={tok}; Path=/; HttpOnly; SameSite=Lax{secure}; Max-Age=86400\r\n"
                ));
                ("302 Found", "text/plain", "Redirecting...".into())
            } else {
                (
                    "403 Forbidden",
                    "text/plain",
                    "Invalid or expired remote access link".into(),
                )
            }
        }
        RequestAuth::RemoteUnauth => match path {
            "GET / HTTP/1.1" | "GET / HTTP/1.0" => (
                "401 Unauthorized",
                "text/html; charset=utf-8",
                REMOTE_LOGIN_HTML.to_owned(),
            ),
            _ => (
                "401 Unauthorized",
                "application/json",
                json!({"ok":false,"message":"Remote session required"}).to_string(),
            ),
        },
        RequestAuth::Local | RequestAuth::RemoteAuthed { .. } => {
            let is_remote = !matches!(auth, RequestAuth::Local);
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
                    let remote_snap = remote
                        .lock()
                        .map(|r| r.snapshot(is_remote))
                        .unwrap_or_else(|_| json!({"is_remote": is_remote, "enabled": false}));
                    ("200 OK","application/json",json!({"mode":"NO LIVE TRADING","scanner_running":scanner_running,"paper_balance":paper_balance as f64/1_000_000.0,"revision":revision,"threshold":threshold as f64/1_000_000.0,"interval":state["polling"]["interval_secs"].as_u64().unwrap_or(interval),"live":state,"ws":ws.status_summary(),"remote":remote_snap,"rows":data["rows"],"prices":data["prices"],"forward":data["forward"],"paper":paper,"bonding":bonding,"storage_error":storage_error,"process_memory_bytes":process_memory_bytes(),"active_log_bytes":crate::controls::LOGS.iter().filter_map(|p| fs::metadata(p).ok().map(|m|m.len())).sum::<u64>(),"dashboard_ms":request_started.elapsed().as_millis(),"telemetry":crate::telemetry::recent_summary(paper["history"][0]["time"].as_u64())}).to_string())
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
                "POST /api/remote HTTP/1.1" => {
                    if !authorized_action_for(&head, &auth, false) {
                        (
                            "403 Forbidden",
                            "application/json",
                            json!({"ok":false,"message":"Only the local desktop dashboard can manage remote access"}).to_string(),
                        )
                    } else {
                        match apply_remote_action(&body, remote) {
                            Ok(v) => ("200 OK", "application/json", v.to_string()),
                            Err(e) => (
                                "400 Bad Request",
                                "application/json",
                                json!({"ok":false,"message":e.to_string()}).to_string(),
                            ),
                        }
                    }
                }
                "POST /api/ws-keys HTTP/1.1" => {
                    if !authorized_action_for(&head, &auth, false) {
                        (
                            "403 Forbidden",
                            "application/json",
                            json!({"ok":false,"message":"Only the local dashboard can change API keys"}).to_string(),
                        )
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
                    if !authorized_action_for(&head, &auth, true) {
                        let msg = if is_remote {
                            "Remote dashboard is read-only — enable remote controls on desktop"
                        } else {
                            "Only the local dashboard can change settings"
                        };
                        (
                            "403 Forbidden",
                            "application/json",
                            json!({"ok":false,"message":msg}).to_string(),
                        )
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
        }
    };
    write!(stream,"HTTP/1.1 {code}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nContent-Security-Policy: default-src 'self'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'\r\n{extra_headers}\r\n",body.len())?;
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
    let remote = Arc::new(Mutex::new(RemoteAccess::default()));
    if std::env::var("PRED_REMOTE_ACCESS")
        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
    {
        let allow_controls = std::env::var("PRED_REMOTE_ALLOW_CONTROLS")
            .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"));
        if let Err(e) = RemoteAccess::start(&remote, allow_controls) {
            eprintln!("Remote access not started: {e:#}");
        }
    }
    for _ in 0..4 {
        let (live, controls, ws, receiver, cache, remote) = (
            live.clone(),
            controls.clone(),
            ws.clone(),
            receiver.clone(),
            cache.clone(),
            remote.clone(),
        );
        std::thread::spawn(move || loop {
            let stream = match receiver.lock().unwrap().recv() {
                Ok(s) => s,
                Err(_) => break,
            };
            let _ = serve(
                stream, &live, &controls, &ws, threshold, interval, &cache, &remote,
            );
        });
    }
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            // Excess clients can retry; normal dashboard polling never overlaps.
            let _ = sender.try_send(stream);
        }
    });
    println!("Dashboard: http://127.0.0.1:8788 (enable Remote phone access in sidebar or set PRED_REMOTE_ACCESS=1). Ctrl+C stops application.");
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
            let remote = Arc::new(Mutex::new(RemoteAccess::default()));
            for _ in 0..2 {
                let (stream, _) = listener.accept().unwrap();
                serve(stream, &live, &controls, &ws, 20_000, 5, &cache, &remote).unwrap();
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
    #[test]
    fn cookie_value_skips_malformed_segments() {
        let head = "GET / HTTP/1.1\r\nCookie: strayflag; ; pred_arb_session=tok123; other=1";
        assert_eq!(cookie_value(head, SESSION_COOKIE), Some("tok123"));
    }
    #[test]
    fn remote_access_requires_token_cookie_and_enforces_read_only_and_local_only_routes() {
        let scheme = concat!("https", "://");
        let suffix = concat!(".", "trycloudflare", ".", "com");
        let sample_host = format!("test-phone{suffix}");
        let sample_url = format!("{scheme}{sample_host}");
        assert_eq!(
            extract_tunnel_url(&format!("2026-12-31 INF |  {sample_url}  |")),
            Some(sample_url.clone())
        );
        let root = std::env::temp_dir().join(format!(
            "arb-remote-{}-{}",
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
        let live = Arc::new(Mutex::new(json!({"status":"fixture"})));
        let ws = crate::ws::WsHub::start();
        let remote = Arc::new(Mutex::new(RemoteAccess {
            enabled: true,
            allow_controls: false,
            token: Some("secret-tok-123".into()),
            public_url: Some(sample_url.clone()),
            allowed_host: Some(sample_host.clone()),
            status: "Live".into(),
            error: None,
            child: None,
            generation: 1,
        }));
        let send = |req: &str| -> String {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let (live, controls, ws, remote) =
                (live.clone(), controls.clone(), ws.clone(), remote.clone());
            let worker = std::thread::spawn(move || {
                let cache = Mutex::new(ResearchCache::default());
                let (stream, _) = listener.accept().unwrap();
                serve(stream, &live, &controls, &ws, 20_000, 5, &cache, &remote).unwrap();
            });
            let mut socket = TcpStream::connect(addr).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            socket.write_all(req.as_bytes()).unwrap();
            let mut resp = String::new();
            socket.read_to_string(&mut resp).unwrap();
            worker.join().unwrap();
            resp
        };
        let other_host = format!("other-host{suffix}");
        let r = send(&format!(
            "GET / HTTP/1.1\r\nHost: {other_host}\r\nConnection: close\r\n\r\n"
        ));
        assert!(r.starts_with("HTTP/1.1 403 Forbidden"));
        let r = send(&format!(
            "GET / HTTP/1.1\r\nHost: {sample_host}\r\nConnection: close\r\n\r\n"
        ));
        assert!(r.starts_with("HTTP/1.1 401 Unauthorized"));
        assert!(r.contains("Unlock dashboard"));
        let r = send(&format!(
            "GET /auth?token=wrong HTTP/1.1\r\nHost: {sample_host}\r\nConnection: close\r\n\r\n"
        ));
        assert!(r.starts_with("HTTP/1.1 403 Forbidden"));
        let r = send(&format!("GET /auth?token=secret-tok-123 HTTP/1.1\r\nHost: {sample_host}\r\nConnection: close\r\n\r\n"));
        assert!(r.starts_with("HTTP/1.1 302 Found"));
        assert!(r.contains(
            "Set-Cookie: pred_arb_session=secret-tok-123; Path=/; HttpOnly; SameSite=Lax; Secure"
        ));
        let r = send(&format!("GET /api/state HTTP/1.1\r\nHost: {sample_host}\r\nCookie: pred_arb_session=secret-tok-123\r\nConnection: close\r\n\r\n"));
        assert!(r.starts_with("HTTP/1.1 200 OK"));
        assert!(r.contains("\"is_remote\":true"));
        assert!(!r.contains("secret-tok-123"));
        let body = r#"{"running":false}"#;
        let post_scanner = format!(
            "POST /api/scanner HTTP/1.1\r\nHost: {sample_host}\r\nOrigin: {sample_url}\r\nCookie: pred_arb_session=secret-tok-123\r\nX-Prediction-Arb-Action: local-ui\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let r = send(&post_scanner);
        assert!(r.starts_with("HTTP/1.1 403 Forbidden"));
        remote.lock().unwrap().allow_controls = true;
        let r = send(&post_scanner);
        assert!(r.starts_with("HTTP/1.1 200 OK"));
        let ws_body = r#"{"venue":"poly","action":"clear"}"#;
        let post_ws = format!(
            "POST /api/ws-keys HTTP/1.1\r\nHost: {sample_host}\r\nOrigin: {sample_url}\r\nCookie: pred_arb_session=secret-tok-123\r\nX-Prediction-Arb-Action: local-ui\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ws_body}",
            ws_body.len()
        );
        assert!(send(&post_ws).starts_with("HTTP/1.1 403 Forbidden"));
        let rem_body = r#"{"action":"stop"}"#;
        let post_rem = format!(
            "POST /api/remote HTTP/1.1\r\nHost: {sample_host}\r\nOrigin: {sample_url}\r\nCookie: pred_arb_session=secret-tok-123\r\nX-Prediction-Arb-Action: local-ui\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{rem_body}",
            rem_body.len()
        );
        assert!(send(&post_rem).starts_with("HTTP/1.1 403 Forbidden"));
        fs::remove_file(root.join(crate::paper::FILE)).unwrap();
        fs::remove_dir(root).unwrap();
    }
}
