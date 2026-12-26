/* What a coding agent says it is doing, as a subtitle at the bottom of the screen it uses. Clicks go through it,
   and the agent's own pictures leave it out (see `record` in capture.m). */
#import <AppKit/AppKit.h>
#import <QuartzCore/QuartzCore.h>

#define FONT_SIZE 22
#define PADDING 14
#define WIDEST 0.7  /* of the screen */
#define RAISED 0.09 /* above its lower edge, clear of the Dock */

static NSPanel *panel;
static NSTextField *label;
static unsigned long latest;

static void make(void)
{
    /* Without a Dock icon, and never in front of the application in use. */
    [NSApplication sharedApplication].activationPolicy = NSApplicationActivationPolicyAccessory;
    panel = [[NSPanel alloc] initWithContentRect:NSZeroRect
                                       styleMask:NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel
                                         backing:NSBackingStoreBuffered
                                           defer:NO];
    panel.level = NSScreenSaverWindowLevel;
    panel.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces | NSWindowCollectionBehaviorStationary |
                               NSWindowCollectionBehaviorFullScreenAuxiliary | NSWindowCollectionBehaviorIgnoresCycle;
    panel.ignoresMouseEvents = YES;
    panel.hidesOnDeactivate = NO;
    panel.opaque = NO;
    panel.backgroundColor = NSColor.clearColor;
    panel.contentView.wantsLayer = YES;
    panel.contentView.layer.backgroundColor = [NSColor colorWithWhite:0 alpha:0.78].CGColor;
    panel.contentView.layer.cornerRadius = PADDING;
    label = [NSTextField wrappingLabelWithString:@""];
    label.font = [NSFont systemFontOfSize:FONT_SIZE weight:NSFontWeightMedium];
    label.textColor = NSColor.whiteColor;
    label.alignment = NSTextAlignmentCenter;
    label.selectable = NO;
    [panel.contentView addSubview:label];
}

/* Shows `words` for `seconds` on `screen`, in place of those before them, and returns once they are there. */
void caption_show(const char *words, double seconds, CGRect screen)
{
    NSString *said = @(words);
    dispatch_sync(dispatch_get_main_queue(), ^{
        if (!panel)
            make();
        label.stringValue = said;
        NSSize size = [label sizeThatFits:NSMakeSize(screen.size.width * WIDEST, screen.size.height)];
        label.frame = NSMakeRect(PADDING, PADDING, ceil(size.width), ceil(size.height));
        NSSize outer = NSInsetRect(label.frame, -PADDING, -PADDING).size;
        /* AppKit counts from the lower left corner of the first screen. */
        double bottom = NSMaxY(NSScreen.screens.firstObject.frame) - CGRectGetMaxY(screen);
        [panel setFrame:NSMakeRect(CGRectGetMidX(screen) - outer.width / 2, bottom + screen.size.height * RAISED,
                                   outer.width, outer.height)
                display:YES];
        [panel orderFrontRegardless];
        [CATransaction flush];
        unsigned long this = ++latest;
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, seconds * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
            if (this == latest)
                [panel orderOut:nil];
        });
    });
}

void caption_hide(void)
{
    dispatch_async(dispatch_get_main_queue(), ^{ [panel orderOut:nil]; });
}
