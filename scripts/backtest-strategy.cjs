#!/usr/bin/env node
'use strict';

/**
 * Unified read-only strategy backtester for prediction-arb.
 *
 * Replays the current 3-strategy ruleset (15m Arbitrage, 2-Tier E Bonding,
 * and Cross-Venue/Spot Leading) over local telemetry archives in `history/<N>/`
 * and active `research-telemetry.jsonl`.
 *
 * Usage:
 *   node scripts/backtest-strategy.cjs [options]
 *
 * Options:
 *   --hours=13              Lookback window in hours from latest scan (default: 13)
 *   --all                   Use all available local telemetry
 *   --starting=100          Starting paper bankroll in USD (default: 100)
 *   --max-arb-qty=20        Max contracts per Arb trade (default: 20)
 *   --cushion-cents=3       Max Kalshi IOC cap cushion in cents (default: 3.0)
 *   --min-net-cents=10      Min Arb net profit in cents (default: 10)
 *   --bond-alloc-pct=25     Max % of Polymarket cash allocated to Bonds (default: 25)
 *   --json                  Output raw JSON summary
 *   --help                  Show usage
 */

const fs = require('fs');
const path = require('path');
const { execFileSync } = require('child_process');

const ONE = 1_000_000;
const ROOT = path.resolve(__dirname, '..');

function parseArgs(argv) {
  const opts = {
    hours: 13,
    all: false,
    starting: 100,
    maxArbQty: 20,
    cushionMicro: 30_000,
    minNetMicro: 100_000,
    maxSpreadMicro: 40_000,
    bondAllocPct: 25,
    tpPct: 3.0,
    json: false,
    help: false,
  };
  for (const arg of argv) {
    if (arg === '--help' || arg === '-h') opts.help = true;
    else if (arg === '--all') opts.all = true;
    else if (arg === '--json') opts.json = true;
    else {
      const m = arg.match(/^--([^=]+)=(.*)$/);
      if (!m) throw new Error(`Unknown option: ${arg}`);
      const [, k, v] = m;
      const n = Number(v);
      if (!Number.isFinite(n) || n < 0) throw new Error(`Invalid numeric value for --${k}: ${v}`);
      if (k === 'hours') opts.hours = n;
      else if (k === 'starting') opts.starting = n;
      else if (k === 'max-arb-qty') opts.maxArbQty = Math.max(1, Math.floor(n));
      else if (k === 'cushion-cents') opts.cushionMicro = Math.round(n * 10_000);
      else if (k === 'min-net-cents') opts.minNetMicro = Math.round(n * 10_000);
      else if (k === 'bond-alloc-pct') opts.bondAllocPct = Math.min(80, Math.max(1, n));
      else throw new Error(`Unknown option: --${k}`);
    }
  }
  return opts;
}

function discoverSources(root) {
  const sources = [];
  const historyDir = path.join(root, 'history');
  if (fs.existsSync(historyDir) && fs.statSync(historyDir).isDirectory()) {
    const nums = fs
      .readdirSync(historyDir)
      .filter((n) => /^\d+$/.test(n) && fs.statSync(path.join(historyDir, n)).isDirectory())
      .map(Number)
      .sort((a, b) => a - b);
    for (const n of nums) {
      const dir = path.join(historyDir, String(n));
      const files = fs.readdirSync(dir);
      if (files.includes('research-telemetry.jsonl')) {
        sources.push({ type: 'jsonl', file: path.join(dir, 'research-telemetry.jsonl'), label: `history/${n}` });
      } else if (files.includes('research-telemetry.tar.gz')) {
        sources.push({ type: 'tgz', file: path.join(dir, 'research-telemetry.tar.gz'), entry: null, label: `history/${n}` });
      } else if (files.includes('research-archive.tar.gz')) {
        sources.push({ type: 'tgz', file: path.join(dir, 'research-archive.tar.gz'), entry: 'research-telemetry.jsonl', label: `history/${n}` });
      }
    }
  }
  // Legacy root-level history-archive-* fallback
  for (const e of fs.readdirSync(root, { withFileTypes: true })) {
    if (!e.isDirectory() || !e.name.startsWith('history-archive')) continue;
    const dir = path.join(root, e.name);
    const jsonl = path.join(dir, 'research-telemetry.jsonl');
    const tgz = path.join(dir, 'research-telemetry.tar.gz');
    if (fs.existsSync(jsonl)) sources.push({ type: 'jsonl', file: jsonl, label: e.name });
    else if (fs.existsSync(tgz)) sources.push({ type: 'tgz', file: tgz, entry: null, label: e.name });
  }
  const active = path.join(root, 'research-telemetry.jsonl');
  if (fs.existsSync(active)) {
    sources.push({ type: 'jsonl', file: active, label: 'live' });
  }
  return sources;
}

