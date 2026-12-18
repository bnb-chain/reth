//! `eth_` RPC API for filtering.

use alloy_json_rpc::RpcObject;
use alloy_rpc_types_eth::{Filter, FilterChanges, FilterId, PendingTransactionFilterKind};
use jsonrpsee::{core::RpcResult, proc_macros::rpc};
use reth_rpc_eth_types::LogFilter;
use std::future::Future;

/// Rpc Interface for poll-based ethereum filter API.
#[rpc(server, namespace = "eth")]
pub trait EthFilterApi<T: RpcObject, L: RpcObject> {
    /// Creates a new filter and returns its id.
    ///
    /// Retains the requested topic-position count so subsequent polls only match logs with at
    /// least that many topics, including positions specified as wildcards.
    #[method(name = "newFilter")]
    async fn new_filter(&self, filter: LogFilter) -> RpcResult<FilterId>;

    /// Creates a new block filter and returns its id.
    #[method(name = "newBlockFilter")]
    async fn new_block_filter(&self) -> RpcResult<FilterId>;

    /// Creates a filter for future finalized header hashes and returns its id.
    #[method(name = "newFinalizedHeaderFilter")]
    async fn new_finalized_header_filter(&self) -> RpcResult<FilterId>;

    /// Creates a pending transaction filter and returns its id.
    #[method(name = "newPendingTransactionFilter")]
    async fn new_pending_transaction_filter(
        &self,
        kind: Option<PendingTransactionFilterKind>,
    ) -> RpcResult<FilterId>;

    /// Returns all filter changes since last poll.
    #[method(name = "getFilterChanges")]
    async fn filter_changes(&self, id: FilterId) -> RpcResult<FilterChanges<T, L>>;

    /// Returns all logs matching given filter (in a range 'from' - 'to').
    #[method(name = "getFilterLogs")]
    async fn filter_logs(&self, id: FilterId) -> RpcResult<Vec<L>>;

    /// Uninstalls filter.
    #[method(name = "uninstallFilter")]
    async fn uninstall_filter(&self, id: FilterId) -> RpcResult<bool>;

    /// Returns logs matching given filter object.
    ///
    /// Takes a [`LogFilter`] so the number of topic positions in the request is preserved and the
    /// geth topic-position rule can be enforced during selection (a filter naming N positions only
    /// matches logs carrying >= N topics).
    #[method(name = "getLogs")]
    async fn logs(&self, filter: LogFilter) -> RpcResult<Vec<L>>;
}

/// Limits for logs queries
#[derive(Default, Debug, Clone, Copy)]
pub struct QueryLimits {
    /// Maximum number of blocks that could be scanned per filter
    pub max_blocks_per_filter: Option<u64>,
    /// Maximum number of logs that can be returned in a response
    pub max_logs_per_response: Option<usize>,
    /// Maximum JSON size in bytes of the logs a multi-block query collects, estimated from a lower
    /// bound on each log's encoding.
    ///
    /// Like `max_logs_per_response`, this does not apply to single-block queries.
    pub max_response_size: Option<usize>,
}

impl QueryLimits {
    /// Construct an object with no limits (more explicit than using default constructor)
    pub fn no_limits() -> Self {
        Default::default()
    }
}

/// Rpc Interface for poll-based ethereum filter API, implementing only the `eth_getLogs` method.
/// Used for the engine API, with possibility to specify [`QueryLimits`].
pub trait EngineEthFilter<L: RpcObject>: Send + Sync + 'static {
    /// Returns logs matching given filter object.
    fn logs(
        &self,
        filter: Filter,
        limits: QueryLimits,
    ) -> impl Future<Output = RpcResult<Vec<L>>> + Send;
}
