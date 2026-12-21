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

/* Dynamic NVENC API 12.0 definitions for hardware AV1 encoding (Ada Lovelace+) while keeping
   bundled 11.1 headers intact for older drivers (470+). */
#define NVENC12_API_VER ((uint32_t)(12u | (0u << 24)))
#define NVENC12_STRUCT_VER(v) (NVENC12_API_VER | ((uint32_t)(v) << 16) | (0x7u << 28))
#define NVENC12_FN_LIST_VER NVENC12_STRUCT_VER(2)
#define NVENC12_SESSION_VER NVENC12_STRUCT_VER(1)
#define NVENC12_CAPS_PARAM_VER NVENC12_STRUCT_VER(1)
#define NVENC12_PRESET_CONFIG_VER (NVENC12_STRUCT_VER(4) | (1u << 31))
#define NVENC12_CONFIG_VER (NVENC12_STRUCT_VER(8) | (1u << 31))
#define NVENC12_INIT_PARAMS_VER (NVENC12_STRUCT_VER(5) | (1u << 31))
#define NVENC12_RECONFIG_VER (NVENC12_STRUCT_VER(1) | (1u << 31))
#define NVENC12_CREATE_INPUT_VER NVENC12_STRUCT_VER(1)
#define NVENC12_CREATE_BITSTREAM_VER NVENC12_STRUCT_VER(1)
#define NVENC12_LOCK_INPUT_VER NVENC12_STRUCT_VER(1)
#define NVENC12_PIC_PARAMS_VER (NVENC12_STRUCT_VER(6) | (1u << 31))
#define NVENC12_LOCK_BITSTREAM_VER NVENC12_STRUCT_VER(2)
#define NVENC12_SEQ_PAYLOAD_VER NVENC12_STRUCT_VER(1)
#define NVENC12_REG_RESOURCE_VER NVENC12_STRUCT_VER(4)
#define NVENC12_MAP_RESOURCE_VER NVENC12_STRUCT_VER(4)

static const GUID NV_ENC_CODEC_AV1_GUID_12 =
    { 0x0a352289, 0x0aa7, 0x4759, { 0x86, 0x2d, 0x5d, 0x15, 0xcd, 0x16, 0xd2, 0x54 } };
static const GUID NV_ENC_AV1_PROFILE_MAIN_GUID_12 =
    { 0x5f2a39f5, 0xf14e, 0x4f95, { 0x9a, 0x9e, 0xb7, 0x6d, 0x56, 0x8f, 0xcf, 0x97 } };

typedef struct _NV_ENC_CONFIG_AV1_12 {
    uint32_t level;
    uint32_t tier;
    uint32_t minPartSize;
    uint32_t maxPartSize;
    uint32_t outputAnnexBFormat : 1;
    uint32_t enableTimingInfo : 1;
    uint32_t enableDecoderModelInfo : 1;
    uint32_t enableFrameIdNumbers : 1;
    uint32_t disableSeqHdr : 1;
    uint32_t repeatSeqHdr : 1;
    uint32_t enableIntraRefresh : 1;
    uint32_t chromaFormatIDC : 2;
    uint32_t enableBitstreamPadding : 1;
    uint32_t enableCustomTileConfig : 1;
    uint32_t enableFilmGrainParams : 1;
    uint32_t inputPixelBitDepthMinus8 : 3;
    uint32_t pixelBitDepthMinus8 : 3;
    uint32_t reserved : 14;
    uint32_t idrPeriod;
    uint32_t intraRefreshPeriod;
    uint32_t intraRefreshCnt;
    uint32_t maxNumRefFramesInDPB;
    uint32_t numTileColumns;
    uint32_t numTileRows;
    uint32_t *tileWidths;
    uint32_t *tileHeights;
    uint32_t maxTemporalLayersMinus1;
    uint32_t colorPrimaries;
    uint32_t transferCharacteristics;
    uint32_t matrixCoefficients;
    uint32_t colorRange;
    uint32_t chromaSamplePosition;
    uint32_t useBFramesAsRef;
    void *filmGrainParams;
    uint32_t numFwdRefs;
    uint32_t numBwdRefs;
    uint32_t reserved1[235];
    void *reserved2[62];
} NV_ENC_CONFIG_AV1_12;

_Static_assert(sizeof(NV_ENC_CONFIG_AV1_12) <= sizeof(NV_ENC_CODEC_CONFIG), "AV1 config fits in NV_ENC_CODEC_CONFIG");

