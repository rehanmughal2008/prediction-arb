#!/usr/bin/env node
'use strict';

/**
 * Standalone read-only historical backtester for cross-venue 15-minute
 * arbitrage take-profit thresholds using recorded local telemetry & archives.
 *
 * Reads (without modifying or locking):
 *   - research-telemetry.jsonl
 *   - history-archive-* / research-telemetry.jsonl
 *   - history-archive-* / research-telemetry.tar.gz (via system `tar -xOf`)
 *   - paper-trades-v2.jsonl (optional fallback when unlocked)
 *
 * Why local telemetry instead of public venue APIs:
 *   Arbitrage take-profit depends on simultaneous Kalshi + Polymarket US
 *   opposite-side exit depth after modeled exit fees. Neither venue exposes
 *   historical L2 orderbooks for expired 15m contracts.
 *
 * Usage:
 *   node scripts/backtest-arb-tp.cjs [options]
 *
 * Options:
 *   --days=30                           Lookback window from latest log timestamp (default: 30)
 *   --all                               Use all available local history regardless of age
 *   --targets=0.5,1,1.5,2,2.5,3,4,5,8   Comma-separated TP % targets to sweep
 *   --confirm-scans=1                   Consecutive qualifying MARKED scans required (default: 1)
 *   --json                              Emit JSON summary instead of formatted table
 *   --help                              Show help
 */

const fs = require('fs');
const path = require('path');
const readline = require('readline');
const { execFileSync } = require('child_process');

const ONE = 1_000_000;
const ROOT = path.resolve(__dirname, '..');

const DEFAULT_TARGETS = [0.5, 1.0, 1.5, 2.0, 2.5, 3.0, 3.5, 4.0, 5.0, 6.0, 8.0, 10.0];

function parseArgs(argv) {
  const opts = {
    days: 30,
    all: false,
    targets: DEFAULT_TARGETS.slice(),
    confirmScans: 1,
    json: false,
    help: false,
  };
  for (const arg of argv) {
    if (arg === '--help' || arg === '-h') {
      opts.help = true;
    } else if (arg === '--all') {
      opts.all = true;
    } else if (arg === '--json') {
      opts.json = true;
    } else {
      const m = arg.match(/^--([^=]+)=(.*)$/);
      if (!m) throw new Error(`Unrecognized argument: ${arg} (use --help)`);
      const [, key, val] = m;
      if (key === 'days') {
        opts.days = Number(val);
        if (!Number.isFinite(opts.days) || opts.days <= 0) {
          throw new Error('--days must be a positive number');
        }
      } else if (key === 'targets') {
        const parsed = val
          .split(',')
          .map((s) => Number(s.trim()))
          .filter((n) => Number.isFinite(n) && n > 0 && n <= 100);
        if (!parsed.length) throw new Error('--targets must contain valid percentages (0-100)');
        opts.targets = [...new Set(parsed)].sort((a, b) => a - b);
      } else if (key === 'confirm-scans') {
        opts.confirmScans = Math.max(1, Math.floor(Number(val) || 1));
      } else {
        throw new Error(`Unrecognized option: --${key} (use --help)`);
      }
    }
  }
  return opts;
}

function discoverSources(root) {
  const sources = [];
  const entries = fs.readdirSync(root, { withFileTypes: true });
  const archiveDirs = entries
    .filter((e) => e.isDirectory() && e.name.startsWith('history-archive-'))
    .map((e) => e.name)
    .sort();

  for (const dir of archiveDirs) {
    const fullDir = path.join(root, dir);
    const jsonl = path.join(fullDir, 'research-telemetry.jsonl');
    const tgz = path.join(fullDir, 'research-telemetry.tar.gz');
    if (fs.existsSync(jsonl)) {
      sources.push({ type: 'jsonl', file: jsonl, label: `${dir}/research-telemetry.jsonl` });
    } else if (fs.existsSync(tgz)) {
      sources.push({ type: 'tgz', file: tgz, label: `${dir}/research-telemetry.tar.gz` });
    }
  }

  const active = path.join(root, 'research-telemetry.jsonl');
  if (fs.existsSync(active)) {
    sources.push({ type: 'jsonl', file: active, label: 'research-telemetry.jsonl' });
  }
  return sources;
}

