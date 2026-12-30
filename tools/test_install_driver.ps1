<#
    Offline regression suite for install_driver.ps1 bind/start decisions and UMD registry
    wiring (umd_registry.ps1 and the installer's device probe).
    Requires no GPU, no admin privileges, and makes no registry or DriverStore changes.
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'umd_registry.ps1')

function New-MockGpu {
    param(
        [string]$Name = 'NVIDIA GeForce RTX 5090',
        [string]$InstanceId = 'PCI\VEN_10DE&DEV_2B85\0',
        [string]$Status = 'OK',
        [int]$ProblemCode = 0
    )
    [pscustomobject]@{
        Name        = $Name
        InstanceId  = $InstanceId
        Status      = $Status
        ProblemCode = $ProblemCode
    }
}

function Assert-Eq {
    param($Actual, $Expected, [string]$Label)
    if ($Actual -ne $Expected) {
        throw "FAIL [$Label]: expected '$Expected', got '$Actual'"
    }
}

# 1. No bound GPU (empty list or $null, pnputil 0 and 3010).
$r = Test-NvDriverInstallState -BoundDevices @() -PnpExit 0
Assert-Eq $r.Outcome 'NoBoundDevice' 'empty-exit-0'
$r = Test-NvDriverInstallState -BoundDevices @() -PnpExit 3010
Assert-Eq $r.Outcome 'NoBoundDevice' 'empty-exit-3010'
$r = Test-NvDriverInstallState -BoundDevices $null -PnpExit 0
Assert-Eq $r.Outcome 'NoBoundDevice' 'null-exit-0'

# 2. Single healthy started GPU (exit 0 -> Started; exit 3010 -> RebootRequired).
$okGpu = New-MockGpu -Status 'OK' -ProblemCode 0
$r = Test-NvDriverInstallState -BoundDevices @($okGpu) -PnpExit 0
Assert-Eq $r.Outcome 'Started' 'healthy-exit-0'
Assert-Eq $r.StartedDevices.Count 1 'healthy-started-count'

$r = Test-NvDriverInstallState -BoundDevices @($okGpu) -PnpExit 3010
Assert-Eq $r.Outcome 'RebootRequired' 'healthy-exit-3010'

# 3. Code 14 (CM_PROB_NEED_RESTART) accepted under both pnputil 0 and 3010.
$code14 = New-MockGpu -Status 'Error' -ProblemCode 14
$r = Test-NvDriverInstallState -BoundDevices @($code14) -PnpExit 3010
Assert-Eq $r.Outcome 'RebootRequired' 'code14-exit-3010'
$r = Test-NvDriverInstallState -BoundDevices @($code14) -PnpExit 0
Assert-Eq $r.Outcome 'RebootRequired' 'code14-exit-0'

# 4. Code 43 (failed post-start) and Code 52 (unsigned) fail under both exit codes.
$code43 = New-MockGpu -Status 'Error' -ProblemCode 43
$code52 = New-MockGpu -Status 'Error' -ProblemCode 52
Assert-Eq (Test-NvDriverInstallState -BoundDevices @($code43) -PnpExit 0).Outcome 'Failed' 'code43-exit-0'
Assert-Eq (Test-NvDriverInstallState -BoundDevices @($code43) -PnpExit 3010).Outcome 'Failed' 'code43-exit-3010'
Assert-Eq (Test-NvDriverInstallState -BoundDevices @($code52) -PnpExit 0).Outcome 'Failed' 'code52-exit-0'
Assert-Eq (Test-NvDriverInstallState -BoundDevices @($code52) -PnpExit 3010).Outcome 'Failed' 'code52-exit-3010'

# 5. Non-OK status even with ProblemCode 0 fails.
$degraded = New-MockGpu -Status 'Degraded' -ProblemCode 0
Assert-Eq (Test-NvDriverInstallState -BoundDevices @($degraded) -PnpExit 0).Outcome 'Failed' 'degraded-code0'

# 6. Multi-GPU: one OK + one Code 43 fails and identifies the failed adapter.
$gpu1 = New-MockGpu -InstanceId 'PCI\VEN_10DE&DEV_2B85\1' -Status 'Error' -ProblemCode 43
$r = Test-NvDriverInstallState -BoundDevices @($okGpu, $gpu1) -PnpExit 0
Assert-Eq $r.Outcome 'Failed' 'multi-gpu-one-failed'
Assert-Eq $r.FailedDevices.Count 1 'multi-gpu-failed-count'
Assert-Eq $r.FailedDevices[0].InstanceId 'PCI\VEN_10DE&DEV_2B85\1' 'multi-gpu-failed-id'

# 7. Multi-GPU: one OK + one Code 14 reports RebootRequired.
$gpu1Reboot = New-MockGpu -InstanceId 'PCI\VEN_10DE&DEV_2B85\1' -Status 'Error' -ProblemCode 14
$r = Test-NvDriverInstallState -BoundDevices @($okGpu, $gpu1Reboot) -PnpExit 0
Assert-Eq $r.Outcome 'RebootRequired' 'multi-gpu-one-reboot'

