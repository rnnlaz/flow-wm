//! Border overlay lifecycle helpers and focused-window glow controller.
//!
//! Two clean modes:
//! - `focused_tiled_only = true`: managed exclusively by [`FocusBorder`], a
//!   single reusable overlay that never enters `WindowAnimator`. It hides
//!   immediately while layout animations slide, then fades in smoothly on the
//!   newly focused window once settled.
//! - `focused_tiled_only = false`: classic per-window [`Border`] overlays
//!   attached to `Window::border`.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;

use crate::borders::{Border, BorderState, BorderStyle, CornerPreference, style_for_state};
use crate::common::Rect;
use crate::registry::types::{FloatingState, TilingState, WindowState};

use super::types::FlowWM;

/// Frame cadence for fade-in opacity updates (~120 Hz).
const FOCUS_FADE_FRAME: Duration = Duration::from_millis(8);

/// Fade-in duration for lighting up the newly focused window.
const FOCUS_FADE_DURATION: Duration = Duration::from_millis(160);

/// Polling interval while waiting for the animator worker to finish settling.
const SETTLE_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Extra settle cushion after the nominal animation duration so DWM commits
/// the final `DWMWA_EXTENDED_FRAME_BOUNDS` before the focus border reveals.
const SETTLE_CUSHION: Duration = Duration::from_millis(30);

/// Seat a floating window's border overlay for `visible_rect`.
pub(super) fn float_border_rect(visible_rect: Rect, thickness: u32, overlap: u32) -> Rect {
    let outset = thickness as i32 - overlap as i32;
    visible_rect.inset(-outset)
}

/// Visual state machine for the single reusable focused-tiled border overlay.
#[derive(Debug, Default)]
pub(super) struct FocusBorder {
    overlay: Option<Border>,
    phase: FocusBorderPhase,
    corner_cache: HashMap<isize, CornerPreference>,
}

#[derive(Debug, Default)]
enum FocusBorderPhase {
    #[default]
    Hidden,
    /// Hidden while a layout slide is in flight; reveals once settled.
    PendingReveal { ready_at: Instant },
    /// Smoothly fading in (`0 -> target_alpha`) at the settled window rect.
    FadingIn {
        hwnd: isize,
        rect: Rect,
        target_alpha: u8,
        started_at: Instant,
        duration: Duration,
        next_tick: Instant,
    },
    /// Settled at full `target_alpha` on `hwnd`.
    Visible { hwnd: isize, rect: Rect },
}

impl FocusBorder {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Hide the overlay immediately without destroying its HWND or cached DIB.
    pub(super) fn hide(&mut self) {
        if let Some(overlay) = self.overlay.as_ref() {
            overlay.set_visible(false);
        }
        self.phase = FocusBorderPhase::Hidden;
    }

    /// Hide immediately and wait until `duration` has elapsed and the animator
    /// is idle before lighting up on whichever tiled window is then focused.
    pub(super) fn defer_until_settled(&mut self, duration: Duration) {
        if let Some(overlay) = self.overlay.as_ref() {
            overlay.set_visible(false);
        }
        let target_ready = Instant::now() + duration + SETTLE_CUSHION;
        let ready_at = match self.phase {
            FocusBorderPhase::PendingReveal { ready_at: prev } => prev.max(target_ready),
            _ => target_ready,
        };
        self.phase = FocusBorderPhase::PendingReveal { ready_at };
    }

    /// Next wake deadline required by `PendingReveal` or `FadingIn`.
    pub(super) fn next_deadline(&self) -> Option<Instant> {
        match self.phase {
            FocusBorderPhase::Hidden | FocusBorderPhase::Visible { .. } => None,
            FocusBorderPhase::PendingReveal { ready_at } => Some(ready_at),
            FocusBorderPhase::FadingIn { next_tick, .. } => Some(next_tick),
        }
    }

    /// Cached corner-rounding lookup for `hwnd` (avoids repeated DWM queries).
    fn corner_for(&mut self, hwnd: isize) -> CornerPreference {
        *self.corner_cache.entry(hwnd).or_insert_with(|| {
            crate::registry::win32::get_window_corner_preference(HWND(hwnd as *mut _))
                .unwrap_or_default()
        })
    }

