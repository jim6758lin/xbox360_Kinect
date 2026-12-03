//! Microsoft Kinect SDK v1.8 (`Kinect10.dll`) FFI 與 COM 介面封裝模組
//!
//! 透過 Windows API 動態載入 `Kinect10.dll`，並對應官方 `NuiSensor.h` 與
//! `NuiImageCamera.h` 中的 `INuiSensor`、`INuiFrameTexture` COM VTable，
//! 提供 Xbox 360 Kinect 仰角馬達控制、三軸加速度計讀取與 640x480 彩色串流擷取功能。

use std::ffi::{c_char, c_void};
use std::ptr;

/// Kinect 馬達允許的最大仰角（度）
pub const ELEVATION_MAX: i32 = 27;

/// Kinect 馬達允許的最小俯角（度）
pub const ELEVATION_MIN: i32 = -27;

/// 彩色預覽畫面寬度（像素）
pub const COLOR_WIDTH: usize = 640;

/// 彩色預覽畫面高度（像素）
pub const COLOR_HEIGHT: usize = 480;

/// 深度＋玩家索引串流寬度（像素）
pub const DEPTH_WIDTH: usize = 320;

/// 深度＋玩家索引串流高度（像素）
pub const DEPTH_HEIGHT: usize = 240;

/// 深度串流像素總數（320x240 = 76,800）
const DEPTH_PIXEL_COUNT: usize = DEPTH_WIDTH * DEPTH_HEIGHT;

// ============================================================================
// Microsoft Kinect SDK v1.8 常見 HRESULT 狀態與錯誤碼定義（取自 NuiApi.h）
// ============================================================================
pub const S_OK: i32 = 0x0000_0000;
pub const S_NUI_INITIALIZING: i32 = 0x0301_0001;
pub const E_INVALIDARG: i32 = 0x8007_0057u32 as i32;
pub const E_NUI_DEVICE_NOT_READY: i32 = 0x8007_0015u32 as i32;
pub const E_NUI_DEVICE_NOT_CONNECTED: i32 = 0x8007_048Fu32 as i32;
pub const E_NUI_ERROR_TOO_MANY_CMDS: i32 = 0x8007_0038u32 as i32;
pub const E_NUI_ERROR_RETRY: i32 = 0x8007_04D5u32 as i32;
pub const E_NUI_FRAME_NO_DATA: i32 = 0x8301_0001u32 as i32;
pub const E_NUI_DEVICE_IN_USE: i32 = 0x8301_0009u32 as i32;
pub const E_NUI_NOTCONNECTED: i32 = 0x8301_0014u32 as i32;
pub const E_NUI_NOTREADY: i32 = 0x8301_0015u32 as i32;
pub const E_NUI_NOTPOWERED: i32 = 0x8301_027Fu32 as i32;
pub const E_NUI_BADINDEX: i32 = 0x8301_0585u32 as i32;

/// 初始化旗標：使用深度與玩家索引遮罩
pub const NUI_INITIALIZE_FLAG_USES_DEPTH_AND_PLAYER_INDEX: u32 = 0x0000_0001;

/// 初始化旗標：使用色彩影像（供即時預覽串流使用）
pub const NUI_INITIALIZE_FLAG_USES_COLOR: u32 = 0x0000_0002;

/// 初始化旗標：使用骨架追蹤（供自動追焦仰角使用）
pub const NUI_INITIALIZE_FLAG_USES_SKELETON: u32 = 0x0000_0008;

/// 初始化旗標：使用純深度（備援）
pub const NUI_INITIALIZE_FLAG_USES_DEPTH: u32 = 0x0000_0020;

/// 初始化旗標：使用音訊陣列（僅操作馬達時使用，不開啟彩色串流）
pub const NUI_INITIALIZE_FLAG_USES_AUDIO: u32 = 0x1000_0000;

/// 影像串流類型：深度與玩家索引（USHORT：低 3 位為 PlayerIndex，高 13 位為深度 mm）
const NUI_IMAGE_TYPE_DEPTH_AND_PLAYER_INDEX: i32 = 0;

/// 影像串流類型：32-bit RGB32（實際記憶體為 BGRX 排列）
const NUI_IMAGE_TYPE_COLOR: i32 = 1;

/// 影像解析度：320x240
const NUI_IMAGE_RESOLUTION_320X240: i32 = 1;

/// 影像解析度：640x480
const NUI_IMAGE_RESOLUTION_640X480: i32 = 2;

/// 骨架追蹤旗標：啟用坐姿追蹤（僅追蹤上半身與頭部，適合視訊會議）
const NUI_SKELETON_TRACKING_FLAG_ENABLE_SEATED_SUPPORT: u32 = 0x0000_0004;

/// 骨架關節點數量
const NUI_SKELETON_POSITION_COUNT: usize = 20;

/// 上半身關節點索引（取自 NuiSensor.h）
const NUI_SKELETON_POSITION_SHOULDER_CENTER: usize = 2;
const NUI_SKELETON_POSITION_HEAD: usize = 3;
const NUI_SKELETON_POSITION_SHOULDER_LEFT: usize = 4;
const NUI_SKELETON_POSITION_ELBOW_LEFT: usize = 5;
const NUI_SKELETON_POSITION_HAND_LEFT: usize = 7;
const NUI_SKELETON_POSITION_SHOULDER_RIGHT: usize = 8;
const NUI_SKELETON_POSITION_ELBOW_RIGHT: usize = 9;
const NUI_SKELETON_POSITION_HAND_RIGHT: usize = 11;

