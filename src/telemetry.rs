use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, VecDeque},
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const FILE: &str = "research-telemetry.jsonl";
static WRITER: Mutex<()> = Mutex::new(());
static NEXT_ID: AtomicU64 = AtomicU64::new(0);
const ROTATE_BYTES: u64 = 25 * 1024 * 1024;
const ROTATE_AGE: Duration = Duration::from_secs(86400);
#[derive(Default)]
struct Recent {
    epoch: u64,
    initialized: bool,
    file_started_at: Option<SystemTime>,
    scans: VecDeque<Value>,
}
static RECENT: Mutex<Recent> = Mutex::new(Recent {
    epoch: 0,
    initialized: false,
    file_started_at: None,
    scans: VecDeque::new(),
});
pub fn writer_lock() -> Result<std::sync::MutexGuard<'static, ()>> {
    WRITER
        .lock()
        .map_err(|_| anyhow::anyhow!("telemetry writer unavailable"))
}
fn refresh_recent(recent: &mut Recent) {
    let epoch = crate::controls::ARCHIVE_EPOCH.load(Ordering::Acquire);
    if !recent.initialized || recent.epoch != epoch {
        recent.scans = tail_scans(FILE, 240).into();
        recent.file_started_at = None;
        recent.epoch = epoch;
        recent.initialized = true;
    }
}
fn read_full(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match r.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}
fn streams_equal(mut a: impl Read, mut b: impl Read) -> std::io::Result<bool> {
    let mut ba = [0u8; 65536];
    let mut bb = [0u8; 65536];
    loop {
        let na = read_full(&mut a, &mut ba)?;
        let nb = read_full(&mut b, &mut bb)?;
        if na != nb || ba[..na] != bb[..nb] {
            return Ok(false);
        }
        if na == 0 {
            return Ok(true);
        }
    }
}
fn compress_archive(archive: &std::path::Path) -> Result<()> {
    let archive = archive.canonicalize()?;
    let raw = archive.join(FILE);
    let partial = archive.join("research-telemetry.tar.gz.part");
    let packed = archive.join("research-telemetry.tar.gz");
    fn tar() -> std::process::Command {
        let mut cmd = std::process::Command::new("tar");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000);
        }
        cmd
    }
    let result = (|| -> Result<()> {
        let status = tar()
            .current_dir(&archive)
            .arg("-czf")
            .arg("research-telemetry.tar.gz.part")
            .arg(FILE)
            .status()?;
        anyhow::ensure!(status.success(), "tar compression failed");
        let mut child = tar()
            .current_dir(&archive)
            .arg("-xOf")
            .arg("research-telemetry.tar.gz.part")
            .arg(FILE)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        let stdout = child
            .stdout
            .take()
            .context("capture tar verification output")?;
        let raw_file = File::open(&raw)?;
        let matched = streams_equal(stdout, raw_file)?;
        let verify_status = child.wait()?;
        anyhow::ensure!(
            verify_status.success() && matched,
            "compressed telemetry verification failed"
        );
        std::fs::rename(&partial, &packed)?;
        // Only replace the raw copy after verifying every byte of the compressed copy.
        std::fs::remove_file(&raw)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    result
}
fn should_rotate(bytes: u64, additional: u64, limit: u64, age: Duration) -> bool {
    bytes > 0 && (bytes.saturating_add(additional) > limit || age >= ROTATE_AGE)
}
fn rotate_if_needed(
    path: &std::path::Path,
    additional: u64,
    limit: u64,
    now: SystemTime,
    started_at: &mut Option<SystemTime>,
) -> Result<bool> {
    let meta = match std::fs::metadata(path) {
        Ok(v) => v,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            *started_at = Some(now);
            return Ok(false);
        }
        Err(e) => return Err(e.into()),
    };
    // Track active file start time in memory so Windows NTFS file-system tunneling
    // (which copies the old file's creation timestamp onto a quickly recreated file)
    // cannot trigger repeated rotations after 24 hours.
    let created =
        *started_at.get_or_insert_with(|| meta.created().ok().filter(|&t| t <= now).unwrap_or(now));
    let age = now.duration_since(created).unwrap_or_default();
    if !should_rotate(meta.len(), additional, limit, age) {
        return Ok(false);
    }
    let parent = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let archive = parent.join(format!(
        "history-archive-telemetry-{}-{}",
        now.duration_since(UNIX_EPOCH)?.as_nanos(),
        std::process::id()
    ));
    std::fs::create_dir(&archive)?;
    if let Err(e) = std::fs::rename(path, archive.join(FILE)) {
        let _ = std::fs::remove_dir(&archive);
        return Err(e).context("rotate telemetry without deleting existing history");
    }
    *started_at = Some(now);
    #[cfg(test)]
    compress_archive(&archive)?;
    #[cfg(not(test))]
    std::thread::spawn(move || {
        if let Err(e) = compress_archive(&archive) {
            eprintln!("Telemetry archive retained uncompressed: {e:#}");
        }
    });
    Ok(true)
}
pub fn append(value: &Value) -> Result<()> {
    let _guard = writer_lock()?;
    let mut recent = RECENT
        .lock()
        .map_err(|_| anyhow::anyhow!("telemetry cache unavailable"))?;
    refresh_recent(&mut recent);
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    // Preserve the previous log even if rotation fails; still attempt the append.
    if let Err(e) = rotate_if_needed(
        std::path::Path::new(FILE),
        line.len() as u64,
        ROTATE_BYTES,
        SystemTime::now(),
        &mut recent.file_started_at,
    ) {
        eprintln!("Telemetry rotation delayed: {e:#}");
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(FILE)
        .context("open telemetry log")?;
    file.write_all(&line)?;
    file.flush()?;
    if value["kind"] == "scan" {
        recent.scans.push_back(value.clone());
        if recent.scans.len() > 240 {
            recent.scans.pop_front();
        }
    }
    Ok(())
}
pub fn phase(seconds: u64) -> &'static str {
    match seconds {
        721.. => "OPENING",
        301..=720 => "MID_WINDOW",
        61..=300 => "LATE_WINDOW",
        1..=60 => "FINAL_MINUTE",
        _ => "EXPIRED",
    }
}
pub fn market_fields(m: &crate::markets::Market, at: u64) -> Value {
    let left = m.window_end.saturating_sub(at);
    json!({"asset":m.asset.name(),"venue":m.venue.name(),"market_id":m.id,"window_start":m.window_start,
        "window_end":m.window_end,"seconds_remaining":left,"phase":phase(left),"observed":at})
}
pub const GIT_COMMIT: &str = env!("GIT_COMMIT_HASH");
pub fn config_tag(
    bond: crate::bonding::BondPolicy,
    lead: crate::leading::LeadPolicy,
    arb_tp_bps: u64,
    delay_ms: u64,
    slip_micro: u64,
) -> String {
    format!(
        "v{}+{}|delay={}ms|slip={}|bond={}s/{}-{}c/{}bps/alloc={}%/early={}|lead={}-{}c/gap{}/spot{}/req_spot={}/fk_flag={}c/tp{}/sl{}|arbtp={}",
        env!("CARGO_PKG_VERSION"),
        GIT_COMMIT,
        delay_ms,
        slip_micro,
        bond.window_secs,
        bond.min_price / 10_000,
        bond.max_price / 10_000,
        bond.min_move_bps,
        bond.max_poly_alloc_pct,
        u8::from(bond.early_tier_enabled),
        lead.min_price / 10_000,
        lead.max_price / 10_000,
        lead.min_gap_micro / 10_000,
        lead.min_spot_impulse_bps,
        u8::from(lead.require_spot_impulse),
        crate::leading::MAX_DROP_PER_CONTRACT_MICRO / 10_000,
        crate::leading::MIN_TP_BPS,
        crate::leading::STOP_LOSS_BPS,
        arb_tp_bps,
    )
}
pub fn log_session_start(
    revision: u64,
    scan_secs: u64,
    bond: crate::bonding::BondPolicy,
    lead: crate::leading::LeadPolicy,
    arb_enabled: bool,
    lead_enabled: bool,
    arb_tp_bps: u64,
    delay_ms: u64,
    slip_micro: u64,
) -> Result<()> {
    append(&json!({
        "schema": 1,
        "version": env!("CARGO_PKG_VERSION"),
        "git_commit": GIT_COMMIT,
        "kind": "session_start",
        "time": crate::now(),
        "revision": revision,
        "config_tag": config_tag(bond, lead, arb_tp_bps, delay_ms, slip_micro),
        "config": {
            "scan_secs": scan_secs,
            "delay_ms": delay_ms,
            "slip_micro": slip_micro,
            "arb_enabled": arb_enabled,
            "arb_tp_bps": arb_tp_bps,
            "lead_enabled": lead_enabled,
            "bond_policy": {
                "enabled": bond.enabled,
                "window_secs": bond.window_secs,
                "min_price_micro": bond.min_price,
                "max_price_micro": bond.max_price,
                "max_poly_alloc_pct": bond.max_poly_alloc_pct,
                "min_move_bps": bond.min_move_bps,
                "early_tier_enabled": bond.early_tier_enabled,
                "early_tier_window_secs": crate::bonding::EARLY_TIER_WINDOW_SECS,
                "early_tier_min_price_micro": crate::bonding::EARLY_TIER_MIN_PRICE,
                "early_tier_max_price_micro": crate::bonding::EARLY_TIER_MAX_PRICE,
            },
            "lead_policy": {
                "enabled": lead.enabled,
                "min_gap_micro": lead.min_gap_micro,
                "pure_cross_gap_micro": lead.pure_cross_gap_micro,
                "min_spot_impulse_bps": lead.min_spot_impulse_bps,
                "require_spot_impulse": lead.require_spot_impulse,
                "min_price_micro": lead.min_price,
                "max_price_micro": lead.max_price,
                "min_secs_left": lead.min_secs_left,
                "max_secs_left": lead.max_secs_left,
                "max_trade_usd_micro": lead.max_trade_usd,
                "max_venue_pct": lead.max_venue_pct,
                "min_tp_bps": crate::leading::MIN_TP_BPS,
                "stop_loss_bps": crate::leading::STOP_LOSS_BPS,
                "falling_knife_flag_micro": crate::leading::MAX_DROP_PER_CONTRACT_MICRO,
            },
        },
    }))
}
pub struct ScanAudit {
    start: Instant,
    pub value: Value,
    done: bool,
}
impl ScanAudit {
    pub fn new(revision: u64) -> Self {
        Self {
            start: Instant::now(),
            done: false,
            value: json!({"schema":1,"version":env!("CARGO_PKG_VERSION"),"git_commit":GIT_COMMIT,"kind":"scan",
            "scan_id":format!("{}-{}-{}",crate::now(),std::process::id(),NEXT_ID.fetch_add(1,Ordering::Relaxed)),
            "started":crate::now(),"revision":revision,"books":[],"slots":[],"decisions":[],"marks":[],"forward":[],"priority":[],"bonds":[],"leads":[]}),
        }
    }
    pub fn push(&mut self, key: &str, value: Value) {
        if let Some(a) = self.value[key].as_array_mut() {
            a.push(value)
        }
    }
    pub fn finish(&mut self, status: &str, error: Option<String>) -> Result<()> {
        self.value["status"] = json!(status);
        self.value["error"] = json!(error);
        self.value["finished"] = json!(crate::now());
        self.value["duration_ms"] = json!(self.start.elapsed().as_millis() as u64);
        self.done = true;
        append(&self.value)
    }
}
impl Drop for ScanAudit {
    fn drop(&mut self) {
        if !self.done {
            if let Err(e) = self.finish(
                "INTERRUPTED",
                Some("scan interrupted before completion".into()),
            ) {
                eprintln!("telemetry: {e:#}")
            }
        }
    }
}
fn tail_scans(path: &str, limit: usize) -> Vec<Value> {
    let Ok(mut f) = File::open(path) else {
        return vec![];
    };
    let Ok(size) = f.metadata().map(|m| m.len()) else {
        return vec![];
    };
    let start = size.saturating_sub(4 * 1024 * 1024);
    if f.seek(SeekFrom::Start(start)).is_err() {
        return vec![];
    }
    let mut bytes = Vec::new();
    if f.read_to_end(&mut bytes).is_err() {
        return vec![];
    }
    if start > 0 {
        if let Some(n) = bytes.iter().position(|b| *b == b'\n') {
            bytes.drain(..=n);
        } else {
            return vec![];
        }
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut rows: Vec<Value> = text
        .lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["kind"] == "scan")
        .take(limit)
        .collect();
    rows.reverse();
    rows
}
pub fn summarize(scans: &[Value], session: Option<u64>) -> Value {
    let mut venue: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut by_phase: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut reasons: BTreeMap<String, u64> = BTreeMap::new();
    let mut liquidation = vec![];
    let mut priority_counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut peak: Option<f64> = None;
    let mut drawdown = 0.0f64;
    for scan in scans {
        for p in scan["priority"].as_array().into_iter().flatten() {
            if let (Some(action), Some(status)) = (p["action"].as_str(), p["status"].as_str()) {
                *priority_counts
                    .entry(format!("{action} {status}"))
                    .or_default() += 1;
            }
        }
        for slot in scan["slots"].as_array().into_iter().flatten() {
            let v = slot["venue"].as_str().unwrap_or("unknown");
            let ok = slot["status"] == "USABLE";
            let e = venue.entry(v.to_string()).or_default();
            e.0 += 1;
            e.1 += u64::from(ok);
            let phase = slot["phase"].as_str().unwrap_or("UNKNOWN");
            let p = by_phase.entry(format!("{v} | {phase}")).or_default();
            p.0 += 1;
            p.1 += u64::from(ok);
            if !ok {
                *reasons
                    .entry(format!(
                        "{v}: {}",
                        slot["status"].as_str().unwrap_or("UNKNOWN")
                    ))
                    .or_default() += 1;
            }
        }
        if session.is_some() && scan["portfolio"]["session_started"].as_u64() == session {
            if let Some(v) = scan["portfolio"]["liquidation_usd"].as_f64() {
                peak = Some(peak.map_or(v, |x| x.max(v)));
                if let Some(h) = peak.filter(|h| *h > 0.0) {
                    drawdown = drawdown.max((h - v) / h * 100.0)
                }
                liquidation.push(json!({"time":scan["finished"],"value":v}));
            } else {
                liquidation.push(json!({"time":scan["finished"],"value":Value::Null}));
            }
        }
    }
    let rates = |map: BTreeMap<String, (u64, u64)>| {
        map.into_iter().map(|(name,(total,usable))|json!({"name":name,"total":total,"usable":usable,"pct":100.0*usable as f64/total as f64})).collect::<Vec<_>>()
    };
    json!({"scans":scans.len(),"venues":rates(venue),"phases":rates(by_phase),"reasons":reasons,"liquidation":liquidation,"priority":priority_counts,
          "drawdown_pct":if peak.is_some(){Some(drawdown)}else{None}})
}
pub fn recent_summary(session: Option<u64>) -> Value {
    let Ok(_guard) = writer_lock() else {
        return summarize(&[], session);
    };
    let Ok(mut recent) = RECENT.lock() else {
        return summarize(&[], session);
    };
    refresh_recent(&mut recent);
    summarize(recent.scans.make_contiguous(), session)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rotation_thresholds() {
        assert!(!should_rotate(0, 100, 25, ROTATE_AGE));
        assert!(!should_rotate(24, 1, 25, Duration::ZERO));
        assert!(should_rotate(24, 2, 25, Duration::ZERO));
        assert!(should_rotate(1, 1, 25, ROTATE_AGE));
    }
    #[test]
    fn rotation_resets_start_time_against_windows_ntfs_tunneling() {
        let root = std::env::temp_dir().join(format!(
            "arb-telemetry-tunnel-{}-{}",
            std::process::id(),
            crate::now()
        ));
        std::fs::create_dir(&root).unwrap();
        let log = root.join(FILE);
        std::fs::write(&log, b"{\"kind\":\"scan\"}\n").unwrap();
        let now = SystemTime::now();
        let mut started_at = Some(now - ROTATE_AGE);
        assert!(rotate_if_needed(&log, 16, ROTATE_BYTES, now, &mut started_at).unwrap());
        assert_eq!(started_at, Some(now));
        // Recreate immediately (Windows NTFS tunneling may preserve the old created() timestamp).
        std::fs::write(&log, b"{\"kind\":\"scan\"}\n").unwrap();
        let five_secs_later = now + Duration::from_secs(5);
        assert!(
            !rotate_if_needed(&log, 16, ROTATE_BYTES, five_secs_later, &mut started_at).unwrap()
        );
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn compression_roundtrip_preserves_every_byte() {
        let root = std::env::temp_dir().join(format!(
            "arb-telemetry-compress-{}-{}",
            std::process::id(),
            crate::now()
        ));
        std::fs::create_dir(&root).unwrap();
        let raw = root.join(FILE);
        std::fs::write(&raw, b"{\"kind\":\"scan\"}\n").unwrap();
        if std::process::Command::new("tar")
            .arg("--version")
            .output()
            .is_ok()
        {
            compress_archive(&root).unwrap();
            assert!(root.join("research-telemetry.tar.gz").is_file());
            assert!(!raw.exists());
            std::fs::remove_file(root.join("research-telemetry.tar.gz")).unwrap();
        } else {
            std::fs::remove_file(raw).unwrap();
        }
        std::fs::remove_dir(root).unwrap();
    }
    #[test]
    fn phase_boundaries_and_coverage() {
        assert_eq!(phase(900), "OPENING");
        assert_eq!(phase(720), "MID_WINDOW");
        assert_eq!(phase(300), "LATE_WINDOW");
        assert_eq!(phase(60), "FINAL_MINUTE");
        assert_eq!(phase(0), "EXPIRED");
        let scan = json!({"slots":[{"venue":"Kalshi","status":"USABLE","phase":"LATE_WINDOW"},{"venue":"Polymarket US","status":"BOOK_REJECTED","phase":"LATE_WINDOW"}],"portfolio":{"session_started":1,"liquidation_usd":10.0},"finished":1});
        let next = json!({"slots":[{"venue":"Polymarket US","status":"USABLE","phase":"LATE_WINDOW"}],"portfolio":{"session_started":1,"liquidation_usd":9.0},"finished":2});
        let s = summarize(&[scan, next], Some(1));
        assert_eq!(s["venues"][1]["pct"], 50.0);
        assert_eq!(s["drawdown_pct"], 10.0);
    }
}
