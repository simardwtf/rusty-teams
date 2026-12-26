//! What is where in the picture: one list for drawing, for the pointer and for telling programs
//! that they were seen, so that a click lands on what the user sees there.
//!
//! At a scale like 1.25 a part of a window can begin between two pixels. Programs draw every part
//! with whole pixels, so each is put on whole pixels here; otherwise text in it would be blurred.

use std::cell::RefCell;
use std::sync::Once;

use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::utils::RendererSurfaceStateUserData;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Physical, Point, Rectangle};
use smithay::wayland::compositor::{
    SurfaceAttributes, SurfaceData, TraversalAction, with_surface_tree_downward,
};

/// The smallest step of a position in the Wayland protocol.
const STEP: f64 = 1. / 256.;

/// A window or a popup with all its parts.
pub(super) struct Piece {
    pub(super) surface: WlSurface,
    /// Where its own surface begins, in pixels of the picture; the parts lie around that.
    pub(super) origin: Point<f64, Physical>,
}

/// The windows and popups from front to back.
pub(super) struct Scene {
    pub(super) scale: f64,
    pub(super) pieces: Vec<Piece>,
}

/// Calls `each` for every part that shows something, from front to back, with the pixels it covers,
/// until that says `false`.
fn parts(
    piece: &Piece,
    scale: f64,
    mut each: impl FnMut(&WlSurface, &SurfaceData, Rectangle<i32, Physical>) -> bool,
) {
    let view = |data: &SurfaceData| {
        let state = data.data_map.get::<RendererSurfaceStateUserData>()?;
        state.lock().ok()?.view()
    };
    let more = RefCell::new(true);
    with_surface_tree_downward(
        &piece.surface,
        piece.origin,
        |_, data, origin| match view(data) {
            Some(view) => {
                TraversalAction::DoChildren(*origin + view.offset.to_f64().to_physical(scale))
            }
            None => TraversalAction::SkipChildren,
        },
        |surface, data, origin| {
            if let Some(view) = view(data) {
                let place = *origin + view.offset.to_f64().to_physical(scale);
                let size = view.dst.to_f64().to_physical(scale);
                let covered = Rectangle::new(place.to_i32_round(), size.to_i32_round());
                let go_on = each(surface, data, covered);
                *more.borrow_mut() = go_on;
            }
        },
        |_, _, _| *more.borrow(),
    );
}

impl Scene {
    /// What the graphics card has to draw. A part that cannot be read is left out.
    pub(super) fn elements(
        &self,
        renderer: &mut GlesRenderer,
    ) -> Vec<WaylandSurfaceRenderElement<GlesRenderer>> {
        static SAID: Once = Once::new();
        let mut elements = Vec::new();
        for piece in &self.pieces {
            parts(piece, self.scale, |surface, data, covered| {
                let place = covered.loc.to_f64();
                let element = WaylandSurfaceRenderElement::from_surface(
                    renderer,
                    surface,
                    data,
                    place,
                    1.,
                    Kind::Unspecified,
                );
                match element {
                    Ok(element) => elements.extend(element),
                    // Said once: it is the same again with every picture.
                    Err(error) => SAID.call_once(|| {
                        log::warn!("a part of a window cannot be shown: {error}");
                    }),
                }
                true
            });
        }
        elements
    }

    /// The part at this place of the picture that takes clicks, and where in it that is.
    pub(super) fn under(
        &self,
        place: Point<f64, Physical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        let mut found = None;
        for piece in &self.pieces {
            parts(piece, self.scale, |surface, data, covered| {
                if !covered.to_f64().contains(place) {
                    return true;
                }
                let state = data.data_map.get::<RendererSurfaceStateUserData>();
                let Some(state) = state.and_then(|state| state.lock().ok()) else {
                    return true;
                };
                // Whole pixels can be a little more than the part has.
                let size = state.surface_size().unwrap_or_default().to_f64();
                let mut inside = (place - covered.loc.to_f64()).to_logical(self.scale);
                inside.x = inside.x.min(size.w - STEP);
                inside.y = inside.y.min(size.h - STEP);
                let mut attributes = data.cached_state.get::<SurfaceAttributes>();
                // Without a region of its own all of it takes clicks.
                let region = &attributes.current().input_region;
                let pixel = inside.to_i32_floor();
                if region.as_ref().is_none_or(|region| region.contains(pixel)) {
                    found = Some((surface.clone(), inside));
                }
                found.is_none()
            });
            if found.is_some() {
                break;
            }
        }
        found
    }
}
