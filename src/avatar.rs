//! 虛擬角色引擎（Phase 10：輪廓材質變身、影分身殘影與動態 VTuber 頭套／自訂 PNG 頭像）
//!
//! 結合既有去背前景遮罩（`fg_mask`）、MoveNet／Kinect 骨架頭部座標與 21 點手部表情連動，
//! 提供：
//! 1. **輪廓材質變身**：駭客矩陣程式碼人、液態金屬 T-1000、星空銀河剪影人、8-bit 復古像素人、燃燒元素人
//! 2. **影分身之術**：在主人物左右兩側呈現延遲 0.2 秒／0.4 秒的半透明動態殘影分身
//! 3. **動態頭套／面具**：可愛貓咪、柴犬、未來機器人、墨鏡酷炫表情，以及使用者自訂 PNG 頭像上傳，
//!    並支援隨頭部移動產生彈性晃動，及依手勢（✌️/🤟/👍）即時切換愛心眼／墨鏡特效

use image::imageops::FilterType;
use kinect_vcam_ipc::{VCAM_HEIGHT, VCAM_WIDTH};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::Path;
use std::time::Instant;

/// 人物輪廓材質變身種類
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SilhouetteMaterial {
    #[default]
    Normal,
    MatrixCode,
    LiquidMetal,
    Galaxy,
    Pixel8Bit,
    FireElemental,
}

impl SilhouetteMaterial {
    /// 回傳所有輪廓變身材質與中文標籤
    pub fn all_with_labels() -> &'static [(SilhouetteMaterial, &'static str)] {
        &[
            (SilhouetteMaterial::Normal, "不變身（維持原貌）"),
            (SilhouetteMaterial::MatrixCode, "🟩 駭客矩陣程式碼人"),
            (SilhouetteMaterial::LiquidMetal, "🪙 液態金屬終結者 (T-1000)"),
            (SilhouetteMaterial::Galaxy, "🌌 星空銀河剪影人"),
            (SilhouetteMaterial::Pixel8Bit, "👾 8-bit 復古像素人"),
            (SilhouetteMaterial::FireElemental, "🔥 燃燒元素人"),
        ]
    }

    /// 取得材質中文名稱
    pub fn label(&self) -> &'static str {
        Self::all_with_labels()
            .iter()
            .find(|(m, _)| m == self)
            .map(|(_, l)| *l)
            .unwrap_or("不變身")
    }
}

/// 動態頭套／面具種類
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum HeadMaskKind {
    #[default]
    None,
    Cat,
    Shiba,
    Robot,
    EmojiCool,
    CustomPng,
}

impl HeadMaskKind {
    /// 回傳所有頭套選項與中文標籤
    pub fn all_with_labels() -> &'static [(HeadMaskKind, &'static str)] {
        &[
            (HeadMaskKind::None, "不替換頭部"),
            (HeadMaskKind::Cat, "🐱 可愛貓咪頭套"),
            (HeadMaskKind::Shiba, "🐶 柴犬頭套"),
            (HeadMaskKind::Robot, "🤖 未來機器人頭盔"),
            (HeadMaskKind::EmojiCool, "😎 墨鏡酷炫表情"),
            (HeadMaskKind::CustomPng, "🖼 自訂 PNG 頭像"),
        ]
    }

    /// 取得頭套中文名稱
    pub fn label(&self) -> &'static str {
        Self::all_with_labels()
            .iter()
            .find(|(k, _)| k == self)
            .map(|(_, l)| *l)
            .unwrap_or("不替換頭部")
    }
}

/// 虛擬角色設定（持久化保存於設定檔）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AvatarSettings {
    pub enabled: bool,
    pub silhouette_material: SilhouetteMaterial,
    pub head_mask: HeadMaskKind,
    pub custom_head_png: String,
    pub head_scale: f32,
    pub enable_clones: bool,
}

impl Default for AvatarSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            silhouette_material: SilhouetteMaterial::Normal,
            head_mask: HeadMaskKind::None,
            custom_head_png: String::new(),
            head_scale: 1.0,
            enable_clones: false,
        }
    }
}

/// 影分身歷史影格快照（降採樣或前景遮罩＋原圖）
struct CloneSnapshot {
    rgba: Vec<u8>,
    mask: Vec<u8>,
}

