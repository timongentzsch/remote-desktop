/* The picture of one display, through ScreenCaptureKit, for capture.rs. Only the newest new frame is kept;
   frames that say nothing changed are dropped, so a still screen sends nothing. Here too: what sound.m shares of
   ScreenCaptureKit (recording.h), and asking for the permissions that capture and input need, which macOS keeps
   per program. */
#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <dlfcn.h>
#import "recording.h"

/* How long the stream may take to start or stop. */
#define WAIT_SECONDS 5

@implementation Recording
- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error
{
    [self.arrived lock];
    self.stopped = YES;
    [self.arrived signal];
    [self.arrived unlock];
}
@end

@interface Capture : Recording
@property(nonatomic) CVPixelBufferRef latest;
@property(nonatomic) CVPixelBufferRef retained;
@property(nonatomic) uint64_t displayTime;
@property(nonatomic) uint64_t retainedTime;
@property(nonatomic) SCStreamConfiguration *config;
@end

@implementation Capture
- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample ofType:(SCStreamOutputType)type
{
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sample, false);
    if (!attachments || CFArrayGetCount(attachments) == 0)
        return;
    NSDictionary *info = (__bridge NSDictionary *)CFArrayGetValueAtIndex(attachments, 0);
    CVPixelBufferRef picture = CMSampleBufferGetImageBuffer(sample);
    if ([info[SCStreamFrameInfoStatus] integerValue] != SCFrameStatusComplete || !picture)
        return;
    [self.arrived lock];
    CVPixelBufferRelease(self.latest);
    self.latest = CVPixelBufferRetain(picture);
    self.displayTime = [info[SCStreamFrameInfoDisplayTime] unsignedLongLongValue];
    [self.arrived signal];
    [self.arrived unlock];
}
@end

/* The least time between two frames. A tenth less than their distance: one that comes a little early would be left
   out otherwise, which gives 57 frames a second for 60. */
static CMTime frame_limit(int fps)
{
    return CMTimeMake(9, fps * 10);
}

/* Waits for a block that takes a completion handler of one NSError, and returns that error. */
static NSError *wait_for(void (^call)(void (^)(NSError *)))
{
    __block NSError *failed = [NSError errorWithDomain:@"remote-desktop" code:0 userInfo:@{ NSLocalizedDescriptionKey : @"no answer" }];
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    call(^(NSError *error) {
        failed = error;
        dispatch_semaphore_signal(done);
    });
    dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, WAIT_SECONDS * NSEC_PER_SEC));
    return failed;
}

/* Says `what` went wrong in `error`, and NO. */
static BOOL failure(NSString *what, char *error, int error_size)
{
    snprintf(error, error_size, "%s", what.UTF8String);
    return NO;
}

BOOL record(Recording *recording, uint32_t display, SCStreamConfiguration *configuration, BOOL sound, char *error, int error_size)
{
    __block SCShareableContent *content = nil;
    NSError *failed = wait_for(^(void (^done)(NSError *)) {
        /* Only the displays and programs are needed: listing every window as well takes twice as long. */
        [SCShareableContent getShareableContentExcludingDesktopWindows:YES
                                                   onScreenWindowsOnly:YES
                                                     completionHandler:^(SCShareableContent *found, NSError *problem) {
                                                         content = found;
                                                         done(problem);
                                                     }];
    });
    if (failed)
        return failure(failed.localizedDescription, error, error_size);
    SCDisplay *shown = display ? nil : content.displays.firstObject;
    for (SCDisplay *candidate in content.displays)
        if (candidate.displayID == display)
            shown = candidate;
    if (!shown)
        return failure(display ? @"the display is gone" : @"there is no display", error, error_size);
    recording.arrived = [[NSCondition alloc] init];
    SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:shown excludingWindows:@[]];
    for (SCRunningApplication *application in recording.agent ? content.applications : @[])
        if (application.processID == getpid())
            filter = [[SCContentFilter alloc] initWithDisplay:shown excludingApplications:@[ application ] exceptingWindows:@[]];
    recording.stream = [[SCStream alloc] initWithFilter:filter configuration:configuration delegate:recording];
    dispatch_queue_t queue = dispatch_queue_create(NULL, DISPATCH_QUEUE_SERIAL);
    if (@available(macOS 13.0, *))
        if (sound)
            [recording.stream addStreamOutput:recording type:SCStreamOutputTypeAudio sampleHandlerQueue:queue error:&failed];
    if (!failed)
        [recording.stream addStreamOutput:recording type:SCStreamOutputTypeScreen sampleHandlerQueue:queue error:&failed];
    if (!failed)
        failed = wait_for(^(void (^done)(NSError *)) { [recording.stream startCaptureWithCompletionHandler:done]; });
    return failed ? failure(failed.localizedDescription, error, error_size) : YES;
}

