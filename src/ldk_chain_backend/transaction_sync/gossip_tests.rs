use super::*;
use crate::ldk::NetworkGraph;
use crate::ldk_chain_backend::sync_chain_data;
use bitcoin::Network;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Pause {
    entered: Notify,
    resume: Notify,
}

struct Installed {
    gossip: Arc<PeerGossipSync>,
    lookup: Arc<IndexerGossipVerifier>,
    sync: Arc<IndexerSyncClient>,
    raw: Weak<Client>,
    replies: JoinHandle<usize>,
    _dir: tempfile::TempDir,
}

// Only an Electrum handshake and a deliberately unavailable tip. No node, fee task or funding.
async fn install(pause: Option<Arc<Pause>>, wake: Arc<dyn Fn() + Send + Sync>) -> Installed {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("tcp://{}", listener.local_addr().unwrap());
    let replies = tokio::spawn(async move {
        let (stream, _) = timeout(LIMIT, listener.accept()).await.unwrap().unwrap();
        drop(listener);
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let mut tips = 0;
        while let Some(line) = timeout(LIMIT, lines.next_line()).await.unwrap().unwrap() {
            let call: Value = serde_json::from_str(&line).unwrap();
            let mut reply = json!({"id": call["id"], "jsonrpc": "2.0"});
            match call["method"].as_str().unwrap() {
                "server.version" => reply["result"] = json!(["fixture", "1.4"]),
                "blockchain.headers.subscribe" => {
                    tips += 1;
                    if let Some(pause) = &pause {
                        pause.entered.notify_one();
                        timeout(LIMIT, pause.resume.notified()).await.unwrap();
                    }
                    reply["error"] = json!("unavailable");
                }
                _ => panic!("unexpected call: {call}"),
            }
            write
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        }
        tips
    });
    let dir = tempfile::tempdir().unwrap();
    let logger = Arc::new(FilesystemLogger::new(dir.path().into()));
    let raw = Arc::new(Client::new(&url).unwrap());
    let requests = Arc::new(Mutex::new(()));
    let sync = Arc::new(
        IndexerSyncClient::from_electrum_with_requests(
            raw.clone(),
            logger.clone(),
            requests.clone(),
        )
        .unwrap(),
    );
    assert!(Arc::ptr_eq(&raw, &sync.electrum_client().unwrap()));
    let client = Arc::new(IndexerClient {
        backend: IndexerBackend::Electrum(Arc::new(ElectrumClient {
            raw: raw.clone(),
            requests,
        })),
        fees: Arc::new(default_fee_buckets()),
        handle: tokio::runtime::Handle::current(),
        logger: logger.clone(),
    });
    let graph = Arc::new(NetworkGraph::new(Network::Regtest, logger.clone()));
    let gossip = Arc::new(PeerGossipSync::new(graph, None, logger));
    let lookup = Arc::new(IndexerGossipVerifier::new(client, gossip.clone(), wake));
    gossip.add_utxo_lookup(Some(lookup.clone()));
    Installed {
        gossip,
        lookup,
        sync,
        raw: Arc::downgrade(&raw),
        replies,
        _dir: dir,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installed_lookup_releases_the_shared_client_after_initial_sync_failure() {
    let installed = install(None, Arc::new(|| panic!("no gossip request"))).await;
    let graph = Arc::downgrade(&installed.gossip);
    let verifier = Arc::downgrade(&installed.lookup);
    drop(installed.lookup);
    let failure = sync_chain_data(installed.sync, Vec::new())
        .await
        .unwrap_err();
    assert!(matches!(
        failure.downcast_ref::<lightning_transaction_sync::TxSyncError>(),
        Some(lightning_transaction_sync::TxSyncError::Failed)
    ));
    assert!(installed.raw.upgrade().is_some());
    assert!(verifier.upgrade().is_some());
    drop(installed.gossip);
    assert!(graph.upgrade().is_none());
    assert!(verifier.upgrade().is_none());
    assert!(installed.raw.upgrade().is_none());
    assert_eq!(timeout(LIMIT, installed.replies).await.unwrap().unwrap(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_lookup_cannot_start_an_rpc_after_gossip_shutdown() {
    let installed = install(None, Arc::new(|| panic!("no gossip request"))).await;
    drop(installed.sync);
    drop(installed.gossip);
    let chain = ChainHash::using_genesis_block(Network::Regtest);
    assert!(matches!(
        installed.lookup.get_utxo(&chain, 0),
        UtxoResult::Sync(Err(UtxoLookupError::UnknownTx))
    ));
    drop(installed.lookup);
    assert!(installed.raw.upgrade().is_none());
    assert_eq!(timeout(LIMIT, installed.replies).await.unwrap().unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admitted_lookup_finishes_and_releases_its_last_gossip_reference() {
    let pause = Arc::new(Pause::default());
    let wake = Arc::new(Notify::new());
    let notify = wake.clone();
    let installed = install(Some(pause.clone()), Arc::new(move || notify.notify_one())).await;
    drop(installed.sync);
    let chain = ChainHash::using_genesis_block(Network::Regtest);
    let result = installed.lookup.get_utxo(&chain, 0);
    assert!(matches!(result, UtxoResult::Async(_)));
    timeout(LIMIT, pause.entered.notified()).await.unwrap();
    let graph = Arc::downgrade(&installed.gossip);
    drop(installed.lookup);
    drop(installed.gossip);
    assert!(graph.upgrade().is_some());
    assert!(installed.raw.upgrade().is_some());
    pause.resume.notify_one();
    timeout(LIMIT, wake.notified()).await.unwrap();
    timeout(LIMIT, async {
        while graph.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("gossip retained after resolution");
    assert_eq!(timeout(LIMIT, installed.replies).await.unwrap().unwrap(), 1);
    assert!(installed.raw.upgrade().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installed_wake_does_not_own_the_peer_or_its_route_handler() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Peer {
        route_handler: Arc<PeerGossipSync>,
        calls: Arc<AtomicUsize>,
    }

    let installed = install(None, Arc::new(|| panic!("no gossip request"))).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let peer = Arc::new(Peer {
        route_handler: installed.gossip.clone(),
        calls: calls.clone(),
    });
    let wake = crate::ldk::gossip_wake(&peer, |p| {
        p.calls.fetch_add(1, Ordering::SeqCst);
    });
    let lookup = IndexerGossipVerifier::new(
        installed.lookup.client.clone(),
        peer.route_handler.clone(),
        wake.clone(),
    );
    peer.route_handler.add_utxo_lookup(Some(Arc::new(lookup)));
    drop(installed.lookup);
    drop(installed.sync);
    drop(installed.gossip);
    let owner = Arc::downgrade(&peer);
    wake();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(installed.raw.upgrade().is_some());
    drop(peer);
    assert!(owner.upgrade().is_none());
    wake();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(installed.raw.upgrade().is_none());
    assert_eq!(timeout(LIMIT, installed.replies).await.unwrap().unwrap(), 0);
}
