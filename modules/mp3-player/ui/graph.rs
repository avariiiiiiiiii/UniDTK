//! AI DJ similarity graph: off-UI-thread Fruchterman-Reingold force layout, auto-fit,
//! drag pan, cursor-anchored wheel zoom, hover highlight + tooltip, and graph-walk queue
//! construction (`modules/mp3-player/ui/widget.js`).

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use rune::el::{col, el, text, Drag, El, Phase, PointerEvent};
use rune::{Color, LineCap, Shape, TextStyle};
use serde_json::{json, Value};
use unidtk_ui::widget::{Act, Theme, View};

use crate::Player;

pub const GRAPH_CANVAS_H: f32 = 350.0;
pub const GRAPH_POPUP_SIZE: (f32, f32) = (380.0, 536.0);
pub const GRAPH_WAIT: Duration = Duration::from_secs(30);

/// Default canvas width inside the 380 px graph popup (`380 - 24 body pad - 20 panel pad - 12 margin`).
const DEFAULT_CANVAS_W: f32 = 324.0;

#[derive(Clone, Debug, PartialEq)]
pub struct GraphNode {
    pub id: String,
    pub title: String,
    pub artist: Option<String>,
    pub bpm: Option<f32>,
    pub key: Option<String>,
    pub x: f32,
    pub y: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GraphEdge {
    pub u: usize,
    pub v: usize,
    pub score: f32,
}

pub struct LayoutOutcome {
    pub generation: u64,
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
}

#[derive(Default)]
pub struct GraphState {
    pub open: bool,
    pub loading: bool,
    pub empty: bool,
    pub error: Option<String>,
    pub generation: u64,
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    pub pan_x: f32,
    pub pan_y: f32,
    pub zoom: f32,
    pub hovered: Option<usize>,
    pub pointer_local: Option<[f32; 2]>,
    pub canvas_size: (f32, f32),
    dragging: bool,
    drag_start_pan: (f32, f32),
    has_dragged: bool,
    worker_rx: Option<Receiver<LayoutOutcome>>,
}

impl GraphState {
    pub fn new() -> Self {
        Self { zoom: 1.0, canvas_size: (DEFAULT_CANVAS_W, GRAPH_CANVAS_H), ..Self::default() }
    }

    pub fn is_computing(&self) -> bool {
        self.worker_rx.is_some()
    }

    /// Aborts any pending layout and hides the graph view (preserving cached nodes/edges if ready).
    pub fn close_view(&mut self) {
        self.open = false;
        self.dragging = false;
        self.has_dragged = false;
        self.hovered = None;
        self.pointer_local = None;
        if self.worker_rx.is_some() || self.loading {
            self.generation = self.generation.wrapping_add(1);
            self.worker_rx = None;
            self.loading = false;
        }
    }

    /// Resets transient view/error state when the Settings overlay finishes closing.
    pub fn reset_on_overlay_closed(&mut self) {
        self.close_view();
        self.nodes.clear();
        self.edges.clear();
        self.empty = false;
        self.error = None;
    }

