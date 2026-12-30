//! A text console drawn into a framebuffer with JetBrains Mono. It keeps
//! the text in a grid of cells and, when it scrolls, redraws from that the
//! cells that change, so it never reads the framebuffer. Firmware often maps
//! the framebuffer uncached, where every store is a bus transaction, so it
//! also writes two pixels per store where it can. The console can leave
//! rows at the top of the screen to others, who draw there with
//! [`draw_char`] on the same grid, and give up its lower rows for a while.

#![no_std]
#![forbid(unsafe_code)]

mod font;

use core::fmt;
use core::iter;
use core::ops::Range;

use thisos_hal::{Framebuffer, PixelFormat, Pixels};

/// The most columns and rows the grid holds. A larger screen keeps an
/// empty margin on the right or at the bottom.
const MAX_COLS: usize = 256;
const MAX_ROWS: usize = 128;

/// The console uses the largest font that gives at least this many rows,
/// or the smallest when none does.
const MIN_ROWS: usize = 40;

const FIRST_GLYPH: u8 = b' ';
const LAST_GLYPH: u8 = b'~';

/// One size of the font, as `xtask font` rasterized it.
struct Font {
    width: usize,
    height: usize,
    /// `width * height` bytes of coverage per glyph, from `' '` to `'~'`.
    glyphs: &'static [u8],
}

impl Font {
    fn pick(screen_height: usize) -> &'static Font {
        font::FONTS
            .iter()
            .rev()
            .find(|font| screen_height / font.height >= MIN_ROWS)
            .unwrap_or(&font::FONTS[0])
    }

    fn glyph(&self, byte: u8) -> &'static [u8] {
        let size = self.width * self.height;
        let start = usize::from(byte - FIRST_GLYPH) * size;
        &self.glyphs[start..start + size]
    }
}

/// A text color. The background is always black.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Color {
    /// The color of ordinary text.
    Gray,
    /// Dimmer than [`Color::Gray`].
    DarkGray,
    /// Red.
    Red,
    /// Yellow.
    Yellow,
    /// Green.
    Green,
    /// Blue.
    Blue,
}

