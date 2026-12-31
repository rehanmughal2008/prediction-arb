#!/usr/bin/env node
'use strict';

const fs = require('fs');
const path = require('path');
const { execFileSync } = require('child_process');
const { DatabaseSync } = require('node:sqlite');

const BASE = path.resolve(__dirname, '..');

function fmtUsd(micro) {
  const v = micro / 1e6;
  return `${v >= 0 ? '+' : '-'}$${Math.abs(v).toFixed(2)}`;
}

// 1. Collect all telemetry lines (history/1..N + current)
const arb = { opened: 0, unwinds: 0, tpClosed: 0, unwindPnl: 0, kMissed: 0, pMissed: 0, estNet: 0, estFees: 0 };
const bondBuckets = {};
const wsStats = { Kalshi: { n: 0, ws: 0, latSum: 0 }, 'Polymarket US': { n: 0, ws: 0, latSum: 0 } };
const combo = { checked: 0, sub100: 0, sub102: 0, best: [] };

function processTelemetry(text, label, isLatestSession) {
  const lines = text.split(/\r?\n/);
  for (const line of lines) {
    if (!line.trim()) continue;
    let o;
    try { o = JSON.parse(line); } catch { continue; }

    if (o.kind === 'priority_stage') {
      if (o.action === 'ENTRY' && o.status === 'OPENED') {
        arb.opened++;
        arb.estNet += o.initial_net_micro || 0;
        const fees = (o.fees_micro?.[0] || 0) + (o.fees_micro?.[1] || 0);
        arb.estFees += fees;
      } else if (o.action === 'ENTRY' && o.status === 'HEDGE_UNWIND') {
        arb.unwinds++;
        const [kf, pf] = o.filled || [0, 0];
        if (kf === 0 && pf > 0) arb.kMissed++;
        else if (pf === 0 && kf > 0) arb.pMissed++;
        const cost = (o.cost_micro?.[0] || 0) + (o.cost_micro?.[1] || 0);
        const fee = (o.fees_micro?.[0] || 0) + (o.fees_micro?.[1] || 0);
        const proc = (o.execution?.proceeds?.[0] || 0) + (o.execution?.proceeds?.[1] || 0);
        arb.unwindPnl += (proc - cost - fee);
      } else if (o.action === 'EXIT' && o.status === 'TAKE_PROFIT_CLOSED') {
        arb.tpClosed++;
      }
      continue;
    }

    if (o.kind !== 'scan') continue;

    if (isLatestSession) {
      for (const bk of (o.books || [])) {
        const st = wsStats[bk.venue];
        if (st) {
          st.n++;
          if (bk.latency_ms === 0) st.ws++;
          st.latSum += bk.latency_ms || 0;
        }
      }
    }

    const bonds = o.bonds || [];
    const byAssetPoly = {};
    for (const b of bonds) {
      const venue = b.venue || (b.poly && b.poly.startsWith('KX') ? 'Kalshi' : 'Polymarket US');
      const tf = b.timeframe || '?';
      const bkKey = `${venue} ${tf}`;
      if (!bondBuckets[bkKey]) {
        bondBuckets[bkKey] = { evals: 0, opened: 0, cost: 0, fees: 0, estNet: 0, missingSpot: 0 };
      }
      const bucket = bondBuckets[bkKey];
      bucket.evals++;
      if (b.status === 'MISSING_OR_STALE_SPOT') bucket.missingSpot++;
      if (b.status === 'OPENED') {
        bucket.opened++;
        bucket.cost += b.cost_micro || 0;
        bucket.fees += b.fee_micro || 0;
        bucket.estNet += b.est_net_micro || 0;
      }

      if (venue === 'Polymarket US' && b.target_usd) {
        (byAssetPoly[b.asset] ||= []).push(b);
      }
    }

    // Co-expiring cross-timeframe combinatorial scan
    for (const [asset, list] of Object.entries(byAssetPoly)) {
      if (list.length < 2) continue;
      for (let i = 0; i < list.length; i++) {
        for (let j = i + 1; j < list.length; j++) {
          const a = list[i], b = list[j];
          if (a.timeframe === b.timeframe) continue;
          if (Math.abs((a.seconds_remaining ?? 9999) - (b.seconds_remaining ?? -9999)) > 2) continue;
          if (a.target_usd === b.target_usd) continue;
          const low = a.target_usd < b.target_usd ? a : b;
          const high = a.target_usd < b.target_usd ? b : a;
          if (low.yes_ask_micro == null || high.no_ask_micro == null) continue;
          combo.checked++;
          const sum = (low.yes_ask_micro + high.no_ask_micro) / 1e6;
          if (sum < 1.0) combo.sub100++;
          if (sum <= 1.02) combo.sub102++;
          if (combo.best.length < 10 || sum < combo.best[combo.best.length - 1].sum) {
            combo.best.push({
              src: label,
              asset,
              pair: `${low.timeframe}(low)+${high.timeframe}(high)`,
              left: low.seconds_remaining,
              yesLow: low.yes_ask_micro / 1e6,
              noHigh: high.no_ask_micro / 1e6,
              sum: Number(sum.toFixed(4)),
            });
            combo.best.sort((x, y) => x.sum - y.sum);
            if (combo.best.length > 5) combo.best.pop();
          }
        }
      }
    }
  }
}

