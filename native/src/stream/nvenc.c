/* Hardware encoding on NVIDIA GPUs: H.264, or HEVC for a client that decodes it, at 4:2:0 (full colour detail is
   stacked into it before, see stream/convert.rs). The driver's libraries are loaded at run time, so the binary
   needs them neither to build nor to start; where they are missing or the GPU has no encoder, nvenc_open fails
   and the caller uses x264. */
/* The loader reports what it cannot find; here a missing library is an ordinary case and needs no message. */
#define FFNV_LOG_FUNC(logctx, msg, ...) ((void)(logctx))
#define FFNV_DEBUG_LOG_FUNC(logctx, msg, ...) ((void)(logctx))
#include <ffnvcodec/dynlink_loader.h>
#include <pthread.h>
#include <string.h>
#include <time.h>
#ifndef _WIN32
#include <unistd.h>
#endif
#include "encoder.h"
#include "nal.h"

/* Use the middle preset for text detail, keeping the low-latency tuning. */
#define PRESET NV_ENC_PRESET_P4_GUID
#define TUNING NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY

struct nvenc {
    struct encoder base;
    void *session;
    NV_ENC_INITIALIZE_PARAMS setup;
    NV_ENC_CONFIG config;
    NV_ENC_INPUT_PTR input;
    NV_ENC_OUTPUT_PTR output;
    uint32_t input_pitch;
    int width, height, chroma444, bit10;
    /* Direct GPU-to-NVENC zero-copy surface (CUDA ARGB registered resource). */
    CUdeviceptr gpu_devptr;
    size_t gpu_pitch;
    NV_ENC_REGISTERED_PTR gpu_reg;
    int gpu_pending;
    /* The id of the last keyframe, before which nothing is kept, and of the last frame, -1 before the first;
       and how many of the last frames are kept. */
    int64_t keyframe, last;
    int kept;
    /* The last access unit, converted to length-prefixed NAL units. */
    struct nal_units unit;
    uint8_t headers[1024];
};

static const struct encoder_ops nvenc_ops;
static pthread_once_t once = PTHREAD_ONCE_INIT;
static CudaFunctions *cuda;
static NV_ENCODE_API_FUNCTION_LIST api;
/* The GPU context all encoders share. It is made once and kept: making one per encoder costs a tenth of a
   second each time and leaves memory behind in the driver's library. */
static CUcontext context;
static int loaded;

/* Every call into the driver's encoder happens between enter() and leave(), which make the shared context
   current on the calling thread for that long. */
static void enter(void)
{
    cuda->cuCtxPushCurrent(context);
}

static void leave(void)
{
    CUcontext unused;
    cuda->cuCtxPopCurrent(&unused);
}

static void load(void)
{
    NvencFunctions *library = NULL; /* the loader frees whatever a non-null pointer holds */
    uint32_t newest;
    if (cuda_load_functions(&cuda, NULL) < 0 || nvenc_load_functions(&library, NULL) < 0)
        return;
    /* A driver older than the API these headers describe cannot be used. */
    if (library->NvEncodeAPIGetMaxSupportedVersion(&newest) != NV_ENC_SUCCESS || newest < (NVENCAPI_MAJOR_VERSION << 4 | NVENCAPI_MINOR_VERSION))
        return;
    api.version = NV_ENCODE_API_FUNCTION_LIST_VER;
    CUdevice device;
    /* Blocking rather than spinning while the GPU works keeps the processor free. */
    if (library->NvEncodeAPICreateInstance(&api) != NV_ENC_SUCCESS
        || cuda->cuInit(0) != CUDA_SUCCESS
        || cuda->cuDeviceGet(&device, 0) != CUDA_SUCCESS
        || cuda->cuCtxCreate(&context, CU_CTX_SCHED_BLOCKING_SYNC, device) != CUDA_SUCCESS)
        return;
    leave(); /* creating the context made it current on this thread */
    loaded = 1;
}

static void set_rate(NV_ENC_RC_PARAMS *rate, int kbps, int buffer_kbits, int quality)
{
    rate->targetQuality = (uint8_t)quality;
    rate->averageBitRate = rate->maxBitRate = (uint32_t)kbps * 1000;
    rate->vbvBufferSize = rate->vbvInitialDelay = (uint32_t)buffer_kbits * 1000;
}

