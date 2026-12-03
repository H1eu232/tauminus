// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;

fn size(cols: u16, rows: u16) -> TerminalSize {
    TerminalSize::new(cols, rows).unwrap()
}

fn screen(cols: u16, rows: u16, bytes: &[u8]) -> Screen {
    let mut screen = Screen::new(size(cols, rows));
    screen.feed(bytes);
    screen
}

fn rows(screen: &Screen) -> Vec<String> {
    (0..usize::from(screen.size().rows()))
        .map(|row| screen.row_text(row))
        .collect()
}

#[test]
fn prints_and_moves_to_the_next_line() {
    let s = screen(10, 3, b"ab\r\ncd");
    assert_eq!(rows(&s), ["ab", "cd", ""]);
}

#[test]
fn a_utf8_character_split_across_feeds_is_joined() {
    let bytes = "é漢🙂".as_bytes();
    for cut in 1..bytes.len() {
        let mut s = Screen::new(size(10, 1));
        s.feed(&bytes[..cut]);
        s.feed(&bytes[cut..]);
        assert_eq!(s.row_text(0), "é漢🙂", "cut at {cut}");
    }
}

#[test]
fn an_escape_sequence_split_across_feeds_is_joined() {
    let bytes = b"abc\x1b[2;3Hx\x1b]2;title\x07";
    for cut in 1..bytes.len() {
        let mut s = Screen::new(size(10, 3));
        s.feed(&bytes[..cut]);
        s.feed(&bytes[cut..]);
        assert_eq!(rows(&s), ["abc", "  x", ""], "cut at {cut}");
        assert_eq!(s.title(), "title", "cut at {cut}");
    }
}

#[test]
fn a_wide_character_takes_two_cells() {
    let s = screen(6, 1, "漢字x".as_bytes());
    assert_eq!(s.row_text(0), "漢字x");
    assert_eq!(s.term.row(0)[1], WIDE_TAIL);
    assert_eq!(s.term.cursor.col, 5);
}

#[test]
fn a_wide_character_in_the_last_column_wraps() {
    let s = screen(5, 2, "abcd漢".as_bytes());
    assert_eq!(rows(&s), ["abcd", "漢"]);
}

#[test]
fn overwriting_half_of_a_wide_character_blanks_the_other_half() {
    // Over the head.
    let s = screen(6, 1, "漢\rx".as_bytes());
    assert_eq!(s.row_text(0), "x");
    // Over the tail.
    let s = screen(6, 1, "漢\x1b[2Gx".as_bytes());
    assert_eq!(s.row_text(0), " x");
}

#[test]
fn zero_width_characters_are_dropped() {
    let s = screen(6, 1, "e\u{301}\u{200b}x".as_bytes());
    assert_eq!(s.row_text(0), "ex");
}

#[test]
fn autowrap_moves_the_next_character_to_the_next_line() {
    let s = screen(3, 2, b"abcd");
    assert_eq!(rows(&s), ["abc", "d"]);
    // The last column is written but the cursor waits there: CR LF after a
    // full line adds no blank line.
    let s = screen(3, 3, b"abc\r\nd");
    assert_eq!(rows(&s), ["abc", "d", ""]);
}

#[test]
fn autowrap_off_overwrites_the_last_column() {
    let s = screen(3, 2, b"\x1b[?7labcx");
    assert_eq!(rows(&s), ["abx", ""]);
}

#[test]
fn lines_scrolled_off_the_top_are_gone() {
    let mut s = Screen::new(size(10, 3));
    for line in 0..100 {
        s.feed(format!("line {line}\r\n").as_bytes());
    }
    assert_eq!(rows(&s), ["line 98", "line 99", ""]);
    assert!(!s.text().contains("line 97"));
}

#[test]
fn a_scroll_region_keeps_the_rows_outside_it() {
    let s = screen(10, 4, b"head\x1b[2;3r\x1b[2;1Ha\r\nb\r\nc\x1b[4;1Hfoot");
    assert_eq!(rows(&s), ["head", "b", "c", "foot"]);
}

