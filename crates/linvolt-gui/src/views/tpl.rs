//! TPL Power Limit (`MSR 0x610`), Clamp, `intel-rapl-mmio` sync, and Hardware Lock view.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;
use linvolt_core::config::Profile;
use linvolt_core::tpl::{PowerLimit, TplConfig, TplState, MAX_POWER_WATTS, MIN_POWER_WATTS};

use crate::client::GuiSnapshot;

const MIN_TAU_SECS: f64 = 0.001;
const MAX_TAU_SECS: f64 = 128.0;

/// Detects firmware EC clamping where `intel-rapl-mmio` is lower than `MSR 0x610` by more than `0.5 W`.
pub fn detect_mmio_mismatch(msr_w: f64, mmio_w: Option<f64>) -> Option<String> {
    let mmio = mmio_w?;
    if !msr_w.is_finite() || !mmio.is_finite() {
        return None;
    }
    let delta = msr_w - mmio;
    if delta > 0.5 {
        Some(format!(
            "EC clamped MMIO to {mmio:.1} W ({delta:.1} W below MSR {msr_w:.1} W)"
        ))
    } else {
        None
    }
}

/// Returns `true` when both limits are finite and `pl2_watts` is configured lower than `pl1_watts`.
pub fn has_pl2_below_pl1_warning(pl1_watts: f64, pl2_watts: f64) -> bool {
    pl1_watts.is_finite() && pl2_watts.is_finite() && pl2_watts < pl1_watts
}

/// Formats an MSR vs MMIO comparison summary string.
pub fn format_msr_vs_mmio(msr_w: Option<f64>, mmio_w: Option<f64>) -> String {
    let msr_str = match msr_w {
        Some(w) if w.is_finite() => format!("{w:.1} W"),
        _ => "N/A".to_string(),
    };
    let mmio_str = match mmio_w {
        Some(w) if w.is_finite() => format!("{w:.1} W"),
        _ => "N/A".to_string(),
    };
    format!("MSR: {msr_str}  |  MMIO: {mmio_str}")
}

fn default_pl1() -> PowerLimit {
    PowerLimit {
        watts: 45.0,
        tau_secs: 28.0,
        enabled: true,
        clamped: true,
    }
}

fn default_pl2() -> PowerLimit {
    PowerLimit {
        watts: 90.0,
        tau_secs: 0.00244,
        enabled: true,
        clamped: false,
    }
}

fn clamp_power_limit_from_hw(limit: &PowerLimit) -> PowerLimit {
    PowerLimit {
        watts: if limit.watts.is_finite() {
            limit.watts.clamp(MIN_POWER_WATTS, MAX_POWER_WATTS)
        } else {
            MIN_POWER_WATTS
        },
        tau_secs: if limit.tau_secs.is_finite() {
            limit.tau_secs.clamp(MIN_TAU_SECS, MAX_TAU_SECS)
        } else {
            1.0
        },
        enabled: limit.enabled,
        clamped: limit.clamped,
    }
}

/// Ensures `profile.tpl` (and its `pl1`/`pl2` entries) are populated from `fallback` before mutation.
pub fn ensure_tpl_mut<'a>(
    profile: &'a mut Profile,
    fallback: Option<&TplState>,
) -> &'a mut TplConfig {
    let cfg = profile.tpl.get_or_insert_with(|| match fallback {
        Some(hw) => TplConfig {
            pl1: Some(clamp_power_limit_from_hw(&hw.pl1)),
            pl2: Some(clamp_power_limit_from_hw(&hw.pl2)),
            sync_mmio: linvolt_core::tpl::mmio_matches_msr(hw),
            allow_lock: false,
        },
        None => TplConfig {
            pl1: Some(default_pl1()),
            pl2: Some(default_pl2()),
            sync_mmio: false,
            allow_lock: false,
        },
    });
    if cfg.pl1.is_none() {
        cfg.pl1 = Some(
            fallback
                .map(|hw| clamp_power_limit_from_hw(&hw.pl1))
                .unwrap_or_else(default_pl1),
        );
    }
    if cfg.pl2.is_none() {
        cfg.pl2 = Some(
            fallback
                .map(|hw| clamp_power_limit_from_hw(&hw.pl2))
                .unwrap_or_else(default_pl2),
        );
    }
    cfg
}

