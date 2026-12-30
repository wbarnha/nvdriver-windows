//! Post-display/console framebuffer reservation decoding for pre-GSP Stage F.
//!
//! WDDM reports the firmware/previous-owner POST framebuffer through
//! `DxgkCbAcquirePostDisplayOwnership` as `DXGK_DISPLAY_INFORMATION` (x64:
//! 0x20 bytes, `Width`/`Height`/`Pitch` at +0x00/+0x04/+0x08,
//! `ColorFormat` +0x0c, `PhysicAddress` +0x10, `TargetId` +0x18, `AcpiId`
//! +0x1c). A POST framebuffer that maps into the GPU's linear BAR1 aperture is
//! local VRAM; its visible bytes `Pitch * Height`, rounded up to 64 KiB like the
//! RM console reservation, are kept away from Windows and from the driver heap.
//! A zeroed/no-POST-display result contributes no range. Invalid geometry, or a
//! framebuffer whose place in VRAM cannot be derived because it is not inside
//! BAR1, fails closed before anything is published.
#![forbid(unsafe_code)]

use crate::mmu::gp106;
use crate::mmu::placement;
use crate::mmu::vram::Range;

/// `NV_PDISP_VGA_WORKSPACE_BASE` on Maxwell/Pascal EVO: `_nv060396rm` returns
/// `0x00619f04`, the EVO counterpart of NvDisplay's `_nv060397rm` (`0x00625f04`).
pub use crate::mmu::placement::EVO_VGA_WORKSPACE_BASE as PASCAL_EVO_VGA_WORKSPACE_BASE;

/// Console/framebuffer reservation granularity, matching the RM console rule.
pub const CONSOLE_ALIGN_BYTES: u64 = 0x10000;
/// Upper bounds rejecting corrupted POST-display metadata.
pub const MAX_DISPLAY_DIMENSION: u32 = 16_384;
pub const MAX_DISPLAY_PITCH: u32 = 1 << 20;

/// Pascal EVO display-instance memory (`DisplayInstanceMemory+0x48`,
/// `_nv037476rm`): 32 KiB, alignment 4 KiB. This is the EVO counterpart of
/// NvDisplay v03_00 `_nv037477rm` (64 KiB, alignment 8 KiB).
pub const PASCAL_EVO_DISPLAY_INSTANCE_BYTES: u64 = 0x8000;
/// Pascal EVO display heads (`OBJDISP+0x438`, `EVO_MAX_HEADS` / Pascal
/// `DisplayProfile::max_heads`).
pub const PASCAL_EVO_DISPLAY_HEADS: u32 = 4;
/// Maximum display-console reservation clamped by `_nv044084rm`: the routine
/// reads the console size from `OBJDISP+0x1068`, rejects values above
/// `0x40000`, inserts `[0, size)` when `GPU+0x990` is set, and adds the size to
/// `MemorySystem+0x1388` when `GPU+0x98e` is set. The `OBJDISP+0x1068` slot
/// binding and those GPU flags are not derived pre-GSP, so the derived
/// reserved region conservatively includes this maximum top extra; the bottom
/// `[0, size)` region is covered by `wddm_plan::VGA_DISPLAY_RANGE`.
pub const PASCAL_EVO_CONSOLE_MAX_BYTES: u64 = 0x4_0000;
/// ISO internal-heap reservation inputs from `_nv043815rm`:
/// `up(((heads << 19) + 0x4_0000), 0x1_0000)`.
pub const ISO_HEAP_BASE_BYTES: u32 = 0x4_0000;
pub const ISO_HEAP_PER_HEAD_BYTES: u32 = 0x8_0000;
pub const INTERNAL_DISPLAY_ALIGN_BYTES: u64 = 0x1_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Active POST display information has zero/invalid geometry or format.
    InvalidGeometry,
    /// Pitch*height or BAR1/range arithmetic overflowed.
    Overflow,
    /// The framebuffer is not entirely inside BAR1, so its VRAM address is
    /// unknown.
    OutsideBar1,
    /// Framebuffer range maps inside BAR1 but exceeds the reported frame buffer.
    OutsideFramebuffer,
    /// GP106/Pascal reserved-region derivation failed (for example the aligned
    /// reserved size reached `_nv043823rm`'s 1 MiB refusal).
    ReservedRegion,
    /// An essential reservation register (`0x619f04` VGA workspace or `0x2a78`
    /// fault-buffer entries) did not answer. No fallback reservation can prove
    /// it covers every supported geometry, so publication fails closed.
    UnreadableRegister,
}

