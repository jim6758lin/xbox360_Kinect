//! Kinect 手勢觸發事件、自訂姿勢錄製與浮動粒子特效引擎（Phase 8）
//!
//! 透過 `SkeletonSnapshot` 上半身 3D 關節資料，提供：
//! 1. **內建動態手勢**：拍手（Clap）、右手揮手（Wave）、雙手舉高（HandsUp）
//! 2. **自訂姿勢錄製**：將 3D 上半身關節轉換為位置與距離無關的 15 維幾何特徵向量，
//!    支援倒數 3 秒錄製與即時餘弦相似度比對觸發
//! 3. **系統與軟體事件**：透過 Win32 `SendInput` 調整系統音量／靜音／媒體播放，
//!    或切換暫離遮罩、循環切換風格濾鏡
//! 4. **畫面浮動粒子特效**：直接在 640x480 RGBA8 影格繪製由下往上飄浮的拍手、
//!    愛心、閃爍星星與按讚圖示，同步輸出給所有視訊與會者

use crate::kinect::{SkeletonSnapshot, Vector4};
use kinect_vcam_ipc::{VCAM_HEIGHT, VCAM_WIDTH};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, CreateFontW,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, FW_BOLD, SelectObject, SetBkMode, SetTextColor,
    TRANSPARENT, TextOutW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY,
    VK_MEDIA_NEXT_TRACK, VK_MEDIA_PLAY_PAUSE, VK_MEDIA_PREV_TRACK, VK_SNAPSHOT, VK_SPACE,
    VK_VOLUME_DOWN, VK_VOLUME_MUTE, VK_VOLUME_UP,
};
use windows::core::PCWSTR;

/// 浮動粒子圖示種類
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ParticleKind {
    Clap,
    Heart,
    Sparkle,
    ThumbsUp,
}

impl ParticleKind {
    /// 取得粒子圖示的中文顯示名稱
    pub fn label(&self) -> &'static str {
        match self {
            ParticleKind::Clap => "拍手掌聲",
            ParticleKind::Heart => "漂浮愛心",
            ParticleKind::Sparkle => "閃耀星星",
            ParticleKind::ThumbsUp => "按讚大拇指",
        }
    }
}

/// 手勢／姿勢可綁定的觸發動作
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum GestureAction {
    #[default]
    None,
    Particles(ParticleKind),
    LightningStrike,
    EnergySword,
    PlaqueHaoBangBang,
    FlameAura,
    BasketballShot,
    BoxingGloves,
    Kamehameha,
    VolumeUp,
    VolumeDown,
    VolumeMute,
    MediaPlayPause,
    MediaNextTrack,
    MediaPrevTrack,
    Screenshot,
    SpaceKey,
    ToggleAwayMask,
    NextStyleFilter,
    ToggleMirror,
    CustomSystemEvent(u32),
}

impl GestureAction {
    /// 回傳所有可選擇的觸發動作清單與中文標籤
    pub fn all_with_labels() -> &'static [(GestureAction, &'static str)] {
        &[
            (GestureAction::None, "不觸發"),
            (GestureAction::Particles(ParticleKind::Clap), "特效：拍手掌聲飄起"),
            (GestureAction::Particles(ParticleKind::Heart), "特效：漂浮愛心"),
            (GestureAction::Particles(ParticleKind::Sparkle), "特效：閃耀星星"),
            (GestureAction::Particles(ParticleKind::ThumbsUp), "特效：按讚圖示"),
            (GestureAction::LightningStrike, "特效：從天而降落雷"),
            (GestureAction::EnergySword, "特效：右手發光長劍 (10秒)"),
            (GestureAction::PlaqueHaoBangBang, "特效：掉落「好棒棒~」扁額"),
            (GestureAction::FlameAura, "特效：熊熊火焰鬥氣 (6秒)"),
            (GestureAction::BasketballShot, "特效：投籃空心入網"),
            (GestureAction::BoxingGloves, "特效：戴上紅色拳擊手套 (5秒)"),
            (GestureAction::Kamehameha, "特效：波動氣功擊碎鏡頭 (6秒)"),
            (GestureAction::VolumeUp, "系統：音量調大"),
            (GestureAction::VolumeDown, "系統：音量調小"),
            (GestureAction::VolumeMute, "系統：靜音切換"),
            (GestureAction::MediaPlayPause, "系統：播放 / 暫停"),
            (GestureAction::MediaNextTrack, "系統：下一首"),
            (GestureAction::MediaPrevTrack, "系統：上一首"),
            (GestureAction::Screenshot, "系統：螢幕截圖 (PrtSc)"),
            (GestureAction::SpaceKey, "系統：空白鍵 (簡報/暫停)"),
            (GestureAction::ToggleAwayMask, "鏡頭：切換暫離遮罩"),
            (GestureAction::NextStyleFilter, "鏡頭：切換下一個濾鏡"),
            (GestureAction::ToggleMirror, "鏡頭：切換視訊水平相反 (鏡像)"),
        ]
    }

    /// 取得動作中文名稱（若為自訂系統事件則回傳對應事件名稱）
    pub fn label(&self) -> &'static str {
        match self {
            GestureAction::CustomSystemEvent(_) => "自訂系統事件",
            _ => Self::all_with_labels()
                .iter()
                .find(|(a, _)| a == self)
                .map(|(_, l)| *l)
                .unwrap_or("自訂動作"),
        }
    }

    /// 取得動作完整顯示名稱（支援解析自訂系統事件名稱）
    pub fn label_with_custom(&self, custom_events: &[CustomSystemEvent]) -> String {
        if let GestureAction::CustomSystemEvent(id) = self {
            if let Some(ev) = custom_events.iter().find(|e| e.id == *id) {
                return format!("自訂系統：{}", ev.name);
            }
            return "自訂系統：(已刪除)".to_string();
        }
        self.label().to_string()
    }
}

/// 指定九宮格觸發規則主要條件（手部 A）要偵測的手部
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum GridHandTarget {
    #[default]
    RightHand,
    LeftHand,
    EitherHand,
    BothHands,
}

impl GridHandTarget {
    /// 回傳所有手部(A)選項與中文標籤
    pub fn all_with_labels() -> &'static [(GridHandTarget, &'static str)] {
        &[
            (GridHandTarget::RightHand, "出現右手"),
            (GridHandTarget::LeftHand, "出現左手"),
            (GridHandTarget::EitherHand, "出現左手或右手"),
            (GridHandTarget::BothHands, "出現左手和右手"),
        ]
    }

    /// 取得手部(A)中文名稱
    pub fn label(&self) -> &'static str {
        match self {
            GridHandTarget::RightHand => "出現右手",
            GridHandTarget::LeftHand => "出現左手",
            GridHandTarget::EitherHand => "出現左手或右手",
            GridHandTarget::BothHands => "出現左手和右手",
        }
    }
}

/// 指定九宮格觸發規則「且」之後的第二條件（手部 B）要偵測的手部狀態
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum GridSecondaryHandTarget {
    #[default]
    RightHand,
    LeftHand,
    EitherHand,
    NoLeftHand,
    NoRightHand,
}

impl GridSecondaryHandTarget {
    /// 回傳所有手部(B)選項與中文標籤
    pub fn all_with_labels() -> &'static [(GridSecondaryHandTarget, &'static str)] {
        &[
            (GridSecondaryHandTarget::RightHand, "出現右手"),
            (GridSecondaryHandTarget::LeftHand, "出現左手"),
            (GridSecondaryHandTarget::EitherHand, "出現左手或右手"),
            (GridSecondaryHandTarget::NoLeftHand, "不出現左手"),
            (GridSecondaryHandTarget::NoRightHand, "不出現右手"),
        ]
    }

    /// 取得手部(B)中文名稱
    pub fn label(&self) -> &'static str {
        match self {
            GridSecondaryHandTarget::RightHand => "出現右手",
            GridSecondaryHandTarget::LeftHand => "出現左手",
            GridSecondaryHandTarget::EitherHand => "出現左手或右手",
            GridSecondaryHandTarget::NoLeftHand => "不出現左手",
            GridSecondaryHandTarget::NoRightHand => "不出現右手",
        }
    }
}

/// 預設格子(B)號碼（供舊設定檔反序列化向下相容）
fn default_grid_cell_b() -> u8 {
    9
}

/// 預設九宮格停留秒數（供舊設定檔反序列化向下相容）
fn default_grid_hold_secs() -> f32 {
    2.0
}

/// 九宮格副條件格子名稱（`0` 代表全部格子 1~9，`1..=9` 代表指定單格）
pub fn grid_cell_b_label(cell_b: u8) -> String {
    if cell_b == 0 {
        "全部格子".to_string()
    } else {
        format!("格 {}", cell_b)
    }
}

/// 九宮格規則的附加條件（手部靜態手勢或臉部表情過濾，預設「不限」）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum GridConditionFilter {
    #[default]
    Any,
    // --- 21 點手部靜態手勢 ---
    Ok,
    ThumbsUp,
    ThumbsDown,
    Fist,
    OpenPalm,
    Victory,
    PointOne,
    LoveIly,
    Rock,
    CallSix,
    Three,
    Four,
    // --- 478 點臉部表情 ---
    FaceSurprised,
    FaceMouthOpen,
    FaceEyesClosed,
    FaceWinkLeft,
    FaceWinkRight,
    FaceSmile,
    FaceBrowRaise,
}

impl GridConditionFilter {
    /// 回傳所有附加條件選項與中文標籤（先列手勢、再列臉部表情）
    pub fn all_with_labels() -> &'static [(GridConditionFilter, &'static str)] {
        &[
            (GridConditionFilter::Any, "不限"),
            (GridConditionFilter::Ok, "👌 OK 手勢"),
            (GridConditionFilter::ThumbsUp, "👍 比讚"),
            (GridConditionFilter::ThumbsDown, "👎 倒讚"),
            (GridConditionFilter::Fist, "✊ 握拳"),
            (GridConditionFilter::OpenPalm, "🖐️ 張開手掌 (5)"),
            (GridConditionFilter::Victory, "✌️ 剪刀手 (2)"),
            (GridConditionFilter::PointOne, "☝️ 食指比 1"),
            (GridConditionFilter::LoveIly, "🤟 愛你 (ILY)"),
            (GridConditionFilter::Rock, "🤘 搖滾 (Rock)"),
            (GridConditionFilter::CallSix, "🤙 打電話 (6)"),
            (GridConditionFilter::Three, "3️⃣ 數字 3"),
            (GridConditionFilter::Four, "4️⃣ 數字 4"),
            (GridConditionFilter::FaceSurprised, "😮 驚訝張嘴"),
            (GridConditionFilter::FaceMouthOpen, "😮 張嘴說話"),
            (GridConditionFilter::FaceEyesClosed, "😌 閉眼 / 眨眼"),
            (GridConditionFilter::FaceWinkLeft, "😉 左眼眨眼"),
            (GridConditionFilter::FaceWinkRight, "😉 右眼眨眼"),
            (GridConditionFilter::FaceSmile, "😄 開心微笑"),
            (GridConditionFilter::FaceBrowRaise, "🤨 挑眉"),
        ]
    }

    /// 取得顯示用中文名稱
    pub fn label(&self) -> &'static str {
        Self::all_with_labels()
            .iter()
            .find(|(f, _)| f == self)
            .map(|(_, l)| *l)
            .unwrap_or("不限")
    }

    /// 是否為臉部表情條件
    pub fn is_face_expression(&self) -> bool {
        matches!(
            self,
            GridConditionFilter::FaceSurprised
                | GridConditionFilter::FaceMouthOpen
                | GridConditionFilter::FaceEyesClosed
                | GridConditionFilter::FaceWinkLeft
                | GridConditionFilter::FaceWinkRight
                | GridConditionFilter::FaceSmile
                | GridConditionFilter::FaceBrowRaise
        )
    }

    /// 對應 `ai_vision.rs` 輸出的原始手勢／表情名稱字串
    fn expected_ai_name(&self) -> Option<&'static str> {
        match self {
            GridConditionFilter::Any => None,
            GridConditionFilter::Ok => Some("👌 OK 手勢"),
            GridConditionFilter::ThumbsUp => Some("👍 比讚 (Thumbs Up)"),
            GridConditionFilter::ThumbsDown => Some("👎 倒讚 (Thumbs Down)"),
            GridConditionFilter::Fist => Some("✊ 握拳 (Fist)"),
            GridConditionFilter::OpenPalm => Some("🖐️ 張開手掌 (5)"),
            GridConditionFilter::Victory => Some("✌️ 剪刀手 / 勝利 (2)"),
            GridConditionFilter::PointOne => Some("☝️ 食指比 1"),
            GridConditionFilter::LoveIly => Some("🤟 愛你 (ILY)"),
            GridConditionFilter::Rock => Some("🤘 搖滾 (Rock)"),
            GridConditionFilter::CallSix => Some("🤙 打電話 (6)"),
            GridConditionFilter::Three => Some("3️⃣ 數字 3"),
            GridConditionFilter::Four => Some("4️⃣ 數字 4"),
            GridConditionFilter::FaceSurprised => Some("😮 驚訝張嘴"),
            GridConditionFilter::FaceMouthOpen => Some("😮 張嘴說話"),
            GridConditionFilter::FaceEyesClosed => Some("😌 閉眼 / 眨眼"),
            GridConditionFilter::FaceWinkLeft => Some("😉 左眼眨眼 (Wink)"),
            GridConditionFilter::FaceWinkRight => Some("😉 右眼眨眼 (Wink)"),
            GridConditionFilter::FaceSmile => Some("😄 開心微笑"),
            GridConditionFilter::FaceBrowRaise => Some("🤨 挑眉"),
        }
    }
}

/// 傳入九宮格規則評估的即時靜態手勢與臉部表情上下文
#[derive(Debug, Clone, Copy, Default)]
pub struct GridLiveContext<'a> {
    pub left_gesture: Option<&'a str>,
    pub right_gesture: Option<&'a str>,
    pub face_expr: Option<&'a str>,
}

/// 九宮格位置觸發規則（指定格子 A＋手部 A＋可選靜態手勢/表情 A，可選「且」格子 B＋手部 B＋過濾 B）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GridZoneRule {
    pub cell: u8,
    pub hand: GridHandTarget,
    #[serde(default)]
    pub filter_a: GridConditionFilter,
    #[serde(default)]
    pub use_and: bool,
    #[serde(default = "default_grid_cell_b")]
    pub cell_b: u8,
    #[serde(default)]
    pub hand_b: GridSecondaryHandTarget,
    #[serde(default)]
    pub filter_b: GridConditionFilter,
    #[serde(default = "default_grid_hold_secs")]
    pub hold_secs: f32,
    pub action: GestureAction,
}

/// 使用者自訂的系統事件（指定事件名稱與要開啟的應用程式／捷徑路徑）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CustomSystemEvent {
    pub id: u32,
    pub name: String,
    pub app_path: String,
}

/// 內建動態手勢綁定設定
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GestureSettings {
    pub enabled: bool,
    pub on_clap: GestureAction,
    pub on_wave_right: GestureAction,
    pub on_wave_left: GestureAction,
    pub on_hands_up: GestureAction,
    pub on_hands_on_head: GestureAction,
    pub on_right_hand_head: GestureAction,
    #[serde(alias = "on_salute")]
    pub on_left_hand_head: GestureAction,
    pub on_right_arm_90: GestureAction,
    pub on_left_arm_up: GestureAction,
    pub on_punch_right: GestureAction,
    pub on_punch_left: GestureAction,
    pub custom_poses: Vec<CustomPose>,
    pub grid_rules: Vec<GridZoneRule>,
    pub custom_system_events: Vec<CustomSystemEvent>,
}

