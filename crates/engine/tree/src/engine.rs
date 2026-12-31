//! An engine API handler for the chain.

use crate::{
    backfill::BackfillAction,
    chain::{ChainHandler, FromOrchestrator, HandlerEvent},
    download::{BlockDownloader, DownloadAction, DownloadOutcome},
};
use alloy_eips::BlockNumHash;
use alloy_primitives::{map::B256Set, B256};
use alloy_rpc_types_engine::ForkchoiceState;
use crossbeam_channel::Sender;
use futures::{Stream, StreamExt};
use reth_engine_primitives::{BeaconEngineMessage, ConsensusEngineEvent, OnForkChoiceUpdated};
use reth_errors::ProviderResult;
use reth_ethereum_primitives::EthPrimitives;
use reth_network_p2p::full_block::SealedBlockWithAccessList;
use reth_payload_primitives::{BuiltPayloadExecutedBlock, PayloadTypes};
use reth_primitives_traits::{Block, NodePrimitives};
pub use reth_stages_api::{BackfillRequest, ControlFlow};
use std::{
    fmt::Display,
    task::{ready, Context, Poll},
    time::Instant,
};
use tokio::sync::{mpsc::UnboundedReceiver, oneshot};

/// Response belongs to one submission and is sent after tree reconciliation.
pub type BackfillResponse = Result<ControlFlow, &'static str>;

/// A [`ChainHandler`] that advances the chain based on incoming requests (CL engine API).
///
/// This is a general purpose request handler with network access.
/// This type listens for incoming messages and processes them via the configured request handler.
///
/// ## Overview
///
/// This type is an orchestrator for incoming messages and responsible for delegating requests
/// received from the CL to the handler.
///
/// It is responsible for handling the following:
/// - Delegating incoming requests to the [`EngineRequestHandler`].
/// - Advancing the [`EngineRequestHandler`] by polling it and emitting events.
/// - Downloading blocks on demand from the network if requested by the [`EngineApiRequestHandler`].
///
/// The core logic is part of the [`EngineRequestHandler`], which is responsible for processing the
/// incoming requests.
#[derive(Debug)]
pub struct EngineHandler<T, S, D> {
    /// Processes requests.
    ///
    /// This type is responsible for processing incoming requests.
    handler: T,
    /// Receiver for incoming requests (from the engine API endpoint) that need to be processed.
    incoming_requests: S,
    /// A downloader to download blocks on demand.
    downloader: D,
}

impl<T, S, D> EngineHandler<T, S, D> {
    /// Creates a new [`EngineHandler`] with the given handler and downloader and incoming stream of
    /// requests.
    pub const fn new(handler: T, downloader: D, incoming_requests: S) -> Self
    where
        T: EngineRequestHandler,
    {
        Self { handler, incoming_requests, downloader }
    }

    /// Returns a mutable reference to the request handler.
    pub const fn handler_mut(&mut self) -> &mut T {
        &mut self.handler
    }
}

