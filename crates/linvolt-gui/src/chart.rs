//! Rolling 60-sample telemetry buffer and Cairo chart renderer.

use std::collections::VecDeque;

/// Maximum number of samples retained in [`ChartBuffer`].
pub const MAX_SAMPLES: usize = 60;

/// Single power, temperature, and frequency telemetry point.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChartSample {
    pub power_w: f64,
    pub temp_c: f64,
    pub avg_clock_ghz: f64,
    pub peak_clock_ghz: f64,
}

/// Fixed-capacity rolling ring buffer of recent [`ChartSample`] readings.
#[derive(Debug, Clone, Default)]
pub struct ChartBuffer {
    samples: VecDeque<ChartSample>,
}

impl ChartBuffer {
    /// Creates an empty [`ChartBuffer`].
    pub fn new() -> Self {
        Self {
            samples: VecDeque::with_capacity(MAX_SAMPLES),
        }
    }

    /// Appends a power and temperature sample, evicting the oldest sample beyond [`MAX_SAMPLES`].
    pub fn push(&mut self, power_w: f64, temp_c: f64) {
        self.push_full(power_w, temp_c, f64::NAN, f64::NAN);
    }

    /// Appends a full telemetry sample including average and peak core frequencies in GHz.
    pub fn push_full(
        &mut self,
        power_w: f64,
        temp_c: f64,
        avg_clock_ghz: f64,
        peak_clock_ghz: f64,
    ) {
        if self.samples.len() >= MAX_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(ChartSample {
            power_w,
            temp_c,
            avg_clock_ghz,
            peak_clock_ghz,
        });
    }

    /// Returns the buffered samples in chronological order.
    pub fn samples(&self) -> &VecDeque<ChartSample> {
        &self.samples
    }

    /// Removes all buffered samples.
    pub fn clear(&mut self) {
        self.samples.clear();
    }

    /// Computes padded `(min_w, max_w)` bounds for package power.
    pub fn power_bounds(&self) -> (f64, f64) {
        compute_bounds(
            self.samples.iter().map(|s| s.power_w),
            (0.0, 100.0),
            5.0,
            true,
        )
    }

    /// Computes padded `(min_c, max_c)` bounds for package temperature.
    pub fn temp_bounds(&self) -> (f64, f64) {
        compute_bounds(
            self.samples.iter().map(|s| s.temp_c),
            (20.0, 100.0),
            5.0,
            true,
        )
    }

    /// Computes padded `(min_ghz, max_ghz)` bounds across average and peak core clocks.
    pub fn clock_bounds(&self) -> (f64, f64) {
        compute_bounds(
            self.samples
                .iter()
                .flat_map(|s| [s.avg_clock_ghz, s.peak_clock_ghz]),
            (0.5, 5.0),
            0.4,
            true,
        )
    }
}

fn compute_bounds(
    values: impl Iterator<Item = f64>,
    default_bounds: (f64, f64),
    min_pad: f64,
    clamp_zero: bool,
) -> (f64, f64) {
    let mut min_val = f64::INFINITY;
    let mut max_val = f64::NEG_INFINITY;

    for v in values.filter(|v| v.is_finite()) {
        if v < min_val {
            min_val = v;
        }
        if v > max_val {
            max_val = v;
        }
    }

    if !min_val.is_finite() || !max_val.is_finite() {
        return default_bounds;
    }

    let span = max_val - min_val;
    let pad = if span < 1e-6 {
        (min_val.abs() * 0.15).max(min_pad)
    } else {
        (span * 0.12).max(min_pad * 0.25)
    };

    let lo = if clamp_zero {
        (min_val - pad).max(0.0)
    } else {
        min_val - pad
    };
    let hi = max_val + pad;

    if hi <= lo {
        (lo, lo + min_pad)
    } else {
        (lo, hi)
    }
}