    /// Starts fetching the similarity graph from the backend when opened without cached data.
    pub fn request_load(&mut self, act: &mut Act<'_>) {
        self.open = true;
        self.hovered = None;
        self.pointer_local = None;
        if !self.nodes.is_empty() {
            self.loading = false;
            self.empty = false;
            self.error = None;
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.loading = true;
        self.empty = false;
        self.error = None;
        self.worker_rx = None;
        act.call_within("ai_dj_graph", json!({}), GRAPH_WAIT, move |player: &mut Player, result, act| {
            player.graph.receive_graph(generation, result);
            act.redraw();
        });
    }

    fn receive_graph(&mut self, generation: u64, result: Result<Value, String>) {
        if self.generation != generation || !self.open {
            return;
        }
        match result {
            Ok(data) => {
                let (nodes, edges) = parse_graph_data(&data);
                if nodes.is_empty() {
                    self.loading = false;
                    self.empty = true;
                    self.nodes.clear();
                    self.edges.clear();
                    return;
                }
                let (tx, rx) = mpsc::channel();
                self.worker_rx = Some(rx);
                if std::thread::Builder::new()
                    .name("ai-dj-graph-layout".into())
                    .spawn(move || {
                        let laid_out = compute_layout(nodes, &edges);
                        let _ = tx.send(LayoutOutcome { generation, nodes: laid_out, edges });
                    })
                    .is_err()
                {
                    // Fallback if OS refused spawning a worker thread.
                    self.worker_rx = None;
                    self.nodes = Vec::new();
                    self.loading = false;
                    self.error = Some("Не удалось построить граф".into());
                }
            }
            Err(_) => {
                self.loading = false;
                self.error = Some("Не удалось загрузить граф".into());
            }
        }
    }

    /// Polls the off-thread force layout worker. Returns `true` when settled results arrived.
    pub fn poll_worker(&mut self) -> bool {
        let Some(rx) = self.worker_rx.as_ref() else {
            return false;
        };
        match rx.try_recv() {
            Ok(outcome) => {
                self.worker_rx = None;
                if outcome.generation != self.generation || !self.open {
                    return false;
                }
                self.nodes = outcome.nodes;
                self.edges = outcome.edges;
                self.loading = false;
                self.empty = self.nodes.is_empty();
                self.error = None;
                let (w, h) = self.canvas_size;
                self.fit_view(w, h);
                true
            }
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => {
                self.worker_rx = None;
                self.loading = false;
                self.error = Some("Не удалось построить граф".into());
                true
            }
        }
    }

    pub fn fit_view(&mut self, w: f32, h: f32) {
        if self.nodes.is_empty() {
            return;
        }
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for n in &self.nodes {
            min_x = min_x.min(n.x);
            max_x = max_x.max(n.x);
            min_y = min_y.min(n.y);
            max_y = max_y.max(n.y);
        }
        let gw = if w > 1.0 { w } else { DEFAULT_CANVAS_W };
        let gh = if h > 1.0 { h } else { GRAPH_CANVAS_H };
        let bbox_w = (max_x - min_x).max(1.0);
        let bbox_h = (max_y - min_y).max(1.0);
        let bbox_w = if max_x - min_x == 0.0 { 200.0 } else { bbox_w };
        let bbox_h = if max_y - min_y == 0.0 { 200.0 } else { bbox_h };
        self.zoom = (((gw - 36.0) / bbox_w).min((gh - 36.0) / bbox_h)).clamp(0.10, 2.0);
        self.pan_x = -((min_x + max_x) / 2.0) * self.zoom;
        self.pan_y = -((min_y + max_y) / 2.0) * self.zoom;
    }

    pub fn screen_to_world(&self, local_x: f32, local_y: f32, w: f32, h: f32) -> (f32, f32) {
        let wx = (local_x - (w / 2.0 + self.pan_x)) / self.zoom;
        let wy = (local_y - (h / 2.0 + self.pan_y)) / self.zoom;
        (wx, wy)
    }

    pub fn world_to_screen(&self, wx: f32, wy: f32, w: f32, h: f32) -> [f32; 2] {
        [w / 2.0 + self.pan_x + wx * self.zoom, h / 2.0 + self.pan_y + wy * self.zoom]
    }

    pub fn find_node_at(&self, local_x: f32, local_y: f32, w: f32, h: f32) -> Option<usize> {
        if self.nodes.is_empty() || self.zoom <= 0.0 {
            return None;
        }
        let (wx, wy) = self.screen_to_world(local_x, local_y, w, h);
        let threshold = 12.0 / self.zoom;
        let mut best = None;
        let mut min_d = threshold * threshold;
        for (i, n) in self.nodes.iter().enumerate() {
            let dx = n.x - wx;
            let dy = n.y - wy;
            let d = dx * dx + dy * dy;
            if d < min_d {
                min_d = d;
                best = Some(i);
            }
        }
        best
    }

    /// Cursor-anchored wheel zoom inside the graph canvas (`local_x`, `local_y` relative to canvas).
    pub fn zoom_at(&mut self, local_x: f32, local_y: f32, delta: f32) -> bool {
        if delta == 0.0 || self.nodes.is_empty() {
            return false;
        }
        let (w, h) = self.canvas_size;
        if w <= 1.0 || h <= 1.0 {
            return false;
        }
        let factor = if delta > 0.0 { 1.15 } else { 0.87 };
        let next_zoom = (self.zoom * factor).clamp(0.10, 5.0);
        if (next_zoom - self.zoom).abs() < 1e-6 {
            return false;
        }
        let mx = local_x - w / 2.0;
        let my = local_y - h / 2.0;
        let ratio = next_zoom / self.zoom;
        self.pan_x = mx - (mx - self.pan_x) * ratio;
        self.pan_y = my - (my - self.pan_y) * ratio;
        self.zoom = next_zoom;
        self.hovered = None;
        true
    }

    pub fn on_pointer_move(&mut self, point: PointerEvent) -> bool {
        if self.dragging || self.nodes.is_empty() {
            return false;
        }
        let (w, h) = self.canvas_size;
        let next = self.find_node_at(point.x, point.y, w, h);
        let changed = next != self.hovered || (next.is_some() && self.pointer_local != Some([point.x, point.y]));
        self.hovered = next;
        self.pointer_local = next.map(|_| [point.x, point.y]);
        changed
    }

    pub fn on_hover_change(&mut self, inside: bool) -> bool {
        if !inside && (self.hovered.is_some() || self.pointer_local.is_some()) {
            self.hovered = None;
            self.pointer_local = None;
            return true;
        }
        false
    }

    /// Handles drag pan and click-to-play. Returns `Some((track_id, title, queue))` on node click.
    pub fn on_drag(&mut self, drag: &Drag) -> (bool, Option<(String, String, Vec<String>)>) {
        if drag.w > 1.0 && drag.h > 1.0 {
            self.canvas_size = (drag.w, drag.h);
        }
        match drag.phase {
            Phase::Down => {
                self.dragging = true;
                self.has_dragged = false;
                self.drag_start_pan = (self.pan_x, self.pan_y);
                (false, None)
            }
            Phase::Move => {
                if !self.dragging {
                    return (false, None);
                }
                if drag.dx.abs() > 3.0 || drag.dy.abs() > 3.0 {
                    self.has_dragged = true;
                }
                self.pan_x = self.drag_start_pan.0 + drag.dx;
                self.pan_y = self.drag_start_pan.1 + drag.dy;
                self.hovered = None;
                self.pointer_local = None;
                (true, None)
            }
            Phase::Up => {
                let was_dragging = self.dragging;
                let dragged = self.has_dragged;
                self.dragging = false;
                self.has_dragged = false;
                if !was_dragging || dragged || drag.cancelled() {
                    return (false, None);
                }
                let (w, h) = self.canvas_size;
                let clicked = self.find_node_at(drag.x, drag.y, w, h);
                let Some(idx) = clicked else {
                    return (false, None);
                };
                let node = &self.nodes[idx];
                let queue = build_graph_playback_queue(&self.nodes, &self.edges, &node.id);
                let title = if node.title.is_empty() { node.id.clone() } else { node.title.clone() };
                (true, Some((node.id.clone(), title, queue)))
            }
        }
    }
}

pub fn parse_graph_data(data: &Value) -> (Vec<GraphNode>, Vec<GraphEdge>) {
    let nodes: Vec<GraphNode> = data["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| {
            let id = n["id"].as_str()?.to_string();
            let title = n["title"].as_str().unwrap_or(&id).to_string();
            let artist = n["artist"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
            let bpm = n["bpm"].as_f64().filter(|v| v.is_finite() && *v > 0.0).map(|v| v as f32);
            let key = n["key"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
            Some(GraphNode { id, title, artist, bpm, key, x: 0.0, y: 0.0 })
        })
        .collect();
    let count = nodes.len();
    let edges: Vec<GraphEdge> = data["edges"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let arr = e.as_array()?;
            let u = arr.first()?.as_u64()? as usize;
            let v = arr.get(1)?.as_u64()? as usize;
            let score = arr.get(2)?.as_f64().filter(|s| s.is_finite())? as f32;
            (u < count && v < count).then_some(GraphEdge { u, v, score })
        })
        .collect();
    (nodes, edges)
}

/// Deterministic Fruchterman-Reingold force-directed layout matching `modules/mp3-player/ui/widget.js`.
pub fn compute_layout(mut nodes: Vec<GraphNode>, edges: &[GraphEdge]) -> Vec<GraphNode> {
    let n = nodes.len();
    if n == 0 {
        return nodes;
    }
    let mut seed: u32 = 0x9e37_79b9 ^ (n as u32);
    let mut rand = || -> f32 {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed as f64 / 4_294_967_296.0) as f32
    };
    let radius_max = ((n as f32).sqrt() * 34.0).clamp(320.0, 900.0);
    for node in &mut nodes {
        let angle = rand() * std::f32::consts::TAU;
        let r = rand().sqrt() * radius_max;
        node.x = angle.cos() * r;
        node.y = angle.sin() * r;
    }

