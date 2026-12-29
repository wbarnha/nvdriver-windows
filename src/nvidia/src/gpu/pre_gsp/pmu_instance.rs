//! GP107 PMU instance-page-table image (GP100 small-page layout).
//!
//! Ported from the Linux GP107 reference `instance_image`: the instance block
//! and root directory occupy the first two 4 KiB pages, followed by three
//! intermediate directories and up to two 4 KiB PTE leaf tables. The first page
//! is written to the instance block, the second to the root directory, and the
//! remaining pages after the surface address is stored; `pmu_ls_start::load`
//! drives that order through `instance_block_init`, `address_space_map` and
//! `surface_store_address`.
//!
//! Pure host-side: builds bytes into a caller buffer with no framebuffer or
//! register access.

#![forbid(unsafe_code)]

use crate::gpu::gp104_pmu_init;
use crate::gpu::pmu_bar2;

pub const PAGE: u64 = 0x1000;
/// One leaf table covers this PMU virtual-address region.
pub const REGION: u64 = 0x20_0000;
/// Largest virtual base accepted by the GP107 GP100-layout descriptor.
pub const VIRTUAL_LIMIT: u64 = 0x2000_0000;
/// The VM limit written at instance block offset `0x208`.
pub const DEFAULT_VA_LIMIT: u64 = (1u64 << 49) - 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Instance, surface or virtual base is not 4 KiB aligned.
    Misaligned,
    /// Virtual base or leaf range is outside the descriptor's limits.
    VirtualRange,
    /// Zero surface bytes, too many leaves or overflowing extent.
    Layout,
    /// Output buffer is not exactly `(5 + leaves)` pages.
    Buffer,
}

/// Leaf tables needed for `bytes` starting at `virtual_base % REGION`.
pub fn leaves(virtual_base: u64, bytes: usize) -> Result<u64, Error> {
    if bytes == 0 {
        return Err(Error::Layout);
    }
    let offset = virtual_base % REGION;
    let span = offset.checked_add(bytes as u64).ok_or(Error::Layout)?;
    Ok(span.div_ceil(REGION))
}

/// Required image length for a given virtual base and surface size.
pub fn image_bytes(virtual_base: u64, bytes: usize) -> Result<usize, Error> {
    let leaves = leaves(virtual_base, bytes)?;
    if leaves > 2 {
        return Err(Error::Layout);
    }
    usize::try_from(5 + leaves)
        .ok()
        .and_then(|pages| pages.checked_mul(PAGE as usize))
        .ok_or(Error::Layout)
}