impl Color {
    fn rgb(self) -> [u8; 3] {
        match self {
            Self::Gray => [0xC0, 0xC0, 0xC0],
            Self::DarkGray => [0x80, 0x80, 0x80],
            Self::Red => [0xF0, 0x50, 0x50],
            Self::Yellow => [0xF0, 0xD0, 0x40],
            Self::Green => [0x60, 0xD0, 0x60],
            Self::Blue => [0x60, 0x90, 0xF0],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Cell {
    byte: u8,
    color: Color,
}

const BLANK: Cell = Cell {
    byte: b' ',
    color: Color::Gray,
};

/// A text console. Writing `\n` starts a new line, a line longer than the
/// screen wraps, and characters outside printable ASCII show as `?`.
pub struct Console<M> {
    screen: Option<Screen<M>>,
    cells: [Cell; MAX_COLS * MAX_ROWS],
    col: usize,
    row: usize,
    color: Color,
}

struct Screen<M> {
    fb: Framebuffer<M>,
    font: &'static Font,
    /// The screen rows above the console's first.
    top: usize,
    cols: usize,
    /// The rows the console draws now, at most `max_rows`.
    rows: usize,
    /// The rows it draws when it has the whole screen below `top`.
    max_rows: usize,
    /// Rows whose pixels may not match the grid, because large text written
    /// since the last scroll covers them or lies on both sides of them.
    stale: Range<usize>,
}

impl<M: Pixels> Console<M> {
    /// A console with no screen, which drops what it is given until
    /// [`Console::attach`]. It is `const` so that a static can hold it:
    /// the grid is too large to build on the kernel's stack.
    #[expect(
        clippy::large_stack_arrays,
        reason = "the kernel only calls this in a static's initializer"
    )]
    pub const fn new() -> Self {
        Self {
            screen: None,
            cells: [BLANK; MAX_COLS * MAX_ROWS],
            col: 0,
            row: 0,
            color: Color::Gray,
        }
    }

    /// Starts drawing to `fb`, and clears it to black. A framebuffer that
    /// can't hold one character cell is dropped untouched, and the console
    /// stays without a screen.
    pub fn attach(&mut self, fb: Framebuffer<M>) {
        self.attach_below(fb, 0);
    }

    /// The framebuffer the console draws to, which others draw the rows
    /// above it to, or `None` without one.
    pub fn framebuffer(&self) -> Option<&Framebuffer<M>> {
        self.screen.as_ref().map(|screen| &screen.fb)
    }

    /// As [`Console::attach`], but the console draws only below the first
    /// `top` rows of the [`grid`], which it leaves to others after the
    /// clear.
    pub fn attach_below(&mut self, fb: Framebuffer<M>, top: usize) {
        let font = Font::pick(fb.height);
        let cols = (fb.width / font.width).min(MAX_COLS);
        let rows = (fb.height / font.height).saturating_sub(top).min(MAX_ROWS);
        // Drawing and scrolling assume at least one cell.
        if cols == 0 || rows == 0 {
            self.screen = None;
            return;
        }
        let len = fb.pixels.len();
        write_pixels(&fb.pixels, 0..len, iter::repeat(0));
        self.cells.fill(BLANK);
        self.col = 0;
        self.row = 0;
        self.screen = Some(Screen {
            fb,
            font,
            top,
            cols,
            rows,
            max_rows: rows,
            stale: 0..0,
        });
    }

    /// How many rows the console draws now, 0 without a screen.
    pub fn rows(&self) -> usize {
        self.screen.as_ref().map_or(0, |screen| screen.rows)
    }

    /// The first line of pixels under the console's first `rows` rows, or
    /// `None` when it has no more rows than that with the whole screen.
    pub fn line_below(&self, rows: usize) -> Option<usize> {
        self.screen
            .as_ref()
            .filter(|screen| rows < screen.max_rows)
            .map(|screen| (screen.top + rows) * screen.font.height)
    }

    /// Leaves the console only its first `rows` rows, with the newest text
    /// in them. The pixels below stay as they are, for the caller to clear
    /// with [`Console::clear_below`]. Does nothing without a screen. Panics
    /// if `rows` is 0 or more than the console has.
    pub fn shrink(&mut self, rows: usize) {
        let Some(screen) = &self.screen else {
            return;
        };
        assert!(
            (1..=screen.rows).contains(&rows),
            "a console of {} rows can't shrink to {rows}",
            screen.rows
        );
        let lost = (self.row + 1).saturating_sub(rows);
        self.scroll(lost, rows);
        self.row -= lost;
        if let Some(screen) = &mut self.screen {
            screen.rows = rows;
        }
    }

    /// Clears the row `below` rows under the console's last to black, whole
    /// lines of pixels, and with the screen's last row the lines under it.
    /// Returns `false`, clearing nothing, past that row. One row a call, so
    /// that a caller can let interrupts in between.
    pub fn clear_below(&self, below: usize) -> bool {
        self.screen
            .as_ref()
            .is_some_and(|screen| screen.clear(screen.rows + below))
    }

    /// Takes back the row under the console's last, cleared to black, after
    /// a [`Console::shrink`]. The text stays where it is. Returns `false`
    /// once the console has the whole screen again.
    pub fn grow(&mut self) -> bool {
        let Some(screen) = &mut self.screen else {
            return false;
        };
        let grew = screen.clear(screen.rows);
        if grew {
            screen.rows += 1;
        }
        grew
    }

    /// Sets the color of the text written from now on.
    pub fn set_color(&mut self, color: Color) {
        self.color = color;
    }

    /// Writes `text` on lines of its own, each glyph `scale` times its size
    /// in both directions, in the current color. Characters past the
    /// screen's width are dropped. The large text isn't kept in the grid, so
    /// it disappears when the console next scrolls. A console with no more
    /// rows than `scale` gets `text` at normal size instead, as a line.
    pub fn write_large(&mut self, text: &str, scale: usize) {
        if self.col != 0 {
            self.newline();
        }
        let glyphs = text.chars().map(|c| {
            u8::try_from(c)
                .ok()
                .filter(|byte| (FIRST_GLYPH..=LAST_GLYPH).contains(byte))
                .unwrap_or(b'?')
        });
        // The large text takes `scale` rows above the cursor's.
        if self
            .screen
            .as_ref()
            .is_some_and(|screen| screen.rows <= scale)
        {
            glyphs.for_each(|byte| self.put(byte));
            self.newline();
            return;
        }
        for _ in 0..scale {
            self.newline();
        }
        let Some(screen) = &mut self.screen else {
            return;
        };
        let top = self.row.saturating_sub(scale);
        let rows = top..top + scale;
        screen.stale = if screen.stale.is_empty() {
            rows
        } else {
            screen.stale.start.min(rows.start)..screen.stale.end.max(rows.end)
        };
        for (i, byte) in glyphs.take(screen.cols / scale).enumerate() {
            screen.draw_large(i * scale, top, byte, self.color, scale);
        }
    }

    fn put(&mut self, byte: u8) {
        let Some(cols) = self.screen.as_ref().map(|screen| screen.cols) else {
            return;
        };
        // Wrap only when the next character arrives, so that a line exactly
        // as wide as the screen doesn't leave an empty row after it.
        if self.col == cols {
            self.newline();
        }
        let cell = Cell {
            byte,
            color: self.color,
        };
        self.cells[self.row * MAX_COLS + self.col] = cell;
        if let Some(screen) = &mut self.screen {
            screen.draw(self.col, self.row, cell);
        }
        self.col += 1;
    }

    fn newline(&mut self) {
        let Some(screen) = &mut self.screen else {
            return;
        };
        self.col = 0;
        if self.row + 1 < screen.rows {
            self.row += 1;
            return;
        }
        let rows = screen.rows;
        self.scroll(1, rows);
    }

    /// Moves the text up by `by` rows, and draws the console's first `rows`
    /// rows as they are then. The rows it empties at the bottom go blank.
    fn scroll(&mut self, by: usize, rows: usize) {
        let Some(screen) = &mut self.screen else {
            return;
        };
        // Only cells that differ from what the row shows need drawing,
        // except on stale rows, which need every cell.
        for row in 0..rows {
            let stale = screen.stale.contains(&row);
            for col in 0..screen.cols {
                let shown = self.cells[row * MAX_COLS + col];
                let next = if row + by < screen.rows {
                    self.cells[(row + by) * MAX_COLS + col]
                } else {
                    BLANK
                };
                if stale || next != shown {
                    screen.draw(col, row, next);
                }
            }
        }
        screen.stale = 0..0;
        let end = screen.rows * MAX_COLS;
        self.cells.copy_within(by * MAX_COLS..end, 0);
        self.cells[end - by * MAX_COLS..end].fill(BLANK);
    }
}

impl<M: Pixels> Default for Console<M> {
    fn default() -> Self {
        Self::new()
    }
}

impl<M: Pixels> fmt::Write for Console<M> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for c in s.chars() {
            match u8::try_from(c) {
                Ok(b'\n') => self.newline(),
                Ok(byte @ FIRST_GLYPH..=LAST_GLYPH) => self.put(byte),
                _ => self.put(b'?'),
            }
        }
        Ok(())
    }
}

