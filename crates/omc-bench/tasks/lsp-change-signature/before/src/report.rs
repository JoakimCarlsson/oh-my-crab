use crate::shapes::{Rect, area as surface};

/// One line per rectangle with its surface.
pub fn report(rects: &[Rect]) -> Vec<String> {
    rects
        .iter()
        .map(|r| format!("{}x{} = {}", r.w, r.h, surface(r.w, r.h)))
        .collect()
}