/// 虛擬角色即時渲染處理器
pub struct AvatarProcessor {
    custom_head_rgba: Option<Vec<u8>>,
    custom_head_w: usize,
    custom_head_h: usize,
    clone_history: VecDeque<CloneSnapshot>,
    smooth_head: Option<(f32, f32)>,
    smooth_shoulder_w: f32,
    prev_head_y: f32,
    ear_bob: f32,
    start_time: Instant,
    last_tick: Instant,
    src_copy: Vec<u8>,
}

impl AvatarProcessor {
    /// 建立新的虛擬角色處理器
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            custom_head_rgba: None,
            custom_head_w: 0,
            custom_head_h: 0,
            clone_history: VecDeque::with_capacity(14),
            smooth_head: None,
            smooth_shoulder_w: 140.0,
            prev_head_y: 180.0,
            ear_bob: 0.0,
            start_time: now,
            last_tick: now,
            src_copy: vec![0u8; VCAM_WIDTH * VCAM_HEIGHT * 4],
        }
    }

    /// 判斷目前設定是否需要前景去背遮罩（供背景執行緒決定是否執行 AI／深度分割）
    pub fn needs_fg_mask(settings: &AvatarSettings) -> bool {
        settings.enabled
            && (settings.silhouette_material != SilhouetteMaterial::Normal || settings.enable_clones)
    }

    /// 載入並縮放使用者自訂的頭像圖片（保留透明通道，限制最大邊長 180px 以確保即時效能）
    pub fn load_custom_head_png(&mut self, path: &Path) -> Result<(), String> {
        let img = image::open(path).map_err(|e| format!("無法讀取頭像圖片：{}", e))?;
        let resized = img.resize(180, 180, FilterType::Triangle).to_rgba8();
        self.custom_head_w = resized.width() as usize;
        self.custom_head_h = resized.height() as usize;
        self.custom_head_rgba = Some(resized.into_raw());
        Ok(())
    }

    /// 清除已載入的自訂頭像圖片
    pub fn clear_custom_head(&mut self) {
        self.custom_head_rgba = None;
        self.custom_head_w = 0;
        self.custom_head_h = 0;
    }

    /// 將虛擬角色效果套用至 640×480 RGBA8 影格
    pub fn apply_in_place(
        &mut self,
        rgba: &mut [u8],
        fg_mask: Option<&[u8]>,
        head_px: Option<(f32, f32)>,
        shoulder_width_px: f32,
        hand_gesture: Option<&str>,
        settings: &AvatarSettings,
    ) {
        if !settings.enabled || rgba.len() != VCAM_WIDTH * VCAM_HEIGHT * 4 {
            return;
        }

        let now = Instant::now();
        let dt = now
            .duration_since(self.last_tick)
            .as_secs_f32()
            .clamp(0.001, 0.1);
        self.last_tick = now;
        let elapsed = now.duration_since(self.start_time).as_secs_f32();

        // 1. 若有前景遮罩，先處理「輪廓材質變身」與「影分身之術」
        if let Some(mask) = fg_mask.filter(|m| m.len() == VCAM_WIDTH * VCAM_HEIGHT) {
            if settings.silhouette_material != SilhouetteMaterial::Normal {
                self.src_copy.copy_from_slice(rgba);
                apply_silhouette_material(
                    rgba,
                    &self.src_copy,
                    mask,
                    settings.silhouette_material,
                    elapsed,
                );
            }

            if settings.enable_clones {
                self.apply_shadow_clones(rgba, mask);
            } else if !self.clone_history.is_empty() {
                self.clone_history.clear();
            }
        }

        // 2. 若啟用「動態頭套／自訂 PNG 頭像」且偵測到頭部位置，平滑追蹤並疊加繪製
        if settings.head_mask != HeadMaskKind::None {
            if let Some(hp) = head_px {
                let prev = self.smooth_head.unwrap_or(hp);
                let sx = prev.0 * 0.45 + hp.0 * 0.55;
                let sy = prev.1 * 0.45 + hp.1 * 0.55;
                let vy = (sy - self.prev_head_y) / dt;
                self.prev_head_y = sy;
                self.smooth_head = Some((sx, sy));
                self.smooth_shoulder_w =
                    self.smooth_shoulder_w * 0.65 + shoulder_width_px.clamp(60.0, 340.0) * 0.35;

                // 簡易彈簧阻尼計算耳朵／天線慣性晃動
                let target_bob = (-vy * 0.018).clamp(-16.0, 16.0);
                self.ear_bob = self.ear_bob * 0.72 + target_bob * 0.28;
            }

            if let Some((hx, hy)) = self.smooth_head {
                let radius = (self.smooth_shoulder_w * 0.42 * settings.head_scale.clamp(0.6, 1.8))
                    .clamp(28.0, 135.0);
                let is_love = hand_gesture
                    .is_some_and(|g| g.contains("愛") || g.contains("剪刀手"));
                let is_cool = hand_gesture
                    .is_some_and(|g| g.contains("讚") || g.contains("搖滾") || g.contains("比 1"));

                match settings.head_mask {
                    HeadMaskKind::None => {}
                    HeadMaskKind::Cat => {
                        draw_animal_head(rgba, hx, hy, radius, self.ear_bob, true, is_love, is_cool);
                    }
                    HeadMaskKind::Shiba => {
                        draw_animal_head(
                            rgba,
                            hx,
                            hy,
                            radius,
                            self.ear_bob,
                            false,
                            is_love,
                            is_cool,
                        );
                    }
                    HeadMaskKind::Robot => {
                        draw_robot_head(rgba, hx, hy, radius, self.ear_bob, elapsed, is_love);
                    }
                    HeadMaskKind::EmojiCool => {
                        draw_emoji_cool_head(rgba, hx, hy, radius, is_love, is_cool);
                    }
                    HeadMaskKind::CustomPng => {
                        if let Some(sprite) = self.custom_head_rgba.as_deref() {
                            draw_custom_head_sprite(
                                rgba,
                                sprite,
                                self.custom_head_w,
                                self.custom_head_h,
                                hx,
                                hy,
                                radius * 2.35,
                            );
                        } else {
                            // 尚未匯入 PNG 時以墨鏡表情作為提示替代
                            draw_emoji_cool_head(rgba, hx, hy, radius, is_love, is_cool);
                        }
                    }
                }
            }
        }
    }

    /// 繪製左右兩側延遲半透明影分身（僅疊加於主人物遮罩外側，保留本體在最前方）
    fn apply_shadow_clones(&mut self, rgba: &mut [u8], cur_mask: &[u8]) {
        self.clone_history.push_back(CloneSnapshot {
            rgba: rgba.to_vec(),
            mask: cur_mask.to_vec(),
        });
        if self.clone_history.len() > 13 {
            self.clone_history.pop_front();
        }

        // 左分身（延遲約 6 幀，偏青色殘影）與右分身（延遲約 12 幀，偏紫羅蘭殘影）
        let clones: [(usize, i32, [f32; 3], f32); 2] = [
            (6, -86, [0.55, 0.95, 1.15], 0.52),
            (12, 86, [1.05, 0.65, 1.15], 0.44),
        ];

        for &(delay, offset_x, tint, strength) in &clones {
            if self.clone_history.len() <= delay {
                continue;
            }
            let snap = &self.clone_history[self.clone_history.len() - 1 - delay];
            for y in 0..VCAM_HEIGHT {
                let row = y * VCAM_WIDTH;
                for x in 0..VCAM_WIDTH {
                    // 主人物本體位置保持在最前方，不被分身蓋住
                    if cur_mask[row + x] >= 140 {
                        continue;
                    }
                    let sx = x as i32 - offset_x;
                    if sx < 0 || sx >= VCAM_WIDTH as i32 {
                        continue;
                    }
                    let s_idx = row + sx as usize;
                    let m = snap.mask[s_idx];
                    if m < 60 {
                        continue;
                    }
                    let a = (m as f32 / 255.0) * strength;
                    let p = (row + x) * 4;
                    let sp = s_idx * 4;
                    rgba[p] = (rgba[p] as f32 * (1.0 - a)
                        + (snap.rgba[sp] as f32 * tint[0]).min(255.0) * a)
                        as u8;
                    rgba[p + 1] = (rgba[p + 1] as f32 * (1.0 - a)
                        + (snap.rgba[sp + 1] as f32 * tint[1]).min(255.0) * a)
                        as u8;
                    rgba[p + 2] = (rgba[p + 2] as f32 * (1.0 - a)
                        + (snap.rgba[sp + 2] as f32 * tint[2]).min(255.0) * a)
                        as u8;
                }
            }
        }
    }
}