function parseTradeKey(key) {
  const parts = String(key || '').split(':');
  if (parts.length !== 2) return null;
  const windowStart = Number(parts[1]);
  if (!Number.isFinite(windowStart)) return null;
  return { asset: parts[0], windowStart, windowEnd: windowStart + 900 };
}

function ensureTrade(trades, key, meta = {}) {
  let t = trades.get(key);
  if (!t) {
    const parsed = parseTradeKey(key);
    t = {
      key,
      asset: meta.asset || parsed?.asset || 'UNKNOWN',
      windowStart: parsed?.windowStart ?? null,
      windowEnd: parsed?.windowEnd ?? null,
      opened: null,
      closed: null,
      liveSource: null,
      liveNetMicro: null,
      liveTargetPct: null,
      committedMicro: null,
      qty: null,
      kalshiSideYes: null,
      polySideYes: null,
      entryEstNetMicro: null,
      marks: [],
      _markTs: new Set(),
    };
    trades.set(key, t);
  }
  if (meta.asset && t.asset === 'UNKNOWN') t.asset = meta.asset;
  if (Number.isFinite(meta.opened) && (t.opened == null || meta.opened < t.opened)) {
    t.opened = meta.opened;
  }
  if (Number.isFinite(meta.closed)) {
    t.closed = meta.closed;
  }
  if (meta.liveSource) t.liveSource = meta.liveSource;
  if (Number.isFinite(meta.liveNetMicro)) t.liveNetMicro = meta.liveNetMicro;
  if (Number.isFinite(meta.liveTargetPct)) t.liveTargetPct = meta.liveTargetPct;
  if (Number.isFinite(meta.committedMicro) && meta.committedMicro > 0) {
    t.committedMicro = meta.committedMicro;
  }
  if (Number.isFinite(meta.qty) && meta.qty > 0) {
    t.qty = meta.qty;
  }
  if (typeof meta.kalshiSideYes === 'boolean') {
    t.kalshiSideYes = meta.kalshiSideYes;
  }
  if (typeof meta.polySideYes === 'boolean') {
    t.polySideYes = meta.polySideYes;
  }
  if (Number.isFinite(meta.entryEstNetMicro)) {
    t.entryEstNetMicro = meta.entryEstNetMicro;
  }
  return t;
}

