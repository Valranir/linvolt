//! GTK4 + Libadwaita desktop frontend and client/chart library for `linvolt`.

pub mod chart;
pub mod client;
pub mod views;
pub mod window;

/// Theme-adaptive Libadwaita telemetry CSS stylesheet embedded at compile time.
pub const STYLE_CSS: &str = include_str!("style.css");

#[cfg(test)]
mod tests {
    use super::STYLE_CSS;

    #[test]
    fn style_css_avoids_gtk_4_16_custom_properties() {
        assert!(
            !STYLE_CSS.contains("var(--"),
            "style.css must use GTK 4.14 / Libadwaita 1.5 @named_colors instead of var(--...)"
        );
        assert!(STYLE_CSS.contains("@card_bg_color"));
        assert!(STYLE_CSS.contains("@window_fg_color"));
        assert!(STYLE_CSS.contains("@accent_color"));
        assert!(STYLE_CSS.contains("@warning_color"));
        assert!(STYLE_CSS.contains("@success_color"));
        assert!(STYLE_CSS.contains("@error_color"));
    }
}