#[test]
fn reverse_index_at_the_top_scrolls_down() {
    let s = screen(10, 3, b"a\r\nb\x1b[H\x1bMz");
    assert_eq!(rows(&s), ["z", "a", "b"]);
}

#[test]
fn erase_in_display_and_line() {
    let s = screen(5, 3, b"aaaaa\r\nbbbbb\r\nccccc\x1b[2;3H\x1b[J");
    assert_eq!(rows(&s), ["aaaaa", "bb", ""]);
    let s = screen(5, 3, b"aaaaa\r\nbbbbb\r\nccccc\x1b[2;3H\x1b[1J");
    assert_eq!(rows(&s), ["", "   bb", "ccccc"]);
    let s = screen(5, 1, b"abcde\x1b[3G\x1b[K");
    assert_eq!(s.row_text(0), "ab");
    let s = screen(5, 1, b"abcde\x1b[3G\x1b[1K");
    assert_eq!(s.row_text(0), "   de");
    let s = screen(5, 1, b"abcde\x1b[3G\x1b[2K");
    assert_eq!(s.row_text(0), "");
    let s = screen(5, 1, b"abcde\x1b[2G\x1b[2X");
    assert_eq!(s.row_text(0), "a  de");
}

#[test]
fn insert_and_delete_characters() {
    let s = screen(6, 1, b"abcdef\x1b[2G\x1b[2@");
    assert_eq!(s.row_text(0), "a  bcd");
    let s = screen(6, 1, b"abcdef\x1b[2G\x1b[2P");
    assert_eq!(s.row_text(0), "adef");
    // Insert mode shifts the rest right.
    let s = screen(6, 1, b"abc\x1b[1G\x1b[4hX\x1b[4lY");
    assert_eq!(s.row_text(0), "XYbc");
}

#[test]
fn inserting_pushes_a_wide_character_off_whole() {
    let s = screen(4, 1, "ab漢\x1b[1G\x1b[1@".as_bytes());
    assert_eq!(s.row_text(0), " ab");
}

#[test]
fn insert_and_delete_lines() {
    let s = screen(5, 4, b"a\r\nb\r\nc\r\nd\x1b[2H\x1b[L");
    assert_eq!(rows(&s), ["a", "", "b", "c"]);
    let s = screen(5, 4, b"a\r\nb\r\nc\r\nd\x1b[2H\x1b[2M");
    assert_eq!(rows(&s), ["a", "d", "", ""]);
}

#[test]
fn cursor_movement_stays_on_the_grid() {
    let s = screen(5, 3, b"\x1b[99;99Hx\x1b[99Ay\x1b[99Dz");
    assert_eq!(rows(&s), ["z   y", "", "    x"]);
    let s = screen(5, 3, b"\x1b[2;2H\x1b[Bq\x1b[4Gb\x1b[1dc");
    assert_eq!(rows(&s), ["    c", "", " q b"]);
}

#[test]
fn tabs_stop_every_eight_columns_and_can_be_set() {
    let s = screen(20, 1, b"a\tb\tc");
    assert_eq!(s.row_text(0), "a       b       c");
    let s = screen(20, 1, b"\x1b[3g\x1b[4G\x1bH\x1b[1G\tx");
    assert_eq!(s.row_text(0), "   x");
    let s = screen(20, 1, b"\x1b[20G\x1b[Zx");
    assert_eq!(s.row_text(0), "                x");
}

#[test]
fn save_and_restore_the_cursor() {
    let s = screen(5, 2, b"\x1b[2;3H\x1b7\x1b[Ha\x1b8b");
    assert_eq!(rows(&s), ["a", "  b"]);
    let s = screen(5, 2, b"\x1b[2;3H\x1b[s\x1b[Ha\x1b[ub");
    assert_eq!(rows(&s), ["a", "  b"]);
}

