//! Paying for credits with TAO or stake: a transfer to the treasury becomes a ledger row.
//!
//! The relay holds no key. It watches finalized blocks for TAO or stake arriving at one
//! address (`ARBOS_DEPOSIT_ADDRESS`, a cold wallet) and credits whoever proved they hold the address it
//! came from (`PUT /me/wallet`, `wallets.rs`):
//!
//!   1. each finalized block is read once, in order, from a saved cursor; what it paid the
//!      treasury is stored under (block hash, event index) in the same transaction that moves
//!      the cursor, so a crash or a restart neither skips a block nor stores a deposit twice;
//!   2. a stored deposit whose sender is linked to a user is credited: the deposit row is
//!      marked and the `deposit` ledger row written in one transaction, at TAO's USD price then.
//!
//! With `ARBOS_DEPOSIT_ROOT` set, each user has a deposit address of their own, soft-derived
//! from that root's public key: `<root>/arbos/deposit/<user id>` (`wallets::deposit_address`).
//! What arrives there is theirs, whoever sent it, an exchange included. The root's secret is
//! never on the relay; its holder reaches a user's funds as `<phrase>/arbos/deposit/<user id>`
//! and moves them on. Credits come only from what the chain says arrived, never from an amount
//! a client names. The treasury address still takes deposits the old way, told apart by their
//! sender:
//!
//! A deposit from an address nobody has linked waits, and is credited when its holder links it.
//! Two users who both proved the same address: the one who linked it first is paid.
//!
//! Stake (alpha) on any subnet counts too, handed over with `transfer_stake`. It is worth what
//! selling it into its subnet's pool would have paid in the block it arrived, after slippage
//! and the pool's fee, by the chain's own simulation; that TAO figure is the deposit's `rao`
//! and meets the same limits. A stake deposit whose sale would slip more than 1% is held like
//! one above the cap: the pool is too shallow for it. Nothing here sells: the treasury holds
//! the alpha, and its price can move before anyone does. A TAO transfer made inside a stake
//! move or outside an extrinsic is not a deposit (`chain.rs`). A sender that cannot
//! sign a link proof is never credited from here: an exchange's wallet, a multisig, a pure
//! proxy, a key that is not sr25519. Those are paid by hand, with the admin grant.
//!
//! The chain node is somebody else's, and a lying one could invent deposits. Nothing here
//! checks what it says against a second node. Two limits bound what a lie can cost:
//!
//!   - a deposit above `ARBOS_DEPOSIT_MAX_TAO` when it is seen is held for good: stored and
//!     shown, never credited from here, whatever the cap is later. A person checks it against
//!     the chain and grants it by hand;
//!   - no more than `ARBOS_DEPOSIT_DAILY_MAX_TAO` is credited from here in any 24 hours. A
//!     deposit that would pass it waits, and is credited when the day has room.
//!
//! So a lying node can cost at most the daily limit a day, in deposits no larger than the cap.
//!
//! Unset `ARBOS_DEPOSIT_ADDRESS` and none of this runs; `GET /me/credits/deposit` is then 404.

use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};

use arbos_core::ids::now_ms;

use crate::auth::Principal;
use crate::chain::{Chain, Deposit, Recipient};
use crate::signin::api_error;
use crate::state::AppState;

pub const DEPOSITS_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS chain_deposits (
  block_hash TEXT NOT NULL, event_index INTEGER NOT NULL, block INTEGER NOT NULL,
  from_address TEXT NOT NULL, rao INTEGER NOT NULL, held INTEGER NOT NULL DEFAULT 0,
  seen_at INTEGER NOT NULL, user_id TEXT, usd REAL, tao_usd REAL, credited_at INTEGER,
  netuid INTEGER, alpha INTEGER, payee TEXT, extrinsic INTEGER,
  PRIMARY KEY (block_hash, event_index)
);
-- A user's own deposit address, `<root>/arbos/deposit/<user id>`: kept so the watcher can tell
-- whose an address paid in a block is. Lost, it is made again from the user IDs.
CREATE TABLE IF NOT EXISTS deposit_addresses (
  user_id TEXT PRIMARY KEY, address TEXT NOT NULL UNIQUE
);
CREATE INDEX IF NOT EXISTS chain_deposits_pending ON chain_deposits(from_address) WHERE credited_at IS NULL;
CREATE INDEX IF NOT EXISTS chain_deposits_user ON chain_deposits(user_id);
CREATE TABLE IF NOT EXISTS chain_cursor (id INTEGER PRIMARY KEY CHECK (id = 1), block INTEGER NOT NULL);
"#;

/// Subtensor's block time.
const PERIOD: Duration = Duration::from_secs(12);
/// Blocks read per tick while catching up after downtime (a block is two or three requests).
const BLOCKS_PER_TICK: u64 = 100;
/// TAO's USD price. Read when a deposit is credited, which is seconds after its block unless
/// the relay was down: a deposit made during downtime is credited at the price on return.
const TAO_USD_URL: &str =
    "https://api.coingecko.com/api/v3/simple/price?ids=bittensor&vs_currencies=usd";
/// A price outside this is a broken feed, not a market: nothing is credited until it is sane.
const SANE_TAO_USD: std::ops::RangeInclusive<f64> = 1.0..=100_000.0;

/// Who a deposit is for: the user whose own address it arrived at, else the sender's linked
/// user, when there is one (the earliest link wins).
const PAYEE: &str =
    "COALESCE(d.payee, (SELECT w.user_id FROM user_wallets w WHERE w.address = d.from_address
                      ORDER BY w.linked_at, w.user_id LIMIT 1))";