impl Default for AvatarProcessor {
    fn default() -> Self {
        Self::new()
    }
}

/// 依選擇的材質對前景人物遮罩內像素進行即時風格替換
fn apply_silhouette_material(
    rgba: &mut [u8],
    src: &[u8],
    mask: &[u8],
    material: SilhouetteMaterial,
    t: f32,
) {
    if material == SilhouetteMaterial::Pixel8Bit {
        // 8-bit 復古像素人：以 10×10 區塊進行低解析度馬賽克與色彩量化
        const BLOCK: usize = 10;
        for by in (0..VCAM_HEIGHT).step_by(BLOCK) {
            for bx in (0..VCAM_WIDTH).step_by(BLOCK) {
                let cx = (bx + BLOCK / 2).min(VCAM_WIDTH - 1);
                let cy = (by + BLOCK / 2).min(VCAM_HEIGHT - 1);
                let c_mask = mask[cy * VCAM_WIDTH + cx];
                if c_mask < 100 {
                    continue;
                }
                let cp = (cy * VCAM_WIDTH + cx) * 4;
                // 量化成復古色階
                let qr = ((src[cp] / 48) * 48).saturating_add(24);
                let qg = ((src[cp + 1] / 48) * 48).saturating_add(24);
                let qb = ((src[cp + 2] / 48) * 48).saturating_add(24);

                let y_end = (by + BLOCK).min(VCAM_HEIGHT);
                let x_end = (bx + BLOCK).min(VCAM_WIDTH);
                for y in by..y_end {
                    for x in bx..x_end {
                        let m = mask[y * VCAM_WIDTH + x];
                        if m < 40 {
                            continue;
                        }
                        let a = (m as f32 / 255.0).clamp(0.0, 1.0);
                        let p = (y * VCAM_WIDTH + x) * 4;
                        rgba[p] = (rgba[p] as f32 * (1.0 - a) + qr as f32 * a) as u8;
                        rgba[p + 1] = (rgba[p + 1] as f32 * (1.0 - a) + qg as f32 * a) as u8;
                        rgba[p + 2] = (rgba[p + 2] as f32 * (1.0 - a) + qb as f32 * a) as u8;
                    }
                }
            }
        }
        return;
    }

    for y in 0..VCAM_HEIGHT {
        let row = y * VCAM_WIDTH;
        for x in 0..VCAM_WIDTH {
            let m = mask[row + x];
            if m < 28 {
                continue;
            }
            let a = (m as f32 / 255.0).clamp(0.0, 1.0);
            let p = (row + x) * 4;
            let xf = x as f32;
            let yf = y as f32;

            let (nr, ng, nb) = match material {
                SilhouetteMaterial::Normal | SilhouetteMaterial::Pixel8Bit => continue,
                SilhouetteMaterial::MatrixCode => {
                    // 駭客任務綠色程式碼雨：每 8px 寬為一條垂直捲動字元欄
                    let col_id = x / 8;
                    let gx = x % 8;
                    let gy = ((y as f32 + t * (95.0 + ((col_id * 37) % 85) as f32)) as usize) % 14;
                    let cell_y = ((y as f32 + t * (95.0 + ((col_id * 37) % 85) as f32)) / 14.0)
                        as usize;
                    let hash = ((col_id.wrapping_mul(73856093))
                        ^ (cell_y.wrapping_mul(19349663)))
                        & 0xFF;
                    let stream_phase = ((y as f32 * 0.035 - t * 2.8 + (col_id as f32 * 0.7)).sin()
                        * 0.5
                        + 0.5)
                        .powf(1.6);
                    let glyph_on = (1..=6).contains(&gx)
                        && (2..=11).contains(&gy)
                        && ((hash >> ((gx + gy) % 7)) & 1 == 1);
                    if glyph_on && stream_phase > 0.25 {
                        let bright = stream_phase;
                        (
                            (45.0 * bright).min(220.0),
                            (110.0 + 145.0 * bright).min(255.0),
                            (65.0 + 95.0 * bright).min(220.0),
                        )
                    } else {
                        (4.0, 22.0 + 20.0 * stream_phase, 10.0)
                    }
                }
                SilhouetteMaterial::LiquidMetal => {
                    // 液態金屬終結者：計算亮度梯度模擬水銀鏡面高光與波紋反射
                    let xp = (x + 2).min(VCAM_WIDTH - 1);
                    let yp = (y + 2).min(VCAM_HEIGHT - 1);
                    let px_r = (row + xp) * 4;
                    let px_d = (yp * VCAM_WIDTH + x) * 4;
                    let l0 = src[p] as f32 * 0.3 + src[p + 1] as f32 * 0.59 + src[p + 2] as f32 * 0.11;
                    let lx = src[px_r] as f32 * 0.3
                        + src[px_r + 1] as f32 * 0.59
                        + src[px_r + 2] as f32 * 0.11;
                    let ly = src[px_d] as f32 * 0.3
                        + src[px_d + 1] as f32 * 0.59
                        + src[px_d + 2] as f32 * 0.11;
                    let ripple = (xf * 0.05 + yf * 0.04 - t * 3.2).sin() * 14.0;
                    let spec = ((lx - l0) * 1.9 + (ly - l0) * 1.5 + l0 * 0.65 + ripple + 65.0)
                        .clamp(28.0, 255.0);
                    let chrome_hi = if spec > 205.0 { 255.0 } else { spec };
                    (chrome_hi * 0.92, chrome_hi * 0.96, (chrome_hi * 1.06).min(255.0))
                }
                SilhouetteMaterial::Galaxy => {
                    // 星空銀河剪影：流動紫藍星雲 + 閃爍星點
                    let w1 = (xf * 0.022 + t * 0.9).sin() * (yf * 0.024 - t * 0.7).cos();
                    let w2 = ((xf + yf) * 0.018 + t * 1.2).sin();
                    let neb = ((w1 * 0.5 + w2 * 0.5) * 0.5 + 0.5).clamp(0.0, 1.0);
                    let star_hash =
                        ((x.wrapping_mul(374761393)) ^ (y.wrapping_mul(668265263))) & 0x3FF;
                    if star_hash < 3 {
                        let twinkle = ((t * 5.0 + star_hash as f32).sin() * 0.5 + 0.5).max(0.4);
                        (245.0 * twinkle, 245.0 * twinkle, 255.0)
                    } else {
                        (
                            22.0 + neb * 145.0,
                            12.0 + (1.0 - neb) * 65.0 + neb * 40.0,
                            58.0 + neb * 175.0,
                        )
                    }
                }
                SilhouetteMaterial::FireElemental => {
                    // 燃燒元素人：本體直接化作流淌熾熱熔岩電漿
                    let w1 = (xf * 0.07 + yf * 0.05 + t * 9.0).sin() * 0.5 + 0.5;
                    let w2 = (xf * 0.14 - yf * 0.09 + t * 12.0).cos() * 0.5 + 0.5;
                    let heat = (0.35 + 0.65 * w1 * w2).clamp(0.0, 1.0);
                    (
                        255.0,
                        (55.0 + heat * 195.0).min(255.0),
                        (heat * 130.0).min(255.0),
                    )
                }
            };

            rgba[p] = (rgba[p] as f32 * (1.0 - a) + nr * a) as u8;
            rgba[p + 1] = (rgba[p + 1] as f32 * (1.0 - a) + ng * a) as u8;
            rgba[p + 2] = (rgba[p + 2] as f32 * (1.0 - a) + nb * a) as u8;
        }
    }
}