void stop_recording(Recording *recording)
{
    wait_for(^(void (^done)(NSError *)) { [recording.stream stopCaptureWithCompletionHandler:done]; });
    recording.stream = nil;
}

/* Starts capturing `display` at `width` x `height` pixels, at most `fps` frames a second, with the pointer if
   `cursor`. */
void *capture_start(uint32_t display, size_t width, size_t height, int fps, int cursor, int agent, char *error,
                    int error_size)
{
    SCStreamConfiguration *configuration = [[SCStreamConfiguration alloc] init];
    configuration.width = width;
    configuration.height = height;
    configuration.pixelFormat = kCVPixelFormatType_32BGRA;
    configuration.minimumFrameInterval = frame_limit(fps > 0 ? fps : 60);
    configuration.queueDepth = 3;
    configuration.showsCursor = cursor;
    Capture *capture = [[Capture alloc] init];
    capture.agent = agent;
    capture.config = configuration;
    return record(capture, display, configuration, NO, error, error_size) ? (__bridge_retained void *)capture : NULL;
}

/* Re-present the last captured IOSurface without restarting SCStream. */
int capture_last(void *handle, void **frame, const uint8_t **pixels, size_t *stride, size_t *width,
                 size_t *height, uint64_t *displayTime)
{
    Capture *capture = (__bridge Capture *)handle;
    CVPixelBufferRef buffer = capture.retained;
    if (!buffer)
        return 0;
    CVPixelBufferRetain(buffer);
    CVPixelBufferLockBaseAddress(buffer, kCVPixelBufferLock_ReadOnly);
    *frame = buffer;
    *pixels = CVPixelBufferGetBaseAddress(buffer);
    *stride = CVPixelBufferGetBytesPerRow(buffer);
    *width = CVPixelBufferGetWidth(buffer);
    *height = CVPixelBufferGetHeight(buffer);
    *displayTime = capture.retainedTime;
    return 1;
}

/* Lockless peek at the last captured CVPixelBufferRef without CPU lock for zero-copy VideoToolbox encode. */
int capture_last_gpu(void *handle, void **frame, size_t *width, size_t *height, uint64_t *displayTime)
{
    Capture *capture = (__bridge Capture *)handle;
    CVPixelBufferRef buffer = capture.retained;
    if (!buffer)
        return 0;
    CVPixelBufferRetain(buffer);
    *frame = buffer;
    *width = CVPixelBufferGetWidth(buffer);
    *height = CVPixelBufferGetHeight(buffer);
    *displayTime = capture.retainedTime;
    return 1;
}

int capture_next_gpu(void *handle, int millis, void **frame, size_t *width, size_t *height, uint64_t *displayTime)
{
    Capture *capture = (__bridge Capture *)handle;
    NSDate *until = [NSDate dateWithTimeIntervalSinceNow:millis / 1000.0];
    [capture.arrived lock];
    while (!capture.latest && !capture.stopped && [capture.arrived waitUntilDate:until])
        ;
    CVPixelBufferRef buffer = capture.latest;
    *displayTime = capture.displayTime;
    capture.latest = NULL;
    BOOL stopped = capture.stopped;
    [capture.arrived unlock];
    if (!buffer)
        return stopped ? -1 : 0;
    CVPixelBufferRelease(capture.retained);
    capture.retained = CVPixelBufferRetain(buffer);
    capture.retainedTime = *displayTime;
    *frame = buffer;
    *width = CVPixelBufferGetWidth(buffer);
    *height = CVPixelBufferGetHeight(buffer);
    return 1;
}

void capture_release_gpu(void *frame)
{
    CVPixelBufferRelease(frame);
}

