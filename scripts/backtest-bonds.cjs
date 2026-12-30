#!/usr/bin/env node
'use strict';

/**
 * Standalone read-only historical backtester for the Polymarket US 5-minute
 * late-window bonding strategy.
 *
 * Uses public read-only endpoints only:
 *   - Polymarket US: /v1/market/slug/{slug}, /v1/markets/{slug}/settlement
 *     (optional --with-history: /v1/price-history)
 *   - Spot candles:  Coinbase Exchange 1m candles + Hyperliquid 1m candleSnapshot fallback
 *
 * Zero look-ahead guarantee:
 *   1-minute candles are indexed by open timestamp. To evaluate spot at `evalTs`
 *   (e.g. `windowEnd - 60`), we read `candle(floor(evalTs/60)*60).open` (or the
 *   prior completed candle's `close` at `evalTs - 60`), never a future close.
 *
 * Performance:
 *   - Parallelizes spot candle chunks across all assets.
 *   - Fires market metadata + settlement requests in parallel per contract.
 *   - Skips /v1/price-history by default (returns 0 points on settled 5m slugs).
 *   - Caches immutable settled contracts and closed 1m candles to
 *     `scripts/.backtest-bonds-cache.json` so re-runs finish in <0.1s.
 *
 * Does not read or modify any files in the Rust prediction-arb program.
 *
 * Usage:
 *   node scripts/backtest-bonds.cjs [options]
 */

const fs = require('fs');
const path = require('path');

const POLY_BASE = 'https://gateway.polymarket.us/v1';
const COINBASE_BASE = 'https://api.exchange.coinbase.com';
const HYPERLIQUID_INFO = 'https://api.hyperliquid.xyz/info';
const CACHE_PATH = path.join(__dirname, '.backtest-bonds-cache.json');

const ONE = 1_000_000;
const POLY_FEE_COEF = 69_500n;
const MIN_NET = 10_000; // $0.01
const WINDOW_SECS = 300;
const MIN_SECS_FLOOR = 5;

const SLUG_PREFIX = {
  BTC: 'cpc-btc-updown-5m-',
  ETH: 'cpceth-eth-updown-5m-',
  SOL: 'cpcsol-sol-updown-5m-',
  HYPE: 'cpchype-hype-updown-5m-',
};

function parseArgs(argv) {
  const opts = {
    hours: 6,
    assets: ['BTC', 'ETH', 'SOL', 'HYPE'],
    windowSecs: 60,
    minCents: 90,
    maxCents: 97,
    minMoveBps: 25,
    polyCash: 5,
    allocPct: 40,
    assumedCents: 95,
    concurrency: 24,
    withHistory: false,
    useCache: true,
    help: false,
  };
  for (const arg of argv) {
    if (arg === '--help' || arg === '-h') {
      opts.help = true;
      continue;
    }
    if (arg === '--with-history') {
      opts.withHistory = true;
      continue;
    }
    if (arg === '--no-cache') {
      opts.useCache = false;
      continue;
    }
    const m = arg.match(/^--([^=]+)=(.*)$/);
    if (!m) {
      throw new Error(`Unrecognized argument: ${arg} (use --help)`);
    }
    const [, key, val] = m;
    switch (key) {
      case 'hours':
        opts.hours = Number(val);
        break;
      case 'assets':
        opts.assets = val
          .split(',')
          .map((s) => s.trim().toUpperCase())
          .filter(Boolean);
        break;
      case 'window':
        opts.windowSecs = Number(val);
        break;
      case 'min-cents':
        opts.minCents = Number(val);
        break;
      case 'max-cents':
        opts.maxCents = Number(val);
        break;
      case 'min-move-bps':
        opts.minMoveBps = Number(val);
        break;
      case 'poly-cash':
        opts.polyCash = Number(val);
        break;
      case 'alloc-pct':
        opts.allocPct = Number(val);
        break;
      case 'assumed-cents':
        opts.assumedCents = Number(val);
        break;
      case 'concurrency':
        opts.concurrency = Math.max(1, Math.min(48, Math.floor(Number(val))));
        break;
      default:
        throw new Error(`Unknown option: --${key} (use --help)`);
    }
  }
  if (!Number.isFinite(opts.hours) || opts.hours <= 0 || opts.hours > 168) {
    throw new Error('--hours must be between 0.25 and 168');
  }
  for (const a of opts.assets) {
    if (!SLUG_PREFIX[a]) {
      throw new Error(`Unsupported asset "${a}". Supported: ${Object.keys(SLUG_PREFIX).join(', ')}`);
    }
  }
  if (opts.assets.length === 0) {
    throw new Error('--assets must include at least one asset');
  }
  if (!Number.isFinite(opts.windowSecs) || opts.windowSecs < 60 || opts.windowSecs > 240) {
    throw new Error('--window must be between 60 and 240 seconds (1m candle resolution)');
  }
  if (!Number.isFinite(opts.minCents) || !Number.isFinite(opts.maxCents) || opts.minCents > opts.maxCents) {
    throw new Error('--min-cents must be <= --max-cents');
  }
  return opts;
}

