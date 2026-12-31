//! Tests for stopping a node and starting it again on its datadir.

use alloy_consensus::BlockHeader;
use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, U256};
use alloy_provider::Provider;
use futures::TryStreamExt;
use reth_chainspec::EthereumHardfork;
use reth_e2e_test_utils::{
    node::Finality,
    wait::{poll_until, WAIT_TIMEOUT},
    E2ETestSetupExt, NodeHelperType,
};
use reth_engine_tree::engine::{BackfillRequest, BackfillResponse, ControlFlow, EngineApiRequest};
use reth_exex::ExExEvent;
use reth_network::PeersInfo;
use reth_node_ethereum::EthereumNode;
use reth_provider::{
    BlockIdReader, BlockNumReader, ChainStateBlockReader, DatabaseProviderFactory, HeaderProvider,
    StageCheckpointReader,
};
use reth_stages_api::StageId;
use reth_transaction_pool::TransactionPool;
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::mpsc;

/// A restarted node reopens the chain it persisted, reinserts its pending local transactions and
/// builds on its head, with both storage layouts.
#[tokio::test]
async fn restart_keeps_persisted_chain() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    for storage_v2 in [false, true] {
        let (mut node, wallet) = EthereumNode::test_setup_for(EthereumHardfork::Prague)
            .with_restartable_nodes()
            .with_storage_v2(storage_v2)
            .with_tree_config_modifier(|config| {
                config.with_persistence_threshold(0).with_memory_block_buffer_target(0)
            })
            .build_single()
            .await?;

        let recipient = Address::random();
        let mut account = wallet.account(0);
        let raw_tx = account.transfer(recipient, U256::from(100)).await;
        let (tx_hash, _) = node.inject_and_advance(raw_tx).await?;
        let head = node.advance_block().await?.block().hash();
        node.wait_for_persisted_block(2).await?;
        let pending_tx_hash =
            node.rpc.inject_tx(account.transfer(recipient, U256::ONE).await).await?;
        let exit_future =
            node.take_exit_future().ok_or_else(|| eyre::eyre!("the node has no exit future"))?;

        let mut node = node.restart().await?;

        // The consensus engine of the stopped node exited cleanly.
        exit_future.await?;
        assert_eq!(node.inner.provider.best_block_number()?, 2);
        assert_eq!(node.block_hash(2), head);
        assert_eq!(node.inner.provider.safe_block_hash()?, Some(head));
        assert_eq!(node.inner.provider.finalized_block_hash()?, Some(head));
        let receipt = node
            .rpc
            .transaction_receipt(tx_hash)
            .await?
            .ok_or_else(|| eyre::eyre!("receipt of {tx_hash} not found after the restart"))?;
        assert_eq!(receipt.block_number, Some(1));
        assert!(receipt.status());
        assert_eq!(node.rpc_provider().get_balance(recipient).await?, U256::from(100));

        node.wait_for_pool(|pool| pool.contains(&pending_tx_hash)).await?;
        let payload = node.advance_block().await?;
        let block = payload.block();
        assert_eq!(block.number(), 3);
        assert_eq!(block.parent_hash(), head);
        assert!(block.body().transactions().any(|tx| *tx.hash() == pending_tx_hash));
    }

    Ok(())
}

/// Stopping a node persists its canonical blocks that were still in memory, and drops the blocks
/// that are not canonical.
#[tokio::test]
async fn stop_persists_canonical_chain_only() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut node, _) = EthereumNode::test_setup_for(EthereumHardfork::Prague)
        .with_restartable_nodes()
        .build_single()
        .await?;

    node.advance_blocks(3).await?;
    let head = node.block_hash(3);
    // A valid block on top of the head that never becomes canonical.
    let side_block = node.new_payload().await?;
    node.submit_payload(side_block.clone()).await?;
    // The engine keeps recent blocks in memory with the default persistence threshold.
    assert_eq!(node.inner.provider.database_provider_ro()?.best_block_number()?, 0);

    let node = node.restart().await?;

    assert_eq!(node.inner.provider.database_provider_ro()?.best_block_number()?, 3);
    assert_eq!(node.inner.provider.best_block_number()?, 3);
    assert_eq!(node.block_hash(3), head);
    assert!(node.inner.provider.header(side_block.block().hash())?.is_none());

    node.import_payload(side_block).await?;
    assert_eq!(node.inner.provider.best_block_number()?, 4);

    Ok(())
}

