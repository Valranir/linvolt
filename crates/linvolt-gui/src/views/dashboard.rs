//! Dashboard view: hero telemetry KPIs, rolling Cairo chart, and Intel limit-reason badges.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::prelude::*;
use linvolt_core::telemetry::{LimitReasonFlag, LimitReasons};

use crate::chart::{draw_telemetry_chart, ChartBuffer};
use crate::client::GuiSnapshot;

/// Visual state for a single Intel throttling/limit-reason badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitBadgeState {
    Active,
    Latched,
    Clear,
}

impl LimitBadgeState {
    /// Returns the CSS class matching this badge state.
    pub fn css_class(self) -> &'static str {
        match self {
            Self::Active => "badge-active",
            Self::Latched => "badge-latched",
            Self::Clear => "badge-clear",
        }
    }

    /// Returns the short uppercase status label for this badge state.
    pub fn status_text(self) -> &'static str {
        match self {
            Self::Active => "ACTIVE",
            Self::Latched => "LATCHED",
            Self::Clear => "CLEAR",
        }
    }
}

/// Classifies an Intel [`LimitReasonFlag`] into [`LimitBadgeState`].
pub fn classify_limit_flag(flag: &LimitReasonFlag) -> LimitBadgeState {
    if flag.active {
        LimitBadgeState::Active
    } else if flag.latched {
        LimitBadgeState::Latched
    } else {
        LimitBadgeState::Clear
    }
}

/// Formats package power telemetry in watts (`"-- W"` when unavailable or non-finite).
pub fn format_power_metric(power_w: Option<f64>) -> String {
    match power_w {
        Some(w) if w.is_finite() => format!("{w:.1} W"),
        _ => "-- W".to_string(),
    }
}

/// Formats package temperature telemetry in degrees Celsius (`"-- °C"` when unavailable or non-finite).
pub fn format_temp_metric(temp_c: Option<f64>) -> String {
    match temp_c {
        Some(t) if t.is_finite() => format!("{t:.1} °C"),
        _ => "-- °C".to_string(),
    }
}

/// Formats core frequency telemetry as `"avg / peak MHz"` (`"-- MHz"` when empty).
pub fn format_clock_metric(freqs_mhz: &[u32]) -> String {
    if freqs_mhz.is_empty() {
        return "-- MHz".to_string();
    }
    let sum: u64 = freqs_mhz.iter().map(|&f| u64::from(f)).sum();
    let count = freqs_mhz.len() as f64;
    let avg = (sum as f64 / count).round() as u32;
    let peak = freqs_mhz.iter().copied().max().unwrap_or(0);
    format!("{avg} / {peak} MHz")
}

/// Formats the active EPP subtitle from [`GuiSnapshot`].
pub fn format_epp_subtitle(snap: &GuiSnapshot) -> String {
    let epp = snap
        .hwp
        .as_ref()
        .and_then(|h| h.domains.first())
        .and_then(|d| d.epp.as_deref());
    match epp {
        Some(val) if !val.trim().is_empty() => format!("EPP: {val}"),
        _ => "EPP: --".to_string(),
    }
}

const LIMIT_LABELS: [&str; 6] = [
    "THERMAL",
    "PROCHOT",
    "PL1",
    "PL2",
    "EDP / OTHER",
    "VR THERMAL",
];

fn extract_limit_flags(reasons: &LimitReasons) -> [LimitReasonFlag; 6] {
    [
        reasons.thermal,
        reasons.prochot,
        reasons.pl1,
        reasons.pl2,
        reasons.edp_other,
        reasons.vr_thermal,
    ]
}

#[derive(Clone)]
struct LimitBadgeWidgets {
    status_label: gtk4::Label,
}

/// Live telemetry Dashboard view with KPI cards, Cairo chart, and Intel limit-reason badges.
#[derive(Clone)]
pub struct DashboardView {
    root: gtk4::ScrolledWindow,
    power_value: gtk4::Label,
    temp_value: gtk4::Label,
    clock_value: gtk4::Label,
    profile_value: gtk4::Label,
    epp_subtitle: gtk4::Label,
    chart_buffer: Rc<RefCell<ChartBuffer>>,
    chart_area: gtk4::DrawingArea,
    limit_badges: Vec<LimitBadgeWidgets>,
    clear_limits_btn: gtk4::Button,
}

