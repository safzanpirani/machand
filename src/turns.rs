//! A lock that is given in the order of asking, and that nobody waits for past the end of his request.

use std::collections::VecDeque;
use std::ops::{Deref, DerefMut};
use std::sync::{Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

pub struct Turns<T> {
    /// For those who lock it only for a moment, between waits of their own.
    pub bare: Mutex<T>,
    /// The numbers of those who hold it or wait for it. The first one is next.
    line: Mutex<VecDeque<u64>>,
}

/// A place in the line, until it is dropped.
struct Place<'a>(&'a Mutex<VecDeque<u64>>, u64);

/// The value is let go before the place, so the next one finds it free.
pub struct Held<'a, T> {
    value: MutexGuard<'a, T>,
    _place: Place<'a>,
}

impl<T> Turns<T> {
    pub fn new(value: T) -> Self {
        Self { bare: Mutex::new(value), line: Mutex::default() }
    }

    /// None when it was not free by `deadline`. What is free is given even after that.
    pub fn take(&self, deadline: Instant) -> Option<Held<'_, T>> {
        let place = {
            let mut line = self.line.lock().unwrap_or_else(PoisonError::into_inner);
            let number = line.back().map_or(0, |last| last + 1);
            line.push_back(number);
            Place(&self.line, number)
        };
        loop {
            if place.is_next() {
                match self.bare.try_lock() {
                    Ok(value) => return Some(Held { value, _place: place }),
                    Err(TryLockError::Poisoned(value)) => return Some(Held { value: value.into_inner(), _place: place }),
                    Err(TryLockError::WouldBlock) => {}
                }
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Place<'_> {
    fn is_next(&self) -> bool {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).front() == Some(&self.1)
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).retain(|number| *number != self.1);
    }
}

impl<T> Deref for Held<'_, T> {
    type Target = T;
    fn deref(&self) -> &T { &self.value }
}

impl<T> DerefMut for Held<'_, T> {
    fn deref_mut(&mut self) -> &mut T { &mut self.value }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn soon() -> Instant { Instant::now() + Duration::from_millis(30) }
    fn late() -> Instant { Instant::now() + Duration::from_secs(20) }

    #[test]
    fn nobody_waits_past_the_deadline_and_who_gave_up_is_not_waited_for() {
        let turns = Turns::new(0);
        let held = turns.take(soon()).unwrap();
        assert!(turns.take(soon()).is_none());
        drop(held);
        // Free, so it is given although the time is over.
        assert!(turns.take(Instant::now()).is_some());
        // A short wait that locks it directly counts as well.
        let bare = turns.bare.lock().unwrap();
        assert!(turns.take(soon()).is_none());
        drop(bare);
        assert!(turns.take(soon()).is_some());
    }

    #[test]
    fn a_batch_that_takes_it_again_at_once_lets_the_one_who_waits_go_first() {
        let turns = Turns::new(Vec::new());
        let waiting = || turns.line.lock().unwrap().len() == 2;
        std::thread::scope(|scope| {
            let mut first = turns.take(late()).unwrap();
            scope.spawn(|| turns.take(late()).unwrap().push("other"));
            while !waiting() {
                std::thread::yield_now();
            }
            first.push("step 1");
            drop(first);
            turns.take(late()).unwrap().push("step 2");
        });
        assert_eq!(*turns.bare.lock().unwrap(), ["step 1", "other", "step 2"]);
    }

    #[test]
    fn a_request_that_panicked_does_not_keep_it() {
        let turns = Turns::new(());
        std::thread::scope(|scope| {
            let _ = scope.spawn(|| {
                let _held = turns.take(late());
                panic!("a request went wrong");
            }).join();
        });
        assert!(turns.take(soon()).is_some());
    }
}
