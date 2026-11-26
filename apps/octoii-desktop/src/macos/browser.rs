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

pub(super) fn snapshot(expected_url: &str) -> Result<Vec<u8>, String> {
    let main = MainThreadMarker::new().ok_or("Browser capture requires the main thread")?;
    let tiff = autoreleasepool(|_| {
        // Octara 0.0.3 keeps native snapshots inside the host. Verify the only visible
        // WKWebView against the page observed by the UI before capturing its viewport.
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
