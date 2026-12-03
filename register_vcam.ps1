#Requires -Version 5.1
<#
.SYNOPSIS
    以系統管理員權限安裝並註冊 Windows 11 原生虛擬鏡頭 COM DLL（kinect_vcam_source.dll）。
    會先複製 DLL 至 C:\ProgramData\Kinect360Studio（避免 FrameServer 鎖住 Cargo 編譯目錄），
    設定 FrameServer (LocalService) 與 AppContainer 權限，再呼叫 regsvr32 註冊。
#>

$ErrorActionPreference = "Stop"

# 若目前非系統管理員權限，自動彈出 UAC 重新以管理員啟動本腳本
$currentPrincipal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $currentPrincipal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Host "正在請求系統管理員權限以安裝並註冊虛擬鏡頭元件..." -ForegroundColor Yellow
    Start-Process powershell.exe -Verb RunAs -ArgumentList "-NoProfile -ExecutionPolicy Bypass -File `"$PSCommandPath`""
    exit 0
}

$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
# 若 target\release 的 DLL 被 FrameServer 鎖住無法覆寫，cargo 仍會把新版放在 deps 目錄，自動挑選最新的一份
$candidates = @(
    (Join-Path $scriptDir "target\release\kinect_vcam_source.dll"),
    (Join-Path $scriptDir "target\release\deps\kinect_vcam_source.dll")
) | Where-Object { Test-Path $_ }
$srcDll = $candidates | Sort-Object { (Get-Item $_).LastWriteTime } -Descending | Select-Object -First 1
if (-not $srcDll) { $srcDll = Join-Path $scriptDir "target\release\kinect_vcam_source.dll" }
Write-Host "使用 DLL 來源：$srcDll" -ForegroundColor Gray
$sharedDir = "C:\ProgramData\Kinect360Studio"
$installedDll = Join-Path $sharedDir "kinect_vcam_source.dll"

if (-not (Test-Path $srcDll)) {
    Write-Host "[錯誤] 找不到編譯後的 DLL：$srcDll" -ForegroundColor Red
    Write-Host "請先在專案目錄執行 cargo build --workspace --release" -ForegroundColor Yellow
    Read-Host "按 Enter 鍵結束"
    exit 1
}

# 1. 短暫停止 Windows Camera Frame Server，解除先前載入的舊版 DLL 鎖定
Write-Host "正在暫停 FrameServer 以更新 DLL..." -ForegroundColor Cyan
Stop-Service -Name "FrameServer" -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 600

# 2. 建立跨 Session 共享資料夾並複製 DLL 至系統固定路徑（若舊 DLL 被瀏覽器鎖住，先改名為 .old 再寫入新版）
if (-not (Test-Path $sharedDir)) {
    New-Item -ItemType Directory -Path $sharedDir -Force | Out-Null
}
if (Test-Path $installedDll) {
    Remove-Item "$installedDll.old" -Force -ErrorAction SilentlyContinue
    Move-Item -Path $installedDll -Destination "$installedDll.old" -Force -ErrorAction SilentlyContinue
}
Copy-Item -Path $srcDll -Destination $installedDll -Force

# 3. 授權 Users、LocalService 與 ALL APPLICATION PACKAGES 存取共享目錄與 DLL
Write-Host "設定共享資料夾與 DLL 權限：$sharedDir" -ForegroundColor Cyan
icacls $sharedDir /grant "*S-1-5-32-545:(OI)(CI)M" /grant "NT AUTHORITY\LOCAL SERVICE:(OI)(CI)M" /grant "*S-1-15-2-1:(OI)(CI)RX" /T /Q | Out-Null

# 4. 呼叫 regsvr32 註冊固定路徑的 COM DLL 至 HKLM（Win11 MF + DirectShow 雙引擎共存）
Write-Host "正在註冊 MF 虛擬鏡頭 COM 元件：$installedDll" -ForegroundColor Cyan
$proc = Start-Process "regsvr32.exe" -ArgumentList "/s `"$installedDll`"" -Wait -PassThru

$dshowCandidates = @(
    (Join-Path $scriptDir "target\release\kinect_dshow_source.dll"),
    (Join-Path $scriptDir "target\release\deps\kinect_dshow_source.dll")
) | Where-Object { Test-Path $_ }
$srcDShowDll = $dshowCandidates | Sort-Object { (Get-Item $_).LastWriteTime } -Descending | Select-Object -First 1
$dshowExit = 0
if ($srcDShowDll) {
    $installedDShowDll = Join-Path $sharedDir "kinect_dshow_source.dll"
    if (Test-Path $installedDShowDll) {
        Remove-Item "$installedDShowDll.old" -Force -ErrorAction SilentlyContinue
        Move-Item -Path $installedDShowDll -Destination "$installedDShowDll.old" -Force -ErrorAction SilentlyContinue
    }
    Copy-Item -Path $srcDShowDll -Destination $installedDShowDll -Force
    Write-Host "正在註冊 DirectShow 虛擬鏡頭 COM 元件：$installedDShowDll" -ForegroundColor Cyan
    $procDShow = Start-Process "regsvr32.exe" -ArgumentList "/s `"$installedDShowDll`"" -Wait -PassThru
    $dshowExit = $procDShow.ExitCode
}

# 4.5 清理舊版遺留的 KinectWebCam DirectShow Filter（避免 Chrome 枚舉時因舊版 .ax 崩潰導致所有攝影機消失）
$legacyAx = Join-Path (Split-Path $scriptDir -Parent) "kinect_webcam.ax"
if (Test-Path $legacyAx) {
    Write-Host "正在解除註冊舊版 kinect_webcam.ax..." -ForegroundColor Yellow
    Start-Process "regsvr32.exe" -ArgumentList "/u /s `"$legacyAx`"" -Wait | Out-Null
}
$legacyClsid = "{2AAC6912-8C07-4952-98D3-115A89C80C99}"
@(
    "HKLM:\SOFTWARE\Classes\CLSID\$legacyClsid",
    "HKLM:\SOFTWARE\Classes\CLSID\{860BB310-5D01-11d0-BD3B-00A0C911CE86}\Instance\$legacyClsid",
    "HKCU:\SOFTWARE\Classes\CLSID\$legacyClsid",
    "HKCU:\SOFTWARE\Classes\CLSID\{860BB310-5D01-11d0-BD3B-00A0C911CE86}\Instance\$legacyClsid"
) | ForEach-Object {
    if (Test-Path $_) {
        Remove-Item $_ -Recurse -Force -ErrorAction SilentlyContinue
    }
}

# 5. 重新啟動 FrameServer（視系統需求自動待命）
Start-Service -Name "FrameServer" -ErrorAction SilentlyContinue

if ($proc.ExitCode -eq 0 -and $dshowExit -eq 0) {
    Write-Host ""
    Write-Host "[成功] 已完成 MF (Kinect 360 Studio Cam) ＋ DirectShow (Kinect 360 DirectShow Cam) 雙虛擬鏡頭安裝與註冊！" -ForegroundColor Green
    Write-Host "安裝路徑：$installedDll" -ForegroundColor Green
    Write-Host "（以後重新 cargo build 不再被系統鎖檔；若更新 DLL 只需再執行一次本腳本）" -ForegroundColor Gray
} else {
    Write-Host "[失敗] regsvr32 結束代碼：MF=$($proc.ExitCode), DirectShow=$dshowExit" -ForegroundColor Red
}

Write-Host ""
Read-Host "按 Enter 鍵關閉視窗"
