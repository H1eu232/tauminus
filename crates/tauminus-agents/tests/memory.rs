// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Spec: the grid for a 50 x 200 pane stays under 200 KiB and holds no
//! scrollback. A counting allocator measures the peak heap the screen holds
//! while it reads output that would grow a scrollback or a buffer.
//!
//! One test only: the counter is process-wide, and a second test running
//! in parallel would add its own allocations.

#![allow(
    unsafe_code,
    reason = "a counting global allocator wraps System to measure the grid"
)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use tauminus_agents::Screen;
use tauminus_domain::TerminalSize;

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grew(size: usize) {
    let live = LIVE.fetch_add(size, Ordering::Relaxed) + size;
    PEAK.fetch_max(live, Ordering::Relaxed);
}

// SAFETY: every call goes straight to `System` with the caller's arguments;
// the counters are atomics and do not allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller upholds `alloc`'s contract, passed on as is.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            grew(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `System` through `alloc` or `realloc`.
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller upholds `realloc`'s contract, passed on as is.
        let new = unsafe { System.realloc(ptr, layout, new_size) };
        if !new.is_null() {
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            grew(new_size);
        }
        new
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const LIMIT: usize = 200 * 1024;

/// The peak heap while `run` works, above what was live before it.
fn peak_of(run: impl FnOnce()) -> usize {
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    run();
    PEAK.load(Ordering::Relaxed) - before
}

#[test]
#[expect(clippy::print_stderr, reason = "a measure to read")]
fn a_50_by_200_grid_stays_under_200_kib_and_keeps_no_scrollback() {
    let size = TerminalSize::new(200, 50).unwrap();
    // Built outside the measure: the output and the screen both live on.
    let mut output = Vec::new();
    for n in 0..10_000 {
        output.extend_from_slice(format!("line {n} {}\r\n", "x".repeat(150)).as_bytes());
    }
    let wide = "界".repeat(100);
    let mut alternate = Vec::new();
    alternate.extend_from_slice(b"\x1b[?1049h");
    for _ in 0..50 {
        alternate.extend_from_slice(wide.as_bytes());
    }
    alternate.extend_from_slice(b"\x1b[?1049l");
    let mut long_osc = b"\x1b]2;".to_vec();
    long_osc.extend(std::iter::repeat_n(b't', 1 << 20));
    long_osc.push(0x07);

    let mut held = 0;
    let mut screen = None;
    let peak = peak_of(|| {
        let mut s = Screen::new(size);
        s.feed(&output);
        // Both screens at once: the alternate is allocated on entry.
        s.feed(b"\x1b[?1049h");
        s.feed(wide.as_bytes());
        s.feed(&alternate);
        s.feed(&long_osc);
        held = s.heap_bytes();
        screen = Some(s);
    });
    let screen = screen.unwrap();
    let total = peak + size_of::<Screen>();
    eprintln!(
        "peak heap {peak} B, held {held} B, inline {} B",
        size_of::<Screen>()
    );
    assert!(total < LIMIT, "{total} bytes");
    // No scrollback: only the last 50 lines are left, and the title was cut.
    assert_eq!(screen.row_text(0).split(' ').nth(1), Some("9951"));
    assert!(!screen.text().contains("line 9950 "));
    assert!(screen.title().len() <= 256);
}
