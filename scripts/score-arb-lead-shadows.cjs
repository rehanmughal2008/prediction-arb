#!/usr/bin/env node
'use strict';

/**
 * Read-only out-of-sample shadow scorer for Arbitrage & Lead/Lag diagnostics.
 *
 * Pre-registered forward start boundary (strictly out-of-sample — never back-dated):
 *   - Default START_TS = 1798785700 (2027-01-01T06:41:40Z)
 *   - Override for historical inspection only: --since <unix_seconds>
 *
 * Evaluates (without altering any live strategy rules):
 *   Arbitrage:
 *     1. Rejection & execution-miss breakdown (reason, leg prices, sizes, quote ages)
 *     2. Shadow A — "Polymarket-first" (size Kalshi to actual Polymarket fill after delay)
 *     3. Shadow B — "<= 50% displayed depth" cap on both legs
 *     4. Shadow C — Edge-per-contract buckets (<1c, 1-2c, 2-4c, >=4c) vs miss rate & net PnL
 *   Lead/Lag:
 *     1. Exact blocking-filter counts (SPOT_IMPULSE_BELOW_MIN, GAP_BELOW_MIN, PRICE_OUT_OF_BAND, etc.)
 *     2. Shadow L1 — 8 bps spot impulse (holding 4c gap)
 *     3. Shadow L2 — 3c gap (holding 12 bps spot impulse)
 *     4. Lagging-venue catch-up curves (+5s, +15s, +60s) from research-logs.db `prices`,
 *        including fees, slippage, and delay, plus settled outcomes from `observed_markets`.
 *
 * Usage:
 *   node scripts/score-arb-lead-shadows.cjs
 *   node scripts/score-arb-lead-shadows.cjs --since 0
 */

const fs = require('fs');
const path = require('path');
const zlib = require('zlib');
const { execFileSync } = require('child_process');
const { DatabaseSync } = require('node:sqlite');

const ROOT = path.resolve(__dirname, '..');
const HIST = path.join(ROOT, 'history');
const DB_PATH = path.join(ROOT, 'research-logs.db');

// Pre-registered forward start boundary (set at commit time).
const DEFAULT_START_TS = 1798786100; // 2027-01-01T06:48:20Z

// Fee & execution constants mirroring Rust engine (micro-USD, 1_000_000 = $1.00).
const ONE = 1_000_000;
const SLIP_MICRO = 2_000;        // 0.2c per contract simulated slippage stress
const PAIR_RESERVE_MICRO = 2_000; // 0.2c per contract pair reserve
const LEAD_BUDGET_USD = 5;        // $5 default lead cap ($2 for HYPE)

function parseArgs() {
  const args = process.argv.slice(2);
  let since = DEFAULT_START_TS;
  for (let i = 0; i < args.length; i++) {
    if (args[i] === '--since' && args[i + 1] != null) {
      const n = Number(args[i + 1]);
      if (Number.isFinite(n) && n >= 0) since = Math.floor(n);
      i++;
    }
  }
  return { since };
}

function venueFeeMicro(venue, priceMicro, qty) {
  if (!qty || !priceMicro) return 0;
  const p = priceMicro / ONE;
  const coef = venue === 'Kalshi' ? 0.07 : 0.0695;
  // Mirrors venue fee rounding (ceil to nearest cent for Kalshi, micro-rounded for Poly).
  const raw = coef * p * (1 - p) * qty * ONE;
  if (venue === 'Kalshi') return Math.ceil(raw / 10_000) * 10_000;
  return Math.round(raw);
}

