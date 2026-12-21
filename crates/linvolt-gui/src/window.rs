//! Main application window (`AdwApplicationWindow`), navigation split view, safety banners, and 1s polling loop.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gtk4::glib;
use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;
use linvolt_core::config::Profile;

use crate::client::{GuiClient, GuiSnapshot};
use crate::views::benchmark::BenchmarkView;
use crate::views::dashboard::DashboardView;
use crate::views::fivr::FivrView;
use crate::views::profiles::ProfilesView;
use crate::views::throttling::ThrottlingView;
use crate::views::tpl::TplView;
use crate::STYLE_CSS;

struct SidebarItem {
    id: &'static str,
    title: &'static str,
    icon_name: &'static str,
}

const SIDEBAR_ITEMS: [SidebarItem; 6] = [
    SidebarItem {
        id: "dashboard",
        title: "Dashboard",
        icon_name: "utilities-system-monitor-symbolic",
    },
    SidebarItem {
        id: "voltage",
        title: "Voltage (FIVR)",
        icon_name: "applications-engineering-symbolic",
    },
    SidebarItem {
        id: "power",
        title: "Power (TPL)",
        icon_name: "battery-full-charged-symbolic",
    },
    SidebarItem {
        id: "thermal",
        title: "Throttling & HWP",
        icon_name: "preferences-system-symbolic",
    },
    SidebarItem {
        id: "benchmark",
        title: "Benchmark",
        icon_name: "media-playback-start-symbolic",
    },
    SidebarItem {
        id: "profiles",
        title: "Profiles & Safety",
        icon_name: "security-high-symbolic",
    },
];

/// Computes the header status pill text for a [`GuiSnapshot`].
pub fn format_status_pill(snap: &GuiSnapshot) -> &'static str {
    format_status_pill_with_draft(snap, false)
}

/// Computes the header status pill text for a [`GuiSnapshot`] and local unapplied draft state.
pub fn format_status_pill_with_draft(
    snap: &GuiSnapshot,
    has_unapplied_edits: bool,
) -> &'static str {
    if snap.safe_mode {
        "Safe Mode"
    } else if has_unapplied_edits {
        "Unsaved Draft"
    } else if snap.dirty {
        "Unsaved"
    } else if snap.is_mock {
        "Mock"
    } else {
        "Connected"
    }
}

/// Returns `true` when the in-progress UI `draft` differs from the last `applied` profile.
pub fn has_unapplied_edits(draft: &Profile, applied: &Profile) -> bool {
    draft != applied
}

/// Computes `(save_enabled, revert_enabled)` from Safe Mode, daemon dirty state, and draft edits.
pub fn compute_save_revert_sensitivity(
    safe_mode: bool,
    daemon_dirty: bool,
    has_unapplied_edits: bool,
) -> (bool, bool) {
    if safe_mode {
        return (false, false);
    }
    let save_enabled = daemon_dirty && !has_unapplied_edits;
    let revert_enabled = daemon_dirty || has_unapplied_edits;
    (save_enabled, revert_enabled)
}

/// Returns `true` when the Apply button/action should be enabled and highlighted (`suggested-action`).
pub fn compute_apply_sensitivity(safe_mode: bool, has_unapplied_edits: bool) -> bool {
    !safe_mode && has_unapplied_edits
}

fn set_suggested_action(button: &gtk4::Button, active: bool) {
    if active {
        button.add_css_class("suggested-action");
    } else {
        button.remove_css_class("suggested-action");
    }
}

/// Returns `true` when `sync_from_snapshot` should reset `draft_profile` and `applied_profile`.
pub fn should_reset_draft(
    force_reset: bool,
    prev_active_profile: &str,
    next_active_profile: &str,
    prev_dirty: bool,
    next_dirty: bool,
    prev_watchdog_active: bool,
    next_watchdog_active: bool,
) -> bool {
    force_reset
        || prev_active_profile != next_active_profile
        || (prev_dirty && !next_dirty)
        || (prev_watchdog_active && !next_watchdog_active)
}

/// Formats the watchdog confirmation banner countdown title.
pub fn format_watchdog_title(remaining_secs: u64) -> String {
    format!("Confirm new settings — reverting in {remaining_secs}s")
}

/// Returns `true` when a `fetch_snapshot()` failure should emit a toast notification.
pub fn should_emit_disconnect_toast(was_disconnected: bool, force_toast: bool) -> bool {
    !was_disconnected || force_toast
}

