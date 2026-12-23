use soltax_common::{GainLoss, HoldingPeriod, Lot, PriceMap, TaxEvent, TaxEventKind, price_key};
use std::collections::{HashMap, VecDeque};

const ONE_YEAR_SECS: i64 = 365 * 24 * 60 * 60;
const DUST_USD: f64 = 5.0;

pub struct FifoEngine {
    /// FIFO lot queues per (wallet, mint), earliest acquired first
    lots: HashMap<(String, String), VecDeque<Lot>>,
    /// Completed gain/loss records
    pub results: Vec<GainLoss>,
    /// Events where price was missing
    pub missing_prices: Vec<(String, i64)>,
    /// Transfers out of a wallet that held too few lots; `amount` is the part without basis
    pub unsourced_transfers: Vec<TaxEvent>,
}

impl FifoEngine {
    pub fn new(initial_lots: Vec<Lot>) -> Self {
        let mut engine = Self {
            lots: HashMap::new(),
            results: Vec::new(),
            missing_prices: Vec::new(),
            unsourced_transfers: Vec::new(),
        };
        for lot in initial_lots {
            engine.insert_lot(lot);
        }
        engine
    }

    /// Lots are ordered by acquisition, not by arrival in the wallet
    /// (Treas. Reg. 1.1012-1(j)(1)).
    fn insert_lot(&mut self, lot: Lot) {
        let queue = self.lots.entry((lot.wallet.clone(), lot.mint.clone())).or_default();
        let at = queue.partition_point(|l| l.acquired_at <= lot.acquired_at);
        queue.insert(at, lot);
    }

    /// Remove up to `amount` from a wallet's earliest lots.
    /// Returns the removed lots and the amount no lot covered.
    fn take_lots(&mut self, wallet: &str, mint: &str, amount: f64) -> (Vec<Lot>, f64) {
        let queue = self.lots.entry((wallet.to_string(), mint.to_string())).or_default();
        let mut taken = Vec::new();
        let mut remaining = amount;
        while remaining > 1e-12 {
            let Some(lot) = queue.front_mut() else { break };
            let consume = remaining.min(lot.amount);
            let cost = lot.cost_basis_usd * (consume / lot.amount);
            taken.push(Lot { amount: consume, cost_basis_usd: cost, ..lot.clone() });

            lot.amount -= consume;
            lot.cost_basis_usd -= cost;
            remaining -= consume;
            if lot.amount < 1e-12 {
                queue.pop_front();
            }
        }
        (taken, remaining)
    }

    fn transfer(&mut self, event: &TaxEvent) {
        let to = event.to_wallet.as_ref().expect("transfer event without to_wallet");
        let (lots, remaining) = self.take_lots(&event.wallet, &event.mint, event.amount);
        for lot in lots {
            self.insert_lot(Lot { wallet: to.clone(), ..lot });
        }
        if remaining > 1e-12 {
            self.unsourced_transfers.push(TaxEvent { amount: remaining, ..event.clone() });
        }
    }

    /// Process events. Only disposals at or after `report_from` generate gain/loss records.
    /// Earlier disposals still consume lots (for correct FIFO ordering).
    pub fn process(&mut self, events: &[TaxEvent], prices: &PriceMap, report_from: Option<i64>) {
        for event in events {
            match event.kind {
                TaxEventKind::Acquisition => self.acquire(event, prices),
                TaxEventKind::Disposal | TaxEventKind::Fee => self.dispose(event, prices, report_from),
                TaxEventKind::Transfer => self.transfer(event),
            }
        }
    }

    fn acquire(&mut self, event: &TaxEvent, prices: &PriceMap) {
        let key = price_key(&event.mint, event.timestamp);
        let price_usd = match prices.get(&key) {
            Some(&p) => p,
            None => {
                self.missing_prices.push((event.mint.clone(), event.timestamp));
                return;
            }
        };

        let cost_basis = event.amount * price_usd;
        self.insert_lot(Lot {
            wallet: event.wallet.clone(),
            mint: event.mint.clone(),
            amount: event.amount,
            cost_basis_usd: cost_basis,
            acquired_at: event.timestamp,
        });
    }

    fn dispose(&mut self, event: &TaxEvent, prices: &PriceMap, report_from: Option<i64>) {
        let key = price_key(&event.mint, event.timestamp);
        let price_usd = match prices.get(&key) {
            Some(&p) => p,
            None => {
                self.missing_prices.push((event.mint.clone(), event.timestamp));
                return;
            }
        };

        let (lots, remaining) = self.take_lots(&event.wallet, &event.mint, event.amount);
        if report_from.is_some_and(|from| event.timestamp < from) {
            return;
        }

        // One (holding period, amount, cost basis, uncovered amount) per term. Lots come earliest
        // first, so equal terms are adjacent.
        let mut parts: Vec<(HoldingPeriod, f64, f64, f64)> = Vec::new();
        for lot in lots {
            let holding = if event.timestamp - lot.acquired_at >= ONE_YEAR_SECS {
                HoldingPeriod::LongTerm
            } else {
                HoldingPeriod::ShortTerm
            };
            match parts.last_mut() {
                Some(part) if part.0 == holding => {
                    part.1 += lot.amount;
                    part.2 += lot.cost_basis_usd;
                }
                _ => parts.push((holding, lot.amount, lot.cost_basis_usd, 0.0)),
            }
        }

        // Units no lot covered have unknown basis: fold dust into the sale,
        // record anything larger with zero basis so the user can see it.
        if remaining > 1e-12 {
            // Far below a token's smallest unit it is only floating-point error
            let uncovered = if remaining > event.amount * 1e-9 { remaining } else { 0.0 };
            match parts.last_mut() {
                Some(part) if remaining * price_usd < DUST_USD => {
                    part.1 += remaining;
                    part.3 = uncovered;
                }
                _ => parts.push((HoldingPeriod::ShortTerm, remaining, 0.0, uncovered)),
            }
        }

        for (holding_period, amount, cost_basis_usd, uncovered_amount) in parts {
            let proceeds_usd = amount * price_usd;
            self.results.push(GainLoss {
                wallet: event.wallet.clone(),
                signature: event.signature.clone(),
                timestamp: event.timestamp,
                mint: event.mint.clone(),
                amount,
                proceeds_usd,
                cost_basis_usd,
                gain_loss_usd: proceeds_usd - cost_basis_usd,
                uncovered_amount,
                holding_period,
            });
        }
    }

