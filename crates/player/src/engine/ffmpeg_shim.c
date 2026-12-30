#include <errno.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/avutil.h>
#include <libavutil/channel_layout.h>
#include <libavutil/dovi_meta.h>
#include <libavutil/error.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_vaapi.h>
#include <libavutil/imgutils.h>
#include <libavutil/log.h>
#include <libavutil/mastering_display_metadata.h>
#include <libavutil/opt.h>
#include <libavutil/pixdesc.h>
#include <libswresample/swresample.h>
#include <libswscale/swscale.h>

#include <va/va.h>
#include <va/va_drmcommon.h>

typedef int (*RigiliInterruptFn)(void *opaque);
typedef int (*RigiliAvioReadFn)(void *opaque, uint8_t *buf, int buf_size);
typedef int64_t (*RigiliAvioSeekFn)(void *opaque, int64_t offset, int whence);

typedef struct RigiliPktNode {
    AVPacket *pkt;
    struct RigiliPktNode *next;
} RigiliPktNode;

typedef struct {
    RigiliPktNode *head;
    RigiliPktNode *tail;
    int count;
    size_t bytes;
} RigiliPktQueue;

typedef struct {
    AVFormatContext *fmt;
    AVIOContext *avio;
    int video_stream;
    int audio_stream;
    AVCodecContext *video_dec;
    AVCodecContext *audio_dec;
    int video_threads;
    AVBufferRef *hw_device;
    int hw_vaapi_active;
    SwrContext *swr;
    int swr_pending;
    double audio_next_pts;
    struct SwsContext *sws;
    AVFrame *rgba;
    AVPacket *pkt;
    AVFrame *vframe;
    AVFrame *aframe;
    AVFrame *sw_frame;
    int audio_sample_rate;
    RigiliPktQueue vq;
    RigiliPktQueue aq;
    int wait_video_key;
} RigiliAv;

typedef struct {
    double duration;
    int32_t has_video;
    int32_t has_audio;
    int32_t width;
    int32_t height;
    int32_t hw_vaapi;
    char video_codec[32];
    char audio_codec[32];
    int32_t audio_source_rate;
    int32_t audio_channels;
    int32_t audio_bit_depth;
    int32_t dovi_profile;
} RigiliStreamInfo;

/* Color space enums shared with Rust & Vulkan shader */
enum {
    RIGILI_CS_BT709 = 0,
    RIGILI_CS_BT601 = 1,
    RIGILI_CS_BT2020 = 2,
};

enum {
    RIGILI_TRC_SDR = 0,
    RIGILI_TRC_PQ = 1,
    RIGILI_TRC_HLG = 2,
};

enum {
    RIGILI_PIX_NONE = 0,
    RIGILI_PIX_VAAPI = 1,
    RIGILI_PIX_YUV420P = 2,
    RIGILI_PIX_NV12 = 3,
    RIGILI_PIX_P010 = 4,
    RIGILI_PIX_YUV420P10 = 5,
    RIGILI_PIX_OTHER = 6,
};

typedef struct {
    double pts;
    double duration;
    int32_t width;
    int32_t height;
    int32_t pix_fmt;
    int32_t color_space;
    int32_t color_trc;
    int32_t full_range;
    uint32_t max_cll;
    uint32_t max_fall;
    uint32_t mastering_max_nits;
    uint32_t mastering_min_ten_thousandths;
    const uint8_t *planes[3];
    int32_t linesize[3];
} RigiliVideoFrame;

typedef struct {
    uint32_t fourcc;
    uint32_t width;
    uint32_t height;
    uint32_t num_objects;
    int32_t object_fds[4];
    uint32_t object_sizes[4];
    uint64_t object_modifiers[4];
    uint32_t num_layers;
    uint32_t layer_drm_format[4];
    uint32_t layer_object_index[4];
    uint32_t layer_offset[4];
    uint32_t layer_pitch[4];
} RigiliVaapiDmabuf;

void rigili_av_init_logging(void) {
    av_log_set_level(AV_LOG_ERROR);
}

static enum AVPixelFormat select_vaapi_format(
    AVCodecContext *ctx,
    const enum AVPixelFormat *pix_fmts
) {
    (void)ctx;
    for (const enum AVPixelFormat *p = pix_fmts; *p != AV_PIX_FMT_NONE; p++) {
        if (*p == AV_PIX_FMT_VAAPI) {
            return AV_PIX_FMT_VAAPI;
        }
    }
    return pix_fmts[0];
}

static int try_open_vaapi(AVBufferRef **out_dev) {
    static const char *const nodes[] = {
        "/dev/dri/renderD128",
        "/dev/dri/renderD129",
        NULL,
    };
    for (int i = 0; nodes[i] != NULL; i++) {
        if (access(nodes[i], R_OK | W_OK) != 0) {
            continue;
        }
        AVBufferRef *dev = NULL;
        if (av_hwdevice_ctx_create(&dev, AV_HWDEVICE_TYPE_VAAPI, nodes[i], NULL, 0) == 0) {
            *out_dev = dev;
            return 1;
        }
    }
    return 0;
}

static void copy_codec_name(char dst[32], const AVCodec *codec) {
    dst[0] = '\0';
    if (codec && codec->name) {
        snprintf(dst, 32, "%s", codec->name);
    }
}

