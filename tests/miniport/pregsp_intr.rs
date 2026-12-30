//! Host-mock tests for pre-GSP Pascal interrupt state and BAR0 adapter.
use super::*;
use crate::nt::KeReadStateEvent;
use crate::pci::MappedBar0;
use nv_win_abi::wddm::PciResourceBar;
use nv_win_core::gpu::gp102_nonstall::MAX_LCE;
use nv_win_core::gpu::MmioAccess;

fn test_bar() -> PciResourceBar {
    PciResourceBar {
        bar_index: 0,
        flags: 0,
        physical_address: 0x2000_0000,
        size: 0x0080_0000,
    }
}

fn gp107_routing() -> Routing {
    let mut ce_bit = [u32::MAX; MAX_LCE];
    ce_bit[0] = 5;
    ce_bit[2] = 7;
    Routing { gr_bit: 12, ce_bit }
}

#[test]
fn pci_capability_mode_selects_msi_msix_or_none() {
    let mut cfg = [0u8; 256];
    assert_eq!(pci_interrupt_mode(&cfg), IntrMode::None);
    // Capabilities list enabled (status bit 4 = byte 6 bit 4), MSI at 0x50.
    cfg[6] = 0x10;
    cfg[0x34] = 0x50;
    cfg[0x50] = 0x05;
    cfg[0x51] = 0;
    assert_eq!(pci_interrupt_mode(&cfg), IntrMode::Msi);
    assert_eq!(rearm_for(&cfg), Rearm::Msi);

    // MSI then MSI-X: Windows selects MSI-X, so no XVE single-MSI rearm.
    cfg[0x51] = 0x60;
    cfg[0x60] = 0x11;
    cfg[0x61] = 0;
    assert_eq!(pci_interrupt_mode(&cfg), IntrMode::Msix);
    assert_eq!(rearm_for(&cfg), Rearm::None);

    // A cycle or invalid pointer cannot loop forever.
    cfg[0x50] = 0x05;
    cfg[0x51] = 0x50;
    assert_eq!(pci_interrupt_mode(&cfg), IntrMode::Msi);
    cfg[0x34] = 0x04;
    assert_eq!(pci_interrupt_mode(&cfg), IntrMode::None);
}

