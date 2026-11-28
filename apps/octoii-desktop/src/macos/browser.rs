use objc2::{
    MainThreadMarker,
    rc::{Retained, autoreleasepool},
    runtime::AnyClass,
};
use objc2_app_kit::{NSApplication, NSBitmapImageFileType, NSView};
use objc2_foundation::{
    NSDictionary, NSNumber, NSObjectNSKeyValueCoding, NSObjectProtocol, NSURL, ns_string,
};

pub(super) fn snapshot(expected_url: &str) -> Result<Vec<u8>, String> {
    let main = MainThreadMarker::new().ok_or("Browser capture requires the main thread")?;
    autoreleasepool(|_| {
        // Verify that the visible WKWebView still displays the selected page.
        let web = capture_view(main).ok_or("Browser capture requires one visible browser view")?;
        let loading = web
            .valueForKey(ns_string!("loading"))
            .and_then(|value| value.downcast::<NSNumber>().ok())
            .ok_or("Cannot read the browser loading state")?;
        if loading.boolValue() {
            return Err("Browser capture requires a loaded HTTP or HTTPS page");
        }
        if !capture_url(&web).is_some_and(|url| url == expected_url) {
            return Err("The displayed page changed before capture");
        }

        let viewport = web.visibleRect();
        let bitmap = web
            .bitmapImageRepForCachingDisplayInRect(viewport)
            .ok_or("Cannot allocate a browser bitmap")?;
        web.cacheDisplayInRect_toBitmapImageRep(viewport, &bitmap);
        // SAFETY: An empty property dictionary uses AppKit's PNG encoder defaults.
        let data = unsafe {
            bitmap.representationUsingType_properties(
                NSBitmapImageFileType::PNG,
                &NSDictionary::new(),
            )
        }
        .ok_or("Cannot encode the browser PNG")?;
        Ok(data.to_vec())
    })
    .map_err(str::to_owned)
}

fn capture_url(web: &NSView) -> Option<String> {
    let url = web
        .valueForKey(ns_string!("URL"))?
        .downcast::<NSURL>()
        .ok()?;
    let has_host = url.host().is_some_and(|host| !host.is_empty());
    if !is_http_url(&url) || !has_host {
        return None;
    }
    url.absoluteString().map(|address| address.to_string())
}

pub(super) fn is_http_url(url: &NSURL) -> bool {
    url.scheme().is_some_and(|scheme| {
        let scheme = scheme.to_string();
        scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http")
    })
}

fn capture_view(main: MainThreadMarker) -> Option<Retained<NSView>> {
    let window = NSApplication::sharedApplication(main).keyWindow()?;
    if !window.isVisible() || window.isMiniaturized() {
        return None;
    }
    let web_class = AnyClass::get(c"WKWebView")?;
    let mut pending = vec![window.contentView()?];
    let mut found = None;
    while let Some(view) = pending.pop() {
        let size = view.visibleRect().size;
        if view.isHiddenOrHasHiddenAncestor()
            || view.alphaValue() <= 0.0
            || size.width <= 0.0
            || size.height <= 0.0
        {
            continue;
        }
        if view.isKindOfClass(web_class) {
            if found.is_some() {
                return None;
            }
            found = Some(view);
        } else {
            pending.extend(view.subviews());
        }
    }
    found
}