impl Default for GestureSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            on_clap: GestureAction::None,
            on_wave_right: GestureAction::None,
            on_wave_left: GestureAction::None,
            on_hands_up: GestureAction::None,
            on_hands_on_head: GestureAction::None,
            on_right_hand_head: GestureAction::None,
            on_left_hand_head: GestureAction::None,
            on_right_arm_90: GestureAction::None,
            on_left_arm_up: GestureAction::None,
            on_punch_right: GestureAction::None,
            on_punch_left: GestureAction::None,
            custom_poses: Vec::new(),
            grid_rules: Vec::new(),
            custom_system_events: Vec::new(),
        }
    }
}

/// 使用者錄製的自訂靜態姿勢（含 15 維正規化幾何特徵）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomPose {
    pub name: String,
    pub feature: [f32; 15],
    pub action: GestureAction,
}

/// 將上半身 3D 骨架轉為位置與距離無關的 15 維單位幾何向量
pub fn extract_pose_feature(skel: &SkeletonSnapshot) -> [f32; 15] {
    let sw = vec3_dist(skel.shoulder_left, skel.shoulder_right).max(0.18);
    let origin = skel.shoulder_center;

    let joints = [
        skel.head,
        skel.elbow_left,
        skel.elbow_right,
        skel.hand_left,
        skel.hand_right,
    ];

    let mut feat = [0.0f32; 15];
    for (i, j) in joints.iter().enumerate() {
        feat[i * 3] = (j.x - origin.x) / sw;
        feat[i * 3 + 1] = (j.y - origin.y) / sw;
        feat[i * 3 + 2] = (j.z - origin.z) / sw;
    }

    // L2 正規化，確保餘弦相似度可直接用內積計算
    let norm = feat.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-5);
    for v in &mut feat {
        *v /= norm;
    }
    feat
}

/// 計算兩組 15 維正規化姿勢特徵的餘弦相似度（-1.0 ~ 1.0）
#[inline]
pub fn cosine_similarity(a: &[f32; 15], b: &[f32; 15]) -> f32 {
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}

/// 計算兩點 3D 歐式距離
#[inline]
fn vec3_dist(a: Vector4, b: Vector4) -> f32 {
    let dx = a.x - b.x;
    let dy = a.y - b.y;
    let dz = a.z - b.z;
    (dx * dx + dy * dy + dz * dz).sqrt()
}

/// 九宮格格線滯回距離（像素）：座標必須深入新格子至少此距離才允許換格
const GRID_CELL_HYSTERESIS_PX: f32 = 8.0;

/// 以格線滯回更新單手的「黏著」格號：手離開畫面回傳 `None`；
/// 座標必須深入新格子至少 `GRID_CELL_HYSTERESIS_PX` 才換格，
/// 避免手在格線附近抖動時反覆重置停留計時而永遠湊不到觸發秒數
fn sticky_grid_cell(px: Option<(f32, f32)>, prev: Option<u8>) -> Option<u8> {
    let p = px?;
    let col = ((p.0 / VCAM_WIDTH as f32) * 3.0).floor().clamp(0.0, 2.0) as u8;
    let row = ((p.1 / VCAM_HEIGHT as f32) * 3.0).floor().clamp(0.0, 2.0) as u8;
    let raw = row * 3 + col + 1;
    match prev {
        None => Some(raw),
        Some(prev_cell) if prev_cell == raw => Some(raw),
        Some(prev_cell) => {
            if cell_deep_enough(p, prev_cell, raw, GRID_CELL_HYSTERESIS_PX) {
                Some(raw)
            } else {
                Some(prev_cell)
            }
        }
    }
}

/// 座標是否已深入目標格子至少 `margin` px（僅檢視與原格子不同的軸，
/// 因此貼近畫面邊緣的格子仍可正常進入）
fn cell_deep_enough(p: (f32, f32), from: u8, to: u8, margin: f32) -> bool {
    let cell_w = VCAM_WIDTH as f32 / 3.0;
    let cell_h = VCAM_HEIGHT as f32 / 3.0;
    let col = ((to - 1) % 3) as i32;
    let row = ((to - 1) / 3) as i32;
    let same_col = col == ((from - 1) % 3) as i32;
    let same_row = row == ((from - 1) / 3) as i32;
    let x0 = col as f32 * cell_w;
    let y0 = row as f32 * cell_h;
    let ok_x = same_col || (p.0 >= x0 + margin && p.0 < x0 + cell_w - margin);
    let ok_y = same_row || (p.1 >= y0 + margin && p.1 < y0 + cell_h - margin);
    ok_x && ok_y
}

/// 更新需持續維持的動作計時器（允許 250ms 內短暫骨架抖動或遮擋不重置計時）
fn check_hold_with_grace(
    condition: bool,
    since: &mut Option<Instant>,
    last_seen: &mut Instant,
    last_fired: &mut Instant,
    now: Instant,
    hold_dur: Duration,
    cooldown_dur: Duration,
) -> bool {
    if condition {
        *last_seen = now;
        let start = since.get_or_insert(now);
        if now.duration_since(*start) >= hold_dur
            && now.duration_since(*last_fired) >= cooldown_dur
        {
            *last_fired = now;
            *since = None;
            return true;
        }
    } else if since.is_some() && now.duration_since(*last_seen) > Duration::from_millis(450) {
        *since = None;
    }
    false
}

/// 執行系統媒體／音量／快捷鍵控制（透過 Win32 `SendInput`）
pub fn trigger_system_key_action(action: GestureAction) {
    let (vk, repeat) = match action {
        GestureAction::VolumeUp => (VK_VOLUME_UP, 2),
        GestureAction::VolumeDown => (VK_VOLUME_DOWN, 2),
        GestureAction::VolumeMute => (VK_VOLUME_MUTE, 1),
        GestureAction::MediaPlayPause => (VK_MEDIA_PLAY_PAUSE, 1),
        GestureAction::MediaNextTrack => (VK_MEDIA_NEXT_TRACK, 1),
        GestureAction::MediaPrevTrack => (VK_MEDIA_PREV_TRACK, 1),
        GestureAction::Screenshot => (VK_SNAPSHOT, 1),
        GestureAction::SpaceKey => (VK_SPACE, 1),
        _ => return,
    };
    for _ in 0..repeat {
        send_virtual_key(vk);
    }
}