impl DashboardView {
    /// Builds the Dashboard view and wires the **Clear Latched** action callback.
    pub fn new(on_clear_limits: impl Fn() + 'static) -> Self {
        let container = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(16)
            .margin_top(16)
            .margin_bottom(16)
            .margin_start(16)
            .margin_end(16)
            .build();

        // 1. Hero KPI grid (4 cards)
        let kpi_flow = gtk4::FlowBox::builder()
            .homogeneous(true)
            .min_children_per_line(2)
            .max_children_per_line(4)
            .column_spacing(12)
            .row_spacing(12)
            .selection_mode(gtk4::SelectionMode::None)
            .build();

        let (power_card, power_value, _) =
            build_hero_card("Package Power", "-- W", "RAPL PKG", Some("power-accent"));
        let (temp_card, temp_value, _) =
            build_hero_card("Package Temp", "-- °C", "Coretemp PKG", Some("temp-accent"));
        let (clock_card, clock_value, _) =
            build_hero_card("Core Clocks (Avg / Peak)", "-- MHz", "Online cores", None);
        let (profile_card, profile_value, epp_subtitle) =
            build_hero_card("Active Profile", "--", "EPP: --", Some("healthy-accent"));

        kpi_flow.insert(&power_card, -1);
        kpi_flow.insert(&temp_card, -1);
        kpi_flow.insert(&clock_card, -1);
        kpi_flow.insert(&profile_card, -1);
        container.append(&kpi_flow);

        // 2. Live Cairo rolling telemetry chart card
        let chart_card = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(10)
            .margin_top(4)
            .css_classes(["telemetry-card"])
            .build();
        chart_card.set_margin_bottom(0);

        let chart_inner = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(10)
            .margin_top(14)
            .margin_bottom(14)
            .margin_start(16)
            .margin_end(16)
            .build();

        let chart_header = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(12)
            .build();
        let chart_title = gtk4::Label::builder()
            .label("Power & Temperature Telemetry")
            .xalign(0.0)
            .hexpand(true)
            .css_classes(["heading"])
            .build();
        let power_legend = gtk4::Label::builder()
            .label("Power (W)")
            .css_classes(["power-accent", "caption-heading"])
            .build();
        let temp_legend = gtk4::Label::builder()
            .label("Temp (°C)")
            .css_classes(["temp-accent", "caption-heading"])
            .build();
        chart_header.append(&chart_title);
        chart_header.append(&power_legend);
        chart_header.append(&temp_legend);

        let chart_buffer = Rc::new(RefCell::new(ChartBuffer::new()));
        let chart_area = gtk4::DrawingArea::builder()
            .content_height(240)
            .hexpand(true)
            .build();
        {
            let buf_ref = Rc::clone(&chart_buffer);
            chart_area.set_draw_func(move |_, cr, width, height| {
                let buf = buf_ref.borrow();
                draw_telemetry_chart(cr, width, height, &buf);
            });
        }

        chart_inner.append(&chart_header);
        chart_inner.append(&chart_area);
        chart_card.append(&chart_inner);
        container.append(&chart_card);

        // 3. 6-badge Limit Reasons grid
        let limits_card = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .css_classes(["telemetry-card"])
            .build();
        let limits_inner = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(12)
            .margin_top(14)
            .margin_bottom(14)
            .margin_start(16)
            .margin_end(16)
            .build();

        let limits_header = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(12)
            .build();
        let limits_title = gtk4::Label::builder()
            .label("Limit Reasons (MSR 0x64F / 0x1B1)")
            .xalign(0.0)
            .hexpand(true)
            .css_classes(["heading"])
            .build();
        let clear_limits_btn = gtk4::Button::builder()
            .label("Clear Latched")
            .tooltip_text("Clear latched throttling flags in MSR 0x64F, 0x1B1, and 0x19C")
            .build();
        clear_limits_btn.connect_clicked(move |_| {
            on_clear_limits();
        });
        limits_header.append(&limits_title);
        limits_header.append(&clear_limits_btn);

        let limits_flow = gtk4::FlowBox::builder()
            .homogeneous(true)
            .min_children_per_line(2)
            .max_children_per_line(3)
            .column_spacing(10)
            .row_spacing(10)
            .selection_mode(gtk4::SelectionMode::None)
            .build();

        let mut limit_badges = Vec::with_capacity(LIMIT_LABELS.len());
        for label_text in LIMIT_LABELS {
            let tile = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Horizontal)
                .spacing(10)
                .css_classes(["muted-surface"])
                .build();
            let tile_inner = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Horizontal)
                .spacing(10)
                .margin_top(10)
                .margin_bottom(10)
                .margin_start(12)
                .margin_end(12)
                .hexpand(true)
                .build();
            let name_label = gtk4::Label::builder()
                .label(label_text)
                .xalign(0.0)
                .hexpand(true)
                .css_classes(["caption-heading"])
                .build();
            let status_label = gtk4::Label::builder()
                .label("CLEAR")
                .css_classes(["badge-clear"])
                .build();
            tile_inner.append(&name_label);
            tile_inner.append(&status_label);
            tile.append(&tile_inner);
            limits_flow.insert(&tile, -1);
            limit_badges.push(LimitBadgeWidgets { status_label });
        }

        limits_inner.append(&limits_header);
        limits_inner.append(&limits_flow);
        limits_card.append(&limits_inner);
        container.append(&limits_card);

        let root = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vexpand(true)
            .hexpand(true)
            .child(&container)
            .build();

        Self {
            root,
            power_value,
            temp_value,
            clock_value,
            profile_value,
            epp_subtitle,
            chart_buffer,
            chart_area,
            limit_badges,
            clear_limits_btn,
        }
    }

    /// Returns the root widget for embedding inside the navigation stack.
    pub fn widget(&self) -> &gtk4::ScrolledWindow {
        &self.root
    }

    /// Updates KPI cards and limit badges from `snap` without pushing a new chart sample.
    pub fn update(&self, snap: &GuiSnapshot) {
        self.power_value
            .set_text(&format_power_metric(snap.telemetry.package_power_w));
        self.temp_value
            .set_text(&format_temp_metric(snap.telemetry.package_temp_c));
        self.clock_value
            .set_text(&format_clock_metric(&snap.telemetry.core_freqs_mhz));
        self.profile_value.set_text(&snap.active_profile);
        self.epp_subtitle.set_text(&format_epp_subtitle(snap));

        self.clear_limits_btn
            .set_sensitive(!snap.safe_mode && snap.telemetry.limit_reasons.is_some());

        match &snap.telemetry.limit_reasons {
            Some(reasons) => {
                let flags = extract_limit_flags(reasons);
                for (badge, flag) in self.limit_badges.iter().zip(flags.iter()) {
                    let state = classify_limit_flag(flag);
                    set_badge_style(&badge.status_label, state.css_class(), state.status_text());
                }
            }
            None => {
                for badge in &self.limit_badges {
                    set_badge_style(&badge.status_label, "status-pill", "N/A");
                }
            }
        }
    }

    /// Appends the latest power/temperature reading to [`ChartBuffer`], updates widgets, and redraws.
    pub fn push_sample_and_update(&self, snap: &GuiSnapshot) {
        if snap.telemetry.package_power_w.is_some() || snap.telemetry.package_temp_c.is_some() {
            let power = snap.telemetry.package_power_w.unwrap_or(f64::NAN);
            let temp = snap.telemetry.package_temp_c.unwrap_or(f64::NAN);
            self.chart_buffer.borrow_mut().push(power, temp);
            self.chart_area.queue_draw();
        }
        self.update(snap);
    }
}