/// 上半身 3D 骨架快照（供 Phase 8 手勢與姿勢辨識引擎使用）
#[derive(Debug, Clone, Copy)]
pub struct SkeletonSnapshot {
    pub head: Vector4,
    pub shoulder_center: Vector4,
    pub shoulder_left: Vector4,
    pub shoulder_right: Vector4,
    pub elbow_left: Vector4,
    pub elbow_right: Vector4,
    pub hand_left: Vector4,
    pub hand_right: Vector4,
}

/// 單幀最多追蹤骨架插槽數
const NUI_SKELETON_COUNT: usize = 6;

// Windows API 動態函式庫載入介面（由系統 kernel32.lib 直接連結）
#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *const c_void;
    fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
}

/// 對應 `NuiSensor.h` 中的 `Vector4` 結構，用於承接加速度計與骨架關節座標
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Vector4 {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub w: f32,
}

/// 對應 `NuiSkeleton.h` 中的 `NUI_SKELETON_DATA` 結構
#[repr(C)]
#[derive(Clone, Copy)]
struct NuiSkeletonData {
    e_tracking_state: i32,
    dw_tracking_id: u32,
    dw_enrollment_index: u32,
    dw_user_index: u32,
    position: Vector4,
    skeleton_positions: [Vector4; NUI_SKELETON_POSITION_COUNT],
    e_skeleton_position_tracking_state: [i32; NUI_SKELETON_POSITION_COUNT],
    dw_quality_flags: u32,
}

/// 對應 `NuiSkeleton.h` 中的 `NUI_SKELETON_FRAME` 結構（16-byte 對齊）
#[repr(C, align(16))]
struct NuiSkeletonFrame {
    li_time_stamp: i64,
    dw_frame_number: u32,
    dw_flags: u32,
    v_floor_clip_plane: Vector4,
    v_normal_to_gravity: Vector4,
    skeleton_data: [NuiSkeletonData; NUI_SKELETON_COUNT],
}

impl Default for NuiSkeletonFrame {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

/// 對應 `NuiSensor.h` 中的 `NUI_IMAGE_VIEW_AREA` 結構
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct NuiImageViewArea {
    e_digital_zoom: i32,
    l_center_x: i32,
    l_center_y: i32,
}

/// 對應 `NuiSensor.h` 中的 `NUI_LOCKED_RECT` 結構（x64 大小為 16 bytes）
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct NuiLockedRect {
    pitch: i32,
    size: i32,
    p_bits: *mut u8,
}

impl Default for NuiLockedRect {
    fn default() -> Self {
        Self {
            pitch: 0,
            size: 0,
            p_bits: ptr::null_mut(),
        }
    }
}

/// 對應 `NuiSensor.h` 中的 `NUI_IMAGE_FRAME` 結構（x64 大小為 48 bytes）
#[repr(C)]
struct NuiImageFrame {
    li_time_stamp: i64,
    dw_frame_number: u32,
    e_image_type: i32,
    e_resolution: i32,
    p_frame_texture: *mut INuiFrameTexture,
    dw_frame_flags: u32,
    view_area: NuiImageViewArea,
}

impl Default for NuiImageFrame {
    fn default() -> Self {
        Self {
            li_time_stamp: 0,
            dw_frame_number: 0,
            e_image_type: 0,
            e_resolution: 0,
            p_frame_texture: ptr::null_mut(),
            dw_frame_flags: 0,
            view_area: NuiImageViewArea::default(),
        }
    }
}

/// 對應 `NuiSensor.h` 中的 `INuiFrameTexture` COM 物件配置
#[repr(C)]
struct INuiFrameTexture {
    lp_vtbl: *const INuiFrameTextureVtbl,
}

/// 對應 `NuiSensor.h` 中的 `INuiFrameTextureVtbl`（欄位順序與官方 MIDL 完全一致）
#[repr(C)]
struct INuiFrameTextureVtbl {
    query_interface: *const c_void,
    add_ref: unsafe extern "system" fn(*mut INuiFrameTexture) -> u32,
    release: unsafe extern "system" fn(*mut INuiFrameTexture) -> u32,
    buffer_len: unsafe extern "system" fn(*mut INuiFrameTexture) -> i32,
    pitch: unsafe extern "system" fn(*mut INuiFrameTexture) -> i32,
    lock_rect: unsafe extern "system" fn(
        *mut INuiFrameTexture,
        u32,
        *mut NuiLockedRect,
        *mut c_void,
        u32,
    ) -> i32,
    get_level_desc: *const c_void,
    unlock_rect: unsafe extern "system" fn(*mut INuiFrameTexture, u32) -> i32,
}

/// 對應 `NuiSensor.h` 中的 `INuiSensor` COM 物件配置
#[repr(C)]
struct INuiSensor {
    lp_vtbl: *const INuiSensorVtbl,
}

/// 對應 `NuiSensor.h` 中的 `INuiSensorVtbl`（欄位順序必須與官方 MIDL 標頭檔完全一致）
#[repr(C)]
struct INuiSensorVtbl {
    // 0..2: IUnknown 基礎方法
    query_interface: *const c_void,
    add_ref: unsafe extern "system" fn(*mut INuiSensor) -> u32,
    release: unsafe extern "system" fn(*mut INuiSensor) -> u32,