impl<M: Pixels> Screen<M> {
    fn draw(&self, col: usize, row: usize, cell: Cell) {
        draw_cell(&self.fb, self.font, col, self.top + row, cell);
    }

    /// Clears the pixel lines of the console's row `row` to black, and those
    /// under the last row with it. Returns `false`, clearing nothing, for a
    /// row past the last.
    fn clear(&self, row: usize) -> bool {
        if row >= self.max_rows {
            return false;
        }
        let line = self.font.height * self.fb.stride;
        let start = (self.top + row) * line;
        let end = if row + 1 == self.max_rows {
            self.fb.pixels.len()
        } else {
            start + line
        };
        write_pixels(&self.fb.pixels, start..end, iter::repeat(0));
        true
    }

    /// Draws `byte` `factor` times its size, from the cell at `col`, `row`.
    fn draw_large(&self, col: usize, row: usize, byte: u8, color: Color, factor: usize) {
        let row = self.top + row;
        let Font { width, height, .. } = *self.font;
        let fg = color.rgb();
        let format = self.fb.format;
        let glyph = self.font.glyph(byte);
        for (y, coverage) in glyph.chunks_exact(width).enumerate() {
            for dy in 0..factor {
                let start = (row * height + y * factor + dy) * self.fb.stride + col * width;
                write_pixels(
                    &self.fb.pixels,
                    start..start + width * factor,
                    coverage
                        .iter()
                        .flat_map(|&alpha| iter::repeat_n(pixel(fg, alpha, format), factor)),
                );
            }
        }
    }
}

