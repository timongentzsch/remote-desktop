/* Hardware H.264 and HEVC encoding on macOS via VideoToolbox (Apple Silicon / Intel).
   Supports zero-copy CVPixelBufferRef (IOSurface) input with Metal GPU BGRA->420f scaling
   and GPU stacked 4:4:4 packing, shared cqp.h BaseFrameQP rate control, and native LTR recovery. */
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#import <VideoToolbox/VideoToolbox.h>
#include <string.h>
#include "cqp.h"
#include "encoder.h"
#include "nal.h"

#define VT_MAX_LTR 4
#define VT_LENGTH_PREFIX 4

/* BT.709 full-range BGRA -> NV12 ('420f') with scaling, plus stacked 4:4:4 packing for twice-height surfaces. */
static NSString *const kBgRaToNv12MSL = @
    "#include <metal_stdlib>\n"
    "using namespace metal;\n"
    "static inline float3 rgb_to_yuv709(float3 rgb) {\n"
    "  float y = clamp(0.2126 * rgb.r + 0.7152 * rgb.g + 0.0722 * rgb.b, 0.0, 1.0);\n"
    "  float u = clamp(-0.114572 * rgb.r - 0.385428 * rgb.g + 0.5 * rgb.b + 0.5, 0.0, 1.0);\n"
    "  float v = clamp(0.5 * rgb.r - 0.454153 * rgb.g - 0.045847 * rgb.b + 0.5, 0.0, 1.0);\n"
    "  return float3(y, u, v);\n"
    "}\n"
    "kernel void bgra_to_420f(\n"
    "  texture2d<float, access::sample> src [[texture(0)]],\n"
    "  texture2d<float, access::write> dstY [[texture(1)]],\n"
    "  texture2d<float, access::write> dstUV [[texture(2)]],\n"
    "  constant uint &stacked [[buffer(0)]],\n"
    "  uint2 gid [[thread_position_in_grid]])\n"
    "{\n"
    "  uint w = dstY.get_width();\n"
    "  uint enc_h = dstY.get_height();\n"
    "  uint h = stacked ? (enc_h / 2) : enc_h;\n"
    "  uint hw = w / 2, hh = h / 2;\n"
    "  if (gid.x >= hw || gid.y >= hh) return;\n"
    "  constexpr sampler s(coord::normalized, filter::linear, address::clamp_to_edge);\n"
    "  float2 inv = float2(1.0 / float(w), 1.0 / float(h));\n"
    "  uint bx = gid.x * 2, by = gid.y * 2;\n"
    "  float3 p00 = rgb_to_yuv709(src.sample(s, (float2(bx, by) + 0.5) * inv).rgb);\n"
    "  float3 p10 = rgb_to_yuv709(src.sample(s, (float2(bx + 1, by) + 0.5) * inv).rgb);\n"
    "  float3 p01 = rgb_to_yuv709(src.sample(s, (float2(bx, by + 1) + 0.5) * inv).rgb);\n"
    "  float3 p11 = rgb_to_yuv709(src.sample(s, (float2(bx + 1, by + 1) + 0.5) * inv).rgb);\n"
    "  dstY.write(float4(p00.x, 0, 0, 1), uint2(bx, by));\n"
    "  dstY.write(float4(p10.x, 0, 0, 1), uint2(bx + 1, by));\n"
    "  dstY.write(float4(p01.x, 0, 0, 1), uint2(bx, by + 1));\n"
    "  dstY.write(float4(p11.x, 0, 0, 1), uint2(bx + 1, by + 1));\n"
    "  if (!stacked) {\n"
    "    float2 uv = (p00.yz + p10.yz + p01.yz + p11.yz) * 0.25;\n"
    "    dstUV.write(float4(uv.x, uv.y, 0, 1), gid);\n"
    "  } else {\n"
    "    dstUV.write(float4(p00.y, p00.z, 0, 1), gid);\n"
    "    dstUV.write(float4(p11.y, p11.z, 0, 1), uint2(gid.x, gid.y + hh));\n"
    "    dstY.write(float4(p10.y, 0, 0, 1), uint2(gid.x, h + gid.y));\n"
    "    dstY.write(float4(p01.y, 0, 0, 1), uint2(hw + gid.x, h + gid.y));\n"
    "    dstY.write(float4(p10.z, 0, 0, 1), uint2(gid.x, h + hh + gid.y));\n"
    "    dstY.write(float4(p01.z, 0, 0, 1), uint2(hw + gid.x, h + hh + gid.y));\n"
    "  }\n"
    "}\n"
    "kernel void bgra_to_p010(\n"
    "  texture2d<float, access::sample> src [[texture(0)]],\n"
    "  texture2d<float, access::write> dstY [[texture(1)]],\n"
    "  texture2d<float, access::write> dstUV [[texture(2)]],\n"
    "  uint2 gid [[thread_position_in_grid]])\n"
    "{\n"
    "  uint w = dstY.get_width(), h = dstY.get_height();\n"
    "  if (gid.x >= w / 2 || gid.y >= h / 2) return;\n"
    "  constexpr sampler s(coord::normalized, filter::linear, address::clamp_to_edge);\n"
    "  float2 inv = float2(1.0 / float(w), 1.0 / float(h));\n"
    "  uint bx = gid.x * 2, by = gid.y * 2;\n"
    "  float3 p00 = rgb_to_yuv709(src.sample(s, (float2(bx, by) + 0.5) * inv).rgb);\n"
    "  float3 p10 = rgb_to_yuv709(src.sample(s, (float2(bx + 1, by) + 0.5) * inv).rgb);\n"
    "  float3 p01 = rgb_to_yuv709(src.sample(s, (float2(bx, by + 1) + 0.5) * inv).rgb);\n"
    "  float3 p11 = rgb_to_yuv709(src.sample(s, (float2(bx + 1, by + 1) + 0.5) * inv).rgb);\n"
    "  dstY.write(float4(p00.x, 0, 0, 1), uint2(bx, by));\n"
    "  dstY.write(float4(p10.x, 0, 0, 1), uint2(bx + 1, by));\n"
    "  dstY.write(float4(p01.x, 0, 0, 1), uint2(bx, by + 1));\n"
    "  dstY.write(float4(p11.x, 0, 0, 1), uint2(bx + 1, by + 1));\n"
    "  float2 uv = (p00.yz + p10.yz + p01.yz + p11.yz) * 0.25;\n"
    "  dstUV.write(float4(uv.x, uv.y, 0, 1), gid);\n"
    "}\n";

