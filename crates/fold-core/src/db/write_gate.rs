//! Bounded single-writer gate for background SQLite bookkeeping tasks.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, SemaphorePermit};

/// Upper bound on queued non-idempotent background SQLite write tasks
/// (search access tracking, search token accounting, provider error recording).
pub const DEFAULT_MAX_PENDING_BG_WRITES: usize = 1_000;

/// Single-writer gate for background SQLite bookkeeping tasks.
///
/// Serializes background writes through a 1-permit semaphore so queued writes
/// hold at most one SQLite pool connection and cannot starve concurrent WAL
/// readers on small pools (such as the 3-connection low-memory profile).
///
/// Two admission policies:
/// - Idempotent timestamp/cleanup writes (`try_acquire_owned`): drop without
///   spawning when the gate is already busy.
/// - Accounted/queued writes (`try_reserve_queued`): wait behind the gate up
///   to `max_pending` tasks; above the cap, return `None` so callers log a
///   warning and drop the write rather than growing memory without bound.
#[derive(Clone)]
pub struct BackgroundWriteGate {
    semaphore: Arc<Semaphore>,
    pending: Arc<AtomicUsize>,
    max_pending: usize,
}

impl Default for BackgroundWriteGate {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_PENDING_BG_WRITES)
    }
}

impl BackgroundWriteGate {
    pub fn new(max_pending: usize) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(1)),
            pending: Arc::new(AtomicUsize::new(0)),
            max_pending,
        }
    }

    /// Non-blocking permit acquisition for idempotent writes (`last_used`,
    /// `last_used_at`, expired-session cleanup/extension). Returns `None` when
    /// another background write already holds the gate.
    pub fn try_acquire_owned(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.semaphore).try_acquire_owned().ok()
    }

    /// Reserve one queued slot up to `max_pending`. Returns `None` when the
    /// queue is full so callers can drop with a warning instead of spawning
    /// unbounded tasks.
    pub fn try_reserve_queued(&self) -> Option<QueuedWriteSlot> {
        let mut current = self.pending.load(Ordering::Acquire);
        loop {
            if current >= self.max_pending {
                return None;
            }
            match self.pending.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(QueuedWriteSlot {
                        semaphore: Arc::clone(&self.semaphore),
                        pending: Arc::clone(&self.pending),
                    });
                }
                Err(actual) => current = actual,
            }
        }
    }

    /// Current number of queued/in-flight accounted writes.
    pub fn pending_count(&self) -> usize {
        self.pending.load(Ordering::Acquire)
    }
}

/// RAII reservation for one queued background write. Decrements the pending
/// counter automatically when dropped (completion, cancellation, or panic).
pub struct QueuedWriteSlot {
    semaphore: Arc<Semaphore>,
    pending: Arc<AtomicUsize>,
}

impl QueuedWriteSlot {
    /// Wait for the single background-writer permit.
    pub async fn acquire(&self) -> Option<SemaphorePermit<'_>> {
        self.semaphore.acquire().await.ok()
    }
}

impl Drop for QueuedWriteSlot {
    fn drop(&mut self) {
        self.pending.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn try_acquire_owned_drops_when_gate_busy() {
        let gate = BackgroundWriteGate::new(4);
        let permit = gate.try_acquire_owned().expect("first permit succeeds");
        assert!(
            gate.try_acquire_owned().is_none(),
            "second non-blocking acquire must drop while gate is busy"
        );
        drop(permit);
        assert!(
            gate.try_acquire_owned().is_some(),
            "gate becomes available once permit is released"
        );
    }

    #[tokio::test]
    async fn queued_slots_enforce_cap_and_release_on_drop() {
        let gate = BackgroundWriteGate::new(2);
        let slot1 = gate.try_reserve_queued().expect("slot 1 reserved");
        let slot2 = gate.try_reserve_queued().expect("slot 2 reserved");
        assert_eq!(gate.pending_count(), 2);
        assert!(
            gate.try_reserve_queued().is_none(),
            "third reservation must be rejected at cap"
        );

        let permit = slot1.acquire().await.expect("slot 1 acquires permit");
        assert!(
            gate.try_acquire_owned().is_none(),
            "idempotent acquire sees gate busy while queued write holds permit"
        );
        drop(permit);
        drop(slot1);
        assert_eq!(gate.pending_count(), 1);

        let slot3 = gate
            .try_reserve_queued()
            .expect("slot freed after drop can be reserved again");
        assert_eq!(gate.pending_count(), 2);
        drop(slot2);
        drop(slot3);
        assert_eq!(gate.pending_count(), 0);
    }
}
