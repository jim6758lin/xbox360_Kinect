//! 即時影像處理與特效管線模組（Phase 4 + Phase 5：調校、遮罩、風格濾鏡與虛擬背景）
//!
//! 針對 640x480 RGBA8 影格提供高效能即時 CPU 處理，通用於 Xbox 360 Kinect 與
//! 所有一般攝影機來源，讓 GUI 預覽與虛擬鏡頭輸出維持「所見即所得」同步：
//! 1. 隱私遮罩模式（正常畫面 / 暫離圖卡 / 毛玻璃模糊 / 純黑遮罩）
//! 2. 虛擬背景去背（背景減除法＋邊緣羽化，支援景深虛化、內建漸層與自訂圖片）
//! 3. 輕量柔膚美肌（邊緣保留近似雙邊濾波）
//! 4. 即時色彩調校（亮度、對比、飽和度、色溫）
//! 5. 六大風格濾鏡（電影暖色、黑白、復古底片、像素風、手繪素描、賽博龐克）

use crate::video_bg::{VideoBackgroundPlayer, is_video_extension};
use kinect_vcam_ipc::{VCAM_HEIGHT, VCAM_WIDTH};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// 隱私與暫離遮罩模式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum PrivacyMode {
    #[default]
    Normal,
    AwayCard,
    Blur,
    Black,
}

/// Phase 5 趣味風格濾鏡種類
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum StyleFilter {
    #[default]
    None,
    CinematicWarm,
    Noir,
    Vintage,
    PixelArt,
    Sketch,
    Cyberpunk,
}

impl StyleFilter {
    /// 回傳所有濾鏡清單與顯示名稱
    pub fn all_with_labels() -> &'static [(StyleFilter, &'static str)] {
        &[
            (StyleFilter::None, "無濾鏡 (原色)"),
            (StyleFilter::CinematicWarm, "電影暖色調"),
            (StyleFilter::Noir, "高對比黑白"),
            (StyleFilter::Vintage, "復古底片"),
            (StyleFilter::PixelArt, "像素風"),
            (StyleFilter::Sketch, "手繪素描"),
            (StyleFilter::Cyberpunk, "賽博龐克"),
        ]
    }
}

/// 虛擬背景模式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum VirtualBgMode {
    #[default]
    Off,
    BokehBlur,
    StudioBlue,
    WarmStudy,
    CustomImage,
}

impl VirtualBgMode {
    /// 回傳虛擬背景選項清單與顯示名稱
    pub fn all_with_labels() -> &'static [(VirtualBgMode, &'static str)] {
        &[
            (VirtualBgMode::Off, "關閉"),
            (VirtualBgMode::BokehBlur, "背景虛化"),
            (VirtualBgMode::StudioBlue, "科技藍工作室"),
            (VirtualBgMode::WarmStudy, "暖色書房"),
            (VirtualBgMode::CustomImage, "自訂圖片 / MP4 影片"),
        ]
    }
}

/// 完整影像調校、風格濾鏡與虛擬背景參數（可序列化保存至 `kinect_presets.json`）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EffectSettings {
    /// 亮度偏移（-100 ~ +100）
    pub brightness: i32,
    /// 對比調整（-100 ~ +100）
    pub contrast: i32,
    /// 飽和度調整（-100 ~ +100）
    pub saturation: i32,
    /// 色溫偏移（-100 偏冷藍 ~ +100 偏暖黃）
    pub warmth: i32,
    /// 輕量柔膚美肌強度（0 ~ 100）
    pub skin_smooth: i32,
    /// 隱私遮罩模式
    pub privacy_mode: PrivacyMode,
    /// 風格濾鏡類型
    pub style_filter: StyleFilter,
    /// 風格濾鏡強度（0 ~ 100）
    pub filter_strength: i32,
    /// 虛擬背景模式
    pub virtual_bg: VirtualBgMode,
    /// 虛擬去背靈敏度／邊緣緊緻度（0 ~ 100，數值越大邊緣裁切越緊緻）
    pub bg_threshold: i32,
    /// 自訂背景圖片檔案路徑
    pub custom_bg_path: String,
    /// 是否優先使用 Xbox 360 Kinect 紅外線硬體深度＋玩家索引去背
    pub use_kinect_depth_bg: bool,
    /// Kinect 硬體深度去背的前景最大距離（公釐，800 ~ 3500 mm）
    pub kinect_depth_max_mm: u16,
    /// 一般 Webcam 模式是否啟用 ONNX AI 人像去背（免拍空白背景）
    #[serde(default = "default_true")]
    pub use_ai_bg: bool,
}

fn default_true() -> bool {
    true
}

impl Default for EffectSettings {
    fn default() -> Self {
        Self {
            brightness: 0,
            contrast: 0,
            saturation: 0,
            warmth: 0,
            skin_smooth: 0,
            privacy_mode: PrivacyMode::Normal,
            style_filter: StyleFilter::None,
            filter_strength: 100,
            virtual_bg: VirtualBgMode::Off,
            bg_threshold: 32,
            custom_bg_path: String::new(),
            use_kinect_depth_bg: true,
            kinect_depth_max_mm: 1800,
            use_ai_bg: true,
        }
    }
}

impl EffectSettings {
    /// 將色彩、美肌與濾鏡參數恢復為預設值（保留隱私與虛擬背景設定）
    pub fn reset_adjustments(&mut self) {
        self.brightness = 0;
        self.contrast = 0;
        self.saturation = 0;
        self.warmth = 0;
        self.skin_smooth = 0;
        self.style_filter = StyleFilter::None;
        self.filter_strength = 100;
    }