/// ISO heap reservation (`_nv043815rm`) for a display engine with `heads`
/// heads, rounded up to 64 KiB exactly like the GP106/Pascal placement model.
pub const fn pascal_evo_iso_heap_bytes(heads: u32) -> u64 {
    let raw = heads
        .wrapping_mul(ISO_HEAP_PER_HEAD_BYTES)
        .wrapping_add(ISO_HEAP_BASE_BYTES) as u64;
    raw.wrapping_add(INTERNAL_DISPLAY_ALIGN_BYTES - 1) & !(INTERNAL_DISPLAY_ALIGN_BYTES - 1)
}

/// Total Pascal EVO internal display reservation: 32 KiB display-instance
/// memory plus the 4-head ISO heap (`0x24_0000`), i.e. `0x24_8000`.
pub const fn pascal_evo_internal_display_bytes() -> u64 {
    PASCAL_EVO_DISPLAY_INSTANCE_BYTES + pascal_evo_iso_heap_bytes(PASCAL_EVO_DISPLAY_HEADS)
}

/// `true` for a display register word that did not answer: all-ones bus loss or
/// a `0xbadXXXXX` PRI error signature.
pub const fn vga_register_unreadable(raw: u32) -> bool {
    raw == u32::MAX || (raw >> 20) == 0xbad
}

/// Stock `_nv044084rm` VGA-workspace extra bytes for Pascal EVO.
///
/// `_nv060370rm` reads [`PASCAL_EVO_VGA_WORKSPACE_BASE`] (`_nv060396rm`
/// returns `0x00619f04`; NvDisplay's `_nv060397rm` returns `0x00625f04`),
/// forms `base = ((reg >> 8) & 0xffffff) << 16`, and reports valid = bit 3.
/// `_nv044084rm` adds `(fb_bytes - base)` to the reserved region when it is at
/// most `0xfffff`, otherwise 64 KiB; an invalid register (bit 3 clear) or PRI
/// error word contributes 0. `fb_bytes == 0` contributes 0. The megabyte
/// rounding is checked: a framebuffer size that would overflow it fails closed.
pub const fn pascal_evo_vga_workspace_extra_bytes(fb_bytes: u64, reg: u32) -> Result<u64, Error> {
    if fb_bytes == 0 {
        return Ok(0);
    }
    let Some(rounded) = fb_bytes.checked_add(0xfffff) else {
        return Err(Error::Overflow);
    };
    Ok(placement::vga_workspace_extra_bytes(rounded >> 20, reg))
}

/// Conservative top-of-VRAM range for Pascal EVO display ownership: the
/// display-instance + 4-head ISO-heap reservation (`0x24_8000`) plus the
/// VGA-workspace extra bytes derived from `_nv044084rm`, rounded up to 64 KiB.
pub fn pascal_evo_display_range(fb_bytes: u64, vga_extra_bytes: u64) -> Result<Range, Error> {
    let bytes = pascal_evo_internal_display_bytes()
        .checked_add(vga_extra_bytes)
        .ok_or(Error::Overflow)?;
    let rounded = bytes
        .checked_add(CONSOLE_ALIGN_BYTES - 1)
        .ok_or(Error::Overflow)?
        & !(CONSOLE_ALIGN_BYTES - 1);
    if fb_bytes < rounded {
        return Err(Error::OutsideFramebuffer);
    }
    Ok(Range {
        start: fb_bytes - rounded,
        end: fb_bytes,
    })
}

/// Derives the GP106/Pascal top reserved region (`_nv044065rm` display
/// instance + `_nv044075rm` BAR1/BAR2 instance blocks and BAR2 page levels +
/// `_nv043997rm` VGA-workspace and conservative display-console extra) from the
/// fault-buffer entry count (`0x2a78`) and combines it with the 4-head ISO heap
/// reservation. The range covers the reserved region at the top of VRAM and
/// the ISO heap immediately below it; the derived reserved region is returned
/// for logging.
pub fn pascal_evo_reserved_display_range(
    fb_bytes: u64,
    fault_entries: u32,
    vga_extra_bytes: u64,
) -> Result<(Range, gp106::ReservedRegion), Error> {
    let extra = vga_extra_bytes
        .checked_add(PASCAL_EVO_CONSOLE_MAX_BYTES)
        .ok_or(Error::Overflow)?;
    let reserved = gp106::reserved_region(
        fb_bytes,
        fault_entries,
        PASCAL_EVO_DISPLAY_INSTANCE_BYTES as u32,
        extra,
    )
    .map_err(|_| Error::ReservedRegion)?;
    let total = reserved
        .size
        .checked_add(pascal_evo_iso_heap_bytes(PASCAL_EVO_DISPLAY_HEADS))
        .ok_or(Error::Overflow)?;
    if fb_bytes < total {
        return Err(Error::OutsideFramebuffer);
    }
    Ok((
        Range {
            start: fb_bytes - total,
            end: fb_bytes,
        },
        reserved,
    ))
}

