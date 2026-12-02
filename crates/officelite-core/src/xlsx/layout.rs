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

pub(crate) const A4: (f32, f32) = (595.28, 841.89);
pub(crate) const A3: (f32, f32) = (841.89, 1190.55);
/// Margins used by the automatic layouts (points).
const MARGIN: f32 = 36.0;
const CONTENT_MARGIN: f32 = 18.0;
/// A page may end early (at a cheaper boundary) but stays at least this full.
const MIN_FILL: f32 = 0.5;
/// Cost of leaving a whole page empty; a boundary that leaves `x` of the page unused costs `x * SLACK_COST`.
const SLACK_COST: f32 = 8.0;
/// Largest page side PDF viewers accept (200 inches).
pub(crate) const MAX_SIDE: f32 = 14400.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Sizing {
    pub page_w: f32,
    pub page_h: f32,
    /// left, right, top, bottom, header, footer (points)
    pub margins: [f32; 6],
    pub scale: f32,
    /// The content is split into several pages (otherwise it fits on one).
    pub split: bool,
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

fn paper(size: (f32, f32), landscape: bool, scale: f32, split: bool) -> Sizing {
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
    match mode {
        SheetLayout::Content => {
            // Actual size. Content longer than the largest page is not shrunk (it would become
            // unreadable) but continued on further pages of that size.
            let m = CONTENT_MARGIN;
            let side = max_side.clamp(144.0, MAX_SIDE) - 2.0 * m;
            let split = w > side || h > side;
            Sizing { page_w: w.min(side) + 2.0 * m, page_h: h.min(side) + 2.0 * m, margins: [m, m, m, m, 0.0, 0.0], scale: 1.0, split, over_then_down: false, header_footer: false }
        }
        SheetLayout::OnePage | SheetLayout::Print => one_page(A4, w, h),
        SheetLayout::Auto => {
            let readable = if base_font > 0.0 { (min_font / base_font).min(1.0) } else { 0.5 };
            // 1. One page, A4 first, then A3.
            for size in [A4, A3] {
                let s = one_page(size, w, h);
                if s.scale + 1e-3 >= readable {
                    return s;
                }
            }
            // 2. Columns fit the page width readably: split rows only. Fewest pages wins; A3 is
            //    counted as two A4 pages so it is used only when A4 would need a 2-D split.
            let mut best: Option<(f32, Sizing)> = None;
            for (size, weight) in [(A4, 1.0f32), (A3, 2.0)] {
                for landscape in [false, true] {
                    let p = paper(size, landscape, 1.0, true);
                    let (aw, ah) = p.avail();
                    let s = pct((aw / w).min(1.0));
                    if s + 1e-3 < readable {
                        continue;
                    }
                    let body = (ah / s - title.0).max(ah / s * 0.2);
                    let pages = (h / body).ceil().max(1.0);
                    let cost = pages * weight - s * 0.01;
                    if best.map(|b| cost < b.0).unwrap_or(true) {
                        best = Some((cost, Sizing { scale: s, ..p }));
                    }
                }
            }
            if let Some((_, s)) = best {
                return s;
            }
            // 3. Split both ways at the readable scale.
            let s = pct(readable);
            let mut best: Option<(f32, Sizing)> = None;
            for (size, weight) in [(A4, 1.0f32), (A3, 2.0)] {
                for landscape in [false, true] {
                    let p = paper(size, landscape, s, true);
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
            best.map(|b| b.1).unwrap_or_else(|| paper(A4, false, s, true))
        }
    }
}

/// The whole content on one page of `size`, in the orientation that keeps it largest.
fn one_page(size: (f32, f32), w: f32, h: f32) -> Sizing {
    let mut best = paper(size, false, 0.0, false);
    for landscape in [false, true] {
        let p = paper(size, landscape, 1.0, false);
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
pub(crate) fn smart_slices(start: u32, end: u32, sizes: &[f32], avail: f32, title: Option<(u32, u32)>, title_size: f32, breaks: &[u32], cost: &[f32]) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let mut s = start;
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
            if breaks.binary_search(&i).is_ok() {
                forced = true;
                break;
            }
            i += 1;
        }
        if e >= end || forced {
            out.push((s, e));
            s = e + 1;
            continue;
        }
        // Best boundary among those that fill at least half of the page.
        let mut best = (f32::MAX, e);
        let mut used = acc;
        let mut j = e;
        loop {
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
        s = best.1 + 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_sheet_fits_one_page_unscaled() {
        let s = choose(SheetLayout::Auto, 400.0, 300.0, 11.0, 7.0, (0.0, 0.0), MAX_SIDE);
        assert!(!s.split);
        assert_eq!(s.scale, 1.0);
        assert_eq!((s.page_w, s.page_h), A4);
    }

    #[test]
    fn wide_sheet_turns_landscape_and_shrinks_readably() {
        // 900 x 400 pt: landscape A4 at ~85 % keeps 11 pt text above 7 pt.
        let s = choose(SheetLayout::Auto, 900.0, 400.0, 11.0, 7.0, (0.0, 0.0), MAX_SIDE);
        assert!(!s.split);
        assert!(s.page_w > s.page_h);
        assert!(s.scale >= 0.64 && s.scale < 1.0);
    }

    #[test]
    fn long_table_is_split_by_rows_at_full_width() {
        // 500 x 6000 pt (a long list): one page would need ~13 %, so rows are split instead.
        let s = choose(SheetLayout::Auto, 500.0, 6000.0, 11.0, 7.0, (15.0, 0.0), MAX_SIDE);
        assert!(s.split);
        assert_eq!((s.page_w, s.page_h), A4);
        assert_eq!(s.scale, 1.0);
    }

    #[test]
    fn huge_drawing_is_split_both_ways_at_a_readable_scale() {
        let s = choose(SheetLayout::Auto, 1830.0, 4137.0, 10.0, 7.0, (0.0, 0.0), MAX_SIDE);
        assert!(s.split);
        assert!(s.scale * 10.0 >= 6.99, "text must stay readable: {}", s.scale);
    }

    #[test]
    fn content_layout_keeps_size_and_caps_huge_pages() {
        let s = choose(SheetLayout::Content, 1830.0, 4137.0, 10.0, 7.0, (0.0, 0.0), MAX_SIDE);
        assert_eq!(s.scale, 1.0);
        assert!(!s.split);
        assert!((s.page_h - (4137.0 + 36.0)).abs() < 0.01);
        // Too long for one page: same scale, continued on pages of the largest size.
        let big = choose(SheetLayout::Content, 1000.0, 50000.0, 10.0, 7.0, (0.0, 0.0), MAX_SIDE);
        assert!(big.split && big.scale == 1.0 && big.page_h <= MAX_SIDE + 0.01);
        let img = choose(SheetLayout::Content, 1000.0, 9000.0, 10.0, 7.0, (0.0, 0.0), 7680.0);
        assert!(img.split && img.page_h <= 7680.01);
    }

    #[test]
    fn breaks_prefer_cheap_boundaries() {
        // 20 rows of 10 pt, 100 pt pages. Row 7 ends a table (free); others cost 3.
        let sizes = vec![0.0; 1].into_iter().chain(std::iter::repeat(10.0).take(20)).collect::<Vec<f32>>();
        let mut cost = vec![3.0; 21];
        cost[7] = 0.0;
        let s = smart_slices(1, 20, &sizes, 100.0, None, 0.0, &[], &cost);
        assert_eq!(s[0], (1, 7), "{:?}", s);
        // A manual break wins over everything.
        let s = smart_slices(1, 20, &sizes, 100.0, None, 0.0, &[3], &cost);
        assert_eq!(s[0], (1, 3));
        // Every entry is covered exactly once.
        let s = smart_slices(1, 20, &sizes, 100.0, None, 0.0, &[], &vec![0.0; 21]);
        assert_eq!(s.first().unwrap().0, 1);
        assert_eq!(s.last().unwrap().1, 20);
        for w in s.windows(2) {
            assert_eq!(w[0].1 + 1, w[1].0);
        }
    }
}
