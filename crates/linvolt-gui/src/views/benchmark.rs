//! TS-Bench deterministic CPU benchmark view with live progress and peak telemetry tracking.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use gtk4::glib;
use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;
use linvolt_core::bench::{run_benchmark, BenchConfig, BenchPreset, BenchResult};
use linvolt_core::fivr::VoltagePlane;
use linvolt_core::telemetry::TelemetrySnapshot;

use crate::chart::{
    draw_clock_chart_themed, draw_single_metric_chart_themed, ChartBuffer, SingleMetricChartConfig,
};
use crate::client::GuiSnapshot;
use crate::views::dashboard::{format_clock_ghz_summary, format_power_metric, format_temp_metric};

const WORKLOAD_LABELS: [&str; 3] = [
    "Quick (2.5B · ~5s)",
    "Standard (10B · ~20s)",
    "Extended (30B · ~60s)",
];
const POLL_INTERVAL_MS: u64 = 80;

enum BenchMsg {
    Progress(f32),
    Finished(BenchResult),
}

/// Tracks active benchmark execution, peak telemetry, observed throttling, previous timing, and best timing per config.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BenchRunTracker {
    pub running: bool,
    pub peak_power_w: Option<f64>,
    pub peak_temp_c: Option<f64>,
    pub observed_limits: Vec<&'static str>,
    pub last_elapsed_secs: Option<f64>,
    pub best_elapsed_by_config: HashMap<(BenchPreset, usize), f64>,
}

impl BenchRunTracker {
    /// Creates an idle [`BenchRunTracker`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Resets per-run peak telemetry and marks a benchmark run as active.
    pub fn begin_run(&mut self) {
        self.running = true;
        self.peak_power_w = None;
        self.peak_temp_c = None;
        self.observed_limits.clear();
    }

    /// Finalizes a benchmark run, returning the formatted delta against the previous completed run.
    pub fn finish_run(&mut self, elapsed_secs: f64, cancelled: bool) -> String {
        self.running = false;
        if cancelled {
            return match self.last_elapsed_secs {
                Some(prev) if prev.is_finite() && prev > 0.0 => {
                    format!("Cancelled (previous: {prev:.2} s)")
                }
                _ => "Cancelled".to_string(),
            };
        }
        let delta = format_run_delta(elapsed_secs, self.last_elapsed_secs);
        if elapsed_secs.is_finite() && elapsed_secs >= 0.0 {
            self.last_elapsed_secs = Some(elapsed_secs);
        }
        delta
    }

    /// Returns the recorded fastest valid completion time for `(preset, threads)`, if any.
    pub fn best_elapsed_for(&self, preset: BenchPreset, threads: usize) -> Option<f64> {
        self.best_elapsed_by_config.get(&(preset, threads)).copied()
    }

    /// Finalizes a benchmark run for `(preset, threads)`, updating best time only when valid (`!cancelled`, `errors == 0`).
    ///
    /// Returns `(delta_text, is_new_best)`.
    pub fn finish_run_for(
        &mut self,
        preset: BenchPreset,
        threads: usize,
        elapsed_secs: f64,
        errors: u64,
        cancelled: bool,
    ) -> (String, bool) {
        let delta = self.finish_run(elapsed_secs, cancelled);
        if cancelled || errors != 0 || !elapsed_secs.is_finite() || elapsed_secs <= 0.0 {
            return (delta, false);
        }

        let key = (preset, threads);
        let is_new_best = match self.best_elapsed_by_config.get(&key) {
            Some(&prev_best) => elapsed_secs < prev_best,
            None => true,
        };
        if is_new_best {
            self.best_elapsed_by_config.insert(key, elapsed_secs);
        }
        (delta, is_new_best)
    }

    /// Marks an aborted run as idle without altering `last_elapsed_secs`.
    pub fn abort_run(&mut self) {
        self.running = false;
    }

    /// Captures peak power, peak temperature, and active/latched limit reasons while running.
    pub fn record_sample(&mut self, telemetry: &TelemetrySnapshot) {
        if !self.running {
            return;
        }

        if let Some(power_w) = telemetry.package_power_w.filter(|w| w.is_finite()) {
            self.peak_power_w = Some(self.peak_power_w.map_or(power_w, |p| p.max(power_w)));
        }

        let sample_temp = telemetry
            .package_temp_c
            .filter(|t| t.is_finite())
            .or_else(|| {
                telemetry
                    .core_temps_c
                    .iter()
                    .copied()
                    .filter(|t| t.is_finite())
                    .reduce(f64::max)
            });
        if let Some(temp_c) = sample_temp {
            self.peak_temp_c = Some(self.peak_temp_c.map_or(temp_c, |p| p.max(temp_c)));
        }

        if let Some(ref lr) = telemetry.limit_reasons {
            for (label, flag) in [
                ("THERMAL", lr.thermal),
                ("PROCHOT", lr.prochot),
                ("PL1", lr.pl1),
                ("PL2", lr.pl2),
                ("EDP / OTHER", lr.edp_other),
                ("VR THERMAL", lr.vr_thermal),
            ] {
                if (flag.active || flag.latched) && !self.observed_limits.contains(&label) {
                    self.observed_limits.push(label);
                }
            }
        }
    }
}

/// Formats elapsed time comparison against a previous completed benchmark run.
pub fn format_run_delta(curr_secs: f64, prev_secs: Option<f64>) -> String {
    if !curr_secs.is_finite() || curr_secs < 0.0 {
        return "--".to_string();
    }
    let Some(prev) = prev_secs.filter(|p| p.is_finite() && *p > 0.0) else {
        return "-- (first run)".to_string();
    };
    let diff = curr_secs - prev;
    let pct = (diff / prev) * 100.0;
    format!("{diff:+.2} s ({pct:+.1}% vs {prev:.2} s)")
}

fn preset_from_index(idx: u32) -> BenchPreset {
    match idx {
        0 => BenchPreset::Quick,
        1 => BenchPreset::Standard,
        _ => BenchPreset::Extended,
    }
}

fn preset_label(preset: BenchPreset) -> &'static str {
    match preset {
        BenchPreset::Quick => WORKLOAD_LABELS[0],
        BenchPreset::Standard => WORKLOAD_LABELS[1],
        BenchPreset::Extended => WORKLOAD_LABELS[2],
        BenchPreset::Custom(_) => "Custom",
    }
}

