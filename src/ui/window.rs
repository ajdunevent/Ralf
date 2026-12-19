//! Top-level window.
//!
//! The sidebar holds two things: a "Devices" page showing only saved devices
//! (`saved_devices.rs`), verified quickly at launch and never rescanned from scratch,
//! and an `AdwBottomSheet` (opened by "Find my Roku") that runs an SSDP/subnet-scan
//! search and lets you add what it finds. A bottom sheet slides discovery up over the
//! Devices list instead of navigating away, and being persistent it keeps scan
//! results across opens (see `discover_sheet_content`).

use adw::prelude::*;
use gtk::glib;
use gtk::pango;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::mpsc;

/// The currently selected device. Shared between the sidebar (which sets it on row
/// activation) and the remote page's buttons (which read it to send commands, start
/// Private Listening, or look up Fave assignments). `None` until a device is picked.
///
/// Carries `usn` alongside `ip`/`name` as the stable per-device key for Fave buttons:
/// IP is not stable across DHCP renewals, which is why `saved_devices` and
/// `favorite_apps` are keyed by USN.
#[derive(Debug, Clone)]
struct SelectedDeviceInfo {
    ip: String,
    name: String,
    usn: String,
}

type SelectedDevice = Rc<RefCell<Option<SelectedDeviceInfo>>>;

/// `AdwActionRow`'s title/subtitle interpret Pango markup by default; a name
/// containing a raw `&` (e.g. "AT&T TV", "Tubi: Movies & TV") breaks markup parsing.
/// Every ActionRow title/subtitle set from Roku-provided text goes through this
/// first.
fn escape_markup(text: &str) -> String {
    glib::markup_escape_text(text).to_string()
}

/// Reverses `escape_markup` where an escaped title/subtitle is read back
/// (`saved_devices_page`'s row-activated handler reads the device name off the row).
/// Specific entities first and `&amp;` last, so an escaped ampersand is not
/// unescaped twice.
fn unescape_markup(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

pub fn build_window(app: &adw::Application) -> adw::ApplicationWindow {
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Ralf")
        .default_width(420)
        .default_height(720)
        // A minimum size is required: GTK warns "does not have a minimum size, set the
        // 'width-request' and 'height-request' properties to specify it" otherwise.
        // width_request stays below width_breakpoint's 720px collapse threshold so the
        // window can shrink enough to trigger it. height_request is a reasonable minimum,
        // not tied to a scaling threshold (`ScaleRegistry` handles continuous content
        // scaling; see that struct).
        .width_request(360)
        .height_request(600)
        .build();

    let selected: SelectedDevice = Rc::new(RefCell::new(None));

    let split_view = adw::NavigationSplitView::builder()
        .min_sidebar_width(260.0)
        .max_sidebar_width(340.0)
        .sidebar_width_fraction(0.38)
        .build();

    // Created here rather than in saved_devices_page: remote_page's device-status-row
    // also needs it, to mirror the sidebar's status dot for the selected device (see
    // spawn_device_status_mirror) instead of running a second reachability check.
    let status_icons: StatusIcons = Rc::new(RefCell::new(std::collections::HashMap::new()));

    // Built before the sidebar so saved_devices_page can be given the Fave button
    // handles, letting a device selection refresh them at once (see
    // refresh_fave_buttons_now) rather than after spawn_fave_button_refresher's next
    // poll, which briefly showed the previous device's Fave buttons on every switch.
    let handles = remote_page(&window, selected.clone(), split_view.clone());
    let remote_nav_page = handles.page.clone();
    // Cloned before `handles` moves into saved_devices_page; needed again by the
    // close-request cleanup handler.
    let listening_toggle_for_close = handles.listening_toggle.clone();
    spawn_device_status_mirror(handles.device_status_dot.clone(), selected.clone(), status_icons.clone());
    // Covers what spawn_device_connect_attempt does not: that runs only at selection.
    // This watches for a connected, actively viewed device dropping out with no
    // navigation event to hook. See its doc comment for the state machine (the delayed
    // "one more check", and why it hands off to spawn_device_connect_attempt).
    spawn_active_remote_watchdog(
        handles.content_stack.clone(),
        handles.unreachable_dots_anim.clone(),
        status_icons.clone(),
        selected.clone(),
        handles.notification_session.clone(),
        handles.keyboard_toggle.clone(),
        handles.text_entry.clone(),
        handles.syncing_from_roku.clone(),
        handles.play_pause_button.clone(),
        handles.has_open_text_field.clone(),
        handles.user_revealed.clone(),
        handles.power_widget.clone(),
        handles.volume_widget.clone(),
        handles.listening_toggle.clone(),
        handles.mic.clone(),
    );

    let sidebar_nav = adw::NavigationView::new();
    sidebar_nav.push(&saved_devices_page(
        selected.clone(),
        split_view.clone(),
        handles,
        status_icons,
    ));

    let sidebar_wrapper = adw::NavigationPage::builder()
        .title("Saved Devices")
        .child(&sidebar_nav)
        .build();

    split_view.set_sidebar(Some(&sidebar_wrapper));
    split_view.set_content(Some(&remote_nav_page));

    // Collapse to a single pane when the window is too narrow for the uncollapsed split
    // view. Its minimum width is min_sidebar_width (260) + the remote page's minimum
    // content width (driven by the d-pad grid) + split view chrome. It measured ~626px
    // with a d-pad of 3 uniform 86px circular buttons (Adwaita reports it if the
    // breakpoint is set below the true minimum: "AdwNavigationSplitView exceeds
    // AdwApplicationWindow width: requested NNN px"). The bullet-shaped d-pad made
    // left/right 110px wide, adding roughly 36px (~662px), close to the old 660px
    // threshold. 720px is a margin above that, not a measurement; re-measure the same
    // way if it proves too tight or the d-pad size changes.
    let width_breakpoint = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        720.0,
        adw::LengthUnit::Px,
    ));
    width_breakpoint.add_setter(&split_view, "collapsed", Some(&true.to_value()));
    window.add_breakpoint(width_breakpoint);

    // Tears down a running Private Listening session (including the
    // mobile-sas-disconnect request, listening.rs) on app close, not only on toggle-off
    // or device switch; otherwise quitting would abandon the connection.
    // `cleanup_started` stops this handler re-triggering itself: the delayed close below
    // calls `window.close()` again, which re-emits this signal.
    let cleanup_started: Rc<RefCell<bool>> = Rc::new(RefCell::new(false));
    window.connect_close_request(move |window| {
        if listening_toggle_for_close.is_active() && !*cleanup_started.borrow() {
            *cleanup_started.borrow_mut() = true;
            // Reuses the toggle's off-path (see the device-switch fix above).
            listening_toggle_for_close.set_active(false);
            // ListeningHandle::stop() does not block: it signals the background task and returns
            // before the disconnect message is sent. Closing the window immediately would likely
            // kill the process before that send reaches the network. This short fixed delay is a
            // tradeoff, not a guarantee; bad timing can still lose the message.
            let window = window.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(300), move || {
                window.close();
            });
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });

    window.set_content(Some(&split_view));
    window
}



/// Maps a saved device's USN to its reachability-dot `gtk::Image`, so
/// `spawn_saved_devices_check` can update the right dot without traversing row
/// children.
type StatusIcons = Rc<RefCell<std::collections::HashMap<String, gtk::Image>>>;

fn saved_devices_page(
    selected: SelectedDevice,
    split_view: adw::NavigationSplitView,
    handles: RemotePageHandles,
    status_icons: StatusIcons,
) -> adw::NavigationPage {
    let fave_buttons = handles.fave_buttons;
    let power_widget = handles.power_widget;
    let device_name_label = handles.device_name_label;
    let listening_toggle = handles.listening_toggle;
    let keyboard_toggle = handles.keyboard_toggle;
    let mic = handles.mic;
    let text_entry = handles.text_entry;
    let syncing_from_roku = handles.syncing_from_roku;
    let notification_session = handles.notification_session;
    let play_pause_button = handles.play_pause_button;
    let has_open_text_field = handles.has_open_text_field;
    let user_revealed = handles.user_revealed;
    let volume_widget = handles.volume_widget;
    let content_stack = handles.content_stack;
    let unreachable_dots_anim = handles.unreachable_dots_anim;
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .css_classes(vec!["boxed-list".to_string()])
        .name("saved-devices-list")
        .build();

    // The endcap must exist before any device rows are added: append_saved_row (via
    // insert_before_endcap) inserts right before the last row, assumed to be the endcap.
    // Without it each new row goes before the previously added one, reversing the
    // display order on every launch (A, B, C loads as C, B, A); the saved file was never
    // wrong.
    //
    // An invisible endcap row, always last, absorbs leftover vertical space (so the last
    // real row does not stretch to fill a tall window) and is the only way to drop
    // something as the new last item: every other drop target inserts the dragged row
    // above itself.
    append_endcap_drop_zone(&list);

    for device in crate::saved_devices::load() {
        append_saved_row(&list, device, status_icons.clone());
    }

    spawn_saved_devices_poller(list.clone(), status_icons.clone());

    list.connect_row_activated({
        let selected = selected.clone();
        let split_view = split_view.clone();
        let fave_buttons = fave_buttons.clone();
        let power_widget = power_widget.clone();
        let volume_widget = volume_widget.clone();
        let device_name_label = device_name_label.clone();
        let listening_toggle = listening_toggle.clone();
        let keyboard_toggle = keyboard_toggle.clone();
        let mic = mic.clone();
        let text_entry = text_entry.clone();
        let syncing_from_roku = syncing_from_roku.clone();
        let notification_session = notification_session.clone();
        let play_pause_button = play_pause_button.clone();
        let has_open_text_field = has_open_text_field.clone();
        let content_stack = content_stack.clone();
        let unreachable_dots_anim = unreachable_dots_anim.clone();
        let status_icons = status_icons.clone();
        move |_, row| {
            let Some(action_row) = row.downcast_ref::<adw::ActionRow>() else {
                return;
            };
            // Stops any Private Listening session on the previously selected device before
            // switching, reusing the toggle's off-path (icon reset, CSS, session teardown
            // including mobile-sas-disconnect). Without this, switching devices mid-session left
            // the old one streaming in the background: Private Listening is not tied to the
            // selected device.
            if listening_toggle.is_active() {
                listening_toggle.set_active(false);
            }
            // Device rows' widget_name is the USN (set in append_saved_row for drag-reorder).
            let usn = action_row.widget_name().to_string();
            // Looked up from the saved-devices data, not parsed from the row subtitle, which
            // reads "Model · IP" (or just "IP").
            let ip = crate::saved_devices::load()
                .into_iter()
                .find(|d| d.usn == usn)
                .and_then(|d| d.ip())
                .unwrap_or_default();
            let name = unescape_markup(&action_row.title());
            device_name_label.set_text(&name);
            // Recorded on every open so it survives an abrupt close (see last_device.rs).
            crate::last_device::set(&usn);
            *selected.borrow_mut() = Some(SelectedDeviceInfo { ip: ip.clone(), name: name.clone(), usn: usn.clone() });
            refresh_fave_buttons_now(&fave_buttons, &selected);
            split_view.set_show_content(true);

            // A known-online device (per the sidebar's status dot, kept current by
            // spawn_saved_devices_poller/spawn_saved_devices_check) goes straight to the remote
            // page: a fresh check on a just-confirmed device only adds delay. Anything else
            // (offline, or not checked yet) goes through spawn_device_connect_attempt's
            // loading/unreachable state machine.
            let known_online = status_icons
                .borrow()
                .get(&usn)
                .is_some_and(|dot| dot.has_css_class("status-online"));
            if known_online {
                content_stack.set_visible_child_name("remote");
            } else {
                spawn_device_connect_attempt(
                    content_stack.clone(),
                    unreachable_dots_anim.clone(),
                    selected.clone(),
                    usn,
                    ip.clone(),
                    power_widget.clone(),
                    volume_widget.clone(),
                    listening_toggle.clone(),
                    keyboard_toggle.clone(),
                    mic.clone(),
                    notification_session.clone(),
                    text_entry.clone(),
                    syncing_from_roku.clone(),
                    play_pause_button.clone(),
                    has_open_text_field.clone(),
                    user_revealed.clone(),
                );
            }

            // Development tool: see `listening::sniff_ecp2`. Off by default; runs when this env
            // var is set (e.g. `RALF_SNIFF_ECP2=1 cargo run`). Re-spawned on every selection:
            // simpler than tracking whether one is running, and a stale one for a deselected
            // device disconnects on its own.
            if std::env::var_os("RALF_SNIFF_ECP2").is_some() {
                let ip = ip.clone();
                crate::rt::handle().spawn(crate::listening::sniff_ecp2(ip, name.clone()));
            }

            // Development tool: see `EcpClient::probe_endpoints`. Off by default; runs when this
            // env var is set (e.g. `RALF_PROBE_ENDPOINTS=1 cargo run`).
            if std::env::var_os("RALF_PROBE_ENDPOINTS").is_some() {
                let ip = ip.clone();
                crate::rt::handle().spawn(async move {
                    crate::ecp::EcpClient::new(ip).probe_endpoints().await;
                });
            }

            // Restarts the persistent notifications session (see notifications.rs) for the newly
            // selected device; also reused by spawn_active_remote_watchdog's silent reconnect
            // path (see spawn_notification_session).
            *notification_session.borrow_mut() = None;
            spawn_notification_session(
                ip.clone(),
                name.clone(),
                notification_session.clone(),
                keyboard_toggle.clone(),
                text_entry.clone(),
                syncing_from_roku.clone(),
                play_pause_button.clone(),
                has_open_text_field.clone(),
                user_revealed.clone(),
            );

            // Matches the official Roku app: buttons for capabilities a device lacks (Power,
            // Private Listening, keyboard/text entry, microphone) are hidden, not
            // shown-but-nonfunctional. Power uses `power_button_supported()` (is-tv or
            // supports-tv-power-control; see that method). Keyboard, mic, and Private Listening
            // visibility (not sensitivity, checked below) are gated the same way. All come from
            // one device-info fetch per selection, not cached: it is cheap and a saved device's
            // hardware rarely changes.
            //
            // Also re-run by spawn_device_connect_attempt each time it reaches "remote". A
            // device selected while unreachable has this fetch fail, leaving the widgets at
            // their defaults (visible). A non-TV, non-CEC device reconnecting through the
            // loading/unreachable flow kept showing Power and Volume because nothing re-fetched
            // device_info once it became reachable.
            refresh_capability_gated_widgets(
                ip.clone(),
                power_widget.clone(),
                volume_widget.clone(),
                listening_toggle.clone(),
                keyboard_toggle.clone(),
                mic.clone(),
            );
        }
    });

    // Reopens to the device whose remote was last open (see last_device.rs). Finds the
    // matching row (if still saved) and emits its "activate" keybinding signal, which
    // per GtkListBoxRow makes the parent GtkListBox emit "row-activated", reusing the
    // selection logic connected above. Does nothing on first run or if the saved USN
    // matches no row.
    //
    // Deferred via idle_add_local_once: this function runs before
    // `window.set_content(&split_view)`, so the row's hierarchy is not yet rooted, and
    // activating it that early throws GTK-CRITICAL "gtk_root_get_focus: assertion
    // 'GTK_IS_ROOT (self)' failed". Deferring to the next idle iteration lets
    // set_content run first.
    if let Some(last_usn) = crate::last_device::get() {
        let mut index = 0;
        while let Some(row) = list.row_at_index(index) {
            if row.widget_name() == last_usn {
                glib::idle_add_local_once(move || {
                    // Checks reachability before activating the row, unlike a manual tap. Manually
                    // selecting an offline device is an active choice that merits a loading state and a
                    // "still not there" page; a device that went offline overnight should not greet
                    // every launch with that. Staying on the device list is the goal, so emit_activate
                    // (which starts the loading/remote flow) is called only once reachability is
                    // confirmed.
                    let usn = row.widget_name().to_string();
                    let Some(ip) = crate::saved_devices::load().into_iter().find(|d| d.usn == usn).and_then(|d| d.ip())
                    else {
                        return;
                    };
                    glib::spawn_future_local(async move {
                        if check_reachable(&ip).await {
                            row.emit_activate();
                        }
                    });
                });
                break;
            }
            index += 1;
        }
    }

    // Bottom sheet: "Find my Roku" slides discovery up over the Devices list. The
    // saved-devices list is the sheet's `content` (underneath); the discover UI
    // (`discover_sheet_content`) is its `sheet`.
    let (discover_widget, discover_list, done_button) = discover_sheet_content(list.clone(), status_icons.clone());
    let bottom_sheet = adw::BottomSheet::builder()
        .content(&list)
        .sheet(&discover_widget)
        .show_drag_handle(true)
        .build();
    {
        let bottom_sheet = bottom_sheet.clone();
        done_button.connect_clicked(move |_| {
            bottom_sheet.set_open(false);
        });
    }

    let toolbar = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();
    let info_button = gtk::Button::from_icon_name("help-about-symbolic");
    {
        let dialog_parent = info_button.clone();
        info_button.connect_clicked(move |_| {
            let about = adw::AboutDialog::builder()
                .application_name("Ralf")
                .application_icon("net.dunevent.Ralf")
                .version(env!("CARGO_PKG_VERSION"))
                .comments("Ralf, the Roku App for Linux Folks, is a Roku remote with Private Listening.")
                .developer_name("Ralf contributors")
                .copyright("© 2026 Ralf contributors")
                .website("https://dev.dunevent.net/aj/Ralf")
                .issue_url("https://dev.dunevent.net/aj/Ralf/issues")
                .license_type(gtk::License::Gpl30)
                .build();
            about.add_link("Donate", "https://dunevent.net/donate");
            about.present(Some(&dialog_parent));
        });
    }
    header.pack_start(&info_button);
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&bottom_sheet));

    // The button lives in the bottom sheet's `bottom_bar` slot, not on the outer
    // `toolbar` (add_bottom_bar): that sits below the sheet, so the open sheet would not
    // cover it and the button would stay visible during discovery. As the sheet's
    // bottom_bar it sits in the area the sheet slides up from, so opening covers it (the
    // "mini-bar that expands into a full sheet" pattern in AdwBottomSheet's docs).
    let discover_button = gtk::Button::builder()
        .label("Find my Roku")
        .height_request(44)
        .build();
    discover_button.add_css_class("suggested-action");
    {
        let bottom_sheet = bottom_sheet.clone();
        let list = list.clone();
        let status_icons = status_icons.clone();
        // The scan starts when the sheet is first opened, not at construction, which would
        // scan the network every 20s before anyone asked to discover. AdwBottomSheet is
        // persistent (content survives close), so this happens once per app session and
        // later opens reveal the same running scan and its results.
        let started = Rc::new(RefCell::new(false));
        discover_button.connect_clicked(move |_| {
            if !*started.borrow() {
                *started.borrow_mut() = true;
                spawn_discover_poller(discover_list.clone(), list.clone(), status_icons.clone());
            }
            bottom_sheet.set_open(true);
        });
    }
    let action_bar = gtk::ActionBar::new();
    action_bar.set_center_widget(Some(&discover_button));
    // Set after both exist: the builder chain cannot reference `action_bar` before it is
    // built, and `action_bar`'s click handler needs `bottom_sheet`, so neither can be
    // built in one pass.
    bottom_sheet.set_bottom_bar(Some(&action_bar));

    adw::NavigationPage::builder()
        .title("Saved Devices")
        .child(&toolbar)
        .build()
}

