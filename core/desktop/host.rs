//! The native desk: one transparent window under the desktop icons, drawing the widgets the
//! kernel's layout places (`desk.rs`), with the inspector door and the kernel link.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use rune::{App, AppSpec, FrameOutcome, ImageCache, WindowOptions};
use serde_json::json;
use crate::desk::Layout;
use crate::shell::{on_key, poll, view, Host};
use crate::inspector::Inspector;
use crate::supervisor::{ControlCommand, ControlSink, StartHandshake};
use crate::ws_client::{HostRegistrationInfo, Inbound, LinkConfig, Outbox, WsClientHandle};

/// Replaces Rune's bundled Inter (kept as the sans slot), with the theme's own faces: Ndot
/// (`fontDisplay`) and Geist (`fontBody`), converted from the page's WOFF2 because Rune reads
/// TrueType. Segoe UI, Consolas and Cascadia come from the system.
const FONTS: &[&[u8]] = &[
    include_bytes!("../rune/rune-text-fonts/assets/Inter-Regular.ttf"),
    include_bytes!("../rune/rune-text-fonts/assets/Inter-Medium.ttf"),
    include_bytes!("../rune/rune-text-fonts/assets/Inter-SemiBold.ttf"),
    include_bytes!("../../assets/fonts/Ndot 55/Ndot 55.ttf"),
    include_bytes!("../../assets/fonts/Geist/Geist[wght].ttf"),
];

/// Elements that take input carry one of these key prefixes, and the hit region is built from
/// exactly them: widgets (`widget:clock`), and everything else the host puts on the desk that
/// a click must reach (`hit:` — the menu, its sheets, toasts, the arrange bar). Anything else
/// lets clicks through to the desktop.
/// Elements the window region is made of: what takes the pointer (`widget:`, a card's whole
/// box, and `hit:`), each with at least `RING` round it for a focus ring or an outline, and a
/// card's painted body (`card:`), which adds only what its own shadow reaches. While a card
/// morphs, its body has no shadow and stays inside its box, so the region holds still.
const HIT_KEYS: [&str; 3] = ["card:", "widget:", "hit:"];
const RING: f32 = 8.0;

