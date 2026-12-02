//! 即時影像處理與特效管線模組（Phase 4：會議實用調校與隱私遮罩）
//!
//! 針對 640x480 RGBA8 影格提供高效能即時 CPU 處理，讓 GUI 預覽與虛擬鏡頭輸出
//! 維持「所見即所得」同步：
//! 1. 隱私遮罩模式（正常畫面 / 暫離圖卡 / 毛玻璃模糊 / 純黑遮罩）
//! 2. 輕量柔膚美肌（邊緣保留近似雙邊濾波）
//! 3. 色彩調校（亮度、對比、飽和度、色溫暖冷偏移）

use kinect_vcam_ipc::{VCAM_HEIGHT, VCAM_WIDTH};
use serde::{Deserialize, Serialize};

/// 隱私與暫離遮罩模式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum PrivacyMode {
    #[default]
    Normal,
    AwayCard,
    Blur,
    Black,
}

/// Phase 4 影像調校與遮罩參數（可序列化保存至 `kinect_presets.json`）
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
        }
    }
}

impl EffectSettings {
    /// 將色彩與美肌參數恢復為預設值（保留隱私模式不變）
    pub fn reset_adjustments(&mut self) {
        self.brightness = 0;
        self.contrast = 0;
        self.saturation = 0;
        self.warmth = 0;
        self.skin_smooth = 0;
    }

    /// 判斷目前是否完全未啟用任何調校或遮罩（可走零額外開銷快速路徑）
    pub fn is_identity(&self) -> bool {
        self.privacy_mode == PrivacyMode::Normal
            && self.brightness == 0
            && self.contrast == 0
            && self.saturation == 0
            && self.warmth == 0
            && self.skin_smooth == 0
    }
}

/// 特效處理器工作區（預先配置暫存緩衝區，避免每幀重複記憶體配置）
pub struct EffectsProcessor {
    scratch: Vec<u8>,
    temp_row: Vec<u8>,
}

impl EffectsProcessor {
    /// 建立新的特效處理器並預留 640x480 RGBA8 暫存空間
    pub fn new() -> Self {
        let len = VCAM_WIDTH * VCAM_HEIGHT * 4;
        Self {
            scratch: vec![0u8; len],
            temp_row: vec![0u8; len],
        }
    }

    /// 對 640x480 RGBA8 影格原地套用目前設定的調色、美肌與隱私遮罩特效
    pub fn process_in_place(
        &mut self,
        rgba: &mut [u8],
        settings: &EffectSettings,
        frame_index: u64,
    ) {
        if rgba.len() != VCAM_WIDTH * VCAM_HEIGHT * 4 {
            return;
        }

        match settings.privacy_mode {
            PrivacyMode::Black => {
                // 純黑隱私畫面（保留 Alpha = 255）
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
                // 全畫面多趟降採樣／方框模糊，營造毛玻璃效果並略微壓暗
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

        // 1. 若啟用柔膚美肌，先進行低延遲邊緣保留平滑濾波
        if settings.skin_smooth > 0 {
            self.apply_skin_smoothing(rgba, settings.skin_smooth.clamp(0, 100) as f32 / 100.0);
        }

        // 2. 套用亮度、對比、飽和度與色溫調整
        if settings.brightness != 0
            || settings.contrast != 0
            || settings.saturation != 0
            || settings.warmth != 0
        {
            apply_color_grading(rgba, settings);
        }
    }

    /// 輕量邊緣保留柔膚濾波：先產生 5x5 分離式平滑基底，再依色彩差異權重與原圖混合
    fn apply_skin_smoothing(&mut self, rgba: &mut [u8], strength: f32) {
        self.box_blur_separable(rgba, 2);

        // 邊緣保護門檻：色彩差異小於門檻的平滑區域柔化，邊緣（五官／髮絲）保留原圖銳利度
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

        // 水平方向模糊 -> self.temp_row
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

        // 垂直方向模糊 -> self.scratch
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

/// 即時套用亮度、對比、飽和度與色溫偏移
fn apply_color_grading(rgba: &mut [u8], s: &EffectSettings) {
    let bright = s.brightness.clamp(-100, 100) as f32 * 1.1;
    let contrast_factor = 1.0 + (s.contrast.clamp(-100, 100) as f32 / 100.0) * 0.85;
    let sat_factor = 1.0 + (s.saturation.clamp(-100, 100) as f32 / 100.0);
    let warm = s.warmth.clamp(-100, 100) as f32 * 0.45;

    for px in rgba.chunks_exact_mut(4) {
        // 色溫調整（暖色加紅微加綠減藍；冷色相反）
        let mut r = px[0] as f32 + warm + bright;
        let mut g = px[1] as f32 + warm * 0.22 + bright;
        let mut b = px[2] as f32 - warm + bright;

        // 對比調整（以 128 中灰為支點）
        if s.contrast != 0 {
            r = (r - 128.0) * contrast_factor + 128.0;
            g = (g - 128.0) * contrast_factor + 128.0;
            b = (b - 128.0) * contrast_factor + 128.0;
        }

        // 飽和度調整（以 Rec.709 亮度為基準）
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

    // 繪製置中大標題與副標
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

    /// 驗證預設參數不更動影像，且純黑／暫離／調色／美肌都能穩定執行不越界
    #[test]
    fn test_effects_pipeline() {
        let mut proc = EffectsProcessor::new();
        let mut frame = vec![120u8; VCAM_WIDTH * VCAM_HEIGHT * 4];
        let mut settings = EffectSettings::default();
        assert!(settings.is_identity());

        proc.process_in_place(&mut frame, &settings, 0);
        assert_eq!(frame[0], 120);

        settings.brightness = 20;
        settings.contrast = 15;
        settings.saturation = 10;
        settings.warmth = 25;
        settings.skin_smooth = 60;
        proc.process_in_place(&mut frame, &settings, 1);
        assert_eq!(frame[3], 255);

        settings.privacy_mode = PrivacyMode::AwayCard;
        proc.process_in_place(&mut frame, &settings, 5);
        assert_eq!(frame.len(), VCAM_WIDTH * VCAM_HEIGHT * 4);

        settings.privacy_mode = PrivacyMode::Blur;
        proc.process_in_place(&mut frame, &settings, 6);
        assert_eq!(frame.len(), VCAM_WIDTH * VCAM_HEIGHT * 4);

        settings.privacy_mode = PrivacyMode::Black;
        proc.process_in_place(&mut frame, &settings, 7);
        assert_eq!(&frame[0..4], &[0, 0, 0, 255]);
    }
}
