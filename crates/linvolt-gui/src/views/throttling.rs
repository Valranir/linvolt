//! Thermal throttling (`MSR 0x1FC`, `MSR 0x1A2`, `no_turbo`) and Hybrid-aware HWP view.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;
use linvolt_core::config::Profile;
use linvolt_core::hwp::{CoreDomain, DomainState, FreqBounds, HwpConfig, HwpState};
use linvolt_core::thermal::{ThermalConfig, MAX_PROCHOT_OFFSET_C};

use crate::client::GuiSnapshot;

const DEFAULT_TJMAX_C: u8 = 100;
const DEFAULT_HW_MIN_MHZ: u32 = 400;
const DEFAULT_HW_MAX_MHZ: u32 = 6000;

/// Formats the live effective thermal throttle temperature (`tjmax_c - offset_c`).
pub fn format_effective_tjmax(tjmax_c: u8, offset_c: u8) -> String {
    format!("Effective TjMax: {} °C", tjmax_c.saturating_sub(offset_c))
}

/// Normalizes requested frequency bounds so `min_mhz <= max_mhz` within `[hw_min, hw_max]`.
pub fn normalize_freq_bounds(min_mhz: u32, max_mhz: u32, hw_min: u32, hw_max: u32) -> FreqBounds {
    let lo = hw_min.min(hw_max);
    let hi = hw_min.max(hw_max);
    let min_clamped = min_mhz.clamp(lo, hi);
    let max_clamped = max_mhz.clamp(lo, hi);
    FreqBounds {
        min_mhz: min_clamped,
        max_mhz: max_clamped.max(min_clamped),
    }
}

/// Ensures `draft.thermal` is initialized from `snap.thermal` (or safe defaults) before mutation.
pub fn ensure_thermal_mut<'a>(draft: &'a mut Profile, snap: &GuiSnapshot) -> &'a mut ThermalConfig {
    let hw_bd = snap.thermal.as_ref().is_none_or(|t| t.bd_prochot_enabled);
    let hw_offset = snap
        .thermal
        .as_ref()
        .map_or(0, |t| t.prochot_offset_c)
        .min(MAX_PROCHOT_OFFSET_C);
    let hw_turbo = snap.thermal.as_ref().is_some_and(|t| t.turbo_disabled);

    let cfg = draft.thermal.get_or_insert(ThermalConfig {
        bd_prochot_enabled: Some(hw_bd),
        prochot_offset_c: Some(hw_offset),
        turbo_disabled: Some(hw_turbo),
    });
    if cfg.bd_prochot_enabled.is_none() {
        cfg.bd_prochot_enabled = Some(hw_bd);
    }
    if cfg.prochot_offset_c.is_none() {
        cfg.prochot_offset_c = Some(hw_offset);
    }
    if cfg.turbo_disabled.is_none() {
        cfg.turbo_disabled = Some(hw_turbo);
    }
    cfg
}

fn domain_bounds_from_state(hwp: &HwpState, target: CoreDomain) -> Option<FreqBounds> {
    let domain = find_domain(hwp, target)?;
    Some(normalize_freq_bounds(
        domain.scaling_min_mhz,
        domain.scaling_max_mhz,
        domain.hw_min_mhz,
        domain.hw_max_mhz,
    ))
}

fn find_domain(hwp: &HwpState, target: CoreDomain) -> Option<&DomainState> {
    hwp.domains.iter().find(|d| d.domain == target).or_else(|| {
        if target == CoreDomain::Unified {
            hwp.domains.first()
        } else {
            None
        }
    })
}

/// Ensures `draft.hwp` is initialized from `snap.hwp` before mutation.
pub fn ensure_hwp_mut<'a>(draft: &'a mut Profile, snap: &GuiSnapshot) -> &'a mut HwpConfig {
    let hw = snap.hwp.as_ref();
    let hw_epp = hw
        .and_then(|h| h.domains.first())
        .and_then(|d| d.epp.clone());

    let cfg = draft.hwp.get_or_insert_with(|| HwpConfig {
        epp: hw_epp.clone(),
        p_core_freq: hw
            .filter(|h| h.is_hybrid)
            .and_then(|h| domain_bounds_from_state(h, CoreDomain::PCore)),
        e_core_freq: hw
            .filter(|h| h.is_hybrid)
            .and_then(|h| domain_bounds_from_state(h, CoreDomain::ECore)),
        global_freq: hw
            .filter(|h| !h.is_hybrid)
            .and_then(|h| domain_bounds_from_state(h, CoreDomain::Unified)),
    });

    if cfg.epp.is_none() {
        cfg.epp = hw_epp;
    }
    if let Some(hwp_state) = hw {
        if hwp_state.is_hybrid {
            if cfg.p_core_freq.is_none() {
                cfg.p_core_freq = domain_bounds_from_state(hwp_state, CoreDomain::PCore);
            }
            if cfg.e_core_freq.is_none() {
                cfg.e_core_freq = domain_bounds_from_state(hwp_state, CoreDomain::ECore);
            }
        } else if cfg.global_freq.is_none() {
            cfg.global_freq = domain_bounds_from_state(hwp_state, CoreDomain::Unified);
        }
    }
    cfg
}

