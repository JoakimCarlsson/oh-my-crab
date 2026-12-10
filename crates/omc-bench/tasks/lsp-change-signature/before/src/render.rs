/// How many cells a canvas `width` by `height` holds.
pub fn cells(width: u32, height: u32) -> usize {
    crate::shapes::area(width, height) as usize
}

/// A blank canvas of `width` by `height` cells.
pub fn canvas(width: u32, height: u32) -> Vec<char> {
    vec![' '; cells(width, height)]
}