/// 在畫面上繪製填滿圓形（含抗鋸齒邊緣）
fn draw_filled_circle(rgba: &mut [u8], cx: f32, cy: f32, r: f32, color: [u8; 3], alpha: f32) {
    let min_x = (cx - r - 1.5).floor().max(0.0) as usize;
    let max_x = (cx + r + 1.5).ceil().min((VCAM_WIDTH - 1) as f32) as usize;
    let min_y = (cy - r - 1.5).floor().max(0.0) as usize;
    let max_y = (cy + r + 1.5).ceil().min((VCAM_HEIGHT - 1) as f32) as usize;

    for py in min_y..=max_y {
        for px in min_x..=max_x {
            let d = ((px as f32 - cx).powi(2) + (py as f32 - cy).powi(2)).sqrt();
            if d <= r + 1.0 {
                let aa = ((r + 1.0 - d).clamp(0.0, 1.0)) * alpha;
                let p = (py * VCAM_WIDTH + px) * 4;
                rgba[p] = (rgba[p] as f32 * (1.0 - aa) + color[0] as f32 * aa) as u8;
                rgba[p + 1] = (rgba[p + 1] as f32 * (1.0 - aa) + color[1] as f32 * aa) as u8;
                rgba[p + 2] = (rgba[p + 2] as f32 * (1.0 - aa) + color[2] as f32 * aa) as u8;
            }
        }
    }
}

