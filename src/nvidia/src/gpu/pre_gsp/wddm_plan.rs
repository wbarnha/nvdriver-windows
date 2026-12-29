//! Stage F (WDDM publication) read-only memory-plan scaffolding for pre-GSP Pascal.
//!
//! Turns the read-only `PreGspStateProbe` VRAM report and the BAR1 size into the
//! memory accounting the WDDM adapter publication path will need (`fb_bytes`,
//! local span, driver-own division, system aperture). The pre-GSP Pascal
//! division of video memory is not final yet (the existing `segments::division`
//! formula is the GSP-era one), so those fields are exposed as references and
//! the plan reports an upper bound for Windows' local segment after reserving
//! the bytes the pre-GSP boot owns. No hardware access, allocation or WDDM
//! publication happens here.

#![forbid(unsafe_code)]

use super::state_probe::PreGspStateProbe;
use crate::segments;
use nv_win_abi::NvStatus;

/// Minimum remaining local-segment budget accepted by the scaffold check.
pub const MIN_WINDOWS_LOCAL_BYTES: u64 = 256 << 20;
/// GP107 pre-GSP VRAM reserve kept out of the Windows local segment: 256 MiB
/// (Linux GP107 sees 3840 MiB on a 4 GiB board for the same reserve).
pub const GP107_RESERVED_BYTES: u64 = 256 << 20;

/// Segment flags of the legacy/modern discrete descriptor (coherent aperture,
/// cache coherent, preserved during standby, non-local budget group).
pub const SEGMENT_APERTURE_FLAGS: u32 = 0x0010_0091;
/// Local video-memory segment flags (local budget group, 64 KiB pages).
pub const SEGMENT_LOCAL_FLAGS: u32 = 0x0008_0800;
/// Added to the local segment when a BAR1 CPU host aperture exists.
pub const SEGMENT_HOST_APERTURE_FLAG: u32 = 0x0000_2000;

/// Query-adapter-info segment descriptor layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentFormat {
    /// Type 2: 0x38-byte legacy descriptor (WDDM 1.x).
    LegacyV2,
    /// Type 5: 0x48-byte legacy descriptor (WDDM 2.x, no host aperture).
    LegacyV3,
    /// Type 11: 0x58-byte descriptor with the CPU host aperture fields.
    Modern,
}

impl SegmentFormat {
    pub const fn stride(self) -> usize {
        match self {
            Self::LegacyV2 => 0x38,
            Self::LegacyV3 => 0x48,
            Self::Modern => 0x58,
        }
    }

    pub const fn header_size(self) -> usize {
        match self {
            Self::Modern => 0x28,
            _ => 0x20,
        }
    }
}

/// Provisional Pascal segment budgets for the future publication path.
///
/// The local size is the reserved-aware upper bound aligned down to 64 KiB;
/// the coherent aperture uses the existing default (8 GiB) until the stock
/// Pascal value is measured. Flags follow the 621 discrete descriptor layout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SegmentPlan {
    pub aperture_bytes: u64,
    pub aperture_flags: u32,
    pub local_bytes: u64,
    pub local_flags: u32,
    pub host_aperture: Option<segments::HostAperture>,
}

