/* What the Accessibility interface says of the desktop, for an agent: which window has the keyboard, and which
   controls are in it, so that they need not be found in the picture. */
#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>

/* An application that hangs, or a window of thousands of elements, must not hold up the agent's answer. */
#define ANSWER_SECONDS 0.25
#define WALK_SECONDS 1.5
#define DEEPEST 40
/* How deep below a row or a button without a title its text is looked for. */
#define LABEL_DEPTH 4

typedef void (*found)(void *to, const char *role, const char *label, const char *value, double x, double y,
                      bool enabled, bool focused);
typedef struct {
    found tell;
    void *to;
    __unsafe_unretained NSMutableArray *told; /* each element, and what it was called then */
    CFAbsoluteTime end;
    bool complete;
} Walk;

static id attribute(id element, CFStringRef name)
{
    CFTypeRef value = NULL;
    return AXUIElementCopyAttributeValue((__bridge AXUIElementRef)element, name, &value) == kAXErrorSuccess
               ? CFBridgingRelease(value)
               : nil;
}

static NSString *text(id value)
{
    return [value isKindOfClass:NSString.class] && [value length] ? value : nil;
}

static bool frame(id position, id size, CGRect *rect)
{
    return position && size && CFGetTypeID((__bridge CFTypeRef)position) == AXValueGetTypeID() &&
           CFGetTypeID((__bridge CFTypeRef)size) == AXValueGetTypeID() &&
           AXValueGetValue((__bridge AXValueRef)position, kAXValueTypeCGPoint, &rect->origin) &&
           AXValueGetValue((__bridge AXValueRef)size, kAXValueTypeCGSize, &rect->size);
}

static id focused_application(void)
{
    id system = CFBridgingRelease(AXUIElementCreateSystemWide());
    AXUIElementSetMessagingTimeout((__bridge AXUIElementRef)system, ANSWER_SECONDS);
    id application = attribute(system, kAXFocusedApplicationAttribute);
    if (application)
        AXUIElementSetMessagingTimeout((__bridge AXUIElementRef)application, ANSWER_SECONDS);
    return application;
}

/* The window that typing goes to, as "title (application)", and its middle in points. */
bool focused_window(char *name, int name_size, double *x, double *y)
{
    @autoreleasepool {
        id application = focused_application();
        id window = application ? attribute(application, kAXFocusedWindowAttribute) : nil;
        CGRect rect;
        pid_t pid;
        if (!window || !frame(attribute(window, kAXPositionAttribute), attribute(window, kAXSizeAttribute), &rect) ||
            AXUIElementGetPid((__bridge AXUIElementRef)application, &pid) != kAXErrorSuccess)
            return false;
        NSString *title = text(attribute(window, kAXTitleAttribute));
        NSString *program = [NSRunningApplication runningApplicationWithProcessIdentifier:pid].localizedName;
        snprintf(name, name_size, "%s (%s)", title.UTF8String ?: "", program.UTF8String ?: "unknown");
        *x = CGRectGetMidX(rect);
        *y = CGRectGetMidY(rect);
        return true;
    }
}

/* A program may answer with anything. */
static NSArray *list_of(id element, CFStringRef name)
{
    id value = attribute(element, name);
    return [value isKindOfClass:NSArray.class] ? value : nil;
}

/* The texts below `element`, for one that has no title of its own. */
static void gather(id element, int depth, NSMutableArray<NSString *> *texts, CFAbsoluteTime end)
{
    for (id child in list_of(element, kAXChildrenAttribute)) {
        if (texts.count >= 3 || CFAbsoluteTimeGetCurrent() > end)
            return;
        NSString *role = text(attribute(child, kAXRoleAttribute));
        NSString *said = [role isEqual:@"AXStaticText"] ? text(attribute(child, kAXValueAttribute)) : nil;
        if (said)
            [texts addObject:said];
        else if (depth > 1)
            gather(child, depth - 1, texts, end);
    }
}

