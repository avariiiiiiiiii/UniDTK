//! `unidtk-shell`: the native desktop host, drawn by Rune (`docs/history/plan-rune-host.md`), as a
//! library: the `unidtk-desktop` binary (`main.rs`) registers the modules' widgets and calls
//! [`main`].
//!
//! G0 starts with the question the whole host depends on: does a transparent Rune window,
//! made a child of the desktop host (WorkerW, or Progman on the newer Windows 11 layout),
//! show what lies under it through its clear pixels? Rune makes its translucent surfaces
//! through DirectComposition, which is proven for top-level windows only.
//!
//! `unidtk-desktop --probe-transparency <report.json>` answers it on this machine: it reads
//! a few pixels of the desktop host as DWM composed it, attaches a full-screen transparent
//! window with one half-transparent card, reads the same pixels again, writes the report
//! and exits. It did: the clear pixels show the desktop (the plan's G0 section).
//!
//! Without arguments the host runs: the same window under the desktop, kept, with its
//! inspector door (`inspector.rs`), which `udtk host ...` talks to.

#![recursion_limit = "256"]

#[cfg(target_os = "android")]
mod app_drawer;
mod arrange;
pub mod card;
mod catalog;
pub mod controls;
pub mod desk;
mod desk_cards;
#[cfg(windows)]
mod desktop_host;
#[cfg(not(windows))]
#[path = "desktop_host_android.rs"]
mod desktop_host;
#[cfg(windows)]
mod host;
#[cfg(not(windows))]
#[path = "host_android.rs"]
mod host;
mod inspector;
mod menu;
mod menu_desk;
mod menu_folders;
mod menu_look;
pub mod motion;
mod protocol;
mod redraw_probe;
pub mod settings;
mod settings_pane;
mod shell;
mod shortcut_glyphs;
mod supervisor;
pub mod surface;
pub mod theme;
mod theme_record;
mod toast;
mod wallpaper;
pub mod widget;
#[cfg(windows)]
mod ws_client;
#[cfg(not(windows))]
#[path = "ws_client_android.rs"]
mod ws_client;
#[cfg(all(test, windows))]
mod tests;

#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::sync::Arc;
#[cfg(windows)]
use std::time::Duration;

#[cfg(windows)]
use rune::el::{el, text};
#[cfg(windows)]
use rune::{App, AppSpec, Color, WindowOptions};

/// The card the probe draws, in Rune's points; the screen has `scale()` pixels per point.
#[cfg(windows)]
const CARD: (i32, i32, i32, i32) = (120, 520, 320, 200);

/// Physical pixels per point: Rune lays out in points, the reads are in pixels (1.5 at
/// 150 %; the first probes sampled unscaled points and missed the card).
#[cfg(windows)]
fn scale() -> f32 {
    unsafe { windows::Win32::UI::HiDpi::GetDpiForSystem() as f32 / 96.0 }
}

#[cfg(windows)]
struct Probe;

#[cfg(windows)]
fn view(_: &Probe, _: &mut rune::runtime::Cx<Probe>) -> rune::el::El {
    let (x, y, w, h) = CARD;
    el().w_full().h_full().child(
        el().absolute(x as f32, y as f32)
            .size(w as f32, h as f32)
            .fill(Color::WHITE.alpha(0.5))
            .radius(24.0)
            .child(text("UniDTK G0")),
    )
}

pub use shell::Host;

#[cfg(not(windows))]
pub use ws_client::{
    install_inprocess_kernel, EventCallbackFn, KernelDispatchFn, KernelSubToggleFn,
    KernelSubscribeFn,
};

#[cfg(not(windows))]
pub fn run_android(table: &str, widgets: &'static [&'static widget::WidgetType]) {
    catalog::install(table);
    if let Err(error) = host::run(widgets) {
        desktop_host::note(&format!("host_android failed: {error}"));
    }
}

/// The binary's entry: `table` is the generated module table (`OUT_DIR/modules.json`),
/// `widgets` the widget types of the modules' native halves.
#[cfg(windows)]
pub fn main(table: &str, widgets: &'static [&'static widget::WidgetType]) {
    catalog::install(table);
    let args: Vec<String> = std::env::args().collect();
    match args.iter().position(|arg| arg == "--probe-transparency") {
        Some(index) => {
            let report = args.get(index + 1).cloned().unwrap_or_else(|| "transparency.json".into());
            probe_transparency(report.into());
        }
        None => if let Err(error) = host::run(widgets) {
            desktop_host::note(&error);
            std::process::exit(1);
        },
    }
}

