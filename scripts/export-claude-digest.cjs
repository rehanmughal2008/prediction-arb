#!/usr/bin/env node
/**
 * Builds a compact, Claude-Free-friendly digest (< 100 KB) of all prediction-arb logs:
 *  - research-telemetry.jsonl + history/*.jsonl(.gz) grouped by git_commit / build period
 *  - paper-trades-v2.jsonl (if unlocked)
 *  - research-logs.db (observed_markets breakdown)
 * Never reads ws-keys.json or any credentials.
 */
const fs = require('fs');
const path = require('path');
const zlib = require('zlib');
const { execFileSync } = require('child_process');
const { DatabaseSync } = require('node:sqlite');

const BASE = path.resolve(__dirname, '..');
const OUT = path.join(BASE, 'claude-log-digest.md');

function readJsonl(filePath) {
  let raw;
  try {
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
  } catch (e) {
    return { error: e.code || e.message, rows: [] };
  }
  const rows = [];
  for (const line of raw.split(/\r?\n/)) {
    if (!line.trim()) continue;
    try { rows.push(JSON.parse(line)); } catch {}
  }
  return { error: null, rows };
}

function collectTelemetryFiles() {
  const files = [];
  const histDir = path.join(BASE, 'history');
  if (fs.existsSync(histDir)) {
    const walk = (dir) => {
      for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
        const full = path.join(dir, entry.name);
        if (entry.isDirectory()) walk(full);
        else if (/^research-telemetry.*\.(jsonl(\.gz)?|tar\.gz)$/i.test(entry.name)) {
          files.push({ path: full, mtime: fs.statSync(full).mtimeMs });
        }
      }
    };
    walk(histDir);
  }
  const live = path.join(BASE, 'research-telemetry.jsonl');
  if (fs.existsSync(live)) {
    files.push({ path: live, mtime: fs.statSync(live).mtimeMs });
  }
  files.sort((a, b) => a.mtime - b.mtime);
  return files;
}

const teleFiles = collectTelemetryFiles();
const byCommit = new Map();
const getBucket = (commit) => {
  const k = commit || 'unknown';
  if (!byCommit.has(k)) {
    byCommit.set(k, {
      commit: k,
      firstTs: Infinity,
      lastTs: 0,
      scans: 0,
      scanErrors: 0,
      slowed: 0,
      liqImpaired: 0,
      kWsHit: 0, kWsTot: 0,
      pWsHit: 0, pWsTot: 0,
      stageCounts: {},
      settlementChecks: 0,
      settlementDiverged: 0,
      bondStage3: { total: 0, full: 0, partial: 0, noFill: 0, unresolved: 0, opened: 0, estNetMicro: 0 },
      leadEvents: {},
      lastPortfolio: null,
      lastApiUsage: null,
      lastWs: null,
    });
  }
  return byCommit.get(k);
};

const recentNotableStages = [];
const recentSettlements = [];