impl<T, S, D> ChainHandler for EngineHandler<T, S, D>
where
    T: EngineRequestHandler<Block = D::Block>,
    S: Stream + Send + Sync + Unpin + 'static,
    <S as Stream>::Item: Into<T::Request>,
    D: BlockDownloader,
{
    type Event = T::Event;

    fn on_event(&mut self, event: FromOrchestrator) {
        // delegate event to the handler
        self.handler.on_event(event.into());
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<HandlerEvent<Self::Event>> {
        loop {
            // drain the handler first
            while let Poll::Ready(ev) = self.handler.poll(cx) {
                match ev {
                    RequestHandlerEvent::HandlerEvent(ev) => {
                        return match ev {
                            HandlerEvent::BackfillAction(target) => {
                                // bubble up backfill sync request
                                // Only a new run, not a target update, makes downloads stale.
                                if matches!(target, BackfillAction::Start(_)) {
                                    self.downloader.on_action(DownloadAction::Clear);
                                }
                                Poll::Ready(HandlerEvent::BackfillAction(target))
                            }
                            HandlerEvent::Event(ev) => {
                                // bubble up the event
                                Poll::Ready(HandlerEvent::Event(ev))
                            }
                            HandlerEvent::FatalError => Poll::Ready(HandlerEvent::FatalError),
                        }
                    }
                    RequestHandlerEvent::Download(req) => {
                        // delegate download request to the downloader
                        self.downloader.on_action(DownloadAction::Download(req));
                    }
                }
            }

            // pop the next incoming request
            if let Poll::Ready(Some(req)) = self.incoming_requests.poll_next_unpin(cx) {
                // and delegate the request to the handler
                self.handler.on_event(FromEngine::Request(req.into()));
                // skip downloading in this iteration to allow the handler to process the request
                continue
            }

            // advance the downloader
            if let Poll::Ready(outcome) = self.downloader.poll(cx) {
                if let DownloadOutcome::Blocks(blocks) = outcome {
                    // delegate the downloaded blocks to the handler
                    self.handler.on_event(FromEngine::DownloadedBlocks(blocks));
                }
                continue
            }

            return Poll::Pending
        }
    }
}

/// A type that processes incoming requests (e.g. requests from the consensus layer, engine API,
/// such as newPayload).
///
/// ## Control flow
///
/// Requests and certain updates, such as a change in backfill sync status, are delegated to this
/// type via [`EngineRequestHandler::on_event`]. This type is responsible for processing the
/// incoming requests and advancing the chain and emit events when it is polled.
pub trait EngineRequestHandler: Send + Sync {
    /// Event type this handler can emit
    type Event: Send;
    /// The request type this handler can process.
    type Request;
    /// Type of the block sent in [`FromEngine::DownloadedBlocks`] variant.
    type Block: Block;

    /// Informs the handler about an event from the [`EngineHandler`].
    fn on_event(&mut self, event: FromEngine<Self::Request, Self::Block>);

    /// Advances the handler.
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<RequestHandlerEvent<Self::Event>>;
}

/// An [`EngineRequestHandler`] that processes engine API requests by delegating to an execution
/// task.
///
/// This type is responsible for advancing the chain during live sync (following the tip of the
/// chain).
///
/// It advances the chain based on received engine API requests by delegating them to the tree
/// executor.
///
/// There are two types of requests that can be processed:
///
/// - `on_new_payload`: Executes the payload and inserts it into the tree. These are allowed to be
///   processed concurrently.
/// - `on_forkchoice_updated`: Updates the fork choice based on the new head. These require write
///   access to the database and are skipped if the handler can't acquire exclusive access to the
///   database.
///
/// In case required blocks are missing, the handler will request them from the network, by emitting
/// a download request upstream.
#[derive(Debug)]
pub struct EngineApiRequestHandler<Request, N: NodePrimitives> {
    /// channel to send messages to the tree to execute the payload.
    to_tree: Sender<FromEngine<Request, N::Block>>,
    /// channel to receive messages from the tree.
    from_tree: UnboundedReceiver<EngineApiEvent<N>>,
}

impl<Request, N: NodePrimitives> EngineApiRequestHandler<Request, N> {
    /// Creates a new `EngineApiRequestHandler`.
    pub const fn new(
        to_tree: Sender<FromEngine<Request, N::Block>>,
        from_tree: UnboundedReceiver<EngineApiEvent<N>>,
    ) -> Self {
        Self { to_tree, from_tree }
    }
}

impl<Request, N: NodePrimitives> EngineRequestHandler for EngineApiRequestHandler<Request, N>
where
    Request: Send,
{
    type Event = ConsensusEngineEvent<N>;
    type Request = Request;
    type Block = N::Block;

    fn on_event(&mut self, event: FromEngine<Self::Request, Self::Block>) {
        // Timestamp only the service-to-tree queue, not the upstream API channel.
        let event = match event {
            FromEngine::Request(request) => {
                FromEngine::TimedRequest { request, queued_at: Instant::now() }
            }
            event => event,
        };
        let _ = self.to_tree.send(event);
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<RequestHandlerEvent<Self::Event>> {
        let Some(ev) = ready!(self.from_tree.poll_recv(cx)) else {
            return Poll::Ready(RequestHandlerEvent::HandlerEvent(HandlerEvent::FatalError))
        };

        let ev = match ev {
            EngineApiEvent::BeaconConsensus(ev) => {
                RequestHandlerEvent::HandlerEvent(HandlerEvent::Event(ev))
            }
            EngineApiEvent::BackfillAction(action) => {
                RequestHandlerEvent::HandlerEvent(HandlerEvent::BackfillAction(action))
            }
            EngineApiEvent::Download(action) => RequestHandlerEvent::Download(action),
        };
        Poll::Ready(ev)
    }
}

/// The type for specifying the kind of engine api.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EngineApiKind {
    /// The chain contains Ethereum configuration.
    #[default]
    Ethereum,
    /// The chain contains Optimism configuration.
    OpStack,
}

impl EngineApiKind {
    /// Returns true if this is the ethereum variant
    pub const fn is_ethereum(&self) -> bool {
        matches!(self, Self::Ethereum)
    }

    /// Returns true if this is the opstack variant
    pub const fn is_opstack(&self) -> bool {
        matches!(self, Self::OpStack)
    }
}

/// The request variants that the engine API handler can receive.
#[derive(Debug)]
pub enum EngineApiRequest<T: PayloadTypes, N: NodePrimitives> {
    /// A request received from the consensus engine.
    Beacon(BeaconEngineMessage<T>),
    /// Request to insert an already executed block, e.g. via payload building.
    InsertExecutedBlock(BuiltPayloadExecutedBlock<N>),
    /// Index a locally executed block and apply a prepared forkchoice without an intervening
    /// Engine message. Parlia/CL fork selection remains the caller's responsibility.
    InsertExecutedBlockAndForkchoice {
        /// Block and execution results to retain, even when the prepared choice is stale.
        payload: BuiltPayloadExecutedBlock<N>,
        /// Prepared head/safe/finalized selection; head need not equal the inserted block.
        state: ForkchoiceState,
        /// Canonical head against which the caller made its fork selection.
        expected_head: B256,
        /// In-process trace context for both insertion and forkchoice.
        cause: tracing::Span,
        /// One final result; dropping this receiver does not cancel queued mutations.
        tx: oneshot::Sender<ProviderResult<LocalBlockOutcome>>,
    },
    /// Internal request, unavailable via public Engine RPC.
    Backfill {
        /// Proof checkpoints and the local durable floor.
        request: BackfillRequest,
        /// Consensus-certified target to finalize after successful execution. With
        /// `None`, completion leaves finality to forkchoice.
        finalized: Option<BlockNumHash>,
        /// One response per request, even on admission failure.
        tx: oneshot::Sender<BackfillResponse>,
    },
    /// Asks whether the engine knows the block with this hash, answered after every request
    /// sent before it on the same channel has been handled.
    ///
    /// [`Self::InsertExecutedBlock`] does not report its outcome and skips a block whose height
    /// is already canonical. Sending this right after it tells the sender whether that block was
    /// kept, before it issues a forkchoice update that targets it.
    IsBlockKnown {
        /// Hash of the block to look up.
        hash: B256,
        /// Receives `true` if the block is in the engine tree or on the persisted chain.
        tx: oneshot::Sender<bool>,
    },
}

impl<T: PayloadTypes, N: NodePrimitives> Display for EngineApiRequest<T, N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Beacon(msg) => msg.fmt(f),
            Self::InsertExecutedBlock(payload) => {
                write!(f, "InsertExecutedBlock({:?})", payload.recovered_block.num_hash())
            }
            Self::InsertExecutedBlockAndForkchoice { payload, .. } => {
                write!(
                    f,
                    "InsertExecutedBlockAndForkchoice({:?})",
                    payload.recovered_block.num_hash()
                )
            }
            Self::Backfill { request, .. } => {
                write!(f, "Backfill({})", request.target)
            }
            Self::IsBlockKnown { hash, .. } => write!(f, "IsBlockKnown({hash})"),
        }
    }
}

