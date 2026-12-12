//! The Arcade motion spec (v2) for Lens's overlay.
//!
//! - A surface that appears (the action bar next to a selection) enters in 160 ms, ease-out
//!   `cubic-bezier(0.23, 1, 0.32, 1)`, from opacity 0 and scale 0.97 about the edge that faces the selection.
//! - The selection rectangle itself is never eased: it follows the pointer exactly. Only its chrome (the size
//!   label and the resize handles) fades in when it appears.
//! - Keyboard-driven changes (Tab to the full list, arrow keys) are not animated.
//! - Reduced motion (the desktop's setting, or `ARCADE_REDUCE_MOTION=1`) turns all of it off.
//!
//! Motion never delays the first frame or input: it is drawn on top of a surface that is already there and
//! already takes clicks and keys.

use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use eframe::egui::{self, emath::TSTransform, Pos2};

/// Enter duration for an overlay surface.
pub const ENTER: Duration = Duration::from_millis(160);
/// Fade-in for selection chrome (handles, size label).
pub const CHROME: Duration = Duration::from_millis(120);
/// The scale a surface enters from. Never from 0.
pub const FROM_SCALE: f32 = 0.97;
/// The ease-out curve's control points.
const CURVE: [f32; 4] = [0.23, 1.0, 0.32, 1.0];

/// `cubic-bezier(0.23, 1, 0.32, 1)` at `t` in 0..=1.
pub fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t <= 0.0 || t >= 1.0 {
        return t;
    }
    let [x1, y1, x2, y2] = CURVE;
    let bez = |a: f32, b: f32, u: f32| {
        let v = 1.0 - u;
        3.0 * v * v * u * a + 3.0 * v * u * u * b + u * u * u
    };
    // x(u) is monotonic for these control points: bisect for the u where x(u) = t.
    let (mut lo, mut hi) = (0.0_f32, 1.0_f32);
    for _ in 0..24 {
        let mid = (lo + hi) / 2.0;
        if bez(x1, x2, mid) < t {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    bez(y1, y2, (lo + hi) / 2.0)
}

/// Linear progress 0..=1 of a `duration` that started at `since`; 1 with reduced motion.
pub fn progress(since: Instant, duration: Duration, now: Instant) -> f32 {
    if reduced() || duration.is_zero() {
        return 1.0;
    }
    (now.saturating_duration_since(since).as_secs_f32() / duration.as_secs_f32()).clamp(0.0, 1.0)
}

/// The scale and opacity of an entering surface at eased progress `e`.
pub fn enter_state(e: f32) -> (f32, f32) {
    let e = e.clamp(0.0, 1.0);
    (FROM_SCALE + (1.0 - FROM_SCALE) * e, e)
}

/// The layer transform that scales a surface by `scale` about `pivot` (which stays where it is).
pub fn scale_about(pivot: Pos2, scale: f32) -> TSTransform {
    TSTransform::new(pivot.to_vec2() * (1.0 - scale), scale)
}

/// Draws an entering surface: `progress` (linear, 0..=1) sets its opacity and scale about `pivot`.
/// Requests the next frame while it is still entering.
pub fn enter_area<R>(
    ctx: &egui::Context,
    area: egui::Area,
    pivot: Pos2,
    progress: f32,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    let (scale, opacity) = enter_state(ease_out(progress));
    let layer = area.layer();
    // egui's own area fade is linear and 120 ms; this replaces it.
    let r = area.fade_in(false).show(ctx, |ui| {
        ui.multiply_opacity(opacity);
        add_contents(ui)
    });
    ctx.set_transform_layer(layer, if progress < 1.0 { scale_about(pivot, scale) } else { TSTransform::IDENTITY });
    if progress < 1.0 {
        ctx.request_repaint();
    }
    r
}

// 0 = not read yet, 1 = full motion, 2 = reduced.
static REDUCED: AtomicU8 = AtomicU8::new(0);

/// Whether motion is off: `ARCADE_REDUCE_MOTION=1`, or the desktop asks for reduced motion.
/// Until [`prefetch`] has an answer, motion stays on.
pub fn reduced() -> bool {
    match REDUCED.load(Ordering::Relaxed) {
        2 => true,
        1 => false,
        _ => env_override().unwrap_or(false),
    }
}

fn env_override() -> Option<bool> {
    std::env::var("ARCADE_REDUCE_MOTION").ok().map(|v| matches!(v.trim(), "1" | "true" | "yes"))
}

/// Reads the reduced-motion preference on a worker, before any window exists.
pub fn prefetch() {
    if let Some(r) = env_override() {
        REDUCED.store(if r { 2 } else { 1 }, Ordering::Relaxed);
        return;
    }
    std::thread::spawn(|| {
        let r = lens_platform::prefers_reduced_motion().unwrap_or(false);
        REDUCED.store(if r { 2 } else { 1 }, Ordering::Relaxed);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_curve_starts_and_ends_in_place_and_eases_out() {
        assert_eq!(ease_out(0.0), 0.0);
        assert_eq!(ease_out(1.0), 1.0);
        assert_eq!(ease_out(-1.0), 0.0);
        assert_eq!(ease_out(2.0), 1.0);
        // Ease-out: most of the way there early.
        assert!(ease_out(0.25) > 0.6, "{}", ease_out(0.25));
        assert!(ease_out(0.5) > 0.85, "{}", ease_out(0.5));
        let mut last = 0.0;
        for i in 1..=100 {
            let v = ease_out(i as f32 / 100.0);
            assert!(v >= last - 1e-4, "monotonic at {i}");
            assert!(v <= 1.0 + 1e-4);
            last = v;
        }
    }

    #[test]
    fn a_surface_enters_from_097_never_from_zero() {
        assert_eq!(enter_state(0.0), (0.97, 0.0));
        assert_eq!(enter_state(1.0), (1.0, 1.0));
        let (s, o) = enter_state(0.5);
        assert!(s > 0.97 && s < 1.0 && o == 0.5);
    }

    #[test]
    fn scaling_keeps_the_pivot_in_place() {
        let pivot = Pos2::new(300.0, 200.0);
        let t = scale_about(pivot, 0.97);
        let p = t * pivot;
        assert!((p - pivot).length() < 1e-3, "{p:?}");
        // A point right of the pivot moves towards it.
        let q = t * Pos2::new(400.0, 200.0);
        assert!(q.x < 400.0 && q.x > 300.0);
        assert_eq!(scale_about(pivot, 1.0), TSTransform::new(egui::Vec2::ZERO, 1.0));
    }

    #[test]
    fn progress_runs_over_the_duration() {
        let t0 = Instant::now();
        if reduced() {
            assert_eq!(progress(t0, ENTER, t0), 1.0);
            return;
        }
        assert_eq!(progress(t0, ENTER, t0), 0.0);
        assert!((progress(t0, ENTER, t0 + Duration::from_millis(80)) - 0.5).abs() < 1e-3);
        assert_eq!(progress(t0, ENTER, t0 + Duration::from_secs(1)), 1.0);
        assert_eq!(progress(t0, Duration::ZERO, t0), 1.0);
    }
}