# 8. Wait-NvDriverBindState: returns immediately on first OK attempt (0 sleeps).
$script:calls = 0
$script:sleeps = 0
$r = Wait-NvDriverBindState -PnpExit 0 -MaxAttempts 5 -DelaySeconds 1 -SleepAction { param($s) $script:sleeps++ } -Probe {
    $script:calls++
    @($okGpu)
}
Assert-Eq $r.Outcome 'Started' 'wait-immediate-ok'
Assert-Eq $script:calls 1 'wait-immediate-calls'
Assert-Eq $script:sleeps 0 'wait-immediate-sleeps'

# 9. Wait-NvDriverBindState: settles transient post-pnputil state on attempt 3.
$script:calls = 0
$script:sleeps = 0
$transient = New-MockGpu -Status 'Unknown' -ProblemCode 21
$r = Wait-NvDriverBindState -PnpExit 0 -MaxAttempts 5 -DelaySeconds 1 -SleepAction { param($s) $script:sleeps++ } -Probe {
    $script:calls++
    if ($script:calls -lt 3) { @($transient) } else { @($okGpu) }
}
Assert-Eq $r.Outcome 'Started' 'wait-transient-settles'
Assert-Eq $script:calls 3 'wait-transient-calls'
Assert-Eq $script:sleeps 2 'wait-transient-sleeps'

# 10. Wait-NvDriverBindState: persistent Code 43 exhausts retries and fails.
$script:calls = 0
$script:sleeps = 0
$r = Wait-NvDriverBindState -PnpExit 0 -MaxAttempts 4 -DelaySeconds 1 -SleepAction { param($s) $script:sleeps++ } -Probe {
    $script:calls++
    @($code43)
}
Assert-Eq $r.Outcome 'Failed' 'wait-persistent-code43'
Assert-Eq $script:calls 4 'wait-persistent-calls'
Assert-Eq $script:sleeps 3 'wait-persistent-sleeps'

# 11. Published INF name from pnputil output (text around it is localized).
Assert-Eq (Get-NvPublishedInfName -PnpUtilOutput "Adding driver package:  nvdriver_wddm.inf`r`nDriver package added successfully.`r`nPublished Name:         OEM42.inf`r`n") 'oem42.inf' 'published-name'
Assert-Eq (Get-NvPublishedInfName -PnpUtilOutput "Treiberpaket wurde erfolgreich hinzugefuegt. (Bereits im System vorhanden)`r`nVeroeffentlichter Name: oem7.inf") 'oem7.inf' 'published-name-localized'
Assert-Eq (Get-NvPublishedInfName -PnpUtilOutput 'Failed to add driver package') $null 'published-name-absent'
Assert-Eq (Get-NvPublishedInfName -PnpUtilOutput '') $null 'published-name-empty'

# 12. Package version from the INF.
Assert-Eq (Get-NvInfDriverVersion -InfText "[Version]`r`nClass = Display`r`nDriverVer = 12/25/2026,20.0.16.2602`r`n") '20.0.16.2602' 'inf-version'
Assert-Eq (Get-NvInfDriverVersion -InfText "; DriverVer = 01/01/2020,1.2.3.4`r`nDriverVer=12/25/2026, 20.0.16.2602 ; comment") '20.0.16.2602' 'inf-version-comment'
Assert-Eq (Get-NvInfDriverVersion -InfText "[Version]`r`nClass = Display") $null 'inf-version-absent'

function New-BoundGpu {
    param([string]$InfName, [string]$DriverVersion, [string]$InstanceId = 'PCI\VEN_10DE&DEV_2B85\0')
    [pscustomobject]@{ Name = 'NVIDIA GeForce RTX 5090'; InstanceId = $InstanceId; Status = 'OK'; ProblemCode = 0
                       InfName = $InfName; DriverVersion = $DriverVersion }
}

# 13. Issue #200: an older nvdriver package still holds the GPU -> Mismatched, by INF name.
$old = New-BoundGpu -InfName 'oem11.inf' -DriverVersion '20.0.16.2594'
$r = Test-NvDriverPackageBinding -BoundDevices @($old) -PublishedInf 'oem12.inf' -PackageVersion '20.0.16.2595'
Assert-Eq $r.Outcome 'Mismatched' 'binding-old-package'
Assert-Eq $r.OtherDevices.Count 1 'binding-old-package-count'

# 14. The new package bound -> Matched; the INF name decides even when versions are equal.
$new = New-BoundGpu -InfName 'OEM12.INF' -DriverVersion '20.0.16.2595'
Assert-Eq (Test-NvDriverPackageBinding -BoundDevices @($new) -PublishedInf 'oem12.inf' -PackageVersion '20.0.16.2595').Outcome 'Matched' 'binding-new-package'
$sameVer = New-BoundGpu -InfName 'oem11.inf' -DriverVersion '20.0.16.2595'
Assert-Eq (Test-NvDriverPackageBinding -BoundDevices @($sameVer) -PublishedInf 'oem12.inf' -PackageVersion '20.0.16.2595').Outcome 'Mismatched' 'binding-same-version-other-inf'

