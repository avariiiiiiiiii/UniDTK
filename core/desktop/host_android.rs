//! Android native Rune launcher host (peer of `host.rs`).
//!
//! Runs the exact `Host` / `shell.rs` desk inside `RuneActivity` with a transparent Vulkan
//! `SurfaceView` over the tablet's live wallpaper, connected to the in-process Android kernel
//! via `ws_client_android`.

#![cfg(target_os = "android")]

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rune::{App, AppSpec, FrameOutcome, ImageCache, WindowOptions};
use serde_json::json;

use crate::desk::Layout;
use crate::inspector::Inspector;
use crate::shell::{on_key, poll, view, Host};
use crate::ws_client::{Inbound, LinkConfig, Outbox, WsClientHandle};

/// Keeps the in-process kernel link alive past `host_android::run()`.
///
/// On Android `App::run()` hands the window spec into Rune's JNI host slot and returns
/// immediately so Android's `Looper` / `Choreographer` drive every frame. Holding the
/// `WsClientHandle` in a local variable dropped it on return, stopping `unidtk-inproc-link`
/// before a single command or kernel event ever reached the desk. Replacing this slot on
/// Activity recreation cleanly stops the old link before the new one attaches.
static ANDROID_LINK: Mutex<Option<WsClientHandle>> = Mutex::new(None);

const FONTS: &[&[u8]] = &[
    include_bytes!("../rune/rune-text-fonts/assets/Inter-Regular.ttf"),
    include_bytes!("../rune/rune-text-fonts/assets/Inter-Medium.ttf"),
    include_bytes!("../rune/rune-text-fonts/assets/Inter-SemiBold.ttf"),
    include_bytes!("../../assets/fonts/Ndot 55/Ndot 55.ttf"),
    include_bytes!("../../assets/fonts/Geist/Geist[wght].ttf"),
];

pub(crate) fn region_scale(render_scale: f32, window_scale: f64) -> f64 {
    if render_scale.is_finite() && render_scale > 0.0 {
        f64::from(render_scale)
    } else if window_scale.is_finite() && window_scale > 0.0 {
        window_scale
    } else {
        2.0
    }
}

enum Delivery {
    Layout(Layout),
    DisplayChanged,
    HomePressed,
    AppsChanged,
    Event {
        event: String,
        payload: serde_json::Value,
        snapshot: bool,
    },
}

