//! Automatic page layout for worksheets (`SheetLayout::Auto`, `OnePage`, `Content`).
//!
//! Two independent decisions:
//! * **Sizing** ([`choose`]): paper, orientation and scale. The sheet's typical text must stay at
//!   least `min_font` points after shrinking; one page is used whenever that holds, otherwise the
//!   content is split into readable pages, preferring A4 and fewer pages.
//! * **Break positions** ([`smart_slices`]): instead of filling every page to the last row, each
//!   page ends at the cheapest boundary near its bottom, where the cost of a boundary says how bad
//!   it is to cut there (through a merged cell or a shape: very bad; inside a table: mildly bad;
//!   at a blank row or before a heading: free).

use crate::SheetLayout;
pub(crate) use crate::sheet_rules::THIN_FILL;

pub(crate) const A4: (f32, f32) = (595.28, 841.89);
pub(crate) const A3: (f32, f32) = (841.89, 1190.55);
/// Margins used by the automatic layouts (points).
const MARGIN: f32 = 36.0;
const CONTENT_MARGIN: f32 = 18.0;
/// A page may end early (at a cheaper boundary) but stays at least this full.
const MIN_FILL: f32 = 0.5;
/// Cost of leaving a whole page empty; a boundary that leaves `x` of the page unused costs `x * SLACK_COST`.
const SLACK_COST: f32 = 8.0;
/// Diagrams: when a band of columns ends in a thin page, the cuts are retried aiming at equal
/// page widths plus this much slack (the slack lets a cut still land on a cheap boundary).
pub(crate) const BALANCE_SLACK: [f32; 4] = [0.1, 0.2, 0.3, 0.45];
/// Largest page side PDF viewers accept (200 inches).
pub(crate) const MAX_SIDE: f32 = 14400.0;

/// How the content is cut into pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Split {
    /// Everything on one page.
    None,
    /// Split by rows only (all columns on the page width).
    Rows,
    /// Split by columns only (all rows on the page height).
    Cols,
    /// Split both ways.
    Both,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Sizing {
    pub page_w: f32,
    pub page_h: f32,
    /// left, right, top, bottom, header, footer (points)
    pub margins: [f32; 6],
    pub scale: f32,
    /// How the content is split into pages.
    pub split: Split,
    /// Page order for 2-D splits: left-to-right first.
    pub over_then_down: bool,
    /// Header / footer bands are printed.
    pub header_footer: bool,
}

impl Sizing {
    pub fn avail(&self) -> (f32, f32) {
        (self.page_w - self.margins[0] - self.margins[1], self.page_h - self.margins[2] - self.margins[3])
    }
}

fn paper(size: (f32, f32), landscape: bool, scale: f32, split: Split) -> Sizing {
    let (w, h) = if landscape { (size.1, size.0) } else { size };
    Sizing { page_w: w, page_h: h, margins: [MARGIN, MARGIN, MARGIN, MARGIN, 21.6, 21.6], scale, split, over_then_down: false, header_footer: true }
}

/// Round a scale down to whole percent, like Excel's zoom.
fn pct(s: f32) -> f32 {
    ((s * 100.0 + 1e-3).floor() / 100.0).clamp(0.05, 1.0)
}

/// Choose paper, orientation and scale for content of `w` x `h` points whose typical text is
/// `base_font` points. `title` = repeated title rows height / title columns width (points).
/// `max_side` = the largest page side allowed for [`SheetLayout::Content`] (points).
pub(crate) fn choose(mode: SheetLayout, w: f32, h: f32, base_font: f32, min_font: f32, title: (f32, f32), max_side: f32) -> Sizing {
    let (w, h) = (w.max(1.0), h.max(1.0));
    let readable = if base_font > 0.0 { (min_font / base_font).min(1.0) } else { 0.5 };
    match mode {
        SheetLayout::Content => {
            // Actual size. Content longer than the largest page is not shrunk (it would become
            // unreadable) but continued on further pages of that size.
            let m = CONTENT_MARGIN;
            let side = max_side.clamp(144.0, MAX_SIDE) - 2.0 * m;
            let split = match (w > side, h > side) {
                (false, false) => Split::None,
                (false, true) => Split::Rows,
                (true, false) => Split::Cols,
                (true, true) => Split::Both,
            };
            Sizing { page_w: w.min(side) + 2.0 * m, page_h: h.min(side) + 2.0 * m, margins: [m, m, m, m, 0.0, 0.0], scale: 1.0, split, over_then_down: false, header_footer: false }
        }
        SheetLayout::OnePage | SheetLayout::Print => one_page(A4, w, h),
        SheetLayout::Rows => along(w, h, readable, title, true, true).map(|b| b.1).unwrap_or_else(|| one_page(A4, w, h)),
        SheetLayout::Columns => along(w, h, readable, title, false, true).map(|b| b.1).unwrap_or_else(|| one_page(A4, w, h)),
        SheetLayout::Flow => one_readable(w, h, readable).unwrap_or_else(|| grid(w, h, readable, (0.0, 0.0))),
        SheetLayout::Auto => {
            // 1. One page, A4 first, then A3.
            if let Some(s) = one_readable(w, h, readable) {
                return s;
            }
            // 2. One direction fits the page readably: split along the other one only.
            let r = along(w, h, readable, title, true, false);
            let c = along(w, h, readable, title, false, false);
            match (r, c) {
                (Some(r), Some(c)) => return if c.0 < r.0 { c.1 } else { r.1 },
                (Some(b), None) | (None, Some(b)) => return b.1,
                _ => {}
            }
            // 3. Split both ways at the readable scale.
            grid(w, h, readable, title)
        }
    }
}

