//! RocksDB-backed persistent state store.
//!
//! Uses a single column family with sorted keys for deterministic iteration.
//! The state root is computed as a BLAKE3 Merkle tree over all key-value pairs,
//! matching the MemoryStore implementation for compatibility.

use std::path::Path;

use rocksdb::{checkpoint::Checkpoint, IteratorMode, Options, WriteBatch, WriteOptions, DB};
use solen_types::Hash;
use tracing::info;

use crate::traits::{StateStore, StorageError};

/// Persistent state store backed by RocksDB.
///
/// The state root is cached to avoid scanning the whole database on every
/// block. The cache is invalidated on any `put` / `delete` / `delete_prefix`
/// and recomputed on the next `state_root()` call. For empty / read-only
/// blocks (the common case on a quiet chain), this turns a full DB scan
/// into a single read of the cached hash.
pub struct RocksStore {
    db: DB,
    cached_root: std::sync::RwLock<Option<Hash>>,
}

impl RocksStore {
    /// Open or create a RocksDB database at the given path.
    pub fn open(path: &Path) -> Result<Self, StorageError> {
        let mut opts = Options::default();
        opts.create_if_missing(true);
        opts.set_compression_type(rocksdb::DBCompressionType::Lz4);

        let db = DB::open(&opts, path).map_err(|e| StorageError::Backend(e.to_string()))?;

        info!(path = %path.display(), "RocksDB opened");

        Ok(Self {
            db,
            cached_root: std::sync::RwLock::new(None),
        })
    }

    fn invalidate_root_cache(&mut self) {
        *self.cached_root.write().unwrap() = None;
    }

    /// Recompute the state root from scratch by iterating the entire DB.
    /// Excludes consensus-only keys (per-validator timing differences would
    /// otherwise look like state divergence).
    fn compute_state_root(&self) -> Hash {
        let mut leaves: Vec<Hash> = Vec::new();

        let iter = self.db.iterator(IteratorMode::Start);
        for item in iter {
            let (k, v) = match item {
                Ok(kv) => kv,
                Err(e) => {
                    // Fail loudly on RocksDB iteration errors. Silent skip would
                    // produce an incomplete merkle root, causing state divergence
                    // between nodes with partial disk corruption.
                    tracing::error!(error = %e, "RocksDB iteration error during state_root — aborting");
                    panic!("RocksDB iteration error in state_root: {e}");
                }
            };
            // Exclude non-execution keys from the state root.
            // Block storage and chain metadata differ across validators
            // based on timing, which would cause false state divergence.
            if k.starts_with(b"block/")
                || k.starts_with(b"__chain_meta__")
                || k.starts_with(b"__chain_id__")
                || k.starts_with(b"__chain_tip__")
                || k.starts_with(b"__epoch_seed__")
                || k.starts_with(b"slash/")
                || k.starts_with(b"source/")
                || k.starts_with(b"__finalized_checkpoint__")
                || k.starts_with(b"__last_attestation__")
                || k.starts_with(crate::traits::EAGER_REVERT_PREFIX)
            {
                continue;
            }
            let mut hasher = blake3::Hasher::new();
            hasher.update(&k);
            hasher.update(&v);
            leaves.push(*hasher.finalize().as_bytes());
        }

        merkle_root(&leaves)
    }

