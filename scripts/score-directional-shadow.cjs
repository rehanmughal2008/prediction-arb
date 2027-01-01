#!/usr/bin/env node
/**
 * Offline scorer & probability-calibration report for `directional-shadow.jsonl`.
 *
 * Reports:
 * - Strategy A (`momentum_cont`), Strategy B (`mean_reversion`), Strategy C (`prob_mispricing`)
 * - Flat (1-contract) vs Sized ($100 start) ledgers
 * - Breakdown by Venue (Kalshi vs Poly), Coin (BTC/ETH/SOL/XRP), and UTC Day
 * - Hold-to-Settlement vs Early-Exit (+5c / +10c TP hit rates & counterfactual P&L)
 * - Strategy C Calibration Table: Brier Score, Expected Calibration Error (ECE),
 *   and 10%-bucket predicted probability vs realized win rate.
 *
 * Usage:
 *   node scripts/score-directional-shadow.cjs [path/to/directional-shadow.jsonl]
 *   node scripts/score-directional-shadow.cjs --test
 */

const fs = require("fs");
const path = require("path");
const assert = require("assert");

const ONE = 1_000_000;
const STRATEGIES = ["momentum_cont", "mean_reversion", "prob_mispricing"];
const LEDGERS = ["flat", "sized"];

function fmtUsd(micro) {
  const sign = micro < 0 ? "-" : "";
  return `${sign}$${(Math.abs(micro) / ONE).toFixed(4)}`;
}

function fmtCents(micro) {
  const sign = micro < 0 ? "-" : "";
  return `${sign}${(Math.abs(micro) / 10_000).toFixed(2)}c`;
}

function fmtPct(num, den) {
  if (!den) return "n/a";
  return `${((num / den) * 100).toFixed(1)}%`;
}

function newBucket() {
  return {
    fills: 0,
    resolved: 0,
    unresolved: 0,
    wins: 0,
    losses: 0,
    qty: 0,
    costMicro: 0,
    feeMicro: 0,
    netMicro: 0,
    tp5Hits: 0,
    tp10Hits: 0,
    tp5CounterfactualMicro: 0,
    tp10CounterfactualMicro: 0,
  };
}

function addResolved(b, rec) {
  b.resolved += 1;
  const qty = rec.qty || 1;
  b.qty += qty;
  b.costMicro += rec.fill_cost_micro || 0;
  b.feeMicro += rec.fee_micro || 0;
  const net = rec.net_pnl_micro || 0;
  b.netMicro += net;
  if (rec.won) b.wins += 1;
  else b.losses += 1;

  if (rec.tp5_hit) {
    b.tp5Hits += 1;
    // Conservative early-exit counterfactual: +5c gross minus 2x entry fee (entry + exit)
    b.tp5CounterfactualMicro += qty * 50_000 - 2 * (rec.fee_micro || 0);
  } else {
    b.tp5CounterfactualMicro += net;
  }

  if (rec.tp10_hit) {
    b.tp10Hits += 1;
    b.tp10CounterfactualMicro += qty * 100_000 - 2 * (rec.fee_micro || 0);
  } else {
    b.tp10CounterfactualMicro += net;
  }
}

