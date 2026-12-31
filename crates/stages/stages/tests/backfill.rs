//! Backfill recovery across stage commits and maintenance unwinds.

use alloy_primitives::B256;
use reth_chainspec::MAINNET;
use reth_consensus::test_utils::TestConsensus;
use reth_db::{mdbx::DatabaseArguments, DatabaseEnv};
use reth_downloaders::headers::reverse_headers::ReverseHeadersDownloaderBuilder;
use reth_network_p2p::test_utils::TestHeadersClient;
use reth_primitives_traits::SealedHeader;
use reth_provider::{
    providers::{RocksDBBuilder, StaticFileProviderBuilder},
    test_utils::{insert_headers, MockNodeTypesWithDB},
    BlockHashReader, ChainStateBlockReader, ChainStateBlockWriter, HeaderProvider,
    MetadataProvider, ProviderFactory, StageCheckpointReader, StageCheckpointWriter,
};
use reth_prune::{PruneMode, PruneModes};
use reth_stages::{
    stages::{FinishStage, HeaderStage, PruneStage},
    BackfillRequest, BlockNumHash, ControlFlow, ExecOutput, Pipeline, PipelineError,
    PipelineTarget, StageCheckpoint, StageError, StageId, UnwindOutput,
};
use reth_stages_api::test_utils::TestStage;
use reth_static_file::{StaticFileProducer, StaticFileSegment};
use reth_testing_utils::generators::{random_header_range, rng};
use std::{path::Path, sync::Arc};
use tokio::sync::watch;

type Node = MockNodeTypesWithDB<Arc<DatabaseEnv>>;

// Reopen all three stores so no in-memory pipeline or provider state survives.
fn open(path: &Path) -> ProviderFactory<Node> {
    let files = path.join("static_files");
    std::fs::create_dir_all(&files).unwrap();
    ProviderFactory::new(
        Arc::new(reth_db::init_db(path.join("db"), DatabaseArguments::default()).unwrap()),
        MAINNET.clone(),
        StaticFileProviderBuilder::read_write(files)
            .with_blocks_per_file_for_segment(StaticFileSegment::Headers, 10_000)
            .build()
            .unwrap(),
        RocksDBBuilder::new(path.join("rocksdb")).with_default_tables().build().unwrap(),
        reth_tasks::Runtime::test(),
    )
    .unwrap()
}

fn seed(path: &Path, height: u64, finalized: Option<u64>) -> Vec<SealedHeader> {
    let headers = random_header_range(&mut rng(), 0..141, B256::ZERO);
    let db = open(path);
    insert_headers(&db, &headers[..=height as usize]);
    let tx = db.provider_rw().unwrap();
    for id in [StageId::Headers, StageId::Bodies, StageId::Finish] {
        tx.save_stage_checkpoint(id, StageCheckpoint::new(height)).unwrap();
    }
    if let Some(number) = finalized {
        tx.save_finalized_block_number(number).unwrap();
    }
    tx.save_safe_block_number(100).unwrap();
    tx.commit().unwrap();
    headers
}

fn check(path: &Path, floor: B256, headers: u64, finish: u64, pending: bool) {
    let db = open(path);
    let tx = db.provider().unwrap();
    for (id, expected) in [(StageId::Headers, headers), (StageId::Finish, finish)] {
        assert_eq!(tx.get_stage_checkpoint(id).unwrap().unwrap().block_number, expected);
    }
    if !pending {
        assert_eq!(tx.get_stage_checkpoint(StageId::Bodies).unwrap().unwrap().block_number, finish);
    }
    assert_eq!(tx.last_finalized_block_number().unwrap(), Some(100));
    assert_eq!(tx.last_safe_block_number().unwrap(), Some(100));
    assert_eq!(tx.block_hash(100).unwrap(), Some(floor));
    assert_eq!(tx.get_metadata("stages.guarded_run.v1").unwrap().is_some(), pending);
}

