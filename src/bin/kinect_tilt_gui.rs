//! Xbox 360 Kinect 俯仰角控制與即時預覽工具（GUI 版）
//!
//! 使用 `eframe` / `egui` 建立輕量原生桌面視窗，透過獨立背景執行緒操作
//! `Kinect10.dll`，支援即時 640x480 畫面預覽、俯仰角滑桿與快速微調、
//! 常用角度預設組儲存、馬達冷卻保護，以及一鍵釋放裝置供視訊軟體使用。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;
use kinect_tilt::kinect::{
    COLOR_HEIGHT, COLOR_WIDTH, E_NUI_DEVICE_IN_USE, ELEVATION_MAX, ELEVATION_MIN, KinectRuntime,
    KinectSensor, Vector4,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// 兩次實體馬達指令間的最小保護間隔（毫秒）
const MOTOR_COOLDOWN: Duration = Duration::from_millis(1200);

/// 滑桿拖曳後的防抖等待時間，避免滑動過程中反覆驅動馬達
const SLIDER_DEBOUNCE: Duration = Duration::from_millis(320);

/// 單一常用角度預設項目
#[derive(Debug, Clone, Serialize, Deserialize)]
struct AnglePreset {
    name: String,
    angle: i32,
}

/// 持久化設定檔結構（儲存在執行檔同目錄的 `kinect_presets.json`）
#[derive(Debug, Clone, Serialize, Deserialize)]
struct AppConfig {
    mirror_horizontal: bool,
    show_grid: bool,
    presets: Vec<AnglePreset>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            mirror_horizontal: true,
            show_grid: true,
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
        }
    }
}

/// 裝置目前連線狀態
#[derive(Debug, Clone, PartialEq, Eq)]
enum ConnectionState {
    Connecting,
    Connected,
    Released,
    BusyInUse,
    NotFound,
    Error(String),
}

/// 由 UI 傳送給背景 Kinect 執行緒的控制指令
enum WorkerCommand {
    Connect,
    Release,
    SetAngle(i32),
    Shutdown,
}

/// 背景執行緒與 UI 共享的最新硬體狀態與影像影格
struct SharedState {
    connection: ConnectionState,
    actual_angle: Option<i32>,
    target_angle: Option<i32>,
    accelerometer: Option<Vector4>,
    motor_moving: bool,
    cooldown_until: Option<Instant>,
    last_message: String,
    frame_rgba: Vec<u8>,
    frame_seq: u64,
    fps: f32,
}

impl Default for SharedState {
    fn default() -> Self {
        Self {
            connection: ConnectionState::Connecting,
            actual_angle: None,
            target_angle: None,
            accelerometer: None,
            motor_moving: false,
            cooldown_until: None,
            last_message: "正在初始化 Kinect 裝置...".to_string(),
            frame_rgba: Vec::new(),
            frame_seq: 0,
            fps: 0.0,
        }
    }
}

/// 程式進入點：初始化視窗設定與啟動 `eframe`
fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Xbox 360 Kinect 鏡頭俯仰角控制工具")
            .with_inner_size([1000.0, 590.0])
            .with_min_inner_size([840.0, 500.0]),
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