/// Nodes are not restartable unless the setup opts in.
#[tokio::test]
async fn stop_requires_restartable_node() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (node, _) = EthereumNode::test_setup_for(EthereumHardfork::Prague).build_single().await?;

    let err = node.stop().await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "the node is not restartable, launch it with \
         `E2ETestSetupBuilder::with_restartable_nodes` to stop it"
    );

    Ok(())
}

/// A provider of the node that is held across `stop` keeps its database open, which `stop`
/// reports instead of closing the database under it.
#[tokio::test]
async fn stop_fails_while_provider_is_held() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (node, _) = EthereumNode::test_setup_for(EthereumHardfork::Prague)
        .with_restartable_nodes()
        .build_single()
        .await?;

    let provider = node.inner.provider.clone();
    // The held provider never releases the database, so a short timeout fails the same way.
    let release_timeout = Duration::from_millis(100);
    let err = node.stop_with_release_timeout(release_timeout).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        format!(
            "the database of the stopped node is still in use {release_timeout:?} after the node \
             shut down: drop all handles that hold a provider of the node, e.g. a clone of \
             `inner.provider`, before stopping it"
        )
    );
    assert_eq!(provider.best_block_number()?, 0);

    Ok(())
}

/// A database transaction that is held across `stop` keeps the database open without a handle of
/// it, which `stop` reports instead of leaving it to the next launch.
#[tokio::test]
async fn stop_fails_while_transaction_is_open() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (node, _) = EthereumNode::test_setup_for(EthereumHardfork::Prague)
        .with_restartable_nodes()
        .build_single()
        .await?;

    let provider = node.inner.provider.database_provider_ro()?;
    let err = node.stop().await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "the database of the stopped node is still open: drop all database transactions of the \
         node, e.g. providers of `database_provider_ro`, before stopping it"
    );
    assert_eq!(provider.best_block_number()?, 0);

    Ok(())
}

/// A restarted node reconnects to its peer and syncs the blocks it missed while it was stopped.
#[tokio::test]
async fn restarted_node_syncs_from_peer() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, _) = EthereumNode::test_setup_for(EthereumHardfork::Prague)
        .with_num_nodes(2)
        .with_restartable_nodes()
        .build()
        .await?;
    let node = nodes.pop().expect("two nodes");
    let mut peer = nodes.pop().expect("two nodes");

    let payload = peer.advance_block().await?;
    node.import_payload(payload).await?;
    let stopped = node.stop().await?;

    peer.advance_blocks(3).await?;
    let head = peer.block_hash(4);
    let network = &peer.inner.network;
    poll_until("the peer to notice the disconnect of the stopped node", || async {
        Ok((network.num_connected_peers() == 0).then_some(()))
    })
    .await?;

    let mut node = stopped.start().await?;
    assert_eq!(node.inner.provider.best_block_number()?, 1);
    node.connect(&mut peer).await;
    node.sync_to(head).await?;
    assert_eq!(node.block_hash(4), head);

    Ok(())
}

/// A restarted node is launched with the node factory and node builder modifiers of the setup
/// again, here an `ExEx` that sees the blocks of the restarted node.
#[tokio::test]
async fn restart_applies_node_factory_and_builder_modifiers() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let launches = Arc::new(AtomicUsize::new(0));
    let (committed_tx, mut committed_rx) = mpsc::unbounded_channel();
    let (node, _) = EthereumNode::test_setup_for(EthereumHardfork::Prague)
        .with_restartable_nodes()
        .with_node({
            let launches = launches.clone();
            move |_| {
                launches.fetch_add(1, Ordering::Relaxed);
                EthereumNode::default()
            }
        })
        .with_node_builder_modifier(move |builder| {
            let committed_tx = committed_tx.clone();
            builder.install_exex("committed-chains", |mut ctx| async move {
                Ok(async move {
                    while let Some(notification) = ctx.notifications.try_next().await? {
                        if let Some(chain) = notification.committed_chain() {
                            ctx.events.send(ExExEvent::FinishedHeight(chain.tip().num_hash()))?;
                            let _ = committed_tx.send(chain);
                        }
                    }
                    Ok(())
                })
            })
        })
        .build_single()
        .await?;

    let mut node = node.restart().await?;
    assert_eq!(launches.load(Ordering::Relaxed), 2);

    let hash = node.advance_block().await?.block().hash();
    tokio::time::timeout(WAIT_TIMEOUT, async {
        while let Some(chain) = committed_rx.recv().await {
            if chain.tip().hash() == hash {
                return Ok(())
            }
        }
        Err(eyre::eyre!("ExEx stopped before receiving block {hash}"))
    })
    .await??;

    Ok(())
}

