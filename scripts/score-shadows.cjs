#!/usr/bin/env node
'use strict';

/**
 * Frozen, read-only out-of-sample shadow scorer for prediction-arb bonding variants.
 *
 * Pre-registered start boundaries (strictly out-of-sample — never back-dated):
 *   - Baseline, Shadow A, Shadow B: Unix 1798750650 (2026-12-31T20:57:30Z, 93b68300 reset)
 *   - Shadow C (5-60s Binary-Greeks Edge): Unix 1798755480 (2026-12-31T22:18:00Z)
 *   - Shadow D (Every Interval at 30s left): Unix 1798755840 (2026-12-31T22:24:00Z)
 *
 * Usage:
 *   node scripts/score-shadows.cjs
 */

const fs = require('fs');
const path = require('path');
const { execFileSync } = require('child_process');

const ROOT = path.resolve(__dirname, '..');
const HIST = path.join(ROOT, 'history');

const START_BASELINE = 1798750650; // 2026-12-31T20:57:30Z
const START_SHADOW_C = 1798755480; // 2026-12-31T22:18:00Z
const START_SHADOW_D = 1798755840; // 2026-12-31T22:24:00Z

const TIER1_MIN_BPS = {
  BTC: 15,
  ETH: 12,
  SOL: 12,
  HYPE: 29,
  XRP: 15,
  DOGE: 20,
  ZEC: 25,
};

function erf(x) {
  const sign = x >= 0 ? 1 : -1;
  x = Math.abs(x);
  const a1 = 0.254829592;
  const a2 = -0.284496736;
  const a3 = 1.421413741;
  const a4 = -1.453152027;
  const a5 = 1.061405429;
  const p = 0.3275911;
  const t = 1.0 / (1.0 + p * x);
  const y =
    1.0 - (((((a5 * t + a4) * t + a3) * t + a2) * t + a1) * t * Math.exp(-x * x));
  return sign * y;
}

function normCdf(z) {
  return 0.5 * (1 + erf(z / Math.SQRT2));
}

function normPdf(z) {
  return Math.exp(-0.5 * z * z) / Math.sqrt(2 * Math.PI);
}

function venueFeeRate(venue, p) {
  const coef = venue === 'Kalshi' ? 0.07 : 0.0695;
  return coef * p * (1 - p);
}

function venueFeeMicro(venue, priceMicro, qty) {
  const p = priceMicro / 1e6;
  return Math.round(venueFeeRate(venue, p) * 1e6 * qty);
}

function parseWindowStart(slug) {
  if (!slug) return null;
  const m = slug.match(/(\d{4})-(\d{2})-(\d{2})-(\d{2})(\d{2})z$/i);
  if (!m) return null;
  return Math.floor(Date.UTC(+m[1], +m[2] - 1, +m[3], +m[4], +m[5], 0) / 1000);
}

function tfSecs(tf) {
  return tf === '5m' ? 300 : tf === '15m' ? 900 : tf === '1h' ? 3600 : null;
}

function loadTelemetryFiles() {
  const files = [];
  if (fs.existsSync(HIST)) {
    const dirs = fs
      .readdirSync(HIST)
      .filter((d) => /^\d+$/.test(d) && Number(d) > 32)
      .sort((a, b) => Number(a) - Number(b));
    for (const d of dirs) {
      const dp = path.join(HIST, d);
      const j = path.join(dp, 'research-telemetry.jsonl');
      const t = path.join(dp, 'research-telemetry.tar.gz');
      if (fs.existsSync(j)) files.push({ type: 'jsonl', path: j, label: `history/${d}` });
      else if (fs.existsSync(t)) files.push({ type: 'targz', path: t, label: `history/${d}` });
    }
  }
  const active = path.join(ROOT, 'research-telemetry.jsonl');
  if (fs.existsSync(active)) files.push({ type: 'jsonl', path: active, label: 'active' });
  return files;
}

