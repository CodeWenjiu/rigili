use std::{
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
    let mut fdinfo = String::with_capacity(1024);
    let mut seen_clients = Vec::with_capacity(8);
    let mut vram_peak_mb = 0;
    for tick in 0u64.. {
        status.clear();
        if let Ok(mut file) = fs::File::open("/proc/self/status") {
            let _ = file.read_to_string(&mut status);
        }
        let vram_mb = read_drm_vram_mb(&mut fdinfo, &mut seen_clients);
        vram_peak_mb = vram_peak_mb.max(vram_mb);
        let (mimalloc_mb, peak_mb) = mimalloc_commit_mb();
        let snapshot = MemorySnapshot {
            rss_mb: status_value(&status, "VmRSS:") / 1024,
            rss_peak_mb: status_value(&status, "VmHWM:") / 1024,
            vram_mb,
            vram_peak_mb,
            swap_mb: status_value(&status, "VmSwap:") / 1024,
            threads: status_value(&status, "Threads:"),
            mimalloc_mb,
            peak_mb,
        };
        rigili_monitor::record(snapshot);
        if tick.is_multiple_of(30) {
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            if tick > 0 {
                // SAFETY: glibc's malloc_trim is thread-safe and takes no pointers.
                unsafe { libc::malloc_trim(0) };
            }
            rigili_monitor::monitor!(
                "mem",
                "rss={}MB hwm={}MB vram={}MB vram_peak={}MB swap={}MB threads={} mimalloc={}MB peak={}MB",
                snapshot.rss_mb,
                snapshot.rss_peak_mb,
                snapshot.vram_mb,
                snapshot.vram_peak_mb,
                snapshot.swap_mb,
                snapshot.threads,
                snapshot.mimalloc_mb,
                snapshot.peak_mb
            );
        }
        if stop.recv_timeout(Duration::from_secs(1)) != Err(mpsc::RecvTimeoutError::Timeout) {
            break;
        }
    }
}

fn mimalloc_commit_mb() -> (u64, u64) {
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
    (commit as u64 / (1024 * 1024), peak as u64 / (1024 * 1024))
}

fn status_value(status: &str, name: &str) -> u64 {
    status
        .lines()
        .find_map(|line| line.strip_prefix(name))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|value| value.parse().ok())
        .unwrap_or_default()
}

fn read_drm_vram_mb(buf: &mut String, seen_clients: &mut Vec<u64>) -> u64 {
    seen_clients.clear();
    let Ok(entries) = fs::read_dir("/proc/self/fdinfo") else {
        return 0;
    };
    let mut total_bytes = 0u64;
    for entry in entries.flatten() {
        buf.clear();
        let Ok(mut file) = fs::File::open(entry.path()) else {
            continue;
        };
        if file.read_to_string(buf).is_ok()
            && let Some((client_id, bytes)) = parse_drm_fdinfo(buf)
            && !seen_clients.contains(&client_id)
        {
            seen_clients.push(client_id);
            total_bytes = total_bytes.saturating_add(bytes);
        }
    }
    total_bytes / (1024 * 1024)
}

fn parse_drm_fdinfo(content: &str) -> Option<(u64, u64)> {
    let mut client_id = None;
    let mut resident = None::<u64>;
    let mut memory = 0u64;
    for line in content.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if key == "drm-client-id" {
            client_id = value.trim().parse().ok();
        } else if key.starts_with("drm-resident-") {
            resident = Some(
                resident
                    .unwrap_or_default()
                    .saturating_add(parse_drm_size_bytes(value)),
            );
        } else if key.starts_with("drm-memory-") {
            memory = memory.saturating_add(parse_drm_size_bytes(value));
        }
    }
    Some((client_id?, resident.unwrap_or(memory)))
}

fn parse_drm_size_bytes(value: &str) -> u64 {
    let mut parts = value.split_whitespace();
    let Some(num) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
        return 0;
    };
    match parts.next() {
        Some("KiB") => num.saturating_mul(1024),
        Some("MiB") => num.saturating_mul(1024 * 1024),
        Some("GiB") => num.saturating_mul(1024 * 1024 * 1024),
        _ => num,
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_drm_fdinfo, parse_drm_size_bytes, status_value};

    #[test]
    fn reads_status_counters_with_and_without_units() {
        let status = "VmRSS:\t2048 kB\nVmHWM: 4096 kB\nThreads: 7\nVmSwap: invalid\n";
        assert_eq!(status_value(status, "VmRSS:"), 2048);
        assert_eq!(status_value(status, "VmHWM:"), 4096);
        assert_eq!(status_value(status, "Threads:"), 7);
        assert_eq!(status_value(status, "VmSwap:"), 0);
        assert_eq!(status_value("", "VmRSS:"), 0);
    }

    #[test]
    fn parses_drm_size_units() {
        assert_eq!(parse_drm_size_bytes("512"), 512);
        assert_eq!(parse_drm_size_bytes("5124 KiB"), 5124 * 1024);
        assert_eq!(parse_drm_size_bytes("12 MiB"), 12 * 1024 * 1024);
        assert_eq!(parse_drm_size_bytes("2 GiB"), 2 * 1024 * 1024 * 1024);
        assert_eq!(parse_drm_size_bytes("18446744073709551615 GiB"), u64::MAX);
        assert_eq!(parse_drm_size_bytes("invalid"), 0);
    }

    #[test]
    fn prefers_resident_regions_even_when_zero() {
        let i915 = "drm-client-id:\t11224\ndrm-resident-stolen-local0: 8 KiB\n\
                    drm-resident-system0: 337500 KiB\ndrm-total-system0: 347764 KiB\n";
        assert_eq!(parse_drm_fdinfo(i915), Some((11224, 337_508 * 1024)));
        let mixed = "drm-client-id: 7\ndrm-memory-vram: 128 MiB\ndrm-resident-vram: 0\n";
        assert_eq!(parse_drm_fdinfo(mixed), Some((7, 0)));
    }

    #[test]
    fn falls_back_to_legacy_drm_memory_for_known_clients() {
        let legacy = "drm-client-id: 42\ndrm-memory-vram: 128 MiB\ndrm-memory-gtt: 16 MiB\n";
        assert_eq!(parse_drm_fdinfo(legacy), Some((42, 144 * 1024 * 1024)));
        assert_eq!(parse_drm_fdinfo("drm-memory-vram: 128 MiB\n"), None);
        assert_eq!(parse_drm_fdinfo("pos:\t0\nflags:\t02000002\n"), None);
    }
}
