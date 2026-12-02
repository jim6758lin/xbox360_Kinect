//! 通用 Windows 攝影機擷取模組（Media Foundation `IMFSourceReader`）
//!
//! 讓本專案在沒有 Xbox 360 Kinect 的一般電腦上，也能列舉並開啟任何內建或 USB
//! Webcam（自動排除本程式虛擬出的 `Kinect 360 Studio Cam` 避免畫面無限迴圈），
//! 並透過 `MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING` 自動解碼為 640x480 RGBA8 影格。

use kinect_vcam_ipc::{VCAM_FRIENDLY_NAME, VCAM_HEIGHT, VCAM_WIDTH};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, IMFMediaSource, IMFSourceReader,
    MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE,
    MF_MT_SUBTYPE, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
    MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_VERSION,
    MFCreateAttributes, MFCreateMediaType, MFCreateSourceReaderFromMediaSource, MFEnumDeviceSources,
    MFMediaType_Video, MFSTARTUP_LITE, MFShutdown, MFStartup, MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};

/// 系統偵測到的一般攝影機裝置資訊
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebcamDeviceInfo {
    pub friendly_name: String,
    pub symbolic_link: String,
}

/// 讀取 `IMFActivate` 的字串屬性
fn read_activate_string(act: &IMFActivate, key: &windows::core::GUID) -> Option<String> {
    let len = unsafe { act.GetStringLength(key) }.ok()?;
    let mut buf = vec![0u16; (len + 1) as usize];
    let mut out_len = 0u32;
    unsafe { act.GetString(key, &mut buf, Some(&mut out_len)) }.ok()?;
    Some(String::from_utf16_lossy(&buf[..out_len as usize]))
}

/// 列舉系統上所有可用的實體／外部攝影機（自動排除本專案的虛擬鏡頭）
pub fn list_system_webcams() -> Result<Vec<WebcamDeviceInfo>, String> {
    let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let com_init = com_hr.is_ok();
    unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_LITE).map_err(|e| format!("MFStartup 失敗：{}", e))?;
    }

    let result = (|| {
        let mut attr_opt: Option<IMFAttributes> = None;
        unsafe {
            MFCreateAttributes(&mut attr_opt, 1)
                .map_err(|e| format!("MFCreateAttributes 失敗：{}", e))?;
        }
        let attrs = attr_opt.ok_or("MFCreateAttributes 回傳空值")?;
        unsafe {
            attrs
                .SetGUID(
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
                )
                .map_err(|e| format!("SetGUID 失敗：{}", e))?;
        }

        let mut devices_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count: u32 = 0;
        unsafe {
            MFEnumDeviceSources(&attrs, &mut devices_ptr, &mut count)
                .map_err(|e| format!("MFEnumDeviceSources 失敗：{}", e))?;
        }

        let mut list = Vec::new();
        if count > 0 && !devices_ptr.is_null() {
            let slice = unsafe { std::slice::from_raw_parts_mut(devices_ptr, count as usize) };
            for dev_opt in slice.iter_mut() {
                if let Some(dev) = dev_opt.take() {
                    let name = read_activate_string(&dev, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
                        .unwrap_or_else(|| "未知攝影機".to_string());
                    let sym = read_activate_string(
                        &dev,
                        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                    )
                    .unwrap_or_default();

                    // 排除自己虛擬出來的鏡頭，避免選到自己造成畫面無限鏡射迴圈
                    if name.contains(VCAM_FRIENDLY_NAME) {
                        continue;
                    }
                    if !sym.is_empty() {
                        list.push(WebcamDeviceInfo {
                            friendly_name: name,
                            symbolic_link: sym,
                        });
                    }
                }
            }
        }

        if !devices_ptr.is_null() {
            unsafe {
                CoTaskMemFree(Some(devices_ptr as *const _));
            }
        }
        Ok(list)
    })();

    unsafe {
        let _ = MFShutdown();
        if com_init {
            CoUninitialize();
        }
    }
    result
}

/// 封裝透過 Media Foundation `IMFSourceReader` 開啟的標準攝影機串流
pub struct StandardWebcam {
    source: Option<IMFMediaSource>,
    reader: Option<IMFSourceReader>,
    src_width: usize,
    src_height: usize,
    mf_started: bool,
    com_initialized: bool,
}

