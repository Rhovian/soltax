use soltax_common::wallets::{Wallet, addresses, load_wallets};
use soltax_common::{
    GainLoss, History, Lot, PriceMap, REPORT_YEAR_FILE, SOL_MINT, TRANSACTIONS_FILE, TaxEvent,
    TaxEventKind, gain_loss_file, is_sol_pegged, is_stablecoin, price_key, ts_from_civil, ts_to_date,
};
use soltax_tax::{events, fifo, filter};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;

const DEFAULT_YEAR: i64 = 2026;
const PRICES_FILE: &str = "data/prices.json";
const LOTS_FILE: &str = "data/initial_lots.json";
const TRACKED_FILE: &str = "data/tracked_tokens.json";
const MANUAL_GAINS_FILE: &str = "data/manual_gains.json";

/// Well-known tokens that are auto-marked as tracked.
const KNOWN_TOKENS: &[&str] = &[
    SOL_MINT,
    "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v", // USDC
    "USDSwr9ApdHk5bvJKMjzff41FfuX8bSxdKcR81vTwcA",  // USDS
    "mSoLzYCxHdYgdzU16g5QSh3i5K3z3KZK7ytfqcJm7So",  // mSOL
    "J1toso1uCk3RLmjorhTtrVwY9HJ7X8V9yYac6Y7kGCPn", // JitoSOL
    "JUPyiwrYJFskUPiHa7hkeR8VUtAeFoSYbKedZNsDvCN",  // JUP
    "MNDEFzGvMt87ueuHvVU9VcTqsAP5b3fTGPsHuuPA5ey",  // MNDE
    "DezXAZ8z7PnrnRJjz3wXBoRgixCa6xjnB7YaB1pPB263", // BONK
    "4k3Dyjzvzp8eMZWUXbBCjEvwSkkk59S5iCNLY3QrkX6R", // RAY
];

fn auto_fill_known_prices(prices: &mut PriceMap, needed: &HashSet<String>) {
    let mut stable_count = 0;
    let mut sol_pegged_count = 0;

    for key in needed {
        let (mint, date) = key.split_once(':').unwrap();
        let current = prices.get(key).copied().unwrap_or(0.0);
        if is_stablecoin(mint) && current == 0.0 {
            prices.insert(key.clone(), 1.0);
            stable_count += 1;
        }
        if is_sol_pegged(mint) && current == 0.0 {
            let sol_key = format!("{SOL_MINT}:{date}");
            if let Some(&sol_price) = prices.get(&sol_key) {
                prices.insert(key.clone(), sol_price);
                sol_pegged_count += 1;
            }
        }
    }
    if stable_count > 0 {
        eprintln!("auto-filled {stable_count} stablecoin prices at $1.00");
    }
    if sol_pegged_count > 0 {
        eprintln!("auto-filled {sol_pegged_count} SOL-pegged prices from SOL");
    }
}

