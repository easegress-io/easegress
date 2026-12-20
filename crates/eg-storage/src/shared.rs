use super::*;
use redis::{Commands, ConnectionLike, Script};

pub struct Shared {
    connection: Mutex<redis::Connection>,
    client: redis::Client,
    prefix: String,
}
impl Shared {
    pub fn reserve_wallet(
        &self,
        key: &str,
        limit: u64,
        allowance: u64,
        amount: u64,
    ) -> Result<String> {
        let hash = token_hash(key);
        let id = Uuid::new_v4().to_string();
        let script = Script::new(
            r#"
local spent=tonumber(redis.call('HGET',KEYS[1],'spent') or '0')
local reserved=tonumber(redis.call('HGET',KEYS[1],'reserved') or '0')
local amount=tonumber(ARGV[4])
if amount>0 and spent+reserved+amount>tonumber(ARGV[3]) then return redis.error_reply('BUDGET_EXCEEDED wallet budget exhausted') end
if redis.call('HEXISTS',KEYS[1],'r:'..ARGV[5])==1 then return 1 end
redis.call('HSET',KEYS[1],'key',ARGV[1],'limit',ARGV[2],'spent',spent,'reserved',reserved+amount,'r:'..ARGV[5],amount)
redis.call('SADD',KEYS[2],ARGV[6]);return 1
"#,
        );
        let _: i64 = script
            .key(self.key(&format!("wallet:{hash}")))
            .key(self.key("wallets"))
            .arg(key)
            .arg(limit)
            .arg(allowance)
            .arg(amount)
            .arg(&id)
            .arg(&hash)
            .invoke(&mut *self.connection()?)?;
        Ok(format!("{hash}/{id}"))
    }
    pub fn settle_wallet(&self, id: &str, actual: u64) -> Result<()> {
        let (hash, id) = id
            .split_once('/')
            .ok_or_else(|| anyhow::anyhow!("invalid wallet reservation"))?;
        let script = Script::new(
            r#"
local amount=redis.call('HGET',KEYS[1],'r:'..ARGV[1]);if not amount then return 0 end
redis.call('HINCRBY',KEYS[1],'spent',ARGV[2]);redis.call('HINCRBY',KEYS[1],'reserved',-tonumber(amount));redis.call('HDEL',KEYS[1],'r:'..ARGV[1]);return 1
"#,
        );
        let _: i64 = script
            .key(self.key(&format!("wallet:{hash}")))
            .arg(id)
            .arg(actual)
            .invoke(&mut *self.connection()?)?;
        Ok(())
    }
    pub fn wallets(&self) -> Result<Vec<Value>> {
        let mut connection = self.connection()?;
        let hashes: Vec<String> = connection.smembers(self.key("wallets"))?;
        hashes.into_iter().map(|hash|{
            let fields:std::collections::BTreeMap<String,String>=connection.hgetall(self.key(&format!("wallet:{hash}")))?;
            Ok(json!({"key":fields.get("key"),"spent_microusd":fields.get("spent").and_then(|s|s.parse::<u64>().ok()).unwrap_or(0),"reserved_microusd":fields.get("reserved").and_then(|s|s.parse::<u64>().ok()).unwrap_or(0),"limit_microusd":fields.get("limit").and_then(|s|s.parse::<u64>().ok()).unwrap_or(0)}))
        }).collect()
    }
    pub fn deny_tool(&self, identity: &str, tool: &str) -> Result<()> {
        let id = token_hash(&format!("{identity}\0{tool}"));
        let value = json!({"id":id,"identity":identity,"tool":tool});
        let _: () =
            self.connection()?
                .hset(self.key("denials"), id, serde_json::to_string(&value)?)?;
        Ok(())
    }
    pub fn tool_denied(&self, identity: &str, tool: &str) -> Result<bool> {
        Ok(self.connection()?.hexists(
            self.key("denials"),
            token_hash(&format!("{identity}\0{tool}")),
        )?)
    }
    pub fn denials(&self) -> Result<Vec<Value>> {
        let values: Vec<String> = self.connection()?.hvals(self.key("denials"))?;
        values
            .into_iter()
            .map(|value| Ok(serde_json::from_str(&value)?))
            .collect()
    }
    pub fn remove_denial(&self, id: &str) -> Result<()> {
        let _: () = self.connection()?.hdel(self.key("denials"), id)?;
        Ok(())
    }
    pub fn open(url: &str, namespace: &str) -> Result<Self> {
        ensure!(
            !namespace.is_empty()
                && namespace
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "invalid Redis namespace"
        );
        let client = redis::Client::open(url)?;
        let connection = client.get_connection_with_timeout(std::time::Duration::from_secs(3))?;
        connection.set_read_timeout(Some(std::time::Duration::from_secs(3)))?;
        connection.set_write_timeout(Some(std::time::Duration::from_secs(3)))?;
        Ok(Self {
            connection: Mutex::new(connection),
            client,
            prefix: format!("easegress:{{{namespace}}}"),
        })
    }
    fn connection(&self) -> Result<std::sync::MutexGuard<'_, redis::Connection>> {
        let mut connection = self.connection.lock().unwrap();
        if !connection.is_open() {
            let next = self
                .client
                .get_connection_with_timeout(std::time::Duration::from_secs(3))?;
            next.set_read_timeout(Some(std::time::Duration::from_secs(3)))?;
            next.set_write_timeout(Some(std::time::Duration::from_secs(3)))?;
            *connection = next;
        }
        Ok(connection)
    }
    pub fn canary(&self) -> Result<Option<String>> {
        Ok(self.connection()?.get(self.key("model_canary"))?)
    }
    pub fn compare_exchange_canary(&self, expected: Option<&str>, next: &str) -> Result<bool> {
        let script = Script::new(
            r#"
local current = redis.call('GET', KEYS[1]) or ''
if current ~= ARGV[1] then return 0 end
redis.call('SET', KEYS[1], ARGV[2])
return 1
"#,
        );
        Ok(script
            .key(self.key("model_canary"))
            .arg(expected.unwrap_or_default())
            .arg(next)
            .invoke(&mut *self.connection()?)?)
    }
    pub fn record(&self, flight: &FlightRecord) -> Result<()> {
        let script = Script::new(
            r#"
local body=ARGV[3]
redis.call('HSET',KEYS[1],ARGV[1],body)
redis.call('ZADD',KEYS[2],ARGV[2],ARGV[1])
redis.call('XADD',KEYS[3],'MAXLEN','~',100000,'*','trace_id',ARGV[1],'body',body)
local count=redis.call('ZCARD',KEYS[2])
if count>10000 then
 local expired=redis.call('ZRANGE',KEYS[2],0,count-10001)
 for _,id in ipairs(expired) do redis.call('HDEL',KEYS[1],id) end
 redis.call('ZREMRANGEBYRANK',KEYS[2],0,count-10001)
end
return 1
"#,
        );
        let _: i64 = script
            .key(self.key("flights"))
            .key(self.key("flight-times"))
            .key(self.key("audit"))
            .arg(&flight.id)
            .arg(flight.timestamp)
            .arg(serde_json::to_string(flight)?)
            .invoke(&mut *self.connection()?)?;
        Ok(())
    }
    pub fn flights(&self, limit: usize) -> Result<Vec<FlightRecord>> {
        if limit == 0 {
            return Ok(vec![]);
        }
        let mut connection = self.connection()?;
        let ids: Vec<String> =
            connection.zrevrange(self.key("flight-times"), 0, limit.min(1000) as isize - 1)?;
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let bodies: Vec<Option<String>> = connection.hget(self.key("flights"), ids)?;
        bodies
            .into_iter()
            .flatten()
            .map(|body| Ok(serde_json::from_str(&body)?))
            .collect()
    }
    pub fn flight(&self, id: &str) -> Result<FlightRecord> {
        let body: String = self.connection()?.hget(self.key("flights"), id)?;
        Ok(serde_json::from_str(&body)?)
    }
    fn key(&self, suffix: &str) -> String {
        format!("{}:{suffix}", self.prefix)
    }
    fn mutate(&self, id: &str, operation: &str, args: &[String]) -> Result<String> {
        let mut db = self.connection()?;
        let script = Script::new(TASK_SCRIPT);
        let mut invocation = script.prepare_invoke();
        invocation
            .key(self.key(&format!("task:{id}")))
            .arg(operation)
            .arg(now_ms());
        for arg in args {
            invocation.arg(arg);
        }
        Ok(invocation.invoke(&mut *db)?)
    }
    pub fn create(&self, task: &Task, token: &str) -> Result<()> {
        ensure!(
            task.spec
                .budget_microusd
                .is_none_or(|v| v < 9_007_199_254_740_992),
            "distributed budget exceeds exact integer range"
        );
        let mut db = self.connection()?;
        let _: () = redis::pipe()
            .atomic()
            .hset(
                self.key(&format!("task:{}", task.id)),
                "body",
                serde_json::to_string(task)?,
            )
            .set(self.key(&format!("token:{}", token_hash(token))), &task.id)
            .sadd(self.key("tasks"), &task.id)
            .query(&mut *db)?;
        Ok(())
    }
    pub fn authenticate(&self, token: &str) -> Result<Task> {
        let mut db = self.connection()?;
        let id: Option<String> = db.get(self.key(&format!("token:{}", token_hash(token))))?;
        let id = id.ok_or_else(|| anyhow::anyhow!("invalid task token"))?;
        let body: String = db.hget(self.key(&format!("task:{id}")), "body")?;
        let task = decode_task(&body)?;
        ensure!(
            !task.revoked && task.expires_at > now_ms(),
            "task expired or revoked"
        );
        Ok(task)
    }
    pub fn tasks(&self) -> Result<Vec<Task>> {
        let mut db = self.connection()?;
        let ids: Vec<String> = db.smembers(self.key("tasks"))?;
        ids.into_iter()
            .map(|id| {
                let body: String = db.hget(self.key(&format!("task:{id}")), "body")?;
                decode_task(&body)
            })
            .collect()
    }
    pub fn revoke(&self, id: &str) -> Result<()> {
        self.mutate(id, "revoke", &[])?;
        Ok(())
    }
    pub fn reserve(&self, id: &str, amount: u64, count_request: bool) -> Result<String> {
        let reservation = Uuid::new_v4().to_string();
        self.mutate(
            id,
            "reserve",
            &[
                amount.to_string(),
                reservation.clone(),
                u8::from(count_request).to_string(),
            ],
        )?;
        Ok(format!("{id}/{reservation}"))
    }
    pub fn settle(&self, reservation: &str, actual: u64) -> Result<()> {
        let (id, reservation) = reservation
            .split_once('/')
            .ok_or_else(|| anyhow::anyhow!("invalid reservation"))?;
        self.mutate(id, "settle", &[actual.to_string(), reservation.into()])?;
        Ok(())
    }
    pub fn rate(&self, key: &str, limit: u64) -> Result<()> {
        let mut db = self.connection()?;
        let key = self.key(&format!("rate:{}:{}", token_hash(key), now_ms() / 60000));
        let count:u64=Script::new("local n=redis.call('INCR',KEYS[1]);if n==1 then redis.call('EXPIRE',KEYS[1],120) end;return n").key(key).invoke(&mut *db)?;
        ensure!(count <= limit, "rate limit exceeded");
        Ok(())
    }
    pub fn approval(&self, fingerprint: &str, task: &str, body: &Value) -> Result<Value> {
        let id = Uuid::new_v4().to_string();
        let record = json!({"id":id,"fingerprint":fingerprint,"task_id":task,"request":body,"expires":now_ms()+300000,"state":"pending"});
        let mut db = self.connection()?;
        let result:String=Script::new("local all=redis.call('HGETALL',KEYS[1]);for i=1,#all,2 do local a=cjson.decode(all[i+1]);if a.expires<=tonumber(ARGV[1]) then redis.call('HDEL',KEYS[1],all[i]) elseif a.fingerprint==ARGV[2] and a.task_id==ARGV[3] and a.state~='consumed' then return all[i+1] end end;redis.call('HSET',KEYS[1],ARGV[4],ARGV[5]);return ARGV[5]")
            .key(self.key("approvals")).arg(now_ms()).arg(fingerprint).arg(task).arg(id).arg(serde_json::to_string(&record)?).invoke(&mut *db)?;
        Ok(serde_json::from_str(&result)?)
    }
    pub fn approvals(&self) -> Result<Vec<Value>> {
        let values: Vec<String> = self.connection()?.hvals(self.key("approvals"))?;
        let values: Vec<Value> = values
            .into_iter()
            .map(|v| serde_json::from_str(&v))
            .collect::<Result<_, _>>()?;
        Ok(values
            .into_iter()
            .filter(|v| v["expires"].as_i64().unwrap_or_default() > now_ms())
            .collect())
    }
    fn change_approval(&self, id: &str, from: &str, to: &str) -> Result<()> {
        let mut db = self.connection()?;
        let changed:i64=Script::new("local raw=redis.call('HGET',KEYS[1],ARGV[1]);if not raw then return 0 end;local a=cjson.decode(raw);if a.state~=ARGV[2] or a.expires<=tonumber(ARGV[4]) then return 0 end;a.state=ARGV[3];redis.call('HSET',KEYS[1],ARGV[1],cjson.encode(a));return 1")
            .key(self.key("approvals")).arg(id).arg(from).arg(to).arg(now_ms()).invoke(&mut *db)?;
        ensure!(changed == 1, "approval expired or already consumed");
        Ok(())
    }
    pub fn consume_approval(&self, id: &str) -> Result<()> {
        self.change_approval(id, "approved", "consumed")
    }
    pub fn decide_approval(&self, id: &str, approve: bool) -> Result<()> {
        self.change_approval(id, "pending", if approve { "approved" } else { "denied" })
    }
}