    // 3..5: 初始化與生命週期
    nui_initialize: unsafe extern "system" fn(*mut INuiSensor, u32) -> i32,
    nui_shutdown: unsafe extern "system" fn(*mut INuiSensor),
    nui_set_frame_end_event: *const c_void,

    // 6..13: 影像串流與座標轉換
    nui_image_stream_open: unsafe extern "system" fn(
        *mut INuiSensor,
        i32,
        i32,
        u32,
        u32,
        *mut c_void,
        *mut *mut c_void,
    ) -> i32,
    nui_image_stream_set_image_frame_flags: *const c_void,
    nui_image_stream_get_image_frame_flags: *const c_void,
    nui_image_stream_get_next_frame:
        unsafe extern "system" fn(*mut INuiSensor, *mut c_void, u32, *mut NuiImageFrame) -> i32,
    nui_image_stream_release_frame:
        unsafe extern "system" fn(*mut INuiSensor, *mut c_void, *mut NuiImageFrame) -> i32,
    nui_image_get_color_pixel_coordinates_from_depth_pixel: *const c_void,
    nui_image_get_color_pixel_coordinates_from_depth_pixel_at_resolution: *const c_void,
    nui_image_get_color_pixel_coordinate_frame_from_depth_pixel_frame_at_resolution:
        unsafe extern "system" fn(
            *mut INuiSensor,
            i32,
            i32,
            u32,
            *mut u16,
            u32,
            *mut i32,
        ) -> i32,

    // 14..15: 攝影機俯仰角馬達控制
    nui_camera_elevation_set_angle: unsafe extern "system" fn(*mut INuiSensor, i32) -> i32,
    nui_camera_elevation_get_angle: unsafe extern "system" fn(*mut INuiSensor, *mut i32) -> i32,

    // 16..21: 骨架追蹤與音訊來源
    nui_skeleton_tracking_enable: unsafe extern "system" fn(*mut INuiSensor, *mut c_void, u32) -> i32,
    nui_skeleton_tracking_disable: unsafe extern "system" fn(*mut INuiSensor) -> i32,
    nui_skeleton_set_tracked_skeletons: *const c_void,
    nui_skeleton_get_next_frame:
        unsafe extern "system" fn(*mut INuiSensor, u32, *mut NuiSkeletonFrame) -> i32,
    nui_transform_smooth: *const c_void,
    nui_get_audio_source: *const c_void,

    // 22..27: 裝置資訊與狀態
    nui_instance_index: unsafe extern "system" fn(*mut INuiSensor) -> i32,
    nui_device_connection_id: *const c_void,
    nui_unique_id: *const c_void,
    nui_audio_array_id: *const c_void,
    nui_status: unsafe extern "system" fn(*mut INuiSensor) -> i32,
    nui_initialization_flags: unsafe extern "system" fn(*mut INuiSensor) -> u32,

    // 28..32: 座標映射、影像設定與紅外線控制（保留佔位）
    nui_get_coordinate_mapper: *const c_void,
    nui_image_frame_get_depth_image_pixel_frame_texture: *const c_void,
    nui_get_color_camera_settings: *const c_void,
    nui_get_force_infrared_emitter_off: *const c_void,
    nui_set_force_infrared_emitter_off: *const c_void,

    // 33: 內建三軸加速度計讀數
    nui_accelerometer_get_current_reading:
        unsafe extern "system" fn(*mut INuiSensor, *mut Vector4) -> i32,

