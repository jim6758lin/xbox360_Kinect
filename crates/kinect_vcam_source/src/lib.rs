//! Windows 11 原生 Media Foundation 虛擬鏡頭 COM DLL（`kinect_vcam_source.dll`）
//!
//! 實作 Windows 11 `MFCreateVirtualCamera` 所需的 COM 媒體來源元件，供系統
//! `FrameServer` 載入並從 `kinect_vcam_ipc` 共享記憶體讀取 Kinect 360 加工後的
//! 640x480 影格，輸出成全系統通用的虛擬鏡頭（`Kinect 360 Studio Cam`）。

mod activate;
mod source;
mod stream;

use activate::VirtualCamActivate;
use kinect_vcam_ipc::{
    CLSID_KINECT_VCAM_SOURCE, CLSID_KINECT_VCAM_SOURCE_STR, SHARED_DIR_PATH, VCAM_FRIENDLY_NAME,
    VCAM_LOG_PATH,
};
use std::ffi::{OsStr, c_void};
use std::fs::OpenOptions;
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use windows::Win32::Foundation::{
    BOOL, CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_INVALIDARG, E_NOINTERFACE,
    E_POINTER, HMODULE, S_FALSE, S_OK, TRUE,
};
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
use windows::Win32::System::LibraryLoader::{DisableThreadLibraryCalls, GetModuleFileNameW};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteTreeW, RegSetValueExW,
};
use windows::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
use windows::core::{GUID, HRESULT, IUnknown, Interface, PCWSTR, implement};

/// 儲存本 DLL 模組控制代碼（供 `DllRegisterServer` 取得完整 DLL 路徑）
static MODULE_HANDLE: AtomicUsize = AtomicUsize::new(0);

/// 記錄目前存活的 COM 物件與伺服器鎖定計數（供 `DllCanUnloadNow` 判斷）
static LIVE_OBJECTS: AtomicU32 = AtomicU32::new(0);

/// 增加存活物件計數
pub(crate) fn inc_object_count() {
    LIVE_OBJECTS.fetch_add(1, Ordering::Relaxed);
}

/// 減少存活物件計數
pub(crate) fn dec_object_count() {
    LIVE_OBJECTS.fetch_sub(1, Ordering::Relaxed);
}

/// 寫入輕量診斷日誌至 `C:\ProgramData\Kinect360Studio\vcam_source.log`（方便追蹤 FrameServer 載入流程）
pub(crate) fn vcam_log(msg: &str) {
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(VCAM_LOG_PATH)
    {
        let pid = std::process::id();
        let _ = writeln!(f, "[PID:{}] {}", pid, msg);
    }
}

/// 將 Rust 字串轉為結尾含 0 的 UTF-16 緩衝區
fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

/// COM 類別工廠，負責建立 `VirtualCamActivate` 實例（回應 `FrameServer` 的 `CoCreateInstance`）
#[implement(IClassFactory)]
struct VirtualCamClassFactory;

impl VirtualCamClassFactory {
    /// 建立新的類別工廠實例並遞增存活計數
    fn new() -> Self {
        inc_object_count();
        Self
    }
}

impl Drop for VirtualCamClassFactory {
    /// 釋放類別工廠時遞減存活計數
    fn drop(&mut self) {
        dec_object_count();
    }
}

impl IClassFactory_Impl for VirtualCamClassFactory_Impl {
    /// 建立 `VirtualCamActivate` 物件並查詢呼叫端指定的介面（通常為 `IMFActivate`）
    fn CreateInstance(
        &self,
        punkouter: Option<&IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> windows::core::Result<()> {
        if ppvobject.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *ppvobject = std::ptr::null_mut();
        }
        if punkouter.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        if riid.is_null() {
            return Err(E_INVALIDARG.into());
        }

        let requested_iid = unsafe { *riid };
        vcam_log(&format!(
            "ClassFactory::CreateInstance requested IID={:?}",
            requested_iid
        ));

        let activate = VirtualCamActivate::new()?;
        let unk: IUnknown = activate.into();
        let hr = unsafe { unk.query(&requested_iid, ppvobject) };
        if hr.is_err() {
            vcam_log(&format!(
                "ClassFactory::CreateInstance QueryInterface failed hr=0x{:08X}",
                hr.0 as u32
            ));
            return Err(hr.into());
        }
        Ok(())
    }

    /// 控制 COM 伺服器鎖定狀態
    fn LockServer(&self, flock: BOOL) -> windows::core::Result<()> {
        if flock.as_bool() {
            inc_object_count();
        } else {
            dec_object_count();
        }
        Ok(())
    }
}

/// DLL 進入點：儲存模組控制代碼並停用執行緒通知以提升效能
#[unsafe(no_mangle)]
pub extern "system" fn DllMain(
    hinst_dll: HMODULE,
    fdw_reason: u32,
    _lpv_reserved: *mut c_void,
) -> BOOL {
    if fdw_reason == DLL_PROCESS_ATTACH {
        MODULE_HANDLE.store(hinst_dll.0 as usize, Ordering::Relaxed);
        unsafe {
            let _ = DisableThreadLibraryCalls(hinst_dll);
        }
    }
    TRUE
}