fn map_points(
    samples: &VecDeque<ChartSample>,
    left: f64,
    top: f64,
    plot_w: f64,
    plot_h: f64,
    bounds: (f64, f64),
    extract: fn(&ChartSample) -> f64,
) -> Vec<(f64, f64)> {
    let (lo, hi) = bounds;
    let span = (hi - lo).max(1e-6);
    let n = samples.len();
    let slots = (MAX_SAMPLES - 1).max(1) as f64;
    let offset = MAX_SAMPLES.saturating_sub(n);

    samples
        .iter()
        .enumerate()
        .filter_map(|(i, s)| {
            let val = extract(s);
            if !val.is_finite() {
                return None;
            }
            let slot = (offset + i) as f64;
            let x = left + plot_w * (slot / slots);
            let norm = ((val - lo) / span).clamp(0.0, 1.0);
            let y = top + plot_h * (1.0 - norm);
            Some((x, y))
        })
        .collect()
}

#[derive(Clone, Copy)]
struct ChartTheme {
    plot_bg: (f64, f64, f64, f64),
    frame_stroke: (f64, f64, f64, f64),
    grid_stroke: (f64, f64, f64, f64),
    axis_text: (f64, f64, f64, f64),
    ref_line: (f64, f64, f64, f64),
    ref_text: (f64, f64, f64, f64),
}

impl ChartTheme {
    fn from_dark(is_dark: bool) -> Self {
        if is_dark {
            Self {
                plot_bg: (0.0, 0.0, 0.0, 0.14),
                frame_stroke: (1.0, 1.0, 1.0, 0.12),
                grid_stroke: (1.0, 1.0, 1.0, 0.06),
                axis_text: (1.0, 1.0, 1.0, 0.48),
                ref_line: (0.90, 0.56, 0.16, 0.52),
                ref_text: (0.90, 0.60, 0.22, 0.80),
            }
        } else {
            Self {
                plot_bg: (0.0, 0.0, 0.0, 0.03),
                frame_stroke: (0.0, 0.0, 0.0, 0.13),
                grid_stroke: (0.0, 0.0, 0.0, 0.07),
                axis_text: (0.0, 0.0, 0.0, 0.52),
                ref_line: (0.76, 0.40, 0.05, 0.65),
                ref_text: (0.72, 0.36, 0.04, 0.85),
            }
        }
    }
}

/// Traces a crisp linear polyline across sampled telemetry points.
fn trace_polyline(cr: &gtk4::cairo::Context, pts: &[(f64, f64)]) {
    let Some(&(x0, y0)) = pts.first() else {
        return;
    };
    cr.move_to(x0, y0);
    for &(x, y) in pts.iter().skip(1) {
        cr.line_to(x, y);
    }
}

#[derive(Clone, Copy)]
struct SeriesStyle {
    rgba: (f64, f64, f64, f64),
    top_alpha: f64,
    bottom_alpha: f64,
    line_width: f64,
    fill_area: bool,
}

fn draw_series(
    cr: &gtk4::cairo::Context,
    pts: &[(f64, f64)],
    top: f64,
    plot_h: f64,
    style: SeriesStyle,
) {
    let (r, g, b, a) = style.rgba;
    let base_y = top + plot_h;

    if pts.len() >= 2 {
        if style.fill_area {
            trace_polyline(cr, pts);
            let last = pts[pts.len() - 1];
            let first = pts[0];
            cr.line_to(last.0, base_y);
            cr.line_to(first.0, base_y);
            cr.close_path();

            let grad = gtk4::cairo::LinearGradient::new(0.0, top, 0.0, base_y);
            grad.add_color_stop_rgba(0.0, r, g, b, style.top_alpha);
            grad.add_color_stop_rgba(1.0, r, g, b, style.bottom_alpha);
            let _ = cr.set_source(&grad);
            let _ = cr.fill();
        }

        trace_polyline(cr, pts);
        cr.set_source_rgba(r, g, b, a);
        cr.set_line_width(style.line_width);
        cr.set_line_join(gtk4::cairo::LineJoin::Round);
        cr.set_line_cap(gtk4::cairo::LineCap::Round);
        let _ = cr.stroke();
    }

    if let Some(&(x, y)) = pts.last() {
        cr.set_source_rgba(r, g, b, a);
        cr.arc(x, y, 2.2, 0.0, std::f64::consts::TAU);
        let _ = cr.fill();
    }
}