/// Computes `(title, subtitle)` for a saved-device row: title is the location (e.g.
/// "Bedroom") if set, else the name; subtitle is "name · ip", or "ip" if the name is
/// unknown (before the first device-info query). Shared by `append_saved_row` and
/// `spawn_saved_devices_check` so the two stay in sync.
fn saved_device_title_subtitle(device: &crate::discovery::DiscoveredDevice, ip: &str) -> (String, String) {
    let name = device.friendly_name.clone();
    let title = device
        .user_location
        .clone()
        .or_else(|| name.clone())
        .unwrap_or_else(|| ip.to_string());
    let subtitle = match &name {
        Some(name) if !name.trim().is_empty() => format!("{name} · {ip}"),
        _ => ip.to_string(),
    };
    (title, subtitle)
}

/// Builds and appends one saved-device row: a reachability dot (gray until
/// `quick_reverify` confirms it, green after; see
/// `StatusIcons`/`spawn_saved_devices_check`), the device, and a trash button. The
/// trash button needs two clicks: the first arms it (icon/color change, tooltip
/// explaining the second click), the second within 3s removes the device; arming
/// reverts after 3s. No popup confirmation: a device is trivial to re-add.
fn append_saved_row(list: &gtk::ListBox, device: crate::discovery::DiscoveredDevice, status_icons: StatusIcons) {
    let ip = device.ip().unwrap_or_else(|| device.location.clone());
    let (title, subtitle) = saved_device_title_subtitle(&device, &ip);
    let row = adw::ActionRow::builder()
        .title(escape_markup(&title))
        .subtitle(escape_markup(&subtitle))
        .activatable(true)
        .name(device.usn.clone())
        .build();

    // A dedicated drag handle instead of a draggable row, so a tap elsewhere on the row
    // cannot start a drag. Meant as the leftmost prefix; its add_prefix call comes after
    // the status dot's because AdwActionRow prepends each new prefix (adding it first
    // put it right of the dot).
    let handle = gtk::Image::from_icon_name("list-drag-handle-symbolic");
    handle.add_css_class("dim-label");
    handle.set_tooltip_text(Some("Drag to reorder"));

    // "media-record-symbolic" (GNOME's filled-circle "recording" glyph) is used as the
    // reachability dot. Symbolic icons take the foreground color, so the
    // status-online/status-offline CSS classes (main.rs) override it without separate
    // assets.
    let status_dot = gtk::Image::from_icon_name("media-record-symbolic");
    status_dot.add_css_class("status-offline");
    row.add_prefix(&status_dot);
    status_icons.borrow_mut().insert(device.usn.clone(), status_dot);

    row.add_prefix(&handle);

    let trash = gtk::Button::from_icon_name("user-trash-symbolic");
    trash.add_css_class("flat");
    trash.set_tooltip_text(Some("Remove"));

    let armed: Rc<RefCell<bool>> = Rc::new(RefCell::new(false));
    {
        let usn = device.usn.clone();
        let list = list.clone();
        let row = row.clone();
        let armed = armed.clone();
        let status_icons = status_icons.clone();
        trash.connect_clicked(move |btn| {
            if *armed.borrow() {
                crate::saved_devices::remove(&usn);
                // Same USN this device's Fave assignments are keyed under (see favorite_apps.rs).
                // Without this, removing a device left them orphaned, to be inherited by any device
                // that reuses the USN.
                crate::favorite_apps::remove(&usn);
                status_icons.borrow_mut().remove(&usn);
                list.remove(&row);
                return;
            }
            *armed.borrow_mut() = true;
            btn.set_icon_name("edit-delete-symbolic");
            btn.add_css_class("destructive-action");
            btn.set_tooltip_text(Some("Click again to remove"));

            let armed = armed.clone();
            let btn = btn.clone();
            glib::spawn_future_local(async move {
                glib::timeout_future_seconds(3).await;
                if *armed.borrow() {
                    *armed.borrow_mut() = false;
                    btn.set_icon_name("user-trash-symbolic");
                    btn.remove_css_class("destructive-action");
                    btn.set_tooltip_text(Some("Remove"));
                }
            });
        });
    }
    row.add_suffix(&trash);

    setup_drag_reorder(list, &row, &handle, &device.usn);

    insert_before_endcap(list, &row);
}

/// Puts `row` right before the list's endcap (see `append_endcap_drop_zone`) so new
/// rows land among the real devices; the endcap must stay last for its drop target
/// and its `vexpand` leftover-space absorption to keep working. Falls back to a plain
/// append if the list is empty (no endcap yet).
fn insert_before_endcap(list: &gtk::ListBox, row: &(impl IsA<gtk::ListBoxRow> + IsA<gtk::Widget>)) {
    let mut count = 0;
    while list.row_at_index(count).is_some() {
        count += 1;
    }
    if count == 0 {
        list.append(row);
    } else {
        list.insert(row, count - 1);
    }
}

/// An always-last, invisible row that is a valid drop target for "move this device to
/// the end" (see the call site in `saved_devices_page`). `vexpand(true)` lets it, not
/// the last real device row, absorb leftover vertical space.
fn append_endcap_drop_zone(list: &gtk::ListBox) {
    let endcap = gtk::ListBoxRow::builder()
        .selectable(false)
        .activatable(false)
        .vexpand(true)
        .build();
    endcap.set_child(Some(&gtk::Box::new(gtk::Orientation::Vertical, 0)));

    let drop_target = gtk::DropTarget::new(glib::types::Type::STRING, gtk::gdk::DragAction::MOVE);
    {
        let list = list.clone();
        let endcap = endcap.clone();
        drop_target.connect_drop(move |_target, value, _x, _y| {
            let Ok(dragged_usn) = value.get::<String>() else {
                return false;
            };

            let mut index = 0;
            let mut dragged_row = None;
            while let Some(candidate) = list.row_at_index(index) {
                if candidate.widget_name() == dragged_usn {
                    dragged_row = Some(candidate);
                    break;
                }
                index += 1;
            }
            let Some(dragged_row) = dragged_row else {
                return false;
            };

            list.remove(&dragged_row);
            // Insert right before the endcap (fresh index, post-removal, as in the per-row drop
            // handler) so it lands as the last device row with the endcap still last overall.
            list.insert(&dragged_row, endcap.index());

            let mut order = Vec::new();
            let mut i = 0;
            while let Some(r) = list.row_at_index(i) {
                let name = r.widget_name();
                if !name.is_empty() {
                    order.push(name.to_string());
                }
                i += 1;
            }
            crate::saved_devices::reorder(&order);

            true
        });
    }
    endcap.add_controller(drop_target);

    list.append(&endcap);
}

/// Makes `handle` the drag grip and `row` the drop target, so saved devices can be
/// reordered by dragging one row's handle onto another. The dragged data is the row's
/// USN (a plain `String`; GTK's content-provider system handles primitive GLib types
/// natively).
///
/// While dragging over a target, GTK applies `:drop(active)` to that row; main.rs's CSS
/// styles it for `#saved-devices-list` (see there for how and why).
///
/// On drop: the dragged row is removed and reinserted at the target row's index.
/// Removing a row shifts later rows up by one, so inserting at the target's
/// now-current index puts the dragged row immediately above the target and pushes the
/// target down. The new order is persisted (`saved_devices::reorder`).
fn setup_drag_reorder(list: &gtk::ListBox, row: &adw::ActionRow, handle: &gtk::Image, usn: &str) {
    let drag_source = gtk::DragSource::new();
    drag_source.set_actions(gtk::gdk::DragAction::MOVE);
    {
        let usn = usn.to_string();
        drag_source.connect_prepare(move |_source, _x, _y| {
            Some(gtk::gdk::ContentProvider::for_value(&usn.to_value()))
        });
    }
    handle.add_controller(drag_source);

    let drop_target = gtk::DropTarget::new(glib::types::Type::STRING, gtk::gdk::DragAction::MOVE);
    {
        let list = list.clone();
        let target_row = row.clone();
        drop_target.connect_drop(move |_target, value, _x, _y| {
            let Ok(dragged_usn) = value.get::<String>() else {
                return false;
            };
            if dragged_usn == target_row.widget_name() {
                return false; // dropped on itself
            }

            let mut index = 0;
            let mut dragged_row = None;
            while let Some(candidate) = list.row_at_index(index) {
                if candidate.widget_name() == dragged_usn {
                    dragged_row = Some(candidate);
                    break;
                }
                index += 1;
            }
            let Some(dragged_row) = dragged_row else {
                return false;
            };

            list.remove(&dragged_row);
            // Re-query the target's index after removing the dragged row: removal shifts later
            // rows up by one, so the target's index depends on drag direction. Querying here
            // keeps "insert right before (above) the target" correct either way.
            list.insert(&dragged_row, target_row.index());

            let mut order = Vec::new();
            let mut i = 0;
            while let Some(r) = list.row_at_index(i) {
                let name = r.widget_name();
                if !name.is_empty() {
                    order.push(name.to_string());
                }
                i += 1;
            }
            crate::saved_devices::reorder(&order);

            true
        });
    }
    row.add_controller(drop_target);
}

/// Runs `spawn_saved_devices_check` at once, then every 8 seconds while the app runs.
/// Cheap enough to poll regardless of the visible page (a handful of concurrent
/// 800ms-timeout pings, see `discovery::quick_reverify`), as with
/// `spawn_play_state_poller`.
fn spawn_saved_devices_poller(list: gtk::ListBox, status_icons: StatusIcons) {
    glib::spawn_future_local(async move {
        loop {
            spawn_saved_devices_check(list.clone(), status_icons.clone());
            glib::timeout_future_seconds(8).await;
        }
    });
}

/// Launch-time and periodic (via `spawn_saved_devices_poller`) check of saved devices
/// only: no SSDP or subnet scan, a concurrent reachability check against each known
/// IP (`discovery::quick_reverify`, which also refreshes friendly names). Rows show
/// from disk immediately; a saved device stays listed whether or not it responds.
fn spawn_saved_devices_check(list: gtk::ListBox, status_icons: StatusIcons) {
    let saved = crate::saved_devices::load();
    if saved.is_empty() {
        return;
    }

    for image in status_icons.borrow().values() {
        image.remove_css_class("status-online");
        image.add_css_class("status-offline");
    }

    let (found_tx, found_rx) = async_channel::unbounded();
    crate::rt::handle().spawn(async move {
        crate::discovery::quick_reverify(saved, found_tx).await;
    });

    glib::spawn_future_local(async move {
        while let Ok(device) = found_rx.recv().await {
            crate::saved_devices::add(device.clone());

            // Receiving anything here means quick_reverify's ECP query succeeded and the device
            // is reachable, with or without a friendly name, so the dot updates
            // unconditionally.
            if let Some(image) = status_icons.borrow().get(&device.usn) {
                image.remove_css_class("status-offline");
                image.add_css_class("status-online");
            }

            let mut index = 0;
            while let Some(row) = list.row_at_index(index) {
                if row.widget_name() == device.usn {
                    if let Some(action_row) = row.downcast_ref::<adw::ActionRow>() {
                        let ip = device.ip().unwrap_or_else(|| device.location.clone());
                        let (title, subtitle) = saved_device_title_subtitle(&device, &ip);
                        action_row.set_title(&escape_markup(&title));
                        action_row.set_subtitle(&escape_markup(&subtitle));
                    }
                    break;
                }
                index += 1;
            }
        }
    });
}

/// Keeps `device_status_row`'s dot in sync with the sidebar's dot for the selected
/// device, mirroring `status_icons` (kept current by `spawn_saved_devices_poller`
/// every 8s) instead of running a second reachability check. The 1s poll only picks
/// up `status_icons` changes promptly; it does not query the network.
fn spawn_device_status_mirror(status_dot: gtk::Image, selected: SelectedDevice, status_icons: StatusIcons) {
    glib::spawn_future_local(async move {
        loop {
            if let Some(info) = selected.borrow().clone() {
                if let Some(source) = status_icons.borrow().get(&info.usn) {
                    if source.has_css_class("status-online") {
                        status_dot.remove_css_class("status-offline");
                        status_dot.add_css_class("status-online");
                    } else {
                        status_dot.remove_css_class("status-online");
                        status_dot.add_css_class("status-offline");
                    }
                }
            }
            glib::timeout_future_seconds(1).await;
        }
    });
}