    // 34..36: 深度濾波器（保留佔位）
    nui_set_depth_filter: *const c_void,
    nui_get_depth_filter: *const c_void,
    nui_get_depth_filter_for_time_stamp: *const c_void,
}

type FnNuiGetSensorCount = unsafe extern "system" fn(*mut i32) -> i32;
type FnNuiCreateSensorByIndex = unsafe extern "system" fn(i32, *mut *mut INuiSensor) -> i32;

/// 將 HRESULT 數值轉換為易讀的中文說明
pub fn describe_hresult(hr: i32) -> String {
    let hex = format!("0x{:08X}", hr as u32);
    let desc = match hr {
        S_OK => "成功 (S_OK)",
        S_NUI_INITIALIZING => "裝置正在初始化中 (S_NUI_INITIALIZING)",
        E_INVALIDARG => "參數無效 (E_INVALIDARG)",
        E_NUI_DEVICE_NOT_READY => "裝置尚未初始化 (E_NUI_DEVICE_NOT_READY)",
        E_NUI_DEVICE_NOT_CONNECTED => "裝置未連接 (E_NUI_DEVICE_NOT_CONNECTED)",
        E_NUI_ERROR_TOO_MANY_CMDS => "短時間內馬達指令過多，請靜候約 20 秒 (ERROR_TOO_MANY_CMDS)",
        E_NUI_ERROR_RETRY => "距離上次移動馬達間隔過短，請稍候 1 秒以上 (ERROR_RETRY)",
        E_NUI_FRAME_NO_DATA => "目前尚無新的影像影格 (E_NUI_FRAME_NO_DATA)",
        E_NUI_DEVICE_IN_USE => "裝置正被其他視訊程式獨佔使用中 (E_NUI_DEVICE_IN_USE)",
        E_NUI_NOTCONNECTED => "Kinect USB 集線器未連接 (E_NUI_NOTCONNECTED)",
        E_NUI_NOTREADY => "裝置部分元件尚未就緒 (E_NUI_NOTREADY)",
        E_NUI_NOTPOWERED => "Kinect 電源未接妥或供電不足 (E_NUI_NOTPOWERED)",
        E_NUI_BADINDEX => "感測器索引超出範圍 (E_NUI_BADINDEX)",
        _ => "未知狀態碼",
    };
    format!("{} [{}]", desc, hex)
}

/// 封裝已載入的 `Kinect10.dll` 模組與核心匯出函式
pub struct KinectRuntime {
    module: *mut c_void,
    nui_get_sensor_count: FnNuiGetSensorCount,
    nui_create_sensor_by_index: FnNuiCreateSensorByIndex,
}

impl KinectRuntime {
    /// 動態載入系統中的 `Kinect10.dll` 並解析需要的 API 函式位址
    pub fn load() -> Result<Self, String> {
        // 準備以結尾 0 終止的 UTF-16 DLL 檔名
        let dll_name: Vec<u16> = "Kinect10.dll\0".encode_utf16().collect();

        // 載入系統目錄中的 Kinect10.dll
        let module = unsafe { LoadLibraryW(dll_name.as_ptr()) };
        if module.is_null() {
            return Err(
                "無法載入 Kinect10.dll，請確認已安裝 Microsoft Kinect for Windows SDK / Runtime v1.8"
                    .to_string(),
            );
        }

        // 解析 NuiGetSensorCount 與 NuiCreateSensorByIndex 函式指標
        let p_count = unsafe { GetProcAddress(module, c"NuiGetSensorCount".as_ptr()) };
        let p_create = unsafe { GetProcAddress(module, c"NuiCreateSensorByIndex".as_ptr()) };

        if p_count.is_null() || p_create.is_null() {
            unsafe {
                FreeLibrary(module);
            }
            return Err("Kinect10.dll 缺少預期的匯出函式，請確認 SDK 版本是否為 v1.8".to_string());
        }

        // 將原始指標轉型為具型別的 extern "system" 函式指標
        let nui_get_sensor_count: FnNuiGetSensorCount = unsafe { std::mem::transmute(p_count) };
        let nui_create_sensor_by_index: FnNuiCreateSensorByIndex =
            unsafe { std::mem::transmute(p_create) };

        Ok(Self {
            module,
            nui_get_sensor_count,
            nui_create_sensor_by_index,
        })
    }

    /// 查詢目前已連接到電腦的 Kinect v1 感測器數量
    pub fn sensor_count(&self) -> Result<i32, String> {
        let mut count: i32 = 0;
        let hr = unsafe { (self.nui_get_sensor_count)(&mut count) };
        if hr < 0 {
            return Err(format!("查詢感測器數量失敗：{}", describe_hresult(hr)));
        }
        Ok(count)
    }

    /// 依據索引開啟指定的 Kinect 感測器（預設不主動呼叫 NuiInitialize）
    pub fn open_sensor(&self, index: i32) -> Result<KinectSensor<'_>, String> {
        let mut sensor_ptr: *mut INuiSensor = ptr::null_mut();
        let hr = unsafe { (self.nui_create_sensor_by_index)(index, &mut sensor_ptr) };
        if hr < 0 || sensor_ptr.is_null() {
            return Err(format!(
                "無法開啟第 {} 號 Kinect 感測器：{}",
                index,
                describe_hresult(hr)
            ));
        }

        Ok(KinectSensor {
            _runtime: self,
            ptr: sensor_ptr,
            init_flags_used: None,
            color_stream_handle: ptr::null_mut(),
            depth_stream_handle: ptr::null_mut(),
            skeleton_enabled: false,
            depth_scratch: Vec::new(),
            color_coords_scratch: Vec::new(),
        })
    }
}

impl Drop for KinectRuntime {
    /// 釋放 `Kinect10.dll` 模組參考計數
    fn drop(&mut self) {
        if !self.module.is_null() {
            unsafe {
                FreeLibrary(self.module);
            }
        }
    }
}

/// 封裝單一 `INuiSensor` COM 實例的安全操作介面
pub struct KinectSensor<'a> {
    _runtime: &'a KinectRuntime,
    ptr: *mut INuiSensor,
    init_flags_used: Option<u32>,
    color_stream_handle: *mut c_void,
    depth_stream_handle: *mut c_void,
    skeleton_enabled: bool,
    depth_scratch: Vec<u16>,
    color_coords_scratch: Vec<i32>,
}

impl<'a> KinectSensor<'a> {
    /// 取得內部 COM VTable 參考的輔助函式
    #[inline]
    unsafe fn vtbl(&self) -> &INuiSensorVtbl {
        unsafe { &*(*self.ptr).lp_vtbl }
    }

    /// 取得目前感測器連線與就緒狀態（HRESULT）
    pub fn status(&self) -> i32 {
        unsafe { (self.vtbl().nui_status)(self.ptr) }
    }

    /// 取得感測器目前的初始化旗標
    pub fn initialization_flags(&self) -> u32 {
        unsafe { (self.vtbl().nui_initialization_flags)(self.ptr) }
    }

    /// 回傳本次操作由本程式主動呼叫 `NuiInitialize` 時所使用的旗標（若無則為 None）
    pub fn init_flags_used(&self) -> Option<u32> {
        self.init_flags_used
    }

