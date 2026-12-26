//! The memory of the pictures, which Teams reads and this process writes.
//!
//! There are two of them: while Teams copies one, the next picture goes into the other. Each
//! remembers which part of the desktop has changed since it was filled, so only that is copied.

use std::io;
use std::os::fd::OwnedFd;

use memmap2::{MmapMut, MmapOptions};
use smithay::utils::{Physical, Rectangle, Size};

use crate::wire;

struct Shared {
    /// Never used for another one, so an answer that comes late cannot be taken for one about this.
    id: u32,
    memory: OwnedFd,
    map: MmapMut,
    free: bool,
    /// Where it is not up to date.
    missed: Option<Rectangle<i32, Physical>>,
}

pub(super) struct Buffers {
    size: Size<i32, Physical>,
    shared: Vec<Shared>,
    next: u32,
}

impl Buffers {
    pub(super) fn new() -> Buffers {
        Buffers {
            size: Size::default(),
            shared: Vec::new(),
            next: 0,
        }
    }

    /// Makes new ones when the size is another one. Teams keeps the old ones for as long as it
    /// reads them.
    pub(super) fn resize(&mut self, size: Size<i32, Physical>) -> io::Result<()> {
        if self.size == size && !self.shared.is_empty() {
            return Ok(());
        }
        self.shared.clear();
        self.size = size;
        let length = wire::picture_length(size.w as u32, size.h as u32)
            .ok_or(io::ErrorKind::InvalidInput)?;
        for _ in 0..2 {
            let memory = wire::memory(length)?;
            // SAFETY: nobody can shorten it, see `wire::memory`. Teams only reads it, and only when
            // this side does not write.
            let map = unsafe { MmapOptions::new().len(length).map_mut(&memory)? };
            self.shared.push(Shared {
                id: self.next,
                memory,
                map,
                free: true,
                missed: Some(Rectangle::from_size(size)),
            });
            self.next = self.next.wrapping_add(1);
        }
        Ok(())
    }

    /// This part of the desktop looks different now.
    pub(super) fn changed(&mut self, part: Rectangle<i32, Physical>) {
        for shared in &mut self.shared {
            shared.missed = Some(shared.missed.map_or(part, |missed| missed.merge(part)));
        }
    }

    /// Everything may look different.
    pub(super) fn everything_changed(&mut self) {
        self.changed(Rectangle::from_size(self.size));
    }

    /// Teams has copied this one.
    pub(super) fn copied(&mut self, id: u32) {
        if let Some(shared) = self.shared.iter_mut().find(|shared| shared.id == id) {
            shared.free = true;
        }
    }

    /// Whether there is one that Teams does not read just now.
    pub(super) fn any_free(&self) -> bool {
        self.shared.is_empty() || self.shared.iter().any(|shared| shared.free)
    }

    /// Fills the free one that has the least to catch up on and gives it to Teams. `read` copies a
    /// part of the picture out of the graphics card, its rows one after the other.
    pub(super) fn fill<E>(
        &mut self,
        read: impl FnOnce(Rectangle<i32, Physical>, &mut dyn FnMut(&[u8])) -> Result<(), E>,
    ) -> Result<Option<(u32, OwnedFd)>, E>
    where
        E: From<io::Error>,
    {
        let area = |shared: &&mut Shared| {
            let missed = shared.missed.unwrap_or_default();
            i64::from(missed.size.w) * i64::from(missed.size.h)
        };
        let free = self.shared.iter_mut().filter(|shared| shared.free);
        let Some(shared) = free.min_by_key(area) else {
            return Ok(None);
        };
        if let Some(part) = shared.missed {
            let (size, map) = (self.size, &mut shared.map);
            read(part, &mut |rows| copy_part(rows, part, size, map))?;
            shared.missed = None;
        }
        let memory = shared.memory.try_clone()?;
        shared.free = false;
        Ok(Some((shared.id, memory)))
    }
}