/// Builds the GP100 small-page instance image into `image`.
///
/// `instance` is the framebuffer address of page 0, `data` the framebuffer
/// address backing `virtual_base`, and `engine_pointer` the value at instance
/// offset `0x210`. `va_limit` is stored at `0x208`.
#[allow(clippy::too_many_arguments)]
pub fn build(
    instance: u64,
    data: u64,
    virtual_base: u64,
    bytes: usize,
    engine_pointer: u64,
    va_limit: u64,
    image: &mut [u8],
) -> Result<(), Error> {
    if (instance | data | virtual_base) & (PAGE - 1) != 0 {
        return Err(Error::Misaligned);
    }
    if virtual_base >= VIRTUAL_LIMIT {
        return Err(Error::VirtualRange);
    }
    if bytes == 0 {
        return Err(Error::Layout);
    }
    let leaves = leaves(virtual_base, bytes)?;
    if leaves > 2 {
        return Err(Error::Layout);
    }
    if virtual_base / REGION + leaves > 256 {
        return Err(Error::VirtualRange);
    }
    let required = (5 + leaves as usize)
        .checked_mul(PAGE as usize)
        .ok_or(Error::Layout)?;
    if image.len() != required {
        return Err(Error::Buffer);
    }
    let store = |image: &mut [u8], offset: usize, value: u64| {
        image[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    };
    let root = instance + PAGE;
    store(image, 0x200, root | (1 << 10) | (1 << 11));
    store(image, 0x208, va_limit);
    store(image, 0x210, engine_pointer);
    for page in 1..=3u64 {
        let next = instance + (page + 1) * PAGE;
        store(image, (page * PAGE) as usize, (next >> 4) | 2);
    }
    let offset = virtual_base % REGION;
    let first_leaf = virtual_base / REGION;
    for leaf in 0..leaves {
        let entry = ((first_leaf + leaf) * 16 + 8) as usize;
        let next = instance + (5 + leaf) * PAGE;
        store(image, 4 * PAGE as usize + entry, (next >> 4) | 2);
    }
    for page in 0..bytes.div_ceil(PAGE as usize) {
        let address = data + page as u64 * PAGE;
        let index = (offset / PAGE) as usize + page;
        store(image, 5 * PAGE as usize + index * 8, (address >> 4) | 1);
    }
    Ok(())
}

/// Builds the instance image for the GP107 PMU framebuffer placement with the
/// GP107 virtual-address limit (`pmu_bar2::VA_LIMIT`) and no engine pointer.
pub fn build_gp107(
    framebuffer: &gp104_pmu_init::Framebuffer,
    image: &mut [u8],
) -> Result<(), Error> {
    build(
        framebuffer.instance,
        framebuffer.surface,
        gp104_pmu_init::SURFACE_VA,
        gp104_pmu_init::SURFACE_BYTES as usize,
        0,
        pmu_bar2::VA_LIMIT,
        image,
    )
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec;

    fn read_u64(image: &[u8], offset: usize) -> u64 {
        u64::from_le_bytes(image[offset..offset + 8].try_into().unwrap())
    }

    #[test]
    fn gp107_layout_builds_root_directories_and_520_ptes() {
        let base = 0x1000_0000u64;
        let framebuffer = gp104_pmu_init::Framebuffer::place(base, base + 0x20f000).unwrap();
        let mut image = vec![
            0u8;
            image_bytes(
                gp104_pmu_init::SURFACE_VA,
                gp104_pmu_init::SURFACE_BYTES as usize
            )
            .unwrap()
        ];
        assert_eq!(image.len(), 7 * 0x1000);
        build_gp107(&framebuffer, &mut image).unwrap();
        let instance = framebuffer.instance;
        let surface = framebuffer.surface;
        // Instance block: root pointer, GP107 VA limit, engine pointer.
        assert_eq!(
            read_u64(&image, 0x200),
            (instance + PAGE) | (1 << 10) | (1 << 11)
        );
        assert_eq!(read_u64(&image, 0x208), pmu_bar2::VA_LIMIT);
        assert_eq!(pmu_bar2::VA_LIMIT, 0x23ff_ffff);
        assert_eq!(read_u64(&image, 0x210), 0);
        // Root -> page 2 -> page 3 -> page 4 (PTE directory).
        assert_eq!(read_u64(&image, 0x1000), ((instance + 2 * PAGE) >> 4) | 2);
        assert_eq!(read_u64(&image, 0x2000), ((instance + 3 * PAGE) >> 4) | 2);
        assert_eq!(read_u64(&image, 0x3000), ((instance + 4 * PAGE) >> 4) | 2);
        // PTE directory: region index 0x4000000 / 0x200000 = 0x20, entry
        // 0x20 * 16 + 8 = 0x208 inside page 4.
        assert_eq!(read_u64(&image, 0x4208), ((instance + 5 * PAGE) >> 4) | 2);
        assert_eq!(read_u64(&image, 0x4218), ((instance + 6 * PAGE) >> 4) | 2);
        // 0x207a00 bytes = 520 4 KiB pages: 512 in page 5, 8 in page 6.
        for page in 0..512u64 {
            let address = surface + page * PAGE;
            assert_eq!(
                read_u64(&image, 0x5000 + page as usize * 8),
                (address >> 4) | 1,
                "page {page}"
            );
        }
        for page in 512..520u64 {
            let address = surface + page * PAGE;
            assert_eq!(
                read_u64(&image, 0x6000 + (page as usize - 512) * 8),
                (address >> 4) | 1,
                "page {page}"
            );
        }
        // No writes past the 520 PTEs.
        assert!(image[0x6040..].iter().all(|&byte| byte == 0));
    }

    #[test]
    fn rejects_bad_alignment_range_layout_and_buffer_sizes() {
        let mut image = vec![0u8; 7 * 0x1000];
        let build_args = |instance, data, virtual_base, bytes, image: &mut [u8]| {
            build(
                instance,
                data,
                virtual_base,
                bytes,
                0,
                DEFAULT_VA_LIMIT,
                image,
            )
        };
        assert_eq!(
            build_args(0x1000_1001, 0x1000_0000, 0x400_0000, 0x207a00, &mut image),
            Err(Error::Misaligned)
        );
        assert_eq!(
            build_args(0x1000_0000, 0x1000_0001, 0x400_0000, 0x207a00, &mut image),
            Err(Error::Misaligned)
        );
        assert_eq!(
            build_args(0x1000_0000, 0x1000_0000, 0x400_0800, 0x207a00, &mut image),
            Err(Error::Misaligned)
        );
        assert_eq!(
            build_args(
                0x1000_0000,
                0x1000_0000,
                VIRTUAL_LIMIT,
                0x207a00,
                &mut image
            ),
            Err(Error::VirtualRange)
        );
        assert_eq!(
            build_args(0x1000_0000, 0x1000_0000, 0x1fe0_0000, 0x207a00, &mut image),
            Err(Error::VirtualRange)
        );
        assert_eq!(
            build_args(0x1000_0000, 0x1000_0000, 0x400_0000, 0, &mut image),
            Err(Error::Layout)
        );
        // 0x400001 bytes starting at region offset 0 needs three leaves.
        assert_eq!(
            build_args(0x1000_0000, 0x1000_0000, 0x400_0000, 0x40_0001, &mut image),
            Err(Error::Layout)
        );
        assert_eq!(leaves(0x400_0000, 0x40_0001), Ok(3));
        assert_eq!(
            build_args(
                0x1000_0000,
                0x1000_0000,
                0x400_0000,
                0x207a00,
                &mut image[..0x6fff]
            ),
            Err(Error::Buffer)
        );
        // A non-zero region offset still needs two leaves for this surface size.
        let mut two = vec![0u8; 7 * 0x1000];
        assert_eq!(image_bytes(0x41f_0000, 0x207a00), Ok(7 * 0x1000));
        build(
            0x1000_0000,
            0x1000_0000,
            0x41f_0000,
            0x207a00,
            0,
            DEFAULT_VA_LIMIT,
            &mut two,
        )
        .unwrap();
        assert_eq!(read_u64(&two, 0x4208), ((0x1000_5000u64) >> 4) | 2);
        assert_eq!(read_u64(&two, 0x4218), ((0x1000_6000u64) >> 4) | 2);
        // Region 0x20 leaf (0x40f0000 + 0x207a00 > 0x41f0000? no: 0x41f0000 offset
        // 0x1f0000 + 0x207a00 needs two leaves; first PTE index starts at 0x1f0).
        assert_eq!(
            read_u64(&two, 0x5000 + 0x1f0 * 8),
            (0x1000_0000u64 >> 4) | 1
        );
    }
}
