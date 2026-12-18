//! High level network management.
//!
//! The [`NetworkManager`] contains the state of the network as a whole. It controls how connections
//! are handled and keeps track of connections to peers.
//!
//! ## Capabilities
//!
//! The network manages peers depending on their announced capabilities via their `RLPx` sessions. Most importantly the [Ethereum Wire Protocol](https://github.com/ethereum/devp2p/blob/master/caps/eth.md)(`eth`).
//!
//! ## Overview
//!
//! The [`NetworkManager`] is responsible for advancing the state of the `network`. The `network` is
//! made up of peer-to-peer connections between nodes that are available on the same network.
//! Responsible for peer discovery is ethereum's discovery protocol (discv4, discv5). If the address
//! (IP+port) of our node is published via discovery, remote peers can initiate inbound connections
//! to the local node. Once a (tcp) connection is established, both peers start to authenticate a [RLPx session](https://github.com/ethereum/devp2p/blob/master/rlpx.md) via a handshake. If the handshake was successful, both peers announce their capabilities and are now ready to exchange sub-protocol messages via the `RLPx` session.

use crate::{
    budget::{DEFAULT_BUDGET_TRY_DRAIN_NETWORK_HANDLE_CHANNEL, DEFAULT_BUDGET_TRY_DRAIN_SWARM},
    config::NetworkConfig,
    discovery::Discovery,
    error::{NetworkError, ServiceKind},
    eth_requests::IncomingEthRequest,
    import::{BlockImport, BlockImportEvent, BlockImportOutcome, BlockValidation, NewBlockEvent},
    listener::ConnectionListener,
    message::{NewBlockMessage, PeerMessage},
    metrics::{
        BackedOffPeersMetrics, ClosedSessionsMetrics, DirectionalDisconnectMetrics, NetworkMetrics,
        PendingSessionFailureMetrics,
    },
    network::{
        block_ingress_dropped, NetworkHandle, NetworkHandleMessage, QueuedBlockAnnouncement,
        BLOCK_ANNOUNCEMENT_INGRESS_CAPACITY, BLOCK_ANNOUNCEMENT_POLL_BUDGET,
    },
    peers::{BackoffReason, PeersManager},
    poll_nested_stream_with_budget,
    protocol::IntoRlpxSubProtocol,
    required_block_filter::RequiredBlockFilter,
    session::{MessageKind, SessionManager},
    state::NetworkState,
    swarm::{Swarm, SwarmEvent},
    transactions::NetworkTransactionEvent,
    FetchClient, NetworkBuilder,
};
use futures::{Future, StreamExt};
use parking_lot::Mutex;
use reth_chainspec::EnrForkIdEntry;
use reth_eth_wire::{DisconnectReason, EthNetworkPrimitives, NetworkPrimitives, NewBlockPayload};
use reth_fs_util::{self as fs, FsPathError};
use reth_metrics::common::mpsc::MemoryBoundedSender;
use reth_network_api::{
    events::{PeerEvent, SessionInfo},
    test_utils::PeersHandle,
    EthProtocolInfo, NetworkEvent, NetworkStatus, PeerInfo, PeerRequest,
};
use reth_network_peers::{NodeRecord, PeerId};
use reth_network_types::ReputationChangeKind;
use reth_storage_api::BlockNumReader;
use reth_tasks::shutdown::GracefulShutdown;
use reth_tokio_util::EventSender;
use secp256k1::SecretKey;
use std::{
    net::SocketAddr,
    path::Path,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::sync::mpsc::{self, error::TrySendError};
use tokio_stream::wrappers::UnboundedReceiverStream;
use tracing::{debug, error, trace, warn};

#[cfg_attr(doc, aquamarine::aquamarine)]
// TODO: Inlined diagram due to a bug in aquamarine library, should become an include when it's
// fixed. See https://github.com/mersinvald/aquamarine/issues/50
// include_mmd!("docs/mermaid/network-manager.mmd")
/// Manages the _entire_ state of the network.
///
/// This is an endless [`Future`] that consistently drives the state of the entire network forward.
///
/// The [`NetworkManager`] is the container type for all parts involved with advancing the network.
///
/// ```mermaid
/// graph TB
///   handle(NetworkHandle)
///   events(NetworkEvents)
///   transactions(Transactions Task)
///   ethrequest(ETH Request Task)
///   discovery(Discovery Task)
///   subgraph NetworkManager
///     direction LR
///     subgraph Swarm
///         direction TB
///         B1[(Session Manager)]
///         B2[(Connection Listener)]
///         B3[(Network State)]
///     end
///  end
///  handle <--> |request response channel| NetworkManager
///  NetworkManager --> |Network events| events
///  transactions <--> |transactions| NetworkManager
///  ethrequest <--> |ETH request handing| NetworkManager
///  discovery --> |Discovered peers| NetworkManager
/// ```
#[derive(Debug)]
#[must_use = "The NetworkManager does nothing unless polled"]
pub struct NetworkManager<N: NetworkPrimitives = EthNetworkPrimitives> {
    /// The type that manages the actual network part, which includes connections.
    swarm: Swarm<N>,
    /// Underlying network handle that can be shared.
    handle: NetworkHandle<N>,
    /// Receiver half of the command channel set up between this type and the [`NetworkHandle`]
    from_handle_rx: UnboundedReceiverStream<NetworkHandleMessage<N>>,
    /// Independently bounded targeted block ingress, serviced before ordinary handle messages.
    full_blocks_rx: mpsc::Receiver<QueuedBlockAnnouncement<N>>,
    block_hashes_rx: mpsc::Receiver<QueuedBlockAnnouncement<N>>,
    /// Handles block imports according to the `eth` protocol.
    block_import: Box<dyn BlockImport<N::NewBlockPayload>>,
    /// Sender for high level network events.
    event_sender: EventSender<NetworkEvent<PeerRequest<N>>>,
    /// Sender half to send events to the
    /// [`TransactionsManager`](crate::transactions::TransactionsManager) task, if configured.
    to_transactions_manager: Option<MemoryBoundedSender<NetworkTransactionEvent<N>>>,
    /// Sender half to send events to the
    /// [`EthRequestHandler`](crate::eth_requests::EthRequestHandler) task, if configured.
    ///
    /// The channel that originally receives and bundles all requests from all sessions is already
    /// bounded. However, since handling an eth request is more I/O intensive than delegating
    /// them from the bounded channel to the eth-request channel, it is possible that this
    /// builds up if the node is flooded with requests.
    ///
    /// Even though nonmalicious requests are relatively cheap, it's possible to craft
    /// body requests with bogus data up until the allowed max message size limit.
    /// Thus, we use a bounded channel here to avoid unbounded build up if the node is flooded with
    /// requests. This channel size is set at
    /// [`ETH_REQUEST_CHANNEL_CAPACITY`](crate::builder::ETH_REQUEST_CHANNEL_CAPACITY)
    to_eth_request_handler: Option<mpsc::Sender<IncomingEthRequest<N>>>,
    /// Tracks the number of active session (connected peers).
    ///
    /// This is updated via internal events and shared via `Arc` with the [`NetworkHandle`]
    /// Updated by the `NetworkWorker` and loaded by the `NetworkService`.
    num_active_peers: Arc<AtomicUsize>,
    /// Metrics for the Network
    metrics: NetworkMetrics,
    /// Disconnect metrics for the Network, split by connection direction.
    disconnect_metrics: DirectionalDisconnectMetrics,
    /// Closed sessions metrics, split by direction.
    closed_sessions_metrics: ClosedSessionsMetrics,
    /// Pending session failure metrics, split by direction.
    pending_session_failure_metrics: PendingSessionFailureMetrics,
    /// Backed off peers metrics, split by reason.
    backed_off_peers_metrics: BackedOffPeersMetrics,
}

impl NetworkManager {
    /// Creates the manager of a new network with [`EthNetworkPrimitives`] types.
    ///
    /// ```no_run
    /// # async fn f() {
    /// use reth_chainspec::MAINNET;
    /// use reth_network::{NetworkConfig, NetworkManager};
    /// use reth_tasks::Runtime;
    /// let config = NetworkConfig::builder_with_rng_secret_key(Runtime::test())
    ///     .build_with_noop_provider(MAINNET.clone());
    /// let manager = NetworkManager::eth(config).await;
    /// # }
    /// ```
    pub async fn eth<C: BlockNumReader + 'static>(
        config: NetworkConfig<C, EthNetworkPrimitives>,
    ) -> Result<Self, NetworkError> {
        Self::new(config).await
    }
}

impl<N: NetworkPrimitives> NetworkManager<N> {
    /// Sets the dedicated channel for events intended for the
    /// [`TransactionsManager`](crate::transactions::TransactionsManager).
    pub fn with_transactions(
        mut self,
        tx: MemoryBoundedSender<NetworkTransactionEvent<N>>,
    ) -> Self {
        self.set_transactions(tx);
        self
    }

    /// Sets the dedicated channel for events intended for the
    /// [`TransactionsManager`](crate::transactions::TransactionsManager).
    pub fn set_transactions(&mut self, tx: MemoryBoundedSender<NetworkTransactionEvent<N>>) {
        self.to_transactions_manager = Some(tx);
    }

    /// Sets the dedicated channel for events intended for the
    /// [`EthRequestHandler`](crate::eth_requests::EthRequestHandler).
    pub fn with_eth_request_handler(mut self, tx: mpsc::Sender<IncomingEthRequest<N>>) -> Self {
        self.set_eth_request_handler(tx);
        self
    }

    /// Sets the dedicated channel for events intended for the
    /// [`EthRequestHandler`](crate::eth_requests::EthRequestHandler).
    pub fn set_eth_request_handler(&mut self, tx: mpsc::Sender<IncomingEthRequest<N>>) {
        self.to_eth_request_handler = Some(tx);
    }

    /// Adds an additional protocol handler to the `RLPx` sub-protocol list.
    pub fn add_rlpx_sub_protocol(&mut self, protocol: impl IntoRlpxSubProtocol) {
        self.swarm.add_rlpx_sub_protocol(protocol)
    }

