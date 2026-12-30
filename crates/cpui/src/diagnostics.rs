use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Read as _,
    sync::mpsc,
    thread::{self, JoinHandle},
    time::Duration,
};

use rigili_monitor::MemorySnapshot;

#[cfg(not(feature = "heap-profile"))]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(feature = "heap-profile")]
#[global_allocator]
static ALLOCATOR: dhat::Alloc = dhat::Alloc;

struct Diagnostics {
    stop: mpsc::Sender<()>,
    watcher: Option<JoinHandle<()>>,
    #[cfg(feature = "video-monitor")]
    _log: Option<tracing_appender::non_blocking::WorkerGuard>,
    #[cfg(feature = "heap-profile")]
    _profiler: Option<dhat::Profiler>,
}

impl Drop for Diagnostics {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
    }
}

#[must_use = "keep the diagnostics guard alive until shutdown"]
pub(crate) fn init() -> impl Drop {
    tune_allocator();
    #[cfg(feature = "heap-profile")]
    let profiler = heap_profiler();
    #[cfg(feature = "video-monitor")]
    let log = monitor_log();
    #[cfg(feature = "video-monitor")]
    install_stderr_logger();

    let (stop, receiver) = mpsc::channel();
    let watcher = thread::Builder::new()
        .name("mem-watch".into())
        .spawn(move || watch_memory(receiver))
        .inspect_err(|error| eprintln!("cannot start memory monitor: {error}"))
        .ok();
    Diagnostics {
        stop,
        watcher,
        #[cfg(feature = "video-monitor")]
        _log: log,
        #[cfg(feature = "heap-profile")]
        _profiler: profiler,
    }
}

pub(crate) fn memory_label() -> String {
    rigili_monitor::memory_details().unwrap_or_default()
}

fn tune_allocator() {
    // Option indices from mimalloc v3's mimalloc.h.
    const MI_OPTION_ARENA_EAGER_COMMIT: libmimalloc_sys::mi_option_t = 4;
    const MI_OPTION_PURGE_DELAY: libmimalloc_sys::mi_option_t = 15;
    const MI_OPTION_PAGE_RECLAIM_ON_FREE: libmimalloc_sys::mi_option_t = 35;
    const MI_OPTION_PAGE_FULL_RETAIN: libmimalloc_sys::mi_option_t = 36;
    const MI_OPTION_PAGE_COMMIT_ON_DEMAND: libmimalloc_sys::mi_option_t = 40;
    const MI_OPTION_ALLOW_THP: libmimalloc_sys::mi_option_t = 43;
    const MI_OPTION_MINIMAL_PURGE_SIZE: libmimalloc_sys::mi_option_t = 44;
    // SAFETY: init runs before the runtime and its worker threads start.
    unsafe {
        libmimalloc_sys::mi_option_set(MI_OPTION_ARENA_EAGER_COMMIT, 0);
        libmimalloc_sys::mi_option_set(MI_OPTION_PURGE_DELAY, 0);
        libmimalloc_sys::mi_option_set(MI_OPTION_PAGE_RECLAIM_ON_FREE, 1);
        libmimalloc_sys::mi_option_set(MI_OPTION_PAGE_FULL_RETAIN, 0);
        libmimalloc_sys::mi_option_set(MI_OPTION_PAGE_COMMIT_ON_DEMAND, 1);
        libmimalloc_sys::mi_option_set(MI_OPTION_ALLOW_THP, 0);
        libmimalloc_sys::mi_option_set(MI_OPTION_MINIMAL_PURGE_SIZE, 64);
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: set glibc arena limits before starting native library threads.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
        libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 128 * 1024);
    }

    #[cfg(target_os = "linux")]
    // SAFETY: PR_SET_THP_DISABLE takes an integer flag and three zero arguments.
    unsafe {
        const PR_SET_THP_DISABLE: libc::c_int = 41;
        libc::prctl(PR_SET_THP_DISABLE, 1 as libc::c_ulong, 0, 0, 0);
    }
}

#[cfg(any(feature = "video-monitor", feature = "heap-profile"))]
fn diagnostic_path(name: &str) -> Option<std::path::PathBuf> {
    let dir = rigili_bilibili::store::data_dir().unwrap_or_else(std::env::temp_dir);
    if let Err(error) = fs::create_dir_all(&dir) {
        eprintln!("cannot create {}: {error}", dir.display());
        return None;
    }
    Some(dir.join(name))
}