/// Shared UI controller state used by `window.rs` and child views.
#[derive(Clone)]
struct WindowController {
    client: Arc<dyn GuiClient>,
    draft_profile: Rc<RefCell<Profile>>,
    applied_profile: Rc<RefCell<Profile>>,
    last_active_profile: Rc<RefCell<String>>,
    last_dirty: Rc<Cell<bool>>,
    last_watchdog_active: Rc<Cell<bool>>,
    last_snapshot: Rc<RefCell<Option<GuiSnapshot>>>,
    disconnected: Rc<Cell<bool>>,
    is_syncing_dropdown: Rc<Cell<bool>>,
    profile_list_model: gtk4::StringList,
    profile_dropdown: gtk4::DropDown,
    status_pill: gtk4::Label,
    apply_btn: gtk4::Button,
    save_btn: gtk4::Button,
    revert_btn: gtk4::Button,
    apply_action: gtk4::gio::SimpleAction,
    save_action: gtk4::gio::SimpleAction,
    revert_action: gtk4::gio::SimpleAction,
    safe_mode_banner: adw::Banner,
    watchdog_row: gtk4::Box,
    watchdog_banner: adw::Banner,
    toast_overlay: adw::ToastOverlay,
    dashboard_view: DashboardView,
    fivr_view: FivrView,
    tpl_view: TplView,
    throttling_view: ThrottlingView,
    benchmark_view: BenchmarkView,
    profiles_view: ProfilesView,
}

impl WindowController {
    fn show_toast(&self, message: &str) {
        self.toast_overlay.add_toast(adw::Toast::new(message));
    }

    fn load_imported_profile(&self, profile: Profile, toast_message: &str) {
        *self.draft_profile.borrow_mut() = profile;
        let snap_opt = self.last_snapshot.borrow().clone();
        let draft_ref = self.draft_profile.borrow();
        self.fivr_view.sync_from_draft(&draft_ref);
        if let Some(ref snap) = snap_opt {
            self.tpl_view.sync_from_draft(&draft_ref, snap.tpl.as_ref());
            self.throttling_view.sync_from_draft(&draft_ref, snap);
        }
        drop(draft_ref);
        self.sync_action_sensitivity();
        self.show_toast(toast_message);
    }

    fn has_unapplied_edits(&self) -> bool {
        has_unapplied_edits(&self.draft_profile.borrow(), &self.applied_profile.borrow())
    }

    fn sync_from_snapshot(
        &self,
        snap: &GuiSnapshot,
        push_chart_sample: bool,
        force_reset_draft: bool,
    ) {
        if push_chart_sample {
            self.dashboard_view.push_sample_and_update(snap);
        } else {
            self.dashboard_view.update(snap);
        }

        let initial_sync = self.last_snapshot.borrow().is_none();
        let reset_draft = should_reset_draft(
            force_reset_draft || initial_sync,
            &self.last_active_profile.borrow(),
            &snap.active_profile,
            self.last_dirty.get(),
            snap.dirty,
            self.last_watchdog_active.get(),
            snap.watchdog_active,
        );
        if reset_draft {
            let next_draft = snap
                .config
                .profiles
                .get(&snap.active_profile)
                .cloned()
                .unwrap_or_default();
            *self.draft_profile.borrow_mut() = next_draft.clone();
            *self.applied_profile.borrow_mut() = next_draft;
            let draft_ref = self.draft_profile.borrow();
            self.fivr_view.sync_from_draft(&draft_ref);
            self.tpl_view.sync_from_draft(&draft_ref, snap.tpl.as_ref());
            self.throttling_view.sync_from_draft(&draft_ref, snap);
        }
        *self.last_active_profile.borrow_mut() = snap.active_profile.clone();
        self.last_dirty.set(snap.dirty);
        self.last_watchdog_active.set(snap.watchdog_active);
        *self.last_snapshot.borrow_mut() = Some(snap.clone());

        self.fivr_view.update(snap);
        self.tpl_view.update(snap);
        self.throttling_view.update(snap);
        self.benchmark_view.record_snapshot(snap);
        self.profiles_view.update(snap);
        self.sync_profile_dropdown(snap);
        self.sync_action_sensitivity();

        self.safe_mode_banner.set_revealed(snap.safe_mode);
        self.watchdog_row.set_visible(snap.watchdog_active);
        self.watchdog_banner.set_revealed(snap.watchdog_active);
        if snap.watchdog_active {
            self.watchdog_banner
                .set_title(&format_watchdog_title(snap.watchdog_remaining_secs));
        }
    }