    /// 判斷目前是否完全未啟用任何特效（可走零額外開銷快速路徑）
    pub fn is_identity(&self) -> bool {
        self.privacy_mode == PrivacyMode::Normal
            && self.virtual_bg == VirtualBgMode::Off
            && self.brightness == 0
            && self.contrast == 0
            && self.saturation == 0
            && self.warmth == 0
            && self.skin_smooth == 0
            && (self.style_filter == StyleFilter::None || self.filter_strength == 0)
    }
}

/// 特效處理器工作區（預先配置暫存緩衝區，避免每幀重複記憶體配置）
pub struct EffectsProcessor {
    scratch: Vec<u8>,
    temp_row: Vec<u8>,
    captured_bg: Option<Vec<u8>>,
    depth_mask: Option<Vec<u8>>,
    mask_blur_tmp: Vec<u8>,
    custom_bg_rgba: Option<Vec<u8>>,
    video_bg: Option<VideoBackgroundPlayer>,
    studio_blue_bg: Vec<u8>,
    warm_study_bg: Vec<u8>,
}

impl EffectsProcessor {
    /// 建立新的特效處理器並預留 640x480 RGBA8 暫存空間與內建虛擬背景
    pub fn new() -> Self {
        let len = VCAM_WIDTH * VCAM_HEIGHT * 4;
        let mask_len = VCAM_WIDTH * VCAM_HEIGHT;
        Self {
            scratch: vec![0u8; len],
            temp_row: vec![0u8; len],
            captured_bg: None,
            depth_mask: None,
            mask_blur_tmp: vec![0u8; mask_len],
            custom_bg_rgba: None,
            video_bg: None,
            studio_blue_bg: generate_gradient_bg([14, 28, 56], [28, 86, 148], true),
            warm_study_bg: generate_gradient_bg([46, 32, 24], [116, 78, 48], false),
        }
    }

    /// 更新最新一幀前景去背遮罩（640x480，0=背景, 255=前景），先執行空間去噪再套用抗閃爍死區與時間平滑 (EMA)
    pub fn set_depth_mask(&mut self, mask: &[u8]) {
        let total = VCAM_WIDTH * VCAM_HEIGHT;
        if mask.len() != total {
            return;
        }

        // 1. 先對輸入遮罩做 5 點十字空間濾波至 mask_blur_tmp，消除 Kinect/AI 單點 0↔255 噪點
        let w = VCAM_WIDTH;
        let h = VCAM_HEIGHT;
        for y in 0..h {
            let row = y * w;
            let y_up = y.saturating_sub(1) * w;
            let y_dn = (y + 1).min(h - 1) * w;
            for x in 0..w {
                let xl = x.saturating_sub(1);
                let xr = (x + 1).min(w - 1);
                let c = mask[row + x] as u32;
                let sum = c * 2
                    + mask[y_up + x] as u32
                    + mask[y_dn + x] as u32
                    + mask[row + xl] as u32
                    + mask[row + xr] as u32;
                self.mask_blur_tmp[row + x] = (sum / 6) as u8;
            }
        }

        // 2. 套用時間穩定死區 (Deadzone) 與不對稱自適應 EMA：
        //    靜止邊緣凍結防閃爍；新前景快速進入（curr > prev 且幅度大）立即高比例跟上，避免快速揮手變半透明
        match self.depth_mask.as_mut() {
            Some(buf) => {
                for (prev, &curr) in buf.iter_mut().zip(self.mask_blur_tmp.iter()) {
                    let diff = (*prev as i32 - curr as i32).abs();
                    if diff < 18 {
                        // 死區內保持原值，徹底消除靜止邊緣閃爍
                        continue;
                    }
                    let alpha = if curr > *prev && diff > 110 {
                        0.96
                    } else if diff > 85 {
                        0.58
                    } else {
                        0.28
                    };
                    *prev = (*prev as f32 * (1.0 - alpha) + curr as f32 * alpha)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                }
            }
            None => self.depth_mask = Some(self.mask_blur_tmp.clone()),
        }
    }

    /// 清除 Kinect 硬體深度遮罩（切換為一般 Webcam 時呼叫）
    pub fn clear_depth_mask(&mut self) {
        self.depth_mask = None;
    }

    /// 擷取目前無人畫面作為虛擬去背的參考背景
    pub fn set_captured_background(&mut self, rgba: &[u8]) {
        if rgba.len() == VCAM_WIDTH * VCAM_HEIGHT * 4 {
            self.captured_bg = Some(rgba.to_vec());
        }
    }

    /// 清除已擷取的參考背景
    pub fn clear_captured_background(&mut self) {
        self.captured_bg = None;
    }

    /// 檢查是否已擷取參考背景
    pub fn has_captured_background(&self) -> bool {
        self.captured_bg.is_some()
    }

    /// 取得目前可用於替換真人的背景緩衝區（優先回傳啟用中的虛擬背景，否則回傳已擷取的空白參考背景）
    pub fn active_bg_rgba(&self, virtual_bg: VirtualBgMode) -> Option<&[u8]> {
        match virtual_bg {
            VirtualBgMode::StudioBlue => Some(&self.studio_blue_bg),
            VirtualBgMode::WarmStudy => Some(&self.warm_study_bg),
            VirtualBgMode::CustomImage => {
                Some(self.custom_bg_rgba.as_deref().unwrap_or(&self.studio_blue_bg))
            }
            VirtualBgMode::BokehBlur => Some(&self.temp_row),
            VirtualBgMode::Off => self.captured_bg.as_deref(),
        }
    }