    /// Create a native RocksDB checkpoint (hard-linked, near-instant).
    /// Returns a read-only RocksStore backed by the checkpoint.
    /// The checkpoint directory is cleaned up when the returned store is dropped.
    pub fn checkpoint(&self) -> Result<CheckpointStore, StorageError> {
        // Use an unpredictable, mode-0700 temp directory instead of a guessable
        // path (e.g. /tmp/solen-checkpoint-<pid>-<counter>), which a local user
        // on a shared host could pre-create or symlink to clobber/redirect.
        let parent = tempfile::Builder::new()
            .prefix("solen-checkpoint-")
            .tempdir()
            .map_err(|e| StorageError::Backend(format!("checkpoint tempdir: {e}")))?;
        // create_checkpoint requires the target path NOT to exist yet, so point
        // it at a fresh subdir of the (already-created) unpredictable parent.
        let cp_dir = parent.path().join("cp");

        let cp = Checkpoint::new(&self.db)
            .map_err(|e| StorageError::Backend(format!("checkpoint create: {e}")))?;
        cp.create_checkpoint(&cp_dir)
            .map_err(|e| StorageError::Backend(format!("checkpoint write: {e}")))?;

        let mut opts = Options::default();
        opts.set_compression_type(rocksdb::DBCompressionType::Lz4);
        let db = DB::open_for_read_only(&opts, &cp_dir, false)
            .map_err(|e| StorageError::Backend(format!("checkpoint open: {e}")))?;

        // Hand the temp dir's lifetime to the store; CheckpointStore::drop
        // removes it (keep() disables tempfile's own auto-cleanup so there's
        // exactly one owner).
        let dir = parent.keep();
        info!(path = %dir.display(), "RocksDB checkpoint created");

        Ok(CheckpointStore { db, dir })
    }
}

/// A read-only RocksDB checkpoint that cleans up on drop.
pub struct CheckpointStore {
    db: DB,
    dir: std::path::PathBuf,
}

impl Drop for CheckpointStore {
    fn drop(&mut self) {
        // Close DB first (happens implicitly), then remove dir.
        let dir = self.dir.clone();
        // DB must be dropped before we can remove the directory.
        // Since drop order in a struct is field order, db drops first.
        let _ = std::fs::remove_dir_all(&dir);
    }
}

impl StateStore for CheckpointStore {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StorageError> {
        self.db
            .get(key)
            .map_err(|e| StorageError::Backend(e.to_string()))
    }

    fn put(&mut self, _key: &[u8], _value: &[u8]) -> Result<(), StorageError> {
        Err(StorageError::Backend("checkpoint is read-only".into()))
    }

    fn delete(&mut self, _key: &[u8]) -> Result<(), StorageError> {
        Err(StorageError::Backend("checkpoint is read-only".into()))
    }

    fn state_root(&self) -> Hash {
        let mut leaves: Vec<Hash> = Vec::new();
        for item in self.db.iterator(IteratorMode::Start) {
            let (k, v) = match item {
                Ok(kv) => kv,
                Err(_) => continue, // Skip corrupted entries.
            };
            if k.starts_with(b"block/")
                || k.starts_with(b"__chain_meta__")
                || k.starts_with(b"__chain_id__")
                || k.starts_with(b"__chain_tip__")
                || k.starts_with(b"__epoch_seed__")
                || k.starts_with(b"slash/")
                || k.starts_with(b"source/")
                || k.starts_with(b"__finalized_checkpoint__")
                || k.starts_with(b"__last_attestation__")
                || k.starts_with(crate::traits::EAGER_REVERT_PREFIX)
            {
                continue;
            }
            let mut hasher = blake3::Hasher::new();
            hasher.update(&k);
            hasher.update(&v);
            leaves.push(*hasher.finalize().as_bytes());
        }
        merkle_root(&leaves)
    }

    fn snapshot(&self) -> Box<dyn StateStore> {
        // Checkpoint of a checkpoint — just copy to memory.
        let mut mem = crate::memory::MemoryStore::new();
        for item in self.db.iterator(IteratorMode::Start) {
            match item {
                Ok((k, v)) => {
                    let _ = mem.put(&k, &v);
                }
                Err(e) => {
                    tracing::error!(error = %e, "RocksDB iteration error in checkpoint snapshot — skipping entry");
                }
            }
        }
        Box::new(mem)
    }

    fn len(&self) -> usize {
        self.db.iterator(IteratorMode::Start).count()
    }

    fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StorageError> {
        Ok(self
            .db
            .prefix_iterator(prefix)
            .filter_map(|item| item.ok())
            .take_while(|(k, _)| k.starts_with(prefix))
            .map(|(k, v)| (k.to_vec(), v.to_vec()))
            .collect())
    }

    fn scan_all(&self) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StorageError> {
        Ok(self
            .db
            .iterator(IteratorMode::Start)
            .filter_map(|item| item.ok())
            .map(|(k, v)| (k.to_vec(), v.to_vec()))
            .collect())
    }
}

