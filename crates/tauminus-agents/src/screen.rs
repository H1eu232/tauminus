// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A headless terminal screen: the text an agent pane shows now, and its
//! title, for screen rules (ADR 0037).
//!
//! [`Screen`] interprets the bytes the view gets with the `vte` parser and
//! keeps one `char` per cell. It keeps no colours or attributes, because
//! rules read text only, and no scrollback: a line scrolled off the top is
//! gone, so a rule never reads what the user scrolled to.
//!
//! # What it implements
//!
//! Printing with wide characters and autowrap, the C0 controls a TUI uses
//! (BS, HT, LF, VT, FF, CR, SO, SI), cursor movement, erase in display and
//! line, insert and delete of characters and lines, scroll regions, origin
//! mode, insert mode, tab stops, save and restore of the cursor, the
//! alternate screen (modes 47, 1047, 1049), DEC line drawing in G0 and G1,
//! RIS, DECSTR, DECALN, REP and the title (OSC 0 and 2).
//!
//! Left out on purpose: colours and attributes (SGR is read and dropped),
//! combining marks (a zero-width character is dropped, so `e` plus U+0301
//! reads `e`), left and right margins, double-width lines, and replies to
//! queries. Mode 47 clears the alternate screen on entry like 1047.
//!
//! # Knowing the real terminal
//!
//! A model started with [`Screen::after_loss`] follows a stream it joined
//! midway, so it does not know where the real cursor is, which modes are
//! set, or what the screen shows. [`Screen::in_sync`] stays false until the
//! stream has set each of these itself:
//!
//! - the visible screen: cleared whole by ED 2, by ED 0 from a known top
//!   left cell, by entry to the alternate screen (47, 1047, 1049), RIS or
//!   DECALN;
//! - the cursor: an absolute CUP or HVP once origin mode and, with origin
//!   mode on, the scroll region are known; or RIS, DECALN, DECSTBM, mode 6,
//!   or a restore of a cursor saved while it was known;
//! - origin mode (mode 6), autowrap (mode 7), insert mode (IRM) and the
//!   scroll region (DECSTBM): each when the stream sets it, or all at once
//!   by RIS or DECSTR.
//!
//! A known cursor becomes unknown again when it moves by state the model
//! does not know: a line feed, reverse index, CUU, CUD, CNL, CPL, VPR, IL
//! or DL before the scroll region is known, since the real margins stop or
//! cancel the move; a tab (HT, CHT, CBT) before the tab stops are known,
//! which only RIS or TBC 3 makes them; and printing into the last column
//! before autowrap is known. Setting or clearing one tab stop (HTS, TBC 0)
//! at an unknown cursor makes the tab stops unknown.
//!
//! The character sets are unknown too until the stream designates G0 and
//! G1 and shifts with SI or SO, or sends RIS or DECSTR, or restores a
//! cursor saved while they were known. Printing a character that DEC line
//! drawing maps while the active set is unknown makes the visible screen
//! unknown: the real terminal may show a line instead.
//!
//! A write whose place depends on the cursor or a mode (printing, a line
//! feed, erase in line, insert, delete, scroll, REP, ED 0 and ED 1) while
//! one of them is unknown makes the visible screen unknown again: the text
//! may sit elsewhere on the real screen. ED 2 does not move the cursor, and
//! 1049 saves the cursor without moving it, so neither makes the cursor
//! known. Leaving the alternate screen while the model does not know which
//! screen was shown makes the primary screen unknown. A model made with
//! [`Screen::new`] knows all of it from the start, since the pane starts
//! with the program. The bookkeeping is two bytes and O(1) per sequence.
//!
//! # Cost
//!
//! For a pane of `r` rows and `c` columns the primary screen holds `r * c`
//! cells of 4 bytes, and the alternate screen another `r * c` while it is
//! shown: 40 000 bytes each at 50 x 200. The parser holds at most
//! [`OSC_BUFFER`] bytes of an OSC string and the title at most
//! [`MAX_TITLE`] bytes. [`Screen::feed`] is O(n) for n bytes plus the grid
//! work each sequence asks for: O(r + k * c) to scroll or insert k lines,
//! since rows move as pointers; O(r * c) at most to erase; O(c) for REP,
//! which repeats at most one row of characters.

use tauminus_domain::TerminalSize;
use unicode_width::UnicodeWidthChar;
use vte::{Params, Parser, Perform};

/// Bytes of one OSC string the parser keeps; the rest is dropped.
pub const OSC_BUFFER: usize = 1024;
/// Longest title kept, in bytes.
pub const MAX_TITLE: usize = 256;

/// The cell right of a wide character.
const WIDE_TAIL: char = '\0';
const BLANK: char = ' ';
/// Columns between the default tab stops.
const TAB_WIDTH: usize = 8;

/// Rows of cells. A scroll rotates the row pointers, so it costs O(rows)
/// plus the rows it blanks, whatever the width.
type Grid = Vec<Box<[char]>>;

fn blank_grid(rows: usize, cols: usize) -> Grid {
    (0..rows)
        .map(|_| vec![BLANK; cols].into_boxed_slice())
        .collect()
}