    /// 載入並縮放自訂背景圖片（PNG/JPG/BMP）或動態循環影片（MP4/MOV/WMV/AVI）為 640x480 RGBA8
    pub fn load_custom_background(&mut self, path: &Path) -> Result<(), String> {
        if is_video_extension(path) {
            let mut first_frame = Vec::new();
            let player = VideoBackgroundPlayer::open(path, &mut first_frame)?;
            self.video_bg = Some(player);
            self.custom_bg_rgba = Some(first_frame);
            return Ok(());
        }

        self.video_bg = None;
        let img = image::open(path)
            .map_err(|e| format!("無法載入背景圖片 {}：{}", path.display(), e))?;
        let resized = img.resize_to_fill(
            VCAM_WIDTH as u32,
            VCAM_HEIGHT as u32,
            image::imageops::FilterType::Triangle,
        );
        self.custom_bg_rgba = Some(resized.to_rgba8().into_raw());
        Ok(())
    }

    /// 對 640x480 RGBA8 影格原地套用目前設定的遮罩、虛擬背景、美肌、調色與風格濾鏡
    pub fn process_in_place(
        &mut self,
        rgba: &mut [u8],
        settings: &EffectSettings,
        frame_index: u64,
    ) {
        if rgba.len() != VCAM_WIDTH * VCAM_HEIGHT * 4 {
            return;
        }

        // 1. 優先處理隱私遮罩模式
        match settings.privacy_mode {
            PrivacyMode::Black => {
                for px in rgba.chunks_exact_mut(4) {
                    px[0] = 0;
                    px[1] = 0;
                    px[2] = 0;
                    px[3] = 255;
                }
                return;
            }
            PrivacyMode::AwayCard => {
                render_away_card(frame_index, rgba);
                return;
            }
            PrivacyMode::Blur => {
                self.apply_heavy_blur(rgba);
                for px in rgba.chunks_exact_mut(4) {
                    px[0] = ((px[0] as u16 * 3) >> 2) as u8;
                    px[1] = ((px[1] as u16 * 3) >> 2) as u8;
                    px[2] = ((px[2] as u16 * 3) >> 2) as u8;
                }
                return;
            }
            PrivacyMode::Normal => {}
        }

        if settings.is_identity() {
            return;
        }

        // 2. 若啟用虛擬背景且已擷取空白背景，先執行去背與背景合成
        if settings.virtual_bg != VirtualBgMode::Off {
            self.apply_virtual_background(rgba, settings);
        }

        // 3. 若啟用柔膚美肌，進行低延遲邊緣保留平滑濾波
        if settings.skin_smooth > 0 {
            self.apply_skin_smoothing(rgba, settings.skin_smooth.clamp(0, 100) as f32 / 100.0);
        }

        // 4. 套用亮度、對比、飽和度與色溫調整
        if settings.brightness != 0
            || settings.contrast != 0
            || settings.saturation != 0
            || settings.warmth != 0
        {
            apply_color_grading(rgba, settings);
        }

        // 5. 套用 Phase 5 趣味風格濾鏡
        if settings.style_filter != StyleFilter::None && settings.filter_strength > 0 {
            let strength = settings.filter_strength.clamp(0, 100) as f32 / 100.0;
            self.apply_style_filter(rgba, settings.style_filter, strength);
        }
    }

