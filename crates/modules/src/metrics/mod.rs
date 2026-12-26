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
    rent,
    crime,
    daily_needs,
    walkability,
    transit_access,
    stations,
    night_service,
    step_free,
    parks,
    tree_canopy,
    noise,
    outlook,
    hills,
    eating_out,
    cycling,
    schools,
    hazards,
    crashes,
    living_cost,
}
