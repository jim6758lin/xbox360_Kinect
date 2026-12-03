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

/// 全身虛擬角色替身風格（路線二：抹除真人本體，改由全身虛擬角色同步演出）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum FullBodyAvatarKind {
    #[default]
    None,
    NeonCyber,
    ChibiDoll,
    VoxelBlock,
    Model3D,
}

impl FullBodyAvatarKind {
    /// 回傳所有全身虛擬角色選項與中文標籤
    pub fn all_with_labels() -> &'static [(FullBodyAvatarKind, &'static str)] {
        &[
            (FullBodyAvatarKind::None, "不啟用全身替身"),
            (FullBodyAvatarKind::NeonCyber, "⚡ 賽博霓虹發光骨架人"),
            (FullBodyAvatarKind::ChibiDoll, "🧸 Q 版 2D 紙片人偶"),
            (FullBodyAvatarKind::VoxelBlock, "🧱 3D 方塊積木人"),
            (FullBodyAvatarKind::Model3D, "🎭 3D 虛擬角色 (VRM / GLB)"),
        ]
    }

    /// 取得全身虛擬角色中文名稱
    pub fn label(&self) -> &'static str {
        Self::all_with_labels()
            .iter()
            .find(|(k, _)| k == self)
            .map(|(_, l)| *l)
            .unwrap_or("不啟用全身替身")
    }
}

/// AR 虛擬換裝與配件（路線二：保留真實臉部，於肩膀與軀幹貼合虛擬服裝或動態翅膀）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum OutfitOverlayKind {
    #[default]
    None,
    MaleOutfit,
    FemaleOutfit,
    BusinessSuit,
    AngelWings,
    HeroCape,
}

impl OutfitOverlayKind {
    /// 回傳所有 AR 換裝選項與中文標籤
    pub fn all_with_labels() -> &'static [(OutfitOverlayKind, &'static str)] {
        &[
            (OutfitOverlayKind::None, "不穿戴服裝/配件"),
            (OutfitOverlayKind::MaleOutfit, "🧥 男配裝（潮流連帽＋露指手套）"),
            (OutfitOverlayKind::FemaleOutfit, "🧥 女配裝（戰術短版外套＋手套）"),
            (OutfitOverlayKind::BusinessSuit, "👔 體面開會西裝＋領帶"),
            (OutfitOverlayKind::AngelWings, "🪽 動態天使光翼"),
            (OutfitOverlayKind::HeroCape, "🦸 英雄披風＋胸章"),
        ]
    }

    /// 取得 AR 換裝中文名稱
    pub fn label(&self) -> &'static str {
        Self::all_with_labels()
            .iter()
            .find(|(k, _)| k == self)
            .map(|(_, l)| *l)
            .unwrap_or("不穿戴服裝/配件")
    }
}

/// 每幀傳入虛擬角色引擎的 2D 骨架關節座標（供動態頭套、AR 換裝與全身偶使用）
#[derive(Debug, Clone, Copy, Default)]
pub struct AvatarPoseInput {
    pub head_px: Option<(f32, f32)>,
    pub shoulder_center_px: Option<(f32, f32)>,
    pub shoulder_left_px: Option<(f32, f32)>,
    pub shoulder_right_px: Option<(f32, f32)>,
    pub elbow_left_px: Option<(f32, f32)>,
    pub elbow_right_px: Option<(f32, f32)>,
    pub hand_left_px: Option<(f32, f32)>,
    pub hand_right_px: Option<(f32, f32)>,
    pub hip_center_px: Option<(f32, f32)>,
    pub shoulder_width_px: f32,
}

/// 虛擬角色設定（持久化保存於設定檔）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AvatarSettings {
    pub enabled: bool,
    pub silhouette_material: SilhouetteMaterial,
    pub head_mask: HeadMaskKind,
    pub full_body_avatar: FullBodyAvatarKind,
    pub outfit: OutfitOverlayKind,
    pub custom_head_png: String,
    pub vrm_model_path: String,
    pub builtin_3d_model: crate::avatar_3d::Builtin3DModelKind,
    pub keep_real_head_in_3d: bool,
    pub body_3d_scale: f32,
    pub body_3d_y_offset: f32,
    pub head_scale: f32,
    pub head_y_offset: f32,
    pub outfit_scale: f32,
    pub enable_clones: bool,
}