    /// 虛擬背景合成（優先使用 Kinect 硬體深度遮罩或 AI 人像遮罩，否則退回空白參考背景減除法）
    fn apply_virtual_background(&mut self, rgba: &mut [u8], settings: &EffectSettings) {
        let use_depth =
            (settings.use_kinect_depth_bg || settings.use_ai_bg) && self.depth_mask.is_some();
        if !use_depth && self.captured_bg.is_none() {
            return;
        }

        // 準備目標背景緩衝區（寫入 self.temp_row 避免重複配置）
        match settings.virtual_bg {
            VirtualBgMode::Off => return,
            VirtualBgMode::BokehBlur => {
                self.box_blur_separable(rgba, 7);
                self.temp_row.copy_from_slice(&self.scratch);
            }
            VirtualBgMode::StudioBlue => {
                self.temp_row.copy_from_slice(&self.studio_blue_bg);
            }
            VirtualBgMode::WarmStudy => {
                self.temp_row.copy_from_slice(&self.warm_study_bg);
            }
            VirtualBgMode::CustomImage => {
                if let (Some(vbg), Some(custom)) =
                    (self.video_bg.as_mut(), self.custom_bg_rgba.as_mut())
                {
                    vbg.advance_if_due(custom);
                }
                if let Some(custom) = self.custom_bg_rgba.as_ref() {
                    self.temp_row.copy_from_slice(custom);
                } else {
                    self.temp_row.copy_from_slice(&self.studio_blue_bg);
                }
            }
        }

        if use_depth {
            let mask = self.depth_mask.as_ref().unwrap();
            let w = VCAM_WIDTH;
            let h = VCAM_HEIGHT;
            const R: usize = 3;

            // 若同時有「空白參考背景」，執行混合雙重校準（消除 AI 背景誤判 + 修補衣物破洞）
            let mut hybrid_mask_buf: Option<Vec<u8>> = None;
            if let Some(ref_bg) = self.captured_bg.as_ref() {
                // 估算背景區域（mask < 40）的平均亮度漂移，抵抗鏡頭自動曝光微調
                let mut sum_dr = 0i64;
                let mut sum_dg = 0i64;
                let mut sum_db = 0i64;
                let mut bg_cnt = 0i64;
                for i in (0..(w * h)).step_by(4) {
                    if mask[i] < 40 {
                        let p = i * 4;
                        sum_dr += rgba[p] as i64 - ref_bg[p] as i64;
                        sum_dg += rgba[p + 1] as i64 - ref_bg[p + 1] as i64;
                        sum_db += rgba[p + 2] as i64 - ref_bg[p + 2] as i64;
                        bg_cnt += 1;
                    }
                }
                let (bias_r, bias_g, bias_b) = if bg_cnt > 64 {
                    (
                        (sum_dr as f32 / bg_cnt as f32).clamp(-28.0, 28.0),
                        (sum_dg as f32 / bg_cnt as f32).clamp(-28.0, 28.0),
                        (sum_db as f32 / bg_cnt as f32).clamp(-28.0, 28.0),
                    )
                } else {
                    (0.0, 0.0, 0.0)
                };

                let thresh = (settings.bg_threshold.clamp(0, 100) as f32 * 0.45).max(12.0);
                let mut combined_vec = vec![0u8; w * h];
                for i in 0..(w * h) {
                    let p = i * 4;
                    let dr = (rgba[p] as f32 - (ref_bg[p] as f32 + bias_r)).abs();
                    let dg = (rgba[p + 1] as f32 - (ref_bg[p + 1] as f32 + bias_g)).abs();
                    let db = (rgba[p + 2] as f32 - (ref_bg[p + 2] as f32 + bias_b)).abs();
                    let dist = dr.max(dg).max(db) * 0.55 + ((dr + dg + db) * 0.3333) * 0.45;

                    let ai_p = mask[i] as f32 / 255.0;
                    let mut combined = ai_p;
                    // 若與空白背景幾乎一致且非高信心人物核心，抑制 AI 背景誤判（如椅背/牆壁）
                    if dist < thresh && ai_p < 0.88 {
                        let bg_conf = ((dist - thresh * 0.40) / (thresh * 0.60)).clamp(0.0, 1.0);
                        combined = ai_p * bg_conf;
                    } else if dist > thresh * 1.45 && ai_p > 0.16 {
                        // 人物輪廓附近與空白背景差異明顯時，適度補強前景避免破洞
                        let fg_boost = ((dist - thresh) / 26.0).clamp(0.0, 0.94);
                        combined = combined.max(fg_boost);
                    }
                    combined_vec[i] = (combined * 255.0).clamp(0.0, 255.0) as u8;
                }
                hybrid_mask_buf = Some(combined_vec);
            }
            let src_mask: &[u8] = hybrid_mask_buf.as_deref().unwrap_or(mask);

            // 1. 水平方向 7 像素平均模糊至 mask_blur_tmp
            for y in 0..h {
                let row = y * w;
                for x in 0..w {
                    let x0 = x.saturating_sub(R);
                    let x1 = (x + R).min(w - 1);
                    let mut sum = 0u32;
                    for xx in x0..=x1 {
                        sum += src_mask[row + xx] as u32;
                    }
                    self.mask_blur_tmp[row + x] = (sum / (x1 - x0 + 1) as u32) as u8;
                }
            }

            // 2. 垂直方向 7 像素平均模糊＋邊緣帶色度引導聯合雙邊濾波 (Joint Bilateral)＋去光暈混合
            let cutoff = 0.02 + (settings.bg_threshold.clamp(0, 100) as f32 / 100.0) * 0.38;
            let span = (0.94 - cutoff).max(0.25);

            for y in 0..h {
                let y0 = y.saturating_sub(R);
                let y1 = (y + R).min(h - 1);
                let cnt = (y1 - y0 + 1) as u32;
                let row = y * w;
                for x in 0..w {
                    let mut sum = 0u32;
                    for yy in y0..=y1 {
                        sum += self.mask_blur_tmp[yy * w + x] as u32;
                    }
                    let blurred = (sum / cnt) as f32 / 255.0;

                    // 僅針對人物輪廓過渡帶 (4%~96%) 執行色度引導邊緣對齊，讓髮絲與衣領貼合原圖輪廓
                    let refined = if blurred > 0.04 && blurred < 0.96 {
                        let cp = (row + x) * 4;
                        let cr = rgba[cp] as f32;
                        let cg = rgba[cp + 1] as f32;
                        let cb = rgba[cp + 2] as f32;
                        let mut w_sum = 0.0f32;
                        let mut m_sum = 0.0f32;
                        for dy in [-4i32, -2, 0, 2, 4] {
                            let sy = (y as i32 + dy).clamp(0, h as i32 - 1) as usize;
                            for dx in [-4i32, -2, 0, 2, 4] {
                                let sx = (x as i32 + dx).clamp(0, w as i32 - 1) as usize;
                                let sp = (sy * w + sx) * 4;
                                let dr = rgba[sp] as f32 - cr;
                                let dg = rgba[sp + 1] as f32 - cg;
                                let db = rgba[sp + 2] as f32 - cb;
                                let color_sq = dr * dr + dg * dg + db * db;
                                let weight = 1.0 / (1.0 + color_sq * 0.0012);
                                w_sum += weight;
                                m_sum += weight * (self.mask_blur_tmp[sy * w + sx] as f32 / 255.0);
                            }
                        }
                        if w_sum > 1e-4 { m_sum / w_sum } else { blurred }
                    } else {
                        blurred
                    };

                    let fg_alpha = ((refined - cutoff) / span).clamp(0.0, 1.0);
                    if fg_alpha < 0.99 {
                        let p = (row + x) * 4;
                        let bg_alpha = 1.0 - fg_alpha;
                        rgba[p] = (rgba[p] as f32 * fg_alpha + self.temp_row[p] as f32 * bg_alpha)
                            .clamp(0.0, 255.0) as u8;
                        rgba[p + 1] = (rgba[p + 1] as f32 * fg_alpha
                            + self.temp_row[p + 1] as f32 * bg_alpha)
                            .clamp(0.0, 255.0) as u8;
                        rgba[p + 2] = (rgba[p + 2] as f32 * fg_alpha
                            + self.temp_row[p + 2] as f32 * bg_alpha)
                            .clamp(0.0, 255.0) as u8;
                    }
                }
            }
            return;
        }

        let ref_bg = self.captured_bg.as_ref().unwrap();
        let thresh = settings.bg_threshold.clamp(0, 100) as f32;
        let feather = 18.0_f32;

        // 依據每個像素與參考背景的色差計算前景透明度（0.0=背景, 1.0=人物前景）
        for i in 0..(VCAM_WIDTH * VCAM_HEIGHT) {
            let p = i * 4;
            let dr = (rgba[p] as f32 - ref_bg[p] as f32).abs();
            let dg = (rgba[p + 1] as f32 - ref_bg[p + 1] as f32).abs();
            let db = (rgba[p + 2] as f32 - ref_bg[p + 2] as f32).abs();

            let max_d = dr.max(dg).max(db);
            let avg_d = (dr + dg + db) * 0.3333;
            let dist = max_d * 0.55 + avg_d * 0.45;

            let fg_alpha = ((dist - thresh) / feather).clamp(0.0, 1.0);
            if fg_alpha < 0.99 {
                let bg_alpha = 1.0 - fg_alpha;
                rgba[p] = (rgba[p] as f32 * fg_alpha + self.temp_row[p] as f32 * bg_alpha)
                    .clamp(0.0, 255.0) as u8;
                rgba[p + 1] = (rgba[p + 1] as f32 * fg_alpha
                    + self.temp_row[p + 1] as f32 * bg_alpha)
                    .clamp(0.0, 255.0) as u8;
                rgba[p + 2] = (rgba[p + 2] as f32 * fg_alpha
                    + self.temp_row[p + 2] as f32 * bg_alpha)
                    .clamp(0.0, 255.0) as u8;
            }
        }
    }

