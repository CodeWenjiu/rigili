use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemorySnapshot {
    pub rss_mb: u64,
    pub rss_peak_mb: u64,
    pub swap_mb: u64,
    pub threads: u64,
    pub mimalloc_mb: u64,
    pub peak_mb: u64,
}

static RSS_MB: AtomicU64 = AtomicU64::new(0);
static RSS_PEAK_MB: AtomicU64 = AtomicU64::new(0);
static SWAP_MB: AtomicU64 = AtomicU64::new(0);
static THREADS: AtomicU64 = AtomicU64::new(0);
static MIMALLOC_MB: AtomicU64 = AtomicU64::new(0);
static PEAK_MB: AtomicU64 = AtomicU64::new(0);

pub fn record(snapshot: MemorySnapshot) {
    RSS_MB.store(snapshot.rss_mb, Ordering::Relaxed);
    RSS_PEAK_MB.store(snapshot.rss_peak_mb, Ordering::Relaxed);
    SWAP_MB.store(snapshot.swap_mb, Ordering::Relaxed);
    THREADS.store(snapshot.threads, Ordering::Relaxed);
    MIMALLOC_MB.store(snapshot.mimalloc_mb, Ordering::Relaxed);
    PEAK_MB.store(snapshot.peak_mb, Ordering::Relaxed);
}

pub fn snapshot() -> MemorySnapshot {
    MemorySnapshot {
        rss_mb: RSS_MB.load(Ordering::Relaxed),
        rss_peak_mb: RSS_PEAK_MB.load(Ordering::Relaxed),
        swap_mb: SWAP_MB.load(Ordering::Relaxed),
        threads: THREADS.load(Ordering::Relaxed),
        mimalloc_mb: MIMALLOC_MB.load(Ordering::Relaxed),
        peak_mb: PEAK_MB.load(Ordering::Relaxed),
    }
}

#[cfg(test)]
mod tests {
    use super::{MemorySnapshot, record, snapshot};

    #[test]
    fn records_the_latest_snapshot() {
        let expected = MemorySnapshot {
            rss_mb: 128,
            rss_peak_mb: 160,
            swap_mb: 4,
            threads: 12,
            mimalloc_mb: 64,
            peak_mb: 96,
        };
        record(expected);
        assert_eq!(snapshot(), expected);
    }
}