/// Watches for the selected device silently dropping out while its remote page is
/// shown. `spawn_device_connect_attempt` does not cover this: it runs only at
/// selection.
///
/// Watches `status_icons` (maintained by `spawn_saved_devices_check`'s 8-second
/// cycle) rather than the header dot (`spawn_device_status_mirror`), which mirrors
/// the same data. The 1s poll catches the online-to-offline edge promptly; deciding
/// what it means waits on the 8-second check.
///
/// Acts only while `content_stack` shows "remote". After a confirmed drop is handed
/// to `spawn_device_connect_attempt`, that function's loading/unreachable pages take
/// over and this does nothing further.
///
/// On the online-to-offline edge, waits about one more cycle of the 8-second check
/// (long enough for a momentary blip to clear). If the next reading is online, it
/// performs the "reconnect steps" `spawn_device_connect_attempt` performs on success
/// (`spawn_notification_session`, `refresh_capability_gated_widgets`) with no
/// loading/unreachable page shown. If still offline, it hands off to
/// `spawn_device_connect_attempt`, including its further three tries and eventual
/// "unreachable" page.
#[allow(clippy::too_many_arguments)]
fn spawn_active_remote_watchdog(
    content_stack: gtk::Stack,
    unreachable_dots: Rc<DotAnimation>,
    status_icons: StatusIcons,
    selected: SelectedDevice,
    notification_session: Rc<RefCell<Option<mpsc::UnboundedSender<crate::notifications::Command>>>>,
    keyboard_toggle: gtk::ToggleButton,
    text_entry: gtk::Entry,
    syncing_from_roku: Rc<RefCell<bool>>,
    play_pause_button: gtk::Image,
    has_open_text_field: Rc<RefCell<bool>>,
    user_revealed: Rc<Cell<bool>>,
    power_widget: gtk::Widget,
    volume_widget: gtk::Widget,
    listening_toggle: gtk::ToggleButton,
    mic: gtk::Button,
) {
    glib::spawn_future_local(async move {
        let is_online = |usn: &str| {
            status_icons.borrow().get(usn).is_some_and(|dot| dot.has_css_class("status-online"))
        };

        // Tracked per usn so switching devices is not misread as a drop: reset to "online"
        // (nothing to react to) when the selected device changes, instead of comparing
        // against a reading from a different device.
        let mut watched_usn: Option<String> = None;
        let mut was_online = true;

        loop {
            glib::timeout_future_seconds(1).await;

            if content_stack.visible_child_name().as_deref() != Some("remote") {
                continue;
            }
            let Some(info) = selected.borrow().clone() else {
                continue;
            };
            if watched_usn.as_deref() != Some(info.usn.as_str()) {
                watched_usn = Some(info.usn.clone());
                was_online = true;
                continue;
            }

            let now_online = is_online(&info.usn);
            if !(was_online && !now_online) {
                was_online = now_online;
                continue;
            }
            was_online = false;

            // The one delay: wait for the next check, not a fresh check invented here.
            glib::timeout_future_seconds(8).await;

            // Re-confirms both the page and the device: either could have changed during the 8s
            // wait.
            if content_stack.visible_child_name().as_deref() != Some("remote") {
                continue;
            }
            let Some(info_now) = selected.borrow().clone() else {
                continue;
            };
            if info_now.usn != info.usn {
                continue;
            }

            if is_online(&info.usn) {
                was_online = true;
                *notification_session.borrow_mut() = None;
                spawn_notification_session(
                    info.ip.clone(),
                    info.name.clone(),
                    notification_session.clone(),
                    keyboard_toggle.clone(),
                    text_entry.clone(),
                    syncing_from_roku.clone(),
                    play_pause_button.clone(),
                    has_open_text_field.clone(),
                    user_revealed.clone(),
                );
                refresh_capability_gated_widgets(
                    info.ip.clone(),
                    power_widget.clone(),
                    volume_widget.clone(),
                    listening_toggle.clone(),
                    keyboard_toggle.clone(),
                    mic.clone(),
                );
            } else {
                spawn_device_connect_attempt(
                    content_stack.clone(),
                    unreachable_dots.clone(),
                    selected.clone(),
                    info.usn.clone(),
                    info.ip.clone(),
                    power_widget.clone(),
                    volume_widget.clone(),
                    listening_toggle.clone(),
                    keyboard_toggle.clone(),
                    mic.clone(),
                    notification_session.clone(),
                    text_entry.clone(),
                    syncing_from_roku.clone(),
                    play_pause_button.clone(),
                    has_open_text_field.clone(),
                    user_revealed.clone(),
                );
            }
        }
    });
}


/// Builds the discover content: `AdwHeaderBar` adapts (hiding the title) when hosted
/// in a bottom sheet with a drag handle, so the same header+toolbar structure works
/// in either context.
///
/// The scan (`spawn_discover_poller`) is not started here: this widget is built once
/// when the bottom sheet is constructed, and scanning every 20s before anyone asked
/// to discover would be wasteful. The caller starts it when the sheet is first opened
/// (see `saved_devices_page`); `AdwBottomSheet` is persistent, so the scan keeps
/// running on later opens instead of resetting.
fn discover_sheet_content(saved_list: gtk::ListBox, status_icons: StatusIcons) -> (gtk::Widget, gtk::ListBox, gtk::Button) {
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .css_classes(vec!["boxed-list".to_string()])
        .build();

    // "Add by IP address" is the list's first row, the manual fallback beside the scan
    // results it is an alternative to. Always index 0: `spawn_discover_poller` preserves
    // index 0 when clearing the list on the "nothing found yet" state (see its doc
    // comment), so the row survives every scan round.
    list.append(&build_add_by_ip_row(saved_list, status_icons));

    let toolbar = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();
    // AdwHeaderBar's docs: it "will also adjust the decoration layout to ensure it
    // always has a close button and nothing else" in this hosting context: an unlabeled
    // automatic "x" that closes the sheet. Disabling both ends removes it in favor of
    // the explicit "Done" button below.
    header.set_show_start_title_buttons(false);
    header.set_show_end_title_buttons(false);
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&list));

    // Returned, not wired here: its click handler calls `bottom_sheet.set_open(false)`,
    // but `bottom_sheet` is built from this function's return value in
    // `saved_devices_page`, so the caller wires the handler once both exist.
    let done_button = gtk::Button::builder().label("Done").height_request(44).build();
    let action_bar = gtk::ActionBar::new();
    action_bar.set_center_widget(Some(&done_button));
    toolbar.add_bottom_bar(&action_bar);

    (toolbar.upcast(), list, done_button)
}

/// The "Add by IP Address" row: a text entry (the placeholder stands in for a label)
/// with a checkmark button to submit. The button and Enter in the entry both go
/// through `submit_add_by_ip`.
fn build_add_by_ip_row(saved_list: gtk::ListBox, status_icons: StatusIcons) -> gtk::ListBoxRow {
    let entry = gtk::Entry::builder()
        .placeholder_text("Add by IP Address")
        .hexpand(true)
        .build();

    let submit_button = gtk::Button::builder()
        .icon_name("object-select-symbolic")
        .valign(gtk::Align::Center)
        .tooltip_text("Add")
        .build();
    submit_button.add_css_class("circular");
    submit_button.add_css_class("suggested-action");

    let row_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .margin_top(8)
        .margin_bottom(8)
        .margin_start(12)
        .margin_end(12)
        .build();
    row_box.append(&entry);
    row_box.append(&submit_button);

    {
        let entry = entry.clone();
        let saved_list = saved_list.clone();
        let status_icons = status_icons.clone();
        submit_button.connect_clicked(move |_| {
            submit_add_by_ip(&entry, saved_list.clone(), status_icons.clone());
        });
    }
    entry.connect_activate(move |entry| {
        submit_add_by_ip(entry, saved_list.clone(), status_icons.clone());
    });

    gtk::ListBoxRow::builder()
        .child(&row_box)
        .activatable(false)
        .selectable(false)
        .build()
}

/// Shared by both ways of submitting `build_add_by_ip_row`'s entry: queries the
/// device at the entered IP and, on success, adds it.
fn submit_add_by_ip(entry: &gtk::Entry, saved_list: gtk::ListBox, status_icons: StatusIcons) {
    let ip = entry.text().trim().to_string();
    if ip.is_empty() {
        return;
    }

    let entry = entry.clone();
    let (tx, rx) = async_channel::bounded(1);
    crate::rt::handle().spawn(async move {
        let result = crate::ecp::EcpClient::new(ip.clone()).device_info().await.map(|info| (ip, info));
        let _ = tx.send(result).await;
    });
    glib::spawn_future_local(async move {
        match rx.recv().await {
            Ok(Ok((ip, info))) => {
                let device = crate::discovery::DiscoveredDevice {
                    location: format!("http://{ip}:8060/"),
                    usn: format!("uuid:roku:ecp:{}", info.serial_number),
                    friendly_name: (!info.name().trim().is_empty()).then(|| info.name().to_string()),
                    user_location: info.location().map(str::to_string),
                    model_name: (!info.model_name.trim().is_empty()).then(|| info.model_name.clone()),
                };
                // saved_devices::add dedupes on disk (updates the entry by USN), but
                // append_saved_row builds and appends a row unconditionally. Without this guard,
                // adding by IP a device that SSDP or an earlier add already listed (a real case: the
                // USN built above matches ECP's USN format per Roku's SDK docs) shows up twice in
                // the UI though saved_devices.json has no duplicate. Same `row.widget_name() == usn`
                // lookup as the startup last-device restore.
                let already_listed = {
                    let mut index = 0;
                    let mut found = false;
                    while let Some(row) = saved_list.row_at_index(index) {
                        if row.widget_name() == device.usn {
                            found = true;
                            break;
                        }
                        index += 1;
                    }
                    found
                };
                crate::saved_devices::add(device.clone());
                if !already_listed {
                    append_saved_row(&saved_list, device, status_icons.clone());
                }
                // Cleared only on success, so a failed entry can be corrected or retried without
                // retyping.
                entry.set_text("");
            }
            Ok(Err(err)) => {
                tracing::warn!(%err, "could not reach device at the entered IP");
            }
            Err(_) => {}
        }
    });
}

/// Runs a scan at once, then every 20 seconds while the Discover UI exists. 20s, much
/// longer than the Devices screen's 8s, because a scan can be expensive: the
/// subnet-scan fallback can attempt TCP connections to up to 1024 addresses and take
/// several seconds. Awaiting `run_full_discovery` before starting the next countdown
/// prevents overlapping scans.
///
/// `seen` and `any_shown` persist across rounds while the page is open: `seen` so a
/// device found earlier is not treated as new when a later SSDP sweep rediscovers it;
/// `any_shown` so once a device is listed, later rounds amend the list instead of
/// clearing it and flashing "Searching for devices…". Only the "nothing found yet"
/// state is cleared each round.
fn spawn_discover_poller(list: gtk::ListBox, saved_list: gtk::ListBox, status_icons: StatusIcons) {
    glib::spawn_future_local(async move {
        let mut seen: HashSet<String> = HashSet::new();
        let mut any_shown = false;

        loop {
            let status_row = if !any_shown {
                // Starts at index 1: index 0 is the persistent "Add by IP Address" row from
                // `discover_sheet_content`; this pass clears stale discovery results only.
                while let Some(row) = list.row_at_index(1) {
                    list.remove(&row);
                }
                let status_row = adw::ActionRow::builder()
                    .title("Searching for devices…")
                    .build();
                list.append(&status_row);
                Some(status_row)
            } else {
                None
            };

            run_full_discovery(
                list.clone(),
                status_row,
                saved_list.clone(),
                status_icons.clone(),
                &mut seen,
                &mut any_shown,
            )
            .await;

            glib::timeout_future_seconds(20).await;
        }
    });
}

/// `status_row` is `Some` only on a round that started from "nothing found yet" (see
/// `spawn_discover_poller`): the placeholder to remove when (if) this round finds its
/// first new device. `None` on later rounds, which must not touch the list unless there
/// is something new to add.
async fn run_full_discovery(
    list: gtk::ListBox,
    status_row: Option<adw::ActionRow>,
    saved_list: gtk::ListBox,
    status_icons: StatusIcons,
    seen: &mut HashSet<String>,
    any_shown: &mut bool,
) {
    let (found_tx, found_rx) = async_channel::unbounded();
    crate::rt::handle().spawn(async move {
        crate::discovery::discover_with_fallback(Duration::from_secs(5), found_tx).await;
    });

    let mut status_row = status_row;

    while let Ok(device) = found_rx.recv().await {
        if !seen.insert(device.usn.clone()) {
            continue;
        }
        if crate::saved_devices::contains(&device.usn) {
            // Already saved: hidden from Discover, since it is on the Devices page.
            continue;
        }
        *any_shown = true;
        if let Some(row) = status_row.take() {
            list.remove(&row);
        }
        append_discovered_row(&list, device, saved_list.clone(), status_icons.clone());
    }

    // Reached only on a round that started from "nothing found yet" and still found
    // nothing new. A later round with nothing new leaves the populated list alone.
    if let Some(row) = status_row.take() {
        list.remove(&row);
        // One message covers "found nothing" and "found things, all already saved": nothing
        // new to add either way.
        let row = adw::ActionRow::builder()
            .title("No new devices found")
            .subtitle("Check the device is powered on and on the same network")
            .build();
        list.append(&row);
    }
}

/// One discovery-result row for a device that isn't saved (`run_full_discovery`
/// filters saved devices out; they are hidden from Discover). Selecting it saves the
/// device, appends it to the saved-devices list, and removes this row.
fn append_discovered_row(
    list: &gtk::ListBox,
    device: crate::discovery::DiscoveredDevice,
    saved_list: gtk::ListBox,
    status_icons: StatusIcons,
) {
    let ip = device.ip().unwrap_or_else(|| device.location.clone());
    // Same title/subtitle logic as the saved-device rows (user_location as title when
    // set, friendly name + IP in the subtitle). A separate simpler version here ignored
    // user_location, showed only the IP, and drifted out of sync with the saved list.
    let (title, subtitle) = saved_device_title_subtitle(&device, &ip);

    let row = adw::ActionRow::builder()
        .title(escape_markup(&title))
        .subtitle(escape_markup(&subtitle))
        .activatable(true)
        .name(device.usn.clone())
        .build();
    row.add_prefix(&gtk::Image::from_icon_name("tv-symbolic"));

    {
        let device = device.clone();
        let list = list.clone();
        let saved_list = saved_list.clone();
        let status_icons = status_icons.clone();
        let row_ref = row.clone();
        row.connect_activated(move |_| {
            crate::saved_devices::add(device.clone());
            append_saved_row(&saved_list, device.clone(), status_icons.clone());
            list.remove(&row_ref);
        });
    }

    list.append(&row);
}


/// Sends a single ECP keypress to the selected device, fire-and-forget: errors are
/// logged, not surfaced. No-ops with a log line if no device is selected, as the
/// Private Listening toggle's guard does.
fn send_key(selected: &SelectedDevice, key: crate::ecp::Key) {
    let Some(info) = selected.borrow().clone() else {
        tracing::warn!("keypress ignored, no device selected");
        return;
    };
    tracing::debug!(?key, "sending keypress");
    crate::rt::handle().spawn(async move {
        if let Err(err) = crate::ecp::EcpClient::new(info.ip).keypress(key).await {
            tracing::warn!(%err, "keypress failed");
        }
    });
}

/// Pairs with `send_key_up` for press-and-hold keys, currently `Search` (see
/// `Key::Search`).
fn send_key_down(selected: &SelectedDevice, key: crate::ecp::Key) {
    let Some(info) = selected.borrow().clone() else {
        tracing::warn!("keydown ignored, no device selected");
        return;
    };
    tracing::debug!(?key, "sending keydown");
    crate::rt::handle().spawn(async move {
        if let Err(err) = crate::ecp::EcpClient::new(info.ip).keydown(key).await {
            tracing::warn!(%err, "keydown failed");
        }
    });
}

/// Pairs with `send_key_down`.
fn send_key_up(selected: &SelectedDevice, key: crate::ecp::Key) {
    let Some(info) = selected.borrow().clone() else {
        tracing::warn!("keyup ignored, no device selected");
        return;
    };
    tracing::debug!(?key, "sending keyup");
    crate::rt::handle().spawn(async move {
        if let Err(err) = crate::ecp::EcpClient::new(info.ip).keyup(key).await {
            tracing::warn!(%err, "keyup failed");
        }
    });
}