    /// 套用六種趣味風格濾鏡（支援強度混合）
    fn apply_style_filter(&mut self, rgba: &mut [u8], filter: StyleFilter, strength: f32) {
        match filter {
            StyleFilter::None => {}
            StyleFilter::CinematicWarm => {
                for y in 0..VCAM_HEIGHT {
                    let ny = (y as f32 / VCAM_HEIGHT as f32 - 0.5) * 2.0;
                    for x in 0..VCAM_WIDTH {
                        let nx = (x as f32 / VCAM_WIDTH as f32 - 0.5) * 2.0;
                        let vig = (1.0 - (nx * nx + ny * ny) * 0.22).clamp(0.55, 1.0);
                        let p = (y * VCAM_WIDTH + x) * 4;

                        let r0 = rgba[p] as f32;
                        let g0 = rgba[p + 1] as f32;
                        let b0 = rgba[p + 2] as f32;
                        let luma = (0.299 * r0 + 0.587 * g0 + 0.114 * b0) / 255.0;

                        // 高光偏琥珀暖金、暗部偏青藍，營造電影感
                        let r_t = ((r0 - 128.0) * 1.15 + 128.0 + 18.0 * luma) * vig;
                        let g_t = ((g0 - 128.0) * 1.10 + 128.0 + 4.0) * vig;
                        let b_t = ((b0 - 128.0) * 1.12 + 128.0 + 16.0 * (1.0 - luma) - 10.0) * vig;

                        blend_pixel(&mut rgba[p..p + 4], r_t, g_t, b_t, strength);
                    }
                }
            }
            StyleFilter::Noir => {
                for px in rgba.chunks_exact_mut(4) {
                    let luma = 0.299 * px[0] as f32 + 0.587 * px[1] as f32 + 0.114 * px[2] as f32;
                    let noir = ((luma - 128.0) * 1.38 + 128.0).clamp(0.0, 255.0);
                    blend_pixel(px, noir, noir, noir, strength);
                }
            }
            StyleFilter::Vintage => {
                for y in 0..VCAM_HEIGHT {
                    let ny = (y as f32 / VCAM_HEIGHT as f32 - 0.5) * 2.0;
                    for x in 0..VCAM_WIDTH {
                        let nx = (x as f32 / VCAM_WIDTH as f32 - 0.5) * 2.0;
                        let vig = (1.0 - (nx * nx + ny * ny) * 0.30).clamp(0.45, 1.0);
                        let p = (y * VCAM_WIDTH + x) * 4;
                        let r = rgba[p] as f32;
                        let g = rgba[p + 1] as f32;
                        let b = rgba[p + 2] as f32;

                        let sr = (0.393 * r + 0.769 * g + 0.189 * b) * vig;
                        let sg = (0.349 * r + 0.686 * g + 0.168 * b) * vig;
                        let sb = (0.272 * r + 0.534 * g + 0.131 * b) * vig;
                        blend_pixel(&mut rgba[p..p + 4], sr, sg, sb, strength);
                    }
                }
            }
            StyleFilter::PixelArt => {
                let block = (2.0 + strength * 10.0).round() as usize;
                let block = block.max(2);
                for by in (0..VCAM_HEIGHT).step_by(block) {
                    for bx in (0..VCAM_WIDTH).step_by(block) {
                        let sy = (by + block / 2).min(VCAM_HEIGHT - 1);
                        let sx = (bx + block / 2).min(VCAM_WIDTH - 1);
                        let sample_idx = (sy * VCAM_WIDTH + sx) * 4;
                        let r = rgba[sample_idx];
                        let g = rgba[sample_idx + 1];
                        let b = rgba[sample_idx + 2];

                        let y_end = (by + block).min(VCAM_HEIGHT);
                        let x_end = (bx + block).min(VCAM_WIDTH);
                        for y in by..y_end {
                            for x in bx..x_end {
                                let p = (y * VCAM_WIDTH + x) * 4;
                                rgba[p] = r;
                                rgba[p + 1] = g;
                                rgba[p + 2] = b;
                            }
                        }
                    }
                }
            }
            StyleFilter::Sketch => {
                // 使用水平/垂直 Sobel-like 梯度計算鉛筆線條（結果先存於 self.scratch）
                self.scratch.copy_from_slice(rgba);
                for y in 1..(VCAM_HEIGHT - 1) {
                    for x in 1..(VCAM_WIDTH - 1) {
                        let idx_l = (y * VCAM_WIDTH + (x - 1)) * 4;
                        let idx_r = (y * VCAM_WIDTH + (x + 1)) * 4;
                        let idx_u = ((y - 1) * VCAM_WIDTH + x) * 4;
                        let idx_d = ((y + 1) * VCAM_WIDTH + x) * 4;

                        let lum_l = self.scratch[idx_l] as i32
                            + self.scratch[idx_l + 1] as i32
                            + self.scratch[idx_l + 2] as i32;
                        let lum_r = self.scratch[idx_r] as i32
                            + self.scratch[idx_r + 1] as i32
                            + self.scratch[idx_r + 2] as i32;
                        let lum_u = self.scratch[idx_u] as i32
                            + self.scratch[idx_u + 1] as i32
                            + self.scratch[idx_u + 2] as i32;
                        let lum_d = self.scratch[idx_d] as i32
                            + self.scratch[idx_d + 1] as i32
                            + self.scratch[idx_d + 2] as i32;

                        let edge = ((lum_l - lum_r).abs() + (lum_u - lum_d).abs()) / 3;
                        let ink = (255 - (edge * 2).min(255)) as f32;
                        let p = (y * VCAM_WIDTH + x) * 4;
                        blend_pixel(&mut rgba[p..p + 4], ink, ink, ink, strength);
                    }
                }
            }
            StyleFilter::Cyberpunk => {
                for px in rgba.chunks_exact_mut(4) {
                    let luma = (0.299 * px[0] as f32 + 0.587 * px[1] as f32 + 0.114 * px[2] as f32)
                        / 255.0;
                    // 暗部映射至深紫青、高光映射至霓虹洋紅與電光青
                    let r_t = if luma > 0.45 {
                        180.0 + (luma - 0.45) * 140.0
                    } else {
                        24.0 + luma * 220.0
                    };
                    let g_t = 22.0 + (1.0 - (luma - 0.5).abs() * 2.0).max(0.0) * 145.0;
                    let b_t = 135.0 + luma * 120.0;
                    blend_pixel(px, r_t, g_t, b_t, strength);
                }
            }
        }
    }