/* How many of the last frames HEVC keeps for a client that lost those after one of them: as many as a decoder
   holds at level 5.1 for a picture of this size (H.265, A.4.2), less the one it decodes. */
static int hevc_kept_frames(int width, int height)
{
    const long most = 8912896; /* luma samples of the largest picture at level 5.1 */
    long samples = (long)width * height;
    return (samples <= most / 4 ? 16 : samples <= most / 2 ? 12 : samples <= most * 3 / 4 ? 8 : 6) - 1;
}

/* How the colours are meant, as encoder.h says, which H.264 and HEVC state alike. */
static void describe_colours(NV_ENC_CONFIG_H264_VUI_PARAMETERS *vui)
{
    vui->videoSignalTypePresentFlag = 1;
    vui->videoFormat = 5; /* unspecified */
    vui->videoFullRangeFlag = 1;
    vui->colourDescriptionPresentFlag = 1;
    vui->colourPrimaries = vui->colourMatrix = BT709;
    vui->transferCharacteristics = SRGB_TRANSFER;
    vui->chromaSampleLocationFlag = 1;
    vui->chromaSampleLocationTop = vui->chromaSampleLocationBot = CHROMA_AT_CENTRE;
}

/* One key frame at the start, then every frame refers to the one before it, in one slice, with the parameter
   sets in the stream's configuration record instead of the stream. */
static void configure_h264(NV_ENC_CONFIG *config, int intra_refresh)
{
    config->profileGUID = NV_ENC_H264_PROFILE_HIGH_GUID;
    NV_ENC_CONFIG_H264 *h264 = &config->encodeCodecConfig.h264Config;
    h264->idrPeriod = NVENC_INFINITE_GOPLENGTH;
    h264->disableSPSPPS = 1;
    h264->chromaFormatIDC = 1;
    h264->sliceMode = 3; /* a fixed number of slices per frame: one */
    h264->sliceModeData = 1;
    h264->maxNumRefFrames = 1;
    h264->numRefL0 = NV_ENC_NUM_REF_FRAMES_1;
    if (intra_refresh) {
        h264->enableIntraRefresh = 1;
        h264->intraRefreshPeriod = 60;
        h264->intraRefreshCnt = 15;
    }
    describe_colours(&h264->h264VUIParameters);
}

static void configure_hevc(NV_ENC_CONFIG *config, int width, int height, int chroma444, int bit10)
{
    config->profileGUID = chroma444 ? NV_ENC_HEVC_PROFILE_FREXT_GUID
                                    : (bit10 ? NV_ENC_HEVC_PROFILE_MAIN10_GUID : NV_ENC_HEVC_PROFILE_MAIN_GUID);
    NV_ENC_CONFIG_HEVC *hevc = &config->encodeCodecConfig.hevcConfig;
    hevc->level = NV_ENC_LEVEL_HEVC_51;
    hevc->tier = NV_ENC_TIER_HEVC_MAIN;
    hevc->idrPeriod = NVENC_INFINITE_GOPLENGTH;
    hevc->disableSPSPPS = 1;
    hevc->chromaFormatIDC = chroma444 ? 3 : 1;
    hevc->pixelBitDepthMinus8 = bit10 ? 2 : 0;
    hevc->sliceMode = 3;
    hevc->sliceModeData = 1;
    hevc->maxNumRefFramesInDPB = hevc_kept_frames(width, height);
    hevc->numRefL0 = NV_ENC_NUM_REF_FRAMES_1;
    describe_colours(&hevc->hevcVUIParameters);
}

static int nvenc_cap(void *session, GUID codec, NV_ENC_CAPS cap)
{
    int value = 0;
    NV_ENC_CAPS_PARAM param = { .version = NV_ENC_CAPS_PARAM_VER, .capsToQuery = cap };
    if (api.nvEncGetEncodeCaps(session, codec, &param, &value) != NV_ENC_SUCCESS)
        return 0;
    return value;
}

