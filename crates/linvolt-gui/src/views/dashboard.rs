//! Dashboard view: CPU identity & specs card, dedicated rolling Cairo charts, per-core sensors, and compact limit badges.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk4::prelude::*;
use libadwaita as adw;
use linvolt_core::fivr::VoltagePlane;
use linvolt_core::hwp::CoreDomain;
use linvolt_core::telemetry::{LimitReasonFlag, LimitReasons};

use crate::chart::{
    draw_clock_chart_themed, draw_single_metric_chart_themed, ChartBuffer, SingleMetricChartConfig,
};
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

    /// Returns the CSS class for the enclosing compact limit tile.
    pub fn tile_css_class(self) -> Option<&'static str> {
        match self {
            Self::Active => Some("limit-tile-active"),
            Self::Latched => Some("limit-tile-latched"),
            Self::Clear => None,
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

/// Formats core frequency telemetry as GHz display strings plus numeric `(avg_ghz, peak_ghz)`.
pub fn format_clock_ghz_summary(freqs_mhz: &[u32]) -> (String, String, f64, f64) {
    if freqs_mhz.is_empty() {
        return (
            "-- GHz".to_string(),
            "Waiting for clocks".to_string(),
            f64::NAN,
            f64::NAN,
        );
    }
    let sum: u64 = freqs_mhz.iter().map(|&f| u64::from(f)).sum();
    let avg_ghz = (sum as f64 / freqs_mhz.len() as f64) / 1000.0;
    let peak_ghz = f64::from(freqs_mhz.iter().copied().max().unwrap_or(0)) / 1000.0;
    (
        format!("{avg_ghz:.2} GHz"),
        format!("Peak {peak_ghz:.2} GHz · {}T", freqs_mhz.len()),
        avg_ghz,
        peak_ghz,
    )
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

/// Formats a compact hardware topology and power/thermal spec line for the CPU hero header.
pub fn format_cpu_specs_line(snap: &GuiSnapshot) -> String {
    let mut parts = Vec::new();

    if let Some(hwp) = &snap.hwp {
        let total_threads: usize = hwp.domains.iter().map(|d| d.policies.len()).sum();
        if hwp.is_hybrid {
            let p_threads: usize = hwp
                .domains
                .iter()
                .filter(|d| d.domain == CoreDomain::PCore)
                .map(|d| d.policies.len())
                .sum();
            let e_threads: usize = hwp
                .domains
                .iter()
                .filter(|d| d.domain == CoreDomain::ECore)
                .map(|d| d.policies.len())
                .sum();
            let phys_cores = snap.telemetry.core_temps_c.len();
            if phys_cores > 0 {
                parts.push(format!(
                    "{phys_cores} Cores ({p_threads}P + {e_threads}E threads)"
                ));
            } else {
                parts.push(format!(
                    "{total_threads}T Hybrid ({p_threads}P + {e_threads}E)"
                ));
            }
        } else if total_threads > 0 {
            let phys_cores = snap.telemetry.core_temps_c.len();
            if phys_cores > 0 {
                parts.push(format!("{phys_cores} Cores · {total_threads} Threads"));
            } else {
                parts.push(format!("{total_threads} Threads"));
            }
        }
    }

    if let Some(thermal) = &snap.thermal {
        let effective = thermal.tjmax_c.saturating_sub(thermal.prochot_offset_c);
        if thermal.prochot_offset_c > 0 {
            parts.push(format!("TjMax {}°C (eff. {effective}°C)", thermal.tjmax_c));
        } else {
            parts.push(format!("TjMax {}°C", thermal.tjmax_c));
        }
    }

    if let Some(tpl) = &snap.tpl {
        parts.push(format!(
            "PL1 {:.0}W / PL2 {:.0}W",
            tpl.pl1.watts, tpl.pl2.watts
        ));
    }

    if parts.is_empty() {
        "Intel Hardware Telemetry".to_string()
    } else {
        parts.join("  ·  ")
    }
}

/// Formats active FIVR undervolt summary `(value, subtitle, css_class)` for the CPU specs strip.
pub fn format_fivr_summary(snap: &GuiSnapshot) -> (String, String, &'static str) {
    if !snap.fivr_locked_planes.is_empty() {
        return (
            "Locked".to_string(),
            "BIOS OC Lock active".to_string(),
            "metric-warning",
        );
    }

    let Some(planes) = &snap.fivr else {
        return (
            "-- mV".to_string(),
            snap.fivr_note
                .as_deref()
                .map(|_| "MSR readback unavailable".to_string())
                .unwrap_or_else(|| "Unavailable".to_string()),
            "dim-label",
        );
    };

    let core_mv = planes
        .iter()
        .find(|p| p.plane == VoltagePlane::Core)
        .map(|p| p.offset_mv)
        .unwrap_or(0.0);
    let cache_mv = planes
        .iter()
        .find(|p| p.plane == VoltagePlane::Cache)
        .map(|p| p.offset_mv)
        .unwrap_or(0.0);
    let gpu_mv = planes
        .iter()
        .find(|p| p.plane == VoltagePlane::Gpu)
        .map(|p| p.offset_mv)
        .unwrap_or(0.0);

    let any_active = planes.iter().any(|p| p.offset_mv.abs() >= 0.5);
    let value = if core_mv.abs() < 0.05 {
        "0.0 mV".to_string()
    } else {
        format!("{core_mv:+.1} mV")
    };
    let subtitle = if any_active {
        format!("Cache {cache_mv:+.0} mV · GPU {gpu_mv:+.0} mV")
    } else {
        "Stock voltage (0 mV offset)".to_string()
    };
    let css = if any_active {
        "metric-healthy"
    } else {
        "metric-accent"
    };
    (value, subtitle, css)
}

fn format_hwp_bounds_footer(snap: &GuiSnapshot) -> String {
    let Some(hwp) = &snap.hwp else {
        return "Frequency bounds unavailable".to_string();
    };
    if hwp.domains.is_empty() {
        return "No active cpufreq domains".to_string();
    }
    hwp.domains
        .iter()
        .map(|d| {
            let name = match d.domain {
                CoreDomain::PCore => "P-Core",
                CoreDomain::ECore => "E-Core",
                CoreDomain::Unified => "All Cores",
            };
            format!("{name}: {}–{} MHz", d.scaling_min_mhz, d.scaling_max_mhz)
        })
        .collect::<Vec<_>>()
        .join("  ·  ")
}

struct LimitRowSpec {
    title: &'static str,
    subtitle: &'static str,
}

const LIMIT_ROWS: [LimitRowSpec; 6] = [
    LimitRowSpec {
        title: "THERMAL",
        subtitle: "Package thermal threshold (TjMax)",
    },
    LimitRowSpec {
        title: "PROCHOT",
        subtitle: "Processor hot assertion (MSR 0x1B1/0x64F)",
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
    tile_box: gtk4::Box,
    status_label: gtk4::Label,
}

#[derive(Clone)]
struct CoreCellWidgets {
    temp_label: gtk4::Label,
    bar: gtk4::ProgressBar,
}

/// Live telemetry Dashboard view with CPU hero card, 3 dedicated Cairo charts, per-core sensors, and compact limit badges.
#[derive(Clone)]
pub struct DashboardView {
    root: gtk4::Stack,
    status_page: adw::StatusPage,
    cpu_model_label: gtk4::Label,
    cpu_specs_label: gtk4::Label,
    profile_chip: gtk4::Label,
    fivr_chip: gtk4::Label,
    power_value: gtk4::Label,
    power_subtitle: gtk4::Label,
    power_bar: gtk4::ProgressBar,
    temp_value: gtk4::Label,
    temp_subtitle: gtk4::Label,
    temp_bar: gtk4::ProgressBar,
    clock_value: gtk4::Label,
    clock_subtitle: gtk4::Label,
    clock_bar: gtk4::ProgressBar,
    fivr_value: gtk4::Label,
    fivr_subtitle: gtk4::Label,
    power_chart_badge: gtk4::Label,
    temp_chart_badge: gtk4::Label,
    clock_chart_badge: gtk4::Label,
    chart_buffer: Rc<RefCell<ChartBuffer>>,
    pl1_ref_w: Rc<Cell<Option<f64>>>,
    tjmax_ref_c: Rc<Cell<Option<f64>>>,
    power_chart_area: gtk4::DrawingArea,
    temp_chart_area: gtk4::DrawingArea,
    clock_chart_area: gtk4::DrawingArea,
    core_summary_label: gtk4::Label,
    core_grid: gtk4::FlowBox,
    core_cells: Rc<RefCell<Vec<CoreCellWidgets>>>,
    core_empty_label: gtk4::Label,
    hwp_bounds_label: gtk4::Label,
    limit_badges: Vec<LimitBadgeWidgets>,
    clear_limits_btn: gtk4::Button,
}

impl DashboardView {
    /// Builds the Dashboard view and wires the **Clear Latched** action callback.
    pub fn new(on_clear_limits: impl Fn() + 'static) -> Self {
        let container = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(16)
            .margin_top(24)
            .margin_bottom(24)
            .margin_start(24)
            .margin_end(24)
            .build();

        // 1. Flat CPU Identity Header (directly on canvas)
        let hero_header = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(12)
            .margin_bottom(2)
            .build();

        let cpu_title_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(2)
            .hexpand(true)
            .build();
        let cpu_model_label = gtk4::Label::builder()
            .label("Detecting Intel CPU...")
            .xalign(0.0)
            .wrap(true)
            .css_classes(["title-2"])
            .build();
        let cpu_specs_label = gtk4::Label::builder()
            .label("Waiting for hardware topology & limits")
            .xalign(0.0)
            .wrap(true)
            .css_classes(["caption", "dim-label"])
            .build();
        cpu_title_box.append(&cpu_model_label);
        cpu_title_box.append(&cpu_specs_label);

        let chips_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .valign(gtk4::Align::Center)
            .build();
        let profile_chip = gtk4::Label::builder()
            .label("--")
            .css_classes(["chip-pill"])
            .build();
        let fivr_chip = gtk4::Label::builder()
            .label("FIVR --")
            .css_classes(["chip-pill"])
            .build();
        chips_box.append(&profile_chip);
        chips_box.append(&fivr_chip);

        hero_header.append(&cpu_title_box);
        hero_header.append(&chips_box);
        container.append(&hero_header);

        // 2. Unified 4-Column Telemetry Strip (single Libadwaita card with hairline dividers)
        let telemetry_strip = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .homogeneous(false)
            .css_classes(["card"])
            .build();

        let (power_tile, power_value, power_subtitle, power_bar) = build_stat_cell_with_bar(
            "Package Power",
            "-- W",
            "RAPL PKG",
            "metric-power",
            "bar-power",
        );
        let (temp_tile, temp_value, temp_subtitle, temp_bar) = build_stat_cell_with_bar(
            "Package Temp",
            "-- °C",
            "Coretemp PKG",
            "metric-temp",
            "bar-temp",
        );
        let (clock_tile, clock_value, clock_subtitle, clock_bar) = build_stat_cell_with_bar(
            "Core Clocks",
            "-- GHz",
            "Peak -- GHz",
            "metric-clock",
            "bar-clock",
        );
        let (fivr_tile, fivr_value, fivr_subtitle) =
            build_stat_cell("Core Undervolt", "-- mV", "FIVR Offset", "metric-accent");

        let strip_size_group = gtk4::SizeGroup::new(gtk4::SizeGroupMode::Horizontal);
        strip_size_group.add_widget(&power_tile);
        strip_size_group.add_widget(&temp_tile);
        strip_size_group.add_widget(&clock_tile);
        strip_size_group.add_widget(&fivr_tile);

        telemetry_strip.append(&power_tile);
        telemetry_strip.append(&build_vertical_divider());
        telemetry_strip.append(&temp_tile);
        telemetry_strip.append(&build_vertical_divider());
        telemetry_strip.append(&clock_tile);
        telemetry_strip.append(&build_vertical_divider());
        telemetry_strip.append(&fivr_tile);
        container.append(&telemetry_strip);

        // Shared chart state
        let chart_buffer = Rc::new(RefCell::new(ChartBuffer::new()));
        let pl1_ref_w: Rc<Cell<Option<f64>>> = Rc::new(Cell::new(None));
        let tjmax_ref_c: Rc<Cell<Option<f64>>> = Rc::new(Cell::new(None));

        // 3. Primary Telemetry Charts Row (Power W + Temperature °C side by side)
        let primary_charts_row = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .homogeneous(true)
            .spacing(14)
            .hexpand(true)
            .build();

        let (power_chart_card, power_chart_badge, power_chart_area) =
            build_chart_card("Package Power", "-- W", 160);
        {
            let buf_ref = Rc::clone(&chart_buffer);
            let pl1_ref = Rc::clone(&pl1_ref_w);
            power_chart_area.set_draw_func(move |_, cr, width, height| {
                let is_dark = adw::StyleManager::default().is_dark();
                let rgb = if is_dark {
                    (98.0 / 255.0, 160.0 / 255.0, 234.0 / 255.0)
                } else {
                    (53.0 / 255.0, 132.0 / 255.0, 228.0 / 255.0)
                };
                let buf = buf_ref.borrow();
                draw_single_metric_chart_themed(
                    cr,
                    width,
                    height,
                    &buf,
                    buf.power_bounds(),
                    |s| s.power_w,
                    &SingleMetricChartConfig {
                        rgb,
                        unit: "W",
                        precision: 0,
                        reference_line: pl1_ref.get().map(|w| (w, "PL1")),
                    },
                    is_dark,
                );
            });
        }

        let (temp_chart_card, temp_chart_badge, temp_chart_area) =
            build_chart_card("Package Temperature", "-- °C", 160);
        {
            let buf_ref = Rc::clone(&chart_buffer);
            let tj_ref = Rc::clone(&tjmax_ref_c);
            temp_chart_area.set_draw_func(move |_, cr, width, height| {
                let is_dark = adw::StyleManager::default().is_dark();
                let rgb = if is_dark {
                    (1.0, 163.0 / 255.0, 72.0 / 255.0)
                } else {
                    (230.0 / 255.0, 97.0 / 255.0, 0.0)
                };
                let buf = buf_ref.borrow();
                draw_single_metric_chart_themed(
                    cr,
                    width,
                    height,
                    &buf,
                    buf.temp_bounds(),
                    |s| s.temp_c,
                    &SingleMetricChartConfig {
                        rgb,
                        unit: "°C",
                        precision: 0,
                        reference_line: tj_ref.get().map(|c| (c, "Limit")),
                    },
                    is_dark,
                );
            });
        }

        primary_charts_row.append(&power_chart_card);
        primary_charts_row.append(&temp_chart_card);
        container.append(&primary_charts_row);

        // 4. Detailed Core Telemetry Row (Core Frequency Chart + Per-Core Live Temperatures)
        let core_row_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .homogeneous(true)
            .spacing(14)
            .hexpand(true)
            .build();

        let (clock_chart_card, clock_chart_badge, clock_chart_area) =
            build_chart_card("Core Frequency", "-- GHz", 150);
        {
            let buf_ref = Rc::clone(&chart_buffer);
            clock_chart_area.set_draw_func(move |_, cr, width, height| {
                let is_dark = adw::StyleManager::default().is_dark();
                let buf = buf_ref.borrow();
                draw_clock_chart_themed(cr, width, height, &buf, is_dark);
            });
        }

        let per_core_card = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .hexpand(true)
            .css_classes(["card"])
            .build();
        let per_core_inner = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(10)
            .margin_top(16)
            .margin_bottom(14)
            .margin_start(16)
            .margin_end(16)
            .build();

        let per_core_header = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(10)
            .build();
        let per_core_title = gtk4::Label::builder()
            .label("Per-Core Temperatures")
            .xalign(0.0)
            .hexpand(true)
            .css_classes(["heading"])
            .build();
        let core_summary_label = gtk4::Label::builder()
            .label("-- Cores")
            .valign(gtk4::Align::Center)
            .css_classes(["caption", "dim-label"])
            .build();
        per_core_header.append(&per_core_title);
        per_core_header.append(&core_summary_label);

        let core_grid = gtk4::FlowBox::builder()
            .homogeneous(true)
            .min_children_per_line(2)
            .max_children_per_line(2)
            .column_spacing(18)
            .row_spacing(6)
            .hexpand(true)
            .selection_mode(gtk4::SelectionMode::None)
            .valign(gtk4::Align::Start)
            .css_classes(["flush-flowbox"])
            .build();

        let core_empty_label = gtk4::Label::builder()
            .label("Per-core temperature sensors unavailable")
            .xalign(0.0)
            .css_classes(["dim-label", "caption"])
            .visible(false)
            .build();

        let per_core_footer_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(8)
            .vexpand(true)
            .valign(gtk4::Align::End)
            .build();
        let per_core_footer_sep = gtk4::Separator::new(gtk4::Orientation::Horizontal);
        let hwp_bounds_label = gtk4::Label::builder()
            .label("Frequency bounds unavailable")
            .xalign(0.0)
            .css_classes(["caption", "dim-label"])
            .build();
        per_core_footer_box.append(&per_core_footer_sep);
        per_core_footer_box.append(&hwp_bounds_label);

        per_core_inner.append(&per_core_header);
        per_core_inner.append(&core_grid);
        per_core_inner.append(&core_empty_label);
        per_core_inner.append(&per_core_footer_box);
        per_core_card.append(&per_core_inner);

        core_row_box.append(&clock_chart_card);
        core_row_box.append(&per_core_card);
        container.append(&core_row_box);

        // 5. Compact 6-tile Limit Reasons Section
        let limits_card = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .css_classes(["card"])
            .build();
        let limits_inner = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(10)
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
            .label("Limit Reasons")
            .xalign(0.0)
            .hexpand(true)
            .css_classes(["heading"])
            .build();

        let clear_limits_btn = gtk4::Button::builder()
            .label("Clear Latched")
            .valign(gtk4::Align::Center)
            .tooltip_text("Clear latched throttling flags in MSR 0x64F, 0x1B1, and 0x19C")
            .build();
        clear_limits_btn.connect_clicked(move |_| {
            on_clear_limits();
        });
        limits_header.append(&limits_title);
        limits_header.append(&clear_limits_btn);

        let limits_strip = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .homogeneous(true)
            .spacing(8)
            .hexpand(true)
            .build();

        let mut limit_badges = Vec::with_capacity(LIMIT_ROWS.len());
        for spec in LIMIT_ROWS {
            let tile_box = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Vertical)
                .spacing(6)
                .hexpand(true)
                .css_classes(["limit-tile"])
                .tooltip_text(spec.subtitle)
                .build();
            let title_lbl = gtk4::Label::builder()
                .label(spec.title)
                .xalign(0.0)
                .css_classes(["micro-label"])
                .build();
            let status_label = gtk4::Label::builder()
                .label("CLEAR")
                .halign(gtk4::Align::Start)
                .css_classes(["badge-clear"])
                .build();
            tile_box.append(&title_lbl);
            tile_box.append(&status_label);
            limits_strip.append(&tile_box);
            limit_badges.push(LimitBadgeWidgets {
                tile_box,
                status_label,
            });
        }

        limits_inner.append(&limits_header);
        limits_inner.append(&limits_strip);
        limits_card.append(&limits_inner);
        container.append(&limits_card);

        let clamp = adw::Clamp::builder()
            .maximum_size(1040)
            .tightening_threshold(680)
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
            cpu_model_label,
            cpu_specs_label,
            profile_chip,
            fivr_chip,
            power_value,
            power_subtitle,
            power_bar,
            temp_value,
            temp_subtitle,
            temp_bar,
            clock_value,
            clock_subtitle,
            clock_bar,
            fivr_value,
            fivr_subtitle,
            power_chart_badge,
            temp_chart_badge,
            clock_chart_badge,
            chart_buffer,
            pl1_ref_w,
            tjmax_ref_c,
            power_chart_area,
            temp_chart_area,
            clock_chart_area,
            core_summary_label,
            core_grid,
            core_cells: Rc::new(RefCell::new(Vec::new())),
            core_empty_label,
            hwp_bounds_label,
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

    /// Updates KPI tiles, CPU header, per-core thermals, and limit badges from `snap`.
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

        // Top CPU identity header
        let model = if snap.cpu_model.trim().is_empty() {
            "Intel CPU"
        } else {
            snap.cpu_model.trim()
        };
        self.cpu_model_label.set_text(model);
        self.cpu_specs_label.set_text(&format_cpu_specs_line(snap));

        let epp_short = snap
            .hwp
            .as_ref()
            .and_then(|h| h.domains.first())
            .and_then(|d| d.epp.as_deref())
            .unwrap_or("--");
        self.profile_chip
            .set_text(&format!("{} · {epp_short}", snap.active_profile));

        let (fivr_chip_text, fivr_chip_cls) = if !snap.fivr_locked_planes.is_empty() {
            ("FIVR BIOS Locked", "badge-latched")
        } else if snap
            .fivr
            .as_ref()
            .is_some_and(|planes| planes.iter().any(|p| p.offset_mv.abs() >= 0.5))
        {
            ("Undervolt Active", "badge-healthy")
        } else if snap.fivr.is_some() {
            ("FIVR Unlocked", "chip-pill")
        } else {
            ("FIVR Unavailable", "chip-pill")
        };
        for cls in ["chip-pill", "badge-healthy", "badge-latched"] {
            self.fivr_chip.remove_css_class(cls);
        }
        self.fivr_chip.add_css_class(fivr_chip_cls);
        self.fivr_chip.set_text(fivr_chip_text);

        // Power tile & badge
        let power_text = format_power_metric(snap.telemetry.package_power_w);
        self.power_value.set_text(&power_text);
        self.power_chart_badge.set_text(&power_text);

        let pl1_w = snap.tpl.as_ref().map(|t| t.pl1.watts);
        let mmio_pl1_w = snap.tpl.as_ref().and_then(|t| t.mmio_pl1_w);
        self.pl1_ref_w.set(pl1_w);

        let power_sub = match (pl1_w, mmio_pl1_w) {
            (Some(p), Some(m)) if (p - m).abs() >= 1.0 => {
                format!("PL1 {p:.0}W · MMIO {m:.0}W!")
            }
            (Some(p), _) => format!("PL1 limit {p:.0} W"),
            _ => "RAPL Package".to_string(),
        };
        self.power_subtitle.set_text(&power_sub);
        self.power_subtitle.set_tooltip_text(Some(&power_sub));

        let power_frac = match (snap.telemetry.package_power_w, pl1_w) {
            (Some(w), Some(limit)) if w.is_finite() && limit > 0.0 => (w / limit).clamp(0.0, 1.0),
            (Some(w), None) if w.is_finite() => (w / 100.0).clamp(0.0, 1.0),
            _ => 0.0,
        };
        self.power_bar.set_fraction(power_frac);

        // Temperature tile & badge
        let temp_text = format_temp_metric(snap.telemetry.package_temp_c);
        self.temp_value.set_text(&temp_text);
        self.temp_chart_badge.set_text(&temp_text);

        let tjmax_eff = snap
            .thermal
            .as_ref()
            .map(|t| f64::from(t.tjmax_c.saturating_sub(t.prochot_offset_c)))
            .unwrap_or(100.0)
            .max(40.0);
        self.tjmax_ref_c.set(Some(tjmax_eff));

        let max_core_temp = snap
            .telemetry
            .core_temps_c
            .iter()
            .copied()
            .filter(|t| t.is_finite())
            .reduce(f64::max);
        let temp_sub = match max_core_temp {
            Some(c) => format!("Max {c:.1} °C · Limit {tjmax_eff:.0}°C"),
            None => format!("Thermal limit {tjmax_eff:.0} °C"),
        };
        self.temp_subtitle.set_text(&temp_sub);
        self.temp_subtitle.set_tooltip_text(Some(&temp_sub));

        let temp_frac = snap
            .telemetry
            .package_temp_c
            .filter(|t| t.is_finite())
            .map(|t| (t / tjmax_eff).clamp(0.0, 1.0))
            .unwrap_or(0.0);
        self.temp_bar.set_fraction(temp_frac);
        if let Some(t) = snap.telemetry.package_temp_c.filter(|t| t.is_finite()) {
            apply_temp_bar_class(&self.temp_bar, t, tjmax_eff);
        } else {
            apply_temp_bar_class(&self.temp_bar, 0.0, tjmax_eff);
        }

        // Clocks tile & badge
        let (avg_clock_text, clock_sub_text, _avg_ghz, peak_ghz) =
            format_clock_ghz_summary(&snap.telemetry.core_freqs_mhz);
        self.clock_value.set_text(&avg_clock_text);
        self.clock_subtitle.set_text(&clock_sub_text);
        self.clock_subtitle.set_tooltip_text(Some(&clock_sub_text));
        self.clock_chart_badge.set_text(&avg_clock_text);

        let hw_max_ghz = snap
            .hwp
            .as_ref()
            .and_then(|h| h.domains.iter().map(|d| d.hw_max_mhz).max())
            .filter(|&m| m > 0)
            .map(|m| f64::from(m) / 1000.0)
            .unwrap_or(5.0);
        let clock_frac = if peak_ghz.is_finite() {
            (peak_ghz / hw_max_ghz).clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.clock_bar.set_fraction(clock_frac);

        // Undervolt tile
        let (fivr_val, fivr_sub, fivr_css) = format_fivr_summary(snap);
        self.fivr_value.set_text(&fivr_val);
        self.fivr_subtitle.set_text(&fivr_sub);
        self.fivr_subtitle.set_tooltip_text(Some(&fivr_sub));
        for cls in [
            "metric-healthy",
            "metric-warning",
            "metric-accent",
            "dim-label",
        ] {
            self.fivr_value.remove_css_class(cls);
        }
        self.fivr_value.add_css_class(fivr_css);

        // Per-Core thermals grid
        self.sync_core_grid(&snap.telemetry.core_temps_c, tjmax_eff);
        let core_count = snap.telemetry.core_temps_c.len();
        let thread_count = snap.telemetry.core_freqs_mhz.len();
        self.core_summary_label
            .set_text(&format!("{core_count} Cores · {thread_count} Threads"));
        self.hwp_bounds_label
            .set_text(&format_hwp_bounds_footer(snap));

        // Compact Limit Reasons strip
        self.clear_limits_btn
            .set_sensitive(!snap.safe_mode && snap.telemetry.limit_reasons.is_some());

        match &snap.telemetry.limit_reasons {
            Some(reasons) => {
                let flags = extract_limit_flags(reasons);
                for (badge, flag) in self.limit_badges.iter().zip(flags.iter()) {
                    let state = classify_limit_flag(flag);
                    set_limit_badge_style(
                        &badge.tile_box,
                        &badge.status_label,
                        state.tile_css_class(),
                        state.css_class(),
                        state.status_text(),
                    );
                }
            }
            None => {
                for badge in &self.limit_badges {
                    set_limit_badge_style(
                        &badge.tile_box,
                        &badge.status_label,
                        None,
                        "badge-clear",
                        "N/A",
                    );
                }
            }
        }
    }

    fn sync_core_grid(&self, temps_c: &[f64], limit_c: f64) {
        if temps_c.is_empty() {
            while let Some(child) = self.core_grid.first_child() {
                self.core_grid.remove(&child);
            }
            self.core_cells.borrow_mut().clear();
            self.core_grid.set_visible(false);
            self.core_empty_label.set_visible(true);
            return;
        }

        self.core_empty_label.set_visible(false);
        self.core_grid.set_visible(true);

        let mut cells = self.core_cells.borrow_mut();
        if cells.len() != temps_c.len() {
            while let Some(child) = self.core_grid.first_child() {
                self.core_grid.remove(&child);
            }
            cells.clear();
            for idx in 0..temps_c.len() {
                let (cell_box, temp_label, bar) = build_core_cell(idx);
                self.core_grid.insert(&cell_box, -1);
                cells.push(CoreCellWidgets { temp_label, bar });
            }
        }

        for (cell, &temp) in cells.iter().zip(temps_c.iter()) {
            if temp.is_finite() {
                cell.temp_label.set_text(&format!("{temp:.0}°C"));
                cell.bar.set_fraction((temp / limit_c).clamp(0.0, 1.0));
                apply_temp_bar_class(&cell.bar, temp, limit_c);
            } else {
                cell.temp_label.set_text("--°C");
                cell.bar.set_fraction(0.0);
                apply_temp_bar_class(&cell.bar, 0.0, limit_c);
            }
        }
    }

    /// Appends the latest power/temperature/frequency sample to [`ChartBuffer`], updates widgets, and redraws charts.
    pub fn push_sample_and_update(&self, snap: &GuiSnapshot) {
        let (_, _, avg_ghz, peak_ghz) = format_clock_ghz_summary(&snap.telemetry.core_freqs_mhz);
        if snap.telemetry.package_power_w.is_some()
            || snap.telemetry.package_temp_c.is_some()
            || avg_ghz.is_finite()
        {
            let power = snap.telemetry.package_power_w.unwrap_or(f64::NAN);
            let temp = snap.telemetry.package_temp_c.unwrap_or(f64::NAN);
            self.chart_buffer
                .borrow_mut()
                .push_full(power, temp, avg_ghz, peak_ghz);
            self.power_chart_area.queue_draw();
            self.temp_chart_area.queue_draw();
            self.clock_chart_area.queue_draw();
        }
        self.update(snap);
    }
}

fn apply_temp_bar_class(bar: &gtk4::ProgressBar, temp_c: f64, tjmax_eff: f64) {
    for cls in ["bar-temp", "bar-temp-warm", "bar-temp-hot"] {
        bar.remove_css_class(cls);
    }
    let next_cls = if temp_c >= (tjmax_eff - 15.0) {
        "bar-temp-hot"
    } else if temp_c >= (tjmax_eff - 25.0) {
        "bar-temp-warm"
    } else {
        "bar-temp"
    };
    bar.add_css_class(next_cls);
}

fn build_vertical_divider() -> gtk4::Separator {
    gtk4::Separator::builder()
        .orientation(gtk4::Orientation::Vertical)
        .margin_top(12)
        .margin_bottom(12)
        .build()
}

fn build_stat_cell(
    title: &str,
    initial_value: &str,
    initial_subtitle: &str,
    accent_class: &str,
) -> (gtk4::Box, gtk4::Label, gtk4::Label) {
    let tile = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(4)
        .hexpand(true)
        .css_classes(["stat-cell"])
        .build();

    let title_label = gtk4::Label::builder()
        .label(title)
        .xalign(0.0)
        .css_classes(["micro-label"])
        .build();

    let value_label = gtk4::Label::builder()
        .label(initial_value)
        .xalign(0.0)
        .css_classes(["telemetry-value", "title-2", accent_class])
        .build();

    let subtitle_label = gtk4::Label::builder()
        .label(initial_subtitle)
        .xalign(0.0)
        .hexpand(true)
        .max_width_chars(1)
        .ellipsize(gtk4::pango::EllipsizeMode::End)
        .css_classes(["dim-label", "caption"])
        .build();

    tile.append(&title_label);
    tile.append(&value_label);
    tile.append(&subtitle_label);
    (tile, value_label, subtitle_label)
}

fn build_stat_cell_with_bar(
    title: &str,
    initial_value: &str,
    initial_subtitle: &str,
    accent_class: &str,
    bar_class: &str,
) -> (gtk4::Box, gtk4::Label, gtk4::Label, gtk4::ProgressBar) {
    let (tile, value_label, subtitle_label) =
        build_stat_cell(title, initial_value, initial_subtitle, accent_class);
    let bar = gtk4::ProgressBar::builder()
        .fraction(0.0)
        .margin_top(4)
        .css_classes(["telemetry-bar", bar_class])
        .build();
    tile.append(&bar);
    (tile, value_label, subtitle_label, bar)
}

fn build_chart_card(
    title: &str,
    initial_badge: &str,
    height: i32,
) -> (gtk4::Box, gtk4::Label, gtk4::DrawingArea) {
    let card = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .hexpand(true)
        .css_classes(["card"])
        .build();

    let inner = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(8)
        .margin_top(14)
        .margin_bottom(12)
        .margin_start(16)
        .margin_end(16)
        .build();

    let header = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(10)
        .build();
    let title_lbl = gtk4::Label::builder()
        .label(title)
        .xalign(0.0)
        .hexpand(true)
        .css_classes(["heading"])
        .build();

    let live_badge = gtk4::Label::builder()
        .label(initial_badge)
        .valign(gtk4::Align::Center)
        .css_classes(["telemetry-value", "dim-label"])
        .build();
    header.append(&title_lbl);
    header.append(&live_badge);

    let area = gtk4::DrawingArea::builder()
        .content_height(height)
        .hexpand(true)
        .build();

    inner.append(&header);
    inner.append(&area);
    card.append(&inner);
    (card, live_badge, area)
}

fn build_core_cell(core_idx: usize) -> (gtk4::Box, gtk4::Label, gtk4::ProgressBar) {
    let row = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .css_classes(["core-row"])
        .build();
    let id_label = gtk4::Label::builder()
        .label(format!("C{core_idx}"))
        .width_chars(3)
        .xalign(0.0)
        .css_classes(["caption", "dim-label"])
        .build();
    let bar = gtk4::ProgressBar::builder()
        .fraction(0.0)
        .hexpand(true)
        .valign(gtk4::Align::Center)
        .css_classes(["telemetry-bar", "bar-temp"])
        .build();
    let temp_label = gtk4::Label::builder()
        .label("--°C")
        .width_chars(5)
        .xalign(1.0)
        .css_classes(["telemetry-value", "caption"])
        .build();

    row.append(&id_label);
    row.append(&bar);
    row.append(&temp_label);
    (row, temp_label, bar)
}

fn set_limit_badge_style(
    tile: &gtk4::Box,
    label: &gtk4::Label,
    tile_class: Option<&str>,
    badge_class: &str,
    text: &str,
) {
    for cls in ["limit-tile-active", "limit-tile-latched"] {
        tile.remove_css_class(cls);
    }
    if let Some(cls) = tile_class {
        tile.add_css_class(cls);
    }

    for cls in [
        "badge-active",
        "badge-latched",
        "badge-clear",
        "status-pill",
    ] {
        label.remove_css_class(cls);
    }
    label.add_css_class(badge_class);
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
        assert_eq!(
            LimitBadgeState::Active.tile_css_class(),
            Some("limit-tile-active")
        );
        assert_eq!(
            LimitBadgeState::Latched.tile_css_class(),
            Some("limit-tile-latched")
        );
        assert_eq!(LimitBadgeState::Clear.tile_css_class(), None);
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
    fn format_clock_ghz_summary_formats_avg_and_peak() {
        let (empty_val, _, avg_nan, peak_nan) = format_clock_ghz_summary(&[]);
        assert_eq!(empty_val, "-- GHz");
        assert!(avg_nan.is_nan() && peak_nan.is_nan());

        let (val, sub, avg, peak) = format_clock_ghz_summary(&[2400, 4600]);
        assert_eq!(val, "3.50 GHz");
        assert_eq!(sub, "Peak 4.60 GHz · 2T");
        assert!((avg - 3.5).abs() < 1e-6);
        assert!((peak - 4.6).abs() < 1e-6);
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

    #[test]
    fn format_cpu_specs_line_and_fivr_summary_reflect_snapshot_state() {
        let client = MockGuiClient::new();
        let mut snap = client.fetch_snapshot().unwrap();
        let specs = format_cpu_specs_line(&snap);
        assert!(
            specs.contains("10 Cores (12P + 4E threads)"),
            "specs: {specs}"
        );
        assert!(specs.contains("TjMax 100°C"), "specs: {specs}");
        assert!(specs.contains("PL1"), "specs: {specs}");

        let (val, _, css) = format_fivr_summary(&snap);
        assert_eq!(val, "0.0 mV");
        assert_eq!(css, "metric-accent");

        snap.fivr_locked_planes.insert(VoltagePlane::Core);
        let (locked_val, locked_sub, locked_css) = format_fivr_summary(&snap);
        assert_eq!(locked_val, "Locked");
        assert!(locked_sub.contains("BIOS"));
        assert_eq!(locked_css, "metric-warning");
    }
}