/// 繪製實心三角形（供動物耳朵使用）
fn draw_filled_triangle(
    rgba: &mut [u8],
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    color: [u8; 3],
) {
    let min_x = p0.0.min(p1.0).min(p2.0).floor().max(0.0) as usize;
    let max_x = p0.0.max(p1.0).max(p2.0).ceil().min((VCAM_WIDTH - 1) as f32) as usize;
    let min_y = p0.1.min(p1.1).min(p2.1).floor().max(0.0) as usize;
    let max_y = p0.1.max(p1.1).max(p2.1).ceil().min((VCAM_HEIGHT - 1) as f32) as usize;

    let edge = |a: (f32, f32), b: (f32, f32), c: (f32, f32)| -> f32 {
        (c.0 - a.0) * (b.1 - a.1) - (c.1 - a.1) * (b.0 - a.0)
    };
    let area = edge(p0, p1, p2);
    if area.abs() < 1e-3 {
        return;
    }

    for py in min_y..=max_y {
        for px in min_x..=max_x {
            let pt = (px as f32 + 0.5, py as f32 + 0.5);
            let w0 = edge(p1, p2, pt) / area;
            let w1 = edge(p2, p0, pt) / area;
            let w2 = edge(p0, p1, pt) / area;
            if w0 >= 0.0 && w1 >= 0.0 && w2 >= 0.0 {
                let p = (py * VCAM_WIDTH + px) * 4;
                rgba[p] = color[0];
                rgba[p + 1] = color[1];
                rgba[p + 2] = color[2];
            }
        }
    }
}

