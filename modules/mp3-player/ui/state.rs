//! Player state at the native widget boundary. The broker can replay an old state event and
//! replies can arrive after a newer event, a reconnect or a change of track. These rules are
//! independent of rendering and keep those replies from moving the card backwards.

use std::time::Instant;

use serde_json::Value;

/// A status request belongs to one connection epoch and remembers the last live event it saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatusRequest {
    epoch: u64,
    events: u64,
}

/// A track lookup belongs to the current track, not just to the widget's lifetime.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackRequest {
    epoch: u64,
    generation: u64,
    id: String,
}

/// The latest accepted state and a monotonic anchor for the progress ring.
#[derive(Debug)]
pub struct Playback {
    epoch: u64,
    events: u64,
    revision: Option<u64>,
    track_generation: u64,
    track_id: Option<String>,
    track: Option<Value>,
    state: Value,
    position: f64,
    duration: f64,
    playing: bool,
    anchor: Instant,
}

impl Playback {
    pub fn new(now: Instant) -> Self {
        Self {
            epoch: 0,
            events: 0,
            revision: None,
            track_generation: 0,
            track_id: None,
            track: None,
            state: Value::Null,
            position: 0.0,
            duration: 0.0,
            playing: false,
            anchor: now,
        }
    }

    /// A new connection needs a fresh status. In-flight requests from the old one cannot apply.
    pub fn new_epoch(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.events = 0;
        self.revision = None;
        self.track_generation = self.track_generation.wrapping_add(1);
    }

    pub fn status_request(&self) -> StatusRequest {
        StatusRequest { epoch: self.epoch, events: self.events }
    }

    /// A broker snapshot has no capture time: its `time_pos` may be minutes old. Ask the
    /// kernel for status instead of treating replay time as the start of that position.
    pub fn event(&mut self, state: &Value, snapshot: bool, now: Instant) -> bool {
        if snapshot || !self.accept(state, now) {
            return false;
        }
        self.events = self.events.wrapping_add(1);
        true
    }

    /// Accept a reply if it is from this connection and cannot overwrite a later live event.
    /// A strictly newer backend revision wins even if an event arrived while the read ran.
    pub fn status_reply(&mut self, request: StatusRequest, state: &Value, now: Instant) -> bool {
        if request.epoch != self.epoch {
            return false;
        }
        if request.events != self.events {
            let newer = match (state.get("revision").and_then(Value::as_u64), self.revision) {
                (Some(incoming), Some(current)) => incoming > current,
                _ => false,
            };
            if !newer {
                return false;
            }
        }
        self.accept(state, now)
    }

    fn accept(&mut self, state: &Value, now: Instant) -> bool {
        if !state.is_object() {
            return false;
        }
        let revision = state.get("revision").and_then(Value::as_u64);
        if self.revision.is_some() && revision.is_none() {
            return false;
        }
        if matches!((revision, self.revision), (Some(incoming), Some(current)) if incoming < current) {
            return false;
        }
        let track_id = state.get("current_track_id").and_then(Value::as_str)
            .filter(|id| !id.is_empty()).map(str::to_string);
        if self.track_id != track_id {
            self.track_id = track_id;
            self.track = None;
            self.track_generation = self.track_generation.wrapping_add(1);
        }
        self.position = finite_nonnegative(state.get("time_pos"));
        self.duration = finite_nonnegative(state.get("duration"));
        self.playing = state.get("running").and_then(Value::as_bool).unwrap_or(false)
            && !state.get("paused").and_then(Value::as_bool).unwrap_or(false)
            && self.track_id.is_some();
        self.anchor = now;
        self.state = state.clone();
        self.revision = revision;
        true
    }

    pub fn track_request(&self) -> Option<TrackRequest> {
        Some(TrackRequest { epoch: self.epoch, generation: self.track_generation, id: self.track_id.clone()? })
    }

    pub fn track_reply(&mut self, request: &TrackRequest, track: Value) -> bool {
        if request.epoch != self.epoch || request.generation != self.track_generation
            || self.track_id.as_deref() != Some(request.id.as_str())
            || track.get("id").and_then(Value::as_str) != Some(request.id.as_str()) {
            return false;
        }
        self.track = Some(track);
        true
    }

    pub fn track_id(&self) -> Option<&str> { self.track_id.as_deref() }
    pub fn track(&self) -> Option<&Value> { self.track.as_ref() }
    pub fn state(&self) -> &Value { &self.state }
    pub fn playing(&self) -> bool { self.playing }
    pub fn duration(&self) -> f64 { self.duration }

    pub fn volume(&self) -> f64 {
        self.state.get("volume").and_then(Value::as_f64).filter(|v| v.is_finite()).unwrap_or(100.0)
    }

    pub fn ai_dj_enabled(&self) -> bool {
        self.state.get("ai_dj_enabled").and_then(Value::as_bool).unwrap_or(false)
    }

