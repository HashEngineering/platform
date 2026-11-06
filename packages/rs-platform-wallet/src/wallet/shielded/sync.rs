//! Shielded note synchronization with scan-based spend detection.
//!
//! The heavy lifting lives in three free functions that take a
//! flat `&[(SubwalletId, AccountViewingKeys)]` slice and drive a
//! single network-wide SDK fetch per pass:
//! - [`sync_notes_across`] — fetches encrypted notes once,
//!   trial-decrypts against the union of every subwallet's IVK,
//!   appends commitments to the shared tree exactly once per
//!   position with `marked = any subwallet decrypted it`, saves
//!   decrypted notes scoped per-`SubwalletId`, AND performs
//!   scan-based spend detection: every scanned action's
//!   `nullifier` (the nullifier of the note that action spent) is
//!   replayed against each subwallet's store via `mark_spent`, so
//!   spends ride the same note-scan watermark with no separate
//!   nullifier-sync round-trip. A scanned action that spends an
//!   input of a spend the wallet saved unconfirmed, and is not that
//!   spend's own action, fails the spend and frees its other notes
//!   (`SavedSpendInput`).
//! - [`balances_across`] — pure unspent-balance read against
//!   the shared store.
//!
//! [`NetworkShieldedCoordinator::sync`] drives both in
//! sequence against the union of every registered subwallet.
//! Per-wallet `PlatformWallet` shielded methods read from the
//! same store via the coordinator handle they're handed at
//! call time (post-Phase-4d.3 — no more `ShieldedWallet`
//! wrapper).
//!
//! [`NetworkShieldedCoordinator::sync`]:
//!     super::coordinator::NetworkShieldedCoordinator::sync

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use dash_sdk::platform::shielded::notes_sync::types::ShieldedChunkBatch;
use dash_sdk::platform::shielded::{
    sync_shielded_notes_stream, try_decrypt_note, try_recover_outgoing_note,
};
use dpp::serialization::PlatformDeserializableTrusted;
use dpp::state_transition::StateTransition;
use futures::{Stream, StreamExt};
use grovedb_commitment_tree::{ExtractedNoteCommitment, Note as OrchardNote, PaymentAddress};
use tokio::sync::{RwLock, RwLockWriteGuard};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::activity::ShieldedActivityStatus;
use super::activity_recorder::with_status;
use super::keys::AccountViewingKeys;
use super::operations::shielded_actions;
use super::store::{PendingRedrive, ShieldedNote, ShieldedStore, SubwalletId};
use super::tips::is_shielded_identity_account;
use crate::changeset::ShieldedChangeSet;
use crate::error::PlatformWalletError;
use crate::wallet::platform_wallet::WalletId;

/// On-chain MMR chunk size for the shielded notes tree — must stay
/// in lock-step with `SHIELDED_NOTES_CHUNK_POWER` in
/// `rs-drive/src/drive/shielded/paths.rs` (`1 << 11 = 2048`).
/// `start_index` aligns to this regardless of how many chunks one
/// query spans; multi-chunk fetches still have to begin on a chunk
/// boundary because that's what the server-side range proof
/// bisects against. Hardcoded rather than imported because
/// `rs-platform-wallet` doesn't depend on `drive` directly — bump
/// here and there together if the chunk power ever changes.
pub(super) const CHUNK_SIZE: u64 = 2048;

/// In-flight chunk fetches per note-sync stream; tests mock this many chunks.
const MAX_CONCURRENT_CHUNK_FETCHES: usize = 16;

/// Stream batches one foreign-key scan ATTEMPT may consume before pausing
/// with the retryable
/// [`PlatformWalletError::ShieldedForeignScanBudgetExhausted`].
///
/// The bound that closes dashpay/platform#4306: a syntactically valid but
/// never-funded invitation key can otherwise drive a genesis-to-tip scan —
/// "no note yet" and "note further ahead" are indistinguishable mid-stream —
/// so a hostile link costs an unbounded trial-decryption walk per attempt.
/// With the budget, each attempt costs at most `FOREIGN_SCAN_BATCH_BUDGET`
/// batches (a batch is at least one 2048-note MMR chunk, so ≥ ~260k trial
/// decryptions — generously past any realistic honest claim) and progress is
/// checkpointed, so attempts COMPOUND instead of restarting: a genuinely
/// deep note is still reached across retries, while the hostile case pays
/// bounded work per attempt no matter what the link claims.
///
/// The invite's birth-height hint cannot replace this: heights don't map to
/// tree positions here (see [`scan_notes_for_foreign_key`]) — and the hint
/// arrives in the attacker-controlled link anyway.
pub(crate) const FOREIGN_SCAN_BATCH_BUDGET: u64 = 128;

/// Result of one note-sync pass.
#[derive(Debug, Clone, Default)]
pub struct SyncNotesResult {
    /// Per-account count of new notes discovered in this pass.
    pub new_notes_per_account: BTreeMap<u32, usize>,
    /// Number of **new** positions scanned this pass — i.e.
    /// commitments at positions `>= already_have` that the SDK
    /// returned. Re-scanned positions (the partial-chunk
    /// re-fetch that Platform's chunked sync semantics force on
    /// every pass while the buffer chunk is mutable) are
    /// excluded so the cumulative counter the host displays
    /// reflects "new work seen", not wire-level fetch volume.
    pub total_scanned: u64,
}

impl SyncNotesResult {
    /// Total new notes across every account.
    pub fn total_new_notes(&self) -> usize {
        self.new_notes_per_account.values().sum()
    }
}

/// Summary of a full sync (notes + nullifiers + balances).
#[derive(Debug, Clone, Default)]
pub struct ShieldedSyncSummary {
    /// Note-sync result.
    pub notes_result: SyncNotesResult,
    /// Per-account count of notes newly detected as spent.
    pub newly_spent_per_account: BTreeMap<u32, usize>,
    /// Per-account unspent balance after sync.
    pub balances: BTreeMap<u32, u64>,
    /// True when the pass was short-circuited by the
    /// caught-up cooldown (see [`super::CAUGHT_UP_COOLDOWN`]) —
    /// no SDK fetch, no trial-decrypt, no nullifier scan. The
    /// `balances` field is still populated from local state so
    /// hosts can keep balance displays current, but counters /
    /// last-sync timestamps should treat this as a no-op
    /// distinct from a genuine "ran and found nothing" pass.
    /// `false` for any pass that actually walked Platform.
    pub is_cooldown_skip: bool,
}

impl ShieldedSyncSummary {
    /// Sum of unspent balances across accounts, rejecting an unrepresentable
    /// wallet total even when every individual account balance fits in `u64`.
    pub fn balance_total(&self) -> Result<u64, PlatformWalletError> {
        checked_balance_sum(self.balances.values())
    }

    /// Sum of unspent balances across the ordinary accounts, the ones a send
    /// from the wallet's ordinary accounts can spend. Identity accounts
    /// ([`is_shielded_identity_account`]) are bound and scanned with the
    /// wallet but are left out. Rejects an unrepresentable total as
    /// [`Self::balance_total`] does.
    pub fn ordinary_balance_total(&self) -> Result<u64, PlatformWalletError> {
        checked_balance_sum(
            self.balances
                .iter()
                .filter(|(account, _)| !is_shielded_identity_account(**account))
                .map(|(_, balance)| balance),
        )
    }

    /// Sum of newly-spent counts across accounts.
    pub fn total_newly_spent(&self) -> usize {
        self.newly_spent_per_account.values().sum()
    }
}

/// Sum of `balances`, rejecting a total that does not fit in `u64`.
fn checked_balance_sum<'a>(
    mut balances: impl Iterator<Item = &'a u64>,
) -> Result<u64, PlatformWalletError> {
    balances.try_fold(0u64, |total, balance| {
        total.checked_add(*balance).ok_or_else(|| {
            PlatformWalletError::ShieldedStoreError(
                "wallet-wide shielded balance exceeds u64".to_string(),
            )
        })
    })
}

/// Result of a multi-subwallet note-sync pass.
///
/// Produced by [`sync_notes_across`] and consumed by the
/// coordinator's [`NetworkShieldedCoordinator::sync`] flow.
///
/// `total_scanned` is a property of the **network fetch**, not of
/// any individual subwallet — every subwallet on the network
/// sees the same set of new positions in the same order, so
/// surfacing per-subwallet `total_scanned` would just duplicate
/// the same number `N` times.
///
/// [`NetworkShieldedCoordinator::sync`]:
///     super::coordinator::NetworkShieldedCoordinator::sync
#[derive(Debug, Clone, Default)]
pub struct MultiSyncNotesResult {
    /// Per-subwallet count of new notes discovered in this pass.
    pub per_subwallet_new_notes: BTreeMap<SubwalletId, usize>,
    /// Per-subwallet count of notes newly detected as spent in this
    /// pass via scan-based nullifier matching (each scanned action's
    /// `nullifier` replayed against the per-subwallet store). Replaces
    /// the count the removed dedicated nullifier-sync pass produced.
    pub per_subwallet_newly_spent: BTreeMap<SubwalletId, usize>,
    /// Wire-level scan volume this pass — encrypted notes pulled from
    /// Platform (decrypted + skipped), computed as `(aligned_start +
    /// total_notes_scanned).saturating_sub(already_have)`. This is the
    /// host-visible "Scanned" counter and is deliberately NOT the count
    /// of newly-appended tree positions (the tree_size append gate makes
    /// the two diverge on re-fetch). See
    /// [`SyncNotesResult::total_scanned`] for the rationale.
    pub total_scanned: u64,
    /// Accumulated persistence changeset spanning every touched
    /// subwallet. The caller decides whether to queue it on the
    /// shared `WalletPersister`.
    pub changeset: ShieldedChangeSet,
    /// The highest proved height this pass's scan covers: every action
    /// appended at or below it, and so every nullifier spent there, was
    /// scanned, by this pass or an earlier one, and replayed against the
    /// notes. It is the height of a batch in the run scanned without a gap
    /// from the pass's start whose proof, and every proof read before it,
    /// shows the commitment tree ending within that run (the batch's
    /// `total_count` is the highest seen). `None` when no batch shows that:
    /// a proof of a longer tree than the run reached.
    pub covered_height: Option<u64>,
}

impl MultiSyncNotesResult {
    /// Total new notes across every subwallet.
    pub fn total_new_notes(&self) -> usize {
        self.per_subwallet_new_notes.values().sum()
    }

    /// Split out the per-account map for `wallet_id`. Useful for
    /// callers that want to feed a single wallet's slice back into
    /// the legacy per-wallet [`SyncNotesResult`] shape.
    pub fn per_account_for(
        &self,
        wallet_id: crate::wallet::platform_wallet::WalletId,
    ) -> BTreeMap<u32, usize> {
        self.per_subwallet_new_notes
            .iter()
            .filter(|(id, _)| id.wallet_id == wallet_id)
            .map(|(id, &c)| (id.account_index, c))
            .collect()
    }
}

/// Generations a sync pass re-checks under the store write guard before each
/// write, since it no longer holds that lock across its download.
///
/// Lifecycle operations that conflict with an in-flight pass (wallet removal,
/// a re-bind that drops or re-keys accounts, a host snapshot restore, Clear)
/// bump a generation under the same guard, so either the pass's write lands
/// first or the pass sees the bump and returns
/// [`NoteSyncOutcome::Superseded`] without writing. Wallet changes bump only
/// that wallet, so binding one wallet doesn't abandon a pass over others;
/// Clear bumps the tree generation, which every pass depends on.
///
/// A pass must [`watch`](Self::watch) before it snapshots the account
/// registry, because lifecycle operations change the registry before they
/// bump. Clear resets the store before clearing the registry, so it bumps
/// both before the reset and after.
#[derive(Debug, Default)]
pub(crate) struct StoreEpoch(std::sync::Mutex<Generations>);

#[derive(Debug, Default, Clone)]
struct Generations {
    tree: u64,
    wallets: BTreeMap<WalletId, u64>,
    purges: BTreeMap<SubwalletId, u64>,
}

impl Generations {
    fn wallet(&self, wallet_id: &WalletId) -> u64 {
        self.wallets.get(wallet_id).copied().unwrap_or(0)
    }

    fn purges(&self, id: &SubwalletId) -> u64 {
        self.purges.get(id).copied().unwrap_or(0)
    }
}

impl StoreEpoch {
    fn lock(&self) -> std::sync::MutexGuard<'_, Generations> {
        // A plain counter map can't be left half-updated; recover from a
        // poisoning panic elsewhere rather than wedging every sync.
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Record the current generations for a sync pass about to snapshot
    /// the registry and the store.
    pub(crate) fn watch(&self) -> EpochWatch<'_> {
        EpochWatch {
            epoch: self,
            observed: self.lock().clone(),
        }
    }

    /// Invalidate in-flight passes that scan any of `wallet_id`'s
    /// subwallets. Call while still holding the write guard of the
    /// mutation that invalidates them.
    pub(crate) fn bump_wallet<S: ShieldedStore>(
        &self,
        _store_write_guard: &mut RwLockWriteGuard<'_, S>,
        wallet_id: WalletId,
    ) {
        *self.lock().wallets.entry(wallet_id).or_default() += 1;
    }

    /// Record that `ids`' store state was purged, so a pass that committed
    /// before the purge doesn't queue that state to the host afterwards (see
    /// [`EpochWatch::state_kept`]). Call while still holding the write guard
    /// of the purge.
    pub(crate) fn bump_purged<S: ShieldedStore>(
        &self,
        _store_write_guard: &mut RwLockWriteGuard<'_, S>,
        ids: impl IntoIterator<Item = SubwalletId>,
    ) {
        let mut generations = self.lock();
        for id in ids {
            *generations.purges.entry(id).or_default() += 1;
        }
    }

    /// Invalidate every in-flight pass (the shared tree itself changed).
    /// Call while still holding the write guard of the mutation that
    /// invalidates them.
    ///
    /// Also drops the per-wallet and per-subwallet generations, so they
    /// hold only what changed since the last Clear: every watch taken
    /// before this bump fails on the tree generation anyway, so none of
    /// them needs the old counters, and a counter restarting at 0 can't
    /// make an older watch look current.
    pub(crate) fn bump_all<S: ShieldedStore>(
        &self,
        _store_write_guard: &mut RwLockWriteGuard<'_, S>,
    ) {
        let mut generations = self.lock();
        generations.tree += 1;
        generations.wallets.clear();
        generations.purges.clear();
    }
}

/// The [`StoreEpoch`] generations a sync pass observed before snapshotting.
#[derive(Debug)]
pub(crate) struct EpochWatch<'a> {
    epoch: &'a StoreEpoch,
    observed: Generations,
}