    /// 輕量邊緣保留柔膚濾波：先產生 5x5 分離式平滑基底，再依色彩差異權重與原圖混合
    fn apply_skin_smoothing(&mut self, rgba: &mut [u8], strength: f32) {
        self.box_blur_separable(rgba, 2);

        let edge_threshold = 42.0_f32;
        for (dst, blurred) in rgba.chunks_exact_mut(4).zip(self.scratch.chunks_exact(4)) {
            let dr = (dst[0] as f32 - blurred[0] as f32).abs();
            let dg = (dst[1] as f32 - blurred[1] as f32).abs();
            let db = (dst[2] as f32 - blurred[2] as f32).abs();
            let diff = (dr + dg + db) * 0.3333;

            let preserve = (1.0 - diff / edge_threshold).clamp(0.0, 1.0);
            let mix = strength * preserve;
            if mix > 0.01 {
                let inv = 1.0 - mix;
                dst[0] = (dst[0] as f32 * inv + blurred[0] as f32 * mix).clamp(0.0, 255.0) as u8;
                dst[1] = (dst[1] as f32 * inv + blurred[1] as f32 * mix).clamp(0.0, 255.0) as u8;
                dst[2] = (dst[2] as f32 * inv + blurred[2] as f32 * mix).clamp(0.0, 255.0) as u8;
            }
        }
    }

    /// 毛玻璃遮罩：連續三趟大半徑分離式模糊，快速產生柔順散景效果
    fn apply_heavy_blur(&mut self, rgba: &mut [u8]) {
        for _ in 0..3 {
            self.box_blur_separable(rgba, 6);
            rgba.copy_from_slice(&self.scratch);
        }
    }