    fn sync_action_sensitivity(&self) {
        let unapplied = self.has_unapplied_edits();
        let snap_opt = self.last_snapshot.borrow().clone();

        match snap_opt {
            Some(ref snap) => {
                let controls_enabled = !snap.safe_mode;
                let apply_enabled = compute_apply_sensitivity(snap.safe_mode, unapplied);
                let (save_enabled, revert_enabled) =
                    compute_save_revert_sensitivity(snap.safe_mode, snap.dirty, unapplied);

                self.profile_dropdown.set_sensitive(controls_enabled);
                self.apply_btn.set_sensitive(apply_enabled);
                self.apply_action.set_enabled(apply_enabled);
                set_suggested_action(&self.apply_btn, apply_enabled);
                self.apply_btn.set_tooltip_text(Some(if apply_enabled {
                    "Apply current profile settings with confirmation watchdog (Ctrl+Enter)"
                } else {
                    "No pending edits to apply"
                }));
                self.save_btn.set_sensitive(save_enabled);
                self.save_action.set_enabled(save_enabled);
                set_suggested_action(&self.save_btn, save_enabled);
                self.save_btn.set_tooltip_text(Some(if unapplied {
                    "Apply changes before saving to profile"
                } else {
                    "Persist active settings to profile configuration (Ctrl+S)"
                }));
                self.revert_btn.set_sensitive(revert_enabled);
                self.revert_action.set_enabled(revert_enabled);
                self.sync_status_pill(snap, unapplied);
            }
            None => {
                self.profile_dropdown.set_sensitive(false);
                self.apply_btn.set_sensitive(false);
                self.apply_action.set_enabled(false);
                set_suggested_action(&self.apply_btn, false);
                self.save_btn.set_sensitive(false);
                self.save_action.set_enabled(false);
                set_suggested_action(&self.save_btn, false);
                self.revert_btn.set_sensitive(false);
                self.revert_action.set_enabled(false);
            }
        }
    }

    fn sync_profile_dropdown(&self, snap: &GuiSnapshot) {
        self.is_syncing_dropdown.set(true);

        let mut current_items = Vec::with_capacity(self.profile_list_model.n_items() as usize);
        for idx in 0..self.profile_list_model.n_items() {
            if let Some(s) = self.profile_list_model.string(idx) {
                current_items.push(s.to_string());
            }
        }
        if current_items != snap.profiles {
            let refs: Vec<&str> = snap.profiles.iter().map(String::as_str).collect();
            self.profile_list_model
                .splice(0, self.profile_list_model.n_items(), &refs);
        }

        if let Some(pos) = snap
            .profiles
            .iter()
            .position(|name| name == &snap.active_profile)
        {
            if self.profile_dropdown.selected() != pos as u32 {
                self.profile_dropdown.set_selected(pos as u32);
            }
        }

        self.is_syncing_dropdown.set(false);
    }

    fn sync_status_pill(&self, snap: &GuiSnapshot, has_unapplied_edits: bool) {
        let label = format_status_pill_with_draft(snap, has_unapplied_edits);
        self.status_pill.set_text(label);
        for cls in [
            "metric-danger",
            "metric-warning",
            "metric-healthy",
            "metric-power",
        ] {
            self.status_pill.remove_css_class(cls);
        }
        let accent = if snap.safe_mode {
            Some("metric-danger")
        } else if has_unapplied_edits || snap.dirty {
            Some("metric-warning")
        } else {
            None
        };
        if let Some(cls) = accent {
            self.status_pill.add_css_class(cls);
        }
    }

    fn refresh(&self, push_chart_sample: bool, force_reset_draft: bool, force_error_toast: bool) {
        match self.client.fetch_snapshot() {
            Ok(snap) => {
                self.disconnected.set(false);
                self.sync_from_snapshot(&snap, push_chart_sample, force_reset_draft);
            }
            Err(err) => {
                let was_disconnected = self.disconnected.replace(true);
                self.dashboard_view.show_disconnected(&err);
                if should_emit_disconnect_toast(was_disconnected, force_error_toast) {
                    self.show_toast(&err);
                }
            }
        }
    }

