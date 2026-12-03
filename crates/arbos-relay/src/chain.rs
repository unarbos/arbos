//! Reading the Bittensor chain for the deposit watcher (`deposits.rs`): finalized blocks only,
//! over plain JSON-RPC on HTTPS. Nothing here signs or holds a key. The wallet crate has a
//! chain client of its own, but it is the apps' alone (CI checks its dependents), so the relay
//! reads the chain itself.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::value::RawValue;
use subxt::backend::LegacyBackend;
use subxt::config::SubstrateConfig;
use subxt::events::Phase;
use subxt::utils::AccountId32;
use subxt::OnlineClient;

type Api = OnlineClient<SubstrateConfig>;

struct HttpRpc {
    url: String,
    http: reqwest::Client,
}

impl subxt::rpcs::RpcClientT for HttpRpc {
    fn request_raw<'a>(
        &'a self,
        method: &'a str,
        params: Option<Box<RawValue>>,
    ) -> subxt::rpcs::client::RawRpcFuture<'a, Box<RawValue>> {
        Box::pin(async move {
            let client_err = |e: String| subxt::rpcs::Error::Client(e.into());
            let body = format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":{},"params":{}}}"#,
                serde_json::Value::from(method),
                params.as_deref().map(RawValue::get).unwrap_or("[]")
            );
            let text = self
                .http
                .post(&self.url)
                .header("content-type", "application/json")
                .timeout(Duration::from_secs(30))
                .body(body)
                .send()
                .await
                .map_err(|e| client_err(e.to_string()))?
                .text()
                .await
                .map_err(|e| client_err(e.to_string()))?;
            // `result` may legitimately be null (absent storage): check `error` first.
            #[derive(Deserialize)]
            struct Failure {
                error: Option<serde_json::Value>,
            }
            #[derive(Deserialize)]
            struct Success {
                result: Box<RawValue>,
            }
            let de = subxt::rpcs::Error::Deserialization;
            if let Some(e) = serde_json::from_str::<Failure>(&text).map_err(de)?.error {
                return Err(client_err(format!("{method}: {e}")));
            }
            Ok(serde_json::from_str::<Success>(&text).map_err(de)?.result)
        })
    }

    fn subscribe_raw<'a>(
        &'a self,
        _sub: &'a str,
        _params: Option<Box<RawValue>>,
        _unsub: &'a str,
    ) -> subxt::rpcs::client::RawRpcFuture<'a, subxt::rpcs::client::RawRpcSubscription> {
        Box::pin(async {
            Err(subxt::rpcs::Error::Client(
                "no subscriptions over HTTP".into(),
            ))
        })
    }
}

pub(crate) fn ss58(account: &[u8; 32]) -> String {
    AccountId32(*account).to_string()
}

/// TAO that arrived at a treasury address in one finalized block, read from the block's
/// events, so a transfer made through a proxy, a batch or a multisig is seen like any other.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Deposit {
    /// The event's position in its block: with the block hash, the deposit's identity.
    pub index: u32,
    /// The account the TAO left.
    pub from: String,
    /// What moved, in rao. For stake: what selling it into its pool in that block would have
    /// paid, after the pool's fee.
    pub rao: u64,
    /// Stake handed over instead of TAO: its subnet and the alpha, in rao.
    pub stake: Option<(u16, u64)>,
    /// Stake whose sale would move its pool's price too far: never credited from here.
    pub thin: bool,
    /// The extrinsic it was made in, by its position in the block: with the block number, how
    /// an explorer names the transaction (`<block>-<extrinsic>`).
    pub extrinsic: Option<u32>,
    /// The user whose own deposit address it arrived at. `None`: it arrived at the treasury,
    /// and is for whoever linked the address it came from.
    pub payee: Option<String>,
}

/// Whose an address that takes deposits is.
pub enum Recipient {
    /// The one treasury address: a deposit there is told apart by its sender.
    Treasury,
    /// A user's own deposit address.
    Person(String),
}

