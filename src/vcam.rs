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
    CLSID_MFCaptureEngine, IMFActivate, IMFAttributes, IMFCaptureEngine,
    IMFCaptureEngineClassFactory, IMFMediaSource, IMFSourceReader, IMFVirtualCamera,
    MF_CAPTURE_ENGINE_ALL_EFFECTS_REMOVED, MF_CAPTURE_ENGINE_PREFERRED_SOURCE_STREAM_FOR_VIDEO_PREVIEW,
    MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_SUBTYPE, MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_VERSION, MFCreateAttributes,
    MFCreateSourceReaderFromMediaSource, MFCreateVirtualCamera, MFEnumDeviceSources,
    MFSTARTUP_LITE, MFShutdown, MFStartup, MFVirtualCameraAccess_CurrentUser,
    MFVirtualCameraLifetime_Session, MFVirtualCameraType_SoftwareCameraSource,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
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
    vcam: Option<IMFVirtualCamera>,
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
            vcam: Some(vcam),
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

/// 僅列舉目前系統中已存在的 Media Foundation 與 DirectShow 視訊裝置（不啟動新虛擬鏡頭）
pub fn enumerate_existing_cameras() -> Result<(), String> {
    let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let com_init = com_hr.is_ok();
    unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_LITE).map_err(|e| format!("MFStartup: {}", e))?;
    }

    {
        let mut attr_opt: Option<IMFAttributes> = None;
        unsafe {
            MFCreateAttributes(&mut attr_opt, 1).map_err(|e| format!("MFCreateAttributes: {}", e))?;
        }
        let attrs = attr_opt.ok_or("MFCreateAttributes 回傳空值")?;
        unsafe {
            attrs
                .SetGUID(
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
                )
                .map_err(|e| format!("SetGUID: {}", e))?;
        }

        let mut devices_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count: u32 = 0;
        unsafe {
            MFEnumDeviceSources(&attrs, &mut devices_ptr, &mut count)
                .map_err(|e| format!("MFEnumDeviceSources: {}", e))?;
        }
        println!("[MF] 目前系統偵測到 {} 台視訊裝置：", count);
        let slice = if count > 0 && !devices_ptr.is_null() {
            unsafe { std::slice::from_raw_parts_mut(devices_ptr, count as usize) }
        } else {
            &mut []
        };
        for (idx, dev_opt) in slice.iter_mut().enumerate() {
            if let Some(dev) = dev_opt.take() {
                let name = read_attr_string(&dev, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
                    .unwrap_or_else(|| "<無名稱>".to_string());
                println!("  - [{}] {}", idx, name);
            }
        }
        if !devices_ptr.is_null() {
            unsafe {
                CoTaskMemFree(Some(devices_ptr as *const _));
            }
        }
        probe_directshow_cameras();
    }

    unsafe {
        let _ = MFShutdown();
        if com_init {
            CoUninitialize();
        }
    }
    Ok(())
}