impl EpochWatch<'_> {
    /// Whether nothing the pass over `subwallets` depends on has been
    /// bumped since [`StoreEpoch::watch`].
    pub(super) fn still_current(&self, subwallets: &[(SubwalletId, AccountViewingKeys)]) -> bool {
        let now = self.epoch.lock();
        now.tree == self.observed.tree
            && subwallets
                .iter()
                .all(|(id, _)| now.wallet(&id.wallet_id) == self.observed.wallet(&id.wallet_id))
    }

    /// Whether `id`'s store state is still the one the pass committed to:
    /// neither purged nor touched by a Clear (even a failed one, which may
    /// have reset part of the store) since [`StoreEpoch::watch`].
    pub(super) fn state_kept(&self, id: &SubwalletId) -> bool {
        let now = self.epoch.lock();
        now.tree == self.observed.tree && now.purges(id) == self.observed.purges(id)
    }
}

/// Outcome of one [`sync_notes_across`] attempt.
#[derive(Debug)]
pub(super) enum NoteSyncOutcome {
    /// The pass committed; carries its result.
    Completed(MultiSyncNotesResult),
    /// A concurrent store mutation (see [`StoreEpoch`]) invalidated the
    /// pass's snapshot mid-download. Nothing but already-appended tree
    /// leaves was written — no checkpoint, notes, spends or watermarks —
    /// which is the same state an interrupted pass leaves behind: the next
    /// pass re-fetches from the unchanged watermarks, gate-skips those
    /// leaves, and checkpoints them on commit even if it appends nothing
    /// new itself. The caller should retry from a fresh registry snapshot.
    Superseded,
    /// `cancel` fired before the stream ended. Nothing is published but the
    /// tree leaves already appended — no notes, spent marks or watermarks —
    /// and those are checkpointed only if the store is free and the
    /// snapshot still current; otherwise the next completed pass
    /// checkpoints them. Takes precedence over [`Self::Superseded`]: both
    /// write nothing, and a stopped pass must not be retried. A consumed prefix is not a complete scan — a receipt in
    /// it may already be spent by an action in a chunk it never reached,
    /// and the ledger can't hold such a note without offering it for
    /// selection. The next pass re-walks from the last completed watermark
    /// and gate-skips the appended leaves, so a stop costs only the
    /// download and decryption of the chunks it had consumed.
    Cancelled,
    /// It met a gap between two fetched ranges and published nothing, as a
    /// cancelled pass does. The pool holds notes this pass did not read, so
    /// the pass is not a completed one and the next must not be skipped as
    /// caught up. See the gap note on [`sync_notes_across`].
    StoppedAtGap,
}

impl NoteSyncOutcome {
    /// The result of a pass that committed.
    #[cfg(test)]
    pub(super) fn finished(self) -> MultiSyncNotesResult {
        match self {
            NoteSyncOutcome::Completed(result) => result,
            other => panic!("the pass did not complete: {other:?}"),
        }
    }
}

/// Leaves appended per store write-lock acquisition. Each file-store append
/// is its own SQLite transaction (~0.1 ms), and a streamed batch carries up
/// to several MMR chunks (thousands of leaves), so appending a whole batch
/// under one hold would still park a waiting send for hundreds of
/// milliseconds during catch-up. Slicing bounds the hold to a few tens of
/// milliseconds; the per-slice cost (one lock round trip plus one
/// `tree_size` read) is negligible next to the appends.
const APPEND_SLICE: usize = 256;

/// Single-fetch, multi-IVK trial-decrypt across an arbitrary set
/// of registered subwallets — the Phase 2b primitive that
/// collapses N per-wallet SDK calls into one.
///
/// The first subwallet's IVK drives the SDK call; the SDK's
/// `result.all_notes` is then locally trial-decrypted against
/// every other subwallet's IVK. Commitments are appended to the
/// shared tree exactly once per global position with `marked =
/// (any subwallet decrypted this position)` — so accounts that
/// belong to different wallets but share the same network all
/// see their notes' authentication paths retained.
///
/// `subwallets` must be non-empty; otherwise the function
/// returns an empty result without contacting Platform.
///
/// Privilege boundary: only the viewing-key half is required
/// (FVK for nullifier derivation, IVK for trial decryption).
/// No `SpendAuthorizingKey` is needed by sync — the spend
/// surface re-attaches it at call time.
///
/// # Locking
///
/// The store write lock is never held across a network await. Each
/// streamed batch is parsed and trial-decrypted with no lock held; its new
/// commitments are then appended in [`APPEND_SLICE`]-sized write-lock
/// holds, and everything else the pass produces — the checkpoint, notes,
/// outgoing notes, scan-detected spends and watermarks — is committed in a
/// single write-lock hold after the stream ends, so readers still observe
/// those atomically per pass. Every acquisition first checks
/// [`snapshot_still_current`] and returns [`NoteSyncOutcome::Superseded`]
/// if anything moved. `epoch` must have been watched before the registry
/// was snapshotted into `subwallets`.
///
/// Appends that land between acquisitions are invisible to spends: the
/// spend path only witnesses against checkpoints, and shardtree computes a
/// checkpoint-depth witness as of that checkpoint's position, so leaves
/// appended after the last checkpoint change no witness or anchor until
/// this pass checkpoints them together with the notes they belong to.
///
/// # Cancellation
///
/// `cancel` is observed before the scan starts, while waiting for the
/// pre-scan read and for each append slice's write lock, and between
/// batches; a stop returns [`NoteSyncOutcome::Cancelled`]. It is a clean
/// early stop, not an error. Once the stream has ended, `cancel` no longer
/// interrupts the commit's wait for the write lock, and the snapshot check
/// after that wait still runs: a complete scan is not cancelled, but it can
/// still return [`NoteSyncOutcome::Superseded`].
///
/// # A gap between ranges
///
/// Ranges are fetched concurrently, each proved at its own height, so one
/// answered a block earlier can end short of the next one's start while the
/// next holds notes. The positions between them were never read. The pass
/// stops there and ends as a cancelled one does: the commitments it read up
/// to the gap stay appended, and nothing else is published: it returns
/// [`NoteSyncOutcome::StoppedAtGap`]. It knows the pool holds more than it
/// read, so what it read is not a complete scan either: a receipt in it may
/// be spent by an action past the gap, and the activity derived from it
/// would be frozen short of a note the next pass finds at the same proved
/// height. The next pass re-walks from the last completed watermark.
pub(super) async fn sync_notes_across<S: ShieldedStore>(
    sdk: &Arc<dash_sdk::Sdk>,
    store: &Arc<RwLock<S>>,
    epoch: &EpochWatch<'_>,
    subwallets: &[(SubwalletId, AccountViewingKeys)],
    on_progress: Option<&super::coordinator::ShieldedProgressCallback>,
    on_tree_progress: Option<&super::coordinator::ShieldedTreeProgressCallback>,
    cancel: &CancellationToken,
) -> Result<NoteSyncOutcome, PlatformWalletError> {
    sync_notes_from_stream(
        store,
        epoch,
        subwallets,
        on_tree_progress,
        cancel,
        |aligned_start, tree_size| {
            // Network-only config carrying the caller's "downloaded"
            // progress callback; the SDK fires it once per completed network
            // chunk inside the stream. The tree-progress ("checked") callback
            // is owned by the consumer and never travels through the SDK
            // config (the SDK doesn't append to a tree).
            // Fetch up to 16 chunks concurrently (default is 4) to
            // parallelize across the network's ~13 nodes. The per-chunk cost
            // is dominated by server-side proof generation, so more in-flight
            // requests is the main client-side lever; the pull-based stream
            // still caps in-flight fetches at this bound and keeps memory
            // bounded.
            let mut sync_config =
                dash_sdk::platform::shielded::notes_sync::types::ShieldedSyncConfig {
                    max_concurrent: MAX_CONCURRENT_CHUNK_FETCHES,
                    ..Default::default()
                };
            if let Some(cb) = on_progress {
                // Clamp the SDK's "downloaded" value up to the pre-stream
                // tree leaf count before forwarding it to the host. The SDK
                // reports downloaded as `aligned_start + scanned`, where
                // `aligned_start` is the rewound MIN watermark across
                // subwallets and can sit far below `tree_size` (a second
                // subwallet binding at watermark 0 collapses it to 0; a
                // partial-chunk-tail resume rewinds it below the tail). The
                // "checked" signal is the absolute tree size, so over the
                // gate-skipped re-scan region (`global_pos < tree_size`, no
                // new appends) the unclamped download value reads *below*
                // checked and breaks the advertised `Checked ≤ Downloaded ≤
                // total` invariant. Everything already in the tree was
                // necessarily downloaded on a prior pass, so counting it as
                // downloaded is accurate; the clamp is a no-op once the
                // stream advances past `tree_size`, and the cold-sync case
                // (tree_size == 0) is entirely unaffected.
                let cb = cb.clone();
                sync_config.on_chunk_completed =
                    Some(Arc::new(move |downloaded: u64, height: u64| {
                        cb(downloaded.max(tree_size), height);
                    }));
            }
            // Drive the FIRST subwallet's IVK as the streaming driver. Its
            // hits come back per batch as `batch.decrypted`; every other
            // subwallet's are produced by local trial-decryption against
            // `batch.notes`.
            let driver_ivk = &subwallets[0].1.prepared_ivk;
            sync_shielded_notes_stream(sdk, driver_ivk, aligned_start, Some(sync_config))
        },
    )
    .await
}

