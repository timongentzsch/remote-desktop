/* What capture.m and sound.m share of ScreenCaptureKit; capture.m has it. */
#import <ScreenCaptureKit/ScreenCaptureKit.h>

/* A stream of one display, whose output a subclass takes. `arrived` is signalled when output arrives, and when the
   stream stops. */
@interface Recording : NSObject <SCStreamOutput, SCStreamDelegate>
@property(nonatomic, strong) SCStream *stream;
@property(nonatomic, strong) NSCondition *arrived;
@property(nonatomic) BOOL stopped;
/* Whether an agent gets the pictures: they leave out the captions it shows (caption.m). */
@property(nonatomic) BOOL agent;
@end

/* Starts `recording` of display `display`, or of the first where it is 0, with the screen's output and, if
   `sound`, the sound's. NO, with what went wrong in `error`, where it cannot. */
BOOL record(Recording *recording, uint32_t display, SCStreamConfiguration *configuration, BOOL sound, char *error, int error_size);
void stop_recording(Recording *recording);
