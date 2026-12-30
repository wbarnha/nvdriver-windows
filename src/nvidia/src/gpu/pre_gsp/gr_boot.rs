//! GP10x FECS/GPCCS start, PGRAPH init and golden-context execution.
//!
//! Builds on `gp106_gr_init::init`, `gp104_gr_boot::create_golden` and
//! `gr_golden::create_golden_diag_gp10x`: cycles PGRAPH, programs the hub MMU
//! debug buffers to point at the GR staging VRAM, runs the netlist
//! non-context init, starts GPCCS then FECS, waits for FECS mailbox readiness,
//! programs the watchdog and host interrupt, queries the four GP10x context
//! buffer sizes (main `0x10`, zcull `0x16`, PM `0x25`, preemption `0x1a`) and
//! executes the golden-context bind/replay/save/unload sequence over the
//! mapped GR staging page tables. Pure register-level logic over `gr_golden::Io`;
//! no DMA, firmware upload or OS services.

#![forbid(unsafe_code)]

use crate::gpu::gp104_gr_boot::{self, NetlistInitLists};
use crate::gpu::gp106_gr_init::{self, Topology};
use crate::gpu::gr_golden::{
    self, is_pri_error, GlobalCtxBuffers, GoldenOutcome, Io, FECS_MAILBOX0,
};
use crate::gpu::legacy_hal::pre_gsp_boot::{
    FALCON_CPUCTL, FALCON_CPUCTL_ALIAS, FALCON_CPUCTL_ALIAS_EN, FALCON_CPUCTL_STARTCPU,
    FALCON_DMACTL, FECS_FALCON_BASE, FECS_WATCHDOG_TIMEOUT, GPCCS_FALCON_BASE,
};
use nv_win_abi::NvStatus;

pub const FECS_CTXSW_CONTROL: u32 = 0x0040_9044;
pub const FECS_METHOD_DATA: u32 = 0x0040_9500;
pub const FECS_METHOD_PUSH: u32 = 0x0040_9504;
pub const FECS_MAILBOX6: u32 = 0x0040_9818;
pub const FECS_HOST_INTERRUPT_ENABLE: u32 = 0x0040_9c24;
pub const FECS_HOST_INTERRUPT_VALUE: u32 = 0x000e_0002;
pub const FECS_METHOD_WATCHDOG: u32 = 0x21;
pub const FECS_WATCHDOG_DATA: u32 = FECS_WATCHDOG_TIMEOUT;
/// GP10x FECS context-size query methods: main, zcull, PM, preemption.
pub const FECS_CONTEXT_METHODS: [u32; 4] = [0x10, 0x16, 0x25, 0x1a];
/// Smallest valid FECS context image (`valid_legacy_fecs_ctx_size`).
pub const MIN_CONTEXT_BYTES: u32 = 0x1000;
/// Largest context image accepted (`gp100_secure_boot::graphics::MAX_IMAGE_BYTES`).
pub const MAX_CONTEXT_BYTES: u32 = 0x00c0_0000;
const MAILBOX_POLLS: u32 = 200_000;
const MAILBOX_POLL_DELAY_US: u32 = 10;
const PMC_ENABLE: u32 = 0x0000_0200;
const PMC_ENABLE_FIFO: u32 = 1 << 8;
const PMC_ENABLE_GR: u32 = 1 << 12;
const RESET_BITS: u32 = PMC_ENABLE_GR | PMC_ENABLE_FIFO;
pub const FB_MMU_CTRL: u32 = 0x0010_0c80;
pub const FB_MMU_DEBUG_CTRL: u32 = 0x0010_0cc4;
pub const FB_MMU_WRITE: u32 = 0x0010_0cc8;
pub const FB_MMU_READ: u32 = 0x0010_0ccc;
const MMU_COPY_OFFSET: u32 = 0x000f_a000;
const MMU_HUB: [u32; 4] = [FB_MMU_CTRL, FB_MMU_DEBUG_CTRL, FB_MMU_WRITE, FB_MMU_READ];
const MMU_CTRL_BITS: u32 = 0x1800;
const MMU_SIZE_BITS: u32 = 0x0006_0000;
const MMU_SIZE_VALUE: u32 = 0x0004_0000;
const MMU_BUFFER_BYTES: u64 = 0x2_0000;
const MMU_COPY_BITS: [u32; 4] = [0, MMU_SIZE_BITS, u32::MAX, u32::MAX];
const VRAM_LIMIT: u64 = 1 << 37;

/// FECS context image sizes discovered after GPCCS/FECS start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GrContextSizes {
    pub main: u32,
    pub zcull: u32,
    pub pm: u32,
    pub preempt: u32,
}

impl GrContextSizes {
    pub const EMPTY: Self = Self {
        main: 0,
        zcull: 0,
        pm: 0,
        preempt: 0,
    };

