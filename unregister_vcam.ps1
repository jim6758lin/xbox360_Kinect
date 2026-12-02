#Requires -Version 5.1
<#
.SYNOPSIS
    以系統管理員權限反註冊 Windows 11 原生虛擬鏡頭 COM DLL（kinect_vcam_source.dll）。
#>

$ErrorActionPreference = "Stop"

$currentPrincipal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $currentPrincipal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Host "正在請求系統管理員權限以反註冊虛擬鏡頭元件..." -ForegroundColor Yellow
    Start-Process powershell.exe -Verb RunAs -ArgumentList "-NoProfile -ExecutionPolicy Bypass -File `"$PSCommandPath`""
    exit 0
}

$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$dllPath = Join-Path $scriptDir "target\release\kinect_vcam_source.dll"

if (-not (Test-Path $dllPath)) {
    Write-Host "[錯誤] 找不到 DLL：$dllPath" -ForegroundColor Red
    Read-Host "按 Enter 鍵結束"
    exit 1
}

$proc = Start-Process "regsvr32.exe" -ArgumentList "/u /s `"$dllPath`"" -Wait -PassThru
if ($proc.ExitCode -eq 0) {
    Write-Host "[成功] 已移除 Kinect 360 Studio Cam COM 註冊。" -ForegroundColor Green
} else {
    Write-Host "[失敗] regsvr32 /u 結束代碼：$($proc.ExitCode)" -ForegroundColor Red
}

Read-Host "按 Enter 鍵關閉視窗"