fn resolve_display_tpl(profile: &Profile, fallback: Option<&TplState>) -> TplConfig {
    let base_pl1 = fallback
        .map(|hw| clamp_power_limit_from_hw(&hw.pl1))
        .unwrap_or_else(default_pl1);
    let base_pl2 = fallback
        .map(|hw| clamp_power_limit_from_hw(&hw.pl2))
        .unwrap_or_else(default_pl2);
    let base_sync = fallback.is_some_and(linvolt_core::tpl::mmio_matches_msr);

    match &profile.tpl {
        Some(cfg) => TplConfig {
            pl1: Some(cfg.pl1.clone().unwrap_or(base_pl1)),
            pl2: Some(cfg.pl2.clone().unwrap_or(base_pl2)),
            sync_mmio: cfg.sync_mmio,
            allow_lock: cfg.allow_lock,
        },
        None => TplConfig {
            pl1: Some(base_pl1),
            pl2: Some(base_pl2),
            sync_mmio: base_sync,
            allow_lock: false,
        },
    }
}

fn set_compare_badge(badge: &gtk4::Label, css_class: &str, text: &str) {
    for cls in ["badge-latched", "badge-clear"] {
        badge.remove_css_class(cls);
    }
    badge.add_css_class(css_class);
    badge.set_text(text);
}

fn update_compare_row(
    row: &adw::ActionRow,
    badge: &gtk4::Label,
    msr_w: Option<f64>,
    mmio_w: Option<f64>,
) {
    let summary = format_msr_vs_mmio(msr_w, mmio_w);
    if let Some(msr) = msr_w {
        if let Some(mismatch_msg) = detect_mmio_mismatch(msr, mmio_w) {
            row.set_subtitle(&format!("{summary}  ·  EC limit lower"));
            row.set_tooltip_text(Some(&mismatch_msg));
            row.add_css_class("warning");
            set_compare_badge(badge, "badge-latched", "EC Clamped");
            return;
        }
        row.set_subtitle(&summary);
        row.set_tooltip_text(None);
        row.remove_css_class("warning");
        if mmio_w.is_some() {
            set_compare_badge(badge, "badge-clear", "Synced");
        } else {
            set_compare_badge(badge, "badge-clear", "MSR Only");
        }
    } else {
        row.set_subtitle(&summary);
        row.set_tooltip_text(None);
        row.remove_css_class("warning");
        set_compare_badge(badge, "badge-clear", "N/A");
    }
}

/// Interactive TPL Power Limit, Clamp, MMIO Sync, and Hardware Lock view.
#[derive(Clone)]
pub struct TplView {
    root: gtk4::ScrolledWindow,
    draft_profile: Rc<RefCell<Profile>>,
    on_draft_changed: Rc<dyn Fn()>,
    last_hw_tpl: Rc<RefCell<Option<TplState>>>,
    updating: Rc<Cell<bool>>,
    locked_banner: adw::Banner,
    pl_order_banner: adw::Banner,
    pl1_enabled: adw::SwitchRow,
    pl1_watts: adw::SpinRow,
    pl1_tau: adw::SpinRow,
    pl1_clamped: adw::SwitchRow,
    pl2_enabled: adw::SwitchRow,
    pl2_watts: adw::SpinRow,
    pl2_tau: adw::SpinRow,
    pl2_clamped: adw::SwitchRow,
    sync_mmio: adw::SwitchRow,
    pl1_compare_row: adw::ActionRow,
    pl1_compare_badge: gtk4::Label,
    pl2_compare_row: adw::ActionRow,
    pl2_compare_badge: gtk4::Label,
    allow_lock_row: adw::SwitchRow,
}

