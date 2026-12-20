use anyhow::{Result, ensure};
use eg_core::{FlightRecord, Snapshot, Task, TaskSpec, now_ms};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{path::Path, sync::Mutex};
use uuid::Uuid;
mod shared;
mod wallet;

#[derive(Debug)]
pub struct BudgetExceeded;
impl std::fmt::Display for BudgetExceeded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "budget exhausted")
    }
}
impl std::error::Error for BudgetExceeded {}
pub fn budget_exceeded(error: &anyhow::Error) -> bool {
    error.downcast_ref::<BudgetExceeded>().is_some()
        || error
            .downcast_ref::<redis::RedisError>()
            .is_some_and(|error| error.code() == Some("BUDGET_EXCEEDED"))
}
#[derive(Debug)]
pub struct RequestAllowanceExhausted;
impl std::fmt::Display for RequestAllowanceExhausted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("request allowance exhausted")
    }
}
impl std::error::Error for RequestAllowanceExhausted {}
pub fn request_allowance_exhausted(error: &anyhow::Error) -> bool {
    error.downcast_ref::<RequestAllowanceExhausted>().is_some()
        || error
            .downcast_ref::<redis::RedisError>()
            .is_some_and(|error| error.code() == Some("REQUEST_ALLOWANCE_EXHAUSTED"))
}

pub struct Storage {
    root: std::path::PathBuf,
    connection: Mutex<Connection>,
    shared: Option<shared::Shared>,
}
impl Storage {
    pub fn canary(&self) -> Result<Option<String>> {
        if let Some(shared) = &self.shared {
            return shared.canary();
        }
        self.metadata("model_canary")
    }