/// The text of one agent pane: a grid of cells with no scrollback, and the
/// title.
pub struct Screen {
    parser: Parser<OSC_BUFFER>,
    term: Term,
}

impl std::fmt::Debug for Screen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Screen")
            .field("rows", &self.term.rows)
            .field("cols", &self.term.cols)
            .field("alternate", &self.term.alternate.is_some())
            .finish_non_exhaustive()
    }
}

impl Screen {
    /// A blank screen of `size`, matching a terminal the program starts in.
    /// O(rows * cols).
    pub fn new(size: TerminalSize) -> Self {
        Self {
            parser: Parser::new(),
            term: Term::new(size),
        }
    }

    /// A blank screen of `size` for a stream that lost output: it knows
    /// nothing of the real cursor, modes or screen until the stream sets
    /// them, which [`Screen::in_sync`] reports. O(rows * cols).
    pub fn after_loss(size: TerminalSize) -> Self {
        let mut term = Term::new(size);
        term.forget();
        Self {
            parser: Parser::new(),
            term,
        }
    }

    /// Interprets `bytes`. A sequence or a UTF-8 character split across two
    /// calls is joined. O(n) for n bytes, plus the grid work each sequence
    /// asks for.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.term, bytes);
    }

    /// Changes the grid size. Rows below the cursor go first when the grid
    /// shrinks, then rows from the top; columns are cut or padded, with no
    /// reflow. The program redraws after it hears of the new size.
    /// O(rows * cols).
    pub fn resize(&mut self, size: TerminalSize) {
        self.term.resize(size);
    }

    /// Clears everything, as RIS does, and forgets any half-read sequence.
    pub fn reset(&mut self) {
        self.parser = Parser::new();
        self.term.reset();
    }

    pub fn size(&self) -> TerminalSize {
        self.term.size
    }

    /// The last title an OSC 0 or OSC 2 set, without control characters.
    pub fn title(&self) -> &str {
        &self.term.title
    }

    /// Whether the alternate screen is shown.
    pub fn is_alternate(&self) -> bool {
        self.term.alternate.is_some()
    }

    /// How many times the whole visible screen was cleared: ED 2, ED 0 from
    /// the top left cell, RIS, entry to the alternate screen, DECALN. After
    /// lost output, a clear means the screen is whole again.
    pub fn clears(&self) -> u64 {
        self.term.clears
    }

    /// Whether the grid matches the real terminal: the visible screen was
    /// cleared whole and the cursor, origin mode, autowrap, insert mode and
    /// the scroll region are all known (see the module docs). Always true
    /// for a [`Screen::new`]. O(1).
    pub fn in_sync(&self) -> bool {
        self.term.known.in_sync(self.term.screen_index())
    }

    /// Row `row` (0 is the top) without trailing blanks. O(cols).
    pub fn row_text(&self, row: usize) -> String {
        let mut out = String::new();
        self.term.push_row(row, &mut out);
        out
    }

    /// Every row joined with `\n`, trailing blanks cut. O(rows * cols).
    pub fn text(&self) -> String {
        let mut out = String::new();
        for row in 0..self.term.rows {
            if row > 0 {
                out.push('\n');
            }
            self.term.push_row(row, &mut out);
        }
        out
    }

    /// Fills `tail` with the last `max` rows that hold text, top to bottom.
    /// O(rows * cols) in the worst case: it stops once it has `max`.
    pub fn tail(&self, max: usize, tail: &mut Tail) {
        tail.clear();
        let mut kept: Vec<usize> = Vec::with_capacity(max);
        for row in (0..self.term.rows).rev() {
            if kept.len() == max {
                break;
            }
            if self.term.row_has_text(row) {
                kept.push(row);
            }
        }
        for row in kept.into_iter().rev() {
            if !tail.text.is_empty() {
                tail.text.push('\n');
            }
            tail.starts.push(tail.text.len());
            self.term.push_row(row, &mut tail.text);
        }
    }

    /// Heap bytes the grid holds now, for the memory check.
    pub fn heap_bytes(&self) -> usize {
        self.term.heap_bytes()
    }
}

/// The last rows of a screen that hold text, joined with `\n`, and where
/// each starts. Kept between evaluations so they reuse its buffers.
#[derive(Debug, Default, Clone)]
pub struct Tail {
    text: String,
    starts: Vec<usize>,
}

impl Tail {
    pub fn clear(&mut self) {
        self.text.clear();
        self.starts.clear();
    }

    /// The last `n` rows, or all of them when there are fewer; empty for
    /// 0. O(1).
    pub fn last(&self, n: usize) -> &str {
        let count = self.starts.len();
        if n == 0 {
            return "";
        }
        if n >= count {
            return &self.text;
        }
        &self.text[self.starts[count - n]..]
    }