function printHelp() {
  console.log(`Polymarket US 5m Bonding Historical Backtester (read-only, zero look-ahead)

Usage:
  node scripts/backtest-bonds.cjs [options]

Options:
  --hours=6              Lookback hours of settled 5m windows (default: 6, max: 168)
  --assets=BTC,ETH,SOL,HYPE
  --window=60            Seconds before close to evaluate (60..240, default: 60)
  --min-cents=90         Minimum entry price in cents (default: 90)
  --max-cents=97         Maximum entry price in cents (default: 97)
  --min-move-bps=25      Minimum spot move vs strike in bps (default: 25)
  --poly-cash=5          Starting Polymarket virtual cash in USD (default: 5)
  --alloc-pct=40         Max % of Polymarket cash per bond (default: 40)
  --assumed-cents=95     Hypothetical fill price (cents) for flat 1-contract EV when price-history is unavailable
  --concurrency=24       Concurrent contract workers (default: 24, max: 48)
  --with-history         Also query /v1/price-history (off by default; saves 33% HTTP calls)
  --no-cache             Bypass local disk cache (scripts/.backtest-bonds-cache.json)
  --help                 Show this help
`);
}

function loadCache(useCache) {
  const empty = { version: 1, contracts: {}, candles: {} };
  if (!useCache) return empty;
  try {
    if (!fs.existsSync(CACHE_PATH)) return empty;
    const raw = JSON.parse(fs.readFileSync(CACHE_PATH, 'utf8'));
    if (raw && raw.version === 1 && raw.contracts && raw.candles) {
      return raw;
    }
  } catch {
    // Ignore corrupt cache and rebuild cleanly.
  }
  return empty;
}

function saveCache(cache, useCache) {
  if (!useCache) return;
  try {
    const tmp = `${CACHE_PATH}.tmp`;
    fs.writeFileSync(tmp, JSON.stringify(cache));
    fs.renameSync(tmp, CACHE_PATH);
  } catch {
    // Non-fatal if cache write fails.
  }
}

function formatSlugTime(epochSec) {
  const d = new Date(epochSec * 1000);
  const pad = (n) => String(n).padStart(2, '0');
  return `${d.getUTCFullYear()}-${pad(d.getUTCMonth() + 1)}-${pad(d.getUTCDate())}-${pad(d.getUTCHours())}${pad(d.getUTCMinutes())}z`;
}

function toIso(epochSec) {
  return new Date(epochSec * 1000).toISOString().replace(/\.\d{3}Z$/, 'Z');
}

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

async function fetchJson(url, init = {}, retries = 3) {
  for (let attempt = 0; attempt <= retries; attempt++) {
    const ctrl = new AbortController();
    const timer = setTimeout(() => ctrl.abort(), 8000);
    try {
      const res = await fetch(url, {
        ...init,
        signal: ctrl.signal,
        headers: {
          'User-Agent': 'PredictionArbBacktest/1.2',
          ...(init.headers || {}),
        },
      });
      clearTimeout(timer);
      if (res.status === 404) return null;
      if (res.status === 429 && attempt < retries) {
        const retryAfter = Number(res.headers.get('retry-after'));
        const waitMs = Number.isFinite(retryAfter) && retryAfter > 0
          ? Math.min(5000, retryAfter * 1000)
          : 400 * Math.pow(2, attempt);
        await sleep(waitMs);
        continue;
      }
      if (!res.ok) return null;
      return await res.json();
    } catch {
      clearTimeout(timer);
      if (attempt < retries) {
        await sleep(250 * (attempt + 1));
        continue;
      }
      return null;
    }
  }
  return null;
}

