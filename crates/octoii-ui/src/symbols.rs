//! Zero-emoji 1.75px monochrome symbols with Apple SF Symbols + geometric fallbacks.

use octara::prelude::*;
use octara_ui::UiGlyph;

fn line(points: &[(f32, f32)]) -> Path {
    Path::new().add_polygon(
        &points.iter().copied().map(Point::from).collect::<Vec<_>>(),
        false,
    )
}

fn outlined(apple: &str, path: Path) -> Icon {
    let style = PathStyle::Stroke(Stroke::new(1.75).cap(LineCap::Round).join(LineJoin::Round));
    let fallback = VectorIcon::new(
        apple,
        Rect::new(0.0, 0.0, 24.0, 24.0),
        [IconShape { path, style }],
    );
    SymbolIcon::new().apple(apple).fallback(fallback).into()
}

pub(crate) fn chevron_left() -> Icon {
    UiGlyph::ChevronLeft.into()
}

pub(crate) fn chevron_right() -> Icon {
    UiGlyph::ChevronRight.into()
}

pub(crate) fn chevron_down() -> Icon {
    UiGlyph::ChevronDown.into()
}

pub(crate) fn close() -> Icon {
    UiGlyph::Close.into()
}

pub(crate) fn search() -> Icon {
    UiGlyph::Search.into()
}

pub(crate) fn sidebar() -> Icon {
    outlined(
        "sidebar.left",
        Path::rounded_rect(Rect::new(3.0, 4.0, 18.0, 16.0), 2.5)
            .append(&line(&[(9.0, 4.0), (9.0, 20.0)])),
    )
}

pub(crate) fn host_desktop() -> Icon {
    outlined(
        "desktopcomputer",
        Path::rounded_rect(Rect::new(3.0, 4.0, 18.0, 12.0), 2.0)
            .append(&line(&[(9.0, 20.0), (15.0, 20.0)]))
            .append(&line(&[(12.0, 16.0), (12.0, 20.0)])),
    )
}

pub(crate) fn host_server() -> Icon {
    outlined(
        "server.rack",
        Path::rounded_rect(Rect::new(4.0, 4.0, 16.0, 6.0), 1.8)
            .append(&Path::rounded_rect(Rect::new(4.0, 14.0, 16.0, 6.0), 1.8))
            .append(&line(&[(8.0, 7.0), (16.0, 7.0)]))
            .append(&line(&[(8.0, 17.0), (16.0, 17.0)])),
    )
}

pub(crate) fn folder() -> Icon {
    outlined(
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

pub(crate) fn plus_circle() -> Icon {
    outlined(
        "plus.circle",
        Path::circle((12.0, 12.0), 9.0)
            .append(&line(&[(8.0, 12.0), (16.0, 12.0)]))
            .append(&line(&[(12.0, 8.0), (12.0, 16.0)])),
    )
}

pub(crate) fn plus() -> Icon {
    outlined(
        "plus",
        line(&[(5.0, 12.0), (19.0, 12.0)]).append(&line(&[(12.0, 5.0), (12.0, 19.0)])),
    )
}

pub(crate) fn gear() -> Icon {
    let mut path = Path::circle((12.0, 12.0), 6.5).append(&Path::circle((12.0, 12.0), 2.5));
    for step in 0..8 {
        let angle = step as f32 * std::f32::consts::FRAC_PI_4;
        let at = |distance| (12.0 + angle.cos() * distance, 12.0 + angle.sin() * distance);
        path = path.append(&line(&[at(6.5), at(9.0)]));
    }
    outlined("gearshape", path)
}

pub(crate) fn eye() -> Icon {
    outlined(
        "eye",
        Path::new()
            .move_to((2.5, 12.0))
            .curve_to((21.5, 12.0), (12.0, 5.0))
            .curve_to((2.5, 12.0), (12.0, 19.0))
            .close()
            .append(&Path::circle((12.0, 12.0), 2.8)),
    )
}

pub(crate) fn filter_lines() -> Icon {
    outlined(
        "line.3.horizontal.decrease",
        line(&[(4.0, 6.0), (20.0, 6.0)])
            .append(&line(&[(7.0, 12.0), (17.0, 12.0)]))
            .append(&line(&[(10.0, 18.0), (14.0, 18.0)])),
    )
}

pub(crate) fn pin() -> Icon {
    outlined(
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

pub(crate) fn split_horizontal() -> Icon {
    outlined(
        "rectangle.split.2x1",
        Path::rounded_rect(Rect::new(3.0, 4.0, 18.0, 16.0), 2.5)
            .append(&line(&[(12.0, 4.0), (12.0, 20.0)])),
    )
}

pub(crate) fn split_vertical() -> Icon {
    outlined(
        "rectangle.split.1x2",
        Path::rounded_rect(Rect::new(3.0, 4.0, 18.0, 16.0), 2.5)
            .append(&line(&[(3.0, 12.0), (21.0, 12.0)])),
    )
}

pub(crate) fn zoom_pane() -> Icon {
    outlined(
        "arrow.up.left.and.arrow.down.right",
        line(&[(14.0, 4.0), (20.0, 4.0), (20.0, 10.0)])
            .append(&line(&[(20.0, 4.0), (13.0, 11.0)]))
            .append(&line(&[(10.0, 20.0), (4.0, 20.0), (4.0, 14.0)]))
            .append(&line(&[(4.0, 20.0), (11.0, 13.0)])),
    )
}

pub(crate) fn terminal() -> Icon {
    outlined(
        "terminal",
        Path::rounded_rect(Rect::new(3.0, 4.0, 18.0, 16.0), 2.5)
            .append(&line(&[(7.0, 9.0), (10.5, 12.0), (7.0, 15.0)]))
            .append(&line(&[(12.5, 15.0), (17.0, 15.0)])),
    )
}

pub(crate) fn diff() -> Icon {
    outlined(
        "plus.forwardslash.minus",
        line(&[(6.0, 8.0), (10.0, 8.0)])
            .append(&line(&[(8.0, 6.0), (8.0, 10.0)]))
            .append(&line(&[(14.0, 16.0), (18.0, 16.0)]))
            .append(&line(&[(16.0, 6.0), (8.0, 18.0)])),
    )
}

pub(crate) fn agent() -> Icon {
    outlined(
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

pub(crate) fn proc_tree() -> Icon {
    outlined(
        "point.3.connected.trianglepath.dotted",
        Path::circle((12.0, 5.5), 2.2)
            .append(&Path::circle((6.5, 18.0), 2.2))
            .append(&Path::circle((17.5, 18.0), 2.2))
            .append(&line(&[(10.8, 7.5), (7.5, 15.8)]))
            .append(&line(&[(13.2, 7.5), (16.5, 15.8)])),
    )
}

pub(crate) fn theme_contrast() -> Icon {
    outlined(
        "circle.lefthalf.filled",
        Path::circle((12.0, 12.0), 8.5).append(&line(&[(12.0, 3.5), (12.0, 20.5)])),
    )
}