static int open_decoders(
    RigiliAv *ctx,
    int want_video,
    int want_audio,
    int want_hwdec,
    int video_threads,
    int audio_out_rate
) {
    ctx->video_stream = -1;
    ctx->audio_stream = -1;
    ctx->audio_sample_rate = audio_out_rate > 0 ? audio_out_rate : 48000;

    if (want_video) {
        ctx->video_threads = video_threads;
        int idx = av_find_best_stream(ctx->fmt, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0);
        if (idx >= 0) {
            AVStream *st = ctx->fmt->streams[idx];
            const AVCodec *codec = avcodec_find_decoder(st->codecpar->codec_id);
            if (codec) {
                AVCodecContext *dec = avcodec_alloc_context3(codec);
                if (!dec) return AVERROR(ENOMEM);
                int ret = avcodec_parameters_to_context(dec, st->codecpar);
                if (ret < 0) {
                    avcodec_free_context(&dec);
                    return ret;
                }
                dec->thread_count = video_threads > 0 ? video_threads : 2;
                dec->pkt_timebase = st->time_base;

                if (want_hwdec) {
                    int supports_vaapi = 0;
                    for (int i = 0;; i++) {
                        const AVCodecHWConfig *cfg = avcodec_get_hw_config(codec, i);
                        if (!cfg) break;
                        if ((cfg->methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX) &&
                            cfg->device_type == AV_HWDEVICE_TYPE_VAAPI) {
                            supports_vaapi = 1;
                            break;
                        }
                    }
                    if (supports_vaapi && try_open_vaapi(&ctx->hw_device)) {
                        dec->hw_device_ctx = av_buffer_ref(ctx->hw_device);
                        dec->get_format = select_vaapi_format;
                        ctx->hw_vaapi_active = 1;
                    }
                }

                ret = avcodec_open2(dec, codec, NULL);
                if (ret < 0 && ctx->hw_vaapi_active) {
                    avcodec_free_context(&dec);
                    av_buffer_unref(&ctx->hw_device);
                    ctx->hw_vaapi_active = 0;

                    dec = avcodec_alloc_context3(codec);
                    if (!dec) return AVERROR(ENOMEM);
                    ret = avcodec_parameters_to_context(dec, st->codecpar);
                    if (ret < 0) {
                        avcodec_free_context(&dec);
                        return ret;
                    }
                    dec->thread_count = video_threads > 0 ? video_threads : 2;
                    dec->pkt_timebase = st->time_base;
                    ret = avcodec_open2(dec, codec, NULL);
                }
                if (ret < 0) {
                    avcodec_free_context(&dec);
                    return ret;
                }
                ctx->video_stream = idx;
                ctx->video_dec = dec;
            }
        }
    }

    if (want_audio) {
        int idx = av_find_best_stream(ctx->fmt, AVMEDIA_TYPE_AUDIO, -1, -1, NULL, 0);
        if (idx >= 0) {
            AVStream *st = ctx->fmt->streams[idx];
            const AVCodec *codec = avcodec_find_decoder(st->codecpar->codec_id);
            if (!codec) return AVERROR_DECODER_NOT_FOUND;
            AVCodecContext *dec = avcodec_alloc_context3(codec);
            if (!dec) return AVERROR(ENOMEM);
            int ret = avcodec_parameters_to_context(dec, st->codecpar);
            if (ret < 0) {
                avcodec_free_context(&dec);
                return ret;
            }
            dec->thread_count = 1;
            dec->pkt_timebase = st->time_base;
            ret = avcodec_open2(dec, codec, NULL);
            if (ret < 0) {
                avcodec_free_context(&dec);
                return ret;
            }
            ctx->audio_stream = idx;
            ctx->audio_dec = dec;
        }
    }

    return 0;
}

static void fill_stream_info(const RigiliAv *ctx, RigiliStreamInfo *info) {
    memset(info, 0, sizeof(*info));
    if (ctx->fmt && ctx->fmt->duration != AV_NOPTS_VALUE && ctx->fmt->duration > 0) {
        info->duration = (double)ctx->fmt->duration / (double)AV_TIME_BASE;
    }
    if (ctx->video_stream >= 0 && ctx->video_dec) {
        info->has_video = 1;
        info->width = ctx->video_dec->width;
        info->height = ctx->video_dec->height;
        info->hw_vaapi = ctx->hw_vaapi_active;
        copy_codec_name(info->video_codec, ctx->video_dec->codec);
        AVStream *st = ctx->fmt->streams[ctx->video_stream];
        const AVPacketSideData *dovi = av_packet_side_data_get(
            st->codecpar->coded_side_data, st->codecpar->nb_coded_side_data, AV_PKT_DATA_DOVI_CONF
        );
        if (dovi && dovi->size >= sizeof(AVDOVIDecoderConfigurationRecord)) {
            const AVDOVIDecoderConfigurationRecord *config = (const void *)dovi->data;
            info->dovi_profile = config->dv_profile;
        }
        if (info->duration <= 0.0) {
            if (st->duration != AV_NOPTS_VALUE && st->duration > 0) {
                info->duration = (double)st->duration * av_q2d(st->time_base);
            }
        }
    }
    if (ctx->audio_stream >= 0 && ctx->audio_dec) {
        info->has_audio = 1;
        copy_codec_name(info->audio_codec, ctx->audio_dec->codec);
        info->audio_source_rate = ctx->audio_dec->sample_rate;
        info->audio_channels = ctx->audio_dec->ch_layout.nb_channels;
        info->audio_bit_depth = ctx->audio_dec->bits_per_raw_sample;
        if (info->audio_bit_depth <= 0) {
            info->audio_bit_depth = av_get_exact_bits_per_sample(ctx->audio_dec->codec_id);
        }
        if (info->duration <= 0.0) {
            AVStream *st = ctx->fmt->streams[ctx->audio_stream];
            if (st->duration != AV_NOPTS_VALUE && st->duration > 0) {
                info->duration = (double)st->duration * av_q2d(st->time_base);
            }
        }
    }
}

