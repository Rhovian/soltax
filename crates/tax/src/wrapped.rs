//! Wrapped SOL sent directly between two of the user's wallets.
//!
//! Wrapping normally shows up as SOL leaving the wallet and unwrapping as SOL
//! arriving. For wrapped SOL that moved between own wallets, that would sell the
//! lots and buy them back. Here such token accounts are followed from empty to
//! empty: if nothing but own wallets touched them, they stand for their owner, so
//! wrapping and unwrapping are no events and the move carries the lots once.

use soltax_common::{EnhancedTransaction, SOL_MINT};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Default)]
pub struct WrappedSol<'a> {
    /// Token account -> owning wallet, for accounts in a move between own wallets
    owners: HashMap<&'a str, &'a str>,
    /// (signature, token account) where the account stands for its owner
    carried: HashSet<(&'a str, &'a str)>,
}

impl<'a> WrappedSol<'a> {
    /// `txs` must be in chain order.
    pub fn find(
        txs: impl Iterator<Item = &'a EnhancedTransaction> + Clone,
        wallets: &HashSet<String>,
    ) -> Self {
        let is_own = |account: Option<&str>| account.is_some_and(|a| wallets.contains(a));
        let mut owners = HashMap::new();
        for tt in txs.clone().flat_map(|tx| &tx.token_transfers) {
            let (from, to) = (tt.from_user_account.as_deref(), tt.to_user_account.as_deref());
            if tt.mint.as_deref() == Some(SOL_MINT) && from != to && is_own(from) && is_own(to) {
                owners.extend(tt.from_token_account.as_deref().zip(from));
                owners.extend(tt.to_token_account.as_deref().zip(to));
            }
        }

        // A span is one account's activity from empty to empty.
        let mut clean: Vec<bool> = Vec::new();
        let mut links: Vec<(usize, usize)> = Vec::new();
        let mut open: HashMap<&str, (usize, i64)> = HashMap::new();
        let mut span_of: HashMap<(&str, &str), usize> = HashMap::new();
        for tx in txs {
            // (from account, to account, lamports, only own wallets involved)
            let mut legs = Vec::new();
            for nt in &tx.native_transfers {
                let (from, to) = (nt.from_user_account.as_deref(), nt.to_user_account.as_deref());
                let is_account = |a: Option<&str>| a.is_some_and(|a| owners.contains_key(a));
                // Lamports between two token accounts repeat the token transfer
                if !(is_account(from) && is_account(to)) {
                    let known = |a| is_own(a) || is_account(a);
                    legs.push((from, to, nt.amount as i64, known(from) && known(to)));
                }
            }
            let mut moves = Vec::new();
            for tt in tx.token_transfers.iter().filter(|tt| tt.mint.as_deref() == Some(SOL_MINT)) {
                let (from, to) = (tt.from_token_account.as_deref(), tt.to_token_account.as_deref());
                let lamports = (tt.token_amount * 1e9).round() as i64;
                let own = from.zip(to).filter(|(f, t)| owners.contains_key(f) && owners.contains_key(t));
                moves.extend(own);
                // The same amount sent wallet to wallet may be this transfer listed twice
                let repeated = tx.native_transfers.iter().any(|nt| {
                    nt.amount as i64 == lamports
                        && nt.from_user_account == tt.from_user_account
                        && nt.to_user_account == tt.to_user_account
                });
                legs.push((from, to, lamports, own.is_some() && !repeated));
            }

            let mut touched: BTreeMap<&str, (i64, bool)> = BTreeMap::new();
            for (from, to, lamports, own) in legs {
                for (account, change) in [(from, -lamports), (to, lamports)] {
                    if let Some(account) = account.filter(|a| owners.contains_key(a)) {
                        let entry = touched.entry(account).or_insert((0, true));
                        entry.0 += change;
                        entry.1 &= own;
                    }
                }
            }
            for (account, (change, own)) in touched {
                let (span, balance) = open.entry(account).or_insert_with(|| {
                    clean.push(true);
                    (clean.len() - 1, 0)
                });
                *balance += change;
                // Below zero: some funding is missing from the history
                clean[*span] &= own && *balance >= 0;
                span_of.insert((&tx.signature, account), *span);
                if *balance == 0 {
                    open.remove(account);
                }
            }
            links.extend(moves.iter().map(|(f, t)| {
                (span_of[&(tx.signature.as_str(), *f)], span_of[&(tx.signature.as_str(), *t)])
            }));
        }

        // Both ends of a move must be treated alike, or its lots count twice.
        while let Some(&(a, b)) = links.iter().find(|(a, b)| clean[*a] != clean[*b]) {
            (clean[a], clean[b]) = (false, false);
        }
        let moved: HashSet<usize> = links.iter().flat_map(|(a, b)| [*a, *b]).collect();
        let carried = span_of
            .into_iter()
            .filter(|(_, span)| clean[*span] && moved.contains(span))
            .map(|(key, _)| key)
            .collect();
        Self { owners, carried }
    }