impl crate::db::Db {
    /// `user_id`'s own deposit address under `root`, kept the first time it is asked for.
    fn deposit_address(&self, user_id: &str, root: &[u8; 32]) -> anyhow::Result<String> {
        let address = crate::wallets::deposit_address(root, user_id)
            .ok_or_else(|| anyhow::anyhow!("no deposit address for {user_id}"))?;
        self.with(|c| {
            c.execute(
                "INSERT OR IGNORE INTO deposit_addresses(user_id, address) VALUES (?1, ?2)",
                params![user_id, address],
            )?;
            Ok(())
        })?;
        Ok(address)
    }

    /// The user whose own deposit address `address` is.
    fn deposit_owner(&self, address: &str) -> anyhow::Result<Option<String>> {
        self.with(|c| {
            c.query_row(
                "SELECT user_id FROM deposit_addresses WHERE address = ?1",
                params![address],
                |r| r.get(0),
            )
            .optional()
        })
    }

    fn deposit_cursor(&self) -> anyhow::Result<Option<u64>> {
        self.with(|c| {
            c.query_row("SELECT block FROM chain_cursor WHERE id = 1", [], |r| {
                r.get::<_, i64>(0)
            })
            .optional()
            .map(|b| b.map(|b| b as u64))
        })
    }

    /// One finalized block, read: its deposits stored and the cursor moved, together. A deposit
    /// above `max_rao`, or stake too thin to sell, is stored held, and stays held.
    fn record_block(
        &self,
        number: u64,
        hash: &str,
        deposits: &[Deposit],
        max_rao: i64,
    ) -> anyhow::Result<()> {
        self.with(|c| {
            let tx =
                rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
            for d in deposits {
                tx.execute(
                    "INSERT OR IGNORE INTO chain_deposits
                       (block_hash, event_index, block, from_address, rao, held, seen_at, netuid, alpha, payee, extrinsic)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5 > ?6 OR ?8, ?7, ?9, ?10, ?11, ?12)",
                    params![
                        hash,
                        d.index,
                        number as i64,
                        d.from,
                        d.rao as i64,
                        max_rao,
                        now_ms(),
                        d.thin,
                        d.stake.map(|s| s.0),
                        d.stake.map(|s| s.1 as i64),
                        d.payee,
                        d.extrinsic
                    ],
                )?;
            }
            tx.execute(
                "INSERT INTO chain_cursor(id, block) VALUES (1, ?1)
                 ON CONFLICT(id) DO UPDATE SET block = excluded.block",
                params![number as i64],
            )?;
            tx.commit()
        })
    }

    /// Is any stored deposit waiting only for a price, or for the day to have room?
    fn deposits_to_credit(&self) -> anyhow::Result<bool> {
        self.with(|c| {
            c.query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM chain_deposits d WHERE d.credited_at IS NULL AND NOT d.held AND {PAYEE} IS NOT NULL)"),
                [],
                |r| r.get(0),
            )
        })
    }

    /// Credit every uncredited deposit that is not held and whose sender is linked, at
    /// `tao_usd`, oldest first. Each is marked and its ledger row written in one transaction;
    /// the mark is what makes it once only. One that would take what was credited in the last
    /// 24 hours above `daily_max_rao` is left waiting. Returns how many were credited and how
    /// many left.
    fn credit_deposits(&self, tao_usd: f64, daily_max_rao: i64) -> anyhow::Result<(usize, usize)> {
        self.with(|c| {
            let tx =
                rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
            // A row settled by hand has no `usd` and is not counted.
            let mut day: i64 = tx.query_row(
                "SELECT COALESCE(SUM(rao), 0) FROM chain_deposits
                 WHERE credited_at > ?1 AND usd IS NOT NULL",
                [now_ms() - 24 * 60 * 60 * 1000],
                |r| r.get(0),
            )?;
            type Due = (String, i64, i64, String, Option<(i64, i64)>);
            let due: Vec<Due> = tx
                .prepare(&format!(
                    "SELECT d.block_hash, d.event_index, d.rao, {PAYEE}, d.netuid, d.alpha
                     FROM chain_deposits d
                     WHERE d.credited_at IS NULL AND NOT d.held AND {PAYEE} IS NOT NULL
                     ORDER BY d.block, d.event_index"
                ))?
                .query_map([], |r| {
                    let stake = r.get::<_, Option<i64>>(4)?.zip(r.get(5)?);
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, stake))
                })?
                .collect::<rusqlite::Result<_>>()?;
            let mut credited = 0;
            for (hash, index, rao, user, stake) in &due {
                if day.saturating_add(*rao) > daily_max_rao {
                    continue;
                }
                let tao = *rao as f64 / 1e9;
                let usd = tao * tao_usd;
                let marked = tx.execute(
                    "UPDATE chain_deposits SET user_id = ?3, usd = ?4, tao_usd = ?5, credited_at = ?6
                     WHERE block_hash = ?1 AND event_index = ?2 AND credited_at IS NULL",
                    params![hash, index, user, usd, tao_usd, now_ms()],
                )?;
                if marked == 1 {
                    let note = match stake {
                        Some((netuid, alpha)) => format!(
                            "{} alpha on subnet {netuid}, worth {tao} TAO at ${tao_usd}",
                            *alpha as f64 / 1e9
                        ),
                        None => format!("{tao} TAO at ${tao_usd}"),
                    };
                    tx.execute(
                        "INSERT INTO credit_ledger(user_id, at, kind, usd, ref, note, actor)
                         VALUES (?1, ?2, 'deposit', ?3, ?4, ?5, 'chain')",
                        params![user, now_ms(), usd, format!("{hash}:{index}"), note],
                    )?;
                    day += rao;
                    credited += 1;
                }
            }
            tx.commit()?;
            Ok((credited, due.len() - credited))
        })
    }

    /// A user's deposits, newest first: those credited to them, and those still waiting from
    /// the address they have linked now.
    fn deposits_of(&self, user_id: &str, linked: Option<&str>) -> anyhow::Result<Vec<Value>> {
        self.with(|c| {
            c.prepare(
                "SELECT block, rao, usd, credited_at, credited_at IS NULL AND held, netuid, alpha, extrinsic
                 FROM chain_deposits
                 WHERE user_id = ?1 OR (credited_at IS NULL AND (payee = ?1 OR (payee IS NULL AND from_address = ?2)))
                 ORDER BY block DESC, event_index DESC LIMIT 50",
            )?
            .query_map(params![user_id, linked], |r| {
                Ok(json!({
                    "block": r.get::<_, i64>(0)?, "rao": r.get::<_, i64>(1)?,
                    "usd": r.get::<_, Option<f64>>(2)?, "credited_at": r.get::<_, Option<i64>>(3)?,
                    "held": r.get::<_, bool>(4)?,
                    "netuid": r.get::<_, Option<i64>>(5)?, "alpha": r.get::<_, Option<i64>>(6)?,
                    "extrinsic": r.get::<_, Option<i64>>(7)?,
                }))
            })?
            .collect()
        })
    }
}

