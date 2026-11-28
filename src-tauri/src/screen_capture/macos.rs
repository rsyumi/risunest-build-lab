use super::{pixel_rect, NormalizedRegion, FAILED};
use block2::RcBlock;
use objc2::{class, msg_send, rc::{autoreleasepool, Retained}, runtime::{AnyObject, Bool}};
use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep, NSImage};
use objc2_foundation::{NSData, NSDictionary, NSError, NSPoint, NSRect, NSSize, NSString};
use std::cell::Cell;
use tauri::{AppHandle, Manager};

/// The snapshot's TIFF data, taken on the main thread and encoded on another.
struct Snapshot(Retained<NSData>);
// SAFETY: the data is immutable and nothing else holds it, so another thread may read it.
unsafe impl Send for Snapshot {}

static GEOMETRY: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

fn rect_text(rect: NSRect) -> String {
    format!("({},{},{},{})", rect.origin.x, rect.origin.y, rect.size.width, rect.size.height)
}

fn insets_text(insets: objc2_foundation::NSEdgeInsets) -> String {
    format!("(t{},l{},b{},r{})", insets.top, insets.left, insets.bottom, insets.right)
}

fn describe_geometry(view: *mut AnyObject) -> String {
    use objc2::{runtime::Sel, sel};
    use objc2_foundation::NSEdgeInsets;
    unsafe {
        let responds = |name: Sel| -> bool { let answer: Bool = msg_send![view, respondsToSelector: name]; answer.as_bool() };
        let bounds: NSRect = msg_send![view, bounds];
        let frame: NSRect = msg_send![view, frame];
        let visible: NSRect = msg_send![view, visibleRect];
        let flipped: Bool = msg_send![view, isFlipped];
        let safe: NSEdgeInsets = msg_send![view, safeAreaInsets];
        let mut out = format!("DIAG view bounds={} frame={} visible={} flipped={} safe={}",
            rect_text(bounds), rect_text(frame), rect_text(visible), flipped.as_bool(), insets_text(safe));
        if responds(sel!(_topContentInset)) { let value: f64 = msg_send![view, _topContentInset]; out += &format!(" topContentInset={value}"); }
        if responds(sel!(_obscuredContentInsets)) { let value: NSEdgeInsets = msg_send![view, _obscuredContentInsets]; out += &format!(" _obscured={}", insets_text(value)); }
        if responds(sel!(obscuredContentInsets)) { let value: NSEdgeInsets = msg_send![view, obscuredContentInsets]; out += &format!(" obscured={}", insets_text(value)); }
        if responds(sel!(_automaticallyAdjustsContentInsets)) { let value: Bool = msg_send![view, _automaticallyAdjustsContentInsets]; out += &format!(" autoInsets={}", value.as_bool()); }
        let zoom: f64 = msg_send![view, pageZoom];
        let magnification: f64 = msg_send![view, magnification];
        out += &format!(" pageZoom={zoom} magnification={magnification}");
        let superview: *mut AnyObject = msg_send![view, superview];
        if !superview.is_null() {
            let bounds: NSRect = msg_send![superview, bounds];
            let frame: NSRect = msg_send![superview, frame];
            let flipped: Bool = msg_send![superview, isFlipped];
            out += &format!(" | super bounds={} frame={} flipped={}", rect_text(bounds), rect_text(frame), flipped.as_bool());
        }
        let window: *mut AnyObject = msg_send![view, window];
        if !window.is_null() {
            let frame: NSRect = msg_send![window, frame];
            let layout: NSRect = msg_send![window, contentLayoutRect];
            let mask: usize = msg_send![window, styleMask];
            let transparent: Bool = msg_send![window, titlebarAppearsTransparent];
            let content: *mut AnyObject = msg_send![window, contentView];
            out += &format!(" | window frame={} contentLayout={} styleMask={mask:#x} titlebarTransparent={}", rect_text(frame), rect_text(layout), transparent.as_bool());
            if !content.is_null() { let frame: NSRect = msg_send![content, frame]; out += &format!(" contentView={}", rect_text(frame)); }
            let screen: *mut AnyObject = msg_send![window, screen];
            if !screen.is_null() {
                let frame: NSRect = msg_send![screen, frame];
                let visible: NSRect = msg_send![screen, visibleFrame];
                out += &format!(" screen={} visibleFrame={}", rect_text(frame), rect_text(visible));
            }
        }
        out
    }
}

pub(super) async fn snapshot(app: &AppHandle, region: Option<NormalizedRegion>) -> Result<Vec<u8>, String> {
    let window = app.get_webview_window("main").ok_or(FAILED)?;
    let (send, receive) = tokio::sync::oneshot::channel::<Snapshot>();
    let diagnose = region.is_none();
    // Every path that does not complete the snapshot drops `send`, which ends the wait below.
    window.with_webview(move |native| {
        let view = native.inner().cast::<AnyObject>();
        *GEOMETRY.lock().unwrap() = describe_geometry(view);
        let send = Cell::new(Some(send));
        let block = RcBlock::new(move |image: *mut NSImage, error: *mut NSError| {
            let Some(send) = send.take() else { return };
            if !error.is_null() { return; }
            if let Some(tiff) = unsafe { image.as_ref() }.and_then(|image| image.TIFFRepresentation()) {
                let _ = send.send(Snapshot(tiff));
            }
        });
        unsafe {
            let configuration: Retained<AnyObject> = msg_send![class!(WKSnapshotConfiguration), new];
            if let Some(region) = region {
                // WKWebView is flipped, so y grows downwards as in the page. WebKit snaps the
                // rectangle to whole points, so it is mapped onto the bounds' whole points here.
                let bounds: NSRect = msg_send![view, bounds];
                let Some(rect) = pixel_rect(region, bounds.size.width.round() as u32, bounds.size.height.round() as u32) else { return };
                let rect = NSRect::new(NSPoint::new(bounds.origin.x + f64::from(rect.x), bounds.origin.y + f64::from(rect.y)),
                    NSSize::new(f64::from(rect.width), f64::from(rect.height)));
                let _: () = msg_send![&*configuration, setRect: rect];
            }
            let _: () = msg_send![&*configuration, setAfterScreenUpdates: Bool::YES];
            let _: () = msg_send![view, takeSnapshotWithConfiguration: &*configuration, completionHandler: &*block];
        }
    }).map_err(|_| FAILED.to_owned())?;
    let snapshot = receive.await.map_err(|_| FAILED)?;
    if diagnose { return Err(GEOMETRY.lock().unwrap().clone()); }
    tauri::async_runtime::spawn_blocking(move || encode(snapshot)).await.map_err(|_| FAILED)?.ok_or_else(|| FAILED.to_owned())
}

/// PNG of the snapshot at its own pixel size, which keeps the backing scale.
fn encode(snapshot: Snapshot) -> Option<Vec<u8>> {
    autoreleasepool(|_| {
        let image = NSBitmapImageRep::imageRepWithData(&snapshot.0)?;
        if image.pixelsWide() <= 0 || image.pixelsHigh() <= 0 { return None; }
        let properties = NSDictionary::<NSString, AnyObject>::new();
        let png = unsafe { image.representationUsingType_properties(NSBitmapImageFileType::PNG, &properties) }?;
        Some(png.to_vec())
    })
}