static void pktq_clear(RigiliPktQueue *q) {
    RigiliPktNode *cur = q->head;
    while (cur) {
        RigiliPktNode *next = cur->next;
        av_packet_free(&cur->pkt);
        free(cur);
        cur = next;
    }
    q->head = NULL;
    q->tail = NULL;
    q->count = 0;
    q->bytes = 0;
}

static int pktq_push_move(RigiliPktQueue *q, AVPacket *src) {
    if (q->count >= 512) {
        av_packet_unref(src);
        return 0;
    }
    AVPacket *pkt = av_packet_alloc();
    if (!pkt) {
        av_packet_unref(src);
        return 0;
    }
    av_packet_move_ref(pkt, src);
    RigiliPktNode *node = (RigiliPktNode *)malloc(sizeof(RigiliPktNode));
    if (!node) {
        av_packet_free(&pkt);
        return 0;
    }
    node->pkt = pkt;
    node->next = NULL;
    if (q->tail) {
        q->tail->next = node;
    } else {
        q->head = node;
    }
    q->tail = node;
    q->count++;
    q->bytes += pkt->size;
    return 1;
}

static int pktq_feed(RigiliPktQueue *q, AVCodecContext *dec) {
    if (!q->head || !dec) return 0;
    int ret = avcodec_send_packet(dec, q->head->pkt);
    if (ret == AVERROR(EAGAIN)) return 0;
    RigiliPktNode *node = q->head;
    q->head = node->next;
    if (!q->head) q->tail = NULL;
    q->count--;
    q->bytes -= node->pkt->size;
    av_packet_free(&node->pkt);
    free(node);
    return ret == 0 ? 1 : -2;
}

static void cache_muxed_video(RigiliAv *ctx) {
    // A seek here would also rewind the playing audio track.
    if (ctx->pkt->flags & AV_PKT_FLAG_KEY) {
        pktq_clear(&ctx->vq);
        avcodec_flush_buffers(ctx->video_dec);
    }
    if (ctx->vq.bytes + ctx->pkt->size > 2 * 1024 * 1024) {
        av_packet_unref(ctx->pkt);
    } else if (pktq_push_move(&ctx->vq, ctx->pkt)) {
        return;
    }
    pktq_clear(&ctx->vq);
    avcodec_flush_buffers(ctx->video_dec);
    ctx->wait_video_key = 1;
}

static void free_video_decoder(RigiliAv *ctx) {
    pktq_clear(&ctx->vq);
    sws_free_context(&ctx->sws);
    av_frame_free(&ctx->rgba);
    avcodec_free_context(&ctx->video_dec);
    av_buffer_unref(&ctx->hw_device);
}

int rigili_av_suspend_video(RigiliAv *ctx) {
    if (!ctx->video_dec || ctx->audio_dec || !ctx->fmt->pb ||
        !(ctx->fmt->pb->seekable & AVIO_SEEKABLE_NORMAL)) return 0;
    av_frame_free(&ctx->vframe);
    av_frame_unref(ctx->sw_frame);
    free_video_decoder(ctx);
    return 1;
}

int rigili_av_resume_video(RigiliAv *ctx) {
    if (ctx->video_dec || ctx->video_stream < 0) return ctx->hw_vaapi_active;
    int hw = ctx->hw_vaapi_active;
    ctx->hw_vaapi_active = 0;
    int ret = open_decoders(ctx, 1, 0, hw, ctx->video_threads, ctx->audio_sample_rate);
    return ret < 0 || !ctx->video_dec ? -1 : ctx->hw_vaapi_active;
}

void rigili_av_close(RigiliAv *ctx) {
    if (!ctx) return;
    pktq_clear(&ctx->aq);
    if (ctx->swr) swr_free(&ctx->swr);
    if (ctx->vframe) av_frame_free(&ctx->vframe);
    if (ctx->aframe) av_frame_free(&ctx->aframe);
    if (ctx->sw_frame) av_frame_free(&ctx->sw_frame);
    if (ctx->pkt) av_packet_free(&ctx->pkt);
    free_video_decoder(ctx);
    if (ctx->audio_dec) avcodec_free_context(&ctx->audio_dec);
    if (ctx->fmt) avformat_close_input(&ctx->fmt);
    if (ctx->avio) {
        av_freep(&ctx->avio->buffer);
        avio_context_free(&ctx->avio);
    }
    free(ctx);
}