async fn pipeline(
    path: &Path,
    download: &[SealedHeader],
    detached: bool,
    bodies: TestStage,
) -> Pipeline<Node> {
    pipeline_with_limit(path, download, detached, bodies, None).await
}

async fn pipeline_with_limit(
    path: &Path,
    download: &[SealedHeader],
    detached: bool,
    bodies: TestStage,
    max_block: Option<u64>,
) -> Pipeline<Node> {
    let db = open(path);
    let consensus = TestConsensus::default();
    consensus.set_fail_header_against_parent(detached);
    let client = TestHeadersClient::default();
    client.extend(download.iter().rev().map(|h| h.clone_header())).await;
    let downloader = ReverseHeadersDownloaderBuilder::default().build(client, Arc::new(consensus));
    let (tx, rx) = watch::channel(B256::ZERO);
    let headers = HeaderStage::new(db.clone(), downloader, rx, Default::default());
    let mut builder = Pipeline::builder();
    if let Some(limit) = max_block {
        builder = builder.with_max_block(limit);
    }
    builder
        .with_tip_sender(tx)
        .add_stage(headers)
        .add_stage(bodies)
        .add_stage(FinishStage::default())
        .build(db.clone(), StaticFileProducer::new(db, PruneModes::default()))
}

// Stop after Headers commits going forward or Finish commits going backward.
fn interrupted_bodies() -> TestStage {
    TestStage::new(StageId::Bodies)
        .add_exec(Err(StageError::HeaderMismatch(140)))
        .add_unwind(Err(StageError::ChannelClosed))
}

fn bodies_at(height: u64) -> TestStage {
    let checkpoint = StageCheckpoint::new(height);
    TestStage::new(StageId::Bodies)
        .add_exec(Ok(ExecOutput::done(checkpoint)))
        .add_unwind(Ok(UnwindOutput { checkpoint }))
}

async fn sync(
    pipeline: Pipeline<Node>,
    target: &SealedHeader,
) -> Result<ControlFlow, PipelineError> {
    pipeline.run_as_fut(Some(PipelineTarget::Sync(target.hash()))).await.1
}

#[tokio::test]
async fn interrupted_execution_resumes_after_maintenance_unwind() {
    for target in [140, 120, 102, 101] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let headers = seed(path, 102, Some(100));
        let floor = headers[100].hash();
        let run = pipeline(path, &headers[103..], false, interrupted_bodies()).await;
        assert!(matches!(
            sync(run, &headers[140]).await,
            Err(PipelineError::GuardRecoveryRequired("authenticated header mismatch"))
        ));
        check(path, floor, 140, 102, true);

        // The CLI calls unwind directly. Startup consistency repair uses PipelineTarget.
        let mut maintenance = pipeline(path, &[], false, bodies_at(target)).await;
        if target == 102 {
            maintenance.run_as_fut(Some(PipelineTarget::Unwind(target))).await.1.unwrap();
        } else {
            maintenance.move_to_static_files().unwrap();
            maintenance.unwind(target, None).unwrap();
            drop(maintenance);
        }
        // A no-op unwind must preserve the interrupted forward run.
        check(path, floor, target, target.min(102), target == 140);
        let run = pipeline(path, &[], false, bodies_at(target)).await;
        assert_eq!(
            sync(run, &headers[target as usize]).await.unwrap(),
            ControlFlow::Continue { block_number: target }
        );
        check(path, floor, target, target, false);
        if target < 140 {
            let run = pipeline(path, &headers[target as usize + 1..], false, bodies_at(140)).await;
            assert_eq!(
                sync(run, &headers[140]).await.unwrap(),
                ControlFlow::Continue { block_number: 140 }
            );
            check(path, floor, 140, 140, false);
        }
    }
}

