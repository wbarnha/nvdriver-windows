//! Host-mock tests for the kernel VRAM owner: reversible selector discovery,
//! heap construction excluding VGA/WPR protected ranges, aligned allocations
//! for WPR/PMU/page-table/HS-image ranges, release/rollback and error recovery.
use super::*;
use nv_win_abi::NvStatus;
use nv_win_core::gpu::registers::RegisterIo;
use nv_win_core::mmu::placement;
use nv_win_core::mmu::vram;
use std::vec::Vec;

const FOUR_GIB: u64 = 4 << 30;
const WPR_PROTECTED: (u64, u64) = (0x10_0000, 0x14_0000);

struct SimBus {
    wpr: u32,
    vpr: u32,
    vpr_scrub: bool,
    calls: usize,
    fail_at: usize,
    sticky_fail: bool,
}

impl SimBus {
    fn new() -> Self {
        Self {
            wpr: 5,
            vpr: 7,
            vpr_scrub: false,
            calls: 0,
            fail_at: 0,
            sticky_fail: false,
        }
    }

    fn check_fail(&mut self) -> Result<(), NvStatus> {
        self.calls += 1;
        if self.calls == self.fail_at
            || (self.sticky_fail && self.fail_at != 0 && self.calls > self.fail_at)
        {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        Ok(())
    }
}

impl RegisterIo for SimBus {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.check_fail()?;
        Ok(match offset {
            0x100ce0 => 0x2b, // 4 GiB usable
            0x12006c => 2,
            0x100cd0 => self.vpr | u32::from(self.vpr_scrub && self.vpr == 2) << 4,
            0x100cd4 => {
                self.wpr
                    | match self.wpr {
                        2 => 0x1000,
                        3 => 0x1200,
                        4 => 0x3000,
                        5 => 0x3200,
                        _ => 0,
                    }
            }
            other => panic!("unexpected read {other:#x}"),
        })
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.check_fail()?;
        match offset {
            0x100cd0 => self.vpr = value,
            0x100cd4 => self.wpr = value,
            other => panic!("unexpected write {other:#x}"),
        }
        Ok(())
    }
}

fn overlaps(a: (u64, u64), b: (u64, u64)) -> bool {
    a.0 < b.1 && b.0 < a.1
}

#[test]
fn fb_owner_discovers_vram_and_allocates_aligned_non_overlapping_ranges() {
    let mut bus = SimBus::new();
    let mut owner = FbOwner::discover(&mut bus).expect("4 GiB discovery");
    // The selectors were restored to their original values.
    assert_eq!((bus.wpr, bus.vpr), (5, 7));
    assert_eq!(owner.bytes(), FOUR_GIB);
    assert_eq!(
        owner.protected(),
        [
            Some(vram::Range {
                start: 0x10_0000,
                end: 0x14_0000,
            }),
            Some(vram::Range {
                start: 0x30_0000,
                end: 0x34_0000,
            }),
        ]
    );
    assert_eq!(FbOwner::empty().protected(), [None, None]);
    let snapshot: Vec<(u64, u64)> = owner.free_ranges().to_vec();
    for &(start, end) in &snapshot {
        assert!(start >= 0x40000, "VGA range excluded");
        assert!(end <= FOUR_GIB);
        assert!(!overlaps((start, end), WPR_PROTECTED), "WPR excluded");
    }
    let primary = owner.allocate(0xe0000, 0x20000).unwrap();
    let shadow = owner.allocate(0xe0000, 0x20000).unwrap();
    let pmu = owner.allocate(0x20f000, 0x1000).unwrap();
    let pages = owner.allocate(0x6000, 0x1000).unwrap();
    let hs = owner.allocate(0x5000, 0x1000).unwrap();
    let ranges = [
        (primary.address(), primary.bytes()),
        (shadow.address(), shadow.bytes()),
        (pmu.address(), pmu.bytes()),
        (pages.address(), pages.bytes()),
        (hs.address(), hs.bytes()),
    ];
    for (i, &(address, bytes)) in ranges.iter().enumerate() {
        assert!(address >= 0x40000 && address + bytes <= FOUR_GIB);
        assert_eq!(bytes % 0x1000, 0);
        assert!(!overlaps((address, address + bytes), WPR_PROTECTED));
        for (j, &(other, other_bytes)) in ranges.iter().enumerate() {
            if i < j {
                assert!(!overlaps(
                    (address, address + bytes),
                    (other, other + other_bytes)
                ));
            }
        }
    }
    assert_eq!(primary.address() % 0x20000, 0);
    assert_eq!(shadow.address() % 0x20000, 0);
    assert_eq!(pmu.address() % 0x1000, 0);
    assert_eq!(pages.address() % 0x1000, 0);
    assert_eq!(hs.address() % 0x1000, 0);
    assert!(
        primary.is_held() && shadow.is_held() && pmu.is_held() && pages.is_held() && hs.is_held()
    );

    // Exhaustion is reported as a heap error without disturbing existing leases.
    let error = match owner.allocate(FOUR_GIB, 0x1000) {
        Err(error) => error,
        Ok(_) => panic!("oversized allocation must fail"),
    };
    assert_eq!(error, FbError::Heap(placement::Error::NoSpace));
    let mut primary = primary;
    let mut shadow = shadow;
    let mut pmu = pmu;
    let mut pages = pages;
    let mut hs = hs;
    owner.release(&mut pages).unwrap();
    owner.release(&mut primary).unwrap();
    owner.release(&mut hs).unwrap();
    owner.release(&mut shadow).unwrap();
    owner.release(&mut pmu).unwrap();
    assert!(
        !primary.is_held()
            && !shadow.is_held()
            && !pmu.is_held()
            && !pages.is_held()
            && !hs.is_held()
    );
    assert_eq!(owner.free_ranges(), &snapshot[..]);
    // Releasing an already released lease is a no-op.
    assert_eq!(owner.release(&mut primary), Ok(()));
    assert_eq!(owner.free_ranges(), &snapshot[..]);
}

