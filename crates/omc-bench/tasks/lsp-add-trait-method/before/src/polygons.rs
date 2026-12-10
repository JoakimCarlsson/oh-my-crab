use crate::shape::Shape;

/// A triangle.
pub struct Triangle;

/// A square.
pub struct Square;

impl Shape for Triangle {
    fn name(&self) -> &'static str {
        "triangle"
    }
}

impl crate::shape::Shape for Square {
    fn name(&self) -> &'static str {
        "square"
    }
}