    let mut vx = vec![0.0f32; n];
    let mut vy = vec![0.0f32; n];
    const K: f32 = 62.0;
    const REPULSION_CUTOFF: f32 = K * 3.0;
    const CUTOFF_SQ: f32 = REPULSION_CUTOFF * REPULSION_CUTOFF;
    const FORCE_SCALE: f32 = 0.012;
    const K_CENTER: f32 = 0.00025;
    const DAMPING: f32 = 0.85;
    const MAX_SPEED: f32 = 9.0;
    const MAX_TICKS: usize = 320;

    let mut grid: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
    for tick in 0..MAX_TICKS {
        // 1. Weak gravity toward the origin so isolated clusters stay in view.
        for i in 0..n {
            vx[i] -= nodes[i].x * K_CENTER;
            vy[i] -= nodes[i].y * K_CENTER;
        }

        // 2. Edge attraction (d^2 / k).
        for edge in edges {
            let (u, v) = (edge.u, edge.v);
            if u >= n || v >= n {
                continue;
            }
            let dx = nodes[v].x - nodes[u].x;
            let dy = nodes[v].y - nodes[u].y;
            let dist = (dx * dx + dy * dy).sqrt().max(1.0);
            let force = (((dist * dist) / K) * (edge.score + 0.15) * FORCE_SCALE).min(9.0);
            let fx = (dx / dist) * force;
            let fy = (dy / dist) * force;
            vx[u] += fx;
            vy[u] += fy;
            vx[v] -= fx;
            vy[v] -= fy;
        }

        // 3. Spatial hash grid for bounded-radius repulsion.
        grid.clear();
        for (i, node) in nodes.iter().enumerate() {
            let cx = (node.x / REPULSION_CUTOFF).floor() as i32;
            let cy = (node.y / REPULSION_CUTOFF).floor() as i32;
            grid.entry((cx, cy)).or_default().push(i);
        }

        // 4. Close-range repulsion (k^2 / (d + 4)).
        for i in 0..n {
            let cx = (nodes[i].x / REPULSION_CUTOFF).floor() as i32;
            let cy = (nodes[i].y / REPULSION_CUTOFF).floor() as i32;
            for ox in -1..=1 {
                for oy in -1..=1 {
                    let Some(cell) = grid.get(&(cx + ox, cy + oy)) else { continue };
                    for &j in cell {
                        if j <= i {
                            continue;
                        }
                        let dx = nodes[i].x - nodes[j].x;
                        let dy = nodes[i].y - nodes[j].y;
                        let dist_sq = (dx * dx + dy * dy).max(1.0);
                        if dist_sq < CUTOFF_SQ {
                            let dist = dist_sq.sqrt();
                            let f = (((K * K) / (dist + 4.0)) * FORCE_SCALE).min(9.0);
                            let fx = (dx / dist) * f;
                            let fy = (dy / dist) * f;
                            vx[i] += fx;
                            vy[i] += fy;
                            vx[j] -= fx;
                            vy[j] -= fy;
                        }
                    }
                }
            }
        }

        // 5. Integrate with damping and speed cap.
        let mut total_speed = 0.0f32;
        for i in 0..n {
            vx[i] *= DAMPING;
            vy[i] *= DAMPING;
            let spd = (vx[i] * vx[i] + vy[i] * vy[i]).sqrt();
            if spd > MAX_SPEED {
                vx[i] = (vx[i] / spd) * MAX_SPEED;
                vy[i] = (vy[i] / spd) * MAX_SPEED;
            }
            nodes[i].x += vx[i];
            nodes[i].y += vy[i];
            total_speed += spd;
        }
        let avg_speed = total_speed / n as f32;
        if tick + 1 > 80 && avg_speed < 0.12 {
            break;
        }
    }
    nodes
}

/// Greedy max-similarity frontier walk along graph edges up to 60 nodes, followed by remaining
/// tracks in graph order (`buildGraphPlaybackQueue` in `widget.js`).
pub fn build_graph_playback_queue<'a>(
    nodes: &'a [GraphNode],
    edges: &[GraphEdge],
    start_id: &'a str,
) -> Vec<String> {
    if !nodes.iter().any(|n| n.id == start_id) {
        return vec![start_id.to_string()];
    }
    let mut adj: HashMap<&'a str, Vec<(&'a str, f32)>> = HashMap::new();
    for edge in edges {
        let (Some(a), Some(b)) = (nodes.get(edge.u), nodes.get(edge.v)) else { continue };
        adj.entry(a.id.as_str()).or_default().push((b.id.as_str(), edge.score));
        adj.entry(b.id.as_str()).or_default().push((a.id.as_str(), edge.score));
    }
    let mut visited: HashSet<&'a str> = HashSet::new();
    visited.insert(start_id);
    let mut queue: Vec<String> = vec![start_id.to_string()];
    let mut frontier: HashMap<&'a str, f32> = HashMap::new();

    fn consider<'a>(
        adj: &HashMap<&'a str, Vec<(&'a str, f32)>>,
        from: &str,
        visited: &HashSet<&'a str>,
        frontier: &mut HashMap<&'a str, f32>,
    ) {
        if let Some(neighbors) = adj.get(from) {
            for &(nid, score) in neighbors {
                if visited.contains(nid) {
                    continue;
                }
                frontier
                    .entry(nid)
                    .and_modify(|best| {
                        if score > *best {
                            *best = score;
                        }
                    })
                    .or_insert(score);
            }
        }
    }
    consider(&adj, start_id, &visited, &mut frontier);

    const MAX_WALK: usize = 60;
    while queue.len() < MAX_WALK && !frontier.is_empty() {
        let mut best_id: Option<&'a str> = None;
        let mut best_score = f32::NEG_INFINITY;
        for (&nid, &score) in &frontier {
            if score > best_score || (score == best_score && best_id.is_some_and(|b| nid < b)) {
                best_score = score;
                best_id = Some(nid);
            }
        }
        let Some(next) = best_id else { break };
        visited.insert(next);
        frontier.remove(next);
        queue.push(next.to_string());
        consider(&adj, next, &visited, &mut frontier);
    }
    for node in nodes {
        if !visited.contains(node.id.as_str()) {
            queue.push(node.id.clone());
        }
    }
    queue
}