fn build_hero_card(
    title: &str,
    initial_value: &str,
    initial_subtitle: &str,
    accent_class: Option<&str>,
) -> (gtk4::Box, gtk4::Label, gtk4::Label) {
    let card = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(6)
        .css_classes(["hero-card"])
        .build();

    let title_label = gtk4::Label::builder()
        .label(title)
        .xalign(0.0)
        .css_classes(["text-muted", "caption"])
        .build();

    let value_label = gtk4::Label::builder()
        .label(initial_value)
        .xalign(0.0)
        .css_classes(["telemetry-value", "title-2"])
        .build();
    if let Some(css) = accent_class {
        value_label.add_css_class(css);
    }

    let subtitle_label = gtk4::Label::builder()
        .label(initial_subtitle)
        .xalign(0.0)
        .css_classes(["text-muted", "caption"])
        .build();

    card.append(&title_label);
    card.append(&value_label);
    card.append(&subtitle_label);

    (card, value_label, subtitle_label)
}

fn set_badge_style(label: &gtk4::Label, active_class: &str, text: &str) {
    for cls in [
        "badge-active",
        "badge-latched",
        "badge-clear",
        "status-pill",
    ] {
        label.remove_css_class(cls);
    }
    label.add_css_class(active_class);
    label.set_text(text);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{GuiClient, MockGuiClient};

    #[test]
    fn classify_limit_flag_distinguishes_active_latched_and_clear() {
        let active_only = LimitReasonFlag {
            active: true,
            latched: false,
        };
        let active_and_latched = LimitReasonFlag {
            active: true,
            latched: true,
        };
        let latched_only = LimitReasonFlag {
            active: false,
            latched: true,
        };
        let clear = LimitReasonFlag {
            active: false,
            latched: false,
        };

        assert_eq!(classify_limit_flag(&active_only), LimitBadgeState::Active);
        assert_eq!(
            classify_limit_flag(&active_and_latched),
            LimitBadgeState::Active
        );
        assert_eq!(classify_limit_flag(&latched_only), LimitBadgeState::Latched);
        assert_eq!(classify_limit_flag(&clear), LimitBadgeState::Clear);

        assert_eq!(LimitBadgeState::Active.css_class(), "badge-active");
        assert_eq!(LimitBadgeState::Latched.css_class(), "badge-latched");
        assert_eq!(LimitBadgeState::Clear.css_class(), "badge-clear");
        assert_eq!(LimitBadgeState::Active.status_text(), "ACTIVE");
        assert_eq!(LimitBadgeState::Latched.status_text(), "LATCHED");
        assert_eq!(LimitBadgeState::Clear.status_text(), "CLEAR");
    }

    #[test]
    fn format_power_metric_handles_values_none_and_non_finite() {
        assert_eq!(format_power_metric(Some(42.36)), "42.4 W");
        assert_eq!(format_power_metric(Some(0.0)), "0.0 W");
        assert_eq!(format_power_metric(None), "-- W");
        assert_eq!(format_power_metric(Some(f64::NAN)), "-- W");
        assert_eq!(format_power_metric(Some(f64::INFINITY)), "-- W");
    }

    #[test]
    fn format_temp_metric_handles_values_none_and_non_finite() {
        assert_eq!(format_temp_metric(Some(68.24)), "68.2 °C");
        assert_eq!(format_temp_metric(None), "-- °C");
        assert_eq!(format_temp_metric(Some(f64::NAN)), "-- °C");
    }

    #[test]
    fn format_clock_metric_computes_avg_and_peak_or_placeholder() {
        assert_eq!(format_clock_metric(&[]), "-- MHz");
        assert_eq!(format_clock_metric(&[3600]), "3600 / 3600 MHz");
        assert_eq!(format_clock_metric(&[2000, 3000, 4000]), "3000 / 4000 MHz");
        assert_eq!(
            format_clock_metric(&[2400, 2400, 4600, 4600]),
            "3500 / 4600 MHz"
        );
    }

    #[test]
    fn format_epp_subtitle_reads_hwp_domain_or_falls_back() {
        let client = MockGuiClient::new();
        let mut snap = client.fetch_snapshot().unwrap();
        let expected_epp = snap
            .hwp
            .as_ref()
            .and_then(|h| h.domains.first())
            .and_then(|d| d.epp.clone())
            .unwrap();
        assert_eq!(format_epp_subtitle(&snap), format!("EPP: {expected_epp}"));

        snap.hwp = None;
        assert_eq!(format_epp_subtitle(&snap), "EPP: --");
    }
}
