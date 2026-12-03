//! Xbox 360 Kinect 虛擬鏡頭跨行程共享記憶體傳輸層（IPC）
//!
//! 透過固定路徑的記憶體映射檔案（`C:\ProgramData\Kinect360Studio\frame_ring.bin`）
//! 在 Session 1 的一般權限 GUI（生產者）與 Session 0 的 `LocalService` FrameServer
//! 虛擬鏡頭 COM DLL（消費者）之間進行無鎖雙緩衝 640x480 RGBA8 影格傳遞，
//! 並提供高效能 RGBA8 → NV12 / BGRX 像素轉換函式。

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_ALWAYS,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS,
    MapViewOfFile, PAGE_READWRITE, UnmapViewOfFile,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::core::{GUID, PCWSTR};

/// 虛擬鏡頭 COM MediaSource 專屬 CLSID：`{7E4A91B2-5C38-4D1F-9A64-2B8D3E1C4F90}`
pub const CLSID_KINECT_VCAM_SOURCE: GUID =
    GUID::from_u128(0x7e4a_91b2_5c38_4d1f_9a64_2b8d_3e1c_4f90);

/// 虛擬鏡頭 COM CLSID 的註冊表標準字串形式
pub const CLSID_KINECT_VCAM_SOURCE_STR: &str = "{7E4A91B2-5C38-4D1F-9A64-2B8D3E1C4F90}";

/// 虛擬鏡頭在 Windows 11 系統與各視訊軟體中的顯示名稱
pub const VCAM_FRIENDLY_NAME: &str = "Kinect 360 Studio Cam";

/// DirectShow 虛擬鏡頭 Filter 專屬 CLSID：`{9A2C4E10-7B12-4A88-9F31-5D2E8C4A1B77}`
pub const CLSID_KINECT_DSHOW_SOURCE: GUID =
    GUID::from_u128(0x9a2c_4e10_7b12_4a88_9f31_5d2e8c4a1b77);

/// DirectShow 虛擬鏡頭 COM CLSID 的註冊表標準字串形式
pub const CLSID_KINECT_DSHOW_SOURCE_STR: &str = "{9A2C4E10-7B12-4A88-9F31-5D2E8C4A1B77}";

/// DirectShow 虛擬鏡頭在 Chrome／OBS／Zoom 等軟體中的顯示名稱
pub const DSHOW_FRIENDLY_NAME: &str = "Kinect 360 DirectShow Cam";

/// DirectShow COM DLL 診斷日誌路徑
pub const DSHOW_LOG_PATH: &str = r"C:\ProgramData\Kinect360Studio\dshow_source.log";

/// 跨 Session 共享資料夾路徑（於 `regsvr32` 時設定 Users 與 LocalService 皆可讀寫）
pub const SHARED_DIR_PATH: &str = r"C:\ProgramData\Kinect360Studio";

/// 跨 Session 記憶體映射檔案路徑
pub const SHARED_RING_PATH: &str = r"C:\ProgramData\Kinect360Studio\frame_ring.bin";

/// COM DLL 診斷日誌路徑（協助追蹤 FrameServer 載入與呼叫流程）
pub const VCAM_LOG_PATH: &str = r"C:\ProgramData\Kinect360Studio\vcam_source.log";

/// 虛擬鏡頭固定輸出寬度（像素）
pub const VCAM_WIDTH: usize = 640;

/// 虛擬鏡頭固定輸出高度（像素）
pub const VCAM_HEIGHT: usize = 480;

/// 虛擬鏡頭目標幀率（FPS）
pub const VCAM_FPS: u32 = 30;

/// 單張 RGBA8 影格位元組大小（640 * 480 * 4 = 1,228,800 bytes）
pub const RGBA_FRAME_BYTES: usize = VCAM_WIDTH * VCAM_HEIGHT * 4;

/// 單張 NV12 影格位元組大小（640 * 480 * 3 / 2 = 460,800 bytes）
pub const NV12_FRAME_BYTES: usize = VCAM_WIDTH * VCAM_HEIGHT * 3 / 2;

/// 共享記憶體標頭魔術數字（`"K360VCAM"`）
const RING_MAGIC: u64 = 0x4D41_4356_3036_334B;

/// 共享記憶體協議版本號
const RING_VERSION: u32 = 1;