    /// 嘗試以指定旗標初始化感測器，若為剛插電初始化中 (`E_NUI_NOTREADY`) 會短暫重試；失敗則回傳原始 HRESULT 與中文說明
    pub fn try_initialize(&mut self, flags: u32) -> Result<(), (i32, String)> {
        let mut last_hr = 0i32;
        for attempt in 0..4 {
            let hr = unsafe { (self.vtbl().nui_initialize)(self.ptr, flags) };
            if hr >= 0 {
                self.init_flags_used = Some(flags);
                return Ok(());
            }
            last_hr = hr;
            if hr == E_NUI_NOTREADY && attempt < 3 {
                std::thread::sleep(std::time::Duration::from_millis(350));
                continue;
            }
            break;
        }
        let hint = if last_hr == E_NUI_NOTREADY {
            "（請確認 Xbox 360 Kinect 12V 外接電源是否已接妥亮燈，或重新插拔更換 USB 連接埠）"
        } else {
            ""
        };
        Err((
            last_hr,
            format!(
                "NuiInitialize(0x{:08X}) 失敗：{}{}",
                flags,
                describe_hresult(last_hr),
                hint
            ),
        ))
    }

    /// 開啟 640x480 彩色影像串流，並同步嘗試啟用 320x240 深度＋玩家索引與坐姿骨架追蹤
    pub fn open_color_stream(&mut self) -> Result<(), (i32, String)> {
        let full_flags = NUI_INITIALIZE_FLAG_USES_COLOR
            | NUI_INITIALIZE_FLAG_USES_DEPTH_AND_PLAYER_INDEX
            | NUI_INITIALIZE_FLAG_USES_SKELETON;

        // 優先嘗試同時啟用彩色 + 深度玩家遮罩 + 骨架；若環境不支援則退回純彩色模式
        if self.init_flags_used.is_none() && self.try_initialize(full_flags).is_err() {
            self.try_initialize(NUI_INITIALIZE_FLAG_USES_COLOR)?;
        }

        // 1. 開啟 640x480 RGB32 彩色影像串流
        let mut handle: *mut c_void = ptr::null_mut();
        let hr = unsafe {
            (self.vtbl().nui_image_stream_open)(
                self.ptr,
                NUI_IMAGE_TYPE_COLOR,
                NUI_IMAGE_RESOLUTION_640X480,
                0,
                2,
                ptr::null_mut(),
                &mut handle,
            )
        };
        if hr < 0 || handle.is_null() {
            return Err((
                hr,
                format!("開啟 640x480 彩色影像串流失敗：{}", describe_hresult(hr)),
            ));
        }
        self.color_stream_handle = handle;

        // 2. 若已初始化深度旗標，開啟 320x240 深度＋玩家索引串流
        if self
            .init_flags_used
            .is_some_and(|f| (f & NUI_INITIALIZE_FLAG_USES_DEPTH_AND_PLAYER_INDEX) != 0)
        {
            let mut d_handle: *mut c_void = ptr::null_mut();
            let d_hr = unsafe {
                (self.vtbl().nui_image_stream_open)(
                    self.ptr,
                    NUI_IMAGE_TYPE_DEPTH_AND_PLAYER_INDEX,
                    NUI_IMAGE_RESOLUTION_320X240,
                    0,
                    2,
                    ptr::null_mut(),
                    &mut d_handle,
                )
            };
            if d_hr >= 0 && !d_handle.is_null() {
                self.depth_stream_handle = d_handle;
                self.depth_scratch.resize(DEPTH_PIXEL_COUNT, 0);
                self.color_coords_scratch.resize(DEPTH_PIXEL_COUNT * 2, 0);
            }
        }

        // 3. 若已初始化骨架旗標，啟用坐姿骨架追蹤（適合電腦桌前視訊）
        if self
            .init_flags_used
            .is_some_and(|f| (f & NUI_INITIALIZE_FLAG_USES_SKELETON) != 0)
        {
            let s_hr = unsafe {
                (self.vtbl().nui_skeleton_tracking_enable)(
                    self.ptr,
                    ptr::null_mut(),
                    NUI_SKELETON_TRACKING_FLAG_ENABLE_SEATED_SUPPORT,
                )
            };
            self.skeleton_enabled = s_hr >= 0;
        }

        Ok(())
    }