    /// Returns the [`NetworkHandle`] that can be cloned and shared.
    ///
    /// The [`NetworkHandle`] can be used to interact with this [`NetworkManager`]
    pub const fn handle(&self) -> &NetworkHandle<N> {
        &self.handle
    }

    #[cfg(test)]
    pub(crate) fn try_recv_handle_message(
        &mut self,
    ) -> Result<NetworkHandleMessage<N>, mpsc::error::TryRecvError> {
        self.from_handle_rx.as_mut().try_recv()
    }

    /// Returns the secret key used for authenticating sessions.
    pub const fn secret_key(&self) -> SecretKey {
        self.swarm.sessions().secret_key()
    }

    #[inline]
    fn update_poll_metrics(&self, start: Instant, poll_durations: NetworkManagerPollDurations) {
        let metrics = &self.metrics;

        let NetworkManagerPollDurations { acc_network_handle, acc_swarm } = poll_durations;

        // update metrics for whole poll function
        metrics.duration_poll_network_manager.set(start.elapsed().as_secs_f64());
        // update poll metrics for nested items
        metrics.acc_duration_poll_network_handle.set(acc_network_handle.as_secs_f64());
        metrics.acc_duration_poll_swarm.set(acc_swarm.as_secs_f64());
    }

    /// Creates the manager of a new network.
    ///
    /// The [`NetworkManager`] is an endless future that needs to be polled in order to advance the
    /// state of the entire network.
    pub async fn new<C: BlockNumReader + 'static>(
        config: NetworkConfig<C, N>,
    ) -> Result<Self, NetworkError> {
        let NetworkConfig {
            client,
            secret_key,
            discovery_v4_addr,
            mut discovery_v4_config,
            mut discovery_v5_config,
            listener_addr,
            peers_config,
            sessions_config,
            chain_id,
            block_import,
            network_mode,
            boot_nodes,
            executor,
            hello_message,
            status,
            fork_filter,
            dns_discovery_config,
            extra_protocols,
            tx_gossip_disabled,
            transactions_manager_config: _,
            nat,
            handshake,
            eth_max_message_size,
            p2p_max_payload_size,
            required_block_hashes,
        } = config;

        let peers_manager = PeersManager::new(peers_config);
        let peers_handle = peers_manager.handle();

        let incoming = ConnectionListener::bind(listener_addr).await.map_err(|err| {
            NetworkError::from_io_error(err, ServiceKind::Listener(listener_addr))
        })?;

        // retrieve the tcp address of the socket
        let listener_addr = incoming.local_address();

        // resolve boot nodes
        let resolved_boot_nodes =
            futures::future::try_join_all(boot_nodes.iter().map(|record| record.resolve())).await?;

        if let Some(disc_config) = discovery_v4_config.as_mut() {
            // merge configured boot nodes
            disc_config.bootstrap_nodes.extend(resolved_boot_nodes.clone());
            // add the forkid entry for EIP-868, but wrap it in an `EnrForkIdEntry` for proper
            // encoding
            disc_config.add_eip868_pair("eth", EnrForkIdEntry::from(status.forkid));
        }

        if let Some(discv5) = discovery_v5_config.as_mut() {
            // merge configured boot nodes
            discv5.extend_unsigned_boot_nodes(resolved_boot_nodes)
        }

        let discovery = Discovery::new(
            listener_addr,
            discovery_v4_addr,
            secret_key,
            discovery_v4_config,
            discovery_v5_config,
            dns_discovery_config,
            nat.clone(),
        )
        .await?;
        // need to retrieve the addr here since provided port could be `0`
        let local_peer_id = discovery.local_id();
        let discv4 = discovery.discv4();
        let discv5 = discovery.discv5();

        let num_active_peers = Arc::new(AtomicUsize::new(0));

        let sessions = SessionManager::new(
            secret_key,
            sessions_config,
            executor,
            status,
            hello_message,
            fork_filter,
            extra_protocols,
            handshake,
            eth_max_message_size,
            p2p_max_payload_size,
            network_mode.is_stake(),
        );

        let state = NetworkState::new(
            crate::state::BlockNumReader::new(client),
            discovery,
            peers_manager,
            Arc::clone(&num_active_peers),
        );

        let swarm = Swarm::new(incoming, sessions, state);

        let (to_manager_tx, from_handle_rx) = mpsc::unbounded_channel();
        let (full_blocks_tx, full_blocks_rx) = mpsc::channel(BLOCK_ANNOUNCEMENT_INGRESS_CAPACITY);
        let (block_hashes_tx, block_hashes_rx) = mpsc::channel(BLOCK_ANNOUNCEMENT_INGRESS_CAPACITY);

        let event_sender: EventSender<NetworkEvent<PeerRequest<N>>> = Default::default();

        let handle = NetworkHandle::new(
            Arc::clone(&num_active_peers),
            Arc::new(Mutex::new(listener_addr)),
            to_manager_tx,
            full_blocks_tx,
            block_hashes_tx,
            secret_key,
            local_peer_id,
            peers_handle,
            network_mode,
            Arc::new(AtomicU64::new(chain_id)),
            tx_gossip_disabled,
            discv4,
            discv5,
            event_sender.clone(),
            nat,
        );

        // Spawn required block peer filter if configured
        if !required_block_hashes.is_empty() {
            let filter = RequiredBlockFilter::new(handle.clone(), required_block_hashes);
            filter.spawn();
        }

        Ok(Self {
            swarm,
            handle,
            from_handle_rx: UnboundedReceiverStream::new(from_handle_rx),
            full_blocks_rx,
            block_hashes_rx,
            block_import,
            event_sender,
            to_transactions_manager: None,
            to_eth_request_handler: None,
            num_active_peers,
            metrics: Default::default(),
            disconnect_metrics: Default::default(),
            closed_sessions_metrics: Default::default(),
            pending_session_failure_metrics: Default::default(),
            backed_off_peers_metrics: Default::default(),
        })
    }

    /// Create a new [`NetworkManager`] instance and start a [`NetworkBuilder`] to configure all
    /// components of the network
    ///
    /// ```
    /// use reth_network::{
    ///     config::rng_secret_key, EthNetworkPrimitives, NetworkConfig, NetworkManager,
    /// };
    /// use reth_network_peers::mainnet_nodes;
    /// use reth_storage_api::noop::NoopProvider;
    /// use reth_tasks::Runtime;
    /// use reth_transaction_pool::TransactionPool;
    /// async fn launch<Pool: TransactionPool>(pool: Pool) {
    ///     // This block provider implementation is used for testing purposes.
    ///     let client = NoopProvider::default();
    ///
    ///     // The key that's used for encrypting sessions and to identify our node.
    ///     let local_key = rng_secret_key();
    ///
    ///     let config = NetworkConfig::<_, EthNetworkPrimitives>::builder(local_key, Runtime::test())
    ///         .boot_nodes(mainnet_nodes())
    ///         .build(client.clone());
    ///     let transactions_manager_config = config.transactions_manager_config.clone();
    ///
    ///     // create the network instance
    ///     let (handle, network, transactions, request_handler) = NetworkManager::builder(config)
    ///         .await
    ///         .unwrap()
    ///         .transactions(pool, transactions_manager_config)
    ///         .request_handler(client)
    ///         .split_with_handle();
    /// }
    /// ```
    pub async fn builder<C: BlockNumReader + 'static>(
        config: NetworkConfig<C, N>,
    ) -> Result<NetworkBuilder<(), (), N>, NetworkError> {
        let network = Self::new(config).await?;
        Ok(network.into_builder())
    }

    /// Create a [`NetworkBuilder`] to configure all components of the network
    pub const fn into_builder(self) -> NetworkBuilder<(), (), N> {
        NetworkBuilder {
            network: self,
            transactions: (),
            request_handler: (),
            eth_block_source: None,
        }
    }

    /// Returns the [`SocketAddr`] that listens for incoming tcp connections.
    pub const fn local_addr(&self) -> SocketAddr {
        self.swarm.listener().local_address()
    }

    /// How many peers we're currently connected to.
    pub fn num_connected_peers(&self) -> usize {
        self.swarm.state().num_active_peers()
    }

    /// Returns the [`PeerId`] used in the network.
    pub fn peer_id(&self) -> &PeerId {
        self.handle.peer_id()
    }

    /// Returns an iterator over all peers in the peer set.
    pub fn all_peers(&self) -> impl Iterator<Item = NodeRecord> + '_ {
        self.swarm.peers().iter_peers()
    }

    /// Returns the number of peers in the peer set.
    pub fn num_known_peers(&self) -> usize {
        self.swarm.peers().num_known_peers()
    }

    /// Returns a new [`PeersHandle`] that can be cloned and shared.
    ///
    /// The [`PeersHandle`] can be used to interact with the network's peer set.
    pub fn peers_handle(&self) -> PeersHandle {
        self.swarm.peers().handle()
    }

    /// Collect the peers from the [`NetworkManager`] and write them to the given
    /// `persistent_peers_file`.
    ///
    /// Only persists peers that are not currently backed off or banned. Includes metadata like
    /// peer kind, fork ID, and reputation.
    pub fn write_peers_to_file(&self, persistent_peers_file: &Path) -> Result<(), FsPathError> {
        let peers = self.swarm.peers().persistable_peers().collect::<Vec<_>>();
        persistent_peers_file.parent().map(fs::create_dir_all).transpose()?;
        reth_fs_util::write_json_file(persistent_peers_file, &peers)?;
        Ok(())
    }

    /// Returns a new [`FetchClient`] that can be cloned and shared.
    ///
    /// The [`FetchClient`] is the entrypoint for sending requests to the network, including
    /// `snap/2` requests via its [`SnapClient`](reth_network_p2p::snap::client::SnapClient) impl.
    pub fn fetch_client(&self) -> FetchClient<N> {
        self.swarm.state().fetch_client()
    }

    /// Returns the current [`NetworkStatus`] for the local node.
    pub fn status(&self) -> NetworkStatus {
        let sessions = self.swarm.sessions();
        let status = sessions.status();
        let hello_message = sessions.hello_message();

        #[expect(deprecated)]
        NetworkStatus {
            client_version: hello_message.client_version,
            protocol_version: hello_message.protocol_version as u64,
            eth_protocol_info: EthProtocolInfo {
                difficulty: None,
                head: status.blockhash,
                network: status.chain.id(),
                genesis: status.genesis,
                config: Default::default(),
            },
            capabilities: hello_message
                .protocols
                .into_iter()
                .map(|protocol| protocol.cap)
                .collect(),
        }
    }

    /// Sends an event to the [`TransactionsManager`](crate::transactions::TransactionsManager) if
    /// configured.
    fn notify_tx_manager(&self, event: NetworkTransactionEvent<N>) {
        if let Some(ref tx) = self.to_transactions_manager &&
            let Err(e) = tx.try_send(event)
        {
            match e {
                TrySendError::Full(_) => {
                    trace!(target: "net", "Transaction events channel at capacity, dropping event");
                    self.metrics.total_dropped_tx_events_at_full_capacity.increment(1);
                }
                TrySendError::Closed(_) => {}
            }
        }
    }

    /// Sends an event to the [`EthRequestManager`](crate::eth_requests::EthRequestHandler) if
    /// configured.
    fn delegate_eth_request(&self, event: IncomingEthRequest<N>) {
        if let Some(ref reqs) = self.to_eth_request_handler {
            let _ = reqs.try_send(event).map_err(|e| {
                if let TrySendError::Full(_) = e {
                    debug!(target:"net", "EthRequestHandler channel is full!");
                    self.metrics.total_dropped_eth_requests_at_full_capacity.increment(1);
                }
            });
        }
    }

    /// Handle an incoming request from the peer
    fn on_eth_request(&self, peer_id: PeerId, req: PeerRequest<N>) {
        match req {
            PeerRequest::GetBlockHeaders { request, response } => {
                self.delegate_eth_request(IncomingEthRequest::GetBlockHeaders {
                    peer_id,
                    request,
                    response,
                })
            }
            PeerRequest::GetBlockBodies { request, response } => {
                self.delegate_eth_request(IncomingEthRequest::GetBlockBodies {
                    peer_id,
                    request,
                    response,
                })
            }
            PeerRequest::GetNodeData { request, response } => {
                self.delegate_eth_request(IncomingEthRequest::GetNodeData {
                    peer_id,
                    request,
                    response,
                })
            }
            PeerRequest::GetReceipts { request, response } => {
                self.delegate_eth_request(IncomingEthRequest::GetReceipts {
                    peer_id,
                    request,
                    response,
                })
            }
            PeerRequest::GetReceipts69 { request, response } => {
                self.delegate_eth_request(IncomingEthRequest::GetReceipts69 {
                    peer_id,
                    request,
                    response,
                })
            }
            PeerRequest::GetReceipts70 { request, response } => {
                self.delegate_eth_request(IncomingEthRequest::GetReceipts70 {
                    peer_id,
                    request,
                    response,
                })
            }
            PeerRequest::GetBlockAccessLists { request, response } => {
                self.delegate_eth_request(IncomingEthRequest::GetBlockAccessLists {
                    peer_id,
                    request,
                    response,
                })
            }
            PeerRequest::GetCells { request, response } => self
                .delegate_eth_request(IncomingEthRequest::GetCells { peer_id, request, response }),
            PeerRequest::GetPooledTransactions { request, response } => {
                self.notify_tx_manager(NetworkTransactionEvent::GetPooledTransactions {
                    peer_id,
                    request,
                    response,
                });
            }
            PeerRequest::GetSnap { request, response } => self
                .delegate_eth_request(IncomingEthRequest::GetSnap { peer_id, request, response }),
        }
    }

    /// Invoked after a `NewBlock` message from the peer was validated
    fn on_block_import_result(&mut self, event: BlockImportEvent<N::NewBlockPayload>) {
        match event {
            BlockImportEvent::Announcement(validation) => match validation {
                BlockValidation::ValidHeader { block } => {
                    self.swarm.state_mut().announce_new_block(block);
                }
                BlockValidation::ValidBlock { block } => {
                    self.swarm.state_mut().announce_new_block_hash(block);
                }
            },
            BlockImportEvent::Outcome(outcome) => {
                let BlockImportOutcome { peer, result } = outcome;
                match result {
                    Ok(validated_block) => match validated_block {
                        BlockValidation::ValidHeader { block } => {
                            self.swarm.state_mut().update_peer_block(
                                &peer,
                                block.hash,
                                block.number(),
                            );
                            self.swarm.state_mut().announce_new_block(block);
                        }
                        BlockValidation::ValidBlock { block } => {
                            self.swarm.state_mut().announce_new_block_hash(block);
                        }
                    },
                    Err(_err) => {
                        self.swarm
                            .state_mut()
                            .peers_mut()
                            .apply_reputation_change(&peer, ReputationChangeKind::BadBlock);
                    }
                }
            }
        }
    }

    /// Enforces [EIP-3675](https://eips.ethereum.org/EIPS/eip-3675#devp2p) consensus rules for the network protocol
    ///
    /// Depending on the mode of the network:
    ///    - disconnect peer if in POS
    ///    - execute the closure if in POW
    fn within_pow_or_disconnect<F>(&mut self, peer_id: PeerId, only_pow: F)
    where
        F: FnOnce(&mut Self),
    {
        // reject message in POS
        if self.handle.mode().is_stake() {
            // connections to peers which send invalid messages should be terminated
            self.swarm
                .sessions_mut()
                .disconnect(peer_id, Some(DisconnectReason::SubprotocolSpecific));
        } else {
            only_pow(self);
        }
    }

    /// Handles a received Message from the peer's session.
    fn on_peer_message(&mut self, peer_id: PeerId, msg: PeerMessage<N>) {
        match msg {
            PeerMessage::NewBlockHashes(hashes) => {
                self.within_pow_or_disconnect(peer_id, |this| {
                    // update peer's state, to track what blocks this peer has seen
                    this.swarm.state_mut().on_new_block_hashes(peer_id, hashes.to_vec());
                    // start block import process for the hashes
                    this.block_import.on_new_block(peer_id, NewBlockEvent::Hashes(hashes));
                })
            }
            PeerMessage::NewBlock(block) => {
                self.within_pow_or_disconnect(peer_id, move |this| {
                    // BSC vote propagation compares this live TD with the local head.
                    if let Some(td) = block.block.td() {
                        this.swarm.sessions_mut().update_peer_td(&peer_id, td);
                    }
                    this.swarm.state_mut().mark_peer_knows_block(peer_id, block.hash);
                    // start block import process
                    this.block_import.on_new_block(peer_id, NewBlockEvent::Block(block));
                });
            }
            PeerMessage::PooledTransactions(msg) => {
                self.notify_tx_manager(NetworkTransactionEvent::IncomingPooledTransactionHashes {
                    peer_id,
                    msg,
                });
            }
            PeerMessage::EthRequest(req) => {
                self.on_eth_request(peer_id, req);
            }
            PeerMessage::ReceivedTransaction(msg) => {
                self.notify_tx_manager(NetworkTransactionEvent::IncomingTransactions {
                    peer_id,
                    msg,
                });
            }
            PeerMessage::SendTransactions(_) | PeerMessage::SendBroadcastPoolTransactions(_) => {
                unreachable!("Not emitted by session")
            }
            PeerMessage::BlockRangeUpdated(_) => {}
            PeerMessage::Other(other) => {
                debug!(target: "net", message_id=%other.id, "Ignoring unsupported message");
            }
        }
    }

    /// Each block kind receives a finite share; ordinary/control and Swarm processing still run.
    fn poll_block_announcements(&mut self, cx: &mut Context<'_>) -> bool {
        let mut exhausted = false;
        for full in [true, false] {
            for index in 0..BLOCK_ANNOUNCEMENT_POLL_BUDGET {
                let incoming = if full {
                    self.full_blocks_rx.poll_recv(cx)
                } else {
                    self.block_hashes_rx.poll_recv(cx)
                };
                let Poll::Ready(Some(queued)) = incoming else { break };
                self.on_block_announcement(queued);
                exhausted |= index + 1 == BLOCK_ANNOUNCEMENT_POLL_BUDGET;
            }
        }
        exhausted
    }

    fn on_block_announcement(&mut self, queued: QueuedBlockAnnouncement<N>) {
        let QueuedBlockAnnouncement { peer_id, message, admitted, guard, deduplicate } = queued;
        let kind = MessageKind::of_peer(&message);
        metrics::histogram!("network.block_announcement_manager_queue_wait_seconds", "kind" => kind.label())
            .record(admitted.elapsed().as_secs_f64());
        if guard.is_some_and(|ready| !ready(&message)) {
            block_ingress_dropped(kind, "guard_unready");
            return
        }
        let accepted = if deduplicate {
            self.swarm.send_block_announcement_once_at(peer_id, message, admitted)
        } else {
            self.swarm.sessions().send_message_at(&peer_id, message, admitted)
        };
        if !accepted {
            block_ingress_dropped(kind, "session_rejected");
        }
    }

    /// Handler for received messages from a handle
    fn on_handle_message(&mut self, msg: NetworkHandleMessage<N>) {
        match msg {
            NetworkHandleMessage::DiscoveryListener(tx) => {
                self.swarm.state_mut().discovery_mut().add_listener(tx);
            }
            NetworkHandleMessage::AnnounceBlock(block, hash) => {
                if self.handle.mode().is_stake() {
                    // See [EIP-3675](https://eips.ethereum.org/EIPS/eip-3675#devp2p)
                    warn!(target: "net", "Peer performed block propagation, but it is not supported in proof of stake (EIP-3675)");
                    return
                }
                let msg = NewBlockMessage { hash, block: Arc::new(block) };
                self.swarm.state_mut().announce_new_block(msg);
            }
            NetworkHandleMessage::EthRequest { peer_id, request } => {
                self.swarm.sessions_mut().send_message(&peer_id, PeerMessage::EthRequest(request));
            }
            NetworkHandleMessage::SendTransaction { peer_id, msg } => {
                self.swarm
                    .sessions_mut()
                    .send_message(&peer_id, PeerMessage::SendTransactions(msg));
            }
            NetworkHandleMessage::SendBroadcastPoolTransactions { peer_id, msg } => {
                self.swarm
                    .sessions_mut()
                    .send_message(&peer_id, PeerMessage::SendBroadcastPoolTransactions(msg));
            }
            NetworkHandleMessage::SendPooledTransactionHashes { peer_id, msg } => {
                self.swarm
                    .sessions_mut()
                    .send_message(&peer_id, PeerMessage::PooledTransactions(msg));
            }
            NetworkHandleMessage::AddTrustedPeerId(peer_id) => {
                self.swarm.state_mut().add_trusted_peer_id(peer_id);
            }
            NetworkHandleMessage::AddTrustedPeerNode(trusted_peer) => {
                if !self.swarm.is_shutting_down() {
                    self.swarm.state_mut().add_trusted_peer_node(trusted_peer);
                }
            }
            NetworkHandleMessage::AddPeerAddress(peer, kind, addr) => {
                // only add peer if we are not shutting down
                if !self.swarm.is_shutting_down() {
                    self.swarm.state_mut().add_peer_kind(peer, kind, addr);
                }
            }
            NetworkHandleMessage::RemovePeer(peer_id, kind) => {
                self.swarm.state_mut().remove_peer_kind(peer_id, kind);
            }
            NetworkHandleMessage::DisconnectPeer(peer_id, reason) => {
                self.swarm.sessions_mut().disconnect(peer_id, reason);
            }
            NetworkHandleMessage::DisconnectSession(requests, reason) => {
                let peer_id = *requests.peer_id();
                // A reconnect gets a fresh request channel even when the peer ID stays the same.
                if self.swarm.state().session_requests(&peer_id).is_some_and(|active| {
                    active.to_session_tx.same_channel(&requests.to_session_tx)
                }) {
                    self.swarm.sessions().disconnect(peer_id, Some(reason));
                }
            }
            NetworkHandleMessage::BanPeer(peer_id) => {
                self.swarm.peers_mut().ban_peer_by_admin(peer_id);
            }
            NetworkHandleMessage::UnbanPeer(peer_id) => {
                self.swarm.peers_mut().unban_peer_by_admin(peer_id);
            }
            NetworkHandleMessage::ConnectPeer(peer_id, kind, addr) => {
                self.swarm.state_mut().add_and_connect(peer_id, kind, addr);
            }
            NetworkHandleMessage::SetNetworkState(net_state) => {
                // Sets network connection state between Active and Hibernate.
                // If hibernate stops the node to fill new outbound
                // connections, this is beneficial for sync stages that do not require a network
                // connection.
                self.swarm.on_network_state_change(net_state);
            }

            NetworkHandleMessage::Shutdown(tx) => {
                self.perform_network_shutdown();
                let _ = tx.send(());
            }
            NetworkHandleMessage::ReputationChange(peer_id, kind) => {
                self.swarm.peers_mut().apply_reputation_change(&peer_id, kind);
            }
            NetworkHandleMessage::GetReputationById(peer_id, tx) => {
                let _ = tx.send(self.swarm.peers().get_reputation(&peer_id));
            }
            NetworkHandleMessage::FetchClient(tx) => {
                let _ = tx.send(self.fetch_client());
            }
            NetworkHandleMessage::GetStatus(tx) => {
                let _ = tx.send(self.status());
            }
            NetworkHandleMessage::StatusUpdate { head } => {
                if let Some(transition) = self.swarm.sessions_mut().on_status_update(head) {
                    self.swarm.state_mut().update_fork_id(transition.current);
                }
            }
            NetworkHandleMessage::SetForkFilter { fork_filter } => {
                let fork_id = self.swarm.sessions_mut().set_fork_filter(fork_filter);
                self.swarm.state_mut().update_fork_id(fork_id);
            }
            NetworkHandleMessage::GetPeerInfos(tx) => {
                let _ = tx.send(self.get_peer_infos());
            }
            NetworkHandleMessage::GetPeerInfoById(peer_id, tx) => {
                let _ = tx.send(self.get_peer_info_by_id(peer_id));
            }
            NetworkHandleMessage::GetPeerInfosByIds(peer_ids, tx) => {
                let _ = tx.send(self.get_peer_infos_by_ids(peer_ids));
            }
            NetworkHandleMessage::GetPeerInfosByPeerKind(kind, tx) => {
                let peer_ids = self.swarm.peers().peers_by_kind(kind);
                let _ = tx.send(self.get_peer_infos_by_ids(peer_ids));
            }
            NetworkHandleMessage::AddRlpxSubProtocol(proto) => self.add_rlpx_sub_protocol(proto),
            NetworkHandleMessage::GetTransactionsHandle(tx) => {
                if let Some(ref tx_inner) = self.to_transactions_manager {
                    let _ = tx_inner.try_send(NetworkTransactionEvent::GetTransactionsHandle(tx));
                } else {
                    let _ = tx.send(None);
                }
            }
            NetworkHandleMessage::InternalBlockRangeUpdate(block_range_update) => {
                self.swarm.sessions_mut().update_advertised_block_range(block_range_update);
            }
            NetworkHandleMessage::EthMessage { peer_id, message } => {
                self.swarm.sessions_mut().send_message(&peer_id, message);
            }
        }
    }

    fn on_swarm_event(&mut self, event: SwarmEvent<N>) {
        // handle event
        match event {
            SwarmEvent::ValidMessage { peer_id, message } => self.on_peer_message(peer_id, message),
            SwarmEvent::TcpListenerClosed { remote_addr } => {
                trace!(target: "net", ?remote_addr, "TCP listener closed.");
            }
            SwarmEvent::TcpListenerError(err) => {
                trace!(target: "net", %err, "TCP connection error.");
            }
            SwarmEvent::IncomingTcpConnection { remote_addr, session_id } => {
                trace!(target: "net", ?session_id, ?remote_addr, "Incoming connection");
                self.metrics.total_incoming_connections.increment(1);
                self.update_pending_connection_metrics();
                self.metrics
                    .incoming_connections
                    .set(self.swarm.peers().num_inbound_connections() as f64);
            }
            SwarmEvent::OutgoingTcpConnection { remote_addr, peer_id } => {
                trace!(target: "net", ?remote_addr, ?peer_id, "Starting outbound connection.");
                self.metrics.total_outgoing_connections.increment(1);
                self.update_pending_connection_metrics()
            }
            SwarmEvent::SessionEstablished {
                peer_id,
                remote_addr,
                client_version,
                capabilities,
                version,
                messages,
                status,
                direction,
            } => {
                let total_active = self.num_active_peers.fetch_add(1, Ordering::Relaxed) + 1;
                self.metrics.connected_peers.set(total_active as f64);
                debug!(
                    target: "net",
                    ?remote_addr,
                    %client_version,
                    ?peer_id,
                    ?total_active,
                    kind=%direction,
                    peer_enode=%NodeRecord::new(remote_addr, peer_id),
                    "Session established"
                );

                if direction.is_incoming() {
                    self.swarm
                        .state_mut()
                        .peers_mut()
                        .on_incoming_session_established(peer_id, remote_addr);
                }

                if direction.is_outgoing() {
                    self.swarm.peers_mut().on_active_outgoing_established(peer_id);
                }

                self.update_active_connection_metrics();
                self.update_pending_connection_metrics();

                let peer_kind = self
                    .swarm
                    .state()
                    .peers()
                    .peer_by_id(peer_id)
                    .map(|(_, kind)| kind)
                    .unwrap_or_default();
                let session_info = SessionInfo {
                    peer_id,
                    remote_addr,
                    client_version,
                    capabilities,
                    status,
                    version,
                    peer_kind,
                };

                self.event_sender
                    .notify(NetworkEvent::ActivePeerSession { info: session_info, messages });
            }
            SwarmEvent::PeerAdded(peer_id) => {
                trace!(target: "net", ?peer_id, "Peer added");
                self.event_sender.notify(NetworkEvent::Peer(PeerEvent::PeerAdded(peer_id)));
                self.metrics.tracked_peers.set(self.swarm.peers().num_known_peers() as f64);
            }
            SwarmEvent::PeerRemoved(peer_id) => {
                trace!(target: "net", ?peer_id, "Peer dropped");
                self.event_sender.notify(NetworkEvent::Peer(PeerEvent::PeerRemoved(peer_id)));
                self.metrics.tracked_peers.set(self.swarm.peers().num_known_peers() as f64);
            }
            SwarmEvent::SessionClosed { peer_id, remote_addr, error } => {
                let total_active = self.num_active_peers.fetch_sub(1, Ordering::Relaxed) - 1;
                self.metrics.connected_peers.set(total_active as f64);
                trace!(
                    target: "net",
                    ?remote_addr,
                    ?peer_id,
                    ?total_active,
                    ?error,
                    "Session disconnected"
                );

                // Capture direction before state is reset to Idle
                let is_inbound = self.swarm.peers().is_inbound_peer(&peer_id);

                let reason = if let Some(ref err) = error {
                    // If the connection was closed due to an error, we report
                    // the peer
                    self.swarm.peers_mut().on_active_session_dropped(&remote_addr, &peer_id, err);
                    self.backed_off_peers_metrics.increment_for_reason(
                        BackoffReason::from_disconnect(err.as_disconnected()),
                    );
                    err.as_disconnected()
                } else {
                    // Gracefully disconnected
                    self.swarm.peers_mut().on_active_session_gracefully_closed(peer_id);
                    self.backed_off_peers_metrics
                        .increment_for_reason(BackoffReason::GracefulClose);
                    None
                };
                self.closed_sessions_metrics.active.increment(1);
                self.update_active_connection_metrics();

                if let Some(reason) = reason {
                    if is_inbound {
                        self.disconnect_metrics.increment_inbound(reason);
                    } else {
                        self.disconnect_metrics.increment_outbound(reason);
                    }
                }
                self.metrics.backed_off_peers.set(self.swarm.peers().num_backed_off_peers() as f64);
                self.event_sender
                    .notify(NetworkEvent::Peer(PeerEvent::SessionClosed { peer_id, reason }));
            }
            SwarmEvent::IncomingPendingSessionClosed { remote_addr, error } => {
                trace!(
                    target: "net",
                    ?remote_addr,
                    ?error,
                    "Incoming pending session failed"
                );

                if let Some(ref err) = error {
                    self.swarm
                        .state_mut()
                        .peers_mut()
                        .on_incoming_pending_session_dropped(remote_addr, err);
                    self.pending_session_failure_metrics.inbound.increment(1);
                    if let Some(reason) = err.as_disconnected() {
                        self.disconnect_metrics.increment_inbound(reason);
                    }
                } else {
                    self.swarm
                        .state_mut()
                        .peers_mut()
                        .on_incoming_pending_session_gracefully_closed();
                }
                self.closed_sessions_metrics.incoming_pending.increment(1);
                self.update_pending_connection_metrics();
                self.metrics
                    .incoming_connections
                    .set(self.swarm.peers().num_inbound_connections() as f64);
            }
            SwarmEvent::OutgoingPendingSessionClosed { remote_addr, peer_id, error } => {
                trace!(
                    target: "net",
                    ?remote_addr,
                    ?peer_id,
                    ?error,
                    "Outgoing pending session failed"
                );

                if let Some(ref err) = error {
                    self.swarm.peers_mut().on_outgoing_pending_session_dropped(
                        &remote_addr,
                        &peer_id,
                        err,
                    );
                    self.pending_session_failure_metrics.outbound.increment(1);
                    self.backed_off_peers_metrics.increment_for_reason(
                        BackoffReason::from_disconnect(err.as_disconnected()),
                    );
                    if let Some(reason) = err.as_disconnected() {
                        self.disconnect_metrics.increment_outbound(reason);
                    }
                } else {
                    self.swarm
                        .state_mut()
                        .peers_mut()
                        .on_outgoing_pending_session_gracefully_closed(&peer_id);
                }
                self.closed_sessions_metrics.outgoing_pending.increment(1);
                self.update_pending_connection_metrics();
                self.metrics.backed_off_peers.set(self.swarm.peers().num_backed_off_peers() as f64);
            }
            SwarmEvent::OutgoingConnectionError { remote_addr, peer_id, error } => {
                trace!(
                    target: "net",
                    ?remote_addr,
                    ?peer_id,
                    %error,
                    "Outgoing connection error"
                );

                self.swarm.peers_mut().on_outgoing_connection_failure(
                    &remote_addr,
                    &peer_id,
                    &error,
                );

                self.backed_off_peers_metrics.increment_for_reason(BackoffReason::ConnectionError);
                self.metrics.backed_off_peers.set(self.swarm.peers().num_backed_off_peers() as f64);
                self.update_pending_connection_metrics();
            }
            SwarmEvent::BadMessage { peer_id } => {
                self.swarm
                    .state_mut()
                    .peers_mut()
                    .apply_reputation_change(&peer_id, ReputationChangeKind::BadMessage);
                self.metrics.invalid_messages_received.increment(1);
            }
            SwarmEvent::ProtocolBreach { peer_id } => {
                self.swarm
                    .state_mut()
                    .peers_mut()
                    .apply_reputation_change(&peer_id, ReputationChangeKind::BadProtocol);
            }
        }
    }

    /// Returns [`PeerInfo`] for all connected peers
    fn get_peer_infos(&self) -> Vec<PeerInfo> {
        self.swarm
            .sessions()
            .active_sessions()
            .iter()
            .filter_map(|(&peer_id, session)| {
                self.swarm
                    .state()
                    .peers()
                    .peer_by_id(peer_id)
                    .map(|(record, kind)| session.peer_info(&record, kind))
            })
            .collect()
    }

    /// Returns [`PeerInfo`] for a given peer.
    ///
    /// Returns `None` if there's no active session to the peer.
    fn get_peer_info_by_id(&self, peer_id: PeerId) -> Option<PeerInfo> {
        self.swarm.sessions().active_sessions().get(&peer_id).and_then(|session| {
            self.swarm
                .state()
                .peers()
                .peer_by_id(peer_id)
                .map(|(record, kind)| session.peer_info(&record, kind))
        })
    }

    /// Returns [`PeerInfo`] for a given peers.
    ///
    /// Ignore the non-active peer.
    fn get_peer_infos_by_ids(&self, peer_ids: impl IntoIterator<Item = PeerId>) -> Vec<PeerInfo> {
        peer_ids.into_iter().filter_map(|peer_id| self.get_peer_info_by_id(peer_id)).collect()
    }

    /// Updates the metrics for active,established connections
    #[inline]
    fn update_active_connection_metrics(&self) {
        self.metrics.incoming_connections.set(self.swarm.peers().num_inbound_connections() as f64);
        self.metrics.outgoing_connections.set(self.swarm.peers().num_outbound_connections() as f64);
    }

    /// Updates the metrics for pending connections
    #[inline]
    fn update_pending_connection_metrics(&self) {
        self.metrics
            .pending_outgoing_connections
            .set(self.swarm.peers().num_pending_outbound_connections() as f64);
        self.metrics
            .total_pending_connections
            .set(self.swarm.sessions().num_pending_connections() as f64);
    }

    /// Drives the [`NetworkManager`] future until a [`GracefulShutdown`] signal is received.
    ///
    /// This invokes the given function `shutdown_hook` while holding the graceful shutdown guard.
    pub async fn run_until_graceful_shutdown<F, R>(
        mut self,
        shutdown: GracefulShutdown,
        shutdown_hook: F,
    ) -> R
    where
        F: FnOnce(Self) -> R,
    {
        let mut graceful_guard = None;
        tokio::select! {
            _ = &mut self => {},
            guard = shutdown => {
                graceful_guard = Some(guard);
            },
        }

        self.perform_network_shutdown();
        let res = shutdown_hook(self);
        drop(graceful_guard);
        res
    }

    /// Performs a graceful network shutdown by stopping new connections from being accepted while
    /// draining current and pending connections.
    fn perform_network_shutdown(&mut self) {
        self.full_blocks_rx.close();
        self.block_hashes_rx.close();
        for queue in [&mut self.full_blocks_rx, &mut self.block_hashes_rx] {
            while let Ok(queued) = queue.try_recv() {
                block_ingress_dropped(MessageKind::of_peer(&queued.message), "shutdown");
            }
        }
        // Set connection status to `Shutdown`. Stops node from accepting
        // new incoming connections as well as sending connection requests to newly
        // discovered nodes.
        self.swarm.on_shutdown_requested();
        // Disconnect all active connections
        self.swarm.sessions_mut().disconnect_all(Some(DisconnectReason::ClientQuitting));
        // drop pending connections
        self.swarm.sessions_mut().disconnect_all_pending();
    }
}