/// Formats the header subtitle for the detached TS-Bench Live Monitor window.
pub fn format_monitor_subtitle(
    threads: usize,
    preset: BenchPreset,
    snap: Option<&GuiSnapshot>,
) -> String {
    let base = format!("{threads}T · {}", preset_label(preset));
    let Some(s) = snap else {
        return base;
    };

    let core_mv = s
        .fivr
        .as_ref()
        .and_then(|planes| planes.iter().find(|p| p.plane == VoltagePlane::Core))
        .map(|p| p.offset_mv)
        .filter(|mv| mv.is_finite());

    let volt_text = match core_mv {
        Some(mv) if mv.abs() >= 0.05 => format!("{mv:+.1} mV"),
        Some(_) => "0 mV".to_string(),
        None => return format!("{base} · {}", s.active_profile),
    };

    format!("{base} · {} ({volt_text})", s.active_profile)
}

#[derive(Clone)]
struct BenchmarkMonitorWindow {
    window: adw::Window,
    title_widget: adw::WindowTitle,
    action_btn: gtk4::Button,
    status_label: gtk4::Label,
    errors_badge: gtk4::Label,
    progress_bar: gtk4::ProgressBar,
    elapsed_label: gtk4::Label,
    best_elapsed_label: gtk4::Label,
    peak_power_label: gtk4::Label,
    peak_temp_label: gtk4::Label,
    power_chart_badge: gtk4::Label,
    temp_chart_badge: gtk4::Label,
    clock_chart_badge: gtk4::Label,
    throttling_label: gtk4::Label,
    delta_label: gtk4::Label,
    checksum_label: gtk4::Label,
    power_chart_area: gtk4::DrawingArea,
    temp_chart_area: gtk4::DrawingArea,
    clock_chart_area: gtk4::DrawingArea,
    chart_buffer: Rc<RefCell<ChartBuffer>>,
    pl1_ref_w: Rc<Cell<Option<f64>>>,
    tjmax_ref_c: Rc<Cell<Option<f64>>>,
}

