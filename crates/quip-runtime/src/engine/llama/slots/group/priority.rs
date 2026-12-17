//! A refused assignment can keep its place across a worker change.
//! Only the original gate can issue the opaque proof of a non-send.
use super::*;
use crate::engine::pool::workers::Rank;
use quip_agent::executor::PoolAdmission;
use std::{
    pin::Pin,
    sync::{
        Weak,
        atomic::{AtomicBool, Ordering},
    },
};

type RankedRoute = (usize, OpenAiProvider, Arc<dyn InferenceGate>, Attempt);

/// A completed or interrupted attempt must never obtain a new empty
/// lease and use that to claim that its earlier dispatch was unsent.
struct SingleUse {
    gate: Arc<dyn InferenceGate>,
    acquired: AtomicBool,
}

impl InferenceGate for SingleUse {
    fn acquire(&self) -> Result<Box<dyn Send>, String> {
        if self.acquired.swap(true, Ordering::AcqRel) {
            return Err("This assignment was already used.".into());
        }
        self.gate.acquire()
    }

    fn pool(&self) -> Option<&dyn PoolAdmission> {
        self.gate.pool()
    }

    fn check_dispatch(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        self.gate.check_dispatch()
    }

    fn reassign_before_send(&self) -> Option<Box<dyn Send>> {
        self.gate.reassign_before_send()
    }

    fn reassign_refused(&self) -> Option<Box<dyn Send>> {
        self.gate.reassign_refused()
    }
}

/// The caller keeps this alongside the route. It must not keep the
/// original reservation alive after the route itself has been dropped.
pub(in crate::engine) struct Attempt {
    gate: Weak<dyn InferenceGate>,
    rank: Rank,
}

/// Created only for a proven refusal. Dropping this object cancels the
/// wait even before route_retry gets its first poll.
pub(in crate::engine) struct Retry {
    rank: Rank,
    proof: Box<dyn Send>,
    parked: bool,
}

impl Retry {
    pub(super) fn resume(self) -> Result<(Rank, Box<dyn Send>), String> {
        let rank = if self.parked {
            self.rank
                .requeue()
                .ok_or("The worker queue closed during a settings hold.")?
        } else {
            self.rank
        };
        Ok((rank, self.proof))
    }

    pub(super) fn park(&mut self) {
        self.rank.park();
        self.parked = true;
    }
}

impl Attempt {
    /// Use immediately after a failed admission check, with its lease held.
    pub(in crate::engine) fn before_send(self) -> Option<Retry> {
        let proof = self.gate.upgrade()?.reassign_before_send()?;
        self.retry(proof)
    }

    /// A prepared request needs its own positive refusal from the provider.
    pub(in crate::engine) fn refused(self) -> Option<Retry> {
        let proof = self.gate.upgrade()?.reassign_refused()?;
        self.retry(proof)
    }

    pub(super) fn retry(self, proof: Box<dyn Send>) -> Option<Retry> {
        Some(Retry {
            rank: self.rank.requeue()?,
            proof,
            parked: false,
        })
    }
}

impl Group {
    pub(in crate::engine) async fn route_ranked(
        &self,
        request: Request,
        window: u64,
    ) -> Result<RankedRoute, String> {
        let rank = self
            .slots
            .rank(request, window)
            .map_err(|err| format!("Worker admission failed ({err:?})."))?;
        self.assign_ranked(rank).await
    }

    /// Drop the old lease, gate and provider before awaiting reassignment.
    /// The new worker always receives the exact original request.
    pub(in crate::engine) async fn route_retry(&self, retry: Retry) -> Result<RankedRoute, String> {
        let (rank, proof) = retry.resume()?;
        let result = self.assign_ranked(rank).await;
        drop(proof);
        result
    }

    async fn assign_ranked(&self, rank: Rank) -> Result<RankedRoute, String> {
        let (index, grant) = self
            .slots
            .wait_ranked(&rank)
            .await
            .map_err(|err| format!("Worker admission failed ({err:?})."))?;
        self.finish_ranked(index, grant, rank)
    }