#[cfg(feature = "heap-profile")]
fn heap_profiler() -> Option<dhat::Profiler> {
    let path = diagnostic_path("dhat-heap.json")?;
    eprintln!("heap profile: {}", path.display());
    Some(dhat::Profiler::builder().file_name(path).build())
}

#[cfg(feature = "video-monitor")]
fn monitor_log() -> Option<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::{Layer as _, filter::LevelFilter, layer::SubscriberExt as _};

    let path = diagnostic_path("monitor.log")?;
    let file = open_log(&path)
        .inspect_err(|error| eprintln!("cannot open {}: {error}", path.display()))
        .ok()?;
    let (writer, guard) = tracing_appender::non_blocking(file);
    let filter = tracing_subscriber::filter::Targets::new()
        .with_default(LevelFilter::WARN)
        .with_target("rigili", LevelFilter::INFO);
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .with_writer(writer)
            .with_ansi(false)
            .with_thread_names(true)
            .with_filter(filter),
    );
    if let Err(error) = tracing::subscriber::set_global_default(subscriber) {
        eprintln!("cannot install the monitor log: {error}");
        return None;
    }
    eprintln!("monitor log: {}", path.display());
    Some(guard)
}

#[cfg(feature = "video-monitor")]
fn open_log(path: &std::path::Path) -> std::io::Result<fs::File> {
    #[cfg(unix)]
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    let mut options = fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    let file = options.open(path)?;
    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

#[cfg(feature = "video-monitor")]
fn install_stderr_logger() {
    struct StderrLogger;

    impl log::Log for StderrLogger {
        fn enabled(&self, metadata: &log::Metadata) -> bool {
            metadata.level() <= log::Level::Warn
        }

        fn log(&self, record: &log::Record) {
            if self.enabled(record.metadata()) {
                eprintln!("[{} {}] {}", record.level(), record.target(), record.args());
            }
        }

        fn flush(&self) {}
    }

    if log::set_logger(&StderrLogger).is_ok() {
        log::set_max_level(log::LevelFilter::Warn);
    }
}

fn watch_memory(stop: mpsc::Receiver<()>) {
    let mut status = String::with_capacity(2048);
    let mut rollup = String::with_capacity(1024);
    let mut fdinfo = String::with_capacity(1024);
    let mut snapshot = MemorySnapshot::default();
    for tick in 0u64.. {
        read_proc("/proc/self/status", &mut status);
        read_proc("/proc/self/smaps_rollup", &mut rollup);
        let gpu = read_gpu_memory(&mut fdinfo);
        update_memory(&mut snapshot, &status, &rollup, gpu);
        (snapshot.mimalloc_bytes, snapshot.mimalloc_peak_bytes) = mimalloc_commit_bytes();
        rigili_monitor::record(snapshot);
        if tick.is_multiple_of(30) {
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            if tick > 0 {
                // SAFETY: glibc's malloc_trim is thread-safe and takes no pointers.
                unsafe { libc::malloc_trim(0) };
            }
            rigili_monitor::monitor!("mem", "{snapshot}");
        }
        if stop.recv_timeout(Duration::from_secs(1)) != Err(mpsc::RecvTimeoutError::Timeout) {
            break;
        }
    }
}

fn mimalloc_commit_bytes() -> (u64, u64) {
    use std::ptr::null_mut;

    let mut commit = 0usize;
    let mut peak = 0usize;
    // SAFETY: both outputs are writable and mimalloc accepts null for unused counters.
    unsafe {
        libmimalloc_sys::mi_process_info(
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            &mut commit,
            &mut peak,
            null_mut(),
        );
    }
    (commit as u64, peak as u64)
}

fn read_proc(path: &str, buf: &mut String) {
    buf.clear();
    if fs::File::open(path)
        .and_then(|mut file| file.read_to_string(buf))
        .is_err()
    {
        buf.clear();
    }
}

fn status_value(status: &str, name: &str) -> Option<u64> {
    status
        .lines()
        .find_map(|line| line.strip_prefix(name))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

fn kib_bytes(data: &str, name: &str) -> Option<u64> {
    status_value(data, name)?.checked_mul(1024)
}

fn update_memory(s: &mut MemorySnapshot, status: &str, rollup: &str, gpu: GpuMemory) {
    s.rss_bytes = kib_bytes(rollup, "Rss:")
        .or_else(|| kib_bytes(status, "VmRSS:"))
        .unwrap_or_default();
    s.rss_peak_bytes = s
        .rss_peak_bytes
        .max(kib_bytes(status, "VmHWM:").unwrap_or_default())
        .max(s.rss_bytes);
    s.pss_bytes = kib_bytes(rollup, "Pss:");
    s.pss_peak_bytes = s.pss_peak_bytes.max(s.pss_bytes);
    s.private_bytes = kib_bytes(rollup, "Private_Clean:")
        .zip(kib_bytes(rollup, "Private_Dirty:"))
        .map(|(clean, dirty)| clean.saturating_add(dirty));
    s.gpu_resident_bytes = gpu.resident;
    s.gpu_peak_bytes = s.gpu_peak_bytes.max(gpu.resident);
    s.gpu_shared_bytes = gpu.shared;
    s.swap_bytes = kib_bytes(status, "VmSwap:").unwrap_or_default();
    s.threads = status_value(status, "Threads:").unwrap_or_default();
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct GpuMemory {
    resident: Option<u64>,
    shared: Option<u64>,
}

impl GpuMemory {
    fn combine(self, other: Self) -> Self {
        Self {
            resident: self
                .resident
                .zip(other.resident)
                .map(|(a, b)| a.saturating_add(b)),
            shared: self
                .shared
                .zip(other.shared)
                .map(|(a, b)| a.saturating_add(b)),
        }
    }
}

#[derive(Default)]
struct GpuClients {
    seen: HashSet<(Option<String>, u64)>,
    memory: Option<GpuMemory>,
}

impl GpuClients {
    fn add(&mut self, content: &str) {
        let Some(id) = status_value(content, "drm-client-id:") else {
            return;
        };
        let device = content
            .lines()
            .find_map(|line| line.strip_prefix("drm-pdev:"))
            .map(|value| value.trim().to_owned());
        if !self.seen.insert((device, id)) {
            return;
        }
        if let Some(memory) = parse_drm_memory(content) {
            self.memory = Some(self.memory.map_or(memory, |prev| prev.combine(memory)));
        }
    }
}

fn read_gpu_memory(buf: &mut String) -> GpuMemory {
    let mut clients = GpuClients::default();
    if let Ok(entries) = fs::read_dir("/proc/self/fdinfo") {
        for entry in entries.flatten() {
            buf.clear();
            if let Ok(mut file) = fs::File::open(entry.path())
                && file.read_to_string(buf).is_ok()
            {
                clients.add(buf);
            }
        }
    }
    clients.memory.unwrap_or_default()
}

fn parse_drm_memory(content: &str) -> Option<GpuMemory> {
    #[derive(Default)]
    struct Region {
        resident: Option<u64>,
        legacy: Option<u64>,
        shared: Option<u64>,
    }
    let mut regions = HashMap::<&str, Region>::new();
    for line in content.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if let Some(name) = key.strip_prefix("drm-resident-") {
            regions.entry(name).or_default().resident = parse_drm_size_bytes(value);
        } else if let Some(name) = key.strip_prefix("drm-memory-") {
            regions.entry(name).or_default().legacy = parse_drm_size_bytes(value);
        } else if let Some(name) = key.strip_prefix("drm-shared-") {
            regions.entry(name).or_default().shared = parse_drm_size_bytes(value);
        }
    }
    // DRM shared buffers can be nonresident, so subtracting them cannot yield private residency.
    regions
        .into_values()
        .map(|region| GpuMemory {
            resident: region.resident.or(region.legacy),
            shared: region.shared,
        })
        .reduce(GpuMemory::combine)
}

fn parse_drm_size_bytes(value: &str) -> Option<u64> {
    let mut parts = value.split_whitespace();
    let num = parts.next()?.parse::<u64>().ok()?;
    let multiplier = match parts.next() {
        Some("KiB") => 1024,
        Some("MiB") => 1024 * 1024,
        Some("GiB") => 1024 * 1024 * 1024,
        None | Some("B") => 1,
        _ => return None,
    };
    num.checked_mul(multiplier)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_proportional_and_private_pages_separately_from_rss() {
        let mut snapshot = MemorySnapshot::default();
        let status = "VmRSS: 2048 kB\nVmHWM: 4096 kB\nThreads: 7\nVmSwap: 4 kB\n";
        let rollup = "Rss: 2060 kB\nPss_Dirty: 700 kB\nPss: 1536 kB\nPrivate_Clean: 12 kB\n\
                      Private_Dirty: 1012 kB\nShared_Dirty: 1036 kB\n";
        let gpu = GpuMemory {
            resident: Some(2000),
            shared: Some(3000),
        };
        update_memory(&mut snapshot, status, rollup, gpu);
        assert_eq!(snapshot.rss_bytes, 2060 * 1024);
        assert_eq!(snapshot.rss_peak_bytes, 4096 * 1024);
        assert_eq!(snapshot.pss_bytes, Some(1536 * 1024));
        assert_eq!(snapshot.private_bytes, Some(1024 * 1024));
        assert_eq!(snapshot.threads, 7);
        assert_eq!(snapshot.swap_bytes, 4096);
        assert_eq!(snapshot.gpu_resident_bytes, Some(2000));
        assert_eq!(snapshot.gpu_shared_bytes, Some(3000));

        update_memory(&mut snapshot, status, "", GpuMemory::default());
        assert_eq!(snapshot.rss_bytes, 2048 * 1024);
        assert_eq!(snapshot.pss_bytes, None);
        assert_eq!(snapshot.private_bytes, None);
        assert_eq!(snapshot.gpu_resident_bytes, None);
        assert_eq!(snapshot.gpu_shared_bytes, None);
        assert_eq!(snapshot.gpu_peak_bytes, Some(2000));

        update_memory(
            &mut snapshot,
            "",
            "Rss: 4200 kB\nPss: 1024 kB\nPrivate_Clean: 8 kB",
            GpuMemory::default(),
        );
        assert_eq!(snapshot.pss_peak_bytes, Some(1536 * 1024));
        assert_eq!(snapshot.rss_peak_bytes, 4200 * 1024);
        assert_eq!(snapshot.private_bytes, None);
    }

    #[test]
    fn parses_drm_size_units() {
        assert_eq!(parse_drm_size_bytes("512"), Some(512));
        assert_eq!(parse_drm_size_bytes("5124 KiB"), Some(5124 * 1024));
        assert_eq!(parse_drm_size_bytes("12 MiB"), Some(12 * 1024 * 1024));
        assert_eq!(parse_drm_size_bytes("2 GiB"), Some(2 * 1024 * 1024 * 1024));
        assert_eq!(parse_drm_size_bytes("18446744073709551615 GiB"), None);
        assert_eq!(parse_drm_size_bytes("1 unknown"), None);
        assert_eq!(parse_drm_size_bytes("invalid"), None);
    }

    #[test]
    fn keeps_shared_buffers_separate_even_when_larger_than_residency() {
        let stats = parse_drm_memory(
            "drm-resident-stolen-local0: 8 KiB\ndrm-shared-stolen-local0: 0\n\
                                      drm-resident-system0: 337500 KiB\ndrm-total-system0: 600000 KiB\n\
                                      drm-shared-system0: 400000 KiB\n",
        );
        assert_eq!(
            stats,
            Some(GpuMemory {
                resident: Some(337_508 * 1024),
                shared: Some(400_000 * 1024),
            })
        );
    }

    #[test]
    fn handles_legacy_aliases_per_region_and_unknown_shared_counters() {
        let mixed = "drm-memory-vram: 128 MiB\ndrm-resident-vram: 0\ndrm-shared-vram: 0\n\
                     drm-memory-gtt: 16 MiB\n";
        assert_eq!(
            parse_drm_memory(mixed),
            Some(GpuMemory {
                resident: Some(16 * 1024 * 1024),
                shared: None,
            })
        );
        assert_eq!(parse_drm_memory("drm-total-vram: 128 MiB\n"), None);
    }

    #[test]
    fn counts_each_drm_client_once_per_device() {
        let mut clients = GpuClients::default();
        clients.add("drm-resident-vram: 88 MiB\n");
        clients.add("pos: 0\nflags: 02000002\n");
        assert_eq!(clients.memory, None);
        let stats = "drm-client-id: 7\ndrm-resident-system0: 128 MiB\ndrm-shared-system0: 16 MiB\n";
        clients.add(&format!("drm-pdev: 0000:00:02.0\n{stats}"));
        clients.add(&format!("drm-pdev: 0000:00:02.0\n{stats}"));
        clients.add(&format!("drm-pdev: 0000:01:00.0\n{stats}"));
        assert_eq!(
            clients.memory,
            Some(GpuMemory {
                resident: Some(256 * 1024 * 1024),
                shared: Some(32 * 1024 * 1024),
            })
        );
        clients.add("drm-client-id: 8\ndrm-memory-vram: 8 MiB\n");
        assert_eq!(
            clients.memory,
            Some(GpuMemory {
                resident: Some(264 * 1024 * 1024),
                shared: None,
            })
        );
    }
}
