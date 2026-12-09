//! Native Apple SF Symbols (`SymbolIcon::new().apple(...)`) with crisp geometric fallbacks.
//!
//! On macOS and iOS (`octara-host-native`), every symbol resolves directly through
//! `NSImage(systemSymbolName:)` / `UIImage(systemName:)` with native optical weight and
//! palette rendering. Geometric `VectorIcon` paths serve solely as headless/non-Apple fallbacks.

use octara::prelude::*;

fn line(points: &[(f32, f32)]) -> Path {
    Path::new().add_polygon(
        &points.iter().copied().map(Point::from).collect::<Vec<_>>(),
        false,
    )
}

fn sf(apple: &str, path: Path) -> Icon {
    let style = PathStyle::Stroke(Stroke::new(1.75).cap(LineCap::Round).join(LineJoin::Round));
    let fallback = VectorIcon::new(
        apple,
        Rect::new(0.0, 0.0, 24.0, 24.0),
        [IconShape { path, style }],
    );
    SymbolIcon::new()
        .apple(apple)
        .weight(SymbolWeight::Medium)
        .fallback(fallback)
        .into()
}

pub fn chevron_left() -> Icon {
    sf(
        "chevron.left",
        line(&[(15.0, 5.5), (8.5, 12.0), (15.0, 18.5)]),
    )
}

pub fn chevron_right() -> Icon {
    sf(
        "chevron.right",
        line(&[(9.0, 5.5), (15.5, 12.0), (9.0, 18.5)]),
    )
}

pub fn chevron_down() -> Icon {
    sf(
        "chevron.down",
        line(&[(5.5, 9.0), (12.0, 15.5), (18.5, 9.0)]),
    )
}

pub fn close() -> Icon {
    sf(
        "xmark",
        line(&[(6.5, 6.5), (17.5, 17.5)]).append(&line(&[(17.5, 6.5), (6.5, 17.5)])),
    )
}

pub fn search() -> Icon {
    sf(
        "magnifyingglass",
        Path::circle((10.5, 10.5), 6.2).append(&line(&[(15.2, 15.2), (19.5, 19.5)])),
    )
}

pub fn sidebar() -> Icon {
    sf(
        "sidebar.left",
        Path::rounded_rect(Rect::new(3.0, 4.0, 18.0, 16.0), 2.5)
            .append(&line(&[(9.0, 4.0), (9.0, 20.0)])),
    )
}

pub fn host_desktop() -> Icon {
    sf(
        "desktopcomputer",
        Path::rounded_rect(Rect::new(3.0, 4.0, 18.0, 12.0), 2.0)
            .append(&line(&[(9.0, 20.0), (15.0, 20.0)]))
            .append(&line(&[(12.0, 16.0), (12.0, 20.0)])),
    )
}

pub fn host_server() -> Icon {
    sf(
        "server.rack",
        Path::rounded_rect(Rect::new(4.0, 4.0, 16.0, 6.0), 1.8)
            .append(&Path::rounded_rect(Rect::new(4.0, 14.0, 16.0, 6.0), 1.8))
            .append(&line(&[(8.0, 7.0), (16.0, 7.0)]))
            .append(&line(&[(8.0, 17.0), (16.0, 17.0)])),
    )
}

pub fn folder() -> Icon {
    sf(
        "folder",
        line(&[
            (3.0, 6.0),
            (9.0, 6.0),
            (11.0, 8.0),
            (21.0, 8.0),
            (21.0, 19.0),
            (3.0, 19.0),
        ])
        .close(),
    )
}

pub fn plus_circle() -> Icon {
    sf(
        "plus.circle",
        Path::circle((12.0, 12.0), 9.0)
            .append(&line(&[(8.0, 12.0), (16.0, 12.0)]))
            .append(&line(&[(12.0, 8.0), (12.0, 16.0)])),
    )
}

pub fn plus() -> Icon {
    sf(
        "plus",
        line(&[(5.5, 12.0), (18.5, 12.0)]).append(&line(&[(12.0, 5.5), (12.0, 18.5)])),
    )
}

pub fn gear() -> Icon {
    let mut path = Path::circle((12.0, 12.0), 6.2).append(&Path::circle((12.0, 12.0), 2.4));
    for step in 0..8 {
        let angle = step as f32 * std::f32::consts::FRAC_PI_4;
        let at = |distance| (12.0 + angle.cos() * distance, 12.0 + angle.sin() * distance);
        path = path.append(&line(&[at(6.2), at(8.8)]));
    }
    sf("gearshape", path)
}