/* The driver (seen with version 580) crashes, a moment later and on a thread of its own, when one of several
   encoders is destroyed while another is still in use. So this process has one encoder at a time. A second
   one is asked for when a client reconnects before its old session has wound down, and then the wait is
   short. If the encoder stays taken, because someone else is watching, the newcomer gets none and the caller
   encodes with x264. Who was refused a moment ago does not wait again. */
static pthread_mutex_t turn = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t released = PTHREAD_COND_INITIALIZER;
static int taken;
static time_t refused;
#define TURN_WAIT_SECONDS 1

static int take_turn(void)
{
    struct timespec deadline;
    clock_gettime(CLOCK_REALTIME, &deadline);
    pthread_mutex_lock(&turn);
    int patient = deadline.tv_sec - refused >= TURN_WAIT_SECONDS;
    deadline.tv_sec += TURN_WAIT_SECONDS;
    while (taken && patient && pthread_cond_timedwait(&released, &turn, &deadline) == 0)
        ;
    int mine = !taken;
    if (mine)
        taken = 1;
    else
        refused = time(NULL);
    pthread_mutex_unlock(&turn);
    return mine;
}

static void give_turn(void)
{
    pthread_mutex_lock(&turn);
    taken = 0;
    pthread_cond_signal(&released);
    pthread_mutex_unlock(&turn);
}

static void nvenc_close(struct encoder *base)
{
    struct nvenc *encoder = (struct nvenc *)base;
    if (encoder->session) {
        enter();
        if (encoder->last >= 0) {
            /* The driver must be told that the stream has ended before its encoder is taken apart. */
            NV_ENC_PIC_PARAMS end = { .version = NV_ENC_PIC_PARAMS_VER, .encodePicFlags = NV_ENC_PIC_FLAG_EOS };
            api.nvEncEncodePicture(encoder->session, &end);
        }
        if (encoder->gpu_reg)
            api.nvEncUnregisterResource(encoder->session, encoder->gpu_reg);
        if (encoder->gpu_devptr)
            cuda->cuMemFree(encoder->gpu_devptr);
        if (encoder->output)
            api.nvEncDestroyBitstreamBuffer(encoder->session, encoder->output);
        if (encoder->input)
            api.nvEncDestroyInputBuffer(encoder->session, encoder->input);
        api.nvEncDestroyEncoder(encoder->session);
        leave();
    }
    nal_units_free(&encoder->unit);
    free(encoder);
    give_turn();
}

/* Lazily allocate a CUDA device ARGB surface and register it with NVENC for zero-copy input. */
static int nvenc_ensure_gpu_surface(struct nvenc *encoder)
{
    if (encoder->gpu_reg)
        return 0;
    CUdeviceptr dev = 0;
    size_t pitch = 0;
    if (cuda->cuMemAllocPitch(&dev, &pitch, (size_t)encoder->width * 4, (size_t)encoder->height, 16) != CUDA_SUCCESS)
        return -1;
    NV_ENC_REGISTER_RESOURCE reg = {
        .version = NV_ENC_REGISTER_RESOURCE_VER,
        .resourceType = NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR,
        .width = (uint32_t)encoder->width,
        .height = (uint32_t)encoder->height,
        .pitch = (uint32_t)pitch,
        .resourceToRegister = (void *)(uintptr_t)dev,
        .bufferFormat = NV_ENC_BUFFER_FORMAT_ARGB,
        .bufferUsage = NV_ENC_INPUT_IMAGE,
    };
    if (api.nvEncRegisterResource(encoder->session, &reg) != NV_ENC_SUCCESS) {
        cuda->cuMemFree(dev);
        return -1;
    }
    encoder->gpu_devptr = dev;
    encoder->gpu_pitch = pitch;
    encoder->gpu_reg = reg.registeredResource;
    return 0;
}

