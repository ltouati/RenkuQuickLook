// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Pure, testable animation state helpers for RenkuQuickLook:
//! staged directional sibling/PDF page transitions, spring zoom clamping, and
//! interactive panel/popover motion constants.

#![forbid(unsafe_code)]

use renku_kit::animation::{Curve, KeyframeTimeline, ms};
use std::cmp::Ordering;
use std::time::Duration;

/// Vertical lift (in px) when Quick Look opens interactively.
pub const QUICKLOOK_APPEAR_OFFSET_Y: f32 = 12.0;
/// Duration (in ms) for Quick Look's interactive appear lift+fade.
pub const QUICKLOOK_APPEAR_MS: u64 = 180;
/// Horizontal slide offset (in px) when stepping files or PDF pages.
pub const QUICKLOOK_NAV_OFFSET_X: f32 = 18.0;
/// Duration (in ms) for directional file/page transition glide.
pub const QUICKLOOK_NAV_MS: u64 = 160;
/// Duration (in ms) for the "Open With" dropdown reveal.
pub const QUICKLOOK_OPEN_WITH_MS: u64 = 130;
/// Duration (in ms) for the "Copied" HUD pill appear transition.
pub const QUICKLOOK_COPIED_HUD_MS: u64 = 140;
/// Minimum/maximum spring-sampled zoom percentage (guards overshoot).
pub const MIN_SAMPLED_ZOOM_PERCENT: f32 = 25.0;
pub const MAX_SAMPLED_ZOOM_PERCENT: f32 = 800.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavDirection {
    Forward,
    Backward,
}

/// Tracks staged directional file/page transitions so initial open stays static
/// (`generation == 0`, avoiding double-animation with panel appear) and async
/// loads animate the **incoming** document on arrival rather than sliding the
/// stale outgoing document while decoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavTransitionState {
    generation: u64,
    direction: NavDirection,
    pending: Option<NavDirection>,
}

impl Default for NavTransitionState {
    fn default() -> Self {
        Self::new()
    }
}

impl NavTransitionState {
    pub const fn new() -> Self {
        Self {
            generation: 0,
            direction: NavDirection::Forward,
            pending: None,
        }
    }

    pub const fn generation(&self) -> u64 {
        self.generation
    }

    pub const fn direction(&self) -> NavDirection {
        self.direction
    }

    /// Stages a relative navigation direction (`delta > 0` forward, `delta < 0`
    /// backward); no-ops leave pending state untouched.
    pub fn stage_step(&mut self, delta: isize) {
        match delta.cmp(&0) {
            Ordering::Greater => self.pending = Some(NavDirection::Forward),
            Ordering::Less => self.pending = Some(NavDirection::Backward),
            Ordering::Equal => {}
        }
    }

    /// Stages an absolute index jump (`from -> to`); ignores no-ops.
    pub fn stage_jump(&mut self, from: usize, to: usize) {
        match to.cmp(&from) {
            Ordering::Greater => self.pending = Some(NavDirection::Forward),
            Ordering::Less => self.pending = Some(NavDirection::Backward),
            Ordering::Equal => {}
        }
    }

    /// Commits any staged navigation when the newly decoded document arrives,
    /// bumping `generation` (never wrapping back to `0`). Returns `None` when
    /// nothing was staged (e.g. initial open or PDF zoom re-rasterization).
    pub fn commit_pending(&mut self) -> Option<u64> {
        let dir = self.pending.take()?;
        self.direction = dir;
        let next = self.generation.wrapping_add(1);
        self.generation = if next == 0 { 1 } else { next };
        Some(self.generation)
    }

    /// Initial horizontal offset (in px) for the incoming content.
    pub const fn slide_offset_x(&self) -> f32 {
        match self.direction {
            NavDirection::Forward => QUICKLOOK_NAV_OFFSET_X,
            NavDirection::Backward => -QUICKLOOK_NAV_OFFSET_X,
        }
    }

