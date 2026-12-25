//! Memory for the numbers of a large table, which costs little to get.
//!
//! The system has to clear new memory. Linux does that when a page of 4 KiB is touched for the
//! first time, which takes about as long for a large table as decoding it. With pages of
//! 2 MiB it takes a quarter of that time, but these need large blocks of memory, and many
//! systems use them only on request. So all columns of numbers share a few large blocks,
//! instead of having memory of their own for every stripe.
//!
//! Nothing is kept for later: the system gets a block back when no array uses it any more.
//!
//! Only Linux gets blocks. macOS has larger pages, and its allocator keeps some memory, so
//! that reading a second time took about a tenth longer with blocks. Windows was not measured.

use std::ops::Range;

use arrow::buffer::Buffer;
use bytes::Bytes;
use memmap2::MmapMut;

/// Columns are put into the same block until it has this size. An array keeps the memory of
/// its block in use, so a few small columns must not keep a large table.
const BLOCK: usize = 16 << 20;

/// The size of a huge page on x86-64, and on ARM with pages of 4 KiB.
const HUGE_PAGE: usize = 2 << 20;

/// Arrow recommends it for arrays.
const ALIGNMENT: usize = 64;

/// Room for the arrays of some columns, which have a known size.
pub(super) struct Memory {
    blocks: Vec<Block>,
    /// For every column its block, and the place of every array there.
    places: Vec<Option<(usize, Vec<Range<usize>>)>>,
}

impl Memory {
    /// `columns` are the bytes of the arrays of every column, or `None` if the column does not
    /// need any room. Columns do not get any where it is not worth it.
    pub(super) fn new(columns: Vec<Option<Vec<usize>>>) -> Self {
        if cfg!(target_os = "linux") {
            return Self::in_blocks(columns);
        }
        Self {
            places: vec![None; columns.len()],
            blocks: Vec::new(),
        }
    }

    /// Only blocks that are large enough to be worth it get memory.
    fn in_blocks(columns: Vec<Option<Vec<usize>>>) -> Self {
        let mut sizes: Vec<usize> = Vec::new();
        let mut shared = None;
        let places: Vec<_> = columns
            .into_iter()
            .map(|arrays| {
                let arrays = arrays?;
                let total: usize = arrays.iter().map(|n| n.next_multiple_of(ALIGNMENT)).sum();
                let block = match shared.filter(|&block: &usize| sizes[block] < BLOCK) {
                    Some(block) if total < BLOCK => block,
                    _ => {
                        sizes.push(0);
                        sizes.len() - 1
                    }
                };
                if total < BLOCK {
                    shared = Some(block);
                }
                let size = &mut sizes[block];
                let places = arrays.into_iter().map(|bytes| {
                    let start = *size;
                    *size += bytes.next_multiple_of(ALIGNMENT);
                    start..start + bytes
                });
                Some((block, places.collect()))
            })
            .collect();

        // The numbers of the blocks that get memory.
        let mut numbers = Vec::with_capacity(sizes.len());
        let mut blocks = Vec::new();
        for size in sizes {
            let block = (size >= HUGE_PAGE).then(|| Block::new(size)).flatten();
            numbers.push(block.is_some().then_some(blocks.len()));
            blocks.extend(block);
        }
        let places = places.into_iter().map(|place| {
            let (block, arrays) = place?;
            Some((numbers[block]?, arrays))
        });
        Self {
            places: places.collect(),
            blocks,
        }
    }

    /// The room for every array of every column, filled with zeros. `None` for the columns
    /// without.
    pub(super) fn rooms(&mut self) -> Vec<Option<Vec<&mut [u8]>>> {
        // The columns of a block follow each other.
        let mut rest: Vec<(usize, &mut [u8])> =
            self.blocks.iter_mut().map(|b| (0, b.bytes())).collect();
        let mut rooms = Vec::with_capacity(self.places.len());
        for place in &self.places {
            rooms.push(place.as_ref().and_then(|(block, arrays)| {
                let (position, rest) = rest.get_mut(*block)?;
                let mut take = |array: &Range<usize>| {
                    rest.split_off_mut(..array.start - *position)?;
                    *position = array.end;
                    rest.split_off_mut(..array.len())
                };
                arrays.iter().map(&mut take).collect()
            }));
        }
        rooms
    }

