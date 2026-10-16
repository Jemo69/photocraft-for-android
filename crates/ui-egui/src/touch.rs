//! Touch screens: the gestures and affordances a finger needs that a mouse never had.
//!
//! A finger arrives through egui-winit as one [`Event::Touch`] plus the emulated primary pointer
//! of its first contact (egui's "touch = left mouse button"). Three things that model is missing
//! on a tablet, all fixed here, in the app's `raw_input_hook` before egui sees the frame:
//!
//! - **A second finger is a gesture, not a second pointer.** While two or more contacts are
//!   down, the emulated primary events are dropped and any drag already in progress is ended, so
//!   a pinch zooms the view (egui's `multi_touch`, read by `wheel_nav`) instead of painting a
//!   stroke with the first finger. A pen or live stroke in progress is never interrupted: a
//!   resting palm beside the stylus must not cancel the stroke.
//! - **A long press is a right-click.** Holding still for [`LONG_PRESS`] seconds clicks the
//!   secondary button where the finger is — the context menus of canvas tools, panel rows and
//!   text fields, which touch can't otherwise reach. The tap's own click is released first, so
//!   the two never fight; movement beyond [`SLOP`] reverts to a normal drag.
//! - **Targets are mouse-sized.** [`apply_style`] enlarges hit rectangles, grab areas and scroll
//!   bars once a touch has been seen (also on Windows touchscreens, not only Android).
//!
//! Everything gestures-related honours Preferences › Enhanced Controls › Touch Gestures — the
//! preference that used to do nothing. The style part is unconditional once a touch screen has
//! been seen: bigger targets never hurt.
//!
//! Two-finger *pan* of the canvas lives in `canvas.rs` (it needs the view); pinch zoom needs
//! nothing: `wheel_nav::read` reads egui's `zoom_delta`, which already measures the fingers.

use std::time::Duration;

use egui::{Context, Event, Id, Modifiers, PointerButton, Pos2, RawInput, TouchId, TouchPhase};

/// A still finger becomes a right-click after this long.
const LONG_PRESS: f64 = 0.5;
/// Finger travel (points) that makes a press a drag instead of a long press.
const SLOP: f32 = 10.0;
/// Keep frames coming while a finger waits on the long-press threshold (a motionless finger
/// produces no events, and egui would otherwise stop repainting).
const TICK: Duration = Duration::from_millis(60);

/// What the shell knows that the raw events don't.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Preferences › Enhanced Controls › Touch Gestures.
    pub gestures: bool,
    /// A pen contact or a stroke is in progress: further fingers are the palm — never cancel,
    /// suppress or long-press while they are down.
    pub drawing: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self { gestures: true, drawing: false }
    }
}

/// The touch gestures of the gesture in progress (one `RawInput` stream, `egui`'s own
/// multi-touch state is separate and computed inside the frame).
#[derive(Default, Clone, Copy)]
struct State {
    /// Contacts currently down (all devices; a tablet has one).
    touches: u32,
    /// The contact that owns egui's emulated pointer (the first to land), its start and its
    /// latest position.
    first: Option<(TouchId, Pos2, Pos2)>,
    /// When that contact landed (`None`: no contact).
    started: Option<f64>,
    /// It travelled beyond [`SLOP`]: a drag, not a long press.
    moved: bool,
    /// The long press fired for it: its pointer events stay suppressed until it lifts.
    long_pressed: bool,
    /// Its drag was already cancelled for the multi-touch gesture (once per gesture).
    cancelled: bool,
    /// A touch screen has been seen: switch the style to finger-sized targets.
    seen: bool,
}

fn state_id() -> Id {
    Id::unique("pc-touch")
}

