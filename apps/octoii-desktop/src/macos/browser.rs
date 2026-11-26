use std::io::Cursor;

use image::{
    DynamicImage, ImageDecoder, ImageEncoder, ImageError, ImageResult,
    codecs::{png::PngEncoder, tiff::TiffDecoder},
};
use objc2::{
    MainThreadMarker,
    rc::{Retained, autoreleasepool},
    runtime::AnyClass,
};
use objc2_app_kit::{NSApplication, NSTIFFCompression, NSView};
use objc2_foundation::{NSNumber, NSObjectNSKeyValueCoding, NSObjectProtocol, NSURL, ns_string};
use octoii_ui::BrowserNavigation;

pub(super) fn navigate(navigation: BrowserNavigation) -> Result<(), String> {
    let main = MainThreadMarker::new().ok_or("Browser navigation requires the main thread")?;
    autoreleasepool(|_| {
        let web = visible_web_view(main).ok_or("No visible browser view in the active window")?;
        let (action, unavailable) = match navigation {
            BrowserNavigation::Back => (ns_string!("goBack"), "There is no previous page"),
            BrowserNavigation::Forward => (ns_string!("goForward"), "There is no next page"),
            BrowserNavigation::Reload => (ns_string!("reload"), "There is no page to reload"),
        };
        // Foundation key-value coding calls the public, zero-argument WebKit selector
        // and returns its nullable WKNavigation object.
        web.valueForKey(action)
            .map(|_| ())
            .ok_or_else(|| unavailable.to_owned())
    })
}

pub(super) fn location() -> Option<String> {
    let main = MainThreadMarker::new()?;
    autoreleasepool(|_| {
        let web = visible_web_view(main)?;
        let url = web_url(&web)?;
        url.absoluteString().map(|address| address.to_string())
    })
}

pub(super) fn snapshot() -> Result<Vec<u8>, String> {
    let main = MainThreadMarker::new().ok_or("Browser capture requires the main thread")?;
    let tiff = autoreleasepool(|_| {
        let web = visible_web_view(main).ok_or("No visible browser view in the active window")?;
        let loading = web
            .valueForKey(ns_string!("loading"))
            .and_then(|value| value.downcast::<NSNumber>().ok())
            .ok_or("Cannot read the browser loading state")?;
        if loading.boolValue() || web_url(&web).is_none() {
            return Err("Browser capture requires a loaded HTTP or HTTPS page");
        }

        let viewport = web.visibleRect();
        let bitmap = web
            .bitmapImageRepForCachingDisplayInRect(viewport)
            .ok_or("Cannot allocate a browser bitmap")?;
        web.cacheDisplayInRect_toBitmapImageRep(viewport, &bitmap);
        let data = bitmap
            .TIFFRepresentationUsingCompression_factor(NSTIFFCompression::None, 1.0)
            .ok_or("Cannot read the browser bitmap")?;
        Ok(data.to_vec())
    })?;
    png_from_tiff(tiff).map_err(|error| format!("Cannot encode the browser PNG: {error}"))
}

fn png_from_tiff(tiff: Vec<u8>) -> ImageResult<Vec<u8>> {
    let mut decoder = TiffDecoder::new(Cursor::new(tiff))?;
    let profile = decoder.icc_profile()?;
    let bitmap = DynamicImage::from_decoder(decoder)?;
    let mut png = Vec::new();
    let mut encoder = PngEncoder::new(&mut png);
    if let Some(profile) = profile {
        encoder
            .set_icc_profile(profile)
            .map_err(ImageError::Unsupported)?;
    }
    encoder.write_image(
        bitmap.as_bytes(),
        bitmap.width(),
        bitmap.height(),
        bitmap.color().into(),
    )?;
    Ok(png)
}

fn web_url(web: &NSView) -> Option<Retained<NSURL>> {
    let url = web
        .valueForKey(ns_string!("URL"))?
        .downcast::<NSURL>()
        .ok()?;
    let has_host = url.host().is_some_and(|host| !host.is_empty());
    (is_http_url(&url) && has_host).then_some(url)
}

pub(super) fn is_http_url(url: &NSURL) -> bool {
    url.scheme().is_some_and(|scheme| {
        let scheme = scheme.to_string();
        scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http")
    })
}

fn visible_web_view(main: MainThreadMarker) -> Option<Retained<NSView>> {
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