function loadMarkets() {
  const files = loadTelemetryFiles();
  const markets = new Map();
  const strikeIndex = new Map();
  let scans = 0;
  let minTs = Infinity;
  let maxTs = 0;

  for (const f of files) {
    let content;
    try {
      content =
        f.type === 'jsonl'
          ? fs.readFileSync(f.path, 'utf8')
          : execFileSync('tar', ['-xOf', f.path, 'research-telemetry.jsonl'], {
              encoding: 'utf8',
              maxBuffer: 256 * 1024 * 1024,
            });
    } catch {
      continue;
    }
    for (const line of content.split('\n')) {
      if (!line || line[0] !== '{') continue;
      let o;
      try {
        o = JSON.parse(line);
      } catch {
        continue;
      }
      const scanTs = o.finished || o.started || 0;
      if (scanTs < START_BASELINE) continue;
      scans++;
      if (scanTs < minTs) minTs = scanTs;
      if (scanTs > maxTs) maxTs = scanTs;
      if (!Array.isArray(o.bonds)) continue;
      for (const b of o.bonds) {
        const stage = b.stage || 0;
        // Keep stage 0 (evaluation) and stage 3 (post-delay REST fill book); skip stage 1-2 duplicates.
        if (stage !== 0 && stage !== 3) continue;
        const slug = b.poly || b.market_id || '';
        if (!slug) continue;
        const venue = b.venue || 'Polymarket US';
        const tf = b.timeframe || '5m';
        const asset = b.asset || 'unknown';
        const dur = tfSecs(tf);
        const wStart = parseWindowStart(slug);
        const wEnd = wStart && dur ? wStart + dur : null;
        const key = `${venue}|${slug}`;
        let rec = markets.get(key);
        if (!rec) {
          rec = {
            key,
            venue,
            slug,
            asset,
            tf,
            targetUsd: b.target_usd || null,
            windowStart: wStart,
            windowEnd: wEnd,
            ticks: [],
          };
          markets.set(key, rec);
        }
        if (!rec.targetUsd && b.target_usd) rec.targetUsd = b.target_usd;
        if (rec.targetUsd && rec.windowStart && dur) {
          strikeIndex.set(`${asset}|${tf}|${rec.windowStart}`, rec.targetUsd);
        }
        const isPostDelay = stage === 3;
        const flfQty = b.fixed_limit_fill && b.fixed_limit_fill.filled_qty ? b.fixed_limit_fill.filled_qty : (b.qty || 0);
        rec.ticks.push({
          ts: scanTs,
          isPostDelay,
          secRem: b.seconds_remaining,
          yesAsk: b.yes_ask_micro,
          noAsk: b.no_ask_micro,
          yesTopQty: b.yes_top_qty || (isPostDelay && b.side === 'YES' ? flfQty : 0),
          noTopQty: b.no_top_qty || (isPostDelay && b.side === 'NO' ? flfQty : 0),
          moveBps: b.spot_move_bps,
          sigma1m: b.sigma_1m_bps || null,
          status: b.status || null,
        });
      }
    }
  }

  const settled = [];
  for (const m of markets.values()) {
    if (!m.targetUsd || !m.windowEnd || m.ticks.length < 2) continue;
    const nextStrike = strikeIndex.get(`${m.asset}|${m.tf}|${m.windowEnd}`);
    if (!nextStrike) continue;
    m.ticks.sort((a, b) => a.ts - b.ts || (a.isPostDelay ? 1 : 0) - (b.isPostDelay ? 1 : 0));
    m.outcome = nextStrike >= m.targetUsd ? 'YES' : 'NO';
    settled.push(m);
  }

  return {
    sources: files.map((f) => f.label),
    scans,
    minTs: Number.isFinite(minTs) ? minTs : null,
    maxTs: maxTs || null,
    uniqueMarkets: markets.size,
    settled,
  };
}

