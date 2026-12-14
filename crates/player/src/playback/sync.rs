use std::{
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::Duration,
};

use super::status::{PlayerStatus, StatusSlot};

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn mutate_status<T>(
    status: &StatusSlot,
    mutate: impl FnOnce(&mut PlayerStatus) -> T,
) -> T {
    let mut current = lock(status);
    let mut next = (**current).clone();
    let result = mutate(&mut next);
    *current = Arc::new(next);
    result
}

#[derive(Default)]
pub(crate) struct RenderWake {
    signaled: Mutex<bool>,
    condvar: Condvar,
}

impl RenderWake {
    pub(crate) fn signal(&self) {
        let mut signaled = lock(&self.signaled);
        *signaled = true;
        self.condvar.notify_one();
    }

    pub(crate) fn wait(&self, timeout: Option<Duration>) {
        let mut signaled = lock(&self.signaled);
        if !*signaled {
            signaled = match timeout {
                Some(timeout) => self
                    .condvar
                    .wait_timeout(signaled, timeout)
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .0,
                None => self
                    .condvar
                    .wait(signaled)
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            };
        }
        *signaled = false;
    }
}
