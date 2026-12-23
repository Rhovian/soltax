use soltax_common::{EnhancedTransaction, SOL_MINT, TaxEvent, TaxEventKind};
use crate::wrapped::WrappedSol;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

const YIELD_TOKENS_FILE: &str = "data/yield_tokens.json";
const NON_TAXABLE_SOURCES_FILE: &str = "data/non_taxable_sources.json";

fn load_string_list(path: &str) -> HashSet<String> {
    let p = Path::new(path);
    if !p.exists() {
        return HashSet::new();
    }
    let data = fs::read_to_string(p).unwrap_or_default();
    serde_json::from_str::<Vec<String>>(&data)
        .unwrap_or_default()
        .into_iter()
        .collect()
}

fn is_swap(tx: &EnhancedTransaction) -> bool {
    tx.tx_type.as_deref() == Some("SWAP")
}

const NON_TAXABLE_TX_TYPES: &[&str] = &[
    "FLASH_REPAY_RESERVE_LIQUIDITY",
    "REFRESH_OBLIGATION",
    "DEPOSIT",
    "WITHDRAW",
];

fn is_non_taxable_type(tx: &EnhancedTransaction) -> bool {
    tx.tx_type.as_deref().map(|t| NON_TAXABLE_TX_TYPES.contains(&t)).unwrap_or(false)
}

fn owned<'a>(wallets: &'a HashSet<String>, account: &Option<String>) -> Option<&'a str> {
    wallets.get(account.as_deref()?).map(String::as_str)
}

