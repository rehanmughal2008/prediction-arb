use super::*;
use std::collections::HashSet;

const MIN_NET: i128 = 20_000;
const SLOT: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub enum Candidate {
    Entry {
        pair: Match,
        reverse: bool,
        initial: Estimate,
        observed: u64,
        at: Instant,
    },
    Exit {
        trade: paper::Trade,
        policy: paper::TakeProfitPolicy,
        rebalance_exit: bool,
        first_net: u64,
        initial_k: markets::ExitQuote,
        initial_p: markets::ExitQuote,
        observed: u64,
        at: Instant,
    },
}
impl Candidate {
    pub fn entry(pair: Match, reverse: bool, initial: Estimate) -> Self {
        Self::Entry {
            pair,
            reverse,
            initial,
            observed: now(),
            at: Instant::now(),
        }
    }
    pub fn exit(
        trade: paper::Trade,
        policy: paper::TakeProfitPolicy,
        net: u64,
        k: markets::ExitQuote,
        p: markets::ExitQuote,
    ) -> Self {
        Self::Exit {
            trade,
            policy,
            rebalance_exit: false,
            first_net: net,
            initial_k: k,
            initial_p: p,
            observed: now(),
            at: Instant::now(),
        }
    }
    pub fn rebalance_exit(
        trade: paper::Trade,
        policy: paper::TakeProfitPolicy,
        net: u64,
        k: markets::ExitQuote,
        p: markets::ExitQuote,
    ) -> Self {
        Self::Exit {
            trade,
            policy,
            rebalance_exit: true,
            first_net: net,
            initial_k: k,
            initial_p: p,
            observed: now(),
            at: Instant::now(),
        }
    }
    fn at(&self) -> Instant {
        match self {
            Self::Entry { at, .. } | Self::Exit { at, .. } => *at,
        }
    }
    fn key(&self) -> String {
        match self {
            Self::Entry { pair, .. } => {
                format!("{}:{}", pair.kalshi.asset.name(), pair.kalshi.window_start)
            }
            Self::Exit { trade, .. } => trade.key.clone(),
        }
    }
    fn sort_key(&self) -> (u8, std::cmp::Reverse<i128>) {
        match self {
            Self::Entry { initial, .. } => (0, std::cmp::Reverse(initial.net)),
            Self::Exit { first_net, .. } => (1, std::cmp::Reverse(i128::from(*first_net))),
        }
    }
    fn markets(&self) -> (Market, Market) {
        match self {
            Self::Entry { pair, .. } => (pair.kalshi.clone(), pair.poly.clone()),
            Self::Exit { trade, .. } => {
                let asset = markets::Asset::from_name(&trade.asset).unwrap_or(markets::Asset::Btc);
                let held = |venue, id: &String| Market {
                    venue,
                    asset,
                    id: id.clone(),
                    title: format!("{} held position", trade.asset),
                    rules: String::new(),
                    close: markets::utc_format(trade.window_start + 900),
                    window_start: trade.window_start,
                    window_end: trade.window_start + 900,
                    target: None,
                };
                (
                    held(Venue::Kalshi, &trade.kalshi_id),
                    held(Venue::Poly, &trade.poly_id),
                )
            }
        }
    }
    fn event(&self, stage: u8) -> Value {
        let (k, p) = self.markets();
        let (kind, qty, observed, net, side) = match self {
            Self::Entry {
                pair,
                initial,
                reverse,
                observed,
                ..
            } => (
                "ENTRY",
                initial.qty,
                *observed,
                initial.net,
                direction_label(pair, *reverse),
            ),
            Self::Exit {
                trade,
                first_net,
                observed,
                ..
            } => (
                "EXIT",
                trade.qty,
                *observed,
                i128::from(*first_net),
                trade.route.clone(),
            ),
        };
        json!({"schema":1,"kind":"priority_stage","action":kind,"trade_key":self.key(),"kalshi":k.id,"poly":p.id,
            "route":side,"qty":qty,"stage":stage,"observed":observed,"time":now(),"elapsed_ms":self.at().elapsed().as_millis() as u64,"initial_net_micro":net})
    }
}
fn entry_details(e: Estimate) -> Value {
    json!({"net_micro":e.net,"yes_cost_micro":e.yes_cost,"no_cost_micro":e.no_cost,
        "yes_fee_micro":e.yes_fee,"no_fee_micro":e.no_fee,"reserve_micro":e.buffer})
}
fn exit_details(t: &paper::Trade, k: markets::ExitQuote, p: markets::ExitQuote) -> Value {
    json!({"net_micro":k.net()+p.net()-i128::from(t.total()),"committed_micro":t.total(),
        "kalshi_gross_micro":k.gross,"poly_gross_micro":p.gross,"kalshi_fee_micro":k.fee,"poly_fee_micro":p.fee})
}
fn stage_event(audit: &mut telemetry::ScanAudit, mut event: Value) -> Result<()> {
    event["scan_id"] = audit.value["scan_id"].clone();
    audit.push("priority", event.clone());
    telemetry::append(&event)?;
    console::priority(&event);
    Ok(())
}
fn show(live: &Live, message: String) {
    if let Ok(mut v) = live.lock() {
        v["priority_status"] = json!(message);
    }
}
fn stage_times(anchor: Instant, stage: u8) -> (Instant, Instant) {
    let start = anchor + SLOT * u32::from(stage);
    (start, start + SLOT)
}
fn before_deadline(deadline: Instant) -> Result<()> {
    ensure!(Instant::now() < deadline, "priority slot deadline missed");
    Ok(())
}
fn fetch_market<'a>(books: &'a [(Market, Result<Book>)], m: &Market) -> Result<&'a Book> {
    match books
        .iter()
        .find(|(x, _)| x.venue == m.venue && x.id == m.id)
    {
        Some((_, Ok(b))) => Ok(b),
        Some((_, Err(e))) => anyhow::bail!("{} book: {e:#}", m.venue.name()),
        None => anyhow::bail!("{} book not returned before deadline", m.venue.name()),
    }
}
async fn fetch(
    api: &Api,
    candidates: &[Candidate],
    deadline: Instant,
) -> Vec<(Market, Result<Book>)> {
    let mut requested: Vec<Market> = vec![];
    for c in candidates {
        let (k, p) = c.markets();
        for m in [k, p] {
            if !requested.iter().any(|x| x.venue == m.venue && x.id == m.id) {
                requested.push(m);
            }
        }
    }
    let mut tasks = tokio::task::JoinSet::new();
    for m in requested {
        let api = api.clone();
        tasks.spawn(async move {
            let b = api.book(&m).await;
            (m, b)
        });
    }
    let mut results = vec![];
    // Reserve a small evaluation budget inside each one-second slot.
    let request_deadline = deadline - Duration::from_millis(100);
    while let Ok(Some(result)) = tokio::time::timeout_at(
        tokio::time::Instant::from_std(request_deadline),
        tasks.join_next(),
    )
    .await
    {
        if let Ok(r) = result {
            results.push(r);
        }
    }
    results
}
fn entry_fill(
    pair: &Match,
    reverse: bool,
    max_qty: u64,
    k: &Book,
    p: &Book,
    available: (u64, u64),
) -> Result<Estimate> {
    let (y, n, v1, v2) = sides(k, p, pair, reverse);
    ensure!(
        !y.is_empty() && !n.is_empty(),
        "required route liquidity missing"
    );
    let (cap1, cap2) = if reverse {
        (available.1, available.0)
    } else {
        available
    };
    let mut best: Option<Estimate> = None;
    for q in 1..=max_qty {
        let Some(e) = markets::estimate_exact_with_caps(
            y,
            n,
            v1,
            v2,
            pair.kmult,
            available.0 + available.1,
            PAIR_RESERVE,
            q,
            cap1,
            cap2,
        ) else {
            break;
        };
        if best.is_none_or(|b| e.net >= b.net) {
            best = Some(e);
        }
    }
    best.context("insufficient depth or venue cash")
}
fn book_health(books: &[(Market, Result<Book>)], m: &Market) -> Value {
    match fetch_market(books, m) {
        Ok(b) => {
            json!({"status":"RECEIVED","liquidity":b.liquidity().label(),"latency_ms":b.elapsed,"server_time":b.server_time,
            "yes_levels":b.yes.len(),"no_levels":b.no.len(),"yes_ask_micro":b.yes.first().map(|l|l.price),"no_ask_micro":b.no.first().map(|l|l.price)})
        }
        Err(e) => json!({"status":"REJECTED","error":format!("{e:#}")}),
    }
}
#[allow(clippy::too_many_arguments)]
fn check(
    c: &Candidate,
    stage: u8,
    k: &Book,
    p: &Book,
    control: &controls::Shared,
    revision: u64,
    deadline: Instant,
    event: &mut Value,
) -> Result<()> {
    event["kalshi_latency_ms"] = json!(k.elapsed);
    event["poly_latency_ms"] = json!(p.elapsed);
    event["kalshi_timestamp"] = json!(k.server_time);
    event["poly_timestamp"] = json!(p.server_time);
    ensure!(timing(k, p), "quote freshness or inter-venue skew rejected");
    before_deadline(deadline)?;
    let mut g = controls::lock_revision(control, revision)?;
    match c {
        Candidate::Entry {
            pair,
            reverse,
            initial,
            ..
        } => {
            ensure!(auto_paper_enabled(), "automatic paper entry disabled");
            ensure!(g.ledger.arb_enabled(), "15m arbitrage strategy paused");
            ensure!(!g.ledger.needs_rebalance(), "rebalance in progress; new entries paused");
            let approved_now = approved(&pair.kalshi, &pair.poly, &read_approvals())
                .or_else(|| approved_by_template(&pair.kalshi, &pair.poly, &read_templates()));
            ensure!(
                approved_now
                    .as_ref()
                    .is_some_and(|q| same_approved_pair(q, pair)),
                "pair review changed or absent"
            );
            ensure!(
                pair.kalshi.active_at(now())
                    && pair.poly.active_at(now())
                    && pair.kalshi.window_end.saturating_sub(now()) >= min_secs_before_close(),
                "entry window expired or too close to close"
            );
            let key = c.key();
            ensure!(!g.ledger.seen(&key), "already traded this asset/window");
            let fill = entry_fill(pair, *reverse, initial.qty, k, p, g.ledger.cash_by_venue())?;
            event["qty"] = json!(fill.qty);
            event["estimate"] = entry_details(fill);
            ensure!(
                fill.net >= MIN_NET,
                "net below entry threshold after fees/reserve"
            );
            if stage == 1 {
                before_deadline(deadline)?;
                ensure!(
                    timing(k, p)
                        && pair.kalshi.active_at(now())
                        && pair.poly.active_at(now())
                        && pair.kalshi.window_end.saturating_sub(now()) >= min_secs_before_close(),
                    "entry quote or window became invalid"
                );
                ensure!(
                    g.ledger.open(
                        key,
                        pair.kalshi.asset.name().into(),
                        direction_label(pair, *reverse),
                        pair.kalshi.id.clone(),
                        pair.poly.id.clone(),
                        !*reverse,
                        if pair.aligned { *reverse } else { !*reverse },
                        pair.kmult,
                        now(),
                        pair.kalshi.window_end,
                        fill,
                        *reverse
                    )?,
                    "paper ledger rejected entry"
                );
            }
        }
        Candidate::Exit {
            trade,
            policy,
            rebalance_exit,
            first_net,
            observed,
            ..
        } => {
            if *rebalance_exit {
                ensure!(g.ledger.needs_rebalance(), "rebalance no longer needed");
            } else {
                ensure!(
                    g.ledger.take_profit_policy() == *policy,
                    "take-profit policy changed"
                );
            }
            ensure!(
                g.ledger.open_trades().iter().any(|t| t.key == trade.key
                    && t.kalshi_id == trade.kalshi_id
                    && t.poly_id == trade.poly_id
                    && t.qty == trade.qty),
                "held position no longer available"
            );
            ensure!(now() < trade.window_start + 900, "exit window expired");
            let (k_opp, p_opp) = (
                if trade.kalshi_side_yes { &k.no } else { &k.yes },
                if trade.poly_side_yes { &p.no } else { &p.yes },
            );
            let ke = markets::exit_quote(k_opp, trade.qty, Venue::Kalshi, trade.kmult)
                .context("insufficient Kalshi exit depth")?;
            let pe = markets::exit_quote(p_opp, trade.qty, Venue::Poly, trade.kmult)
                .context("insufficient Polymarket exit depth")?;
            event["estimate"] = exit_details(trade, ke, pe);
            let net = ke.net() + pe.net() - i128::from(trade.total());
            g.ledger.update_mark(trade.key.clone(), net);
            let ok_profit = if *rebalance_exit {
                net > 0
            } else {
                policy.meets(trade.total(), net)
            };
            ensure!(
                ke.net() >= 0 && pe.net() >= 0 && ok_profit,
                "take-profit threshold or venue proceeds rejected"
            );
            if stage == 1 {
                before_deadline(deadline)?;
                ensure!(
                    timing(k, p) && now() < trade.window_start + 900,
                    "exit quote or window became invalid"
                );
                if *rebalance_exit {
                    g.ledger
                        .rebalance_profit_close(&trade.key, now(), *observed, *first_net, ke, pe)?;
                } else {
                    g.ledger
                        .take_profit_close(&trade.key, now(), *observed, *first_net, ke, pe)?;
                }
            }
        }
    }
    Ok(())
}
fn prioritize(candidates: &mut Vec<Candidate>) {
    candidates.sort_by_key(Candidate::sort_key);
    let mut keys = HashSet::new();
    candidates.retain(|c| keys.insert(c.key()));
}
pub async fn run(
    api: &Api,
    control: &controls::Shared,
    revision: u64,
    live: &Live,
    mut candidates: Vec<Candidate>,
    audit: &mut telemetry::ScanAudit,
) -> Result<()> {
    if candidates.is_empty() {
        return Ok(());
    }
    // Entry candidates precede take-profit candidates; one route per asset/window.
    prioritize(&mut candidates);
    let anchor = candidates.iter().map(Candidate::at).min().unwrap();
    for c in &candidates {
        let mut event = c.event(0);
        event["estimate"] = match c {
            Candidate::Entry { initial, .. } => entry_details(*initial),
            Candidate::Exit {
                trade,
                initial_k,
                initial_p,
                ..
            } => exit_details(trade, *initial_k, *initial_p),
        };
        event["status"] = json!("DISCOVERED");
        stage_event(audit, event)?;
    }
    let mut opened = 0;
    let mut closed = 0;
    let stage = 1u8;
    let (start, deadline) = stage_times(anchor, stage);
    show(
        live,
        format!(
            "Priority confirmation (1s): {} candidate(s)",
            candidates.len()
        ),
    );
    tokio::time::sleep_until(tokio::time::Instant::from_std(start)).await;
    let books = if Instant::now() < deadline {
        fetch(api, &candidates, deadline).await
    } else {
        vec![]
    };
    for c in candidates {
        let mut event = c.event(stage);
        let (km, pm) = c.markets();
        event["kalshi_book"] = book_health(&books, &km);
        event["poly_book"] = book_health(&books, &pm);
        let result = (|| {
            before_deadline(deadline)?;
            let k = fetch_market(&books, &km)?;
            let p = fetch_market(&books, &pm)?;
            check(&c, stage, k, p, control, revision, deadline, &mut event)
        })();
        event["evaluated_at"] = json!(now());
        event["evaluated_elapsed_ms"] = json!(c.at().elapsed().as_millis() as u64);
        match result {
            Ok(()) => {
                let status = if matches!(&c, Candidate::Entry { .. }) {
                    opened += 1;
                    "OPENED"
                } else {
                    closed += 1;
                    "TAKE_PROFIT_CLOSED"
                };
                event["status"] = json!(status);
            }
            Err(e) => {
                event["status"] = json!("REJECTED");
                event["error"] = json!(format!("{e:#}"));
                // A rejected quote/deadline must not leave a stale exit mark.
                if let Candidate::Exit { trade, .. } = &c {
                    if event["estimate"].is_null() {
                        if let Ok(mut g) = controls::lock_revision(control, revision) {
                            g.ledger.remove_mark(&trade.key);
                        }
                    }
                }
            }
        }
        stage_event(audit, event)?;
    }
    show(
        live,
        format!("Priority sequence finished: {opened} opened, {closed} take-profit exits"),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_quantity_rechecks_fees_price_and_venue_funds() {
        let m = |venue, id: &str| Market {
            venue,
            asset: markets::Asset::Btc,
            id: id.into(),
            title: "test".into(),
            rules: "test".into(),
            close: markets::utc_format(900),
            window_start: 0,
            window_end: 900,
            target: Some(1),
        };
        let pair = Match {
            kalshi: m(Venue::Kalshi, "K"),
            poly: m(Venue::Poly, "P"),
            aligned: true,
            kmult: 1000,
            reviewed: true,
        };
        let book = |yes, no, qty| Book {
            yes: vec![markets::Level { price: yes, qty }],
            no: vec![markets::Level { price: no, qty }],
            elapsed: 10,
            received: Instant::now(),
            server_time: None,
        };
        let k = book(400_000, 600_000, 10);
        let p = book(600_000, 400_000, 10);
        let mut stale = book(400_000, 600_000, 10);
        stale.received = Instant::now() - Duration::from_secs(3);
        let mut timestamped = book(600_000, 400_000, 10);
        timestamped.server_time = Some(markets::utc_format(now()));
        assert!(!timing(&stale, &timestamped));
        let e = entry_fill(&pair, false, 5, &k, &p, (5 * ONE, 5 * ONE)).unwrap();
        assert_eq!(e.qty, 5);
        assert!(e.net >= MIN_NET && e.fees > 0 && e.buffer == 5 * PAIR_RESERVE);
        let downsized = entry_fill(
            &pair,
            false,
            5,
            &k,
            &book(600_000, 400_000, 4),
            (5 * ONE, 5 * ONE),
        )
        .unwrap();
        assert_eq!(downsized.qty, 4);
        let cash_capped = entry_fill(&pair, false, 5, &k, &p, (ONE, 5 * ONE)).unwrap();
        assert_eq!(cash_capped.qty, 2);
        assert!(entry_fill(&pair, false, 5, &k, &p, (100_000, 5 * ONE)).is_err());
        let repriced = entry_fill(
            &pair,
            false,
            5,
            &k,
            &book(430_000, 570_000, 10),
            (5 * ONE, 5 * ONE),
        )
        .unwrap();
        assert!(repriced.net < MIN_NET);
        let mut candidates = vec![
            Candidate::entry(pair.clone(), false, repriced),
            Candidate::entry(pair.clone(), false, e),
        ];
        prioritize(&mut candidates);
        assert_eq!(candidates.len(), 1);
        assert!(matches!(&candidates[0],Candidate::Entry{initial,..} if initial.net==e.net));
    }
    #[test]
    fn stages_are_one_second_apart_and_never_extend_the_execution_window() {
        let anchor = Instant::now();
        let (s1, d1) = stage_times(anchor, 1);
        let (s2, d2) = stage_times(anchor, 2);
        assert_eq!(s1 - anchor, SLOT);
        assert_eq!(s2 - anchor, SLOT * 2);
        assert_eq!(d1, s2);
        assert_eq!(d2 - anchor, SLOT * 3);
        assert!(before_deadline(anchor - Duration::from_millis(1)).is_err());
    }
}