#[test]
fn origin_mode_moves_within_the_scroll_region() {
    let s = screen(5, 4, b"\x1b[2;3r\x1b[?6h\x1b[1;1Ha\x1b[9;1Hb");
    assert_eq!(rows(&s), ["", "a", "b", ""]);
}

#[test]
fn the_alternate_screen_keeps_the_primary_one() {
    let mut s = screen(10, 2, b"shell$");
    let clears = s.clears();
    s.feed(b"\x1b[?1049h");
    assert!(s.is_alternate());
    assert_eq!(s.clears(), clears + 1);
    assert_eq!(rows(&s), ["", ""]);
    s.feed(b"\x1b[Htui");
    assert_eq!(s.row_text(0), "tui");
    s.feed(b"\x1b[?1049l");
    assert!(!s.is_alternate());
    assert_eq!(rows(&s), ["shell$", ""]);
    // 1049 restored the cursor: the next byte follows the prompt.
    s.feed(b"x");
    assert_eq!(s.row_text(0), "shell$x");
}

#[test]
fn entering_the_alternate_screen_again_clears_it() {
    for mode in ["47", "1047", "1049"] {
        let mut s = Screen::new(size(5, 1));
        s.feed(format!("\x1b[?{mode}hold\x1b[?{mode}l\x1b[?{mode}h").as_bytes());
        assert_eq!(s.row_text(0), "", "mode {mode}");
        // Entering twice without leaving clears too.
        s.feed(format!("new\x1b[?{mode}h").as_bytes());
        assert_eq!(s.row_text(0), "", "mode {mode}");
    }
}

#[test]
fn leaving_the_alternate_screen_frees_it() {
    let mut s = Screen::new(size(200, 50));
    let primary = s.heap_bytes();
    s.feed(b"\x1b[?1049h");
    // The cells and one pointer per row.
    assert_eq!(
        s.heap_bytes(),
        primary + 200 * 50 * 4 + 50 * size_of::<Box<[char]>>()
    );
    s.feed(b"\x1b[?1049l");
    assert_eq!(s.heap_bytes(), primary);
}

#[test]
fn line_drawing_characters_map_in_g0_and_g1() {
    let s = screen(10, 1, b"\x1b(0lqk\x1b(Bq");
    assert_eq!(s.row_text(0), "┌─┐q");
    let s = screen(10, 1, b"\x1b)0x\x0ex\x0fx");
    assert_eq!(s.row_text(0), "x│x");
}

#[test]
fn rep_repeats_the_last_character_at_most_one_row_of_times() {
    let s = screen(10, 1, b"a\x1b[3b");
    assert_eq!(s.row_text(0), "aaaa");
    // A huge count prints one row of characters, here wrapping once.
    let s = screen(4, 3, b"a\x1b[65535b");
    assert_eq!(rows(&s), ["aaaa", "a", ""]);
}

#[test]
fn a_scroll_moves_rows_without_copying_their_cells() {
    let mut s = screen(200, 3, b"a\r\nb\r\nc");
    let second = s.term.primary[1].as_ptr();
    s.feed(b"\n");
    assert_eq!(rows(&s), ["b", "c", ""]);
    assert_eq!(s.term.primary[0].as_ptr(), second);
}

/// 64 KiB of `bytes` repeated at 200 x 50, the worst output per byte:
/// each REP or LF asks for the most grid work its few bytes can.
fn flood(bytes: &[u8]) -> std::time::Duration {
    let output = bytes.repeat(64 * 1024 / bytes.len());
    let mut s = screen(200, 50, b"");
    let start = std::time::Instant::now();
    s.feed(&output);
    start.elapsed()
}

#[test]
#[expect(clippy::print_stderr, reason = "a measure to read")]
fn a_flood_of_repeats_or_line_feeds_stays_cheap() {
    // Generous for a debug build on a slow runner; a screen of prints per
    // REP took seconds.
    for bytes in [&b"a\x1b[65535b"[..], b"\n"] {
        let took = flood(bytes);
        eprintln!("{:?}: {took:?}", String::from_utf8_lossy(bytes));
        assert!(took < std::time::Duration::from_millis(500), "{took:?}");
    }
}