/// Closing the optional import channel leaves the Engine API and graceful shutdown usable.
#[tokio::test]
async fn closed_external_engine_channel_keeps_node_running() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut node, _) = EthereumNode::test_setup_for(EthereumHardfork::Prague)
        .with_restartable_nodes()
        .build_single()
        .await?;
    assert!(node.inner.engine_api_tx.take().is_some());

    let payload = node.advance_block().await?;
    assert_eq!(node.inner.provider.best_block_number()?, 1);
    assert_eq!(node.block_hash(1), payload.block().hash());
    node.stop().await?;

    Ok(())
}

async fn submit_backfill(
    node: &NodeHelperType<EthereumNode>,
    request: BackfillRequest,
) -> eyre::Result<BackfillResponse> {
    submit_with_finality(node, request, None).await
}

async fn submit_with_finality(
    node: &NodeHelperType<EthereumNode>,
    request: BackfillRequest,
    finalized: Option<BlockNumHash>,
) -> eyre::Result<BackfillResponse> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    node.inner
        .engine_api_tx
        .as_ref()
        .unwrap()
        .send(EngineApiRequest::Backfill { request, finalized, tx })
        .map_err(|_| eyre::eyre!("engine stopped"))?;
    Ok(tokio::time::timeout(WAIT_TIMEOUT, rx).await??)
}

/// Diverge four blocks above a shared finalized block, restart between both unwinds,
/// then execute the peer branch and reopen it. The peer's head is beyond the authorized tip.
#[tokio::test]
async fn checkpoint_backfill_restarts_between_unwinds() -> eyre::Result<()> {
    check_restarts_between_unwinds(false).await
}

/// The peer and local chain share block two, but only block one is marked finalized on disk.
#[tokio::test]
async fn backfill_restarts_between_unwinds_with_a_new_finalized_marker() -> eyre::Result<()> {
    check_restarts_between_unwinds(true).await
}

