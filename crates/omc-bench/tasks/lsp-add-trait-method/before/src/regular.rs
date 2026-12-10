/// Implements `Shape` for a unit struct with the given name.
macro_rules! figure {
    ($ty:ident, $name:literal) => {
        /// A regular figure.
        pub struct $ty;

        impl crate::shape::Shape for $ty {
            fn name(&self) -> &'static str {
                $name
            }
        }
    };
}

figure!(Pentagon, "pentagon");
figure!(Hexagon, "hexagon");
