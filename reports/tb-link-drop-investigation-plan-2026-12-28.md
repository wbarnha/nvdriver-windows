# Thunderbolt 3 dock link-drop investigation plan (GTX 1050 dock)

28 December 2026. This plan covers the platform problem independent of the clean-room
driver: with stock 582.78 the Lenovo Thunderbolt 3 Graphics Dock drops its PCIe link under
load (GPU Event 14 -> Code 43). A playable game needs a stable link, so this must be
root-caused or reliably mitigated alongside the driver work.

## Known observations

- Host: ThinkPad X13 Yoga Gen 1 (`20SY`), Windows 11 Pro 26H2 build 26300.10251, Secure
  Boot/VBS/HVCI on. GPU: Lenovo TB3 Graphics Dock GTX 1050 Mobile (`10de:1c8d`,
  subsystem `17aa:5067`), behind TB bridge `8086:15d3` (dock NVM 26.0).
- Stock 582.78: 120 s idle watch clean; FurMark VK 180 s dropped the link at +149 s
  (19:07:22) with `nvlddmkm` Event 14 -> GPU Code 43; `pnputil /restart-device` recovered.
- User states PSU and dock cable are fine; link drops are longstanding and happen every few
  minutes during activity.
- Earlier bugchecks (`0x3B`, `0x7E`, `0x18`) were host/PnP responses to GPU removal;
  no NVIDIA driver frames in the PnP-worker stacks. Do not run `restart-tb-up` /
  `restart-tb-host` under load again (caused the `0x3B` dxgkrnl vGPU escape BSOD).
- Related artefacts: `C:\Users\willi\dock-drivers` (`README.md`,
  `docs/stress-test-2026-12-28.md`, `tests/Watch-DockLink.ps1`, `tests/Invoke-FurMarkStress.ps1`,
  `tests/Set-TbPowerManagement.ps1`, `tests/Invoke-UnderLoadTest.ps1`).

## Hypotheses to distinguish

1. **PCIe/TB power management (L1/ASPM, link power states):** the link enters a low-power
   state under changing utilization and fails to exit cleanly. Test: disable PCIe ASPM /
   "PCI Express Link State Power Management" and TB power-saving settings, repeat the
   load matrix; compare time-to-drop and Event 14 rate.
2. **GPU P-state / power transient:** stock driver changes clocks/voltage under load and
   trips the dock power delivery or GPU link. Test: correlate drop time with `nvidia-smi`
   P-state/clock/power/temperature samples (1 Hz CSV) and with light-step vs sustained load;
   if supported, test fixed clocks / persisted power mode (`nvidia-smi -pm 1`, `-lgc`/`-lmc`
   within stock limits) for comparison only.
3. **Dock NVM / retimer / port:** link training at Gen3 x4 is marginal on one port/cable.
   Test: compare negotiated link speed/width between working and dropped states, try the
   second TB3 port (if present) and a different TB3 cable/dock if available; read dock NVM
   version. Do not flash dock NVM without explicit approval.
4. **Host TB controller firmware/driver/BIOS:** compare installed TB controller driver
   versions/events; check BIOS TB security/PCIe settings; look for Intel TB event-log
   entries around each drop.
5. **GPU hot-unplug handling on drop:** the drop itself may be physical/platform; after it,
   the PnP removal path should never bugcheck. This is handled by making our driver's
   StopDevice/RemoveDevice paths robust (M3 acceptance criterion).

## Test matrix (bounded; no risky reset scripts under load)

All runs log: timestamp, `Watch-DockLink.ps1` output, System event log (Provider
`nvlddmkm` Event 14, WHEA-Logger, Kernel-PnP, `Microsoft-Windows-Kernel-PnP`,
`Microsoft-Windows-UserPnp`, TB controller events), 1 Hz `nvidia-smi` CSV
(`timestamp,pstate,clocks.sm,clocks.mem,temperature.gpu,power.draw`), and PCIe link
speed/width via `Get-PnpDeviceProperty` (`DEVPKEY_PciDevice_CurrentLinkSpeed`/`Width`) on
the GPU and TB bridge before/after.

| # | Condition | Duration / bound | Purpose |
| --- | --- | --- | --- |
| 1 | Idle, no GPU app | 10 min | Baseline drop rate with stock settings |
| 2 | Light GPU activity (browser video / short 30 s FurMark blocks with pauses) | 10 min | Utilization-change/L1 exit sensitivity |
| 3 | Sustained FurMark VK (`Invoke-FurMarkStress.ps1` style) | max 5 min per run | Reproduce drop + capture last 30 s telemetry |
| 4 | Same as 3 with PCIe ASPM off + PCIe link state power management off + TB power settings set via `Set-TbPowerManagement.ps1` | 3 repeats | Test hypothesis 1 |
| 5 | Same as 3 with fixed GPU clock/power mode (only if nvidia-smi accepts within stock limits) | 2 repeats | Test hypothesis 2 |
| 6 | Same as 3 on alternate TB port/cable (if available) | 2 repeats | Test hypothesis 3 |