#[test]
fn reset_clears_the_screen_and_counts_as_a_clear() {
    let mut s = screen(5, 2, b"abc\x1b]2;t\x07");
    let clears = s.clears();
    s.feed(b"\x1bc");
    assert_eq!(rows(&s), ["", ""]);
    assert_eq!(s.clears(), clears + 1);
    assert_eq!(s.title(), "t");
}

#[test]
fn soft_reset_keeps_the_text_and_drops_the_region() {
    let mut s = screen(5, 3, b"ab\x1b[2;3r\x1b[!p");
    assert_eq!(s.row_text(0), "ab");
    // With the region gone, LF on the last row scrolls the whole screen.
    s.feed(b"\x1b[3;1H\n");
    assert_eq!(rows(&s), ["", "", ""]);
}

#[test]
fn clears_counts_full_redraws_only() {
    let mut s = Screen::new(size(5, 3));
    s.feed(b"\x1b[2J");
    assert_eq!(s.clears(), 1);
    s.feed(b"\x1b[H\x1b[J");
    assert_eq!(s.clears(), 2);
    // An erase that keeps part of the screen is no full redraw.
    s.feed(b"\x1b[2;1H\x1b[J\x1b[K\x1b[2K");
    assert_eq!(s.clears(), 2);
    s.feed(b"\x1b#8");
    assert_eq!(s.clears(), 3);
    assert_eq!(s.row_text(0), "EEEEE");
}

#[test]
fn the_title_comes_from_osc_0_and_2_without_controls() {
    let s = screen(5, 1, b"\x1b]0;one\x07");
    assert_eq!(s.title(), "one");
    let s = screen(5, 1, b"\x1b]2;two\x1b\\");
    assert_eq!(s.title(), "two");
    // OSC 1 sets the icon name only.
    let s = screen(5, 1, b"\x1b]2;two\x07\x1b]1;icon\x07");
    assert_eq!(s.title(), "two");
    // Semicolons in the title survive.
    let s = screen(5, 1, b"\x1b]2;a;b\x07");
    assert_eq!(s.title(), "a;b");
}

#[test]
fn ansi_inside_the_title_never_reaches_it() {
    // ESC ends the OSC string: the rest is a CSI, then text on the grid.
    let s = screen(20, 1, b"\x1b]2;bad\x1b[31mred\x07");
    assert_eq!(s.title(), "bad");
    assert_eq!(s.row_text(0), "red");
    // C1 and other controls inside the string are dropped.
    let s = screen(20, 1, "\x1b]2;a\u{9b}b\x01c\x07".as_bytes());
    assert_eq!(s.title(), "abc");
}

#[test]
fn a_long_title_is_cut_on_a_character_boundary() {
    let title = "漢".repeat(200);
    let s = screen(5, 1, format!("\x1b]2;{title}\x07").as_bytes());
    assert!(s.title().len() <= MAX_TITLE);
    assert!(s.title().len() > MAX_TITLE - 3);
    assert!(s.title().chars().all(|c| c == '漢'));
}

#[test]
fn an_osc_string_longer_than_the_buffer_is_cut() {
    let body = "x".repeat(OSC_BUFFER * 4);
    let s = screen(5, 1, format!("\x1b]2;{body}\x07ok").as_bytes());
    assert!(s.title().len() <= MAX_TITLE);
    assert_eq!(s.row_text(0), "ok");
}

#[test]
fn resize_keeps_the_cursor_row_and_drops_rows_below_it_first() {
    let mut s = screen(10, 5, b"a\r\nb\r\nc\x1b[5;1He");
    // Cursor on the last row: shrinking drops rows from the top.
    s.resize(size(10, 3));
    assert_eq!(rows(&s), ["c", "", "e"]);
    let mut s = screen(10, 5, b"a\r\nb\r\nc");
    // Cursor on row 3 of 5: the two blank rows below go first.
    s.resize(size(10, 3));
    assert_eq!(rows(&s), ["a", "b", "c"]);
    s.feed(b"!");
    assert_eq!(s.row_text(2), "c!");
}