# 15. Published name unknown: fall back to the driver version.
Assert-Eq (Test-NvDriverPackageBinding -BoundDevices @($old) -PublishedInf $null -PackageVersion '20.0.16.2595').Outcome 'Mismatched' 'binding-version-fallback-old'
Assert-Eq (Test-NvDriverPackageBinding -BoundDevices @($new) -PublishedInf '' -PackageVersion '20.0.16.2595').Outcome 'Matched' 'binding-version-fallback-new'

# 16. Nothing to compare -> Unknown (a warning in the installer, not a failure).
$blank = New-BoundGpu -InfName '' -DriverVersion ''
Assert-Eq (Test-NvDriverPackageBinding -BoundDevices @($blank) -PublishedInf 'oem12.inf' -PackageVersion '20.0.16.2595').Outcome 'Unknown' 'binding-unknown'
Assert-Eq (Test-NvDriverPackageBinding -BoundDevices @($new) -PublishedInf $null -PackageVersion $null).Outcome 'Unknown' 'binding-no-reference'
Assert-Eq (Test-NvDriverPackageBinding -BoundDevices @() -PublishedInf 'oem12.inf' -PackageVersion '1.0').Outcome 'Unknown' 'binding-empty'
# A device from the older probe shape (no InfName / DriverVersion members) is Unknown too.
Assert-Eq (Test-NvDriverPackageBinding -BoundDevices @($okGpu) -PublishedInf 'oem12.inf' -PackageVersion '1.0').Outcome 'Unknown' 'binding-legacy-shape'

# 17. Two GPUs, one on each package -> Partial; one matched and one unreadable -> Partial.
$second = New-BoundGpu -InfName 'oem11.inf' -DriverVersion '20.0.16.2594' -InstanceId 'PCI\VEN_10DE&DEV_2B85\1'
$r = Test-NvDriverPackageBinding -BoundDevices @($new, $second) -PublishedInf 'oem12.inf' -PackageVersion '20.0.16.2595'
Assert-Eq $r.Outcome 'Partial' 'binding-partial'
Assert-Eq $r.OtherDevices[0].InstanceId 'PCI\VEN_10DE&DEV_2B85\1' 'binding-partial-id'
$r = Test-NvDriverPackageBinding -BoundDevices @($new, $blank) -PublishedInf 'oem12.inf' -PackageVersion '20.0.16.2595'
Assert-Eq $r.Outcome 'Partial' 'binding-partial-unknown'
Assert-Eq $r.OtherDevices.Count 0 'binding-partial-unknown-other'

# 18. One GPU on another package and one unreadable: the unreadable one may be on the new
# package, so this is Partial (a warning), not Mismatched (a failure).
$r = Test-NvDriverPackageBinding -BoundDevices @($old, $blank) -PublishedInf 'oem12.inf' -PackageVersion '20.0.16.2595'
Assert-Eq $r.Outcome 'Partial' 'binding-other-plus-unknown'
Assert-Eq $r.OtherDevices.Count 1 'binding-other-plus-unknown-other'
Assert-Eq $r.UnknownDevices.Count 1 'binding-other-plus-unknown-unknown'

# 19. Get-NvInfDeviceIds: NVIDIA device ids of the INF, upper case, once each.
$inf = @"
[NVIDIA.NTamd64.10.0...22000]
%NVIDIA_DEV.2B85% = nvdriver_wddm, PCI\VEN_10DE&DEV_2B85
%NVIDIA_DEV.2b87% = nvdriver_wddm, PCI\VEN_10DE&DEV_2b87&SUBSYS_00001458
%NVIDIA_DEV.2B85.ALT% = nvdriver_wddm, PCI\VEN_10DE&DEV_2B85&REV_A1
"@
$ids = @(Get-NvInfDeviceIds -InfText $inf)
Assert-Eq $ids.Count 2 'inf-ids-count'
Assert-Eq ($ids -contains 'VEN_10DE&DEV_2B85') $true 'inf-ids-2b85'
Assert-Eq ($ids -contains 'VEN_10DE&DEV_2B87') $true 'inf-ids-2b87-upper'
Assert-Eq (@(Get-NvInfDeviceIds -InfText '')).Count 0 'inf-ids-empty'

