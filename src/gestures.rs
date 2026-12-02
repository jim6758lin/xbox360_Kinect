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
use std::time::{Duration, Instant};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY,
    VK_MEDIA_PLAY_PAUSE, VK_VOLUME_DOWN, VK_VOLUME_MUTE, VK_VOLUME_UP,
};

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
    VolumeUp,
    VolumeDown,
    VolumeMute,
    MediaPlayPause,
    ToggleAwayMask,
    NextStyleFilter,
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
            (GestureAction::VolumeUp, "系統：音量調大"),
            (GestureAction::VolumeDown, "系統：音量調小"),
            (GestureAction::VolumeMute, "系統：靜音切換"),
            (GestureAction::MediaPlayPause, "系統：播放 / 暫停"),
            (GestureAction::ToggleAwayMask, "鏡頭：切換暫離遮罩"),
            (GestureAction::NextStyleFilter, "鏡頭：切換下一個濾鏡"),
        ]
    }

    /// 取得動作中文名稱
    pub fn label(&self) -> &'static str {
        Self::all_with_labels()
            .iter()
            .find(|(a, _)| a == self)
            .map(|(_, l)| *l)
            .unwrap_or("自訂動作")
    }
}

/// 內建動態手勢綁定設定
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GestureSettings {
    pub enabled: bool,
    pub on_clap: GestureAction,
    pub on_wave_right: GestureAction,
    pub on_hands_up: GestureAction,
    pub custom_poses: Vec<CustomPose>,
}

impl Default for GestureSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            on_clap: GestureAction::Particles(ParticleKind::Clap),
            on_wave_right: GestureAction::Particles(ParticleKind::Sparkle),
            on_hands_up: GestureAction::Particles(ParticleKind::Heart),
            custom_poses: Vec::new(),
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