/* Direct GPU-to-NVENC import: D3D11 texture interop on Windows, CUDA external opaque FD on Linux. */
static int nvenc_import_gpu_picture(struct encoder *base, const struct gpu_picture *pic)
{
    struct nvenc *encoder = (struct nvenc *)base;
    if (!pic || !pic->handle || pic->stacked || pic->width != encoder->width || pic->height != encoder->height
        || encoder->bit10)
        return -1;
    int rc = -1;
    enter();
    if (nvenc_ensure_gpu_surface(encoder) != 0)
        goto out;
#ifdef _WIN32
    CUgraphicsResource res = NULL;
    if (cuda->cuGraphicsD3D11RegisterResource(&res, pic->handle, 0) != CUDA_SUCCESS)
        goto out;
    if (cuda->cuGraphicsMapResources(1, &res, NULL) == CUDA_SUCCESS) {
        CUarray arr = NULL;
        if (cuda->cuGraphicsSubResourceGetMappedArray(&arr, res, 0, 0) == CUDA_SUCCESS) {
            CUDA_MEMCPY2D copy = {
                .srcMemoryType = CU_MEMORYTYPE_ARRAY,
                .srcArray = arr,
                .dstMemoryType = CU_MEMORYTYPE_DEVICE,
                .dstDevice = encoder->gpu_devptr,
                .dstPitch = encoder->gpu_pitch,
                .WidthInBytes = (size_t)encoder->width * 4,
                .Height = (size_t)encoder->height,
            };
            if (cuda->cuMemcpy2D(&copy) == CUDA_SUCCESS) {
                encoder->gpu_pending = 1;
                rc = 0;
            }
        }
        cuda->cuGraphicsUnmapResources(1, &res, NULL);
    }
    cuda->cuGraphicsUnregisterResource(res);
#else
    if (!cuda->cuImportExternalMemory || !cuda->cuExternalMemoryGetMappedBuffer || !cuda->cuDestroyExternalMemory)
        goto out;
    const struct gpu_buffer *buf = (const struct gpu_buffer *)pic->handle;
    if (buf->fd < 0 || buf->pitch == 0)
        goto out;
    int dup_fd = dup(buf->fd);
    if (dup_fd < 0)
        goto out;
    unsigned long long total = (unsigned long long)buf->offset + (unsigned long long)buf->pitch * (unsigned long long)pic->height;
    CUDA_EXTERNAL_MEMORY_HANDLE_DESC desc = {
        .type = CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD,
        .handle.fd = dup_fd,
        .size = total,
    };
    CUexternalMemory ext = NULL;
    if (cuda->cuImportExternalMemory(&ext, &desc) != CUDA_SUCCESS) {
        close(dup_fd);
        goto out;
    }
    CUDA_EXTERNAL_MEMORY_BUFFER_DESC bdesc = {
        .offset = buf->offset,
        .size = (unsigned long long)buf->pitch * (unsigned long long)pic->height,
    };
    CUdeviceptr src_ptr = 0;
    if (cuda->cuExternalMemoryGetMappedBuffer(&src_ptr, ext, &bdesc) == CUDA_SUCCESS) {
        CUDA_MEMCPY2D copy = {
            .srcMemoryType = CU_MEMORYTYPE_DEVICE,
            .srcDevice = src_ptr,
            .srcPitch = buf->pitch,
            .dstMemoryType = CU_MEMORYTYPE_DEVICE,
            .dstDevice = encoder->gpu_devptr,
            .dstPitch = encoder->gpu_pitch,
            .WidthInBytes = (size_t)encoder->width * 4,
            .Height = (size_t)encoder->height,
        };
        if (cuda->cuMemcpy2D(&copy) == CUDA_SUCCESS) {
            encoder->gpu_pending = 1;
            rc = 0;
        }
        cuda->cuMemFree(src_ptr);
    }
    cuda->cuDestroyExternalMemory(ext);
#endif
out:
    leave();
    return rc;
}

/* Self-test helper: upload packed ARGB host pixels directly into the registered CUDA device surface
   so live GPU tests exercise cuMemAllocPitch + nvEncRegisterResource + nvEncMapInputResource. */