async function mapLimit(items, limit, fn, onProgress = null) {
  const out = new Array(items.length);
  let idx = 0;
  let done = 0;
  async function worker() {
    while (idx < items.length) {
      const cur = idx++;
      out[cur] = await fn(items[cur], cur);
      done++;
      if (onProgress) onProgress(done, items.length);
    }
  }
  const workers = Array.from({ length: Math.min(limit, items.length) }, worker);
  await Promise.all(workers);
  return out;
}

function parseBinarySettlement(raw) {
  if (raw == null) return null;
  const s = String(raw).trim().toLowerCase();
  if (s === '1' || s === '1.0' || s === '1.00' || s === 'yes' || s === 'up') return true;
  if (s === '0' || s === '0.0' || s === '0.00' || s === 'no' || s === 'down') return false;
  const n = Number(s);
  if (Number.isFinite(n)) return n >= 0.5;
  return null;
}

function parseTargetUsd(terms) {
  if (!terms || typeof terms !== 'object') return null;
  for (const key of ['priceToBeat', 'referencePrice', 'targetPrice', 'strikePrice', 'price']) {
    const v = terms[key];
    if (v == null) continue;
    if (typeof v === 'object') {
      if (v.currency && v.currency !== 'USD') continue;
      const n = Number(v.value);
      if (Number.isFinite(n) && n > 0) return n;
    } else {
      const n = Number(v);
      if (Number.isFinite(n) && n > 0) return n;
    }
  }
  return null;
}

/**
 * Exact Polymarket US taker fee formula (mirrors `src/markets.rs::Venue::Poly`).
 */
function polyFeeMicro(priceMicro, qty) {
  const p = BigInt(priceMicro);
  const q = BigInt(qty);
  const num = POLY_FEE_COEF * 1000n * q * p * (1_000_000n - p);
  const den = 1_000_000_000_000n * 1000n * 10_000n;
  const cents = (num + den - 1n) / den;
  return Number(cents * 10_000n);
}

function sizeBond(priceMicro, maxSpendMicro) {
  if (priceMicro <= 0 || priceMicro >= ONE || maxSpendMicro < priceMicro) return null;
  let qty = Math.floor(maxSpendMicro / priceMicro);
  while (qty > 0) {
    const fee = polyFeeMicro(priceMicro, qty);
    const total = priceMicro * qty + fee;
    if (total <= maxSpendMicro) {
      const net = qty * ONE - total;
      if (net >= MIN_NET) {
        return { qty, fee, total, net };
      }
      return null;
    }
    qty -= 1;
  }
  return null;
}

/**
 * Highest entry price (in cents, 0.5c steps) where the observed win rate
 * still has positive expected value after Polymarket US taker fees (1 contract).
 */
function maxProfitableEntryCents(winRatePct) {
  if (winRatePct == null) return null;
  const pWin = winRatePct / 100;
  let best = null;
  for (let cents = 50; cents <= 99; cents += 0.5) {
    const priceMicro = Math.round(cents * 10_000);
    const total = priceMicro + polyFeeMicro(priceMicro, 1);
    const ev = pWin * ONE - total;
    if (ev > 0) best = cents;
  }
  return best;
}

/**
 * Fetch 1-minute historical spot candles for an asset between [startSec, endSec].
 * Uses disk cache for already-fetched minutes and fetches missing 5h chunks in parallel.
 * Returns Map<openEpochSec, { open, close }>.
 */
