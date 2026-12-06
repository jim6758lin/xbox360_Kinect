//! 純 Rust ONNX Runtime AI 視覺引擎（高精度 MODNet 人像去背 + MoveNet 2D 骨架姿態估計）
//!
//! 支援 Windows DirectML GPU 硬體加速（自動降階至 CPU）：
//! 1. **高精度 AI 人像去背**（優先載入 `modnet_portrait.onnx` 384×288 4:3 專業人像摳圖，
//!    若無則自動退回輕量 `selfie_segmentation.onnx`）：免拍空白背景即時產生細緻髮絲級前景遮罩。
//! 2. **AI 骨架追蹤**（`movenet_lightning.onnx`）：將 17 個 2D 人體關鍵點換算為 `SkeletonSnapshot`，
//!    無縫沿用 `gestures.rs` 內建動態手勢、發光長劍追蹤與自訂姿勢錄製功能。

use crate::avatar::AvatarPoseInput;
use crate::kinect::{SkeletonSnapshot, Vector4};
use kinect_vcam_ipc::{VCAM_HEIGHT, VCAM_WIDTH};
use ort::environment::Environment;
use ort::ep;
use ort::session::Session;
use ort::value::Tensor;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const MODNET_W: usize = 384;
const MODNET_H: usize = 288;
const SELFIE_W: usize = 256;
const SELFIE_H: usize = 256;
const POSE_W: usize = 192;
const POSE_H: usize = 192;
const HAND_W: usize = 224;
const HAND_H: usize = 224;
const FACE_W: usize = 256;
const FACE_H: usize = 256;
const KINECT_FOCAL_PX: f32 = 531.15;

/// MediaPipe 478 點臉部關鍵點表情分析結果（左／右眼開合、張嘴、微笑、挑眉與精準臉部範圍）
#[derive(Debug, Clone)]
pub struct FaceExpressionAnalysis {
    pub expression_name: &'static str,
    pub left_eye_open: f32,
    pub right_eye_open: f32,
    pub mouth_open: f32,
    pub smile_ratio: f32,
    pub brow_raise: f32,
    pub confidence: f32,
    /// 臉部幾何中心（640×480 像素座標，取自額頭與下巴／左右臉頰中點）
    pub face_center_px: (f32, f32),
    /// 建議頭部裁切水平半徑（含雙耳與側髮）
    pub face_rx_px: f32,
    /// 建議頭部裁切垂直半徑（含頭頂與下巴）
    pub face_ry_px: f32,
    /// 下巴底端 Y 座標（640×480 像素座標）
    pub chin_y_px: f32,
}

/// 21 點手部骨架分析結果（含 5 指關節彎曲角度、指尖到手腕距離與辨識手勢）
#[derive(Debug, Clone)]
pub struct HandAnalysis {
    pub confidence: f32,
    /// 拇指、食指、中指、無名指、小指關節彎曲角度（度，180°=伸直，越小越彎曲）
    pub finger_angles_deg: [f32; 5],
    /// 各指尖到手腕 (0) 的距離相對於掌心基準 (0->9) 的比值
    pub tip_to_wrist_ratio: [f32; 5],
    /// 各指尖到手腕 (0) 的畫面像素距離
    pub tip_to_wrist_px: [f32; 5],
    /// 拇指指尖 (4) 與食指指尖 (8) 相對掌心基準的距離比
    pub thumb_index_gap_ratio: f32,
    /// 判斷出的靜態手指手勢名稱（原始單幀判斷，尚未套用滯回／多數決平滑）
    pub gesture_name: &'static str,
    /// 握拳分數（0.0 ~ 1.0，越大越接近握拳；由五指彎曲度與指尖距離正規化而來）
    pub fist_score: f32,
    /// 張開手掌分數（0.0 ~ 1.0，越大越接近張開手掌）
    pub open_score: f32,
    /// 實際手掌／拳頭中心（中指根部關鍵點 9）於 640×480 畫面中的像素座標
    pub palm_center_px: (f32, f32),
    /// 實際偵測到的伸展手指指尖聚合座標（看不到手指時為 `None`，僅供顯示用途；
    /// 九宮格觸發請一律使用 `palm_center_px`，否則握拳時會沒有座標）
    pub finger_anchor_px: Option<(f32, f32)>,
    /// 21 點手部關鍵點於 640×480 畫面中的像素座標（供診斷疊加層繪製）
    pub landmarks_px: [[f32; 2]; 21],
    /// 本次推論實際使用的 ROI 裁切框（中心、邊長，畫面像素）供診斷疊加層繪製
    pub roi: ((f32, f32), f32),
    /// 掌長（手腕 → 中指根部，像素），作為下一幀自適應裁切框的尺寸提示
    pub palm_len_px: f32,
}

/// 雙手／手臂即時姿勢分析結果（高舉、90°、小於45°、碰頭與關節角度／距離）
#[derive(Debug, Clone)]
pub struct ArmPoseAnalysis {
    pub left_elbow_deg: f32,
    pub right_elbow_deg: f32,
    pub dist_left_head_m: f32,
    pub dist_right_head_m: f32,
    pub hand_span_m: f32,
    pub summary: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SegModelKind {
    ModNet,
    SelfieSeg,
}

/// AI 視覺推論引擎（封裝人像去背與骨架偵測兩個 ONNX Session 與可重用緩衝區）
pub struct AiVisionEngine {
    _env: Option<Environment>,
    seg_session: Option<Session>,
    seg_kind: Option<SegModelKind>,
    pose_session: Option<Session>,
    hand_session: Option<Session>,
    face_session: Option<Session>,
    seg_input_buf: Vec<f32>,
    pose_input_buf: Vec<u8>,
    hand_input_buf: Vec<f32>,
    face_input_buf: Vec<f32>,
    seg_small_mask: Vec<f32>,
    last_head_box: Option<((f32, f32), f32)>,
    last_avatar_pose: AvatarPoseInput,
}

/// 全域共用的 ONNX Runtime 環境（ONNX Runtime 每個程序只允許建立一次環境，
/// 擷取主執行緒與獨立手部推論執行緒必須共用同一個 `Environment`）
static GLOBAL_ENV: OnceLock<Environment> = OnceLock::new();

/// 取得（或首次建立）全域 ONNX Runtime 環境（優先啟用 DirectML GPU 加速，失敗則退回 CPU）
fn global_env() -> Option<Environment> {
    if let Some(env) = GLOBAL_ENV.get() {
        return Some(env.clone());
    }
    let built = ort::init()
        .with_name("kinect_studio_ai")
        .with_execution_providers([ep::DirectML::default().build()])
        .build()
        .or_else(|_| ort::init().with_name("kinect_studio_ai").build());
    if let Ok(env) = built {
        let _ = GLOBAL_ENV.set(env);
    }
    // 無論是自己建立成功或另一執行緒已抢先建立，一律回傳目前全域環境
    GLOBAL_ENV.get().cloned()
}

impl AiVisionEngine {
    /// 自動搜尋執行檔旁或工作目錄下的 `models/` 資料夾並載入 ONNX 模型（優先啟用 DirectML GPU 加速）
    pub fn load_default() -> Self {
        Self::load_models(true)
    }

    /// 載入除 21 點手部模型之外的所有模型（手部推論已改由獨立執行緒負責，
    /// 擷取主引擎若再載入一次只會白白浪費一份記憶體）
    pub fn load_default_without_hand() -> Self {
        Self::load_models(false)
    }