/// 雙緩衝共享記憶體標頭（固定對齊 64 bytes）
#[repr(C, align(64))]
struct SharedRingHeader {
    magic: AtomicU64,
    version: AtomicU32,
    width: AtomicU32,
    height: AtomicU32,
    active_slot: AtomicU32,
    frame_seq: AtomicU64,
    last_write_qpc: AtomicU64,
    producer_alive: AtomicU32,
    _reserved: [u32; 5],
}

/// 完整雙緩衝共享記憶體配置（標頭 + 2 組 640x480 RGBA8 緩衝區）
#[repr(C)]
struct SharedRingLayout {
    header: SharedRingHeader,
    slots: [[u8; RGBA_FRAME_BYTES]; 2],
}

/// 取得系統高解析度計時器（QPC）目前滴答值
pub fn current_qpc() -> u64 {
    let mut counter: i64 = 0;
    unsafe {
        let _ = QueryPerformanceCounter(&mut counter);
    }
    counter.max(0) as u64
}

/// 取得系統高解析度計時器（QPC）每秒滴答頻率
pub fn qpc_frequency() -> u64 {
    let mut freq: i64 = 1;
    unsafe {
        let _ = QueryPerformanceFrequency(&mut freq);
    }
    freq.max(1) as u64
}

/// 將 Rust 字串轉為結尾含 0 的 Windows UTF-16 緩衝區
fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

/// 虛擬鏡頭影格「生產者」（由 GUI 持有，將加完特效的 RGBA8 畫面寫入雙緩衝區）
pub struct SharedFrameProducer {
    file_handle: HANDLE,
    mapping_handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}

unsafe impl Send for SharedFrameProducer {}

impl SharedFrameProducer {
    /// 開啟或建立共享記憶體映射檔案並初始化標頭
    pub fn open_or_create() -> Result<Self, String> {
        // 確保共享資料夾存在
        if !Path::new(SHARED_DIR_PATH).exists() {
            std::fs::create_dir_all(SHARED_DIR_PATH)
                .map_err(|e| format!("無法建立共享資料夾 {}：{}", SHARED_DIR_PATH, e))?;
        }

        let wide_path = to_wide_null(SHARED_RING_PATH);
        let total_size = std::mem::size_of::<SharedRingLayout>() as u32;

        // 開啟或建立共用影格檔案（允許跨行程同時讀寫）
        let file_handle = unsafe {
            CreateFileW(
                PCWSTR(wide_path.as_ptr()),
                0xC000_0000, // GENERIC_READ | GENERIC_WRITE
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_ALWAYS,
                FILE_ATTRIBUTE_NORMAL,
                HANDLE::default(),
            )
        }
        .map_err(|e| format!("無法開啟共享影格檔案 {}：{}", SHARED_RING_PATH, e))?;

        if file_handle == INVALID_HANDLE_VALUE {
            return Err(format!("開啟共享影格檔案失敗：{}", SHARED_RING_PATH));
        }

        // 建立對應檔案大小的記憶體映射物件（匿名名稱，靠同一檔案在系統快取層共享實體頁）
        let mapping_handle = match unsafe {
            CreateFileMappingW(file_handle, None, PAGE_READWRITE, 0, total_size, PCWSTR::null())
        } {
            Ok(h) => h,
            Err(e) => {
                unsafe {
                    let _ = CloseHandle(file_handle);
                }
                return Err(format!("建立記憶體映射失敗：{}", e));
            }
        };

        // 映射進本行程位址空間
        let view = unsafe {
            MapViewOfFile(
                mapping_handle,
                FILE_MAP_ALL_ACCESS,
                0,
                0,
                total_size as usize,
            )
        };
        if view.Value.is_null() {
            unsafe {
                let _ = CloseHandle(mapping_handle);
                let _ = CloseHandle(file_handle);
            }
            return Err("MapViewOfFile 映射失敗".to_string());
        }

        let producer = Self {
            file_handle,
            mapping_handle,
            view,
        };

        // 初始化共享標頭並標記生產者在線
        let ring = producer.ring();
        ring.header.version.store(RING_VERSION, Ordering::Relaxed);
        ring.header
            .width
            .store(VCAM_WIDTH as u32, Ordering::Relaxed);
        ring.header
            .height
            .store(VCAM_HEIGHT as u32, Ordering::Relaxed);
        ring.header.producer_alive.store(1, Ordering::Release);
        ring.header.magic.store(RING_MAGIC, Ordering::Release);

        Ok(producer)
    }