pub fn eye() -> Icon {
    sf(
        "eye",
        Path::new()
            .move_to((2.5, 12.0))
            .curve_to((21.5, 12.0), (12.0, 5.0))
            .curve_to((2.5, 12.0), (12.0, 19.0))
            .close()
            .append(&Path::circle((12.0, 12.0), 2.8)),
    )
}

pub fn eye_fill() -> Icon {
    sf(
        "eye.fill",
        Path::new()
            .move_to((2.5, 12.0))
            .curve_to((21.5, 12.0), (12.0, 5.0))
            .curve_to((2.5, 12.0), (12.0, 19.0))
            .close()
            .append(&Path::circle((12.0, 12.0), 3.2)),
    )
}

pub fn filter_lines() -> Icon {
    sf(
        "line.3.horizontal.decrease",
        line(&[(4.0, 6.0), (20.0, 6.0)])
            .append(&line(&[(7.0, 12.0), (17.0, 12.0)]))
            .append(&line(&[(10.0, 18.0), (14.0, 18.0)])),
    )
}

pub fn pin() -> Icon {
    sf(
        "pin",
        line(&[
            (9.0, 4.0),
            (15.0, 4.0),
            (14.0, 10.0),
            (17.0, 13.0),
            (7.0, 13.0),
            (10.0, 10.0),
        ])
        .close()
        .append(&line(&[(12.0, 13.0), (12.0, 20.0)])),
    )
}

pub fn split_horizontal() -> Icon {
    sf(
        "rectangle.split.2x1",
        Path::rounded_rect(Rect::new(3.0, 4.0, 18.0, 16.0), 2.5)
            .append(&line(&[(12.0, 4.0), (12.0, 20.0)])),
    )
}

pub fn split_vertical() -> Icon {
    sf(
        "rectangle.split.1x2",
        Path::rounded_rect(Rect::new(3.0, 4.0, 18.0, 16.0), 2.5)
            .append(&line(&[(3.0, 12.0), (21.0, 12.0)])),
    )
}

pub fn zoom_pane() -> Icon {
    sf(
        "arrow.up.left.and.arrow.down.right",
        line(&[(14.0, 4.0), (20.0, 4.0), (20.0, 10.0)])
            .append(&line(&[(20.0, 4.0), (13.0, 11.0)]))
            .append(&line(&[(10.0, 20.0), (4.0, 20.0), (4.0, 14.0)]))
            .append(&line(&[(4.0, 20.0), (11.0, 13.0)])),
    )
}

pub fn unzoom_pane() -> Icon {
    sf(
        "arrow.down.right.and.arrow.up.left",
        line(&[(13.0, 11.0), (13.0, 5.0)])
            .append(&line(&[(13.0, 11.0), (19.0, 11.0)]))
            .append(&line(&[(11.0, 13.0), (11.0, 19.0)]))
            .append(&line(&[(11.0, 13.0), (5.0, 13.0)])),
    )
}

pub fn terminal() -> Icon {
    sf(
        "terminal",
        Path::rounded_rect(Rect::new(3.0, 4.0, 18.0, 16.0), 2.5)
            .append(&line(&[(7.0, 9.0), (10.5, 12.0), (7.0, 15.0)]))
            .append(&line(&[(12.5, 15.0), (17.0, 15.0)])),
    )
}

pub fn command() -> Icon {
    sf(
        "command",
        Path::rounded_rect(Rect::new(8.5, 8.5, 7.0, 7.0), 0.5)
            .append(&Path::circle((6.5, 6.5), 2.2))
            .append(&Path::circle((17.5, 6.5), 2.2))
            .append(&Path::circle((6.5, 17.5), 2.2))
            .append(&Path::circle((17.5, 17.5), 2.2)),
    )
}

pub fn diff() -> Icon {
    sf(
        "plus.forwardslash.minus",
        line(&[(6.0, 8.0), (10.0, 8.0)])
            .append(&line(&[(8.0, 6.0), (8.0, 10.0)]))
            .append(&line(&[(14.0, 16.0), (18.0, 16.0)]))
            .append(&line(&[(16.0, 6.0), (8.0, 18.0)])),
    )
}

pub fn app_outline() -> Icon {
    sf(
        "app",
        Path::rounded_rect(Rect::new(4.0, 4.0, 16.0, 16.0), 3.5),
    )
}

