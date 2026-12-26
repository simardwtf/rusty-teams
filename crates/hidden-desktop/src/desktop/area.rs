//! How large the desktop is, in the pixels of the picture and in the logical pixels programs count
//! in.

use smithay::utils::{Logical, Physical, Point, Size};

use crate::wire::LARGEST_SIDE;

/// The Wayland protocol counts scales in these parts.
const PARTS: i32 = 120;

/// A size of the tab, made usable.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Area {
    /// The size of the picture.
    pub(super) pixels: Size<i32, Physical>,
    /// The scale as the tab says it; it goes back with every picture.
    pub(super) asked: f32,
    /// The scale the programs are told, in 120ths. Both are the same for every usual scale.
    parts: i32,
}

impl Area {
    pub(super) fn new(size: surface::Size) -> Area {
        let side = |pixels: u32| pixels.clamp(1, LARGEST_SIDE) as i32;
        let asked = size.scale.clamp(0.25, 16.);
        Area {
            pixels: (side(size.width), side(size.height)).into(),
            asked,
            parts: (asked * PARTS as f32).round() as i32,
        }
    }

    pub(super) fn scale(&self) -> f64 {
        f64::from(self.parts) / f64::from(PARTS)
    }

    /// The size for programs: rounded up, so that no line of the picture stays empty at the right
    /// or at the bottom. What is too much is cut off at the edge.
    pub(super) fn logical(&self) -> Size<i32, Logical> {
        let side = |pixels: i32| {
            // At most 16384 pixels of 120 parts: far from the limit of an `i32`.
            (pixels * PARTS + self.parts - 1) / self.parts
        };
        (side(self.pixels.w), side(self.pixels.h)).into()
    }

    /// Where in the picture a position of the tab is.
    pub(super) fn point(&self, x: f32, y: f32) -> Point<f64, Physical> {
        let pixel = |at: f32| f64::from(at) * f64::from(self.asked);
        (pixel(x), pixel(y)).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(width: u32, height: u32, scale: f32) -> Area {
        Area::new(surface::Size {
            width,
            height,
            scale,
        })
    }

    #[test]
    fn the_desktop_covers_every_pixel_of_the_picture() {
        for scale in [0.5, 1., 1.1, 1.25, 1.3333334, 1.5, 1.75, 2., 2.25, 3.] {
            for side in 1..2000 {
                let area = area(side, side, scale);
                let logical = area.logical().w;
                let drawn = |logical: i32| (f64::from(logical) * area.scale()).round() as i32;
                assert!(drawn(logical) >= side as i32, "{side} at {scale}");
                // And not a pixel more than it takes.
                let less = f64::from(logical - 1) * area.scale();
                assert!(less < f64::from(side), "{side} at {scale}");
            }
        }
        assert_eq!(area(1000, 701, 1.5).logical(), (667, 468).into());
        assert_eq!(area(1600, 1000, 1.25).logical(), (1280, 800).into());
    }

    #[test]
    fn a_size_nobody_can_mean_is_made_usable() {
        for (width, height, scale) in [
            (0, 0, 0.),
            (u32::MAX, 1, -1.),
            (1, u32::MAX, 1e30),
            (u32::MAX, u32::MAX, f32::MIN_POSITIVE),
        ] {
            let area = area(width, height, scale);
            let logical = area.logical();
            assert!(area.pixels.w >= 1 && area.pixels.h >= 1);
            assert!(area.pixels.w <= LARGEST_SIDE as i32 && area.pixels.h <= LARGEST_SIDE as i32);
            assert!(logical.w >= 1 && logical.h >= 1, "{logical:?}");
            assert!(area.scale() > 0. && area.scale().is_finite());
        }
    }

    #[test]
    fn a_position_is_where_the_user_sees_it() {
        // Not a whole number of 120ths: the programs get another scale than the tab has.
        let area = area(1000, 1000, 1.234);
        assert_ne!(area.scale() as f32, 1.234);
        let pixel = area.point(500. / 1.234, 0.);
        assert!((pixel.x - 500.).abs() < 0.001);
    }
}
