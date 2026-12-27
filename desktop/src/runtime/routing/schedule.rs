//! Share four directory operations across all friends in a profile. Separate
//! start limits keep rapid negative answers from delaying explicit retries.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::sync::{Mutex, MutexGuard, Notify, Semaphore, SemaphorePermit};
use tokio::time::{Duration, Instant, sleep_until};

const LIMIT: usize = 4;
const INTERVAL: Duration = Duration::from_millis(500);
const REQUESTS: usize = 2;

pub struct Schedule {
    activity: Semaphore,
    background: Mutex<VecDeque<Instant>>,
    requested: Mutex<VecDeque<Instant>>,
}

impl Default for Schedule {
    fn default() -> Self {
        Self {
            activity: Semaphore::new(LIMIT),
            background: Mutex::default(),
            requested: Mutex::default(),
        }
    }
}

#[derive(Default)]
struct Signal {
    wake: Notify,
    pending: AtomicBool,
    requested: AtomicBool,
    queued_text: AtomicBool,
    started: OnceLock<Instant>,
    begin: Notify,
}

pub struct Retry {
    signal: Arc<Signal>,
    later: bool,
}

pub struct Ticket {
    signal: Arc<Signal>,
    confirmations: usize,
    confirm: bool,
}

pub fn ticket() -> (Retry, Ticket) {
    let signal = Arc::new(Signal::default());
    (
        Retry {
            signal: signal.clone(),
            later: false,
        },
        Ticket {
            signal,
            confirmations: 0,
            confirm: false,
        },
    )
}

impl Signal {
    fn start(&self) {
        if self.started.set(Instant::now()).is_ok() {
            self.begin.notify_one();
        }
    }
}

pub struct Budget(Arc<Signal>);
impl Budget {
    /// A click or a new message ends the background pause. Only a click
    /// can claim a priority turn while a lookup is waiting in the queue.
    pub async fn requested(&self) {
        while !self.0.requested.load(Ordering::Acquire)
            && !self.0.queued_text.load(Ordering::Acquire)
        {
            self.0.wake.notified().await;
        }
    }

    /// Only an explicit retry can replace a healthy listener. A new
    /// message must leave its published endpoints reachable.
    pub async fn replace_listener(&self) {
        while !self.0.requested.load(Ordering::Acquire) {
            self.0.wake.notified().await;
        }
    }

    /// Background work keeps its queue position until admission. The first
    /// manual request starts the same deadline even while the job is queued.
    pub async fn run<T>(&self, lookup: impl Future<Output = T>) -> Option<T> {
        // With 64 friends, four slots, ten-second operations and alternating
        // turns, one full background pass can require 320 seconds.
        let waiting = Duration::from_secs(360);
        let active = Duration::from_secs(26);
        let limit = async {
            if self.0.started.get().is_none()
                && tokio::time::timeout(waiting, self.0.begin.notified())
                    .await
                    .is_err()
            {
                return;
            }
            if let Some(at) = self.0.started.get() {
                sleep_until(*at + active).await;
            }
        };
        tokio::select! {
            biased;
            _ = limit => None,
            result = lookup => Some(result),
        }
    }
}

impl Retry {
    pub fn message(&self) {
        self.signal.queued_text.store(true, Ordering::Release);
        self.signal.wake.notify_one();
    }

    pub fn budget(&self) -> Budget {
        Budget(self.signal.clone())
    }
    /// Repeated clicks while queued share one turn. After admission, retain
    /// one further request for the next job if this one fails.
    pub fn request(&mut self) {
        if self.signal.requested.load(Ordering::Acquire) {
            self.later |= !self.signal.pending.load(Ordering::Acquire);
        } else {
            self.signal.start();
            self.signal.pending.store(true, Ordering::Release);
            self.signal.requested.store(true, Ordering::Release);
            self.signal.wake.notify_one();
        }
    }
    /// A further request after this job was admitted to the schedule.
    pub fn repeated(&self) -> bool {
        self.later
    }
    pub fn pending(&self) -> bool {
        self.later || self.signal.pending.load(Ordering::Acquire)
    }
}
impl Ticket {
    /// The previous record must have passed every validity and route check.
    /// Two follow-up reads cover a known sequence and a slow echo. A missing
    /// answer cannot repeatedly advance a contact past the background queue.
    pub fn validated(&mut self) {
        if self.confirmations < 2 {
            self.confirmations += 1;
            self.confirm = true;
        }
    }

    async fn preferred(&self) {
        while !self.confirm && !self.signal.pending.load(Ordering::Acquire) {
            self.signal.wake.notified().await;
        }
    }
}

async fn turn(
    starts: &Mutex<VecDeque<Instant>>,
    limit: usize,
) -> MutexGuard<'_, VecDeque<Instant>> {
    let queue = starts.lock().await;
    if queue.len() == limit {
        let next = queue[0] + INTERVAL;
        if next > Instant::now() {
            sleep_until(next).await;
        }
    }
    queue
}

impl Schedule {
    pub async fn enter(&self, ticket: &mut Ticket) -> SemaphorePermit<'_> {
        // Retain the original position until a faster path is available. Each
        // queue contributes at most one waiter to the FIFO semaphore.
        let (mut starts, limit) = tokio::select! {
            biased;
            guard = async {
                ticket.preferred().await;
                turn(&self.requested, REQUESTS).await
            } => (guard, REQUESTS),
            guard = turn(&self.background, LIMIT) => (guard, LIMIT),
        };
        let permit = self
            .activity
            .acquire()
            .await
            .expect("private semaphore stays open");
        // Cancellation before admission leaves the quota and retry intact.
        if starts.len() == limit {
            starts.pop_front();
        }
        starts.push_back(Instant::now());
        ticket.signal.start();
        ticket.confirm = false;
        ticket.signal.pending.store(false, Ordering::Release);
        permit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_text_wakes_polling_without_consuming_a_priority_slot() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let schedule = Schedule::default();
            let (mut retry, mut ticket) = ticket();
            let budget = retry.budget();
            drop(schedule.enter(&mut ticket).await);
            retry.message();
            tokio::time::timeout(Duration::from_secs(1), budget.requested())
                .await
                .unwrap();
            assert!(!retry.pending());
            drop(schedule.enter(&mut ticket).await);
            assert!(schedule.requested.lock().await.is_empty());
            assert_eq!(schedule.background.lock().await.len(), 2);
            tokio::select! {
                biased;
                _ = budget.replace_listener() => panic!("a send interrupted a listener"),
                _ = tokio::task::yield_now() => {}
            }
            retry.request();
            tokio::time::timeout(Duration::from_secs(1), budget.replace_listener())
                .await
                .unwrap();
            assert!(retry.pending());
        });
    }

    #[test]
    fn a_manual_retry_ends_idle_polling_but_gets_only_one_priority_turn() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let schedule = Schedule::default();
            let (mut retry, mut ticket) = ticket();
            let budget = retry.budget();
            drop(schedule.enter(&mut ticket).await);
            tokio::select! {
                biased;
                _ = budget.requested() => panic!("a background lookup requested priority"),
                _ = std::future::ready(()) => {}
            }
            retry.request();
            tokio::time::timeout(Duration::from_secs(1), budget.requested())
                .await
                .unwrap();
            assert!(retry.pending());
            drop(schedule.enter(&mut ticket).await);
            assert!(!retry.pending());
            tokio::time::timeout(Duration::from_secs(1), budget.requested())
                .await
                .unwrap();
            retry.request();
            assert!(retry.repeated());
            drop(schedule.enter(&mut ticket).await);
            assert_eq!(schedule.requested.lock().await.len(), 1);
        });
    }
}