function ingestTelemetryRecord(rec, state) {
  const ts = rec.finished ?? rec.started ?? rec.time ?? rec.unix_time;
  if (Number.isFinite(ts)) {
    state.scans++;
    if (ts < state.minTs) state.minTs = ts;
    if (ts > state.maxTs) state.maxTs = ts;
  }

  // 1. Priority events give exact entry estimates (qty, committed, est net)
  if (Array.isArray(rec.priority)) {
    for (const p of rec.priority) {
      if(['PARTIAL_ENTRY','PARTIAL_EXIT','HEDGE_UNWIND','EXECUTION_EXIT'].includes(p.status))state.exclude.add(p.trade_key);
      if (p.action === 'ENTRY' && p.trade_key && p.status === 'OPENED') {
        const est = p.estimate || {};
        const qty = Number(p.qty);
        const committed =
          Number(est.yes_cost_micro || 0) +
          Number(est.no_cost_micro || 0) +
          Number(est.yes_fee_micro || 0) +
          Number(est.no_fee_micro || 0) +
          Number(est.reserve_micro || 0);
        const netMicro = Number.isFinite(est.net_micro)
          ? est.net_micro
          : Number.isFinite(qty) && committed > 0
            ? qty * ONE - committed
            : null;
        ensureTrade(state.trades, p.trade_key, {
          opened: p.time ?? ts,
          qty: Number.isFinite(qty) ? qty : null,
          committedMicro: committed > 0 ? committed : null,
          entryEstNetMicro: netMicro,
        });
      }
    }
  }

  // 2. Portfolio snapshot inside telemetry captures opened/closed arb trades
  const pTrades = rec.portfolio?.trades;
  if (Array.isArray(pTrades)) {
    for (const pt of pTrades) {
      if (pt.strategy === 'bond') continue;
      if (!pt.asset || !Number.isFinite(pt.opened)) continue;
      const ws = Math.floor(pt.opened / 900) * 900;
      const key = `${pt.asset}:${ws}`;
      const committed = Math.round(((pt.cost || 0) + (pt.fees || 0) + (pt.reserve || 0)) * ONE);
      const estNet = Number.isFinite(pt.estimated_net) ? Math.round(pt.estimated_net * ONE) : null;
      const liveNet = Number.isFinite(pt.net) ? Math.round(pt.net * ONE) : null;
      ensureTrade(state.trades, key, {
        asset: pt.asset,
        opened: pt.opened,
        closed: Number.isFinite(pt.closed) ? pt.closed : null,
        liveSource: pt.settlement_source || null,
        liveNetMicro: liveNet,
        liveTargetPct: Number.isFinite(pt.target_pct) ? pt.target_pct : null,
        committedMicro: committed > 0 ? committed : null,
        qty: Number.isFinite(pt.qty) ? pt.qty : null,
        entryEstNetMicro: estNet,
      });
    }
  }

  // 3. Marks capture live two-venue exit quotes after modeled exit fees
  if (Array.isArray(rec.marks)) {
    for (const m of rec.marks) {
      if (m.status !== 'MARKED' || !m.trade_key) continue;
      const t = ensureTrade(state.trades, m.trade_key, {
        asset: m.asset,
        committedMicro: Number(m.committed_micro),
      });
      const markTs = Number.isFinite(ts)
        ? ts
        : t.windowEnd != null && Number.isFinite(m.seconds_remaining)
          ? t.windowEnd - m.seconds_remaining
          : null;
      if (!Number.isFinite(markTs) || t._markTs.has(markTs)) continue;
      t._markTs.add(markTs);

      const kalshiNet = (m.kalshi_gross ?? 0) - (m.kalshi_exit_fee ?? 0);
      const polyNet = (m.poly_gross ?? 0) - (m.poly_exit_fee ?? 0);
      const eligible =
        kalshiNet >= 0 &&
        polyNet >= 0 &&
        Number.isFinite(m.seconds_remaining) &&
        m.seconds_remaining > 2 &&
        Number.isFinite(m.net_micro) &&
        Number.isFinite(m.return_pct);

      t.marks.push({
        ts: markTs,
        secsLeft: m.seconds_remaining,
        netMicro: m.net_micro,
        returnPct: m.return_pct,
        eligible,
      });
      state.totalMarks++;
    }
  }
}

async function ingestJsonlFile(filePath, state) {
  const rl = readline.createInterface({
    input: fs.createReadStream(filePath, { encoding: 'utf8' }),
    crlfDelay: Infinity,
  });
  for await (const line of rl) {
    if (!line.trim()) continue;
    try {
      ingestTelemetryRecord(JSON.parse(line), state);
    } catch {
      state.malformedLines++;
    }
  }
}

function ingestTarGzFile(filePath, state) {
  try {
    const listOut = execFileSync('tar', ['-tzf', filePath], { encoding: 'utf8', maxBuffer: 16 * 1024 * 1024 });
    const members = listOut
      .split(/\r?\n/)
      .map((s) => s.trim())
      .filter((s) => s.endsWith('.jsonl'));
    for (const member of members) {
      const content = execFileSync('tar', ['-xOf', filePath, member], {
        encoding: 'utf8',
        maxBuffer: 256 * 1024 * 1024,
      });
      for (const line of content.split(/\r?\n/)) {
        if (!line.trim()) continue;
        try {
          ingestTelemetryRecord(JSON.parse(line), state);
        } catch {
          state.malformedLines++;
        }
      }
    }
  } catch (err) {
    state.warnings.push(`Could not read archive ${path.basename(filePath)}: ${err.message}`);
  }
}