    /// 依 `with_hand` 決定是否載入手部模型，載入所有可用的 ONNX 模型（內部共用實作）
    fn load_models(with_hand: bool) -> Self {
        let env = global_env();

        let model_dir = find_models_dir();
        let modnet_path = model_dir.as_ref().map(|d| d.join("modnet_portrait.onnx"));
        let selfie_path = model_dir
            .as_ref()
            .map(|d| d.join("selfie_segmentation.onnx"));
        let pose_path = model_dir.as_ref().map(|d| d.join("movenet_lightning.onnx"));
        let hand_path = if with_hand {
            model_dir.as_ref().map(|d| d.join("hand_landmark.onnx"))
        } else {
            None
        };
        let face_path = model_dir.as_ref().map(|d| d.join("face_landmark.onnx"));

        let mut seg_kind = None;
        let seg_session = env.as_ref().and_then(|e| {
            if let Some(p) = modnet_path.as_deref().filter(|p| p.exists()) {
                if let Some(sess) = build_session(e, p) {
                    seg_kind = Some(SegModelKind::ModNet);
                    return Some(sess);
                }
            }
            if let Some(p) = selfie_path.as_deref().filter(|p| p.exists()) {
                if let Some(sess) = build_session(e, p) {
                    seg_kind = Some(SegModelKind::SelfieSeg);
                    return Some(sess);
                }
            }
            None
        });

        let pose_session = env.as_ref().and_then(|e| {
            let p = pose_path.as_deref().filter(|p| p.exists())?;
            build_session(e, p)
        });
        let hand_session = env.as_ref().and_then(|e| {
            let p = hand_path.as_deref().filter(|p| p.exists())?;
            build_session(e, p)
        });
        let face_session = env.as_ref().and_then(|e| {
            let p = face_path.as_deref().filter(|p| p.exists())?;
            build_session(e, p)
        });

        let (seg_w, seg_h) = match seg_kind {
            Some(SegModelKind::ModNet) => (MODNET_W, MODNET_H),
            _ => (SELFIE_W, SELFIE_H),
        };

        Self {
            _env: env,
            seg_session,
            seg_kind,
            pose_session,
            hand_session,
            face_session,
            seg_input_buf: vec![0.0f32; 3 * seg_h * seg_w],
            pose_input_buf: vec![0u8; POSE_H * POSE_W * 4],
            hand_input_buf: vec![0.0f32; HAND_H * HAND_W * 3],
            face_input_buf: vec![0.0f32; FACE_H * FACE_W * 3],
            seg_small_mask: vec![0.0f32; seg_h * seg_w],
            last_head_box: None,
            last_avatar_pose: AvatarPoseInput::default(),
        }
    }

    /// 僅載入 21 點手部模型（供獨立手部推論執行緒使用，
    /// 與擷取主執行緒共用同一個全域 ONNX 環境，避免重複載入去背／骨架／臉部模型浪費記憶體）
    pub fn load_hand_only() -> Self {
        let env = global_env();
        let hand_session = find_models_dir().and_then(|dir| {
            let p = dir.join("hand_landmark.onnx");
            if p.exists() {
                env.as_ref().and_then(|e| build_session(e, &p))
            } else {
                None
            }
        });

        Self {
            _env: env,
            seg_session: None,
            seg_kind: None,
            pose_session: None,
            hand_session,
            face_session: None,
            seg_input_buf: Vec::new(),
            pose_input_buf: Vec::new(),
            hand_input_buf: vec![0.0f32; HAND_H * HAND_W * 3],
            face_input_buf: Vec::new(),
            seg_small_mask: Vec::new(),
            last_head_box: None,
            last_avatar_pose: AvatarPoseInput::default(),
        }
    }

    /// 磁碟上是否存在可用的 21 點手部模型（供判斷是否需啟動獨立手部推論執行緒）
    pub fn hand_model_available() -> bool {
        find_models_dir().is_some_and(|d| d.join("hand_landmark.onnx").exists())
    }

    /// 取得最近一次 MoveNet 推論出的臉部中心與肩寬（不依賴手腕是否入鏡，供動態頭套精準定位）
    pub fn latest_head_box(&self) -> Option<((f32, f32), f32)> {
        self.last_head_box
    }

    /// 取得最近一次 MoveNet 逐關節獨立追蹤的 2D 虛擬角色骨架（即使單手未入鏡仍即時跟隨其餘關節）
    pub fn latest_avatar_pose(&self) -> AvatarPoseInput {
        self.last_avatar_pose
    }

    /// 是否已成功載入 AI 人像去背模型
    pub fn has_segmentation(&self) -> bool {
        self.seg_session.is_some()
    }

    /// 回傳目前啟用的去背模型名稱
    pub fn seg_model_label(&self) -> &'static str {
        match self.seg_kind {
            Some(SegModelKind::ModNet) => "MODNet 高精度人像摳圖",
            Some(SegModelKind::SelfieSeg) => "SelfieSeg 輕量去背",
            None => "未載入",
        }
    }

    /// 是否已成功載入 AI 骨架偵測模型
    pub fn has_pose(&self) -> bool {
        self.pose_session.is_some()
    }

    /// 是否已成功載入 21 點手部／手指關節偵測模型
    pub fn has_hand_landmarks(&self) -> bool {
        self.hand_session.is_some()
    }

    /// 是否已成功載入 MediaPipe 478 點臉部表情偵測模型
    pub fn has_face_landmarks(&self) -> bool {
        self.face_session.is_some()
    }