async function fetchSpotCandles(asset, startSec, endSec, cache) {
  const candles = new Map();
  const assetCache = cache.candles[asset] || (cache.candles[asset] = {});

  const startMin = Math.floor(startSec / 60) * 60;
  const endMin = Math.floor(endSec / 60) * 60;

  let cachedCount = 0;
  let missingStart = null;
  const missingRanges = [];

  for (let t = startMin; t <= endMin; t += 60) {
    const entry = assetCache[t];
    if (Array.isArray(entry) && entry.length === 2) {
      candles.set(t, { open: entry[0], close: entry[1] });
      cachedCount++;
      if (missingStart !== null) {
        missingRanges.push([missingStart, t - 60]);
        missingStart = null;
      }
    } else if (missingStart === null) {
      missingStart = t;
    }
  }
  if (missingStart !== null) {
    missingRanges.push([missingStart, endMin]);
  }

  // Merge tiny gaps (< 10 min apart) into fewer HTTP range requests.
  const merged = [];
  for (const r of missingRanges) {
    if (merged.length > 0 && r[0] - merged[merged.length - 1][1] <= 600) {
      merged[merged.length - 1][1] = r[1];
    } else {
      merged.push([...r]);
    }
  }

  // Split merged missing ranges into 280-minute chunks (Coinbase max 300/req).
  const chunks = [];
  const stepSec = 280 * 60;
  for (const [rs, re] of merged) {
    for (let s = rs; s <= re; s += stepSec) {
      const e = Math.min(re + 60, s + stepSec);
      chunks.push([s, e]);
    }
  }

  if (chunks.length > 0) {
    // 1) Coinbase Exchange public 1m candles in parallel (4 workers per asset).
    await mapLimit(chunks, 4, async ([s, e]) => {
      const url = `${COINBASE_BASE}/products/${asset}-USD/candles?granularity=60&start=${encodeURIComponent(toIso(s))}&end=${encodeURIComponent(toIso(e))}`;
      const data = await fetchJson(url);
      if (Array.isArray(data)) {
        for (const row of data) {
          // Coinbase format: [time, low, high, open, close, volume]
          if (Array.isArray(row) && row.length >= 5) {
            const ts = Number(row[0]);
            const open = Number(row[3]);
            const close = Number(row[4]);
            if (Number.isFinite(ts) && Number.isFinite(open) && open > 0 && Number.isFinite(close) && close > 0) {
              candles.set(ts, { open, close });
              assetCache[ts] = [open, close];
            }
          }
        }
      }
    });

    // 2) Hyperliquid 1m candleSnapshot fallback (covers HYPE or Coinbase gaps).
    const expectedMins = Math.floor((endMin - startMin) / 60);
    if (candles.size < Math.floor(expectedMins * 0.85)) {
      // Hyperliquid returns up to ~5000 1m candles per request (~3.4 days), so chunk in 3-day blocks.
      const hlChunks = [];
      const hlStep = 3 * 86400;
      for (let s = startMin; s <= endMin; s += hlStep) {
        hlChunks.push([s, Math.min(endMin + 60, s + hlStep)]);
      }
      await mapLimit(hlChunks, 3, async ([s, e]) => {
        const data = await fetchJson(HYPERLIQUID_INFO, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({
            type: 'candleSnapshot',
            req: {
              coin: asset,
              interval: '1m',
              startTime: s * 1000,
              endTime: e * 1000,
            },
          }),
        });
        if (Array.isArray(data)) {
          for (const c of data) {
            const ts = Math.floor(Number(c.t) / 1000);
            const open = Number(c.o);
            const close = Number(c.c);
            if (
              Number.isFinite(ts) &&
              Number.isFinite(open) &&
              open > 0 &&
              Number.isFinite(close) &&
              close > 0 &&
              !candles.has(ts)
            ) {
              candles.set(ts, { open, close });
              assetCache[ts] = [open, close];
            }
          }
        }
      });
    }
  }

  return { candles, cachedCount };
}

/**
 * Strictly non-look-ahead spot lookup at `epochSec`:
 *  - Uses `candle(floor(epochSec/60)*60).open` (the exact price at minute open <= epochSec),
 *  - Or falls back to the previous completed minute's `close` (at `minute`, also <= epochSec).
 * Never reads a candle's `close` if that candle closes after `epochSec`.
 */
function lookupSpotAtNoLookahead(candles, epochSec) {
  const minute = Math.floor(epochSec / 60) * 60;
  const cur = candles.get(minute);
  if (cur) return cur.open;
  const prev = candles.get(minute - 60);
  if (prev) return prev.close;
  const prev2 = candles.get(minute - 120);
  if (prev2) return prev2.close;
  return null;
}

