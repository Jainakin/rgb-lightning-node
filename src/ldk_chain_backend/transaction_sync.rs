use bitcoin::blockdata::transaction::Transaction;
use bitcoin::constants::ChainHash;
use bitcoin::{TxOut, Txid};
use lightning::chain::chaininterface::{BroadcasterInterface, ConfirmationTarget, FeeEstimator};
use lightning::chain::BestBlock;
use lightning::log_warn;
use lightning::routing::utxo::{UtxoFuture, UtxoLookup, UtxoLookupError, UtxoResult};
use lightning::util::logger::Logger;
use rgb_lib::wallet::IndexerProtocol as RgbLibIndexerProtocol;
use std::collections::HashMap;
use std::io;
use std::sync::atomic::AtomicU32;
use std::sync::Arc;
use std::time::Duration;

#[cfg(feature = "electrum")]
use {
    bitcoin::consensus::encode,
    electrum_client::{Client, ElectrumApi, Param},
    std::str::FromStr,
    std::sync::{Mutex, Weak},
};

#[cfg(feature = "esplora")]
use {
    esplora_client::blocking::BlockingClient as EsploraBlockingClient,
    esplora_client::Builder as EsploraBuilder, std::collections::BTreeMap,
};

use crate::disk::FilesystemLogger;
use crate::ldk::PeerGossipSync;

use super::{default_fee_buckets, fee_from_bucket, store_fee_estimates, MIN_FEERATE};

pub(crate) type IndexerSyncClient = rln_sync::IndexerSyncClient<FilesystemLogger>;

// All users of this connection share one request guard, including transaction sync.
#[cfg(feature = "electrum")]
struct ElectrumClient {
    raw: Arc<Client>,
    requests: Arc<Mutex<()>>,
}

#[cfg(feature = "electrum")]
impl ElectrumClient {
    fn request<T>(
        &self,
        call: impl FnOnce(&Client) -> Result<T, electrum_client::Error>,
    ) -> Result<T, electrum_client::Error> {
        let _guard = self.requests.lock()?;
        call(&self.raw)
    }
}

enum IndexerBackend {
    #[cfg(feature = "electrum")]
    Electrum(Arc<ElectrumClient>),
    #[cfg(feature = "esplora")]
    Esplora(Arc<EsploraBlockingClient>),
}

pub(crate) struct IndexerClient {
    backend: IndexerBackend,
    fees: Arc<HashMap<ConfirmationTarget, AtomicU32>>,
    handle: tokio::runtime::Handle,
    logger: Arc<FilesystemLogger>,
}

pub(crate) struct IndexerGossipVerifier {
    client: Arc<IndexerClient>,
    // The synchronizer owns its installed lookup.
    gossiper: std::sync::Weak<PeerGossipSync>,
    peer_manager_wake: Arc<dyn Fn() + Send + Sync>,
}

// Error for the catch-all arms of the protocol matches below: the `Electrum` and `Esplora` arms
// are behind their feature, so a catch-all is needed to cover `Bitcoind` and the protocol whose
// feature is disabled. It is not expected to be hit, since the protocol LDK is given comes from
// `check_indexer_url` without bitcoind credentials, which only detects electrum/esplora and only
// the ones enabled in rgb-lib (the same features as this crate's).
fn unsupported_protocol(protocol: RgbLibIndexerProtocol) -> io::Error {
    io::Error::other(format!("{protocol} support is not enabled"))
}

