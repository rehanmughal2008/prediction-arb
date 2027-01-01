#!/usr/bin/env node
/**
 * Read-only 7-day forward-test reporter for `trend-shadow.jsonl`.
 * Covers all 4 strategies (trend3_hold, trend3_control, trend6_hold, trend6_control),
 * both ledgers (flat, sized), overall + by coin + by UTC day, plus Pass Rule evaluation.
 *
 * Usage:
 *   node scripts/score-trend-shadow.cjs [path/to/trend-shadow.jsonl]
 *   node scripts/score-trend-shadow.cjs --test
 */

const fs = require('fs');
const path = require('path');

const DEFAULT_FILE = path.join(__dirname, '..', 'trend-shadow.jsonl');
const STRATEGIES = ['trend3_hold', 'trend3_control', 'trend6_hold', 'trend6_control'];
const LEDGERS = ['flat', 'sized'];

function emptyBucket() {
  return {
    signals: 0,
    skips: 0,
    skipReasons: {},
    unfilled: 0,
    fills: 0,
    contracts: 0,
    settled: 0,
    unresolved: 0,
    wins: 0,
    losses: 0,
    sumCostMicro: 0,
    sumFeeMicro: 0,
    sumNetPnlMicro: 0,
  };
}

function getBucket(map, key) {
  if (!map[key]) map[key] = emptyBucket();
  return map[key];
}

function scoreLines(lines) {
  const report = {};
  for (const s of STRATEGIES) {
    report[s] = {};
    for (const l of LEDGERS) {
      report[s][l] = {
        overall: emptyBucket(),
        byCoin: {},
        byDay: {},
        lastBalance: null,
        maxDrawdownPct: 0,
        halted: false,
      };
    }
  }

  for (const raw of lines) {
    const str = raw.trim();
    if (!str) continue;
    let r;
    try { r = JSON.parse(str); } catch { continue; }
    const strat = r.strategy;
    if (!strat || !report[strat]) continue;

    const coin = r.asset || 'UNKNOWN';
    const day = r.day_utc || (r.window_start ? new Date(r.window_start * 1000).toISOString().slice(0, 10) : 'UNKNOWN');
    const targetLedgers = r.ledger === 'both' ? LEDGERS : (LEDGERS.includes(r.ledger) ? [r.ledger] : []);

    for (const led of targetLedgers) {
      const node = report[strat][led];
      if (r.kind === 'drawdown_halt') {
        node.halted = true;
      }
      if (r.balance && typeof r.balance.equity_micro === 'number') {
        node.lastBalance = r.balance;
        if (r.balance.halted) node.halted = true;
        if (r.balance.peak_equity_micro > 0) {
          const dd = ((r.balance.peak_equity_micro - r.balance.equity_micro) / r.balance.peak_equity_micro) * 100;
          if (dd > node.maxDrawdownPct) node.maxDrawdownPct = dd;
        }
      }

      const buckets = [node.overall, getBucket(node.byCoin, coin), getBucket(node.byDay, day)];
      for (const b of buckets) {
        if (r.kind === 'signal') {
          b.signals++;
        } else if (r.kind === 'skip') {
          b.skips++;
          const reason = r.reason || 'UNKNOWN';
          b.skipReasons[reason] = (b.skipReasons[reason] || 0) + 1;
        } else if (r.kind === 'attempt' && r.status === 'UNFILLED') {
          b.unfilled++;
        } else if (r.kind === 'fill' && r.status === 'FILLED') {
          b.fills++;
          const qty = typeof r.qty === 'number' ? r.qty : 1;
          b.contracts += qty;
          if (typeof r.cost_micro === 'number') b.sumCostMicro += r.cost_micro;
          if (typeof r.fee_micro === 'number') b.sumFeeMicro += r.fee_micro;
        } else if (r.kind === 'settlement') {
          if (r.status === 'SETTLED') {
            b.settled++;
            if (r.won === true) b.wins++;
            else if (r.won === false) b.losses++;
            if (typeof r.net_pnl_micro === 'number') b.sumNetPnlMicro += r.net_pnl_micro;
          } else if (r.status === 'UNRESOLVED') {
            b.unresolved++;
          }
        }
      }
    }
  }
  return report;
}

