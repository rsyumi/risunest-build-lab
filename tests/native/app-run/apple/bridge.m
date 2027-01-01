// Loaded into an agent build with DYLD_INSERT_LIBRARIES, or as a library of a build for a real phone. WKWebView has no debugging port, so this
// connects to the driver on the loopback interface and does in the app what the driver asks for, one JSON object per line.
#import <Foundation/Foundation.h>
#import <TargetConditionals.h>
#import <WebKit/WebKit.h>
#import <arpa/inet.h>
#import <objc/message.h>
#import <objc/runtime.h>
#import <sys/socket.h>
#if TARGET_OS_IPHONE
#import <UIKit/UIKit.h>
#import <mach/mach.h>
#import <mach/mach_time.h>
#import <os/proc.h>
#import <sys/resource.h>
extern int proc_pid_rusage(int pid, int flavor, rusage_info_t *buffer);
typedef UIView AppView;
#else
#import <AppKit/AppKit.h>
typedef NSView AppView;
#endif

static int connection = -1;
static dispatch_queue_t output;

static void sendObject(NSDictionary *object) {
    NSData *data = [NSJSONSerialization dataWithJSONObject:object options:0 error:nil];
    dispatch_async(output, ^{
        NSMutableData *line = [data mutableCopy];
        [line appendBytes:"\n" length:1];
        const char *bytes = line.bytes;
        size_t left = line.length;
        while (left) {
            ssize_t sent = send(connection, bytes, left, 0);
            if (sent <= 0) return;
            bytes += sent;
            left -= (size_t)sent;
        }
    });
}

static WKWebView *findIn(AppView *view) {
    if ([view isKindOfClass:WKWebView.class]) return (WKWebView *)view;
    for (AppView *child in view.subviews) {
        WKWebView *found = findIn(child);
        if (found) return found;
    }
    return nil;
}

static WKWebView *page(void) {
#if TARGET_OS_IPHONE
    for (UIScene *scene in UIApplication.sharedApplication.connectedScenes) {
        if (![scene isKindOfClass:UIWindowScene.class]) continue;
        for (UIWindow *window in ((UIWindowScene *)scene).windows) {
            WKWebView *found = findIn(window);
            if (found) return found;
        }
    }
#else
    for (NSWindow *window in NSApp.windows) {
        WKWebView *found = findIn(window.contentView);
        if (found) return found;
    }
#endif
    return nil;
}

static NSNumber *processOf(id object, NSString *name) {
    SEL selector = NSSelectorFromString(name);
    if (![object respondsToSelector:selector]) return @0;
    return @(((pid_t(*)(id, SEL))objc_msgSend)(object, selector));
}

#if TARGET_OS_IPHONE
/// The innermost scroll view at a point that has more to show than fits.
static UIScrollView *scrollerAt(UIView *view, CGPoint point) {
    for (UIView *child in view.subviews.reverseObjectEnumerator) {
        UIScrollView *found = scrollerAt(child, [view convertPoint:point toView:child]);
        if (found) return found;
    }
    UIScrollView *scroller = [view isKindOfClass:UIScrollView.class] ? (UIScrollView *)view : nil;
    return [view pointInside:point withEvent:nil] && scroller.contentSize.height > scroller.bounds.size.height + 1 ? scroller : nil;
}

/// What WebKit tells of its own processes. A system without the call gives none.
static NSArray *processesOf(NSString *name) {
    SEL selector = NSSelectorFromString(name);
    if (![WKProcessPool respondsToSelector:selector]) return @[];
    id found = ((id(*)(id, SEL))objc_msgSend)(WKProcessPool.class, selector);
    NSMutableArray *list = [NSMutableArray array];
    for (id process in [found isKindOfClass:NSArray.class] ? found : found ? @[ found ] : @[]) {
        @try {
            double seconds = [[process valueForKey:@"totalUserCPUTime"] doubleValue] + [[process valueForKey:@"totalSystemCPUTime"] doubleValue];
            [list addObject:@{ @"pid" : [process valueForKey:@"pid"], @"now" : [process valueForKey:@"physicalFootprint"], @"cpuMs" : @(seconds * 1000) }];
        } @catch (NSException *error) { NSLog(@"app-run: %@", error); }
    }
    return list;
}

