//! A page that shows another program's picture inside Teams: the picture is drawn, and the mouse,
//! keys, text and clipboard of the window go back to it. What drives the surface (for the web
//! vault, a headless browser) sits behind [`Source`]; the page knows only its [`Kind`].
//!
//! `core` holds every decision without GPUI so it is tested without a window; `keys` turns
//! keyboard and input-method events into surface input; `page` is the GPUI part.

mod core;
mod keys;
mod page;

use std::path::PathBuf;

use ::surface::{Input, Size};

#[cfg(test)]
pub use page::COVERED_TAG;
pub use page::{SurfacePage, SurfacePageEvent};

/// What stands behind the page, which decides how keys, clipboard and hiding work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A web page in a hidden browser: its copies are secrets, and its picture goes when the page
    /// is out of sight.
    Web,
    /// A desktop program on a hidden desktop: ordinary copies, a clipboard of its own.
    Program,
}

/// The part of a surface that takes what the user does. Dropping it ends the surface.
pub trait Source {
    fn resize(&mut self, size: Size);
    fn send(&mut self, input: Input);
    /// The files the user chose for the surface's request `id`; empty when none.
    fn files_picked(&mut self, id: u64, paths: Vec<PathBuf>);
    /// The entry the user chose from the list of request `id`; `None` when dismissed.
    fn selected(&mut self, id: u64, index: Option<usize>);
    /// Whether the page is in sight. Out of sight the surface draws no pictures but goes on
    /// running; it starts in sight.
    fn set_visible(&mut self, visible: bool);
}

/// Why the page does not show its picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cover {
    /// Teams shares the screen: the picture is replaced by a text and a button that shows it
    /// anyway.
    ScreenShare,
}