    /// Builds a `(opacity, offset_x)` timeline resting at `(1.0, 0.0)` on mount
    /// and gliding from `(0.45, ±18px) -> (1.0, 0px)` on each committed bump.
    pub fn slide_timeline(&self) -> KeyframeTimeline<(f32, f32)> {
        KeyframeTimeline::new((1.0_f32, 0.0_f32))
            .then((0.45, self.slide_offset_x()), Duration::ZERO, Curve::Linear)
            .then((1.0, 0.0), ms(QUICKLOOK_NAV_MS), Curve::EaseOutCubic)
    }
}

/// Sanitizes and clamps a spring-sampled zoom percentage so transient spring
/// overshoot or non-finite values never collapse or explode image layout.
pub fn clamp_sampled_zoom(raw: f32, fallback_percent: u32) -> f32 {
    if raw.is_finite() {
        raw.clamp(MIN_SAMPLED_ZOOM_PERCENT, MAX_SAMPLED_ZOOM_PERCENT)
    } else {
        (fallback_percent as f32).clamp(MIN_SAMPLED_ZOOM_PERCENT, MAX_SAMPLED_ZOOM_PERCENT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nav_transition_stages_and_commits_only_on_document_arrival() {
        let mut nav = NavTransitionState::new();
        assert_eq!(nav.generation(), 0);
        // Initial open or zoom re-raster has nothing staged -> no commit.
        assert_eq!(nav.commit_pending(), None);

        // No-ops do not stage anything.
        nav.stage_step(0);
        nav.stage_jump(3, 3);
        assert_eq!(nav.commit_pending(), None);

        // Staging does NOT bump generation until commit_pending() runs.
        nav.stage_step(1);
        assert_eq!(nav.generation(), 0);
        assert_eq!(nav.commit_pending(), Some(1));
        assert_eq!(nav.direction(), NavDirection::Forward);
        assert_eq!(nav.slide_offset_x(), QUICKLOOK_NAV_OFFSET_X);
        // Second commit without a new stage is a no-op.
        assert_eq!(nav.commit_pending(), None);

        nav.stage_step(-1);
        assert_eq!(nav.commit_pending(), Some(2));
        assert_eq!(nav.direction(), NavDirection::Backward);
        assert_eq!(nav.slide_offset_x(), -QUICKLOOK_NAV_OFFSET_X);

        nav.stage_jump(1, 5);
        assert_eq!(nav.commit_pending(), Some(3));
        assert_eq!(nav.direction(), NavDirection::Forward);

        nav.stage_jump(5, 0);
        assert_eq!(nav.commit_pending(), Some(4));
        assert_eq!(nav.direction(), NavDirection::Backward);
    }

    #[test]
    fn nav_transition_never_wraps_generation_to_zero() {
        let mut nav = NavTransitionState {
            generation: u64::MAX,
            direction: NavDirection::Forward,
            pending: Some(NavDirection::Forward),
        };
        assert_eq!(nav.commit_pending(), Some(1));
    }

    #[test]
    fn nav_slide_timeline_respects_direction_and_endpoints() {
        let mut nav = NavTransitionState::new();
        nav.stage_step(-1);
        nav.commit_pending();
        let tl = nav.slide_timeline();
        assert_eq!(tl.start_value(), (1.0, 0.0));
        assert_eq!(tl.end_value(), (1.0, 0.0));

        let (a0, dx0) = tl.sample(Duration::ZERO);
        assert!((a0 - 0.45).abs() < 1e-4);
        assert!((dx0 + QUICKLOOK_NAV_OFFSET_X).abs() < 1e-4);

        let (a_end, dx_end) = tl.sample(ms(QUICKLOOK_NAV_MS));
        assert!((a_end - 1.0).abs() < 1e-4);
        assert!(dx_end.abs() < 1e-4);
    }

    #[test]
    fn clamp_sampled_zoom_guards_nan_and_bounds() {
        assert_eq!(clamp_sampled_zoom(150.0, 100), 150.0);
        assert_eq!(clamp_sampled_zoom(5.0, 100), MIN_SAMPLED_ZOOM_PERCENT);
        assert_eq!(clamp_sampled_zoom(1200.0, 100), MAX_SAMPLED_ZOOM_PERCENT);
        assert_eq!(clamp_sampled_zoom(f32::NAN, 125), 125.0);
        assert_eq!(clamp_sampled_zoom(f32::INFINITY, 50), 50.0);
    }
}