static RigiliAv *alloc_av(void) {
    static int log_configured = 0;
    if (!log_configured) {
        log_configured = 1;
        const char *lvl = getenv("RIGILI_AV_LOG");
        if (!lvl || strcmp(lvl, "debug") != 0) {
            av_log_set_level(AV_LOG_ERROR);
        }
    }
    RigiliAv *ctx = (RigiliAv *)calloc(1, sizeof(RigiliAv));
    if (!ctx) return NULL;
    ctx->video_stream = -1;
    ctx->audio_stream = -1;
    ctx->pkt = av_packet_alloc();
    ctx->aframe = av_frame_alloc();
    ctx->sw_frame = av_frame_alloc();
    if (!ctx->pkt || !ctx->aframe || !ctx->sw_frame) {
        rigili_av_close(ctx);
        return NULL;
    }
    return ctx;
}

RigiliAv *rigili_av_open_custom(
    void *opaque,
    RigiliAvioReadFn read_fn,
    RigiliAvioReadFn read_sample_fn,
    RigiliAvioSeekFn seek_fn,
    RigiliInterruptFn interrupt_fn,
    void *interrupt_opaque,
    int want_video,
    int want_audio,
    int want_hwdec,
    int video_threads,
    int audio_out_rate,
    RigiliStreamInfo *out_info,
    char *err_buf,
    size_t err_len
) {
    RigiliAv *ctx = alloc_av();
    if (!ctx) {
        if (err_buf && err_len) snprintf(err_buf, err_len, "out of memory");
        return NULL;
    }

    const int buf_size = 64 * 1024;
    uint8_t *avio_buf = (uint8_t *)av_malloc((size_t)buf_size);
    if (!avio_buf) {
        rigili_av_close(ctx);
        if (err_buf && err_len) snprintf(err_buf, err_len, "avio buffer alloc failed");
        return NULL;
    }

    ctx->avio = avio_alloc_context(avio_buf, buf_size, 0, opaque, read_fn, NULL, seek_fn);
    if (!ctx->avio) {
        av_free(avio_buf);
        rigili_av_close(ctx);
        if (err_buf && err_len) snprintf(err_buf, err_len, "avio_alloc_context failed");
        return NULL;
    }
    ctx->avio->seekable = seek_fn ? AVIO_SEEKABLE_NORMAL : 0;

    ctx->fmt = avformat_alloc_context();
    if (!ctx->fmt) {
        rigili_av_close(ctx);
        if (err_buf && err_len) snprintf(err_buf, err_len, "avformat_alloc_context failed");
        return NULL;
    }
    ctx->fmt->interrupt_callback = (AVIOInterruptCB){interrupt_fn, interrupt_opaque};
    ctx->fmt->pb = ctx->avio;
    ctx->fmt->flags |= AVFMT_FLAG_CUSTOM_IO;

    int ret = avformat_open_input(&ctx->fmt, NULL, NULL, NULL);
    if (ret < 0) {
        if (err_buf && err_len) av_strerror(ret, err_buf, err_len);
        rigili_av_close(ctx);
        return NULL;
    }

    /* MOV reads one indexed sample at a time. Buffered AVIO can expose a
       partial sample to the codec parser when the next read is interrupted. */
    if (read_sample_fn && ctx->fmt->iformat == av_find_input_format("mov")) {
        ctx->avio->direct = 1;
        ctx->avio->read_packet = read_sample_fn;
    }
    ret = avformat_find_stream_info(ctx->fmt, NULL);
    if (ret < 0) {
        if (err_buf && err_len) av_strerror(ret, err_buf, err_len);
        rigili_av_close(ctx);
        return NULL;
    }

    ret = open_decoders(ctx, want_video, want_audio, want_hwdec, video_threads, audio_out_rate);
    if (ret < 0) {
        if (err_buf && err_len) av_strerror(ret, err_buf, err_len);
        rigili_av_close(ctx);
        return NULL;
    }

    if (out_info) fill_stream_info(ctx, out_info);
    return ctx;
}

RigiliAv *rigili_av_open_url(
    const char *url,
    const char *user_agent,
    const char *referer,
    RigiliInterruptFn interrupt_fn,
    void *interrupt_opaque,
    int want_video,
    int want_audio,
    int want_hwdec,
    int video_threads,
    int audio_out_rate,
    RigiliStreamInfo *out_info,
    char *err_buf,
    size_t err_len
) {
    RigiliAv *ctx = alloc_av();
    if (!ctx) {
        if (err_buf && err_len) snprintf(err_buf, err_len, "out of memory");
        return NULL;
    }

    ctx->fmt = avformat_alloc_context();
    if (!ctx->fmt) {
        rigili_av_close(ctx);
        if (err_buf && err_len) snprintf(err_buf, err_len, "avformat_alloc_context failed");
        return NULL;
    }
    ctx->fmt->interrupt_callback = (AVIOInterruptCB){interrupt_fn, interrupt_opaque};

    AVDictionary *opts = NULL;
    if (strncmp(url, "http://", 7) == 0 || strncmp(url, "https://", 8) == 0) {
        if (user_agent && user_agent[0]) {
            av_dict_set(&opts, "user_agent", user_agent, 0);
        }
        if (referer && referer[0]) {
            char headers[512];
            snprintf(headers, sizeof(headers), "Referer: %s\r\n", referer);
            av_dict_set(&opts, "headers", headers, 0);
        }
        av_dict_set(&opts, "rw_timeout", "10000000", 0);
        av_dict_set(&opts, "reconnect", "1", 0);
        av_dict_set(&opts, "reconnect_streamed", "1", 0);
        av_dict_set(&opts, "reconnect_delay_max", "3", 0);
    }

    int ret = avformat_open_input(&ctx->fmt, url, NULL, &opts);
    av_dict_free(&opts);
    if (ret < 0) {
        if (err_buf && err_len) av_strerror(ret, err_buf, err_len);
        rigili_av_close(ctx);
        return NULL;
    }

    ret = avformat_find_stream_info(ctx->fmt, NULL);
    if (ret < 0) {
        if (err_buf && err_len) av_strerror(ret, err_buf, err_len);
        rigili_av_close(ctx);
        return NULL;
    }

    ret = open_decoders(ctx, want_video, want_audio, want_hwdec, video_threads, audio_out_rate);
    if (ret < 0) {
        if (err_buf && err_len) av_strerror(ret, err_buf, err_len);
        rigili_av_close(ctx);
        return NULL;
    }

    if (out_info) fill_stream_info(ctx, out_info);
    return ctx;
}