/* Poll system cursor shape when the seed counter changes (uses SkyLight seed if present, NSCursor bitmap). */
int capture_cursor(int *last_seed, uint8_t *rgba, size_t cap, uint16_t *w, uint16_t *h, uint16_t *hx, uint16_t *hy)
{
    typedef int (*seed_fn)(void);
    static seed_fn get_seed;
    static dispatch_once_t once;
    dispatch_once(&once, ^{ get_seed = (seed_fn)dlsym(RTLD_DEFAULT, "CGSCopyCurrentCursorSeed"); });
    if (!get_seed)
        return 0;
    int seed = get_seed();
    if (seed == *last_seed)
        return 0;
    *last_seed = seed;
    __block int ok = 0;
    void (^grab)(void) = ^{
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
        NSCursor *cur = [NSCursor currentSystemCursor];
#pragma clang diagnostic pop
        if (!cur || !cur.image)
            return;
        NSImage *img = cur.image;
        NSRect rect = NSMakeRect(0, 0, img.size.width, img.size.height);
        CGImageRef cg = [img CGImageForProposedRect:&rect context:nil hints:nil];
        if (!cg)
            return;
        size_t iw = CGImageGetWidth(cg), ih = CGImageGetHeight(cg);
        if (iw == 0 || ih == 0 || iw > 128 || ih > 128 || iw * ih * 4 > cap)
            return;
        memset(rgba, 0, iw * ih * 4);
        CGColorSpaceRef cs = CGColorSpaceCreateDeviceRGB();
        CGContextRef ctx = CGBitmapContextCreate(rgba, iw, ih, 8, iw * 4, cs, kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big);
        CGColorSpaceRelease(cs);
        if (!ctx)
            return;
        CGContextDrawImage(ctx, CGRectMake(0, 0, iw, ih), cg);
        CGContextRelease(ctx);
        double sx = img.size.width > 0 ? (double)iw / img.size.width : 1.0;
        double sy = img.size.height > 0 ? (double)ih / img.size.height : 1.0;
        *w = (uint16_t)iw;
        *h = (uint16_t)ih;
        *hx = (uint16_t)(cur.hotSpot.x * sx);
        *hy = (uint16_t)(cur.hotSpot.y * sy);
        ok = 1;
    };
    if ([NSThread isMainThread]) grab();
    else dispatch_sync(dispatch_get_main_queue(), grab);
    return ok;
}

void capture_update_fps(void *handle, int fps)
{
    Capture *capture = (__bridge Capture *)handle;
    if (!capture.stream || !capture.config || fps <= 0)
        return;
    capture.config.minimumFrameInterval = frame_limit(fps);
    capture.config.queueDepth = 3;
    [capture.stream updateConfiguration:capture.config completionHandler:^(NSError *err) { (void)err; }];
}

/* Waits up to `millis` for a new frame. 1 with it locked for reading as BGRA rows, 0 if none came, -1 if the
   stream stopped. */
int capture_next(void *handle, int millis, void **frame, const uint8_t **pixels, size_t *stride, size_t *width,
                 size_t *height, uint64_t *displayTime)
{
    Capture *capture = (__bridge Capture *)handle;
    NSDate *until = [NSDate dateWithTimeIntervalSinceNow:millis / 1000.0];
    [capture.arrived lock];
    while (!capture.latest && !capture.stopped && [capture.arrived waitUntilDate:until])
        ;
    CVPixelBufferRef buffer = capture.latest;
    *displayTime = capture.displayTime;
    capture.latest = NULL;
    BOOL stopped = capture.stopped;
    [capture.arrived unlock];
    if (!buffer)
        return stopped ? -1 : 0;
    CVPixelBufferRelease(capture.retained);
    capture.retained = CVPixelBufferRetain(buffer);
    capture.retainedTime = *displayTime;
    CVPixelBufferLockBaseAddress(buffer, kCVPixelBufferLock_ReadOnly);
    *frame = buffer;
    *pixels = CVPixelBufferGetBaseAddress(buffer);
    *stride = CVPixelBufferGetBytesPerRow(buffer);
    *width = CVPixelBufferGetWidth(buffer);
    *height = CVPixelBufferGetHeight(buffer);
    return 1;
}

void capture_release(void *frame)
{
    CVPixelBufferUnlockBaseAddress(frame, kCVPixelBufferLock_ReadOnly);
    CVPixelBufferRelease(frame);
}

void capture_stop(void *handle)
{
    Capture *capture = (__bridge_transfer Capture *)handle;
    stop_recording(capture);
    CVPixelBufferRelease(capture.latest);
    CVPixelBufferRelease(capture.retained);
}

/* The display's size in pixels, or 0 x 0 where it is gone. A display that came after this process started has
   no mode to it here, which gives the pixels, and so its size in points stands in for them. */
void display_pixels(uint32_t display, size_t *width, size_t *height)
{
    CGDisplayModeRef mode = CGDisplayCopyDisplayMode(display);
    *width = mode ? CGDisplayModeGetPixelWidth(mode) : CGDisplayPixelsWide(display);
    *height = mode ? CGDisplayModeGetPixelHeight(mode) : CGDisplayPixelsHigh(display);
    CGDisplayModeRelease(mode);
}

/* Asks the user, once, to let this program record the screen and control the Mac. */
void ask_permissions(void)
{
    CGRequestScreenCaptureAccess();
    AXIsProcessTrustedWithOptions((__bridge CFDictionaryRef) @{(__bridge id)kAXTrustedCheckOptionPrompt : @YES});
}

/* Whether it may record the screen, and whether it may control the Mac. */
bool may_record(void)
{
    return CGPreflightScreenCaptureAccess();
}

bool may_control(void)
{
    return AXIsProcessTrusted();
}
