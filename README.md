<p align="center"><img src="docs/visuals/banner.svg" alt="Prediction Arb — cross-venue paper trading research" width="100%"></p>

<p align="center"><strong>Market microstructure · Cross-venue 15m arbitrage · 5m TWAP bonding · Portfolio simulation</strong></p>
<p align="center"><code>Rust</code> &nbsp; <code>v0.2.10</code> &nbsp; <code>BTC · ETH · SOL · HYPE</code> &nbsp; <code>15m Arb + 5m Bonding</code> &nbsp; <code>SQLite WAL</code> &nbsp; <code>Paper trading only</code></p>

## Overview

Prediction Arb is a local quantitative research platform for short-horizon cryptocurrency prediction markets across **Kalshi** (15-minute) and **Polymarket US** (5-minute and 15-minute). It combines fee-aware cross-venue arbitrage discovery, late-window 5-minute TWAP bonding, a unified paper portfolio, persistent SQLite/JSONL telemetry, and a zero-look-ahead historical backtester.

<p align="center"><img src="docs/visuals/architecture-dual-engine.svg" alt="Dual-engine architecture — 15m arbitrage and 5m TWAP bonding" width="100%"></p>

| Market research | Paper portfolio | Infrastructure |
| :--- | :--- | :--- |
| 4 24/7 crypto markets (BTC, ETH, SOL, HYPE) | Unified ledger for 15m Arb + 5m Bonds | Master scanner & per-strategy Start/Stop |
| Complementary pricing & depth-aware fees | Strategy filter & paginated trade history | Adaptive 5–10s polling & slug fallback |
| Exact CF Benchmarks RTI rule matching | Configurable arb TP & PM cash cap | Bundled SQLite WAL + rotating gzip logs |
| Offline 5m bonding & 15m arb TP backtesters | Active runtime clock & official settlement | Continuous paused 5m telemetry & API stats |

## Recent Updates & Research Findings

- **Dashboard Redesign & Layout Overhaul**: Rebuilt `src/dashboard.html` with an obsidian-ink dark theme, larger readable typography, streamlined copy, the 12-cell Paper Portfolio KPI grid moved into the pinned left sidebar, the 5-cell Starting Simulation summary in the main Paper Portfolio panel, and the take-profit toggle clarified as **Arb take-profit** (5m bonds always hold to settlement).
- **Master Scanner & Independent Strategy Controls**: Added a **Master scanner** Start/Stop control (`POST /api/scanner`) that pauses all market scanning, orderbook API calls, and new entries while keeping the dashboard live and letting open positions settle, alongside independent **15m Arbitrage** and **5m Bonding** Start/Stop toggles (`POST /api/strategies`, persisted via `arb_policy` and `bond_policy.enabled`).
- **Actual Simulation Runtime Tracking**: Added persisted `Event::Runtime { secs }` checkpoints in `paper-trades-v2.jsonl` (flushed every 60s and immediately on pause) so **Elapsed** tracks true active simulation runtime rather than wall-clock time since the first trade, freezing cleanly while the scanner is paused.
- **Continuous 5m Bonding Telemetry**: `scan_bonds` now logs full 5m orderbook/ask/depth and spot-price telemetry in read-only mode even when 5m Bonding is paused (`BOND_PAUSED`), and always fetches live spot prices so `spot_usd` and `spot_move_bps` are preserved for backtesting.
- **15m Arb Take-Profit Backtester & Safe Reset Script**: Added `scripts/backtest-arb-tp.cjs` (zero-dependency Node script sweeping take-profit `%` thresholds vs. hold-to-settlement across local telemetry, archives, and paper trades) and `scripts/reset-data.ps1` (backs up existing logs/archives to `backup-before-reset-<timestamp>` and starts clean zero-entry sheets while keeping starting balance and strategy settings).
- **Two-Tier 5-Minute TWAP Bonding (2-Tier E)**: Upgraded `src/bonding.rs` to a toggleable two-tier waterfall calibrated across **14 days / 14,592 settled 5m contracts**: **Tier 1 (`120s–61s`)** captures earlier `85c–93c` liquidity with per-asset floors (`BTC 15 / ETH 12 / SOL 12 / HYPE 29 bps`), falling through to **Tier 2 (`60s–5s`)** at `90c–97c` with an `8 bps` floor (`98.69%` 14-day survival, **3.1x** higher tight-book EV than 1-tier, `-$5.64` 1x MaxDD). Full derivations and 14-day tables are in [`docs/prediction-arb-research-paper.tex`](docs/prediction-arb-research-paper.tex).
- **Direct Polymarket US Slug Fallback & Partial-Catalog Retry**: Fixed rollover `MISSING_CATALOG` dropouts (up to 4m 35s on HYPE) by falling back to deterministic `GET /v1/market/slug/{slug}` lookups in `src/markets.rs` for both 15m and 5m markets, plus a 10-second retry in `src/main.rs` whenever fewer than 4 active 5m contracts are cached.
- **Dashboard Portfolio & Bonding Enhancements**: Added the **Early tier (120s–61s)** toggle, profit-colored available cash, per-venue `%` profit under Kalshi and Polymarket cash, green/red Win/Loss styling, and a unified Paper Trades **Strategy** filter (`Arbitrage` / `5m Bonding`), backed by 22 unit tests (`tests/dashboard-filters.test.cjs`).
- **15-Minute Arbitrage Execution Refinements**: Relaxed overly rigid recheck attrition by allowing quantity downsizing (`1..=max_qty`), 2-observation confirmation (`t=0` + `1s`), and a `$0.005/pair` safety reserve (`PAIR_RESERVE = 5_000`).
- **Fast Standalone Backtester & Optimizer**: Extended `scripts/backtest-bonds.cjs` (Node, zero dependencies, up to 30d/`720h`) with `--cache-only` (`0.06s` offline), `--optimize` (window × move × asset × session matrix), and `--compare-tiers` (1-tier vs. 2-tier head-to-head with fill-rate sensitivity).