/// What the kernel link brings to the UI thread: the layout, from the state event, from its
/// catch-up frame after a (re)connect, and from the answer to a `desk_layout_get`; and every
/// event a registered widget type asked for, to the widgets of that type.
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
                if let Some(id) = state.menu.pending_scroll_to_add.clone() {
                    if state.layout.as_ref().is_some_and(|l| {
                        l.config["customPresets"]
                            .as_array()
                            .is_some_and(|a| a.iter().any(|p| p["id"] == id.as_str()))
                    }) {
                        state.menu.pending_scroll_to_add = None;
                        tx.scroll_into_view_in("menu-theme-strip", "hit:preset-add");
                    }
                }
            }),
            Delivery::DisplayChanged => ui.update_if(|state, tx| {
                let changed = state.sync_display_geometry(tx);
                state.refresh_backdrop();
                changed
            }),
            // Drawn again only when a widget asked (`r[shell.redraw-on-change]`).
            Delivery::Event { event, payload, snapshot } => ui.update_if(move |state, tx| state.deliver_event(&event, &payload, snapshot, tx)),
        }
    };
    let ask = move || {
        if let Err(error) = refetch.send("desk_layout_get", json!({}), Some("desk_layout_get")) {
            crate::desktop_host::note(&format!("desk_layout_get not sent: {error}"));
        }
    };
    let ask_again = ask.clone();
    let mut subscriptions = vec!["desk-layout-changed", "display-changed", "ota-state"];
    for event in widgets.iter().flat_map(|ty| ty.events.iter()) {
        if !subscriptions.contains(event) {
            subscriptions.push(event);
        }
    }
    LinkConfig {
        subscriptions,
        on_connected: Box::new(move || {
            sub_outbox.set_subscription("audio-bands", connected_inspector.window_shown.load(Ordering::Acquire));
            ask();
            if let Ok(ui) = connected_ui.lock() {
                ui.update(|state, tx| {
                    crate::menu_desk::retry_failed_lists(state);
                    state.notify_connected(tx);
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
            Inbound::Event { event, .. } if event == "audio-bands" && !inbound_inspector.window_shown.load(Ordering::Acquire) => {
                // Visual-only 30 Hz spectrum stream: drop on the WS thread before `update_if`,
                // which would otherwise wake the hidden UI event loop on every sample.
            }
            Inbound::Event { event, payload, snapshot, .. } => deliver(Delivery::Event { event, payload, snapshot }),
            Inbound::Gap { event } if event == "desk-layout-changed" => ask_again(),
            Inbound::Gap { event } => {
                if let Ok(ui) = gap_ui.lock() {
                    ui.update(move |state, tx| state.notify_gap(&event, tx));
                }
            }
            // Only the layout's own answer carries a `config`; another command's is not a desk.
            Inbound::Reply { ok: true, body, .. } => {
                if let Some(layout) = Layout::from_event(&body) {
                    deliver(Delivery::Layout(layout));
                }
            }
            _ => {}
        }),
    }
}

enum Delivery {
    Layout(Layout),
    DisplayChanged,
    Event { event: String, payload: serde_json::Value, snapshot: bool },
}

const SAMPLES: usize = 512;
pub(crate) const DISCOVERY_ATTEMPTS: usize = 120;
pub(crate) const DISCOVERY_INTERVAL: Duration = Duration::from_millis(250);

static ATTACH_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

fn spawn_attach_worker(
    name: &'static str,
    hwnd: isize,
    max_attempts: usize,
    inspector: Arc<Inspector>,
    ui: rune::AppHandle<Host>,
    fail_on_exhaust: bool,
    ws_slot: Arc<Mutex<Option<WsClientHandle>>>,
) {
    if ATTACH_IN_PROGRESS.swap(true, Ordering::AcqRel) { return; }
    let worker_inspector = inspector.clone();
    let spawn = std::thread::Builder::new().name(name.into()).spawn(move || {
        let mut result = Err("desktop unavailable".to_string());
        for attempt in 0..max_attempts {
            if worker_inspector.stopping.load(Ordering::Acquire) { break; }
            result = match crate::desktop_host::discover_with_attempt(attempt) {
                Ok(parent) => {
                    let attached_ws = ws_slot.clone();
                    let (done, outcome) = std::sync::mpsc::channel();
                    ui.update(move |state, tx| {
                        let result = if state.inspector.stopping.load(Ordering::Acquire) {
                            Err("desktop stopping".into())
                        } else {
                            crate::desktop_host::attach_to(hwnd, parent).map(|()| {
                                state.inspector.hwnd.store(hwnd, Ordering::Release);
                                state.sync_display_geometry(tx);
                                if let Err(error) = publish_region(&state.inspector) {
                                    state.inspector.fail(error);
                                }
                                if let Some(w) = state.inspector.window.lock().ok().and_then(|g| g.clone()) {
                                    w.sync_viewport();
                                    w.recheck_occlusion();
                                }
                                sync_registration(&state.inspector, &attached_ws);
                                crate::desktop_host::note(&format!(
                                    "host attached under {}", crate::desktop_host::host_description()
                                ));
                            })
                        };
                        let _ = done.send(result);
                    });
                    // Keep discovery single-flight until the UI has validated the HWND. If
                    // Explorer changed meanwhile, try the new topology on the same worker.
                    loop {
                        match outcome.recv_timeout(DISCOVERY_INTERVAL) {
                            Ok(result) => break result,
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                                if !worker_inspector.stopping.load(Ordering::Acquire) => {}
                            Err(_) => break Err("desktop UI stopped".into()),
                        }
                    }
                }
                Err(error) => Err(error),
            };
            if result.is_ok() || worker_inspector.stopping.load(Ordering::Acquire) { break; }
            if !crate::desktop_host::owns_window(hwnd) {
                worker_inspector.fail("Explorer destroyed the desktop child".into());
                break;
            }
            std::thread::sleep(DISCOVERY_INTERVAL);
        }
        ATTACH_IN_PROGRESS.store(false, Ordering::Release);
        if let Err(error) = result {
            if worker_inspector.stopping.load(Ordering::Acquire) { return; }
            if fail_on_exhaust {
                worker_inspector.fail(format!("desktop discovery exhausted: {error}"));
            } else {
                crate::desktop_host::note(&format!("reattach exhausted: {error}"));
            }
        }
    });
    if let Err(error) = spawn {
        ATTACH_IN_PROGRESS.store(false, Ordering::Release);
        if fail_on_exhaust {
            inspector.fail(format!("desktop worker failed: {error}"));
        } else {
            crate::desktop_host::note(&format!("desktop worker failed: {error}"));
        }
    }
}

pub fn run(widgets: &'static [&'static crate::widget::WidgetType]) -> Result<(), String> {
    let host_started = Instant::now();
    crate::desktop_host::ensure_dpi_awareness();
    let _instance = crate::desktop_host::acquire_single_instance()?;
    let supervised = std::env::args().any(|arg| arg == "--supervised");
    crate::desktop_host::note(&format!("host: start supervised={supervised}"));
    rune::ensure_el_hooks();
    // Warm DX12 instance, Intel adapter, D3D12 device, and precompiled DXBC uber
    // pipeline on a background thread immediately so GPU init overlaps with
    // inspector setup, event loop startup, and window creation.
    rune::warm_gpu(rune::wgpu::Features::empty());
    let inspector = Inspector::new()?;
    let (width, height) = crate::desktop_host::primary_size();
    let state_inspector = inspector.clone();
    let ws_slot: Arc<Mutex<Option<WsClientHandle>>> = Arc::new(Mutex::new(None));
    let scale = crate::desktop_host::primary_scale() as f32;
    let canvas = (width as f32 / scale, height as f32 / scale);
    let mut spec = AppSpec::new("UniDTK desktop", (canvas.0, canvas.1), || unreachable!("init is supplied"), view);
    spec.fonts = FONTS;
    spec.poll = Some(poll);
    spec.on_key = Some(on_key);
    // Release decoded CPU pixel buffers immediately after GPU upload (`gpu_only`) and
    // cap standalone image texture residency to 16 MiB so browsing Explorer, Telegram,
    // and MP3 covers does not accumulate unbounded RAM over long sessions.
    ImageCache::set_gpu_budget(Some(rune::GpuBudget {
        resident: 16 * 1024 * 1024,
        volatile: 0,
    }));
    // The menu's SVG icons rasterize on the image cache's workers, which wake the desk.
    spec.setup = Some(|state: &mut Host, waker| {
        let limits = rune::ImageLimits::new()
            .with_gpu_only(true)
            .with_max_side(2048)
            .with_max_alloc(32 * 1024 * 1024)
            .with_stream_animations_over(2 * 1024 * 1024);
        state.images = Some(ImageCache::new(waker).with_default_limits(limits));
    });
    let ui_slot: Arc<std::sync::OnceLock<rune::AppHandle<Host>>> = Arc::new(std::sync::OnceLock::new());
    let state_ui = ui_slot.clone();
    // Without a kernel there is nobody to ask: draw the module defaults.
    let app = App::new(spec).init(move || Host::new(state_inspector, (!supervised).then(Layout::empty), canvas, scale, state_ui, widgets))
        .on_visibility(|state: &mut Host, shown, tx| state.set_window_shown(shown, tx))
        .open_inactive()
        .window_options(
            WindowOptions::default()
                .transparent(true)
                .borderless(true)
                .visible(false)
                // Safe even if a covered launch never draws. Enable input only once a
                // successful attach and an actual widget region have both been published.
                .click_through(true)
                .resizable(false)
                .physical_size((width as u32, height as u32))
                .position((0, 0))
                .windows(|w| w.skip_taskbar(true)),
        );
    let handle = app.handle();
    let _ = ui_slot.set(handle.clone());
    if let Ok(mut app_slot) = inspector.app.lock() {
        *app_slot = Some(handle.clone());
    }
    let quit_handle = handle.clone();
    inspector.start(supervised, move || quit_handle.quit())?;

    let active_generation = Arc::new(AtomicU64::new(0));
    let focused_input = Arc::new(AtomicBool::new(false));
    // The kernel's last input generation the desk accepted (`ControlMessage::FocusLost`).
    let input_generation = Arc::new(AtomicU64::new(0));
    if supervised {
        struct SupervisedSink {
            widgets: &'static [&'static crate::widget::WidgetType],
            inspector: Arc<Inspector>,
            ui: rune::AppHandle<Host>,
            ws_slot: Arc<Mutex<Option<WsClientHandle>>>,
            active_generation: Arc<AtomicU64>,
            /// The kernel's last input generation the desk accepted (`ControlMessage::FocusLost`).
            input_generation: Arc<AtomicU64>,
        }
        impl ControlSink for SupervisedSink {
            fn on_start(&mut self, handshake: StartHandshake) {
                self.active_generation.store(handshake.generation, Ordering::Release);
                crate::desktop_host::note(&format!(
                    "supervisor: start gen={} nonce={} ws_port={:?}",
                    handshake.generation, handshake.instance_nonce, handshake.ws_port
                ));
                self.ui.update(|state, _| state.note_supervisor_started());
                if let (Some(port), Some(token)) = (handshake.ws_port, handshake.ws_token) {
                    let hwnd = self.inspector.hwnd.load(Ordering::Acquire);
                    let attached = hwnd != 0 && crate::desktop_host::window_is_attached(hwnd);
                    let ready = self.inspector.is_ready(attached).unwrap_or(false);
                    let info = HostRegistrationInfo {
                        pid: std::process::id(),
                        generation: handshake.generation,
                        instance_nonce: handshake.instance_nonce,
                        inspector_port: self.inspector.port(),
                        attached,
                        ready,
                    };
                    let inspector = self.inspector.clone();
                    let linked = Outbox::new().and_then(|outbox| {
                        if let Ok(mut slot) = inspector.outbox.lock() {
                            *slot = Some(outbox.clone());
                        }
                        let config = layout_link(self.ui.clone(), outbox.clone(), inspector.clone(), self.widgets);
                        crate::ws_client::connect_link(port, token, outbox, config)
                    });
                    match linked {
                        Ok(client) => {
                            client.set_registration(info);
                            // Stopping joins the old link's thread, which can wait seconds in a
                            // handshake: never while holding the lock the UI thread takes.
                            let old = self.ws_slot.lock().ok().and_then(|mut slot| slot.replace(client));
                            if let Some(old) = old {
                                old.stop();
                            }
                            // Close the race window if a commit or attach finished while connecting.
                            sync_registration(&self.inspector, &self.ws_slot);
                        }
                        Err(err) => crate::desktop_host::note(&format!("ws_client start: {err}")),
                    }
                }
            }

            fn on_taskbar_created(&mut self) {
                crate::desktop_host::taskbar_created();
                let hwnd = self.inspector.hwnd.load(Ordering::Acquire);
                if hwnd != 0 {
                    if !crate::desktop_host::owns_window(hwnd) {
                        self.inspector.fail("Explorer destroyed the desktop child".into());
                        return;
                    }
                    crate::desktop_host::note("supervisor: TaskbarCreated -> re-attaching desktop");
                    spawn_attach_worker(
                        "desktop-reattach",
                        hwnd,
                        DISCOVERY_ATTEMPTS,
                        self.inspector.clone(),
                        self.ui.clone(),
                        false,
                        self.ws_slot.clone(),
                    );
                }
            }

            fn on_display_changed(&mut self) {
                self.ui.update_if(|state, tx| {
                    let changed = state.sync_display_geometry(tx);
                    state.refresh_backdrop();
                    changed
                });
            }

            fn on_show(&mut self) {
                let hwnd = self.inspector.hwnd.load(Ordering::Acquire);
                if hwnd != 0 && !crate::desktop_host::window_is_attached(hwnd) {
                    spawn_attach_worker(
                        "desktop-show",
                        hwnd,
                        20,
                        self.inspector.clone(),
                        self.ui.clone(),
                        false,
                        self.ws_slot.clone(),
                    );
                }
            }

            fn on_inject_key(&mut self, cmd: ControlCommand) {
                let current_gen = self.active_generation.load(Ordering::Acquire);
                let (input_generation, vk) = match &cmd {
                    ControlCommand::InjectKey { generation, input_generation, vk, .. } => {
                        if *generation != current_gen {
                            note_dropped_key(*vk, &format!("host generation {generation}, the desk runs {current_gen}"));
                            return;
                        }
                        (*input_generation, *vk)
                    }
                    _ => return,
                };
                // A key the kernel queued before the desk lost the keyboard arrives after its
                // `FocusLost`; delivering it would type into the app behind the user's back.
                // The blur advanced the desk's generation, so an older key is dropped here.
                let accepted = self.input_generation.load(Ordering::Acquire);
                if input_generation < accepted {
                    note_dropped_key(vk, &format!("input generation {input_generation} is older than {accepted}"));
                    return;
                }
                let Some(ev) = to_injected_key(&cmd) else {
                    note_dropped_key(vk, "no key it maps to");
                    return;
                };
                let window = self.inspector.window.lock().ok().and_then(|g| g.clone());
                if let Some(w) = window {
                    w.inject_key(ev);
                }
            }

            /// A press on the bare desk closes the top surface, as the page's empty-desk click
            /// does (`setupDesktopOutsideClickHandler`).
            fn on_pointer_outside(&mut self, generation: u64) {
                if generation != self.active_generation.load(Ordering::Acquire) {
                    return;
                }
                self.ui.update(|state: &mut Host, tx| state.pointer_outside(tx));
            }

            /// Wheel travel over a widget (`wallpaper-wheel`): the kernel sends window pixels,
            /// converted with the host window's own DPI (`GetDpiForWindow`) so coordinates stay
            /// aligned with `publish_region`. Stamped with `surface_epoch` and routed via
            /// `update_if` so unconsumed travel never forces a redraw.
            fn on_wheel(&mut self, generation: u64, x: i32, y: i32, delta: i32, touchpad: bool) {
                if generation != self.active_generation.load(Ordering::Acquire) {
                    return;
                }
                let hwnd = self.inspector.hwnd.load(Ordering::Acquire);
                let scale = if hwnd != 0 {
                    self.inspector.effective_scale(hwnd) as f32
                } else {
                    let s = crate::scale();
                    if s > 0.0 && s.is_finite() { s } else { 1.0 }
                };
                let scale = if scale > 0.0 && scale.is_finite() { scale } else { 1.0 };
                let expected_epoch = self.inspector.surface_epoch.load(Ordering::Acquire);
                self.ui.update_if(move |state: &mut Host, tx| {
                    state.wheel(expected_epoch, x as f32 / scale, y as f32 / scale, delta as f32, touchpad, tx)
                });
            }

            fn on_focus_lost(&mut self, generation: u64, input_generation: u64) {
                if generation != self.active_generation.load(Ordering::Acquire) {
                    return;
                }
                // Stamp the desk with the kernel's counter, then blur the focused field: its
                // `on_blur` handler commits or discards the draft, and a key still in flight
                // from before the loss is refused by `on_inject_key`.
                self.input_generation.fetch_max(input_generation, Ordering::AcqRel);
                let window = self.inspector.window.lock().ok().and_then(|g| g.clone());
                if let Some(w) = window {
                    w.inject_focus_lost();
                }
            }

            fn on_stop(&mut self, reason: &str) {
                crate::desktop_host::note(&format!("supervisor: stop reason={reason}"));
                self.inspector.request_quit();
            }
        }

        let sup_inspector = inspector.clone();
        let sup_ui = handle.clone();
        let sup_ws = ws_slot.clone();
        let sup_gen = active_generation.clone();
        let sup_input_gen = input_generation.clone();
        let _ = std::thread::Builder::new()
            .name("host-stdin".into())
            .spawn(move || {
                let mut sink = SupervisedSink {
                    widgets,
                    inspector: sup_inspector,
                    ui: sup_ui,
                    ws_slot: sup_ws,
                    active_generation: sup_gen,
                    input_generation: sup_input_gen,
                };
                let stdin = std::io::stdin();
                let _ = crate::supervisor::read_control_stream(stdin.lock(), &mut sink);
            });
    }

    let on_window = inspector.clone();
    let on_window_ws = ws_slot.clone();
    let on_encoded = inspector.clone();
    let on_committed = inspector.clone();
    let on_committed_ws = ws_slot.clone();
    let on_committed_focus = focused_input.clone();
    let last_commit_drawn_c = std::rc::Rc::new(std::cell::Cell::new(None::<u64>));
    let on_drawn = inspector.clone();
    let on_drawn_ws = ws_slot.clone();
    let on_drawn_focus = focused_input.clone();
    let last_commit_drawn_d = last_commit_drawn_c.clone();
    let result = app.on_window(move |window| {
        window.set_residency_detail(rune::render::residency::ResidencyDetail::LayerPools);
        *on_window.window.lock().unwrap() = Some(window.clone());
        let hwnd = window.with_raw_handle(|raw| match raw.as_raw() {
            raw_window_handle::RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
            _ => None,
        });
        let Ok(Some(hwnd)) = hwnd else {
            on_window.fail("no Win32 window handle".into());
            return;
        };
        let inspector = on_window.clone();
        let ui = handle.clone();
        crate::desktop_host::note(&format!(
            "host: window+gpu ready in {} ms",
            host_started.elapsed().as_millis()
        ));
        {
            let marks: Vec<String> = rune::marks::marks()
                .into_iter()
                .map(|(name, at)| {
                    let ms = at.saturating_duration_since(host_started).as_millis();
                    format!("{name}={ms}ms")
                })
                .collect();
            let notes: Vec<String> = rune::marks::notes()
                .into_iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            crate::desktop_host::note(&format!(
                "host: marks [{}] notes [{}]",
                marks.join(", "),
                notes.join(", ")
            ));
        }
        // Start the deadline only after both window/GPU init and the supervisor `Start` handshake.
        ui.update(|state, _| state.note_window_ready());
        // r[kernel.no-blocking-main-thread], r[kernel.main-thread-once]: shell
        // discovery and retries stay on a worker; only the final attach is on UI.
        spawn_attach_worker(
            "desktop-discovery",
            hwnd,
            DISCOVERY_ATTEMPTS,
            inspector,
            ui,
            true,
            on_window_ws.clone(),
        );
    })
    .on_frame_encoded(move |frame| {
        if let Ok(mut snapshot) = on_encoded.snapshot.lock() {
            match frame.outcome() {
                FrameOutcome::Drawn => snapshot.drawn += 1,
                FrameOutcome::Skipped => snapshot.skipped += 1,
                _ => snapshot.unchanged += 1,
            }
            let sample = |ring: &mut std::collections::VecDeque<f64>, value: Option<f64>| {
                if let Some(value) = value {
                    if ring.len() == SAMPLES { ring.pop_front(); }
                    ring.push_back(value);
                }
            };
            sample(&mut snapshot.encode_ms, frame.encode_ms());
            sample(&mut snapshot.update_ms, frame.update_ms());
            sample(&mut snapshot.cpu_frame_ms, frame.update_ms().zip(frame.encode_ms()).map(|(update, encode)| update + encode));
            snapshot.last_frame = Some(Instant::now());
            if frame.outcome() == FrameOutcome::Drawn {
                // A hitch inside an animation shows as a long gap between two drawn frames.
                let at = frame.at();
                let gap = snapshot.last_drawn_at.map(|last| at.saturating_duration_since(last).as_secs_f64() * 1000.0);
                if let Some(gap) = gap.filter(|gap| *gap < 1000.0) {
                    sample(&mut snapshot.frame_gaps_ms, Some(gap));
                }
                snapshot.last_drawn_at = Some(at);
            }
        }
    })
    .on_tree_committed(move |rt| {
        on_committed.input_count.store(rt.presses(), Ordering::Release);
        let drawn_seq = sync_tree_snapshot(
            rt,
            &on_committed,
            &on_committed_ws,
            &on_committed_focus,
            true,
        );
        last_commit_drawn_c.set(Some(drawn_seq));
    })
    .on_frame_drawn(move |rt| {
        on_drawn.input_count.store(rt.presses(), Ordering::Release);
        let drawn_seq = on_drawn.snapshot.lock().map(|s| s.drawn).unwrap_or(0);
        if last_commit_drawn_d.take() == Some(drawn_seq) {
            return;
        }
        let _ = sync_tree_snapshot(rt, &on_drawn, &on_drawn_ws, &on_drawn_focus, false);
    }).try_run();
    inspector.stop();
    if let Ok(mut slot) = ws_slot.lock() {
        if let Some(client) = slot.take() {
            client.stop();
        }
    }
    result?;
    if let Some(error) = inspector.failure.lock().map_err(|e| e.to_string())?.clone() { return Err(error); }
    Ok(())
}