/// 啟動使用者自訂系統事件所綁定的應用程式或捷徑（不顯示黑色命令列視窗）
pub fn launch_custom_system_event(app_path: &str) {
    let trimmed = app_path.trim();
    if trimmed.is_empty() {
        return;
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", trimmed])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
}

/// 送出單次虛擬按鍵按下與放開事件
fn send_virtual_key(vk: VIRTUAL_KEY) {
    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    ..Default::default()
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    dwFlags: KEYEVENTF_KEYUP,
                    ..Default::default()
                },
            },
        },
    ];
    unsafe {
        let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

/// 即時手勢與自訂姿勢偵測器（含去抖動與冷卻保護）
pub struct GestureRecognizer {
    // 拍手追蹤狀態（3 秒內連續 3 次合掌）
    was_hands_apart: bool,
    clap_count: u8,
    clap_window_start: Instant,
    last_clap_at: Instant,

    // 單手揮手追蹤狀態（共用狀態結構）
    wave_right: WaveTracker,
    wave_left: WaveTracker,

    // 雙手舉高（熊熊火焰鬥氣）追蹤狀態
    hands_up_since: Option<Instant>,
    hands_up_last_seen: Instant,
    last_hands_up_at: Instant,

    // 雙手碰頭（落雷）追蹤狀態
    hands_on_head_since: Option<Instant>,
    hands_on_head_last_seen: Instant,
    last_hands_on_head_at: Instant,

    // 右手碰頭追蹤狀態
    right_head_since: Option<Instant>,
    right_head_last_seen: Instant,
    last_right_head_at: Instant,

    // 左手碰頭（好棒棒~扁額）追蹤狀態
    left_head_since: Option<Instant>,
    left_head_last_seen: Instant,
    last_left_head_at: Instant,

    // 右手高舉呈 90 度（發光長劍）追蹤狀態
    right_arm_90_since: Option<Instant>,
    right_arm_90_last_seen: Instant,
    last_right_arm_90_at: Instant,

    // 左手高舉追蹤狀態
    left_arm_up_since: Option<Instant>,
    left_arm_up_last_seen: Instant,
    last_left_arm_up_at: Instant,

    // 右／左手出拳追蹤狀態
    punch_right_since: Option<Instant>,
    punch_right_last_seen: Instant,
    last_punch_right_at: Instant,
    punch_left_since: Option<Instant>,
    punch_left_last_seen: Instant,
    last_punch_left_at: Instant,

    // 自訂姿勢追蹤狀態（索引對應 GestureSettings::custom_poses）
    pose_hold_since: Vec<Option<Instant>>,
    pose_last_fired: Vec<Instant>,

    // 九宮格手部位置觸發追蹤狀態（索引對應 GestureSettings::grid_rules）
    grid_hold_since: Vec<Option<Instant>>,
    grid_last_seen: Vec<Instant>,
    grid_last_fired: Vec<Instant>,
    grid_global_cooldown_until: Instant,
    // 左／右手「黏著」格號（座標需越過格線滯回距離才允許換格，避免邊界抖動吃掉停留計時）
    grid_cell_left: Option<u8>,
    grid_cell_right: Option<u8>,
}

/// 單手水平揮手追蹤狀態
struct WaveTracker {
    anchor_x: Option<f32>,
    last_dir: i8,
    reversals: u8,
    window_start: Instant,
    last_fired: Instant,
}

impl WaveTracker {
    fn new(past: Instant) -> Self {
        Self {
            anchor_x: None,
            last_dir: 0,
            reversals: 0,
            window_start: past,
            last_fired: past,
        }
    }

    /// 偵測單手是否高於肩部並在 1 秒內水平來回擺動至少 2 次
    fn update(&mut self, hand: Vector4, shoulder: Vector4, now: Instant) -> bool {
        if hand.y > shoulder.y - 0.03 {
            if now.duration_since(self.window_start) > Duration::from_millis(1000) {
                self.window_start = now;
                self.anchor_x = Some(hand.x);
                self.last_dir = 0;
                self.reversals = 0;
            } else if let Some(anchor) = self.anchor_x {
                let dx = hand.x - anchor;
                if dx.abs() > 0.10 {
                    let dir = if dx > 0.0 { 1 } else { -1 };
                    if self.last_dir != 0 && dir != self.last_dir {
                        self.reversals = self.reversals.saturating_add(1);
                    }
                    self.last_dir = dir;
                    self.anchor_x = Some(hand.x);

                    if self.reversals >= 2
                        && now.duration_since(self.last_fired) >= Duration::from_millis(2000)
                    {
                        self.last_fired = now;
                        self.reversals = 0;
                        return true;
                    }
                }
            }
        } else {
            self.anchor_x = None;
            self.reversals = 0;
        }
        false
    }
}

/// 評估九宮格單一條件的附加過濾（手部靜態手勢或臉部表情）是否符合
fn matches_grid_condition_filter(
    filter: GridConditionFilter,
    check_left: bool,
    check_right: bool,
    live: GridLiveContext<'_>,
) -> bool {
    let Some(expected) = filter.expected_ai_name() else {
        return true;
    };
    if filter.is_face_expression() {
        return live.face_expr == Some(expected);
    }
    (check_left && live.left_gesture == Some(expected))
        || (check_right && live.right_gesture == Some(expected))
}

/// 格式化九宮格規則的人類可讀描述（含靜態手勢／臉部表情附加過濾）
pub fn format_grid_rule_desc(rule: &GridZoneRule) -> String {
    let fmt_part = |cell: u8, hand_lbl: &str, filter: GridConditionFilter| -> String {
        if filter == GridConditionFilter::Any {
            format!("{}({})", grid_cell_b_label(cell), hand_lbl)
        } else {
            format!("{}({}+{})", grid_cell_b_label(cell), hand_lbl, filter.label())
        }
    };
    if rule.use_and {
        format!(
            "{} 且 {}",
            fmt_part(rule.cell, rule.hand.label(), rule.filter_a),
            fmt_part(rule.cell_b, rule.hand_b.label(), rule.filter_b),
        )
    } else {
        fmt_part(rule.cell, rule.hand.label(), rule.filter_a)
    }
}

impl GestureRecognizer {
    /// 建立新的手勢辨識器
    pub fn new() -> Self {
        let past = Instant::now() - Duration::from_secs(10);
        Self {
            was_hands_apart: true,
            clap_count: 0,
            clap_window_start: past,
            last_clap_at: past,
            wave_right: WaveTracker::new(past),
            wave_left: WaveTracker::new(past),
            hands_up_since: None,
            hands_up_last_seen: past,
            last_hands_up_at: past,
            hands_on_head_since: None,
            hands_on_head_last_seen: past,
            last_hands_on_head_at: past,
            right_head_since: None,
            right_head_last_seen: past,
            last_right_head_at: past,
            left_head_since: None,
            left_head_last_seen: past,
            last_left_head_at: past,
            right_arm_90_since: None,
            right_arm_90_last_seen: past,
            last_right_arm_90_at: past,
            left_arm_up_since: None,
            left_arm_up_last_seen: past,
            last_left_arm_up_at: past,
            punch_right_since: None,
            punch_right_last_seen: past,
            last_punch_right_at: past,
            punch_left_since: None,
            punch_left_last_seen: past,
            last_punch_left_at: past,
            pose_hold_since: Vec::new(),
            pose_last_fired: Vec::new(),
            grid_hold_since: Vec::new(),
            grid_last_seen: Vec::new(),
            grid_last_fired: Vec::new(),
            grid_global_cooldown_until: past,
            grid_cell_left: None,
            grid_cell_right: None,
        }
    }

    /// 清除所有正在累積中的持續計時器（於畫面特效進行期間呼叫，避免結束後瞬間誤觸）
    pub fn reset_hold_timers(&mut self) {
        self.hands_up_since = None;
        self.hands_on_head_since = None;
        self.right_head_since = None;
        self.left_head_since = None;
        self.right_arm_90_since = None;
        self.left_arm_up_since = None;
        self.punch_right_since = None;
        self.punch_left_since = None;
        for s in &mut self.pose_hold_since {
            *s = None;
        }
        for s in &mut self.grid_hold_since {
            *s = None;
        }
    }

    /// 根據最新骨架快照進行偵測，回傳本次觸發的 `(手勢名稱, 動作)` 清單
    pub fn update(
        &mut self,
        skel: &SkeletonSnapshot,
        settings: &GestureSettings,
    ) -> Vec<(String, GestureAction)> {
        let mut fired = Vec::new();
        if !settings.enabled {
            return fired;
        }
        let now = Instant::now();

        // 1. 拍手偵測：3 秒內完成連續 3 次「雙手分開 (>0.24m) → 快速合攏 (<0.16m)」才觸發
        let hand_dist = vec3_dist(skel.hand_left, skel.hand_right);
        if hand_dist > 0.24 {
            self.was_hands_apart = true;
        } else if hand_dist < 0.16 && self.was_hands_apart {
            self.was_hands_apart = false;
            if self.clap_count == 0
                || now.duration_since(self.clap_window_start) > Duration::from_secs(3)
            {
                self.clap_window_start = now;
                self.clap_count = 1;
            } else {
                self.clap_count = self.clap_count.saturating_add(1);
            }

            if self.clap_count >= 3
                && now.duration_since(self.last_clap_at) >= Duration::from_millis(1800)
            {
                self.clap_count = 0;
                self.last_clap_at = now;
                if settings.on_clap != GestureAction::None {
                    fired.push(("連續拍手3次".to_string(), settings.on_clap));
                }
            }
        }

        // 2. 右手／左手揮手偵測：手腕高於肩膀，且 1.0 秒內水平來回擺動至少 2 次
        if self.wave_right.update(skel.hand_right, skel.shoulder_right, now)
            && settings.on_wave_right != GestureAction::None
        {
            fired.push(("右手揮手".to_string(), settings.on_wave_right));
        }
        if self.wave_left.update(skel.hand_left, skel.shoulder_left, now)
            && settings.on_wave_left != GestureAction::None
        {
            fired.push(("左手揮手".to_string(), settings.on_wave_left));
        }

        // 3. 雙手舉高偵測（雙手高於頭頂且張開距離 > 0.36m，停留 2 秒）：熊熊火焰鬥氣
        let dist_lh = vec3_dist(skel.hand_left, skel.head);
        let dist_rh = vec3_dist(skel.hand_right, skel.head);
        let hands_up = skel.hand_left.y > skel.head.y + 0.08
            && skel.hand_right.y > skel.head.y + 0.08
            && dist_lh > 0.36
            && dist_rh > 0.36;
        if check_hold_with_grace(
            hands_up,
            &mut self.hands_up_since,
            &mut self.hands_up_last_seen,
            &mut self.last_hands_up_at,
            now,
            Duration::from_millis(2000),
            Duration::from_millis(6200),
        ) && settings.on_hands_up != GestureAction::None
        {
            fired.push(("雙手舉高".to_string(), settings.on_hands_up));
        }

        // 4. 雙手碰頭偵測：雙手皆接近頭部且高於肩部，停留 2 秒
        let both_near_head = dist_lh < 0.36
            && dist_rh < 0.36
            && skel.hand_left.y >= skel.shoulder_center.y + 0.04
            && skel.hand_right.y >= skel.shoulder_center.y + 0.04;
        if check_hold_with_grace(
            both_near_head,
            &mut self.hands_on_head_since,
            &mut self.hands_on_head_last_seen,
            &mut self.last_hands_on_head_at,
            now,
            Duration::from_millis(2000),
            Duration::from_millis(2200),
        ) && settings.on_hands_on_head != GestureAction::None
        {
            fired.push(("雙手碰頭".to_string(), settings.on_hands_on_head));
        }

        let left_hand_down = skel.hand_left.y < skel.shoulder_center.y;
        let right_hand_down = skel.hand_right.y < skel.shoulder_center.y;

        // 5. 右手碰頭偵測：右手碰到頭部且左手未舉起，停留 2 秒
        let right_head = !both_near_head
            && left_hand_down
            && dist_rh < 0.36
            && skel.hand_right.y >= skel.shoulder_center.y + 0.02;
        if check_hold_with_grace(
            right_head,
            &mut self.right_head_since,
            &mut self.right_head_last_seen,
            &mut self.last_right_head_at,
            now,
            Duration::from_millis(2000),
            Duration::from_millis(3000),
        ) && settings.on_right_hand_head != GestureAction::None
        {
            fired.push(("右手碰頭".to_string(), settings.on_right_hand_head));
        }

        // 6. 左手碰頭偵測：左手碰到頭部且右手未舉起，停留 2 秒 → 好棒棒~
        let left_head = !both_near_head
            && right_hand_down
            && dist_lh < 0.38
            && skel.hand_left.y >= skel.shoulder_center.y + 0.02;
        if check_hold_with_grace(
            left_head,
            &mut self.left_head_since,
            &mut self.left_head_last_seen,
            &mut self.last_left_head_at,
            now,
            Duration::from_millis(2000),
            Duration::from_millis(3500),
        ) && settings.on_left_hand_head != GestureAction::None
        {
            fired.push(("左手碰頭".to_string(), settings.on_left_hand_head));
        }

        // 7. 右手高舉偵測（約 90 度舉起且遠離頭部，左手未舉起，停留 2 秒）：召喚 10 秒發光長劍
        let ux = skel.shoulder_right.x - skel.elbow_right.x;
        let uy = skel.shoulder_right.y - skel.elbow_right.y;
        let uz = skel.shoulder_right.z - skel.elbow_right.z;
        let fx = skel.hand_right.x - skel.elbow_right.x;
        let fy = skel.hand_right.y - skel.elbow_right.y;
        let fz = skel.hand_right.z - skel.elbow_right.z;
        let u_len = (ux * ux + uy * uy + uz * uz).sqrt().max(1e-4);
        let f_len = (fx * fx + fy * fy + fz * fz).sqrt().max(1e-4);
        let cos_elbow = ((ux * fx + uy * fy + uz * fz) / (u_len * f_len)).clamp(-1.0, 1.0);
        let right_arm_up = left_hand_down
            && dist_rh >= 0.32
            && skel.hand_right.y > skel.elbow_right.y + 0.06
            && skel.elbow_right.y >= skel.shoulder_right.y - 0.22
            && cos_elbow.abs() <= 0.65;
        if check_hold_with_grace(
            right_arm_up,
            &mut self.right_arm_90_since,
            &mut self.right_arm_90_last_seen,
            &mut self.last_right_arm_90_at,
            now,
            Duration::from_millis(2000),
            Duration::from_millis(10200),
        ) && settings.on_right_arm_90 != GestureAction::None
        {
            fired.push(("右手高舉".to_string(), settings.on_right_arm_90));
        }

        // 8. 左手高舉偵測：左手高於左肘且遠離頭部、右手未舉起，停留 2 秒
        let left_arm_up = right_hand_down
            && dist_lh >= 0.38
            && skel.hand_left.y > skel.elbow_left.y + 0.08
            && skel.elbow_left.y >= skel.shoulder_left.y - 0.14;
        if check_hold_with_grace(
            left_arm_up,
            &mut self.left_arm_up_since,
            &mut self.left_arm_up_last_seen,
            &mut self.last_left_arm_up_at,
            now,
            Duration::from_millis(2000),
            Duration::from_millis(3000),
        ) && settings.on_left_arm_up != GestureAction::None
        {
            fired.push(("左手高舉".to_string(), settings.on_left_arm_up));
        }

        // 9. 右／左手出拳偵測（手臂伸直向前／外伸出，於胸肩高度停留 2 秒）
        let punch_right = cos_elbow < -0.72
            && (skel.hand_right.y - skel.shoulder_right.y).abs() < 0.22
            && vec3_dist(skel.hand_right, skel.shoulder_right) > 0.42;
        if check_hold_with_grace(
            punch_right,
            &mut self.punch_right_since,
            &mut self.punch_right_last_seen,
            &mut self.last_punch_right_at,
            now,
            Duration::from_millis(2000),
            Duration::from_millis(3000),
        ) && settings.on_punch_right != GestureAction::None
        {
            fired.push(("右手出拳".to_string(), settings.on_punch_right));
        }

        let lux = skel.shoulder_left.x - skel.elbow_left.x;
        let luy = skel.shoulder_left.y - skel.elbow_left.y;
        let luz = skel.shoulder_left.z - skel.elbow_left.z;
        let lfx = skel.hand_left.x - skel.elbow_left.x;
        let lfy = skel.hand_left.y - skel.elbow_left.y;
        let lfz = skel.hand_left.z - skel.elbow_left.z;
        let lu_len = (lux * lux + luy * luy + luz * luz).sqrt().max(1e-4);
        let lf_len = (lfx * lfx + lfy * lfy + lfz * lfz).sqrt().max(1e-4);
        let cos_elbow_left = ((lux * lfx + luy * lfy + luz * lfz) / (lu_len * lf_len)).clamp(-1.0, 1.0);
        let punch_left = cos_elbow_left < -0.72
            && (skel.hand_left.y - skel.shoulder_left.y).abs() < 0.22
            && vec3_dist(skel.hand_left, skel.shoulder_left) > 0.42;
        if check_hold_with_grace(
            punch_left,
            &mut self.punch_left_since,
            &mut self.punch_left_last_seen,
            &mut self.last_punch_left_at,
            now,
            Duration::from_millis(2000),
            Duration::from_millis(3000),
        ) && settings.on_punch_left != GestureAction::None
        {
            fired.push(("左手出拳".to_string(), settings.on_punch_left));
        }

        // 10. 自訂靜態姿勢比對（餘弦相似度 >= 0.90 停留 2 秒）
        let pose_len = settings.custom_poses.len();
        if self.pose_hold_since.len() != pose_len {
            self.pose_hold_since.resize(pose_len, None);
            self.pose_last_fired
                .resize(pose_len, now - Duration::from_secs(10));
        }

        if pose_len > 0 {
            let cur_feat = extract_pose_feature(skel);
            for (idx, pose) in settings.custom_poses.iter().enumerate() {
                if pose.action == GestureAction::None {
                    continue;
                }
                let sim = cosine_similarity(&cur_feat, &pose.feature);
                if sim >= 0.90 {
                    let since = self.pose_hold_since[idx].get_or_insert(now);
                    if now.duration_since(*since) >= Duration::from_millis(2000)
                        && now.duration_since(self.pose_last_fired[idx]) >= Duration::from_millis(2200)
                    {
                        self.pose_last_fired[idx] = now;
                        self.pose_hold_since[idx] = None;
                        fired.push((format!("自訂姿勢「{}」", pose.name), pose.action));
                    }
                } else {
                    self.pose_hold_since[idx] = None;
                }
            }
        }

        fired
    }

    /// 根據左／右手在 640×480 畫面上的投影座標與即時手勢／表情檢查九宮格觸發規則
    pub fn update_grid_rules(
        &mut self,
        left_px: Option<(f32, f32)>,
        right_px: Option<(f32, f32)>,
        live: GridLiveContext<'_>,
        settings: &GestureSettings,
    ) -> Vec<(String, GestureAction)> {
        let mut fired = Vec::new();
        if !settings.enabled || settings.grid_rules.is_empty() {
            return fired;
        }

        let now = Instant::now();
        let len = settings.grid_rules.len();
        if self.grid_hold_since.len() != len {
            self.grid_hold_since.resize(len, None);
            self.grid_last_seen.resize(len, now - Duration::from_secs(10));
            self.grid_last_fired.resize(len, now - Duration::from_secs(10));
        }

        // 先以格線滯回更新左右手「黏著」格號（與冷卻無關，維持連續追蹤）
        self.grid_cell_left = sticky_grid_cell(left_px, self.grid_cell_left);
        self.grid_cell_right = sticky_grid_cell(right_px, self.grid_cell_right);
        let left_cell = self.grid_cell_left;
        let right_cell = self.grid_cell_right;

        // 若正處於全域互斥冷卻期間（1.5 秒內），暫停累積並略過所有九宮格規則
        if now < self.grid_global_cooldown_until {
            for s in &mut self.grid_hold_since {
                *s = None;
            }
            return fired;
        }

        // 計算規則條件嚴格度分數：雙手同時條件與附加手勢/表情過濾優先於單純格位
        let rule_specificity = |rule: &GridZoneRule| -> u8 {
            let base = match rule.hand {
                GridHandTarget::BothHands => 4,
                _ => 1,
            };
            let filter_a_bonus = if rule.filter_a == GridConditionFilter::Any {
                0
            } else {
                2
            };
            let extra = if rule.use_and {
                let b_base = match rule.hand_b {
                    GridSecondaryHandTarget::RightHand
                    | GridSecondaryHandTarget::LeftHand
                    | GridSecondaryHandTarget::EitherHand => 3,
                    GridSecondaryHandTarget::NoLeftHand | GridSecondaryHandTarget::NoRightHand => 1,
                };
                let b_filter = if rule.filter_b == GridConditionFilter::Any {
                    0
                } else {
                    2
                };
                b_base + b_filter
            } else {
                0
            };
            base + filter_a_bonus + extra
        };

        let mut best_candidate: Option<((u8, u32), String, GestureAction)> = None;

        for (idx, rule) in settings.grid_rules.iter().enumerate() {
            if rule.action == GestureAction::None {
                continue;
            }
            // 先檢查主要條件（格子 A + 手部 A + 過濾 A；cell == 0 代表「全部格子」）
            let (hand_a_ok, a_left, a_right) = if rule.cell == 0 {
                match rule.hand {
                    GridHandTarget::RightHand => (right_cell.is_some(), false, true),
                    GridHandTarget::LeftHand => (left_cell.is_some(), true, false),
                    GridHandTarget::EitherHand => {
                        // 若設定為全部格子 + 臉部表情過濾，即使雙手未舉起也允許純表情觸發
                        let ok = if rule.filter_a.is_face_expression() {
                            true
                        } else {
                            left_cell.is_some() || right_cell.is_some()
                        };
                        (ok, left_cell.is_some(), right_cell.is_some())
                    }
                    GridHandTarget::BothHands => {
                        (left_cell.is_some() && right_cell.is_some(), true, true)
                    }
                }
            } else {
                match rule.hand {
                    GridHandTarget::RightHand => (right_cell == Some(rule.cell), false, true),
                    GridHandTarget::LeftHand => (left_cell == Some(rule.cell), true, false),
                    GridHandTarget::EitherHand => {
                        let l = left_cell == Some(rule.cell);
                        let r = right_cell == Some(rule.cell);
                        (l || r, l, r)
                    }
                    GridHandTarget::BothHands => (
                        left_cell == Some(rule.cell) && right_cell == Some(rule.cell),
                        true,
                        true,
                    ),
                }
            };
            let matched_a =
                hand_a_ok && matches_grid_condition_filter(rule.filter_a, a_left, a_right, live);

            // 若選擇「且」，則需同時符合第二條件（格子 B + 手部 B + 過濾 B；cell_b == 0 代表「全部格子」）
            let matched = if rule.use_and {
                let (hand_b_ok, b_left, b_right) = if rule.cell_b == 0 {
                    match rule.hand_b {
                        GridSecondaryHandTarget::RightHand => (right_cell.is_some(), false, true),
                        GridSecondaryHandTarget::LeftHand => (left_cell.is_some(), true, false),
                        GridSecondaryHandTarget::EitherHand => {
                            let ok = if rule.filter_b.is_face_expression() {
                                true
                            } else {
                                left_cell.is_some() || right_cell.is_some()
                            };
                            (ok, left_cell.is_some(), right_cell.is_some())
                        }
                        GridSecondaryHandTarget::NoLeftHand => (left_cell.is_none(), false, false),
                        GridSecondaryHandTarget::NoRightHand => {
                            (right_cell.is_none(), false, false)
                        }
                    }
                } else {
                    match rule.hand_b {
                        GridSecondaryHandTarget::RightHand => {
                            (right_cell == Some(rule.cell_b), false, true)
                        }
                        GridSecondaryHandTarget::LeftHand => {
                            (left_cell == Some(rule.cell_b), true, false)
                        }
                        GridSecondaryHandTarget::EitherHand => {
                            let l = left_cell == Some(rule.cell_b);
                            let r = right_cell == Some(rule.cell_b);
                            (l || r, l, r)
                        }
                        GridSecondaryHandTarget::NoLeftHand => {
                            (left_cell != Some(rule.cell_b), false, false)
                        }
                        GridSecondaryHandTarget::NoRightHand => {
                            (right_cell != Some(rule.cell_b), false, false)
                        }
                    }
                };
                let matched_b =
                    hand_b_ok && matches_grid_condition_filter(rule.filter_b, b_left, b_right, live);
                matched_a && matched_b
            } else {
                matched_a
            };
            let hold_dur = Duration::from_secs_f32(rule.hold_secs.clamp(0.0, 30.0));
            if check_hold_with_grace(
                matched,
                &mut self.grid_hold_since[idx],
                &mut self.grid_last_seen[idx],
                &mut self.grid_last_fired[idx],
                now,
                hold_dur,
                Duration::from_millis(3000),
            ) {
                let desc = format!("九宮格{}", format_grid_rule_desc(rule));
                let key = (
                    rule_specificity(rule),
                    (rule.hold_secs.clamp(0.0, 30.0) * 10.0) as u32,
                );
                let replace = best_candidate
                    .as_ref()
                    .is_none_or(|(best_key, _, _)| key > *best_key);
                if replace {
                    best_candidate = Some((key, desc, rule.action));
                }
            }
        }

        if let Some((_, desc, action)) = best_candidate {
            // 同幀僅觸發條件最嚴格的一條，並啟動 1.5 秒全域互斥冷卻
            self.grid_global_cooldown_until = now + Duration::from_millis(1500);
            for s in &mut self.grid_hold_since {
                *s = None;
            }
            fired.push((desc, action));
        }

        fired
    }
}

impl Default for GestureRecognizer {
    fn default() -> Self {
        Self::new()
    }
}

/// 每幀傳入粒子／特效系統的骨架 2D 投影資訊（供長劍追蹤與投籃互動使用）
#[derive(Debug, Clone, Copy, Default)]
pub struct SkeletonOverlayInput {
    pub right_hand_px: Option<(f32, f32)>,
    pub right_elbow_px: Option<(f32, f32)>,
    pub left_hand_px: Option<(f32, f32)>,
    /// 實際位於畫面內的左手掌／拳頭中心座標（未夾邊，超出畫面則為 None）
    pub left_palm_px: Option<(f32, f32)>,
    /// 實際位於畫面內的右手掌／拳頭中心座標（未夾邊，超出畫面則為 None）
    pub right_palm_px: Option<(f32, f32)>,
    pub hands_above_head: bool,
    pub hand_span_m: f32,
}

/// 單一浮動粒子實例
struct Particle {
    kind: ParticleKind,
    x: f32,
    y: f32,
    vy: f32,
    sway_phase: f32,
    sway_amp: f32,
    scale: f32,
    age: f32,
    lifetime: f32,
}

/// 落雷特效實例（由上而下劈落的分岔電光）
struct LightningEffect {
    age: f32,
    lifetime: f32,
    target_x: f32,
    seed: u64,
}

/// 右手發光長劍特效實例（持續 5 秒，跟隨拳頭與前臂方向揮動）
struct EnergySwordEffect {
    age: f32,
    lifetime: f32,
    last_hand_px: (f32, f32),
    last_dir: (f32, f32),
    trail: Vec<((f32, f32), (f32, f32), f32)>,
}

/// 「好棒棒~」扁額掉落特效實例
struct PlaqueEffect {
    age: f32,
    lifetime: f32,
}

/// 雙手舉起「熊熊火焰鬥氣」輪廓特效實例
struct FlameAuraEffect {
    age: f32,
    lifetime: f32,
}

/// 雙手掌間持球 2 秒後投籃 → 右上角空心入網互動特效狀態
enum BasketballPhase {
    Holding {
        pos: (f32, f32),
        age: f32,
    },
    FlyingOut {
        pos: (f32, f32),
        vx: f32,
        vy: f32,
        age: f32,
        spin: f32,
    },
    HoopAndSwish {
        hoop_age: f32,
        ball_pos: (f32, f32),
        ball_vy: f32,
        spin: f32,
        swished: bool,
        swish_age: f32,
    },
}

/// 雙手紅色拳擊手套特效（持續 5 秒，跟隨雙手各自位置移動）
struct BoxingGlovesEffect {
    age: f32,
    lifetime: f32,
    left_pos: Option<(f32, f32)>,
    right_pos: Option<(f32, f32)>,
}

/// 波動氣功蓄力 → 發射 → 擊碎攝影機鏡頭玻璃特效狀態
enum KamehamehaPhase {
    Charging {
        pos: (f32, f32),
        age: f32,
    },
    Launching {
        pos: (f32, f32),
        age: f32,
    },
    Shattered {
        impact: (f32, f32),
        age: f32,
        seed: u64,
    },
}

/// 640x480 畫面疊加粒子與手勢特效系統（所有通話參與者都能看到）
pub struct ParticleSystem {
    particles: Vec<Particle>,
    lightning: Option<LightningEffect>,
    sword: Option<EnergySwordEffect>,
    plaque: Option<PlaqueEffect>,
    flame_aura: Option<FlameAuraEffect>,
    basketball: Option<BasketballPhase>,
    basketball_cooldown_until: Instant,
    boxing_gloves: Option<BoxingGlovesEffect>,
    kamehameha: Option<KamehamehaPhase>,
    plaque_sprite: Option<Vec<u8>>,
    plaque_w: usize,
    plaque_h: usize,
    glove_sprite: Vec<u8>,
    glove_w: usize,
    glove_h: usize,
    rng_seed: u64,
    last_tick: Instant,
}

impl ParticleSystem {
    /// 建立新的粒子與特效系統，並預先點陣化「好棒棒~」書法字樣與載入去背拳擊手套貼圖
    pub fn new() -> Self {
        let (pw, ph, sprite) = rasterize_plaque_text("好棒棒~");
        let (gw, gh, glove_sprite) = load_embedded_boxing_glove();
        Self {
            particles: Vec::new(),
            lightning: None,
            sword: None,
            plaque: None,
            flame_aura: None,
            basketball: None,
            basketball_cooldown_until: Instant::now() - Duration::from_secs(5),
            boxing_gloves: None,
            kamehameha: None,
            plaque_sprite: sprite,
            plaque_w: pw,
            plaque_h: ph,
            glove_sprite,
            glove_w: gw,
            glove_h: gh,
            rng_seed: 0x9E37_79B9_7F4A_7C15,
            last_tick: Instant::now(),
        }
    }

    /// 簡易偽亂數產生器（0.0 ~ 1.0）
    fn next_rand(&mut self) -> f32 {
        self.rng_seed ^= self.rng_seed << 13;
        self.rng_seed ^= self.rng_seed >> 7;
        self.rng_seed ^= self.rng_seed << 17;
        ((self.rng_seed & 0xFFFF) as f32) / 65535.0
    }

    /// 觸發由上而下的落雷特效（`target_x` 為落雷目標水平座標）
    pub fn trigger_lightning(&mut self, target_x: f32) {
        self.rng_seed ^= 0x517C_C1B7_2722_0A95;
        self.lightning = Some(LightningEffect {
            age: 0.0,
            lifetime: 1.05,
            target_x: target_x.clamp(120.0, VCAM_WIDTH as f32 - 120.0),
            seed: self.rng_seed,
        });
        self.spawn_burst(ParticleKind::Sparkle, 10);
    }

    /// 召喚右手發光長劍（持續 10 秒，跟隨拳頭動作揮動）
    pub fn trigger_sword(&mut self) {
        self.sword = Some(EnergySwordEffect {
            age: 0.0,
            lifetime: 10.0,
            last_hand_px: (420.0, 310.0),
            last_dir: (-0.35, -0.94),
            trail: Vec::new(),
        });
    }

    /// 觸發「好棒棒~」扁額由上而下掉落
    pub fn trigger_plaque(&mut self) {
        self.plaque = Some(PlaqueEffect {
            age: 0.0,
            lifetime: 4.2,
        });
    }

    /// 觸發「熊熊火焰鬥氣」輪廓燃燒特效（持續 6 秒）
    pub fn trigger_flame_aura(&mut self) {
        self.flame_aura = Some(FlameAuraEffect {
            age: 0.0,
            lifetime: 6.0,
        });
    }

    /// 目前是否正處於「熊熊火焰鬥氣」特效期間（供背景執行緒決定是否擷取前景去背輪廓遮罩）
    pub fn has_active_flame_aura(&self) -> bool {
        self.flame_aura.is_some()
    }

    /// 目前是否有任何畫面特效正在進行中（尚未結束前全域鎖定，不觸發其他事件）
    pub fn has_active_effect(&self) -> bool {
        !self.particles.is_empty()
            || self.lightning.is_some()
            || self.sword.is_some()
            || self.plaque.is_some()
            || self.flame_aura.is_some()
            || self.basketball.is_some()
            || self.boxing_gloves.is_some()
            || self.kamehameha.is_some()
    }

    /// 觸發「投籃空心入網」特效：先出現於雙手掌之間停留 2 秒後投出，再於右上角籃球架空心入網
    pub fn trigger_basketball_shot(&mut self) {
        self.basketball = Some(BasketballPhase::Holding {
            pos: (320.0, 240.0),
            age: 0.0,
        });
    }

    /// 觸發「戴上紅色拳擊手套」特效（雙手套上拳擊手套並跟隨移動，持續 5 秒）
    pub fn trigger_boxing_gloves(&mut self) {
        self.boxing_gloves = Some(BoxingGlovesEffect {
            age: 0.0,
            lifetime: 5.0,
            left_pos: None,
            right_pos: None,
        });
    }

    /// 觸發「波動氣功擊碎鏡頭」特效（雙手之間蓄力放大 3 秒 → 向前發射 → 鏡頭玻璃碎裂 3 秒）
    pub fn trigger_kamehameha(&mut self) {
        self.kamehameha = Some(KamehamehaPhase::Charging {
            pos: (320.0, 250.0),
            age: 0.0,
        });
    }

    /// 由畫面底部噴出一批指定種類的浮動圖示粒子
    pub fn spawn_burst(&mut self, kind: ParticleKind, count: usize) {
        for i in 0..count {
            let rx = self.next_rand();
            let r_speed = self.next_rand();
            let r_phase = self.next_rand() * std::f32::consts::TAU;
            let r_scale = 1.6 + self.next_rand() * 1.1;
            let r_amp = 12.0 + self.next_rand() * 16.0;
            let r_life = 2.6 + self.next_rand() * 1.1;

            self.particles.push(Particle {
                kind,
                x: 60.0 + rx * (VCAM_WIDTH as f32 - 120.0),
                y: (VCAM_HEIGHT as f32) + 20.0 + (i as f32) * 14.0,
                vy: -(115.0 + r_speed * 95.0),
                sway_phase: r_phase,
                sway_amp: r_amp,
                scale: r_scale,
                age: 0.0,
                lifetime: r_life,
            });
        }
    }

    /// 更新所有粒子與特效狀態，並將畫面直接疊加繪製至 640x480 RGBA8 影格
    pub fn update_and_render(
        &mut self,
        rgba: &mut [u8],
        overlay: SkeletonOverlayInput,
        fg_mask: Option<&[u8]>,
    ) {
        let now = Instant::now();
        let dt = now
            .duration_since(self.last_tick)
            .as_secs_f32()
            .clamp(0.001, 0.1);
        self.last_tick = now;

        if rgba.len() != VCAM_WIDTH * VCAM_HEIGHT * 4 {
            return;
        }

        // 0. 若啟動「熊熊火焰鬥氣」，先沿著人物肩膀與頭部輪廓疊加燃燒火焰
        if let Some(aura) = self.flame_aura.as_mut() {
            aura.age += dt;
            if aura.age >= aura.lifetime {
                self.flame_aura = None;
            } else {
                render_flame_aura(rgba, fg_mask, aura.age, aura.lifetime);
            }
        }

        // 1. 更新並繪製浮動粒子
        for p in &mut self.particles {
            p.age += dt;
            p.y += p.vy * dt;
            p.sway_phase += dt * 4.2;
        }
        self.particles.retain(|p| p.age < p.lifetime && p.y > -40.0);

        for p in &self.particles {
            let alpha = if p.age > p.lifetime * 0.72 {
                ((p.lifetime - p.age) / (p.lifetime * 0.28)).clamp(0.0, 1.0)
            } else {
                1.0
            };
            let cx = p.x + p.sway_phase.sin() * p.sway_amp;
            draw_particle_sprite(rgba, p.kind, cx, p.y, p.scale, alpha);
        }

        // 2. 更新並繪製「從上而下落雷」
        if let Some(bolt) = self.lightning.as_mut() {
            bolt.age += dt;
            if bolt.age >= bolt.lifetime {
                self.lightning = None;
            } else {
                render_lightning_effect(rgba, bolt);
            }
        }

        // 3. 更新並繪製「右手發光長劍」（跟隨拳頭揮動，5 秒後自動消失）
        if let Some(sword) = self.sword.as_mut() {
            sword.age += dt;
            if sword.age >= sword.lifetime {
                self.sword = None;
            } else {
                if let (Some(hand_px), Some(elbow_px)) =
                    (overlay.right_hand_px, overlay.right_elbow_px)
                {
                    // 平滑追蹤拳頭位置與前臂指向
                    sword.last_hand_px.0 = sword.last_hand_px.0 * 0.35 + hand_px.0 * 0.65;
                    sword.last_hand_px.1 = sword.last_hand_px.1 * 0.35 + hand_px.1 * 0.65;
                    let dx = hand_px.0 - elbow_px.0;
                    let dy = hand_px.1 - elbow_px.1;
                    let len = (dx * dx + dy * dy).sqrt();
                    if len > 8.0 {
                        let nx = dx / len;
                        let ny = dy / len;
                        sword.last_dir.0 = sword.last_dir.0 * 0.35 + nx * 0.65;
                        sword.last_dir.1 = sword.last_dir.1 * 0.35 + ny * 0.65;
                        let dlen = (sword.last_dir.0.powi(2) + sword.last_dir.1.powi(2))
                            .sqrt()
                            .max(1e-4);
                        sword.last_dir.0 /= dlen;
                        sword.last_dir.1 /= dlen;
                    }
                }
                render_energy_sword(rgba, sword, dt);
            }
        }

        // 4. 更新並繪製「好棒棒扁額」
        if let Some(plaque) = self.plaque.as_mut() {
            plaque.age += dt;
            if plaque.age >= plaque.lifetime {
                self.plaque = None;
            } else {
                render_plaque_effect(
                    rgba,
                    plaque,
                    self.plaque_sprite.as_deref(),
                    self.plaque_w,
                    self.plaque_h,
                );
            }
        }

        // 5. 更新並繪製「雙手掌間停留 2 秒後投籃 → 右上角籃球架空心入網」互動特效
        self.update_and_render_basketball(rgba, overlay, dt, now);

        // 6. 更新並繪製「雙手紅色拳擊手套」（持續 5 秒，跟隨雙手各自位置移動）
        self.update_and_render_boxing_gloves(rgba, overlay, dt);

        // 7. 更新並繪製「波動氣功蓄力 3 秒 → 發射 → 擊碎鏡頭 3 秒」特效
        self.update_and_render_kamehameha(rgba, overlay, dt);
    }

    /// 處理雙手掌間持球 2 秒後投出（45°飛出）與 2 秒後右上角籃球架空心入網
    fn update_and_render_basketball(
        &mut self,
        rgba: &mut [u8],
        overlay: SkeletonOverlayInput,
        dt: f32,
        now: Instant,
    ) {
        let mut next_state: Option<BasketballPhase> = None;
        let mut clear_state = false;

        if let Some(state) = self.basketball.as_mut() {
            match state {
                BasketballPhase::Holding { pos, age } => {
                    *age += dt;
                    let left = overlay.left_palm_px.or(overlay.left_hand_px);
                    let right = overlay.right_palm_px.or(overlay.right_hand_px);
                    let target = match (left, right) {
                        (Some(lh), Some(rh)) => Some(((lh.0 + rh.0) * 0.5, (lh.1 + rh.1) * 0.5)),
                        (Some(lh), None) => Some(lh),
                        (None, Some(rh)) => Some(rh),
                        (None, None) => None,
                    };
                    if let Some(mid) = target {
                        // 若為第一幀（剛觸發），直接定位到兩手掌中間，避免從畫面中央飛入
                        if *age <= dt * 1.5 {
                            *pos = mid;
                        } else {
                            pos.0 = pos.0 * 0.4 + mid.0 * 0.6;
                            pos.1 = pos.1 * 0.4 + mid.1 * 0.6;
                        }
                    }

                    // 停在兩手掌之間達 2 秒後往右上角籃框方向投出
                    if *age >= 2.0 {
                        let speed = 680.0_f32;
                        next_state = Some(BasketballPhase::FlyingOut {
                            pos: *pos,
                            vx: speed * 0.7071,
                            vy: -speed * 0.7071,
                            age: 0.0,
                            spin: 0.0,
                        });
                    } else {
                        draw_basketball(rgba, pos.0, pos.1, 52.0, *age * 2.0, 1.0);
                    }
                }
                BasketballPhase::FlyingOut {
                    pos,
                    vx,
                    vy,
                    age,
                    spin,
                } => {
                    *age += dt;
                    pos.0 += *vx * dt;
                    pos.1 += *vy * dt;
                    *spin += dt * 12.0;

                    if pos.0 > -65.0
                        && pos.0 < VCAM_WIDTH as f32 + 65.0
                        && pos.1 > -65.0
                        && pos.1 < VCAM_HEIGHT as f32 + 65.0
                    {
                        draw_basketball(rgba, pos.0, pos.1, 50.0, *spin, 1.0);
                    }

                    // 投出後過 2 秒，於網格 2 號靠右下位置浮現籃球架並讓球由畫面上方落下空心入網
                    if *age >= 2.0 {
                        next_state = Some(BasketballPhase::HoopAndSwish {
                            hoop_age: 0.0,
                            ball_pos: (382.0, -34.0),
                            ball_vy: 140.0,
                            spin: 0.0,
                            swished: false,
                            swish_age: 0.0,
                        });
                    }
                }
                BasketballPhase::HoopAndSwish {
                    hoop_age,
                    ball_pos,
                    ball_vy,
                    spin,
                    swished,
                    swish_age,
                } => {
                    *hoop_age += dt;
                    *ball_vy += 980.0 * dt;
                    ball_pos.1 += *ball_vy * dt;
                    *spin += dt * 7.5;

                    let rim_x = 382.0_f32;
                    let rim_y = 132.0_f32;
                    if !*swished && ball_pos.1 >= rim_y {
                        *swished = true;
                        *swish_age = 0.0;
                    }
                    if *swished {
                        *swish_age += dt;
                    }

                    let alpha = if *hoop_age < 0.25 {
                        *hoop_age / 0.25
                    } else if *hoop_age > 2.15 {
                        ((2.65 - *hoop_age) / 0.50).clamp(0.0, 1.0)
                    } else {
                        1.0
                    };

                    let swish_flare = if *swished && *swish_age < 0.45 {
                        (1.0 - *swish_age / 0.45) * (std::f32::consts::PI * *swish_age / 0.45).sin()
                    } else {
                        0.0
                    };

                    // 先畫籃板與後方網線，再畫墜落的籃球，最後畫籃框前緣營造空心入網立體感
                    draw_basketball_hoop_back(rgba, rim_x, rim_y, swish_flare, alpha);
                    if ball_pos.1 < VCAM_HEIGHT as f32 + 40.0 {
                        draw_basketball(rgba, ball_pos.0, ball_pos.1, 21.0, *spin, alpha);
                    }
                    draw_basketball_hoop_front(rgba, rim_x, rim_y, swish_flare, alpha);

                    if *hoop_age >= 2.65 {
                        clear_state = true;
                    }
                }
            }
        }

        if let Some(ns) = next_state {
            self.basketball = Some(ns);
        } else if clear_state {
            self.basketball = None;
            self.basketball_cooldown_until = now + Duration::from_secs(2);
        }
    }

    /// 更新並繪製雙手紅色拳擊手套（跟隨雙手各自位置移動，持續 5 秒）
    fn update_and_render_boxing_gloves(
        &mut self,
        rgba: &mut [u8],
        overlay: SkeletonOverlayInput,
        dt: f32,
    ) {
        let Some(gloves) = self.boxing_gloves.as_mut() else {
            return;
        };
        gloves.age += dt;
        if gloves.age >= gloves.lifetime {
            self.boxing_gloves = None;
            return;
        }

        // 平滑追蹤左手與右手位置（優先使用掌心投影座標，其次手腕/關節座標）
        if let Some(lp) = overlay.left_palm_px.or(overlay.left_hand_px) {
            gloves.left_pos = Some(match gloves.left_pos {
                Some(prev) => (prev.0 * 0.3 + lp.0 * 0.7, prev.1 * 0.3 + lp.1 * 0.7),
                None => lp,
            });
        }
        if let Some(rp) = overlay.right_palm_px.or(overlay.right_hand_px) {
            gloves.right_pos = Some(match gloves.right_pos {
                Some(prev) => (prev.0 * 0.3 + rp.0 * 0.7, prev.1 * 0.3 + rp.1 * 0.7),
                None => rp,
            });
        }

        let fade_in = (gloves.age / 0.2).clamp(0.0, 1.0);
        let fade_out = ((gloves.lifetime - gloves.age) / 0.4).clamp(0.0, 1.0);
        let alpha = fade_in.min(fade_out);

        if let Some((lx, ly)) = gloves.left_pos {
            draw_boxing_glove(
                rgba,
                lx,
                ly,
                false,
                alpha,
                &self.glove_sprite,
                self.glove_w,
                self.glove_h,
            );
        }
        if let Some((rx, ry)) = gloves.right_pos {
            draw_boxing_glove(
                rgba,
                rx,
                ry,
                true,
                alpha,
                &self.glove_sprite,
                self.glove_w,
                self.glove_h,
            );
        }
    }

    /// 更新並繪製「波動氣功蓄力 3 秒 → 向前發射 → 擊碎攝影鏡頭玻璃 3 秒」特效
    fn update_and_render_kamehameha(
        &mut self,
        rgba: &mut [u8],
        overlay: SkeletonOverlayInput,
        dt: f32,
    ) {
        let mut next_state: Option<KamehamehaPhase> = None;
        let mut clear_state = false;
        let seed_base = self.rng_seed;

        if let Some(phase) = self.kamehameha.as_mut() {
            match phase {
                KamehamehaPhase::Charging { pos, age } => {
                    *age += dt;
                    let left = overlay.left_palm_px.or(overlay.left_hand_px);
                    let right = overlay.right_palm_px.or(overlay.right_hand_px);
                    let target = match (left, right) {
                        (Some(lh), Some(rh)) => Some(((lh.0 + rh.0) * 0.5, (lh.1 + rh.1) * 0.5)),
                        (Some(lh), None) => Some(lh),
                        (None, Some(rh)) => Some(rh),
                        (None, None) => None,
                    };
                    if let Some(mid) = target {
                        if *age <= dt * 1.5 {
                            *pos = mid;
                        } else {
                            pos.0 = pos.0 * 0.35 + mid.0 * 0.65;
                            pos.1 = pos.1 * 0.35 + mid.1 * 0.65;
                        }
                    }

                    render_kamehameha_charging(rgba, *pos, *age, 3.0);

                    // 由小至大蓄力達 3 秒後向前發射
                    if *age >= 3.0 {
                        next_state = Some(KamehamehaPhase::Launching {
                            pos: *pos,
                            age: 0.0,
                        });
                    }
                }
                KamehamehaPhase::Launching { pos, age } => {
                    *age += dt;
                    let t = (*age / 0.32).clamp(0.0, 1.0);
                    // 氣功球迅速朝鏡頭中央放大衝刺
                    let cur_x = pos.0 + (320.0 - pos.0) * t;
                    let cur_y = pos.1 + (240.0 - pos.1) * t;
                    let radius = 78.0 + t * 230.0;
                    render_kamehameha_launching(rgba, (cur_x, cur_y), radius, t);

                    if *age >= 0.32 {
                        next_state = Some(KamehamehaPhase::Shattered {
                            impact: (cur_x, cur_y),
                            age: 0.0,
                            seed: seed_base ^ 0xA5A5_5A5A_1234_5678,
                        });
                    }
                }
                KamehamehaPhase::Shattered { impact, age, seed } => {
                    *age += dt;
                    render_shattered_glass(rgba, *impact, *age, 3.0, *seed);
                    if *age >= 3.0 {
                        clear_state = true;
                    }
                }
            }
        }

        if let Some(ns) = next_state {
            self.kamehameha = Some(ns);
        } else if clear_state {
            self.kamehameha = None;
        }
    }
}

/// 將 Kinect 3D 骨架座標（公尺）投影至 640x480 彩色畫面像素座標
pub fn project_joint_to_color_px(joint: Vector4, mirror_horizontal: bool) -> Option<(f32, f32)> {
    if joint.z <= 0.25 {
        return None;
    }
    const FOCAL: f32 = 531.15;
    let raw_x = 320.0 + (joint.x / joint.z) * FOCAL;
    let cy = 240.0 - (joint.y / joint.z) * FOCAL;
    let cx = if mirror_horizontal {
        639.0 - raw_x
    } else {
        raw_x
    };
    Some((
        cx.clamp(20.0, VCAM_WIDTH as f32 - 20.0),
        cy.clamp(20.0, VCAM_HEIGHT as f32 - 20.0),
    ))
}

/// 推算手掌／拳頭中心並投影至 640x480 畫面座標；若掌心不在畫面範圍內或前臂過短則回傳 `None`（避免手臂誤判格子）
pub fn project_palm_to_color_px(
    hand: Vector4,
    elbow: Vector4,
    mirror_horizontal: bool,
) -> Option<(f32, f32)> {
    // 若手腕與手肘距離過近（遮擋或朝向鏡頭縮成一點），不進行不穩定的方向外推
    if vec3_dist(hand, elbow) < 0.12 {
        return None;
    }
    let palm = Vector4 {
        x: hand.x + (hand.x - elbow.x) * 0.28,
        y: hand.y + (hand.y - elbow.y) * 0.28,
        z: hand.z + (hand.z - elbow.z) * 0.28,
        w: 1.0,
    };
    if palm.z <= 0.25 {
        return None;
    }
    const FOCAL: f32 = 531.15;
    let raw_x = 320.0 + (palm.x / palm.z) * FOCAL;
    let cy = 240.0 - (palm.y / palm.z) * FOCAL;
    let cx = if mirror_horizontal {
        639.0 - raw_x
    } else {
        raw_x
    };
    if cx < 20.0 || cx > (VCAM_WIDTH as f32 - 20.0) || cy < 20.0 || cy > (VCAM_HEIGHT as f32 - 20.0) {
        return None;
    }
    Some((cx, cy))
}

/// 繪製從天而降的閃耀分岔落雷特效
fn render_lightning_effect(rgba: &mut [u8], bolt: &LightningEffect) {
    let progress = (bolt.age / bolt.lifetime).clamp(0.0, 1.0);
    // 閃光強度：前 0.15 秒爆亮，接著脈衝衰減
    let flicker = ((bolt.age * 42.0).sin() * 0.25 + 0.75).clamp(0.3, 1.0);
    let intensity = if progress < 0.14 {
        1.0
    } else {
        (1.0 - (progress - 0.14) / 0.86).powf(1.3) * flicker
    };

    // 初期全畫面微藍白閃電曝光閃爍
    if bolt.age < 0.14 {
        let flash = (1.0 - bolt.age / 0.14) * 0.36;
        for px in rgba.chunks_exact_mut(4) {
            px[0] = (px[0] as f32 + 190.0 * flash).min(255.0) as u8;
            px[1] = (px[1] as f32 + 225.0 * flash).min(255.0) as u8;
            px[2] = (px[2] as f32 + 255.0 * flash).min(255.0) as u8;
        }
    }

    // 產生 18 段鋸齒主閃電路徑（由 y=0 直劈 y=450）
    let mut s = bolt.seed ^ ((bolt.age * 16.0) as u64).wrapping_mul(0x9E37_79B9);
    let mut next_r = || -> f32 {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        ((s & 0xFFFF) as f32) / 65535.0
    };

    let segments = 18usize;
    let mut pts = Vec::with_capacity(segments + 1);
    let start_x = bolt.target_x + (next_r() - 0.5) * 30.0;
    pts.push((start_x, 0.0f32));

    for i in 1..=segments {
        let t = i as f32 / segments as f32;
        let y = t * 450.0;
        let jitter = (1.0 - t * 0.4) * 58.0;
        let x = (bolt.target_x + (next_r() - 0.5) * jitter).clamp(20.0, VCAM_WIDTH as f32 - 20.0);
        pts.push((x, y));
    }

    // 先畫外層電光藍暈，再畫純白核心
    for w in 0..segments {
        let (x0, y0) = pts[w];
        let (x1, y1) = pts[w + 1];
        draw_glow_segment(rgba, x0, y0, x1, y1, 10.0, [56, 189, 248], intensity * 0.65);
        draw_glow_segment(rgba, x0, y0, x1, y1, 4.5, [186, 230, 253], intensity * 0.9);
        draw_glow_segment(rgba, x0, y0, x1, y1, 2.0, [255, 255, 255], intensity);

        // 隨機分岔小閃電
        if w % 3 == 1 && w < segments - 2 {
            let bx = x1 + (if next_r() > 0.5 { 1.0 } else { -1.0 }) * (45.0 + next_r() * 45.0);
            let by = (y1 + 55.0 + next_r() * 40.0).min(470.0);
            draw_glow_segment(rgba, x1, y1, bx, by, 5.5, [129, 140, 248], intensity * 0.55);
            draw_glow_segment(rgba, x1, y1, bx, by, 1.8, [255, 255, 255], intensity * 0.85);
        }
    }
}

/// 繪製跟隨右手拳頭揮動的炫酷發光能量長劍（含劍氣殘影、金屬護手與雙層電漿劍刃）
fn render_energy_sword(rgba: &mut [u8], sword: &mut EnergySwordEffect, dt: f32) {
    let fade = if sword.age < 0.25 {
        sword.age / 0.25
    } else if sword.age > sword.lifetime - 0.55 {
        ((sword.lifetime - sword.age) / 0.55).clamp(0.0, 1.0)
    } else {
        1.0
    };
    let pulse = 0.86 + 0.14 * (sword.age * 10.0).sin();
    let alpha = fade * pulse;

    let (hx, hy) = sword.last_hand_px;
    let (dx, dy) = sword.last_dir;
    let px = -dy; // 法線向量（垂直劍身）
    let py = dx;

    let blade_len = 195.0_f32;
    let guard_x = hx + dx * 20.0;
    let guard_y = hy + dy * 20.0;
    let tip_x = guard_x + dx * blade_len;
    let tip_y = guard_y + dy * blade_len;

    // 紀錄劍氣揮動殘影
    sword.trail.push(((guard_x, guard_y), (tip_x, tip_y), 0.22));
    for item in &mut sword.trail {
        item.2 -= dt;
    }
    sword.trail.retain(|item| item.2 > 0.0);

    // 繪製揮動殘影光弧
    for (g, t, rem) in &sword.trail {
        let tr_alpha = (*rem / 0.22).clamp(0.0, 1.0) * 0.26 * alpha;
        draw_glow_segment(rgba, g.0, g.1, t.0, t.1, 14.0, [14, 165, 233], tr_alpha);
    }

    // 1. 劍柄（位於拳頭處）與底部能量寶石
    let pommel_x = hx - dx * 22.0;
    let pommel_y = hy - dy * 22.0;
    draw_glow_segment(rgba, pommel_x, pommel_y, guard_x, guard_y, 5.5, [30, 41, 59], alpha);
    draw_glow_segment(rgba, pommel_x, pommel_y, pommel_x + dx * 2.0, pommel_y + dy * 2.0, 7.0, [56, 189, 248], alpha);

    // 2. 雙翼科技感護手（金色與亮銀邊框）
    let wing = 26.0_f32;
    let g1x = guard_x + px * wing - dx * 6.0;
    let g1y = guard_y + py * wing - dy * 6.0;
    let g2x = guard_x - px * wing - dx * 6.0;
    let g2y = guard_y - py * wing - dy * 6.0;
    draw_glow_segment(rgba, g1x, g1y, g2x, g2y, 6.5, [245, 158, 11], alpha);
    draw_glow_segment(rgba, g1x, g1y, g2x, g2y, 3.0, [254, 240, 138], alpha);

    // 3. 能量長劍主體（外層電漿青藍光暈 + 中層能量刃 + 純白高能劍脊）
    draw_glow_segment(rgba, guard_x, guard_y, tip_x, tip_y, 17.0, [14, 165, 233], alpha * 0.48);
    draw_glow_segment(rgba, guard_x, guard_y, tip_x, tip_y, 9.5, [56, 189, 248], alpha * 0.85);
    draw_glow_segment(rgba, guard_x, guard_y, tip_x, tip_y, 4.2, [224, 242, 254], alpha);
    draw_glow_segment(rgba, guard_x, guard_y, tip_x, tip_y, 1.8, [255, 255, 255], alpha);
}

/// 繪製由上而下彈跳落下的傳統紅木金框「好棒棒」扁額
fn render_plaque_effect(
    rgba: &mut [u8],
    plaque: &PlaqueEffect,
    text_sprite: Option<&[u8]>,
    tw: usize,
    th: usize,
) {
    // 掉落彈跳緩動曲線（0.0 ~ 0.65 秒落下並微幅回彈，最後 0.5 秒淡出）
    let drop_t = (plaque.age / 0.65).clamp(0.0, 1.0);
    let bounce_y = if drop_t < 0.7 {
        let k = drop_t / 0.7;
        -115.0 + 145.0 * (k * k)
    } else {
        let k = (drop_t - 0.7) / 0.3;
        30.0 - (k * std::f32::consts::PI).sin() * 14.0 * (1.0 - k * 0.5)
    };
    let alpha = if plaque.age > plaque.lifetime - 0.5 {
        ((plaque.lifetime - plaque.age) / 0.5).clamp(0.0, 1.0)
    } else {
        1.0
    };

    let pw = 290isize;
    let ph = 96isize;
    let x0 = (VCAM_WIDTH as isize - pw) / 2;
    let y0 = bounce_y.round() as isize;

    // 繪製兩條懸掛金鍊
    for chain_x in [x0 + 38, x0 + pw - 38] {
        if y0 > 0 {
            draw_glow_segment(
                rgba,
                chain_x as f32,
                0.0,
                chain_x as f32,
                y0 as f32,
                2.5,
                [245, 158, 11],
                alpha,
            );
        }
    }

    // 繪製紅木底板與雙層金框
    for py in y0.max(0)..(y0 + ph).min(VCAM_HEIGHT as isize) {
        let ly = py - y0;
        for px in x0.max(0)..(x0 + pw).min(VCAM_WIDTH as isize) {
            let lx = px - x0;
            let outer_border = lx < 5 || lx >= pw - 5 || ly < 5 || ly >= ph - 5;
            let inner_border = (lx >= 9 && lx < pw - 9 && (ly == 9 || ly == ph - 10))
                || (ly >= 9 && ly < ph - 9 && (lx == 9 || lx == pw - 10));

            let col = if outer_border {
                [245, 158, 11] // 外金框
            } else if inner_border {
                [253, 224, 71] // 內金線
            } else {
                // 紅木紋理漸層
                let grain = ((ly * 3 + lx / 8) % 7) as u8;
                [88 + grain, 28 + grain / 2, 22, ]
            };

            let idx = ((py as usize) * VCAM_WIDTH + (px as usize)) * 4;
            let inv = 1.0 - alpha;
            rgba[idx] = (rgba[idx] as f32 * inv + col[0] as f32 * alpha) as u8;
            rgba[idx + 1] = (rgba[idx + 1] as f32 * inv + col[1] as f32 * alpha) as u8;
            rgba[idx + 2] = (rgba[idx + 2] as f32 * inv + col[2] as f32 * alpha) as u8;
            rgba[idx + 3] = 255;
        }
    }

    // 疊加「好棒棒」金色書法字樣
    if let Some(sprite) = text_sprite {
        let sx0 = x0 + (pw - tw as isize) / 2;
        let sy0 = y0 + (ph - th as isize) / 2;
        for ty in 0..th {
            let py = sy0 + ty as isize;
            if py < 0 || py >= VCAM_HEIGHT as isize {
                continue;
            }
            for tx in 0..tw {
                let px = sx0 + tx as isize;
                if px < 0 || px >= VCAM_WIDTH as isize {
                    continue;
                }
                let s_idx = (ty * tw + tx) * 4;
                let sa = (sprite[s_idx + 3] as f32 / 255.0) * alpha;
                if sa > 0.02 {
                    let d_idx = ((py as usize) * VCAM_WIDTH + (px as usize)) * 4;
                    let inv = 1.0 - sa;
                    rgba[d_idx] = (rgba[d_idx] as f32 * inv + sprite[s_idx] as f32 * sa) as u8;
                    rgba[d_idx + 1] =
                        (rgba[d_idx + 1] as f32 * inv + sprite[s_idx + 1] as f32 * sa) as u8;
                    rgba[d_idx + 2] =
                        (rgba[d_idx + 2] as f32 * inv + sprite[s_idx + 2] as f32 * sa) as u8;
                }
            }
        }
    }
}

/// 利用 Windows GDI 離線渲染清晰繁體中文扁額金字（預先執行一次，零執行期開銷）
fn rasterize_plaque_text(text: &str) -> (usize, usize, Option<Vec<u8>>) {
    const W: i32 = 240;
    const H: i32 = 68;

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: W,
            biHeight: -H,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bits_ptr: *mut std::ffi::c_void = ptr::null_mut();
    let hdc = unsafe { CreateCompatibleDC(None) };
    if hdc.is_invalid() {
        return (W as usize, H as usize, None);
    }

    let Ok(hbm) = (unsafe { CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) })
    else {
        unsafe {
            let _ = DeleteDC(hdc);
        }
        return (W as usize, H as usize, None);
    };

    if bits_ptr.is_null() {
        unsafe {
            let _ = DeleteObject(hbm);
            let _ = DeleteDC(hdc);
        }
        return (W as usize, H as usize, None);
    }

    let old_bm = unsafe { SelectObject(hdc, hbm) };
    let font_name: Vec<u16> = OsStr::new("Microsoft JhengHei")
        .encode_wide()
        .chain(Some(0))
        .collect();
    let hfont = unsafe {
        CreateFontW(
            56,
            0,
            0,
            0,
            FW_BOLD.0 as i32,
            0,
            0,
            0,
            0,
            0,
            0,
            4, // ANTIALIASED_QUALITY
            0,
            PCWSTR(font_name.as_ptr()),
        )
    };
    let old_font = unsafe { SelectObject(hdc, hfont) };

    let wide_text: Vec<u16> = OsStr::new(text).encode_wide().collect();
    unsafe {
        let _ = SetBkMode(hdc, TRANSPARENT);
        // 用純白繪製取得亮度作為 Alpha 遮罩，後續轉成亮金色字樣
        let _ = SetTextColor(hdc, windows::Win32::Foundation::COLORREF(0x00FF_FFFF));
        let _ = TextOutW(hdc, 36, 6, &wide_text);
    }

    let total = (W * H) as usize;
    let raw = unsafe { std::slice::from_raw_parts(bits_ptr as *const u8, total * 4) };
    let mut sprite = vec![0u8; total * 4];
    for i in 0..total {
        let intensity = raw[i * 4]; // 白字在黑底上的亮度即為覆蓋率
        if intensity > 12 {
            sprite[i * 4] = 253;     // R (金黃色)
            sprite[i * 4 + 1] = 224; // G
            sprite[i * 4 + 2] = 71;  // B
            sprite[i * 4 + 3] = intensity;
        }
    }

    unsafe {
        SelectObject(hdc, old_font);
        let _ = DeleteObject(hfont);
        SelectObject(hdc, old_bm);
        let _ = DeleteObject(hbm);
        let _ = DeleteDC(hdc);
    }

    (W as usize, H as usize, Some(sprite))
}