    /// 取得內部映射結構參考
    #[inline]
    fn ring(&self) -> &SharedRingLayout {
        unsafe { &*(self.view.Value as *const SharedRingLayout) }
    }

    /// 寫入一張新的 640x480 RGBA8 影格（寫入非使用中的背景槽位後以 Release 原子切換）
    pub fn write_rgba_frame(&self, rgba: &[u8]) {
        if rgba.len() != RGBA_FRAME_BYTES {
            return;
        }

        let ring = self.ring();
        let current_slot = ring.header.active_slot.load(Ordering::Acquire) & 1;
        let next_slot = 1 - current_slot;

        // 寫入背景緩衝區（不干擾消費者正在讀取的槽位）
        unsafe {
            let layout_mut = self.view.Value as *mut SharedRingLayout;
            let dst = (*layout_mut).slots[next_slot as usize].as_mut_ptr();
            ptr::copy_nonoverlapping(rgba.as_ptr(), dst, RGBA_FRAME_BYTES);
        }

        // 更新時間戳、切換有效槽位並遞增序號
        ring.header
            .last_write_qpc
            .store(current_qpc(), Ordering::Relaxed);
        ring.header.producer_alive.store(1, Ordering::Relaxed);
        ring.header.active_slot.store(next_slot, Ordering::Release);
        ring.header.frame_seq.fetch_add(1, Ordering::Release);
    }

    /// 標記生產者已停止推送畫面（讓消費者顯示待命畫面）
    pub fn mark_inactive(&self) {
        self.ring()
            .header
            .producer_alive
            .store(0, Ordering::Release);
    }
}

impl Drop for SharedFrameProducer {
    /// 釋放映射視圖與檔案控制代碼，並標記生產者離線
    fn drop(&mut self) {
        self.mark_inactive();
        unsafe {
            if !self.view.Value.is_null() {
                let _ = UnmapViewOfFile(self.view);
            }
            if !self.mapping_handle.is_invalid() {
                let _ = CloseHandle(self.mapping_handle);
            }
            if !self.file_handle.is_invalid() {
                let _ = CloseHandle(self.file_handle);
            }
        }
    }
}

/// 虛擬鏡頭影格「消費者」（由 FrameServer 內的 COM DLL 持有，負責唯讀取得最新影格）
pub struct SharedFrameConsumer {
    file_handle: HANDLE,
    mapping_handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}

unsafe impl Send for SharedFrameConsumer {}
unsafe impl Sync for SharedFrameConsumer {}

impl SharedFrameConsumer {
    /// 以唯讀模式開啟共享記憶體映射檔案（若檔案尚未建立則回傳 None）
    pub fn try_open() -> Option<Self> {
        let wide_path = to_wide_null(SHARED_RING_PATH);
        let total_size = std::mem::size_of::<SharedRingLayout>() as u32;

        // 嘗試開啟已存在的共享影格檔案（唯讀共享）
        let file_handle = unsafe {
            CreateFileW(
                PCWSTR(wide_path.as_ptr()),
                0x8000_0000, // GENERIC_READ
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_ALWAYS,
                FILE_ATTRIBUTE_NORMAL,
                HANDLE::default(),
            )
        }
        .ok()?;

        if file_handle == INVALID_HANDLE_VALUE {
            return None;
        }

        let mapping_handle = match unsafe {
            CreateFileMappingW(
                file_handle,
                None,
                windows::Win32::System::Memory::PAGE_READONLY,
                0,
                0,
                PCWSTR::null(),
            )
        } {
            Ok(h) => h,
            Err(_) => {
                unsafe {
                    let _ = CloseHandle(file_handle);
                }
                return None;
            }
        };

        let view = unsafe { MapViewOfFile(mapping_handle, FILE_MAP_READ, 0, 0, total_size as usize) };
        if view.Value.is_null() {
            unsafe {
                let _ = CloseHandle(mapping_handle);
                let _ = CloseHandle(file_handle);
            }
            return None;
        }

        Some(Self {
            file_handle,
            mapping_handle,
            view,
        })
    }