    pub(super) fn finish_ranked(
        &self,
        index: usize,
        grant: crate::engine::pool::Reservation,
        rank: Rank,
    ) -> Result<RankedRoute, String> {
        let (index, provider, gate) = self.assignment(index, grant, rank.session())?;
        let gate: Arc<dyn InferenceGate> = Arc::new(SingleUse {
            gate,
            acquired: AtomicBool::new(false),
        });
        let attempt = Attempt {
            gate: Arc::downgrade(&gate),
            rank,
        };
        Ok((index, provider, gate, attempt))
    }
}

mod tests {
    use super::*;
    use crate::{
        capacity::elastic::ROOT_WINDOW,
        engine::pool::workers::tests::{pair, request},
    };
    use std::task::{Context, Waker};

    struct ProofGate {
        before: bool,
        proof: Arc<()>,
    }

    impl InferenceGate for ProofGate {
        fn acquire(&self) -> Result<Box<dyn Send>, String> {
            Ok(Box::new(()))
        }

        fn reassign_before_send(&self) -> Option<Box<dyn Send>> {
            self.before
                .then(|| Box::new(self.proof.clone()) as Box<dyn Send>)
        }

        fn reassign_refused(&self) -> Option<Box<dyn Send>> {
            (!self.before).then(|| Box::new(self.proof.clone()) as Box<dyn Send>)
        }
    }

    fn group() -> Group {
        Group {
            model: "fixture".into(),
            slots: pair(),
            stop: Default::default(),
            endpoints: Mutex::new(vec![None, None]),
            devices: vec![],
        }
    }

    #[tokio::test]
    async fn cancelling_an_unsent_retry_releases_its_proof_and_queue_position() {
        for before in [true, false] {
            let group = group();
            let proof = Arc::new(());
            let gate: Arc<dyn InferenceGate> = Arc::new(SingleUse {
                gate: Arc::new(ProofGate {
                    before,
                    proof: proof.clone(),
                }),
                acquired: AtomicBool::new(false),
            });
            let lease = gate.acquire().unwrap();
            let rank = group.slots.rank(request(), ROOT_WINDOW).unwrap();
            let (_, first) = group.slots.wait_ranked(&rank).await.unwrap();
            let (_, second) = group.slots.acquire(request()).await.unwrap();
            let attempt = Attempt {
                gate: Arc::downgrade(&gate),
                rank,
            };
            let retry = if before {
                attempt.before_send()
            } else {
                attempt.refused()
            }
            .unwrap();
            drop(lease);
            assert!(gate.acquire().is_err());
            drop(gate);
            assert_eq!(Arc::strong_count(&proof), 2);
            assert_eq!(group.queued(), 1);
            let mut pending = Box::pin(group.route_retry(retry));
            if before {
                assert!(
                    pending
                        .as_mut()
                        .poll(&mut Context::from_waker(Waker::noop()))
                        .is_pending()
                );
            }
            drop(pending);
            assert_eq!(group.queued(), 0);
            assert_eq!(Arc::strong_count(&proof), 1);
            drop((first, second));
        }
    }

    #[tokio::test]
    async fn no_retry_without_the_original_gates_matching_proof() {
        let group = group();
        let req = request();
        let gate: Arc<dyn InferenceGate> = Arc::new(ProofGate {
            before: false,
            proof: Arc::new(()),
        });
        let rank = group.slots.rank(req, ROOT_WINDOW).unwrap();
        let (_, first) = group.slots.wait_ranked(&rank).await.unwrap();
        let earlier = Attempt {
            gate: Arc::downgrade(&gate),
            rank,
        };
        let rank = group.slots.rank(req, ROOT_WINDOW).unwrap();
        let (_, second) = group.slots.wait_ranked(&rank).await.unwrap();
        let later = Attempt {
            gate: Arc::downgrade(&gate),
            rank,
        };
        assert!(earlier.before_send().is_none());
        drop(gate);
        assert!(later.refused().is_none());
        assert_eq!(group.queued(), 0);
        drop((first, second));
        assert!(group.route_ranked(req, 262_144).await.is_err());
        assert_eq!(group.queued(), 0);
    }
}