# 20. Find-NvPresentInfDevices: an eGPU enclosure that is switched off leaves no listed GPU
# present (other NVIDIA functions and other GPUs do not count); a present listed GPU does.
$off = @('PCI\VEN_1002&DEV_13C0&SUBSYS_00000000\0', 'PCI\VEN_1002&DEV_7550\4&1', 'USB\VID_046D&PID_C52B\5')
Assert-Eq (@(Find-NvPresentInfDevices -PresentInstanceIds $off -InfDeviceIds $ids)).Count 0 'absent-enclosure-off'
$audio = @('PCI\VEN_10DE&DEV_22E8&SUBSYS_41B61458\6&1')
Assert-Eq (@(Find-NvPresentInfDevices -PresentInstanceIds ($off + $audio) -InfDeviceIds $ids)).Count 0 'absent-other-nvidia-function'
$on = $off + @('PCI\VEN_10DE&DEV_2B85&SUBSYS_41B61458&REV_A1\6&2')
$hit = @(Find-NvPresentInfDevices -PresentInstanceIds $on -InfDeviceIds $ids)
Assert-Eq $hit.Count 1 'present-enclosure-on'
Assert-Eq $hit[0] 'PCI\VEN_10DE&DEV_2B85&SUBSYS_41B61458&REV_A1\6&2' 'present-instance-id'

# 21. Incomplete evidence must never authorize staging-only success.
foreach ($case in @(
    @{ PresentInstanceIds = $null; InfDeviceIds = $ids }
    @{ PresentInstanceIds = @(); InfDeviceIds = $ids }
    @{ PresentInstanceIds = $off + @(' '); InfDeviceIds = $ids }
    @{ PresentInstanceIds = $on; InfDeviceIds = @() }
)) {
    $failed = $false
    try { Find-NvPresentInfDevices @case | Out-Null }
    catch { $failed = $_.Exception.Message -like 'Cannot determine GPU presence:*' }
    Assert-Eq $failed $true 'reject-unknown-presence'
}

# 22. Both providers can report a nonterminating error even after returning unrelated devices.
& {
    $ErrorActionPreference = 'Continue'
    function Get-Command { param($Name, $ErrorAction) $usePnp }
    function Get-PnpDevice {
        [CmdletBinding()] param([switch]$PresentOnly)
        if ($partial) { [pscustomobject]@{ InstanceId = $off[0] } }
        Write-Error 'PnP failed'
    }
    function Get-CimInstance {
        [CmdletBinding()] param($ClassName, $Filter)
        if ($partial) { [pscustomobject]@{ PNPDeviceID = $off[0] } }
        Write-Error 'CIM failed'
    }
    $writes = [System.Collections.ArrayList]::new()
    function Set-NvUmdRegistryValues { [void]$writes.Add($args) }
    foreach ($usePnp in $true, $false) {
        $expected = if ($usePnp) { 'PnP failed' } else { 'CIM failed' }
        foreach ($partial in $true, $false) {
            $failure = $null
            $absent = $null
            try { $absent = Test-NvInfGpuAbsent -InfText $inf }
            catch { $failure = $_.Exception.Message }
            Assert-Eq $failure $expected "provider-pnp-$usePnp-partial-$partial"
            Assert-Eq $absent $null 'provider-error-no-staging-verdict'
            Assert-Eq $writes.Count 0 'provider-error-no-registry-write'
        }
    }
}

# 23. Stock NVIDIA display package recognition includes OEM-renamed nvlti.inf and
# rejects nvdriver_wddm.inf, non-display NVIDIA packages and empty names.
foreach ($case in @(
    @{ Name = 'C:\Windows\System32\DriverStore\FileRepository\nvlti.inf_amd64_fc2271e4849237c2\nvlti.inf'; Class = 'Display'; Want = $true; Label = 'stock-nvlti-display' }
    @{ Name = 'nv_dispi.inf'; Class = 'Display'; Want = $true; Label = 'stock-nv-dispi-display' }
    @{ Name = 'nvlti.inf'; Class = ''; Want = $true; Label = 'stock-nvlti-name-fallback' }
    @{ Name = 'nvhda.inf'; Class = 'MEDIA'; Want = $false; Label = 'stock-reject-audio-class' }
    @{ Name = 'nvhda.inf'; Class = ''; Want = $false; Label = 'stock-reject-audio-name' }
    @{ Name = 'nvdriver_wddm.inf'; Class = 'Display'; Want = $false; Label = 'stock-reject-nvdriver' }
    @{ Name = ''; Class = 'Display'; Want = $false; Label = 'stock-reject-empty' }
)) {
    Assert-Eq (Test-NvStockPackage -OriginalName $case.Name -ClassName $case.Class) $case.Want $case.Label
}

