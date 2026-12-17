//! FIVR Voltage Offset view (`MSR 0x150`) with per-plane sliders, Core/Cache linking, and BIOS lock detection.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;
use linvolt_core::config::Profile;
use linvolt_core::fivr::{VoltagePlane, MAX_OFFSET_MV, MIN_OFFSET_MV};

use crate::client::GuiSnapshot;

/// Clamps a FIVR voltage offset in millivolts strictly to `[MIN_OFFSET_MV, MAX_OFFSET_MV]`.
pub fn clamp_fivr_mv(mv: f64) -> f64 {
    if !mv.is_finite() {
        return MAX_OFFSET_MV;
    }
    let clamped = mv.clamp(MIN_OFFSET_MV, MAX_OFFSET_MV);
    if clamped == 0.0 {
        0.0
    } else {
        clamped
    }
}

/// Applies `mv` (clamped) to `plane` in `draft`, mirroring onto Core/Cache when `linked` is `true`.
pub fn apply_linked_plane_offset(draft: &mut Profile, plane: VoltagePlane, mv: f64, linked: bool) {
    let clamped = clamp_fivr_mv(mv);
    draft.fivr.insert(plane, clamped);
    if linked {
        match plane {
            VoltagePlane::Core => {
                draft.fivr.insert(VoltagePlane::Cache, clamped);
            }
            VoltagePlane::Cache => {
                draft.fivr.insert(VoltagePlane::Core, clamped);
            }
            _ => {}
        }
    }
}

/// Formats a FIVR plane live readback in millivolts (`"N/A"` when unavailable or non-finite).
pub fn format_fivr_readback(readback_mv: Option<f64>) -> String {
    match readback_mv {
        Some(mv) if mv.is_finite() => format!("{mv:.1} mV"),
        _ => "N/A".to_string(),
    }
}

/// Returns `true` when `plane` is reported BIOS-locked or readback remained near `0.0 mV` despite an undervolt request.
pub fn is_plane_bios_locked(
    snap: &GuiSnapshot,
    plane: VoltagePlane,
    readback_mv: Option<f64>,
) -> bool {
    if snap.fivr_locked_planes.contains(&plane) {
        return true;
    }
    if !snap.dirty {
        let requested = snap
            .config
            .profiles
            .get(&snap.active_profile)
            .and_then(|p| p.fivr.get(&plane).copied())
            .unwrap_or(0.0);
        if requested <= -2.0 {
            if let Some(actual) = readback_mv {
                return actual.abs() < 0.5;
            }
        }
    }
    false
}

fn plane_subtitle(plane: VoltagePlane) -> &'static str {
    match plane {
        VoltagePlane::Core => "Plane 0 — IA Core voltage domain",
        VoltagePlane::Gpu => "Plane 1 — Integrated Graphics (GT)",
        VoltagePlane::Cache => "Plane 2 — Ring / LLC Cache",
        VoltagePlane::Uncore => "Plane 3 — System Agent / Uncore",
        VoltagePlane::AnalogIo => "Plane 4 — Analog I/O",
    }
}

#[derive(Clone)]
struct FivrPlaneRow {
    plane: VoltagePlane,
    scale: gtk4::Scale,
    spin: gtk4::SpinButton,
    readback_label: gtk4::Label,
    locked_badge: gtk4::Label,
}

/// Interactive FIVR voltage offset view backed by `WindowController`'s shared `draft_profile`.
#[derive(Clone)]
pub struct FivrView {
    root: gtk4::ScrolledWindow,
    draft_profile: Rc<RefCell<Profile>>,
    on_draft_changed: Rc<dyn Fn()>,
    updating: Rc<Cell<bool>>,
    note_banner: adw::Banner,
    link_switch: adw::SwitchRow,
    planes: Vec<FivrPlaneRow>,
}