async fn tao_usd(http: &reqwest::Client) -> anyhow::Result<f64> {
    let v: Value = http
        .get(TAO_USD_URL)
        // CoinGecko answers 403 to a request with no User-Agent.
        .header("user-agent", "Arbos")
        .timeout(Duration::from_secs(15))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    match v["bittensor"]["usd"].as_f64() {
        Some(p) if SANE_TAO_USD.contains(&p) => Ok(p),
        _ => anyhow::bail!("no sane TAO price in the reply"),
    }
}

/// TAO's price for the deposit screen, at most a minute old, so a screen that polls does not
/// spend the price feed's rate limit. A quote only: a deposit is credited at the price read
/// when it is credited. `None` while the feed is down.
async fn tao_quote(http: &reqwest::Client) -> Option<f64> {
    static LAST: std::sync::Mutex<Option<(std::time::Instant, f64)>> = std::sync::Mutex::new(None);
    let last = *LAST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, price)) = last.filter(|(at, _)| at.elapsed() < Duration::from_secs(60)) {
        return Some(price);
    }
    let price = tao_usd(http).await.ok()?;
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some((std::time::Instant::now(), price));
    Some(price)
}

fn rao(tao: f64) -> i64 {
    (tao * 1e9) as i64
}

/// Read the finalized blocks not read yet. Any failure leaves the cursor where it was; the
/// next tick reads the block again.
async fn read_blocks(
    state: &AppState,
    chain: &Chain,
    treasury: Option<&str>,
) -> anyhow::Result<()> {
    // Whose an address paid in a block is: the treasury, a user's own, or nobody's here.
    let ours = |address: &str| -> anyhow::Result<Option<Recipient>> {
        if treasury == Some(address) {
            return Ok(Some(Recipient::Treasury));
        }
        Ok(state.db.deposit_owner(address)?.map(Recipient::Person))
    };
    // A load-balanced endpoint may answer the head and the block from different backends.
    let head = chain.finalized().await?.saturating_sub(2);
    let max_rao = rao(state.cfg.deposit_max_tao);
    // The first run starts at the head: money sent before the watcher existed is not looked for.
    let next = state.db.deposit_cursor()?.map_or(head, |c| c + 1);
    for number in next..=head.min(next.saturating_add(BLOCKS_PER_TICK)) {
        let (hash, deposits) = chain.deposits(number, &ours).await?;
        for d in &deposits {
            tracing::info!(block = number, from = %d.from, rao = d.rao, stake = ?d.stake, "deposit seen");
            if d.thin || d.rao as i64 > max_rao {
                tracing::warn!(block = number, from = %d.from, rao = d.rao, "deposit held for review");
            }
        }
        state.db.record_block(number, &hash, &deposits, max_rao)?;
    }
    Ok(())
}

/// Credit what can be credited.
async fn credit(state: &AppState) -> anyhow::Result<()> {
    if state.db.deposits_to_credit()? {
        let daily_max = rao(state.cfg.deposit_daily_max_tao);
        let (credited, waiting) = state
            .db
            .credit_deposits(tao_usd(&state.http).await?, daily_max)?;
        tracing::info!(credited, "deposits credited");
        if waiting > 0 {
            tracing::warn!(waiting, "deposits wait: the 24-hour limit is reached");
        }
    }
    Ok(())
}

pub async fn spawn_watcher(state: AppState) {
    let treasury = state.cfg.deposit_address.clone();
    if treasury.is_none() && state.cfg.deposit_root.is_none() {
        return;
    }
    if !crate::credits::metered(&state) {
        tracing::warn!("ARBOS_DEPOSIT_ADDRESS is set but this relay keeps no credit balances (ARBOS_AUTH_MODE is not github): deposits are not watched");
        return;
    }
    tokio::spawn(async move {
        let mut tick_at = tokio::time::interval(PERIOD);
        tick_at.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut chain = None;
        loop {
            tick_at.tick().await;
            if chain.is_none() {
                match Chain::connect(&state.cfg.chain_rpc, state.http.clone()).await {
                    Ok(c) => chain = Some(c),
                    Err(error) => tracing::warn!(%error, "deposits: chain node"),
                }
            }
            if let Some(c) = &chain {
                if let Err(error) = read_blocks(&state, c, treasury.as_deref()).await {
                    tracing::warn!(%error, "deposits: reading blocks");
                }
            }
            // Whatever the chain node did: a deposit already stored is credited all the same.
            if let Err(error) = credit(&state).await {
                tracing::warn!(%error, "deposits: crediting");
            }
        }
    });
}