# 24. Expected Code 43 mode: only ProblemCode 43 becomes terminal ExpectedCode43 when allowed;
# every other failure (Code 52, unsigned; Code 14 still RebootRequired) keeps its normal result.
$r = Test-NvDriverInstallState -BoundDevices @($code43) -PnpExit 0 -AllowExpectedCode43
Assert-Eq $r.Outcome 'ExpectedCode43' 'expected-code43-exit-0'
Assert-Eq $r.Code43Devices.Count 1 'expected-code43-device-count'
Assert-Eq $r.FailedDevices.Count 0 'expected-code43-failed-count'
Assert-Eq $r.RestartPending $false 'expected-code43-exit-0-restart'
$r = Test-NvDriverInstallState -BoundDevices @($code43) -PnpExit 3010 -AllowExpectedCode43
Assert-Eq $r.Outcome 'ExpectedCode43' 'expected-code43-exit-3010'
Assert-Eq $r.RestartPending $true 'expected-code43-exit-3010-restart'
Assert-Eq (Test-NvDriverInstallState -BoundDevices @($code52) -PnpExit 0 -AllowExpectedCode43).Outcome 'Failed' 'expected-code43-reject-code52'
Assert-Eq (Test-NvDriverInstallState -BoundDevices @($degraded) -PnpExit 0 -AllowExpectedCode43).Outcome 'Failed' 'expected-code43-reject-degraded'
$r = Test-NvDriverInstallState -BoundDevices @($okGpu, $code43) -PnpExit 0 -AllowExpectedCode43
Assert-Eq $r.Outcome 'ExpectedCode43' 'expected-code43-mixed'
Assert-Eq $r.StartedDevices.Count 1 'expected-code43-mixed-started'
Assert-Eq $r.Code43Devices.Count 1 'expected-code43-mixed-code43'

# 25. Wait-NvDriverBindState returns immediately on ExpectedCode43 when allowed (no retry),
# while default mode still retries Code 43 and fails (case 10).
$script:calls = 0
$script:sleeps = 0
$r = Wait-NvDriverBindState -PnpExit 0 -MaxAttempts 4 -DelaySeconds 1 -AllowExpectedCode43 -SleepAction { param($s) $script:sleeps++ } -Probe {
    $script:calls++
    @($code43)
}
Assert-Eq $r.Outcome 'ExpectedCode43' 'wait-expected-code43'
Assert-Eq $script:calls 1 'wait-expected-code43-calls'
Assert-Eq $script:sleeps 0 'wait-expected-code43-sleeps'

