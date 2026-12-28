use std::{
    sync::{
        Condvar, Mutex, MutexGuard,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Default)]
pub(crate) struct IoInterrupt {
    pending: AtomicUsize,
}

impl IoInterrupt {
    // Only the worker consumes commands. A second command must keep I/O interrupted
    // even when it arrives before the worker acknowledges the first one.
    pub(crate) fn request(&self) {
        self.pending.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn acknowledge(&self) {
        let previous = self.pending.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(previous > 0);
    }

    pub(crate) fn pending(&self) -> bool {
        self.pending.load(Ordering::Acquire) != 0
    }
}

#[cfg(test)]
#[test]
fn a_second_request_keeps_io_interrupted() {
    let interrupt = IoInterrupt::default();
    interrupt.request();
    interrupt.request();
    interrupt.acknowledge();
    assert!(interrupt.pending());
    interrupt.acknowledge();
    assert!(!interrupt.pending());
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
                Some(timeout) => {
                    self.condvar
                        .wait_timeout(signaled, timeout)
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .0
                }
                None => self
                    .condvar
                    .wait(signaled)
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            };
        }
        *signaled = false;
    }
}