    /// Drop cached corner metadata when a window is destroyed.
    pub(super) fn evict_window(&mut self, hwnd: isize) {
        self.corner_cache.remove(&hwnd);
    }

    /// Reconcile the overlay with the currently focused active tiled window.
    fn sync(
        &mut self,
        target: Option<(isize, Rect, BorderStyle)>,
        anim_enabled: bool,
        animating: bool,
    ) {
        let Some((hwnd, rect, style)) = target else {
            self.hide();
            return;
        };

        // If a layout animation is still pending or in flight, stay hidden
        // until both the settle deadline has elapsed and the worker is idle.
        if let FocusBorderPhase::PendingReveal { ready_at } = self.phase
            && (Instant::now() < ready_at || animating)
        {
            return;
        }

        match self.phase {
            FocusBorderPhase::Visible {
                hwnd: cur_hwnd,
                rect: cur_rect,
            } if cur_hwnd == hwnd => {
                if let Some(overlay) = self.overlay.as_ref() {
                    overlay.set_style(style);
                    if cur_rect != rect {
                        overlay.set_geometry_for(hwnd, rect);
                        self.phase = FocusBorderPhase::Visible { hwnd, rect };
                    } else {
                        overlay.seat_above_target();
                    }
                }
            }
            FocusBorderPhase::FadingIn {
                hwnd: cur_hwnd,
                rect: cur_rect,
                target_alpha,
                started_at,
                duration,
                next_tick,
            } if cur_hwnd == hwnd => {
                if let Some(overlay) = self.overlay.as_ref() {
                    overlay.set_style(style);
                    if cur_rect != rect {
                        overlay.set_geometry_for(hwnd, rect);
                        self.phase = FocusBorderPhase::FadingIn {
                            hwnd,
                            rect,
                            target_alpha,
                            started_at,
                            duration,
                            next_tick,
                        };
                    } else {
                        overlay.seat_above_target();
                    }
                }
            }
            _ => {
                if animating {
                    self.defer_until_settled(SETTLE_POLL_INTERVAL);
                } else {
                    self.reveal_on(hwnd, rect, style, anim_enabled);
                }
            }
        }
    }

    /// Move the reusable overlay onto `hwnd` at `rect` and light it up.
    fn reveal_on(&mut self, hwnd: isize, rect: Rect, style: BorderStyle, anim_enabled: bool) {
        if self.overlay.is_none() {
            match Border::create(style, hwnd) {
                Ok(b) => self.overlay = Some(b),
                Err(e) => {
                    log::error!("failed to create focus border overlay: {e}");
                    self.phase = FocusBorderPhase::Hidden;
                    return;
                }
            }
        }
        let Some(overlay) = self.overlay.as_ref() else {
            return;
        };

        let should_fade = anim_enabled && style.alpha > 0;
        overlay.set_visible(false);
        if should_fade {
            overlay.set_alpha_override(Some(0));
        } else {
            overlay.set_alpha_override(None);
        }
        overlay.set_style(style);
        overlay.set_geometry_for(hwnd, rect);
        overlay.set_visible(true);

        if should_fade {
            let now = Instant::now();
            self.phase = FocusBorderPhase::FadingIn {
                hwnd,
                rect,
                target_alpha: style.alpha,
                started_at: now,
                duration: FOCUS_FADE_DURATION,
                next_tick: now + FOCUS_FADE_FRAME,
            };
        } else {
            self.phase = FocusBorderPhase::Visible { hwnd, rect };
        }
    }

