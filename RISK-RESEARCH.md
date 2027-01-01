# Paper simulator risk experiment

Run the updated executable from the existing project directory to keep the paper journal. No conversion or reset is needed. New decisions differ from older runs. Use the first scan containing trade_prints as the start of this experiment.

## Entry assumptions

- Directional bonding and lead positions have a 2% equity cap per order including entry fees, alongside venue budgets. Multiple positions can lose more than 2% together. HYPE generates research observations only. Existing positions still use normal exits and official settlement.
- Directional entries require recent spot data and use the stricter arbitrage book clock. Kalshi without a source timestamp still depends on local receipt time unless strict exchange timestamps are enabled. Missing Polymarket timestamps no longer get a local substitute.
- Bonding uses a text hint for 60-second averaging. This is not a formal review of the settlement rules. For elapsed seconds in the last minute, use the most recent Coinbase observation in or before each second, up to two seconds old. Project the rest at current spot. Reject gaps. Coinbase can diverge from the official index.
- The stress score subtracts 3 basis points from the directional move, scales by realized volatility with at least 15 seconds of uncertainty, then uses a logistic curve capped at 98%. Require a further 3 cents above fees and stressed full-size limit cost per contract. These are experimental assumptions. Partial fills and rounded fees can produce a different edge. No score changes an official outcome.
- Arbitrage keeps the 1.5x depth buffer even at one contract. The joint price cushion retains the larger of 10 cents total and 1 cent per contract in the full-fill model. Partial fills, hedge failures and venue disagreement can still cause losses.
- Background metadata and settlement requests share three slots per venue per API instance. Missing non-quote URLs are remembered for five seconds. Execution books bypass both mechanisms. HTTP errors can still occur.

## Measurements

Scan telemetry includes trade_prints with public messages from subscribed markets and a dropped count for the 512-event queue. Disconnects and subscription errors can cause additional gaps. Prints are observational and do not prove a fill. Compare book timestamps, observed prints and delayed fill outcomes before adjusting execution assumptions.

Use Node to score completed logs. Include archived files for the same dates as the scans. The script accepts individual JSONL, gzip and single-file tar.gz paths. For example, from PowerShell after stopping the simulator, run

    node scripts/score-risk.cjs research-telemetry.jsonl random-open-shadow.jsonl

Add random-open-shadow-history.jsonl.gz and numbered history scan archives to cover longer runs. Only markets with an official shadow outcome receive labels. A missing label stays unresolved. The 1h markets have no automatic labels from the 5m/15m shadow logger.

The baseline uses the first qualifying sized bond quote per market before the stress filter. The filtered group uses the first discovery. Lead thresholds of 6, 8, 10 and 12 bps are independent comparisons. Results assume quoted cost plus fees and holding to settlement. They omit actual execution delays and early exits. The groups overlap and must never be summed or treated as account profit.

The offline scorer fits score bins only on already known outcomes before a chronological 70/30 split. It requires at least 50 training and 20 validation examples. Lower Brier scores mean better probability forecasts. Compare against the training win rate baseline. The fitted model never places orders. Correlated markets and selection bias limit interpretation.
