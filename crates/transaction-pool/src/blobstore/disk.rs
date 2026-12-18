//! A simple diskstore for blobs

use crate::blobstore::{
    BlobStore, BlobStoreCleanupStat, BlobStoreError, BlobStoreSize, PooledBlobSidecar,
};
use alloy_eips::{
    eip4844::{BlobAndProofV1, BlobAndProofV2, BlobCellsAndProofsV1},
    eip7594::{BlobCellMask, BlobTransactionSidecarVariant, Cell},
    eip7840::BlobParams,
    merge::EPOCH_SLOTS,
};
use alloy_primitives::{map::B256Set, TxHash, B256};
use parking_lot::{Mutex, RwLock};
use schnellru::{ByLength, LruMap};
use std::{
    fmt, fs, io,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime},
};
use tracing::{debug, trace};

/// How many [`BlobTransactionSidecarVariant`] to cache in memory.
pub const DEFAULT_MAX_CACHED_BLOBS: u32 = 100;

/// Default wall-clock retention for blob sidecar files before the backstop sweep removes them.
///
/// This keeps the current ~19.2 day floor plus a 3 day buffer.
pub(crate) const BLOB_SWEEP_MAX_AGE: Duration = Duration::from_secs(1_918_080);

/// Wall-clock budget for a single [`BlobStore::sweep_expired`] pass.
const SWEEP_TIME_BUDGET: Duration = Duration::from_secs(30);

/// How many shards the blob directory is split into, by first hex character of the file name.
const SWEEP_SHARDS: u8 = 16;

/// A cache size heuristic based on the highest blob params
///
/// This uses the max blobs per tx and max blobs per block over 16 epochs: `21 * 6 * 512 = 64512`
/// This should be ~4MB
const VERSIONED_HASH_TO_TX_HASH_CACHE_SIZE: u64 =
    BlobParams::bpo2().max_blobs_per_tx * BlobParams::bpo2().max_blob_count * EPOCH_SLOTS * 16;

/// A blob store that stores blob data on disk.
///
/// The type uses deferred deletion, meaning that blobs are not immediately deleted from disk, but
/// it's expected that the maintenance task will call [`BlobStore::cleanup`] to remove the deleted
/// blobs from disk.
#[derive(Clone, Debug)]
pub struct DiskFileBlobStore {
    inner: Arc<DiskFileBlobStoreInner>,
}

impl DiskFileBlobStore {
    /// Opens and initializes a new disk file blob store according to the given options.
    pub fn open(
        blob_dir: impl Into<PathBuf>,
        opts: DiskFileBlobStoreConfig,
    ) -> Result<Self, DiskFileBlobStoreError> {
        let blob_dir = blob_dir.into();
        let DiskFileBlobStoreConfig { max_cached_entries, .. } = opts;
        let inner = DiskFileBlobStoreInner::new(blob_dir, max_cached_entries);

        // Do NOT wipe existing sidecars on startup. Peers may request bodies for
        // recently-finalized blocks (EIP-4844 keeps sidecars around for the blob
        // retention window); the pool maintenance task handles delayed deletion
        // via FINALIZED_BLOCK_OFFSET once blocks age out.
        inner.create_blob_dir()?;
        // Persist the blobstore entry in the chain data directory on every open. An earlier
        // process may have created the directory and exited before syncing its parent.
        let dir = &inner.blob_dir;
        let path =
            dir.canonicalize().map_err(|err| DiskFileBlobStoreError::Open(dir.clone(), err))?;
        if let Some(parent) = path.parent() {
            sync_blob_directory(parent)?;
        }

        Ok(Self { inner: Arc::new(inner) })
    }

    #[cfg(test)]
    fn is_cached(&self, tx: &B256) -> bool {
        self.inner.blob_cache.lock().get(tx).is_some()
    }

    #[cfg(test)]
    fn clear_cache(&self) {
        self.inner.blob_cache.lock().clear()
    }

    /// Look up EIP-7594 blobs by their versioned hashes.
    ///
    /// This returns a result vector with the **same length and order** as the input
    /// `versioned_hashes`. Each element is `Some(BlobAndProofV2)` if the blob is available, or
    /// `None` if it is missing or an older sidecar version.
    ///
    /// The lookup first scans the in-memory cache and, if not all blobs are found, falls back to
    /// reading candidate sidecars from disk using the `versioned_hash -> tx_hash` index.
    fn get_by_versioned_hashes_eip7594(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Vec<Option<BlobAndProofV2>>, BlobStoreError> {
        // we must return the blobs in order but we don't necessarily find them in the requested
        // order
        let mut result = vec![None; versioned_hashes.len()];
        let mut missing_count = result.len();
        // first scan all cached full sidecars
        for (_tx_hash, blob_sidecar) in self.inner.blob_cache.lock().iter() {
            if let Some(blob_sidecar) = blob_sidecar.as_eip7594() {
                for (hash_idx, match_result) in
                    blob_sidecar.match_versioned_hashes(versioned_hashes)
                {
                    let slot = &mut result[hash_idx];
                    if slot.is_none() {
                        missing_count -= 1;
                    }
                    *slot = Some(match_result);
                }
            }

            // return early if all blobs are found.
            if missing_count == 0 {
                // since versioned_hashes may have duplicates, we double check here
                if result.iter().all(|blob| blob.is_some()) {
                    return Ok(result);
                }
            }
        }

        // not all versioned hashes were found, try to look up a matching tx
        let mut missing_tx_hashes = Vec::new();
        let mut seen_missing_tx_hashes = B256Set::default();

        {
            let mut versioned_to_txhashes = self.inner.versioned_hashes_to_txhash.lock();
            for (idx, _) in
                result.iter().enumerate().filter(|(_, blob_and_proof)| blob_and_proof.is_none())
            {
                // this is safe because the result vec has the same len
                let versioned_hash = versioned_hashes[idx];
                if let Some(tx_hash) = versioned_to_txhashes.get(&versioned_hash).copied() &&
                    seen_missing_tx_hashes.insert(tx_hash)
                {
                    missing_tx_hashes.push(tx_hash);
                }
            }
        }

        // if we have missing blobs, try to read them from disk and try again
        if !missing_tx_hashes.is_empty() {
            let blobs_from_disk = self.inner.read_many_decoded(missing_tx_hashes);
            for (_, blob_sidecar) in blobs_from_disk {
                if let Some(blob_sidecar) = blob_sidecar.as_eip7594() {
                    for (hash_idx, match_result) in
                        blob_sidecar.match_versioned_hashes(versioned_hashes)
                    {
                        if result[hash_idx].is_none() {
                            result[hash_idx] = Some(match_result);
                        }
                    }
                }
            }
        }

        Ok(result)
    }

    /// Look up EIP-7594 blob cells by their versioned hashes.
    fn get_by_versioned_hashes_cells_eip7594(
        &self,
        versioned_hashes: &[B256],
        cell_mask: BlobCellMask,
    ) -> Result<Vec<Option<BlobCellsAndProofsV1>>, BlobStoreError> {
        let mut result = vec![None; versioned_hashes.len()];
        let mut missing_count = result.len();

        let cached_blob_sidecars = self
            .inner
            .blob_cache
            .lock()
            .iter()
            .map(|(_, blob_sidecar)| Arc::clone(blob_sidecar))
            .collect::<Vec<_>>();
        for blob_sidecar in cached_blob_sidecars {
            if let Some(blob_sidecar) = blob_sidecar.as_eip7594() {
                for (hash_idx, match_result) in blob_sidecar
                    .match_versioned_hashes_cells(versioned_hashes, cell_mask)
                    .map_err(|err| BlobStoreError::Other(Box::new(err)))?
                {
                    let slot = &mut result[hash_idx];
                    if slot.is_none() {
                        missing_count -= 1;
                    }
                    *slot = Some(match_result);
                }
            }

            if missing_count == 0 && result.iter().all(Option::is_some) {
                return Ok(result)
            }
        }

        let mut missing_tx_hashes = Vec::new();
        let mut seen_missing_tx_hashes = B256Set::default();
        {
            let mut versioned_to_txhashes = self.inner.versioned_hashes_to_txhash.lock();
            for (idx, _) in
                result.iter().enumerate().filter(|(_, cells_and_proofs)| cells_and_proofs.is_none())
            {
                let versioned_hash = versioned_hashes[idx];
                if let Some(tx_hash) = versioned_to_txhashes.get(&versioned_hash).copied() &&
                    seen_missing_tx_hashes.insert(tx_hash)
                {
                    missing_tx_hashes.push(tx_hash);
                }
            }
        }

        if !missing_tx_hashes.is_empty() {
            let blobs_from_disk = self.inner.read_many_decoded(missing_tx_hashes);
            for (_, blob_sidecar) in blobs_from_disk {
                if let Some(blob_sidecar) = blob_sidecar.as_eip7594() {
                    for (hash_idx, match_result) in blob_sidecar
                        .match_versioned_hashes_cells(versioned_hashes, cell_mask)
                        .map_err(|err| BlobStoreError::Other(Box::new(err)))?
                    {
                        if result[hash_idx].is_none() {
                            result[hash_idx] = Some(match_result);
                        }
                    }
                }
            }
        }

        Ok(result)
    }
}

impl BlobStore for DiskFileBlobStore {
    fn insert(&self, tx: B256, data: PooledBlobSidecar) -> Result<(), BlobStoreError> {
        self.inner.insert_one(tx, data.into_sidecar(), false)
    }