async fn check_restarts_between_unwinds(advance_finalized: bool) -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let (mut nodes, wallet) = EthereumNode::test_setup_for(EthereumHardfork::Prague)
        .with_num_nodes(2)
        .with_connect_nodes(false)
        .with_restartable_nodes()
        .with_tree_config_modifier(|config| {
            config.with_persistence_threshold(0).with_memory_block_buffer_target(0)
        })
        .build()
        .await?;
    let mut node = nodes.pop().unwrap();
    let mut peer = nodes.pop().unwrap();
    let common = peer.advance_block().await?;
    let mut timestamp = common.block().timestamp();
    node.import_payload(common).await?;
    node.set_finality(Finality::Keep);
    if advance_finalized {
        let second = peer.advance_block().await?;
        timestamp = second.block().timestamp();
        node.import_payload(second).await?;
    }
    let shared = if advance_finalized { 2 } else { 1 };
    let floor = BlockNumHash::new(shared, node.block_hash(shared));
    node.set_next_payload_timestamp(timestamp + 2)?;
    let tx = wallet.account(0).transfer(Address::random(), U256::from(123)).await;
    node.inject_and_advance(tx).await?;
    node.advance_blocks(3).await?;
    peer.advance_blocks(11 - shared).await?;
    assert_ne!(node.block_hash(shared + 1), peer.block_hash(shared + 1));
    node.wait_for_persisted_block(shared + 4).await?;
    peer.wait_for_persisted_block(11).await?;
    let target = BlockNumHash::new(10, peer.block_hash(10));
    let request =
        BackfillRequest { floor: Some(floor), target: target.hash.into(), samples: vec![target] };
    for (before, after) in [(shared + 4, shared + 1), (shared + 1, shared), (shared, 10)] {
        node = node.restart().await?;
        if advance_finalized && before == shared + 4 {
            // Same head, no block or trie work remains. The very first valid request
            // must flush the marker and start unwinding without a stale retry.
            assert!(node.update_forkchoice(floor.hash, node.block_hash(before)).await?.is_valid());
            assert_eq!(
                node.inner.provider.database_provider_ro()?.last_finalized_block_number()?,
                Some(1)
            );
        }
        assert_eq!(node.inner.provider.best_block_number()?, before);
        assert_eq!(node.inner.provider.finalized_block_num_hash()?, Some(floor));
        assert_eq!(node.inner.provider.safe_block_num_hash()?, Some(floor));
        poll_until("disconnect after restart", || async {
            Ok((peer.inner.network.num_connected_peers() == 0).then_some(()))
        })
        .await?;
        node.connect(&mut peer).await;
        if !advance_finalized && before == shared + 4 {
            let mut stale = request.clone();
            stale.floor = Some(BlockNumHash::new(1, peer.block_hash(2)));
            assert_eq!(submit_backfill(&node, stale).await?, Err("stale floor"));
            let mut unauthorized = request.clone();
            unauthorized.target = peer.block_hash(11).into();
            assert_eq!(submit_backfill(&node, unauthorized).await?, Err("invalid target"));
            assert_eq!(node.inner.provider.best_block_number()?, before);
        }
        if before == shared {
            let mut mismatch = request.clone();
            mismatch.samples.insert(0, BlockNumHash::new(4, peer.block_hash(5)));
            assert_eq!(
                submit_backfill(&node, mismatch).await?,
                Err("authenticated header mismatch")
            );
            let db = node.inner.provider.database_provider_ro()?;
            assert_eq!(db.get_stage_checkpoint(StageId::Headers)?.unwrap().block_number, before);
        }
        if before == shared && advance_finalized {
            assert_eq!(
                submit_with_finality(&node, request.clone(), Some(floor)).await?,
                Err("invalid target")
            );
        }
        let flow =
            submit_with_finality(&node, request.clone(), advance_finalized.then_some(target))
                .await?;
        let expected = if after == 10 {
            ControlFlow::Continue { block_number: after }
        } else {
            ControlFlow::Unwind { target: after, bad_block: None }
        };
        assert_eq!(flow, Ok(expected));
        let expected_floor = if advance_finalized && after == 10 { target } else { floor };
        let db = node.inner.provider.database_provider_ro()?;
        assert_eq!(db.last_finalized_block_number()?, Some(expected_floor.number));
        for id in [StageId::Headers, StageId::Execution, StageId::Finish] {
            assert_eq!(db.get_stage_checkpoint(id)?.unwrap().block_number, after);
        }
        assert_eq!(node.inner.provider.best_block_number()?, after);
        assert_eq!(node.block_hash(shared), floor.hash);
        assert_eq!(node.inner.provider.finalized_block_num_hash()?, Some(expected_floor));
        assert_eq!(node.inner.provider.safe_block_num_hash()?, Some(expected_floor));
    }
    let expected_floor = if advance_finalized { target } else { floor };
    let node = node.restart().await?;
    assert_eq!(node.inner.provider.best_block_number()?, 10);
    assert_eq!(node.block_hash(10), target.hash);
    assert_eq!(node.inner.provider.finalized_block_num_hash()?, Some(expected_floor));
    assert_eq!(node.inner.provider.safe_block_num_hash()?, Some(expected_floor));
    Ok(())
}

/// A masked trie must catch up without importing another local block or losing the original target.
#[tokio::test]
async fn backfill_drains_partial_trie_before_verified_target() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let (mut nodes, _) = EthereumNode::test_setup_for(EthereumHardfork::Prague)
        .with_num_nodes(2)
        .with_connect_nodes(false)
        .with_restartable_nodes()
        .build()
        .await?;
    let mut node = nodes.pop().unwrap();
    let mut peer = nodes.pop().unwrap();
    node.import_payload(peer.advance_block().await?).await?;
    node.set_finality(Finality::Keep);
    let floor = BlockNumHash::new(1, node.block_hash(1));
    for _ in 0..50 {
        node.import_payload(peer.advance_block().await?).await?;
    }
    node.wait_for_persisted_block(46).await?;
    let finish =
        node.inner.provider.database_provider_ro()?.get_stage_checkpoint(StageId::Finish)?.unwrap();
    assert_eq!(finish.block_number, 46);
    assert_eq!(finish.finish_stage_checkpoint().unwrap().partial_state_trie(), Some(16));
    peer.advance_blocks(4).await?;
    peer = peer.restart().await?;
    node.connect(&mut peer).await;
    let target = BlockNumHash::new(54, peer.block_hash(54));
    let request =
        BackfillRequest { floor: Some(floor), target: target.hash.into(), samples: vec![target] };
    assert_eq!(
        submit_backfill(&node, request).await?,
        Ok(ControlFlow::Continue { block_number: 54 })
    );
    let node = node.restart().await?;
    assert_eq!(node.inner.provider.best_block_number()?, 54);
    assert_eq!(node.block_hash(54), target.hash);
    assert_eq!(node.inner.provider.finalized_block_num_hash()?, Some(floor));
    assert_eq!(node.inner.provider.safe_block_num_hash()?, Some(floor));
    Ok(())
}