async fn interrupt_unwind(path: &Path) -> Vec<SealedHeader> {
    let headers = seed(path, 104, Some(100));
    let run = pipeline(path, &headers[105..106], true, interrupted_bodies()).await;
    assert!(matches!(
        sync(run, &headers[105]).await,
        Err(PipelineError::Stage(StageError::Fatal(err)))
            if matches!(err.downcast_ref::<StageError>(), Some(StageError::ChannelClosed))
    ));
    check(path, headers[100].hash(), 104, 101, true);
    headers
}

#[tokio::test]
async fn manual_unwind_supersedes_an_interrupted_unwind() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let headers = interrupt_unwind(path).await;
    let mut maintenance = pipeline(path, &[], false, bodies_at(100)).await;
    maintenance.unwind(100, None).unwrap();
    drop(maintenance);
    check(path, headers[100].hash(), 100, 100, false);
    let run = pipeline(path, &headers[101..], false, bodies_at(140)).await;
    assert_eq!(
        sync(run, &headers[140]).await.unwrap(),
        ControlFlow::Continue { block_number: 140 }
    );
    check(path, headers[100].hash(), 140, 140, false);
}

#[tokio::test]
async fn interrupted_unwind_resumes_then_stops_at_finalized() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let headers = interrupt_unwind(path).await;
    let floor = headers[100].hash();
    let resume = pipeline(path, &[], false, bodies_at(101)).await;
    assert_eq!(
        sync(resume, &headers[104]).await.unwrap(),
        ControlFlow::Unwind { target: 101, bad_block: None }
    );
    check(path, floor, 101, 101, false);
    let next = pipeline(path, &headers[102..103], true, bodies_at(100)).await;
    let (next, result) = next.run_as_fut(Some(PipelineTarget::Sync(headers[102].hash()))).await;
    assert_eq!(result.unwrap(), ControlFlow::Unwind { target: 100, bad_block: None });
    assert_eq!(next.attachment_from(), Some(101));
    let (maintenance, result) = next.run_as_fut(Some(PipelineTarget::Unwind(100))).await;
    result.unwrap();
    assert_eq!(maintenance.attachment_from(), None);
    drop(maintenance);
    check(path, floor, 100, 100, false);
    let retry = pipeline(path, &headers[101..102], true, bodies_at(100)).await;
    assert!(matches!(
        sync(retry, &headers[101]).await,
        Err(PipelineError::GuardRejected("cannot attach at finalized block"))
    ));
    check(path, floor, 100, 100, false);
}

#[tokio::test]
async fn repeated_unwinds_do_not_create_finality_on_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let headers = seed(path, 104, None);

    // Reopen between attempts. A stored Safe alone must not stop the next unwind.
    for (tip, target) in [(105, 101), (102, 98)] {
        let run = pipeline(path, &headers[tip..=tip], true, bodies_at(target)).await;
        assert_eq!(
            sync(run, &headers[tip]).await.unwrap(),
            ControlFlow::Unwind { target, bad_block: None }
        );
        let db = open(path);
        let tx = db.provider().unwrap();
        assert_eq!(tx.last_finalized_block_number().unwrap(), None);
        assert_eq!(tx.last_safe_block_number().unwrap(), Some(target.min(100)));
        for id in [StageId::Headers, StageId::Bodies, StageId::Finish] {
            assert_eq!(tx.get_stage_checkpoint(id).unwrap().unwrap().block_number, target);
        }
    }
}

// Model the checkpoints left by `stage drop bodies` with canonical headers intact.
fn drop_bodies(path: &Path) {
    let db = open(path);
    let tx = db.provider_rw().unwrap();
    for id in [StageId::Bodies, StageId::Finish] {
        tx.save_stage_checkpoint(id, StageCheckpoint::default()).unwrap();
    }
    tx.commit().unwrap();
}