    pub const fn as_array(&self) -> [u32; 4] {
        [self.main, self.zcull, self.pm, self.preempt]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartError {
    BusLost,
    MailboxNotCleared,
    UnsupportedMailbox6(u32),
    ReadyTimeout,
    SizeTimeout(u32),
    InvalidSize { method: u32, value: u32 },
}

impl StartError {
    pub const fn detail(self) -> u32 {
        match self {
            Self::BusLost => 0x101,
            Self::MailboxNotCleared => 0x102,
            Self::UnsupportedMailbox6(_) => 0x103,
            Self::ReadyTimeout => 0x104,
            Self::SizeTimeout(method) => 0x1100 | (method & 0xff),
            Self::InvalidSize { method, .. } => 0x1200 | (method & 0xff),
        }
    }
}

/// Failure of the hub MMU debug-buffer snapshot/configure/restore sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateError {
    Unreadable,
    DisableGr,
    Hub,
    Copies,
    RestorePmc,
}

impl StateError {
    pub const fn detail(self) -> u32 {
        match self {
            Self::Unreadable => 0x01,
            Self::DisableGr => 0x02,
            Self::Hub => 0x03,
            Self::Copies => 0x04,
            Self::RestorePmc => 0x05,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunError {
    InvalidList,
    InvalidAddresses,
    Buffers,
    State(StateError),
    Reset,
    Init(NvStatus),
    Start(StartError),
    /// The FECS-reported MAIN context size exceeds the mapped golden/MAIN
    /// region capacity; refused before golden save so FECS cannot overrun it.
    ContextTooLarge,
}

impl RunError {
    pub const fn detail(self) -> u32 {
        match self {
            Self::InvalidList => 1,
            Self::InvalidAddresses => 2,
            Self::Buffers => 3,
            Self::State(error) => 0x100 | error.detail(),
            Self::Reset => 0x40,
            Self::Init(status) => 0x1_0000 | status.0,
            Self::Start(error) => 0x1000 | error.detail(),
            Self::ContextTooLarge => 0x50,
        }
    }
}

/// Complete GR bring-up diagnostics. `ok()` is false when golden context
/// creation failed or could not retire its scratch context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GrRunReport {
    pub topology: Topology,
    pub context: GrContextSizes,
    pub golden: GoldenOutcome,
}

impl GrRunReport {
    pub fn ok(&self) -> bool {
        self.golden.status == NvStatus::OK && !self.golden.unload_failed
    }
}

/// Snapshot of the PMC enable word, the four hub MMU debug-buffer registers
/// and their four copies, restored after a diagnostic GR run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MmuState {
    pmc_enable: u32,
    hub: [u32; 4],
    copies: [u32; 4],
}

impl MmuState {
    /// Zero-valid placeholder for owners that do not currently hold GR.
    pub const EMPTY: Self = Self {
        pmc_enable: 0,
        hub: [0; 4],
        copies: [0; 4],
    };
}

fn read_valid<I: Io>(io: &mut I, register: u32) -> Result<u32, StateError> {
    let value = io.read32(register);
    if is_pri_error(value) {
        Err(StateError::Unreadable)
    } else {
        Ok(value)
    }
}

/// Reads the PMC enable word, hub MMU registers and copy registers before a
/// GR bring-up so [`restore_gr_state`] can put them back.
pub fn save_mmu_state<I: Io>(io: &mut I) -> Result<MmuState, StateError> {
    let pmc_enable = read_valid(io, PMC_ENABLE)?;
    let mut hub = [0u32; 4];
    for (slot, &register) in hub.iter_mut().zip(MMU_HUB.iter()) {
        *slot = read_valid(io, register)?;
    }
    let mut copies = [0u32; 4];
    for (slot, &register) in copies.iter_mut().zip(MMU_HUB.iter()) {
        *slot = read_valid(io, register + MMU_COPY_OFFSET)?;
    }
    Ok(MmuState {
        pmc_enable,
        hub,
        copies,
    })
}

fn configure_hub<I: Io>(
    io: &mut I,
    write_shifted: u32,
    read_shifted: u32,
) -> Result<[u32; 4], StateError> {
    let ctrl = read_valid(io, FB_MMU_CTRL)?;
    io.write32(FB_MMU_CTRL, (ctrl & !MMU_CTRL_BITS) | MMU_CTRL_BITS);
    let debug = read_valid(io, FB_MMU_DEBUG_CTRL)?;
    io.write32(FB_MMU_DEBUG_CTRL, (debug & !MMU_SIZE_BITS) | MMU_SIZE_VALUE);
    io.write32(FB_MMU_WRITE, write_shifted);
    io.write32(FB_MMU_READ, read_shifted);
    let hub = [
        read_valid(io, FB_MMU_CTRL)?,
        read_valid(io, FB_MMU_DEBUG_CTRL)?,
        read_valid(io, FB_MMU_WRITE)?,
        read_valid(io, FB_MMU_READ)?,
    ];
    if hub[0] & MMU_CTRL_BITS != MMU_CTRL_BITS
        || hub[1] & MMU_SIZE_BITS != MMU_SIZE_VALUE
        || hub[2] != write_shifted
        || hub[3] != read_shifted
    {
        return Err(StateError::Hub);
    }
    Ok(hub)
}

fn configure_mmu_buffers<I: Io>(io: &mut I, write_fb: u64, read_fb: u64) -> Result<(), StateError> {
    let write_shifted = (write_fb >> 8) as u32;
    let read_shifted = (read_fb >> 8) as u32;
    let hub = configure_hub(io, write_shifted, read_shifted)?;
    for (index, &value) in hub.iter().enumerate() {
        io.write32(MMU_HUB[index] + MMU_COPY_OFFSET, value);
    }
    for (index, &wanted) in hub.iter().enumerate() {
        let value = read_valid(io, MMU_HUB[index] + MMU_COPY_OFFSET)?;
        if (value ^ wanted) & MMU_COPY_BITS[index] != 0 {
            return Err(StateError::Copies);
        }
    }
    Ok(())
}

/// Quiesces PGRAPH/PFIFO, restores the saved hub MMU registers and copies,
/// then restores the original `NV_PMC_ENABLE` word. Every step is verified by
/// readback; a failure leaves the first failing step's error.
pub fn restore_gr_state<I: Io>(io: &mut I, state: &MmuState) -> Result<(), StateError> {
    let off = state.pmc_enable & !RESET_BITS;
    io.write32(PMC_ENABLE, off);
    io.delay_us(2);
    let disabled = read_valid(io, PMC_ENABLE)?;
    if disabled & RESET_BITS != 0 {
        return Err(StateError::DisableGr);
    }

    let ctrl = read_valid(io, FB_MMU_CTRL)?;
    io.write32(
        FB_MMU_CTRL,
        (ctrl & !MMU_CTRL_BITS) | (state.hub[0] & MMU_CTRL_BITS),
    );
    let debug = read_valid(io, FB_MMU_DEBUG_CTRL)?;
    io.write32(
        FB_MMU_DEBUG_CTRL,
        (debug & !MMU_SIZE_BITS) | (state.hub[1] & MMU_SIZE_BITS),
    );
    io.write32(FB_MMU_WRITE, state.hub[2]);
    io.write32(FB_MMU_READ, state.hub[3]);
    let restored = [
        read_valid(io, FB_MMU_CTRL)?,
        read_valid(io, FB_MMU_DEBUG_CTRL)?,
        read_valid(io, FB_MMU_WRITE)?,
        read_valid(io, FB_MMU_READ)?,
    ];
    if restored[0] & MMU_CTRL_BITS != state.hub[0] & MMU_CTRL_BITS
        || restored[1] & MMU_SIZE_BITS != state.hub[1] & MMU_SIZE_BITS
        || restored[2] != state.hub[2]
        || restored[3] != state.hub[3]
    {
        return Err(StateError::Hub);
    }
    for (index, &value) in state.copies.iter().enumerate() {
        io.write32(MMU_HUB[index] + MMU_COPY_OFFSET, value);
    }
    for (index, &wanted) in state.copies.iter().enumerate() {
        let value = read_valid(io, MMU_HUB[index] + MMU_COPY_OFFSET)?;
        if (value ^ wanted) & MMU_COPY_BITS[index] != 0 {
            return Err(StateError::Copies);
        }
    }

    io.write32(PMC_ENABLE, state.pmc_enable);
    io.delay_us(2);
    if read_valid(io, PMC_ENABLE)? != state.pmc_enable {
        return Err(StateError::RestorePmc);
    }
    Ok(())
}

fn clear_fecs_mailbox<I: Io>(io: &mut I) -> Result<(), StartError> {
    io.write32(FECS_MAILBOX0, 0);
    let value = io.read32(FECS_MAILBOX0);
    if is_pri_error(value) {
        return Err(StartError::BusLost);
    }
    if value != 0 {
        return Err(StartError::MailboxNotCleared);
    }
    Ok(())
}

fn push_fecs_method<I: Io>(io: &mut I, method: u32, data: u32) -> Result<(), StartError> {
    clear_fecs_mailbox(io)?;
    io.write32(FECS_METHOD_DATA, data);
    io.write32(FECS_METHOD_PUSH, method);
    Ok(())
}

fn poll_fecs_mailbox<I: Io>(
    io: &mut I,
    ready: impl Fn(u32) -> bool,
    timeout: StartError,
) -> Result<u32, StartError> {
    for _ in 0..MAILBOX_POLLS {
        let value = io.read32(FECS_MAILBOX0);
        if is_pri_error(value) {
            return Err(StartError::BusLost);
        }
        if ready(value) {
            return Ok(value);
        }
        io.delay_us(MAILBOX_POLL_DELAY_US);
    }
    Err(timeout)
}

fn start_loaded_falcon<I: Io>(io: &mut I, base: u32) -> Result<(), StartError> {
    let cpuctl = io.read32(base + FALCON_CPUCTL);
    if is_pri_error(cpuctl) {
        return Err(StartError::BusLost);
    }
    let target = if cpuctl & FALCON_CPUCTL_ALIAS_EN != 0 {
        base + FALCON_CPUCTL_ALIAS
    } else {
        base + FALCON_CPUCTL
    };
    io.write32(target, FALCON_CPUCTL_STARTCPU);
    Ok(())
}

/// Starts the already-loaded GPCCS and FECS falcons, waits for FECS mailbox
/// readiness (`bit 0`), rejects unsupported mailbox 6 words `0x16..=0x18`,
/// arms the FECS watchdog and host interrupt, and queries the four GP10x
/// context buffer sizes. Each size must be a non-fault value in
/// `[MIN_CONTEXT_BYTES, MAX_CONTEXT_BYTES]`.
pub fn start_fecs_gpccs<I: Io>(io: &mut I) -> Result<GrContextSizes, StartError> {
    let control = io.read32(FECS_CTXSW_CONTROL);
    if is_pri_error(control) {
        return Err(StartError::BusLost);
    }
    io.write32(FECS_CTXSW_CONTROL, control & 0x7fff_ffff);
    clear_fecs_mailbox(io)?;
    io.write32(GPCCS_FALCON_BASE + FALCON_DMACTL, 0);
    io.write32(FECS_FALCON_BASE + FALCON_DMACTL, 0);
    start_loaded_falcon(io, GPCCS_FALCON_BASE)?;
    start_loaded_falcon(io, FECS_FALCON_BASE)?;
    poll_fecs_mailbox(io, |value| value & 1 != 0, StartError::ReadyTimeout)?;
    let mailbox6 = io.read32(FECS_MAILBOX6);
    if is_pri_error(mailbox6) {
        return Err(StartError::BusLost);
    }
    if matches!(mailbox6, 0x16..=0x18) {
        return Err(StartError::UnsupportedMailbox6(mailbox6));
    }
    push_fecs_method(io, FECS_METHOD_WATCHDOG, FECS_WATCHDOG_DATA)?;
    io.write32(FECS_HOST_INTERRUPT_ENABLE, FECS_HOST_INTERRUPT_VALUE);
    let mut sizes = [0u32; 4];
    for (slot, &method) in sizes.iter_mut().zip(FECS_CONTEXT_METHODS.iter()) {
        push_fecs_method(io, method, 0)?;
        let value = poll_fecs_mailbox(io, |value| value != 0, StartError::SizeTimeout(method))?;
        if !(MIN_CONTEXT_BYTES..=MAX_CONTEXT_BYTES).contains(&value) {
            return Err(StartError::InvalidSize { method, value });
        }
        *slot = value;
    }
    Ok(GrContextSizes {
        main: sizes[0],
        zcull: sizes[1],
        pm: sizes[2],
        preempt: sizes[3],
    })
}

fn valid_init_lists(lists: &NetlistInitLists<'_>) -> bool {
    gp106_gr_init::sw_nonctx_ok(lists.sw_nonctx)
        && !lists.sw_ctx_load.is_empty()
        && !lists.sw_bundle_init.is_empty()
        && !lists.sw_method_init.is_empty()
        && gr_golden::gp100::sw_ctx_load_ok(lists.sw_ctx_load)
        && gr_golden::gp100::bundles_ok(lists.sw_bundle_init)
        && (lists.sw_veid_bundle_init.is_empty()
            || gr_golden::gp100::bundles_ok(lists.sw_veid_bundle_init))
        && gr_golden::gp100::methods_ok(lists.sw_method_init, |class_id| {
            matches!(class_id, 0x902d | 0xc197 | 0xc1c0)
        })
}

fn validate_addresses(instance_fb: u64, write_fb: u64, read_fb: u64) -> Result<(), RunError> {
    let aligned = |address: u64, bytes: u64| {
        address != 0
            && address & 0xfff == 0
            && address
                .checked_add(bytes)
                .is_some_and(|end| end <= VRAM_LIMIT)
    };
    if !aligned(instance_fb, 0x1000)
        || !aligned(write_fb, MMU_BUFFER_BYTES)
        || !aligned(read_fb, MMU_BUFFER_BYTES)
    {
        return Err(RunError::InvalidAddresses);
    }
    Ok(())
}

fn cycle_gr<I: Io>(io: &mut I) -> Result<(), RunError> {
    let pmc = io.read32(PMC_ENABLE);
    if is_pri_error(pmc) {
        return Err(RunError::Reset);
    }
    io.write32(PMC_ENABLE, pmc & !RESET_BITS);
    io.delay_us(2);
    let off = io.read32(PMC_ENABLE);
    if is_pri_error(off) || off & RESET_BITS != 0 {
        return Err(RunError::Reset);
    }
    io.write32(PMC_ENABLE, pmc | RESET_BITS);
    io.delay_us(2);
    let on = io.read32(PMC_ENABLE);
    if is_pri_error(on) || on & RESET_BITS != RESET_BITS {
        return Err(RunError::Reset);
    }
    Ok(())
}

/// Runs PGRAPH reset/setup, the hub MMU debug-buffer programming, FECS/GPCCS
/// start and context-size discovery, checks the FECS MAIN context size against
/// `main_ctx_capacity`, and creates the golden context over the caller-mapped
/// GR staging/main VAs. The caller owns any later cleanup ([`restore_gr_state`])
/// and must not release the staging VRAM while FECS may still be bound to the
/// instance.
pub fn run_gr<I: Io>(
    io: &mut I,
    lists: &NetlistInitLists<'_>,
    global_cbs: &GlobalCtxBuffers,
    instance_fb: u64,
    mmu_write_fb: u64,
    mmu_read_fb: u64,
    main_ctx_capacity: u32,
) -> Result<GrRunReport, RunError> {
    if !valid_init_lists(lists) {
        return Err(RunError::InvalidList);
    }
    if global_cbs.bundle_cb_size == 0
        || global_cbs.attrib_cb_size == 0
        || !matches!(gr_golden::validate_global_cb_vas(global_cbs), Ok(true))
    {
        return Err(RunError::Buffers);
    }
    validate_addresses(instance_fb, mmu_write_fb, mmu_read_fb)?;
    cycle_gr(io)?;
    configure_mmu_buffers(io, mmu_write_fb, mmu_read_fb).map_err(RunError::State)?;
    let topology = gp106_gr_init::init(io, lists.sw_nonctx).map_err(RunError::Init)?;
    let context = start_fecs_gpccs(io).map_err(RunError::Start)?;
    if context.main == 0 || context.main > main_ctx_capacity {
        return Err(RunError::ContextTooLarge);
    }
    let golden = gp104_gr_boot::create_golden(io, instance_fb, &topology, lists, global_cbs);
    Ok(GrRunReport {
        topology,
        context,
        golden,
    })
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::gr_golden::{
        FECS_MAILBOX0_CLEAR, FECS_METHOD_BIND, FECS_METHOD_GOLDEN_SAVE, FECS_METHOD_PUSH,
        FECS_METHOD_SAVE, FE_BUNDLE_ADDR, FE_BUNDLE_DATA, FE_CTXSW_HALT_REG, FE_CTXSW_USER_STATE,
        FE_METHOD_ADDR, FE_METHOD_DATA, GR_CLK_GATE_CTRL, GR_CUR_CTX, PMC_ENABLE, PMC_ENABLE_GR,
    };
    use std::collections::BTreeMap;
    use std::vec::Vec;

    const MAIN: u32 = 0x10_0000;
    const ZCULL: u32 = 0x2_0000;
    const PM: u32 = 0x3_0000;
    const PREEMPT: u32 = 0x4_0000;
    const PMC_INITIAL: u32 = PMC_ENABLE_GR | PMC_ENABLE_FIFO | (1 << 13);
    const HUB_INITIAL: [u32; 4] = [0x0100_8063, 0x0002_0011, 0x0123_4500, 0x0123_6500];
    const COPIES_INITIAL: [u32; 4] = [0x0000_0001, 0x0002_0011, 0x0123_4500, 0x0123_6500];
    const GR_CONFIG: u32 = 0x0040_9604;
    const LTC_COUNT_REG: u32 = 0x0012_006c;
    const FECS_CPUCTL: u32 = FECS_FALCON_BASE + FALCON_CPUCTL;
    const FECS_CPUCTL_ALIAS: u32 = FECS_FALCON_BASE + FALCON_CPUCTL_ALIAS;
    const GPCCS_CPUCTL: u32 = GPCCS_FALCON_BASE + FALCON_CPUCTL;
    const INSTANCE: u64 = 0x10_0000;
    const MMU_WRITE: u64 = 0x132c_0000;
    const MMU_READ: u64 = 0x132e_0000;

    struct Gr107 {
        regs: BTreeMap<u32, u32>,
        writes: Vec<(u32, u32)>,
        fecs_started: bool,
        gpccs_started: bool,
        reject_mailbox6: Option<u32>,
    }

    impl Gr107 {
        fn new() -> Self {
            let mut regs = BTreeMap::new();
            regs.insert(PMC_ENABLE, PMC_INITIAL);
            regs.insert(GR_CUR_CTX, 0x8000_0100);
            regs.insert(GR_CONFIG, 0x0008_0000 | 2);
            regs.insert(LTC_COUNT_REG, 2);
            regs.insert(FE_CTXSW_HALT_REG, 0x1800);
            regs.insert(GR_CLK_GATE_CTRL, 0xfe07_bfe7);
            regs.insert(0x41_9a3c, 0xff);
            regs.insert(0x40_8850, 0x1234);
            regs.insert(0x40_8958, 0x5678);
            regs.insert(0x10_0c80, HUB_INITIAL[0]);
            regs.insert(0x10_0cc4, HUB_INITIAL[1]);
            regs.insert(0x10_0cc8, HUB_INITIAL[2]);
            regs.insert(0x10_0ccc, HUB_INITIAL[3]);
            for (index, &_value) in HUB_INITIAL.iter().enumerate() {
                regs.insert(MMU_HUB[index] + MMU_COPY_OFFSET, COPIES_INITIAL[index]);
            }
            // GP107: two GPCs with 2 + 1 TPCs (GTX 1050 Mobile geometry).
            for (gpc, (tpcs, mask)) in [(2u32, 0x3u32), (1, 0x1)].into_iter().enumerate() {
                let base = 0x50_0000 + gpc as u32 * 0x8000;
                regs.insert(base + 0x2608, tpcs);
                regs.insert(base + 0xc30, mask);
                regs.insert(base + 0xc50, 1);
            }
            // FECS reports the alias-enabled CPUCTL layout; GPCCS uses CPUCTL.
            regs.insert(FECS_FALCON_BASE + FALCON_CPUCTL, FALCON_CPUCTL_ALIAS_EN);
            Self {
                regs,
                writes: Vec::new(),
                fecs_started: false,
                gpccs_started: false,
                reject_mailbox6: None,
            }
        }
    }

    impl Io for Gr107 {
        fn read32(&mut self, offset: u32) -> u32 {
            match offset {
                FECS_MAILBOX0 => self.regs.get(&offset).copied().unwrap_or(0),
                FECS_CPUCTL => self
                    .regs
                    .get(&offset)
                    .copied()
                    .unwrap_or(FALCON_CPUCTL_ALIAS_EN),
                GPCCS_CPUCTL => self.regs.get(&offset).copied().unwrap_or(0),
                FECS_MAILBOX6 => self.reject_mailbox6.unwrap_or(0),
                GR_CUR_CTX => self.regs.get(&offset).copied().unwrap_or(0),
                LTC_COUNT_REG => 2,
                _ => self.regs.get(&offset).copied().unwrap_or(0),
            }
        }

        fn write32(&mut self, offset: u32, value: u32) {
            self.writes.push((offset, value));
            self.regs.insert(offset, value);
            if offset == FECS_MAILBOX0_CLEAR {
                self.regs.insert(FECS_MAILBOX0, 0);
            }
            let fecs_target = if self.regs.get(&FECS_CPUCTL).copied().unwrap_or(0)
                & FALCON_CPUCTL_ALIAS_EN
                != 0
            {
                FECS_CPUCTL_ALIAS
            } else {
                FECS_CPUCTL
            };
            if offset == fecs_target && value == FALCON_CPUCTL_STARTCPU {
                self.fecs_started = true;
                self.regs.insert(FECS_MAILBOX0, 1);
            }
            if offset == GPCCS_CPUCTL && value == FALCON_CPUCTL_STARTCPU {
                self.gpccs_started = true;
            }
            if offset == FECS_METHOD_PUSH {
                match value {
                    method if method == FECS_METHOD_WATCHDOG => {
                        // No mailbox answer; the next method clears it.
                    }
                    0x10 => {
                        self.regs.insert(FECS_MAILBOX0, MAIN);
                    }
                    0x16 => {
                        self.regs.insert(FECS_MAILBOX0, ZCULL);
                    }
                    0x25 => {
                        self.regs.insert(FECS_MAILBOX0, PM);
                    }
                    0x1a => {
                        self.regs.insert(FECS_MAILBOX0, PREEMPT);
                    }
                    FECS_METHOD_BIND => {
                        self.regs.insert(FECS_MAILBOX0, 0x10);
                    }
                    FECS_METHOD_SAVE | FECS_METHOD_GOLDEN_SAVE => {
                        self.regs.insert(FECS_MAILBOX0, 1);
                    }
                    _ => {}
                }
            }
            // The FEM/ctxsw registers halting handshake reads back clear.
            if offset == FE_CTXSW_USER_STATE {
                self.regs.insert(offset, value & !0x10);
            }
            if offset == 0x10_0c80 {
                self.regs
                    .insert(offset, (value & 0x1800) | (HUB_INITIAL[0] & !0x1800));
            }
            if offset == 0x10_0cc4 {
                self.regs.insert(
                    offset,
                    (value & 0x0006_0000) | (HUB_INITIAL[1] & !0x0006_0000),
                );
            }
        }

        fn delay_us(&mut self, _microseconds: u32) {}
    }

    struct Lists {
        nonctx: Vec<u8>,
        bundle: Vec<u8>,
        ctx: Vec<u8>,
        methods: Vec<u8>,
        veid: Vec<u8>,
    }

    impl Lists {
        fn init(&self) -> NetlistInitLists<'_> {
            NetlistInitLists {
                sw_nonctx: &self.nonctx,
                sw_bundle_init: &self.bundle,
                sw_ctx_load: &self.ctx,
                sw_method_init: &self.methods,
                sw_veid_bundle_init: &self.veid,
            }
        }
    }

