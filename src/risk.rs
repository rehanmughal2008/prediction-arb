//! Directional paper risk controls. The proxy is not an official settlement index.
use crate::markets::{Asset, ONE};
use std::collections::{HashMap, VecDeque};

#[derive(Default)]
pub struct Proxy(HashMap<Asset, VecDeque<(u64, f64)>>);
impl Proxy {
    pub fn record(&mut self, asset: Asset, ts: u64, price: f64) {
        if !price.is_finite() || price <= 0.0 {
            return;
        }
        let q = self.0.entry(asset).or_default();
        if let Some((last, p)) = q.back_mut() {
            if ts < *last {
                return;
            }
            if ts == *last {
                *p = price;
                return;
            }
        }
        q.push_back((ts, price));
        while q.front().is_some_and(|(t, _)| ts - *t > 65) {
            q.pop_front();
        }
    }
    // Last observed price per elapsed second. Never backfill from future samples.
    // Project remaining seconds flat, with uncertainty charged separately.
    pub fn projected(&self, asset: Asset, end: u64, at: u64, spot: f64) -> Option<f64> {
        if at >= end || !spot.is_finite() || spot <= 0.0 {
            return None;
        }
        if end - at >= 60 {
            return Some(spot);
        }
        let q = self.0.get(&asset)?;
        let mut sum = spot * (end - at) as f64;
        for sec in end.checked_sub(60)?..at {
            let &(t, p) = q.iter().rev().find(|(t, _)| *t <= sec)?;
            if sec - t > 2 {
                return None;
            }
            sum += p;
        }
        Some(sum / 60.0)
    }
}

pub fn budget(equity: u64, asset: Asset) -> u64 {
    equity / if asset == Asset::Hype { 100 } else { 50 }
}

// A stress score, not an empirically calibrated probability. Discount 3 bps for
// index basis, retain a volatility floor and require 3 cents above all-in cost.
pub fn score(projected: f64, target: f64, yes: bool, sigma: f64, left: u64) -> Option<f64> {
    if ![projected, target, sigma]
        .iter()
        .all(|v| v.is_finite() && *v > 0.0)
    {
        return None;
    }
    let margin = (projected / target - 1.0) * 10000.0 * if yes { 1.0 } else { -1.0 };
    let z = (margin - 3.0) / (sigma.max(1.5) * (left.max(15) as f64 / 60.0).sqrt());
    Some((1.0 / (1.0 + (-1.7 * z).exp())).min(0.98))
}
pub fn clears(score: f64, cost: u64, qty: u64) -> bool {
    qty > 0
        && score.is_finite()
        && score <= 1.0
        && score * ONE as f64 >= cost as f64 / qty as f64 + 30000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn proxy_requires_coverage_and_preserves_direction() {
        let mut p = Proxy::default();
        let a = Asset::Btc;
        assert_eq!(p.projected(a, 160, 145, 98.), None);
        for t in 100..145 {
            p.record(a, t, 102.);
        }
        p.record(a, 110, 1.);
        assert_eq!(p.projected(a, 160, 145, 98.), Some(101.));
        assert!(score(101., 100., false, 3., 15).unwrap() < 0.01);
        assert!(p.projected(a, 160, 150, 98.).is_none());
    }
    #[test]
    fn fee_and_risk_limits() {
        assert_eq!(budget(100 * ONE, Asset::Hype), ONE);
        assert_eq!(budget(100 * ONE, Asset::Eth), 2 * ONE);
        assert!(clears(0.98, 1_900_000, 2));
        assert!(!clears(0.98, 1_900_001, 2));
        assert!(!clears(f64::NAN, 0, 1));
    }
}