function loadTelemetryFiles() {
  const files = [];
  if (fs.existsSync(HIST)) {
    const dirs = fs
      .readdirSync(HIST)
      .filter((d) => /^\d+$/.test(d))
      .sort((a, b) => Number(a) - Number(b));
    for (const d of dirs) {
      const dp = path.join(HIST, d);
      const entries = fs.readdirSync(dp);
      for (const name of entries) {
        if (/^research-telemetry.*\.(jsonl(\.gz)?|tar\.gz)$/i.test(name)) {
          files.push({ path: path.join(dp, name), label: `history/${d}/${name}` });
        }
      }
    }
  }
  const active = path.join(ROOT, 'research-telemetry.jsonl');
  if (fs.existsSync(active)) files.push({ path: active, label: 'research-telemetry.jsonl' });
  return files;
}

function readTelemetryLines(filePath) {
  try {
    let raw;
    if (filePath.endsWith('.tar.gz')) {
      raw = execFileSync('tar', ['-xOzf', filePath, 'research-telemetry.jsonl'], {
        encoding: 'utf8',
        maxBuffer: 256 * 1024 * 1024,
      });
    } else if (filePath.endsWith('.gz')) {
      raw = zlib.gunzipSync(fs.readFileSync(filePath)).toString('utf8');
    } else {
      raw = fs.readFileSync(filePath, 'utf8');
    }
    return raw.split(/\r?\n/).filter(Boolean);
  } catch {
    return [];
  }
}

function median(arr) {
  if (!arr.length) return null;
  const s = [...arr].sort((a, b) => a - b);
  const m = Math.floor(s.length / 2);
  return s.length % 2 ? s[m] : (s[m - 1] + s[m]) / 2;
}

function mean(arr) {
  if (!arr.length) return null;
  return arr.reduce((a, b) => a + b, 0) / arr.length;
}

function fmtCents(micro) {
  if (micro == null) return 'n/a';
  const sign = micro >= 0 ? '+' : '-';
  return `${sign}${(Math.abs(micro) / 10_000).toFixed(2)}c`;
}

function fmtUsd(micro) {
  if (micro == null) return 'n/a';
  const sign = micro >= 0 ? '+' : '-';
  return `${sign}$${(Math.abs(micro) / ONE).toFixed(3)}`;
}

function fmtPct(num, den) {
  if (!den) return '0.0%';
  return `${((num / den) * 100).toFixed(1)}%`;
}

function edgeBucket(netPerContractMicro) {
  if (netPerContractMicro == null) return 'unknown';
  if (netPerContractMicro < 10_000) return '<1c';
  if (netPerContractMicro < 20_000) return '1-2c';
  if (netPerContractMicro < 40_000) return '2-4c';
  return '>=4c';
}

function openDb() {
  if (!fs.existsSync(DB_PATH)) return null;
  try {
    return new DatabaseSync(DB_PATH, { readOnly: true });
  } catch {
    return null;
  }
}

function lookupPriceAt(stmt, marketId, side, targetTs, tolSecs) {
  if (!stmt || !marketId) return null;
  const rows = stmt.all(marketId, targetTs - tolSecs, targetTs + tolSecs, targetTs);
  if (!rows.length) return null;
  const row = rows[0];
  const p = side === 'YES' ? row.yes_ask : row.no_ask;
  return p != null && p > 0 ? Math.round(p * ONE) : null;
}

