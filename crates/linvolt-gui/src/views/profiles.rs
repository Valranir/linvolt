//! Profiles management, AC/Battery auto-switching, daemon safety intervals, and diagnostics view.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use gtk4::gio;
use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;
use linvolt_core::config::{Config, Profile};
use linvolt_core::throttlestop::{
    parse_throttlestop_ini_file, select_imported_profile, ThrottleStopImportReport,
};

use crate::client::{GuiClient, GuiSnapshot};

const DAEMON_CONFIG_SUBTITLE: &str = "Daemon config editing uses /etc/linvolt/config.toml";
const DEFAULT_WATCHDOG_TIMEOUT_SECS: u64 = 15;

/// Clones `source` profile into `new_name` inside `cfg`.
pub fn clone_profile_in_config(
    cfg: &mut Config,
    source: &str,
    new_name: &str,
) -> Result<(), String> {
    let trimmed = new_name.trim();
    if trimmed.is_empty() {
        return Err("Profile name cannot be empty".to_string());
    }
    if cfg.profiles.contains_key(trimmed) {
        return Err(format!("Profile '{trimmed}' already exists"));
    }
    let src_profile = cfg
        .profiles
        .get(source)
        .cloned()
        .ok_or_else(|| format!("Source profile '{source}' does not exist"))?;

    cfg.profiles.insert(trimmed.to_string(), src_profile);
    Ok(())
}

/// Deletes `name` from `cfg`, refusing `"Default"`, `active_profile`, `ac_profile`, or `battery_profile`.
pub fn delete_profile_in_config(
    cfg: &mut Config,
    name: &str,
    active_profile: &str,
) -> Result<(), String> {
    if name == "Default" {
        return Err("Cannot delete built-in 'Default' profile".to_string());
    }
    if name == active_profile {
        return Err(format!(
            "Cannot delete active profile '{name}'; switch profiles first"
        ));
    }
    if name == cfg.ac_profile {
        return Err(format!(
            "Cannot delete '{name}' because it is assigned as the AC auto-switch profile"
        ));
    }
    if name == cfg.battery_profile {
        return Err(format!(
            "Cannot delete '{name}' because it is assigned as the Battery auto-switch profile"
        ));
    }
    if cfg.profiles.remove(name).is_none() {
        return Err(format!("Profile '{name}' does not exist"));
    }
    Ok(())
}

/// Serializes `snap` to pretty-printed diagnostics JSON.
pub fn build_diagnostics_json(snap: &GuiSnapshot) -> Result<String, String> {
    serde_json::to_string_pretty(snap)
        .map_err(|e| format!("Failed to serialize diagnostics JSON: {e}"))
}

fn generate_clone_name(cfg: &Config, source: &str) -> String {
    let base = format!("{source} Copy");
    if !cfg.profiles.contains_key(&base) {
        return base;
    }
    let mut index = 2u32;
    loop {
        let candidate = format!("{source} Copy {index}");
        if !cfg.profiles.contains_key(&candidate) {
            return candidate;
        }
        index += 1;
    }
}

fn sync_string_list(model: &gtk4::StringList, items: &[String]) {
    let mut existing = Vec::with_capacity(model.n_items() as usize);
    for idx in 0..model.n_items() {
        if let Some(s) = model.string(idx) {
            existing.push(s.to_string());
        }
    }
    if existing != items {
        let refs: Vec<&str> = items.iter().map(String::as_str).collect();
        model.splice(0, model.n_items(), &refs);
    }
}

fn select_in_combo(combo: &adw::ComboRow, items: &[String], target: &str) {
    if let Some(pos) = items.iter().position(|name| name == target) {
        if combo.selected() != pos as u32 {
            combo.set_selected(pos as u32);
        }
    }
}

fn format_profile_subtitle(
    name: &str,
    active_profile: &str,
    ac_profile: &str,
    battery_profile: &str,
) -> String {
    let mut tags = Vec::new();
    if name == active_profile {
        tags.push("Active");
    }
    if name == ac_profile {
        tags.push("AC Default");
    }
    if name == battery_profile {
        tags.push("Battery Default");
    }
    if name == "Default" {
        tags.push("Built-in Protected");
    }
    if tags.is_empty() {
        "Custom / Ready".to_string()
    } else {
        tags.join(" · ")
    }
}