    /// Fence concurrent starts, completions and rollback against the same state.
    pub fn compare_exchange_canary(&self, expected: Option<&str>, next: &str) -> Result<bool> {
        if let Some(shared) = &self.shared {
            return shared.compare_exchange_canary(expected, next);
        }
        let db = self.connection.lock().unwrap();
        let changed = match expected {
            Some(previous) => db.execute(
                "UPDATE meta SET value=?1 WHERE key='model_canary' AND value=?2",
                [next, previous],
            )?,
            None => db.execute(
                "INSERT OR IGNORE INTO meta VALUES ('model_canary',?1)",
                [next],
            )?,
        };
        Ok(changed == 1)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn metadata(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .connection
            .lock()
            .unwrap()
            .query_row("SELECT value FROM meta WHERE key=?1", [key], |row| {
                row.get(0)
            })
            .optional()?)
    }
    pub fn set_metadata(&self, key: &str, value: &str) -> Result<()> {
        self.connection.lock().unwrap().execute(
            "INSERT OR REPLACE INTO meta VALUES (?1,?2)",
            params![key, value],
        )?;
        Ok(())
    }
    pub fn open(path: &Path) -> Result<Self> {
        let connection = Connection::open(path)?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        connection.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;
            CREATE TABLE IF NOT EXISTS snapshots (revision TEXT PRIMARY KEY, body TEXT NOT NULL, created INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS flights (id TEXT PRIMARY KEY, timestamp INTEGER NOT NULL, body TEXT NOT NULL);
            CREATE INDEX IF NOT EXISTS flights_timestamp ON flights(timestamp);
            CREATE TABLE IF NOT EXISTS tasks (id TEXT PRIMARY KEY, token_hash TEXT UNIQUE NOT NULL, body TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS reservations (id TEXT PRIMARY KEY, task_id TEXT NOT NULL, amount INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS approvals (id TEXT PRIMARY KEY, fingerprint TEXT NOT NULL, task_id TEXT NOT NULL, body TEXT NOT NULL, expires INTEGER NOT NULL, state TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS rates (key TEXT NOT NULL, minute INTEGER NOT NULL, count INTEGER NOT NULL, PRIMARY KEY(key,minute));")?;
        connection.execute_batch("CREATE TABLE IF NOT EXISTS denials (id TEXT PRIMARY KEY, identity TEXT NOT NULL, tool TEXT NOT NULL);")?;
        connection.execute_batch("CREATE TABLE IF NOT EXISTS wallets (key TEXT PRIMARY KEY, spent INTEGER NOT NULL, reserved INTEGER NOT NULL, budget_limit INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS wallet_reservations (id TEXT PRIMARY KEY, wallet TEXT NOT NULL, amount INTEGER NOT NULL);")?;
        Ok(Self {
            root: path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf(),
            connection: Mutex::new(connection),
            shared: None,
        })
    }
    pub fn with_redis(mut self, url: &str, namespace: &str) -> Result<Self> {
        self.shared = Some(shared::Shared::open(url, namespace)?);
        Ok(self)
    }
    pub fn save_snapshot(&self, snapshot: &Snapshot, activate: bool) -> Result<String> {
        let revision = snapshot.revision();
        let mut db = self.connection.lock().unwrap();
        let tx = db.transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO snapshots VALUES (?1,?2,?3)",
            params![revision, serde_json::to_string(snapshot)?, now_ms()],
        )?;
        if activate {
            tx.execute(
                "INSERT OR REPLACE INTO meta VALUES ('active',?1)",
                [&revision],
            )?;
        }
        tx.commit()?;
        Ok(revision)
    }
    pub fn active_snapshot(&self) -> Result<Option<Snapshot>> {
        let db = self.connection.lock().unwrap();
        let body: Option<String> = db
            .query_row(
                "SELECT body FROM snapshots JOIN meta ON revision=value WHERE key='active'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        body.map(|text| serde_json::from_str(&text).map_err(Into::into))
            .transpose()
    }
    pub fn snapshot(&self, revision: &str) -> Result<Snapshot> {
        let db = self.connection.lock().unwrap();
        let text: String = db.query_row(
            "SELECT body FROM snapshots WHERE revision=?1",
            [revision],
            |row| row.get(0),
        )?;
        Ok(serde_json::from_str(&text)?)
    }
    pub fn snapshots(&self) -> Result<Vec<Value>> {
        let db = self.connection.lock().unwrap();
        let mut statement = db.prepare(
            "SELECT revision,created,body FROM snapshots ORDER BY created DESC LIMIT 100",
        )?;
        Ok(statement.query_map([], |row| Ok(json!({"revision":row.get::<_,String>(0)?,"created":row.get::<_,i64>(1)?,"snapshot":serde_json::from_str::<Value>(&row.get::<_,String>(2)?).unwrap_or(Value::Null)})))?.collect::<Result<_,_>>()?)
    }
    pub fn record(&self, flight: &FlightRecord) -> Result<()> {
        if let Some(shared) = &self.shared {
            shared.record(flight)?;
        }
        let db = self.connection.lock().unwrap();
        db.execute(
            "INSERT OR REPLACE INTO flights VALUES (?1,?2,?3)",
            params![flight.id, flight.timestamp, serde_json::to_string(flight)?],
        )?;
        // Keep an explicit bound on local data retention.
        db.execute("DELETE FROM flights WHERE id IN (SELECT id FROM flights ORDER BY timestamp DESC LIMIT -1 OFFSET 10000)", [])?;
        Ok(())
    }
    pub fn flights(&self, limit: usize) -> Result<Vec<FlightRecord>> {
        if let Some(shared) = &self.shared {
            return shared.flights(limit);
        }
        let db = self.connection.lock().unwrap();
        let mut statement =
            db.prepare("SELECT body FROM flights ORDER BY timestamp DESC LIMIT ?1")?;
        let rows = statement.query_map([limit.min(1000) as i64], |row| row.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }
    pub fn flight(&self, id: &str) -> Result<FlightRecord> {
        if let Some(shared) = &self.shared {
            return shared.flight(id);
        }
        let db = self.connection.lock().unwrap();
        let text: String = db.query_row("SELECT body FROM flights WHERE id=?1", [id], |row| {
            row.get(0)
        })?;
        Ok(serde_json::from_str(&text)?)
    }
    pub fn create_task(&self, spec: TaskSpec) -> Result<(Task, String)> {
        ensure!(
            !spec.identity.trim().is_empty() && !spec.name.trim().is_empty(),
            "task needs identity and name"
        );
        ensure!(
            (1..=86400 * 30).contains(&spec.expires_in_seconds),
            "expiry must be between 1 second and 30 days"
        );
        ensure!(
            spec.budget_microusd.is_none_or(|v| v <= i64::MAX as u64),
            "budget exceeds storage range"
        );
        let token = format!("eg_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let task = Task {
            id: Uuid::new_v4().to_string(),
            expires_at: now_ms() + spec.expires_in_seconds as i64 * 1000,
            spec,
            revoked: false,
            spent_microusd: 0,
            reserved_microusd: 0,
            requests: 0,
        };
        if let Some(shared) = &self.shared {
            shared.create(&task, &token)?;
        } else {
            self.connection.lock().unwrap().execute(
                "INSERT INTO tasks VALUES (?1,?2,?3)",
                params![task.id, token_hash(&token), serde_json::to_string(&task)?],
            )?;
        }
        Ok((task, token))
    }
    pub fn authenticate(&self, token: &str) -> Result<Task> {
        if let Some(shared) = &self.shared {
            return shared.authenticate(token);
        }
        let db = self.connection.lock().unwrap();
        let body: String = db
            .query_row(
                "SELECT body FROM tasks WHERE token_hash=?1",
                [token_hash(token)],
                |row| row.get(0),
            )
            .map_err(|_| anyhow::anyhow!("invalid task token"))?;
        let task: Task = serde_json::from_str(&body)?;
        ensure!(
            !task.revoked && task.expires_at > now_ms(),
            "task token expired or revoked"
        );
        Ok(task)
    }
    pub fn tasks(&self) -> Result<Vec<Task>> {
        if let Some(shared) = &self.shared {
            return shared.tasks();
        }
        let db = self.connection.lock().unwrap();
        let mut statement = db.prepare("SELECT body FROM tasks")?;
        statement
            .query_map([], |row| row.get::<_, String>(0))?
            .map(|row| Ok(serde_json::from_str(&row?)?))
            .collect()
    }
    pub fn revoke(&self, id: &str) -> Result<()> {
        if let Some(shared) = &self.shared {
            return shared.revoke(id);
        }
        let mut db = self.connection.lock().unwrap();
        let tx = db.transaction()?;
        let body: String =
            tx.query_row("SELECT body FROM tasks WHERE id=?1", [id], |row| row.get(0))?;
        let mut task: Task = serde_json::from_str(&body)?;
        task.revoked = true;
        tx.execute(
            "UPDATE tasks SET body=?2 WHERE id=?1",
            params![id, serde_json::to_string(&task)?],
        )?;
        tx.commit()?;
        Ok(())
    }
    pub fn reserve(&self, task_id: &str, amount: u64) -> Result<String> {
        self.reserve_inner(task_id, amount, true)
    }
    pub fn reserve_additional(&self, task_id: &str, amount: u64) -> Result<String> {
        self.reserve_inner(task_id, amount, false)
    }
    fn reserve_inner(&self, task_id: &str, amount: u64, count_request: bool) -> Result<String> {
        if let Some(shared) = &self.shared {
            return shared.reserve(task_id, amount, count_request);
        }
        let mut db = self.connection.lock().unwrap();
        let tx = db.transaction()?;
        let body: String =
            tx.query_row("SELECT body FROM tasks WHERE id=?1", [task_id], |row| {
                row.get(0)
            })?;
        let mut task: Task = serde_json::from_str(&body)?;
        ensure!(
            !task.revoked && task.expires_at > now_ms(),
            "task expired or revoked"
        );
        if count_request
            && task
                .spec
                .request_limit
                .is_some_and(|limit| task.requests >= limit)
        {
            return Err(RequestAllowanceExhausted.into());
        }
        let reserved = task
            .reserved_microusd
            .checked_add(amount)
            .ok_or_else(|| anyhow::anyhow!("reservation overflow"))?;
        let total = task
            .spent_microusd
            .checked_add(reserved)
            .ok_or_else(|| anyhow::anyhow!("budget overflow"))?;
        if amount > 0 && task.spec.budget_microusd.is_some_and(|limit| total > limit) {
            return Err(BudgetExceeded.into());
        }
        task.reserved_microusd = reserved;
        task.requests += u64::from(count_request);
        let id = Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO reservations VALUES (?1,?2,?3)",
            params![id, task_id, i64::try_from(amount)?],
        )?;
        tx.execute(
            "UPDATE tasks SET body=?2 WHERE id=?1",
            params![task_id, serde_json::to_string(&task)?],
        )?;
        tx.commit()?;
        Ok(id)
    }
    pub fn settle(&self, reservation: &str, actual: u64) -> Result<()> {
        if let Some(shared) = &self.shared {
            return shared.settle(reservation, actual);
        }
        let mut db = self.connection.lock().unwrap();
        let tx = db.transaction()?;
        let row: Option<(String, i64)> = tx
            .query_row(
                "SELECT task_id,amount FROM reservations WHERE id=?1",
                [reservation],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((task_id, amount)) = row {
            let body: String =
                tx.query_row("SELECT body FROM tasks WHERE id=?1", [&task_id], |row| {
                    row.get(0)
                })?;
            let mut task: Task = serde_json::from_str(&body)?;
            task.reserved_microusd = task.reserved_microusd.saturating_sub(amount as u64);
            task.spent_microusd = task.spent_microusd.saturating_add(actual);
            tx.execute(
                "UPDATE tasks SET body=?2 WHERE id=?1",
                params![task_id, serde_json::to_string(&task)?],
            )?;
            tx.execute("DELETE FROM reservations WHERE id=?1", [reservation])?;
        }
        tx.commit()?;
        Ok(())
    }
    pub fn rate_limit(&self, key: &str, limit: u64) -> Result<()> {
        if let Some(shared) = &self.shared {
            return shared.rate(key, limit);
        }
        let db = self.connection.lock().unwrap();
        let minute = now_ms() / 60_000;
        db.execute("DELETE FROM rates WHERE minute < ?1", [minute - 1])?;
        db.execute("INSERT INTO rates VALUES (?1,?2,1) ON CONFLICT(key,minute) DO UPDATE SET count=count+1", params![key,minute])?;
        let count: i64 = db.query_row(
            "SELECT count FROM rates WHERE key=?1 AND minute=?2",
            params![key, minute],
            |row| row.get(0),
        )?;
        ensure!(count as u64 <= limit, "rate limit exceeded");
        Ok(())
    }
    pub fn approval(&self, fingerprint: &str, task_id: &str, body: &Value) -> Result<Value> {
        if let Some(shared) = &self.shared {
            return shared.approval(fingerprint, task_id, body);
        }
        let mut db = self.connection.lock().unwrap();
        let tx = db.transaction()?;
        let existing: Option<(String,String)> = tx.query_row("SELECT id,state FROM approvals WHERE fingerprint=?1 AND task_id=?2 AND expires>?3 AND state!='consumed' ORDER BY expires DESC LIMIT 1",params![fingerprint,task_id,now_ms()],|row| Ok((row.get(0)?,row.get(1)?))).optional()?;
        let result = if let Some((id, state)) = existing {
            json!({"id":id,"state":state})
        } else {
            let id = Uuid::new_v4().to_string();
            tx.execute(
                "INSERT INTO approvals VALUES (?1,?2,?3,?4,?5,'pending')",
                params![
                    id,
                    fingerprint,
                    task_id,
                    serde_json::to_string(body)?,
                    now_ms() + 300_000
                ],
            )?;
            json!({"id":id,"state":"pending"})
        };
        tx.commit()?;
        Ok(result)
    }
    pub fn consume_approval(&self, id: &str) -> Result<()> {
        if let Some(shared) = &self.shared {
            return shared.consume_approval(id);
        }
        let count = self.connection.lock().unwrap().execute(
            "UPDATE approvals SET state='consumed' WHERE id=?1 AND state='approved' AND expires>?2",
            params![id, now_ms()],
        )?;
        ensure!(count == 1, "approval expired or already consumed");
        Ok(())
    }
    pub fn approvals(&self) -> Result<Vec<Value>> {
        if let Some(shared) = &self.shared {
            return shared.approvals();
        }
        let db = self.connection.lock().unwrap();
        let mut statement = db.prepare("SELECT id,task_id,body,expires,state FROM approvals WHERE expires>?1 ORDER BY expires DESC")?;
        Ok(statement.query_map([now_ms()], |row| Ok(json!({"id":row.get::<_,String>(0)?,"task_id":row.get::<_,String>(1)?,"request":serde_json::from_str::<Value>(&row.get::<_,String>(2)?).unwrap_or_default(),"expires":row.get::<_,i64>(3)?,"state":row.get::<_,String>(4)?})))?.collect::<Result<_,_>>()?)
    }
    pub fn decide_approval(&self, id: &str, approve: bool) -> Result<()> {
        if let Some(shared) = &self.shared {
            return shared.decide_approval(id, approve);
        }
        let count = self.connection.lock().unwrap().execute(
            "UPDATE approvals SET state=?2 WHERE id=?1 AND state='pending' AND expires>?3",
            params![id, if approve { "approved" } else { "denied" }, now_ms()],
        )?;
        ensure!(count == 1, "approval expired or already decided");
        Ok(())
    }
    pub fn deny_tool(&self, identity: &str, tool: &str) -> Result<()> {
        if let Some(shared) = &self.shared {
            return shared.deny_tool(identity, tool);
        }
        self.connection.lock().unwrap().execute(
            "INSERT OR REPLACE INTO denials VALUES (?1,?2,?3)",
            params![token_hash(&format!("{identity}\0{tool}")), identity, tool],
        )?;
        Ok(())
    }
    pub fn tool_denied(&self, identity: &str, tool: &str) -> Result<bool> {
        if let Some(shared) = &self.shared {
            return shared.tool_denied(identity, tool);
        }
        Ok(self.connection.lock().unwrap().query_row(
            "SELECT EXISTS(SELECT 1 FROM denials WHERE identity=?1 AND tool=?2)",
            params![identity, tool],
            |row| row.get(0),
        )?)
    }
    pub fn denials(&self) -> Result<Vec<Value>> {
        if let Some(shared) = &self.shared {
            return shared.denials();
        }
        let db = self.connection.lock().unwrap();
        let mut statement = db.prepare("SELECT id,identity,tool FROM denials")?;
        Ok(statement.query_map([],|row|Ok(json!({"id":row.get::<_,String>(0)?,"identity":row.get::<_,String>(1)?,"tool":row.get::<_,String>(2)?})))?.collect::<Result<_,_>>()?)
    }
    pub fn remove_denial(&self, id: &str) -> Result<()> {
        if let Some(shared) = &self.shared {
            return shared.remove_denial(id);
        }
        self.connection
            .lock()
            .unwrap()
            .execute("DELETE FROM denials WHERE id=?1", [id])?;
        Ok(())
    }
}
pub fn token_hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

pub fn state_unavailable(error: &anyhow::Error) -> bool {
    error.downcast_ref::<redis::RedisError>().is_some()
        || error.downcast_ref::<rusqlite::Error>().is_some()
        || error.downcast_ref::<serde_json::Error>().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn budget_reservations_are_durable_atomic_and_idempotent() {
        let db = Storage::open(Path::new(":memory:")).unwrap();
        let spec = serde_json::from_value(json!({"identity":"alice","name":"test","expires_in_seconds":60,"budget_microusd":100,"request_limit":3})).unwrap();
        let (task, token) = db.create_task(spec).unwrap();
        assert_eq!(db.authenticate(&token).unwrap().id, task.id);
        let a = db.reserve(&task.id, 60).unwrap();
        assert!(db.reserve(&task.id, 60).is_err());
        db.settle(&a, 30).unwrap();
        db.settle(&a, 30).unwrap();
        let b = db.reserve(&task.id, 70).unwrap();
        assert!(db.reserve(&task.id, 1).is_err());
        db.settle(&b, 40).unwrap();
        assert_eq!(db.authenticate(&token).unwrap().spent_microusd, 70);
        db.revoke(&task.id).unwrap();
        assert!(db.authenticate(&token).is_err());
    }
}