/// Build or load tracked_tokens.json.
/// Returns the set of mints the user wants to track.
fn resolve_tracked_tokens(all_events: &[TaxEvent]) -> Option<HashSet<String>> {
    // Gather per-mint stats from events
    let mut mint_volume: HashMap<String, f64> = HashMap::new();
    let mut mint_event_count: HashMap<String, usize> = HashMap::new();
    for e in all_events {
        *mint_volume.entry(e.mint.clone()).or_default() += e.amount;
        *mint_event_count.entry(e.mint.clone()).or_default() += 1;
    }

    if Path::new(TRACKED_FILE).exists() {
        let data = fs::read_to_string(TRACKED_FILE).unwrap();
        let map: BTreeMap<String, bool> = serde_json::from_str(&data).unwrap();

        // Check for new mints not yet in the file
        let mut new_mints = Vec::new();
        for mint in mint_volume.keys() {
            if !map.contains_key(mint) {
                new_mints.push(mint.clone());
            }
        }
        if !new_mints.is_empty() {
            eprintln!(
                "{} new token(s) found not in {TRACKED_FILE} — re-run after updating:",
                new_mints.len()
            );
            let mut updated = map;
            for mint in &new_mints {
                let suggested = KNOWN_TOKENS.contains(&mint.as_str());
                eprintln!("  {mint} (volume: {:.4}, suggested: {suggested})", mint_volume[mint]);
                updated.insert(mint.clone(), suggested);
            }
            let json = serde_json::to_string_pretty(&updated).unwrap();
            fs::write(TRACKED_FILE, &json).unwrap();
            return None;
        }

        let tracked: HashSet<String> = map
            .into_iter()
            .filter(|(_, v)| *v)
            .map(|(k, _)| k)
            .collect();
        Some(tracked)
    } else {
        // Generate initial file with suggestions
        let mut map: BTreeMap<String, bool> = BTreeMap::new();
        let mut entries: Vec<(String, f64, usize)> = mint_volume
            .iter()
            .map(|(m, v)| (m.clone(), *v, *mint_event_count.get(m).unwrap_or(&0)))
            .collect();
        entries.sort_by(|a, b| b.2.cmp(&a.2).then(b.1.partial_cmp(&a.1).unwrap()));

        eprintln!("\ngenerated {TRACKED_FILE} — review and set tokens to true/false:");
        for (mint, vol, count) in &entries {
            let is_known = KNOWN_TOKENS.contains(&mint.as_str()) || is_stablecoin(mint);
            // Auto-track: known tokens or tokens with multiple events
            let suggested = is_known || *count > 2;
            map.insert(mint.clone(), suggested);
            let label = if suggested { "TRACK" } else { "skip " };
            eprintln!("  [{label}] {mint}  ({count} events, volume: {vol:.4})");
        }

        let json = serde_json::to_string_pretty(&map).unwrap();
        fs::write(TRACKED_FILE, &json).unwrap();
        eprintln!("\nedit {TRACKED_FILE} then re-run");
        None
    }
}

