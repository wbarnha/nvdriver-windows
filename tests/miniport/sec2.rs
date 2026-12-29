//! Host-mock tests for the kernel SEC2 HS-runner service adapter: control
//! timer/pause, TLB publication, ownership retirement and a full
//! `gp106_sec2_run::run` success/failure flow on a simulated register bus.
use super::*;
use nv_win_abi::NvStatus;
use nv_win_core::gpu::gp106_sec2_boot as boot;
use nv_win_core::gpu::gp106_sec2_control as control;
use nv_win_core::gpu::gp106_sec2_run::{self, Error, Services};
use nv_win_core::gpu::gp106_sec2_tlb;
use nv_win_core::mmu::gp106_sec2::Mapping;
use std::collections::BTreeMap;
use std::vec::Vec;

struct SimBus {
    regs: BTreeMap<u32, u32>,
    request: bool,
    started: bool,
    events: Vec<(u32, Option<u32>)>,
}

impl SimBus {
    fn new() -> Self {
        let regs = [
            (0x80, 0x70),
            (0x20c, 0x2000_0000),
            (0x200, 0x100),
            (0x873c0, 0x200),
            (0x8712c, 0xca0e_1136),
            (0x87040, 0x71),
            (0x87048, 0x103),
            (0x87004, 0x200),
            (0x87108, 0x100),
            (0x87100, 0),
            (0x87604, 0xff),
            (0x87090, 0x1234),
            (0x870a4, 0xff00),
            (0x87058, 0x100),
            (0x100c80, 0x00ff_8000),
            (0x70000, 0),
        ]
        .into();
        Self {
            regs,
            request: false,
            started: false,
            events: Vec::new(),
        }
    }

    fn event(&mut self, address: u32, value: Option<u32>) -> Result<(), NvStatus> {
        self.events.push((address, value));
        Ok(())
    }
}

impl RegisterIo for SimBus {
    fn read32(&mut self, address: u32) -> Result<u32, NvStatus> {
        let value = match address {
            0x87008 => 8,
            0x870dc => {
                if self.request {
                    0x5000
                } else {
                    0
                }
            }
            0x87100 if self.started => 0x10,
            // BUS_FLUSH self-clears; PDB status bits stay ready/done.
            0x70000 => 0,
            _ => *self.regs.get(&address).unwrap_or(&0),
        };
        self.event(address, Some(value))?;
        Ok(value)
    }

    fn write32(&mut self, address: u32, value: u32) -> Result<(), NvStatus> {
        self.event(address, None)?;
        if address != 0x70000 {
            self.regs.insert(address, value);
        }
        match address {
            0x870a4 => self.request = true,
            0x87058 => self.request = false,
            0x87100 | 0x87130 => self.started = true,
            _ => {}
        }
        Ok(())
    }
}

fn mapping() -> Mapping {
    Mapping::new(
        [
            0x3fded000, 0x3fdee000, 0x3fdef000, 0x3fdf0000, 0x3fdf1000, 0x3fdf2000,
        ],
        0x3fdf3000,
        0x4000,
    )
    .unwrap()
}

fn descriptor() -> [u8; 0x54] {
    let mut bytes = [0; 0x54];
    bytes[0x20..0x24].copy_from_slice(&1u32.to_le_bytes());
    bytes[0x24..0x2c].copy_from_slice(&0x1000u64.to_le_bytes());
    bytes[0x40..0x48].copy_from_slice(&0x1200u64.to_le_bytes());
    bytes
}

fn inputs() -> control::ResetInputs {
    control::ResetInputs {
        enable_mask: 1 << 14,
        boot0: 0x1370_00a1,
        interrupt_managed: false,
    }
}

