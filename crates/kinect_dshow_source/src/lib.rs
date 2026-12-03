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

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Media::DirectShow::{
        AMPROPERTY_PIN_CATEGORY, IAMStreamConfig, IPin, VIDEO_STREAM_CONFIG_CAPS,
    };
    use windows::Win32::Media::KernelStreaming::IKsPropertySet;

    /// 驗證 DirectShow Filter、Pin、IAMStreamConfig 與 IKsPropertySet 枚舉流程不崩潰
    #[test]
    fn test_dshow_filter_pin_capabilities() {
        let filter: IBaseFilter = KinectDShowFilter::new().into();
        let enum_pins = unsafe { filter.EnumPins().expect("EnumPins failed") };
        let mut pins: [Option<IPin>; 1] = [None];
        let mut fetched = 0u32;
        let hr = unsafe { enum_pins.Next(&mut pins, Some(&mut fetched)) };
        assert_eq!(hr, S_OK);
        assert_eq!(fetched, 1);
        let pin = pins[0].as_ref().unwrap();

        let dir = unsafe { pin.QueryDirection().expect("QueryDirection failed") };
        assert_eq!(dir, windows::Win32::Media::DirectShow::PINDIR_OUTPUT);

        let ks: IKsPropertySet = pin.cast().expect("cast IKsPropertySet failed");
        let mut cat = GUID::zeroed();
        let mut ret = 0u32;
        let ampropsetid_pin = GUID::from_u128(0x9b00_f101_1567_11d1_b3f1_00aa003761c5);
        unsafe {
            ks.Get(
                &ampropsetid_pin,
                AMPROPERTY_PIN_CATEGORY.0 as u32,
                std::ptr::null(),
                0,
                &mut cat as *mut _ as *mut c_void,
                std::mem::size_of::<GUID>() as u32,
                &mut ret,
            )
            .expect("IKsPropertySet::Get failed");
        }
        assert_eq!(cat, PIN_CATEGORY_CAPTURE_GUID);

        let cfg: IAMStreamConfig = pin.cast().expect("cast IAMStreamConfig failed");
        let mut count = 0i32;
        let mut size = 0i32;
        unsafe {
            cfg.GetNumberOfCapabilities(&mut count, &mut size)
                .expect("GetNumberOfCapabilities failed");
        }
        assert_eq!(count, 1);
        assert_eq!(size as usize, std::mem::size_of::<VIDEO_STREAM_CONFIG_CAPS>());

        let mut mt_ptr = std::ptr::null_mut();
        let mut caps = vec![0u8; size as usize];
        unsafe {
            cfg.GetStreamCaps(0, &mut mt_ptr, caps.as_mut_ptr())
                .expect("GetStreamCaps failed");
        }
        assert!(!mt_ptr.is_null());

        // 測試 QueryPinInfo / QueryFilterInfo / QueryId / EnumMediaTypes
        let mut pinfo = windows::Win32::Media::DirectShow::PIN_INFO::default();
        unsafe { pin.QueryPinInfo(&mut pinfo).expect("QueryPinInfo failed") };
        let id = unsafe { pin.QueryId().expect("QueryId failed") };
        assert!(!id.0.is_null());
        let mut finfo = windows::Win32::Media::DirectShow::FILTER_INFO::default();
        unsafe { filter.QueryFilterInfo(&mut finfo).expect("QueryFilterInfo failed") };
        let emt = unsafe { pin.EnumMediaTypes().expect("EnumMediaTypes failed") };
        let mut mts = [std::ptr::null_mut(); 1];
        let mut m_fetched = 0u32;
        let hr_mt = unsafe { emt.Next(&mut mts, Some(&mut m_fetched)) };
        assert_eq!(hr_mt, S_OK);
        assert_eq!(m_fetched, 1);
    }

    /// 驗證透過 COM `ICaptureGraphBuilder2::FindInterface`（模擬 Chrome DirectShow 枚舉）可取得 `IAMStreamConfig`
    #[test]
    fn test_capture_graph_builder_find_interface() {
        use windows::Win32::Media::DirectShow::{
            ICaptureGraphBuilder2, IFilterGraph2, IGraphBuilder,
        };
        use windows::Win32::Media::KernelStreaming::KSDATAFORMAT_TYPE_VIDEO;
        use windows::Win32::System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        };

        let clsid_capture_graph_builder2 = GUID::from_u128(0xBF87B6E1_8C27_11d0_B3F0_00AA003761C5);
        let clsid_filter_graph = GUID::from_u128(0xe436ebb3_524f_11ce_9f53_0020af0ba770);

        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let builder: ICaptureGraphBuilder2 = CoCreateInstance(
                &clsid_capture_graph_builder2,
                None,
                CLSCTX_INPROC_SERVER,
            )
            .expect("CoCreateInstance CaptureGraphBuilder2 failed");
            let graph: IFilterGraph2 =
                CoCreateInstance(&clsid_filter_graph, None, CLSCTX_INPROC_SERVER)
                    .expect("CoCreateInstance FilterGraph failed");
            let gb: IGraphBuilder = graph.cast().expect("cast IGraphBuilder failed");
            builder
                .SetFiltergraph(&gb)
                .expect("SetFiltergraph failed");

            let filter: IBaseFilter = KinectDShowFilter::new().into();
            let name = to_wide_null("Kinect 360 DirectShow Cam");
            graph
                .AddFilter(&filter, PCWSTR(name.as_ptr()))
                .expect("AddFilter failed");

            let mut raw_cfg: *mut c_void = std::ptr::null_mut();
            builder
                .FindInterface(
                    Some(&PIN_CATEGORY_CAPTURE_GUID),
                    Some(&KSDATAFORMAT_TYPE_VIDEO),
                    &filter,
                    &IAMStreamConfig::IID,
                    &mut raw_cfg,
                )
                .expect("FindInterface IAMStreamConfig failed");
            assert!(!raw_cfg.is_null());
            let cfg = IAMStreamConfig::from_raw(raw_cfg);
            let mut count = 0i32;
            let mut size = 0i32;
            cfg.GetNumberOfCapabilities(&mut count, &mut size)
                .expect("GetNumberOfCapabilities via FindInterface failed");
            assert_eq!(count, 1);
        }
    }
}