struct nvenc {
    struct encoder base;
    const NV_ENCODE_API_FUNCTION_LIST *fn;
    void *session;
    NV_ENC_INITIALIZE_PARAMS setup;
    NV_ENC_CONFIG config;
    NV_ENC_INPUT_PTR input;
    NV_ENC_OUTPUT_PTR output;
    uint32_t input_pitch;
    int width, height, chroma444, bit10, av1, v12;
    /* Direct GPU-to-NVENC zero-copy surface (CUDA ARGB registered resource). */
    CUdeviceptr gpu_devptr;
    size_t gpu_pitch;
    NV_ENC_REGISTERED_PTR gpu_reg;
    int gpu_pending;
    /* The id of the last keyframe, before which nothing is kept, and of the last frame, -1 before the first;
       and how many of the last frames are kept. */
    int64_t keyframe, last;
    int kept;
    /* The last access unit, converted to length-prefixed NAL units (or raw OBUs for AV1). */
    struct nal_units unit;
    uint8_t headers[1024];
    uint32_t header_size;
};

static const struct encoder_ops nvenc_ops;
static pthread_once_t once = PTHREAD_ONCE_INIT;
static CudaFunctions *cuda;
static NV_ENCODE_API_FUNCTION_LIST api, api12;
static int has_api12;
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
    /* Blocking rather than spinning while the GPU works keeps the processor free. */
    CUdevice device;
    if (cuda->cuInit(0) != CUDA_SUCCESS
        || cuda->cuDeviceGet(&device, 0) != CUDA_SUCCESS
        || cuda->cuCtxCreate(&context, CU_CTX_SCHED_BLOCKING_SYNC, device) != CUDA_SUCCESS)
        return;
    /* Use a single API version per process: creating a 12.0 instance switches libnvidia-encode's
       version check to 12.0, so fall back to 11.1 only when the driver lacks 12.0. */
    if (newest >= (12u << 4)) {
        api12.version = NVENC12_FN_LIST_VER;
        if (library->NvEncodeAPICreateInstance(&api12) == NV_ENC_SUCCESS)
            has_api12 = 1;
    }
    if (!has_api12) {
        api.version = NV_ENCODE_API_FUNCTION_LIST_VER;
        if (library->NvEncodeAPICreateInstance(&api) != NV_ENC_SUCCESS) {
            leave();
            return;
        }
    }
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

static void configure_av1(NV_ENC_CONFIG *config, int bit10)
{
    config->profileGUID = NV_ENC_AV1_PROFILE_MAIN_GUID_12;
    NV_ENC_CONFIG_AV1_12 *av1 = (NV_ENC_CONFIG_AV1_12 *)&config->encodeCodecConfig;
    av1->idrPeriod = NVENC_INFINITE_GOPLENGTH;
    av1->outputAnnexBFormat = 0;
    av1->disableSeqHdr = 0;
    av1->repeatSeqHdr = 1;
    av1->chromaFormatIDC = 1;
    av1->inputPixelBitDepthMinus8 = bit10 ? 2 : 0;
    av1->pixelBitDepthMinus8 = bit10 ? 2 : 0;
    av1->colorPrimaries = BT709;
    av1->transferCharacteristics = SRGB_TRANSFER;
    av1->matrixCoefficients = BT709;
    av1->colorRange = 1;
    av1->chromaSamplePosition = 2;
}

