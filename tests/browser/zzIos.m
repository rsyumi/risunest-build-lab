#import <UIKit/UIKit.h>
#import <WebKit/WebKit.h>
@interface Host : UIResponder <UIApplicationDelegate, WKScriptMessageHandler>
@property(nonatomic) UIWindow *window;
@end
@implementation Host
- (BOOL)application:(UIApplication *)app didFinishLaunchingWithOptions:(NSDictionary *)options {
    self.window = [[UIWindow alloc] initWithFrame:UIScreen.mainScreen.bounds];
    WKWebViewConfiguration *configuration = [WKWebViewConfiguration new];
    [configuration.userContentController addScriptMessageHandler:self name:@"zz"];
    UIViewController *controller = [UIViewController new];
    WKWebView *view = [[WKWebView alloc] initWithFrame:UIScreen.mainScreen.bounds configuration:configuration];
    view.autoresizingMask = UIViewAutoresizingFlexibleWidth | UIViewAutoresizingFlexibleHeight;
    [controller.view addSubview:view];
    self.window.rootViewController = controller;
    [self.window makeKeyAndVisible];
    NSString *url = NSProcessInfo.processInfo.environment[@"ZZ_URL"];
    [view loadRequest:[NSURLRequest requestWithURL:[NSURL URLWithString:url]]];
    return YES;
}
- (void)userContentController:(WKUserContentController *)controller didReceiveScriptMessage:(WKScriptMessage *)message {
    printf("ZZ %s\n", [message.body UTF8String]); fflush(stdout);
}
@end
int main(int argc, char **argv) { @autoreleasepool { return UIApplicationMain(argc, argv, nil, @"Host"); } }
