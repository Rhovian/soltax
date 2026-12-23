# soltax

Solana FIFO tax calculator. Fetches transactions via Helius, prices via DeFiLlama, and computes gain/loss per token.
Treats all your wallets as one portfolio with separate cost basis per wallet.

## Setup

```
cp .env.example .env
# fill in HELIUS_API_KEY
```

List every wallet you own in `data/wallets.csv`, one row each:

```csv
label,public_address,owner_group
main,<address>,me
cold,<address>,me
```

For a single wallet, skip the file and set `WALLET_ADDRESS` in `.env` instead.

Include inactive and empty wallets. All rows must share one `owner_group`: moves between listed wallets are untaxed and carry their cost basis and acquisition date along.

## Usage

### 1. Fetch transactions

```
cargo run -p soltax-fetcher
```

Writes the full history of every wallet to `data/transactions.json`, so cost basis is rebuilt from the first transaction. Each run replaces the file with a complete refresh. Re-run after changing the wallet list; the report refuses a history fetched for other wallets.

### 2. Generate tax report

```
cargo run --bin soltax-report -- 2026
```

The year defaults to 2026. First run generates `data/tracked_tokens.json` — set tokens to `true`/`false` and re-run. Stablecoins and SOL-pegged tokens are auto-priced.

Earlier years only build up cost basis; gains cover the chosen year.

### 3. Fetch missing prices

```
cargo run --bin soltax-prices
```

Fills `data/prices.json` from DeFiLlama (free, no key needed). Remaining gaps need manual entry: no report is written while a needed price is `0.0`.

### 4. Add off-chain cost basis

Edit `data/initial_lots.json` with `wallet` (address), `mint`, `amount`, `costBasisUsd` and `acquiredAt` (unix timestamp) for holdings that never arrive in the fetched history. `wallet` is optional with a single wallet.

Do not add a lot for tokens whose arrival is in the history: they already count, so the lot would count them twice.

#### Outside deposits and sends

A transaction does not say why tokens moved, so the report assumes:

- Tokens arriving from an unlisted address, such as an exchange, cost their market value on arrival. The real purchase price and date are not known.
- Tokens sent to an unlisted address were sold at market value, including deposits to your own exchange account.

List every wallet you own, and check these transactions before filing. Replacing the basis of a receipt is not supported.

#### Wrapped SOL between your wallets

A direct transfer carries cost basis like any other move, provided only your listed wallets touched the wrapped SOL accounts from funding to emptying. Otherwise, for example after a swap from the same account, the report warns with the signature, counts wrapping as a sale and unwrapping as a purchase, and carries no basis. Review those transactions by hand.

### 5. Exclude specific transactions

Add signatures to `data/excluded_signatures.json`:

```json
["4tkGpv...", "abc123..."]
```

### 6. Re-run report

```
cargo run --bin soltax-report -- 2026
```

Outputs `gain_loss_<year>.json`, `remaining_lots_<year>.json`, `tax_events_<year>.json` and `form_8949_<year>.csv` in `data/`, and a terminal summary. Reports for other years are left alone.

Rows in `data/manual_gains.json` are included when their `timestamp` falls in the chosen year; with several wallets each row needs a `wallet`.

### 7. View in browser

```
cd crates/app && trunk serve --open
```

Needs the `wasm32-unknown-unknown` target in the active Rust toolchain.

Opens the year of the latest report. Tax Report tab shows per-token breakdown with drill-down. Yellow rows = some or all cost basis missing.

## Project structure

```
crates/
  common/    shared types
  fetcher/   Helius transaction fetcher
  tax/       filter, event extraction, FIFO engine, CLI tools
  app/       Leptos CSR frontend
data/        transactions, prices, lots, reports (gitignored)
```
