//! Immediate-or-cancel simulation. Quotes are asks, including complementary asks for sales.
use super::*;
use markets::Level;
pub fn delay() -> Duration {
    Duration::from_millis(interval_secs("PRED_LATENCY_MS", 250, 0, 2000))
}
pub fn slip() -> u64 {
    interval_secs("PRED_SLIP_MICRO", 1000, 0, 50000)
}
pub fn adjust(levels: &[Level]) -> Vec<Level> {
    let stress = slip();
    levels
        .iter()
        .take_while(|l| l.price + stress < ONE)
        .map(|l| Level {
            price: l.price + stress,
            qty: l.qty,
        })
        .collect()
}
pub fn stressed(b: &Book) -> Book {
    Book {
        yes: adjust(&b.yes),
        no: adjust(&b.no),
        ..b.clone()
    }
}
pub fn side(b: &Book, yes: bool) -> &[Level] {
    if yes {
        &b.yes
    } else {
        &b.no
    }
}
pub fn limit(levels: &[Level], mut qty: u64) -> Option<u64> {
    for l in levels {
        if qty <= l.qty {
            return Some(l.price);
        }
        qty -= l.qty;
    }
    None
}
#[derive(Default, Clone, Copy, Debug)]
pub struct Leg {
    pub qty: u64,
    pub cost: u64,
    pub fee: u64,
    pub slip: i64,
}
impl Leg {
    pub fn quote(self) -> markets::ExitQuote {
        markets::ExitQuote {
            gross: self.qty * ONE - self.cost,
            fee: self.fee,
        }
    }
}
pub fn sweep(
    levels: &[Level],
    venue: Venue,
    mult: u64,
    qty: u64,
    cap: u64,
    budget: u64,
    reference: u64,
) -> Leg {
    let mut fill = Leg::default();
    let eligible: Vec<_> = levels
        .iter()
        .copied()
        .take_while(|l| l.price <= cap)
        .collect();
    for q in 1..=qty {
        let Some((cost, fee)) = markets::single_leg_capped(&eligible, q, venue, mult, cap) else {
            break;
        };
        if cost + fee > budget {
            break;
        }
        fill = Leg {
            qty: q,
            cost,
            fee,
            slip: cost as i64 - (reference * q) as i64,
        };
    }
    fill
}
pub fn sale(exec: &mut paper::Execution, i: usize, leg: Leg) {
    let quote = leg.quote();
    if quote.net() < 0 {
        return;
    }
    exec.left[i] -= leg.qty;
    exec.proceeds[i] += quote.net() as u64;
    exec.fees[i] += quote.fee;
    exec.slip += leg.slip;
}
pub fn recover(exec: &mut paper::Execution, books: [Option<&Book>; 2], yes: [bool; 2], kmult: u64) {
    let matched = exec.left[0].min(exec.left[1]);
    for (i, v) in [Venue::Kalshi, Venue::Poly].into_iter().enumerate() {
        let excess = exec.left[i] - matched;
        if excess == 0 {
            continue;
        }
        if let Some(b) = books[i] {
            let levels = side(b, !yes[i]);
            if let Some(top) = levels.first() {
                let leg = sweep(
                    levels,
                    v,
                    kmult,
                    excess,
                    ONE,
                    u64::MAX,
                    top.price.saturating_sub(slip()),
                );
                sale(exec, i, leg);
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn depth_price_and_cash_caps() {
        let lv = [
            Level {
                qty: 1,
                price: 400000,
            },
            Level {
                qty: 2,
                price: 460000,
            },
        ];
        let f = |cap, budget| sweep(&lv, Venue::Poly, 1000, 4, cap, budget, 400000);
        assert_eq!(f(ONE, 2 * ONE).qty, 3);
        assert_eq!(f(ONE, 2 * ONE).slip, 120000);
        assert_eq!(f(450000, 2 * ONE).qty, 1);
        assert_eq!(f(ONE, 500000).qty, 1);
        assert_eq!(f(ONE, 0).qty, 0);
        assert_eq!(limit(&lv, 4), None);
    }
    #[test]
    fn recovery_never_sells_more_than_depth() {
        let mut x = paper::Execution {
            filled: [5, 1],
            left: [5, 1],
            ..Default::default()
        };
        let b = Book {
            yes: vec![],
            no: vec![Level {
                price: 600000,
                qty: 2,
            }],
            elapsed: 20,
            received: Instant::now(),
            server_time: None,
        };
        recover(&mut x, [Some(&b), None], [true, false], 1000);
        assert_eq!(x.left, [3, 1]);
        assert_eq!(x.proceeds[0] + x.fees[0], 800000);
    }
    #[test]
    fn stale_or_skewed_book_rejected() {
        let mut b = Book {
            yes: vec![],
            no: vec![],
            elapsed: 25,
            received: Instant::now(),
            server_time: Some(markets::utc_format(now())),
        };
        let a = b.clone();
        assert!(timing(&a, &b));
        b.received -= Duration::from_millis(501);
        assert!(!timing(&a, &b));
        b.received = a.received;
        b.server_time = Some(markets::utc_format(now() - 12));
        assert!(!timing(&a, &b));
        b.received -= Duration::from_secs(2);
        assert!(!timing(&b, &b));
    }
}

// Use only contracts included in the submitted quantity and limit.
#[cfg(test)]
pub fn clip(levels: &mut Vec<Level>, mut qty: u64, cap: u64) {
    levels.retain_mut(|level| {
        if level.price > cap || qty == 0 {
            return false;
        }
        level.qty = level.qty.min(qty);
        qty -= level.qty;
        level.qty > 0
    })
}
#[test]
fn cannot_upsize_bond_after_submission() {
    let mut levels = vec![
        Level {
            price: 940000,
            qty: 5,
        },
        Level {
            price: 960000,
            qty: 3,
        },
    ];
    clip(&mut levels, 2, 950000);
    assert_eq!(levels.len(), 1);
    assert_eq!(levels[0].qty, 2);
}
