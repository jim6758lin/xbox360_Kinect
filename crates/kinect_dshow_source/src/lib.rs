//! DirectShow 虛擬鏡頭 COM Filter DLL（`kinect_dshow_source.dll`）
//!
//! 與 Win11 原生 Media Foundation 虛擬鏡頭（`kinect_vcam_source.dll`）共存，
//! 共用同一份 `kinect_vcam_ipc` 跨行程共享記憶體（`C:\ProgramData\Kinect360Studio\frame_ring.bin`），
//! 註冊至 DirectShow `CLSID_VideoInputDeviceCategory`，讓 Chrome、OBS、Zoom 等
//! 優先使用 DirectShow 枚舉的應用程式都能穩定偵測並顯示 `Kinect 360 DirectShow Cam`。

mod filter;
mod pin;

use filter::KinectDShowFilter;
use kinect_vcam_ipc::{
    CLSID_KINECT_DSHOW_SOURCE, CLSID_KINECT_DSHOW_SOURCE_STR, DSHOW_FRIENDLY_NAME, DSHOW_LOG_PATH,
    SHARED_DIR_PATH,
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
use windows::Win32::Media::DirectShow::{
    IBaseFilter, IFilterMapper2, MERIT_DO_NOT_USE, REG_PINFLAG_B_OUTPUT, REGFILTER2, REGFILTER2_0,
    REGFILTERPINS2, REGPINTYPES,
};

/// DirectShow 標準 GUID：`CLSID_FilterMapper2`
const CLSID_FILTER_MAPPER2: GUID = GUID::from_u128(0xcda4_2200_bd88_11d0_bd4e_00a0c911ce86);
/// DirectShow 標準視訊擷取裝置分類：`CLSID_VideoInputDeviceCategory`
const CLSID_VIDEO_INPUT_DEVICE_CATEGORY: GUID =
    GUID::from_u128(0x860b_b310_5d01_11d0_bd3b_00a0c911ce86);
/// DirectShow 標準擷取 Pin 類別：`PIN_CATEGORY_CAPTURE`
pub(crate) const PIN_CATEGORY_CAPTURE_GUID: GUID =
    GUID::from_u128(0xfb6c_4281_0353_11d1_905f_0000c0cc16ba);
/// DirectShow 標準 `MEDIASUBTYPE_RGB32`：`{E436EB7E-524F-11CE-9F53-0020AF0BA770}`
pub(crate) const MEDIASUBTYPE_RGB32_GUID: GUID =
    GUID::from_u128(0xe436_eb7e_524f_11ce_9f53_0020af0ba770);
use windows::Win32::Media::KernelStreaming::KSDATAFORMAT_TYPE_VIDEO;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED,
    IClassFactory, IClassFactory_Impl,
};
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

/// 寫入輕量診斷日誌至 `C:\ProgramData\Kinect360Studio\dshow_source.log`
pub(crate) fn dshow_log(msg: &str) {
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(DSHOW_LOG_PATH)
    {
        let pid = std::process::id();
        let _ = writeln!(f, "[PID:{}] {}", pid, msg);
    }
}

/// 將 Rust 字串轉為結尾含 0 的 UTF-16 緩衝區
pub(crate) fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

/// DirectShow COM 類別工廠，負責建立 `KinectDShowFilter` 實例
#[implement(IClassFactory)]
struct DShowClassFactory;

impl DShowClassFactory {
    fn new() -> Self {
        inc_object_count();
        Self
    }
}

impl Drop for DShowClassFactory {
    fn drop(&mut self) {
        dec_object_count();
    }
}

impl IClassFactory_Impl for DShowClassFactory_Impl {
    fn CreateInstance(
        &self,
        punkouter: Option<&IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> windows::core::Result<()> {
        if ppvobject.is_null() || riid.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *ppvobject = std::ptr::null_mut();
        }
        if punkouter.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }

        dshow_log("DShowClassFactory::CreateInstance");
        let filter: IBaseFilter = KinectDShowFilter::new().into();
        let hr = unsafe { filter.query(&*riid, ppvobject) };
        if hr.is_ok() {
            Ok(())
        } else {
            Err(E_NOINTERFACE.into())
        }
    }

    fn LockServer(&self, flock: BOOL) -> windows::core::Result<()> {
        if flock.as_bool() {
            inc_object_count();
        } else {
            dec_object_count();
        }
        Ok(())
    }
}

/// DLL 進入點：保存模組控制代碼並關閉執行緒 attach/detach 通知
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

/// COM 匯出函式：回傳 `DShowClassFactory`
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() || rclsid.is_null() || riid.is_null() {
        return E_INVALIDARG;
    }
    unsafe {
        *ppv = std::ptr::null_mut();
        if *rclsid != CLSID_KINECT_DSHOW_SOURCE {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let factory: IClassFactory = DShowClassFactory::new().into();
        factory.query(&*riid, ppv)
    }
}

/// COM 匯出函式：回報目前是否可安全卸載 DLL
#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    if LIVE_OBJECTS.load(Ordering::Relaxed) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