/// The counters of the app, of the processes of WebKit and of the phone. Nobody else may read them on a phone.
static NSDictionary *usageOfAll(void) {
    struct rusage_info_v4 own = {0};
    proc_pid_rusage(getpid(), RUSAGE_INFO_V4, (rusage_info_t *)&own);
    mach_timebase_info_data_t base;
    mach_timebase_info(&base);
    double ms = (double)base.numer / base.denom / 1e6;
    vm_statistics64_data_t pages = {0};
    mach_msg_type_number_t count = HOST_VM_INFO64_COUNT;
    host_statistics64(mach_host_self(), HOST_VM_INFO64, (host_info64_t)&pages, &count);
    return @{
        @"app" : @{ @"pid" : @(getpid()), @"now" : @(own.ri_phys_footprint), @"peak" : @(own.ri_lifetime_max_phys_footprint), @"cpuMs" : @((own.ri_user_time + own.ri_system_time) * ms),
            @"written" : @(own.ri_logical_writes), @"toDisk" : @(own.ri_diskio_byteswritten), @"startedAt" : @(NSDate.date.timeIntervalSince1970 * 1000 - (mach_absolute_time() - own.ri_proc_start_abstime) * ms) },
        @"pages" : processesOf(@"_webContentProcessInfo"), @"rest" : [processesOf(@"_gpuProcessInfo") arrayByAddingObjectsFromArray:processesOf(@"_networkingProcessInfo")],
        @"available" : @(os_proc_available_memory()), @"system" : @(((double)pages.internal_page_count + pages.wire_count + pages.compressor_page_count) * vm_kernel_page_size),
    };
}

static NSString *ownLog(void) {
    NSMutableString *found = [NSMutableString string];
    NSString *home = NSHomeDirectory();
    for (NSString *name in [NSFileManager.defaultManager enumeratorAtPath:home])
        if ([name.lastPathComponent isEqualToString:@"risunest.log"]) [found appendString:[NSString stringWithContentsOfFile:[home stringByAppendingPathComponent:name] encoding:NSUTF8StringEncoding error:nil] ?: @""];
    return found;
}

/// Empties the folder of the app before its own code runs, since a phone keeps it from one start to the next.
static void startAnew(void) {
    if (!getenv("RISUNEST_APP_RUN_FRESH")) return;
    unsetenv("RISUNEST_APP_RUN_FRESH");
    NSFileManager *files = NSFileManager.defaultManager;
    for (NSString *folder in @[ @"Documents", @"Library", @"tmp" ]) {
        NSString *path = [NSHomeDirectory() stringByAppendingPathComponent:folder];
        for (NSString *name in [files contentsOfDirectoryAtPath:path error:nil])
            if (![name isEqualToString:@"Preferences"]) [files removeItemAtPath:[path stringByAppendingPathComponent:name] error:nil];
    }
    [NSUserDefaults.standardUserDefaults removePersistentDomainForName:NSBundle.mainBundle.bundleIdentifier];
}
#endif

@interface AppRunMessages : NSObject <WKScriptMessageHandler>
@end
@implementation AppRunMessages
- (void)userContentController:(WKUserContentController *)controller didReceiveScriptMessage:(WKScriptMessage *)message {
    if ([message.body isKindOfClass:NSString.class]) sendObject(@{ @"event" : message.body });
}
@end