    fn insert_all(&self, txs: Vec<(B256, PooledBlobSidecar)>) -> Result<(), BlobStoreError> {
        for (tx, data) in txs {
            self.inner.insert_one(tx, data.into_sidecar(), false)?;
        }
        Ok(())
    }

    fn insert_all_durable(
        &self,
        txs: Vec<(B256, PooledBlobSidecar)>,
    ) -> Result<(), BlobStoreError> {
        if txs.is_empty() {
            return Ok(())
        }
        for (tx, data) in txs {
            self.inner.insert_one(tx, data.into_sidecar(), true)?;
        }
        // One directory sync publishes all renames in this batch, including names reused
        // from earlier, unsynced pool inserts. A retry must perform this step again.
        sync_blob_directory(&self.inner.blob_dir)?;
        Ok(())
    }

    fn delete(&self, tx: B256) -> Result<(), BlobStoreError> {
        if self.inner.contains(tx)? {
            self.inner.txs_to_delete.write().insert(tx);
        }
        Ok(())
    }

    fn delete_all(&self, txs: Vec<B256>) -> Result<(), BlobStoreError> {
        if txs.is_empty() {
            return Ok(())
        }
        let txs = self.inner.retain_existing(txs)?;
        self.inner.txs_to_delete.write().extend(txs);
        Ok(())
    }

    fn cleanup(&self) -> BlobStoreCleanupStat {
        let txs_to_delete: Vec<_> = self.inner.txs_to_delete.read().iter().copied().collect();
        let mut stat = BlobStoreCleanupStat::default();
        debug!(target:"txpool::blob", num_blobs=%txs_to_delete.len(), "Removing blobs from disk");
        for tx in txs_to_delete {
            let _lock = self.inner.file_lock.write();
            // A successful reinsert may have cancelled this deletion since the snapshot.
            if !self.inner.txs_to_delete.write().remove(&tx) {
                continue
            }
            let path = self.inner.blob_disk_file(tx);
            let filesize = fs::metadata(&path).map_or(0, |meta| meta.len());
            match fs::remove_file(&path) {
                Ok(_) => {
                    stat.delete_succeed += 1;
                    self.inner.size_tracker.sub_size(filesize as usize);
                    self.inner.size_tracker.sub_len(1);
                    debug!(target: "txpool::blob", tx_hash = ?tx, collector = "deferred_cleanup", filesize, "Blob file deleted");
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // Already deleted by a concurrent cleanup task
                    stat.delete_succeed += 1;
                    debug!(target: "txpool::blob", tx_hash = ?tx, collector = "deferred_cleanup", "Blob file already absent");
                }
                Err(e) => {
                    stat.delete_failed += 1;
                    let err = DiskFileBlobStoreError::DeleteFile(tx, path, e);
                    debug!(target:"txpool::blob", %err);
                }
            };
        }
        stat
    }

    fn sweep_expired(&self, max_age: Duration, max_deletes: usize) -> usize {
        self.inner.sweep_expired(max_age.max(BLOB_SWEEP_MAX_AGE), max_deletes, &B256Set::default())
    }

    fn sweep_expired_except(
        &self,
        max_age: Duration,
        max_deletes: usize,
        protected: &B256Set,
    ) -> usize {
        self.inner.sweep_expired(max_age, max_deletes, protected)
    }

    fn get(&self, tx: B256) -> Result<Option<Arc<BlobTransactionSidecarVariant>>, BlobStoreError> {
        self.inner.get_one(tx)
    }

    fn contains(&self, tx: B256) -> Result<bool, BlobStoreError> {
        self.inner.contains(tx)
    }

    fn get_all(
        &self,
        txs: Vec<B256>,
    ) -> Result<Vec<(B256, Arc<BlobTransactionSidecarVariant>)>, BlobStoreError> {
        if txs.is_empty() {
            return Ok(Vec::new())
        }
        self.inner.get_all(txs)
    }

    fn get_exact(
        &self,
        txs: Vec<B256>,
    ) -> Result<Vec<Arc<BlobTransactionSidecarVariant>>, BlobStoreError> {
        if txs.is_empty() {
            return Ok(Vec::new())
        }
        self.inner.get_exact(txs)
    }