    /// Advance `PendingReveal` or `FadingIn`. Returns `true` if a pending reveal
    /// is now ready and the caller should invoke `sync`.
    fn tick(&mut self, animating: bool) -> bool {
        let now = Instant::now();
        match self.phase {
            FocusBorderPhase::PendingReveal { ready_at } => {
                if now < ready_at {
                    return false;
                }
                if animating {
                    self.phase = FocusBorderPhase::PendingReveal {
                        ready_at: now + SETTLE_POLL_INTERVAL,
                    };
                    return false;
                }
                self.phase = FocusBorderPhase::Hidden;
                true
            }
            FocusBorderPhase::FadingIn {
                hwnd,
                rect,
                target_alpha,
                started_at,
                duration,
                next_tick,
            } => {
                if now < next_tick {
                    return false;
                }
                let elapsed = now.saturating_duration_since(started_at);
                let t = (elapsed.as_secs_f64() / duration.as_secs_f64()).clamp(0.0, 1.0);
                let inv = 1.0 - t;
                let eased = 1.0 - inv * inv * inv;
                let alpha = (f64::from(target_alpha) * eased).round() as u8;
                if let Some(overlay) = self.overlay.as_ref() {
                    if t >= 1.0 {
                        overlay.set_alpha_override(None);
                        self.phase = FocusBorderPhase::Visible { hwnd, rect };
                    } else {
                        overlay.set_alpha_override(Some(alpha));
                        self.phase = FocusBorderPhase::FadingIn {
                            hwnd,
                            rect,
                            target_alpha,
                            started_at,
                            duration,
                            next_tick: now + FOCUS_FADE_FRAME,
                        };
                    }
                } else {
                    self.phase = FocusBorderPhase::Hidden;
                }
                false
            }
            FocusBorderPhase::Hidden | FocusBorderPhase::Visible { .. } => false,
        }
    }
}

impl FlowWM {
    /// Resolve the per-window border style for `hwnd`.
    ///
    /// Always returns `None` when `focused_tiled_only` is enabled, because
    /// [`FocusBorder`] owns the single focused-tiled overlay in that mode.
    pub(super) fn border_style_for(&self, hwnd: isize) -> Option<BorderStyle> {
        if !self.config.borders.enabled || self.config.borders.focused_tiled_only {
            return None;
        }
        let window = self.registry.get_window(HWND(hwnd as *mut _))?;
        let is_focused = self.registry.focused() == Some(crate::common::WindowId(hwnd));
        let state = match window.state {
            WindowState::Tiling(TilingState::Active { .. }) => {
                if is_focused {
                    BorderState::Focused
                } else {
                    BorderState::Unfocused
                }
            }
            WindowState::Floating(FloatingState::Active { .. }) => {
                if is_focused {
                    BorderState::Focused
                } else {
                    BorderState::Floating
                }
            }
            WindowState::Tiling(TilingState::Minimized | TilingState::Hidden)
            | WindowState::Floating(FloatingState::Minimized | FloatingState::Hidden)
            | WindowState::Ignored(_) => return None,
        };
        let mut style = style_for_state(&self.config.borders, state);
        style.corner_preference = window
            .border
            .as_ref()
            .map(|b| b.corner_preference())
            .unwrap_or_else(|| {
                crate::registry::win32::get_window_corner_preference(HWND(hwnd as *mut _))
                    .unwrap_or_default()
            });
        Some(style)
    }

    /// Resolve the active focused tiled window target for [`FocusBorder`].
    fn focused_tiled_border_target(&mut self) -> Option<(isize, Rect, BorderStyle)> {
        if !self.config.borders.enabled
            || !self.config.borders.focused_tiled_only
            || self.drag_state.is_some()
        {
            return None;
        }
        let focused = self.registry.focused()?;
        let active_ws = self.active_monitor().active_workspace_id();
        if self.active_monitor().find_workspace_containing(focused) != Some(active_ws) {
            return None;
        }
        let hwnd = focused.0;
        let hwnd_handle = HWND(hwnd as *mut _);
        // Hide the border whenever the target window is hidden, minimized, or
        // DWM-cloaked (e.g. when the user switches to another Windows virtual
        // desktop — WS_EX_TOOLWINDOW overlays otherwise stay visible everywhere).
        if !crate::registry::win32::is_window_visible(hwnd_handle)
            || crate::registry::win32::is_iconic(hwnd_handle)
            || crate::registry::win32::is_cloaked(hwnd_handle)
        {
            return None;
        }
        let tiled_rect = {
            let window = self.registry.get_window(hwnd_handle)?;
            if !matches!(window.state, WindowState::Tiling(TilingState::Active { .. })) {
                return None;
            }
            window.tiled_rect?
        };
        // Query the window's real on-screen visible bounds once settled so the
        // border aligns pixel-for-pixel even for apps with min-size constraints
        // or delayed repaints (e.g. msrdc).
        let rect = crate::registry::win32::get_extended_frame_bounds(hwnd_handle)
            .ok()
            .filter(|r| !r.is_empty())
            .unwrap_or(tiled_rect);
        let mut style = style_for_state(&self.config.borders, BorderState::Focused);
        style.corner_preference = self.focus_border.corner_for(hwnd);
        Some((hwnd, rect, style))
    }

