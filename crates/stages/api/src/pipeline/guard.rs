//! Automatic backfill protects executed local finality, independently of the target source.
//! Explicit maintenance unwinds do not enter this path.

use super::*;
use crate::BlockNumHash;
use reth_provider::{MetadataProvider, MetadataWriter};

/// One pipeline target, optionally constrained by a consensus adapter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackfillRequest {
    /// Target for this pass. Never use a remote target as the local floor.
    pub target: PipelineTarget,
    /// Expected local finality at admission. Startup may only have the database marker.
    pub floor: Option<BlockNumHash>,
    /// Ordered authenticated headers, ending at the target. Empty for ordinary sync.
    pub samples: Vec<BlockNumHash>,
}

impl From<PipelineTarget> for BackfillRequest {
    fn from(target: PipelineTarget) -> Self {
        Self { target, floor: None, samples: Vec::new() }
    }
}

impl From<B256> for BackfillRequest {
    fn from(hash: B256) -> Self {
        PipelineTarget::Sync(hash).into()
    }
}

impl BackfillRequest {
    /// Returns the last certified checkpoint only when bound to the requested tip.
    pub fn verified_target(&self) -> Option<BlockNumHash> {
        self.samples.last().copied().filter(|p| self.target.sync_target() == Some(p.hash))
    }
}

const JOURNAL: &str = "stages.guarded_run.v1";
const CORRUPT: PipelineError = PipelineError::GuardRecoveryRequired("inconsistent guarded journal");

