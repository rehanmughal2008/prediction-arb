<p align="center"><img src="docs/visuals/banner.svg" alt="Prediction Arb — Kalshi and Polymarket US paper trading research" width="100%"></p>

# Prediction Arb

**How often can you still get the price you saw a second ago?** This Rust simulator watches BTC, ETH, SOL and HYPE prediction markets on Kalshi and Polymarket US. It uses public market data and virtual balances. It never sends real orders.

[Read the plain-language research paper (LaTeX)](docs/prediction-arb-research-paper.tex) · [Run locally](#run-locally) · [Reproduce the research](#reproduce-the-research)

## One opportunity, three price checks

On December 30, 2026, a SOL pair initially looked profitable. Here is what the simulator saw when it went back to the books.

| Observation | Matched pairs | Estimated net across the order |
| --- | ---: | ---: |
| Discovery | 16 | +2.2¢ |
| First confirmation, about 1.2 seconds later | 1 | −4.8¢ |
| Next regular scan, about 5 seconds after discovery | 16 | −48.8¢ |

The confirmation tried smaller sizes. Even its best remaining choice lost money on paper, so the simulator skipped the trade. The last row is a separate research check at the original size. **No money was lost on this example.**

## Two strategies, different risks

| | Cross-venue arbitrage | Late-window buying (“bonding”) |
| --- | --- | --- |
| Question | Can opposite outcomes cost less than their combined expected payout? | Is the leading side still worth buying close to settlement? |
| Markets | Matching 15-minute contracts on both venues | 5- and 15-minute Polymarket US contracts |
| Entry | Match rules, time, target and direction. Price the available quantity after fees and a reserve. | Check the remaining time, price band, underlying move and available Polymarket cash. |
| Exit | Hold to official results or simulate selling both legs when net proceeds meet the target. | Hold to the official result. |
| Main risk | One leg fills and the hedge disappears, or the venues resolve differently. | A late reversal can erase many small wins. |

Same-venue comparisons are research diagnostics. The cross-venue strategy requires a reviewed pair. Both strategies draw on the same paper portfolio, with cash tracked separately at each venue.

## What the tests showed

**Historical direction.** In the earlier 14-day study, 14,592 five-minute contracts had sufficient spot-price data. Among signals selected by the final-minute rule, 99.49% finished on the predicted side. The two-tier rule selected more signals, with 98.69% finishing on the predicted side. Historical order books were unavailable. Those percentages measure direction, and say nothing about whether the quoted entry price was available.

**Execution checks.** In 99 completed scans from 19:55:06 to 20:03:55 UTC on December 30, all seven cross-venue candidates fell below the minimum net profit at the first recheck. No candidate reached the simulated fill. HYPE had 128 usable venue observations out of 198, compared with 180 for BTC. One-sided books, stale quotes and missing contracts all reduced coverage.

**What changed.** The revised experiment checks prices at +1 and +2 seconds, then samples both venues again after a simulated delay. It records partial fills, attempts to sell excess contracts and carries unsold exposure to settlement. The dashboard withholds total open profit when any position lacks a fresh exit price.

> **Which version am I running?** The published code at [`c9ef1dc`](https://github.com/rehanmughal2008/prediction-arb/commit/c9ef1dca074a684ba7264d11259c9c1634300db7) uses one targeted recheck and assumes paired fills. The revised execution experiment above was run locally. Check for `src/execution.rs` before using the latency and slippage settings in the paper.

## Run locally

Use a current stable Rust toolchain with Cargo and a C compiler for bundled SQLite. On Windows, install the Visual Studio C++ build tools. Run these commands from the repository root.

```powershell
cargo run --release --locked -- --diagnose
cargo run --release --locked -- --dashboard
```

Open [the local dashboard](http://127.0.0.1:8788). Use `--dashboard-only` to inspect saved history without starting a new scan. Stop the running instance with **Ctrl+C** before switching modes. Use `--demo` for a synthetic example.

- **Review markets first.** Check the settlement source, comparison rule, rounding, time window and fee assumptions before approving a pair. A matching title alone is insufficient.
- **Preserve a run.** Restart in the same folder to reload the paper journal. Starting a new simulation resets the active portfolio. Back up the journal before changing versions.
- **Read the dashboard.** Cash excludes committed funds. A projected payout assumes a particular outcome. A current exit estimate depends on available bids. Realized profit comes from completed sales or final results.
- **Keep research local.** The paper journal is `paper-trades-v2.jsonl`. SQLite stores prices, estimates and forward checks in `research-logs.db`. Scan details go to `research-telemetry.jsonl` and rotated archives. Keep these files, settings and credentials out of commits.

## Reproduce the research

The Node.js scripts answer different questions. The historical comparison needs market data or a populated local cache. The exit study needs your own paper history and telemetry.

```powershell
# Compare early and late signals over a rolling 14-day window
node scripts/backtest-bonds.cjs --hours=336 --compare-tiers

# Explore thresholds against the cached sample
node scripts/backtest-bonds.cjs --cache-only --optimize

# Compare take-profit targets against holding to settlement
node scripts/backtest-arb-tp.cjs --days=30 --confirm-scans=2
```

A rolling window changes with the run date. Two regular scans also differ from the one-second confirmation sequence. Compare backtest results with the complete ledger, including failed hedges, transfer fees and trades that could not be priced.

### Development checks

```powershell
cargo fmt --check
cargo test --locked
node --test tests/dashboard-filters.test.cjs
cargo build --release --locked
```

### Execution simulation settings

| Environment variable | Default | Meaning |
| --- | --- | --- |
| `PRED_LATENCY_MS` | `250` | Additional delay before the IOC fill sample (`0`–`2000` ms) |
| `PRED_SLIP_MICRO` | `1000` | Adverse price shift in microdollars per contract per leg (`0`–`50000`) |
| `PRED_REQUIRE_EXCHANGE_TIMESTAMP` | `0` | Set to `1` to reject missing exchange timestamps, including Kalshi REST books |

The [research paper](docs/prediction-arb-research-paper.tex) explains the rule changes, the trade-offs behind the two entry windows and the measurements still needed before drawing conclusions about profitability.