    /// 執行 AI 人像去背推論，輸出 640×480 前景遮罩（0 = 背景, 255 = 人物）
    pub fn segment_foreground(&mut self, rgba: &[u8], out_mask: &mut Vec<u8>) -> bool {
        let Some(session) = self.seg_session.as_mut() else {
            return false;
        };
        let Some(kind) = self.seg_kind else {
            return false;
        };
        if rgba.len() != VCAM_WIDTH * VCAM_HEIGHT * 4 {
            return false;
        }

        let (seg_w, seg_h, is_modnet) = match kind {
            SegModelKind::ModNet => (MODNET_W, MODNET_H, true),
            SegModelKind::SelfieSeg => (SELFIE_W, SELFIE_H, false),
        };

        // 1. 雙線性縮放並轉為 NCHW Float32（MODNet 使用 [-1, 1] 正規化，SelfieSeg 使用 [0, 1]）
        let plane = seg_w * seg_h;
        for dy in 0..seg_h {
            let sy_f = (dy as f32 + 0.5) * (VCAM_HEIGHT as f32 / seg_h as f32) - 0.5;
            let sy0 = (sy_f.floor().max(0.0) as usize).min(VCAM_HEIGHT - 1);
            let sy1 = (sy0 + 1).min(VCAM_HEIGHT - 1);
            let fy = (sy_f - sy0 as f32).clamp(0.0, 1.0);
            for dx in 0..seg_w {
                let sx_f = (dx as f32 + 0.5) * (VCAM_WIDTH as f32 / seg_w as f32) - 0.5;
                let sx0 = (sx_f.floor().max(0.0) as usize).min(VCAM_WIDTH - 1);
                let sx1 = (sx0 + 1).min(VCAM_WIDTH - 1);
                let fx = (sx_f - sx0 as f32).clamp(0.0, 1.0);

                let i00 = (sy0 * VCAM_WIDTH + sx0) * 4;
                let i10 = (sy0 * VCAM_WIDTH + sx1) * 4;
                let i01 = (sy1 * VCAM_WIDTH + sx0) * 4;
                let i11 = (sy1 * VCAM_WIDTH + sx1) * 4;

                let w00 = (1.0 - fx) * (1.0 - fy);
                let w10 = fx * (1.0 - fy);
                let w01 = (1.0 - fx) * fy;
                let w11 = fx * fy;

                let dst_idx = dy * seg_w + dx;
                for c in 0..3 {
                    let v = rgba[i00 + c] as f32 * w00
                        + rgba[i10 + c] as f32 * w10
                        + rgba[i01 + c] as f32 * w01
                        + rgba[i11 + c] as f32 * w11;
                    self.seg_input_buf[c * plane + dst_idx] = if is_modnet {
                        v * (1.0 / 127.5) - 1.0
                    } else {
                        v * (1.0 / 255.0)
                    };
                }
            }
        }

        // 2. 執行 ONNX 推論
        let Ok(input_tensor) =
            Tensor::from_array(([1usize, 3, seg_h, seg_w], self.seg_input_buf.clone()))
        else {
            return false;
        };
        let Ok(outputs) = session.run(ort::inputs![input_tensor]) else {
            return false;
        };
        let Ok((_, raw_mask)) = outputs[0].try_extract_tensor::<f32>() else {
            return false;
        };
        if raw_mask.len() < plane {
            return false;
        }

        // 3. 將輸出機率／Alpha 遮罩整理為 [0.0, 1.0] 並雙線性放大回 640x480
        for (dst, &v) in self.seg_small_mask.iter_mut().zip(raw_mask.iter()) {
            if is_modnet {
                *dst = v.clamp(0.0, 1.0);
            } else {
                let prob = if !(0.0..=1.0).contains(&v) {
                    1.0 / (1.0 + (-v).exp())
                } else {
                    v
                };
                let t = ((prob - 0.38) / 0.38).clamp(0.0, 1.0);
                *dst = t * t * (3.0 - 2.0 * t);
            }
        }

        out_mask.resize(VCAM_WIDTH * VCAM_HEIGHT, 0);
        for y in 0..VCAM_HEIGHT {
            let my_f = (y as f32 + 0.5) * (seg_h as f32 / VCAM_HEIGHT as f32) - 0.5;
            let my0 = (my_f.floor().max(0.0) as usize).min(seg_h - 1);
            let my1 = (my0 + 1).min(seg_h - 1);
            let fy = (my_f - my0 as f32).clamp(0.0, 1.0);
            for x in 0..VCAM_WIDTH {
                let mx_f = (x as f32 + 0.5) * (seg_w as f32 / VCAM_WIDTH as f32) - 0.5;
                let mx0 = (mx_f.floor().max(0.0) as usize).min(seg_w - 1);
                let mx1 = (mx0 + 1).min(seg_w - 1);
                let fx = (mx_f - mx0 as f32).clamp(0.0, 1.0);

                let m00 = self.seg_small_mask[my0 * seg_w + mx0];
                let m10 = self.seg_small_mask[my0 * seg_w + mx1];
                let m01 = self.seg_small_mask[my1 * seg_w + mx0];
                let m11 = self.seg_small_mask[my1 * seg_w + mx1];

                let m = m00 * (1.0 - fx) * (1.0 - fy)
                    + m10 * fx * (1.0 - fy)
                    + m01 * (1.0 - fx) * fy
                    + m11 * fx * fy;
                out_mask[y * VCAM_WIDTH + x] = (m * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
        true
    }

    /// 執行 MoveNet 2D 骨架推論，並轉換為與 Kinect 相容的 `SkeletonSnapshot`
    ///
    /// `mirror_horizontal` 必須與輸入 `rgba` 畫面是否已鏡像一致，以確保左右手與長劍投影對齊。
    pub fn estimate_skeleton(
        &mut self,
        rgba: &[u8],
        mirror_horizontal: bool,
    ) -> Option<SkeletonSnapshot> {
        let session = self.pose_session.as_mut()?;
        if rgba.len() != VCAM_WIDTH * VCAM_HEIGHT * 4 {
            return None;
        }

        // 1. 縮放 640x480 RGBA 至 192x192 RGBA8（MoveNet-web 直接吃 Uint8 [-1, 192, 192, 4]）
        for dy in 0..POSE_H {
            let sy = ((dy * VCAM_HEIGHT) / POSE_H).min(VCAM_HEIGHT - 1);
            for dx in 0..POSE_W {
                let sx = ((dx * VCAM_WIDTH) / POSE_W).min(VCAM_WIDTH - 1);
                let src_idx = (sy * VCAM_WIDTH + sx) * 4;
                let dst_idx = (dy * POSE_W + dx) * 4;
                self.pose_input_buf[dst_idx..dst_idx + 4]
                    .copy_from_slice(&rgba[src_idx..src_idx + 4]);
            }
        }

        // 2. 執行 ONNX 推論，輸出 shape = [1, 1, 17, 3] (y_norm, x_norm, score)
        let input_tensor =
            Tensor::from_array(([1usize, POSE_H, POSE_W, 4], self.pose_input_buf.clone())).ok()?;
        let outputs = session.run(ort::inputs![input_tensor]).ok()?;
        let (_, kps) = outputs[0].try_extract_tensor::<f32>().ok()?;
        if kps.len() < 17 * 3 {
            return None;
        }

        let kp = |idx: usize| -> (f32, f32, f32) {
            let base = idx * 3;
            (
                kps[base + 1] * VCAM_WIDTH as f32,
                kps[base] * VCAM_HEIGHT as f32,
                kps[base + 2],
            )
        };

        let (idx_sl, idx_sr, idx_el, idx_er, idx_wl, idx_wr) = if mirror_horizontal {
            (6, 5, 8, 7, 10, 9)
        } else {
            (5, 6, 7, 8, 9, 10)
        };

        let nose = kp(0);
        let eye_l = kp(1);
        let eye_r = kp(2);
        let ear_l = kp(3);
        let ear_r = kp(4);
        let sl = kp(idx_sl);
        let sr = kp(idx_sr);
        let el = kp(idx_el);
        let er = kp(idx_er);
        let wl = kp(idx_wl);
        let wr = kp(idx_wr);
        let hip_l = kp(11);
        let hip_r = kp(12);

        // 逐關節獨立擷取 2D 座標（不因單側手腕未入鏡而整組放棄，並以眼睛/耳朵/鼻樑幾何置中臉部）
        let sw = if sl.2 >= 0.16 && sr.2 >= 0.16 {
            ((sl.0 - sr.0).powi(2) + (sl.1 - sr.1).powi(2))
                .sqrt()
                .max(50.0)
        } else {
            140.0
        };
        let sc_px = if sl.2 >= 0.16 && sr.2 >= 0.16 {
            Some(((sl.0 + sr.0) * 0.5, (sl.1 + sr.1) * 0.5))
        } else {
            None
        };
        let head_center_px = if nose.2 >= 0.18 {
            // 若偵測到雙眼/雙耳與鼻樑，將中心落在鼻樑略下方（完整覆蓋額頭～下巴）
            let base_y = if eye_l.2 >= 0.20 && eye_r.2 >= 0.20 {
                let eye_y = (eye_l.1 + eye_r.1) * 0.5;
                let eye_to_nose = (nose.1 - eye_y).max(6.0);
                nose.1 + eye_to_nose * 0.45
            } else if let Some(sc) = sc_px {
                nose.1 + (sc.1 - nose.1).max(20.0) * 0.16
            } else {
                nose.1 + sw * 0.10
            };
            let base_x = if ear_l.2 >= 0.20 && ear_r.2 >= 0.20 {
                nose.0 * 0.6 + ((ear_l.0 + ear_r.0) * 0.5) * 0.4
            } else {
                nose.0
            };
            Some((base_x, base_y))
        } else {
            None
        };

        self.last_head_box = head_center_px.map(|hp| (hp, sw));
        let hip_center_px = if hip_l.2 >= 0.16 && hip_r.2 >= 0.16 {
            Some(((hip_l.0 + hip_r.0) * 0.5, (hip_l.1 + hip_r.1) * 0.5))
        } else {
            None
        };
        self.last_avatar_pose = AvatarPoseInput {
            head_px: head_center_px,
            shoulder_center_px: sc_px,
            shoulder_left_px: (sl.2 >= 0.16).then_some((sl.0, sl.1)),
            shoulder_right_px: (sr.2 >= 0.16).then_some((sr.0, sr.1)),
            elbow_left_px: (el.2 >= 0.16).then_some((el.0, el.1)),
            elbow_right_px: (er.2 >= 0.16).then_some((er.0, er.1)),
            hand_left_px: (wl.2 >= 0.16).then_some((wl.0, wl.1)),
            hand_right_px: (wr.2 >= 0.16).then_some((wr.0, wr.1)),
            hip_center_px,
            shoulder_width_px: sw,
        };

        if nose.2 < 0.22
            || sl.2 < 0.22
            || sr.2 < 0.22
            || el.2 < 0.20
            || er.2 < 0.20
            || wl.2 < 0.26
            || wr.2 < 0.26
        {
            return None;
        }

        let shoulder_px = ((sl.0 - sr.0).powi(2) + (sl.1 - sr.1).powi(2))
            .sqrt()
            .max(40.0);
        let z_est = (0.38 * KINECT_FOCAL_PX / shoulder_px).clamp(0.85, 3.2);

        let to_vec4 = |px: f32, py: f32| -> Vector4 {
            let raw_x = if mirror_horizontal {
                (VCAM_WIDTH as f32 - 1.0) - px
            } else {
                px
            };
            Vector4 {
                x: ((raw_x - 320.0) / KINECT_FOCAL_PX) * z_est,
                y: ((240.0 - py) / KINECT_FOCAL_PX) * z_est,
                z: z_est,
                w: 1.0,
            }
        };

        let sc_px = ((sl.0 + sr.0) * 0.5, (sl.1 + sr.1) * 0.5);

        Some(SkeletonSnapshot {
            head: to_vec4(nose.0, nose.1),
            shoulder_center: to_vec4(sc_px.0, sc_px.1),
            shoulder_left: to_vec4(sl.0, sl.1),
            shoulder_right: to_vec4(sr.0, sr.1),
            elbow_left: to_vec4(el.0, el.1),
            elbow_right: to_vec4(er.0, er.1),
            hand_left: to_vec4(wl.0, wl.1),
            hand_right: to_vec4(wr.0, wr.1),
        })
    }

    /// 計算手部 ROI 裁切框中心與邊長（供推論與預覽診斷候選框共用，確保顯示與實際取樣完全一致）
    pub fn compute_hand_roi_box(
        hand_px: (f32, f32),
        elbow_px: Option<(f32, f32)>,
        size_hint_px: Option<f32>,
    ) -> ((f32, f32), f32) {
        // 依前臂指向將裁切中心往指尖方向推進（避免肘關節被納入裁切框內而誤抓手肘）
        let (cx, cy) = if let Some((ex, ey)) = elbow_px {
            let dx = hand_px.0 - ex;
            let dy = hand_px.1 - ey;
            let arm_len = (dx * dx + dy * dy).sqrt();
            if arm_len >= 20.0 {
                let shift = (arm_len * 0.32).clamp(16.0, 36.0);
                (
                    hand_px.0 + (dx / arm_len) * shift,
                    hand_px.1 + (dy / arm_len) * shift,
                )
            } else {
                (hand_px.0, hand_px.1 - 18.0)
            }
        } else {
            (hand_px.0, hand_px.1 - 18.0)
        };

        // 自適應裁切邊長：上一幀掌長提示 → 前臂長估算 → 固定預設值
        let forearm_len = elbow_px
            .map(|(ex, ey)| ((hand_px.0 - ex).powi(2) + (hand_px.1 - ey).powi(2)).sqrt())
            .unwrap_or(0.0);
        let base = if let Some(pl) = size_hint_px.filter(|pl| *pl >= 8.0) {
            pl * 3.3
        } else if forearm_len >= 20.0 {
            forearm_len * 1.25
        } else {
            136.0
        }
        .clamp(96.0, 240.0);

        let half = base * 0.5;
        let clamped_cx = cx.clamp(half, VCAM_WIDTH as f32 - half);
        let clamped_cy = cy.clamp(half, VCAM_HEIGHT as f32 - half);
        ((clamped_cx, clamped_cy), base)
    }

    /// 針對手腕／手掌周圍 ROI 執行 21 點手部關鍵點推論，計算手指關節彎曲角度與指尖到手腕距離
    ///
    /// 裁切框邊長會自適應手部大小（優先取上一幀掌長 × 3.3，其次以前臂長估算，
    /// 最後退回固定 136px，範圍限制 96 ~ 240px）；首次推論失敗（信心不足或幾何不符）時，
    /// 再以放大 1.4 倍的裁切框重試一次，解決「手指被裁出框外」導致的誤判。
    pub fn analyze_hand_roi(
        &mut self,
        rgba: &[u8],
        hand_px: (f32, f32),
        elbow_px: Option<(f32, f32)>,
        size_hint_px: Option<f32>,
    ) -> Option<HandAnalysis> {
        if self.hand_session.is_none() || rgba.len() != VCAM_WIDTH * VCAM_HEIGHT * 4 {
            return None;
        }

        let ((cx, cy), base) = Self::compute_hand_roi_box(hand_px, elbow_px, size_hint_px);
        let retry = (base * 1.4).clamp(96.0, 240.0);

        if let Some(ha) = self.run_hand_inference(rgba, cx, cy, base, hand_px, elbow_px) {
            return Some(ha);
        }
        // 首次失敗且放大框確實不同時才重試，避免重複推論浪費時間
        if (retry - base).abs() > 1.0 {
            self.run_hand_inference(rgba, cx, cy, retry, hand_px, elbow_px)
        } else {
            None
        }
    }

    /// 以指定裁切框執行一次 21 點手部推論並產出分析結果（信心或幾何驗證失敗時回傳 `None`）
    fn run_hand_inference(
        &mut self,
        rgba: &[u8],
        cx: f32,
        cy: f32,
        box_size: f32,
        hand_px: (f32, f32),
        elbow_px: Option<(f32, f32)>,
    ) -> Option<HandAnalysis> {
        let session = self.hand_session.as_mut()?;
        let half = box_size * 0.5;
        let x0 = (cx - half).clamp(0.0, VCAM_WIDTH as f32 - box_size);
        let y0 = (cy - half).clamp(0.0, VCAM_HEIGHT as f32 - box_size);

        Self::crop_roi_bilinear_nhwc(rgba, x0, y0, box_size, HAND_W, HAND_H, &mut self.hand_input_buf);

        let input_tensor =
            Tensor::from_array(([1usize, HAND_H, HAND_W, 3], self.hand_input_buf.clone())).ok()?;
        let outputs = session.run(ort::inputs![input_tensor]).ok()?;
        let (_, lm_raw) = outputs[0].try_extract_tensor::<f32>().ok()?;
        let (_, conf_raw) = outputs[1].try_extract_tensor::<f32>().ok()?;
        if lm_raw.len() < 21 * 3 || conf_raw.is_empty() {
            return None;
        }
        let confidence = conf_raw[0];
        if confidence < 0.32 {
            return None;
        }

        let pt = |idx: usize| -> [f32; 3] {
            let b = idx * 3;
            [lm_raw[b], lm_raw[b + 1], lm_raw[b + 2]]
        };
        let wrist = pt(0);
        let mid_mcp = pt(9);
        let palm_len = dist3(wrist, mid_mcp).max(12.0);
        let px_scale = box_size / HAND_W as f32;
        let wrist_px = (x0 + wrist[0] * px_scale, y0 + wrist[1] * px_scale);
        let palm_center_px = (
            (x0 + mid_mcp[0] * px_scale).clamp(0.0, VCAM_WIDTH as f32 - 1.0),
            (y0 + mid_mcp[1] * px_scale).clamp(0.0, VCAM_HEIGHT as f32 - 1.0),
        );
        if !is_valid_palm_geometry(hand_px, elbow_px, wrist_px, palm_center_px) {
            return None;
        }

        // 計算五指關節彎曲角度（180° = 伸直，越小代表指節越彎曲）
        let finger_angles_deg = [
            joint_angle_deg(pt(1), pt(2), pt(3)).min(joint_angle_deg(pt(2), pt(3), pt(4))),
            joint_angle_deg(pt(5), pt(6), pt(7)).min(joint_angle_deg(pt(6), pt(7), pt(8))),
            joint_angle_deg(pt(9), pt(10), pt(11)).min(joint_angle_deg(pt(10), pt(11), pt(12))),
            joint_angle_deg(pt(13), pt(14), pt(15)).min(joint_angle_deg(pt(14), pt(15), pt(16))),
            joint_angle_deg(pt(17), pt(18), pt(19)).min(joint_angle_deg(pt(18), pt(19), pt(20))),
        ];

        // 計算五指指尖 (4, 8, 12, 16, 20) 到手腕 (0) 的正規化距離與畫面像素距離
        let tip_indices = [4usize, 8, 12, 16, 20];
        let mut tip_to_wrist_ratio = [0.0f32; 5];
        let mut tip_to_wrist_px = [0.0f32; 5];
        for (i, &tip_idx) in tip_indices.iter().enumerate() {
            let d = dist3(pt(tip_idx), wrist);
            tip_to_wrist_ratio[i] = d / palm_len;
            tip_to_wrist_px[i] = d * px_scale;
        }

        let thumb_index_gap_ratio = dist3(pt(4), pt(8)) / palm_len;
        let thumb_tip = pt(4);
        let thumb_mcp = pt(2);
        let thumb_up = thumb_tip[1] < thumb_mcp[1] - 12.0 && thumb_tip[1] < pt(5)[1];
        let thumb_down = thumb_tip[1] > thumb_mcp[1] + 12.0 && thumb_tip[1] > pt(17)[1];

        // 計算握拳／張開手掌連續分數（供滯回與多數決平滑使用），再以規則判斷原始手勢名稱
        let (fist_score, open_score) =
            compute_fist_open_scores(&finger_angles_deg, &tip_to_wrist_ratio);
        let gesture_name = classify_finger_gesture(
            &finger_angles_deg,
            &tip_to_wrist_ratio,
            thumb_index_gap_ratio,
            thumb_up,
            thumb_down,
        );

        let finger_anchor_px = compute_finger_anchor_px(
            &pt,
            &finger_angles_deg,
            &tip_to_wrist_ratio,
            x0,
            y0,
            px_scale,
        );

        // 21 點關鍵點轉為畫面像素座標（供診斷疊加層繪製）
        let mut landmarks_px = [[0.0f32; 2]; 21];
        for (i, lm) in landmarks_px.iter_mut().enumerate() {
            let p = pt(i);
            *lm = [x0 + p[0] * px_scale, y0 + p[1] * px_scale];
        }

        Some(HandAnalysis {
            confidence,
            finger_angles_deg,
            tip_to_wrist_ratio,
            tip_to_wrist_px,
            thumb_index_gap_ratio,
            gesture_name,
            fist_score,
            open_score,
            palm_center_px,
            finger_anchor_px,
            landmarks_px,
            roi: ((x0 + box_size * 0.5, y0 + box_size * 0.5), box_size),
            palm_len_px: palm_len * px_scale,
        })
    }

    /// 共用雙線性裁切縮放輔助（輸出 NHWC Float32 [0.0..=1.0] 供手部與臉部 ONNX 模型使用）
    fn crop_roi_bilinear_nhwc(
        rgba: &[u8],
        x0: f32,
        y0: f32,
        box_size: f32,
        dst_w: usize,
        dst_h: usize,
        out: &mut [f32],
    ) {
        for dy in 0..dst_h {
            let sy_f = y0 + (dy as f32 + 0.5) * (box_size / dst_h as f32) - 0.5;
            let sy0 = (sy_f.floor().max(0.0) as usize).min(VCAM_HEIGHT - 1);
            let sy1 = (sy0 + 1).min(VCAM_HEIGHT - 1);
            let fy = (sy_f - sy0 as f32).clamp(0.0, 1.0);
            for dx in 0..dst_w {
                let sx_f = x0 + (dx as f32 + 0.5) * (box_size / dst_w as f32) - 0.5;
                let sx0 = (sx_f.floor().max(0.0) as usize).min(VCAM_WIDTH - 1);
                let sx1 = (sx0 + 1).min(VCAM_WIDTH - 1);
                let fx = (sx_f - sx0 as f32).clamp(0.0, 1.0);

                let i00 = (sy0 * VCAM_WIDTH + sx0) * 4;
                let i10 = (sy0 * VCAM_WIDTH + sx1) * 4;
                let i01 = (sy1 * VCAM_WIDTH + sx0) * 4;
                let i11 = (sy1 * VCAM_WIDTH + sx1) * 4;
                let w00 = (1.0 - fx) * (1.0 - fy);
                let w10 = fx * (1.0 - fy);
                let w01 = (1.0 - fx) * fy;
                let w11 = fx * fy;

                let base = (dy * dst_w + dx) * 3;
                for c in 0..3 {
                    let v = rgba[i00 + c] as f32 * w00
                        + rgba[i10 + c] as f32 * w10
                        + rgba[i01 + c] as f32 * w01
                        + rgba[i11 + c] as f32 * w11;
                    out[base + c] = v * (1.0 / 255.0);
                }
            }
        }
    }

    /// 針對頭部區域執行 MediaPipe 478 點臉部關鍵點推論，計算眨眼、張嘴、微笑與挑眉表情
    pub fn analyze_face_roi(
        &mut self,
        rgba: &[u8],
        head_px: (f32, f32),
        shoulder_width_px: f32,
    ) -> Option<FaceExpressionAnalysis> {
        let session = self.face_session.as_mut()?;
        if rgba.len() != VCAM_WIDTH * VCAM_HEIGHT * 4 {
            return None;
        }

        let box_size = (shoulder_width_px * 0.95).clamp(96.0, 260.0);
        let half = box_size * 0.5;
        let x0 = (head_px.0 - half).clamp(0.0, VCAM_WIDTH as f32 - box_size);
        let y0 = (head_px.1 - half).clamp(0.0, VCAM_HEIGHT as f32 - box_size);

        Self::crop_roi_bilinear_nhwc(rgba, x0, y0, box_size, FACE_W, FACE_H, &mut self.face_input_buf);

        let input_tensor =
            Tensor::from_array(([1usize, FACE_H, FACE_W, 3], self.face_input_buf.clone())).ok()?;
        let outputs = session.run(ort::inputs![input_tensor]).ok()?;
        let (_, lm_raw) = outputs[0].try_extract_tensor::<f32>().ok()?;
        let (_, conf_raw) = outputs[1].try_extract_tensor::<f32>().ok()?;
        if lm_raw.len() < 468 * 3 || conf_raw.is_empty() {
            return None;
        }

        let raw_score = conf_raw[0];
        let confidence = if (0.0..=1.0).contains(&raw_score) {
            raw_score
        } else {
            1.0 / (1.0 + (-raw_score).exp())
        };
        if confidence < 0.35 {
            return None;
        }

        let pt2 = |idx: usize| -> [f32; 2] {
            let b = idx * 3;
            [lm_raw[b], lm_raw[b + 1]]
        };
        let d2 = |a: [f32; 2], b: [f32; 2]| -> f32 {
            ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt()
        };

        let eye_span = d2(pt2(33), pt2(263)).max(16.0);
        let left_eye_open =
            (d2(pt2(159), pt2(145)) / d2(pt2(33), pt2(133)).max(6.0) / 0.32).clamp(0.0, 1.5);
        let right_eye_open =
            (d2(pt2(386), pt2(374)) / d2(pt2(362), pt2(263)).max(6.0) / 0.32).clamp(0.0, 1.5);

        let mouth_w = d2(pt2(61), pt2(291)).max(8.0);
        let mouth_h = d2(pt2(13), pt2(14));
        let mouth_open = (mouth_h / mouth_w / 0.45).clamp(0.0, 1.5);

        let corner_y = (pt2(61)[1] + pt2(291)[1]) * 0.5;
        let center_y = (pt2(13)[1] + pt2(14)[1]) * 0.5;
        let smile_ratio =
            (((center_y - corner_y) / mouth_w) * 4.5 + ((mouth_w / eye_span) - 0.52) * 2.2)
                .clamp(0.0, 1.5);

        let brow_dist = ((pt2(159)[1] - pt2(105)[1]) + (pt2(386)[1] - pt2(334)[1])) * 0.5
            / eye_span;
        let brow_raise = ((brow_dist - 0.16) / 0.14).clamp(0.0, 1.5);

        let expression_name = if mouth_open > 0.65 && brow_raise > 0.65 {
            "😮 驚訝張嘴"
        } else if mouth_open > 0.48 {
            "😮 張嘴說話"
        } else if left_eye_open < 0.38 && right_eye_open < 0.38 {
            "😌 閉眼 / 眨眼"
        } else if left_eye_open < 0.42 && right_eye_open > 0.58 {
            "😉 左眼眨眼 (Wink)"
        } else if right_eye_open < 0.42 && left_eye_open > 0.58 {
            "😉 右眼眨眼 (Wink)"
        } else if smile_ratio > 0.52 {
            "😄 開心微笑"
        } else if brow_raise > 0.72 {
            "🤨 挑眉"
        } else {
            "😐 自然神情"
        };

        let px_scale = box_size / FACE_W as f32;
        let to_screen = |idx: usize| -> (f32, f32) {
            let p = pt2(idx);
            (x0 + p[0] * px_scale, y0 + p[1] * px_scale)
        };
        let forehead = to_screen(10);
        let chin = to_screen(152);
        let left_cheek = to_screen(234);
        let right_cheek = to_screen(454);
        let face_center_px = (
            (left_cheek.0 + right_cheek.0) * 0.5,
            (forehead.1 + chin.1) * 0.5,
        );
        let face_rx_px = ((right_cheek.0 - left_cheek.0).abs() * 0.5 * 1.24).clamp(32.0, 140.0);
        let face_ry_px = ((chin.1 - forehead.1).abs() * 0.5 * 1.28).clamp(44.0, 175.0);
        let chin_y_px = chin.1;

        Some(FaceExpressionAnalysis {
            expression_name,
            left_eye_open,
            right_eye_open,
            mouth_open,
            smile_ratio,
            brow_raise,
            confidence,
            face_center_px,
            face_rx_px,
            face_ry_px,
            chin_y_px,
        })
    }
}

/// 計算雙手手肘關節彎曲角度（度，180° = 手臂打直）
pub fn compute_elbow_angles_deg(skel: &SkeletonSnapshot) -> (f32, f32) {
    let left = joint_angle_deg(
        [skel.shoulder_left.x, skel.shoulder_left.y, skel.shoulder_left.z],
        [skel.elbow_left.x, skel.elbow_left.y, skel.elbow_left.z],
        [skel.hand_left.x, skel.hand_left.y, skel.hand_left.z],
    );
    let right = joint_angle_deg(
        [skel.shoulder_right.x, skel.shoulder_right.y, skel.shoulder_right.z],
        [skel.elbow_right.x, skel.elbow_right.y, skel.elbow_right.z],
        [skel.hand_right.x, skel.hand_right.y, skel.hand_right.z],
    );
    (left, right)
}

/// 分析雙手臂與頭部相對姿勢（高舉、呈90°、小於45°、單／雙手碰頭等）
pub fn classify_arm_poses(skel: &SkeletonSnapshot) -> ArmPoseAnalysis {
    let (left_elbow_deg, right_elbow_deg) = compute_elbow_angles_deg(skel);
    let head = [skel.head.x, skel.head.y, skel.head.z];
    let lh = [skel.hand_left.x, skel.hand_left.y, skel.hand_left.z];
    let rh = [skel.hand_right.x, skel.hand_right.y, skel.hand_right.z];
    let dist_left_head_m = dist3(lh, head);
    let dist_right_head_m = dist3(rh, head);
    let hand_span_m = dist3(lh, rh);

    let mut tags: Vec<&'static str> = Vec::new();

    // 1. 大小臂夾角判斷（< 45° 與 ~90°）
    let l_lt45 = left_elbow_deg < 45.0;
    let r_lt45 = right_elbow_deg < 45.0;
    if l_lt45 && r_lt45 {
        tags.push("雙臂同時小於45°");
    } else {
        if l_lt45 {
            tags.push("左臂小於45°");
        }
        if r_lt45 {
            tags.push("右臂小於45°");
        }
    }

    let l_90 = (62.0..=116.0).contains(&left_elbow_deg);
    let r_90 = (62.0..=116.0).contains(&right_elbow_deg);
    if l_90 && r_90 {
        tags.push("雙臂同時呈90°");
    } else {
        if l_90 {
            tags.push("左臂呈90°");
        }
        if r_90 {
            tags.push("右臂呈90°");
        }
    }

    // 2. 高舉判斷（手高於肩線）
    let l_up = skel.hand_left.y > skel.shoulder_center.y + 0.06;
    let r_up = skel.hand_right.y > skel.shoulder_center.y + 0.06;
    if l_up && r_up {
        tags.push("雙手同時高舉");
    } else if l_up {
        tags.push("左手高舉");
    } else if r_up {
        tags.push("右手高舉");
    }

    // 3. 手掌／拳頭碰頭判斷
    let l_head = dist_left_head_m < 0.38 && skel.hand_left.y >= skel.shoulder_center.y;
    let r_head = dist_right_head_m < 0.38 && skel.hand_right.y >= skel.shoulder_center.y;
    if l_head && r_head {
        tags.push("雙手同時碰頭");
    } else if l_head {
        tags.push("左手碰頭");
    } else if r_head {
        tags.push("右手碰頭");
    }

    // 4. 左／右手出拳判斷（手臂伸直 > 136°、拳頭位於胸肩水平高度並向前／外伸出）
    let sl = [skel.shoulder_left.x, skel.shoulder_left.y, skel.shoulder_left.z];
    let sr = [skel.shoulder_right.x, skel.shoulder_right.y, skel.shoulder_right.z];
    let l_punch = left_elbow_deg > 136.0
        && (skel.hand_left.y - skel.shoulder_left.y).abs() < 0.22
        && dist3(lh, sl) > 0.42;
    let r_punch = right_elbow_deg > 136.0
        && (skel.hand_right.y - skel.shoulder_right.y).abs() < 0.22
        && dist3(rh, sr) > 0.42;
    if l_punch && r_punch {
        tags.push("雙手同時出拳");
    } else if l_punch {
        tags.push("左手出拳");
    } else if r_punch {
        tags.push("右手出拳");
    }

    let summary = if tags.is_empty() {
        "自然垂放".to_string()
    } else {
        tags.join(" + ")
    };

    ArmPoseAnalysis {
        left_elbow_deg,
        right_elbow_deg,
        dist_left_head_m,
        dist_right_head_m,
        hand_span_m,
        summary,
    }
}

#[inline]
fn dist3(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

/// 計算三點構成的關節夾角（度，0°~180°）
fn joint_angle_deg(a: [f32; 3], b: [f32; 3], c: [f32; 3]) -> f32 {
    let ux = a[0] - b[0];
    let uy = a[1] - b[1];
    let uz = a[2] - b[2];
    let vx = c[0] - b[0];
    let vy = c[1] - b[1];
    let vz = c[2] - b[2];
    let u_len = (ux * ux + uy * uy + uz * uz).sqrt().max(1e-5);
    let v_len = (vx * vx + vy * vy + vz * vz).sqrt().max(1e-5);
    let cos_t = ((ux * vx + uy * vy + uz * vz) / (u_len * v_len)).clamp(-1.0, 1.0);
    cos_t.acos().to_degrees()
}

/// 計算可見伸展手指的畫面聚合座標（優先取食指/中指/無名指/小指伸直指尖平均，其次取拇指指尖；若看不到任何手指則回傳 `None`）
fn compute_finger_anchor_px<F>(
    pt: &F,
    angles: &[f32; 5],
    ratios: &[f32; 5],
    x0: f32,
    y0: f32,
    px_scale: f32,
) -> Option<(f32, f32)>
where
    F: Fn(usize) -> [f32; 3],
{
    let main_fingers = [(1usize, 8usize), (2, 12), (3, 16), (4, 20)];
    let mut sum_x = 0.0_f32;
    let mut sum_y = 0.0_f32;
    let mut count = 0_usize;

    for (finger_idx, tip_idx) in main_fingers {
        if angles[finger_idx] > 118.0 && ratios[finger_idx] > 1.28 {
            let tip = pt(tip_idx);
            sum_x += x0 + tip[0] * px_scale;
            sum_y += y0 + tip[1] * px_scale;
            count += 1;
        }
    }

    if count > 0 {
        return Some((
            (sum_x / count as f32).clamp(0.0, VCAM_WIDTH as f32 - 1.0),
            (sum_y / count as f32).clamp(0.0, VCAM_HEIGHT as f32 - 1.0),
        ));
    }

    // 若僅伸出大拇指（例如比讚）也視為可見手指
    if angles[0] > 125.0 && ratios[0] > 1.10 {
        let tip = pt(4);
        return Some((
            (x0 + tip[0] * px_scale).clamp(0.0, VCAM_WIDTH as f32 - 1.0),
            (y0 + tip[1] * px_scale).clamp(0.0, VCAM_HEIGHT as f32 - 1.0),
        ));
    }

    None
}

/// 握拳手勢標準名稱（分類器與平滑器共用，避免字串比對不一致）
const GESTURE_FIST: &str = "✊ 握拳 (Fist)";
/// 張開手掌標準名稱
const GESTURE_OPEN: &str = "🖐️ 張開手掌 (5)";
/// 未分類（手指圖樣不足以判定任何具體手勢）
const GESTURE_GENERIC: &str = "🖐️ 偵測到手部關節";

/// 各手指「完全伸直」的參考門檻（關節角度與指尖／手腕距離比）
const FINGER_EXT_ANGLE: [f32; 5] = [132.0, 135.0, 135.0, 135.0, 130.0];
const FINGER_EXT_RATIO: [f32; 5] = [1.05, 1.45, 1.45, 1.38, 1.22];

/// 握拳 → 允許切換成張開手掌的最低張開分數（進入門檻，高於退出門檻形成滯回）
const OPEN_ENTER: f32 = 0.70;
/// 張開手掌 → 允許放棄握拳狀態的最低張開分數（低於此值代表已鬆開）
const OPEN_EXIT: f32 = 0.50;
/// 張開手掌 → 允許切換成握拳的最低握拳分數
const FIST_ENTER: f32 = 0.70;
/// 握拳 → 允許放棄握拳狀態的最低握拳分數（比讚等手勢的握拳分數約 0.5，故設 0.60）
const FIST_EXIT: f32 = 0.60;
/// 平滑視窗長度（近 N 幀）
const SMOOTH_WINDOW: usize = 5;
/// 多數決門檻（近 N 幀中至少 M 幀一致才切換狀態）
const SMOOTH_MAJORITY: usize = 3;

/// 計算單指伸展分數（0 = 完全握攏、1 = 完全伸直），
/// 以關節角度與指尖距離雙門檻線性內插，取代原本的鋒利單點邊界
fn finger_extended_score(angle: f32, ratio: f32, ref_angle: f32, ref_ratio: f32) -> f32 {
    // 角度：比參考角度再彎 40° 以下算 0、達到參考角度算 1
    let a = ((angle - (ref_angle - 40.0)) / 40.0).clamp(0.0, 1.0);
    // 距離比：低於參考值 85% 算 0、達到參考值算 1
    let r = ((ratio - ref_ratio * 0.85) / (ref_ratio * 0.15)).clamp(0.0, 1.0);
    a * r
}

/// 計算整體「握拳」與「張開手掌」連續分數（皆為 0.0 ~ 1.0）
pub fn compute_fist_open_scores(angles: &[f32; 5], ratios: &[f32; 5]) -> (f32, f32) {
    let mut ext = [0.0f32; 5];
    for i in 0..5 {
        ext[i] = finger_extended_score(angles[i], ratios[i], FINGER_EXT_ANGLE[i], FINGER_EXT_RATIO[i]);
    }
    // 四指平均伸展度（食／中／無名／小指）
    let main_ext = (ext[1] + ext[2] + ext[3] + ext[4]) * 0.25;
    // 張開手掌：四指為主（0.7）＋ 拇指加分（0.3）
    let open = (main_ext * 0.7 + ext[0] * 0.3).clamp(0.0, 1.0);
    // 握拳：四指皆未伸展，且拇指未明顯伸出（拇指伸出時降權，避免比讚被誤判成握拳）
    let fist = ((1.0 - main_ext) * (1.0 - ext[0] * 0.5)).clamp(0.0, 1.0);
    (fist, open)
}

/// 手部手勢時間平滑器（握拳 ↔ 張開手掌滯回 + 近 5 幀多數決）
///
/// 每隻手各持有一份，避免左右手判斷結果互相覆蓋；
/// 目的是消除單幀閾值抖動造成的「握拳／張開手掌／未分類」來回跳動。
#[derive(Debug, Clone)]
pub struct HandGestureSmoother {
    /// 最近 N 次「候選」手勢（環形緩衝）
    ring: [Option<&'static str>; SMOOTH_WINDOW],
    /// 環形緩衝下一筆寫入位置
    next: usize,
    /// 目前對外輸出的穩定手勢
    stable: &'static str,
}

impl HandGestureSmoother {
    /// 建立新的平滑器（初始輸出為「未分類」）
    pub fn new() -> Self {
        Self {
            ring: [None; SMOOTH_WINDOW],
            next: 0,
            stable: GESTURE_GENERIC,
        }
    }

    /// 送入本幀原始手勢與握拳／張開掌分數，回傳經「滯回 + 近幀多數決」後的穩定手勢
    pub fn push(&mut self, raw: &'static str, fist: f32, open: f32) -> &'static str {
        // 1. 滯回：握拳 ↔ 張開手掌互跳時需要分數背書；其他具體手勢（👍✌️👌…）分類器
        //    已要求手指圖樣具特色，直接採信；分類器回傳「未分類」時才依分數維持舊狀態
        let cand = match self.stable {
            GESTURE_FIST => match raw {
                // 張開手掌需明確張開（達到進入門檻）才放行，否則視為半握灰區
                GESTURE_OPEN if open < OPEN_ENTER => GESTURE_FIST,
                // 分類器說未分類且仍握緊 → 續維持握拳
                GESTURE_GENERIC if fist >= FIST_EXIT => GESTURE_FIST,
                _ => raw,
            },
            GESTURE_OPEN => match raw {
                // 握拳需明確握緊才放行，否則視為半開灰區
                GESTURE_FIST if fist < FIST_ENTER => GESTURE_OPEN,
                // 分類器說未分類且仍張開 → 續維持張開手掌
                GESTURE_GENERIC if open >= OPEN_EXIT => GESTURE_OPEN,
                _ => raw,
            },
            _ => raw,
        };

        // 2. 近幀多數決：候選必須在最近 N 幀出現達 M 次才真正切換穩定狀態；
        //    從「未分類」起步時立即採信，避免起步多等 2 幀造成延遲感
        self.ring[self.next] = Some(cand);
        self.next = (self.next + 1) % SMOOTH_WINDOW;
        let votes = self
            .ring
            .iter()
            .filter(|g| g.is_some_and(|g| g == cand))
            .count();
        if votes >= SMOOTH_MAJORITY || self.stable == GESTURE_GENERIC {
            self.stable = cand;
        }
        self.stable
    }
}

impl Default for HandGestureSmoother {
    fn default() -> Self {
        Self::new()
    }
}

/// 依據 5 指關節彎曲角與指尖到手腕距離判斷靜態手勢
fn classify_finger_gesture(
    angles: &[f32; 5],
    ratios: &[f32; 5],
    thumb_index_gap: f32,
    thumb_up: bool,
    thumb_down: bool,
) -> &'static str {
    let thumb_ext = angles[0] > 132.0 && ratios[0] > 1.05;
    let index_ext = angles[1] > 135.0 && ratios[1] > 1.45;
    let middle_ext = angles[2] > 135.0 && ratios[2] > 1.45;
    let ring_ext = angles[3] > 135.0 && ratios[3] > 1.38;
    let pinky_ext = angles[4] > 130.0 && ratios[4] > 1.22;

    if thumb_index_gap < 0.44 && middle_ext && ring_ext && pinky_ext {
        return "👌 OK 手勢";
    }
    if thumb_ext && !index_ext && !middle_ext && !ring_ext && !pinky_ext {
        if thumb_up {
            return "👍 比讚 (Thumbs Up)";
        }
        if thumb_down {
            return "👎 倒讚 (Thumbs Down)";
        }
    }
    if !thumb_ext && !index_ext && !middle_ext && !ring_ext && !pinky_ext {
        return GESTURE_FIST;
    }
    if thumb_ext && index_ext && middle_ext && ring_ext && pinky_ext {
        return GESTURE_OPEN;
    }
    if index_ext && middle_ext && !ring_ext && !pinky_ext && !thumb_ext {
        return "✌️ 剪刀手 / 勝利 (2)";
    }
    if index_ext && !middle_ext && !ring_ext && !pinky_ext && !thumb_ext {
        return "☝️ 食指比 1";
    }
    if thumb_ext && index_ext && !middle_ext && !ring_ext && pinky_ext {
        return "🤟 愛你 (ILY)";
    }
    if !thumb_ext && index_ext && !middle_ext && !ring_ext && pinky_ext {
        return "🤘 搖滾 (Rock)";
    }
    if thumb_ext && !index_ext && !middle_ext && !ring_ext && pinky_ext {
        return "🤙 打電話 (6)";
    }
    if index_ext && middle_ext && ring_ext && !pinky_ext {
        return "3️⃣ 數字 3";
    }
    if index_ext && middle_ext && ring_ext && pinky_ext && !thumb_ext {
        return "4️⃣ 數字 4";
    }
    GESTURE_GENERIC
}

/// 驗證 21 點手部模型輸出的手腕／掌心幾何是否合理，防止模型誤將手肘或前臂衣袖當成手掌
fn is_valid_palm_geometry(
    hand_px: (f32, f32),
    elbow_px: Option<(f32, f32)>,
    wrist_px: (f32, f32),
    palm_center_px: (f32, f32),
) -> bool {
    let hypot = |a: (f32, f32), b: (f32, f32)| -> f32 {
        ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
    };

    // 掌長必須落在合理人手範圍內（下限防誤抓前臂、上限防模型崩潰；
    // 上限放寬至 240px，讓手靠近鏡頭時的大手掌不再被整筆拒絕）
    let palm_len_px = hypot(palm_center_px, wrist_px);
    if !(12.0..=240.0).contains(&palm_len_px) {
        return false;
    }

    // 偵測到的手腕／掌心不能飄離骨架手腕過遠（門檻隨手部尺度放大，
    // 近距離手掌像素位移較大時不會被誤拒，遠距離仍維持原本的嚴格度）
    let drift_limit = (palm_len_px * 3.5).clamp(84.0, 260.0);
    if hypot(wrist_px, hand_px) > drift_limit && hypot(palm_center_px, hand_px) > drift_limit * 1.15
    {
        return false;
    }

    // 若有手肘座標且前臂未嚴重縮短，拒絕任何比手腕更靠近手肘、或沿前臂倒退超過門檻的掌心結果
    if let Some(elbow) = elbow_px {
        let forearm_len = hypot(hand_px, elbow);
        if forearm_len >= 25.0 {
            if hypot(palm_center_px, elbow) < hypot(palm_center_px, hand_px) {
                return false;
            }
            let ux = (hand_px.0 - elbow.0) / forearm_len;
            let uy = (hand_px.1 - elbow.1) / forearm_len;
            let proj = (palm_center_px.0 - hand_px.0) * ux + (palm_center_px.1 - hand_px.1) * uy;
            if proj < -(forearm_len * 0.30).min(24.0) {
                return false;
            }
        }
    }

    true
}

/// 建立單一 ONNX Runtime Session（使用 2 個推論執行緒）
fn build_session(env: &Environment, path: &Path) -> Option<Session> {
    Session::builder(env)
        .ok()?
        .with_intra_threads(2)
        .ok()?
        .commit_from_file(path)
        .ok()
}

/// 尋找 `models/` 資料夾（優先檢查執行檔同層，再檢查目前工作目錄）
pub fn find_models_dir() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("models");
            if candidate.is_dir() {
                return Some(candidate);
            }
        }
    }
    let cwd_candidate = Path::new("models").to_path_buf();
    if cwd_candidate.is_dir() {
        return Some(cwd_candidate);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ai_vision_inference_smoke() {
        let mut engine = AiVisionEngine::load_default();
        if !engine.has_segmentation() || !engine.has_pose() {
            return;
        }
        println!("Active segmentation model: {}", engine.seg_model_label());
        if let Some(hs) = &engine.hand_session {
            println!("HAND inputs: {:?}", hs.inputs());
            println!("HAND outputs: {:?}", hs.outputs());
        }
        let rgba = vec![128u8; VCAM_WIDTH * VCAM_HEIGHT * 4];
        let mut mask = Vec::new();
        assert!(engine.segment_foreground(&rgba, &mut mask));
        assert_eq!(mask.len(), VCAM_WIDTH * VCAM_HEIGHT);
        let _ = engine.estimate_skeleton(&rgba, true);
        let _ = engine.analyze_hand_roi(&rgba, (320.0, 240.0), Some((320.0, 340.0)), None);
        if engine.has_face_landmarks() {
            let _ = engine.analyze_face_roi(&rgba, (320.0, 180.0), 140.0);
        }
    }

    #[test]
    fn test_is_valid_palm_geometry_rejects_elbow_and_bad_scale() {
        let hand_px = (300.0, 200.0);
        let elbow_px = Some((300.0, 300.0));
        // 正常手掌往前延伸（高於手腕 y=200）應通過
        assert!(is_valid_palm_geometry(hand_px, elbow_px, (298.0, 202.0), (300.0, 170.0)));
        // 誤抓到手肘（靠近 y=300）應被拒絕
        assert!(!is_valid_palm_geometry(hand_px, elbow_px, (300.0, 290.0), (300.0, 265.0)));
        // 沿前臂倒退超過門檻應被拒絕
        assert!(!is_valid_palm_geometry(hand_px, elbow_px, (300.0, 205.0), (300.0, 232.0)));
        // 掌長過小（崩潰點）應被拒絕
        assert!(!is_valid_palm_geometry(hand_px, elbow_px, (300.0, 200.0), (302.0, 195.0)));
        // 掌長超過人手上限（模型崩潰，例如 300px）應被拒絕
        assert!(!is_valid_palm_geometry(hand_px, elbow_px, (300.0, 200.0), (300.0, -100.0)));
        // 近距離大掌（掌長 180px）不再被絕對像素門檻誤拒
        assert!(is_valid_palm_geometry(
            (300.0, 300.0),
            Some((300.0, 420.0)),
            (300.0, 320.0),
            (300.0, 140.0)
        ));
    }

    #[test]
    fn test_fist_open_scores_separate_fist_palm_and_thumbs_up() {
        // 握拳：五指全彎、指尖貼近手腕
        let (fist, open) =
            compute_fist_open_scores(&[60.0, 55.0, 55.0, 55.0, 55.0], &[0.6, 0.8, 0.8, 0.8, 0.7]);
        assert!(fist > 0.9, "握拳分數應高，實際 {fist}");
        assert!(open < 0.2, "握拳的張開分數應低，實際 {open}");

        // 張開手掌：五指伸直、指尖遠離手腕
        let (fist2, open2) = compute_fist_open_scores(
            &[150.0, 165.0, 168.0, 165.0, 160.0],
            &[1.3, 1.9, 2.0, 1.9, 1.7],
        );
        assert!(open2 > 0.85, "張開分數應高，實際 {open2}");
        assert!(fist2 < 0.3, "張開手掌的握拳分數應低，實際 {fist2}");

        // 比讚（拇指伸出、四指握攏）的握拳分數必須低於放行門檻，才不會誤判成握拳
        let (fist3, _) =
            compute_fist_open_scores(&[150.0, 70.0, 65.0, 65.0, 65.0], &[1.3, 0.9, 0.9, 0.9, 0.8]);
        assert!(fist3 < 0.6, "比讚不應判成握拳，實際 {fist3}");
    }

    #[test]
    fn test_hand_gesture_smoother_rejects_single_frame_flicker() {
        let mut s = HandGestureSmoother::new();

        // 連續 3 幀穩定握拳後應輸出握拳
        assert_eq!(s.push(GESTURE_FIST, 0.95, 0.05), GESTURE_FIST);
        assert_eq!(s.push(GESTURE_FIST, 0.95, 0.05), GESTURE_FIST);
        assert_eq!(s.push(GESTURE_FIST, 0.95, 0.05), GESTURE_FIST);

        // 單幀誤判成張開手掌（分數僅在灰區）不得立即切換
        assert_eq!(s.push(GESTURE_OPEN, 0.55, 0.62), GESTURE_FIST);

        // 連續 3 幀明確張開才切換（第 5、6 幀累積票數，第 7 幀達標）
        assert_eq!(s.push(GESTURE_OPEN, 0.10, 0.95), GESTURE_FIST);
        assert_eq!(s.push(GESTURE_OPEN, 0.10, 0.95), GESTURE_FIST);
        assert_eq!(s.push(GESTURE_OPEN, 0.10, 0.95), GESTURE_OPEN);

        // 進入張開狀態後，單幀握拳誤判（握拳分數未達進入門檻）仍維持張開
        assert_eq!(s.push(GESTURE_FIST, 0.65, 0.55), GESTURE_OPEN);
        assert_eq!(s.push(GESTURE_GENERIC, 0.10, 0.92), GESTURE_OPEN);
    }

    #[test]
    fn test_compute_finger_anchor_px_requires_visible_fingers() {
        let pt = |idx: usize| -> [f32; 3] {
            match idx {
                8 => [100.0, 40.0, 0.0],
                12 => [120.0, 30.0, 0.0],
                4 => [60.0, 80.0, 0.0],
                _ => [110.0, 110.0, 0.0],
            }
        };
        // 食指與中指伸出時應取兩指尖平均
        let two_fingers = compute_finger_anchor_px(
            &pt,
            &[90.0, 165.0, 170.0, 70.0, 70.0],
            &[1.0, 1.8, 1.9, 0.9, 0.9],
            10.0,
            20.0,
            1.0,
        );
        assert_eq!(two_fingers, Some((120.0, 55.0)));

        // 看不到任何伸展手指（握拳／遮擋）應回傳 None
        let no_fingers = compute_finger_anchor_px(
            &pt,
            &[85.0, 80.0, 75.0, 70.0, 65.0],
            &[0.9, 1.0, 1.0, 0.9, 0.8],
            10.0,
            20.0,
            1.0,
        );
        assert_eq!(no_fingers, None);
    }
}