/// Formats a concise toast notification summarizing a `ThrottleStop.ini` import.
pub fn format_throttlestop_import_toast(
    profile_name: &str,
    report: &ThrottleStopImportReport,
) -> String {
    if report.warnings.is_empty() {
        format!("Imported ThrottleStop profile '{profile_name}' into draft — review & click Apply")
    } else {
        format!(
            "Imported '{profile_name}' into draft ({} safety adjustment(s)) — review & click Apply",
            report.warnings.len()
        )
    }
}

type ProfilesRenderKey = (Vec<String>, String, String, String, bool, bool);
type NotifyCallback = Rc<dyn Fn(&str, bool, bool)>;
type ImportProfileCallback = Rc<dyn Fn(Profile, &str)>;

/// Interactive Profiles management, AC/Battery auto-switching, Safe Mode recovery, and Diagnostics view.
#[derive(Clone)]
pub struct ProfilesView {
    root: gtk4::ScrolledWindow,
    client: Arc<dyn GuiClient>,
    on_notify: NotifyCallback,
    on_import_profile: ImportProfileCallback,
    last_snapshot: Rc<RefCell<Option<GuiSnapshot>>>,
    updating: Rc<Cell<bool>>,
    profiles_group: adw::PreferencesGroup,
    new_profile_row: adw::ActionRow,
    new_profile_entry: gtk4::Entry,
    create_profile_btn: gtk4::Button,
    profile_rows: Rc<RefCell<Vec<adw::ActionRow>>>,
    rendered_key: Rc<RefCell<Option<ProfilesRenderKey>>>,
    ac_model: gtk4::StringList,
    ac_row: adw::ComboRow,
    battery_model: gtk4::StringList,
    battery_row: adw::ComboRow,
    enforce_row: adw::SpinRow,
    watchdog_row: adw::SwitchRow,
    safe_mode_row: adw::ActionRow,
    safe_mode_badge: gtk4::Label,
    exit_safe_mode_btn: gtk4::Button,
    import_ts_btn: gtk4::Button,
    export_diag_btn: gtk4::Button,
}

