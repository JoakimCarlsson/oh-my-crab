/// A rectangle measured in whole units.
#[derive(Clone, Copy, Debug)]
pub struct Rect {
    pub w: u32,
    pub h: u32,
}

/// The area of a rectangle `w` wide and `h` high.
pub fn area(w: u32, h: u32) -> u32 {
    w * h
}
