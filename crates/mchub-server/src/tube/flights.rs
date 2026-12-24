//! One task per key, however many people ask for the same thing at the same time.
//!
//! The work runs on its own task: a caller who leaves neither stops it for the others nor leaves
//! a half-done entry behind.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::watch;

type Running<V> = Arc<Mutex<HashMap<String, watch::Receiver<Option<V>>>>>;

fn lock<V>(running: &Running<V>) -> MutexGuard<'_, HashMap<String, watch::Receiver<Option<V>>>> {
    running.lock().unwrap_or_else(|e| e.into_inner())
}

/// Hands the result to everybody waiting. The work may go on afterwards: until it ends, newcomers
/// get the same result instead of starting over.
pub struct Answer<V>(watch::Sender<Option<V>>);

impl<V> Answer<V> {
    pub fn send(&self, value: V) {
        self.0.send_replace(Some(value));
    }
}

/// Takes the key out when the work ends, even if it panics.
struct Entry<V> {
    running: Running<V>,
    key: String,
    result: watch::Receiver<Option<V>>,
}

impl<V> Drop for Entry<V> {
    fn drop(&mut self) {
        let mut running = lock(&self.running);
        let own = running
            .get(&self.key)
            .is_some_and(|result| result.same_channel(&self.result));
        if own {
            running.remove(&self.key);
        }
    }
}

/// Whether the work behind `result` ended without a result, a moment before its entry goes.
fn is_dead<V>(result: &watch::Receiver<Option<V>>) -> bool {
    result.has_changed().is_err() && result.borrow().is_none()
}

pub struct Flights<V> {
    running: Running<V>,
}

impl<V> Default for Flights<V> {
    fn default() -> Self {
        Self {
            running: Arc::default(),
        }
    }
}

impl<V: Clone + Send + Sync + 'static> Flights<V> {
    /// Joins the work already running for `key`, or starts `work`. `None`: it ended without
    /// sending a result.
    pub async fn run<F, Fut>(&self, key: &str, work: F) -> Option<V>
    where
        F: FnOnce(Answer<V>) -> Fut,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let mut result = {
            let mut running = lock(&self.running);
            match running.get(key).filter(|result| !is_dead(result)) {
                Some(result) => result.clone(),
                None => {
                    let (tx, rx) = watch::channel(None);
                    let entry = Entry {
                        running: Arc::clone(&self.running),
                        key: key.to_string(),
                        result: rx.clone(),
                    };
                    let work = work(Answer(tx));
                    running.insert(key.to_string(), rx.clone());
                    tokio::spawn(async move {
                        let _entry = entry;
                        work.await;
                    });
                    rx
                }
            }
        };
        let value = result.wait_for(Option::is_some).await.ok()?;
        value.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    #[tokio::test]
    async fn callers_share_one_run_and_the_next_one_starts_fresh() {
        let flights = Flights::<usize>::default();
        let runs = Arc::new(AtomicUsize::new(0));
        let work = || {
            let runs = Arc::clone(&runs);
            move |answer: Answer<usize>| async move {
                tokio::task::yield_now().await;
                answer.send(runs.fetch_add(1, Ordering::SeqCst));
            }
        };
        let (a, b, other) = tokio::join!(
            flights.run("a", work()),
            flights.run("a", work()),
            flights.run("b", work())
        );
        assert_eq!(a, b);
        assert_ne!(a, other);
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        while !lock(&flights.running).is_empty() {
            tokio::task::yield_now().await;
        }
        assert_eq!(flights.run("a", work()).await, Some(2));
    }

    #[tokio::test]
    async fn a_caller_who_leaves_does_not_stop_the_others() {
        let flights = Arc::new(Flights::<u8>::default());
        let go = Arc::new(Notify::new());
        let gate = Arc::clone(&go);
        let mut first = Box::pin(flights.run("a", move |answer| async move {
            gate.notified().await;
            answer.send(7);
        }));
        assert!(futures::poll!(first.as_mut()).is_pending());
        drop(first);
        let second = flights.run("a", |_| async { unreachable!("already running") });
        go.notify_one();
        assert_eq!(second.await, Some(7));
    }

    #[tokio::test]
    async fn an_early_answer_is_shared_until_the_work_ends() {
        let flights = Flights::<u8>::default();
        let done = Arc::new(Notify::new());
        let gate = Arc::clone(&done);
        let first = flights.run("a", move |answer| async move {
            answer.send(1);
            gate.notified().await;
        });
        assert_eq!(first.await, Some(1));
        let second = flights.run("a", |_| async { unreachable!("still running") });
        assert_eq!(second.await, Some(1));
        done.notify_one();
    }

    #[tokio::test]
    async fn work_that_dies_leaves_nothing_behind() {
        let flights = Flights::<u8>::default();
        assert_eq!(flights.run("a", |_| async {}).await, None);
        assert_eq!(
            flights
                .run("a", |answer| async move { answer.send(3) })
                .await,
            Some(3)
        );
    }
}
