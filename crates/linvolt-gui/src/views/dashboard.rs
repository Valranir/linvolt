//! Dashboard view: hero telemetry KPIs, rolling Cairo chart, and Intel limit-reason badges.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;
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

/// Returns `true` when [`GuiSnapshot`] contains at least one live telemetry reading.
pub fn has_telemetry(snap: &GuiSnapshot) -> bool {
    let t = &snap.telemetry;
    t.package_power_w.is_some()
        || t.package_temp_c.is_some()
        || !t.core_temps_c.is_empty()
        || !t.core_freqs_mhz.is_empty()
        || t.limit_reasons.is_some()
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

struct LimitRowSpec {
    title: &'static str,
    subtitle: &'static str,
}

const LIMIT_ROWS: [LimitRowSpec; 6] = [
    LimitRowSpec {
        title: "THERMAL",
        subtitle: "Package thermal threshold",
    },
    LimitRowSpec {
        title: "PROCHOT",
        subtitle: "Processor hot assertion",
    },
    LimitRowSpec {
        title: "PL1",
        subtitle: "Sustained package power limit",
    },
    LimitRowSpec {
        title: "PL2",
        subtitle: "Short-term turbo power limit",
    },
    LimitRowSpec {
        title: "EDP / OTHER",
        subtitle: "Electrical design current or ring limit",
    },
    LimitRowSpec {
        title: "VR THERMAL",
        subtitle: "Voltage regulator thermal alert",
    },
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
    root: gtk4::Stack,
    status_page: adw::StatusPage,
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
            .spacing(18)
            .margin_top(24)
            .margin_bottom(24)
            .margin_start(18)
            .margin_end(18)
            .build();

        // 1. Hero KPI grid (4 native Libadwaita cards)
        let kpi_flow = gtk4::FlowBox::builder()
            .homogeneous(true)
            .min_children_per_line(2)
            .max_children_per_line(4)
            .column_spacing(12)
            .row_spacing(12)
            .selection_mode(gtk4::SelectionMode::None)
            .build();

        let (power_card, power_value, _) =
            build_hero_card("Package Power", "-- W", "RAPL PKG", Some("metric-power"));
        let (temp_card, temp_value, _) =
            build_hero_card("Package Temp", "-- °C", "Coretemp PKG", Some("metric-temp"));
        let (clock_card, clock_value, _) =
            build_hero_card("Core Clocks (Avg / Peak)", "-- MHz", "Online cores", None);
        let (profile_card, profile_value, epp_subtitle) =
            build_hero_card("Active Profile", "--", "EPP: --", Some("metric-healthy"));

        kpi_flow.insert(&power_card, -1);
        kpi_flow.insert(&temp_card, -1);
        kpi_flow.insert(&clock_card, -1);
        kpi_flow.insert(&profile_card, -1);
        container.append(&kpi_flow);

        // 2. Live Cairo rolling telemetry chart card
        let chart_card = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .css_classes(["card"])
            .build();

        let chart_inner = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(12)
            .margin_top(18)
            .margin_bottom(18)
            .margin_start(18)
            .margin_end(18)
            .build();

        let chart_title = gtk4::Label::builder()
            .label("Power & Temperature Telemetry")
            .xalign(0.0)
            .css_classes(["heading"])
            .build();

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

        chart_inner.append(&chart_title);
        chart_inner.append(&chart_area);
        chart_card.append(&chart_inner);
        container.append(&chart_card);

        // 3. 6-row Limit Reasons boxed-list section
        let limits_section = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(12)
            .build();

        let limits_header = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(12)
            .build();
        let limits_titles = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(2)
            .hexpand(true)
            .build();
        let limits_title = gtk4::Label::builder()
            .label("Limit Reasons")
            .xalign(0.0)
            .css_classes(["heading"])
            .build();
        let limits_subtitle = gtk4::Label::builder()
            .label("MSR 0x64F / 0x1B1 throttling and power-cap indicators")
            .xalign(0.0)
            .css_classes(["dim-label", "caption"])
            .build();
        limits_titles.append(&limits_title);
        limits_titles.append(&limits_subtitle);

        let clear_limits_btn = gtk4::Button::builder()
            .label("Clear Latched")
            .valign(gtk4::Align::Center)
            .tooltip_text("Clear latched throttling flags in MSR 0x64F, 0x1B1, and 0x19C")
            .build();
        clear_limits_btn.connect_clicked(move |_| {
            on_clear_limits();
        });
        limits_header.append(&limits_titles);
        limits_header.append(&clear_limits_btn);

        let limits_list = gtk4::ListBox::builder()
            .selection_mode(gtk4::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();

        let mut limit_badges = Vec::with_capacity(LIMIT_ROWS.len());
        for spec in LIMIT_ROWS {
            let row = adw::ActionRow::builder()
                .title(spec.title)
                .subtitle(spec.subtitle)
                .build();
            let status_label = gtk4::Label::builder()
                .label("CLEAR")
                .valign(gtk4::Align::Center)
                .css_classes(["badge-clear"])
                .build();
            row.add_suffix(&status_label);
            limits_list.append(&row);
            limit_badges.push(LimitBadgeWidgets { status_label });
        }

        limits_section.append(&limits_header);
        limits_section.append(&limits_list);
        container.append(&limits_section);

        let clamp = adw::Clamp::builder()
            .maximum_size(920)
            .tightening_threshold(600)
            .child(&container)
            .build();

        let scrolled = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vexpand(true)
            .hexpand(true)
            .child(&clamp)
            .build();

        let status_page = adw::StatusPage::builder()
            .icon_name("network-offline-symbolic")
            .title("Telemetry Unavailable")
            .description("Connect to linvoltd or launch with --mock to inspect live telemetry.")
            .vexpand(true)
            .hexpand(true)
            .build();

        let root = gtk4::Stack::builder()
            .transition_type(gtk4::StackTransitionType::Crossfade)
            .transition_duration(150)
            .vexpand(true)
            .hexpand(true)
            .build();
        root.add_named(&scrolled, Some("content"));
        root.add_named(&status_page, Some("disconnected"));
        root.set_visible_child_name("disconnected");

        Self {
            root,
            status_page,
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
    pub fn widget(&self) -> &gtk4::Stack {
        &self.root
    }

    /// Displays the empty/disconnected [`adw::StatusPage`] with a diagnostic message.
    pub fn show_disconnected(&self, reason: &str) {
        self.status_page
            .set_icon_name(Some("network-offline-symbolic"));
        self.status_page.set_title("Daemon Disconnected");
        let desc = if reason.trim().is_empty() {
            "Unable to reach linvoltd. Start the daemon or launch with --mock."
        } else {
            reason
        };
        self.status_page.set_description(Some(desc));
        self.root.set_visible_child_name("disconnected");
    }

    /// Updates KPI cards and limit badges from `snap` without pushing a new chart sample.
    pub fn update(&self, snap: &GuiSnapshot) {
        if !has_telemetry(snap) {
            self.status_page
                .set_icon_name(Some("utilities-system-monitor-symbolic"));
            self.status_page.set_title("No Telemetry Data");
            self.status_page.set_description(Some(
                "Power, temperature, clock, and limit-reason sensors are not reporting yet.",
            ));
            self.root.set_visible_child_name("disconnected");
            return;
        }

        self.root.set_visible_child_name("content");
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
        .css_classes(["card"])
        .build();

    let inner = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(6)
        .margin_top(18)
        .margin_bottom(18)
        .margin_start(18)
        .margin_end(18)
        .build();

    let title_label = gtk4::Label::builder()
        .label(title)
        .xalign(0.0)
        .css_classes(["dim-label", "caption"])
        .build();

    let value_label = gtk4::Label::builder()
        .label(initial_value)
        .xalign(0.0)
        .css_classes(["telemetry-value", "title-1", "numeric"])
        .build();
    if let Some(css) = accent_class {
        value_label.add_css_class(css);
    }

    let subtitle_label = gtk4::Label::builder()
        .label(initial_subtitle)
        .xalign(0.0)
        .css_classes(["dim-label", "caption"])
        .build();

    inner.append(&title_label);
    inner.append(&value_label);
    inner.append(&subtitle_label);
    card.append(&inner);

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
    use linvolt_core::telemetry::TelemetrySnapshot;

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
    fn has_telemetry_detects_empty_and_populated_snapshots() {
        let client = MockGuiClient::new();
        let mut snap = client.fetch_snapshot().unwrap();
        assert!(has_telemetry(&snap));

        snap.telemetry = TelemetrySnapshot {
            package_power_w: None,
            package_temp_c: None,
            core_temps_c: Vec::new(),
            core_freqs_mhz: Vec::new(),
            limit_reasons: None,
        };
        assert!(!has_telemetry(&snap));

        snap.telemetry.package_temp_c = Some(52.0);
        assert!(has_telemetry(&snap));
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