Rules: one variable per run; stop a run at the first drop, wait for GPU recovery
(`pnputil /restart-device` or plain replug; never reset the TB host under load); keep each
run capped and record commands/exit codes. No registry/driver/BIOS changes without user
approval; no test-signing needed for this investigation.

## Read-only findings, 29 December 2026 (no settings changed)

- **Power plan:** active scheme Balanced. PCI Express Link State Power Management is
  `Off` on AC (`0`) and `Maximum power savings` (`2`) on battery; `Win32_Battery`
  `BatteryStatus = 2` (AC connected), so ASPM is currently off. Changing the DC setting to
  Off is still a cheap removal of a battery-mode risk.
- **Thunderbolt power management (currently enabled):** `MSPower_DeviceEnable` is `True`
  for host controller `8086:15BF`, dock xHCI `8086:15D4`, `8086:15C1` and the dock audio
  HID. `nhi` Parameters: `PowerPolicyIdleTimeoutType = 2`,
  `ClearDownstreamPortQosEnabled = 1`, `DmaRemappingCompatible = 1`.
- **NHI/RTD3 churn:** last 2 days `nhi` event counts: 9007 (enter RTD3) 49, 9008 (exit
  RTD3) 47, 9003 (disconnect) 31, 9002 (connect) 36, 9001 (init) 4. Latest drops
  (19:01:01 and 19:07:22) log `9008 -> 9003 -> 9002` within ~2 s; after reconnect `9007`
  (enter RTD3) follows ~4 minutes later while idle. Earlier tests with TB PM disabled
  still showed drops (`9003 -> 9002` without RTD3 events), so PM/RTD3 is an active
  aggravator but not proven to be the sole cause.
- **Firmware/driver versions:** BIOS `N2UET81W` 1.61 (2026-09-06; Lenovo's support pages
  list 1.61 as N2UET80W/N2UUJ41W, Oct 2026, so BIOS is current). Host Thunderbolt
  controller NVM `21:3` (from `nhi` 9001; Lenovo's 20SY firmware package is N2UTF07W =
  NVM 21). Intel Thunderbolt driver `1.41.1379.0` (2023-07-26, `TbtBusDrv.sys`), HSA/Toast
  components `1.41.1353.0` (2022-12-11). Dock reports NVM `26:0` (Lenovo Graphics Dock
  V003 package). No newer firmware/driver is visibly pending from these facts.
- **PCIe link state at enumeration:** GPU `10de:1c8d` trains PCIe Gen3 x4
  (`CurrentLinkSpeed = 3`, `CurrentLinkWidth = 4`; GPU max x16) — the expected full TB3
  PCIe tunnel width. Host `8086:15BF` link is Gen1 x4 (max Gen1 x4, normal Alpine Ridge
  NHI). Bridge port speed/width properties are unpopulated and Windows exposes no TB3
  lane-rate/cable identity. No PCIe AER or corrected WHEA events in the last 2 days; the
  only WHEA event 1s are the fatal post-BSOD records at 18:02:40 and 18:32:51.
- **Cable:** the Graphics Dock uses a detachable 0.5 m passive Thunderbolt 3 USB-C cable;
  a swap with a known-good 40 Gbps TB3 cable and the laptop's other TB3 port are still
  untested physically (not done; investigation held by user decision).

## PM-off soak run, 29 December 2026 01:28:30–01:31:57

- **Changes applied (reversible, no reboot):** `MSPower_DeviceEnable` set `False` for
  `8086:15BF`, `8086:15D4` and `8086:15C1` (previously all `True`); PCIe ASPM set to
  `Off` on AC and DC (previously AC `Off`, DC `Maximum power savings`).
- **Run:** `Invoke-FurMarkStress.ps1 -DurationSec 180 -Demo furmark-vk` concurrently with
  `Watch-DockLink.ps1 -DurationSec 195`. Artifacts:
  `C:\Users\willi\dock-drivers\logs\stress\pmoff-20261229-012830\`.
- **Result:** FurMark 64 samples, 100% GPU util, peak 70 °C, elapsed 198.4 s, exit
  `-1073741819` at teardown (same benign teardown code as earlier passing runs); GPU OK
  after (57 °C -> 56 °C P8). Watch: `link_disconnects(9003)=0`, `rtd3_enter(9007)=0`,
  `rtd3_exit(9008)=0`, `event14=0`, `gpu_end=OK/CM_PROB_NONE`. No RTD3 events occurred
  because the NHI stayed in D0.
- **Interpretation:** encouraging but a single 3-minute pass is not proof of a fix; earlier
  runs also had 300 s passes with PM enabled while other runs dropped at 16–149 s. Settings
  are kept PM-off/ASPM-off for now by user decision; originals for restore: all three TB
  devices `True`, ASPM DC index `2` (AC `0`).

## Deliverables

- A table of runs with time-to-drop, negotiated link speed/width, GPU clocks/temp/power at
  drop, and event-log signatures.
- Root cause or a bounded mitigation with the same 30-minute FurMark survival test on stock
  582.78 as the reference before repeating under our driver.
- If the drop is purely physical/firmware, document the workaround (port/cable/power
  policy) needed for the gaming milestone; our driver still must survive the removal path.