function scoreRecords(records) {
  const summary = {};
  const byVenue = {};
  const byCoin = {};
  const byDay = {};
  const skips = {};
  const calSamples = []; // Strategy C Flat resolved settlements

  for (const s of STRATEGIES) {
    summary[s] = {};
    skips[s] = {};
    for (const l of LEDGERS) {
      summary[s][l] = newBucket();
    }
  }

  for (const r of records) {
    const s = r.strategy;
    if (!summary[s]) continue;

    if (r.kind === "skip") {
      const reason = r.reason || "UNKNOWN";
      skips[s][reason] = (skips[s][reason] || 0) + 1;
      continue;
    }

    const l = r.ledger;
    if (!summary[s][l]) continue;

    if (r.kind === "fill") {
      summary[s][l].fills += 1;
      continue;
    }

    if (r.kind === "settlement") {
      if (r.status === "RESOLVED") {
        addResolved(summary[s][l], r);

        if (l === "flat") {
          const vk = `${s}|${r.venue || "unknown"}`;
          byVenue[vk] = byVenue[vk] || newBucket();
          addResolved(byVenue[vk], r);

          const ck = `${s}|${r.asset || "unknown"}`;
          byCoin[ck] = byCoin[ck] || newBucket();
          addResolved(byCoin[ck], r);

          const dk = `${s}|${r.day_utc || "unknown"}`;
          byDay[dk] = byDay[dk] || newBucket();
          addResolved(byDay[dk], r);

          if (s === "prob_mispricing" && typeof r.model_prob === "number") {
            calSamples.push({
              p: r.model_prob,
              y: r.won ? 1 : 0,
              ask: (r.fill_price_micro || 0) / ONE,
              ev: (r.ev_micro || 0) / 10_000,
              netC: (r.net_pnl_micro || 0) / 10_000,
            });
          }
        }
      } else {
        summary[s][l].unresolved += 1;
      }
    }
  }

  // Calibration metrics for Strategy C
  let brier = null;
  let ece = null;
  const calBuckets = Array.from({ length: 10 }, (_, i) => ({
    label: `${i * 10}-${(i + 1) * 10}%`,
    n: 0,
    sumP: 0,
    sumY: 0,
    sumNetC: 0,
  }));

  if (calSamples.length > 0) {
    let brierSum = 0;
    for (const c of calSamples) {
      brierSum += (c.p - c.y) ** 2;
      const idx = Math.min(9, Math.max(0, Math.floor(c.p * 10)));
      const b = calBuckets[idx];
      b.n += 1;
      b.sumP += c.p;
      b.sumY += c.y;
      b.sumNetC += c.netC;
    }
    brier = brierSum / calSamples.length;
    let eceSum = 0;
    for (const b of calBuckets) {
      if (b.n > 0) {
        eceSum += (b.n / calSamples.length) * Math.abs(b.sumP / b.n - b.sumY / b.n);
      }
    }
    ece = eceSum;
  }

  return { summary, byVenue, byCoin, byDay, skips, calSamples, brier, ece, calBuckets };
}

function printReport(res) {
  console.log("=== DIRECTIONAL SHADOW REPORT (15m Kalshi & Polymarket US) ===\n");

  console.log("1. OVERALL BY STRATEGY & LEDGER");
  console.log(
    "Strategy         | Ledger | Fills | Res | Win%  | AvgPx  | Net/Ctr | Total Net  | TP+5c CF   | TP+10c CF"
  );
  console.log("-".repeat(104));
  for (const s of STRATEGIES) {
    for (const l of LEDGERS) {
      const b = res.summary[s][l];
      const avgPx = b.qty ? fmtCents(b.costMicro / b.qty) : "n/a";
      const netPer = b.qty ? fmtCents(b.netMicro / b.qty) : "n/a";
      console.log(
        `${s.padEnd(16)} | ${l.padEnd(6)} | ${String(b.fills).padStart(5)} | ${String(b.resolved).padStart(3)} | ${fmtPct(b.wins, b.resolved).padStart(5)} | ${avgPx.padStart(6)} | ${netPer.padStart(7)} | ${fmtUsd(b.netMicro).padStart(10)} | ${fmtUsd(b.tp5CounterfactualMicro).padStart(10)} | ${fmtUsd(b.tp10CounterfactualMicro).padStart(10)}`
      );
    }
  }

  console.log("\n2. FLAT LEDGER BY VENUE");
  const vKeys = Object.keys(res.byVenue).sort();
  if (vKeys.length === 0) console.log("  (no resolved trades yet)");
  for (const k of vKeys) {
    const b = res.byVenue[k];
    console.log(
      `  ${k.padEnd(26)} res=${b.resolved} W/L=${b.wins}/${b.losses} (${fmtPct(b.wins, b.resolved)}) net=${fmtUsd(b.netMicro)} (${b.qty ? fmtCents(b.netMicro / b.qty) : "n/a"}/ctr)`
    );
  }

  console.log("\n3. FLAT LEDGER BY COIN");
  const cKeys = Object.keys(res.byCoin).sort();
  if (cKeys.length === 0) console.log("  (no resolved trades yet)");
  for (const k of cKeys) {
    const b = res.byCoin[k];
    console.log(
      `  ${k.padEnd(26)} res=${b.resolved} W/L=${b.wins}/${b.losses} (${fmtPct(b.wins, b.resolved)}) net=${fmtUsd(b.netMicro)} (${b.qty ? fmtCents(b.netMicro / b.qty) : "n/a"}/ctr)`
    );
  }

  console.log("\n4. STRATEGY C (PROBABILITY MISPRICING) CALIBRATION");
  if (res.calSamples.length === 0) {
    console.log("  (no resolved prob_mispricing trades yet)");
  } else {
    console.log(
      `  n=${res.calSamples.length} | Brier=${res.brier.toFixed(4)} | ECE=${(res.ece * 100).toFixed(2)}%`
    );
    console.log("  Bucket   |   n | Pred%  | Real%  | Diff   | AvgNet/Ctr");
    for (const b of res.calBuckets) {
      if (b.n === 0) continue;
      const pred = (b.sumP / b.n) * 100;
      const real = (b.sumY / b.n) * 100;
      const diff = real - pred;
      console.log(
        `  ${b.label.padEnd(8)} | ${String(b.n).padStart(3)} | ${pred.toFixed(1).padStart(5)}% | ${real.toFixed(1).padStart(5)}% | ${(diff >= 0 ? "+" : "") + diff.toFixed(1).padStart(5)}% | ${(b.sumNetC / b.n).toFixed(2)}c`
      );
    }
  }

  console.log("\n5. SKIP REASONS");
  for (const s of STRATEGIES) {
    const entries = Object.entries(res.skips[s]);
    if (entries.length === 0) continue;
    const line = entries.map(([k, v]) => `${k}=${v}`).join(", ");
    console.log(`  ${s}: ${line}`);
  }
}

