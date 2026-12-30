use std::{fmt, fmt::Write as _, sync::Mutex};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemorySnapshot {
    pub rss_bytes: u64,
    pub rss_peak_bytes: u64,
    pub pss_bytes: Option<u64>,
    pub pss_peak_bytes: Option<u64>,
    pub private_bytes: Option<u64>,
    pub gpu_resident_bytes: Option<u64>,
    pub gpu_peak_bytes: Option<u64>,
    pub gpu_shared_bytes: Option<u64>,
    pub swap_bytes: u64,
    pub threads: u64,
    pub mimalloc_bytes: u64,
    pub mimalloc_peak_bytes: u64,
}

static LATEST: Mutex<Option<MemorySnapshot>> = Mutex::new(None);

pub fn record(snapshot: MemorySnapshot) {
    *LATEST.lock().unwrap_or_else(|err| err.into_inner()) = Some(snapshot);
}

pub fn snapshot() -> MemorySnapshot {
    LATEST
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .unwrap_or_default()
}

pub fn memory_details() -> Option<String> {
    snapshot().details()
}

struct Mib(Option<u64>);

impl fmt::Display for Mib {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(bytes) => write!(f, "{:.1} MiB", bytes as f64 / 1_048_576.),
            None => f.write_str("—"),
        }
    }
}

impl MemorySnapshot {
    pub fn details(self) -> Option<String> {
        if self.rss_bytes == 0 {
            return None;
        }
        let mut details = String::new();
        if self.pss_bytes.is_some() {
            write!(details, "分摊 PSS {}", Mib(self.pss_bytes)).ok()?;
            if self.pss_peak_bytes.is_some() {
                write!(details, "（采样峰值 {}）", Mib(self.pss_peak_bytes)).ok()?;
            }
            if self.private_bytes.is_some() {
                write!(details, " · 私有 {}", Mib(self.private_bytes)).ok()?;
            }
            details.push('\n');
        }
        write!(
            details,
            "驻留 RSS {}（峰值 {}）",
            Mib(Some(self.rss_bytes)),
            Mib(Some(self.rss_peak_bytes))
        )
        .ok()?;
        if cfg!(feature = "heap-profile") {
            details.push_str(" · dhat");
        }
        if self.gpu_resident_bytes.is_some()
            || self.gpu_peak_bytes.is_some()
            || self.gpu_shared_bytes.is_some()
        {
            write!(details, "\nGPU 驻留 {}", Mib(self.gpu_resident_bytes)).ok()?;
            if self.gpu_peak_bytes.is_some() {
                write!(details, "（采样峰值 {}）", Mib(self.gpu_peak_bytes)).ok()?;
            }
            if self.gpu_shared_bytes.is_some() {
                write!(details, " · 共享缓冲 {}", Mib(self.gpu_shared_bytes)).ok()?;
            }
            details.push_str("\nGPU 与进程内存可能重叠，请勿相加");
        }
        Some(details)
    }
}

impl fmt::Display for MemorySnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "rss={} hwm={} pss={} pss_peak={} private={} gpu_resident={} gpu_peak={} gpu_shared={} swap={} threads={} mimalloc={} peak={}",
            Mib(Some(self.rss_bytes)),
            Mib(Some(self.rss_peak_bytes)),
            Mib(self.pss_bytes),
            Mib(self.pss_peak_bytes),
            Mib(self.private_bytes),
            Mib(self.gpu_resident_bytes),
            Mib(self.gpu_peak_bytes),
            Mib(self.gpu_shared_bytes),
            Mib(Some(self.swap_bytes)),
            self.threads,
            Mib(Some(self.mimalloc_bytes)),
            Mib(Some(self.mimalloc_peak_bytes)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{MemorySnapshot, record, snapshot};

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn records_the_latest_snapshot() {
        let expected = MemorySnapshot {
            rss_bytes: 128 * MIB,
            rss_peak_bytes: 160 * MIB,
            pss_bytes: Some(96 * MIB),
            pss_peak_bytes: Some(107 * MIB),
            private_bytes: Some(88 * MIB),
            gpu_resident_bytes: Some(240 * MIB),
            gpu_peak_bytes: Some(280 * MIB),
            gpu_shared_bytes: Some(120 * MIB),
            swap_bytes: 4 * MIB,
            threads: 12,
            mimalloc_bytes: 64 * MIB,
            mimalloc_peak_bytes: 96 * MIB,
        };
        record(expected);
        assert_eq!(snapshot(), expected);
    }

    #[test]
    fn empty_samples_have_no_details() {
        assert_eq!(MemorySnapshot::default().details(), None);
    }

    #[test]
    fn formats_rss_without_inventing_missing_counters() {
        let details = MemorySnapshot {
            rss_bytes: 128 * MIB,
            rss_peak_bytes: 160 * MIB,
            ..Default::default()
        }
        .details();
        let expected = if cfg!(feature = "heap-profile") {
            "驻留 RSS 128.0 MiB（峰值 160.0 MiB） · dhat"
        } else {
            "驻留 RSS 128.0 MiB（峰值 160.0 MiB）"
        };
        assert_eq!(details.as_deref(), Some(expected));
    }

    #[test]
    fn distinguishes_shared_buffers_from_residency() {
        let mut sample = MemorySnapshot {
            rss_bytes: 220 * MIB,
            rss_peak_bytes: 224 * MIB,
            pss_bytes: Some(305 * MIB / 2),
            pss_peak_bytes: Some(160 * MIB),
            private_bytes: Some(104 * MIB),
            gpu_resident_bytes: Some(48 * MIB),
            gpu_peak_bytes: Some(148 * MIB),
            gpu_shared_bytes: Some(94 * MIB),
            ..Default::default()
        };
        let details = sample.details().expect("memory stats");
        assert!(
            details
                .starts_with("分摊 PSS 152.5 MiB（采样峰值 160.0 MiB） · 私有 104.0 MiB\n驻留 RSS")
        );
        assert!(
            details.contains("\nGPU 驻留 48.0 MiB（采样峰值 148.0 MiB） · 共享缓冲 94.0 MiB\n")
        );
        assert!(details.contains("请勿相加"));
        assert!(sample.to_string().contains("gpu_shared=94.0 MiB"));
        sample.gpu_shared_bytes = None;
        sample.gpu_resident_bytes = Some(0);
        let idle = sample.details().expect("idle GPU");
        assert!(!idle.contains("共享缓冲"));
        assert!(idle.contains("GPU 驻留 0.0 MiB"));
        sample.gpu_resident_bytes = None;
        assert!(sample.details().expect("closed GPU").contains("GPU 驻留 —"));
    }
}