/* Returns: 1 = video packet sent, 2 = audio packet sent, 0 = skipped/other, -1 = EOF, -2 = error */
int rigili_av_step_demux(RigiliAv *ctx, int decode_video, int decode_audio) {
    if (decode_video && ctx->video_dec && ctx->vq.head) {
        int fed = pktq_feed(&ctx->vq, ctx->video_dec);
        if (fed != 0) return fed > 0 ? 1 : -2;
    }
    if (decode_audio && ctx->audio_dec && ctx->aq.head) {
        int fed = pktq_feed(&ctx->aq, ctx->audio_dec);
        if (fed != 0) return fed > 0 ? 2 : -2;
    }

    av_packet_unref(ctx->pkt);
    int ret = av_read_frame(ctx->fmt, ctx->pkt);
    /* Some demuxers turn a failed read into a short packet or EOF. */
    if (ctx->avio && ((ctx->avio->error < 0 && ctx->avio->error != AVERROR_EOF) ||
                      (ret >= 0 && (ctx->pkt->flags & AV_PKT_FLAG_CORRUPT)))) {
        av_packet_unref(ctx->pkt);
        return -2;
    }
    if (ret == AVERROR_EOF) {
        if (ctx->video_dec && decode_video && !ctx->vq.head) {
            avcodec_send_packet(ctx->video_dec, NULL);
        }
        if (ctx->audio_dec && decode_audio && !ctx->aq.head) {
            avcodec_send_packet(ctx->audio_dec, NULL);
        }
        return -1;
    }
    if (ret < 0) {
        return -2;
    }

    int stream_idx = ctx->pkt->stream_index;
    if (stream_idx == ctx->video_stream && ctx->video_dec) {
        if (ctx->wait_video_key && !(ctx->pkt->flags & AV_PKT_FLAG_KEY)) {
            av_packet_unref(ctx->pkt);
            return 0;
        }
        ctx->wait_video_key = 0;
        if (!decode_video) {
            if (decode_audio && ctx->audio_dec) cache_muxed_video(ctx);
            else av_packet_unref(ctx->pkt);
            return 0;
        }
        if (ctx->vq.head) {
            pktq_push_move(&ctx->vq, ctx->pkt);
            return 0;
        }
        ret = avcodec_send_packet(ctx->video_dec, ctx->pkt);
        if (ret == AVERROR(EAGAIN)) {
            pktq_push_move(&ctx->vq, ctx->pkt);
            return 0;
        }
        av_packet_unref(ctx->pkt);
        return ret == 0 ? 1 : -2;
    }
    if (stream_idx == ctx->audio_stream && ctx->audio_dec && decode_audio) {
        if (ctx->aq.head) {
            pktq_push_move(&ctx->aq, ctx->pkt);
            return 0;
        }
        ret = avcodec_send_packet(ctx->audio_dec, ctx->pkt);
        if (ret == AVERROR(EAGAIN)) {
            pktq_push_move(&ctx->aq, ctx->pkt);
            return 0;
        }
        av_packet_unref(ctx->pkt);
        return ret == 0 ? 2 : -2;
    }
    av_packet_unref(ctx->pkt);
    return 0;
}

static int map_color_space(enum AVColorSpace cs, int height) {
    switch (cs) {
        case AVCOL_SPC_BT2020_NCL:
        case AVCOL_SPC_BT2020_CL:
            return RIGILI_CS_BT2020;
        case AVCOL_SPC_SMPTE170M:
        case AVCOL_SPC_BT470BG:
            return RIGILI_CS_BT601;
        case AVCOL_SPC_BT709:
            return RIGILI_CS_BT709;
        default:
            return height >= 720 ? RIGILI_CS_BT709 : RIGILI_CS_BT601;
    }
}

static int map_color_trc(enum AVColorTransferCharacteristic trc) {
    switch (trc) {
        case AVCOL_TRC_SMPTE2084:
            return RIGILI_TRC_PQ;
        case AVCOL_TRC_ARIB_STD_B67:
            return RIGILI_TRC_HLG;
        default:
            return RIGILI_TRC_SDR;
    }
}

