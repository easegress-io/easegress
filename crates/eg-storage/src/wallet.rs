use super::*;

impl Storage {
    pub fn reserve_wallet(
        &self,
        key: &str,
        limit: u64,
        allowance: u64,
        amount: u64,
    ) -> Result<String> {
        ensure!(
            limit < 9_007_199_254_740_992 && amount < 9_007_199_254_740_992,
            "budget exceeds the exact distributed integer range"
        );
        if let Some(shared) = &self.shared {
            return shared.reserve_wallet(key, limit, allowance, amount);
        }
        let mut db = self.connection.lock().unwrap();
        let tx = db.transaction()?;
        let (spent, reserved): (u64, u64) = tx
            .query_row(
                "SELECT spent,reserved FROM wallets WHERE key=?1",
                [key],
                |row| Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)? as u64)),
            )
            .optional()?
            .unwrap_or((0, 0));
        if amount > 0 && spent.saturating_add(reserved).saturating_add(amount) > allowance {
            return Err(BudgetExceeded.into());
        }
        tx.execute("INSERT INTO wallets VALUES (?1,?2,?3,?4) ON CONFLICT(key) DO UPDATE SET reserved=excluded.reserved,budget_limit=excluded.budget_limit",params![key,spent as i64,(reserved+amount) as i64,limit as i64])?;
        let id = Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO wallet_reservations VALUES (?1,?2,?3)",
            params![id, key, amount as i64],
        )?;
        tx.commit()?;
        Ok(id)
    }
    pub fn settle_wallet(&self, id: &str, actual: u64) -> Result<()> {
        ensure!(
            actual < 9_007_199_254_740_992,
            "usage cost exceeds the exact distributed integer range"
        );
        if let Some(shared) = &self.shared {
            return shared.settle_wallet(id, actual);
        }
        let mut db = self.connection.lock().unwrap();
        let tx = db.transaction()?;
        let reservation: Option<(String, i64)> = tx
            .query_row(
                "SELECT wallet,amount FROM wallet_reservations WHERE id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((key, amount)) = reservation {
            tx.execute(
                "UPDATE wallets SET spent=spent+?2,reserved=MAX(0,reserved-?3) WHERE key=?1",
                params![key, actual as i64, amount],
            )?;
            tx.execute("DELETE FROM wallet_reservations WHERE id=?1", [id])?;
        }
        tx.commit()?;
        Ok(())
    }
    pub fn wallets(&self) -> Result<Vec<Value>> {
        if let Some(shared) = &self.shared {
            return shared.wallets();
        }
        let db = self.connection.lock().unwrap();
        let mut query = db.prepare("SELECT key,spent,reserved,budget_limit FROM wallets")?;
        Ok(query.query_map([],|row|Ok(json!({"key":row.get::<_,String>(0)?,"spent_microusd":row.get::<_,i64>(1)?,"reserved_microusd":row.get::<_,i64>(2)?,"limit_microusd":row.get::<_,i64>(3)?})))?.collect::<Result<_,_>>()?)
    }
}