/// 繪製可愛貓咪／柴犬動態頭套（含彈性晃動耳朵與手勢連動表情）
#[allow(clippy::too_many_arguments)]
fn draw_animal_head(
    rgba: &mut [u8],
    cx: f32,
    cy: f32,
    r: f32,
    ear_bob: f32,
    is_cat: bool,
    is_love: bool,
    is_cool: bool,
) {
    let (fur_outer, fur_inner, ear_inner) = if is_cat {
        ([248, 250, 252], [226, 232, 240], [251, 168, 188])
    } else {
        ([234, 165, 72], [254, 243, 214], [244, 154, 148])
    };

    // 左右耳朵（會隨頭部垂直移動產生彈性晃動）
    for side in [-1.0_f32, 1.0_f32] {
        let tip = (cx + side * r * 0.72, cy - r * 1.28 + ear_bob);
        let b1 = (cx + side * r * 0.22, cy - r * 0.65);
        let b2 = (cx + side * r * 0.88, cy - r * 0.35);
        draw_filled_triangle(rgba, tip, b1, b2, fur_outer);
        let itip = (cx + side * r * 0.68, cy - r * 1.10 + ear_bob);
        let ib1 = (cx + side * r * 0.34, cy - r * 0.66);
        let ib2 = (cx + side * r * 0.78, cy - r * 0.44);
        draw_filled_triangle(rgba, itip, ib1, ib2, ear_inner);
    }

    // 頭部主圓與臉頰內圈
    draw_filled_circle(rgba, cx, cy, r * 1.04, [45, 45, 55], 0.95);
    draw_filled_circle(rgba, cx, cy, r, fur_outer, 1.0);
    if !is_cat {
        draw_filled_circle(rgba, cx, cy + r * 0.22, r * 0.68, fur_inner, 0.92);
    }

    // 眼睛（手勢連動：愛心眼／墨鏡／一般閃亮大眼）
    if is_cool {
        draw_sunglasses(rgba, cx, cy - r * 0.12, r);
    } else if is_love {
        for side in [-1.0_f32, 1.0_f32] {
            draw_filled_circle(
                rgba,
                cx + side * r * 0.36,
                cy - r * 0.12,
                r * 0.17,
                [244, 63, 94],
                1.0,
            );
            draw_filled_circle(
                rgba,
                cx + side * r * 0.36 - r * 0.05,
                cy - r * 0.17,
                r * 0.05,
                [255, 228, 235],
                1.0,
            );
        }
    } else {
        for side in [-1.0_f32, 1.0_f32] {
            draw_filled_circle(
                rgba,
                cx + side * r * 0.36,
                cy - r * 0.12,
                r * 0.13,
                [24, 24, 32],
                1.0,
            );
            draw_filled_circle(
                rgba,
                cx + side * r * 0.36 - r * 0.04,
                cy - r * 0.16,
                r * 0.045,
                [255, 255, 255],
                1.0,
            );
        }
    }

    // 腮紅與小鼻子
    for side in [-1.0_f32, 1.0_f32] {
        draw_filled_circle(
            rgba,
            cx + side * r * 0.56,
            cy + r * 0.12,
            r * 0.14,
            [251, 113, 133],
            0.55,
        );
    }
    draw_filled_circle(rgba, cx, cy + r * 0.10, r * 0.10, [40, 32, 36], 1.0);
}

