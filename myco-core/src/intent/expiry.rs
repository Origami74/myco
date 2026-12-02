//! Per-collection expiry scheduling, protected by the collection's own mutex.
use std::ops::{Deref, DerefMut};
use std::time::Instant;

#[derive(Default)]
pub(super) struct ExpiryCache<T> {
    entries: T,
    // None: mutated/unknown; Some(None): empty; Some(Some(t)): earliest expiry.
    next: Option<Option<Instant>>,
    #[cfg(test)]
    pub(super) scans: usize,
}

impl<T> Deref for ExpiryCache<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.entries
    }
}

impl<T> DerefMut for ExpiryCache<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.next = None;
        &mut self.entries
    }
}

impl<T> ExpiryCache<T> {
    /// Sweep when dirty or due, caching the earliest surviving deadline.
    pub(super) fn sweep(
        &mut self,
        now: Instant,
        inclusive: bool,
        sweep: impl FnOnce(&mut T) -> Option<Instant>,
    ) {
        let due = match self.next {
            None => true,
            Some(None) => false,
            Some(Some(deadline)) => now > deadline || (inclusive && now == deadline),
        };
        if due {
            #[cfg(test)]
            {
                self.scans += 1;
            }
            // Leave dirty if the callback panics (the enclosing mutex poisons).
            self.next = None;
            self.next = Some(sweep(&mut self.entries));
        }
    }
}

#[cfg(test)]
#[path = "expiry_tests.rs"]
mod tests;