pub fn agent() -> Icon {
    sf(
        "sparkles",
        Path::new()
            .move_to((12.0, 3.5))
            .line_to((14.2, 9.8))
            .line_to((20.5, 12.0))
            .line_to((14.2, 14.2))
            .line_to((12.0, 20.5))
            .line_to((9.8, 14.2))
            .line_to((3.5, 12.0))
            .line_to((9.8, 9.8))
            .close(),
    )
}

/// Calm monochrome session glyph using explicit palette tint so AppKit `NSOutlineView`
/// does not recolor normal sidebar rows with the system accent blue.
pub fn session_calm(ink: Color) -> Icon {
    let style = PathStyle::Stroke(Stroke::new(1.75).cap(LineCap::Round).join(LineJoin::Round));
    let fallback = VectorIcon::new(
        "sparkles",
        Rect::new(0.0, 0.0, 24.0, 24.0),
        [IconShape {
            path: Path::new()
                .move_to((12.0, 3.5))
                .line_to((14.2, 9.8))
                .line_to((20.5, 12.0))
                .line_to((14.2, 14.2))
                .line_to((12.0, 20.5))
                .line_to((9.8, 14.2))
                .line_to((3.5, 12.0))
                .line_to((9.8, 9.8))
                .close(),
            style,
        }],
    );
    SymbolIcon::new()
        .apple("sparkles")
        .weight(SymbolWeight::Medium)
        .rendering(SymbolRendering::Palette(vec![ink]))
        .fallback(fallback)
        .into()
}

/// Native Apple SF Symbol `app.badge` rendered with Quiet Instrument Cobalt badge tint on macOS/iOS.
pub fn session_attention(cobalt: Color, ink: Color) -> Icon {
    let stroke = PathStyle::Stroke(Stroke::new(1.75).cap(LineCap::Round).join(LineJoin::Round));
    let fill = PathStyle::Fill(FillRule::NonZero);
    let fallback = VectorIcon::new(
        "app.badge",
        Rect::new(0.0, 0.0, 24.0, 24.0),
        [
            IconShape {
                path: Path::rounded_rect(Rect::new(4.0, 5.0, 15.0, 15.0), 3.5),
                style: stroke,
            },
            IconShape {
                path: Path::circle((18.5, 6.0), 3.0),
                style: fill,
            },
        ],
    );
    SymbolIcon::new()
        .apple("app.badge")
        .weight(SymbolWeight::Medium)
        .rendering(SymbolRendering::Palette(vec![cobalt, ink]))
        .fallback(fallback)
        .into()
}

pub fn proc_tree() -> Icon {
    sf(
        "point.3.connected.trianglepath.dotted",
        Path::circle((12.0, 5.5), 2.2)
            .append(&Path::circle((6.5, 18.0), 2.2))
            .append(&Path::circle((17.5, 18.0), 2.2))
            .append(&line(&[(10.8, 7.5), (7.5, 15.8)]))
            .append(&line(&[(13.2, 7.5), (16.5, 15.8)])),
    )
}

pub fn theme_contrast() -> Icon {
    sf(
        "circle.lefthalf.filled",
        Path::circle((12.0, 12.0), 8.5).append(&line(&[(12.0, 3.5), (12.0, 20.5)])),
    )
}

pub fn ellipsis() -> Icon {
    let fallback = VectorIcon::new(
        "ellipsis",
        Rect::new(0.0, 0.0, 24.0, 24.0),
        [6.0, 12.0, 18.0].map(|x| IconShape {
            path: Path::circle((x, 12.0), 1.6),
            style: PathStyle::Fill(FillRule::NonZero),
        }),
    );
    SymbolIcon::new()
        .apple("ellipsis")
        .weight(SymbolWeight::Medium)
        .fallback(fallback)
        .into()
}

pub fn arrow_up() -> Icon {
    sf(
        "arrow.up",
        line(&[(12.0, 18.5), (12.0, 5.5)]).append(&line(&[(6.5, 11.0), (12.0, 5.5), (17.5, 11.0)])),
    )
}

pub fn stop_fill() -> Icon {
    // Match the system glyph's optical size when a symbol provider is absent.
    let fallback = VectorIcon::new(
        "stop.fill",
        Rect::new(0.0, 0.0, 24.0, 24.0),
        [IconShape {
            path: Path::rounded_rect(Rect::new(3.0, 3.0, 18.0, 18.0), 2.5),
            style: PathStyle::Fill(FillRule::NonZero),
        }],
    );
    SymbolIcon::new()
        .apple("stop.fill")
        .weight(SymbolWeight::Medium)
        .fallback(fallback)
        .into()
}