    fn lists() -> Lists {
        fn words(list: &[u32]) -> Vec<u8> {
            list.iter().flat_map(|word| word.to_le_bytes()).collect()
        }
        Lists {
            nonctx: words(&[0x40_80a0, 7, 0x41_8000, 9]),
            bundle: words(&[4, 0xdead_beef]),
            ctx: words(&[0x40_4000, 0, 0x1234_5678]),
            methods: words(&[0x0080_902d, 0xcafe_babe]),
            veid: Vec::new(),
        }
    }

    fn buffers() -> GlobalCtxBuffers {
        // Same GPU VAs the real GP106/GP107 plan assigns inside GR_STAGING_VA_BASE.
        GlobalCtxBuffers {
            bundle_cb_va: super::super::gr_plan::GR_STAGING_VA_BASE + 0x1000,
            bundle_cb_size: 0x3000,
            pagepool_va: super::super::gr_plan::GR_STAGING_VA_BASE + 0x4000,
            attrib_cb_va: super::super::gr_plan::GR_STAGING_VA_BASE + 0x2_4000,
            attrib_cb_size: 0x20_7c00,
        }
    }

    #[test]
    fn starts_falcons_queries_sizes_and_builds_golden_context() {
        let lists = lists();
        let mut io = Gr107::new();
        let report = run_gr(
            &mut io,
            &lists.init(),
            &buffers(),
            INSTANCE,
            MMU_WRITE,
            MMU_READ,
            MAIN,
        )
        .expect("GR bring-up on mock GP107");
        assert_eq!(
            report.context,
            GrContextSizes {
                main: MAIN,
                zcull: ZCULL,
                pm: PM,
                preempt: PREEMPT,
            }
        );
        assert_eq!(
            (
                report.topology.gpc_count,
                report.topology.tpc_count,
                report.topology.rop_count
            ),
            (2, 3, 2)
        );
        assert_eq!(
            (
                report.golden.status,
                report.golden.step,
                report.golden.unload_failed
            ),
            (NvStatus::OK, 7, false)
        );
        assert!(report.ok());
        assert!(io.fecs_started && io.gpccs_started);

        // GPCCS starts before FECS, both through their loaded Falcon centers.
        let gpccs = io
            .writes
            .iter()
            .position(|&(reg, value)| {
                reg == GPCCS_FALCON_BASE + FALCON_CPUCTL && value == FALCON_CPUCTL_STARTCPU
            })
            .unwrap();
        let fecs = io
            .writes
            .iter()
            .position(|&(reg, value)| {
                reg == FECS_FALCON_BASE + FALCON_CPUCTL_ALIAS && value == FALCON_CPUCTL_STARTCPU
            })
            .unwrap();
        assert!(gpccs < fecs);

        // Hub MMU debug buffers are programmed and copied to the GPC copies.
        let word = |offset: u32| {
            io.writes
                .iter()
                .rev()
                .find(|&&(reg, _)| reg == offset)
                .map(|&(_, value)| value)
                .unwrap()
        };
        assert_eq!(word(FB_MMU_WRITE), (MMU_WRITE >> 8) as u32);
        assert_eq!(word(FB_MMU_READ), (MMU_READ >> 8) as u32);
        assert_eq!(
            word(FB_MMU_WRITE + MMU_COPY_OFFSET),
            (MMU_WRITE >> 8) as u32
        );
        assert_eq!(word(FB_MMU_READ + MMU_COPY_OFFSET), (MMU_READ >> 8) as u32);

        // Watchdog, host interrupt and the four context-size methods were pushed.
        assert!(io.writes.contains(&(FECS_METHOD_DATA, FECS_WATCHDOG_DATA)));
        assert!(io
            .writes
            .contains(&(FECS_METHOD_PUSH, FECS_METHOD_WATCHDOG)));
        assert!(io
            .writes
            .contains(&(FECS_HOST_INTERRUPT_ENABLE, FECS_HOST_INTERRUPT_VALUE)));
        for method in FECS_CONTEXT_METHODS {
            assert!(io.writes.contains(&(FECS_METHOD_PUSH, method)));
        }

        // Golden context replayed lists and bound/saved/unloaded the instance.
        assert!(io.writes.contains(&(0x40_4000, 0x1234_5678)));
        assert!(io.writes.contains(&(FE_BUNDLE_DATA, 0xdead_beef)));
        assert!(io.writes.contains(&(FE_BUNDLE_ADDR, 4)));
        assert!(io.writes.contains(&(FE_METHOD_DATA, 0xcafe_babe)));
        assert!(io.writes.contains(&(FE_METHOD_ADDR, 0x8080_902d)));
        assert!(io.writes.contains(&(0x41_9a3c, 0xeb)));
        assert!(io
            .writes
            .contains(&(FECS_METHOD_DATA, ((INSTANCE >> 12) as u32) | 0x8000_0000)));
        assert!(io.writes.contains(&(FECS_METHOD_PUSH, FECS_METHOD_BIND)));
        assert!(io
            .writes
            .contains(&(FECS_METHOD_PUSH, FECS_METHOD_GOLDEN_SAVE)));
        assert!(io.writes.contains(&(FECS_METHOD_PUSH, FECS_METHOD_SAVE)));
    }

