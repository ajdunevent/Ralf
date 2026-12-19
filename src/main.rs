mod discovery;
mod ecp;
mod favorite_apps;
mod icon_cache;
mod last_device;
mod listening;
mod mpris;
mod notifications;
mod rt;
mod saved_devices;
mod subnet_scan;
mod ui;

use adw::prelude::*;
use gtk::glib;

const APP_ID: &str = "net.dunevent.Ralf";

/// Matches icon_cache.rs's `cache_dir()` convention (XDG_CACHE_HOME, falling back to
/// ~/.cache). Duplicated because that module's version includes its "app-icons"
/// subdirectory.
fn dirs_cache_dir() -> std::path::PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".cache")))
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

fn main() -> glib::ExitCode {
    // Desktop-launcher sessions have no visible stdout/stderr, so RUST_LOG alone does
    // not capture an issue there. A file sink at ~/.cache/ralf/logs/ is always on,
    // independent of RUST_LOG, and rotates daily.
    //
    // It is a second layer alongside the stdout one, which keeps its RUST_LOG-controlled
    // behavior. The file layer's filter is fixed at "ralf=debug" regardless of RUST_LOG.
    //
    // The writer is synchronous: tracing_appender::non_blocking lost lines that were
    // not flushed before exit in testing, which are the lines needed after a force-quit
    // during an issue. Log calls are not on a hot path.
    let log_dir = dirs_cache_dir().join("ralf").join("logs");
    let _ = std::fs::create_dir_all(&log_dir);
    let file_writer = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("ralf.log")
        // Without a cap old days accumulate; logs are pulled within about two days.
        .max_log_files(3)
        .build(&log_dir)
        .expect("failed to set up file logging");

    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::Layer;
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer().with_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "ralf=info".into()),
            ),
        )
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(file_writer)
                .with_ansi(false)
                .with_filter(tracing_subscriber::EnvFilter::new("ralf=debug")),
        )
        .init();
    tracing::info!(path = %log_dir.display(), "file logging active");

    // Required once before any GStreamer API use. Initialized at startup rather than
    // tracking whether Private Listening (listening.rs) has done it.
    gstreamer::init().expect("failed to initialize GStreamer");

    // GStreamer's internal diagnostics (underruns, QoS, clock/sync) are routed into the
    // tracing file log; their default destination, stderr, is invisible from a desktop
    // launch. A session with clean RTP jitter buffer and VDLY stats still had audible
    // jumps during Private Listening; the cause was inside GStreamer's pipeline.
    //
    // Global threshold is Warning (2). An elevated Debug (5) threshold for
    // `rtp*`/`audio*` was unnecessary: the root cause, a `pulsesink` "Got underflow", is
    // itself Warning-level, and the elevated threshold produced 903MB of noise. Elevate
    // specific categories only for a session that needs more detail.
    //
    // `audiobasesink:6` was tried and reverted to "2": the rate of `audiobasesink`
    // discontinuity warnings rose with each round of added instrumentation (about
    // 4.6/min, 4.3/min, 10.8/min) while `ralf_cpu_pct` sat at 118-127% and
    // `systemd-journal` used 6-16% CPU, so the log volume may have inflated or partly
    // caused what it measured.
    gstreamer::log::set_threshold_from_string("2", true);
    gstreamer::log::add_log_function(|category, level, _file, _function, _line, _object, message| {
        let text = message.get().map(|c| c.to_string()).unwrap_or_default();
        let category = category.name();
        match level {
            gstreamer::DebugLevel::Error => tracing::error!(category, "{text}"),
            gstreamer::DebugLevel::Warning => tracing::warn!(category, "{text}"),
            _ => tracing::debug!(category, "{text}"),
        }
    });

    gio::resources_register_include!("ralf.gresource")
        .expect("failed to register resources — did build.rs run?");

    // Tokio runs on its own thread; see rt.rs.
    let app = adw::Application::builder().application_id(APP_ID).build();

    app.connect_activate(|app| {
        adw::StyleManager::default().set_color_scheme(adw::ColorScheme::ForceDark);

        // AdwStyleManager's `accent-color` is read-only, so the accent is forced by
        // redeclaring the CSS custom properties. #6701D4 matches the violet of the app
        // icon's d-pad cross. `style_manager.accent_color()` still reports the system
        // accent.
        //
        // STYLE_PROVIDER_PRIORITY_USER (800) is used instead of APPLICATION (600):
        // Adwaita's accent-tracking stylesheet reasserts itself at APPLICATION priority
        // (e.g. after the ForceDark color-scheme change above), and an APPLICATION-priority
        // override rendered as the system accent. GTK's docs advise against going higher
        // than USER.
        //
        // Other rules in this stylesheet:
        //
        // - .status-online/.status-offline: the Devices screen's reachability dot.
        // - .icon-destructive: red-tinted icon on a normally styled button (Power).
        //   Adwaita's destructive-action class recolors the whole button surface.
        // - .header-flat-button: the header bar's back chevron and status/name title
        //   button (ui/window.rs::header_bar_content). GTK's .flat class did not suppress
        //   their rest-state background here: a rounded box showed behind the chevron,
        //   while the menu button without .flat showed none. Unscoped to pseudo-classes:
        //   GTK's :hover/:active button rules have higher specificity, so this wins only
        //   at rest.
        // - #saved-devices-list row:drop(active): GTK's built-in active-drop-target
        //   pseudo-class, applied automatically. background/border/outline/box-shadow are
        //   reset first because the default is a whole-row highlight, then border-top is
        //   set for a top-only indicator. A manually toggled CSS class did not override
        //   GTK's default; it is a different selector. Scoped to the ListBox's
        //   widget_name, set in saved_devices_page.
        // - .fave-rounded-rect: rounded rectangle for Fave buttons (4:3,
        //   FAVE_BUTTON_WIDTH/HEIGHT in ui/window.rs); the app-icon Picture is clipped to
        //   it. Clipping is set in Rust (button.set_overflow(gtk::Overflow::Hidden)):
        //   `overflow` is a GtkWidget property, not CSS, and `overflow: hidden;` here was
        //   ignored with a "No property named overflow" warning. padding/min-width/
        //   min-height are zeroed because Adwaita's button padding otherwise insets the
        //   icon.
        // - .dpad-left/-right/-up/-down: 16px rounded outward-facing corners, sharp (0px)
        //   toward OK, so the cross reads as one continuous shape.
        // - .dpad-ok-sharp: 0px corners, flush against the bullets; padding and min-size
        //   zeroed as for .fave-rounded-rect so .dpad-ok-ring's inscribed circle matches
        //   OK's square.
        // - .dpad-ok-ring: unfilled circle outline inscribed in OK's square (9999px
        //   border-radius on a bordered transparent box, sized in
        //   ui/window.rs::dpad_cluster to touch the midpoints of OK's edges). It sits in a
        //   small internal Overlay over OK's content, so the purple background and white
        //   label show through.
        // - .remote-rounded-rect: 16px-radius rectangle for the remaining remote buttons
        //   (Back/Home, transport, keyboard/mic/Private Listening, Power). Unlike
        //   .fave-rounded-rect it keeps padding and min-size.
        // - .volume-left/-middle/-right: secondary_row's volume cluster; rounded on the
        //   outward side, sharp where buttons meet, 16px radius. min-size is zeroed so
        //   width_request in ui/window.rs::volume_cluster is respected over Adwaita's
        //   minimum. 6px padding gives the icon room; it does not affect tap target size,
        //   since a small symbolic icon plus 6px comes in under VOLUME_BUTTON_WIDTH and
        //   width_request is the binding constraint.
        // - .keyboard-focus-target: the live-keyboard-forwarding entry
        //   (ui/window.rs::search_entry). It must stay mapped to receive focus but not be
        //   seen, so opacity/border/background/padding are zeroed; visible(false) would
        //   make it unfocusable.
        let accent_css = gtk::CssProvider::new();
        accent_css.load_from_data(
            ":root { --accent-bg-color: #6701D4; --accent-fg-color: white; } \
             .status-online { color: #33d17a; } \
             .status-offline { color: #9a9996; } \
             .icon-destructive { color: #e01b24; } \
             #saved-devices-list row:drop(active) { \
                 background: none; \
                 border: none; \
                 outline: none; \
                 box-shadow: none; \
                 border-top: 6px solid var(--accent-bg-color); \
             } \
             .fave-rounded-rect { \
                 border-radius: 16px; \
                 padding: 0px; \
                 min-width: 0px; \
                 min-height: 0px; \
             } \
             .remote-rounded-rect { \
                 border-radius: 16px; \
             } \
             .dpad-left { \
                 border-top-left-radius: 16px; \
                 border-bottom-left-radius: 16px; \
                 border-top-right-radius: 0px; \
                 border-bottom-right-radius: 0px; \
             } \
             .dpad-right { \
                 border-top-right-radius: 16px; \
                 border-bottom-right-radius: 16px; \
                 border-top-left-radius: 0px; \
                 border-bottom-left-radius: 0px; \
             } \
             .dpad-up { \
                 border-top-left-radius: 16px; \
                 border-top-right-radius: 16px; \
                 border-bottom-left-radius: 0px; \
                 border-bottom-right-radius: 0px; \
             } \
             .dpad-down { \
                 border-bottom-left-radius: 16px; \
                 border-bottom-right-radius: 16px; \
                 border-top-left-radius: 0px; \
                 border-top-right-radius: 0px; \
             } \
             .dpad-ok-sharp { \
                 border-radius: 0px; \
                 padding: 0px; \
                 min-width: 0px; \
                 min-height: 0px; \
             } \
             .dpad-ok-ring { \
                 background: none; \
                 border: 3px solid white; \
                 border-radius: 9999px; \
             } \
             .volume-left { \
                 border-top-left-radius: 16px; \
                 border-bottom-left-radius: 16px; \
                 border-top-right-radius: 0px; \
                 border-bottom-right-radius: 0px; \
                 padding: 6px; \
                 min-width: 0px; \
                 min-height: 0px; \
             } \
             .volume-middle { \
                 border-radius: 0px; \
                 padding: 6px; \
                 min-width: 0px; \
                 min-height: 0px; \
             } \
             .volume-right { \
                 border-top-right-radius: 16px; \
                 border-bottom-right-radius: 16px; \
                 border-top-left-radius: 0px; \
                 border-bottom-left-radius: 0px; \
                 padding: 6px; \
                 min-width: 0px; \
                 min-height: 0px; \
             } \
             .header-flat-button { \
                 background: none; \
                 border: none; \
                 box-shadow: none; \
                 outline: none; \
             } \
             .keyboard-focus-target { \
                 opacity: 0; \
                 min-width: 0px; \
                 min-height: 0px; \
                 padding: 0px; \
                 border: none; \
                 background: none; \
                 box-shadow: none; \
                 outline: none; \
             } \
             .loading-dot { \
                 min-width: 12px; \
                 min-height: 12px; \
                 border-radius: 9999px; \
                 background-color: #5e5c64; \
                 transition: background-color 280ms ease; \
             } \
             .loading-dot.active { \
                 background-color: var(--accent-bg-color); \
             } \
             .loading-dot-large { \
                 min-width: 48px; \
                 min-height: 48px; \
                 border-radius: 9999px; \
                 background-color: #5e5c64; \
                 transition: background-color 280ms ease; \
             } \
             .loading-dot-large.active { \
                 background-color: var(--accent-bg-color); \
             } \
             /* Adwaita's default row:selected styling blends the accent color \
                down instead of using it at full strength, which reads muddy \
                against the dark background. Forces the full-strength accent \
                for the saved-devices and discover lists (both carry \
                .boxed-list). Needs the STYLE_PROVIDER_PRIORITY_USER override \
                above, or it loses to Adwaita's selected-row rule. */ \
             list.boxed-list row:selected { \
                 background-color: var(--accent-bg-color); \
                 color: var(--accent-fg-color); \
             } \
             /* The subtitle label (row > box.header > box.title > \
                label.subtitle, per AdwActionRow's CSS node structure) renders \
                dimmed, which is low-contrast against the solid accent \
                background of a selected row. Bold compensates. */ \
             list.boxed-list row:selected label.subtitle { \
                 font-weight: bold; \
             }",
        );
        if let Some(display) = gtk::gdk::Display::default() {
            gtk::style_context_add_provider_for_display(
                &display,
                &accent_css,
                gtk::STYLE_PROVIDER_PRIORITY_USER,
            );
        }

        // Custom symbolic icons (arrow4-left, headphones-muted) live under this resource
        // path, bundled by build.rs from data/resources.gresource.xml. Adding it here lets
        // gtk::Image::from_icon_name("arrow4-left-symbolic") resolve them like themed icons.
        if let Some(display) = gtk::gdk::Display::default() {
            gtk::IconTheme::for_display(&display)
                .add_resource_path("/net/dunevent/Ralf/icons");
        }

        let window = ui::window::build_window(app);
        window.present();
    });

    app.run()
}
