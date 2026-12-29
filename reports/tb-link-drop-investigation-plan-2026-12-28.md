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

## Deliverables

- A table of runs with time-to-drop, negotiated link speed/width, GPU clocks/temp/power at
  drop, and event-log signatures.
- Root cause or a bounded mitigation with the same 30-minute FurMark survival test on stock
  582.78 as the reference before repeating under our driver.
- If the drop is purely physical/firmware, document the workaround (port/cable/power
  policy) needed for the gaming milestone; our driver still must survive the removal path.