/// [`sync_notes_across`]'s consumer, generic over where the note batches
/// come from.
///
/// `open_stream(aligned_start, tree_size)` is called exactly once, after
/// the pass's watermark / tree-size snapshot, and must return the batches
/// covering `aligned_start..` in ascending tree order — the contract of
/// the SDK's `sync_shielded_notes_stream`, which is what production passes.
/// Tests pass a hand-driven stream so a pass can be held mid-download or
/// cancelled between batches. `subwallets[0]` is the driver whose hits
/// arrive pre-decrypted in `batch.decrypted`.
pub(super) async fn sync_notes_from_stream<S, F, St>(
    store: &Arc<RwLock<S>>,
    epoch: &EpochWatch<'_>,
    subwallets: &[(SubwalletId, AccountViewingKeys)],
    on_tree_progress: Option<&super::coordinator::ShieldedTreeProgressCallback>,
    cancel: &CancellationToken,
    open_stream: F,
) -> Result<NoteSyncOutcome, PlatformWalletError>
where
    S: ShieldedStore,
    F: FnOnce(u64, u64) -> St,
    St: Stream<Item = Result<ShieldedChunkBatch, dash_sdk::Error>>,
{
    if subwallets.is_empty() {
        return Ok(NoteSyncOutcome::Completed(MultiSyncNotesResult::default()));
    }
    // Nothing has been touched yet, so a stop that landed before the scan
    // costs nothing: skip the lock and the fetch entirely.
    if cancel.is_cancelled() {
        debug!("Shielded note sync cancelled before the scan started");
        return Ok(NoteSyncOutcome::Cancelled);
    }

    // Snapshot each subwallet's watermark and the shared tree's
    // current leaf count. Two distinct quantities drive the rest
    // of this pass:
    //   * `already_have` = the LOWEST per-subwallet watermark.
    //     Drives the SDK fetch start so a lagging (e.g. late-bound)
    //     subwallet's notes are re-scanned. A caught-up subwallet
    //     shares the same watermark, so in the common case this is
    //     just that one value.
    //   * `tree_size` = the number of commitments already in the
    //     shared tree. Drives the append gate (below) so the
    //     re-fetch from a chunk boundary doesn't double-append
    //     positions the tree already holds.
    // The per-subwallet `watermarks` map gates note saving so a
    // caught-up subwallet doesn't re-derive nullifiers for notes
    // it already stored, while a lagging one still saves from its
    // own start.
    //
    // The wait for the guard observes the token: a pass queued behind a
    // writer (a spend flow holding the store) has made no mutation yet, so
    // a stop that lands here returns at once.
    let (watermarks, already_have, tree_size) = {
        let Some(store) = cancel.run_until_cancelled(store.read()).await else {
            debug!("Shielded note sync cancelled while waiting for the store lock");
            return Ok(NoteSyncOutcome::Cancelled);
        };
        let mut watermarks: BTreeMap<SubwalletId, u64> = BTreeMap::new();
        let mut min_idx: Option<u64> = None;
        for (id, _) in subwallets {
            let idx = store
                .last_synced_note_index(*id)
                .map_err(|e| PlatformWalletError::ShieldedStoreError(e.to_string()))?;
            watermarks.insert(*id, idx);
            min_idx = Some(min_idx.map_or(idx, |m| m.min(idx)));
        }
        let tree_size = store
            .tree_size()
            .map_err(|e| PlatformWalletError::ShieldedStoreError(e.to_string()))?;
        (watermarks, min_idx.unwrap_or(0), tree_size)
    };
    let aligned_start = (already_have / CHUNK_SIZE) * CHUNK_SIZE;

    info!(
        subwallets = subwallets.len(),
        already_have, aligned_start, tree_size, "Starting multi-subwallet shielded note sync"
    );

    // Denominator for the tree-progress ("checked") bar: the on-chain
    // total leaf count of the shielded `CommitmentTree`. This now comes
    // from the note-fetch proofs themselves — every streamed batch carries
    // `total_count`, extracted from the SAME proof that delivers the notes
    // (the parent CommitmentTree element is always present in it). That
    // removes the separate up-front `GetShieldedNotesCount` RPC: the
    // denominator works against currently-deployed nodes with no dependency
    // on that RPC being deployed, and costs no extra round-trip.
    //
    // Seeded from the local `tree_size`, not 0: the on-chain count is
    // append-only, so the real total can never legitimately fall below what
    // we have already committed locally, and both numerators are floored at
    // `tree_size` (the download clamp below and `leaves_committed`'s seed).
    // Starting at 0 would let a first batch proven by a lagging node report
    // `total_count < tree_size`, making the numerators briefly read above the
    // denominator (progress > 100%) until a fresher chunk arrives. It is then
    // raised to `batch.total_count` as batches land. On a cold sync
    // `tree_size == 0`, so this preserves the host's indeterminate handling
    // (total 0) until the first batch lands.
    let mut total_target: u64 = tree_size;

    let driver_id = &subwallets[0].0;

    // Route decryptions to the subwallet that owns the IVK, accumulated
    // across every batch.
    let mut decrypted_by_subwallet: BTreeMap<SubwalletId, Vec<DiscoveredNote>> = BTreeMap::new();

    // Route OVK-recovered outgoing (SENT) notes to the subwallet whose
    // OVK opened `out_ciphertext`, accumulated across every batch.
    // A note only recovers under the OVK of the wallet that SENT it, so
    // this captures exactly the wallet's own send history. Recorded into
    // the store + changeset after this pass's incoming receipts persist,
    // mirroring the spend-detection ordering. `cmx`-idempotent at the
    // store, so collecting across re-fetched (gate-skipped) positions is
    // harmless.
    let mut recovered_outgoing_by_subwallet: BTreeMap<SubwalletId, Vec<RecoveredOutgoing>> =
        BTreeMap::new();

    // Cumulative tree-append bookkeeping, interleaved with the fetch.
    //
    // Append every commitment to the shared tree exactly once per
    // position, ALWAYS retained (`marked = true`). Skip positions
    // already in the tree (`global_pos < tree_size`) — the SDK
    // re-fetches from a chunk boundary every pass while the buffer
    // chunk is mutable, and a lagging subwallet rewinds that start
    // even further, so the streamed notes routinely overlap positions
    // the tree already holds. Gating on the tree's snapshot leaf count
    // captured BEFORE the stream (NOT a per-subwallet watermark, and
    // NOT the live tree size which we are actively growing) is what
    // makes the append idempotent: re-appending an existing position
    // duplicates a leaf, corrupts shardtree's internal nodes, and makes
    // per-position witnesses resolve against roots Platform never
    // recorded ("Anchor not found in the recorded anchors tree").
    //
    // Why mark every position rather than only owned ones: the
    // commitment tree is a single chain-wide structure shared by
    // every wallet on the network (the whole point of the
    // coordinator refactor — one SQLite handle, not N). Ownership
    // is decided per-pass by trial-decryption, but wallets bind at
    // *different* times. If wallet A syncs first (driver IVK owns
    // nothing) the positions get appended; when wallet B binds
    // later and discovers its note at one of those positions,
    // shardtree has no way to retroactively mark it — the auth
    // path was already discarded as `Ephemeral`, and the note
    // becomes permanently unwitnessable (balance shows, spend
    // fails with "Merkle witness unavailable"). Marking every
    // position makes the shared tree witness-complete regardless
    // of bind ordering; per-wallet ownership is tracked
    // separately in the per-`SubwalletId` notes store, so privacy
    // / accounting is unaffected. The cost is retained auth paths
    // for non-owned positions (O(commitments) storage); acceptable
    // for correctness, and the shielded pool is small. A future
    // optimization can prune auth paths for positions no live
    // subwallet owns once all wallets have caught past them.
    // Cumulative leaves committed to the tree this pass — the
    // tree-progress ("checked") signal numerator, and the exact leaf
    // count the tree must report whenever this pass re-takes the lock
    // (anything else means another writer moved it). Includes only
    // positions we actually appended (gate-skipped re-fetched
    // positions are already in the tree, so they don't advance the
    // commit count beyond `tree_size`).
    let mut leaves_committed: u64 = tree_size;
    // Cumulative notes scanned across every batch the pass used (decrypted
    // + skipped): the host-visible scan volume. The watermark is not
    // computed from it: it is `scanned_to`, the end of the run of positions
    // read without a gap.
    let mut total_notes_scanned: u64 = 0;
    // Track the last non-empty batch's `(start_index, is_partial)` —
    // diagnostic only. The one-shot path used this to rewind its resume
    // point to the mutable buffer chunk's start; the streaming path's
    // watermark is `scanned_to` (the partial
    // chunk is re-fetched via the chunk-boundary realignment at the
    // next pass's start instead), so this value never feeds the
    // watermark — it is surfaced in the completion log for parity with
    // the SDK's `next_start_index` semantics.
    let mut last_nonempty: Option<(u64, bool)> = None;

    // Scan-based spend detection (replaces the dedicated
    // nullifier-sync pass). EVERY scanned action carries the
    // `nullifier` of the note it SPENT (in Orchard the output note's
    // rho == the input note's nullifier), so the union of every
    // batch's note nullifiers is exactly the set of nullifiers that
    // went on-chain across the scanned range. We accumulate them
    // here and, after this pass's freshly-decrypted receipts are
    // persisted below, replay them against each subwallet via
    // `store.mark_spent` (a no-op for nullifiers the wallet doesn't
    // own). Receipt-before-spend ordering holds: a note must be
    // received (and stored, with its nullifier indexed) before its
    // spend can match, and tree/block order always places receipt
    // ahead of spend — within this pass the receipt save runs first,
    // and across passes the receipt was persisted on an earlier pass,
    // so `mark_spent`'s by-nullifier lookup still resolves.
    //
    // Each action's output commitment and proved height are kept with its
    // nullifier: the commit below matches them against the saved spends
    // (see [`SavedSpendInput`]), read there because no store lock is held
    // across the download and a spend can save its record meanwhile.
    let mut scanned_actions: Vec<ScannedAction> = Vec::new();

    // The stream lives in this block so it — and the up-to-`max_concurrent`
    // network fetches it holds in flight — is dropped before the commit
    // below, whether the loop ran to the end or was cancelled. No store
    // lock is held while it is polled (see "Locking" on
    // `sync_notes_across`). Backpressure is still pull-based — a slow
    // consumer polls the stream less often, capping in-flight network
    // fetches at `max_concurrent`.
    // What this pass's scan covers (`MultiSyncNotesResult::covered_height`):
    // the end of the run of positions scanned without a gap from
    // `aligned_start`, and the highest proved height of a batch in it whose
    // proof shows the tree ending within it.
    let mut scanned_to = aligned_start;
    let mut covered_height: Option<u64> = None;
    // The highest height any batch of this pass was proven at: every spend
    // the pass applies was seen at or below it.
    let mut highest_batch_height: Option<u64> = None;
    // Set when the pass ends at a gap between two ranges (see the loop).
    let mut stopped_at_gap = false;
    let cancelled = 'scan: {
        let stream = open_stream(aligned_start, tree_size);
        futures::pin_mut!(stream);

        loop {
            // Batches arrive in tree order as a contiguous prefix, so
            // stopping between two of them leaves nothing half-consumed.
            // `biased` so a pending stop wins over a ready batch.
            let item = tokio::select! {
                biased;
                _ = cancel.cancelled() => break 'scan true,
                next = stream.next() => match next {
                    Some(item) => item,
                    None => break 'scan false,
                },
            };
            let batch = item.map_err(|e| PlatformWalletError::ShieldedSyncFailed(e.to_string()))?;
            // The denominator arrives with the batch (extracted from the
            // note-fetch proof). It is stable across a sync; take the max-seen
            // so a late chunk proven at a slightly higher block never lowers
            // it. Stays 0 (indeterminate) only if no batch is ever produced.
            total_target = total_target.max(batch.total_count);
            // Adjacent ranges are fetched concurrently and each is proved at
            // its own height. One answered a block earlier comes back short
            // of the next one's start, while the next, answered after the
            // tree grew, holds notes: the positions between them were never
            // read. The pass ends at that gap and uses nothing past it: a
            // commitment appended from there would sit at the wrong position
            // in the local tree, and a watermark past it would leave the
            // skipped positions undecrypted for good. It then ends as a
            // cancelled pass does (below): its tree progress is kept and
            // nothing else is published. An empty range past the run holds
            // nothing to use and is passed over, as before.
            if batch.start_index > scanned_to && !batch.notes.is_empty() {
                info!(
                    scanned_to,
                    next_range = batch.start_index,
                    "Shielded note sync read a range that starts past the positions read so \
                     far; stopping at the gap and publishing nothing, the next pass reads it"
                );
                stopped_at_gap = true;
                break 'scan false;
            }
            total_notes_scanned += batch.notes.len() as u64;
            highest_batch_height = highest_batch_height.max(Some(batch.block_height));
            if batch.start_index <= scanned_to {
                let end = batch.start_index.saturating_add(batch.notes.len() as u64);
                scanned_to = scanned_to.max(end);
                if end >= batch.total_count {
                    covered_height = covered_height.max(Some(batch.block_height));
                }
            }
            if !batch.notes.is_empty() {
                last_nonempty = Some((batch.start_index, batch.is_partial));
            }

            // 1. Collect THIS batch's new commitments, applying the same
            //    idempotency gate against the pre-stream `tree_size`
            //    snapshot. `batch.start_index + i` is the global tree
            //    position. Each action's `nullifier` is the nullifier of
            //    the note that action SPENT — collect every one across the
            //    whole scan for the spend-match replay after receipts are
            //    persisted. These are collected for ALL positions (even
            //    those gate-skipped for tree append: a re-fetched chunk can
            //    still surface a spend whose receipt only persisted on a
            //    later pass), since `mark_spent` is an idempotent no-op for
            //    nullifiers the wallet doesn't own or already marked spent.
            //    Parsed in full before anything is appended, so a malformed
            //    note fails the pass without a partially-appended batch.
            let mut new_commitments: Vec<[u8; 32]> = Vec::new();
            for (i, raw_note) in batch.notes.iter().enumerate() {
                // A malformed nullifier length means the proven note item is corrupt;
                // fail fast (consistent with the cmx check below) rather than silently
                // dropping it — a dropped nullifier would leave a spent note marked
                // unspent.
                let nf_bytes =
                    <[u8; 32]>::try_from(raw_note.nullifier.as_slice()).map_err(|_| {
                        PlatformWalletError::ShieldedSyncFailed("Invalid nullifier length".into())
                    })?;
                let cmx_bytes: [u8; 32] = raw_note.cmx.as_slice().try_into().map_err(|_| {
                    PlatformWalletError::ShieldedSyncFailed("Invalid cmx length".into())
                })?;
                scanned_actions.push(ScannedAction {
                    nullifier: nf_bytes,
                    cmx: cmx_bytes,
                    proved_at: batch.block_height,
                });
                let global_pos = batch.start_index + i as u64;
                if global_pos < tree_size {
                    continue;
                }
                new_commitments.push(cmx_bytes);
            }

            // 2. Append them under short write-lock holds, re-validating
            //    the pass's snapshot each time the lock is (re)taken.
            for slice in new_commitments.chunks(APPEND_SLICE) {
                let Some(mut guard) = cancel.run_until_cancelled(store.write()).await else {
                    break 'scan true;
                };
                if !snapshot_still_current(&*guard, epoch, subwallets, leaves_committed)? {
                    return Ok(superseded(leaves_committed));
                }
                for cmx_bytes in slice {
                    guard.append_commitment(cmx_bytes, true).map_err(|e| {
                        PlatformWalletError::ShieldedTreeUpdateFailed(e.to_string())
                    })?;
                    leaves_committed += 1;
                }
            }

            // 3. Fire the tree-progress ("checked") callback once per batch
            //    (already coarse at ~8192-note batches). `total_target` is
            //    sourced from this batch's proof above; it is set by the first
            //    batch and stable thereafter. It is 0 (indeterminate on the
            //    host) only before any batch lands — which can't happen inside
            //    this loop since we're holding a batch.
            if let Some(cb) = on_tree_progress {
                cb(leaves_committed, total_target);
            }

            // 4. Trial-decrypt THIS batch (no lock held). Driver hits come pre-decrypted
            //    in `batch.decrypted`; other subwallets via local
            //    trial-decryption over `batch.notes`.
            for dn in batch.decrypted {
                decrypted_by_subwallet
                    .entry(*driver_id)
                    .or_default()
                    .push(DiscoveredNote {
                        position: dn.position,
                        cmx: dn.cmx,
                        note: dn.note,
                        block_height: batch.block_height,
                    });
            }
            for (id, views) in subwallets.iter().skip(1) {
                for (i, raw_note) in batch.notes.iter().enumerate() {
                    let position = batch.start_index + i as u64;
                    if let Some((note, _addr)) = try_decrypt_note(&views.prepared_ivk, raw_note) {
                        let cmx_bytes: [u8; 32] = match raw_note.cmx.as_slice().try_into() {
                            Ok(b) => b,
                            Err(_) => continue,
                        };
                        decrypted_by_subwallet
                            .entry(*id)
                            .or_default()
                            .push(DiscoveredNote {
                                position,
                                cmx: cmx_bytes,
                                note,
                                block_height: batch.block_height,
                            });
                    }
                }
            }

            // 5. OVK recovery (outgoing/SENT notes). Attempt to open each
            //    scanned note's `out_ciphertext` with EVERY subwallet's OVK
            //    (driver included — unlike IVK trial-decrypt, the driver's
            //    sent notes are NOT pre-recovered by the SDK). A note only
            //    recovers under the OVK of the wallet that sent it, so this
            //    is precisely each subwallet's own send history; a received
            //    note (or another wallet's send, or a dummy output) yields
            //    `None` and is skipped. Recovered notes are accumulated and
            //    recorded after this pass's incoming receipts persist (the
            //    record is `cmx`-idempotent at the store).
            for (id, views) in subwallets.iter() {
                for raw_note in batch.notes.iter() {
                    if let Some((note, recipient, memo)) =
                        try_recover_outgoing_note(&views.outgoing_viewing_key, raw_note)
                    {
                        recovered_outgoing_by_subwallet
                            .entry(*id)
                            .or_default()
                            .push(RecoveredOutgoing {
                                note,
                                recipient,
                                memo,
                                block_height: batch.block_height,
                            });
                    }
                }
            }
        }
    };

    // Diagnostic mirror of the SDK's one-shot `next_start_index`
    // (rewinds to the last partial chunk's start). NOT the watermark:
    // the streaming path persists `scanned_to`
    // below, and re-covers the partial buffer chunk through the
    // chunk-boundary realignment at the next pass's start. The old
    // "next_start_index is 0 — next sync will rescan from the
    // beginning" warning keyed off this value was therefore wrong for
    // any single-partial-batch cold scan (a from-scratch rescan always
    // tripped it while the watermark advanced correctly), and sent a
    // real field investigation chasing the wrong mechanism — dropped.
    let next_start_index = match last_nonempty {
        Some((s, true)) => s,
        _ => aligned_start + total_notes_scanned,
    };
    info!(
        total_scanned = total_notes_scanned,
        decrypted_for_driver = decrypted_by_subwallet
            .get(driver_id)
            .map(|v| v.len())
            .unwrap_or(0),
        next_start_index,
        cancelled,
        stopped_at_gap,
        "SDK stream consumed"
    );

    // A cancelled pass, and one that stopped at a gap, ends here: nothing
    // the prefix decrypted is saved, replayed, watermarked or handed to the
    // caller. See the cancellation and gap notes on `sync_notes_across` for
    // why a consumed prefix must not reach the ledger.
    if cancelled || stopped_at_gap {
        let outcome = if cancelled {
            NoteSyncOutcome::Cancelled
        } else {
            NoteSyncOutcome::StoppedAtGap
        };
        return finish_unpublished(
            store,
            epoch,
            subwallets,
            tree_size,
            leaves_committed,
            total_notes_scanned,
            outcome,
        );
    }

    // Commit the rest of the pass in ONE write-lock hold, so readers see
    // its checkpoint, notes, spends and watermarks together — never notes
    // whose positions no checkpoint covers yet (a spend selecting one would
    // find no witness), nor a watermark ahead of the notes it vouches for.
    // Everything below is local CPU work; no network await happens under
    // this guard.
    let mut store = store.write().await;
    if !snapshot_still_current(&*store, epoch, subwallets, leaves_committed)? {
        return Ok(superseded(leaves_committed));
    }

    // Checkpoint whenever the tree is non-empty, not only when this pass
    // appended: the notes saved below may sit in leaves an earlier,
    // interrupted (superseded, cancelled, errored, killed) pass appended
    // without checkpointing, and a note no checkpoint covers is
    // unwitnessable at spend time. When the newest checkpoint already sits
    // at this size (the usual caught-up pass) the call is a no-op —
    // shardtree ignores a checkpoint id that isn't above the current
    // maximum.
    checkpoint_tree_at(&mut *store, leaves_committed)?;

    // Before any spend is applied: one can drop a saved record, and the
    // height it was seen at must outlive that, even across a restart. Kept
    // before anything else this pass saves or records, so a failure here
    // leaves nothing half recorded for a retry to skip.
    if let (Some(height), false) = (highest_batch_height, scanned_actions.is_empty()) {
        store
            .note_spend_scan_height(height)
            .map_err(|e| PlatformWalletError::ShieldedStoreError(e.to_string()))?;
    }

    // The saved spends a scanned action other than their own took an input
    // of, read under this guard so a record saved while the pass downloaded
    // is matched too (see [`SavedSpendInput`]).
    let spent_elsewhere =
        spends_spent_elsewhere(&saved_spend_inputs(&*store, subwallets), &scanned_actions);

    // Save decrypted notes per subwallet; count new notes per
    // subwallet; build a single consolidated changeset.
    let mut per_subwallet_new_notes: BTreeMap<SubwalletId, usize> = BTreeMap::new();
    let mut changeset = ShieldedChangeSet::default();
    for (id, discovered) in &decrypted_by_subwallet {
        // Look up the FVK for nullifier derivation. The id is
        // guaranteed to come from `subwallets` (we keyed off the
        // same set above), so the find is infallible — but be
        // defensive in case caller passed a malformed slice.
        let Some((_, views)) = subwallets.iter().find(|(s, _)| s == id) else {
            continue;
        };
        // Gate on THIS subwallet's own watermark (not the network
        // min): a caught-up subwallet skips re-deriving nullifiers
        // for notes it already stored, while a lagging one still
        // saves everything from its own start, which also keeps the
        // `per_subwallet_new_notes` count honest.
        let sub_watermark = watermarks.get(id).copied().unwrap_or(0);
        for d in discovered {
            if d.position < sub_watermark {
                continue;
            }
            let nullifier = d.note.nullifier(&views.full_viewing_key).to_bytes();
            let value = d.note.value().inner();
            debug!(
                wallet_id = %hex::encode(id.wallet_id),
                account = id.account_index,
                position = d.position,
                value,
                "Note DECRYPTED"
            );
            let note_data = serialize_note(&d.note);
            // A re-scanned receipt can already be on file, and a send may
            // have confirmed it spent (`mark_notes_spent`) while this pass
            // was downloading without the lock. `save_note` replaces the
            // stored note wholesale, so carry that spent flag over; scan
            // data that predates the spend can't restore it.
            let is_spent = store
                .is_note_spent(*id, &nullifier)
                .map_err(|e| PlatformWalletError::ShieldedStoreError(e.to_string()))?;
            // Stamp the note with ITS chunk's proven height — the same
            // per-batch height OVK-recovered outgoing notes get below —
            // never a pass-wide max. The activity deriver clusters
            // incoming and outgoing events by this height, so a bundle's
            // change note and its OVK-recovered send must carry the same
            // value or the bundle splits across two clusters.
            let shielded_note = super::store::ShieldedNote {
                note_data,
                position: d.position,
                cmx: d.cmx,
                nullifier,
                block_height: d.block_height,
                is_spent,
                value,
            };
            store
                .save_note(*id, &shielded_note)
                .map_err(|e| PlatformWalletError::ShieldedStoreError(e.to_string()))?;
            changeset.record_note(*id, shielded_note);
            *per_subwallet_new_notes.entry(*id).or_default() += 1;
        }
    }

    // Record OVK-recovered outgoing (sent) notes. `record_outgoing_note`
    // is idempotent by `cmx` (returns `false` for a note already on
    // file), so only genuinely new recoveries are pushed onto the
    // changeset — a re-scan that re-recovers the same sent note adds
    // nothing. Unlike incoming receipts there is no nullifier / spend
    // bookkeeping: a sent note is send history, not a spendable note.
    let mut per_subwallet_new_outgoing: BTreeMap<SubwalletId, usize> = BTreeMap::new();
    for (id, recovered) in &recovered_outgoing_by_subwallet {
        for r in recovered {
            let outgoing_note = super::store::ShieldedOutgoingNote {
                cmx: ExtractedNoteCommitment::from(r.note.commitment()).to_bytes(),
                recipient: r.recipient.to_raw_address_bytes().to_vec(),
                value: r.note.value().inner(),
                memo: r.memo.to_vec(),
                block_height: r.block_height,
            };
            let newly = store
                .record_outgoing_note(*id, &outgoing_note)
                .map_err(|e| PlatformWalletError::ShieldedStoreError(e.to_string()))?;
            if newly {
                debug!(
                    wallet_id = %hex::encode(id.wallet_id),
                    account = id.account_index,
                    value = outgoing_note.value,
                    "Outgoing note RECOVERED via OVK"
                );
                changeset.record_outgoing_note(*id, outgoing_note);
                *per_subwallet_new_outgoing.entry(*id).or_default() += 1;
            }
        }
    }
    if !per_subwallet_new_outgoing.is_empty() {
        info!(
            new_outgoing_total = per_subwallet_new_outgoing.values().sum::<usize>(),
            "OVK-recovered outgoing notes this pass"
        );
    }

    // Scan-based spend detection. Now that THIS pass's receipts are
    // persisted (above), replay every scanned action's nullifier
    // against each subwallet — see [`apply_scanned_nullifier_spends`]
    // for the ordering rationale.
    let subwallet_ids: Vec<SubwalletId> = subwallets.iter().map(|(id, _)| *id).collect();
    let newly_spent_per_subwallet = apply_scanned_nullifier_spends(
        &mut *store,
        &subwallet_ids,
        scanned_actions.iter().map(|action| &action.nullifier),
        &mut changeset,
    )
    .map_err(|e| PlatformWalletError::ShieldedStoreError(e.to_string()))?;

    // The saved spends another action took an input of never executed and
    // never can: fail them, and free the notes they still hold once the scan
    // covers the height that proved it, under the guard that marked the
    // input spent, so the balances this pass reads count the freed notes.
    fail_spends_spent_elsewhere(
        &mut *store,
        &spent_elsewhere,
        covered_height,
        &mut changeset,
    );

    // Advance every subwallet's watermark to the same global
    // tree position so the next sync resumes coherently across
    // the union: `scanned_to`, the end of the run of positions this pass
    // read without a gap from `aligned_start`. A watermark never covers a
    // position the scan did not read: a pass that met a gap between two
    // ranges returned above, publishing nothing.
    //
    // Never rewind. `aligned_start` is the MIN watermark across the
    // union, so a pass that re-walks a lagging subwallet's range can
    // end below a subwallet that was already further along; a completed
    // pass reaches the tip, which is at or past every watermark. Only a
    // completed pass gets here (a cancelled one, and one that stopped at a
    // gap, returned above), so the
    // write is unconditional: the setter also stamps the scan coverage
    // and the `ScannedThisSession` balance source, which is exactly what
    // reaching the tip means.
    let new_index = scanned_to;
    for (id, _) in subwallets {
        let advanced = watermarks.get(id).copied().unwrap_or(0).max(new_index);
        store
            .set_last_synced_note_index(*id, advanced)
            .map_err(|e| PlatformWalletError::ShieldedStoreError(e.to_string()))?;
        changeset.record_synced_index(*id, advanced);
    }
    // Drop the write lock before returning so the caller's
    // persister queue (which may take its own synchronous
    // mutex) doesn't nest under our store lock.
    drop(store);

    info!(
        new_notes_total = per_subwallet_new_notes.values().sum::<usize>(),
        new_index, "Multi-subwallet shielded sync finished"
    );

    // `total_scanned` keeps its host-visible meaning: wire-level scan
    // volume this pass (encrypted notes pulled — decrypted + skipped),
    // matching the exported FFI/Swift/UI "Scanned" contract. This is
    // intentionally NOT `appended`: the tree_size append gate makes the
    // two diverge whenever the SDK re-fetches positions the tree
    // already holds (chunk-boundary realignment, lagging-subwallet
    // rewind), and the host counter is documented as scan throughput,
    // not tree growth.
    let scanned_volume = (aligned_start + total_notes_scanned).saturating_sub(already_have);
    Ok(NoteSyncOutcome::Completed(MultiSyncNotesResult {
        per_subwallet_new_notes,
        per_subwallet_newly_spent: newly_spent_per_subwallet,
        total_scanned: scanned_volume,
        changeset,
        covered_height,
    }))
}