/// Picks the scale used to convert Rune's committed logical rectangles into Win32 client
/// pixels for `SetWindowRgn` (`r[shell.window-region]`). Always prefers the committed frame's
/// `render_scale` so the region clip stays locked to the painted swapchain even if live OS DPI
/// moved ahead before the next viewport sync.
pub(crate) fn region_scale(render_scale: f32, window_scale: f64) -> f64 {
    if render_scale.is_finite() && render_scale > 0.0 {
        f64::from(render_scale)
    } else if window_scale.is_finite() && window_scale > 0.0 {
        window_scale
    } else {
        1.0
    }
}

/// A window region passes clicks across process boundaries; HTTRANSPARENT alone
/// only walks windows on the same thread. The region also clips what the window shows, so
/// each rect keeps the reach given with it (its shadow's, `ElementInfo::shadow_extent`).
fn hit_region(rects: &[([f32; 4], [f32; 4])], scale: f64) -> Vec<[i32; 4]> {
    rects.iter().map(|(rect, extent)| {
        let [x, y, w, h] = rect.map(f64::from);
        let [l, t, r, b] = extent.map(f64::from);
        let left = ((x - l) * scale).floor() as i32;
        let top = ((y - t) * scale).floor() as i32;
        let right = ((x + w + r) * scale).ceil() as i32;
        let bottom = ((y + h + b) * scale).ceil() as i32;
        [left, top, right - left, bottom - top]
    }).collect()
}