impl IndexerClient {
    pub(crate) fn new(
        server_url: String,
        protocol: RgbLibIndexerProtocol,
        handle: tokio::runtime::Handle,
        logger: Arc<FilesystemLogger>,
        background_tasks: &crate::ldk::BackgroundTasks,
        #[cfg(feature = "electrum")] requests: Arc<Mutex<()>>,
    ) -> io::Result<(Self, IndexerSyncClient)> {
        let fees = Arc::new(default_fee_buckets());
        let (backend, tx_sync) = match protocol {
            #[cfg(feature = "electrum")]
            RgbLibIndexerProtocol::Electrum => {
                let raw = Arc::new(Client::new(&server_url).map_err(|e| {
                    io::Error::other(format!("failed to connect to electrum server: {e}"))
                })?);
                let client = Arc::new(ElectrumClient { raw, requests });
                client.request(|c| c.server_features()).map_err(|e| {
                    io::Error::other(format!("failed to query electrum server features: {e}"))
                })?;
                let tx_sync = IndexerSyncClient::from_electrum_with_requests(
                    client.raw.clone(),
                    logger.clone(),
                    client.requests.clone(),
                )?;
                background_tasks.spawn(poll_electrum_fee_estimates(
                    fees.clone(),
                    Arc::downgrade(&client),
                    logger.clone(),
                ));
                (IndexerBackend::Electrum(client), tx_sync)
            }
            #[cfg(feature = "esplora")]
            RgbLibIndexerProtocol::Esplora => {
                let client = Arc::new(EsploraBuilder::new(&server_url).build_blocking());
                client.get_tip_hash().map_err(|e| {
                    io::Error::other(format!("failed to connect to esplora server: {e}"))
                })?;
                background_tasks.spawn(poll_esplora_fee_estimates(
                    Arc::downgrade(&fees),
                    Arc::downgrade(&client),
                    Arc::downgrade(&logger),
                ));
                (
                    IndexerBackend::Esplora(client),
                    IndexerSyncClient::from_esplora_url(server_url, logger.clone()),
                )
            }
            protocol => return Err(unsupported_protocol(protocol)),
        };

        Ok((
            Self {
                backend,
                fees,
                handle,
                logger,
            },
            tx_sync,
        ))
    }

    pub(crate) fn get_best_block(&self) -> io::Result<BestBlock> {
        match &self.backend {
            #[cfg(feature = "electrum")]
            IndexerBackend::Electrum(client) => {
                let tip = client
                    .request(|c| c.block_headers_subscribe())
                    .map_err(|e| {
                        io::Error::other(format!("failed to fetch electrum tip header: {e}"))
                    })?;
                Ok(BestBlock::new(tip.header.block_hash(), tip.height as u32))
            }
            #[cfg(feature = "esplora")]
            IndexerBackend::Esplora(client) => {
                let tip_hash = client.get_tip_hash().map_err(|e| {
                    io::Error::other(format!("failed to fetch esplora tip hash: {e}"))
                })?;
                let tip_height = client
                    .get_block_status(&tip_hash)
                    .map_err(|e| {
                        io::Error::other(format!("failed to fetch esplora tip status: {e}"))
                    })?
                    .height
                    .ok_or_else(|| io::Error::other("esplora tip block has no height"))?;
                Ok(BestBlock::new(tip_hash, tip_height))
            }
        }
    }

    fn tip_height(&self) -> io::Result<u32> {
        Ok(self.get_best_block()?.height)
    }

    // whether `txid`'s output at `vout` has not been spent yet. electrum has no way to query an
    // outpoint directly, so its unspent set is queried by script and filtered down to the outpoint
    fn is_output_unspent(&self, txid: &Txid, vout: usize, txout: &TxOut) -> io::Result<bool> {
        match &self.backend {
            #[cfg(feature = "electrum")]
            IndexerBackend::Electrum(client) => {
                let unspents = client
                    .request(|c| c.script_list_unspent(&txout.script_pubkey))
                    .map_err(|e| {
                        io::Error::other(format!("failed to fetch electrum unspents: {e}"))
                    })?;
                Ok(unspents
                    .iter()
                    .any(|unspent| unspent.tx_hash == *txid && unspent.tx_pos == vout))
            }
            #[cfg(feature = "esplora")]
            IndexerBackend::Esplora(client) => {
                // esplora queries the outpoint directly, so the output itself is not needed
                let _ = txout;
                let status = client.get_output_status(txid, vout as u64).map_err(|e| {
                    io::Error::other(format!("failed to fetch esplora output status: {e}"))
                })?;
                // an unknown output is treated as spent, so an announcement is never resolved
                // against an output the indexer cannot vouch for
                Ok(status.is_some_and(|status| !status.spent))
            }
        }
    }
}