static int nvenc_cap(const NV_ENCODE_API_FUNCTION_LIST *fn, void *session, GUID codec, NV_ENC_CAPS cap, int v12)
{
    int value = 0;
    NV_ENC_CAPS_PARAM param = {
        .version = v12 ? NVENC12_CAPS_PARAM_VER : NV_ENC_CAPS_PARAM_VER,
        .capsToQuery = cap,
    };
    if (fn->nvEncGetEncodeCaps(session, codec, &param, &value) != NV_ENC_SUCCESS)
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
        const NV_ENCODE_API_FUNCTION_LIST *fn = encoder->fn ? encoder->fn : (has_api12 ? &api12 : &api);
        enter();
        if (encoder->last >= 0) {
            /* The driver must be told that the stream has ended before its encoder is taken apart. */
            NV_ENC_PIC_PARAMS end = {
                .version = encoder->v12 ? NVENC12_PIC_PARAMS_VER : NV_ENC_PIC_PARAMS_VER,
                .encodePicFlags = NV_ENC_PIC_FLAG_EOS,
            };
            fn->nvEncEncodePicture(encoder->session, &end);
        }
        if (encoder->gpu_reg)
            fn->nvEncUnregisterResource(encoder->session, encoder->gpu_reg);
        if (encoder->gpu_devptr)
            cuda->cuMemFree(encoder->gpu_devptr);
        if (encoder->output)
            fn->nvEncDestroyBitstreamBuffer(encoder->session, encoder->output);
        if (encoder->input)
            fn->nvEncDestroyInputBuffer(encoder->session, encoder->input);
        fn->nvEncDestroyEncoder(encoder->session);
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
        .version = encoder->v12 ? NVENC12_REG_RESOURCE_VER : NV_ENC_REGISTER_RESOURCE_VER,
        .resourceType = NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR,
        .width = (uint32_t)encoder->width,
        .height = (uint32_t)encoder->height,
        .pitch = (uint32_t)pitch,
        .resourceToRegister = (void *)(uintptr_t)dev,
        .bufferFormat = NV_ENC_BUFFER_FORMAT_ARGB,
        .bufferUsage = NV_ENC_INPUT_IMAGE,
    };
    if (encoder->fn->nvEncRegisterResource(encoder->session, &reg) != NV_ENC_SUCCESS) {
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
    int v12 = has_api12;
    const NV_ENCODE_API_FUNCTION_LIST *fn = v12 ? &api12 : &api;
    encoder->last = -1;
    encoder->base.ops = &nvenc_ops;
    encoder->fn = fn;
    encoder->v12 = v12;
    encoder->width = width;
    encoder->height = height;
    enter();
    NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS session = {
        .version = v12 ? NVENC12_SESSION_VER : NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER,
        .deviceType = NV_ENC_DEVICE_TYPE_CUDA,
        .device = context,
        .apiVersion = v12 ? NVENC12_API_VER : NVENCAPI_VERSION,
    };
    NV_ENC_PRESET_CONFIG preset = {
        .version = v12 ? NVENC12_PRESET_CONFIG_VER : NV_ENC_PRESET_CONFIG_VER,
        .presetCfg.version = v12 ? NVENC12_CONFIG_VER : NV_ENC_CONFIG_VER,
    };
    int opened = fn->nvEncOpenEncodeSessionEx(&session, &encoder->session) == NV_ENC_SUCCESS;
    int av1 = opened && setup->av1 && !setup->chroma444 && v12
        && fn->nvEncGetEncodePresetConfigEx(encoder->session, NV_ENC_CODEC_AV1_GUID_12, PRESET, TUNING, &preset) == NV_ENC_SUCCESS;
    int hevc = opened && !av1 && setup->hevc
        && fn->nvEncGetEncodePresetConfigEx(encoder->session, NV_ENC_CODEC_HEVC_GUID, PRESET, TUNING, &preset) == NV_ENC_SUCCESS;
    opened = opened
        && (av1 || hevc || fn->nvEncGetEncodePresetConfigEx(encoder->session, NV_ENC_CODEC_H264_GUID, PRESET, TUNING, &preset) == NV_ENC_SUCCESS);
    if (opened) {
        NV_ENC_CONFIG *config = &encoder->config;
        *config = preset.presetCfg;
        config->version = v12 ? NVENC12_CONFIG_VER : NV_ENC_CONFIG_VER;
        config->gopLength = NVENC_INFINITE_GOPLENGTH;
        config->frameIntervalP = 1;
        config->rcParams.rateControlMode = NV_ENC_PARAMS_RC_VBR;
        config->rcParams.zeroReorderDelay = 1;
        /* Spatial AQ sharpens flat desktop text and UI edges at identical bitrate with zero added latency. */
        config->rcParams.enableAQ = 1;
        config->rcParams.aqStrength = 8;
        set_rate(&config->rcParams, kbps, BUFFER_KBITS(kbps, setup->buffer), setup->quality);
        int chroma444 = hevc && setup->chroma444
            && nvenc_cap(fn, encoder->session, NV_ENC_CODEC_HEVC_GUID, NV_ENC_CAPS_SUPPORT_YUV444_ENCODE, v12);
        int bit10 = (av1 && setup->bit10
                && nvenc_cap(fn, encoder->session, NV_ENC_CODEC_AV1_GUID_12, NV_ENC_CAPS_SUPPORT_10BIT_ENCODE, v12))
            || (hevc && setup->bit10
                && nvenc_cap(fn, encoder->session, NV_ENC_CODEC_HEVC_GUID, NV_ENC_CAPS_SUPPORT_10BIT_ENCODE, v12));
        if (av1)
            configure_av1(config, bit10);
        else if (hevc)
            configure_hevc(config, width, height, chroma444, bit10);
        else {
            int intra_refresh = nvenc_cap(fn, encoder->session, NV_ENC_CODEC_H264_GUID, NV_ENC_CAPS_SUPPORT_INTRA_REFRESH, v12);
            configure_h264(config, intra_refresh);
        }
        encoder->av1 = av1;
        encoder->chroma444 = chroma444;
        encoder->bit10 = bit10;
        encoder->base.chroma444 = chroma444;
        encoder->base.bit10 = bit10;
        encoder->base.codec = av1 ? CODEC_AV1 : (hevc ? CODEC_HEVC : CODEC_H264);
        /* Chromium can stop presenting after a gap in NVENC H.264 frame numbers,
           even if the driver invalidated the lost references. Restart at an IDR. */
        encoder->kept = hevc ? hevc_kept_frames(width, height) : 0;

        encoder->setup = (NV_ENC_INITIALIZE_PARAMS){
            .version = v12 ? NVENC12_INIT_PARAMS_VER : NV_ENC_INITIALIZE_PARAMS_VER,
            .encodeGUID = av1 ? NV_ENC_CODEC_AV1_GUID_12 : (hevc ? NV_ENC_CODEC_HEVC_GUID : NV_ENC_CODEC_H264_GUID),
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
            .version = v12 ? NVENC12_CREATE_INPUT_VER : NV_ENC_CREATE_INPUT_BUFFER_VER,
            .width = width,
            .height = height,
            .bufferFmt = fmt,
        };
        NV_ENC_CREATE_BITSTREAM_BUFFER output = {
            .version = v12 ? NVENC12_CREATE_BITSTREAM_VER : NV_ENC_CREATE_BITSTREAM_BUFFER_VER,
        };
        opened = fn->nvEncInitializeEncoder(encoder->session, &encoder->setup) == NV_ENC_SUCCESS
            && fn->nvEncCreateInputBuffer(encoder->session, &input) == NV_ENC_SUCCESS
            && fn->nvEncCreateBitstreamBuffer(encoder->session, &output) == NV_ENC_SUCCESS;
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
        .version = encoder->v12 ? NVENC12_SEQ_PAYLOAD_VER : NV_ENC_SEQUENCE_PARAM_PAYLOAD_VER,
        .inBufferSize = sizeof encoder->headers,
        .spsppsBuffer = encoder->headers,
        .outSPSPPSPayloadSize = &size,
    };
    enter();
    NVENCSTATUS status = encoder->fn->nvEncGetSequenceParams(encoder->session, &payload);
    leave();
    if (status != NV_ENC_SUCCESS)
        return -1;
    if (encoder->av1) {
        encoder->header_size = size;
        sets[0] = encoder->headers;
        sizes[0] = (int)size;
        return size > 0 ? 1 : -1;
    }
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
    const NV_ENCODE_API_FUNCTION_LIST *fn = encoder->fn;
    enter();
    /* A single failed invalidation can leave a lost reference usable. Force an IDR in that case. */
    for (int64_t lost = request->confirmed + 1; recover && lost <= encoder->last; lost++)
        recover = fn->nvEncInvalidateRefFrames && fn->nvEncInvalidateRefFrames(encoder->session, (uint64_t)lost) == NV_ENC_SUCCESS;

    if (request->planes[0]) {
        encoder->gpu_pending = 0;
        NV_ENC_LOCK_INPUT_BUFFER input = {
            .version = encoder->v12 ? NVENC12_LOCK_INPUT_VER : NV_ENC_LOCK_INPUT_BUFFER_VER,
            .inputBuffer = encoder->input,
        };
        if (fn->nvEncLockInputBuffer(encoder->session, &input) != NV_ENC_SUCCESS)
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
        fn->nvEncUnlockInputBuffer(encoder->session, encoder->input);
    }

    NV_ENC_INPUT_PTR enc_in = encoder->input;
    uint32_t enc_pitch = encoder->input_pitch;
    NV_ENC_BUFFER_FORMAT enc_fmt = encoder->bit10
        ? (encoder->chroma444 ? NV_ENC_BUFFER_FORMAT_YUV444_10BIT : NV_ENC_BUFFER_FORMAT_YUV420_10BIT)
        : (encoder->chroma444 ? NV_ENC_BUFFER_FORMAT_YUV444 : NV_ENC_BUFFER_FORMAT_IYUV);
    NV_ENC_MAP_INPUT_RESOURCE mapped = {
        .version = encoder->v12 ? NVENC12_MAP_RESOURCE_VER : NV_ENC_MAP_INPUT_RESOURCE_VER,
    };
    int unmap = 0;
    if (encoder->gpu_pending && encoder->gpu_reg) {
        mapped.registeredResource = encoder->gpu_reg;
        if (fn->nvEncMapInputResource(encoder->session, &mapped) != NV_ENC_SUCCESS)
            goto done;
        enc_in = mapped.mappedResource;
        enc_fmt = mapped.mappedBufferFmt;
        enc_pitch = (uint32_t)encoder->gpu_pitch;
        unmap = 1;
    }

    NV_ENC_PIC_PARAMS picture = {
        .version = encoder->v12 ? NVENC12_PIC_PARAMS_VER : NV_ENC_PIC_PARAMS_VER,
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
    NV_ENC_LOCK_BITSTREAM stream = {
        .version = encoder->v12 ? NVENC12_LOCK_BITSTREAM_VER : NV_ENC_LOCK_BITSTREAM_VER,
        .outputBitstream = encoder->output,
    };
    /* Locking the output waits until the frame is encoded. */
    if (fn->nvEncEncodePicture(encoder->session, &picture) != NV_ENC_SUCCESS || fn->nvEncLockBitstream(encoder->session, &stream) != NV_ENC_SUCCESS) {
        if (unmap)
            fn->nvEncUnmapInputResource(encoder->session, mapped.mappedResource);
        goto done;
    }
    if (encoder->av1) {
        int needed = (int)stream.bitstreamSizeInBytes;
        if (encoder->unit.capacity < needed) {
            uint8_t *grown = realloc(encoder->unit.bytes, (size_t)needed);
            if (grown) {
                encoder->unit.bytes = grown;
                encoder->unit.capacity = needed;
            }
        }
        if (encoder->unit.capacity >= needed && needed > 0) {
            memcpy(encoder->unit.bytes, stream.bitstreamBufferPtr, (size_t)needed);
            size = needed;
        }
        *keyframe = stream.pictureType == NV_ENC_PIC_TYPE_IDR || stream.pictureType == NV_ENC_PIC_TYPE_I;
    } else {
        size = nal_length_prefixed(&encoder->unit, stream.bitstreamBufferPtr, stream.bitstreamSizeInBytes, encoder->base.codec);
        *keyframe = stream.pictureType == NV_ENC_PIC_TYPE_IDR;
    }
    *data = encoder->unit.bytes;
    /* Whether the cap decided how good the frame is, this encoder does not say: its quality target is not a
       quantiser to compare with. A quantiser this coarse is far from any target. */
    *flags = stream.frameAvgQP > POOR_QP ? FRAME_POOR : 0;
    *flags |= recover && !*keyframe ? FRAME_RECOVERED : 0;
    if (*keyframe)
        encoder->keyframe = request->id;
    encoder->last = request->id;
    fn->nvEncUnlockBitstream(encoder->session, encoder->output);
    if (unmap)
        fn->nvEncUnmapInputResource(encoder->session, mapped.mappedResource);
done:
    leave();
    return size;
}

static int nvenc_set_rate(struct encoder *base, int kbps, int buffer_kbits, int quality)
{
    struct nvenc *encoder = (struct nvenc *)base;
    NV_ENC_RC_PARAMS before = encoder->config.rcParams;
    set_rate(&encoder->config.rcParams, kbps, buffer_kbits, quality);
    NV_ENC_RECONFIGURE_PARAMS change = {
        .version = encoder->v12 ? NVENC12_RECONFIG_VER : NV_ENC_RECONFIGURE_PARAMS_VER,
        .reInitEncodeParams = encoder->setup,
    };
    enter();
    NVENCSTATUS status = encoder->fn->nvEncReconfigureEncoder(encoder->session, &change);
    leave();
    if (status != NV_ENC_SUCCESS)
        encoder->config.rcParams = before;
    return status == NV_ENC_SUCCESS ? 0 : -1;
}

/* Pictures come in its planes only. */
static const struct encoder_ops nvenc_ops = {
    "nvenc", nvenc_headers, nvenc_encode, nvenc_set_rate, nvenc_close, NULL, NULL, nvenc_import_gpu_picture,
};