    /// 讀取最新 320x240 深度＋玩家遮罩，並對齊映射至 640x480 彩色前景遮罩（0=背景, 255=前景）
    pub fn read_depth_foreground_mask(
        &mut self,
        max_depth_mm: u16,
        mirror_horizontal: bool,
        out_mask: &mut Vec<u8>,
    ) -> bool {
        if self.depth_stream_handle.is_null() {
            return false;
        }

        let mut frame = NuiImageFrame::default();
        let hr = unsafe {
            (self.vtbl().nui_image_stream_get_next_frame)(
                self.ptr,
                self.depth_stream_handle,
                0,
                &mut frame,
            )
        };
        if hr < 0 {
            return false;
        }

        let copied = self.copy_depth_buffer(&frame);
        unsafe {
            (self.vtbl().nui_image_stream_release_frame)(
                self.ptr,
                self.depth_stream_handle,
                &mut frame,
            );
        }
        if !copied {
            return false;
        }

        // 呼叫官方座標對齊 API，將 320x240 深度像素逐一映射至 640x480 彩色座標
        let map_hr = unsafe {
            (self.vtbl()
                .nui_image_get_color_pixel_coordinate_frame_from_depth_pixel_frame_at_resolution)(
                self.ptr,
                NUI_IMAGE_RESOLUTION_640X480,
                NUI_IMAGE_RESOLUTION_320X240,
                DEPTH_PIXEL_COUNT as u32,
                self.depth_scratch.as_mut_ptr(),
                (DEPTH_PIXEL_COUNT * 2) as u32,
                self.color_coords_scratch.as_mut_ptr(),
            )
        };
        if map_hr < 0 {
            return false;
        }

        out_mask.fill(0);
        if out_mask.len() != COLOR_WIDTH * COLOR_HEIGHT {
            out_mask.resize(COLOR_WIDTH * COLOR_HEIGHT, 0);
        }

        // 將符合「玩家骨架遮罩」或「指定前景距離」的點擴散 3x3 填滿 640x480 遮罩
        for i in 0..DEPTH_PIXEL_COUNT {
            let packed = self.depth_scratch[i];
            let player_idx = packed & 0x0007;
            let depth_mm = packed >> 3;

            let is_fg = player_idx > 0 || (depth_mm >= 400 && depth_mm <= max_depth_mm);
            if !is_fg {
                continue;
            }

            let raw_cx = self.color_coords_scratch[i * 2];
            let cy = self.color_coords_scratch[i * 2 + 1];
            if raw_cx < 0 || raw_cx >= COLOR_WIDTH as i32 || cy < 0 || cy >= COLOR_HEIGHT as i32 {
                continue;
            }
            let cx = if mirror_horizontal {
                (COLOR_WIDTH as i32 - 1) - raw_cx
            } else {
                raw_cx
            };

            let y0 = (cy - 1).max(0) as usize;
            let y1 = (cy + 1).min(COLOR_HEIGHT as i32 - 1) as usize;
            let x0 = (cx - 1).max(0) as usize;
            let x1 = (cx + 1).min(COLOR_WIDTH as i32 - 1) as usize;

            for yy in y0..=y1 {
                let row = yy * COLOR_WIDTH;
                for xx in x0..=x1 {
                    out_mask[row + xx] = 255;
                }
            }
        }
        true
    }

    /// 鎖定並複製 320x240 深度緩衝區至 `self.depth_scratch`
    fn copy_depth_buffer(&mut self, frame: &NuiImageFrame) -> bool {
        let texture = frame.p_frame_texture;
        if texture.is_null() {
            return false;
        }
        let mut locked = NuiLockedRect::default();
        let tex_vtbl = unsafe { &*(*texture).lp_vtbl };
        if unsafe { (tex_vtbl.lock_rect)(texture, 0, &mut locked, ptr::null_mut(), 0) } < 0 {
            return false;
        }

        let expected_bytes = DEPTH_PIXEL_COUNT * 2;
        let ok = if !locked.p_bits.is_null() && (locked.size as usize) >= expected_bytes {
            let src = unsafe {
                std::slice::from_raw_parts(locked.p_bits as *const u16, DEPTH_PIXEL_COUNT)
            };
            self.depth_scratch.resize(DEPTH_PIXEL_COUNT, 0);
            self.depth_scratch.copy_from_slice(src);
            true
        } else {
            false
        };

        unsafe {
            (tex_vtbl.unlock_rect)(texture, 0);
        }
        ok
    }

    /// 讀取距離鏡頭最近之使用者的上半身 3D 骨架快照（供頭部追焦與手勢引擎共用）
    pub fn read_primary_skeleton(&self) -> Option<SkeletonSnapshot> {
        if !self.skeleton_enabled {
            return None;
        }

        let mut frame = NuiSkeletonFrame::default();
        let hr = unsafe { (self.vtbl().nui_skeleton_get_next_frame)(self.ptr, 0, &mut frame) };
        if hr < 0 {
            return None;
        }

        let mut best_z = f32::MAX;
        let mut best_skel: Option<SkeletonSnapshot> = None;

        for skel in &frame.skeleton_data {
            if skel.e_tracking_state != 2 {
                continue;
            }
            if skel.e_skeleton_position_tracking_state[NUI_SKELETON_POSITION_HEAD] == 0 {
                continue;
            }
            let head = skel.skeleton_positions[NUI_SKELETON_POSITION_HEAD];
            if head.z > 0.3 && head.z < best_z {
                best_z = head.z;
                let pos = &skel.skeleton_positions;
                best_skel = Some(SkeletonSnapshot {
                    head,
                    shoulder_center: pos[NUI_SKELETON_POSITION_SHOULDER_CENTER],
                    shoulder_left: pos[NUI_SKELETON_POSITION_SHOULDER_LEFT],
                    shoulder_right: pos[NUI_SKELETON_POSITION_SHOULDER_RIGHT],
                    elbow_left: pos[NUI_SKELETON_POSITION_ELBOW_LEFT],
                    elbow_right: pos[NUI_SKELETON_POSITION_ELBOW_RIGHT],
                    hand_left: pos[NUI_SKELETON_POSITION_HAND_LEFT],
                    hand_right: pos[NUI_SKELETON_POSITION_HAND_RIGHT],
                });
            }
        }

        best_skel
    }

