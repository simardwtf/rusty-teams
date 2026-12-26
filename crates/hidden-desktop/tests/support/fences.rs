//! A window drawn on the graphics card, whose picture is finished only when a test says so: a
//! program that never gets there must not hold up anybody else.

use std::fs::OpenOptions;
use std::os::fd::AsFd as _;

use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::{Buffer as _, Fourcc};
use smithay::backend::drm::DrmDeviceFd;
use smithay::backend::egl::ffi::egl;
use smithay::backend::egl::{EGLContext, EGLDevice, EGLDisplay};
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::backend::renderer::{Bind as _, Color32F, Frame as _, Offscreen as _, Renderer as _};
use smithay::reexports::drm::control::{Device as _, syncobj};
use smithay::utils::{DeviceFd, Rectangle, Size, Transform};
use wayland_client::globals::GlobalList;
use wayland_client::protocol::{wl_buffer, wl_surface};
use wayland_client::{QueueHandle, delegate_noop};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1, zwp_linux_dmabuf_v1,
};
use wayland_protocols::wp::linux_drm_syncobj::v1::client::{
    wp_linux_drm_syncobj_manager_v1, wp_linux_drm_syncobj_surface_v1,
    wp_linux_drm_syncobj_timeline_v1,
};
use wayland_protocols::wp::viewporter::client::wp_viewport;

use super::puppet::Puppet;

pub struct Fences {
    /// `None` without a graphics card or when the desktop does not offer what this needs.
    card: Option<Card>,
}

struct Card {
    renderer: GlesRenderer,
    device: DrmDeviceFd,
    fence: syncobj::Handle,
    dmabufs: zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
    fences: wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1,
    timeline: wp_linux_drm_syncobj_timeline_v1::WpLinuxDrmSyncobjTimelineV1,
    /// The memory of the pictures so far: it has to outlive their use.
    drawn: Vec<(GlesTexture, Dmabuf)>,
}

impl Fences {
    pub fn new(list: &GlobalList, handle: &QueueHandle<Puppet>) -> Fences {
        Fences {
            card: Card::new(list, handle),
        }
    }

    /// Commits a blue picture of this size with a fence that is still to come.
    pub fn draw(
        &mut self,
        surface: &wl_surface::WlSurface,
        viewport: &wp_viewport::WpViewport,
        size: (i32, i32),
        handle: &QueueHandle<Puppet>,
    ) -> &'static str {
        let Some(card) = &mut self.card else {
            return "impossible";
        };
        let buffer = card.picture(size, handle);
        let sync = card.fences.get_surface(surface, handle, ());
        sync.set_acquire_point(&card.timeline, 0, 1);
        sync.set_release_point(&card.timeline, 0, 2);
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
        viewport.set_destination(size.0, size.1);
        surface.commit();
        sync.destroy();
        "sent"
    }

    pub fn signal(&self) {
        let card = self.card.as_ref().expect("a graphics card");
        card.device
            .syncobj_timeline_signal(&[card.fence], &[1])
            .expect("the fence");
    }
}

impl Card {
    fn new(list: &GlobalList, handle: &QueueHandle<Puppet>) -> Option<Card> {
        let dmabufs = list.bind(handle, 3..=3, ()).ok()?;
        let fences: wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1 =
            list.bind(handle, 1..=1, ()).ok()?;
        let card = EGLDevice::enumerate()
            .ok()?
            .find(|device| !device.is_software() && device.render_device_path().is_ok())?;
        let node = card.render_device_path().ok()?;
        let file = OpenOptions::new().read(true).write(true).open(node).ok()?;
        let device = DrmDeviceFd::new(DeviceFd::from(std::os::fd::OwnedFd::from(file)));
        // SAFETY: nothing else in this process uses EGL, and everything stays on this thread.
        let renderer = unsafe {
            let display = EGLDisplay::new(card).ok()?;
            GlesRenderer::new(EGLContext::new(&display).ok()?).ok()?
        };
        let fence = device.create_syncobj(false).ok()?;
        let shared = device.syncobj_to_fd(fence, false).ok()?;
        let timeline = fences.import_timeline(shared.as_fd(), handle, ());
        Some(Card {
            renderer,
            device,
            fence,
            dmabufs,
            fences,
            timeline,
            drawn: Vec::new(),
        })
    }

    fn picture(
        &mut self,
        (width, height): (i32, i32),
        handle: &QueueHandle<Puppet>,
    ) -> wl_buffer::WlBuffer {
        let mut texture: GlesTexture = self
            .renderer
            .create_buffer(Fourcc::Abgr8888, Size::from((width, height)))
            .expect("a texture");
        {
            let whole = Rectangle::from_size(Size::from((width, height)));
            let mut target = self.renderer.bind(&mut texture).expect("a target");
            let mut frame = self
                .renderer
                .render(&mut target, whole.size, Transform::Normal)
                .expect("a frame");
            frame
                .clear(Color32F::from([0., 0., 1., 1.]), &[whole])
                .expect("blue");
            let done = frame.finish().expect("a picture");
            done.wait().expect("a picture");
        }
        let context = self.renderer.egl_context();
        let display = context.display().clone();
        // SAFETY: the context is made current on this thread, and the texture lives in it.
        let image = unsafe {
            context.make_current().expect("the context");
            egl::CreateImageKHR(
                display.get_display_handle().handle,
                egl::GetCurrentContext(),
                egl::GL_TEXTURE_2D,
                texture.tex_id() as usize as *mut _,
                std::ptr::null(),
            )
        };
        let dmabuf = display
            .create_dmabuf_from_image(image, Size::from((width, height)), false)
            .expect("the texture as a dmabuf");
        let params = self.dmabufs.create_params(handle, ());
        let modifier: u64 = dmabuf.format().modifier.into();
        for (index, ((plane, offset), stride)) in dmabuf
            .handles()
            .zip(dmabuf.offsets())
            .zip(dmabuf.strides())
            .enumerate()
        {
            let (high, low) = ((modifier >> 32) as u32, modifier as u32);
            params.add(plane, index as u32, offset, stride, high, low);
        }
        let buffer = params.create_immed(
            width,
            height,
            dmabuf.format().code as u32,
            zwp_linux_buffer_params_v1::Flags::empty(),
            handle,
            (),
        );
        params.destroy();
        self.drawn.push((texture, dmabuf));
        buffer
    }
}

delegate_noop!(Puppet: ignore zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1);
delegate_noop!(Puppet: ignore zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1);
delegate_noop!(Puppet: wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1);
delegate_noop!(Puppet: wp_linux_drm_syncobj_surface_v1::WpLinuxDrmSyncobjSurfaceV1);
delegate_noop!(Puppet: wp_linux_drm_syncobj_timeline_v1::WpLinuxDrmSyncobjTimelineV1);