    /// 分離式方框模糊（結果寫入 `self.scratch`）
    fn box_blur_separable(&mut self, src: &[u8], radius: usize) {
        let w = VCAM_WIDTH;
        let h = VCAM_HEIGHT;
        let win = (radius * 2 + 1) as u32;

        for y in 0..h {
            let row_off = y * w * 4;
            let mut sum_r = 0u32;
            let mut sum_g = 0u32;
            let mut sum_b = 0u32;

            for dx in -(radius as isize)..=(radius as isize) {
                let x = dx.clamp(0, (w - 1) as isize) as usize;
                let idx = row_off + x * 4;
                sum_r += src[idx] as u32;
                sum_g += src[idx + 1] as u32;
                sum_b += src[idx + 2] as u32;
            }

            for x in 0..w {
                let out_idx = row_off + x * 4;
                self.temp_row[out_idx] = (sum_r / win) as u8;
                self.temp_row[out_idx + 1] = (sum_g / win) as u8;
                self.temp_row[out_idx + 2] = (sum_b / win) as u8;
                self.temp_row[out_idx + 3] = 255;

                let x_sub = x.saturating_sub(radius);
                let x_add = (x + radius + 1).min(w - 1);
                let i_sub = row_off + x_sub * 4;
                let i_add = row_off + x_add * 4;
                sum_r = sum_r + src[i_add] as u32 - src[i_sub] as u32;
                sum_g = sum_g + src[i_add + 1] as u32 - src[i_sub + 1] as u32;
                sum_b = sum_b + src[i_add + 2] as u32 - src[i_sub + 2] as u32;
            }
        }

        for x in 0..w {
            let mut sum_r = 0u32;
            let mut sum_g = 0u32;
            let mut sum_b = 0u32;

            for dy in -(radius as isize)..=(radius as isize) {
                let y = dy.clamp(0, (h - 1) as isize) as usize;
                let idx = (y * w + x) * 4;
                sum_r += self.temp_row[idx] as u32;
                sum_g += self.temp_row[idx + 1] as u32;
                sum_b += self.temp_row[idx + 2] as u32;
            }

            for y in 0..h {
                let out_idx = (y * w + x) * 4;
                self.scratch[out_idx] = (sum_r / win) as u8;
                self.scratch[out_idx + 1] = (sum_g / win) as u8;
                self.scratch[out_idx + 2] = (sum_b / win) as u8;
                self.scratch[out_idx + 3] = 255;

                let y_sub = y.saturating_sub(radius);
                let y_add = (y + radius + 1).min(h - 1);
                let i_sub = (y_sub * w + x) * 4;
                let i_add = (y_add * w + x) * 4;
                sum_r = sum_r + self.temp_row[i_add] as u32 - self.temp_row[i_sub] as u32;
                sum_g = sum_g + self.temp_row[i_add + 1] as u32 - self.temp_row[i_sub + 1] as u32;
                sum_b = sum_b + self.temp_row[i_add + 2] as u32 - self.temp_row[i_sub + 2] as u32;
            }
        }
    }
}

impl Default for EffectsProcessor {
    fn default() -> Self {
        Self::new()
    }
}

/// 依強度將目標 RGB 色彩混入原像素
#[inline]
fn blend_pixel(px: &mut [u8], r_t: f32, g_t: f32, b_t: f32, strength: f32) {
    let inv = 1.0 - strength;
    px[0] = (px[0] as f32 * inv + r_t.clamp(0.0, 255.0) * strength).clamp(0.0, 255.0) as u8;
    px[1] = (px[1] as f32 * inv + g_t.clamp(0.0, 255.0) * strength).clamp(0.0, 255.0) as u8;
    px[2] = (px[2] as f32 * inv + b_t.clamp(0.0, 255.0) * strength).clamp(0.0, 255.0) as u8;
    px[3] = 255;
}

/// 產生內建 640x480 漸層虛擬背景（可選是否加上科技感網格線）
fn generate_gradient_bg(top: [u8; 3], bottom: [u8; 3], grid: bool) -> Vec<u8> {
    let mut buf = vec![255u8; VCAM_WIDTH * VCAM_HEIGHT * 4];
    for y in 0..VCAM_HEIGHT {
        let t = y as f32 / (VCAM_HEIGHT - 1) as f32;
        let r = top[0] as f32 * (1.0 - t) + bottom[0] as f32 * t;
        let g = top[1] as f32 * (1.0 - t) + bottom[1] as f32 * t;
        let b = top[2] as f32 * (1.0 - t) + bottom[2] as f32 * t;
        for x in 0..VCAM_WIDTH {
            let idx = (y * VCAM_WIDTH + x) * 4;
            let boost = if grid && (x % 48 == 0 || y % 48 == 0) {
                12.0
            } else {
                0.0
            };
            buf[idx] = (r + boost).min(255.0) as u8;
            buf[idx + 1] = (g + boost).min(255.0) as u8;
            buf[idx + 2] = (b + boost * 1.4).min(255.0) as u8;
            buf[idx + 3] = 255;
        }
    }
    buf
}

/// 即時套用亮度、對比、飽和度與色溫偏移
fn apply_color_grading(rgba: &mut [u8], s: &EffectSettings) {
    let bright = s.brightness.clamp(-100, 100) as f32 * 1.1;
    let contrast_factor = 1.0 + (s.contrast.clamp(-100, 100) as f32 / 100.0) * 0.85;
    let sat_factor = 1.0 + (s.saturation.clamp(-100, 100) as f32 / 100.0);
    let warm = s.warmth.clamp(-100, 100) as f32 * 0.45;

    for px in rgba.chunks_exact_mut(4) {
        let mut r = px[0] as f32 + warm + bright;
        let mut g = px[1] as f32 + warm * 0.22 + bright;
        let mut b = px[2] as f32 - warm + bright;

        if s.contrast != 0 {
            r = (r - 128.0) * contrast_factor + 128.0;
            g = (g - 128.0) * contrast_factor + 128.0;
            b = (b - 128.0) * contrast_factor + 128.0;
        }

        if s.saturation != 0 {
            let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            r = luma + (r - luma) * sat_factor;
            g = luma + (g - luma) * sat_factor;
            b = luma + (b - luma) * sat_factor;
        }

        px[0] = r.clamp(0.0, 255.0) as u8;
        px[1] = g.clamp(0.0, 255.0) as u8;
        px[2] = b.clamp(0.0, 255.0) as u8;
        px[3] = 255;
    }
}