    fn get_by_versioned_hashes_v1(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Vec<Option<BlobAndProofV1>>, BlobStoreError> {
        // the response must always be the same len as the request, misses must be None
        let mut result = vec![None; versioned_hashes.len()];

        // first scan all cached full sidecars
        for (_tx_hash, blob_sidecar) in self.inner.blob_cache.lock().iter() {
            if let Some(blob_sidecar) = blob_sidecar.as_eip4844() {
                for (hash_idx, match_result) in
                    blob_sidecar.match_versioned_hashes(versioned_hashes)
                {
                    result[hash_idx] = Some(match_result);
                }
            }

            // return early if all blobs are found.
            if result.iter().all(|blob| blob.is_some()) {
                return Ok(result);
            }
        }

        // not all versioned hashes were be found, try to look up a matching tx

        let mut missing_tx_hashes = Vec::new();
        let mut seen_missing_tx_hashes = B256Set::default();

        {
            let mut versioned_to_txhashes = self.inner.versioned_hashes_to_txhash.lock();
            for (idx, _) in
                result.iter().enumerate().filter(|(_, blob_and_proof)| blob_and_proof.is_none())
            {
                // this is safe because the result vec has the same len
                let versioned_hash = versioned_hashes[idx];
                if let Some(tx_hash) = versioned_to_txhashes.get(&versioned_hash).copied() &&
                    seen_missing_tx_hashes.insert(tx_hash)
                {
                    missing_tx_hashes.push(tx_hash);
                }
            }
        }

        // if we have missing blobs, try to read them from disk and try again
        if !missing_tx_hashes.is_empty() {
            let blobs_from_disk = self.inner.read_many_decoded(missing_tx_hashes);
            for (_, blob_sidecar) in blobs_from_disk {
                if let Some(blob_sidecar) = blob_sidecar.as_eip4844() {
                    for (hash_idx, match_result) in
                        blob_sidecar.match_versioned_hashes(versioned_hashes)
                    {
                        if result[hash_idx].is_none() {
                            result[hash_idx] = Some(match_result);
                        }
                    }
                }
            }
        }

        Ok(result)
    }

    fn get_by_versioned_hashes_v2(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Option<Vec<BlobAndProofV2>>, BlobStoreError> {
        let result = self.get_by_versioned_hashes_eip7594(versioned_hashes)?;

        // only return the blobs if we found all requested versioned hashes
        if result.iter().all(|blob| blob.is_some()) {
            Ok(Some(result.into_iter().map(Option::unwrap).collect()))
        } else {
            Ok(None)
        }
    }

    fn get_by_versioned_hashes_v3(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Vec<Option<BlobAndProofV2>>, BlobStoreError> {
        self.get_by_versioned_hashes_eip7594(versioned_hashes)
    }

    fn get_by_versioned_hashes_v4(
        &self,
        versioned_hashes: &[B256],
        cell_mask: BlobCellMask,
    ) -> Result<Vec<Option<BlobCellsAndProofsV1>>, BlobStoreError> {
        self.get_by_versioned_hashes_cells_eip7594(versioned_hashes, cell_mask)
    }

    fn has_versioned_hashes(&self, versioned_hashes: &[B256]) -> Result<Vec<bool>, BlobStoreError> {
        let mut result = vec![false; versioned_hashes.len()];
        for (_tx_hash, blob_sidecar) in self.inner.blob_cache.lock().iter() {
            for available_hash in blob_sidecar.versioned_hashes() {
                for (idx, requested_hash) in versioned_hashes.iter().enumerate() {
                    if !result[idx] && *requested_hash == available_hash {
                        result[idx] = true;
                    }
                }
            }

            if result.iter().all(|available| *available) {
                return Ok(result)
            }
        }

        let mut missing_tx_hashes = Vec::new();
        {
            let mut versioned_to_txhashes = self.inner.versioned_hashes_to_txhash.lock();
            for (idx, requested_hash) in versioned_hashes.iter().enumerate() {
                if !result[idx] &&
                    let Some(tx_hash) = versioned_to_txhashes.get(requested_hash).copied()
                {
                    missing_tx_hashes.push((idx, tx_hash));
                }
            }
        }

        for (idx, tx_hash) in missing_tx_hashes {
            if self.inner.contains(tx_hash)? {
                result[idx] = true;
            }
        }

        Ok(result)
    }

    fn get_cells(
        &self,
        tx: B256,
        cell_mask: BlobCellMask,
    ) -> Result<Option<Vec<Cell>>, BlobStoreError> {
        let Some(sidecar) = self.get(tx)? else {
            return Ok(None);
        };

        let Some(sidecar) = sidecar.as_eip7594() else {
            return Ok(None);
        };

        sidecar
            .compute_matching_cells(cell_mask)
            .map(Some)
            .map_err(|err| BlobStoreError::Other(Box::new(err)))
    }

    fn data_size_hint(&self) -> Option<usize> {
        Some(self.inner.size_tracker.data_size())
    }

    fn blobs_len(&self) -> usize {
        self.inner.size_tracker.blobs_len()
    }
}

fn sync_blob_directory(path: &Path) -> Result<(), DiskFileBlobStoreError> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Opening a directory requires backup semantics; FlushFileBuffers needs write access.
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        options.write(true).custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
    }
    options
        .open(path)
        .and_then(|dir| dir.sync_all())
        .map_err(|err| DiskFileBlobStoreError::SyncDirectory(path.to_owned(), err))
}

struct DiskFileBlobStoreInner {
    blob_dir: PathBuf,
    blob_cache: Mutex<LruMap<TxHash, Arc<BlobTransactionSidecarVariant>, ByLength>>,
    size_tracker: BlobStoreSize,
    file_lock: RwLock<()>,
    txs_to_delete: RwLock<B256Set>,
    next_sweep_shard: AtomicU8,
    /// Tracks of known versioned hashes and a transaction they exist in
    ///
    /// Note: It is possible that one blob can appear in multiple transactions but this only tracks
    /// the most recent one.
    versioned_hashes_to_txhash: Mutex<LruMap<B256, B256>>,
}

impl DiskFileBlobStoreInner {
    /// Creates a new empty disk file blob store with the given maximum length of the blob cache.
    fn new(blob_dir: PathBuf, max_length: u32) -> Self {
        Self {
            blob_dir,
            blob_cache: Mutex::new(LruMap::new(ByLength::new(max_length))),
            size_tracker: Default::default(),
            file_lock: Default::default(),
            txs_to_delete: Default::default(),
            next_sweep_shard: AtomicU8::new(0),
            versioned_hashes_to_txhash: Mutex::new(LruMap::new(ByLength::new(
                VERSIONED_HASH_TO_TX_HASH_CACHE_SIZE as u32,
            ))),
        }
    }

    /// Creates the directory where blobs will be stored on disk.
    fn create_blob_dir(&self) -> Result<(), DiskFileBlobStoreError> {
        debug!(target:"txpool::blob", blob_dir = ?self.blob_dir, "Creating blob store");
        fs::create_dir_all(&self.blob_dir)
            .map_err(|e| DiskFileBlobStoreError::Open(self.blob_dir.clone(), e))
    }

    /// Ensures blob is in the blob cache and written to the disk.
    fn insert_one(
        &self,
        tx: B256,
        data: BlobTransactionSidecarVariant,
        durable: bool,
    ) -> Result<(), BlobStoreError> {
        let mut buf = Vec::with_capacity(data.rlp_encoded_fields_length());
        data.rlp_encode_fields(&mut buf);

        // Serialize file and cache publication, including sidecar version replacements.
        let _lock = self.file_lock.write();
        self.write_one_encoded(tx, &buf, durable)?;
        self.txs_to_delete.write().remove(&tx);

        {
            // cache the versioned hashes to tx hash
            let mut map = self.versioned_hashes_to_txhash.lock();
            data.versioned_hashes().for_each(|hash| {
                map.insert(hash, tx);
            });
        }

        self.blob_cache.lock().insert(tx, Arc::new(data));
        Ok(())
    }

    /// Returns true if the blob for the given transaction hash is in the blob cache or on disk.
    fn contains(&self, tx: B256) -> Result<bool, BlobStoreError> {
        if self.blob_cache.lock().get(&tx).is_some() {
            return Ok(true)
        }
        // we only check if the file exists and assume it's valid
        Ok(self.blob_disk_file(tx).is_file())
    }

    /// Returns all the blob transactions which are in the cache or on the disk.
    fn retain_existing(&self, txs: Vec<B256>) -> Result<Vec<B256>, BlobStoreError> {
        let (in_cache, not_in_cache): (Vec<B256>, Vec<B256>) = {
            let mut cache = self.blob_cache.lock();
            txs.into_iter().partition(|tx| cache.get(tx).is_some())
        };

        let mut existing = in_cache;
        for tx in not_in_cache {
            if self.blob_disk_file(tx).is_file() {
                existing.push(tx);
            }
        }

        Ok(existing)
    }

    /// Retrieves the blob for the given transaction hash from the blob cache or disk.
    fn get_one(
        &self,
        tx: B256,
    ) -> Result<Option<Arc<BlobTransactionSidecarVariant>>, BlobStoreError> {
        if let Some(blob) = self.blob_cache.lock().get(&tx) {
            return Ok(Some(blob.clone()))
        }

        if let Some(blob) = self.read_one(tx)? {
            let blob_arc = Arc::new(blob);
            self.blob_cache.lock().insert(tx, blob_arc.clone());
            return Ok(Some(blob_arc))
        }

        Ok(None)
    }

    /// Returns the path to the blob file for the given transaction hash.
    #[inline]
    fn blob_disk_file(&self, tx: B256) -> PathBuf {
        self.blob_dir.join(format!("{tx:x}"))
    }