    /// 讀取最新一張 640x480 RGBA8 影格至 `out_rgba`
    ///
    /// 若生產者正在線且最近 2 秒內有更新影格則回傳 `Some(frame_seq)`，否則回傳 `None`（改用待命畫面）。
    pub fn read_latest_rgba(&self, out_rgba: &mut [u8]) -> Option<u64> {
        if out_rgba.len() != RGBA_FRAME_BYTES {
            return None;
        }

        let ring = unsafe { &*(self.view.Value as *const SharedRingLayout) };
        if ring.header.magic.load(Ordering::Acquire) != RING_MAGIC {
            return None;
        }
        if ring.header.producer_alive.load(Ordering::Acquire) == 0 {
            return None;
        }

        let seq = ring.header.frame_seq.load(Ordering::Acquire);
        if seq == 0 {
            return None;
        }

        // 若超過 2 秒未收到新畫面，視為生產者已停止，切換回待命測試圖
        let last_qpc = ring.header.last_write_qpc.load(Ordering::Relaxed);
        let now = current_qpc();
        let freq = qpc_frequency();
        if now.saturating_sub(last_qpc) > freq * 2 {
            return None;
        }

        let slot = (ring.header.active_slot.load(Ordering::Acquire) & 1) as usize;
        out_rgba.copy_from_slice(&ring.slots[slot]);
        Some(seq)
    }
}

impl Drop for SharedFrameConsumer {
    /// 釋放唯讀映射視圖與控制代碼
    fn drop(&mut self) {
        unsafe {
            if !self.view.Value.is_null() {
                let _ = UnmapViewOfFile(self.view);
            }
            if !self.mapping_handle.is_invalid() {
                let _ = CloseHandle(self.mapping_handle);
            }
            if !self.file_handle.is_invalid() {
                let _ = CloseHandle(self.file_handle);
            }
        }
    }
}

/// 將 640x480 RGBA8 影像高效轉換為 NV12（BT.601 有限範圍，Windows 11 FrameServer 最通用格式）
pub fn convert_rgba_to_nv12(rgba: &[u8], nv12: &mut [u8]) {
    debug_assert_eq!(rgba.len(), RGBA_FRAME_BYTES);
    debug_assert_eq!(nv12.len(), NV12_FRAME_BYTES);

    let y_plane_len = VCAM_WIDTH * VCAM_HEIGHT;
    let (y_plane, uv_plane) = nv12.split_at_mut(y_plane_len);

    // 逐列計算 Y 亮度平面
    for row in 0..VCAM_HEIGHT {
        let src_row = &rgba[row * VCAM_WIDTH * 4..(row + 1) * VCAM_WIDTH * 4];
        let y_row = &mut y_plane[row * VCAM_WIDTH..(row + 1) * VCAM_WIDTH];
        for col in 0..VCAM_WIDTH {
            let p = col * 4;
            let r = src_row[p] as i32;
            let g = src_row[p + 1] as i32;
            let b = src_row[p + 2] as i32;
            let y = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
            y_row[col] = y.clamp(16, 235) as u8;
        }
    }

    // 以 2x2 區塊取平均計算交錯 UV 色度平面
    for row_pair in 0..(VCAM_HEIGHT / 2) {
        let r0 = row_pair * 2;
        let r1 = r0 + 1;
        let src0 = &rgba[r0 * VCAM_WIDTH * 4..(r0 + 1) * VCAM_WIDTH * 4];
        let src1 = &rgba[r1 * VCAM_WIDTH * 4..(r1 + 1) * VCAM_WIDTH * 4];
        let uv_row = &mut uv_plane[row_pair * VCAM_WIDTH..(row_pair + 1) * VCAM_WIDTH];

        for col_pair in 0..(VCAM_WIDTH / 2) {
            let c0 = col_pair * 8;
            let c1 = c0 + 4;
            let r = (src0[c0] as i32 + src0[c1] as i32 + src1[c0] as i32 + src1[c1] as i32) >> 2;
            let g = (src0[c0 + 1] as i32
                + src0[c1 + 1] as i32
                + src1[c0 + 1] as i32
                + src1[c1 + 1] as i32)
                >> 2;
            let b = (src0[c0 + 2] as i32
                + src0[c1 + 2] as i32
                + src1[c0 + 2] as i32
                + src1[c1 + 2] as i32)
                >> 2;

            let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
            let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;

            let uv_idx = col_pair * 2;
            uv_row[uv_idx] = u.clamp(16, 240) as u8;
            uv_row[uv_idx + 1] = v.clamp(16, 240) as u8;
        }
    }
}