impl<N: NetworkPrimitives> Future for NetworkManager<N> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let start = Instant::now();
        let mut poll_durations = NetworkManagerPollDurations::default();

        let this = self.get_mut();

        // poll new block imports (expected to be a noop for POS)
        while let Poll::Ready(outcome) = this.block_import.poll(cx) {
            this.on_block_import_result(outcome);
        }

        // These loops drive the entire state of network and does a lot of work. Under heavy load
        // (many messages/events), data may arrive faster than it can be processed (incoming
        // messages/requests -> events), and it is possible that more data has already arrived by
        // the time an internal event is processed. Which could turn this loop into a busy loop.
        // Without yielding back to the executor, it can starve other tasks waiting on that
        // executor to execute them, or drive underlying resources To prevent this, we
        // preemptively return control when the `budget` is exhausted. The value itself is chosen
        // somewhat arbitrarily, it is high enough so the swarm can make meaningful progress but
        // low enough that this loop does not starve other tasks for too long. If the budget is
        // exhausted we manually yield back control to the (coop) scheduler. This manual yield
        // point should prevent situations where polling appears to be frozen. See also
        // <https://tokio.rs/blog/2020-04-preemption> And tokio's docs on cooperative scheduling
        // <https://docs.rs/tokio/latest/tokio/task/#cooperative-scheduling>
        //
        // Testing has shown that this loop naturally reaches the pending state within 1-5
        // iterations in << 100µs in most cases. On average it requires ~50µs, which is inside the
        // range of what's recommended as rule of thumb.
        // <https://ryhl.io/blog/async-what-is-blocking/>

        // process incoming messages from a handle (`TransactionsManager` has one)
        //
        // will only be closed if the channel was deliberately closed since we always have an
        // instance of `NetworkHandle`
        let start_network_handle = Instant::now();
        let maybe_more_blocks = this.poll_block_announcements(cx);
        let maybe_more_handle_messages = poll_nested_stream_with_budget!(
            "net",
            "Network message channel",
            DEFAULT_BUDGET_TRY_DRAIN_NETWORK_HANDLE_CHANNEL,
            this.from_handle_rx.poll_next_unpin(cx),
            |msg| this.on_handle_message(msg),
            error!("Network channel closed");
        );
        poll_durations.acc_network_handle = start_network_handle.elapsed();

        // process incoming messages from the network
        let maybe_more_swarm_events = poll_nested_stream_with_budget!(
            "net",
            "Swarm events stream",
            DEFAULT_BUDGET_TRY_DRAIN_SWARM,
            this.swarm.poll_next_unpin(cx),
            |event| this.on_swarm_event(event),
        );
        poll_durations.acc_swarm =
            start_network_handle.elapsed() - poll_durations.acc_network_handle;

        // all streams are fully drained and import futures pending
        if maybe_more_blocks || maybe_more_handle_messages || maybe_more_swarm_events {
            // make sure we're woken up again
            cx.waker().wake_by_ref();
            return Poll::Pending
        }

        this.update_poll_metrics(start, poll_durations);

        Poll::Pending
    }
}

