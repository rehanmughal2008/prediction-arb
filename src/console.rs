use crate::{markets, now, paper, ONE};
use serde_json::Value;
use std::io::{self, IsTerminal, Write};

#[derive(Clone, Copy)]
enum Tone {
    Neutral,
    Blue,
    Cyan,
    Green,
    Yellow,
    Red,
}
impl Tone {
    fn code(self) -> &'static str {
        match self {
            Self::Neutral => "0",
            Self::Blue => "94",
            Self::Cyan => "96",
            Self::Green => "92",
            Self::Yellow => "93",
            Self::Red => "91",
        }
    }
}
fn enabled(terminal: bool) -> bool {
    terminal
        && std::env::var_os("NO_COLOR").is_none()
        && std::env::var("TERM").map_or(true, |s| s != "dumb")
}
fn paint(s: &str, tone: Tone, color: bool) -> String {
    if color && !matches!(tone, Tone::Neutral) {
        format!("\x1b[{}m{}\x1b[0m", tone.code(), s)
    } else {
        s.to_owned()
    }
}
fn timestamp() -> String {
    let t = markets::utc_format(now());
    // utc_format is ISO-8601. Preserve the timezone explicitly.
    format!("{} UTC", &t[11..19])
}
fn emit(render: impl FnOnce(bool) -> String) {
    let stdout = io::stdout();
    let color = enabled(stdout.is_terminal());
    let _ = stdout.lock().write_all(render(color).as_bytes());
}
fn sign_tone(n: f64) -> Tone {
    if n > 0.0 {
        Tone::Green
    } else if n < 0.0 {
        Tone::Red
    } else {
        Tone::Neutral
    }
}
fn amount(n: f64) -> String {
    if !n.is_finite() {
        return "unavailable".into();
    }
    if n > 0.0 {
        format!("+${:.4}", n)
    } else if n < 0.0 {
        format!("-${:.4}", -n)
    } else {
        "$0.0000".into()
    }
}
fn micros(v: &Value) -> Option<f64> {
    v.as_f64().filter(|n| n.is_finite()).map(|n| n / ONE as f64)
}
fn safe(s: &str) -> String {
    // Public API text must not inject terminal control sequences.
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}
fn wrap(s: &str, width: usize) -> Vec<String> {
    let mut lines = vec![];
    let mut line = String::new();
    for word in safe(s).split_whitespace() {
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > width {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        for c in word.chars() {
            if line.chars().count() >= width {
                lines.push(std::mem::take(&mut line));
            }
            line.push(c);
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}
fn trade_box(title: &str, rows: &[(String, Tone)], tone: Tone, color: bool) -> String {
    const WIDTH: usize = 70;
    let border = format!("+{}+", "-".repeat(WIDTH + 2));
    let mut out = format!("{}\n", paint(&border, tone, color));
    for (s, row_tone) in std::iter::once((title.to_owned(), tone)).chain(rows.iter().cloned()) {
        for line in wrap(&s, WIDTH) {
            let padding = " ".repeat(WIDTH.saturating_sub(line.chars().count()));
            out.push_str(&format!(
                "{} {}{} {}\n",
                paint("|", tone, color),
                paint(&line, row_tone, color),
                padding,
                paint("|", tone, color)
            ));
        }
    }
    out.push_str(&format!("{}\n", paint(&border, tone, color)));
    out
}
pub fn banner(interval: u64, history: bool) {
    emit(|color| {
        trade_box(
            "PREDICTION ARB  |  PAPER ONLY - NO REAL ORDERS",
            &[
                (
                    if history {
                        "History view (no scanning)".into()
                    } else {
                        format!(
                            "Discovery interval: {interval}s | Priority confirmation: +1s / +2s"
                        )
                    },
                    Tone::Neutral,
                ),
                (
                    "Profit = modeled results; not live trading performance".into(),
                    Tone::Neutral,
                ),
            ],
            Tone::Cyan,
            color,
        )
    });
}
pub fn catalog(k: &str, p: &str, candidates: usize, pairs: usize) {
    emit(|color| {
        format!(
            "{} {}  {} candidate(s) | {} equal-target pair(s)\n  Kalshi: {}\n  Polymarket US: {}\n",
            timestamp(),
            paint("[CATALOG]", Tone::Cyan, color),
            candidates,
            pairs,
            safe(k),
            safe(p)
        )
    });
}
pub fn scan(audit: &Value, found: usize, failed: usize, ms: u128, fallback: &str) {
    emit(|color| {
        let health = if failed > 0 { Tone::Yellow } else { Tone::Cyan };
        let mut s = format!(
            "\n{} {}  {} estimates | {} unavailable | {} ms\n",
            timestamp(),
            paint("[SCAN]", health, color),
            found,
            failed,
            ms
        );
        if let Some(interval) = audit["polling"]["interval_secs"].as_u64() {
            let mode = if audit["polling"]["slowed"] == true {
                "liquidity backoff"
            } else {
                "normal"
            };
            let streak = audit["polling"]["liquidity_streak"]
                .as_u64()
                .unwrap_or_default();
            s.push_str(&format!(
                "  Polling: {}s ({mode}) | Liquidity-impaired scans: {streak}\n",
                interval
            ));
        }
        let mut count = 0;
        for d in audit["decisions"].as_array().into_iter().flatten() {
            count += 1;
            let asset = d["asset"].as_str().unwrap_or("?");
            let status = d["status"].as_str().unwrap_or("UNKNOWN").replace('_', " ");
            let n = micros(&d["estimated_net_micro"]);
            let tone = if d["status"] == "PRIORITY_QUEUED" {
                Tone::Green
            } else if n.is_none() {
                Tone::Yellow
            } else if n.is_some_and(|v| v < 0.0) {
                Tone::Red
            } else {
                Tone::Neutral
            };
            let value = n.map_or("No estimate".into(), |v| format!("Est. net {}", amount(v)));
            let qty = d["quantity"]
                .as_u64()
                .map_or(String::new(), |q| format!(" | {q} pairs"));
            let missing = d["missing"]
                .as_array()
                .map(|xs| {
                    xs.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .filter(|x| !x.is_empty())
                .map_or(String::new(), |x| format!(" ({x})"));
            s.push_str(&format!(
                "  {}  {}{} | {}{}\n",
                safe(asset),
                paint(&value, tone, color),
                qty,
                paint(&safe(&status), tone, color),
                safe(&missing)
            ));
        }
        if count == 0 {
            s.push_str(&format!("  {}\n", safe(fallback)));
        }
        s
    });
}
pub fn portfolio(p: &Value) {
    if p["book_usd"].is_null() {
        return;
    }
    emit(|color| {
        let realized = p["realized_usd"].as_f64();
        let book = p["book_usd"].as_f64();
        let opened = p["open_count"].as_u64().unwrap_or_default();
        let marked = p["liquidation_usd"]
            .as_f64()
            .zip(book)
            .map(|(liq, b)| liq - b);
        let profit = |n: Option<f64>| {
            n.map_or_else(
                || paint("unavailable", Tone::Yellow, color),
                |v| paint(&amount(v), sign_tone(v), color),
            )
        };
        format!(
            "  {}  Book ${:.2} | Realized {} | Open P/L {} | {} open\n",
            paint("[PAPER]", Tone::Cyan, color),
            book.unwrap_or_default(),
            profit(realized),
            profit(marked),
            opened
        )
    });
}
pub fn priority(event: &Value) {
    emit(|color| {
        let status = event["status"].as_str().unwrap_or("UNKNOWN");
        let action = event["action"].as_str().unwrap_or("?");
        let key = event["trade_key"].as_str().unwrap_or("?");
        let e = &event["estimate"];
        let net = micros(&e["net_micro"]);
        let qty = event["qty"].as_u64().unwrap_or_default();
        let elapsed = event["evaluated_elapsed_ms"]
            .as_u64()
            .or_else(|| event["elapsed_ms"].as_u64())
            .unwrap_or_default();
        if matches!(status, "OPENED" | "TAKE_PROFIT_CLOSED") {
            let label = if status == "OPENED" {
                "PAPER ENTRY OPENED"
            } else {
                "PAPER TAKE-PROFIT CLOSED"
            };
            let n = net.unwrap_or_default();
            let fee = if status == "OPENED" {
                micros(&e["yes_fee_micro"])
                    .zip(micros(&e["no_fee_micro"]))
                    .map(|(a, b)| a + b)
            } else {
                micros(&e["kalshi_fee_micro"])
                    .zip(micros(&e["poly_fee_micro"]))
                    .map(|(a, b)| a + b)
            };
            let profit_label = if status == "OPENED" {
                "Estimated settlement profit"
            } else {
                "Realized modeled profit"
            };
            let mut rows = vec![
                (
                    format!("{} | {} pairs | {} ms", safe(key), qty, elapsed),
                    Tone::Neutral,
                ),
                (
                    format!("Route: {}", safe(event["route"].as_str().unwrap_or("?"))),
                    Tone::Neutral,
                ),
                (
                    format!(
                        "{profit_label}: {}",
                        net.map_or("unavailable".into(), amount)
                    ),
                    sign_tone(n),
                ),
                (
                    format!(
                        "Modeled {} fees: {}",
                        if status == "OPENED" { "entry" } else { "exit" },
                        fee.map_or("unavailable".into(), |f| format!("${f:.4}"))
                    ),
                    Tone::Neutral,
                ),
            ];
            if let Some(reserve) = micros(&e["reserve_micro"]) {
                rows.push((format!("Safety reserve: ${reserve:.4}"), Tone::Neutral));
            }
            if status == "OPENED" {
                if let Some(cost) = micros(&e["yes_cost_micro"])
                    .zip(micros(&e["no_cost_micro"]))
                    .map(|(a, b)| a + b)
                {
                    rows.push((format!("Acquisition cost: ${cost:.4}"), Tone::Neutral));
                }
            } else if let Some(cost) = micros(&e["committed_micro"]).filter(|n| *n > 0.0) {
                if net.is_some() {
                    rows.push((
                        format!("Return on committed capital: {:+.2}%", n / cost * 100.0),
                        sign_tone(n),
                    ));
                }
            }
            let box_tone = if status == "OPENED" {
                Tone::Blue
            } else {
                sign_tone(n)
            };
            trade_box(&format!("{}  {label}", timestamp()), &rows, box_tone, color)
        } else {
            let tone = if status == "REJECTED" {
                Tone::Yellow
            } else {
                Tone::Cyan
            };
            let profit = net.map_or(String::new(), |n| format!(" | Est. net {}", amount(n)));
            let reason = event["error"]
                .as_str()
                .map_or(String::new(), |e| format!(" | {}", safe(e)));
            format!(
                "  {} {} | {} pairs | stage {} | {} ms{}{}\n",
                paint(&format!("[{action} {status}]"), tone, color),
                safe(key),
                qty,
                event["stage"].as_u64().unwrap_or_default(),
                elapsed,
                profit,
                reason
            )
        }
    });
}
pub fn settled(t: &paper::Trade, kalshi_yes: bool, poly_yes: bool) {
    let k = if t.kalshi_side_yes == kalshi_yes {
        t.payout()
    } else {
        0
    };
    let p = if t.poly_side_yes == poly_yes {
        t.payout()
    } else {
        0
    };
    let net = (i128::from(k) + i128::from(p) - i128::from(t.total())) as f64 / ONE as f64;
    let tone = sign_tone(net);
    emit(|color| {
        trade_box(
            &format!("{}  PAPER SETTLED", timestamp()),
            &[
                (
                    format!("{} | {} pairs | {}", safe(&t.key), t.qty, safe(&t.route)),
                    Tone::Neutral,
                ),
                (format!("Realized modeled P/L: {}", amount(net)), tone),
                (
                    format!("Combined venue payout: ${:.4}", (k + p) as f64 / ONE as f64),
                    Tone::Neutral,
                ),
            ],
            tone,
            color,
        )
    });
}
pub fn bond_scan(records: &[Value]) {
    let mut by_tf: std::collections::BTreeMap<String, std::collections::BTreeMap<&str, &Value>> =
        std::collections::BTreeMap::new();
    for rec in records {
        let Some(asset) = rec["asset"].as_str() else {
            continue;
        };
        let tf = rec["timeframe"].as_str().unwrap_or("5m");
        let label = if rec["venue"].as_str() == Some("Kalshi") {
            format!("{tf} K")
        } else {
            tf.to_owned()
        };
        let entry = by_tf.entry(label).or_default();
        let stage = rec["stage"].as_u64().unwrap_or(0);
        let replace = entry
            .get(asset)
            .is_none_or(|prev| stage >= prev["stage"].as_u64().unwrap_or(0));
        if replace {
            entry.insert(asset, rec);
        }
    }
    if by_tf.is_empty() {
        return;
    }
    const ORDER: [&str; 7] = ["BTC", "ETH", "SOL", "HYPE", "XRP", "DOGE", "ZEC"];
    emit(|color| {
        let mut out = String::new();
        for tf in ["5m", "15m", "15m K", "1h"] {
            let Some(assets) = by_tf.get(tf) else {
                continue;
            };
            let mut parts = Vec::with_capacity(assets.len());
            for asset in ORDER
                .iter()
                .copied()
                .filter(|a| assets.contains_key(a))
                .chain(assets.keys().copied().filter(|a| !ORDER.contains(a)))
            {
                let rec = assets[asset];
                let status = rec["status"].as_str().unwrap_or("");
                let fav_c = match (rec["yes_ask_micro"].as_u64(), rec["no_ask_micro"].as_u64()) {
                    (Some(y), Some(n)) => Some(y.max(n) as f64 / 10_000.0),
                    (Some(y), None) => Some(y as f64 / 10_000.0),
                    (None, Some(n)) => Some(n as f64 / 10_000.0),
                    (None, None) => None,
                };
                let mv = rec["spot_move_bps"]
                    .as_i64()
                    .map(|b| format!("{b:+}bp"))
                    .unwrap_or_default();
                let (detail, tone) = match status {
                    "OPENED" => (format!("OPENED {mv}"), Tone::Green),
                    "MISSING_OR_STALE_SPOT" => ("no-spot".into(), Tone::Yellow),
                    "BOOK_REJECTED" | "STALE_OR_LATE" => ("book-err".into(), Tone::Yellow),
                    "ACTIVE_ARB_TRADE" => ("arb-open".into(), Tone::Cyan),
                    "VOL_Z_BELOW_THRESHOLD" => (
                        fav_c.map_or_else(
                            || format!("low-z {mv}"),
                            |c| format!("{c:.0}c {mv} low-z"),
                        ),
                        Tone::Neutral,
                    ),
                    _ => (
                        fav_c.map_or_else(
                            || status.to_ascii_lowercase(),
                            |c| {
                                if mv.is_empty() {
                                    format!("{c:.0}c")
                                } else {
                                    format!("{c:.0}c {mv}")
                                }
                            },
                        ),
                        Tone::Neutral,
                    ),
                };
                parts.push(format!(
                    "{} {}",
                    safe(asset),
                    paint(&safe(detail.trim()), tone, color)
                ));
            }
            if !parts.is_empty() {
                out.push_str(&format!(
                    "  {}  {}\n",
                    paint(&format!("[BOND {tf}]"), Tone::Cyan, color),
                    parts.join(" | ")
                ));
            }
        }
        out
    });
}
pub fn bond_open(b: &crate::bonding::Bond) {
    let side = if b.side_yes { "YES" } else { "NO" };
    let avg = b.cost as f64 / (b.qty as f64 * ONE as f64) * 100.0;
    let est = b.est_net() as f64 / ONE as f64;
    let mv = b
        .spot_move_bps
        .map(|m| format!("{:+.2}%", m as f64 / 100.0))
        .unwrap_or_else(|| "n/a".into());
    emit(|color| {
        trade_box(
            &format!("{}  PAPER BOND OPENED", timestamp()),
            &[
                (
                    format!(
                        "{} | T{} {} {} {} {side} x{} @ {avg:.1}c",
                        safe(&b.key),
                        b.tier,
                        if b.venue == crate::markets::Venue::Kalshi {
                            "Kalshi"
                        } else {
                            "Polymarket US"
                        },
                        b.timeframe_label(),
                        safe(&b.asset),
                        b.qty
                    ),
                    Tone::Neutral,
                ),
                (
                    format!("{}s left | Spot move: {mv}", b.secs_left),
                    Tone::Neutral,
                ),
                (
                    format!("Estimated profit if won: {}", amount(est)),
                    sign_tone(est),
                ),
                (
                    format!(
                        "Committed: ${:.4} (cost ${:.4} + fee ${:.4})",
                        b.total() as f64 / ONE as f64,
                        b.cost as f64 / ONE as f64,
                        b.fee as f64 / ONE as f64
                    ),
                    Tone::Neutral,
                ),
            ],
            Tone::Blue,
            color,
        )
    });
}
pub fn bond_settled(st: &crate::bonding::SettledBond) {
    let b = &st.bond;
    let side = if b.side_yes { "YES" } else { "NO" };
    let net = st.net() as f64 / ONE as f64;
    let tone = sign_tone(net);
    let tag = if st.won() { "WIN" } else { "LOSS" };
    emit(|color| {
        trade_box(
            &format!("{}  PAPER BOND SETTLED ({tag})", timestamp()),
            &[
                (
                    format!(
                        "{} | {} {} {} {side} x{}",
                        safe(&b.key),
                        if b.venue == crate::markets::Venue::Kalshi {
                            "Kalshi"
                        } else {
                            "Polymarket US"
                        },
                        b.timeframe_label(),
                        safe(&b.asset),
                        b.qty
                    ),
                    Tone::Neutral,
                ),
                (format!("Realized modeled P/L: {}", amount(net)), tone),
                (
                    format!(
                        "Payout: ${:.4} | Committed: ${:.4}",
                        st.payout as f64 / ONE as f64,
                        b.total() as f64 / ONE as f64
                    ),
                    Tone::Neutral,
                ),
            ],
            tone,
            color,
        )
    });
}
pub fn lead_open(l: &crate::leading::LeadTrade) {
    let vname = if l.venue == markets::Venue::Kalshi {
        "Kalshi"
    } else {
        "Polymarket US"
    };
    let side = if l.side_yes { "YES" } else { "NO" };
    let avg = l.cost as f64 / (l.qty as f64 * ONE as f64) * 100.0;
    let gap_c = l.lead_gap_micro as f64 / 10_000.0;
    let est = l.est_net() as f64 / ONE as f64;
    emit(|color| {
        trade_box(
            &format!("{}  PAPER LEAD OPENED", timestamp()),
            &[
                (
                    format!(
                        "{} | {} -> {vname} {} {side} x{} @ {avg:.1}c",
                        safe(&l.key),
                        safe(&l.lead_source),
                        safe(&l.asset),
                        l.qty
                    ),
                    Tone::Neutral,
                ),
                (
                    format!("+{gap_c:.1}c lag | {}s left", l.secs_left),
                    Tone::Neutral,
                ),
                (
                    format!("Estimated profit if won: {}", amount(est)),
                    sign_tone(est),
                ),
                (
                    format!(
                        "Committed: ${:.4} (cost ${:.4} + fee ${:.4})",
                        l.total() as f64 / ONE as f64,
                        l.cost as f64 / ONE as f64,
                        l.fee as f64 / ONE as f64
                    ),
                    Tone::Neutral,
                ),
            ],
            Tone::Blue,
            color,
        )
    });
}
pub fn lead_closed(st: &crate::leading::SettledLead) {
    let l = &st.trade;
    let vname = if l.venue == markets::Venue::Kalshi {
        "Kalshi"
    } else {
        "Polymarket US"
    };
    let side = if l.side_yes { "YES" } else { "NO" };
    let net = st.net() as f64 / ONE as f64;
    let tone = sign_tone(net);
    let ret_pct = if l.total() > 0 {
        net / (l.total() as f64 / ONE as f64) * 100.0
    } else {
        0.0
    };
    let title = match st.source {
        "TAKE_PROFIT" => "PAPER LEAD TAKE-PROFIT",
        "STOP_LOSS" => "PAPER LEAD STOP-LOSS",
        _ if st.won() => "PAPER LEAD SETTLED (WIN)",
        _ => "PAPER LEAD SETTLED (LOSS)",
    };
    emit(|color| {
        trade_box(
            &format!("{}  {title}", timestamp()),
            &[
                (
                    format!(
                        "{} | {vname} {} {side} x{}",
                        safe(&l.key),
                        safe(&l.asset),
                        l.qty
                    ),
                    Tone::Neutral,
                ),
                (
                    format!("Realized modeled P/L: {} ({ret_pct:+.2}%)", amount(net)),
                    tone,
                ),
                (
                    format!(
                        "Payout: ${:.4} | Committed: ${:.4}",
                        st.payout as f64 / ONE as f64,
                        l.total() as f64 / ONE as f64
                    ),
                    Tone::Neutral,
                ),
            ],
            tone,
            color,
        )
    });
}
pub fn warning(text: &str) {
    emit(|color| {
        format!(
            "{} {} {}\n",
            timestamp(),
            paint("[WARNING]", Tone::Yellow, color),
            safe(text)
        )
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ascii_boxes_and_colors_are_separate_from_data() {
        let rows = vec![
            ("Estimated settlement profit: +$0.0400".into(), Tone::Green),
            ("A very long market identifier ".repeat(8), Tone::Neutral),
        ];
        let plain = trade_box("PAPER ENTRY OPENED", &rows, Tone::Green, false);
        assert!(plain.contains("+$0.0400"));
        assert!(!plain.contains('\x1b'));
        assert!(plain.lines().all(|l| l.chars().count() == 74));
        let styled = trade_box("PAPER ENTRY OPENED", &rows, Tone::Green, true);
        assert!(styled.contains("\x1b[92m"));
        assert_eq!(safe("a\x1b[31m\nb"), "a [31m b");
    }
    #[test]
    fn signed_amounts_and_missing_values_are_not_confused() {
        assert_eq!(amount(0.04), "+$0.0400");
        assert_eq!(amount(-0.04), "-$0.0400");
        assert_eq!(amount(0.0), "$0.0000");
        assert_eq!(micros(&Value::Null), None);
        assert_eq!(micros(&serde_json::json!(40_000)), Some(0.04));
    }
}
