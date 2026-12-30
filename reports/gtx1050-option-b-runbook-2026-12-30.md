# GTX 1050 dock — Option B dry-run and runbook

30 December 2026. Originally prepared on `feat/gp107-pregsp` after merging the
GP107 pre-GSP review fixes (`c22d1b3`); the authoritative consolidated round-3
branch is `fix/gp107-pregsp-review-round-3` (see the review report's "Round 3
consolidation" section). Scope: read-only host dry-run for Option B on this
laptop plus the offline tooling gaps it exposed. **No boot/security setting,
driver, certificate, or GPU state was changed.**

## Read-only host findings

- OS: Windows 11 Pro build 26300; current shell non-admin `desktop-om9kprp\willi`.
- Secure Boot registry `UEFISecureBootEnabled = 1`; VBS status `2` and HVCI
  service `2` (running). `bcdedit` read needs elevation; testsigning is off.
- BitLocker is not used per the user; elevated `manage-bde -status C:` can
  confirm at start. No recovery-key dependency is expected.
- Dock GPU `PCI\VEN_10DE&DEV_1C8D&SUBSYS_506717AA` is healthy on stock 582.78:
  - Service `nvlddmkm`, driver version `32.0.15.8278`, published INF `oem56.inf`.
  - `oem56.inf` Original Name is `nvlti.inf`; stock DriverStore folder is
    `C:\Windows\System32\DriverStore\FileRepository\nvlti.inf_amd64_fc2271e4849237c2`.
  - `nvidia-smi` reports GTX 1050, 582.78, 4096 MiB, problem code 0.
- Stock package contains valid WHCP-signed `nvlddmkm.sys` (110,691,560 B),
  `nvcubins.bin` (80,053,708 B), `nvldumdx.dll`, `nv-vk64.json`, `nv-vk32.json`,
  `nvoglv64.dll`, `nvapi*.dll`; no `nvapi*_impl.dll` split files.
- Firmware: `target\pascal-fw\pascal_gp10x.bin` exists (408,896 B, SHA-256
  `B87793F4AB0E0A142838C6098731A6508CB748DEEF5E1CCC097B142EACC7A5B4`).
  `stage_pascal_firmware.py --dry-run` now auto-discovers the `nvlti` package
  and selects all 43 roles with the same container SHA-256.
- `C:\Windows\System32\drivers\pascal_gp10x.bin` is **not** present. The driver
  loader reads `\SystemRoot\System32\drivers\pascal_gp10x.bin`; `install_driver.ps1`
  does not copy it. Copy and hash-verify it elevated before Phase 1.
- WDK tools present: `signtool.exe` x64 under `Windows Kits\10\bin\10.0.26100.0\x64`;
  `Inf2Cat.exe` under `...\10.0.26100.0\x86` (package script searches recursively).
- No nvdriver test certificates exist yet in `Cert:\CurrentUser\My` or
  `Cert:\LocalMachine\My`; `build_driver.ps1` creates the CurrentUser cert.
- `C:\Users\willi\nvdriver-package` does not exist yet. `target\package` is stale
  and unsigned (632,320 B `.sys`, old 12/26/2026 INF) — do not use it.
  `target\wddm\nvdriver_wddm.sys` is the current unsigned build. Latest build also
  adds `PreGspDisp`/`PreGspCons` logging for WDDM POST-display console discovery,
  `PreGspVga` for the Pascal EVO VGA-workspace base register (`0x619f04`,
  `_nv060396rm`; NvDisplay `0x625f04` is not used), `PreGspResv` for the derived
  GP106/Pascal reserved region (`0x2a78` fault-buffer entries -> hidden BAR2
  bytes + BAR2 page levels + BAR1/BAR2 instance blocks + display prefix +
  VGA extra), `PreGspHeap` for the diagnostic comptag/internal-heap lower bound
  from LTC count `0x12006c` and geometry `0x17e3f4`, and `PreGspDispRes` for the
  combined reserved region + 4-head ISO heap top-of-VRAM reservation when
  display is fused on (EVO display prefix `0x8000`; the derived reserved
  region conservatively includes the `_nv044084rm` maximum `0x40000` console
  top extra: baseline `0x2a0000`; `0x2e0000` with a 256 KiB VGA workspace;
  `0x330000` with a `0x90000` VGA extra where the reserved region is
  `0xf0000`, the largest accepted). An unreadable `0x619f04` or `0x2a78`
  fails publication with the distinct diagnostic Display 9 (`PreGspResv` tag 0
  `[raw_2a78, vga_unreadable, 9]`), while readable inputs that reach the 1 MiB
  reserved-region limit (for example a `0xa0000` or `0xf0000` VGA extra) fail
  with Display 6; checked arithmetic rejects overflow/wrapped hidden-BAR2
  counts. There is no fallback reservation. If the dock
  GPU is not the
  POST device, `DxgkCbAcquirePostDisplayOwnership` may return an empty
  framebuffer and no console range is subtracted. It also logs `PreGspUuid` tag
  1 `[uuid_lo, uuid_hi, 0]` after completing GPU init with the hardware fuse
  SHA-1 UUID (tag 0 means a fuse/PMC read was unreadable and the zero
  placeholder was kept; publication still succeeds).
  Validated build after round-3 consolidation: `.sys` 915,968 bytes SHA-256
  `032bea0d8d4b0bad3471cd153794b49ae7195ee30dc248261de353bdc251c9c8` (see
  `target\validate-after-consolidation.log`, ALL 6/6 gates, workspace lib 6155
  passed / 164 ignored, release miniport 581 passed, Python stage-Pascal 31
  tests, install-driver 37 cases, largest stack 904 B, 0 SIMD, only LNK4216);
  Re-run `tools\validate_all.ps1` at start and record the current hash in
  `HANDOFF.md`.
- No `NvdriverBootGuard` scheduled task or state directory exists.
- Free space on C: ~59 GiB (enough for the ~80 MiB host-UMD package).

## Tooling gaps fixed offline

1. `tools/stage_pascal_firmware.py` auto-discovery changed from the
   `nv_dispi.inf_amd64_*` glob to `nv*.inf_amd64_*`, and packages without
   `nvlddmkm.sys` are still ignored. Discovery now finds this laptop's
   `nvlti.inf_amd64_fc2271e4849237c2` package automatically. Added
   `--verify PATH [--expected-sha256 HEX]` to validate an existing staged
   `NVRSFW01` container against the 43-role table (header/version/count,
   role fields, offsets, payload and table digests, trailing bytes) without
   reading a driver source. Tests:
   `tests/stage-pascal-firmware/test_stage_pascal_firmware.py` 31 tests passed
   (including `NV_WIN_PASCAL_SYS` real-driver discovery + verification and the
   live `nvlti` auto-discovery dry-run).
2. `tools/switch_driver.ps1 -To Stock` now uses `Test-NvStockPackage` from
   `tools/umd_registry.ps1`: it recognizes stock NVIDIA Display-class INF leaves
   including OEM-renamed `nvlti.inf`, never treats `nvdriver_wddm.inf` as stock,
   and rejects non-display packages.
3. `tools/install_driver.ps1 -AllowExpectedCode43` accepts a bound GPU with
   ProblemCode 43 as the expected Phase 1 fail-closed result: after confirming
   the installed package is the one bound, it leaves the package staged/bound,
   skips UMD registry wiring, prints the expected-Code-43 device detail, and
   exits 0. Without the switch, Code 43 still throws; Code 52, degraded devices,
   no-bound-device and mismatched-package handling are unchanged. A pending
   restart (exit 3010 or Code 14) is reported beside Code 43 and never leads to
   UMD wiring; wiring also needs a GPU known to be on the installed package.
   Each verified adapter's exact display class key comes from its
   `DEVPKEY_Device_Driver` or `Enum\<InstanceId>\Driver` mapping; all intended
   destinations are validated before any write, and stale, foreign, ambiguous
   or missing mappings block the intended writes.
   Tests: `tools/test_install_driver.ps1` 37 cases passed under Windows
   PowerShell 5.1.
4. This runbook records the Option B host-specific steps, the expected Code 43
   install behavior, the real Trial registry path, and rollback details.

## Prerequisites (do not start until the user is present)

1. Confirm the tree is at the validated commit and run full
   `tools\validate_all.ps1`; record the `.sys` hash in `HANDOFF.md`.
2. Record original state: Secure Boot ON, VBS/HVCI ON, testsigning OFF,
   non-admin shell; stock `nvlddmkm` 582.78 bound (`oem56.inf`).
3. User: disable Secure Boot in UEFI, boot Windows; verify elevated
   `Confirm-SecureBootUEFI` = `False` and registry `UEFISecureBootEnabled = 0`.
4. Elevated PowerShell: disable Memory Integrity (Windows Security -> Device
   security -> Core isolation -> Memory integrity OFF), then
   `bcdedit /set testsigning on`.
5. User reboots manually (do not call `shutdown /r`/`Restart-Computer` ourselves).
6. After reboot verify: `bcdedit /enum "{current}"` shows `testsigning Yes`;
   `Confirm-SecureBootUEFI` is `False`; `Win32_DeviceGuard`
   `VirtualizationBasedSecurityStatus = 0`, `SecurityServicesRunning` empty;
   stock `nvlddmkm` still healthy before switching.

## Build, stage firmware, sign and install

1. Normal (non-admin) shell:
   `powershell -NoProfile -ExecutionPolicy Bypass -File tools\build_driver.ps1`
   - runs full validation, stages `C:\Users\willi\nvdriver-package` with the
     local `nvlti` UMD companions (`nvcubins.bin`), generates
     `nvdriver_wddm.cat` via Inf2Cat, creates the CurrentUser test cert, signs
     `.sys` + `.cat`, exports `nvdriver_wddm_test.cer`.
   - verify `Get-AuthenticodeSignature` on `.sys`/`.cat` is `Valid`; confirm
     package `.sys` hash matches `target\wddm\nvdriver_wddm.sys`.
2. Elevated shell: stage and verify firmware in place:
   `python tools\stage_pascal_firmware.py`
   writes `C:\Windows\System32\drivers\pascal_gp10x.bin` atomically from the
   stock 582.78 `nvlti` package (43 roles, 408,896 B, container SHA-256
   `b87793f4ab0e0a142838c6098731a6508cb748deef5e1ccc097b142eacc7a5b4`), then:
   `python tools\stage_pascal_firmware.py --verify C:\Windows\System32\drivers\pascal_gp10x.bin --expected-sha256 b87793f4ab0e0a142838c6098731a6508cb748deef5e1ccc097b142eacc7a5b4`
   (Alternatively copy `target\pascal-fw\pascal_gp10x.bin` manually and run the
   same `--verify` command; it fails on any role, digest, offset or hash mismatch.)
3. Elevated install Phase 1 (expected Code 43):
   `powershell -NoProfile -ExecutionPolicy Bypass -File tools\install_driver.ps1 -PackageDir C:\Users\willi\nvdriver-package -AllowExpectedCode43`
   - imports `nvdriver_wddm_test.cer` into LocalMachine Root + TrustedPublisher,
     `pnputil /add-driver ... /install`, waits for bind, verifies the bound device
     is on the package just installed, leaves the package bound, skips UMD
     registry wiring, and exits 0 on the expected Code 43 result. It says so if a
     restart is also pending; restart manually before reading the final state.
   - Without `-AllowExpectedCode43`, ProblemCode 43 still throws
     `"bound ... did not start cleanly"` (exit 1) while leaving the package bound
     and UMD registry unwired; use the switch for the clean Phase 1 flow.
   - Verify Device Manager/service = `nvdriver_wddm`, ProblemCode 43, and
     `C:\Windows\Temp\nvwin_klog.txt` has `PreGspProbe`, `PreGspCfg`,
     `PreGspFw` (43 records, source hash), `PreGspStop` code 1.
   - Do not arm `NvdriverBootGuard` for Phase 1/2: it is not registered and would
     auto-rollback an unconfirmed Code 43 driver on the second boot. Manual
     rollback is sufficient for read-only phases.
4. Phase 2 trial keys (one per boot, volatile key):
   actual driver read path is
   `HKLM\SYSTEM\CurrentControlSet\Services\nvdriver_wddm\Trial\<name>`
   (not the `Parameters` subkey). Use `REG_DWORD 1` and delete before the next
   step. Order: `PreGspStageF` -> `PreGspStageD` -> `PreGspStageC` ->
   `PreGspStageCUpload` -> `PreGspStageE`. Stop at the first failing receipt.
5. Do not use `Trial\PreGspPublish`, `PreGspGrOwn`, `PreGspIntr`,
   `PreGspStageCRun`, `PreGspStageDRun`, or `PreGspStageERun` without a
   separately reviewed live run.

## Rollback / recovery

- Preferred rollback: elevated
  `powershell -NoProfile -ExecutionPolicy Bypass -File tools\install_driver.ps1 -Uninstall`
  then verify stock `nvlddmkm` 582.78 rebinds (`oem56.inf` / `nvlti.inf`).
- `switch_driver.ps1 -To Stock` now recognizes `nvlti.inf` as a stock Display
  package via `Test-NvStockPackage`, so it is also a valid rollback path once
  the tooling fix is on the branch; `install_driver.ps1 -Uninstall` remains the
  minimal manual option.
- If boot is black/hung: hold power/reset once if needed; on recovery menu choose
  Safe Mode (no display miniport), run `install_driver.ps1 -Uninstall`, restart.
  Remove `Trial` values first. If the dock GPU wedges, power-cycle the dock PSU
  (unplug 30 s); never run `restart-tb-up`/`restart-tb-host` under load.
- After testing: `bcdedit /set testsigning off`; re-enable Memory Integrity/VBS;
  re-enable Secure Boot in UEFI; reboot; verify `Confirm-SecureBootUEFI` True,
  VBS/HVCI running, stock 582.78 bound; remove the test certificate from
  LocalMachine Root/TrustedPublisher (and optionally CurrentUser My).

## Validation and offline evidence

`tools\validate_all.ps1` with LLVM on `PATH`
(`target\validate-after-pascal-internal-display.log`): **ALL 6/6 VALIDATION
GATES PASSED**; workspace lib 6,147 passed / 164 ignored, release miniport 530
passed, Python stage-Pascal tests 31 (30 offline + 1 env-gated real-driver
discovery test; skipped without `NV_WIN_PASCAL_SYS`), `test_install_driver.ps1`
25 cases passed, release `.sys` 874,496 bytes SHA-256
`c4fbb25fd1e749d365191003de61f15b14ad0588f252877bee4ea88b8a700eb3`, PE gate
`passed: true`, largest stack 1016 B, 0 SIMD. The real host auto-discovery
dry-run (`python tools\stage_pascal_firmware.py --dry-run` without `--sys`)
found `nvlti.inf_amd64_fc2271e4849237c2` and produced the 43-role container
SHA-256 `b87793f4ab0e0a142838c6098731a6508cb748deef5e1ccc097b142eacc7a5b4`;
`--verify target\pascal-fw\pascal_gp10x.bin --expected-sha256 b877...a5b4`
verified 43 records / 408,896 bytes and source build 582.78. The real-driver
stage-Pascal test with `NV_WIN_PASCAL_SYS` also ran all 31 tests OK.
No hardware, boot, certificate, or driver changes were made.
