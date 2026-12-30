#define _POSIX_C_SOURCE 200809L
#include <math.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include <alsa/asoundlib.h>
#include <pipewire/pipewire.h>
#include <spa/param/audio/format-utils.h>

typedef void (*RigiliAudioFillFn)(
    void *userdata,
    float *out,
    uint32_t frames,
    double delay_secs
);

typedef struct {
    int is_pipewire;
    uint32_t sample_rate;
    RigiliAudioFillFn fill_cb;
    void *userdata;
    atomic_int active;
    atomic_int stop;

    /* PipeWire state */
    struct pw_thread_loop *pw_loop;
    struct pw_stream *pw_stream;
    int negotiating;

    /* ALSA fallback state */
    snd_pcm_t *alsa;
    pthread_t alsa_thread;
    pthread_mutex_t alsa_lock;
    int alsa_started;
} RigiliAudioOut;

static pthread_once_t g_pw_init_once = PTHREAD_ONCE_INIT;

static void init_pw_once(void) {
    pw_init(NULL, NULL);
}

static void on_pw_process(void *data) {
    RigiliAudioOut *out = (RigiliAudioOut *)data;
    struct pw_buffer *b = pw_stream_dequeue_buffer(out->pw_stream);
    if (!b) return;

    struct spa_buffer *buf = b->buffer;
    float *dst = (float *)buf->datas[0].data;
    if (!dst) {
        pw_stream_queue_buffer(out->pw_stream, b);
        return;
    }

    uint32_t stride = 2 * sizeof(float);
    uint32_t max_frames = buf->datas[0].maxsize / stride;
    uint64_t requested = b->requested ? b->requested : 1024;
    uint32_t n_frames = requested < max_frames ? (uint32_t)requested : max_frames;

    double delay_secs = 0.0;
    struct pw_time pwt;
    if (pw_stream_get_time_n(out->pw_stream, &pwt, sizeof(pwt)) == 0 && pwt.rate.denom > 0) {
        double rate_delay = (double)pwt.delay * (double)pwt.rate.num / (double)pwt.rate.denom;
        double queued = ((double)pwt.queued + (double)pwt.buffered) / (double)out->sample_rate;
        double elapsed = 0.0;
#if PW_CHECK_VERSION(1, 1, 0)
        uint64_t now = pw_stream_get_nsec(out->pw_stream);
        if (pwt.now > 0 && now > (uint64_t)pwt.now) {
            elapsed = (double)(now - (uint64_t)pwt.now) / 1e9;
        }
#endif
        delay_secs = rate_delay + queued - elapsed;
        if (delay_secs < 0.0 || !isfinite(delay_secs)) delay_secs = 0.0;
    }

    if (atomic_load(&out->active)) {
        out->fill_cb(out->userdata, dst, n_frames, delay_secs);
    } else {
        memset(dst, 0, (size_t)n_frames * stride);
    }

    buf->datas[0].chunk->offset = 0;
    buf->datas[0].chunk->stride = (int32_t)stride;
    buf->datas[0].chunk->size = n_frames * stride;
    b->size = n_frames;
    pw_stream_queue_buffer(out->pw_stream, b);
}

static void on_pw_state_changed(void *data, enum pw_stream_state old,
                                enum pw_stream_state state, const char *error) {
    (void)old;
    (void)state;
    (void)error;
    RigiliAudioOut *out = data;
    if (out->negotiating) pw_thread_loop_signal(out->pw_loop, false);
}

static const struct pw_stream_events g_pw_events = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = on_pw_state_changed,
    .process = on_pw_process,
};

static int negotiate_pipewire(RigiliAudioOut *out) {
    /* PAUSED can precede linking. Probe with silence until a sink actually starts the stream. */
    struct timespec deadline;
    if (pw_thread_loop_get_time(out->pw_loop, &deadline, 2 * SPA_NSEC_PER_SEC) < 0) return 0;
    for (;;) {
        enum pw_stream_state state = pw_stream_get_state(out->pw_stream, NULL);
        if (state == PW_STREAM_STATE_STREAMING) {
            return pw_stream_set_active(out->pw_stream, false) >= 0;
        }
        if (state == PW_STREAM_STATE_ERROR || state == PW_STREAM_STATE_UNCONNECTED) return 0;
        if (pw_thread_loop_timed_wait_full(out->pw_loop, &deadline) < 0) return 0;
    }
}

