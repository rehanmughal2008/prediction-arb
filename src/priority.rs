use super::*;
use std::collections::HashSet;

pub const MIN_NET: i128 = 100_000;
pub const MIN_NET_PER_CONTRACT: i128 = 10_000;
const SLOT: Duration = Duration::from_millis(500);
const CONFIRM_WAIT: Duration = Duration::from_millis(250);
const KALSHI_ENTRY_CUSHION_MAX: u64 = 30_000;
pub const MAX_ARB_QTY: u64 = 20;
pub const MAX_ARB_VENUE_SPREAD_MICRO: u64 = 40_000;
pub fn tight_arb_spread(b: &Book) -> bool {
    let (Some(y), Some(n)) = (b.yes.first(), b.no.first()) else {
        return false;
    };
    y.price.saturating_add(n.price).saturating_sub(ONE) <= MAX_ARB_VENUE_SPREAD_MICRO
}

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
#[allow(dead_code)]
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
            let b = api.book_rest(&m).await;
            (m, b)
        });
    }
    let mut results = vec![];
    // Reserve a small evaluation budget inside each 500ms slot.
    let request_deadline = deadline - Duration::from_millis(60);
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
fn has_depth_buffer(levels: &[markets::Level], qty: u64) -> bool {
    let Some(cap) = execution::limit(levels, qty) else {
        return false;
    };
    let available: u64 = levels
        .iter()
        .take_while(|l| l.price <= cap)
        .map(|l| l.qty)
        .sum();
    let required = (qty.saturating_mul(3) + 1) / 2;
    available >= required
}
fn depth_buffered_max_qty(pair: &Match, reverse: bool, max_qty: u64, k: &Book, p: &Book) -> u64 {
    let (y, n, _, _) = sides(k, p, pair, reverse);
    if y.is_empty() || n.is_empty() || max_qty == 0 {
        return 0;
    }
    for q in (1..=max_qty).rev() {
        if has_depth_buffer(y, q) && has_depth_buffer(n, q) {
            return q;
        }
    }
    0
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
    _stage: u8,
    k: &Book,
    p: &Book,
    control: &controls::Shared,
    revision: u64,
    deadline: Instant,
    event: &mut Value,
) -> Result<u64> {
    event["kalshi_latency_ms"] = json!(k.elapsed);
    event["poly_latency_ms"] = json!(p.elapsed);
    event["kalshi_timestamp"] = json!(k.server_time);
    event["poly_timestamp"] = json!(p.server_time);
    ensure!(timing(k, p), "quote freshness or inter-venue skew rejected");
    let spread_ok = tight_arb_spread(k) && tight_arb_spread(p);
    let (k, p) = (&execution::stressed(k), &execution::stressed(p));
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
            ensure!(
                pair.kalshi.asset != markets::Asset::Hype,
                "HYPE excluded from 15m arb"
            );
            let entry_yes = [
                !(*reverse),
                if pair.aligned { *reverse } else { !(*reverse) },
            ];
            event["diag"] = arb_diag(
                [k, p],
                [None, None],
                entry_yes,
                initial.qty,
                Some(initial.net),
            );
            ensure!(spread_ok, "venue bid-ask spread too wide for safe hedge");
            ensure!(
                !g.ledger.needs_rebalance(),
                "rebalance in progress; new entries paused"
            );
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
            ensure!(
                g.ledger
                    .next_arb_key(pair.kalshi.asset.name(), pair.kalshi.window_start, now())
                    .is_some()
                    && !g
                        .ledger
                        .bond_conflict(pair.kalshi.asset.name(), pair.kalshi.window_start),
                "already traded or active bond"
            );
            let open_qty = g
                .ledger
                .arb_window_open_qty(pair.kalshi.asset.name(), pair.kalshi.window_start);
            let remaining_cap = MAX_ARB_QTY.saturating_sub(open_qty);
            ensure!(remaining_cap > 0, "window arb quantity cap reached");
            let safe_max =
                depth_buffered_max_qty(pair, *reverse, initial.qty.min(remaining_cap), k, p);
            let (y, n, _, _) = sides(k, p, pair, *reverse);
            let mut max = safe_max;
            let fill = loop {
                ensure!(max > 0, "insufficient buffered liquidity");
                let candidate = entry_fill(pair, *reverse, max, k, p, g.ledger.arb_entry_cash())?;
                let q = candidate.qty;
                if has_depth_buffer(y, q)
                    && has_depth_buffer(n, q)
                    && candidate.net >= MIN_NET.max(i128::from(q) * MIN_NET_PER_CONTRACT)
                {
                    break candidate;
                }
                max = q.saturating_sub(1);
            };
            event["qty"] = json!(fill.qty);
            event["estimate"] = entry_details(fill);
            event["diag"] = arb_diag([k, p], [None, None], entry_yes, fill.qty, Some(fill.net));
            ensure!(
                fill.net >= MIN_NET && fill.net >= i128::from(fill.qty) * MIN_NET_PER_CONTRACT,
                "net below entry threshold after fees/reserve"
            );
            before_deadline(deadline)?;
            ensure!(timing(k, p), "entry became stale");
            Ok(fill.qty)
        }
        Candidate::Exit {
            trade,
            policy,
            rebalance_exit,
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
                trade.meets_arb_tp(*policy, net)
            };
            ensure!(
                ke.net() >= 0 && pe.net() >= 0 && ok_profit,
                "take-profit threshold or venue proceeds rejected"
            );
            before_deadline(deadline)?;
            ensure!(timing(k, p), "exit became stale");
            Ok(trade.qty)
        }
    }
}
fn arb_diag(
    signal: [&Book; 2],
    post_delay: [Option<&Book>; 2],
    yes: [bool; 2],
    qty: u64,
    expected_net_micro: Option<i128>,
) -> Value {
    let mut sig_price = [None; 2];
    let mut sig_size = [None; 2];
    let mut sig_depth_at_cap = [None; 2];
    let mut post_price = [None; 2];
    let mut post_size = [None; 2];
    let mut quote_age_ms = [None; 2];
    for i in 0..2 {
        let side = execution::side(signal[i], yes[i]);
        if let Some(top) = side.first() {
            sig_price[i] = Some(top.price);
            sig_size[i] = Some(top.qty);
        }
        let cap = execution::limit(side, qty.max(1));
        sig_depth_at_cap[i] = cap.map(|c| {
            side.iter()
                .filter(|l| l.price <= c)
                .map(|l| l.qty)
                .sum::<u64>()
        });
        if let Some(pb) = post_delay[i] {
            let pside = execution::side(pb, yes[i]);
            if let Some(top) = pside.first() {
                post_price[i] = Some(top.price);
                post_size[i] = Some(top.qty);
            }
            quote_age_ms[i] = Some(pb.received.elapsed().as_millis() as u64 + pb.elapsed);
        } else {
            quote_age_ms[i] =
                Some(signal[i].received.elapsed().as_millis() as u64 + signal[i].elapsed);
        }
    }
    json!({
        "signal_price_micro": sig_price,
        "signal_size": sig_size,
        "signal_depth_at_cap": sig_depth_at_cap,
        "post_delay_price_micro": post_price,
        "post_delay_size": post_size,
        "quote_age_ms": quote_age_ms,
        "expected_net_per_contract_micro": expected_net_micro.map(|n| n / i128::from(qty.max(1))),
    })
}
struct Order {
    c: Candidate,
    qty: u64,
    signal: [Book; 2],
}
#[cfg(test)]
fn kalshi_entry_cushion(
    signal: &[Book; 2],
    yes: [bool; 2],
    qty: u64,
    mult: u64,
    k_cap: u64,
) -> u64 {
    if qty == 0 {
        return 0;
    }
    let k_adj = execution::adjust(execution::side(&signal[0], yes[0]));
    let p_adj = execution::adjust(execution::side(&signal[1], yes[1]));
    let Some(p_cap) = execution::limit(&p_adj, qty) else {
        return 0;
    };
    let Some((k_cost, k_fee)) = markets::single_leg_capped(&k_adj, qty, Venue::Kalshi, mult, k_cap)
    else {
        return 0;
    };
    let Some((p_cost, p_fee)) = markets::single_leg_capped(&p_adj, qty, Venue::Poly, mult, p_cap)
    else {
        return 0;
    };
    let buffer = qty * PAIR_RESERVE;
    let signal_net = i128::from(qty * ONE) - i128::from(k_cost + p_cost + k_fee + p_fee + buffer);
    if signal_net <= MIN_NET {
        return 0;
    }
    let mut cushion = (((signal_net - MIN_NET) as u64) / qty)
        .min(KALSHI_ENTRY_CUSHION_MAX)
        .min((ONE - 1).saturating_sub(k_cap));
    while cushion > 0 {
        let test_cap = k_cap + cushion;
        let Some((worst_k_cost, worst_k_fee)) = markets::single_leg_capped(
            &[markets::Level {
                price: test_cap,
                qty,
            }],
            qty,
            Venue::Kalshi,
            mult,
            test_cap,
        ) else {
            cushion = cushion.saturating_sub(1_000);
            continue;
        };
        let worst_net = i128::from(qty * ONE)
            - i128::from(worst_k_cost + worst_k_fee + p_cost + p_fee + buffer);
        if worst_net >= MIN_NET {
            return cushion;
        }
        cushion = cushion.saturating_sub(1_000);
    }
    0
}
fn pair_entry_cushions(signal: &[Book; 2], yes: [bool; 2], qty: u64, mult: u64) -> (u64, u64) {
    if qty == 0 {
        return (0, 0);
    }
    let k_adj = execution::adjust(execution::side(&signal[0], yes[0]));
    let p_adj = execution::adjust(execution::side(&signal[1], yes[1]));
    let (Some(k_cap), Some(p_cap)) = (execution::limit(&k_adj, qty), execution::limit(&p_adj, qty))
    else {
        return (0, 0);
    };
    let Some((k_cost, k_fee)) = markets::single_leg_capped(&k_adj, qty, Venue::Kalshi, mult, k_cap)
    else {
        return (0, 0);
    };
    let Some((p_cost, p_fee)) = markets::single_leg_capped(&p_adj, qty, Venue::Poly, mult, p_cap)
    else {
        return (0, 0);
    };
    let required = MIN_NET.max(i128::from(qty) * MIN_NET_PER_CONTRACT);
    let buffer = qty * PAIR_RESERVE;
    let signal_net = i128::from(qty * ONE) - i128::from(k_cost + p_cost + k_fee + p_fee + buffer);
    if signal_net <= required {
        return (0, 0);
    }
    // Test both limits together, retaining the per-contract profit floor.
    let single_max = (((signal_net - required) as u64) / qty).min(KALSHI_ENTRY_CUSHION_MAX);
    let mut k_cush = single_max.min((ONE - 1).saturating_sub(k_cap));
    let mut p_cush = single_max.min((ONE - 1).saturating_sub(p_cap));
    while k_cush > 0 || p_cush > 0 {
        let k_test = k_cap + k_cush;
        let p_test = p_cap + p_cush;
        let k_worst = markets::single_leg_capped(
            &[markets::Level { price: k_test, qty }],
            qty,
            Venue::Kalshi,
            mult,
            k_test,
        );
        let p_worst = markets::single_leg_capped(
            &[markets::Level { price: p_test, qty }],
            qty,
            Venue::Poly,
            mult,
            p_test,
        );
        if let (Some((wk_c, wk_f)), Some((wp_c, wp_f))) = (k_worst, p_worst) {
            let k_only_net =
                i128::from(qty * ONE) - i128::from(wk_c + wk_f + p_cost + p_fee + buffer);
            let p_only_net =
                i128::from(qty * ONE) - i128::from(k_cost + k_fee + wp_c + wp_f + buffer);
            let both_net = i128::from(qty * ONE) - i128::from(wk_c + wk_f + wp_c + wp_f + buffer);
            if k_only_net >= required && p_only_net >= required && both_net >= required {
                return (k_cush, p_cush);
            }
        }
        k_cush = k_cush.saturating_sub(1_000);
        p_cush = p_cush.saturating_sub(1_000);
    }
    (0, 0)
}
fn execute(
    order: Order,
    books: &[(Market, Result<Book>)],
    control: &controls::Shared,
    revision: u64,
    event: &mut Value,
) -> Result<&'static str> {
    let Order { c, qty, signal } = order;
    let (km, pm) = c.markets();
    let mut g = controls::lock_revision(control, revision)?;
    let time = now();
    ensure!(
        km.active_at(time) && pm.active_at(time),
        "expired before fill"
    );
    let mut entry_key = String::new();
    let (yes, mult, exit) = match &c {
        Candidate::Entry { pair, reverse, .. } => {
            ensure!(
                g.ledger.arb_enabled()
                    && !g.ledger.needs_rebalance()
                    && !g.ledger.bond_conflict(km.asset.name(), km.window_start),
                "entry no longer eligible"
            );
            ensure!(
                g.ledger
                    .arb_window_open_qty(km.asset.name(), km.window_start)
                    .saturating_add(qty)
                    <= MAX_ARB_QTY,
                "window arb quantity cap reached"
            );
            entry_key = g
                .ledger
                .next_arb_key(km.asset.name(), km.window_start, time)
                .context("entry no longer eligible")?;
            (
                [!*reverse, if pair.aligned { *reverse } else { !*reverse }],
                pair.kmult,
                false,
            )
        }
        Candidate::Exit { trade, .. } => (
            [!trade.kalshi_side_yes, !trade.poly_side_yes],
            trade.kmult,
            true,
        ),
    };
    let actual_raw = [&km, &pm].map(|m| fetch_market(books, m).ok());
    let expected_net_micro = match &c {
        Candidate::Entry { initial, .. } => Some(initial.net),
        Candidate::Exit { .. } => None,
    };
    event["diag"] = arb_diag(
        [&signal[0], &signal[1]],
        actual_raw,
        yes,
        qty,
        expected_net_micro,
    );
    let actual = [&km, &pm].map(|m| {
        fetch_market(books, m)
            .ok()
            .filter(|b| arb_fresh_book(b, m.venue))
            .map(execution::stressed)
    });
    let cash = g.ledger.cash_by_venue();
    let cushions = if exit {
        [0, 0]
    } else {
        let (kc, pc) = pair_entry_cushions(&signal, yes, qty, mult);
        event["kalshi_cap_cushion_micro"] = json!(kc);
        event["poly_cap_cushion_micro"] = json!(pc);
        [kc, pc]
    };
    let mut legs = [execution::Leg::default(); 2];
    for (i, v) in [Venue::Kalshi, Venue::Poly].into_iter().enumerate() {
        let Some(b) = actual[i].as_ref() else {
            continue;
        };
        let reference = execution::side(&signal[i], yes[i]);
        let adjusted = execution::adjust(reference);
        let cap = execution::limit(&adjusted, qty).context("missing limit")?;
        let (cost, fee) = markets::single_leg_capped(&adjusted, qty, v, mult, cap)
            .context("missing submission depth")?;
        let cushion = cushions[i];
        let effective_cap = cap.saturating_add(cushion).min(ONE - 1);
        let (max_cost, max_fee) = if cushion > 0 {
            markets::single_leg_capped(
                &[markets::Level {
                    price: effective_cap,
                    qty,
                }],
                qty,
                v,
                mult,
                effective_cap,
            )
            .unwrap_or((cost, fee))
        } else {
            (cost, fee)
        };
        let budget = if exit {
            u64::MAX
        } else {
            (max_cost + max_fee).min([cash.0, cash.1][i].saturating_sub(qty * PAIR_RESERVE / 2))
        };
        legs[i] = execution::sweep(
            execution::side(b, yes[i]),
            v,
            mult,
            qty,
            effective_cap,
            budget,
            reference[0].price,
        );
    }
    let filled = legs.map(|l| l.qty);
    event["qty"] = json!(qty);
    event["submitted_qty"] = json!(qty);
    event["filled"] = json!(filled);
    event["fees_micro"] = json!(legs.map(|l| l.fee));
    event["cost_micro"] = json!(legs.map(|l| l.cost));
    ensure!(filled != [0, 0], "no executable quantity after latency");
    let slip = legs[0].slip + legs[1].slip;
    event["slippage_micro"] = json!(slip);
    match &c {
        Candidate::Entry { pair, reverse, .. } => {
            let mut x = paper::Execution {
                filled,
                left: filled,
                slip,
                ..Default::default()
            };
            execution::recover(&mut x, [actual[0].as_ref(), actual[1].as_ref()], yes, mult);
            event["execution"] = x.json();
            let [y, n] = if *reverse { [legs[1], legs[0]] } else { legs };
            let buffer = PAIR_RESERVE * qty;
            let fees = y.fee + n.fee;
            let fill = Estimate {
                qty,
                yes_cost: y.cost,
                no_cost: n.cost,
                yes_fee: y.fee,
                no_fee: n.fee,
                fees,
                buffer,
                net: i128::from(qty * ONE) - i128::from(y.cost + n.cost + fees + buffer),
            };
            if filled == [qty; 2] {
                event["estimate"] = entry_details(fill);
            }
            event["trade_key"] = json!(entry_key);
            ensure!(
                g.ledger.open(
                    entry_key,
                    km.asset.name().into(),
                    direction_label(pair, *reverse),
                    km.id,
                    pm.id,
                    yes[0],
                    yes[1],
                    mult,
                    time,
                    km.window_end,
                    fill,
                    *reverse,
                    x
                )?,
                "ledger rejected entry"
            );
            Ok(if x.left == [0, 0] {
                "HEDGE_UNWIND"
            } else if filled != [qty; 2] {
                "PARTIAL_ENTRY"
            } else {
                "OPENED"
            })
        }
        Candidate::Exit {
            trade,
            rebalance_exit,
            policy,
            observed,
            first_net,
            ..
        } => {
            let [k, p] = legs.map(execution::Leg::quote);
            let net = k.net() + p.net() - i128::from(trade.total());
            if filled == [qty; 2]
                && k.net() >= 0
                && p.net() >= 0
                && (if *rebalance_exit {
                    net > 0
                } else {
                    trade.meets_arb_tp(*policy, net)
                })
            {
                event["estimate"] = exit_details(trade, k, p);
                if *rebalance_exit {
                    g.ledger.rebalance_profit_close(
                        &trade.key, time, *observed, *first_net, k, p, slip,
                    )?;
                } else {
                    g.ledger
                        .take_profit_close(&trade.key, time, *observed, *first_net, k, p, slip)?;
                }
                return Ok(if *rebalance_exit {
                    "REBALANCE_EXIT"
                } else {
                    "TAKE_PROFIT_CLOSED"
                });
            }
            let mut x = trade.exec;
            for (i, l) in legs.into_iter().enumerate() {
                execution::sale(&mut x, i, l);
            }
            ensure!(x.left != x.filled, "no nonnegative sale proceeds");
            event["execution"] = x.json();
            g.ledger.reduce(&trade.key, time, x)?;
            Ok(if x.left == [0, 0] {
                "EXECUTION_EXIT"
            } else {
                "PARTIAL_EXIT"
            })
        }
    }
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
    let mut orders = vec![];
    for stage in [1u8, 2u8] {
        if candidates.is_empty() {
            break;
        }
        let start = anchor + CONFIRM_WAIT * u32::from(stage);
        let deadline = start + SLOT;
        show(
            live,
            format!(
                "Confirmation {stage}/2 (+{}ms) · {} candidates",
                (CONFIRM_WAIT * u32::from(stage)).as_millis(),
                candidates.len()
            ),
        );
        tokio::time::sleep_until(tokio::time::Instant::from_std(start)).await;
        let books = if Instant::now() < deadline {
            fetch(api, &candidates, deadline).await
        } else {
            vec![]
        };
        let mut next = vec![];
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
                Ok(_) if stage == 1 => {
                    event["status"] = json!("CONFIRMED");
                    next.push(c);
                }
                Ok(qty) => {
                    event["status"] = json!("SUBMITTED");
                    orders.push(Order {
                        c,
                        qty,
                        signal: [
                            fetch_market(&books, &km)?.clone(),
                            fetch_market(&books, &pm)?.clone(),
                        ],
                    });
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
        candidates = next;
    }
    if !orders.is_empty() {
        let delay = execution::delay();
        let submitted = Instant::now();
        tokio::time::sleep(delay).await;
        let requests = orders.iter().map(|o| o.c.clone()).collect::<Vec<_>>();
        let fills = fetch(api, &requests, Instant::now() + SLOT).await;
        for o in orders {
            let mut event = o.c.event(3);
            let (km, pm) = o.c.markets();
            event["kalshi_book"] = book_health(&fills, &km);
            event["poly_book"] = book_health(&fills, &pm);
            event["delay_ms"] = json!(delay.as_millis());
            event["slip_per_contract_micro"] = json!(execution::slip());
            event["execution_elapsed_ms"] = json!(submitted.elapsed().as_millis());
            event["evaluated_elapsed_ms"] = json!(o.c.at().elapsed().as_millis());
            event["evaluated_at"] = json!(now());
            if let Candidate::Exit { trade, .. } = &o.c {
                if let Ok(mut g) = controls::lock_revision(control, revision) {
                    g.ledger.remove_mark(&trade.key);
                }
            }
            match execute(o, &fills, control, revision, &mut event) {
                Ok(status) => event["status"] = json!(status),
                Err(e) => {
                    event["status"] = json!("REJECTED");
                    event["error"] = json!(format!("{e:#}"));
                    stage_event(audit, event)?;
                    if controls::lock_revision(control, revision)
                        .is_ok_and(|g| g.ledger.snapshot()["faulted"] == true)
                    {
                        return Err(e);
                    }
                    continue;
                }
            }
            stage_event(audit, event)?;
        }
    }
    show(live, "Priority sequence finished".into());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failed_hedge_books_unwind_loss_and_replays() {
        let dir = std::env::temp_dir().join(format!("arb-fail-{}-{}", std::process::id(), now()));
        std::fs::create_dir(&dir).unwrap();
        let start = now() / 900 * 900;
        let m = |venue, id: &str| Market {
            venue,
            asset: markets::Asset::Btc,
            id: id.into(),
            title: "test".into(),
            rules: "test".into(),
            close: markets::utc_format(start + 900),
            window_start: start,
            window_end: start + 900,
            target: Some(1),
        };
        let pair = Match {
            kalshi: m(Venue::Kalshi, "K1"),
            poly: m(Venue::Poly, "P1"),
            aligned: true,
            kmult: 1000,
            reviewed: true,
        };
        let book = Book {
            yes: vec![markets::Level {
                price: 400000,
                qty: 5,
            }],
            no: vec![markets::Level {
                price: 650000,
                qty: 5,
            }],
            elapsed: 10,
            received: Instant::now(),
            server_time: Some(markets::utc_format(now())),
        };
        let mut p = book.clone();
        p.no[0].price = 400000;
        let e = entry_fill(&pair, false, 5, &book, &p, (5 * ONE, 5 * ONE)).unwrap();
        let shared = Arc::new(Mutex::new(
            controls::Controls::new(&dir, 10 * ONE as u128, true).unwrap(),
        ));
        let k = pair.kalshi.clone();
        let mut event = json!({});
        let order = Order {
            c: Candidate::entry(pair, false, e),
            qty: 5,
            signal: [book.clone(), p],
        };
        assert_eq!(
            execute(order, &[(k, Ok(book))], &shared, 0, &mut event).unwrap(),
            "HEDGE_UNWIND"
        );
        assert_eq!(event["filled"], json!([5, 0]));
        drop(shared);
        let replay = paper::Ledger::load(&dir, 10 * ONE, now()).unwrap();
        assert!(replay.open_trades().is_empty());
        assert!(replay.cash_by_venue().0 < 5 * ONE);
        assert_eq!(replay.cash_by_venue().1, 5 * ONE);
        assert_eq!(replay.snapshot()["losses"], 1);
        drop(replay);
        std::fs::remove_dir_all(dir).unwrap();
    }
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
    #[test]
    fn depth_buffer_downsizes_thin_leg_entries() {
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
        let k = book(400_000, 600_000, 200);
        let p_thin = book(600_000, 400_000, 70);
        assert_eq!(
            depth_buffered_max_qty(&pair, false, 1, &k, &book(600_000, 400_000, 1)),
            0
        );
        assert_eq!(depth_buffered_max_qty(&pair, false, 70, &k, &p_thin), 46);
        let p_deep = book(600_000, 400_000, 120);
        assert_eq!(depth_buffered_max_qty(&pair, false, 70, &k, &p_deep), 70);
    }
    #[test]
    fn kalshi_entry_cushion_allows_small_tick_while_preserving_min_net() {
        let dir = std::env::temp_dir().join(format!("arb-cush-{}-{}", std::process::id(), now()));
        std::fs::create_dir(&dir).unwrap();
        let start = now() / 900 * 900;
        let m = |venue, id: &str| Market {
            venue,
            asset: markets::Asset::Btc,
            id: id.into(),
            title: "test".into(),
            rules: "test".into(),
            close: markets::utc_format(start + 900),
            window_start: start,
            window_end: start + 900,
            target: Some(1),
        };
        let pair = Match {
            kalshi: m(Venue::Kalshi, "K2"),
            poly: m(Venue::Poly, "P2"),
            aligned: true,
            kmult: 1000,
            reviewed: true,
        };
        let mk_book = |yes, no, qty| Book {
            yes: vec![markets::Level { price: yes, qty }],
            no: vec![markets::Level { price: no, qty }],
            elapsed: 10,
            received: Instant::now(),
            server_time: Some(markets::utc_format(now())),
        };
        let k_sig = mk_book(400_000, 600_000, 20);
        let p_sig = mk_book(480_000, 520_000, 20);
        let e = entry_fill(&pair, false, 10, &k_sig, &p_sig, (10 * ONE, 10 * ONE)).unwrap();
        // Kalshi moves up +1.0c between submission and fill.
        let k_fill = mk_book(410_000, 590_000, 20);
        let p_fill = p_sig.clone();
        let shared = Arc::new(Mutex::new(
            controls::Controls::new(&dir, 20 * ONE as u128, true).unwrap(),
        ));
        let mut event = json!({});
        let order = Order {
            c: Candidate::entry(pair.clone(), false, e),
            qty: 10,
            signal: [k_sig.clone(), p_sig.clone()],
        };
        let status = execute(
            order,
            &[
                (pair.kalshi.clone(), Ok(k_fill)),
                (pair.poly.clone(), Ok(p_fill)),
            ],
            &shared,
            0,
            &mut event,
        )
        .unwrap();
        assert_eq!(status, "OPENED");
        assert_eq!(event["filled"], json!([10, 10]));
        assert!(event["kalshi_cap_cushion_micro"].as_u64().unwrap() >= 10_000);
        assert!(event["kalshi_cap_cushion_micro"].as_u64().unwrap() <= KALSHI_ENTRY_CUSHION_MAX);
        assert_eq!(
            event["diag"]["signal_price_micro"],
            json!([400_000, 520_000])
        );
        assert_eq!(
            event["diag"]["post_delay_price_micro"],
            json!([410_000, 520_000])
        );
        assert_eq!(event["diag"]["signal_size"], json!([20, 20]));
        assert_eq!(event["diag"]["post_delay_size"], json!([20, 20]));
        assert_eq!(event["diag"]["signal_depth_at_cap"], json!([20, 20]));
        assert!(
            event["diag"]["expected_net_per_contract_micro"]
                .as_i64()
                .unwrap()
                > 0
        );
        // Wide spread allows >1.5c cushion up to 3.0c while staying >= MIN_NET.
        let k_wide = mk_book(370_000, 630_000, 20);
        let p_wide = mk_book(440_000, 560_000, 20);
        let wide_cush = kalshi_entry_cushion(&[k_wide, p_wide], [true, false], 20, 1000, 371_000);
        assert!(wide_cush >= 20_000 && wide_cush <= KALSHI_ENTRY_CUSHION_MAX);
        // Tight spread at/below MIN_NET must receive zero cushion.
        let k_tight = mk_book(480_000, 520_000, 20);
        let p_tight = mk_book(500_000, 500_000, 20);
        assert_eq!(
            kalshi_entry_cushion(&[k_tight, p_tight], [true, false], 10, 1000, 481_000),
            0
        );
        drop(shared);
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn poly_entry_cushion_allows_small_tick_while_preserving_min_net() {
        let dir = std::env::temp_dir().join(format!("arb-pcush-{}-{}", std::process::id(), now()));
        std::fs::create_dir(&dir).unwrap();
        let start = now() / 900 * 900;
        let m = |venue, id: &str| Market {
            venue,
            asset: markets::Asset::Btc,
            id: id.into(),
            title: "test".into(),
            rules: "test".into(),
            close: markets::utc_format(start + 900),
            window_start: start,
            window_end: start + 900,
            target: Some(1),
        };
        let pair = Match {
            kalshi: m(Venue::Kalshi, "K3"),
            poly: m(Venue::Poly, "P3"),
            aligned: true,
            kmult: 1000,
            reviewed: true,
        };
        let mk_book = |yes, no, qty| Book {
            yes: vec![markets::Level { price: yes, qty }],
            no: vec![markets::Level { price: no, qty }],
            elapsed: 10,
            received: Instant::now(),
            server_time: Some(markets::utc_format(now())),
        };
        let k_sig = mk_book(400_000, 600_000, 20);
        let p_sig = mk_book(480_000, 520_000, 20);
        let e = entry_fill(&pair, false, 10, &k_sig, &p_sig, (10 * ONE, 10 * ONE)).unwrap();
        // Polymarket NO moves up +1.0c between submission and fill.
        let k_fill = k_sig.clone();
        let p_fill = mk_book(470_000, 530_000, 20);
        let shared = Arc::new(Mutex::new(
            controls::Controls::new(&dir, 20 * ONE as u128, true).unwrap(),
        ));
        let mut event = json!({});
        let order = Order {
            c: Candidate::entry(pair.clone(), false, e),
            qty: 10,
            signal: [k_sig, p_sig],
        };
        let status = execute(
            order,
            &[
                (pair.kalshi.clone(), Ok(k_fill)),
                (pair.poly.clone(), Ok(p_fill)),
            ],
            &shared,
            0,
            &mut event,
        )
        .unwrap();
        assert_eq!(status, "OPENED");
        assert_eq!(event["filled"], json!([10, 10]));
        let pc = event["poly_cap_cushion_micro"].as_u64().unwrap();
        let kc = event["kalshi_cap_cushion_micro"].as_u64().unwrap();
        assert!(pc >= 10_000);
        assert!(kc >= 10_000);
        // Verify worst-case simultaneous adverse tick on both legs still preserves MIN_NET.
        let k_worst = markets::single_leg_capped(
            &[markets::Level {
                price: 401_000 + kc,
                qty: 10,
            }],
            10,
            Venue::Kalshi,
            1000,
            401_000 + kc,
        )
        .unwrap();
        let p_worst = markets::single_leg_capped(
            &[markets::Level {
                price: 521_000 + pc,
                qty: 10,
            }],
            10,
            Venue::Poly,
            1000,
            521_000 + pc,
        )
        .unwrap();
        let worst_both_net = i128::from(10 * ONE)
            - i128::from(k_worst.0 + k_worst.1 + p_worst.0 + p_worst.1 + 10 * PAIR_RESERVE);
        assert!(worst_both_net >= MIN_NET);
        drop(shared);
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn tight_arb_spread_rejects_wide_or_one_sided_books() {
        let mk = |yes: Vec<u64>, no: Vec<u64>| Book {
            yes: yes
                .into_iter()
                .map(|price| markets::Level { price, qty: 10 })
                .collect(),
            no: no
                .into_iter()
                .map(|price| markets::Level { price, qty: 10 })
                .collect(),
            elapsed: 10,
            received: Instant::now(),
            server_time: None,
        };
        // 2c spread (51c + 51c = $1.02) -> allowed
        assert!(tight_arb_spread(&mk(vec![510_000], vec![510_000])));
        // 4c spread (52c + 52c = $1.04) -> allowed at boundary
        assert!(tight_arb_spread(&mk(vec![520_000], vec![520_000])));
        // 8c spread (54c + 54c = $1.08, HYPE-like) -> rejected
        assert!(!tight_arb_spread(&mk(vec![540_000], vec![540_000])));
        // One-sided book -> rejected
        assert!(!tight_arb_spread(&mk(vec![500_000], vec![])));
    }
}