pub fn mic() -> Icon {
    sf(
        "mic",
        Path::rounded_rect(Rect::new(9.0, 4.0, 6.0, 10.0), 3.0)
            .append(&line(&[
                (6.5, 11.5),
                (6.5, 13.5),
                (12.0, 17.0),
                (17.5, 13.5),
                (17.5, 11.5),
            ]))
            .append(&line(&[(12.0, 17.0), (12.0, 20.5)])),
    )
}

pub fn shield_check() -> Icon {
    sf(
        "checkmark.shield",
        line(&[
            (12.0, 3.5),
            (19.0, 6.5),
            (19.0, 12.5),
            (12.0, 20.5),
            (5.0, 12.5),
            (5.0, 6.5),
        ])
        .close()
        .append(&line(&[(8.8, 12.0), (11.2, 14.4), (15.6, 9.6)])),
    )
}

pub fn question_circle() -> Icon {
    sf(
        "questionmark.circle",
        Path::circle((12.0, 12.0), 8.5).append(&line(&[
            (12.0, 13.5),
            (12.0, 11.8),
            (14.0, 10.0),
            (12.0, 8.0),
            (10.0, 9.5),
        ])),
    )
}

pub fn key_lock() -> Icon {
    sf(
        "key.horizontal",
        Path::circle((8.0, 12.0), 3.5)
            .append(&line(&[(11.5, 12.0), (20.0, 12.0)]))
            .append(&line(&[(17.0, 12.0), (17.0, 15.0)]))
            .append(&line(&[(20.0, 12.0), (20.0, 14.5)])),
    )
}

pub fn copy_doc() -> Icon {
    sf(
        "doc.on.doc",
        Path::rounded_rect(Rect::new(8.5, 7.0, 10.5, 13.0), 2.0).append(&line(&[
            (5.5, 15.5),
            (5.5, 4.5),
            (14.5, 4.5),
        ])),
    )
}

pub fn checkmark_circle() -> Icon {
    sf(
        "checkmark.circle",
        Path::circle((12.0, 12.0), 8.5).append(&line(&[(8.5, 12.2), (11.0, 14.7), (15.8, 9.6)])),
    )
}

pub fn warning_triangle() -> Icon {
    sf(
        "exclamationmark.triangle",
        line(&[(12.0, 4.0), (20.0, 19.0), (4.0, 19.0)])
            .close()
            .append(&line(&[(12.0, 9.5), (12.0, 14.0)])),
    )
}

pub fn wrench() -> Icon {
    sf(
        "wrench.and.screwdriver",
        line(&[(6.0, 18.0), (16.5, 7.5)]).append(&Path::circle((17.0, 7.0), 2.5)),
    )
}

pub fn doc_search() -> Icon {
    sf(
        "doc.text.magnifyingglass",
        Path::rounded_rect(Rect::new(5.0, 3.5, 12.5, 16.5), 2.0)
            .append(&Path::circle((15.5, 15.5), 3.0))
            .append(&line(&[(17.8, 17.8), (20.2, 20.2)])),
    )
}

pub fn pencil_edit() -> Icon {
    sf(
        "pencil.line",
        line(&[
            (5.5, 18.5),
            (16.5, 7.5),
            (14.0, 5.0),
            (4.5, 14.5),
            (4.5, 18.5),
        ])
        .append(&line(&[(12.5, 18.5), (19.5, 18.5)])),
    )
}

pub fn bubble_thought() -> Icon {
    sf(
        "ellipsis.bubble",
        Path::rounded_rect(Rect::new(3.5, 4.5, 17.0, 13.0), 4.0)
            .append(&line(&[(8.0, 11.0), (8.2, 11.0)]))
            .append(&line(&[(12.0, 11.0), (12.2, 11.0)]))
            .append(&line(&[(16.0, 11.0), (16.2, 11.0)])),
    )
}

pub fn grid_procs() -> Icon {
    sf(
        "square.grid.2x2",
        Path::rounded_rect(Rect::new(4.0, 4.0, 6.5, 6.5), 1.5)
            .append(&Path::rounded_rect(Rect::new(13.5, 4.0, 6.5, 6.5), 1.5))
            .append(&Path::rounded_rect(Rect::new(4.0, 13.5, 6.5, 6.5), 1.5))
            .append(&Path::rounded_rect(Rect::new(13.5, 13.5, 6.5, 6.5), 1.5)),
    )
}