/// 繪製帶柔和邊緣發光的線段（供落雷與發光長劍使用）
fn draw_glow_segment(
    rgba: &mut [u8],
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    radius: f32,
    color: [u8; 3],
    alpha: f32,
) {
    if alpha <= 0.01 {
        return;
    }
    let min_x = (x0.min(x1) - radius).floor().max(0.0) as usize;
    let max_x = (x0.max(x1) + radius)
        .ceil()
        .min((VCAM_WIDTH - 1) as f32) as usize;
    let min_y = (y0.min(y1) - radius).floor().max(0.0) as usize;
    let max_y = (y0.max(y1) + radius)
        .ceil()
        .min((VCAM_HEIGHT - 1) as f32) as usize;

    let vx = x1 - x0;
    let vy = y1 - y0;
    let len_sq = vx * vx + vy * vy;

    for py in min_y..=max_y {
        for px in min_x..=max_x {
            let wx = px as f32 - x0;
            let wy = py as f32 - y0;
            let t = if len_sq > 1e-4 {
                ((wx * vx + wy * vy) / len_sq).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let cx = x0 + t * vx;
            let cy = y0 + t * vy;
            let dist = ((px as f32 - cx).powi(2) + (py as f32 - cy).powi(2)).sqrt();
            if dist < radius {
                let falloff = (1.0 - dist / radius).powf(0.8) * alpha;
                let idx = (py * VCAM_WIDTH + px) * 4;
                let inv = 1.0 - falloff;
                rgba[idx] = (rgba[idx] as f32 * inv + color[0] as f32 * falloff) as u8;
                rgba[idx + 1] = (rgba[idx + 1] as f32 * inv + color[1] as f32 * falloff) as u8;
                rgba[idx + 2] = (rgba[idx + 2] as f32 * inv + color[2] as f32 * falloff) as u8;
                rgba[idx + 3] = 255;
            }
        }
    }
}

impl Default for ParticleSystem {
    fn default() -> Self {
        Self::new()
    }
}

/// 在 RGBA8 畫面上繪製單一抗鋸齒向量／圖元粒子圖示
fn draw_particle_sprite(
    rgba: &mut [u8],
    kind: ParticleKind,
    cx: f32,
    cy: f32,
    scale: f32,
    alpha: f32,
) {
    let radius = (14.0 * scale).ceil() as isize;
    let x0 = (cx.round() as isize - radius).max(0);
    let x1 = (cx.round() as isize + radius).min(VCAM_WIDTH as isize - 1);
    let y0 = (cy.round() as isize - radius).max(0);
    let y1 = (cy.round() as isize + radius).min(VCAM_HEIGHT as isize - 1);

    for py in y0..=y1 {
        for px in x0..=x1 {
            let u = (px as f32 - cx) / (12.0 * scale);
            let v = (py as f32 - cy) / (12.0 * scale);

            let pixel_color: Option<[u8; 3]> = match kind {
                ParticleKind::Heart => {
                    // 心形隱式方程式：(x^2 + y^2 - 1)^3 - x^2 * y^3 <= 0
                    let x = u * 1.35;
                    let y = -v * 1.35 + 0.1;
                    let a = x * x + y * y - 0.75;
                    let val = a * a * a - x * x * y * y * y;
                    if val <= 0.0 {
                        Some([244, 63, 94]) // 亮粉紅愛心
                    } else {
                        None
                    }
                }
                ParticleKind::Sparkle => {
                    // 四角星形：|u|^0.6 + |v|^0.6 < 0.85
                    let d = u.abs().powf(0.65) + v.abs().powf(0.65);
                    if d < 0.55 {
                        Some([255, 250, 210])
                    } else if d < 0.88 {
                        Some([250, 204, 21]) // 金色閃耀光芒
                    } else {
                        None
                    }
                }
                ParticleKind::Clap => {
                    // 金黃圓徽＋雙手掌印輪廓
                    let dist = (u * u + v * v).sqrt();
                    if dist < 0.92 {
                        let palm_l = ((u + 0.22).powi(2) * 1.8 + (v - 0.05).powi(2)) < 0.14;
                        let palm_r = ((u - 0.22).powi(2) * 1.8 + (v + 0.05).powi(2)) < 0.14;
                        if palm_l || palm_r {
                            Some([255, 251, 235])
                        } else if dist > 0.78 {
                            Some([245, 158, 11])
                        } else {
                            Some([251, 191, 36])
                        }
                    } else {
                        None
                    }
                }
                ParticleKind::ThumbsUp => {
                    // 藍底圓徽＋袖口＋靠左翹起大拇指＋右側圓潤握拳（避免誤認成中指）
                    let dist = (u * u + v * v).sqrt();
                    if dist < 0.92 {
                        let cuff = u > -0.58 && u < -0.34 && v > -0.02 && v < 0.44;
                        let fist_body = u >= -0.26 && u <= 0.44 && v >= -0.08 && v <= 0.44;
                        let fist_round = (u - 0.34).max(0.0).powi(2) + (v - 0.18).powi(2) < 0.14;
                        let fist = fist_body && (u < 0.28 || fist_round);
                        // 拇指從拳頭左側向上斜伸而出，指尖圓潤
                        let thumb_center_u = -0.15 + (-v - 0.10).max(0.0) * 0.18;
                        let thumb = v >= -0.56
                            && v <= -0.05
                            && (u - thumb_center_u).abs() < 0.115;
                        if cuff {
                            Some([191, 219, 254])
                        } else if fist || thumb {
                            Some([255, 255, 255])
                        } else {
                            Some([37, 99, 235])
                        }
                    } else {
                        None
                    }
                }
            };

            if let Some(col) = pixel_color {
                let idx = ((py as usize) * VCAM_WIDTH + (px as usize)) * 4;
                let inv = 1.0 - alpha;
                rgba[idx] = (rgba[idx] as f32 * inv + col[0] as f32 * alpha) as u8;
                rgba[idx + 1] = (rgba[idx + 1] as f32 * inv + col[1] as f32 * alpha) as u8;
                rgba[idx + 2] = (rgba[idx + 2] as f32 * inv + col[2] as f32 * alpha) as u8;
                rgba[idx + 3] = 255;
            }
        }
    }
}

/// 計算由下而上竄升的對稱火舌強度（消除左右橫移感，保留劇烈上升氣流）
#[inline]
fn compute_upward_flame_intensity(xf: f32, yf: f32, t: f32, prox: f32, master: f32) -> f32 {
    // 透過左右對稱波形相加以抵銷橫向漂移，僅保留垂直「由下而上」的上升相位（yf * k + t）
    let sway = (yf * 0.042 + t * 0.72).sin() * 7.5;
    let sx = xf + sway;
    let up1 = ((sx * 0.085 + yf * 0.062 + t * 1.15).sin()
        + (-sx * 0.085 + yf * 0.062 + t * 1.15).sin())
        * 0.25
        + 0.5;
    let up2 = ((sx * 0.19 + yf * 0.115 + t * 1.85).cos()
        + (-sx * 0.19 + yf * 0.115 + t * 1.85).cos())
        * 0.25
        + 0.5;
    // 高頻細火舌：隨高度尖銳拉伸（垂直頻率較低、水平頻率較高）
    let tongues = ((sx * 0.31 + yf * 0.048 + t * 2.35).sin()
        + (-sx * 0.31 + yf * 0.048 + t * 2.35).sin())
        * 0.25
        + 0.5;
    let flicker = (up1 * 0.45 + up2 * 0.35 + tongues.powf(1.6) * 0.40).clamp(0.0, 1.25);
    (prox * (0.42 + 1.05 * flicker) * master).clamp(0.0, 1.0)
}

/// 連續平滑火焰色階（深紅暗燼 → 熾烈橘紅 → 金黃 → 爆燃白金核心）
#[inline]
fn flame_color_gradient(heat: f32) -> (f32, f32, f32) {
    let h = heat.clamp(0.0, 1.0);
    if h < 0.28 {
        let u = h / 0.28;
        (165.0 + 75.0 * u, 12.0 + 28.0 * u, 2.0 + 4.0 * u)
    } else if h < 0.58 {
        let u = (h - 0.28) / 0.30;
        (240.0 + 15.0 * u, 40.0 + 108.0 * u, 6.0 + 16.0 * u)
    } else if h < 0.84 {
        let u = (h - 0.58) / 0.26;
        (255.0, 148.0 + 78.0 * u, 22.0 + 78.0 * u)
    } else {
        let u = (h - 0.84) / 0.16;
        (255.0, 226.0 + 29.0 * u, 100.0 + 135.0 * u)
    }
}

/// 沿著人物肩膀與頭部輪廓疊加「熊熊火焰鬥氣」燃燒特效（由下而上氣流＋平滑誇張火色漸層）
fn render_flame_aura(rgba: &mut [u8], fg_mask: Option<&[u8]>, age: f32, lifetime: f32) {
    let fade_in = (age / 0.32).clamp(0.0, 1.0);
    let fade_out = ((lifetime - age) / 0.60).clamp(0.0, 1.0);
    let master = fade_in * fade_out;
    if master <= 0.01 {
        return;
    }

    let t = age * 14.0;
    let mut drew_mask_flame = false;
    if let Some(mask) = fg_mask.filter(|m| m.len() == VCAM_WIDTH * VCAM_HEIGHT) {
        // 透過多層向下採樣前景遮罩，在人物頭部與肩膀上方形成高達 136px 的由下而上爆燃火焰鬥氣
        const OFFSETS: &[(i32, i32, f32)] = &[
            (0, 6, 1.00),
            (0, 14, 0.96),
            (0, 24, 0.92),
            (0, 38, 0.86),
            (0, 54, 0.78),
            (0, 72, 0.68),
            (0, 92, 0.56),
            (0, 114, 0.42),
            (0, 136, 0.28),
            (-8, 14, 0.90),
            (8, 14, 0.90),
            (-16, 28, 0.78),
            (16, 28, 0.78),
            (-24, 48, 0.64),
            (24, 48, 0.64),
            (-30, 74, 0.48),
            (30, 74, 0.48),
            (-18, 102, 0.36),
            (18, 102, 0.36),
            (-32, 120, 0.24),
            (32, 120, 0.24),
        ];

        for y in 0..VCAM_HEIGHT {
            let row_off = y * VCAM_WIDTH;
            for x in 0..VCAM_WIDTH {
                // 僅在人物輪廓外側（或極薄邊緣）燃燒，不遮蔽臉部與身體主體
                if mask[row_off + x] >= 120 {
                    continue;
                }
                let mut max_prox = 0.0f32;
                for &(dx, dy, weight) in OFFSETS {
                    let sx = (x as i32 + dx).clamp(0, VCAM_WIDTH as i32 - 1) as usize;
                    let sy = (y as i32 + dy).clamp(0, VCAM_HEIGHT as i32 - 1) as usize;
                    let m = mask[sy * VCAM_WIDTH + sx];
                    if m >= 135 {
                        let p = ((m as f32 - 135.0) / 120.0).clamp(0.0, 1.0) * weight;
                        if p > max_prox {
                            max_prox = p;
                        }
                    }
                }
                if max_prox <= 0.02 {
                    continue;
                }

                let flame = compute_upward_flame_intensity(x as f32, y as f32, t, max_prox, master);
                if flame <= 0.03 {
                    continue;
                }

                drew_mask_flame = true;
                let (fr, fg, fb) = flame_color_gradient(flame);
                let blend = (flame * 0.72).clamp(0.0, 0.85);
                let inv = 1.0 - blend;
                let idx = (row_off + x) * 4;
                rgba[idx] = (rgba[idx] as f32 * inv + fr * blend + fr * flame * 0.45).min(255.0) as u8;
                rgba[idx + 1] = (rgba[idx + 1] as f32 * inv + fg * blend + fg * flame * 0.35).min(255.0) as u8;
                rgba[idx + 2] = (rgba[idx + 2] as f32 * inv + fb * blend + fb * flame * 0.25).min(255.0) as u8;
                rgba[idx + 3] = 255;
            }
        }
    }
    if !drew_mask_flame {
        // 無去背遮罩或遮罩為空時的備援鬥氣效果（全高由下而上竄升的誇張火焰氣柱光環）
        let cx = VCAM_WIDTH as f32 * 0.5;
        let cy = VCAM_HEIGHT as f32 * 0.66;
        for y in 0..VCAM_HEIGHT {
            for x in 40..(VCAM_WIDTH - 40) {
                let nx = (x as f32 - cx) / 185.0;
                let ny = (y as f32 - cy) / 260.0;
                let r = (nx * nx + ny * ny).sqrt();
                if !(0.66..=1.36).contains(&r) {
                    continue;
                }
                let band = (1.0 - ((r - 1.0).abs() / 0.35)).clamp(0.0, 1.0);
                let flame = compute_upward_flame_intensity(x as f32, y as f32, t, band, master);
                if flame <= 0.03 {
                    continue;
                }
                let (fr, fg, fb) = flame_color_gradient(flame);
                let blend = (flame * 0.72).clamp(0.0, 0.85);
                let inv = 1.0 - blend;
                let idx = (y * VCAM_WIDTH + x) * 4;
                rgba[idx] = (rgba[idx] as f32 * inv + fr * blend + fr * flame * 0.42).min(255.0) as u8;
                rgba[idx + 1] = (rgba[idx + 1] as f32 * inv + fg * blend + fg * flame * 0.32).min(255.0) as u8;
                rgba[idx + 2] = (rgba[idx + 2] as f32 * inv + fb * blend + fb * flame * 0.22).min(255.0) as u8;
            }
        }
    }
}

/// 繪製帶有黑色弧形球縫與 3D 立體高光的橘色籃球
fn draw_basketball(rgba: &mut [u8], cx: f32, cy: f32, radius: f32, spin: f32, alpha: f32) {
    if alpha <= 0.01 {
        return;
    }
    let min_x = (cx - radius - 2.0).floor().max(0.0) as usize;
    let max_x = (cx + radius + 2.0).ceil().min(VCAM_WIDTH as f32 - 1.0) as usize;
    let min_y = (cy - radius - 2.0).floor().max(0.0) as usize;
    let max_y = (cy + radius + 2.0).ceil().min(VCAM_HEIGHT as f32 - 1.0) as usize;

    let cos_s = spin.cos();
    let sin_s = spin.sin();

    for py in min_y..=max_y {
        for px in min_x..=max_x {
            let dx = (px as f32 - cx) / radius;
            let dy = (py as f32 - cy) / radius;
            let r2 = dx * dx + dy * dy;
            if r2 > 1.0 {
                continue;
            }
            let edge_aa = ((1.0 - r2.sqrt()) * radius * 0.9).clamp(0.0, 1.0) * alpha;

            // 旋轉球面座標繪製經典十字與雙弧線球縫
            let rx = dx * cos_s - dy * sin_s;
            let ry = dx * sin_s + dy * cos_s;
            let seam_h = ry.abs() < 0.055;
            let seam_v = rx.abs() < 0.055;
            let seam_arc1 = ((rx - 0.58).powi(2) * 1.4 + ry * ry * 0.55 - 0.36).abs() < 0.055;
            let seam_arc2 = ((rx + 0.58).powi(2) * 1.4 + ry * ry * 0.55 - 0.36).abs() < 0.055;
            let is_seam = seam_h || seam_v || seam_arc1 || seam_arc2;

            // 左上方 3D 球面打光
            let light = ((0.65 - (dx + 0.35) * 0.45 - (dy + 0.35) * 0.45) + 0.35).clamp(0.42, 1.18);
            let (br, bg, bb) = if is_seam {
                (28.0, 22.0, 20.0)
            } else {
                (
                    (238.0 * light).min(255.0),
                    (112.0 * light).min(255.0),
                    (24.0 * light).min(255.0),
                )
            };

            let idx = (py * VCAM_WIDTH + px) * 4;
            let inv = 1.0 - edge_aa;
            rgba[idx] = (rgba[idx] as f32 * inv + br * edge_aa) as u8;
            rgba[idx + 1] = (rgba[idx + 1] as f32 * inv + bg * edge_aa) as u8;
            rgba[idx + 2] = (rgba[idx + 2] as f32 * inv + bb * edge_aa) as u8;
            rgba[idx + 3] = 255;
        }
    }
}

/// 繪製右上角籃球架後半部（透明玻璃籃板、投籃方框與球網背側）
fn draw_basketball_hoop_back(
    rgba: &mut [u8],
    rim_x: f32,
    rim_y: f32,
    swish_flare: f32,
    alpha: f32,
) {
    if alpha <= 0.01 {
        return;
    }
    // 籃板區域（位於籃框後方上方）
    let bx0 = (rim_x - 66.0).max(0.0) as usize;
    let bx1 = (rim_x + 66.0).min(VCAM_WIDTH as f32 - 1.0) as usize;
    let by0 = (rim_y - 84.0).max(0.0) as usize;
    let by1 = (rim_y + 10.0).min(VCAM_HEIGHT as f32 - 1.0) as usize;

    for py in by0..=by1 {
        for px in bx0..=bx1 {
            let border = px <= bx0 + 3 || px >= bx1.saturating_sub(3) || py <= by0 + 3 || py >= by1.saturating_sub(3);
            let sq_x0 = rim_x as usize - 24;
            let sq_x1 = rim_x as usize + 24;
            let sq_y0 = rim_y as usize - 38;
            let sq_y1 = rim_y as usize - 2;
            let shooter_sq = (px >= sq_x0 && px <= sq_x1 && py >= sq_y0 && py <= sq_y1)
                && (px <= sq_x0 + 2 || px >= sq_x1 - 2 || py <= sq_y0 + 2 || py >= sq_y1 - 2);

            let (cr, cg, cb, a) = if border || shooter_sq {
                (239.0, 68.0, 68.0, 0.90 * alpha)
            } else {
                (241.0, 245.0, 249.0, 0.42 * alpha)
            };
            let idx = (py * VCAM_WIDTH + px) * 4;
            let inv = 1.0 - a;
            rgba[idx] = (rgba[idx] as f32 * inv + cr * a) as u8;
            rgba[idx + 1] = (rgba[idx + 1] as f32 * inv + cg * a) as u8;
            rgba[idx + 2] = (rgba[idx + 2] as f32 * inv + cb * a) as u8;
        }
    }

    // 籃框後緣（深橘色橢圓）
    draw_glow_segment(
        rgba,
        rim_x - 32.0,
        rim_y - 2.0,
        rim_x + 32.0,
        rim_y - 2.0,
        2.6,
        [194, 65, 12],
        0.92 * alpha,
    );

    // 繪製白色菱形球網（隨 swish_flare 往外抖動擴張）
    let net_h = 44.0 + swish_flare * 6.0;
    let top_half = 30.0_f32;
    let bot_half = 17.0 + swish_flare * 12.0;
    for i in 0..=4 {
        let frac = i as f32 / 4.0;
        let x_top = rim_x - top_half + frac * top_half * 2.0;
        let x_bot = rim_x - bot_half + frac * bot_half * 2.0;
        draw_glow_segment(
            rgba,
            x_top,
            rim_y + 2.0,
            x_bot,
            rim_y + net_h,
            1.1,
            [248, 250, 252],
            0.78 * alpha,
        );
    }
    for row in 1..=3 {
        let r_frac = row as f32 / 3.5;
        let y_row = rim_y + r_frac * net_h;
        let half_w = top_half * (1.0 - r_frac) + bot_half * r_frac;
        draw_glow_segment(
            rgba,
            rim_x - half_w,
            y_row,
            rim_x + half_w,
            y_row,
            1.0,
            [248, 250, 252],
            0.72 * alpha,
        );
    }
}

/// 繪製籃框前緣，讓籃球落下時呈現真實「空心入網」遮擋層次
fn draw_basketball_hoop_front(
    rgba: &mut [u8],
    rim_x: f32,
    rim_y: f32,
    _swish_flare: f32,
    alpha: f32,
) {
    if alpha <= 0.01 {
        return;
    }
    draw_glow_segment(
        rgba,
        rim_x - 33.0,
        rim_y + 2.0,
        rim_x + 33.0,
        rim_y + 2.0,
        3.0,
        [249, 115, 22],
        0.96 * alpha,
    );
}

/// 載入內嵌的去背拳擊手套 RGBA PNG 貼圖（`assets/boxing_glove.png`）
fn load_embedded_boxing_glove() -> (usize, usize, Vec<u8>) {
    const GLOVE_PNG: &[u8] = include_bytes!("../assets/boxing_glove.png");
    match image::load_from_memory(GLOVE_PNG) {
        Ok(img) => {
            let rgba = img.to_rgba8();
            let (w, h) = (rgba.width() as usize, rgba.height() as usize);
            (w, h, rgba.into_raw())
        }
        Err(_) => (0, 0, Vec::new()),
    }
}

/// 繪製去背拳擊手套貼圖（支援水平翻轉為左／右手套，含透明混合）
#[allow(clippy::too_many_arguments)]
fn draw_boxing_glove(
    rgba: &mut [u8],
    cx: f32,
    cy: f32,
    flip_x: bool,
    alpha: f32,
    sprite: &[u8],
    sw: usize,
    sh: usize,
) {
    if alpha <= 0.01 || sw == 0 || sh == 0 || sprite.len() != sw * sh * 4 {
        return;
    }
    let dst_w = 116.0_f32;
    let dst_h = dst_w * (sh as f32 / sw as f32);
    let x0 = (cx - dst_w * 0.5).floor() as i32;
    let y0 = (cy - dst_h * 0.5).floor() as i32;
    let x1 = (cx + dst_w * 0.5).ceil() as i32;
    let y1 = (cy + dst_h * 0.5).ceil() as i32;

    for py in y0.max(0)..=y1.min(VCAM_HEIGHT as i32 - 1) {
        let v = ((py as f32 - (cy - dst_h * 0.5)) / dst_h).clamp(0.0, 1.0);
        let sy = ((v * (sh - 1) as f32).round() as usize).min(sh - 1);
        for px in x0.max(0)..=x1.min(VCAM_WIDTH as i32 - 1) {
            let mut u = ((px as f32 - (cx - dst_w * 0.5)) / dst_w).clamp(0.0, 1.0);
            if flip_x {
                u = 1.0 - u;
            }
            let sx = ((u * (sw - 1) as f32).round() as usize).min(sw - 1);
            let si = (sy * sw + sx) * 4;
            let sa = sprite[si + 3];
            if sa < 6 {
                continue;
            }
            let a = (sa as f32 / 255.0) * alpha;
            let inv = 1.0 - a;
            let di = (py as usize * VCAM_WIDTH + px as usize) * 4;
            rgba[di] = (rgba[di] as f32 * inv + sprite[si] as f32 * a) as u8;
            rgba[di + 1] = (rgba[di + 1] as f32 * inv + sprite[si + 1] as f32 * a) as u8;
            rgba[di + 2] = (rgba[di + 2] as f32 * inv + sprite[si + 2] as f32 * a) as u8;
            rgba[di + 3] = 255;
        }
    }
}

/// 繪製「波動氣功」於雙手之間由小至大蓄力（0 → 3 秒）
fn render_kamehameha_charging(rgba: &mut [u8], pos: (f32, f32), age: f32, duration: f32) {
    let progress = (age / duration).clamp(0.0, 1.0);
    // 氣功球半徑從 12px 隨時間放大至 80px，加上高頻脈動
    let pulse = 1.0 + 0.08 * (age * 22.0).sin();
    let radius = (12.0 + progress.powf(1.25) * 68.0) * pulse;
    let outer_r = radius * 1.85;

    let min_x = (pos.0 - outer_r).floor().max(0.0) as i32;
    let max_x = (pos.0 + outer_r).ceil().min((VCAM_WIDTH - 1) as f32) as i32;
    let min_y = (pos.1 - outer_r).floor().max(0.0) as i32;
    let max_y = (pos.1 + outer_r).ceil().min((VCAM_HEIGHT - 1) as f32) as i32;

    for py in min_y..=max_y {
        for px in min_x..=max_x {
            let dx = px as f32 - pos.0;
            let dy = py as f32 - pos.1;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist > outer_r {
                continue;
            }
            let nr = dist / radius;
            let idx = (py as usize * VCAM_WIDTH + px as usize) * 4;

            if nr < 0.48 {
                // 極亮白藍核心
                let w = 1.0 - (nr / 0.48) * 0.25;
                rgba[idx] = (rgba[idx] as f32 + 230.0 * w).min(255.0) as u8;
                rgba[idx + 1] = (rgba[idx + 1] as f32 + 248.0 * w).min(255.0) as u8;
                rgba[idx + 2] = 255;
            } else if nr < 1.0 {
                // 高能量電漿青藍色球體
                let t = (nr - 0.48) / 0.52;
                let glow = (1.0 - t * 0.45) * (0.7 + 0.3 * progress);
                rgba[idx] = (rgba[idx] as f32 + 65.0 * glow).min(255.0) as u8;
                rgba[idx + 1] = (rgba[idx + 1] as f32 + 210.0 * glow).min(255.0) as u8;
                rgba[idx + 2] = (rgba[idx + 2] as f32 + 255.0 * glow).min(255.0) as u8;
            } else {
                // 外圍散射藍光暈
                let t = (dist - radius) / (outer_r - radius);
                let halo = (1.0 - t).powf(2.0) * (0.55 + 0.45 * progress);
                rgba[idx] = (rgba[idx] as f32 + 25.0 * halo).min(255.0) as u8;
                rgba[idx + 1] = (rgba[idx + 1] as f32 + 150.0 * halo).min(255.0) as u8;
                rgba[idx + 2] = (rgba[idx + 2] as f32 + 255.0 * halo).min(255.0) as u8;
            }
        }
    }

    // 繪製圍繞氣功球的旋轉電弧光線
    let arc_count = 6;
    for i in 0..arc_count {
        let base_ang = age * 7.5 + (i as f32) * (std::f32::consts::TAU / arc_count as f32);
        let r0 = radius * 0.65;
        let r1 = radius * (1.25 + 0.3 * progress);
        let mid_ang = base_ang + 0.45;
        let x0 = pos.0 + base_ang.cos() * r0;
        let y0 = pos.1 + base_ang.sin() * r0;
        let xm = pos.0 + mid_ang.cos() * ((r0 + r1) * 0.55);
        let ym = pos.1 + mid_ang.sin() * ((r0 + r1) * 0.55);
        let x1 = pos.0 + (base_ang + 0.9).cos() * r1;
        let y1 = pos.1 + (base_ang + 0.9).sin() * r1;
        draw_glow_segment(rgba, x0, y0, xm, ym, 1.8, [180, 240, 255], 0.78);
        draw_glow_segment(rgba, xm, ym, x1, y1, 1.4, [90, 200, 255], 0.68);
    }
}

/// 繪製氣功朝攝影機鏡頭高速衝刺放大特效
fn render_kamehameha_launching(rgba: &mut [u8], pos: (f32, f32), radius: f32, t: f32) {
    let outer_r = radius * 1.45;
    let min_x = (pos.0 - outer_r).floor().max(0.0) as i32;
    let max_x = (pos.0 + outer_r).ceil().min((VCAM_WIDTH - 1) as f32) as i32;
    let min_y = (pos.1 - outer_r).floor().max(0.0) as i32;
    let max_y = (pos.1 + outer_r).ceil().min((VCAM_HEIGHT - 1) as f32) as i32;

    for py in min_y..=max_y {
        for px in min_x..=max_x {
            let dx = px as f32 - pos.0;
            let dy = py as f32 - pos.1;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist > outer_r {
                continue;
            }
            let glow = (1.0 - (dist / outer_r)).powf(1.4) * (0.75 + 0.25 * t);
            let idx = (py as usize * VCAM_WIDTH + px as usize) * 4;
            rgba[idx] = (rgba[idx] as f32 + 190.0 * glow).min(255.0) as u8;
            rgba[idx + 1] = (rgba[idx + 1] as f32 + 235.0 * glow).min(255.0) as u8;
            rgba[idx + 2] = (rgba[idx + 2] as f32 + 255.0 * glow).min(255.0) as u8;
        }
    }
}

/// 繪製全畫面攝影機鏡頭玻璃被氣功擊碎裂紋效果（持續約 3 秒）
fn render_shattered_glass(
    rgba: &mut [u8],
    impact: (f32, f32),
    age: f32,
    duration: f32,
    seed: u64,
) {
    let fade_out = if age > duration - 0.55 {
        ((duration - age) / 0.55).clamp(0.0, 1.0)
    } else {
        1.0
    };
    if fade_out <= 0.01 {
        return;
    }

    // 撞擊瞬間短暫白藍閃光（前 0.22 秒）
    if age < 0.22 {
        let flash = (1.0 - age / 0.22) * 0.72;
        for px in rgba.chunks_exact_mut(4) {
            px[0] = (px[0] as f32 * (1.0 - flash) + 230.0 * flash) as u8;
            px[1] = (px[1] as f32 * (1.0 - flash) + 248.0 * flash) as u8;
            px[2] = (px[2] as f32 * (1.0 - flash) + 255.0 * flash) as u8;
        }
    }

    // 簡易確定性亂數產生放射狀與蜘蛛網狀裂痕
    let mut s = seed;
    let mut rand_f = || -> f32 {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        ((s & 0xFFFF) as f32) / 65535.0
    };

    let ray_count = 18;
    let ring_radii = [34.0_f32, 78.0, 145.0, 235.0, 340.0];
    let mut ring_pts: Vec<Vec<(f32, f32)>> = vec![Vec::with_capacity(ray_count); ring_radii.len()];

    // 1. 放射狀主裂縫（含折線抖動與分支裂縫）
    for i in 0..ray_count {
        let base_ang = (i as f32 / ray_count as f32) * std::f32::consts::TAU
            + (rand_f() - 0.5) * 0.22;
        let mut prev = impact;
        for (r_idx, &r_target) in ring_radii.iter().enumerate() {
            let ang = base_ang + (rand_f() - 0.5) * 0.16;
            let r = r_target * (0.88 + rand_f() * 0.24);
            let next = (impact.0 + ang.cos() * r, impact.1 + ang.sin() * r);
            ring_pts[r_idx].push(next);

            // 深色裂縫底線 + 亮白反光玻璃邊緣
            draw_glow_segment(
                rgba,
                prev.0 + 1.2,
                prev.1 + 1.2,
                next.0 + 1.2,
                next.1 + 1.2,
                1.6,
                [25, 35, 50],
                0.70 * fade_out,
            );
            draw_glow_segment(
                rgba,
                prev.0,
                prev.1,
                next.0,
                next.1,
                1.4,
                [235, 248, 255],
                0.88 * fade_out,
            );

            // 外圍隨機分叉小裂痕
            if r_idx >= 1 && rand_f() > 0.42 {
                let branch_ang = ang + if rand_f() > 0.5 { 0.45 } else { -0.45 };
                let branch_len = 28.0 + rand_f() * 48.0;
                let bx = next.0 + branch_ang.cos() * branch_len;
                let by = next.1 + branch_ang.sin() * branch_len;
                draw_glow_segment(
                    rgba,
                    next.0,
                    next.1,
                    bx,
                    by,
                    1.0,
                    [225, 242, 255],
                    0.72 * fade_out,
                );
            }
            prev = next;
        }
    }

    // 2. 同心蜘蛛網狀橫向碎裂紋
    for pts in &ring_pts {
        for i in 0..pts.len() {
            if rand_f() > 0.18 {
                let p0 = pts[i];
                let p1 = pts[(i + 1) % pts.len()];
                draw_glow_segment(
                    rgba,
                    p0.0 + 1.0,
                    p0.1 + 1.0,
                    p1.0 + 1.0,
                    p1.1 + 1.0,
                    1.2,
                    [30, 42, 58],
                    0.58 * fade_out,
                );
                draw_glow_segment(
                    rgba,
                    p0.0,
                    p0.1,
                    p1.0,
                    p1.1,
                    1.1,
                    [235, 248, 255],
                    0.78 * fade_out,
                );
            }
        }
    }

    // 3. 撞擊中心點碎裂白斑
    for i in 0..10 {
        let ang = (i as f32 / 10.0) * std::f32::consts::TAU;
        let len = 10.0 + rand_f() * 14.0;
        draw_glow_segment(
            rgba,
            impact.0,
            impact.1,
            impact.0 + ang.cos() * len,
            impact.1 + ang.sin() * len,
            2.2,
            [255, 255, 255],
            0.92 * fade_out,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 驗證幾何姿勢特徵正規化與粒子特效渲染
    #[test]
    fn test_pose_feature_and_particles() {
        let skel = SkeletonSnapshot {
            head: Vector4 { x: 0.0, y: 0.5, z: 1.5, w: 1.0 },
            shoulder_center: Vector4 { x: 0.0, y: 0.25, z: 1.5, w: 1.0 },
            shoulder_left: Vector4 { x: -0.2, y: 0.25, z: 1.5, w: 1.0 },
            shoulder_right: Vector4 { x: 0.2, y: 0.25, z: 1.5, w: 1.0 },
            elbow_left: Vector4 { x: -0.3, y: 0.0, z: 1.5, w: 1.0 },
            elbow_right: Vector4 { x: 0.3, y: 0.0, z: 1.5, w: 1.0 },
            hand_left: Vector4 { x: -0.35, y: 0.3, z: 1.4, w: 1.0 },
            hand_right: Vector4 { x: 0.35, y: 0.3, z: 1.4, w: 1.0 },
        };

        let feat = extract_pose_feature(&skel);
        let sim = cosine_similarity(&feat, &feat);
        assert!((sim - 1.0).abs() < 1e-4);

        let mut ps = ParticleSystem::new();
        ps.spawn_burst(ParticleKind::Clap, 8);
        ps.trigger_lightning(320.0);
        ps.trigger_sword();
        ps.trigger_plaque();
        ps.trigger_flame_aura();
        ps.trigger_basketball_shot();
        ps.trigger_boxing_gloves();
        ps.trigger_kamehameha();
        let mut frame = vec![20u8; VCAM_WIDTH * VCAM_HEIGHT * 4];
        let mask = vec![255u8; VCAM_WIDTH * VCAM_HEIGHT];
        ps.update_and_render(
            &mut frame,
            SkeletonOverlayInput {
                right_hand_px: Some((400.0, 280.0)),
                right_elbow_px: Some((420.0, 360.0)),
                left_hand_px: Some((260.0, 280.0)),
                left_palm_px: Some((260.0, 260.0)),
                right_palm_px: Some((400.0, 260.0)),
                hands_above_head: false,
                hand_span_m: 0.4,
            },
            Some(&mask),
        );
        assert_eq!(frame.len(), VCAM_WIDTH * VCAM_HEIGHT * 4);
    }

    /// 驗證九宮格格線滯回：手在格線附近抖動時不換格，真正深入新格子才切換（第 2 層第 8 項）
    #[test]
    fn test_sticky_grid_cell_hysteresis() {
        // 手首次出現於格 1（左上）→ 直接採用原始格號
        assert_eq!(sticky_grid_cell(Some((100.0, 80.0)), None), Some(1));

        // 剛越過格線僅 3px（小於 8px 滯回距離）→ 維持原格 1，避免抖動重置停留計時
        assert_eq!(
            sticky_grid_cell(Some((216.0, 80.0)), Some(1)),
            Some(1),
            "剛越過格線時應維持原格"
        );

        // 深入新格子（x ≥ 213.33 + 8）→ 才真正切換到格 2
        assert_eq!(sticky_grid_cell(Some((230.0, 80.0)), Some(1)), Some(2));

        // 垂直方向同理：由格 2 往下越過 y=160 僅 4px 仍維持格 2
        assert_eq!(sticky_grid_cell(Some((300.0, 164.0)), Some(2)), Some(2));
        // 超過滯回距離才切換到正下方的格 5
        assert_eq!(sticky_grid_cell(Some((300.0, 180.0)), Some(2)), Some(5));

        // 手離開畫面 → 回傳 None（不保留舊格號）
        assert_eq!(sticky_grid_cell(None, Some(5)), None);
    }

    /// 驗證九宮格規則可搭配「手部靜態手勢」與「臉部表情」過濾條件
    #[test]
    fn test_grid_rules_with_hand_gesture_and_face_expression() {
        let mut rec = GestureRecognizer::new();
        let mut settings = GestureSettings::default();
        settings.enabled = true;
        settings.grid_rules = vec![GridZoneRule {
            cell: 5,
            hand: GridHandTarget::RightHand,
            filter_a: GridConditionFilter::Ok,
            use_and: true,
            cell_b: 0,
            hand_b: GridSecondaryHandTarget::EitherHand,
            filter_b: GridConditionFilter::FaceSmile,
            hold_secs: 0.0,
            action: GestureAction::FlameAura,
        }];

        // 右手在格 5 但手勢不是 OK → 不觸發
        let miss = rec.update_grid_rules(
            None,
            Some((320.0, 240.0)),
            GridLiveContext {
                left_gesture: None,
                right_gesture: Some("✊ 握拳 (Fist)"),
                face_expr: Some("😄 開心微笑"),
            },
            &settings,
        );
        assert!(miss.is_empty());

        // 右手在格 5 比 OK 且開心微笑 → 立即觸發
        let hit = rec.update_grid_rules(
            None,
            Some((320.0, 240.0)),
            GridLiveContext {
                left_gesture: None,
                right_gesture: Some("👌 OK 手勢"),
                face_expr: Some("😄 開心微笑"),
            },
            &settings,
        );
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].1, GestureAction::FlameAura);
    }
}
