//! A lookup has one producer. Each subscriber reads the bounded prefix at its own pace.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use axum::body::Bytes;
use futures::{Stream, stream};
use tokio::sync::watch;

use crate::store::Key;

/// Active jobs. The server bounds subscribers and the producer bounds each log to one response.
#[derive(Clone, Default)]
pub struct Flights {
    table: Arc<Mutex<HashMap<Key, watch::Sender<Log>>>>,
}

/// Every frame already sent, so even late joiners receive all the core replies.
#[derive(Default)]
struct Log {
    lines: Vec<Bytes>,
    done: bool,
}

/// Publishes frames without waiting for slow subscribers.
pub struct Output(watch::Sender<Log>);

/// Remove the job when it finishes, including on cancellation or panic.
struct Job {
    flights: Flights,
    key: Key,
    registered: bool,
}

impl Flights {
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.table.lock().unwrap().is_empty()
    }

    /// A caller that arrives during publication or refresh gets the just-completed response.
    pub fn subscribe<F, Fut>(
        &self,
        key: Key,
        start: F,
    ) -> impl Stream<Item = Bytes> + Send + 'static + use<F, Fut>
    where
        F: FnOnce(Output) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let mut table = self.table.lock().unwrap_or_else(PoisonError::into_inner);
        let rx = match table.get(&key) {
            Some(tx) => tx.subscribe(),
            None => {
                let (tx, rx) = watch::channel(Log::default());
                table.insert(key, tx.clone());
                let mut job = Job {
                    flights: self.clone(),
                    key,
                    registered: true,
                };
                tokio::spawn(async move {
                    let work = start(Output(tx.clone()));
                    tokio::pin!(work);
                    loop {
                        tokio::select! {
                            () = &mut work => break,
                            () = tx.closed() => {
                                if tx.borrow().done {
                                    work.await;
                                    break;
                                }
                                // A new reader may have joined between closed() and this lock.
                                // Remove before cancelling so it can never join a dying job.
                                if job.cancel_if_empty(&tx) {
                                    break;
                                }
                            }
                        }
                    }
                });
                rx
            }
        };
        stream::unfold((rx, 0), |(mut rx, next)| async move {
            loop {
                let (line, done) = {
                    let log = rx.borrow_and_update();
                    (log.lines.get(next).cloned(), log.done)
                };
                if let Some(line) = line {
                    return Some((line, (rx, next + 1)));
                }
                if done || rx.changed().await.is_err() {
                    return None;
                }
            }
        })
    }
}

impl Output {
    pub fn send(&self, line: Bytes) {
        self.0.send_modify(|log| log.lines.push(line));
    }

    /// End the subscribers' streams now. The producer can still update the cache.
    pub fn finish(&self, last: Bytes) {
        self.0.send_modify(|log| {
            log.lines.push(last);
            log.done = true;
        });
    }
}

impl Job {
    fn cancel_if_empty(&mut self, tx: &watch::Sender<Log>) -> bool {
        let mut table = self
            .flights
            .table
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if tx.receiver_count() != 0 {
            return false;
        }
        table.remove(&self.key);
        self.registered = false;
        true
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        if self.registered {
            self.flights
                .table
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use futures::StreamExt as _;
    use tokio::sync::oneshot;

    use super::*;

    fn line(text: &'static str) -> Bytes {
        Bytes::from_static(text.as_bytes())
    }

    async fn never(_: Output) {
        panic!("a second job started for a key already in flight");
    }

    /// Sets its flag when dropped, so a test sees a job being aborted.
    struct Dropped(Arc<AtomicBool>);

    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn a_late_follower_replays_then_follows() {
        let flights = Flights::default();
        let (go, wait) = oneshot::channel::<()>();
        let mut first = Box::pin(flights.subscribe([1; 32], |out| async move {
            out.send(line("a"));
            wait.await.ok();
            out.send(line("b"));
            out.finish(line("done"));
        }));
        assert_eq!(first.next().await, Some(line("a")));
        let second = flights.subscribe([1; 32], never);
        go.send(()).unwrap();
        let expected = vec![line("a"), line("b"), line("done")];
        assert_eq!(second.collect::<Vec<_>>().await, expected);
        assert_eq!(first.collect::<Vec<_>>().await, expected[1..]);
    }

    #[tokio::test]
    async fn the_job_is_aborted_only_when_the_last_follower_leaves() {
        let flights = Flights::default();
        let aborted = Arc::new(AtomicBool::new(false));
        let flag = aborted.clone();
        let mut first = Box::pin(flights.subscribe([1; 32], |out| async move {
            let _dropped = Dropped(flag);
            out.send(line("a"));
            std::future::pending::<()>().await;
        }));
        let second = flights.subscribe([1; 32], never);
        assert_eq!(first.next().await, Some(line("a")));
        drop(second);
        tokio::task::yield_now().await;
        assert!(!aborted.load(Ordering::SeqCst));
        drop(first);
        for _ in 0..100 {
            if aborted.load(Ordering::SeqCst) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(aborted.load(Ordering::SeqCst));
        let again = flights.subscribe([1; 32], |out| async move { out.finish(line("new")) });
        assert_eq!(again.collect::<Vec<_>>().await, vec![line("new")]);
    }

    #[tokio::test]
    async fn work_after_finish_survives_and_serves_late_callers() {
        let flights = Flights::default();
        let (go, wait) = oneshot::channel::<()>();
        let (saved, was_saved) = oneshot::channel::<()>();
        let first = flights.subscribe([1; 32], |out| async move {
            out.finish(line("all"));
            wait.await.ok();
            saved.send(()).ok();
        });
        assert_eq!(first.collect::<Vec<_>>().await, vec![line("all")]);
        let late = flights.subscribe([1; 32], never);
        assert_eq!(late.collect::<Vec<_>>().await, vec![line("all")]);
        go.send(()).unwrap();
        was_saved
            .await
            .expect("the job was aborted after finishing");
        for _ in 0..100 {
            if flights.table.lock().unwrap().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(flights.table.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_job_that_dies_unfinished_ends_its_followers() {
        let flights = Flights::default();
        let stream = flights.subscribe([1; 32], |out| async move {
            out.send(line("a"));
            panic!("source failed");
        });
        assert_eq!(stream.collect::<Vec<_>>().await, vec![line("a")]);
        let again = flights.subscribe([1; 32], |out| async move { out.finish(line("new")) });
        assert_eq!(again.collect::<Vec<_>>().await, vec![line("new")]);
    }
}