/// `GET /me/credits/deposit` → `{address, personal, linked, deposits, tao_usd}`: where to send,
/// whether that address is this user's own (then anything sent there is theirs, and `linked`
/// does not matter), the address they are credited from at the treasury, and their deposits.
/// 404 when the relay takes none.
pub async fn info(State(state): State<AppState>, principal: Principal) -> Response {
    let Principal::Device { user_id, .. } = &principal else {
        return api_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "a signed-in device is required",
        );
    };
    let root = state.cfg.deposit_root.as_deref();
    let root = root.and_then(crate::wallets::public_key);
    if !takes_deposits(&state) {
        return deposits_off();
    }
    let found = state.db.wallet(user_id).and_then(|linked| {
        let deposits = state.db.deposits_of(user_id, linked.as_deref())?;
        let address = match &root {
            Some(root) => state.db.deposit_address(user_id, root)?,
            None => state.cfg.deposit_address.clone().unwrap_or_default(),
        };
        Ok((address, linked, deposits))
    });
    match found {
        Ok((address, linked, deposits)) => Json(json!({
            "address": address, "personal": root.is_some(), "linked": linked, "deposits": deposits,
            "tao_usd": tao_quote(&state.http).await,
        }))
        .into_response(),
        Err(error) => {
            tracing::error!(%error, "deposit info");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "db",
                "something went wrong",
            )
        }
    }
}

/// Backprop's read API: every subnet's pool and name, and what a sale would pay. It feeds the
/// deposit screen only. A deposit is worth what the chain says in the block it arrives.
const BACKPROP: &str = "https://api.backprop.finance/api";

async fn backprop(state: &AppState, path: &str) -> anyhow::Result<Value> {
    let key = state.cfg.backprop_api_key.as_deref();
    let key = key.ok_or_else(|| anyhow::anyhow!("no Backprop key"))?;
    Ok(state
        .http
        .get(format!("{BACKPROP}{path}"))
        .header("x-api-key", key)
        .timeout(Duration::from_secs(15))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

/// A reply kept for `ttl`, per key, so a screen that polls or a person who types does not spend
/// Backprop's per-minute limit. Bounded: full, it is emptied.
async fn cached<F>(key: String, ttl: Duration, fetch: F) -> anyhow::Result<Value>
where
    F: std::future::Future<Output = anyhow::Result<Value>>,
{
    type Kept = std::collections::HashMap<String, (std::time::Instant, Value)>;
    static KEPT: std::sync::LazyLock<std::sync::Mutex<Kept>> =
        std::sync::LazyLock::new(Default::default);
    let kept = || KEPT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, v)) = kept().get(&key).filter(|(at, _)| at.elapsed() < ttl) {
        return Ok(v.clone());
    }
    let v = fetch.await?;
    let mut kept = kept();
    if kept.len() >= 2048 {
        kept.clear();
    }
    kept.insert(key, (std::time::Instant::now(), v.clone()));
    Ok(v)
}

/// `SubtensorModule.TokenSymbol`'s storage prefix: twox128 of the pallet, then of the item. Its
/// key ends in the netuid (identity hasher, `u16` little-endian), its value is SCALE bytes.
const TOKEN_SYMBOL_PREFIX: &str =
    "0x658faa385070e074c85bf6b568cf05551d2b1576e38a35d8562cbcdfc8db1277";

/// Every subnet's token symbol (α, ש, …) from the chain, by netuid. Two requests: the keys,
/// then their values at one block. A symbol that is empty, long or not text is left out.
async fn token_symbols(state: &AppState) -> anyhow::Result<std::collections::HashMap<u64, String>> {
    let rpc = |method: &'static str, params: Value| async move {
        let reply: Value = state
            .http
            .post(&state.cfg.chain_rpc)
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }))
            .timeout(Duration::from_secs(20))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        anyhow::ensure!(reply["error"].is_null(), "{method}: {}", reply["error"]);
        anyhow::Ok(reply["result"].clone())
    };
    let keys = rpc(
        "state_getKeysPaged",
        json!([TOKEN_SYMBOL_PREFIX, 1000, null]),
    )
    .await?;
    let changes = rpc("state_queryStorageAt", json!([keys])).await?;
    let mut out = std::collections::HashMap::new();
    for pair in changes[0]["changes"].as_array().into_iter().flatten() {
        let (Some(key), Some(value)) = (pair[0].as_str(), pair[1].as_str()) else {
            continue;
        };
        let (Ok(key), Ok(value)) = (
            hex::decode(key.trim_start_matches("0x")),
            hex::decode(value.trim_start_matches("0x")),
        ) else {
            continue;
        };
        if let Some((netuid, symbol)) = token_symbol(&key, &value) {
            out.insert(netuid, symbol);
        }
    }
    Ok(out)
}

/// One `TokenSymbol` entry: the netuid in the key's last two bytes, the symbol a SCALE byte
/// string of up to 63 bytes (one-byte length). Text of at most four characters, else nothing.
fn token_symbol(key: &[u8], value: &[u8]) -> Option<(u64, String)> {
    let netuid = u16::from_le_bytes(key.get(32..34)?.try_into().ok()?);
    let (&len, rest) = value.split_first()?;
    // A length past 63 bytes uses a longer prefix: no symbol is that long.
    if len & 0b11 != 0 {
        return None;
    }
    let symbol = std::str::from_utf8(rest.get(..(len >> 2) as usize)?)
        .ok()?
        .trim();
    let ok = (1..=4).contains(&symbol.chars().count()) && !symbol.chars().any(char::is_control);
    ok.then(|| (netuid as u64, symbol.to_owned()))
}