/// Conservative top-of-VRAM range covering the Pascal EVO display-instance and
/// ISO-heap reservations without a VGA-workspace contribution. Stock GP106
/// placement puts DisplayInstanceMemory at the top of the reserved region with
/// BAR page tables below it and the ISO heap in the internal heap; without
/// those placement inputs this model reserves one contiguous top range for the
/// WDDM budget and driver-heap exclusion. [`pascal_evo_display_range`] adds the
/// EVO VGA-workspace extra derived from register `0x619f04`.
pub fn pascal_evo_internal_display_range(fb_bytes: u64) -> Result<Range, Error> {
    pascal_evo_display_range(fb_bytes, 0)
}

/// Subset of WDDM `DXGK_DISPLAY_INFORMATION` needed to derive a VRAM range.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PostDisplayInfo {
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub color_format: u32,
    pub physical_address: u64,
}

impl PostDisplayInfo {
    /// All fields zero: dxgkrnl reports no representable POST framebuffer.
    pub const fn absent(&self) -> bool {
        self.width == 0
            && self.height == 0
            && self.pitch == 0
            && self.color_format == 0
            && self.physical_address == 0
    }

    /// Reserved console bytes (`Pitch * Height` rounded up to 64 KiB), or 0
    /// for an absent framebuffer. Partial/zeroed active metadata is rejected.
    pub fn reservation_bytes(&self) -> Result<u64, Error> {
        if self.absent() {
            return Ok(0);
        }
        if self.width == 0
            || self.height == 0
            || self.pitch == 0
            || self.color_format == 0
            || self.physical_address == 0
            || self.width > MAX_DISPLAY_DIMENSION
            || self.height > MAX_DISPLAY_DIMENSION
            || self.pitch < self.width
            || self.pitch > MAX_DISPLAY_PITCH
        {
            return Err(Error::InvalidGeometry);
        }
        let raw = u64::from(self.pitch)
            .checked_mul(u64::from(self.height))
            .ok_or(Error::Overflow)?;
        let rounded = raw
            .checked_add(CONSOLE_ALIGN_BYTES - 1)
            .ok_or(Error::Overflow)?
            & !(CONSOLE_ALIGN_BYTES - 1);
        Ok(rounded)
    }