    #[test]
    fn invalid_inputs_fail_before_any_register_access() {
        let lists = lists();
        let bad_nonctx = [0u8; 8];
        let invalid = NetlistInitLists {
            sw_nonctx: &bad_nonctx,
            ..lists.init()
        };
        let mut io = Gr107::new();
        assert_eq!(
            run_gr(
                &mut io,
                &invalid,
                &buffers(),
                INSTANCE,
                MMU_WRITE,
                MMU_READ,
                MAIN
            ),
            Err(RunError::InvalidList)
        );
        assert!(io.writes.is_empty());

        let mut no_buffers = buffers();
        no_buffers.bundle_cb_va = 0;
        assert_eq!(
            run_gr(
                &mut io,
                &lists.init(),
                &no_buffers,
                INSTANCE,
                MMU_WRITE,
                MMU_READ,
                MAIN
            ),
            Err(RunError::Buffers)
        );
        assert_eq!(
            run_gr(
                &mut io,
                &lists.init(),
                &buffers(),
                INSTANCE + 0x800,
                MMU_WRITE,
                MMU_READ,
                MAIN
            ),
            Err(RunError::InvalidAddresses)
        );
        assert_eq!(
            run_gr(
                &mut io,
                &lists.init(),
                &buffers(),
                INSTANCE,
                MMU_WRITE,
                1 << 37,
                MAIN
            ),
            Err(RunError::InvalidAddresses)
        );
        assert!(io.writes.is_empty());
    }