fn sync_registration(inspector: &Inspector, ws_slot: &Arc<Mutex<Option<WsClientHandle>>>) {
    let hwnd = inspector.hwnd.load(Ordering::Acquire);
    let attached = hwnd != 0 && crate::desktop_host::window_is_attached(hwnd);
    let ready = inspector.is_ready(attached).unwrap_or(false);
    if let Ok(slot) = ws_slot.lock() {
        if let Some(client) = slot.as_ref() {
            client.update_registration(inspector.port(), attached, ready);
        }
    }
}

fn sync_tree_snapshot(
    rt: &rune::Runtime<Host>,
    inspector: &Inspector,
    ws_slot: &Arc<Mutex<Option<WsClientHandle>>>,
    focused_input: &AtomicBool,
    from_commit: bool,
) -> u64 {
    // The inspector's description of every element is made only while a tool reads it
    // (`Inspector::tree_in_use`): on every commit of an animation it cost as much as the frame.
    // What the window region and the keys need is read on its own, cheaply.
    let elements = (from_commit && inspector.tree_in_use()).then(|| crate::inspector::describe(rt));
    if from_commit && elements.is_none() {
        inspector.tree_stale.store(true, Ordering::Release);
    }
    let has_focused_text = rt.focus_takes_keys() || inspector.wants_keyboard.load(Ordering::Acquire);
    if focused_input.swap(has_focused_text, Ordering::AcqRel) != has_focused_text {
        if let Ok(slot) = ws_slot.lock() {
            if let Some(client) = slot.as_ref() {
                client.report_input_focus(has_focused_text);
            }
        }
    }
    let drawn_seq = {
        let mut snapshot = inspector.snapshot.lock().unwrap();
        snapshot.render_scale = rt.input_scale();
        snapshot.render_viewport = rt.window_viewport();
        // ElementInfo.parent indexes runtime nodes, not this filtered list.
        // `card:` is first in `HIT_KEYS`: a card's body adds only its shadow's reach.
        snapshot.widget_rects = rt.keyed_regions(&HIT_KEYS).into_iter().map(|(rect, extent, body)| {
            (rect, if body { extent } else { extent.map(|v| v.max(RING)) })
        }).collect();
        if let Some(elements) = elements {
            snapshot.elements = elements;
            inspector.tree_stale.store(false, Ordering::Release);
        }
        if from_commit {
            snapshot.committed += 1;
        }
        snapshot.drawn
    };
    if let Err(error) = publish_region(inspector) {
        inspector.fail(error);
    }
    inspector.tree_seq.fetch_add(1, Ordering::AcqRel);
    sync_registration(inspector, ws_slot);
    drawn_seq
}