function main() {
  const { since } = parseArgs();
  const files = loadTelemetryFiles();

  // Arbitrage accumulators
  const arbRejectReasons = new Map();
  const arbStage3 = [];
  const edgeBuckets = new Map([
    ['<1c', { attempts: 0, full: 0, asym: 0, miss: 0, netMicro: 0 }],
    ['1-2c', { attempts: 0, full: 0, asym: 0, miss: 0, netMicro: 0 }],
    ['2-4c', { attempts: 0, full: 0, asym: 0, miss: 0, netMicro: 0 }],
    ['>=4c', { attempts: 0, full: 0, asym: 0, miss: 0, netMicro: 0 }],
    ['unknown', { attempts: 0, full: 0, asym: 0, miss: 0, netMicro: 0 }],
  ]);

  // Lead accumulators
  const leadStatusCounts = new Map();
  const leadSignals = [];

  let totalScans = 0;
  let minTs = Infinity;
  let maxTs = 0;

  for (const f of files) {
    const lines = readTelemetryLines(f.path);
    for (const line of lines) {
      let rec;
      try {
        rec = JSON.parse(line);
      } catch {
        continue;
      }
      const ts = Number(rec.started || rec.finished || rec.unix_time || rec.ts || 0);
      if (!ts || ts < since) continue;
      totalScans++;
      if (ts < minTs) minTs = ts;
      if (ts > maxTs) maxTs = ts;

      // 1) Arbitrage priority events
      const pEvents = Array.isArray(rec.priority)
        ? rec.priority
        : Array.isArray(rec.priority_events)
          ? rec.priority_events
          : [];
      for (const ev of pEvents) {
        if ((ev.action || ev.kind) !== 'ENTRY') continue;
        const stage = Number(ev.stage || 0);
        const status = ev.status || 'UNKNOWN';
        const reason = ev.error || status;
        if (status === 'REJECTED' || status === 'PARTIAL_ENTRY' || status === 'HEDGE_UNWIND') {
          const key = `S${stage}:${reason}`;
          arbRejectReasons.set(key, (arbRejectReasons.get(key) || 0) + 1);
        }
        if (stage === 3) {
          arbStage3.push({ ts, ev });
        }
      }

      // 2) Lead/Lag events
      const lEvents = Array.isArray(rec.leads) ? rec.leads : [];
      for (const le of lEvents) {
        const st = le.status || 'UNKNOWN';
        leadStatusCounts.set(st, (leadStatusCounts.get(st) || 0) + 1);
        if (le.market_id && le.venue && le.side && le.lag_ask_micro != null) {
          leadSignals.push({ ts, ...le });
        }
      }
    }
  }

  // --- Arbitrage Shadow Scoring ---
  const baseStats = { attempts: 0, full: 0, asym: 0, miss: 0, polyShort: 0, kalshiShort: 0, netMicro: 0 };
  const polyFirstStats = { attempts: 0, hedged: 0, skipped: 0, netMicro: 0 };
  const halfDepthStats = { eligible: 0, blocked: 0, full: 0, asym: 0, miss: 0, netMicro: 0 };

  for (const { ev } of arbStage3) {
    const qty = Number(ev.submitted_qty || ev.qty || 0);
    const filled = Array.isArray(ev.filled) ? ev.filled.map(Number) : [0, 0];
    const [fk, fp] = filled;
    const cost = Array.isArray(ev.cost_micro) ? ev.cost_micro.map(Number) : [0, 0];
    const fees = Array.isArray(ev.fees_micro) ? ev.fees_micro.map(Number) : [0, 0];
    const diag = ev.diag || {};
    const sigDepth = Array.isArray(diag.signal_depth_at_cap) ? diag.signal_depth_at_cap : [null, null];
    const postPrice = Array.isArray(diag.post_delay_price_micro) ? diag.post_delay_price_micro : [null, null];
    const postSize = Array.isArray(diag.post_delay_size) ? diag.post_delay_size : [null, null];
    const netPerContract =
      diag.expected_net_per_contract_micro != null
        ? Number(diag.expected_net_per_contract_micro)
        : ev.estimate && ev.estimate.net_micro != null && qty > 0
          ? Math.trunc(Number(ev.estimate.net_micro) / qty)
          : ev.initial_net_micro != null && qty > 0
            ? Math.trunc(Number(ev.initial_net_micro) / qty)
            : null;

    // Baseline outcome
    baseStats.attempts++;
    const isFull = qty > 0 && fk === qty && fp === qty;
    const isMiss = fk === 0 && fp === 0;
    const isAsym = !isFull && !isMiss;
    if (isFull) baseStats.full++;
    else if (isMiss) baseStats.miss++;
    else {
      baseStats.asym++;
      if (fp < fk) baseStats.polyShort++;
      if (fk < fp) baseStats.kalshiShort++;
    }

    // Approximate realized net for baseline: paired qty * $1 - cost - fees - reserve (or unwind loss if recorded)
    const paired = Math.min(fk, fp);
    let estNet = 0;
    if (isFull && ev.estimate && ev.estimate.net_micro != null) {
      estNet = Number(ev.estimate.net_micro);
    } else if (ev.execution && ev.execution.loss_micro != null) {
      estNet = -Number(ev.execution.loss_micro);
    } else if (paired > 0) {
      estNet = paired * ONE - (cost[0] + cost[1] + fees[0] + fees[1] + paired * PAIR_RESERVE_MICRO);
    }
    baseStats.netMicro += estNet;

    // Edge-per-contract bucket
    const b = edgeBuckets.get(edgeBucket(netPerContract));
    b.attempts++;
    if (isFull) b.full++;
    else if (isMiss) b.miss++;
    else b.asym++;
    b.netMicro += estNet;

    // Shadow A: Polymarket-first (send Kalshi only after Polymarket fills, sized to fp)
    polyFirstStats.attempts++;
    if (fp <= 0) {
      // Polymarket didn't fill -> Kalshi never sent -> 0 one-sided Kalshi fill!
      polyFirstStats.skipped++;
    } else {
      const kAvail = postSize[0] != null ? Number(postSize[0]) : fk;
      const kQty = Math.min(fp, kAvail);
      const kPx = postPrice[0] != null ? Number(postPrice[0]) + SLIP_MICRO : fk > 0 ? Math.round(cost[0] / fk) + SLIP_MICRO : null;
      const pCost = cost[1];
      const pFee = fees[1];
      if (kQty === fp && kPx != null && kPx < ONE) {
        const kCost = kPx * kQty;
        const kFee = venueFeeMicro('Kalshi', kPx, kQty);
        const pfNet = kQty * ONE - (kCost + kFee + pCost + pFee + kQty * PAIR_RESERVE_MICRO);
        polyFirstStats.hedged++;
        polyFirstStats.netMicro += pfNet;
      } else {
        // Kalshi moved away / insufficient size after waiting for Poly -> model conservative unwind slip
        polyFirstStats.netMicro -= fp * (SLIP_MICRO * 3);
      }
    }

    // Shadow B: Require <= 50% of displayed depth at cap on both legs
    if (sigDepth[0] != null && sigDepth[1] != null) {
      const okHalf = qty <= Math.floor(Number(sigDepth[0]) / 2) && qty <= Math.floor(Number(sigDepth[1]) / 2);
      if (okHalf) {
        halfDepthStats.eligible++;
        if (isFull) halfDepthStats.full++;
        else if (isMiss) halfDepthStats.miss++;
        else halfDepthStats.asym++;
        halfDepthStats.netMicro += estNet;
      } else {
        halfDepthStats.blocked++;
      }
    }
  }

  // --- Lead/Lag Shadow & Catch-Up Scoring ---
  const db = openDb();
  const priceStmt = db
    ? db.prepare(
        `SELECT unix_time, yes_ask, no_ask
         FROM prices
         WHERE market_id = ? AND unix_time BETWEEN ? AND ?
         ORDER BY ABS(unix_time - ?) ASC
         LIMIT 1`
      )
    : null;
  const outcomeStmt = db
    ? db.prepare(`SELECT outcome_yes FROM observed_markets WHERE market_id = ? LIMIT 1`)
    : null;

  const horizons = [
    { label: '+5s', dt: 5, tol: 3, deltas: [], netDeltas: [], caughtUp: 0 },
    { label: '+15s', dt: 15, tol: 4, deltas: [], netDeltas: [], caughtUp: 0 },
    { label: '+60s', dt: 60, tol: 10, deltas: [], netDeltas: [], caughtUp: 0 },
  ];

  function evalLeadShadow(name, minGapMicro, minBps) {
    return { name, minGapMicro, minBps, signals: 0, resolved: 0, wins: 0, netMicro: 0, d15: [] };
  }
  const leadShadows = [
    evalLeadShadow('Baseline (4c gap, 12 bps)', 40_000, 12),
    evalLeadShadow('Shadow L1 (4c gap, 8 bps)', 40_000, 8),
    evalLeadShadow('Shadow L2 (3c gap, 12 bps)', 30_000, 12),
  ];

  // Deduplicate lead signals per (market_id, side, 15s bucket) for cleaner catch-up & shadow counts
  const seenLeadKey = new Set();
  const dedupedLeads = [];
  for (const s of leadSignals) {
    const bucket = Math.floor(s.ts / 15);
    const dk = `${s.market_id}:${s.side}:${bucket}`;
    if (seenLeadKey.has(dk)) continue;
    seenLeadKey.add(dk);
    dedupedLeads.push(s);
  }

  for (const s of dedupedLeads) {
    const entryAsk = Number(s.lag_ask_micro);
    const fee1 = venueFeeMicro(s.venue, entryAsk, 1);
    const entryAllIn = entryAsk + SLIP_MICRO + fee1;

    // Catch-up curves for EVERY signal (traded or not)
    let d15Val = null;
    for (const h of horizons) {
      const futurePx = lookupPriceAt(priceStmt, s.market_id, s.side, s.ts + h.dt, h.tol);
      if (futurePx != null) {
        const delta = futurePx - entryAsk;
        const netDelta = futurePx - entryAllIn;
        h.deltas.push(delta);
        h.netDeltas.push(netDelta);
        if (delta > 0) h.caughtUp++;
        if (h.dt === 15) d15Val = delta;
      }
    }

    // Shadow rules evaluation (preserving HYPE stricter band/cap, 20-65c non-HYPE, 120-840s left)
    const isHype = s.asset === 'HYPE';
    const minPx = isHype ? 400_000 : 200_000;
    const maxPx = 650_000;
    const secsOk = s.secs_left == null || (s.secs_left >= 120 && s.secs_left <= 840);
    const priceOk = entryAsk >= minPx && entryAsk <= maxPx;
    const gap = Number(s.lead_gap_micro || 0);
    const absBps = s.spot_impulse_bps != null ? Math.abs(Number(s.spot_impulse_bps)) : 0;

    let resolvedOutcome = null;
    if (outcomeStmt && s.market_id) {
      const row = outcomeStmt.get(s.market_id);
      if (row && row.outcome_yes === 1) resolvedOutcome = 'YES';
      else if (row && row.outcome_yes === 0) resolvedOutcome = 'NO';
    }

    for (const sh of leadShadows) {
      const reqGap = isHype ? Math.max(sh.minGapMicro, 60_000) : sh.minGapMicro;
      const reqBps = isHype ? Math.max(sh.minBps, 20) : sh.minBps;
      if (secsOk && priceOk && gap >= reqGap && absBps >= reqBps && gap > fee1 + SLIP_MICRO) {
        sh.signals++;
        if (d15Val != null) sh.d15.push(d15Val);
        if (resolvedOutcome != null) {
          const budget = (isHype ? 2 : LEAD_BUDGET_USD) * ONE;
          const qty = Math.min(50, Math.floor(budget / Math.max(1, entryAsk + SLIP_MICRO)));
          if (qty > 0) {
            sh.resolved++;
            const won = resolvedOutcome === s.side;
            if (won) sh.wins++;
            const totalFee = venueFeeMicro(s.venue, entryAsk + SLIP_MICRO, qty);
            const totalCost = (entryAsk + SLIP_MICRO) * qty;
            sh.netMicro += (won ? qty * ONE : 0) - totalCost - totalFee;
          }
        }
      }
    }
  }

  if (db) db.close();

  // --- Print Report ---
  const sinceIso = new Date(since * 1000).toISOString();
  const span =
    totalScans > 0
      ? `${new Date(minTs * 1000).toISOString()} -> ${new Date(maxTs * 1000).toISOString()}`
      : 'no scans in forward window yet';
  console.log(`=== Arbitrage & Lead/Lag Shadow Scorer (Read-Only) ===`);
  console.log(`Pre-registered START_TS : ${since} (${sinceIso})`);
  console.log(`Scans in window         : ${totalScans} (${span})`);
  console.log('');

  console.log('--- 1. Arbitrage Rejections & Misses ---');
  if (arbRejectReasons.size === 0) {
    console.log('  (none in window)');
  } else {
    for (const [k, v] of [...arbRejectReasons.entries()].sort((a, b) => b[1] - a[1])) {
      console.log(`  ${String(v).padStart(5)}  ${k}`);
    }
  }
  console.log('');

  console.log('--- 2. Arbitrage Shadow Comparison (Stage 3 Attempts) ---');
  console.log(
    `  Baseline       : ${baseStats.attempts} attempts | ${baseStats.full} full | ${baseStats.asym} asym (Poly short: ${baseStats.polyShort}, Kalshi short: ${baseStats.kalshiShort}) | ${baseStats.miss} zero-fill | Net ${fmtUsd(baseStats.netMicro)}`
  );
  console.log(
    `  Shadow A (Poly-first): ${polyFirstStats.attempts} attempts | ${polyFirstStats.hedged} hedged | ${polyFirstStats.skipped} skipped (0 one-sided Kalshi) | Net ${fmtUsd(polyFirstStats.netMicro)}`
  );
  console.log(
    `  Shadow B (<=50% depth): ${halfDepthStats.eligible} eligible (${halfDepthStats.blocked} blocked) | ${halfDepthStats.full} full | ${halfDepthStats.asym} asym | ${halfDepthStats.miss} miss | Net ${fmtUsd(halfDepthStats.netMicro)}`
  );
  console.log('');

  console.log('--- 3. Arbitrage Edge-per-Contract Buckets ---');
  for (const [bucket, s] of edgeBuckets.entries()) {
    if (s.attempts === 0 && bucket === 'unknown') continue;
    console.log(
      `  ${bucket.padEnd(7)} : ${String(s.attempts).padStart(4)} attempts | full ${fmtPct(s.full, s.attempts).padStart(5)} | asym ${fmtPct(s.asym, s.attempts).padStart(5)} | miss ${fmtPct(s.miss, s.attempts).padStart(5)} | Net ${fmtUsd(s.netMicro)}`
    );
  }
  console.log('');

  console.log('--- 4. Lead/Lag Filter-Block Breakdown ---');
  if (leadStatusCounts.size === 0) {
    console.log('  (none in window)');
  } else {
    for (const [k, v] of [...leadStatusCounts.entries()].sort((a, b) => b[1] - a[1])) {
      console.log(`  ${String(v).padStart(5)}  ${k}`);
    }
  }
  console.log('');

  console.log(`--- 5. Lead/Lag Catch-Up Price Curves (${dedupedLeads.length} unique signals) ---`);
  for (const h of horizons) {
    console.log(
      `  ${h.label.padEnd(4)} : n=${String(h.deltas.length).padStart(4)} | caught up ${fmtPct(h.caughtUp, h.deltas.length).padStart(5)} | mean dP ${fmtCents(mean(h.deltas))} | med dP ${fmtCents(median(h.deltas))} | mean net (after fee+slip) ${fmtCents(mean(h.netDeltas))}`
    );
  }
  console.log('');

  console.log('--- 6. Lead/Lag Loose-Filter Shadows (One at a Time) ---');
  for (const sh of leadShadows) {
    console.log(
      `  ${sh.name.padEnd(28)} : ${String(sh.signals).padStart(4)} signals | ${String(sh.resolved).padStart(3)} resolved (${fmtPct(sh.wins, sh.resolved)} win) | med +15s dP ${fmtCents(median(sh.d15))} | Net ${fmtUsd(sh.netMicro)}`
    );
  }
}

main();