/// Rows in single-wallet files may omit `wallet`.
fn fill_wallet(wallet: &mut String, wallets: &[Wallet], file: &str) -> Result<(), String> {
    if wallet.is_empty() {
        let [only] = wallets else {
            return Err(format!("{file}: every row needs a wallet address"));
        };
        *wallet = only.public_address.clone();
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    dotenvy::dotenv().ok();

    let year: i64 = std::env::args()
        .nth(1)
        .map_or(DEFAULT_YEAR, |s| s.parse().expect("usage: soltax-report [year]"));
    let year_start = ts_from_civil(year, 1, 1);
    let year_end = ts_from_civil(year + 1, 1, 1);

    let output_events = format!("data/tax_events_{year}.json");
    let output_report = gain_loss_file(year);
    let output_remaining = format!("data/remaining_lots_{year}.json");

    let wallets = load_wallets()?;
    let owned = addresses(&wallets);

    let tx_data = fs::read_to_string(TRANSACTIONS_FILE)
        .map_err(|e| format!("{TRANSACTIONS_FILE}: {e}; run soltax-fetcher"))?;
    let history: History = serde_json::from_str(&tx_data)?;
    if history.wallets != owned {
        return Err(format!("{TRANSACTIONS_FILE} covers other wallets; re-run soltax-fetcher").into());
    }
    // Later activity must not change this year's report
    let mut txs = history.transactions;
    txs.retain(|tx| tx.timestamp.is_none_or(|ts| ts < year_end));
    eprintln!("loaded {} transactions for {} wallets", txs.len(), wallets.len());

    // Filter spam
    let filtered = filter::apply(txs, &owned);
    eprintln!("{} transactions after filtering", filtered.len());

    // Extract all events; earlier years only build up lots
    let all_events = events::extract_all(&filtered, &owned);
    eprintln!("{} tax events extracted", all_events.len());

    // Resolve tracked tokens (may generate file and exit)
    let tracked = match resolve_tracked_tokens(&all_events) {
        Some(t) => t,
        None => return Ok(()),
    };

    // Filter events to only tracked tokens
    let tracked_events: Vec<&TaxEvent> = all_events.iter().filter(|e| tracked.contains(&e.mint)).collect();
    eprintln!(
        "{} events for {} tracked tokens ({} skipped)",
        tracked_events.len(),
        tracked.len(),
        all_events.len() - tracked_events.len()
    );

    // Write filtered events for inspection
    let events_json = serde_json::to_string_pretty(&tracked_events).unwrap();
    fs::write(&output_events, &events_json).unwrap();

    // Collect needed prices (daily)
    let priced = || tracked_events.iter().filter(|e| e.kind != TaxEventKind::Transfer);
    let needed: HashSet<String> = priced()
        .map(|e| price_key(&e.mint, e.timestamp))
        .collect();

    // Load existing prices and auto-fill stablecoins
    let mut prices: PriceMap = if Path::new(PRICES_FILE).exists() {
        let data = fs::read_to_string(PRICES_FILE).unwrap();
        serde_json::from_str(&data).unwrap()
    } else {
        PriceMap::new()
    };
    auto_fill_known_prices(&mut prices, &needed);

    // Find missing prices
    let mut mint_dates: HashMap<String, HashSet<String>> = HashMap::new();
    let mut mint_volume: HashMap<String, f64> = HashMap::new();
    for event in priced() {
        let key = price_key(&event.mint, event.timestamp);
        // 0.0 is the placeholder written below, not a price
        if prices.get(&key).is_none_or(|p| *p <= 0.0) {
            mint_dates
                .entry(event.mint.clone())
                .or_default()
                .insert(ts_to_date(event.timestamp));
            *mint_volume.entry(event.mint.clone()).or_default() += event.amount;
        }
    }

    if !mint_dates.is_empty() {
        let total_missing: usize = mint_dates.values().map(|d| d.len()).sum();
        eprintln!(
            "\n{total_missing} daily prices still needed across {} tokens:",
            mint_dates.len()
        );

        let mut sorted: Vec<_> = mint_dates.iter().collect();
        sorted.sort_by(|a, b| b.1.len().cmp(&a.1.len()));

        for (mint, dates) in &sorted {
            let vol = mint_volume.get(*mint).unwrap_or(&0.0);
            eprintln!("  {mint}  ({} days, volume: {vol:.4})", dates.len());
        }

        // Merge into prices file
        let mut template: BTreeMap<String, f64> =
            prices.iter().map(|(k, v)| (k.clone(), *v)).collect();
        for (mint, dates) in &mint_dates {
            for date in dates {
                let key = format!("{mint}:{date}");
                template.entry(key).or_insert(0.0);
            }
        }
        let json = serde_json::to_string_pretty(&template).unwrap();
        fs::write(PRICES_FILE, &json).unwrap();
        return Err(format!(
            "no report written: run soltax-prices or fill in the 0.0 entries in {PRICES_FILE}, then re-run"
        ).into());
    }

    eprintln!("all prices available");

    // Load initial lots
    let mut initial_lots: Vec<Lot> = if Path::new(LOTS_FILE).exists() {
        let data = fs::read_to_string(LOTS_FILE).unwrap();
        serde_json::from_str(&data).unwrap()
    } else {
        eprintln!("no {} found, starting with empty lots", LOTS_FILE);
        Vec::new()
    };
    for lot in &mut initial_lots {
        fill_wallet(&mut lot.wallet, &wallets, LOTS_FILE)?;
        if !owned.contains(&lot.wallet) {
            return Err(format!("{LOTS_FILE}: unknown wallet {}", lot.wallet).into());
        }
    }
    if !initial_lots.is_empty() {
        eprintln!(
            "warning: {} initial lots added on top of the fetched history; any whose receipt is in it count twice",
            initial_lots.len()
        );
    }

    // Run FIFO — need owned events
    let owned_events: Vec<TaxEvent> = tracked_events.into_iter().cloned().collect();
    let mut engine = fifo::FifoEngine::new(initial_lots);
    engine.process(&owned_events, &prices, Some(year_start));

    if !engine.missing_prices.is_empty() {
        eprintln!(
            "warning: {} events skipped due to missing prices",
            engine.missing_prices.len()
        );
    }

    for t in &engine.unsourced_transfers {
        eprintln!(
            "warning: {} {} moved out of {} without cost basis ({})",
            t.amount, t.mint, t.wallet, t.signature
        );
    }

    // Get remaining lots before moving results
    let remaining_lots = engine.remaining_lots();

    // Merge manual gains
    let mut all_results = engine.results;
    if Path::new(MANUAL_GAINS_FILE).exists() {
        let data = fs::read_to_string(MANUAL_GAINS_FILE).unwrap();
        let mut manual: Vec<GainLoss> = serde_json::from_str(&data).unwrap();
        manual.retain(|gl| (year_start..year_end).contains(&gl.timestamp));
        for gl in &mut manual {
            fill_wallet(&mut gl.wallet, &wallets, MANUAL_GAINS_FILE)?;
        }
        eprintln!("{} manual gain/loss entries for {year}", manual.len());
        all_results.extend(manual);
    }

    // Write results
    let report = serde_json::to_string_pretty(&all_results).unwrap();
    fs::write(&output_report, &report).unwrap();
    eprintln!(
        "wrote {} gain/loss records to {output_report}",
        all_results.len()
    );

    let remaining = serde_json::to_string_pretty(&remaining_lots).unwrap();
    fs::write(&output_remaining, &remaining).unwrap();

    // (records, units, proceeds) without cost basis, however small
    let mut uncovered: BTreeMap<(&str, &str), (usize, f64, f64)> = BTreeMap::new();
    for gl in all_results.iter().filter(|gl| gl.uncovered_amount > 0.0) {
        let entry = uncovered.entry((&gl.wallet, &gl.mint)).or_default();
        entry.0 += 1;
        entry.1 += gl.uncovered_amount;
        entry.2 += gl.uncovered_amount / gl.amount * gl.proceeds_usd;
    }
    for ((wallet, mint), (count, amount, proceeds)) in uncovered {
        eprintln!(
            "warning: {count} sales from {wallet} include {amount} {mint} (${proceeds:.4}) without cost basis, counted as all gain"
        );
    }
    eprintln!("assumed: tokens from outside wallets cost their market value on arrival;");
    eprintln!("         tokens sent to outside wallets were sold at market value");

    // Summary (from all results including manual)
    let summary = fifo::TaxSummary::of(&all_results);
    eprintln!("\n=== {year} Tax Summary ===");
    eprintln!("Short-term gains:  ${:.2}", summary.short_term_gain);
    eprintln!("Short-term losses: ${:.2}", summary.short_term_loss);
    eprintln!("Long-term gains:   ${:.2}", summary.long_term_gain);
    eprintln!("Long-term losses:  ${:.2}", summary.long_term_loss);
    eprintln!("Net:               ${:.2}", summary.net);
    for w in &wallets {
        let own = all_results.iter().filter(|gl| gl.wallet == w.public_address);
        eprintln!("  {}: ${:.2}", w.label, fifo::TaxSummary::of(own).net);
    }

    // Export Form 8949 CSV for TurboTax
    let csv_path = format!("data/form_8949_{year}.csv");
    let mut csv = String::new();
    csv.push_str("Description,Date Acquired,Date Sold,Proceeds,Cost Basis,Gain or Loss,Term\n");

    let mut sorted_results = all_results.clone();
    sorted_results.sort_by_key(|r| r.timestamp);

    for gl in &sorted_results {
        if gl.gain_loss_usd.abs() < 0.01 {
            continue;
        }
        let date_sold = ts_to_date(gl.timestamp);
        let date_acquired = if gl.cost_basis_usd == 0.0 && gl.holding_period == soltax_common::HoldingPeriod::LongTerm {
            "Various".to_string()
        } else {
            // Find the lot acquisition date from initial lots or use "Various"
            "Various".to_string()
        };
        let term = match gl.holding_period {
            soltax_common::HoldingPeriod::ShortTerm => "Short",
            soltax_common::HoldingPeriod::LongTerm => "Long",
        };
        let mint_short = if gl.mint.len() > 8 {
            format!("{}..{}", &gl.mint[..4], &gl.mint[gl.mint.len()-4..])
        } else {
            gl.mint.clone()
        };
        let label = wallets
            .iter()
            .find(|w| w.public_address == gl.wallet)
            .map_or(gl.wallet.as_str(), |w| w.label.as_str())
            .replace('"', "\"\"");
        let desc = format!("{:.4} {} ({}) {label}", gl.amount, mint_short, gl.signature.get(..8).unwrap_or(&gl.signature));
        csv.push_str(&format!(
            "\"{}\",{},{},{:.2},{:.2},{:.2},{}\n",
            desc, date_acquired, date_sold, gl.proceeds_usd, gl.cost_basis_usd, gl.gain_loss_usd, term
        ));
    }

    fs::write(&csv_path, &csv).unwrap();
    eprintln!("wrote Form 8949 CSV to {csv_path}");

    fs::write(REPORT_YEAR_FILE, year.to_string())?;
    Ok(())
}