function fmtBucket(label, b) {
  const wr = b.settled > 0 ? ((b.wins / b.settled) * 100).toFixed(1) + '%' : '  n/a';
  const avgPx = b.contracts > 0 ? (b.sumCostMicro / b.contracts / 10_000).toFixed(2) + 'c' : '   n/a';
  const netPer = b.contracts > 0 ? (b.sumNetPnlMicro / b.contracts / 10_000).toFixed(2) + 'c' : '   n/a';
  const netTot = (b.sumNetPnlMicro / 1_000_000).toFixed(4);
  const sign = b.sumNetPnlMicro >= 0 ? '+' : '';
  return `${label.padEnd(12)} | sig=${String(b.signals).padStart(4)} skip=${String(b.skips).padStart(4)} unfill=${String(b.unfilled).padStart(4)} fill=${String(b.fills).padStart(4)} qty=${String(b.contracts).padStart(4)} set=${String(b.settled).padStart(4)} | WR=${wr.padStart(6)} | avgPx=${avgPx.padStart(7)} | net/c=${netPer.padStart(7)} | tot=${sign}$${netTot}`;
}

function checkPassRule(holdNode, ctrlNode) {
  const days = Object.keys(holdNode.byDay).filter(d => holdNode.byDay[d].settled > 0).sort();
  const coins = Object.keys(holdNode.byCoin).filter(c => holdNode.byCoin[c].settled > 0);
  const hNet = holdNode.overall.sumNetPnlMicro;
  const cNet = ctrlNode.overall.sumNetPnlMicro;

  // Exclude best single day & best single coin to verify broad dependence
  let bestDayNet = 0;
  for (const d of days) if (holdNode.byDay[d].sumNetPnlMicro > bestDayNet) bestDayNet = holdNode.byDay[d].sumNetPnlMicro;
  let bestCoinNet = 0;
  for (const c of coins) if (holdNode.byCoin[c].sumNetPnlMicro > bestCoinNet) bestCoinNet = holdNode.byCoin[c].sumNetPnlMicro;

  const exBestDay = hNet - bestDayNet;
  const exBestCoin = hNet - bestCoinNet;
  const has7Days = days.length >= 7;
  const profitable = hNet > 0;
  const beatsCtrl = hNet > cNet;
  const robust = exBestDay > 0 && exBestCoin > 0;

  return {
    daysCount: days.length,
    has7Days,
    profitable,
    beatsCtrl,
    exBestDayUsd: exBestDay / 1e6,
    exBestCoinUsd: exBestCoin / 1e6,
    pass: has7Days && profitable && beatsCtrl && robust,
  };
}

function printReport(report) {
  for (const s of STRATEGIES) {
    for (const l of LEDGERS) {
      const node = report[s][l];
      const balInfo = l === 'sized' && node.lastBalance
        ? ` [eq=$${(node.lastBalance.equity_micro / 1e6).toFixed(2)}, cash=$${(node.lastBalance.cash_micro / 1e6).toFixed(2)}, peak=$${(node.lastBalance.peak_equity_micro / 1e6).toFixed(2)}, maxDD=${node.maxDrawdownPct.toFixed(1)}%, halted=${node.halted}]`
        : '';
      console.log(`\n=== ${s} (${l.toUpperCase()})${balInfo} ===`);
      console.log(fmtBucket('OVERALL', node.overall));
      const coins = Object.keys(node.byCoin).sort();
      if (coins.length) {
        console.log('  By coin:');
        for (const c of coins) console.log('  ' + fmtBucket(c, node.byCoin[c]));
      }
      const days = Object.keys(node.byDay).sort();
      if (days.length) {
        console.log('  By day (UTC):');
        for (const d of days) console.log('  ' + fmtBucket(d, node.byDay[d]));
      }
    }
  }

  console.log('\n=== 7-DAY PASS RULE CHECK (FLAT LEDGERS) ===');
  for (const [h, c] of [['trend3_hold', 'trend3_control'], ['trend6_hold', 'trend6_control']]) {
    const p = checkPassRule(report[h].flat, report[c].flat);
    console.log(
      `${h.padEnd(13)} | days=${p.daysCount}/7 | prof=${p.profitable} | beatsCtrl=${p.beatsCtrl} | exBestDay=$${p.exBestDayUsd.toFixed(3)} | exBestCoin=$${p.exBestCoinUsd.toFixed(3)} => ${p.pass ? 'PASS' : (p.has7Days ? 'FAIL' : 'COLLECTING')}`
    );
  }
}