impl TplView {
    /// Builds the TPL Power Limit & MMIO view bound to `draft_profile`.
    pub fn new(draft_profile: Rc<RefCell<Profile>>, on_draft_changed: impl Fn() + 'static) -> Self {
        let on_draft_changed: Rc<dyn Fn()> = Rc::new(on_draft_changed);
        let last_hw_tpl = Rc::new(RefCell::new(None));
        let updating = Rc::new(Cell::new(false));

        let locked_banner = adw::Banner::builder()
            .title("MSR 0x610 is hardware-locked until reboot — power limits cannot be modified")
            .revealed(false)
            .build();
        locked_banner.add_css_class("error");

        let pl_order_banner = adw::Banner::builder()
            .title("PL2 short-burst limit is lower than PL1 sustained limit")
            .revealed(false)
            .build();
        pl_order_banner.add_css_class("banner-warning");

        let container = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(18)
            .margin_top(24)
            .margin_bottom(24)
            .margin_start(24)
            .margin_end(24)
            .build();

        // 1. Power Limit 1 (PL1 — Sustained)
        let pl1_group = adw::PreferencesGroup::builder()
            .title("Power Limit 1 (PL1 — Sustained)")
            .description("Long-term package power budget enforced over averaging window τ.")
            .build();

        let pl1_enabled = adw::SwitchRow::builder()
            .title("Enable PL1")
            .subtitle("Enforce sustained package power limit")
            .title_lines(1)
            .subtitle_lines(1)
            .active(true)
            .build();
        let pl1_watts = build_watts_spin_row(
            "PL1 Power Limit (W)",
            "Sustained package power cap (5.0 – 300.0 W)",
            45.0,
        );
        let pl1_tau = build_tau_spin_row(
            "PL1 Time Window (τ)",
            "Sustained averaging window in seconds (0.001 – 128.0 s)",
            28.0,
            0.5,
        );
        let pl1_clamped = adw::SwitchRow::builder()
            .title("Clamp PL1")
            .subtitle("Allow clocks below nominal base frequency to stay within PL1")
            .title_lines(1)
            .subtitle_lines(1)
            .active(true)
            .build();

        pl1_group.add(&pl1_enabled);
        pl1_group.add(&pl1_watts);
        pl1_group.add(&pl1_tau);
        pl1_group.add(&pl1_clamped);
        container.append(&pl1_group);

        // 2. Power Limit 2 (PL2 — Short Burst)
        let pl2_group = adw::PreferencesGroup::builder()
            .title("Power Limit 2 (PL2 — Short Burst)")
            .description("Short-duration turbo boost power cap.")
            .build();

        let pl2_enabled = adw::SwitchRow::builder()
            .title("Enable PL2")
            .subtitle("Enforce short-term turbo burst power limit")
            .title_lines(1)
            .subtitle_lines(1)
            .active(true)
            .build();
        let pl2_watts = build_watts_spin_row(
            "PL2 Power Limit (W)",
            "Short-burst turbo power cap (5.0 – 300.0 W)",
            90.0,
        );
        let pl2_tau = build_tau_spin_row(
            "PL2 Time Window (τ)",
            "Short-burst averaging window in seconds (0.001 – 128.0 s)",
            0.002,
            0.01,
        );
        let pl2_clamped = adw::SwitchRow::builder()
            .title("Clamp PL2")
            .subtitle("Allow turbo clamping below base clock to stay within PL2")
            .title_lines(1)
            .subtitle_lines(1)
            .active(false)
            .build();

        pl2_group.add(&pl2_enabled);
        pl2_group.add(&pl2_watts);
        pl2_group.add(&pl2_tau);
        pl2_group.add(&pl2_clamped);
        container.append(&pl2_group);

        // 3. MMIO & Firmware Sync
        let mmio_group = adw::PreferencesGroup::builder()
            .title("MMIO &amp; Firmware Sync")
            .description(
                "Compare MSR 0x610 against intel-rapl-mmio and manage hardware lock bit 63.",
            )
            .build();

        let sync_mmio = adw::SwitchRow::builder()
            .title("Sync MMIO (intel-rapl-mmio)")
            .subtitle("Mirror PL1 and PL2 limits to MMIO powercap sysfs alongside MSR 0x610")
            .title_lines(1)
            .subtitle_lines(1)
            .active(true)
            .build();

        let pl1_compare_badge = gtk4::Label::builder()
            .label("N/A")
            .valign(gtk4::Align::Center)
            .css_classes(["badge-clear"])
            .build();
        let pl1_compare_row = adw::ActionRow::builder()
            .title("PL1 MSR vs MMIO")
            .subtitle("MSR: N/A  |  MMIO: N/A")
            .title_lines(1)
            .subtitle_lines(1)
            .build();
        pl1_compare_row.add_suffix(&pl1_compare_badge);

        let pl2_compare_badge = gtk4::Label::builder()
            .label("N/A")
            .valign(gtk4::Align::Center)
            .css_classes(["badge-clear"])
            .build();
        let pl2_compare_row = adw::ActionRow::builder()
            .title("PL2 MSR vs MMIO")
            .subtitle("MSR: N/A  |  MMIO: N/A")
            .title_lines(1)
            .subtitle_lines(1)
            .build();
        pl2_compare_row.add_suffix(&pl2_compare_badge);

        let allow_lock_row = adw::SwitchRow::builder()
            .title("Hardware Lock (MSR 0x610 Bit 63)")
            .subtitle("Lock power limits until next reboot (irreversible in software)")
            .title_lines(1)
            .subtitle_lines(1)
            .active(false)
            .build();

        mmio_group.add(&sync_mmio);
        mmio_group.add(&pl1_compare_row);
        mmio_group.add(&pl2_compare_row);
        mmio_group.add(&allow_lock_row);
        container.append(&mmio_group);

        let clamp = adw::Clamp::builder()
            .maximum_size(1040)
            .tightening_threshold(680)
            .child(&container)
            .build();

        let outer_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(0)
            .build();
        outer_box.append(&locked_banner);
        outer_box.append(&pl_order_banner);
        outer_box.append(&clamp);

        let root = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vexpand(true)
            .hexpand(true)
            .child(&outer_box)
            .build();

        let view = Self {
            root,
            draft_profile,
            on_draft_changed,
            last_hw_tpl,
            updating,
            locked_banner,
            pl_order_banner,
            pl1_enabled,
            pl1_watts,
            pl1_tau,
            pl1_clamped,
            pl2_enabled,
            pl2_watts,
            pl2_tau,
            pl2_clamped,
            sync_mmio,
            pl1_compare_row,
            pl1_compare_badge,
            pl2_compare_row,
            pl2_compare_badge,
            allow_lock_row,
        };
        view.connect_signals();
        view
    }

