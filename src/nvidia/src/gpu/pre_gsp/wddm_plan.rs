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

/// Minimum remaining local-segment budget accepted by the scaffold check.
pub const MIN_WINDOWS_LOCAL_BYTES: u64 = 256 << 20;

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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