    fn trigger_apply(&self) {
        let draft = self.draft_profile.borrow().clone();
        let allow_lock = draft.tpl.as_ref().is_some_and(|t| t.allow_lock);
        match self.client.apply_profile(&draft, allow_lock, true) {
            Ok(_) => {
                *self.applied_profile.borrow_mut() = draft;
                self.show_toast("Applied tuning settings (confirm within timeout)");
                self.refresh(false, false, true);
            }
            Err(err) => self.show_toast(&err),
        }
    }

    fn trigger_save(&self) {
        if self.has_unapplied_edits() {
            self.show_toast("Apply changes before saving to profile");
            self.sync_action_sensitivity();
            return;
        }
        match self.client.save_active_profile() {
            Ok(()) => {
                self.show_toast("Saved active profile settings");
                self.refresh(false, true, true);
            }
            Err(err) => self.show_toast(&err),
        }
    }

    fn trigger_revert(&self) {
        if self.last_dirty.get() {
            match self.client.revert() {
                Ok(()) => {
                    self.show_toast("Reverted to saved profile");
                    self.refresh(false, true, true);
                }
                Err(err) => self.show_toast(&err),
            }
        } else if self.has_unapplied_edits() {
            self.show_toast("Discarded unapplied draft edits");
            self.refresh(false, true, true);
        }
    }
}