static void perform(NSString *action, NSDictionary *input, void (^done)(id value, NSString *error)) {
#if TARGET_OS_IPHONE
    if ([action isEqualToString:@"usage"]) { done(usageOfAll(), nil); return; }
    if ([action isEqualToString:@"log"]) { done(ownLog(), nil); return; }
#endif
    WKWebView *view = page();
    if (!view) { done(nil, @"no page yet"); return; }
    if ([action isEqualToString:@"evaluate"]) {
        [view callAsyncJavaScript:input[@"source"] arguments:@{} inFrame:nil inContentWorld:WKContentWorld.pageWorld
                completionHandler:^(id value, NSError *error) {
                    done(value, error ? (error.userInfo[@"WKJavaScriptExceptionMessage"] ?: error.localizedDescription) : nil);
                }];
        return;
    }
    if ([action isEqualToString:@"observe"]) {
        static BOOL listening;
        WKUserContentController *content = view.configuration.userContentController;
        if (!listening) [content addScriptMessageHandler:[AppRunMessages new] name:@"appRun"];
        listening = YES;
        [content addUserScript:[[WKUserScript alloc] initWithSource:input[@"source"]
                                                      injectionTime:WKUserScriptInjectionTimeAtDocumentStart forMainFrameOnly:YES]];
        done(@YES, nil);
        return;
    }
    if ([action isEqualToString:@"info"]) {
        done(@{
            @"url" : view.URL.absoluteString ?: @"", @"loading" : @(view.loading),
            @"width" : @(view.bounds.size.width), @"height" : @(view.bounds.size.height),
            @"app" : @(getpid()), @"page" : processOf(view, @"_webProcessIdentifier"), @"gpu" : processOf(view, @"_gpuProcessIdentifier"),
            @"network" : processOf(view.configuration.websiteDataStore, @"_networkProcessIdentifier"),
        }, nil);
        return;
    }
    if ([action isEqualToString:@"reload"]) { [view reload]; done(@YES, nil); return; }
    if ([action isEqualToString:@"screenshot"]) {
        [view takeSnapshotWithConfiguration:nil completionHandler:^(id image, NSError *error) {
            if (!image) { done(nil, error.localizedDescription ?: @"no snapshot"); return; }
#if TARGET_OS_IPHONE
            NSData *png = UIImagePNGRepresentation(image);
#else
            NSData *png = [[NSBitmapImageRep imageRepWithData:[(NSImage *)image TIFFRepresentation]]
                representationUsingType:NSBitmapImageFileTypePNG properties:@{}];
#endif
            done([png base64EncodedStringWithOptions:0], nil);
        }];
        return;
    }
#if TARGET_OS_IPHONE
    if ([action isEqualToString:@"drag"]) {
        UIScrollView *scroller = scrollerAt(view, CGPointMake([input[@"x"] doubleValue], [input[@"y"] doubleValue]));
        if (!scroller) { done(nil, @"nothing to scroll there"); return; }
        double delta = [input[@"deltaY"] doubleValue];
        int steps = MAX(1, (int)ceil(fabs(delta) / 12));
        __block int step = 0;
        CGFloat from = scroller.contentOffset.y;
        // Each step starts from where the list is then, as the content can move it meanwhile.
        [NSTimer scheduledTimerWithTimeInterval:1.0 / 60 repeats:YES block:^(NSTimer *timer) {
            CGFloat least = -scroller.adjustedContentInset.top;
            CGFloat most = MAX(least, scroller.contentSize.height + scroller.adjustedContentInset.bottom - scroller.bounds.size.height);
            CGPoint offset = scroller.contentOffset;
            offset.y = MIN(most, MAX(least, offset.y + delta / steps));
            scroller.contentOffset = offset;
            if (++step < steps) return;
            [timer invalidate];
            done(@{ @"from" : @(from), @"to" : @(offset.y), @"height" : @(scroller.contentSize.height) }, nil);
        }];
        return;
    }
#endif
#if !TARGET_OS_IPHONE
    if ([action isEqualToString:@"frame"]) {
        // The display of a runner can be lower than the window that the checks need.
        Method constrain = class_getInstanceMethod(object_getClass(view.window), @selector(constrainFrameRect:toScreen:));
        method_setImplementation(constrain, imp_implementationWithBlock(^NSRect(id window, NSRect frame, NSScreen *screen) { return frame; }));
        [view.window setFrame:NSMakeRect([input[@"left"] doubleValue], 0, [input[@"width"] doubleValue], [input[@"height"] doubleValue]) display:YES];
        [view.window makeKeyAndOrderFront:nil];
        [NSApp activateIgnoringOtherApps:YES];
        done(NSStringFromSize(NSScreen.mainScreen.frame.size), nil);
        return;
    }
    if ([action isEqualToString:@"wheel"]) {
        CGEventRef event = CGEventCreateScrollWheelEvent(NULL, kCGScrollEventUnitPixel, 1, (int32_t)-[input[@"deltaY"] doubleValue]);
        // An event without a window gives its screen position as the position in the window.
        NSPoint inWindow = [view convertPoint:NSMakePoint([input[@"x"] doubleValue], view.isFlipped ? [input[@"y"] doubleValue]
            : view.bounds.size.height - [input[@"y"] doubleValue]) toView:nil];
        CGEventSetLocation(event, CGPointMake(inWindow.x, NSScreen.screens.firstObject.frame.size.height - inWindow.y));
        [view scrollWheel:[NSEvent eventWithCGEvent:event]];
        CFRelease(event);
        done(@YES, nil);
        return;
    }
    // An input method gives a syllable that grows until it is accepted.
    if ([action isEqualToString:@"compose"]) {
        id<NSTextInputClient> client = (id<NSTextInputClient>)view;
        NSString *text = input[@"text"];
        NSRange here = NSMakeRange(NSNotFound, 0);
        if ([input[@"accepted"] boolValue]) [client insertText:text replacementRange:here];
        else [client setMarkedText:text selectedRange:NSMakeRange(text.length, 0) replacementRange:here];
        done(@YES, nil);
        return;
    }
    // A quit waits in a loop of its own, which must not run inside a block of the main queue.
    NSArray *modes = @[ NSRunLoopCommonModes ];
    if ([action isEqualToString:@"quit"]) { [NSApp performSelector:@selector(terminate:) withObject:nil afterDelay:0 inModes:modes]; done(@YES, nil); return; }
    if ([action isEqualToString:@"panel"]) {
        BOOL open = NO;
        for (NSWindow *window in NSApp.windows) open |= window.visible && [window isKindOfClass:NSSavePanel.class];
        done(@(open), nil);
        return;
    }
#endif
    done(nil, [@"unknown action " stringByAppendingString:action]);
}