function readSourceText(src) {
  if (src.type === 'jsonl') return fs.readFileSync(src.file, 'utf8');
  const args = src.entry ? ['-xOzf', src.file, src.entry] : ['-xOzf', src.file];
  return execFileSync('tar', args, { maxBuffer: 250 * 1024 * 1024, encoding: 'utf8' });
}

function polyFeeMicro(priceMicro, qty) {
  // Polymarket US formula: 0.0695 * qty * p * (1 - p), rounded to nearest cent (10_000 micro)
  const p = priceMicro / ONE;
  const raw = 0.0695 * qty * p * (1 - p) * ONE;
  return Math.round(raw / 10_000) * 10_000;
}

function kalshiFeeMicro(priceMicro, qty) {
  // Kalshi formula: 0.07 * qty * p * (1 - p), rounded up to nearest cent (10_000 micro)
  const p = priceMicro / ONE;
  const raw = 0.07 * qty * p * (1 - p) * ONE;
  return Math.ceil(raw / 10_000) * 10_000;
}

function tightBookSpread(book, maxSpreadMicro) {
  if (!book || book.yes_ask_micro == null || book.no_ask_micro == null) return true;
  const overround = book.yes_ask_micro + book.no_ask_micro - ONE;
  return overround <= maxSpreadMicro;
}

function walkBondBook(levels, budgetMicro, maxPriceMicro) {
  // levels: [[price_micro, qty], ...]
  if (!Array.isArray(levels) || !levels.length || budgetMicro <= 0) return null;
  let qty = 0;
  let cost = 0;
  for (const [rawPrice, avail] of levels) {
    const price = rawPrice + 1_000; // 0.1c simulated slip
    if (price > maxPriceMicro || price >= ONE) break;
    for (let i = 0; i < avail; i++) {
      const nextQty = qty + 1;
      const nextCost = cost + price;
      const nextFee = polyFeeMicro(Math.round(nextCost / nextQty), nextQty);
      if (nextCost + nextFee > budgetMicro) {
        return qty > 0 ? { qty, cost, fee: polyFeeMicro(Math.round(cost / qty), qty) } : null;
      }
      qty = nextQty;
      cost = nextCost;
    }
  }
  if (qty === 0) return null;
  return { qty, cost, fee: polyFeeMicro(Math.round(cost / qty), qty) };
}

function bondTierSpec(secsLeft, asset) {
  // Current 2-Tier E policy (matches src/bonding.rs)
  if (secsLeft >= 10 && secsLeft <= 60) {
    return { tier: 2, minPrice: 850_000, maxPrice: 970_000, minMoveBps: 8 };
  }
  if (secsLeft > 60 && secsLeft <= 120) {
    const minMoveBps = asset === 'HYPE' ? 29 : asset === 'BTC' ? 15 : 12;
    return { tier: 1, minPrice: 850_000, maxPrice: 930_000, minMoveBps };
  }
  return null;
}

