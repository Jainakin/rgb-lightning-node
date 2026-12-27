// The CLI and the in-process adapter share these tests. No running node or indexer is required.
use super::BackgroundTasks;
use crate::disk::FilesystemLogger;
use crate::ldk_chain_backend::{sync_chain_data, transaction_sync::IndexerClient};
use bitcoin::block::Header;
use bitcoin::hashes::Hash;
use bitcoin::{BlockHash, ScriptBuf, Txid};
use electrum_client::{Client, ElectrumApi, ToElectrumScriptHash};
use lightning::chain::transaction::{OutPoint, TransactionData};
use lightning::chain::{Confirm, Filter, WatchedOutput};
use lightning::util::logger::{Logger, Record};
use lightning_transaction_sync::TxSyncError;
use rgb_lib::wallet::IndexerProtocol;
use rln_sync::IndexerSyncClient;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::timeout;

const TIP: &str = "blockchain.headers.subscribe";
const ESTIMATE: &str = "blockchain.estimatefee";
const TX: &str = "blockchain.transaction.get";
const HISTORY: &str = "blockchain.scripthash.get_history";
const LIMIT: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Pause {
    entered: Notify,
    resume: Notify,
}

struct Indexer {
    url: String,
    estimates: Arc<Notify>,
    requests: JoinHandle<Vec<Value>>,
}

impl Indexer {
    // Accept exactly one connection. This also catches clients that reopen by URL.
    async fn start(refuse: Option<&'static str>) -> Self {
        Self::with_pause(refuse, None).await
    }