impl Default for AvatarSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            silhouette_material: SilhouetteMaterial::Normal,
            head_mask: HeadMaskKind::None,
            full_body_avatar: FullBodyAvatarKind::None,
            outfit: OutfitOverlayKind::None,
            custom_head_png: String::new(),
            vrm_model_path: String::new(),
            builtin_3d_model: crate::avatar_3d::Builtin3DModelKind::CyberGuardian,
            keep_real_head_in_3d: false,
            body_3d_scale: 1.0,
            body_3d_y_offset: 0.0,
            head_scale: 1.0,
            head_y_offset: 0.0,
            outfit_scale: 1.0,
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
    smooth_pose: AvatarPoseInput,
    smooth_shoulder_w: f32,
    prev_head_y: f32,
    ear_bob: f32,
    start_time: Instant,
    last_tick: Instant,
    src_copy: Vec<u8>,
    avatar_fg_mask: Vec<u8>,
    has_avatar_fg_mask: bool,
    last_rendered_pose: Option<AvatarPoseInput>,
    smooth_face_bounds: Option<((f32, f32), f32, f32, f32)>,
    renderer_3d: Option<crate::avatar_3d::Avatar3DRenderer>,
    renderer_3d_failed: bool,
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
            smooth_pose: AvatarPoseInput::default(),
            smooth_shoulder_w: 140.0,
            prev_head_y: 180.0,
            ear_bob: 0.0,
            start_time: now,
            last_tick: now,
            src_copy: vec![0u8; VCAM_WIDTH * VCAM_HEIGHT * 4],
            avatar_fg_mask: vec![0u8; VCAM_WIDTH * VCAM_HEIGHT],
            has_avatar_fg_mask: false,
            last_rendered_pose: None,
            smooth_face_bounds: None,
            renderer_3d: None,
            renderer_3d_failed: false,
        }
    }

    /// 取得目前啟用全身虛擬角色時的輪廓遮罩（供火焰氣場等特效改為貼合虛擬角色輪廓）
    pub fn active_silhouette_mask(&self) -> Option<&[u8]> {
        if self.has_avatar_fg_mask {
            Some(self.avatar_fg_mask.as_slice())
        } else {
            None
        }
    }

    /// 取得目前啟用全身虛擬角色（或頭套＋換裝聯動替身）的實際畫面關節座標（供光劍／拳套／波動氣功／籃球對齊手部）
    pub fn active_skeleton_pose(&self) -> Option<AvatarPoseInput> {
        self.last_rendered_pose
    }

    /// 更新由 MediaPipe 478 點臉部模型算出的精準臉部中心、半徑與下巴 Y 座標（供「保留本人真實頭部」完整保留下巴與嘴巴）
    pub fn set_face_bounds(
        &mut self,
        bounds: Option<((f32, f32), f32, f32, f32)>,
    ) {
        self.smooth_face_bounds = match (self.smooth_face_bounds, bounds) {
            (Some((pc, prx, pry, pchin)), Some((nc, nrx, nry, nchin))) => Some((
                (pc.0 * 0.45 + nc.0 * 0.55, pc.1 * 0.45 + nc.1 * 0.55),
                prx * 0.45 + nrx * 0.55,
                pry * 0.45 + nry * 0.55,
                pchin * 0.45 + nchin * 0.55,
            )),
            (_, b) => b,
        };
    }

    /// 取得或延遲初始化 3D VRM/GLB `wgpu` 離線渲染器
    fn ensure_3d_renderer(&mut self) -> Result<&mut crate::avatar_3d::Avatar3DRenderer, String> {
        if self.renderer_3d_failed {
            return Err("3D 渲染器初始化失敗，請確認顯示驅動支援 wgpu".to_string());
        }
        if self.renderer_3d.is_none() {
            match crate::avatar_3d::Avatar3DRenderer::new() {
                Ok(r) => self.renderer_3d = Some(r),
                Err(e) => {
                    self.renderer_3d_failed = true;
                    return Err(e);
                }
            }
        }
        self.renderer_3d
            .as_mut()
            .ok_or_else(|| "無法取得 3D 渲染器".to_string())
    }

    /// 載入外部 `.vrm` 或 `.glb` 3D 人形模型
    pub fn load_vrm_or_glb(&mut self, path: &Path) -> Result<String, String> {
        let renderer = self.ensure_3d_renderer()?;
        renderer.load_vrm_or_glb(path)
    }

    /// 切換／重設為指定的內建 3D 虛擬角色
    pub fn reset_builtin_3d_model(&mut self, kind: crate::avatar_3d::Builtin3DModelKind) -> String {
        if let Ok(renderer) = self.ensure_3d_renderer() {
            renderer.load_builtin_model(kind);
            format!("✓ 已切換為 {}", renderer.model_summary())
        } else {
            format!("已設定為 {}", kind.label())
        }
    }

    /// 判斷目前設定是否需要前景去背遮罩（若 3D 模式開啟「保留本人真實頭部」，亦需前景遮罩裁切乾淨人頭）
    pub fn needs_fg_mask(settings: &AvatarSettings) -> bool {
        if !settings.enabled {
            return false;
        }
        if settings.full_body_avatar == FullBodyAvatarKind::Model3D {
            return settings.keep_real_head_in_3d;
        }
        let combo_virtual_avatar =
            settings.head_mask != HeadMaskKind::None && settings.outfit != OutfitOverlayKind::None;
        settings.full_body_avatar == FullBodyAvatarKind::None
            && !combo_virtual_avatar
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

    /// 將虛擬角色效果套用至 640×480 RGBA8 影格（含輪廓材質、影分身、全身偶替身、AR 換裝與動態頭套）
    pub fn apply_in_place(
        &mut self,
        rgba: &mut [u8],
        fg_mask: Option<&[u8]>,
        bg_rgba: Option<&[u8]>,
        pose: AvatarPoseInput,
        hand_gesture: Option<&str>,
        settings: &AvatarSettings,
    ) {
        if !settings.enabled || rgba.len() != VCAM_WIDTH * VCAM_HEIGHT * 4 {
            self.has_avatar_fg_mask = false;
            self.last_rendered_pose = None;
            return;
        }

        let now = Instant::now();
        let dt = now
            .duration_since(self.last_tick)
            .as_secs_f32()
            .clamp(0.001, 0.1);
        self.last_tick = now;
        let elapsed = now.duration_since(self.start_time).as_secs_f32();

        // 逐關節平滑追蹤，讓全身偶與頭套流暢跟隨動作而不閃爍
        let ema_pt = |prev: Option<(f32, f32)>, cur: Option<(f32, f32)>| -> Option<(f32, f32)> {
            match (prev, cur) {
                (Some(p), Some(c)) => Some((p.0 * 0.40 + c.0 * 0.60, p.1 * 0.40 + c.1 * 0.60)),
                (None, Some(c)) => Some(c),
                (Some(p), None) => Some(p),
                (None, None) => None,
            }
        };
        if let Some(hp) = pose.head_px {
            let prev = self.smooth_head.unwrap_or(hp);
            let sx = prev.0 * 0.40 + hp.0 * 0.60;
            let sy = prev.1 * 0.40 + hp.1 * 0.60;
            let vy = (sy - self.prev_head_y) / dt;
            self.prev_head_y = sy;
            self.smooth_head = Some((sx, sy));
            self.smooth_shoulder_w =
                self.smooth_shoulder_w * 0.65 + pose.shoulder_width_px.clamp(60.0, 340.0) * 0.35;
            let target_bob = (-vy * 0.018).clamp(-16.0, 16.0);
            self.ear_bob = self.ear_bob * 0.72 + target_bob * 0.28;
        }
        self.smooth_pose = AvatarPoseInput {
            head_px: self.smooth_head,
            shoulder_center_px: ema_pt(self.smooth_pose.shoulder_center_px, pose.shoulder_center_px),
            shoulder_left_px: ema_pt(self.smooth_pose.shoulder_left_px, pose.shoulder_left_px),
            shoulder_right_px: ema_pt(self.smooth_pose.shoulder_right_px, pose.shoulder_right_px),
            elbow_left_px: ema_pt(self.smooth_pose.elbow_left_px, pose.elbow_left_px),
            elbow_right_px: ema_pt(self.smooth_pose.elbow_right_px, pose.elbow_right_px),
            hand_left_px: ema_pt(self.smooth_pose.hand_left_px, pose.hand_left_px),
            hand_right_px: ema_pt(self.smooth_pose.hand_right_px, pose.hand_right_px),
            hip_center_px: ema_pt(self.smooth_pose.hip_center_px, pose.hip_center_px),
            shoulder_width_px: self.smooth_shoulder_w,
        };

        let is_love = hand_gesture.is_some_and(|g| g.contains("愛") || g.contains("剪刀手"));
        let is_cool =
            hand_gesture.is_some_and(|g| g.contains("讚") || g.contains("搖滾") || g.contains("比 1"));
        let is_fist = hand_gesture.is_some_and(|g| g.contains("拳"));

        let combo_virtual_avatar =
            settings.head_mask != HeadMaskKind::None && settings.outfit != OutfitOverlayKind::None;

        // 1. 若啟用「全身虛擬角色替身」：直接以純淨背景（離席背景／虛擬背景）覆蓋整張畫面，
        //    完全不出現真人本體與去背邊緣抖動，再由全身虛擬偶依骨架即時演出
        if settings.full_body_avatar != FullBodyAvatarKind::None {
            let keep_real_head = settings.full_body_avatar == FullBodyAvatarKind::Model3D
                && settings.keep_real_head_in_3d;
            if keep_real_head {
                // 先保留原始真人畫面，供無頭 3D 機甲合成後再貼回本人真實頭部與脖子
                self.src_copy.copy_from_slice(rgba);
            }
            replace_entire_frame_with_bg(rgba, bg_rgba);
            let effective_pose = self.resolve_pose_with_fallback(self.smooth_pose);
            self.has_avatar_fg_mask = true;
            if settings.full_body_avatar == FullBodyAvatarKind::Model3D {
                self.avatar_fg_mask.fill(0);
                if let Ok(renderer) = self.ensure_3d_renderer() {
                    if let Some(frame3d) = renderer.render_rgba(
                        &effective_pose,
                        hand_gesture,
                        keep_real_head,
                        settings.body_3d_scale,
                        settings.body_3d_y_offset,
                        elapsed,
                    ) {
                        crate::avatar_3d::composite_3d_rgba_over_frame(rgba, frame3d);
                    }
                }
                if let Some(renderer) = self.renderer_3d.as_ref() {
                    for (m, px) in self
                        .avatar_fg_mask
                        .iter_mut()
                        .zip(renderer.last_frame_rgba().chunks_exact(4))
                    {
                        *m = px[3];
                    }
                    self.last_rendered_pose = Some(renderer.projected_pose());
                } else {
                    self.last_rendered_pose = Some(effective_pose);
                }
                if keep_real_head {
                    let scale = settings.head_scale.clamp(0.7, 1.6);
                    let shoulder_y = effective_pose
                        .shoulder_center_px
                        .map(|s| s.1)
                        .unwrap_or(280.0);
                    let (head_center, head_rx, head_ry, chin_y) =
                        if let Some((fc, frx, fry, fchin)) = self.smooth_face_bounds {
                            (fc, frx * scale, fry * scale, fchin)
                        } else {
                            let nose = self
                                .smooth_head
                                .or(effective_pose.head_px)
                                .unwrap_or((320.0, 165.0));
                            let rx = (self.smooth_shoulder_w * 0.46 * scale).clamp(40.0, 125.0);
                            (
                                (nose.0, nose.1 + rx * 0.14),
                                rx,
                                (rx * 1.42).max(52.0),
                                nose.1 + rx * 0.85,
                            )
                        };
                    composite_real_head_cutout(
                        rgba,
                        &self.src_copy,
                        fg_mask,
                        &mut self.avatar_fg_mask,
                        head_center,
                        head_rx,
                        head_ry,
                        chin_y,
                        shoulder_y,
                    );
                }
            } else {
                // 2D/體素全身偶：先保留純背景快照，繪製後比對差異產生角色輪廓遮罩
                self.src_copy.copy_from_slice(rgba);
                match settings.full_body_avatar {
                    FullBodyAvatarKind::None | FullBodyAvatarKind::Model3D => {}
                    FullBodyAvatarKind::NeonCyber => {
                        draw_full_body_neon_cyber(rgba, &effective_pose, elapsed, is_love, is_cool);
                    }
                    FullBodyAvatarKind::ChibiDoll => {
                        draw_full_body_chibi(
                            rgba,
                            &effective_pose,
                            self.ear_bob,
                            is_love,
                            is_cool,
                            is_fist,
                        );
                    }
                    FullBodyAvatarKind::VoxelBlock => {
                        draw_full_body_voxel(rgba, &effective_pose, is_love, is_cool);
                    }
                }
                Self::update_diff_mask(&mut self.avatar_fg_mask, rgba, &self.src_copy);
                self.last_rendered_pose = Some(effective_pose);
            }
        } else {
            // 2. 若同時選用「動態頭套」與「AR 虛擬換裝 / 配件」，聯動隱藏真人本體，僅以背景＋模擬替身合成
            let outfit_pose = if settings.outfit != OutfitOverlayKind::None || combo_virtual_avatar
            {
                scale_outfit_pose(
                    self.resolve_pose_with_fallback(self.smooth_pose),
                    settings.outfit_scale,
                )
            } else {
                self.smooth_pose
            };

            if combo_virtual_avatar {
                replace_entire_frame_with_bg(rgba, bg_rgba);
                self.src_copy.copy_from_slice(rgba);
                draw_simulated_combo_body_base(rgba, &outfit_pose);
                self.has_avatar_fg_mask = true;
                self.last_rendered_pose = Some(outfit_pose);
            } else {
                self.has_avatar_fg_mask = false;
                self.last_rendered_pose = None;
                // 非全身／非聯動模式時，套用「輪廓材質變身」與「影分身之術」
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
            }

            // 3. 套用「AR 虛擬換裝／配件」（使用縮放後平滑骨架即時跟隨雙臂與軀幹動作）
            if settings.outfit != OutfitOverlayKind::None {
                match settings.outfit {
                    OutfitOverlayKind::None => {}
                    OutfitOverlayKind::MaleOutfit => {
                        draw_outfit_male_rig(rgba, &outfit_pose);
                    }
                    OutfitOverlayKind::FemaleOutfit => {
                        draw_outfit_female_rig(rgba, &outfit_pose);
                    }
                    OutfitOverlayKind::BusinessSuit => {
                        draw_outfit_business_suit(rgba, &outfit_pose);
                    }
                    OutfitOverlayKind::AngelWings => {
                        draw_outfit_angel_wings(rgba, &outfit_pose, elapsed);
                    }
                    OutfitOverlayKind::HeroCape => {
                        draw_outfit_hero_cape(rgba, &outfit_pose, elapsed);
                    }
                }
            }
        }

        // 4. 若啟用「動態頭套／自訂 PNG 頭像」，改由肩膀中心往上錨定呈現（避免位置過高）
        if settings.head_mask != HeadMaskKind::None {
            if let Some((hx, raw_hy)) = self.smooth_head {
                let radius = (self.smooth_shoulder_w * 0.48 * settings.head_scale.clamp(0.6, 1.8))
                    .clamp(32.0, 145.0);
                let hy = if let Some((_, sy)) = self.smooth_pose.shoulder_center_px {
                    let base_y = sy - radius * 0.92;
                    let nod = ((raw_hy - (sy - radius * 1.10)) * 0.28).clamp(-14.0, 18.0);
                    base_y + nod
                } else {
                    raw_hy + radius * 0.35
                } + settings.head_y_offset.clamp(-120.0, 120.0);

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
                                radius * 2.45,
                            );
                        } else {
                            draw_emoji_cool_head(rgba, hx, hy, radius, is_love, is_cool);
                        }
                    }
                }
            }
        }

        // 若為「頭套＋換裝」聯動模式，待頭套與服裝皆繪製完成後再產生完整替身輪廓遮罩
        if settings.full_body_avatar == FullBodyAvatarKind::None && combo_virtual_avatar {
            Self::update_diff_mask(&mut self.avatar_fg_mask, rgba, &self.src_copy);
        }
    }

    /// 依背景與渲染後影格像素差異產生虛擬角色輪廓遮罩（供火焰氣場等輪廓特效使用）
    fn update_diff_mask(mask_out: &mut [u8], now_rgba: &[u8], bg_rgba: &[u8]) {
        for ((m, now_px), bg_px) in mask_out
            .iter_mut()
            .zip(now_rgba.chunks_exact(4))
            .zip(bg_rgba.chunks_exact(4))
        {
            let diff = (now_px[0] as i32 - bg_px[0] as i32).abs()
                + (now_px[1] as i32 - bg_px[1] as i32).abs()
                + (now_px[2] as i32 - bg_px[2] as i32).abs();
            *m = if diff > 14 { 255 } else { 0 };
        }
    }

    /// 補全預設關節座標（當雙手或手肘暫時未入鏡時，依頭部與肩寬估算自然下垂姿勢）
    fn resolve_pose_with_fallback(&self, pose: AvatarPoseInput) -> AvatarPoseInput {
        let head = pose.head_px.or(self.smooth_head).unwrap_or((320.0, 175.0));
        let sw = if pose.shoulder_width_px > 40.0 {
            pose.shoulder_width_px
        } else {
            self.smooth_shoulder_w
        };
        let sc = pose
            .shoulder_center_px
            .unwrap_or((head.0, head.1 + sw * 0.62));
        let sl = pose
            .shoulder_left_px
            .unwrap_or((sc.0 + sw * 0.5, sc.1 + 4.0));
        let sr = pose
            .shoulder_right_px
            .unwrap_or((sc.0 - sw * 0.5, sc.1 + 4.0));
        let el = pose
            .elbow_left_px
            .unwrap_or((sl.0 + sw * 0.14, sl.1 + sw * 0.65));
        let er = pose
            .elbow_right_px
            .unwrap_or((sr.0 - sw * 0.14, sr.1 + sw * 0.65));
        let hl = pose
            .hand_left_px
            .unwrap_or((el.0 + sw * 0.06, el.1 + sw * 0.55));
        let hr = pose
            .hand_right_px
            .unwrap_or((er.0 - sw * 0.06, er.1 + sw * 0.55));

        AvatarPoseInput {
            head_px: Some(head),
            shoulder_center_px: Some(sc),
            shoulder_left_px: Some(sl),
            shoulder_right_px: Some(sr),
            elbow_left_px: Some(el),
            elbow_right_px: Some(er),
            hand_left_px: Some(hl),
            hand_right_px: Some(hr),
            hip_center_px: pose.hip_center_px,
            shoulder_width_px: sw,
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

/// 以純淨背景（離席背景圖或虛擬背景圖）直接替換整張畫面，徹底消除真人殘影與抖動
fn replace_entire_frame_with_bg(rgba: &mut [u8], bg_rgba: Option<&[u8]>) {
    if let Some(bg_buf) = bg_rgba.filter(|b| b.len() == VCAM_WIDTH * VCAM_HEIGHT * 4) {
        rgba.copy_from_slice(bg_buf);
    } else {
        // 尚未設定背景時以乾淨的深色舞台漸層作為虛擬角色背景
        for y in 0..VCAM_HEIGHT {
            let t = y as f32 / VCAM_HEIGHT as f32;
            let r = (14.0 + t * 14.0) as u8;
            let g = (19.0 + t * 18.0) as u8;
            let b = (30.0 + t * 26.0) as u8;
            let row = y * VCAM_WIDTH * 4;
            for x in 0..VCAM_WIDTH {
                let p = row + x * 4;
                rgba[p] = r;
                rgba[p + 1] = g;
                rgba[p + 2] = b;
                rgba[p + 3] = 255;
            }
        }
    }
}

/// 繪製實心抗鋸齒圓角線段（供全身虛擬角色四肢與霓虹骨架使用）
fn draw_thick_segment(
    rgba: &mut [u8],
    p0: (f32, f32),
    p1: (f32, f32),
    radius: f32,
    color: [u8; 3],
    alpha: f32,
) {
    let min_x = (p0.0.min(p1.0) - radius - 1.5).floor().max(0.0) as usize;
    let max_x = (p0.0.max(p1.0) + radius + 1.5)
        .ceil()
        .min((VCAM_WIDTH - 1) as f32) as usize;
    let min_y = (p0.1.min(p1.1) - radius - 1.5).floor().max(0.0) as usize;
    let max_y = (p0.1.max(p1.1) + radius + 1.5)
        .ceil()
        .min((VCAM_HEIGHT - 1) as f32) as usize;

    let vx = p1.0 - p0.0;
    let vy = p1.1 - p0.1;
    let len_sq = vx * vx + vy * vy;

    for py in min_y..=max_y {
        for px in min_x..=max_x {
            let wx = px as f32 - p0.0;
            let wy = py as f32 - p0.1;
            let t = if len_sq > 1e-4 {
                ((wx * vx + wy * vy) / len_sq).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let cx = p0.0 + t * vx;
            let cy = p0.1 + t * vy;
            let dist = ((px as f32 - cx).powi(2) + (py as f32 - cy).powi(2)).sqrt();
            if dist <= radius + 1.0 {
                let aa = (radius + 1.0 - dist).clamp(0.0, 1.0) * alpha;
                let idx = (py * VCAM_WIDTH + px) * 4;
                rgba[idx] = (rgba[idx] as f32 * (1.0 - aa) + color[0] as f32 * aa) as u8;
                rgba[idx + 1] =
                    (rgba[idx + 1] as f32 * (1.0 - aa) + color[1] as f32 * aa) as u8;
                rgba[idx + 2] =
                    (rgba[idx + 2] as f32 * (1.0 - aa) + color[2] as f32 * aa) as u8;
            }
        }
    }
}

/// 繪製帶立體邊框的實心矩形（供 3D 方塊積木人與西裝使用）
fn draw_shaded_box(
    rgba: &mut [u8],
    cx: f32,
    cy: f32,
    w: f32,
    h: f32,
    fill: [u8; 3],
    border: [u8; 3],
) {
    let x0 = (cx - w * 0.5).round().max(0.0) as usize;
    let x1 = (cx + w * 0.5).round().min((VCAM_WIDTH - 1) as f32) as usize;
    let y0 = (cy - h * 0.5).round().max(0.0) as usize;
    let y1 = (cy + h * 0.5).round().min((VCAM_HEIGHT - 1) as f32) as usize;
    for y in y0..=y1 {
        for x in x0..=x1 {
            let is_edge = x <= x0 + 1 || x + 1 >= x1 || y <= y0 + 1 || y + 1 >= y1;
            let col = if is_edge { border } else { fill };
            let p = (y * VCAM_WIDTH + x) * 4;
            rgba[p] = col[0];
            rgba[p + 1] = col[1];
            rgba[p + 2] = col[2];
        }
    }
}

/// 全身偶風格 1：⚡ 賽博霓虹發光骨架人
fn draw_full_body_neon_cyber(
    rgba: &mut [u8],
    pose: &AvatarPoseInput,
    t: f32,
    is_love: bool,
    is_cool: bool,
) {
    let head = pose.head_px.unwrap_or((320.0, 175.0));
    let sc = pose.shoulder_center_px.unwrap_or((320.0, 240.0));
    let sl = pose.shoulder_left_px.unwrap_or((380.0, 245.0));
    let sr = pose.shoulder_right_px.unwrap_or((260.0, 245.0));
    let el = pose.elbow_left_px.unwrap_or((400.0, 320.0));
    let er = pose.elbow_right_px.unwrap_or((240.0, 320.0));
    let hl = pose.hand_left_px.unwrap_or((410.0, 390.0));
    let hr = pose.hand_right_px.unwrap_or((230.0, 390.0));
    let sw = pose.shoulder_width_px.max(60.0);
    let hip_c = (sc.0, (sc.1 + sw * 1.15).min(VCAM_HEIGHT as f32 - 8.0));

    let bones = [
        (head, sc),
        (sc, hip_c),
        (sr, sl),
        (sl, el),
        (el, hl),
        (sr, er),
        (er, hr),
    ];
    for (a, b) in bones {
        draw_thick_segment(rgba, a, b, 11.0, [14, 165, 233], 0.35);
        draw_thick_segment(rgba, a, b, 5.0, [56, 239, 255], 0.96);
    }

    // 發光關節節點
    for pt in [sc, sl, sr, el, er, hip_c] {
        draw_filled_circle(rgba, pt.0, pt.1, 8.5, [236, 72, 153], 0.95);
        draw_filled_circle(rgba, pt.0, pt.1, 4.0, [255, 240, 250], 1.0);
    }
    for pt in [hl, hr] {
        let pulse = 1.0 + 0.15 * (t * 8.0).sin();
        draw_filled_circle(rgba, pt.0, pt.1, 14.0 * pulse, [56, 189, 248], 0.45);
        draw_filled_circle(rgba, pt.0, pt.1, 8.0, [224, 248, 255], 1.0);
    }

    let head_r = (sw * 0.36).clamp(28.0, 72.0);
    draw_robot_head(rgba, head.0, head.1, head_r, (t * 5.0).sin() * 3.0, t, is_love);
    if is_cool {
        draw_sunglasses(rgba, head.0, head.1 - head_r * 0.08, head_r);
    }
}

/// 全身偶風格 2：🧸 Q 版 2D 紙片人偶（圓潤可愛比例＋手部拳頭/比讚變化）
fn draw_full_body_chibi(
    rgba: &mut [u8],
    pose: &AvatarPoseInput,
    ear_bob: f32,
    is_love: bool,
    is_cool: bool,
    is_fist: bool,
) {
    let head = pose.head_px.unwrap_or((320.0, 175.0));
    let sc = pose.shoulder_center_px.unwrap_or((320.0, 240.0));
    let sl = pose.shoulder_left_px.unwrap_or((380.0, 245.0));
    let sr = pose.shoulder_right_px.unwrap_or((260.0, 245.0));
    let el = pose.elbow_left_px.unwrap_or((400.0, 320.0));
    let er = pose.elbow_right_px.unwrap_or((240.0, 320.0));
    let hl = pose.hand_left_px.unwrap_or((410.0, 390.0));
    let hr = pose.hand_right_px.unwrap_or((230.0, 390.0));
    let sw = pose.shoulder_width_px.max(60.0);

    // 圓潤帽 T 軀幹
    let torso_h = sw * 1.15;
    let torso_cy = sc.1 + torso_h * 0.48;
    draw_thick_segment(
        rgba,
        (sc.0, sc.1 + 10.0),
        (sc.0, torso_cy + torso_h * 0.42),
        sw * 0.38,
        [59, 130, 246],
        1.0,
    );
    draw_filled_circle(rgba, sc.0, sc.1 + sw * 0.32, sw * 0.18, [250, 204, 21], 0.92);

    // 手臂（藍色袖子＋膚色圓手）
    for (s, e, h) in [(sl, el, hl), (sr, er, hr)] {
        draw_thick_segment(rgba, s, e, (sw * 0.13).max(9.0), [37, 99, 235], 1.0);
        draw_thick_segment(rgba, e, h, (sw * 0.11).max(8.0), [96, 165, 250], 1.0);
        let hand_col = if is_fist {
            [248, 113, 113]
        } else {
            [254, 215, 170]
        };
        draw_filled_circle(rgba, h.0, h.1, (sw * 0.13).max(10.0), hand_col, 1.0);
    }

    // 超大 Q 版可愛頭部
    let head_r = (sw * 0.46).clamp(36.0, 92.0);
    draw_animal_head(rgba, head.0, head.1, head_r, ear_bob, true, is_love, is_cool);
}

/// 全身偶風格 3：🧱 3D 方塊積木人（Minecraft 風格）
fn draw_full_body_voxel(rgba: &mut [u8], pose: &AvatarPoseInput, is_love: bool, is_cool: bool) {
    let head = pose.head_px.unwrap_or((320.0, 175.0));
    let sc = pose.shoulder_center_px.unwrap_or((320.0, 240.0));
    let sl = pose.shoulder_left_px.unwrap_or((380.0, 245.0));
    let sr = pose.shoulder_right_px.unwrap_or((260.0, 245.0));
    let el = pose.elbow_left_px.unwrap_or((400.0, 320.0));
    let er = pose.elbow_right_px.unwrap_or((240.0, 320.0));
    let hl = pose.hand_left_px.unwrap_or((410.0, 390.0));
    let hr = pose.hand_right_px.unwrap_or((230.0, 390.0));
    let sw = pose.shoulder_width_px.max(60.0);

    // 方塊軀幹（青綠上衣）
    draw_shaded_box(
        rgba,
        sc.0,
        sc.1 + sw * 0.56,
        sw * 0.84,
        sw * 1.10,
        [20, 184, 166],
        [15, 118, 110],
    );

    // 方塊手臂
    for (s, e, h) in [(sl, el, hl), (sr, er, hr)] {
        draw_thick_segment(rgba, s, e, (sw * 0.13).max(10.0), [13, 148, 136], 1.0);
        draw_thick_segment(rgba, e, h, (sw * 0.12).max(9.0), [245, 200, 155], 1.0);
        draw_shaded_box(rgba, h.0, h.1, sw * 0.22, sw * 0.22, [245, 200, 155], [160, 115, 80]);
    }

    // 方塊頭部＋像素五官
    let hs = (sw * 0.68).clamp(52.0, 130.0);
    draw_shaded_box(rgba, head.0, head.1, hs, hs, [245, 200, 155], [120, 82, 52]);
    // 像素頭髮
    draw_shaded_box(
        rgba,
        head.0,
        head.1 - hs * 0.36,
        hs,
        hs * 0.28,
        [68, 42, 24],
        [45, 26, 14],
    );
    if is_cool {
        draw_sunglasses(rgba, head.0, head.1 - hs * 0.05, hs * 0.52);
    } else {
        let eye_col = if is_love {
            [244, 63, 94]
        } else {
            [59, 130, 246]
        };
        for side in [-1.0_f32, 1.0_f32] {
            draw_shaded_box(
                rgba,
                head.0 + side * hs * 0.20,
                head.1,
                hs * 0.16,
                hs * 0.12,
                eye_col,
                [255, 255, 255],
            );
        }
    }
}

/// AR 虛擬換裝 1：👔 體面開會西裝＋紅色領帶（貼合肩膀與胸前）
fn draw_outfit_business_suit(rgba: &mut [u8], pose: &AvatarPoseInput) {
    let sc = pose.shoulder_center_px.unwrap_or((320.0, 255.0));
    let sw = pose.shoulder_width_px.max(70.0);
    let suit_w = sw * 1.18;
    let suit_h = sw * 1.35;
    let suit_cy = sc.1 + suit_h * 0.45;

    // 深藍灰西裝外套主體
    draw_shaded_box(
        rgba,
        sc.0,
        suit_cy,
        suit_w,
        suit_h,
        [30, 41, 59],
        [15, 23, 42],
    );
    // 白色襯衫 V 領
    draw_filled_triangle(
        rgba,
        (sc.0 - sw * 0.22, sc.1 - 6.0),
        (sc.0 + sw * 0.22, sc.1 - 6.0),
        (sc.0, sc.1 + sw * 0.58),
        [248, 250, 252],
    );
    // 亮紅色領帶
    draw_filled_triangle(
        rgba,
        (sc.0 - sw * 0.07, sc.1 + 4.0),
        (sc.0 + sw * 0.07, sc.1 + 4.0),
        (sc.0, sc.1 + sw * 0.64),
        [220, 38, 38],
    );
}

/// AR 虛擬換裝 2：🪽 動態天使光翼（雙手張開時翅膀更展開）
fn draw_outfit_angel_wings(rgba: &mut [u8], pose: &AvatarPoseInput, t: f32) {
    let sc = pose.shoulder_center_px.unwrap_or((320.0, 255.0));
    let sw = pose.shoulder_width_px.max(70.0);
    let flap = (t * 4.2).sin() * 14.0;

    for side in [-1.0_f32, 1.0_f32] {
        let base = (sc.0 + side * sw * 0.28, sc.1 + 12.0);
        let tip1 = (sc.0 + side * sw * 1.35, sc.1 - sw * 0.65 + flap);
        let low1 = (sc.0 + side * sw * 0.92, sc.1 + sw * 0.55 + flap * 0.5);
        draw_filled_triangle(rgba, base, tip1, low1, [241, 245, 249]);

        let tip2 = (sc.0 + side * sw * 1.15, sc.1 - sw * 0.35 + flap * 0.7);
        let low2 = (sc.0 + side * sw * 0.68, sc.1 + sw * 0.75);
        draw_filled_triangle(rgba, base, tip2, low2, [224, 242, 254]);
    }
}

/// AR 虛擬換裝 3：🦸 英雄披風＋金色胸章
fn draw_outfit_hero_cape(rgba: &mut [u8], pose: &AvatarPoseInput, t: f32) {
    let sc = pose.shoulder_center_px.unwrap_or((320.0, 255.0));
    let sw = pose.shoulder_width_px.max(70.0);
    let wave = (t * 5.0).sin() * 12.0;

    draw_filled_triangle(
        rgba,
        (sc.0 - sw * 0.55, sc.1),
        (sc.0 + sw * 0.55, sc.1),
        (sc.0 + wave, (sc.1 + sw * 1.55).min(VCAM_HEIGHT as f32 - 2.0)),
        [220, 38, 38],
    );
    draw_filled_circle(rgba, sc.0, sc.1 + sw * 0.32, (sw * 0.16).max(12.0), [250, 204, 21], 1.0);
}

/// 繪製帶 2D 描邊的四邊形（依雙肩與腰部四頂點即時變形，隨人物傾斜或聳肩動作貼合）
fn draw_oriented_quad(
    rgba: &mut [u8],
    tl: (f32, f32),
    tr: (f32, f32),
    br: (f32, f32),
    bl: (f32, f32),
    fill: [u8; 3],
    border: [u8; 3],
    border_px: f32,
) {
    let min_x = tl.0.min(tr.0).min(br.0).min(bl.0).floor().max(0.0) as usize;
    let max_x = tl
        .0
        .max(tr.0)
        .max(br.0)
        .max(bl.0)
        .ceil()
        .min((VCAM_WIDTH - 1) as f32) as usize;
    let min_y = tl.1.min(tr.1).min(br.1).min(bl.1).floor().max(0.0) as usize;
    let max_y = tl
        .1
        .max(tr.1)
        .max(br.1)
        .max(bl.1)
        .ceil()
        .min((VCAM_HEIGHT - 1) as f32) as usize;

    let edge_dist = |a: (f32, f32), b: (f32, f32), p: (f32, f32)| -> f32 {
        let vx = b.0 - a.0;
        let vy = b.1 - a.1;
        let len = (vx * vx + vy * vy).sqrt().max(1e-4);
        ((p.0 - a.0) * vy - (p.1 - a.1) * vx) / len
    };

    // 判斷頂點繞行方向以統一內側正負號
    let sign = if edge_dist(tl, tr, br) >= 0.0 {
        1.0
    } else {
        -1.0
    };

    for py in min_y..=max_y {
        for px in min_x..=max_x {
            let pt = (px as f32 + 0.5, py as f32 + 0.5);
            let d0 = edge_dist(tl, tr, pt) * sign;
            let d1 = edge_dist(tr, br, pt) * sign;
            let d2 = edge_dist(br, bl, pt) * sign;
            let d3 = edge_dist(bl, tl, pt) * sign;
            let min_d = d0.min(d1).min(d2).min(d3);
            if min_d >= 0.0 {
                let col = if min_d < border_px { border } else { fill };
                let p = (py * VCAM_WIDTH + px) * 4;
                rgba[p] = col[0];
                rgba[p + 1] = col[1];
                rgba[p + 2] = col[2];
            }
        }
    }
}

/// 繪製可隨手臂關節方向旋轉的漸變袖管（含暗色描邊與袖口／肘部接縫）
#[allow(clippy::too_many_arguments)]
fn draw_oriented_sleeve(
    rgba: &mut [u8],
    p0: (f32, f32),
    p1: (f32, f32),
    r0: f32,
    r1: f32,
    fill: [u8; 3],
    cuff_fill: [u8; 3],
    border: [u8; 3],
    has_arm_pocket: bool,
) {
    let dx = p1.0 - p0.0;
    let dy = p1.1 - p0.1;
    let len = (dx * dx + dy * dy).sqrt().max(1.0);
    let nx = -dy / len;
    let ny = dx / len;

    let tl = (p0.0 + nx * r0, p0.1 + ny * r0);
    let tr = (p0.0 - nx * r0, p0.1 - ny * r0);
    let br = (p1.0 - nx * r1, p1.1 - ny * r1);
    let bl = (p1.0 + nx * r1, p1.1 + ny * r1);
    draw_oriented_quad(rgba, tl, tr, br, bl, fill, border, 2.2);

    // 關節圓滑銜接蓋
    draw_filled_circle(rgba, p0.0, p0.1, r0 * 0.92, fill, 1.0);

    // 腕部／袖口羅紋滾邊
    let cuff_p = (p0.0 + dx * 0.84, p0.1 + dy * 0.84);
    let ctl = (cuff_p.0 + nx * (r1 * 1.02), cuff_p.1 + ny * (r1 * 1.02));
    let ctr = (cuff_p.0 - nx * (r1 * 1.02), cuff_p.1 - ny * (r1 * 1.02));
    draw_oriented_quad(rgba, ctl, ctr, br, bl, cuff_fill, border, 1.8);

    // 女配裝上臂外側戰術小口袋
    if has_arm_pocket {
        let pm0 = (p0.0 + dx * 0.32, p0.1 + dy * 0.32);
        let pm1 = (p0.0 + dx * 0.68, p0.1 + dy * 0.68);
        let p_in = r0 * 0.45;
        let p_out = r0 * 1.12;
        draw_oriented_quad(
            rgba,
            (pm0.0 + nx * p_out, pm0.1 + ny * p_out),
            (pm0.0 + nx * p_in, pm0.1 + ny * p_in),
            (pm1.0 + nx * p_in, pm1.1 + ny * p_in),
            (pm1.0 + nx * p_out, pm1.1 + ny * p_out),
            cuff_fill,
            border,
            1.6,
        );
    }
}

/// 繪製跟隨前臂方向旋轉的手套（支援半指露指手套或全指黑色戰術手套）
fn draw_oriented_glove(
    rgba: &mut [u8],
    elbow: (f32, f32),
    hand: (f32, f32),
    size: f32,
    fingerless: bool,
) {
    let dx = hand.0 - elbow.0;
    let dy = hand.1 - elbow.1;
    let len = (dx * dx + dy * dy).sqrt().max(1.0);
    let ux = dx / len;
    let uy = dy / len;
    let nx = -uy;
    let ny = ux;

    let wrist = (hand.0 - ux * size * 0.45, hand.1 - uy * size * 0.45);
    let tip = (hand.0 + ux * size * 0.65, hand.1 + uy * size * 0.65);
    let w_half = size * 0.44;
    let t_half = size * 0.50;

    let glove_col = if fingerless {
        [52, 56, 62]
    } else {
        [34, 38, 44]
    };
    let border = [18, 20, 24];

    draw_oriented_quad(
        rgba,
        (wrist.0 + nx * w_half, wrist.1 + ny * w_half),
        (wrist.0 - nx * w_half, wrist.1 - ny * w_half),
        (tip.0 - nx * t_half, tip.1 - ny * t_half),
        (tip.0 + nx * t_half, tip.1 + ny * t_half),
        glove_col,
        border,
        1.8,
    );

    if fingerless {
        // 半指露指手套：指尖露出膚色與關節小孔
        let skin = [235, 195, 168];
        let f_start = (hand.0 + ux * size * 0.25, hand.1 + uy * size * 0.25);
        let f_end = (hand.0 + ux * size * 0.72, hand.1 + uy * size * 0.72);
        draw_oriented_quad(
            rgba,
            (f_start.0 + nx * (t_half * 0.85), f_start.1 + ny * (t_half * 0.85)),
            (f_start.0 - nx * (t_half * 0.85), f_start.1 - ny * (t_half * 0.85)),
            (f_end.0 - nx * (t_half * 0.78), f_end.1 - ny * (t_half * 0.78)),
            (f_end.0 + nx * (t_half * 0.78), f_end.1 + ny * (t_half * 0.78)),
            skin,
            border,
            1.2,
        );
        draw_filled_circle(rgba, hand.0, hand.1, size * 0.14, skin, 1.0);
    } else {
        // 戰術手套護指節橫條
        let guard_p = (hand.0 + ux * size * 0.12, hand.1 + uy * size * 0.12);
        draw_filled_circle(rgba, guard_p.0, guard_p.1, size * 0.16, [68, 74, 82], 1.0);
    }
}

/// 將原始影像中的本人真實頭部＋脖子羽化裁切貼回無頭 3D 機甲領口之上（優先使用 478 點臉部下巴座標，完整保留嘴巴與下巴）
#[allow(clippy::too_many_arguments)]
fn composite_real_head_cutout(
    dst_rgba: &mut [u8],
    real_rgba: &[u8],
    fg_mask: Option<&[u8]>,
    avatar_mask_out: &mut [u8],
    head_center: (f32, f32),
    rx: f32,
    ry: f32,
    chin_y: f32,
    shoulder_y: f32,
) {
    let cx = head_center.0;
    let cy = head_center.1;
    let fade_start_y = chin_y + 6.0;
    let max_y = (chin_y + rx * 0.34)
        .max(shoulder_y + rx * 0.12)
        .min((VCAM_HEIGHT - 1) as f32);
    let min_x = (cx - rx * 1.18).floor().max(0.0) as usize;
    let max_x = (cx + rx * 1.18).ceil().min((VCAM_WIDTH - 1) as f32) as usize;
    let min_y = (cy - ry * 1.25).floor().max(0.0) as usize;
    let max_y_i = max_y.ceil().max(0.0).min((VCAM_HEIGHT - 1) as f32) as usize;

    let valid_mask = fg_mask.filter(|m| m.len() == VCAM_WIDTH * VCAM_HEIGHT);
    for y in min_y..=max_y_i {
        let dy = (y as f32 - cy) / ry;
        // 僅在下巴以下才開始羽化收窄，確保嘴巴與下巴 100% 完整保留
        let neck_fade = if y as f32 > fade_start_y {
            ((max_y - y as f32) / (max_y - fade_start_y).max(12.0)).clamp(0.0, 1.0)
        } else {
            1.0
        };
        for x in min_x..=max_x {
            let dx = (x as f32 - cx) / rx;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist >= 1.12 {
                continue;
            }
            let ell_alpha = ((1.12 - dist) / 0.24).clamp(0.0, 1.0) * neck_fade;
            let idx = y * VCAM_WIDTH + x;
            let fg_alpha = valid_mask
                .map(|m| (m[idx] as f32 / 255.0).clamp(0.0, 1.0))
                .unwrap_or(1.0);
            let a = (ell_alpha * fg_alpha).clamp(0.0, 1.0);
            if a <= 0.02 {
                continue;
            }
            let p = idx * 4;
            let inv = 1.0 - a;
            dst_rgba[p] = (real_rgba[p] as f32 * a + dst_rgba[p] as f32 * inv) as u8;
            dst_rgba[p + 1] = (real_rgba[p + 1] as f32 * a + dst_rgba[p + 1] as f32 * inv) as u8;
            dst_rgba[p + 2] = (real_rgba[p + 2] as f32 * a + dst_rgba[p + 2] as f32 * inv) as u8;
            dst_rgba[p + 3] = 255;
            avatar_mask_out[idx] = avatar_mask_out[idx].max((a * 255.0) as u8);
        }
    }
}

/// 依使用者設定的 `outfit_scale` 以肩膀中心為基準縮放 AR 服裝／配件骨架尺寸
fn scale_outfit_pose(mut pose: AvatarPoseInput, outfit_scale: f32) -> AvatarPoseInput {
    let s = outfit_scale.clamp(0.6, 1.8);
    if (s - 1.0).abs() < 0.001 {
        return pose;
    }
    let sc = pose.shoulder_center_px.unwrap_or((320.0, 225.0));
    let scale_pt = |pt: Option<(f32, f32)>| -> Option<(f32, f32)> {
        pt.map(|(x, y)| (sc.0 + (x - sc.0) * s, sc.1 + (y - sc.1) * s))
    };
    pose.head_px = scale_pt(pose.head_px);
    pose.shoulder_left_px = scale_pt(pose.shoulder_left_px);
    pose.shoulder_right_px = scale_pt(pose.shoulder_right_px);
    pose.elbow_left_px = scale_pt(pose.elbow_left_px);
    pose.elbow_right_px = scale_pt(pose.elbow_right_px);
    pose.hand_left_px = scale_pt(pose.hand_left_px);
    pose.hand_right_px = scale_pt(pose.hand_right_px);
    pose.hip_center_px = scale_pt(pose.hip_center_px);
    pose.shoulder_width_px *= s;
    pose
}

/// 在「動態頭套＋AR 換裝」聯動模式下繪製模擬頸部與簡約軀幹／手臂底座，避免頭套與翅膀／配件懸空
fn draw_simulated_combo_body_base(rgba: &mut [u8], pose: &AvatarPoseInput) {
    let sc = pose.shoulder_center_px.unwrap_or((320.0, 225.0));
    let head = pose.head_px.unwrap_or((sc.0, sc.1 - 75.0));
    let sl = pose.shoulder_left_px.unwrap_or((sc.0 + 65.0, sc.1 + 6.0));
    let sr = pose.shoulder_right_px.unwrap_or((sc.0 - 65.0, sc.1 + 6.0));
    let hc = pose.hip_center_px.unwrap_or((sc.0, (sc.1 + 175.0).min(470.0)));
    let sw = pose.shoulder_width_px.max(90.0);

    // 繪製兩點間圓角連桿
    let draw_seg = |buf: &mut [u8], a: (f32, f32), b: (f32, f32), half_w: f32, fill: [u8; 3]| {
        let dx = b.0 - a.0;
        let dy = b.1 - a.1;
        let len = (dx * dx + dy * dy).sqrt().max(1.0);
        let nx = -dy / len * half_w;
        let ny = dx / len * half_w;
        draw_oriented_quad(
            buf,
            (a.0 + nx, a.1 + ny),
            (a.0 - nx, a.1 - ny),
            (b.0 - nx, b.1 - ny),
            (b.0 + nx, b.1 + ny),
            fill,
            [26, 32, 44],
            1.2,
        );
        draw_filled_circle(buf, a.0, a.1, half_w * 0.96, fill, 1.0);
        draw_filled_circle(buf, b.0, b.1, half_w * 0.96, fill, 1.0);
    };

    // 頸部連接桿
    draw_seg(rgba, head, sc, (sw * 0.13).clamp(9.0, 22.0), [68, 78, 98]);
    // 簡約模擬軀幹底座（使天使光翼／披風／外套等在無真人時仍保有完整人形）
    let torso_w = sw * 0.38;
    draw_oriented_quad(
        rgba,
        (sl.0, sl.1),
        (sr.0, sr.1),
        (hc.0 - torso_w * 0.72, hc.1),
        (hc.0 + torso_w * 0.72, hc.1),
        [44, 52, 68],
        [26, 32, 44],
        1.5,
    );
    let arm_r = (sw * 0.10).clamp(7.0, 17.0);
    if let Some(el) = pose.elbow_left_px {
        draw_seg(rgba, sl, el, arm_r, [56, 66, 86]);
        if let Some(hl) = pose.hand_left_px {
            draw_seg(rgba, el, hl, arm_r * 0.85, [68, 80, 104]);
        }
    }
    if let Some(er) = pose.elbow_right_px {
        draw_seg(rgba, sr, er, arm_r, [56, 66, 86]);
        if let Some(hr) = pose.hand_right_px {
            draw_seg(rgba, er, hr, arm_r * 0.85, [68, 80, 104]);
        }
    }
}

/// AR 虛擬換裝：🧥 男配裝（依參考圖拆解：灰黑無袖連帽背心＋淺灰袖管＋袋鼠口袋＋露指手套）
fn draw_outfit_male_rig(rgba: &mut [u8], pose: &AvatarPoseInput) {
    let sc = pose.shoulder_center_px.unwrap_or((320.0, 250.0));
    let sl = pose.shoulder_left_px.unwrap_or((390.0, 255.0));
    let sr = pose.shoulder_right_px.unwrap_or((250.0, 255.0));
    let el = pose.elbow_left_px.unwrap_or((410.0, 330.0));
    let er = pose.elbow_right_px.unwrap_or((230.0, 330.0));
    let hl = pose.hand_left_px.unwrap_or((420.0, 400.0));
    let hr = pose.hand_right_px.unwrap_or((220.0, 400.0));
    let sw = pose.shoulder_width_px.max(70.0);

    // 計算跟隨肩膀傾斜的軀幹四頂點（支援歪頭／傾斜／聳肩）
    let sx = sl.0 - sr.0;
    let sy = sl.1 - sr.1;
    let slen = (sx * sx + sy * sy).sqrt().max(1.0);
    let tx = sx / slen;
    let ty = sy / slen;
    // 垂直於肩線向下的軀幹軸
    let (dx, dy) = if -ty * 0.0 + tx >= 0.0 {
        (-ty, tx)
    } else {
        (ty, -tx)
    };
    let (down_x, down_y) = if dy >= 0.0 { (dx, dy) } else { (-dx, -dy) };

    let torso_h = sw * 1.25;
    let waist_c = pose
        .hip_center_px
        .unwrap_or((sc.0 + down_x * torso_h, sc.1 + down_y * torso_h));
    let half_top = sw * 0.56;
    let half_bot = sw * 0.52;

    let tl = (sc.0 - tx * half_top, sc.1 - ty * half_top - 10.0);
    let tr = (sc.0 + tx * half_top, sc.1 + ty * half_top - 10.0);
    let br = (waist_c.0 + tx * half_bot, waist_c.1 + ty * half_bot);
    let bl = (waist_c.0 - tx * half_bot, waist_c.1 - ty * half_bot);

    let border = [26, 28, 32];
    let vest_col = [96, 102, 110];
    let hem_col = [72, 76, 84];
    let sleeve_col = [206, 210, 216];
    let cuff_col = [164, 170, 178];

    // 1. 先畫兩側淺灰長袖上臂與前臂（隨真實關節旋轉）
    let arm_r0 = (sw * 0.16).max(12.0);
    let arm_r1 = (sw * 0.13).max(10.0);
    draw_oriented_sleeve(rgba, sl, el, arm_r0, arm_r1, sleeve_col, sleeve_col, border, false);
    draw_oriented_sleeve(rgba, sr, er, arm_r0, arm_r1, sleeve_col, sleeve_col, border, false);
    draw_oriented_sleeve(rgba, el, hl, arm_r1, arm_r1 * 0.82, sleeve_col, cuff_col, border, false);
    draw_oriented_sleeve(rgba, er, hr, arm_r1, arm_r1 * 0.82, sleeve_col, cuff_col, border, false);

    // 2. 無袖深灰連帽背心主體＋下擺羅紋
    draw_oriented_quad(rgba, tl, tr, br, bl, vest_col, border, 2.4);
    let hem_tl = (bl.0 - down_x * (torso_h * 0.11), bl.1 - down_y * (torso_h * 0.11));
    let hem_tr = (br.0 - down_x * (torso_h * 0.11), br.1 - down_y * (torso_h * 0.11));
    draw_oriented_quad(rgba, hem_tl, hem_tr, br, bl, hem_col, border, 2.0);

    // 3. 領口淺灰連帽兜＋抽繩＋袋鼠前口袋
    let hood_w = sw * 0.28;
    let hood_h = sw * 0.24;
    draw_filled_circle(rgba, sc.0, sc.1 - 6.0, hood_w, [196, 200, 206], 1.0);
    draw_filled_circle(rgba, sc.0, sc.1 + 2.0, hood_w * 0.72, [68, 72, 80], 1.0);
    draw_thick_segment(
        rgba,
        (sc.0 - sw * 0.08, sc.1 + 8.0),
        (sc.0 - sw * 0.09, sc.1 + hood_h * 1.45),
        2.2,
        [232, 236, 240],
        1.0,
    );
    draw_thick_segment(
        rgba,
        (sc.0 + sw * 0.08, sc.1 + 8.0),
        (sc.0 + sw * 0.09, sc.1 + hood_h * 1.45),
        2.2,
        [232, 236, 240],
        1.0,
    );
    // 袋鼠口袋
    let pk_y0 = sc.1 + down_y * (torso_h * 0.56);
    let pk_y1 = sc.1 + down_y * (torso_h * 0.84);
    let pk_cx = sc.0 + down_x * (torso_h * 0.70);
    draw_oriented_quad(
        rgba,
        (pk_cx - tx * (sw * 0.24), pk_y0 - ty * (sw * 0.24)),
        (pk_cx + tx * (sw * 0.24), pk_y0 + ty * (sw * 0.24)),
        (pk_cx + tx * (sw * 0.34), pk_y1 + ty * (sw * 0.34)),
        (pk_cx - tx * (sw * 0.34), pk_y1 - ty * (sw * 0.34)),
        [80, 86, 94],
        border,
        2.0,
    );

    // 4. 露指手套
    let glove_sz = (sw * 0.24).clamp(18.0, 44.0);
    draw_oriented_glove(rgba, el, hl, glove_sz, true);
    draw_oriented_glove(rgba, er, hr, glove_sz, true);
}

/// AR 虛擬換裝：🧥 女配裝（依參考圖拆解：立領戰術短版外套＋口袋臂章袖管＋束腰內搭＋戰術手套）
fn draw_outfit_female_rig(rgba: &mut [u8], pose: &AvatarPoseInput) {
    let sc = pose.shoulder_center_px.unwrap_or((320.0, 250.0));
    let sl = pose.shoulder_left_px.unwrap_or((385.0, 255.0));
    let sr = pose.shoulder_right_px.unwrap_or((255.0, 255.0));
    let el = pose.elbow_left_px.unwrap_or((405.0, 330.0));
    let er = pose.elbow_right_px.unwrap_or((235.0, 330.0));
    let hl = pose.hand_left_px.unwrap_or((415.0, 400.0));
    let hr = pose.hand_right_px.unwrap_or((225.0, 400.0));
    let sw = pose.shoulder_width_px.max(66.0);

    let sx = sl.0 - sr.0;
    let sy = sl.1 - sr.1;
    let slen = (sx * sx + sy * sy).sqrt().max(1.0);
    let tx = sx / slen;
    let ty = sy / slen;
    let (dx, dy) = (-ty, tx);
    let (down_x, down_y) = if dy >= 0.0 { (dx, dy) } else { (-dx, -dy) };

    let torso_h = sw * 1.25;
    let waist_c = pose
        .hip_center_px
        .unwrap_or((sc.0 + down_x * torso_h, sc.1 + down_y * torso_h));

    let border = [20, 22, 26];
    let jacket_col = [56, 60, 68];
    let sleeve_col = [64, 68, 76];
    let cuff_col = [42, 46, 52];
    let inner_top = [124, 130, 138];
    let bodysuit = [34, 38, 44];

    // 1. 兩側戰術袖管（上臂含口袋）＋戰術手套
    let arm_r0 = (sw * 0.145).max(11.0);
    let arm_r1 = (sw * 0.115).max(9.0);
    draw_oriented_sleeve(rgba, sl, el, arm_r0, arm_r1, sleeve_col, cuff_col, border, true);
    draw_oriented_sleeve(rgba, sr, er, arm_r0, arm_r1, sleeve_col, cuff_col, border, true);
    draw_oriented_sleeve(rgba, el, hl, arm_r1, arm_r1 * 0.80, sleeve_col, cuff_col, border, false);
    draw_oriented_sleeve(rgba, er, hr, arm_r1, arm_r1 * 0.80, sleeve_col, cuff_col, border, false);

    // 2. 內搭灰色上衣與黑色束腰連身衣（微收腰）
    let w_top = sw * 0.46;
    let w_mid = sw * 0.36;
    let w_bot = sw * 0.44;
    let mid_c = (sc.0 + down_x * (torso_h * 0.55), sc.1 + down_y * (torso_h * 0.55));
    draw_oriented_quad(
        rgba,
        (sc.0 - tx * w_top, sc.1 - ty * w_top),
        (sc.0 + tx * w_top, sc.1 + ty * w_top),
        (mid_c.0 + tx * w_mid, mid_c.1 + ty * w_mid),
        (mid_c.0 - tx * w_mid, mid_c.1 - ty * w_mid),
        inner_top,
        border,
        2.0,
    );
    draw_oriented_quad(
        rgba,
        (mid_c.0 - tx * w_mid, mid_c.1 - ty * w_mid),
        (mid_c.0 + tx * w_mid, mid_c.1 + ty * w_mid),
        (waist_c.0 + tx * w_bot, waist_c.1 + ty * w_bot),
        (waist_c.0 - tx * w_bot, waist_c.1 - ty * w_bot),
        bodysuit,
        border,
        2.0,
    );

    // 3. 短版立領戰術外套（覆蓋上半胸與雙肩＋中央拉鍊＋立領）
    let j_bot = (sc.0 + down_x * (torso_h * 0.42), sc.1 + down_y * (torso_h * 0.42));
    draw_oriented_quad(
        rgba,
        (sc.0 - tx * (sw * 0.52), sc.1 - ty * (sw * 0.52) - 8.0),
        (sc.0 + tx * (sw * 0.52), sc.1 + ty * (sw * 0.52) - 8.0),
        (j_bot.0 + tx * (sw * 0.48), j_bot.1 + ty * (sw * 0.48)),
        (j_bot.0 - tx * (sw * 0.48), j_bot.1 - ty * (sw * 0.48)),
        jacket_col,
        border,
        2.2,
    );
    // 高領＋拉鍊線
    draw_oriented_quad(
        rgba,
        (sc.0 - tx * (sw * 0.18), sc.1 - ty * (sw * 0.18) - 22.0),
        (sc.0 + tx * (sw * 0.18), sc.1 + ty * (sw * 0.18) - 22.0),
        (sc.0 + tx * (sw * 0.22), sc.1 + ty * (sw * 0.22) - 2.0),
        (sc.0 - tx * (sw * 0.22), sc.1 - ty * (sw * 0.22) - 2.0),
        cuff_col,
        border,
        1.8,
    );
    draw_thick_segment(
        rgba,
        (sc.0, sc.1 - 20.0),
        (sc.0 + down_x * (torso_h * 0.28), sc.1 + down_y * (torso_h * 0.28)),
        1.5,
        [148, 163, 184],
        0.9,
    );

    // 4. 黑色戰術全指手套
    let glove_sz = (sw * 0.22).clamp(16.0, 40.0);
    draw_oriented_glove(rgba, el, hl, glove_sz, false);
    draw_oriented_glove(rgba, er, hr, glove_sz, false);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 驗證各種輪廓材質變身、影分身、全身偶替身、AR 換裝與動態頭套渲染管線不會溢位或崩潰
    #[test]
    fn test_avatar_silhouette_and_head_masks() {
        let mut proc = AvatarProcessor::new();
        let mut frame = vec![90u8; VCAM_WIDTH * VCAM_HEIGHT * 4];
        let bg = vec![30u8; VCAM_WIDTH * VCAM_HEIGHT * 4];
        let mut mask = vec![0u8; VCAM_WIDTH * VCAM_HEIGHT];
        for y in 120..420 {
            for x in 220..420 {
                mask[y * VCAM_WIDTH + x] = 255;
            }
        }
        let pose = AvatarPoseInput {
            head_px: Some((320.0, 150.0)),
            shoulder_width_px: 150.0,
            ..Default::default()
        };

        for &(mat, _) in SilhouetteMaterial::all_with_labels() {
            let settings = AvatarSettings {
                enabled: true,
                silhouette_material: mat,
                head_mask: HeadMaskKind::Cat,
                outfit: OutfitOverlayKind::AngelWings,
                enable_clones: true,
                ..Default::default()
            };
            proc.apply_in_place(
                &mut frame,
                Some(&mask),
                Some(&bg),
                pose,
                Some("✌️ 剪刀手"),
                &settings,
            );
        }

        for &(fb, _) in FullBodyAvatarKind::all_with_labels() {
            let settings = AvatarSettings {
                enabled: true,
                full_body_avatar: fb,
                ..Default::default()
            };
            proc.apply_in_place(&mut frame, Some(&mask), Some(&bg), pose, Some("👍 按讚"), &settings);
        }

        for &(of, _) in OutfitOverlayKind::all_with_labels() {
            let settings = AvatarSettings {
                enabled: true,
                outfit: of,
                ..Default::default()
            };
            proc.apply_in_place(&mut frame, Some(&mask), Some(&bg), pose, None, &settings);
            assert!(proc.active_silhouette_mask().is_none());
        }

        // 驗證「動態頭套＋AR 換裝」聯動模式：清除真人像素並產出模擬替身輪廓遮罩
        frame.fill(90);
        let combo_settings = AvatarSettings {
            enabled: true,
            head_mask: HeadMaskKind::Cat,
            outfit: OutfitOverlayKind::MaleOutfit,
            ..Default::default()
        };
        assert!(!AvatarProcessor::needs_fg_mask(&combo_settings));
        proc.apply_in_place(&mut frame, Some(&mask), Some(&bg), pose, None, &combo_settings);
        assert!(proc.active_silhouette_mask().is_some());
        assert_eq!(&frame[0..4], &bg[0..4]);

        assert_eq!(frame.len(), VCAM_WIDTH * VCAM_HEIGHT * 4);
    }
}