impl IndexerGossipVerifier {
    pub(crate) fn new(
        client: Arc<IndexerClient>,
        gossiper: Arc<PeerGossipSync>,
        peer_manager_wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            client,
            gossiper: Arc::downgrade(&gossiper),
            peer_manager_wake,
        }
    }
}

impl UtxoLookup for IndexerGossipVerifier {
    fn get_utxo(&self, _chain_hash: &ChainHash, short_channel_id: u64) -> UtxoResult {
        // Only an admitted lookup keeps the synchronizer alive through resolution.
        let Some(gossiper) = self.gossiper.upgrade() else {
            return UtxoResult::Sync(Err(UtxoLookupError::UnknownTx));
        };
        let result = UtxoFuture::new();
        let future = result.clone();
        let client = self.client.clone();
        let peer_manager_wake = self.peer_manager_wake.clone();
        self.client.handle.spawn(async move {
            let lookup = tokio::task::spawn_blocking(move || {
                let height = (short_channel_id >> 40) as u32;
                let tx_index = ((short_channel_id >> 16) & 0x00ff_ffff) as usize;
                let vout = (short_channel_id & 0xffff) as usize;

                // like the block-sync gossip verifier, require the funding output to be buried by
                // at least six confirmations (with one block of headroom) before resolving it
                let tip_height = client
                    .tip_height()
                    .map_err(|_| UtxoLookupError::UnknownTx)?;
                if height + 5 > tip_height {
                    return Err(UtxoLookupError::UnknownTx);
                }

                let funding = match &client.backend {
                    #[cfg(feature = "electrum")]
                    IndexerBackend::Electrum(c) => {
                        match c
                            .request(|raw| electrum_txid_from_pos(raw, height as usize, tx_index))
                            .and_then(|txid| {
                                c.request(|raw| raw.transaction_get(&txid))
                                    .map(|tx| (txid, tx))
                            }) {
                            Ok((txid, tx)) => {
                                tx.output.get(vout).cloned().map(|txout| (txid, txout))
                            }
                            Err(_) => None,
                        }
                    }
                    #[cfg(feature = "esplora")]
                    IndexerBackend::Esplora(c) => c
                        .get_block_hash(height)
                        .and_then(|block_hash| c.get_txid_at_block_index(&block_hash, tx_index))
                        .and_then(|txid| match txid {
                            Some(txid) => c.get_tx_no_opt(&txid).map(|tx| Some((txid, tx))),
                            None => Ok(None),
                        })
                        .ok()
                        .flatten()
                        .and_then(|(txid, tx)| {
                            tx.output.get(vout).cloned().map(|txout| (txid, txout))
                        }),
                };

                let (txid, txout) = funding.ok_or(UtxoLookupError::UnknownTx)?;

                // like the block-sync gossip verifier, only resolve the announcement if the
                // funding output is still unspent, so closed channels don't enter the graph
                if !client
                    .is_output_unspent(&txid, vout, &txout)
                    .map_err(|_| UtxoLookupError::UnknownTx)?
                {
                    return Err(UtxoLookupError::UnknownTx);
                }

                Ok(txout)
            })
            .await
            .unwrap_or(Err(UtxoLookupError::UnknownTx));
            future.resolve(gossiper.network_graph(), &*gossiper, lookup);
            peer_manager_wake();
        });
        UtxoResult::Async(result)
    }
}

#[cfg(all(test, feature = "electrum"))]
mod gossip_tests;