/// The columns and rows of the grid a console draws on `fb`, the rows it
/// leaves at the top included.
pub fn grid<M>(fb: &Framebuffer<M>) -> (usize, usize) {
    let font = Font::pick(fb.height);
    (
        (fb.width / font.width).min(MAX_COLS),
        (fb.height / font.height).min(MAX_ROWS),
    )
}

/// Draws `c` in `color` into the cell at `col`, `row` of the [`grid`] on
/// `fb`, as the console would, or `?` for a character it has no glyph for.
/// A cell outside the grid is dropped. It takes `fb` shared, so CPUs can
/// draw their own cells of one framebuffer at once.
pub fn draw_char<M: Pixels>(fb: &Framebuffer<M>, col: usize, row: usize, c: char, color: Color) {
    let (cols, rows) = grid(fb);
    if col >= cols || row >= rows {
        return;
    }
    let byte = u8::try_from(c)
        .ok()
        .filter(|byte| (FIRST_GLYPH..=LAST_GLYPH).contains(byte))
        .unwrap_or(b'?');
    draw_cell(fb, Font::pick(fb.height), col, row, Cell { byte, color });
}

fn draw_cell<M: Pixels>(fb: &Framebuffer<M>, font: &Font, col: usize, row: usize, cell: Cell) {
    let Font { width, height, .. } = *font;
    let fg = cell.color.rgb();
    let glyph = font.glyph(cell.byte);
    for (y, coverage) in glyph.chunks_exact(width).enumerate() {
        let start = (row * height + y) * fb.stride + col * width;
        write_pixels(
            &fb.pixels,
            start..start + width,
            coverage.iter().map(|&alpha| pixel(fg, alpha, fb.format)),
        );
    }
}

/// Writes `pixels` to the indices in `run`, two per 8-byte store, which
/// [`Pixels::store_pair`] only takes at an even index: a run that starts at an
/// odd index writes its first pixel alone, and one with an odd number of pixels
/// after that writes its last alone. On an uncached framebuffer each store is a
/// bus transaction, whatever its width.
fn write_pixels(fb: &impl Pixels, run: Range<usize>, mut pixels: impl Iterator<Item = u32>) {
    let mut index = run.start;
    if index % 2 == 1
        && index < run.end
        && let Some(pixel) = pixels.next()
    {
        fb.store(index, pixel);
        index += 1;
    }
    while index + 2 <= run.end {
        let (Some(low), Some(high)) = (pixels.next(), pixels.next()) else {
            return;
        };
        fb.store_pair(index, u64::from(low) | u64::from(high) << 32);
        index += 2;
    }
    if index < run.end
        && let Some(pixel) = pixels.next()
    {
        fb.store(index, pixel);
    }
}

/// `fg` blended over black by `alpha`, as the four bytes of a pixel in
/// `format` read as a little-endian word.
fn pixel(fg: [u8; 3], alpha: u8, format: PixelFormat) -> u32 {
    let [r, g, b] = fg.map(|channel| scale(channel, alpha));
    u32::from_le_bytes(match format {
        PixelFormat::Rgb => [r, g, b, 0],
        PixelFormat::Bgr => [b, g, r, 0],
    })
}

