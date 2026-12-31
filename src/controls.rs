use anyhow::{bail, ensure, Context, Result};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
pub const LOGS: [&str; 7] = [
    crate::research_db::FILE,
    "research-logs.db-wal",
    "research-logs.db-shm",
    "btc-eth-15m-markets.csv",
    "btc-eth-15m-forward.csv",
    "btc-eth-15m-prices.csv",
    crate::telemetry::FILE,
];
pub const HISTORY_DIR: &str = "history";
pub fn create_next_history_dir(root: &Path) -> Result<(String, PathBuf)> {
    let base = root.join(HISTORY_DIR);
    fs::create_dir_all(&base).context("could not create history directory")?;
    let mut max_id = 0u64;
    for entry in fs::read_dir(&base).context("could not read history directory")? {
        let entry = entry?;
        if let Some(n) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u64>().ok())
        {
            max_id = max_id.max(n);
        }
    }
    let mut next = max_id.saturating_add(1);
    loop {
        let archive = base.join(next.to_string());
        match fs::create_dir(&archive) {
            Ok(()) => return Ok((format!("{HISTORY_DIR}/{next}"), archive)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                next = next.checked_add(1).context("history archive id overflow")?;
            }
            Err(e) => return Err(e).context("could not create history archive"),
        }
    }
}
pub static RESEARCH_IO: Mutex<()> = Mutex::new(());
pub static ARCHIVE_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub type Shared = Arc<Mutex<Controls>>;
pub struct Controls {
    pub paper: u128,
    pub ledger: crate::paper::Ledger,
    pub revision: u64,
    pub scanner_running: bool,
    root: PathBuf,
}
impl Controls {
    pub fn new(root: &Path, default: u128, explicit: bool) -> Result<Self> {
        let root = root.canonicalize()?;
        let saved = if explicit {
            None
        } else {
            fs::read_to_string(root.join("dashboard-settings.json"))
                .ok()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                .and_then(|v| {
                    v.get("paper_usdc")
                        .and_then(|v| v.as_str())
                        .and_then(|s| parse_balance(s).ok())
                })
        };
        let initial = saved.unwrap_or(default) as u64;
        let now = crate::now();
        let ledger = crate::paper::Ledger::load(&root, initial, now)?;
        Ok(Self {
            paper: u128::from(ledger.starting()),
            ledger,
            revision: 0,
            scanner_running: true,
            root,
        })
    }
    pub fn set_balance(&mut self, amount: u128) -> Result<()> {
        ensure!(
            (1_000_000..=100_000_000_000).contains(&amount),
            "Starting balance must be between 1 and 100000 USD"
        );
        let next = self.revision.checked_add(1).context("revision overflow")?;
        self.ledger.reset(amount as u64, crate::now())?;
        self.paper = amount;
        self.revision = next;
        Ok(())
    }
    pub fn set_take_profit(&mut self, enabled: bool, bps: u64) -> Result<()> {
        let next = self.revision.checked_add(1).context("revision overflow")?;
        self.ledger.set_take_profit(enabled, bps)?;
        self.revision = next;
        Ok(())
    }
    pub fn set_bonding_policy(&mut self, policy: crate::bonding::BondPolicy) -> Result<()> {
        let next = self.revision.checked_add(1).context("revision overflow")?;
        self.ledger.set_bond_policy(policy)?;
        self.revision = next;
        Ok(())
    }
    pub fn set_strategies(
        &mut self,
        arb_enabled: Option<bool>,
        bond_enabled: Option<bool>,
        lead_enabled: Option<bool>,
    ) -> Result<()> {
        ensure!(
            arb_enabled.is_some() || bond_enabled.is_some() || lead_enabled.is_some(),
            "Specify arb_enabled, bond_enabled, and/or lead_enabled"
        );
        let next = self.revision.checked_add(1).context("revision overflow")?;
        if let Some(enabled) = arb_enabled {
            self.ledger.set_arb_enabled(enabled)?;
        }
        if let Some(enabled) = bond_enabled {
            let mut policy = self.ledger.bond_policy();
            policy.enabled = enabled;
            self.ledger.set_bond_policy(policy)?;
        }
        if let Some(enabled) = lead_enabled {
            self.ledger.set_lead_enabled(enabled)?;
        }
        self.revision = next;
        Ok(())
    }
    pub fn set_scanner_running(&mut self, running: bool) -> Result<()> {
        if self.scanner_running == running {
            return Ok(());
        }
        let next = self.revision.checked_add(1).context("revision overflow")?;
        self.ledger.set_running(running, crate::now())?;
        self.scanner_running = running;
        self.revision = next;
        Ok(())
    }
    pub fn set_rebalance_policy(&mut self, policy: crate::paper::RebalancePolicy) -> Result<()> {
        let next = self.revision.checked_add(1).context("revision overflow")?;
        self.ledger.set_rebalance_policy(policy)?;
        self.revision = next;
        Ok(())
    }
    pub fn archive_history(&mut self) -> Result<(usize, Option<String>)> {
        let next = self.revision.checked_add(1).context("revision overflow")?;
        let _io = RESEARCH_IO
            .lock()
            .map_err(|_| anyhow::anyhow!("research storage unavailable"))?;
        let _telemetry = crate::telemetry::writer_lock()?;
        let _ = crate::research_db::checkpoint(&self.root.join(crate::research_db::FILE));
        let mut files = Vec::new();
        for name in LOGS {
            match fs::symlink_metadata(self.root.join(name)) {
                Ok(meta) => {
                    ensure!(meta.file_type().is_file(), "{name} is not a regular file");
                    files.push(name);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        if files.is_empty() {
            return Ok((0, None));
        }
        let (dir_name, archive) = create_next_history_dir(&self.root)?;
        let mut moved = Vec::new();
        for &name in &files {
            if let Err(error) = fs::rename(self.root.join(name), archive.join(name)) {
                let mut rollback_failed = false;
                for &prev in moved.iter().rev() {
                    if fs::rename(archive.join(prev), self.root.join(prev)).is_err() {
                        rollback_failed = true;
                    }
                }
                if rollback_failed {
                    self.revision = next;
                    ARCHIVE_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Release);
                    bail!("Could not archive all logs; some may remain in {dir_name}. Close any app using them and inspect that folder.");
                }
                let _ = fs::remove_dir(&archive);
                return Err(error).context(format!(
                    "Could not move {name}. Close any app using the log file and retry."
                ));
            }
            moved.push(name);
        }
        self.revision = next;
        ARCHIVE_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Release);
        Ok((moved.len(), Some(dir_name)))
    }
}
pub fn parse_take_profit(s: &str) -> Result<u64> {
    let (whole, fraction) = s.trim().split_once('.').unwrap_or((s.trim(), ""));
    ensure!(
        !whole.is_empty()
            && whole.len() <= 3
            && fraction.len() <= 2
            && whole.bytes().all(|b| b.is_ascii_digit())
            && fraction.bytes().all(|b| b.is_ascii_digit()),
        "Enter a percentage from 0.01 to 100 with up to two decimal places"
    );
    let whole: u64 = whole.parse()?;
    let frac: u64 = if fraction.is_empty() {
        0
    } else {
        fraction.parse::<u64>()? * if fraction.len() == 1 { 10 } else { 1 }
    };
    let bps = whole * 100 + frac;
    ensure!(
        (1..=crate::paper::MAX_TAKE_PROFIT_BPS).contains(&bps),
        "Take-profit percentage out of range"
    );
    Ok(bps)
}
pub fn parse_balance(s: &str) -> Result<u128> {
    let s = s.trim();
    let mut p = s.split('.');
    let integer = p.next().unwrap_or("");
    let cents = p.next().unwrap_or("");
    ensure!(
        p.next().is_none()
            && !integer.is_empty()
            && integer.len() <= 6
            && cents.len() <= 2
            && integer.bytes().all(|b| b.is_ascii_digit())
            && cents.bytes().all(|b| b.is_ascii_digit()),
        "Enter a USD amount with up to two decimal places"
    );
    let whole: u128 = integer.parse()?;
    let frac: u128 = if cents.is_empty() {
        0
    } else {
        cents.parse::<u128>()? * if cents.len() == 1 { 10 } else { 1 }
    };
    let amount = whole * 1_000_000 + frac * 10_000;
    ensure!(
        (1_000_000..=100_000_000_000).contains(&amount),
        "Starting balance must be between 1 and 100000 USD"
    );
    Ok(amount)
}
pub fn lock_revision(shared: &Shared, rev: u64) -> Result<std::sync::MutexGuard<'_, Controls>> {
    let guard = shared
        .lock()
        .map_err(|_| anyhow::anyhow!("settings unavailable"))?;
    ensure!(
        guard.revision == rev,
        "settings changed; discarded prior scan"
    );
    Ok(guard)
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    #[test]
    fn exact_take_profit_percentage() {
        assert_eq!(parse_take_profit("3").unwrap(), 300);
        assert_eq!(parse_take_profit("2.75").unwrap(), 275);
        assert_eq!(parse_take_profit("0.01").unwrap(), 1);
        assert_eq!(parse_take_profit("100").unwrap(), 10_000);
        for bad in ["0", "-1", "3.001", "100.01", "NaN", "1e2"] {
            assert!(parse_take_profit(bad).is_err(), "{bad}");
        }
    }
    #[test]
    fn exact_balance() {
        assert_eq!(parse_balance("42.35").unwrap(), 42_350_000);
        assert!(parse_balance(".5").is_err());
        assert!(parse_balance("1.005").is_err());
        assert!(parse_balance("100001").is_err());
    }
    #[test]
    fn clear_archives_research_logs_and_preserves_paper_ledger() {
        let root = std::env::temp_dir().join(format!(
            "pred-arb-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        fs::write(root.join(crate::research_db::FILE), "sqlite").unwrap();
        fs::write(root.join("btc-eth-15m-markets.csv"), "sample").unwrap();
        fs::write(root.join("btc-eth-15m-prices.csv"), "prices").unwrap();
        fs::write(root.join("unrelated.csv"), "keep").unwrap();
        fs::write(root.join(crate::telemetry::FILE), "telemetry sample").unwrap();
        let mut c = Controls::new(&root, 100_000_000, true).unwrap();
        c.set_balance(55_500_000).unwrap();
        assert_eq!(c.paper, 55_500_000);
        assert!(Controls::new(&root, 100_000_000, false).is_err());
        let (n, dir) = c.archive_history().unwrap();
        assert_eq!(n, 4);
        assert!(!root.join(crate::research_db::FILE).exists());
        assert!(!root.join(crate::telemetry::FILE).exists());
        let dir = dir.unwrap();
        assert_eq!(dir, "history/1");
        let archive = root.join(&dir);
        assert_eq!(
            fs::read_to_string(archive.join(crate::research_db::FILE)).unwrap(),
            "sqlite"
        );
        assert_eq!(
            fs::read_to_string(archive.join("btc-eth-15m-markets.csv")).unwrap(),
            "sample"
        );
        assert_eq!(
            fs::read_to_string(archive.join("btc-eth-15m-prices.csv")).unwrap(),
            "prices"
        );
        assert!(!root.join("btc-eth-15m-markets.csv").exists());
        assert!(!root.join("btc-eth-15m-prices.csv").exists());
        assert!(root.join("unrelated.csv").exists());
        assert_eq!(c.ledger.cash(), 55_500_000);
        assert_eq!(c.revision, 2);
        assert_eq!(c.archive_history().unwrap(), (0, None));
        assert_eq!(c.revision, 2);
        let _ = fs::remove_file(archive.join(crate::research_db::FILE));
        let _ = fs::remove_file(archive.join("btc-eth-15m-markets.csv"));
        let _ = fs::remove_file(archive.join("btc-eth-15m-prices.csv"));
        assert!(!archive.join(crate::paper::FILE).exists());
        assert_eq!(
            fs::read_to_string(archive.join(crate::telemetry::FILE)).unwrap(),
            "telemetry sample"
        );
        let _ = fs::remove_file(archive.join(crate::telemetry::FILE));
        let _ = fs::remove_dir(archive);
        let _ = fs::remove_dir(root.join(HISTORY_DIR));
        let _ = fs::remove_file(root.join("unrelated.csv"));
        drop(c);
        assert_eq!(
            Controls::new(&root, 100_000_000, false).unwrap().paper,
            55_500_000
        );
        let _ = fs::remove_file(root.join(crate::paper::FILE));
        let _ = fs::remove_dir(root);
    }
}