#[test]
fn state_configures_enables_services_message_zero_wakes_and_masks() {
    let state = State::new();
    unsafe { state.open() };
    assert!(!state.ready());
    assert_eq!(state.configure(gp107_routing(), Rearm::Msi), Ok(()));
    assert!(state.ready());
    assert_eq!(state.gr_bit(), 12);
    assert_eq!(state.ce_mask(), 0x05);
    assert_eq!(state.vector_mask(), 1);
    assert_eq!(state.configure(gp107_routing(), Rearm::Msi), Err(0x20));

    let mut bar = unsafe { MappedBar0::map(test_bar()) }.expect("mock BAR mapping");
    MmioAccess::write32(&mut bar, 0x40_0124, 0x4);
    MmioAccess::write32(&mut bar, 0x10_440c, 0x8);
    MmioAccess::write32(&mut bar, 0x10_450c, 0x9);
    MmioAccess::write32(&mut bar, 0x40_9c24, 0x1);
    let mut io = RawBar0Io::new(unsafe { crate::pci::RawBar0::of(&bar) });
    state.arm();
    assert!(state.armed());
    assert!(state.enable_hw(&mut io));
    assert!(state.live());
    assert_eq!(state.counter(C_ENABLED), 1);
    assert_eq!(state.enable_error(), 0);
    assert_eq!(MmioAccess::read32(&bar, 0x40_0124), 0x4 | 2);
    assert_eq!(MmioAccess::read32(&bar, 0x10_440c), 0x8 | 2);
    assert_eq!(MmioAccess::read32(&bar, 0x10_450c), 0x9 | 2);
    assert_eq!(MmioAccess::read32(&bar, 0x40_9c24), 0x1 | 0x000e_0002);
    // The host mock stores SET/CLEAR writes at their own offsets rather than
    // emulating the PMC readback latch (core tests model that behavior).
    assert_eq!(
        MmioAccess::read32(&bar, 0x164),
        (1 << 12) | (1 << 5) | (1 << 7)
    );
    assert_eq!(MmioAccess::read32(&bar, 0x160), (1 << 12) | (1 << 24));

    // Simulate a GR non-stall interrupt. Message 0 claims it and records a
    // wake for the completion thread; the DPC sets the worker's event.
    MmioAccess::write32(&mut bar, 0x104, 1 << 12);
    MmioAccess::write32(&mut bar, 0x40_0120, 2);
    assert_eq!(state.service(&mut io, 0), IrqResult::WakeThread);
    assert_eq!(state.counter(C_IRQ), 1);
    assert_eq!(state.counter(C_WAKE), 1);
    assert_eq!(state.counter(C_SLOTS), 1);
    assert_eq!(MmioAccess::read32(&bar, 0x40_0120), 2);
    assert_eq!(MmioAccess::read32(&bar, 0x8_8704), 0);
    let log = state.take_log().expect("top snapshot logged");
    assert_ne!(
        log.flags & nv_win_core::gpu::pre_gsp::intr_plan::event::SLOTS,
        0
    );
    assert_eq!(log.slots, 1);
    state.deferred();
    assert_eq!(state.counter(C_DEFERRED), 1);
    assert_eq!(
        unsafe { KeReadStateEvent(state.wake_event()) },
        1,
        "DPC must signal the worker wake event"
    );

    // An unowned message is rejected without claiming or counting as slots.
    assert_eq!(state.service(&mut io, 1), IrqResult::None);
    assert_eq!(state.counter(C_BAD_MSG), 1);
    assert_eq!(state.counter(C_SLOTS), 1);

    assert!(state.close());
    state.mask_hw(&mut io);
    state.disarm();
    assert!(!state.live());
    assert_eq!(state.counter(C_DISABLED), 1);
    assert_eq!(
        MmioAccess::read32(&bar, 0x184),
        (1 << 12) | (1 << 5) | (1 << 7)
    );
    assert_eq!(MmioAccess::read32(&bar, 0x180), (1 << 12) | (1 << 24));
    assert_eq!(MmioAccess::read32(&bar, 0x40_0124), 0x4);
    assert_eq!(MmioAccess::read32(&bar, 0x10_440c), 0x8);
    assert_eq!(MmioAccess::read32(&bar, 0x10_450c), 0x9);
    assert_eq!(MmioAccess::read32(&bar, 0x40_9c24), 0x1);
    assert_eq!(state.service(&mut io, 0), IrqResult::None);
    state.reset();
    assert!(!state.ready());
    assert!(!state.close());
}

#[test]
fn unmapped_bar_enable_fails_closed_and_does_not_arm() {
    let state = State::new();
    unsafe { state.open() };
    state.configure(gp107_routing(), Rearm::Msi).unwrap();
    let unmapped = MappedBar0::unmapped();
    let mut io = RawBar0Io::new(unsafe { crate::pci::RawBar0::of(&unmapped) });
    assert!(!state.enable_hw(&mut io));
    assert!(!state.live());
    assert_ne!(state.enable_error(), 0);
    assert_eq!(state.counter(C_ENABLED), 0);
    assert!(!state.close());
    state.mask_hw(&mut io);
    assert_eq!(state.counter(C_DISABLED), 0);
}

#[test]
fn deferred_without_work_leaves_wake_event_clear() {
    let state = State::new();
    unsafe { state.open() };
    state.deferred();
    assert_eq!(state.counter(C_DEFERRED), 0);
    assert_eq!(unsafe { KeReadStateEvent(state.wake_event()) }, 0);
    assert!(!state.closed());
}
