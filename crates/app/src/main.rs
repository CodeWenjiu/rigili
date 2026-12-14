rigili_macro::mod_prv!(app, pages, shared);

use crate::app::platform::assets::AppAssets;

#[cfg(not(feature = "heap-profile"))]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(feature = "heap-profile")]
#[global_allocator]
static ALLOCATOR: dhat::Alloc = dhat::Alloc;

fn tune_allocator() {
    // mimalloc v3 enum indices from `mimalloc.h`: commit on demand, purge
    // immediately at 64KiB granularity, disable THP, and avoid retaining
    // empty pages per thread.
    const MI_OPTION_ARENA_EAGER_COMMIT: libmimalloc_sys::mi_option_t = 4;
    const MI_OPTION_PURGE_DELAY: libmimalloc_sys::mi_option_t = 15;
    const MI_OPTION_PAGE_RECLAIM_ON_FREE: libmimalloc_sys::mi_option_t = 35;
    const MI_OPTION_PAGE_FULL_RETAIN: libmimalloc_sys::mi_option_t = 36;
    const MI_OPTION_PAGE_COMMIT_ON_DEMAND: libmimalloc_sys::mi_option_t = 40;
    const MI_OPTION_ALLOW_THP: libmimalloc_sys::mi_option_t = 43;
    const MI_OPTION_MINIMAL_PURGE_SIZE: libmimalloc_sys::mi_option_t = 44;
    // SAFETY: runs at startup before any worker thread exists.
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
    // SAFETY: configuring glibc malloc thresholds at startup bounds arena bloat
    // from FFmpeg, VA-API, PipeWire, and Vulkan driver threads.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
        libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 128 * 1024);
    }

    #[cfg(target_os = "linux")]
    const PR_SET_THP_DISABLE: libc::c_int = 41;
    #[cfg(target_os = "linux")]
    // SAFETY: `PR_SET_THP_DISABLE` ignores the remaining arguments.
    unsafe {
        libc::prctl(PR_SET_THP_DISABLE, 1, 0, 0, 0);
    }
}

#[cfg(feature = "video-monitor")]
fn monitor_log() -> Option<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::{Layer as _, filter::LevelFilter, layer::SubscriberExt as _};

    let dir = rigili_bilibili::store::data_dir().unwrap_or_else(std::env::temp_dir);
    if let Err(error) = std::fs::create_dir_all(&dir) {
        eprintln!("cannot create {}: {error}", dir.display());
        return None;
    }
    let path = dir.join("monitor.log");
    if let Err(error) = create_log_file(&path) {
        eprintln!("cannot create {}: {error}", path.display());
        return None;
    }

    let (writer, guard) =
        tracing_appender::non_blocking(tracing_appender::rolling::never(&dir, "monitor.log"));
    // Keep the crates we depend on quiet: their INFO chatter is not what a
    // playback session needs, but their warnings can still explain a stall.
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

#[cfg(not(feature = "video-monitor"))]
fn monitor_log() -> Option<()> {
    None
}

#[cfg(all(unix, feature = "video-monitor"))]
fn create_log_file(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(all(not(unix), feature = "video-monitor"))]
fn create_log_file(path: &std::path::Path) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map(drop)
}