#[test]
fn fb_owner_excludes_extra_display_range_from_free_list() {
    let mut bus = SimBus::new();
    let mut owner = FbOwner::discover(&mut bus).expect("4 GiB discovery");
    let range = vram::Range {
        start: FOUR_GIB - 0x25_0000,
        end: FOUR_GIB,
    };
    owner.exclude(range).unwrap();
    for &(start, end) in owner.free_ranges() {
        assert!(start >= 0x40000);
        assert!(
            end <= range.start,
            "excluded display range stays unavailable"
        );
    }
    let allocation = owner.allocate(0x1000, 0x1000).unwrap();
    assert!(allocation.address() + allocation.bytes() <= range.start);
}

#[test]
fn fb_owner_excludes_overlapping_ranges_together() {
    let mut bus = SimBus::new();
    let mut owner = FbOwner::discover(&mut bus).expect("4 GiB discovery");
    // Across a WPR range, and two display reservations that overlap.
    let ranges = [
        (0x12_0000, 0x20_0000),
        (FOUR_GIB - 0x33_0000, FOUR_GIB),
        (FOUR_GIB - 0x80_0000, FOUR_GIB - 0x10_0000),
    ];
    for (start, end) in ranges {
        owner.exclude(vram::Range { start, end }).unwrap();
    }
    for &free in owner.free_ranges() {
        assert!(!overlaps(free, WPR_PROTECTED));
        for reserved in ranges {
            assert!(
                !overlaps(free, reserved),
                "{free:x?} overlaps {reserved:x?}"
            );
        }
    }
    let top = owner.allocate(0x1000, 0x1000).unwrap();
    assert_eq!(top.address() + top.bytes(), FOUR_GIB - 0x80_0000);
}

#[test]
fn fb_owner_failure_restores_selectors_and_reports_probe_or_recovery_errors() {
    // Fail on the very first read: no selector was changed, recover succeeds.
    let mut bus = SimBus::new();
    bus.fail_at = 1;
    let error = FbOwner::discover(&mut bus).err().unwrap();
    assert_eq!(
        error,
        FbError::Probe(vram::Error::Register(NvStatus::INVALID_ARGUMENT))
    );
    assert_eq!((bus.wpr, bus.vpr), (5, 7));

    // Fail on the first VPR selector write (call 4); recovery writes the
    // original selector back and reports the probe error.
    let mut bus = SimBus::new();
    bus.fail_at = 4;
    let error = FbOwner::discover(&mut bus).err().unwrap();
    assert_eq!(
        error,
        FbError::Probe(vram::Error::Register(NvStatus::INVALID_ARGUMENT))
    );
    assert_eq!((bus.wpr, bus.vpr), (5, 7));

    // If the recovery write also fails, report the distinct recovery error.
    let mut bus = SimBus::new();
    bus.fail_at = 4;
    bus.sticky_fail = true;
    let error = FbOwner::discover(&mut bus).err().unwrap();
    assert_eq!(
        error,
        FbError::Recovery(vram::Error::Register(NvStatus::INVALID_ARGUMENT))
    );

    // An active VPR scrub requirement refuses discovery and restores the
    // original selectors, so no Stage F plan can be built over a locked VPR.
    let mut bus = SimBus::new();
    bus.vpr_scrub = true;
    let error = FbOwner::discover(&mut bus).err().unwrap();
    assert_eq!(error, FbError::Probe(vram::Error::VprScrubRequired));
    assert_eq!((bus.wpr, bus.vpr), (5, 7));
}