function ingestPaperJournalIfUnlocked(root, state) {
  const filePath = path.join(root, 'paper-trades-v2.jsonl');
  if (!fs.existsSync(filePath)) return;
  try {
    const content = fs.readFileSync(filePath, 'utf8');
    for (const line of content.split(/\r?\n/)) {
      if (!line.trim()) continue;
      let ev;
      try {
        ev = JSON.parse(line);
      } catch {
        continue;
      }
      if (ev.kind==='reduce') {state.exclude.add(ev.key);continue;}
      if (['open','execution_open'].includes(ev.kind) && ev.trade?.key) {
        if(ev.kind==='execution_open' && !ev.trade.exec?.left?.every(q=>q===ev.trade.qty)){state.exclude.add(ev.trade.key);continue;}
        const tr = ev.trade;
        const committed =
          (tr.kalshi_cost || 0) +
          (tr.poly_cost || 0) +
          (tr.kalshi_fee || 0) +
          (tr.poly_fee || 0) +
          (tr.kalshi_reserve || 0) +
          (tr.poly_reserve || 0);
        const estNet = tr.qty * ONE - committed;
        ensureTrade(state.trades, tr.key, {
          asset: tr.asset,
          opened: tr.opened,
          qty: tr.qty,
          kalshiSideYes: tr.kalshi_side_yes,
          polySideYes: tr.poly_side_yes,
          committedMicro: committed,
          entryEstNetMicro: estNet,
        });
      } else if (ev.kind === 'take_profit' && ev.key) {
        const t = state.trades.get(ev.key);
        if (t && t.committedMicro) {
          const kp = (ev.kalshi_gross || 0) - (ev.kalshi_fee || 0);
          const pp = (ev.poly_gross || 0) - (ev.poly_fee || 0);
          ensureTrade(state.trades, ev.key, {
            closed: ev.time,
            liveSource: 'TAKE_PROFIT',
            liveNetMicro: kp + pp - t.committedMicro,
            liveTargetPct: (ev.bps || 0) / 100,
          });
        }
      } else if (ev.kind === 'settle' && ev.key) {
        const t = state.trades.get(ev.key);
        if (t) {
          let liveNetMicro = null;
          if (
            Number.isFinite(t.qty) &&
            Number.isFinite(t.committedMicro) &&
            typeof t.kalshiSideYes === 'boolean' &&
            typeof t.polySideYes === 'boolean' &&
            typeof ev.kalshi_yes === 'boolean' &&
            typeof ev.poly_yes === 'boolean'
          ) {
            const kp = ev.kalshi_yes === t.kalshiSideYes ? t.qty * ONE : 0;
            const pp = ev.poly_yes === t.polySideYes ? t.qty * ONE : 0;
            liveNetMicro = kp + pp - t.committedMicro;
          }
          ensureTrade(state.trades, ev.key, {
            closed: ev.time,
            liveSource: 'VENUE_RESULTS',
            liveNetMicro,
          });
        }
      }
    }
    state.sourcesRead.push('paper-trades-v2.jsonl');
  } catch (err) {
    if (err.code === 'EBUSY' || err.code === 'EPERM') {
      state.warnings.push('paper-trades-v2.jsonl is locked by running app (skipped; telemetry used instead).');
    }
  }
}

function settlementNetMicro(trade) {
  if (trade.liveSource === 'VENUE_RESULTS' && Number.isFinite(trade.liveNetMicro)) {
    return trade.liveNetMicro;
  }
  if (Number.isFinite(trade.entryEstNetMicro)) {
    return trade.entryEstNetMicro;
  }
  if (Number.isFinite(trade.qty) && Number.isFinite(trade.committedMicro)) {
    return trade.qty * ONE - trade.committedMicro;
  }
  // Fallback: infer integer qty from committed_micro (complementary arb pays ~$1/pair)
  if (Number.isFinite(trade.committedMicro) && trade.committedMicro > 0) {
    const inferredQty = Math.ceil(trade.committedMicro / ONE);
    return inferredQty * ONE - trade.committedMicro;
  }
  return 0;
}