/// Whether the store still matches what this pass snapshotted and has
/// itself written since: no relevant [`StoreEpoch`] bump, and the tree holds exactly
/// the `expected_tree_size` leaves (snapshot size plus this pass's
/// appends). Called under the write guard the pass is about to write
/// through.
///
/// The epoch covers every known concurrent mutation; the leaf-count check
/// is the backstop that keeps an unknown writer from ever turning into a
/// duplicated or misplaced leaf — the corruption that makes witnesses
/// resolve against roots Platform never recorded.
fn snapshot_still_current<S: ShieldedStore>(
    store: &S,
    epoch: &EpochWatch<'_>,
    subwallets: &[(SubwalletId, AccountViewingKeys)],
    expected_tree_size: u64,
) -> Result<bool, PlatformWalletError> {
    if !epoch.still_current(subwallets) {
        return Ok(false);
    }
    let tree_size = store
        .tree_size()
        .map_err(|e| PlatformWalletError::ShieldedStoreError(e.to_string()))?;
    Ok(tree_size == expected_tree_size)
}

/// Log and build the [`NoteSyncOutcome::Superseded`] result.
fn superseded(leaves_committed: u64) -> NoteSyncOutcome {
    info!(
        leaves_committed,
        "Shielded note sync superseded by a concurrent store change; abandoning this pass"
    );
    NoteSyncOutcome::Superseded
}

/// End a cancelled pass, or one that stopped at a gap: checkpoint the
/// leaves it appended when that costs no wait, publish nothing else, and
/// return `outcome` (see [`NoteSyncOutcome::Cancelled`]).
///
/// Never waits for the store lock: a stop must not queue behind a writer.
/// Leaves left uncheckpointed — the store was busy, or a concurrent change
/// made the snapshot stale — are checkpointed by the next completed pass,
/// exactly as after a superseded one.
fn finish_unpublished<S: ShieldedStore>(
    store: &RwLock<S>,
    epoch: &EpochWatch<'_>,
    subwallets: &[(SubwalletId, AccountViewingKeys)],
    tree_size: u64,
    leaves_committed: u64,
    total_scanned: u64,
    outcome: NoteSyncOutcome,
) -> Result<NoteSyncOutcome, PlatformWalletError> {
    let mut checkpointed = false;
    if leaves_committed > tree_size {
        if let Ok(mut guard) = store.try_write() {
            if snapshot_still_current(&*guard, epoch, subwallets, leaves_committed)? {
                checkpoint_tree_at(&mut *guard, leaves_committed)?;
                checkpointed = true;
            }
        }
    }
    info!(
        total_scanned,
        leaves_committed,
        checkpointed,
        ?outcome,
        "Shielded note sync stopped; tree progress kept, nothing published"
    );
    Ok(outcome)
}

/// Checkpoint the tree at its true post-append leaf count, a no-op for an
/// empty tree. The tree only ever grows, so this id is strictly monotonic
/// and collision-free across consecutive syncs — unlike
/// `result.next_start_index` (rewinds to the last partial chunk's start)
/// or `aligned_start + total_notes_scanned` (can repeat when a lagging
/// subwallet rewinds the fetch). shardtree's `checkpoint(id)` silently
/// dedups duplicate ids; a non-monotonic id pins depth-0 at the first
/// checkpoint while later appends extend the tree past it, so the depth-0
/// witness then reflects a state Platform never recorded.
fn checkpoint_tree_at<S: ShieldedStore>(
    store: &mut S,
    leaves_committed: u64,
) -> Result<(), PlatformWalletError> {
    if leaves_committed == 0 {
        return Ok(());
    }
    // Hard-fail rather than saturate at u32::MAX: a saturated id would
    // reintroduce shardtree's silent-dedup (every checkpoint past the
    // ceiling pins to the same id) — the exact corruption this
    // monotonic-id scheme exists to avoid. Unreachable today (>4.29B notes
    // scanned) but fail loudly before proving.
    let checkpoint_id: u32 = leaves_committed.try_into().map_err(|_| {
        PlatformWalletError::ShieldedTreeUpdateFailed(format!(
            "commitment tree size {leaves_committed} exceeds u32 checkpoint-id range"
        ))
    })?;
    store
        .checkpoint_tree(checkpoint_id)
        .map_err(|e| PlatformWalletError::ShieldedTreeUpdateFailed(e.to_string()))
}