impl StateStore for RocksStore {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StorageError> {
        self.db
            .get(key)
            .map_err(|e| StorageError::Backend(e.to_string()))
    }

    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), StorageError> {
        // Invalidate root cache before the write so a concurrent reader
        // never observes a stale cached root paired with a fresh value.
        // Non-execution keys could be excluded from invalidation as a future
        // optimization, but they're rare on the hot path.
        self.invalidate_root_cache();
        self.db
            .put(key, value)
            .map_err(|e| StorageError::Backend(e.to_string()))
    }

    fn delete(&mut self, key: &[u8]) -> Result<(), StorageError> {
        self.invalidate_root_cache();
        self.db
            .delete(key)
            .map_err(|e| StorageError::Backend(e.to_string()))
    }

    fn state_root(&self) -> Hash {
        // Fast path: cache hit (no put/delete since last computation).
        // Empty blocks and read-only contract calls hit this branch and
        // skip the full DB iteration — the dominant per-block CPU cost.
        if let Some(root) = *self.cached_root.read().unwrap() {
            return root;
        }
        let root = self.compute_state_root();
        *self.cached_root.write().unwrap() = Some(root);
        root
    }

    fn commit_root(&mut self) {
        // Make sure the cache is populated so the next state_root() call
        // (e.g. from RPC or the next block's executor) is free.
        let cache = self.cached_root.write().unwrap();
        if cache.is_none() {
            // Drop the lock before computing — compute is expensive and
            // doesn't need the lock held.
            drop(cache);
            let root = self.compute_state_root();
            *self.cached_root.write().unwrap() = Some(root);
        }
    }

    fn apply_batch_atomic(
        &mut self,
        changes: &std::collections::HashMap<Vec<u8>, Option<Vec<u8>>>,
        sync: bool,
    ) -> Result<(), StorageError> {
        if changes.is_empty() {
            return Ok(());
        }
        self.invalidate_root_cache();
        // One WriteBatch = one atomic unit in the WAL: on crash, RocksDB
        // recovers either all of these writes or none, never a partial block.
        let mut batch = WriteBatch::default();
        for (k, v) in changes {
            match v {
                Some(val) => batch.put(k, val),
                None => batch.delete(k),
            }
        }
        // sync=true fsyncs the WAL before returning, so an acknowledged block
        // survives power loss.
        let mut opts = WriteOptions::default();
        opts.set_sync(sync);
        self.db
            .write_opt(batch, &opts)
            .map_err(|e| StorageError::Backend(e.to_string()))
    }

    fn create_checkpoint_at(&self, dir: &Path) -> Result<(), StorageError> {
        // Hard-linked, near-instant, restart-surviving checkpoint at a stable path.
        let cp = Checkpoint::new(&self.db)
            .map_err(|e| StorageError::Backend(format!("checkpoint create: {e}")))?;
        cp.create_checkpoint(dir)
            .map_err(|e| StorageError::Backend(format!("checkpoint write: {e}")))?;
        info!(path = %dir.display(), "RocksDB persistent checkpoint created");
        Ok(())
    }

    fn restore_from_checkpoint(&mut self, dir: &Path) -> Result<(), StorageError> {
        // Open the checkpoint read-only and stream its contents into this store,
        // wholesale-replacing current state. Used by the local fork-recovery path.
        let mut opts = Options::default();
        opts.set_compression_type(rocksdb::DBCompressionType::Lz4);
        let src = DB::open_for_read_only(&opts, dir, false)
            .map_err(|e| StorageError::Backend(format!("checkpoint open: {e}")))?;

        self.clear()?;
        let mut batch = WriteBatch::default();
        let mut n = 0u64;
        for item in src.iterator(IteratorMode::Start) {
            let (k, v) = item.map_err(|e| StorageError::Backend(e.to_string()))?;
            batch.put(&k, &v);
            n += 1;
            if batch.len() >= 10_000 {
                self.db
                    .write(std::mem::take(&mut batch))
                    .map_err(|e| StorageError::Backend(e.to_string()))?;
            }
        }
        self.db
            .write(batch)
            .map_err(|e| StorageError::Backend(e.to_string()))?;
        self.invalidate_root_cache();
        info!(path = %dir.display(), entries = n, "restored state from local RocksDB checkpoint");
        Ok(())
    }

    fn snapshot(&self) -> Box<dyn StateStore> {
        // Use native RocksDB checkpoint (instant, hard-linked, read-only).
        if let Ok(cp) = self.checkpoint() {
            return Box::new(cp);
        }

        // Fallback: copy to memory.
        let mut mem = crate::memory::MemoryStore::new();
        let iter = self.db.iterator(IteratorMode::Start);
        for item in iter {
            match item {
                Ok((k, v)) => {
                    let _ = mem.put(&k, &v);
                }
                Err(e) => {
                    tracing::error!(error = %e, "RocksDB iteration error in snapshot fallback — skipping entry");
                }
            }
        }
        Box::new(mem)
    }

    fn len(&self) -> usize {
        self.db.iterator(IteratorMode::Start).count()
    }

    fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StorageError> {
        Ok(self
            .db
            .prefix_iterator(prefix)
            .filter_map(|item| item.ok())
            .take_while(|(k, _)| k.starts_with(prefix))
            .map(|(k, v)| (k.to_vec(), v.to_vec()))
            .collect())
    }

    fn scan_all(&self) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StorageError> {
        Ok(self
            .db
            .iterator(IteratorMode::Start)
            .filter_map(|item| item.ok())
            .map(|(k, v)| (k.to_vec(), v.to_vec()))
            .collect())
    }

    fn delete_prefix(&mut self, prefix: &[u8]) -> Result<usize, StorageError> {
        let keys_to_delete: Vec<Vec<u8>> = self
            .db
            .prefix_iterator(prefix)
            .filter_map(|item| item.ok())
            .take_while(|(k, _)| k.starts_with(prefix))
            .map(|(k, _)| k.to_vec())
            .collect();

        let count = keys_to_delete.len();
        if count > 0 {
            self.invalidate_root_cache();
        }
        for key in keys_to_delete {
            self.db
                .delete(&key)
                .map_err(|e| StorageError::Backend(e.to_string()))?;
        }

        Ok(count)
    }
}

