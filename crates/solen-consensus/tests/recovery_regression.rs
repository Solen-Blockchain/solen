//! Regression tests for the 1,822,782 mainnet halt class (SOL-17).
//!
//! These deliberately exercise only public engine APIs that already existed at
//! commit 29d3022, so the same file fails against the old binary/commit and
//! passes against the recovery patch. Each test names the production failure it
//! closes:
//!
//! 1. v2 candidates are invisible to `has_pending_block` → duplicate proposal.
//! 2. sync accepts a block above the finalized checkpoint without 2/3.
//! 3. a higher-priority candidate cannot replace an eager-executed block.
//! 4. a vote for a candidate we do not hold never triggers a fetch.
//! 5. a non-boundary restart loses the real tip header and epoch seed.
//! 6. persisted blocks drop attestations, so finality is lost on restart.

use solen_consensus::engine::{block_hash, ConsensusEngine, EngineConfig};
use solen_consensus::mempool::Mempool;
use solen_consensus::validator::{ValidatorInfo, ValidatorSet};
use solen_crypto::Keypair;
use solen_storage::{MemoryStore, StateStore};
use solen_types::block::BlockHeader;

fn seed(i: u8) -> [u8; 32] {
    [i; 32]
}

fn keypair(i: u8) -> Keypair {
    Keypair::from_seed(&seed(i))
}

fn ids(n: u8) -> Vec<[u8; 32]> {
    (1..=n).map(|i| keypair(i).public_key()).collect()
}

fn validator_set(n: u8) -> ValidatorSet {
    ValidatorSet::new(
        ids(n)
            .into_iter()
            .map(|id| ValidatorInfo::new(id, 5_000_000_000_000))
            .collect(),
    )
}

fn engine_with(n: u8, me: u8, config: EngineConfig, store: MemoryStore) -> ConsensusEngine {
    let mut engine = ConsensusEngine::with_validators(
        config,
        Box::new(store),
        Mempool::new(1000),
        validator_set(n),
    );
    engine.set_signing_keypair(keypair(me));
    engine
}

fn signed_header(
    height: u64,
    proposer_index: u8,
    parent_hash: [u8; 32],
    state_root: [u8; 32],
    timestamp_ms: u64,
) -> BlockHeader {
    let mut header = BlockHeader {
        height,
        epoch: height / 100,
        parent_hash,
        state_root,
        transactions_root: [0u8; 32],
        receipts_root: [0u8; 32],
        proposer: keypair(proposer_index).public_key(),
        timestamp_ms,
        proposer_signature: vec![],
    };
    header.proposer_signature = keypair(proposer_index).sign(&block_hash(&header)).to_vec();
    header
}

/// Copy the engine's persisted keys into a fresh MemoryStore. `MemoryStore`
/// clone is a deep copy, so constructing an engine from a clone and then
/// restarting from the *original* would lose the writes; this snapshots the
/// engine's actual store using only public StateStore APIs.
fn persisted_copy(engine: &ConsensusEngine) -> MemoryStore {
    let mut copy = MemoryStore::new();
    for (k, v) in engine.store().read().unwrap().scan_all().unwrap() {
        copy.put(&k, &v).unwrap();
    }
    copy
}

/// FIX 1 — v2 candidates must count as "pending" so a backup proposer does not
/// produce a second, state-equivalent block at a height that already has one.
#[test]
fn v2_candidate_is_visible_to_pending_guard() {
    let config = EngineConfig {
        validator_id: keypair(1).public_key(),
        fork_choice_v2_height: 1,
        ..Default::default()
    };
    let engine = engine_with(3, 1, config, MemoryStore::new());
    let root = engine.store().read().unwrap().state_root();

    // A valid v2 candidate from another validator at height 1.
    let header = signed_header(1, 2, [0u8; 32], root, 2000);
    assert!(engine.accept_block(&header, &[]));

    assert!(
        engine.has_pending_block(1),
        "a v2 candidate at height+1 must make the main loop's already_pending guard true"
    );
}