fn watch_memory() {
    std::thread::Builder::new()
        .name("mem-watch".into())
        .spawn(|| {
            use std::io::Read as _;

            let mut tick = 0u64;
            let mut vram_peak_mb = 0u64;
            let mut status = String::with_capacity(2048);
            let mut fdinfo = String::with_capacity(1024);
            let mut seen_clients = Vec::with_capacity(8);
            loop {
                status.clear();
                if let Ok(mut file) = std::fs::File::open("/proc/self/status") {
                    let _ = file.read_to_string(&mut status);
                }
                let vram_mb = read_drm_vram_mb(&mut fdinfo, &mut seen_clients);
                vram_peak_mb = vram_peak_mb.max(vram_mb);
                let mut commit = 0usize;
                let mut peak_commit = 0usize;
                // SAFETY: `mi_process_info` only writes the counters it is
                // handed; the statistics arguments are optional.
                unsafe {
                    libmimalloc_sys::mi_process_info(
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        &mut commit,
                        &mut peak_commit,
                        std::ptr::null_mut(),
                    );
                }
                let snapshot = rigili_monitor::MemorySnapshot {
                    rss_mb: status_kb(&status, "VmRSS:") / 1024,
                    rss_peak_mb: status_kb(&status, "VmHWM:") / 1024,
                    vram_mb,
                    vram_peak_mb,
                    swap_mb: status_kb(&status, "VmSwap:") / 1024,
                    threads: status_kb(&status, "Threads:"),
                    mimalloc_mb: commit as u64 / (1024 * 1024),
                    peak_mb: peak_commit as u64 / (1024 * 1024),
                };
                rigili_monitor::record(snapshot);
                if tick.is_multiple_of(30) {
                    if tick > 0 {
                        rigili_core::memory::trim_c_heap();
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
                tick += 1;
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        })
        .ok();
}

fn status_kb(status: &str, name: &str) -> u64 {
    status
        .lines()
        .find_map(|line| line.strip_prefix(name))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|value| value.parse().ok())
        .unwrap_or_default()
}

fn read_drm_vram_mb(buf: &mut String, seen_clients: &mut Vec<u64>) -> u64 {
    use std::io::Read as _;

    seen_clients.clear();
    let Ok(entries) = std::fs::read_dir("/proc/self/fdinfo") else {
        return 0;
    };
    let mut total_bytes = 0u64;
    for entry in entries.flatten() {
        buf.clear();
        let Ok(mut file) = std::fs::File::open(entry.path()) else {
            continue;
        };
        if file.read_to_string(buf).is_err() {
            continue;
        }
        if let Some((client_id, bytes)) = parse_drm_fdinfo(buf)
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
    let mut resident_bytes = 0u64;
    let mut has_resident = false;
    let mut memory_bytes = 0u64;

    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("drm-client-id:") {
            client_id = rest.trim().parse().ok();
        } else if let Some(rest) = line.strip_prefix("drm-resident-") {
            if let Some((_, value)) = rest.split_once(':') {
                has_resident = true;
                resident_bytes = resident_bytes.saturating_add(parse_drm_size_bytes(value));
            }
        } else if let Some(rest) = line.strip_prefix("drm-memory-")
            && let Some((_, value)) = rest.split_once(':')
        {
            memory_bytes = memory_bytes.saturating_add(parse_drm_size_bytes(value));
        }
    }

    client_id.map(|id| {
        (
            id,
            if has_resident {
                resident_bytes
            } else {
                memory_bytes
            },
        )
    })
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

#[cfg(feature = "heap-profile")]
fn heap_profiler() -> dhat::Profiler {
    let dir = rigili_bilibili::store::data_dir().unwrap_or_else(std::env::temp_dir);
    if let Err(error) = std::fs::create_dir_all(&dir) {
        eprintln!("cannot create {}: {error}", dir.display());
    }
    let path = dir.join("dhat-heap.json");
    eprintln!("heap profile: {}", path.display());
    dhat::Profiler::builder().file_name(path).build()
}

fn main() {
    #[cfg(feature = "heap-profile")]
    let _profiler = heap_profiler();
    tune_allocator();
    let _monitor_log = monitor_log();
    watch_memory();
    app::platform::gpu::prefer_vulkan();
    install_diagnostics();
    let platform = gpui_kit::platform::current_platform(false);
    gpui_kit::Application::with_platform(platform.clone())
        .with_assets(AppAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            rigili_core::toast::init(cx);
            rigili_core::init_shortcut_help(cx);
            cx.set_cursor_hide_mode(gpui_kit::CursorHideMode::Never);
            app::shortcuts::bind(cx);
            rigili_playback::shortcuts::bind(cx);
            rigili_playback::settings::init(cx);
            rigili_core::emotes::init(cx);
            app::preferences::init(cx);
            rigili_core::cursor::init(cx, platform.clone());
            cx.set_global(rigili_core::login::LoginState::default());
            app::platform::init(cx);
            rigili_core::client::init(cx);
            shared::media::watch_later::init(cx);
            shared::media::preview::init(cx);

            if let Err(error) = app::shell::open_main(cx) {
                eprintln!("failed to open window: {error}");
            }
        });
}

#[cfg(feature = "video-monitor")]
fn install_diagnostics() {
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

    static LOGGER: StderrLogger = StderrLogger;
    let _ = log::set_logger(&LOGGER).map(|()| log::set_max_level(log::LevelFilter::Warn));
}

#[cfg(not(feature = "video-monitor"))]
fn install_diagnostics() {}

#[cfg(test)]
mod tests {
    use super::{parse_drm_fdinfo, parse_drm_size_bytes};

    #[test]
    fn parses_drm_size_units() {
        assert_eq!(parse_drm_size_bytes("0"), 0);
        assert_eq!(parse_drm_size_bytes("5124 KiB"), 5124 * 1024);
        assert_eq!(parse_drm_size_bytes("12 MiB"), 12 * 1024 * 1024);
        assert_eq!(parse_drm_size_bytes("2 GiB"), 2 * 1024 * 1024 * 1024);
    }

    #[test]
    fn parses_i915_and_amdgpu_drm_fdinfo() {
        let i915 = "\
drm-driver:\ti915
drm-client-id:\t11224
drm-resident-stolen-local0:\t0
drm-resident-system0:\t337508 KiB
drm-total-system0:\t347764 KiB
";
        assert_eq!(parse_drm_fdinfo(i915), Some((11224, 337_508 * 1024)));

        let legacy = "\
drm-driver:\tamdgpu
drm-client-id:\t42
drm-memory-vram:\t128 MiB
drm-memory-gtt:\t16 MiB
";
        assert_eq!(parse_drm_fdinfo(legacy), Some((42, 144 * 1024 * 1024)));

        assert_eq!(parse_drm_fdinfo("pos:\t0\nflags:\t02000002\n"), None);
    }
}