/// Handles `saved_devices_page`'s row-activated handler needs from the remote page. A
/// struct instead of a tuple (which passed 8 positional elements) so each field is
/// self-explanatory at every call site.
struct RemotePageHandles {
    page: adw::NavigationPage,
    fave_buttons: Vec<gtk::Button>,
    power_widget: gtk::Widget,
    device_name_label: gtk::Label,
    device_status_dot: gtk::Image,
    listening_toggle: gtk::ToggleButton,
    keyboard_toggle: gtk::ToggleButton,
    mic: gtk::Button,
    text_entry: gtk::Entry,
    /// Guards against a feedback loop when the notification session's dispatcher (see
    /// `saved_devices_page`) applies an incoming update to `text_entry`'s buffer; see
    /// `text_entry`.
    syncing_from_roku: Rc<RefCell<bool>>,
    /// The current `notifications` session's command sender, if running. Set and cleared
    /// by `saved_devices_page`'s row-activated handler on each device selection;
    /// `text_entry` only reads it to send edits.
    notification_session: Rc<RefCell<Option<mpsc::UnboundedSender<crate::notifications::Command>>>>,
    play_pause_button: gtk::Image,
    /// Whether a text field is currently open on Roku's screen; set by
    /// `saved_devices_page`'s dispatcher on `Event::TextEditOpened`/`TextEditClosed`.
    /// Checked by `listening_row`'s keyboard-toggle handler when the person taps it on
    /// manually (not auto-enabled by `TextEditOpened`): with nothing open, the toggle
    /// reverts and a toast explains why, instead of switching to a keyboard view with
    /// nothing to type into.
    has_open_text_field: Rc<RefCell<bool>>,
    /// Whether the person revealed a masked field with the eye icon; see `text_entry`'s
    /// `connect_icon_press` and `spawn_notification_session`'s `TextEditOpened` handler,
    /// which resets it on every new field so each starts hidden.
    user_revealed: Rc<Cell<bool>>,
    volume_widget: gtk::Widget,
    /// The remote/loading/unreachable state switcher (see its construction in
    /// `remote_page`). Exposed so `connect_row_activated` and the startup last-device
    /// restore (both in `saved_devices_page`) can drive it via
    /// `spawn_device_connect_attempt`.
    content_stack: gtk::Stack,
    /// The unreachable page's dot animation handle, started and stopped by
    /// `spawn_device_connect_attempt` around each background retry. The loading page's
    /// dots need no external control.
    unreachable_dots_anim: Rc<DotAnimation>,
}

/// One widget's baseline (unscaled) width/height-request, which `ScaleRegistry`'s live
/// scaling multiplies on every layout change. `None` for a dimension that is not
/// scaled (most need only height; the d-pad and Fave buttons need both).
struct ScaledWidget {
    widget: gtk::Widget,
    base_width: Option<i32>,
    base_height: Option<i32>,
}

/// Grows every registered widget in proportion to the window's live height.
///
/// ## Why this is not AdwBreakpoint
///
/// Height-based `AdwBreakpoint`s never fired their apply signal: `connect_apply`/
/// `connect_unapply` debug handlers on them and on the working `width_breakpoint`
/// showed it, with device-measured thresholds and even `min-height: 400px` against a
/// window logged at 710px tall. The reason was not found. This instead reacts to
/// `GdkSurface::layout` (see `ScaleRegistry::start`) and computes a continuous
/// multiplier from the window's height.
///
/// `753.0` is the measured window height at 200% scale, the tallest scale factor
/// tested (the shortest logical window) and the one where the baseline sizing already
/// looks right. Other tested heights divided by it give multipliers close to the
/// growth ratios an earlier breakpoint-based version hand-picked per tier (e.g.
/// 1553/753 ≈ 2.06 at 100% scale versus 92/48 ≈ 1.92 hand-picked for that case),
/// which supports those target sizes.
struct ScaleRegistry {
    widgets: Rc<RefCell<Vec<ScaledWidget>>>,
    /// Symbolic icons inside buttons: `.icon_name(...)` on a button builder creates an
    /// internal `GtkImage` at a fixed theme size (typically 16px) with no handle to scale.
    /// Scaled buttons build their icon with `scaled_icon` and set it as the button's
    /// child, so it is registered here and grown with `GtkImage::set_pixel_size`.
    icons: Rc<RefCell<Vec<(gtk::Image, i32)>>>,
    /// Text that needs to grow, currently the d-pad's "OK" label (every other button is
    /// icon-only). Scaled via a Pango absolute-size attribute (`scale_label`), not CSS
    /// `font-size`, since it is recomputed on every layout change.
    labels: Rc<RefCell<Vec<(gtk::Label, i32)>>>,
}

impl ScaleRegistry {
    fn new() -> ScaleRegistry {
        ScaleRegistry {
            widgets: Rc::new(RefCell::new(Vec::new())),
            icons: Rc::new(RefCell::new(Vec::new())),
            labels: Rc::new(RefCell::new(Vec::new())),
        }
    }

    /// Wires up live scaling via `GdkSurface::layout` ("emitted when the size of surface
    /// is changed, or when relayout should be performed", in logical pixels, the units of
    /// this registry's baselines), in place of a polling timer. Present in the installed
    /// `gdk4-rs` (`Surface::connect_layout`).
    ///
    /// The surface does not exist when this is normally called (`remote_page`, before
    /// `window.present()` in main.rs); `connect_realize` defers grabbing it and
    /// connecting `layout`. `connect_layout` fires only on future changes, so an explicit
    /// initial `apply` runs after grabbing the surface.
    fn start(&self, window: &adw::ApplicationWindow) {
        const BASELINE_HEIGHT: f64 = 753.0;
        // Floor of 0.5: content shrinks to half its baseline before the app stops shrinking
        // it and relies on the scrolling fallback. A floor of 1.0 (content never below
        // baseline) was harmless on the phone, which presents a fixed 720×1600 surface, but
        // a resizable desktop window can be smaller; it produced a ~5000-line log of
        // `AdwNavigationSplitView`/`AdwGizmo` "exceeds AdwApplicationWindow" warnings once
        // the window shrank well past baseline. Not derived from a measurement the way
        // BASELINE_HEIGHT is.
        const MIN_MULTIPLIER: f64 = 0.5;
        let widgets = self.widgets.clone();
        let icons = self.icons.clone();
        let labels = self.labels.clone();
        // Breaks an infinite relayout loop: `image.set_pixel_size`/`label.set_attributes`
        // (unlike `set_width_request`/`set_height_request`, which seem to no-op on an
        // unchanged value) trigger another layout pass even when the size is unchanged,
        // re-firing `GdkSurface::layout` and calling this closure again. The log showed
        // "gdk-frame-clock: layout continuously requested, giving up after 4 tries" every
        // ~17ms, and the app never finished its startup navigation. Guarding on the surface
        // height having changed makes later `layout` events with the same height return here
        // instead of re-running the property sets.
        let last_height: Rc<RefCell<Option<i32>>> = Rc::new(RefCell::new(None));

        let apply: Rc<dyn Fn(i32)> = Rc::new(move |height: i32| {
            if *last_height.borrow() == Some(height) {
                return;
            }
            *last_height.borrow_mut() = Some(height);
            let multiplier = (height as f64 / BASELINE_HEIGHT).max(MIN_MULTIPLIER);
            for scaled in widgets.borrow().iter() {
                if let Some(base_width) = scaled.base_width {
                    scaled
                        .widget
                        .set_width_request((base_width as f64 * multiplier).round() as i32);
                }
                if let Some(base_height) = scaled.base_height {
                    scaled
                        .widget
                        .set_height_request((base_height as f64 * multiplier).round() as i32);
                }
            }
            for (image, base_pixel_size) in icons.borrow().iter() {
                image.set_pixel_size((*base_pixel_size as f64 * multiplier).round() as i32);
            }
            for (label, base_pixel_size) in labels.borrow().iter() {
                let pixel_size = (*base_pixel_size as f64 * multiplier).round() as i32;
                let attrs = pango::AttrList::new();
                attrs.insert(pango::AttrSize::new_size_absolute(pixel_size * pango::SCALE));
                label.set_attributes(Some(&attrs));
            }
        });

        window.connect_realize(move |window| {
            let Some(surface) = window.surface() else {
                tracing::warn!("scaling: window realized but has no surface, live scaling won't run");
                return;
            };
            apply(surface.height());
            let apply = apply.clone();
            surface.connect_layout(move |_surface, _width, height| {
                apply(height);
            });
        });
    }
}

/// Registers `widget`'s height to grow with `base_height` as its baseline; see
/// `ScaleRegistry`.
fn scale_height(registry: &ScaleRegistry, widget: &gtk::Widget, base_height: i32) {
    registry.widgets.borrow_mut().push(ScaledWidget {
        widget: widget.clone(),
        base_width: None,
        base_height: Some(base_height),
    });
}

/// Same as `scale_height`, for width instead.
fn scale_width(registry: &ScaleRegistry, widget: &gtk::Widget, base_width: i32) {
    registry.widgets.borrow_mut().push(ScaledWidget {
        widget: widget.clone(),
        base_width: Some(base_width),
        base_height: None,
    });
}

/// Both dimensions, for widgets that grow in both (the d-pad's bullets/OK, Fave
/// buttons).
fn scale_size(registry: &ScaleRegistry, widget: &gtk::Widget, base_width: i32, base_height: i32) {
    registry.widgets.borrow_mut().push(ScaledWidget {
        widget: widget.clone(),
        base_width: Some(base_width),
        base_height: Some(base_height),
    });
}

/// Builds a symbolic icon that scales like everything in `ScaleRegistry`, ready to set
/// as a button's child. `.icon_name(...)` on a button builder creates an internal
/// `GtkImage` with no handle, fixed at the theme's "normal" icon size (typically
/// 16px) and invisible to scaling.
fn scaled_icon(registry: &ScaleRegistry, icon_name: &str, base_pixel_size: i32) -> gtk::Image {
    let image = gtk::Image::from_icon_name(icon_name);
    image.set_pixel_size(base_pixel_size);
    registry.icons.borrow_mut().push((image.clone(), base_pixel_size));
    image
}

/// Registers `label`'s font size to grow like everything in `ScaleRegistry`, via a
/// Pango absolute-size attribute (`ScaleRegistry::start`'s apply closure) rather than
/// CSS `font-size`, since it is recomputed on every layout change.
fn scale_label(registry: &ScaleRegistry, label: &gtk::Label, base_pixel_size: i32) {
    registry.labels.borrow_mut().push((label.clone(), base_pixel_size));
}

/// Handle for starting and stopping a `build_loading_dots` animation, needed for the
/// unreachable page's dots, which show the violet cycle only during an in-flight
/// retry, not the long gap between retries (see `spawn_device_connect_attempt`). The
/// loading page's dots run for as long as the page might show;
/// `build_loading_dots` returns this handle either way.
struct DotAnimation {
    dots: Vec<gtk::Box>,
    timer: Rc<RefCell<Option<glib::SourceId>>>,
    interval: std::time::Duration,
}

impl DotAnimation {
    /// No-op if already running.
    fn start(&self) {
        if self.timer.borrow().is_some() {
            return;
        }
        let dots = self.dots.clone();
        let current = Rc::new(RefCell::new(0usize));
        let timer_slot = self.timer.clone();
        let id = glib::timeout_add_local(self.interval, move || {
            let mut idx = current.borrow_mut();
            for (i, dot) in dots.iter().enumerate() {
                if i == *idx {
                    dot.add_css_class("active");
                } else {
                    dot.remove_css_class("active");
                }
            }
            *idx = (*idx + 1) % dots.len();
            glib::ControlFlow::Continue
        });
        *timer_slot.borrow_mut() = Some(id);
    }

    /// Cancels the timer and resets every dot to its inactive color; cancelling alone
    /// would freeze whichever dot was lit instead of returning to the idle appearance the
    /// unreachable page wants between retries.
    fn stop(&self) {
        if let Some(id) = self.timer.borrow_mut().take() {
            id.remove();
        }
        for dot in &self.dots {
            dot.remove_css_class("active");
        }
    }
}

/// Four dots, one lit at a time left to right, cycling once started: the loading
/// indicator for the device-connecting and device-unreachable states. CSS-styled
/// circles (`gtk::Box` widgets with `css_class`/`css_class.active`, see main.rs), not
/// a symbolic icon: one icon is one paintable with one fill and cannot light a piece
/// independently. Four widgets with toggleable CSS classes give per-dot control.
///
/// `css_class` picks the size: `loading-dot` (unreachable page, small) or
/// `loading-dot-large` (loading page, ~4x), see main.rs.
///
/// The fade is CSS: `.loading-dot`'s `transition: background-color` (main.rs) animates
/// the `active` class toggle. The outgoing dot's class is removed and the incoming
/// dot's added in the same timer tick, so both transitions overlap.
fn build_loading_dots(css_class: &str) -> (gtk::Box, DotAnimation) {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(if css_class == "loading-dot-large" { 40 } else { 10 })
        .halign(gtk::Align::Center)
        .build();

    let dots: Vec<gtk::Box> = (0..4)
        .map(|_| {
            let dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            dot.add_css_class(css_class);
            row.append(&dot);
            dot
        })
        .collect();

    let animation = DotAnimation {
        dots,
        timer: Rc::new(RefCell::new(None)),
        // Per-dot interval; the ceiling is one second per dot.
        interval: std::time::Duration::from_millis(450),
    };

    (row, animation)
}

/// Bridges `discovery::is_reachable` (its timeouts and HTTP call need an entered
/// tokio runtime) into a glib future. The check runs via `crate::rt::handle().spawn`
/// on the tokio runtime and the result crosses a plain async_channel, which needs no
/// runtime context to await. Calling `is_reachable` directly inside
/// `glib::spawn_future_local` never panics but never completes: with no tokio runtime
/// entered its timer/reactor work is never driven, the request is never sent and the
/// await pends forever (the loading state never resolved, even after the device
/// returned).
async fn check_reachable(ip: &str) -> bool {
    let (tx, rx) = async_channel::bounded(1);
    let ip = ip.to_string();
    crate::rt::handle().spawn(async move {
        let result = crate::discovery::is_reachable(&ip).await;
        let _ = tx.send(result).await;
    });
    rx.recv().await.unwrap_or(false)
}

/// Establishes (or re-establishes) the persistent notifications session for
/// `ip`/`name` and its event dispatcher. A separate function (like
/// `refresh_capability_gated_widgets`) so `spawn_active_remote_watchdog`'s silent
/// reconnect reuses it: `notifications.rs`'s run loop ends on any disconnect with no
/// reconnect logic.
///
/// Callers clear the old sender (`*notification_session.borrow_mut() = None`) first;
/// that ends the previous session, since the run loop treats command channel closure
/// as shutdown.
fn spawn_notification_session(
    ip: String,
    name: String,
    notification_session: Rc<RefCell<Option<mpsc::UnboundedSender<crate::notifications::Command>>>>,
    keyboard_toggle: gtk::ToggleButton,
    text_entry: gtk::Entry,
    syncing_from_roku: Rc<RefCell<bool>>,
    play_pause_button: gtk::Image,
    has_open_text_field: Rc<RefCell<bool>>,
    user_revealed: Rc<Cell<bool>>,
) {
    let (cmd_tx, event_rx) = crate::notifications::start(ip, name);
    *notification_session.borrow_mut() = Some(cmd_tx);

    // One dispatcher task reads this session's events sequentially and updates the
    // relevant widgets. Events reach unrelated widgets (the keyboard toggle, the text
    // entry, the Play/Pause icon), and concurrent readers on an
    // `async_channel::Receiver` compete for each message instead of each seeing it,
    // which is wrong for fan-out; a single `glib::spawn_future_local` loop with one
    // receiver avoids that.
    glib::spawn_future_local(async move {
        while let Ok(event) = event_rx.recv().await {
            match event {
                crate::notifications::Event::TextEditOpened { text, masked, .. } => {
                    // Set before toggling: keyboard_toggle's connect_toggled handler reads this to tell
                    // "auto-enabled because a field just opened" (this path) from "tapped manually with
                    // nothing open" (see listening_row), and needs the current value when it runs.
                    *has_open_text_field.borrow_mut() = true;
                    // Enables keyboard mode when a text field becomes focused on Roku's screen from any
                    // source, not only when the person taps the keyboard toggle.
                    if !keyboard_toggle.is_active() {
                        keyboard_toggle.set_active(true);
                    }
                    // A masked field's `text` on this event is readable content; see
                    // `TextEditOpened::masked` in notifications.rs for why open and changed differ.
                    // Masking this widget when the field opens, rather than at the first edit, protects
                    // a password field whose value was populated before this app saw it.
                    //
                    // Resets the eye toggle's state here, not only its visual result: a fresh field
                    // always starts hidden, even if a previous field was left revealed. The icon appears
                    // only when the field is masked; an unmasked field has nothing to reveal (see
                    // `text_entry`'s `connect_icon_press`).
                    user_revealed.set(false);
                    text_entry.set_visibility(!masked);
                    text_entry.set_input_purpose(if masked {
                        gtk::InputPurpose::Password
                    } else {
                        gtk::InputPurpose::FreeForm
                    });
                    text_entry.set_icon_from_icon_name(
                        gtk::EntryIconPosition::Secondary,
                        masked.then_some("view-reveal-symbolic"),
                    );
                    *syncing_from_roku.borrow_mut() = true;
                    text_entry.set_text(&text);
                    text_entry.set_position(-1);
                    *syncing_from_roku.borrow_mut() = false;
                }
                crate::notifications::Event::TextEditChanged { text, masked, .. } => {
                    // Applied only when the field is unmasked; see `TextEditChanged::masked` in
                    // notifications.rs for the captured data: once a field is masked, every `text` value
                    // this event carries is Roku's masked display string (bullet characters), with no
                    // exceptions across dozens of events. Applying it would overwrite this widget's
                    // locally known content with that string, and the next keystroke would append to dots
                    // instead of what was typed. Skipping it leaves this widget's buffer as the only place
                    // the real characters exist, for as long as editing continues.
                    if keyboard_toggle.is_active() && !masked {
                        *syncing_from_roku.borrow_mut() = true;
                        text_entry.set_text(&text);
                        text_entry.set_position(-1);
                        *syncing_from_roku.borrow_mut() = false;
                    }
                }
                crate::notifications::Event::TextEditClosed => {
                    *has_open_text_field.borrow_mut() = false;
                    // Mirrors the auto-enable above: the field that justified keyboard mode is gone, so
                    // nothing is left to type into. If the person was already mid-toggle this reflects
                    // reality anyway (nothing focused, so keyboard mode off is correct).
                    if keyboard_toggle.is_active() {
                        keyboard_toggle.set_active(false);
                    }
                }
                crate::notifications::Event::MediaChannelChanged(title) => {
                    crate::mpris::set_title(&title);
                }
                crate::notifications::Event::MediaPlayerStateChanged(state) => {
                    // Private Listening holds or discards its buffered audio on pause.
                    crate::listening::set_media_state(&state);
                    crate::mpris::set_state(&state);
                    let icon = if state == "play" {
                        "media-playback-pause-symbolic"
                    } else {
                        "media-playback-start-symbolic"
                    };
                    play_pause_button.set_icon_name(Some(icon));
                }
            }
        }
    });
}