fn draw_legend_item(
    cr: &gtk4::cairo::Context,
    x: f64,
    baseline_y: f64,
    rgba: (f64, f64, f64, f64),
    text_rgba: (f64, f64, f64, f64),
    label: &str,
) {
    let (r, g, b, a) = rgba;
    cr.set_source_rgba(r, g, b, a);
    cr.arc(x + 3.5, baseline_y - 3.5, 3.0, 0.0, std::f64::consts::TAU);
    let _ = cr.fill();

    let (tr, tg, tb, ta) = text_rgba;
    cr.set_source_rgba(tr, tg, tb, ta);
    cr.move_to(x + 10.0, baseline_y);
    let _ = cr.show_text(label);
}

fn draw_plot_frame_and_grid(
    cr: &gtk4::cairo::Context,
    left: f64,
    top: f64,
    plot_w: f64,
    plot_h: f64,
    theme: &ChartTheme,
) {
    let _ = cr.save();

    // Plot area background
    let (bg_r, bg_g, bg_b, bg_a) = theme.plot_bg;
    cr.set_source_rgba(bg_r, bg_g, bg_b, bg_a);
    cr.rectangle(left, top, plot_w, plot_h);
    let _ = cr.fill();

    // Inner horizontal & vertical gridlines
    let (gr, gg, gb, ga) = theme.grid_stroke;
    cr.set_source_rgba(gr, gg, gb, ga);
    cr.set_line_width(0.75);
    for frac in [0.25, 0.5, 0.75] {
        let y = (top + plot_h * frac).floor() + 0.5;
        cr.move_to(left, y);
        cr.line_to(left + plot_w, y);
        let _ = cr.stroke();
    }
    for frac in [1.0 / 3.0, 2.0 / 3.0] {
        let x = (left + plot_w * frac).floor() + 0.5;
        cr.move_to(x, top);
        cr.line_to(x, top + plot_h);
        let _ = cr.stroke();
    }

    // Crisp 1px outer frame
    let (fr, fg, fb, fa) = theme.frame_stroke;
    cr.set_source_rgba(fr, fg, fb, fa);
    cr.set_line_width(1.0);
    let fx = left.floor() + 0.5;
    let fy = top.floor() + 0.5;
    let fw = (plot_w - 1.0).max(1.0);
    let fh = (plot_h - 1.0).max(1.0);
    cr.rectangle(fx, fy, fw, fh);
    let _ = cr.stroke();

    let _ = cr.restore();
}

fn draw_right_aligned_text(cr: &gtk4::cairo::Context, right_x: f64, baseline_y: f64, text: &str) {
    let adv = cr.text_extents(text).map(|e| e.x_advance()).unwrap_or(28.0);
    cr.move_to((right_x - adv).max(2.0), baseline_y);
    let _ = cr.show_text(text);
}

fn draw_time_axis(cr: &gtk4::cairo::Context, left: f64, plot_w: f64, h: f64, theme: &ChartTheme) {
    let y = h - 5.0;
    let (r, g, b, a) = theme.axis_text;
    cr.set_source_rgba(r, g, b, a);
    cr.move_to(left, y);
    let _ = cr.show_text("60s");

    let mid_label = "30s";
    let mid_w = cr
        .text_extents(mid_label)
        .map(|e| e.x_advance())
        .unwrap_or(20.0);
    cr.move_to(left + (plot_w - mid_w) * 0.5, y);
    let _ = cr.show_text(mid_label);

    let now_label = "Now";
    let now_w = cr
        .text_extents(now_label)
        .map(|e| e.x_advance())
        .unwrap_or(20.0);
    cr.move_to((left + plot_w - now_w).max(left), y);
    let _ = cr.show_text(now_label);
}

fn format_axis_val(val: f64, unit: &str, precision: usize) -> String {
    format!("{val:.prec$}{unit}", prec = precision)
}

/// Visual options for [`draw_single_metric_chart`] and [`draw_single_metric_chart_themed`].
pub struct SingleMetricChartConfig<'a> {
    pub rgb: (f64, f64, f64),
    pub unit: &'a str,
    pub precision: usize,
    pub reference_line: Option<(f64, &'a str)>,
}