/// Both events run on Rune's UI thread. A covered window may draw before attach
/// and never draw again, so attaching must publish the last presented geometry.
fn publish_region(inspector: &Inspector) -> Result<(), String> {
    let hwnd = inspector.hwnd.load(Ordering::Acquire);
    if hwnd == 0 { return Ok(()); }
    let (rects, previous, render_scale) = {
        let snapshot = inspector.snapshot.lock().map_err(|e| e.to_string())?;
        (snapshot.widget_rects.clone(), snapshot.region.clone(), snapshot.render_scale)
    };
    if rects.is_empty() && previous.is_empty() { return Ok(()); }
    let region = hit_region(&rects, region_scale(render_scale, crate::desktop_host::window_scale(hwnd)));
    if previous == region { return Ok(()); }
    let started = Instant::now();
    crate::desktop_host::set_hit_region(hwnd, &region)?;
    let set_ms = started.elapsed().as_secs_f64() * 1000.0;
    if previous.is_empty() && !region.is_empty() {
        // winit still thinks this HWND is top-level. Its style setter would
        // restore WS_POPUP and erase our WS_CHILD after SetParent.
        crate::desktop_host::enable_widget_input(hwnd)?;
    }
    let window = inspector.window.lock().ok().and_then(|g| g.clone());
    inspector.snapshot.lock().map_err(|e| e.to_string())?.region = region;
    if !inspector.window_shown.load(Ordering::Acquire) {
        if let Some(w) = window {
            w.recheck_occlusion();
        }
    }
    // What a region change costs the UI thread (the set and the occlusion check after it), to
    // tell it apart from the gaps between frames (`frame_gap_ms`).
    if let Ok(mut snapshot) = inspector.snapshot.lock() {
        snapshot.region_sets += 1;
        if snapshot.region_ms.len() == SAMPLES { snapshot.region_ms.pop_front(); }
        snapshot.region_ms.push_back(started.elapsed().as_secs_f64() * 1000.0);
        if snapshot.region_set_ms.len() == SAMPLES { snapshot.region_set_ms.pop_front(); }
        snapshot.region_set_ms.push_back(set_ms);
    }
    Ok(())
}