/// Builds a 12-gon disk polygon for a graph node.
fn disk_poly(cx: f32, cy: f32, r: f32) -> Vec<[f32; 2]> {
    const SIDES: usize = 12;
    (0..SIDES)
        .map(|i| {
            let a = (i as f32 / SIDES as f32) * std::f32::consts::TAU;
            [cx + r * a.cos(), cy + r * a.sin()]
        })
        .collect()
}

/// Builds a 20-segment closed ring polyline for the playing node's accent halo.
fn ring_poly(cx: f32, cy: f32, r: f32) -> Vec<[f32; 2]> {
    const SIDES: usize = 20;
    (0..SIDES)
        .map(|i| {
            let a = (i as f32 / SIDES as f32) * std::f32::consts::TAU;
            [cx + r * a.cos(), cy + r * a.sin()]
        })
        .collect()
}

/// Draws the 350 px graph canvas, hint line, tooltip, and loading/empty overlay.
pub fn view(
    graph: &GraphState,
    active_track_id: Option<&str>,
    v: &View<'_>,
) -> El {
    let theme = v.theme;
    let avail_w = (v.frame.w - 56.0).max(160.0);
    let avail_h = (v.frame.h - 186.0).clamp(160.0, GRAPH_CANVAS_H);
    let (w, h) = (
        if graph.canvas_size.0 > 1.0 { graph.canvas_size.0.min(avail_w) } else { avail_w.min(DEFAULT_CANVAS_W) },
        avail_h,
    );

    // Paint edges and nodes into a single Shape in canvas-local screen points.
    let mut shape = Shape::new();
    let hovered_idx = graph.hovered;

    // 1. Base edges (not attached to hovered node).
    for edge in &graph.edges {
        if hovered_idx.is_some_and(|h| h == edge.u || h == edge.v) {
            continue;
        }
        let (Some(n1), Some(n2)) = (graph.nodes.get(edge.u), graph.nodes.get(edge.v)) else { continue };
        let p1 = graph.world_to_screen(n1.x, n1.y, w, h);
        let p2 = graph.world_to_screen(n2.x, n2.y, w, h);
        if (p1[0] < -16.0 && p2[0] < -16.0)
            || (p1[0] > w + 16.0 && p2[0] > w + 16.0)
            || (p1[1] < -16.0 && p2[1] < -16.0)
            || (p1[1] > h + 16.0 && p2[1] > h + 16.0)
        {
            continue;
        }
        let alpha = (edge.score * 0.18).clamp(0.04, 0.22);
        shape = shape.line(p1, p2, 0.7, LineCap::Butt, theme.fg.alpha(alpha));
    }

    // 2. Highlighted edges connected to hovered node.
    if let Some(hidx) = hovered_idx {
        for edge in &graph.edges {
            if edge.u != hidx && edge.v != hidx {
                continue;
            }
            let (Some(n1), Some(n2)) = (graph.nodes.get(edge.u), graph.nodes.get(edge.v)) else { continue };
            let p1 = graph.world_to_screen(n1.x, n1.y, w, h);
            let p2 = graph.world_to_screen(n2.x, n2.y, w, h);
            shape = shape.line(p1, p2, 1.4, LineCap::Round, theme.fg.alpha(0.55));
        }
    }

    // 3. Nodes: normal first, hovered & playing on top.
    let mut playing_idx: Option<usize> = None;
    for (i, node) in graph.nodes.iter().enumerate() {
        if active_track_id == Some(node.id.as_str()) {
            playing_idx = Some(i);
            continue;
        }
        if hovered_idx == Some(i) {
            continue;
        }
        let p = graph.world_to_screen(node.x, node.y, w, h);
        if p[0] < -12.0 || p[0] > w + 12.0 || p[1] < -12.0 || p[1] > h + 12.0 {
            continue;
        }
        shape = shape.fill(disk_poly(p[0], p[1], 2.5), theme.fg.alpha(0.4));
    }
    if let Some(i) = hovered_idx.filter(|&i| playing_idx != Some(i)) {
        if let Some(node) = graph.nodes.get(i) {
            let p = graph.world_to_screen(node.x, node.y, w, h);
            shape = shape.fill(disk_poly(p[0], p[1], 5.0), theme.fg);
        }
    }
    if let Some(i) = playing_idx {
        if let Some(node) = graph.nodes.get(i) {
            let p = graph.world_to_screen(node.x, node.y, w, h);
            shape = shape.fill(disk_poly(p[0], p[1], 6.0), theme.accent);
            shape = shape.stroke_with(ring_poly(p[0], p[1], 10.0), true, 1.5, LineCap::Round, theme.accent.alpha(0.45));
        }
    }

    let mono_style = TextStyle::new(11.0, 400.0).family(Theme::family(theme.font_mono)).lh_normal();
    let body_bold = TextStyle::new(11.5, 600.0).family(Theme::family(theme.font_body)).lh_normal();
    let body_meta = TextStyle::new(11.0, 400.0).family(Theme::family(theme.font_body)).lh_normal();

    let mut container = el()
        .key(format!("hit:mp3-graph:{}", v.id))
        .w_full()
        .h(h)
        .mt(6.0)
        .radius(12.0)
        .clip_rounded(12.0)
        .fill(theme.surface_deep)
        .border(1.0, theme.bg_elevated.alpha(0.08))
        .shape(shape)
        .on_drag(v.on_drag::<Player>(|player, drag, act| {
            let (changed, clicked) = player.graph.on_drag(drag);
            if let Some((_, title, track_ids)) = clicked {
                act.toast(format!("AI DJ: {title} ({} в очереди по графу)", track_ids.len()));
                player.load_queue(track_ids, 0, false, act);
            }
            if changed {
                act.redraw();
            }
        }))
        .on_pointer_move_local(v.on_pointer_move::<Player>(|player, pt, act| {
            if player.graph.on_pointer_move(pt) {
                act.redraw();
            }
        }))
        .on_hover_change(v.on_hover_change::<Player>(|player, inside, act| {
            if player.graph.on_hover_change(inside) {
                act.redraw();
            }
        }));

    // Hint text at bottom-left.
    container = container.child(
        el().absolute(8.0, h - 20.0).max_w(w - 16.0).child(
            text("Тянуть — сдвиг • колесо — зум • клик — трек")
                .font(mono_style)
                .color(theme.fg.alpha(0.58))
                .single_line()
                .truncate(),
        ),
    );

    // Clamped hover tooltip (no backdrop_blur — MAX_BACKDROP_BLURS = 4 window-wide). The fill
    // follows the theme tokens (`r[theme.tokens-only]`): a single hover tooltip nested inside
    // the glass overlay allocates no backdrop pass of its own.
    if let (Some(idx), Some([px, py])) = (graph.hovered, graph.pointer_local) {
        if let Some(node) = graph.nodes.get(idx) {
            let title = if node.title.is_empty() { node.id.as_str() } else { node.title.as_str() };
            let artist = node.artist.as_deref().unwrap_or("Неизвестный исполнитель");
            let mut meta = artist.to_string();
            if let Some(bpm) = node.bpm {
                meta.push_str(&format!(" · {} BPM", bpm.round() as i32));
            }
            if let Some(ref key) = node.key {
                meta.push_str(&format!(" · {key}"));
            }
            let tip_w = 210.0_f32;
            let tx = (px + 12.0).min((w - tip_w - 5.0).max(4.0)).max(4.0);
            let ty = (py - 12.0).clamp(8.0, (h - 52.0).max(8.0));
            container = container.child(
                col()
                    .absolute(tx, ty)
                    .max_w(tip_w)
                    .px(10.0)
                    .py(6.0)
                    .radius(8.0)
                    .fill(theme.surface_wash(v.tint).alpha(if theme.uses_glass_shader() {
                        (theme.surface_opacity + 0.16).clamp(0.65, 0.92)
                    } else {
                        theme.surface_opacity
                    }))
                    .border(1.0, theme.bg_elevated.alpha(0.18))
                    .shadow(4.0, 16.0, Color::BLACK.alpha(0.6))
                    .child(text(title.to_string()).font(body_bold).color(theme.fg).single_line().truncate())
                    .child(text(meta).font(body_meta).color(theme.fg.alpha(0.68)).single_line().truncate().mt(2.0)),
            );
        }
    }

    // Loading / empty / error overlay.
    let overlay_msg: Option<&str> = if graph.loading || graph.is_computing() {
        Some("Построение графа…")
    } else if let Some(ref err) = graph.error {
        Some(err.as_str())
    } else if graph.empty {
        Some("Проанализированных треков пока нет")
    } else {
        None
    };
    if let Some(message) = overlay_msg {
        let style = TextStyle::new(11.0, 400.0).family(Theme::family(theme.font_mono)).lh_normal();
        container = container.child(
            col()
                .absolute(0.0, 0.0)
                .w_full()
                .h(h)
                .items_center()
                .justify_center()
                .fill(theme.scrim.alpha(0.85))
                .child(text(message.to_string()).font(style).color(Color::WHITE.alpha(0.88))),
        );
    }

    container
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_graph() -> (Vec<GraphNode>, Vec<GraphEdge>) {
        let nodes = (0..5)
            .map(|i| GraphNode {
                id: format!("t{i}"),
                title: format!("Track {i}"),
                artist: Some("Artist".into()),
                bpm: Some(120.0 + i as f32),
                key: Some("Am".into()),
                x: 0.0,
                y: 0.0,
            })
            .collect();
        let edges = vec![
            GraphEdge { u: 0, v: 1, score: 0.9 },
            GraphEdge { u: 1, v: 2, score: 0.8 },
            GraphEdge { u: 0, v: 3, score: 0.4 },
        ];
        (nodes, edges)
    }

    #[test]
    fn layout_is_deterministic_finite_and_fits_viewport() {
        let (nodes, edges) = sample_graph();
        let a = compute_layout(nodes.clone(), &edges);
        let b = compute_layout(nodes, &edges);
        assert_eq!(a, b);
        assert!(a.iter().all(|n| n.x.is_finite() && n.y.is_finite()));

        let mut g = GraphState::new();
        g.nodes = a;
        g.edges = edges;
        g.fit_view(324.0, 350.0);
        assert!((0.10..=2.0).contains(&g.zoom));
        for n in &g.nodes {
            let p = g.world_to_screen(n.x, n.y, 324.0, 350.0);
            assert!(p[0] >= 10.0 && p[0] <= 314.0, "x out of bounds: {}", p[0]);
            assert!(p[1] >= 10.0 && p[1] <= 340.0, "y out of bounds: {}", p[1]);
        }
    }

    #[test]
    fn zoom_at_keeps_world_point_under_cursor_fixed() {
        let mut g = GraphState::new();
        g.nodes = vec![GraphNode { id: "a".into(), title: "A".into(), artist: None, bpm: None, key: None, x: 40.0, y: -25.0 }];
        g.canvas_size = (320.0, 350.0);
        g.zoom = 1.0;
        g.pan_x = 12.0;
        g.pan_y = -8.0;

        let cursor = (210.0, 140.0);
        let before = g.screen_to_world(cursor.0, cursor.1, 320.0, 350.0);
        assert!(g.zoom_at(cursor.0, cursor.1, 120.0));
        let after = g.screen_to_world(cursor.0, cursor.1, 320.0, 350.0);
        assert!((before.0 - after.0).abs() < 1e-3 && (before.1 - after.1).abs() < 1e-3);
        assert_eq!(g.find_node_at(g.world_to_screen(40.0, -25.0, 320.0, 350.0)[0], g.world_to_screen(40.0, -25.0, 320.0, 350.0)[1], 320.0, 350.0), Some(0));
    }

    #[test]
    fn graph_playback_queue_walks_strongest_similarity_edges_then_remainder() {
        let (nodes, edges) = sample_graph();
        let queue = build_graph_playback_queue(&nodes, &edges, "t0");
        // t0 -> t1 (0.9) -> t2 (0.8) -> t3 (0.4), then unattached t4.
        assert_eq!(queue, vec!["t0", "t1", "t2", "t3", "t4"]);
    }
}