/* What is asked of every element, in one question: `Place` numbers the answers. */
enum Place { ROLE, SUBROLE, TITLE, DESCRIPTION, VALUE, POSITION, SIZE, ENABLED, FOCUSED, SELECTED, CHILDREN };
static NSArray *values_of(id element)
{
    CFArrayRef names = (__bridge CFArrayRef)@[
        @"AXRole", @"AXSubrole", @"AXTitle", @"AXDescription", @"AXValue", @"AXPosition", @"AXSize", @"AXEnabled",
        @"AXFocused", @"AXSelected", @"AXChildren"
    ];
    CFArrayRef values = NULL;
    AXUIElementCopyMultipleAttributeValues((__bridge AXUIElementRef)element, names, 0, &values);
    return CFBridgingRelease(values);
}

static NSString *label_of(id element, NSString *role, NSArray *values, CFAbsoluteTime end)
{
    NSString *label = text(values[TITLE]) ?: text(values[DESCRIPTION]);
    if (label)
        return label;
    id titled = attribute(element, kAXTitleUIElementAttribute);
    if (titled && (label = text(attribute(titled, kAXValueAttribute)) ?: text(attribute(titled, kAXTitleAttribute))))
        return label;
    if ([role hasPrefix:@"AXText"] || [role isEqual:@"AXComboBox"])
        return text(attribute(element, kAXPlaceholderValueAttribute));
    NSMutableArray *texts = [NSMutableArray array];
    gather(element, LABEL_DEPTH, texts, end);
    if (texts.count)
        return [texts componentsJoinedByString:@" | "];
    /* "close button" and the like, which says more than the plain "button" of one that is none of these. */
    label = text(attribute(element, kAXHelpAttribute));
    return label || !text(values[SUBROLE]) ? label : text(attribute(element, kAXRoleDescriptionAttribute));
}

/* What of a long text is in sight: the rest was scrolled away, and is not on the screen that was granted. */
static NSString *visible_text(id element)
{
    id range = attribute(element, kAXVisibleCharacterRangeAttribute);
    CFTypeRef said = NULL;
    if (!range || AXUIElementCopyParameterizedAttributeValue((__bridge AXUIElementRef)element,
                                                             kAXStringForRangeParameterizedAttribute,
                                                             (__bridge CFTypeRef)range, &said) != kAXErrorSuccess)
        return nil;
    return text(CFBridgingRelease(said));
}