/// One page of A4 (or else A3) on which the content stays readable.
fn one_readable(w: f32, h: f32, readable: f32) -> Option<Sizing> {
    [A4, A3].into_iter().map(|size| one_page(size, w, h)).find(|s| s.scale + 1e-3 >= readable)
}

/// Fit the content across the page (the width when `rows`, else the height) and split it along
/// the other direction. Fewest pages wins; A3 counts as two A4 pages, so it is used only when A4
/// would not be readable. Returns (cost, sizing). With `force`, a layout is returned even when
/// no paper keeps the text readable (the one with the largest text).
fn along(w: f32, h: f32, readable: f32, title: (f32, f32), rows: bool, force: bool) -> Option<(f32, Sizing)> {
    let mut best: Option<(f32, Sizing)> = None;
    let mut largest: Option<Sizing> = None;
    for (size, weight) in [(A4, 1.0f32), (A3, 2.0)] {
        for landscape in [false, true] {
            let p = paper(size, landscape, 1.0, if rows { Split::Rows } else { Split::Cols });
            let (aw, ah) = p.avail();
            let (cross, cross_avail, len, len_avail, t) = if rows { (w, aw, h, ah, title.0) } else { (h, ah, w, aw, title.1) };
            let s = pct((cross_avail / cross).min(1.0));
            let cand = Sizing { scale: s, over_then_down: !rows, ..p };
            if largest.map(|l| s > l.scale + 1e-4).unwrap_or(true) {
                largest = Some(cand);
            }
            if s + 1e-3 < readable {
                continue;
            }
            let body = (len_avail / s - t).max(len_avail / s * 0.2);
            let pages = (len / body).ceil().max(1.0);
            let cost = pages * weight - s * 0.01;
            if best.map(|b| cost < b.0).unwrap_or(true) {
                best = Some((cost, cand));
            }
        }
    }
    best.or_else(|| if force { largest.map(|l| (f32::MAX, l)) } else { None })
}

/// Split both ways at the readable scale, on the paper that needs the fewest pages.
fn grid(w: f32, h: f32, readable: f32, title: (f32, f32)) -> Sizing {
    let s = pct(readable);
    let mut best: Option<(f32, Sizing)> = None;
    for (size, weight) in [(A4, 1.0f32), (A3, 2.0)] {
        for landscape in [false, true] {
            let p = paper(size, landscape, s, Split::Both);
            let (aw, ah) = p.avail();
            let bw = (aw / s - title.1).max(aw / s * 0.2);
            let bh = (ah / s - title.0).max(ah / s * 0.2);
            let cols = (w / bw).ceil().max(1.0);
            let rows = (h / bh).ceil().max(1.0);
            // Fewer pages first; on a tie, fewer cuts.
            let cost = cols * rows * weight + (cols + rows) * 0.01;
            if best.map(|b| cost < b.0).unwrap_or(true) {
                best = Some((cost, Sizing { over_then_down: cols > rows, ..p }));
            }
        }
    }
    best.map(|b| b.1).unwrap_or_else(|| paper(A4, false, s, Split::Both))
}

/// The whole content on one page of `size`, in the orientation that keeps it largest.
fn one_page(size: (f32, f32), w: f32, h: f32) -> Sizing {
    let mut best = paper(size, false, 0.0, Split::None);
    for landscape in [false, true] {
        let p = paper(size, landscape, 1.0, Split::None);
        let (aw, ah) = p.avail();
        let s = pct((aw / w).min(ah / h).min(1.0));
        if s > best.scale + 1e-4 {
            best = Sizing { scale: s, ..p };
        }
    }
    best
}