/// Scan-based spend detection: replay the set of nullifiers seen on
/// scanned actions against each subwallet's note store, marking any
/// owned note whose nullifier appears as spent.
///
/// This is the whole spend-detection mechanism — it replaces the
/// removed dedicated nullifier-sync pass. In Orchard each action
/// reveals the nullifier of the note it SPENT (the output note's rho
/// equals the input note's nullifier), so `scanned_nullifiers` —
/// gathered from every action across the note scan — is exactly the
/// set of nullifiers that went on-chain over the scanned range.
/// [`ShieldedStore::mark_spent`] looks each one up in the
/// per-subwallet nullifier index and flips the matching note's
/// `is_spent`; it returns `false` (a no-op) when the wallet doesn't
/// own that nullifier or already marked the note spent, so
/// dummy/padding actions and other wallets' spends pass through
/// harmlessly.
///
/// # Ordering
///
/// The caller MUST persist this scan's freshly-decrypted receipts
/// *before* invoking this function. A note has to be received (stored,
/// with its nullifier indexed) before its spend can match, and
/// tree/block order always places the receipt ahead of the spend:
/// - **Same-scan** spend (note received and spent within one pass):
///   the receipt was `save_note`d earlier in the same pass, so the
///   index lookup here resolves.
/// - **Cross-scan** spend (note received on an earlier pass, spent in
///   a later action): the receipt was persisted on that earlier pass,
///   so the lookup against the persisted store still resolves even
///   though the note isn't in this pass's decrypted set.
///
/// Returns the per-subwallet count of notes newly flipped to spent and
/// records each match on `changeset` via
/// [`ShieldedChangeSet::record_nullifier_spent`].
fn apply_scanned_nullifier_spends<'a, S: ShieldedStore>(
    store: &mut S,
    subwallet_ids: &[SubwalletId],
    scanned_nullifiers: impl Iterator<Item = &'a [u8; 32]> + Clone,
    changeset: &mut ShieldedChangeSet,
) -> Result<BTreeMap<SubwalletId, usize>, S::Error> {
    let mut newly_spent_per_subwallet: BTreeMap<SubwalletId, usize> = BTreeMap::new();
    if scanned_nullifiers.clone().next().is_none() {
        return Ok(newly_spent_per_subwallet);
    }
    for id in subwallet_ids {
        let mut spent_count = 0usize;
        for nf in scanned_nullifiers.clone() {
            if store.mark_spent(*id, nf)? {
                changeset.record_nullifier_spent(*id, *nf);
                spent_count += 1;
            }
        }
        if spent_count > 0 {
            newly_spent_per_subwallet.insert(*id, spent_count);
            info!(
                wallet_id = %hex::encode(id.wallet_id),
                account = id.account_index,
                spent_count,
                "Notes newly detected as spent (scan-based)"
            );
        }
    }
    Ok(newly_spent_per_subwallet)
}

/// One note a saved spend consumes, as its saved transition spends it.
///
/// A spend whose result the wallet could not confirm keeps its signed
/// transition ([`PendingRedrive`]). Platform records a nullifier once, and
/// the note item an executed action leaves in the commitment tree holds that
/// action's nullifier and its output commitment together, under one proof. So
/// the item the scan reads for one of the spend's inputs names the action
/// that took the note:
///
/// - with the commitment the saved transition pairs with that nullifier, it
///   is the spend's own action: the spend executed, and the scan confirms
///   its row once it finds an output the wallet reads;
/// - with any other commitment, another transition spent the note (a second
///   device on the same seed). The saved one takes all of its inputs or none,
///   so it did not execute, and the recorded nullifier keeps it from ever
///   executing.
///
/// The second is read off an action the scan saw, never off one it did not
/// see: a spend whose own change has not been scanned yet stays pending.
struct SavedSpendInput {
    /// The subwallet whose notes the spend consumes.
    id: SubwalletId,
    /// The output commitment of the saved transition's action that spends
    /// the note.
    cmx: [u8; 32],
    /// The spend's saved record.
    record: Arc<PendingRedrive>,
}

/// A saved spend an action other than its own took an input of.
struct SpendSpentElsewhere {
    /// The spend's saved record, as it read under the pass's commit guard.
    record: Arc<PendingRedrive>,
    /// The highest proved height of a batch that held such an action: the
    /// transition it belongs to executed at or below it.
    proved_at: u64,
}

/// The saved spends an action other than their own took an input of, by
/// subwallet and activity id.
type SpendsSpentElsewhere = BTreeMap<(SubwalletId, [u8; 32]), SpendSpentElsewhere>;

/// One action a pass scanned: the nullifier of the note it spent, its output
/// commitment, and the proved height of the batch that held it.
struct ScannedAction {
    nullifier: [u8; 32],
    cmx: [u8; 32],
    proved_at: u64,
}

/// The saved spends among `saved_inputs` that a scanned action other than
/// their own took an input of ([`SavedSpendInput`]), each with the highest
/// height such an action was proved at.
fn spends_spent_elsewhere(
    saved_inputs: &BTreeMap<[u8; 32], Vec<SavedSpendInput>>,
    scanned_actions: &[ScannedAction],
) -> SpendsSpentElsewhere {
    let mut spent_elsewhere = SpendsSpentElsewhere::new();
    for action in scanned_actions {
        let Some(inputs) = saved_inputs.get(&action.nullifier) else {
            continue;
        };
        for input in inputs.iter().filter(|input| input.cmx != action.cmx) {
            spent_elsewhere
                .entry((input.id, input.record.activity_id))
                .and_modify(|spend| spend.proved_at = spend.proved_at.max(action.proved_at))
                .or_insert_with(|| SpendSpentElsewhere {
                    record: Arc::clone(&input.record),
                    proved_at: action.proved_at,
                });
        }
    }
    spent_elsewhere
}

/// The inputs of every spend `subwallets` have saved, by nullifier.
///
/// A record whose transition does not decode, or does not hold an action
/// spending one of the record's notes, gives no input: nothing is known about
/// which action is its own, and it resolves as it did before, by its outputs
/// or its anchor's expiry.
fn saved_spend_inputs<S: ShieldedStore>(
    store: &S,
    subwallets: &[(SubwalletId, AccountViewingKeys)],
) -> BTreeMap<[u8; 32], Vec<SavedSpendInput>> {
    let mut by_nullifier: BTreeMap<[u8; 32], Vec<SavedSpendInput>> = BTreeMap::new();
    for (id, _) in subwallets {
        let records = match store.pending_redrives(*id) {
            Ok(records) => records,
            Err(e) => {
                warn!(
                    wallet_id = %hex::encode(id.wallet_id),
                    account = id.account_index,
                    error = %e,
                    "the saved spends were not read; this pass tells none of them from a \
                     competing spend"
                );
                continue;
            }
        };
        for record in records {
            // An identity-funded shield consumes no note.
            if record.nullifiers.is_empty() {
                continue;
            }
            let Ok(transition) = StateTransition::deserialize_from_bytes_trusted(&record.st_bytes)
            else {
                continue;
            };
            let actions = shielded_actions(&transition);
            let record = Arc::new(record);
            for nullifier in &record.nullifiers {
                let Some(action) = actions.iter().find(|action| action.nullifier == *nullifier)
                else {
                    continue;
                };
                by_nullifier
                    .entry(*nullifier)
                    .or_default()
                    .push(SavedSpendInput {
                        id: *id,
                        cmx: action.cmx,
                        record: Arc::clone(&record),
                    });
            }
        }
    }
    by_nullifier
}

/// Settle the saved spends an action other than their own took an input of
/// ([`SavedSpendInput`]). Each can never execute:
///
/// - Its saved transition goes: the spent mark dropped it with the note it
///   spent, and one whose note the store does not hold is dropped here, so
///   it is never sent again.
/// - Its pending row reads failed, in the store and on `changeset` for the
///   host.
/// - The notes it still holds are released once `covered_height`, what the
///   pass's scan covers, reaches the height that proved the other action.
///   The transition that action belongs to executed at or below that height,
///   and may have spent those notes too, in actions of a range proved before
///   it executed. Covered through that height, the scan read every one of
///   its actions and marked the notes they spent. Short of that the notes
///   stay reserved for the session, and are released when the spend's anchor
///   expires, as before: with the saved transition gone, no later pass
///   releases them sooner. A note is released only while its reservation
///   still carries the spend's activity id, so another attempt's hold on it
///   stays.
///
/// A store call that fails is logged and the rest goes on: what is left (a
/// record or a reservation) resolves as it did before, at the anchor's
/// expiry.
fn fail_spends_spent_elsewhere<S: ShieldedStore>(
    store: &mut S,
    spent_elsewhere: &SpendsSpentElsewhere,
    covered_height: Option<u64>,
    changeset: &mut ShieldedChangeSet,
) {
    for ((id, activity_id), spend) in spent_elsewhere {
        if let Err(e) = store.clear_redrive(*id, activity_id) {
            warn!(
                activity_id = %hex::encode(activity_id),
                error = %e,
                "a spend whose input another transition spent kept its saved transition"
            );
        }
        let covered = covered_height.is_some_and(|covered| covered >= spend.proved_at);
        if covered {
            match store.stale_pending_spends(*id) {
                Ok(held) => {
                    for nullifier in spend.record.nullifiers.iter().filter(|nullifier| {
                        held.iter().any(|(held_nullifier, _, held_by, _)| {
                            held_nullifier == *nullifier && *held_by == Some(*activity_id)
                        })
                    }) {
                        if let Err(e) = store.clear_pending(*id, nullifier) {
                            warn!(
                                activity_id = %hex::encode(activity_id),
                                error = %e,
                                "a note of a spend whose input another transition spent was not \
                                 released"
                            );
                        }
                    }
                }
                Err(e) => warn!(
                    activity_id = %hex::encode(activity_id),
                    error = %e,
                    "the notes of a spend whose input another transition spent were not read; \
                     they stay reserved"
                ),
            }
        }
        match store.get_activity_by_entry_id(*id, activity_id) {
            Ok(Some(entry)) if entry.status == ShieldedActivityStatus::Pending => {
                let failed = with_status(&entry, ShieldedActivityStatus::Failed, None);
                if let Err(e) = store.save_activity(*id, &failed) {
                    warn!(
                        activity_id = %hex::encode(activity_id),
                        error = %e,
                        "the row of a spend whose input another transition spent was not saved \
                         as failed; the host is still told"
                    );
                }
                changeset.record_activity_entry(*id, failed);
            }
            Ok(_) => {}
            Err(e) => warn!(
                activity_id = %hex::encode(activity_id),
                error = %e,
                "the row of a spend whose input another transition spent was not read; it stays \
                 pending"
            ),
        }
        info!(
            wallet_id = %hex::encode(id.wallet_id),
            account = id.account_index,
            activity_id = %hex::encode(activity_id),
            notes_released = covered,
            "another transition spent an input of a pending shielded spend, which can never \
             execute; it is failed"
        );
    }
}

/// Multi-subwallet unspent-balance snapshot. Pure read against
/// the shared store — does not trigger a sync.
pub(crate) async fn balances_across<S: ShieldedStore>(
    store: &Arc<RwLock<S>>,
    subwallets: &[(SubwalletId, AccountViewingKeys)],
) -> Result<BTreeMap<SubwalletId, u64>, PlatformWalletError> {
    let store = store.read().await;
    let mut out: BTreeMap<SubwalletId, u64> = BTreeMap::new();
    for (id, _) in subwallets {
        let balance = store
            .spendable_balance(*id)
            .map_err(|e| PlatformWalletError::ShieldedStoreError(e.to_string()))?;
        out.insert(*id, balance);
    }
    Ok(out)
}

/// Resume checkpoint for one foreign-key transient scan.
///
/// [`scan_notes_for_foreign_key`] has no subwallet store to persist a sync
/// watermark into, so without a checkpoint every call restarts the
/// proof-verified note stream at position zero — and a syntactically valid but
/// UNFUNDED invitation key (attacker-controlled input) turns every retry into
/// a full-history rescan (#4313 review finding d19c5cf84a9f). The checkpoint
/// bounds the repeat: within one cache, tree positions below
/// `resume_position` are streamed and trial-decrypted at most once per key, so
/// an unfunded key costs one full-history scan per cache lifetime, after which
/// each retry only covers new tree growth plus the mutable buffer chunk.
///
/// Funds-safety: the commitment tree is append-only and every full chunk is
/// immutable, so nothing below `resume_position` can change after it was
/// scanned; only the final (partial) buffer chunk can still receive notes, and
/// `resume_position` is never advanced past a partial chunk's `start_index` —
/// the same resume rule the subwallet sync applies (see
/// `ShieldedChunkBatch::is_partial`). A resumed scan therefore can never miss
/// a note a from-zero scan would have found. Deliberately in-memory only (no
/// persistence): a fresh process re-pays one full scan, which keeps this a
/// pure work bound with no stored state to invalidate.
///
/// Memory is bounded on BOTH axes (#4313 review finding d6b7be21f4a4). The
/// cache holds at most [`FOREIGN_SCAN_CHECKPOINT_CAP`] entries, and each
/// entry retains at most [`FOREIGN_SCAN_CHECKPOINT_NOTE_BUDGET`] notes —
/// [`ForeignScanCheckpointCache::save`] bounds an over-budget checkpoint to
/// the budget's highest-value notes while its `resume_position` advances
/// normally (see [`bound_retained_notes`] for why that cannot change a
/// claim's outcome, and #4313 review finding df7d9c0f41ab for why refusing
/// the save whole stalled budget-exhausted retries forever). The notes
/// ride an `Arc<[ShieldedNote]>` so [`ForeignScanCheckpointCache::load`]
/// hands back a shared handle instead of deep-copying the vector — the old
/// `Vec` clone transiently doubled an entry's memory while the cached
/// original stayed live.
#[derive(Clone)]
struct ForeignScanCheckpoint {
    /// First tree position the next scan must cover; every position strictly
    /// below it has already been streamed and trial-decrypted for this key.
    /// Always a full-chunk boundary (and re-aligned down on use).
    resume_position: u64,
    /// Notes that decrypted under the key at positions strictly below
    /// `resume_position` — bounded to the
    /// [`FOREIGN_SCAN_CHECKPOINT_NOTE_BUDGET`] highest-value ones when more
    /// decrypted than the budget (see [`bound_retained_notes`]). Positions
    /// at/above `resume_position` are re-derived on resume, so buffer-chunk
    /// notes are never carried here (no duplicates on rescan). Shared (never
    /// mutated in place): `load` clones the handle, not the notes.
    notes: Arc<[ShieldedNote]>,
}

/// Bounded, most-recently-used-last checkpoint list keyed by
/// [`foreign_scan_checkpoint_key`]. A `Vec` with linear search: the cap is
/// tiny, and eviction order (front = least recently used) falls out for free.
type ForeignScanCheckpoints = Vec<([u8; 32], ForeignScanCheckpoint)>;

/// Coordinator-owned cache of [`ForeignScanCheckpoint`]s.
///
/// Owned by `NetworkShieldedCoordinator` — NOT process-global — so a
/// checkpoint can never leak across chains (#4313 review findings
/// 6118148e4547 / cr-4d2aa8ce): each coordinator is pinned to one network AND
/// one on-disk tree store, so two devnets that both answer to
/// `Network::Devnet` still get distinct caches, and a resume position
/// computed against one chain's tree can never skip a funded note at an
/// earlier position on another chain's tree. Dropping the coordinator drops
/// its cache — no allocation-address aliasing is possible.
///
/// Concurrency: entries are read with [`load`](Self::load) (clone, NOT
/// remove) and written with [`save`](Self::save), which only advances a
/// key's `resume_position` monotonically. A caller cancelled between the two
/// therefore leaves the previous checkpoint intact instead of destroying it
/// (#4313 review finding cr-4808dde4: the old take-then-put-back scheme lost
/// the entry if the taker's future was dropped mid-scan). Same-key callers
/// are additionally serialized end-to-end by the claim-lifecycle guard
/// (`operations::ForeignClaimGuards`); the internal mutex is sync-only and
/// never held across an await.
#[derive(Default)]
pub struct ForeignScanCheckpointCache {
    entries: Mutex<ForeignScanCheckpoints>,
}

