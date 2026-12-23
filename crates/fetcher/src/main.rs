use soltax_common::wallets::{addresses, load_wallets};
use soltax_common::{EnhancedTransaction, History, TRANSACTIONS_FILE};
use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::Path;
use std::time::Duration;
use tokio::time::sleep;

const HELIUS_BASE: &str = "https://api-mainnet.helius-rpc.com/v0/addresses";
const PAGE_LIMIT: u32 = 100;
const MAX_RETRIES: u32 = 5;
const PAGE_DELAY: Duration = Duration::from_millis(150);

/// Replace the file in one step, so an interrupted save keeps the previous history.
fn save(history: &History, path: &str) -> Result<(), Box<dyn std::error::Error>> {
    let dir = Path::new(path).parent().unwrap();
    fs::create_dir_all(dir)?;
    let partial = format!("{path}.partial");
    serde_json::to_writer_pretty(fs::File::create(&partial)?, history)?;
    fs::rename(partial, path)?;
    Ok(())
}

/// The request URL carries the API key; keep it out of error messages.
fn hide_url(e: reqwest::Error) -> reqwest::Error {
    e.without_url()
}

async fn fetch_page(
    client: &reqwest::Client,
    address: &str,
    api_key: &str,
    before_sig: Option<&str>,
) -> Result<Vec<EnhancedTransaction>, Box<dyn std::error::Error>> {
    // `balanceChanged` adds transfers that only touch the wallet's token accounts;
    // by default the API omits them, which would lose incoming tokens.
    // https://www.helius.dev/docs/enhanced-transactions/transaction-history
    let mut url = format!(
        "{}/{}/transactions?api-key={}&limit={}&token-accounts=balanceChanged",
        HELIUS_BASE, address, api_key, PAGE_LIMIT
    );
    if let Some(sig) = before_sig {
        url.push_str(&format!("&before-signature={}", sig));
    }

    for attempt in 0..MAX_RETRIES {
        let resp = client.get(&url).send().await.map_err(hide_url)?;
        let status = resp.status();

        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let backoff = Duration::from_secs(2u64.pow(attempt));
            eprintln!("rate limited, backing off {}s", backoff.as_secs());
            sleep(backoff).await;
            continue;
        }

        if status.is_server_error() {
            let backoff = Duration::from_secs(2u64.pow(attempt));
            eprintln!("server error {}, retrying in {}s", status, backoff.as_secs());
            sleep(backoff).await;
            continue;
        }

        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("API error {}: {}", status, body.replace(api_key, "<key>")).into());
        }

        let txs: Vec<EnhancedTransaction> = resp.json().await.map_err(hide_url)?;
        return Ok(txs);
    }

    Err("max retries exceeded".into())
}

/// Page through a wallet's whole history, newest first.
async fn fetch_history(
    client: &reqwest::Client,
    address: &str,
    api_key: &str,
) -> Result<Vec<EnhancedTransaction>, Box<dyn std::error::Error>> {
    let mut history: Vec<EnhancedTransaction> = Vec::new();
    loop {
        let before_sig = history.last().map(|tx| tx.signature.as_str());
        let page = fetch_page(client, address, api_key, before_sig).await?;
        if page.is_empty() {
            return Ok(history);
        }
        history.extend(page);
        eprintln!("  {} transactions", history.len());
        sleep(PAGE_DELAY).await;
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    dotenvy::dotenv().ok();

    let api_key = env::var("HELIUS_API_KEY").unwrap_or_default();
    if api_key.is_empty() {
        return Err("HELIUS_API_KEY must be set in .env".into());
    }
    let wallets = load_wallets()?;

    let client = reqwest::Client::new();
    let mut txs: Vec<EnhancedTransaction> = Vec::new();
    // A transfer between two listed wallets is in both histories.
    let mut seen: HashSet<String> = HashSet::new();
    for wallet in &wallets {
        eprintln!("fetching {} ({})", wallet.label, wallet.public_address);
        let history = fetch_history(&client, &wallet.public_address, &api_key).await?;
        txs.extend(history.into_iter().filter(|tx| seen.insert(tx.signature.clone())));
    }
    txs.sort_by_key(|tx| std::cmp::Reverse((tx.timestamp, tx.slot)));

    // Written only once every wallet succeeded, so a report never sees part of the portfolio.
    let history = History { wallets: addresses(&wallets), transactions: txs };
    save(&history, TRANSACTIONS_FILE)?;
    eprintln!(
        "saved {} transactions from {} wallets to {TRANSACTIONS_FILE}",
        history.transactions.len(),
        wallets.len()
    );

    Ok(())
}