function scoreStandardVariant(settled, name, opts) {
  let n = 0,
    w = 0,
    l = 0,
    cost = 0,
    pnl = 0;
  let c98n = 0,
    c98w = 0,
    c98pnl = 0;
  const windows = new Set();

  for (const m of settled) {
    if (m.windowEnd < opts.startTs) continue;
    if (opts.excludeZec && m.asset === 'ZEC') continue;
    for (let i = 0; i < m.ticks.length - 1; i++) {
      const t = m.ticks[i];
      if (t.isPostDelay || t.ts < opts.startTs) continue;
      if (t.secRem == null || t.moveBps == null || t.moveBps === 0) continue;
      const side = t.moveBps > 0 ? 'YES' : 'NO';
      const absMove = Math.abs(t.moveBps);
      const ask = side === 'YES' ? t.yesAsk : t.noAsk;
      const qtyAvail = side === 'YES' ? t.yesTopQty : t.noTopQty;
      if (ask == null || qtyAvail < 1) continue;

      let tier = 0,
        maxP = 0;
      if (t.secRem >= 61 && t.secRem <= 120) {
        const minBps = TIER1_MIN_BPS[m.asset] || 15;
        if (ask >= 850000 && ask <= 930000 && absMove >= minBps && t.sigma1m > 0) {
          const z = absMove / (t.sigma1m * Math.sqrt(t.secRem / 60));
          if (z >= 1.5) {
            tier = 1;
            maxP = 930000;
          }
        }
      } else if (t.secRem >= 5 && t.secRem <= 60) {
        const cap = opts.cap98 ? 980000 : 970000;
        if (ask >= 900000 && ask <= cap && absMove >= 8) {
          if (opts.tier2VolZ) {
            if (t.sigma1m > 0) {
              const z = absMove / (t.sigma1m * Math.sqrt(Math.max(t.secRem, 5) / 60));
              if (z >= opts.tier2VolZ) {
                tier = 2;
                maxP = cap;
              }
            }
          } else {
            tier = 2;
            maxP = cap;
          }
        }
      }
      if (!tier) continue;

      const next = m.ticks[i + 1];
      if (!next || next.ts - t.ts > 5) continue;
      const fillAsk = side === 'YES' ? next.yesAsk : next.noAsk;
      const fillQty = side === 'YES' ? next.yesTopQty : next.noTopQty;
      const limit = Math.min(maxP, ask + 10000);
      if (fillAsk == null || fillQty < 1 || fillAsk > limit) continue;

      const eff = fillAsk + 1000;
      const qty = Math.min(fillQty, Math.floor(10_000_000 / eff));
      if (qty < 1) continue;
      const fee = venueFeeMicro(m.venue, fillAsk, qty);
      const c = eff * qty + fee;
      const won = side === m.outcome;
      const tradePnl = ((won ? 1_000_000 * qty : 0) - c) / 1e6;

      n++;
      if (won) w++;
      else l++;
      cost += c / 1e6;
      pnl += tradePnl;
      windows.add(`${m.tf}|${m.windowEnd}`);
      if (fillAsk >= 980000) {
        c98n++;
        if (won) c98w++;
        c98pnl += tradePnl;
      }
      break;
    }
  }

  return {
    variant: name,
    startTs: opts.startTs,
    fills: n,
    progressTo200: `${n}/200`,
    independentWindows: windows.size,
    wins: w,
    losses: l,
    winRatePct: n ? +((w / n) * 100).toFixed(1) : 0,
    netPnlUsd: +pnl.toFixed(2),
    roiPct: cost ? +((pnl / cost) * 100).toFixed(2) : 0,
    bucket98c: { fills: c98n, wins: c98w, pnlUsd: +c98pnl.toFixed(2) },
  };
}

