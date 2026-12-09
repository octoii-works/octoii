//! Editorial 4-voice typography scale for Quiet Instrument ("Paper & Instrument").
//!
//! All Thread, Diff, and Settings surfaces speak exclusively in these four registers:
//! - `prose`: Primary reading voice (`15pt` Regular, 1.55–1.60 line-height)
//! - `label`: UI headings & primary controls (`13.5pt` Medium)
//! - `whisper`: Quiet metadata, disclosures, and step summaries (`12pt` Medium, secondary ink)
//! - `mono`: Code, paths, digests, and tabular counters (`11.5pt` Mono + tabular digits)

use octara::prelude::*;

pub(crate) fn prose(content: impl IntoText) -> El {
    text(content)
        .font(Font::Body)
        .font_size(15.0)
        .foreground(ColorToken::Label)
}

pub(crate) fn label(content: impl IntoText) -> El {
    text(content)
        .font(Font::Subheadline)
        .font_size(13.5)
        .font_weight(500)
        .foreground(ColorToken::Label)
}

pub(crate) fn whisper(content: impl IntoText) -> El {
    text(content)
        .font(Font::Caption)
        .font_size(12.0)
        .font_weight(500)
        .foreground(ColorToken::LabelSecondary)
}

pub(crate) fn micro(content: impl IntoText) -> El {
    text(content)
        .font(Font::Caption)
        .font_size(11.0)
        .font_weight(500)
        .foreground(ColorToken::LabelTertiary)
}

pub(crate) fn mono(content: impl IntoText) -> El {
    text(content)
        .font_family(Family::Mono)
        .font_size(11.5)
        .monospaced_digits(true)
        .foreground(ColorToken::LabelSecondary)
}