/// 繪製未來機器人頭盔（含發光天線與掃描電子眼）
fn draw_robot_head(
    rgba: &mut [u8],
    cx: f32,
    cy: f32,
    r: f32,
    ear_bob: f32,
    t: f32,
    is_love: bool,
) {
    // 頭頂天線球
    draw_filled_circle(
        rgba,
        cx,
        cy - r * 1.25 + ear_bob,
        r * 0.14,
        [56, 189, 248],
        1.0,
    );
    draw_filled_circle(rgba, cx, cy, r * 1.04, [30, 41, 59], 1.0);
    draw_filled_circle(rgba, cx, cy, r * 0.96, [100, 116, 139], 1.0);

    // 黑色護目鏡面罩
    let min_x = (cx - r * 0.72).max(0.0) as usize;
    let max_x = (cx + r * 0.72).min((VCAM_WIDTH - 1) as f32) as usize;
    let min_y = (cy - r * 0.32).max(0.0) as usize;
    let max_y = (cy + r * 0.12).min((VCAM_HEIGHT - 1) as f32) as usize;
    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let p = (y * VCAM_WIDTH + x) * 4;
            rgba[p] = 15;
            rgba[p + 1] = 23;
            rgba[p + 2] = 42;
        }
    }

    let eye_col = if is_love {
        [244, 63, 94]
    } else {
        let pulse = (t * 4.0).sin() * 0.5 + 0.5;
        [34, (190.0 + 60.0 * pulse) as u8, 255]
    };
    for side in [-1.0_f32, 1.0_f32] {
        draw_filled_circle(rgba, cx + side * r * 0.34, cy - r * 0.10, r * 0.14, eye_col, 1.0);
    }
}

/// 繪製經典墨鏡酷炫黃臉表情頭套
fn draw_emoji_cool_head(
    rgba: &mut [u8],
    cx: f32,
    cy: f32,
    r: f32,
    is_love: bool,
    _is_cool: bool,
) {
    draw_filled_circle(rgba, cx, cy, r * 1.03, [202, 138, 4], 1.0);
    draw_filled_circle(rgba, cx, cy, r, [250, 204, 21], 1.0);
    if is_love {
        for side in [-1.0_f32, 1.0_f32] {
            draw_filled_circle(
                rgba,
                cx + side * r * 0.34,
                cy - r * 0.14,
                r * 0.17,
                [244, 63, 94],
                1.0,
            );
        }
    } else {
        draw_sunglasses(rgba, cx, cy - r * 0.14, r);
    }
    // 微笑弧線
    for i in -12..=12 {
        let frac = i as f32 / 12.0;
        let sx = cx + frac * r * 0.42;
        let sy = cy + r * 0.34 + (1.0 - frac * frac) * r * 0.14;
        draw_filled_circle(rgba, sx, sy, (r * 0.055).max(2.0), [85, 45, 10], 1.0);
    }
}

