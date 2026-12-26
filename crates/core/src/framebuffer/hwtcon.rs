//! Choice of waveform and flags for the MediaTek `hwtcon` driver.
//!
//! The latencies behind these choices were measured on a Libra Colour and are in
//! `docs/src/contributing/benchmarks/results/eink-update-libra-colour.md`.

use super::mxcfb_sys::*;
use super::{Settle, UpdateMode};
use crate::geom::Rectangle;
use std::time::Instant;

/// State of the panel and of the updated region that a plan depends on.
#[derive(Debug, Copy, Clone, Default)]
pub(super) struct Conditions {
    /// The panel has a colour filter.
    pub color_panel: bool,
    /// The updated region may contain colour.
    pub color_content: bool,
    pub dithered: bool,
    pub monochrome: bool,
    pub inverted: bool,
    /// Every pixel of the region is already pure black or white on the panel.
    pub bilevel: bool,
}

/// Parameters of a `hwtcon` update.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub(super) struct Plan {
    pub waveform_mode: u32,
    pub update_mode: u32,
    pub flags: u32,
    pub dither_mode: u32,
}

/// Chooses how to show a region.
///
/// Colour processing is skipped for gray regions: it would not change them and
/// costs 25 to 35 ms on a full screen. It is left alone when colours are
/// inverted, where the driver transforms the image itself.
pub(super) fn plan(mode: UpdateMode, conditions: Conditions) -> Plan {
    let Conditions {
        color_panel,
        color_content,
        dithered,
        monochrome,
        inverted,
        bilevel,
    } = conditions;

    let monochrome = monochrome && mode != UpdateMode::Full;
    let color_waveform = color_panel && color_content && dithered;
    let mut dithered = dithered;
    let mut flags = 0;

    let (update_mode, mut waveform_mode) = match mode {
        UpdateMode::Gui => (UPDATE_MODE_PARTIAL, WAVEFORM_MODE_AUTO),
        UpdateMode::Partial if color_waveform => (UPDATE_MODE_FULL, HWTCON_WAVEFORM_MODE_GLRC16),
        UpdateMode::Partial => (UPDATE_MODE_PARTIAL, HWTCON_WAVEFORM_MODE_GLR16),
        UpdateMode::Full if color_waveform => (UPDATE_MODE_FULL, HWTCON_WAVEFORM_MODE_GCC16),
        UpdateMode::Full => (UPDATE_MODE_FULL, HWTCON_WAVEFORM_MODE_GC16),
        UpdateMode::Turn => {
            return Plan {
                waveform_mode: if bilevel {
                    HWTCON_WAVEFORM_MODE_A2
                } else {
                    HWTCON_WAVEFORM_MODE_DU
                },
                update_mode: UPDATE_MODE_PARTIAL,
                flags: HWTCON_FLAG_USE_DITHERING | skip_color(color_panel),
                dither_mode: HWTCON_FLAG_USE_DITHERING_Y8_Y1_Q,
            };
        }
        UpdateMode::Fast => (UPDATE_MODE_PARTIAL, HWTCON_WAVEFORM_MODE_A2),
        UpdateMode::FastMono => {
            flags |= HWTCON_FLAG_FORCE_A2_OUTPUT;
            (UPDATE_MODE_PARTIAL, HWTCON_WAVEFORM_MODE_A2)
        }
    };

    if monochrome && waveform_mode != HWTCON_WAVEFORM_MODE_A2 {
        waveform_mode = HWTCON_WAVEFORM_MODE_DU;
        dithered = true;
    }

    if inverted {
        if waveform_mode == HWTCON_WAVEFORM_MODE_GLR16 {
            waveform_mode = HWTCON_WAVEFORM_MODE_GLKW16;
        } else if waveform_mode == HWTCON_WAVEFORM_MODE_GC16 {
            waveform_mode = HWTCON_WAVEFORM_MODE_GCK16;
        }
    } else if !color_content {
        flags |= skip_color(color_panel);
    }

    let dither_mode = match (dithered, monochrome) {
        (false, _) => 0,
        (true, true) => HWTCON_FLAG_USE_DITHERING_Y8_Y1_S,
        (true, false) => HWTCON_FLAG_USE_DITHERING_Y8_Y4_S,
    };
    if dithered {
        flags |= HWTCON_FLAG_USE_DITHERING;
    }

    Plan {
        waveform_mode,
        update_mode,
        flags,
        dither_mode,
    }
}

fn skip_color(color_panel: bool) -> u32 {
    if color_panel { HWTCON_FLAG_CFA_SKIP } else { 0 }
}

/// Follows quick page turns until the region is shown in full quality.
///
/// The first quick turn uses DU, which accepts any starting shade. It leaves
/// only black and white on the panel, which is what the faster A2 requires, so
/// the following ones can use that until something gray is drawn on top.
#[derive(Debug, Default)]
pub(super) struct TurnTracker {
    unsettled: Option<Settle>,
    bilevel: bool,
}

impl TurnTracker {
    /// Reports whether `rect` holds nothing but what a quick turn drew.
    pub fn is_bilevel(&self, rect: &Rectangle) -> bool {
        self.bilevel && self.unsettled.is_some_and(|settle| settle.rect == *rect)
    }

