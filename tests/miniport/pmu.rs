//! Host-mock tests for the kernel PMU I/O adapter: register access, PRAMIN
//! framebuffer traffic for the GP107 instance/surface tables, bus flush and
//! PDB invalidation, surface bounds, gating features, interrupt status and
//! deadlines. No device or real BAR is touched.
use super::*;
use nv_win_abi::NvStatus;
use nv_win_core::gpu::gp104_pmu_init;
use nv_win_core::gpu::pmu_fbq;
use nv_win_core::gpu::pmu_irq_service as irq;
use nv_win_core::gpu::pmu_ls_start;
use nv_win_core::gpu::pre_gsp::pmu_instance;
use nv_win_core::gpu::registers::RegisterIo;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::vec;
use std::vec::Vec;

const FB_BASE: u64 = 0x1000_0000;
const FB_BYTES: usize = 0x30_0000;
const WINDOW: u32 = 0x1700;
const PRAMIN_BASE: u32 = 0x700000;
const PRAMIN_END: u32 = 0x800000;
const INVALIDATE_STATUS: u32 = 0x0010_0c80;

struct SimState {
    regs: BTreeMap<u32, u32>,
    fb: Vec<u8>,
    window_base: u64,
}

struct SimBus(Rc<RefCell<SimState>>);

impl SimBus {
    fn new() -> (Self, Rc<RefCell<SimState>>) {
        let mut regs = BTreeMap::new();
        regs.insert(WINDOW, (FB_BASE >> 16) as u32 & 0x00ff_ffff);
        regs.insert(INVALIDATE_STATUS, 0x00ff_8000);
        let state = Rc::new(RefCell::new(SimState {
            regs,
            fb: vec![0u8; FB_BYTES],
            window_base: FB_BASE,
        }));
        (Self(state.clone()), state)
    }
}

impl RegisterIo for SimBus {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let state = self.0.borrow();
        // BUS_FLUSH is self-clearing on real hardware: a read after the
        // write completes the flush while the register map keeps the store.
        if offset == BUS_FLUSH {
            return Ok(0);
        }
        if (PRAMIN_BASE..PRAMIN_END).contains(&offset) {
            let phys = state.window_base + u64::from(offset - PRAMIN_BASE);
            let index = phys
                .checked_sub(FB_BASE)
                .and_then(|off| usize::try_from(off).ok())
                .filter(|&off| off + 4 <= state.fb.len())
                .ok_or(NvStatus::INVALID_ARGUMENT)?;
            return Ok(u32::from_le_bytes(
                state.fb[index..index + 4].try_into().unwrap(),
            ));
        }
        Ok(state.regs.get(&offset).copied().unwrap_or(0))
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        let mut state = self.0.borrow_mut();
        if offset == WINDOW {
            state.regs.insert(WINDOW, value);
            state.window_base = u64::from(value & 0x00ff_ffff) << 16;
            return Ok(());
        }
        if (PRAMIN_BASE..PRAMIN_END).contains(&offset) {
            let phys = state.window_base + u64::from(offset - PRAMIN_BASE);
            let index = phys
                .checked_sub(FB_BASE)
                .and_then(|off| usize::try_from(off).ok())
                .filter(|&off| off + 4 <= state.fb.len())
                .ok_or(NvStatus::INVALID_ARGUMENT)?;
            state.fb[index..index + 4].copy_from_slice(&value.to_le_bytes());
            return Ok(());
        }
        state.regs.insert(offset, value);
        Ok(())
    }
}

fn read_state_u64(state: &Rc<RefCell<SimState>>, phys: u64) -> u64 {
    let index = (phys - FB_BASE) as usize;
    let bytes = &state.borrow().fb[index..index + 8];
    u64::from_le_bytes(bytes.try_into().unwrap())
}

fn setup() -> (
    gp104_pmu_init::Framebuffer,
    Vec<u8>,
    SimBus,
    Rc<RefCell<SimState>>,
) {
    let framebuffer = gp104_pmu_init::Framebuffer::place(FB_BASE, FB_BASE + 0x20f000).unwrap();
    let mut tables = vec![0u8; gp104_pmu_init::INSTANCE_BYTES as usize];
    pmu_instance::build_gp107(&framebuffer, &mut tables).unwrap();
    let (bus, state) = SimBus::new();
    (framebuffer, tables, bus, state)
}

