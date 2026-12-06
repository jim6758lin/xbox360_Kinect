//! Xbox 360 Kinect & 通用攝影機虛擬鏡頭控制中心（GUI 版）
//!
//! 使用 `eframe` / `egui` 建立輕量原生桌面視窗，支援：
//! - **多來源攝影機支援**：可選用 Xbox 360 Kinect（含馬達仰角與水平儀），或在無 Kinect
//!   的一般電腦上自動切換為任何內建／USB Webcam（並自動停用 Kinect 專屬硬體功能）
//! - **Phase 4 + Phase 5 即時特效**：亮度／對比／飽和度／色溫、柔膚美肌、
//!   一鍵暫離／毛玻璃／純黑遮罩、6 種風格濾鏡、以及通用虛擬背景去背與更換
//! - **Windows 11 原生虛擬鏡頭**：即時輸出 `Kinect 360 Studio Cam` 供會議與通訊軟體使用

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;
use kinect_tilt::ai_vision::{
    AiVisionEngine, ArmPoseAnalysis, HandAnalysis, classify_arm_poses, compute_elbow_angles_deg,
};
use kinect_tilt::autostart::{is_autostart_enabled, set_autostart_enabled};
use kinect_tilt::avatar::{
    AvatarPoseInput, AvatarProcessor, AvatarSettings, FullBodyAvatarKind, HeadMaskKind,
    OutfitOverlayKind, SilhouetteMaterial,
};
use kinect_tilt::effects::{
    EffectSettings, EffectsProcessor, PrivacyMode, StyleFilter, VirtualBgMode,
};
use kinect_tilt::gestures::{
    CustomPose, CustomSystemEvent, GestureAction, GestureRecognizer, GestureSettings,
    GridConditionFilter, GridHandTarget, GridLiveContext, GridSecondaryHandTarget, GridZoneRule,
    ParticleKind, ParticleSystem, SkeletonOverlayInput, extract_pose_feature,
    format_grid_rule_desc, grid_cell_b_label, launch_custom_system_event,
    project_joint_to_color_px, project_palm_to_color_px, trigger_system_key_action,
};
use kinect_tilt::kinect::{
    COLOR_HEIGHT, COLOR_WIDTH, E_NUI_DEVICE_IN_USE, ELEVATION_MAX, ELEVATION_MIN, KinectRuntime,
    KinectSensor, SkeletonSnapshot, Vector4,
};
use kinect_tilt::tray::{TrayAction, TrayController};
use kinect_tilt::vcam::{VirtualCameraSession, registered_vcam_dll_path};
use kinect_tilt::webcam::{StandardWebcam, WebcamDeviceInfo, list_system_webcams};
use kinect_vcam_ipc::VCAM_FRIENDLY_NAME;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// 兩次實體馬達指令間的最小保護間隔（毫秒）
const MOTOR_COOLDOWN: Duration = Duration::from_millis(1200);

/// 滑桿拖曳後的防抖等待時間，避免滑動過程中反覆驅動馬達
const SLIDER_DEBOUNCE: Duration = Duration::from_millis(320);

/// 右側控制面板分頁
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlTab {
    Camera,
    Effects,
    Gestures,
    Avatar,
}

/// 攝影機視訊來源選項
#[derive(Debug, Clone, PartialEq, Eq)]
enum VideoSourceOption {
    Kinect360,
    StandardWebcam(WebcamDeviceInfo),
}

impl VideoSourceOption {
    /// 取得下拉選單顯示名稱
    fn label(&self) -> String {
        match self {
            VideoSourceOption::Kinect360 => "Xbox 360 Kinect (支援馬達仰角)".to_string(),
            VideoSourceOption::StandardWebcam(info) => {
                format!("Webcam：{}", info.friendly_name)
            }
        }
    }

    /// 判斷是否為 Kinect 硬體來源
    fn is_kinect(&self) -> bool {
        matches!(self, VideoSourceOption::Kinect360)
    }
}

/// 單一常用角度預設項目
#[derive(Debug, Clone, Serialize, Deserialize)]
struct AnglePreset {
    name: String,
    angle: i32,
}

/// 持久化設定檔結構（儲存在執行檔同目錄的 `kinect_presets.json`）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct AppConfig {
    mirror_horizontal: bool,
    show_grid: bool,
    auto_start_vcam: bool,
    auto_tilt_enabled: bool,
    minimize_to_tray_on_close: bool,
    auto_open_detached_and_minimize: bool,
    presets: Vec<AnglePreset>,
    effects: EffectSettings,
    gestures: GestureSettings,
    avatar: AvatarSettings,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            mirror_horizontal: true,
            show_grid: true,
            auto_start_vcam: true,
            auto_tilt_enabled: false,
            minimize_to_tray_on_close: true,
            auto_open_detached_and_minimize: false,
            presets: vec![
                AnglePreset {
                    name: "坐姿".to_string(),
                    angle: -5,
                },
                AnglePreset {
                    name: "水平".to_string(),
                    angle: 0,
                },
                AnglePreset {
                    name: "站姿".to_string(),
                    angle: 12,
                },
            ],
            effects: EffectSettings::default(),
            gestures: GestureSettings::default(),
            avatar: AvatarSettings::default(),
        }
    }
}

/// 攝影機硬體目前連線狀態
#[derive(Debug, Clone, PartialEq, Eq)]
enum ConnectionState {
    Connecting,
    Connected,
    Released,
    BusyInUse,
    NotFound,
    Error(String),
}

/// Windows 11 原生虛擬鏡頭運作狀態
#[derive(Debug, Clone, PartialEq, Eq)]
enum VCamState {
    Stopped,
    Running,
    Error(String),
}

/// 統一封裝目前開啟的實體影像來源（Kinect 或一般 Webcam）
enum ActiveCapture<'a> {
    Kinect(KinectSensor<'a>),
    Webcam(StandardWebcam),
}

/// 由 UI 傳送給背景執行緒的控制指令
enum WorkerCommand {
    RefreshSources,
    SelectSource(VideoSourceOption),
    Connect,
    Release,
    SetAngle(i32),
    SetAutoTilt(bool),
    UpdateEffects(EffectSettings),
    UpdateGestures(GestureSettings),
    UpdateAvatar(AvatarSettings),
    LoadCustomAvatarHead(String),
    LoadVrmModel(String),
    SelectBuiltin3DModel(kinect_tilt::avatar_3d::Builtin3DModelKind),
    SpawnParticles(ParticleKind),
    TriggerLightning,
    TriggerSword,
    TriggerPlaque,
    TriggerFlameAura,
    TriggerBasketballShot,
    TriggerBoxingGloves,
    TriggerKamehameha,
    CaptureCustomPoseFeature,
    CaptureBackground,
    ClearBackground,
    LoadCustomBg(String),
    StartVirtualCam,
    StopVirtualCam,
    Shutdown,
}

/// 背景執行緒與 UI 共享的最新硬體狀態、虛擬鏡頭狀態與影像影格
struct SharedState {
    available_sources: Vec<VideoSourceOption>,
    selected_source: Option<VideoSourceOption>,
    connection: ConnectionState,
    vcam_state: VCamState,
    vcam_message: String,
    has_captured_bg: bool,
    bg_load_status: String,
    avatar_status: String,
    has_ai_seg: bool,
    has_ai_pose: bool,
    head_offset_deg: Option<f32>,
    last_gesture_event: String,
    captured_pose_feature: Option<[f32; 15]>,
    actual_angle: Option<i32>,
    target_angle: Option<i32>,
    accelerometer: Option<Vector4>,
    motor_moving: bool,
    cooldown_until: Option<Instant>,
    last_message: String,
    frame_rgba: Vec<u8>,
    frame_seq: u64,
    fps: f32,
    started_at: Instant,
    ai_gesture_live_status: String,
    ai_face_expression: String,
    ai_gesture_logs: VecDeque<String>,
    preview_left_palm_px: Option<(f32, f32)>,
    preview_right_palm_px: Option<(f32, f32)>,
    /// 手部偵測診斷疊加資料（ROI 框、21 點關鍵點與即時手勢分數）
    hand_debug: Option<HandDebugFrame>,
    /// 是否在預覽畫面疊加手部偵測診斷層（供現場調整門檻）
    hand_debug_overlay: bool,
}

/// 單一手的手部偵測診斷資料（供預覽疊加層繪製）
#[derive(Debug, Clone, Default)]
struct HandDebugSide {
    /// ROI 裁切框（中心、邊長，畫面像素）
    roi: Option<((f32, f32), f32)>,
    /// 21 點手部關鍵點畫面座標
    landmarks: Vec<(f32, f32)>,
    /// 即時資訊文字（手勢、信心、握／開分數）
    label: String,
}

/// 左右手的手部偵測診斷資料
#[derive(Debug, Clone, Default)]
struct HandDebugFrame {
    left: Option<HandDebugSide>,
    right: Option<HandDebugSide>,
}

/// 寫入一筆帶有時間戳記的 ONNX Runtime 手勢／關節偵測 LOG（最多保留 80 筆）
fn push_ai_log(st: &mut SharedState, msg: String) {
    let secs = st.started_at.elapsed().as_secs();
    let entry = format!("[{:02}:{:02}] {}", secs / 60, secs % 60, msg);
    if st.ai_gesture_logs.len() >= 80 {
        st.ai_gesture_logs.pop_front();
    }
    st.ai_gesture_logs.push_back(entry);
}

/// 將 640×480 畫面像素座標換算為九宮格編號（1 ~ 9，由左至右、由上至下）
#[inline]
fn px_to_grid_cell(px: (f32, f32)) -> usize {
    let col = ((px.0 / COLOR_WIDTH as f32) * 3.0).floor().clamp(0.0, 2.0) as usize;
    let row = ((px.1 / COLOR_HEIGHT as f32) * 3.0).floor().clamp(0.0, 2.0) as usize;
    row * 3 + col + 1
}

impl Default for SharedState {
    fn default() -> Self {
        Self {
            available_sources: Vec::new(),
            selected_source: None,
            connection: ConnectionState::Connecting,
            vcam_state: VCamState::Stopped,
            vcam_message: "尚未啟動虛擬鏡頭輸出".to_string(),
            has_captured_bg: false,
            bg_load_status: String::new(),
            avatar_status: String::new(),
            has_ai_seg: false,
            has_ai_pose: false,
            head_offset_deg: None,
            last_gesture_event: String::new(),
            captured_pose_feature: None,
            actual_angle: None,
            target_angle: None,
            accelerometer: None,
            motor_moving: false,
            cooldown_until: None,
            last_message: "正在偵測可用攝影機來源...".to_string(),
            frame_rgba: Vec::new(),
            frame_seq: 0,
            fps: 0.0,
            started_at: Instant::now(),
            ai_gesture_live_status: "等待偵測骨架與手部關節...".to_string(),
            ai_face_expression: String::new(),
            ai_gesture_logs: VecDeque::with_capacity(80),
            preview_left_palm_px: None,
            preview_right_palm_px: None,
            hand_debug: None,
            hand_debug_overlay: true,
        }
    }
}

/// 單一執行個體 Mutex 守衛，確保程式不會被重複開啟（`Drop` 時自動釋放句柄）
struct SingleInstanceGuard(windows::Win32::Foundation::HANDLE);

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

/// 檢查程式是否已重複啟動；若已有實例在執行中則喚醒既有視窗、顯示提示並回傳 `None`
fn acquire_single_instance_or_notify() -> Option<SingleInstanceGuard> {
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, MB_ICONINFORMATION, MB_OK, MessageBoxW, SW_RESTORE, SW_SHOW,
        SetForegroundWindow, ShowWindow,
    };
    use windows::core::w;

    let mutex_name = w!("Local\\Kinect360StudioSingleInstanceMutex");
    let handle = unsafe { CreateMutexW(None, false, mutex_name) }.ok()?;
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(handle);
            if let Ok(hwnd) = FindWindowW(
                windows::core::PCWSTR::null(),
                w!("My V_Studio — 通用虛擬鏡頭、手勢與即時特效"),
            ) {
                if !hwnd.0.is_null() {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    let _ = ShowWindow(hwnd, SW_SHOW);
                    let _ = SetForegroundWindow(hwnd);
                }
            }
            MessageBoxW(
                None,
                w!("My V_Studio 已經在執行中（可能已縮小至系統匣），已為您喚醒現有視窗，請勿重複啟動。"),
                w!("My V_Studio"),
                MB_OK | MB_ICONINFORMATION,
            );
        }
        return None;
    }
    Some(SingleInstanceGuard(handle))
}

/// 程式進入點：初始化視窗設定、自訂標題列圖示與啟動 `eframe`
fn main() -> eframe::Result<()> {
    let Some(_single_instance_guard) = acquire_single_instance_or_notify() else {
        return Ok(());
    };

    let icon_rgba = include_bytes!(concat!(env!("OUT_DIR"), "/icon_64.rgba")).to_vec();
    let icon_data = egui::IconData {
        rgba: icon_rgba,
        width: 64,
        height: 64,
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("My V_Studio — 通用虛擬鏡頭、手勢與即時特效")
            .with_icon(Arc::new(icon_data))
            .with_inner_size([1220.0, 740.0])
            .with_min_inner_size([960.0, 620.0]),
        ..Default::default()
    };

    eframe::run_native(
        "KinectTiltGui",
        options,
        Box::new(|cc| {
            setup_cjk_fonts(&cc.egui_ctx);
            setup_dark_style(&cc.egui_ctx);
            Ok(Box::new(KinectTiltApp::new(cc.egui_ctx.clone())))
        }),
    )
}

/// 載入 Windows 系統內建的繁體中文字型（微軟正黑體），確保中文顯示清晰不缺字
fn setup_cjk_fonts(ctx: &egui::Context) {
    let candidates = [
        r"C:\Windows\Fonts\msjh.ttc",
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\kaiu.ttf",
    ];

    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert(
                "system_cjk".to_owned(),
                egui::FontData::from_owned(bytes).into(),
            );

            if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
                family.insert(0, "system_cjk".to_owned());
            }
            if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
                family.push("system_cjk".to_owned());
            }

            ctx.set_fonts(fonts);
            break;
        }
    }
}

/// 調整深色主題的圓角、間距與配色細節，讓工具介面更俐落
fn setup_dark_style(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_corner_radius = egui::CornerRadius::same(10);
    visuals.panel_fill = egui::Color32::from_rgb(20, 23, 28);
    visuals.faint_bg_color = egui::Color32::from_rgb(28, 32, 40);
    visuals.extreme_bg_color = egui::Color32::from_rgb(13, 15, 19);
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(10.0, 8.0);
    style.spacing.button_padding = egui::vec2(10.0, 6.0);
    ctx.set_style(style);
}

/// 取得設定檔儲存路徑（置於執行檔同目錄的 `kinect_presets.json`）
fn config_file_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("kinect_presets.json")))
        .unwrap_or_else(|| PathBuf::from("kinect_presets.json"))
}

/// 尋找專案目錄中的 `register_vcam.ps1` 腳本位置
fn find_register_script() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    for ancestor in exe.ancestors().take(4) {
        let candidate = ancestor.join("register_vcam.ps1");
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

/// 啟動外部 PowerShell 執行一次性系統管理員 COM 註冊腳本
fn launch_register_script() -> Result<(), String> {
    let script = find_register_script()
        .ok_or_else(|| "找不到 register_vcam.ps1，請於專案目錄手動以管理員執行".to_string())?;
    Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            &script.to_string_lossy(),
        ])
        .spawn()
        .map_err(|e| format!("無法啟動註冊腳本：{}", e))?;
    Ok(())
}