#[cfg(feature = "electrum")]
fn electrum_txid_from_pos(
    client: &Client,
    height: usize,
    tx_pos: usize,
) -> Result<Txid, electrum_client::Error> {
    let value = client.raw_call(
        "blockchain.transaction.id_from_pos",
        [
            Param::Usize(height),
            Param::Usize(tx_pos),
            Param::Bool(true),
        ],
    )?;
    let txid = value
        .as_str()
        .or_else(|| value.get("tx_hash").and_then(serde_json::Value::as_str))
        .or_else(|| value.get("txid").and_then(serde_json::Value::as_str))
        .or_else(|| value.get("tx_id").and_then(serde_json::Value::as_str))
        .map(str::to_owned)
        .ok_or_else(|| electrum_client::Error::InvalidResponse(value.clone()))?;

    Txid::from_str(&txid).map_err(|_| electrum_client::Error::InvalidResponse(value))
}

impl FeeEstimator for IndexerClient {
    fn get_est_sat_per_1000_weight(&self, confirmation_target: ConfirmationTarget) -> u32 {
        fee_from_bucket(&self.fees, confirmation_target)
    }
}

impl BroadcasterInterface for IndexerClient {
    fn broadcast_transactions(&self, txs: &[&Transaction]) {
        match &self.backend {
            #[cfg(feature = "electrum")]
            IndexerBackend::Electrum(client) => {
                let txs = txs
                    .iter()
                    .map(|tx| encode::serialize(*tx))
                    .collect::<Vec<_>>();
                let client = client.clone();
                let logger = self.logger.clone();
                self.handle.spawn(async move {
                    let res = tokio::task::spawn_blocking(move || {
                        let mut last_error = None;
                        for tx in txs {
                            if let Err(e) = client.request(|c| c.transaction_broadcast_raw(&tx)) {
                                last_error = Some(e.to_string());
                            }
                        }
                        last_error.map_or(Ok(()), Err)
                    })
                    .await;

                    match res {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => {
                            log_warn!(
                                logger,
                                "Warning, failed to broadcast transaction(s) via electrum: {}",
                                e
                            );
                        }
                        Err(e) => {
                            log_warn!(
                                logger,
                                "Warning, failed to spawn electrum broadcaster task: {}",
                                e
                            );
                        }
                    }
                });
            }
            #[cfg(feature = "esplora")]
            IndexerBackend::Esplora(client) => {
                let txs = txs.iter().map(|tx| (*tx).clone()).collect::<Vec<_>>();
                let client = client.clone();
                let logger = self.logger.clone();
                self.handle.spawn(async move {
                    let res = tokio::task::spawn_blocking(move || {
                        let mut last_error = None;
                        for tx in txs {
                            if let Err(e) = client.broadcast(&tx) {
                                last_error = Some(e.to_string());
                            }
                        }
                        last_error.map_or(Ok(()), Err)
                    })
                    .await;

                    match res {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => {
                            log_warn!(
                                logger,
                                "Warning, failed to broadcast transaction(s) via esplora: {}",
                                e
                            );
                        }
                        Err(e) => {
                            log_warn!(
                                logger,
                                "Warning, failed to spawn esplora broadcaster task: {}",
                                e
                            );
                        }
                    }
                });
            }
        }
    }
}