static void visit(id element, CGRect clip, int depth, Walk *walk)
{
    static NSSet *controls, *clipping;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        controls = [NSSet setWithArray:@[ @"AXButton", @"AXCheckBox", @"AXRadioButton", @"AXPopUpButton",
                                          @"AXMenuButton", @"AXTextField", @"AXTextArea", @"AXComboBox", @"AXLink",
                                          @"AXSlider", @"AXIncrementor", @"AXDisclosureTriangle", @"AXColorWell",
                                          @"AXMenuItem", @"AXMenuBarItem", @"AXDockItem" ]];
        clipping = [NSSet setWithArray:@[ @"AXWindow", @"AXSheet", @"AXScrollArea" ]];
    });
    if (depth > DEEPEST || CFAbsoluteTimeGetCurrent() > walk->end) {
        walk->complete = false;
        return;
    }
    NSArray *values = values_of(element);
    NSString *role = text(values[ROLE]);
    if (!role)
        return;
    bool row = [role isEqual:@"AXRow"], control = row || [controls containsObject:role];
    /* A value that is missing comes as an AXValue that holds the error. */
    NSNumber *(^number)(id) = ^NSNumber *(id value) { return [value isKindOfClass:NSNumber.class] ? value : nil; };
    CGRect rect, seen = clip;
    if (frame(values[POSITION], values[SIZE], &rect) && rect.size.width > 0 && rect.size.height > 0) {
        seen = CGRectIntersection(rect, clip);
        /* Scrolled out of sight, with all it holds. */
        if (CGRectIsNull(seen) || seen.size.width < 2 || seen.size.height < 2)
            return;
        if ([clipping containsObject:role])
            clip = seen;
    } else if (control) {
        return;
    }
    if (control) {
        bool secret = [values[SUBROLE] isEqual:@"AXSecureTextField"];
        NSString *label = label_of(element, role, values, walk->end);
        /* What is in a password field is nobody's business. */
        NSString *value = secret                          ? @"hidden"
                          : [role isEqual:@"AXTextArea"] ? visible_text(element)
                                                         : text(values[VALUE]) ?: number(values[VALUE]).stringValue;
        if (!value && number(values[SELECTED]).boolValue)
            value = @"selected";
        NSString *kind = secret ? @"passwordfield" : [role substringFromIndex:2].lowercaseString;
        if (!row || label) {
            [walk->told addObject:@[ element, label ?: @"" ]];
            walk->tell(walk->to, kind.UTF8String, label.UTF8String ?: "", value.UTF8String ?: "", CGRectGetMidX(seen),
                       CGRectGetMidY(seen), !number(values[ENABLED]) || number(values[ENABLED]).boolValue,
                       number(values[FOCUSED]).boolValue);
        }
    }
    /* A closed menu's items have places too, and a button's parts are no controls of their own. */
    if ([role hasPrefix:@"AXMenu"] && [role hasSuffix:@"Item"] && !number(values[SELECTED]).boolValue)
        return;
    if ([role isEqual:@"AXButton"] || [role isEqual:@"AXTextArea"] || [role isEqual:@"AXTextField"])
        return;
    /* A long list tells which of its rows are in sight. */
    NSArray *children = nil;
    if ([role isEqual:@"AXTable"] || [role isEqual:@"AXOutline"])
        children = list_of(element, kAXVisibleRowsAttribute);
    if (!children)
        children = [values[CHILDREN] isKindOfClass:NSArray.class] ? values[CHILDREN] : nil;
    for (id child in children)
        visit(child, clip, depth + 1, walk);
}

static id application_of(pid_t pid)
{
    id application = CFBridgingRelease(AXUIElementCreateApplication(pid));
    AXUIElementSetMessagingTimeout((__bridge AXUIElementRef)application, ANSWER_SECONDS);
    return application;
}

/* Chromium's browsers and Electron's programs tell what is in their pages once they are asked to, a moment later.
   It costs them some work, so those that were asked here are told when it is over. */
#define PAGE_SECONDS 3
static NSMutableDictionary<NSNumber *, NSString *> *awake;

static bool page_told(id element, int depth, CFAbsoluteTime end)
{
    bool page = [attribute(element, kAXRoleAttribute) isEqual:@"AXWebArea"];
    for (id child in list_of(element, kAXChildrenAttribute))
        if (page || (depth < DEEPEST && CFAbsoluteTimeGetCurrent() < end && page_told(child, depth + 1, end)))
            return true;
    return false;
}

/* A page in another Space is not told at all, so there is nothing to wait for. */
static void wake_pages(id application, pid_t pid, id window)
{
    NSURL *bundle = [NSRunningApplication runningApplicationWithProcessIdentifier:pid].bundleURL;
    NSString *class = bundle ? [[NSBundle bundleWithURL:bundle] objectForInfoDictionaryKey:@"NSPrincipalClass"] : nil;
    NSString *way = [class isEqual:@"BrowserCrApplication"] ? @"AXEnhancedUserInterface"
                    : [class isEqual:@"AtomApplication"]    ? @"AXManualAccessibility"
                                                            : nil;
    id on = way ? attribute(application, (__bridge CFStringRef)way) : nil;
    if (!way || ([on isKindOfClass:NSNumber.class] && [on boolValue])) /* a screen reader may have asked too */
        return;
    /* Chromium does it and still answers that it does not know how. */
    AXUIElementSetAttributeValue((__bridge AXUIElementRef)application, (__bridge CFStringRef)way, kCFBooleanTrue);
    @synchronized(NSWorkspace.class) {
        awake = awake ?: [NSMutableDictionary dictionary];
        awake[@(pid)] = way;
    }
    CFAbsoluteTime end = CFAbsoluteTimeGetCurrent() + PAGE_SECONDS;
    bool here = [list_of(application, kAXWindowsAttribute) containsObject:window];
    while (here && CFAbsoluteTimeGetCurrent() < end && !page_told(window, 0, end))
        usleep(100000);
}