    /// Reconcile the focused-tiled border with the current focus & layout state.
    pub(super) fn sync_focus_border(&mut self) {
        if !self.config.borders.enabled || !self.config.borders.focused_tiled_only {
            self.focus_border.hide();
            return;
        }
        let target = self.focused_tiled_border_target();
        let anim_enabled = self.config.animation.enabled;
        let animating = self.animator.is_animating();
        self.focus_border.sync(target, anim_enabled, animating);
    }

    /// Hide the focused-tiled border while a layout translation animation plays,
    /// scheduling it to light up on the newly focused window once settled.
    pub(super) fn defer_focus_border_for_animation(&mut self, duration: Duration) {
        if !self.config.borders.enabled || !self.config.borders.focused_tiled_only {
            return;
        }
        self.focus_border.defer_until_settled(duration);
    }

    /// Advance any in-progress focus border reveal or fade-in animation.
    pub(super) fn tick_focus_border(&mut self) {
        if !self.config.borders.enabled || !self.config.borders.focused_tiled_only {
            return;
        }
        if self.focus_border.tick(self.animator.is_animating()) {
            self.sync_focus_border();
        }
    }

    /// Next wake deadline for [`FocusBorder`], if any.
    pub(super) fn focus_border_deadline(&self) -> Option<Instant> {
        self.focus_border.next_deadline()
    }

    /// Re-sync a single window's border overlay against its current registry state.
    pub(super) fn refresh_border_for(&mut self, hwnd: isize) {
        if self.config.borders.focused_tiled_only {
            if let Some(window) = self.registry.get_window_mut(HWND(hwnd as *mut _)) {
                window.border = None;
            }
            self.sync_focus_border();
            return;
        }

        let desired = self.border_style_for(hwnd);
        let (thickness, overlap) = (self.config.borders.thickness, self.config.borders.overlap);
        let hwnd_handle = HWND(hwnd as *mut _);
        let Some(window) = self.registry.get_window_mut(hwnd_handle) else {
            return;
        };
        match desired {
            None => {
                window.border = None;
            }
            Some(style) => {
                if let Some(border) = window.border.as_ref() {
                    let geo = match &window.state {
                        WindowState::Floating(FloatingState::Active { rect }) => {
                            Some(float_border_rect(*rect, thickness, overlap))
                        }
                        _ => None,
                    };
                    border.seat_above_target();
                    if let Some(rect) = geo {
                        border.set_geometry(rect);
                    }
                    border.set_style(style);
                } else {
                    let current_rect = match &window.state {
                        WindowState::Tiling(TilingState::Active { .. }) => window.tiled_rect,
                        WindowState::Floating(FloatingState::Active { rect }) => {
                            Some(float_border_rect(*rect, thickness, overlap))
                        }
                        _ => None,
                    };
                    match Border::create(style, hwnd) {
                        Ok(b) => {
                            if let Some(rect) = current_rect {
                                b.set_geometry(rect);
                            }
                            window.border = Some(b);
                        }
                        Err(e) => {
                            log::error!("failed to create border overlay for hwnd {hwnd}: {e}");
                        }
                    }
                }
            }
        }
    }

    /// Re-sync every tracked window's border overlay.
    pub(super) fn refresh_all_border_styles(&mut self) {
        let snapshot: Vec<isize> = self.registry.windows().map(|w| w.hwnd.0 as isize).collect();
        if self.config.borders.focused_tiled_only {
            for raw in snapshot {
                if let Some(window) = self.registry.get_window_mut(HWND(raw as *mut _)) {
                    window.border = None;
                }
            }
            self.sync_focus_border();
            return;
        }
        self.focus_border.hide();
        for raw in snapshot {
            self.refresh_border_for(raw);
        }
    }
}