function simulateTarget(trades, targetPct, confirmScans) {
  let tpExits = 0;
  let settled = 0;
  let censoredAfterLiveTp = 0;
  let totalNetMicro = 0;
  let totalCommittedMicro = 0;
  let totalHoldSecs = 0;
  let peakReturnObserved = -Infinity;

  for (const t of trades) {
    const committed = t.committedMicro || 0;
    if (committed <= 0) continue;
    totalCommittedMicro += committed;

    const openTs = t.opened ?? t.marks[0]?.ts ?? t.windowStart ?? 0;
    const settleTs = t.windowEnd != null ? t.windowEnd + 60 : openTs + 900;

    let exited = false;
    if (targetPct !== null) {
      let streak = 0;
      for (const m of t.marks) {
        if (m.eligible && m.returnPct > peakReturnObserved) {
          peakReturnObserved = m.returnPct;
        }
        if (m.eligible && m.returnPct >= targetPct) {
          streak++;
          if (streak >= confirmScans) {
            tpExits++;
            totalNetMicro += m.netMicro;
            totalHoldSecs += Math.max(1, m.ts - openTs);
            exited = true;
            break;
          }
        } else {
          streak = 0;
        }
      }
    }

    if (!exited) {
      settled++;
      if (t.liveSource === 'TAKE_PROFIT' && targetPct !== null && (t.liveTargetPct == null || targetPct > t.liveTargetPct)) {
        censoredAfterLiveTp++;
      }
      totalNetMicro += settlementNetMicro(t);
      totalHoldSecs += Math.max(1, settleTs - openTs);
    }
  }

  const count = tpExits + settled;
  const totalNetUsd = totalNetMicro / ONE;
  const avgReturnPct = totalCommittedMicro > 0 ? (totalNetMicro / totalCommittedMicro) * 100 : 0;
  const avgHoldMin = count > 0 ? totalHoldSecs / count / 60 : 0;
  const lockedHours = totalHoldSecs / 3600;
  const velocityUsdPerHr = lockedHours > 0 ? totalNetUsd / lockedHours : 0;

  return {
    targetPct,
    label: targetPct === null ? 'Hold to settle' : `${targetPct.toFixed(2)}%`,
    trades: count,
    tpExits,
    settled,
    censoredAfterLiveTp,
    totalNetUsd,
    avgReturnPct,
    avgHoldMin,
    velocityUsdPerHr,
  };
}