    /// 讀取距離鏡頭最近之使用者的頭部垂直仰角偏差（單位：度，正值代表頭偏高需抬頭）
    pub fn read_head_pitch_offset_deg(&self) -> Option<f32> {
        let skel = self.read_primary_skeleton()?;
        Some(skel.head.y.atan2(skel.head.z).to_degrees())
    }

    /// 嘗試擷取下一張 640x480 彩色影像並轉為 RGBA8 格式寫入 `out_rgba`
    ///
    /// 回傳 `Ok(true)` 表示已更新一張新畫面；回傳 `Ok(false)` 表示逾時內無新畫面（屬正常現象）。
    pub fn read_color_frame_rgba(
        &mut self,
        timeout_ms: u32,
        mirror_horizontal: bool,
        out_rgba: &mut Vec<u8>,
    ) -> Result<bool, String> {
        if self.color_stream_handle.is_null() {
            return Err("彩色影像串流尚未開啟".to_string());
        }

        // 向 SDK 請求下一張影格
        let mut frame = NuiImageFrame::default();
        let hr = unsafe {
            (self.vtbl().nui_image_stream_get_next_frame)(
                self.ptr,
                self.color_stream_handle,
                timeout_ms,
                &mut frame,
            )
        };

        if hr == E_NUI_FRAME_NO_DATA {
            return Ok(false);
        }
        if hr < 0 {
            return Err(format!("擷取彩色影格失敗：{}", describe_hresult(hr)));
        }

        // 無論鎖定與拷貝過程是否成功，最後都必須釋放影格以避免串流卡死
        let copy_result = self.copy_locked_frame_rgba(&frame, mirror_horizontal, out_rgba);

        unsafe {
            (self.vtbl().nui_image_stream_release_frame)(
                self.ptr,
                self.color_stream_handle,
                &mut frame,
            );
        }

        copy_result?;
        Ok(true)
    }

    /// 鎖定 `INuiFrameTexture` 並將 BGRX 原始像素轉換為 RGBA8（可選水平鏡像）
    fn copy_locked_frame_rgba(
        &self,
        frame: &NuiImageFrame,
        mirror_horizontal: bool,
        out_rgba: &mut Vec<u8>,
    ) -> Result<(), String> {
        let texture = frame.p_frame_texture;
        if texture.is_null() {
            return Err("影格紋理指標為空".to_string());
        }

        let mut locked = NuiLockedRect::default();
        let tex_vtbl = unsafe { &*(*texture).lp_vtbl };
        let hr = unsafe { (tex_vtbl.lock_rect)(texture, 0, &mut locked, ptr::null_mut(), 0) };
        if hr < 0 {
            return Err(format!("鎖定影格緩衝區失敗：{}", describe_hresult(hr)));
        }

        // 確認緩衝區大小足夠容納 640x480x4 bytes，再進行逐像素色彩通道轉換
        let expected_bytes = COLOR_WIDTH * COLOR_HEIGHT * 4;
        let result = if !locked.p_bits.is_null()
            && locked.pitch >= (COLOR_WIDTH * 4) as i32
            && (locked.size as usize) >= expected_bytes
        {
            out_rgba.resize(expected_bytes, 255);
            let src = unsafe { std::slice::from_raw_parts(locked.p_bits, locked.size as usize) };
            let pitch = locked.pitch as usize;

            for y in 0..COLOR_HEIGHT {
                let src_row = &src[y * pitch..y * pitch + COLOR_WIDTH * 4];
                let dst_row = &mut out_rgba[y * COLOR_WIDTH * 4..(y + 1) * COLOR_WIDTH * 4];

                if mirror_horizontal {
                    for x in 0..COLOR_WIDTH {
                        let s = (COLOR_WIDTH - 1 - x) * 4;
                        let d = x * 4;
                        dst_row[d] = src_row[s + 2];     // R
                        dst_row[d + 1] = src_row[s + 1]; // G
                        dst_row[d + 2] = src_row[s];     // B
                        dst_row[d + 3] = 255;            // A
                    }
                } else {
                    for x in 0..COLOR_WIDTH {
                        let i = x * 4;
                        dst_row[i] = src_row[i + 2];     // R
                        dst_row[i + 1] = src_row[i + 1]; // G
                        dst_row[i + 2] = src_row[i];     // B
                        dst_row[i + 3] = 255;            // A
                    }
                }
            }
            Ok(())
        } else {
            Err("影格緩衝區大小與預期的 640x480 不符".to_string())
        };

        // 務必解除紋理鎖定
        unsafe {
            (tex_vtbl.unlock_rect)(texture, 0);
        }

        result
    }

    /// 讀取目前的攝影機俯仰角（單位：度，範圍約 -27 ~ +27）
    pub fn get_elevation_angle(&mut self) -> Result<i32, String> {
        let mut angle: i32 = 0;

        // 先直接嘗試讀取角度
        let hr = unsafe { (self.vtbl().nui_camera_elevation_get_angle)(self.ptr, &mut angle) };
        if hr >= 0 {
            return Ok(angle);
        }

        // 若回傳未初始化錯誤，嘗試以最小旗標初始化後重試
        if hr == E_NUI_DEVICE_NOT_READY && self.init_flags_used.is_none() {
            self.fallback_init().map_err(|(_, msg)| msg)?;
            let hr_retry =
                unsafe { (self.vtbl().nui_camera_elevation_get_angle)(self.ptr, &mut angle) };
            if hr_retry >= 0 {
                return Ok(angle);
            }
            return Err(format!(
                "初始化後仍無法讀取俯仰角：{}",
                describe_hresult(hr_retry)
            ));
        }

        Err(format!("讀取俯仰角失敗：{}", describe_hresult(hr)))
    }

