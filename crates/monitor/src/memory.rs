use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemorySnapshot {
    pub rss_mb: u64,
    pub rss_peak_mb: u64,
    pub vram_mb: u64,
    pub vram_peak_mb: u64,
    pub swap_mb: u64,
    pub threads: u64,
    pub mimalloc_mb: u64,
    pub peak_mb: u64,
}

static RSS_MB: AtomicU64 = AtomicU64::new(0);
static RSS_PEAK_MB: AtomicU64 = AtomicU64::new(0);
static VRAM_MB: AtomicU64 = AtomicU64::new(0);
static VRAM_PEAK_MB: AtomicU64 = AtomicU64::new(0);
static SWAP_MB: AtomicU64 = AtomicU64::new(0);
static THREADS: AtomicU64 = AtomicU64::new(0);
static MIMALLOC_MB: AtomicU64 = AtomicU64::new(0);
static PEAK_MB: AtomicU64 = AtomicU64::new(0);

pub fn record(snapshot: MemorySnapshot) {
    RSS_MB.store(snapshot.rss_mb, Ordering::Relaxed);
    RSS_PEAK_MB.store(snapshot.rss_peak_mb, Ordering::Relaxed);
    VRAM_MB.store(snapshot.vram_mb, Ordering::Relaxed);
    VRAM_PEAK_MB.store(snapshot.vram_peak_mb, Ordering::Relaxed);
    SWAP_MB.store(snapshot.swap_mb, Ordering::Relaxed);
    THREADS.store(snapshot.threads, Ordering::Relaxed);
    MIMALLOC_MB.store(snapshot.mimalloc_mb, Ordering::Relaxed);
    PEAK_MB.store(snapshot.peak_mb, Ordering::Relaxed);
}

pub fn snapshot() -> MemorySnapshot {
    MemorySnapshot {
        rss_mb: RSS_MB.load(Ordering::Relaxed),
        rss_peak_mb: RSS_PEAK_MB.load(Ordering::Relaxed),
        vram_mb: VRAM_MB.load(Ordering::Relaxed),
        vram_peak_mb: VRAM_PEAK_MB.load(Ordering::Relaxed),
        swap_mb: SWAP_MB.load(Ordering::Relaxed),
        threads: THREADS.load(Ordering::Relaxed),
        mimalloc_mb: MIMALLOC_MB.load(Ordering::Relaxed),
        peak_mb: PEAK_MB.load(Ordering::Relaxed),
    }
}

pub fn memory_details() -> Option<String> {
    format_details(snapshot())
}

fn format_details(snapshot: MemorySnapshot) -> Option<String> {
    if snapshot.rss_mb == 0 {
        return None;
    }
    let details = if snapshot.vram_mb > 0 || snapshot.vram_peak_mb > 0 {
        format!(
            "RSS {} MB（峰值 {}）· 显存 {} MB（峰值 {}）",
            snapshot.rss_mb, snapshot.rss_peak_mb, snapshot.vram_mb, snapshot.vram_peak_mb
        )
    } else {
        format!(
            "RSS {} MB · 峰值 {} MB",
            snapshot.rss_mb, snapshot.rss_peak_mb
        )
    };
    if cfg!(feature = "heap-profile") {
        Some(format!("{details} · dhat"))
    } else {
        Some(details)
    }
}

#[cfg(test)]
mod tests {
    use super::{MemorySnapshot, format_details, record, snapshot};

    #[test]
    fn records_the_latest_snapshot() {
        let expected = MemorySnapshot {
            rss_mb: 128,
            rss_peak_mb: 160,
            vram_mb: 240,
            vram_peak_mb: 280,
            swap_mb: 4,
            threads: 12,
            mimalloc_mb: 64,
            peak_mb: 96,
        };
        record(expected);
        assert_eq!(snapshot(), expected);
    }

    #[test]
    fn empty_samples_have_no_details() {
        assert_eq!(format_details(MemorySnapshot::default()), None);
    }

    #[test]
    fn formats_rss_and_its_peak() {
        let details = format_details(MemorySnapshot {
            rss_mb: 128,
            rss_peak_mb: 160,
            ..Default::default()
        });
        let expected = if cfg!(feature = "heap-profile") {
            "RSS 128 MB · 峰值 160 MB · dhat"
        } else {
            "RSS 128 MB · 峰值 160 MB"
        };
        assert_eq!(details.as_deref(), Some(expected));
    }

    #[test]
    fn formats_rss_and_vram_together() {
        let details = format_details(MemorySnapshot {
            rss_mb: 248,
            rss_peak_mb: 268,
            vram_mb: 335,
            vram_peak_mb: 340,
            ..Default::default()
        });
        let expected = if cfg!(feature = "heap-profile") {
            "RSS 248 MB（峰值 268）· 显存 335 MB（峰值 340） · dhat"
        } else {
            "RSS 248 MB（峰值 268）· 显存 335 MB（峰值 340）"
        };
        assert_eq!(details.as_deref(), Some(expected));
    }
}