/// Selling one deposit's alpha may cost this share of its value in slippage, in parts per
/// hundred. Above it the deposit is held for a person: the pool is too shallow for the amount.
/// Per deposit only: many deposits on one subnet, sold together, slip more than each alone.
const MAX_SLIPPAGE_PCT: u128 = 1;

/// A `SubtensorModule` event that hands stake over, reduced to what a deposit needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stake {
    /// `StakeAdded`: `alpha` arrived under `coldkey` at `hotkey` on `netuid`.
    Added {
        coldkey: [u8; 32],
        hotkey: [u8; 32],
        netuid: u16,
        alpha: u64,
    },
    /// `StakeTransferred`: `from` handed `to` stake at `hotkey`, landing on `netuid`.
    Transferred {
        from: [u8; 32],
        to: [u8; 32],
        hotkey: [u8; 32],
        netuid: u16,
    },
}

/// Each stake transfer's position and alpha, given the stake events as (extrinsic, event).
/// `StakeTransferred` carries a TAO figure at the spot price, not the alpha. The alpha is in the
/// `StakeAdded` Subtensor emits for the receiving coldkey just before it, in the same extrinsic,
/// whether the stake stayed on its subnet or crossed to another. Each `StakeAdded` answers one
/// transfer, the nearest after it. A transfer with none is `None`: the runtime changed shape.
fn stake_transfers(events: &[(Option<u32>, Stake)]) -> Vec<(usize, Option<u64>)> {
    let mut used = HashSet::new();
    let mut out = Vec::new();
    for (i, (extrinsic, ev)) in events.iter().enumerate() {
        let Stake::Transferred {
            to, hotkey, netuid, ..
        } = ev
        else {
            continue;
        };
        let added = (0..i).rev().find_map(|j| match events[j] {
            (
                x,
                Stake::Added {
                    coldkey,
                    hotkey: h,
                    netuid: n,
                    alpha,
                },
            ) if x.is_some()
                && x == *extrinsic
                && (coldkey, h, n) == (*to, *hotkey, *netuid)
                && !used.contains(&j) =>
            {
                Some((j, alpha))
            }
            _ => None,
        });
        out.push((i, added.map(|(j, alpha)| (used.insert(j), alpha).1)));
    }
    out
}

/// Is `slippage` more than [`MAX_SLIPPAGE_PCT`] of the sale's value before slippage?
fn slips_too_far(paid: u64, slippage: u64) -> bool {
    slippage as u128 * 100 > (paid as u128 + slippage as u128) * MAX_SLIPPAGE_PCT
}

/// The positions of the transfers that count, given each event's (extrinsic, pallet, name) in
/// block order. A `Balances.Transfer` counts when it ran in an extrinsic that emitted no
/// `SubtensorModule` event. Handing stake to another coldkey across subnets pays that coldkey
/// TAO and stakes it away again in the same extrinsic (Subtensor `transition_stake_internal`),
/// so the treasury is left holding alpha, not the TAO the transfer shows. Every stake call
/// emits a `SubtensorModule` event; a plain transfer, alone or in a batch, a proxy or a
/// multisig, emits none. A transfer outside any extrinsic is nobody's payment.
fn transfers_that_count(events: &[(Option<u32>, &str, &str)]) -> Vec<usize> {
    let staking: HashSet<u32> = events
        .iter()
        .filter(|e| e.1 == "SubtensorModule")
        .filter_map(|e| e.0)
        .collect();
    (0..events.len())
        .filter(|&i| {
            let (extrinsic, pallet, name) = events[i];
            (pallet, name) == ("Balances", "Transfer")
                && extrinsic.is_some_and(|x| !staking.contains(&x))
        })
        .collect()
}

/// A chain node by URL.
#[derive(Clone)]
pub struct Chain(Api);

