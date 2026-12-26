//! The installed modules, one line each.

/// Declares the files below as Rust modules and lists them in [`MODULES`].
macro_rules! modules {
    ($($name:ident,)*) => {
        $(pub mod $name;)*
        pub static MODULES: &[&crate::Module] = &[$(&$name::MODULE),*];
    };
}

// Later modules may use what earlier ones worked out. Delete a line, and its file, to remove one.
modules! {
}
