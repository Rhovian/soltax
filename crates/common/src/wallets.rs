use serde::Deserialize;
use std::collections::HashSet;

/// Every wallet in the portfolio, one per row: `label,public_address,owner_group`.
pub const WALLETS_FILE: &str = "data/wallets.csv";

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Wallet {
    pub label: String,
    pub public_address: String,
    /// Taxpayer the wallet belongs to. All wallets in one portfolio must share it.
    pub owner_group: String,
}

/// Read [`WALLETS_FILE`], or fall back to the single `WALLET_ADDRESS` when it does not exist.
pub fn load_wallets() -> Result<Vec<Wallet>, String> {
    match std::fs::read_to_string(WALLETS_FILE) {
        Ok(data) => parse_wallets(&data),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let address = std::env::var("WALLET_ADDRESS").unwrap_or_default();
            if address.is_empty() {
                return Err(format!("create {WALLETS_FILE} or set WALLET_ADDRESS"));
            }
            Ok(vec![Wallet {
                label: "main".into(),
                public_address: address,
                owner_group: String::new(),
            }])
        }
        Err(e) => Err(format!("{WALLETS_FILE}: {e}")),
    }
}

fn parse_wallets(data: &str) -> Result<Vec<Wallet>, String> {
    let wallets: Vec<Wallet> = csv::ReaderBuilder::new()
        .trim(csv::Trim::All)
        .from_reader(data.as_bytes())
        .deserialize()
        .collect::<Result<_, _>>()
        .map_err(|e| format!("{WALLETS_FILE}: {e}"))?;

    if wallets.is_empty() {
        return Err(format!("{WALLETS_FILE}: no wallets listed"));
    }
    let mut seen = HashSet::new();
    for w in &wallets {
        if w.public_address.is_empty() || !seen.insert(&w.public_address) {
            return Err(format!(
                "{WALLETS_FILE}: empty or duplicate address for '{}'",
                w.label
            ));
        }
    }
    // Moves between listed wallets are untaxed, which only holds for one taxpayer.
    let owners: HashSet<&str> = wallets
        .iter()
        .map(|w| w.owner_group.as_str())
        .filter(|g| !g.is_empty())
        .collect();
    if owners.len() > 1 {
        return Err(format!("{WALLETS_FILE}: more than one owner_group"));
    }
    Ok(wallets)
}

pub fn addresses(wallets: &[Wallet]) -> HashSet<String> {
    wallets.iter().map(|w| w.public_address.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_one_owner_and_rejects_unusable_lists() {
        let parse = |rows: &str| parse_wallets(&format!("label,public_address,owner_group\n{rows}"));

        let wallets = parse("main, A ,me\ncold,B,\n").unwrap();
        assert_eq!(addresses(&wallets), HashSet::from(["A".into(), "B".into()]));

        for (rows, error) in [
            ("", "no wallets"),
            ("main,,me\n", "empty or duplicate"),
            ("main,A,me\ncold,A,me\n", "empty or duplicate"),
            ("main,A,me\nother,B,them\n", "more than one owner_group"),
        ] {
            let got = parse(rows).unwrap_err();
            assert!(got.contains(error), "{rows:?} gave {got}");
        }
    }
}