impl Chain {
    pub async fn connect(url: &str, http: reqwest::Client) -> anyhow::Result<Self> {
        let rpc = subxt::rpcs::RpcClient::new(HttpRpc {
            url: url.to_owned(),
            http,
        });
        let backend = LegacyBackend::builder().build(rpc);
        Ok(Self(Api::from_backend(Arc::new(backend)).await?))
    }

    /// The newest finalized block. Nothing above it is ever read.
    pub async fn finalized(&self) -> anyhow::Result<u64> {
        Ok(self.0.at_current_block().await?.block_number())
    }

    /// Block `number`'s hash and every TAO payment in it, as `(to, deposit)`. An event that
    /// does not decode is an error, never skipped: a runtime that changed an event's shape must
    /// stop the watcher, not lose deposits.
    async fn payments(&self, number: u64) -> anyhow::Result<(String, Vec<([u8; 32], Deposit)>)> {
        let at = self.0.at_block(number).await?;
        let hash = format!("0x{}", hex::encode(at.block_hash().0));
        let events = at.events().fetch().await?;
        let events = events.iter().collect::<Result<Vec<_>, _>>()?;
        let kinds: Vec<_> = events
            .iter()
            .map(|ev| {
                let extrinsic = match ev.phase() {
                    Phase::ApplyExtrinsic(i) => Some(i),
                    _ => None,
                };
                (extrinsic, ev.pallet_name(), ev.event_name())
            })
            .collect();
        let mut out = Vec::new();
        for i in transfers_that_count(&kinds) {
            let ev = &events[i];
            let (from, to, rao) = ev.decode_fields_unchecked_as::<([u8; 32], [u8; 32], u64)>()?;
            // More than the database's integer holds is no real transfer: stop, like any event
            // that does not decode.
            anyhow::ensure!(rao <= i64::MAX as u64, "a transfer of {rao} rao");
            // A transfer of nothing is not a deposit.
            if rao > 0 {
                let from = ss58(&from);
                out.push((
                    to,
                    Deposit {
                        index: ev.index(),
                        from,
                        rao,
                        stake: None,
                        thin: false,
                        extrinsic: kinds[i].0,
                        payee: None,
                    },
                ));
            }
        }
        // Stake handed over: the alpha now, its worth in TAO when the payee is known.
        let mut stake = Vec::new();
        for ev in events
            .iter()
            .filter(|ev| ev.pallet_name() == "SubtensorModule")
        {
            let extrinsic = match ev.phase() {
                Phase::ApplyExtrinsic(i) => Some(i),
                _ => None,
            };
            let decoded = match ev.event_name() {
                "StakeAdded" => {
                    let (coldkey, hotkey, _tao, alpha, netuid, _fee) = ev
                        .decode_fields_unchecked_as::<([u8; 32], [u8; 32], u64, u64, u16, u64)>()?;
                    Stake::Added {
                        coldkey,
                        hotkey,
                        netuid,
                        alpha,
                    }
                }
                "StakeTransferred" => {
                    let (from, to, hotkey, _origin, netuid, _tao) = ev
                        .decode_fields_unchecked_as::<([u8; 32], [u8; 32], [u8; 32], u16, u16, u64)>(
                    )?;
                    Stake::Transferred {
                        from,
                        to,
                        hotkey,
                        netuid,
                    }
                }
                _ => continue,
            };
            stake.push((extrinsic, ev.index(), decoded));
        }
        let kinds: Vec<_> = stake.iter().map(|&(x, _, ev)| (x, ev)).collect();
        for (i, alpha) in stake_transfers(&kinds) {
            let (
                extrinsic,
                index,
                Stake::Transferred {
                    from, to, netuid, ..
                },
            ) = stake[i]
            else {
                unreachable!("stake_transfers answers for transfers only")
            };
            let alpha = alpha.ok_or_else(|| {
                anyhow::anyhow!("a stake transfer with no StakeAdded beside it (event {index})")
            })?;
            if alpha > 0 {
                out.push((
                    to,
                    Deposit {
                        index,
                        from: ss58(&from),
                        rao: 0,
                        stake: Some((netuid, alpha)),
                        thin: false,
                        extrinsic,
                        payee: None,
                    },
                ));
            }
        }
        Ok((hash, out))
    }

