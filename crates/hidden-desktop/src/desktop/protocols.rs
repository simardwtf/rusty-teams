//! What the desktop offers to programs, as far as nothing has to be decided about it.

use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::renderer::utils::on_commit_buffer_handler;
use smithay::desktop::PopupKind;
use smithay::input::pointer::CursorImageStatus;
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::reexports::calloop::Interest;
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, Resource as _};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    BufferAssignment, CompositorClientState, CompositorHandler, CompositorState, SurfaceAttributes,
    add_blocker, add_pre_commit_hook, get_parent, is_sync_subsurface, with_states,
};
use smithay::wayland::dmabuf::{
    DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier, get_dmabuf,
};
use smithay::wayland::drm_syncobj::{DrmSyncobjCachedState, DrmSyncobjHandler, DrmSyncobjState};
use smithay::wayland::fractional_scale::{FractionalScaleHandler, with_fractional_scale};
use smithay::wayland::output::OutputHandler;
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::wayland::tablet_manager::TabletSeatHandler;
use smithay::wayland::xdg_activation::{
    XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData,
};
use smithay::{
    delegate_compositor, delegate_cursor_shape, delegate_dmabuf, delegate_drm_syncobj,
    delegate_fractional_scale, delegate_output, delegate_presentation, delegate_seat, delegate_shm,
    delegate_viewporter, delegate_xdg_activation,
};

use super::Desktop;

/// What the desktop keeps about one connection.
#[derive(Default)]
pub(super) struct Connected {
    compositor: CompositorClientState,
}

impl ClientData for Connected {
    fn initialized(&self, _: ClientId) {}
    fn disconnected(&self, _: ClientId, _: DisconnectReason) {}
}

impl CompositorHandler for Desktop {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        let connected = client.get_data::<Connected>();
        &connected
            .expect("every client is let in with this")
            .compositor
    }

    fn new_surface(&mut self, surface: &WlSurface) {
        add_pre_commit_hook::<Desktop, _>(surface, |desktop, _, surface| {
            desktop.wait_for_picture(surface);
        });
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Desktop>(surface);
        self.popups.commit(surface);
        // It counts with the next commit of the window it is a part of.
        if is_sync_subsurface(surface) {
            return;
        }
        let mut root = surface.clone();
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }
        self.window_has_drawn(&root);
        if let Some(PopupKind::Xdg(popup)) = self.popups.find_popup(surface)
            && !popup.is_initial_configure_sent()
        {
            // It fails only for a menu that was told already.
            let _ = popup.send_configure();
        }
        self.stale = true;
    }
}

impl Desktop {
    /// A program may give a picture that the graphics card is still drawing. It is shown when it
    /// is done; until then this window keeps the old one, and nobody else waits.
    fn wait_for_picture(&mut self, surface: &WlSurface) {
        let Some(client) = surface.client() else {
            return;
        };
        let (picture, fence) = with_states(surface, |data| {
            let mut attributes = data.cached_state.get::<SurfaceAttributes>();
            let picture = match &attributes.pending().buffer {
                Some(BufferAssignment::NewBuffer(buffer)) => get_dmabuf(buffer).cloned().ok(),
                _ => None,
            };
            let mut fences = data.cached_state.get::<DrmSyncobjCachedState>();
            (picture, fences.pending().acquire_point.clone())
        });
        let Some(picture) = picture else {
            return;
        };
        // Either kind of fence says once that it is done.
        let go_on = move |desktop: &mut Desktop| {
            let display = desktop.display.clone();
            let state = desktop.client_compositor_state(&client);
            state.blocker_cleared(desktop, &display);
            Ok(())
        };
        if let Some(fence) = fence {
            if let Ok((blocker, source)) = fence.generate_blocker() {
                let waits = self
                    .events
                    .insert_source(source, move |_, _, desktop| go_on(desktop));
                if waits.is_ok() {
                    add_blocker(surface, blocker);
                }
            }
        } else if let Ok((blocker, source)) = picture.generate_blocker(Interest::READ) {
            let waits = self
                .events
                .insert_source(source, move |_, _, desktop| go_on(desktop));
            if waits.is_ok() {
                add_blocker(surface, blocker);
            }
        }
    }
}

impl BufferHandler for Desktop {
    fn buffer_destroyed(&mut self, _: &WlBuffer) {}
}

impl ShmHandler for Desktop {
    fn shm_state(&self) -> &ShmState {
        &self.shm
    }
}

impl DmabufHandler for Desktop {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabufs
    }

    fn dmabuf_imported(&mut self, _: &DmabufGlobal, picture: Dmabuf, notifier: ImportNotifier) {
        let refused = self
            .graphics
            .as_mut()
            .is_some_and(|graphics| !graphics.can_show(&picture) && graphics.work());
        if refused {
            // Most programs that hear this end at once, so it must not be said when the fault is
            // on this side: graphics that were lost come back.
            notifier.failed();
        } else {
            // It can only fail for a program that has gone.
            let _ = notifier.successful::<Desktop>();
        }
    }
}

impl DrmSyncobjHandler for Desktop {
    fn drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState> {
        self.fences.as_mut()
    }
}

impl OutputHandler for Desktop {}

impl FractionalScaleHandler for Desktop {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        let scale = self.wanted.scale();
        with_states(&surface, |data| {
            with_fractional_scale(data, |state| state.set_preferred_scale(scale));
        });
    }
}

impl SeatHandler for Desktop {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Desktop> {
        &mut self.seats
    }

    fn cursor_image(&mut self, _: &Seat<Desktop>, image: CursorImageStatus) {
        self.show_cursor(&image);
        self.drawn_cursor = match image {
            CursorImageStatus::Surface(surface) => Some(surface),
            _ => None,
        };
    }
}

// Only the pointer shapes ask for it; there is no tablet.
impl TabletSeatHandler for Desktop {}

impl XdgActivationHandler for Desktop {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.activation
    }

    fn request_activation(
        &mut self,
        token: XdgActivationToken,
        _: XdgActivationTokenData,
        _: WlSurface,
    ) {
        // Each is good for one time. The windows stay as they are: the user may be typing.
        self.activation.remove_token(&token);
        self.wants_attention();
    }
}

delegate_compositor!(Desktop);
delegate_cursor_shape!(Desktop);
delegate_dmabuf!(Desktop);
delegate_drm_syncobj!(Desktop);
delegate_fractional_scale!(Desktop);
delegate_output!(Desktop);
delegate_presentation!(Desktop);
delegate_seat!(Desktop);
delegate_shm!(Desktop);
delegate_viewporter!(Desktop);
delegate_xdg_activation!(Desktop);