    /// Deletes blob files whose last-modified time is older than `max_age`.
    fn sweep_expired(&self, max_age: Duration, max_deletes: usize, protected: &B256Set) -> usize {
        let now = SystemTime::now();
        let Some(cutoff) = now.checked_sub(max_age) else { return 0 };
        let shard = self.next_sweep_shard.fetch_add(1, Ordering::Relaxed) % SWEEP_SHARDS;
        let Some(shard) = char::from_digit(shard as u32, 16) else { return 0 };

        let Ok(entries) = fs::read_dir(&self.blob_dir) else { return 0 };

        let deadline = Instant::now() + SWEEP_TIME_BUDGET;
        let mut deleted = 0usize;
        let mut scanned = 0usize;

        for entry in entries.flatten() {
            if deleted >= max_deletes {
                break
            }
            scanned += 1;
            if Instant::now() >= deadline {
                break
            }

            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.len() != 64 ||
                !name.starts_with(shard) ||
                !name.bytes().all(|b| b.is_ascii_hexdigit())
            {
                continue
            }
            if !protected.is_empty() {
                let Ok(tx_hash) = name.parse::<B256>() else { continue };
                if protected.contains(&tx_hash) {
                    continue
                }
            }

            let _lock = self.file_lock.write();
            let Ok(meta) = fs::symlink_metadata(entry.path()) else { continue };
            let Ok(modified) = meta.modified() else { continue };
            if modified >= cutoff {
                continue
            }

            match fs::remove_file(entry.path()) {
                Ok(()) => {
                    deleted += 1;
                    debug!(target: "txpool::blob", tx_hash = name, collector = "age_sweep", ?modified, max_age_seconds = max_age.as_secs(), "Blob file deleted");
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => {
                    debug!(target: "txpool::blob", %err, name, "Failed to sweep expired blob")
                }
            }
        }

        if deleted > 0 {
            debug!(target: "txpool::blob", deleted, %shard, scanned, "Swept expired blobs");
        }

        deleted
    }

    /// Retrieves the blob data for the given transaction hash.
    #[inline]
    fn read_one(&self, tx: B256) -> Result<Option<BlobTransactionSidecarVariant>, BlobStoreError> {
        let path = self.blob_disk_file(tx);
        let data = {
            let _lock = self.file_lock.read();
            match fs::read(&path) {
                Ok(data) => data,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    debug!(target: "txpool::blob", tx_hash = ?tx, ?path, "Blob file not found");
                    return Ok(None)
                }
                Err(e) => {
                    return Err(BlobStoreError::Other(Box::new(DiskFileBlobStoreError::ReadFile(
                        tx, path, e,
                    ))))
                }
            }
        };
        BlobTransactionSidecarVariant::rlp_decode_fields(&mut data.as_slice())
            .map(Some)
            .map_err(BlobStoreError::DecodeError)
    }

    /// Returns decoded blobs read from disk.
    ///
    /// Only returns sidecars that were found and successfully decoded.
    fn read_many_decoded(&self, txs: Vec<TxHash>) -> Vec<(TxHash, BlobTransactionSidecarVariant)> {
        self.read_many_raw(txs)
            .into_iter()
            .filter_map(|(tx, data)| {
                BlobTransactionSidecarVariant::rlp_decode_fields(&mut data.as_slice())
                    .inspect_err(|err| {
                        tracing::warn!(
                            target: "txpool::blob",
                            tx_hash = ?tx,
                            path = ?self.blob_disk_file(tx),
                            encoded_bytes = data.len(),
                            error = %err,
                            "Failed to decode blob file"
                        );
                    })
                    .map(|sidecar| (tx, sidecar))
                    .ok()
            })
            .collect()
    }

    /// Retrieves the raw blob data for the given transaction hashes.
    ///
    /// Only returns the blobs that were found in file.
    #[inline]
    fn read_many_raw(&self, txs: Vec<TxHash>) -> Vec<(TxHash, Vec<u8>)> {
        let mut res = Vec::with_capacity(txs.len());
        let _lock = self.file_lock.read();
        for tx in txs {
            let path = self.blob_disk_file(tx);
            match fs::read(&path) {
                Ok(data) => {
                    res.push((tx, data));
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    debug!(target: "txpool::blob", tx_hash = ?tx, ?path, "Blob file not found");
                }
                Err(err) => {
                    tracing::warn!(target: "txpool::blob", tx_hash = ?tx, ?path, error = %err, "Failed to read blob file");
                }
            };
        }
        res
    }

    /// Writes the blob data for the given transaction hash to the disk.
    #[inline]
    fn write_one_encoded(
        &self,
        tx: B256,
        data: &[u8],
        durable: bool,
    ) -> Result<(), DiskFileBlobStoreError> {
        trace!(target:"txpool::blob", "[{:?}] writing blob file", tx);
        let path = self.blob_disk_file(tx);
        let previous_size = match fs::metadata(&path) {
            // A cached sidecar can mask same-length corruption on disk. Durable inserts
            // must compare the file bytes before reuse and replace mismatches atomically.
            Ok(meta)
                if meta.is_file() &&
                    meta.len() == data.len() as u64 &&
                    (!durable ||
                        fs::read(&path).map_err(|err| {
                            DiskFileBlobStoreError::ReadFile(tx, path.clone(), err)
                        })? == data) =>
            {
                // Reuse the bytes, but renew the age-based retention window.
                return fs::File::options()
                    .write(true)
                    .open(&path)
                    .and_then(|file| {
                        file.set_modified(SystemTime::now())?;
                        // An earlier pool insert can still be in the kernel's page cache.
                        if durable {
                            file.sync_all()?;
                        }
                        Ok(())
                    })
                    .map_err(|err| DiskFileBlobStoreError::WriteFile(tx, path, err))
            }
            Ok(meta) if meta.is_file() => Some(meta.len() as usize),
            Ok(_) => {
                return Err(DiskFileBlobStoreError::WriteFile(
                    tx,
                    path,
                    io::Error::new(io::ErrorKind::InvalidData, "blob path is not a file"),
                ))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(DiskFileBlobStoreError::WriteFile(tx, path, err)),
        };

        // Publish only complete files; failed writes must not look like successful inserts.
        let tmp_path = path.with_extension("tmp");
        if let Err((operation, err)) = fs::File::create(&tmp_path)
            .map_err(|err| ("create_temp", err))
            .and_then(|mut file| {
                file.write_all(data).map_err(|err| ("write_temp", err))?;
                if durable {
                    file.sync_all().map_err(|err| ("sync_temp", err))?;
                }
                Ok(())
            })
            .and_then(|_| fs::rename(&tmp_path, &path).map_err(|err| ("rename", err)))
        {
            tracing::warn!(
                target: "txpool::blob",
                operation,
                tx_hash = ?tx,
                ?path,
                ?tmp_path,
                encoded_bytes = data.len(),
                error = %err,
                "Failed to publish blob file"
            );
            let _ = fs::remove_file(&tmp_path);
            return Err(DiskFileBlobStoreError::WriteFile(tx, path, err))
        }
        if previous_size.is_none() {
            self.size_tracker.inc_len(1);
        }
        let previous_size = previous_size.unwrap_or_default();
        if data.len() >= previous_size {
            self.size_tracker.add_size(data.len() - previous_size);
        } else {
            self.size_tracker.sub_size(previous_size - data.len());
        }
        Ok(())
    }

    /// Retrieves blobs for the given transaction hashes from the blob cache or disk.
    ///
    /// This will not return an error if there are missing blobs. Therefore, the result may be a
    /// subset of the request or an empty vector if none of the blobs were found.
    #[inline]
    fn get_all(
        &self,
        txs: Vec<B256>,
    ) -> Result<Vec<(B256, Arc<BlobTransactionSidecarVariant>)>, BlobStoreError> {
        let mut res = Vec::with_capacity(txs.len());
        let mut cache_miss = Vec::new();
        {
            let mut cache = self.blob_cache.lock();
            for tx in txs {
                if let Some(blob) = cache.get(&tx) {
                    res.push((tx, blob.clone()));
                } else {
                    cache_miss.push(tx)
                }
            }
        }
        if cache_miss.is_empty() {
            return Ok(res)
        }
        let from_disk = self.read_many_decoded(cache_miss);
        if from_disk.is_empty() {
            return Ok(res)
        }
        let from_disk = from_disk
            .into_iter()
            .map(|(tx, data)| {
                let data = Arc::new(data);
                res.push((tx, data.clone()));
                (tx, data)
            })
            .collect::<Vec<_>>();

        let mut cache = self.blob_cache.lock();
        for (tx, data) in from_disk {
            cache.insert(tx, data);
        }

        Ok(res)
    }

    /// Retrieves blobs for the given transaction hashes from the blob cache or disk.
    ///
    /// Returns an error if there are any missing blobs.
    #[inline]
    fn get_exact(
        &self,
        txs: Vec<B256>,
    ) -> Result<Vec<Arc<BlobTransactionSidecarVariant>>, BlobStoreError> {
        txs.into_iter()
            .map(|tx| self.get_one(tx)?.ok_or(BlobStoreError::MissingSidecar(tx)))
            .collect()
    }
}

impl fmt::Debug for DiskFileBlobStoreInner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiskFileBlobStoreInner")
            .field("blob_dir", &self.blob_dir)
            .field("cached_blobs", &self.blob_cache.try_lock().map(|lock| lock.len()))
            .field("txs_to_delete", &self.txs_to_delete.try_read())
            .finish()
    }
}

/// Errors that can occur when interacting with a disk file blob store.
#[derive(Debug, thiserror::Error)]
pub enum DiskFileBlobStoreError {
    /// Thrown during [`DiskFileBlobStore::open`] if the blob store directory cannot be opened.
    #[error("failed to open blobstore at {0}: {1}")]
    /// Indicates a failure to open the blob store directory.
    Open(PathBuf, io::Error),
    /// Failure while making blob directory entries durable.
    #[error("failed to sync blob directory {0}: {1}")]
    SyncDirectory(PathBuf, io::Error),
    /// Failure while reading a blob file.
    #[error("[{0}] failed to read blob file at {1}: {2}")]
    /// Indicates a failure while reading a blob file.
    ReadFile(TxHash, PathBuf, io::Error),
    /// Failure while writing a blob file.
    #[error("[{0}] failed to write blob file at {1}: {2}")]
    /// Indicates a failure while writing a blob file.
    WriteFile(TxHash, PathBuf, io::Error),
    /// Failure while deleting a blob file.
    #[error("[{0}] failed to delete blob file at {1}: {2}")]
    /// Indicates a failure while deleting a blob file.
    DeleteFile(TxHash, PathBuf, io::Error),
}

impl From<DiskFileBlobStoreError> for BlobStoreError {
    fn from(value: DiskFileBlobStoreError) -> Self {
        Self::Other(Box::new(value))
    }
}

/// Configuration for a disk file blob store.
#[derive(Debug, Clone)]
pub struct DiskFileBlobStoreConfig {
    /// The maximum number of blobs to keep in the in memory blob cache.
    pub max_cached_entries: u32,
    /// How to open the blob store.
    pub open: OpenDiskFileBlobStore,
}

impl Default for DiskFileBlobStoreConfig {
    fn default() -> Self {
        Self { max_cached_entries: DEFAULT_MAX_CACHED_BLOBS, open: Default::default() }
    }
}

impl DiskFileBlobStoreConfig {
    /// Set maximum number of blobs to keep in the in memory blob cache.
    pub const fn with_max_cached_entries(mut self, max_cached_entries: u32) -> Self {
        self.max_cached_entries = max_cached_entries;
        self
    }
}

/// How to open a disk file blob store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OpenDiskFileBlobStore {
    /// Clear everything in the blob store.
    #[default]
    Clear,
    /// Keep the existing blob store and index
    ReIndex,
}