/// 從磁碟讀取設定檔；若檔案不存在或格式有誤則回傳預設值
fn load_config() -> AppConfig {
    let path = config_file_path();
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// 將目前預設角度、特效與檢視選項寫入本地設定檔
fn save_config(cfg: &AppConfig) {
    if let Ok(json) = serde_json::to_string_pretty(cfg) {
        let _ = std::fs::write(config_file_path(), json);
    }
}

/// 探索系統上所有可用的來源（若有 Kinect 放第一位，其餘接一般 Webcam）
fn discover_sources(kinect_runtime: Option<&KinectRuntime>) -> Vec<VideoSourceOption> {
    let mut sources = Vec::new();
    if let Some(rt) = kinect_runtime {
        if rt.sensor_count().unwrap_or(0) > 0 {
            sources.push(VideoSourceOption::Kinect360);
        }
    }
    if let Ok(webcams) = list_system_webcams() {
        for cam in webcams {
            sources.push(VideoSourceOption::StandardWebcam(cam));
        }
    }
    sources
}

/// 單一手指的掌心座標追蹤狀態（EMA 平滑 + 短暫失效沿用，避免座標閃爍與格子跳動）
#[derive(Default)]
struct PalmTracker {
    /// 目前平滑後的掌心座標
    ema: Option<(f32, f32)>,
    /// 最近一次成功取得掌心座標的時間（供短暫失效沿用）
    last_ok: Option<Instant>,
}

impl PalmTracker {
    /// 更新掌心座標：成功時以 EMA（α = 0.30）平滑；失敗時於 400ms 內沿用上一筆，
    /// 超過 400ms 才判定手已離開畫面（避免推論抖動導致九宮格座標瞬間消失）
    fn update(&mut self, raw: Option<(f32, f32)>) -> Option<(f32, f32)> {
        const EMA_ALPHA: f32 = 0.30;
        const HOLD: Duration = Duration::from_millis(400);
        match raw {
            Some(p) => {
                self.ema = Some(match self.ema {
                    Some(prev) => (
                        prev.0 + (p.0 - prev.0) * EMA_ALPHA,
                        prev.1 + (p.1 - prev.1) * EMA_ALPHA,
                    ),
                    None => p,
                });
                self.last_ok = Some(Instant::now());
                self.ema
            }
            None => {
                if let (Some(prev), Some(t)) = (self.ema, self.last_ok) {
                    if t.elapsed() < HOLD {
                        return Some(prev);
                    }
                }
                self.ema = None;
                self.last_ok = None;
                None
            }
        }
    }
}

/// 左／右手各自的手勢平滑器、掌心追蹤與最新分析結果（避免右手結果覆蓋左手）
#[derive(Default)]
struct HandSideState {
    /// 手勢名稱滯回 + 近幀多數決平滑器
    smoother: kinect_tilt::ai_vision::HandGestureSmoother,
    /// 掌心座標 EMA 平滑與短暫失效沿用
    palm: PalmTracker,
    /// 最近一幀的手部分析結果
    analysis: Option<HandAnalysis>,
    /// 最近一次成功推論的掌長（像素），作為下一幀自適應裁切框的尺寸提示
    palm_len: Option<f32>,
    /// 依骨架手腕／手肘估算的候選 ROI 裁切框（即使 21 點尚未鎖定仍可於預覽顯示取樣範圍）
    candidate_roi: Option<((f32, f32), f32)>,
}

/// 單手的 21 點推論提示（手腕、手肘與上一幀掌長，供自適應裁切框使用）
#[derive(Clone, Copy)]
struct HandSideHint {
    /// 手腕（掌根）於畫面中的像素座標（`None` 代表該手不在畫面內）
    wrist: Option<(f32, f32)>,
    /// 手肘像素座標（用於把裁切中心往指尖方向推進，避免誤抓手肘）
    elbow: Option<(f32, f32)>,
    /// 上一幀掌長提示（像素），自適應裁切框邊長的首選依據
    size_hint: Option<f32>,
}

/// 送交獨立手部推論執行緒的工作（攜帶整幀 RGBA 與左右手提示）
struct HandInferenceJob {
    /// 640×480 RGBA 原始畫面（背景執行緒推論用）
    rgba: Vec<u8>,
    /// 左手推論提示
    left: HandSideHint,
    /// 右手推論提示
    right: HandSideHint,
}

/// 獨立手部推論執行緒回傳的左右手結果
struct HandInferenceResult {
    /// 左手分析結果（該幀推論失敗為 `None`）
    left: Option<HandAnalysis>,
    /// 右手分析結果
    right: Option<HandAnalysis>,
}

/// 手部推論管線：以獨立執行緒跑 21 點手部模型，
/// 讓 30fps 擷取迴圈不再被手部推論卡住（第 2 層第 10 項）
struct HandInferencePipeline {
    /// 工作佇列傳送端（無手部模型時為 `None`）
    job_tx: Option<Sender<HandInferenceJob>>,
    /// 結果接收端
    res_rx: Receiver<HandInferenceResult>,
    /// 是否有尚未回傳的推論工作（避免工作佇列堆積造成延遲不斷累加）
    pending: bool,
    /// 背景推論執行緒是否仍在運作
    alive: bool,
}

/// 啟動獨立手部推論執行緒並回傳管線（磁碟上無手部模型時回傳停用狀態）
fn spawn_hand_inference_thread() -> HandInferencePipeline {
    let (job_tx, job_rx) = mpsc::channel::<HandInferenceJob>();
    let (res_tx, res_rx) = mpsc::channel::<HandInferenceResult>();
    if !AiVisionEngine::hand_model_available() {
        return HandInferencePipeline {
            job_tx: None,
            res_rx,
            pending: false,
            alive: false,
        };
    }

    thread::spawn(move || {
        // 背景執行緒只載入手部模型（與擷取主執行緒共用同一個 ONNX Runtime 環境）
        let mut engine = AiVisionEngine::load_hand_only();
        if !engine.has_hand_landmarks() {
            return;
        }
        // 逐件取出工作並推論左右手，結果送回主執行緒（主執行緒以非阻塞方式收取）
        while let Ok(job) = job_rx.recv() {
            let left = job.left.wrist.and_then(|w| {
                engine.analyze_hand_roi(&job.rgba, w, job.left.elbow, job.left.size_hint)
            });
            let right = job.right.wrist.and_then(|w| {
                engine.analyze_hand_roi(&job.rgba, w, job.right.elbow, job.right.size_hint)
            });
            if res_tx.send(HandInferenceResult { left, right }).is_err() {
                break;
            }
        }
    });

    HandInferencePipeline {
        job_tx: Some(job_tx),
        res_rx,
        pending: false,
        alive: true,
    }
}

/// 將單手推論結果套用到該手狀態（套用滯回＋近幀多數決平滑；
/// 該幀推論失敗時清除狀態列，但保留掌長提示供下一幀自適應裁切框使用）
fn apply_hand_result(state: &mut HandSideState, res: Option<HandAnalysis>) {
    if let Some(mut ha) = res {
        // 套用滯回 + 近 5 幀多數決，消除「握拳／張開手掌／未分類」單幀抖動
        ha.gesture_name = state
            .smoother
            .push(ha.gesture_name, ha.fist_score, ha.open_score);
        state.palm_len = Some(ha.palm_len_px);
        state.analysis = Some(ha);
    } else {
        state.analysis = None;
    }
}

/// 非同步驅動左右手 21 點推論：收取背景執行緒結果、於偶數幀送出新工作，
/// 並回傳經 EMA 平滑後的左右手掌心座標（供九宮格與骨架疊加使用）
#[allow(clippy::too_many_arguments)]
fn pump_hand_tracking(
    pipeline: &mut HandInferencePipeline,
    rgba: &[u8],
    frame_seq_counter: u64,
    lh_px: Option<(f32, f32)>,
    le_px: Option<(f32, f32)>,
    rh_px: Option<(f32, f32)>,
    re_px: Option<(f32, f32)>,
    left: &mut HandSideState,
    right: &mut HandSideState,
) -> Option<(Option<(f32, f32)>, Option<(f32, f32)>)> {
    // 無手部模型（背景執行緒未啟動）時維持清空狀態，交由骨架外推掌心接手
    if !pipeline.alive {
        left.analysis = None;
        right.analysis = None;
        left.palm_len = None;
        right.palm_len = None;
        left.palm = PalmTracker::default();
        right.palm = PalmTracker::default();
        return None;
    }

    // 1. 非阻塞收取背景推論結果；取不到就沿用上一幀結果
    while let Ok(res) = pipeline.res_rx.try_recv() {
        pipeline.pending = false;
        // 該手手腕已離場時不採用舊結果，避免手離場後掌心又復活
        if rh_px.is_some() {
            apply_hand_result(right, res.right);
        }
        if lh_px.is_some() {
            apply_hand_result(left, res.left);
        }
    }

    // 2. 依骨架手腕更新候選 ROI；手腕離場時立即清除該手分析與掌長提示（另一手不受影響）
    right.candidate_roi =
        rh_px.map(|w| AiVisionEngine::compute_hand_roi_box(w, re_px, right.palm_len));
    left.candidate_roi =
        lh_px.map(|w| AiVisionEngine::compute_hand_roi_box(w, le_px, left.palm_len));
    if rh_px.is_none() {
        right.analysis = None;
        right.palm_len = None;
    }
    if lh_px.is_none() {
        left.analysis = None;
        left.palm_len = None;
    }

    // 3. 偶數幀且無在途工作時送出新推論（攜帶上一幀掌長作為自適應裁切框提示）；
    //    畫面尚未就緒時不送出，避免白拷一份空緩衝
    if !pipeline.pending
        && frame_seq_counter % 2 == 0
        && (lh_px.is_some() || rh_px.is_some())
        && rgba.len() == COLOR_WIDTH * COLOR_HEIGHT * 4
    {
        let job = HandInferenceJob {
            rgba: rgba.to_vec(),
            left: HandSideHint {
                wrist: lh_px,
                elbow: le_px,
                size_hint: left.palm_len,
            },
            right: HandSideHint {
                wrist: rh_px,
                elbow: re_px,
                size_hint: right.palm_len,
            },
        };
        let mut disconnected = false;
        if let Some(tx) = pipeline.job_tx.as_ref() {
            match tx.send(job) {
                Ok(()) => pipeline.pending = true,
                // 背景執行緒已結束（接收端被釋放）：停止後續送出，避免每 2 幀白拷一份畫面
                Err(_) => disconnected = true,
            }
        }
        if disconnected {
            pipeline.job_tx = None;
            pipeline.alive = false;
        }
    }

    // 4. 九宮格座標優先採用 21 點掌心（landmark 9）；若 21 點尚未鎖定但骨架已看到手腕，
    //    退回手腕沿前臂外推的掌心位置，避免格位長期停在 L:- R:-
    let fallback_palm = |wrist: Option<(f32, f32)>, elbow: Option<(f32, f32)>| -> Option<(f32, f32)> {
        let w = wrist?;
        Some(if let Some(e) = elbow {
            let dx = w.0 - e.0;
            let dy = w.1 - e.1;
            let len = (dx * dx + dy * dy).sqrt();
            if len >= 20.0 {
                (
                    (w.0 + (dx / len) * (len * 0.25).clamp(10.0, 26.0))
                        .clamp(0.0, COLOR_WIDTH as f32 - 1.0),
                    (w.1 + (dy / len) * (len * 0.25).clamp(10.0, 26.0))
                        .clamp(0.0, COLOR_HEIGHT as f32 - 1.0),
                )
            } else {
                w
            }
        } else {
            w
        })
    };
    let left_palm = left
        .analysis
        .as_ref()
        .map(|ha| ha.palm_center_px)
        .or_else(|| fallback_palm(lh_px, le_px));
    let right_palm = right
        .analysis
        .as_ref()
        .map(|ha| ha.palm_center_px)
        .or_else(|| fallback_palm(rh_px, re_px));
    let lv = left.palm.update(left_palm);
    let rv = right.palm.update(right_palm);
    Some((lv, rv))
}

/// 格式化單一手的手勢即時狀態列（含握拳／張開掌分數，便於現場調整判定門檻）
fn format_hand_status(ha: &HandAnalysis, side: &str, base: &str) -> String {
    let a = &ha.finger_angles_deg;
    let r = &ha.tip_to_wrist_ratio;
    let p = &ha.tip_to_wrist_px;
    format!(
        "{}手 {} ({:.0}%) 握:{:.2} 開:{:.2} ｜ {} ｜ 彎曲角(拇/食/中/無/小): {:.0}°/{:.0}°/{:.0}°/{:.0}°/{:.0}° ｜ 指尖→腕距: {:.2}x({:.0}px) / {:.2}x({:.0}px) / {:.2}x({:.0}px) / {:.2}x({:.0}px) / {:.2}x({:.0}px)",
        side,
        ha.gesture_name,
        ha.confidence * 100.0,
        ha.fist_score,
        ha.open_score,
        base,
        a[0], a[1], a[2], a[3], a[4],
        r[0], p[0], r[1], p[1], r[2], p[2], r[3], p[3], r[4], p[4]
    )
}

/// 由手部分析結果（或僅有候選 ROI 時）組裝單手診斷疊加資料（ROI 裁切框、21 點關鍵點與即時分數標籤）
fn build_hand_debug_side(state: &HandSideState) -> Option<HandDebugSide> {
    if let Some(ha) = state.analysis.as_ref() {
        Some(HandDebugSide {
            roi: Some(ha.roi),
            landmarks: ha.landmarks_px.iter().map(|p| (p[0], p[1])).collect(),
            label: format!(
                "{} {:.0}% 握:{:.2} 開:{:.2}",
                ha.gesture_name,
                ha.confidence * 100.0,
                ha.fist_score,
                ha.open_score
            ),
        })
    } else {
        state.candidate_roi.map(|roi| HandDebugSide {
            roi: Some(roi),
            landmarks: Vec::new(),
            label: "ROI 候選 (等待 21 點鎖定)".to_string(),
        })
    }
}

/// 統一派發已觸發的手勢／格子規則動作並寫入事件紀錄
#[allow(clippy::too_many_arguments)]
fn dispatch_triggered_gestures(
    triggered: Vec<(String, GestureAction)>,
    left_elbow_deg: f32,
    right_elbow_deg: f32,
    hand_span_m: f32,
    latest_head_x: f32,
    gestures: &GestureSettings,
    particles: &mut ParticleSystem,
    effects: &mut EffectSettings,
    ui_action_tx: &Sender<TrayAction>,
    shared: &Arc<Mutex<SharedState>>,
    ctx: &egui::Context,
) {
    for (g_name, action) in triggered {
        match action {
            GestureAction::None => {}
            GestureAction::Particles(kind) => {
                particles.spawn_burst(kind, 14);
            }
            GestureAction::LightningStrike => {
                particles.trigger_lightning(latest_head_x);
            }
            GestureAction::EnergySword => {
                particles.trigger_sword();
            }
            GestureAction::PlaqueHaoBangBang => {
                particles.trigger_plaque();
            }
            GestureAction::FlameAura => {
                particles.trigger_flame_aura();
            }
            GestureAction::BasketballShot => {
                particles.trigger_basketball_shot();
            }
            GestureAction::BoxingGloves => {
                particles.trigger_boxing_gloves();
            }
            GestureAction::Kamehameha => {
                particles.trigger_kamehameha();
            }
            GestureAction::VolumeUp
            | GestureAction::VolumeDown
            | GestureAction::VolumeMute
            | GestureAction::MediaPlayPause
            | GestureAction::MediaNextTrack
            | GestureAction::MediaPrevTrack
            | GestureAction::Screenshot
            | GestureAction::SpaceKey => {
                trigger_system_key_action(action);
            }
            GestureAction::CustomSystemEvent(id) => {
                if let Some(ev) = gestures.custom_system_events.iter().find(|e| e.id == id) {
                    launch_custom_system_event(&ev.app_path);
                }
            }
            GestureAction::ToggleAwayMask => {
                let _ = ui_action_tx.send(TrayAction::ToggleAwayMask);
            }
            GestureAction::ToggleMirror => {
                let _ = ui_action_tx.send(TrayAction::ToggleMirror);
            }
            GestureAction::NextStyleFilter => {
                let all = StyleFilter::all_with_labels();
                let cur_idx = all
                    .iter()
                    .position(|(f, _)| *f == effects.style_filter)
                    .unwrap_or(0);
                let next_filter = all[(cur_idx + 1) % all.len()].0;
                effects.style_filter = next_filter;
            }
        }
        let action_label = action.label_with_custom(&gestures.custom_system_events);
        if let Ok(mut st) = shared.lock() {
            st.last_gesture_event = format!("已觸發「{}」→ {}", g_name, action_label);
            push_ai_log(
                &mut st,
                format!(
                    "【身體手勢】{} → {} ｜ 左肘:{:.0}° 右肘:{:.0}° 雙手距:{:.2}m",
                    g_name, action_label, left_elbow_deg, right_elbow_deg, hand_span_m
                ),
            );
        }
        ctx.request_repaint();
        // 每幀最多僅觸發單一事件，避免同幀多個手勢／規則連環觸發
        break;
    }
}

/// 當全身 7 個關鍵點未齊全（例如僅舉起單手、另一手離開畫面）時，仍以獨立手部偵測持續追蹤掌心與格子規則
#[allow(clippy::too_many_arguments)]
fn update_partial_hand_tracking_and_triggers(
    lh_px: Option<(f32, f32)>,
    rh_px: Option<(f32, f32)>,
    re_px: Option<(f32, f32)>,
    verified_palms: Option<(Option<(f32, f32)>, Option<(f32, f32)>)>,
    recognizer: &mut GestureRecognizer,
    gestures: &GestureSettings,
    particles: &mut ParticleSystem,
    effects: &mut EffectSettings,
    ui_action_tx: &Sender<TrayAction>,
    shared: &Arc<Mutex<SharedState>>,
    ctx: &egui::Context,
    latest_head_x: f32,
    live_grid_ctx: GridLiveContext<'_>,
    skeleton_overlay: &mut SkeletonOverlayInput,
) {
    // 模型驗證後的掌心優先；單手暫時失效時個別退回骨架手腕座標，避免另一手跟著失效
    let (left_palm_px, right_palm_px) = match verified_palms {
        Some((lp, rp)) => (lp.or(lh_px), rp.or(rh_px)),
        None => (lh_px, rh_px),
    };
    *skeleton_overlay = SkeletonOverlayInput {
        right_hand_px: rh_px,
        right_elbow_px: re_px,
        left_hand_px: lh_px,
        left_palm_px,
        right_palm_px,
        hands_above_head: false,
        hand_span_m: 0.0,
    };

    if particles.has_active_effect() {
        recognizer.reset_hold_timers();
        return;
    }

    let triggered =
        recognizer.update_grid_rules(left_palm_px, right_palm_px, live_grid_ctx, gestures);
    dispatch_triggered_gestures(
        triggered,
        0.0,
        0.0,
        0.0,
        latest_head_x,
        gestures,
        particles,
        effects,
        ui_action_tx,
        shared,
        ctx,
    );
}

/// 統一處理 Kinect 或 AI 2D 骨架投影追蹤、手勢識別與對應動作派發
#[allow(clippy::too_many_arguments)]
fn update_skeleton_tracking_and_triggers(
    skel: &SkeletonSnapshot,
    mirror: bool,
    verified_palms: Option<(Option<(f32, f32)>, Option<(f32, f32)>)>,
    recognizer: &mut GestureRecognizer,
    gestures: &GestureSettings,
    particles: &mut ParticleSystem,
    effects: &mut EffectSettings,
    ui_action_tx: &Sender<TrayAction>,
    shared: &Arc<Mutex<SharedState>>,
    ctx: &egui::Context,
    latest_head_x: &mut f32,
    live_grid_ctx: GridLiveContext<'_>,
    skeleton_overlay: &mut SkeletonOverlayInput,
) {
    *latest_head_x = project_joint_to_color_px(skel.head, mirror)
        .map(|(x, _)| x)
        .unwrap_or(320.0);
    let rh_px = project_joint_to_color_px(skel.hand_right, mirror);
    let re_px = project_joint_to_color_px(skel.elbow_right, mirror);
    let lh_px = project_joint_to_color_px(skel.hand_left, mirror);
    // 若已透過 21 點手部模型確認真實手掌／拳頭，優先採用模型驗證後的掌心座標（避免小手臂誤判）；
    // 該手模型暫時失效時，單獨退回骨架外推掌心，不讓另一隻手也跟著失去座標
    let (left_palm_px, right_palm_px) = match verified_palms {
        Some((lp, rp)) => (
            lp.or_else(|| project_palm_to_color_px(skel.hand_left, skel.elbow_left, mirror)),
            rp.or_else(|| project_palm_to_color_px(skel.hand_right, skel.elbow_right, mirror)),
        ),
        None => (
            project_palm_to_color_px(skel.hand_left, skel.elbow_left, mirror),
            project_palm_to_color_px(skel.hand_right, skel.elbow_right, mirror),
        ),
    };
    let dx = skel.hand_left.x - skel.hand_right.x;
    let dy = skel.hand_left.y - skel.hand_right.y;
    let dz = skel.hand_left.z - skel.hand_right.z;
    let hand_span_m = (dx * dx + dy * dy + dz * dz).sqrt();
    let hands_above_head =
        skel.hand_left.y >= skel.head.y - 0.08 && skel.hand_right.y >= skel.head.y - 0.08;

    *skeleton_overlay = SkeletonOverlayInput {
        right_hand_px: rh_px,
        right_elbow_px: re_px,
        left_hand_px: lh_px,
        left_palm_px,
        right_palm_px,
        hands_above_head,
        hand_span_m,
    };

    // 若目前有任何畫面特效正在進行中，全域鎖定並重置手勢計時器，待特效結束後才允許觸發新事件
    if particles.has_active_effect() {
        recognizer.reset_hold_timers();
        return;
    }

    let (left_elbow_deg, right_elbow_deg) = compute_elbow_angles_deg(skel);
    let mut triggered =
        recognizer.update_grid_rules(left_palm_px, right_palm_px, live_grid_ctx, gestures);
    if triggered.is_empty() {
        triggered = recognizer.update(skel, gestures);
    }
    dispatch_triggered_gestures(
        triggered,
        left_elbow_deg,
        right_elbow_deg,
        hand_span_m,
        *latest_head_x,
        gestures,
        particles,
        effects,
        ui_action_tx,
        shared,
        ctx,
    );
}

/// 啟動專責管理攝影機來源、`EffectsProcessor`、手勢粒子與 `VirtualCameraSession` 的背景執行緒
#[allow(clippy::too_many_arguments)]
fn spawn_capture_worker(
    ctx: egui::Context,
    shared: Arc<Mutex<SharedState>>,
    mirror_flag: Arc<AtomicBool>,
    initial_effects: EffectSettings,
    initial_gestures: GestureSettings,
    initial_avatar: AvatarSettings,
    auto_start_vcam: bool,
    initial_auto_tilt: bool,
    rx: Receiver<WorkerCommand>,
    ui_action_tx: Sender<TrayAction>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        // 嘗試載入 Kinect10.dll；若另一台電腦沒有安裝 Kinect SDK，也完全不會報錯，自動使用一般 Webcam
        let kinect_runtime = KinectRuntime::load().ok();

        let mut active_capture: Option<ActiveCapture<'_>> = None;
        let mut vcam: Option<VirtualCameraSession> = None;
        let mut effects = initial_effects;
        let mut gestures = initial_gestures;
        let mut avatar = initial_avatar;
        let mut processor = EffectsProcessor::new();
        let mut avatar_processor = AvatarProcessor::new();
        let mut recognizer = GestureRecognizer::new();
        let mut particles = ParticleSystem::new();

        // 若設定中已有自訂背景圖片路徑，啟動時先預載
        if !effects.custom_bg_path.trim().is_empty() {
            if let Err(e) = processor.load_custom_background(Path::new(&effects.custom_bg_path)) {
                if let Ok(mut st) = shared.lock() {
                    st.bg_load_status = e;
                }
            }
        }
        // 若設定中已有自訂虛擬角色頭像 PNG，啟動時先預載
        if !avatar.custom_head_png.trim().is_empty() {
            if let Err(e) =
                avatar_processor.load_custom_head_png(Path::new(&avatar.custom_head_png))
            {
                if let Ok(mut st) = shared.lock() {
                    st.avatar_status = e;
                }
            }
        }
        // 若設定中已有 3D VRM/GLB 模型路徑，啟動時先預載；否則依內建 3D 款式準備
        if !avatar.vrm_model_path.trim().is_empty() {
            let res = avatar_processor.load_vrm_or_glb(Path::new(&avatar.vrm_model_path));
            if let Ok(mut st) = shared.lock() {
                st.avatar_status = match res {
                    Ok(msg) => msg,
                    Err(e) => e,
                };
            }
        } else if avatar.builtin_3d_model
            != kinect_tilt::avatar_3d::Builtin3DModelKind::CyberGuardian
        {
            let _ = avatar_processor.reset_builtin_3d_model(avatar.builtin_3d_model);
        }

        let mut pending_angle: Option<i32> = None;
        let mut auto_tilt = initial_auto_tilt;
        let mut off_center_since: Option<Instant> = None;
        let mut capture_bg_next_frame = false;
        let mut last_motor_move: Option<Instant> = None;
        let mut last_telemetry = Instant::now() - Duration::from_secs(10);
        let mut fps_window_start = Instant::now();
        let mut fps_frame_count: u32 = 0;
        let mut frame_seq_counter: u64 = 0;
        let mut local_rgba: Vec<u8> = Vec::with_capacity(COLOR_WIDTH * COLOR_HEIGHT * 4);
        let mut depth_mask_buf: Vec<u8> = vec![0u8; COLOR_WIDTH * COLOR_HEIGHT];
        let mut ai_engine = AiVisionEngine::load_default_without_hand();
        let mut latest_ai_skeleton: Option<SkeletonSnapshot> = None;
        let mut latest_kinect_avatar_pose = AvatarPoseInput::default();

        // 探索所有攝影機並自動連線第一個可用來源
        let sources = discover_sources(kinect_runtime.as_ref());
        let mut current_source = sources.first().cloned();
        if let Ok(mut st) = shared.lock() {
            st.available_sources = sources;
            st.selected_source = current_source.clone();
            st.has_ai_seg = ai_engine.has_segmentation();
            st.has_ai_pose = ai_engine.has_pose();
        }
        if let Some(src) = current_source.as_ref() {
            connect_source(
                src,
                kinect_runtime.as_ref(),
                &mut active_capture,
                &shared,
                &ctx,
            );
        } else if let Ok(mut st) = shared.lock() {
            st.connection = ConnectionState::NotFound;
            st.last_message = "偵測不到 Kinect 或任何一般 Webcam，請接上攝影機後點「重新掃描」".to_string();
        }
        ctx.request_repaint();

        if auto_start_vcam && registered_vcam_dll_path().is_some() {
            start_vcam_session(&mut vcam, &shared, &ctx);
        }

        // 追蹤最新一幀投影至彩色影像像素的骨架關節座標（供長劍追蹤、投籃互動、手指關節 LOG 與落雷定位）
        let mut skeleton_overlay = SkeletonOverlayInput::default();
        let mut latest_head_x: f32 = 320.0;
        let mut latest_arm_pose: Option<ArmPoseAnalysis> = None;
        // 左／右手各自的手勢平滑、掌心追蹤與最新分析（避免右手結果覆蓋左手）
        let mut left_hand = HandSideState::default();
        let mut right_hand = HandSideState::default();
        // 獨立手部推論執行緒（第 2 層）：把 21 點手部模型推論移出 30fps 擷取迴圈
        let mut hand_pipeline = spawn_hand_inference_thread();
        // Kinect 骨架診斷文字（骨架未偵測時於狀態列顯示具體原因，便於現場排除）
        let mut kinect_skel_diag: Option<String> = None;
        // 最近一次成功的 Kinect 骨架與其時間（單幀讀取失敗時短暫沿用，避免狀態列與格位閃爍）
        let mut last_kinect_skel: Option<(SkeletonSnapshot, Instant)> = None;
        let mut last_logged_arm_pose = String::new();
        let mut last_arm_log_at = Instant::now() - Duration::from_secs(10);
        let mut last_grid_cells: (Option<usize>, Option<usize>) = (None, None);
        // 左／右手各自記錄最近已輸出 LOG 的手勢名稱與時間（避免雙手交替時刷屏）
        let mut last_logged_finger_gesture = (String::new(), String::new());
        let mut last_finger_log_at = (Instant::now() - Duration::from_secs(10), Instant::now() - Duration::from_secs(10));
        let mut latest_face_expr: Option<kinect_tilt::ai_vision::FaceExpressionAnalysis> = None;

        loop {
            let cmd = if active_capture.is_some() {
                rx.try_recv().ok()
            } else {
                rx.recv_timeout(Duration::from_millis(80)).ok()
            };

            if let Some(command) = cmd {
                match command {
                    WorkerCommand::RefreshSources => {
                        let updated = discover_sources(kinect_runtime.as_ref());
                        if current_source
                            .as_ref()
                            .is_none_or(|cur| !updated.contains(cur))
                        {
                            current_source = updated.first().cloned();
                        }
                        if let Ok(mut st) = shared.lock() {
                            st.available_sources = updated;
                            st.selected_source = current_source.clone();
                        }
                        if active_capture.is_none() {
                            if let Some(src) = current_source.as_ref() {
                                connect_source(
                                    src,
                                    kinect_runtime.as_ref(),
                                    &mut active_capture,
                                    &shared,
                                    &ctx,
                                );
                            }
                        }
                        ctx.request_repaint();
                    }
                    WorkerCommand::SelectSource(new_src) => {
                        pending_angle = None;
                        off_center_since = None;
                        active_capture = None;
                        processor.clear_depth_mask();
                        current_source = Some(new_src.clone());
                        if let Ok(mut st) = shared.lock() {
                            st.selected_source = Some(new_src.clone());
                            st.actual_angle = None;
                            st.head_offset_deg = None;
                            st.accelerometer = None;
                            st.motor_moving = false;
                        }
                        connect_source(
                            &new_src,
                            kinect_runtime.as_ref(),
                            &mut active_capture,
                            &shared,
                            &ctx,
                        );
                        fps_window_start = Instant::now();
                        fps_frame_count = 0;
                    }
                    WorkerCommand::Connect => {
                        pending_angle = None;
                        if let Some(src) = current_source.as_ref() {
                            connect_source(
                                src,
                                kinect_runtime.as_ref(),
                                &mut active_capture,
                                &shared,
                                &ctx,
                            );
                        }
                        fps_window_start = Instant::now();
                        fps_frame_count = 0;
                    }
                    WorkerCommand::Release => {
                        pending_angle = None;
                        active_capture = None;
                        if let Ok(mut st) = shared.lock() {
                            st.connection = ConnectionState::Released;
                            st.motor_moving = false;
                            st.target_angle = None;
                            st.fps = 0.0;
                            st.last_message = "已釋放目前攝影機裝置".to_string();
                        }
                        ctx.request_repaint();
                    }
                    WorkerCommand::SetAngle(angle) => {
                        let clamped = angle.clamp(ELEVATION_MIN, ELEVATION_MAX);
                        pending_angle = Some(clamped);
                        if let Ok(mut st) = shared.lock() {
                            st.target_angle = Some(clamped);
                        }
                    }
                    WorkerCommand::SetAutoTilt(enabled) => {
                        auto_tilt = enabled;
                        off_center_since = None;
                    }
                    WorkerCommand::UpdateEffects(new_effects) => {
                        effects = new_effects;
                    }
                    WorkerCommand::UpdateGestures(new_gestures) => {
                        gestures = new_gestures;
                    }
                    WorkerCommand::UpdateAvatar(new_avatar) => {
                        avatar = new_avatar;
                    }
                    WorkerCommand::LoadCustomAvatarHead(path_str) => {
                        let status = if path_str.trim().is_empty() {
                            avatar_processor.clear_custom_head();
                            "已清除自訂頭像".to_string()
                        } else {
                            match avatar_processor.load_custom_head_png(Path::new(&path_str)) {
                                Ok(()) => "✓ 已成功載入自訂 PNG 頭像！".to_string(),
                                Err(e) => e,
                            }
                        };
                        if let Ok(mut st) = shared.lock() {
                            st.avatar_status = status;
                        }
                        ctx.request_repaint();
                    }
                    WorkerCommand::LoadVrmModel(path_str) => {
                        let status = if path_str.trim().is_empty() {
                            avatar_processor.reset_builtin_3d_model(avatar.builtin_3d_model)
                        } else {
                            match avatar_processor.load_vrm_or_glb(Path::new(&path_str)) {
                                Ok(msg) => msg,
                                Err(e) => e,
                            }
                        };
                        if let Ok(mut st) = shared.lock() {
                            st.avatar_status = status;
                        }
                        ctx.request_repaint();
                    }
                    WorkerCommand::SelectBuiltin3DModel(kind) => {
                        avatar.builtin_3d_model = kind;
                        let status = avatar_processor.reset_builtin_3d_model(kind);
                        if let Ok(mut st) = shared.lock() {
                            st.avatar_status = status;
                        }
                        ctx.request_repaint();
                    }
                    WorkerCommand::SpawnParticles(kind) => {
                        particles.spawn_burst(kind, 12);
                    }
                    WorkerCommand::TriggerLightning => {
                        particles.trigger_lightning(latest_head_x);
                    }
                    WorkerCommand::TriggerSword => {
                        particles.trigger_sword();
                    }
                    WorkerCommand::TriggerPlaque => {
                        particles.trigger_plaque();
                    }
                    WorkerCommand::TriggerFlameAura => {
                        particles.trigger_flame_aura();
                    }
                    WorkerCommand::TriggerBasketballShot => {
                        particles.trigger_basketball_shot();
                    }
                    WorkerCommand::TriggerBoxingGloves => {
                        particles.trigger_boxing_gloves();
                    }
                    WorkerCommand::TriggerKamehameha => {
                        particles.trigger_kamehameha();
                    }
                    WorkerCommand::CaptureCustomPoseFeature => {
                        let feat = match active_capture.as_ref() {
                            Some(ActiveCapture::Kinect(s)) => {
                                s.read_primary_skeleton().map(|sk| extract_pose_feature(&sk))
                            }
                            Some(ActiveCapture::Webcam(_)) => {
                                latest_ai_skeleton.as_ref().map(extract_pose_feature)
                            }
                            None => None,
                        };
                        if let Ok(mut st) = shared.lock() {
                            st.captured_pose_feature = feat;
                            if feat.is_none() {
                                st.last_gesture_event =
                                    "錄製失敗：未偵測到完整上半身骨架，請面向鏡頭".to_string();
                            }
                        }
                        ctx.request_repaint();
                    }
                    WorkerCommand::CaptureBackground => {
                        capture_bg_next_frame = true;
                    }
                    WorkerCommand::ClearBackground => {
                        processor.clear_captured_background();
                        if let Ok(mut st) = shared.lock() {
                            st.has_captured_bg = false;
                            st.bg_load_status = "已清除參考背景".to_string();
                        }
                        ctx.request_repaint();
                    }
                    WorkerCommand::LoadCustomBg(path_str) => {
                        let status = match processor.load_custom_background(Path::new(&path_str)) {
                            Ok(()) => "已成功載入自訂背景（圖片 / MP4 影片）！".to_string(),
                            Err(e) => e,
                        };
                        if let Ok(mut st) = shared.lock() {
                            st.bg_load_status = status;
                        }
                        ctx.request_repaint();
                    }
                    WorkerCommand::StartVirtualCam => {
                        if vcam.is_none() {
                            start_vcam_session(&mut vcam, &shared, &ctx);
                        }
                    }
                    WorkerCommand::StopVirtualCam => {
                        vcam = None;
                        if let Ok(mut st) = shared.lock() {
                            st.vcam_state = VCamState::Stopped;
                            st.vcam_message = "已停止虛擬鏡頭輸出".to_string();
                        }
                        ctx.request_repaint();
                    }
                    WorkerCommand::Shutdown => {
                        drop(vcam);
                        drop(active_capture);
                        break;
                    }
                }
            }

            // 僅在目前來源為 Kinect 時處理馬達俯仰角調整
            if let (Some(target), Some(ActiveCapture::Kinect(s))) =
                (pending_angle, active_capture.as_mut())
            {
                let can_move = match last_motor_move {
                    None => true,
                    Some(prev) => prev.elapsed() >= MOTOR_COOLDOWN,
                };

                if can_move {
                    pending_angle = None;
                    if let Ok(mut st) = shared.lock() {
                        st.motor_moving = true;
                        st.last_message = format!("正在將 Kinect 調整至 {}°...", target);
                    }
                    ctx.request_repaint();

                    match s.set_elevation_angle(target) {
                        Ok(applied) => {
                            let now = Instant::now();
                            last_motor_move = Some(now);
                            let actual = s.get_elevation_angle().ok();
                            if let Ok(mut st) = shared.lock() {
                                st.motor_moving = false;
                                st.cooldown_until = Some(now + MOTOR_COOLDOWN);
                                if let Some(a) = actual {
                                    st.actual_angle = Some(a);
                                }
                                st.last_message = format!("已調整至目標 {}°", applied);
                            }
                        }
                        Err(err) => {
                            let now = Instant::now();
                            last_motor_move = Some(now);
                            if let Ok(mut st) = shared.lock() {
                                st.motor_moving = false;
                                st.cooldown_until = Some(now + MOTOR_COOLDOWN);
                                st.last_message = err;
                            }
                        }
                    }
                    ctx.request_repaint();
                }
            }

            // 依目前來源讀取 640x480 RGBA8 影格（若啟動虛擬背景或火焰鬥氣則同步取得前景輪廓遮罩）
            let mut has_hw_fg_mask = false;
            let read_outcome = match active_capture.as_mut() {
                Some(ActiveCapture::Kinect(s)) => {
                    let mirror = mirror_flag.load(Ordering::Relaxed);
                    let got_color = s.read_color_frame_rgba(33, mirror, &mut local_rgba);
                    let need_hw_mask = (effects.virtual_bg != VirtualBgMode::Off
                        && effects.use_kinect_depth_bg)
                        || particles.has_active_flame_aura();
                    if matches!(got_color, Ok(true)) && need_hw_mask {
                        if s.read_depth_foreground_mask(
                            effects.kinect_depth_max_mm,
                            mirror,
                            &mut depth_mask_buf,
                        ) && depth_mask_buf.iter().filter(|&&m| m >= 135).take(64).count() >= 64
                        {
                            has_hw_fg_mask = true;
                            if effects.virtual_bg != VirtualBgMode::Off && effects.use_kinect_depth_bg
                            {
                                processor.set_depth_mask(&depth_mask_buf);
                            }
                        }
                    }
                    got_color
                }
                Some(ActiveCapture::Webcam(cam)) => {
                    let mirror = mirror_flag.load(Ordering::Relaxed);
                    let res = cam.read_frame_rgba(mirror, &mut local_rgba);
                    if matches!(res, Ok(false)) {
                        thread::sleep(Duration::from_millis(8));
                    }
                    res
                }
                None => continue,
            };

            match read_outcome {
                Ok(true) => {
                    // 若使用者剛按下「擷取空白背景」，於套用特效前先存下原始參考背景
                    if capture_bg_next_frame {
                        capture_bg_next_frame = false;
                        processor.set_captured_background(&local_rgba);
                        if let Ok(mut st) = shared.lock() {
                            st.has_captured_bg = true;
                            st.bg_load_status = "已擷取空白背景，現在坐回畫面即可去背！".to_string();
                        }
                    }

                    // 一般 Webcam（或 Kinect 關閉硬體深度／近距離未鎖定深度玩家遮罩時）自動使用 ONNX AI 人像去背
                    let is_webcam = matches!(active_capture.as_ref(), Some(ActiveCapture::Webcam(_)));
                    let using_hw_depth = has_hw_fg_mask
                        && !is_webcam
                        && effects.virtual_bg != VirtualBgMode::Off
                        && effects.use_kinect_depth_bg;
                    let mut has_fg_mask = has_hw_fg_mask;
                    if !using_hw_depth {
                        let need_ai_bg = effects.virtual_bg != VirtualBgMode::Off
                            && (effects.use_ai_bg || (!is_webcam && effects.use_kinect_depth_bg));
                        let need_aura_mask = !has_fg_mask
                            && (particles.has_active_flame_aura()
                                || AvatarProcessor::needs_fg_mask(&avatar));
                        if (need_ai_bg || need_aura_mask)
                            && ai_engine.has_segmentation()
                            && ai_engine.segment_foreground(&local_rgba, &mut depth_mask_buf)
                        {
                            has_fg_mask = true;
                            if need_ai_bg {
                                processor.set_depth_mask(&depth_mask_buf);
                            } else {
                                processor.clear_depth_mask();
                            }
                        } else {
                            processor.clear_depth_mask();
                        }
                    }

                    frame_seq_counter = frame_seq_counter.wrapping_add(1);
                    let kinect_has_skel = !is_webcam
                        && last_kinect_skel
                            .as_ref()
                            .is_some_and(|(_, t)| t.elapsed() < Duration::from_millis(350));
                    let use_ai_vision = is_webcam || !kinect_has_skel;
                    if use_ai_vision {
                        let need_pose = gestures.enabled || avatar.enabled;
                        if need_pose && ai_engine.has_pose() {
                            let mirror = mirror_flag.load(Ordering::Relaxed);
                            latest_ai_skeleton = ai_engine.estimate_skeleton(&local_rgba, mirror);
                            if !is_webcam {
                                latest_kinect_avatar_pose = ai_engine.latest_avatar_pose();
                            }
                            if let Some(skel) = latest_ai_skeleton.as_ref() {
                                latest_arm_pose = Some(classify_arm_poses(skel));
                                let rh_px = project_joint_to_color_px(skel.hand_right, mirror);
                                let re_px = project_joint_to_color_px(skel.elbow_right, mirror);
                                let lh_px = project_joint_to_color_px(skel.hand_left, mirror);
                                let le_px = project_joint_to_color_px(skel.elbow_left, mirror);
                                let verified_palms = pump_hand_tracking(
                                    &mut hand_pipeline,
                                    &local_rgba,
                                    frame_seq_counter,
                                    lh_px,
                                    le_px,
                                    rh_px,
                                    re_px,
                                    &mut left_hand,
                                    &mut right_hand,
                                );
                                let live_grid_ctx = GridLiveContext {
                                    left_gesture: left_hand.analysis.as_ref().map(|h| h.gesture_name),
                                    right_gesture: right_hand.analysis.as_ref().map(|h| h.gesture_name),
                                    face_expr: latest_face_expr.as_ref().map(|fe| fe.expression_name),
                                };
                                update_skeleton_tracking_and_triggers(
                                    skel,
                                    mirror,
                                    verified_palms,
                                    &mut recognizer,
                                    &gestures,
                                    &mut particles,
                                    &mut effects,
                                    &ui_action_tx,
                                    &shared,
                                    &ctx,
                                    &mut latest_head_x,
                                    live_grid_ctx,
                                    &mut skeleton_overlay,
                                );
                            } else {
                                // 若僅舉起單手（另一手離開畫面或被遮擋），仍沿用獨立關節與 21 點手部模型持續追蹤掌心
                                latest_arm_pose = None;
                                let pose = ai_engine.latest_avatar_pose();
                                let verified_palms = pump_hand_tracking(
                                    &mut hand_pipeline,
                                    &local_rgba,
                                    frame_seq_counter,
                                    pose.hand_left_px,
                                    pose.elbow_left_px,
                                    pose.hand_right_px,
                                    pose.elbow_right_px,
                                    &mut left_hand,
                                    &mut right_hand,
                                );
                                let live_grid_ctx = GridLiveContext {
                                    left_gesture: left_hand.analysis.as_ref().map(|h| h.gesture_name),
                                    right_gesture: right_hand.analysis.as_ref().map(|h| h.gesture_name),
                                    face_expr: latest_face_expr.as_ref().map(|fe| fe.expression_name),
                                };
                                update_partial_hand_tracking_and_triggers(
                                    pose.hand_left_px,
                                    pose.hand_right_px,
                                    pose.elbow_right_px,
                                    verified_palms,
                                    &mut recognizer,
                                    &gestures,
                                    &mut particles,
                                    &mut effects,
                                    &ui_action_tx,
                                    &shared,
                                    &ctx,
                                    latest_head_x,
                                    live_grid_ctx,
                                    &mut skeleton_overlay,
                                );
                            }
                        } else {
                            latest_ai_skeleton = None;
                            latest_arm_pose = None;
                            // 手勢與虛擬角色皆未開啟時，清空左右手分析與掌心追蹤狀態
                            left_hand = HandSideState::default();
                            right_hand = HandSideState::default();
                            skeleton_overlay = SkeletonOverlayInput::default();
                            // 即使手勢與虛擬角色皆未開啟，仍於偶數幀估測頭部座標以維持即時臉部表情辨識
                            if frame_seq_counter % 2 == 0
                                && ai_engine.has_pose()
                                && ai_engine.has_face_landmarks()
                            {
                                let mirror = mirror_flag.load(Ordering::Relaxed);
                                let _ = ai_engine.estimate_skeleton(&local_rgba, mirror);
                                if !is_webcam {
                                    latest_kinect_avatar_pose = ai_engine.latest_avatar_pose();
                                }
                            }
                        }
                    }

                    // MediaPipe 478 點臉部表情推論（於去背／虛擬角色遮蓋臉部之前，直接從原始攝影機影像擷取）
                    if frame_seq_counter % 2 == 0 && ai_engine.has_face_landmarks() {
                        let face_pose = if is_webcam {
                            ai_engine.latest_avatar_pose()
                        } else {
                            latest_kinect_avatar_pose
                        };
                        if let Some(hpx) = face_pose.head_px {
                            latest_face_expr = ai_engine.analyze_face_roi(
                                &local_rgba,
                                hpx,
                                face_pose.shoulder_width_px.max(110.0),
                            );
                        }
                    }
                    avatar_processor.set_face_bounds(latest_face_expr.as_ref().map(|fe| {
                        (
                            fe.face_center_px,
                            fe.face_rx_px,
                            fe.face_ry_px,
                            fe.chin_y_px,
                        )
                    }));

                    processor.process_in_place(&mut local_rgba, &effects, frame_seq_counter);

                    // 套用「虛擬角色」引擎（輪廓材質變身、影分身、全身偶替身、AR 換裝與動態頭套）
                    if avatar.enabled {
                        let pose_input = if is_webcam {
                            // 直接採用逐關節獨立追蹤的 2D 骨架（即使單手未入鏡，頭部/肩膀/另一手仍即時跟隨動作）
                            ai_engine.latest_avatar_pose()
                        } else {
                            // Kinect 硬體模式亦採用全域逐關節 2D 投影座標
                            latest_kinect_avatar_pose
                        };
                        // 優先採用右手手勢，右手未偵測時改用左手（兩手狀態各自獨立維護）
                        let hand_gest = right_hand
                            .analysis
                            .as_ref()
                            .or(left_hand.analysis.as_ref())
                            .map(|h| h.gesture_name);
                        let bg_ref = if effects.virtual_bg == VirtualBgMode::BokehBlur {
                            processor.active_bg_rgba(VirtualBgMode::Off)
                        } else {
                            processor.active_bg_rgba(effects.virtual_bg)
                        };
                        avatar_processor.apply_in_place(
                            &mut local_rgba,
                            if has_fg_mask {
                                Some(depth_mask_buf.as_slice())
                            } else {
                                None
                            },
                            bg_ref,
                            pose_input,
                            hand_gest,
                            &avatar,
                        );
                    }

                    // 若啟用全身虛擬角色，火焰氣場等輪廓特效改為貼合虛擬角色輪廓而非真人本體
                    let effect_fg_mask = if avatar.enabled {
                        avatar_processor.active_silhouette_mask().or_else(|| {
                            if has_fg_mask {
                                Some(depth_mask_buf.as_slice())
                            } else {
                                None
                            }
                        })
                    } else if has_fg_mask {
                        Some(depth_mask_buf.as_slice())
                    } else {
                        None
                    };

                    // 若啟用全身虛擬角色（或頭套＋換裝聯動替身），光劍／拳套／波動氣功／籃球等特效亦同步對齊虛擬角色手部與肘部座標
                    let effect_overlay = if avatar.enabled {
                        if let Some(av_pose) = avatar_processor.active_skeleton_pose() {
                            if let Some((hx, _)) = av_pose.head_px {
                                latest_head_x = hx;
                            }
                            SkeletonOverlayInput {
                                right_hand_px: av_pose.hand_right_px.or(skeleton_overlay.right_hand_px),
                                right_elbow_px: av_pose
                                    .elbow_right_px
                                    .or(skeleton_overlay.right_elbow_px),
                                left_hand_px: av_pose.hand_left_px.or(skeleton_overlay.left_hand_px),
                                left_palm_px: skeleton_overlay
                                    .left_palm_px
                                    .and(av_pose.hand_left_px),
                                right_palm_px: skeleton_overlay
                                    .right_palm_px
                                    .and(av_pose.hand_right_px),
                                hands_above_head: skeleton_overlay.hands_above_head,
                                hand_span_m: skeleton_overlay.hand_span_m,
                            }
                        } else {
                            skeleton_overlay
                        }
                    } else {
                        skeleton_overlay
                    };

                    particles.update_and_render(
                        &mut local_rgba,
                        effect_overlay,
                        effect_fg_mask,
                    );

                    if let Some(session) = vcam.as_ref() {
                        session.push_rgba_frame(&local_rgba);
                    }

                    fps_frame_count += 1;
                    let elapsed = fps_window_start.elapsed().as_secs_f32();
                    let current_fps = if elapsed >= 0.8 {
                        let fps = fps_frame_count as f32 / elapsed;
                        fps_window_start = Instant::now();
                        fps_frame_count = 0;
                        Some(fps)
                    } else {
                        None
                    };

                    if let Ok(mut st) = shared.lock() {
                        st.frame_rgba.resize(local_rgba.len(), 255);
                        st.frame_rgba.copy_from_slice(&local_rgba);
                        st.frame_seq = st.frame_seq.wrapping_add(1);
                        if let Some(fps) = current_fps {
                            st.fps = fps;
                        }

                        // 更新即時手臂／手指關節／九宮格掌心或拳頭位置遙測列與 LOG 紀錄
                        st.preview_left_palm_px = skeleton_overlay.left_palm_px;
                        st.preview_right_palm_px = skeleton_overlay.right_palm_px;

                        // 組裝手部偵測診斷疊加資料（僅在開啟診斷層時才配置，避免無謂記憶體配置）
                        st.hand_debug = if st.hand_debug_overlay {
                            Some(HandDebugFrame {
                                left: build_hand_debug_side(&left_hand),
                                right: build_hand_debug_side(&right_hand),
                            })
                        } else {
                            None
                        };
                        let left_cell = skeleton_overlay.left_palm_px.map(px_to_grid_cell);
                        let right_cell = skeleton_overlay.right_palm_px.map(px_to_grid_cell);
                        if (left_cell.is_some() || right_cell.is_some())
                            && (left_cell, right_cell) != last_grid_cells
                        {
                            last_grid_cells = (left_cell, right_cell);
                            let mut parts = Vec::new();
                            if let Some(lc) = left_cell {
                                parts.push(format!("左手出現在格子：{}", lc));
                            }
                            if let Some(rc) = right_cell {
                                parts.push(format!("右手出現在格子：{}", rc));
                            }
                            push_ai_log(&mut st, format!("【手部位置】{}", parts.join(" ｜ ")));
                        }

                        let cell_str = format!(
                            "格位(L:{} R:{})",
                            left_cell.map_or("-".to_string(), |c| c.to_string()),
                            right_cell.map_or("-".to_string(), |c| c.to_string())
                        );

                        let elbow_str = match latest_arm_pose.as_ref() {
                            Some(arm) => {
                                if arm.summary != "自然垂放"
                                    && (arm.summary != last_logged_arm_pose
                                        || last_arm_log_at.elapsed() >= Duration::from_secs(2))
                                {
                                    last_logged_arm_pose = arm.summary.clone();
                                    last_arm_log_at = Instant::now();
                                    push_ai_log(
                                        &mut st,
                                        format!(
                                            "【手臂姿勢】{} ｜ {} ｜ 左肘:{:.0}° 右肘:{:.0}° ｜ 頭距(L:{:.2}m R:{:.2}m) 雙手距:{:.2}m",
                                            arm.summary,
                                            cell_str,
                                            arm.left_elbow_deg,
                                            arm.right_elbow_deg,
                                            arm.dist_left_head_m,
                                            arm.dist_right_head_m,
                                            arm.hand_span_m
                                        ),
                                    );
                                }
                                format!(
                                    "手臂:[{}] {} 左肘:{:.0}° 右肘:{:.0}° 雙手距:{:.2}m",
                                    arm.summary,
                                    cell_str,
                                    arm.left_elbow_deg,
                                    arm.right_elbow_deg,
                                    arm.hand_span_m
                                )
                            }
                            None => match kinect_skel_diag.as_ref() {
                                // Kinect 來源時附上具體未偵測原因（追蹤未啟用／未偵測到玩家）
                                Some(d) => format!("身體骨架: 未偵測（{}） ｜ {}", d, cell_str),
                                None => {
                                    let ap = ai_engine.latest_avatar_pose();
                                    let has_any = ap.head_px.is_some()
                                        || ap.shoulder_center_px.is_some()
                                        || ap.hand_left_px.is_some()
                                        || ap.hand_right_px.is_some();
                                    if has_any {
                                        format!("身體骨架: 部分偵測 ｜ {}", cell_str)
                                    } else {
                                        format!("身體骨架: 未偵測 ｜ {}", cell_str)
                                    }
                                }
                            },
                        };
                        // 依左右手各自輸出手勢狀態列（兩手獨立，避免右手結果覆蓋左手）
                        let mut hand_statuses: Vec<String> = Vec::new();
                        if let Some(ha) = left_hand.analysis.as_ref() {
                            let status = format_hand_status(ha, "左", &elbow_str);
                            hand_statuses.push(status.clone());
                            let is_named = ha.gesture_name != "🖐️ 偵測到手部關節";
                            if is_named
                                && (ha.gesture_name != last_logged_finger_gesture.0
                                    || last_finger_log_at.0.elapsed() >= Duration::from_secs(2))
                            {
                                last_logged_finger_gesture.0 = ha.gesture_name.to_string();
                                last_finger_log_at.0 = Instant::now();
                                push_ai_log(&mut st, format!("【左手指手勢】{}", status));
                            }
                        }
                        if let Some(ha) = right_hand.analysis.as_ref() {
                            let status = format_hand_status(ha, "右", &elbow_str);
                            hand_statuses.push(status.clone());
                            let is_named = ha.gesture_name != "🖐️ 偵測到手部關節";
                            if is_named
                                && (ha.gesture_name != last_logged_finger_gesture.1
                                    || last_finger_log_at.1.elapsed() >= Duration::from_secs(2))
                            {
                                last_logged_finger_gesture.1 = ha.gesture_name.to_string();
                                last_finger_log_at.1 = Instant::now();
                                push_ai_log(&mut st, format!("【右手指手勢】{}", status));
                            }
                        }
                        st.ai_gesture_live_status = if hand_statuses.is_empty() {
                            format!("{} ｜ 手指關節: 等待手部進入畫面...", elbow_str)
                        } else {
                            hand_statuses.join(" ｜ ")
                        };

                        st.ai_face_expression = if let Some(fe) = latest_face_expr.as_ref() {
                            format!("🎭 {}", fe.expression_name)
                        } else if ai_engine.has_face_landmarks() {
                            "🎭 等待偵測臉部...".to_string()
                        } else {
                            "🎭 未載入臉部模型".to_string()
                        };
                    }
                    ctx.request_repaint();
                }
                Ok(false) => {}
                Err(e) => {
                    if let Ok(mut st) = shared.lock() {
                        st.last_message = e;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
            }

            // 僅在 Kinect 連線時讀取骨架進行追焦與手勢觸發，每 500ms 輪詢仰角與加速度計
            if let Some(ActiveCapture::Kinect(s)) = active_capture.as_mut() {
                // 讀取本幀骨架；單幀讀取失敗（彩色與骨架影格時序落差）時於 350ms 內沿用上一幀，
                // 避免狀態列與九宮格格位因單幀取不到影格而閃爍成「未偵測」
                if let Some(skel) = s.read_primary_skeleton() {
                    last_kinect_skel = Some((skel, Instant::now()));
                } else if last_kinect_skel
                    .as_ref()
                    .is_none_or(|(_, t)| t.elapsed() >= Duration::from_millis(350))
                {
                    last_kinect_skel = None;
                }
                let skel_ref = last_kinect_skel.as_ref().map(|(skel, _)| skel);
                let head_offset = skel_ref.map(|sk| sk.head.y.atan2(sk.head.z).to_degrees());

                // 1. 處理手勢與自訂姿勢識別，並更新右手/頭部螢幕投影座標
                if let Some(skel) = skel_ref {
                    kinect_skel_diag = None;
                    let mirror = mirror_flag.load(Ordering::Relaxed);
                    let hp = project_joint_to_color_px(skel.head, mirror);
                    let sc = project_joint_to_color_px(skel.shoulder_center, mirror);
                    let sl = project_joint_to_color_px(skel.shoulder_left, mirror);
                    let sr = project_joint_to_color_px(skel.shoulder_right, mirror);
                    let el = project_joint_to_color_px(skel.elbow_left, mirror);
                    let er = project_joint_to_color_px(skel.elbow_right, mirror);
                    let hl = project_joint_to_color_px(skel.hand_left, mirror);
                    let hr = project_joint_to_color_px(skel.hand_right, mirror);
                    let sw = match (sl, sr) {
                        (Some(l), Some(r)) => ((l.0 - r.0).powi(2) + (l.1 - r.1).powi(2)).sqrt(),
                        _ => 140.0,
                    };
                    latest_kinect_avatar_pose = AvatarPoseInput {
                        head_px: hp,
                        shoulder_center_px: sc,
                        shoulder_left_px: sl,
                        shoulder_right_px: sr,
                        elbow_left_px: el,
                        elbow_right_px: er,
                        hand_left_px: hl,
                        hand_right_px: hr,
                        hip_center_px: None,
                        shoulder_width_px: sw,
                    };
                    latest_arm_pose = Some(classify_arm_poses(skel));
                    // 以 Kinect 骨架的手腕／手肘座標驅動 21 點手部模型：
                    // 與 Webcam 路徑共用同一條非同步推論管線，讓握拳／張開手掌辨識、
                    // 手指手勢 LOG 與手部診斷疊加層在 Kinect 下同樣生效
                    let verified_palms = pump_hand_tracking(
                        &mut hand_pipeline,
                        &local_rgba,
                        frame_seq_counter,
                        hl,
                        el,
                        hr,
                        er,
                        &mut left_hand,
                        &mut right_hand,
                    );
                    let live_grid_ctx = GridLiveContext {
                        left_gesture: left_hand.analysis.as_ref().map(|h| h.gesture_name),
                        right_gesture: right_hand.analysis.as_ref().map(|h| h.gesture_name),
                        face_expr: latest_face_expr.as_ref().map(|fe| fe.expression_name),
                    };
                    update_skeleton_tracking_and_triggers(
                        skel,
                        mirror,
                        verified_palms,
                        &mut recognizer,
                        &gestures,
                        &mut particles,
                        &mut effects,
                        &ui_action_tx,
                        &shared,
                        &ctx,
                        &mut latest_head_x,
                        live_grid_ctx,
                        &mut skeleton_overlay,
                    );
                } else {
                    // Kinect 深度骨架未鎖定（例如近距離坐姿 < 0.8m 僅露上半身）時，
                    // 若已自動切換 AI 彩色骨架／手部模型則保留其追蹤結果，不清空狀態
                    let ai_fallback_active = (gestures.enabled || avatar.enabled) && ai_engine.has_pose();
                    if !ai_fallback_active {
                        latest_arm_pose = None;
                        skeleton_overlay = SkeletonOverlayInput::default();
                        kinect_skel_diag = Some(if !s.skeleton_tracking_enabled() {
                            "Kinect 骨架追蹤未啟用（初始化退回純彩色，可能被其他程式佔用）".to_string()
                        } else {
                            "Kinect 已啟用骨架追蹤但未偵測到玩家（請退到 0.8~3.5m、頭肩入鏡）"
                                .to_string()
                        });
                    } else {
                        kinect_skel_diag =
                            Some("Kinect 近距／坐姿未鎖定深度骨架，已自動切換 AI 彩色模型".to_string());
                    }
                }

                // 2. 處理自動追焦仰角 (Auto-Tilt)
                if auto_tilt && pending_angle.is_none() {
                    if let Some(offset) = head_offset {
                        if offset.abs() > 4.5 {
                            let since = off_center_since.get_or_insert_with(Instant::now);
                            let cooldown_ok = last_motor_move
                                .is_none_or(|t| t.elapsed() >= Duration::from_millis(3500));
                            if since.elapsed() >= Duration::from_millis(1500) && cooldown_ok {
                                if let Ok(cur_angle) = s.get_elevation_angle() {
                                    let step = offset.round().clamp(-8.0, 8.0) as i32;
                                    let target =
                                        (cur_angle + step).clamp(ELEVATION_MIN, ELEVATION_MAX);
                                    if target != cur_angle {
                                        pending_angle = Some(target);
                                        off_center_since = None;
                                    }
                                }
                            }
                        } else {
                            off_center_since = None;
                        }
                    } else {
                        off_center_since = None;
                    }
                }

                if last_telemetry.elapsed() >= Duration::from_millis(500) {
                    last_telemetry = Instant::now();
                    let angle = s.get_elevation_angle().ok();
                    let acc = s.get_accelerometer().ok();
                    if let Ok(mut st) = shared.lock() {
                        st.head_offset_deg = head_offset;
                        if let Some(a) = angle {
                            st.actual_angle = Some(a);
                        }
                        if let Some(v) = acc {
                            st.accelerometer = Some(v);
                        }
                    }
                    ctx.request_repaint();
                }
            }
        }
    })
}

/// 連線至指定的攝影機來源（Kinect 或一般 Webcam）
fn connect_source<'a>(
    source: &VideoSourceOption,
    kinect_runtime: Option<&'a KinectRuntime>,
    capture_slot: &mut Option<ActiveCapture<'a>>,
    shared: &Arc<Mutex<SharedState>>,
    ctx: &egui::Context,
) {
    *capture_slot = None;
    if let Ok(mut st) = shared.lock() {
        st.connection = ConnectionState::Connecting;
        st.last_message = format!("正在連線 {}...", source.label());
    }
    ctx.request_repaint();

    match source {
        VideoSourceOption::Kinect360 => {
            let Some(rt) = kinect_runtime else {
                if let Ok(mut st) = shared.lock() {
                    st.connection = ConnectionState::Error("找不到 Kinect10.dll".to_string());
                    st.last_message = "此電腦未安裝 Kinect SDK v1.8，請改選一般 Webcam".to_string();
                    push_ai_log(&mut st, "【連線錯誤】找不到 Kinect10.dll（未安裝 Kinect SDK v1.8）".to_string());
                }
                ctx.request_repaint();
                return;
            };

            let count = rt.sensor_count().unwrap_or(0);
            if count <= 0 {
                if let Ok(mut st) = shared.lock() {
                    st.connection = ConnectionState::NotFound;
                    st.last_message = "偵測不到 Kinect，請確認 USB 與電源皆已接妥".to_string();
                }
                ctx.request_repaint();
                return;
            }

            let mut sensor = match rt.open_sensor(0) {
                Ok(s) => s,
                Err(e) => {
                    if let Ok(mut st) = shared.lock() {
                        push_ai_log(&mut st, format!("【連線錯誤】{}", e));
                        st.connection = ConnectionState::Error(e.clone());
                        st.last_message = e;
                    }
                    ctx.request_repaint();
                    return;
                }
            };

            if let Err((hr, msg)) = sensor.open_color_stream() {
                if let Ok(mut st) = shared.lock() {
                    if hr == E_NUI_DEVICE_IN_USE {
                        let busy = "Kinect 正被舊版 kinect_webcam 或其他程式使用，請先關閉該來源".to_string();
                        push_ai_log(&mut st, format!("【連線錯誤】{}", busy));
                        st.connection = ConnectionState::BusyInUse;
                        st.last_message = busy;
                    } else {
                        push_ai_log(&mut st, format!("【連線錯誤】{}", msg));
                        st.connection = ConnectionState::Error(msg.clone());
                        st.last_message = msg;
                    }
                }
                ctx.request_repaint();
                return;
            }

            let angle = sensor.get_elevation_angle().ok();
            let acc = sensor.get_accelerometer().ok();
            *capture_slot = Some(ActiveCapture::Kinect(sensor));

            if let Ok(mut st) = shared.lock() {
                st.connection = ConnectionState::Connected;
                st.actual_angle = angle;
                st.target_angle = angle;
                st.accelerometer = acc;
                st.last_message = "Xbox 360 Kinect 已連線！".to_string();
            }
        }
        VideoSourceOption::StandardWebcam(info) => {
            match StandardWebcam::open(&info.symbolic_link) {
                Ok(cam) => {
                    *capture_slot = Some(ActiveCapture::Webcam(cam));
                    if let Ok(mut st) = shared.lock() {
                        st.connection = ConnectionState::Connected;
                        st.actual_angle = None;
                        st.target_angle = None;
                        st.accelerometer = None;
                        st.last_message = format!("已連線 Webcam「{}」", info.friendly_name);
                    }
                }
                Err(err) => {
                    if let Ok(mut st) = shared.lock() {
                        push_ai_log(&mut st, format!("【連線錯誤】{}", err));
                        st.connection = ConnectionState::Error(err.clone());
                        st.last_message = err;
                    }
                }
            }
        }
    }
    ctx.request_repaint();
}

