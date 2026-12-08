use std::io::{self, Write};

use unicode_segmentation::UnicodeSegmentation as _;
use unicode_width::UnicodeWidthStr as _;

#[derive(PartialEq, Eq)]
pub(super) struct Footer {
    pub(super) rows: Vec<String>,
    // Zero-based row and column within the footer.
    pub(super) cursor: (usize, usize),
}

pub(super) struct Screen<W: Write> {
    pub(super) output: W,
    footer: Option<Footer>,
}

impl<W: Write> Screen<W> {
    pub(super) fn new(output: W) -> io::Result<Self> {
        let mut screen = Self {
            output,
            footer: None,
        };
        screen.output.write_all(b"\x1b[?2004h\r\n")?;
        Ok(screen)
    }

    pub(super) fn commit(&mut self, text: &str) -> io::Result<()> {
        self.clear_footer()?;
        for line in text.lines() {
            self.output.write_all(line.as_bytes())?;
            self.output.write_all(b"\r\n")?;
        }
        Ok(())
    }

    pub(super) fn paint(&mut self, footer: Footer) -> io::Result<()> {
        if self.footer.as_ref() == Some(&footer) {
            return Ok(());
        }
        self.clear_footer()?;
        for (index, line) in footer.rows.iter().enumerate() {
            if index != 0 {
                self.output.write_all(b"\r\n")?;
            }
            self.output.write_all(line.as_bytes())?;
        }
        self.output.write_all(b"\r")?;
        let up = footer.rows.len().saturating_sub(footer.cursor.0 + 1);
        if up != 0 {
            write!(self.output, "\x1b[{up}A")?;
        }
        if footer.cursor.1 != 0 {
            write!(self.output, "\x1b[{}C", footer.cursor.1)?;
        }
        self.footer = Some(footer);
        self.output.flush()
    }

    fn clear_footer(&mut self) -> io::Result<()> {
        let Some(footer) = self.footer.take() else {
            return Ok(());
        };
        self.output.write_all(b"\r")?;
        if footer.cursor.0 != 0 {
            write!(self.output, "\x1b[{}A", footer.cursor.0)?;
        }
        for index in 0..footer.rows.len() {
            if index != 0 {
                self.output.write_all(b"\x1b[1B")?;
            }
            self.output.write_all(b"\x1b[2K")?;
        }
        if footer.rows.len() > 1 {
            write!(self.output, "\x1b[{}A", footer.rows.len() - 1)?;
        }
        Ok(())
    }
}

impl<W: Write> Drop for Screen<W> {
    fn drop(&mut self) {
        let _ = self.clear_footer();
        let _ = self.output.write_all(b"\x1b[?2004l");
        let _ = self.output.flush();
    }
}

pub(super) fn clip(text: &str, columns: usize) -> String {
    let mut width = 0;
    let mut output = String::new();
    for glyph in text.graphemes(true) {
        let glyph = if glyph == "\t" { " " } else { glyph };
        width += glyph.width();
        if width > columns {
            break;
        }
        output.push_str(glyph);
    }
    output
}