/// Builds the main [`adw::ApplicationWindow`] with sidebar navigation, safety banners, and Dashboard.
pub fn build_main_window(
    app: &adw::Application,
    client: Arc<dyn GuiClient>,
) -> adw::ApplicationWindow {
    install_css_provider();

    let initial_fetch = client.fetch_snapshot();
    let initial_snapshot = initial_fetch.as_ref().ok().cloned();
    let initial_active = initial_snapshot
        .as_ref()
        .map(|s| s.active_profile.clone())
        .unwrap_or_default();
    let initial_draft = initial_snapshot
        .as_ref()
        .and_then(|s| s.config.profiles.get(&s.active_profile).cloned())
        .unwrap_or_default();
    let draft_profile = Rc::new(RefCell::new(initial_draft.clone()));
    let applied_profile = Rc::new(RefCell::new(initial_draft));

    // Sidebar list & navigation stack
    let stack = gtk4::Stack::builder()
        .transition_type(gtk4::StackTransitionType::Crossfade)
        .transition_duration(150)
        .vexpand(true)
        .hexpand(true)
        .build();

    let sidebar_list = gtk4::ListBox::builder()
        .selection_mode(gtk4::SelectionMode::Single)
        .css_classes(["navigation-sidebar"])
        .build();

    for item in SIDEBAR_ITEMS {
        let row_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(10)
            .margin_top(8)
            .margin_bottom(8)
            .margin_start(6)
            .margin_end(6)
            .build();
        let icon = gtk4::Image::from_icon_name(item.icon_name);
        let label = gtk4::Label::builder().label(item.title).xalign(0.0).build();
        row_box.append(&icon);
        row_box.append(&label);
        let row = gtk4::ListBoxRow::builder().child(&row_box).build();
        sidebar_list.append(&row);
    }

    let sidebar_scroll = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .vexpand(true)
        .child(&sidebar_list)
        .build();
    let sidebar_header = adw::HeaderBar::builder()
        .show_end_title_buttons(false)
        .build();
    let sidebar_toolbar = adw::ToolbarView::new();
    sidebar_toolbar.add_top_bar(&sidebar_header);
    sidebar_toolbar.set_content(Some(&sidebar_scroll));

    let sidebar_page = adw::NavigationPage::builder()
        .title("linvolt")
        .child(&sidebar_toolbar)
        .build();

    // Header bar controls
    let profile_list_model = gtk4::StringList::new(&[]);
    let profile_dropdown =
        gtk4::DropDown::new(Some(profile_list_model.clone()), gtk4::Expression::NONE);
    profile_dropdown.set_valign(gtk4::Align::Center);
    profile_dropdown.set_tooltip_text(Some("Select active tuning profile"));

    let status_pill = gtk4::Label::builder()
        .label("Connected")
        .valign(gtk4::Align::Center)
        .css_classes(["status-pill"])
        .build();

    let apply_btn = gtk4::Button::builder()
        .label("Apply")
        .tooltip_text("No pending edits to apply")
        .build();
    let save_btn = gtk4::Button::builder()
        .label("Save")
        .tooltip_text("Persist active settings to profile configuration (Ctrl+S)")
        .build();
    let revert_btn = gtk4::Button::builder()
        .label("Revert")
        .tooltip_text("Discard transient edits and restore saved profile (Ctrl+Z)")
        .build();

    let content_header = adw::HeaderBar::new();
    content_header.pack_start(&profile_dropdown);
    content_header.pack_start(&status_pill);
    content_header.pack_end(&apply_btn);
    content_header.pack_end(&save_btn);
    content_header.pack_end(&revert_btn);

    // Safety banners above content
    let safe_mode_banner = adw::Banner::builder()
        .title("Safe Mode Active — Hardware writes are blocked following an unconfirmed apply or crash")
        .button_label("Exit Safe Mode")
        .revealed(false)
        .build();
    safe_mode_banner.add_css_class("error");

    let watchdog_banner = adw::Banner::builder()
        .title("Confirm new settings — reverting in 15s")
        .button_label("Confirm Changes")
        .revealed(false)
        .hexpand(true)
        .build();
    let revert_now_btn = gtk4::Button::builder()
        .label("Revert Now")
        .valign(gtk4::Align::Center)
        .margin_end(12)
        .css_classes(["destructive-action"])
        .build();
    let watchdog_row = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .visible(false)
        .css_classes(["banner-warning"])
        .build();
    watchdog_row.append(&watchdog_banner);
    watchdog_row.append(&revert_now_btn);

    // Late-bound controller holder for Dashboard clear-limits callback
    let controller_slot: Rc<RefCell<Option<WindowController>>> = Rc::new(RefCell::new(None));
    let dashboard_view = {
        let slot = Rc::clone(&controller_slot);
        DashboardView::new(move || {
            if let Some(ctrl) = slot.borrow().as_ref() {
                match ctrl.client.clear_limit_reasons() {
                    Ok(()) => {
                        ctrl.show_toast("Cleared latched throttling flags");
                        ctrl.refresh(false, false, true);
                    }
                    Err(err) => ctrl.show_toast(&err),
                }
            }
        })
    };
    let fivr_view = {
        let slot = Rc::clone(&controller_slot);
        FivrView::new(Rc::clone(&draft_profile), move || {
            if let Some(ctrl) = slot.borrow().as_ref() {
                ctrl.sync_action_sensitivity();
            }
        })
    };
    let tpl_view = {
        let slot = Rc::clone(&controller_slot);
        TplView::new(Rc::clone(&draft_profile), move || {
            if let Some(ctrl) = slot.borrow().as_ref() {
                ctrl.sync_action_sensitivity();
            }
        })
    };
    let throttling_view = {
        let slot = Rc::clone(&controller_slot);
        ThrottlingView::new(Rc::clone(&draft_profile), move || {
            if let Some(ctrl) = slot.borrow().as_ref() {
                ctrl.sync_action_sensitivity();
            }
        })
    };
    let benchmark_view = BenchmarkView::new();
    let profiles_view = {
        let slot = Rc::clone(&controller_slot);
        let import_slot = Rc::clone(&controller_slot);
        ProfilesView::new(
            Arc::clone(&client),
            move |message, should_refresh, reset_draft| {
                if let Some(ctrl) = slot.borrow().as_ref() {
                    if !message.is_empty() {
                        ctrl.show_toast(message);
                    }
                    if should_refresh {
                        ctrl.refresh(false, reset_draft, true);
                    }
                }
            },
            move |profile, message| {
                if let Some(ctrl) = import_slot.borrow().as_ref() {
                    ctrl.load_imported_profile(profile, message);
                }
            },
        )
    };

    stack.add_named(dashboard_view.widget(), Some("dashboard"));
    stack.add_named(fivr_view.widget(), Some("voltage"));
    stack.add_named(tpl_view.widget(), Some("power"));
    stack.add_named(throttling_view.widget(), Some("thermal"));
    stack.add_named(benchmark_view.widget(), Some("benchmark"));
    stack.add_named(profiles_view.widget(), Some("profiles"));

    let content_body = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(0)
        .build();
    content_body.append(&safe_mode_banner);
    content_body.append(&watchdog_row);
    content_body.append(&stack);

    let content_toolbar = adw::ToolbarView::new();
    content_toolbar.add_top_bar(&content_header);
    content_toolbar.set_content(Some(&content_body));

    let toast_overlay = adw::ToastOverlay::new();
    toast_overlay.set_child(Some(&content_toolbar));

    let content_page = adw::NavigationPage::builder()
        .title("Dashboard")
        .child(&toast_overlay)
        .build();

    let split_view = adw::NavigationSplitView::new();
    split_view.set_min_sidebar_width(210.0);
    split_view.set_max_sidebar_width(260.0);
    split_view.set_sidebar(Some(&sidebar_page));
    split_view.set_content(Some(&content_page));

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("linvolt")
        .default_width(1180)
        .default_height(780)
        .content(&split_view)
        .build();

    let breakpoint = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        720.0,
        adw::LengthUnit::Sp,
    ));
    breakpoint.add_setter(&split_view, "collapsed", Some(&true.to_value()));
    window.add_breakpoint(breakpoint);

    let apply_action = gtk4::gio::SimpleAction::new("apply", None);
    let save_action = gtk4::gio::SimpleAction::new("save", None);
    let revert_action = gtk4::gio::SimpleAction::new("revert", None);

    let controller = WindowController {
        client,
        draft_profile,
        applied_profile,
        last_active_profile: Rc::new(RefCell::new(initial_active)),
        last_dirty: Rc::new(Cell::new(
            initial_snapshot.as_ref().map(|s| s.dirty).unwrap_or(false),
        )),
        last_watchdog_active: Rc::new(Cell::new(
            initial_snapshot
                .as_ref()
                .map(|s| s.watchdog_active)
                .unwrap_or(false),
        )),
        last_snapshot: Rc::new(RefCell::new(initial_snapshot.clone())),
        disconnected: Rc::new(Cell::new(initial_fetch.is_err())),
        is_syncing_dropdown: Rc::new(Cell::new(false)),
        profile_list_model,
        profile_dropdown,
        status_pill,
        apply_btn,
        save_btn,
        revert_btn,
        apply_action: apply_action.clone(),
        save_action: save_action.clone(),
        revert_action: revert_action.clone(),
        safe_mode_banner,
        watchdog_row,
        watchdog_banner,
        toast_overlay,
        dashboard_view,
        fivr_view,
        tpl_view,
        throttling_view,
        benchmark_view,
        profiles_view,
    };
    *controller_slot.borrow_mut() = Some(controller.clone());

    match initial_fetch {
        Ok(ref snap) => controller.sync_from_snapshot(snap, true, true),
        Err(ref err) => {
            controller.sync_action_sensitivity();
            controller.dashboard_view.show_disconnected(err);
            controller.show_toast(err);
        }
    }

    // Keyboard shortcuts: Ctrl+1..6 view navigation, Ctrl+Return apply, Ctrl+S save, Ctrl+Z revert
    for (idx, item) in SIDEBAR_ITEMS.iter().enumerate() {
        let action_name = format!("view-{}", idx + 1);
        let accel = format!("<Control>{}", idx + 1);
        let view_action = gtk4::gio::SimpleAction::new(&action_name, None);
        let sidebar_ref = sidebar_list.clone();
        let stack_ref = stack.clone();
        let content_page_ref = content_page.clone();
        let split_ref = split_view.clone();
        let item_id = item.id;
        let item_title = item.title;
        view_action.connect_activate(move |_, _| {
            if let Some(row) = sidebar_ref.row_at_index(idx as i32) {
                sidebar_ref.select_row(Some(&row));
            }
            stack_ref.set_visible_child_name(item_id);
            content_page_ref.set_title(item_title);
            split_ref.set_show_content(true);
        });
        window.add_action(&view_action);
        app.set_accels_for_action(&format!("win.{action_name}"), &[&accel]);
    }

    {
        let ctrl = controller.clone();
        apply_action.connect_activate(move |_, _| ctrl.trigger_apply());
    }
    window.add_action(&apply_action);
    app.set_accels_for_action("win.apply", &["<Control>Return"]);

    {
        let ctrl = controller.clone();
        save_action.connect_activate(move |_, _| ctrl.trigger_save());
    }
    window.add_action(&save_action);
    app.set_accels_for_action("win.save", &["<Control>s"]);

    {
        let ctrl = controller.clone();
        revert_action.connect_activate(move |_, _| ctrl.trigger_revert());
    }
    window.add_action(&revert_action);
    app.set_accels_for_action("win.revert", &["<Control>z"]);

    // Sidebar selection -> switch stack page & update content title
    {
        let stack_ref = stack.clone();
        let content_page_ref = content_page.clone();
        let split_ref = split_view.clone();
        sidebar_list.connect_row_selected(move |_, row_opt| {
            if let Some(row) = row_opt {
                let idx = row.index();
                if idx >= 0 {
                    if let Some(item) = SIDEBAR_ITEMS.get(idx as usize) {
                        stack_ref.set_visible_child_name(item.id);
                        content_page_ref.set_title(item.title);
                        split_ref.set_show_content(true);
                    }
                }
            }
        });
    }
    if let Some(first_row) = sidebar_list.row_at_index(0) {
        sidebar_list.select_row(Some(&first_row));
    }

    // Profile dropdown switch
    {
        let ctrl = controller.clone();
        ctrl.profile_dropdown
            .clone()
            .connect_selected_notify(move |dd| {
                if ctrl.is_syncing_dropdown.get() {
                    return;
                }
                let selected = dd.selected();
                let Some(name) = ctrl.profile_list_model.string(selected) else {
                    return;
                };
                let profile_name = name.to_string();
                match ctrl.client.set_profile(&profile_name, false) {
                    Ok(_) => {
                        ctrl.show_toast(&format!("Switched to profile '{profile_name}'"));
                        ctrl.refresh(false, true, true);
                    }
                    Err(err) => {
                        ctrl.show_toast(&err);
                        ctrl.refresh(false, false, true);
                    }
                }
            });
    }

    // Apply button
    {
        let ctrl = controller.clone();
        ctrl.apply_btn
            .clone()
            .connect_clicked(move |_| ctrl.trigger_apply());
    }

    // Save button
    {
        let ctrl = controller.clone();
        ctrl.save_btn
            .clone()
            .connect_clicked(move |_| ctrl.trigger_save());
    }

    // Revert button
    {
        let ctrl = controller.clone();
        ctrl.revert_btn
            .clone()
            .connect_clicked(move |_| ctrl.trigger_revert());
    }

    // Safe Mode banner: Exit Safe Mode
    {
        let ctrl = controller.clone();
        ctrl.safe_mode_banner
            .clone()
            .connect_button_clicked(move |_| match ctrl.client.clear_safe_mode() {
                Ok(()) => {
                    ctrl.show_toast("Safe Mode cleared");
                    ctrl.refresh(false, true, true);
                }
                Err(err) => ctrl.show_toast(&err),
            });
    }

    // Watchdog banner: Confirm Changes
    {
        let ctrl = controller.clone();
        ctrl.watchdog_banner
            .clone()
            .connect_button_clicked(move |_| match ctrl.client.confirm_apply() {
                Ok(()) => {
                    ctrl.last_watchdog_active.set(false);
                    ctrl.show_toast("Confirmed new settings");
                    ctrl.refresh(false, false, true);
                }
                Err(err) => ctrl.show_toast(&err),
            });
    }

    // Watchdog banner: Revert Now
    {
        let ctrl = controller.clone();
        revert_now_btn.connect_clicked(move |_| match ctrl.client.revert() {
            Ok(()) => {
                ctrl.show_toast("Reverted unconfirmed settings");
                ctrl.refresh(false, true, true);
            }
            Err(err) => ctrl.show_toast(&err),
        });
    }

    // 1-second polling loop (paused whenever !window.is_active())
    {
        let window_weak = window.downgrade();
        let ctrl = controller;
        glib::timeout_add_local(Duration::from_secs(1), move || {
            let Some(win) = window_weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if !win.is_active() {
                return glib::ControlFlow::Continue;
            }
            let _ = ctrl.client.tick();
            ctrl.refresh(true, false, false);
            glib::ControlFlow::Continue
        });
    }

    window
}