struct ltr_entry {
    int64_t id;
    int64_t token;
    int acked;
};

struct vt_encoder {
    struct encoder base;
    VTCompressionSessionRef session;
    CVPixelBufferPoolRef pool;
    CVPixelBufferRef pending_gpu;
    CVPixelBufferRef last_input;
    int pending_stacked;
    int64_t pts_seq;
    int width, height, bit10;
    int supports_base_qp;
    int supports_ltr;
    int first_real_frame;
    int warmed_up;
    struct cqp_state cqp;
    struct ltr_entry ltr[VT_MAX_LTR];
    int ltr_count;
    int64_t last_keyframe;
    struct nal_units unit;
    uint8_t headers[MOST_PARAMETER_SETS][1024];
    int header_sizes[MOST_PARAMETER_SETS];
    int header_count;
    CVMetalTextureCacheRef tex_cache;
    /* Temporary output capture inside synchronous callback. */
    CMSampleBufferRef out_sample;
    OSStatus out_status;
    int out_dropped;
    dispatch_semaphore_t done;
};

static const struct encoder_ops vt_ops;

static void vt_output(void *refcon, void *frame_refcon, OSStatus status, VTEncodeInfoFlags flags, CMSampleBufferRef sample)
{
    (void)frame_refcon;
    struct vt_encoder *enc = (struct vt_encoder *)refcon;
    enc->out_status = status;
    enc->out_dropped = (flags & kVTEncodeInfo_FrameDropped) != 0;
    if (status == noErr && sample) {
        CFRetain(sample);
        enc->out_sample = sample;
    }
    dispatch_semaphore_signal(enc->done);
}

static void vt_extract_headers(struct vt_encoder *enc, CMFormatDescriptionRef fmt)
{
    if (!fmt)
        return;
    int is_hevc = enc->base.codec == CODEC_HEVC;
    size_t count = 0;
    OSStatus st = is_hevc
        ? CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(fmt, 0, NULL, NULL, &count, NULL)
        : CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, 0, NULL, NULL, &count, NULL);
    if (st != noErr || count == 0)
        return;
    int expected = is_hevc ? 3 : 2;
    if ((int)count < expected)
        return;
    enc->header_count = 0;
    for (int i = 0; i < expected; i++) {
        const uint8_t *ptr = NULL;
        size_t size = 0;
        st = is_hevc
            ? CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(fmt, (size_t)i, &ptr, &size, NULL, NULL)
            : CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, (size_t)i, &ptr, &size, NULL, NULL);
        if (st != noErr || !ptr || size == 0 || size > sizeof enc->headers[i]) {
            enc->header_count = 0;
            return;
        }
        memcpy(enc->headers[i], ptr, size);
        enc->header_sizes[i] = (int)size;
        enc->header_count++;
    }
}

