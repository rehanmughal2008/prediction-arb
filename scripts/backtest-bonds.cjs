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
    cacheOnly: false,
    optimize: false,
    compareTiers: false,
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
    if (arg === '--cache-only') {
      opts.cacheOnly = true;
      continue;
    }
    if (arg === '--optimize') {
      opts.optimize = true;
      continue;
    }
    if (arg === '--compare-tiers') {
      opts.compareTiers = true;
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
  if (!Number.isFinite(opts.hours) || opts.hours <= 0 || opts.hours > 720) {
    throw new Error('--hours must be between 0.25 and 720');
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
  --hours=6              Lookback hours of settled 5m windows (default: 6, max: 720)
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
  --cache-only           Run 100% offline using existing cached contracts & candles
  --optimize             Run multi-window, per-asset, price-band, and session frequency optimizer
  --compare-tiers        Head-to-head 1-tier vs 2-tier waterfall test with fill-rate sensitivity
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

function flatEvDaily(wins, losses, cents, spanDays) {
  const priceMicro = Math.round(cents * 10_000);
  const unitCost = priceMicro + polyFeeMicro(priceMicro, 1);
  const totalNet = wins * (ONE - unitCost) - losses * unitCost;
  return totalNet / ONE / spanDays;
}

function runOptimizer(contracts, spotByAsset, opts) {
  const valid = contracts.filter((c) => c.targetUsd != null);
  if (valid.length === 0) {
    console.log('No contracts with strikes available for optimization.');
    return;
  }
  const minStart = Math.min(...valid.map((c) => c.windowStart));
  const maxEnd = Math.max(...valid.map((c) => c.windowEnd));
  const spanDays = Math.max(0.01, (maxEnd - minStart) / 86400);

  console.log(
    `\n=== Frequency & Profitability Optimizer (${valid.length} contracts, ${spanDays.toFixed(2)} days) ===`
  );

  // 1. Window x Min-Move matrix across realistic fill prices (85c, 90c, 93c, 95c, 97c)
  const windows = [60, 120, 180, 240];
  const moves = [3, 5, 8, 10, 12, 15, 20, 25, 30];
  console.log('\n1) Window x Min-Move Matrix (Signals/day, Win %, Max Ask, Flat 1x Daily EV by Fill Price):');
  console.log('  Win(s) | Move | Sig/day |  Win %  | MaxAsk |  @85c/d |  @90c/d |  @93c/d |  @95c/d |  @97c/d');
  for (const w of windows) {
    const wOpts = { ...opts, windowSecs: w };
    for (const bps of moves) {
      const r = simulate(valid, spotByAsset, wOpts, bps);
      const sigDay = (r.trades / spanDays).toFixed(0).padStart(7);
      const wr = r.winRate == null ? '    n/a' : `${r.winRate.toFixed(2)}%`.padStart(7);
      const ma = r.maxEntryCents == null ? '  none' : `${r.maxEntryCents.toFixed(1)}c`.padStart(6);
      const e85 = fmtUsd(flatEvDaily(r.wins, r.losses, 85, spanDays)).padStart(7);
      const e90 = fmtUsd(flatEvDaily(r.wins, r.losses, 90, spanDays)).padStart(7);
      const e93 = fmtUsd(flatEvDaily(r.wins, r.losses, 93, spanDays)).padStart(7);
      const e95 = fmtUsd(flatEvDaily(r.wins, r.losses, 95, spanDays)).padStart(7);
      const e97 = fmtUsd(flatEvDaily(r.wins, r.losses, 97, spanDays)).padStart(7);
      console.log(
        `  ${String(w).padStart(6)} | ${String(bps).padStart(4)} | ${sigDay} | ${wr} | ${ma} | ${e85} | ${e90} | ${e93} | ${e95} | ${e97}`
      );
    }
    console.log('  -------+------+---------+---------+--------+---------+---------+---------+---------+--------');
  }

  // 2. Per-Asset optimal minimum move threshold for two target bands:
  //    - Tight late band: Max Ask >= 97.5c (safe for 90c-97c fills)
  //    - Earlier liquid band: Max Ask >= 93.0c (safe for 85c-92c fills)
  console.log('\n2) Per-Asset Minimum Safe Move Threshold (lowest bps achieving target Max Ask):');
  for (const target of [
    { label: 'Safe for 90c-97c fills (Max Ask >= 97.5c)', minAsk: 97.5, evalCents: 95 },
    { label: 'Safe for 85c-92c fills (Max Ask >= 93.0c)', minAsk: 93.0, evalCents: 90 },
  ]) {
    console.log(`\n  Target: ${target.label}`);
    console.log(`  Win(s) | Asset | Best bps | Sig/day |  W / L      |  Win %  | MaxAsk | Flat 1x @${target.evalCents}c/d`);
    for (const w of [60, 120, 180]) {
      let totSig = 0;
      let totW = 0;
      let totL = 0;
      for (const asset of opts.assets) {
        const aContracts = valid.filter((c) => c.asset === asset);
        const wOpts = { ...opts, assets: [asset], windowSecs: w };
        let best = null;
        for (let bps = 1; bps <= 40; bps++) {
          const r = simulate(aContracts, spotByAsset, wOpts, bps);
          if (r.trades >= 20 && r.maxEntryCents != null && r.maxEntryCents >= target.minAsk) {
            best = { bps, r };
            break;
          }
        }
        if (best) {
          const { bps, r } = best;
          totSig += r.trades;
          totW += r.wins;
          totL += r.losses;
          const ev = fmtUsd(flatEvDaily(r.wins, r.losses, target.evalCents, spanDays)).padStart(9);
          console.log(
            `  ${String(w).padStart(6)} | ${asset.padEnd(5)} | ${String(bps).padStart(8)} | ${(r.trades / spanDays).toFixed(1).padStart(7)} | ${`${r.wins}/${r.losses}`.padStart(11)} | ${`${r.winRate.toFixed(2)}%`.padStart(7)} | ${`${r.maxEntryCents.toFixed(1)}c`.padStart(6)} | ${ev}`
          );
        } else {
          console.log(`  ${String(w).padStart(6)} | ${asset.padEnd(5)} |     none |     0.0 |         0/0 |     n/a |   none |    +$0.00`);
        }
      }
      const totWr = totSig > 0 ? `${((totW / totSig) * 100).toFixed(2)}%` : 'n/a';
      const totEv = fmtUsd(flatEvDaily(totW, totL, target.evalCents, spanDays)).padStart(9);
      console.log(
        `  ${String(w).padStart(6)} | TOTAL |  per-ast | ${(totSig / spanDays).toFixed(1).padStart(7)} | ${`${totW}/${totL}`.padStart(11)} | ${totWr.padStart(7)} |    >=  | ${totEv}`
      );
    }
  }

  // 3. Session (UTC hour bucket) breakdown for 60s @ 10 bps and 120s @ 15 bps
  const sessions = [
    { name: 'Asia (00-08Z / 7p-3a ET)', hrs: [0, 1, 2, 3, 4, 5, 6, 7] },
    { name: 'Europe (08-14Z / 3a-9a ET)', hrs: [8, 9, 10, 11, 12, 13] },
    { name: 'US Peak (14-21Z / 9a-4p ET)', hrs: [14, 15, 16, 17, 18, 19, 20] },
    { name: 'Late US (21-00Z / 4p-7p ET)', hrs: [21, 22, 23] },
  ];
  console.log('\n3) Trading Session Breakdown (60s @ 10bps vs 120s @ 15bps):');
  console.log('  Session                     | 60s@10bps Sig/hr | 60s Win% | 120s@15bps Sig/hr | 120s Win%');
  for (const s of sessions) {
    const sContracts = valid.filter((c) => s.hrs.includes(new Date(c.windowStart * 1000).getUTCHours()));
    const sHours = s.hrs.length * spanDays;
    const r60 = simulate(sContracts, spotByAsset, { ...opts, windowSecs: 60 }, 10);
    const r120 = simulate(sContracts, spotByAsset, { ...opts, windowSecs: 120 }, 15);
    const s60 = (r60.trades / sHours).toFixed(1).padStart(16);
    const w60 = (r60.winRate == null ? 'n/a' : `${r60.winRate.toFixed(2)}%`).padStart(8);
    const s120 = (r120.trades / sHours).toFixed(1).padStart(17);
    const w120 = (r120.winRate == null ? 'n/a' : `${r120.winRate.toFixed(2)}%`).padStart(9);
    console.log(`  ${s.name.padEnd(27)} | ${s60} | ${w60} | ${s120} | ${w120}`);
  }
}

function evalTierSignal(moveBps, threshold) {
  if (moveBps == null) return null;
  if (moveBps >= threshold) return true;
  if (moveBps <= -threshold) return false;
  return null;
}

function unitNetMicro(won, cents) {
  const priceMicro = Math.round(cents * 10_000);
  const unitCost = priceMicro + polyFeeMicro(priceMicro, 1);
  return (won ? ONE : 0) - unitCost;
}

function runTierComparison(contracts, spotByAsset) {
  const valid = contracts
    .filter((c) => c.targetUsd != null)
    .sort((a, b) => a.windowStart - b.windowStart || a.asset.localeCompare(b.asset));
  if (valid.length === 0) {
    console.log('No contracts with strikes available for tier comparison.');
    return;
  }
  const minStart = Math.min(...valid.map((c) => c.windowStart));
  const maxEnd = Math.max(...valid.map((c) => c.windowEnd));
  const spanDays = Math.max(0.01, (maxEnd - minStart) / 86400);

  // Precompute zero-look-ahead 120s and 60s moves per contract.
  const rows = [];
  for (const c of valid) {
    const candles = spotByAsset.get(c.asset);
    if (!candles) continue;
    const s120 = lookupSpotAtNoLookahead(candles, c.windowEnd - 120);
    const s60 = lookupSpotAtNoLookahead(candles, c.windowEnd - 60);
    if (s120 == null || s60 == null) continue;
    const m120 = Math.round(((s120 - c.targetUsd) / c.targetUsd) * 10_000);
    const m60 = Math.round(((s60 - c.targetUsd) / c.targetUsd) * 10_000);
    rows.push({ asset: c.asset, outcomeYes: c.outcomeYes, m120, m60 });
  }

  console.log(`
=== 1-Tier vs 2-Tier Head-to-Head (${rows.length} contracts, ${spanDays.toFixed(2)} days) ===`);

  // 1) Signal overlap anatomy for T1=120s@10bps vs T2=60s@8bps
  const overlapPairs = [
    { label: 'T1=120s@10bps vs T2=60s@8bps', t1: 10, t2: 8 },
    { label: 'T1=120s@15bps vs T2=60s@8bps', t1: 15, t2: 8 },
  ];
  console.log('\n1) Contract Signal Overlap Anatomy (at most 1 trade per 5m contract):');
  for (const pair of overlapPairs) {
    let both = 0, bothW1 = 0, bothW2 = 0;
    let t1Only = 0, t1OnlyW = 0;
    let t2Only = 0, t2OnlyW = 0;
    let flip = 0;
    for (const r of rows) {
      const s1 = evalTierSignal(r.m120, pair.t1);
      const s2 = evalTierSignal(r.m60, pair.t2);
      if (s1 !== null && s2 !== null) {
        both++;
        if (s1 === r.outcomeYes) bothW1++;
        if (s2 === r.outcomeYes) bothW2++;
        if (s1 !== s2) flip++;
      } else if (s1 !== null) {
        t1Only++;
        if (s1 === r.outcomeYes) t1OnlyW++;
      } else if (s2 !== null) {
        t2Only++;
        if (s2 === r.outcomeYes) t2OnlyW++;
      }
    }
    console.log(`  [${pair.label}]`);
    console.log(
      `    Both T1 & T2 : ${String(both).padStart(5)} (${(both / spanDays).toFixed(0)}/d) | T1 win: ${((bothW1 / both) * 100).toFixed(2)}% | T2 win: ${((bothW2 / both) * 100).toFixed(2)}% | Dir flips: ${flip}`
    );
    console.log(
      `    T1-only (120s): ${String(t1Only).padStart(5)} (${(t1Only / spanDays).toFixed(0)}/d) | T1 win: ${t1Only ? ((t1OnlyW / t1Only) * 100).toFixed(2) : 'n/a'}% (moved early, cooled off by 60s)`
    );
    console.log(
      `    T2-only (60s) : ${String(t2Only).padStart(5)} (${(t2Only / spanDays).toFixed(0)}/d) | T2 win: ${t2Only ? ((t2OnlyW / t2Only) * 100).toFixed(2) : 'n/a'}% (broke out in minute 4)`
    );
  }

  // 2) Policy suite: 1-Tier baselines vs 2-Tier waterfalls
  const policies = [
    { name: '1-Tier 60s@10bps (95c) [current]', type: '1t60', t2Bps: () => 10, t2Cents: 95 },
    { name: '1-Tier 60s@8bps  (95c)',           type: '1t60', t2Bps: () => 8,  t2Cents: 95 },
    { name: '1-Tier 60s@8bps  (97c)',           type: '1t60', t2Bps: () => 8,  t2Cents: 97 },
    { name: '1-Tier 120s@10bps (90c)',          type: '1t120', t1Bps: () => 10, t1Cents: 90 },
    { name: '1-Tier 120s@10bps (93c)',          type: '1t120', t1Bps: () => 10, t1Cents: 93 },
    { name: '2-Tier A: 120s@15(93c) + 60s@8(95c)', type: '2t', t1Bps: () => 15, t1Cents: 93, t2Bps: () => 8, t2Cents: 95 },
    { name: '2-Tier B: 120s@10(90c) + 60s@8(95c)', type: '2t', t1Bps: () => 10, t1Cents: 90, t2Bps: () => 8, t2Cents: 95 },
    { name: '2-Tier C: 120s@10(93c) + 60s@8(97c)', type: '2t', t1Bps: () => 10, t1Cents: 93, t2Bps: () => 8, t2Cents: 97 },
    { name: '2-Tier D: 120s@8(90c)  + 60s@5(95c)', type: '2t', t1Bps: () => 8,  t1Cents: 90, t2Bps: () => 5, t2Cents: 95 },
    {
      name: '2-Tier E: PerAsset(93c) + 60s@8(95c)',
      type: '2t',
      t1Bps: (a) => ({ BTC: 15, ETH: 12, SOL: 12, HYPE: 29 }[a] || 15),
      t1Cents: 93,
      t2Bps: () => 8,
      t2Cents: 95,
    },
  ];

  function evalPolicy(pol, p120, p60) {
    let expTrades = 0;
    let expT1 = 0;
    let expT2 = 0;
    let expWins = 0;
    let expNetMicro = 0;
    let cumNet = 0;
    let peakNet = 0;
    let maxDd = 0;

    for (const r of rows) {
      let t = 0, t1 = 0, t2 = 0, w = 0, net = 0;
      if (pol.type === '1t60') {
        const s2 = evalTierSignal(r.m60, pol.t2Bps(r.asset));
        if (s2 !== null) {
          const won = s2 === r.outcomeYes;
          t = p60;
          t2 = p60;
          w = won ? p60 : 0;
          net = p60 * unitNetMicro(won, pol.t2Cents);
        }
      } else if (pol.type === '1t120') {
        const s1 = evalTierSignal(r.m120, pol.t1Bps(r.asset));
        if (s1 !== null) {
          const won = s1 === r.outcomeYes;
          t = p120;
          t1 = p120;
          w = won ? p120 : 0;
          net = p120 * unitNetMicro(won, pol.t1Cents);
        }
      } else {
        const s1 = evalTierSignal(r.m120, pol.t1Bps(r.asset));
        const s2 = evalTierSignal(r.m60, pol.t2Bps(r.asset));
        if (s1 !== null && s2 !== null) {
          const w1 = s1 === r.outcomeYes;
          const w2 = s2 === r.outcomeYes;
          const p2Eff = (1 - p120) * p60;
          t1 = p120;
          t2 = p2Eff;
          t = t1 + t2;
          w = (w1 ? t1 : 0) + (w2 ? t2 : 0);
          net = t1 * unitNetMicro(w1, pol.t1Cents) + t2 * unitNetMicro(w2, pol.t2Cents);
        } else if (s1 !== null) {
          const w1 = s1 === r.outcomeYes;
          t1 = p120;
          t = t1;
          w = w1 ? t1 : 0;
          net = t1 * unitNetMicro(w1, pol.t1Cents);
        } else if (s2 !== null) {
          const w2 = s2 === r.outcomeYes;
          t2 = p60;
          t = t2;
          w = w2 ? t2 : 0;
          net = t2 * unitNetMicro(w2, pol.t2Cents);
        }
      }
      expTrades += t;
      expT1 += t1;
      expT2 += t2;
      expWins += w;
      expNetMicro += net;
      cumNet += net;
      if (cumNet > peakNet) peakNet = cumNet;
      const dd = peakNet - cumNet;
      if (dd > maxDd) maxDd = dd;
    }
    return {
      tradesPerDay: expTrades / spanDays,
      t1PerDay: expT1 / spanDays,
      t2PerDay: expT2 / spanDays,
      winPct: expTrades > 0 ? (expWins / expTrades) * 100 : 0,
      evPerDay: expNetMicro / ONE / spanDays,
      maxDdUsd: maxDd / ONE,
    };
  }

  // 2a) Ideal 100% fill comparison (exact realized sequence + max drawdown)
  console.log('\n2) Ideal 100% Fill Comparison (at most 1 trade/contract, flat 1x):');
  console.log('  Policy                                | Trd/d | T1/d | T2/d |  Win %  |  EV/day | MaxDD(1x)');
  for (const pol of policies) {
    const m = evalPolicy(pol, 1.0, 1.0);
    console.log(
      `  ${pol.name.padEnd(37)} | ${m.tradesPerDay.toFixed(0).padStart(5)} | ${m.t1PerDay.toFixed(0).padStart(4)} | ${m.t2PerDay.toFixed(0).padStart(4)} | ${`${m.winPct.toFixed(2)}%`.padStart(7)} | ${fmtUsd(m.evPerDay).padStart(7)} | -$${m.maxDdUsd.toFixed(2).padStart(6)}`
    );
  }

  // 2b) Realistic fill-probability sensitivity matrix
  const regimes = [
    { label: 'Tight 60s (10% @60s, 40% @120s)', p120: 0.4, p60: 0.1 },
    { label: 'Mod 60s   (25% @60s, 50% @120s)', p120: 0.5, p60: 0.25 },
    { label: 'Liquid    (50% @60s, 60% @120s)', p120: 0.6, p60: 0.5 },
  ];
  console.log('\n3) Realistic Fill-Rate Sensitivity (Expected Daily EV, flat 1x):');
  console.log('  Policy                                | Tight(40/10) | Mod(50/25) | Liquid(60/50)');
  for (const pol of policies) {
    const vals = regimes.map((reg) => fmtUsd(evalPolicy(pol, reg.p120, reg.p60).evPerDay));
    console.log(
      `  ${pol.name.padEnd(37)} | ${vals[0].padStart(12)} | ${vals[1].padStart(10)} | ${vals[2].padStart(13)}`
    );
  }
}

async function main() {
  const t0 = Date.now();
  const opts = parseArgs(process.argv.slice(2));
  if (opts.help) {
    printHelp();
    return;
  }

  const cache = loadCache(opts.useCache || opts.cacheOnly);
  const spotByAsset = new Map();
  let contracts = [];
  let jobsTotal = 0;
  let cachedContracts = 0;

  if (opts.cacheOnly) {
    for (const asset of opts.assets) {
      const m = new Map();
      const ac = cache.candles[asset] || {};
      for (const [k, v] of Object.entries(ac)) {
        if (Array.isArray(v) && v.length === 2) m.set(Number(k), { open: v[0], close: v[1] });
      }
      spotByAsset.set(asset, m);
    }
    contracts = Object.values(cache.contracts)
      .filter((c) => c && opts.assets.includes(c.asset) && c.targetUsd != null)
      .map((c) => ({ ...c, points: c.points || [] }));
    jobsTotal = contracts.length;
    cachedContracts = contracts.length;
    const elapsedSec = ((Date.now() - t0) / 1000).toFixed(2);
    console.log(
      `Loaded ${contracts.length} cached 5m contracts (${opts.assets.join(', ')}) offline in ${elapsedSec}s.`
    );
  } else {
    const nowSec = Math.floor(Date.now() / 1000);
    const latestClosedStart = Math.floor(nowSec / WINDOW_SECS) * WINDOW_SECS - WINDOW_SECS * 2;
    const numWindows = Math.max(1, Math.floor((opts.hours * 3600) / WINDOW_SECS));
    const earliestStart = latestClosedStart - (numWindows - 1) * WINDOW_SECS;

    console.log(
      `Fetching up to ${numWindows} settled 5m windows (${opts.hours}h) for ${opts.assets.join(', ')} (concurrency=${opts.concurrency}, cache=${opts.useCache ? 'on' : 'off'})...`
    );
    console.log(`UTC range: ${toIso(earliestStart)} -> ${toIso(latestClosedStart + WINDOW_SECS)}`);

    // Fetch all assets' 1m spot candles in parallel.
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
    jobsTotal = jobs.length;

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

    contracts = results.map((r) => r.contract).filter(Boolean);
    cachedContracts = results.filter((r) => r.fromCache).length;
    const withTarget = contracts.filter((c) => c.targetUsd != null).length;
    const withHistory = contracts.filter((c) => c.points.length > 0).length;
    const elapsedSec = ((Date.now() - t0) / 1000).toFixed(1);

    console.log(
      `\nSettled 5m contracts: ${contracts.length}/${jobsTotal} (${cachedContracts} cached) | with strike: ${withTarget} | with price-history: ${withHistory} | elapsed: ${elapsedSec}s`
    );
  }

  if (contracts.length === 0) {
    console.log('No settled Polymarket US 5m contracts were returned.');
    return;
  }

  if (opts.optimize) {
    runOptimizer(contracts, spotByAsset, opts);
    return;
  }
  if (opts.compareTiers) {
    runTierComparison(contracts, spotByAsset);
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