#[derive(Clone)]
struct FreqSpinPair {
    group: adw::PreferencesGroup,
    min_row: adw::SpinRow,
    max_row: adw::SpinRow,
    hw_bounds: Rc<Cell<(u32, u32)>>,
}

/// Interactive Throttling & Hybrid-Aware HWP view backed by `WindowController`'s `draft_profile`.
#[derive(Clone)]
pub struct ThrottlingView {
    root: gtk4::ScrolledWindow,
    draft_profile: Rc<RefCell<Profile>>,
    on_draft_changed: Rc<dyn Fn()>,
    last_snapshot: Rc<RefCell<Option<GuiSnapshot>>>,
    last_tjmax_c: Rc<Cell<u8>>,
    updating: Rc<Cell<bool>>,
    note_banner: adw::Banner,
    bd_prochot_row: adw::SwitchRow,
    prochot_row: adw::ActionRow,
    prochot_scale: gtk4::Scale,
    prochot_spin: gtk4::SpinButton,
    turbo_row: adw::SwitchRow,
    epp_model: gtk4::StringList,
    epp_row: adw::ComboRow,
    p_core_pair: FreqSpinPair,
    e_core_pair: FreqSpinPair,
    global_pair: FreqSpinPair,
}

impl ThrottlingView {
    /// Builds the Throttling & HWP view bound to `draft_profile`.
    pub fn new(draft_profile: Rc<RefCell<Profile>>, on_draft_changed: impl Fn() + 'static) -> Self {
        let on_draft_changed: Rc<dyn Fn()> = Rc::new(on_draft_changed);
        let last_snapshot = Rc::new(RefCell::new(None));
        let last_tjmax_c = Rc::new(Cell::new(DEFAULT_TJMAX_C));
        let updating = Rc::new(Cell::new(false));

        let note_banner = adw::Banner::builder()
            .title("Thermal or HWP telemetry unavailable")
            .revealed(false)
            .build();

        let container = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(18)
            .margin_top(24)
            .margin_bottom(24)
            .margin_start(24)
            .margin_end(24)
            .build();

        // 1. Thermal & Throttling group
        let thermal_group = adw::PreferencesGroup::builder()
            .title("Thermal &amp; Throttling")
            .description("PROCHOT assertions, thermal target offset, and Intel Turbo Boost.")
            .build();

        let bd_prochot_row = adw::SwitchRow::builder()
            .title("BD PROCHOT")
            .subtitle("Allow external motherboard signals to trigger CPU throttling (MSR 0x1FC)")
            .title_lines(1)
            .subtitle_lines(1)
            .active(true)
            .build();

        let prochot_row = adw::ActionRow::builder()
            .title("PROCHOT Offset (°C)")
            .subtitle(format_effective_tjmax(DEFAULT_TJMAX_C, 0))
            .title_lines(1)
            .subtitle_lines(1)
            .build();

        let max_offset = f64::from(MAX_PROCHOT_OFFSET_C);
        let scale_adj = gtk4::Adjustment::new(0.0, 0.0, max_offset, 1.0, 5.0, 0.0);
        let prochot_scale = gtk4::Scale::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .adjustment(&scale_adj)
            .draw_value(false)
            .digits(0)
            .width_request(150)
            .valign(gtk4::Align::Center)
            .build();

        let spin_adj = gtk4::Adjustment::new(0.0, 0.0, max_offset, 1.0, 5.0, 0.0);
        let prochot_spin = gtk4::SpinButton::builder()
            .adjustment(&spin_adj)
            .climb_rate(1.0)
            .digits(0)
            .width_chars(4)
            .numeric(true)
            .valign(gtk4::Align::Center)
            .css_classes(["numeric"])
            .build();

        let prochot_controls = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(10)
            .valign(gtk4::Align::Center)
            .build();
        prochot_controls.append(&prochot_scale);
        prochot_controls.append(&prochot_spin);
        prochot_row.add_suffix(&prochot_controls);

        let turbo_row = adw::SwitchRow::builder()
            .title("Disable Turbo Boost")
            .subtitle("Cap CPU clocks at base frequency (intel_pstate/no_turbo)")
            .title_lines(1)
            .subtitle_lines(1)
            .active(false)
            .build();

        thermal_group.add(&bd_prochot_row);
        thermal_group.add(&prochot_row);
        thermal_group.add(&turbo_row);
        container.append(&thermal_group);

        // 2. Speed Shift (HWP EPP) group
        let epp_group = adw::PreferencesGroup::builder()
            .title("Speed Shift (HWP EPP)")
            .description(
                "Balance energy efficiency versus boost responsiveness across CPU domains.",
            )
            .build();

        let epp_model = gtk4::StringList::new(&[]);
        let epp_row = adw::ComboRow::builder()
            .title("Energy Performance Preference")
            .subtitle("Hardware P-states preference hint (energy_performance_preference)")
            .title_lines(1)
            .subtitle_lines(1)
            .model(&epp_model)
            .build();
        epp_group.add(&epp_row);
        container.append(&epp_group);

        // 3. Hybrid-aware Frequency Bounds groups
        let p_core_pair = build_freq_group(
            "P-Core Frequency",
            "Performance core minimum and maximum clock bounds (MHz).",
            "P-Core",
        );
        let e_core_pair = build_freq_group(
            "E-Core Frequency",
            "Efficiency core minimum and maximum clock bounds (MHz).",
            "E-Core",
        );
        let global_pair = build_freq_group(
            "CPU Frequency",
            "Unified processor minimum and maximum clock bounds (MHz).",
            "CPU",
        );
        global_pair.group.set_visible(false);

        container.append(&p_core_pair.group);
        container.append(&e_core_pair.group);
        container.append(&global_pair.group);

        let clamp = adw::Clamp::builder()
            .maximum_size(1040)
            .tightening_threshold(680)
            .child(&container)
            .build();

        let outer_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(0)
            .build();
        outer_box.append(&note_banner);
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
            last_snapshot,
            last_tjmax_c,
            updating,
            note_banner,
            bd_prochot_row,
            prochot_row,
            prochot_scale,
            prochot_spin,
            turbo_row,
            epp_model,
            epp_row,
            p_core_pair,
            e_core_pair,
            global_pair,
        };
        view.connect_signals();
        view
    }

    fn connect_signals(&self) {
        // BD PROCHOT switch
        {
            let updating = Rc::clone(&self.updating);
            let draft = Rc::clone(&self.draft_profile);
            let on_changed = Rc::clone(&self.on_draft_changed);
            let last_snap = Rc::clone(&self.last_snapshot);
            self.bd_prochot_row.connect_active_notify(move |sw| {
                if updating.get() {
                    return;
                }
                let mut changed = false;
                if let Some(ref snap) = *last_snap.borrow() {
                    let mut guard = draft.borrow_mut();
                    let thermal = ensure_thermal_mut(&mut guard, snap);
                    thermal.bd_prochot_enabled = Some(sw.is_active());
                    changed = true;
                }
                if changed {
                    on_changed();
                }
            });
        }

        // Disable Turbo switch
        {
            let updating = Rc::clone(&self.updating);
            let draft = Rc::clone(&self.draft_profile);
            let on_changed = Rc::clone(&self.on_draft_changed);
            let last_snap = Rc::clone(&self.last_snapshot);
            self.turbo_row.connect_active_notify(move |sw| {
                if updating.get() {
                    return;
                }
                let mut changed = false;
                if let Some(ref snap) = *last_snap.borrow() {
                    let mut guard = draft.borrow_mut();
                    let thermal = ensure_thermal_mut(&mut guard, snap);
                    thermal.turbo_disabled = Some(sw.is_active());
                    changed = true;
                }
                if changed {
                    on_changed();
                }
            });
        }

        // PROCHOT Offset scale <-> spin bidirectional sync
        {
            let updating = Rc::clone(&self.updating);
            let draft = Rc::clone(&self.draft_profile);
            let on_changed = Rc::clone(&self.on_draft_changed);
            let last_snap = Rc::clone(&self.last_snapshot);
            let last_tjmax = Rc::clone(&self.last_tjmax_c);
            let row = self.prochot_row.clone();
            let spin = self.prochot_spin.clone();
            self.prochot_scale.connect_value_changed(move |scale| {
                if updating.get() {
                    return;
                }
                updating.set(true);
                let offset =
                    (scale.value().round() as i64).clamp(0, i64::from(MAX_PROCHOT_OFFSET_C)) as u8;
                scale.set_value(f64::from(offset));
                spin.set_value(f64::from(offset));
                row.set_subtitle(&format_effective_tjmax(last_tjmax.get(), offset));
                let mut changed = false;
                if let Some(ref snap) = *last_snap.borrow() {
                    let mut guard = draft.borrow_mut();
                    let thermal = ensure_thermal_mut(&mut guard, snap);
                    thermal.prochot_offset_c = Some(offset);
                    changed = true;
                }
                updating.set(false);
                if changed {
                    on_changed();
                }
            });
        }
        {
            let updating = Rc::clone(&self.updating);
            let draft = Rc::clone(&self.draft_profile);
            let on_changed = Rc::clone(&self.on_draft_changed);
            let last_snap = Rc::clone(&self.last_snapshot);
            let last_tjmax = Rc::clone(&self.last_tjmax_c);
            let row = self.prochot_row.clone();
            let scale = self.prochot_scale.clone();
            self.prochot_spin.connect_value_changed(move |spin| {
                if updating.get() {
                    return;
                }
                updating.set(true);
                let offset =
                    (spin.value().round() as i64).clamp(0, i64::from(MAX_PROCHOT_OFFSET_C)) as u8;
                spin.set_value(f64::from(offset));
                scale.set_value(f64::from(offset));
                row.set_subtitle(&format_effective_tjmax(last_tjmax.get(), offset));
                let mut changed = false;
                if let Some(ref snap) = *last_snap.borrow() {
                    let mut guard = draft.borrow_mut();
                    let thermal = ensure_thermal_mut(&mut guard, snap);
                    thermal.prochot_offset_c = Some(offset);
                    changed = true;
                }
                updating.set(false);
                if changed {
                    on_changed();
                }
            });
        }

        // HWP EPP ComboRow
        {
            let updating = Rc::clone(&self.updating);
            let draft = Rc::clone(&self.draft_profile);
            let on_changed = Rc::clone(&self.on_draft_changed);
            let last_snap = Rc::clone(&self.last_snapshot);
            let model = self.epp_model.clone();
            self.epp_row.connect_selected_notify(move |combo| {
                if updating.get() {
                    return;
                }
                let idx = combo.selected();
                let Some(selected) = model.string(idx) else {
                    return;
                };
                let mut changed = false;
                if let Some(ref snap) = *last_snap.borrow() {
                    let mut guard = draft.borrow_mut();
                    let hwp = ensure_hwp_mut(&mut guard, snap);
                    hwp.epp = Some(selected.to_string());
                    changed = true;
                }
                if changed {
                    on_changed();
                }
            });
        }

        // Frequency bounds spin pairs
        self.connect_freq_pair(&self.p_core_pair, CoreDomain::PCore);
        self.connect_freq_pair(&self.e_core_pair, CoreDomain::ECore);
        self.connect_freq_pair(&self.global_pair, CoreDomain::Unified);
    }

    fn connect_freq_pair(&self, pair: &FreqSpinPair, domain: CoreDomain) {
        {
            let updating = Rc::clone(&self.updating);
            let draft = Rc::clone(&self.draft_profile);
            let on_changed = Rc::clone(&self.on_draft_changed);
            let last_snap = Rc::clone(&self.last_snapshot);
            let min_row = pair.min_row.clone();
            let max_row = pair.max_row.clone();
            let hw_bounds = Rc::clone(&pair.hw_bounds);
            pair.min_row.connect_value_notify(move |row| {
                if updating.get() {
                    return;
                }
                updating.set(true);
                let (hw_min, hw_max) = hw_bounds.get();
                let req_min = row.value().round().max(0.0) as u32;
                let cur_max = max_row.value().round().max(0.0) as u32;
                let normalized = normalize_freq_bounds(req_min, cur_max, hw_min, hw_max);
                min_row.set_value(f64::from(normalized.min_mhz));
                max_row.set_value(f64::from(normalized.max_mhz));
                let mut changed = false;
                if let Some(ref snap) = *last_snap.borrow() {
                    let mut guard = draft.borrow_mut();
                    let hwp = ensure_hwp_mut(&mut guard, snap);
                    set_domain_freq(hwp, domain, normalized);
                    changed = true;
                }
                updating.set(false);
                if changed {
                    on_changed();
                }
            });
        }

        {
            let updating = Rc::clone(&self.updating);
            let draft = Rc::clone(&self.draft_profile);
            let on_changed = Rc::clone(&self.on_draft_changed);
            let last_snap = Rc::clone(&self.last_snapshot);
            let min_row = pair.min_row.clone();
            let max_row = pair.max_row.clone();
            let hw_bounds = Rc::clone(&pair.hw_bounds);
            pair.max_row.connect_value_notify(move |row| {
                if updating.get() {
                    return;
                }
                updating.set(true);
                let (hw_min, hw_max) = hw_bounds.get();
                let lo = hw_min.min(hw_max);
                let hi = hw_min.max(hw_max);
                let cur_min = min_row.value().round().max(0.0) as u32;
                let req_max = (row.value().round().max(0.0) as u32).clamp(lo, hi);
                let normalized =
                    normalize_freq_bounds(cur_min.min(req_max), req_max, hw_min, hw_max);
                min_row.set_value(f64::from(normalized.min_mhz));
                max_row.set_value(f64::from(normalized.max_mhz));
                let mut changed = false;
                if let Some(ref snap) = *last_snap.borrow() {
                    let mut guard = draft.borrow_mut();
                    let hwp = ensure_hwp_mut(&mut guard, snap);
                    set_domain_freq(hwp, domain, normalized);
                    changed = true;
                }
                updating.set(false);
                if changed {
                    on_changed();
                }
            });
        }
    }

    /// Returns the root widget for embedding inside the navigation stack.
    pub fn widget(&self) -> &gtk4::ScrolledWindow {
        &self.root
    }

    /// Synchronizes all throttling and HWP widgets from `profile` and `snap`.
    pub fn sync_from_draft(&self, profile: &Profile, snap: &GuiSnapshot) {
        *self.last_snapshot.borrow_mut() = Some(snap.clone());
        self.updating.set(true);

        // Thermal controls
        let tjmax_c = snap.thermal.as_ref().map_or(DEFAULT_TJMAX_C, |t| t.tjmax_c);
        self.last_tjmax_c.set(tjmax_c);

        let bd_prochot = profile
            .thermal
            .as_ref()
            .and_then(|t| t.bd_prochot_enabled)
            .or_else(|| snap.thermal.as_ref().map(|t| t.bd_prochot_enabled))
            .unwrap_or(true);
        let offset_c = profile
            .thermal
            .as_ref()
            .and_then(|t| t.prochot_offset_c)
            .or_else(|| snap.thermal.as_ref().map(|t| t.prochot_offset_c))
            .unwrap_or(0)
            .min(MAX_PROCHOT_OFFSET_C);
        let turbo_disabled = profile
            .thermal
            .as_ref()
            .and_then(|t| t.turbo_disabled)
            .or_else(|| snap.thermal.as_ref().map(|t| t.turbo_disabled))
            .unwrap_or(false);

        self.bd_prochot_row.set_active(bd_prochot);
        self.prochot_scale.set_value(f64::from(offset_c));
        self.prochot_spin.set_value(f64::from(offset_c));
        self.prochot_row
            .set_subtitle(&format_effective_tjmax(tjmax_c, offset_c));
        self.turbo_row.set_active(turbo_disabled);

        // HWP EPP options and selection
        let active_epp = profile
            .hwp
            .as_ref()
            .and_then(|h| h.epp.clone())
            .or_else(|| {
                snap.hwp
                    .as_ref()
                    .and_then(|h| h.domains.first())
                    .and_then(|d| d.epp.clone())
            });
        self.sync_epp_model(snap.hwp.as_ref(), active_epp.as_deref());

        // Hybrid-aware frequency bounds
        self.sync_frequency_domains(profile.hwp.as_ref(), snap.hwp.as_ref(), true);

        self.updating.set(false);
    }

    /// Updates hardware topology visibility, TjMax subtitle, availability banner, and sensitivity from `snap`.
    pub fn update(&self, snap: &GuiSnapshot) {
        *self.last_snapshot.borrow_mut() = Some(snap.clone());

        let tjmax_c = snap.thermal.as_ref().map_or(DEFAULT_TJMAX_C, |t| t.tjmax_c);
        self.last_tjmax_c.set(tjmax_c);
        let current_offset = (self.prochot_spin.value().round() as i64)
            .clamp(0, i64::from(MAX_PROCHOT_OFFSET_C)) as u8;
        self.prochot_row
            .set_subtitle(&format_effective_tjmax(tjmax_c, current_offset));

        self.updating.set(true);
        if self.epp_model.n_items() == 0 {
            let draft_epp = self
                .draft_profile
                .borrow()
                .hwp
                .as_ref()
                .and_then(|h| h.epp.clone());
            self.sync_epp_model(snap.hwp.as_ref(), draft_epp.as_deref());
        }
        let draft_hwp = self.draft_profile.borrow().hwp.clone();
        self.sync_frequency_domains(draft_hwp.as_ref(), snap.hwp.as_ref(), false);
        self.updating.set(false);

        match (snap.thermal.is_some(), snap.hwp.is_some()) {
            (true, true) => self.note_banner.set_revealed(false),
            (false, false) => {
                self.note_banner
                    .set_title("Thermal MSR and cpufreq HWP controls unavailable");
                self.note_banner.set_revealed(true);
            }
            (false, true) => {
                self.note_banner.set_title(
                    "Thermal MSR controls unavailable (read-only or restricted MSR access)",
                );
                self.note_banner.set_revealed(true);
            }
            (true, false) => {
                self.note_banner
                    .set_title("HWP cpufreq controls unavailable on this system");
                self.note_banner.set_revealed(true);
            }
        }

        let thermal_editable = !snap.safe_mode && snap.thermal.is_some();
        for w in [
            self.bd_prochot_row.upcast_ref::<gtk4::Widget>(),
            self.prochot_scale.upcast_ref(),
            self.prochot_spin.upcast_ref(),
            self.turbo_row.upcast_ref(),
        ] {
            w.set_sensitive(thermal_editable);
        }

        let hwp_editable = !snap.safe_mode && snap.hwp.is_some();
        for w in [
            self.epp_row.upcast_ref::<gtk4::Widget>(),
            self.p_core_pair.min_row.upcast_ref(),
            self.p_core_pair.max_row.upcast_ref(),
            self.e_core_pair.min_row.upcast_ref(),
            self.e_core_pair.max_row.upcast_ref(),
            self.global_pair.min_row.upcast_ref(),
            self.global_pair.max_row.upcast_ref(),
        ] {
            w.set_sensitive(hwp_editable);
        }
    }

    fn sync_epp_model(&self, hwp: Option<&HwpState>, active_epp: Option<&str>) {
        let mut options: Vec<String> = hwp
            .and_then(|h| h.domains.first())
            .map(|d| d.available_epp.clone())
            .unwrap_or_default();

        if let Some(active) = active_epp.map(str::trim).filter(|s| !s.is_empty()) {
            if !options.iter().any(|opt| opt == active) {
                options.push(active.to_string());
            }
        }

        let mut current = Vec::with_capacity(self.epp_model.n_items() as usize);
        for idx in 0..self.epp_model.n_items() {
            if let Some(s) = self.epp_model.string(idx) {
                current.push(s.to_string());
            }
        }
        if current != options {
            let refs: Vec<&str> = options.iter().map(String::as_str).collect();
            self.epp_model.splice(0, self.epp_model.n_items(), &refs);
        }

        if let Some(active) = active_epp.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(pos) = options.iter().position(|opt| opt == active) {
                if self.epp_row.selected() != pos as u32 {
                    self.epp_row.set_selected(pos as u32);
                }
            }
        }
    }

    fn sync_frequency_domains(
        &self,
        draft_hwp: Option<&HwpConfig>,
        hw_hwp: Option<&HwpState>,
        sync_values: bool,
    ) {
        let is_hybrid = hw_hwp.is_some_and(|h| h.is_hybrid);
        self.p_core_pair.group.set_visible(is_hybrid);
        self.e_core_pair.group.set_visible(is_hybrid);
        self.global_pair.group.set_visible(!is_hybrid);

        if let Some(hw) = hw_hwp {
            if is_hybrid {
                if let Some(p_dom) = find_domain(hw, CoreDomain::PCore) {
                    sync_pair_from_domain(
                        &self.p_core_pair,
                        p_dom,
                        draft_hwp.and_then(|c| c.p_core_freq),
                        sync_values,
                    );
                }
                if let Some(e_dom) = find_domain(hw, CoreDomain::ECore) {
                    sync_pair_from_domain(
                        &self.e_core_pair,
                        e_dom,
                        draft_hwp.and_then(|c| c.e_core_freq),
                        sync_values,
                    );
                }
            } else if let Some(u_dom) = find_domain(hw, CoreDomain::Unified) {
                sync_pair_from_domain(
                    &self.global_pair,
                    u_dom,
                    draft_hwp.and_then(|c| c.global_freq),
                    sync_values,
                );
            }
        }
    }
}