<p align="center"><img src="docs/visuals/bonding-calibration-7d.svg" alt="7-day zero-look-ahead 5m bonding calibration — 60s TWAP vs 120s" width="100%"></p>

## Quick start

```powershell
# Build and launch the live scanner + local dashboard
cargo build --release --locked
cargo run --release -- --dashboard
```

Open **http://127.0.0.1:8788**. Use `cargo run --release -- --diagnose` for read-only live connectivity checks, or run the standalone backtesters and data-reset helper:

```powershell
# 14-day 1-tier vs 2-tier 5m bonding comparison (cached incrementally)
node scripts/backtest-bonds.cjs --hours=336 --compare-tiers

# Offline frequency & profitability optimizer on cached 5m contracts
node scripts/backtest-bonds.cjs --cache-only --optimize

# 15m arbitrage take-profit sweep vs hold-to-settlement (local telemetry + archives)
node scripts/backtest-arb-tp.cjs --days=30 --confirm-scans=2

# Back up existing logs/archives and reset all data sheets to zero entries (keeps settings)
.\scripts\reset-data.ps1
```

> [!IMPORTANT]
> Research and paper trading only. Simulated fills are not actual executions, and results do not establish real-world profitability.

## Technical documentation

A local Rust application for **paper trading only** using publicly available Kalshi and Polymarket US market data. No credentials, wallets, deposits, trading endpoints, or real orders. Nothing here establishes that a strategy is profitable.

## Launch on Windows

Stop any older dashboard (Ctrl+C), then run:

    cargo build --release --locked
    .\target\release\prediction-arb.exe --dashboard

Alternatively double-click `start.cmd` after building. The dashboard listens only on http://127.0.0.1:8788.

- --dashboard: scanner and dashboard (also the default with no arguments).
- --dashboard-only: display saved simulation without fetching books or settling positions.
- --diagnose: read-only live API/catalog/book checks, without creating research or paper logs.
- --diagnose-settlement KALSHI_TICKER POLYMARKET_SLUG: read-only test of both providers’ official binary settlement parsers on a finalized pair; prints unavailable or pending outcomes without modifying the ledger.
- --once: a single research scan; no priority sequence or paper fill.
- --watch: scanner without dashboard.
- --demo: synthetic math demonstration only.
- --help: command list.

## Scope and market review

