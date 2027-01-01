// Runs the driver of the app checks on the phone itself. Nothing outside reaches a phone of a test farm, so this test runner evaluates `driver.js` of `bundle.mjs`
// for each task of `plan.json`, serves its sockets on the loopback interface and starts and ends the app. What the driver writes lands in Documents/results of the runner.
#import <CommonCrypto/CommonDigest.h>
#import <JavaScriptCore/JavaScriptCore.h>
#import <UIKit/UIKit.h>
#import <XCTest/XCTest.h>
#import <arpa/inet.h>
#import <netinet/tcp.h>
#import <objc/runtime.h>
#import <os/log.h>
#import <sys/socket.h>

static NSString *results(void) { return [NSHomeDirectory() stringByAppendingPathComponent:@"Documents/results"]; }

static void note(NSString *text) {
    static NSFileHandle *file;
    static dispatch_queue_t queue;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        queue = dispatch_queue_create("device.log", DISPATCH_QUEUE_SERIAL);
        NSString *path = [results() stringByAppendingPathComponent:@"driver.log"];
        [NSFileManager.defaultManager createFileAtPath:path contents:nil attributes:nil];
        file = [NSFileHandle fileHandleForWritingAtPath:path];
    });
    NSString *at = [NSISO8601DateFormatter stringFromDate:NSDate.date timeZone:[NSTimeZone timeZoneWithName:@"UTC"] formatOptions:NSISO8601DateFormatWithInternetDateTime];
    dispatch_async(queue, ^{
        [file writeData:[[NSString stringWithFormat:@"%@ %@\n", at, text] dataUsingEncoding:NSUTF8StringEncoding]];
        // The log of the system cuts a longer line.
        for (NSUInteger from = 0; from < MIN(text.length, 4000); from += 700)
            os_log(OS_LOG_DEFAULT, "APPRUN %{public}@", [text substringWithRange:NSMakeRange(from, MIN(700, text.length - from))]);
    });
}

/// One thread for the script engine, which takes one job after another.
@interface Worker : NSObject
@end
@implementation Worker {
    NSCondition *_changed;
    NSMutableArray *_jobs;
}
- (instancetype)init {
    self = [super init];
    _changed = [NSCondition new];
    _jobs = [NSMutableArray array];
    NSThread *thread = [[NSThread alloc] initWithBlock:^{
        for (;;) {
            [self->_changed lock];
            while (!self->_jobs.count) [self->_changed wait];
            dispatch_block_t job = self->_jobs.firstObject;
            [self->_jobs removeObjectAtIndex:0];
            [self->_changed unlock];
            @autoreleasepool { job(); }
        }
    }];
    thread.stackSize = 16 << 20;
    thread.qualityOfService = NSQualityOfServiceUserInitiated;
    [thread start];
    return self;
}
- (void)run:(dispatch_block_t)job {
    [_changed lock];
    [_jobs addObject:job];
    [_changed signal];
    [_changed unlock];
}
@end

/// A connection from the app: lines of the bridge, or requests to the provider.
@interface Peer : NSObject
@property int socket, server, number;
@property BOOL requests;
@property (strong) dispatch_queue_t output;
@end
@implementation Peer
@end

@interface DeviceTests : XCTestCase
@end

@implementation DeviceTests {
    Worker *_worker;
    JSContext *_context;
    NSMutableArray *_appJobs;
    NSMutableDictionary<NSNumber *, NSNumber *> *_servers;
    NSMutableDictionary<NSNumber *, Peer *> *_peers;
    NSMutableDictionary<NSString *, XCUIApplication *> *_apps;
    dispatch_queue_t _timers;
    int _numbers;
    BOOL _taskDone;
    int _code;
}

- (void)recordIssue:(XCTIssue *)issue {
    note([@"issue: " stringByAppendingString:issue.compactDescription]);
    [super recordIssue:issue];
}

- (void)fire:(NSString *)name with:(NSArray *)values { [_worker run:^{ [self->_context[name] callWithArguments:values]; }]; }