#[cfg(test)]
mod tests {
    use alloy_consensus::{BlobTransactionSidecar, EnvKzgSettings};
    use alloy_eips::{
        eip4844::{kzg_to_versioned_hash, Blob, BlobAndProofV2, Bytes48},
        eip7594::{
            BlobTransactionSidecarEip7594, BlobTransactionSidecarVariant, CELLS_PER_EXT_BLOB,
        },
    };

    use super::*;
    use std::sync::atomic::Ordering;

    fn tmp_store() -> (DiskFileBlobStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = DiskFileBlobStore::open(dir.path(), Default::default()).unwrap();
        (store, dir)
    }

    /// Writes `name` into the blob dir and backdates its mtime by `age`.
    fn write_aged_file(dir: &std::path::Path, name: &str, age: Duration) {
        let path = dir.join(name);
        fs::write(&path, b"blob").unwrap();
        let mtime = SystemTime::now().checked_sub(age).unwrap();
        fs::File::options().write(true).open(&path).unwrap().set_modified(mtime).unwrap();
    }

    #[test]
    fn sweep_expired_deletes_only_aged_files_in_the_current_shard() {
        let (store, dir) = tmp_store();
        let shard = '0';
        let other = '1';
        let old = Duration::from_secs(30 * 24 * 60 * 60);

        let aged_in_shard = format!("{shard}{}", "a".repeat(63));
        let fresh_in_shard = format!("{shard}{}", "b".repeat(63));
        let aged_other_shard = format!("{other}{}", "c".repeat(63));

        write_aged_file(dir.path(), &aged_in_shard, old);
        write_aged_file(dir.path(), &fresh_in_shard, Duration::from_secs(0));
        write_aged_file(dir.path(), &aged_other_shard, old);
        write_aged_file(dir.path(), "README", old);

        assert_eq!(store.sweep_expired(Duration::from_secs(1), 10), 1);

        assert!(!dir.path().join(&aged_in_shard).exists());
        assert!(dir.path().join(&fresh_in_shard).exists());
        assert!(dir.path().join(&aged_other_shard).exists());
        assert!(dir.path().join("README").exists());
    }

    #[test]
    fn sweep_expired_clamps_max_age_to_the_retention_floor() {
        let (store, dir) = tmp_store();
        let name = format!("{}{}", '0', "d".repeat(63));

        write_aged_file(dir.path(), &name, Duration::from_secs(24 * 60 * 60));

        assert_eq!(store.sweep_expired(Duration::from_secs(1), 10), 0);
        assert!(dir.path().join(&name).exists());
    }

    #[test]
    fn sweep_expired_except_uses_shorter_retention_and_skips_protected() {
        let (store, dir) = tmp_store();
        let protected = B256::with_last_byte(1);
        let expired = B256::with_last_byte(2);
        let age = Duration::from_secs(2 * 60 * 60);

        write_aged_file(dir.path(), &format!("{protected:x}"), age);
        write_aged_file(dir.path(), &format!("{expired:x}"), age);

        let protected_hashes = std::iter::once(protected).collect();
        assert_eq!(
            store.sweep_expired_except(Duration::from_secs(60 * 60), 10, &protected_hashes),
            1
        );
        assert!(dir.path().join(format!("{protected:x}")).exists());
        assert!(!dir.path().join(format!("{expired:x}")).exists());
    }