/// Extract tax-relevant events from a single transaction.
/// Only movements to/from the user's `wallets` matter; movements between two of
/// them become `Transfer` events.
pub fn extract(
    tx: &EnhancedTransaction,
    wallets: &HashSet<String>,
    yield_tokens: &HashSet<String>,
    non_taxable_sources: &HashSet<String>,
    wrapped: &WrappedSol,
) -> Vec<TaxEvent> {
    let ts = match tx.timestamp {
        Some(ts) => ts,
        None => {
            eprintln!("warning: transaction without timestamp ignored: {}", tx.signature);
            return vec![];
        }
    };
    let event = |kind, wallet: &str, mint: &str, amount| TaxEvent {
        timestamp: ts,
        signature: tx.signature.clone(),
        wallet: wallet.to_string(),
        to_wallet: None,
        kind,
        mint: mint.to_string(),
        amount,
    };
    let transfer = |from: &str, to: &str, mint: &str, amount| TaxEvent {
        to_wallet: Some(to.to_string()),
        ..event(TaxEventKind::Transfer, from, mint, amount)
    };
    let sol = |lamports: u64| lamports as f64 / 1_000_000_000.0;

    let mut events = Vec::new();

    let tx_is_swap = is_swap(tx);
    let source_is_non_taxable = tx.source.as_ref()
        .map(|s| non_taxable_sources.contains(s))
        .unwrap_or(false);

    // Native SOL (in, out) per wallet
    let mut sol_flow: BTreeMap<&str, (u64, u64)> = BTreeMap::new();
    for nt in &tx.native_transfers {
        let from_wrapped = wrapped.owner(&tx.signature, &nt.from_user_account);
        let to_wrapped = wrapped.owner(&tx.signature, &nt.to_user_account);
        if from_wrapped.is_some() && to_wrapped.is_some() {
            continue; // repeats the wrapped SOL transfer below
        }
        let from = owned(wallets, &nt.from_user_account).or(from_wrapped);
        let to = owned(wallets, &nt.to_user_account).or(to_wrapped);
        match (from, to) {
            (Some(from), Some(to)) if from == to => {}
            (Some(from), Some(to)) => events.push(transfer(from, to, SOL_MINT, sol(nt.amount))),
            (Some(from), None) => sol_flow.entry(from).or_default().1 += nt.amount,
            (None, Some(to)) => sol_flow.entry(to).or_default().0 += nt.amount,
            (None, None) => {}
        }
    }

    // Token (in, out) per wallet and mint — aggregated to avoid double-counting
    // when a swap routes through multiple pools
    let mut token_flow: BTreeMap<(&str, &str), (f64, f64)> = BTreeMap::new();
    for tt in &tx.token_transfers {
        let Some(mint) = tt.mint.as_deref() else { continue };
        if tt.token_amount <= 0.0 {
            continue;
        }
        let from = owned(wallets, &tt.from_user_account);
        let to = owned(wallets, &tt.to_user_account);
        let internal = from.is_some() && to.is_some();

        // Skip wrapped SOL token transfers — already counted via native transfers,
        // unless they carry lots between own wallets
        if mint == SOL_MINT {
            if !internal || from == to {
                continue;
            }
            // Both ends of a move are carried, or neither is
            if wrapped.owner(&tx.signature, &tt.from_token_account).is_none() {
                eprintln!(
                    "warning: {} wrapped SOL moved between your wallets could not be followed through its token \
                     accounts; wrapping counts as a sale and unwrapping as a purchase, check {}",
                    tt.token_amount, tx.signature
                );
                continue;
            }
        }
        let ignored = yield_tokens.contains(mint) || source_is_non_taxable;
        if ignored && !tx_is_swap && !internal {
            continue;
        }

        match (from, to) {
            (Some(from), Some(to)) if from == to => {}
            (Some(from), Some(to)) => events.push(transfer(from, to, mint, tt.token_amount)),
            (Some(from), None) => token_flow.entry((from, mint)).or_default().1 += tt.token_amount,
            (None, Some(to)) => token_flow.entry((to, mint)).or_default().0 += tt.token_amount,
            (None, None) => {}
        }
    }

    let fee_payer = owned(wallets, &tx.fee_payer);
    let fee_lamports = tx.fee.unwrap_or(0);
    let fee_event = fee_payer
        .filter(|_| fee_lamports > 0)
        .map(|payer| event(TaxEventKind::Fee, payer, SOL_MINT, sol(fee_lamports)));

    if is_non_taxable_type(tx) {
        if !events.is_empty() {
            events.extend(fee_event);
        }
        return events;
    }

    for (wallet, (sol_in, sol_out)) in sol_flow {
        // Fee is already included in sol_out (the fee payer sends lamports),
        // so subtract it here and record it separately below.
        let fee = if fee_payer == Some(wallet) { fee_lamports } else { 0 };
        let sol_out_ex_fee = sol_out.saturating_sub(fee);
        if sol_in > 0 {
            events.push(event(TaxEventKind::Acquisition, wallet, SOL_MINT, sol(sol_in)));
        }
        if sol_out_ex_fee > 0 {
            events.push(event(TaxEventKind::Disposal, wallet, SOL_MINT, sol(sol_out_ex_fee)));
        }
    }
    events.extend(fee_event);
    for ((wallet, mint), (token_in, token_out)) in token_flow {
        if token_in > 0.0 {
            events.push(event(TaxEventKind::Acquisition, wallet, mint, token_in));
        }
        if token_out > 0.0 {
            events.push(event(TaxEventKind::Disposal, wallet, mint, token_out));
        }
    }

    // Lots must exist before they move, and arrive before they are spent.
    events.sort_by_key(|e| match e.kind {
        TaxEventKind::Acquisition => 0,
        TaxEventKind::Transfer => 1,
        TaxEventKind::Disposal | TaxEventKind::Fee => 2,
    });
    events
}

/// Extract events from all transactions, sorted by timestamp ascending.
pub fn extract_all(txs: &[EnhancedTransaction], wallets: &HashSet<String>) -> Vec<TaxEvent> {
    let yield_tokens = load_string_list(YIELD_TOKENS_FILE);
    let non_taxable_sources = load_string_list(NON_TAXABLE_SOURCES_FILE);
    if !yield_tokens.is_empty() {
        eprintln!("{} yield tokens configured (deposit/withdraw ignored)", yield_tokens.len());
    }
    if !non_taxable_sources.is_empty() {
        eprintln!("{} non-taxable sources configured", non_taxable_sources.len());
    }
    // Transactions are stored newest first; reverse so same-second ones stay in chain order.
    let wrapped = WrappedSol::find(txs.iter().rev(), wallets);
    let mut events: Vec<TaxEvent> = txs.iter().rev()
        .flat_map(|tx| extract(tx, wallets, &yield_tokens, &non_taxable_sources, &wrapped))
        .collect();
    events.sort_by_key(|e| e.timestamp);
    events
}