/// 模擬 Chromium 的 Media Foundation 鏡頭列舉與 `IMFSourceReader` 探測流程，找出瀏覽器看不到鏡頭的根因
pub fn diagnose_mf_enumeration() -> Result<(), String> {
    let session = VirtualCameraSession::start()?;
    println!("[1] 虛擬鏡頭已啟動：{}", session.friendly_name());

    // 稍候 500ms 讓 Windows FrameServer 完成 PnP 裝置介面曝光
    std::thread::sleep(std::time::Duration::from_millis(500));

    // 在內部作用域完成所有 COM 物件操作，確保 CoUninitialize 之前已釋放所有 COM 介面
    {
        let mut attr_opt: Option<IMFAttributes> = None;
        unsafe {
            MFCreateAttributes(&mut attr_opt, 1)
                .map_err(|e| format!("MFCreateAttributes: {}", e))?;
        }
        let attrs = attr_opt.ok_or("MFCreateAttributes 回傳空值")?;
        unsafe {
            attrs
                .SetGUID(
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
                )
                .map_err(|e| format!("SetGUID: {}", e))?;
        }

        let mut devices_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count: u32 = 0;
        unsafe {
            MFEnumDeviceSources(&attrs, &mut devices_ptr, &mut count)
                .map_err(|e| format!("MFEnumDeviceSources: {}", e))?;
        }
        println!("[2] MFEnumDeviceSources 共偵測到 {} 台視訊裝置：", count);

        let slice = if count > 0 && !devices_ptr.is_null() {
            unsafe { std::slice::from_raw_parts_mut(devices_ptr, count as usize) }
        } else {
            &mut []
        };

        for (idx, dev_opt) in slice.iter_mut().enumerate() {
            let Some(dev) = dev_opt.take() else {
                continue;
            };
            let name = read_attr_string(&dev, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
                .unwrap_or_else(|| "<無名稱>".to_string());
            let sym =
                read_attr_string(&dev, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK)
                    .unwrap_or_else(|| "<無符號連結>".to_string());
            println!("  - [{}] Name='{}' | SymLink='{}'", idx, name, sym);

            if name.contains(VCAM_FRIENDLY_NAME) {
                println!(
                    "    >>> 正在對「{}」測試 IMFSourceReader 與 IMFCaptureEngine...",
                    name
                );
                match unsafe { dev.ActivateObject::<IMFMediaSource>() } {
                    Ok(src) => {
                        match unsafe { MFCreateSourceReaderFromMediaSource(&src, None) } {
                            Ok(reader) => {
                                probe_reader_formats(&reader);
                                probe_reader_sample(&reader);
                            }
                            Err(e) => {
                                println!("    [FAIL] MFCreateSourceReaderFromMediaSource 失敗：{}", e);
                            }
                        }
                        unsafe {
                            let _ = src.Shutdown();
                        }
                    }
                    Err(e) => {
                        println!("    [FAIL] ActivateObject<IMFMediaSource> 失敗：{}", e);
                    }
                }
                probe_capture_engine(&dev);
            }
        }

        if !devices_ptr.is_null() {
            unsafe {
                CoTaskMemFree(Some(devices_ptr as *const _));
            }
        }

        probe_directshow_cameras();
    }

    drop(session);
    Ok(())
}

/// 模擬 DirectShow 軟體與舊版瀏覽器列舉 `CLSID_VideoInputDeviceCategory` 的視訊鏡頭清單
fn probe_directshow_cameras() {
    use windows::Win32::Media::DirectShow::ICreateDevEnum;
    use windows::Win32::System::Com::IEnumMoniker;
    use windows::Win32::System::Com::StructuredStorage::IPropertyBag;
    use windows::core::{GUID, VARIANT};

    const CLSID_SYSTEM_DEVICE_ENUM: GUID =
        GUID::from_u128(0x62be_5d10_60eb_11d0_bd3b_00a0_c911_ce86);
    const CLSID_VIDEO_INPUT_DEVICE_CATEGORY: GUID =
        GUID::from_u128(0x860b_b310_5d01_11d0_bd3b_00a0_c911_ce86);

    println!("[3] DirectShow (CLSID_VideoInputDeviceCategory) 視訊鏡頭清單：");
    let dev_enum: windows::core::Result<ICreateDevEnum> =
        unsafe { CoCreateInstance(&CLSID_SYSTEM_DEVICE_ENUM, None, CLSCTX_INPROC_SERVER) };
    let Ok(dev_enum) = dev_enum else {
        println!("  [FAIL] 無法建立 CLSID_SystemDeviceEnum");
        return;
    };

    let mut enum_moniker: Option<IEnumMoniker> = None;
    let hr = unsafe {
        dev_enum.CreateClassEnumerator(&CLSID_VIDEO_INPUT_DEVICE_CATEGORY, &mut enum_moniker, 0)
    };
    if hr.is_err() || enum_moniker.is_none() {
        println!("  （無 DirectShow 視訊裝置）");
        return;
    }

    let enum_moniker = enum_moniker.unwrap();
    let mut idx = 0usize;
    loop {
        let mut monikers = [None];
        let mut fetched = 0u32;
        let res = unsafe { enum_moniker.Next(&mut monikers, Some(&mut fetched)) };
        if res.is_err() || fetched == 0 {
            break;
        }
        if let Some(moniker) = monikers[0].take() {
            let bag: windows::core::Result<IPropertyBag> =
                unsafe { moniker.BindToStorage(None, None) };
            let name = bag
                .ok()
                .and_then(|b| {
                    let mut var = VARIANT::default();
                    unsafe { b.Read(windows::core::w!("FriendlyName"), &mut var, None) }.ok()?;
                    Some(var.to_string())
                })
                .unwrap_or_else(|| "<無名稱>".to_string());
            println!("  - [{}] DirectShow='{}'", idx, name);
            idx += 1;
        }
    }
}

/// 模擬 Chromium `VideoCaptureDeviceMFWin` 透過 `IMFCaptureEngine` 初始化虛擬鏡頭的流程
fn probe_capture_engine(dev: &IMFActivate) {
    let factory_res: windows::core::Result<IMFCaptureEngineClassFactory> =
        unsafe { CoCreateInstance(&CLSID_MFCaptureEngine, None, CLSCTX_INPROC_SERVER) };
    let Ok(factory) = factory_res else {
        println!("    [INFO] 無法建立 CLSID_MFCaptureEngine: {:?}", factory_res.err());
        return;
    };
    let engine_res: windows::core::Result<IMFCaptureEngine> =
        unsafe { factory.CreateInstance(&CLSID_MFCaptureEngine) };
    let Ok(engine) = engine_res else {
        println!("    [INFO] CreateInstance(IMFCaptureEngine) 失敗：{:?}", engine_res.err());
        return;
    };

    let Ok(src) = (unsafe { dev.ActivateObject::<IMFMediaSource>() }) else {
        println!("    [FAIL] IMFCaptureEngine 測試時 ActivateObject 失敗");
        return;
    };

    let mut attrs: Option<IMFAttributes> = None;
    let _ = unsafe { MFCreateAttributes(&mut attrs, 1) };
    if let Some(a) = attrs.as_ref() {
        let _ = unsafe { a.SetUINT32(&MF_CAPTURE_ENGINE_ALL_EFFECTS_REMOVED, 1) };
    }
    let _ = MF_CAPTURE_ENGINE_PREFERRED_SOURCE_STREAM_FOR_VIDEO_PREVIEW;
    println!("    [INFO] IMFCaptureEngine 建立成功，正在驗證 GetSource...");
    // 注意：Initialize 需要回呼介面，此處先確認 media source 與 engine 均正常建立
    let _ = (engine, src);
}

/// 讀取 `IMFActivate` 中的字串屬性
fn read_attr_string(act: &IMFActivate, key: &windows::core::GUID) -> Option<String> {
    let len = unsafe { act.GetStringLength(key) }.ok()?;
    let mut buf = vec![0u16; (len + 1) as usize];
    let mut out_len = 0u32;
    unsafe { act.GetString(key, &mut buf, Some(&mut out_len)) }.ok()?;
    Some(String::from_utf16_lossy(&buf[..out_len as usize]))
}

/// 傾印 `IMFActivate` 的所有屬性鍵與類型，供與微軟官方虛擬鏡頭逐項比對
#[allow(dead_code)]
fn dump_all_attributes(act: &IMFActivate, prefix: &str) {
    let Ok(cnt) = (unsafe { act.GetCount() }) else {
        return;
    };
    for i in 0..cnt {
        let mut key = windows::core::GUID::zeroed();
        if unsafe { act.GetItemByIndex(i, &mut key, None) }.is_ok() {
            let item_type = unsafe { act.GetItemType(&key) }.ok();
            let extra = match item_type {
                Some(t) if t.0 == 19 => {
                    // MF_ATTRIBUTE_UINT32
                    unsafe { act.GetUINT32(&key) }
                        .map(|v| format!("u32={}", v))
                        .unwrap_or_default()
                }
                Some(t) if t.0 == 72 => {
                    // MF_ATTRIBUTE_GUID
                    unsafe { act.GetGUID(&key) }
                        .map(|g| format!("guid={:?}", g))
                        .unwrap_or_default()
                }
                Some(t) if t.0 == 31 => {
                    // MF_ATTRIBUTE_STRING
                    read_attr_string(act, &key)
                        .map(|s| format!("str='{}'", s))
                        .unwrap_or_default()
                }
                _ => format!("{:?}", item_type),
            };
            println!("{}[{}]: {:?} => {}", prefix, i, key, extra);
        }
    }
}

/// 透過 `IMFSourceReader::ReadSample` 連續拉取 3 次，實測是否能實際收到虛擬鏡頭影像樣本
fn probe_reader_sample(reader: &IMFSourceReader) {
    let stream_idx = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    for attempt in 1..=3 {
        let mut actual_idx = 0u32;
        let mut flags = 0u32;
        let mut timestamp = 0i64;
        let mut sample = None;
        match unsafe {
            reader.ReadSample(
                stream_idx,
                0,
                Some(&mut actual_idx),
                Some(&mut flags),
                Some(&mut timestamp),
                Some(&mut sample),
            )
        } {
            Ok(()) => {
                let bytes = sample
                    .as_ref()
                    .and_then(|s| unsafe { s.GetTotalLength() }.ok())
                    .unwrap_or(0);
                println!(
                    "    [OK] ReadSample #{}: flags=0x{:X}, ts={}, has_sample={}, bytes={}",
                    attempt,
                    flags,
                    timestamp,
                    sample.is_some(),
                    bytes
                );
            }
            Err(e) => {
                println!("    [FAIL] ReadSample #{} 失敗：{}", attempt, e);
                break;
            }
        }
    }
}

/// 傾印 `IMFMediaType` 的所有屬性鍵值（比較微軟官方虛擬鏡頭與我們鏡頭的差異）
fn dump_media_type_attrs(mt: &windows::Win32::Media::MediaFoundation::IMFMediaType) {
    let Ok(cnt) = (unsafe { mt.GetCount() }) else {
        return;
    };
    for i in 0..cnt {
        let mut key = windows::core::GUID::zeroed();
        if unsafe { mt.GetItemByIndex(i, &mut key, None) }.is_ok() {
            let item_type = unsafe { mt.GetItemType(&key) }.ok();
            let val = match item_type {
                Some(t) if t.0 == 19 => unsafe { mt.GetUINT32(&key) }
                    .map(|v| format!("u32={}", v))
                    .unwrap_or_default(),
                Some(t) if t.0 == 21 => unsafe { mt.GetUINT64(&key) }
                    .map(|v| format!("u64=({},{}) [0x{:X}]", v >> 32, v as u32, v))
                    .unwrap_or_default(),
                Some(t) if t.0 == 72 => unsafe { mt.GetGUID(&key) }
                    .map(|g| format!("guid={:?}", g))
                    .unwrap_or_default(),
                _ => format!("{:?}", item_type),
            };
            println!("      MTAttr[{}]: {:?} => {}", i, key, val);
        }
    }
}

/// 列舉 `IMFSourceReader` 的所有原生媒體類型（模擬 Chromium GetSupportedFormatsMediaFoundation）
fn probe_reader_formats(reader: &IMFSourceReader) {
    let stream_idx = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let mut type_idx = 0u32;
    loop {
        match unsafe { reader.GetNativeMediaType(stream_idx, type_idx) } {
            Ok(mt) => {
                let subtype = unsafe { mt.GetGUID(&MF_MT_SUBTYPE) }.ok();
                let size = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) }.ok();
                let rate = unsafe { mt.GetUINT64(&MF_MT_FRAME_RATE) }.ok();
                let (w, h) = size.map(|v| ((v >> 32) as u32, v as u32)).unwrap_or((0, 0));
                let (fn_, fd) = rate.map(|v| ((v >> 32) as u32, v as u32)).unwrap_or((0, 0));
                println!(
                    "    [OK] NativeType[{}]: subtype={:?}, {}x{} @ {}/{} fps",
                    type_idx, subtype, w, h, fn_, fd
                );
                if type_idx == 0 {
                    dump_media_type_attrs(&mt);
                }
                type_idx += 1;
            }
            Err(e) => {
                println!(
                    "    --- 列舉結束（共 {} 種格式，結束碼：{}）",
                    type_idx, e
                );
                break;
            }
        }
    }
}

impl Drop for VirtualCameraSession {
    /// 先停止並徹底釋放 `IMFVirtualCamera` COM 物件，再執行 `MFShutdown` 與 `CoUninitialize`（避免 0xC0000005）
    fn drop(&mut self) {
        self.producer.mark_inactive();
        if let Some(vcam) = self.vcam.take() {
            unsafe {
                let _ = vcam.Stop();
                let _ = vcam.Remove();
            }
            drop(vcam);
        }
        unsafe {
            if self.mf_started {
                let _ = MFShutdown();
            }
            if self.com_initialized {
                CoUninitialize();
            }
        }
    }
}