/// Answers a request of the page for one bundled file with a file of the driver, so that a trial of it needs no build of the app.
@interface AppRunFiles : NSObject <WKURLSchemeHandler>
@property (strong) id<WKURLSchemeHandler> app;
@property (copy) NSString *prefix, *file;
@end
@implementation AppRunFiles
- (BOOL)takes:(id<WKURLSchemeTask>)task {
    NSURL *url = task.request.URL;
    return [url.lastPathComponent hasPrefix:self.prefix] && [url.pathExtension isEqualToString:self.file.pathExtension];
}
- (void)webView:(WKWebView *)view startURLSchemeTask:(id<WKURLSchemeTask>)task {
    if (![self takes:task]) { [self.app webView:view startURLSchemeTask:task]; return; }
    NSData *data = [NSData dataWithContentsOfFile:self.file];
    [task didReceiveResponse:[[NSHTTPURLResponse alloc] initWithURL:task.request.URL statusCode:data ? 200 : 404 HTTPVersion:@"HTTP/1.1"
        headerFields:@{ @"Content-Type" : @"application/wasm", @"Content-Length" : @(data.length).stringValue }]];
    if (data) [task didReceiveData:data];
    [task didFinish];
    sendObject(@{ @"event" : [NSString stringWithFormat:@"{\"kind\":\"file\",\"name\":\"%@\",\"bytes\":%lu}", task.request.URL.lastPathComponent, (unsigned long)data.length] });
}
- (void)webView:(WKWebView *)view stopURLSchemeTask:(id<WKURLSchemeTask>)task {
    if (![self takes:task]) [self.app webView:view stopURLSchemeTask:task];
}
@end

static void exchangeFile(void) {
    NSArray<NSString *> *parts = [@(getenv("RISUNEST_APP_RUN_FILE") ?: "") componentsSeparatedByString:@"="];
    if (parts.count != 2) return;
    SEL name = @selector(setURLSchemeHandler:forURLScheme:);
    Method method = class_getInstanceMethod(WKWebViewConfiguration.class, name);
    void (*original)(id, SEL, id, NSString *) = (void (*)(id, SEL, id, NSString *))method_getImplementation(method);
    method_setImplementation(method, imp_implementationWithBlock(^(id configuration, id<WKURLSchemeHandler> handler, NSString *scheme) {
        AppRunFiles *files = [AppRunFiles new];
        files.app = handler;
        files.prefix = parts[0];
        files.file = parts[1];
        original(configuration, name, files, scheme);
    }));
}

static void receive(NSData *line) {
    NSDictionary *request = [NSJSONSerialization JSONObjectWithData:line options:0 error:nil];
    if (!request) return;
    dispatch_async(dispatch_get_main_queue(), ^{
        perform(request[@"action"], request, ^(id value, NSString *error) {
            sendObject(error ? @{ @"id" : request[@"id"], @"error" : error } : @{ @"id" : request[@"id"], @"value" : value ?: NSNull.null });
        });
    });
}

__attribute__((constructor)) static void start(void) {
    const char *port = getenv("RISUNEST_APP_RUN_PORT");
    if (!port) return;
    struct sockaddr_in address = { .sin_family = AF_INET, .sin_port = htons((uint16_t)atoi(port)), .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    // A program that the app starts must not connect as well.
    unsetenv("RISUNEST_APP_RUN_PORT");
    unsetenv("DYLD_INSERT_LIBRARIES");
    output = dispatch_queue_create("app-run.output", DISPATCH_QUEUE_SERIAL);
#if TARGET_OS_IPHONE
    startAnew();
#endif
    exchangeFile();
    [NSThread detachNewThreadWithBlock:^{
        connection = socket(AF_INET, SOCK_STREAM, 0);
        int one = 1;
        setsockopt(connection, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof one);
        if (connect(connection, (struct sockaddr *)&address, sizeof address)) { NSLog(@"app-run: no driver"); return; }
        NSMutableData *pending = [NSMutableData data];
        char chunk[65536];
        ssize_t count;
        while ((count = recv(connection, chunk, sizeof chunk, 0)) > 0) {
            @autoreleasepool {
                [pending appendBytes:chunk length:(NSUInteger)count];
                const char *bytes = pending.bytes;
                NSUInteger from = 0;
                const char *end;
                while ((end = memchr(bytes + from, '\n', pending.length - from))) {
                    NSUInteger length = (NSUInteger)(end - bytes) - from;
                    receive([pending subdataWithRange:NSMakeRange(from, length)]);
                    from += length + 1;
                }
                [pending replaceBytesInRange:NSMakeRange(0, from) withBytes:NULL length:0];
            }
        }
    }];
}