    /// Returns remaining lots (carry forward to next year).
    pub fn remaining_lots(&self) -> Vec<Lot> {
        self.lots
            .values()
            .flat_map(|q| q.iter().filter(|l| l.amount > 1e-12).cloned())
            .collect()
    }
}

#[derive(Debug, Default)]
pub struct TaxSummary {
    pub short_term_gain: f64,
    pub short_term_loss: f64,
    pub long_term_gain: f64,
    pub long_term_loss: f64,
    pub net: f64,
}

impl TaxSummary {
    pub fn of<'a>(results: impl IntoIterator<Item = &'a GainLoss>) -> Self {
        let mut s = Self::default();
        for gl in results {
            let is_gain = gl.gain_loss_usd >= 0.0;
            *match (gl.holding_period, is_gain) {
                (HoldingPeriod::ShortTerm, true) => &mut s.short_term_gain,
                (HoldingPeriod::ShortTerm, false) => &mut s.short_term_loss,
                (HoldingPeriod::LongTerm, true) => &mut s.long_term_gain,
                (HoldingPeriod::LongTerm, false) => &mut s.long_term_loss,
            } += gl.gain_loss_usd;
            s.net += gl.gain_loss_usd;
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86400;

    fn lot(wallet: &str, amount: f64, cost_basis_usd: f64, acquired_at: i64) -> Lot {
        Lot { wallet: wallet.into(), mint: "T".into(), amount, cost_basis_usd, acquired_at }
    }

    fn event(wallet: &str, to: Option<&str>, amount: f64, timestamp: i64) -> TaxEvent {
        TaxEvent {
            timestamp,
            signature: "s".into(),
            wallet: wallet.into(),
            to_wallet: to.map(Into::into),
            kind: if to.is_some() { TaxEventKind::Transfer } else { TaxEventKind::Disposal },
            mint: "T".into(),
            amount,
        }
    }

    /// (wallet, amount, basis, gain, term) of each record.
    fn rows(engine: &FifoEngine) -> Vec<(&str, f64, f64, f64, HoldingPeriod)> {
        engine.results.iter()
            .map(|r| (r.wallet.as_str(), r.amount, r.cost_basis_usd, r.gain_loss_usd, r.holding_period))
            .collect()
    }

    #[test]
    fn fifo_splits_sale_by_holding_period() {
        // Lots: 5 at $1 (long), 5 at $3 (short). Sell 7 at $2.
        let mut engine = FifoEngine::new(vec![lot("A", 5.0, 5.0, 0), lot("A", 5.0, 15.0, 100 * DAY)]);
        let prices = PriceMap::from([(price_key("T", 400 * DAY), 2.0)]);
        engine.process(&[event("A", None, 7.0, 400 * DAY)], &prices, None);

        assert_eq!(rows(&engine), [
            ("A", 5.0, 5.0, 5.0, HoldingPeriod::LongTerm),
            ("A", 2.0, 6.0, -2.0, HoldingPeriod::ShortTerm),
        ]);
        let rem = engine.remaining_lots();
        assert_eq!((rem.len(), rem[0].amount, rem[0].cost_basis_usd), (1, 3.0, 9.0));

        // Selling 4 with 3 left: the $2 shortfall joins the sale but stays visible.
        engine.process(&[event("A", None, 4.0, 400 * DAY)], &prices, None);
        assert_eq!(rows(&engine)[2], ("A", 4.0, 9.0, -1.0, HoldingPeriod::ShortTerm));
        assert_eq!(engine.results.iter().map(|r| r.uncovered_amount).collect::<Vec<_>>(), [0.0, 0.0, 1.0]);
    }

    #[test]
    fn transfer_carries_basis_and_date_and_wallets_stay_separate() {
        // A holds the oldest lot at $1, B a newer one at $9.
        let mut engine = FifoEngine::new(vec![lot("A", 10.0, 10.0, 0), lot("B", 5.0, 45.0, 300 * DAY)]);
        let prices = PriceMap::from([(price_key("T", 400 * DAY), 20.0)]);
        engine.process(&[
            event("A", Some("B"), 4.0, 390 * DAY),
            event("B", None, 10.0, 400 * DAY),
            event("A", Some("B"), 8.0, 400 * DAY),
        ], &prices, None);

        // The move is untaxed. B sells the moved lot first, then its own, and
        // cannot reach what is left in A.
        assert_eq!(rows(&engine), [
            ("B", 4.0, 4.0, 76.0, HoldingPeriod::LongTerm),
            ("B", 5.0, 45.0, 55.0, HoldingPeriod::ShortTerm),
            ("B", 1.0, 0.0, 20.0, HoldingPeriod::ShortTerm),
        ]);
        // A held only 6 of the 8 it sent.
        assert_eq!(engine.unsourced_transfers.len(), 1);
        assert_eq!(engine.unsourced_transfers[0].amount, 2.0);
    }
}