    /// What selling `alpha` on `netuid` would pay in block `number`, as `(tao, slippage)` in
    /// rao: Subtensor's own simulation (`SwapRuntimeApi`), against the pool as that block left
    /// it. The reply is `SimSwapResult`, six `u64`s: TAO out first, TAO slippage fifth.
    async fn sale(&self, number: u64, netuid: u16, alpha: u64) -> anyhow::Result<(u64, u64)> {
        let at = self.0.at_block(number).await?;
        let args = [&netuid.to_le_bytes()[..], &alpha.to_le_bytes()[..]].concat();
        let reply = at
            .runtime_apis()
            .call_raw("SwapRuntimeApi_sim_swap_alpha_for_tao", Some(&args))
            .await?;
        anyhow::ensure!(
            reply.len() == 48,
            "a sale simulation of {} bytes",
            reply.len()
        );
        let field = |i: usize| u64::from_le_bytes(reply[i * 8..i * 8 + 8].try_into().unwrap());
        Ok((field(0), field(4)))
    }

    /// Block `number`'s hash and what it paid an address `ours` knows, each deposit with its
    /// payee. `ours` is asked about every address paid in the block; its failure is the
    /// block's, never a deposit passed over. The caller keeps `number` at or below
    /// [`Chain::finalized`].
    pub async fn deposits(
        &self,
        number: u64,
        ours: &(dyn Fn(&str) -> anyhow::Result<Option<Recipient>> + Sync),
    ) -> anyhow::Result<(String, Vec<Deposit>)> {
        let (hash, payments) = self.payments(number).await?;
        let mut paid = Vec::new();
        for (to, mut deposit) in payments {
            match ours(&ss58(&to))? {
                None => continue,
                Some(Recipient::Treasury) => {}
                Some(Recipient::Person(user)) => deposit.payee = Some(user),
            }
            if let Some((netuid, alpha)) = deposit.stake {
                let (tao, slippage) = self.sale(number, netuid, alpha).await?;
                anyhow::ensure!(tao <= i64::MAX as u64, "a stake sale of {tao} rao");
                deposit.rao = tao;
                // Stake a sale would pay nothing for is held too: a person looks at it.
                deposit.thin = tao == 0 || slips_too_far(tao, slippage);
            }
            paid.push(deposit);
        }
        Ok((hash, paid))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_transfer_beside_a_stake_event_in_its_extrinsic_does_not_count() {
        let transfer = |x| (x, "Balances", "Transfer");
        let staked = |x| (x, "SubtensorModule", "StakeTransferred");
        let fee = (Some(1), "TransactionPayment", "TransactionFeePaid");
        assert_eq!(transfers_that_count(&[transfer(Some(1)), fee]), [0]);
        assert!(transfers_that_count(&[transfer(Some(1)), staked(Some(1))]).is_empty());
        assert!(transfers_that_count(&[staked(Some(1)), transfer(Some(1))]).is_empty());
        // The same two in different extrinsics of one block.
        assert_eq!(
            transfers_that_count(&[transfer(Some(1)), staked(Some(2))]),
            [0]
        );
        // Outside any extrinsic.
        assert!(transfers_that_count(&[transfer(None)]).is_empty());
    }

    #[test]
    fn a_stake_transfer_takes_its_alpha_from_the_stake_added_beside_it() {
        let (a, t, h) = ([1; 32], [2; 32], [3; 32]);
        let added = |coldkey, alpha| Stake::Added {
            coldkey,
            hotkey: h,
            netuid: 64,
            alpha,
        };
        let moved = Stake::Transferred {
            from: a,
            to: t,
            hotkey: h,
            netuid: 64,
        };
        // Two transfers in one batch: each takes its own, in order.
        let batch = [
            (Some(1), added(t, 5)),
            (Some(1), moved),
            (Some(1), added(t, 7)),
            (Some(1), moved),
        ];
        assert_eq!(stake_transfers(&batch), [(1, Some(5)), (3, Some(7))]);
        // Stake added for someone else, in another extrinsic, or after the transfer is not it.
        for stray in [
            [(Some(1), added(a, 5)), (Some(1), moved)],
            [(Some(2), added(t, 5)), (Some(1), moved)],
            [(Some(1), moved), (Some(1), added(t, 5))],
            [(None, added(t, 5)), (None, moved)],
        ] {
            assert_eq!(stake_transfers(&stray).last().unwrap().1, None);
        }
    }

    #[test]
    fn slippage_past_one_percent_of_the_sale_is_too_far() {
        assert!(!slips_too_far(99, 1));
        assert!(slips_too_far(98, 1));
        assert!(!slips_too_far(1_000_000_000, 0));
        assert!(!slips_too_far(u64::MAX, u64::MAX / 100));
    }

    /// Live, on an archive node: root stake sells at par, a large sale slips too far, and a
    /// stake transfer that happened decodes with its alpha and its worth.
    #[tokio::test]
    #[ignore = "needs the network"]
    async fn live_stake_sales_simulate_and_transfers_decode() {
        let url = std::env::var("ARBOS_CHAIN_RPC").expect("ARBOS_CHAIN_RPC");
        let chain = Chain::connect(&url, reqwest::Client::new()).await.unwrap();
        let head = chain.finalized().await.unwrap();
        assert_eq!(
            chain.sale(head, 0, 1_000_000_000).await.unwrap(),
            (1_000_000_000, 0)
        );
        let (small, slip_small) = chain.sale(head, 64, 1_000_000_000).await.unwrap();
        let (large, slip_large) = chain.sale(head, 64, 1_000_000_000_000_000).await.unwrap();
        println!("subnet 64: 1 alpha pays {small} rao; 1M alpha pays {large} rao");
        assert!(small > 0 && !slips_too_far(small, slip_small));
        assert!(slips_too_far(large, slip_large));
        // A stake transfer that happened: 201.723987 alpha on subnet 62, in block 9,632,228.
        let (_, paid) = chain.payments(9_632_228).await.unwrap();
        let (to, d) = paid.iter().find(|(_, d)| d.stake.is_some()).unwrap();
        assert_eq!(d.stake, Some((62, 201_723_987_000)));
        let to = ss58(to);
        let theirs = |a: &str| Ok((a == to).then_some(Recipient::Treasury));
        let (_, mine) = chain.deposits(9_632_228, &theirs).await.unwrap();
        let mine = mine.iter().find(|m| m.index == d.index).unwrap();
        assert_eq!((mine.rao, mine.thin), (1_338_286_665, false));
    }

    /// Live: recent finalized Finney blocks decode, and hold TAO transfers.
    /// `ARBOS_CHAIN_RPC=https://archive.chain.opentensor.ai cargo test -p arbos-relay live_ -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "needs the network"]
    async fn live_recent_blocks_decode() {
        let url = std::env::var("ARBOS_CHAIN_RPC").expect("ARBOS_CHAIN_RPC");
        let chain = Chain::connect(&url, reqwest::Client::new()).await.unwrap();
        let head = chain.finalized().await.unwrap();
        let mut tao = 0;
        for n in (head - 40..=head).rev() {
            for (to, d) in chain.payments(n).await.unwrap().1 {
                if d.stake.is_some() {
                    continue;
                }
                tao += 1;
                // And through the public door, as that payee's treasury.
                let to = ss58(&to);
                let theirs = |a: &str| Ok((a == to).then_some(Recipient::Treasury));
                let (_, mine) = chain.deposits(n, &theirs).await.unwrap();
                assert!(mine.contains(&d));
            }
        }
        println!("{tao} TAO transfers in 41 blocks");
        assert!(tao > 0, "no TAO transfer in 41 blocks");
    }
}