/// 啟動虛擬鏡頭並更新共享狀態
fn start_vcam_session(
    vcam_slot: &mut Option<VirtualCameraSession>,
    shared: &Arc<Mutex<SharedState>>,
    ctx: &egui::Context,
) {
    match VirtualCameraSession::start() {
        Ok(session) => {
            let name = session.friendly_name();
            *vcam_slot = Some(session);
            if let Ok(mut st) = shared.lock() {
                st.vcam_state = VCamState::Running;
                st.vcam_message = format!("「{}」運作中 — 已同步套用即時特效！", name);
            }
        }
        Err(err) => {
            if let Ok(mut st) = shared.lock() {
                st.vcam_state = VCamState::Error(err.clone());
                st.vcam_message = err;
            }
        }
    }
    ctx.request_repaint();
}

/// 主視窗應用程式狀態
struct KinectTiltApp {
    shared: Arc<Mutex<SharedState>>,
    mirror_flag: Arc<AtomicBool>,
    cmd_tx: Sender<WorkerCommand>,
    worker_handle: Option<JoinHandle<()>>,
    tray_controller: Option<TrayController>,
    tray_rx: Receiver<TrayAction>,
    window_visible: Arc<AtomicBool>,
    main_hwnd: Arc<AtomicUsize>,
    force_exit: Arc<AtomicBool>,
    config: AppConfig,
    active_tab: ControlTab,
    preview_texture: Option<egui::TextureHandle>,
    last_uploaded_seq: u64,
    slider_angle: i32,
    slider_initialized: bool,
    slider_dirty_since: Option<Instant>,
    editing_preset_idx: Option<usize>,
    vcam_dll_registered: Option<String>,
    last_reg_check: Instant,
    reg_launch_error: Option<String>,
    new_pose_name: String,
    new_pose_action: GestureAction,
    pose_record_deadline: Option<Instant>,
    new_grid_cell: u8,
    new_grid_hand: GridHandTarget,
    new_grid_filter: GridConditionFilter,
    new_grid_use_and: bool,
    new_grid_cell_b: u8,
    new_grid_hand_b: GridSecondaryHandTarget,
    new_grid_filter_b: GridConditionFilter,
    new_grid_hold_secs: f32,
    new_grid_action: GestureAction,
    new_sys_event_name: String,
    new_sys_event_app: String,
    launch_on_startup: bool,
    autostart_status: String,
    detached_preview: bool,
    pending_startup_minimize: bool,
    detached_always_on_top: bool,
    detached_show_palm_aura: bool,
    detached_fullscreen: bool,
    detached_size: egui::Vec2,
}