const histDir = path.join(BASE, 'history');
if (fs.existsSync(histDir)) {
  const dirs = fs.readdirSync(histDir).filter(d => /^\d+$/.test(d)).sort((a, b) => Number(a) - Number(b));
  for (const d of dirs) {
    const tgz = path.join(histDir, d, 'research-telemetry.tar.gz');
    if (!fs.existsSync(tgz)) continue;
    try {
      const out = execFileSync('tar', ['-xzOf', tgz], { maxBuffer: 64 * 1024 * 1024, encoding: 'utf8' });
      processTelemetry(out, `history/${d}`, false);
    } catch (_) {}
  }
}
const curFile = path.join(BASE, 'research-telemetry.jsonl');
if (fs.existsSync(curFile)) {
  const raw = fs.readFileSync(curFile, 'utf8');
  const lines = raw.split(/\r?\n/);
  let lastStart = 0;
  for (let i = lines.length - 1; i >= 0; i--) {
    if (lines[i].includes('"session_start"')) { lastStart = i; break; }
  }
  processTelemetry(lines.slice(0, lastStart).join('\n'), 'current(prev)', false);
  processTelemetry(lines.slice(lastStart).join('\n'), 'current', true);
}

// 2. Check resolved co-expiring middle rate in research-logs.db
let resolvedCoExp = 0, middleWins = 0;
const dbPath = path.join(BASE, 'research-logs.db');
if (fs.existsSync(dbPath)) {
  const db = new DatabaseSync(dbPath, { readOnly: true });
  const rows = db.prepare(`
    SELECT a.target_usd AS ta, a.outcome_yes AS oa, b.target_usd AS tb, b.outcome_yes AS ob
    FROM observed_markets a
    JOIN observed_markets b
      ON a.venue = b.venue AND a.asset = b.asset AND a.window_end = b.window_end AND a.timeframe < b.timeframe
    WHERE a.venue = 'Polymarket US' AND a.target_usd IS NOT NULL AND b.target_usd IS NOT NULL
      AND a.target_usd != b.target_usd AND a.outcome_yes IS NOT NULL AND b.outcome_yes IS NOT NULL
  `).all();
  resolvedCoExp = rows.length;
  for (const r of rows) {
    const lowOut = r.ta < r.tb ? r.oa : r.ob;
    const highOut = r.ta < r.tb ? r.ob : r.oa;
    if (lowOut === 1 && highOut === 0) middleWins++;
  }
  db.close();
}

console.log('=== 1. CROSS-VENUE 15M ARB EFFICIENCY (All Telemetry) ===');
const totalSub = arb.opened + arb.unwinds;
const unwindPct = totalSub ? ((100 * arb.unwinds) / totalSub).toFixed(1) : '0.0';
console.log(`  Opened: ${arb.opened} | Unwinds: ${arb.unwinds} (${unwindPct}% — Kalshi missed: ${arb.kMissed}, Poly missed: ${arb.pMissed}) | TP Closed: ${arb.tpClosed}`);
console.log(`  Est. Opened Net: ${fmtUsd(arb.estNet)} (Fees: $${(arb.estFees / 1e6).toFixed(2)}) | Unwind Drag: ${fmtUsd(arb.unwindPnl)}`);

console.log('\n=== 2. BONDING BY VENUE & TIMEFRAME (All Telemetry) ===');
for (const [k, v] of Object.entries(bondBuckets).sort((a, b) => b[1].evals - a[1].evals)) {
  const roi = v.cost > 0 ? ((100 * v.estNet) / (v.cost + v.fees)).toFixed(2) : '0.00';
  console.log(`  ${k.padEnd(20)} evals=${String(v.evals).padStart(5)} opened=${String(v.opened).padStart(3)} cost=$${(v.cost / 1e6).toFixed(2).padStart(6)} fees=$${(v.fees / 1e6).toFixed(2).padStart(5)} estNet=${fmtUsd(v.estNet).padStart(7)} (${roi}% ROC) staleSpot=${v.missingSpot}`);
}

console.log('\n=== 3. CURRENT SESSION WEBSOCKET HEALTH ===');
for (const [v, st] of Object.entries(wsStats)) {
  const pct = st.n ? ((100 * st.ws) / st.n).toFixed(1) : '0.0';
  const avg = st.n ? (st.latSum / st.n).toFixed(1) : '0.0';
  console.log(`  ${v.padEnd(15)} WS hits: ${st.ws}/${st.n} (${pct}%) | avg latency: ${avg} ms`);
}

console.log('\n=== 4. CO-EXPIRING COMBINATORIAL ARB SCAN (Polymarket 5m/15m/1h) ===');
console.log(`  Resolved pairs: ${resolvedCoExp} | Middle double-wins ($2): ${middleWins} (${resolvedCoExp ? ((100 * middleWins) / resolvedCoExp).toFixed(1) : '0.0'}%)`);
console.log(`  Quote pairs checked: ${combo.checked} | Sum < $1.00: ${combo.sub100} | Sum <= $1.02: ${combo.sub102}`);
for (const g of combo.best) {
  console.log(`  Best: [${g.src}] ${g.asset} ${g.pair} @ ${g.left}s left -> YES_low=$${g.yesLow} + NO_high=$${g.noHigh} = $${g.sum}`);
}
