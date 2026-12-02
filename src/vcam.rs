//! Windows 11 原生虛擬鏡頭生命週期管理模組（`MFCreateVirtualCamera`）
//!
//! 封裝 `mfsensorgroup.dll` 的 `MFCreateVirtualCamera` API 與 `SharedFrameProducer`，
//! 提供檢查 COM 註冊狀態、啟動／停止 `Kinect 360 Studio Cam` 虛擬鏡頭，以及即時推送
//! 640x480 RGBA8 影格至系統 `FrameServer` 的高階安全介面。

use kinect_vcam_ipc::{
    CLSID_KINECT_VCAM_SOURCE_STR, SharedFrameProducer, VCAM_FRIENDLY_NAME,
};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::MediaFoundation::{
    IMFVirtualCamera, MF_VERSION, MFCreateVirtualCamera, MFSTARTUP_LITE, MFShutdown, MFStartup,
    MFVirtualCameraAccess_CurrentUser, MFVirtualCameraLifetime_Session,
    MFVirtualCameraType_SoftwareCameraSource,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_SZ, RegCloseKey, RegGetValueW, RegOpenKeyExW,
};
use windows::core::PCWSTR;

/// 將 Rust 字串轉為結尾含 0 的 Windows UTF-16 緩衝區
fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

/// 檢查虛擬鏡頭 COM DLL 是否已於 `HKLM\SOFTWARE\Classes\CLSID` 完成註冊
///
/// 若已註冊且對應 DLL 檔案實際存在於磁碟，回傳 `Some(dll_path)`；否則回傳 `None`。
pub fn registered_vcam_dll_path() -> Option<String> {
    let key_path = format!(
        r"SOFTWARE\Classes\CLSID\{}\InprocServer32",
        CLSID_KINECT_VCAM_SOURCE_STR
    );
    let wide_key = to_wide_null(&key_path);
    let mut hkey = HKEY::default();

    let open_res = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(wide_key.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        )
    };
    if open_res.is_err() {
        return None;
    }

    let mut byte_len: u32 = 0;
    let query_size = unsafe {
        RegGetValueW(
            hkey,
            PCWSTR::null(),
            PCWSTR::null(),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut byte_len),
        )
    };

    let result = if query_size.is_ok() && byte_len >= 2 {
        let mut buf = vec![0u16; (byte_len as usize).div_ceil(2)];
        let mut actual_bytes = (buf.len() * 2) as u32;
        let read_res = unsafe {
            RegGetValueW(
                hkey,
                PCWSTR::null(),
                PCWSTR::null(),
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr() as *mut _),
                Some(&mut actual_bytes),
            )
        };
        if read_res.is_ok() {
            let trimmed_len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            let path_str = String::from_utf16_lossy(&buf[..trimmed_len]);
            if Path::new(&path_str).exists() {
                Some(path_str)
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    unsafe {
        let _ = RegCloseKey(hkey);
    }
    result
}

/// 運作中的 Windows 11 原生虛擬鏡頭工作階段
///
/// 存活期間會在系統中掛載 `Kinect 360 Studio Cam`，並於 `Drop` 時自動停止並移除虛擬裝置。
pub struct VirtualCameraSession {
    vcam: IMFVirtualCamera,
    producer: SharedFrameProducer,
    mf_started: bool,
    com_initialized: bool,
}

impl VirtualCameraSession {
    /// 啟動 Windows 11 原生虛擬鏡頭並開啟共享記憶體影格生產者
    pub fn start() -> Result<Self, String> {
        // 先確認 COM DLL 已透過管理員 regsvr32 註冊，避免回傳晦澀的系統錯誤碼
        if registered_vcam_dll_path().is_none() {
            return Err(
                "尚未註冊虛擬鏡頭元件（kinect_vcam_source.dll），請先以系統管理員身分執行 register_vcam.ps1"
                    .to_string(),
            );
        }

        // 先建立共享記憶體影格緩衝區，確保 FrameServer 載入 DLL 時檔案已就緒
        let producer = SharedFrameProducer::open_or_create()?;

        // 初始化執行緒 COM 與 Media Foundation 執行環境
        let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com_initialized = if com_hr.is_ok() {
            true
        } else if com_hr == RPC_E_CHANGED_MODE {
            false
        } else {
            return Err(format!("CoInitializeEx 失敗：0x{:08X}", com_hr.0 as u32));
        };

        if let Err(e) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) } {
            if com_initialized {
                unsafe {
                    CoUninitialize();
                }
            }
            return Err(format!("MFStartup 初始化失敗：{}", e));
        }

        // 呼叫 Windows 11 原生 MFCreateVirtualCamera 建立軟體虛擬鏡頭
        let friendly_w = to_wide_null(VCAM_FRIENDLY_NAME);
        let source_id_w = to_wide_null(CLSID_KINECT_VCAM_SOURCE_STR);

        let vcam = match unsafe {
            MFCreateVirtualCamera(
                MFVirtualCameraType_SoftwareCameraSource,
                MFVirtualCameraLifetime_Session,
                MFVirtualCameraAccess_CurrentUser,
                PCWSTR(friendly_w.as_ptr()),
                PCWSTR(source_id_w.as_ptr()),
                None,
            )
        } {
            Ok(cam) => cam,
            Err(e) => {
                unsafe {
                    let _ = MFShutdown();
                    if com_initialized {
                        CoUninitialize();
                    }
                }
                return Err(format!("MFCreateVirtualCamera 建立失敗：{}", e));
            }
        };

        // 啟動虛擬鏡頭，讓 FrameServer 載入 COM DLL 並對全系統曝光裝置
        if let Err(e) = unsafe { vcam.Start(None) } {
            unsafe {
                let _ = vcam.Remove();
                let _ = MFShutdown();
                if com_initialized {
                    CoUninitialize();
                }
            }
            return Err(format!(
                "IMFVirtualCamera::Start 失敗（請確認已執行 register_vcam.ps1 設定權限）：{}",
                e
            ));
        }

        Ok(Self {
            vcam,
            producer,
            mf_started: true,
            com_initialized,
        })
    }

    /// 推送一張最新 640x480 RGBA8 影格至虛擬鏡頭
    pub fn push_rgba_frame(&self, rgba: &[u8]) {
        self.producer.write_rgba_frame(rgba);
    }

    /// 取得虛擬鏡頭在系統中的顯示名稱
    pub fn friendly_name(&self) -> &'static str {
        VCAM_FRIENDLY_NAME
    }
}

impl Drop for VirtualCameraSession {
    /// 停止並移除虛擬鏡頭裝置，同時釋放 Media Foundation 與 COM 資源
    fn drop(&mut self) {
        self.producer.mark_inactive();
        unsafe {
            let _ = self.vcam.Stop();
            let _ = self.vcam.Remove();
            if self.mf_started {
                let _ = MFShutdown();
            }
            if self.com_initialized {
                CoUninitialize();
            }
        }
    }
}