/// A key the kernel forwarded that the desk did not deliver, in `unidtk-desktop.log`: a
/// field that typed nothing had left no trace of where its keys went. Bounded per run.
fn note_dropped_key(vk: u32, why: &str) {
    static NOTED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if NOTED.fetch_add(1, Ordering::Relaxed) < 50 {
        crate::desktop_host::note(&format!("key vk=0x{vk:02X} dropped: {why}"));
    }
}

pub(crate) fn to_injected_key(cmd: &ControlCommand) -> Option<rune::InjectedKey> {
    let ControlCommand::InjectKey {
        vk,
        scan_code: _,
        extended,
        pressed,
        repeat,
        shift,
        ctrl,
        alt,
        win,
        text,
        key_base,
        ..
    } = cmd
    else {
        return None;
    };

    let physical = vk_to_physical(*vk, *extended)?;
    let mods = rune::Mods {
        shift: *shift,
        cmd: *ctrl,
        alt: *alt,
        ctrl: *ctrl,
        logo: *win,
    };

    let key = match *vk {
        0x0D => Some(rune::Key::Enter),
        0x1B => Some(rune::Key::Escape),
        0x08 => Some(rune::Key::Backspace),
        0x09 => Some(rune::Key::Tab),
        0x2E => Some(rune::Key::Delete),
        0x2D => Some(rune::Key::Insert),
        0x24 => Some(rune::Key::Home),
        0x23 => Some(rune::Key::End),
        0x21 => Some(rune::Key::PageUp),
        0x22 => Some(rune::Key::PageDown),
        0x25 => Some(rune::Key::Left),
        0x26 => Some(rune::Key::Up),
        0x27 => Some(rune::Key::Right),
        0x28 => Some(rune::Key::Down),
        0x5D => Some(rune::Key::ContextMenu),
        0x70..=0x87 => Some(rune::Key::Function((*vk - 0x70 + 1) as u8)),
        0x20 => Some(rune::Key::Text(" ".into())),
        _ if mods.cmd && !(mods.ctrl && mods.alt) => physical_to_command_char(physical).map(rune::Key::Command),
        _ => text.as_ref().filter(|s| !s.is_empty()).map(|s| rune::Key::Text(s.clone())),
    };

    Some(rune::InjectedKey {
        physical,
        pressed: *pressed,
        repeat: *repeat,
        mods,
        logical: key.map(|k| rune::KeyEvent { key: k, mods }),
        key_base: *key_base,
    })
}