/// At most this many foreign keys keep a checkpoint. One claim flow touches
/// one key, so this covers concurrent/retried claims while capping what
/// hostile key churn can pin in memory (churn also cannot force rescans of
/// OTHER keys — an evicted key merely re-pays its own full scan).
const FOREIGN_SCAN_CHECKPOINT_CAP: usize = 8;

/// At most this many notes retained per checkpoint (#4313 review finding
/// d6b7be21f4a4). A WELL-FORMED one-time invitation key funds 1–2 notes, but
/// nothing enforces that on chain: the invitation's Orchard address is
/// published to the invitee, so an untrusted inviter can fund it with
/// arbitrarily many small notes, and without this bound every one of them —
/// each ~200 bytes of decrypted, serialized note — would be retained across
/// budgeted retries. 16 gives legitimate multi-note funding an order of
/// magnitude of headroom while capping the whole cache at
/// [`FOREIGN_SCAN_CHECKPOINT_CAP`] × 16 notes (a few tens of KB).
///
/// Exceeding it retains the budget's HIGHEST-VALUE notes and still advances
/// the resume position — see [`ForeignScanCheckpointCache::save`] and
/// [`bound_retained_notes`] for why dropping only the lowest-value notes
/// cannot fail a genuinely funded claim (one bundle spends at most the
/// structural action cap's worth of notes, which this budget covers, and
/// selection is largest-value-first). Refusing the over-budget save whole
/// (this constant's original enforcement) froze the resume position: every
/// budget-exhausted retry rescanned the same window and a funding note
/// beyond it became permanently unreachable (#4313 review finding
/// df7d9c0f41ab). Correctness never depends on a checkpoint existing — a
/// missing entry merely costs a rescan the per-attempt
/// [`FOREIGN_SCAN_BATCH_BUDGET`] keeps bounded.
const FOREIGN_SCAN_CHECKPOINT_NOTE_BUDGET: usize = 16;

impl ForeignScanCheckpointCache {
    /// Clone the checkpoint for `key`, if present, marking it most recently
    /// used. The entry stays in the cache — see the type-level concurrency
    /// note — and the clone is CHEAP: the notes are an `Arc<[ShieldedNote]>`,
    /// so the caller shares the cached allocation instead of deep-copying it
    /// (the old `Vec` clone transiently doubled the entry's memory, #4313
    /// review finding d6b7be21f4a4).
    fn load(&self, key: &[u8; 32]) -> Option<ForeignScanCheckpoint> {
        let mut map = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.iter().position(|(k, _)| k == key).map(|i| {
            let entry = map.remove(i);
            let checkpoint = entry.1.clone();
            map.push(entry);
            checkpoint
        })
    }

    /// Insert/replace the checkpoint for `key` as most recently used,
    /// evicting the least recently used entry beyond
    /// [`FOREIGN_SCAN_CHECKPOINT_CAP`]. Monotonic: an existing entry is only
    /// replaced by one whose `resume_position` is at least as far along, so
    /// no writer can rewind another's progress.
    ///
    /// Bounded: a checkpoint retaining more than
    /// [`FOREIGN_SCAN_CHECKPOINT_NOTE_BUDGET`] notes keeps only the budget's
    /// HIGHEST-VALUE notes (via [`bound_retained_notes`]) — and its
    /// `resume_position` still advances, so budget-exhausted retries always
    /// make progress. Refusing the save whole (the previous repair of
    /// finding d6b7be21f4a4) capped memory but froze the position: with an
    /// over-budget note set below the resume point, EVERY save was refused,
    /// each retry reloaded the same old checkpoint and rescanned the same
    /// window, and a funding note beyond that window became permanently
    /// unreachable (#4313 review finding df7d9c0f41ab). See
    /// [`FOREIGN_SCAN_CHECKPOINT_NOTE_BUDGET`] for why dropping only the
    /// lowest-value notes cannot change a claim's outcome.
    fn save(&self, key: [u8; 32], checkpoint: ForeignScanCheckpoint) {
        let checkpoint = bound_retained_notes(checkpoint);
        let mut map = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(i) = map.iter().position(|(k, _)| k == &key) {
            if map[i].1.resume_position > checkpoint.resume_position {
                return;
            }
            map.remove(i);
        }
        while map.len() >= FOREIGN_SCAN_CHECKPOINT_CAP {
            map.remove(0);
        }
        map.push((key, checkpoint));
    }
}

/// Bound a checkpoint's retained notes to the
/// [`FOREIGN_SCAN_CHECKPOINT_NOTE_BUDGET`] HIGHEST-VALUE ones, keeping the
/// resume position intact. A within-budget checkpoint passes through
/// untouched (sharing its allocation — the common path allocates nothing).
///
/// Dropping only the lowest-value notes is CLAIM-LOSSLESS: note selection is
/// largest-value-first (`note_selection::select_notes`), and one claim spends
/// its notes inside a single transition whose action count is structurally
/// capped at `max_shielded_transition_actions` — which the budget covers
/// (pinned by `checkpoint_note_budget_covers_a_full_claim_bundle`), and each
/// action spends at most one note. The k highest-value notes therefore
/// dominate every subset a bundle could spend: any denomination coverable
/// from the full set is coverable from the retained set, so — unlike the
/// blind truncation the d6b7be21f4a4 round rejected — this bound can never
/// fail a genuinely funded claim. Value the dropped dust represented is
/// value no single bundle could have spent anyway.
///
/// Ties break toward the LOWER position, making the retained set a
/// deterministic function of the full set under a total order — so bounding
/// is merge-exact across passes: re-bounding a previously bounded set plus
/// new finds yields exactly what bounding the full set once would have.
fn bound_retained_notes(checkpoint: ForeignScanCheckpoint) -> ForeignScanCheckpoint {
    if checkpoint.notes.len() <= FOREIGN_SCAN_CHECKPOINT_NOTE_BUDGET {
        return checkpoint;
    }
    let mut notes: Vec<ShieldedNote> = checkpoint.notes.iter().cloned().collect();
    notes.sort_by(|a, b| b.value.cmp(&a.value).then(a.position.cmp(&b.position)));
    notes.truncate(FOREIGN_SCAN_CHECKPOINT_NOTE_BUDGET);
    // Back to position order: carried notes are position-filtered against the
    // aligned resume start on load, and the scan's returned set stays in
    // discovery order.
    notes.sort_by_key(|n| n.position);
    ForeignScanCheckpoint {
        resume_position: checkpoint.resume_position,
        notes: notes.into(),
    }
}

/// Deterministic checkpoint key for a foreign one-time key. Domain-separated
/// from `one_time_claim_record_key` (operations.rs) so the two keyspaces can
/// never alias, and hashed so the raw FVK bytes are not retained in the map.
fn foreign_scan_checkpoint_key(fvk: &grovedb_commitment_tree::FullViewingKey) -> [u8; 32] {
    use dashcore::hashes::sha256;

    let mut preimage = Vec::with_capacity(96 + 44);
    preimage.extend_from_slice(b"platform-wallet:foreign-scan-checkpoint:v1");
    preimage.extend_from_slice(&fvk.to_bytes());
    sha256::Hash::hash(&preimage).to_byte_array()
}

/// Build the checkpoint to persist after covering the tree through
/// `scanned_through`: only notes on immutable, fully-consumed chunks
/// (position strictly below the resume point) are carried — notes inside the
/// mutable buffer chunk are re-derived on the next pass.
///
/// `carried` is the note slice inherited from the loaded checkpoint (every
/// position strictly below the pass's aligned start, hence below
/// `scanned_through`); `new_found` is what THIS pass decrypted. When the pass
/// found nothing on an immutable chunk the carried `Arc` is reused as-is —
/// no allocation, and the cache keeps sharing the same slice the scan read.
fn foreign_scan_checkpoint_below(
    scanned_through: u64,
    carried: &Arc<[ShieldedNote]>,
    new_found: &[ShieldedNote],
) -> ForeignScanCheckpoint {
    let mut new_below = new_found
        .iter()
        .filter(|n| n.position < scanned_through)
        .peekable();
    let notes: Arc<[ShieldedNote]> = if new_below.peek().is_none() {
        Arc::clone(carried)
    } else {
        carried.iter().chain(new_below).cloned().collect()
    };
    ForeignScanCheckpoint {
        resume_position: scanned_through,
        notes,
    }
}

/// Transiently scan the shielded-note set for a FOREIGN Orchard key (the
/// L2-invitation *claim* path).
///
/// Streams the on-chain encrypted notes with `ivk` as the driver key and
/// collects every note that decrypts under it into a store [`ShieldedNote`]
/// (position, cmx, per-`fvk` nullifier, value, and the 115-byte serialized
/// note). Unlike the regular sync path this touches NO store: the notes belong
/// to a one-time invitation spending key that is not tracked in any subwallet,
/// so they are re-derived from the network on demand and never persisted here.
///
/// The scan stops early as soon as the accumulated value reaches
/// `stop_at_value` — a one-time invitation key holds exactly its funding, so
/// there is no reason to keep streaming past the note(s) that fund it. If the
/// key's value never reaches `stop_at_value`, the tree is scanned to the tip
/// and whatever was found is returned; the caller's note selection then
/// surfaces the typed insufficient-value error.
///
/// Note: shielded notes are indexed by tree POSITION and this tree exposes no
/// height→position oracle (a chunk's `block_height` is the proof-tip height, not
/// a per-note inclusion height — see [`ShieldedChunkBatch`]), so a caller's
/// birth-height hint cannot seed the scan start. The rescan bound is instead a
/// coordinator-owned [`ForeignScanCheckpoint`] (in `checkpoints` — see
/// [`ForeignScanCheckpointCache`] for the chain-isolation and
/// cancellation-safety contract): the first scan for a key covers the
/// full history from position 0 (never risking a missed note), and every later
/// scan for the SAME key resumes past the immutable chunks it already covered —
/// so a valid-but-unfunded invitation key costs bounded work per attempt,
/// never a restart (#4313 review finding d19c5cf84a9f).
/// Progress is checkpointed even when the stream errors mid-scan, so an
/// interrupted retry resumes rather than restarting. Same-key calls are
/// serialized by the caller's per-FVK claim guard, so two scans never
/// interleave on one key.
///
/// Each ATTEMPT is additionally budgeted at [`FOREIGN_SCAN_BATCH_BUDGET`]
/// stream batches (#4306): exhausting the budget before the value is covered
/// checkpoints the position reached and returns the retryable
/// [`PlatformWalletError::ShieldedForeignScanBudgetExhausted`] instead of
/// scanning on — hosts render it as "still searching, retry", never as an
/// invalid or unfunded invitation.
///
/// Retained MEMORY is bounded independently of the work bound
/// ([`FOREIGN_SCAN_CHECKPOINT_NOTE_BUDGET`], #4313 review finding
/// d6b7be21f4a4): an inviter who floods the published invitation address
/// with many small notes cannot pin them all in the checkpoint — the
/// checkpoint keeps the budget's highest-value notes (a set that dominates
/// anything one claim bundle could spend — see [`bound_retained_notes`])
/// while resume progress still compounds across retries (#4313 review
/// finding df7d9c0f41ab).
///
/// [`ShieldedChunkBatch`]: dash_sdk::platform::shielded::notes_sync::types::ShieldedChunkBatch
pub(crate) async fn scan_notes_for_foreign_key(
    sdk: &Arc<dash_sdk::Sdk>,
    checkpoints: &ForeignScanCheckpointCache,
    fvk: &grovedb_commitment_tree::FullViewingKey,
    ivk: &grovedb_commitment_tree::IncomingViewingKey,
    stop_at_value: u64,
) -> Result<Vec<ShieldedNote>, PlatformWalletError> {
    use grovedb_commitment_tree::PreparedIncomingViewingKey;

    let checkpoint_key = foreign_scan_checkpoint_key(fvk);
    let (carried, resume_position) = match checkpoints.load(&checkpoint_key) {
        Some(cp) => (cp.notes, cp.resume_position),
        None => (Arc::from(Vec::new()), 0),
    };

    // The stream start must sit on an on-chain MMR chunk boundary; align DOWN
    // so a resume can only over-scan, never skip. Checkpointed notes at/above
    // the aligned start would be re-found by the rescan below — drop them so
    // they cannot duplicate (defensive: persisted resume positions are already
    // chunk-aligned and their notes strictly below, so the filtered copy is
    // only ever materialized on that impossible path; the ordinary path keeps
    // sharing the cache's own allocation).
    let aligned_start = (resume_position / CHUNK_SIZE) * CHUNK_SIZE;
    let carried: Arc<[ShieldedNote]> = if carried.iter().any(|n| n.position >= aligned_start) {
        carried
            .iter()
            .filter(|n| n.position < aligned_start)
            .cloned()
            .collect()
    } else {
        carried
    };
    let total: u64 = carried
        .iter()
        .fold(0u64, |acc, n| acc.saturating_add(n.value));

    if aligned_start > 0 {
        debug!(
            aligned_start,
            checkpointed_notes = carried.len(),
            checkpointed_value = total,
            "Foreign-key scan resuming from coordinator-owned checkpoint"
        );
    }

    // Checkpointed notes already cover the requested value: no network work.
    // Safe because note contents at a scanned position are immutable
    // (append-only tree) and spent-ness is not decided here — the caller's
    // selection/preflight re-verifies nullifier status against the chain,
    // exactly as it does for freshly scanned notes.
    if total >= stop_at_value && !carried.is_empty() {
        checkpoints.save(
            checkpoint_key,
            foreign_scan_checkpoint_below(aligned_start, &carried, &[]),
        );
        return Ok(carried.to_vec());
    }

    let prepared = PreparedIncomingViewingKey::new(ivk);
    let stream = sync_shielded_notes_stream(sdk, &prepared, aligned_start, None);
    scan_foreign_stream_with_budget(
        stream,
        checkpoints,
        checkpoint_key,
        fvk,
        stop_at_value,
        aligned_start,
        carried,
        total,
        FOREIGN_SCAN_BATCH_BUDGET,
    )
    .await
}

