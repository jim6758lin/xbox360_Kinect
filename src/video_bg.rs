//! Windows Media Foundation 原生 MP4 / 影片動態背景解碼器
//!
//! 透過系統內建 `IMFSourceReader` 解碼 MP4 / H.264 / WMV / MOV / AVI 影片為 640×480 RGBA8 影格，
//! 支援自動循環播放，無需額外安裝 FFmpeg 或外部解碼器。

use kinect_vcam_ipc::{VCAM_HEIGHT, VCAM_WIDTH};
use std::path::Path;
use std::time::{Duration, Instant};
use windows::Win32::Media::MediaFoundation::{
    IMFSourceReader, MF_API_VERSION, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE,
    MF_MT_SUBTYPE, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READERF_ENDOFSTREAM, MFCreateAttributes, MFCreateMediaType,
    MFCreateSourceReaderFromURL, MFMediaType_Video, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup,
    MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::core::{GUID, PCWSTR, PROPVARIANT};

const FIRST_VIDEO_STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

/// 判斷副檔名是否為支援的影片格式
pub fn is_video_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "mp4" | "m4v" | "mov" | "wmv" | "avi" | "mkv"
            )
        })
        .unwrap_or(false)
}

/// 動態影片背景播放器（自動循環並縮放至 640×480 RGBA8）
pub struct VideoBackgroundPlayer {
    reader: IMFSourceReader,
    src_w: usize,
    src_h: usize,
    stride: i32,
    frame_interval: Duration,
    last_advance: Instant,
    mf_started: bool,
}

