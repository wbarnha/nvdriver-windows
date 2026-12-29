//! Fail-closed pre-GSP StartDevice preflight for Pascal GP10x parts.
//!
//! [`attempt_start`] runs at PASSIVE_LEVEL after the StartDevice gate admits a
//! GP10x Pascal chip to [`StartGate::PreGspBoot`](../../gpu/start_gate/enum.StartGate.html).
//! It is the first, read-only stage of the Pascal bring-up (#86):
//!
//! 1. read the same ten BAR0 registers as the refusal probe (`PreGspProbe` lines,
//!    no writes);
//! 2. stop at `NotPosted` when VBIOS devinit has not completed (devinit itself
//!    is not implemented on this path);
//! 3. load and validate the staged `pascal_gp10x.bin` container (`NVRSFW01`,
//!    role records and sizes checked, `PreGspFw` record);
//! 4. stop at `HardwareBootNotWired`: no WPR/ACR/PMU/FECS register sequence is
//!    issued yet, so StartDevice returns [`unsupported_start_status`].
//!
//! Every stop returns the same `STATUS_NOT_SUPPORTED` as the old refusal, so
//! the adapter stays Code 43 and returns through `finish_start` ->
//! `stop_runtime`, the single failed-start unwind. No BAR0 write, GSP command
//! or FLR/SBR happens on this path. The preconditions, probe, firmware
//! validation, logging and failure ordering stay in place when the hardware
//! boot sequence replaces the final stop.

#![forbid(unsafe_code)]

use super::state_probe::{
    format_probe_line, is_unreadable, PreGspStateProbe, ProbeLine, PROBE_LINE_CAP,
};
use crate::gpu::chip_arch::ArchFamily;
use crate::gpu::firmware_pack::{self, Error as PackError, MissingPascalRole, Pack};
use crate::gpu::start_gate::{chip_codename, family_name, unsupported_start_status};
use crate::gpu::{MmioAccess, ProbedIdentity};
use nv_win_abi::NtStatus;

/// Stage of the pre-GSP path that stopped. Numeric values are stable for
/// `PreGspStop` klog records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum PreGspStage {
    /// Family/chip coverage and the read-only POSTed state check.
    Card = 0,
    /// Staged `pascal_gp10x.bin` load, `NVRSFW01` parse and role validation.
    Firmware = 1,
    /// WPR/ACR/PMU/FECS hardware boot (not wired in this build).
    HardwareBoot = 2,
    /// Read-only Falcon/fuse configuration registers (`PreGspCfg`).
    Inputs = 3,
}

/// Why the pre-GSP StartDevice path stopped before publishing a WDDM adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreGspStop {
    /// No live pre-GSP hardware boot sequence is wired in this build.
    HardwareBootNotWired,
    /// The identity is not a GP10x Pascal part covered by the staged container.
    UnsupportedChip(u32),
    /// The card did not report VBIOS devinit completed in `NV_PTOP_SCRATCH0`.
    NotPosted,
    /// `pascal_gp10x.bin` could not be opened or read.
    FirmwareUnavailable(NtStatus),
    /// The file is not a valid `NVRSFW01` container.
    FirmwareFormat(PackError),
    /// The container parsed but is missing a role the chip requires.
    FirmwareRole(MissingPascalRole),
    /// A critical Falcon/fuse register answered all-ones or `0xbadfXXXX`.
    InputsUnreadable(u32),
}

impl PreGspStop {
    /// Stable numeric code for the `PreGspStop` klog record (`0` is never used).
    pub const fn code(self) -> u32 {
        match self {
            Self::HardwareBootNotWired => 1,
            Self::UnsupportedChip(_) => 2,
            Self::NotPosted => 3,
            Self::FirmwareUnavailable(_) => 4,
            Self::FirmwareFormat(_) => 5,
            Self::FirmwareRole(_) => 6,
            Self::InputsUnreadable(_) => 7,
        }
    }

    /// Stage that stopped.
    pub const fn stage(self) -> PreGspStage {
        match self {
            Self::HardwareBootNotWired => PreGspStage::HardwareBoot,
            Self::UnsupportedChip(_) | Self::NotPosted => PreGspStage::Card,
            Self::InputsUnreadable(_) => PreGspStage::Inputs,
            Self::FirmwareUnavailable(_) | Self::FirmwareFormat(_) | Self::FirmwareRole(_) => {
                PreGspStage::Firmware
            }
        }
    }

