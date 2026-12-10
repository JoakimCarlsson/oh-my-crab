use crate::shape::Shape;

/// A circle of the given radius.
pub struct Circle(pub f64);

impl Shape for Circle {
    fn name(&self) -> &'static str {
        "circle"
    }
}
