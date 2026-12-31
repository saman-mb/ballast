//! Rebuild cost basis and round trips from the account's committed fills.
//! Cash, basis and trade outcomes use unrounded execution notionals in GBP.
use super::{decimal, fill_fee_gbp, LedgerError, PaperLedger};
use crate::report::{Attribution, DayAccounting};
use chrono::NaiveDate;
use rusqlite::params;
use rust_decimal::Decimal;
use std::collections::HashMap;

#[derive(Default)]
struct Position {
    qty: Decimal,
    basis: Decimal,
    realized: Decimal,
    strategy: String,
    regime: String,
}

impl PaperLedger {
    pub fn day_accounting(
        &self,
        account: &str,
        day: NaiveDate,
    ) -> Result<DayAccounting, LedgerError> {
        let mut result = DayAccounting::default();
        let start = day.to_string();
        let end = day
            .succ_opt()
            .ok_or_else(|| LedgerError::InvalidSnapshot(start.clone()))?
            .to_string();
        let mut rejections = self.conn.prepare(
            "SELECT code, COUNT(*) FROM risk_rejections
             WHERE account_id = ?1 AND rejected_at_utc >= ?2 AND rejected_at_utc < ?3 GROUP BY code",
        )?;
        result.rejections = rejections
            .query_map(params![account, start, end], |row| {
                Ok((row.get(0)?, row.get::<_, u32>(1)? as usize))
            })?
            .collect::<Result<_, _>>()?;

        // Most checkpoints are on accounts with no fills today. Only replay
        // symbols which actually traded on this UTC date.
        let mut stmt = self.conn.prepare(
            "SELECT p.symbol, p.side, f.quantity, f.price, f.fee_amount, f.fee_asset, f.base_asset,
                    f.quote_asset, f.gbp_fx_rate, f.slippage_gbp, f.is_maker, f.filled_at_utc >= ?2,
                    (SELECT feature_snapshot_json FROM setup_features s
                     WHERE s.signal_id = o.signal_id AND s.account_id = p.account_id ORDER BY rowid LIMIT 1)
             FROM fills f JOIN paper_open_orders p USING(order_id) JOIN orders o USING(order_id)
             WHERE p.account_id = ?1 AND f.filled_at_utc < ?3 AND p.symbol IN (
               SELECT p1.symbol FROM fills f1 JOIN paper_open_orders p1 USING(order_id)
               WHERE p1.account_id = ?1 AND f1.filled_at_utc >= ?2 AND f1.filled_at_utc < ?3
             ) ORDER BY f.rowid",
        )?;
        let mut rows = stmt.query(params![account, start, end])?;
        let mut positions = HashMap::<String, Position>::new();
        while let Some(row) = rows.next()? {
            let symbol: String = row.get(0)?;
            let side: String = row.get(1)?;
            let qty = decimal(&row.get::<_, String>(2)?)?;
            let price = decimal(&row.get::<_, String>(3)?)?;
            let rate = decimal(&row.get::<_, String>(8)?)?;
            if qty <= Decimal::ZERO || price <= Decimal::ZERO || rate <= Decimal::ZERO {
                return Err(LedgerError::InvalidSnapshot(format!(
                    "invalid fill for {symbol}"
                )));
            }
            let fee = fill_fee_gbp(
                decimal(&row.get::<_, String>(4)?)?,
                &row.get::<_, String>(5)?,
                &row.get::<_, String>(6)?,
                &row.get::<_, String>(7)?,
                price,
                rate,
            );
            let notional = qty * price * rate;
            let pos = positions.entry(symbol.clone()).or_default();
            let realized = match side.as_str() {
                "buy" => {
                    if pos.qty.is_zero() {
                        let feature = row
                            .get::<_, Option<String>>(12)?
                            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                            .unwrap_or_default();
                        pos.strategy = feature["strategy_id"]
                            .as_str()
                            .unwrap_or("unknown")
                            .to_owned();
                        pos.regime = feature["regime"].as_str().unwrap_or("unknown").to_owned();
                        pos.realized = Decimal::ZERO;
                    }
                    pos.basis += notional + fee;
                    pos.qty += qty;
                    Decimal::ZERO
                }
                "sell" if pos.qty >= qty => {
                    let cost = if pos.qty == qty {
                        pos.basis
                    } else {
                        pos.basis * qty / pos.qty
                    };
                    pos.qty -= qty;
                    pos.basis -= cost;
                    let pnl = notional - fee - cost;
                    pos.realized += pnl;
                    pnl
                }
                _ => {
                    return Err(LedgerError::InvalidSnapshot(format!(
                        "unmatched {side} for {symbol}"
                    )))
                }
            };
            if !row.get::<_, bool>(11)? {
                continue;
            }

            let slippage = row
                .get::<_, Option<String>>(9)?
                .as_deref()
                .map(decimal)
                .transpose()?;
            let maker = row.get::<_, Option<bool>>(10)?;
            result.legacy |= slippage.is_none() || maker.is_none();
            result.maker_fills += usize::from(maker == Some(true));
            let closed = pos.qty.is_zero().then_some(pos.realized);
            for totals in [
                &mut result.totals,
                result.by_symbol.entry(symbol).or_default(),
                result.by_strategy.entry(pos.strategy.clone()).or_default(),
                result.by_regime.entry(pos.regime.clone()).or_default(),
            ] {
                totals.add_fill(fee, slippage.unwrap_or_default(), realized, closed);
            }
        }
        Ok(result)
    }
}

impl Attribution {
    fn add_fill(
        &mut self,
        fee: Decimal,
        slippage: Decimal,
        realized: Decimal,
        closed: Option<Decimal>,
    ) {
        self.fills += 1;
        self.fees_gbp += fee;
        self.slippage_gbp += slippage;
        self.realized_pnl_gbp += realized;
        if let Some(net) = closed {
            self.closes += 1;
            self.wins += usize::from(net > Decimal::ZERO);
            self.closed_pnl_gbp += net;
            self.winning_pnl_gbp += net.max(Decimal::ZERO);
            self.losing_pnl_gbp += net.min(Decimal::ZERO);
        }
    }
}