impl SegmentPlan {
    /// Writes one zero-based segment descriptor in the requested format,
    /// preserving reserved/stride fields as the 621 writers do. Legacy
    /// formats never export the CPU host aperture.
    pub fn write_segment(
        &self,
        index: u32,
        format: SegmentFormat,
        out: &mut [u8],
    ) -> Result<(), NvStatus> {
        if index >= segments::COUNT || out.len() < format.stride() {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let (flags, size, limit, cpu, pages) = match index + 1 {
            segments::APERTURE => (
                self.aperture_flags,
                self.aperture_bytes,
                self.aperture_bytes,
                0,
                None,
            ),
            segments::LOCAL => {
                let host = match format {
                    SegmentFormat::Modern => self.host_aperture,
                    _ => None,
                };
                (
                    if host.is_some() {
                        self.local_flags | SEGMENT_HOST_APERTURE_FLAG
                    } else {
                        self.local_flags & !SEGMENT_HOST_APERTURE_FLAG
                    },
                    self.local_bytes,
                    0,
                    host.map_or(0, |h| h.physical),
                    host.map(|h| h.pages),
                )
            }
            _ => return Err(NvStatus::INVALID_ARGUMENT),
        };
        match format {
            SegmentFormat::LegacyV2 | SegmentFormat::LegacyV3 => {
                let version3 = format == SegmentFormat::LegacyV3;
                let (base, flag_offset, mask) = if version3 {
                    (8, 0, 0x7ff)
                } else {
                    (0, 0x30, 0x3ff)
                };
                out[base..base + 8].fill(0);
                out[base + 8..base + 16].copy_from_slice(&cpu.to_le_bytes());
                out[base + 16..base + 24].copy_from_slice(&size.to_le_bytes());
                out[base + 24..base + 28].fill(0);
                out[base + 40..base + 48].copy_from_slice(&limit.to_le_bytes());
                if version3 {
                    out[0x38..0x40].fill(0);
                }
                let saved =
                    u32::from_le_bytes(out[flag_offset..flag_offset + 4].try_into().unwrap());
                out[flag_offset..flag_offset + 4]
                    .copy_from_slice(&((saved & !mask) | (flags & mask)).to_le_bytes());
            }
            SegmentFormat::Modern => {
                let saved = u32::from_le_bytes(out[0..4].try_into().unwrap());
                out[..4].copy_from_slice(&((saved & !0x001f_3fff) | flags).to_le_bytes());
                out[8..16].fill(0);
                out[0x10..0x18].copy_from_slice(&size.to_le_bytes());
                out[0x18..0x20].copy_from_slice(&limit.to_le_bytes());
                out[0x20..0x28].fill(0);
                out[0x28..0x30].copy_from_slice(&cpu.to_le_bytes());
                if let Some(pages) = pages {
                    out[0x30..0x34].copy_from_slice(&pages.to_le_bytes());
                }
                out[0x38..0x3c].fill(0);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The probe could not decode a usable VRAM size from `0x100ce0`.
    VramUnknown,
    /// No BAR1 resource was reported.
    Bar1Missing,
    /// Video memory minus the pre-GSP reservations leaves too little for Windows.
    VramTooSmall,
}

/// Memory accounting for the future Pascal WDDM publication.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WddmMemoryPlan {
    /// Usable VRAM decoded from `0x100ce0`.
    pub fb_bytes: u64,
    /// Bytes reserved by the pre-GSP boot path (caller-supplied inventory).
    pub reserved_bytes: u64,
    /// Upper bound for Windows' local segment: `fb_bytes - reserved_bytes`.
    pub windows_local_upper_bound: u64,
    pub bar1_bytes: u64,
    /// GSP-era reference values; the pre-GSP division still needs REA.
    pub reference_local_span: u64,
    pub reference_division_own: u64,
    pub reference_division_end: u64,
    /// Default coherent aperture when no measured size exists.
    pub default_system_aperture: u64,
}

impl WddmMemoryPlan {
    /// Derives the provisional Pascal segment budgets from this memory plan.
    pub const fn segments(&self, host_aperture: Option<segments::HostAperture>) -> SegmentPlan {
        let local_bytes = self.windows_local_upper_bound & !0xffff;
        SegmentPlan {
            aperture_bytes: self.default_system_aperture,
            aperture_flags: SEGMENT_APERTURE_FLAGS,
            local_bytes,
            local_flags: SEGMENT_LOCAL_FLAGS,
            host_aperture,
        }
    }
}

/// Values the pre-GSP publication path applies to the adapter and RM state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PublicationPlan {
    pub memory: WddmMemoryPlan,
    pub segments: SegmentPlan,
    pub system_memory_bytes: u64,
}

impl PublicationPlan {
    pub const EMPTY: Self = Self {
        memory: WddmMemoryPlan {
            fb_bytes: 0,
            reserved_bytes: 0,
            windows_local_upper_bound: 0,
            bar1_bytes: 0,
            reference_local_span: 0,
            reference_division_own: 0,
            reference_division_end: 0,
            default_system_aperture: 0,
        },
        segments: SegmentPlan {
            aperture_bytes: 0,
            aperture_flags: 0,
            local_bytes: 0,
            local_flags: 0,
            host_aperture: None,
        },
        system_memory_bytes: 0,
    };
}

/// Builds the complete pre-GSP publication plan from a read-only probe,
/// BAR1 size, system memory, optional BAR1 host aperture and the driver's
/// VRAM reserve. No hardware is touched.
pub fn publication(
    probe: &PreGspStateProbe,
    bar1_bytes: u64,
    system_memory_bytes: u64,
    host: Option<segments::HostAperture>,
    reserved_bytes: u64,
) -> Result<PublicationPlan, Error> {
    let memory = plan(probe, bar1_bytes, reserved_bytes)?;
    Ok(PublicationPlan {
        segments: memory.segments(host),
        memory,
        system_memory_bytes,
    })
}

/// Builds the WDDM memory accounting from a read-only probe and BAR1 size.
pub fn plan(
    probe: &PreGspStateProbe,
    bar1_bytes: u64,
    reserved_bytes: u64,
) -> Result<WddmMemoryPlan, Error> {
    let fb_bytes = probe.vram_bytes().ok_or(Error::VramUnknown)?;
    if bar1_bytes == 0 {
        return Err(Error::Bar1Missing);
    }
    let windows_local_upper_bound = fb_bytes
        .checked_sub(reserved_bytes)
        .ok_or(Error::VramTooSmall)?;
    if windows_local_upper_bound < MIN_WINDOWS_LOCAL_BYTES {
        return Err(Error::VramTooSmall);
    }
    let division = segments::division(fb_bytes);
    Ok(WddmMemoryPlan {
        fb_bytes,
        reserved_bytes,
        windows_local_upper_bound,
        bar1_bytes,
        reference_local_span: segments::local_span(bar1_bytes, fb_bytes),
        reference_division_own: division.own,
        reference_division_end: division.end,
        default_system_aperture: segments::aperture_bytes(None),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(local_memory_range: u32) -> PreGspStateProbe {
        PreGspStateProbe {
            boot0: 0x1370_00a1,
            devinit_status: 2,
            pmc_enable: 0,
            local_memory_range,
            wpr_info: 0,
            vpr_info: 0,
            strap: 0,
            fb_10ebb0: 0,
            pmu_cpuctl: 0,
            sec2_cpuctl: 0,
        }
    }

    #[test]
    fn gp107m_4gib_plan_reports_upper_bound_and_reference_fields() {
        // 0x2b decodes to 2 << 31 = 4 GiB.
        let p = probe(0x2b);
        assert_eq!(p.vram_bytes(), Some(4 << 30));
        let bar1 = 256 << 20;
        let reserved = 64 << 20;
        let plan = plan(&p, bar1, reserved).unwrap();
        assert_eq!(plan.fb_bytes, 4 << 30);
        assert_eq!(plan.reserved_bytes, reserved);
        assert_eq!(plan.windows_local_upper_bound, (4 << 30) - reserved);
        assert_eq!(plan.bar1_bytes, bar1);
        assert_eq!(
            plan.reference_local_span,
            segments::local_span(bar1, 4 << 30)
        );
        assert_eq!(plan.reference_division_own, segments::division(4 << 30).own);
        assert_eq!(plan.reference_division_end, segments::division(4 << 30).end);
        assert_eq!(plan.default_system_aperture, segments::aperture_bytes(None));
        // A full-bar1 board keeps all of VRAM below the driver's part as span.
        assert_eq!(plan.windows_local_upper_bound, (4 << 30) - reserved);
    }

    #[test]
    fn gp107m_segments_preview_uses_pascal_budgets_and_host_aperture() {
        let p = probe(0x2b);
        // 4 GiB board with the 256 MiB GP107 reserve: Windows sees 3840 MiB.
        let memory = plan(&p, 256 << 20, 256 << 20).unwrap();
        let host = Some(segments::HostAperture {
            physical: 0x2000_0000,
            pages: 0x0200,
        });
        let seg = memory.segments(host);
        assert_eq!(seg.local_bytes, 3840 << 20);
        assert_eq!(seg.aperture_bytes, 8 << 30);
        assert_eq!(seg.aperture_flags, SEGMENT_APERTURE_FLAGS);
        assert_eq!(seg.host_aperture, host);
        assert_eq!(memory.segments(None).host_aperture, None);

        // Modern descriptor: aperture carries no host aperture; local does.
        let mut aperture = [0u8; 0x58];
        seg.write_segment(0, SegmentFormat::Modern, &mut aperture)
            .unwrap();
        let flags = u32::from_le_bytes(aperture[0..4].try_into().unwrap());
        assert_eq!(flags & 0x001f_3fff, 0x0010_0091);
        assert_eq!(
            u64::from_le_bytes(aperture[0x10..0x18].try_into().unwrap()),
            8 << 30
        );
        assert_eq!(aperture[0x30..0x34], [0; 4]);
        let mut local = [0u8; 0x58];
        seg.write_segment(1, SegmentFormat::Modern, &mut local)
            .unwrap();
        let flags = u32::from_le_bytes(local[0..4].try_into().unwrap());
        assert_eq!(flags & 0x001f_3fff, 0x0008_2800);
        assert_eq!(
            u64::from_le_bytes(local[0x10..0x18].try_into().unwrap()),
            3840 << 20
        );
        assert_eq!(
            u64::from_le_bytes(local[0x28..0x30].try_into().unwrap()),
            0x2000_0000
        );
        assert_eq!(
            u32::from_le_bytes(local[0x30..0x34].try_into().unwrap()),
            0x0200
        );

        // Type 2 and type 5 legacy descriptors never export the host aperture.
        for (format, stride, flag_offset, base) in [
            (SegmentFormat::LegacyV2, 0x38, 0x30, 0),
            (SegmentFormat::LegacyV3, 0x48, 0, 8),
        ] {
            let mut out = [0x5au8; 0x48];
            seg.write_segment(1, format, &mut out[..stride]).unwrap();
            let flags = u32::from_le_bytes(out[flag_offset..flag_offset + 4].try_into().unwrap());
            assert_eq!(flags & 0x2000, 0, "legacy must not set host aperture");
            assert_eq!(
                u64::from_le_bytes(out[base + 16..base + 24].try_into().unwrap()),
                3840 << 20
            );
            assert_eq!(
                u64::from_le_bytes(out[base + 8..base + 16].try_into().unwrap()),
                0
            );
        }
        // Index and buffer-size validation.
        let mut short = [0u8; 0x37];
        assert_eq!(
            seg.write_segment(0, SegmentFormat::LegacyV2, &mut short),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        let mut out = [0u8; 0x58];
        assert_eq!(
            seg.write_segment(2, SegmentFormat::Modern, &mut out),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(memory.segments(None).local_bytes, 3840 << 20);
        // Non-64 KiB-aligned upper bounds round down.
        let odd = plan(&p, 256 << 20, 4096 + 123).unwrap();
        assert_eq!(
            odd.segments(None).local_bytes,
            ((4u64 << 30) - 4219) & !0xffff
        );
    }

    #[test]
    fn publication_plan_carries_gp107_reserve_segments_and_rm_values() {
        let p = probe(0x2b);
        let host = Some(segments::HostAperture {
            physical: 0x2000_0000,
            pages: 0x0200,
        });
        let plan = publication(&p, 256 << 20, 16 << 30, host, GP107_RESERVED_BYTES).unwrap();
        assert_eq!(plan.memory.fb_bytes, 4 << 30);
        assert_eq!(plan.memory.reserved_bytes, GP107_RESERVED_BYTES);
        assert_eq!(plan.memory.windows_local_upper_bound, 3840 << 20);
        assert_eq!(plan.segments.local_bytes, 3840 << 20);
        assert_eq!(plan.segments.aperture_bytes, 8 << 30);
        assert_eq!(plan.segments.host_aperture, host);
        assert_eq!(plan.system_memory_bytes, 16 << 30);
        assert_eq!(PublicationPlan::EMPTY.segments, SegmentPlan::default());
        let no_reserve = publication(&p, 256 << 20, 0, None, 0).unwrap();
        assert_eq!(no_reserve.segments.local_bytes, 4 << 30);
        assert_eq!(no_reserve.segments.host_aperture, None);
        assert_eq!(no_reserve.system_memory_bytes, 0);
        assert_eq!(
            publication(&probe(u32::MAX), 256 << 20, 0, None, 0),
            Err(Error::VramUnknown)
        );
        assert_eq!(publication(&p, 0, 0, None, 0), Err(Error::Bar1Missing));
        assert_eq!(
            publication(&p, 256 << 20, 0, None, 8 << 30),
            Err(Error::VramTooSmall)
        );
    }

    #[test]
    fn plan_rejects_unreadable_vram_missing_bar1_and_oversized_reservations() {
        assert_eq!(plan(&probe(0), 256 << 20, 0), Err(Error::VramTooSmall));
        assert_eq!(
            plan(&probe(u32::MAX), 256 << 20, 0),
            Err(Error::VramUnknown)
        );
        assert_eq!(
            plan(&probe(0xbadf_0000), 256 << 20, 0),
            Err(Error::VramUnknown)
        );
        assert_eq!(plan(&probe(0x2b), 0, 0), Err(Error::Bar1Missing));
        assert_eq!(
            plan(&probe(0x2b), 256 << 20, (4 << 30) - (128 << 20)),
            Err(Error::VramTooSmall)
        );
        assert_eq!(
            plan(&probe(0x2b), 256 << 20, 8 << 30),
            Err(Error::VramTooSmall)
        );
    }
}
