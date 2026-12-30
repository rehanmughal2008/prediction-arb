# Prediction Arb V1.6 — BTC and ETH 15-minute only
Read-only Rust research for Kalshi and Polymarket US. No order submissions, API keys, wallets or deposits. Paper fills and settlement are explicitly modeled, never real.

## Start
Stop any old dashboard with Ctrl+C, then run .\target\release\prediction-arb.exe --dashboard or double-click Start Dashboard.cmd. Local dashboard: http://127.0.0.1:8788.
Run .\target\release\prediction-arb.exe --diagnose to see available current-window catalogs, valid book depth, matched windows, and target mismatch warnings, without writing CSV.
Other flags: --once, --watch, --dashboard-only, --demo, --help.

## Strict scope and cadence
- Kalshi queries exactly KXBTC15M and KXETH15M public market series, validates market identity, binary/open status and current quarter-hour window.
- Polymarket US queries a bounded near-term market catalog, with two targeted BTC/ETH 15-minute searches as fallback; requires structured crypto asset symbol BTC or ETH, active/open status, 900-second aligned UTC start/end, directional contract type or explicit up/down question. Nonmatching metadata may be fetched but is never sent to order-book scanning. Missing or unrecognized terms fail closed.
- One current contract per asset per venue (maximum 4 books), requested in parallel every 5 seconds when available; reuse those snapshots for both cross-market directions, same-book diagnostics and forward rechecks.
- Refresh catalog every 30 seconds, every 10 seconds if missing assets or price targets, and at rollover/expiry. Slow calls can skip ticks; there is no overlap.
- Identical BTC/ETH asset, exact UTC window, and equal known USD price target are required for any cross-market model estimate. A candidate with missing or different target displays status only, never hypothetical guaranteed payout or profit. Different price-index sources, averaging conventions, tie treatment, cancellation and settlement rules can produce different results even when windows and targets match. Explicit manual approval with exact saved rule text still required; do not assume approval carries across windows.
- Quote depth, fixed-point calculations, whole-contract sizing, half-budget-per-venue cross allocation, modeled taker fees and 1 cent per-pair reserve, minimum reviewed net of 2 cents, freshness checks and rechecks remain enabled. Paper simulation is separate from real trading. No real profit is credited.
- Starting budget is preserved. New CSV files btc-eth-15m-markets.csv and btc-eth-15m-forward.csv isolate this strategy. Old history stays untouched; Clear CSV history archives only these two new files.
- Titles are visually clipped to fit; hover or keyboard focus shows the full recorded title in a popup; candidate review details retain full contract rules. New CSV rows no longer truncate event/route fields at 250 characters (existing CSV format still replaces commas/newlines with spaces).

References: https://docs.kalshi.com/api-reference/market/get-markets and https://docs.polymarket.us/api-reference/markets/get-markets and https://docs.polymarket.us/api-reference/search/search. Actual live availability of these contracts and exact metadata must be verified on your connection.

- V1.6 separates weighted-average YES and NO prices per contract from total combined cost, fees, reserve and estimated net. Both live directions and existing CSV history use the same breakdown; CSV schema and safeguards are unchanged.

## Paper simulation (V1.7)
- The first launch uses the previously saved simulation budget (default $10). Set a new starting balance using Start new simulation and confirm. This resets the active model session, including any open paper positions; prior events remain in the journal.
- A fresh, manually reviewed cross-venue match must pass existing target, window, direction, depth, timing, fees and reserve checks. Estimated net must be at least $0.02. Paper sizing is recomputed using available virtual cash. One trade per BTC or ETH window per session prevents repeated fills of the same quote. No same-venue or unreviewed estimates are executed.
- The model assumes both quoted legs fill simultaneously. The modeled acquisition, fees and reserve are deducted from available cash and held as position book value; no unrealized gain is counted. At window end + 60 seconds, the model assumes complementary settlement, credits $1 per pair, and counts net after all modeled costs. Actual settlement, fill probability, partial fills, platform-specific funding, and transfers are not verified or simulated; the pooled cash model may overstate returns.
- Balance = free cash + locked cost basis. Profit = balance minus starting balance; return = profit / starting balance * 100. Charts show book value and cumulative settled modeled return, not mark-to-market or real P&L.
- paper-trades.jsonl is a local append-only journal of resets, opens and modeled settlements. It is exclusive-locked by the running scanner and replayed at startup; corrupted records stop the simulation. Clear CSV history archives research logs only, not the paper journal. --dashboard-only displays saved state without starting scans or settling trades; resumed scanning processes due positions. PRED_INPUT_USD applies only when creating a new journal. Do not run two versions simultaneously.
- Manual approvals remain contract-specific; if no eligible reviewed pairs exist, trades and returns will remain at zero. Do not select unverified matches merely to cause trades.