/// Draws a dedicated rolling chart for one metric (`Power` or `Temperature`) using dark theme defaults.
pub fn draw_single_metric_chart(
    cr: &gtk4::cairo::Context,
    width: i32,
    height: i32,
    buffer: &ChartBuffer,
    bounds: (f64, f64),
    extract: fn(&ChartSample) -> f64,
    cfg: &SingleMetricChartConfig<'_>,
) {
    draw_single_metric_chart_themed(cr, width, height, buffer, bounds, extract, cfg, true);
}

/// Draws a dedicated rolling chart for one metric (`Power` or `Temperature`) adapted to dark/light mode.
#[allow(clippy::too_many_arguments)]
pub fn draw_single_metric_chart_themed(
    cr: &gtk4::cairo::Context,
    width: i32,
    height: i32,
    buffer: &ChartBuffer,
    bounds: (f64, f64),
    extract: fn(&ChartSample) -> f64,
    cfg: &SingleMetricChartConfig<'_>,
    is_dark: bool,
) {
    if width <= 0 || height <= 0 {
        return;
    }

    let theme = ChartTheme::from_dark(is_dark);
    let w = f64::from(width);
    let h = f64::from(height);
    cr.set_antialias(gtk4::cairo::Antialias::Best);

    let left = 54.0_f64.min(w * 0.22);
    let right = 12.0_f64.min(w * 0.08);
    let top = 10.0_f64.min(h * 0.14);
    let bottom = 20.0_f64.min(h * 0.22);
    let plot_w = (w - left - right).max(1.0);
    let plot_h = (h - top - bottom).max(1.0);

    let (lo, mut hi) = bounds;
    if let Some((ref_val, _)) = cfg.reference_line {
        if ref_val.is_finite() && ref_val > hi {
            hi = ref_val + (ref_val - lo).max(5.0) * 0.08;
        }
        if hi <= lo {
            hi = lo + 5.0;
        }
    }

    draw_plot_frame_and_grid(cr, left, top, plot_w, plot_h, &theme);

    cr.select_font_face(
        "sans-serif",
        gtk4::cairo::FontSlant::Normal,
        gtk4::cairo::FontWeight::Normal,
    );
    cr.set_font_size(9.5);

    let mid = (lo + hi) * 0.5;
    let (ar, ag, ab, aa) = theme.axis_text;
    cr.set_source_rgba(ar, ag, ab, aa);
    let tick_right = left - 6.0;
    draw_right_aligned_text(
        cr,
        tick_right,
        top + 8.5,
        &format_axis_val(hi, cfg.unit, cfg.precision),
    );
    draw_right_aligned_text(
        cr,
        tick_right,
        top + plot_h * 0.5 + 3.5,
        &format_axis_val(mid, cfg.unit, cfg.precision),
    );
    draw_right_aligned_text(
        cr,
        tick_right,
        top + plot_h - 1.0,
        &format_axis_val(lo, cfg.unit, cfg.precision),
    );

    draw_time_axis(cr, left, plot_w, h, &theme);

    if let Some((ref_val, ref_label)) = cfg.reference_line {
        if ref_val.is_finite() && ref_val >= lo && ref_val <= hi {
            let norm = ((ref_val - lo) / (hi - lo).max(1e-6)).clamp(0.0, 1.0);
            let ref_y = top + plot_h * (1.0 - norm);
            let _ = cr.save();
            let (lr, lg, lb, la) = theme.ref_line;
            cr.set_source_rgba(lr, lg, lb, la);
            cr.set_line_width(1.0);
            cr.set_dash(&[4.0, 4.0], 0.0);
            cr.move_to(left, ref_y);
            cr.line_to(left + plot_w, ref_y);
            let _ = cr.stroke();
            let _ = cr.restore();

            let tag = format!(
                "{ref_label} {}",
                format_axis_val(ref_val, cfg.unit, cfg.precision)
            );
            let tag_w = cr.text_extents(&tag).map(|e| e.x_advance()).unwrap_or(44.0);
            let label_y = if ref_y - top < 14.0 {
                ref_y + 11.0
            } else {
                ref_y - 4.0
            };
            let (tr, tg, tb, ta) = theme.ref_text;
            cr.set_source_rgba(tr, tg, tb, ta);
            cr.move_to((left + plot_w - tag_w - 4.0).max(left + 4.0), label_y);
            let _ = cr.show_text(&tag);
        }
    }

    let pts = map_points(
        buffer.samples(),
        left,
        top,
        plot_w,
        plot_h,
        (lo, hi),
        extract,
    );
    if pts.is_empty() {
        cr.set_source_rgba(ar, ag, ab, aa);
        cr.move_to(left + 10.0, top + plot_h * 0.5);
        let _ = cr.show_text("Collecting telemetry...");
        return;
    }

    let _ = cr.save();
    cr.rectangle(left, top, plot_w, plot_h);
    cr.clip();
    draw_series(
        cr,
        &pts,
        top,
        plot_h,
        SeriesStyle {
            rgba: (cfg.rgb.0, cfg.rgb.1, cfg.rgb.2, 1.0),
            top_alpha: 0.14,
            bottom_alpha: 0.01,
            line_width: 1.6,
            fill_area: true,
        },
    );
    let _ = cr.restore();
}

