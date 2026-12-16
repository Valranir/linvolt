//! GTK4 + Libadwaita desktop frontend and client/chart library for `linvolt`.

pub mod chart;
pub mod client;
pub mod views;
pub mod window;

/// Dark telemetry CSS stylesheet embedded at compile time.
pub const STYLE_CSS: &str = include_str!("style.css");
