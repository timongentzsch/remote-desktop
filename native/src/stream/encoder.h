/* What the Rust side (stream/encode.rs, which mirrors these structs) sees of an encoder, whichever one it is. */
#ifndef ENCODER_H
#define ENCODER_H

#include <stdint.h>

struct encoder;

/* What the next frame is to be (encode_request.kind): whatever comes next; one that needs no frame before it;
   or one that a client can decode which has frame `confirmed` but perhaps none after it, as the encoder can
   make it, a keyframe otherwise. */
#define ENCODE_NEXT 0
#define ENCODE_KEYFRAME 1
#define ENCODE_RECOVER 2

/* The frame to encode: its id, which counts up from frame to frame, what it is to be, and the id of the latest
   frame the client is known to have, or -1. */
struct encode_request {
    int64_t id;
    int kind;
    int64_t confirmed;
    /* Tightly packed I420 planes borrowed for this call, or NULL for a picture already on the GPU. */
    uint8_t *planes[3];
};

/* A buffer on the GPU the screen can be copied into, shared between devices as Linux does (a DMA-BUF), whose file
   the caller then owns. */
struct gpu_buffer {
    int fd;
    uint32_t format, offset, pitch;
    uint64_t modifier;
};

/* Cross-platform handle to a GPU-resident captured frame (CVPixelBufferRef on macOS, ID3D11Texture2D* on Windows). */
struct gpu_picture {
    void *handle;
    int width, height, stacked;
};

struct encoder_ops {
    const char *name;
    /* The parameter sets, raw (without start code or length), in the order the codec's decoder configuration
       lists them: H.264's SPS and PPS, HEVC's VPS, SPS and PPS. Returns how many, or -1. */
    int (*headers)(struct encoder *encoder, uint8_t **sets, int *sizes);
    /* Returns the size of the access unit at *data (length-prefixed NAL units, valid until the next call), or 0
       or less if there is none. The caller clears *flags. */
    int (*encode)(struct encoder *encoder, const struct encode_request *request, uint8_t **data, int *keyframe, int *flags);
    /* The bitrate at the frame rate the encoder was opened with, the most one frame may take, and the quality
       target. */
    int (*set_rate)(struct encoder *encoder, int kbps, int buffer_kbits, int quality);
    void (*close)(struct encoder *encoder);
    /* Where the encoder takes its pictures on the GPU, NULL where it does not: makes, or makes anew for another
       size, the one buffer for a screen of `width` x `height`, 0 on success; and takes the picture in it as the
       next to encode, at the encoder's size, 0 on success. */
    int (*gpu_buffer)(struct encoder *encoder, int width, int height, struct gpu_buffer *buffer);
    int (*take_gpu_picture)(struct encoder *encoder);
    /* Zero-copy import of a capture-owned GPU frame (CVPixelBufferRef / ID3D11Texture2D*). */
    int (*import_gpu_picture)(struct encoder *encoder, const struct gpu_picture *pic);
};

/* Each implementation's own struct starts with this. */
struct encoder {
    const struct encoder_ops *ops;
    int fps; /* as it was opened; it goes on being told a rate for this many frames a second */
    int codec; /* CODEC_H264, CODEC_HEVC or CODEC_AV1, as nal.h names them */
    int chroma444; /* 1 when the encoder natively encodes 4:4:4 (no stacking) */
    int bit10; /* 1 when the encoder outputs 10-bit samples (e.g. Main10 / RExt 10-bit) */
};

/* A frame counts as coarse when the cap made it this much worse than the quality target, in quantiser steps. */
#define COARSE_MARGIN 1

/* What an encoder says of a frame, in the flags encode sets: the bitrate cap, not the quality target, decided
   how good it is (FRAME_COARSE); the cap's budget held it back so far that its size says nothing of how
   good the picture is by now (FRAME_HELD_BACK), which only an encoder that keeps the budget itself can say;
   and its quantiser is above POOR_QP (FRAME_POOR), where text gets hard to read and fewer pixels, each given
   more of the bits, show more. And for ENCODE_RECOVER, that the frame refers to none after the one confirmed
   (FRAME_RECOVERED), where it is not a keyframe. */
#define FRAME_COARSE 1
#define FRAME_HELD_BACK 2
#define FRAME_POOR 4
#define FRAME_RECOVERED 8
#define POOR_QP 33

/* How much one frame may take at most, in kbit: what the bitrate cap allows in this many milliseconds. */
#define BUFFER_KBITS(kbps, milliseconds) ((int)((int64_t)(kbps) * (milliseconds) / 1000))

/* What an encoder is opened with, as stream/encode.rs makes it (`Setup`): the picture's size, the frame rate it
   is told, the bitrate cap in kbit/s, the constant-quality target on H.264's scale of quantisers (lower is
   better; a picture is given the bits this quality needs and no more, however high the cap), and for x264 its
   effort. Every encoder takes 4:2:0; full colour detail is packed into that by the stream (stream/convert.rs). */
struct encoder_setup {
    int width, height, fps, kbps, quality, effort;
    /* The client decodes HEVC, which an encoder that has it then uses. */
    int hevc;
    /* For how many milliseconds of the cap one frame may take what it allows (see BUFFER_KBITS). */
    int buffer;
    /* Request native 4:4:4 encoding (e.g. HEVC RExt) when supported by the GPU encoder. */
    int chroma444;
    /* Request 10-bit HEVC encoding when supported by the GPU encoder and client. */
    int bit10;
    /* Request AV1 encoding when supported by the GPU encoder and client. */
    int av1;
};

/* How many of the last frames an H.264 encoder keeps, to refer to instead for a client that lost the frames
   after one of them: as many as the decoder's buffer holds at level 5.1 (184320 macroblocks), at most 16. Kept
   frames are not searched, so they cost no time. */
static inline int h264_kept_frames(int width, int height)
{
    int frames = 184320 / (((width + 15) / 16) * ((height + 15) / 16));
    return frames < 16 ? frames : 16;
}

/* The most parameter sets a codec has: HEVC's VPS, SPS and PPS. */
#define MOST_PARAMETER_SETS 3

/* How the picture's colours are told to the decoder, in H.264/HEVC VUI codes: full range, BT.709 primaries
   and matrix (as convert.rs makes them), sRGB (IEC 61966-2-1) transfer characteristics, and 4:2:0 chroma sited
   at each 2x2 block's centre. */
#define BT709 1
#define SRGB_TRANSFER 13
#define CHROMA_AT_CENTRE 1

/* How much work the software encoder can put into a frame: 0 is the least, EFFORTS - 1 the most. More makes a
   frame of the same size look better and takes longer. The GPU's encoder has the one level. */
#define EFFORTS 4

struct encoder *software_open(const struct encoder_setup *setup);
/* NULL when the machine has no usable hardware encoder of the kind. */
struct encoder *nvenc_open(const struct encoder_setup *setup);
struct encoder *vaapi_open(const struct encoder_setup *setup, int codec);
struct encoder *videotoolbox_open(const struct encoder_setup *setup);

#endif