/// Blends `channel` over the black background by `alpha` out of 255.
fn scale(channel: u8, alpha: u8) -> u8 {
    let blended = u16::from(channel) * u16::from(alpha) / 255;
    u8::try_from(blended).unwrap_or(u8::MAX)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use core::fmt::Write;
    use std::boxed::Box;
    use std::string::String;
    use std::sync::Mutex;
    use std::vec;
    use std::vec::Vec;

    use super::*;

    // Holds 10 columns and 2 rows of the 12 px font.
    const WIDTH: usize = 70;
    const HEIGHT: usize = 32;

    /// Framebuffer memory that panics on the stores the real one can't
    /// take, so that the tests catch them. Behind one lock, not an atomic
    /// per pixel, which made Miri take 20 minutes over these tests.
    #[derive(Debug)]
    struct Memory(Mutex<Vec<u32>>);

    impl Memory {
        fn filled(pixel: u32, len: usize) -> Self {
            Self(Mutex::new(vec![pixel; len]))
        }
    }

    impl Pixels for Memory {
        fn len(&self) -> usize {
            self.0.lock().unwrap().len()
        }

        fn store(&self, index: usize, pixel: u32) {
            self.0.lock().unwrap()[index] = pixel;
        }

        fn store_pair(&self, index: usize, pixels: u64) {
            assert!(index % 2 == 0, "pair stored at odd index {index}");
            let low = u32::try_from(pixels & 0xFFFF_FFFF).unwrap();
            let high = u32::try_from(pixels >> 32).unwrap();
            self.0.lock().unwrap()[index..index + 2].copy_from_slice(&[low, high]);
        }
    }

    // Set in every byte before the console clears the screen.
    const UNCLEARED: u32 = 0xAAAA_AAAA;

    fn console(format: PixelFormat) -> Box<Console<Memory>> {
        sized_console(HEIGHT, format)
    }

    fn sized_console(height: usize, format: PixelFormat) -> Box<Console<Memory>> {
        let mut console = Box::new(Console::new());
        console.attach(Framebuffer {
            pixels: Memory::filled(UNCLEARED, WIDTH * height),
            width: WIDTH,
            height,
            stride: WIDTH,
            format,
        });
        console
    }

    fn text(console: &Console<Memory>, row: usize) -> String {
        let cols = console.screen.as_ref().unwrap().cols;
        let cells = &console.cells[row * MAX_COLS..row * MAX_COLS + cols];
        let line: String = cells.iter().map(|cell| char::from(cell.byte)).collect();
        String::from(line.trim_end())
    }

    fn pixels(console: &Console<Memory>) -> Vec<u32> {
        console
            .screen
            .as_ref()
            .unwrap()
            .fb
            .pixels
            .0
            .lock()
            .unwrap()
            .clone()
    }

    #[test]
    fn picks_the_largest_font_with_40_rows() {
        // QEMU's 1280x800, 1080p, the laptop's 1920x1200, 4K, and a screen
        // too small for 40 rows of any size.
        for (height, cell) in [(800, 16), (1080, 22), (1200, 22), (2160, 43), (100, 16)] {
            assert_eq!(Font::pick(height).height, cell, "screen height {height}");
        }
    }

    #[test]
    fn clears_the_screen_and_draws_in_the_pixel_format() {
        for (format, red) in [(PixelFormat::Rgb, 0), (PixelFormat::Bgr, 2)] {
            let mut console = console(format);
            console.set_color(Color::Red);
            write!(console, "@").unwrap();
            let pixels = pixels(&console);
            assert!(!pixels.contains(&UNCLEARED), "{format:?}: not cleared");
            // Red is 0xF0, 0x50, 0x50, so a drawn pixel has more red than blue.
            assert!(
                pixels
                    .iter()
                    .map(|pixel| pixel.to_le_bytes())
                    .any(|pixel| pixel[red] > pixel[2 - red] && pixel[3] == 0),
                "{format:?}: no red pixel"
            );
        }
    }

    // The 12 px font's cells are 7 pixels wide, so the second column starts
    // at an odd index and its rows need a single store before the pairs.
    #[test]
    fn draws_a_glyph_the_same_at_an_odd_index() {
        let mut even = console(PixelFormat::Bgr);
        write!(even, "@").unwrap();
        let mut odd = console(PixelFormat::Bgr);
        write!(odd, " @").unwrap();
        let (even, odd) = (pixels(&even), pixels(&odd));
        for y in 0..16 {
            let row = y * WIDTH;
            assert_eq!(odd[row + 7..row + 14], even[row..row + 7], "glyph row {y}");
        }
    }

    #[test]
    fn wraps_long_lines_without_an_empty_row() {
        let mut console = console(PixelFormat::Bgr);
        write!(console, "0123456789\nab").unwrap();
        assert_eq!(text(&console, 0), "0123456789");
        assert_eq!(text(&console, 1), "ab");

        let mut console = self::console(PixelFormat::Bgr);
        write!(console, "0123456789x").unwrap();
        assert_eq!(text(&console, 1), "x");
    }

    #[test]
    fn scrolls_the_text_and_the_pixels() {
        let mut scrolled = console(PixelFormat::Bgr);
        write!(scrolled, "a\nb\nc").unwrap();
        assert_eq!(text(&scrolled, 0), "b");
        assert_eq!(text(&scrolled, 1), "c");

        let mut fresh = console(PixelFormat::Bgr);
        write!(fresh, "b\nc").unwrap();
        assert_eq!(pixels(&scrolled), pixels(&fresh));
    }

    // Three rows of the 12 px font, the first left to draw_char.
    #[test]
    fn a_console_below_rows_leaves_them_to_draw_char() {
        let mut below = sized_console(48, PixelFormat::Bgr);
        let fb = below.screen.take().unwrap().fb;
        below.attach_below(fb, 1);
        let fb = &below.screen.as_ref().unwrap().fb;
        draw_char(fb, 0, 0, 'S', Color::Gray);
        draw_char(fb, 10, 0, 'X', Color::Gray);
        write!(below, "a\nb\nc").unwrap();
        assert_eq!(text(&below, 0), "b");

        let mut fresh = sized_console(48, PixelFormat::Bgr);
        write!(fresh, "S\nb\nc").unwrap();
        assert_eq!(pixels(&below), pixels(&fresh));
    }

    #[test]
    fn shrinking_keeps_the_newest_rows() {
        let mut shrunk = sized_console(64, PixelFormat::Bgr);
        write!(shrunk, "a\nb\nc\nd").unwrap();
        shrunk.shrink(2);
        assert_eq!(text(&shrunk, 0), "c");
        assert_eq!(text(&shrunk, 1), "d");
        assert!(shrunk.clear_below(0) && shrunk.clear_below(1));
        assert!(!shrunk.clear_below(2), "cleared below the screen");
        write!(shrunk, "e\nf").unwrap();

        let mut fresh = sized_console(64, PixelFormat::Bgr);
        write!(fresh, "de\nf").unwrap();
        assert_eq!(pixels(&shrunk), pixels(&fresh));
    }

    #[test]
    fn a_line_is_below_the_rows_only_while_others_follow() {
        let mut console = sized_console(64 + 5, PixelFormat::Bgr);
        assert_eq!((console.rows(), console.line_below(2)), (4, Some(32)));
        console.shrink(2);
        assert_eq!((console.rows(), console.line_below(2)), (2, Some(32)));
        assert_eq!(console.line_below(4), None);
        assert_eq!(Console::<Memory>::new().line_below(0), None);
    }

    #[test]
    fn shrinking_leaves_text_that_fits_where_it_is() {
        let mut shrunk = sized_console(64, PixelFormat::Bgr);
        write!(shrunk, "a").unwrap();
        shrunk.shrink(2);
        write!(shrunk, "b\nc").unwrap();
        assert_eq!(text(&shrunk, 0), "ab");
        assert_eq!(text(&shrunk, 1), "c");
    }

    // The 5 lines under the last row aren't a whole row, and are cleared
    // with it.
    #[test]
    fn growing_clears_what_others_drew_and_keeps_the_text() {
        let mut grown = sized_console(64 + 5, PixelFormat::Bgr);
        write!(grown, "a\nb\nc").unwrap();
        grown.shrink(2);
        let fb = grown.framebuffer().unwrap();
        for index in 32 * WIDTH..fb.pixels.len() {
            fb.pixels.store(index, UNCLEARED);
        }
        assert!(grown.grow() && grown.grow());
        assert!(!grown.grow(), "grew past the screen");
        write!(grown, "\nd\ne").unwrap();

        let mut fresh = sized_console(64 + 5, PixelFormat::Bgr);
        write!(fresh, "b\nc\nd\ne").unwrap();
        assert_eq!(pixels(&grown), pixels(&fresh));
    }

    #[test]
    fn scrolls_cells_that_change_only_in_color() {
        let mut scrolled = console(PixelFormat::Bgr);
        scrolled.set_color(Color::Red);
        writeln!(scrolled, "ab").unwrap();
        scrolled.set_color(Color::Gray);
        write!(scrolled, "ab\na").unwrap();

        let mut fresh = console(PixelFormat::Bgr);
        write!(fresh, "ab\na").unwrap();
        assert_eq!(pixels(&scrolled), pixels(&fresh));
    }

    #[test]
    fn large_text_goes_when_the_console_scrolls() {
        // Four rows of the 12 px font.
        let mut scrolled = sized_console(64, PixelFormat::Bgr);
        scrolled.write_large("@", 2);
        write!(scrolled, "x\ny\nz").unwrap();

        let mut fresh = sized_console(64, PixelFormat::Bgr);
        write!(fresh, "\nx\ny\nz").unwrap();
        assert_eq!(pixels(&scrolled), pixels(&fresh));
    }

    #[test]
    fn large_text_from_two_writes_goes_when_the_console_scrolls() {
        // Eight rows of the 12 px font.
        let mut scrolled = sized_console(128, PixelFormat::Bgr);
        scrolled.write_large("@", 2);
        scrolled.write_large("@", 2);
        write!(scrolled, "a\nb\nc\nd\ne").unwrap();

        let mut fresh = sized_console(128, PixelFormat::Bgr);
        write!(fresh, "\n\n\n\na\nb\nc\nd\ne").unwrap();
        assert_eq!(pixels(&scrolled), pixels(&fresh));
    }

    /// Framebuffer memory that fails the test on any store.
    #[derive(Debug)]
    struct Untouchable(usize);

    impl Pixels for Untouchable {
        fn len(&self) -> usize {
            self.0
        }

        fn store(&self, index: usize, _: u32) {
            panic!("pixel {index} stored");
        }

        fn store_pair(&self, index: usize, _: u64) {
            panic!("pixel pair {index} stored");
        }
    }

    // One pixel narrower, then one row shorter, than the 12 px font's 7x16
    // cell.
    #[test]
    fn stays_detached_on_a_framebuffer_smaller_than_a_cell() {
        for (width, height) in [(6, 32), (70, 15)] {
            let mut console = Box::new(Console::new());
            console.attach(Framebuffer {
                pixels: Untouchable(width * height),
                width,
                height,
                stride: width,
                format: PixelFormat::Rgb,
            });
            assert!(console.screen.is_none(), "{width}x{height}");
            write!(console, "a\nb\n").unwrap();
            console.write_large("PASS", 4);
        }
    }

    #[test]
    fn shows_unprintable_characters_as_question_marks() {
        let mut console = console(PixelFormat::Bgr);
        write!(console, "é\tx").unwrap();
        assert_eq!(text(&console, 0), "??x");
    }

    /// Checks that the 7x16 glyph at the top left of `small` appears twice
    /// its size in `large`, from pixel row `top`.
    fn assert_doubled(small: &[u32], large: &[u32], top: usize) {
        for y in 0..16 {
            for x in 0..7 {
                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    let big = large[(top + 2 * y + dy) * WIDTH + 2 * x + dx];
                    assert_eq!(big, small[y * WIDTH + x], "glyph pixel {x}, {y}");
                }
            }
        }
    }

    #[test]
    fn draws_large_text_as_scaled_glyphs() {
        // Four rows of the 12 px font.
        let mut small = sized_console(64, PixelFormat::Bgr);
        write!(small, "@").unwrap();
        let mut large = sized_console(64, PixelFormat::Bgr);
        large.write_large("@", 2);
        write!(large, "x").unwrap();
        assert_doubled(&pixels(&small), &pixels(&large), 0);
        assert_eq!(text(&large, 2), "x");
    }

    #[test]
    fn scrolls_to_make_room_for_large_text() {
        let mut small = sized_console(64, PixelFormat::Bgr);
        write!(small, "@").unwrap();
        let mut large = sized_console(64, PixelFormat::Bgr);
        write!(large, "a\nb\nc\nd").unwrap();
        large.write_large("@", 2);
        assert_eq!(text(&large, 0), "d");
        assert_doubled(&pixels(&small), &pixels(&large), 16);
    }

    // Memory has no pixels past the console, so a store there panics.
    #[test]
    fn writes_large_text_at_normal_size_when_it_doesnt_fit() {
        for rows in [2, 4] {
            let mut console = sized_console(rows * 16, PixelFormat::Bgr);
            console.write_large("PASS", 4);
            assert!(
                (0..rows).any(|row| text(&console, row) == "PASS"),
                "{rows} rows"
            );
        }
    }
}