impl BenchmarkMonitorWindow {
    fn new(parent_window: Option<&gtk4::Window>) -> Self {
        let chart_buffer = Rc::new(RefCell::new(ChartBuffer::new()));
        let pl1_ref_w = Rc::new(Cell::new(None));
        let tjmax_ref_c = Rc::new(Cell::new(None));

        let title_widget = adw::WindowTitle::builder()
            .title("TS-Bench Live Monitor")
            .subtitle("Waiting for benchmark run")
            .build();

        let action_btn = gtk4::Button::builder()
            .label("Stop")
            .valign(gtk4::Align::Center)
            .css_classes(["destructive-action"])
            .build();

        let header = adw::HeaderBar::builder()
            .title_widget(&title_widget)
            .build();
        header.pack_end(&action_btn);

        let container = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(14)
            .margin_top(18)
            .margin_bottom(18)
            .margin_start(20)
            .margin_end(20)
            .build();

        // 1. Progress & Key Stats card
        let top_card = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .css_classes(["card"])
            .build();
        let top_inner = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(12)
            .margin_top(16)
            .margin_bottom(16)
            .margin_start(16)
            .margin_end(16)
            .build();

        let top_header = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(12)
            .build();
        let status_label = gtk4::Label::builder()
            .label("Running TS-Bench...")
            .xalign(0.0)
            .hexpand(true)
            .css_classes(["heading"])
            .build();
        let (init_err_text, init_err_cls) = format_errors_badge(0);
        let errors_badge = gtk4::Label::builder()
            .label(&init_err_text)
            .valign(gtk4::Align::Center)
            .css_classes([init_err_cls])
            .build();
        top_header.append(&status_label);
        top_header.append(&errors_badge);

        let progress_bar = gtk4::ProgressBar::builder()
            .fraction(0.0)
            .show_text(true)
            .text("0%")
            .build();

        let stats_strip = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .homogeneous(false)
            .hexpand(true)
            .build();
        let (elapsed_box, elapsed_label) = build_stat_cell("Elapsed", "0.00 s", &["title-2"]);
        let (best_box, best_elapsed_label) =
            build_stat_cell("Best Time", "-- s", &["title-2", "metric-healthy"]);
        let (peak_p_box, peak_power_label) =
            build_stat_cell("Peak Power", "-- W", &["title-2", "metric-power"]);
        let (peak_t_box, peak_temp_label) =
            build_stat_cell("Peak Temp", "-- °C", &["title-2", "metric-temp"]);

        let stats_sg = gtk4::SizeGroup::new(gtk4::SizeGroupMode::Horizontal);
        stats_sg.add_widget(&elapsed_box);
        stats_sg.add_widget(&best_box);
        stats_sg.add_widget(&peak_p_box);
        stats_sg.add_widget(&peak_t_box);

        stats_strip.append(&elapsed_box);
        stats_strip.append(&build_vertical_divider());
        stats_strip.append(&best_box);
        stats_strip.append(&build_vertical_divider());
        stats_strip.append(&peak_p_box);
        stats_strip.append(&build_vertical_divider());
        stats_strip.append(&peak_t_box);

        top_inner.append(&top_header);
        top_inner.append(&progress_bar);
        top_inner.append(&stats_strip);
        top_card.append(&top_inner);
        container.append(&top_card);

        // 2. Primary Live Charts Row (Package Power & Package Temperature)
        let primary_row = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .homogeneous(true)
            .spacing(14)
            .hexpand(true)
            .build();

        let (power_card, power_chart_badge, power_chart_area) =
            build_monitor_chart_card("Package Power", "-- W", 175);
        {
            let buf_ref = Rc::clone(&chart_buffer);
            let pl1_ref = Rc::clone(&pl1_ref_w);
            power_chart_area.set_draw_func(move |_, cr, width, height| {
                let is_dark = adw::StyleManager::default().is_dark();
                let rgb = if is_dark {
                    (98.0 / 255.0, 160.0 / 255.0, 234.0 / 255.0)
                } else {
                    (28.0 / 255.0, 113.0 / 255.0, 216.0 / 255.0)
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

        let (temp_card, temp_chart_badge, temp_chart_area) =
            build_monitor_chart_card("Package Temperature", "-- °C", 175);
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

        primary_row.append(&power_card);
        primary_row.append(&temp_card);
        container.append(&primary_row);

        // 3. Core Frequency Chart
        let (clock_card, clock_chart_badge, clock_chart_area) =
            build_monitor_chart_card("Core Frequency", "-- GHz", 155);
        {
            let buf_ref = Rc::clone(&chart_buffer);
            clock_chart_area.set_draw_func(move |_, cr, width, height| {
                let is_dark = adw::StyleManager::default().is_dark();
                let buf = buf_ref.borrow();
                draw_clock_chart_themed(cr, width, height, &buf, is_dark);
            });
        }
        container.append(&clock_card);

        // 4. Compact Run Summary strip card
        let summary_card = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .css_classes(["card"])
            .build();
        let summary_strip = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .homogeneous(false)
            .hexpand(true)
            .margin_top(14)
            .margin_bottom(14)
            .margin_start(16)
            .margin_end(16)
            .build();
        let (limits_box, throttling_label) =
            build_stat_cell("Throttling Observed", "None", &["metric-healthy"]);
        let (delta_box, delta_label) = build_stat_cell("Previous Run Delta", "--", &[]);
        let (checksum_box, checksum_label) = build_stat_cell("Checksum", "--", &["dim-label"]);

        let summary_sg = gtk4::SizeGroup::new(gtk4::SizeGroupMode::Horizontal);
        summary_sg.add_widget(&limits_box);
        summary_sg.add_widget(&delta_box);
        summary_sg.add_widget(&checksum_box);

        summary_strip.append(&limits_box);
        summary_strip.append(&build_vertical_divider());
        summary_strip.append(&delta_box);
        summary_strip.append(&build_vertical_divider());
        summary_strip.append(&checksum_box);
        summary_card.append(&summary_strip);
        container.append(&summary_card);

        let scrolled = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vexpand(true)
            .hexpand(true)
            .child(&container)
            .build();

        let toolbar = adw::ToolbarView::builder().content(&scrolled).build();
        toolbar.add_top_bar(&header);

        let window = adw::Window::builder()
            .title("TS-Bench Live Monitor")
            .default_width(820)
            .default_height(620)
            .modal(false)
            .content(&toolbar)
            .build();
        if let Some(parent) = parent_window {
            window.set_transient_for(Some(parent));
        }

        Self {
            window,
            title_widget,
            action_btn,
            status_label,
            errors_badge,
            progress_bar,
            elapsed_label,
            best_elapsed_label,
            peak_power_label,
            peak_temp_label,
            power_chart_badge,
            temp_chart_badge,
            clock_chart_badge,
            throttling_label,
            delta_label,
            checksum_label,
            power_chart_area,
            temp_chart_area,
            clock_chart_area,
            chart_buffer,
            pl1_ref_w,
            tjmax_ref_c,
        }
    }

    fn reset_for_run(&self, subtitle: &str, best_text: &str, initial_snap: Option<&GuiSnapshot>) {
        self.title_widget.set_subtitle(subtitle);
        self.status_label.set_text("Running TS-Bench...");
        self.progress_bar.set_fraction(0.0);
        self.progress_bar.set_text(Some("0%"));
        self.elapsed_label.set_text("0.00 s");
        self.best_elapsed_label.set_text(best_text);
        self.delta_label.set_text("--");
        self.delta_label.set_tooltip_text(None);
        self.checksum_label.set_text("--");
        self.checksum_label.set_tooltip_text(None);
        set_errors_badge(&self.errors_badge, 0);
        self.set_action_running();
        self.chart_buffer.borrow_mut().clear();

        if let Some(snap) = initial_snap {
            self.push_snapshot(snap);
        } else {
            self.power_chart_badge.set_text("-- W");
            self.temp_chart_badge.set_text("-- °C");
            self.clock_chart_badge.set_text("-- GHz");
            self.pl1_ref_w.set(None);
            self.tjmax_ref_c.set(None);
            self.queue_redraw_charts();
        }
    }

    fn set_action_running(&self) {
        self.action_btn.set_label("Stop");
        self.action_btn.remove_css_class("suggested-action");
        self.action_btn.add_css_class("destructive-action");
        self.action_btn.set_sensitive(true);
    }

    fn set_action_idle(&self) {
        self.action_btn.set_label("Run Again");
        self.action_btn.remove_css_class("destructive-action");
        self.action_btn.add_css_class("suggested-action");
        self.action_btn.set_sensitive(true);
    }

    fn push_snapshot(&self, snap: &GuiSnapshot) {
        let pl1_w = snap.tpl.as_ref().map(|t| t.pl1.watts);
        let tjmax_eff = snap
            .thermal
            .as_ref()
            .map(|t| f64::from(t.tjmax_c.saturating_sub(t.prochot_offset_c)))
            .unwrap_or(100.0)
            .max(40.0);
        self.pl1_ref_w.set(pl1_w);
        self.tjmax_ref_c.set(Some(tjmax_eff));

        let (avg_clock_text, _sub, avg_ghz, peak_ghz) =
            format_clock_ghz_summary(&snap.telemetry.core_freqs_mhz);
        self.power_chart_badge
            .set_text(&format_power_metric(snap.telemetry.package_power_w));
        self.temp_chart_badge
            .set_text(&format_temp_metric(snap.telemetry.package_temp_c));
        self.clock_chart_badge.set_text(&avg_clock_text);

        if snap.telemetry.package_power_w.is_some()
            || snap.telemetry.package_temp_c.is_some()
            || avg_ghz.is_finite()
        {
            let power = snap.telemetry.package_power_w.unwrap_or(f64::NAN);
            let temp = snap.telemetry.package_temp_c.unwrap_or(f64::NAN);
            self.chart_buffer
                .borrow_mut()
                .push_full(power, temp, avg_ghz, peak_ghz);
            self.queue_redraw_charts();
        }
    }

    fn queue_redraw_charts(&self) {
        self.power_chart_area.queue_draw();
        self.temp_chart_area.queue_draw();
        self.clock_chart_area.queue_draw();
    }

    fn update_peaks(&self, power_text: &str, temp_text: &str, limits_text: &str, css_class: &str) {
        self.peak_power_label.set_text(power_text);
        self.peak_temp_label.set_text(temp_text);
        for cls in ["metric-healthy", "metric-warning", "metric-danger"] {
            self.throttling_label.remove_css_class(cls);
        }
        self.throttling_label.set_text(limits_text);
        self.throttling_label.set_tooltip_text(Some(limits_text));
        self.throttling_label.add_css_class(css_class);
    }
}

fn build_monitor_chart_card(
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
        .spacing(8)
        .build();
    let title_lbl = gtk4::Label::builder()
        .label(title)
        .xalign(0.0)
        .hexpand(true)
        .css_classes(["heading"])
        .build();
    let badge_lbl = gtk4::Label::builder()
        .label(initial_badge)
        .css_classes(["telemetry-value", "dim-label"])
        .build();
    header.append(&title_lbl);
    header.append(&badge_lbl);

    let area = gtk4::DrawingArea::builder()
        .content_height(height)
        .hexpand(true)
        .vexpand(false)
        .build();

    inner.append(&header);
    inner.append(&area);
    card.append(&inner);
    (card, badge_lbl, area)
}

/// Interactive TS-Bench benchmark view with live worker progress and peak telemetry summary.
#[derive(Clone)]
pub struct BenchmarkView {
    root: gtk4::ScrolledWindow,
    tracker: Rc<RefCell<BenchRunTracker>>,
    cancel_flag: Rc<RefCell<Option<Arc<AtomicBool>>>>,
    active_run_config: Rc<RefCell<Option<(BenchPreset, usize)>>>,
    last_snapshot: Rc<RefCell<Option<GuiSnapshot>>>,
    monitor_window: Rc<RefCell<Option<BenchmarkMonitorWindow>>>,
    threads_row: adw::SpinRow,
    workload_row: adw::ComboRow,
    execution_row: adw::ActionRow,
    start_stop_btn: gtk4::Button,
    monitor_btn: gtk4::Button,
    progress_bar: gtk4::ProgressBar,
    elapsed_label: gtk4::Label,
    best_elapsed_label: gtk4::Label,
    errors_badge: gtk4::Label,
    delta_label: gtk4::Label,
    checksum_label: gtk4::Label,
    peak_power_label: gtk4::Label,
    peak_temp_label: gtk4::Label,
    throttling_label: gtk4::Label,
}

impl Default for BenchmarkView {
    fn default() -> Self {
        Self::new()
    }
}

impl BenchmarkView {
    /// Builds the TS-Bench benchmark view.
    pub fn new() -> Self {
        let tracker = Rc::new(RefCell::new(BenchRunTracker::new()));
        let cancel_flag = Rc::new(RefCell::new(None));
        let active_run_config = Rc::new(RefCell::new(None));
        let last_snapshot = Rc::new(RefCell::new(None));
        let monitor_window = Rc::new(RefCell::new(None));

        let max_threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .max(1);

        let container = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(18)
            .margin_top(24)
            .margin_bottom(24)
            .margin_start(24)
            .margin_end(24)
            .build();

        // 1. Configuration PreferencesGroup
        let config_group = adw::PreferencesGroup::builder()
            .title("TS-Bench Configuration")
            .description(
                "Deterministic dual-pass CPU stability test for verifying undervolt integrity.",
            )
            .build();

        let threads_adj =
            gtk4::Adjustment::new(max_threads as f64, 1.0, max_threads as f64, 1.0, 2.0, 0.0);
        let threads_row = adw::SpinRow::new(Some(&threads_adj), 1.0, 0);
        threads_row.set_title("Worker Threads");
        threads_row.set_subtitle(&format!(
            "Number of concurrent benchmark threads (1 – {max_threads})"
        ));
        threads_row.set_title_lines(1);
        threads_row.set_subtitle_lines(1);
        threads_row.set_numeric(true);

        let workload_model = gtk4::StringList::new(&WORKLOAD_LABELS);
        let workload_row = adw::ComboRow::builder()
            .title("Workload")
            .subtitle("Fixed total compute steps split across worker threads")
            .title_lines(1)
            .subtitle_lines(1)
            .model(&workload_model)
            .selected(0)
            .build();

        let monitor_btn = gtk4::Button::builder()
            .label("Monitor")
            .valign(gtk4::Align::Center)
            .tooltip_text("Open live telemetry monitor window")
            .build();
        let start_stop_btn = gtk4::Button::builder()
            .label("Start Benchmark")
            .valign(gtk4::Align::Center)
            .css_classes(["suggested-action"])
            .build();

        let action_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .valign(gtk4::Align::Center)
            .build();
        action_box.append(&monitor_btn);
        action_box.append(&start_stop_btn);

        let execution_row = adw::ActionRow::builder()
            .title("Benchmark Execution")
            .subtitle("Ready to run dual-pass integrity verification")
            .title_lines(1)
            .subtitle_lines(1)
            .build();
        execution_row.add_suffix(&action_box);

        config_group.add(&threads_row);
        config_group.add(&workload_row);
        config_group.add(&execution_row);
        container.append(&config_group);

        // 2. Progress & Results card
        let progress_card = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .css_classes(["card"])
            .build();
        let progress_inner = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(14)
            .margin_top(18)
            .margin_bottom(18)
            .margin_start(18)
            .margin_end(18)
            .build();

        let progress_header = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(12)
            .build();
        let progress_title = gtk4::Label::builder()
            .label("Progress & Integrity")
            .xalign(0.0)
            .hexpand(true)
            .css_classes(["heading"])
            .build();
        let (initial_err_text, initial_err_class) = format_errors_badge(0);
        let errors_badge = gtk4::Label::builder()
            .label(&initial_err_text)
            .valign(gtk4::Align::Center)
            .css_classes([initial_err_class])
            .build();
        progress_header.append(&progress_title);
        progress_header.append(&errors_badge);

        let progress_bar = gtk4::ProgressBar::builder()
            .fraction(0.0)
            .show_text(true)
            .text("0%")
            .build();

        let results_strip = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .homogeneous(false)
            .hexpand(true)
            .build();

        let (elapsed_box, elapsed_label) = build_stat_cell("Elapsed Time", "-- s", &["title-2"]);
        let (best_box, best_elapsed_label) =
            build_stat_cell("Best Time", "-- s", &["title-2", "metric-healthy"]);
        let (delta_box, delta_label) = build_stat_cell("Previous Run Delta", "-- (first run)", &[]);
        let (checksum_box, checksum_label) = build_stat_cell("Checksum", "--", &["dim-label"]);

        let results_size_group = gtk4::SizeGroup::new(gtk4::SizeGroupMode::Horizontal);
        results_size_group.add_widget(&elapsed_box);
        results_size_group.add_widget(&best_box);
        results_size_group.add_widget(&delta_box);
        results_size_group.add_widget(&checksum_box);

        results_strip.append(&elapsed_box);
        results_strip.append(&build_vertical_divider());
        results_strip.append(&best_box);
        results_strip.append(&build_vertical_divider());
        results_strip.append(&delta_box);
        results_strip.append(&build_vertical_divider());
        results_strip.append(&checksum_box);

        progress_inner.append(&progress_header);
        progress_inner.append(&progress_bar);
        progress_inner.append(&results_strip);
        progress_card.append(&progress_inner);
        container.append(&progress_card);

        // 3. Peak Telemetry card
        let peak_card = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .css_classes(["card"])
            .build();
        let peak_inner = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(12)
            .margin_top(18)
            .margin_bottom(18)
            .margin_start(18)
            .margin_end(18)
            .build();

        let peak_title = gtk4::Label::builder()
            .label("Peak Telemetry During Run")
            .xalign(0.0)
            .css_classes(["heading"])
            .build();

        let peak_strip = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .homogeneous(false)
            .hexpand(true)
            .build();

        let (power_box, peak_power_label) =
            build_stat_cell("Peak Power", "-- W", &["title-2", "metric-power"]);
        let (temp_box, peak_temp_label) =
            build_stat_cell("Peak Temp", "-- °C", &["title-2", "metric-temp"]);
        let (limits_box, throttling_label) =
            build_stat_cell("Throttling Observed", "None", &["metric-healthy"]);

        let peak_size_group = gtk4::SizeGroup::new(gtk4::SizeGroupMode::Horizontal);
        peak_size_group.add_widget(&power_box);
        peak_size_group.add_widget(&temp_box);
        peak_size_group.add_widget(&limits_box);

        peak_strip.append(&power_box);
        peak_strip.append(&build_vertical_divider());
        peak_strip.append(&temp_box);
        peak_strip.append(&build_vertical_divider());
        peak_strip.append(&limits_box);

        peak_inner.append(&peak_title);
        peak_inner.append(&peak_strip);
        peak_card.append(&peak_inner);
        container.append(&peak_card);

        let clamp = adw::Clamp::builder()
            .maximum_size(1040)
            .tightening_threshold(680)
            .child(&container)
            .build();

        let root = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vexpand(true)
            .hexpand(true)
            .child(&clamp)
            .build();

        let view = Self {
            root,
            tracker,
            cancel_flag,
            active_run_config,
            last_snapshot,
            monitor_window,
            threads_row,
            workload_row,
            execution_row,
            start_stop_btn,
            monitor_btn,
            progress_bar,
            elapsed_label,
            best_elapsed_label,
            errors_badge,
            delta_label,
            checksum_label,
            peak_power_label,
            peak_temp_label,
            throttling_label,
        };
        view.connect_signals();
        view.refresh_best_label();
        view
    }

    fn connect_signals(&self) {
        let view = self.clone();
        self.start_stop_btn.connect_clicked(move |_| {
            view.toggle_run();
        });

        let view_mon = self.clone();
        self.monitor_btn.connect_clicked(move |_| {
            let mon = view_mon.ensure_monitor_window();
            mon.window.present();
        });

        let view_workload = self.clone();
        self.workload_row.connect_selected_notify(move |_| {
            view_workload.refresh_best_label();
        });

        let view_threads = self.clone();
        self.threads_row.connect_value_notify(move |_| {
            view_threads.refresh_best_label();
        });
    }

    fn toggle_run(&self) {
        let is_running = self.tracker.borrow().running;
        if is_running {
            if let Some(ref cancel) = *self.cancel_flag.borrow() {
                cancel.store(true, Ordering::Relaxed);
            }
            self.start_stop_btn.set_sensitive(false);
            self.execution_row.set_subtitle("Stopping benchmark...");
            if let Some(ref mon) = *self.monitor_window.borrow() {
                mon.action_btn.set_sensitive(false);
                mon.status_label.set_text("Stopping benchmark...");
            }
        } else {
            self.start_benchmark();
        }
    }

    fn ensure_monitor_window(&self) -> BenchmarkMonitorWindow {
        if let Some(existing) = self.monitor_window.borrow().clone() {
            return existing;
        }
        let parent = self
            .root
            .root()
            .and_then(|r| r.downcast::<gtk4::Window>().ok());
        let mon = BenchmarkMonitorWindow::new(parent.as_ref());

        let view_action = self.clone();
        mon.action_btn.connect_clicked(move |_| {
            view_action.toggle_run();
        });

        let mon_slot = Rc::clone(&self.monitor_window);
        mon.window.connect_close_request(move |_| {
            *mon_slot.borrow_mut() = None;
            glib::Propagation::Proceed
        });

        *self.monitor_window.borrow_mut() = Some(mon.clone());
        mon
    }

    fn start_benchmark(&self) {
        let threads = (self.threads_row.value().round() as usize).max(1);
        let preset = preset_from_index(self.workload_row.selected());
        let cfg = BenchConfig { threads, preset };

        let cancel = Arc::new(AtomicBool::new(false));
        *self.cancel_flag.borrow_mut() = Some(Arc::clone(&cancel));
        *self.active_run_config.borrow_mut() = Some((preset, threads));
        self.tracker.borrow_mut().begin_run();

        // Update UI to running state
        self.threads_row.set_sensitive(false);
        self.workload_row.set_sensitive(false);
        self.start_stop_btn.set_label("Stop");
        self.start_stop_btn.remove_css_class("suggested-action");
        self.start_stop_btn.add_css_class("destructive-action");
        self.start_stop_btn.set_sensitive(true);
        self.execution_row
            .set_subtitle(&format!("Running on {threads} thread(s)..."));
        self.progress_bar.set_fraction(0.0);
        self.progress_bar.set_text(Some("0%"));
        self.elapsed_label.set_text("0.00 s");
        self.checksum_label.set_text("--");
        set_errors_badge(&self.errors_badge, 0);

        let best_text = match self.tracker.borrow().best_elapsed_for(preset, threads) {
            Some(best) if best.is_finite() => format!("{best:.2} s"),
            _ => "-- s".to_string(),
        };
        let snap_opt = self.last_snapshot.borrow().clone();
        let subtitle = format_monitor_subtitle(threads, preset, snap_opt.as_ref());
        let mon = self.ensure_monitor_window();
        mon.reset_for_run(&subtitle, &best_text, snap_opt.as_ref());
        mon.window.present();

        self.refresh_peak_labels();

        let (tx, rx) = mpsc::channel::<BenchMsg>();
        let tx_progress = tx.clone();
        let cancel_worker = Arc::clone(&cancel);
        std::thread::spawn(move || {
            let result = run_benchmark(cfg, cancel_worker, move |p| {
                let _ = tx_progress.send(BenchMsg::Progress(p));
            });
            let _ = tx.send(BenchMsg::Finished(result));
        });

        let started_at = Instant::now();
        let view = self.clone();
        let root_weak = self.root.downgrade();
        glib::timeout_add_local(Duration::from_millis(POLL_INTERVAL_MS), move || {
            let Some(_) = root_weak.upgrade() else {
                cancel.store(true, Ordering::Relaxed);
                return glib::ControlFlow::Break;
            };

            let mut finished: Option<BenchResult> = None;
            let mut disconnected = false;
            loop {
                match rx.try_recv() {
                    Ok(BenchMsg::Progress(p)) => {
                        let frac = f64::from(p).clamp(0.0, 1.0);
                        let pct_text = format!("{:.0}%", frac * 100.0);
                        view.progress_bar.set_fraction(frac);
                        view.progress_bar.set_text(Some(&pct_text));
                        if let Some(ref mon) = *view.monitor_window.borrow() {
                            mon.progress_bar.set_fraction(frac);
                            mon.progress_bar.set_text(Some(&pct_text));
                        }
                    }
                    Ok(BenchMsg::Finished(res)) => {
                        finished = Some(res);
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }

            if let Some(res) = finished {
                view.apply_finished_result(&res);
                return glib::ControlFlow::Break;
            }

            if disconnected {
                view.handle_worker_disconnected();
                return glib::ControlFlow::Break;
            }

            if view.tracker.borrow().running {
                let elapsed_text = format!("{:.2} s", started_at.elapsed().as_secs_f64());
                view.elapsed_label.set_text(&elapsed_text);
                if let Some(ref mon) = *view.monitor_window.borrow() {
                    mon.elapsed_label.set_text(&elapsed_text);
                }
            }
            glib::ControlFlow::Continue
        });
    }

    fn apply_finished_result(&self, res: &BenchResult) {
        let (preset, threads) = self
            .active_run_config
            .borrow_mut()
            .take()
            .unwrap_or_else(|| (preset_from_index(self.workload_row.selected()), res.threads));
        let (delta_text, _is_new_best) = self.tracker.borrow_mut().finish_run_for(
            preset,
            threads,
            res.elapsed_secs,
            res.errors,
            res.cancelled,
        );
        *self.cancel_flag.borrow_mut() = None;

        if !res.cancelled {
            self.progress_bar.set_fraction(1.0);
            self.progress_bar.set_text(Some("100%"));
        }
        self.elapsed_label
            .set_text(&format!("{:.2} s", res.elapsed_secs));
        self.delta_label.set_text(&delta_text);
        self.delta_label.set_tooltip_text(Some(&delta_text));
        self.refresh_best_label();
        let checksum_text = format!("0x{:016X}", res.checksum);
        self.checksum_label.set_text(&checksum_text);
        self.checksum_label.set_tooltip_text(Some(&checksum_text));
        set_errors_badge(&self.errors_badge, res.errors);

        let status_subtitle = if res.cancelled {
            "Benchmark cancelled by user"
        } else if res.errors == 0 {
            "Completed with 0 integrity errors"
        } else {
            "Completed with computational integrity errors!"
        };
        self.execution_row.set_subtitle(status_subtitle);
        if let Some(ref mon) = *self.monitor_window.borrow() {
            if !res.cancelled {
                mon.progress_bar.set_fraction(1.0);
                mon.progress_bar.set_text(Some("100%"));
            }
            mon.elapsed_label
                .set_text(&format!("{:.2} s", res.elapsed_secs));
            mon.delta_label.set_text(&delta_text);
            mon.delta_label.set_tooltip_text(Some(&delta_text));
            mon.checksum_label.set_text(&checksum_text);
            mon.checksum_label.set_tooltip_text(Some(&checksum_text));
            set_errors_badge(&mon.errors_badge, res.errors);
            mon.status_label.set_text(if res.cancelled {
                "Cancelled"
            } else if res.errors == 0 {
                "Completed"
            } else {
                "Completed with errors"
            });
            mon.set_action_idle();
        }
        self.restore_idle_controls();
    }

    fn handle_worker_disconnected(&self) {
        self.tracker.borrow_mut().abort_run();
        *self.cancel_flag.borrow_mut() = None;
        *self.active_run_config.borrow_mut() = None;
        self.execution_row
            .set_subtitle("Benchmark worker terminated unexpectedly");
        if let Some(ref mon) = *self.monitor_window.borrow() {
            mon.status_label.set_text("Worker Stopped");
            mon.set_action_idle();
        }
        self.restore_idle_controls();
    }

    fn refresh_best_label(&self) {
        let preset = preset_from_index(self.workload_row.selected());
        let threads = (self.threads_row.value().round() as usize).max(1);
        let text = match self.tracker.borrow().best_elapsed_for(preset, threads) {
            Some(best) if best.is_finite() => format!("{best:.2} s"),
            _ => "-- s".to_string(),
        };
        self.best_elapsed_label.set_text(&text);
        if let Some(ref mon) = *self.monitor_window.borrow() {
            mon.best_elapsed_label.set_text(&text);
        }
    }

    fn restore_idle_controls(&self) {
        self.threads_row.set_sensitive(true);
        self.workload_row.set_sensitive(true);
        self.start_stop_btn.set_label("Start Benchmark");
        self.start_stop_btn.remove_css_class("destructive-action");
        self.start_stop_btn.add_css_class("suggested-action");
        self.start_stop_btn.set_sensitive(true);
        self.refresh_peak_labels();
    }

    /// Returns the root widget for embedding inside the navigation stack.
    pub fn widget(&self) -> &gtk4::ScrolledWindow {
        &self.root
    }

    /// Stores the latest snapshot, updates peak tracking, and appends a point to the monitor charts while running.
    pub fn record_snapshot(&self, snap: &GuiSnapshot) {
        *self.last_snapshot.borrow_mut() = Some(snap.clone());
        let is_running = {
            let mut tracker = self.tracker.borrow_mut();
            tracker.record_sample(&snap.telemetry);
            tracker.running
        };
        if is_running {
            if let Some(ref mon) = *self.monitor_window.borrow() {
                mon.push_snapshot(snap);
            }
            self.refresh_peak_labels();
        }
    }

    /// Records a 1s telemetry sample into the run tracker and updates peak cards while running.
    pub fn record_telemetry(&self, telemetry: &TelemetrySnapshot) {
        let is_running = {
            let mut tracker = self.tracker.borrow_mut();
            tracker.record_sample(telemetry);
            tracker.running
        };
        if is_running {
            self.refresh_peak_labels();
        }
    }

    fn refresh_peak_labels(&self) {
        let tracker = self.tracker.borrow();
        let power_text = match tracker.peak_power_w {
            Some(w) if w.is_finite() => format!("{w:.1} W"),
            _ => "-- W".to_string(),
        };
        self.peak_power_label.set_text(&power_text);

        let temp_text = match tracker.peak_temp_c {
            Some(t) if t.is_finite() => format!("{t:.1} °C"),
            _ => "-- °C".to_string(),
        };
        self.peak_temp_label.set_text(&temp_text);

        for cls in ["metric-healthy", "metric-warning", "metric-danger"] {
            self.throttling_label.remove_css_class(cls);
        }
        let (limits_text, limits_cls) = if tracker.observed_limits.is_empty() {
            ("None".to_string(), "metric-healthy")
        } else {
            let has_thermal = tracker
                .observed_limits
                .iter()
                .any(|&s| s == "THERMAL" || s == "PROCHOT" || s == "VR THERMAL");
            (
                tracker.observed_limits.join(", "),
                if has_thermal {
                    "metric-danger"
                } else {
                    "metric-warning"
                },
            )
        };
        self.throttling_label.set_text(&limits_text);
        self.throttling_label.add_css_class(limits_cls);

        if let Some(ref mon) = *self.monitor_window.borrow() {
            mon.update_peaks(&power_text, &temp_text, &limits_text, limits_cls);
        }
    }
}

fn build_vertical_divider() -> gtk4::Separator {
    gtk4::Separator::builder()
        .orientation(gtk4::Orientation::Vertical)
        .margin_top(4)
        .margin_bottom(4)
        .build()
}

fn build_stat_cell(title: &str, initial: &str, value_classes: &[&str]) -> (gtk4::Box, gtk4::Label) {
    let vbox = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(4)
        .hexpand(true)
        .margin_start(8)
        .margin_end(8)
        .build();
    let title_lbl = gtk4::Label::builder()
        .label(title)
        .xalign(0.0)
        .css_classes(["caption", "dim-label"])
        .build();
    let mut classes = vec!["telemetry-value"];
    classes.extend_from_slice(value_classes);
    let is_title = value_classes.contains(&"title-2");
    let val_lbl = if is_title {
        gtk4::Label::builder()
            .label(initial)
            .xalign(0.0)
            .hexpand(true)
            .css_classes(classes)
            .build()
    } else {
        gtk4::Label::builder()
            .label(initial)
            .xalign(0.0)
            .hexpand(true)
            .wrap(false)
            .max_width_chars(1)
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .css_classes(classes)
            .build()
    };
    vbox.append(&title_lbl);
    vbox.append(&val_lbl);
    (vbox, val_lbl)
}

/// Formats the integrity error badge text and CSS class (`"badge-healthy"` vs `"badge-active"`).
pub fn format_errors_badge(errors: u64) -> (String, &'static str) {
    if errors == 0 {
        ("0 Errors".to_string(), "badge-healthy")
    } else if errors == 1 {
        ("1 Error".to_string(), "badge-active")
    } else {
        (format!("{errors} Errors"), "badge-active")
    }
}

fn set_errors_badge(badge: &gtk4::Label, errors: u64) {
    for cls in ["badge-healthy", "badge-active"] {
        badge.remove_css_class(cls);
    }
    let (text, css_class) = format_errors_badge(errors);
    badge.set_text(&text);
    badge.add_css_class(css_class);
}

#[cfg(test)]
mod tests {
    use super::*;
    use linvolt_core::telemetry::{LimitReasonFlag, LimitReasons};

    fn make_telemetry(
        power: Option<f64>,
        temp: Option<f64>,
        limits: Option<LimitReasons>,
    ) -> TelemetrySnapshot {
        TelemetrySnapshot {
            package_power_w: power,
            package_temp_c: temp,
            core_temps_c: Vec::new(),
            core_freqs_mhz: vec![4200],
            limit_reasons: limits,
        }
    }

    #[test]
    fn tracker_ignores_samples_when_idle_and_records_peaks_when_running() {
        let mut tracker = BenchRunTracker::new();
        tracker.record_sample(&make_telemetry(Some(120.0), Some(95.0), None));
        assert_eq!(tracker.peak_power_w, None);
        assert_eq!(tracker.peak_temp_c, None);

        tracker.running = true;
        tracker.record_sample(&make_telemetry(
            Some(65.4),
            Some(74.0),
            Some(LimitReasons {
                pl1: LimitReasonFlag {
                    active: true,
                    latched: true,
                },
                ..LimitReasons::default()
            }),
        ));
        tracker.record_sample(&make_telemetry(
            Some(88.2),
            Some(81.5),
            Some(LimitReasons {
                pl1: LimitReasonFlag {
                    active: false,
                    latched: true,
                },
                thermal: LimitReasonFlag {
                    active: true,
                    latched: false,
                },
                ..LimitReasons::default()
            }),
        ));
        tracker.record_sample(&make_telemetry(Some(54.0), Some(70.0), None));

        assert_eq!(tracker.peak_power_w, Some(88.2));
        assert_eq!(tracker.peak_temp_c, Some(81.5));
        assert_eq!(tracker.observed_limits, vec!["PL1", "THERMAL"]);
    }

    #[test]
    fn format_run_delta_handles_first_run_faster_and_slower_runs() {
        assert_eq!(format_run_delta(4.25, None), "-- (first run)");
        assert_eq!(format_run_delta(f64::NAN, Some(4.0)), "--");

        let faster = format_run_delta(4.50, Some(5.00));
        assert!(faster.contains("-0.50 s"), "unexpected: {faster}");
        assert!(faster.contains("-10.0%"), "unexpected: {faster}");

        let slower = format_run_delta(5.50, Some(5.00));
        assert!(slower.contains("+0.50 s"), "unexpected: {slower}");
        assert!(slower.contains("+10.0%"), "unexpected: {slower}");
    }

    #[test]
    fn finish_run_updates_last_elapsed_only_when_not_cancelled() {
        let mut tracker = BenchRunTracker::new();
        tracker.begin_run();
        assert_eq!(tracker.finish_run(5.00, false), "-- (first run)");
        assert!(!tracker.running);
        assert_eq!(tracker.last_elapsed_secs, Some(5.00));

        tracker.begin_run();
        let cancelled_msg = tracker.finish_run(1.20, true);
        assert!(cancelled_msg.contains("Cancelled"));
        assert_eq!(tracker.last_elapsed_secs, Some(5.00));

        tracker.begin_run();
        let delta = tracker.finish_run(4.50, false);
        assert!(delta.contains("-0.50 s"), "unexpected: {delta}");
        assert_eq!(tracker.last_elapsed_secs, Some(4.50));
    }

    #[test]
    fn format_errors_badge_distinguishes_zero_singular_and_plural() {
        assert_eq!(
            format_errors_badge(0),
            ("0 Errors".to_string(), "badge-healthy")
        );
        assert_eq!(
            format_errors_badge(1),
            ("1 Error".to_string(), "badge-active")
        );
        assert_eq!(
            format_errors_badge(4),
            ("4 Errors".to_string(), "badge-active")
        );
    }

    #[test]
    fn abort_run_resets_running_without_overwriting_last_elapsed() {
        let mut tracker = BenchRunTracker::new();
        tracker.begin_run();
        assert_eq!(tracker.finish_run(6.0, false), "-- (first run)");

        tracker.begin_run();
        assert!(tracker.running);
        tracker.abort_run();
        assert!(!tracker.running);
        assert_eq!(tracker.last_elapsed_secs, Some(6.0));
    }

    #[test]
    fn finish_run_for_tracks_fastest_valid_time_per_preset_and_threads() {
        let mut tracker = BenchRunTracker::new();
        assert_eq!(tracker.best_elapsed_for(BenchPreset::Quick, 16), None);

        // First valid run sets best time
        tracker.begin_run();
        let (delta1, is_best1) = tracker.finish_run_for(BenchPreset::Quick, 16, 5.20, 0, false);
        assert_eq!(delta1, "-- (first run)");
        assert!(is_best1);
        assert_eq!(tracker.best_elapsed_for(BenchPreset::Quick, 16), Some(5.20));

        // Faster valid run updates best time
        tracker.begin_run();
        let (_delta2, is_best2) = tracker.finish_run_for(BenchPreset::Quick, 16, 4.80, 0, false);
        assert!(is_best2);
        assert_eq!(tracker.best_elapsed_for(BenchPreset::Quick, 16), Some(4.80));

        // Slower valid run keeps previous best time
        tracker.begin_run();
        let (_delta3, is_best3) = tracker.finish_run_for(BenchPreset::Quick, 16, 5.10, 0, false);
        assert!(!is_best3);
        assert_eq!(tracker.best_elapsed_for(BenchPreset::Quick, 16), Some(4.80));

        // Cancelled or errored runs must not overwrite best time
        tracker.begin_run();
        let (_delta_cancel, is_best_cancel) =
            tracker.finish_run_for(BenchPreset::Quick, 16, 1.00, 0, true);
        assert!(!is_best_cancel);
        assert_eq!(tracker.best_elapsed_for(BenchPreset::Quick, 16), Some(4.80));

        tracker.begin_run();
        let (_delta_err, is_best_err) =
            tracker.finish_run_for(BenchPreset::Quick, 16, 2.00, 1, false);
        assert!(!is_best_err);
        assert_eq!(tracker.best_elapsed_for(BenchPreset::Quick, 16), Some(4.80));

        // Different preset or thread count tracks independently
        tracker.begin_run();
        let (_delta_other_t, is_best_other_t) =
            tracker.finish_run_for(BenchPreset::Quick, 1, 52.0, 0, false);
        assert!(is_best_other_t);
        assert_eq!(tracker.best_elapsed_for(BenchPreset::Quick, 1), Some(52.0));
        assert_eq!(tracker.best_elapsed_for(BenchPreset::Quick, 16), Some(4.80));

        tracker.begin_run();
        let (_delta_other_p, is_best_other_p) =
            tracker.finish_run_for(BenchPreset::Standard, 16, 19.5, 0, false);
        assert!(is_best_other_p);
        assert_eq!(
            tracker.best_elapsed_for(BenchPreset::Standard, 16),
            Some(19.5)
        );
        assert_eq!(tracker.best_elapsed_for(BenchPreset::Quick, 16), Some(4.80));
    }

    #[test]
    fn format_monitor_subtitle_reflects_profile_and_voltage() {
        use crate::client::GuiClient;
        use linvolt_core::fivr::PlaneReading;

        assert_eq!(
            format_monitor_subtitle(16, BenchPreset::Standard, None),
            "16T · Standard (10B · ~20s)"
        );

        let mut snap = crate::client::MockGuiClient::new()
            .fetch_snapshot()
            .expect("mock snapshot");
        snap.active_profile = "Balanced".to_string();
        snap.fivr = Some(vec![PlaneReading {
            plane: VoltagePlane::Core,
            offset_mv: -50.0,
        }]);
        assert_eq!(
            format_monitor_subtitle(12, BenchPreset::Quick, Some(&snap)),
            "12T · Quick (2.5B · ~5s) · Balanced (-50.0 mV)"
        );

        snap.fivr = Some(vec![PlaneReading {
            plane: VoltagePlane::Core,
            offset_mv: 0.0,
        }]);
        assert_eq!(
            format_monitor_subtitle(8, BenchPreset::Extended, Some(&snap)),
            "8T · Extended (30B · ~60s) · Balanced (0 mV)"
        );
    }
}