    #[test]
    fn rejects_fecs_readiness_mailbox6_and_bad_context_sizes() {
        let lists = lists();
        let mut mb6 = Gr107::new();
        mb6.reject_mailbox6 = Some(0x16);
        let mut io = mb6;
        let error = run_gr(
            &mut io,
            &lists.init(),
            &buffers(),
            INSTANCE,
            MMU_WRITE,
            MMU_READ,
            MAIN,
        )
        .expect_err("mailbox 6 = 0x16 must fail");
        assert_eq!(
            error,
            RunError::Start(StartError::UnsupportedMailbox6(0x16))
        );

        // A FECS MAIN size larger than the mapped golden/MAIN region is
        // refused before the golden save.
        let mut too_small = Gr107::new();
        assert_eq!(
            run_gr(
                &mut too_small,
                &lists.init(),
                &buffers(),
                INSTANCE,
                MMU_WRITE,
                MMU_READ,
                MAIN - 1,
            ),
            Err(RunError::ContextTooLarge)
        );
        assert!(!too_small
            .writes
            .contains(&(FECS_METHOD_PUSH, FECS_METHOD_GOLDEN_SAVE)));
        assert!(!too_small
            .writes
            .contains(&(FECS_METHOD_PUSH, FECS_METHOD_BIND)));

        // A context size below 4 KiB is refused.
        struct SizeIo {
            sizes: [u32; 4],
            index: usize,
            mailbox: u32,
        }
        impl Io for SizeIo {
            fn read32(&mut self, offset: u32) -> u32 {
                match offset {
                    FECS_MAILBOX0 => self.mailbox,
                    FECS_MAILBOX6 => 0,
                    FECS_CPUCTL => 0,
                    GPCCS_CPUCTL => 0,
                    _ => 0,
                }
            }
            fn write32(&mut self, offset: u32, value: u32) {
                match offset {
                    FECS_MAILBOX0 => self.mailbox = value,
                    GPCCS_CPUCTL if value == FALCON_CPUCTL_STARTCPU => {}
                    FECS_CPUCTL if value == FALCON_CPUCTL_STARTCPU => self.mailbox = 1,
                    FECS_MAILBOX0_CLEAR => self.mailbox = 0,
                    FECS_METHOD_PUSH => {
                        if let Some(index) = FECS_CONTEXT_METHODS
                            .iter()
                            .position(|&method| method == value)
                        {
                            self.index = index;
                            self.mailbox = self.sizes[index];
                        }
                    }
                    _ => {}
                }
            }
            fn delay_us(&mut self, _microseconds: u32) {}
        }
        let mut size_io = SizeIo {
            sizes: [MAIN, ZCULL, 0x800, PREEMPT],
            index: 0,
            mailbox: 0,
        };
        assert_eq!(
            start_fecs_gpccs(&mut size_io),
            Err(StartError::InvalidSize {
                method: 0x25,
                value: 0x800
            })
        );
    }