#[test]
fn pmu_io_writes_tables_surface_and_flushes_through_pramin() {
    let (framebuffer, tables, mut bus, state) = setup();
    let mut io = PmuIo::new(&mut bus, &framebuffer, &tables).unwrap();
    assert_eq!(io.surface_address(), framebuffer.surface);
    assert_eq!(
        pmu_ls_start::Io::instance_block_init(&mut io),
        Ok(NvStatus::OK)
    );
    {
        let s = state.borrow();
        // Only page 0 (instance block) is written before address_space_map.
        assert_eq!(&s.fb[..0x1000], &tables[..0x1000]);
        assert!(s.fb[0x1000..].iter().all(|&byte| byte == 0));
    }
    assert_eq!(
        pmu_ls_start::Io::address_space_map(&mut io, pmu_ls_start::Memory::Surface),
        Ok(Ok(gp104_pmu_init::SURFACE_VA))
    );
    {
        let s = state.borrow();
        // Only page 1 (root directory) is written by address_space_map.
        assert_eq!(&s.fb[0x1000..0x2000], &tables[0x1000..0x2000]);
        assert!(s.fb[0x2000..].iter().all(|&byte| byte == 0));
    }
    // Wrong address and wrong table sizes are refused.
    assert_eq!(
        pmu_ls_start::Io::surface_store_address(&mut io, framebuffer.surface + 0x1000),
        Err(NvStatus::INVALID_ARGUMENT)
    );
    assert_eq!(
        pmu_ls_start::Io::surface_store_address(&mut io, framebuffer.surface),
        Ok(true)
    );
    {
        let s = state.borrow();
        // Pages 2..7 (directories + two PTE leaves) are written at instance+0x2000.
        assert_eq!(&s.fb[0x2000..0x7000], &tables[0x2000..0x7000]);
        // Surface address published at surface + 0x10600.
        assert_eq!(
            read_state_u64(&state, framebuffer.surface + 0x10600),
            framebuffer.surface
        );
        let pdb = (framebuffer.instance + 0x1000) >> 8;
        assert_eq!(s.regs.get(&0x0010_0cbc), Some(&0x8000_0001));
        assert_eq!(s.regs.get(&0x0010_0cb8), Some(&(pdb as u32)));
        assert_eq!(s.regs.get(&0x0010_0cec), Some(&((pdb >> 32) as u32)));
        assert_eq!(s.regs.get(&BUS_FLUSH), Some(&1));
    }
    // Surface read/write round-trips through the PRAMIN window and enforces bounds.
    let mut word = [0u8; 4];
    pmu_fbq::Io::surface_write(&mut io, 0x40, &[0x11, 0x22, 0x33, 0x44]).unwrap();
    pmu_fbq::Io::surface_read(&mut io, 0x40, &mut word).unwrap();
    assert_eq!(word, [0x11, 0x22, 0x33, 0x44]);
    assert_eq!(
        &state.borrow().fb[0x7040..0x7044],
        &[0x11, 0x22, 0x33, 0x44]
    );
    assert_eq!(
        pmu_fbq::Io::surface_write(&mut io, 0x207a00 - 4, &[0; 4]),
        Ok(())
    );
    assert_eq!(
        pmu_fbq::Io::surface_write(&mut io, 0x207a00, &[0; 4]),
        Err(NvStatus::INVALID_ARGUMENT)
    );
    assert_eq!(
        pmu_fbq::Io::surface_write(&mut io, 0x42, &[0; 4]),
        Err(NvStatus::INVALID_ARGUMENT)
    );
    assert_eq!(
        pmu_fbq::Io::surface_read(&mut io, 0x207a00, &mut word),
        Err(NvStatus::INVALID_ARGUMENT)
    );
    // Both traits expose the same flush.
    assert_eq!(pmu_ls_start::Io::bus_flush(&mut io), Ok(()));
    assert_eq!(pmu_fbq::Io::bus_flush(&mut io), Ok(()));
    // Gating features and page-size policies match the GP107 reference.
    assert_eq!(
        pmu_ls_start::Io::feature_state(
            &mut io,
            pmu_ls_start::FEATURE_FIRST,
            pmu_ls_start::PMU_ENGINE
        ),
        Ok(0)
    );
    assert_eq!(
        pmu_ls_start::Io::feature_state(&mut io, pmu_ls_start::FEATURE_SECOND, 2),
        Err(NvStatus::NOT_SUPPORTED)
    );
    assert_eq!(
        pmu_ls_start::Io::record_feature(
            &mut io,
            pmu_ls_start::FEATURE_FIRST,
            pmu_ls_start::PMU_ENGINE,
            true
        ),
        Ok(())
    );
    assert_eq!(
        pmu_ls_start::Io::record_feature(
            &mut io,
            pmu_ls_start::FEATURE_FIRST,
            pmu_ls_start::PMU_ENGINE,
            false
        ),
        Err(NvStatus::NOT_SUPPORTED)
    );
    assert_eq!(
        pmu_ls_start::Io::page_size(&mut io, pmu_ls_start::Memory::Surface),
        Ok(NvStatus::OK)
    );
    assert_eq!(
        pmu_ls_start::Io::page_size(&mut io, pmu_ls_start::Memory::Buffer),
        Ok(NvStatus::NOT_SUPPORTED)
    );
    assert_eq!(
        pmu_ls_start::Io::address_space_map(&mut io, pmu_ls_start::Memory::Buffer),
        Err(NvStatus::NOT_SUPPORTED)
    );
    // Interrupt status lines.
    assert_eq!(pmu_fbq::Io::interrupt_pass(&mut io), Ok(false));
    state
        .borrow_mut()
        .regs
        .insert(irq::IRQSTAT, irq::BIT_MESSAGE);
    assert_eq!(pmu_fbq::Io::interrupt_pass(&mut io), Ok(true));
    state.borrow_mut().regs.insert(irq::IRQSTAT, irq::BIT_HALT);
    assert_eq!(pmu_fbq::Io::interrupt_pass(&mut io), Ok(true));
    state.borrow_mut().regs.insert(irq::IRQSTAT, 0);
    assert_eq!(pmu_fbq::Io::interrupt_pass(&mut io), Ok(false));
    // Fresh deadlines do not expire and time values are available.
    let mut started = pmu_ls_start::Io::timeout_start(&mut io).unwrap();
    assert_eq!(
        pmu_ls_start::Io::timeout_check(&mut io, &mut started, 0),
        Ok(NvStatus::OK)
    );
    let mut started = pmu_fbq::Io::timeout_start(&mut io).unwrap();
    assert_eq!(
        pmu_fbq::Io::timeout_check(&mut io, &mut started, 0),
        Ok(NvStatus::OK)
    );
    assert_eq!(
        pmu_fbq::Io::falcon_lookup(&mut io, 0),
        Err(NvStatus::NOT_SUPPORTED)
    );
    assert_eq!(pmu_fbq::Io::state_dump(&mut io, 0), Err(IO_ERROR));
    assert_eq!(pmu_fbq::Io::halted(&mut io), Err(irq::INVALID_STATE));
    drop(io);
}

#[test]
fn pmu_io_validates_placement_and_tables_and_supports_recovery() {
    let (framebuffer, tables, mut bus, _state) = setup();
    let mut bad_tables = tables.clone();
    bad_tables.truncate(tables.len() - 4);
    assert!(PmuIo::new(&mut bus, &framebuffer, &bad_tables).is_err());
    let wrong = gp104_pmu_init::Framebuffer {
        surface: framebuffer.surface + 0x1000,
        ..framebuffer
    };
    assert!(PmuIo::new(&mut bus, &wrong, &tables).is_err());
    let mut io = PmuIo::new(&mut bus, &framebuffer, &tables).unwrap();
    // A clean window needs no recovery; recover stays idempotent.
    assert_eq!(io.recover(), Ok(()));
    drop(io);
    // Invalid register/PRAMIN offsets surface as IO_ERROR through the adapter.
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
    let mut io = PmuIo::new(&mut fail, &framebuffer, &tables).unwrap();
    assert_eq!(
        pmu_ls_start::Io::instance_block_init(&mut io),
        Err(IO_ERROR)
    );
    assert!(pmu_ls_start::Io::timeout_start(&mut io).is_ok());
}