static const void *hdr_side_data(
    AVFrame *f,
    const AVStream *st,
    enum AVFrameSideDataType frame_type,
    enum AVPacketSideDataType packet_type,
    size_t size
) {
    const AVFrameSideData *sd = av_frame_get_side_data(f, frame_type);
    if (sd && sd->size >= size) return sd->data;
    if (!st || !st->codecpar) return NULL;
    const AVPacketSideData *stream = av_packet_side_data_get(
        st->codecpar->coded_side_data, st->codecpar->nb_coded_side_data, packet_type
    );
    if (!stream || stream->size < size) return NULL;
    // sws_scale_frame reads the frame, not the stream's coded side data.
    if (sd) av_frame_remove_side_data(f, frame_type);
    AVFrameSideData *copy = av_frame_new_side_data(f, frame_type, size);
    if (copy) memcpy(copy->data, stream->data, size);
    return stream->data;
}

static void extract_hdr_metadata(
    AVFrame *f,
    const AVStream *st,
    RigiliVideoFrame *out
) {
    out->max_cll = 0;
    out->max_fall = 0;
    out->mastering_max_nits = 0;
    out->mastering_min_ten_thousandths = 0;

    const AVContentLightMetadata *cll = hdr_side_data(
        f, st, AV_FRAME_DATA_CONTENT_LIGHT_LEVEL, AV_PKT_DATA_CONTENT_LIGHT_LEVEL,
        sizeof(AVContentLightMetadata)
    );
    if (cll) {
        out->max_cll = cll->MaxCLL;
        out->max_fall = cll->MaxFALL;
    }

    const AVMasteringDisplayMetadata *mdm = hdr_side_data(
        f, st, AV_FRAME_DATA_MASTERING_DISPLAY_METADATA, AV_PKT_DATA_MASTERING_DISPLAY_METADATA,
        sizeof(AVMasteringDisplayMetadata)
    );
    if (mdm && mdm->has_luminance) {
        if (mdm->max_luminance.den > 0) {
            double max_nits = av_q2d(mdm->max_luminance);
            if (max_nits > 0.0 && max_nits <= 100000.0) {
                out->mastering_max_nits = (uint32_t)(max_nits + 0.5);
            }
        }
        if (mdm->min_luminance.den > 0) {
            double min_nits = av_q2d(mdm->min_luminance);
            if (min_nits >= 0.0 && min_nits <= 100.0) {
                out->mastering_min_ten_thousandths = (uint32_t)(min_nits * 10000.0 + 0.5);
            }
        }
    }
}

/* Returns: 1 = got frame, 0 = need more packets (EAGAIN), -1 = EOF, -2 = error */
int rigili_av_receive_video(RigiliAv *ctx, RigiliVideoFrame *out, AVFrame **owner) {
    if (!ctx || !ctx->video_dec) return -1;
    if (!ctx->vframe) ctx->vframe = av_frame_alloc();
    if (!ctx->vframe) return -2;
    int ret = avcodec_receive_frame(ctx->video_dec, ctx->vframe);
    if (ret == AVERROR(EAGAIN)) return 0;
    if (ret == AVERROR_EOF) return -1;
    if (ret < 0) return -2;

    AVFrame *f = ctx->vframe;
    AVStream *st = ctx->fmt->streams[ctx->video_stream];
    int64_t ts = f->best_effort_timestamp;
    if (ts == AV_NOPTS_VALUE) ts = f->pts;
    out->pts = ts != AV_NOPTS_VALUE ? (double)ts * av_q2d(st->time_base) : -1.0;
    out->duration = f->duration > 0 ? (double)f->duration * av_q2d(st->time_base) : 0.0;
    out->width = f->width;
    out->height = f->height;

    enum AVColorSpace cs = f->colorspace;
    if (cs == AVCOL_SPC_UNSPECIFIED && st && st->codecpar) {
        cs = st->codecpar->color_space;
    }
    enum AVColorTransferCharacteristic trc = f->color_trc;
    if (trc == AVCOL_TRC_UNSPECIFIED && st && st->codecpar) {
        trc = st->codecpar->color_trc;
    }
    enum AVColorRange range = f->color_range;
    if (range == AVCOL_RANGE_UNSPECIFIED && st && st->codecpar) {
        range = st->codecpar->color_range;
    }
    out->color_trc = map_color_trc(trc);
    if (cs == AVCOL_SPC_UNSPECIFIED) {
        const AVPixFmtDescriptor *format = av_pix_fmt_desc_get(f->format);
        if (format && (format->flags & AV_PIX_FMT_FLAG_RGB)) {
            cs = AVCOL_SPC_RGB;
        } else if (out->color_trc != RIGILI_TRC_SDR) {
            cs = AVCOL_SPC_BT2020_NCL;
        } else {
            cs = f->height >= 720 ? AVCOL_SPC_BT709 : AVCOL_SPC_SMPTE170M;
        }
    }
    if (range == AVCOL_RANGE_UNSPECIFIED && f->format == AV_PIX_FMT_YUVJ420P) {
        range = AVCOL_RANGE_JPEG;
    }
    f->colorspace = cs;
    f->color_trc = trc;
    f->color_range = range;
    if (f->color_primaries == AVCOL_PRI_UNSPECIFIED) {
        f->color_primaries = st->codecpar->color_primaries;
        if (f->color_primaries == AVCOL_PRI_UNSPECIFIED && out->color_trc != RIGILI_TRC_SDR) {
            f->color_primaries = AVCOL_PRI_BT2020;
        }
    }
    out->color_space = map_color_space(cs, f->height);
    out->full_range = range == AVCOL_RANGE_JPEG ? 1 : 0;
    extract_hdr_metadata(f, st, out);
    for (int i = 0; i < 3; i++) {
        out->planes[i] = f->data[i];
        out->linesize[i] = f->linesize[i];
    }

    switch (f->format) {
        case AV_PIX_FMT_VAAPI:
            out->pix_fmt = RIGILI_PIX_VAAPI;
            break;
        case AV_PIX_FMT_YUV420P:
        case AV_PIX_FMT_YUVJ420P:
            out->pix_fmt = RIGILI_PIX_YUV420P;
            break;
        case AV_PIX_FMT_NV12:
            out->pix_fmt = RIGILI_PIX_NV12;
            break;
        case AV_PIX_FMT_P010LE:
            out->pix_fmt = RIGILI_PIX_P010;
            break;
        case AV_PIX_FMT_YUV420P10LE:
            out->pix_fmt = RIGILI_PIX_YUV420P10;
            break;
        default:
            out->pix_fmt = RIGILI_PIX_OTHER;
            break;
    }
    *owner = f;
    ctx->vframe = NULL;
    return 1;
}