/// A proof based on an older, durable F must be reauthorized after persistence drains.
#[tokio::test]
async fn backfill_rechecks_finality_after_persistence() -> eyre::Result<()> {
    let (mut nodes, _) = EthereumNode::test_setup_for(EthereumHardfork::Prague)
        .with_num_nodes(2)
        .with_connect_nodes(false)
        .with_restartable_nodes()
        .build()
        .await?;
    let mut node = nodes.pop().unwrap();
    let mut peer = nodes.pop().unwrap();
    node.import_payload(peer.advance_block().await?).await?;
    node = node.restart().await?;
    node.import_payload(peer.advance_block().await?).await?;
    let floor = BlockNumHash::new(2, node.block_hash(2));
    assert_eq!(node.inner.provider.finalized_block_num_hash()?, Some(floor));
    assert_eq!(node.inner.provider.database_provider_ro()?.last_finalized_block_number()?, Some(1));
    peer.advance_blocks(3).await?;
    peer = peer.restart().await?;
    node.connect(&mut peer).await;
    let target = BlockNumHash::new(4, peer.block_hash(4));
    let mut request = BackfillRequest {
        floor: Some(BlockNumHash::new(1, node.block_hash(1))),
        target: target.hash.into(),
        samples: vec![target],
    };
    assert_eq!(submit_backfill(&node, request.clone()).await?, Err("stale floor"));
    assert_eq!(node.inner.provider.database_provider_ro()?.last_finalized_block_number()?, Some(2));
    assert_eq!(node.inner.provider.best_block_number()?, 2);
    request.floor = Some(floor);
    assert_eq!(
        submit_backfill(&node, request).await?,
        Ok(ControlFlow::Continue { block_number: 4 })
    );
    let node = node.restart().await?;
    assert_eq!(node.block_hash(4), target.hash);
    assert_eq!(node.inner.provider.finalized_block_num_hash()?, Some(floor));
    assert_eq!(node.inner.provider.safe_block_num_hash()?, Some(floor));
    Ok(())
}

/// An in-memory Safe on a discarded fork must not survive a forward-only backfill.
#[tokio::test]
async fn backfill_reconciles_safe_without_disk_unwind() -> eyre::Result<()> {
    let (mut nodes, wallet) = EthereumNode::test_setup_for(EthereumHardfork::Prague)
        .with_num_nodes(2)
        .with_connect_nodes(false)
        .with_restartable_nodes()
        .build()
        .await?;
    let mut node = nodes.pop().unwrap();
    let mut peer = nodes.pop().unwrap();
    node.import_payload(peer.advance_block().await?).await?;
    node = node.restart().await?;
    node.set_finality(Finality::Keep);
    let floor = BlockNumHash::new(1, node.block_hash(1));
    node.inject_and_advance(wallet.account(0).transfer(Address::random(), U256::from(123)).await)
        .await?;
    node.advance_block().await?;
    let mut state = node.current_forkchoice_state()?;
    state.safe_block_hash = node.block_hash(2);
    assert!(node
        .inner
        .add_ons_handle
        .beacon_engine_handle
        .fork_choice_updated(state, None)
        .await?
        .is_valid());
    assert_eq!(node.inner.provider.safe_block_num_hash()?.unwrap().hash, state.safe_block_hash);
    assert_eq!(node.inner.provider.database_provider_ro()?.last_block_number()?, 1);
    peer.advance_blocks(5).await?;
    let seventh = peer.advance_block().await?;
    peer = peer.restart().await?;
    assert_ne!(peer.block_hash(2), state.safe_block_hash);
    node.connect(&mut peer).await;
    let target = BlockNumHash::new(6, peer.block_hash(6));
    let request =
        BackfillRequest { floor: Some(floor), target: target.hash.into(), samples: vec![target] };
    assert_eq!(
        submit_backfill(&node, request).await?,
        Ok(ControlFlow::Continue { block_number: 6 })
    );
    assert_eq!(node.block_hash(6), target.hash);
    assert_eq!(node.inner.provider.finalized_block_num_hash()?, Some(floor));
    assert_eq!(node.inner.provider.safe_block_num_hash()?, Some(floor));
    // A subsequent block save must not write the old queued Safe number onto the new fork.
    node.import_payload(seventh).await?;
    let node = node.restart().await?;
    assert_eq!(node.inner.provider.safe_block_num_hash()?, Some(floor));
    Ok(())
}