    pub fn last_error(&self) -> Option<&str> {
        self.state.get("last_error").and_then(Value::as_str).filter(|e| !e.trim().is_empty())
    }

    pub fn set_optimistic_playing(&mut self, playing: bool, now: Instant) {
        self.position = self.position(now);
        self.anchor = now;
        self.playing = playing && self.track_id.is_some();
        if let Some(obj) = self.state.as_object_mut() {
            obj.insert("paused".into(), Value::Bool(!playing));
        }
    }

    pub fn set_optimistic_volume(&mut self, volume: f64) {
        if let Some(obj) = self.state.as_object_mut() {
            obj.insert("volume".into(), Value::from(volume.clamp(0.0, 100.0)));
        } else {
            self.state = serde_json::json!({ "volume": volume.clamp(0.0, 100.0) });
        }
    }

    /// The clock catches up from monotonic time after the desktop has been hidden.
    pub fn position(&self, now: Instant) -> f64 {
        let value = self.position + if self.playing { now.saturating_duration_since(self.anchor).as_secs_f64() } else { 0.0 };
        if self.duration > 0.0 { value.min(self.duration) } else { value }
    }

    /// Duration from player state, falling back to the track record's `duration_s` when libmpv
    /// has not reported a duration yet.
    pub fn effective_duration(&self) -> f64 {
        if self.duration > 0.0 {
            return self.duration;
        }
        self.track.as_ref()
            .and_then(|t| t.get("duration_s"))
            .and_then(Value::as_f64)
            .filter(|d| d.is_finite() && *d > 0.0)
            .unwrap_or(0.0)
    }
}

fn finite_nonnegative(value: Option<&Value>) -> f64 {
    value.and_then(Value::as_f64).filter(|number| number.is_finite() && *number >= 0.0).unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    fn state(revision: u64, id: &str, position: f64) -> Value {
        json!({ "revision": revision, "current_track_id": id, "time_pos": position,
            "duration": 100.0, "running": true, "paused": false })
    }

    #[test]
    fn replay_is_not_mistaken_for_a_fresh_position() {
        let now = Instant::now();
        let mut player = Playback::new(now);
        assert!(!player.event(&state(1, "a", 20.0), true, now));
        assert_eq!(player.track_id(), None);
        assert!(player.status_reply(player.status_request(), &state(1, "a", 70.0), now));
        assert_eq!(player.position(now), 70.0);
    }

    #[test]
    fn an_older_read_cannot_replace_a_new_event() {
        let now = Instant::now();
        let mut player = Playback::new(now);
        let request = player.status_request();
        assert!(player.event(&state(2, "new", 1.0), false, now));
        assert!(!player.status_reply(request, &state(1, "old", 2.0), now));
        assert!(!player.status_reply(request, &state(2, "new", 0.0), now));
        assert_eq!(player.track_id(), Some("new"));
        assert_eq!(player.position(now), 1.0);
    }

    #[test]
    fn an_out_of_order_event_and_a_previous_epoch_are_discarded() {
        let now = Instant::now();
        let mut player = Playback::new(now);
        assert!(player.event(&state(4, "new", 4.0), false, now));
        assert!(!player.event(&state(3, "old", 3.0), false, now));
        let old_request = player.status_request();
        player.new_epoch();
        assert!(!player.status_reply(old_request, &state(99, "old", 0.0), now));
        assert!(player.status_reply(player.status_request(), &state(1, "fresh", 0.0), now));
    }

    #[test]
    fn a_track_lookup_cannot_land_on_a_different_track_or_epoch() {
        let now = Instant::now();
        let mut player = Playback::new(now);
        player.event(&state(1, "a", 0.0), false, now);
        let old = player.track_request().unwrap();
        player.event(&state(2, "b", 0.0), false, now);
        assert!(!player.track_reply(&old, json!({ "id": "a", "title": "old" })));
        let current = player.track_request().unwrap();
        assert!(!player.track_reply(&current, json!({ "id": "a" })));
        assert!(player.track_reply(&current, json!({ "id": "b", "title": "new" })));
        player.new_epoch();
        assert!(!player.track_reply(&current, json!({ "id": "b", "title": "stale" })));
    }

    #[test]
    fn progress_catches_up_after_hide_and_stops_at_the_duration() {
        let now = Instant::now();
        let mut player = Playback::new(now);
        player.event(&state(1, "a", 90.0), false, now);
        assert_eq!(player.position(now + Duration::from_secs(5)), 95.0);
        assert_eq!(player.position(now + Duration::from_secs(30)), 100.0);
        let mut paused = state(2, "a", 42.0);
        paused["paused"] = json!(true);
        player.event(&paused, false, now);
        assert_eq!(player.position(now + Duration::from_secs(30)), 42.0);
    }
}