    /// Records an update sent to the panel.
    pub fn record(&mut self, rect: &Rectangle, mode: UpdateMode) {
        if mode == UpdateMode::Turn {
            let used_a2 = self.is_bilevel(rect);
            let mut region = *rect;
            let mut mode = UpdateMode::Partial;
            if let Some(previous) = self.unsettled {
                region.absorb(&previous.rect);
                mode = previous.mode;
            }
            if used_a2 {
                mode = UpdateMode::Full;
            }
            self.bilevel = region == *rect;
            self.unsettled = Some(Settle {
                rect: region,
                mode,
                turned_at: Instant::now(),
            });
        } else if let Some(Settle { rect: region, .. }) = self.unsettled {
            if rect.contains(&region) {
                *self = Self::default();
            } else if region.overlaps(rect) {
                self.bilevel = false;
            }
        }
    }

    /// Returns the update that brings the region back to full quality.
    ///
    /// A2 leaves ghosts of earlier pages behind, which takes a flashing
    /// refresh to clean. A single DU turn doesn't need one.
    pub fn settle(&self) -> Option<Settle> {
        self.unsettled
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::Point;

    const LIBRA_COLOUR: Conditions = Conditions {
        color_panel: true,
        color_content: false,
        dithered: false,
        monochrome: false,
        inverted: false,
        bilevel: false,
    };
    const PAGE: Rectangle = Rectangle {
        min: Point { x: 0, y: 0 },
        max: Point { x: 1264, y: 1680 },
    };

    #[test]
    fn color_processing_is_skipped_only_for_gray_content() {
        for mode in [UpdateMode::Gui, UpdateMode::Partial, UpdateMode::Full] {
            let gray = plan(mode, LIBRA_COLOUR);
            assert_ne!(gray.flags & HWTCON_FLAG_CFA_SKIP, 0, "{mode:?}");

            for conditions in [
                Conditions {
                    color_content: true,
                    ..LIBRA_COLOUR
                },
                Conditions {
                    inverted: true,
                    ..LIBRA_COLOUR
                },
                Conditions {
                    color_panel: false,
                    ..LIBRA_COLOUR
                },
            ] {
                let kept = plan(mode, conditions);
                assert_eq!(kept.flags & HWTCON_FLAG_CFA_SKIP, 0, "{mode:?}");
            }
        }
    }

    #[test]
    fn color_waveforms_need_dithered_color_content() {
        let color = Conditions {
            color_content: true,
            dithered: true,
            ..LIBRA_COLOUR
        };
        assert_eq!(
            plan(UpdateMode::Full, color).waveform_mode,
            HWTCON_WAVEFORM_MODE_GCC16
        );
        assert_eq!(
            plan(UpdateMode::Partial, color).waveform_mode,
            HWTCON_WAVEFORM_MODE_GLRC16
        );

        let gray = Conditions {
            color_content: false,
            ..color
        };
        assert_eq!(
            plan(UpdateMode::Full, gray).waveform_mode,
            HWTCON_WAVEFORM_MODE_GC16
        );
        assert_eq!(
            plan(UpdateMode::Partial, gray).waveform_mode,
            HWTCON_WAVEFORM_MODE_GLR16
        );
    }

    #[test]
    fn quick_turns_use_a2_only_over_black_and_white() {
        let mut turns = TurnTracker::default();
        let mut turn = || {
            let conditions = Conditions {
                bilevel: turns.is_bilevel(&PAGE),
                ..LIBRA_COLOUR
            };
            turns.record(&PAGE, UpdateMode::Turn);
            plan(UpdateMode::Turn, conditions)
        };
        let first = turn();
        let second = turn();

        assert_eq!(first.waveform_mode, HWTCON_WAVEFORM_MODE_DU);
        assert_eq!(second.waveform_mode, HWTCON_WAVEFORM_MODE_A2);
        for plan in [first, second] {
            assert_eq!(plan.dither_mode, HWTCON_FLAG_USE_DITHERING_Y8_Y1_Q);
            assert_ne!(plan.flags & HWTCON_FLAG_USE_DITHERING, 0);
        }

        turns.record(&rect![0, 1600, 1264, 1680], UpdateMode::Gui);
        assert!(!turns.is_bilevel(&PAGE));
    }

    #[test]
    fn settling_flashes_only_after_a2() {
        let mut turns = TurnTracker::default();
        let expected = |turns: &TurnTracker| turns.settle().map(|s| (s.rect, s.mode));
        assert_eq!(expected(&turns), None);

        turns.record(&PAGE, UpdateMode::Turn);
        assert_eq!(expected(&turns), Some((PAGE, UpdateMode::Partial)));

        turns.record(&PAGE, UpdateMode::Turn);
        assert_eq!(expected(&turns), Some((PAGE, UpdateMode::Full)));

        turns.record(&PAGE, UpdateMode::Full);
        assert_eq!(expected(&turns), None);
    }

    #[test]
    fn settling_covers_every_quick_turn() {
        let mut turns = TurnTracker::default();
        let shorter = rect![0, 100, 1264, 1600];
        turns.record(&PAGE, UpdateMode::Turn);
        turns.record(&shorter, UpdateMode::Turn);
        assert_eq!(turns.settle().map(|s| s.rect), Some(PAGE));
        assert!(!turns.is_bilevel(&shorter));
    }
}