impl KinectTiltApp {
    /// 建立應用程式實例並啟動背景工作執行緒
    fn new(ctx: egui::Context) -> Self {
        let config = load_config();
        let launch_on_startup = is_autostart_enabled();
        let shared = Arc::new(Mutex::new(SharedState::default()));
        let mirror_flag = Arc::new(AtomicBool::new(config.mirror_horizontal));
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (tray_tx, tray_rx) = mpsc::channel();

        let worker_handle = spawn_capture_worker(
            ctx.clone(),
            Arc::clone(&shared),
            Arc::clone(&mirror_flag),
            config.effects.clone(),
            config.gestures.clone(),
            config.avatar.clone(),
            config.auto_start_vcam,
            config.auto_tilt_enabled,
            cmd_rx,
            tray_tx.clone(),
        );

        let force_exit = Arc::new(AtomicBool::new(false));
        let window_visible = Arc::new(AtomicBool::new(true));
        let main_hwnd = Arc::new(AtomicUsize::new(0));
        let tray_controller = TrayController::start(
            ctx,
            tray_tx,
            Arc::clone(&force_exit),
            Arc::clone(&window_visible),
            Arc::clone(&main_hwnd),
        );
        let auto_open_detached_and_minimize = config.auto_open_detached_and_minimize;

        Self {
            shared,
            mirror_flag,
            cmd_tx,
            worker_handle: Some(worker_handle),
            tray_controller: Some(tray_controller),
            tray_rx,
            window_visible,
            main_hwnd,
            force_exit,
            config,
            active_tab: ControlTab::Camera,
            preview_texture: None,
            last_uploaded_seq: 0,
            slider_angle: 0,
            slider_initialized: false,
            slider_dirty_since: None,
            editing_preset_idx: None,
            vcam_dll_registered: registered_vcam_dll_path(),
            last_reg_check: Instant::now(),
            reg_launch_error: None,
            new_pose_name: "自訂手勢 1".to_string(),
            new_pose_action: GestureAction::VolumeUp,
            pose_record_deadline: None,
            new_grid_cell: 1,
            new_grid_hand: GridHandTarget::RightHand,
            new_grid_filter: GridConditionFilter::Any,
            new_grid_use_and: false,
            new_grid_cell_b: 9,
            new_grid_hand_b: GridSecondaryHandTarget::RightHand,
            new_grid_filter_b: GridConditionFilter::Any,
            new_grid_hold_secs: 2.0,
            new_grid_action: GestureAction::Particles(ParticleKind::Heart),
            new_sys_event_name: "開啟計算機".to_string(),
            new_sys_event_app: "calc.exe".to_string(),
            launch_on_startup,
            autostart_status: String::new(),
            detached_preview: auto_open_detached_and_minimize,
            pending_startup_minimize: auto_open_detached_and_minimize,
            detached_always_on_top: true,
            detached_show_palm_aura: true,
            detached_fullscreen: false,
            detached_size: egui::vec2(480.0, 360.0),
        }
    }

    /// 立即向背景執行緒送出設定角度指令
    fn send_angle_now(&mut self, angle: i32) {
        let clamped = angle.clamp(ELEVATION_MIN, ELEVATION_MAX);
        self.slider_angle = clamped;
        self.slider_dirty_since = None;
        let _ = self.cmd_tx.send(WorkerCommand::SetAngle(clamped));
    }

    /// 將最新手勢設定同步給背景處理管線並寫入設定檔
    fn sync_gestures(&mut self) {
        let _ = self
            .cmd_tx
            .send(WorkerCommand::UpdateGestures(self.config.gestures.clone()));
        save_config(&self.config);
    }

    /// 將最新特效設定同步給背景處理管線並寫入設定檔
    fn sync_effects(&mut self) {
        let _ = self
            .cmd_tx
            .send(WorkerCommand::UpdateEffects(self.config.effects.clone()));
        save_config(&self.config);
    }

    /// 切換「正常畫面 / 暫離圖卡」快速遮罩
    fn toggle_away_mask(&mut self) {
        self.config.effects.privacy_mode =
            if self.config.effects.privacy_mode == PrivacyMode::Normal {
                PrivacyMode::AwayCard
            } else {
                PrivacyMode::Normal
            };
        self.sync_effects();
    }

    /// 切換視窗顯示與隱藏（縮小至系統匣／從系統匣喚醒）
    fn set_window_visible(&mut self, ctx: &egui::Context, visible: bool) {
        self.window_visible.store(visible, Ordering::SeqCst);
        if self.main_hwnd.load(Ordering::SeqCst) == 0 {
            let title: Vec<u16> = "My V_Studio — 通用虛擬鏡頭、手勢與即時特效\0"
                .encode_utf16()
                .collect();
            if let Ok(hwnd) = unsafe {
                windows::Win32::UI::WindowsAndMessaging::FindWindowW(
                    windows::core::PCWSTR::null(),
                    windows::core::PCWSTR(title.as_ptr()),
                )
            } {
                if !hwnd.0.is_null() {
                    self.main_hwnd.store(hwnd.0 as usize, Ordering::SeqCst);
                }
            }
        }
        let cached = self.main_hwnd.load(Ordering::SeqCst);
        if cached != 0 {
            let hwnd = windows::Win32::Foundation::HWND(cached as *mut _);
            unsafe {
                if visible {
                    let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindow(
                        hwnd,
                        windows::Win32::UI::WindowsAndMessaging::SW_RESTORE,
                    );
                    let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindow(
                        hwnd,
                        windows::Win32::UI::WindowsAndMessaging::SW_SHOW,
                    );
                    let _ = windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(hwnd);
                } else {
                    let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindow(
                        hwnd,
                        windows::Win32::UI::WindowsAndMessaging::SW_HIDE,
                    );
                }
            }
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(visible));
            if visible {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
        }
    }