/// Iterative Merkle root — MUST match MemoryStore's algorithm exactly.
/// Pairwise bottom-up hashing with odd-leaf promotion.
fn merkle_root(leaves: &[Hash]) -> Hash {
    if leaves.is_empty() {
        return [0u8; 32];
    }
    if leaves.len() == 1 {
        return leaves[0];
    }

    let mut current: Vec<Hash> = leaves.to_vec();
    while current.len() > 1 {
        let mut next = Vec::with_capacity((current.len() + 1) / 2);
        let mut i = 0;
        while i + 1 < current.len() {
            let mut hasher = blake3::Hasher::new();
            hasher.update(&current[i]);
            hasher.update(&current[i + 1]);
            next.push(*hasher.finalize().as_bytes());
            i += 2;
        }
        if i < current.len() {
            next.push(current[i]); // Odd leaf promoted.
        }
        current = next;
    }

    current[0]
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn temp_store() -> (RocksStore, TempDir) {
        let dir = TempDir::new().unwrap();
        let store = RocksStore::open(dir.path()).unwrap();
        (store, dir)
    }

    #[test]
    fn put_get_delete() {
        let (mut store, _dir) = temp_store();
        store.put(b"key1", b"val1").unwrap();
        assert_eq!(store.get(b"key1").unwrap(), Some(b"val1".to_vec()));

        store.delete(b"key1").unwrap();
        assert_eq!(store.get(b"key1").unwrap(), None);
    }

    #[test]
    fn checkpoint_create_and_restore_roundtrip() {
        let (mut store, _dir) = temp_store();
        for i in 0u32..50 {
            store.put(&i.to_le_bytes(), &(i * 7).to_le_bytes()).unwrap();
        }
        let root_at_checkpoint = store.state_root();

        // Create a persistent checkpoint at a fresh path.
        let ckpt_parent = TempDir::new().unwrap();
        let ckpt_dir = ckpt_parent.path().join("db"); // must not pre-exist
        store.create_checkpoint_at(&ckpt_dir).unwrap();

        // Diverge the live store after the checkpoint.
        for i in 50u32..80 {
            store.put(&i.to_le_bytes(), &(i * 7).to_le_bytes()).unwrap();
        }
        store.delete(&0u32.to_le_bytes()).unwrap();
        assert_ne!(store.state_root(), root_at_checkpoint);

        // Restore wholesale from the checkpoint — divergence is undone.
        store.restore_from_checkpoint(&ckpt_dir).unwrap();
        assert_eq!(store.state_root(), root_at_checkpoint, "root restored");
        assert_eq!(
            store.get(&0u32.to_le_bytes()).unwrap(),
            Some(0u32.to_le_bytes().to_vec())
        );
        assert_eq!(
            store.get(&49u32.to_le_bytes()).unwrap(),
            Some((49u32 * 7).to_le_bytes().to_vec())
        );
        // Keys created after the checkpoint are gone.
        assert_eq!(store.get(&60u32.to_le_bytes()).unwrap(), None);
    }

    #[test]
    fn state_root_matches_memory_store() {
        let (mut rocks, _dir) = temp_store();
        let mut mem = crate::memory::MemoryStore::new();

        rocks.put(b"a", b"1").unwrap();
        rocks.put(b"b", b"2").unwrap();
        mem.put(b"a", b"1").unwrap();
        mem.put(b"b", b"2").unwrap();

        assert_eq!(rocks.state_root(), mem.state_root());
    }

    #[test]
    fn persistence_across_reopen() {
        let dir = TempDir::new().unwrap();

        {
            let mut store = RocksStore::open(dir.path()).unwrap();
            store.put(b"persist", b"value").unwrap();
        }

        {
            let store = RocksStore::open(dir.path()).unwrap();
            assert_eq!(store.get(b"persist").unwrap(), Some(b"value".to_vec()));
        }
    }

    #[test]
    fn snapshot_is_independent() {
        let (mut store, _dir) = temp_store();
        store.put(b"k", b"v").unwrap();
        let snap = store.snapshot();

        store.put(b"k", b"changed").unwrap();

        assert_eq!(snap.get(b"k").unwrap(), Some(b"v".to_vec()));
        assert_eq!(store.get(b"k").unwrap(), Some(b"changed".to_vec()));
    }

    #[test]
    fn apply_batch_atomic_matches_individual_writes() {
        // One atomic batch (puts + deletes) must yield the same final state and
        // the same state root as applying the changes one at a time.
        let (mut batched, _d1) = temp_store();
        let (mut direct, _d2) = temp_store();
        for (k, v) in [(b"a".as_ref(), b"1".as_ref()), (b"b", b"2"), (b"c", b"3")] {
            batched.put(k, v).unwrap();
            direct.put(k, v).unwrap();
        }

        direct.put(b"b", b"22").unwrap();
        direct.delete(b"c").unwrap();
        direct.put(b"d", b"4").unwrap();

        let mut changes = std::collections::HashMap::new();
        changes.insert(b"b".to_vec(), Some(b"22".to_vec()));
        changes.insert(b"c".to_vec(), None);
        changes.insert(b"d".to_vec(), Some(b"4".to_vec()));
        batched.apply_batch_atomic(&changes, false).unwrap();

        assert_eq!(batched.get(b"b").unwrap(), Some(b"22".to_vec()));
        assert_eq!(batched.get(b"c").unwrap(), None);
        assert_eq!(batched.get(b"d").unwrap(), Some(b"4".to_vec()));
        assert_eq!(batched.state_root(), direct.state_root());
    }

    #[test]
    fn apply_batch_atomic_persists_across_reopen() {
        let dir = TempDir::new().unwrap();
        {
            let mut store = RocksStore::open(dir.path()).unwrap();
            let mut changes = std::collections::HashMap::new();
            changes.insert(b"x".to_vec(), Some(b"1".to_vec()));
            changes.insert(b"y".to_vec(), Some(b"2".to_vec()));
            store.apply_batch_atomic(&changes, true).unwrap();
        }
        {
            let store = RocksStore::open(dir.path()).unwrap();
            assert_eq!(store.get(b"x").unwrap(), Some(b"1".to_vec()));
            assert_eq!(store.get(b"y").unwrap(), Some(b"2".to_vec()));
        }
    }
}