static void close_pipewire(RigiliAudioOut *out) {
    pw_thread_loop_stop(out->pw_loop);
    pw_stream_destroy(out->pw_stream);
    pw_thread_loop_destroy(out->pw_loop);
    out->pw_stream = NULL;
    out->pw_loop = NULL;
}

static int try_init_pipewire(RigiliAudioOut *out) {
    pthread_once(&g_pw_init_once, init_pw_once);

    out->pw_loop = pw_thread_loop_new("rigili-audio", NULL);
    if (!out->pw_loop) return 0;

    struct pw_properties *props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Audio",
        PW_KEY_MEDIA_CATEGORY, "Playback",
        PW_KEY_MEDIA_ROLE, "Movie",
        PW_KEY_APP_NAME, "Rigili",
        PW_KEY_NODE_NAME, "rigili",
        NULL
    );

    pw_thread_loop_lock(out->pw_loop);
    out->pw_stream = pw_stream_new_simple(
        pw_thread_loop_get_loop(out->pw_loop),
        "Rigili Playback",
        props,
        &g_pw_events,
        out
    );
    if (!out->pw_stream) {
        pw_thread_loop_unlock(out->pw_loop);
        pw_thread_loop_destroy(out->pw_loop);
        out->pw_loop = NULL;
        return 0;
    }

    uint8_t pod_buf[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(pod_buf, sizeof(pod_buf));
    struct spa_audio_info_raw info = SPA_AUDIO_INFO_RAW_INIT(
        .format = SPA_AUDIO_FORMAT_F32,
        .channels = 2,
        .rate = out->sample_rate,
        .position = { SPA_AUDIO_CHANNEL_FL, SPA_AUDIO_CHANNEL_FR }
    );
    const struct spa_pod *params[1];
    params[0] = spa_format_audio_raw_build(&b, SPA_PARAM_EnumFormat, &info);

    int ret = pw_stream_connect(
        out->pw_stream,
        PW_DIRECTION_OUTPUT,
        PW_ID_ANY,
        (enum pw_stream_flags)(
            PW_STREAM_FLAG_AUTOCONNECT |
            PW_STREAM_FLAG_MAP_BUFFERS |
            PW_STREAM_FLAG_RT_PROCESS
        ),
        params,
        1
    );
    if (ret < 0 || pw_thread_loop_start(out->pw_loop) < 0) {
        pw_stream_destroy(out->pw_stream);
        out->pw_stream = NULL;
        pw_thread_loop_unlock(out->pw_loop);
        pw_thread_loop_destroy(out->pw_loop);
        out->pw_loop = NULL;
        return 0;
    }

    out->negotiating = 1;
    int ready = negotiate_pipewire(out);
    out->negotiating = 0;
    pw_thread_loop_unlock(out->pw_loop);
    if (!ready) {
        close_pipewire(out);
        return 0;
    }
    out->is_pipewire = 1;
    return 1;
}