fn install_css_provider() {
    thread_local! {
        static CSS_INSTALLED: Cell<bool> = const { Cell::new(false) };
    }
    CSS_INSTALLED.with(|installed| {
        if installed.get() {
            return;
        }
        if let Some(display) = gtk4::gdk::Display::default() {
            let provider = gtk4::CssProvider::new();
            provider.load_from_string(STYLE_CSS);
            gtk4::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
            installed.set(true);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::MockGuiClient;

    #[test]
    fn format_status_pill_prioritizes_safe_mode_and_dirty() {
        let client = MockGuiClient::new();
        let mut snap = client.fetch_snapshot().unwrap();
        assert_eq!(format_status_pill(&snap), "Mock");

        snap.is_mock = false;
        assert_eq!(format_status_pill(&snap), "Connected");

        snap.dirty = true;
        assert_eq!(format_status_pill(&snap), "Unsaved");

        snap.safe_mode = true;
        assert_eq!(format_status_pill(&snap), "Safe Mode");
    }

    #[test]
    fn format_watchdog_title_formats_countdown_cleanly() {
        assert_eq!(
            format_watchdog_title(12),
            "Confirm new settings — reverting in 12s"
        );
    }

    #[test]
    fn should_emit_disconnect_toast_prevents_poll_spam() {
        // Connected -> disconnected transition emits once
        assert!(should_emit_disconnect_toast(false, false));
        // Repeated polling while disconnected suppresses toast
        assert!(!should_emit_disconnect_toast(true, false));
        // Explicit user action forces toast even when already disconnected
        assert!(should_emit_disconnect_toast(true, true));
    }

    #[test]
    fn format_status_pill_with_draft_shows_unsaved_draft_before_dirty() {
        let client = MockGuiClient::new();
        let mut snap = client.fetch_snapshot().unwrap();
        assert_eq!(format_status_pill_with_draft(&snap, true), "Unsaved Draft");

        snap.dirty = true;
        assert_eq!(format_status_pill_with_draft(&snap, false), "Unsaved");
        assert_eq!(format_status_pill_with_draft(&snap, true), "Unsaved Draft");

        snap.safe_mode = true;
        assert_eq!(format_status_pill_with_draft(&snap, true), "Safe Mode");
    }

    #[test]
    fn has_unapplied_edits_detects_profile_divergence() {
        use linvolt_core::fivr::VoltagePlane;

        let applied = Profile::default();
        let mut draft = applied.clone();
        assert!(!has_unapplied_edits(&draft, &applied));

        draft.fivr.insert(VoltagePlane::Core, -50.0);
        assert!(has_unapplied_edits(&draft, &applied));
    }

    #[test]
    fn compute_save_revert_sensitivity_enforces_apply_before_save_flow() {
        // Safe Mode disables both Save and Revert
        assert_eq!(
            compute_save_revert_sensitivity(true, true, true),
            (false, false)
        );
        assert_eq!(
            compute_save_revert_sensitivity(true, true, false),
            (false, false)
        );

        // Clean state: nothing to save or revert
        assert_eq!(
            compute_save_revert_sensitivity(false, false, false),
            (false, false)
        );

        // Unapplied slider edits only: Save disabled (must Apply first), Revert enabled
        assert_eq!(
            compute_save_revert_sensitivity(false, false, true),
            (false, true)
        );

        // Daemon dirty + unapplied further edits: Save disabled until Apply, Revert enabled
        assert_eq!(
            compute_save_revert_sensitivity(false, true, true),
            (false, true)
        );

        // Daemon dirty + draft matches applied: both Save and Revert enabled
        assert_eq!(
            compute_save_revert_sensitivity(false, true, false),
            (true, true)
        );
    }

    #[test]
    fn compute_apply_sensitivity_requires_unapplied_edits_and_no_safe_mode() {
        assert!(!compute_apply_sensitivity(false, false));
        assert!(compute_apply_sensitivity(false, true));
        assert!(!compute_apply_sensitivity(true, false));
        assert!(!compute_apply_sensitivity(true, true));
    }

    #[test]
    fn should_reset_draft_handles_watchdog_expiry_even_when_dirty_stays_true() {
        // Steady polling with no transitions
        assert!(!should_reset_draft(
            false, "Balanced", "Balanced", true, true, true, true
        ));

        // Watchdog expiry (true -> false) resets draft even if dirty stays true
        assert!(should_reset_draft(
            false, "Balanced", "Balanced", true, true, true, false
        ));

        // Profile change or dirty cleared or explicit force_reset also reset
        assert!(should_reset_draft(
            false,
            "Balanced",
            "Performance",
            false,
            false,
            false,
            false
        ));
        assert!(should_reset_draft(
            false, "Balanced", "Balanced", true, false, false, false
        ));
        assert!(should_reset_draft(
            true, "Balanced", "Balanced", false, false, false, false
        ));
    }
}
