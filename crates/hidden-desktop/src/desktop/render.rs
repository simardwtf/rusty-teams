//! Draws the desktop without a screen, with the graphics card or in software, and reads back what
//! has changed.
//!
//! Only the card's render node is opened, never the device that drives a screen.

use std::fs::OpenOptions;
use std::io;
use std::os::fd::OwnedFd;
use std::path::PathBuf;

use smithay::backend::allocator::Fourcc;
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::format::FormatSet;
use smithay::backend::drm::{DrmDeviceFd, DrmNode};
use smithay::backend::egl::{EGLContext, EGLDevice, EGLDisplay};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::gles::{Capability, GlesError, GlesRenderer, GlesTexture, ffi};
use smithay::backend::renderer::{
    Bind as _, Color32F, ExportMem as _, ImportDma as _, Offscreen as _,
};
use smithay::utils::{DeviceFd, Physical, Rectangle, Size, Transform};

use super::area::Area;
use super::scene::Scene;

/// Where no window is.
const BACKGROUND: Color32F = Color32F::BLACK;

/// The graphics are gone, or something went so wrong that they have to be set up anew.
#[derive(Debug, thiserror::Error)]
pub(super) enum Lost {
    #[error("{0}")]
    Egl(#[from] smithay::backend::egl::Error),
    #[error("{0}")]
    Gles(#[from] GlesError),
    #[error("{0}")]
    Memory(#[from] io::Error),
    #[error("a test said so")]
    Told,
}

/// What draws: a card by its render node, or `None` for the software renderer.
pub(super) type Card = Option<PathBuf>;

pub(super) struct Graphics {
    card: Card,
    renderer: GlesRenderer,
    target: Option<Target>,
}

/// Where the picture is drawn.
struct Target {
    texture: GlesTexture,
    size: Size<i32, Physical>,
    scale: f64,
    changes: OutputDamageTracker,
    /// Whether it holds the last picture. Then only what has changed is drawn.
    drawn: bool,
}

impl Graphics {
    /// The first card that works, otherwise the software renderer.
    pub(super) fn open() -> Option<Graphics> {
        let devices: Vec<EGLDevice> = EGLDevice::enumerate().ok()?.collect();
        let cards = devices.iter().filter(|device| !device.is_software());
        let software = devices.iter().filter(|device| device.is_software());
        cards
            .chain(software)
            .find_map(|device| match Graphics::with(device) {
                Ok(graphics) => Some(graphics),
                Err(error) => {
                    log::warn!("one way to draw does not work: {error}");
                    None
                }
            })
    }

    /// The same one again: the programs' pictures are in its memory.
    pub(super) fn reopen(card: &Card) -> Result<Graphics, Lost> {
        let device = EGLDevice::enumerate()?
            .find(|device| card_of(device).is_ok_and(|found| found == *card));
        Graphics::with(&device.ok_or(io::Error::from(io::ErrorKind::NotFound))?)
    }

    fn with(device: &EGLDevice) -> Result<Graphics, Lost> {
        let card = card_of(device)?;
        // SAFETY: everything EGL happens on this thread, and nothing else in this process uses it.
        let renderer = unsafe {
            let display = EGLDisplay::new(device.clone())?;
            let context = EGLContext::new(&display)?;
            // Not the messages for people who write drivers.
            let able = GlesRenderer::supported_capabilities(&context)?
                .into_iter()
                .filter(|able| *able != Capability::Debug);
            GlesRenderer::with_capabilities(context, able)?
        };
        Ok(Graphics {
            card,
            renderer,
            target: None,
        })
    }

    pub(super) fn card(&self) -> &Card {
        &self.card
    }

    /// The card for programs that draw with it, and the formats it understands.
    pub(super) fn node(&self) -> Option<(DrmNode, FormatSet)> {
        let node = DrmNode::from_path(self.card.as_ref()?).ok()?;
        Some((node, self.renderer.dmabuf_formats()))
    }

    /// The card for fences.
    pub(super) fn fences(&self) -> Option<DrmDeviceFd> {
        let path = self.card.as_ref()?;
        let node = OpenOptions::new().read(true).write(true).open(path).ok()?;
        Some(DrmDeviceFd::new(DeviceFd::from(OwnedFd::from(node))))
    }

    /// Whether a program's picture in the memory of the card can be shown.
    pub(super) fn can_show(&mut self, picture: &Dmabuf) -> bool {
        self.renderer.import_dmabuf(picture, None).is_ok()
    }

    /// Whether nothing is wrong with the graphics themselves.
    pub(super) fn work(&mut self) -> bool {
        let fine = self.renderer.with_context(|gl| {
            // SAFETY: two questions about the state of the current context.
            unsafe {
                gl.GetError();
                !gl.GetGraphicsResetStatus.is_loaded()
                    || gl.GetGraphicsResetStatus() == ffi::NO_ERROR
            }
        });
        fine.unwrap_or(false)
    }

    /// Draws what has changed since the last time, and says in which part of the picture that is.
    pub(super) fn draw(
        &mut self,
        area: &Area,
        scene: &Scene,
    ) -> Result<Option<Rectangle<i32, Physical>>, Lost> {
        let (size, scale) = (area.pixels, area.scale());
        let fits = |target: &Target| target.size == size && target.scale == scale;
        if !self.target.as_ref().is_some_and(fits) {
            self.target = None;
            let pixels = (size.w, size.h).into();
            self.target = Some(Target {
                texture: self.renderer.create_buffer(Fourcc::Abgr8888, pixels)?,
                size,
                scale,
                changes: OutputDamageTracker::new(size, scale, Transform::Normal),
                drawn: false,
            });
        }
        let elements = scene.elements(&mut self.renderer);
        let Some(target) = &mut self.target else {
            return Ok(None);
        };
        let age = usize::from(target.drawn);
        let mut framebuffer = self.renderer.bind(&mut target.texture)?;
        let result = target
            .changes
            .render_output(
                &mut self.renderer,
                &mut framebuffer,
                age,
                &elements,
                BACKGROUND,
            )
            .map_err(|error| match error {
                smithay::backend::renderer::damage::Error::Rendering(error) => Lost::Gles(error),
                error => Lost::Memory(io::Error::other(error.to_string())),
            })?;
        target.drawn = true;
        let changed = result.damage.map(|parts| parts.iter().copied());
        Ok(changed.and_then(|parts| parts.reduce(|all, part| all.merge(part))))
    }

    /// Copies a part of the picture out of the graphics card: gives its rows to `put`, one after
    /// the other, blue first. Waits until the card has drawn it.
    pub(super) fn read(
        &mut self,
        part: Rectangle<i32, Physical>,
        put: &mut dyn FnMut(&[u8]),
    ) -> Result<(), Lost> {
        let Some(target) = &mut self.target else {
            return Err(io::Error::from(io::ErrorKind::NotFound).into());
        };
        let framebuffer = self.renderer.bind(&mut target.texture)?;
        let part = Rectangle::new(
            (part.loc.x, part.loc.y).into(),
            (part.size.w, part.size.h).into(),
        );
        let copied = self
            .renderer
            .copy_framebuffer(&framebuffer, part, Fourcc::Argb8888)?;
        put(self.renderer.map_texture(&copied)?);
        Ok(())
    }
}

/// How the device is found again.
fn card_of(device: &EGLDevice) -> Result<Card, smithay::backend::egl::Error> {
    if device.is_software() {
        Ok(None)
    } else {
        device.render_device_path().map(Some)
    }
}