    /// Stage-specific detail word (chip ID, register, NTSTATUS, parse error or role code).
    pub const fn detail(self) -> u32 {
        match self {
            Self::HardwareBootNotWired | Self::NotPosted => 0,
            Self::UnsupportedChip(chip_id) => chip_id,
            Self::InputsUnreadable(register) => register,
            Self::FirmwareUnavailable(status) => status.raw() as u32,
            Self::FirmwareFormat(error) => error.code(),
            Self::FirmwareRole(role) => role.code(),
        }
    }
}

/// `NV_PFUSE`/debug word read by the HS ACR selection (register `0x10ac08`).
pub const REG_FUSE_10AC08: u32 = 0x0010_ac08;
/// PMU Falcon IMEM/DMEM configuration word (`0x10a108`).
pub const REG_PMU_HWCFG_10A108: u32 = 0x0010_a108;
/// SEC2 Falcon IMEM/DMEM configuration word (`0x87108`).
pub const REG_SEC2_HWCFG_87108: u32 = 0x0008_7108;
/// NVDEC record-selection word (`0x21644`, bit 0 selects the registered NVDEC pack).
pub const REG_NVDEC_SELECT_21644: u32 = 0x0002_1644;
/// Every configuration register [`PreGspConfig::read`] touches, in read order.
pub const CONFIG_REGISTERS: [u32; 4] = [
    REG_FUSE_10AC08,
    REG_PMU_HWCFG_10A108,
    REG_SEC2_HWCFG_87108,
    REG_NVDEC_SELECT_21644,
];

/// Read-only inputs for the future hardware boot stages (`PreGspCfg` klog record).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PreGspConfig {
    pub debug_word: u32,
    pub pmu_hwcfg: u32,
    pub sec2_hwcfg: u32,
    pub nvdec_select: u32,
}

impl PreGspConfig {
    /// Reads [`CONFIG_REGISTERS`] through a shared borrow (no writes, no waits).
    pub fn read(io: &impl MmioAccess) -> Self {
        Self {
            debug_word: io.read32(REG_FUSE_10AC08),
            pmu_hwcfg: io.read32(REG_PMU_HWCFG_10A108),
            sec2_hwcfg: io.read32(REG_SEC2_HWCFG_87108),
            nvdec_select: io.read32(REG_NVDEC_SELECT_21644),
        }
    }

    /// First critical register that did not answer, if any. `nvdec_select` is
    /// not critical because the 4-client image is valid without NVDEC.
    pub fn first_unreadable(&self) -> Option<u32> {
        [
            (REG_FUSE_10AC08, self.debug_word),
            (REG_PMU_HWCFG_10A108, self.pmu_hwcfg),
            (REG_SEC2_HWCFG_87108, self.sec2_hwcfg),
        ]
        .into_iter()
        .find_map(|(register, value)| is_unreadable(value).then_some(register))
    }
}

/// Firmware result recorded once per pre-GSP attempt (`PreGspFw` klog record).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PreGspFirmwareLog {
    pub loaded: bool,
    pub parsed: bool,
    pub records: u32,
    /// First four bytes of the container's source-driver SHA-256, little endian.
    pub source_sha32: u32,
    /// `PreGspStop::code()` of the firmware failure, or `0` when roles validated.
    pub error_code: u32,
    /// Parse error or missing-role code when `error_code != 0`.
    pub error_detail: u32,
}

impl PreGspFirmwareLog {
    /// Packed fourth word for the `PreGspFw` klog record: `error_code << 32 | error_detail`.
    pub const fn error_word(&self) -> u64 {
        ((self.error_code as u64) << 32) | self.error_detail as u64
    }
}