/// Draws the rolling Avg/Peak GHz core frequency chart using Cairo (dark theme default).
pub fn draw_clock_chart(cr: &gtk4::cairo::Context, width: i32, height: i32, buffer: &ChartBuffer) {
    draw_clock_chart_themed(cr, width, height, buffer, true);
}

/// Draws the rolling Avg/Peak GHz core frequency chart adapted to dark/light mode.
pub fn draw_clock_chart_themed(
    cr: &gtk4::cairo::Context,
    width: i32,
    height: i32,
    buffer: &ChartBuffer,
    is_dark: bool,
) {
    if width <= 0 || height <= 0 {
        return;
    }

    let theme = ChartTheme::from_dark(is_dark);
    let w = f64::from(width);
    let h = f64::from(height);
    cr.set_antialias(gtk4::cairo::Antialias::Best);

    let left = 54.0_f64.min(w * 0.22);
    let right = 12.0_f64.min(w * 0.08);
    let top = 20.0_f64.min(h * 0.2);
    let bottom = 20.0_f64.min(h * 0.22);
    let plot_w = (w - left - right).max(1.0);
    let plot_h = (h - top - bottom).max(1.0);

    draw_plot_frame_and_grid(cr, left, top, plot_w, plot_h, &theme);

    let (lo, hi) = buffer.clock_bounds();
    let mid = (lo + hi) * 0.5;

    cr.select_font_face(
        "sans-serif",
        gtk4::cairo::FontSlant::Normal,
        gtk4::cairo::FontWeight::Normal,
    );
    cr.set_font_size(9.5);

    let legend_y = (top - 6.0).max(10.0);
    let avg_rgba = if is_dark {
        (98.0 / 255.0, 160.0 / 255.0, 234.0 / 255.0, 1.0)
    } else {
        (53.0 / 255.0, 132.0 / 255.0, 228.0 / 255.0, 1.0)
    };
    let peak_rgba = if is_dark {
        (1.0, 1.0, 1.0, 0.45)
    } else {
        (0.0, 0.0, 0.0, 0.42)
    };

    let peak_x = (left + plot_w - 42.0).max(left);
    let avg_x = (peak_x - 46.0).max(left);
    if avg_x + 32.0 < peak_x {
        draw_legend_item(cr, avg_x, legend_y, avg_rgba, theme.axis_text, "Avg");
    }
    draw_legend_item(cr, peak_x, legend_y, peak_rgba, theme.axis_text, "Peak");

    let (ar, ag, ab, aa) = theme.axis_text;
    cr.set_source_rgba(ar, ag, ab, aa);
    let tick_right = left - 6.0;
    draw_right_aligned_text(cr, tick_right, top + 8.5, &format!("{hi:.1}G"));
    draw_right_aligned_text(
        cr,
        tick_right,
        top + plot_h * 0.5 + 3.5,
        &format!("{mid:.1}G"),
    );
    draw_right_aligned_text(cr, tick_right, top + plot_h - 1.0, &format!("{lo:.1}G"));

    draw_time_axis(cr, left, plot_w, h, &theme);

    let avg_pts = map_points(buffer.samples(), left, top, plot_w, plot_h, (lo, hi), |s| {
        s.avg_clock_ghz
    });
    let peak_pts = map_points(buffer.samples(), left, top, plot_w, plot_h, (lo, hi), |s| {
        s.peak_clock_ghz
    });

    if avg_pts.is_empty() && peak_pts.is_empty() {
        cr.set_source_rgba(ar, ag, ab, aa);
        cr.move_to(left + 10.0, top + plot_h * 0.5);
        let _ = cr.show_text("Collecting frequency telemetry...");
        return;
    }

    let _ = cr.save();
    cr.rectangle(left, top, plot_w, plot_h);
    cr.clip();
    draw_series(
        cr,
        &avg_pts,
        top,
        plot_h,
        SeriesStyle {
            rgba: avg_rgba,
            top_alpha: 0.12,
            bottom_alpha: 0.01,
            line_width: 1.6,
            fill_area: true,
        },
    );

    draw_series(
        cr,
        &peak_pts,
        top,
        plot_h,
        SeriesStyle {
            rgba: peak_rgba,
            top_alpha: 0.0,
            bottom_alpha: 0.0,
            line_width: 1.25,
            fill_area: false,
        },
    );
    let _ = cr.restore();
}

