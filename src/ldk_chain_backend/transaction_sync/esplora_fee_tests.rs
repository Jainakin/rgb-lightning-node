//! Inert loopback-only checks using the same registration as node initialization.
use super::*;
use crate::ldk::BackgroundTasks;
use std::sync::atomic::Ordering::SeqCst;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Notify;
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(5);

// A single blocking lane lets a marker run strictly after a pending or active fee request.
fn run(test: impl std::future::Future<Output = ()>) {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async { timeout(LIMIT, test).await.unwrap() });
}

#[derive(Default)]
struct Responses {
    estimates: AtomicU32,
    entered: Notify,
    resume: Notify,
}

async fn setup(tasks: &BackgroundTasks) -> (IndexerClient, Arc<Responses>, tempfile::TempDir) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let replies = Arc::new(Responses::default());
    let server = replies.clone();
    // This task belongs to the per-test runtime. No persistent listener or external indexer.
    tokio::spawn(async move {
        let mut first_tip = true;
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            let path = line.split_whitespace().nth(1).unwrap().to_owned();
            loop {
                line.clear();
                if socket.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            let (status, body) = match path.as_str() {
                "/blocks/tip/hash" if first_tip => {
                    first_tip = false;
                    (
                        "200 OK",
                        "0000000000000000000000000000000000000000000000000000000000000000",
                    )
                }
                "/fee-estimates" => {
                    if server.estimates.fetch_add(1, SeqCst) == 0 {
                        server.entered.notify_one();
                        server.resume.notified().await;
                        ("503 Service Unavailable", "")
                    } else {
                        ("200 OK", r#"{"144":4,"18":12,"6":24,"2":32}"#)
                    }
                }
                _ => ("400 Bad Request", "tip unavailable"),
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let (indexer, _sync) = IndexerClient::new(
        url,
        RgbLibIndexerProtocol::Esplora,
        tokio::runtime::Handle::current(),
        Arc::new(FilesystemLogger::new(dir.path().into())),
        tasks,
        #[cfg(feature = "electrum")]
        Arc::default(),
    )
    .unwrap();
    (indexer, replies, dir)
}

fn client(indexer: &IndexerClient) -> &Arc<EsploraBlockingClient> {
    match &indexer.backend {
        IndexerBackend::Esplora(client) => client,
        #[cfg(feature = "electrum")]
        IndexerBackend::Electrum(_) => unreachable!(),
    }
}

#[test]
fn esplora_shutdown_does_not_retry_an_in_flight_fee_request() {
    run(async {
        let tasks = BackgroundTasks::default();
        let (indexer, server, _dir) = setup(&tasks).await;
        server.entered.notified().await;
        tasks.shutdown().await;
        server.resume.notify_one();
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        assert_eq!(server.estimates.load(SeqCst), 1);
        assert_eq!(
            indexer.fees[&ConfirmationTarget::NonAnchorChannelFee].load(SeqCst),
            2000
        );
        assert_eq!(Arc::strong_count(&indexer.logger), 1);
    });
}

#[test]
fn esplora_shutdown_skips_a_queued_fee_request() {
    run(async {
        let (release, waiting) = std::sync::mpsc::channel();
        let (started, entered) = tokio::sync::oneshot::channel();
        let blocker = tokio::task::spawn_blocking(move || {
            started.send(()).unwrap();
            waiting.recv_timeout(LIMIT).unwrap();
        });
        entered.await.unwrap();
        let tasks = BackgroundTasks::default();
        let (indexer, server, _dir) = setup(&tasks).await;
        let raw = client(&indexer);
        // The indexer, polling future and blocked closure now each have a reference.
        while Arc::weak_count(raw) + Arc::strong_count(raw) < 3 {
            tokio::task::yield_now().await;
        }
        tasks.shutdown().await;
        server.resume.notify_one();
        release.send(()).unwrap();
        blocker.await.unwrap();
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        assert_eq!(server.estimates.load(SeqCst), 0);
        assert_eq!(Arc::strong_count(raw), 1);
    });
}

#[test]
fn esplora_retry_then_later_initialization_failure_releases_poller() {
    run(async {
        let tasks = BackgroundTasks::default();
        let (indexer, server, _dir) = setup(&tasks).await;
        server.resume.notify_one();
        while indexer.fees[&ConfirmationTarget::OutputSpendingFee].load(SeqCst) != 1000 {
            tokio::task::yield_now().await;
        }
        assert_eq!(server.estimates.load(SeqCst), 2);
        assert_eq!(
            indexer.fees[&ConfirmationTarget::NonAnchorChannelFee].load(SeqCst),
            3000
        );
        assert_eq!(
            indexer.fees[&ConfirmationTarget::UrgentOnChainSweep].load(SeqCst),
            6000
        );
        assert_eq!(
            indexer.fees[&ConfirmationTarget::MaximumFeeEstimate].load(SeqCst),
            8000
        );
        // The next tip check fails after the constructor has already started polling.
        assert!(indexer.get_best_block().is_err());
        let raw = Arc::downgrade(client(&indexer));
        let logger = Arc::downgrade(&indexer.logger);
        let fees = Arc::downgrade(&indexer.fees);
        drop(indexer);
        drop(tasks);
        while raw.upgrade().is_some() || logger.upgrade().is_some() || fees.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    });
}

#[test]
fn esplora_dropping_caller_stops_polling_without_task_group_shutdown() {
    run(async {
        let tasks = BackgroundTasks::default();
        let (indexer, server, _dir) = setup(&tasks).await;
        server.entered.notified().await;
        let raw = Arc::downgrade(client(&indexer));
        let fees = Arc::downgrade(&indexer.fees);
        let logger = indexer.logger.clone();
        drop(indexer);
        server.resume.notify_one();
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        // Keep the task group alive. The worker must notice the missing owner,
        // exit and release even its weak logger reference without a second HTTP call.
        while Arc::weak_count(&logger) != 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(Arc::strong_count(&logger), 1);
        assert!(raw.upgrade().is_none());
        assert!(fees.upgrade().is_none());
        assert_eq!(server.estimates.load(SeqCst), 1);
        tasks.shutdown().await;
    });
}
