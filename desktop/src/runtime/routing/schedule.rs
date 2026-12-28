//! Share four directory operations across all friends in a profile. Separate
//! start limits keep rapid negative answers from delaying explicit retries.
use std::collections::VecDeque;
use std::io;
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

/// Only the head of each FIFO checks capacity. A successful reservation
/// leaves the queue before any network operation or directory turn.
#[derive(Default)]
pub struct ListenerQueue {
    background: Mutex<()>,
    requests: Mutex<()>,
}

impl ListenerQueue {
    pub fn waiting(&self) -> bool {
        self.background.try_lock().is_err() || self.requests.try_lock().is_err()
    }

    /// A requested caller may wait once per lookup before trying to reserve
    /// an endpoint. A full pool after the turn still requires a new read.
    pub async fn dial_turn(
        &self,
        budget: &Budget,
        waited: &mut bool,
        ready: impl Fn() -> bool,
    ) -> Option<MutexGuard<'_, ()>> {
        if *waited || !budget.0.requested.load(Ordering::Acquire) || ready() {
            return None;
        }
        *waited = true;
        tokio::time::timeout(Duration::from_secs(2), async {
            let turn = self.requests.lock().await;
            while !ready() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            turn
        })
        .await
        .ok()
    }

    pub async fn reserve<T>(
        &self,
        budget: &Budget,
        attempt: impl Fn() -> io::Result<T>,
    ) -> super::Res<T> {
        // Cover a full listener window and the time to close endpoints.
        self.reserve_for(budget, Duration::from_secs(26), attempt)
            .await
    }

    async fn reserve_for<T>(
        &self,
        budget: &Budget,
        limit: Duration,
        attempt: impl Fn() -> io::Result<T>,
    ) -> super::Res<T> {
        let priority = async {
            budget.explicit_request().await;
            tokio::time::timeout(limit, self.take(true, &attempt)).await
        };
        if budget.0.requested.load(Ordering::Acquire) {
            return priority.await.unwrap_or(Err("registration"));
        }

        // A click must not send a waiting friend to the back of the queue.
        // If priority expires, resume the same background turn. Only the
        // head polls for slots and cancellation drops either wait.
        let background = self.take(false, &attempt);
        tokio::pin!(background);
        tokio::select! {
            biased;
            result = priority => match result {
                Ok(result) => result,
                Err(_) => background.await,
            },
            result = &mut background => result,
        }
    }

    async fn take<T>(
        &self,
        requested: bool,
        attempt: &impl Fn() -> io::Result<T>,
    ) -> super::Res<T> {
        let queue = if requested {
            &self.requests
        } else {
            &self.background
        };
        let _head = queue.lock().await;
        loop {
            if requested || self.requests.try_lock().is_ok() {
                match attempt() {
                    Ok(reservation) => return Ok(reservation),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(_) => return Err("registration"),
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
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

    /// A queued message must neither skip the listener queue nor replace
    /// endpoints that a friend may already be dialing.
    pub async fn explicit_request(&self) {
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
    fn only_a_request_can_pass_an_earlier_listener() {
        use std::task::{Context, Waker};
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let queue = ListenerQueue::default();
            let mut cx = Context::from_waker(Waker::noop());
            let first = ticket().0.budget();
            let mut blocked =
                Box::pin(queue.reserve(&first, || Err::<(), _>(io::ErrorKind::WouldBlock.into())));
            assert!(blocked.as_mut().poll(&mut cx).is_pending());
            assert!(queue.waiting());

            let (mut retry, mut request) = ticket();
            let budget = retry.budget();
            let mut later = Box::pin(queue.reserve(&budget, || Ok(2)));
            assert!(later.as_mut().poll(&mut cx).is_pending());
            retry.message();
            assert!(later.as_mut().poll(&mut cx).is_pending());
            retry.request();
            assert_eq!(later.as_mut().poll(&mut cx), std::task::Poll::Ready(Ok(2)));
            assert!(retry.pending());
            drop(Schedule::default().enter(&mut request).await);
            assert!(!retry.pending());

            let last = ticket().0.budget();
            let mut next = Box::pin(queue.reserve(&last, || Ok(3)));
            assert!(next.as_mut().poll(&mut cx).is_pending());
            drop(next);
            let tail = ticket().0.budget();
            let mut next = Box::pin(queue.reserve(&tail, || Ok(4)));
            assert!(next.as_mut().poll(&mut cx).is_pending());
            drop(blocked);
            assert_eq!(next.await, Ok(4));
            assert!(!queue.waiting());
        });
    }

    #[test]
    fn a_timed_out_promotion_preserves_the_original_turn() {
        use std::cell::Cell;
        use std::task::{Context, Waker};
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let queue = ListenerQueue::default();
            let mut cx = Context::from_waker(Waker::noop());
            let head = queue.background.lock().await;
            let (mut retry, _) = ticket();
            let budget = retry.budget();
            let ready = Cell::new(false);
            let mut first = Box::pin(queue.reserve_for(&budget, Duration::ZERO, || {
                if ready.get() {
                    Ok(1)
                } else {
                    Err(io::ErrorKind::WouldBlock.into())
                }
            }));
            assert!(first.as_mut().poll(&mut cx).is_pending());
            let next = ticket().0.budget();
            let mut later = Box::pin(queue.reserve(&next, || Ok(2)));
            assert!(later.as_mut().poll(&mut cx).is_pending());
            retry.request();
            assert!(first.as_mut().poll(&mut cx).is_pending());
            tokio::time::sleep(Duration::from_millis(5)).await;
            assert!(first.as_mut().poll(&mut cx).is_pending());
            assert!(queue.requests.try_lock().is_ok());
            ready.set(true);
            drop(head);
            assert!(later.as_mut().poll(&mut cx).is_pending());
            assert_eq!(first.await, Ok(1));
            assert_eq!(later.await, Ok(2));
            assert!(!queue.waiting());
        });
    }

    #[test]
    fn only_a_manual_dial_gets_one_turn_before_background_listeners() {
        use std::cell::Cell;
        use std::task::{Context, Waker};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let queue = ListenerQueue::default();
            let (mut retry, _) = ticket();
            let budget = retry.budget();
            let mut waited = false;
            retry.message();
            assert!(
                queue
                    .dial_turn(&budget, &mut waited, || false)
                    .await
                    .is_none()
            );
            retry.request();
            assert!(
                queue
                    .dial_turn(&budget, &mut waited, || true)
                    .await
                    .is_none()
            );
            assert!(!waited);

            let room = Cell::new(false);
            let mut dial = Box::pin(queue.dial_turn(&budget, &mut waited, || room.get()));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(dial.as_mut().poll(&mut cx).is_pending());
            let other = ticket().0.budget();
            let mut listener = Box::pin(queue.reserve(&other, || Ok(())));
            assert!(listener.as_mut().poll(&mut cx).is_pending());

            retry.request();
            room.set(true);
            let turn = dial.await.unwrap();
            assert!(queue.requests.try_lock().is_err());
            drop(turn);
            assert_eq!(listener.await, Ok(()));
            assert!(waited);
            let mut repeated = Box::pin(queue.dial_turn(&budget, &mut waited, || false));
            assert!(matches!(
                repeated.as_mut().poll(&mut cx),
                std::task::Poll::Ready(None)
            ));
            assert!(!queue.waiting());
        });
    }

    #[test]
    fn canceling_or_timing_out_a_dial_releases_the_priority_queue() {
        use std::task::{Context, Waker};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let queue = ListenerQueue::default();
            let (mut retry, _) = ticket();
            retry.request();
            let budget = retry.budget();
            let mut cx = Context::from_waker(Waker::noop());
            let mut first = false;
            let mut head = Box::pin(queue.dial_turn(&budget, &mut first, || false));
            assert!(head.as_mut().poll(&mut cx).is_pending());
            let mut second = false;
            let mut queued = Box::pin(queue.dial_turn(&budget, &mut second, || false));
            assert!(queued.as_mut().poll(&mut cx).is_pending());
            drop(queued);
            assert!(queue.waiting());
            drop(head);
            assert!(!queue.waiting());

            let mut waited = false;
            assert!(
                queue
                    .dial_turn(&budget, &mut waited, || false)
                    .await
                    .is_none()
            );
            assert!(waited);
            assert!(!queue.waiting());
        });
    }

    #[test]
    fn canceling_a_priority_listener_returns_capacity_to_the_background_queue() {
        use std::task::{Context, Waker};
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let queue = ListenerQueue::default();
            let mut cx = Context::from_waker(Waker::noop());
            let (mut retry, _) = ticket();
            retry.request();
            let budget = retry.budget();
            let mut priority =
                Box::pin(queue.reserve(&budget, || Err::<(), _>(io::ErrorKind::WouldBlock.into())));
            assert!(priority.as_mut().poll(&mut cx).is_pending());
            let other = ticket().0.budget();
            let mut normal = Box::pin(queue.reserve(&other, || Ok(())));
            assert!(normal.as_mut().poll(&mut cx).is_pending());
            drop(priority);
            assert_eq!(normal.await, Ok(()));
            assert!(!queue.waiting());
        });
    }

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
                _ = budget.explicit_request() => panic!("a send interrupted a listener"),
                _ = tokio::task::yield_now() => {}
            }
            retry.request();
            tokio::time::timeout(Duration::from_secs(1), budget.explicit_request())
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