/// The subnets a person can pay with, deepest pool first: `{netuid, name, symbol, price_tao}`
/// from Backprop's pools and names, and the chain's token symbols. A subnet with no name set is
/// "Subnet N"; one with no symbol has `symbol: null`.
fn subnet_list(
    pools: &Value,
    names: &Value,
    symbols: &std::collections::HashMap<u64, String>,
) -> Vec<Value> {
    let name = |netuid: u64| {
        names
            .as_array()
            .into_iter()
            .flatten()
            .find(|n| n["netuid"].as_u64() == Some(netuid))
            .and_then(|n| n["subnet_name"].as_str())
            .map(str::trim)
            .filter(|n| !n.is_empty() && n.len() <= 64)
            .map_or_else(|| format!("Subnet {netuid}"), str::to_owned)
    };
    let mut rows: Vec<(f64, Value)> = pools
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let netuid = p["netuid"]
                .as_u64()
                .filter(|n| (1..=u16::MAX as u64).contains(n))?;
            let price = p["price_tao"]
                .as_f64()
                .filter(|x| x.is_finite() && *x > 0.0)?;
            let depth = p["tao_reserve"].as_f64().unwrap_or(0.0);
            Some((
                depth,
                json!({ "netuid": netuid, "name": name(netuid), "symbol": symbols.get(&netuid),
                        "price_tao": price }),
            ))
        })
        .collect();
    rows.sort_by(|a, b| b.0.total_cmp(&a.0));
    rows.into_iter().map(|(_, row)| row).collect()
}

/// Backprop's sale quote as the screen's: the TAO a sale would pay, its dollars at `tao_usd`,
/// and whether a deposit of it would be held (past 1% slippage, or above the cap).
fn sale_quote(reply: &Value, tao_usd: Option<f64>, max_tao: f64) -> Option<Value> {
    let tao = reply["output_amount"]
        .as_f64()
        .filter(|x| x.is_finite() && *x >= 0.0)?;
    let slippage = reply["slippage_pct"].as_f64().filter(|x| x.is_finite())?;
    Some(json!({
        "tao": tao, "usd": tao_usd.map(|p| tao * p),
        "held": tao == 0.0 || slippage > 1.0 || tao > max_tao,
    }))
}

/// Does this relay take deposits at all: at the treasury, at users' own addresses, or both?
fn takes_deposits(state: &AppState) -> bool {
    state.cfg.deposit_address.is_some() || state.cfg.deposit_root.is_some()
}

fn deposits_off() -> Response {
    api_error(
        StatusCode::NOT_FOUND,
        "not_found",
        "deposits are not enabled",
    )
}

fn upstream_down(what: &str, error: anyhow::Error) -> Response {
    tracing::warn!(%error, "deposits: {what}");
    api_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
        "prices are not available right now",
    )
}