/// Result of a local combined import. Indexing is not a database transaction or a durability
/// guarantee; a valid indexed block is retained if forkchoice is stale or rejected.
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "The local handoff returns one complete forkchoice snapshot inline, avoiding an allocation per built block."
)]
pub enum LocalBlockOutcome {
    /// The executed insertion was skipped and the exact hash is not known.
    NotRetained,
    /// The prepared selection must be recomputed against this exact current head.
    StaleHead {
        /// Canonical head observed by the Engine after indexing.
        actual_head: BlockNumHash,
    },
    /// The request conflicts with already-established finality at the same height.
    FinalityConflict,
    /// Full FCU processing completed. Only VALID plus the expected actual head establishes
    /// canonical success; SYNCING is deferred and may still drive downloads/backfill.
    Forkchoice {
        /// Existing Engine FCU status/error, with no payload attributes.
        outcome: OnForkChoiceUpdated,
        /// Effective state, possibly retaining newer compatible Engine finality.
        state: ForkchoiceState,
        /// Actual canonical head when the request finished.
        canonical_head: BlockNumHash,
        /// Actual finalized marker, rather than the caller's speculative metric value.
        finalized: Option<BlockNumHash>,
        /// Actual safe marker; legitimate unfinalized reorgs may change this marker.
        safe: Option<BlockNumHash>,
    },
}

impl<T: PayloadTypes, N: NodePrimitives> From<BeaconEngineMessage<T>> for EngineApiRequest<T, N> {
    fn from(msg: BeaconEngineMessage<T>) -> Self {
        Self::Beacon(msg)
    }
}

impl<T: PayloadTypes, N: NodePrimitives> From<EngineApiRequest<T, N>>
    for FromEngine<EngineApiRequest<T, N>, N::Block>
{
    fn from(req: EngineApiRequest<T, N>) -> Self {
        Self::Request(req)
    }
}