#pragma mark Sockets

- (NSArray *)listen:(NSString *)kind {
    int socketOf = socket(AF_INET, SOCK_STREAM, 0), number = ++_numbers;
    struct sockaddr_in address = { .sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    socklen_t size = sizeof address;
    if (bind(socketOf, (struct sockaddr *)&address, size) || listen(socketOf, 16) || getsockname(socketOf, (struct sockaddr *)&address, &size)) { note(@"no server"); return @[ @0, @0 ]; }
    @synchronized (_servers) { _servers[@(number)] = @(socketOf); }
    BOOL requests = [kind isEqualToString:@"http"];
    [NSThread detachNewThreadWithBlock:^{
        int accepted;
        while ((accepted = accept(socketOf, NULL, NULL)) >= 0) {
            int one = 1;
            setsockopt(accepted, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof one);
            setsockopt(accepted, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one);
            Peer *peer = [Peer new];
            peer.socket = accepted;
            peer.server = number;
            peer.requests = requests;
            peer.output = dispatch_queue_create("device.peer", DISPATCH_QUEUE_SERIAL);
            @synchronized (self->_peers) { peer.number = ++self->_numbers; self->_peers[@(peer.number)] = peer; }
            [self fire:@"__socket" with:@[ @"open", @(number), @(peer.number) ]];
            [NSThread detachNewThreadWithBlock:^{ [self read:peer]; }];
        }
    }];
    return @[ @(number), @(ntohs(address.sin_port)) ];
}

- (void)unlisten:(int)number {
    @synchronized (_servers) {
        NSNumber *found = _servers[@(number)];
        if (found) { shutdown(found.intValue, SHUT_RDWR); close(found.intValue); }
        [_servers removeObjectForKey:@(number)];
    }
}

- (Peer *)peer:(int)number { @synchronized (_peers) { return _peers[@(number)]; } }

- (void)read:(Peer *)peer {
    NSMutableData *pending = [NSMutableData data];
    NSUInteger looked = 0;
    char *chunk = malloc(1 << 18);
    ssize_t count;
    while ((count = recv(peer.socket, chunk, 1 << 18, 0)) > 0) {
        @autoreleasepool {
            [pending appendBytes:chunk length:(NSUInteger)count];
            if (peer.requests) { while ([self request:pending of:peer]) {} continue; }
            const char *bytes = pending.bytes, *end = NULL;
            for (NSUInteger at = pending.length; at > looked; at--) if (bytes[at - 1] == '\n') { end = bytes + at; break; }
            looked = pending.length;
            if (!end) continue;
            NSUInteger length = (NSUInteger)(end - bytes);
            NSString *lines = [[NSString alloc] initWithBytes:bytes length:length encoding:NSUTF8StringEncoding];
            [pending replaceBytesInRange:NSMakeRange(0, length) withBytes:NULL length:0];
            looked = pending.length;
            [self fire:@"__socket" with:@[ @"lines", @(peer.server), @(peer.number), lines ?: @"", @(length) ]];
        }
    }
    free(chunk);
    @synchronized (_peers) { [_peers removeObjectForKey:@(peer.number)]; }
    // What is still to be written has gone before this.
    dispatch_async(peer.output, ^{ close(peer.socket); });
    [self fire:@"__socket" with:@[ @"closed", @(peer.server), @(peer.number) ]];
}

/// Takes one whole request from the start of the data.
- (BOOL)request:(NSMutableData *)data of:(Peer *)peer {
    NSRange end = [data rangeOfData:[NSData dataWithBytes:"\r\n\r\n" length:4] options:0 range:NSMakeRange(0, data.length)];
    if (end.location == NSNotFound) return NO;
    NSArray<NSString *> *lines = [[[NSString alloc] initWithData:[data subdataWithRange:NSMakeRange(0, end.location)] encoding:NSISOLatin1StringEncoding] componentsSeparatedByString:@"\r\n"];
    NSArray<NSString *> *first = [lines[0] componentsSeparatedByString:@" "];
    NSMutableDictionary *headers = [NSMutableDictionary dictionary];
    for (NSUInteger index = 1; index < lines.count; index++) {
        NSRange colon = [lines[index] rangeOfString:@":"];
        if (colon.location != NSNotFound) headers[[lines[index] substringToIndex:colon.location].lowercaseString] =
            [[lines[index] substringFromIndex:colon.location + 1] stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceCharacterSet];
    }
    NSUInteger at = NSMaxRange(end);
    NSMutableData *body = [NSMutableData data];
    if ([headers[@"transfer-encoding"] containsString:@"chunked"]) {
        const char *bytes = data.bytes;
        for (;;) {
            NSRange line = [data rangeOfData:[NSData dataWithBytes:"\r\n" length:2] options:0 range:NSMakeRange(at, data.length - at)];
            if (line.location == NSNotFound) return NO;
            NSUInteger size = strtoul(bytes + at, NULL, 16);
            at = NSMaxRange(line);
            if (data.length < at + size + 2) return NO;
            [body appendBytes:bytes + at length:size];
            at += size + 2;
            if (!size) break;
        }
    } else {
        NSUInteger size = (NSUInteger)[headers[@"content-length"] longLongValue];
        if (data.length < at + size) {
            if ([headers[@"expect"] isEqualToString:@"100-continue"]) dispatch_async(peer.output, ^{ send(peer.socket, "HTTP/1.1 100 Continue\r\n\r\n", 25, 0); });
            return NO;
        }
        [body appendData:[data subdataWithRange:NSMakeRange(at, size)]];
        at += size;
    }
    [data replaceBytesInRange:NSMakeRange(0, at) withBytes:NULL length:0];
    NSData *request = [NSJSONSerialization dataWithJSONObject:@{ @"method" : first[0], @"url" : first.count > 1 ? first[1] : @"/", @"headers" : headers, @"length" : @(body.length) } options:0 error:nil];
    NSString *text = [[NSString alloc] initWithData:body encoding:NSUTF8StringEncoding] ?: [[NSString alloc] initWithData:body encoding:NSISOLatin1StringEncoding];
    [self fire:@"__socket" with:@[ @"request", @(peer.server), @(peer.number), text, [[NSString alloc] initWithData:request encoding:NSUTF8StringEncoding] ]];
    return YES;
}

- (void)send:(NSString *)text as:(NSString *)mode to:(int)number {
    Peer *peer = [self peer:number];
    if (!peer) return;
    dispatch_async(peer.output, ^{
        NSData *data = [text dataUsingEncoding:NSUTF8StringEncoding];
        NSMutableData *all = [NSMutableData data];
        if ([mode isEqualToString:@"chunk"]) [all appendData:[[NSString stringWithFormat:@"%lx\r\n", (unsigned long)data.length] dataUsingEncoding:NSASCIIStringEncoding]];
        [all appendData:data];
        if ([mode isEqualToString:@"chunk"]) [all appendBytes:"\r\n" length:2];
        if ([mode isEqualToString:@"last"]) [all appendBytes:"0\r\n\r\n" length:5];
        const char *bytes = all.bytes;
        size_t left = all.length;
        while (left) {
            ssize_t sent = send(peer.socket, bytes, left, 0);
            if (sent <= 0) return;
            bytes += sent;
            left -= (size_t)sent;
        }
    });
}

#pragma mark The app

- (void)app:(NSString *)action of:(NSString *)identifier with:(NSString *)variables {
    @synchronized (_appJobs) {
        [_appJobs addObject:^{
            XCUIApplication *app = self->_apps[identifier] ?: (self->_apps[identifier] = [[XCUIApplication alloc] initWithBundleIdentifier:identifier]);
            NSDate *from = NSDate.date;
            if ([action isEqualToString:@"launch"]) {
                app.launchEnvironment = [NSJSONSerialization JSONObjectWithData:[variables dataUsingEncoding:NSUTF8StringEncoding] options:0 error:nil];
                [app launch];
            } else if ([action isEqualToString:@"terminate"]) [app terminate];
            else if ([action isEqualToString:@"home"]) [XCUIDevice.sharedDevice pressButton:XCUIDeviceButtonHome];
            else if ([action isEqualToString:@"activate"]) [app activate];
            note([NSString stringWithFormat:@"app %@ %@: %.1f s, state %ld", action, identifier, -from.timeIntervalSinceNow, (long)app.state]);
        }];
    }
}

/// The page can move all the time, and a wait for its rest would hold up every start.
static void waitForNothing(void) {
    Class process = NSClassFromString(@"XCUIApplicationProcess");
    for (NSString *name in @[ @"waitForQuiescenceIncludingAnimationsIdle:", @"waitForQuiescenceIncludingAnimationsIdle:isPreEvent:" ]) {
        Method method = class_getInstanceMethod(process, NSSelectorFromString(name));
        if (method) method_setImplementation(method, imp_implementationWithBlock(^(id app, BOOL animations, BOOL before) {}));
    }
}

#pragma mark Tasks

- (JSContext *)contextFor:(NSArray *)task {
    JSContext *context = [JSContext new];
    context.exceptionHandler = ^(JSContext *at, JSValue *error) { note([NSString stringWithFormat:@"script: %@ %@", error, error[@"stack"]]); at.exception = error; };
    __weak DeviceTests *weak = self;
    NSFileManager *files = NSFileManager.defaultManager;
    context[@"native"] = @{
        @"task" : task,
        @"log" : ^(NSString *text) { note(text); },
        @"now" : ^{ return NSProcessInfo.processInfo.systemUptime * 1000; },
        @"timer" : ^(int number, double ms) {
            DeviceTests *tests = weak;
            dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(ms * NSEC_PER_MSEC)), tests->_timers, ^{ if (tests->_context == context) [tests fire:@"__fire" with:@[ @(number) ]]; });
        },
        @"listen" : ^(NSString *kind) { return [weak listen:kind]; },
        @"unlisten" : ^(int number) { [weak unlisten:number]; },
        @"send" : ^(int number, NSString *text, NSString *mode) { [weak send:text as:mode to:number]; },
        @"close" : ^(int number) { Peer *peer = [weak peer:number]; if (peer) dispatch_async(peer.output, ^{ shutdown(peer.socket, SHUT_RDWR); }); },
        @"app" : ^(NSString *action, NSString *identifier, NSString *variables) { [weak app:action of:identifier with:variables]; },
        @"sha256" : ^(NSString *text) {
            NSData *data = [text dataUsingEncoding:NSISOLatin1StringEncoding];
            unsigned char sum[CC_SHA256_DIGEST_LENGTH];
            CC_SHA256(data.bytes, (CC_LONG)data.length, sum);
            NSMutableString *hex = [NSMutableString string];
            for (int index = 0; index < CC_SHA256_DIGEST_LENGTH; index++) [hex appendFormat:@"%02x", sum[index]];
            return hex;
        },
        @"makeFolder" : ^(NSString *path) { [files createDirectoryAtPath:path withIntermediateDirectories:YES attributes:nil error:nil]; },
        @"write" : ^(NSString *path, NSString *text, BOOL base64) {
            NSData *data = base64 ? [[NSData alloc] initWithBase64EncodedString:text options:0] : [text dataUsingEncoding:NSUTF8StringEncoding];
            if (![data writeToFile:path atomically:YES]) note([@"not written: " stringByAppendingString:path]);
        },
        @"read" : ^(NSString *path) { return [NSString stringWithContentsOfFile:path encoding:NSUTF8StringEncoding error:nil] ?: @""; },
        @"size" : ^double(NSString *path) { NSDictionary *found = [files attributesOfItemAtPath:path error:nil]; return found ? (double)found.fileSize : -1; },
        @"files" : ^(NSString *path) {
            NSMutableArray *found = [NSMutableArray array];
            NSDirectoryEnumerator *each = [files enumeratorAtPath:path];
            for (NSString *name in each) if ([each.fileAttributes.fileType isEqualToString:NSFileTypeRegular]) [found addObject:name];
            return found;
        },
        @"finish" : ^(int code) { DeviceTests *tests = weak; @synchronized (tests->_appJobs) { tests->_code = code; tests->_taskDone = YES; } },
    };
    return context;
}