function parsePriceHistoryPoints(payload) {
  if (!payload || typeof payload !== 'object') return [];
  const arr =
    (Array.isArray(payload) && payload) ||
    payload.history ||
    payload.prices ||
    payload.points ||
    payload.data ||
    [];
  if (!Array.isArray(arr)) return [];
  const pts = [];
  for (const item of arr) {
    if (!item || typeof item !== 'object') continue;
    let ts = item.t ?? item.ts ?? item.timestamp ?? item.time;
    if (typeof ts === 'string') {
      const parsed = Date.parse(ts);
      ts = Number.isFinite(parsed) ? Math.floor(parsed / 1000) : NaN;
    } else if (typeof ts === 'number' && ts > 1e12) {
      ts = Math.floor(ts / 1000);
    }
    const rawPrice = item.p ?? item.price ?? item.yes ?? item.mid ?? item.c;
    const price = Number(rawPrice);
    if (!Number.isFinite(ts) || !Number.isFinite(price)) continue;
    const yesMicro = price > 1 ? Math.round(price * 10_000) : Math.round(price * ONE);
    if (yesMicro > 0 && yesMicro < ONE) {
      pts.push({ ts, yesMicro });
    }
  }
  pts.sort((a, b) => a.ts - b.ts);
  return pts;
}

async function fetchSettledContract(asset, windowStart, withHistory, cache) {
  const slug = `${SLUG_PREFIX[asset]}${formatSlugTime(windowStart)}`;
  const cached = cache.contracts[slug];
  if (cached && cached.targetUsd != null && (!withHistory || Array.isArray(cached.points))) {
    return { contract: { ...cached, points: cached.points || [] }, fromCache: true };
  }

  // Reuse cached settlement if only targetUsd was missing; otherwise fetch both in parallel.
  let meta;
  let outcomeYes = cached && typeof cached.outcomeYes === 'boolean' ? cached.outcomeYes : null;
  if (outcomeYes !== null) {
    meta = await fetchJson(`${POLY_BASE}/market/slug/${slug}`);
  } else {
    const [mRes, settle] = await Promise.all([
      fetchJson(`${POLY_BASE}/market/slug/${slug}`),
      fetchJson(`${POLY_BASE}/markets/${slug}/settlement`),
    ]);
    meta = mRes;
    if (!settle || settle.slug !== slug) return { contract: null, fromCache: false };
    outcomeYes = parseBinarySettlement(settle.settlement);
    if (outcomeYes === null) return { contract: null, fromCache: false };
  }

  const m = meta && meta.market;
  if (!m || m.slug !== slug || m.closed !== true) return { contract: null, fromCache: false };

  const targetUsd = parseTargetUsd(m.assetPriceTerms);
  const windowEnd = windowStart + WINDOW_SECS;

  let points = [];
  if (withHistory) {
    const histUrl = `${POLY_BASE}/price-history?symbol=${encodeURIComponent(slug)}&timestamp.startTimestamp=${encodeURIComponent(toIso(windowStart))}&timestamp.endTimestamp=${encodeURIComponent(toIso(windowEnd))}`;
    const histPayload = await fetchJson(histUrl, {}, 1);
    points = parsePriceHistoryPoints(histPayload);
  }

  const record = {
    asset,
    slug,
    windowStart,
    windowEnd,
    targetUsd,
    outcomeYes,
  };
  if (withHistory) record.points = points;
  cache.contracts[slug] = record;

  return { contract: { ...record, points }, fromCache: false };
}