/// FIX 2 — a single peer cannot push a signed-but-unquorumed block into `chain`
/// above the last finalized checkpoint.
#[test]
fn unquorumed_sync_block_is_rejected_above_checkpoint() {
    let config = EngineConfig {
        validator_id: keypair(1).public_key(),
        // Default on the patched branch; explicit here so the base comparison
        // isolates the missing quorum gate rather than the flag default.
        authenticate_sync_blocks: true,
        ..Default::default()
    };
    let engine = engine_with(3, 1, config, MemoryStore::new());
    let root = engine.store().read().unwrap().state_root();

    let header = signed_header(1, 2, [0u8; 32], root, 2000);
    let applied = engine.replay_synced_block(&header, &[], vec![]);

    assert!(
        !applied,
        "sync must reject a block above the checkpoint without a 2/3 certificate"
    );
    assert_eq!(
        engine.height(),
        0,
        "rejected sync block must not enter chain"
    );
}

/// FIX 3 — when the designated/higher-priority proposer's block arrives late,
/// an eager-executed local block must be rolled back using its stashed revert
/// and the canonical candidate adopted so all nodes converge.
#[test]
fn higher_priority_candidate_replaces_eager_executed_block() {
    // Make this engine the rank-1 (backup) proposer for height 1, so the
    // rank-0 designated proposer's later block is genuinely higher priority.
    let base_order = validator_set(3).proposer_order_for_height(1, &[0u8; 32]);
    let me_id = base_order[1];
    let target = base_order[0];
    let index_of = |id: [u8; 32]| {
        (1..=3u8)
            .find(|i| keypair(*i).public_key() == id)
            .expect("validator is one of the test keys")
    };
    let me_index = index_of(me_id);
    let target_index = index_of(target);

    let config = EngineConfig {
        validator_id: me_id,
        ..Default::default()
    };
    let engine = engine_with(3, me_index, config, MemoryStore::new());

    let produced = engine.produce_block();
    assert_eq!(produced.header.height, 1);
    assert!(
        engine.has_pending_block(1),
        "producer should hold its own eager-executed pending block"
    );

    // Same parent, same empty-block state root, same timestamp.
    let competitor = signed_header(
        1,
        target_index,
        produced.header.parent_hash,
        produced.header.state_root,
        produced.header.timestamp_ms,
    );
    assert!(
        engine.accept_block(&competitor, &[]),
        "higher-priority candidate must be adopted instead of being refused as already-executed"
    );

    // Finalize the adopted candidate with a full 2/3 certificate (3 of 3).
    let bh = block_hash(&competitor);
    for i in 1..=3u8 {
        engine.accept_attestation(keypair(i).public_key(), 1, bh);
    }

    let finalized = engine
        .get_block(1)
        .expect("adopted candidate should finalize once quorum is reached");
    assert_eq!(
        finalized.header.proposer, target,
        "the canonical higher-priority proposer must win"
    );
}

/// FIX 4 — a vote that references a block we do not hold must request it, so a
/// node can converge on a leader it has not seen.
#[test]
fn vote_for_missing_candidate_requests_the_block() {
    let config = EngineConfig {
        validator_id: keypair(1).public_key(),
        fork_choice_v2_height: 1,
        ..Default::default()
    };
    let engine = engine_with(3, 1, config, MemoryStore::new());

    let unknown = [0xABu8; 32];
    engine.accept_attestation(keypair(2).public_key(), 1, unknown);

    assert_eq!(
        engine.take_dropped_block_height(),
        Some(1),
        "a vote for an unknown candidate must enqueue a targeted sync request"
    );
}