/// Transform one frame's raw input for touch (see the module docs). Call from `raw_input_hook`,
/// where egui's touch events are already in `raw` but no frame has processed them yet.
pub fn process(ctx: &Context, raw: &mut RawInput, opts: Options) {
    let now = raw.time.unwrap_or_else(|| ctx.input(|i| i.time));
    let mut st = ctx.data(|d| d.get_temp::<State>(state_id())).unwrap_or_default();
    // A tablet is a touch screen from the first frame — no need to wait for the first finger
    // (the first paint already needs finger-sized targets).
    if cfg!(target_os = "android") {
        st.seen = true;
    }
    let mut saw_touch = false;
    // 1. Track the contacts before anything is filtered out (touch events always survive).
    for e in &raw.events {
        let Event::Touch { id, phase, pos, .. } = e else { continue };
        saw_touch = true;
        match phase {
            TouchPhase::Start => {
                st.touches = st.touches.saturating_add(1);
                if st.first.is_none() {
                    st.first = Some((*id, *pos, *pos));
                    st.started = Some(now);
                    st.moved = false;
                    st.long_pressed = false;
                    st.cancelled = false;
                }
            }
            TouchPhase::Move => {
                if let Some((first, start, last)) = st.first.as_mut()
                    && first == id
                {
                    *last = *pos;
                    if start.distance(*pos) > SLOP {
                        st.moved = true;
                    }
                }
            }
            TouchPhase::End | TouchPhase::Cancel => {
                st.touches = st.touches.saturating_sub(1);
                if st.touches == 0 {
                    st.first = None;
                    st.started = None;
                    st.moved = false;
                    st.long_pressed = false;
                    st.cancelled = false;
                }
            }
        }
    }
    if saw_touch {
        st.seen = true;
        if st.touches > 0 {
            ctx.request_repaint_after(TICK);
        }
    }
    if st.seen {
        // Finger-sized targets once a touch screen has been seen (idempotent; re-applied after a
        // theme change, which resets the style).
        ctx.global_style_mut(apply_style);
    }
    let raw_touch = st.touches >= 2;
    // Suppressed until every finger of the gesture lifts: a cancelled drag must not come back
    // as a stray hover or half-drag when one of two fingers leaves. Touch Gestures off means
    // pointer-only, so nothing is suppressed then either.
    let suppress = opts.gestures && !opts.drawing && (raw_touch || st.long_pressed || st.cancelled);

    // 2. Drop the emulated pointer while a gesture is in progress: the first finger must not
    //    keep painting, dragging or hovering under a second finger (or after the long press).
    if suppress {
        raw.events.retain(|e| !matches!(e, Event::PointerButton { button: PointerButton::Primary, .. } | Event::PointerMoved(_)));
    }

    // 3. A second finger ended a drag that was already running: release it once, cleanly, so the
    //    tool commits (a stroke ends, a marquee stops moving) instead of continuing under the pinch.
    if opts.gestures && raw_touch && !opts.drawing && !st.cancelled {
        let primary_down = ctx.input(|i| i.pointer.primary_down());
        st.cancelled = true;
        if primary_down {
            let pos = st.first.map(|(_, _, last)| last).unwrap_or(Pos2::ZERO);
            raw.events.push(Event::PointerButton { button: PointerButton::Primary, pressed: false, pos, modifiers: Modifiers::NONE });
            raw.events.push(Event::PointerGone);
        }
    }

    // 4. A still finger past the threshold: release its click, then click the secondary button
    //    where it is (the context menu opens under the finger, as a right-click would).
    if opts.gestures
        && !opts.drawing
        && st.touches == 1
        && !st.moved
        && !st.long_pressed
        && let Some(t0) = st.started
        && now - t0 >= LONG_PRESS
        && let Some((_, _, pos)) = st.first
    {
        st.long_pressed = true;
        raw.events.push(Event::PointerButton { button: PointerButton::Primary, pressed: false, pos, modifiers: Modifiers::NONE });
        raw.events.push(Event::PointerButton { button: PointerButton::Secondary, pressed: true, pos, modifiers: Modifiers::NONE });
        raw.events.push(Event::PointerButton { button: PointerButton::Secondary, pressed: false, pos, modifiers: Modifiers::NONE });
        log::debug!("touch: long press at {pos:?} → context menu");
    }

    ctx.data_mut(|d| d.insert_temp(state_id(), st));
}