impl FivrView {
    /// Builds the FIVR Voltage Offset view bound to `draft_profile`.
    pub fn new(draft_profile: Rc<RefCell<Profile>>, on_draft_changed: impl Fn() + 'static) -> Self {
        let on_draft_changed: Rc<dyn Fn()> = Rc::new(on_draft_changed);
        let updating = Rc::new(Cell::new(false));

        let note_banner = adw::Banner::builder()
            .title("FIVR voltage telemetry unavailable")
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

        // 1. Voltage Coupling group (Link Core & Cache)
        let coupling_group = adw::PreferencesGroup::builder()
            .title("Voltage Coupling")
            .description("Keep Core and Ring/LLC Cache voltage offsets synchronized.")
            .build();

        let link_switch = adw::SwitchRow::builder()
            .title("Link Core &amp; Cache")
            .subtitle("Mirror Core offset changes onto Cache (and vice versa)")
            .title_lines(1)
            .subtitle_lines(1)
            .active(true)
            .build();
        coupling_group.add(&link_switch);
        container.append(&coupling_group);

        // 2. Per-plane FIVR Offsets group
        let planes_group = adw::PreferencesGroup::builder()
            .title("FIVR Voltage Offsets (MSR 0x150)")
            .description(
                "Strict no-overvolt policy: all plane offsets are clamped to -250.0 mV .. 0.0 mV.",
            )
            .build();

        let readback_group = gtk4::SizeGroup::new(gtk4::SizeGroupMode::Horizontal);
        let scale_group = gtk4::SizeGroup::new(gtk4::SizeGroupMode::Horizontal);
        let spin_group = gtk4::SizeGroup::new(gtk4::SizeGroupMode::Horizontal);

        let mut planes = Vec::with_capacity(VoltagePlane::ALL.len());
        for plane in VoltagePlane::ALL {
            let row = adw::ActionRow::builder()
                .title(plane.to_string())
                .subtitle(plane_subtitle(plane))
                .title_lines(1)
                .subtitle_lines(1)
                .build();

            let locked_badge = gtk4::Label::builder()
                .label("BIOS Locked")
                .valign(gtk4::Align::Center)
                .visible(false)
                .css_classes(["bios-locked-badge"])
                .build();

            let readback_label = gtk4::Label::builder()
                .label("0.0 mV")
                .valign(gtk4::Align::Center)
                .xalign(1.0)
                .width_chars(9)
                .tooltip_text("Live hardware readback from MSR 0x150")
                .css_classes(["numeric", "dim-label"])
                .build();

            let scale_adj =
                gtk4::Adjustment::new(0.0, MIN_OFFSET_MV, MAX_OFFSET_MV, 1.0, 10.0, 0.0);
            let scale = gtk4::Scale::builder()
                .orientation(gtk4::Orientation::Horizontal)
                .adjustment(&scale_adj)
                .draw_value(false)
                .digits(1)
                .round_digits(1)
                .width_request(150)
                .valign(gtk4::Align::Center)
                .build();

            let spin_adj = gtk4::Adjustment::new(0.0, MIN_OFFSET_MV, MAX_OFFSET_MV, 1.0, 10.0, 0.0);
            let spin = gtk4::SpinButton::builder()
                .adjustment(&spin_adj)
                .climb_rate(1.0)
                .digits(1)
                .width_chars(6)
                .numeric(true)
                .valign(gtk4::Align::Center)
                .css_classes(["numeric"])
                .build();

            readback_group.add_widget(&readback_label);
            scale_group.add_widget(&scale);
            spin_group.add_widget(&spin);

            let controls_box = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Horizontal)
                .spacing(10)
                .valign(gtk4::Align::Center)
                .build();
            controls_box.append(&locked_badge);
            controls_box.append(&readback_label);
            controls_box.append(&scale);
            controls_box.append(&spin);
            row.add_suffix(&controls_box);

            planes_group.add(&row);
            planes.push(FivrPlaneRow {
                plane,
                scale,
                spin,
                readback_label,
                locked_badge,
            });
        }
        container.append(&planes_group);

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
            updating,
            note_banner,
            link_switch,
            planes,
        };
        view.connect_signals();
        view
    }

    fn connect_signals(&self) {
        let core_widgets = self
            .planes
            .iter()
            .find(|p| p.plane == VoltagePlane::Core)
            .cloned();
        let cache_widgets = self
            .planes
            .iter()
            .find(|p| p.plane == VoltagePlane::Cache)
            .cloned();

        // Link Core & Cache switch: when toggled ON, mirror Core onto Cache immediately.
        {
            let updating = Rc::clone(&self.updating);
            let draft = Rc::clone(&self.draft_profile);
            let on_changed = Rc::clone(&self.on_draft_changed);
            let cache = cache_widgets.clone();
            let core = core_widgets.clone();
            self.link_switch.connect_active_notify(move |sw| {
                if updating.get() || !sw.is_active() {
                    return;
                }
                updating.set(true);
                let core_mv = {
                    let guard = draft.borrow();
                    clamp_fivr_mv(guard.fivr.get(&VoltagePlane::Core).copied().unwrap_or(0.0))
                };
                if let Some(ref core_row) = core {
                    core_row.scale.set_value(core_mv);
                    core_row.spin.set_value(core_mv);
                }
                apply_linked_plane_offset(
                    &mut draft.borrow_mut(),
                    VoltagePlane::Core,
                    core_mv,
                    true,
                );
                if let Some(ref cache_row) = cache {
                    cache_row.scale.set_value(core_mv);
                    cache_row.spin.set_value(core_mv);
                }
                updating.set(false);
                on_changed();
            });
        }

        // Bidirectional scale <-> spin synchronization per plane with loop guard.
        for row in &self.planes {
            let plane = row.plane;
            let partner = match plane {
                VoltagePlane::Core => cache_widgets.clone(),
                VoltagePlane::Cache => core_widgets.clone(),
                _ => None,
            };

            {
                let updating = Rc::clone(&self.updating);
                let draft = Rc::clone(&self.draft_profile);
                let on_changed = Rc::clone(&self.on_draft_changed);
                let link_sw = self.link_switch.clone();
                let spin = row.spin.clone();
                let partner_ref = partner.clone();
                row.scale.connect_value_changed(move |scale| {
                    if updating.get() {
                        return;
                    }
                    updating.set(true);
                    let mv = clamp_fivr_mv(scale.value());
                    if (scale.value() - mv).abs() > 1e-6 {
                        scale.set_value(mv);
                    }
                    spin.set_value(mv);

                    let linked = link_sw.is_active();
                    apply_linked_plane_offset(&mut draft.borrow_mut(), plane, mv, linked);
                    if linked {
                        if let Some(ref p) = partner_ref {
                            p.scale.set_value(mv);
                            p.spin.set_value(mv);
                        }
                    }
                    updating.set(false);
                    on_changed();
                });
            }

            {
                let updating = Rc::clone(&self.updating);
                let draft = Rc::clone(&self.draft_profile);
                let on_changed = Rc::clone(&self.on_draft_changed);
                let link_sw = self.link_switch.clone();
                let scale = row.scale.clone();
                let partner_ref = partner;
                row.spin.connect_value_changed(move |spin| {
                    if updating.get() {
                        return;
                    }
                    updating.set(true);
                    let mv = clamp_fivr_mv(spin.value());
                    if (spin.value() - mv).abs() > 1e-6 {
                        spin.set_value(mv);
                    }
                    scale.set_value(mv);

                    let linked = link_sw.is_active();
                    apply_linked_plane_offset(&mut draft.borrow_mut(), plane, mv, linked);
                    if linked {
                        if let Some(ref p) = partner_ref {
                            p.scale.set_value(mv);
                            p.spin.set_value(mv);
                        }
                    }
                    updating.set(false);
                    on_changed();
                });
            }
        }
    }

    /// Returns the root widget for embedding inside the navigation stack.
    pub fn widget(&self) -> &gtk4::ScrolledWindow {
        &self.root
    }

    /// Synchronizes sliders, spin buttons, and Core/Cache linking from `profile`.
    pub fn sync_from_draft(&self, profile: &Profile) {
        self.updating.set(true);
        for row in &self.planes {
            let mv = clamp_fivr_mv(profile.fivr.get(&row.plane).copied().unwrap_or(0.0));
            row.scale.set_value(mv);
            row.spin.set_value(mv);
        }

        let core_mv = clamp_fivr_mv(
            profile
                .fivr
                .get(&VoltagePlane::Core)
                .copied()
                .unwrap_or(0.0),
        );
        let cache_mv = clamp_fivr_mv(
            profile
                .fivr
                .get(&VoltagePlane::Cache)
                .copied()
                .unwrap_or(0.0),
        );
        self.link_switch
            .set_active((core_mv - cache_mv).abs() < 0.05);
        self.updating.set(false);
    }

    /// Updates live readback labels, BIOS Locked badges, and control sensitivity from `snap`.
    pub fn update(&self, snap: &GuiSnapshot) {
        if snap.fivr.is_none() {
            let msg = snap.fivr_note.as_deref().unwrap_or(
                "FIVR MSR 0x150 telemetry unavailable (read-only or restricted MSR access)",
            );
            self.note_banner.set_title(msg);
            self.note_banner.set_revealed(true);
        } else if let Some(ref note) = snap.fivr_note {
            self.note_banner.set_title(note);
            self.note_banner.set_revealed(true);
        } else {
            self.note_banner.set_revealed(false);
        }

        let editable = !snap.safe_mode && snap.fivr.is_some();
        self.link_switch.set_sensitive(editable);

        for row in &self.planes {
            row.scale.set_sensitive(editable);
            row.spin.set_sensitive(editable);

            let readback_mv = snap.fivr.as_ref().and_then(|readings| {
                readings
                    .iter()
                    .find(|r| r.plane == row.plane)
                    .map(|r| r.offset_mv)
            });
            row.readback_label
                .set_text(&format_fivr_readback(readback_mv));

            let locked = is_plane_bios_locked(snap, row.plane, readback_mv);
            row.locked_badge.set_visible(locked);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{GuiClient, MockGuiClient};

    #[test]
    fn clamp_fivr_mv_enforces_strict_no_overvolt_range() {
        assert_eq!(clamp_fivr_mv(0.0), 0.0);
        assert_eq!(clamp_fivr_mv(-0.0), 0.0);
        assert_eq!(clamp_fivr_mv(25.0), MAX_OFFSET_MV);
        assert_eq!(clamp_fivr_mv(0.1), MAX_OFFSET_MV);
        assert_eq!(clamp_fivr_mv(-125.5), -125.5);
        assert_eq!(clamp_fivr_mv(-300.0), MIN_OFFSET_MV);
        assert_eq!(clamp_fivr_mv(f64::NAN), 0.0);
        assert_eq!(clamp_fivr_mv(f64::INFINITY), 0.0);
        assert_eq!(clamp_fivr_mv(f64::NEG_INFINITY), 0.0);
    }

    #[test]
    fn apply_linked_plane_offset_mirrors_core_and_cache_when_linked() {
        let mut draft = Profile::default();

        apply_linked_plane_offset(&mut draft, VoltagePlane::Core, -65.0, true);
        assert_eq!(draft.fivr.get(&VoltagePlane::Core).copied(), Some(-65.0));
        assert_eq!(draft.fivr.get(&VoltagePlane::Cache).copied(), Some(-65.0));

        apply_linked_plane_offset(&mut draft, VoltagePlane::Cache, -45.0, true);
        assert_eq!(draft.fivr.get(&VoltagePlane::Core).copied(), Some(-45.0));
        assert_eq!(draft.fivr.get(&VoltagePlane::Cache).copied(), Some(-45.0));

        // Non-linked planes do not touch other planes, and positive values are clamped to 0.0.
        apply_linked_plane_offset(&mut draft, VoltagePlane::Gpu, 15.0, true);
        assert_eq!(draft.fivr.get(&VoltagePlane::Gpu).copied(), Some(0.0));
        assert_eq!(draft.fivr.get(&VoltagePlane::Core).copied(), Some(-45.0));

        // Unlinked Core does not modify Cache.
        apply_linked_plane_offset(&mut draft, VoltagePlane::Core, -80.0, false);
        assert_eq!(draft.fivr.get(&VoltagePlane::Core).copied(), Some(-80.0));
        assert_eq!(draft.fivr.get(&VoltagePlane::Cache).copied(), Some(-45.0));
    }

    #[test]
    fn format_fivr_readback_handles_values_none_and_non_finite() {
        assert_eq!(format_fivr_readback(Some(-49.84)), "-49.8 mV");
        assert_eq!(format_fivr_readback(Some(0.0)), "0.0 mV");
        assert_eq!(format_fivr_readback(None), "N/A");
        assert_eq!(format_fivr_readback(Some(f64::NAN)), "N/A");
        assert_eq!(format_fivr_readback(Some(f64::INFINITY)), "N/A");
    }

    #[test]
    fn is_plane_bios_locked_detects_explicit_flag_and_zero_readback() {
        let client = MockGuiClient::new();
        let mut snap = client.fetch_snapshot().unwrap();
        assert!(!is_plane_bios_locked(&snap, VoltagePlane::Core, Some(0.0)));

        snap.fivr_locked_planes.insert(VoltagePlane::Core);
        assert!(is_plane_bios_locked(&snap, VoltagePlane::Core, Some(-50.0)));
        assert!(!is_plane_bios_locked(&snap, VoltagePlane::Gpu, Some(0.0)));

        snap.fivr_locked_planes.clear();
        snap.active_profile = "Performance".to_string();
        snap.dirty = false;
        assert!(is_plane_bios_locked(&snap, VoltagePlane::Core, Some(0.0)));
        assert!(!is_plane_bios_locked(
            &snap,
            VoltagePlane::Core,
            Some(-49.8)
        ));
    }
}