int nvenc_stage_cuda_argb_for_test(struct encoder *base, const uint8_t *argb, int stride)
{
    struct nvenc *encoder = (struct nvenc *)base;
    if (!encoder || !argb || encoder->bit10 || encoder->base.ops != &nvenc_ops)
        return -1;
    int rc = -1;
    enter();
    if (nvenc_ensure_gpu_surface(encoder) == 0) {
        CUDA_MEMCPY2D copy = {
            .srcMemoryType = CU_MEMORYTYPE_HOST,
            .srcHost = argb,
            .srcPitch = (size_t)stride,
            .dstMemoryType = CU_MEMORYTYPE_DEVICE,
            .dstDevice = encoder->gpu_devptr,
            .dstPitch = encoder->gpu_pitch,
            .WidthInBytes = (size_t)encoder->width * 4,
            .Height = (size_t)encoder->height,
        };
        if (cuda->cuMemcpy2D(&copy) == CUDA_SUCCESS) {
            encoder->gpu_pending = 1;
            rc = 0;
        }
    }
    leave();
    return rc;
}

struct encoder *nvenc_open(const struct encoder_setup *setup)
{
    int width = setup->width, height = setup->height, fps = setup->fps, kbps = setup->kbps;
    pthread_once(&once, load);
    if (!loaded || !take_turn())
        return NULL;
    struct nvenc *encoder = calloc(1, sizeof *encoder);
    if (!encoder) {
        give_turn();
        return NULL;
    }
    encoder->last = -1;
    encoder->base.ops = &nvenc_ops;
    encoder->width = width;
    encoder->height = height;
    enter();
    NV_ENC_PRESET_CONFIG preset = { .version = NV_ENC_PRESET_CONFIG_VER, .presetCfg.version = NV_ENC_CONFIG_VER };
    NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS session = {
        .version = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER,
        .deviceType = NV_ENC_DEVICE_TYPE_CUDA,
        .device = context,
        .apiVersion = NVENCAPI_VERSION,
    };
    /* HEVC where the client decodes it and the GPU encodes it; H.264 otherwise. */
    int opened = api.nvEncOpenEncodeSessionEx(&session, &encoder->session) == NV_ENC_SUCCESS;
    int hevc = opened && setup->hevc
        && api.nvEncGetEncodePresetConfigEx(encoder->session, NV_ENC_CODEC_HEVC_GUID, PRESET, TUNING, &preset) == NV_ENC_SUCCESS;
    opened = opened
        && (hevc || api.nvEncGetEncodePresetConfigEx(encoder->session, NV_ENC_CODEC_H264_GUID, PRESET, TUNING, &preset) == NV_ENC_SUCCESS);
    if (opened) {
        NV_ENC_CONFIG *config = &encoder->config;
        *config = preset.presetCfg;
        config->gopLength = NVENC_INFINITE_GOPLENGTH;
        config->frameIntervalP = 1;
        config->rcParams.rateControlMode = NV_ENC_PARAMS_RC_VBR;
        config->rcParams.zeroReorderDelay = 1;
        /* Spatial AQ sharpens flat desktop text and UI edges at identical bitrate with zero added latency. */
        config->rcParams.enableAQ = 1;
        config->rcParams.aqStrength = 8;
        set_rate(&config->rcParams, kbps, BUFFER_KBITS(kbps, setup->buffer), setup->quality);
        int chroma444 = hevc && setup->chroma444
            && nvenc_cap(encoder->session, NV_ENC_CODEC_HEVC_GUID, NV_ENC_CAPS_SUPPORT_YUV444_ENCODE);
        int bit10 = hevc && setup->bit10
            && nvenc_cap(encoder->session, NV_ENC_CODEC_HEVC_GUID, NV_ENC_CAPS_SUPPORT_10BIT_ENCODE);
        if (hevc)
            configure_hevc(config, width, height, chroma444, bit10);
        else {
            int intra_refresh = nvenc_cap(encoder->session, NV_ENC_CODEC_H264_GUID, NV_ENC_CAPS_SUPPORT_INTRA_REFRESH);
            configure_h264(config, intra_refresh);
        }
        encoder->chroma444 = chroma444;
        encoder->bit10 = bit10;
        encoder->base.chroma444 = chroma444;
        encoder->base.bit10 = bit10;
        encoder->base.codec = hevc ? CODEC_HEVC : CODEC_H264;
        /* Chromium can stop presenting after a gap in NVENC H.264 frame numbers,
           even if the driver invalidated the lost references. Restart at an IDR. */
        encoder->kept = hevc ? hevc_kept_frames(width, height) : 0;

        encoder->setup = (NV_ENC_INITIALIZE_PARAMS){
            .version = NV_ENC_INITIALIZE_PARAMS_VER,
            .encodeGUID = hevc ? NV_ENC_CODEC_HEVC_GUID : NV_ENC_CODEC_H264_GUID,
            .presetGUID = PRESET,
            .tuningInfo = TUNING,
            .encodeWidth = width,
            .encodeHeight = height,
            .darWidth = width,
            .darHeight = height,
            .frameRateNum = fps,
            .frameRateDen = 1,
            .enablePTD = 1, /* the encoder decides each picture's type */
            .encodeConfig = config,
        };
        NV_ENC_BUFFER_FORMAT fmt = encoder->bit10
            ? (encoder->chroma444 ? NV_ENC_BUFFER_FORMAT_YUV444_10BIT : NV_ENC_BUFFER_FORMAT_YUV420_10BIT)
            : (encoder->chroma444 ? NV_ENC_BUFFER_FORMAT_YUV444 : NV_ENC_BUFFER_FORMAT_IYUV);
        NV_ENC_CREATE_INPUT_BUFFER input = {
            .version = NV_ENC_CREATE_INPUT_BUFFER_VER,
            .width = width,
            .height = height,
            .bufferFmt = fmt,
        };
        NV_ENC_CREATE_BITSTREAM_BUFFER output = { .version = NV_ENC_CREATE_BITSTREAM_BUFFER_VER };
        opened = api.nvEncInitializeEncoder(encoder->session, &encoder->setup) == NV_ENC_SUCCESS
            && api.nvEncCreateInputBuffer(encoder->session, &input) == NV_ENC_SUCCESS
            && api.nvEncCreateBitstreamBuffer(encoder->session, &output) == NV_ENC_SUCCESS;
        encoder->input = input.inputBuffer;
        encoder->output = output.bitstreamBuffer;
    }
    leave();
    if (opened)
        return &encoder->base;
    nvenc_close(&encoder->base);
    return NULL;
}