    #[test]
    fn sweep_expired_honours_the_delete_cap() {
        let (store, dir) = tmp_store();
        let old = Duration::from_secs(30 * 24 * 60 * 60);

        for i in 0..5 {
            write_aged_file(dir.path(), &format!("0{i:063x}"), old);
        }

        assert_eq!(store.sweep_expired(Duration::from_secs(1), 2), 2);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    fn rng_blobs(num: usize) -> Vec<(TxHash, BlobTransactionSidecarVariant)> {
        let mut rng = rand::rng();
        (0..num)
            .map(|_| {
                let tx = TxHash::random_with(&mut rng);
                let blob = BlobTransactionSidecarVariant::Eip4844(BlobTransactionSidecar {
                    blobs: vec![],
                    commitments: vec![],
                    proofs: vec![],
                });
                (tx, blob)
            })
            .collect()
    }

    fn wrapped_blobs(
        blobs: Vec<(TxHash, BlobTransactionSidecarVariant)>,
    ) -> Vec<(TxHash, PooledBlobSidecar)> {
        blobs.into_iter().map(|(tx, blob)| (tx, blob.into())).collect()
    }

    fn eip7594_single_blob_sidecar() -> (BlobTransactionSidecarVariant, B256, BlobAndProofV2) {
        let blob = Blob::default();
        let commitment = Bytes48::default();
        let cell_proofs = vec![Bytes48::default(); CELLS_PER_EXT_BLOB];

        let versioned_hash = kzg_to_versioned_hash(commitment.as_slice());

        let expected =
            BlobAndProofV2 { blob: Box::new(Blob::default()), proofs: cell_proofs.clone() };
        let sidecar = BlobTransactionSidecarEip7594::new(vec![blob], vec![commitment], cell_proofs);

        (BlobTransactionSidecarVariant::Eip7594(sidecar), versioned_hash, expected)
    }

    #[test]
    fn disk_insert_all_get_all() {
        let (store, _dir) = tmp_store();

        let blobs = rng_blobs(10);
        let all_hashes = blobs.iter().map(|(tx, _)| *tx).collect::<Vec<_>>();
        store.insert_all(wrapped_blobs(blobs.clone())).unwrap();

        // all cached
        for (tx, blob) in &blobs {
            assert!(store.is_cached(tx));
            let b = store.get(*tx).unwrap().map(Arc::unwrap_or_clone).unwrap();
            assert_eq!(b, *blob);
        }

        let all = store.get_all(all_hashes.clone()).unwrap();
        for (tx, blob) in all {
            assert!(blobs.contains(&(tx, Arc::unwrap_or_clone(blob))), "missing blob {tx:?}");
        }

        assert!(store.contains(all_hashes[0]).unwrap());
        store.delete_all(all_hashes.clone()).unwrap();
        assert!(store.inner.txs_to_delete.read().contains(&all_hashes[0]));
        store.clear_cache();
        store.cleanup();

        assert!(store.get(blobs[0].0).unwrap().is_none());

        let all = store.get_all(all_hashes.clone()).unwrap();
        assert!(all.is_empty());

        assert!(!store.contains(all_hashes[0]).unwrap());
        assert!(store.get_exact(all_hashes).is_err());

        assert_eq!(store.data_size_hint(), Some(0));
        assert_eq!(store.inner.size_tracker.num_blobs.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn disk_insert_and_retrieve() {
        let (store, _dir) = tmp_store();

        let (tx, blob) = rng_blobs(1).into_iter().next().unwrap();
        store.insert(tx, blob.clone().into()).unwrap();

        assert!(store.is_cached(&tx));
        let retrieved_blob = store.get(tx).unwrap().map(Arc::unwrap_or_clone).unwrap();
        assert_eq!(retrieved_blob, blob);
    }

    #[test]
    fn disk_insert_failure_does_not_cache_and_can_retry() {
        let (store, dir) = tmp_store();
        let tx = B256::with_last_byte(1);
        let (blob, versioned_hash, _) = eip7594_single_blob_sidecar();
        let path = store.inner.blob_disk_file(tx);
        let tmp_path = path.with_extension("tmp");
        fs::create_dir(&tmp_path).unwrap();

        assert!(store.insert(tx, blob.clone().into()).is_err());
        assert!(!path.exists());
        assert!(!store.is_cached(&tx));
        assert!(store.inner.versioned_hashes_to_txhash.lock().get(&versioned_hash).is_none());
        assert_eq!(store.data_size_hint(), Some(0));
        assert_eq!(store.blobs_len(), 0);

        fs::remove_dir(&tmp_path).unwrap();
        fs::write(&tmp_path, b"partial write").unwrap();
        store.insert(tx, blob.clone().into()).unwrap();
        store.insert(tx, blob.clone().into()).unwrap();
        assert!(!tmp_path.exists());
        assert_eq!(store.blobs_len(), 1);
        assert_eq!(store.data_size_hint(), Some(blob.rlp_encoded_fields_length()));

        let reopened = DiskFileBlobStore::open(dir.path(), Default::default()).unwrap();
        assert_eq!(reopened.get(tx).unwrap().as_deref(), Some(&blob));
    }

    #[test]
    fn durable_batch_repairs_same_length_corruption_on_disk() {
        let (store, dir) = tmp_store();
        let tx = B256::with_last_byte(1);
        let settings = EnvKzgSettings::Default.get();
        let sidecar =
            BlobTransactionSidecar::try_from_blobs_with_settings(vec![Blob::default()], settings)
                .unwrap();
        let blob = BlobTransactionSidecarVariant::Eip4844(sidecar);
        let hashes = blob.versioned_hashes().collect::<Vec<_>>();
        blob.validate(&hashes, settings).unwrap();
        store.insert(tx, blob.clone().into()).unwrap();

        // Damage the proof without changing the RLP length or the cached sidecar.
        let path = store.inner.blob_disk_file(tx);
        let mut bytes = fs::read(&path).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&path, bytes).unwrap();

        store.insert_all_durable(vec![(tx, blob.clone().into())]).unwrap();
        assert_eq!(store.get(tx).unwrap().as_deref(), Some(&blob));
        drop(store);

        let reopened = DiskFileBlobStore::open(dir.path(), Default::default()).unwrap();
        let stored = reopened.get(tx).unwrap().unwrap();
        stored.validate(&hashes, settings).unwrap();
        assert_eq!(*stored, blob);
    }

    #[test]
    fn durable_batch_reuses_pool_file_and_retries_partial_write() {
        let (store, dir) = tmp_store();
        let blobs = rng_blobs(2);
        let batch = || blobs.iter().cloned().map(|(tx, blob)| (tx, blob.into())).collect();
        store.insert(blobs[0].0, blobs[0].1.clone().into()).unwrap();
        // A stale temp directory blocks the second rename path; the first file is reusable.
        let tmp = store.inner.blob_disk_file(blobs[1].0).with_extension("tmp");
        fs::create_dir(&tmp).unwrap();
        assert!(store.insert_all_durable(batch()).is_err());
        assert!(!store.is_cached(&blobs[1].0));
        fs::remove_dir(tmp).unwrap();
        // A matching pool file must be reusable even if its replacement path is blocked.
        fs::create_dir(store.inner.blob_disk_file(blobs[0].0).with_extension("tmp")).unwrap();
        store.insert_all_durable(batch()).unwrap();
        assert_eq!(store.blobs_len(), 2);
        let reopened = DiskFileBlobStore::open(dir.path(), Default::default()).unwrap();
        for (tx, blob) in blobs {
            assert_eq!(reopened.get(tx).unwrap().as_deref(), Some(&blob));
        }
    }

    #[cfg(unix)]
    #[test]
    fn open_syncs_parent_for_new_and_existing_blob_directory() {
        use std::os::unix::fs::PermissionsExt;

        let chain = tempfile::tempdir().unwrap();
        let blobs = chain.path().join("blobstore");
        let permissions = fs::metadata(chain.path()).unwrap().permissions();
        // Creation and traversal work, but opening the parent for sync requires read access.
        fs::set_permissions(chain.path(), fs::Permissions::from_mode(0o300)).unwrap();
        let can_read_parent = fs::File::open(chain.path()).is_ok();
        let first = DiskFileBlobStore::open(&blobs, Default::default());
        let created = blobs.is_dir();
        let second = DiskFileBlobStore::open(&blobs, Default::default());
        fs::set_permissions(chain.path(), permissions).unwrap();

        assert!(created);
        for result in [first, second] {
            if can_read_parent {
                result.unwrap();
            } else {
                assert!(matches!(result, Err(DiskFileBlobStoreError::SyncDirectory(_, _))));
            }
        }
        DiskFileBlobStore::open(blobs, Default::default()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn durable_batch_propagates_pool_file_read_failure() {
        use std::os::unix::fs::PermissionsExt;

        let (store, _dir) = tmp_store();
        let (tx, blob) = rng_blobs(1).pop().unwrap();
        store.insert(tx, blob.clone().into()).unwrap();
        let path = store.inner.blob_disk_file(tx);
        let permissions = fs::metadata(&path).unwrap().permissions();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o200)).unwrap();
        let can_read = fs::File::open(&path).is_ok();
        let result = store.insert_all_durable(vec![(tx, blob.clone().into())]);
        fs::set_permissions(&path, permissions).unwrap();
        if can_read {
            // A privileged test process can bypass the permission restriction.
            result.unwrap();
        } else {
            let Err(BlobStoreError::Other(err)) = result else {
                panic!("expected a blob file read error, got {result:?}")
            };
            assert!(matches!(
                err.downcast_ref::<DiskFileBlobStoreError>(),
                Some(DiskFileBlobStoreError::ReadFile(hash, file, source))
                    if *hash == tx && file == &path && source.kind() == io::ErrorKind::PermissionDenied
            ));
        }
        store.insert_all_durable(vec![(tx, blob.into())]).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn durable_batch_propagates_directory_sync_failure() {
        use std::os::unix::fs::PermissionsExt;

        let (store, dir) = tmp_store();
        let (tx, blob) = rng_blobs(1).pop().unwrap();
        let permissions = fs::metadata(dir.path()).unwrap().permissions();
        // Allow file creation and rename, but deny opening the directory for fsync.
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o300)).unwrap();
        let can_open_directory = fs::File::open(dir.path()).is_ok();
        let result = store.insert_all_durable(vec![(tx, blob.clone().into())]);
        fs::set_permissions(dir.path(), permissions).unwrap();
        if can_open_directory {
            // A privileged test process can bypass the permission restriction.
            result.unwrap();
        } else {
            assert!(matches!(result, Err(BlobStoreError::Other(err))
                if matches!(err.downcast_ref::<DiskFileBlobStoreError>(),
                    Some(DiskFileBlobStoreError::SyncDirectory(_, _)))));
        }
        assert!(store.inner.blob_disk_file(tx).exists());
        store.insert_all_durable(vec![(tx, blob.into())]).unwrap();
    }

    #[test]
    fn disk_insert_all_preserves_successful_prefix_on_failure() {
        let (store, _dir) = tmp_store();
        let blobs = rng_blobs(3);
        let failed_path = store.inner.blob_disk_file(blobs[1].0);
        fs::create_dir(&failed_path).unwrap();

        assert!(store
            .insert_all(blobs.iter().cloned().map(|(tx, blob)| (tx, blob.into())).collect())
            .is_err());
        assert!(store.is_cached(&blobs[0].0));
        assert!(!store.is_cached(&blobs[1].0));
        assert!(!store.is_cached(&blobs[2].0));
        assert_eq!(store.blobs_len(), 1);
        assert_eq!(store.data_size_hint(), Some(blobs[0].1.rlp_encoded_fields_length()));

        fs::remove_dir(failed_path).unwrap();
        store
            .insert_all(blobs.iter().cloned().map(|(tx, blob)| (tx, blob.into())).collect())
            .unwrap();
        assert_eq!(store.blobs_len(), blobs.len());
        assert_eq!(
            store.data_size_hint(),
            Some(blobs.iter().map(|(_, blob)| blob.rlp_encoded_fields_length()).sum())
        );
        store.clear_cache();
        for (tx, blob) in blobs {
            assert_eq!(store.get(tx).unwrap().as_deref(), Some(&blob));
        }
    }

    #[test]
    fn disk_insert_replaces_legacy_sidecar_and_incomplete_file() {
        let (store, _dir) = tmp_store();
        let tx = B256::with_last_byte(1);
        let legacy = BlobTransactionSidecarVariant::Eip4844(BlobTransactionSidecar {
            blobs: vec![Blob::default()],
            commitments: vec![Bytes48::default()],
            proofs: vec![Bytes48::default()],
        });
        store.insert(tx, legacy.clone().into()).unwrap();
        let (blob, _, _) = eip7594_single_blob_sidecar();
        let tmp_path = store.inner.blob_disk_file(tx).with_extension("tmp");
        fs::create_dir(&tmp_path).unwrap();
        assert!(store.insert(tx, blob.clone().into()).is_err());
        assert_eq!(store.get(tx).unwrap().as_deref(), Some(&legacy));
        assert_eq!(store.blobs_len(), 1);
        assert_eq!(store.data_size_hint(), Some(legacy.rlp_encoded_fields_length()));
        store.clear_cache();
        assert_eq!(store.get(tx).unwrap().as_deref(), Some(&legacy));
        fs::remove_dir(tmp_path).unwrap();

        store.insert(tx, blob.clone().into()).unwrap();
        assert_eq!(store.blobs_len(), 1);
        assert_eq!(store.data_size_hint(), Some(blob.rlp_encoded_fields_length()));
        store.clear_cache();
        assert_eq!(store.get(tx).unwrap().as_deref(), Some(&blob));

        fs::write(store.inner.blob_disk_file(tx), b"truncated").unwrap();
        store.clear_cache();
        assert!(store.get_all(vec![tx]).unwrap().is_empty());
        store.insert(tx, blob.clone().into()).unwrap();
        store.clear_cache();
        assert_eq!(store.get(tx).unwrap().as_deref(), Some(&blob));
    }

    #[test]
    fn disk_delete_blob() {
        let (store, _dir) = tmp_store();

        let (tx, blob) = rng_blobs(1).into_iter().next().unwrap();
        store.insert(tx, blob.into()).unwrap();
        assert!(store.is_cached(&tx));

        store.delete(tx).unwrap();
        assert!(store.inner.txs_to_delete.read().contains(&tx));
        store.cleanup();

        let result = store.get(tx).unwrap();
        assert_eq!(
            result,
            Some(Arc::new(BlobTransactionSidecarVariant::Eip4844(BlobTransactionSidecar {
                blobs: vec![],
                commitments: vec![],
                proofs: vec![]
            })))
        );
    }

    #[test]
    fn disk_reinsert_cancels_cleanup_snapshot() {
        use reth_tracing::tracing_subscriber::{layer::Context, prelude::*, Registry};

        struct Reinsert(DiskFileBlobStore, B256, BlobTransactionSidecarVariant);
        impl reth_tracing::tracing_subscriber::Layer<Registry> for Reinsert {
            fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, Registry>) {
                // Cleanup has snapshotted the queue but has not started deleting files.
                if event.metadata().fields().field("num_blobs").is_some() {
                    self.0.insert_all(vec![(self.1, self.2.clone().into())]).unwrap();
                }
            }
        }

        let (store, dir) = tmp_store();
        let (tx, blob) = rng_blobs(1).pop().unwrap();
        store.insert(tx, blob.clone().into()).unwrap();
        store.delete(tx).unwrap();
        let subscriber = Registry::default().with(Reinsert(store.clone(), tx, blob.clone()));
        let stat = tracing::subscriber::with_default(subscriber, || store.cleanup());
        assert_eq!(stat.delete_succeed, 0);
        let cold = DiskFileBlobStore::open(dir.path(), Default::default()).unwrap();
        assert_eq!(cold.get(tx).unwrap().as_deref(), Some(&blob));

        store.delete(tx).unwrap();
        assert_eq!(store.cleanup().delete_succeed, 1);
        store.insert(tx, blob.clone().into()).unwrap();
        store.clear_cache();
        assert_eq!(store.get(tx).unwrap().as_deref(), Some(&blob));
    }