fn vk_to_physical(vk: u32, extended: bool) -> Option<rune::PhysicalKeyCode> {
    use rune::PhysicalKeyCode::*;
    Some(match vk {
        0x41 => KeyA, 0x42 => KeyB, 0x43 => KeyC, 0x44 => KeyD, 0x45 => KeyE,
        0x46 => KeyF, 0x47 => KeyG, 0x48 => KeyH, 0x49 => KeyI, 0x4A => KeyJ,
        0x4B => KeyK, 0x4C => KeyL, 0x4D => KeyM, 0x4E => KeyN, 0x4F => KeyO,
        0x50 => KeyP, 0x51 => KeyQ, 0x52 => KeyR, 0x53 => KeyS, 0x54 => KeyT,
        0x55 => KeyU, 0x56 => KeyV, 0x57 => KeyW, 0x58 => KeyX, 0x59 => KeyY,
        0x5A => KeyZ,
        0x30 => Digit0, 0x31 => Digit1, 0x32 => Digit2, 0x33 => Digit3, 0x34 => Digit4,
        0x35 => Digit5, 0x36 => Digit6, 0x37 => Digit7, 0x38 => Digit8, 0x39 => Digit9,
        0x60 => Numpad0, 0x61 => Numpad1, 0x62 => Numpad2, 0x63 => Numpad3, 0x64 => Numpad4,
        0x65 => Numpad5, 0x66 => Numpad6, 0x67 => Numpad7, 0x68 => Numpad8, 0x69 => Numpad9,
        0x6A => NumpadMultiply, 0x6B => NumpadAdd, 0x6D => NumpadSubtract,
        0x6E => NumpadDecimal, 0x6F => NumpadDivide,
        0x70 => F1, 0x71 => F2, 0x72 => F3, 0x73 => F4, 0x74 => F5, 0x75 => F6,
        0x76 => F7, 0x77 => F8, 0x78 => F9, 0x79 => F10, 0x7A => F11, 0x7B => F12,
        0x7C => F13, 0x7D => F14, 0x7E => F15, 0x7F => F16, 0x80 => F17, 0x81 => F18,
        0x82 => F19, 0x83 => F20, 0x84 => F21, 0x85 => F22, 0x86 => F23, 0x87 => F24,
        0x0D if extended => NumpadEnter,
        0x0D => Enter,
        0x1B => Escape,
        0x08 => Backspace,
        0x09 => Tab,
        0x20 => Space,
        0x2E => Delete,
        0x2D => Insert,
        0x24 => Home,
        0x23 => End,
        0x21 => PageUp,
        0x22 => PageDown,
        0x25 => ArrowLeft,
        0x26 => ArrowUp,
        0x27 => ArrowRight,
        0x28 => ArrowDown,
        0xBD => Minus,
        0xBB => Equal,
        0xBC => Comma,
        0xBE => Period,
        0xBF => Slash,
        0xBA => Semicolon,
        0xDE => Quote,
        0xDB => BracketLeft,
        0xDD => BracketRight,
        0xDC => Backslash,
        0xC0 => Backquote,
        0x10 | 0xA0 => ShiftLeft,
        0xA1 => ShiftRight,
        0x11 | 0xA2 => ControlLeft,
        0xA3 => ControlRight,
        0x12 | 0xA4 => AltLeft,
        0xA5 => AltRight,
        0x5B => SuperLeft,
        0x5C => SuperRight,
        0x5D => ContextMenu,
        _ => return None,
    })
}