/// Puts the rows of a part of the picture where they belong. A program may leave anything in the
/// byte for transparency; nothing here is transparent.
fn copy_part(
    rows: &[u8],
    part: Rectangle<i32, Physical>,
    size: Size<i32, Physical>,
    picture: &mut [u8],
) {
    let width = part.size.w as usize * 4;
    let stride = size.w as usize * 4;
    let into = picture
        .chunks_exact_mut(stride)
        .skip(part.loc.y as usize)
        .take(part.size.h as usize);
    for (from, into) in rows.chunks_exact(width).zip(into) {
        let into = &mut into[part.loc.x as usize * 4..][..width];
        let (from, _) = from.as_chunks::<4>();
        let (into, _) = into.as_chunks_mut::<4>();
        for (from, into) in from.iter().zip(into) {
            *into = (u32::from_ne_bytes(*from) | u32::from_ne_bytes([0, 0, 0, 0xff])).to_ne_bytes();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::os::unix::fs::FileExt as _;

    use super::*;

    const SIZE: (i32, i32) = (5, 4);

    fn part(x: i32, y: i32, width: i32, height: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, y).into(), (width, height).into())
    }

    /// A desktop in one colour at a time, of which only what is asked for is copied.
    fn fill(buffers: &mut Buffers, colour: u8) -> (Option<(u32, Vec<u8>)>, i32) {
        let copied = Cell::new(0);
        let filled = buffers
            .fill(|part, put| {
                copied.set(part.size.w * part.size.h);
                put(&vec![colour; copied.get() as usize * 4]);
                io::Result::Ok(())
            })
            .unwrap();
        let picture = filled.map(|(id, memory)| {
            let mut bytes = vec![0; 5 * 4 * 4];
            std::fs::File::from(memory)
                .read_exact_at(&mut bytes, 0)
                .unwrap();
            // Whatever the program left there.
            assert!(bytes.iter().skip(3).step_by(4).all(|byte| *byte == 0xff));
            (id, bytes.into_iter().step_by(4).collect())
        });
        (picture, copied.get())
    }

    #[test]
    fn only_what_a_buffer_has_missed_is_copied() {
        let mut buffers = Buffers::new();
        buffers.resize(SIZE.into()).unwrap();
        let (first, copied) = fill(&mut buffers, 1);
        let (first, pixels) = first.unwrap();
        assert_eq!((copied, pixels), (20, vec![1; 20]));
        buffers.copied(first);

        // It has everything but the change, the other one has nothing yet.
        buffers.changed(part(1, 1, 2, 1));
        let (again, copied) = fill(&mut buffers, 2);
        let (again, pixels) = again.unwrap();
        assert_eq!((again, copied), (first, 2));
        let mut expected = vec![1; 20];
        expected[6..8].fill(2);
        assert_eq!(pixels, expected);

        // Two changes far apart count as one that holds both.
        buffers.changed(part(4, 3, 1, 1));
        let (other, copied) = fill(&mut buffers, 3);
        let (other, pixels) = other.unwrap();
        assert_ne!(other, first);
        assert_eq!((copied, pixels), (20, vec![3; 20]));
        buffers.copied(first);
        let (_, copied) = fill(&mut buffers, 4);
        assert_eq!(copied, 1, "the first change was in it already");
    }

    #[test]
    fn a_buffer_teams_reads_is_left_alone() {
        let mut buffers = Buffers::new();
        buffers.resize(SIZE.into()).unwrap();
        let (one, two) = (fill(&mut buffers, 1).0, fill(&mut buffers, 2).0);
        let (one, two) = (one.unwrap().0, two.unwrap().0);
        assert_ne!(one, two);
        assert!(!buffers.any_free() && fill(&mut buffers, 3).0.is_none());
        // Nobody ever got these.
        buffers.copied(two + 1);
        buffers.copied(u32::MAX);
        assert!(!buffers.any_free());
        buffers.copied(two);
        assert_eq!(fill(&mut buffers, 4).0.unwrap().0, two);

        // A new size begins anew, and the old ones are not mistaken for new ones.
        buffers.resize((6, 6).into()).unwrap();
        let (new, copied) = {
            let mut copied = 0;
            let filled = buffers.fill(|part, put| {
                copied = part.size.w * part.size.h;
                put(&vec![0; copied as usize * 4]);
                io::Result::Ok(())
            });
            (filled.unwrap().unwrap().0, copied)
        };
        assert_eq!(copied, 36);
        assert!(new != one && new != two);
        assert!(buffers.any_free());
        assert!(buffers.resize((0, 6).into()).is_err());
    }

    #[test]
    fn a_failed_copy_is_made_again() {
        let mut buffers = Buffers::new();
        buffers.resize(SIZE.into()).unwrap();
        let failed = buffers.fill(|_, _| Err(io::Error::from(io::ErrorKind::Other)));
        assert!(failed.is_err() && buffers.any_free());
        let (picture, copied) = fill(&mut buffers, 9);
        assert_eq!((copied, picture.unwrap().1), (20, vec![9; 20]));
    }
}