    #[test]
    fn disk_reinsert_refreshes_expiry() {
        let (store, dir) = tmp_store();
        let tx = B256::with_last_byte(1);
        let (_, blob) = rng_blobs(1).pop().unwrap();
        store.insert(tx, blob.clone().into()).unwrap();
        let path = dir.path().join(format!("{tx:x}"));
        let old = SystemTime::now() - Duration::from_secs(30 * 24 * 60 * 60);
        fs::File::options().write(true).open(&path).unwrap().set_modified(old).unwrap();
        store.insert_all(vec![(tx, blob.clone().into())]).unwrap();
        assert_eq!(store.sweep_expired(BLOB_SWEEP_MAX_AGE, 10), 0);
        store.inner.next_sweep_shard.store(0, Ordering::Relaxed);
        assert_eq!(
            store.sweep_expired_except(Duration::from_secs(3600), 10, &B256Set::default()),
            0
        );
        let cold = DiskFileBlobStore::open(dir.path(), Default::default()).unwrap();
        assert_eq!(cold.get(tx).unwrap().as_deref(), Some(&blob));
    }

    #[test]
    fn disk_insert_all_and_delete_all() {
        let (store, _dir) = tmp_store();

        let blobs = rng_blobs(5);
        let txs = blobs.iter().map(|(tx, _)| *tx).collect::<Vec<_>>();
        store.insert_all(wrapped_blobs(blobs.clone())).unwrap();

        for (tx, _) in &blobs {
            assert!(store.is_cached(tx));
        }

        store.delete_all(txs.clone()).unwrap();
        store.cleanup();

        for tx in txs {
            let result = store.get(tx).unwrap();
            assert_eq!(
                result,
                Some(Arc::new(BlobTransactionSidecarVariant::Eip4844(BlobTransactionSidecar {
                    blobs: vec![],
                    commitments: vec![],
                    proofs: vec![]
                })))
            );
        }
    }

    #[test]
    fn disk_get_all_blobs() {
        let (store, _dir) = tmp_store();

        let blobs = rng_blobs(3);
        let txs = blobs.iter().map(|(tx, _)| *tx).collect::<Vec<_>>();
        store.insert_all(wrapped_blobs(blobs.clone())).unwrap();

        let retrieved_blobs = store.get_all(txs.clone()).unwrap();
        for (tx, blob) in retrieved_blobs {
            assert!(blobs.contains(&(tx, Arc::unwrap_or_clone(blob))));
        }

        store.delete_all(txs).unwrap();
        store.cleanup();
    }