/// Fetches device-info-gated capabilities (Power, Volume, Private Listening,
/// keyboard, mic) and applies visibility/sensitivity to their widgets; see the
/// row-activated handler call site for why each is gated. A separate function so
/// `spawn_device_connect_attempt` can also call it when a device becomes reachable,
/// not only at initial selection (see that function for why).
fn refresh_capability_gated_widgets(
    ip: String,
    power_widget: gtk::Widget,
    volume_widget: gtk::Widget,
    listening_toggle: gtk::ToggleButton,
    keyboard_toggle: gtk::ToggleButton,
    mic: gtk::Button,
) {
    let (tx, rx) = async_channel::bounded(1);
    crate::rt::handle().spawn(async move {
        let result = crate::ecp::EcpClient::new(ip).device_info().await;
        let _ = tx.send(result).await;
    });
    glib::spawn_future_local(async move {
        if let Ok(Ok(info)) = rx.recv().await {
            power_widget.set_visible(info.power_button_supported());
            // Same is_tv-or-CEC structure as Power; see `DeviceInfo::volume_control_supported()`
            // for how confirmed the CEC half is.
            volume_widget.set_visible(info.volume_control_supported());
            // A device that supports Private Listening but is currently blocked (see
            // `DeviceInfo::private_listening_blocked`) still shows the toggle, disabled with a
            // tooltip explaining why, rather than silently doing nothing when pressed.
            listening_toggle.set_visible(info.supports_private_listening);
            listening_toggle.set_sensitive(!info.private_listening_blocked);
            listening_toggle.set_tooltip_text(Some(if info.private_listening_blocked {
                "Private Listening (currently unavailable on this device)"
            } else {
                "Private Listening"
            }));
            keyboard_toggle.set_visible(info.supports_ecs_textedit);
            mic.set_visible(info.supports_ecs_microphone);
        }
    });
}

/// Drives the remote/loading/unreachable state machine (see `content_stack` in
/// `remote_page`) for a freshly selected device. Starts by showing "loading" with a
/// fresh check, since a device with a green dot could have gone offline since the
/// last poll; callers skip it only where documented at each call site (an
/// already-known-online device on manual selection; any known-offline device on
/// startup restore).
///
/// Four tries up front, 1s apart. If none succeed, it switches to "unreachable" and
/// keeps trying in the background every 8s, the cadence of
/// `spawn_saved_devices_poller`.
///
/// Aborts (stops retrying, touching the stack only to leave it alone) when
/// `selected`'s usn no longer matches `usn`: the person navigated to another device or
/// back to the list.
///
/// `unreachable_dots` (the unreachable page's dot animation, distinct from the loading
/// page's, see `build_loading_dots`) runs only during an in-flight check in the
/// background retry loop and is stopped during the gap between retries.
///
/// Every time this reaches "remote" it also calls `refresh_capability_gated_widgets`,
/// not only the row-activated handler: a device selected while unreachable has that
/// first fetch fail silently, leaving Power/Volume/etc. at their default-visible state
/// indefinitely.
fn spawn_device_connect_attempt(
    content_stack: gtk::Stack,
    unreachable_dots: Rc<DotAnimation>,
    selected: SelectedDevice,
    usn: String,
    ip: String,
    power_widget: gtk::Widget,
    volume_widget: gtk::Widget,
    listening_toggle: gtk::ToggleButton,
    keyboard_toggle: gtk::ToggleButton,
    mic: gtk::Button,
    notification_session: Rc<RefCell<Option<mpsc::UnboundedSender<crate::notifications::Command>>>>,
    text_entry: gtk::Entry,
    syncing_from_roku: Rc<RefCell<bool>>,
    play_pause_button: gtk::Image,
    has_open_text_field: Rc<RefCell<bool>>,
    user_revealed: Rc<Cell<bool>>,
) {
    content_stack.set_visible_child_name("loading");
    glib::spawn_future_local(async move {
        let still_current = |selected: &SelectedDevice| {
            selected.borrow().as_ref().map(|i| i.usn.as_str()) == Some(usn.as_str())
        };
        // Both "reconnect steps" in one place: the pair `spawn_active_remote_watchdog`'s
        // silent reconnect performs, run on every path below that reaches "remote". The
        // notification session needs restarting here, not only the capability-gated
        // widgets: the original session start at selection may have run while the device
        // was unreachable and failed silently (notifications.rs's run loop returns on a
        // failed connect with no retry); without a retry once reachable, live play/pause
        // updates and auto-keyboard-mode would not return for the session.
        let on_reconnected = {
            let selected = selected.clone();
            let notification_session = notification_session.clone();
            let power_widget = power_widget.clone();
            let volume_widget = volume_widget.clone();
            let listening_toggle = listening_toggle.clone();
            let keyboard_toggle = keyboard_toggle.clone();
            let mic = mic.clone();
            let text_entry = text_entry.clone();
            let syncing_from_roku = syncing_from_roku.clone();
            let play_pause_button = play_pause_button.clone();
            let has_open_text_field = has_open_text_field.clone();
            let user_revealed = user_revealed.clone();
            move |ip: String| {
                let Some(name) = selected.borrow().as_ref().map(|i| i.name.clone()) else {
                    return;
                };
                *notification_session.borrow_mut() = None;
                spawn_notification_session(
                    ip.clone(),
                    name,
                    notification_session.clone(),
                    keyboard_toggle.clone(),
                    text_entry.clone(),
                    syncing_from_roku.clone(),
                    play_pause_button.clone(),
                    has_open_text_field.clone(),
                    user_revealed.clone(),
                );
                refresh_capability_gated_widgets(
                    ip,
                    power_widget.clone(),
                    volume_widget.clone(),
                    listening_toggle.clone(),
                    keyboard_toggle.clone(),
                    mic.clone(),
                );
            }
        };

        for attempt in 0..4 {
            if !still_current(&selected) {
                return;
            }
            if check_reachable(&ip).await {
                if still_current(&selected) {
                    content_stack.set_visible_child_name("remote");
                    on_reconnected(ip.clone());
                }
                return;
            }
            if attempt < 3 {
                glib::timeout_future_seconds(1).await;
            }
        }

        if !still_current(&selected) {
            return;
        }
        content_stack.set_visible_child_name("unreachable");

        loop {
            glib::timeout_future_seconds(8).await;
            if !still_current(&selected) {
                return;
            }
            unreachable_dots.start();
            let reachable = check_reachable(&ip).await;
            unreachable_dots.stop();
            if reachable {
                if still_current(&selected) {
                    content_stack.set_visible_child_name("remote");
                    on_reconnected(ip.clone());
                }
                return;
            }
        }
    });
}

/// Builds the remote page. Vertical spacing between rows comes from
/// `vertical_spacer()` calls in the append sequence below, not row margins; see
/// that function.
fn remote_page(
    window: &adw::ApplicationWindow,
    selected: SelectedDevice,
    split_view: adw::NavigationSplitView,
) -> RemotePageHandles {
    let tiers = ScaleRegistry::new();

    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(0)
        .margin_top(12)
        .margin_bottom(24)
        .margin_start(18)
        .margin_end(18)
        .build();

    let (header_chevron, header_title_widget, device_name_label, device_status_dot) =
        header_bar_content(split_view);
    let (nav, power_widget) = nav_row(selected.clone(), &tiers);
    let dpad = dpad_cluster(selected.clone(), &tiers);
    let (secondary, volume_widget) = secondary_row(selected.clone(), &tiers);
    let (transport, play_pause_button) = transport_row(selected.clone(), &tiers);

    // Created before `entry` because `text_entry` reads its active state to gate
    // keystroke forwarding, and before `listening_row`, which wires up its
    // connect_toggled handler and takes it as a parameter.
    let keyboard_toggle = gtk::ToggleButton::builder()
        .child(&scaled_icon(&tiers, "input-keyboard-symbolic", 14))
        .css_classes(vec!["remote-rounded-rect".to_string()])
        .hexpand(true)
        .height_request(48)
        .tooltip_text("Keyboard")
        .build();
    scale_height(&tiers, keyboard_toggle.upcast_ref(), 48);

    // Set by saved_devices_page's row-activated handler, which starts and stops the
    // notification session (notifications.rs) on each device selection: holds its
    // command sender while a session runs, `None` otherwise. text_entry reads it to send
    // edits. The session lives at device-selection scope (not tied to the keyboard
    // toggle) so auto-enabling keyboard mode and live Play/Pause status share the
    // connection without the toggle being on first.
    let notification_session: Rc<RefCell<Option<mpsc::UnboundedSender<crate::notifications::Command>>>> =
        Rc::new(RefCell::new(None));
    // Set by saved_devices_page's dispatcher while applying an incoming update to
    // text_entry's buffer; see text_entry for the feedback loop this prevents.
    let syncing_from_roku: Rc<RefCell<bool>> = Rc::new(RefCell::new(false));
    // Set by saved_devices_page's dispatcher (on Event::TextEditOpened/TextEditClosed);
    // see this field on RemotePageHandles.
    let has_open_text_field: Rc<RefCell<bool>> = Rc::new(RefCell::new(false));
    // Whether the person toggled the eye icon to reveal a masked field; see text_entry's
    // connect_icon_press and spawn_notification_session's TextEditOpened handler, which
    // resets it for each new field.
    let user_revealed: Rc<Cell<bool>> = Rc::new(Cell::new(false));
    let entry = text_entry(
        selected.clone(),
        keyboard_toggle.clone(),
        notification_session.clone(),
        syncing_from_roku.clone(),
        user_revealed.clone(),
    );
    let (faves, fave_buttons) = fave_grid(selected.clone(), &tiers);

    // Swapped by listening_row's keyboard-toggle handler: Faves normally, the text entry
    // while keyboard mode is on. Typing and browsing Faves do not happen together, so
    // they share one layout slot.
    let faves_or_keyboard = gtk::Stack::new();
    faves_or_keyboard.add_named(&faves, Some("faves"));
    faves_or_keyboard.add_named(&entry, Some("keyboard"));
    faves_or_keyboard.set_visible_child_name("faves");

    // Wraps the page's content so listening_row's keyboard-toggle handler can show a
    // toast when the toggle is switched on manually with no text field open on Roku (see
    // has_open_text_field). Created before `content` is fully built because listening_row
    // takes it; its child is set once content is assembled below.
    let toast_overlay = adw::ToastOverlay::new();

    let (listening, listening_toggle, mic) =
        listening_row(
            selected.clone(),
            entry.clone(),
            keyboard_toggle.clone(),
            faves_or_keyboard.clone(),
            has_open_text_field.clone(),
            toast_overlay.clone(),
            &tiers,
        );

    // A flexible spacer between rows: ordinary GtkBox `vexpand` distribution (see
    // `vertical_spacer` for why gap size is left to GTK).
    content.append(&nav);
    content.append(&vertical_spacer(&tiers));
    content.append(&dpad);
    content.append(&vertical_spacer(&tiers));
    content.append(&secondary);
    content.append(&vertical_spacer(&tiers));
    content.append(&transport);
    content.append(&vertical_spacer(&tiers));
    content.append(&listening);
    content.append(&vertical_spacer(&tiers));
    content.append(&faves_or_keyboard);

    let toolbar = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();
    // header_bar_content's chevron replaces the header's automatic back button; a custom
    // one can also show live status/name as the title widget below.
    header.set_show_back_button(false);
    header.pack_start(&header_chevron);
    // A custom title widget shows the live status dot + device name in the header bar.
    // The NavigationPage's "Remote" title (below) is unrelated; it stays for
    // AdwNavigationView's internal use and does not render in this header bar.
    header.set_title_widget(Some(&header_title_widget));
    toolbar.add_top_bar(&header);
    toast_overlay.set_child(Some(&content));
    // Scrolls instead of clipping when the scaled content (see ScaleRegistry above) needs
    // more height than the window has. The phone this scaling was calibrated against
    // presents a fixed 720×1600 surface, so the old multiplier floor of 1.0 never
    // mattered there, but a resizable desktop window can be smaller than baseline-sized
    // content. Without this wrapper the requested space propagated through
    // AdwNavigationSplitView and the window, producing "exceeds AdwApplicationWindow
    // height/width/size" warnings (~5000 lines in a captured log) and clipping the
    // bottom of the page. Horizontal scrolling is disabled: the layout is vertical
    // throughout.
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .child(&toast_overlay)
        .build();

    // Three states share this page and its header (device name, status dot, back chevron
    // stay consistent, so loading/unreachable do not look like another page): "remote"
    // (the scroller above, for a reachable device), "loading" (while
    // `spawn_device_connect_attempt` makes its first few tries), and "unreachable" (after
    // those tries, with its own background retry; see that function for the state
    // machine).
    let content_stack = gtk::Stack::builder()
        .transition_type(gtk::StackTransitionType::Crossfade)
        .build();
    content_stack.add_named(&scroller, Some("remote"));

    let loading_page = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .valign(gtk::Align::Center)
        .halign(gtk::Align::Center)
        .vexpand(true)
        .build();
    let (loading_dots_widget, loading_dots_anim) = build_loading_dots("loading-dot-large");
    // Always animating while this page could be shown: loading is an in-progress state
    // for its whole duration, with no idle phase (unlike the unreachable page's dots
    // below).
    loading_dots_anim.start();
    loading_page.append(&loading_dots_widget);
    content_stack.add_named(&loading_page, Some("loading"));

    let (unreachable_dots_widget, unreachable_dots_anim) = build_loading_dots("loading-dot");
    let unreachable_dots_anim = Rc::new(unreachable_dots_anim);
    let unreachable_page = adw::StatusPage::builder()
        .icon_name("network-wireless-offline-symbolic")
        .title("Could not connect")
        .description("Await connection or choose another device.")
        .child(&unreachable_dots_widget)
        .build();
    content_stack.add_named(&unreachable_page, Some("unreachable"));

    toolbar.set_content(Some(&content_stack));

    let page = adw::NavigationPage::builder()
        .title("Remote")
        .child(&toolbar)
        .build();

    // Started here, not by the caller: by the time this timer's first tick fires (500ms
    // later), build_window's synchronous setup (including window.set_content) has
    // finished.
    tiers.start(window);

    RemotePageHandles {
        page,
        fave_buttons,
        power_widget,
        device_name_label,
        device_status_dot,
        listening_toggle,
        keyboard_toggle,
        mic,
        text_entry: entry,
        syncing_from_roku,
        notification_session,
        play_pause_button,
        has_open_text_field,
        user_revealed,
        volume_widget,
        content_stack,
        unreachable_dots_anim,
    }
}