/// 寫入 HKLM COM 註冊表與 DirectShow `CLSID_VideoInputDeviceCategory` Filter 註冊
#[unsafe(no_mangle)]
pub extern "system" fn DllRegisterServer() -> HRESULT {
    let hmod = HMODULE(MODULE_HANDLE.load(Ordering::Relaxed) as *mut c_void);
    let mut path_buf = [0u16; 1024];
    let len = unsafe { GetModuleFileNameW(hmod, &mut path_buf) } as usize;
    if len == 0 {
        return windows::Win32::Foundation::E_FAIL;
    }
    let dll_path = String::from_utf16_lossy(&path_buf[..len]);
    let _ = std::fs::create_dir_all(SHARED_DIR_PATH);

    // 1. 註冊標準 COM InprocServer32
    let clsid_key_path = format!(r"SOFTWARE\Classes\CLSID\{}", CLSID_KINECT_DSHOW_SOURCE_STR);
    let inproc_key_path = format!(
        r"SOFTWARE\Classes\CLSID\{}\InprocServer32",
        CLSID_KINECT_DSHOW_SOURCE_STR
    );
    if !reg_set_sz(&clsid_key_path, None, DSHOW_FRIENDLY_NAME)
        || !reg_set_sz(&inproc_key_path, None, &dll_path)
        || !reg_set_sz(&inproc_key_path, Some("ThreadingModel"), "Both")
    {
        return windows::Win32::Foundation::E_ACCESSDENIED;
    }

    // 2. 透過 IFilterMapper2 註冊進 CLSID_VideoInputDeviceCategory，讓 Chrome／OBS 枚舉到本裝置
    let hr_init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let need_uninit = hr_init.is_ok();
    let res = unsafe { register_dshow_category() };
    if need_uninit {
        unsafe { CoUninitialize() };
    }

    match res {
        Ok(()) => {
            dshow_log(&format!("DllRegisterServer OK: {}", dll_path));
            S_OK
        }
        Err(e) => {
            dshow_log(&format!("DllRegisterServer FilterMapper failed: {:?}", e));
            e.code()
        }
    }
}

/// 透過 `IFilterMapper2::RegisterFilter` 將虛擬鏡頭註冊為視訊擷取裝置
unsafe fn register_dshow_category() -> windows::core::Result<()> {
    let mapper: IFilterMapper2 =
        unsafe { CoCreateInstance(&CLSID_FILTER_MAPPER2, None, CLSCTX_INPROC_SERVER)? };

    let pin_types = [REGPINTYPES {
        clsMajorType: &KSDATAFORMAT_TYPE_VIDEO,
        clsMinorType: &MEDIASUBTYPE_RGB32_GUID,
    }];
    let pins = [REGFILTERPINS2 {
        dwFlags: REG_PINFLAG_B_OUTPUT.0 as u32,
        cInstances: 1,
        nMediaTypes: pin_types.len() as u32,
        lpMediaType: pin_types.as_ptr(),
        nMediums: 0,
        lpMedium: std::ptr::null(),
        clsPinCategory: &PIN_CATEGORY_CAPTURE_GUID,
    }];
    let rf2 = REGFILTER2 {
        dwVersion: 2,
        dwMerit: MERIT_DO_NOT_USE.0 as u32,
        Anonymous: REGFILTER2_0 {
            Anonymous2: windows::Win32::Media::DirectShow::REGFILTER2_0_1 {
                cPins2: pins.len() as u32,
                rgPins2: pins.as_ptr(),
            },
        },
    };

    let name_w = to_wide_null(DSHOW_FRIENDLY_NAME);
    unsafe {
        mapper.RegisterFilter(
            &CLSID_KINECT_DSHOW_SOURCE,
            PCWSTR(name_w.as_ptr()),
            None,
            &CLSID_VIDEO_INPUT_DEVICE_CATEGORY,
            PCWSTR(name_w.as_ptr()),
            &rf2,
        )
    }
}

/// 解除註冊 DirectShow Filter 與 HKLM COM 機碼
#[unsafe(no_mangle)]
pub extern "system" fn DllUnregisterServer() -> HRESULT {
    let hr_init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let need_uninit = hr_init.is_ok();
    unsafe {
        if let Ok(mapper) =
            CoCreateInstance::<_, IFilterMapper2>(&CLSID_FILTER_MAPPER2, None, CLSCTX_INPROC_SERVER)
        {
            let _ = mapper.UnregisterFilter(
                &CLSID_VIDEO_INPUT_DEVICE_CATEGORY,
                PCWSTR::null(),
                &CLSID_KINECT_DSHOW_SOURCE,
            );
        }
    }
    if need_uninit {
        unsafe { CoUninitialize() };
    }

    let clsid_key_path = to_wide_null(&format!(
        r"SOFTWARE\Classes\CLSID\{}",
        CLSID_KINECT_DSHOW_SOURCE_STR
    ));
    unsafe {
        let _ = RegDeleteTreeW(HKEY_LOCAL_MACHINE, PCWSTR(clsid_key_path.as_ptr()));
    }
    S_OK
}

/// 寫入 REG_SZ 至 `HKEY_LOCAL_MACHINE`
fn reg_set_sz(subkey: &str, value_name: Option<&str>, data: &str) -> bool {
    let subkey_w = to_wide_null(subkey);
    let data_w = to_wide_null(data);
    let mut hkey = HKEY::default();
    let st = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey_w.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
    };
    if st.is_err() {
        return false;
    }

    let name_w = value_name.map(to_wide_null);
    let name_ptr = name_w
        .as_ref()
        .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr()));
    let bytes = unsafe {
        std::slice::from_raw_parts(data_w.as_ptr() as *const u8, data_w.len() * 2)
    };
    let st2 = unsafe { RegSetValueExW(hkey, name_ptr, 0, REG_SZ, Some(bytes)) };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    st2.is_ok()
}