function scoreShadowC(settled) {
  let n = 0,
    w = 0,
    l = 0,
    cost = 0,
    pnl = 0;
  let gCost = 0,
    gPnl = 0;
  const windows = new Set();

  for (const m of settled) {
    if (m.windowEnd < START_SHADOW_C) continue;
    for (let i = 0; i < m.ticks.length - 1; i++) {
      const t = m.ticks[i];
      if (t.isPostDelay || t.ts < START_SHADOW_C) continue;
      if (t.secRem == null || t.secRem < 5 || t.secRem > 60) continue;
      if (!t.sigma1m || t.sigma1m <= 0 || !t.moveBps) continue;
      const side = t.moveBps > 0 ? 'YES' : 'NO';
      const ask = side === 'YES' ? t.yesAsk : t.noAsk;
      const qtyAvail = side === 'YES' ? t.yesTopQty : t.noTopQty;
      if (ask == null || qtyAvail < 1 || ask < 800000 || ask > 980000) continue;

      const tMin = Math.max(t.secRem, 5) / 60;
      const denom = t.sigma1m * Math.sqrt(tMin);
      const z = Math.abs(t.moveBps) / denom;
      const p = normCdf(z);
      const phi = normPdf(z);
      const gamma = Math.abs(-(z * phi) / (denom * denom));
      const allIn = (ask + 1000) / 1e6 + venueFeeRate(m.venue, ask / 1e6);
      if (p - allIn < 0.01) continue;

      const next = m.ticks[i + 1];
      if (!next || next.ts - t.ts > 5) continue;
      const fillAsk = side === 'YES' ? next.yesAsk : next.noAsk;
      const fillQty = side === 'YES' ? next.yesTopQty : next.noTopQty;
      const limit = Math.min(980000, ask + 10000);
      if (fillAsk == null || fillQty < 1 || fillAsk > limit) continue;

      const eff = fillAsk + 1000;
      const qty = Math.min(fillQty, Math.floor(10_000_000 / eff));
      if (qty < 1) continue;
      const fee = venueFeeMicro(m.venue, fillAsk, qty);
      const c = eff * qty + fee;
      const won = side === m.outcome;
      n++;
      if (won) w++;
      else l++;
      cost += c / 1e6;
      pnl += ((won ? 1_000_000 * qty : 0) - c) / 1e6;
      windows.add(`${m.tf}|${m.windowEnd}`);

      const gNotional = Math.max(2_000_000, Math.round(10_000_000 / (1 + gamma * 500)));
      const gQty = Math.min(fillQty, Math.floor(gNotional / eff));
      if (gQty >= 1) {
        const gFee = venueFeeMicro(m.venue, fillAsk, gQty);
        const gc = eff * gQty + gFee;
        gCost += gc / 1e6;
        gPnl += ((won ? 1_000_000 * gQty : 0) - gc) / 1e6;
      }
      break;
    }
  }

  return {
    variant: '4. Shadow C (5-60s Binary-Greeks Edge >= 1c)',
    startTs: START_SHADOW_C,
    fills: n,
    progressTo200: `${n}/200`,
    independentWindows: windows.size,
    wins: w,
    losses: l,
    winRatePct: n ? +((w / n) * 100).toFixed(1) : 0,
    netPnlUsd: +pnl.toFixed(2),
    roiPct: cost ? +((pnl / cost) * 100).toFixed(2) : 0,
    gammaScaledPnlUsd: +gPnl.toFixed(2),
    gammaScaledRoiPct: gCost ? +((gPnl / gCost) * 100).toFixed(2) : 0,
  };
}

function makeBandBucket() {
  return {
    attempts: 0,
    fills: 0,
    fillWins: 0,
    fillPriceSumCents: 0,
    fillPnlUsd: 0,
    fillCostUsd: 0,
    unfilled: 0,
    unfilledWins: 0,
  };
}

function summarizeBand(b) {
  return {
    attempts: b.attempts,
    fills: b.fills,
    fillRatePct: b.attempts ? +((b.fills / b.attempts) * 100).toFixed(1) : 0,
    fillWinRatePct: b.fills ? +((b.fillWins / b.fills) * 100).toFixed(1) : null,
    avgPricePaidCents: b.fills ? +(b.fillPriceSumCents / b.fills).toFixed(2) : null,
    netPnlUsd: +b.fillPnlUsd.toFixed(3),
    roiPct: b.fillCostUsd ? +((b.fillPnlUsd / b.fillCostUsd) * 100).toFixed(2) : null,
    unfilled: b.unfilled,
    unfilledWinRatePct: b.unfilled ? +((b.unfilledWins / b.unfilled) * 100).toFixed(1) : null,
  };
}