/// A flexible vertical gap between rows: plain `vexpand`, so GTK's layout engine gives
/// it whatever space is left after everything else is placed. It has no
/// width/height-request and is not registered with `ScaleRegistry`. A prescriptive
/// size (`base × multiplier`, capped at a maximum, meant to stop gaps growing unbounded
/// at low system scale factors on the phone) was tried and reverted: leftover space
/// cannot be negative, so `vexpand` alone cannot cause an overflow, while the computed
/// value can be wrong. On a resizable desktop window, stacked on widgets also growing
/// with the multiplier, it pushed the Fave row past the window edge around 1000px
/// tall.
fn vertical_spacer(_tiers: &ScaleRegistry) -> gtk::Widget {
    gtk::Box::builder().vexpand(true).build().upcast()
}

/// Replaces the header bar's automatic back button (`header.set_show_back_button(false)`
/// in `remote_page`) with a custom one that also shows which device is selected and
/// its live status, needed because the sidebar is not visible once a device's remote
/// page is showing.
///
/// Builds the two widgets `remote_page` packs into the `AdwHeaderBar`: a back chevron
/// (`pack_start`) and a status-dot-plus-name title widget (`set_title_widget`). These
/// used to be a row below the header; Power moved to `nav_row`, between Back and Home.
/// The title widget is a flat button with the same "close the split view" action as
/// the chevron.
///
/// All children share a 48px height: leaving it unset made the row taller depending on
/// which children were present, since a plain button's natural height depends on its
/// padding/icon.
///
/// Returns `(chevron, name/status button, name label, status dot)`; the latter three
/// are updated live from `saved_devices_page`'s row-activated handler (name) and
/// `spawn_device_status_mirror` (the dot).
fn header_bar_content(split_view: adw::NavigationSplitView) -> (gtk::Widget, gtk::Widget, gtk::Label, gtk::Image) {
    const ROW_HEIGHT: i32 = 48;

    let chevron_button = gtk::Button::builder()
        .icon_name("go-previous-symbolic")
        .height_request(ROW_HEIGHT)
        .build();
    chevron_button.add_css_class("flat");
    chevron_button.add_css_class("header-flat-button");
    {
        let split_view = split_view.clone();
        chevron_button.connect_clicked(move |_| {
            split_view.set_show_content(false);
        });
    }

    let center_content = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .build();

    // Same construction as the sidebar's per-device dot (`append_saved_row`), kept in
    // sync via `spawn_device_status_mirror`.
    let status_dot = gtk::Image::from_icon_name("media-record-symbolic");
    status_dot.add_css_class("status-offline");
    center_content.append(&status_dot);

    let name_label = gtk::Label::new(None);
    name_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    center_content.append(&name_label);

    let center_button = gtk::Button::builder().height_request(ROW_HEIGHT).build();
    center_button.add_css_class("flat");
    center_button.add_css_class("header-flat-button");
    center_button.set_child(Some(&center_content));
    // Same action as chevron_button above, standing in for AdwHeaderBar's back button.
    center_button.connect_clicked(move |_| {
        split_view.set_show_content(false);
    });

    (chevron_button.upcast(), center_button.upcast(), name_label, status_dot)
}

/// A single toggle rather than separate on/off buttons, like a physical Roku remote's
/// power button. Whether it shows is decided in `saved_devices_page`'s row-activated
/// handler (via `power_button_supported()`); the official Roku app shows a power
/// button only for devices whose power software can toggle (TVs). `power_mode`
/// (already in `DeviceInfo`) drives which direction is sent.
///
/// Sits in `nav_row` between Back and Home, narrower than its neighbors
/// (`POWER_BUTTON_WIDTH`, under Back/Home's `hexpand`-driven width) so a conditionally
/// shown button does not compete with them. Styled `.remote-rounded-rect` like every
/// other remote button (see that CSS class, main.rs).
///
/// The icon is red, not the button: a custom `gtk::Image` child with the
/// `.icon-destructive` CSS class (main.rs), since Adwaita's `destructive-action` class
/// recolors the whole button surface.
fn power_button(selected: SelectedDevice, tiers: &ScaleRegistry) -> gtk::Widget {
    // Fixed value chosen to be clearly narrower than Back/Home at any reasonable window
    // width; their width varies because they are `hexpand(true)` in the row.
    const POWER_BUTTON_WIDTH: i32 = 64;

    let icon = gtk::Image::from_icon_name("system-shutdown-symbolic");
    icon.add_css_class("icon-destructive");
    icon.set_pixel_size(14);
    tiers.icons.borrow_mut().push((icon.clone(), 14));

    let button = gtk::Button::builder()
        .width_request(POWER_BUTTON_WIDTH)
        .height_request(48)
        .build();
    button.set_child(Some(&icon));
    button.add_css_class("remote-rounded-rect");
    button.set_tooltip_text(Some("Power"));

    // Assumes on: a wrong guess costs one no-op keypress before the first poll corrects
    // it.
    let is_on: Rc<RefCell<bool>> = Rc::new(RefCell::new(true));

    {
        let selected = selected.clone();
        let is_on = is_on.clone();
        button.connect_clicked(move |_| {
            let key = if *is_on.borrow() {
                crate::ecp::Key::PowerOff
            } else {
                crate::ecp::Key::PowerOn
            };
            send_key(&selected, key);
        });
    }

    spawn_power_state_poller(selected, is_on);

    button.upcast()
}

fn spawn_power_state_poller(selected: SelectedDevice, is_on: Rc<RefCell<bool>>) {
    glib::spawn_future_local(async move {
        loop {
            glib::timeout_future_seconds(5).await;

            let Some(info) = selected.borrow().clone() else {
                continue;
            };
            let (tx, rx) = async_channel::bounded(1);
            crate::rt::handle().spawn(async move {
                let result = crate::ecp::EcpClient::new(info.ip).device_info().await;
                let _ = tx.send(result).await;
            });
            if let Ok(Ok(info)) = rx.recv().await {
                *is_on.borrow_mut() = info.power_mode == "PowerOn";
            }
        }
    });
}

/// Back (leave app/screen), Power (conditionally shown, see `power_button`) and Home
/// (jump to Roku home): the buttons used constantly, kept at the top rather than in the
/// overflow menu. The row is not `homogeneous`: Power must stay narrower than
/// Back/Home, which a homogeneous box would force to equal widths regardless of
/// `width_request`. Back/Home share the remaining space via `hexpand(true)`, after
/// Power's fixed width is subtracted.
fn nav_row(selected: SelectedDevice, tiers: &ScaleRegistry) -> (gtk::Widget, gtk::Widget) {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(12)
        .build();

    // Custom bundled icon (data/icons/scalable/actions/arrow4-left-symbolic.svg): a
    // leftward arrow that reads as "back", unlike a "go-previous" chevron, which reads
    // as "previous item".
    let back = gtk::Button::builder()
        .child(&scaled_icon(tiers, "arrow4-left-symbolic", 14))
        .hexpand(true)
        .height_request(48)
        .build();
    back.add_css_class("remote-rounded-rect");
    back.set_tooltip_text(Some("Back"));
    scale_height(tiers, back.upcast_ref(), 48);
    {
        let selected = selected.clone();
        back.connect_clicked(move |_| send_key(&selected, crate::ecp::Key::Back));
    }

    let power = power_button(selected.clone(), tiers);
    // Width and height are scaled here, not inside power_button: narrower than back/home
    // at every size (POWER_BUTTON_WIDTH's baseline ratio to back/home's width), but its
    // height must track back/home's growth or the three buttons stop lining up in the
    // row.
    scale_width(tiers, power.upcast_ref(), 64);
    scale_height(tiers, power.upcast_ref(), 48);

    let home = gtk::Button::builder()
        .child(&scaled_icon(tiers, "go-home-symbolic", 14))
        .hexpand(true)
        .height_request(48)
        .build();
    home.add_css_class("remote-rounded-rect");
    home.set_tooltip_text(Some("Home"));
    scale_height(tiers, home.upcast_ref(), 48);
    home.connect_clicked(move |_| send_key(&selected, crate::ecp::Key::Home));

    row.append(&back);
    row.append(&power);
    row.append(&home);

    (row.upcast(), power)
}

/// Holds keyboard focus so the on-screen keyboard has something to summon, and is a
/// visible, editable text field while the keyboard toggle is on. Sits in the slot the
/// Fave grid normally occupies (a `gtk::Stack`, swapped by `listening_row`'s toggle
/// handler). Paste works through the same forwarding mechanism with no
/// clipboard-reading code.
///
/// Watches the `GtkEntryBuffer`'s `notify::text` signal, not
/// `GtkEditable::insert-text`/`delete-text` or a `GtkEventControllerKey`. Per GTK's
/// source (`gtk_text_commit_cb` in `gtktext.c`), an input method commit calls an
/// internal function, not the public one that emits `insert-text`, so IME-committed
/// text (Phosh's preferred delivery mode for `text-input-v3`, which GTK4 provides
/// natively) never reaches `insert-text`; a `GtkEventControllerKey` fares no better,
/// since IME commits arrive as a Wayland protocol message, never a `wl_keyboard` key
/// event. `notify::text` fires on any buffer change regardless of path.
///
/// Every change is forwarded as a whole-field `notifications::Command::SetText` via
/// `notification_session`, not an incremental diff: a diff can only append/truncate
/// from the end, cannot express an insert in the middle, and produced bugs ("please"
/// landing as "peasle"). `set-textedit-text` (`notifications.rs`, from the official
/// Roku app's bytecode) replaces the whole field value, so what `notify::text`
/// reports is sent verbatim.
///
/// `syncing_from_roku` is checked first and guards a feedback loop:
/// `saved_devices_page`'s notification dispatcher sets it while applying an incoming
/// update from `notification_session` (Roku's state, or an edit on Roku's screen) to
/// this widget's buffer, which would otherwise trigger `notify::text` and be sent back
/// out as a local edit.
///
/// Forwarding is also gated on `keyboard_toggle.is_active()`; otherwise every edit
/// made while idly using this as a text field would be sent to Roku.
fn text_entry(
    selected: SelectedDevice,
    keyboard_toggle: gtk::ToggleButton,
    notification_session: Rc<RefCell<Option<mpsc::UnboundedSender<crate::notifications::Command>>>>,
    syncing_from_roku: Rc<RefCell<bool>>,
    user_revealed: Rc<Cell<bool>>,
) -> gtk::Entry {
    let entry = gtk::Entry::builder()
        .hexpand(true)
        .placeholder_text("Type here…")
        .build();

    // The eye toggle for a masked field: shown only when `spawn_notification_session`'s
    // `TextEditOpened` handler puts an icon here (a masked field opened; an unmasked
    // field has nothing to reveal). It flips only `set_visibility` on this widget, as
    // `TextEditOpened` does for the initial state; nothing sent to Roku and not the
    // `masked` flag Roku assigned changes. That keeps it safe: a correction typed after
    // revealing goes through this widget's native click-to-position editing, which was
    // never subject to the mid-string reconciliation problem documented on
    // `TextEditChanged::masked` (that problem is a cursor move on Roku's side, which this
    // widget cannot see).
    {
        let user_revealed = user_revealed.clone();
        let entry_for_icon = entry.clone();
        entry.connect_icon_press(move |_entry, position| {
            if position != gtk::EntryIconPosition::Secondary {
                return;
            }
            let revealed = !user_revealed.get();
            user_revealed.set(revealed);
            entry_for_icon.set_visibility(revealed);
            entry_for_icon.set_icon_from_icon_name(
                gtk::EntryIconPosition::Secondary,
                Some(if revealed { "view-conceal-symbolic" } else { "view-reveal-symbolic" }),
            );
        });
    }

    {
        let keyboard_toggle = keyboard_toggle.clone();
        entry.buffer().connect_text_notify(move |buffer| {
            if *syncing_from_roku.borrow() || !keyboard_toggle.is_active() {
                return;
            }
            let text = buffer.text().to_string();
            if let Some(cmd_tx) = notification_session.borrow().as_ref() {
                let _ = cmd_tx.send(crate::notifications::Command::SetText(text));
            }
        });
    }

    // Centralizes "a focus-stealing button was pressed while typing": instead of wiring
    // every button that should end text entry (Power, Back, Home, Faves, the sidebar back
    // chevron), this reacts to text_entry losing focus for any reason and turns the
    // keyboard toggle off. Buttons that should not interrupt typing (the d-pad, Private
    // Listening, playback controls) use `can_focus(false)` at construction, so they never
    // take focus and this never fires for them.
    {
        let keyboard_toggle = keyboard_toggle.clone();
        let focus_controller = gtk::EventControllerFocus::new();
        focus_controller.connect_leave(move |_controller| {
            // Deferred via idle_add_local_once: GTK gives a pressed button (Home, where this
            // surfaced) focus during its press, before the matching release/"clicked". That
            // focus change fires this handler synchronously inside Home's press handling, and
            // `keyboard_toggle.set_active(false)` there cascades into a Stack child swap and a
            // `text_entry.set_text` call: widget-hierarchy churn in the middle of Home's gesture.
            // That made Home's "clicked" not fire on the first press (the keyboard closed, the
            // Home key was never sent, and a second tap was needed). Deferring to the next idle
            // iteration lets the gesture finish first.
            let keyboard_toggle = keyboard_toggle.clone();
            glib::idle_add_local_once(move || {
                if keyboard_toggle.is_active() {
                    keyboard_toggle.set_active(false);
                }
            });
        });
        entry.add_controller(focus_controller);
    }

    entry.connect_activate(move |_| {
        send_key(&selected, crate::ecp::Key::Enter);
    });

    entry
}

fn dpad_cluster(selected: SelectedDevice, tiers: &ScaleRegistry) -> gtk::Widget {
    let grid = gtk::Grid::builder()
        .row_spacing(0)
        .column_spacing(0)
        .halign(gtk::Align::Center)
        // No margin: spaced from neighboring rows by the vertical_spacer() calls around it in
        // remote_page. Internal spacing between the bullets and OK is zero: with the sharp
        // inner corners of each button (see main.rs's
        // `.dpad-left/-right/-up/-down/.dpad-ok-sharp`), that makes the cross read as one
        // continuous rounded shape instead of five buttons with seams.
        .build();

    // 16px rounded corner on the outward-facing side
    // (.dpad-left/.dpad-right/.dpad-up/.dpad-down, main.rs), sharp (0px) corners facing
    // OK, so the cross reads as one rounded shape with OK flush in the middle (with the
    // zero grid spacing above). Left/right and up/down extend the same distance from OK
    // (DPAD_BULLET_LENGTH) to balance the cross. Left/right's height matches OK's so the
    // row lines up; up/down's width matches OK's so the column lines up.
    const DPAD_BULLET_LENGTH: i32 = 80;
    const OK_SIDE: i32 = 86;

    // can_focus(false) on every button here: using the d-pad to move Roku's on-screen
    // cursor for a mid-word edit (see text_entry) must not take keyboard focus from
    // text_entry and dismiss the on-screen keyboard. A GTK4 button grabs focus on
    // click/tap by default; this opts out without affecting tappability (can_focus and
    // can_target are separate; see text_entry).
    //
    // `.suggested-action` (Adwaita's accent-color class, the purple OK uses) on all four;
    // the direction buttons otherwise render in the theme's default button color.
    let left = gtk::Button::builder()
        .child(&scaled_icon(tiers, "go-previous-symbolic", 14))
        .width_request(DPAD_BULLET_LENGTH)
        .height_request(OK_SIDE)
        .can_focus(false)
        .build();
    left.add_css_class("dpad-left");
    left.add_css_class("suggested-action");
    scale_size(tiers, left.upcast_ref(), 80, 86);

    let right = gtk::Button::builder()
        .child(&scaled_icon(tiers, "go-next-symbolic", 14))
        .width_request(DPAD_BULLET_LENGTH)
        .height_request(OK_SIDE)
        .can_focus(false)
        .build();
    right.add_css_class("dpad-right");
    right.add_css_class("suggested-action");
    scale_size(tiers, right.upcast_ref(), 80, 86);

    let up = gtk::Button::builder()
        .child(&scaled_icon(tiers, "go-up-symbolic", 14))
        .width_request(OK_SIDE)
        .height_request(DPAD_BULLET_LENGTH)
        .can_focus(false)
        .build();
    up.add_css_class("dpad-up");
    up.add_css_class("suggested-action");
    scale_size(tiers, up.upcast_ref(), 86, 80);

    let down = gtk::Button::builder()
        .child(&scaled_icon(tiers, "go-down-symbolic", 14))
        .width_request(OK_SIDE)
        .height_request(DPAD_BULLET_LENGTH)
        .can_focus(false)
        .build();
    down.add_css_class("dpad-down");
    down.add_css_class("suggested-action");
    scale_size(tiers, down.upcast_ref(), 86, 80);

    let select = gtk::Button::builder()
        .width_request(OK_SIDE)
        .height_request(OK_SIDE)
        .can_focus(false)
        .build();
    select.add_css_class("dpad-ok-sharp");
    select.add_css_class("suggested-action");
    scale_size(tiers, select.upcast_ref(), 86, 86);

    // Built explicitly instead of via the button builder's `.label("OK")`, which parents
    // an internal GtkLabel as the button's child; reparenting that into the Overlay below
    // would move an already-parented widget. The label is created here and not parented
    // to `select` until it goes into the Overlay.
    let ok_label = gtk::Label::new(Some("OK"));
    // 13: at 174% scale (multiplier ≈1.157, the reference point where icons and text look
    // right on device) the scaled size lands near GTK's default label size (~15px),
    // matching how this text looked before any scaling existed.
    scale_label(tiers, &ok_label, 13);

    // A circle outline (not a filled disk) inscribed in OK's square (diameter = OK's side,
    // touching the midpoint of all four edges) over the button's normal content. Unfilled,
    // so the button's purple (suggested-action) and the label's white text show through
    // the interior. A filled white disk needed the label recolored to stay legible, and a
    // much larger shape behind the whole d-pad cluster was wrong; this is confined to the
    // one button. border-radius: 9999px clamps to half OK_SIDE, giving a true circle
    // rather than a rounded rect; hexpand/vexpand fill the button's padding-free content
    // area (dpad-ok-sharp zeroes padding/min-size so it is exactly OK_SIDE×OK_SIDE).
    let ring = gtk::Box::builder().hexpand(true).vexpand(true).build();
    ring.add_css_class("dpad-ok-ring");

    let select_child = gtk::Overlay::new();
    select_child.set_child(Some(&ok_label));
    select_child.add_overlay(&ring);
    select.set_child(Some(&select_child));

    for (btn, key) in [
        (&up, crate::ecp::Key::Up),
        (&down, crate::ecp::Key::Down),
        (&left, crate::ecp::Key::Left),
        (&right, crate::ecp::Key::Right),
        (&select, crate::ecp::Key::Select),
    ] {
        let selected = selected.clone();
        btn.connect_clicked(move |_| send_key(&selected, key));
    }

    grid.attach(&up, 1, 0, 1, 1);
    grid.attach(&left, 0, 1, 1, 1);
    grid.attach(&select, 1, 1, 1, 1);
    grid.attach(&right, 2, 1, 1, 1);
    grid.attach(&down, 1, 2, 1, 1);

    grid.upcast()
}