fn physical_to_command_char(physical: rune::PhysicalKeyCode) -> Option<char> {
    use rune::PhysicalKeyCode::*;
    Some(match physical {
        KeyA => 'a', KeyB => 'b', KeyC => 'c', KeyD => 'd', KeyE => 'e',
        KeyF => 'f', KeyG => 'g', KeyH => 'h', KeyI => 'i', KeyJ => 'j',
        KeyK => 'k', KeyL => 'l', KeyM => 'm', KeyN => 'n', KeyO => 'o',
        KeyP => 'p', KeyQ => 'q', KeyR => 'r', KeyS => 's', KeyT => 't',
        KeyU => 'u', KeyV => 'v', KeyW => 'w', KeyX => 'x', KeyY => 'y',
        KeyZ => 'z',
        Digit0 => '0', Digit1 => '1', Digit2 => '2', Digit3 => '3', Digit4 => '4',
        Digit5 => '5', Digit6 => '6', Digit7 => '7', Digit8 => '8', Digit9 => '9',
        Minus => '-', Equal => '=', Comma => ',', Period => '.', Slash => '/',
        Semicolon => ';', Quote => '\'', BracketLeft => '[', BracketRight => ']',
        Backslash => '\\', Backquote => '`',
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn input_edges_include_shadow_and_round_outward_at_fractional_dpi() {
        // The 8 pt ring a focus ring or an outline needs.
        assert_eq!(super::hit_region(&[([24.0, 24.0, 320.0, 80.0], [8.0; 4])], 1.5), vec![[24, 24, 504, 144]]);
        assert_eq!(super::hit_region(&[([8.1, 8.1, 1.0, 1.0], [8.0; 4])], 1.25), vec![[0, 0, 22, 22]]);
        // A shadow that drops 90 pt below and reaches 20 to the right keeps all of it.
        assert_eq!(super::hit_region(&[([24.0, 24.0, 320.0, 80.0], [10.0, 8.0, 20.0, 90.0])], 1.5), vec![[21, 24, 525, 267]]);
        // A card's body without a shadow adds nothing past itself.
        assert_eq!(super::hit_region(&[([24.0, 24.0, 320.0, 80.0], [0.0; 4])], 1.0), vec![[24, 24, 320, 80]]);
        assert!(super::hit_region(&[], 1.5).is_empty());
    }

    #[test]
    fn inject_key_translation_handles_ctrl_a_enter_escape_and_russian_layout() {
        let ctrl_a = crate::supervisor::ControlCommand::InjectKey {
            generation: 1,
            input_generation: 0,
            vk: 0x41,
            scan_code: 30,
            extended: false,
            pressed: true,
            repeat: false,
            shift: false,
            ctrl: true,
            alt: false,
            win: false,
            text: None,
            key_base: Some('ф'),
        };
        let mapped_a = super::to_injected_key(&ctrl_a).expect("ctrl+a maps to InjectedKey");
        assert_eq!(mapped_a.physical, rune::PhysicalKeyCode::KeyA);
        assert!(mapped_a.mods.ctrl && mapped_a.mods.cmd);
        assert_eq!(mapped_a.key_base, Some('ф'));
        assert!(mapped_a.logical.as_ref().is_some_and(|ev| ev.is_command('a')));

        let enter = crate::supervisor::ControlCommand::InjectKey {
            generation: 1, input_generation: 0, vk: 0x0D, scan_code: 28, extended: false, pressed: true, repeat: false,
            shift: false, ctrl: false, alt: false, win: false, text: None, key_base: None,
        };
        let mapped_enter = super::to_injected_key(&enter).expect("enter maps");
        assert_eq!(mapped_enter.physical, rune::PhysicalKeyCode::Enter);
        assert_eq!(mapped_enter.logical.as_ref().map(|ev| &ev.key), Some(&rune::Key::Enter));

        let esc = crate::supervisor::ControlCommand::InjectKey {
            generation: 1, input_generation: 0, vk: 0x1B, scan_code: 1, extended: false, pressed: true, repeat: false,
            shift: false, ctrl: false, alt: false, win: false, text: None, key_base: None,
        };
        let mapped_esc = super::to_injected_key(&esc).expect("escape maps");
        assert_eq!(mapped_esc.physical, rune::PhysicalKeyCode::Escape);
        assert_eq!(mapped_esc.logical.as_ref().map(|ev| &ev.key), Some(&rune::Key::Escape));

        let russian = crate::supervisor::ControlCommand::InjectKey {
            generation: 1, input_generation: 0, vk: 0xDE, scan_code: 40, extended: false, pressed: true, repeat: false,
            shift: false, ctrl: false, alt: false, win: false, text: Some("э".into()), key_base: Some('э'),
        };
        let mapped_ru = super::to_injected_key(&russian).expect("russian text maps");
        assert_eq!(mapped_ru.physical, rune::PhysicalKeyCode::Quote);
        assert_eq!(mapped_ru.key_base, Some('э'));
        assert_eq!(mapped_ru.logical.as_ref().map(|ev| &ev.key), Some(&rune::Key::Text("э".into())));
    }
}