static int vt_copy_avcc_filtered(struct vt_encoder *enc, CMBlockBufferRef block)
{
    if (!block)
        return -1;
    size_t total = CMBlockBufferGetDataLength(block);
    if (total == 0)
        return 0;
    char *raw = NULL;
    size_t at_offset = 0;
    uint8_t *tmp = NULL;
    if (CMBlockBufferGetDataPointer(block, 0, &at_offset, NULL, &raw) != noErr || at_offset < total) {
        tmp = malloc(total);
        if (!tmp || CMBlockBufferCopyDataBytes(block, 0, total, tmp) != noErr) {
            free(tmp);
            return -1;
        }
        raw = (char *)tmp;
    }
    if (enc->unit.capacity < (int)total) {
        uint8_t *grown = realloc(enc->unit.bytes, total);
        if (!grown) {
            free(tmp);
            return -1;
        }
        enc->unit.bytes = grown;
        enc->unit.capacity = (int)total;
    }
    int codec = enc->base.codec;
    size_t pos = 0;
    int written = 0;
    while (pos + VT_LENGTH_PREFIX <= total) {
        const uint8_t *p = (const uint8_t *)raw + pos;
        uint32_t len = ((uint32_t)p[0] << 24) | ((uint32_t)p[1] << 16) | ((uint32_t)p[2] << 8) | p[3];
        if (len == 0 || pos + VT_LENGTH_PREFIX + len > total)
            break;
        int t = nal_type(p + VT_LENGTH_PREFIX, codec);
        int skip = codec == CODEC_HEVC
            ? (t == NAL_HEVC_VPS || t == NAL_HEVC_SPS || t == NAL_HEVC_PPS || t == NAL_HEVC_AUD)
            : (t == NAL_SPS || t == NAL_PPS || t == NAL_AUD);
        if (!skip) {
            memcpy(enc->unit.bytes + written, p, VT_LENGTH_PREFIX + len);
            written += VT_LENGTH_PREFIX + (int)len;
        }
        pos += VT_LENGTH_PREFIX + len;
    }
    free(tmp);
    return written;
}

static void vt_apply_abr(struct vt_encoder *enc, int kbps, int buffer_kbits, int quality)
{
    int avg_bps = kbps * 1000;
    VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_AverageBitRate, (__bridge CFNumberRef) @(avg_bps));
    double bytes_limit = (double)(buffer_kbits > 0 ? buffer_kbits : kbps / 5) * 125.0;
    double secs_limit = bytes_limit * 8.0 / (avg_bps > 0 ? (double)avg_bps : 1000000.0);
    if (secs_limit < 0.016)
        secs_limit = 0.016;
    NSArray *limits = @[ @(bytes_limit), @(secs_limit) ];
    VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_DataRateLimits, (__bridge CFArrayRef)limits);
    if (@available(macOS 13.0, *)) {
        VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_MinAllowedFrameQP, (__bridge CFNumberRef) @(quality));
    }
}

static CVPixelBufferRef vt_alloc_buf(struct vt_encoder *enc)
{
    CVPixelBufferRef buf = NULL;
    if (enc->pool)
        CVPixelBufferPoolCreatePixelBuffer(NULL, enc->pool, &buf);
    return buf;
}

static void vt_fill_cpu_planes(CVPixelBufferRef dst, int w, int h, uint8_t *const planes[3])
{
    CVPixelBufferLockBaseAddress(dst, 0);
    uint8_t *dy = CVPixelBufferGetBaseAddressOfPlane(dst, 0);
    size_t sy = CVPixelBufferGetBytesPerRowOfPlane(dst, 0);
    for (int y = 0; y < h; y++)
        memcpy(dy + (size_t)y * sy, planes[0] + (size_t)y * w, (size_t)w);
    uint8_t *duv = CVPixelBufferGetBaseAddressOfPlane(dst, 1);
    size_t suv = CVPixelBufferGetBytesPerRowOfPlane(dst, 1);
    int hw = w / 2, hh = h / 2;
    for (int y = 0; y < hh; y++) {
        uint8_t *row = duv + (size_t)y * suv;
        const uint8_t *u = planes[1] + (size_t)y * hw;
        const uint8_t *v = planes[2] + (size_t)y * hw;
        for (int x = 0; x < hw; x++) {
            row[x * 2] = u[x];
            row[x * 2 + 1] = v[x];
        }
    }
    CVPixelBufferUnlockBaseAddress(dst, 0);
}