- BTC, ETH, SOL, and HYPE current UTC-aligned 15-minute directional markets, up to 16 books (one Kalshi and up to three distinct Polymarket slugs per asset). Kalshi uses KXBTC15M, KXETH15M, KXSOL15M, and KXHYPE15M; Polymarket US uses a bounded catalog and targeted searches, retaining up to three genuine distinct slugs per asset so one 404 does not suppress other books. No guessed slugs or mismatched books.
- Exact asset, window and known equal USD price target are required before comparing routes. Matching targets alone do NOT prove equivalent settlement. Missing/mismatched data fails closed.
- Catalog refreshes on expiration and every 30 seconds (10 when assets/targets are missing). Books are requested concurrently with a 5-second normal target interval (adaptive liquidity backoff scoped to core BTC/ETH slots so thinner altcoin books do not slow core scans), skipped ticks instead of overlapping requests, 2-second local age limit, 750-ms inter-venue skew and Polymarket server-time check. Requests ask for uncached responses. Discovery and settlement metadata may have HTTP Age up to 120 seconds; Polymarket books may have Age up to 2 seconds only with a fresh exchange timestamp, and Kalshi books with positive Age are rejected. Requests retry once on transient failures or excessive cache age; Polymarket book retries use a unique query parameter to request a fresh cache key (provider support not guaranteed). The same strict cache-age and exchange-timestamp checks still apply; HTTP 429 triggers a shared venue cooldown. Set PRED_SCAN_SECS (3-60, default 5) to configure scan polling. Kalshi public REST does not document an exchange quote timestamp; local receipt checks do not establish quote age. Set PRED_REQUIRE_EXCHANGE_TIMESTAMP=1 to block paper entries when either exchange timestamp is missing.
- Unreviewed matches are **research diagnostics only**, never paper positions. To authorize a pair, inspect the full rules, price index, averaging period, ties, cancellation, payout and applicable fee terms; then populate the exact approval example shown in the dashboard. approved-pairs.json compares the full IDs, rules and closing times.
- Reusable template approvals must explicitly have schema_version: 3 and exact kalshi_template/poly_template text, from the dashboard or --diagnose. Only the machine-generated window/target metadata and exact timezone-validated Eastern boundary phrases are normalized; numeric settlement terms remain unchanged. Schema-1 hashes and schema-2 templates are ignored. Schema-3 BTC, ETH, SOL, and HYPE approvals are scoped to the exact supplied diagnostic rules and paper-only modeled fees; substantive rule changes require new review.
- Paper entries require a reviewed match, discovery plus fresh targeted confirmation and execution quotes at +1s and +2s on the same route and quantity, remaining window time of at least 60 seconds, adequate depth, and minimum $0.02 total net after modeled fees/reserve. Each quote must independently satisfy all entry checks, including venue cash. A paper fill is an assumption, not a real or guaranteed fill.
- The fee calculation uses fixed-point USD microdollars, whole-contract depth, modeled taker fees, and $0.01 per pair safety reserve charged as a conservative simulated cost. Verify fee schedules and approved venue multipliers before trusting estimates. No rebates or actual fees are claimed.
- Research direction comparisons use a hypothetical half-budget-per-venue allocation; actual paper entries use each venue's independently tracked available cash.

## Paper portfolio v2

The first launch creates paper-trades-v2.jsonl with the previously saved starting budget (default $10) split equally between the two virtual exchanges. The original paper-trades.jsonl remains untouched: its older positions and assumed gains are excluded from the v2 results because they cannot be verified.

- Each exchange has separate available cash. A position locks acquisition cost, fees and reserve independently for each venue; no virtual transfers, deposits or automatic rebalancing.
- Only one entry per asset/window/session. Positions not closed by the simulated take-profit rule stay locked until BOTH venues return verified binary settlement results. An independent settlement loop queries Kalshi market details (historical fallback on 404) and Polymarket US's documented market metadata and settlement endpoint. It waits for market closure before requesting Polymarket settlement; a missing result stays pending. PRED_SETTLEMENT_SECS configures polling (15-300, default 30). It rejects wrong IDs, non-final or non-binary results; unsupported, cancelled, missing and ambiguous outcomes remain pending indefinitely. There is no timed or assumed-payout fallback.
- A winning leg credits $1 per contract to its own venue. Both legs can lose or win if outcomes differ. The reported portfolio P&L reflects venue outcomes applied to **hypothetical** fills and modeled fees, not actual trading performance.
- Open positions use fresh complementary bids and estimated exit fees for displayed liquidation P&L. Stale or insufficient depth is unavailable. Take-profit defaults to 3% of committed capital (entry acquisition, modeled fees and reserve), configurable from the dashboard (0.01% to 100%, or disabled). Discovery plus two fresh targeted qualifying quotes are required, with full depth and nonnegative net proceeds on both legs before expiry. Simulated exits credit only venue-specific proceeds after modeled exit fees; the existing conservative reserve remains a cost. Early exits are journaled separately from venue settlements and prevent duplicate entry in the same asset/window. No partial fills or real orders. Total balance is book cost plus cash, not liquidation value.
- Entry estimates, pending settlement and realized simulated outcomes are shown separately. Win/loss and realized return use journaled early exits and confirmed venue-outcome records; the two sources have separate counts and net results. A losing or unresolved position is not replaced with a winning assumption.
- The v2 ledger uses exclusive file locking, strictly validated append-only records, durable writes, and deterministic replay. Start new simulation requires explicit UI confirmation, resets virtual balances and open positions, and keeps prior records in the journal. Do not run multiple versions simultaneously. Version 0.2.4 reads existing journals, but older versions cannot replay new take-profit events. Keep using the updated executable after its first exit or policy change.
- PRED_INPUT_USD sets a new journal starting balance only. PRED_AUTO_PAPER=0 pauses new paper entries while continuing research and result lookup. PRED_MIN_SECS_BEFORE_CLOSE sets a more conservative minimum (at least 60 seconds).