static int nvenc_headers(struct encoder *base, uint8_t **sets, int *sizes)
{
    struct nvenc *encoder = (struct nvenc *)base;
    uint32_t size = 0;
    NV_ENC_SEQUENCE_PARAM_PAYLOAD payload = {
        .version = NV_ENC_SEQUENCE_PARAM_PAYLOAD_VER,
        .inBufferSize = sizeof encoder->headers,
        .spsppsBuffer = encoder->headers,
        .outSPSPPSPayloadSize = &size,
    };
    enter();
    NVENCSTATUS status = api.nvEncGetSequenceParams(encoder->session, &payload);
    leave();
    if (status != NV_ENC_SUCCESS)
        return -1;
    int codec = encoder->base.codec;
    for (int code = nal_start_code(encoder->headers, size, 0), begin, next; code < (int)size; code = next) {
        int length = nal_unit(encoder->headers, size, code, &begin, &next);
        int type = length ? nal_type(encoder->headers + begin, codec) : 0;
        /* H.264's SPS and PPS, HEVC's VPS, SPS and PPS, in that order. */
        int at = codec == CODEC_HEVC ? (type == NAL_HEVC_VPS ? 0 : type == NAL_HEVC_SPS ? 1 : type == NAL_HEVC_PPS ? 2 : -1)
                                     : (type == NAL_SPS ? 0 : type == NAL_PPS ? 1 : -1);
        if (at >= 0) {
            sets[at] = encoder->headers + begin;
            sizes[at] = length;
        }
    }
    return codec == CODEC_HEVC ? 3 : 2;
}

/* Recovers by telling the driver that the frames after the one confirmed are lost; it refers to an older one
   it kept, or makes an intra frame. */