static void vt_fill_cpu_planes_p010(CVPixelBufferRef dst, int w, int h, uint8_t *const planes[3])
{
    CVPixelBufferLockBaseAddress(dst, 0);
    uint8_t *dy = CVPixelBufferGetBaseAddressOfPlane(dst, 0);
    size_t sy = CVPixelBufferGetBytesPerRowOfPlane(dst, 0);
    for (int y = 0; y < h; y++) {
        uint16_t *row = (uint16_t *)(dy + (size_t)y * sy);
        const uint8_t *src = planes[0] + (size_t)y * w;
        for (int x = 0; x < w; x++)
            row[x] = (uint16_t)src[x] << 8;
    }
    uint8_t *duv = CVPixelBufferGetBaseAddressOfPlane(dst, 1);
    size_t suv = CVPixelBufferGetBytesPerRowOfPlane(dst, 1);
    int hw = w / 2, hh = h / 2;
    for (int y = 0; y < hh; y++) {
        uint16_t *row = (uint16_t *)(duv + (size_t)y * suv);
        const uint8_t *u = planes[1] + (size_t)y * hw;
        const uint8_t *v = planes[2] + (size_t)y * hw;
        for (int x = 0; x < hw; x++) {
            row[x * 2] = (uint16_t)u[x] << 8;
            row[x * 2 + 1] = (uint16_t)v[x] << 8;
        }
    }
    CVPixelBufferUnlockBaseAddress(dst, 0);
}

/* The Metal pipelines that convert BGRA, for every encoder this process opens: compiling them takes a while. */
static id<MTLDevice> device;
static id<MTLCommandQueue> queue;
static id<MTLComputePipelineState> to_420f, to_p010;

static BOOL convert_ready(void)
{
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        device = MTLCreateSystemDefaultDevice();
        queue = [device newCommandQueue];
        id<MTLLibrary> library = [device newLibraryWithSource:kBgRaToNv12MSL options:nil error:nil];
        id<MTLFunction> narrow = [library newFunctionWithName:@"bgra_to_420f"], wide = [library newFunctionWithName:@"bgra_to_p010"];
        to_420f = narrow ? [device newComputePipelineStateWithFunction:narrow error:nil] : nil;
        to_p010 = wide ? [device newComputePipelineStateWithFunction:wide error:nil] : nil;
    });
    return queue && to_420f && to_p010;
}

static int vt_metal_convert(struct vt_encoder *enc, CVPixelBufferRef src, CVPixelBufferRef dst, int stacked)
{
    id<MTLComputePipelineState> pipe = enc->bit10 ? to_p010 : to_420f;
    if (!pipe || !enc->tex_cache)
        return -1;
    size_t sw = CVPixelBufferGetWidth(src), sh = CVPixelBufferGetHeight(src);
    CVMetalTextureRef ts = NULL, ty = NULL, tuv = NULL;
    MTLPixelFormat fy = enc->bit10 ? MTLPixelFormatR16Unorm : MTLPixelFormatR8Unorm;
    MTLPixelFormat fuv = enc->bit10 ? MTLPixelFormatRG16Unorm : MTLPixelFormatRG8Unorm;
    if (CVMetalTextureCacheCreateTextureFromImage(NULL, enc->tex_cache, src, NULL, MTLPixelFormatBGRA8Unorm, sw, sh, 0, &ts) != kCVReturnSuccess
        || CVMetalTextureCacheCreateTextureFromImage(NULL, enc->tex_cache, dst, NULL, fy, enc->width, enc->height, 0, &ty) != kCVReturnSuccess
        || CVMetalTextureCacheCreateTextureFromImage(NULL, enc->tex_cache, dst, NULL, fuv, enc->width / 2, enc->height / 2, 1, &tuv) != kCVReturnSuccess) {
        if (ts) CFRelease(ts);
        if (ty) CFRelease(ty);
        if (tuv) CFRelease(tuv);
        return -1;
    }
    id<MTLCommandBuffer> cmd = [queue commandBuffer];
    id<MTLComputeCommandEncoder> ce = [cmd computeCommandEncoder];
    [ce setComputePipelineState:pipe];
    [ce setTexture:CVMetalTextureGetTexture(ts) atIndex:0];
    [ce setTexture:CVMetalTextureGetTexture(ty) atIndex:1];
    [ce setTexture:CVMetalTextureGetTexture(tuv) atIndex:2];
    uint32_t stk = (!enc->bit10 && stacked) ? 1 : 0;
    if (!enc->bit10)
        [ce setBytes:&stk length:sizeof stk atIndex:0];
    uint32_t gw = (uint32_t)(enc->width / 2);
    uint32_t gh = (uint32_t)((stk ? enc->height / 2 : enc->height) / 2);
    MTLSize grid = MTLSizeMake(gw, gh, 1);
    MTLSize tg = MTLSizeMake(16, 16, 1);
    [ce dispatchThreads:grid threadsPerThreadgroup:tg];
    [ce endEncoding];
    [cmd commit];
    [cmd waitUntilCompleted];
    CFRelease(ts);
    CFRelease(ty);
    CFRelease(tuv);
    return cmd.status == MTLCommandBufferStatusCompleted ? 0 : -1;
}