/// Finger-sized targets: egui's defaults (and the theme's) are mouse-sized. Applied to the whole
/// style so every widget — panels, menus, dialogs — grows its hit areas, not just the canvas.
///
/// Deliberately conservative: only *hit* geometry grows (interaction rectangles, grab areas,
/// scroll bars), never fonts, margins or row heights, so existing layouts keep their rhythm.
pub fn apply_style(style: &mut egui::Style) {
    // The theme sets 24 pt (mouse); 32 pt is the smallest comfortable finger target in a dense
    // panel. Everything keyed on `interact_size` (buttons, checkboxes, drag handles, slider
    // thumbs) grows with it.
    style.spacing.interact_size = egui::vec2(32.0, 32.0);
    // Scroll bars: a 12 pt bar with a short thumb is impossible to hit or drag with a fingertip.
    style.spacing.scroll.bar_width = 18.0;
    style.spacing.scroll.bar_inner_margin = 4.0;
    style.spacing.scroll.handle_min_length = 28.0;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run one frame through `process` and return what egui will see, with the context advanced.
    fn frame(ctx: &Context, time: f64, events: Vec<Event>, opts: Options) -> Vec<Event> {
        let mut raw = RawInput { time: Some(time), predicted_dt: 1.0 / 60.0, events, ..Default::default() };
        process(ctx, &mut raw, opts);
        let seen = raw.events.clone();
        let mut out = ctx.run_ui(raw, |_| {});
        out.textures_delta.clear();
        seen
    }

    fn touch(id: u64, phase: TouchPhase, pos: Pos2) -> Event {
        Event::Touch { device_id: egui::TouchDeviceId(1), id: TouchId(id), phase, pos, force: None }
    }

    fn primary(seen: &[Event], pressed: bool) -> bool {
        seen.iter().any(|e| matches!(e, Event::PointerButton { button: PointerButton::Primary, pressed: p, .. } if *p == pressed))
    }

    fn secondary_click(seen: &[Event]) -> bool {
        let down = seen.iter().any(|e| matches!(e, Event::PointerButton { button: PointerButton::Secondary, pressed: true, .. }));
        let up = seen.iter().any(|e| matches!(e, Event::PointerButton { button: PointerButton::Secondary, pressed: false, .. }));
        down && up
    }

    /// A pinch: the second finger cancels the first finger's drag and no more pointer events
    /// flow until the gesture ends.
    #[test]
    fn a_second_finger_cancels_the_pointer_instead_of_painting() {
        let ctx = Context::default();
        let p = Pos2::new(100.0, 100.0);
        // Finger 1 lands: the emulated press passes through untouched (frame 1 as egui-winit
        // would deliver it: touch + press + move).
        let seen = frame(
            &ctx,
            0.0,
            vec![touch(1, TouchPhase::Start, p), Event::PointerButton { button: PointerButton::Primary, pressed: true, pos: p, modifiers: Modifiers::NONE }],
            Options::default(),
        );
        assert!(primary(&seen, true), "the first finger still presses");
        // Finger 2 lands: the drag is released once…
        let seen = frame(&ctx, 0.1, vec![touch(2, TouchPhase::Start, Pos2::new(200.0, 100.0))], Options::default());
        assert!(!primary(&seen, true), "no new press while two fingers are down");
        assert!(primary(&seen, false), "the running drag is released");
        assert!(seen.iter().any(|e| matches!(e, Event::PointerGone)), "and the pointer lets go");
        // …and stays released while the gesture runs.
        let seen = frame(&ctx, 0.2, vec![touch(1, TouchPhase::Move, Pos2::new(110.0, 105.0))], Options::default());
        assert!(!seen.iter().any(|e| matches!(e, Event::PointerMoved(_))), "moves are suppressed during the pinch");
        assert!(!primary(&seen, false), "the cancel happens only once per gesture");
        // One finger left: still suppressed for the rest of that contact's life (it may be the
        // cancelled one).
        let _ = frame(&ctx, 0.3, vec![touch(2, TouchPhase::End, Pos2::new(200.0, 100.0))], Options::default());
        let seen = frame(&ctx, 0.4, vec![touch(1, TouchPhase::Move, Pos2::new(120.0, 110.0))], Options::default());
        assert!(!seen.iter().any(|e| matches!(e, Event::PointerMoved(_))), "the cancelled contact stays quiet until it lifts");
        // Everything up: the next finger is a normal pointer again.
        let _ = frame(&ctx, 0.5, vec![touch(1, TouchPhase::End, Pos2::new(120.0, 110.0))], Options::default());
        let _ = frame(&ctx, 0.6, vec![touch(3, TouchPhase::Start, p)], Options::default());
        let seen =
            frame(&ctx, 0.7, vec![touch(3, TouchPhase::Move, Pos2::new(101.0, 101.0)), Event::PointerMoved(Pos2::new(101.0, 101.0))], Options::default());
        assert!(seen.iter().any(|e| matches!(e, Event::PointerMoved(_))), "a new finger drives the pointer again");
    }

    /// With the gesture preference off, nothing is cancelled: the user asked for pointer-only.
    #[test]
    fn gestures_off_keeps_the_pointer() {
        let ctx = Context::default();
        let p = Pos2::new(10.0, 10.0);
        frame(&ctx, 0.0, vec![touch(1, TouchPhase::Start, p)], Options { gestures: false, ..Options::default() });
        let seen = frame(&ctx, 0.1, vec![touch(2, TouchPhase::Start, Pos2::new(50.0, 50.0))], Options { gestures: false, ..Options::default() });
        assert!(!primary(&seen, false), "no cancel with Touch Gestures off");
        let seen = frame(
            &ctx,
            0.2,
            vec![touch(1, TouchPhase::Move, Pos2::new(11.0, 10.0)), Event::PointerMoved(Pos2::new(11.0, 10.0))],
            Options { gestures: false, ..Options::default() },
        );
        assert!(seen.iter().any(|e| matches!(e, Event::PointerMoved(_))), "moves keep flowing");
    }

    /// A pen (or any live stroke) in progress: extra fingers are the palm — no cancellation, no
    /// suppression, the stroke continues.
    #[test]
    fn a_palm_never_interrupts_a_stroke() {
        let ctx = Context::default();
        let p = Pos2::new(10.0, 10.0);
        frame(&ctx, 0.0, vec![touch(1, TouchPhase::Start, p)], Options::default());
        let opts = Options { gestures: true, drawing: true };
        let seen = frame(&ctx, 0.1, vec![touch(2, TouchPhase::Start, Pos2::new(50.0, 50.0))], opts);
        assert!(!primary(&seen, false), "the stroke is not cancelled");
        let seen = frame(&ctx, 0.2, vec![touch(1, TouchPhase::Move, Pos2::new(12.0, 12.0)), Event::PointerMoved(Pos2::new(12.0, 12.0))], opts);
        assert!(seen.iter().any(|e| matches!(e, Event::PointerMoved(_))), "the pen keeps drawing");
    }

    /// A still finger for half a second becomes a right-click; movement before that reverts it
    /// to a normal drag.
    #[test]
    fn long_press_is_a_right_click_and_movement_cancels_it() {
        let ctx = Context::default();
        let p = Pos2::new(30.0, 30.0);
        frame(&ctx, 0.0, vec![touch(1, TouchPhase::Start, p)], Options::default());
        // Still under the threshold.
        let seen = frame(&ctx, 0.3, vec![], Options::default());
        assert!(!secondary_click(&seen), "not yet");
        // Long enough — and it clicks right where the finger is.
        let seen = frame(&ctx, 0.6, vec![], Options::default());
        assert!(secondary_click(&seen), "the long press clicks the secondary button: {seen:?}");
        // Its own click was let go first, and the held finger doesn't drag afterwards.
        assert!(primary(&seen, false), "the tap's click is released");
        let seen = frame(&ctx, 0.7, vec![touch(1, TouchPhase::Move, Pos2::new(31.0, 31.0))], Options::default());
        assert!(!seen.iter().any(|e| matches!(e, Event::PointerMoved(_))), "the finger that clicked keeps quiet");
    }

    #[test]
    fn moving_a_finger_never_becomes_a_long_press() {
        let ctx = Context::default();
        frame(&ctx, 0.0, vec![touch(1, TouchPhase::Start, Pos2::new(0.0, 0.0))], Options::default());
        frame(&ctx, 0.1, vec![touch(1, TouchPhase::Move, Pos2::new(30.0, 0.0))], Options::default());
        let seen = frame(&ctx, 0.6, vec![], Options::default());
        assert!(!secondary_click(&seen), "a drag is a drag");
        assert!(!primary(&seen, false), "and its pointer stays down");
    }

    #[test]
    fn style_grows_to_finger_size() {
        let mut style = egui::Style::default();
        apply_style(&mut style);
        assert!(style.spacing.interact_size.x >= 30.0, "{:?}", style.spacing.interact_size);
        assert!(style.spacing.scroll.bar_width >= 14.0, "{}", style.spacing.scroll.bar_width);
        assert!(style.spacing.scroll.handle_min_length >= 24.0, "{}", style.spacing.scroll.handle_min_length);
    }

    /// Defaults without a touch screen: no gestures, no drawing.
    #[test]
    fn options_default_to_a_plain_mouse() {
        let o = Options::default();
        assert!(o.gestures && !o.drawing);
    }
}