    fn update_pl_order_banner(&self) {
        self.pl_order_banner.set_revealed(has_pl2_below_pl1_warning(
            self.pl1_watts.value(),
            self.pl2_watts.value(),
        ));
    }

    fn connect_signals(&self) {
        self.connect_pl_switch(&self.pl1_enabled, true, true);
        self.connect_pl_switch(&self.pl1_clamped, true, false);
        self.connect_pl_switch(&self.pl2_enabled, false, true);
        self.connect_pl_switch(&self.pl2_clamped, false, false);

        self.connect_pl_spin(&self.pl1_watts, true, true);
        self.connect_pl_spin(&self.pl1_tau, true, false);
        self.connect_pl_spin(&self.pl2_watts, false, true);
        self.connect_pl_spin(&self.pl2_tau, false, false);

        // Sync MMIO switch
        {
            let updating = Rc::clone(&self.updating);
            let draft = Rc::clone(&self.draft_profile);
            let on_changed = Rc::clone(&self.on_draft_changed);
            let hw = Rc::clone(&self.last_hw_tpl);
            self.sync_mmio.connect_active_notify(move |sw| {
                if updating.get() {
                    return;
                }
                {
                    let mut guard = draft.borrow_mut();
                    let hw_ref = hw.borrow();
                    let tpl = ensure_tpl_mut(&mut guard, hw_ref.as_ref());
                    tpl.sync_mmio = sw.is_active();
                }
                on_changed();
            });
        }

        // Hardware Lock (MSR 0x610 Bit 63) gated by AlertDialog confirmation
        {
            let updating = Rc::clone(&self.updating);
            let draft = Rc::clone(&self.draft_profile);
            let on_changed = Rc::clone(&self.on_draft_changed);
            let hw = Rc::clone(&self.last_hw_tpl);
            self.allow_lock_row.connect_active_notify(move |sw| {
                if updating.get() {
                    return;
                }
                if !sw.is_active() {
                    if let Some(tpl) = draft.borrow_mut().tpl.as_mut() {
                        tpl.allow_lock = false;
                    }
                    on_changed();
                    return;
                }

                let dialog = adw::AlertDialog::new(
                    Some("Enable Hardware Lock (MSR 0x610 Bit 63)?"),
                    Some(
                        "Locking MSR 0x610 persists until the system reboots and cannot be undone in software. Subsequent power limit edits will fail until reboot.",
                    ),
                );
                dialog.add_response("cancel", "Cancel");
                dialog.add_response("lock", "Enable Lock");
                dialog.set_response_appearance("lock", adw::ResponseAppearance::Destructive);
                dialog.set_default_response(Some("cancel"));
                dialog.set_close_response("cancel");

                let updating_cb = Rc::clone(&updating);
                let draft_cb = Rc::clone(&draft);
                let on_changed_cb = Rc::clone(&on_changed);
                let hw_cb = Rc::clone(&hw);
                let sw_cb = sw.clone();
                dialog.connect_response(None, move |_, response| {
                    if response == "lock" {
                        {
                            let mut guard = draft_cb.borrow_mut();
                            let hw_ref = hw_cb.borrow();
                            let tpl = ensure_tpl_mut(&mut guard, hw_ref.as_ref());
                            tpl.allow_lock = true;
                        }
                    } else {
                        updating_cb.set(true);
                        sw_cb.set_active(false);
                        updating_cb.set(false);
                        if let Some(tpl) = draft_cb.borrow_mut().tpl.as_mut() {
                            tpl.allow_lock = false;
                        }
                    }
                    on_changed_cb();
                });

                dialog.present(Some(sw));
            });
        }
    }