static int vt_headers(struct encoder *base, uint8_t **sets, int *sizes)
{
    struct vt_encoder *enc = (struct vt_encoder *)base;
    if (!enc->header_count)
        return -1;
    for (int i = 0; i < enc->header_count; i++) {
        sets[i] = enc->headers[i];
        sizes[i] = enc->header_sizes[i];
    }
    return enc->header_count;
}

static int vt_encode_one(struct vt_encoder *enc, CVPixelBufferRef buf, int64_t id, int idr, int qp, int64_t ltr_ack_token, int64_t ltr_ref_token, int *out_key, int *out_size, int64_t *new_ltr_token)
{
    (void)id;
    NSMutableDictionary *props = [NSMutableDictionary dictionary];
    if (idr)
        props[(__bridge NSString *)kVTEncodeFrameOptionKey_ForceKeyFrame] = @YES;
    if (enc->supports_base_qp) {
        if (@available(macOS 12.0, *)) {
            props[(__bridge NSString *)kVTEncodeFrameOptionKey_BaseFrameQP] = @(qp);
        }
    }
    if (enc->supports_ltr) {
        if (@available(macOS 12.0, *)) {
            if (ltr_ack_token >= 0)
                props[(__bridge NSString *)kVTEncodeFrameOptionKey_AcknowledgedLTRTokens] = @[ @(ltr_ack_token) ];
            if (ltr_ref_token >= 0 && !idr)
                props[(__bridge NSString *)kVTEncodeFrameOptionKey_ForceLTRRefresh] = @(ltr_ref_token);
        }
    }
    enc->out_sample = NULL;
    enc->out_status = noErr;
    enc->out_dropped = 0;
    CMTime pts = CMTimeMake(enc->pts_seq++, enc->base.fps > 0 ? enc->base.fps : 60);
    OSStatus st = VTCompressionSessionEncodeFrame(enc->session, buf, pts, kCMTimeInvalid, (__bridge CFDictionaryRef)props, NULL, NULL);
    if (st != noErr)
        return -1;
    VTCompressionSessionCompleteFrames(enc->session, pts);
    dispatch_semaphore_wait(enc->done, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC));
    CMSampleBufferRef sample = enc->out_sample;
    enc->out_sample = NULL;
    if (enc->out_status != noErr || enc->out_dropped || !sample) {
        if (sample) CFRelease(sample);
        return -1;
    }
    if (!enc->header_count)
        vt_extract_headers(enc, CMSampleBufferGetFormatDescription(sample));
    int key = 0;
    CFArrayRef atts = CMSampleBufferGetSampleAttachmentsArray(sample, false);
    if (atts && CFArrayGetCount(atts) > 0) {
        NSDictionary *info = (__bridge NSDictionary *)CFArrayGetValueAtIndex(atts, 0);
        key = ![info[(__bridge NSString *)kCMSampleAttachmentKey_NotSync] boolValue];
        if (new_ltr_token) {
            *new_ltr_token = -1;
            if (@available(macOS 12.0, *)) {
                NSNumber *tok = info[(__bridge NSString *)kVTSampleAttachmentKey_RequireLTRAcknowledgementToken];
                if (tok)
                    *new_ltr_token = tok.longLongValue;
            }
        }
    }
    int size = vt_copy_avcc_filtered(enc, CMSampleBufferGetDataBuffer(sample));
    CFRelease(sample);
    if (out_key) *out_key = key;
    if (out_size) *out_size = size;
    return size > 0 ? 0 : -1;
}