/// The budgeted consumption loop of [`scan_notes_for_foreign_key`], generic
/// over the batch stream so the budget/checkpoint behavior is unit-testable
/// without a network (`sync_shielded_notes_stream` is the sole production
/// stream).
///
/// Consumes at most `batch_budget` batches per call. Exhausting the budget
/// before the value is covered checkpoints `scanned_through` and returns the
/// RETRYABLE [`PlatformWalletError::ShieldedForeignScanBudgetExhausted`] — the
/// next attempt resumes from the checkpoint, so attempts compound (see
/// [`FOREIGN_SCAN_BATCH_BUDGET`] for the #4306 threat model). A partial
/// (buffer) batch is end-of-stream, so it never trips the budget — an
/// exhausted-tree scan returns `Ok` with whatever was found, exactly as
/// before.
///
/// `carried` is the (shared, read-only) note slice from the loaded
/// checkpoint; this pass's own finds accumulate in a separate vector and the
/// two are only combined when a checkpoint is saved or the scan completes.
/// Every save is subject to the retained-note budget — see
/// [`ForeignScanCheckpointCache::save`]: an over-budget save is bounded to
/// the highest-value notes with its position intact, so retries always
/// resume past the window this attempt covered.
#[allow(clippy::too_many_arguments)]
async fn scan_foreign_stream_with_budget<St, E>(
    stream: St,
    checkpoints: &ForeignScanCheckpointCache,
    checkpoint_key: [u8; 32],
    fvk: &grovedb_commitment_tree::FullViewingKey,
    stop_at_value: u64,
    aligned_start: u64,
    carried: Arc<[ShieldedNote]>,
    mut total: u64,
    batch_budget: u64,
) -> Result<Vec<ShieldedNote>, PlatformWalletError>
where
    St: futures::Stream<
        Item = Result<dash_sdk::platform::shielded::notes_sync::types::ShieldedChunkBatch, E>,
    >,
    E: std::fmt::Display,
{
    futures::pin_mut!(stream);

    // How far this pass has FULLY covered the tree: advanced past the end of
    // every immutable full chunk consumed, held AT a partial (buffer) chunk's
    // `start_index` because that chunk may still receive notes.
    let mut scanned_through = aligned_start;
    let mut batches_consumed: u64 = 0;
    let mut new_found: Vec<ShieldedNote> = Vec::new();
    while let Some(batch) = stream.next().await {
        let batch = match batch {
            Ok(batch) => batch,
            Err(e) => {
                // Persist partial progress: the retry that follows this error
                // resumes here instead of re-paying the whole scan.
                checkpoints.save(
                    checkpoint_key,
                    foreign_scan_checkpoint_below(scanned_through, &carried, &new_found),
                );
                return Err(PlatformWalletError::ShieldedSyncFailed(e.to_string()));
            }
        };
        let batch_is_partial = batch.is_partial;
        scanned_through = if batch_is_partial {
            batch.start_index
        } else {
            batch.start_index + batch.notes.len() as u64
        };
        for dn in batch.decrypted {
            let value = dn.note.value().inner();
            let nullifier = dn.note.nullifier(fvk).to_bytes();
            new_found.push(ShieldedNote {
                position: dn.position,
                cmx: dn.cmx,
                nullifier,
                block_height: batch.block_height,
                is_spent: false,
                value,
                note_data: serialize_note(&dn.note),
            });
            total = total.saturating_add(value);
        }
        // A one-time key holds exactly its funding — stop once it's covered.
        if total >= stop_at_value {
            break;
        }
        // Per-attempt work bound (#4306). Checked AFTER the value test so a
        // budget's final batch covering the value still completes normally,
        // and never on a partial batch — that is end-of-stream, where the
        // ordinary exhausted-tree return below is the right outcome.
        batches_consumed += 1;
        if !batch_is_partial && batches_consumed >= batch_budget {
            checkpoints.save(
                checkpoint_key,
                foreign_scan_checkpoint_below(scanned_through, &carried, &new_found),
            );
            return Err(PlatformWalletError::ShieldedForeignScanBudgetExhausted {
                scanned_through,
            });
        }
    }

    checkpoints.save(
        checkpoint_key,
        foreign_scan_checkpoint_below(scanned_through, &carried, &new_found),
    );
    let mut found = carried.to_vec();
    found.append(&mut new_found);
    Ok(found)
}

/// One decrypted note discovered during a sync pass.
#[derive(Clone)]
struct DiscoveredNote {
    position: u64,
    cmx: [u8; 32],
    note: OrchardNote,
    /// Proven platform height of the chunk that surfaced this note —
    /// per-batch, matching [`RecoveredOutgoing::block_height`], so that
    /// one bundle's incoming change and OVK-recovered send carry the
    /// same height and cluster together in the activity deriver.
    block_height: u64,
}

/// One outgoing (sent) note recovered via OVK during a sync pass.
///
/// Holds the recovered `(note, recipient, memo)` plus the block height
/// the output appeared at; converted into a
/// [`super::store::ShieldedOutgoingNote`] when recorded (the `cmx`
/// primary key is derived from `note.commitment()` at record time).
#[derive(Clone)]
struct RecoveredOutgoing {
    note: OrchardNote,
    recipient: PaymentAddress,
    memo: [u8; dash_sdk::platform::shielded::DASH_MEMO_SIZE],
    block_height: u64,
}

// Suppress dead_code on `address` field — kept for future use
// (e.g. surfacing diversifier index per discovered note).
#[allow(dead_code)]
fn _unused_payment_address(_pa: PaymentAddress) {}

/// Serialize an Orchard note to bytes for storage.
///
/// Format: `recipient(43) || value(8 LE) || rho(32) || rseed(32)` = 115 bytes.
/// Must be kept in sync with `deserialize_note()` in operations.rs.
pub(super) fn serialize_note(note: &grovedb_commitment_tree::Note) -> Vec<u8> {
    let mut data = Vec::with_capacity(115);
    data.extend_from_slice(&note.recipient().to_raw_address_bytes());
    data.extend_from_slice(&note.value().inner().to_le_bytes());
    data.extend_from_slice(&note.rho().to_bytes());
    data.extend_from_slice(note.rseed().as_bytes());
    data
}

#[cfg(test)]
mod tests {
    use super::{apply_scanned_nullifier_spends, balances_across, ShieldedSyncSummary};
    use crate::changeset::ShieldedChangeSet;
    use crate::error::PlatformWalletError;
    use crate::wallet::shielded::keys::OrchardKeySet;
    use crate::wallet::shielded::shielded_identity_account_index;
    use crate::wallet::shielded::store::{
        InMemoryShieldedStore, ShieldedNote, ShieldedStore, SubwalletId,
    };
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use tokio::sync::RwLock;

    #[test]
    fn should_check_wallet_wide_balance_overflow() {
        let mut summary = ShieldedSyncSummary::default();
        assert_eq!(summary.balance_total().unwrap(), 0);
        summary.balances = BTreeMap::from([(0, u64::MAX - 1), (1, 1)]);
        assert_eq!(summary.balance_total().unwrap(), u64::MAX);
        summary.balances.insert(2, 1);
        assert!(matches!(summary.balance_total(),
            Err(PlatformWalletError::ShieldedStoreError(message))
                if message.contains("wallet-wide shielded balance exceeds u64")));
    }

    #[test]
    fn should_leave_identity_accounts_out_of_the_ordinary_balance() {
        let identity_account = shielded_identity_account_index(0).unwrap();
        let summary = ShieldedSyncSummary {
            balances: BTreeMap::from([(0, 100), (1, 50), (identity_account, 900)]),
            ..ShieldedSyncSummary::default()
        };
        assert_eq!(summary.ordinary_balance_total().unwrap(), 150);
        assert_eq!(summary.balance_total().unwrap(), 1_050);
    }

    #[test]
    fn should_report_zero_ordinary_balance_for_an_empty_summary() {
        let summary = ShieldedSyncSummary::default();
        assert_eq!(summary.ordinary_balance_total().unwrap(), 0);
    }

    #[test]
    fn should_check_ordinary_balance_overflow() {
        let identity_account = shielded_identity_account_index(0).unwrap();
        let mut summary = ShieldedSyncSummary {
            balances: BTreeMap::from([(0, u64::MAX - 1), (identity_account, u64::MAX)]),
            ..ShieldedSyncSummary::default()
        };
        // The identity account's balance does not count toward the overflow.
        assert_eq!(summary.ordinary_balance_total().unwrap(), u64::MAX - 1);
        summary.balances.insert(1, 2);
        assert!(matches!(summary.ordinary_balance_total(),
            Err(PlatformWalletError::ShieldedStoreError(message))
                if message.contains("wallet-wide shielded balance exceeds u64")));
    }

    #[tokio::test]
    async fn should_propagate_account_balance_overflow_from_sync_read() {
        let mut store = InMemoryShieldedStore::new();
        let mut note = received_note([1; 32], 0);
        note.value = u64::MAX;
        store.save_note(sub(0), &note).unwrap();
        note.nullifier = [2; 32];
        note.position = 1;
        note.value = 1;
        store.save_note(sub(0), &note).unwrap();
        let store = Arc::new(RwLock::new(store));
        let keys = OrchardKeySet::from_seed(&[0x42; 64], dashcore::Network::Testnet, 0)
            .unwrap()
            .viewing_keys();
        assert!(matches!(balances_across(&store, &[(sub(0), keys)]).await,
            Err(PlatformWalletError::ShieldedStoreError(message))
                if message.contains("exceeds u64")));
    }

    fn sub(account: u32) -> SubwalletId {
        SubwalletId::new([0xCC; 32], account)
    }

    /// Build a received (unspent) note carrying `nullifier` at `position`.
    fn received_note(nullifier: [u8; 32], position: u64) -> ShieldedNote {
        ShieldedNote {
            position,
            cmx: [0x11; 32],
            nullifier,
            block_height: 10,
            is_spent: false,
            value: 1_000,
            note_data: vec![0u8; 115],
        }
    }

    /// THE core Part-A guarantee: a note that was RECEIVED (persisted to
    /// the store) and is later SPENT — its nullifier surfacing on a
    /// scanned action in a *subsequent* chunk/pass — is marked
    /// `is_spent` purely through the note-scan spend-detection path
    /// (`apply_scanned_nullifier_spends`). No nullifier-sync, no SDK
    /// call, no checkpoint: just the persisted note's nullifier matched
    /// against the scanned-action nullifier set.
    #[test]
    fn received_then_later_spent_note_is_marked_spent_via_scan() {
        let mut store = InMemoryShieldedStore::new();
        let id = sub(0);
        let owned_nf = [0xAB; 32];

        // Earlier chunk/pass: the note is received and persisted. (In the
        // real loop this is the `save_note` of a trial-decrypted note,
        // which must run before any nullifier replay.)
        store.save_note(id, &received_note(owned_nf, 5)).unwrap();
        assert_eq!(store.get_unspent_notes(id).unwrap().len(), 1);

        // A LATER scanned chunk surfaces a batch of action nullifiers.
        // One of them is `owned_nf` (this note's spend); the rest belong
        // to dummy/padding actions or other wallets and must be no-ops.
        let scanned_nullifiers = [[0x01; 32], owned_nf, [0x02; 32]];
        let mut changeset = ShieldedChangeSet::default();

        let newly_spent = apply_scanned_nullifier_spends(
            &mut store,
            &[id],
            scanned_nullifiers.iter(),
            &mut changeset,
        )
        .expect("scan-based spend detection should not error");

        // The note is now spent — detected entirely via the scan path.
        assert_eq!(newly_spent.get(&id).copied(), Some(1));
        assert!(
            store.get_unspent_notes(id).unwrap().is_empty(),
            "received-then-spent note must no longer be unspent"
        );
        let all = store.get_all_notes(id).unwrap();
        assert_eq!(all.len(), 1);
        assert!(all[0].is_spent, "note must be flagged is_spent");

        // The spend is recorded on the changeset for the persister, and
        // ONLY the owned nullifier (the dummies did not match).
        let recorded = changeset.nullifiers_spent.get(&id).expect("spend recorded");
        assert_eq!(recorded.as_slice(), &[owned_nf]);

        // A re-scan that surfaces the same nullifier again is idempotent:
        // `mark_spent` returns false for the already-spent note, so no new
        // spend is reported.
        let mut changeset2 = ShieldedChangeSet::default();
        let again = apply_scanned_nullifier_spends(
            &mut store,
            &[id],
            scanned_nullifiers.iter(),
            &mut changeset2,
        )
        .unwrap();
        assert!(
            again.is_empty(),
            "re-detecting an already-spent note must be a no-op"
        );
        assert!(changeset2.nullifiers_spent.is_empty());
    }

    /// Same-scan case: a note received earlier in the SAME pass (already
    /// persisted by the time the nullifier replay runs) and spent by an
    /// action in that same scan is still caught — the replay looks the
    /// nullifier up in the persisted store, not just this pass's
    /// freshly-decrypted set.
    #[test]
    fn note_received_and_spent_in_same_scan_is_marked_spent() {
        let mut store = InMemoryShieldedStore::new();
        let id = sub(0);
        let owned_nf = [0xCD; 32];

        // Receipt persisted first (mirrors the save-loop running before
        // the replay within one `sync_notes_across` pass).
        store.save_note(id, &received_note(owned_nf, 0)).unwrap();

        // The same pass's scanned actions include this note's spend.
        let scanned = [owned_nf];
        let mut changeset = ShieldedChangeSet::default();
        let newly_spent =
            apply_scanned_nullifier_spends(&mut store, &[id], scanned.iter(), &mut changeset)
                .unwrap();

        assert_eq!(newly_spent.get(&id).copied(), Some(1));
        assert!(store.get_unspent_notes(id).unwrap().is_empty());
    }

    /// Scanned nullifiers the wallet does not own (every action belongs to
    /// other wallets / dummies) never touch this subwallet's notes.
    #[test]
    fn unowned_scanned_nullifiers_are_noops() {
        let mut store = InMemoryShieldedStore::new();
        let id = sub(0);
        store.save_note(id, &received_note([0x55; 32], 0)).unwrap();

        let scanned = [[0x01; 32], [0x02; 32], [0x03; 32]];
        let mut changeset = ShieldedChangeSet::default();
        let newly_spent =
            apply_scanned_nullifier_spends(&mut store, &[id], scanned.iter(), &mut changeset)
                .unwrap();

        assert!(newly_spent.is_empty());
        assert_eq!(
            store.get_unspent_notes(id).unwrap().len(),
            1,
            "an unowned scanned nullifier must not spend our note"
        );
        assert!(changeset.nullifiers_spent.is_empty());
    }