    pub fn rows(&self) -> usize {
        self.starts.len()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Charset {
    #[default]
    Ascii,
    /// DEC Special Graphics: line drawing.
    Lines,
}

impl Charset {
    fn map(self, c: char) -> char {
        if self == Self::Ascii {
            return c;
        }
        match c {
            '`' => '◆',
            'a' => '▒',
            'f' => '°',
            'g' => '±',
            'j' => '┘',
            'k' => '┐',
            'l' => '┌',
            'm' => '└',
            'n' => '┼',
            'o' => '⎺',
            'p' => '⎻',
            'q' => '─',
            'r' => '⎼',
            's' => '⎽',
            't' => '├',
            'u' => '┤',
            'v' => '┴',
            'w' => '┬',
            'x' => '│',
            'y' => '≤',
            'z' => '≥',
            '{' => 'π',
            '|' => '≠',
            '}' => '£',
            '~' => '·',
            other => other,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Cursor {
    row: usize,
    col: usize,
    /// The last column was written and autowrap is on: the next printed
    /// character goes to the start of the next line.
    wrap: bool,
}

/// What DECSC keeps.
#[derive(Debug, Clone, Copy, Default)]
struct Saved {
    cursor: Cursor,
    origin: bool,
    autowrap: bool,
    charsets: [Charset; 2],
    shift: usize,
    /// The cursor, origin mode and autowrap were known when saved.
    known: bool,
    /// Which of G0, G1 and the shift were known when saved: the
    /// [`Known::CHARSETS`] bits.
    charsets_known: u16,
}

/// Which parts of the model are known to match the real terminal, one bit
/// each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Known(u16);

impl Known {
    /// The primary screen was cleared whole; the alternate one is the next
    /// bit.
    const CLEARED: u16 = 1;
    const CURSOR: u16 = 1 << 2;
    const ORIGIN: u16 = 1 << 3;
    const REGION: u16 = 1 << 4;
    const AUTOWRAP: u16 = 1 << 5;
    const INSERT: u16 = 1 << 6;
    /// Which screen is shown. Unknown after lost output, so leaving the
    /// alternate screen may show a primary screen the model never saw.
    const SCREEN: u16 = 1 << 7;
    /// The tab stops. Not needed for [`Known::in_sync`]: a tab while they
    /// are unknown makes the cursor unknown instead.
    const TABS: u16 = 1 << 8;
    /// What G0 and G1 hold, and which of them SI or SO selected. Not needed
    /// for [`Known::in_sync`]: printing a character DEC line drawing maps
    /// while the active set is unknown makes the screen unknown instead.
    const G0: u16 = 1 << 9;
    const G1: u16 = 1 << 10;
    const SHIFT: u16 = 1 << 11;
    const CHARSETS: u16 = Self::G0 | Self::G1 | Self::SHIFT;
    const MODES: u16 = Self::ORIGIN | Self::REGION | Self::AUTOWRAP | Self::INSERT;
    /// Where the next write lands.
    const PLACEMENT: u16 = Self::CURSOR | Self::MODES;
    const ALL: Self = Self(u16::MAX);
    const NONE: Self = Self(0);

    /// The cleared bit of the primary (0) or the alternate (1) screen.
    fn cleared(screen: usize) -> u16 {
        Self::CLEARED << screen
    }

    fn has(self, bits: u16) -> bool {
        self.0 & bits == bits
    }

    fn set(&mut self, bits: u16, on: bool) {
        if on {
            self.0 |= bits;
        } else {
            self.0 &= !bits;
        }
    }

    fn in_sync(self, screen: usize) -> bool {
        self.has(Self::cleared(screen) | Self::PLACEMENT)
    }
}

struct Term {
    size: TerminalSize,
    rows: usize,
    cols: usize,
    primary: Grid,
    /// The alternate screen while it is shown; dropped when the program
    /// leaves it, since entry clears it.
    alternate: Option<Grid>,
    cursor: Cursor,
    /// DECSC for the primary and the alternate screen.
    saved: [Option<Saved>; 2],
    /// The primary cursor mode 1049 saved on entry.
    saved_1049: Option<Saved>,
    top: usize,
    bottom: usize,
    origin: bool,
    autowrap: bool,
    insert: bool,
    tabs: Vec<bool>,
    charsets: [Charset; 2],
    shift: usize,
    title: String,
    last: Option<char>,
    clears: u64,
    known: Known,
}

impl Term {
    fn new(size: TerminalSize) -> Self {
        let rows = usize::from(size.rows());
        let cols = usize::from(size.cols());
        Self {
            size,
            rows,
            cols,
            primary: blank_grid(rows, cols),
            alternate: None,
            cursor: Cursor::default(),
            saved: [None, None],
            saved_1049: None,
            top: 0,
            bottom: rows - 1,
            origin: false,
            autowrap: true,
            insert: false,
            tabs: default_tabs(cols),
            charsets: [Charset::Ascii; 2],
            shift: 0,
            title: String::new(),
            last: None,
            clears: 0,
            known: Known::ALL,
        }
    }

    /// Forgets what the real terminal holds, for a stream joined midway.
    /// The saved cursors are unknown too: a restore before a save brings
    /// back a cursor the model never saw.
    fn forget(&mut self) {
        self.known = Known::NONE;
        let unknown = Some(Saved {
            known: false,
            charsets_known: 0,
            ..self.save()
        });
        self.saved = [unknown; 2];
        self.saved_1049 = unknown;
    }

    /// A write whose place depends on the cursor or the modes: while one of
    /// them is unknown, the visible screen is no longer known to be whole.
    fn placed_write(&mut self) {
        if !self.known.has(Known::PLACEMENT) {
            self.known.set(Known::cleared(self.screen_index()), false);
        }
    }

    /// A cursor move whose result depends on `state` (the scroll region,
    /// the tab stops, autowrap): while that is unknown, so is the cursor,
    /// even when it was known before the move.
    fn moved_by(&mut self, state: u16) {
        if !self.known.has(state) {
            self.known.set(Known::CURSOR, false);
        }
    }

    /// Sets or clears the tab stop under the cursor: at an unknown column
    /// the stops become unknown.
    fn set_tab(&mut self, on: bool) {
        if !self.known.has(Known::CURSOR) {
            self.known.set(Known::TABS, false);
        }
        let col = self.cursor.col;
        self.tabs[col] = on;
    }

    /// TBC: 0 clears the stop under the cursor, 3 clears them all.
    fn clear_tabs(&mut self, how: u16) {
        match how {
            0 => self.set_tab(false),
            3 => {
                self.tabs.fill(false);
                self.known.set(Known::TABS, true);
            }
            _ => {}
        }
    }

    /// Whether `c` prints as the real terminal shows it: the active set is
    /// known, or both sets are known and the same, or no set maps `c`.
    fn maps_as_known(&self, c: char) -> bool {
        let active = if self.shift == 0 {
            Known::G0
        } else {
            Known::G1
        };
        self.known.has(Known::SHIFT | active)
            || (self.known.has(Known::G0 | Known::G1) && self.charsets[0] == self.charsets[1])
            || Charset::Lines.map(c) == c
    }

    /// An absolute cursor position is real once origin mode, and with it
    /// on the scroll region, are known.
    fn cursor_set_absolute(&mut self) {
        let known =
            self.known.has(Known::ORIGIN) && (!self.origin || self.known.has(Known::REGION));
        self.known.set(Known::CURSOR, known);
    }

    fn reset(&mut self) {
        let title = std::mem::take(&mut self.title);
        let clears = self.clears + 1;
        *self = Self::new(self.size);
        self.title = title;
        self.clears = clears;
    }

    fn heap_bytes(&self) -> usize {
        let grid = |grid: &Grid| {
            grid.capacity() * size_of::<Box<[char]>>()
                + grid.iter().map(|row| size_of_val(&**row)).sum::<usize>()
        };
        grid(&self.primary)
            + self.alternate.as_ref().map_or(0, grid)
            + self.tabs.capacity()
            + self.title.capacity()
    }

    fn grid(&self) -> &[Box<[char]>] {
        self.alternate.as_deref().unwrap_or(&self.primary)
    }

    fn grid_mut(&mut self) -> &mut [Box<[char]>] {
        match self.alternate.as_mut() {
            Some(alternate) => alternate,
            None => &mut self.primary,
        }
    }

    fn row(&self, row: usize) -> &[char] {
        &self.grid()[row]
    }

    fn row_mut(&mut self, row: usize) -> &mut [char] {
        &mut self.grid_mut()[row]
    }

    fn row_has_text(&self, row: usize) -> bool {
        self.row(row).iter().any(|&c| c != BLANK && c != WIDE_TAIL)
    }

    fn push_row(&self, row: usize, out: &mut String) {
        let start = out.len();
        out.extend(self.row(row).iter().filter(|&&c| c != WIDE_TAIL));
        let kept = out[start..].trim_end_matches(BLANK).len();
        out.truncate(start + kept);
    }

    fn screen_index(&self) -> usize {
        usize::from(self.alternate.is_some())
    }

    // Printing.

    fn print_char(&mut self, c: char) {
        let c = self.charsets[self.shift].map(c);
        // Zero width (combining marks, joiners) and controls: dropped.
        let Some(width @ 1..=2) = c.width() else {
            return;
        };
        if width > self.cols {
            return;
        }
        if self.cursor.wrap || self.cursor.col + width >= self.cols {
            // Whether it wraps, and where the cursor stops.
            self.moved_by(Known::AUTOWRAP);
        }
        if self.cursor.wrap && self.autowrap {
            self.cursor.col = 0;
            self.linefeed();
        }
        self.cursor.wrap = false;
        if self.cursor.col + width > self.cols {
            // A wide character in the last column: it wraps, or with
            // autowrap off it takes the last two columns.
            if self.autowrap {
                let (row, col) = (self.cursor.row, self.cursor.col);
                self.erase_cells(row, col, self.cols);
                self.cursor.col = 0;
                self.linefeed();
            } else {
                self.cursor.col = self.cols - width;
            }
        }
        let (row, col) = (self.cursor.row, self.cursor.col);
        if self.insert {
            self.insert_cells(row, col, width);
        }
        self.split_wide(row, col);
        self.split_wide(row, col + width - 1);
        let line = self.row_mut(row);
        line[col] = c;
        if width == 2 {
            line[col + 1] = WIDE_TAIL;
        }
        if col + width >= self.cols {
            self.cursor.col = self.cols - 1;
            self.cursor.wrap = self.autowrap;
        } else {
            self.cursor.col = col + width;
        }
        self.last = Some(c);
    }

    /// Blanks both halves of a wide character that cell `col` is part of.
    fn split_wide(&mut self, row: usize, col: usize) {
        let cols = self.cols;
        let line = self.row_mut(row);
        if line[col] == WIDE_TAIL {
            line[col] = BLANK;
            if col > 0 {
                line[col - 1] = BLANK;
            }
        } else if col + 1 < cols && line[col + 1] == WIDE_TAIL {
            line[col + 1] = BLANK;
        }
    }

    /// Blanks columns `from..to` of `row`, and the other half of a wide
    /// character cut at either end.
    fn erase_cells(&mut self, row: usize, from: usize, to: usize) {
        let to = to.min(self.cols);
        if from >= to {
            return;
        }
        self.split_wide(row, from);
        self.split_wide(row, to - 1);
        self.row_mut(row)[from..to].fill(BLANK);
    }

    fn erase_rows(&mut self, from: usize, to: usize) {
        for line in &mut self.grid_mut()[from..to] {
            line.fill(BLANK);
        }
    }

    fn insert_cells(&mut self, row: usize, col: usize, count: usize) {
        let cols = self.cols;
        let count = count.min(cols - col);
        self.split_wide(row, col);
        self.split_wide(row, cols - 1);
        let line = self.row_mut(row);
        line.copy_within(col..cols - count, col + count);
        line[col..col + count].fill(BLANK);
        // A wide character pushed to the last column lost its tail.
        if is_wide_head(line, cols - 1) {
            line[cols - 1] = BLANK;
        }
    }

    fn delete_cells(&mut self, row: usize, col: usize, count: usize) {
        let cols = self.cols;
        let count = count.min(cols - col);
        self.split_wide(row, col);
        self.split_wide(row, col + count - 1);
        let line = self.row_mut(row);
        line.copy_within(col + count..cols, col);
        line[cols - count..].fill(BLANK);
        if line[col] == WIDE_TAIL {
            line[col] = BLANK;
        }
    }

    // Lines and scrolling.

    fn linefeed(&mut self) {
        // At the bottom margin it scrolls instead of moving.
        self.moved_by(Known::REGION);
        self.cursor.wrap = false;
        if self.cursor.row == self.bottom {
            self.scroll_up(self.top, self.bottom, 1);
        } else if self.cursor.row + 1 < self.rows {
            self.cursor.row += 1;
        }
    }

    fn reverse_index(&mut self) {
        self.moved_by(Known::REGION);
        self.cursor.wrap = false;
        if self.cursor.row == self.top {
            self.scroll_down(self.top, self.bottom, 1);
        } else if self.cursor.row > 0 {
            self.cursor.row -= 1;
        }
    }

    /// Moves rows `top..=bottom` up by `count`; the ones scrolled off are
    /// gone. O((bottom - top) + count * cols): the rows rotate and only the
    /// `count` new ones are blanked.
    fn scroll_up(&mut self, top: usize, bottom: usize, count: usize) {
        let region = &mut self.grid_mut()[top..=bottom];
        let count = count.min(region.len());
        region.rotate_left(count);
        let kept = region.len() - count;
        for line in &mut region[kept..] {
            line.fill(BLANK);
        }
    }

    /// [`Self::scroll_up`] the other way, at the same cost.
    fn scroll_down(&mut self, top: usize, bottom: usize, count: usize) {
        let region = &mut self.grid_mut()[top..=bottom];
        let count = count.min(region.len());
        region.rotate_right(count);
        for line in &mut region[..count] {
            line.fill(BLANK);
        }
    }

    /// IL, or DL with `insert` false: inside the region they move the rows
    /// from the cursor's down and put the cursor in the first column;
    /// outside it they do nothing, not even move the cursor.
    fn insert_or_delete_lines(&mut self, count: usize, insert: bool) {
        self.moved_by(Known::REGION);
        if !self.in_region() {
            return;
        }
        let row = self.cursor.row;
        if insert {
            self.scroll_down(row, self.bottom, count);
        } else {
            self.scroll_up(row, self.bottom, count);
        }
        self.cursor.col = 0;
        self.cursor.wrap = false;
    }

    fn in_region(&self) -> bool {
        (self.top..=self.bottom).contains(&self.cursor.row)
    }

    // Cursor movement.

    fn goto(&mut self, row: usize, col: usize) {
        let (low, high) = if self.origin {
            (self.top, self.bottom)
        } else {
            (0, self.rows - 1)
        };
        self.cursor = Cursor {
            row: (low + row).min(high),
            col: col.min(self.cols - 1),
            wrap: false,
        };
    }

    fn goto_row(&mut self, row: usize) {
        let col = self.cursor.col;
        self.goto(row, col);
        self.cursor.col = col;
    }

    /// Stops at the top margin when it starts below it.
    fn up(&mut self, count: usize) {
        self.moved_by(Known::REGION);
        let floor = if self.cursor.row >= self.top {
            self.top
        } else {
            0
        };
        self.cursor.row = self.cursor.row.saturating_sub(count).max(floor);
        self.cursor.wrap = false;
    }

    /// Stops at the bottom margin when it starts above it.
    fn down(&mut self, count: usize) {
        self.moved_by(Known::REGION);
        let ceiling = if self.cursor.row <= self.bottom {
            self.bottom
        } else {
            self.rows - 1
        };
        self.cursor.row = self.cursor.row.saturating_add(count).min(ceiling);
        self.cursor.wrap = false;
    }

    fn right(&mut self, count: usize) {
        self.cursor.col = self.cursor.col.saturating_add(count).min(self.cols - 1);
        self.cursor.wrap = false;
    }

    fn left(&mut self, count: usize) {
        self.cursor.col = self.cursor.col.saturating_sub(count);
        self.cursor.wrap = false;
    }

    fn tab_forward(&mut self, count: usize) {
        self.moved_by(Known::TABS);
        for _ in 0..count.min(self.cols) {
            let next = (self.cursor.col + 1..self.cols).find(|&col| self.tabs[col]);
            self.cursor.col = next.unwrap_or(self.cols - 1);
        }
        self.cursor.wrap = false;
    }

    fn tab_back(&mut self, count: usize) {
        self.moved_by(Known::TABS);
        for _ in 0..count.min(self.cols) {
            let previous = (0..self.cursor.col).rev().find(|&col| self.tabs[col]);
            self.cursor.col = previous.unwrap_or(0);
        }
        self.cursor.wrap = false;
    }

    // Modes and state.

    fn save(&self) -> Saved {
        Saved {
            cursor: self.cursor,
            origin: self.origin,
            autowrap: self.autowrap,
            charsets: self.charsets,
            shift: self.shift,
            known: self
                .known
                .has(Known::CURSOR | Known::ORIGIN | Known::AUTOWRAP),
            charsets_known: self.known.0 & Known::CHARSETS,
        }
    }

    fn restore(&mut self, saved: Option<Saved>) {
        // No save, or one DECSTR or RIS cleared: the defaults, known.
        let saved = saved.unwrap_or(Saved {
            autowrap: true,
            known: true,
            charsets_known: Known::CHARSETS,
            ..Saved::default()
        });
        self.known
            .set(Known::CURSOR | Known::ORIGIN | Known::AUTOWRAP, saved.known);
        self.known.set(Known::CHARSETS, false);
        self.known.set(saved.charsets_known, true);
        self.cursor = saved.cursor;
        self.cursor.row = self.cursor.row.min(self.rows - 1);
        self.cursor.col = self.cursor.col.min(self.cols - 1);
        self.origin = saved.origin;
        self.autowrap = saved.autowrap;
        self.charsets = saved.charsets;
        self.shift = saved.shift;
    }

    fn enter_alternate(&mut self, save_cursor: bool) {
        if save_cursor {
            self.saved_1049 = Some(self.save());
        }
        if self.alternate.is_none() {
            self.alternate = Some(blank_grid(self.rows, self.cols));
        } else {
            self.erase_rows(0, self.rows);
        }
        self.saved[1] = None;
        self.clears += 1;
        self.known.set(Known::cleared(1) | Known::SCREEN, true);
    }

    fn leave_alternate(&mut self, restore_cursor: bool) {
        if !self.known.has(Known::SCREEN) {
            // The real terminal may have been on the alternate screen, and
            // now shows a primary screen the model never saw.
            self.known.set(Known::SCREEN, true);
            self.known.set(Known::cleared(0), false);
            if restore_cursor {
                self.known.set(Known::CURSOR, false);
            }
        }
        if self.alternate.take().is_none() {
            return;
        }
        if restore_cursor {
            let saved = self.saved_1049.take();
            self.restore(saved);
        }
    }

    fn set_private_mode(&mut self, mode: u16, on: bool) {
        match mode {
            6 => {
                self.origin = on;
                self.known.set(Known::ORIGIN, true);
                self.goto(0, 0);
                self.cursor_set_absolute();
            }
            7 => {
                self.autowrap = on;
                self.known.set(Known::AUTOWRAP, true);
            }
            47 | 1047 => {
                if on {
                    self.enter_alternate(false);
                } else {
                    self.leave_alternate(false);
                }
            }
            1048 => {
                if on {
                    self.saved[self.screen_index()] = Some(self.save());
                } else {
                    let saved = self.saved[self.screen_index()];
                    self.restore(saved);
                }
            }
            1049 => {
                if on {
                    self.enter_alternate(true);
                } else {
                    self.leave_alternate(true);
                }
            }
            _ => {}
        }
    }

    fn soft_reset(&mut self) {
        self.origin = false;
        self.autowrap = true;
        self.insert = false;
        self.top = 0;
        self.bottom = self.rows - 1;
        self.charsets = [Charset::Ascii; 2];
        self.shift = 0;
        self.saved[self.screen_index()] = None;
        self.cursor.wrap = false;
        self.known.set(Known::MODES | Known::CHARSETS, true);
    }

    fn resize(&mut self, size: TerminalSize) {
        let rows = usize::from(size.rows());
        let cols = usize::from(size.cols());
        // Rows below the cursor go first, then rows from the top, so the
        // cursor's row stays on screen.
        let below = self.rows - 1 - self.cursor.row;
        let cut = self.rows.saturating_sub(rows);
        let from_top = cut.saturating_sub(below);
        let (old_rows, old_cols) = (self.rows, self.cols);
        let reshape = |old: &Grid| -> Grid {
            let mut grid = blank_grid(rows, cols);
            let keep_cols = old_cols.min(cols);
            for (target, source) in grid.iter_mut().zip(&old[from_top.min(old_rows)..]) {
                target[..keep_cols].copy_from_slice(&source[..keep_cols]);
                // A wide character cut in half at the new right edge.
                if keep_cols < old_cols
                    && target[keep_cols - 1] != WIDE_TAIL
                    && source[keep_cols] == WIDE_TAIL
                {
                    target[keep_cols - 1] = BLANK;
                }
            }
            grid
        };
        self.primary = reshape(&self.primary);
        if let Some(alternate) = &self.alternate {
            self.alternate = Some(reshape(alternate));
        }
        self.size = size;
        self.rows = rows;
        self.cols = cols;
        self.cursor.row = self.cursor.row.saturating_sub(from_top).min(rows - 1);
        self.cursor.col = self.cursor.col.min(cols - 1);
        self.cursor.wrap = false;
        self.top = 0;
        self.bottom = rows - 1;
        let mut tabs = default_tabs(cols);
        let keep = old_cols.min(cols);
        tabs[..keep].copy_from_slice(&self.tabs[..keep]);
        self.tabs = tabs;
    }

    fn erase_display(&mut self, how: u16) {
        let (row, col) = (self.cursor.row, self.cursor.col);
        match how {
            0 => {
                self.placed_write();
                if row == 0 && col == 0 {
                    self.clears += 1;
                    if self.known.has(Known::CURSOR) {
                        self.known.set(Known::cleared(self.screen_index()), true);
                    }
                }
                self.erase_cells(row, col, self.cols);
                self.erase_rows(row + 1, self.rows);
            }
            1 => {
                self.placed_write();
                self.erase_rows(0, row);
                self.erase_cells(row, 0, col + 1);
            }
            2 => {
                self.erase_rows(0, self.rows);
                self.clears += 1;
                self.known.set(Known::cleared(self.screen_index()), true);
            }
            // 3 erases scrollback, which there is none of.
            _ => {}
        }
    }

    fn erase_line(&mut self, how: u16) {
        let (row, col) = (self.cursor.row, self.cursor.col);
        match how {
            0 => self.erase_cells(row, col, self.cols),
            1 => self.erase_cells(row, 0, col + 1),
            2 => self.erase_cells(row, 0, self.cols),
            _ => {}
        }
    }
}

fn is_wide_head(line: &[char], col: usize) -> bool {
    line.get(col).is_some_and(|c| c.width() == Some(2))
}

fn default_tabs(cols: usize) -> Vec<bool> {
    (0..cols)
        .map(|col| col > 0 && col % TAB_WIDTH == 0)
        .collect()
}

/// Parameter `index`, with 0 or absent read as `default`.
fn param(params: &Params, index: usize, default: u16) -> u16 {
    params
        .iter()
        .nth(index)
        .and_then(|values| values.first().copied())
        .filter(|&value| value != 0)
        .unwrap_or(default)
}

fn count(params: &Params, index: usize) -> usize {
    usize::from(param(params, index, 1))
}

impl Perform for Term {
    fn print(&mut self, c: char) {
        self.placed_write();
        if !self.maps_as_known(c) {
            // The real terminal may show a line drawing character here.
            self.known.set(Known::cleared(self.screen_index()), false);
        }
        self.print_char(c);
    }

    fn execute(&mut self, byte: u8) {
        if matches!(byte, 0x0a..=0x0c) {
            // A line feed on the bottom row scrolls.
            self.placed_write();
        }
        match byte {
            0x08 => self.left(1),
            0x09 => self.tab_forward(1),
            0x0a..=0x0c => self.linefeed(),
            0x0d => {
                self.cursor.col = 0;
                self.cursor.wrap = false;
            }
            0x0e | 0x0f => {
                self.shift = usize::from(byte == 0x0e);
                self.known.set(Known::SHIFT, true);
            }
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        if ignore {
            return;
        }
        if let ([], '@' | 'K' | 'L' | 'M' | 'P' | 'S' | 'T' | 'X' | 'b') = (intermediates, action) {
            self.placed_write();
        }
        let (row, col) = (self.cursor.row, self.cursor.col);
        match (intermediates, action) {
            ([], '@') => self.insert_cells(row, col, count(params, 0)),
            ([], 'A') => self.up(count(params, 0)),
            ([], 'B' | 'e') => self.down(count(params, 0)),
            ([], 'C' | 'a') => self.right(count(params, 0)),
            ([], 'D') => self.left(count(params, 0)),
            ([], 'E') => {
                self.down(count(params, 0));
                self.cursor.col = 0;
            }
            ([], 'F') => {
                self.up(count(params, 0));
                self.cursor.col = 0;
            }
            ([], 'G' | '`') => {
                self.cursor.col = (count(params, 0) - 1).min(self.cols - 1);
                self.cursor.wrap = false;
            }
            ([], 'H' | 'f') => {
                self.goto(count(params, 0) - 1, count(params, 1) - 1);
                self.cursor_set_absolute();
            }
            ([], 'I') => self.tab_forward(count(params, 0)),
            ([], 'J') => self.erase_display(param(params, 0, 0)),
            ([], 'K') => self.erase_line(param(params, 0, 0)),
            ([], 'L') => self.insert_or_delete_lines(count(params, 0), true),
            ([], 'M') => self.insert_or_delete_lines(count(params, 0), false),
            ([], 'P') => self.delete_cells(row, col, count(params, 0)),
            ([], 'S') => self.scroll_up(self.top, self.bottom, count(params, 0)),
            ([], 'T') if params.len() <= 1 => {
                self.scroll_down(self.top, self.bottom, count(params, 0));
            }
            ([], 'X') => {
                let to = col.saturating_add(count(params, 0));
                self.erase_cells(row, col, to);
            }
            ([], 'Z') => self.tab_back(count(params, 0)),
            ([], 'b') => {
                if let Some(last) = self.last {
                    // At most one row of repeats: TUIs repeat a character
                    // to draw a rule or a box edge, and a larger count from
                    // a 9-byte sequence would cost a screen of prints.
                    for _ in 0..count(params, 0).min(self.cols) {
                        self.print_char(last);
                    }
                }
            }
            ([], 'd') => self.goto_row(count(params, 0) - 1),
            ([], 'g') => self.clear_tabs(param(params, 0, 0)),
            ([], 'h' | 'l') => {
                if params.iter().any(|p| p.first() == Some(&4)) {
                    self.insert = action == 'h';
                    self.known.set(Known::INSERT, true);
                }
            }
            ([b'?'], 'h' | 'l') => {
                for mode in params.iter().filter_map(|p| p.first().copied()) {
                    self.set_private_mode(mode, action == 'h');
                }
            }
            ([], 'r') => {
                let top = count(params, 0) - 1;
                let bottom = usize::from(param(params, 1, self.size.rows())) - 1;
                let bottom = bottom.min(self.rows - 1);
                if top < bottom {
                    self.top = top;
                    self.bottom = bottom;
                    self.known.set(Known::REGION, true);
                    self.goto(0, 0);
                    self.cursor_set_absolute();
                }
            }
            ([], 's') => {
                self.saved[self.screen_index()] = Some(self.save());
            }
            ([], 'u') => {
                let saved = self.saved[self.screen_index()];
                self.restore(saved);
            }
            ([b'!'], 'p') => self.soft_reset(),
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], ignore: bool, byte: u8) {
        if ignore {
            return;
        }
        if let ([], b'D' | b'E' | b'M') = (intermediates, byte) {
            self.placed_write();
        }
        match (intermediates, byte) {
            ([], b'7') => self.saved[self.screen_index()] = Some(self.save()),
            ([], b'8') => {
                let saved = self.saved[self.screen_index()];
                self.restore(saved);
            }
            ([], b'D') => self.linefeed(),
            ([], b'E') => {
                self.cursor.col = 0;
                self.linefeed();
            }
            ([], b'M') => self.reverse_index(),
            ([], b'H') => self.set_tab(true),
            ([], b'c') => self.reset(),
            ([b'#'], b'8') => {
                self.top = 0;
                self.bottom = self.rows - 1;
                self.origin = false;
                for line in self.grid_mut() {
                    line.fill('E');
                }
                self.cursor = Cursor::default();
                self.clears += 1;
                let cleared = Known::cleared(self.screen_index());
                self.known.set(
                    Known::REGION | Known::ORIGIN | Known::CURSOR | cleared,
                    true,
                );
            }
            ([set @ (b'(' | b')')], designation) => {
                let charset = if designation == b'0' {
                    Charset::Lines
                } else {
                    Charset::Ascii
                };
                let index = usize::from(*set == b')');
                self.charsets[index] = charset;
                self.known
                    .set(if index == 0 { Known::G0 } else { Known::G1 }, true);
            }
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        let Some((&kind, rest)) = params.split_first() else {
            return;
        };
        if kind != b"0" && kind != b"2" {
            return;
        }
        let mut title = String::new();
        for (index, part) in rest.iter().enumerate() {
            if index > 0 {
                title.push(';');
            }
            title.extend(
                String::from_utf8_lossy(part)
                    .chars()
                    .filter(|c| !c.is_control()),
            );
        }
        if title.len() > MAX_TITLE {
            let mut end = MAX_TITLE;
            while !title.is_char_boundary(end) {
                end -= 1;
            }
            title.truncate(end);
        }
        self.title = title;
    }
}

#[cfg(test)]
mod tests;