fn layout_link(
    ui: rune::AppHandle<Host>,
    outbox: Arc<Outbox>,
    inspector: Arc<Inspector>,
    widgets: &'static [&'static crate::widget::WidgetType],
) -> LinkConfig {
    let ui = Arc::new(Mutex::new(ui));
    let connected_ui = ui.clone();
    let gap_ui = ui.clone();
    let refetch = outbox.clone();
    let sub_outbox = outbox.clone();
    let connected_inspector = inspector.clone();
    let inbound_inspector = inspector;

    let deliver = move |message: Delivery| {
        let Ok(ui) = ui.lock() else { return };
        match message {
            Delivery::Layout(layout) => ui.update(move |state, tx| {
                if state.accept_layout(layout) {
                    tx.instant();
                }
            }),
            Delivery::DisplayChanged => ui.update_if(|state, tx| {
                let changed = state.sync_display_geometry(tx);
                state.refresh_backdrop();
                changed
            }),
            Delivery::HomePressed => ui.update_if(|state, tx| state.handle_android_home(tx)),
            Delivery::AppsChanged => ui.update(|state, _| {
                state.app_drawer.request_apps_refresh(true);
            }),
            Delivery::Event {
                event,
                payload,
                snapshot,
            } => ui.update_if(move |state, tx| state.deliver_event(&event, &payload, snapshot, tx)),
        }
    };

    let ask = move || {
        if let Err(error) = refetch.send("desk_layout_get", json!({}), Some("desk_layout_get")) {
            crate::desktop_host::note(&format!("desk_layout_get not sent: {error}"));
        }
    };
    let ask_again = ask.clone();

    let mut subscriptions = vec![
        "desk-layout-changed",
        "display-changed",
        "ota-state",
        "android-home-pressed",
        "android-apps-changed",
    ];
    for event in widgets.iter().flat_map(|ty| ty.events.iter()) {
        if !subscriptions.contains(event) {
            subscriptions.push(event);
        }
    }

    LinkConfig {
        subscriptions,
        on_connected: Box::new(move || {
            sub_outbox.set_subscription(
                "audio-bands",
                connected_inspector.window_shown.load(Ordering::Acquire),
            );
            ask();
            if let Ok(ui) = connected_ui.lock() {
                ui.update(|state, tx| {
                    crate::menu_desk::retry_failed_lists(state);
                    state.notify_connected(tx);
                    state.app_drawer.request_apps_refresh(true);
                });
            }
        }),
        on_inbound: Box::new(move |inbound| match inbound {
            Inbound::Event { event, payload, .. } if event == "desk-layout-changed" => {
                if let Some(layout) = Layout::from_event(&payload) {
                    deliver(Delivery::Layout(layout));
                }
            }
            Inbound::Event { event, .. } if event == "display-changed" => {
                deliver(Delivery::DisplayChanged);
            }
            Inbound::Event { event, .. } if event == "android-home-pressed" => {
                deliver(Delivery::HomePressed);
            }
            Inbound::Event { event, .. } if event == "android-apps-changed" => {
                deliver(Delivery::AppsChanged);
            }
            Inbound::Event { event, .. }
                if event == "audio-bands"
                    && !inbound_inspector.window_shown.load(Ordering::Acquire) => {}
            Inbound::Event {
                event,
                payload,
                snapshot,
                ..
            } => deliver(Delivery::Event {
                event,
                payload,
                snapshot,
            }),
            Inbound::Gap { event } if event == "desk-layout-changed" => ask_again(),
            Inbound::Gap { event } => {
                if let Ok(ui) = gap_ui.lock() {
                    ui.update(move |state, tx| state.notify_gap(&event, tx));
                }
            }
            Inbound::Reply { ok: true, body, .. } => {
                if let Some(layout) = Layout::from_event(&body) {
                    deliver(Delivery::Layout(layout));
                }
            }
            _ => {}
        }),
    }
}