    /// Spend detection is scoped per subwallet: two subwallets each own a
    /// note, and only the one whose nullifier appears in the scan is
    /// marked spent.
    #[test]
    fn scan_spend_detection_is_per_subwallet() {
        let mut store = InMemoryShieldedStore::new();
        let a = sub(0);
        let b = sub(1);
        let nf_a = [0xA0; 32];
        let nf_b = [0xB0; 32];
        store.save_note(a, &received_note(nf_a, 0)).unwrap();
        store.save_note(b, &received_note(nf_b, 1)).unwrap();

        // Only subwallet A's nullifier is on-chain this scan.
        let scanned = [nf_a];
        let mut changeset = ShieldedChangeSet::default();
        let newly_spent =
            apply_scanned_nullifier_spends(&mut store, &[a, b], scanned.iter(), &mut changeset)
                .unwrap();

        assert_eq!(newly_spent.get(&a).copied(), Some(1));
        assert!(!newly_spent.contains_key(&b));
        assert!(store.get_unspent_notes(a).unwrap().is_empty());
        assert_eq!(store.get_unspent_notes(b).unwrap().len(), 1);
    }

    /// Note at `position` worth `value` (checkpoint tests don't care about
    /// nullifiers).
    fn note_at(position: u64, value: u64) -> ShieldedNote {
        ShieldedNote {
            position,
            cmx: [0x22; 32],
            nullifier: [0x33; 32],
            block_height: 10,
            is_spent: false,
            value,
            note_data: vec![0u8; 115],
        }
    }

    /// The checkpoint carries only notes on immutable, fully-consumed chunks
    /// (position strictly below the resume point); buffer-chunk notes are
    /// dropped so the rescan of that chunk cannot duplicate them. Carried
    /// notes (inherited from the loaded checkpoint, always below the pass's
    /// start) pass through ahead of this pass's finds.
    #[test]
    fn foreign_scan_checkpoint_below_drops_buffer_chunk_notes() {
        let carried: std::sync::Arc<[super::ShieldedNote]> = vec![note_at(5, 100)].into();
        let new_found = vec![note_at(2047, 200), note_at(2048, 300)];

        let cp = super::foreign_scan_checkpoint_below(2048, &carried, &new_found);

        assert_eq!(cp.resume_position, 2048);
        let positions: Vec<u64> = cp.notes.iter().map(|n| n.position).collect();
        assert_eq!(
            positions,
            vec![5, 2047],
            "the note AT the resume position sits in the still-mutable buffer \
             chunk and must be re-derived next pass, not carried"
        );
    }

    /// When a pass finds nothing new below the resume point, the built
    /// checkpoint reuses the carried allocation instead of copying it — the
    /// repeated no-hit rescans of an unfunded key allocate nothing per save.
    #[test]
    fn foreign_scan_checkpoint_below_reuses_the_carried_allocation_when_nothing_is_new() {
        let carried: std::sync::Arc<[super::ShieldedNote]> =
            vec![note_at(5, 100), note_at(7, 200)].into();
        // The only new note sits AT the resume position (buffer chunk) and is
        // dropped, so nothing new survives the filter.
        let new_found = vec![note_at(4096, 300)];

        let cp = super::foreign_scan_checkpoint_below(4096, &carried, &new_found);

        assert_eq!(cp.resume_position, 4096);
        assert!(
            std::sync::Arc::ptr_eq(&cp.notes, &carried),
            "no new below-resume note: the checkpoint must share the carried \
             allocation, not deep-copy it"
        );
    }

    /// Checkpoint cache semantics: load clones without removing, save
    /// replaces monotonically, and the least-recently-used entry is evicted
    /// beyond the cap.
    #[test]
    fn foreign_scan_checkpoint_cache_load_save_and_evict() {
        let cache = super::ForeignScanCheckpointCache::default();
        let key = |i: u8| -> [u8; 32] { [0xE0 + i; 32] };
        let cp = |resume: u64| super::ForeignScanCheckpoint {
            resume_position: resume,
            notes: vec![note_at(1, 42)].into(),
        };

        // Missing key: nothing to load.
        assert!(cache.load(&key(0)).is_none());

        // Round-trip: save then load returns the entry WITHOUT removing it —
        // a caller cancelled after a load must leave the checkpoint intact
        // for the next attempt (review finding cr-4808dde4).
        cache.save(key(0), cp(2048));
        let got = cache.load(&key(0)).expect("saved checkpoint");
        assert_eq!(got.resume_position, 2048);
        assert_eq!(got.notes.len(), 1);
        assert!(
            cache.load(&key(0)).is_some(),
            "load must NOT remove the entry (cancellation between load and \
             save would otherwise destroy the resume progress)"
        );

        // Save for an existing key replaces rather than duplicates…
        cache.save(key(0), cp(4096));
        let got = cache.load(&key(0)).expect("replaced checkpoint");
        assert_eq!(got.resume_position, 4096, "farther save must win");
        // …but only monotonically: a stale writer cannot rewind progress.
        cache.save(key(0), cp(2048));
        let got = cache.load(&key(0)).expect("checkpoint after stale save");
        assert_eq!(
            got.resume_position, 4096,
            "an older resume position must never replace a newer one"
        );

        // Fill one past the cap with fresh keys: the oldest entry is evicted,
        // the rest live.
        let n = super::FOREIGN_SCAN_CHECKPOINT_CAP as u8 + 1;
        let cache = super::ForeignScanCheckpointCache::default();
        for i in 0..n {
            cache.save(key(i), cp(u64::from(i) * 2048));
        }
        assert!(
            cache.load(&key(0)).is_none(),
            "least-recently-used entry must be evicted beyond the cap"
        );
        for i in 1..n {
            assert!(
                cache.load(&key(i)).is_some(),
                "entry {i} must survive the eviction"
            );
        }
    }

    /// The retained-note budget (#4313 review findings d6b7be21f4a4 +
    /// df7d9c0f41ab): an untrusted inviter controls how many notes decrypt
    /// under a published invitation key, so a checkpoint whose note set
    /// exceeds [`super::FOREIGN_SCAN_CHECKPOINT_NOTE_BUDGET`] is bounded to
    /// the BUDGET HIGHEST-VALUE notes — while its resume position advances
    /// normally. (The earlier refuse-whole behavior capped memory but froze
    /// the resume position: with an over-budget note set below the resume
    /// point, every save was refused and budget-exhausted retries rescanned
    /// the same window forever.) Dropping only the LOWEST-value notes is
    /// claim-lossless: selection is largest-value-first and one claim bundle
    /// can spend at most `max_shielded_transition_actions` (≤ the budget)
    /// notes, so the retained set dominates every selectable subset.
    #[test]
    fn an_over_budget_save_retains_the_highest_value_notes_and_advances() {
        let budget = super::FOREIGN_SCAN_CHECKPOINT_NOTE_BUDGET;
        let cache = super::ForeignScanCheckpointCache::default();
        let key = [0xAA; 32];

        // AT the budget: retained in full, untouched.
        let at_budget: std::sync::Arc<[super::ShieldedNote]> =
            (0..budget as u64).map(|i| note_at(i, i + 1)).collect();
        cache.save(
            key,
            super::ForeignScanCheckpoint {
                resume_position: 2048,
                notes: at_budget,
            },
        );
        let bounded = cache.load(&key).expect("a within-budget save is retained");
        assert_eq!(bounded.notes.len(), budget);

        // OVER the budget (distinct values 1..=budget+4): the save keeps the
        // budget highest-value notes, drops the dust, and ADVANCES the entry.
        let over: std::sync::Arc<[super::ShieldedNote]> =
            (0..budget as u64 + 4).map(|i| note_at(i, i + 1)).collect();
        cache.save(
            key,
            super::ForeignScanCheckpoint {
                resume_position: 4096,
                notes: over,
            },
        );
        let after = cache.load(&key).expect("the bounded save must be stored");
        assert_eq!(
            after.resume_position, 4096,
            "a bounded save must advance the resume position"
        );
        assert_eq!(
            after.notes.len(),
            budget,
            "no cached entry may ever exceed the retained-note budget"
        );
        assert!(
            after.notes.iter().all(|n| n.value >= 5),
            "the retained notes must be the highest-value ones (values 1..=4 dropped)"
        );
        let positions: Vec<u64> = after.notes.iter().map(|n| n.position).collect();
        let mut sorted = positions.clone();
        sorted.sort_unstable();
        assert_eq!(
            positions, sorted,
            "the bounded set stays in position order for the resume-chain filter"
        );

        // EQUAL values: the tie breaks deterministically toward the LOWER
        // position, so re-bounding a bounded set plus new finds equals
        // bounding the full set once (iterative top-k is merge-exact under
        // a total order).
        let ties = [0xBB; 32];
        let tied: std::sync::Arc<[super::ShieldedNote]> =
            (0..budget as u64 + 1).map(|i| note_at(i, 7)).collect();
        cache.save(
            ties,
            super::ForeignScanCheckpoint {
                resume_position: 2048,
                notes: tied,
            },
        );
        let tied_after = cache.load(&ties).expect("bounded tie save is stored");
        assert_eq!(tied_after.notes.len(), budget);
        assert!(
            tied_after.notes.iter().all(|n| n.position < budget as u64),
            "on equal value the lower position wins deterministically"
        );

        // Monotonicity is unchanged: a stale over-budget writer cannot
        // rewind an advanced entry.
        let stale: std::sync::Arc<[super::ShieldedNote]> =
            (0..budget as u64 + 4).map(|i| note_at(i, i + 1)).collect();
        cache.save(
            key,
            super::ForeignScanCheckpoint {
                resume_position: 2048,
                notes: stale,
            },
        );
        assert_eq!(
            cache.load(&key).expect("entry survives").resume_position,
            4096,
            "an older resume position must never replace a newer one"
        );
    }

    /// The dominance argument behind bounded retention requires the budget
    /// to cover every note one claim bundle could spend: a single
    /// transition holds at most `max_shielded_transition_actions` actions,
    /// and each action spends at most one note. If a version bump ever
    /// raises that cap past the budget, retention could drop a note a
    /// wider bundle could have spent — this pin forces the budget to be
    /// revisited together with the cap.
    #[test]
    fn checkpoint_note_budget_covers_a_full_claim_bundle() {
        let latest = dpp::version::PlatformVersion::latest();
        assert!(
            super::FOREIGN_SCAN_CHECKPOINT_NOTE_BUDGET
                >= latest.system_limits.max_shielded_transition_actions as usize,
            "FOREIGN_SCAN_CHECKPOINT_NOTE_BUDGET ({}) must cover the structural \
             action cap ({}) or bounded retention could forget a spendable note",
            super::FOREIGN_SCAN_CHECKPOINT_NOTE_BUDGET,
            latest.system_limits.max_shielded_transition_actions
        );
    }

    /// `load` must hand back a handle onto the CACHED allocation, not a deep
    /// copy of it — the old `Vec` clone transiently doubled an entry's
    /// memory while the cached original stayed live (#4313 review finding
    /// d6b7be21f4a4). Two loads sharing one allocation pins the
    /// representation.
    #[test]
    fn load_shares_the_cached_notes_allocation() {
        let cache = super::ForeignScanCheckpointCache::default();
        let key = [0xCC; 32];
        cache.save(
            key,
            super::ForeignScanCheckpoint {
                resume_position: 2048,
                notes: vec![note_at(1, 42), note_at(2, 43)].into(),
            },
        );

        let first = cache.load(&key).expect("saved checkpoint");
        let second = cache.load(&key).expect("entry survives loads");
        assert!(
            std::sync::Arc::ptr_eq(&first.notes, &second.notes),
            "load must share the cached note allocation, not deep-copy it"
        );
    }

    /// Chain isolation: the cache is an instance owned by ONE coordinator
    /// (one network, one tree store), so the same foreign key checkpointed
    /// through one coordinator must be invisible to another — a resume
    /// position computed against one chain's tree can never skip a funded
    /// note at an earlier position on a different chain (review findings
    /// 6118148e4547 / cr-4d2aa8ce; covers two devnets that share
    /// `Network::Devnet`).
    #[test]
    fn foreign_scan_checkpoints_do_not_cross_cache_instances() {
        let mainnet_like = super::ForeignScanCheckpointCache::default();
        let devnet_like = super::ForeignScanCheckpointCache::default();
        let key = [0xAB; 32];

        mainnet_like.save(
            key,
            super::ForeignScanCheckpoint {
                resume_position: 4096,
                notes: vec![note_at(1, 42)].into(),
            },
        );

        assert!(
            devnet_like.load(&key).is_none(),
            "a checkpoint saved through one coordinator's cache must not be \
             visible through another's"
        );
        assert_eq!(
            mainnet_like
                .load(&key)
                .expect("own checkpoint stays visible")
                .resume_position,
            4096
        );
    }
}

/// OVK outgoing-note recovery: round-trip a real Orchard output
/// encrypted with the wallet's OVK back into a `ShieldedOutgoingNote`.
///
/// These tests exercise the exact client-side recovery primitive the
/// scan calls (`dash_sdk::platform::shielded::try_recover_outgoing_note`)
/// plus the store record path (`record_outgoing_note`) that
/// `sync_notes_across` drives — without standing up a live SDK / network
/// stream (the same way the Part-A tests exercise the extracted
/// `apply_scanned_nullifier_spends` helper rather than the full async
/// `sync_notes_across`).
#[cfg(test)]
mod ovk_recovery_tests;

/// Budget/checkpoint behavior of the foreign-key claim scan (#4306):
/// per-attempt bound, retryable pause, resume-not-restart.
#[cfg(test)]
mod foreign_scan_budget_tests;

/// Round-trip guard for the Type 15 client pair: the shield builder's
/// serialized actions must trial-decrypt under the same keyset's IVK
/// (the chain stores them verbatim, so this covers the full path).
#[cfg(test)]
mod shield_decrypt_tests;

/// Sender-side mirror of `shield_decrypt_tests`: the shield builder's
/// serialized actions must OVK-recover (recipient, value, memo) under
/// the same keyset's outgoing viewing key and persist as an outgoing
/// note — the wallet's own send history reconstructed from chain data.
#[cfg(test)]
mod ovk_builder_roundtrip_tests;

/// Round-trip guard for the shielded note memo: a `ShieldedMemo` attached
/// to an output survives encryption and comes back out of both the IVK
/// full-decryption and the OVK send-history recovery primitives.
#[cfg(test)]
mod memo_roundtrip_tests;

/// Cancellation of a note-sync pass: a scan cut short keeps only its tree
/// progress and publishes nothing, a pre-scan cancel touches nothing, and
/// a later pass re-walks the prefix without re-appending it.
#[cfg(test)]
mod cancel_tests;

#[cfg(test)]
mod concurrent_sync_tests;

/// A pass that meets a gap between two fetched ranges publishes nothing, and
/// the next pass finds every note.
#[cfg(test)]
mod range_gap_tests;

/// Store-lock behaviour of a sync pass: short wallet operations must not
/// wait on its network I/O, and a superseded pass must not commit.
#[cfg(test)]
mod lock_contention_tests;
/// A pending spend whose input another transition spent is failed from the
/// action the scan reads for it, and one that landed is not.
#[cfg(test)]
mod spent_elsewhere_tests;