void let_pages_sleep(void)
{
    @autoreleasepool {
        @synchronized(NSWorkspace.class) {
            for (NSNumber *pid in awake)
                AXUIElementSetAttributeValue((__bridge AXUIElementRef)application_of(pid.intValue),
                                             (__bridge CFStringRef)awake[pid], kCFBooleanFalse);
            [awake removeAllObjects];
        }
    }
}

static NSArray *window_list(CGWindowListOption which)
{
    return CFBridgingRelease(CGWindowListCopyWindowInfo(which | kCGWindowListExcludeDesktopElements, kCGNullWindowID));
}

/* The windows whose program or title has `name` in it, in other Spaces too as far as macOS tells of them.
   If there are none, tells of the programs. */
static bool visit_named(NSString *name, CGRect screen, Walk *walk)
{
    NSMutableOrderedSet<NSNumber *> *owners = [NSMutableOrderedSet orderedSet];
    for (NSDictionary *window in window_list(kCGWindowListOptionAll))
        if ([window[(id)kCGWindowLayer] intValue] == kCGNormalWindowLevel)
            [owners addObject:window[(id)kCGWindowOwnerPID]];
    NSMutableArray<NSString *> *programs = [NSMutableArray array];
    bool any = false;
    for (NSNumber *owner in owners) {
        NSRunningApplication *running =
            [NSRunningApplication runningApplicationWithProcessIdentifier:owner.intValue];
        if (!running || running.activationPolicy != NSApplicationActivationPolicyRegular)
            continue;
        NSString *program = running.localizedName ?: @"";
        id application = application_of(owner.intValue);
        NSMutableArray *windows = [NSMutableArray array];
        /* Of those in another Space only the main one is told. */
        NSMutableOrderedSet *all = [NSMutableOrderedSet orderedSet];
        [all addObjectsFromArray:list_of(application, kAXWindowsAttribute) ?: @[]];
        id main = attribute(application, kAXMainWindowAttribute);
        if (main)
            [all addObject:main];
        for (id window in all) {
            id hidden = attribute(window, kAXMinimizedAttribute);
            CGRect rect;
            if (([hidden isKindOfClass:NSNumber.class] && [hidden boolValue]) ||
                !frame(attribute(window, kAXPositionAttribute), attribute(window, kAXSizeAttribute), &rect) ||
                !CGRectIntersectsRect(rect, screen))
                continue;
            if (programs.lastObject != program)
                [programs addObject:program];
            if ([program localizedCaseInsensitiveContainsString:name] ||
                [text(attribute(window, kAXTitleAttribute)) localizedCaseInsensitiveContainsString:name])
                [windows addObject:window];
        }
        if (!windows.count)
            continue;
        any = true;
        wake_pages(application, owner.intValue, windows.firstObject);
        walk->end = CFAbsoluteTimeGetCurrent() + WALK_SECONDS;
        for (id window in windows)
            visit(window, screen, 0, walk);
    }
    if (!any)
        for (NSString *program in programs)
            walk->tell(walk->to, "program", program.UTF8String, "", 0, 0, true, false);
    return any;
}

/* The window that has the keyboard, the menu bar with a menu that is open, and the system's own dialogs, such as
   those that ask for a permission. */