pub(super) fn clear_journal(db: &impl MetadataWriter) -> Result<(), PipelineError> {
    db.delete_metadata(JOURNAL)?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direction {
    Execute,
    Unwind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Run {
    pub(super) floor: BlockNumHash,
    end: BlockNumHash,
    direction: Direction,
    committed: bool,
}

fn checkpoint(db: &impl StageCheckpointReader, id: StageId) -> Result<u64, PipelineError> {
    Ok(db.get_stage_checkpoint(id)?.unwrap_or_default().block_number)
}

impl Run {
    // Both endpoints are local at commit time. A direction byte disambiguates
    // two crash states with the same Headers and Finish checkpoints.
    pub(super) fn attachment(self, local: u64, raw: u64) -> Result<u64, PipelineError> {
        let height = raw.max(self.floor.number);
        if height >= local {
            return Err(PipelineError::GuardRejected("cannot attach at finalized block"));
        }
        Ok(height)
    }

    fn record(self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(81);
        bytes.push(u8::from(self.direction == Direction::Unwind));
        for point in [self.floor, self.end] {
            bytes.extend_from_slice(&point.number.to_be_bytes());
            bytes.extend_from_slice(point.hash.as_slice());
        }
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self, PipelineError> {
        let [tag, points @ ..] = bytes else { return Err(CORRUPT) };
        if points.len() != 80 || *tag > 1 {
            return Err(CORRUPT);
        }
        let read = |raw: &[u8]| {
            let (n, hash) = raw.split_at(8);
            BlockNumHash::new(
                u64::from_be_bytes(n.try_into().expect("eight bytes")),
                B256::from_slice(hash),
            )
        };
        let floor = read(&points[..40]);
        let end = read(&points[40..]);
        if floor.number == 0 ||
            floor.hash.is_zero() ||
            end.hash.is_zero() ||
            end.number < floor.number
        {
            return Err(CORRUPT);
        }
        Ok(Self {
            floor,
            end,
            direction: if *tag == 0 { Direction::Execute } else { Direction::Unwind },
            committed: true,
        })
    }

    pub(super) fn check(
        self,
        db: &(impl ChainStateBlockReader + BlockHashReader),
    ) -> Result<(), PipelineError> {
        if db.last_finalized_block_number()? != Some(self.floor.number) ||
            db.block_hash(self.floor.number)? != Some(self.floor.hash)
        {
            return Err(PipelineError::GuardRejected("stale floor or inconsistent progress"));
        }
        Ok(())
    }

    pub(super) fn write(
        &mut self,
        db: &(impl MetadataWriter + StageCheckpointReader),
        stage: StageId,
        height: u64,
    ) -> Result<(), PipelineError> {
        match (self.direction, stage) {
            (Direction::Execute, StageId::Headers) => {
                // FCU supplies only a hash. HeaderStage resolves its height before this commit.
                if self.end.number != 0 && height != self.end.number {
                    return Err(CORRUPT);
                }
                self.end.number = height;
                if height > checkpoint(db, StageId::Finish)? {
                    db.write_metadata(JOURNAL, self.record())?;
                }
            }
            (Direction::Execute, StageId::Finish) | (Direction::Unwind, StageId::Headers) => {
                if height != self.end.number {
                    return Err(CORRUPT);
                }
                clear_journal(db)?;
            }
            (Direction::Unwind, _) => db.write_metadata(JOURNAL, self.record())?,
            _ => {}
        }
        self.committed = true;
        Ok(())
    }
}

impl<N: ProviderNodeTypes> Pipeline<N> {
    /// Bind the durable floor for every automatic sync, even without proof samples.
    pub(super) fn prepare_sync(
        &mut self,
        req: &BackfillRequest,
        tip: B256,
    ) -> Result<Option<DirectionToResume>, PipelineError> {
        let db = self.provider_factory.provider()?;
        self.progress = PipelineProgress::default();
        if let Some(bytes) = db.get_metadata(JOURNAL)? {
            if !req.samples.is_empty() {
                return Err(PipelineError::GuardRejected("recovery pending"));
            }
            let run = Run::decode(&bytes)?;
            if req.floor.is_some_and(|floor| floor != run.floor) {
                return Err(CORRUPT);
            }
            return self.resume(tip, run);
        }
        let Some(number) = db.last_finalized_block_number()?.filter(|n| *n > 0) else {
            return if req.samples.is_empty() && req.floor.is_none_or(|f| f.number == 0) {
                Ok(None)
            } else {
                Err(PipelineError::GuardRejected("stale floor or inconsistent progress"))
            };
        };
        let floor = BlockNumHash::new(number, db.block_hash(number)?.ok_or(CORRUPT)?);
        let headers = checkpoint(&db, StageId::Headers)?;
        let finish = checkpoint(&db, StageId::Finish)?;
        if floor.hash.is_zero() ||
            req.floor.is_some_and(|expected| expected != floor) ||
            headers < number ||
            headers < finish
        {
            return Err(PipelineError::GuardRejected("stale floor or inconsistent progress"));
        }
        // Stage drop resets Finish but can leave canonical headers intact. At max_block
        // HeaderStage is skipped, so it cannot resolve the requested hash to a height.
        let end = if finish < number || self.max_block.is_some_and(|limit| headers >= limit) {
            if !req.samples.is_empty() ||
                self.max_block.is_some_and(|limit| limit != headers) ||
                db.block_hash(headers)? != Some(tip)
            {
                return Err(PipelineError::GuardRejected("stale floor or inconsistent progress"));
            }
            BlockNumHash::new(headers, tip)
        } else if req.samples.is_empty() {
            BlockNumHash::new(0, tip)
        } else {
            let target =
                req.verified_target().ok_or(PipelineError::GuardRejected("invalid target"))?;
            if req.floor.is_none() ||
                self.max_block.is_some() ||
                target.number <= finish ||
                target.number < headers
            {
                return Err(PipelineError::GuardRejected("invalid target"));
            }
            let mut last = number;

            for sample in &req.samples {
                if sample.number <= last || sample.hash.is_zero() {
                    return Err(PipelineError::GuardRejected("invalid sample order"));
                }
                if sample.number <= headers && db.block_hash(sample.number)? != Some(sample.hash) {
                    return Err(PipelineError::GuardRejected("local sample conflict"));
                }
                last = sample.number;
            }
            let first = req.samples.partition_point(|s| s.number <= headers);
            let stage = self
                .stages
                .iter_mut()
                .find(|s| s.id() == StageId::Headers)
                .ok_or(PipelineError::MissingStage(StageId::Headers))?;
            if !stage.bind_headers(&req.samples[first..]) {
                return Err(PipelineError::GuardRejected("unsupported header stage"));
            }
            target
        };
        self.guard = Some(Run { floor, end, direction: Direction::Execute, committed: false });
        Ok(None)
    }

    fn resume(&mut self, tip: B256, run: Run) -> Result<Option<DirectionToResume>, PipelineError> {
        let db = self.provider_factory.provider()?;
        let headers = checkpoint(&db, StageId::Headers)?;
        let finish = checkpoint(&db, StageId::Finish)?;
        if run.check(&db).is_err() ||
            (run.direction == Direction::Unwind && finish < run.floor.number) ||
            headers <= finish ||
            db.block_hash(headers)? != Some(tip) ||
            db.block_hash(run.end.number)? != Some(run.end.hash)
        {
            return Err(CORRUPT);
        }
        let action = match run.direction {
            Direction::Execute if run.end.number == headers => DirectionToResume::Forward,
            Direction::Unwind if run.end.number <= finish => {
                DirectionToResume::Back(run.end.number)
            }
            _ => return Err(CORRUPT),
        };
        self.guard = Some(run);
        Ok(Some(action))
    }

    pub(super) fn begin_unwind(&mut self, height: u64) -> Result<(), PipelineError> {
        if let Some(run) = &mut self.guard {
            let db = self.provider_factory.provider()?;
            run.check(&db)?;
            if height < run.floor.number || height > checkpoint(&db, StageId::Finish)? {
                return Err(PipelineError::GuardRejected("required unwind crosses finalized block"));
            }
            let hash = db.block_hash(height)?.ok_or(CORRUPT)?;
            run.direction = Direction::Unwind;
            run.end = BlockNumHash::new(height, hash);
        }
        Ok(())
    }

    pub(super) fn release(
        mut self,
        result: Result<ControlFlow, PipelineError>,
    ) -> PipelineWithResult<N> {
        let Some(run) = self.guard.take() else { return (self, result) };
        if let Some(stage) = self.stages.iter_mut().find(|s| s.id() == StageId::Headers) {
            stage.bind_headers(&[]);
        }
        let result = result
            .and_then(|ctrl| {
                let db = self.provider_factory.provider()?;
                run.check(&db)?;
                let expected = match ctrl {
                    ControlFlow::Continue { block_number }
                        if run.direction == Direction::Execute =>
                    {
                        block_number
                    }
                    ControlFlow::Unwind { target, .. } if run.direction == Direction::Unwind => {
                        if self.progress.attachment_from.is_some_and(|from| target >= from) {
                            return Err(CORRUPT);
                        }
                        target
                    }
                    _ => return Err(CORRUPT),
                };
                if expected != run.end.number ||
                    db.block_hash(expected)? != Some(run.end.hash) ||
                    db.get_metadata(JOURNAL)?.is_some()
                {
                    return Err(CORRUPT);
                }
                for id in
                    [StageId::Headers, StageId::Finish, StageId::Execution, StageId::MerkleExecute]
                {
                    if (matches!(id, StageId::Headers | StageId::Finish) ||
                        self.stages.iter().any(|s| s.id() == id)) &&
                        checkpoint(&db, id)? != expected
                    {
                        return Err(CORRUPT);
                    }
                }
                Ok(ctrl)
            })
            .map_err(|e| match e {
                PipelineError::GuardRejected(reason) if run.committed => {
                    PipelineError::GuardRecoveryRequired(reason)
                }
                other => other,
            });
        (self, result)
    }
}

pub(super) enum DirectionToResume {
    Forward,
    Back(u64),
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_attachment_search_stops_at_the_floor() {
        let run = Run {
            floor: BlockNumHash::new(100, B256::repeat_byte(1)),
            end: BlockNumHash::new(140, B256::repeat_byte(2)),
            direction: Direction::Execute,
            committed: false,
        };
        assert_eq!(run.attachment(104, 101).unwrap(), 101);
        assert_eq!(run.attachment(101, 95).unwrap(), 100);
        assert_eq!(run.attachment(102, 99).unwrap(), 100);
        assert!(matches!(
            run.attachment(100, 97),
            Err(PipelineError::GuardRejected("cannot attach at finalized block"))
        ));
    }

    #[test]
    fn journal_preserves_direction_and_both_endpoints() {
        let mut run = Run {
            floor: BlockNumHash::new(100, B256::repeat_byte(1)),
            end: BlockNumHash::new(101, B256::repeat_byte(2)),
            direction: Direction::Unwind,
            committed: true,
        };
        let reverse = run.record();
        assert_eq!(Run::decode(&reverse).unwrap(), run);
        run.direction = Direction::Execute;
        assert_ne!(reverse, run.record());
        assert_eq!(Run::decode(&run.record()).unwrap(), run);
        for n in 0..reverse.len() {
            assert!(matches!(
                Run::decode(&reverse[..n]),
                Err(PipelineError::GuardRecoveryRequired(_))
            ));
        }
    }
}