/// Kernel services the pre-GSP StartDevice attempt needs (`kernel-wddm`
/// implements them over klog, `DbgPrintEx` and the staged firmware reader;
/// host tests record them).
pub trait PreGspStartOps {
    /// BAR0 register access, still mapped while the attempt runs.
    type Bar0: MmioAccess;
    /// Shared (read-only) view of the BAR0 mapping.
    fn bar0(&self) -> &Self::Bar0;
    /// Loads the raw bytes of `\SystemRoot\System32\drivers\pascal_gp10x.bin`
    /// at PASSIVE_LEVEL. Returns the file-open/read NTSTATUS on failure.
    fn load_pascal_firmware(&mut self) -> Result<&[u8], NtStatus>;
    /// Emit one read-only pre-GSP state probe line (`PreGspProbe`).
    fn log_pre_gsp_probe(&mut self, line: &[u8]);
    /// Emit the read-only Falcon/fuse configuration record (`PreGspCfg`).
    fn log_config(&mut self, config: PreGspConfig);
    /// Emit the firmware result record (`PreGspFw`).
    fn log_firmware(&mut self, log: PreGspFirmwareLog);
    /// Emit the stop record and its formatted line (`PreGspStop`).
    fn log_stop(
        &mut self,
        identity: &ProbedIdentity,
        stop: PreGspStop,
        status: NtStatus,
        line: &[u8],
    );
}

/// Runs the fail-closed pre-GSP preflight and returns the NTSTATUS StartDevice
/// must return. Today this is always [`unsupported_start_status`]
/// (`STATUS_NOT_SUPPORTED`); the function never writes BAR0 and never issues a
/// reset or firmware command.
#[inline(never)]
pub fn attempt_start(identity: &ProbedIdentity, ops: &mut impl PreGspStartOps) -> NtStatus {
    let probe = PreGspStateProbe::read(ops.bar0());
    {
        let mut line = [0u8; PROBE_LINE_CAP];
        for which in [ProbeLine::Card, ProbeLine::Protection] {
            let n = format_probe_line(&probe, which, &mut line);
            ops.log_pre_gsp_probe(&line[..n]);
        }
    }
    let config = PreGspConfig::read(ops.bar0());
    ops.log_config(config);

    let chip_id = identity.boot_id.chip_id;
    let stop =
        if identity.arch_family != ArchFamily::Pascal || !firmware_pack::is_gp10x_chip(chip_id) {
            PreGspStop::UnsupportedChip(chip_id)
        } else if probe.posted() != Some(true) {
            PreGspStop::NotPosted
        } else if let Some(register) = config.first_unreadable() {
            PreGspStop::InputsUnreadable(register)
        } else {
            let mut firmware = PreGspFirmwareLog::default();
            let outcome = evaluate_firmware(ops, &mut firmware, chip_id);
            ops.log_firmware(firmware);
            match outcome {
                Err(stop) => stop,
                Ok(()) => PreGspStop::HardwareBootNotWired,
            }
        };

    let status = unsupported_start_status();
    let mut line = [0u8; STOP_LINE_CAP];
    let n = format_stop_line(identity, stop, &mut line);
    ops.log_stop(identity, stop, status, &line[..n]);
    status
}

/// Loads, parses and validates the staged container without leaking its borrow
/// into the caller, recording the outcome in `firmware`.
#[inline(never)]
fn evaluate_firmware(
    ops: &mut impl PreGspStartOps,
    firmware: &mut PreGspFirmwareLog,
    chip_id: u32,
) -> Result<(), PreGspStop> {
    let bytes = match ops.load_pascal_firmware() {
        Ok(bytes) => bytes,
        Err(status) => {
            let stop = PreGspStop::FirmwareUnavailable(status);
            firmware.error_code = stop.code();
            firmware.error_detail = stop.detail();
            return Err(stop);
        }
    };
    firmware.loaded = true;
    let pack = match Pack::parse(bytes) {
        Ok(pack) => pack,
        Err(error) => {
            let stop = PreGspStop::FirmwareFormat(error);
            firmware.error_code = stop.code();
            firmware.error_detail = stop.detail();
            return Err(stop);
        }
    };
    firmware.parsed = true;
    firmware.records = pack.len();
    let sha = pack.source_sha256();
    firmware.source_sha32 = u32::from_le_bytes([sha[0], sha[1], sha[2], sha[3]]);
    if let Err(role) = pack.validate_for_chip(chip_id) {
        let stop = PreGspStop::FirmwareRole(role);
        firmware.error_code = stop.code();
        firmware.error_detail = stop.detail();
        return Err(stop);
    }
    Ok(())
}