fn transport_row(selected: SelectedDevice, tiers: &ScaleRegistry) -> (gtk::Widget, gtk::Image) {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(12)
        .homogeneous(true)
        .build();

    let rev = gtk::Button::builder()
        .child(&scaled_icon(tiers, "media-seek-backward-symbolic", 14))
        .hexpand(true)
        .height_request(48)
        .can_focus(false)
        .build();
    rev.add_css_class("remote-rounded-rect");
    scale_height(tiers, rev.upcast_ref(), 48);
    {
        let selected = selected.clone();
        rev.connect_clicked(move |_| send_key(&selected, crate::ecp::Key::Rev));
    }

    // The icon updates live between play/pause (see spawn_play_state_poller), but a click
    // always sends Key::Play: Roku's physical remote also merges them into one toggle.
    // The icon is a status indicator, not a selector.
    //
    // The icon handle, not the GtkButton, is returned as "play_pause_button": the button
    // is not touched after construction, and `.set_icon_name` on a button whose child is
    // this scaled GtkImage replaces it with an unscaled internal one on every icon change,
    // undoing the scaling. `.set_icon_name` on the image changes what it shows without
    // touching its pixel_size.
    let play_pause_icon = scaled_icon(tiers, "media-playback-start-symbolic", 14);
    let play_pause = gtk::Button::builder()
        .child(&play_pause_icon)
        .hexpand(true)
        .height_request(48)
        .can_focus(false)
        .build();
    play_pause.add_css_class("remote-rounded-rect");
    scale_height(tiers, play_pause.upcast_ref(), 48);
    {
        let selected = selected.clone();
        play_pause.connect_clicked(move |_| send_key(&selected, crate::ecp::Key::Play));
    }

    let fwd = gtk::Button::builder()
        .child(&scaled_icon(tiers, "media-seek-forward-symbolic", 14))
        .hexpand(true)
        .height_request(48)
        .can_focus(false)
        .build();
    fwd.add_css_class("remote-rounded-rect");
    scale_height(tiers, fwd.upcast_ref(), 48);
    {
        let selected = selected.clone();
        fwd.connect_clicked(move |_| send_key(&selected, crate::ecp::Key::Fwd));
    }

    row.append(&rev);
    row.append(&play_pause);
    row.append(&fwd);

    spawn_play_state_poller(play_pause_icon.clone(), selected);

    (row.upcast(), play_pause_icon)
}

/// Polls `/query/media-player` (`<player state="play"/>` etc.) every few seconds while a
/// device is selected and swaps the Play/Pause icon to match. A failed or timed-out
/// query leaves the icon as it was instead of flapping to a wrong state.
///
/// Runs alongside `notifications::Event::MediaPlayerStateChanged` (see the central
/// dispatcher in `saved_devices_page`'s row-activated handler): the push updates the
/// icon faster than waiting up to 3s for the next poll, and the poll keeps it correct
/// if a push is missed.
///
/// Takes the icon's `gtk::Image`, not the button; see `transport_row`'s
/// `play_pause_icon` for why.
fn spawn_play_state_poller(icon: gtk::Image, selected: SelectedDevice) {
    glib::spawn_future_local(async move {
        loop {
            glib::timeout_future_seconds(3).await;

            let Some(info) = selected.borrow().clone() else {
                continue;
            };
            let (tx, rx) = async_channel::bounded(1);
            crate::rt::handle().spawn(async move {
                let result = crate::ecp::EcpClient::new(info.ip).media_player_state().await;
                let _ = tx.send(result).await;
            });
            if let Ok(Ok(state)) = rx.recv().await {
                let icon_name = if state == "play" {
                    "media-playback-pause-symbolic"
                } else {
                    "media-playback-start-symbolic"
                };
                icon.set_icon_name(Some(icon_name));
            }
        }
    });
}

/// The two buttons that fit neither "d-pad" nor "transport": Instant Replay (the
/// circular-arrow button on the physical remote) and the "*" Options button, sized like
/// the Private Listening button. They flank a compact three-button volume cluster
/// (down / mute / up), the same "narrow fixed-size thing between two expanding
/// buttons" structure as `nav_row`'s Power button. The row is not `homogeneous`, which
/// would force the cluster to the width of Instant Replay/Options.
fn secondary_row(selected: SelectedDevice, tiers: &ScaleRegistry) -> (gtk::Widget, gtk::Widget) {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(12)
        .build();

    let instant_replay = gtk::Button::builder()
        .child(&scaled_icon(tiers, "object-rotate-left-symbolic", 14))
        .hexpand(true)
        .height_request(48)
        .can_focus(false)
        .build();
    instant_replay.add_css_class("remote-rounded-rect");
    instant_replay.set_tooltip_text(Some("Instant Replay"));
    scale_height(tiers, instant_replay.upcast_ref(), 48);
    {
        let selected = selected.clone();
        instant_replay
            .connect_clicked(move |_| send_key(&selected, crate::ecp::Key::InstantReplay));
    }

    let volume = volume_cluster(selected.clone(), tiers);

    let info = gtk::Button::builder()
        .child(&scaled_icon(tiers, "emergency-number-symbolic", 14))
        .hexpand(true)
        .height_request(48)
        .can_focus(false)
        .build();
    info.add_css_class("remote-rounded-rect");
    info.set_tooltip_text(Some("Options"));
    scale_height(tiers, info.upcast_ref(), 48);
    info.connect_clicked(move |_| send_key(&selected, crate::ecp::Key::Info));

    row.append(&instant_replay);
    row.append(&volume);
    row.append(&info);

    (row.upcast(), volume)
}

/// A compact three-button cluster (Volume Down / Mute toggle / Volume Up) that reads as
/// one unit: zero internal spacing, and each button's CSS
/// (.volume-left/-middle/-right, main.rs) rounds only its outward-facing corner.
/// Whether it shows is decided by the caller (`saved_devices_page`'s row-activated
/// handler, via `DeviceInfo::volume_control_supported()`), mirroring Power's
/// visibility on the assumption that the same devices support both; see that method
/// for how confirmed that is.
///
/// The mute button is a plain `ToggleButton` with its icon swapped between speaker and
/// muted speaker. Roku's current mute state cannot be queried (no known ecp-2
/// notification for it, unlike Play/Pause's `media-player-state-changed`), so unlike
/// the Power button's `spawn_power_state_poller` it never corrects itself against
/// device state and reflects only this button's press history, as other `send_key`-only
/// buttons do.
fn volume_cluster(selected: SelectedDevice, tiers: &ScaleRegistry) -> gtk::Widget {
    const VOLUME_BUTTON_WIDTH: i32 = 48;

    let cluster = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(0)
        .build();

    let down = gtk::Button::builder()
        .child(&scaled_icon(tiers, "list-remove-symbolic", 14))
        .width_request(VOLUME_BUTTON_WIDTH)
        .height_request(48)
        .can_focus(false)
        .build();
    down.add_css_class("volume-left");
    down.set_tooltip_text(Some("Volume Down"));
    scale_size(tiers, down.upcast_ref(), 48, 48);
    {
        let selected = selected.clone();
        down.connect_clicked(move |_| send_key(&selected, crate::ecp::Key::VolumeDown));
    }

    // Icon swap goes through this image handle, not `btn.set_icon_name(...)`, as with
    // play_pause_icon in transport_row: that method would replace this scaled image with
    // an unscaled one.
    let mute_icon = scaled_icon(tiers, "audio-volume-high-symbolic", 14);
    let mute = gtk::ToggleButton::builder()
        .child(&mute_icon)
        .width_request(VOLUME_BUTTON_WIDTH)
        .height_request(48)
        .can_focus(false)
        .build();
    mute.add_css_class("volume-middle");
    mute.set_tooltip_text(Some("Mute"));
    scale_size(tiers, mute.upcast_ref(), 48, 48);
    {
        let selected = selected.clone();
        mute.connect_toggled(move |btn| {
            mute_icon.set_icon_name(Some(if btn.is_active() {
                "audio-volume-muted-symbolic"
            } else {
                "audio-volume-high-symbolic"
            }));
            send_key(&selected, crate::ecp::Key::VolumeMute);
        });
    }

    let up = gtk::Button::builder()
        .child(&scaled_icon(tiers, "list-add-symbolic", 14))
        .width_request(VOLUME_BUTTON_WIDTH)
        .height_request(48)
        .can_focus(false)
        .build();
    up.add_css_class("volume-right");
    up.set_tooltip_text(Some("Volume Up"));
    scale_size(tiers, up.upcast_ref(), 48, 48);
    up.connect_clicked(move |_| send_key(&selected, crate::ecp::Key::VolumeUp));

    cluster.append(&down);
    cluster.append(&mute);
    cluster.append(&up);

    cluster.upcast()
}

/// Keyboard toggle, mic, and Private Listening: grouped as "special mode" toggles and
/// press-and-hold actions, unlike the plain keypress buttons elsewhere.
///
/// Private Listening is a `ToggleButton` whose state is shown by swapping the
/// headphones and headphones-muted (bundled custom) icons plus GTK's active styling,
/// not by resizing or relabeling.
fn listening_row(
    selected: SelectedDevice,
    text_entry: gtk::Entry,
    keyboard_toggle: gtk::ToggleButton,
    faves_or_keyboard: gtk::Stack,
    has_open_text_field: Rc<RefCell<bool>>,
    toast_overlay: adw::ToastOverlay,
    tiers: &ScaleRegistry,
) -> (gtk::Widget, gtk::ToggleButton, gtk::Button) {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(12)
        .homogeneous(true)
        .build();

    // Push-to-talk, matching Roku's ECP semantics for Search (see Key::Search). Uses
    // GestureClick's separate pressed/released signals, since a single `connect_clicked`
    // cannot express press-and-hold. can_focus(false) as for the d-pad and playback
    // controls, so pressing it while typing does not interrupt text entry. Built before
    // `selected` moves into `listening_toggle`'s closure below; `row.append(&mic)`
    // happens later, between the keyboard and Private Listening toggles.
    let mic = gtk::Button::builder()
        .child(&scaled_icon(tiers, "audio-input-microphone-symbolic", 14))
        .css_classes(vec!["remote-rounded-rect".to_string()])
        .hexpand(true)
        .height_request(48)
        .can_focus(false)
        .tooltip_text("Voice (hold)")
        .build();
    scale_height(tiers, mic.upcast_ref(), 48);
    {
        let click = gtk::GestureClick::new();
        {
            let selected = selected.clone();
            click.connect_pressed(move |_gesture, _n_press, _x, _y| {
                send_key_down(&selected, crate::ecp::Key::Search);
            });
        }
        {
            let selected = selected.clone();
            click.connect_released(move |_gesture, _n_press, _x, _y| {
                send_key_up(&selected, crate::ecp::Key::Search);
            });
        }
        mic.add_controller(click);
    }

    {
        let text_entry = text_entry.clone();
        keyboard_toggle.connect_toggled(move |btn| {
            if btn.is_active() {
                if !*has_open_text_field.borrow() {
                    // Manually toggled on with nothing on Roku's screen to type into (auto-enable via
                    // Event::TextEditOpened always sets has_open_text_field first, see
                    // saved_devices_page's dispatcher, so this branch is the "person tapped it with
                    // nothing open" case). Reverts instead of switching to a keyboard view that would
                    // swallow every keystroke (it used to produce only "SetText requested before any
                    // textedit-id is known yet" warnings, with no indication to the person).
                    // set_active(false) re-enters this handler on the `else` branch below, which resets
                    // the button's visual state; GTK signal handling is synchronous and re-entrant, so
                    // this is safe from inside its own toggled handler.
                    btn.set_active(false);
                    toast_overlay.add_toast(adw::Toast::new("No text field open on Roku"));
                    return;
                }
                btn.add_css_class("suggested-action");
                faves_or_keyboard.set_visible_child_name("keyboard");
                text_entry.grab_focus();
                // No session-starting logic here: the notifications session (notifications.rs) runs
                // for as long as a device is selected, independent of this toggle (see
                // saved_devices_page's row-activated handler), so it can auto-enable this toggle on
                // Event::TextEditOpened and keep Play/Pause status live with keyboard mode off. This
                // toggle controls the visual/focus state and whether text_entry's edits are
                // forwarded (see its is_active() gate).
            } else {
                btn.remove_css_class("suggested-action");
                faves_or_keyboard.set_visible_child_name("faves");
                // Starts fresh the next time the toggle turns on. No syncing_from_roku guard: this
                // widget's notify::text handler checks keyboard_toggle.is_active() before forwarding
                // (see text_entry), and is_active() is already false here, so clearing the buffer
                // cannot echo back out.
                text_entry.set_text("");
                // No explicit grab_focus() (an earlier version moved focus to the toggle button):
                // this path runs both when the user taps the toggle (which focuses it on click) and
                // when text_entry's focus-leave listener turns it off because another focus-stealing
                // button (Back, Home, Power, Faves, ...) was pressed. Grabbing focus here would steal
                // it back from that button.
            }
        });
    }

    // Icon swap goes through this image handle throughout the connect_toggled closure
    // below, not `btn.set_icon_name(...)`, as with mute_icon/play_pause_icon: that method
    // would replace this scaled image with an unscaled one.
    let listening_icon = scaled_icon(tiers, "headphones-muted-symbolic", 14);
    let listening_toggle = gtk::ToggleButton::builder()
        .child(&listening_icon)
        .css_classes(vec!["remote-rounded-rect".to_string()])
        .hexpand(true)
        .height_request(48)
        .can_focus(false)
        .tooltip_text("Private Listening")
        .build();
    scale_height(tiers, listening_toggle.upcast_ref(), 48);

    // Holds the active session while the toggle is on. Turning it off calls `.stop()`
    // explicitly and drops it; background tasks and the audio thread wind down from there
    // without blocking the GTK thread.
    let session: Rc<RefCell<Option<crate::listening::ListeningHandle>>> = Rc::new(RefCell::new(None));

    listening_toggle.connect_toggled(move |btn| {
        if btn.is_active() {
            let Some(info) = selected.borrow().clone() else {
                tracing::warn!("private listening toggled with no device selected");
                btn.set_active(false);
                return;
            };
            listening_icon.set_icon_name(Some("audio-headphones-symbolic"));
            btn.add_css_class("suggested-action");

            let session = session.clone();
            let btn = btn.clone();
            let selected_for_mpris = selected.clone();
            let (tx, rx) = async_channel::bounded(1);
            crate::rt::handle().spawn(async move {
                let client = crate::ecp::EcpClient::new(info.ip.clone());
                // Checks the capability first: device-info's supports-private-listening flag avoids
                // discovering "this Roku can't do this" only after attempting the ECP-2/RTP
                // handshake. If the capability check itself fails (network hiccup), that is not
                // treated as "unsupported": the real attempt proceeds and its error handling is the
                // gate.
                if let Ok(device_info) = client.device_info().await {
                    if !device_info.supports_private_listening {
                        let _ = tx.send(Err(anyhow::anyhow!("this device doesn't support Private Listening"))).await;
                        return;
                    }
                }

                let result = crate::listening::start(info.ip, info.name).await;
                let _ = tx.send(result).await;
            });
            glib::spawn_future_local(async move {
                match rx.recv().await {
                    Ok(Ok(handle)) => {
                        // Watches for `ecp2_keepalive` detecting that the device is gone (not a requested
                        // stop, see `ListeningHandle::device_lost_rx`) and turns the toggle off itself,
                        // reusing the manual toggle-off cleanup path below. Read before `btn` moves into the
                        // watcher below.
                        let still_on = btn.is_active();
                        let device_lost_rx = handle.device_lost_rx.clone();
                        let btn = btn.clone();
                        glib::spawn_future_local(async move {
                            if device_lost_rx.recv().await.is_ok() {
                                btn.set_active(false);
                            }
                        });

                        *session.borrow_mut() = Some(handle);
                        if still_on {
                            crate::mpris::enable(move |key| send_key(&selected_for_mpris, key));
                        }
                    }
                    Ok(Err(err)) => {
                        tracing::warn!(%err, "failed to start private listening");
                        btn.set_active(false);
                    }
                    Err(_) => {}
                }
            });
        } else {
            listening_icon.set_icon_name(Some("headphones-muted-symbolic"));
            btn.remove_css_class("suggested-action");
            crate::mpris::disable();
            if let Some(handle) = session.borrow_mut().take() {
                handle.stop();
            }
        }
    });

    row.append(&keyboard_toggle);
    row.append(&mic);
    row.append(&listening_toggle);

    (row.upcast(), listening_toggle, mic)
}