impl StandardWebcam {
    /// 依據符號連結開啟指定的標準攝影機，並協商為 RGB32 輸出（優先接近 640x480）
    pub fn open(symbolic_link: &str) -> Result<Self, String> {
        let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com_initialized = com_hr.is_ok();
        if let Err(e) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) } {
            if com_initialized {
                unsafe {
                    CoUninitialize();
                }
            }
            return Err(format!("MFStartup 失敗：{}", e));
        }

        let open_res = (|| -> Result<(IMFMediaSource, IMFSourceReader, usize, usize), String> {
            let mut attr_opt: Option<IMFAttributes> = None;
            unsafe {
                MFCreateAttributes(&mut attr_opt, 1)
                    .map_err(|e| format!("MFCreateAttributes 失敗：{}", e))?;
            }
            let attrs = attr_opt.ok_or("MFCreateAttributes 回傳空值")?;
            unsafe {
                attrs
                    .SetGUID(
                        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
                    )
                    .map_err(|e| format!("SetGUID 失敗：{}", e))?;
            }

            let mut devices_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count: u32 = 0;
            unsafe {
                MFEnumDeviceSources(&attrs, &mut devices_ptr, &mut count)
                    .map_err(|e| format!("MFEnumDeviceSources 失敗：{}", e))?;
            }

            let mut target_activate: Option<IMFActivate> = None;
            if count > 0 && !devices_ptr.is_null() {
                let slice = unsafe { std::slice::from_raw_parts_mut(devices_ptr, count as usize) };
                for dev_opt in slice.iter_mut() {
                    if let Some(dev) = dev_opt.take() {
                        let sym = read_activate_string(
                            &dev,
                            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                        )
                        .unwrap_or_default();
                        if sym == symbolic_link {
                            target_activate = Some(dev);
                            break;
                        }
                    }
                }
            }
            if !devices_ptr.is_null() {
                unsafe {
                    CoTaskMemFree(Some(devices_ptr as *const _));
                }
            }

            let activate = target_activate
                .ok_or_else(|| "找不到指定的攝影機裝置（可能已拔除）".to_string())?;
            let source: IMFMediaSource = unsafe { activate.ActivateObject::<IMFMediaSource>() }
                .map_err(|e| format!("無法啟動攝影機：{}", e))?;

            // 啟用 Media Foundation 內建視訊處理器，自動將 YUY2 / NV12 / MJPG 轉成 RGB32
            let mut reader_attrs_opt: Option<IMFAttributes> = None;
            unsafe {
                MFCreateAttributes(&mut reader_attrs_opt, 2)
                    .map_err(|e| format!("MFCreateAttributes 失敗：{}", e))?;
            }
            if let Some(ra) = reader_attrs_opt.as_ref() {
                let _ = unsafe { ra.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1) };
                let _ = unsafe { ra.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1) };
            }

            let reader = unsafe {
                MFCreateSourceReaderFromMediaSource(&source, reader_attrs_opt.as_ref())
            }
            .map_err(|e| format!("建立 IMFSourceReader 失敗：{}", e))?;

            let stream_idx = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

            // 先設定輸出格式為 RGB32，並嘗試選擇 640x480 或最接近的解析度
            let desired_mt = unsafe { MFCreateMediaType() }
                .map_err(|e| format!("MFCreateMediaType 失敗：{}", e))?;
            unsafe {
                desired_mt
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                    .map_err(|e| format!("SetGUID MajorType: {}", e))?;
                desired_mt
                    .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
                    .map_err(|e| format!("SetGUID Subtype: {}", e))?;
                let _ = desired_mt.SetUINT64(
                    &MF_MT_FRAME_SIZE,
                    ((VCAM_WIDTH as u64) << 32) | (VCAM_HEIGHT as u64),
                );
            }

            // 若攝影機不支援強制 640x480 縮放，退回僅指定 RGB32 讓其使用預設解析度，再由我們縮放至 640x480
            if unsafe { reader.SetCurrentMediaType(stream_idx, None, &desired_mt) }.is_err() {
                let fallback_mt = unsafe { MFCreateMediaType() }
                    .map_err(|e| format!("MFCreateMediaType 失敗：{}", e))?;
                unsafe {
                    fallback_mt
                        .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                        .map_err(|e| format!("SetGUID: {}", e))?;
                    fallback_mt
                        .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
                        .map_err(|e| format!("SetGUID: {}", e))?;
                    reader
                        .SetCurrentMediaType(stream_idx, None, &fallback_mt)
                        .map_err(|e| format!("攝影機不支援 RGB32 轉換：{}", e))?;
                }
            }

            let actual_mt = unsafe { reader.GetCurrentMediaType(stream_idx) }
                .map_err(|e| format!("取得實際媒體格式失敗：{}", e))?;
            let packed_size = unsafe { actual_mt.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(0);
            let w = ((packed_size >> 32) as usize).max(1);
            let h = ((packed_size as u32) as usize).max(1);

            Ok((source, reader, w, h))
        })();

        match open_res {
            Ok((source, reader, src_width, src_height)) => Ok(Self {
                source: Some(source),
                reader: Some(reader),
                src_width,
                src_height,
                mf_started: true,
                com_initialized,
            }),
            Err(e) => {
                unsafe {
                    let _ = MFShutdown();
                    if com_initialized {
                        CoUninitialize();
                    }
                }
                Err(e)
            }
        }
    }

    /// 讀取下一張攝影機影像，並轉換縮放為固定 640x480 RGBA8 寫入 `out_rgba`
    pub fn read_frame_rgba(
        &mut self,
        mirror_horizontal: bool,
        out_rgba: &mut Vec<u8>,
    ) -> Result<bool, String> {
        let Some(reader) = self.reader.as_ref() else {
            return Err("攝影機串流已關閉".to_string());
        };

        let stream_idx = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        let mut flags = 0u32;
        let mut sample_opt = None;

        unsafe {
            reader.ReadSample(
                stream_idx,
                0,
                None,
                Some(&mut flags),
                None,
                Some(&mut sample_opt),
            )
        }
        .map_err(|e| format!("讀取攝影機影格失敗：{}", e))?;

        let Some(sample) = sample_opt else {
            return Ok(false);
        };

        let buffer = unsafe { sample.ConvertToContiguousBuffer() }
            .map_err(|e| format!("ConvertToContiguousBuffer 失敗：{}", e))?;

        let mut raw_ptr: *mut u8 = std::ptr::null_mut();
        let mut cur_len: u32 = 0;
        unsafe {
            buffer
                .Lock(&mut raw_ptr, None, Some(&mut cur_len))
                .map_err(|e| format!("Lock 緩衝區失敗：{}", e))?;
        }

        let expected_src = self.src_width * self.src_height * 4;
        let result = if !raw_ptr.is_null() && (cur_len as usize) >= expected_src {
            let src = unsafe { std::slice::from_raw_parts(raw_ptr, cur_len as usize) };
            blit_bgrx_to_rgba_640x480(
                src,
                self.src_width,
                self.src_height,
                mirror_horizontal,
                out_rgba,
            );
            Ok(true)
        } else {
            Ok(false)
        };

        unsafe {
            let _ = buffer.Unlock();
        }
        result
    }
}