static int vt_take_gpu_picture(struct encoder *base, const struct gpu_picture *pic)
{
    struct vt_encoder *enc = (struct vt_encoder *)base;
    if (!pic || !pic->handle || !enc->tex_cache)
        return -1;
    if (enc->pending_gpu) {
        CVPixelBufferRelease(enc->pending_gpu);
        enc->pending_gpu = NULL;
    }
    enc->pending_gpu = CVPixelBufferRetain((CVPixelBufferRef)pic->handle);
    enc->pending_stacked = pic->stacked;
    return 0;
}

static int vt_encode(struct encoder *base, const struct encode_request *request, uint8_t **data, int *keyframe, int *flags)
{
    struct vt_encoder *enc = (struct vt_encoder *)base;
    CVPixelBufferRef buf = NULL;
    if (enc->pending_gpu) {
        buf = vt_alloc_buf(enc);
        if (!buf)
            return -1;
        int ok = vt_metal_convert(enc, enc->pending_gpu, buf, enc->pending_stacked) == 0;
        CVPixelBufferRelease(enc->pending_gpu);
        enc->pending_gpu = NULL;
        if (!ok) {
            CVPixelBufferRelease(buf);
            return -1;
        }
        if (enc->last_input)
            CVPixelBufferRelease(enc->last_input);
        enc->last_input = buf;
    } else if (request->planes[0]) {
        buf = vt_alloc_buf(enc);
        if (!buf)
            return -1;
        if (enc->bit10)
            vt_fill_cpu_planes_p010(buf, enc->width, enc->height, request->planes);
        else
            vt_fill_cpu_planes(buf, enc->width, enc->height, request->planes);
        if (enc->last_input)
            CVPixelBufferRelease(enc->last_input);
        enc->last_input = buf;
    } else if (enc->last_input) {
        buf = enc->last_input;
    } else {
        return -1;
    }
    int64_t ack_tok = -1, ref_tok = -1;
    int recover = 0;
    if (enc->supports_ltr && request->confirmed >= enc->last_keyframe) {
        for (int i = enc->ltr_count - 1; i >= 0; i--) {
            if (enc->ltr[i].id <= request->confirmed) {
                ack_tok = enc->ltr[i].token;
                if (request->kind == ENCODE_RECOVER && enc->ltr[i].acked) {
                    ref_tok = enc->ltr[i].token;
                    recover = 1;
                }
                enc->ltr[i].acked = 1;
                break;
            }
        }
    }
    int idr = enc->first_real_frame || request->kind == ENCODE_KEYFRAME || (request->kind == ENCODE_RECOVER && !recover);
    double share = cqp_begin_frame(&enc->cqp, enc->base.fps);
    int qp = cqp_choose_qp(&enc->cqp, share, POOR_QP);
    if (enc->supports_base_qp && !enc->cqp.last_bits && idr) {
        /* VideoToolbox cannot re-encode an oversized IDR in place without advancing its DPB;
           start uncalibrated keyframes conservatively when the startup buffer is tight. */
        double bpp = (enc->cqp.buffer_kbits * 1000.0) / (double)(enc->width * enc->height);
        if (bpp < 3.0) {
            int start_qp = enc->cqp.quality + (bpp < 1.5 ? 14 : 8);
            if (start_qp > qp)
                qp = start_qp < CQP_MOST_QP ? start_qp : CQP_MOST_QP;
        }
    }
    int key = 0, size = -1;
    int64_t new_tok = -1;
    if (vt_encode_one(enc, buf, request->id, idr, qp, ack_tok, ref_tok, &key, &size, &new_tok) < 0)
        return -1;
    if (enc->supports_base_qp)
        cqp_finish_frame(&enc->cqp, qp, size);
    enc->first_real_frame = 0;
    if (key) {
        enc->last_keyframe = request->id;
        enc->ltr_count = 0;
    }
    if (enc->supports_ltr && new_tok >= 0) {
        if (enc->ltr_count == VT_MAX_LTR) {
            memmove(enc->ltr, enc->ltr + 1, (VT_MAX_LTR - 1) * sizeof enc->ltr[0]);
            enc->ltr_count--;
        }
        enc->ltr[enc->ltr_count++] = (struct ltr_entry){ request->id, new_tok, 0 };
    }
    *data = enc->unit.bytes;
    *keyframe = key;
    if (enc->supports_base_qp) {
        *flags = qp > enc->cqp.quality + COARSE_MARGIN ? (FRAME_COARSE | FRAME_HELD_BACK) : 0;
        *flags |= qp > POOR_QP ? FRAME_POOR : 0;
    } else {
        int budget_bytes = enc->cqp.buffer_kbits * 125;
        *flags = budget_bytes > 0 && size > budget_bytes * 9 / 10 ? FRAME_COARSE : 0;
    }
    *flags |= (recover && !key) ? FRAME_RECOVERED : 0;
    return size;
}

