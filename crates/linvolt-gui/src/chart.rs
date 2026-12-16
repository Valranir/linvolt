//! Rolling 60-sample telemetry buffer and Cairo chart renderer.

use std::collections::VecDeque;

/// Maximum number of samples retained in [`ChartBuffer`].
pub const MAX_SAMPLES: usize = 60;

/// Single power and temperature telemetry point.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChartSample {
    pub power_w: f64,
    pub temp_c: f64,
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

    /// Appends a telemetry sample, evicting the oldest sample beyond [`MAX_SAMPLES`].
    pub fn push(&mut self, power_w: f64, temp_c: f64) {
        if self.samples.len() >= MAX_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(ChartSample { power_w, temp_c });
    }

    /// Returns the buffered samples in chronological order.
    pub fn samples(&self) -> &VecDeque<ChartSample> {
        &self.samples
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
        (span * 0.10).max(1e-3)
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

fn trace_smooth_line(cr: &gtk4::cairo::Context, pts: &[(f64, f64)]) {
    if pts.is_empty() {
        return;
    }
    cr.move_to(pts[0].0, pts[0].1);
    if pts.len() == 1 {
        return;
    }
    for pair in pts.windows(2) {
        let (x0, y0) = pair[0];
        let (x1, y1) = pair[1];
        let cx = (x0 + x1) * 0.5;
        cr.curve_to(cx, y0, cx, y1, x1, y1);
    }
}

/// Draws the rolling power (`#38BDF8`) and temperature (`#F97316`) chart using Cairo.
pub fn draw_telemetry_chart(
    cr: &gtk4::cairo::Context,
    width: i32,
    height: i32,
    buffer: &ChartBuffer,
) {
    if width <= 0 || height <= 0 {
        return;
    }

    let w = f64::from(width);
    let h = f64::from(height);

    // Card background (#1B2336)
    cr.set_source_rgb(27.0 / 255.0, 35.0 / 255.0, 54.0 / 255.0);
    let _ = cr.paint();

    let left = 52.0_f64.min(w * 0.2);
    let right = 52.0_f64.min(w * 0.2);
    let top = 16.0_f64.min(h * 0.15);
    let bottom = 22.0_f64.min(h * 0.2);
    let plot_w = (w - left - right).max(1.0);
    let plot_h = (h - top - bottom).max(1.0);

    // Subtle horizontal grid lines
    cr.set_source_rgba(248.0 / 255.0, 250.0 / 255.0, 252.0 / 255.0, 0.08);
    cr.set_line_width(1.0);
    for step in 0..=4 {
        let y = top + plot_h * (f64::from(step) / 4.0);
        cr.move_to(left, y);
        cr.line_to(left + plot_w, y);
        let _ = cr.stroke();
    }

    let (p_min, p_max) = buffer.power_bounds();
    let (t_min, t_max) = buffer.temp_bounds();

    cr.select_font_face(
        "monospace",
        gtk4::cairo::FontSlant::Normal,
        gtk4::cairo::FontWeight::Normal,
    );
    cr.set_font_size(10.5);

    // Power axis labels (left, #38BDF8)
    cr.set_source_rgba(56.0 / 255.0, 189.0 / 255.0, 248.0 / 255.0, 0.9);
    cr.move_to(6.0, top + 9.0);
    let _ = cr.show_text(&format!("{p_max:.0}W"));
    cr.move_to(6.0, top + plot_h);
    let _ = cr.show_text(&format!("{p_min:.0}W"));

    // Temp axis labels (right, #F97316)
    cr.set_source_rgba(249.0 / 255.0, 115.0 / 255.0, 22.0 / 255.0, 0.9);
    let t_max_label = format!("{t_max:.0}°C");
    let t_min_label = format!("{t_min:.0}°C");
    cr.move_to((left + plot_w + 6.0).min(w - 36.0), top + 9.0);
    let _ = cr.show_text(&t_max_label);
    cr.move_to((left + plot_w + 6.0).min(w - 36.0), top + plot_h);
    let _ = cr.show_text(&t_min_label);

    // Legend / footer hint (#94A3B8)
    cr.set_source_rgba(148.0 / 255.0, 163.0 / 255.0, 184.0 / 255.0, 0.85);
    cr.move_to(left, h - 6.0);
    let _ = cr.show_text("60s rolling window");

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
        cr.set_source_rgba(148.0 / 255.0, 163.0 / 255.0, 184.0 / 255.0, 0.7);
        cr.move_to(left + 8.0, top + plot_h * 0.5);
        let _ = cr.show_text("Collecting telemetry samples...");
        return;
    }

    // Translucent area fill + smooth line for Power (#38BDF8)
    if power_pts.len() >= 2 {
        let base_y = top + plot_h;
        trace_smooth_line(cr, &power_pts);
        let last = power_pts[power_pts.len() - 1];
        let first = power_pts[0];
        cr.line_to(last.0, base_y);
        cr.line_to(first.0, base_y);
        cr.close_path();
        cr.set_source_rgba(56.0 / 255.0, 189.0 / 255.0, 248.0 / 255.0, 0.16);
        let _ = cr.fill();

        trace_smooth_line(cr, &power_pts);
        cr.set_source_rgb(56.0 / 255.0, 189.0 / 255.0, 248.0 / 255.0);
        cr.set_line_width(2.0);
        let _ = cr.stroke();
    } else if let Some(&(x, y)) = power_pts.first() {
        cr.set_source_rgb(56.0 / 255.0, 189.0 / 255.0, 248.0 / 255.0);
        cr.arc(x, y, 3.0, 0.0, std::f64::consts::TAU);
        let _ = cr.fill();
    }

    // Smooth line for Temperature (#F97316)
    if temp_pts.len() >= 2 {
        trace_smooth_line(cr, &temp_pts);
        cr.set_source_rgb(249.0 / 255.0, 115.0 / 255.0, 22.0 / 255.0);
        cr.set_line_width(2.0);
        let _ = cr.stroke();
    } else if let Some(&(x, y)) = temp_pts.first() {
        cr.set_source_rgb(249.0 / 255.0, 115.0 / 255.0, 22.0 / 255.0);
        cr.arc(x, y, 3.0, 0.0, std::f64::consts::TAU);
        let _ = cr.fill();
    }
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
        assert!(p_max > p_min);
        assert!(t_max > t_min);
        assert!(p_min >= 0.0);

        let mut single = ChartBuffer::new();
        single.push(0.0, 55.0);
        let (sp_min, sp_max) = single.power_bounds();
        let (st_min, st_max) = single.temp_bounds();
        assert!(sp_max > sp_min);
        assert!(sp_min >= 0.0);
        assert!(st_max > st_min);
        assert!(st_min < 55.0 && st_max > 55.0);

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
        buf.push(15.0, 42.0);
        buf.push(f64::NAN, f64::INFINITY);
        buf.push(95.0, 88.0);

        let (p_min, p_max) = buf.power_bounds();
        let (t_min, t_max) = buf.temp_bounds();
        assert!(p_min.is_finite() && p_max.is_finite());
        assert!(t_min.is_finite() && t_max.is_finite());
        assert!(p_min <= 15.0 && p_max >= 95.0);
        assert!(t_min <= 42.0 && t_max >= 88.0);
    }

    #[test]
    fn draw_telemetry_chart_renders_headlessly_on_cairo_image_surface() {
        let surface =
            gtk4::cairo::ImageSurface::create(gtk4::cairo::Format::ARgb32, 640, 240).unwrap();
        let cr = gtk4::cairo::Context::new(&surface).unwrap();

        let empty = ChartBuffer::new();
        draw_telemetry_chart(&cr, 640, 240, &empty);
        draw_telemetry_chart(&cr, 0, 0, &empty);

        let mut buf = ChartBuffer::new();
        for i in 0..30 {
            buf.push(25.0 + (i as f64) * 1.5, 48.0 + (i as f64) * 0.8);
        }
        draw_telemetry_chart(&cr, 640, 240, &buf);
    }
}