    /// 處理來自系統匣右鍵選單的動作
    fn handle_tray_actions(
        &mut self,
        ctx: &egui::Context,
        is_connected: bool,
        is_kinect: bool,
        vcam_state: &VCamState,
    ) {
        while let Ok(action) = self.tray_rx.try_recv() {
            match action {
                TrayAction::ToggleWindow => {
                    let cur = self.window_visible.load(Ordering::SeqCst);
                    self.set_window_visible(ctx, !cur);
                }
                TrayAction::ToggleAwayMask => {
                    self.toggle_away_mask();
                }
                TrayAction::ToggleMirror => {
                    self.config.mirror_horizontal = !self.config.mirror_horizontal;
                    self.mirror_flag
                        .store(self.config.mirror_horizontal, Ordering::Relaxed);
                    save_config(&self.config);
                }
                TrayAction::ToggleVirtualCam => {
                    if *vcam_state == VCamState::Running {
                        let _ = self.cmd_tx.send(WorkerCommand::StopVirtualCam);
                    } else if self.vcam_dll_registered.is_some() {
                        let _ = self.cmd_tx.send(WorkerCommand::StartVirtualCam);
                    }
                }
                TrayAction::TiltDelta(delta) => {
                    if is_connected && is_kinect {
                        self.send_angle_now(self.slider_angle + delta);
                    }
                }
                TrayAction::TiltZero => {
                    if is_connected && is_kinect {
                        self.send_angle_now(0);
                    }
                }
                TrayAction::ExitApp => {
                    self.force_exit.store(true, Ordering::SeqCst);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }

    /// 處理鍵盤快捷鍵（僅在沒有編輯輸入框時觸發；Kinect 專屬快捷鍵僅於 Kinect 啟用時有效）
    fn handle_keyboard_shortcuts(
        &mut self,
        ctx: &egui::Context,
        is_connected: bool,
        is_kinect: bool,
    ) {
        if ctx.wants_keyboard_input() {
            return;
        }

        ctx.input(|i| {
            if i.key_pressed(egui::Key::M) {
                self.toggle_away_mask();
            } else if i.key_pressed(egui::Key::Space) {
                if is_connected {
                    let _ = self.cmd_tx.send(WorkerCommand::Release);
                } else {
                    let _ = self.cmd_tx.send(WorkerCommand::Connect);
                }
            } else if is_connected && is_kinect {
                if i.key_pressed(egui::Key::ArrowUp) || i.key_pressed(egui::Key::W) {
                    self.send_angle_now(self.slider_angle + 2);
                } else if i.key_pressed(egui::Key::ArrowDown) || i.key_pressed(egui::Key::S) {
                    self.send_angle_now(self.slider_angle - 2);
                } else if i.key_pressed(egui::Key::Home) || i.key_pressed(egui::Key::Num0) {
                    self.send_angle_now(0);
                }
            }
        });
    }

    /// 將背景執行緒的新影格上傳為 GPU 紋理
    fn sync_preview_texture(&mut self, ctx: &egui::Context) {
        let maybe_frame = {
            if let Ok(st) = self.shared.lock() {
                if st.frame_seq != self.last_uploaded_seq
                    && st.frame_rgba.len() == COLOR_WIDTH * COLOR_HEIGHT * 4
                {
                    Some((st.frame_seq, st.frame_rgba.clone()))
                } else {
                    None
                }
            } else {
                None
            }
        };

        if let Some((seq, rgba)) = maybe_frame {
            let color_image =
                egui::ColorImage::from_rgba_unmultiplied([COLOR_WIDTH, COLOR_HEIGHT], &rgba);
            match self.preview_texture.as_mut() {
                Some(tex) => tex.set(color_image, egui::TextureOptions::LINEAR),
                None => {
                    self.preview_texture = Some(ctx.load_texture(
                        "kinect_preview",
                        color_image,
                        egui::TextureOptions::LINEAR,
                    ));
                }
            }
            self.last_uploaded_seq = seq;
        }
    }

    /// 繪製獨立無邊框預覽視訊子視窗（可拖曳移動、縮放大小、切換置頂與關閉）
    fn show_detached_preview_viewport(&mut self, ctx: &egui::Context, conn: &ConnectionState) {
        let viewport_id = egui::ViewportId::from_hash_of("kinect_detached_preview");
        let mut builder = egui::ViewportBuilder::default()
            .with_title("Kinect 360 預覽")
            .with_inner_size(self.detached_size)
            .with_min_inner_size([200.0, 150.0])
            .with_decorations(false)
            .with_resizable(true);
        if self.detached_always_on_top {
            builder = builder.with_always_on_top();
        }

        let mut close_now = false;
        let mut toggle_top = false;
        let mut toggle_aura = false;
        let mut toggle_fullscreen = false;
        let mut new_size = self.detached_size;

        ctx.show_viewport_immediate(viewport_id, builder, |vctx, _class| {
            if vctx.input(|i| i.viewport().close_requested()) {
                close_now = true;
                return;
            }
            if !self.detached_fullscreen {
                if let Some(rect) = vctx.input(|i| i.viewport().inner_rect) {
                    if rect.width() >= 200.0 && rect.height() >= 150.0 {
                        new_size = rect.size();
                    }
                }
            }

            egui::CentralPanel::default()
                .frame(egui::Frame::NONE.fill(egui::Color32::BLACK))
                .show(vctx, |ui| {
                    let avail = ui.available_rect_before_wrap();
                    let resize_zone = egui::Rect::from_min_max(
                        avail.max - egui::vec2(28.0, 28.0),
                        avail.max,
                    );
                    let drag_resp = ui.allocate_rect(avail, egui::Sense::drag());
                    let pointer_in_resize = vctx
                        .pointer_interact_pos()
                        .is_some_and(|p| resize_zone.contains(p));
                    if drag_resp.drag_started() && !pointer_in_resize {
                        vctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                    }

                    if *conn == ConnectionState::Connected {
                        if let Some(tex) = &self.preview_texture {
                            let aspect = COLOR_WIDTH as f32 / COLOR_HEIGHT as f32;
                            let (draw_w, draw_h) = if avail.width() / avail.height() > aspect {
                                (avail.height() * aspect, avail.height())
                            } else {
                                (avail.width(), avail.width() / aspect)
                            };
                            let img_rect = egui::Rect::from_center_size(
                                avail.center(),
                                egui::vec2(draw_w, draw_h),
                            );
                            ui.painter().image(
                                tex.id(),
                                img_rect,
                                egui::Rect::from_min_max(
                                    egui::pos2(0.0, 0.0),
                                    egui::pos2(1.0, 1.0),
                                ),
                                egui::Color32::WHITE,
                            );
                            if self.detached_show_palm_aura {
                                let time_s = vctx.input(|i| i.time);
                                draw_preview_qi_palms_from_shared(
                                    &self.shared,
                                    ui.painter(),
                                    img_rect,
                                    time_s,
                                );
                            }
                            // 手部偵測診斷疊加層（ROI 框、21 點關鍵點與即時分數），與氣流開關互相獨立
                            draw_hand_debug_overlay_from_shared(
                                &self.shared,
                                ui.painter(),
                                img_rect,
                            );
                        }
                    } else {
                        ui.painter().text(
                            avail.center(),
                            egui::Align2::CENTER_CENTER,
                            "等待攝影機影像連線中...",
                            egui::FontId::proportional(14.0),
                            egui::Color32::from_rgb(148, 163, 184),
                        );
                    }

                    // 右上角浮動控制列：置頂切換與關閉按鈕
                    egui::Area::new(egui::Id::new("detached_preview_controls"))
                        .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-6.0, 6.0))
                        .show(vctx, |ui| {
                            egui::Frame::NONE
                                .fill(egui::Color32::from_rgba_unmultiplied(15, 23, 42, 185))
                                .corner_radius(egui::CornerRadius::same(6))
                                .inner_margin(egui::Margin::symmetric(6, 4))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        let aura_btn = egui::Button::new(
                                            egui::RichText::new("✨ R/L 氣流").color(
                                                if self.detached_show_palm_aura {
                                                    egui::Color32::from_rgb(125, 211, 252)
                                                } else {
                                                    egui::Color32::from_rgb(148, 163, 184)
                                                },
                                            ),
                                        )
                                        .small();
                                        if ui
                                            .add(aura_btn)
                                            .on_hover_text("開啟／關閉獨立視窗 L(藍) / R(紅) 掌心氣流定位")
                                            .clicked()
                                        {
                                            toggle_aura = true;
                                        }
                                        let fs_lbl = if self.detached_fullscreen {
                                            "🗗 還原"
                                        } else {
                                            "⛶ 全螢幕"
                                        };
                                        if ui
                                            .small_button(fs_lbl)
                                            .on_hover_text("切換獨立視窗放大全螢幕／還原視窗")
                                            .clicked()
                                        {
                                            toggle_fullscreen = true;
                                        }
                                        let pin_lbl = if self.detached_always_on_top {
                                            "📌 置頂中"
                                        } else {
                                            "📍 置頂"
                                        };
                                        if ui
                                            .small_button(pin_lbl)
                                            .on_hover_text("切換視窗永遠在最上層")
                                            .clicked()
                                        {
                                            toggle_top = true;
                                        }
                                        if ui
                                            .small_button("✖")
                                            .on_hover_text("關閉獨立視窗並恢復主視窗預覽")
                                            .clicked()
                                        {
                                            close_now = true;
                                        }
                                    });
                                });
                        });

                    // 右下角縮放拖曳手把（直接透過 InnerSize 調整無邊框視窗大小）
                    egui::Area::new(egui::Id::new("detached_preview_resize"))
                        .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-2.0, -2.0))
                        .show(vctx, |ui| {
                            let (grip_rect, grip_resp) = ui.allocate_exact_size(
                                egui::vec2(24.0, 24.0),
                                egui::Sense::drag(),
                            );
                            if grip_resp.hovered() || grip_resp.dragged() {
                                vctx.set_cursor_icon(egui::CursorIcon::ResizeNwSe);
                            }
                            ui.painter().text(
                                grip_rect.center(),
                                egui::Align2::CENTER_CENTER,
                                "↘",
                                egui::FontId::proportional(15.0),
                                egui::Color32::from_rgba_unmultiplied(226, 232, 240, 210),
                            );
                            if grip_resp.dragged() {
                                let delta = grip_resp.drag_delta();
                                if delta != egui::Vec2::ZERO {
                                    new_size.x = (new_size.x + delta.x).clamp(200.0, 1920.0);
                                    new_size.y = (new_size.y + delta.y).clamp(150.0, 1080.0);
                                    vctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(
                                        new_size,
                                    ));
                                }
                            }
                        });
                });

            if toggle_fullscreen {
                vctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!self.detached_fullscreen));
            }
            if toggle_top {
                let next_level = if !self.detached_always_on_top {
                    egui::WindowLevel::AlwaysOnTop
                } else {
                    egui::WindowLevel::Normal
                };
                vctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(next_level));
            }
            if close_now {
                vctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        });

        if !self.detached_fullscreen {
            self.detached_size = new_size;
        }
        if toggle_aura {
            self.detached_show_palm_aura = !self.detached_show_palm_aura;
        }
        if toggle_fullscreen {
            self.detached_fullscreen = !self.detached_fullscreen;
        }
        if toggle_top {
            self.detached_always_on_top = !self.detached_always_on_top;
        }
        if close_now {
            self.detached_preview = false;
            self.detached_fullscreen = false;
        }
    }

    /// 繪製頂部狀態列
    fn ui_top_bar(
        &mut self,
        ui: &mut egui::Ui,
        conn: &ConnectionState,
        vcam_state: &VCamState,
        fps: f32,
        last_msg: &str,
    ) {
        ui.horizontal(|ui| {
            let (dot_color, badge_text) = match conn {
                ConnectionState::Connected => (
                    egui::Color32::from_rgb(52, 211, 153),
                    format!("串流中 ({:.0} FPS)", fps),
                ),
                ConnectionState::Connecting => (
                    egui::Color32::from_rgb(96, 165, 250),
                    "連線中...".to_string(),
                ),
                ConnectionState::Released => (
                    egui::Color32::from_rgb(251, 191, 36),
                    "已釋放裝置".to_string(),
                ),
                ConnectionState::BusyInUse => (
                    egui::Color32::from_rgb(248, 113, 113),
                    "裝置正被其他程式佔用".to_string(),
                ),
                ConnectionState::NotFound => (
                    egui::Color32::from_rgb(156, 163, 175),
                    "未偵測到攝影機".to_string(),
                ),
                ConnectionState::Error(_) => (
                    egui::Color32::from_rgb(248, 113, 113),
                    "連線異常".to_string(),
                ),
            };

            let (rect, _) =
                ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
            ui.painter().circle_filled(rect.center(), 5.0, dot_color);
            ui.strong(egui::RichText::new(badge_text).size(13.5));

            ui.separator();
            ui.label(
                egui::RichText::new(last_msg)
                    .size(12.0)
                    .color(egui::Color32::from_rgb(175, 183, 195)),
            );

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .button("縮至系統匣")
                    .on_hover_text("隱藏視窗並在右下角系統匣背景常駐")
                    .clicked()
                {
                    let ctx = ui.ctx().clone();
                    self.set_window_visible(&ctx, false);
                }

                if *conn == ConnectionState::Connected {
                    if ui.button("釋放裝置").clicked() {
                        let _ = self.cmd_tx.send(WorkerCommand::Release);
                    }
                } else if ui.button("重新連線").clicked() {
                    let _ = self.cmd_tx.send(WorkerCommand::Connect);
                }

                if *vcam_state == VCamState::Running {
                    let btn = egui::Button::new(
                        egui::RichText::new("停止虛擬鏡頭")
                            .strong()
                            .color(egui::Color32::WHITE),
                    )
                    .fill(egui::Color32::from_rgb(220, 38, 38));
                    if ui.add(btn).clicked() {
                        let _ = self.cmd_tx.send(WorkerCommand::StopVirtualCam);
                    }
                } else {
                    let btn = egui::Button::new(
                        egui::RichText::new("啟動虛擬鏡頭")
                            .strong()
                            .color(egui::Color32::BLACK),
                    )
                    .fill(egui::Color32::from_rgb(52, 211, 153));
                    if ui
                        .add_enabled(self.vcam_dll_registered.is_some(), btn)
                        .on_disabled_hover_text("請先於右側完成一次性管理員註冊")
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(WorkerCommand::StartVirtualCam);
                    }
                }

                let is_masked = self.config.effects.privacy_mode != PrivacyMode::Normal;
                let mask_btn = if is_masked {
                    egui::Button::new(
                        egui::RichText::new("解除遮罩 (M)")
                            .strong()
                            .color(egui::Color32::BLACK),
                    )
                    .fill(egui::Color32::from_rgb(251, 191, 36))
                } else {
                    egui::Button::new("暫離遮罩 (M)")
                };
                if ui
                    .add(mask_btn)
                    .on_hover_text("一鍵切換暫離圖卡／恢復正常鏡頭畫面（快捷鍵：M）")
                    .clicked()
                {
                    self.toggle_away_mask();
                }
            });
        });
    }

    /// 繪製左側 640x480 即時畫面預覽區域、構圖輔助線與下方 ONNX Runtime 手勢／關節 LOG 面板
    fn ui_preview_panel(
        &mut self,
        ui: &mut egui::Ui,
        conn: &ConnectionState,
        ai_live_status: &str,
        ai_face_expr: &str,
        ai_logs: &VecDeque<String>,
    ) {
        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                let title = if self.config.effects.privacy_mode == PrivacyMode::Normal {
                    "即時畫面預覽 (640×480 · 所見即所得)"
                } else {
                    "即時畫面預覽 (隱私遮罩啟用中)"
                };
                ui.strong(egui::RichText::new(title).size(14.5));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let pop_lbl = if self.detached_preview {
                        "🔙 收回預覽"
                    } else {
                        "🪟 獨立視訊"
                    };
                    if ui
                        .button(pop_lbl)
                        .on_hover_text("將預覽畫面獨立成無標題小視窗（可置頂、拖曳與縮放）")
                        .clicked()
                    {
                        self.detached_preview = !self.detached_preview;
                    }
                    if ui
                        .checkbox(&mut self.config.show_grid, "九宮格輔助線")
                        .changed()
                    {
                        save_config(&self.config);
                    }
                    if ui
                        .checkbox(&mut self.config.mirror_horizontal, "鏡像翻轉")
                        .changed()
                    {
                        self.mirror_flag
                            .store(self.config.mirror_horizontal, Ordering::Relaxed);
                        save_config(&self.config);
                    }
                });
            });

            ui.add_space(4.0);

            let avail = ui.available_size();
            let log_panel_h = 175.0_f32;
            let preview_avail_h = (avail.y - log_panel_h - 10.0).max(150.0);
            let aspect = COLOR_WIDTH as f32 / COLOR_HEIGHT as f32;
            let (draw_w, draw_h) = if avail.x / preview_avail_h > aspect {
                (preview_avail_h * aspect, preview_avail_h)
            } else {
                (avail.x, avail.x / aspect)
            };

            let (rect, _) = ui.allocate_exact_size(
                egui::vec2(draw_w.max(200.0), draw_h.max(150.0)),
                egui::Sense::hover(),
            );

            if self.detached_preview {
                ui.painter().rect_filled(
                    rect,
                    8.0,
                    egui::Color32::from_rgb(24, 29, 38),
                );
                ui.painter().text(
                    rect.center() - egui::vec2(0.0, 14.0),
                    egui::Align2::CENTER_CENTER,
                    "🪟 影像已於獨立視窗顯示中",
                    egui::FontId::proportional(15.0),
                    egui::Color32::from_rgb(186, 230, 253),
                );
                ui.painter().text(
                    rect.center() + egui::vec2(0.0, 14.0),
                    egui::Align2::CENTER_CENTER,
                    "關閉獨立視窗或點右上角「收回預覽」即可恢復顯示",
                    egui::FontId::proportional(12.0),
                    egui::Color32::from_rgb(148, 163, 184),
                );
            } else if *conn == ConnectionState::Connected {
                if let Some(tex) = &self.preview_texture {
                    ui.painter().image(
                        tex.id(),
                        rect,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        egui::Color32::WHITE,
                    );

                    if self.config.show_grid
                        && self.config.effects.privacy_mode == PrivacyMode::Normal
                    {
                        let grid_stroke = egui::Stroke::new(
                            1.0_f32,
                            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 70),
                        );
                        for k in [1.0 / 3.0, 2.0 / 3.0] {
                            let x = rect.left() + rect.width() * k;
                            let y = rect.top() + rect.height() * k;
                            ui.painter().line_segment(
                                [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
                                grid_stroke,
                            );
                            ui.painter().line_segment(
                                [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
                                grid_stroke,
                            );
                        }

                        let c = rect.center();
                        let cross = egui::Stroke::new(
                            1.5_f32,
                            egui::Color32::from_rgba_unmultiplied(56, 189, 248, 170),
                        );
                        ui.painter().line_segment(
                            [egui::pos2(c.x - 10.0, c.y), egui::pos2(c.x + 10.0, c.y)],
                            cross,
                        );
                        ui.painter().line_segment(
                            [egui::pos2(c.x, c.y - 10.0), egui::pos2(c.x, c.y + 10.0)],
                            cross,
                        );

                        // 繪製九宮格 1~9 編號（由左至右、由上至下）
                        for row in 0..3 {
                            for col in 0..3 {
                                let cell_num = row * 3 + col + 1;
                                let tx = rect.left() + rect.width() * (col as f32 / 3.0) + 8.0;
                                let ty = rect.top() + rect.height() * (row as f32 / 3.0) + 6.0;
                                ui.painter().text(
                                    egui::pos2(tx, ty),
                                    egui::Align2::LEFT_TOP,
                                    format!("{}", cell_num),
                                    egui::FontId::proportional(14.0),
                                    egui::Color32::from_rgba_unmultiplied(255, 255, 255, 165),
                                );
                            }
                        }

                        // 若開啟九宮格，僅於「控制中心預覽畫布」疊加半透明流動氣功定位光暈（L 藍色、R 紅色），絕不影響對外串流畫面
                        let time_s = ui.input(|i| i.time);
                        draw_preview_qi_palms_from_shared(&self.shared, ui.painter(), rect, time_s);
                    }

                    // 手部偵測診斷疊加層（與「九宮格輔助線」開關互相獨立；隱私遮罩時不顯示）
                    if self.config.effects.privacy_mode == PrivacyMode::Normal {
                        draw_hand_debug_overlay_from_shared(&self.shared, ui.painter(), rect);
                    }
                } else {
                    draw_placeholder(ui, rect, "正在等待第一張攝影機影像...", None);
                }
            } else {
                let (title, subtitle) = match conn {
                    ConnectionState::Released => (
                        "已釋放攝影機裝置",
                        Some("可於右側切換其他視訊來源，或點擊右上角「重新連線」。"),
                    ),
                    ConnectionState::BusyInUse => (
                        "裝置正被其他程式使用中",
                        Some("請先關閉佔用該鏡頭的軟體，再點「重新連線」。"),
                    ),
                    ConnectionState::NotFound => (
                        "偵測不到可用攝影機",
                        Some("請接上 Xbox 360 Kinect 或一般 USB Webcam 後點擊「重新掃描」。"),
                    ),
                    ConnectionState::Connecting => ("正在連線攝影機...", None),
                    ConnectionState::Error(msg) => ("連線發生錯誤", Some(msg.as_str())),
                    ConnectionState::Connected => ("", None),
                };
                draw_placeholder(ui, rect, title, subtitle);
            }

            ui.painter().rect_stroke(
                rect,
                egui::CornerRadius::same(8),
                egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(55, 65, 81)),
                egui::StrokeKind::Inside,
            );

            ui.add_space(6.0);

            // 即時畫面下方：ONNX Runtime 骨架／手指關節角度／指尖距離即時辨識 LOG 面板
            egui::Frame::group(ui.style())
                .fill(egui::Color32::from_rgb(13, 17, 23))
                .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(48, 54, 61)))
                .corner_radius(egui::CornerRadius::same(6))
                .inner_margin(egui::Margin::same(8))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.strong(
                            egui::RichText::new("🤖 ONNX Runtime 骨架／手指關節與手勢即時 LOG")
                                .size(12.5)
                                .color(egui::Color32::from_rgb(125, 211, 252)),
                        );
                        if !ai_face_expr.is_empty() {
                            ui.label(
                                egui::RichText::new(ai_face_expr)
                                    .size(12.0)
                                    .strong()
                                    .color(egui::Color32::from_rgb(244, 114, 182)),
                            );
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("清除 LOG").clicked() {
                                if let Ok(mut st) = self.shared.lock() {
                                    st.ai_gesture_logs.clear();
                                }
                            }
                            if ui.small_button("📋 複製全部 LOG").clicked() {
                                let all_text = ai_logs.iter().cloned().collect::<Vec<_>>().join("\n");
                                ui.ctx().copy_text(all_text);
                            }
                            if let ConnectionState::Error(err_msg) = conn {
                                if ui.small_button("📋 複製錯誤").clicked() {
                                    ui.ctx().copy_text(err_msg.clone());
                                }
                            }
                        });
                    });

                    ui.label(
                        egui::RichText::new(ai_live_status)
                            .monospace()
                            .size(11.0)
                            .color(egui::Color32::from_rgb(52, 211, 153)),
                    );
                    ui.separator();

                    egui::ScrollArea::vertical()
                        .id_salt("ai_gesture_log_scroll")
                        .max_height(105.0)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            if ai_logs.is_empty() {
                                ui.label(
                                    egui::RichText::new(
                                        "尚未觸發符合的手勢（試著比讚 👍、剪刀手 ✌️、OK 👌、握拳 ✊、張開手掌 🖐️、舉手或碰頭）",
                                    )
                                    .size(11.0)
                                    .color(egui::Color32::from_rgb(148, 163, 184)),
                                );
                            } else {
                                for line in ai_logs {
                                    let (text_color, is_bold) = if line.contains("【連線錯誤】") {
                                        (egui::Color32::from_rgb(248, 113, 113), true)
                                    } else if line.contains("【身體手勢】") {
                                        // 符合定義且有設定對應特效並實際觸發時，以亮金黃色粗體凸顯
                                        (egui::Color32::from_rgb(251, 191, 36), true)
                                    } else if line.contains("【手指手勢】") {
                                        (egui::Color32::from_rgb(56, 189, 248), false)
                                    } else if line.contains("【手部位置】") {
                                        (egui::Color32::from_rgb(52, 211, 153), false)
                                    } else {
                                        (egui::Color32::from_rgb(165, 177, 194), false)
                                    };
                                    let mut rt = egui::RichText::new(line)
                                        .monospace()
                                        .size(11.0)
                                        .color(text_color);
                                    if is_bold {
                                        rt = rt.strong();
                                    }
                                    ui.add(egui::Label::new(rt).selectable(true));
                                }
                            }
                        });
                });
        });
    }

    /// 繪製右側分頁選單與對應控制面板
    #[allow(clippy::too_many_arguments)]
    fn ui_right_panel(
        &mut self,
        ui: &mut egui::Ui,
        sources: &[VideoSourceOption],
        selected_source: Option<&VideoSourceOption>,
        is_connected: bool,
        is_kinect: bool,
        vcam_state: &VCamState,
        vcam_msg: &str,
        has_captured_bg: bool,
        bg_load_status: &str,
        avatar_status: &str,
        has_ai_seg: bool,
        has_ai_pose: bool,
        head_offset_deg: Option<f32>,
        last_gesture_event: &str,
        actual_angle: Option<i32>,
        accelerometer: Option<Vector4>,
        motor_moving: bool,
        cooldown_remaining: f32,
    ) {
        // 頂部四頁切換列
        ui.horizontal(|ui| {
            let tab_w = (ui.available_width() - 24.0) / 4.0;
            if ui
                .add_sized(
                    [tab_w, 30.0],
                    egui::Button::new(egui::RichText::new("來源/仰角").strong())
                        .selected(self.active_tab == ControlTab::Camera),
                )
                .clicked()
            {
                self.active_tab = ControlTab::Camera;
            }
            if ui
                .add_sized(
                    [tab_w, 30.0],
                    egui::Button::new(egui::RichText::new("特效/背景").strong())
                        .selected(self.active_tab == ControlTab::Effects),
                )
                .clicked()
            {
                self.active_tab = ControlTab::Effects;
            }
            if ui
                .add_sized(
                    [tab_w, 30.0],
                    egui::Button::new(egui::RichText::new("手勢/粒子").strong())
                        .selected(self.active_tab == ControlTab::Gestures),
                )
                .clicked()
            {
                self.active_tab = ControlTab::Gestures;
            }
            if ui
                .add_sized(
                    [tab_w, 30.0],
                    egui::Button::new(egui::RichText::new("虛擬角色").strong())
                        .selected(self.active_tab == ControlTab::Avatar),
                )
                .clicked()
            {
                self.active_tab = ControlTab::Avatar;
            }
        });

        ui.add_space(6.0);

        egui::ScrollArea::vertical().show(ui, |ui| match self.active_tab {
            ControlTab::Camera => self.ui_camera_tab(
                ui,
                sources,
                selected_source,
                is_connected,
                is_kinect,
                vcam_state,
                vcam_msg,
                head_offset_deg,
                actual_angle,
                accelerometer,
                motor_moving,
                cooldown_remaining,
            ),
            ControlTab::Effects => self.ui_effects_tab(
                ui,
                is_kinect,
                has_captured_bg,
                bg_load_status,
                has_ai_seg,
            ),
            ControlTab::Gestures => {
                self.ui_gestures_tab(ui, is_kinect, has_ai_pose, last_gesture_event)
            }
            ControlTab::Avatar => {
                self.ui_avatar_tab(ui, is_kinect, has_ai_seg, has_ai_pose, avatar_status)
            }
        });
    }

    /// 分頁 1：視訊來源選擇、Win11 原生虛擬鏡頭與 Kinect 專屬俯仰角控制
    #[allow(clippy::too_many_arguments)]
    fn ui_camera_tab(
        &mut self,
        ui: &mut egui::Ui,
        sources: &[VideoSourceOption],
        selected_source: Option<&VideoSourceOption>,
        is_connected: bool,
        is_kinect: bool,
        vcam_state: &VCamState,
        vcam_msg: &str,
        head_offset_deg: Option<f32>,
        actual_angle: Option<i32>,
        accelerometer: Option<Vector4>,
        motor_moving: bool,
        cooldown_remaining: f32,
    ) {
        // --- 區塊 A：視訊來源選擇器（支援 Kinect 或任何一般 Webcam） ---
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(28, 32, 40))
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong(egui::RichText::new("攝影機視訊來源").size(14.5));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("重新掃描").clicked() {
                            let _ = self.cmd_tx.send(WorkerCommand::RefreshSources);
                        }
                    });
                });
                ui.add_space(4.0);

                let current_label = selected_source
                    .map(|s| s.label())
                    .unwrap_or_else(|| "（無可用攝影機）".to_string());

                egui::ComboBox::from_id_salt("source_selector")
                    .width(ui.available_width())
                    .selected_text(current_label)
                    .show_ui(ui, |ui| {
                        for src in sources {
                            let is_sel = selected_source == Some(src);
                            if ui.selectable_label(is_sel, src.label()).clicked() {
                                self.slider_initialized = false;
                                let _ = self
                                    .cmd_tx
                                    .send(WorkerCommand::SelectSource(src.clone()));
                            }
                        }
                    });

                if !is_kinect {
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new("ℹ 一般 Webcam 模式：已自動停用 Kinect 專屬仰角與水平儀功能")
                            .size(11.5)
                            .color(egui::Color32::from_rgb(251, 191, 36)),
                    );
                }
            });

        ui.add_space(8.0);

        // --- 區塊 B：Windows 11 原生虛擬鏡頭輸出控制 ---
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(28, 32, 40))
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong(egui::RichText::new("Win11 原生虛擬鏡頭").size(14.5));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (txt, col) = match vcam_state {
                            VCamState::Running => {
                                ("● 推流中", egui::Color32::from_rgb(52, 211, 153))
                            }
                            VCamState::Stopped => {
                                ("○ 待命", egui::Color32::from_rgb(156, 163, 175))
                            }
                            VCamState::Error(_) => {
                                ("● 錯誤", egui::Color32::from_rgb(248, 113, 113))
                            }
                        };
                        ui.label(egui::RichText::new(txt).strong().color(col));
                    });
                });

                ui.label(
                    egui::RichText::new(format!("輸出名稱：{}", VCAM_FRIENDLY_NAME))
                        .size(12.0)
                        .color(egui::Color32::from_rgb(190, 200, 215)),
                );

                if self.vcam_dll_registered.is_none() {
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new("尚未完成一次性系統元件註冊，請點下方按鈕以系統管理員註冊：")
                            .size(11.5)
                            .color(egui::Color32::from_rgb(251, 191, 36)),
                    );
                    ui.horizontal(|ui| {
                        let reg_btn = egui::Button::new(
                            egui::RichText::new("註冊虛擬鏡頭元件 (管理員)")
                                .strong()
                                .color(egui::Color32::BLACK),
                        )
                        .fill(egui::Color32::from_rgb(251, 191, 36));
                        if ui.add(reg_btn).clicked() {
                            match launch_register_script() {
                                Ok(()) => self.reg_launch_error = None,
                                Err(e) => self.reg_launch_error = Some(e),
                            }
                        }
                        if ui.button("重整狀態").clicked() {
                            self.vcam_dll_registered = registered_vcam_dll_path();
                        }
                    });
                    if let Some(err) = &self.reg_launch_error {
                        ui.label(
                            egui::RichText::new(err)
                                .size(11.5)
                                .color(egui::Color32::from_rgb(248, 113, 113)),
                        );
                    }
                } else {
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(vcam_msg)
                            .size(11.5)
                            .color(egui::Color32::from_rgb(148, 163, 184)),
                    );
                    if ui
                        .checkbox(&mut self.config.auto_start_vcam, "開啟工具時自動啟動虛擬鏡頭")
                        .changed()
                    {
                        save_config(&self.config);
                    }
                    if ui
                        .checkbox(
                            &mut self.launch_on_startup,
                            "Windows 開機時自動啟動本程式",
                        )
                        .changed()
                    {
                        match set_autostart_enabled(self.launch_on_startup) {
                            Ok(()) => {
                                self.autostart_status = if self.launch_on_startup {
                                    "✓ 已設定 Windows 開機自動啟動".to_string()
                                } else {
                                    "已取消開機自動啟動".to_string()
                                };
                            }
                            Err(e) => {
                                self.launch_on_startup = is_autostart_enabled();
                                self.autostart_status = e;
                            }
                        }
                    }
                    if !self.autostart_status.is_empty() {
                        ui.label(
                            egui::RichText::new(&self.autostart_status)
                                .size(11.0)
                                .color(egui::Color32::from_rgb(56, 189, 248)),
                        );
                    }
                    if ui
                        .checkbox(
                            &mut self.config.minimize_to_tray_on_close,
                            "按關閉鈕 (X) 時縮小至系統匣常駐",
                        )
                        .changed()
                    {
                        save_config(&self.config);
                    }
                    if ui
                        .checkbox(
                            &mut self.config.auto_open_detached_and_minimize,
                            "開啟時自動開啟獨立視訊，並將主畫面縮小至系統匣",
                        )
                        .changed()
                    {
                        save_config(&self.config);
                    }
                    ui.add_space(4.0);
                    if *vcam_state == VCamState::Running {
                        if ui
                            .add_sized(
                                [ui.available_width(), 28.0],
                                egui::Button::new(
                                    egui::RichText::new("停止虛擬鏡頭輸出")
                                        .strong()
                                        .color(egui::Color32::WHITE),
                                )
                                .fill(egui::Color32::from_rgb(185, 28, 28)),
                            )
                            .clicked()
                        {
                            let _ = self.cmd_tx.send(WorkerCommand::StopVirtualCam);
                        }
                    } else if ui
                        .add_sized(
                            [ui.available_width(), 28.0],
                            egui::Button::new(
                                egui::RichText::new("啟動虛擬鏡頭（供會議／通訊使用）")
                                    .strong()
                                    .color(egui::Color32::BLACK),
                            )
                            .fill(egui::Color32::from_rgb(52, 211, 153)),
                        )
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(WorkerCommand::StartVirtualCam);
                    }
                }
            });

        // --- 區塊 C：Kinect 專屬俯仰角與預設組（非 Kinect 視訊來源時自動隱藏整張卡片） ---
        if is_kinect {
            ui.add_space(8.0);
            let kinect_enabled = is_connected;
            egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(28, 32, 40))
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.add_enabled_ui(kinect_enabled, |ui| {
                    ui.horizontal(|ui| {
                        ui.strong(egui::RichText::new("Kinect 俯仰角控制").size(14.5));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let readout = if is_kinect {
                                actual_angle
                                    .map(|a| format!("{:+}°", a))
                                    .unwrap_or_else(|| "--°".to_string())
                            } else {
                                "N/A".to_string()
                            };
                            ui.label(
                                egui::RichText::new(readout)
                                    .size(22.0)
                                    .strong()
                                    .color(egui::Color32::from_rgb(56, 189, 248)),
                            );
                        });
                    });

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label("-27°");
                        let slider = egui::Slider::new(
                            &mut self.slider_angle,
                            ELEVATION_MIN..=ELEVATION_MAX,
                        )
                        .suffix("°")
                        .clamping(egui::SliderClamping::Always);
                        let resp = ui.add_sized([195.0, 24.0], slider);
                        ui.label("+27°");

                        if resp.changed() {
                            self.slider_dirty_since = Some(Instant::now());
                        }
                        if resp.drag_stopped() && self.slider_dirty_since.is_some() {
                            self.send_angle_now(self.slider_angle);
                        }
                    });

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        let step_w = 50.0;
                        if ui.add_sized([step_w, 28.0], egui::Button::new("-5°")).clicked() {
                            self.send_angle_now(self.slider_angle - 5);
                        }
                        if ui.add_sized([step_w, 28.0], egui::Button::new("-2°")).clicked() {
                            self.send_angle_now(self.slider_angle - 2);
                        }
                        if ui.add_sized([58.0, 28.0], egui::Button::new("0° 歸零")).clicked() {
                            self.send_angle_now(0);
                        }
                        if ui.add_sized([step_w, 28.0], egui::Button::new("+2°")).clicked() {
                            self.send_angle_now(self.slider_angle + 2);
                        }
                        if ui.add_sized([step_w, 28.0], egui::Button::new("+5°")).clicked() {
                            self.send_angle_now(self.slider_angle + 5);
                        }
                    });

                    if motor_moving {
                        ui.label(
                            egui::RichText::new("⚙ 馬達轉動中...")
                                .color(egui::Color32::from_rgb(96, 165, 250)),
                        );
                    } else if cooldown_remaining > 0.0 {
                        let frac =
                            (cooldown_remaining / MOTOR_COOLDOWN.as_secs_f32()).clamp(0.0, 1.0);
                        ui.add(
                            egui::ProgressBar::new(frac)
                                .text(format!("馬達冷卻保護：{:.1} 秒", cooldown_remaining))
                                .desired_height(16.0),
                        );
                    }

                    ui.separator();
                    // 自動追焦仰角 (Auto-Tilt) 開關與即時狀態
                    ui.horizontal(|ui| {
                        if ui
                            .checkbox(&mut self.config.auto_tilt_enabled, "自動追焦仰角 (Auto-Tilt)")
                            .on_hover_text("偵測頭部偏離畫面中心超過 4.5° 並停留 1.5 秒時自動微調馬達")
                            .changed()
                        {
                            let _ = self
                                .cmd_tx
                                .send(WorkerCommand::SetAutoTilt(self.config.auto_tilt_enabled));
                            save_config(&self.config);
                        }
                    });
                    if self.config.auto_tilt_enabled && is_kinect {
                        let track_msg = match head_offset_deg {
                            Some(off) => format!("骨架追蹤中：頭部偏差 {:+.1}°", off),
                            None => "骨架追蹤中：尚未偵測到頭部（請面對鏡頭）".to_string(),
                        };
                        ui.label(
                            egui::RichText::new(track_msg)
                                .size(11.5)
                                .color(egui::Color32::from_rgb(56, 189, 248)),
                        );
                    }

                    ui.separator();
                    ui.label(egui::RichText::new("常用預設角度").size(13.0));

                    let mut apply_angle: Option<i32> = None;
                    let mut config_changed = false;

                    for idx in 0..self.config.presets.len() {
                        ui.horizontal(|ui| {
                            let is_editing = self.editing_preset_idx == Some(idx);

                            if is_editing {
                                let resp = ui.add_sized(
                                    [135.0, 24.0],
                                    egui::TextEdit::singleline(&mut self.config.presets[idx].name),
                                );
                                if resp.lost_focus()
                                    || ui.input(|i| i.key_pressed(egui::Key::Enter))
                                {
                                    self.editing_preset_idx = None;
                                    config_changed = true;
                                }
                            } else {
                                let preset = &self.config.presets[idx];
                                let label = format!("{} ({:+}°)", preset.name, preset.angle);
                                if ui
                                    .add_sized([155.0, 26.0], egui::Button::new(label))
                                    .clicked()
                                {
                                    apply_angle = Some(preset.angle);
                                }
                            }

                            if ui.add_sized([44.0, 26.0], egui::Button::new("存")).clicked() {
                                let save_val = actual_angle.unwrap_or(self.slider_angle);
                                self.config.presets[idx].angle = save_val;
                                config_changed = true;
                            }

                            if ui
                                .add_sized(
                                    [48.0, 26.0],
                                    egui::Button::new(if is_editing { "完成" } else { "改名" }),
                                )
                                .clicked()
                            {
                                if is_editing {
                                    self.editing_preset_idx = None;
                                    config_changed = true;
                                } else {
                                    self.editing_preset_idx = Some(idx);
                                }
                            }
                        });
                    }

                    if let Some(angle) = apply_angle {
                        self.send_angle_now(angle);
                    }
                    if config_changed {
                        save_config(&self.config);
                    }

                    ui.separator();
                    if let Some(acc) = accelerometer {
                        let pitch_deg = (-acc.z).atan2(-acc.y).to_degrees();
                        let roll_deg = acc.x.atan2(-acc.y).to_degrees();
                        ui.horizontal(|ui| {
                            ui.label(format!("前後仰角：{:+.1}°", pitch_deg));
                            ui.separator();
                            let roll_color = if roll_deg.abs() <= 2.0 {
                                egui::Color32::from_rgb(134, 239, 172)
                            } else {
                                egui::Color32::from_rgb(251, 191, 36)
                            };
                            ui.label(
                                egui::RichText::new(format!("左右水平：{:+.1}°", roll_deg))
                                    .color(roll_color),
                            );
                        });
                    } else {
                        ui.label(
                            egui::RichText::new("機身水平儀：僅 Kinect 硬體支援")
                                .size(11.5)
                                .color(egui::Color32::from_rgb(148, 163, 184)),
                        );
                    }
                });
            });
        }
    }

    /// 分頁 2：Phase 4 + Phase 5 + Phase 6（隱私遮罩、虛擬背景與硬體深度去背、風格濾鏡、美肌與色彩調校）
    fn ui_effects_tab(
        &mut self,
        ui: &mut egui::Ui,
        is_kinect: bool,
        has_captured_bg: bool,
        bg_load_status: &str,
        has_ai_seg: bool,
    ) {
        let mut changed = false;

        // --- 區塊 1：一鍵暫離與隱私遮罩 ---
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(28, 32, 40))
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.strong(egui::RichText::new("隱私遮罩與畫面翻轉 (快捷鍵 M)").size(14.5));
                ui.add_space(4.0);

                if ui
                    .add_sized(
                        [ui.available_width(), 28.0],
                        egui::Button::new(if self.config.mirror_horizontal {
                            "↔ 視訊水平相反：已開啟（鏡像）"
                        } else {
                            "↔ 視訊水平相反：未開啟（正常方向）"
                        })
                        .selected(self.config.mirror_horizontal),
                    )
                    .clicked()
                {
                    self.config.mirror_horizontal = !self.config.mirror_horizontal;
                    self.mirror_flag
                        .store(self.config.mirror_horizontal, Ordering::Relaxed);
                    save_config(&self.config);
                }
                ui.add_space(4.0);

                let btn_w = (ui.available_width() - 10.0) * 0.5;
                ui.horizontal(|ui| {
                    if ui
                        .add_sized(
                            [btn_w, 28.0],
                            egui::Button::new("正常畫面")
                                .selected(self.config.effects.privacy_mode == PrivacyMode::Normal),
                        )
                        .clicked()
                    {
                        self.config.effects.privacy_mode = PrivacyMode::Normal;
                        changed = true;
                    }
                    if ui
                        .add_sized(
                            [btn_w, 28.0],
                            egui::Button::new("暫離圖卡 (AWAY)").selected(
                                self.config.effects.privacy_mode == PrivacyMode::AwayCard,
                            ),
                        )
                        .clicked()
                    {
                        self.config.effects.privacy_mode = PrivacyMode::AwayCard;
                        changed = true;
                    }
                });
                ui.horizontal(|ui| {
                    if ui
                        .add_sized(
                            [btn_w, 28.0],
                            egui::Button::new("毛玻璃模糊")
                                .selected(self.config.effects.privacy_mode == PrivacyMode::Blur),
                        )
                        .clicked()
                    {
                        self.config.effects.privacy_mode = PrivacyMode::Blur;
                        changed = true;
                    }
                    if ui
                        .add_sized(
                            [btn_w, 28.0],
                            egui::Button::new("純黑畫面")
                                .selected(self.config.effects.privacy_mode == PrivacyMode::Black),
                        )
                        .clicked()
                    {
                        self.config.effects.privacy_mode = PrivacyMode::Black;
                        changed = true;
                    }
                });
            });

        ui.add_space(8.0);

        // --- 區塊 2：虛擬背景去背與更換（支援 Kinect 硬體深度去背 / 通用空白背景減除） ---
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(28, 32, 40))
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.strong(egui::RichText::new("虛擬背景去背").size(14.5));

                let using_hw_depth = is_kinect && self.config.effects.use_kinect_depth_bg;
                let using_ai_seg = !using_hw_depth && has_ai_seg && self.config.effects.use_ai_bg;
                ui.add_enabled_ui(is_kinect, |ui| {
                    if ui
                        .checkbox(
                            &mut self.config.effects.use_kinect_depth_bg,
                            "Kinect 紅外線硬體深度去背（免擷取空白背景）",
                        )
                        .changed()
                    {
                        changed = true;
                    }
                });
                if !is_kinect {
                    ui.add_enabled_ui(has_ai_seg, |ui| {
                        let label = if has_ai_seg {
                            "🤖 AI 人像去背（ONNX 免擷取空白背景）"
                        } else {
                            "🤖 AI 人像去背（未找到 models/selfie_segmentation.onnx）"
                        };
                        if ui
                            .checkbox(&mut self.config.effects.use_ai_bg, label)
                            .changed()
                        {
                            changed = true;
                        }
                    });
                }

                let hint_text = if using_ai_seg && has_captured_bg {
                    "✨ 目前啟用：AI + 空白背景「混合雙重校準去背」（效果最佳）"
                } else if using_ai_seg {
                    "🤖 目前啟用：AI 去背（建議離席 1 秒「擷取空白背景」升級為混合去背）"
                } else if using_hw_depth && has_captured_bg {
                    "✨ 目前啟用：Kinect 深度 + 空白背景混合去背"
                } else {
                    "先離席 1 秒點「擷取空白背景」，坐回畫面即可去背換背景"
                };
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(hint_text)
                            .size(11.5)
                            .color(if (using_ai_seg || using_hw_depth) && has_captured_bg {
                                egui::Color32::from_rgb(134, 239, 172)
                            } else {
                                egui::Color32::from_rgb(148, 163, 184)
                            }),
                    )
                    .wrap(),
                );
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new(if has_captured_bg {
                                    "重新擷取空白背景"
                                } else {
                                    "擷取空白背景"
                                })
                                .strong(),
                            )
                            .fill(egui::Color32::from_rgb(37, 99, 235)),
                        )
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(WorkerCommand::CaptureBackground);
                    }
                    if has_captured_bg && ui.button("清除").clicked() {
                        let _ = self.cmd_tx.send(WorkerCommand::ClearBackground);
                    }
                });

                if !bg_load_status.is_empty() {
                    ui.label(
                        egui::RichText::new(bg_load_status)
                            .size(11.5)
                            .color(egui::Color32::from_rgb(134, 239, 172)),
                    );
                } else if self.config.effects.virtual_bg != VirtualBgMode::Off
                    && !using_hw_depth
                    && !has_captured_bg
                {
                    ui.label(
                        egui::RichText::new("⚠ 尚未擷取空白背景，請先點上方按鈕擷取")
                            .size(11.5)
                            .color(egui::Color32::from_rgb(251, 191, 36)),
                    );
                }

                ui.add_space(4.0);
                let cur_bg_label = VirtualBgMode::all_with_labels()
                    .iter()
                    .find(|(m, _)| *m == self.config.effects.virtual_bg)
                    .map(|(_, l)| *l)
                    .unwrap_or("關閉");

                egui::ComboBox::from_id_salt("virtual_bg_combo")
                    .width(ui.available_width())
                    .selected_text(format!("背景樣式：{}", cur_bg_label))
                    .show_ui(ui, |ui| {
                        for (mode, label) in VirtualBgMode::all_with_labels() {
                            if ui
                                .selectable_label(self.config.effects.virtual_bg == *mode, *label)
                                .clicked()
                            {
                                self.config.effects.virtual_bg = *mode;
                                changed = true;
                            }
                        }
                    });

                if self.config.effects.virtual_bg != VirtualBgMode::Off {
                    if using_hw_depth {
                        let mut meters = self.config.effects.kinect_depth_max_mm as f32 / 1000.0;
                        if ui
                            .add(
                                egui::Slider::new(&mut meters, 0.8..=3.5)
                                    .text("前景距離門檻")
                                    .suffix(" m"),
                            )
                            .changed()
                        {
                            self.config.effects.kinect_depth_max_mm =
                                (meters * 1000.0).round() as u16;
                            changed = true;
                        }
                    } else if ui
                        .add(
                            egui::Slider::new(&mut self.config.effects.bg_threshold, 0..=100)
                                .text("去背邊緣緊緻度"),
                        )
                        .changed()
                    {
                        changed = true;
                    }
                }

                if self.config.effects.virtual_bg == VirtualBgMode::CustomImage {
                    ui.horizontal(|ui| {
                        let resp = ui.add_sized(
                            [150.0, 24.0],
                            egui::TextEdit::singleline(&mut self.config.effects.custom_bg_path)
                                .hint_text("選擇圖片或 MP4 影片..."),
                        );
                        if resp.lost_focus() {
                            save_config(&self.config);
                        }
                        if ui.button("📂 瀏覽...").clicked() {
                            if let Some(picked) = pick_background_image_dialog() {
                                self.config.effects.custom_bg_path = picked.clone();
                                save_config(&self.config);
                                let _ = self.cmd_tx.send(WorkerCommand::LoadCustomBg(picked));
                            }
                        }
                        if ui.button("載入").clicked() {
                            save_config(&self.config);
                            let _ = self.cmd_tx.send(WorkerCommand::LoadCustomBg(
                                self.config.effects.custom_bg_path.clone(),
                            ));
                        }
                    });
                    if !bg_load_status.is_empty() {
                        ui.label(
                            egui::RichText::new(bg_load_status)
                                .size(11.0)
                                .color(egui::Color32::from_rgb(56, 189, 248)),
                        );
                    }
                }
            });

        ui.add_space(8.0);

        // --- 區塊 3：Phase 5 趣味風格濾鏡 ---
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(28, 32, 40))
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.strong(egui::RichText::new("趣味風格濾鏡").size(14.5));
                ui.add_space(4.0);

                let cur_filter_label = StyleFilter::all_with_labels()
                    .iter()
                    .find(|(f, _)| *f == self.config.effects.style_filter)
                    .map(|(_, l)| *l)
                    .unwrap_or("無濾鏡");

                egui::ComboBox::from_id_salt("style_filter_combo")
                    .width(ui.available_width())
                    .selected_text(cur_filter_label)
                    .show_ui(ui, |ui| {
                        for (filter, label) in StyleFilter::all_with_labels() {
                            if ui
                                .selectable_label(
                                    self.config.effects.style_filter == *filter,
                                    *label,
                                )
                                .clicked()
                            {
                                self.config.effects.style_filter = *filter;
                                changed = true;
                            }
                        }
                    });

                if self.config.effects.style_filter != StyleFilter::None {
                    if ui
                        .add(
                            egui::Slider::new(&mut self.config.effects.filter_strength, 0..=100)
                                .text("濾鏡強度")
                                .suffix("%"),
                        )
                        .changed()
                    {
                        changed = true;
                    }
                }
            });

        ui.add_space(8.0);

        // --- 區塊 4：柔膚美肌與即時色彩調校 ---
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(28, 32, 40))
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong(egui::RichText::new("美肌與色彩調校").size(14.5));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("全部重置").clicked() {
                            self.config.effects.reset_adjustments();
                            changed = true;
                        }
                    });
                });
                ui.add_space(4.0);

                if ui
                    .add(
                        egui::Slider::new(&mut self.config.effects.skin_smooth, 0..=100)
                            .text("柔膚美肌")
                            .suffix("%"),
                    )
                    .changed()
                {
                    changed = true;
                }
                if ui
                    .add(
                        egui::Slider::new(&mut self.config.effects.brightness, -100..=100)
                            .text("亮度"),
                    )
                    .changed()
                {
                    changed = true;
                }
                if ui
                    .add(
                        egui::Slider::new(&mut self.config.effects.contrast, -100..=100)
                            .text("對比"),
                    )
                    .changed()
                {
                    changed = true;
                }
                if ui
                    .add(
                        egui::Slider::new(&mut self.config.effects.saturation, -100..=100)
                            .text("飽和度"),
                    )
                    .changed()
                {
                    changed = true;
                }
                if ui
                    .add(
                        egui::Slider::new(&mut self.config.effects.warmth, -100..=100)
                            .text("色溫 (冷 ←→ 暖)"),
                    )
                    .changed()
                {
                    changed = true;
                }
            });

        if changed {
            self.sync_effects();
        }
    }

    /// 分頁 3：Phase 8/9 浮動粒子試放、Kinect/AI 動態手勢與自訂姿勢錄製
    fn ui_gestures_tab(
        &mut self,
        ui: &mut egui::Ui,
        is_kinect: bool,
        has_ai_pose: bool,
        last_gesture_event: &str,
    ) {
        // --- 區塊 1：一鍵試放浮動粒子特效（通用於 Kinect 與一般 Webcam） ---
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(28, 32, 40))
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.strong(egui::RichText::new("互動粒子特效 (全來源通用)").size(14.5));
                ui.label(
                    egui::RichText::new("點擊按鈕立即從畫面底部飄起特效圖示，通話對方也會看到！")
                        .size(11.5)
                        .color(egui::Color32::from_rgb(148, 163, 184)),
                );
                ui.add_space(4.0);
                let btn_w = (ui.available_width() - 10.0) * 0.5;
                ui.horizontal(|ui| {
                    if ui
                        .add_sized([btn_w, 28.0], egui::Button::new("👏 拍手掌聲"))
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(WorkerCommand::SpawnParticles(ParticleKind::Clap));
                    }
                    if ui
                        .add_sized([btn_w, 28.0], egui::Button::new("❤️ 漂浮愛心"))
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(WorkerCommand::SpawnParticles(ParticleKind::Heart));
                    }
                });
                ui.horizontal(|ui| {
                    if ui
                        .add_sized([btn_w, 28.0], egui::Button::new("✨ 閃耀星星"))
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(WorkerCommand::SpawnParticles(ParticleKind::Sparkle));
                    }
                    if ui
                        .add_sized([btn_w, 28.0], egui::Button::new("👍 按讚圖示"))
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(WorkerCommand::SpawnParticles(ParticleKind::ThumbsUp));
                    }
                });
                ui.horizontal(|ui| {
                    if ui
                        .add_sized([btn_w, 28.0], egui::Button::new("⚡ 落雷"))
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(WorkerCommand::TriggerLightning);
                    }
                    if ui
                        .add_sized([btn_w, 28.0], egui::Button::new("⚔️ 發光長劍"))
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(WorkerCommand::TriggerSword);
                    }
                });
                ui.horizontal(|ui| {
                    if ui
                        .add_sized([btn_w, 28.0], egui::Button::new("🪧 好棒棒~扁額"))
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(WorkerCommand::TriggerPlaque);
                    }
                    if ui
                        .add_sized([btn_w, 28.0], egui::Button::new("🔥 火焰鬥氣"))
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(WorkerCommand::TriggerFlameAura);
                    }
                });
                if ui
                    .add_sized([ui.available_width(), 28.0], egui::Button::new("🏀 投籃空心入網"))
                    .clicked()
                {
                    let _ = self.cmd_tx.send(WorkerCommand::TriggerBasketballShot);
                }
                ui.horizontal(|ui| {
                    let btn_w = (ui.available_width() - 8.0) * 0.5;
                    if ui
                        .add_sized([btn_w, 28.0], egui::Button::new("🥊 拳擊手套"))
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(WorkerCommand::TriggerBoxingGloves);
                    }
                    if ui
                        .add_sized([btn_w, 28.0], egui::Button::new("💥 波動氣功"))
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(WorkerCommand::TriggerKamehameha);
                    }
                });
            });

        ui.add_space(8.0);

        // --- 區塊 2：Kinect / AI 內建動態手勢綁定 ---
        let skeleton_ready = is_kinect || has_ai_pose;
        let mut gestures_changed = false;
        let custom_events = self.config.gestures.custom_system_events.clone();
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(28, 32, 40))
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.add_enabled_ui(skeleton_ready, |ui| {
                    ui.horizontal(|ui| {
                        ui.strong(egui::RichText::new("骨架手勢觸發 (Kinect / AI)").size(14.5));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .checkbox(&mut self.config.gestures.enabled, "啟用")
                                .changed()
                            {
                                gestures_changed = true;
                            }
                        });
                    });

                    if !skeleton_ready {
                        ui.label(
                            egui::RichText::new(
                                "ℹ 需使用 Kinect 或於 models/ 放置 movenet_lightning.onnx",
                            )
                            .size(11.5)
                            .color(egui::Color32::from_rgb(251, 191, 36)),
                        );
                    } else if !is_kinect && has_ai_pose {
                        ui.label(
                            egui::RichText::new("🤖 已啟用一般 Webcam AI 2D 骨架追蹤（無需 Kinect）")
                                .size(11.5)
                                .color(egui::Color32::from_rgb(52, 211, 153)),
                        );
                    }
                    if skeleton_ready && !last_gesture_event.is_empty() {
                        ui.label(
                            egui::RichText::new(last_gesture_event)
                                .size(11.5)
                                .color(egui::Color32::from_rgb(56, 189, 248)),
                        );
                    }

                    ui.add_space(4.0);
                    gestures_changed |= gesture_action_row(
                        ui,
                        "gesture_clap",
                        "拍手：",
                        &mut self.config.gestures.on_clap,
                        &custom_events,
                    );
                    gestures_changed |= gesture_action_row(
                        ui,
                        "gesture_wave_right",
                        "右手揮手：",
                        &mut self.config.gestures.on_wave_right,
                        &custom_events,
                    );
                    gestures_changed |= gesture_action_row(
                        ui,
                        "gesture_wave_left",
                        "左手揮手：",
                        &mut self.config.gestures.on_wave_left,
                        &custom_events,
                    );
                    gestures_changed |= gesture_action_row(
                        ui,
                        "gesture_handsup",
                        "雙手舉高：",
                        &mut self.config.gestures.on_hands_up,
                        &custom_events,
                    );
                    gestures_changed |= gesture_action_row(
                        ui,
                        "gesture_hands_on_head",
                        "雙手碰頭：",
                        &mut self.config.gestures.on_hands_on_head,
                        &custom_events,
                    );
                    gestures_changed |= gesture_action_row(
                        ui,
                        "gesture_right_hand_head",
                        "右手碰頭：",
                        &mut self.config.gestures.on_right_hand_head,
                        &custom_events,
                    );
                    gestures_changed |= gesture_action_row(
                        ui,
                        "gesture_left_hand_head",
                        "左手碰頭：",
                        &mut self.config.gestures.on_left_hand_head,
                        &custom_events,
                    );
                    gestures_changed |= gesture_action_row(
                        ui,
                        "gesture_right_arm_90",
                        "右手高舉：",
                        &mut self.config.gestures.on_right_arm_90,
                        &custom_events,
                    );
                    gestures_changed |= gesture_action_row(
                        ui,
                        "gesture_left_arm_up",
                        "左手高舉：",
                        &mut self.config.gestures.on_left_arm_up,
                        &custom_events,
                    );
                    gestures_changed |= gesture_action_row(
                        ui,
                        "gesture_punch_right",
                        "右手出拳：",
                        &mut self.config.gestures.on_punch_right,
                        &custom_events,
                    );
                    gestures_changed |= gesture_action_row(
                        ui,
                        "gesture_punch_left",
                        "左手出拳：",
                        &mut self.config.gestures.on_punch_left,
                        &custom_events,
                    );
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if ui
                            .button("💾 儲存目前手勢設定 (立即生效且為下次預設)")
                            .clicked()
                        {
                            gestures_changed = true;
                            if let Ok(mut st) = self.shared.lock() {
                                st.last_gesture_event =
                                    "✓ 已套用並儲存手勢設定（立即生效且為下次預設）".to_string();
                            }
                        }
                        if ui
                            .button("🧹 全部設為不觸發")
                            .on_hover_text("將所有內建手勢重設為「不觸發」，僅保留自訂觸發規則")
                            .clicked()
                        {
                            let custom_poses = self.config.gestures.custom_poses.clone();
                            let grid_rules = self.config.gestures.grid_rules.clone();
                            let enabled = self.config.gestures.enabled;
                            self.config.gestures = GestureSettings {
                                enabled,
                                custom_poses,
                                grid_rules,
                                ..GestureSettings::default()
                            };
                            gestures_changed = true;
                            if let Ok(mut st) = self.shared.lock() {
                                st.last_gesture_event =
                                    "已將所有內建手勢清空為「不觸發」".to_string();
                            }
                        }
                    });
                });
            });

        ui.add_space(8.0);

        // --- 手部偵測診斷疊加層開關（於預覽畫面繪製 ROI 框、21 點關鍵點與即時分數） ---
        ui.horizontal(|ui| {
            let mut on = self
                .shared
                .lock()
                .map(|st| st.hand_debug_overlay)
                .unwrap_or(false);
            if ui
                .checkbox(&mut on, "🔬 手部偵測診斷疊加層")
                .on_hover_text(
                    "在預覽畫面疊加 ROI 裁切框、21 點手部關鍵點與即時握／開分數，供現場微調判定門檻",
                )
                .changed()
            {
                if let Ok(mut st) = self.shared.lock() {
                    st.hand_debug_overlay = on;
                    if !on {
                        st.hand_debug = None;
                    }
                }
            }
        });
        ui.add_space(8.0);

        // --- 區塊 2.5：九宮格手部位置觸發設定（格子 A＋手部 A，可選「即觸發」或「且」格子 B＋手部 B） ---
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(28, 32, 40))
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.add_enabled_ui(skeleton_ready, |ui| {
                    ui.strong(egui::RichText::new("九宮格位置觸發 (可自訂觸發秒數)").size(14.5));
                    ui.label(
                        egui::RichText::new(
                            "選格子(A)與手部(A)，後方可選「即觸發」或「且」搭配格子(B)＋手部(B)，並設定觸發秒數",
                        )
                        .size(11.5)
                        .color(egui::Color32::from_rgb(148, 163, 184)),
                    );
                    ui.add_space(4.0);

                    ui.horizontal(|ui| {
                        ui.label("格子(A)：");
                        egui::ComboBox::from_id_salt("grid_rule_cell")
                            .width(72.0)
                            .selected_text(grid_cell_b_label(self.new_grid_cell))
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut self.new_grid_cell, 0, "全部格子");
                                for c in 1..=9u8 {
                                    ui.selectable_value(
                                        &mut self.new_grid_cell,
                                        c,
                                        format!("格 {}", c),
                                    );
                                }
                            });

                        ui.label("手部(A)：");
                        egui::ComboBox::from_id_salt("grid_rule_hand")
                            .width(102.0)
                            .selected_text(self.new_grid_hand.label())
                            .show_ui(ui, |ui| {
                                for &(h, lbl) in GridHandTarget::all_with_labels() {
                                    ui.selectable_value(&mut self.new_grid_hand, h, lbl);
                                }
                            });

                        egui::ComboBox::from_id_salt("grid_rule_filter_a")
                            .width(106.0)
                            .selected_text(self.new_grid_filter.label())
                            .show_ui(ui, |ui| {
                                for &(f, lbl) in GridConditionFilter::all_with_labels() {
                                    ui.selectable_value(&mut self.new_grid_filter, f, lbl);
                                }
                            });

                        egui::ComboBox::from_id_salt("grid_rule_use_and")
                            .width(64.0)
                            .selected_text(if self.new_grid_use_and { "且" } else { "即觸發" })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut self.new_grid_use_and, false, "即觸發");
                                ui.selectable_value(&mut self.new_grid_use_and, true, "且");
                            });
                    });

                    if self.new_grid_use_and {
                        ui.horizontal(|ui| {
                            ui.label("格子(B)：");
                            egui::ComboBox::from_id_salt("grid_rule_cell_b")
                                .width(72.0)
                                .selected_text(grid_cell_b_label(self.new_grid_cell_b))
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut self.new_grid_cell_b,
                                        0,
                                        "全部格子",
                                    );
                                    for c in 1..=9u8 {
                                        ui.selectable_value(
                                            &mut self.new_grid_cell_b,
                                            c,
                                            format!("格 {}", c),
                                        );
                                    }
                                });

                            ui.label("手部(B)：");
                            egui::ComboBox::from_id_salt("grid_rule_hand_b")
                                .width(102.0)
                                .selected_text(self.new_grid_hand_b.label())
                                .show_ui(ui, |ui| {
                                    for &(h, lbl) in GridSecondaryHandTarget::all_with_labels() {
                                        ui.selectable_value(&mut self.new_grid_hand_b, h, lbl);
                                    }
                                });

                            egui::ComboBox::from_id_salt("grid_rule_filter_b")
                                .width(106.0)
                                .selected_text(self.new_grid_filter_b.label())
                                .show_ui(ui, |ui| {
                                    for &(f, lbl) in GridConditionFilter::all_with_labels() {
                                        ui.selectable_value(&mut self.new_grid_filter_b, f, lbl);
                                    }
                                });
                        });
                    }

                    ui.horizontal(|ui| {
                        ui.label("觸發時機：");
                        let timing_lbl = if self.new_grid_hold_secs <= 0.01 {
                            "一符合就觸發 (0秒)".to_string()
                        } else {
                            format!("維持 {:.1} 秒觸發", self.new_grid_hold_secs)
                        };
                        egui::ComboBox::from_id_salt("grid_rule_hold_preset")
                            .width(142.0)
                            .selected_text(timing_lbl)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.new_grid_hold_secs,
                                    0.0,
                                    "一符合就觸發 (0秒)",
                                );
                                ui.selectable_value(
                                    &mut self.new_grid_hold_secs,
                                    0.5,
                                    "維持 0.5 秒觸發",
                                );
                                ui.selectable_value(
                                    &mut self.new_grid_hold_secs,
                                    1.0,
                                    "維持 1.0 秒觸發",
                                );
                                ui.selectable_value(
                                    &mut self.new_grid_hold_secs,
                                    2.0,
                                    "維持 2.0 秒觸發",
                                );
                                ui.selectable_value(
                                    &mut self.new_grid_hold_secs,
                                    3.0,
                                    "維持 3.0 秒觸發",
                                );
                                ui.selectable_value(
                                    &mut self.new_grid_hold_secs,
                                    5.0,
                                    "維持 5.0 秒觸發",
                                );
                            });
                        ui.add(
                            egui::DragValue::new(&mut self.new_grid_hold_secs)
                                .range(0.0..=30.0)
                                .speed(0.1)
                                .fixed_decimals(1)
                                .suffix(" 秒"),
                        );
                    });

                    gestures_changed |= gesture_action_row(
                        ui,
                        "grid_rule_action",
                        "對應特效：",
                        &mut self.new_grid_action,
                        &custom_events,
                    );

                    if ui
                        .add_sized(
                            [ui.available_width(), 28.0],
                            egui::Button::new("➕ 新增格子觸發規則（立即生效）"),
                        )
                        .clicked()
                    {
                        let rule = GridZoneRule {
                            cell: self.new_grid_cell,
                            hand: self.new_grid_hand,
                            filter_a: self.new_grid_filter,
                            use_and: self.new_grid_use_and,
                            cell_b: self.new_grid_cell_b,
                            hand_b: self.new_grid_hand_b,
                            filter_b: self.new_grid_filter_b,
                            hold_secs: self.new_grid_hold_secs.clamp(0.0, 30.0),
                            action: self.new_grid_action,
                        };
                        let rule_desc = format_grid_rule_desc(&rule);
                        let timing_desc = if rule.hold_secs <= 0.01 {
                            "立即觸發".to_string()
                        } else {
                            format!("維持{:.1}秒", rule.hold_secs)
                        };
                        let action_lbl = rule.action.label_with_custom(&custom_events);
                        self.config.gestures.grid_rules.push(rule);
                        gestures_changed = true;
                        if let Ok(mut st) = self.shared.lock() {
                            st.last_gesture_event = format!(
                                "✓ 已新增九宮格 {} [{}] → {}",
                                rule_desc, timing_desc, action_lbl
                            );
                        }
                    }

                    if !self.config.gestures.grid_rules.is_empty() {
                        ui.add_space(4.0);
                        ui.separator();
                        let mut del_grid_idx: Option<usize> = None;
                        for (idx, rule) in self.config.gestures.grid_rules.iter().enumerate() {
                            let timing_tag = if rule.hold_secs <= 0.01 {
                                "立即".to_string()
                            } else {
                                format!("維持{:.1}秒", rule.hold_secs)
                            };
                            let action_lbl = rule.action.label_with_custom(&custom_events);
                            let label = format!(
                                "{} [{}] → {}",
                                format_grid_rule_desc(rule),
                                timing_tag,
                                action_lbl
                            );
                            ui.horizontal(|ui| {
                                if ui.small_button("🗑 刪除").clicked() {
                                    del_grid_idx = Some(idx);
                                }
                                ui.add(
                                    egui::Label::new(egui::RichText::new(label).size(12.0))
                                        .wrap(),
                                );
                            });
                        }
                        if let Some(idx) = del_grid_idx {
                            self.config.gestures.grid_rules.remove(idx);
                            gestures_changed = true;
                        }
                    }
                });
            });

        ui.add_space(8.0);

        // --- 區塊 3：自訂靜態姿勢錄製（Pose Recorder） ---
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(28, 32, 40))
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.add_enabled_ui(skeleton_ready, |ui| {
                    ui.strong(egui::RichText::new("自訂姿勢錄製 (Pose Recorder)").size(14.5));
                    ui.label(
                        egui::RichText::new("設定動作名稱與觸發事件，點錄製後於 3 秒內擺好姿勢")
                            .size(11.5)
                            .color(egui::Color32::from_rgb(148, 163, 184)),
                    );
                    ui.add_space(4.0);

                    ui.horizontal(|ui| {
                        ui.label("名稱：");
                        ui.add_sized(
                            [130.0, 24.0],
                            egui::TextEdit::singleline(&mut self.new_pose_name),
                        );
                    });

                    gestures_changed |= gesture_action_row(
                        ui,
                        "new_pose_action",
                        "觸發事件：",
                        &mut self.new_pose_action,
                        &custom_events,
                    );

                    ui.add_space(4.0);
                    if let Some(deadline) = self.pose_record_deadline {
                        let rem = deadline
                            .saturating_duration_since(Instant::now())
                            .as_secs_f32();
                        ui.label(
                            egui::RichText::new(format!("⏱ 請擺好姿勢... {:.1} 秒後擷取", rem))
                                .strong()
                                .color(egui::Color32::from_rgb(251, 191, 36)),
                        );
                    } else if ui
                        .add_sized(
                            [ui.available_width(), 28.0],
                            egui::Button::new(
                                egui::RichText::new("開始 3 秒倒數錄製新姿勢").strong(),
                            )
                            .fill(egui::Color32::from_rgb(37, 99, 235)),
                        )
                        .clicked()
                    {
                        self.pose_record_deadline = Some(Instant::now() + Duration::from_secs(3));
                    }

                    if !self.config.gestures.custom_poses.is_empty() {
                        ui.separator();
                        ui.label(egui::RichText::new("已儲存的自訂姿勢").size(12.5));
                        let mut remove_idx: Option<usize> = None;
                        for (idx, pose) in self.config.gestures.custom_poses.iter().enumerate() {
                            ui.horizontal(|ui| {
                                ui.label(format!(
                                    "• {} → {}",
                                    pose.name,
                                    pose.action.label_with_custom(&custom_events)
                                ));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.button("刪").clicked() {
                                            remove_idx = Some(idx);
                                        }
                                    },
                                );
                            });
                        }
                        if let Some(idx) = remove_idx {
                            self.config.gestures.custom_poses.remove(idx);
                            gestures_changed = true;
                        }
                    }
                });
            });

        ui.add_space(8.0);

        // --- 區塊 4：自訂系統事件（設定名稱並選擇應用程式，可於上方各手勢／九宮格中選用） ---
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(28, 32, 40))
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.strong(egui::RichText::new("自訂系統事件（開啟應用程式）").size(14.5));
                ui.label(
                    egui::RichText::new(
                        "先輸入事件名稱並選擇應用程式，建立後即可於上方手勢或九宮格規則中選用",
                    )
                    .size(11.5)
                    .color(egui::Color32::from_rgb(148, 163, 184)),
                );
                ui.add_space(4.0);

                ui.horizontal(|ui| {
                    ui.label("事件名稱：");
                    ui.add_sized(
                        [ui.available_width(), 24.0],
                        egui::TextEdit::singleline(&mut self.new_sys_event_name),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("應用程式：");
                    if ui.button("📂 選擇程式...").clicked() {
                        if let Some(path) = pick_app_file() {
                            self.new_sys_event_app = path;
                        }
                    }
                    ui.add_sized(
                        [ui.available_width(), 24.0],
                        egui::TextEdit::singleline(&mut self.new_sys_event_app),
                    );
                });

                if ui
                    .add_sized(
                        [ui.available_width(), 28.0],
                        egui::Button::new("➕ 新增自訂系統事件（立即加入選單）"),
                    )
                    .clicked()
                {
                    let name = self.new_sys_event_name.trim().to_string();
                    let app_path = self.new_sys_event_app.trim().to_string();
                    if !name.is_empty() && !app_path.is_empty() {
                        let next_id = self
                            .config
                            .gestures
                            .custom_system_events
                            .iter()
                            .map(|e| e.id)
                            .max()
                            .unwrap_or(0)
                            + 1;
                        self.config.gestures.custom_system_events.push(
                            CustomSystemEvent {
                                id: next_id,
                                name: name.clone(),
                                app_path,
                            },
                        );
                        gestures_changed = true;
                        if let Ok(mut st) = self.shared.lock() {
                            st.last_gesture_event =
                                format!("✓ 已新增自訂系統事件「{}」", name);
                        }
                    }
                }

                if !self.config.gestures.custom_system_events.is_empty() {
                    ui.add_space(4.0);
                    ui.separator();
                    let mut del_sys_idx: Option<usize> = None;
                    for (idx, ev) in self
                        .config
                        .gestures
                        .custom_system_events
                        .iter()
                        .enumerate()
                    {
                        ui.horizontal(|ui| {
                            if ui.small_button("🗑 刪除").clicked() {
                                del_sys_idx = Some(idx);
                            }
                            if ui
                                .small_button("▶ 測試")
                                .on_hover_text("立即試跑此應用程式")
                                .clicked()
                            {
                                launch_custom_system_event(&ev.app_path);
                            }
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(format!(
                                        "{} → {}",
                                        ev.name, ev.app_path
                                    ))
                                    .size(12.0),
                                )
                                .wrap(),
                            );
                        });
                    }
                    if let Some(idx) = del_sys_idx {
                        self.config.gestures.custom_system_events.remove(idx);
                        gestures_changed = true;
                    }
                }
            });

        if gestures_changed {
            self.sync_gestures();
        }
    }

    /// 分頁 4：虛擬角色（輪廓材質變身、影分身之術與動態頭套／自訂 PNG 頭像）
    fn ui_avatar_tab(
        &mut self,
        ui: &mut egui::Ui,
        is_kinect: bool,
        has_ai_seg: bool,
        has_ai_pose: bool,
        avatar_status: &str,
    ) {
        let mut changed = false;
        let seg_ready = is_kinect || has_ai_seg;
        let pose_ready = is_kinect || has_ai_pose;

        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(28, 32, 40))
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong(egui::RichText::new("🎭 虛擬角色總開關").size(15.0));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .checkbox(&mut self.config.avatar.enabled, "啟用虛擬角色")
                            .changed()
                        {
                            changed = true;
                        }
                    });
                });
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(
                            "結合去背輪廓與骨架追蹤，把真人替換成各種酷炫材質、影分身或動態 VTuber 頭套（建議搭配「特效/背景」分頁的虛擬背景一起使用）",
                        )
                        .size(11.5)
                        .color(egui::Color32::from_rgb(148, 163, 184)),
                    )
                    .wrap(),
                );
            });

        ui.add_space(8.0);

        // --- 區塊 1：輪廓材質變身與影分身之術 ---
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(28, 32, 40))
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.add_enabled_ui(self.config.avatar.enabled && seg_ready, |ui| {
                    ui.strong(egui::RichText::new("人物輪廓材質變身（動作 100% 同步）").size(14.5));
                    if !seg_ready {
                        ui.label(
                            egui::RichText::new("⚠ 需要 Kinect 深度或 models/ 人像去背模型")
                                .size(11.5)
                                .color(egui::Color32::from_rgb(251, 191, 36)),
                        );
                    }
                    ui.add_space(4.0);

                    ui.horizontal(|ui| {
                        ui.label("變身材質：");
                        egui::ComboBox::from_id_salt("avatar_silhouette_mat")
                            .width(ui.available_width())
                            .selected_text(self.config.avatar.silhouette_material.label())
                            .show_ui(ui, |ui| {
                                for &(mat, lbl) in SilhouetteMaterial::all_with_labels() {
                                    if ui
                                        .selectable_label(
                                            self.config.avatar.silhouette_material == mat,
                                            lbl,
                                        )
                                        .clicked()
                                    {
                                        self.config.avatar.silhouette_material = mat;
                                        changed = true;
                                    }
                                }
                            });
                    });

                    ui.add_space(4.0);
                    if ui
                        .checkbox(
                            &mut self.config.avatar.enable_clones,
                            "👥 開啟「影分身之術」（左右雙重延遲殘影分身）",
                        )
                        .changed()
                    {
                        changed = true;
                    }
                });
            });

        ui.add_space(8.0);

        // --- 區塊 2：動態 VTuber 頭套／自訂 PNG 頭像 ---
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(28, 32, 40))
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.add_enabled_ui(self.config.avatar.enabled && pose_ready, |ui| {
                    ui.strong(egui::RichText::new("動態頭套 / 自訂 PNG 頭像").size(14.5));
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(
                                "自動跟隨頭部位置與肩膀寬度縮放；比出 ✌️/🤟 切換愛心眼，比出 👍 戴上酷炫墨鏡！",
                            )
                            .size(11.5)
                            .color(egui::Color32::from_rgb(148, 163, 184)),
                        )
                        .wrap(),
                    );
                    ui.add_space(4.0);

                    ui.horizontal(|ui| {
                        ui.label("頭部替換：");
                        egui::ComboBox::from_id_salt("avatar_head_mask")
                            .width(ui.available_width())
                            .selected_text(self.config.avatar.head_mask.label())
                            .show_ui(ui, |ui| {
                                for &(kind, lbl) in HeadMaskKind::all_with_labels() {
                                    if ui
                                        .selectable_label(self.config.avatar.head_mask == kind, lbl)
                                        .clicked()
                                    {
                                        self.config.avatar.head_mask = kind;
                                        changed = true;
                                    }
                                }
                            });
                    });

                    ui.horizontal(|ui| {
                        ui.label("頭套大小：");
                        if ui
                            .add(
                                egui::Slider::new(&mut self.config.avatar.head_scale, 0.6..=1.8)
                                    .step_by(0.05)
                                    .suffix("x"),
                            )
                            .changed()
                        {
                            changed = true;
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Y 軸微調：");
                        if ui
                            .add(
                                egui::Slider::new(
                                    &mut self.config.avatar.head_y_offset,
                                    -120.0..=120.0,
                                )
                                .step_by(2.0)
                                .suffix(" px"),
                            )
                            .changed()
                        {
                            changed = true;
                        }
                    });

                    if self.config.avatar.head_mask == HeadMaskKind::CustomPng {
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if ui.button("📂 選擇 PNG 頭像...").clicked() {
                                if let Some(path) = pick_avatar_head_png() {
                                    self.config.avatar.custom_head_png = path.clone();
                                    let _ = self
                                        .cmd_tx
                                        .send(WorkerCommand::LoadCustomAvatarHead(path));
                                    changed = true;
                                }
                            }
                            if !self.config.avatar.custom_head_png.is_empty()
                                && ui.button("清除").clicked()
                            {
                                self.config.avatar.custom_head_png.clear();
                                let _ = self
                                    .cmd_tx
                                    .send(WorkerCommand::LoadCustomAvatarHead(String::new()));
                                changed = true;
                            }
                        });
                        if !avatar_status.is_empty() {
                            ui.label(
                                egui::RichText::new(avatar_status)
                                    .size(11.5)
                                    .color(egui::Color32::from_rgb(134, 239, 172)),
                            );
                        }
                    }
                });
            });

        ui.add_space(8.0);

        // --- 區塊 3：全身虛擬角色替身（路線二：本人消失，全身偶登場） ---
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(28, 32, 40))
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.add_enabled_ui(self.config.avatar.enabled && pose_ready, |ui| {
                    ui.strong(egui::RichText::new("全身虛擬角色替身（本人消失）").size(14.5));
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(
                                "自動以背景抹除本人，改由全身虛擬角色依你的骨架與手勢同步演出",
                            )
                            .size(11.5)
                            .color(egui::Color32::from_rgb(148, 163, 184)),
                        )
                        .wrap(),
                    );
                    ui.add_space(4.0);

                    ui.horizontal(|ui| {
                        ui.label("全身角色：");
                        egui::ComboBox::from_id_salt("avatar_full_body")
                            .width(ui.available_width())
                            .selected_text(self.config.avatar.full_body_avatar.label())
                            .show_ui(ui, |ui| {
                                for &(fb, lbl) in FullBodyAvatarKind::all_with_labels() {
                                    if ui
                                        .selectable_label(
                                            self.config.avatar.full_body_avatar == fb,
                                            lbl,
                                        )
                                        .clicked()
                                    {
                                        self.config.avatar.full_body_avatar = fb;
                                        changed = true;
                                    }
                                }
                            });
                    });

                    if self.config.avatar.full_body_avatar == FullBodyAvatarKind::Model3D {
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label("內建 3D 款式：");
                            egui::ComboBox::from_id_salt("builtin_3d_kind")
                                .width(ui.available_width())
                                .selected_text(self.config.avatar.builtin_3d_model.label())
                                .show_ui(ui, |ui| {
                                    for &(kind, lbl) in
                                        kinect_tilt::avatar_3d::Builtin3DModelKind::all_with_labels()
                                    {
                                        if ui
                                            .selectable_label(
                                                self.config.avatar.builtin_3d_model == kind,
                                                lbl,
                                            )
                                            .clicked()
                                        {
                                            self.config.avatar.builtin_3d_model = kind;
                                            self.config.avatar.vrm_model_path.clear();
                                            let _ = self
                                                .cmd_tx
                                                .send(WorkerCommand::SelectBuiltin3DModel(kind));
                                            changed = true;
                                        }
                                    }
                                });
                        });
                        ui.add_space(4.0);
                        if ui
                            .checkbox(
                                &mut self.config.avatar.keep_real_head_in_3d,
                                "🧑 保留本人真實頭部（僅身體穿戴 3D 機甲）",
                            )
                            .changed()
                        {
                            changed = true;
                        }
                        ui.horizontal(|ui| {
                            ui.label("身體大小：");
                            if ui
                                .add(
                                    egui::Slider::new(
                                        &mut self.config.avatar.body_3d_scale,
                                        0.6..=1.8,
                                    )
                                    .step_by(0.05)
                                    .suffix("x"),
                                )
                                .changed()
                            {
                                changed = true;
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.label("Y 軸微調：");
                            if ui
                                .add(
                                    egui::Slider::new(
                                        &mut self.config.avatar.body_3d_y_offset,
                                        -120.0..=120.0,
                                    )
                                    .step_by(2.0)
                                    .suffix(" px"),
                                )
                                .changed()
                            {
                                changed = true;
                            }
                        });
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if ui.button("📂 載入 VRM / GLB 模型...").clicked() {
                                if let Some(path) = pick_vrm_or_glb_model() {
                                    self.config.avatar.vrm_model_path = path.clone();
                                    let _ = self
                                        .cmd_tx
                                        .send(WorkerCommand::LoadVrmModel(path));
                                    changed = true;
                                }
                            }
                            if !self.config.avatar.vrm_model_path.is_empty()
                                && ui.button("切回內建 3D 角色").clicked()
                            {
                                self.config.avatar.vrm_model_path.clear();
                                let _ = self
                                    .cmd_tx
                                    .send(WorkerCommand::LoadVrmModel(String::new()));
                                changed = true;
                            }
                        });
                        let model_hint = if self.config.avatar.vrm_model_path.is_empty() {
                            format!(
                                "目前使用：{}（支援 Kinect 與一般 Webcam 即時動作追蹤）",
                                self.config.avatar.builtin_3d_model.label()
                            )
                        } else {
                            format!("目前模型：{}", self.config.avatar.vrm_model_path)
                        };
                        ui.label(
                            egui::RichText::new(model_hint)
                                .size(11.5)
                                .color(egui::Color32::from_rgb(160, 210, 255)),
                        );
                        if !avatar_status.is_empty() {
                            ui.label(
                                egui::RichText::new(avatar_status)
                                    .size(11.5)
                                    .color(egui::Color32::from_rgb(130, 225, 160)),
                            );
                        }
                    }
                });
            });

        ui.add_space(8.0);

        // --- 區塊 4：AR 虛擬換裝 / 配件（保留真實臉部） ---
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(28, 32, 40))
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.add_enabled_ui(self.config.avatar.enabled && pose_ready, |ui| {
                    ui.strong(egui::RichText::new("AR 虛擬換裝 / 配件").size(14.5));
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label("服裝配件：");
                        egui::ComboBox::from_id_salt("avatar_outfit")
                            .width(ui.available_width())
                            .selected_text(self.config.avatar.outfit.label())
                            .show_ui(ui, |ui| {
                                for &(of, lbl) in OutfitOverlayKind::all_with_labels() {
                                    if ui
                                        .selectable_label(self.config.avatar.outfit == of, lbl)
                                        .clicked()
                                    {
                                        self.config.avatar.outfit = of;
                                        changed = true;
                                    }
                                }
                            });
                    });
                    ui.horizontal(|ui| {
                        ui.label("服裝大小：");
                        if ui
                            .add(
                                egui::Slider::new(&mut self.config.avatar.outfit_scale, 0.6..=1.8)
                                    .step_by(0.05)
                                    .suffix("x"),
                            )
                            .changed()
                        {
                            changed = true;
                        }
                    });
                    ui.add_space(4.0);
                    let combo_active = self.config.avatar.head_mask != HeadMaskKind::None
                        && self.config.avatar.outfit != OutfitOverlayKind::None
                        && self.config.avatar.full_body_avatar == FullBodyAvatarKind::None;
                    let hint_txt = if combo_active {
                        "✓ 已觸發聯動模式：同時套用頭套＋換裝，已隱藏真人並僅以背景＋模擬替身合成。"
                    } else {
                        "提示：若同時套用「動態頭套」與「AR 虛擬換裝」，將自動隱藏真人僅保留背景＋模擬替身。"
                    };
                    ui.label(
                        egui::RichText::new(hint_txt)
                            .size(11.5)
                            .color(if combo_active {
                                egui::Color32::from_rgb(130, 225, 160)
                            } else {
                                egui::Color32::from_rgb(165, 175, 195)
                            }),
                    );
                });
            });

        if changed {
            save_config(&self.config);
            let _ = self
                .cmd_tx
                .send(WorkerCommand::UpdateAvatar(self.config.avatar.clone()));
        }
    }
}

