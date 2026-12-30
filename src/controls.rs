use anyhow::{bail, ensure, Context, Result};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
pub const LOGS: [&str; 3] = [
    "btc-eth-15m-markets.csv",
    "btc-eth-15m-forward.csv",
    "btc-eth-15m-prices.csv",
];
pub type Shared = Arc<Mutex<Controls>>;
pub struct Controls {
    pub paper: u128,
    pub ledger: crate::paper::Ledger,
    pub revision: u64,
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
        let ledger =
            crate::paper::Ledger::load(&root, saved.unwrap_or(default) as u64, crate::now())?;
        Ok(Self {
            paper: u128::from(ledger.starting()),
            ledger,
            revision: 0,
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
    pub fn archive_history(&mut self) -> Result<(usize, Option<String>)> {
        let next = self.revision.checked_add(1).context("revision overflow")?;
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
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
        let dir_name = format!("history-archive-{now}");
        let archive = self.root.join(&dir_name);
        fs::create_dir(&archive).context("could not create history archive")?;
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
                    bail!("Could not archive all logs; some may remain in {dir_name}. Close Excel and inspect that folder.");
                }
                let _ = fs::remove_dir(&archive);
                return Err(error).context(format!(
                    "Could not move {name}. Close any app using the CSV and retry."
                ));
            }
            moved.push(name);
        }
        // Also archive and clear all paper trading orders so Clear CSV history removes all data.
        self.ledger
            .clear_and_archive(&archive, self.paper as u64, crate::now())?;
        self.revision = next;
        Ok((moved.len() + 1, Some(dir_name)))
    }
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
    #[test]
    fn exact_balance() {
        assert_eq!(parse_balance("42.35").unwrap(), 42_350_000);
        assert!(parse_balance(".5").is_err());
        assert!(parse_balance("1.005").is_err());
        assert!(parse_balance("100001").is_err());
    }
    #[test]
    fn clear_archives_csv_logs_and_paper_ledger() {
        let root = std::env::temp_dir().join(format!(
            "pred-arb-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        fs::write(root.join("btc-eth-15m-markets.csv"), "sample").unwrap();
        fs::write(root.join("btc-eth-15m-prices.csv"), "prices").unwrap();
        fs::write(root.join("unrelated.csv"), "keep").unwrap();
        let mut c = Controls::new(&root, 100_000_000, true).unwrap();
        c.set_balance(55_500_000).unwrap();
        assert_eq!(c.paper, 55_500_000);
        assert!(Controls::new(&root, 100_000_000, false).is_err());
        let (n, dir) = c.archive_history().unwrap();
        assert_eq!(n, 3);
        let archive = root.join(dir.unwrap());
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
        let _ = fs::remove_file(archive.join("btc-eth-15m-markets.csv"));
        let _ = fs::remove_file(archive.join("btc-eth-15m-prices.csv"));
        let _ = fs::remove_file(archive.join("paper-trades.jsonl"));
        let _ = fs::remove_dir(archive);
        let _ = fs::remove_file(root.join("unrelated.csv"));
        drop(c);
        assert_eq!(
            Controls::new(&root, 100_000_000, false).unwrap().paper,
            55_500_000
        );
        let _ = fs::remove_file(root.join("paper-trades.jsonl"));
        let _ = fs::remove_dir(root);
    }
}