    #[test]
    fn disk_get_exact_blobs_success() {
        let (store, _dir) = tmp_store();

        let blobs = rng_blobs(3);
        let txs = blobs.iter().map(|(tx, _)| *tx).collect::<Vec<_>>();
        store.insert_all(wrapped_blobs(blobs.clone())).unwrap();

        let retrieved_blobs = store.get_exact(txs).unwrap();
        for (retrieved_blob, (_, original_blob)) in retrieved_blobs.into_iter().zip(blobs) {
            assert_eq!(Arc::unwrap_or_clone(retrieved_blob), original_blob);
        }
    }

    #[test]
    fn disk_get_exact_blobs_failure() {
        let (store, _dir) = tmp_store();

        let blobs = rng_blobs(2);
        let txs = blobs.iter().map(|(tx, _)| *tx).collect::<Vec<_>>();
        store.insert_all(wrapped_blobs(blobs)).unwrap();

        // Try to get a blob that was never inserted
        let missing_tx = TxHash::random();
        let result = store.get_exact(vec![txs[0], missing_tx]);
        assert!(result.is_err());
    }

    #[test]
    fn disk_data_size_hint() {
        let (store, _dir) = tmp_store();
        assert_eq!(store.data_size_hint(), Some(0));

        let blobs = rng_blobs(2);
        store.insert_all(wrapped_blobs(blobs)).unwrap();
        assert!(store.data_size_hint().unwrap() > 0);
    }

    #[test]
    fn disk_cleanup_stat() {
        let (store, _dir) = tmp_store();

        let blobs = rng_blobs(3);
        let txs = blobs.iter().map(|(tx, _)| *tx).collect::<Vec<_>>();
        store.insert_all(wrapped_blobs(blobs)).unwrap();

        store.delete_all(txs).unwrap();
        let stat = store.cleanup();
        assert_eq!(stat.delete_succeed, 3);
        assert_eq!(stat.delete_failed, 0);
    }

    #[test]
    fn disk_get_blobs_v3_returns_partial_results() {
        let (store, _dir) = tmp_store();

        let (sidecar, versioned_hash, expected) = eip7594_single_blob_sidecar();
        store.insert(TxHash::random(), sidecar.into()).unwrap();

        assert_ne!(versioned_hash, B256::ZERO);

        let request = vec![versioned_hash, B256::ZERO];
        let v2 = store.get_by_versioned_hashes_v2(&request).unwrap();
        assert!(v2.is_none(), "v2 must return null if any requested blob is missing");

        let v3 = store.get_by_versioned_hashes_v3(&request).unwrap();
        assert_eq!(v3, vec![Some(expected), None]);
    }

    #[test]
    fn disk_has_blobs_returns_ordered_availability() {
        let (store, _dir) = tmp_store();

        let (sidecar, versioned_hash, _) = eip7594_single_blob_sidecar();
        store.insert(TxHash::random(), sidecar.into()).unwrap();

        let request = vec![B256::ZERO, versioned_hash, versioned_hash];
        assert_eq!(store.has_versioned_hashes(&request).unwrap(), vec![false, true, true]);
    }

    #[test]
    fn disk_get_blobs_v4_returns_requested_cells() {
        let (store, _dir) = tmp_store();

        let (sidecar, versioned_hash, _) = eip7594_single_blob_sidecar();
        store.insert(TxHash::random(), sidecar.into()).unwrap();

        let cell_mask = BlobCellMask::from_bits((1u128 << 0) | (1u128 << 7));
        let request = vec![versioned_hash, B256::ZERO];

        let v4 = store.get_by_versioned_hashes_v4(&request, cell_mask).unwrap();
        assert_eq!(v4.len(), request.len());
        assert!(v4[1].is_none());

        let cells_and_proofs = v4[0].as_ref().unwrap();
        assert_eq!(cells_and_proofs.blob_cells.len(), 2);
        assert_eq!(cells_and_proofs.proofs.len(), 2);
        assert!(cells_and_proofs.blob_cells.iter().all(Option::is_some));
        assert_eq!(cells_and_proofs.proofs, vec![Some(Bytes48::default()); 2]);
    }

    #[test]
    fn disk_get_blobs_v3_can_fallback_to_disk() {
        let (store, _dir) = tmp_store();

        let (sidecar, versioned_hash, expected) = eip7594_single_blob_sidecar();
        store.insert(TxHash::random(), sidecar.into()).unwrap();
        store.clear_cache();

        let v3 = store.get_by_versioned_hashes_v3(&[versioned_hash]).unwrap();
        assert_eq!(v3, vec![Some(expected)]);
    }

    #[test]
    fn disk_has_blobs_can_fallback_to_disk() {
        let (store, _dir) = tmp_store();

        let (sidecar, versioned_hash, _) = eip7594_single_blob_sidecar();
        store.insert(TxHash::random(), sidecar.into()).unwrap();
        store.clear_cache();

        assert_eq!(store.has_versioned_hashes(&[versioned_hash]).unwrap(), vec![true]);
    }

    #[test]
    fn disk_has_blobs_ignores_stale_index_entries() {
        let (store, _dir) = tmp_store();

        let tx_hash = TxHash::random();
        let (sidecar, versioned_hash, _) = eip7594_single_blob_sidecar();
        store.insert(tx_hash, sidecar.into()).unwrap();
        store.clear_cache();

        store.delete(tx_hash).unwrap();
        store.cleanup();

        assert_eq!(store.has_versioned_hashes(&[versioned_hash]).unwrap(), vec![false]);
    }

    #[test]
    fn disk_get_blobs_v4_can_fallback_to_disk() {
        let (store, _dir) = tmp_store();

        let (sidecar, versioned_hash, _) = eip7594_single_blob_sidecar();
        store.insert(TxHash::random(), sidecar.into()).unwrap();
        store.clear_cache();

        let v4 = store
            .get_by_versioned_hashes_v4(&[versioned_hash], BlobCellMask::from_bits(1u128))
            .unwrap();
        let cells_and_proofs = v4[0].as_ref().unwrap();
        assert_eq!(cells_and_proofs.blob_cells.len(), 1);
        assert_eq!(cells_and_proofs.proofs, vec![Some(Bytes48::default())]);
    }

    #[test]
    fn disk_get_cells_can_fallback_to_disk() {
        let (store, _dir) = tmp_store();

        let tx_hash = TxHash::random();
        let (sidecar, versioned_hash, _) = eip7594_single_blob_sidecar();
        store.insert(tx_hash, sidecar.into()).unwrap();

        let cell_mask = BlobCellMask::from_bits((1u128 << 0) | (1u128 << 7));
        let expected = store
            .get_by_versioned_hashes_v4(&[versioned_hash], cell_mask)
            .unwrap()
            .pop()
            .unwrap()
            .unwrap()
            .blob_cells
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .unwrap();

        store.clear_cache();

        assert_eq!(store.get_cells(tx_hash, cell_mask).unwrap(), Some(expected));
    }

    #[test]
    fn disk_double_cleanup_no_failure() {
        let (store, _dir) = tmp_store();

        let blobs = rng_blobs(5);
        let all_hashes: Vec<_> = blobs.iter().map(|(tx, _)| *tx).collect();
        store.insert_all(wrapped_blobs(blobs)).unwrap();
        store.clear_cache();

        // Schedule blobs for deletion
        store.delete_all(all_hashes.clone()).unwrap();

        // First cleanup: files exist, all should succeed
        let stat1 = store.cleanup();
        assert_eq!(stat1.delete_succeed, 5);
        assert_eq!(stat1.delete_failed, 0);

        // Manually re-enqueue the same hashes to simulate a concurrent cleanup race
        store.inner.txs_to_delete.write().extend(all_hashes);

        // Second cleanup: files already deleted, should still report success (NotFound)
        let stat2 = store.cleanup();
        assert_eq!(stat2.delete_succeed, 5);
        assert_eq!(stat2.delete_failed, 0);
    }
}