/// FIX 5 — restarting at a non-boundary height must restore the real tip header
/// (not a zeroed placeholder) and the epoch seed, preserving the proposer
/// schedule across the restart.
#[test]
fn restart_preserves_real_tip_header_and_epoch_seed() {
    let config = EngineConfig {
        validator_id: keypair(1).public_key(),
        ..Default::default()
    };
    let store = MemoryStore::new();
    let engine = ConsensusEngine::new(config.clone(), Box::new(store.clone()), Mempool::new(1000));

    // Cross an epoch boundary (100) and land on a non-boundary height (101).
    for _ in 0..101 {
        engine.produce_block();
    }
    assert_eq!(engine.height(), 101);
    let real_header = engine.get_block(101).expect("tip block persisted").header;
    let real_seed = engine.epoch_seed();
    assert_ne!(
        real_seed, [0u8; 32],
        "epoch seed should have advanced at the boundary"
    );
    let persisted = persisted_copy(&engine);
    drop(engine);

    let restarted = ConsensusEngine::new(config, Box::new(persisted), Mempool::new(1000));
    let restored = restarted
        .get_block(101)
        .expect("restarted engine should serve the persisted tip");
    assert_eq!(
        block_hash(&restored.header),
        block_hash(&real_header),
        "restart must not replace the real tip header"
    );
    assert_eq!(
        restarted.epoch_seed(),
        real_seed,
        "restart at a non-boundary height must keep the pre-restart proposer schedule"
    );
}

/// FIX 7 (devnet replay) — reproduce the 1,822,782 failure class on 11
/// in-process validators: two state-equivalent candidates at one height, and a
/// sync path that (on the old binary) pushes both variants into different
/// nodes' chains without quorum, creating a permanent split. On the patched
/// binary the unquorumed sync is rejected and all nodes converge on one hash
/// once a real 2/3 vote exists.
#[test]
fn eleven_validator_replay_rejects_unquorumed_split_and_converges() {
    const N: u8 = 11;
    let engines: Vec<ConsensusEngine> = (1..=N)
        .map(|me| {
            let config = EngineConfig {
                validator_id: keypair(me).public_key(),
                fork_choice_v2_height: 1,
                ..Default::default()
            };
            engine_with(N, me, config, MemoryStore::new())
        })
        .collect();

    // Two state-equivalent blocks at height 1 from different proposers. Each
    // proposer executes the same empty block on its own empty store.
    let a = engines[0].produce_block().header;
    let b = engines[1].produce_block().header;
    assert_eq!(a.state_root, b.state_root);
    assert_eq!(a.parent_hash, b.parent_hash);
    assert_ne!(block_hash(&a), block_hash(&b));

    // Old binary: replay_synced_block accepts both above the checkpoint with no
    // 2/3 proof, so the fleet ends up with two different chain tips.
    for (i, engine) in engines.iter().enumerate() {
        let candidate = if i < 7 { &a } else { &b };
        engine.replay_synced_block(candidate, &[], vec![]);
    }
    assert!(
        engines.iter().all(|e| e.height() == 0),
        "unquorumed sync block must not enter any node's chain"
    );

    // Patched path: candidate A arrives via normal gossip, then a real 2/3
    // vote exists for A. Every node must finalize the same hash.
    let bh = block_hash(&a);
    for engine in &engines {
        assert!(engine.accept_block(&a, &[]));
    }
    for engine in &engines {
        for voter in 1..=8u8 {
            engine.accept_attestation(keypair(voter).public_key(), 1, bh);
        }
    }
    for (i, engine) in engines.iter().enumerate() {
        let tip = engine.get_block(1).unwrap_or_else(|| {
            panic!("validator {i} did not finalize the quorum-backed candidate")
        });
        assert_eq!(
            block_hash(&tip.header),
            bh,
            "validator {i} converged on a different block"
        );
    }
}

/// FIX 6 — finality evidence must survive persistence. The old
/// `SerializableBlock` dropped attestations, so a restarted node could not tell
/// a finalized tip from a sync-adopted one.
#[test]
fn attestations_survive_restart() {
    let config = EngineConfig {
        validator_id: keypair(1).public_key(),
        ..Default::default()
    };
    let store = MemoryStore::new();
    let engine = ConsensusEngine::new(config.clone(), Box::new(store.clone()), Mempool::new(1000));
    engine.produce_block();
    assert!(
        !engine.get_block(1).unwrap().attestations.is_empty(),
        "single-validator finalization records a local attestation"
    );
    let persisted = persisted_copy(&engine);
    drop(engine);

    let restarted = ConsensusEngine::new(config, Box::new(persisted), Mempool::new(1000));
    assert!(
        !restarted.get_block(1).unwrap().attestations.is_empty(),
        "persisted block must retain its attestations across restart"
    );
}