#[test]
fn kernel_sec2_io_runs_hs_runner_and_retires_on_simulated_bus() {
    let mapping = mapping();
    let descriptor = descriptor();
    let loader = boot::Loader::new(&[0u8; 256], 0, 64).unwrap();
    let mut bus = SimBus::new();
    let mut io = KernelSec2Io::new(&mut bus, mapping, true);
    let mut state = gp106_sec2_run::State::new();
    let mut fields = control::ResetFields::default();
    let result = gp106_sec2_run::run(
        &mut io,
        &mut state,
        &mut fields,
        inputs(),
        &mapping,
        &descriptor,
        &loader,
    );
    assert_eq!(result, Ok(NvStatus::OK));
    assert_eq!(state.finish(&mut io), Ok(NvStatus::OK));
    assert_eq!(state.completion, Some(NvStatus::OK));
    assert!(!state.resources.running);
    assert!(!state.resources.mapped);
    assert!(!state.resources.pinned);
    assert!(!state.resources.space);
    assert!(!state.resources.instance);
    assert!(state.irq_restored);
    assert_eq!(state.saved_irq, Some(0x200));
    assert!(io.retired());
    drop(io);
    assert_eq!(bus.regs.get(&0x87004), Some(&0x200));
    assert_eq!(bus.regs.get(&0x100cbc), Some(&0x8000_0081));
    // PDB invalidate wrote ((root >> 12) << 4) and root >> 40 for root=mapping.address(1).
    let root = mapping.address(1);
    assert_eq!(bus.regs.get(&0x100cb8), Some(&(((root >> 12) as u32) << 4)));
    assert_eq!(bus.regs.get(&0x100cec), Some(&((root >> 40) as u32)));
    // The runner bound SEC2 to mapping.address(0) and wrote boot0 to BASE+0x84.
    assert_eq!(
        bus.regs.get(&0x87054),
        Some(&(((mapping.address(0) >> 12) as u32 & 0x0fff_ffff) | 0x4000_0000))
    );
    assert_eq!(bus.regs.get(&0x87084), Some(&inputs().boot0));
}

#[test]
fn kernel_sec2_io_refuses_unuploaded_mapping_and_respects_retire_order() {
    let mapping = mapping();
    let descriptor = descriptor();
    let loader = boot::Loader::new(&[0u8; 256], 0, 64).unwrap();
    let mut bus = SimBus::new();
    let mut io = KernelSec2Io::new(&mut bus, mapping, false);
    let mut state = gp106_sec2_run::State::new();
    let mut fields = control::ResetFields::default();
    let result = gp106_sec2_run::run(
        &mut io,
        &mut state,
        &mut fields,
        inputs(),
        &mapping,
        &descriptor,
        &loader,
    );
    assert_eq!(result, Err(Error::Executed(NvStatus(0x40))));
    // Resources acquired before map_image remain tracked until finish retires them.
    assert!(!state.resources.mapped);
    assert!(state.resources.instance && state.resources.space && state.resources.pinned);
    assert_eq!(state.finish(&mut io), Ok(NvStatus::OK));
    assert!(io.retired());
    assert!(state.irq_restored);
    drop(io);
    assert_eq!(bus.regs.get(&0x87004), Some(&0x200));

    // Direct service contract: acquired stages on create_space, error mapping
    // through a failing register backend, then idempotent retirement.
    let mut ok_bus = SimBus::new();
    let mut io = KernelSec2Io::new(&mut ok_bus, mapping, true);
    let mut acquired = SpaceStages::default();
    assert_eq!(io.create_space(&mut acquired), Ok(NvStatus::OK));
    assert_eq!(
        acquired,
        SpaceStages {
            instance: true,
            space: true,
            pinned: true
        }
    );
    assert!(!io.retired());
    assert_eq!(io.map_image(), Ok(NvStatus::OK));
    assert!(!io.retired());
    <KernelSec2Io<'_, SimBus> as control::Retire>::unmap_image(&mut io).unwrap();
    <KernelSec2Io<'_, SimBus> as control::Retire>::unpin_space(&mut io).unwrap();
    <KernelSec2Io<'_, SimBus> as control::Retire>::destroy_space(&mut io).unwrap();
    assert!(!io.retired());
    <KernelSec2Io<'_, SimBus> as control::Retire>::release_instance(&mut io).unwrap();
    assert!(io.retired());

    struct FailBus;
    impl RegisterIo for FailBus {
        fn read32(&mut self, _: u32) -> Result<u32, NvStatus> {
            Err(NvStatus::INVALID_ARGUMENT)
        }
        fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
            Err(NvStatus::INVALID_ARGUMENT)
        }
    }
    let mut fail = FailBus;
    let mut io = KernelSec2Io::new(&mut fail, mapping, true);
    assert_eq!(io.map_image(), Err(IO_ERROR));
    assert_eq!(io.read32(0x80), Err(IO_ERROR));
    assert_eq!(io.write32(0x80, 1), Err(IO_ERROR));
    let mut timer = gp106_sec2_tlb::Io::timeout_start(&mut io, 0).unwrap();
    assert_eq!(
        gp106_sec2_tlb::Io::timeout_check(&mut io, &mut timer, 0),
        Ok(NvStatus::OK)
    );
    let mut timer = control::Io::timeout_start(&mut io).unwrap();
    assert_eq!(
        control::Io::timeout_check(&mut io, &mut timer, 0),
        Ok(NvStatus::OK)
    );
    assert_eq!(control::Io::delay_us(&mut io, 0), Ok(()));
}
