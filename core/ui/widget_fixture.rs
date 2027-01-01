//! Local layout and input fixtures for the widget crates. No window, inspector listener,
//! kernel connection, working data directory or native connectivity probe is started.

use super::*;

impl Host {
    /// A synthetic host for a registered widget. The caller supplies all widget state.
    pub fn widget_fixture(
        types: &'static [&'static WidgetType],
        widget: Box<dyn Widget>,
        canvas: (f32, f32),
        theme: Value,
    ) -> Result<Self, String> {
        let [ty] = types else {
            return Err("widget fixture needs exactly one registered type".into());
        };
        let ty = *ty;
        let config = json!({
            "rev": 0,
            "config": {
                "positions": { (ty.id): { "x": canvas.0 - 128.0, "y": 32, "w": 64, "h": 512 } },
                "theme": theme
            }
        });
        let inspector = Inspector::new_in(Default::default())?;
        let mut host = Self::new_inner(
            inspector,
            Layout::from_event(&config),
            canvas,
            1.0,
            Default::default(),
            types,
            false,
        );
        host.widgets.insert(
            ty.id.into(),
            Slot {
                gen: 1,
                ty,
                widget,
                visible: true,
                due: None,
            },
        );
        if host.tile_and_frame(ty.id).is_none() {
            return Err("widget fixture cannot resolve the card and surface".into());
        }
        host.open = Some(ty.id.into());
        host.fixture_mode = true;
        Ok(host)
    }

    /// The widget's real layout, at the same origin as its surface coordinates.
    pub fn widget_fixture_view(&self, id: &str, progress: f32, open: bool) -> El {
        let Some((tile, frame)) = self.tile_and_frame(id) else {
            return el();
        };
        let Some(slot) = self.widgets.get(id) else {
            return el();
        };
        let Some(desk) = self.desk() else { return el() };
        let Some(card) = desk.card(id) else {
            return el();
        };
        let theme = self.theme();
        let tint = card.tint(&theme);
        let ink = theme.ink_on(tint);
        let local_tile = Placement {
            x: tile.x - frame.x,
            y: tile.y - frame.y,
            w: tile.w,
            h: tile.h,
        };
        // Sample the shell's real morph near the requested visual progress. As in card::view,
        // only its clip changes; the widget is always laid out at its final size inside it.
        // The motion is pinned to non-reduced: under the system's reduced-motion setting every
        // duration is 1 ms (`Motion::duration`), the time-based search below cannot resolve the
        // progress crossing, and the sampled pose would land anywhere in [progress, 1] — making
        // fixture views depend on the OS animation setting (CI runners ship with animations off).
        // Production morphs still honour reduced motion; only the fixture sampling is pinned.
        let motion = crate::motion::Motion {
            reduced: false,
            ..self.motion
        };
        let now = Instant::now();
        let morph = Morph::open(
            id,
            &motion,
            frame,
            tile,
            theme.radius_card,
            theme.radius_surface,
            now,
        );
        let mut low = 0.0;
        let mut high = 4.0;
        for _ in 0..15 {
            let at = (low + high) * 0.5;
            if morph.pose(now + Duration::from_secs_f32(at)).progress < progress {
                low = at;
            } else {
                high = at;
            }
        }
        let pose = morph.pose(now + Duration::from_secs_f32(high));
        let mut view = self.view_of(id, &theme, tint, ink, frame, local_tile, Some(pose), &[]);
        view.open = open;
        // Reuse the production clip, card color mode, grain, and expanded surface wash.
        // Filling a fixture with the raw palette tint makes dark-mode text unreadable.
        let content = slot.widget.content(&view);
        el().w_full().h_full().child(card::view(
            self,
            card::Frame {
                id,
                label: &card.name,
                theme: &theme,
                tint,
                strip: card.strip,
                radius_override: slot.widget.card_radius(&theme, tile),
                clear: slot.widget.clear_chrome().unwrap_or(false),
                tile,
                frame,
                pose: Some(pose),
                grain: &self.grain,
                grain_size: self.grain_size(),
                header: None,
                content,
                nest: None,
                outline: None,
                overlay: vec![],
                dragged: false,
                editing: false,
                backdrop: None,
                window: Box::new(|x| x),
                head: Box::new(|x| x),
            },
        ))
    }

    /// Decode a synthetic local file through the same image cache the widget uses.
    pub fn widget_fixture_decode(&mut self, file: &std::path::Path, size: f32) -> Image {
        self.images
            .get_or_insert_with(|| ImageCache::new(Arc::new(|| {})))
            .file(file, size, self.scale)
    }

    /// Change fixture data directly, without running any account or kernel operation.
    pub fn widget_fixture_state<W: Widget>(&mut self, id: &str) -> &mut W {
        let slot = self.widgets.get_mut(id).expect("fixture widget must exist");
        let any: &mut dyn Any = slot.widget.as_mut();
        any.downcast_mut::<W>()
            .expect("fixture widget type mismatch")
    }

    /// Runs the fixture's local morphs at a real motion scale instead of settling them in
    /// the press frame, so a test can observe mid-flight poses and underlays. Deterministic:
    /// reduced motion is off and the profile is balanced, whatever the OS setting is.
    pub fn widget_fixture_live_motion(&mut self, scale: f32) {
        self.fixture_mode = false;
        self.motion = crate::motion::Motion {
            profile: crate::motion::Profile::Balanced,
            scale: if scale.is_finite() { scale.clamp(0.0, 3.0) } else { 1.0 },
            reduced: false,
        };
    }

    /// The shell's frame poll as a `Runtime::poll` fn pointer (`rt.poll = Some(Host::widget_fixture_poll)`).
    /// A headless fixture runtime never runs it on its own, so without this wiring a running
    /// morph keeps no frames coming and never settles; with it, morphs advance and finish
    /// exactly like on the live desk.
    pub fn widget_fixture_poll(host: &mut Host, clock: f64, tx: &mut Tx) -> bool {
        poll(host, clock, tx)
    }
}
