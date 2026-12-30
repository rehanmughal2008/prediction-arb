use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::Instant,
};

pub const FILE: &str = "research-telemetry.jsonl";
static WRITER: Mutex<()> = Mutex::new(());
static NEXT_ID: AtomicU64 = AtomicU64::new(0);
pub fn append(value: &Value) -> Result<()> {
    let _guard = WRITER
        .lock()
        .map_err(|_| anyhow::anyhow!("telemetry writer unavailable"))?;
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(FILE)
        .context("open telemetry log")?;
    file.write_all(&line)?;
    file.flush()?;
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
            value: json!({"schema":1,"kind":"scan",
            "scan_id":format!("{}-{}-{}",crate::now(),std::process::id(),NEXT_ID.fetch_add(1,Ordering::Relaxed)),
            "started":crate::now(),"revision":revision,"books":[],"slots":[],"decisions":[],"marks":[],"forward":[],"priority":[]}),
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
    summarize(&tail_scans(FILE, 240), session)
}

#[cfg(test)]
mod tests {
    use super::*;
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