#[test]
fn resize_cuts_and_pads_columns_without_reflow() {
    let mut s = screen(6, 2, b"abcdef\r\n12");
    s.resize(size(3, 2));
    assert_eq!(rows(&s), ["abc", "12"]);
    s.resize(size(8, 3));
    assert_eq!(rows(&s), ["abc", "12", ""]);
    s.feed(b"\x1b[1;8Hz");
    assert_eq!(s.row_text(0), "abc    z");
}

#[test]
fn resize_cutting_a_wide_character_blanks_it() {
    let mut s = screen(6, 1, "ab漢".as_bytes());
    s.resize(size(3, 1));
    assert_eq!(s.row_text(0), "ab");
}

#[test]
fn resize_applies_to_the_alternate_screen_and_resets_the_region() {
    let mut s = screen(10, 4, b"\x1b[?1049h\x1b[2;3rtui");
    s.resize(size(5, 2));
    assert!(s.is_alternate());
    let shape = |grid: &Grid| (grid.len(), grid.iter().map(|row| row.len()).max());
    assert_eq!(shape(s.term.alternate.as_ref().unwrap()), (2, Some(5)));
    assert_eq!((s.term.top, s.term.bottom), (0, 1));
    s.feed(b"\x1b[?1049l");
    assert_eq!(shape(&s.term.primary), (2, Some(5)));
}

#[test]
fn a_one_cell_grid_survives_everything() {
    let mut s = Screen::new(size(1, 1));
    s.feed(
        "漢a\tb\x1b[5@\x1b[5P\x1b[5L\x1b[5M\x1b[5S\x1b[5T\x1bM\x1bD\x1b[1;1r\x1b[?1049hx"
            .as_bytes(),
    );
    s.resize(size(2, 2));
    s.feed(b"\x1b[?1049l");
    assert_eq!(s.size(), size(2, 2));
}

#[test]
fn ignored_sequences_change_nothing() {
    // SGR, DCS and an unknown CSI.
    let s = screen(10, 1, b"\x1b[1;31ma\x1b[0m\x1bP1$qm\x1b\\\x1b[>5zb");
    assert_eq!(s.row_text(0), "ab");
}

#[test]
fn tail_keeps_the_last_rows_with_text() {
    let s = screen(10, 6, b"one\r\n\r\ntwo\r\nthree\r\n\r\n");
    let mut tail = Tail::default();
    s.tail(24, &mut tail);
    assert_eq!(tail.last(24), "one\ntwo\nthree");
    assert_eq!(tail.rows(), 3);
    assert_eq!(tail.last(2), "two\nthree");
    assert_eq!(tail.last(1), "three");
    s.tail(2, &mut tail);
    assert_eq!(tail.last(24), "two\nthree");
}

#[test]
fn no_rows_of_a_tail_is_empty() {
    let s = screen(10, 2, b"one\r\ntwo");
    let mut tail = Tail::default();
    s.tail(24, &mut tail);
    assert_eq!(tail.last(0), "");
    s.tail(0, &mut tail);
    assert_eq!(tail.last(0), "");
    assert_eq!(tail.last(24), "");
}

#[test]
fn tail_of_a_blank_screen_is_empty() {
    let s = Screen::new(size(10, 3));
    let mut tail = Tail::default();
    s.tail(24, &mut tail);
    assert_eq!(tail.last(24), "");
    assert_eq!(tail.rows(), 0);
}

#[test]
fn tail_drops_wide_tails_and_trailing_blanks() {
    let s = screen(10, 1, "漢 x   ".as_bytes());
    let mut tail = Tail::default();
    s.tail(1, &mut tail);
    assert_eq!(tail.last(1), "漢 x");
}