    /// What is in the rooms now.
    pub(super) fn into_buffers(self) -> Vec<Option<Vec<Buffer>>> {
        let blocks: Vec<Buffer> = self.blocks.into_iter().map(Block::into_buffer).collect();
        let places = self.places.into_iter().map(|place| {
            let (block, arrays) = place?;
            let block = blocks.get(block)?;
            let arrays = arrays.into_iter();
            Some(arrays.map(|a| block.slice_with_length(a.start, a.len())))
        });
        places.map(|arrays| Some(arrays?.collect())).collect()
    }
}

/// Memory from the system. It gets clear pages when they are touched for the first time.
struct Block {
    map: MmapMut,
    place: Range<usize>,
}

impl Block {
    /// `None` if there is not enough memory: a damaged file can claim any number of rows.
    fn new(size: usize) -> Option<Self> {
        // Addresses without memory cost nothing. They are for a start at a huge page.
        let map = MmapMut::map_anon(size.checked_add(HUGE_PAGE)?).ok()?;
        let address = map.as_ptr().addr();
        let start = address.next_multiple_of(HUGE_PAGE) - address;
        #[cfg(target_os = "linux")]
        {
            // Not for the rest, because a page always gets all of its memory. If the system
            // does not have huge pages, small ones do.
            let filled = start + size / HUGE_PAGE * HUGE_PAGE;
            let _ = map.advise_range(memmap2::Advice::HugePage, start, filled - start);
            let _ = map.advise_range(memmap2::Advice::NoHugePage, filled, map.len() - filled);
        }
        Some(Self {
            map,
            place: start..start + size,
        })
    }

    fn bytes(&mut self) -> &mut [u8] {
        &mut self.map[self.place.clone()]
    }

    fn into_buffer(self) -> Buffer {
        let all = Buffer::from(Bytes::from_owner(self.map));
        all.slice_with_length(self.place.start, self.place.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: usize = 1 << 20;

    fn sizes(memory: &Memory) -> Vec<usize> {
        memory.blocks.iter().map(|b| b.place.len()).collect()
    }

    #[test]
    fn arrays_get_the_bytes_of_their_rooms() {
        // Also sizes that are not a multiple of the alignment, and empty arrays.
        let columns = vec![
            Some(vec![3 * MIB, 7, 0, 65]),
            None,
            Some(vec![20 * MIB, 1]),
            Some(vec![MIB, MIB + 8]),
            Some(vec![]),
        ];
        let mut memory = Memory::in_blocks(columns.clone());
        let mut value = 0u8;
        for (arrays, rooms) in columns.iter().zip(memory.rooms()) {
            assert_eq!(arrays.is_some(), rooms.is_some());
            for (bytes, room) in arrays.iter().flatten().zip(rooms.into_iter().flatten()) {
                assert_eq!(room.len(), *bytes);
                assert!(room.iter().all(|&byte| byte == 0));
                value += 1;
                room.fill(value);
            }
        }
        value = 0;
        for (arrays, buffers) in columns.iter().zip(memory.into_buffers()) {
            assert_eq!(arrays.is_some(), buffers.is_some());
            for (bytes, buffer) in arrays.iter().flatten().zip(buffers.into_iter().flatten()) {
                assert_eq!(buffer.len(), *bytes);
                assert_eq!(buffer.as_ptr().align_offset(ALIGNMENT), 0);
                value += 1;
                assert!(buffer.iter().all(|&byte| byte == value));
            }
        }
        assert_eq!(value, 8);
    }

    #[test]
    fn a_block_holds_small_columns_or_one_large_one() {
        let columns = |sizes: &[usize]| sizes.iter().map(|&n| Some(vec![n])).collect();
        let memory = Memory::in_blocks(columns(&[9 * MIB, 40 * MIB, 9 * MIB, 5 * MIB]));
        assert_eq!(sizes(&memory), [18 * MIB, 40 * MIB, 5 * MIB]);
        // Too small to be worth it.
        let mut memory = Memory::in_blocks(columns(&[MIB, 100]));
        assert_eq!(sizes(&memory), [0usize; 0]);
        assert!(memory.rooms().iter().all(Option::is_none));
        assert!(memory.into_buffers().iter().all(Option::is_none));
        // More than there is.
        let mut memory = Memory::in_blocks(columns(&[1 << 60]));
        assert!(memory.rooms().iter().all(Option::is_none));
    }
}