    fn connect_pl_switch(&self, sw: &adw::SwitchRow, is_pl1: bool, is_enabled_field: bool) {
        let updating = Rc::clone(&self.updating);
        let draft = Rc::clone(&self.draft_profile);
        let on_changed = Rc::clone(&self.on_draft_changed);
        let hw = Rc::clone(&self.last_hw_tpl);
        sw.connect_active_notify(move |row| {
            if updating.get() {
                return;
            }
            {
                let mut guard = draft.borrow_mut();
                let hw_ref = hw.borrow();
                let tpl = ensure_tpl_mut(&mut guard, hw_ref.as_ref());
                let target = if is_pl1 {
                    tpl.pl1.as_mut()
                } else {
                    tpl.pl2.as_mut()
                };
                if let Some(limit) = target {
                    if is_enabled_field {
                        limit.enabled = row.is_active();
                    } else {
                        limit.clamped = row.is_active();
                    }
                }
            }
            on_changed();
        });
    }

    fn connect_pl_spin(&self, spin: &adw::SpinRow, is_pl1: bool, is_watts_field: bool) {
        let updating = Rc::clone(&self.updating);
        let draft = Rc::clone(&self.draft_profile);
        let on_changed = Rc::clone(&self.on_draft_changed);
        let hw = Rc::clone(&self.last_hw_tpl);
        let view = self.clone();
        spin.connect_value_notify(move |row| {
            if updating.get() {
                return;
            }
            let val = if is_watts_field {
                row.value().clamp(MIN_POWER_WATTS, MAX_POWER_WATTS)
            } else {
                row.value().clamp(MIN_TAU_SECS, MAX_TAU_SECS)
            };
            {
                let mut guard = draft.borrow_mut();
                let hw_ref = hw.borrow();
                let tpl = ensure_tpl_mut(&mut guard, hw_ref.as_ref());
                let target = if is_pl1 {
                    tpl.pl1.as_mut()
                } else {
                    tpl.pl2.as_mut()
                };
                if let Some(limit) = target {
                    if is_watts_field {
                        limit.watts = val;
                    } else {
                        limit.tau_secs = val;
                    }
                }
            }
            if is_watts_field {
                view.update_pl_order_banner();
            }
            on_changed();
        });
    }

    /// Returns the root widget for embedding inside the navigation stack.
    pub fn widget(&self) -> &gtk4::ScrolledWindow {
        &self.root
    }