/// `GET /me/credits/deposit/subnets` → `{subnets: [{netuid, name, price_tao}]}`: what stake a
/// person can pay with. 404 when the relay takes no deposits or has no Backprop key.
pub async fn subnets(State(state): State<AppState>, principal: Principal) -> Response {
    if !matches!(principal, Principal::Device { .. }) {
        return api_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "a signed-in device is required",
        );
    }
    if !takes_deposits(&state) || state.cfg.backprop_api_key.is_none() {
        return deposits_off();
    }
    let list = cached("subnets".into(), Duration::from_secs(60), async {
        let (pools, names) = tokio::try_join!(
            backprop(&state, "/pools"),
            backprop(&state, "/subnets/identity")
        )?;
        // Symbols change rarely and come from a public node that limits requests: an hour.
        // Without them the list still loads, and the app shows numbers.
        let symbols = cached("symbols".into(), Duration::from_secs(3600), async {
            Ok(json!(token_symbols(&state).await?))
        })
        .await
        .inspect_err(|error| tracing::warn!(%error, "deposits: subnet symbols"))
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
        Ok(json!(subnet_list(&pools, &names, &symbols)))
    });
    match list.await {
        Ok(subnets) => Json(json!({ "subnets": subnets })).into_response(),
        Err(error) => upstream_down("subnet list", error),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoteQuery {
    netuid: u16,
    /// Alpha, in rao: a whole number, so the same amount is the same cache key.
    alpha: u64,
}

/// `GET /me/credits/deposit/quote?netuid=&alpha=` → `{tao, usd, held}`: what that much stake
/// would be credited as if it arrived now. A quote: the deposit is credited at what the chain
/// says when its block is final. 404 as `subnets`.
pub async fn quote(
    State(state): State<AppState>,
    principal: Principal,
    Query(q): Query<QuoteQuery>,
) -> Response {
    if !matches!(principal, Principal::Device { .. }) {
        return api_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "a signed-in device is required",
        );
    }
    if !takes_deposits(&state) || state.cfg.backprop_api_key.is_none() {
        return deposits_off();
    }
    // No more alpha than TAO can ever exist: Backprop's own ceiling for an amount.
    if q.netuid == 0 || q.alpha == 0 || q.alpha > 21_000_000 * 1_000_000_000 {
        return api_error(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "netuid or alpha is out of range",
        );
    }
    let path = format!(
        "/subnets/{}/slippage?direction=alpha_to_tao&amount={}",
        q.netuid,
        q.alpha as f64 / 1e9
    );
    // One block: every device asking about the same amount shares one upstream request.
    match cached(path.clone(), PERIOD, backprop(&state, &path)).await {
        Ok(reply) => {
            let usd = tao_quote(&state.http).await;
            match sale_quote(&reply, usd, state.cfg.deposit_max_tao) {
                Some(quote) => Json(quote).into_response(),
                None => upstream_down("quote", anyhow::anyhow!("no amount in the reply")),
            }
        }
        Err(error) => upstream_down("quote", error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{test_support::test_state, AuthMode};

    /// Live: the chain's token symbols, from an archive node.
    /// `ARBOS_CHAIN_RPC=https://archive.chain.opentensor.ai cargo test -p arbos-relay live_symbols -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "needs the network"]
    async fn live_symbols_are_read_from_the_chain() {
        let mut state = test_state(AuthMode::Github);
        let mut cfg = (*state.cfg).clone();
        cfg.chain_rpc = std::env::var("ARBOS_CHAIN_RPC").unwrap();
        state.cfg = std::sync::Arc::new(cfg);
        let symbols = token_symbols(&state).await.unwrap();
        println!(
            "{} symbols; 1 {:?}, 51 {:?}, 64 {:?}",
            symbols.len(),
            symbols.get(&1),
            symbols.get(&51),
            symbols.get(&64)
        );
        assert_eq!(symbols.get(&1).map(String::as_str), Some("α"));
        assert!(symbols.len() > 100);
    }

    /// Live: Backprop lists subnets with names and quotes a sale.
    /// `ARBOS_BACKPROP_API_KEY=... cargo test -p arbos-relay live_backprop -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "needs the network"]
    async fn live_backprop_lists_subnets_and_quotes_a_sale() {
        let mut state = test_state(AuthMode::Github);
        let mut cfg = (*state.cfg).clone();
        cfg.backprop_api_key = std::env::var("ARBOS_BACKPROP_API_KEY").ok();
        state.cfg = std::sync::Arc::new(cfg);
        let (pools, names) = tokio::try_join!(
            backprop(&state, "/pools"),
            backprop(&state, "/subnets/identity")
        )
        .unwrap();
        let list = subnet_list(&pools, &names, &Default::default());
        println!("{} subnets, deepest {}", list.len(), list[0]);
        assert!(list.len() > 50 && list.iter().any(|s| s["netuid"] == 64));
        let small = backprop(
            &state,
            "/subnets/64/slippage?direction=alpha_to_tao&amount=1",
        )
        .await;
        let large = backprop(
            &state,
            "/subnets/64/slippage?direction=alpha_to_tao&amount=1000000",
        )
        .await;
        let small = sale_quote(&small.unwrap(), Some(400.0), 1e9).unwrap();
        println!("1 alpha on subnet 64: {small}");
        assert_eq!(small["held"], false);
        assert_eq!(
            sale_quote(&large.unwrap(), None, 1e9).unwrap()["held"],
            true
        );
    }

    #[test]
    fn the_subnet_list_is_deepest_first_named_and_leaves_out_root_and_dead_pools() {
        let pools = json!([
            {"netuid": 0, "price_tao": 1.0, "tao_reserve": 9e9},
            {"netuid": 1, "price_tao": 0.005, "tao_reserve": 10.0},
            {"netuid": 64, "price_tao": 0.058, "tao_reserve": 500.0},
            {"netuid": 7, "price_tao": 0.0, "tao_reserve": 900.0},
        ]);
        let names =
            json!([{"netuid": 64, "subnet_name": " Chutes "}, {"netuid": 1, "subnet_name": ""}]);
        let symbols = std::collections::HashMap::from([(64, "ش".to_owned())]);
        assert_eq!(
            subnet_list(&pools, &names, &symbols),
            [
                json!({"netuid": 64, "name": "Chutes", "symbol": "ش", "price_tao": 0.058}),
                json!({"netuid": 1, "name": "Subnet 1", "symbol": null, "price_tao": 0.005}),
            ]
        );
    }

    #[test]
    fn a_token_symbol_is_read_from_its_storage_entry_and_junk_is_left_out() {
        let key = |netuid: u16| [vec![0u8; 32], netuid.to_le_bytes().to_vec()].concat();
        let value = |s: &str| [vec![(s.len() as u8) << 2], s.as_bytes().to_vec()].concat();
        assert_eq!(
            token_symbol(&key(51), &value("ת")),
            Some((51, "ת".to_owned()))
        );
        assert_eq!(
            token_symbol(&key(1), &value("α")),
            Some((1, "α".to_owned()))
        );
        assert_eq!(token_symbol(&key(2), &value("")), None);
        assert_eq!(token_symbol(&key(2), &value("TOOLONG")), None);
        assert_eq!(token_symbol(&key(2), &value("\u{7}")), None);
        assert_eq!(token_symbol(&key(2), &[0xff, 0xfe]), None);
        assert_eq!(token_symbol(&[0; 33], &value("α")), None);
    }

    #[test]
    fn a_quote_is_held_past_one_percent_slippage_or_above_the_cap() {
        let reply = |tao: f64, slip: f64| json!({"output_amount": tao, "slippage_pct": slip});
        assert_eq!(
            sale_quote(&reply(2.0, 0.08), Some(200.0), 25.0),
            Some(json!({"tao": 2.0, "usd": 400.0, "held": false}))
        );
        assert_eq!(
            sale_quote(&reply(2.0, 1.01), None, 25.0).unwrap()["held"],
            true
        );
        assert_eq!(
            sale_quote(&reply(25.1, 0.5), None, 25.0).unwrap()["held"],
            true
        );
        assert_eq!(
            sale_quote(&reply(0.0, 0.0), None, 25.0).unwrap()["held"],
            true
        );
        assert_eq!(sale_quote(&json!({"detail": "nope"}), None, 25.0), None);
    }

    const ALICE: &str = "5DfhGyQdFobKM8NsWvEeAKk5EQQgYe9AydgJ7rMB6E1EqRzV";

    fn deposit(index: u32, rao: u64) -> Deposit {
        Deposit {
            index,
            from: ALICE.to_owned(),
            rao,
            stake: None,
            thin: false,
            extrinsic: Some(index),
            payee: None,
        }
    }

    fn balance(state: &AppState, user: &str) -> f64 {
        let day = crate::credits::start_of_utc_day_ms();
        state
            .db
            .debit(user, 0.0, "check", None, day)
            .unwrap()
            .unwrap()
    }

    /// Live: one read of Finney stores the head block and moves the cursor.
    /// `ARBOS_CHAIN_RPC=https://archive.chain.opentensor.ai cargo test -p arbos-relay live_ -- --ignored`
    #[tokio::test]
    #[ignore = "needs the network"]
    async fn live_a_tick_reads_the_head_and_a_price_is_sane() {
        let state = test_state(AuthMode::Github);
        let chain = Chain::connect(
            &std::env::var("ARBOS_CHAIN_RPC").expect("ARBOS_CHAIN_RPC"),
            state.http.clone(),
        )
        .await
        .unwrap();
        read_blocks(&state, &chain, Some(ALICE)).await.unwrap();
        let first = state.db.deposit_cursor().unwrap().expect("a cursor");
        tokio::time::sleep(PERIOD * 2).await;
        read_blocks(&state, &chain, Some(ALICE)).await.unwrap();
        assert!(state.db.deposit_cursor().unwrap().unwrap() > first);
        assert!(SANE_TAO_USD.contains(&tao_usd(&state.http).await.unwrap()));
    }

    const MAX: i64 = 25_000_000_000;
    const DAY: i64 = 100_000_000_000;

    #[test]
    fn a_deposit_is_stored_once_and_credited_once_to_whoever_linked_its_sender_first() {
        let state = test_state(AuthMode::Github);
        let db = &state.db;
        assert_eq!(db.deposit_cursor().unwrap(), None);
        let block = [deposit(3, 2_000_000_000), deposit(7, 500_000_000)];
        db.record_block(10, "0xaa", &block, MAX).unwrap();
        db.record_block(10, "0xaa", &block, MAX).unwrap();
        assert_eq!(db.deposit_cursor().unwrap(), Some(10));

        // Nobody has linked the sender: nothing to credit, nothing credited.
        assert!(!db.deposits_to_credit().unwrap());
        assert_eq!(db.credit_deposits(200.0, DAY).unwrap(), (0, 0));
        assert_eq!(db.deposits_of("gh_1", Some(ALICE)).unwrap().len(), 2);

        db.set_wallet("gh_1", Some(ALICE)).unwrap();
        std::thread::sleep(Duration::from_millis(2));
        db.set_wallet("gh_2", Some(ALICE)).unwrap();
        assert!(db.deposits_to_credit().unwrap());
        assert_eq!(db.credit_deposits(200.0, DAY).unwrap(), (2, 0));
        assert_eq!(balance(&state, "gh_1"), 2.5 * 200.0);
        assert_eq!(balance(&state, "gh_2"), 0.0);

        // Again, at another price, and after the block is read again: nothing moves.
        db.record_block(10, "0xaa", &block, MAX).unwrap();
        assert!(!db.deposits_to_credit().unwrap());
        assert_eq!(db.credit_deposits(900.0, DAY).unwrap(), (0, 0));
        assert_eq!(balance(&state, "gh_1"), 500.0);
        let mine = db.deposits_of("gh_1", None).unwrap();
        assert_eq!(mine.len(), 2);
        assert_eq!(mine[0]["usd"], 100.0);
        assert_eq!(mine[0]["held"], false);
        assert!(db.deposits_of("gh_2", Some(ALICE)).unwrap().is_empty());
    }

    #[test]
    fn a_deposit_above_the_cap_stays_held_and_one_at_it_is_credited() {
        let state = test_state(AuthMode::Github);
        let db = &state.db;
        db.set_wallet("gh_1", Some(ALICE)).unwrap();
        db.record_block(10, "0xaa", &[deposit(1, MAX as u64 + 1)], MAX)
            .unwrap();
        assert!(!db.deposits_to_credit().unwrap());
        assert_eq!(db.credit_deposits(200.0, DAY).unwrap(), (0, 0));

        // The cap is raised, and the block read again under it: the row is still held.
        db.record_block(10, "0xaa", &[deposit(1, MAX as u64 + 1)], MAX * 2)
            .unwrap();
        db.record_block(11, "0xbb", &[deposit(1, MAX as u64)], MAX * 2)
            .unwrap();
        assert!(db.deposits_to_credit().unwrap());
        assert_eq!(db.credit_deposits(200.0, DAY).unwrap(), (1, 0));
        assert_eq!(balance(&state, "gh_1"), 25.0 * 200.0);
        let mine = db.deposits_of("gh_1", Some(ALICE)).unwrap();
        assert_eq!(
            (&mine[0]["held"], &mine[0]["usd"]),
            (&json!(false), &json!(5000.0))
        );
        assert_eq!(
            (&mine[1]["held"], &mine[1]["usd"]),
            (&json!(true), &Value::Null)
        );
    }

    #[test]
    fn stake_is_credited_at_what_its_sale_would_pay_and_thin_stake_is_held() {
        let state = test_state(AuthMode::Github);
        let db = &state.db;
        db.set_wallet("gh_1", Some(ALICE)).unwrap();
        let stake = |index, thin| Deposit {
            stake: Some((64, 40_000_000_000)),
            thin,
            ..deposit(index, 2_000_000_000)
        };
        db.record_block(10, "0xaa", &[stake(1, false), stake(2, true)], MAX)
            .unwrap();
        assert_eq!(db.credit_deposits(200.0, DAY).unwrap(), (1, 0));
        assert_eq!(balance(&state, "gh_1"), 2.0 * 200.0);
        let mine = db.deposits_of("gh_1", Some(ALICE)).unwrap();
        assert_eq!(
            (&mine[0]["held"], &mine[0]["usd"], &mine[0]["netuid"]),
            (&json!(true), &Value::Null, &json!(64))
        );
        assert_eq!(
            (&mine[1]["held"], &mine[1]["usd"], &mine[1]["alpha"]),
            (&json!(false), &json!(400.0), &json!(40_000_000_000i64))
        );
        let note: String = db
            .with(|c| {
                c.query_row(
                    "SELECT note FROM credit_ledger WHERE kind = 'deposit'",
                    [],
                    |r| r.get(0),
                )
            })
            .unwrap();
        assert_eq!(note, "40 alpha on subnet 64, worth 2 TAO at $200");
    }

    #[test]
    fn a_deposit_to_a_users_own_address_is_theirs_whoever_sent_it() {
        let state = test_state(AuthMode::Github);
        let db = &state.db;
        let root = crate::wallets::public_key(ALICE).unwrap();
        // Made once, kept, and each user's is their own.
        let mine = db.deposit_address("gh_1", &root).unwrap();
        assert_eq!(db.deposit_address("gh_1", &root).unwrap(), mine);
        let theirs = db.deposit_address("gh_2", &root).unwrap();
        assert_ne!(mine, theirs);
        assert_eq!(
            mine,
            crate::wallets::deposit_address(&root, "gh_1").unwrap()
        );
        assert_eq!(db.deposit_owner(&mine).unwrap().as_deref(), Some("gh_1"));
        assert_eq!(db.deposit_owner(ALICE).unwrap(), None);

        // Sent by a stranger's address, to gh_1's own: credited to gh_1 with nothing linked.
        // gh_2 linked that sender, and is not paid for it.
        db.set_wallet("gh_2", Some(ALICE)).unwrap();
        let to_mine = Deposit {
            payee: Some("gh_1".to_owned()),
            ..deposit(1, 1_000_000_000)
        };
        db.record_block(10, "0xaa", &[to_mine], MAX).unwrap();
        assert_eq!(db.deposits_of("gh_1", None).unwrap().len(), 1);
        assert!(db.deposits_of("gh_2", Some(ALICE)).unwrap().is_empty());
        assert_eq!(db.credit_deposits(200.0, DAY).unwrap(), (1, 0));
        assert_eq!(balance(&state, "gh_1"), 200.0);
        assert_eq!(db.credit_deposits(200.0, DAY).unwrap(), (0, 0));
    }

    #[test]
    fn a_deposit_settled_by_hand_is_not_credited_when_its_sender_links() {
        let state = test_state(AuthMode::Github);
        let db = &state.db;
        db.record_block(10, "0xaa", &[deposit(1, 1_000_000_000)], MAX)
            .unwrap();
        // The operator's step after a manual grant (docs/self-host.md).
        db.with(|c| {
            c.execute(
                "UPDATE chain_deposits SET credited_at = 1, user_id = 'gh_1'
                 WHERE block_hash = '0xaa' AND event_index = 1",
                [],
            )
        })
        .unwrap();
        db.set_wallet("gh_1", Some(ALICE)).unwrap();
        assert!(!db.deposits_to_credit().unwrap());
        assert_eq!(db.credit_deposits(200.0, DAY).unwrap(), (0, 0));
        assert_eq!(balance(&state, "gh_1"), 0.0);
    }

    #[test]
    fn no_more_than_the_daily_limit_is_credited_in_24_hours() {
        let state = test_state(AuthMode::Github);
        let db = &state.db;
        db.set_wallet("gh_1", Some(ALICE)).unwrap();
        let tao = 1_000_000_000;
        let block = [
            deposit(1, 20 * tao),
            deposit(2, 20 * tao),
            deposit(3, 5 * tao),
        ];
        db.record_block(10, "0xaa", &block, MAX).unwrap();
        // 20, then 20 would make 40 and waits, then 5 makes 25.
        assert_eq!(db.credit_deposits(200.0, 30 * tao as i64).unwrap(), (2, 1));
        assert_eq!(balance(&state, "gh_1"), 25.0 * 200.0);
        // Still waiting, not held, and what was credited counts on the next pass.
        assert!(db.deposits_to_credit().unwrap());
        assert_eq!(db.credit_deposits(200.0, 30 * tao as i64).unwrap(), (0, 1));
        assert_eq!(
            db.deposits_of("gh_1", Some(ALICE)).unwrap()[1]["held"],
            false
        );
        // A day later the earlier credits have aged out.
        db.with(|c| {
            c.execute(
                "UPDATE chain_deposits SET credited_at = 1 WHERE credited_at IS NOT NULL",
                [],
            )
        })
        .unwrap();
        assert_eq!(db.credit_deposits(200.0, 30 * tao as i64).unwrap(), (1, 0));
        assert_eq!(balance(&state, "gh_1"), 45.0 * 200.0);
    }
}
