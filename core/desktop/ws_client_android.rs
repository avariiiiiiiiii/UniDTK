//! In-process link between `unidtk-shell` and the Android in-process kernel (peer of `ws_client.rs`).
//!
//! Preserves the exact `Outbox` / `Inbound` / `LinkConfig` / `WsClientHandle` contract that
//! `shell.rs` and every widget use on Windows, replacing WinSock WebSockets with direct
//! in-process command dispatch and event-broker subscription (zero localhost sockets, zero
//! reconnect overhead, sub-millisecond latency).

#![allow(dead_code)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

pub const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
pub type ReplyHandler = Box<dyn FnOnce(Result<Value, String>) + Send>;

const OUTBOX_CAPACITY: usize = 128;

pub fn timeout_error(cmd: &str, timeout: Duration) -> String {
    format!(
        "timeout: the kernel did not answer '{cmd}' within {} s",
        timeout.as_secs()
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostRegistrationInfo {
    pub pid: u32,
    pub generation: u64,
    pub instance_nonce: String,
    pub inspector_port: u16,
    pub attached: bool,
    pub ready: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Inbound {
    Event {
        event: String,
        seq: u64,
        payload: Value,
        snapshot: bool,
    },
    Gap {
        event: String,
    },
    Reply {
        id: u64,
        ok: bool,
        body: Value,
    },
}

#[allow(dead_code)]
pub fn parse_inbound(text: &str) -> Option<Inbound> {
    let frame: Value = serde_json::from_str(text).ok()?;
    match frame.get("type").and_then(Value::as_str) {
        Some("event") => Some(Inbound::Event {
            event: frame.get("event")?.as_str()?.to_string(),
            seq: frame.get("seq").and_then(Value::as_u64).unwrap_or(0),
            payload: frame.get("payload").cloned().unwrap_or(Value::Null),
            snapshot: frame
                .get("snapshot")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }),
        Some("gap") => Some(Inbound::Gap {
            event: frame.get("event")?.as_str()?.to_string(),
        }),
        _ => {
            let id = frame.get("id")?.as_u64()?;
            let ok = frame.get("ok").and_then(Value::as_bool).unwrap_or(false);
            let body = if ok {
                frame.get("result")
            } else {
                frame.get("error")
            };
            Some(Inbound::Reply {
                id,
                ok,
                body: body.cloned().unwrap_or(Value::Null),
            })
        }
    }
}

/// Hooks installed once by the Android launcher entry point after the in-process kernel boots.
pub type KernelDispatchFn = dyn Fn(&str, Value) -> Result<Value, String> + Send + Sync;
pub type EventCallbackFn = Box<dyn Fn(String, u64, Value, bool) + Send + Sync>;
pub type KernelSubscribeFn = dyn Fn(&[&'static str], EventCallbackFn) + Send + Sync;
pub type KernelSubToggleFn = dyn Fn(&str, bool) + Send + Sync;

struct InProcessKernel {
    dispatch: Arc<KernelDispatchFn>,
    subscribe: Arc<KernelSubscribeFn>,
    set_interest: Arc<KernelSubToggleFn>,
}

static KERNEL: OnceLock<InProcessKernel> = OnceLock::new();
static KERNEL_READY_LOCK: Mutex<bool> = Mutex::new(false);
static KERNEL_READY_CV: Condvar = Condvar::new();

/// Installs the in-process Android kernel transport and wakes any waiting shell link.
pub fn install_inprocess_kernel(
    dispatch: Arc<KernelDispatchFn>,
    subscribe: Arc<KernelSubscribeFn>,
    set_interest: Arc<KernelSubToggleFn>,
) {
    let _ = KERNEL.set(InProcessKernel {
        dispatch,
        subscribe,
        set_interest,
    });
    if let Ok(mut ready) = KERNEL_READY_LOCK.lock() {
        *ready = true;
        KERNEL_READY_CV.notify_all();
    }
}

fn wait_for_kernel(stopping: &AtomicBool) -> Option<&'static InProcessKernel> {
    if let Some(k) = KERNEL.get() {
        return Some(k);
    }
    let mut ready = KERNEL_READY_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while !*ready && !stopping.load(Ordering::Acquire) {
        let (next, _) = KERNEL_READY_CV
            .wait_timeout(ready, Duration::from_millis(50))
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ready = next;
    }
    KERNEL.get()
}

struct Pending {
    deadline: Instant,
    timeout: Duration,
    cmd: String,
    handler: ReplyHandler,
}

struct Queued {
    id: u64,
    key: Option<String>,
    cmd: String,
    args: Value,
}

#[derive(Default)]
struct OutboxState {
    queue: VecDeque<Queued>,
    sticky: Vec<(String, String, Value)>,
    muted_events: HashSet<String>,
    sub_changes: VecDeque<(String, bool)>,
    signaled: bool,
}

pub struct Outbox {
    state: Mutex<OutboxState>,
    wake_cv: Condvar,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, Pending>>,
}

impl Outbox {
    pub fn new() -> Result<Arc<Self>, String> {
        Ok(Arc::new(Self {
            state: Mutex::new(OutboxState::default()),
            wake_cv: Condvar::new(),
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
        }))
    }

    pub fn request_within(
        &self,
        cmd: &str,
        args: Value,
        timeout: Duration,
        handler: ReplyHandler,
    ) -> Result<u64, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                id,
                Pending {
                    deadline: Instant::now() + timeout,
                    timeout,
                    cmd: cmd.to_string(),
                    handler,
                },
            );
        let queued = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.queue.len() >= OUTBOX_CAPACITY {
                false
            } else {
                state.queue.push_back(Queued {
                    id,
                    key: None,
                    cmd: cmd.to_string(),
                    args,
                });
                state.signaled = true;
                true
            }
        };
        if !queued {
            let pending = self.pending.lock().ok().and_then(|mut p| p.remove(&id));
            let error = format!("the kernel link's outbox is full ({OUTBOX_CAPACITY} commands)");
            if let Some(pending) = pending {
                (pending.handler)(Err(error.clone()));
            }
            return Err(error);
        }
        self.wake_cv.notify_all();
        Ok(id)
    }

    fn resolve(&self, id: u64, result: Result<Value, String>) -> bool {
        let pending = self.pending.lock().ok().and_then(|mut p| p.remove(&id));
        match pending {
            Some(pending) => {
                (pending.handler)(result);
                true
            }
            None => false,
        }
    }

    fn expire(&self) -> Option<Duration> {
        let now = Instant::now();
        let expired: Vec<(u64, Pending)> = {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let ids: Vec<u64> = pending
                .iter()
                .filter(|(_, p)| p.deadline <= now)
                .map(|(id, _)| *id)
                .collect();
            ids.into_iter()
                .filter_map(|id| pending.remove(&id).map(|p| (id, p)))
                .collect()
        };
        for (_, pending) in expired {
            (pending.handler)(Err(timeout_error(&pending.cmd, pending.timeout)));
        }
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending
            .values()
            .map(|p| p.deadline.saturating_duration_since(now))
            .min()
    }

    fn lose_all(&self, reason: &str) {
        let lost: Vec<Pending> = {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.drain().map(|(_, p)| p).collect()
        };
        if let Ok(mut state) = self.state.lock() {
            state.queue.clear();
        }
        for pending in lost {
            (pending.handler)(Err(reason.to_string()));
        }
    }

    pub fn set_subscription(&self, event: &str, active: bool) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let was_muted = state.muted_events.contains(event);
        let now_muted = !active;
        if was_muted == now_muted {
            return;
        }
        if now_muted {
            state.muted_events.insert(event.to_string());
        } else {
            state.muted_events.remove(event);
        }
        if let Some(entry) = state.sub_changes.iter_mut().find(|(e, _)| e == event) {
            entry.1 = active;
        } else {
            state.sub_changes.push_back((event.to_string(), active));
        }
        state.signaled = true;
        drop(state);
        self.wake_cv.notify_all();
    }

    fn is_muted(&self, event: &str) -> bool {
        self.state
            .lock()
            .map(|s| s.muted_events.contains(event))
            .unwrap_or(false)
    }

    pub fn send(&self, cmd: &str, args: Value, key: Option<&str>) -> Result<u64, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut state = self.state.lock().map_err(|e| e.to_string())?;
            let queued = Queued {
                id,
                key: key.map(str::to_string),
                cmd: cmd.to_string(),
                args,
            };
            let same_key = key.and_then(|k| {
                state
                    .queue
                    .iter()
                    .position(|q| q.key.as_deref() == Some(k))
            });
            match same_key {
                Some(index) => state.queue[index] = queued,
                None if state.queue.len() >= OUTBOX_CAPACITY => {
                    return Err(format!(
                        "the kernel link's outbox is full ({OUTBOX_CAPACITY} commands)"
                    ));
                }
                None => state.queue.push_back(queued),
            }
            state.signaled = true;
        }
        self.wake_cv.notify_all();
        Ok(id)
    }

    pub fn send_sticky(&self, key: &str, cmd: &str, args: Value) -> Result<u64, String> {
        {
            let mut state = self.state.lock().map_err(|e| e.to_string())?;
            match state.sticky.iter_mut().find(|(k, ..)| k == key) {
                Some(entry) => *entry = (key.to_string(), cmd.to_string(), args.clone()),
                None => state
                    .sticky
                    .push((key.to_string(), cmd.to_string(), args.clone())),
            }
        }
        self.send(cmd, args, Some(key))
    }

    fn wake(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.signaled = true;
        }
        self.wake_cv.notify_all();
    }
}