/// Re-renders every Fave button for the current `selected`, called when the selected
/// device changes (`saved_devices_page`'s row-activated handler), instead of waiting
/// up to 1s for `spawn_fave_button_refresher`'s next poll, which showed the previous
/// device's Faves on every switch. The poller keeps running as the fallback (e.g. for
/// the first render).
fn refresh_fave_buttons_now(buttons: &[gtk::Button], selected: &SelectedDevice) {
    match selected.borrow().clone() {
        Some(info) => {
            for (slot, button) in buttons.iter().enumerate() {
                render_fave_button_for_device(button, &info.usn, slot);
            }
        }
        None => {
            for (slot, button) in buttons.iter().enumerate() {
                render_fave_button_default(button, slot);
            }
        }
    }
}

/// A row of `SLOT_COUNT` app-launcher shortcuts at the bottom of the remote page.
/// Tapping an unset slot opens the app picker (`show_app_picker`), tapping a set slot
/// launches that app, and right-click/long-press on either state reopens the picker
/// (to reassign or clear). Assignments persist per device (`favorite_apps.rs`, keyed
/// by USN).
fn fave_grid(selected: SelectedDevice, tiers: &ScaleRegistry) -> (gtk::Widget, Vec<gtk::Button>) {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(12)
        .halign(gtk::Align::Center)
        .build();

    let mut buttons = Vec::new();
    for slot in 0..crate::favorite_apps::SLOT_COUNT {
        let btn = fave_button(selected.clone(), slot, tiers);
        row.append(&btn);
        buttons.push(btn);
    }

    (row.upcast(), buttons)
}

/// Display size for a Fave button: 96×72, a 4:3 (landscape) ratio matching Roku app
/// logo proportions (and `icon_cache.rs`'s `ICON_WIDTH`/`ICON_HEIGHT`, which crop to
/// the same ratio). Shared as constants so the button and its `Picture`
/// (`render_fave_button_for_device`) stay in sync.
const FAVE_BUTTON_WIDTH: i32 = 96;
const FAVE_BUTTON_HEIGHT: i32 = 72;

/// Fixed-size rounded rectangle (`.fave-rounded-rect` CSS class in main.rs), not a
/// stretched pill like the rest of the remote's buttons and not a square; see
/// `FAVE_BUTTON_WIDTH`/`FAVE_BUTTON_HEIGHT`.
///
/// `hexpand`/`vexpand` are set `false` explicitly because GTK4 propagates a child's
/// expand flags up through its parent: a `gtk::Picture` showing a large source image
/// can end up wanting to expand, inflating this button (and everything in the same
/// homogeneous row/column) past its `width_request`/`height_request`. Setting them
/// here and on the `Picture` in `render_fave_button_for_device` rules that out. This
/// alone did not fix it; see `icon_cache.rs` (the icon file is pre-cropped to the
/// target ratio).
fn fave_button(selected: SelectedDevice, slot: usize, tiers: &ScaleRegistry) -> gtk::Button {
    let button = gtk::Button::builder()
        .width_request(FAVE_BUTTON_WIDTH)
        .height_request(FAVE_BUTTON_HEIGHT)
        .hexpand(false)
        .vexpand(false)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .build();
    button.add_css_class("fave-rounded-rect");
    // Grown with ScaleRegistry at the same 4:3 ratio (96:72, matching
    // FAVE_BUTTON_WIDTH/HEIGHT), so Fave buttons absorb the extra logical room a lower
    // system scale factor leaves, not only the gaps around them.
    scale_size(tiers, button.upcast_ref(), 96, 72);
    // Clips the button's content (the Picture, once set) to the button's bounds and
    // border-radius, so .fave-rounded-rect's rounding applies to the icon and not only
    // the background/border. `overflow` is a GtkWidget property
    // (gtk_widget_set_overflow), not CSS: `overflow: hidden;` in main.rs's stylesheet was
    // dropped by the theme parser ("No property named overflow" warning), so nothing was
    // clipping before this.
    button.set_overflow(gtk::Overflow::Hidden);
    render_fave_button_default(&button, slot);

    {
        let selected = selected.clone();
        let button_for_click = button.clone();
        button.connect_clicked(move |_| {
            let Some(info) = selected.borrow().clone() else {
                tracing::warn!("fave button pressed, no device selected");
                return;
            };
            let assigned = crate::favorite_apps::load(&info.usn)
                .get(slot)
                .cloned()
                .flatten();
            match assigned {
                Some(fave) => {
                    let ip = info.ip.clone();
                    crate::rt::handle().spawn(async move {
                        if let Err(err) =
                            crate::ecp::EcpClient::new(ip).launch_app(&fave.app_id).await
                        {
                            tracing::warn!(%err, "launching fave app failed");
                        }
                    });
                }
                None => show_app_picker(
                    &button_for_click,
                    button_for_click.clone(),
                    selected.clone(),
                    slot,
                ),
            }
        });
    }

    // Right-click and long-press reopen the picker whatever the state (reassign or clear
    // a set Fave).
    let right_click = gtk::GestureClick::new();
    right_click.set_button(3);
    {
        let selected = selected.clone();
        let button = button.clone();
        right_click.connect_pressed(move |_gesture, _n_press, _x, _y| {
            show_app_picker(&button, button.clone(), selected.clone(), slot);
        });
    }
    button.add_controller(right_click);

    let long_press = gtk::GestureLongPress::new();
    {
        let selected = selected.clone();
        let button = button.clone();
        long_press.connect_pressed(move |gesture, _x, _y| {
            // Claims this press-release sequence for the long-press gesture: per GTK4's gesture
            // conflict resolution, claiming denies the sequence to every other gesture on this
            // widget, including GtkButton's internal click-detection gesture. Without it both
            // fired: the picker opened, and the button's `clicked` (button.connect_clicked,
            // above) also fired when the finger lifted, launching the assigned app in addition to
            // opening the picker.
            gesture.set_state(gtk::EventSequenceState::Claimed);
            show_app_picker(&button, button.clone(), selected.clone(), slot);
        });
    }
    button.add_controller(long_press);

    spawn_fave_button_refresher(button.clone(), selected, slot);

    button
}

/// Polls the shared `selected` state (no network: a local `Rc<RefCell>` read and a
/// read of the small favorite_apps JSON file) and re-renders this Fave button when the
/// selected device changes, since its content depends on the device's Faves. Mostly a
/// fallback now: `refresh_fave_buttons_now` handles device selection immediately, and
/// this catches other paths that change `selected` without that helper, and the first
/// render.
fn spawn_fave_button_refresher(button: gtk::Button, selected: SelectedDevice, slot: usize) {
    glib::spawn_future_local(async move {
        let mut last_usn: Option<String> = None;
        loop {
            let current = selected.borrow().clone();
            match current {
                Some(info) if last_usn.as_deref() != Some(info.usn.as_str()) => {
                    last_usn = Some(info.usn.clone());
                    render_fave_button_for_device(&button, &info.usn, slot);
                }
                None if last_usn.is_some() => {
                    last_usn = None;
                    render_fave_button_default(&button, slot);
                }
                _ => {}
            }
            glib::timeout_future_seconds(1).await;
        }
    });
}

/// A generic "add" icon rather than visible "Fave N" text keeps the unset state
/// consistent with a set one (icon-only rounded rectangle); the slot number is in a
/// tooltip.
fn render_fave_button_default(button: &gtk::Button, slot: usize) {
    button.set_tooltip_text(Some(&format!("Fave {}", slot + 1)));
    let icon = gtk::Image::from_icon_name("list-add-symbolic");
    icon.set_pixel_size(32);
    icon.add_css_class("dim-label");
    button.set_child(Some(&icon));
}

fn render_fave_button_for_device(button: &gtk::Button, usn: &str, slot: usize) {
    let assigned = crate::favorite_apps::load(usn).get(slot).cloned().flatten();

    let Some(fave) = assigned else {
        render_fave_button_default(button, slot);
        return;
    };

    button.set_tooltip_text(Some(&fave.name));

    match crate::icon_cache::get(usn, &fave.app_id) {
        Some(path) => {
            // gtk::Image centers the source at its natural size and does not scale it;
            // gtk::Picture is GTK4's scale-to-fit widget (content-fit). Cover fills completely
            // instead of letterboxing.
            //
            // No explicit width_request/height_request: Picture's size request did not reliably
            // constrain what it reports (see icon_cache.rs for the fix, and fave_button for the
            // same issue at the button level). The fix was making the cached file's pixel
            // dimensions equal the target display size. hexpand/vexpand stay false for the
            // expand-propagation reason in fave_button.
            let picture = gtk::Picture::for_filename(&path);
            picture.set_content_fit(gtk::ContentFit::Cover);
            picture.set_can_shrink(true);
            picture.set_hexpand(false);
            picture.set_vexpand(false);
            picture.set_halign(gtk::Align::Fill);
            picture.set_valign(gtk::Align::Fill);
            button.set_child(Some(&picture));
        }
        None => {
            // Fallback for an icon that was never cached (e.g. the fetch failed): the name as
            // text beats an empty button.
            let label = gtk::Label::builder()
                .label(&fave.name)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .max_width_chars(12)
                .build();
            button.set_child(Some(&label));
        }
    }
}

/// The app picker: an `AdwAlertDialog` whose `extra_child` is a scrollable list of
/// installed apps, fetched live via `EcpClient::apps`. "Clear" is a response button
/// (leftmost, beside Cancel), not a list row; see the `add_response("clear", ...)`
/// call. App icons (`EcpClient::icon_bytes`, cached via `icon_cache.rs`) load per row
/// after the list renders, so the picker does not wait on every icon fetch.
fn show_app_picker(parent: &impl IsA<gtk::Widget>, button: gtk::Button, selected: SelectedDevice, slot: usize) {
    let Some(info) = selected.borrow().clone() else {
        tracing::warn!("app picker opened with no device selected");
        return;
    };

    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(vec!["boxed-list".to_string()])
        .build();

    let loading_row = adw::ActionRow::builder().title("Loading apps…").build();
    list.append(&loading_row);

    let scroller = gtk::ScrolledWindow::builder()
        .min_content_height(320)
        .child(&list)
        .build();

    let dialog = adw::AlertDialog::builder().heading("Choose an App").build();
    dialog.set_extra_child(Some(&scroller));
    // "clear" is added before "cancel" assuming AdwAlertDialog renders responses in call
    // order (leftmost first); not independently confirmed, and a GNOME Discourse report
    // ("Few questions about AdwAlertDialog customization") describes the opposite. If
    // "Clear" renders on the right, swap the two add_response calls. Styled destructive
    // (red) as a removal, like `.icon-destructive` on the Power icon, using Adwaita's
    // mechanism for a whole response button.
    dialog.add_response("clear", "Clear");
    dialog.set_response_appearance("clear", adw::ResponseAppearance::Destructive);
    dialog.add_response("cancel", "Cancel");
    dialog.set_close_response("cancel");

    {
        let usn = info.usn.clone();
        let button = button.clone();
        dialog.connect_response(Some("clear"), move |_dialog, _response| {
            crate::favorite_apps::set_slot(&usn, slot, None);
            render_fave_button_default(&button, slot);
        });
    }

    let ip = info.ip.clone();
    let usn = info.usn.clone();
    let (tx, rx) = async_channel::bounded(1);
    crate::rt::handle().spawn(async move {
        let result = crate::ecp::EcpClient::new(ip).apps().await;
        let _ = tx.send(result).await;
    });

    let device_ip = info.ip.clone();
    let dialog_for_apps = dialog.clone();
    glib::spawn_future_local(async move {
        let apps = match rx.recv().await {
            Ok(Ok(apps)) => apps,
            _ => {
                loading_row.set_title("Couldn't load the app list");
                return;
            }
        };
        list.remove(&loading_row);

        for app in apps {
            let row = adw::ActionRow::builder()
                .title(escape_markup(&app.name))
                .activatable(true)
                .build();
            let icon = gtk::Image::from_icon_name("application-x-executable-symbolic");
            row.add_prefix(&icon);
            list.append(&row);

            {
                let dialog = dialog_for_apps.clone();
                let usn = usn.clone();
                let app_id = app.id.clone();
                let name = app.name.clone();
                let button = button.clone();
                row.connect_activated(move |_| {
                    crate::favorite_apps::set_slot(
                        &usn,
                        slot,
                        Some(crate::favorite_apps::FavoriteApp {
                            app_id: app_id.clone(),
                            name: name.clone(),
                        }),
                    );
                    render_fave_button_for_device(&button, &usn, slot);
                    dialog.close();
                });
            }

            spawn_fave_icon_fetch(icon, device_ip.clone(), usn.clone(), app.id.clone());
        }
    });

    dialog.present(Some(parent));
}

/// Fetches (or reuses the cached copy of) one app's icon and applies it to `icon` once
/// available. Used by the app picker's rows and, indirectly, by
/// `render_fave_button_for_device`, which picks up what this cached.
fn spawn_fave_icon_fetch(icon: gtk::Image, ip: String, usn: String, app_id: String) {
    if let Some(path) = crate::icon_cache::get(&usn, &app_id) {
        icon.set_from_file(Some(&path));
        return;
    }

    let (tx, rx) = async_channel::bounded(1);
    let fetch_ip = ip;
    let fetch_app_id = app_id.clone();
    crate::rt::handle().spawn(async move {
        let result = crate::ecp::EcpClient::new(fetch_ip)
            .icon_bytes(&fetch_app_id)
            .await;
        let _ = tx.send(result).await;
    });
    glib::spawn_future_local(async move {
        if let Ok(Ok(bytes)) = rx.recv().await {
            if let Some(path) = crate::icon_cache::save(&usn, &app_id, &bytes) {
                icon.set_from_file(Some(&path));
            }
        }
    });
}