static int nvenc_encode(struct encoder *base, const struct encode_request *request, uint8_t **data, int *keyframe, int *flags)
{
    struct nvenc *encoder = (struct nvenc *)base;
    int size = -1;
    /* The frames kept: since the last keyframe, and no more than the buffer holds. */
    int64_t first = encoder->last - encoder->kept + 1;
    first = first > encoder->keyframe ? first : encoder->keyframe;
    int recover = request->kind == ENCODE_RECOVER && request->confirmed >= first && request->confirmed <= encoder->last;
    enter();
    /* A single failed invalidation can leave a lost reference usable. Force an IDR in that case. */
    for (int64_t lost = request->confirmed + 1; recover && lost <= encoder->last; lost++)
        recover = api.nvEncInvalidateRefFrames && api.nvEncInvalidateRefFrames(encoder->session, (uint64_t)lost) == NV_ENC_SUCCESS;

    if (request->planes[0]) {
        encoder->gpu_pending = 0;
        NV_ENC_LOCK_INPUT_BUFFER input = { .version = NV_ENC_LOCK_INPUT_BUFFER_VER, .inputBuffer = encoder->input };
        if (api.nvEncLockInputBuffer(encoder->session, &input) != NV_ENC_SUCCESS)
            goto done;
        encoder->input_pitch = input.pitch;
        uint8_t *to = input.bufferDataPtr;
        if (encoder->bit10 && !encoder->chroma444) {
            /* Semi-planar P010 (10-bit samples in MSBs of uint16_t): Y plane then interleaved UV plane. */
            int w = encoder->width, h = encoder->height, pitch_u16 = (int)input.pitch / 2;
            uint16_t *dy = (uint16_t *)to;
            for (int y = 0; y < h; y++) {
                const uint8_t *src = request->planes[0] + (size_t)y * w;
                uint16_t *dst = dy + (size_t)y * pitch_u16;
                for (int x = 0; x < w; x++)
                    dst[x] = (uint16_t)src[x] << 8;
            }
            uint16_t *duv = dy + (size_t)h * pitch_u16;
            int hw = w / 2, hh = h / 2;
            for (int y = 0; y < hh; y++) {
                const uint8_t *su = request->planes[1] + (size_t)y * hw;
                const uint8_t *sv = request->planes[2] + (size_t)y * hw;
                uint16_t *dst = duv + (size_t)y * pitch_u16;
                for (int x = 0; x < hw; x++) {
                    dst[x * 2] = (uint16_t)su[x] << 8;
                    dst[x * 2 + 1] = (uint16_t)sv[x] << 8;
                }
            }
        } else if (encoder->bit10) {
            /* Planar YUV444 10-bit (10-bit samples in MSBs of uint16_t). */
            int w = encoder->width, h = encoder->height, pitch_u16 = (int)input.pitch / 2;
            for (int plane = 0; plane < 3; plane++) {
                uint16_t *dp = (uint16_t *)(to + (size_t)plane * h * input.pitch);
                for (int y = 0; y < h; y++) {
                    const uint8_t *src = request->planes[plane] + (size_t)y * w;
                    uint16_t *dst = dp + (size_t)y * pitch_u16;
                    for (int x = 0; x < w; x++)
                        dst[x] = (uint16_t)src[x] << 8;
                }
            }
        } else {
            /* The driver's buffer holds the planes one after another; its rows are `pitch` apart for the first plane and
               half that for the colour planes. */
            for (int plane = 0; plane < 3; plane++) {
                int divisor = (plane == 0 || encoder->chroma444) ? 1 : 2;
                int width = encoder->width / divisor, height = encoder->height / divisor, pitch = (int)input.pitch / divisor;
                if (pitch == width) {
                    size_t plane_bytes = (size_t)width * height;
                    memcpy(to, request->planes[plane], plane_bytes);
                    to += plane_bytes;
                } else {
                    for (int row = 0; row < height; row++, to += pitch)
                        memcpy(to, request->planes[plane] + (size_t)row * width, width);
                }
            }
        }
        api.nvEncUnlockInputBuffer(encoder->session, encoder->input);
    }

    NV_ENC_INPUT_PTR enc_in = encoder->input;
    uint32_t enc_pitch = encoder->input_pitch;
    NV_ENC_BUFFER_FORMAT enc_fmt = encoder->bit10
        ? (encoder->chroma444 ? NV_ENC_BUFFER_FORMAT_YUV444_10BIT : NV_ENC_BUFFER_FORMAT_YUV420_10BIT)
        : (encoder->chroma444 ? NV_ENC_BUFFER_FORMAT_YUV444 : NV_ENC_BUFFER_FORMAT_IYUV);
    NV_ENC_MAP_INPUT_RESOURCE mapped = { .version = NV_ENC_MAP_INPUT_RESOURCE_VER };
    int unmap = 0;
    if (encoder->gpu_pending && encoder->gpu_reg) {
        mapped.registeredResource = encoder->gpu_reg;
        if (api.nvEncMapInputResource(encoder->session, &mapped) != NV_ENC_SUCCESS)
            goto done;
        enc_in = mapped.mappedResource;
        enc_fmt = mapped.mappedBufferFmt;
        enc_pitch = (uint32_t)encoder->gpu_pitch;
        unmap = 1;
    }

    NV_ENC_PIC_PARAMS picture = {
        .version = NV_ENC_PIC_PARAMS_VER,
        .inputWidth = encoder->width,
        .inputHeight = encoder->height,
        .inputPitch = enc_pitch,
        .inputBuffer = enc_in,
        .outputBitstream = encoder->output,
        .bufferFmt = enc_fmt,
        .pictureStruct = NV_ENC_PIC_STRUCT_FRAME,
        .inputTimeStamp = (uint64_t)request->id,
        .encodePicFlags = request->kind != ENCODE_NEXT && !recover ? NV_ENC_PIC_FLAG_FORCEIDR : 0,
    };
    NV_ENC_LOCK_BITSTREAM stream = { .version = NV_ENC_LOCK_BITSTREAM_VER, .outputBitstream = encoder->output };
    /* Locking the output waits until the frame is encoded. */
    if (api.nvEncEncodePicture(encoder->session, &picture) != NV_ENC_SUCCESS || api.nvEncLockBitstream(encoder->session, &stream) != NV_ENC_SUCCESS) {
        if (unmap)
            api.nvEncUnmapInputResource(encoder->session, mapped.mappedResource);
        goto done;
    }
    size = nal_length_prefixed(&encoder->unit, stream.bitstreamBufferPtr, stream.bitstreamSizeInBytes, encoder->base.codec);
    *data = encoder->unit.bytes;
    *keyframe = stream.pictureType == NV_ENC_PIC_TYPE_IDR;
    /* Whether the cap decided how good the frame is, this encoder does not say: its quality target is not a
       quantiser to compare with. A quantiser this coarse is far from any target. */
    *flags = stream.frameAvgQP > POOR_QP ? FRAME_POOR : 0;
    *flags |= recover && !*keyframe ? FRAME_RECOVERED : 0;
    if (*keyframe)
        encoder->keyframe = request->id;
    encoder->last = request->id;
    api.nvEncUnlockBitstream(encoder->session, encoder->output);
    if (unmap)
        api.nvEncUnmapInputResource(encoder->session, mapped.mappedResource);
done:
    leave();
    return size;
}

static int nvenc_set_rate(struct encoder *base, int kbps, int buffer_kbits, int quality)
{
    struct nvenc *encoder = (struct nvenc *)base;
    NV_ENC_RC_PARAMS before = encoder->config.rcParams;
    set_rate(&encoder->config.rcParams, kbps, buffer_kbits, quality);
    NV_ENC_RECONFIGURE_PARAMS change = { .version = NV_ENC_RECONFIGURE_PARAMS_VER, .reInitEncodeParams = encoder->setup };
    enter();
    NVENCSTATUS status = api.nvEncReconfigureEncoder(encoder->session, &change);
    leave();
    if (status != NV_ENC_SUCCESS)
        encoder->config.rcParams = before;
    return status == NV_ENC_SUCCESS ? 0 : -1;
}

/* Pictures come in its planes only. */
static const struct encoder_ops nvenc_ops = {
    "nvenc", nvenc_headers, nvenc_encode, nvenc_set_rate, nvenc_close, NULL, NULL, nvenc_import_gpu_picture,
};