    /// Synchronizes all TPL widgets from `profile` (falling back to `fallback` when `profile.tpl` is `None`).
    pub fn sync_from_draft(&self, profile: &Profile, fallback: Option<&TplState>) {
        self.updating.set(true);
        let resolved = resolve_display_tpl(profile, fallback);

        if let Some(ref pl1) = resolved.pl1 {
            self.pl1_enabled.set_active(pl1.enabled);
            self.pl1_watts
                .set_value(pl1.watts.clamp(MIN_POWER_WATTS, MAX_POWER_WATTS));
            self.pl1_tau
                .set_value(pl1.tau_secs.clamp(MIN_TAU_SECS, MAX_TAU_SECS));
            self.pl1_clamped.set_active(pl1.clamped);
        }
        if let Some(ref pl2) = resolved.pl2 {
            self.pl2_enabled.set_active(pl2.enabled);
            self.pl2_watts
                .set_value(pl2.watts.clamp(MIN_POWER_WATTS, MAX_POWER_WATTS));
            self.pl2_tau
                .set_value(pl2.tau_secs.clamp(MIN_TAU_SECS, MAX_TAU_SECS));
            self.pl2_clamped.set_active(pl2.clamped);
        }

        self.sync_mmio.set_active(resolved.sync_mmio);
        self.allow_lock_row.set_active(resolved.allow_lock);
        self.update_pl_order_banner();
        self.updating.set(false);
    }

    /// Updates live MSR vs MMIO comparison rows, hardware lock status, and sensitivity from `snap`.
    pub fn update(&self, snap: &GuiSnapshot) {
        *self.last_hw_tpl.borrow_mut() = snap.tpl.clone();

        let hw_locked = snap.tpl.as_ref().is_some_and(|t| t.locked);
        self.locked_banner.set_revealed(hw_locked);

        let editable = !snap.safe_mode && !hw_locked && snap.tpl.is_some();
        for w in [
            self.pl1_enabled.upcast_ref::<gtk4::Widget>(),
            self.pl1_watts.upcast_ref(),
            self.pl1_tau.upcast_ref(),
            self.pl1_clamped.upcast_ref(),
            self.pl2_enabled.upcast_ref(),
            self.pl2_watts.upcast_ref(),
            self.pl2_tau.upcast_ref(),
            self.pl2_clamped.upcast_ref(),
            self.sync_mmio.upcast_ref(),
            self.allow_lock_row.upcast_ref(),
        ] {
            w.set_sensitive(editable);
        }

        match &snap.tpl {
            Some(tpl) => {
                update_compare_row(
                    &self.pl1_compare_row,
                    &self.pl1_compare_badge,
                    Some(tpl.pl1.watts),
                    tpl.mmio_pl1_w,
                );
                update_compare_row(
                    &self.pl2_compare_row,
                    &self.pl2_compare_badge,
                    Some(tpl.pl2.watts),
                    tpl.mmio_pl2_w,
                );
            }
            None => {
                update_compare_row(&self.pl1_compare_row, &self.pl1_compare_badge, None, None);
                update_compare_row(&self.pl2_compare_row, &self.pl2_compare_badge, None, None);
            }
        }
    }
}

fn build_watts_spin_row(title: &str, subtitle: &str, initial: f64) -> adw::SpinRow {
    let adj = gtk4::Adjustment::new(initial, MIN_POWER_WATTS, MAX_POWER_WATTS, 1.0, 5.0, 0.0);
    let row = adw::SpinRow::new(Some(&adj), 1.0, 1);
    row.set_title(title);
    row.set_subtitle(subtitle);
    row.set_title_lines(1);
    row.set_subtitle_lines(1);
    row.set_numeric(true);
    row
}