#[tokio::test]
async fn dropped_bodies_resume_below_finalized_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let headers = seed(path, 104, Some(100));
    let floor = headers[100].hash();
    drop_bodies(path);

    // Interrupt after a partial Bodies commit, while Finish is still zero.
    let bodies = TestStage::new(StageId::Bodies)
        .add_exec(Ok(ExecOutput::in_progress(StageCheckpoint::new(52))))
        .add_exec(Err(StageError::ChannelClosed));
    let run = pipeline(path, &[], false, bodies).await;
    assert!(matches!(
        sync(run, &headers[104]).await,
        Err(PipelineError::Stage(StageError::ChannelClosed))
    ));
    check(path, floor, 104, 0, true);
    assert_eq!(open(path).get_stage_checkpoint(StageId::Bodies).unwrap().unwrap().block_number, 52);

    let wrong = pipeline(path, &[], false, bodies_at(104)).await;
    assert!(matches!(
        sync(wrong, &headers[105]).await,
        Err(PipelineError::GuardRecoveryRequired("inconsistent guarded journal"))
    ));
    check(path, floor, 104, 0, true);
    let resume = pipeline(path, &[], false, bodies_at(104)).await;
    assert_eq!(
        sync(resume, &headers[104]).await.unwrap(),
        ControlFlow::Continue { block_number: 104 }
    );
    check(path, floor, 104, 104, false);
}

#[tokio::test]
async fn dropped_stages_only_accept_ordinary_sync_to_the_local_tip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let headers = seed(path, 104, Some(100));
    drop_bodies(path);
    let floor = BlockNumHash::new(100, headers[100].hash());
    let tip = BlockNumHash::new(104, headers[104].hash());
    for request in [
        BackfillRequest::from(headers[105].hash()),
        BackfillRequest {
            target: PipelineTarget::Sync(tip.hash),
            floor: Some(floor),
            samples: vec![tip],
        },
    ] {
        let run = pipeline(path, &[], false, bodies_at(104)).await;
        assert!(matches!(
            run.run_backfill(Some(request)).await.1,
            Err(PipelineError::GuardRejected("stale floor or inconsistent progress"))
        ));
        check(path, floor.hash, 104, 0, false);
    }
}

#[tokio::test]
async fn reached_max_block_checks_the_tip_and_finishes_lagging_stages() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let headers = seed(path, 102, Some(100));
    let floor = headers[100].hash();
    {
        let db = open(path);
        insert_headers(&db, &headers[103..=104]);
        let tx = db.provider_rw().unwrap();
        tx.save_stage_checkpoint(StageId::Headers, StageCheckpoint::new(104)).unwrap();
        tx.commit().unwrap();
    }
    for (limit, tip) in [(104, 105), (103, 104)] {
        let wrong = pipeline_with_limit(path, &[], false, bodies_at(104), Some(limit)).await;
        assert!(matches!(
            sync(wrong, &headers[tip]).await,
            Err(PipelineError::GuardRejected("stale floor or inconsistent progress"))
        ));
        check(path, floor, 104, 102, false);
    }

    // Headers is skipped both times. On the second pass all stages are skipped.
    for bodies in [bodies_at(104), TestStage::new(StageId::Bodies)] {
        let run = pipeline_with_limit(path, &[], false, bodies, Some(104)).await;
        assert_eq!(
            sync(run, &headers[104]).await.unwrap(),
            ControlFlow::Continue { block_number: 104 }
        );
        check(path, floor, 104, 104, false);
    }
}