# 26-29. UMD paths are written only to the class key of a bound adapter verified to run the
# package just installed. The registry is mocked: reads come from a table, the keys that would
# be written are recorded, nothing is written.
& {
    $root = 'HKLM:\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}'
    $enumRoot = 'HKLM:\SYSTEM\CurrentControlSet\Enum'
    $guid = '{4d36e968-e325-11ce-bfc1-08002be10318}'
    $classKeys = @{
        '0000' = @{ InfPath = 'oem12.inf'; DriverVersion = '2.0.0.2'; ProviderName = 'nvdriver-windows'; DriverDesc = 'NVIDIA GPU' }  # installed package
        '0001' = @{ InfPath = 'oem12.inf'; DriverVersion = '2.0.0.2'; ProviderName = 'nvdriver-windows'; DriverDesc = 'NVIDIA GPU' }  # installed package
        '0002' = @{ InfPath = 'oem11.inf'; DriverVersion = '2.0.0.1'; ProviderName = 'nvdriver-windows'; DriverDesc = 'NVIDIA GPU' }  # older package
        '0003' = @{ InfPath = 'oem9.inf';  DriverVersion = '1.0.0.0'; ProviderName = 'nvdriver-windows'; DriverDesc = 'NVIDIA GPU' }  # stale, GPU gone
        '0004' = @{ InfPath = 'oem3.inf';  DriverVersion = '30.0.0.1'; ProviderName = 'Other vendor'; DriverDesc = 'Other GPU' }
        '0005' = @{ InfPath = 'oem12.inf'; DriverVersion = '2.0.0.2'; ProviderName = 'nvdriver-windows'; DriverDesc = 'NVIDIA GPU' }  # same package, GPU gone
    }
    $enumKeys = @{}
    function Get-ItemProperty {
        [CmdletBinding()] param(
            [Parameter(Position = 0)][string]$Path,
            [string]$LiteralPath,
            [string]$Name
        )
        $p = if ($LiteralPath) { $LiteralPath } else { $Path }
        if ($p.StartsWith("$enumRoot\")) {
            $id = $p.Substring($enumRoot.Length + 1)
            if ($enumKeys.ContainsKey($id)) { return [pscustomobject]@{ Driver = $enumKeys[$id] } }
            return $null
        }
        if ($p.StartsWith("$root\")) {
            $name = $p.Substring($root.Length + 1)
            if ($classKeys.ContainsKey($name)) { return [pscustomobject]$classKeys[$name] }
        }
        return $null
    }
    $writes = [System.Collections.ArrayList]::new()
    function Set-NvUmdRegistryValues {
        param($KeyPath, $UmdDir)
        [void]$writes.Add($KeyPath)
        [pscustomobject]@{ Name = 'UserModeDriverName' }
    }
    function Set-ItemProperty { [void]$writes.Add('Set-ItemProperty') }
    function Remove-ItemProperty { [void]$writes.Add('Remove-ItemProperty') }

    function New-WiringGpu {
        param([int]$Code = 0, [string]$Inf = 'oem12.inf', [string]$Version = '2.0.0.2', [string]$Key = '0000',
              [string]$Status = '', [string]$Name = 'NVIDIA GeForce GTX 1050', [string]$DriverKey,
              [string]$InstanceId = '')
        if (-not $Status) { $Status = if ($Code) { 'Error' } else { 'OK' } }
        if (-not $PSBoundParameters.ContainsKey('DriverKey')) { $DriverKey = "$guid\$Key" }
        if (-not $InstanceId) { $InstanceId = "PCI\VEN_10DE&DEV_1C8D\$Key$Code$Inf" }
        [pscustomobject]@{ Name = $Name; InstanceId = $InstanceId; Status = $Status
                           ProblemCode = $Code; InfName = $Inf; DriverVersion = $Version; DriverKey = $DriverKey }
    }
    function Assert-Wiring {
        param([string]$Label, [object[]]$Gpus, [string[]]$Keys, [int]$Exit = 0, [string]$Outcome = 'Started',
              [string]$Published = 'oem12.inf', [string]$Version = '2.0.0.2', [int]$Rows = -1)
        $writes.Clear()
        $state = Test-NvDriverInstallState -BoundDevices $Gpus -PnpExit $Exit -AllowExpectedCode43
        Assert-Eq $state.Outcome $Outcome "wiring-$Label-outcome"
        $result = @(Set-NvAdapterUmdPaths -InstallState $state -PublishedInf $Published -PackageVersion $Version -UmdDir 'mock:\umd')
        $want = @($Keys | Where-Object { $_ } | ForEach-Object { "$root\$_" })
        Assert-Eq ($writes -join ',') ($want -join ',') "wiring-$Label-writes"
        if ($Rows -lt 0) { $Rows = if (Test-NvUmdWiringAllowed -InstallState $state) { @($Gpus).Count } else { 0 } }
        Assert-Eq $result.Count $Rows "wiring-$Label-rows"
        Assert-Eq ((@($result | Where-Object Wired | ForEach-Object Key)) -join ',') (@($Keys | Where-Object { $_ }) -join ',') "wiring-$Label-wired-rows"
        foreach ($row in $result) { Assert-Eq ([string]::IsNullOrEmpty($row.Reason)) $row.Wired "wiring-$Label-reason" }
    }

    # 26. The install state gates every write: failures, Code 43 and no bound device write nothing.
    $ok = New-WiringGpu
    $c43 = New-WiringGpu -Code 43 -Key '0001'
    $c14 = New-WiringGpu -Code 14
    Assert-Wiring 'healthy' @($ok) @('0000')
    Assert-Wiring 'healthy-3010' @($ok) @('0000') -Exit 3010 -Outcome 'RebootRequired'
    Assert-Wiring 'code14' @($c14) @('0000') -Outcome 'RebootRequired'
    Assert-Wiring 'code43' @($c43) @() -Outcome 'ExpectedCode43'
    Assert-Wiring 'code43-3010' @($c43) @() -Exit 3010 -Outcome 'ExpectedCode43'
    Assert-Wiring 'code43-code14' @($c43, $c14) @() -Outcome 'ExpectedCode43'
    Assert-Wiring 'code43-healthy' @($ok, $c43) @() -Outcome 'ExpectedCode43'
    Assert-Wiring 'code43-healthy-3010' @($ok, $c43) @() -Exit 3010 -Outcome 'ExpectedCode43'
    Assert-Wiring 'code52' @(New-WiringGpu -Code 52) @() -Outcome 'Failed'
    Assert-Wiring 'code43-code52-3010' @($c43, (New-WiringGpu -Code 52)) @() -Exit 3010 -Outcome 'Failed'
    Assert-Wiring 'healthy-code10-3010' @($ok, (New-WiringGpu -Code 10 -Key '0001')) @() -Exit 3010 -Outcome 'Failed'
    Assert-Wiring 'degraded' @(New-WiringGpu -Status 'Degraded') @() -Exit 3010 -Outcome 'Failed'
    Assert-Wiring 'none' @() @() -Exit 3010 -Outcome 'NoBoundDevice'

    # 27. Each adapter is verified on its own: published INF, driver version and class key.
    Assert-Wiring 'two-on-package' @($ok, (New-WiringGpu -Key '0001')) @('0000', '0001')
    Assert-Wiring 'two-packages' @($ok, (New-WiringGpu -Inf 'oem11.inf' -Version '2.0.0.1' -Key '0002')) @('0000')
    Assert-Wiring 'one-unidentified' @($ok, (New-WiringGpu -Inf '' -Version '' -Key '0001')) @('0000')
    Assert-Wiring 'same-version-other-inf' @($ok, (New-WiringGpu -Inf 'oem11.inf' -Key '0002')) @('0000')
    Assert-Wiring 'same-inf-other-version' @($ok, (New-WiringGpu -Version '2.0.0.1' -Key '0001')) @('0000')
    Assert-Wiring 'device-other-inf' @($ok, (New-WiringGpu -Inf 'oem11.inf' -Key '0001')) @('0000')
    Assert-Wiring 'other-package-only-3010' @(New-WiringGpu -Inf 'oem11.inf' -Version '2.0.0.1' -Key '0002') @() -Exit 3010 -Outcome 'RebootRequired'
    Assert-Wiring 'unidentified-only' @(New-WiringGpu -Inf '' -Version '') @()
    Assert-Wiring 'published-unknown' @($ok) @() -Published ''
    Assert-Wiring 'version-unknown' @($ok) @() -Version ''
    # Duplicate descriptions change nothing: the device instance names its own key.
    Assert-Wiring 'duplicate-names' @((New-WiringGpu -Key '0002' -Inf 'oem11.inf' -Version '2.0.0.1'), (New-WiringGpu -Key '0001')) @('0001')
    # Missing, foreign, stale and ambiguous mappings block every intended write
    # because all intended destinations are validated before any key changes.
    Assert-Wiring 'no-driver-key' @($ok, (New-WiringGpu -DriverKey '')) @()
    Assert-Wiring 'other-class-key' @($ok, (New-WiringGpu -DriverKey '{4d36e96c-e325-11ce-bfc1-08002be10318}\0001')) @()
    Assert-Wiring 'missing-class-key' @(New-WiringGpu -Key '0009') @()
    Assert-Wiring 'key-records-other-package' @(New-WiringGpu -Key '0002') @()
    Assert-Wiring 'ambiguous-key' @($ok, (New-WiringGpu)) @()

    $writes.Clear()
    $rows = @(Set-NvAdapterUmdPaths -InstallState (Test-NvDriverInstallState -BoundDevices @($ok, (New-WiringGpu -DriverKey '')) -PnpExit 0) `
        -PublishedInf 'oem12.inf' -PackageVersion '2.0.0.2' -UmdDir 'mock:\umd')
    Assert-Eq ($writes -join ',') '' 'wiring-blocked-all-writes'
    Assert-Eq $rows[1].Wired $false 'wiring-blocked-row'
    Assert-Eq $rows[1].InstanceId (New-WiringGpu -DriverKey '').InstanceId 'wiring-skip-id'
    Assert-Eq ([string]::IsNullOrEmpty($rows[1].Reason)) $false 'wiring-blocked-reason'

    # Enum\<InstanceId>\Driver fallback (the CIM probe shape) resolves the exact key.
    $enumOk = New-WiringGpu -DriverKey '' -InstanceId 'PCI\E'
    $enumKeys['PCI\E'] = "$guid\0001"
    $writes.Clear()
    $rows = @(Set-NvAdapterUmdPaths -InstallState (Test-NvDriverInstallState -BoundDevices @($enumOk) -PnpExit 0) `
        -PublishedInf 'oem12.inf' -PackageVersion '2.0.0.2' -UmdDir 'mock:\umd')
    Assert-Eq ($writes -join ',') "$root\0001" 'wiring-enum-fallback'
    Assert-Eq $rows[0].Wired $true 'wiring-enum-fallback-row'
    Assert-Eq $rows[0].Key '0001' 'wiring-enum-fallback-key'

    # The Enum mapping is exact: another class GUID, a stale class key or a
    # foreign provider blocks every intended write.
    $enumKeys['PCI\E'] = '{4d36e96c-e325-11ce-bfc1-08002be10318}\0001'
    $writes.Clear()
    $null = Set-NvAdapterUmdPaths -InstallState (Test-NvDriverInstallState -BoundDevices @($enumOk) -PnpExit 0) `
        -PublishedInf 'oem12.inf' -PackageVersion '2.0.0.2' -UmdDir 'mock:\umd'
    Assert-Eq ($writes -join ',') '' 'wiring-enum-wrong-class'
    $enumKeys['PCI\E'] = "$guid\0003"
    $writes.Clear()
    $null = Set-NvAdapterUmdPaths -InstallState (Test-NvDriverInstallState -BoundDevices @($enumOk) -PnpExit 0) `
        -PublishedInf 'oem12.inf' -PackageVersion '2.0.0.2' -UmdDir 'mock:\umd'
    Assert-Eq ($writes -join ',') '' 'wiring-enum-stale-key'
    $enumKeys.Clear()
    $enumKeys['PCI\E'] = "$guid\0004"
    $writes.Clear()
    $null = Set-NvAdapterUmdPaths -InstallState (Test-NvDriverInstallState -BoundDevices @($enumOk) -PnpExit 0) `
        -PublishedInf 'oem12.inf' -PackageVersion '2.0.0.2' -UmdDir 'mock:\umd'
    Assert-Eq ($writes -join ',') '' 'wiring-enum-foreign-provider'
    $enumKeys.Clear()

    # Two intended GPUs where one destination is stale or missing write nothing,
    # while one not on the installed package is skipped without blocking.
    $enumKeys['PCI\B'] = "$guid\0003"
    $enumKeys['PCI\A'] = "$guid\0000"
    $a = New-WiringGpu -DriverKey '' -InstanceId 'PCI\A'
    $b = New-WiringGpu -DriverKey '' -InstanceId 'PCI\B'
    $writes.Clear()
    $null = Set-NvAdapterUmdPaths -InstallState (Test-NvDriverInstallState -BoundDevices @($a, $b) -PnpExit 0) `
        -PublishedInf 'oem12.inf' -PackageVersion '2.0.0.2' -UmdDir 'mock:\umd'
    Assert-Eq ($writes -join ',') '' 'wiring-stale-blocks-all'
    $enumKeys.Clear()
    $enumKeys['PCI\A'] = "$guid\0000"
    $other = New-WiringGpu -InstanceId 'PCI\B' -Inf 'oem11.inf' -Version '2.0.0.1' -DriverKey ''
    $writes.Clear()
    $null = Set-NvAdapterUmdPaths -InstallState (Test-NvDriverInstallState -BoundDevices @($a, $other) -PnpExit 0) `
        -PublishedInf 'oem12.inf' -PackageVersion '2.0.0.2' -UmdDir 'mock:\umd'
    Assert-Eq ($writes -join ',') "$root\0000" 'wiring-other-package-does-not-block'
    $enumKeys.Clear()

    # 28. Only '{display class guid}\NNNN' is a display class key name.
    Assert-Eq (Get-NvDisplayClassKeyName -DriverKey "$guid\0007") '0007' 'class-key'
    Assert-Eq (Get-NvDisplayClassKeyName -DriverKey "$($guid.ToUpperInvariant())\0007") '0007' 'class-key-case'
    foreach ($bad in '', $null, "$guid\007", "$guid\0007\Features", '{4d36e96c-e325-11ce-bfc1-08002be10318}\0007', "x$guid\0007") {
        Assert-Eq (Get-NvDisplayClassKeyName -DriverKey $bad) $null "class-key-reject-$bad"
    }

    # 29. The installer's device probe, run against mocked PnP, supplies the key each GPU names.
    $tokens = $null
    $parseErrors = $null
    $ast = [System.Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot 'install_driver.ps1'), [ref]$tokens, [ref]$parseErrors)
    $probe = $ast.Find({ param($node) $node -is [System.Management.Automation.Language.AssignmentStatementAst] -and
        $node.Left.Extent.Text -eq '$probeBoundDevices' }, $true).Right.Expression.ScriptBlock.GetScriptBlock()
    $pnp = @{
        'PCI\A' = @{ DEVPKEY_Device_Service = 'nvdriver_wddm'; DEVPKEY_Device_DriverInfPath = 'oem12.inf'
                     DEVPKEY_Device_DriverVersion = '2.0.0.2'; DEVPKEY_Device_Driver = "$guid\0001" }
        'PCI\B' = @{ DEVPKEY_Device_Service = 'nvdriver_wddm'; DEVPKEY_Device_DriverInfPath = 'oem11.inf'
                     DEVPKEY_Device_DriverVersion = '2.0.0.1'; DEVPKEY_Device_Driver = "$guid\0002" }
        'PCI\C' = @{ DEVPKEY_Device_Service = 'other'; DEVPKEY_Device_Driver = "$guid\0004" }
    }
    function Get-PnpDevice {
        [CmdletBinding()] param($Class, [switch]$PresentOnly)
        foreach ($id in 'PCI\A', 'PCI\B', 'PCI\C') { [pscustomobject]@{ InstanceId = $id; FriendlyName = 'NVIDIA GPU'; Status = 'OK' } }
    }
    function Get-PnpDeviceProperty {
        [CmdletBinding()] param($InstanceId, $KeyName)
        [pscustomobject]@{ Data = $pnp[$InstanceId][$KeyName] }
    }
    $writes.Clear()
    $found = @(& $probe)
    Assert-Eq (($found | ForEach-Object DriverKey) -join ',') "$guid\0001,$guid\0002" 'probe-driver-keys'
    $rows = @(Set-NvAdapterUmdPaths -InstallState (Test-NvDriverInstallState -BoundDevices $found -PnpExit 0) `
        -PublishedInf 'oem12.inf' -PackageVersion '2.0.0.2' -UmdDir 'mock:\umd')
    Assert-Eq ($writes -join ',') "$root\0001" 'probe-writes'
    Assert-Eq $rows.Count 2 'probe-rows'
}

# 30. install_driver.ps1 has no other way to the registry than the guarded function.
$tokens = $null
$parseErrors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot 'install_driver.ps1'), [ref]$tokens, [ref]$parseErrors)
Assert-Eq $parseErrors.Count 0 'installer-parses'
$commands = @($ast.FindAll({ param($node) $node -is [System.Management.Automation.Language.CommandAst] }, $true) | ForEach-Object { $_.GetCommandName() })
Assert-Eq (@($commands | Where-Object { $_ -eq 'Set-NvAdapterUmdPaths' }).Count) 1 'installer-guarded-wiring'
foreach ($name in 'Set-NvUmdRegistryValues', 'Set-ItemProperty', 'New-ItemProperty', 'Remove-ItemProperty') {
    Assert-Eq ($commands -contains $name) $false "installer-no-direct-$name"
}

Write-Host 'PASS install_driver bind/start, retry, package-binding, expected-Code43, UMD-wiring and absent-GPU tests (37 cases)'