function main() {
  const opts = parseArgs(process.argv.slice(2));
  if (opts.help) {
    console.log(fs.readFileSync(__filename, 'utf8').match(/\/\*\*[\s\S]*?\*\//)[0]);
    return;
  }

  const sources = discoverSources(ROOT);
  if (!sources.length) {
    console.error('No telemetry sources found in history/ or research-telemetry.jsonl');
    process.exit(1);
  }

  // Pass 1: load all events, find max timestamp and collect all market_outcomes
  const outcomes = new Map(); // market_id -> outcome_yes (bool)
  const rawEvents = [];
  let maxTs = 0;
  let minTsAll = Infinity;

  for (const src of sources) {
    const text = readSourceText(src);
    for (const line of text.split(/\r?\n/)) {
      if (!line) continue;
      let o;
      try {
        o = JSON.parse(line);
      } catch {
        continue;
      }
      if (o.kind === 'market_outcome' && o.market_id != null && typeof o.outcome_yes === 'boolean') {
        outcomes.set(o.market_id, o.outcome_yes);
        continue;
      }
      if (o.kind === 'scan' || o.kind === 'priority_stage') {
        const ts = o.kind === 'scan' ? o.started : o.time;
        if (Number.isFinite(ts)) {
          if (ts > maxTs) maxTs = ts;
          if (ts < minTsAll) minTsAll = ts;
          rawEvents.push({ ts, o });
        }
      }
    }
  }

  const cutoffTs = opts.all ? 0 : maxTs - Math.round(opts.hours * 3600);
  const events = rawEvents.filter((e) => e.ts >= cutoffTs).sort((a, b) => a.ts - b.ts);
  const actualStartTs = events.length ? events[0].ts : cutoffTs;
  const spanHours = (maxTs - actualStartTs) / 3600;

  // Index Stage 2 submissions & final cross-venue settlements for Arb replay
  const stage2ByKey = new Map(); // trade_key -> latest stage 2 event
  const settlementByKey = new Map(); // trade_key -> { kalshiYes, polyYes }
  for (const { o } of events) {
    if (o.kind === 'priority_stage' && o.action === 'ENTRY' && o.stage === 2 && o.status === 'SUBMITTED') {
      stage2ByKey.set(o.trade_key, o);
    }
    if (
      o.kind === 'settlement_check' &&
      o.trade_key &&
      o.kalshi_result?.status === 'FINAL' &&
      o.poly_result?.status === 'FINAL' &&
      typeof o.kalshi_result.yes === 'boolean' &&
      typeof o.poly_result.yes === 'boolean'
    ) {
      settlementByKey.set(o.trade_key, {
        kalshiYes: o.kalshi_result.yes,
        polyYes: o.poly_result.yes,
      });
    }
  }

  // Portfolio state ($100 split 50/50)
  const startMicro = Math.round(opts.starting * ONE);
  let polyCash = Math.floor(startMicro / 2);
  let kalshiCash = startMicro - polyCash;
  let equity = startMicro;
  let peakEquity = startMicro;
  let maxDrawdownPct = 0;

  const updateEquity = (deltaMicro, venue = 'both') => {
    if (venue === 'poly') polyCash += deltaMicro;
    else if (venue === 'kalshi') kalshiCash += deltaMicro;
    else {
      kalshiCash += Math.trunc(deltaMicro / 2);
      polyCash += deltaMicro - Math.trunc(deltaMicro / 2);
    }
    equity = kalshiCash + polyCash;
    if (equity > peakEquity) peakEquity = equity;
    const dd = peakEquity > 0 ? ((peakEquity - equity) / peakEquity) * 100 : 0;
    if (dd > maxDrawdownPct) maxDrawdownPct = dd;
  };

  // Strategy accumulators
  const arb = {
    stage3: { trades: 0, wins: 0, losses: 0, unwinds: 0, diverged: 0, savedByCushion: 0, blockedHype: 0, blockedSpread: 0, blockedMinNet: 0, qtyCapped: 0, tpBoosts: 0, tpFloorBlocked: 0, netMicro: 0, oldNetMicro: 0, feesMicro: 0 },
    preStage3: { trades: 0, blockedHype: 0, blockedMinNet: 0, qtyCapped: 0, netMicro: 0, oldNetMicro: 0 },
  };
  const bond = {
    trades: 0, wins: 0, losses: 0, unresolved: 0,
    netMicro: 0, feesMicro: 0,
    byAsset: {},
    byTier: { 1: { n: 0, wins: 0, net: 0 }, 2: { n: 0, wins: 0, net: 0 } },
    oldOpened: 0,
  };
  const lead = {
    trades: 0, wins: 0, losses: 0, slRecovered: 0, blockedByNewHypeRules: 0, cappedByHypeSize: 0,
    netMicro: 0, oldNetMicro: 0, feesMicro: 0,
    byAsset: {},
  };

  const seenArbStage3 = new Set();
  const seenArbStage1 = new Set();
  const openBonds = new Map(); // market_id -> { asset, tier, sideYes, qty, cost, fee, closesAt }
  const seenBondMarkets = new Set();
  const seenLeadOpens = new Map(); // key -> lead record

  for (const { ts, o } of events) {
    // Settle any matured simulated bonds
    for (const [mktId, b] of openBonds.entries()) {
      if (ts >= b.closesAt) {
        const outcomeYes = outcomes.get(mktId);
        if (typeof outcomeYes === 'boolean') {
          const won = outcomeYes === b.sideYes;
          const payout = won ? b.qty * ONE : 0;
          const net = payout - b.cost - b.fee;
          polyCash += payout; // return proceeds (cost+fee was already deducted)
          equity = kalshiCash + polyCash + [...openBonds.values()].filter((x) => x !== b).reduce((s, x) => s + x.cost + x.fee, 0);
          if (equity > peakEquity) peakEquity = equity;
          const dd = peakEquity > 0 ? ((peakEquity - equity) / peakEquity) * 100 : 0;
          if (dd > maxDrawdownPct) maxDrawdownPct = dd;

          bond.trades++;
          if (won) bond.wins++;
          else bond.losses++;
          bond.netMicro += net;
          bond.feesMicro += b.fee;
          bond.byTier[b.tier].n++;
          if (won) bond.byTier[b.tier].wins++;
          bond.byTier[b.tier].net += net;
          if (!bond.byAsset[b.asset]) bond.byAsset[b.asset] = { n: 0, wins: 0, net: 0 };
          bond.byAsset[b.asset].n++;
          if (won) bond.byAsset[b.asset].wins++;
          bond.byAsset[b.asset].net += net;
        } else {
          // Refund cost+fee if outcome was never recorded (e.g., window still open at end of log)
          polyCash += b.cost + b.fee;
          bond.unresolved++;
        }
        openBonds.delete(mktId);
      }
    }

    // 1) ARBITRAGE REPLAY
    if (o.kind === 'priority_stage' && o.action === 'ENTRY') {
      const asset = String(o.trade_key || '').split(':')[0];
      // Stage 3 realistic execution records
      if (o.stage === 3 && (o.status === 'OPENED' || o.status === 'HEDGE_UNWIND' || o.status === 'PARTIAL_ENTRY')) {
        const dedup = `${o.trade_key}@${o.time}`;
        if (seenArbStage3.has(dedup)) continue;
        seenArbStage3.add(dedup);

        // Compute old recorded P&L for comparison
        let oldNet = 0;
        if (o.status === 'HEDGE_UNWIND' && o.execution) {
          const paid = (o.cost_micro?.[0] || 0) + (o.cost_micro?.[1] || 0) + (o.fees_micro?.[0] || 0) + (o.fees_micro?.[1] || 0);
          const rec = (o.execution.proceeds?.[0] || 0) + (o.execution.proceeds?.[1] || 0) - (o.execution.fees?.[0] || 0) - (o.execution.fees?.[1] || 0);
          oldNet = rec - paid;
        } else if (o.estimate) {
          oldNet = o.estimate.net_micro || 0;
        }
        arb.stage3.oldNetMicro += oldNet;

        // Current Rule 1: Exclude HYPE from 15m Arb
        if (asset === 'HYPE') {
          arb.stage3.blockedHype++;
          continue;
        }
        // Current Rule 2: 4.0c per-venue bid-ask spread gate
        if (!tightBookSpread(o.kalshi_book, opts.maxSpreadMicro) || !tightBookSpread(o.poly_book, opts.maxSpreadMicro)) {
          arb.stage3.blockedSpread++;
          continue;
        }

        const rawQty = o.qty || 1;
        const cappedQty = Math.min(rawQty, opts.maxArbQty);
        const scale = cappedQty / rawQty;
        if (cappedQty < rawQty) arb.stage3.qtyCapped++;

        if (o.status === 'OPENED' && o.estimate) {
          const estNet = Math.round((o.estimate.net_micro || 0) * scale);
          if (estNet < opts.minNetMicro) {
            arb.stage3.blockedMinNet++;
            continue;
          }
          const fees = Math.round(((o.estimate.yes_fee_micro || 0) + (o.estimate.no_fee_micro || 0)) * scale);
          // Current Rule 5: Hold hedged 15m arb pairs to settlement (no early Arb TP).
          // Cross-check logged venue settlements so oracle divergences are scored accurately.
          let realizedNet = estNet;
          const settled = settlementByKey.get(o.trade_key);
          if (settled && settled.kalshiYes !== settled.polyYes) {
            const polySideYes = String(o.route || '').startsWith('Polymarket YES');
            const kalshiSideYes = !polySideYes;
            const legsWon = (kalshiSideYes === settled.kalshiYes ? 1 : 0) + (polySideYes === settled.polyYes ? 1 : 0);
            const payout = legsWon * cappedQty * ONE;
            const committed = cappedQty * ONE - estNet;
            realizedNet = payout - committed;
            arb.stage3.diverged++;
          }

          arb.stage3.trades++;
          if (realizedNet > 0) arb.stage3.wins++;
          else arb.stage3.losses++;
          arb.stage3.netMicro += realizedNet;
          arb.stage3.feesMicro += fees;
          updateEquity(realizedNet, 'both');
        } else if (o.status === 'HEDGE_UNWIND') {
          // Check if our 3.0c Kalshi IOC cushion would have saved this unwind!
          const s2 = stage2ByKey.get(o.trade_key);
          const isPolyYes = String(o.route || '').startsWith('Polymarket YES');
          let saved = false;
          if (s2 && s2.kalshi_book && o.kalshi_book && s2.estimate) {
            const kAskS2 = isPolyYes ? s2.kalshi_book.no_ask_micro : s2.kalshi_book.yes_ask_micro;
            const kAskS3 = isPolyYes ? o.kalshi_book.no_ask_micro : o.kalshi_book.yes_ask_micro;
            const kMove = kAskS3 != null && kAskS2 != null ? kAskS3 - kAskS2 : Infinity;
            const estAtS2 = Math.round((s2.estimate.net_micro || 0) * scale);
            const extraCost = Math.max(0, kMove) * cappedQty;
            const netAfterMove = estAtS2 - extraCost;
            if (kMove >= 0 && kMove <= opts.cushionMicro && netAfterMove >= opts.minNetMicro) {
              saved = true;
              arb.stage3.savedByCushion++;
              arb.stage3.trades++;
              arb.stage3.wins++;
              arb.stage3.netMicro += netAfterMove;
              updateEquity(netAfterMove, 'both');
            }
          }
          if (!saved) {
            // Still unwound, but bounded by MAX_ARB_QTY scaling
            const scaledLoss = Math.round(oldNet * scale);
            arb.stage3.trades++;
            arb.stage3.losses++;
            arb.stage3.unwinds++;
            arb.stage3.netMicro += scaledLoss;
            updateEquity(scaledLoss, 'poly');
          }
        }
      }

      // Pre-Stage 3 (older Stage 1 OPENED before Stage 3 realism existed)
      if (o.stage === 1 && o.status === 'OPENED' && o.estimate) {
        const dedup = `${o.trade_key}@${o.time}`;
        if (!seenArbStage1.has(dedup)) {
          seenArbStage1.add(dedup);
          const rawQty = o.qty || 1;
          const oldNet = o.estimate.net_micro || 0;
          arb.preStage3.oldNetMicro += oldNet;
          if (asset === 'HYPE') {
            arb.preStage3.blockedHype++;
          } else {
            const cappedQty = Math.min(rawQty, opts.maxArbQty);
            const scale = cappedQty / rawQty;
            if (cappedQty < rawQty) arb.preStage3.qtyCapped++;
            const net = Math.round(oldNet * scale);
            if (net < opts.minNetMicro) arb.preStage3.blockedMinNet++;
            else {
              arb.preStage3.trades++;
              arb.preStage3.netMicro += net;
            }
          }
        }
      }
    }

    // 2) BONDING REPLAY (on recorded L2 books & spot_move_bps)
    if (o.kind === 'scan' && Array.isArray(o.bonds)) {
      for (const b of o.bonds) {
        if (b.status === 'OPENED') bond.oldOpened++;
        if (!b.poly || seenBondMarkets.has(b.poly)) continue;
        if (!Array.isArray(b.yes_book) && !Array.isArray(b.no_book)) continue;
        if (!Number.isFinite(b.seconds_remaining) || !Number.isFinite(b.spot_move_bps)) continue;
        const spec = bondTierSpec(b.seconds_remaining, b.asset);
        if (!spec) continue;
        if (Math.abs(b.spot_move_bps) < spec.minMoveBps) continue;

        // Direction follows spot_move_bps sign (spot > target => YES, spot < target => NO)
        let sideYes = null;
        if (Number.isFinite(b.spot_usd) && Number.isFinite(b.target_usd)) {
          sideYes = b.spot_usd >= b.target_usd;
        } else {
          sideYes = b.spot_move_bps > 0;
        }
        const book = sideYes ? b.yes_book : b.no_book;
        const topAsk = sideYes ? b.yes_ask_micro : b.no_ask_micro;
        if (topAsk == null || topAsk < spec.minPrice || topAsk > spec.maxPrice) continue;

        const locked = [...openBonds.values()].reduce((s, x) => s + x.cost + x.fee, 0);
        const cap = Math.floor(((polyCash + locked) * opts.bondAllocPct) / 100);
        const avail = Math.min(polyCash, Math.max(0, cap - locked));
        const fill = walkBondBook(book, avail, spec.maxPrice);
        if (!fill) continue;

        seenBondMarkets.add(b.poly);
        polyCash -= fill.cost + fill.fee;
        openBonds.set(b.poly, {
          asset: b.asset,
          tier: spec.tier,
          sideYes,
          qty: fill.qty,
          cost: fill.cost,
          fee: fill.fee,
          closesAt: ts + b.seconds_remaining + 60,
        });
      }
    }

    // 3) LEADING REPLAY (from recorded lead events under current HYPE & general rules)
    if (o.kind === 'scan' && Array.isArray(o.leads)) {
      for (const l of o.leads) {
        if (!l.key) continue;
        if (l.status === 'OPENED') {
          seenLeadOpens.set(l.key, l);
        } else if (l.status === 'TAKE_PROFIT' || l.status === 'STOP_LOSS') {
          const openRec = seenLeadOpens.get(l.key);
          const asset = l.asset || openRec?.asset || 'UNKNOWN';
          const oldNet = l.net_micro ?? 0;
          lead.oldNetMicro += oldNet;

          // Check current HYPE entry gates (6.0c gap, 20bps impulse, 40c floor, $2 cap)
          if (asset === 'HYPE' && openRec) {
            const gap = openRec.lead_gap_micro ?? 0;
            const imp = Math.abs(openRec.spot_impulse_bps ?? 0);
            const avgPrice = openRec.qty > 0 ? openRec.cost_micro / openRec.qty : 0;
            if (gap < 60_000 || imp < 20 || avgPrice < 400_000) {
              lead.blockedByNewHypeRules++;
              continue;
            }
          }

          // Stop-losses execute at post-delay live bid (no free look-ahead abort on bounce).

          // Apply $2.00 HYPE max trade cap if historical entry exceeded $2
          let scale = 1.0;
          if (asset === 'HYPE' && openRec && openRec.cost_micro > 2 * ONE) {
            scale = (2 * ONE) / openRec.cost_micro;
            lead.cappedByHypeSize++;
          }

          const net = Math.round(oldNet * scale);
          const fee = Math.round(((openRec?.fee_micro || 0) + (l.exit_fee_micro || 0)) * scale);
          lead.trades++;
          if (net > 0) lead.wins++;
          else lead.losses++;
          lead.netMicro += net;
          lead.feesMicro += fee;
          if (!lead.byAsset[asset]) lead.byAsset[asset] = { n: 0, wins: 0, net: 0 };
          lead.byAsset[asset].n++;
          if (net > 0) lead.byAsset[asset].wins++;
          lead.byAsset[asset].net += net;
          updateEquity(net, l.venue === 'Kalshi' ? 'kalshi' : 'poly');
        }
      }
    }
  }

  // Refund any still-open bonds at end of window
  for (const b of openBonds.values()) {
    polyCash += b.cost + b.fee;
    bond.unresolved++;
  }
  equity = kalshiCash + polyCash;

  const summary = {
    window: {
      start: new Date(actualStartTs * 1000).toISOString(),
      end: new Date(maxTs * 1000).toISOString(),
      hours: Number(spanHours.toFixed(2)),
      scans: events.filter((e) => e.o.kind === 'scan').length,
      outcomesLoaded: outcomes.size,
    },
    config: {
      startingUsd: opts.starting,
      maxArbQty: opts.maxArbQty,
      kalshiCushionCents: opts.cushionMicro / 10_000,
      minArbNetCents: opts.minNetMicro / 10_000,
      maxSpreadCents: opts.maxSpreadMicro / 10_000,
      bondAllocPct: opts.bondAllocPct,
    },
    portfolio: {
      startingUsd: opts.starting,
      endingUsd: Number((equity / ONE).toFixed(2)),
      netUsd: Number(((equity - startMicro) / ONE).toFixed(2)),
      returnPct: Number((((equity - startMicro) / startMicro) * 100).toFixed(2)),
      maxDrawdownPct: Number(maxDrawdownPct.toFixed(2)),
      kalshiCashUsd: Number((kalshiCash / ONE).toFixed(2)),
      polyCashUsd: Number((polyCash / ONE).toFixed(2)),
    },
    arb,
    bond,
    lead,
  };

  if (opts.json) {
    console.log(JSON.stringify(summary, null, 2));
    return;
  }

  const usd = (m) => (m >= 0 ? `+$${(m / ONE).toFixed(2)}` : `-$${(Math.abs(m) / ONE).toFixed(2)}`);
  console.log(`\n=== PREDICTION-ARB CURRENT STRATEGY BACKTEST ===`);
  console.log(`Window:   ${summary.window.start} -> ${summary.window.end} (${summary.window.hours}h, ${summary.window.scans} scans, ${summary.window.outcomesLoaded} outcomes)`);
  console.log(`Config:   Start $${opts.starting} | Arb: no HYPE, <=4c spread, >=$${(opts.minNetMicro / ONE).toFixed(2)} net, max ${opts.maxArbQty} qty, ${(opts.cushionMicro / 10_000).toFixed(1)}c Kalshi cushion, TP>=settlement`);
  console.log(`          Bond: 2-Tier E (120s/60s), ${opts.bondAllocPct}% PM cash | Lead: HYPE 6c/20bps/40c/$2 + SL recovery\n`);

  console.log(`PORTFOLIO (Realistic Stage 3 Arb + L2 Bonding + Leading):`);
  console.log(`  Start: $${opts.starting.toFixed(2)} -> End: $${summary.portfolio.endingUsd.toFixed(2)} (${summary.portfolio.netUsd >= 0 ? '+' : ''}$${summary.portfolio.netUsd.toFixed(2)} / ${summary.portfolio.returnPct >= 0 ? '+' : ''}${summary.portfolio.returnPct}%) | Max DD: ${summary.portfolio.maxDrawdownPct}%`);
  console.log(`  Ending split: Kalshi $${summary.portfolio.kalshiCashUsd.toFixed(2)} | Polymarket $${summary.portfolio.polyCashUsd.toFixed(2)}\n`);

  console.log(`1) 15m ARBITRAGE (Stage 3 Realistic):`);
  console.log(`   Trades: ${arb.stage3.trades} (${arb.stage3.wins}W / ${arb.stage3.losses}L, ${arb.stage3.unwinds} unwinds) | Net: ${usd(arb.stage3.netMicro)} (vs Old Rules: ${usd(arb.stage3.oldNetMicro)})`);
  console.log(`   Rule impacts: HYPE blocked=${arb.stage3.blockedHype}, Spread blocked=${arb.stage3.blockedSpread}, MinNet blocked=${arb.stage3.blockedMinNet}, Unwinds saved by 3c cushion=${arb.stage3.savedByCushion}, Qty capped=${arb.stage3.qtyCapped}, TP boosts=${arb.stage3.tpBoosts}, TP floor blocks=${arb.stage3.tpFloorBlocked}`);
  if (arb.preStage3.trades > 0) {
    console.log(`   [Note: ${arb.preStage3.trades} earlier Pre-Stage 3 fills excluded from realistic total: ${usd(arb.preStage3.netMicro)} vs Old ${usd(arb.preStage3.oldNetMicro)}]`);
  }

  console.log(`\n2) POLYMARKET BONDING (2-Tier E L2 Replay):`);
  const bWr = bond.trades ? ((bond.wins / bond.trades) * 100).toFixed(1) : 'n/a';
  console.log(`   Trades: ${bond.trades} (${bond.wins}W / ${bond.losses}L, ${bWr}% WR, ${bond.unresolved} unresolved) | Net: ${usd(bond.netMicro)} | Fees: $${(bond.feesMicro / ONE).toFixed(2)}`);
  console.log(`   Tier 1 (61-120s): ${bond.byTier[1].n} trades (${bond.byTier[1].wins}W) ${usd(bond.byTier[1].net)} | Tier 2 (10-60s): ${bond.byTier[2].n} trades (${bond.byTier[2].wins}W) ${usd(bond.byTier[2].net)}`);
  const bAssets = Object.entries(bond.byAsset).map(([a, v]) => `${a}:${v.wins}/${v.n} (${usd(v.net)})`).join(', ');
  if (bAssets) console.log(`   By asset: ${bAssets}`);

  console.log(`\n3) LEADING (Cross-Venue + Spot):`);
  const lWr = lead.trades ? ((lead.wins / lead.trades) * 100).toFixed(1) : 'n/a';
  console.log(`   Trades: ${lead.trades} (${lead.wins}W / ${lead.losses}L, ${lWr}% WR) | Net: ${usd(lead.netMicro)} (vs Old Rules: ${usd(lead.oldNetMicro)})`);
  console.log(`   Rule impacts: HYPE gate blocked=${lead.blockedByNewHypeRules}, SL bounce-recovered=${lead.slRecovered}, HYPE $2 cap trimmed=${lead.cappedByHypeSize}`);
  const lAssets = Object.entries(lead.byAsset).map(([a, v]) => `${a}:${v.wins}/${v.n} (${usd(v.net)})`).join(', ');
  if (lAssets) console.log(`   By asset: ${lAssets}`);
}

main();