    async fn with_pause(
        refuse: Option<&'static str>,
        mut pause: Option<(&'static str, Arc<Pause>)>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("tcp://{}", listener.local_addr().unwrap());
        let estimates = Arc::new(Notify::new());
        let done = estimates.clone();
        let requests = tokio::spawn(async move {
            let (stream, _) = timeout(LIMIT, listener.accept()).await.unwrap().unwrap();
            drop(listener);
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            let mut calls = Vec::new();
            while let Some(line) = timeout(LIMIT, lines.next_line()).await.unwrap().unwrap() {
                let call: Value = serde_json::from_str(&line).unwrap();
                let method = call["method"].as_str().unwrap();
                if pause.as_ref().is_some_and(|(paused, _)| *paused == method) {
                    let (_, gate) = pause.take().unwrap();
                    gate.entered.notify_one();
                    timeout(LIMIT, gate.resume.notified()).await.unwrap();
                }
                let mut reply = json!({"id": call["id"], "jsonrpc": "2.0"});
                if Some(method) == refuse || method == TX {
                    reply["error"] = json!("unavailable");
                } else {
                    reply["result"] = match method {
                        "server.version" => json!(["fixture", "1.4"]),
                        "server.features" => json!({
                            "server_version": "fixture", "genesis_hash": "00".repeat(32),
                            "protocol_min": "1.4", "protocol_max": "1.4"
                        }),
                        TIP => json!({"height": 321, "hex": "02".repeat(80)}),
                        ESTIMATE => json!(0.0002),
                        HISTORY => json!([]),
                        "server.ping" => Value::Null,
                        _ => panic!("unexpected call: {call}"),
                    };
                }
                write
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
                if method == ESTIMATE && call["params"] == json!([2]) {
                    done.notify_one();
                }
                calls.push(call);
            }
            calls
        });
        Self {
            url,
            estimates,
            requests,
        }
    }
}

#[derive(Default)]
struct Tips(Mutex<Vec<u32>>, Option<Arc<Probe>>);

struct Probe {
    client: Arc<Client>,
    requests: Arc<Mutex<()>>,
    calls: AtomicUsize,
}

impl Probe {
    fn reenter(&self) {
        let _request = self
            .requests
            .try_lock()
            .expect("callback held the RPC lock");
        self.client.ping().unwrap();
        self.calls.fetch_add(1, Ordering::Relaxed);
    }
}

impl Logger for Probe {
    fn log(&self, _: Record) {
        self.reenter();
    }
}

impl Confirm for Tips {
    fn transactions_confirmed(&self, _: &Header, _: &TransactionData, _: u32) {
        panic!("no transactions in fixture");
    }
    fn transaction_unconfirmed(&self, _: &Txid) {
        panic!("no prior transactions in fixture");
    }
    fn best_block_updated(&self, _: &Header, height: u32) {
        if let Some(probe) = &self.1 {
            probe.reenter();
        }
        self.0.lock().unwrap().push(height);
    }
    fn get_relevant_txids(&self) -> Vec<(Txid, u32, Option<BlockHash>)> {
        Vec::new()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn injected_connection_forwards_both_watches_and_the_tip() {
    let server = Indexer::start(None).await;
    let dir = tempfile::tempdir().unwrap();
    let logger = Arc::new(FilesystemLogger::new(dir.path().into()));
    let client = Arc::new(Client::new(&server.url).unwrap());
    let sync = IndexerSyncClient::from_electrum(client.clone(), logger).unwrap();
    assert!(Arc::ptr_eq(&client, &sync.electrum_client().unwrap()));
    let alive = Arc::downgrade(&client);
    drop(client);

    let txid = Txid::from_byte_array([7; 32]);
    let script = ScriptBuf::from_bytes(vec![0x51]);
    let history = json!([script.to_electrum_scripthash()]);
    sync.register_tx(&txid, &script);
    sync.register_output(WatchedOutput {
        block_hash: None,
        outpoint: OutPoint { txid, index: 1 },
        script_pubkey: script,
    });
    let tips = Arc::new(Tips::default());
    sync_chain_data(Arc::new(sync), vec![tips.clone()])
        .await
        .unwrap();
    assert_eq!(*tips.0.lock().unwrap(), [321]);
    assert!(alive.upgrade().is_none());
    let calls = server.requests.await.unwrap();
    assert!(calls
        .iter()
        .any(|c| c["method"] == TX && c["params"][0] == txid.to_string()));
    assert!(calls
        .iter()
        .any(|c| c["method"] == HISTORY && c["params"] == history));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_shares_one_client_and_stops_its_fee_task() {
    let server = Indexer::start(None).await;
    let dir = tempfile::tempdir().unwrap();
    let logger = Arc::new(FilesystemLogger::new(dir.path().into()));
    let logs = Arc::downgrade(&logger);
    let tasks = BackgroundTasks::default();
    let (indexer, sync) = IndexerClient::new(
        server.url,
        IndexerProtocol::Electrum,
        tokio::runtime::Handle::current(),
        logger,
        &tasks,
        Arc::default(),
    )
    .unwrap();
    let alive = Arc::downgrade(&sync.electrum_client().unwrap());
    timeout(LIMIT, server.estimates.notified()).await.unwrap();
    tasks.shutdown().await;
    drop(sync);
    assert_eq!(indexer.get_best_block().unwrap().height, 321);
    assert!(alive.upgrade().is_some());
    drop(indexer);
    let calls = server.requests.await.unwrap();
    assert!(alive.upgrade().is_none());
    assert!(logs.upgrade().is_none());
    let targets: Vec<_> = calls
        .iter()
        .filter(|c| c["method"] == ESTIMATE)
        .map(|c| c["params"].clone())
        .collect();
    assert_eq!(targets, [json!([144]), json!([18]), json!([6]), json!([2])]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_handshake_or_feature_query_never_starts_polling() {
    for (refuse, context) in [
        ("server.version", "failed to connect to electrum server"),
        (
            "server.features",
            "failed to query electrum server features",
        ),
    ] {
        let server = Indexer::start(Some(refuse)).await;
        let dir = tempfile::tempdir().unwrap();
        let logger = Arc::new(FilesystemLogger::new(dir.path().into()));
        let tasks = BackgroundTasks::default();
        let err = IndexerClient::new(
            server.url,
            IndexerProtocol::Electrum,
            tokio::runtime::Handle::current(),
            logger,
            &tasks,
            Arc::default(),
        )
        .err()
        .unwrap();
        assert_eq!(err.kind(), std::io::ErrorKind::Other);
        assert_eq!(
            err.to_string(),
            format!(r#"{context}: Electrum server error: "unavailable""#)
        );
        let calls = server.requests.await.unwrap();
        let methods: Vec<_> = calls
            .iter()
            .map(|c| c["method"].as_str().unwrap())
            .collect();
        if refuse == "server.version" {
            assert_eq!(methods, ["server.version"]);
        } else {
            assert_eq!(methods, ["server.version", "server.features"]);
        }
        assert!(tasks.0.lock().unwrap().is_empty());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_tip_preserves_indexer_context_and_typed_sync_error() {
    let server = Indexer::start(Some(TIP)).await;
    let dir = tempfile::tempdir().unwrap();
    let logger = Arc::new(FilesystemLogger::new(dir.path().into()));
    let tasks = BackgroundTasks::default();
    let (indexer, sync) = IndexerClient::new(
        server.url,
        IndexerProtocol::Electrum,
        tokio::runtime::Handle::current(),
        logger,
        &tasks,
        Arc::default(),
    )
    .unwrap();
    let err = indexer.get_best_block().unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::Other);
    assert_eq!(
        err.to_string(),
        r#"failed to fetch electrum tip header: Electrum server error: "unavailable""#
    );
    drop(indexer);
    let tips = Arc::new(Tips::default());
    let err = sync_chain_data(Arc::new(sync), vec![tips.clone()])
        .await
        .unwrap_err();
    assert!(matches!(
        err.downcast_ref::<TxSyncError>(),
        Some(TxSyncError::Failed)
    ));
    assert!(tips.0.lock().unwrap().is_empty());
    tasks.shutdown().await;
    let calls = server.requests.await.unwrap();
    assert_eq!(calls.iter().filter(|c| c["method"] == TIP).count(), 2);
}

#[tokio::test]
async fn unsupported_backend_is_refused_without_opening_a_connection() {
    let dir = tempfile::tempdir().unwrap();
    let logger = Arc::new(FilesystemLogger::new(dir.path().into()));
    for protocol in [
        IndexerProtocol::Bitcoind,
        #[cfg(not(feature = "esplora"))]
        IndexerProtocol::Esplora,
    ] {
        let tasks = BackgroundTasks::default();
        let expected = format!("{protocol} support is not enabled");
        let err = IndexerClient::new(
            String::new(),
            protocol,
            tokio::runtime::Handle::current(),
            logger.clone(),
            &tasks,
            Arc::default(),
        )
        .err()
        .unwrap();
        assert_eq!(err.kind(), std::io::ErrorKind::Other);
        assert_eq!(err.to_string(), expected);
        assert!(tasks.0.lock().unwrap().is_empty());
    }
}

#[cfg(feature = "esplora")]
#[test]
fn esplora_has_no_electrum_handle() {
    let dir = tempfile::tempdir().unwrap();
    let logger = Arc::new(FilesystemLogger::new(dir.path().into()));
    let sync = IndexerSyncClient::from_esplora_url("http://127.0.0.1:0".to_owned(), logger);
    assert!(sync.electrum_client().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fee_rpc_owns_the_connection_until_its_reply_even_during_shutdown() {
    let pause = Arc::new(Pause::default());
    let server = Indexer::with_pause(Some(TIP), Some((ESTIMATE, pause.clone()))).await;
    let dir = tempfile::tempdir().unwrap();
    let logger = Arc::new(FilesystemLogger::new(dir.path().into()));
    let tasks = BackgroundTasks::default();
    let requests = Arc::new(Mutex::new(()));
    let (indexer, sync) = IndexerClient::new(
        server.url,
        IndexerProtocol::Electrum,
        tokio::runtime::Handle::current(),
        logger,
        &tasks,
        requests.clone(),
    )
    .unwrap();
    let client = Arc::downgrade(&sync.electrum_client().unwrap());
    timeout(LIMIT, pause.entered.notified()).await.unwrap();
    // A Tokio abort cannot cancel a running blocking RPC. Keep that RPC exclusive
    // even after the async task stops, then let the queued request finish.
    tasks.shutdown().await;
    let held = matches!(
        requests.try_lock(),
        Err(std::sync::TryLockError::WouldBlock)
    );
    drop(indexer);
    let (entered, started) = tokio::sync::oneshot::channel();
    let queued = tokio::task::spawn_blocking(move || {
        entered.send(()).unwrap();
        sync.sync(Vec::new())
    });
    timeout(LIMIT, started).await.unwrap().unwrap();
    pause.resume.notify_one();
    let err = timeout(LIMIT, queued).await.unwrap().unwrap().unwrap_err();
    assert!(matches!(
        err.downcast_ref::<TxSyncError>(),
        Some(TxSyncError::Failed)
    ));
    let calls = server.requests.await.unwrap();
    let estimates: Vec<_> = calls
        .iter()
        .filter(|call| call["method"] == ESTIMATE)
        .map(|call| call["params"].clone())
        .collect();
    assert_eq!(
        estimates,
        [json!([144])],
        "shutdown must stop the remaining queries"
    );
    assert!(held, "the fee request was unguarded");
    assert_eq!(calls.iter().filter(|c| c["method"] == TIP).count(), 1);
    assert!(client.upgrade().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_releases_the_request_guard_before_logging_and_confirming() {
    let pause = Arc::new(Pause::default());
    let server = Indexer::with_pause(None, Some((TIP, pause.clone()))).await;
    let client = Arc::new(Client::new(&server.url).unwrap());
    let requests = Arc::new(Mutex::new(()));
    let probe = || {
        Arc::new(Probe {
            client: client.clone(),
            requests: requests.clone(),
            calls: AtomicUsize::new(0),
        })
    };
    let logger = probe();
    let confirm = probe();
    let tips = Arc::new(Tips(Mutex::default(), Some(confirm.clone())));
    let sync = IndexerSyncClient::from_electrum_with_requests(
        client.clone(),
        logger.clone(),
        requests.clone(),
    )
    .unwrap();
    let run = tokio::task::spawn_blocking(move || sync.sync(vec![tips]));
    timeout(LIMIT, pause.entered.notified()).await.unwrap();
    let held = matches!(
        requests.try_lock(),
        Err(std::sync::TryLockError::WouldBlock)
    );
    pause.resume.notify_one();
    timeout(LIMIT, run).await.unwrap().unwrap().unwrap();
    assert!(held, "the sync request was unguarded");
    assert!(logger.calls.load(Ordering::Relaxed) > 0);
    assert_eq!(confirm.calls.load(Ordering::Relaxed), 1);
    drop((client, logger, confirm));
    server.requests.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_tip_and_sync_use_the_same_request_guard_as_the_polling_task() {
    for via_sync in [false, true] {
        let pause = Arc::new(Pause::default());
        let server = Indexer::with_pause(None, Some((TIP, pause.clone()))).await;
        let dir = tempfile::tempdir().unwrap();
        let logger = Arc::new(FilesystemLogger::new(dir.path().into()));
        let tasks = BackgroundTasks::default();
        let requests = Arc::new(Mutex::new(()));
        let (indexer, sync) = IndexerClient::new(
            server.url,
            IndexerProtocol::Electrum,
            tokio::runtime::Handle::current(),
            logger,
            &tasks,
            requests.clone(),
        )
        .unwrap();
        timeout(LIMIT, server.estimates.notified()).await.unwrap();
        tasks.shutdown().await;
        let worker = tokio::task::spawn_blocking(move || {
            if via_sync {
                sync.sync(Vec::new()).unwrap();
            } else {
                assert_eq!(indexer.get_best_block().unwrap().height, 321);
            }
        });
        timeout(LIMIT, pause.entered.notified()).await.unwrap();
        let held = matches!(
            requests.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        );
        pause.resume.notify_one();
        timeout(LIMIT, worker).await.unwrap().unwrap();
        server.requests.await.unwrap();
        assert!(held, "missing CLI guard, via_sync={via_sync}");
    }
}

#[test]
fn queued_fee_request_cannot_start_after_shutdown() {
    use crate::ldk_chain_backend::transaction_sync::electrum_poller_for_test;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let server = runtime.block_on(Indexer::start(None));
    let client = Arc::new(Client::new(&server.url).unwrap());
    let observer = Arc::downgrade(&client);
    let requests = Arc::new(Mutex::new(()));
    let dir = tempfile::tempdir().unwrap();
    let logger = Arc::new(FilesystemLogger::new(dir.path().into()));
    let tasks = BackgroundTasks::default();
    let mut fee_task = Box::pin(electrum_poller_for_test(client, requests.clone(), logger));
    let other_request = requests.try_lock().unwrap();
    runtime.block_on(async {
        // Poll through spawn_blocking. The worker cannot acquire the RPC turn.
        assert!(futures::poll!(fee_task.as_mut()).is_pending());
        tasks.spawn(fee_task);
        timeout(LIMIT, tasks.shutdown()).await.unwrap();
    });
    // The queued worker still owns the client after its async task has exited.
    assert!(observer.upgrade().is_some());
    drop(other_request);
    let calls = runtime.block_on(async { timeout(LIMIT, server.requests).await.unwrap().unwrap() });
    assert!(observer.upgrade().is_none());
    assert!(
        !calls.iter().any(|call| call["method"] == ESTIMATE),
        "{calls:?}"
    );
}