#[derive(Debug, Default)]
struct NetworkManagerPollDurations {
    acc_network_handle: Duration,
    acc_swarm: Duration,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BlockAnnouncementAdmissionError, NetworkConfigBuilder, PeersConfig, SessionsConfig,
    };
    use alloy_primitives::{B256, U128, U256};
    use futures::{future::poll_fn, task::noop_waker_ref};
    use metrics::{atomics::AtomicU64, Gauge};
    use reth_eth_wire::{EthVersion, HelloMessageWithProtocols, NewBlock};
    use reth_ethereum_primitives::Block;
    use reth_network_api::{NetworkEventListenerProvider, Peers};
    use reth_network_types::{PeerAddr, PeerKind, SessionLimits};
    use reth_storage_api::noop::NoopProvider;
    use reth_tasks::Runtime;
    use tokio::net::{TcpListener, TcpStream};

    fn ingress_test_config() -> crate::NetworkConfig<NoopProvider, EthNetworkPrimitives> {
        let builder = NetworkConfigBuilder::<EthNetworkPrimitives>::new(
            SecretKey::new(&mut rand::rng()),
            Runtime::test(),
        )
        .disable_discovery()
        .listener_addr("127.0.0.1:0".parse().unwrap())
        .peer_config(PeersConfig::test())
        .with_pow();
        let hello = HelloMessageWithProtocols::builder(builder.get_peer_id())
            .protocols([EthVersion::Eth68.into()])
            .build();
        builder.hello_message(hello).build(NoopProvider::default())
    }

    fn ingress_full_message() -> PeerMessage<EthNetworkPrimitives> {
        let block = Block::default();
        PeerMessage::NewBlock(NewBlockMessage {
            hash: block.header.hash_slow(),
            block: Arc::new(NewBlock { block, td: U128::ZERO }),
        })
    }

    fn ingress_hash_message(count: usize) -> PeerMessage<EthNetworkPrimitives> {
        PeerMessage::NewBlockHashes(reth_eth_wire::NewBlockHashes(vec![
            reth_eth_wire::BlockHashNumber::default(); count
        ]))
    }

    #[tokio::test]
    async fn targeted_block_manager_ingress_is_bounded_and_shutdown_releases_queued_work() {
        let mut manager = NetworkManager::new(ingress_test_config()).await.unwrap();
        let handle = manager.handle().clone();
        let peer = PeerId::random();
        for _ in 0..BLOCK_ANNOUNCEMENT_INGRESS_CAPACITY {
            assert_eq!(
                handle.try_send_block_announcement(peer, ingress_full_message(), None),
                Ok(())
            );
            assert_eq!(
                handle.try_send_block_announcement(peer, ingress_hash_message(0), None),
                Ok(())
            );
        }
        assert_eq!(
            handle.try_send_block_announcement(peer, ingress_full_message(), None),
            Err(BlockAnnouncementAdmissionError::Full)
        );
        assert_eq!(
            handle.try_send_block_announcement(peer, ingress_hash_message(1), None),
            Err(BlockAnnouncementAdmissionError::Full)
        );
        assert_eq!(
            handle.try_send_block_announcement(peer, ingress_hash_message(17), None),
            Err(BlockAnnouncementAdmissionError::TooManyHashes)
        );
        assert_eq!(
            handle.try_send_block_announcement(
                peer,
                PeerMessage::PooledTransactions(
                    reth_eth_wire::NewPooledTransactionHashes66(Vec::new()).into()
                ),
                None
            ),
            Err(BlockAnnouncementAdmissionError::NotBlockAnnouncement)
        );
        drop(manager.full_blocks_rx.try_recv().unwrap());
        let marker = Arc::new(());
        let weak = Arc::downgrade(&marker);
        let guard: crate::BlockAnnouncementGuard<EthNetworkPrimitives> = Arc::new(move |_| {
            let _ = &marker;
            true
        });
        assert_eq!(
            handle.try_send_block_announcement(peer, ingress_full_message(), Some(guard)),
            Ok(())
        );
        manager.perform_network_shutdown();
        assert!(weak.upgrade().is_none(), "shutdown drops already queued payloads/guards");
        assert!(manager.full_blocks_rx.is_empty());
        assert!(manager.block_hashes_rx.is_empty());
        for message in [ingress_full_message(), ingress_hash_message(1)] {
            assert_eq!(
                handle.try_send_block_announcement(peer, message, None),
                Err(BlockAnnouncementAdmissionError::Closed)
            );
        }
        drop(manager);
        assert_eq!(
            handle.try_send_block_announcement(peer, ingress_hash_message(1), None),
            Err(BlockAnnouncementAdmissionError::Closed)
        );
    }

    #[derive(Debug)]
    struct IngressImportSpy(mpsc::UnboundedSender<NewBlockEvent>);

    impl BlockImport for IngressImportSpy {
        fn on_new_block(&mut self, _: PeerId, event: NewBlockEvent) {
            self.0.send(event).unwrap();
        }
        fn poll(&mut self, _: &mut Context<'_>) -> Poll<BlockImportEvent<NewBlock>> {
            Poll::Pending
        }
    }

    #[tokio::test]
    async fn targeted_block_manager_ingress_bypasses_real_transaction_backlog_and_rechecks_guard() {
        let mut local = NetworkManager::new(ingress_test_config()).await.unwrap();
        let mut remote = NetworkManager::new(ingress_test_config()).await.unwrap();
        let (remote_tx, mut received) = mpsc::unbounded_channel();
        remote.block_import = Box::new(IngressImportSpy(remote_tx));
        let peer = *remote.peer_id();
        local.swarm.peers_mut().add_and_connect_kind(
            peer,
            PeerKind::Basic,
            PeerAddr::from_tcp(remote.local_addr()),
            None,
        );
        tokio::time::timeout(
            Duration::from_secs(5),
            poll_fn(|cx| {
                assert!(Pin::new(&mut local).poll(cx).is_pending());
                assert!(Pin::new(&mut remote).poll(cx).is_pending());
                if local.get_peer_info_by_id(peer).is_some() &&
                    remote.get_peer_info_by_id(*local.peer_id()).is_some()
                {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }),
        )
        .await
        .unwrap();
        let handle = local.handle().clone();
        for _ in 0..400 {
            handle.send_transactions(peer, Vec::new());
        }
        // Exercise the compatibility public entry point as well as the explicit admission API.
        handle.send_eth_message(peer, ingress_full_message());
        assert!(handle.try_send_block_announcement(peer, ingress_hash_message(1), None).is_ok());
        assert_eq!(local.from_handle_rx.as_ref().len(), 400);
        assert!(futures::poll!(Pin::new(&mut local)).is_pending());
        let backlog = local.from_handle_rx.as_ref().len();
        assert!(backlog > 0 && backlog < 400, "ordinary ingress also gets its poll budget");
        assert!(local.full_blocks_rx.is_empty() && local.block_hashes_rx.is_empty());
        let mut full = false;
        let mut hashes = false;
        tokio::time::timeout(
            Duration::from_secs(5),
            poll_fn(|cx| {
                // Do not poll local again: the older common FIFO remains backlogged.
                assert!(Pin::new(&mut remote).poll(cx).is_pending());
                while let Poll::Ready(Some(event)) = received.poll_recv(cx) {
                    match event {
                        NewBlockEvent::Block(_) => full = true,
                        NewBlockEvent::Hashes(_) => hashes = true,
                    }
                }
                if full && hashes {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }),
        )
        .await
        .expect("both public block lanes must reach the real peer ahead of the manager TX backlog");
        assert_eq!(local.from_handle_rx.as_ref().len(), backlog);

        let ready = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let guard: crate::BlockAnnouncementGuard<EthNetworkPrimitives> = {
            let ready = ready.clone();
            let calls = calls.clone();
            Arc::new(move |_| {
                calls.fetch_add(1, Ordering::Relaxed);
                ready.load(Ordering::Relaxed)
            })
        };
        for message in [ingress_full_message(), ingress_hash_message(1)] {
            assert!(handle.try_send_block_announcement(peer, message, Some(guard.clone())).is_ok());
        }
        ready.store(false, Ordering::Relaxed);
        assert!(futures::poll!(Pin::new(&mut local)).is_pending());
        assert_eq!(calls.load(Ordering::Relaxed), 2, "readiness is checked after manager waiting");
        // Rejection releases both ingress slots; it does not silently create retry work.
        assert!(local.full_blocks_rx.is_empty() && local.block_hashes_rx.is_empty());
        // A later full block is a wire-order barrier for both rejected messages. Poll the remote
        // through this marker so an idle remote manager cannot hide an accidentally forwarded item.
        let mut marker = Block::default();
        marker.header.number = 99;
        let marker = PeerMessage::NewBlock(NewBlockMessage {
            hash: marker.header.hash_slow(),
            block: Arc::new(NewBlock { block: marker, td: U128::ZERO }),
        });
        assert!(handle.try_send_block_announcement(peer, marker, None).is_ok());
        assert!(futures::poll!(Pin::new(&mut local)).is_pending());
        tokio::time::timeout(
            Duration::from_secs(5),
            poll_fn(|cx| {
                assert!(Pin::new(&mut remote).poll(cx).is_pending());
                match received.poll_recv(cx) {
                    Poll::Ready(Some(NewBlockEvent::Block(block))) => {
                        assert_eq!(
                            block.block.block.header.number, 99,
                            "rejected full must not reach session"
                        );
                        Poll::Ready(())
                    }
                    Poll::Ready(Some(NewBlockEvent::Hashes(_))) => {
                        panic!("rejected hashes must not reach session")
                    }
                    _ => Poll::Pending,
                }
            }),
        )
        .await
        .unwrap();
        for _ in 0..BLOCK_ANNOUNCEMENT_INGRESS_CAPACITY {
            assert!(handle
                .try_send_block_announcement(peer, ingress_full_message(), Some(guard.clone()))
                .is_ok());
            assert!(handle
                .try_send_block_announcement(peer, ingress_hash_message(1), Some(guard.clone()))
                .is_ok());
        }
        // With both block lanes continuously saturated, ordinary control and Swarm still advance.
        // Place an inbound block on the socket, then leave the remote manager idle.
        let (local_tx, mut inbound) = mpsc::unbounded_channel();
        local.block_import = Box::new(IngressImportSpy(local_tx));
        remote.handle().send_eth_message(*local.peer_id(), ingress_full_message());
        assert!(futures::poll!(Pin::new(&mut remote)).is_pending());
        tokio::time::timeout(
            Duration::from_secs(5),
            poll_fn(|cx| {
                let (tx, mut rx) = tokio::sync::oneshot::channel();
                // Put this control request ahead of the sustained ordinary traffic for this poll.
                while local.from_handle_rx.as_mut().try_recv().is_ok() {}
                handle.send_message(NetworkHandleMessage::GetPeerInfos(tx));
                for _ in 0..100 {
                    handle.send_transactions(peer, Vec::new());
                }
                let before = calls.load(Ordering::Relaxed);
                let full_before = local.full_blocks_rx.len();
                let hashes_before = local.block_hashes_rx.len();
                assert!(Pin::new(&mut local).poll(cx).is_pending());
                assert!(
                    rx.try_recv().is_ok(),
                    "ordinary control progresses under full/hash saturation"
                );
                assert!(calls.load(Ordering::Relaxed) > before);
                assert_eq!(
                    full_before - local.full_blocks_rx.len(),
                    BLOCK_ANNOUNCEMENT_POLL_BUDGET
                );
                assert_eq!(
                    hashes_before - local.block_hashes_rx.len(),
                    BLOCK_ANNOUNCEMENT_POLL_BUDGET
                );
                assert!(!local.full_blocks_rx.is_empty() && !local.block_hashes_rx.is_empty());
                while handle
                    .try_send_block_announcement(peer, ingress_full_message(), Some(guard.clone()))
                    .is_ok()
                {}
                while handle
                    .try_send_block_announcement(peer, ingress_hash_message(1), Some(guard.clone()))
                    .is_ok()
                {}
                if let Poll::Ready(Some(NewBlockEvent::Block(_))) = inbound.poll_recv(cx) {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }),
        )
        .await
        .expect("Swarm must receive while all three manager ingress lanes stay busy");
        assert!(received.try_recv().is_err(), "rejected guards must not reach the remote session");
    }

    #[tokio::test]
    async fn rejected_dials_release_slots_and_refill() {
        for limit in [Some(0), Some(1), None] {
            let mut networks = Vec::new();
            for index in 0..3 {
                let sessions = SessionsConfig {
                    limits: SessionLimits {
                        max_pending_outbound: if index == 0 { limit } else { None },
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let config = NetworkConfigBuilder::<EthNetworkPrimitives>::new(
                    SecretKey::new(&mut rand::rng()),
                    Runtime::test(),
                )
                .disable_discovery()
                .listener_addr("127.0.0.1:0".parse().unwrap())
                .peer_config(PeersConfig::test().with_max_outbound(2))
                .sessions_config(sessions)
                .build(NoopProvider::default());
                networks.push(NetworkManager::new(config).await.unwrap());
            }
            let (local, remotes) = networks.split_first_mut().unwrap();
            for remote in remotes.iter() {
                local.swarm.peers_mut().add_and_connect_kind(
                    *remote.peer_id(),
                    PeerKind::Basic,
                    PeerAddr::from_tcp(remote.swarm.listener().local_address()),
                    None,
                );
            }
            let mut cx = Context::from_waker(noop_waker_ref());
            assert!(Pin::new(&mut *local).poll(&mut cx).is_pending());
            assert_eq!(
                local.swarm.peers().num_pending_outbound_connections(),
                limit.map_or(2, |limit| limit as usize),
            );
            assert_eq!(local.swarm.peers().num_outbound_connections(), 0);
            if limit == Some(0) {
                continue
            }

            tokio::time::timeout(
                Duration::from_secs(5),
                poll_fn(|cx| {
                    assert!(Pin::new(&mut *local).poll(cx).is_pending());
                    for remote in remotes.iter_mut() {
                        assert!(Pin::new(remote).poll(cx).is_pending());
                    }
                    if local.swarm.peers().num_outbound_connections() == 2 {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                }),
            )
            .await
            .expect("rejected peers must be retried after session capacity becomes available");
            assert_eq!(local.swarm.peers().num_pending_outbound_connections(), 0);
        }
    }

    #[tokio::test]
    async fn inbound_replacement_refreshes_pending_connection_metrics() {
        let config = || {
            NetworkConfigBuilder::<EthNetworkPrimitives>::new(
                SecretKey::new(&mut rand::rng()),
                Runtime::test(),
            )
            .disable_discovery()
            .listener_addr("127.0.0.1:0".parse().unwrap())
            .peer_config(PeersConfig::test())
            .build(NoopProvider::default())
        };
        let mut local = NetworkManager::new(config()).await.unwrap();
        let mut remote = NetworkManager::new(config()).await.unwrap();
        let stalled = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let pending_outgoing = Arc::new(AtomicU64::new(0));
        let total_pending = Arc::new(AtomicU64::new(0));
        local.metrics.pending_outgoing_connections = Gauge::from_arc(pending_outgoing.clone());
        local.metrics.total_pending_connections = Gauge::from_arc(total_pending.clone());
        local.swarm.peers_mut().add_and_connect_kind(
            *remote.peer_id(),
            PeerKind::Basic,
            PeerAddr::from_tcp(stalled.local_addr().unwrap()),
            None,
        );
        assert!(futures::poll!(Pin::new(&mut local)).is_pending());
        assert_eq!(f64::from_bits(pending_outgoing.load(Ordering::Relaxed)), 1.0);
        remote.swarm.peers_mut().add_and_connect_kind(
            *local.peer_id(),
            PeerKind::Basic,
            PeerAddr::from_tcp(local.local_addr()),
            None,
        );
        tokio::time::timeout(
            Duration::from_secs(5),
            poll_fn(|cx| {
                assert!(Pin::new(&mut local).poll(cx).is_pending());
                assert!(Pin::new(&mut remote).poll(cx).is_pending());
                if local.swarm.peers().num_inbound_connections() == 1 {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }),
        )
        .await
        .unwrap();
        assert_eq!(local.swarm.peers().num_pending_outbound_connections(), 0);
        assert_eq!(f64::from_bits(pending_outgoing.load(Ordering::Relaxed)), 0.0);
        assert_eq!(f64::from_bits(total_pending.load(Ordering::Relaxed)), 0.0);
    }

    #[tokio::test]
    async fn incoming_handshake_failure_refreshes_pending_connection_metrics() {
        let config = NetworkConfigBuilder::<EthNetworkPrimitives>::new(
            SecretKey::new(&mut rand::rng()),
            Runtime::test(),
        )
        .disable_discovery()
        .listener_addr("127.0.0.1:0".parse().unwrap())
        .peer_config(PeersConfig::test())
        .build(NoopProvider::default());
        let mut network = NetworkManager::new(config).await.unwrap();
        let total_pending = Arc::new(AtomicU64::new(0));
        network.metrics.total_pending_connections = Gauge::from_arc(total_pending.clone());
        let stream = TcpStream::connect(network.local_addr()).await.unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            poll_fn(|cx| {
                assert!(Pin::new(&mut network).poll(cx).is_pending());
                if network.swarm.sessions().num_pending_connections() == 1 {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }),
        )
        .await
        .unwrap();
        assert_eq!(f64::from_bits(total_pending.load(Ordering::Relaxed)), 1.0);
        drop(stream);
        tokio::time::timeout(
            Duration::from_secs(5),
            poll_fn(|cx| {
                assert!(Pin::new(&mut network).poll(cx).is_pending());
                if network.swarm.sessions().num_pending_connections() == 0 {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }),
        )
        .await
        .unwrap();
        assert_eq!(f64::from_bits(total_pending.load(Ordering::Relaxed)), 0.0);
    }

    #[tokio::test]
    async fn peer_info_tracks_total_difficulty_after_handshake() {
        let config = || {
            let builder = NetworkConfigBuilder::<EthNetworkPrimitives>::new(
                SecretKey::new(&mut rand::rng()),
                Runtime::test(),
            )
            .disable_discovery()
            .listener_addr("127.0.0.1:0".parse().unwrap())
            .peer_config(PeersConfig::test())
            .with_pow();
            let hello = HelloMessageWithProtocols::builder(builder.get_peer_id())
                .protocols([EthVersion::Eth68.into()])
                .build();
            builder.hello_message(hello).build(NoopProvider::default())
        };
        let mut local = NetworkManager::new(config()).await.unwrap();
        let mut remote = NetworkManager::new(config()).await.unwrap();
        let peer_id = *remote.peer_id();
        local.swarm.peers_mut().add_and_connect_kind(
            peer_id,
            PeerKind::Basic,
            PeerAddr::from_tcp(remote.swarm.listener().local_address()),
            None,
        );
        tokio::time::timeout(
            Duration::from_secs(5),
            poll_fn(|cx| {
                assert!(Pin::new(&mut local).poll(cx).is_pending());
                assert!(Pin::new(&mut remote).poll(cx).is_pending());
                if local.get_peer_info_by_id(peer_id).is_some() {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }),
        )
        .await
        .unwrap();
        let handshake_td = local.get_peer_info_by_id(peer_id).unwrap().best_td.unwrap();
        // BSC stops forwarding votes once peer TD trails the local head by more than 1000.
        for delta in [1002, 2004] {
            let td = handshake_td + U256::from(delta);
            let mut block = NewBlock { block: Block::default(), td: U128::from(td) };
            block.block.header.number = delta / 2;
            block.block.header.difficulty = U256::from(2);
            local.on_peer_message(
                peer_id,
                PeerMessage::NewBlock(NewBlockMessage {
                    hash: block.block.header.hash_slow(),
                    block: Arc::new(block),
                }),
            );
            assert_eq!(local.get_peer_info_by_id(peer_id).unwrap().best_td, Some(td));
            assert_eq!(local.get_peer_infos()[0].best_td, Some(td));
            assert_eq!(local.get_peer_infos_by_ids([peer_id])[0].best_td, Some(td));
            assert_eq!(
                local.swarm.sessions().active_sessions()[&peer_id].status.total_difficulty,
                Some(handshake_td),
            );
        }
    }

    #[tokio::test]
    async fn swarm_rejected_block_admission_keeps_retry_eligible() {
        let config = NetworkConfigBuilder::<EthNetworkPrimitives>::new(
            SecretKey::new(&mut rand::rng()),
            Runtime::test(),
        )
        .disable_discovery()
        .listener_addr("127.0.0.1:0".parse().unwrap())
        .build(NoopProvider::default());
        let mut network = NetworkManager::new(config).await.unwrap();
        let peer = PeerId::random();
        let (tx, _rx) = mpsc::channel(1);
        network.swarm.state_mut().on_session_activated(crate::state::SessionActivation {
            peer,
            capabilities: Arc::new(reth_eth_wire::Capabilities::from(Vec::new())),
            version: reth_eth_wire::EthVersion::Eth67,
            status: Arc::default(),
            request_tx: reth_network_api::PeerRequestSender::new(peer, tx),
            timeout: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            range_info: None,
            supports_snap: false,
        });
        assert!(!network.swarm.sessions().active_sessions().contains_key(&peer));
        let message = NewBlockMessage {
            hash: B256::repeat_byte(42),
            block: Arc::new(NewBlock { block: Block::default(), td: U128::ZERO }),
        };
        for hashes_only in [false, true] {
            for _ in 0..2 {
                if hashes_only {
                    network.swarm.state_mut().announce_new_block_hash(message.clone());
                } else {
                    network.swarm.state_mut().announce_new_block(message.clone());
                }
                assert!(network
                    .swarm
                    .poll_next_unpin(&mut Context::from_waker(noop_waker_ref()))
                    .is_pending());
                assert!(
                    !network.swarm.state().peer_knows_block(&peer, &message.hash),
                    "Swarm must honor SessionManager rejection"
                );
            }
            network.swarm.state_mut().announce_new_block_hash(message.clone());
            assert!(
                matches!(
                    network.swarm.state_mut().poll(&mut Context::from_waker(noop_waker_ref())),
                    Poll::Ready(crate::state::StateAction::NewBlockHashes { .. })
                ),
                "later announcement remains eligible"
            );
        }
    }

    #[tokio::test]
    async fn targeted_once_marks_shared_knowledge_only_after_guard_and_session_acceptance() {
        let mut local = NetworkManager::new(ingress_test_config()).await.unwrap();
        let mut remote = NetworkManager::new(ingress_test_config()).await.unwrap();
        let peer = *remote.peer_id();
        local.handle().add_peer(peer, remote.local_addr());
        tokio::time::timeout(
            Duration::from_secs(5),
            poll_fn(|cx| {
                assert!(Pin::new(&mut local).poll(cx).is_pending());
                assert!(Pin::new(&mut remote).poll(cx).is_pending());
                if local.get_peer_info_by_id(peer).is_some() &&
                    remote.get_peer_info_by_id(*local.peer_id()).is_some()
                {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }),
        )
        .await
        .unwrap();
        let before = local.get_peer_info_by_id(peer).unwrap();
        let mut block = Block::default();
        block.header.number = 42;
        let block = NewBlockMessage {
            hash: block.header.hash_slow(),
            block: Arc::new(NewBlock { block, td: U128::ZERO }),
        };
        let handle = local.handle().clone();
        let mut cx = Context::from_waker(noop_waker_ref());
        assert_eq!(
            handle.try_send_block_announcement_once(
                peer,
                PeerMessage::NewBlock(block.clone()),
                Some(Arc::new(|_| false)),
            ),
            Ok(())
        );
        local.poll_block_announcements(&mut cx);
        assert!(!local.swarm.state().peer_knows_block(&peer, &block.hash));
        assert_eq!(
            handle.try_send_block_announcement_once(
                peer,
                PeerMessage::NewBlock(block.clone()),
                None,
            ),
            Ok(())
        );
        assert!(!local.swarm.state().peer_knows_block(&peer, &block.hash));
        local.poll_block_announcements(&mut cx);
        assert!(local.swarm.state().peer_knows_block(&peer, &block.hash));
        let after = local.get_peer_info_by_id(peer).unwrap();
        assert_eq!(after.best_number, before.best_number);
        assert_eq!(after.best_td, before.best_td);
        assert!(local.swarm.send_block_announcement_once_at(
            peer,
            PeerMessage::NewBlock(block.clone()),
            Instant::now(),
        ));
        let other = B256::repeat_byte(7);
        assert_eq!(
            handle.try_send_block_announcement_once(
                peer,
                PeerMessage::NewBlockHashes(reth_eth_wire::NewBlockHashes(vec![
                    reth_eth_wire::BlockHashNumber { hash: block.hash, number: 42 },
                    reth_eth_wire::BlockHashNumber { hash: other, number: 43 },
                ])),
                None,
            ),
            Ok(())
        );
        local.poll_block_announcements(&mut cx);
        assert!(local.swarm.state().peer_knows_block(&peer, &other));
        assert!(local.swarm.send_block_announcement_once_at(
            peer,
            PeerMessage::NewBlockHashes(reth_eth_wire::NewBlockHashes(vec![
                reth_eth_wire::BlockHashNumber { hash: block.hash, number: 42 },
                reth_eth_wire::BlockHashNumber { hash: other, number: 43 },
            ])),
            Instant::now(),
        ));
        assert_eq!(local.get_peer_info_by_id(peer).unwrap().best_number, before.best_number);
        assert_eq!(
            handle.try_send_block_announcement_once(peer, ingress_hash_message(17), None),
            Err(BlockAnnouncementAdmissionError::TooManyHashes)
        );
        assert_eq!(
            handle.try_send_block_announcement_once(
                peer,
                PeerMessage::PooledTransactions(
                    reth_eth_wire::NewPooledTransactionHashes66(Vec::new()).into()
                ),
                None,
            ),
            Err(BlockAnnouncementAdmissionError::NotBlockAnnouncement)
        );
    }

    #[tokio::test]
    async fn targeted_once_missing_session_keeps_each_peer_retryable() {
        let mut local = NetworkManager::new(ingress_test_config()).await.unwrap();
        let message = NewBlockMessage {
            hash: B256::repeat_byte(42),
            block: Arc::new(NewBlock { block: Block::default(), td: U128::ZERO }),
        };
        let first = PeerId::random();
        let second = PeerId::random();
        for peer in [first, second] {
            let (tx, _rx) = mpsc::channel(1);
            local.swarm.state_mut().on_session_activated(crate::state::SessionActivation {
                peer,
                capabilities: Arc::new(reth_eth_wire::Capabilities::from(Vec::new())),
                version: reth_eth_wire::EthVersion::Eth67,
                status: Arc::default(),
                request_tx: reth_network_api::PeerRequestSender::new(peer, tx),
                timeout: Arc::new(std::sync::atomic::AtomicU64::new(1)),
                range_info: None,
                supports_snap: false,
            });
        }
        local.swarm.state_mut().mark_peer_knows_block(first, message.hash);
        for payload in [
            PeerMessage::NewBlock(message.clone()),
            PeerMessage::NewBlockHashes(reth_eth_wire::NewBlockHashes(vec![
                reth_eth_wire::BlockHashNumber { hash: message.hash, number: 0 },
            ])),
        ] {
            assert!(!local.swarm.send_block_announcement_once_at(second, payload, Instant::now()));
            assert!(!local.swarm.state().peer_knows_block(&second, &message.hash));
        }
        assert!(local.swarm.state().peer_knows_block(&first, &message.hash));
    }
    #[tokio::test]
    async fn queued_disconnect_only_closes_its_target_session() {
        let config = || {
            NetworkConfigBuilder::<EthNetworkPrimitives>::new(
                SecretKey::new(&mut rand::rng()),
                Runtime::test(),
            )
            .disable_discovery()
            .listener_addr("127.0.0.1:0".parse().unwrap())
            .peer_config(PeersConfig {
                incoming_ip_throttle_duration: Duration::ZERO,
                ..PeersConfig::test()
            })
            .build(NoopProvider::default())
        };
        let mut local = NetworkManager::new(config()).await.unwrap();
        let mut remote = NetworkManager::new(config()).await.unwrap();
        let local_peer = *local.peer_id();
        let remote_peer = *remote.peer_id();

        let mut queued_disconnect = None;
        for connected in [true, false, true] {
            if connected {
                remote.swarm.sessions_mut().dial_outbound(local.local_addr(), local_peer);
            } else {
                let requests = local.swarm.state().session_requests(&remote_peer).unwrap();
                local.handle().send_message(NetworkHandleMessage::DisconnectSession(
                    requests.clone(),
                    DisconnectReason::ProtocolBreach,
                ));
                // Pause command handling until the remote has reconnected under the same ID.
                let Poll::Ready(Some(command)) = futures::poll!(local.from_handle_rx.next()) else {
                    panic!("expected a queued disconnect")
                };
                queued_disconnect = Some(command);
                local.swarm.sessions().disconnect(remote_peer, None);
            }

            tokio::time::timeout(
                Duration::from_secs(5),
                poll_fn(|cx| {
                    assert!(Pin::new(&mut local).poll(cx).is_pending());
                    assert!(Pin::new(&mut remote).poll(cx).is_pending());
                    if local.swarm.state().session_requests(&remote_peer).is_some() == connected &&
                        remote.swarm.state().session_requests(&local_peer).is_some() == connected
                    {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                }),
            )
            .await
            .expect("both managers must observe the connection change");
        }

        let mut events = remote.handle().event_listener();
        local.on_handle_message(queued_disconnect.unwrap());
        let requests = local.swarm.state().session_requests(&remote_peer).unwrap();
        // A distinct reason distinguishes this disconnect from the stale one.
        local.handle().send_message(NetworkHandleMessage::DisconnectSession(
            requests.clone(),
            DisconnectReason::DisconnectRequested,
        ));

        let closed = tokio::time::timeout(
            Duration::from_secs(5),
            poll_fn(|cx| {
                assert!(Pin::new(&mut local).poll(cx).is_pending());
                assert!(Pin::new(&mut remote).poll(cx).is_pending());
                while let Some(event) = std::task::ready!(events.poll_next_unpin(cx)) {
                    if let NetworkEvent::Peer(PeerEvent::SessionClosed { peer_id, reason }) = event
                    {
                        return Poll::Ready((peer_id, reason))
                    }
                }
                panic!("network events closed")
            }),
        )
        .await
        .expect("the replacement session must close only for its own disconnect");
        assert_eq!(closed, (local_peer, Some(DisconnectReason::DisconnectRequested)));
    }
}