int rigili_av_export_vaapi_dmabuf(RigiliAv *ctx, const AVFrame *frame, RigiliVaapiDmabuf *out) {
    if (!ctx || !frame || frame->format != AV_PIX_FMT_VAAPI || !ctx->hw_device) {
        return -1;
    }
    AVHWDeviceContext *hw_ctx = (AVHWDeviceContext *)ctx->hw_device->data;
    AVVAAPIDeviceContext *va_ctx = (AVVAAPIDeviceContext *)hw_ctx->hwctx;
    VASurfaceID surface_id = (VASurfaceID)(uintptr_t)frame->data[3];

    vaSyncSurface(va_ctx->display, surface_id);

    VADRMPRIMESurfaceDescriptor desc;
    memset(&desc, 0, sizeof(desc));
    VAStatus st = vaExportSurfaceHandle(
        va_ctx->display,
        surface_id,
        VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,
        VA_EXPORT_SURFACE_READ_ONLY | VA_EXPORT_SURFACE_SEPARATE_LAYERS,
        &desc
    );
    if (st != VA_STATUS_SUCCESS) {
        return -1;
    }
    if (desc.num_objects == 0 || desc.num_objects > 4 || desc.num_layers == 0 || desc.num_layers > 4) {
        for (uint32_t i = 0; i < desc.num_objects && i < 4; i++) {
            if (desc.objects[i].fd >= 0) close(desc.objects[i].fd);
        }
        return -1;
    }

    memset(out, 0, sizeof(*out));
    out->fourcc = desc.fourcc;
    out->width = desc.width;
    out->height = desc.height;
    out->num_objects = desc.num_objects;
    for (uint32_t i = 0; i < desc.num_objects; i++) {
        out->object_fds[i] = desc.objects[i].fd;
        out->object_sizes[i] = desc.objects[i].size;
        out->object_modifiers[i] = desc.objects[i].drm_format_modifier;
    }
    out->num_layers = desc.num_layers;
    for (uint32_t i = 0; i < desc.num_layers; i++) {
        out->layer_drm_format[i] = desc.layers[i].drm_format;
        out->layer_object_index[i] = desc.layers[i].object_index[0];
        out->layer_offset[i] = desc.layers[i].offset[0];
        out->layer_pitch[i] = desc.layers[i].pitch[0];
    }
    return 0;
}

int rigili_av_video_to_rgba(
    RigiliAv *ctx,
    const AVFrame *src,
    uint8_t *dst,
    int dst_w,
    int dst_h,
    int dst_stride
) {
    if (!ctx || !src || !dst || dst_w <= 0 || dst_h <= 0) return -1;
    if (src->format == AV_PIX_FMT_VAAPI) {
        av_frame_unref(ctx->sw_frame);
        if (av_hwframe_transfer_data(ctx->sw_frame, src, 0) < 0 ||
            av_frame_copy_props(ctx->sw_frame, src) < 0) {
            return -1;
        }
        src = ctx->sw_frame;
    }
    if (!src->data[0]) return -1;
    if (!ctx->sws) {
        ctx->sws = sws_alloc_context();
        if (!ctx->sws) return -1;
        ctx->sws->flags = SWS_BILINEAR;
        ctx->sws->threads = 2;
        ctx->sws->intent = SWS_INTENT_PERCEPTUAL;
    }
    if (!ctx->rgba) ctx->rgba = av_frame_alloc();
    AVFrame *out = ctx->rgba;
    if (!out) return -1;
    int hdr = map_color_trc(src->color_trc) != RIGILI_TRC_SDR;
    out->format = AV_PIX_FMT_RGBA;
    out->width = dst_w;
    out->height = dst_h;
    out->colorspace = AVCOL_SPC_RGB;
    out->color_range = AVCOL_RANGE_JPEG;
    out->color_primaries = hdr ? AVCOL_PRI_BT709 : src->color_primaries;
    out->color_trc = hdr ? AVCOL_TRC_IEC61966_2_1 : src->color_trc;
    out->data[0] = dst;
    out->linesize[0] = dst_stride;
    int ret = sws_scale_frame(ctx->sws, out, src);
    int written = ret >= 0 && out->data[0] == dst;
    av_frame_unref(out);
    return written ? 0 : -1;
}

