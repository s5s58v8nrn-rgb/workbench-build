//! The line queue between a provider's stdout reader and its turn loop. Like a
//! bounded `mpsc` channel, plus a `Waker`: a Stop, an answered question or a
//! published visual interrupts the wait, so an idle turn has nothing to poll.
use std::collections::VecDeque;
use std::sync::mpsc::{RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

struct State<T> {
    queue: VecDeque<T>,
    woken: bool,
    sender_gone: bool,
    receiver_gone: bool,
}
struct Shared<T> {
    state: Mutex<State<T>>,
    capacity: usize,
    readable: Condvar,
    writable: Condvar,
}
impl<T> Shared<T> {
    fn lock(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub(super) struct Sender<T>(Arc<Shared<T>>);
pub(super) struct Receiver<T>(Arc<Shared<T>>);
pub(super) struct Waker<T>(Arc<Shared<T>>);

pub(super) fn channel<T>(capacity: usize) -> (Sender<T>, Receiver<T>) {
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            queue: VecDeque::new(),
            woken: false,
            sender_gone: false,
            receiver_gone: false,
        }),
        capacity,
        readable: Condvar::new(),
        writable: Condvar::new(),
    });
    (Sender(shared.clone()), Receiver(shared))
}

impl<T> Sender<T> {
    /// Waits while the queue is full. An error returns the unsent value: the
    /// receiver is gone.
    pub fn send(&self, value: T) -> Result<(), T> {
        let mut state = self.0.lock();
        while state.queue.len() >= self.0.capacity && !state.receiver_gone {
            state = self
                .0
                .writable
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
        if state.receiver_gone {
            return Err(value);
        }
        state.queue.push_back(value);
        drop(state);
        self.0.readable.notify_one();
        Ok(())
    }
}
impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        self.0.lock().sender_gone = true;
        self.0.readable.notify_one();
    }
}

impl<T> Receiver<T> {
    pub fn waker(&self) -> Waker<T> {
        Waker(self.0.clone())
    }
    /// The next value. `Timeout` also reports a wake: look at everything the
    /// caller waits for, then receive again.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<T, RecvTimeoutError> {
        let deadline = Instant::now() + timeout;
        let mut state = self.0.lock();
        loop {
            if let Some(value) = state.queue.pop_front() {
                drop(state);
                self.0.writable.notify_one();
                return Ok(value);
            }
            if std::mem::take(&mut state.woken) {
                return Err(RecvTimeoutError::Timeout);
            }
            if state.sender_gone {
                return Err(RecvTimeoutError::Disconnected);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(RecvTimeoutError::Timeout);
            }
            state = self
                .0
                .readable
                .wait_timeout(state, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
    pub fn try_recv(&self) -> Result<T, TryRecvError> {
        let mut state = self.0.lock();
        match state.queue.pop_front() {
            Some(value) => {
                drop(state);
                self.0.writable.notify_one();
                Ok(value)
            }
            None if state.sender_gone => Err(TryRecvError::Disconnected),
            None => Err(TryRecvError::Empty),
        }
    }
    /// Refuse further values and release a sender waiting for room.
    pub fn close(&self) {
        let mut state = self.0.lock();
        state.receiver_gone = true;
        let queued = std::mem::take(&mut state.queue);
        drop(state);
        self.0.writable.notify_one();
        drop(queued);
    }
}
impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        self.close();
    }
}

impl<T> Waker<T> {
    /// End the receiver's current or next wait. Wakes do not accumulate.
    pub fn wake(&self) {
        self.0.lock().woken = true;
        self.0.readable.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    const LONG: Duration = Duration::from_secs(20);

    #[test]
    fn values_keep_their_order_and_drain_after_the_sender_leaves() {
        let (send, receive) = channel(2);
        let writer = thread::spawn(move || {
            for n in 0..100 {
                send.send(n).unwrap();
            }
        });
        for n in 0..100 {
            assert_eq!(receive.recv_timeout(LONG), Ok(n));
        }
        writer.join().unwrap();
        assert_eq!(
            receive.recv_timeout(LONG),
            Err(RecvTimeoutError::Disconnected)
        );
        assert_eq!(receive.try_recv(), Err(TryRecvError::Disconnected));
    }

    #[test]
    fn a_wake_ends_a_long_wait_and_is_kept_when_it_comes_first() {
        let (send, receive) = channel::<u8>(1);
        let waker = receive.waker();
        waker.wake();
        waker.wake();
        let started = Instant::now();
        assert_eq!(receive.recv_timeout(LONG), Err(RecvTimeoutError::Timeout));
        let late = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            waker.wake();
        });
        assert_eq!(receive.recv_timeout(LONG), Err(RecvTimeoutError::Timeout));
        assert!(started.elapsed() < LONG / 2);
        late.join().unwrap();
        // Nothing is left over from the earlier wakes.
        let started = Instant::now();
        assert_eq!(
            receive.recv_timeout(Duration::from_millis(40)),
            Err(RecvTimeoutError::Timeout)
        );
        assert!(started.elapsed() >= Duration::from_millis(40));
        drop(send);
    }

    #[test]
    fn closing_releases_a_sender_waiting_for_room() {
        let (send, receive) = channel(1);
        send.send(1).unwrap();
        let blocked = thread::spawn(move || send.send(2));
        thread::sleep(Duration::from_millis(30));
        drop(receive);
        assert_eq!(blocked.join().unwrap(), Err(2));
    }
}