function simulate(contracts, spotByAsset, opts, overrideMoveBps = null) {
  const minMoveBps = overrideMoveBps == null ? opts.minMoveBps : overrideMoveBps;
  const minPrice = Math.round(opts.minCents * 10_000);
  const maxPrice = Math.round(opts.maxCents * 10_000);
  const assumedPrice = Math.round(opts.assumedCents * 10_000);
  const assumedUnitTotal = assumedPrice + polyFeeMicro(assumedPrice, 1);

  let polyCash = Math.round(opts.polyCash * ONE);
  let trades = 0;
  let wins = 0;
  let losses = 0;
  let totalFees = 0;
  let totalNet = 0;
  let flatNetAtAssumed = 0;
  let priceFromHistory = 0;
  let priceAssumed = 0;
  const byAsset = {};
  for (const a of opts.assets) {
    byAsset[a] = { trades: 0, wins: 0, losses: 0, net: 0, flatNet: 0 };
  }

  const ordered = [...contracts].sort(
    (a, b) => a.windowStart - b.windowStart || a.asset.localeCompare(b.asset)
  );

  for (const c of ordered) {
    if (c.targetUsd == null) continue;
    const candles = spotByAsset.get(c.asset);
    if (!candles) continue;

    // Strictly evaluate at `windowEnd - windowSecs` using non-look-ahead open price.
    const evalTs = c.windowEnd - opts.windowSecs;
    const spotUsd = lookupSpotAtNoLookahead(candles, evalTs);
    if (spotUsd == null) continue;

    const moveBps = Math.round(((spotUsd - c.targetUsd) / c.targetUsd) * 10_000);
    let chosenSideYes = null;
    let entryPriceMicro = null;
    let usedHistory = false;

    const windowPoints = c.points.filter((pt) => {
      const left = c.windowEnd - pt.ts;
      return left >= MIN_SECS_FLOOR && left <= opts.windowSecs;
    });

    if (windowPoints.length > 0) {
      for (const pt of windowPoints) {
        const ptSpot = lookupSpotAtNoLookahead(candles, pt.ts) ?? spotUsd;
        const ptMoveBps = Math.round(((ptSpot - c.targetUsd) / c.targetUsd) * 10_000);
        const yesPrice = pt.yesMicro;
        const noPrice = ONE - pt.yesMicro;
        if (yesPrice >= minPrice && yesPrice <= maxPrice && (minMoveBps === 0 || ptMoveBps >= minMoveBps)) {
          chosenSideYes = true;
          entryPriceMicro = yesPrice;
          usedHistory = true;
          break;
        }
        if (noPrice >= minPrice && noPrice <= maxPrice && (minMoveBps === 0 || ptMoveBps <= -minMoveBps)) {
          chosenSideYes = false;
          entryPriceMicro = noPrice;
          usedHistory = true;
          break;
        }
      }
    } else {
      if (minMoveBps === 0) {
        chosenSideYes = moveBps >= 0;
        entryPriceMicro = assumedPrice;
      } else if (moveBps >= minMoveBps) {
        chosenSideYes = true;
        entryPriceMicro = assumedPrice;
      } else if (moveBps <= -minMoveBps) {
        chosenSideYes = false;
        entryPriceMicro = assumedPrice;
      }
    }

    if (chosenSideYes === null || entryPriceMicro === null) continue;

    const won = chosenSideYes === c.outcomeYes;
    const flatNet = (won ? ONE : 0) - assumedUnitTotal;

    if (usedHistory) {
      const maxSpend = Math.floor((polyCash * opts.allocPct) / 100);
      const fill = sizeBond(entryPriceMicro, maxSpend);
      if (!fill) continue;
      const payout = won ? fill.qty * ONE : 0;
      const net = payout - fill.total;
      polyCash = polyCash - fill.total + payout;
      totalFees += fill.fee;
      totalNet += net;
      byAsset[c.asset].net += net;
      priceFromHistory++;
    } else {
      priceAssumed++;
    }

    trades++;
    if (won) wins++;
    else losses++;
    flatNetAtAssumed += flatNet;

    byAsset[c.asset].trades++;
    if (won) byAsset[c.asset].wins++;
    else byAsset[c.asset].losses++;
    byAsset[c.asset].flatNet += flatNet;
  }

  const winRate = trades > 0 ? (wins / trades) * 100 : null;
  return {
    minMoveBps,
    trades,
    wins,
    losses,
    winRate,
    maxEntryCents: maxProfitableEntryCents(winRate),
    flatEvPerContractUsd: trades > 0 ? flatNetAtAssumed / trades / ONE : 0,
    flatNetTotalUsd: flatNetAtAssumed / ONE,
    totalFees: totalFees / ONE,
    totalNet: totalNet / ONE,
    endingCash: polyCash / ONE,
    roiPct: ((polyCash / ONE - opts.polyCash) / opts.polyCash) * 100,
    priceFromHistory,
    priceAssumed,
    byAsset,
  };
}

function fmtUsd(n) {
  return `${n >= 0 ? '+' : '-'}$${Math.abs(n).toFixed(2)}`;
}