const TASK_SCRIPT: &str = r#"
local raw=redis.call('HGET',KEYS[1],'body')
if not raw then return redis.error_reply('unknown task') end
local t=cjson.decode(raw)
local op=ARGV[1]
local now=tonumber(ARGV[2])
if op=='revoke' then t.revoked=true
elseif op=='reserve' then
  if t.revoked or t.expires_at<=now then return redis.error_reply('task expired or revoked') end
  if ARGV[5]=='1' and t.spec.request_limit~=cjson.null and t.requests>=t.spec.request_limit then return redis.error_reply('REQUEST_ALLOWANCE_EXHAUSTED request allowance exhausted') end
  local amount=tonumber(ARGV[3])
  if amount>0 and t.spec.budget_microusd~=cjson.null and t.spent_microusd+t.reserved_microusd+amount>t.spec.budget_microusd then return redis.error_reply('BUDGET_EXCEEDED task budget exhausted') end
  t.reserved_microusd=t.reserved_microusd+amount;t.requests=t.requests+tonumber(ARGV[5])
  redis.call('HSET',KEYS[1],'reservation:'..ARGV[4],amount)
elseif op=='settle' then
  local amount=redis.call('HGET',KEYS[1],'reservation:'..ARGV[4])
  if not amount then return raw end
  t.reserved_microusd=math.max(0,t.reserved_microusd-tonumber(amount))
  t.spent_microusd=t.spent_microusd+tonumber(ARGV[3])
  redis.call('HDEL',KEYS[1],'reservation:'..ARGV[4])
else return redis.error_reply('unknown operation') end
local out=cjson.encode(t);redis.call('HSET',KEYS[1],'body',out);return out
"#;

fn decode_task(body: &str) -> Result<Task> {
    let mut value: Value = serde_json::from_str(body)?;
    // Redis Lua cjson re-encodes empty arrays as objects. Restore the two set fields.
    for field in ["routes", "tools"] {
        if value["spec"][field]
            .as_object()
            .is_some_and(|object| object.is_empty())
        {
            value["spec"][field] = json!([]);
        }
    }
    Ok(serde_json::from_value(value)?)
}