static int vt_set_rate(struct encoder *base, int kbps, int buffer_kbits, int quality)
{
    struct vt_encoder *enc = (struct vt_encoder *)base;
    cqp_set_rate(&enc->cqp, kbps, buffer_kbits, quality);
    if (!enc->supports_base_qp)
        vt_apply_abr(enc, kbps, buffer_kbits, quality);
    return 0;
}

static void vt_close(struct encoder *base)
{
    struct vt_encoder *enc = (struct vt_encoder *)base;
    if (enc->session) {
        VTCompressionSessionInvalidate(enc->session);
        CFRelease(enc->session);
    }
    if (enc->pending_gpu)
        CVPixelBufferRelease(enc->pending_gpu);
    if (enc->last_input)
        CVPixelBufferRelease(enc->last_input);
    if (enc->pool)
        CVPixelBufferPoolRelease(enc->pool);
    if (enc->tex_cache)
        CFRelease(enc->tex_cache);
    nal_units_free(&enc->unit);
    enc->done = nil; /* free releases nothing */
    free(enc);
}

struct encoder *videotoolbox_open(const struct encoder_setup *setup)
{
    struct vt_encoder *enc = calloc(1, sizeof *enc);
    if (!enc)
        return NULL;
    enc->base.ops = &vt_ops;
    enc->base.fps = setup->fps > 0 ? setup->fps : 60;
    enc->base.codec = setup->hevc ? CODEC_HEVC : CODEC_H264;
    enc->width = setup->width;
    enc->height = setup->height;
    enc->first_real_frame = 1;
    enc->done = dispatch_semaphore_create(0);
    cqp_init(&enc->cqp, setup->kbps, BUFFER_KBITS(setup->kbps, setup->buffer), setup->quality);