    /// Converts the POST framebuffer physical address into a local VRAM range
    /// through the linear BAR1 window `[bar1_phys, bar1_phys + bar1_bytes)`.
    /// The caller has checked that BAR1 is in physical mode. Without a POST
    /// framebuffer this is `Ok(None)`. The system reported this framebuffer for
    /// this adapter, so one that is not inside BAR1 is still scanned out from an
    /// unknown place in VRAM: it fails closed, as do invalid geometry and a
    /// range beyond `fb_bytes`.
    pub fn vram_range(
        &self,
        bar1_phys: u64,
        bar1_bytes: u64,
        fb_bytes: u64,
    ) -> Result<Option<Range>, Error> {
        let size = self.reservation_bytes()?;
        if size == 0 {
            return Ok(None);
        }
        let bar1_end = bar1_phys.checked_add(bar1_bytes).ok_or(Error::Overflow)?;
        if self.physical_address < bar1_phys || self.physical_address >= bar1_end {
            return Err(Error::OutsideBar1);
        }
        let physical_end = self
            .physical_address
            .checked_add(size)
            .ok_or(Error::Overflow)?;
        if physical_end > bar1_end {
            return Err(Error::OutsideBar1);
        }
        let start = self.physical_address - bar1_phys;
        let end = start.checked_add(size).ok_or(Error::Overflow)?;
        if end > fb_bytes {
            return Err(Error::OutsideFramebuffer);
        }
        Ok(Some(Range { start, end }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FOUR_GIB: u64 = 4 << 30;
    const BAR1_PA: u64 = 0x5000_0000;
    const BAR1_BYTES: u64 = 256 << 20;

    fn display(width: u32, height: u32, pitch: u32, phys: u64) -> PostDisplayInfo {
        PostDisplayInfo {
            width,
            height,
            pitch,
            color_format: 22, // D3DDDIFMT_X8R8G8B8
            physical_address: phys,
        }
    }

    #[test]
    fn absent_and_invalid_post_display_metadata() {
        let absent = PostDisplayInfo::default();
        assert!(absent.absent());
        assert_eq!(absent.reservation_bytes(), Ok(0));
        assert_eq!(absent.vram_range(BAR1_PA, BAR1_BYTES, FOUR_GIB), Ok(None));

        for bad in [
            display(0, 1080, 7680, BAR1_PA + 0x1000),
            display(1920, 0, 7680, BAR1_PA + 0x1000),
            display(1920, 1080, 0, BAR1_PA + 0x1000),
            display(1920, 1080, 7680, 0),
            display(1920, 1080, 1919, BAR1_PA + 0x1000),
            display(MAX_DISPLAY_DIMENSION + 1, 1080, 7680, BAR1_PA + 0x1000),
            display(1920, 1080, MAX_DISPLAY_PITCH + 1, BAR1_PA + 0x1000),
        ] {
            assert_eq!(bad.reservation_bytes(), Err(Error::InvalidGeometry));
        }
        let mut no_format = display(1920, 1080, 7680, BAR1_PA + 0x1000);
        no_format.color_format = 0;
        assert_eq!(no_format.reservation_bytes(), Err(Error::InvalidGeometry));
    }

    #[test]
    fn console_bytes_round_to_64k_and_map_through_bar1() {
        // 1920x1080 at pitch 7680 = 0x7e9000; rounded up = 0x7f0000.
        let info = display(1920, 1080, 7680, BAR1_PA + 0x0100_0000);
        assert_eq!(info.reservation_bytes(), Ok(0x7f_0000));
        assert_eq!(
            info.vram_range(BAR1_PA, BAR1_BYTES, FOUR_GIB),
            Ok(Some(Range {
                start: 0x0100_0000,
                end: 0x017f_0000,
            }))
        );
        // Outside BAR1 (another BAR of this adapter, say) the VRAM address is
        // unknown, so the framebuffer cannot be protected.
        assert_eq!(
            display(1920, 1080, 7680, 0x1_0000_0000).vram_range(BAR1_PA, BAR1_BYTES, FOUR_GIB),
            Err(Error::OutsideBar1)
        );
        // Right at BAR1's end is outside (half-open interval).
        assert_eq!(
            display(1920, 1080, 7680, BAR1_PA + BAR1_BYTES)
                .vram_range(BAR1_PA, BAR1_BYTES, FOUR_GIB),
            Err(Error::OutsideBar1)
        );
    }

    #[test]
    fn pascal_evo_internal_display_reservations_cover_instance_and_iso_heap() {
        assert_eq!(pascal_evo_iso_heap_bytes(0), 0x4_0000);
        assert_eq!(pascal_evo_iso_heap_bytes(1), 0xc_0000);
        assert_eq!(pascal_evo_iso_heap_bytes(4), 0x24_0000);
        assert_eq!(PASCAL_EVO_DISPLAY_INSTANCE_BYTES, 0x8000);
        assert_eq!(pascal_evo_internal_display_bytes(), 0x24_8000);
        // The 32 KiB instance + 0x240000 ISO heap is rounded to 64 KiB.
        assert_eq!(
            pascal_evo_internal_display_range(FOUR_GIB),
            Ok(Range {
                start: FOUR_GIB - 0x25_0000,
                end: FOUR_GIB,
            })
        );
        assert_eq!(
            pascal_evo_internal_display_range(0x24_ffff),
            Err(Error::OutsideFramebuffer)
        );
    }

    #[test]
    fn pascal_evo_vga_workspace_register_derivation_matches_stock() {
        assert_eq!(PASCAL_EVO_VGA_WORKSPACE_BASE, 0x61_9f04);
        assert!(vga_register_unreadable(u32::MAX));
        assert!(vga_register_unreadable(0xbadf_1238));
        assert!(vga_register_unreadable(0xbad0_0000));
        assert!(!vga_register_unreadable(0));

        // 4 GiB FB, valid workspace base at fb - 256 KiB.
        let reg_256k = (((FOUR_GIB - 0x4_0000) >> 16) as u32) << 8 | 0x8;
        assert_eq!(
            pascal_evo_vga_workspace_extra_bytes(FOUR_GIB, reg_256k),
            Ok(0x4_0000)
        );
        // Invalid bit 3, PRI error word, and zero FB contribute nothing.
        assert_eq!(
            pascal_evo_vga_workspace_extra_bytes(FOUR_GIB, reg_256k & !0x8),
            Ok(0)
        );
        assert_eq!(
            pascal_evo_vga_workspace_extra_bytes(FOUR_GIB, 0xbadf_1238),
            Ok(0)
        );
        assert_eq!(pascal_evo_vga_workspace_extra_bytes(0, reg_256k), Ok(0));
        // diff > 0xfffff (base at fb - 1 MiB) and out-of-range base wrap both
        // clamp to 64 KiB.
        let reg_1m = (((FOUR_GIB - 0x10_0000) >> 16) as u32) << 8 | 0x8;
        assert_eq!(
            pascal_evo_vga_workspace_extra_bytes(FOUR_GIB, reg_1m),
            Ok(0x1_0000)
        );
        let reg_oob = (((FOUR_GIB + 0x10_0000) >> 16) as u32) << 8 | 0x8;
        assert_eq!(
            pascal_evo_vga_workspace_extra_bytes(FOUR_GIB, reg_oob),
            Ok(0x1_0000)
        );
        // The megabyte rounding is checked.
        assert_eq!(
            pascal_evo_vga_workspace_extra_bytes(u64::MAX, reg_256k),
            Err(Error::Overflow)
        );

        // The combined display range adds the VGA extra and rounds to 64 KiB
        // (0x248000 + 0x40000 = 0x288000 -> 0x290000; 0x248000 + 0x12345 ->
        // 0x260000). This helper is only used for the legacy internal-display
        // budget; Stage F publication uses the reserved-region chain below.
        assert_eq!(
            pascal_evo_display_range(FOUR_GIB, 0x4_0000),
            Ok(Range {
                start: FOUR_GIB - 0x29_0000,
                end: FOUR_GIB,
            })
        );
        assert_eq!(
            pascal_evo_display_range(FOUR_GIB, 0x12345),
            Ok(Range {
                start: FOUR_GIB - 0x26_0000,
                end: FOUR_GIB,
            })
        );
        assert_eq!(
            pascal_evo_display_range(0x29_0000 - 1, 0x4_0000),
            Err(Error::OutsideFramebuffer)
        );
        assert_eq!(
            pascal_evo_display_range(FOUR_GIB, u64::MAX),
            Err(Error::Overflow)
        );
    }

    #[test]
    fn pascal_evo_reserved_display_range_uses_gp106_reserved_chain() {
        // Display prefix 0x8000 (EVO _nv037476rm) + BAR1/BAR2 blocks + BAR2
        // levels with no hidden window: pre-init 0x1e000 -> 0x20000 aligned;
        // the conservative 0x40000 console top extra makes 0x60000 reserved,
        // and the 4-head ISO heap 0x240000 gives a 0x2a0000 top range.
        for (fb_bytes, start) in [
            (2u64 << 30, (2u64 << 30) - 0x2a_0000),
            (FOUR_GIB, FOUR_GIB - 0x2a_0000),
        ] {
            let (range, reserved) = pascal_evo_reserved_display_range(fb_bytes, 0, 0).unwrap();
            assert_eq!(reserved.hidden_bytes, 0);
            assert_eq!(reserved.size, 0x6_0000);
            assert_eq!(reserved.base, fb_bytes - 0x6_0000);
            assert_eq!(
                range,
                Range {
                    start,
                    end: fb_bytes
                }
            );
        }
        assert_eq!(
            pascal_evo_reserved_display_range(0x2a_0000 - 1, 0, 0),
            Err(Error::OutsideFramebuffer)
        );

        // 0x1000 fault-buffer entries -> 0x20000 hidden window (17 tables),
        // pre-init 0x1f000 -> 0x20000 aligned; VGA extra 0x40000 plus console
        // 0x40000 adds to 0xa0000, so the combined range is 0x2e0000.
        let (range, reserved) =
            pascal_evo_reserved_display_range(FOUR_GIB, 0x1000, 0x4_0000).unwrap();
        assert_eq!(reserved.hidden_bytes, 0x2_0000);
        assert_eq!(reserved.levels.table_count, 17);
        assert_eq!(reserved.size, 0xa_0000);
        assert_eq!(reserved.base, FOUR_GIB - 0xa_0000);
        assert_eq!(
            range,
            Range {
                start: FOUR_GIB - 0x2e_0000,
                end: FOUR_GIB,
            }
        );

        // A larger hidden BAR2 window requires additional page tables:
        // 0x40000 entries -> 0x800000 hidden bytes (20 tables), pre-init
        // 0x22000 -> 0x30000 aligned; console 0x40000 -> 0x70000 reserved,
        // plus ISO heap 0x240000 -> 0x2b0000 combined (also on 2 GiB).
        for fb_bytes in [2u64 << 30, FOUR_GIB] {
            let (range, reserved) =
                pascal_evo_reserved_display_range(fb_bytes, 0x40000, 0).unwrap();
            assert_eq!(reserved.hidden_bytes, 0x80_0000);
            assert_eq!(reserved.levels.table_count, 20);
            assert_eq!(reserved.pre_init.size, 0x22_000);
            assert_eq!(reserved.size, 0x7_0000);
            assert_eq!(reserved.base, fb_bytes - 0x7_0000);
            assert_eq!(
                range,
                Range {
                    start: fb_bytes - 0x2b_0000,
                    end: fb_bytes,
                }
            );
        }

        // VGA extras around the 1 MiB reserved-region limit (console max
        // 0x40000 is already included): 0x40000 -> 0xa0000 reserved,
        // 0x90000 -> 0xf0000 reserved (0x330000 combined, proving the limit
        // applies only to the reserved region, not the ISO heap).
        for (vga_extra, reserved_size, total) in [
            (0u64, 0x6_0000u64, 0x2a_0000u64),
            (0x4_0000, 0xa_0000, 0x2e_0000),
            (0x9_0000, 0xf_0000, 0x33_0000),
        ] {
            let (range, reserved) =
                pascal_evo_reserved_display_range(FOUR_GIB, 0, vga_extra).unwrap();
            assert_eq!(reserved.size, reserved_size, "vga extra {vga_extra:#x}");
            assert_eq!(
                range,
                Range {
                    start: FOUR_GIB - total,
                    end: FOUR_GIB,
                }
            );
        }
        // At and above the limit: reserved size reaches 0x100000 (with
        // 0xa0000 VGA extra) or 0x150000 (with 0xf0000) and is refused.
        for vga_extra in [0xa_0000u64, 0xf_0000] {
            assert_eq!(
                pascal_evo_reserved_display_range(FOUR_GIB, 0, vga_extra),
                Err(Error::ReservedRegion),
                "vga extra {vga_extra:#x}"
            );
        }
        // A large hidden window whose page tables push the aligned reserved
        // region to >= 1 MiB is refused rather than wrapped into a small region.
        assert_eq!(
            pascal_evo_reserved_display_range(FOUR_GIB, 0x1000000, 0),
            Err(Error::ReservedRegion)
        );
        assert_eq!(
            pascal_evo_reserved_display_range(FOUR_GIB, 0, u64::MAX),
            Err(Error::Overflow)
        );
        assert_eq!(
            pascal_evo_reserved_display_range(u64::MAX, 0, 0),
            Err(Error::ReservedRegion)
        );
    }

    #[test]
    fn console_range_crossing_bar1_or_vram_fails_closed() {
        // Starts inside BAR1 but its rounded reservation crosses BAR1's end.
        let crossing = display(1920, 1080, 7680, BAR1_PA + BAR1_BYTES - 0x1000);
        assert_eq!(
            crossing.vram_range(BAR1_PA, BAR1_BYTES, FOUR_GIB),
            Err(Error::OutsideBar1)
        );
        // Maps inside BAR1 but exceeds the reported VRAM size.
        let beyond_vram = display(1920, 1080, 7680, BAR1_PA + 0x0100_0000);
        assert_eq!(
            beyond_vram.vram_range(BAR1_PA, BAR1_BYTES, 0x0120_0000),
            Err(Error::OutsideFramebuffer)
        );
        assert_eq!(
            display(1920, 1080, 7680, u64::MAX - 0x80).vram_range(
                u64::MAX - 0x100,
                0x200,
                FOUR_GIB
            ),
            Err(Error::Overflow)
        );
    }
}