    #[test]
    fn real_container_netlist_runs_through_gr_bringup_mock() {
        let Some(path) = std::env::var_os("NV_WIN_PASCAL_FIRMWARE") else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        let pack = crate::gpu::firmware_pack::Pack::parse(&bytes).unwrap();
        let plan = super::super::gr_plan::plan(&pack, 0x137).unwrap();
        let mut workspace = std::boxed::Box::new(crate::gpu::firmware_unpack::Workspace::new());
        let mut scratch = std::vec![0u8; plan.netlist_bytes];
        let lists =
            super::super::gr_plan::parse_netlist(&pack, &mut scratch, &mut workspace).unwrap();
        let mut io = Gr107::new();
        let report = run_gr(
            &mut io,
            &lists,
            &plan.global_ctx_buffers(),
            INSTANCE,
            INSTANCE + plan.mmu_write_offset,
            INSTANCE + plan.mmu_read_offset,
            plan.golden_ctx_bytes as u32,
        )
        .expect("real GP102/GP10x netlist must run through GR bring-up");
        assert!(report.ok());
        assert_eq!(report.context.main, MAIN);
        assert_eq!(report.context.preempt, PREEMPT);
        assert_eq!(report.golden.step, 7);
    }

    #[test]
    fn mmu_state_snapshot_quiesces_and_restores_registers() {
        let mut io = Gr107::new();
        let state = save_mmu_state(&mut io).expect("MMU hub snapshot");
        assert_eq!(state.pmc_enable, PMC_INITIAL);
        assert_eq!(state.hub, HUB_INITIAL);
        assert_eq!(state.copies, COPIES_INITIAL);
        configure_mmu_buffers(&mut io, MMU_WRITE, MMU_READ).expect("hub configure");
        assert_eq!(io.read32(FB_MMU_WRITE), (MMU_WRITE >> 8) as u32);
        restore_gr_state(&mut io, &state).expect("restore MMU hub state");
        assert_eq!(io.read32(PMC_ENABLE), PMC_INITIAL);
        for index in 0..4 {
            assert_eq!(
                io.read32(FB_MMU_CTRL + [0, 0x44, 0x48, 0x4c][index]),
                HUB_INITIAL[index]
            );
            assert_eq!(
                io.read32(MMU_HUB[index] + MMU_COPY_OFFSET),
                COPIES_INITIAL[index]
            );
        }
        // The cleanup cycle cleared GR+PFIFO and then restored the saved word.
        let clears = io
            .writes
            .iter()
            .filter(|&&(reg, value)| reg == PMC_ENABLE && value & RESET_BITS == 0)
            .count();
        assert_eq!(clears, 1);
    }
}