## Data and controls

`research-logs.db` (SQLite, WAL mode) stores quote estimates (`markets`), quote-survival research (`forward`), and top-of-book prices (`prices`, with chart breaks at market rollover and gaps). Archive research logs checkpoints and moves `research-logs.db` (plus any legacy CSV logs) and the current `research-telemetry.jsonl` to a dated history directory, leaving the portfolio and both paper journals intact. To start a completely clean test run from zero entries while keeping your current balance and strategy parameters, run `.\scripts\reset-data.ps1` (which moves all existing data files into a timestamped `backup-before-reset-*` folder first).

The live dashboard refreshes every 2 seconds and includes per-contract prices, depth-adjusted estimates, independent venue balances, active simulation runtime tracking, pending settlement, paper-trade history, and live **Master scanner**, **15m Arbitrage**, and **5m Bonding** Start/Stop controls. Pausing **5m Bonding** while the Master scanner is running continues logging read-only 5m orderbook and spot telemetry (`BOND_PAUSED`) for offline backtesting.

## Verification

    cargo fmt --check
    cargo test --locked
    cargo build --release --locked

Unit tests cover strict market filters, depth/fees, book identity, approval templates with numerical rule changes, settlement identity/finality, per-venue funding, stale marks, replay and history-archive isolation. Public data endpoints are subject to provider changes; use --diagnose before trusting current feeds. The simulation still cannot model actual execution, partial fills, queue priority, price impact, outages or transfer limitations.

Official API references:
- https://docs.kalshi.com/api-reference/market/get-market
- https://docs.kalshi.com/api-reference/market/get-markets
- https://docs.polymarket.us/api-reference/markets/get-market-by-slug
- https://docs.polymarket.us/api-reference/markets/get-market-settlement
- https://docs.polymarket.us/api-reference/markets/get-market-book


### v0.2.5 — scan reliability and telemetry
The scanner writes local, Git-ignored `research-telemetry.jsonl` (one JSON record per completed, failed or gracefully interrupted scan, plus settlement checks). It records expected BTC/ETH venue slots, contract phase, book errors, timestamps, request latency, entry decisions, forward checks, and full-size fee-adjusted paper exit marks. The dashboard shows sampled usable-book rates by venue and phase, rejection counts, and recent liquidation-equity drawdown from at most 240 scans. Missing marks are null, not zero; drawdown is an observed recent statistic, not a full-session maximum or guaranteed executable return. A bounded catalog refresh follows consecutive missing/stale books; freshness, rule matching, entry criteria and paper-only execution are unchanged. The telemetry is not retroactive, is included in the research archive as of v0.2.8, and is not committed. A hard process termination can lose the in-progress scan.

### Priority paper verification
The regular scan interval remains 5 seconds. When it discovers a fee-adjusted eligible entry or take-profit exit, a targeted sequence has priority over subsequent regular scans. It fetches both exact venue books concurrently at nominal +1 second (confirm) and +2 seconds (final simulated execution), with each stage bounded by its own one-second window. If a deadline, freshness, fee, full-size depth, review, venue cash, position identity or policy check fails, the candidate is discarded; there is no fallback to the older two-scan entry logic. Requests for identical market IDs are deduplicated within each stage. Entries precede exits when multiple candidates compete; each asset/window can only have one position, and venue settlement runs independently. The final quote must arrive and pass validation before the +3s deadline; this is not a hard-real-time execution guarantee. Each stage is recorded as a separate local telemetry event, while regular forward research continues to measure the subsequent scheduled scan separately. The dashboard displays recent priority counts and active stage. Paper-only; no real order placement, websocket execution or partial-fill simulation.