async function main() {
  const t0 = Date.now();
  const opts = parseArgs(process.argv.slice(2));
  if (opts.help) {
    printHelp();
    return;
  }

  const cache = loadCache(opts.useCache);
  const nowSec = Math.floor(Date.now() / 1000);
  const latestClosedStart = Math.floor(nowSec / WINDOW_SECS) * WINDOW_SECS - WINDOW_SECS * 2;
  const numWindows = Math.max(1, Math.floor((opts.hours * 3600) / WINDOW_SECS));
  const earliestStart = latestClosedStart - (numWindows - 1) * WINDOW_SECS;

  console.log(
    `Fetching up to ${numWindows} settled 5m windows (${opts.hours}h) for ${opts.assets.join(', ')} (concurrency=${opts.concurrency}, cache=${opts.useCache ? 'on' : 'off'})...`
  );
  console.log(`UTC range: ${toIso(earliestStart)} -> ${toIso(latestClosedStart + WINDOW_SECS)}`);

  // Fetch all assets' 1m spot candles in parallel.
  const spotByAsset = new Map();
  const spotResults = await Promise.all(
    opts.assets.map(async (asset) => {
      const res = await fetchSpotCandles(asset, earliestStart - 180, latestClosedStart + WINDOW_SECS + 120, cache);
      return { asset, ...res };
    })
  );
  for (const { asset, candles, cachedCount } of spotResults) {
    spotByAsset.set(asset, candles);
    console.log(`  Spot 1m candles [${asset}]: ${candles.size} (${cachedCount} cached)`);
  }

  const jobs = [];
  for (let w = earliestStart; w <= latestClosedStart; w += WINDOW_SECS) {
    for (const asset of opts.assets) {
      jobs.push({ asset, windowStart: w });
    }
  }

  let lastProgressAt = 0;
  const results = await mapLimit(
    jobs,
    opts.concurrency,
    (j) => fetchSettledContract(j.asset, j.windowStart, opts.withHistory, cache),
    (done, total) => {
      const nowMs = Date.now();
      if (done === total || nowMs - lastProgressAt >= 400) {
        lastProgressAt = nowMs;
        const pct = ((done / total) * 100).toFixed(0).padStart(3);
        process.stderr.write(`\r  Contracts: ${done}/${total} (${pct}%)`);
      }
    }
  );
  if (jobs.length > 0) process.stderr.write('\r' + ' '.repeat(48) + '\r');

  saveCache(cache, opts.useCache);

  const contracts = results.map((r) => r.contract).filter(Boolean);
  const cachedContracts = results.filter((r) => r.fromCache).length;
  const withTarget = contracts.filter((c) => c.targetUsd != null).length;
  const withHistory = contracts.filter((c) => c.points.length > 0).length;
  const elapsedSec = ((Date.now() - t0) / 1000).toFixed(1);

  console.log(
    `\nSettled 5m contracts: ${contracts.length}/${jobs.length} (${cachedContracts} cached) | with strike: ${withTarget} | with price-history: ${withHistory} | elapsed: ${elapsedSec}s`
  );
  if (contracts.length === 0) {
    console.log('No settled Polymarket US 5m contracts were returned.');
    return;
  }

  const mainRes = simulate(contracts, spotByAsset, opts);
  const spotOnly = mainRes.priceFromHistory === 0;

  if (spotOnly) {
    console.log(
      `\n=== Main Policy (eval=${opts.windowSecs}s before close, zero look-ahead, minMove=${opts.minMoveBps}bps) ===`
    );
    console.log(
      `Signals: ${mainRes.trades} (${mainRes.wins}W / ${mainRes.losses}L, win rate: ${
        mainRes.winRate == null ? 'n/a' : `${mainRes.winRate.toFixed(2)}%`
      })`
    );
    console.log(
      `Max profitable ask after PM fees: ${
        mainRes.maxEntryCents == null ? 'none' : `${mainRes.maxEntryCents.toFixed(1)}c`
      }`
    );
    console.log(
      `Mode: Spot-only calibration (compounding P&L omitted; pass --with-history to query /v1/price-history).`
    );
    console.log(
      `Hypothetical flat 1-contract P&L if filled @ ${opts.assumedCents}c: ${fmtUsd(mainRes.flatNetTotalUsd)} (${fmtUsd(mainRes.flatEvPerContractUsd)}/trade)`
    );

    console.log('\nBy asset:');
    console.log(`  Asset | Signals | W / L     | Win %   | Max Ask | Flat 1x @ ${opts.assumedCents}c`);
    for (const a of opts.assets) {
      const s = mainRes.byAsset[a];
      const wrNum = s.trades > 0 ? (s.wins / s.trades) * 100 : null;
      const wr = wrNum == null ? 'n/a' : `${wrNum.toFixed(2)}%`;
      const maxAsk = maxProfitableEntryCents(wrNum);
      const maxAskStr = maxAsk == null ? 'none' : `${maxAsk.toFixed(1)}c`;
      console.log(
        `  ${a.padEnd(5)} | ${String(s.trades).padStart(7)} | ${`${s.wins} / ${s.losses}`.padStart(9)} | ${wr.padStart(7)} | ${maxAskStr.padStart(7)} | ${fmtUsd(s.flatNet / ONE)}`
      );
    }

    const sweep = [0, 5, 10, 15, 25, 40];
    console.log(`\n=== Min-Move Sweep (${opts.windowSecs}s before close, zero look-ahead) ===`);
    console.log(`  Move bps | Signals | W / L     | Win %   | Max Ask | Flat 1x @ ${opts.assumedCents}c`);
    for (const bps of sweep) {
      const r = simulate(contracts, spotByAsset, opts, bps);
      const wr = r.winRate == null ? 'n/a' : `${r.winRate.toFixed(2)}%`;
      const maxAskStr = r.maxEntryCents == null ? 'none' : `${r.maxEntryCents.toFixed(1)}c`;
      console.log(
        `  ${String(bps).padStart(8)} | ${String(r.trades).padStart(7)} | ${`${r.wins} / ${r.losses}`.padStart(9)} | ${wr.padStart(7)} | ${maxAskStr.padStart(7)} | ${fmtUsd(r.flatNetTotalUsd)}`
      );
    }

    console.log(
      `\nNote: Spot-only results measure true historical directional survival (zero look-ahead), NOT whether a resting ask was actually available at ${opts.minCents}c-${opts.maxCents}c. Pair this with live bonds telemetry in research-telemetry.jsonl.`
    );
  } else {
    console.log(
      `\n=== Main Policy (window=${opts.windowSecs}s, band=${opts.minCents}c-${opts.maxCents}c, minMove=${opts.minMoveBps}bps, cash=$${opts.polyCash.toFixed(2)}, cap=${opts.allocPct}%) ===`
    );
    console.log(
      `Trades: ${mainRes.trades} (${mainRes.wins}W / ${mainRes.losses}L, win rate: ${
        mainRes.winRate == null ? 'n/a' : `${mainRes.winRate.toFixed(2)}%`
      })`
    );
    console.log(
      `Net P&L: ${fmtUsd(mainRes.totalNet)} | Fees: $${mainRes.totalFees.toFixed(2)} | Ending PM cash: $${mainRes.endingCash.toFixed(2)} (${mainRes.roiPct >= 0 ? '+' : ''}${mainRes.roiPct.toFixed(2)}%)`
    );
    console.log(
      `Price source: ${mainRes.priceFromHistory} from Polymarket price-history, ${mainRes.priceAssumed} fallback @ ${opts.assumedCents}c`
    );

    console.log('\nBy asset:');
    console.log('  Asset | Trades | W / L     | Win %   | Net P&L');
    for (const a of opts.assets) {
      const s = mainRes.byAsset[a];
      const wr = s.trades > 0 ? `${((s.wins / s.trades) * 100).toFixed(2)}%` : 'n/a';
      console.log(
        `  ${a.padEnd(5)} | ${String(s.trades).padStart(6)} | ${`${s.wins} / ${s.losses}`.padStart(9)} | ${wr.padStart(7)} | ${fmtUsd(s.net / ONE)}`
      );
    }

    const sweep = [0, 5, 10, 15, 25, 40];
    console.log('\n=== Min-Move Sweep (same window, price band, cash, and cap) ===');
    console.log('  Move bps | Trades | W / L     | Win %   | Net P&L   | ROI');
    for (const bps of sweep) {
      const r = simulate(contracts, spotByAsset, opts, bps);
      const wr = r.winRate == null ? 'n/a' : `${r.winRate.toFixed(2)}%`;
      const roi = `${r.roiPct >= 0 ? '+' : ''}${r.roiPct.toFixed(1)}%`;
      console.log(
        `  ${String(bps).padStart(8)} | ${String(r.trades).padStart(6)} | ${`${r.wins} / ${r.losses}`.padStart(9)} | ${wr.padStart(7)} | ${fmtUsd(r.totalNet).padStart(9)} | ${roi}`
      );
    }
  }
}

main().catch((err) => {
  console.error(`Error: ${err.message || err}`);
  process.exit(1);
});