pub fn run(widgets: &'static [&'static crate::widget::WidgetType]) -> Result<(), String> {
    crate::desktop_host::note("host_android: start");
    rune::ensure_el_hooks();

    let inspector = Inspector::new()?;
    let (width, height) = crate::desktop_host::primary_size();
    let scale = crate::desktop_host::primary_scale() as f32;
    let canvas = (width as f32 / scale, height as f32 / scale);

    let mut spec = AppSpec::new(
        "UniDTK",
        (canvas.0, canvas.1),
        || unreachable!("init is supplied"),
        view,
    );
    spec.fonts = FONTS;
    spec.poll = Some(poll);
    spec.on_key = Some(on_key);

    ImageCache::set_gpu_budget(Some(rune::GpuBudget {
        resident: 16 * 1024 * 1024,
        volatile: 0,
    }));
    spec.setup = Some(|state: &mut Host, waker| {
        let limits = rune::ImageLimits::new()
            .with_gpu_only(true)
            .with_max_side(2048)
            .with_max_alloc(32 * 1024 * 1024)
            .with_stream_animations_over(2 * 1024 * 1024);
        state.images = Some(ImageCache::new(waker).with_default_limits(limits));
    });

    let ui_slot: Arc<std::sync::OnceLock<rune::AppHandle<Host>>> =
        Arc::new(std::sync::OnceLock::new());
    let state_ui = ui_slot.clone();
    let state_inspector = inspector.clone();

    let app = App::new(spec)
        .init(move || Host::new(state_inspector, Some(Layout::empty()), canvas, scale, state_ui, widgets))
        .on_visibility(|state: &mut Host, shown, tx| state.set_window_shown(shown, tx))
        .window_options(WindowOptions::default().transparent(true));

    let handle = app.handle();
    let _ = ui_slot.set(handle.clone());
    if let Ok(mut app_slot) = inspector.app.lock() {
        *app_slot = Some(handle.clone());
    }

    // Prepare the outbox before `app.run()` so `Host::new` sees it from frame 0, then
    // start the link right after `app.run()` registers the host and keep the handle alive
    // in `ANDROID_LINK` (on Android `app.run()` returns immediately).
    let outbox = Outbox::new()?;
    if let Ok(mut slot) = inspector.outbox.lock() {
        *slot = Some(outbox.clone());
    }
    let link_cfg = layout_link(handle.clone(), outbox.clone(), inspector.clone(), widgets);

    let ready_ui = handle.clone();
    let ready_inspector = inspector.clone();
    let commit_inspector = inspector.clone();
    let commit_ui = handle.clone();
    let frame_inspector = inspector.clone();

    let app = app
        .on_window(move |window| {
            crate::desktop_host::set_android_attached(true);
            if let Ok(mut slot) = ready_inspector.window.lock() {
                *slot = Some(window.clone());
            }
            ready_ui.update(|state, _| {
                state.note_window_ready();
                state.note_supervisor_started();
            });
            crate::desktop_host::note("host_android: window ready");
        })
        .on_tree_committed(move |rt| {
            let vp = rt.window_viewport();
            let sc = rt.input_scale();
            let sa = rt.safe_area();
            if vp.0 > 0.0 && vp.1 > 0.0 && sc > 0.0 {
                let phys_w = (vp.0 * sc).round() as i32;
                let phys_h = (vp.1 * sc).round() as i32;
                let prev = crate::desktop_host::primary_size();
                let prev_scale = crate::desktop_host::primary_scale();
                let size_changed = (prev.0 - phys_w).abs() > 1
                    || (prev.1 - phys_h).abs() > 1
                    || (prev_scale - f64::from(sc)).abs() > 0.01;
                crate::desktop_host::set_android_metrics(phys_w, phys_h, f64::from(sc));
                if size_changed || sa.iter().any(|v| *v > 0.5) {
                    let ui = commit_ui.clone();
                    ui.update_if(move |state, tx| {
                        let mut changed = false;
                        if (state.safe_insets[0] - sa[0]).abs() > 0.5
                            || (state.safe_insets[1] - sa[1]).abs() > 0.5
                            || (state.safe_insets[2] - sa[2]).abs() > 0.5
                            || (state.safe_insets[3] - sa[3]).abs() > 0.5
                        {
                            state.safe_insets = sa;
                            state.app_drawer.sync_geometry(state.canvas, sa[0], sa[2]);
                            changed = true;
                        }
                        if size_changed {
                            changed |= state.apply_display_metrics((phys_w, phys_h), sc, tx);
                        }
                        changed
                    });
                }
            }
            if let Ok(mut snap) = commit_inspector.snapshot.lock() {
                snap.committed += 1;
                snap.render_scale = sc;
                snap.render_viewport = vp;
            }
        })
        .on_frame_encoded(move |frame| {
            if let Ok(mut snap) = frame_inspector.snapshot.lock() {
                snap.last_frame = Some(Instant::now());
                match frame.outcome() {
                    FrameOutcome::Drawn => snap.drawn += 1,
                    FrameOutcome::Unchanged => snap.unchanged += 1,
                    _ => snap.skipped += 1,
                }
            }
        });

    app.run();
    let ws_client = crate::ws_client::connect_link(0, String::new(), outbox, link_cfg)?;
    if let Ok(mut slot) = ANDROID_LINK.lock() {
        *slot = Some(ws_client);
    }
    Ok(())
}