/// 從磁碟讀取設定檔；若檔案不存在或格式有誤則回傳預設值
fn load_config() -> AppConfig {
    let path = config_file_path();
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// 將目前預設角度與檢視選項寫入本地設定檔
fn save_config(cfg: &AppConfig) {
    if let Ok(json) = serde_json::to_string_pretty(cfg) {
        let _ = std::fs::write(config_file_path(), json);
    }
}

/// 啟動專責管理 `Kinect10.dll` 的背景工作執行緒，避免馬達或影像 I/O 阻塞介面
fn spawn_kinect_worker(
    ctx: egui::Context,
    shared: Arc<Mutex<SharedState>>,
    mirror_flag: Arc<AtomicBool>,
    rx: Receiver<WorkerCommand>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        // 載入 Kinect10.dll
        let runtime = match KinectRuntime::load() {
            Ok(rt) => rt,
            Err(e) => {
                if let Ok(mut st) = shared.lock() {
                    st.connection = ConnectionState::Error(e.clone());
                    st.last_message = e;
                }
                ctx.request_repaint();
                return;
            }
        };

        let mut sensor: Option<KinectSensor<'_>> = None;
        let mut pending_angle: Option<i32> = None;
        let mut last_motor_move: Option<Instant> = None;
        let mut last_telemetry = Instant::now() - Duration::from_secs(10);
        let mut fps_window_start = Instant::now();
        let mut fps_frame_count: u32 = 0;
        let mut local_rgba: Vec<u8> = Vec::with_capacity(COLOR_WIDTH * COLOR_HEIGHT * 4);

        // 啟動時自動嘗試連線並開啟預覽
        connect_sensor(&runtime, &mut sensor, &shared, &ctx);

        loop {
            // 非阻塞接收來自 UI 的控制指令（若目前未連線則稍長等待以節省 CPU）
            let cmd = if sensor.is_some() {
                rx.try_recv().ok()
            } else {
                rx.recv_timeout(Duration::from_millis(80)).ok()
            };

            if let Some(command) = cmd {
                match command {
                    WorkerCommand::Connect => {
                        pending_angle = None;
                        connect_sensor(&runtime, &mut sensor, &shared, &ctx);
                        fps_window_start = Instant::now();
                        fps_frame_count = 0;
                    }
                    WorkerCommand::Release => {
                        // 立即關閉感測器並釋放 COM 資源，歸還給視訊軟體使用
                        pending_angle = None;
                        sensor = None;
                        if let Ok(mut st) = shared.lock() {
                            st.connection = ConnectionState::Released;
                            st.motor_moving = false;
                            st.target_angle = None;
                            st.fps = 0.0;
                            st.last_message =
                                "已釋放 Kinect 鏡頭，現在可以開啟視訊軟體使用！".to_string();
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
                    WorkerCommand::Shutdown => {
                        // 離開程式前確保釋放感測器
                        drop(sensor);
                        break;
                    }
                }
            }

            // 若目前有待執行的馬達角度，且冷卻保護時間已過，立即執行調整
            if let (Some(target), Some(s)) = (pending_angle, sensor.as_mut()) {
                let can_move = match last_motor_move {
                    None => true,
                    Some(prev) => prev.elapsed() >= MOTOR_COOLDOWN,
                };

                if can_move {
                    pending_angle = None;
                    if let Ok(mut st) = shared.lock() {
                        st.motor_moving = true;
                        st.last_message = format!("正在將鏡頭調整至 {}°...", target);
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

            // 若已連線，擷取最新 640x480 彩色畫面並定期更新仰角與加速度計數據
            if let Some(s) = sensor.as_mut() {
                let mirror = mirror_flag.load(Ordering::Relaxed);
                match s.read_color_frame_rgba(33, mirror, &mut local_rgba) {
                    Ok(true) => {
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
                        }
                        ctx.request_repaint();
                    }
                    Ok(false) => {}
                    Err(e) => {
                        // 擷取失敗時先回報狀態，避免無窮忙迴圈
                        if let Ok(mut st) = shared.lock() {
                            st.last_message = e;
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                }

                // 每 500 毫秒更新一次俯仰角與加速度計
                if last_telemetry.elapsed() >= Duration::from_millis(500) {
                    last_telemetry = Instant::now();
                    let angle = s.get_elevation_angle().ok();
                    let acc = s.get_accelerometer().ok();
                    if let Ok(mut st) = shared.lock() {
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

/// 嘗試連線至第一個 Xbox 360 Kinect 並開啟 640x480 彩色預覽串流
fn connect_sensor<'a>(
    runtime: &'a KinectRuntime,
    sensor_slot: &mut Option<KinectSensor<'a>>,
    shared: &Arc<Mutex<SharedState>>,
    ctx: &egui::Context,
) {
    // 若先前已有開啟中的實例，先釋放再重新建立
    *sensor_slot = None;

    if let Ok(mut st) = shared.lock() {
        st.connection = ConnectionState::Connecting;
        st.last_message = "正在連線 Kinect 並開啟預覽串流...".to_string();
    }
    ctx.request_repaint();

    // 確認裝置數量
    let count = match runtime.sensor_count() {
        Ok(c) => c,
        Err(e) => {
            if let Ok(mut st) = shared.lock() {
                st.connection = ConnectionState::Error(e.clone());
                st.last_message = e;
            }
            ctx.request_repaint();
            return;
        }
    };

    if count <= 0 {
        if let Ok(mut st) = shared.lock() {
            st.connection = ConnectionState::NotFound;
            st.last_message = "偵測不到 Kinect，請確認 USB 與電源皆已接妥".to_string();
        }
        ctx.request_repaint();
        return;
    }

    let mut sensor = match runtime.open_sensor(0) {
        Ok(s) => s,
        Err(e) => {
            if let Ok(mut st) = shared.lock() {
                st.connection = ConnectionState::Error(e.clone());
                st.last_message = e;
            }
            ctx.request_repaint();
            return;
        }
    };

    // 開啟 640x480 彩色串流；若回傳 E_NUI_DEVICE_IN_USE 則提示目前被視訊軟體佔用
    if let Err((hr, msg)) = sensor.open_color_stream() {
        if let Ok(mut st) = shared.lock() {
            if hr == E_NUI_DEVICE_IN_USE {
                st.connection = ConnectionState::BusyInUse;
                st.last_message =
                    "Kinect 目前正被其他視訊軟體使用中，請先關閉該軟體鏡頭再點「重新連線」"
                        .to_string();
            } else {
                st.connection = ConnectionState::Error(msg.clone());
                st.last_message = msg;
            }
        }
        ctx.request_repaint();
        return;
    }

    // 連線成功，立即讀取初始仰角與加速度計
    let angle = sensor.get_elevation_angle().ok();
    let acc = sensor.get_accelerometer().ok();
    *sensor_slot = Some(sensor);

    if let Ok(mut st) = shared.lock() {
        st.connection = ConnectionState::Connected;
        st.actual_angle = angle;
        st.target_angle = angle;
        st.accelerometer = acc;
        st.last_message = "已連線並開始即時預覽，可調整角度後點擊「釋放鏡頭」".to_string();
    }
    ctx.request_repaint();
}

/// 主視窗應用程式狀態
struct KinectTiltApp {
    shared: Arc<Mutex<SharedState>>,
    mirror_flag: Arc<AtomicBool>,
    cmd_tx: Sender<WorkerCommand>,
    worker_handle: Option<JoinHandle<()>>,
    config: AppConfig,
    preview_texture: Option<egui::TextureHandle>,
    last_uploaded_seq: u64,
    slider_angle: i32,
    slider_initialized: bool,
    slider_dirty_since: Option<Instant>,
    editing_preset_idx: Option<usize>,
}

impl KinectTiltApp {
    /// 建立應用程式實例並啟動背景 Kinect 工作執行緒
    fn new(ctx: egui::Context) -> Self {
        let config = load_config();
        let shared = Arc::new(Mutex::new(SharedState::default()));
        let mirror_flag = Arc::new(AtomicBool::new(config.mirror_horizontal));
        let (cmd_tx, cmd_rx) = mpsc::channel();

        let worker_handle = spawn_kinect_worker(
            ctx,
            Arc::clone(&shared),
            Arc::clone(&mirror_flag),
            cmd_rx,
        );

        Self {
            shared,
            mirror_flag,
            cmd_tx,
            worker_handle: Some(worker_handle),
            config,
            preview_texture: None,
            last_uploaded_seq: 0,
            slider_angle: 0,
            slider_initialized: false,
            slider_dirty_since: None,
            editing_preset_idx: None,
        }
    }

    /// 立即向背景執行緒送出設定角度指令（並同步更新滑桿顯示）
    fn send_angle_now(&mut self, angle: i32) {
        let clamped = angle.clamp(ELEVATION_MIN, ELEVATION_MAX);
        self.slider_angle = clamped;
        self.slider_dirty_since = None;
        let _ = self.cmd_tx.send(WorkerCommand::SetAngle(clamped));
    }

    /// 處理鍵盤快捷鍵（僅在沒有編輯輸入框時觸發）
    fn handle_keyboard_shortcuts(&mut self, ctx: &egui::Context, is_connected: bool) {
        if ctx.wants_keyboard_input() {
            return;
        }

        ctx.input(|i| {
            if i.key_pressed(egui::Key::Space) {
                if is_connected {
                    let _ = self.cmd_tx.send(WorkerCommand::Release);
                } else {
                    let _ = self.cmd_tx.send(WorkerCommand::Connect);
                }
            } else if is_connected {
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

    /// 將背景執行緒的新影格上傳為 GPU 紋理（僅在影格序號變更時更新）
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

    /// 繪製頂部狀態列與主要「釋放鏡頭 / 連線預覽」切換按鈕
    fn ui_top_bar(
        &mut self,
        ui: &mut egui::Ui,
        conn: &ConnectionState,
        fps: f32,
        last_msg: &str,
    ) {
        ui.horizontal(|ui| {
            let (dot_color, badge_text) = match conn {
                ConnectionState::Connected => (
                    egui::Color32::from_rgb(52, 211, 153),
                    format!("預覽連線中 ({:.0} FPS)", fps),
                ),
                ConnectionState::Connecting => (
                    egui::Color32::from_rgb(96, 165, 250),
                    "連線中...".to_string(),
                ),
                ConnectionState::Released => (
                    egui::Color32::from_rgb(251, 191, 36),
                    "已釋放（可供視訊軟體使用）".to_string(),
                ),
                ConnectionState::BusyInUse => (
                    egui::Color32::from_rgb(248, 113, 113),
                    "正被其他視訊軟體佔用中".to_string(),
                ),
                ConnectionState::NotFound => (
                    egui::Color32::from_rgb(156, 163, 175),
                    "未偵測到 Kinect".to_string(),
                ),
                ConnectionState::Error(_) => (
                    egui::Color32::from_rgb(248, 113, 113),
                    "連線異常".to_string(),
                ),
            };

            // 狀態指示圓點與文字
            let (rect, _) =
                ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
            ui.painter().circle_filled(rect.center(), 5.0, dot_color);
            ui.strong(egui::RichText::new(badge_text).size(14.0));

            ui.separator();
            ui.label(
                egui::RichText::new(last_msg)
                    .size(12.5)
                    .color(egui::Color32::from_rgb(175, 183, 195)),
            );

            // 右側主操作按鈕：一鍵釋放或重新連線
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if *conn == ConnectionState::Connected {
                    let btn = egui::Button::new(
                        egui::RichText::new("釋放鏡頭給視訊軟體")
                            .strong()
                            .color(egui::Color32::BLACK),
                    )
                    .fill(egui::Color32::from_rgb(251, 191, 36));
                    if ui
                        .add(btn)
                        .on_hover_text("立即釋放 Kinect，讓 Zoom / OBS / Discord 使用（快捷鍵：Space）")
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(WorkerCommand::Release);
                    }
                } else {
                    let btn = egui::Button::new(
                        egui::RichText::new("連線並預覽畫面")
                            .strong()
                            .color(egui::Color32::WHITE),
                    )
                    .fill(egui::Color32::from_rgb(37, 99, 235));
                    if ui
                        .add(btn)
                        .on_hover_text("開啟 Kinect 即時預覽與馬達控制（快捷鍵：Space）")
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(WorkerCommand::Connect);
                    }
                }
            });
        });
    }

    /// 繪製左側 640x480 即時畫面預覽區域與構圖輔助線
    fn ui_preview_panel(&mut self, ui: &mut egui::Ui, conn: &ConnectionState) {
        ui.vertical(|ui| {
            // 預覽選項工具列
            ui.horizontal(|ui| {
                ui.strong(egui::RichText::new("即時畫面預覽 (640×480)").size(14.5));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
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

            // 依可用寬高維持 4:3 長寬比繪製影像或待命卡片
            let avail = ui.available_size();
            let aspect = COLOR_WIDTH as f32 / COLOR_HEIGHT as f32;
            let (draw_w, draw_h) = if avail.x / avail.y > aspect {
                (avail.y * aspect, avail.y)
            } else {
                (avail.x, avail.x / aspect)
            };

            let (rect, _) =
                ui.allocate_exact_size(egui::vec2(draw_w.max(200.0), draw_h.max(150.0)), egui::Sense::hover());

            if *conn == ConnectionState::Connected {
                if let Some(tex) = &self.preview_texture {
                    ui.painter().image(
                        tex.id(),
                        rect,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        egui::Color32::WHITE,
                    );

                    // 繪製九宮格與中心十字構圖輔助線
                    if self.config.show_grid {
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

                        // 中央準星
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
                    }
                } else {
                    draw_placeholder(ui, rect, "正在等待第一張 Kinect 影像...", None);
                }
            } else {
                let (title, subtitle) = match conn {
                    ConnectionState::Released => (
                        "已釋放 Kinect 鏡頭",
                        Some("現在可以安心開啟 Zoom / OBS / Discord 使用 kinect_webcam！\n需要重新調整角度時，請先關閉視訊鏡頭，再點右上角「連線並預覽畫面」。"),
                    ),
                    ConnectionState::BusyInUse => (
                        "Kinect 正被其他程式使用中",
                        Some("Kinect SDK v1.8 同時間僅允許一個程式開啟鏡頭。\n請先暫停或關閉目前使用 Kinect 的視訊軟體，再點「連線並預覽畫面」。"),
                    ),
                    ConnectionState::NotFound => (
                        "偵測不到 Xbox 360 Kinect",
                        Some("請確認 USB 傳輸線與獨立變壓器電源都已正確插上。"),
                    ),
                    ConnectionState::Connecting => ("正在連線 Kinect...", None),
                    ConnectionState::Error(msg) => ("連線發生錯誤", Some(msg.as_str())),
                    ConnectionState::Connected => ("", None),
                };
                draw_placeholder(ui, rect, title, subtitle);
            }

            // 外框描邊
            ui.painter().rect_stroke(
                rect,
                egui::CornerRadius::same(8),
                egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(55, 65, 81)),
                egui::StrokeKind::Inside,
            );
        });
    }

    /// 繪製右側控制面板：俯仰角滑桿、步進按鈕、自訂預設角度、冷卻保護與加速度計水平儀
    fn ui_control_panel(
        &mut self,
        ui: &mut egui::Ui,
        is_connected: bool,
        actual_angle: Option<i32>,
        accelerometer: Option<Vector4>,
        motor_moving: bool,
        cooldown_remaining: f32,
    ) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            // --- 區塊 1：目前俯仰角與滑桿控制 ---
            egui::Frame::group(ui.style())
                .fill(egui::Color32::from_rgb(28, 32, 40))
                .corner_radius(egui::CornerRadius::same(8))
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.strong(egui::RichText::new("俯仰角控制").size(15.0));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let readout = actual_angle
                                .map(|a| format!("{:+}°", a))
                                .unwrap_or_else(|| "--°".to_string());
                            ui.label(
                                egui::RichText::new(readout)
                                    .size(26.0)
                                    .strong()
                                    .color(egui::Color32::from_rgb(56, 189, 248)),
                            );
                        });
                    });

                    ui.add_space(6.0);

                    ui.add_enabled_ui(is_connected, |ui| {
                        // 目標角度滑桿（含防抖：拖曳停頓或放開時才送出指令）
                        ui.horizontal(|ui| {
                            ui.label("-27°");
                            let slider = egui::Slider::new(
                                &mut self.slider_angle,
                                ELEVATION_MIN..=ELEVATION_MAX,
                            )
                            .suffix("°")
                            .clamping(egui::SliderClamping::Always);
                            let resp = ui.add_sized([185.0, 24.0], slider);
                            ui.label("+27°");

                            if resp.changed() {
                                self.slider_dirty_since = Some(Instant::now());
                            }
                            if resp.drag_stopped() && self.slider_dirty_since.is_some() {
                                self.send_angle_now(self.slider_angle);
                            }
                        });

                        ui.add_space(6.0);

                        // 快速步進微調列
                        ui.horizontal(|ui| {
                            let step_w = 50.0;
                            if ui.add_sized([step_w, 30.0], egui::Button::new("-5°")).clicked() {
                                self.send_angle_now(self.slider_angle - 5);
                            }
                            if ui.add_sized([step_w, 30.0], egui::Button::new("-2°")).clicked() {
                                self.send_angle_now(self.slider_angle - 2);
                            }
                            if ui.add_sized([54.0, 30.0], egui::Button::new("0° 歸零")).clicked() {
                                self.send_angle_now(0);
                            }
                            if ui.add_sized([step_w, 30.0], egui::Button::new("+2°")).clicked() {
                                self.send_angle_now(self.slider_angle + 2);
                            }
                            if ui.add_sized([step_w, 30.0], egui::Button::new("+5°")).clicked() {
                                self.send_angle_now(self.slider_angle + 5);
                            }
                        });
                    });

                    ui.add_space(8.0);

                    // 馬達保護狀態與冷卻進度條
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
                                .desired_height(18.0),
                        );
                    } else {
                        ui.label(
                            egui::RichText::new("✓ 馬達就緒（快捷鍵：↑/↓ 微調、0 歸零、Space 釋放）")
                                .size(11.5)
                                .color(egui::Color32::from_rgb(134, 239, 172)),
                        );
                    }
                });

            ui.add_space(10.0);

            // --- 區塊 2：常用預設角度（可一鍵套用或儲存目前角度） ---
            egui::Frame::group(ui.style())
                .fill(egui::Color32::from_rgb(28, 32, 40))
                .corner_radius(egui::CornerRadius::same(8))
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.strong(egui::RichText::new("常用預設角度").size(15.0));
                    ui.label(
                        egui::RichText::new("點擊按鈕立即切換，點「存」可將目前角度記住")
                            .size(11.5)
                            .color(egui::Color32::from_rgb(156, 163, 175)),
                    );
                    ui.add_space(6.0);

                    let mut apply_angle: Option<i32> = None;
                    let mut config_changed = false;

                    for idx in 0..self.config.presets.len() {
                        ui.horizontal(|ui| {
                            let is_editing = self.editing_preset_idx == Some(idx);

                            if is_editing {
                                let resp = ui.add_sized(
                                    [120.0, 26.0],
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
                                ui.add_enabled_ui(is_connected, |ui| {
                                    if ui.add_sized([145.0, 28.0], egui::Button::new(label)).clicked()
                                    {
                                        apply_angle = Some(preset.angle);
                                    }
                                });
                            }

                            // 將目前角度存入此預設
                            ui.add_enabled_ui(is_connected, |ui| {
                                if ui
                                    .add_sized([46.0, 28.0], egui::Button::new("存"))
                                    .on_hover_text("將目前俯仰角儲存到此預設")
                                    .clicked()
                                {
                                    let save_val = actual_angle.unwrap_or(self.slider_angle);
                                    self.config.presets[idx].angle = save_val;
                                    config_changed = true;
                                }
                            });

                            // 修改名稱
                            if ui
                                .add_sized([48.0, 28.0], egui::Button::new(if is_editing { "完成" } else { "改名" }))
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
                });

            ui.add_space(10.0);

            // --- 區塊 3：機身水平儀（加速度計） ---
            egui::Frame::group(ui.style())
                .fill(egui::Color32::from_rgb(28, 32, 40))
                .corner_radius(egui::CornerRadius::same(8))
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.strong(egui::RichText::new("機身水平參考（加速度計）").size(14.5));
                    ui.add_space(4.0);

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
                        ui.label(
                            egui::RichText::new(format!(
                                "原始重力向量：X={:+.2}g  Y={:+.2}g  Z={:+.2}g",
                                acc.x, acc.y, acc.z
                            ))
                            .size(11.5)
                            .color(egui::Color32::from_rgb(148, 163, 184)),
                        );
                    } else {
                        ui.label(
                            egui::RichText::new("尚未取得感測器讀數")
                                .color(egui::Color32::from_rgb(148, 163, 184)),
                        );
                    }
                });
        });
    }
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
        // 讀取背景執行緒的最新狀態快照
        let (conn, actual_angle, accelerometer, motor_moving, cooldown_remaining, fps, last_msg) = {
            if let Ok(st) = self.shared.lock() {
                let cd = st
                    .cooldown_until
                    .and_then(|until| until.checked_duration_since(Instant::now()))
                    .map(|d| d.as_secs_f32())
                    .unwrap_or(0.0);
                (
                    st.connection.clone(),
                    st.actual_angle,
                    st.accelerometer,
                    st.motor_moving,
                    cd,
                    st.fps,
                    st.last_message.clone(),
                )
            } else {
                (
                    ConnectionState::Error("狀態鎖定異常".to_string()),
                    None,
                    None,
                    false,
                    0.0,
                    0.0,
                    String::new(),
                )
            }
        };

        let is_connected = conn == ConnectionState::Connected;

        // 首次讀到實際角度時，同步初始化滑桿位置
        if !self.slider_initialized {
            if let Some(a) = actual_angle {
                self.slider_angle = a;
                self.slider_initialized = true;
            }
        }

        // 滑桿防抖觸發：若使用者停止移動滑桿超過 320ms，自動送出最終角度
        if let Some(dirty_at) = self.slider_dirty_since {
            if dirty_at.elapsed() >= SLIDER_DEBOUNCE {
                self.send_angle_now(self.slider_angle);
            } else {
                ctx.request_repaint_after(Duration::from_millis(50));
            }
        }

        // 若正處於馬達冷卻保護期間，持續更新進度條動畫
        if cooldown_remaining > 0.0 {
            ctx.request_repaint_after(Duration::from_millis(60));
        }

        // 同步新影像紋理與處理鍵盤快捷鍵
        self.sync_preview_texture(ctx);
        self.handle_keyboard_shortcuts(ctx, is_connected);

        // 頂部狀態列
        egui::TopBottomPanel::top("top_bar")
            .exact_height(46.0)
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(24, 28, 35))
                    .inner_margin(egui::Margin::symmetric(14, 8)),
            )
            .show(ctx, |ui| {
                self.ui_top_bar(ui, &conn, fps, &last_msg);
            });

        // 右側控制與預設面板
        egui::SidePanel::right("control_panel")
            .resizable(false)
            .exact_width(310.0)
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(20, 23, 28))
                    .inner_margin(egui::Margin::same(12)),
            )
            .show(ctx, |ui| {
                self.ui_control_panel(
                    ui,
                    is_connected,
                    actual_angle,
                    accelerometer,
                    motor_moving,
                    cooldown_remaining,
                );
            });

        // 中央左側即時畫面預覽面板
        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(18, 21, 26))
                    .inner_margin(egui::Margin::same(12)),
            )
            .show(ctx, |ui| {
                self.ui_preview_panel(ui, &conn);
            });
    }

    /// 關閉視窗時通知背景執行緒立即釋放 Kinect，確保不遺留任何裝置鎖定
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        let _ = self.cmd_tx.send(WorkerCommand::Shutdown);
        if let Some(handle) = self.worker_handle.take() {
            let _ = handle.join();
        }
    }
}