static void *alsa_worker(void *arg) {
    RigiliAudioOut *out = (RigiliAudioOut *)arg;
    const uint32_t chunk = 512;
    float buf[512 * 2];

    while (!atomic_load(&out->stop)) {
        pthread_mutex_lock(&out->alsa_lock);
        if (!atomic_load(&out->active)) {
            pthread_mutex_unlock(&out->alsa_lock);
            struct timespec ts = { .tv_sec = 0, .tv_nsec = 10000000L };
            nanosleep(&ts, NULL);
            continue;
        }
        double delay_secs = 0.0;
        snd_pcm_sframes_t delay_frames = 0;
        if (snd_pcm_delay(out->alsa, &delay_frames) == 0 && delay_frames > 0) {
            delay_secs = (double)delay_frames / (double)out->sample_rate;
        }
        out->fill_cb(out->userdata, buf, chunk, delay_secs);
        uint32_t offset = 0;
        int recovered = 0;
        while (offset < chunk) {
            snd_pcm_sframes_t written = snd_pcm_writei(out->alsa, buf + 2 * offset, chunk - offset);
            if (written > 0) {
                offset += (uint32_t)written;
            } else if (!recovered && written < 0 && snd_pcm_recover(out->alsa, (int)written, 1) == 0) {
                recovered = 1;
            } else {
                break;
            }
        }
        pthread_mutex_unlock(&out->alsa_lock);
    }
    return NULL;
}

static int try_init_alsa(RigiliAudioOut *out) {
    if (snd_pcm_open(&out->alsa, "default", SND_PCM_STREAM_PLAYBACK, 0) < 0) {
        return 0;
    }
    int ret = snd_pcm_set_params(
        out->alsa,
        SND_PCM_FORMAT_FLOAT_LE,
        SND_PCM_ACCESS_RW_INTERLEAVED,
        2,
        out->sample_rate,
        1,
        50000
    );
    if (ret < 0 || pthread_mutex_init(&out->alsa_lock, NULL) != 0) {
        snd_pcm_close(out->alsa);
        out->alsa = NULL;
        return 0;
    }
    if (pthread_create(&out->alsa_thread, NULL, alsa_worker, out) != 0) {
        pthread_mutex_destroy(&out->alsa_lock);
        snd_pcm_close(out->alsa);
        out->alsa = NULL;
        return 0;
    }
    out->alsa_started = 1;
    out->is_pipewire = 0;
    return 1;
}

RigiliAudioOut *rigili_audio_open(
    uint32_t sample_rate,
    RigiliAudioFillFn fill_cb,
    void *userdata
) {
    RigiliAudioOut *out = (RigiliAudioOut *)calloc(1, sizeof(RigiliAudioOut));
    if (!out) return NULL;
    out->sample_rate = sample_rate > 0 ? sample_rate : 48000;
    out->fill_cb = fill_cb;
    out->userdata = userdata;
    atomic_init(&out->active, 0);
    atomic_init(&out->stop, 0);

    if (try_init_pipewire(out) || try_init_alsa(out)) {
        return out;
    }
    free(out);
    return NULL;
}

void rigili_audio_set_active(RigiliAudioOut *out, int active) {
    if (!out) return;
    atomic_store(&out->active, active ? 1 : 0);
    if (out->is_pipewire && out->pw_loop && out->pw_stream) {
        pw_thread_loop_lock(out->pw_loop);
        pw_stream_set_active(out->pw_stream, active != 0);
        pw_thread_loop_unlock(out->pw_loop);
    }
}

void rigili_audio_flush(RigiliAudioOut *out) {
    if (!out) return;
    if (out->is_pipewire && out->pw_loop && out->pw_stream) {
        pw_thread_loop_lock(out->pw_loop);
        pw_stream_flush(out->pw_stream, false);
        pw_thread_loop_unlock(out->pw_loop);
    } else if (out->alsa) {
        pthread_mutex_lock(&out->alsa_lock);
        snd_pcm_drop(out->alsa);
        snd_pcm_prepare(out->alsa);
        pthread_mutex_unlock(&out->alsa_lock);
    }
}

void rigili_audio_close(RigiliAudioOut *out) {
    if (!out) return;
    atomic_store(&out->active, 0);
    atomic_store(&out->stop, 1);
    if (out->is_pipewire && out->pw_loop) {
        close_pipewire(out);
    }
    if (out->alsa_started) {
        pthread_join(out->alsa_thread, NULL);
        pthread_mutex_destroy(&out->alsa_lock);
    }
    if (out->alsa) {
        snd_pcm_drop(out->alsa);
        snd_pcm_close(out->alsa);
    }
    free(out);
}