#[cfg(feature = "electrum")]
async fn poll_electrum_fee_estimates(
    fees: Arc<HashMap<ConfirmationTarget, AtomicU32>>,
    client: Weak<ElectrumClient>,
    logger: Arc<FilesystemLogger>,
) {
    loop {
        let Some(client) = client.upgrade() else {
            return;
        };
        // Await each blocking call separately. Shutdown during one estimate
        // must not leave a detached worker starting the remaining requests.
        let res = async {
            let mut rates = [0.0; 4];
            for (rate, target) in rates.iter_mut().zip([144, 18, 6, 2]) {
                let client = client.clone();
                // A blocking worker can outlive this future while queued for the RPC turn.
                // Claim this estimate only after acquiring the shared request mutex.
                let permit = Arc::new(());
                let ticket = Arc::downgrade(&permit);
                let estimate = tokio::task::spawn_blocking(move || {
                    client.request(|c| {
                        let Some(_claim) = ticket.upgrade() else {
                            return Ok(None);
                        };
                        c.estimate_fee(target, None).map(Some)
                    })
                })
                .await?;
                drop(permit);
                match estimate {
                    Ok(Some(value)) => *rate = value,
                    Ok(None) => return Ok(Ok(None)),
                    Err(error) => return Ok::<_, tokio::task::JoinError>(Err(error)),
                }
            }
            Ok(Ok(Some(rates)))
        }
        .await;
        drop(client);

        match res {
            Ok(Ok(None)) => return,
            Ok(Ok(Some([background, normal, high_prio, very_high_prio]))) => {
                let background_estimate = fee_rate_from_btc_per_kb(background, MIN_FEERATE);
                let normal_estimate = fee_rate_from_btc_per_kb(normal, 2000);
                let high_prio_estimate = fee_rate_from_btc_per_kb(high_prio, 5000);
                let very_high_prio_estimate = fee_rate_from_btc_per_kb(very_high_prio, 50000);

                store_fee_estimates(
                    &fees,
                    background_estimate,
                    normal_estimate,
                    high_prio_estimate,
                    very_high_prio_estimate,
                    MIN_FEERATE,
                );
            }
            Ok(Err(e)) => {
                log_warn!(logger, "Error getting fee estimate from electrum: {}", e);
            }
            Err(e) => {
                log_warn!(logger, "Error polling electrum fee estimates: {}", e);
            }
        }

        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

#[cfg(all(test, feature = "esplora"))]
mod esplora_fee_tests;

#[cfg(feature = "esplora")]
async fn poll_esplora_fee_estimates(
    fees: std::sync::Weak<HashMap<ConfirmationTarget, AtomicU32>>,
    client: std::sync::Weak<EsploraBlockingClient>,
    logger: std::sync::Weak<FilesystemLogger>,
) {
    // JoinSet shutdown drops this future. A queued blocking job must still claim a
    // live poller and client before dispatch, even if the indexer itself survives.
    let live = Arc::new(());
    loop {
        // esplora-client 0.12 backs off from 256 ms, doubling per retry. Keep
        // that wait cancellable instead of letting get_fee_estimates retry in
        // an already running blocking task. Only the fee request uses this copy.
        let mut delay = Duration::from_millis(256);
        let mut retries = 0;
        let res = loop {
            let request = tokio::task::spawn_blocking({
                let client = client.clone();
                let live = Arc::downgrade(&live);
                move || {
                    let client = client.upgrade()?;
                    let mut attempt = (*client).clone();
                    let limit = std::mem::take(&mut attempt.max_retries);
                    let _claim = live.upgrade()?;
                    Some((attempt.get_fee_estimates(), limit))
                }
            });
            match request.await {
                Ok(None) => return,
                Ok(Some((Err(esplora_client::Error::HttpResponse { status, .. }), limit)))
                    if retries < limit
                        && esplora_client::RETRYABLE_ERROR_CODES.contains(&status) =>
                {
                    tokio::time::sleep(delay).await;
                    delay *= 2;
                    retries += 1;
                }
                Ok(Some((result, _))) => break Ok(result),
                Err(e) => break Err(e),
            }
        };

        {
            let (Some(fees), Some(logger)) = (fees.upgrade(), logger.upgrade()) else {
                return;
            };
            match res {
                Ok(Ok(estimate_map)) => {
                    let estimate_map =
                        BTreeMap::from_iter(estimate_map.iter().map(|(k, v)| (*k, *v)));
                    let background_estimate =
                        estimate_fee_rate_sat_per_kw(&estimate_map, 144, MIN_FEERATE);
                    let normal_estimate = estimate_fee_rate_sat_per_kw(&estimate_map, 18, 2000);
                    let high_prio_estimate = estimate_fee_rate_sat_per_kw(&estimate_map, 6, 5000);
                    let very_high_prio_estimate =
                        estimate_fee_rate_sat_per_kw(&estimate_map, 2, 50000);

                    store_fee_estimates(
                        &fees,
                        background_estimate,
                        normal_estimate,
                        high_prio_estimate,
                        very_high_prio_estimate,
                        MIN_FEERATE,
                    );
                }
                Ok(Err(e)) => {
                    log_warn!(logger, "Error getting fee estimate from esplora: {}", e)
                }
                Err(e) => log_warn!(logger, "Error polling esplora fee estimates: {}", e),
            }
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

#[cfg(feature = "esplora")]
fn estimate_fee_rate_sat_per_kw(
    estimate_map: &BTreeMap<u16, f64>,
    blocks: u16,
    default: u32,
) -> u32 {
    let Some(sat_per_vb) = interpolate_fee_rate(estimate_map, blocks) else {
        return default;
    };
    std::cmp::max((sat_per_vb * 250.0).round() as u32, MIN_FEERATE)
}

#[cfg(feature = "esplora")]
fn interpolate_fee_rate(estimate_map: &BTreeMap<u16, f64>, blocks: u16) -> Option<f64> {
    if blocks == 0 || estimate_map.is_empty() {
        return None;
    }

    if let Some(estimate) = estimate_map.get(&blocks) {
        return Some(*estimate);
    }

    let lower_key = estimate_map.range(..blocks).next_back().map(|(k, _)| *k);
    let upper_key = estimate_map.range(blocks..).next().map(|(k, _)| *k);

    match (lower_key, upper_key) {
        (Some(x1), Some(x2)) if x1 != x2 => {
            let y1 = estimate_map[&x1];
            let y2 = estimate_map[&x2];
            Some(y1 + (blocks as f64 - x1 as f64) / (x2 as f64 - x1 as f64) * (y2 - y1))
        }
        (Some(x), _) | (_, Some(x)) => estimate_map.get(&x).copied(),
        _ => None,
    }
}

#[cfg(feature = "electrum")]
// electrum reports a negative feerate when it has no estimate available
fn fee_rate_from_btc_per_kb(feerate_btc_per_kb: f64, default: u32) -> u32 {
    if !feerate_btc_per_kb.is_finite() || feerate_btc_per_kb.is_sign_negative() {
        return default;
    }
    std::cmp::max(
        (feerate_btc_per_kb * 100_000_000.0 / 4.0).round() as u32,
        MIN_FEERATE,
    )
}

#[cfg(all(test, feature = "electrum"))]
#[test]
fn released_electrum_client_ends_fee_polling_without_a_request_or_retry() {
    use futures::FutureExt;

    let dir = tempfile::tempdir().unwrap();
    let logger = Arc::new(FilesystemLogger::new(dir.path().to_owned()));
    let poller = poll_electrum_fee_estimates(
        Arc::new(default_fee_buckets()),
        std::sync::Weak::<ElectrumClient>::new(),
        logger,
    );
    assert_eq!(poller.now_or_never(), Some(()));
}

// Construct the real poller independently of the initial feature request so the
// test can own the request mutex before the first estimate is scheduled.
#[cfg(all(test, feature = "electrum"))]
pub(crate) async fn electrum_poller_for_test(
    raw: Arc<Client>,
    requests: Arc<Mutex<()>>,
    logger: Arc<FilesystemLogger>,
) {
    let client = Arc::new(ElectrumClient { raw, requests });
    poll_electrum_fee_estimates(
        Arc::new(default_fee_buckets()),
        Arc::downgrade(&client),
        logger,
    )
    .await;
}