### Terminal display
The regular scanner prints compact UTC-stamped scan/portfolio summaries and priority-stage messages. Paper opens, take-profit closes and settlement outcomes appear in boxed blocks, with signed estimated or realized modeled profit. Supported interactive terminals receive ANSI colors; redirected output and terminals using the NO_COLOR environment variable remain plain text. No CSV or JSONL format is changed.

### One-sided books and adaptive polling
Structurally valid fresh books with one or both sides empty are liquidity observations, not HTTP/API failures. Each complementary cross-venue direction uses only its required asks, and early exits still require full-size opposite-side executable depth. Unavailable sides are blank in the existing price CSV columns and null on the dashboard; no prices are invented. Telemetry separates incomplete liquidity from missing catalog, request and timestamp failures. The two-sided book metric retains its historical definition.

Three consecutive completed regular scans containing at least one fresh one-sided or empty expected BTC/ETH venue slot switch the normal 5-second interval to 10 seconds. A fully fresh two-sided observation for all four slots restores the normal interval; unknown/API failures cannot confirm recovery or count as liquidity failures. A configured interval already at or above 10 seconds is never shortened by backoff. The targeted +1s/+2s priority sequence and independent settlement worker are unchanged. Regular marks are also sampled at the slower interval; the existing freshness TTL is not extended, so marks can become unavailable between scans. Existing paper journals and logs remain compatible.

### v0.2.8 - long-running stability
Dashboard research reads are incremental; the cache holds 1,000 recent estimates, one hour of observed prices, and aggregate forward counts. A fixed four-worker HTTP server with eight queued connections and non-overlapping browser polls bounds load. Research writes are batched after priority confirmation, without holding the paper-ledger lock. A Ctrl+C during confirmation cancels that confirmation and attempts to flush the accumulated research; a hard termination may still lose in-flight research. Journal writes remain synchronous and durable before simulated fills are reported.

Telemetry rotates at 25 MiB or 24 hours (on the next append); the closed file is moved into an ignored history archive. The system tar utility creates a verified tar.gz in the background; if unavailable or verification fails, the raw file remains. Archives are never automatically purged. Manual archival includes the active research logs and active telemetry, not the paper journal; no empty archive is created when there are no logs. The telemetry summary retains up to 240 recent scan records in memory during rotation and rebuilds from the active file on restart.

The API usage table reports actual public HTTP attempts per venue since process start, including retries and settlement lookups, failed attempts, 429s, cache rejections, attempt duration and sampled cooldown. The dashboard also reports active research log bytes and server preparation latency. Catalog refresh keeps unexpired contracts when discovery fails, without bypassing fresh book/target/approval checks. Route availability failures are tracked separately from book-fetch failures. Ledger commits no longer clone settled trades or balance history. Same-book Kalshi diagnostics use the highest reviewed matching fee multiplier, defaulting to 1.0x if no reviewed pair is available.

### v0.2.9 - SQLite research storage, Windows rotation fix, and 4-asset crypto coverage
Research quote estimates, top-of-book prices, and forward rechecks are now stored in a single bundled SQLite database (`research-logs.db`, WAL mode) with indexed tables (`markets`, `prices`, `forward`), replacing the three CSV logs for smaller disk footprint, instant indexed cold starts, and transactional batch inserts. Archiving runs `PRAGMA wal_checkpoint(TRUNCATE)` under `RESEARCH_IO` before moving the database and telemetry logs.

Telemetry age-based rotation now tracks the active file's start time in memory (resetting on rotation and archive epoch changes) so Windows NTFS file-system tunneling cannot cause repeated 5-second rotations after 24 hours. Compressed archive verification streams in 64 KiB chunks and cleans up `.part` files on failure. Dashboard polling queues one immediate follow-up refresh when a user action triggers a refresh during an in-flight poll.

Market coverage now expands from BTC and ETH to four verified 15-minute crypto markets by adding SOL (`KXSOL15M` / `SOLUSD_RTI`, 4-decimal rounding on both venues) and HYPE (`KXHYPE15M` / `HYPEUSD_RTI`, 4-decimal rounding on both venues). Global 5s→10s liquidity backoff remains scoped to core BTC/ETH slots so thinner altcoin orderbooks do not throttle core scans.