function scoreShadowD(settled) {
  const skips = {};
  const addSkip = (r) => {
    skips[r] = (skips[r] || 0) + 1;
  };

  const groups = {
    exZec: { all: makeBandBucket(), lt80: makeBandBucket(), b80_90: makeBandBucket(), b90_98: makeBandBucket() },
    zecOnly: { all: makeBandBucket(), lt80: makeBandBucket(), b80_90: makeBandBucket(), b90_98: makeBandBucket() },
  };

  for (const m of settled) {
    if (m.tf !== '5m' && m.tf !== '15m') continue;
    if (m.windowEnd < START_SHADOW_D) continue;

    // Pick the single tick closest to 30s remaining (within 25..35s)
    let idx = -1;
    let bestDist = Infinity;
    for (let i = 0; i < m.ticks.length; i++) {
      const t = m.ticks[i];
      if (t.isPostDelay || t.ts < START_SHADOW_D) continue;
      if (t.secRem == null || t.secRem < 25 || t.secRem > 35) continue;
      const d = Math.abs(t.secRem - 30);
      if (d < bestDist) {
        bestDist = d;
        idx = i;
      }
    }
    if (idx === -1) {
      addSkip('no_tick_near_30s');
      continue;
    }

    const t = m.ticks[idx];
    if (t.status === 'MISSING_OR_STALE_SPOT' || t.moveBps == null) {
      addSkip('stale_or_missing_spot');
      continue;
    }
    if (t.moveBps === 0) {
      addSkip('spot_at_strike_tie');
      continue;
    }
    if (!t.sigma1m || t.sigma1m <= 0) {
      addSkip('missing_sigma_1m');
      continue;
    }

    const next = m.ticks[idx + 1];
    if (!next || next.ts - t.ts > 5) {
      addSkip('missing_post_delay_book');
      continue;
    }

    const side = t.moveBps > 0 ? 'YES' : 'NO';
    const z = Math.abs(t.moveBps) / (t.sigma1m * Math.sqrt(0.5));
    const p = normCdf(z);
    const feeEst = venueFeeRate(m.venue, p);
    const rawLimit = Math.min(0.98, p - feeEst - 0.001 - 0.01);
    const limitCents = Math.floor(rawLimit * 100);
    if (limitCents < 1) {
      addSkip('limit_below_1c');
      continue;
    }
    const limitMicro = limitCents * 10000;

    const fillAsk = side === 'YES' ? next.yesAsk : next.noAsk;
    const fillQty = side === 'YES' ? next.yesTopQty : next.noTopQty;
    const filled = fillAsk != null && fillQty >= 1 && fillAsk <= limitMicro;
    const won = side === m.outcome;

    const grp = m.asset === 'ZEC' ? groups.zecOnly : groups.exZec;
    // Price band uses fillAsk if filled, else limitMicro for grouping unfilled attempts
    const refMicro = filled ? fillAsk : limitMicro;
    const bandKey = refMicro < 800000 ? 'lt80' : refMicro < 900000 ? 'b80_90' : 'b90_98';

    for (const bucket of [grp.all, grp[bandKey]]) {
      bucket.attempts++;
      if (filled) {
        const eff = fillAsk + 1000;
        const fee = venueFeeMicro(m.venue, fillAsk, 1);
        const costMicro = eff + fee;
        const pnlMicro = (won ? 1_000_000 : 0) - costMicro;
        bucket.fills++;
        if (won) bucket.fillWins++;
        bucket.fillPriceSumCents += fillAsk / 10000;
        bucket.fillCostUsd += costMicro / 1e6;
        bucket.fillPnlUsd += pnlMicro / 1e6;
      } else {
        bucket.unfilled++;
        if (won) bucket.unfilledWins++;
      }
    }
  }

  return {
    variant: '5. Shadow D (Every Interval at 30s, 1 contract, IOC limit)',
    startTs: START_SHADOW_D,
    skips,
    exZec: {
      all: summarizeBand(groups.exZec.all),
      lt80c: summarizeBand(groups.exZec.lt80),
      b80_90c: summarizeBand(groups.exZec.b80_90),
      b90_98c: summarizeBand(groups.exZec.b90_98),
    },
    zecOnly: {
      all: summarizeBand(groups.zecOnly.all),
      lt80c: summarizeBand(groups.zecOnly.lt80),
      b80_90c: summarizeBand(groups.zecOnly.b80_90),
      b90_98c: summarizeBand(groups.zecOnly.b90_98),
    },
  };
}

const data = loadMarkets();
const report = {
  generatedAtUtc: new Date().toISOString(),
  sources: data.sources,
  scansSinceBaseline: data.scans,
  settledMarketsSinceBaseline: data.settled.length,
  variants: [
    scoreStandardVariant(data.settled, '1. Current Baseline', {
      startTs: START_BASELINE,
      excludeZec: false,
      cap98: false,
      tier2VolZ: 0,
    }),
    scoreStandardVariant(data.settled, '2. Shadow A (No-ZEC + 98c)', {
      startTs: START_BASELINE,
      excludeZec: true,
      cap98: true,
      tier2VolZ: 0,
    }),
    scoreStandardVariant(data.settled, '3. Shadow B (All + 98c + Tier2 VolZ>=1.0)', {
      startTs: START_BASELINE,
      excludeZec: false,
      cap98: true,
      tier2VolZ: 1.0,
    }),
    scoreShadowC(data.settled),
    scoreShadowD(data.settled),
  ],
};

console.log(JSON.stringify(report, null, 2));