/// Points outside the card must not change; the point inside must.
#[cfg(windows)]
fn sample_points() -> Vec<(&'static str, i32, i32)> {
    let (x, y, w, h) = CARD;
    let px = |points: i32| (points as f32 * scale()).round() as i32;
    vec![
        ("inside", px(x + w / 2), px(y + h / 2)),
        ("outside-left", px(x - 60), px(y + h / 2)),
        ("outside-above", px(x + w / 2), px(y - 60)),
        ("outside-far", px(1000), px(600)),
    ]
}

#[cfg(windows)]
fn probe_transparency(report: std::path::PathBuf) {
    let points = sample_points();
    let before = desktop_host::read_pixels(&points, "before");
    let target = desktop_host::discover_with_attempt(60);
    let attached = Arc::new(AtomicBool::new(false));
    desktop_host::ensure_dpi_awareness();
    let (width, height) = desktop_host::primary_size();

    rune::ensure_el_hooks();
    let spec = AppSpec::new("UniDTK desktop", (width as f32, height as f32), || Probe, view);
    let mut app = App::new(spec).window_options(
        WindowOptions::default()
            .transparent(true)
            .borderless(true)
            .visible(false)
            .click_through(true)
            .resizable(false)
            .physical_size((width as u32, height as u32))
            .position((0, 0))
            .windows(|w| w.skip_taskbar(true)),
    );
    let handle = app.handle();
    let on_ready_attached = attached.clone();
    // At creation, not `on_ready`: that one waits for a first frame, and the window is
    // attached before it draws so its first present lands where it will stay.
    app = app.on_frame_encoded(|frame| desktop_host::note(&format!("frame {} {:?} encode {:?} ms", frame.seq(), frame.outcome(), frame.encode_ms())));
    app = app.on_window(move |window| {
        let hwnd = window.with_raw_handle(|raw| match raw.as_raw() {
            raw_window_handle::RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
            _ => None,
        });
        let outcome = match hwnd {
            Ok(Some(hwnd)) => target.clone().and_then(|target| desktop_host::attach_to(hwnd, target)),
            Ok(None) => Err("not a Win32 window".into()),
            Err(error) => Err(error),
        };
        if outcome.is_ok() { window.show(); }
        desktop_host::note(&format!("attach: {outcome:?}"));
        on_ready_attached.store(outcome.is_ok(), Ordering::SeqCst);
    });

    std::thread::spawn(move || {
        // Waits for the attach, then lets a few frames land; how long the window took to
        // appear is part of the answer.
        let started = std::time::Instant::now();
        while !attached.load(Ordering::SeqCst) && started.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(100));
        }
        let attach_ms = started.elapsed().as_millis();
        std::thread::sleep(Duration::from_millis(1500));
        let after = desktop_host::read_pixels(&points, "after");
        let rows: Vec<serde_json::Value> = points
            .iter()
            .zip(before.iter().zip(after.iter()))
            .map(|((name, x, y), (b, a))| {
                serde_json::json!({ "point": name, "x": x, "y": y, "before": b, "after": a, "changed": b != a })
            })
            .collect();
        let outside_kept = rows.iter().filter(|row| row["point"] != "inside").all(|row| row["changed"] == false);
        let inside_changed = rows.iter().any(|row| row["point"] == "inside" && row["changed"] == true);
        // Rune's own steps to the first frame, in milliseconds from the first one.
        let marks: std::collections::BTreeMap<String, u64> = {
            let marks = rune::marks::marks();
            let origin = marks.iter().map(|(_, at)| *at).min();
            marks
                .iter()
                .map(|(name, at)| (name.to_string(), origin.map_or(0, |origin| at.duration_since(origin).as_millis() as u64)))
                .collect()
        };
        let summary = serde_json::json!({
            "attached": attached.load(Ordering::SeqCst),
            "window_error": handle.window_error(),
            "attach_ms": attach_ms,
            "marks": marks,
            "notes": rune::marks::notes(),
            "visible": handle.is_visible(),
            "host": desktop_host::host_description(),
            "scale": scale(),
            "transparent": outside_kept && inside_changed,
            "outside_kept": outside_kept,
            "inside_changed": inside_changed,
            "points": rows,
        });
        let _ = std::fs::write(&report, serde_json::to_string_pretty(&summary).unwrap_or_default());
        handle.quit();
        // The probe must end even if the event loop does not take the request.
        std::thread::sleep(Duration::from_secs(2));
        desktop_host::note("quit was not taken; exiting");
        std::process::exit(0);
    });
    app.run();
}