/// An FCU can advance only finality after all block and trie writes have drained.
#[tokio::test]
async fn backfill_flushes_finalized_before_rejecting_a_stale_request() -> eyre::Result<()> {
    let (mut node, _) = EthereumNode::test_setup_for(EthereumHardfork::Prague)
        .with_restartable_nodes()
        .build_single()
        .await?;
    node.advance_block().await?;
    node.set_finality(Finality::Keep);
    node.advance_blocks(2).await?;
    let node = node.restart().await?;
    let persisted = BlockNumHash::new(1, node.block_hash(1));
    let accepted = BlockNumHash::new(2, node.block_hash(2));
    assert!(node.update_forkchoice(accepted.hash, node.block_hash(3)).await?.is_valid());
    let target = BlockNumHash::new(10, alloy_primitives::B256::repeat_byte(42));
    let request = BackfillRequest {
        floor: Some(persisted),
        target: target.hash.into(),
        samples: vec![target],
    };
    assert_eq!(node.inner.provider.database_provider_ro()?.last_finalized_block_number()?, Some(1));
    for _ in 0..2 {
        assert_eq!(submit_backfill(&node, request.clone()).await?, Err("stale floor"));
        assert_eq!(node.inner.provider.finalized_block_num_hash()?, Some(accepted));
        assert_eq!(node.inner.provider.safe_block_num_hash()?, Some(accepted));
        assert_eq!(
            node.inner.provider.database_provider_ro()?.last_finalized_block_number()?,
            Some(2)
        );
    }
    let node = node.restart().await?;
    assert_eq!(node.inner.provider.best_block_number()?, 3);
    assert_eq!(node.inner.provider.finalized_block_num_hash()?, Some(accepted));
    assert_eq!(node.inner.provider.safe_block_num_hash()?, Some(accepted));
    Ok(())
}

/// If discovery loses its only peer after submission, the same request can finish on reconnect.
#[tokio::test]
async fn backfill_recovers_when_a_peer_becomes_available() -> eyre::Result<()> {
    let (mut nodes, _) = EthereumNode::test_setup_for(EthereumHardfork::Prague)
        .with_num_nodes(2)
        .with_connect_nodes(false)
        .with_restartable_nodes()
        .build()
        .await?;
    let mut node = nodes.pop().unwrap();
    let mut peer = nodes.pop().unwrap();
    node.import_payload(peer.advance_block().await?).await?;
    node = node.restart().await?;
    let floor = BlockNumHash::new(1, node.block_hash(1));
    peer.advance_blocks(6).await?;
    peer = peer.restart().await?;
    let target = BlockNumHash::new(6, peer.block_hash(6));
    let request =
        BackfillRequest { floor: Some(floor), target: target.hash.into(), samples: vec![target] };
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    node.inner
        .engine_api_tx
        .as_ref()
        .unwrap()
        .send(EngineApiRequest::Backfill { request: request.clone(), finalized: None, tx })
        .map_err(|_| eyre::eyre!("engine stopped"))?;
    assert_eq!(submit_backfill(&node, request).await?, Err("engine busy"));
    assert_eq!(rx.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Empty));
    assert_eq!(node.inner.network.num_connected_peers(), 0);
    tokio::time::timeout(WAIT_TIMEOUT, node.connect(&mut peer)).await?;
    assert_eq!(
        tokio::time::timeout(WAIT_TIMEOUT, rx).await??,
        Ok(ControlFlow::Continue { block_number: target.number })
    );
    assert_eq!(node.block_hash(target.number), target.hash);
    assert_eq!(node.inner.provider.finalized_block_num_hash()?, Some(floor));
    assert_eq!(node.inner.provider.safe_block_num_hash()?, Some(floor));
    Ok(())
}
