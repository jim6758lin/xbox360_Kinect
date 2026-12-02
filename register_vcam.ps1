#Requires -Version 5.1
<#
.SYNOPSIS
    以系統管理員權限註冊 Windows 11 原生虛擬鏡頭 COM DLL（kinect_vcam_source.dll），
    並設定 FrameServer (LocalService) 所需的資料夾與共享記憶體存取權限。
#>

$ErrorActionPreference = "Stop"

# 若目前非系統管理員權限，自動彈出 UAC 重新以管理員啟動本腳本
$currentPrincipal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $currentPrincipal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Host "正在請求系統管理員權限以註冊虛擬鏡頭元件..." -ForegroundColor Yellow
    Start-Process powershell.exe -Verb RunAs -ArgumentList "-NoProfile -ExecutionPolicy Bypass -File `"$PSCommandPath`""
    exit 0
}

$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$dllPath = Join-Path $scriptDir "target\release\kinect_vcam_source.dll"
$sharedDir = "C:\ProgramData\Kinect360Studio"

if (-not (Test-Path $dllPath)) {
    Write-Host "[錯誤] 找不到編譯後的 DLL：$dllPath" -ForegroundColor Red
    Write-Host "請先在專案目錄執行 cargo build --release" -ForegroundColor Yellow
    Read-Host "按 Enter 鍵結束"
    exit 1
}

# 1. 建立跨 Session 共享資料夾並授權 Users、LocalService 與 AppContainer 存取
if (-not (Test-Path $sharedDir)) {
    New-Item -ItemType Directory -Path $sharedDir -Force | Out-Null
}
Write-Host "設定共享資料夾權限：$sharedDir" -ForegroundColor Cyan
icacls $sharedDir /grant "*S-1-5-32-545:(OI)(CI)M" /grant "NT AUTHORITY\LOCAL SERVICE:(OI)(CI)M" /grant "*S-1-15-2-1:(OI)(CI)RX" /T /Q | Out-Null

# 2. 確保 FrameServer (LocalService) 與 UWP 程式可讀取並載入 DLL
$dllDir = Split-Path -Parent $dllPath
Write-Host "設定 DLL 目錄讀取權限：$dllDir" -ForegroundColor Cyan
icacls $dllDir /grant "NT AUTHORITY\LOCAL SERVICE:(OI)(CI)RX" /grant "*S-1-15-2-1:(OI)(CI)RX" /Q | Out-Null

# 3. 呼叫 regsvr32 註冊 COM CLSID 至 HKLM
Write-Host "正在註冊 COM 元件：$dllPath" -ForegroundColor Cyan
$proc = Start-Process "regsvr32.exe" -ArgumentList "/s `"$dllPath`"" -Wait -PassThru
if ($proc.ExitCode -eq 0) {
    Write-Host ""
    Write-Host "[成功] 已完成 Kinect 360 Studio Cam 原生虛擬鏡頭註冊！" -ForegroundColor Green
    Write-Host "之後直接一般權限開啟 kinect_tilt_gui.exe 即可啟動虛擬鏡頭。" -ForegroundColor Green
} else {
    Write-Host "[失敗] regsvr32 結束代碼：$($proc.ExitCode)" -ForegroundColor Red
}

Write-Host ""
Read-Host "按 Enter 鍵關閉視窗"