/// 繪製帥氣黑色雙鏡片墨鏡
fn draw_sunglasses(rgba: &mut [u8], cx: f32, cy: f32, r: f32) {
    let lens_w = r * 0.34;
    let lens_h = r * 0.22;
    for side in [-1.0_f32, 1.0_f32] {
        let lx = cx + side * r * 0.36;
        let x0 = (lx - lens_w).max(0.0) as usize;
        let x1 = (lx + lens_w).min((VCAM_WIDTH - 1) as f32) as usize;
        let y0 = (cy - lens_h * 0.6).max(0.0) as usize;
        let y1 = (cy + lens_h).min((VCAM_HEIGHT - 1) as f32) as usize;
        for y in y0..=y1 {
            for x in x0..=x1 {
                let p = (y * VCAM_WIDTH + x) * 4;
                rgba[p] = 18;
                rgba[p + 1] = 20;
                rgba[p + 2] = 28;
            }
        }
    }
    // 中間鼻樑架
    let bx0 = (cx - r * 0.14).max(0.0) as usize;
    let bx1 = (cx + r * 0.14).min((VCAM_WIDTH - 1) as f32) as usize;
    let by0 = (cy - lens_h * 0.4).max(0.0) as usize;
    let by1 = (cy - lens_h * 0.1).min((VCAM_HEIGHT - 1) as f32) as usize;
    for y in by0..=by1 {
        for x in bx0..=bx1 {
            let p = (y * VCAM_WIDTH + x) * 4;
            rgba[p] = 18;
            rgba[p + 1] = 20;
            rgba[p + 2] = 28;
        }
    }
}

/// 繪製使用者自訂上傳的 PNG 透明頭像（依頭部尺寸等比例縮放並 Alpha 混合）
fn draw_custom_head_sprite(
    rgba: &mut [u8],
    sprite: &[u8],
    sw: usize,
    sh: usize,
    cx: f32,
    cy: f32,
    target_size: f32,
) {
    if sw == 0 || sh == 0 || sprite.len() != sw * sh * 4 {
        return;
    }
    let aspect = sw as f32 / sh as f32;
    let (draw_w, draw_h) = if aspect >= 1.0 {
        (target_size, target_size / aspect)
    } else {
        (target_size * aspect, target_size)
    };
    let x0 = (cx - draw_w * 0.5).round() as i32;
    let y0 = (cy - draw_h * 0.5).round() as i32;
    let x1 = (cx + draw_w * 0.5).round() as i32;
    let y1 = (cy + draw_h * 0.5).round() as i32;

    for py in y0.max(0)..y1.min(VCAM_HEIGHT as i32) {
        let v = ((py - y0) as f32 / draw_h).clamp(0.0, 0.999);
        let sy = (v * sh as f32) as usize;
        for px in x0.max(0)..x1.min(VCAM_WIDTH as i32) {
            let u = ((px - x0) as f32 / draw_w).clamp(0.0, 0.999);
            let sx = (u * sw as f32) as usize;
            let sp = (sy * sw + sx) * 4;
            let a = sprite[sp + 3] as f32 / 255.0;
            if a <= 0.02 {
                continue;
            }
            let p = (py as usize * VCAM_WIDTH + px as usize) * 4;
            rgba[p] = (rgba[p] as f32 * (1.0 - a) + sprite[sp] as f32 * a) as u8;
            rgba[p + 1] = (rgba[p + 1] as f32 * (1.0 - a) + sprite[sp + 1] as f32 * a) as u8;
            rgba[p + 2] = (rgba[p + 2] as f32 * (1.0 - a) + sprite[sp + 2] as f32 * a) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 驗證各種輪廓材質變身、影分身與動態頭套渲染管線不會溢位或崩潰
    #[test]
    fn test_avatar_silhouette_and_head_masks() {
        let mut proc = AvatarProcessor::new();
        let mut frame = vec![90u8; VCAM_WIDTH * VCAM_HEIGHT * 4];
        let mut mask = vec![0u8; VCAM_WIDTH * VCAM_HEIGHT];
        for y in 120..420 {
            for x in 220..420 {
                mask[y * VCAM_WIDTH + x] = 255;
            }
        }

        for &(mat, _) in SilhouetteMaterial::all_with_labels() {
            let settings = AvatarSettings {
                enabled: true,
                silhouette_material: mat,
                head_mask: HeadMaskKind::Cat,
                custom_head_png: String::new(),
                head_scale: 1.0,
                enable_clones: true,
            };
            proc.apply_in_place(
                &mut frame,
                Some(&mask),
                Some((320.0, 150.0)),
                150.0,
                Some("✌️ 剪刀手"),
                &settings,
            );
        }
        assert_eq!(frame.len(), VCAM_WIDTH * VCAM_HEIGHT * 4);
    }
}