/// 繪製單一「手勢名稱 + 觸發動作下拉選單」輔助列（含預設特效、系統事件與自訂系統事件）
fn gesture_action_row(
    ui: &mut egui::Ui,
    id_salt: &str,
    title: &str,
    action: &mut GestureAction,
    custom_events: &[CustomSystemEvent],
) -> bool {
    let mut changed = false;
    let selected_lbl = action.label_with_custom(custom_events);
    ui.horizontal(|ui| {
        ui.label(title);
        egui::ComboBox::from_id_salt(id_salt)
            .width(ui.available_width())
            .selected_text(selected_lbl)
            .show_ui(ui, |ui| {
                for (opt, label) in GestureAction::all_with_labels() {
                    if ui.selectable_label(*action == *opt, *label).clicked() {
                        *action = *opt;
                        changed = true;
                    }
                }
                if !custom_events.is_empty() {
                    ui.separator();
                    for ev in custom_events {
                        let opt = GestureAction::CustomSystemEvent(ev.id);
                        let lbl = format!("自訂系統：{}", ev.name);
                        if ui.selectable_label(*action == opt, lbl).clicked() {
                            *action = opt;
                            changed = true;
                        }
                    }
                }
            });
    });
    changed
}

/// 繪製未開啟預覽畫面時的深色提示卡片
fn draw_placeholder(ui: &mut egui::Ui, rect: egui::Rect, title: &str, subtitle: Option<&str>) {
    ui.painter().rect_filled(
        rect,
        egui::CornerRadius::same(8),
        egui::Color32::from_rgb(14, 17, 22),
    );

    let center = rect.center();
    ui.painter().text(
        egui::pos2(center.x, center.y - 16.0),
        egui::Align2::CENTER_CENTER,
        title,
        egui::FontId::proportional(20.0),
        egui::Color32::from_rgb(226, 232, 240),
    );

    if let Some(sub) = subtitle {
        ui.painter().text(
            egui::pos2(center.x, center.y + 24.0),
            egui::Align2::CENTER_CENTER,
            sub,
            egui::FontId::proportional(13.5),
            egui::Color32::from_rgb(148, 163, 184),
        );
    }
}