/// Events emitted by the engine API handler.
#[derive(Debug)]
pub enum EngineApiEvent<N: NodePrimitives = EthPrimitives> {
    /// Event from the consensus engine.
    // TODO(mattsse): find a more appropriate name for this variant, consider phasing it out.
    BeaconConsensus(ConsensusEngineEvent<N>),
    /// Backfill action is needed.
    BackfillAction(BackfillAction),
    /// Block download is needed.
    Download(DownloadRequest),
}

impl<N: NodePrimitives> EngineApiEvent<N> {
    /// Returns `true` if the event is a backfill action.
    pub const fn is_backfill_action(&self) -> bool {
        matches!(self, Self::BackfillAction(_))
    }
}

impl<N: NodePrimitives> From<ConsensusEngineEvent<N>> for EngineApiEvent<N> {
    fn from(event: ConsensusEngineEvent<N>) -> Self {
        Self::BeaconConsensus(event)
    }
}

/// Events received from the engine.
#[derive(Debug)]
pub enum FromEngine<Req, B: Block> {
    /// Event from the top level orchestrator.
    Event(FromOrchestrator),
    /// Request from the engine.
    Request(Req),
    /// Request timestamped immediately before submission to the tree queue.
    TimedRequest {
        /// Original request, unchanged by instrumentation.
        request: Req,
        /// Monotonic start of service-to-tree queue residence.
        queued_at: Instant,
    },
    /// Downloaded blocks from the network.
    DownloadedBlocks(Vec<SealedBlockWithAccessList<B>>),
}

impl<Req: Display, B: Block> Display for FromEngine<Req, B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Event(ev) => write!(f, "Event({ev:?})"),
            Self::Request(req) | Self::TimedRequest { request: req, .. } => {
                write!(f, "Request({req})")
            }
            Self::DownloadedBlocks(blocks) => {
                write!(f, "DownloadedBlocks({} blocks)", blocks.len())
            }
        }
    }
}

impl<Req, B: Block> From<FromOrchestrator> for FromEngine<Req, B> {
    fn from(event: FromOrchestrator) -> Self {
        Self::Event(event)
    }
}

/// Requests produced by a [`EngineRequestHandler`].
#[derive(Debug)]
pub enum RequestHandlerEvent<T> {
    /// An event emitted by the handler.
    HandlerEvent(HandlerEvent<T>),
    /// Request to download blocks.
    Download(DownloadRequest),
}

/// A request to download blocks from the network.
#[derive(Debug)]
pub enum DownloadRequest {
    /// Download the given set of blocks.
    BlockSet {
        /// The hashes of the blocks to download.
        hashes: B256Set,
        /// Whether to also attempt to download the blocks' access lists.
        access_lists: bool,
    },
    /// Download the given range of blocks.
    BlockRange {
        /// The hash of the highest block of the range.
        hash: B256,
        /// The number of blocks to download.
        count: u64,
        /// Whether to also attempt to download the blocks' access lists.
        access_lists: bool,
    },
}

impl DownloadRequest {
    /// Returns a [`DownloadRequest`] for a single block.
    pub fn single_block(hash: B256) -> Self {
        Self::block_set(B256Set::from_iter([hash]))
    }

    /// Returns a [`DownloadRequest`] for the given set of blocks.
    pub const fn block_set(hashes: B256Set) -> Self {
        Self::BlockSet { hashes, access_lists: false }
    }

    /// Returns a [`DownloadRequest`] for the given range of blocks.
    pub const fn block_range(hash: B256, count: u64) -> Self {
        Self::BlockRange { hash, count, access_lists: false }
    }

    /// Configures whether the download should also attempt to fetch the blocks' access lists.
    ///
    /// Access list downloads are best-effort: blocks are returned without access list data if no
    /// peer can serve them.
    pub const fn with_access_lists(mut self, access_lists: bool) -> Self {
        match &mut self {
            Self::BlockSet { access_lists: al, .. } | Self::BlockRange { access_lists: al, .. } => {
                *al = access_lists
            }
        }
        self
    }
}

#[cfg(test)]
mod handoff_tests {
    use super::*;

    #[test]
    fn handoff_timestamps_preserve_request_order_and_payload() {
        let (to_tree, received) = crossbeam_channel::unbounded();
        let (_events, from_tree) = tokio::sync::mpsc::unbounded_channel();
        let mut handler = EngineApiRequestHandler::<u64, EthPrimitives>::new(to_tree, from_tree);
        let before = Instant::now();
        handler.on_event(FromEngine::Request(11));
        handler.on_event(FromEngine::Request(22));
        let after = Instant::now();
        for expected in [11, 22] {
            let FromEngine::TimedRequest { request, queued_at } = received.try_recv().unwrap()
            else {
                panic!("request must retain its queue timestamp");
            };
            assert_eq!(request, expected);
            assert!(queued_at >= before && queued_at <= after);
        }
        assert!(received.is_empty());
    }
}