/// Split `start..=end` (rows or columns) into runs of at most `avail` points.
/// `cost[i]` is the cost of a page ending after entry `i`; manual `breaks` are always honoured
/// and repeated `title` entries reduce the space of the pages after the title.
/// `overlap` (points): each page after the first starts this far before the end of the previous
/// one (whole entries only), so content cut at a page edge is seen whole on one of the two pages.
#[allow(clippy::too_many_arguments)]
pub(crate) fn smart_slices(start: u32, end: u32, sizes: &[f32], avail: f32, title: Option<(u32, u32)>, title_size: f32, breaks: &[u32], cost: &[f32], overlap: f32) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = Vec::new();
    let mut s = start;
    // First entry that a page must reach so that it shows something new.
    let mut min_end = start;
    while s <= end {
        let lim = if title.map(|t| s > t.1).unwrap_or(false) { (avail - title_size).max(avail * 0.2) } else { avail };
        // Longest run that fits (at least one entry), stopping at a manual break.
        let mut acc = 0.0f32;
        let mut e = s;
        let mut forced = false;
        let mut i = s;
        while i <= end {
            let sz = sizes[i as usize];
            if i > s && sz > 0.0 && acc + sz > lim + 0.05 {
                break;
            }
            acc += sz;
            e = i;
            if i >= min_end && breaks.binary_search(&i).is_ok() {
                forced = true;
                break;
            }
            i += 1;
        }
        if e < min_end {
            // A single huge entry after the overlap: take it anyway.
            while e < min_end {
                e += 1;
                acc += sizes[e as usize];
            }
        }
        let next_start = |e: u32| -> u32 {
            if overlap <= 0.0 || e >= end || breaks.binary_search(&e).is_ok() {
                return e + 1;
            }
            let mut n = e + 1;
            let mut o = 0.0f32;
            while n - 1 > s && o + sizes[(n - 1) as usize] <= overlap + 0.05 {
                o += sizes[(n - 1) as usize];
                n -= 1;
            }
            n
        };
        if e >= end || forced {
            out.push((s, e));
            min_end = e + 1;
            s = next_start(e);
            continue;
        }
        // Best boundary among those that fill at least half of the page.
        let mut best = (f32::MAX, e);
        let mut used = acc;
        let mut j = e;
        loop {
            if j < min_end {
                break;
            }
            if used >= lim * MIN_FILL || j == e {
                let c = cost.get(j as usize).copied().unwrap_or(0.0) + SLACK_COST * (1.0 - used / lim).max(0.0);
                if c < best.0 - 1e-4 {
                    best = (c, j);
                }
            }
            if j == s || used < lim * MIN_FILL {
                break;
            }
            used -= sizes[j as usize];
            j -= 1;
        }
        out.push((s, best.1));
        min_end = best.1 + 1;
        s = next_start(best.1);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_sheet_fits_one_page_unscaled() {
        let s = choose(SheetLayout::Auto, 400.0, 300.0, 11.0, 7.0, (0.0, 0.0), MAX_SIDE);
        assert_eq!(s.split, Split::None);
        assert_eq!(s.scale, 1.0);
        assert_eq!((s.page_w, s.page_h), A4);
    }

    #[test]
    fn wide_sheet_turns_landscape_and_shrinks_readably() {
        // 900 x 400 pt: landscape A4 at ~85 % keeps 11 pt text above 7 pt.
        let s = choose(SheetLayout::Auto, 900.0, 400.0, 11.0, 7.0, (0.0, 0.0), MAX_SIDE);
        assert_eq!(s.split, Split::None);
        assert!(s.page_w > s.page_h);
        assert!(s.scale >= 0.64 && s.scale < 1.0);
    }

    #[test]
    fn long_table_is_split_by_rows_at_full_width() {
        // 500 x 6000 pt (a long list): one page would need ~13 %, so rows are split instead.
        let s = choose(SheetLayout::Auto, 500.0, 6000.0, 11.0, 7.0, (15.0, 0.0), MAX_SIDE);
        assert!(s.split != Split::None);
        assert_eq!((s.page_w, s.page_h), A4);
        assert_eq!(s.scale, 1.0);
    }

    #[test]
    fn huge_drawing_is_split_both_ways_at_a_readable_scale() {
        let s = choose(SheetLayout::Auto, 1830.0, 4137.0, 10.0, 7.0, (0.0, 0.0), MAX_SIDE);
        assert!(s.split != Split::None);
        assert!(s.scale * 10.0 >= 6.99, "text must stay readable: {}", s.scale);
    }

    #[test]
    fn content_layout_keeps_size_and_caps_huge_pages() {
        let s = choose(SheetLayout::Content, 1830.0, 4137.0, 10.0, 7.0, (0.0, 0.0), MAX_SIDE);
        assert_eq!(s.scale, 1.0);
        assert_eq!(s.split, Split::None);
        assert!((s.page_h - (4137.0 + 36.0)).abs() < 0.01);
        // Too long for one page: same scale, continued on pages of the largest size.
        let big = choose(SheetLayout::Content, 1000.0, 50000.0, 10.0, 7.0, (0.0, 0.0), MAX_SIDE);
        assert!(big.split == Split::Rows && big.scale == 1.0 && big.page_h <= MAX_SIDE + 0.01);
        let img = choose(SheetLayout::Content, 1000.0, 9000.0, 10.0, 7.0, (0.0, 0.0), 7680.0);
        assert!(img.split == Split::Rows && img.page_h <= 7680.01);
    }

    #[test]
    fn breaks_prefer_cheap_boundaries() {
        // 20 rows of 10 pt, 100 pt pages. Row 7 ends a table (free); others cost 3.
        let sizes = vec![0.0; 1].into_iter().chain(std::iter::repeat_n(10.0, 20)).collect::<Vec<f32>>();
        let mut cost = vec![3.0; 21];
        cost[7] = 0.0;
        let s = smart_slices(1, 20, &sizes, 100.0, None, 0.0, &[], &cost, 0.0);
        assert_eq!(s[0], (1, 7), "{:?}", s);
        // A manual break wins over everything.
        let s = smart_slices(1, 20, &sizes, 100.0, None, 0.0, &[3], &cost, 0.0);
        assert_eq!(s[0], (1, 3));
        // Every entry is covered exactly once.
        let s = smart_slices(1, 20, &sizes, 100.0, None, 0.0, &[], &[0.0; 21], 0.0);
        assert_eq!(s.first().unwrap().0, 1);
        assert_eq!(s.last().unwrap().1, 20);
        for w in s.windows(2) {
            assert_eq!(w[0].1 + 1, w[1].0);
        }
    }

    #[test]
    fn overlapping_slices_advance_and_cover_everything() {
        let sizes = vec![0.0; 1].into_iter().chain(std::iter::repeat_n(10.0, 40)).collect::<Vec<f32>>();
        let s = smart_slices(1, 40, &sizes, 100.0, None, 0.0, &[], &[0.0; 41], 20.0);
        assert_eq!(s[0], (1, 10));
        assert_eq!(s[1].0, 9, "two rows of overlap: {:?}", s);
        assert_eq!(s.last().unwrap().1, 40);
        for w in s.windows(2) {
            assert!(w[1].0 <= w[0].1 + 1 && w[1].1 > w[0].1, "{:?}", s);
        }
        // A huge entry still makes progress.
        let mut big = sizes.clone();
        big[11] = 500.0;
        let s = smart_slices(1, 40, &big, 100.0, None, 0.0, &[], &[0.0; 41], 20.0);
        assert_eq!(s.last().unwrap().1, 40);
        for w in s.windows(2) {
            assert!(w[1].1 > w[0].1, "{:?}", s);
        }
    }

    #[test]
    fn table_patterns() {
        // Long table: width fits, split by rows even when the user forces it on a small sheet.
        let s = choose(SheetLayout::Rows, 900.0, 3000.0, 11.0, 7.0, (15.0, 0.0), MAX_SIDE);
        assert_eq!(s.split, Split::Rows);
        assert!(s.page_w > s.page_h, "landscape keeps 900 pt readable");
        // Wide schedule: 3000 x 400 pt splits by columns automatically.
        let s = choose(SheetLayout::Auto, 3000.0, 400.0, 11.0, 7.0, (0.0, 60.0), MAX_SIDE);
        assert_eq!(s.split, Split::Cols);
        assert!(s.over_then_down);
        // Forced columns on a too-tall sheet: still one page tall, largest possible text.
        let s = choose(SheetLayout::Columns, 3000.0, 3000.0, 11.0, 7.0, (0.0, 0.0), MAX_SIDE);
        assert_eq!(s.split, Split::Cols);
        assert!(s.scale < 0.64);
        // Diagram: tiles in both directions at a readable size, no repeated titles.
        let s = choose(SheetLayout::Flow, 1830.0, 4137.0, 10.0, 7.0, (40.0, 40.0), MAX_SIDE);
        assert_eq!(s.split, Split::Both);
        assert!(s.scale >= 0.69);
    }
}