int rigili_av_set_audio_rate(RigiliAv *ctx, int rate) {
    if (!ctx || !ctx->audio_dec || ctx->swr || rate <= 0) return -1;
    ctx->audio_sample_rate = rate;
    return 0;
}

static int convert_audio(
    RigiliAv *ctx,
    float *out_samples,
    int max_frames,
    double *out_pts,
    const uint8_t *const *input,
    int samples
) {
    uint8_t *out[] = { (uint8_t *)out_samples };
    int frames = swr_convert(ctx->swr, out, max_frames, input, samples);
    if (frames < 0) return -3;
    ctx->swr_pending = input && frames == max_frames;
    if (out_pts) *out_pts = ctx->audio_next_pts;
    if (ctx->audio_next_pts != -1.0) {
        ctx->audio_next_pts += (double)frames / ctx->audio_sample_rate;
    }
    return frames;
}

/* Returns: >= 0 stereo frames written into out_samples, -1 = EAGAIN, -2 = EOF, -3 = error */
int rigili_av_receive_audio_f32(
    RigiliAv *ctx,
    float *out_samples,
    int max_frames,
    double *out_pts
) {
    if (!ctx || !ctx->audio_dec) return -2;
    if (!out_samples || max_frames <= 0) return -3;
    if (ctx->swr_pending) {
        /* Zero input samples drain available output. NULL would flush the filter early. */
        int frames = convert_audio(ctx, out_samples, max_frames, out_pts,
                                   (const uint8_t *const *)ctx->aframe->extended_data, 0);
        if (frames != 0) return frames;
    }
    av_frame_unref(ctx->aframe);
    int ret = avcodec_receive_frame(ctx->audio_dec, ctx->aframe);
    if (ret == AVERROR(EAGAIN)) return -1;
    if (ret == AVERROR_EOF) {
        if (!ctx->swr) return -2;
        int frames = convert_audio(ctx, out_samples, max_frames, out_pts, NULL, 0);
        return frames == 0 ? -2 : frames;
    }
    if (ret < 0) return -3;

    AVFrame *f = ctx->aframe;
    int rate = f->sample_rate > 0 ? f->sample_rate : ctx->audio_sample_rate;
    if (!ctx->swr) {
        ctx->audio_next_pts = -1.0;
        AVChannelLayout out_ch = AV_CHANNEL_LAYOUT_STEREO;
        AVChannelLayout fallback = {0};
        const AVChannelLayout *in_ch = &f->ch_layout;
        if (in_ch->nb_channels <= 0) in_ch = &ctx->audio_dec->ch_layout;
        if (in_ch->nb_channels <= 0) return -3;
        if (in_ch->order == AV_CHANNEL_ORDER_UNSPEC) {
            av_channel_layout_default(&fallback, in_ch->nb_channels);
            in_ch = &fallback;
        }
        ret = swr_alloc_set_opts2(
            &ctx->swr,
            &out_ch,
            AV_SAMPLE_FMT_FLT,
            ctx->audio_sample_rate,
            in_ch,
            (enum AVSampleFormat)f->format,
            rate,
            0,
            NULL
        );
        if (ret >= 0 && in_ch->nb_channels > 2) {
            /* Float output otherwise allows correlated surround channels to sum beyond full scale. */
            ret = av_opt_set_double(ctx->swr, "rematrix_maxval", 1.0, 0);
        }
        av_channel_layout_uninit(&fallback);
        if (ret < 0 || !ctx->swr || swr_init(ctx->swr) < 0) {
            swr_free(&ctx->swr);
            return -3;
        }
    }

    int64_t ts = f->best_effort_timestamp;
    if (ts == AV_NOPTS_VALUE) ts = f->pts;
    if (ts != AV_NOPTS_VALUE) {
        AVStream *st = ctx->fmt->streams[ctx->audio_stream];
        int64_t base = (int64_t)rate * ctx->audio_sample_rate;
        double delay = (double)swr_get_delay(ctx->swr, base) / base;
        ctx->audio_next_pts = (double)ts * av_q2d(st->time_base) - delay;
    }
    return convert_audio(ctx, out_samples, max_frames, out_pts,
                         (const uint8_t *const *)f->extended_data, f->nb_samples);
}

int rigili_av_seek(RigiliAv *ctx, double seconds) {
    if (!ctx || !ctx->fmt) return -1;
    if (seconds < 0.0) seconds = 0.0;
    int64_t target = (int64_t)(seconds * (double)AV_TIME_BASE);
    int ret = avformat_seek_file(ctx->fmt, -1, INT64_MIN, target, target, AVSEEK_FLAG_BACKWARD);
    if (ret < 0) {
        ret = av_seek_frame(ctx->fmt, -1, target, AVSEEK_FLAG_BACKWARD);
    }
    pktq_clear(&ctx->vq);
    pktq_clear(&ctx->aq);
    ctx->wait_video_key = 0;
    if (ctx->video_dec) avcodec_flush_buffers(ctx->video_dec);
    if (ctx->audio_dec) avcodec_flush_buffers(ctx->audio_dec);
    swr_free(&ctx->swr);
    ctx->swr_pending = 0;
    return ret;
}
