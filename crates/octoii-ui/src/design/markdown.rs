//! Explicit typography for Paper surfaces.

use octara::prelude::*;
use octara_markdown::{MarkdownConfig, MarkdownTheme};

use super::{metrics::Radius, theme::tokens};

pub(crate) fn desktop() -> MarkdownConfig {
    paper(21.0, 18.0)
}

pub(crate) fn mobile() -> MarkdownConfig {
    paper(20.0, 17.5)
}

fn paper(h1: f32, h2: f32) -> MarkdownConfig {
    let mut theme = MarkdownTheme::chat();
    theme.text_size = 15.0.into();
    theme.line_height = Some(LineHeight::Relative(1.58));
    theme.block_gap = Length::Px(14.0);
    theme.tight_list_gap = Length::Px(6.0);
    theme.loose_list_gap = Length::Px(10.0);
    for (heading, (size, top, bottom)) in theme.headings.iter_mut().zip([
        (h1, 18.0, 5.0),
        (h2, 16.0, 4.0),
        (15.5, 12.0, 3.0),
        (14.5, 12.0, 3.0),
        (14.0, 9.0, 3.0),
        (13.5, 9.0, 3.0),
    ]) {
        heading.size = size.into();
        heading.top_spacing = Length::Px(top);
        heading.bottom_spacing = Length::Px(bottom);
    }
    theme.code_block.background = ColorToken::Recessed.into();
    theme.code_block.header_background = ColorToken::Recessed.into();
    theme.code_block.border_color = tokens::PANE_BORDER.into();
    theme.code_block.radius = Radius::SURFACE.into();
    theme.code_block.padding = Length::Px(10.0);
    theme.code_block.font_size = 12.5.into();
    theme.code_block.wrap_lines = true;

    theme.inline_code.background = Some(ColorToken::Fill.into());
    theme.inline_code.radius = 4.0;
    theme.inline_code.padding_x = 4.0;
    theme.inline_code.padding_y = 1.0;
    theme.inline_code.font_size = Some(12.5);

    theme.quote.bar_width = Length::Px(0.0);
    theme.quote.bar_color = Color::TRANSPARENT.into();
    theme.table.header_background = ColorToken::Recessed.into();
    theme.table.row_background = Color::TRANSPARENT.into();
    theme.table.border_color = tokens::PANE_BORDER.into();
    theme.table.radius = Radius::SURFACE.into();

    MarkdownConfig::chat().theme(theme)
}
