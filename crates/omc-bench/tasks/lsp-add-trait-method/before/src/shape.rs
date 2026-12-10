/// A figure that can name itself.
pub trait Shape {
    /// What the figure is called.
    fn name(&self) -> &'static str;
}