fn sync_pair_from_domain(
    pair: &FreqSpinPair,
    domain: &DomainState,
    configured: Option<FreqBounds>,
    sync_values: bool,
) {
    let hw_min = domain.hw_min_mhz.min(domain.hw_max_mhz);
    let hw_max = domain.hw_min_mhz.max(domain.hw_max_mhz);
    pair.hw_bounds.set((hw_min, hw_max));

    let range_text = format!("Hardware range: {hw_min} – {hw_max} MHz");
    pair.min_row.set_subtitle(&range_text);
    pair.max_row.set_subtitle(&range_text);

    pair.min_row.adjustment().set_lower(f64::from(hw_min));
    pair.min_row.adjustment().set_upper(f64::from(hw_max));
    pair.max_row.adjustment().set_lower(f64::from(hw_min));
    pair.max_row.adjustment().set_upper(f64::from(hw_max));

    if sync_values {
        let bounds = match configured {
            Some(b) => normalize_freq_bounds(b.min_mhz, b.max_mhz, hw_min, hw_max),
            None => normalize_freq_bounds(
                domain.scaling_min_mhz,
                domain.scaling_max_mhz,
                hw_min,
                hw_max,
            ),
        };
        pair.min_row.set_value(f64::from(bounds.min_mhz));
        pair.max_row.set_value(f64::from(bounds.max_mhz));
    }
}