/// 產生科技感「暫離圖卡」畫面（含動態掃描條與清晰點陣文字 "AWAY / BE RIGHT BACK"）
fn render_away_card(frame_index: u64, out_rgba: &mut [u8]) {
    let bar_x = ((frame_index * 5) as usize) % VCAM_WIDTH;

    for y in 0..VCAM_HEIGHT {
        let bg_r = 15 + (y * 10 / VCAM_HEIGHT) as u8;
        let bg_g = 20 + (y * 16 / VCAM_HEIGHT) as u8;
        let bg_b = 32 + (y * 28 / VCAM_HEIGHT) as u8;

        for x in 0..VCAM_WIDTH {
            let idx = (y * VCAM_WIDTH + x) * 4;
            let in_box = x >= 110 && x <= 530 && y >= 150 && y <= 330;
            let on_border = in_box && (x <= 112 || x >= 528 || y <= 152 || y >= 328);

            if on_border {
                out_rgba[idx] = 56;
                out_rgba[idx + 1] = 189;
                out_rgba[idx + 2] = 248;
                out_rgba[idx + 3] = 255;
            } else if in_box {
                out_rgba[idx] = 22;
                out_rgba[idx + 1] = 27;
                out_rgba[idx + 2] = 38;
                out_rgba[idx + 3] = 255;
            } else if x.abs_diff(bar_x) < 4 {
                out_rgba[idx] = 35;
                out_rgba[idx + 1] = 115;
                out_rgba[idx + 2] = 165;
                out_rgba[idx + 3] = 255;
            } else {
                out_rgba[idx] = bg_r;
                out_rgba[idx + 1] = bg_g;
                out_rgba[idx + 2] = bg_b;
                out_rgba[idx + 3] = 255;
            }
        }
    }

    draw_bitmap_text(out_rgba, "AWAY", 244, 192, 6, [56, 189, 248]);
    draw_bitmap_text(out_rgba, "BE RIGHT BACK", 172, 266, 3, [226, 232, 240]);
}

/// 內建精簡 5x7 點陣字體繪製輔助函式（零外部依賴）
fn draw_bitmap_text(
    rgba: &mut [u8],
    text: &str,
    start_x: usize,
    start_y: usize,
    scale: usize,
    color: [u8; 3],
) {
    let mut cursor_x = start_x;
    for ch in text.chars() {
        let glyph = glyph_5x7(ch);
        for (row_idx, &bits) in glyph.iter().enumerate() {
            for col_idx in 0..5 {
                if (bits >> (4 - col_idx)) & 1 == 1 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = cursor_x + col_idx * scale + sx;
                            let py = start_y + row_idx * scale + sy;
                            if px < VCAM_WIDTH && py < VCAM_HEIGHT {
                                let idx = (py * VCAM_WIDTH + px) * 4;
                                rgba[idx] = color[0];
                                rgba[idx + 1] = color[1];
                                rgba[idx + 2] = color[2];
                                rgba[idx + 3] = 255;
                            }
                        }
                    }
                }
            }
        }
        cursor_x += 6 * scale;
    }
}

/// 回傳大寫英文字母的 5x7 點陣字模
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'G' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110],
        'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
        'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        _ => [0; 7],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 驗證預設參數、遮罩、六種風格濾鏡與虛擬背景去背皆可穩定執行不越界
    #[test]
    fn test_effects_pipeline() {
        let mut proc = EffectsProcessor::new();
        let mut frame = vec![120u8; VCAM_WIDTH * VCAM_HEIGHT * 4];
        let mut settings = EffectSettings::default();
        assert!(settings.is_identity());

        proc.process_in_place(&mut frame, &settings, 0);
        assert_eq!(frame[0], 120);

        // 測試背景去背與 Kinect 硬體深度遮罩去背
        proc.set_captured_background(&frame);
        assert!(proc.has_captured_background());
        settings.use_kinect_depth_bg = false;
        settings.virtual_bg = VirtualBgMode::StudioBlue;
        proc.process_in_place(&mut frame, &settings, 1);

        let depth_mask = vec![255u8; VCAM_WIDTH * VCAM_HEIGHT];
        proc.set_depth_mask(&depth_mask);
        settings.use_kinect_depth_bg = true;
        proc.process_in_place(&mut frame, &settings, 2);

        // 測試快速進場（0 -> 255 應於單幀內達到 >= 240，避免快速揮手變半透明）
        let mut fg_proc = EffectsProcessor::new();
        let bg_mask = vec![0u8; VCAM_WIDTH * VCAM_HEIGHT];
        fg_proc.set_depth_mask(&bg_mask);
        let hand_mask = vec![255u8; VCAM_WIDTH * VCAM_HEIGHT];
        fg_proc.set_depth_mask(&hand_mask);
        let center_idx = (VCAM_HEIGHT / 2) * VCAM_WIDTH + (VCAM_WIDTH / 2);
        assert!(fg_proc.depth_mask.as_ref().unwrap()[center_idx] >= 240);

        // 測試六種風格濾鏡
        settings.virtual_bg = VirtualBgMode::Off;
        for (filter, _) in StyleFilter::all_with_labels() {
            settings.style_filter = *filter;
            settings.filter_strength = 80;
            proc.process_in_place(&mut frame, &settings, 2);
            assert_eq!(frame.len(), VCAM_WIDTH * VCAM_HEIGHT * 4);
        }

        // 測試純黑遮罩
        settings.privacy_mode = PrivacyMode::Black;
        proc.process_in_place(&mut frame, &settings, 3);
        assert_eq!(&frame[0..4], &[0, 0, 0, 255]);
    }
}
