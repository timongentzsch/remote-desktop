/* The Mac's clipboard, for clipboard.rs: its files, text or image, and how many times it changed. */
#import <AppKit/AppKit.h>

long pasteboard_changes(void)
{
    return [NSPasteboard generalPasteboard].changeCount;
}

/* Copies the clipboard's text as UTF-8 into `out`, or else its image as PNG, and says which in `image`. Returns its
   length, or -1 where there is neither or it does not fit in `capacity` bytes. Screenshots come as TIFF only. */
long pasteboard_read(char *out, long capacity, int *image)
{
    NSPasteboard *board = [NSPasteboard generalPasteboard];
    NSData *bytes = [[board stringForType:NSPasteboardTypeString] dataUsingEncoding:NSUTF8StringEncoding];
    *image = !bytes;
    if (!bytes)
        bytes = [board dataForType:NSPasteboardTypePNG];
    if (!bytes) {
        NSData *tiff = [board dataForType:NSPasteboardTypeTIFF];
        bytes = tiff ? [[NSBitmapImageRep imageRepWithData:tiff] representationUsingType:NSBitmapImageFileTypePNG
                                                                              properties:@{}]
                     : nil;
    }
    if (!bytes || (long)bytes.length > capacity)
        return -1;
    memcpy(out, bytes.bytes, bytes.length);
    return (long)bytes.length;
}

/* Copies the paths of the files on the clipboard into `out` as UTF-8, one a line. Returns their length, or -1
   where there are none or they do not fit in `capacity` bytes. */
long pasteboard_read_files(char *out, long capacity)
{
    NSArray<NSURL *> *urls = [[NSPasteboard generalPasteboard] readObjectsForClasses:@[ [NSURL class] ]
                                                                             options:@{NSPasteboardURLReadingFileURLsOnlyKey : @YES}];
    if (urls.count == 0)
        return -1;
    NSMutableArray<NSString *> *paths = [NSMutableArray array];
    for (NSURL *url in urls)
        [paths addObject:url.path];
    NSData *bytes = [[paths componentsJoinedByString:@"\n"] dataUsingEncoding:NSUTF8StringEncoding];
    if ((long)bytes.length > capacity)
        return -1;
    memcpy(out, bytes.bytes, bytes.length);
    return (long)bytes.length;
}

/* Puts files on the clipboard, given as UTF-8 paths, one a line, as Finder does when it copies them. */
void pasteboard_write_files(const char *paths, long length)
{
    NSString *all = [[NSString alloc] initWithBytes:paths length:length encoding:NSUTF8StringEncoding];
    NSMutableArray<NSURL *> *urls = [NSMutableArray array];
    for (NSString *path in [all componentsSeparatedByString:@"\n"])
        if (path.length)
            [urls addObject:[NSURL fileURLWithPath:path]];
    NSPasteboard *board = [NSPasteboard generalPasteboard];
    [board clearContents];
    [board writeObjects:urls];
}

/* Puts text, or a PNG image, on the clipboard. An image goes as TIFF too, which older programs paste. */
void pasteboard_write(const char *bytes, long length, int image)
{
    NSPasteboard *board = [NSPasteboard generalPasteboard];
    if (image) {
        NSData *png = [NSData dataWithBytes:bytes length:length];
        NSBitmapImageRep *picture = [NSBitmapImageRep imageRepWithData:png];
        if (!picture)
            return;
        [board clearContents];
        [board setData:png forType:NSPasteboardTypePNG];
        [board setData:[picture TIFFRepresentation] forType:NSPasteboardTypeTIFF];
        return;
    }
    NSString *string = [[NSString alloc] initWithBytes:bytes length:length encoding:NSUTF8StringEncoding];
    if (!string)
        return;
    [board clearContents];
    [board setString:string forType:NSPasteboardTypeString];
}