static void visit_focused(CGRect screen, Walk *walk)
{
    id application = focused_application();
    pid_t focused = 0;
    if (application)
        AXUIElementGetPid((__bridge AXUIElementRef)application, &focused);
    for (NSDictionary *asking in window_list(kCGWindowListOptionOnScreenOnly)) {
        pid_t pid = [asking[(id)kCGWindowOwnerPID] intValue];
        CGRect dialog, rect;
        if ([asking[(id)kCGWindowLayer] intValue] != kCGModalPanelWindowLevel || pid == focused ||
            !CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)asking[(id)kCGWindowBounds], &dialog))
            continue;
        /* Its program's other windows may be behind others. */
        for (id window in list_of(application_of(pid), kAXWindowsAttribute))
            if (frame(attribute(window, kAXPositionAttribute), attribute(window, kAXSizeAttribute), &rect) &&
                CGRectContainsRect(CGRectInset(dialog, -1, -1), rect))
                visit(window, screen, 0, walk);
    }
    if (!application)
        return;
    id window = attribute(application, kAXFocusedWindowAttribute);
    if (window) {
        wake_pages(application, focused, window);
        walk->end = CFAbsoluteTimeGetCurrent() + WALK_SECONDS;
        visit(window, screen, 0, walk);
    }
    id bar = attribute(application, kAXMenuBarAttribute);
    if (bar)
        visit(bar, screen, 0, walk);
}

/* Tells of every control in sight on `screen`: around the keyboard's window, or in the windows that `named` names.
   `complete` is false where the time ran out before all were seen. Returns what `use_element` takes, to be released
   by `forget_elements`, or NULL if no window is called that. */
void *elements(CGRect screen, const char *named, found tell, void *to, bool *complete)
{
    @autoreleasepool {
        NSMutableArray *told = [NSMutableArray array];
        Walk walk = { tell, to, told, CFAbsoluteTimeGetCurrent() + WALK_SECONDS, true };
        if (!named)
            visit_focused(screen, &walk);
        else if (!visit_named(@(named), screen, &walk))
            return NULL;
        *complete = walk.complete;
        return (__bridge_retained void *)told;
    }
}

void forget_elements(void *listed)
{
    CFRelease(listed);
}

/* Why a control could not be used, as agent.rs reads it. */
enum { USED, GONE, DISABLED, NO_TEXT, NO_PRESS, UNCERTAIN };

/* Presses the control at `index` of `listed`, selects it where it is a row, or replaces its text with `value` if there
   is one: without the pointer or the keyboard. It has to be on the screen still. */
int use_element(void *listed, size_t index, const char *value, CGRect screen)
{
    @autoreleasepool {
        NSArray *told = ((__bridge NSArray *)listed)[index];
        AXUIElementRef target = (__bridge AXUIElementRef)told[0];
        AXUIElementSetMessagingTimeout(target, ANSWER_SECONDS);
        /* Lists use their rows again for other things as they scroll. */
        NSArray *values = values_of(told[0]);
        NSString *role = text(values[ROLE]);
        NSString *now = role ? label_of(told[0], role, values, CFAbsoluteTimeGetCurrent() + ANSWER_SECONDS) : nil;
        CGRect rect;
        if (!role || ![now ?: @"" isEqual:told[1]] || !frame(values[POSITION], values[SIZE], &rect) ||
            !CGRectIntersectsRect(screen, rect)) /* a long text reaches far beyond it */
            return GONE;
        if ([values[ENABLED] isKindOfClass:NSNumber.class] && ![values[ENABLED] boolValue])
            return DISABLED;
        AXError error;
        if (value)
            error = AXUIElementSetAttributeValue(target, kAXValueAttribute, (__bridge CFStringRef)@(value));
        else if ([role isEqual:@"AXRow"])
            error = AXUIElementSetAttributeValue(target, kAXSelectedAttribute, kCFBooleanTrue);
        else
            error = AXUIElementPerformAction(target, kAXPressAction);
        /* One that opens a dialog may only answer once that is closed. */
        if (error == kAXErrorCannotComplete)
            return UNCERTAIN;
        return error == kAXErrorSuccess ? USED : value ? NO_TEXT : NO_PRESS;
    }
}