#[test]
fn reset_forgets_a_half_read_sequence() {
    let mut s = Screen::new(size(10, 1));
    s.feed(b"\x1b[3");
    s.reset();
    s.feed(b"Hx");
    assert_eq!(s.row_text(0), "Hx");
}

/// A screen that joined the stream after lost output, fed `bytes`.
fn joined(bytes: &[u8]) -> Screen {
    let mut screen = Screen::after_loss(size(10, 5));
    screen.feed(bytes);
    screen
}

/// DECSTR, ED 2, CUP: the modes, the screen and the cursor.
const RESYNC: &[u8] = b"\x1b[!p\x1b[2J\x1b[H";

#[test]
fn a_new_screen_is_in_sync_and_stays_so() {
    let s = screen(10, 5, b"\x1b[?6h\x1b[3;4r\x1b8\x1b[?1049h\x1b[?1049lab\r\n");
    assert!(s.in_sync());
}

#[test]
fn after_a_loss_a_screen_is_out_of_sync() {
    assert!(!joined(b"").in_sync());
}

#[test]
fn after_a_loss_a_clear_and_an_absolute_cursor_with_the_modes_set_syncs() {
    assert!(joined(RESYNC).in_sync());
    // Each mode set on its own, in any order, does the same.
    assert!(joined(b"\x1b[2J\x1b[?6l\x1b[?7h\x1b[4l\x1b[r\x1b[H").in_sync());
    assert!(joined(b"\x1bc").in_sync());
}

#[test]
fn after_a_loss_a_clear_alone_leaves_the_cursor_unknown() {
    // ED 2 does not move the real cursor.
    assert!(!joined(b"\x1b[!p\x1b[2J").in_sync());
    // CUP with the modes unknown: origin mode may move it into the region.
    assert!(!joined(b"\x1b[2J\x1b[H").in_sync());
    // A relative move from an unknown cursor is still unknown.
    assert!(!joined(b"\x1b[!p\x1b[2J\x1b[3B\r").in_sync());
}

#[test]
fn after_a_loss_each_mode_must_be_set() {
    let all = [&b"\x1b[?6l"[..], b"\x1b[?7h", b"\x1b[4l", b"\x1b[r"];
    for left_out in 0..all.len() {
        let mut bytes = b"\x1b[2J".to_vec();
        for (index, mode) in all.iter().enumerate() {
            if index != left_out {
                bytes.extend_from_slice(mode);
            }
        }
        bytes.extend_from_slice(b"\x1b[H");
        assert!(!joined(&bytes).in_sync(), "mode {left_out} left out");
    }
}

#[test]
fn after_a_loss_origin_mode_on_needs_the_region_for_the_cursor() {
    let modes = b"\x1b[?7h\x1b[4l\x1b[2J";
    let mut s = joined(modes);
    s.feed(b"\x1b[?6h\x1b[H");
    assert!(!s.in_sync());
    // DECSTBM homes the cursor inside the region it sets.
    s.feed(b"\x1b[2;4r");
    assert!(s.in_sync());
}

#[test]
fn after_a_loss_text_written_before_the_cursor_is_known_needs_a_new_clear() {
    // The prompt lands wherever the real cursor was.
    let mut s = joined(b"\x1b[!p\x1b[2J> \x1b[H");
    assert!(!s.in_sync());
    s.feed(b"\x1b[2J");
    assert!(s.in_sync());
    // Erase in line and a line feed depend on the cursor too.
    assert!(!joined(b"\x1b[!p\x1b[2J\x1b[K\x1b[H").in_sync());
    assert!(!joined(b"\x1b[!p\x1b[2J\n\x1b[H").in_sync());
}

#[test]
fn after_a_loss_ed_0_from_the_model_top_left_is_no_clear() {
    // The model's cursor is at the top left; the real one is unknown.
    assert!(!joined(b"\x1b[!p\x1b[J\x1b[H").in_sync());
    // From a known top left it clears.
    assert!(joined(b"\x1b[!p\x1b[H\x1b[J").in_sync());
}

