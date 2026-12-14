fn main() {
    println!("cargo:rerun-if-changed=src/engine/ffmpeg_shim.c");
    println!("cargo:rerun-if-changed=src/engine/audio_shim.c");

    let mut ffmpeg_cc = cc::Build::new();
    ffmpeg_cc
        .file("src/engine/ffmpeg_shim.c")
        .flag("-std=c11")
        .opt_level(2);
    for lib in [
        "libavformat",
        "libavcodec",
        "libavutil",
        "libswresample",
        "libswscale",
        "libva",
        "libva-drm",
    ] {
        let probe = pkg_config::Config::new()
            .probe(lib)
            .unwrap_or_else(|error| panic!("pkg-config failed for {lib}: {error}"));
        for include in probe.include_paths {
            ffmpeg_cc.include(include);
        }
    }
    ffmpeg_cc.compile("rigili_ffmpeg_shim");

    let mut audio_cc = cc::Build::new();
    audio_cc
        .file("src/engine/audio_shim.c")
        .flag("-std=c11")
        .opt_level(2);
    for lib in ["libpipewire-0.3", "alsa"] {
        let probe = pkg_config::Config::new()
            .probe(lib)
            .unwrap_or_else(|error| panic!("pkg-config failed for {lib}: {error}"));
        for include in probe.include_paths {
            audio_cc.include(include);
        }
    }
    audio_cc.compile("rigili_audio_shim");
}