/// Draws the rolling combined power and temperature chart using Cairo.
pub fn draw_telemetry_chart(
    cr: &gtk4::cairo::Context,
    width: i32,
    height: i32,
    buffer: &ChartBuffer,
) {
    if width <= 0 || height <= 0 {
        return;
    }

    let theme = ChartTheme::from_dark(true);
    let w = f64::from(width);
    let h = f64::from(height);
    cr.set_antialias(gtk4::cairo::Antialias::Best);

    let left = 48.0_f64.min(w * 0.2);
    let right = 48.0_f64.min(w * 0.2);
    let top = 22.0_f64.min(h * 0.18);
    let bottom = 20.0_f64.min(h * 0.2);
    let plot_w = (w - left - right).max(1.0);
    let plot_h = (h - top - bottom).max(1.0);

    draw_plot_frame_and_grid(cr, left, top, plot_w, plot_h, &theme);

    let (p_min, p_max) = buffer.power_bounds();
    let (t_min, t_max) = buffer.temp_bounds();

    cr.select_font_face(
        "sans-serif",
        gtk4::cairo::FontSlant::Normal,
        gtk4::cairo::FontWeight::Normal,
    );
    cr.set_font_size(9.5);

    let power_rgba = (98.0 / 255.0, 160.0 / 255.0, 234.0 / 255.0, 1.0);
    let temp_rgba = (1.0, 163.0 / 255.0, 72.0 / 255.0, 1.0);

    let legend_y = (top - 6.0).max(10.0);
    let power_label = "Power (W)";
    let temp_label = "Temp (°C)";
    let p_text_w = cr
        .text_extents(power_label)
        .map(|e| e.x_advance())
        .unwrap_or(52.0);
    let t_text_w = cr
        .text_extents(temp_label)
        .map(|e| e.x_advance())
        .unwrap_or(52.0);
    let temp_item_w = 10.0 + t_text_w;
    let power_item_w = 10.0 + p_text_w;
    let temp_x = (left + plot_w - temp_item_w).max(left);
    let power_x = (temp_x - 14.0 - power_item_w).max(left);
    if power_x + power_item_w + 8.0 <= temp_x {
        draw_legend_item(
            cr,
            power_x,
            legend_y,
            power_rgba,
            theme.axis_text,
            power_label,
        );
    }
    draw_legend_item(cr, temp_x, legend_y, temp_rgba, theme.axis_text, temp_label);

    let (ar, ag, ab, aa) = theme.axis_text;
    cr.set_source_rgba(ar, ag, ab, aa);
    let tick_right = left - 6.0;
    draw_right_aligned_text(cr, tick_right, top + 8.5, &format!("{p_max:.0}W"));
    draw_right_aligned_text(cr, tick_right, top + plot_h - 1.0, &format!("{p_min:.0}W"));

    let t_max_label = format!("{t_max:.0}°C");
    let t_min_label = format!("{t_min:.0}°C");
    let right_x = (left + plot_w + 6.0).min(w - 38.0);
    cr.move_to(right_x, top + 8.5);
    let _ = cr.show_text(&t_max_label);
    cr.move_to(right_x, top + plot_h - 1.0);
    let _ = cr.show_text(&t_min_label);

    draw_time_axis(cr, left, plot_w, h, &theme);

    let power_pts = map_points(
        buffer.samples(),
        left,
        top,
        plot_w,
        plot_h,
        (p_min, p_max),
        |s| s.power_w,
    );
    let temp_pts = map_points(
        buffer.samples(),
        left,
        top,
        plot_w,
        plot_h,
        (t_min, t_max),
        |s| s.temp_c,
    );

    if power_pts.is_empty() && temp_pts.is_empty() {
        cr.set_source_rgba(ar, ag, ab, aa);
        cr.move_to(left + 10.0, top + plot_h * 0.5);
        let _ = cr.show_text("Collecting telemetry samples...");
        return;
    }

    let _ = cr.save();
    cr.rectangle(left, top, plot_w, plot_h);
    cr.clip();
    draw_series(
        cr,
        &power_pts,
        top,
        plot_h,
        SeriesStyle {
            rgba: power_rgba,
            top_alpha: 0.14,
            bottom_alpha: 0.01,
            line_width: 1.6,
            fill_area: true,
        },
    );

    draw_series(
        cr,
        &temp_pts,
        top,
        plot_h,
        SeriesStyle {
            rgba: temp_rgba,
            top_alpha: 0.0,
            bottom_alpha: 0.0,
            line_width: 1.4,
            fill_area: false,
        },
    );
    let _ = cr.restore();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_caps_at_max_samples_and_evicts_oldest() {
        let mut buf = ChartBuffer::new();
        for i in 0..80 {
            buf.push(i as f64, 40.0 + (i as f64) * 0.5);
        }
        assert_eq!(buf.samples().len(), MAX_SAMPLES);
        assert_eq!(buf.samples().front().unwrap().power_w, 20.0);
        assert_eq!(buf.samples().back().unwrap().power_w, 79.0);
    }

    #[test]
    fn bounds_handle_empty_single_and_flat_series_without_zero_span() {
        let empty = ChartBuffer::new();
        let (p_min, p_max) = empty.power_bounds();
        let (t_min, t_max) = empty.temp_bounds();
        let (c_min, c_max) = empty.clock_bounds();
        assert!(p_max > p_min);
        assert!(t_max > t_min);
        assert!(c_max > c_min);
        assert!(p_min >= 0.0);

        let mut single = ChartBuffer::new();
        single.push_full(0.0, 55.0, 3.2, 4.4);
        let (sp_min, sp_max) = single.power_bounds();
        let (st_min, st_max) = single.temp_bounds();
        let (sc_min, sc_max) = single.clock_bounds();
        assert!(sp_max > sp_min);
        assert!(sp_min >= 0.0);
        assert!(st_max > st_min);
        assert!(st_min < 55.0 && st_max > 55.0);
        assert!(sc_min < 3.2 && sc_max > 4.4);

        let mut flat = ChartBuffer::new();
        for _ in 0..10 {
            flat.push(45.0, 62.0);
        }
        let (fp_min, fp_max) = flat.power_bounds();
        let (ft_min, ft_max) = flat.temp_bounds();
        assert!(fp_max > fp_min);
        assert!(fp_min < 45.0 && fp_max > 45.0);
        assert!(ft_max > ft_min);
        assert!(ft_min < 62.0 && ft_max > 62.0);
    }

    #[test]
    fn bounds_expand_around_varying_series_and_ignore_non_finite() {
        let mut buf = ChartBuffer::new();
        buf.push_full(15.0, 42.0, 1.8, 3.1);
        buf.push_full(f64::NAN, f64::INFINITY, f64::NAN, f64::NAN);
        buf.push_full(95.0, 88.0, 4.1, 4.8);

        let (p_min, p_max) = buf.power_bounds();
        let (t_min, t_max) = buf.temp_bounds();
        let (c_min, c_max) = buf.clock_bounds();
        assert!(p_min.is_finite() && p_max.is_finite());
        assert!(t_min.is_finite() && t_max.is_finite());
        assert!(c_min.is_finite() && c_max.is_finite());
        assert!(p_min <= 15.0 && p_max >= 95.0);
        assert!(t_min <= 42.0 && t_max >= 88.0);
        assert!(c_min <= 1.8 && c_max >= 4.8);
    }

    #[test]
    fn draw_telemetry_chart_renders_headlessly_on_cairo_image_surface() {
        let surface =
            gtk4::cairo::ImageSurface::create(gtk4::cairo::Format::ARgb32, 640, 240).unwrap();
        let cr = gtk4::cairo::Context::new(&surface).unwrap();

        let empty = ChartBuffer::new();
        draw_telemetry_chart(&cr, 640, 240, &empty);
        draw_telemetry_chart(&cr, 0, 0, &empty);

        let mut single = ChartBuffer::new();
        single.push(35.0, 54.0);
        draw_telemetry_chart(&cr, 640, 240, &single);

        let mut buf = ChartBuffer::new();
        for i in 0..30 {
            buf.push(25.0 + (i as f64) * 1.5, 48.0 + (i as f64) * 0.8);
        }
        draw_telemetry_chart(&cr, 640, 240, &buf);
    }

    #[test]
    fn draw_single_metric_and_clock_charts_render_headlessly() {
        let surface =
            gtk4::cairo::ImageSurface::create(gtk4::cairo::Format::ARgb32, 520, 180).unwrap();
        let cr = gtk4::cairo::Context::new(&surface).unwrap();

        let mut buf = ChartBuffer::new();
        for i in 0..24 {
            buf.push_full(
                32.0 + (i as f64) * 1.4,
                46.0 + (i as f64) * 0.9,
                2.8 + (i as f64) * 0.05,
                3.6 + (i as f64) * 0.04,
            );
        }

        draw_single_metric_chart(
            &cr,
            520,
            180,
            &buf,
            buf.power_bounds(),
            |s| s.power_w,
            &SingleMetricChartConfig {
                rgb: (86.0 / 255.0, 182.0 / 255.0, 247.0 / 255.0),
                unit: "W",
                precision: 0,
                reference_line: Some((75.0, "PL1")),
            },
        );

        draw_single_metric_chart(
            &cr,
            520,
            180,
            &buf,
            buf.temp_bounds(),
            |s| s.temp_c,
            &SingleMetricChartConfig {
                rgb: (245.0 / 255.0, 158.0 / 255.0, 11.0 / 255.0),
                unit: "°C",
                precision: 0,
                reference_line: Some((100.0, "TjMax")),
            },
        );

        draw_clock_chart(&cr, 520, 180, &buf);
        draw_clock_chart(&cr, 0, 0, &ChartBuffer::new());
    }

    #[test]
    fn draw_themed_charts_render_in_dark_and_light_modes() {
        let surface =
            gtk4::cairo::ImageSurface::create(gtk4::cairo::Format::ARgb32, 520, 180).unwrap();
        let cr = gtk4::cairo::Context::new(&surface).unwrap();

        let mut buf = ChartBuffer::new();
        for i in 0..16 {
            buf.push_full(
                28.0 + (i as f64) * 1.2,
                48.0 + (i as f64) * 0.7,
                2.5 + (i as f64) * 0.04,
                3.4 + (i as f64) * 0.05,
            );
        }

        for is_dark in [true, false] {
            draw_single_metric_chart_themed(
                &cr,
                520,
                180,
                &buf,
                buf.power_bounds(),
                |s| s.power_w,
                &SingleMetricChartConfig {
                    rgb: (98.0 / 255.0, 160.0 / 255.0, 234.0 / 255.0),
                    unit: "W",
                    precision: 0,
                    reference_line: Some((55.0, "PL1")),
                },
                is_dark,
            );
            draw_clock_chart_themed(&cr, 520, 180, &buf, is_dark);
        }
    }

    #[test]
    fn clear_empties_samples_and_resets_bounds_to_defaults() {
        let mut buf = ChartBuffer::new();
        buf.push_full(45.0, 68.0, 3.2, 4.1);
        assert_eq!(buf.samples().len(), 1);
        buf.clear();
        assert!(buf.samples().is_empty());
        assert_eq!(buf.power_bounds(), (0.0, 100.0));
        assert_eq!(buf.temp_bounds(), (20.0, 100.0));
        assert_eq!(buf.clock_bounds(), (0.5, 5.0));
    }
}