/// Capacity of the formatted stop line (`klog::record_str` keeps 160 bytes).
pub const STOP_LINE_CAP: usize = 144;

struct LineWriter<'a> {
    buf: &'a mut [u8; STOP_LINE_CAP],
    len: usize,
}

impl LineWriter<'_> {
    fn push(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if self.len == self.buf.len() {
                return;
            }
            self.buf[self.len] = b;
            self.len += 1;
        }
    }

    fn push_hex(&mut self, val: u32) {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        self.push(b"0x");
        let mut started = false;
        for i in (0..8).rev() {
            let nib = ((val >> (i * 4)) & 0xf) as usize;
            if nib != 0 || started || i == 0 {
                started = true;
                self.push(&[HEX[nib]]);
            }
        }
    }
}

/// Formats `"<Family> <CHIP> (chip_id 0x...) pre-GSP stopped at <stage>: <reason>; failing StartDevice"`
/// into `buf` and returns the number of bytes written (ASCII, no terminator).
#[inline(never)]
pub fn format_stop_line(
    identity: &ProbedIdentity,
    stop: PreGspStop,
    buf: &mut [u8; STOP_LINE_CAP],
) -> usize {
    let chip_id = identity.boot_id.chip_id;
    let mut w = LineWriter { buf, len: 0 };
    w.push(family_name(identity.arch_family).as_bytes());
    w.push(b" ");
    match chip_codename(chip_id) {
        Some(name) => w.push(name.as_bytes()),
        None => w.push(b"chip"),
    }
    w.push(b" (chip_id ");
    w.push_hex(chip_id);
    w.push(b") pre-GSP stopped at ");
    w.push(match stop.stage() {
        PreGspStage::Card => b"card",
        PreGspStage::Firmware => b"firmware",
        PreGspStage::Inputs => b"inputs",
        PreGspStage::HardwareBoot => b"hardware boot",
    });
    w.push(b": ");
    match stop {
        PreGspStop::HardwareBootNotWired => w.push(b"live pre-GSP boot is not wired"),
        PreGspStop::UnsupportedChip(_) => w.push(b"chip is not covered by the GP10x container"),
        PreGspStop::NotPosted => w.push(b"VBIOS devinit not completed"),
        PreGspStop::InputsUnreadable(register) => {
            w.push(b"config register ");
            w.push_hex(register);
            w.push(b" unreadable");
        }
        PreGspStop::FirmwareUnavailable(status) => {
            w.push(b"firmware load failed (status ");
            w.push_hex(status.raw() as u32);
            w.push(b")");
        }
        PreGspStop::FirmwareFormat(error) => {
            w.push(b"container parse error ");
            w.push(error.name().as_bytes());
            w.push(b" (");
            w.push_hex(error.code());
            w.push(b")");
        }
        PreGspStop::FirmwareRole(role) => {
            w.push(b"missing role ");
            w.push(role.name().as_bytes());
            w.push(b" (");
            w.push_hex(role.code());
            w.push(b")");
        }
    }
    w.push(b"; failing StartDevice");
    w.len
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::chip_arch::{NV_PMC_BOOT_0, NV_PMC_BOOT_42};
    use crate::gpu::firmware_pack::tests::synthetic_pascal;
    use crate::gpu::GpuAdapter;
    use nv_win_abi::wddm::PciResourceBar;
    use std::vec::Vec;

    const NO_SUCH_FILE: NtStatus = NtStatus(0xc000_0034u32 as i32);

    const BAR0: PciResourceBar = PciResourceBar {
        bar_index: 0,
        flags: 0,
        physical_address: 0xf600_0000,
        size: 0x0100_0000,
    };

    struct Mmio {
        boot42: u32,
    }

    impl MmioAccess for Mmio {
        fn read32(&self, offset: u32) -> u32 {
            match offset {
                NV_PMC_BOOT_0 => 0,
                NV_PMC_BOOT_42 => self.boot42,
                _ => 0,
            }
        }
        fn write32(&mut self, _offset: u32, _value: u32) {}
    }

    /// GP107M (GTX 1050 Mobile) `PMC_BOOT_42`: chip ID 0x137, A1.
    const GP107M: Mmio = Mmio {
        boot42: (0x137 << 20) | (0xa << 16) | (0x1 << 12),
    };

    fn identity(adapter: &mut GpuAdapter) -> ProbedIdentity {
        adapter
            .start_with_bars_mmio(
                BAR0,
                PciResourceBar::default(),
                PciResourceBar::default(),
                &GP107M,
            )
            .unwrap()
    }

    struct FakeBar0 {
        values: [u32; 10],
        config: [u32; 4],
        nwrites: usize,
    }

    impl MmioAccess for FakeBar0 {
        fn read32(&self, offset: u32) -> u32 {
            if let Some(i) = crate::gpu::pre_gsp::state_probe::PROBE_REGISTERS
                .iter()
                .position(|&r| r == offset)
            {
                return self.values[i];
            }
            if let Some(i) = CONFIG_REGISTERS.iter().position(|&r| r == offset) {
                return self.config[i];
            }
            0
        }
        fn write32(&mut self, _offset: u32, _value: u32) {
            self.nwrites += 1;
        }
    }

    // GP107M-like probe values: boot0 0x137000a1, POSTed bit set, 4 GiB.
    // Index order matches PROBE_REGISTERS.
    const POSTED_GP107M: [u32; 10] = [
        0x1370_00a1,
        0x0000_0002,
        0x0000_0000,
        0x0000_00ba,
        0x0000_0000,
        0x0000_0000,
        0x0040_0080,
        0x4021_0f02,
        0x0000_0000,
        0x0000_0000,
    ];
    // Plausible readable configuration words: debug fuse bit 20 set, the traced
    // WPR hwcfg pair, registered NVDEC select. Order matches CONFIG_REGISTERS.
    const GP107M_CONFIG: [u32; 4] = [0x0010_0000, 0x400e_0100, 0x2042_0100, 1];

    struct Ops {
        bar0: FakeBar0,
        firmware: Result<Vec<u8>, NtStatus>,
        probe_lines: Vec<Vec<u8>>,
        config_logs: Vec<PreGspConfig>,
        firmware_logs: Vec<PreGspFirmwareLog>,
        stop: Option<(PreGspStop, NtStatus, Vec<u8>)>,
    }

    impl Ops {
        fn new(values: [u32; 10], firmware: Result<Vec<u8>, NtStatus>) -> Self {
            Self {
                bar0: FakeBar0 {
                    values,
                    config: GP107M_CONFIG,
                    nwrites: 0,
                },
                firmware,
                probe_lines: Vec::new(),
                config_logs: Vec::new(),
                firmware_logs: Vec::new(),
                stop: None,
            }
        }
    }

    impl PreGspStartOps for Ops {
        type Bar0 = FakeBar0;
        fn bar0(&self) -> &FakeBar0 {
            &self.bar0
        }
        fn load_pascal_firmware(&mut self) -> Result<&[u8], NtStatus> {
            match &self.firmware {
                Ok(bytes) => Ok(bytes),
                Err(status) => Err(*status),
            }
        }
        fn log_pre_gsp_probe(&mut self, line: &[u8]) {
            self.probe_lines.push(line.to_vec());
        }
        fn log_config(&mut self, config: PreGspConfig) {
            self.config_logs.push(config);
        }
        fn log_firmware(&mut self, log: PreGspFirmwareLog) {
            self.firmware_logs.push(log);
        }
        fn log_stop(
            &mut self,
            _identity: &ProbedIdentity,
            stop: PreGspStop,
            status: NtStatus,
            line: &[u8],
        ) {
            self.stop = Some((stop, status, line.to_vec()));
        }
    }

    #[test]
    fn cold_gp107m_stops_not_posted_read_only_before_firmware() {
        let mut adapter = GpuAdapter::new_added();
        let id = identity(&mut adapter);
        let mut cold = POSTED_GP107M;
        cold[1] = 0;
        let mut ops = Ops::new(cold, Err(NO_SUCH_FILE));
        assert_eq!(attempt_start(&id, &mut ops), NtStatus::NOT_SUPPORTED);
        assert_eq!(ops.bar0.nwrites, 0, "the preflight must not write BAR0");
        assert_eq!(ops.probe_lines.len(), 2);
        assert!(ops.probe_lines[0].starts_with(b"card: boot0=0x137000a1 post=0x00000000 posted=no"));
        assert!(ops.probe_lines[1].ends_with(b"(read-only, no index writes)"));
        assert_eq!(
            ops.config_logs,
            [PreGspConfig {
                debug_word: 0x0010_0000,
                pmu_hwcfg: 0x400e_0100,
                sec2_hwcfg: 0x2042_0100,
                nvdec_select: 1,
            }]
        );
        assert!(ops.firmware_logs.is_empty());
        let (stop, status, line) = ops.stop.unwrap();
        assert_eq!(stop, PreGspStop::NotPosted);
        assert_eq!(status, NtStatus::NOT_SUPPORTED);
        assert_eq!(stop.stage(), PreGspStage::Card);
        assert_eq!(stop.code(), 3);
        assert_eq!(
            line,
            b"Pascal GP107 (chip_id 0x137) pre-GSP stopped at card: VBIOS devinit not completed; failing StartDevice"
        );
        adapter.stop();
    }

    #[test]
    fn gp100_is_rejected_by_the_gp10x_preflight() {
        let mut adapter = GpuAdapter::new_added();
        let gp100 = Mmio {
            boot42: (0x130 << 20) | (0xa << 16) | (0x1 << 12),
        };
        let id = adapter
            .start_with_bars_mmio(
                BAR0,
                PciResourceBar::default(),
                PciResourceBar::default(),
                &gp100,
            )
            .unwrap();
        let mut ops = Ops::new(POSTED_GP107M, Err(NO_SUCH_FILE));
        assert_eq!(attempt_start(&id, &mut ops), NtStatus::NOT_SUPPORTED);
        assert_eq!(ops.bar0.nwrites, 0);
        assert!(ops.firmware_logs.is_empty());
        let (stop, _, line) = ops.stop.unwrap();
        assert_eq!(stop, PreGspStop::UnsupportedChip(0x130));
        assert_eq!(
            line,
            b"Pascal GP100 (chip_id 0x130) pre-GSP stopped at card: chip is not covered by the GP10x container; failing StartDevice"
        );
        adapter.stop();
    }

    #[test]
    fn posted_gp107m_missing_firmware_stops_at_firmware() {
        let mut adapter = GpuAdapter::new_added();
        let id = identity(&mut adapter);
        let status = NO_SUCH_FILE;
        let mut ops = Ops::new(POSTED_GP107M, Err(status));
        assert_eq!(attempt_start(&id, &mut ops), NtStatus::NOT_SUPPORTED);
        assert_eq!(ops.bar0.nwrites, 0);
        assert_eq!(ops.firmware_logs.len(), 1);
        let fw = ops.firmware_logs[0];
        assert!(!fw.loaded && !fw.parsed);
        assert_eq!((fw.records, fw.source_sha32), (0, 0));
        assert_eq!(
            fw.error_code,
            PreGspStop::FirmwareUnavailable(status).code()
        );
        assert_eq!(fw.error_detail, status.raw() as u32);
        assert_eq!(fw.error_word(), ((4u64) << 32) | status.raw() as u32 as u64);
        let (stop, _, line) = ops.stop.unwrap();
        assert_eq!(stop, PreGspStop::FirmwareUnavailable(status));
        assert_eq!(stop.stage(), PreGspStage::Firmware);
        assert_eq!(
            line,
            b"Pascal GP107 (chip_id 0x137) pre-GSP stopped at firmware: firmware load failed (status 0xc0000034); failing StartDevice"
        );
        adapter.stop();
    }

    #[test]
    fn posted_gp107m_invalid_container_stops_at_firmware_format() {
        let mut adapter = GpuAdapter::new_added();
        let id = identity(&mut adapter);
        let mut ops = Ops::new(POSTED_GP107M, Ok([b'x'; 64].to_vec()));
        assert_eq!(attempt_start(&id, &mut ops), NtStatus::NOT_SUPPORTED);
        let fw = ops.firmware_logs[0];
        assert!(fw.loaded && !fw.parsed);
        assert_eq!(fw.error_code, 5);
        assert_eq!(fw.error_detail, PackError::Magic.code());
        let (stop, _, line) = ops.stop.unwrap();
        assert_eq!(stop, PreGspStop::FirmwareFormat(PackError::Magic));
        assert_eq!(
            line,
            b"Pascal GP107 (chip_id 0x137) pre-GSP stopped at firmware: container parse error Magic (0x2); failing StartDevice"
        );
        adapter.stop();
    }

    #[test]
    fn posted_gp107m_with_valid_container_stops_at_hardware_boot_not_wired() {
        let mut adapter = GpuAdapter::new_added();
        let id = identity(&mut adapter);
        let container = synthetic_pascal();
        let mut ops = Ops::new(POSTED_GP107M, Ok(container));
        assert_eq!(attempt_start(&id, &mut ops), NtStatus::NOT_SUPPORTED);
        assert_eq!(ops.bar0.nwrites, 0);
        let fw = ops.firmware_logs[0];
        assert!(fw.loaded && fw.parsed);
        assert_eq!(fw.records, 43);
        assert_eq!(fw.source_sha32, 0x5a5a_5a5a);
        assert_eq!((fw.error_code, fw.error_detail, fw.error_word()), (0, 0, 0));
        let (stop, _, line) = ops.stop.unwrap();
        assert_eq!(stop, PreGspStop::HardwareBootNotWired);
        assert_eq!(stop.stage(), PreGspStage::HardwareBoot);
        assert_eq!(stop.code(), 1);
        assert_eq!(
            line,
            b"Pascal GP107 (chip_id 0x137) pre-GSP stopped at hardware boot: live pre-GSP boot is not wired; failing StartDevice"
        );
        adapter.stop();
    }

    #[test]
    fn unreadable_config_register_stops_at_inputs_before_firmware() {
        let mut adapter = GpuAdapter::new_added();
        let id = identity(&mut adapter);
        let mut ops = Ops::new(POSTED_GP107M, Ok(synthetic_pascal()));
        ops.bar0.config[1] = u32::MAX;
        assert_eq!(attempt_start(&id, &mut ops), NtStatus::NOT_SUPPORTED);
        assert_eq!(ops.bar0.nwrites, 0);
        assert_eq!(ops.probe_lines.len(), 2);
        assert_eq!(ops.config_logs.len(), 1);
        assert_eq!(ops.config_logs[0].pmu_hwcfg, u32::MAX);
        assert!(ops.firmware_logs.is_empty());
        let (stop, status, line) = ops.stop.unwrap();
        assert_eq!(stop, PreGspStop::InputsUnreadable(REG_PMU_HWCFG_10A108));
        assert_eq!(status, NtStatus::NOT_SUPPORTED);
        assert_eq!(stop.stage(), PreGspStage::Inputs);
        assert_eq!(PreGspStage::Inputs as u32, 3);
        assert_eq!(stop.code(), 7);
        assert_eq!(stop.detail(), REG_PMU_HWCFG_10A108);
        assert_eq!(
            line,
            b"Pascal GP107 (chip_id 0x137) pre-GSP stopped at inputs: config register 0x10a108 unreadable; failing StartDevice"
        );
        adapter.stop();
    }

    #[test]
    fn unreadable_badf_sec2_hwcfg_stops_and_nvdec_select_is_optional() {
        let mut adapter = GpuAdapter::new_added();
        let id = identity(&mut adapter);
        let mut ops = Ops::new(POSTED_GP107M, Err(NO_SUCH_FILE));
        ops.bar0.config[2] = 0xbadf_0200;
        assert_eq!(attempt_start(&id, &mut ops), NtStatus::NOT_SUPPORTED);
        let (stop, _, _) = ops.stop.unwrap();
        assert_eq!(stop, PreGspStop::InputsUnreadable(REG_SEC2_HWCFG_87108));
        adapter.stop();

        // 0x21644 all-ones is non-critical: the four-client image is still valid.
        let mut adapter = GpuAdapter::new_added();
        let id = identity(&mut adapter);
        let mut ops = Ops::new(POSTED_GP107M, Ok(synthetic_pascal()));
        ops.bar0.config[3] = u32::MAX;
        assert_eq!(attempt_start(&id, &mut ops), NtStatus::NOT_SUPPORTED);
        let (stop, _, line) = ops.stop.unwrap();
        assert_eq!(stop, PreGspStop::HardwareBootNotWired);
        assert!(line.starts_with(b"Pascal GP107 (chip_id 0x137) pre-GSP stopped at hardware boot"));
        adapter.stop();
    }

    #[test]
    fn config_first_unreadable_ignores_optional_nvdec_select() {
        let readable = PreGspConfig {
            debug_word: 0,
            pmu_hwcfg: 0x400e_0100,
            sec2_hwcfg: 0x2042_0100,
            nvdec_select: u32::MAX,
        };
        assert_eq!(readable.first_unreadable(), None);
        assert_eq!(
            PreGspConfig {
                debug_word: u32::MAX,
                ..readable
            }
            .first_unreadable(),
            Some(REG_FUSE_10AC08)
        );
    }

    #[test]
    fn posted_gp102_requires_the_gp102_roles_and_names_the_missing_one() {
        let mut adapter = GpuAdapter::new_added();
        let gp102 = Mmio {
            boot42: (0x132 << 20) | (0xa << 16) | (0x1 << 12),
        };
        let id = adapter
            .start_with_bars_mmio(
                BAR0,
                PciResourceBar::default(),
                PciResourceBar::default(),
                &gp102,
            )
            .unwrap();
        // A 22-record GP10x-only container is complete for GP107 but not for GP102.
        let payloads: Vec<Vec<u8>> = firmware_pack::Gp10xRole::ALL
            .iter()
            .map(|role| std::vec![0x3c; role.spec().stored_size as usize])
            .collect();
        let specs: Vec<_> = firmware_pack::Gp10xRole::ALL
            .iter()
            .map(|role| role.spec())
            .collect();
        let rows: Vec<firmware_pack::tests::Row<'_>> = specs
            .iter()
            .zip(&payloads)
            .map(|(s, p)| {
                (
                    s.descriptor,
                    s.bundle,
                    s.tag,
                    s.decoded_size,
                    s.flags,
                    p.as_slice(),
                )
            })
            .collect();
        let container = firmware_pack::tests::build(&rows);
        let mut ops = Ops::new(POSTED_GP107M, Ok(container));
        assert_eq!(attempt_start(&id, &mut ops), NtStatus::NOT_SUPPORTED);
        let fw = ops.firmware_logs[0];
        assert!(fw.loaded && fw.parsed);
        assert_eq!(fw.error_code, 6);
        let expected = MissingPascalRole::Gp102(firmware_pack::Gp102Role::GrNetlist);
        assert_eq!(fw.error_detail, expected.code());
        let (stop, _, line) = ops.stop.unwrap();
        assert_eq!(stop, PreGspStop::FirmwareRole(expected));
        assert!(line.starts_with(
            b"Pascal GP102 (chip_id 0x132) pre-GSP stopped at firmware: missing role gr_netlist (0x100);"
        ));
        adapter.stop();
    }

    #[test]
    fn worst_case_stop_line_fits_the_buffer() {
        let mut adapter = GpuAdapter::new_added();
        let id = identity(&mut adapter);
        let mut buf = [0u8; STOP_LINE_CAP];
        let stops = [
            PreGspStop::HardwareBootNotWired,
            PreGspStop::UnsupportedChip(u32::MAX),
            PreGspStop::NotPosted,
            PreGspStop::FirmwareUnavailable(NO_SUCH_FILE),
            PreGspStop::FirmwareFormat(PackError::RecordCount),
            PreGspStop::FirmwareRole(MissingPascalRole::Gp102(
                firmware_pack::Gp102Role::ScrubberPatchLocation,
            )),
            PreGspStop::FirmwareRole(MissingPascalRole::Gp10x(
                firmware_pack::Gp10xRole::AcrUnloadBlHeader,
            )),
        ];
        for stop in stops {
            let n = format_stop_line(&id, stop, &mut buf);
            assert!(n < STOP_LINE_CAP, "{stop:?} overflowed: {n}");
            assert_eq!(&buf[n - 21..n], b"; failing StartDevice");
        }
        let n = format_stop_line(
            &id,
            PreGspStop::FirmwareRole(MissingPascalRole::Gp102(
                firmware_pack::Gp102Role::ScrubberPatchLocation,
            )),
            &mut buf,
        );
        assert_eq!(
            &buf[..n],
            b"Pascal GP107 (chip_id 0x137) pre-GSP stopped at firmware: missing role scrubber_patch_location (0x111); failing StartDevice"
        );
        adapter.stop();
    }
}
