//! Post-display/console framebuffer reservation decoding for pre-GSP Stage F.
//!
//! WDDM reports the firmware/previous-owner POST framebuffer through
//! `DxgkCbAcquirePostDisplayOwnership` as `DXGK_DISPLAY_INFORMATION` (x64:
//! 0x20 bytes, `Width`/`Height`/`Pitch` at +0x00/+0x04/+0x08,
//! `ColorFormat` +0x0c, `PhysicAddress` +0x10, `TargetId` +0x18, `AcpiId`
//! +0x1c). A POST framebuffer that maps into the GPU's linear BAR1 aperture is
//! local VRAM; its visible bytes `Pitch * Height`, rounded up to 64 KiB like the
//! RM console reservation, are kept out of the Windows local segment budget.
//! A zeroed/no-POST-display result contributes no range. Invalid geometry or a
//! range that leaves BAR1/VRAM fails closed before any budget is published.
#![forbid(unsafe_code)]

use crate::mmu::vram::Range;

/// Console/framebuffer reservation granularity, matching the RM console rule.
pub const CONSOLE_ALIGN_BYTES: u64 = 0x10000;
/// Upper bounds rejecting corrupted POST-display metadata.
pub const MAX_DISPLAY_DIMENSION: u32 = 16_384;
pub const MAX_DISPLAY_PITCH: u32 = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Active POST display information has zero/invalid geometry or format.
    InvalidGeometry,
    /// Pitch*height or BAR1/range arithmetic overflowed.
    Overflow,
    /// Framebuffer starts inside BAR1 but its reservation crosses BAR1's end.
    OutsideBar1,
    /// Framebuffer range maps inside BAR1 but exceeds the reported frame buffer.
    OutsideFramebuffer,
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
    /// when it maps into the linear BAR1 window `[bar1_phys, bar1_phys +
    /// bar1_bytes)`. A framebuffer outside BAR1 (e.g. system memory or no POST
    /// device) returns `Ok(None)`. Invalid geometry or a reservation crossing
    /// BAR1/`fb_bytes` fails closed.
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
            return Ok(None);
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
        // A framebuffer outside BAR1 is system memory (or not a POST GPU).
        assert_eq!(
            display(1920, 1080, 7680, 0x1_0000_0000).vram_range(BAR1_PA, BAR1_BYTES, FOUR_GIB),
            Ok(None)
        );
        // Right at BAR1's end is outside (half-open interval).
        assert_eq!(
            display(1920, 1080, 7680, BAR1_PA + BAR1_BYTES)
                .vram_range(BAR1_PA, BAR1_BYTES, FOUR_GIB),
            Ok(None)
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
