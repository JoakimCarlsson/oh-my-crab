use crate::shapes::{self, Rect};

/// How a rectangle is measured.
pub type Measure = fn(u32, u32) -> u32;

/// The default measure.
pub const DEFAULT: Measure = shapes::area;

/// The total of `measure` over `rects`.
pub fn total(rects: &[Rect], measure: Measure) -> u32 {
    rects.iter().map(|r| measure(r.w, r.h)).sum()
}

/// The total area of `rects`.
pub fn total_area(rects: &[Rect]) -> u32 {
    total(rects, DEFAULT)
}