    NSMutableDictionary *spec = [NSMutableDictionary dictionary];
    spec[(__bridge NSString *)kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder] = @YES;
    if (@available(macOS 11.3, *)) {
        spec[(__bridge NSString *)kVTVideoEncoderSpecification_EnableLowLatencyRateControl] = @YES;
    }
    int want10 = setup->hevc && setup->bit10;
    enc->bit10 = want10;
    enc->base.bit10 = want10;
    OSType pixfmt = want10 ? kCVPixelFormatType_420YpCbCr10BiPlanarFullRange : kCVPixelFormatType_420YpCbCr8BiPlanarFullRange;
    NSDictionary *srcAttrs = @{
        (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey : @(pixfmt),
        (__bridge NSString *)kCVPixelBufferWidthKey : @(enc->width),
        (__bridge NSString *)kCVPixelBufferHeightKey : @(enc->height),
        (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey : @{},
        (__bridge NSString *)kCVPixelBufferMetalCompatibilityKey : @YES,
    };
    CMVideoCodecType ctype = enc->base.codec == CODEC_HEVC ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264;
    OSStatus st = VTCompressionSessionCreate(NULL, enc->width, enc->height, ctype, (__bridge CFDictionaryRef)spec,
                                             (__bridge CFDictionaryRef)srcAttrs, NULL, vt_output, enc, &enc->session);
    if ((st != noErr || !enc->session) && want10) {
        /* Fall back cleanly to 8-bit HEVC if hardware lacks 10-bit Main10. */
        want10 = 0;
        enc->bit10 = 0;
        enc->base.bit10 = 0;
        srcAttrs = @{
            (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey : @(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange),
            (__bridge NSString *)kCVPixelBufferWidthKey : @(enc->width),
            (__bridge NSString *)kCVPixelBufferHeightKey : @(enc->height),
            (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey : @{},
            (__bridge NSString *)kCVPixelBufferMetalCompatibilityKey : @YES,
        };
        st = VTCompressionSessionCreate(NULL, enc->width, enc->height, ctype, (__bridge CFDictionaryRef)spec,
                                        (__bridge CFDictionaryRef)srcAttrs, NULL, vt_output, enc, &enc->session);
    }
    if (st != noErr || !enc->session) {
        vt_close(&enc->base);
        return NULL;
    }
    VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
    VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
    VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_MaxFrameDelayCount, (__bridge CFNumberRef) @0);
    VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_MaxKeyFrameInterval, (__bridge CFNumberRef) @0);
    VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_ExpectedFrameRate, (__bridge CFNumberRef) @(enc->base.fps));
    CFStringRef profile = enc->base.codec == CODEC_HEVC
        ? (want10 ? kVTProfileLevel_HEVC_Main10_AutoLevel : kVTProfileLevel_HEVC_Main_AutoLevel)
        : kVTProfileLevel_H264_High_AutoLevel;
    VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_ProfileLevel, profile);
    VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_ColorPrimaries, kCVImageBufferColorPrimaries_ITU_R_709_2);
    VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2);
    if (VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_TransferFunction, kCVImageBufferTransferFunction_sRGB) != noErr) {
        VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_TransferFunction, kCVImageBufferTransferFunction_ITU_R_709_2);
    }

    if (@available(macOS 12.0, *)) {
        CFBooleanRef sup = kCFBooleanFalse;
        if (VTSessionCopyProperty(enc->session, kVTCompressionPropertyKey_SupportsBaseFrameQP, NULL, &sup) == noErr && sup) {
            enc->supports_base_qp = CFBooleanGetValue(sup);
            CFRelease(sup);
        }
        if (VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_EnableLTR, kCFBooleanTrue) == noErr) {
            enc->supports_ltr = 1;
            if (@available(macOS 13.0, *)) {
                VTSessionSetProperty(enc->session, kVTCompressionPropertyKey_ReferenceBufferCount, (__bridge CFNumberRef) @(VT_MAX_LTR));
            }
        }
    }
    if (!enc->supports_base_qp)
        vt_apply_abr(enc, enc->cqp.kbps, enc->cqp.buffer_kbits, enc->cqp.quality);

    if (VTCompressionSessionPrepareToEncodeFrames(enc->session) != noErr
        || CVPixelBufferPoolCreate(NULL, NULL, (__bridge CFDictionaryRef)srcAttrs, &enc->pool) != kCVReturnSuccess) {
        vt_close(&enc->base);
        return NULL;
    }

    /* Setup Metal compute pipeline for zero-copy GPU BGRA -> 420f / stacked 4:4:4. */
    if (convert_ready())
        CVMetalTextureCacheCreate(NULL, NULL, device, NULL, &enc->tex_cache);

    /* Warm up with one frame so CMFormatDescription (SPS/PPS/VPS) is available before real frame 0. */
    CVPixelBufferRef warm = vt_alloc_buf(enc);
    if (warm) {
        CVPixelBufferLockBaseAddress(warm, 0);
        size_t ybytes = CVPixelBufferGetBytesPerRowOfPlane(warm, 0) * enc->height;
        size_t uvbytes = CVPixelBufferGetBytesPerRowOfPlane(warm, 1) * (enc->height / 2);
        memset(CVPixelBufferGetBaseAddressOfPlane(warm, 0), 0, ybytes);
        if (enc->bit10) {
            uint16_t *uv = (uint16_t *)CVPixelBufferGetBaseAddressOfPlane(warm, 1);
            for (size_t i = 0; i < uvbytes / 2; i++)
                uv[i] = 0x8000;
        } else {
            memset(CVPixelBufferGetBaseAddressOfPlane(warm, 1), 128, uvbytes);
        }
        CVPixelBufferUnlockBaseAddress(warm, 0);
        int k = 0, s = 0;
        vt_encode_one(enc, warm, -1, 1, enc->cqp.quality, -1, -1, &k, &s, NULL);
        CVPixelBufferRelease(warm);
    }
    if (!enc->header_count) {
        vt_close(&enc->base);
        return NULL;
    }
    return &enc->base;
}

static const struct encoder_ops vt_ops = {
    "videotoolbox", vt_headers, vt_encode, vt_set_rate, vt_close, NULL, NULL, vt_take_gpu_picture,
};