/// COM 標準匯出函式：提供對應 CLSID 的 `IClassFactory`
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }
    unsafe {
        *ppv = std::ptr::null_mut();
    }
    if rclsid.is_null() || riid.is_null() {
        return E_INVALIDARG;
    }

    let clsid = unsafe { *rclsid };
    let iid = unsafe { *riid };
    vcam_log(&format!(
        "DllGetClassObject CLSID={:?} IID={:?}",
        clsid, iid
    ));

    if clsid != CLSID_KINECT_VCAM_SOURCE {
        return CLASS_E_CLASSNOTAVAILABLE;
    }

    let factory: IClassFactory = VirtualCamClassFactory::new().into();
    let hr = unsafe { factory.query(&iid, ppv) };
    if hr.is_err() {
        return E_NOINTERFACE;
    }
    S_OK
}

/// COM 標準匯出函式：回報目前是否可安全卸載 DLL
#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    if LIVE_OBJECTS.load(Ordering::Relaxed) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

/// 輔助函式：在指定登錄機碼下寫入 `REG_SZ` 字串值
fn set_reg_sz(hkey: HKEY, name: Option<&str>, value: &str) -> Result<(), HRESULT> {
    let val_wide = to_wide_null(value);
    let val_bytes = unsafe {
        std::slice::from_raw_parts(val_wide.as_ptr() as *const u8, val_wide.len() * 2)
    };
    let name_wide = name.map(to_wide_null);
    let name_ptr = match &name_wide {
        Some(w) => PCWSTR(w.as_ptr()),
        None => PCWSTR::null(),
    };

    let err = unsafe { RegSetValueExW(hkey, name_ptr, 0, REG_SZ, Some(val_bytes)) };
    if err.is_err() {
        return Err(err.to_hresult());
    }
    Ok(())
}

/// 取得目前 DLL 的完整檔案路徑
fn current_dll_path() -> Result<String, HRESULT> {
    let raw = MODULE_HANDLE.load(Ordering::Relaxed);
    let hmod = HMODULE(raw as *mut c_void);
    let mut buf = vec![0u16; 1024];
    let len = unsafe { GetModuleFileNameW(hmod, &mut buf) } as usize;
    if len == 0 || len >= buf.len() {
        return Err(HRESULT::from_win32(122));
    }
    Ok(String::from_utf16_lossy(&buf[..len]))
}

/// COM 標準匯出函式（供 `regsvr32 kinect_vcam_source.dll` 以系統管理員權限呼叫）
///
/// 將 CLSID 寫入 `HKLM\SOFTWARE\Classes\CLSID\{...}\InprocServer32` 供 Windows 11
/// `FrameServer` 載入，同時建立跨 Session 共享資料夾 `C:\ProgramData\Kinect360Studio`。
#[unsafe(no_mangle)]
pub extern "system" fn DllRegisterServer() -> HRESULT {
    // 預先建立共享資料夾
    let _ = std::fs::create_dir_all(SHARED_DIR_PATH);

    let dll_path = match current_dll_path() {
        Ok(p) => p,
        Err(hr) => return hr,
    };

    // 寫入 HKLM\SOFTWARE\Classes\CLSID\{CLSID}
    let clsid_key_path = format!(r"SOFTWARE\Classes\CLSID\{}", CLSID_KINECT_VCAM_SOURCE_STR);
    let clsid_key_wide = to_wide_null(&clsid_key_path);
    let mut clsid_key = HKEY::default();
    let err = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(clsid_key_wide.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut clsid_key,
            None,
        )
    };
    if err.is_err() {
        return err.to_hresult();
    }

    let res_name = set_reg_sz(clsid_key, None, VCAM_FRIENDLY_NAME);

    // 寫入 InprocServer32 子機碼（DLL 完整路徑與 ThreadingModel = Both）
    let inproc_wide = to_wide_null("InprocServer32");
    let mut inproc_key = HKEY::default();
    let err_inproc = unsafe {
        RegCreateKeyExW(
            clsid_key,
            PCWSTR(inproc_wide.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut inproc_key,
            None,
        )
    };

    let final_hr = if res_name.is_err() {
        res_name.unwrap_err()
    } else if err_inproc.is_err() {
        err_inproc.to_hresult()
    } else {
        let r1 = set_reg_sz(inproc_key, None, &dll_path);
        let r2 = set_reg_sz(inproc_key, Some("ThreadingModel"), "Both");
        unsafe {
            let _ = RegCloseKey(inproc_key);
        }
        match (r1, r2) {
            (Ok(()), Ok(())) => S_OK,
            (Err(hr), _) | (_, Err(hr)) => hr,
        }
    };

    unsafe {
        let _ = RegCloseKey(clsid_key);
    }

    if final_hr == S_OK {
        vcam_log(&format!("DllRegisterServer OK: {}", dll_path));
    }
    final_hr
}

/// COM 標準匯出函式（供 `regsvr32 /u kinect_vcam_source.dll` 反註冊使用）
#[unsafe(no_mangle)]
pub extern "system" fn DllUnregisterServer() -> HRESULT {
    let clsid_key_path = format!(r"SOFTWARE\Classes\CLSID\{}", CLSID_KINECT_VCAM_SOURCE_STR);
    let clsid_key_wide = to_wide_null(&clsid_key_path);
    let err = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, PCWSTR(clsid_key_wide.as_ptr())) };
    if err.is_err() {
        return err.to_hresult();
    }
    vcam_log("DllUnregisterServer OK");
    S_OK
}