impl VideoBackgroundPlayer {
    /// 開啟指定影片檔案並解碼第一幀至 `first_frame_rgba`
    pub fn open(path: &Path, first_frame_rgba: &mut Vec<u8>) -> Result<Self, String> {
        if !path.exists() {
            return Err(format!("找不到影片檔案：{}", path.display()));
        }

        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_API_VERSION, MFSTARTUP_NOSOCKET)
                .map_err(|e| format!("Media Foundation 初始化失敗：{}", e))?;
        }

        let init_res = (|| -> Result<Self, String> {
            let mut attrs = None;
            unsafe { MFCreateAttributes(&mut attrs, 1) }
                .map_err(|e| format!("建立 Media Foundation 屬性失敗：{}", e))?;
            let attrs = attrs.ok_or_else(|| "無法取得 IMFAttributes".to_string())?;
            unsafe { attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1) }
                .map_err(|e| format!("設定視訊處理屬性失敗：{}", e))?;

            let wide_path: Vec<u16> = path
                .to_string_lossy()
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();

            let reader = unsafe { MFCreateSourceReaderFromURL(PCWSTR(wide_path.as_ptr()), &attrs) }
                .map_err(|e| format!("無法開啟影片檔案 {}：{}", path.display(), e))?;

            let out_type = unsafe { MFCreateMediaType() }
                .map_err(|e| format!("建立輸出媒體格式失敗：{}", e))?;
            unsafe {
                out_type
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                    .map_err(|e| format!("設定主媒體類型失敗：{}", e))?;
                out_type
                    .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
                    .map_err(|e| format!("設定 RGB32 輸出格式失敗：{}", e))?;
                reader
                    .SetCurrentMediaType(FIRST_VIDEO_STREAM, None, &out_type)
                    .map_err(|e| format!("設定影片解碼輸出為 RGB32 失敗：{}", e))?;
            }

            let cur_type = unsafe { reader.GetCurrentMediaType(FIRST_VIDEO_STREAM) }
                .map_err(|e| format!("讀取實際視訊格式失敗：{}", e))?;
            let frame_size = unsafe { cur_type.GetUINT64(&MF_MT_FRAME_SIZE) }
                .map_err(|e| format!("讀取影片解析度失敗：{}", e))?;
            let src_w = ((frame_size >> 32) as usize).max(1);
            let src_h = ((frame_size & 0xFFFF_FFFF) as usize).max(1);
            let stride = unsafe { cur_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
                .map(|v| v as i32)
                .unwrap_or((src_w * 4) as i32);

            Ok(Self {
                reader,
                src_w,
                src_h,
                stride,
                frame_interval: Duration::from_millis(33),
                last_advance: Instant::now() - Duration::from_secs(1),
                mf_started: true,
            })
        })();

        let mut player = match init_res {
            Ok(p) => p,
            Err(e) => {
                unsafe {
                    let _ = MFShutdown();
                }
                return Err(e);
            }
        };

        first_frame_rgba.resize(VCAM_WIDTH * VCAM_HEIGHT * 4, 255);
        if !player.read_next_scaled(first_frame_rgba) {
            return Err(format!("無法從影片 {} 讀取任何畫面", path.display()));
        }
        player.last_advance = Instant::now();
        Ok(player)
    }

    /// 依播放節奏（~30 FPS）推進下一幀；若尚未達換幀時間則保留目前畫面
    pub fn advance_if_due(&mut self, out_rgba: &mut [u8]) {
        if out_rgba.len() != VCAM_WIDTH * VCAM_HEIGHT * 4 {
            return;
        }
        if self.last_advance.elapsed() < self.frame_interval {
            return;
        }
        self.last_advance = Instant::now();
        let _ = self.read_next_scaled(out_rgba);
    }

    /// 讀取下一個視訊影格並縮放轉為 640×480 RGBA8；遇片尾自動跳回開頭循環播放
    fn read_next_scaled(&mut self, out_rgba: &mut [u8]) -> bool {
        for attempt in 0..4 {
            let mut flags = 0u32;
            let mut sample = None;
            let hr = unsafe {
                self.reader.ReadSample(
                    FIRST_VIDEO_STREAM,
                    0,
                    None,
                    Some(&mut flags),
                    None,
                    Some(&mut sample),
                )
            };
            if hr.is_err() {
                return false;
            }

            if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
                // 播畢後重設時間位置至 0，達成無縫循環播放
                let zero_pos = PROPVARIANT::from(0i64);
                let _ = unsafe { self.reader.SetCurrentPosition(&GUID::zeroed(), &zero_pos) };
                if attempt == 3 {
                    return false;
                }
                continue;
            }

            let Some(sample) = sample else {
                continue;
            };
            let Ok(buffer) = (unsafe { sample.ConvertToContiguousBuffer() }) else {
                continue;
            };

            let mut ptr = std::ptr::null_mut();
            let mut max_len = 0u32;
            let mut cur_len = 0u32;
            if unsafe { buffer.Lock(&mut ptr, Some(&mut max_len), Some(&mut cur_len)) }.is_err() {
                return false;
            }

            let ok = if !ptr.is_null() && cur_len > 0 {
                let bytes = unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) };
                self.scale_bgra_to_rgba(bytes, out_rgba);
                true
            } else {
                false
            };

            let _ = unsafe { buffer.Unlock() };
            return ok;
        }
        false
    }

    /// 將來源 RGB32 (BGRA) 緩衝區依長寬比填滿縮放並轉換為 640×480 RGBA8
    fn scale_bgra_to_rgba(&self, src: &[u8], dst: &mut [u8]) {
        let abs_stride = self.stride.unsigned_abs() as usize;
        let row_bytes = abs_stride.max(self.src_w * 4);
        let bottom_up = self.stride < 0;

        // 依 Cover / Fill 模式維持長寬比置中裁切縮放
        let scale_x = VCAM_WIDTH as f32 / self.src_w as f32;
        let scale_y = VCAM_HEIGHT as f32 / self.src_h as f32;
        let scale = scale_x.max(scale_y);
        let crop_w = (VCAM_WIDTH as f32 / scale).min(self.src_w as f32);
        let crop_h = (VCAM_HEIGHT as f32 / scale).min(self.src_h as f32);
        let off_x = (self.src_w as f32 - crop_w) * 0.5;
        let off_y = (self.src_h as f32 - crop_h) * 0.5;

        for y in 0..VCAM_HEIGHT {
            let sy = ((off_y + (y as f32 + 0.5) * crop_h / VCAM_HEIGHT as f32) as usize)
                .min(self.src_h - 1);
            let actual_sy = if bottom_up { self.src_h - 1 - sy } else { sy };
            let src_row_off = actual_sy * row_bytes;
            if src_row_off + self.src_w * 4 > src.len() {
                continue;
            }
            for x in 0..VCAM_WIDTH {
                let sx = ((off_x + (x as f32 + 0.5) * crop_w / VCAM_WIDTH as f32) as usize)
                    .min(self.src_w - 1);
                let sp = src_row_off + sx * 4;
                let dp = (y * VCAM_WIDTH + x) * 4;
                // RGB32 在記憶體中為 B, G, R, X
                dst[dp] = src[sp + 2];
                dst[dp + 1] = src[sp + 1];
                dst[dp + 2] = src[sp];
                dst[dp + 3] = 255;
            }
        }
    }
}

impl Drop for VideoBackgroundPlayer {
    fn drop(&mut self) {
        if self.mf_started {
            unsafe {
                let _ = MFShutdown();
            }
        }
    }
}