function runSelfTest() {
  const sample = [
    {
      kind: "fill",
      strategy: "prob_mispricing",
      ledger: "flat",
      venue: "kalshi",
      asset: "BTC",
      day_utc: "2027-01-01",
      qty: 1,
    },
    {
      kind: "settlement",
      status: "RESOLVED",
      strategy: "prob_mispricing",
      ledger: "flat",
      venue: "kalshi",
      asset: "BTC",
      day_utc: "2027-01-01",
      qty: 1,
      fill_price_micro: 420_000,
      fill_cost_micro: 420_000,
      fee_micro: 20_000,
      net_pnl_micro: 560_000,
      won: true,
      model_prob: 0.65,
      ev_micro: 210_000,
      tp5_hit: true,
      tp10_hit: false,
    },
    {
      kind: "fill",
      strategy: "prob_mispricing",
      ledger: "flat",
      venue: "poly",
      asset: "ETH",
      day_utc: "2027-01-01",
      qty: 1,
    },
    {
      kind: "settlement",
      status: "RESOLVED",
      strategy: "prob_mispricing",
      ledger: "flat",
      venue: "poly",
      asset: "ETH",
      day_utc: "2027-01-01",
      qty: 1,
      fill_price_micro: 450_000,
      fill_cost_micro: 450_000,
      fee_micro: 20_000,
      net_pnl_micro: -470_000,
      won: false,
      model_prob: 0.62,
      ev_micro: 150_000,
      tp5_hit: false,
      tp10_hit: false,
    },
  ];
  const res = scoreRecords(sample);
  const b = res.summary.prob_mispricing.flat;
  assert.strictEqual(b.fills, 2);
  assert.strictEqual(b.resolved, 2);
  assert.strictEqual(b.wins, 1);
  assert.strictEqual(b.netMicro, 90_000);
  assert.ok(res.brier > 0.24 && res.brier < 0.26);
  assert.ok(res.ece > 0.13 && res.ece < 0.14);
  console.log("score-directional-shadow.cjs self-test PASSED");
}

if (process.argv.includes("--test")) {
  runSelfTest();
  process.exit(0);
}

const filePath = process.argv[2] || path.join(process.cwd(), "directional-shadow.jsonl");
if (!fs.existsSync(filePath)) {
  console.log(`No log file yet at ${filePath}. Run the simulator to collect trades.`);
  process.exit(0);
}

const lines = fs.readFileSync(filePath, "utf8").split(/\r?\n/).filter(Boolean);
const records = [];
for (const line of lines) {
  try {
    records.push(JSON.parse(line));
  } catch {
    // ignore partial trailing line
  }
}
printReport(scoreRecords(records));