for (const f of teleFiles) {
  const { rows } = readJsonl(f.path);
  let curCommit = 'unknown';
  for (const o of rows) {
    if (o.git_commit) curCommit = o.git_commit;
    const b = getBucket(o.git_commit || curCommit);
    const ts = o.finished || o.time || o.started || 0;
    if (ts > 0) {
      if (ts < b.firstTs) b.firstTs = ts;
      if (ts > b.lastTs) b.lastTs = ts;
    }
    if (o.kind === 'scan') {
      b.scans++;
      if (o.error) b.scanErrors++;
      if (o.polling?.slowed) b.slowed++;
      if (o.polling?.liquidity_impaired) b.liqImpaired++;
      for (const bk of (o.books || [])) {
        if (bk.venue === 'Kalshi') { b.kWsTot++; if (bk.latency_ms === 0) b.kWsHit++; }
        if (bk.venue === 'Polymarket US') { b.pWsTot++; if (bk.latency_ms === 0) b.pWsHit++; }
      }
      if (o.portfolio) b.lastPortfolio = o.portfolio;
      if (o.api_usage) b.lastApiUsage = o.api_usage;
      if (o.ws) b.lastWs = o.ws;
      for (const bd of (o.bonds || [])) {
        if (bd.stage === 3) {
          b.bondStage3.total++;
          if (bd.status === 'OPENED') b.bondStage3.opened++;
          const fl = bd.fixed_limit_fill;
          if (fl) {
            if (fl.status === 'FULL_FILL') b.bondStage3.full++;
            else if (fl.status === 'PARTIAL_FILL') b.bondStage3.partial++;
            else if (fl.status === 'NO_FILL') b.bondStage3.noFill++;
            else b.bondStage3.unresolved++;
            if (typeof fl.est_net_micro === 'number') b.bondStage3.estNetMicro += fl.est_net_micro;
          }
        }
      }
      for (const ld of (o.leads || [])) {
        const st = ld.status || 'UNKNOWN';
        b.leadEvents[st] = (b.leadEvents[st] || 0) + 1;
      }
    } else if (o.kind === 'priority_stage') {
      const k = `${o.action || 'ENTRY'}:${o.status || 'UNKNOWN'}`;
      b.stageCounts[k] = (b.stageCounts[k] || 0) + 1;
      if (['OPENED', 'HEDGE_UNWIND', 'PARTIAL_EXIT', 'TAKE_PROFIT_CLOSED', 'REBALANCE_EXIT'].includes(o.status)) {
        recentNotableStages.push({
          t: ts ? new Date(ts * 1000).toISOString() : null,
          commit: o.git_commit || curCommit,
          action: o.action,
          status: o.status,
          key: o.trade_key,
          route: o.route,
          qty: o.qty,
          filled: o.filled,
          net_usd: o.estimate?.net_micro != null ? +(o.estimate.net_micro / 1e6).toFixed(4) : null,
          slip_usd: o.slippage_micro != null ? +(o.slippage_micro / 1e6).toFixed(4) : null,
        });
      }
    } else if (o.kind === 'settlement_check') {
      if (o.kalshi_result?.status === 'FINAL' && o.poly_result?.status === 'FINAL') {
        b.settlementChecks++;
        const div = o.kalshi_result.yes !== o.poly_result.yes;
        if (div) b.settlementDiverged++;
        recentSettlements.push({
          t: ts ? new Date(ts * 1000).toISOString() : null,
          key: o.trade_key,
          kalshi_yes: o.kalshi_result.yes,
          poly_yes: o.poly_result.yes,
          diverged: div,
        });
      }
    }
  }
}

// SQLite observed_markets
let obsRows = [];
try {
  const db = new DatabaseSync(path.join(BASE, 'research-logs.db'), { readOnly: true });
  obsRows = db.prepare(`
    SELECT venue, timeframe, asset,
           COUNT(*) AS total,
           SUM(CASE WHEN outcome_yes IS NOT NULL THEN 1 ELSE 0 END) AS resolved,
           SUM(CASE WHEN outcome_yes = 1 THEN 1 ELSE 0 END) AS yes_count
    FROM observed_markets
    GROUP BY venue, timeframe, asset
    ORDER BY venue, timeframe, asset
  `).all();
  db.close();
} catch (e) {
  obsRows = [{ error: e.message }];
}

// Paper ledger (if unlocked)
const ledgerRes = readJsonl(path.join(BASE, 'paper-trades-v2.jsonl'));
const ledgerKindCounts = {};
for (const ev of ledgerRes.rows) {
  const k = ev.kind || 'unknown';
  ledgerKindCounts[k] = (ledgerKindCounts[k] || 0) + 1;
}

const md = [];
md.push(`# prediction-arb Log Digest`);
md.push(`Generated: ${new Date().toISOString()} | Telemetry files parsed: ${teleFiles.length}`);
md.push('');