fn set_domain_freq(hwp: &mut HwpConfig, domain: CoreDomain, bounds: FreqBounds) {
    match domain {
        CoreDomain::PCore => hwp.p_core_freq = Some(bounds),
        CoreDomain::ECore => hwp.e_core_freq = Some(bounds),
        CoreDomain::Unified => hwp.global_freq = Some(bounds),
    }
}

fn build_freq_group(title: &str, description: &str, prefix: &str) -> FreqSpinPair {
    let group = adw::PreferencesGroup::builder()
        .title(title)
        .description(description)
        .build();

    let min_adj = gtk4::Adjustment::new(
        f64::from(DEFAULT_HW_MIN_MHZ),
        f64::from(DEFAULT_HW_MIN_MHZ),
        f64::from(DEFAULT_HW_MAX_MHZ),
        100.0,
        200.0,
        0.0,
    );
    let min_row = adw::SpinRow::new(Some(&min_adj), 100.0, 0);
    min_row.set_title(&format!("{prefix} Minimum Frequency (MHz)"));
    min_row.set_subtitle("Hardware range: -- MHz");
    min_row.set_title_lines(1);
    min_row.set_subtitle_lines(1);
    min_row.set_numeric(true);

    let max_adj = gtk4::Adjustment::new(
        f64::from(DEFAULT_HW_MAX_MHZ),
        f64::from(DEFAULT_HW_MIN_MHZ),
        f64::from(DEFAULT_HW_MAX_MHZ),
        100.0,
        200.0,
        0.0,
    );
    let max_row = adw::SpinRow::new(Some(&max_adj), 100.0, 0);
    max_row.set_title(&format!("{prefix} Maximum Frequency (MHz)"));
    max_row.set_subtitle("Hardware range: -- MHz");
    max_row.set_title_lines(1);
    max_row.set_subtitle_lines(1);
    max_row.set_numeric(true);

    group.add(&min_row);
    group.add(&max_row);

    FreqSpinPair {
        group,
        min_row,
        max_row,
        hw_bounds: Rc::new(Cell::new((DEFAULT_HW_MIN_MHZ, DEFAULT_HW_MAX_MHZ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{GuiClient, MockGuiClient};
    use linvolt_core::thermal::ThermalState;

    #[test]
    fn format_effective_tjmax_subtracts_offset_without_underflow() {
        assert_eq!(format_effective_tjmax(100, 0), "Effective TjMax: 100 °C");
        assert_eq!(format_effective_tjmax(100, 15), "Effective TjMax: 85 °C");
        assert_eq!(format_effective_tjmax(100, 63), "Effective TjMax: 37 °C");
        assert_eq!(format_effective_tjmax(50, 63), "Effective TjMax: 0 °C");
    }

    #[test]
    fn normalize_freq_bounds_clamps_to_hw_and_orders_min_max() {
        assert_eq!(
            normalize_freq_bounds(1200, 3800, 800, 4600),
            FreqBounds {
                min_mhz: 1200,
                max_mhz: 3800,
            }
        );
        assert_eq!(
            normalize_freq_bounds(400, 5200, 800, 4600),
            FreqBounds {
                min_mhz: 800,
                max_mhz: 4600,
            }
        );
        assert_eq!(
            normalize_freq_bounds(3600, 2800, 800, 4600),
            FreqBounds {
                min_mhz: 3600,
                max_mhz: 3600,
            }
        );
        assert_eq!(
            normalize_freq_bounds(5000, 200, 800, 4600),
            FreqBounds {
                min_mhz: 4600,
                max_mhz: 4600,
            }
        );
    }

    #[test]
    fn ensure_thermal_mut_hydrates_from_snapshot_and_preserves_existing() {
        let client = MockGuiClient::new();
        let mut snap = client.fetch_snapshot().unwrap();
        snap.thermal = Some(ThermalState {
            bd_prochot_enabled: false,
            tjmax_c: 100,
            prochot_offset_c: 12,
            turbo_disabled: true,
        });

        let mut profile = Profile::default();
        let thermal = ensure_thermal_mut(&mut profile, &snap);
        assert_eq!(thermal.bd_prochot_enabled, Some(false));
        assert_eq!(thermal.prochot_offset_c, Some(12));
        assert_eq!(thermal.turbo_disabled, Some(true));

        let mut partial = Profile {
            thermal: Some(ThermalConfig {
                bd_prochot_enabled: Some(true),
                prochot_offset_c: None,
                turbo_disabled: None,
            }),
            ..Profile::default()
        };
        let thermal2 = ensure_thermal_mut(&mut partial, &snap);
        assert_eq!(thermal2.bd_prochot_enabled, Some(true));
        assert_eq!(thermal2.prochot_offset_c, Some(12));
        assert_eq!(thermal2.turbo_disabled, Some(true));
    }

    #[test]
    fn ensure_hwp_mut_hydrates_hybrid_and_uniform_domains() {
        let client = MockGuiClient::new();
        let hybrid_snap = client.fetch_snapshot().unwrap();
        assert!(hybrid_snap.hwp.as_ref().unwrap().is_hybrid);

        let mut hybrid_profile = Profile::default();
        let hwp = ensure_hwp_mut(&mut hybrid_profile, &hybrid_snap);
        assert_eq!(hwp.epp.as_deref(), Some("balance_performance"));
        assert!(hwp.p_core_freq.is_some());
        assert!(hwp.e_core_freq.is_some());
        assert!(hwp.global_freq.is_none());

        let mut uniform_snap = hybrid_snap;
        uniform_snap.hwp = Some(HwpState {
            is_hybrid: false,
            domains: vec![DomainState {
                domain: CoreDomain::Unified,
                policies: vec![0, 1, 2, 3],
                hw_min_mhz: 800,
                hw_max_mhz: 4200,
                scaling_min_mhz: 1000,
                scaling_max_mhz: 4000,
                epp: Some("performance".to_string()),
                available_epp: vec!["performance".to_string(), "power".to_string()],
            }],
        });

        let mut uniform_profile = Profile::default();
        let hwp_u = ensure_hwp_mut(&mut uniform_profile, &uniform_snap);
        assert_eq!(hwp_u.epp.as_deref(), Some("performance"));
        assert_eq!(
            hwp_u.global_freq,
            Some(FreqBounds {
                min_mhz: 1000,
                max_mhz: 4000,
            })
        );
        assert!(hwp_u.p_core_freq.is_none());
        assert!(hwp_u.e_core_freq.is_none());
    }
}