impl ProfilesView {
    /// Builds the Profiles & Safety view bound to `client`, notification callback, and profile import callback.
    pub fn new(
        client: Arc<dyn GuiClient>,
        on_notify: impl Fn(&str, bool, bool) + 'static,
        on_import_profile: impl Fn(Profile, &str) + 'static,
    ) -> Self {
        let on_notify: NotifyCallback = Rc::new(on_notify);
        let on_import_profile: ImportProfileCallback = Rc::new(on_import_profile);
        let last_snapshot = Rc::new(RefCell::new(None));
        let updating = Rc::new(Cell::new(false));

        let container = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(18)
            .margin_top(24)
            .margin_bottom(24)
            .margin_start(24)
            .margin_end(24)
            .build();

        // 1. Profiles Management PreferencesGroup
        let profiles_group = adw::PreferencesGroup::builder()
            .title("Tuning Profiles")
            .description(
                "Switch active tuning profiles, clone existing presets, or remove unused profiles.",
            )
            .build();

        let new_profile_entry = gtk4::Entry::builder()
            .placeholder_text("New profile name")
            .valign(gtk4::Align::Center)
            .width_chars(15)
            .max_width_chars(18)
            .build();
        let create_profile_btn = gtk4::Button::builder()
            .label("Clone Active")
            .valign(gtk4::Align::Center)
            .css_classes(["suggested-action"])
            .tooltip_text("Clone the active profile under the specified name")
            .build();

        let new_profile_controls = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .valign(gtk4::Align::Center)
            .build();
        new_profile_controls.append(&new_profile_entry);
        new_profile_controls.append(&create_profile_btn);

        let new_profile_row = adw::ActionRow::builder()
            .title("Create / Clone Profile")
            .subtitle("Enter a unique name to clone the currently active profile")
            .title_lines(1)
            .subtitle_lines(1)
            .build();
        new_profile_row.add_suffix(&new_profile_controls);
        profiles_group.add(&new_profile_row);
        container.append(&profiles_group);

        // 2. Auto-Switching & Daemon Safety PreferencesGroup
        let daemon_group = adw::PreferencesGroup::builder()
            .title("Auto-Switching &amp; Daemon Safety")
            .description("Configure AC/Battery profile triggers, EC enforcement polling, and confirmation watchdog.")
            .build();

        let ac_model = gtk4::StringList::new(&[]);
        let ac_row = adw::ComboRow::builder()
            .title("AC Power Profile")
            .subtitle("Profile applied automatically when AC power is connected")
            .title_lines(1)
            .subtitle_lines(1)
            .model(&ac_model)
            .build();

        let battery_model = gtk4::StringList::new(&[]);
        let battery_row = adw::ComboRow::builder()
            .title("Battery Power Profile")
            .subtitle("Profile applied automatically when running on battery")
            .title_lines(1)
            .subtitle_lines(1)
            .model(&battery_model)
            .build();

        let enforce_adj = gtk4::Adjustment::new(5.0, 0.0, 60.0, 1.0, 5.0, 0.0);
        let enforce_row = adw::SpinRow::new(Some(&enforce_adj), 1.0, 0);
        enforce_row.set_title("EC Enforcement Interval (s)");
        enforce_row
            .set_subtitle("Periodically re-apply limits against EC overrides (0 = Disabled)");
        enforce_row.set_title_lines(1);
        enforce_row.set_subtitle_lines(1);
        enforce_row.set_numeric(true);

        let watchdog_row = adw::SwitchRow::builder()
            .title("Apply Confirmation Watchdog (15s)")
            .subtitle("Automatically revert unconfirmed tuning changes after 15 seconds")
            .title_lines(1)
            .subtitle_lines(1)
            .active(true)
            .build();

        daemon_group.add(&ac_row);
        daemon_group.add(&battery_row);
        daemon_group.add(&enforce_row);
        daemon_group.add(&watchdog_row);
        container.append(&daemon_group);

        // 3. Safety & Diagnostics PreferencesGroup
        let safety_group = adw::PreferencesGroup::builder()
            .title("Safety &amp; Diagnostics")
            .description("Recover from crash-guard Safe Mode or export full hardware diagnostics.")
            .build();

        let safe_mode_badge = gtk4::Label::builder()
            .label("Clear")
            .valign(gtk4::Align::Center)
            .css_classes(["badge-healthy"])
            .build();
        let exit_safe_mode_btn = gtk4::Button::builder()
            .label("Exit Safe Mode")
            .valign(gtk4::Align::Center)
            .css_classes(["destructive-action"])
            .sensitive(false)
            .build();
        let safe_mode_controls = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(10)
            .valign(gtk4::Align::Center)
            .build();
        safe_mode_controls.append(&safe_mode_badge);
        safe_mode_controls.append(&exit_safe_mode_btn);

        let safe_mode_row = adw::ActionRow::builder()
            .title("Crash-Guard Safe Mode")
            .subtitle("Normal operation — hardware guardrails active")
            .title_lines(1)
            .subtitle_lines(1)
            .build();
        safe_mode_row.add_suffix(&safe_mode_controls);

        let import_content = adw::ButtonContent::builder()
            .icon_name("document-open-symbolic")
            .label("Import INI...")
            .build();
        let import_ts_btn = gtk4::Button::builder()
            .child(&import_content)
            .valign(gtk4::Align::Center)
            .tooltip_text(
                "Import voltage, power limit, thermal, and EPP settings from ThrottleStop.ini",
            )
            .build();
        let import_ts_row = adw::ActionRow::builder()
            .title("Import ThrottleStop.ini")
            .subtitle("Load Windows ThrottleStop settings into the current draft for review")
            .title_lines(1)
            .subtitle_lines(1)
            .activatable_widget(&import_ts_btn)
            .build();
        import_ts_row.add_suffix(&import_ts_btn);

        let export_content = adw::ButtonContent::builder()
            .icon_name("edit-copy-symbolic")
            .label("Export JSON")
            .build();
        let export_diag_btn = gtk4::Button::builder()
            .child(&export_content)
            .valign(gtk4::Align::Center)
            .tooltip_text("Copy diagnostics JSON to clipboard")
            .build();
        let export_diag_row = adw::ActionRow::builder()
            .title("Export Diagnostics JSON")
            .subtitle("Copy hardware readings, active profile, and telemetry snapshot to clipboard")
            .title_lines(1)
            .subtitle_lines(1)
            .activatable_widget(&export_diag_btn)
            .build();
        export_diag_row.add_suffix(&export_diag_btn);

        safety_group.add(&safe_mode_row);
        safety_group.add(&import_ts_row);
        safety_group.add(&export_diag_row);
        container.append(&safety_group);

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
            client,
            on_notify,
            on_import_profile,
            last_snapshot,
            updating,
            profiles_group,
            new_profile_row,
            new_profile_entry,
            create_profile_btn,
            profile_rows: Rc::new(RefCell::new(Vec::new())),
            rendered_key: Rc::new(RefCell::new(None)),
            ac_model,
            ac_row,
            battery_model,
            battery_row,
            enforce_row,
            watchdog_row,
            safe_mode_row,
            safe_mode_badge,
            exit_safe_mode_btn,
            import_ts_btn,
            export_diag_btn,
        };
        view.connect_signals();
        view
    }

    /// Returns the root widget for insertion into the window navigation stack.
    pub fn widget(&self) -> &gtk4::ScrolledWindow {
        &self.root
    }

    /// Updates profile rows, daemon configuration controls, and safety indicators from `snap`.
    pub fn update(&self, snap: &GuiSnapshot) {
        *self.last_snapshot.borrow_mut() = Some(snap.clone());
        let editable = self.client.supports_config_edit();

        self.updating.set(true);

        // Update config-editing sensitivity & explanatory subtitles
        self.new_profile_row.set_sensitive(editable);
        self.new_profile_row.set_subtitle(if editable {
            "Enter a unique name to clone the currently active profile"
        } else {
            DAEMON_CONFIG_SUBTITLE
        });

        self.ac_row.set_sensitive(editable);
        self.ac_row.set_subtitle(if editable {
            "Profile applied automatically when AC power is connected"
        } else {
            DAEMON_CONFIG_SUBTITLE
        });

        self.battery_row.set_sensitive(editable);
        self.battery_row.set_subtitle(if editable {
            "Profile applied automatically when running on battery"
        } else {
            DAEMON_CONFIG_SUBTITLE
        });

        self.enforce_row.set_sensitive(editable);
        self.enforce_row.set_subtitle(if !editable {
            DAEMON_CONFIG_SUBTITLE
        } else if snap.config.enforce_interval_secs == 0 {
            "EC enforcement disabled (0 s)"
        } else {
            "Periodically re-apply limits against EC overrides (0 = Disabled)"
        });

        self.watchdog_row.set_sensitive(editable);
        self.watchdog_row.set_subtitle(if !editable {
            DAEMON_CONFIG_SUBTITLE
        } else if snap.config.confirm_timeout_secs > 0 {
            "Automatically revert unconfirmed tuning changes after 15 seconds"
        } else {
            "Confirmation watchdog disabled (0 s) — applied changes stick immediately"
        });

        // Sync AC / Battery ComboRows
        sync_string_list(&self.ac_model, &snap.profiles);
        select_in_combo(&self.ac_row, &snap.profiles, &snap.config.ac_profile);

        sync_string_list(&self.battery_model, &snap.profiles);
        select_in_combo(
            &self.battery_row,
            &snap.profiles,
            &snap.config.battery_profile,
        );

        // Sync enforcement spin & watchdog switch
        let enforce_val = (snap.config.enforce_interval_secs.min(60)) as f64;
        if (self.enforce_row.value() - enforce_val).abs() > 0.1 {
            self.enforce_row.set_value(enforce_val);
        }
        let watchdog_on = snap.config.confirm_timeout_secs > 0;
        if self.watchdog_row.is_active() != watchdog_on {
            self.watchdog_row.set_active(watchdog_on);
        }

        self.updating.set(false);

        // Rebuild dynamic profile list rows only when relevant fields change
        let key: ProfilesRenderKey = (
            snap.profiles.clone(),
            snap.active_profile.clone(),
            snap.config.ac_profile.clone(),
            snap.config.battery_profile.clone(),
            snap.safe_mode,
            editable,
        );
        if self.rendered_key.borrow().as_ref() != Some(&key) {
            self.rebuild_profile_rows(snap, editable);
            *self.rendered_key.borrow_mut() = Some(key);
        }

        // Safe Mode status row
        for cls in ["badge-active", "badge-healthy"] {
            self.safe_mode_badge.remove_css_class(cls);
        }
        if snap.safe_mode {
            self.safe_mode_badge.set_text("Active");
            self.safe_mode_badge.add_css_class("badge-active");
            self.safe_mode_row
                .set_subtitle("Hardware writes are blocked until Safe Mode is cleared");
            self.exit_safe_mode_btn.set_sensitive(true);
        } else {
            self.safe_mode_badge.set_text("Clear");
            self.safe_mode_badge.add_css_class("badge-healthy");
            self.safe_mode_row
                .set_subtitle("Normal operation — hardware guardrails active");
            self.exit_safe_mode_btn.set_sensitive(false);
        }

        self.export_diag_btn.set_sensitive(true);
    }

    fn rebuild_profile_rows(&self, snap: &GuiSnapshot, editable: bool) {
        for row in self.profile_rows.borrow_mut().drain(..) {
            self.profiles_group.remove(&row);
        }

        let mut new_rows = Vec::with_capacity(snap.profiles.len());
        for name in &snap.profiles {
            let is_active = name == &snap.active_profile;
            let subtitle = format_profile_subtitle(
                name,
                &snap.active_profile,
                &snap.config.ac_profile,
                &snap.config.battery_profile,
            );

            let row = adw::ActionRow::builder()
                .title(name)
                .subtitle(&subtitle)
                .title_lines(1)
                .subtitle_lines(1)
                .use_markup(false)
                .build();

            let actions_box = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Horizontal)
                .spacing(6)
                .valign(gtk4::Align::Center)
                .build();

            if is_active {
                let active_badge = gtk4::Label::builder()
                    .label("Active")
                    .valign(gtk4::Align::Center)
                    .css_classes(["badge-healthy"])
                    .build();
                actions_box.append(&active_badge);
            } else {
                let switch_btn = gtk4::Button::builder()
                    .label("Switch")
                    .valign(gtk4::Align::Center)
                    .sensitive(!snap.safe_mode)
                    .tooltip_text("Activate this profile")
                    .build();
                let client = Arc::clone(&self.client);
                let on_notify = Rc::clone(&self.on_notify);
                let target_name = name.clone();
                switch_btn.connect_clicked(move |_| {
                    match client.set_profile(&target_name, false) {
                        Ok(_) => {
                            on_notify(&format!("Switched to profile '{target_name}'"), true, true)
                        }
                        Err(err) => on_notify(&err, false, false),
                    }
                });
                actions_box.append(&switch_btn);
            }

            let clone_btn = gtk4::Button::builder()
                .icon_name("edit-copy-symbolic")
                .valign(gtk4::Align::Center)
                .sensitive(editable)
                .tooltip_text("Clone this profile")
                .build();
            {
                let client = Arc::clone(&self.client);
                let on_notify = Rc::clone(&self.on_notify);
                let last_snap = Rc::clone(&self.last_snapshot);
                let entry = self.new_profile_entry.clone();
                let source_name = name.clone();
                clone_btn.connect_clicked(move |_| {
                    let Some(snap) = last_snap.borrow().clone() else {
                        return;
                    };
                    let entered = entry.text().trim().to_string();
                    let target = if entered.is_empty() {
                        generate_clone_name(&snap.config, &source_name)
                    } else {
                        entered
                    };
                    let mut cfg = snap.config;
                    match clone_profile_in_config(&mut cfg, &source_name, &target)
                        .and_then(|()| client.update_config(cfg))
                    {
                        Ok(()) => {
                            entry.set_text("");
                            on_notify(
                                &format!("Cloned '{source_name}' to '{target}'"),
                                true,
                                false,
                            );
                        }
                        Err(err) => on_notify(&err, false, false),
                    }
                });
            }
            actions_box.append(&clone_btn);

            let is_protected = name == "Default"
                || is_active
                || name == &snap.config.ac_profile
                || name == &snap.config.battery_profile;
            let delete_btn = gtk4::Button::builder()
                .icon_name("user-trash-symbolic")
                .valign(gtk4::Align::Center)
                .sensitive(editable && !is_protected)
                .tooltip_text(if is_protected {
                    "Protected profile (Default, active, AC, or Battery)"
                } else {
                    "Delete this profile"
                })
                .build();
            {
                let client = Arc::clone(&self.client);
                let on_notify = Rc::clone(&self.on_notify);
                let last_snap = Rc::clone(&self.last_snapshot);
                let target_name = name.clone();
                delete_btn.connect_clicked(move |_| {
                    let Some(snap) = last_snap.borrow().clone() else {
                        return;
                    };
                    let mut cfg = snap.config;
                    match delete_profile_in_config(&mut cfg, &target_name, &snap.active_profile)
                        .and_then(|()| client.update_config(cfg))
                    {
                        Ok(()) => {
                            on_notify(&format!("Deleted profile '{target_name}'"), true, false);
                        }
                        Err(err) => on_notify(&err, false, false),
                    }
                });
            }
            actions_box.append(&delete_btn);

            row.add_suffix(&actions_box);
            self.profiles_group.add(&row);
            new_rows.push(row);
        }

        *self.profile_rows.borrow_mut() = new_rows;
    }

    fn connect_signals(&self) {
        // Clone Active profile from entry + button / Enter key
        let trigger_create = {
            let client = Arc::clone(&self.client);
            let on_notify = Rc::clone(&self.on_notify);
            let last_snap = Rc::clone(&self.last_snapshot);
            let entry = self.new_profile_entry.clone();
            Rc::new(move || {
                if !client.supports_config_edit() {
                    return;
                }
                let Some(snap) = last_snap.borrow().clone() else {
                    return;
                };
                let new_name = entry.text().to_string();
                let mut cfg = snap.config;
                let source = snap.active_profile;
                match clone_profile_in_config(&mut cfg, &source, &new_name)
                    .and_then(|()| client.update_config(cfg))
                {
                    Ok(()) => {
                        let trimmed = new_name.trim().to_string();
                        entry.set_text("");
                        on_notify(&format!("Created profile '{trimmed}'"), true, false);
                    }
                    Err(err) => on_notify(&err, false, false),
                }
            })
        };
        {
            let create_fn = Rc::clone(&trigger_create);
            self.create_profile_btn
                .connect_clicked(move |_| create_fn());
        }
        {
            let create_fn = Rc::clone(&trigger_create);
            self.new_profile_entry
                .connect_activate(move |_| create_fn());
        }

        // AC Profile ComboRow
        {
            let updating = Rc::clone(&self.updating);
            let client = Arc::clone(&self.client);
            let on_notify = Rc::clone(&self.on_notify);
            let last_snap = Rc::clone(&self.last_snapshot);
            let model = self.ac_model.clone();
            self.ac_row.connect_selected_notify(move |combo| {
                if updating.get() || !client.supports_config_edit() {
                    return;
                }
                let Some(snap) = last_snap.borrow().clone() else {
                    return;
                };
                let Some(name) = model.string(combo.selected()).map(|s| s.to_string()) else {
                    return;
                };
                if name == snap.config.ac_profile {
                    return;
                }
                let mut cfg = snap.config;
                cfg.ac_profile = name.clone();
                match client.update_config(cfg) {
                    Ok(()) => on_notify(&format!("AC profile set to '{name}'"), true, false),
                    Err(err) => on_notify(&err, true, false),
                }
            });
        }

        // Battery Profile ComboRow
        {
            let updating = Rc::clone(&self.updating);
            let client = Arc::clone(&self.client);
            let on_notify = Rc::clone(&self.on_notify);
            let last_snap = Rc::clone(&self.last_snapshot);
            let model = self.battery_model.clone();
            self.battery_row.connect_selected_notify(move |combo| {
                if updating.get() || !client.supports_config_edit() {
                    return;
                }
                let Some(snap) = last_snap.borrow().clone() else {
                    return;
                };
                let Some(name) = model.string(combo.selected()).map(|s| s.to_string()) else {
                    return;
                };
                if name == snap.config.battery_profile {
                    return;
                }
                let mut cfg = snap.config;
                cfg.battery_profile = name.clone();
                match client.update_config(cfg) {
                    Ok(()) => on_notify(&format!("Battery profile set to '{name}'"), true, false),
                    Err(err) => on_notify(&err, true, false),
                }
            });
        }

        // EC Enforcement Interval SpinRow
        {
            let updating = Rc::clone(&self.updating);
            let client = Arc::clone(&self.client);
            let on_notify = Rc::clone(&self.on_notify);
            let last_snap = Rc::clone(&self.last_snapshot);
            self.enforce_row.connect_value_notify(move |spin| {
                if updating.get() || !client.supports_config_edit() {
                    return;
                }
                let Some(snap) = last_snap.borrow().clone() else {
                    return;
                };
                let secs = spin.value().round().clamp(0.0, 60.0) as u64;
                if secs == snap.config.enforce_interval_secs {
                    return;
                }
                let mut cfg = snap.config;
                cfg.enforce_interval_secs = secs;
                match client.update_config(cfg) {
                    Ok(()) => {
                        let msg = if secs == 0 {
                            "EC enforcement disabled".to_string()
                        } else {
                            format!("EC enforcement interval set to {secs} s")
                        };
                        on_notify(&msg, true, false);
                    }
                    Err(err) => on_notify(&err, true, false),
                }
            });
        }

        // Apply Confirmation Watchdog SwitchRow (15s vs 0s)
        {
            let updating = Rc::clone(&self.updating);
            let client = Arc::clone(&self.client);
            let on_notify = Rc::clone(&self.on_notify);
            let last_snap = Rc::clone(&self.last_snapshot);
            self.watchdog_row.connect_active_notify(move |sw| {
                if updating.get() || !client.supports_config_edit() {
                    return;
                }
                let Some(snap) = last_snap.borrow().clone() else {
                    return;
                };
                let desired_active = sw.is_active();
                if (snap.config.confirm_timeout_secs > 0) == desired_active {
                    return;
                }
                let mut cfg = snap.config;
                cfg.confirm_timeout_secs = if desired_active {
                    DEFAULT_WATCHDOG_TIMEOUT_SECS
                } else {
                    0
                };
                match client.update_config(cfg) {
                    Ok(()) => {
                        let msg = if desired_active {
                            "Apply confirmation watchdog enabled (15s)"
                        } else {
                            "Apply confirmation watchdog disabled (0s)"
                        };
                        on_notify(msg, true, false);
                    }
                    Err(err) => on_notify(&err, true, false),
                }
            });
        }

        // Exit Safe Mode button
        {
            let client = Arc::clone(&self.client);
            let on_notify = Rc::clone(&self.on_notify);
            self.exit_safe_mode_btn
                .connect_clicked(move |_| match client.clear_safe_mode() {
                    Ok(()) => on_notify("Safe Mode cleared", true, true),
                    Err(err) => on_notify(&err, false, false),
                });
        }

        // Import ThrottleStop.ini button
        {
            let root = self.root.clone();
            let on_notify = Rc::clone(&self.on_notify);
            let on_import_profile = Rc::clone(&self.on_import_profile);
            self.import_ts_btn.connect_clicked(move |_| {
                let ini_filter = gtk4::FileFilter::new();
                ini_filter.set_name(Some("ThrottleStop INI (*.ini)"));
                ini_filter.add_pattern("*.ini");
                ini_filter.add_pattern("*.INI");

                let all_filter = gtk4::FileFilter::new();
                all_filter.set_name(Some("All Files"));
                all_filter.add_pattern("*");

                let filters = gio::ListStore::new::<gtk4::FileFilter>();
                filters.append(&ini_filter);
                filters.append(&all_filter);

                let dialog = gtk4::FileDialog::builder()
                    .title("Import ThrottleStop.ini")
                    .filters(&filters)
                    .default_filter(&ini_filter)
                    .build();
                let parent = root.root().and_then(|r| r.downcast::<gtk4::Window>().ok());
                let on_notify_cb = Rc::clone(&on_notify);
                let on_import_cb = Rc::clone(&on_import_profile);
                dialog.open(parent.as_ref(), gio::Cancellable::NONE, move |res| {
                    let Ok(file) = res else {
                        return;
                    };
                    let Some(path) = file.path() else {
                        on_notify_cb("Selected file has no local filesystem path", false, false);
                        return;
                    };
                    match parse_throttlestop_ini_file(&path) {
                        Ok(report) => match select_imported_profile(&report, None) {
                            Ok((name, profile)) => {
                                let msg = format_throttlestop_import_toast(name, &report);
                                on_import_cb(profile.clone(), &msg);
                            }
                            Err(err) => on_notify_cb(&err.to_string(), false, false),
                        },
                        Err(err) => on_notify_cb(&format!("Import failed: {err}"), false, false),
                    }
                });
            });
        }

        // Export Diagnostics JSON button
        {
            let client = Arc::clone(&self.client);
            let on_notify = Rc::clone(&self.on_notify);
            let last_snap = Rc::clone(&self.last_snapshot);
            self.export_diag_btn.connect_clicked(move |_| {
                let snap = match last_snap.borrow().clone() {
                    Some(s) => s,
                    None => match client.fetch_snapshot() {
                        Ok(s) => s,
                        Err(err) => {
                            on_notify(&err, false, false);
                            return;
                        }
                    },
                };
                match build_diagnostics_json(&snap) {
                    Ok(json) => {
                        if let Some(display) = gtk4::gdk::Display::default() {
                            display.clipboard().set_text(&json);
                            on_notify("Diagnostics JSON copied to clipboard", false, false);
                        } else {
                            on_notify(
                                "Diagnostics JSON generated, but no display clipboard is available",
                                false,
                                false,
                            );
                        }
                    }
                    Err(err) => on_notify(&err, false, false),
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{GuiClient, MockGuiClient};
    use linvolt_core::fivr::VoltagePlane;

    #[test]
    fn clone_profile_in_config_validates_name_and_duplicates() {
        let mut cfg = Config::default_builtin();

        // Empty or whitespace-only name rejected
        assert!(clone_profile_in_config(&mut cfg, "Performance", "").is_err());
        assert!(clone_profile_in_config(&mut cfg, "Performance", "   ").is_err());

        // Duplicate name rejected
        assert!(clone_profile_in_config(&mut cfg, "Performance", "Balanced").is_err());

        // Unknown source rejected
        assert!(clone_profile_in_config(&mut cfg, "NonExistent", "Custom").is_err());

        // Valid clone trims whitespace and preserves settings
        clone_profile_in_config(&mut cfg, "Performance", "  Gaming  ").unwrap();
        assert!(cfg.profiles.contains_key("Gaming"));
        assert_eq!(
            cfg.profiles["Gaming"]
                .fivr
                .get(&VoltagePlane::Core)
                .copied(),
            Some(-50.0)
        );
    }

    #[test]
    fn delete_profile_in_config_protects_default_active_ac_and_battery() {
        let mut cfg = Config::default_builtin();
        clone_profile_in_config(&mut cfg, "Balanced", "Disposable").unwrap();

        // Cannot delete Default, active, ac_profile, or battery_profile
        assert!(delete_profile_in_config(&mut cfg, "Default", "Disposable").is_err());
        assert!(delete_profile_in_config(&mut cfg, "Disposable", "Disposable").is_err());
        let ac_name = cfg.ac_profile.clone();
        let bat_name = cfg.battery_profile.clone();
        assert!(delete_profile_in_config(&mut cfg, &ac_name, "Default").is_err());
        assert!(delete_profile_in_config(&mut cfg, &bat_name, "Default").is_err());

        // Non-existent profile rejected
        assert!(delete_profile_in_config(&mut cfg, "Missing", "Default").is_err());

        // Unreferenced custom profile can be deleted
        delete_profile_in_config(&mut cfg, "Disposable", "Balanced").unwrap();
        assert!(!cfg.profiles.contains_key("Disposable"));
    }

    #[test]
    fn build_diagnostics_json_serializes_snapshot_cleanly() {
        let client = MockGuiClient::new();
        let snap = client.fetch_snapshot().unwrap();
        let json = build_diagnostics_json(&snap).unwrap();

        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["active_profile"], "Balanced");
        assert_eq!(parsed["is_mock"], true);
        assert!(json.contains('\n'));
    }

    #[test]
    fn format_throttlestop_import_toast_handles_clean_and_clamped_imports() {
        let mut report = linvolt_core::throttlestop::parse_throttlestop_ini(
            "[ThrottleStop]\nProfileName0=Gaming\nFIVRVoltage00=0xF9A00000\n",
        )
        .unwrap();
        let clean = format_throttlestop_import_toast("Gaming", &report);
        assert!(clean.contains("Gaming"));
        assert!(!clean.contains("safety adjustment"));

        report.warnings.push("clamped positive offset".to_string());
        let with_warn = format_throttlestop_import_toast("Gaming", &report);
        assert!(with_warn.contains("1 safety adjustment"));
    }
}