md.push(`## 1. Telemetry Summary by Build / Git Commit`);
for (const b of byCommit.values()) {
  if (b.scans === 0 && Object.keys(b.stageCounts).length === 0) continue;
  const span = b.firstTs < Infinity
    ? `${new Date(b.firstTs * 1000).toISOString()} -> ${new Date(b.lastTs * 1000).toISOString()}`
    : 'n/a';
  const kPct = b.kWsTot ? (100 * b.kWsHit / b.kWsTot).toFixed(1) + '%' : 'n/a';
  const pPct = b.pWsTot ? (100 * b.pWsHit / b.pWsTot).toFixed(1) + '%' : 'n/a';
  md.push(`### Commit \`${b.commit}\` (${span})`);
  md.push(`- Scans: ${b.scans} (errors: ${b.scanErrors}, slowed: ${b.slowed}, liq_impaired: ${b.liqImpaired})`);
  md.push(`- WS Hit Rates: Kalshi ${kPct} (${b.kWsHit}/${b.kWsTot}), Polymarket US ${pPct} (${b.pWsHit}/${b.pWsTot})`);
  if (b.lastWs) md.push(`- Last WS Status: \`${JSON.stringify(b.lastWs)}\``);
  if (b.lastPortfolio) md.push(`- Last Portfolio: \`${JSON.stringify(b.lastPortfolio)}\``);
  if (b.lastApiUsage) md.push(`- Last API Usage: \`${JSON.stringify(b.lastApiUsage)}\``);
  md.push(`- Arb Priority Stages: \`${JSON.stringify(b.stageCounts)}\``);
  md.push(`- Final Cross-Venue Settlements: ${b.settlementChecks} checked, ${b.settlementDiverged} diverged`);
  md.push(`- Bond Stage 3 (\`fixed_limit_fill\`): total=${b.bondStage3.total}, opened=${b.bondStage3.opened}, full=${b.bondStage3.full}, partial=${b.bondStage3.partial}, no_fill=${b.bondStage3.noFill}, unresolved=${b.bondStage3.unresolved}, est_net=$${(b.bondStage3.estNetMicro / 1e6).toFixed(4)}`);
  if (Object.keys(b.leadEvents).length) md.push(`- Lead/Lag Events: \`${JSON.stringify(b.leadEvents)}\``);
  md.push('');
}

md.push(`## 2. Recent Notable Arb Executions (Last 40)`);
md.push('```json');
md.push(JSON.stringify(recentNotableStages.slice(-40), null, 2));
md.push('```');
md.push('');

md.push(`## 3. Recent Cross-Venue Settlements (Last 30)`);
md.push('```json');
md.push(JSON.stringify(recentSettlements.slice(-30), null, 2));
md.push('```');
md.push('');

md.push(`## 4. SQLite observed_markets Summary`);
md.push('| Venue | Timeframe | Asset | Total | Resolved | YES |');
md.push('| :--- | :--- | :--- | ---: | ---: | ---: |');
for (const r of obsRows) {
  if (r.error) md.push(`| ERROR | ${r.error} | | | | |`);
  else md.push(`| ${r.venue} | ${r.timeframe} | ${r.asset} | ${r.total} | ${r.resolved} | ${r.yes_count} |`);
}
md.push('');

md.push(`## 5. Paper Ledger (\`paper-trades-v2.jsonl\`)`);
if (ledgerRes.error) {
  md.push(`- Locked by running scanner (\`${ledgerRes.error}\`). Stop \`prediction-arb.exe\` briefly and re-run \`node scripts/export-claude-digest.cjs\` or upload \`paper-trades-v2.jsonl\` directly (0.14 MB).`);
} else {
  md.push(`- Total events: ${ledgerRes.rows.length}`);
  md.push(`- By kind: \`${JSON.stringify(ledgerKindCounts)}\``);
}

fs.writeFileSync(OUT, md.join('\n') + '\n', 'utf8');
const kb = (fs.statSync(OUT).size / 1024).toFixed(1);
console.log(`Wrote ${OUT} (${kb} KB)`);