#[test]
fn after_a_loss_a_restored_cursor_saved_before_it_is_unknown() {
    // The modes one by one: DECSTR would forget the saved cursor.
    let mut s = joined(b"\x1b[2J\x1b[?6l\x1b[?7h\x1b[4l\x1b[r\x1b[H");
    assert!(s.in_sync());
    s.feed(b"\x1b8");
    assert!(!s.in_sync());
    // Saved while known: restoring it keeps the sync.
    let mut s = joined(RESYNC);
    s.feed(b"\x1b[3;3H\x1b7\x1b[H\x1b8");
    assert!(s.in_sync());
}

#[test]
fn after_a_loss_entering_the_alternate_screen_clears_it_but_keeps_the_cursor() {
    let mut s = joined(b"\x1b[!p\x1b[?1049h");
    assert!(!s.in_sync());
    s.feed(b"\x1b[H");
    assert!(s.in_sync());
    // Leaving shows a primary screen the model never saw.
    s.feed(b"\x1b[?1049l");
    assert!(!s.in_sync());
}

#[test]
fn after_a_loss_leaving_an_alternate_screen_the_model_never_saw_is_out_of_sync() {
    let mut s = joined(RESYNC);
    assert!(s.in_sync());
    // The real terminal may have been on the alternate screen all along.
    s.feed(b"\x1b[?1049l");
    assert!(!s.in_sync());
    s.feed(RESYNC);
    assert!(s.in_sync());
}

/// Origin mode, autowrap and insert mode, but not the scroll region.
const MODES_BUT_REGION: &[u8] = b"\x1b[?6l\x1b[?7h\x1b[4l";

#[test]
fn after_a_loss_a_tab_before_the_tab_stops_are_known_loses_the_cursor() {
    // The real stops may have been cleared before the loss: DECSTR keeps
    // them, so the X may sit in the last column.
    let mut s = joined(RESYNC);
    assert!(s.in_sync());
    s.feed(b"\tX");
    assert!(!s.in_sync());
    // CHT and CBT too.
    let mut s = joined(RESYNC);
    s.feed(b"\x1b[2I");
    assert!(!s.in_sync());
    let mut s = joined(RESYNC);
    s.feed(b"\x1b[5G\x1b[Z");
    assert!(!s.in_sync());
}

#[test]
fn after_a_loss_tab_stops_are_known_after_ris_or_tbc_3() {
    let mut s = joined(b"\x1bc\tX");
    assert!(s.in_sync());
    assert_eq!(s.row_text(0), "        X");
    s = joined(RESYNC);
    // All cleared, one set at a known column.
    s.feed(b"\x1b[3g\x1b[1;4H\x1bH\x1b[H\tX");
    assert!(s.in_sync());
    assert_eq!(s.row_text(0), "   X");
}

#[test]
fn after_a_loss_a_tab_stop_set_at_an_unknown_cursor_makes_the_stops_unknown() {
    let mut s = joined(b"\x1b[3g\x1b[!p\x1b[2J\x1bH");
    s.feed(b"\x1b[H");
    assert!(s.in_sync());
    s.feed(b"\t");
    assert!(!s.in_sync());
    // TBC 0 too.
    let mut s = joined(b"\x1b[3g\x1b[!p\x1b[2J\x1b[g\x1b[H");
    assert!(s.in_sync());
    s.feed(b"\t");
    assert!(!s.in_sync());
}

#[test]
fn after_a_loss_a_vertical_move_before_the_region_is_known_loses_the_cursor() {
    // CUU from the real region top stays there; the model reaches row 0,
    // and ED 0 there would mark rows the real screen still shows as
    // cleared. DECSTBM then homes a cursor the model believes it knows.
    let mut s = joined(MODES_BUT_REGION);
    s.feed(b"\x1b[3;1H\x1b[9A\x1b[J");
    s.feed(b"\x1b[r");
    assert!(!s.in_sync());
    // A line feed, a reverse index and CUD may stop at a margin too;
    // DECSTR makes the region known without moving the cursor.
    for step in [
        &b"\n"[..],
        b"\x1bM",
        b"\x1bD",
        b"\x1bE",
        b"\x1b[B",
        b"\x1b[E",
        b"\x1b[F",
        b"\x1b[e",
    ] {
        let mut s = joined(MODES_BUT_REGION);
        s.feed(b"\x1b[3;1H");
        s.feed(step);
        s.feed(b"\x1b[!p\x1b[2J");
        assert!(!s.in_sync(), "{step:?}");
    }
}