fn build_tau_spin_row(
    title: &str,
    subtitle: &str,
    initial: f64,
    step_increment: f64,
) -> adw::SpinRow {
    let page_increment = (step_increment * 10.0).max(0.1);
    let adj = gtk4::Adjustment::new(
        initial,
        MIN_TAU_SECS,
        MAX_TAU_SECS,
        step_increment,
        page_increment,
        0.0,
    );
    let row = adw::SpinRow::new(Some(&adj), step_increment, 3);
    row.set_title(title);
    row.set_subtitle(subtitle);
    row.set_title_lines(1);
    row.set_subtitle_lines(1);
    row.set_numeric(true);
    row
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_mmio_mismatch_flags_ec_clamping_above_threshold() {
        assert_eq!(detect_mmio_mismatch(75.0, None), None);
        assert_eq!(detect_mmio_mismatch(75.0, Some(75.0)), None);
        assert_eq!(detect_mmio_mismatch(75.0, Some(74.6)), None);
        assert_eq!(detect_mmio_mismatch(75.0, Some(90.0)), None);
        assert_eq!(detect_mmio_mismatch(f64::NAN, Some(45.0)), None);
        assert_eq!(detect_mmio_mismatch(75.0, Some(f64::NAN)), None);

        let msg = detect_mmio_mismatch(75.0, Some(45.0)).expect("mismatch expected");
        assert!(msg.contains("45.0"), "unexpected msg: {msg}");
        assert!(msg.contains("75.0"), "unexpected msg: {msg}");
    }

    #[test]
    fn has_pl2_below_pl1_warning_checks_valid_ordering() {
        assert!(!has_pl2_below_pl1_warning(45.0, 90.0));
        assert!(!has_pl2_below_pl1_warning(45.0, 45.0));
        assert!(has_pl2_below_pl1_warning(75.0, 60.0));
        assert!(!has_pl2_below_pl1_warning(f64::NAN, 45.0));
        assert!(!has_pl2_below_pl1_warning(45.0, f64::INFINITY));
    }

    #[test]
    fn format_msr_vs_mmio_handles_present_and_missing_values() {
        assert_eq!(
            format_msr_vs_mmio(Some(75.0), Some(75.0)),
            "MSR: 75.0 W  |  MMIO: 75.0 W"
        );
        assert_eq!(
            format_msr_vs_mmio(Some(75.0), None),
            "MSR: 75.0 W  |  MMIO: N/A"
        );
        assert_eq!(format_msr_vs_mmio(None, None), "MSR: N/A  |  MMIO: N/A");
    }

    #[test]
    fn ensure_tpl_mut_hydrates_from_hardware_fallback_and_defaults_lock_false() {
        let mut profile = Profile::default();
        let hw = TplState {
            pl1: PowerLimit {
                watts: 55.0,
                tau_secs: 28.0,
                enabled: true,
                clamped: true,
            },
            pl2: PowerLimit {
                watts: 115.0,
                tau_secs: 0.00244,
                enabled: true,
                clamped: false,
            },
            locked: false,
            mmio_pl1_w: Some(55.0),
            mmio_pl2_w: Some(115.0),
        };

        let tpl = ensure_tpl_mut(&mut profile, Some(&hw));
        assert_eq!(tpl.pl1.as_ref().unwrap().watts, 55.0);
        assert_eq!(tpl.pl2.as_ref().unwrap().watts, 115.0);
        assert!(tpl.sync_mmio);
        assert!(!tpl.allow_lock);

        let mut mismatched_profile = Profile::default();
        let hw_mismatch = TplState {
            pl1: PowerLimit {
                watts: 95.0,
                tau_secs: 56.0,
                enabled: true,
                clamped: true,
            },
            ..hw
        };
        let tpl_mismatch = ensure_tpl_mut(&mut mismatched_profile, Some(&hw_mismatch));
        assert!(!tpl_mismatch.sync_mmio);
    }

    #[test]
    fn ensure_tpl_mut_clamps_out_of_range_hardware_watts() {
        let mut profile = Profile::default();
        let hw = TplState {
            pl1: PowerLimit {
                watts: 1.5,
                tau_secs: 28.0,
                enabled: true,
                clamped: true,
            },
            pl2: PowerLimit {
                watts: 500.0,
                tau_secs: 0.00244,
                enabled: true,
                clamped: false,
            },
            locked: false,
            mmio_pl1_w: None,
            mmio_pl2_w: None,
        };

        let tpl = ensure_tpl_mut(&mut profile, Some(&hw));
        assert_eq!(tpl.pl1.as_ref().unwrap().watts, MIN_POWER_WATTS);
        assert_eq!(tpl.pl2.as_ref().unwrap().watts, MAX_POWER_WATTS);
    }
}