/// Reproduce a long minimal backfill. Interrupt after real header pruning commits but
/// before Finish can remove the journal, then reopen all stores for ordinary recovery.
#[tokio::test]
async fn minimal_backfill_reopens_after_header_pruning() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let headers = random_header_range(&mut rng(), 0..51_001, B256::ZERO);
    // At 51,000 the tip distance permits deleting the entire 30,000..40,000 file.
    // A cold unwind to 40,950 still needs the chain back to a checkpoint at 39,936.
    let floor = BlockNumHash::new(40_950, headers[40_950].hash());
    let target = BlockNumHash::new(51_000, headers[51_000].hash());
    {
        let db = open(path);
        insert_headers(&db, &headers[..=40_954]);
        let tx = db.provider_rw().unwrap();
        for id in [StageId::Headers, StageId::Bodies, StageId::Finish] {
            tx.save_stage_checkpoint(id, StageCheckpoint::new(40_954)).unwrap();
        }
        tx.save_finalized_block_number(floor.number).unwrap();
        tx.save_safe_block_number(floor.number).unwrap();
        tx.commit().unwrap();
        let client = TestHeadersClient::default();
        client.extend(headers[40_955..].iter().rev().map(|h| h.clone_header())).await;
        let downloader = ReverseHeadersDownloaderBuilder::default()
            .build(client, Arc::new(TestConsensus::default()));
        let (tip, rx) = watch::channel(B256::ZERO);
        let modes =
            PruneModes { header_history: Some(PruneMode::Distance(10_320)), ..Default::default() };
        let run = Pipeline::builder()
            .with_tip_sender(tip)
            .add_stage(HeaderStage::new(db.clone(), downloader, rx, Default::default()))
            .add_stage(bodies_at(target.number))
            .add_stage(PruneStage::new(modes.clone(), 1_000_000))
            .add_stage(TestStage::new(StageId::Finish).add_exec(Err(StageError::ChannelClosed)))
            .build(db.clone(), StaticFileProducer::new(db, modes));
        let request = BackfillRequest {
            floor: Some(floor),
            target: target.hash.into(),
            samples: vec![target],
        };
        assert!(matches!(
            run.run_backfill(Some(request)).await.1,
            Err(PipelineError::Stage(StageError::ChannelClosed))
        ));
    }
    {
        let db = open(path);
        let tx = db.provider().unwrap();
        assert_eq!(
            tx.get_stage_checkpoint(StageId::Prune).unwrap().unwrap().block_number,
            target.number
        );
        assert_eq!(tx.get_stage_checkpoint(StageId::Finish).unwrap().unwrap().block_number, 40_954);
        assert_eq!(tx.block_hash(floor.number).unwrap(), Some(floor.hash));
        assert!(tx.sealed_header(29_999).unwrap().is_none());
        assert_eq!(tx.sealed_header(30_000).unwrap().as_ref(), Some(&headers[30_000]));
        assert_eq!(tx.sealed_header(39_936).unwrap().as_ref(), Some(&headers[39_936]));
        assert!(tx.get_metadata("stages.guarded_run.v1").unwrap().is_some());
    }
    let run = pipeline(path, &[], false, bodies_at(target.number)).await;
    assert_eq!(
        sync(run, &headers[51_000]).await.unwrap(),
        ControlFlow::Continue { block_number: target.number }
    );
    {
        let db = open(path);
        let tx = db.provider().unwrap();
        assert_eq!(tx.last_finalized_block_number().unwrap(), Some(floor.number));
        assert_eq!(tx.block_hash(target.number).unwrap(), Some(target.hash));
        assert!(tx.get_metadata("stages.guarded_run.v1").unwrap().is_none());
    }

    let mut run = pipeline(path, &[], false, bodies_at(floor.number)).await;
    run.unwind(floor.number, None).unwrap();
    drop(run);

    let db = open(path);
    let tx = db.provider().unwrap();
    assert_eq!(
        tx.get_stage_checkpoint(StageId::Finish).unwrap().unwrap().block_number,
        floor.number
    );
    assert_eq!(tx.last_safe_block_number().unwrap(), Some(floor.number));
    assert_eq!(tx.last_finalized_block_number().unwrap(), Some(floor.number));
    assert_eq!(tx.block_hash(floor.number).unwrap(), Some(floor.hash));
    assert_eq!(tx.sealed_headers_range(39_936..=floor.number).unwrap(), headers[39_936..=40_950]);
}