/// 執行系統媒體／音量控制熱鍵（透過 Win32 `SendInput`）
pub fn trigger_system_key_action(action: GestureAction) {
    let (vk, repeat) = match action {
        GestureAction::VolumeUp => (VK_VOLUME_UP, 2),
        GestureAction::VolumeDown => (VK_VOLUME_DOWN, 2),
        GestureAction::VolumeMute => (VK_VOLUME_MUTE, 1),
        GestureAction::MediaPlayPause => (VK_MEDIA_PLAY_PAUSE, 1),
        _ => return,
    };
    for _ in 0..repeat {
        send_virtual_key(vk);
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
    // 拍手追蹤狀態
    was_hands_apart: bool,
    last_clap_at: Instant,

    // 揮手追蹤狀態
    wave_anchor_x: Option<f32>,
    wave_last_dir: i8,
    wave_reversals: u8,
    wave_window_start: Instant,
    last_wave_at: Instant,

    // 雙手舉高追蹤狀態
    hands_up_since: Option<Instant>,
    last_hands_up_at: Instant,

    // 自訂姿勢追蹤狀態（索引對應 GestureSettings::custom_poses）
    pose_hold_since: Vec<Option<Instant>>,
    pose_last_fired: Vec<Instant>,
}

impl GestureRecognizer {
    /// 建立新的手勢辨識器
    pub fn new() -> Self {
        let past = Instant::now() - Duration::from_secs(10);
        Self {
            was_hands_apart: true,
            last_clap_at: past,
            wave_anchor_x: None,
            wave_last_dir: 0,
            wave_reversals: 0,
            wave_window_start: past,
            last_wave_at: past,
            hands_up_since: None,
            last_hands_up_at: past,
            pose_hold_since: Vec::new(),
            pose_last_fired: Vec::new(),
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

        // 1. 拍手偵測：雙手由分開 (>0.24m) 快速合攏 (<0.16m)
        let hand_dist = vec3_dist(skel.hand_left, skel.hand_right);
        if hand_dist > 0.24 {
            self.was_hands_apart = true;
        } else if hand_dist < 0.16
            && self.was_hands_apart
            && now.duration_since(self.last_clap_at) >= Duration::from_millis(1100)
        {
            self.was_hands_apart = false;
            self.last_clap_at = now;
            if settings.on_clap != GestureAction::None {
                fired.push(("拍手 (Clap)".to_string(), settings.on_clap));
            }
        }

        // 2. 右手揮手偵測：右手高於右肩，且 1.0 秒內水平來回擺動至少 2 次
        if skel.hand_right.y > skel.shoulder_right.y - 0.03 {
            if now.duration_since(self.wave_window_start) > Duration::from_millis(1000) {
                self.wave_window_start = now;
                self.wave_anchor_x = Some(skel.hand_right.x);
                self.wave_last_dir = 0;
                self.wave_reversals = 0;
            } else if let Some(anchor) = self.wave_anchor_x {
                let dx = skel.hand_right.x - anchor;
                if dx.abs() > 0.10 {
                    let dir = if dx > 0.0 { 1 } else { -1 };
                    if self.wave_last_dir != 0 && dir != self.wave_last_dir {
                        self.wave_reversals = self.wave_reversals.saturating_add(1);
                    }
                    self.wave_last_dir = dir;
                    self.wave_anchor_x = Some(skel.hand_right.x);

                    if self.wave_reversals >= 2
                        && now.duration_since(self.last_wave_at) >= Duration::from_millis(2000)
                    {
                        self.last_wave_at = now;
                        self.wave_reversals = 0;
                        if settings.on_wave_right != GestureAction::None {
                            fired.push(("右手揮手 (Wave)".to_string(), settings.on_wave_right));
                        }
                    }
                }
            }
        } else {
            self.wave_anchor_x = None;
            self.wave_reversals = 0;
        }

        // 3. 雙手舉高偵測：雙手同時高於頭頂持續 0.4 秒
        let both_up =
            skel.hand_left.y > skel.head.y + 0.05 && skel.hand_right.y > skel.head.y + 0.05;
        if both_up {
            let since = self.hands_up_since.get_or_insert(now);
            if now.duration_since(*since) >= Duration::from_millis(400)
                && now.duration_since(self.last_hands_up_at) >= Duration::from_millis(2500)
            {
                self.last_hands_up_at = now;
                self.hands_up_since = None;
                if settings.on_hands_up != GestureAction::None {
                    fired.push(("雙手舉高 (Hands Up)".to_string(), settings.on_hands_up));
                }
            }
        } else {
            self.hands_up_since = None;
        }

        // 4. 自訂靜態姿勢比對（餘弦相似度 >= 0.90 停留 0.35 秒）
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
                    if now.duration_since(*since) >= Duration::from_millis(350)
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
}

impl Default for GestureRecognizer {
    fn default() -> Self {
        Self::new()
    }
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

/// 640x480 畫面疊加粒子特效系統（於每次影像輸出最後階段繪製，所有通話參與者都能看到）
pub struct ParticleSystem {
    particles: Vec<Particle>,
    rng_seed: u64,
    last_tick: Instant,
}

impl ParticleSystem {
    /// 建立新的粒子系統
    pub fn new() -> Self {
        Self {
            particles: Vec::new(),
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

    /// 更新粒子物理座標並直接疊加繪製至 640x480 RGBA8 影格
    pub fn update_and_render(&mut self, rgba: &mut [u8]) {
        let now = Instant::now();
        let dt = now.duration_since(self.last_tick).as_secs_f32().clamp(0.001, 0.1);
        self.last_tick = now;

        if self.particles.is_empty() || rgba.len() != VCAM_WIDTH * VCAM_HEIGHT * 4 {
            return;
        }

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
                    // 藍底圓徽＋白色大拇指剪影
                    let dist = (u * u + v * v).sqrt();
                    if dist < 0.92 {
                        let fist = u > -0.35 && u < 0.38 && v > -0.1 && v < 0.45;
                        let thumb = u > -0.15 && u < 0.12 && v > -0.55 && v <= -0.05;
                        if fist || thumb {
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
        let mut frame = vec![20u8; VCAM_WIDTH * VCAM_HEIGHT * 4];
        ps.update_and_render(&mut frame);
        assert_eq!(frame.len(), VCAM_WIDTH * VCAM_HEIGHT * 4);
    }
}