function pad(str, len, right = false) {
  const s = String(str);
  return right ? s.padStart(len) : s.padEnd(len);
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  if (opts.help) {
    console.log(
      [
        'Usage: node scripts/backtest-arb-tp.cjs [options]',
        '',
        'Options:',
        '  --days=30                           Lookback window from latest log timestamp (default: 30)',
        '  --all                               Use all available local history',
        '  --targets=0.5,1,1.5,2,2.5,3,4,5,8   Take-profit % targets to sweep',
        '  --confirm-scans=1                   Consecutive qualifying MARKED scans required (default: 1)',
        '  --json                              Output JSON',
      ].join('\n')
    );
    return;
  }

  const sources = discoverSources(ROOT);
  const state = {
    scans: 0,
    minTs: Infinity,
    maxTs: 0,
    totalMarks: 0,
    malformedLines: 0,
    trades: new Map(), exclude:new Set(),
    sourcesRead: [],
    warnings: [],
  };

  for (const src of sources) {
    if (src.type === 'jsonl') {
      await ingestJsonlFile(src.file, state);
      state.sourcesRead.push(src.label);
    } else if (src.type === 'tgz') {
      ingestTarGzFile(src.file, state);
      state.sourcesRead.push(src.label);
    }
  }
  ingestPaperJournalIfUnlocked(ROOT, state);
  for(const key of state.exclude)state.trades.delete(key);
  if(state.exclude.size)state.warnings.push('Excluded '+state.exclude.size+' partial or recovery windows. Paired backtest results omit these risks.');

  const cutoffTs = opts.all || !Number.isFinite(state.maxTs) ? 0 : state.maxTs - opts.days * 86400;
  const eligibleTrades = [];
  for (const t of state.trades.values()) {
    t.marks.sort((a, b) => a.ts - b.ts);
    const refTs = t.opened ?? t.marks[0]?.ts ?? t.windowStart ?? 0;
    if (refTs < cutoffTs) continue;
    if (t.marks.length === 0 && t.committedMicro == null) continue;
    eligibleTrades.push(t);
  }
  eligibleTrades.sort((a, b) => (a.opened ?? a.windowStart ?? 0) - (b.opened ?? b.windowStart ?? 0));

  const spanHours = state.maxTs > state.minTs ? (state.maxTs - state.minTs) / 3600 : 0;
  const holdResult = simulateTarget(eligibleTrades, null, opts.confirmScans);
  const sweepResults = opts.targets.map((pct) => simulateTarget(eligibleTrades, pct, opts.confirmScans));
  const allResults = [...sweepResults, holdResult];

  const bestByNet = allResults.reduce((best, cur) =>
    cur.totalNetUsd > best.totalNetUsd + 1e-9 ||
    (Math.abs(cur.totalNetUsd - best.totalNetUsd) <= 1e-9 && cur.velocityUsdPerHr > best.velocityUsdPerHr)
      ? cur
      : best
  );
  const bestByVelocity = allResults.reduce((best, cur) =>
    cur.velocityUsdPerHr > best.velocityUsdPerHr ? cur : best
  );

  if (opts.json) {
    console.log(
      JSON.stringify(
        {
          sourcesRead: state.sourcesRead,
          warnings: state.warnings,
          scans: state.scans,
          totalMarks: state.totalMarks,
          spanStart: Number.isFinite(state.minTs) ? new Date(state.minTs * 1000).toISOString() : null,
          spanEnd: state.maxTs ? new Date(state.maxTs * 1000).toISOString() : null,
          spanHours: Number(spanHours.toFixed(2)),
          confirmScans: opts.confirmScans,
          tradesEvaluated: eligibleTrades.length,
          bestByNet,
          bestByVelocity,
          results: allResults,
        },
        null,
        2
      )
    );
    return;
  }

  console.log('=== Cross-Venue 15m Arbitrage Take-Profit Backtest ===');
  console.log(`Sources (${state.sourcesRead.length}): ${state.sourcesRead.join(', ') || 'none'}`);
  if (state.maxTs > 0 && Number.isFinite(state.minTs)) {
    console.log(
      `Local history span: ${new Date(state.minTs * 1000).toISOString()} -> ${new Date(state.maxTs * 1000).toISOString()} (${spanHours.toFixed(2)}h / ${(spanHours / 24).toFixed(2)}d)`
    );
  }
  console.log(
    `Scans parsed: ${state.scans} | Marked quotes: ${state.totalMarks} | Arb trades in window: ${eligibleTrades.length} | Confirm scans: ${opts.confirmScans}`
  );
  if (spanHours < 24 * opts.days) {
    console.log(
      `Note: Local logs currently cover ${spanHours.toFixed(2)}h (< ${opts.days}d requested). Re-run as more idle-test history accumulates.`
    );
  }
  for (const w of state.warnings) console.log(`Warning: ${w}`);
  console.log('');

  if (!eligibleTrades.length) {
    console.log('No marked arbitrage trades found in local telemetry yet.');
    return;
  }

  const header = [
    pad('TP Target', 15),
    pad('TP', 4, true),
    pad('Settle', 7, true),
    pad('Total Net', 11, true),
    pad('Avg Ret', 9, true),
    pad('Avg Hold', 10, true),
    pad('$/hr Lock', 11, true),
    pad('vs Hold', 10, true),
  ].join('  ');
  console.log(header);
  console.log('-'.repeat(header.length));

  for (const r of allResults) {
    const delta = r.totalNetUsd - holdResult.totalNetUsd;
    const row = [
      pad(r.label, 15),
      pad(r.tpExits, 4, true),
      pad(r.settled, 7, true),
      pad(`$${r.totalNetUsd.toFixed(4)}`, 11, true),
      pad(`${r.avgReturnPct.toFixed(2)}%`, 9, true),
      pad(`${r.avgHoldMin.toFixed(1)}m`, 10, true),
      pad(`$${r.velocityUsdPerHr.toFixed(3)}`, 11, true),
      pad(`${delta >= 0 ? '+' : '-'}$${Math.abs(delta).toFixed(4)}`, 10, true),
    ].join('  ');
    console.log(row);
  }

  console.log('');
  console.log(`Best by total net P&L:        ${bestByNet.label} ($${bestByNet.totalNetUsd.toFixed(4)}, ${bestByNet.avgReturnPct.toFixed(2)}% avg return)`);
  console.log(`Best by capital velocity:     ${bestByVelocity.label} ($${bestByVelocity.velocityUsdPerHr.toFixed(3)}/hr locked, ${bestByVelocity.avgHoldMin.toFixed(1)}m avg hold)`);

  const maxCensored = Math.max(...sweepResults.map((r) => r.censoredAfterLiveTp));
  if (maxCensored > 0) {
    console.log(
      `Note: Up to ${maxCensored} trade(s) closed early via live TP before maturity; targets above their live TP fall back to modeled settlement net.`
    );
  }
}

main().catch((err) => {
  console.error(err.message || err);
  process.exit(1);
});