    /// 設定攝影機俯仰角（自動限制在 -27° ~ +27° 安全範圍內）
    pub fn set_elevation_angle(&mut self, angle_degrees: i32) -> Result<i32, String> {
        // 將輸入角度夾擠在硬體允許的安全區間內
        let clamped = angle_degrees.clamp(ELEVATION_MIN, ELEVATION_MAX);

        // 呼叫馬達控制 API
        let hr = unsafe { (self.vtbl().nui_camera_elevation_set_angle)(self.ptr, clamped) };
        if hr >= 0 {
            return Ok(clamped);
        }

        // 若因尚未初始化而失敗，嘗試備援初始化後再設定一次
        if hr == E_NUI_DEVICE_NOT_READY && self.init_flags_used.is_none() {
            self.fallback_init().map_err(|(_, msg)| msg)?;
            let hr_retry =
                unsafe { (self.vtbl().nui_camera_elevation_set_angle)(self.ptr, clamped) };
            if hr_retry >= 0 {
                return Ok(clamped);
            }
            return Err(format!(
                "初始化後仍無法設定俯仰角：{}",
                describe_hresult(hr_retry)
            ));
        }

        Err(format!("設定俯仰角失敗：{}", describe_hresult(hr)))
    }

    /// 讀取 Kinect 內建三軸加速度計數值（單位為重力加速度 g）
    pub fn get_accelerometer(&mut self) -> Result<Vector4, String> {
        let mut reading = Vector4::default();

        // 先直接讀取，若需初始化再走備援流程
        let hr =
            unsafe { (self.vtbl().nui_accelerometer_get_current_reading)(self.ptr, &mut reading) };
        if hr >= 0 {
            return Ok(reading);
        }

        if hr == E_NUI_DEVICE_NOT_READY && self.init_flags_used.is_none() {
            self.fallback_init().map_err(|(_, msg)| msg)?;
            let hr_retry = unsafe {
                (self.vtbl().nui_accelerometer_get_current_reading)(self.ptr, &mut reading)
            };
            if hr_retry >= 0 {
                return Ok(reading);
            }
            return Err(format!(
                "初始化後仍無法讀取加速度計：{}",
                describe_hresult(hr_retry)
            ));
        }

        Err(format!("讀取加速度計失敗：{}", describe_hresult(hr)))
    }

    /// 備援初始化流程：依序嘗試 0、AUDIO、COLOR 旗標
    fn fallback_init(&mut self) -> Result<(), (i32, String)> {
        if self.try_initialize(0).is_ok() {
            return Ok(());
        }
        if self.try_initialize(NUI_INITIALIZE_FLAG_USES_AUDIO).is_ok() {
            return Ok(());
        }
        self.try_initialize(NUI_INITIALIZE_FLAG_USES_COLOR)
    }
}

impl Drop for KinectSensor<'_> {
    /// 結束時僅關閉本程式自己開啟的初始化狀態，並釋放 COM 介面指標
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                if self.init_flags_used.is_some() {
                    (self.vtbl().nui_shutdown)(self.ptr);
                }
                (self.vtbl().release)(self.ptr);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::size_of;

    /// 驗證 FFI 結構大小與官方 Windows x64 SDK 標頭檔配置完全一致
    #[test]
    fn verify_ffi_struct_sizes() {
        assert_eq!(size_of::<Vector4>(), 16);
        assert_eq!(size_of::<NuiImageViewArea>(), 12);
        assert_eq!(size_of::<NuiLockedRect>(), 16);
        assert_eq!(size_of::<NuiImageFrame>(), 48);
        assert_eq!(size_of::<NuiSkeletonData>(), 436);
        assert_eq!(size_of::<NuiSkeletonFrame>(), 2672);
    }

    /// 實機硬體測試（需手動以 `--ignored` 執行）：驗證開啟 640x480 彩色串流並成功擷取至少一幀影像
    #[test]
    #[ignore]
    fn hardware_color_stream_smoke_test() {
        let rt = KinectRuntime::load().expect("無法載入 Kinect10.dll");
        let count = rt.sensor_count().expect("無法查詢感測器數量");
        assert!(count >= 1, "未偵測到 Kinect 裝置");

        let mut sensor = rt.open_sensor(0).expect("無法開啟感測器 0");
        sensor
            .open_color_stream()
            .expect("無法開啟 640x480 彩色串流");

        let mut rgba = Vec::new();
        let mut got_frame = false;
        for _ in 0..30 {
            if sensor
                .read_color_frame_rgba(100, true, &mut rgba)
                .expect("讀取彩色影格錯誤")
            {
                got_frame = true;
                break;
            }
        }
        assert!(got_frame, "逾時內未收到任何彩色影像影格");
        assert_eq!(rgba.len(), COLOR_WIDTH * COLOR_HEIGHT * 4);
        // 確認影像並非全黑（至少有非零 RGB 數值）
        let non_zero_rgb = rgba
            .chunks_exact(4)
            .any(|px| px[0] > 0 || px[1] > 0 || px[2] > 0);
        assert!(non_zero_rgb, "擷取到的影像全為 0，請確認色彩通道轉換");
    }
}
