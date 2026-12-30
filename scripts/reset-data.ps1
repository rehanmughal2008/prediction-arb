# Reset all paper trading and research data sheets to zero entries while
# preserving current parameters and applying recommended data-collection settings
# (Arb running, 5m Bonding running with Early Tier ON, Arb take-profit OFF).
#
# Run this from C:\Users\rehan\Desktop\prediction-arb AFTER stopping prediction-arb:
#   powershell -ExecutionPolicy Bypass -File scripts\reset-data.ps1

$ErrorActionPreference = "Stop"
$root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
Set-Location $root

# 1. Verify paper-trades-v2.jsonl is not locked by a running scanner
$journalPath = Join-Path $root "paper-trades-v2.jsonl"
$starting = 10000000
$tpBps = 300
$bondPolicy = [ordered]@{
  kind = "bond_policy"
  enabled = $true
  window_secs = 60
  min_price = 900000
  max_price = 970000
  max_poly_alloc_pct = 25
  min_move_bps = 8
  early_tier_enabled = $true
}

if (Test-Path $journalPath) {
  try {
    $lines = Get-Content -Path $journalPath -ErrorAction Stop
  } catch {
    Write-Error "paper-trades-v2.jsonl is locked. Stop the running prediction-arb scanner first, then re-run this script."
    exit 1
  }
  foreach ($line in $lines) {
    if (-not $line.Trim()) { continue }
    $ev = $line | ConvertFrom-Json
    switch ($ev.kind) {
      "reset" { $starting = [int64]$ev.starting }
      "take_profit_policy" { $tpBps = [int64]$ev.bps }
      "bond_policy" {
        $bondPolicy.window_secs = [int64]$ev.window_secs
        $bondPolicy.min_price = [int64]$ev.min_price
        $bondPolicy.max_price = [int64]$ev.max_price
        $bondPolicy.max_poly_alloc_pct = [int64]$ev.max_poly_alloc_pct
        $bondPolicy.min_move_bps = [int64]$ev.min_move_bps
        $bondPolicy.early_tier_enabled = $true
        $bondPolicy.enabled = $true
      }
    }
  }
} elseif (Test-Path (Join-Path $root "dashboard-settings.json")) {
  $settings = Get-Content (Join-Path $root "dashboard-settings.json") -Raw | ConvertFrom-Json
  if ($settings.paper_usdc) {
    $starting = [int64]([Math]::Round([double]$settings.paper_usdc * 1000000))
  }
}

# 2. Archive existing data sheets & telemetry archives into a timestamped backup folder
$stamp = Get-Date -Format "yyyyMMdd-HHmmss"
$backupDir = Join-Path $root "backup-before-reset-$stamp"
$toMove = @(
  "paper-trades-v2.jsonl",
  "paper-bonds-v1.jsonl",
  "research-logs.db",
  "research-logs.db-wal",
  "research-logs.db-shm",
  "research-telemetry.jsonl",
  "btc-eth-15m-markets.csv",
  "btc-eth-15m-forward.csv",
  "btc-eth-15m-prices.csv"
)
$archives = Get-ChildItem -Path $root -Directory -Filter "history-archive-*" -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Name
$allItems = @($toMove) + @($archives) | Where-Object { Test-Path (Join-Path $root $_) }

if ($allItems.Count -gt 0) {
  New-Item -ItemType Directory -Path $backupDir | Out-Null
  foreach ($item in $allItems) {
    Move-Item -Path (Join-Path $root $item) -Destination (Join-Path $backupDir $item)
  }
  Write-Host "Backed up $($allItems.Count) old data item(s) to backup-before-reset-$stamp"
}

# 3. Write fresh zero-entry paper-trades-v2.jsonl with preserved parameters + recommended TP=off
$nowUnix = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
$events = @(
  ([ordered]@{ kind = "reset"; time = $nowUnix; starting = $starting } | ConvertTo-Json -Compress),
  ([ordered]@{ kind = "take_profit_policy"; enabled = $false; bps = $tpBps } | ConvertTo-Json -Compress),
  ([ordered]@{ kind = "arb_policy"; enabled = $true } | ConvertTo-Json -Compress),
  ($bondPolicy | ConvertTo-Json -Compress)
)
$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllText($journalPath, (($events -join "`n") + "`n"), $utf8NoBom)

Write-Host "Fresh zero-entry journal created:"
Write-Host ("  Starting balance: $" + ($starting / 1000000.0).ToString("F2"))
Write-Host ("  15m Arbitrage:    Running (Arb take-profit OFF; saved target " + ($tpBps / 100.0).ToString("F2") + "%)")
Write-Host ("  5m Bonding:       Running (Early tier ON, window " + $bondPolicy.window_secs + "s, " + ($bondPolicy.min_price / 10000.0) + "c-" + ($bondPolicy.max_price / 10000.0) + "c, min move " + ($bondPolicy.min_move_bps / 100.0) + "%, PM cap " + $bondPolicy.max_poly_alloc_pct + "%)")