function runSelfTest() {
  const sample = [
    JSON.stringify({ kind: 'skip', strategy: 'trend3_hold', ledger: 'both', reason: 'RESULTS_PENDING', asset: 'BTC', day_utc: '2027-01-01' }),
    JSON.stringify({ kind: 'signal', strategy: 'trend3_hold', ledger: 'flat', asset: 'BTC', day_utc: '2027-01-01' }),
    JSON.stringify({ kind: 'fill', strategy: 'trend3_hold', ledger: 'flat', status: 'FILLED', asset: 'BTC', day_utc: '2027-01-01', qty: 1, cost_micro: 720000, fee_micro: 20000 }),
    JSON.stringify({ kind: 'settlement', strategy: 'trend3_hold', ledger: 'flat', status: 'SETTLED', asset: 'BTC', day_utc: '2027-01-01', won: true, net_pnl_micro: 260000 }),
    JSON.stringify({ kind: 'fill', strategy: 'trend3_hold', ledger: 'sized', status: 'FILLED', asset: 'ETH', day_utc: '2027-01-02', qty: 2, cost_micro: 1400000, fee_micro: 40000, balance: { cash_micro: 98560000, equity_micro: 100000000, peak_equity_micro: 100000000, halted: false } }),
    JSON.stringify({ kind: 'settlement', strategy: 'trend3_hold', ledger: 'sized', status: 'SETTLED', asset: 'ETH', day_utc: '2027-01-02', won: false, net_pnl_micro: -1440000, balance: { cash_micro: 98560000, equity_micro: 98560000, peak_equity_micro: 100000000, halted: false } }),
    JSON.stringify({ kind: 'drawdown_halt', strategy: 'trend6_control', ledger: 'sized', asset: 'SOL', day_utc: '2027-01-02', balance: { cash_micro: 84000000, equity_micro: 84000000, peak_equity_micro: 100000000, halted: true } }),
  ];
  const r = scoreLines(sample);
  if (r.trend3_hold.flat.overall.skips !== 1 || r.trend3_hold.flat.overall.fills !== 1 || r.trend3_hold.flat.overall.sumNetPnlMicro !== 260000) {
    throw new Error('flat self-test failed');
  }
  if (r.trend3_hold.sized.overall.contracts !== 2 || r.trend3_hold.sized.overall.sumNetPnlMicro !== -1440000) {
    throw new Error('sized self-test failed');
  }
  if (!r.trend6_control.sized.halted || r.trend6_control.sized.maxDrawdownPct < 15.9) {
    throw new Error('drawdown halt self-test failed');
  }
  console.log('score-trend-shadow.cjs self-test PASSED (all assertions ok).');
}

if (process.argv.includes('--test')) {
  runSelfTest();
} else {
  const file = process.argv[2] || DEFAULT_FILE;
  if (!fs.existsSync(file)) {
    console.log(`No log file yet at ${file}. Run prediction-arb to collect trend-shadow records.`);
    process.exit(0);
  }
  printReport(scoreLines(fs.readFileSync(file, 'utf8').split('\n')));
}