#[test]
fn after_a_loss_insert_or_delete_lines_before_the_region_is_known_loses_the_cursor() {
    // Outside the real region IL and DL leave the cursor's column alone.
    for step in [&b"\x1b[L"[..], b"\x1b[M"] {
        let mut s = joined(MODES_BUT_REGION);
        s.feed(b"\x1b[3;4H");
        s.feed(step);
        s.feed(b"\x1b[!p\x1b[2J");
        assert!(!s.in_sync(), "{step:?}");
    }
}

#[test]
fn after_a_loss_printing_into_the_last_column_before_autowrap_is_known_loses_the_cursor() {
    // With autowrap off the real cursor stays in the last column.
    let mut s = joined(b"\x1b[?6l\x1b[4l\x1b[r\x1b[1;10Hab");
    s.feed(b"\x1b[?7h\x1b[2J");
    assert!(!s.in_sync());
    // Short of the last column autowrap does not matter.
    let mut s = joined(b"\x1b[?6l\x1b[4l\x1b[r\x1b[1;5Hab");
    s.feed(b"\x1b[?7h\x1b[2J");
    assert!(s.in_sync());
}

#[test]
fn after_a_loss_moves_by_known_state_keep_the_cursor() {
    let mut s = joined(RESYNC);
    s.feed(b"\x1b[3;3H\x1b[A\x1b[B\n\x1bM\x1b[L\x1b[M\x1b[2J");
    assert!(s.in_sync());
}

/// Every mode, the screen and the cursor, but not the character sets.
const ALL_BUT_CHARSETS: &[u8] = b"\x1b[2J\x1b[?6l\x1b[?7h\x1b[4l\x1b[r\x1b[H";

#[test]
fn after_a_loss_text_a_charset_may_map_needs_the_charsets_known() {
    // G0 may hold line drawing: the real screen may show a line.
    let mut s = joined(ALL_BUT_CHARSETS);
    assert!(s.in_sync());
    s.feed(b"q");
    assert!(!s.in_sync());
    // Text no set maps keeps the sync.
    let mut s = joined(ALL_BUT_CHARSETS);
    s.feed(b"> A");
    assert!(s.in_sync());
}

#[test]
fn after_a_loss_the_charsets_are_known_once_designated_and_shifted() {
    let mut s = joined(ALL_BUT_CHARSETS);
    s.feed(b"\x1b(B\x0fq");
    assert!(s.in_sync());
    // Both sets the same: the shift does not matter.
    let mut s = joined(ALL_BUT_CHARSETS);
    s.feed(b"\x1b(B\x1b)Bq");
    assert!(s.in_sync());
    // A designation alone leaves the shift unknown.
    let mut s = joined(ALL_BUT_CHARSETS);
    s.feed(b"\x1b(0q");
    assert!(!s.in_sync());
    // DECSTR resets them.
    let mut s = joined(RESYNC);
    s.feed(b"q\x1b(0q");
    assert!(s.in_sync());
    assert_eq!(s.row_text(0), "q─");
}

#[test]
fn after_a_loss_a_restore_brings_back_the_charsets_it_saved() {
    let mut s = joined(ALL_BUT_CHARSETS);
    s.feed(b"\x1b7\x1b(B\x0f\x1b8q");
    assert!(!s.in_sync());
    let mut s = joined(ALL_BUT_CHARSETS);
    s.feed(b"\x1b(B\x0f\x1b7\x1b8q");
    assert!(s.in_sync());
}