    /// The wallet `account` stands for in this transaction, if it does.
    pub fn owner(&self, signature: &str, account: &Option<String>) -> Option<&'a str> {
        let account = account.as_deref()?;
        self.carried.contains(&(signature, account)).then(|| self.owners[account])
    }
}

#[cfg(test)]
mod tests {
    use crate::events::extract_all;
    use soltax_common::{EnhancedTransaction, TaxEventKind::*};
    use std::collections::HashSet;

    #[test]
    fn direct_move_is_carried_once_and_anything_else_keeps_the_old_treatment() {
        // Accounts: A and B are wallets, a and b their wrapped SOL accounts.
        let tx = |n: i64, native: &[(&str, &str, u64)], wrapped: &[(&str, &str, f64)]| {
            let user = |account: &str| account.to_uppercase();
            serde_json::from_value::<EnhancedTransaction>(serde_json::json!({
                "signature": n.to_string(), "timestamp": n,
                "nativeTransfers": native.iter().map(|(f, t, amount)| serde_json::json!({
                    "fromUserAccount": f, "toUserAccount": t, "amount": amount,
                })).collect::<Vec<_>>(),
                "tokenTransfers": wrapped.iter().map(|(f, t, amount)| serde_json::json!({
                    "fromUserAccount": user(f), "toUserAccount": user(t), "tokenAmount": amount,
                    "fromTokenAccount": f, "toTokenAccount": t, "mint": soltax_common::SOL_MINT,
                })).collect::<Vec<_>>(),
            })).unwrap()
        };
        const SOL: u64 = 1_000_000_000;
        let history = vec![
            tx(1, &[("A", "a", SOL)], &[]), // unrelated wrap and unwrap
            tx(2, &[("a", "A", SOL)], &[]),
            tx(3, &[("A", "a", 3 * SOL)], &[]),
            // A also pays B's 1 SOL account deposit; a -> b is listed twice
            tx(4, &[("A", "b", SOL), ("a", "b", 2 * SOL)], &[("a", "b", 2.0)]),
            tx(5, &[("b", "B", 3 * SOL)], &[]),
            tx(6, &[("a", "A", SOL)], &[]),
        ];
        let events = |mut txs: Vec<EnhancedTransaction>| -> Vec<_> {
            txs.reverse();
            extract_all(&txs, &HashSet::from(["A".into(), "B".into()]))
                .into_iter()
                .map(|e| (e.timestamp, e.kind, e.wallet, e.amount))
                .collect()
        };
        let (a, b) = (|| "A".to_string(), || "B".to_string());
        let unrelated = [(1, Disposal, a(), 1.0), (2, Acquisition, a(), 1.0)];

        let carried = [(4, Transfer, a(), 1.0), (4, Transfer, a(), 2.0)];
        assert_eq!(events(history.clone()), [&unrelated[..], &carried].concat());

        let old = [
            (3, Disposal, a(), 3.0),
            (4, Disposal, a(), 1.0),
            (5, Acquisition, b(), 3.0),
            (6, Acquisition, a(), 1.0),
        ];
        // An outside party touches the receiving account
        let mut outside = history.clone();
        outside[4].native_transfers.push(tx(0, &[("x", "b", 5)], &[]).native_transfers.remove(0));
        assert_eq!(events(outside), [&unrelated[..], &old].concat());
        // The wrap is missing from the history
        let mut missing = history.clone();
        missing.remove(2);
        assert_eq!(events(missing), [&unrelated[..], &old[1..]].concat());
        // The amount is also listed wallet to wallet: moved once, not twice
        let mut repeated = history;
        repeated[3].native_transfers.push(tx(0, &[("A", "B", 2 * SOL)], &[]).native_transfers.remove(0));
        let once = [&old[..1], &[(4, Transfer, a(), 2.0)], &old[1..]].concat();
        assert_eq!(events(repeated), [&unrelated[..], &once].concat());
    }
}