/// 將 640x480 RGBA8 影像轉換為 Media Foundation RGB32（實際排列為 BGRX，Top-Down）
pub fn convert_rgba_to_rgb32(rgba: &[u8], rgb32: &mut [u8]) {
    debug_assert_eq!(rgba.len(), RGBA_FRAME_BYTES);
    debug_assert_eq!(rgb32.len(), RGBA_FRAME_BYTES);

    for (src, dst) in rgba.chunks_exact(4).zip(rgb32.chunks_exact_mut(4)) {
        dst[0] = src[2]; // B
        dst[1] = src[1]; // G
        dst[2] = src[0]; // R
        dst[3] = 255;    // X / A
    }
}

/// 將 640x480 RGBA8 影像轉換為 DirectShow RGB32（BGRX，Bottom-Up 正立 DIB 排列）
pub fn convert_rgba_to_rgb32_bottom_up(rgba: &[u8], rgb32: &mut [u8]) {
    debug_assert_eq!(rgba.len(), RGBA_FRAME_BYTES);
    debug_assert_eq!(rgb32.len(), RGBA_FRAME_BYTES);

    let row_bytes = VCAM_WIDTH * 4;
    for y in 0..VCAM_HEIGHT {
        let src_row = &rgba[y * row_bytes..(y + 1) * row_bytes];
        let dst_y = VCAM_HEIGHT - 1 - y;
        let dst_row = &mut rgb32[dst_y * row_bytes..(dst_y + 1) * row_bytes];
        for (src, dst) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
            dst[0] = src[2]; // B
            dst[1] = src[1]; // G
            dst[2] = src[0]; // R
            dst[3] = 255;    // X
        }
    }
}

/// 產生深藍動態待命測試畫面（當 GUI 尚未推流或暫停時顯示，避免視訊軟體黑屏無反應）
pub fn render_standby_rgba(frame_index: u64, out_rgba: &mut [u8]) {
    debug_assert_eq!(out_rgba.len(), RGBA_FRAME_BYTES);

    let bar_x = ((frame_index * 6) as usize) % VCAM_WIDTH;
    for y in 0..VCAM_HEIGHT {
        let grad_b = 34 + (y * 28 / VCAM_HEIGHT) as u8;
        let grad_g = 22 + (y * 18 / VCAM_HEIGHT) as u8;
        let grad_r = 16 + (y * 10 / VCAM_HEIGHT) as u8;

        for x in 0..VCAM_WIDTH {
            let idx = (y * VCAM_WIDTH + x) * 4;
            let dx = x.abs_diff(bar_x);
            if dx < 12 {
                // 柔和青藍色移動光條，方便確認虛擬鏡頭活著且正常更新影格
                out_rgba[idx] = 45;
                out_rgba[idx + 1] = 175;
                out_rgba[idx + 2] = 235;
                out_rgba[idx + 3] = 255;
            } else if y % 40 == 0 || x % 40 == 0 {
                out_rgba[idx] = grad_r.saturating_add(12);
                out_rgba[idx + 1] = grad_g.saturating_add(14);
                out_rgba[idx + 2] = grad_b.saturating_add(20);
                out_rgba[idx + 3] = 255;
            } else {
                out_rgba[idx] = grad_r;
                out_rgba[idx + 1] = grad_g;
                out_rgba[idx + 2] = grad_b;
                out_rgba[idx + 3] = 255;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 驗證 RGBA 轉換至 NV12 與 RGB32 的輸出尺寸與色彩正確性
    #[test]
    fn test_color_conversions() {
        let mut rgba = vec![0u8; RGBA_FRAME_BYTES];
        render_standby_rgba(10, &mut rgba);

        let mut nv12 = vec![0u8; NV12_FRAME_BYTES];
        convert_rgba_to_nv12(&rgba, &mut nv12);
        assert!(nv12[..VCAM_WIDTH * VCAM_HEIGHT].iter().all(|&y| (16..=235).contains(&y)));

        let mut rgb32 = vec![0u8; RGBA_FRAME_BYTES];
        convert_rgba_to_rgb32(&rgba, &mut rgb32);
        assert_eq!(rgb32[0], rgba[2]);
        assert_eq!(rgb32[1], rgba[1]);
        assert_eq!(rgb32[2], rgba[0]);
    }
}