#[cfg(test)]
mod tests {
    use super::*;
    use soltax_common::{NativeTransfer, TokenTransfer};

    fn wallets() -> HashSet<String> {
        HashSet::from(["wallet".into(), "cold".into()])
    }

    fn swap_tx() -> EnhancedTransaction {
        EnhancedTransaction {
            signature: "swap1".into(),
            timestamp: Some(1735700000),
            slot: None,
            description: String::new(),
            tx_type: Some("SWAP".into()),
            source: Some("JUPITER".into()),
            fee: Some(5000),
            fee_payer: Some("wallet".into()),
            native_transfers: vec![
                NativeTransfer {
                    from_user_account: Some("wallet".into()),
                    to_user_account: Some("pool".into()),
                    amount: 1_000_000_000,
                },
            ],
            token_transfers: vec![
                TokenTransfer {
                    from_user_account: Some("pool".into()),
                    to_user_account: Some("wallet".into()),
                    from_token_account: None,
                    to_token_account: None,
                    token_amount: 100.0,
                    mint: Some("USDC_MINT".into()),
                },
            ],
        }
    }

    #[test]
    fn swap_produces_acquisition_disposal_and_fee() {
        let yt = HashSet::new();
        let ns = HashSet::new();
        let events = extract(&swap_tx(), &wallets(), &yt, &ns, &WrappedSol::default());
        assert_eq!(events.len(), 3);

        let disposal = events.iter().find(|e| e.kind == TaxEventKind::Disposal).unwrap();
        assert_eq!(disposal.mint, SOL_MINT);
        assert!((disposal.amount - 0.999995).abs() < 0.000001);

        let acq = events.iter().find(|e| e.kind == TaxEventKind::Acquisition).unwrap();
        assert_eq!(acq.mint, "USDC_MINT");
        assert!((acq.amount - 100.0).abs() < 0.001);

        let fee = events.iter().find(|e| e.kind == TaxEventKind::Fee).unwrap();
        assert_eq!(fee.mint, SOL_MINT);
        assert!((fee.amount - 0.000005).abs() < 0.0000001);
    }

    #[test]
    fn yield_token_taxed_only_on_swap() {
        let yt = HashSet::from(["USDC_MINT".to_string()]);
        for (tx_type, taxed) in [("TRANSFER", false), ("SWAP", true)] {
            let mut tx = swap_tx();
            tx.tx_type = Some(tx_type.into());
            let events = extract(&tx, &wallets(), &yt, &HashSet::new(), &WrappedSol::default());
            assert_eq!(events.iter().any(|e| e.mint == "USDC_MINT"), taxed, "{tx_type}");
        }
    }

    #[test]
    fn move_between_own_wallets_is_a_transfer_even_when_type_is_non_taxable() {
        for tx_type in ["TRANSFER", "WITHDRAW"] {
            let mut tx = swap_tx();
            tx.tx_type = Some(tx_type.into());
            tx.native_transfers[0].to_user_account = Some("cold".into());
            tx.token_transfers[0].from_user_account = Some("cold".into());

            // The token is ignored for deposits, but its lots still have to move.
            let yt = HashSet::from(["USDC_MINT".to_string()]);
            let events = extract(&tx, &wallets(), &yt, &HashSet::new(), &WrappedSol::default());

            let moves: Vec<_> = events
                .iter()
                .map(|e| (e.kind, e.wallet.as_str(), e.to_wallet.as_deref(), e.mint.as_str(), e.amount))
                .collect();
            assert_eq!(moves, [
                (TaxEventKind::Transfer, "wallet", Some("cold"), SOL_MINT, 1.0),
                (TaxEventKind::Transfer, "cold", Some("wallet"), "USDC_MINT", 100.0),
                (TaxEventKind::Fee, "wallet", None, SOL_MINT, 0.000005),
            ], "{tx_type}");
        }
    }
}
