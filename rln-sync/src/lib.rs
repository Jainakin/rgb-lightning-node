//! Blocking transaction sync shared by the RLN node and in-process integrations.

#![cfg(any(feature = "electrum", feature = "esplora"))]
#![forbid(unsafe_code)]

use bitcoin::{Script, Txid};
use lightning::chain::{Confirm, Filter, WatchedOutput};
use lightning::util::logger::Logger;
use std::sync::Arc;

#[cfg(feature = "esplora")]
use lightning_transaction_sync::EsploraSyncClient;
#[cfg(feature = "electrum")]
use {
    electrum_client::Client as ElectrumClient,
    lightning_transaction_sync::ElectrumSyncClient,
    std::{io, sync::Mutex},
};

/// Register watches and synchronize them using this same instance.
pub enum IndexerSyncClient<L: Logger> {
    #[cfg(feature = "electrum")]
    Electrum(ElectrumSyncClient<Arc<L>>),
    #[cfg(feature = "esplora")]
    Esplora(EsploraSyncClient<Arc<L>>),
}

impl<L: Logger> IndexerSyncClient<L> {
    /// Reuse the caller's connection without opening a second URL-based client.
    #[cfg(feature = "electrum")]
    pub fn from_electrum(client: Arc<ElectrumClient>, logger: Arc<L>) -> io::Result<Self> {
        Self::from_electrum_with_requests(client, logger, Arc::default())
    }

    /// Use the same request guard as the other users of this Electrum connection.
    /// Guard individual RPCs, leaving confirmation and logging callbacks free to run.
    #[cfg(feature = "electrum")]
    pub fn from_electrum_with_requests(
        client: Arc<ElectrumClient>,
        logger: Arc<L>,
        requests: Arc<Mutex<()>>,
    ) -> io::Result<Self> {
        ElectrumSyncClient::from_client_with_requests(client, logger, requests)
            .map(Self::Electrum)
            .map_err(|e| {
                io::Error::other(format!("failed to initialize electrum sync client: {e}"))
            })
    }

    /// Return the client used by LDK itself so callers can check its identity.
    #[cfg(feature = "electrum")]
    pub fn electrum_client(&self) -> Option<Arc<ElectrumClient>> {
        match self {
            Self::Electrum(client) => Some(client.client()),
            #[cfg(feature = "esplora")]
            Self::Esplora(_) => None,
        }
    }

    #[cfg(feature = "esplora")]
    pub fn from_esplora_url(server_url: String, logger: Arc<L>) -> Self {
        Self::Esplora(EsploraSyncClient::new(server_url, logger))
    }

    pub fn sync(
        &self,
        confirmables: Vec<Arc<dyn Confirm + Send + Sync>>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        match self {
            #[cfg(feature = "electrum")]
            Self::Electrum(client) => client.sync(confirmables)?,
            #[cfg(feature = "esplora")]
            Self::Esplora(client) => client.sync(confirmables)?,
        }
        Ok(())
    }
}

impl<L: Logger> Filter for IndexerSyncClient<L> {
    fn register_tx(&self, txid: &Txid, script_pubkey: &Script) {
        match self {
            #[cfg(feature = "electrum")]
            Self::Electrum(client) => client.register_tx(txid, script_pubkey),
            #[cfg(feature = "esplora")]
            Self::Esplora(client) => client.register_tx(txid, script_pubkey),
        }
    }

    fn register_output(&self, output: WatchedOutput) {
        match self {
            #[cfg(feature = "electrum")]
            Self::Electrum(client) => client.register_output(output),
            #[cfg(feature = "esplora")]
            Self::Esplora(client) => client.register_output(output),
        }
    }
}