impl Drop for StandardWebcam {
    /// 先釋放 `IMFSourceReader` 與 `IMFMediaSource`，再關閉 Media Foundation 與 COM
    fn drop(&mut self) {
        self.reader = None;
        if let Some(src) = self.source.take() {
            unsafe {
                let _ = src.Shutdown();
            }
            drop(src);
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

/// 將任意解析度的 BGRX 影格（最近鄰快速縮放／直接拷貝）轉為 640x480 RGBA8
fn blit_bgrx_to_rgba_640x480(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    mirror_horizontal: bool,
    out_rgba: &mut Vec<u8>,
) {
    out_rgba.resize(VCAM_WIDTH * VCAM_HEIGHT * 4, 255);
    for dy in 0..VCAM_HEIGHT {
        let sy = (dy * src_h) / VCAM_HEIGHT;
        let src_row = &src[sy * src_w * 4..(sy + 1) * src_w * 4];
        let dst_row = &mut out_rgba[dy * VCAM_WIDTH * 4..(dy + 1) * VCAM_WIDTH * 4];

        for dx in 0..VCAM_WIDTH {
            let mapped_x = if mirror_horizontal {
                VCAM_WIDTH - 1 - dx
            } else {
                dx
            };
            let sx = (mapped_x * src_w) / VCAM_WIDTH;
            let s = sx * 4;
            let d = dx * 4;
            dst_row[d] = src_row[s + 2];     // R
            dst_row[d + 1] = src_row[s + 1]; // G
            dst_row[d + 2] = src_row[s];     // B
            dst_row[d + 3] = 255;            // A
        }
    }
}