- (void)testPlan {
    self.continueAfterFailure = YES;
    [NSFileManager.defaultManager removeItemAtPath:results() error:nil];
    [NSFileManager.defaultManager createDirectoryAtPath:results() withIntermediateDirectories:YES attributes:nil error:nil];
    _worker = [Worker new];
    _appJobs = [NSMutableArray array];
    _servers = [NSMutableDictionary dictionary];
    _peers = [NSMutableDictionary dictionary];
    _apps = [NSMutableDictionary dictionary];
    _timers = dispatch_queue_create("device.timers", DISPATCH_QUEUE_SERIAL);
    waitForNothing();
    NSBundle *bundle = [NSBundle bundleForClass:self.class];
    NSString *script = [NSString stringWithContentsOfURL:[bundle URLForResource:@"driver" withExtension:@"js"] encoding:NSUTF8StringEncoding error:nil];
    NSDictionary *plan = [NSJSONSerialization JSONObjectWithData:[NSData dataWithContentsOfURL:[bundle URLForResource:@"plan" withExtension:@"json"]] options:0 error:nil];
    XCTAssertNotNil(script);
    XCTAssertNotNil(plan);
    NSProcessInfo *machine = NSProcessInfo.processInfo;
    UIDevice *phone = UIDevice.currentDevice;
    phone.batteryMonitoringEnabled = YES;
    note([NSString stringWithFormat:@"phone: %@, %@, %llu MB, %lu cores, heat %ld, battery %.2f, low power %d", phone.systemVersion, machine.operatingSystemVersionString, machine.physicalMemory / 1000000, (unsigned long)machine.processorCount, (long)machine.thermalState, phone.batteryLevel, machine.lowPowerModeEnabled]);
    NSDate *end = [NSDate dateWithTimeIntervalSinceNow:[plan[@"minutes"] doubleValue] * 60];
    for (NSArray<NSString *> *task in plan[@"tasks"]) {
        NSMutableArray *named = [NSMutableArray array];
        for (NSString *value in task) [named addObject:[value stringByReplacingOccurrencesOfString:@"$OUT" withString:results()]];
        note([@"task " stringByAppendingString:[task componentsJoinedByString:@" "]]);
        @synchronized (_appJobs) { _taskDone = NO; }
        [_worker run:^{
            self->_context = [self contextFor:named];
            [self->_context evaluateScript:script withSourceURL:[NSURL URLWithString:@"driver.js"]];
        }];
        for (;;) {
            dispatch_block_t job;
            @synchronized (_appJobs) {
                job = _appJobs.firstObject;
                if (job) [_appJobs removeObjectAtIndex:0];
                else if (_taskDone) break;
            }
            if (job) job();
            else [NSRunLoop.currentRunLoop runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.02]];
            if (end.timeIntervalSinceNow < 0) break;
        }
        for (XCUIApplication *app in _apps.allValues) if (app.state != XCUIApplicationStateNotRunning) [app terminate];
        note([NSString stringWithFormat:@"%@ with %d, heat %ld, battery %.2f", end.timeIntervalSinceNow < 0 ? @"out of time" : @"done", _code, (long)machine.thermalState, phone.batteryLevel]);
        if (end.timeIntervalSinceNow < 0) break;
    }
    // The last lines of the log.
    [NSRunLoop.currentRunLoop runUntilDate:[NSDate dateWithTimeIntervalSinceNow:2]];
}
@end