impl eframe::App for KinectTiltApp {
    /// 每幀更新 UI 並處理滑桿防抖與背景狀態同步
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.vcam_dll_registered.is_none()
            && self.last_reg_check.elapsed() >= Duration::from_secs(2)
        {
            self.last_reg_check = Instant::now();
            self.vcam_dll_registered = registered_vcam_dll_path();
        }

        let (
            sources,
            selected_source,
            conn,
            vcam_state,
            vcam_msg,
            has_captured_bg,
            bg_load_status,
            avatar_status,
            has_ai_seg,
            has_ai_pose,
            head_offset_deg,
            last_gesture_event,
            captured_pose_feature,
            actual_angle,
            accelerometer,
            motor_moving,
            cooldown_remaining,
            fps,
            last_msg,
            ai_live_status,
            ai_face_expr,
            ai_logs,
        ) = {
            if let Ok(mut st) = self.shared.lock() {
                let cd = st
                    .cooldown_until
                    .and_then(|until| until.checked_duration_since(Instant::now()))
                    .map(|d| d.as_secs_f32())
                    .unwrap_or(0.0);
                (
                    st.available_sources.clone(),
                    st.selected_source.clone(),
                    st.connection.clone(),
                    st.vcam_state.clone(),
                    st.vcam_message.clone(),
                    st.has_captured_bg,
                    st.bg_load_status.clone(),
                    st.avatar_status.clone(),
                    st.has_ai_seg,
                    st.has_ai_pose,
                    st.head_offset_deg,
                    st.last_gesture_event.clone(),
                    st.captured_pose_feature.take(),
                    st.actual_angle,
                    st.accelerometer,
                    st.motor_moving,
                    cd,
                    st.fps,
                    st.last_message.clone(),
                    st.ai_gesture_live_status.clone(),
                    st.ai_face_expression.clone(),
                    st.ai_gesture_logs.clone(),
                )
            } else {
                (
                    Vec::new(),
                    None,
                    ConnectionState::Error("狀態鎖定異常".to_string()),
                    VCamState::Stopped,
                    String::new(),
                    false,
                    String::new(),
                    String::new(),
                    false,
                    false,
                    None,
                    String::new(),
                    None,
                    None,
                    None,
                    false,
                    0.0,
                    0.0,
                    String::new(),
                    String::new(),
                    String::new(),
                    VecDeque::new(),
                )
            }
        };