pub struct LinkConfig {
    pub subscriptions: Vec<&'static str>,
    pub on_connected: Box<dyn Fn() + Send + Sync>,
    pub on_inbound: Box<dyn Fn(Inbound) + Send + Sync>,
}

pub struct WsClientHandle {
    stopping: Arc<AtomicBool>,
    outbox: Arc<Outbox>,
    registration: Mutex<Option<HostRegistrationInfo>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl WsClientHandle {
    pub fn set_registration(&self, info: HostRegistrationInfo) {
        self.send_registration(&info);
        if let Ok(mut slot) = self.registration.lock() {
            *slot = Some(info);
        }
    }

    pub fn update_registration(&self, inspector_port: u16, attached: bool, ready: bool) {
        let Ok(mut slot) = self.registration.lock() else {
            return;
        };
        let Some(info) = slot.as_mut() else { return };
        if info.inspector_port == inspector_port
            && info.attached == attached
            && info.ready == ready
        {
            return;
        }
        info.inspector_port = inspector_port;
        info.attached = attached;
        info.ready = ready;
        let info = info.clone();
        drop(slot);
        self.send_registration(&info);
    }

    fn send_registration(&self, info: &HostRegistrationInfo) {
        let _ = self.outbox.send_sticky(
            "host_register",
            "host_register",
            json!({
                "pid": info.pid,
                "generation": info.generation,
                "instanceNonce": info.instance_nonce,
                "inspectorPort": info.inspector_port,
                "attached": info.attached,
                "ready": info.ready,
            }),
        );
    }

    pub fn report_input_focus(&self, focused: bool) {
        let _ = self.outbox.send_sticky(
            "set_desktop_input_focus",
            "set_desktop_input_focus",
            json!({ "focused": focused }),
        );
    }

    #[allow(dead_code)]
    pub fn outbox(&self) -> &Arc<Outbox> {
        &self.outbox
    }

    pub fn stop(mut self) {
        self.stopping.store(true, Ordering::Release);
        self.outbox.wake();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WsClientHandle {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        self.outbox.wake();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Starts the in-process link thread between the Rune desk and the Android kernel.
pub fn connect_link(
    _port: u16,
    _token: String,
    outbox: Arc<Outbox>,
    config: LinkConfig,
) -> Result<WsClientHandle, String> {
    let stopping = Arc::new(AtomicBool::new(false));
    let stop_flag = stopping.clone();
    let link_outbox = outbox.clone();

    let handle = std::thread::Builder::new()
        .name("unidtk-inproc-link".into())
        .spawn(move || {
            let Some(kernel) = wait_for_kernel(&stop_flag) else {
                link_outbox.lose_all("kernel stopped before ready");
                return;
            };

            let on_inbound: Arc<dyn Fn(Inbound) + Send + Sync> = Arc::from(config.on_inbound);

            // Subscribe directly to kernel events.
            let ev_inbound = on_inbound.clone();
            let ev_outbox = link_outbox.clone();
            let ev_stop = stop_flag.clone();
            (kernel.subscribe)(
                &config.subscriptions,
                Box::new(move |event, seq, payload, snapshot| {
                    if ev_stop.load(Ordering::Acquire) || ev_outbox.is_muted(&event) {
                        return;
                    }
                    ev_inbound(Inbound::Event {
                        event,
                        seq,
                        payload,
                        snapshot,
                    });
                }),
            );

            // Notify shell that the kernel link is live.
            (config.on_connected)();

            while !stop_flag.load(Ordering::Acquire) {
                let (cmd_item, sub_item) = {
                    let mut state = link_outbox
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let sub = state.sub_changes.pop_front();
                    let cmd = state.queue.pop_front();
                    if sub.is_none() && cmd.is_none() {
                        state.signaled = false;
                        drop(state);
                        let next_due = link_outbox.expire();
                        let wait = next_due
                            .unwrap_or(Duration::from_millis(500))
                            .min(Duration::from_millis(500));
                        let state = link_outbox
                            .state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if !state.signaled && !stop_flag.load(Ordering::Acquire) {
                            let _ = link_outbox.wake_cv.wait_timeout(state, wait);
                        }
                        continue;
                    }
                    (cmd, sub)
                };

                if let Some((ev, active)) = sub_item {
                    (kernel.set_interest)(&ev, active);
                }

                if let Some(item) = cmd_item {
                    let dispatch = kernel.dispatch.clone();
                    let out = link_outbox.clone();
                    let inbound = on_inbound.clone();
                    // Execute each command off the link thread so long commands (VPN, IO, HTTP)
                    // never block fast UI reads (`r[kernel.no-blocking-main-thread]`).
                    unidtk_api::async_runtime::spawn_blocking(move || {
                        let res = dispatch(&item.cmd, item.args);
                        match res {
                            Ok(val) => {
                                if !out.resolve(item.id, Ok(val.clone())) {
                                    inbound(Inbound::Reply {
                                        id: item.id,
                                        ok: true,
                                        body: val,
                                    });
                                }
                            }
                            Err(err) => {
                                if !out.resolve(item.id, Err(err.clone())) {
                                    inbound(Inbound::Reply {
                                        id: item.id,
                                        ok: false,
                                        body: Value::String(err),
                                    });
                                }
                            }
                        }
                    });
                }
            }

            link_outbox.lose_all("in-process kernel link stopped");
        })
        .map_err(|e| format!("spawn inproc link: {e}"))?;

    Ok(WsClientHandle {
        stopping,
        outbox,
        registration: Mutex::new(None),
        thread: Some(handle),
    })
}