        // 若背景剛完成自訂姿勢骨架擷取，立即加入清單並同步存檔
        if let Some(feat) = captured_pose_feature {
            let clean_name = self.new_pose_name.trim();
            let pose_name = if clean_name.is_empty() {
                format!("自訂姿勢 {}", self.config.gestures.custom_poses.len() + 1)
            } else {
                clean_name.to_string()
            };
            self.config.gestures.custom_poses.push(CustomPose {
                name: pose_name,
                feature: feat,
                action: self.new_pose_action,
            });
            self.sync_gestures();
        }

        // 處理 3 秒倒數姿勢錄製
        if let Some(deadline) = self.pose_record_deadline {
            if Instant::now() >= deadline {
                self.pose_record_deadline = None;
                let _ = self.cmd_tx.send(WorkerCommand::CaptureCustomPoseFeature);
            } else {
                ctx.request_repaint_after(Duration::from_millis(80));
            }
        }

        let is_connected = conn == ConnectionState::Connected;
        let is_kinect = selected_source.as_ref().is_some_and(|s| s.is_kinect());

        // 攔截視窗關閉按鈕：若設定為縮小至系統匣，取消關閉並隱藏視窗（除非從系統匣點「完全結束」）
        if !self.force_exit.load(Ordering::SeqCst)
            && self.config.minimize_to_tray_on_close
            && ctx.input(|i| i.viewport().close_requested())
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.set_window_visible(ctx, false);
        }

        if !self.slider_initialized && is_kinect {
            if let Some(a) = actual_angle {
                self.slider_angle = a;
                self.slider_initialized = true;
            }
        }

        if let Some(dirty_at) = self.slider_dirty_since {
            if dirty_at.elapsed() >= SLIDER_DEBOUNCE {
                self.send_angle_now(self.slider_angle);
            } else {
                ctx.request_repaint_after(Duration::from_millis(50));
            }
        }

        if cooldown_remaining > 0.0 || self.vcam_dll_registered.is_none() {
            ctx.request_repaint_after(Duration::from_millis(120));
        }

        self.handle_tray_actions(ctx, is_connected, is_kinect, &vcam_state);
        self.sync_preview_texture(ctx);
        self.handle_keyboard_shortcuts(ctx, is_connected, is_kinect);

        egui::TopBottomPanel::top("top_bar")
            .exact_height(46.0)
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(24, 28, 35))
                    .inner_margin(egui::Margin::symmetric(14, 8)),
            )
            .show(ctx, |ui| {
                self.ui_top_bar(ui, &conn, &vcam_state, fps, &last_msg);
            });

        egui::SidePanel::right("control_panel")
            .resizable(false)
            .exact_width(430.0)
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(20, 23, 28))
                    .inner_margin(egui::Margin::same(12)),
            )
            .show(ctx, |ui| {
                self.ui_right_panel(
                    ui,
                    &sources,
                    selected_source.as_ref(),
                    is_connected,
                    is_kinect,
                    &vcam_state,
                    &vcam_msg,
                    has_captured_bg,
                    &bg_load_status,
                    &avatar_status,
                    has_ai_seg,
                    has_ai_pose,
                    head_offset_deg,
                    &last_gesture_event,
                    actual_angle,
                    accelerometer,
                    motor_moving,
                    cooldown_remaining,
                );
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(18, 21, 26))
                    .inner_margin(egui::Margin::same(12)),
            )
            .show(ctx, |ui| {
                self.ui_preview_panel(ui, &conn, &ai_live_status, &ai_face_expr, &ai_logs);
            });

        if self.detached_preview {
            self.show_detached_preview_viewport(ctx, &conn);
        }

        // 若勾選「開啟時自動開啟獨立視訊，並將主畫面縮小至系統匣」，待主視窗與獨立視訊建立後自動隱藏主畫面
        if self.pending_startup_minimize {
            self.pending_startup_minimize = false;
            self.set_window_visible(ctx, false);
        }
    }

    /// 關閉視窗時先移除系統匣圖示、停止虛擬鏡頭再釋放攝影機，確保不遺留任何鎖定或殘留裝置
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.tray_controller.take();
        let _ = self.cmd_tx.send(WorkerCommand::Shutdown);
        if let Some(handle) = self.worker_handle.take() {
            let _ = handle.join();
        }
    }
}

/// 手部骨架 21 點之間的連線（拇指 0-4、食指 0-5..8、中指 5-9..12、無名指 9-13..16、小指 13-17..20、掌緣 0-17）
const HAND_DEBUG_CONNECTIONS: [(usize, usize); 21] = [
    (0, 1),
    (1, 2),
    (2, 3),
    (3, 4),
    (0, 5),
    (5, 6),
    (6, 7),
    (7, 8),
    (5, 9),
    (9, 10),
    (10, 11),
    (11, 12),
    (9, 13),
    (13, 14),
    (14, 15),
    (15, 16),
    (13, 17),
    (17, 18),
    (18, 19),
    (19, 20),
    (0, 17),
];

/// 從共享狀態讀取手部偵測診斷資料並疊加繪製 ROI 裁切框、21 點關鍵點與即時手勢分數
/// （僅於預覽畫布疊加，絕不影響對外串流畫面）
fn draw_hand_debug_overlay_from_shared(
    shared: &Arc<Mutex<SharedState>>,
    painter: &egui::Painter,
    rect: egui::Rect,
) {
    // 未開啟診斷層或尚無手部資料時直接返回（不配置任何記憶體）
    let frame = match shared.lock() {
        Ok(st) if st.hand_debug_overlay => st.hand_debug.clone(),
        _ => None,
    };
    let Some(frame) = frame else {
        return;
    };

    // 640×480 影像像素 → 預覽畫布矩形的座標映射
    let map = |p: (f32, f32)| -> egui::Pos2 {
        egui::pos2(
            rect.left() + rect.width() * (p.0 / COLOR_WIDTH as f32),
            rect.top() + rect.height() * (p.1 / COLOR_HEIGHT as f32),
        )
    };

    // 依左（青藍）／右（紅橙）分別繪製診斷資訊
    for (side, color) in [
        (frame.left.as_ref(), (56, 189, 248u8)),
        (frame.right.as_ref(), (248, 114, 82u8)),
    ] {
        let Some(s) = side else { continue };
        let rgba = |a: u8| egui::Color32::from_rgba_unmultiplied(color.0, color.1, color.2, a);

        // 1. ROI 裁切框（推論實際取樣範圍，依預覽畫布比例縮放）
        let scale_x = rect.width() / COLOR_WIDTH as f32;
        let scale_y = rect.height() / COLOR_HEIGHT as f32;
        if let Some((center, size)) = s.roi {
            let roi_rect = egui::Rect::from_center_size(
                map(center),
                egui::vec2(size * scale_x, size * scale_y),
            );
            painter.rect_stroke(
                roi_rect,
                egui::CornerRadius::same(3),
                egui::Stroke::new(1.5_f32, rgba(170)),
                egui::StrokeKind::Inside,
            );
            // ROI 標籤（左上角）
            painter.text(
                roi_rect.left_top() + egui::vec2(3.0, 1.0),
                egui::Align2::LEFT_TOP,
                format!("ROI {:.0}px", size),
                egui::FontId::proportional(11.0),
                rgba(210),
            );
        }

        // 2. 21 點關鍵點與骨架連線
        for (a, b) in HAND_DEBUG_CONNECTIONS {
            if let (Some(pa), Some(pb)) = (s.landmarks.get(a), s.landmarks.get(b)) {
                painter.line_segment(
                    [map(*pa), map(*pb)],
                    egui::Stroke::new(1.6_f32, rgba(140)),
                );
            }
        }
        for (i, p) in s.landmarks.iter().enumerate() {
            // 掌心（landmark 9）加大顯示，對應九宮格實際採用的座標
            let r = if i == 9 { 5.0 } else { 3.0 };
            painter.circle_filled(map(*p), r, rgba(if i == 9 { 235 } else { 190 }));
            if i == 9 {
                painter.circle_stroke(
                    map(*p),
                    7.0,
                    egui::Stroke::new(1.4_f32, rgba(255)),
                );
            }
        }

        // 3. 即時手勢／分數標籤（放在 ROI 框上方，避免遮住手掌）
        if !s.label.is_empty() {
            if let Some((center, size)) = s.roi {
                let top = egui::pos2(
                    (map(center).x - size * 0.5).clamp(rect.left() + 2.0, rect.right() - 160.0),
                    (map(center).y - size * 0.5 - 16.0).clamp(rect.top() + 2.0, rect.bottom()),
                );
                painter.text(
                    top,
                    egui::Align2::LEFT_TOP,
                    &s.label,
                    egui::FontId::proportional(11.5),
                    rgba(245),
                );
            }
        }
    }
}

/// 從共享狀態讀取左右掌心座標並繪製半透明流動氣功定位光暈（主視窗預覽與獨立視訊視窗共用）
fn draw_preview_qi_palms_from_shared(
    shared: &Arc<Mutex<SharedState>>,
    painter: &egui::Painter,
    rect: egui::Rect,
    time_s: f64,
) {
    let (preview_l, preview_r) = shared
        .lock()
        .map(|st| (st.preview_left_palm_px, st.preview_right_palm_px))
        .unwrap_or((None, None));
    if let Some(lp) = preview_l {
        draw_qi_palm_aura(
            painter,
            rect,
            lp,
            "L",
            (56, 189, 248),
            (215, 245, 255),
            time_s,
        );
    }
    if let Some(rp) = preview_r {
        draw_qi_palm_aura(
            painter,
            rect,
            rp,
            "R",
            (248, 65, 80),
            (255, 220, 195),
            time_s + 1.3,
        );
    }
}

/// 僅於預覽畫布疊加半透明流動氣功光暈定位點（L=藍色氣流、R=紅色氣流，並高亮目前命中九宮格）
fn draw_qi_palm_aura(
    painter: &egui::Painter,
    rect: egui::Rect,
    palm_px: (f32, f32),
    label: &str,
    base_rgb: (u8, u8, u8),
    core_rgb: (u8, u8, u8),
    time_s: f64,
) {
    // 1. 高亮目前掌心所在的九宮格框線
    let cell = px_to_grid_cell(palm_px);
    let col = ((cell - 1) % 3) as f32;
    let row = ((cell - 1) / 3) as f32;
    let cell_w = rect.width() / 3.0;
    let cell_h = rect.height() / 3.0;
    let cell_rect = egui::Rect::from_min_size(
        egui::pos2(rect.left() + col * cell_w + 2.0, rect.top() + row * cell_h + 2.0),
        egui::vec2(cell_w - 4.0, cell_h - 4.0),
    );
    painter.rect_stroke(
        cell_rect,
        egui::CornerRadius::same(4),
        egui::Stroke::new(
            2.0_f32,
            egui::Color32::from_rgba_unmultiplied(base_rgb.0, base_rgb.1, base_rgb.2, 115),
        ),
        egui::StrokeKind::Inside,
    );

    // 2. 換算預覽畫布中心座標
    let cx = rect.left() + (palm_px.0 / COLOR_WIDTH as f32) * rect.width();
    let cy = rect.top() + (palm_px.1 / COLOR_HEIGHT as f32) * rect.height();
    let center = egui::pos2(cx, cy);
    let t = time_s as f32;
    let pulse = (t * 4.5).sin() * 0.14 + 1.0;

    // 3. 多層半透明發光光暈
    for (r, alpha) in [(32.0 * pulse, 24u8), (22.0 * pulse, 46u8), (13.0, 92u8)] {
        painter.circle_filled(
            center,
            r,
            egui::Color32::from_rgba_unmultiplied(base_rgb.0, base_rgb.1, base_rgb.2, alpha),
        );
    }

    // 4. 氣流旋渦與向上升騰流光（7 道半透明流光絲帶）
    for i in 0..7 {
        let phase = t * 3.4 + (i as f32) * (std::f32::consts::TAU / 7.0);
        let orbit_r = 16.0 + (t * 2.5 + i as f32).sin() * 4.5;
        let p1 = egui::pos2(
            cx + phase.cos() * orbit_r,
            cy + phase.sin() * orbit_r * 0.78 - 3.0,
        );
        let p0 = egui::pos2(
            cx + (phase - 0.55).cos() * (orbit_r + 3.0),
            cy + (phase - 0.55).sin() * (orbit_r + 3.0) * 0.78 + 5.0,
        );
        painter.line_segment(
            [p0, p1],
            egui::Stroke::new(
                2.2_f32,
                egui::Color32::from_rgba_unmultiplied(core_rgb.0, core_rgb.1, core_rgb.2, 130),
            ),
        );
        painter.circle_filled(
            p1,
            3.2,
            egui::Color32::from_rgba_unmultiplied(base_rgb.0, base_rgb.1, base_rgb.2, 150),
        );
    }

    // 5. 核心氣團與清晰 L / R 標記
    painter.circle_filled(
        center,
        7.5,
        egui::Color32::from_rgba_unmultiplied(core_rgb.0, core_rgb.1, core_rgb.2, 195),
    );
    painter.circle_stroke(
        center,
        10.5,
        egui::Stroke::new(
            1.6_f32,
            egui::Color32::from_rgba_unmultiplied(base_rgb.0, base_rgb.1, base_rgb.2, 220),
        ),
    );
    painter.text(
        center,
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(11.5),
        egui::Color32::from_rgb(15, 23, 42),
    );
}

/// 呼叫 Windows 原生檔案選擇對話框（供選擇背景圖片/影片或應用程式）
fn pick_file_dialog(filter_str: &str, title_str: &str) -> Option<String> {
    #[repr(C)]
    struct OpenFileNameW {
        l_struct_size: u32,
        hwnd_owner: isize,
        h_instance: isize,
        lpstr_filter: *const u16,
        lpstr_custom_filter: *mut u16,
        n_max_cust_filter: u32,
        n_filter_index: u32,
        lpstr_file: *mut u16,
        n_max_file: u32,
        lpstr_file_title: *mut u16,
        n_max_file_title: u32,
        lpstr_initial_dir: *const u16,
        lpstr_title: *const u16,
        flags: u32,
        n_file_offset: u16,
        n_file_extension: u16,
        lpstr_def_ext: *const u16,
        l_cust_data: isize,
        lpfn_hook: isize,
        lp_template_name: *const u16,
        pv_reserved: *mut core::ffi::c_void,
        dw_reserved: u32,
        flags_ex: u32,
    }

    #[link(name = "comdlg32")]
    unsafe extern "system" {
        fn GetOpenFileNameW(lpofn: *mut OpenFileNameW) -> i32;
    }

    let filter: Vec<u16> = filter_str.encode_utf16().collect();
    let title: Vec<u16> = title_str.encode_utf16().collect();
    let mut file_buf = vec![0u16; 1024];

    // OFN_PATHMUSTEXIST (0x0800) | OFN_FILEMUSTEXIST (0x1000) | OFN_NOCHANGEDIR (0x0008)
    let mut ofn = OpenFileNameW {
        l_struct_size: std::mem::size_of::<OpenFileNameW>() as u32,
        hwnd_owner: 0,
        h_instance: 0,
        lpstr_filter: filter.as_ptr(),
        lpstr_custom_filter: std::ptr::null_mut(),
        n_max_cust_filter: 0,
        n_filter_index: 1,
        lpstr_file: file_buf.as_mut_ptr(),
        n_max_file: file_buf.len() as u32,
        lpstr_file_title: std::ptr::null_mut(),
        n_max_file_title: 0,
        lpstr_initial_dir: std::ptr::null(),
        lpstr_title: title.as_ptr(),
        flags: 0x0000_1808,
        n_file_offset: 0,
        n_file_extension: 0,
        lpstr_def_ext: std::ptr::null(),
        l_cust_data: 0,
        lpfn_hook: 0,
        lp_template_name: std::ptr::null(),
        pv_reserved: std::ptr::null_mut(),
        dw_reserved: 0,
        flags_ex: 0,
    };

    let ok = unsafe { GetOpenFileNameW(&mut ofn) };
    if ok != 0 {
        let len = file_buf.iter().position(|&c| c == 0).unwrap_or(file_buf.len());
        let path = String::from_utf16_lossy(&file_buf[..len]);
        if !path.is_empty() {
            return Some(path);
        }
    }
    None
}

/// 呼叫 Windows 原生檔案選擇對話框挑選自訂背景圖片（PNG / JPG / BMP / MP4）
fn pick_background_image_dialog() -> Option<String> {
    pick_file_dialog(
        "圖片或影片 (*.png;*.jpg;*.bmp;*.mp4;*.mov;*.wmv)\0*.png;*.jpg;*.jpeg;*.bmp;*.mp4;*.m4v;*.mov;*.wmv;*.avi;*.mkv\0所有檔案 (*.*)\0*.*\0\0",
        "選擇自訂虛擬背景圖片或 MP4 影片\0",
    )
}

/// 呼叫 Windows 原生檔案選擇對話框挑選要由自訂系統事件啟動的應用程式或捷徑
fn pick_app_file() -> Option<String> {
    pick_file_dialog(
        "應用程式或捷徑 (*.exe;*.lnk;*.bat;*.cmd)\0*.exe;*.lnk;*.bat;*.cmd\0所有檔案 (*.*)\0*.*\0\0",
        "選擇要啟動的應用程式或捷徑\0",
    )
}

/// 呼叫 Windows 原生檔案選擇對話框挑選自訂虛擬角色 PNG 透明頭像
fn pick_avatar_head_png() -> Option<String> {
    pick_file_dialog(
        "PNG / 圖片 (*.png;*.jpg;*.bmp)\0*.png;*.jpg;*.jpeg;*.bmp\0所有檔案 (*.*)\0*.*\0\0",
        "選擇虛擬角色自訂頭像圖片（建議透明背景 PNG）\0",
    )
}

/// 呼叫 Windows 原生檔案選擇對話框挑選 3D VRM / GLB 虛擬角色模型
fn pick_vrm_or_glb_model() -> Option<String> {
    pick_file_dialog(
        "3D 虛擬角色模型 (*.vrm;*.glb)\0*.vrm;*.glb\0所有檔案 (*.*)\0*.*\0\0",
        "選擇 VRM 或 GLB 3D 虛擬角色模型\0",
    )
}
