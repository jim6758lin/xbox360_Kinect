//! 純 Rust ONNX Runtime AI 視覺引擎（高精度 MODNet 人像去背 + MoveNet 2D 骨架姿態估計）
//!
//! 支援 Windows DirectML GPU 硬體加速（自動降階至 CPU）：
//! 1. **高精度 AI 人像去背**（優先載入 `modnet_portrait.onnx` 384×288 4:3 專業人像摳圖，
//!    若無則自動退回輕量 `selfie_segmentation.onnx`）：免拍空白背景即時產生細緻髮絲級前景遮罩。
//! 2. **AI 骨架追蹤**（`movenet_lightning.onnx`）：將 17 個 2D 人體關鍵點換算為 `SkeletonSnapshot`，
//!    無縫沿用 `gestures.rs` 內建動態手勢、發光長劍追蹤與自訂姿勢錄製功能。

use crate::kinect::{SkeletonSnapshot, Vector4};
use kinect_vcam_ipc::{VCAM_HEIGHT, VCAM_WIDTH};
use ort::environment::Environment;
use ort::ep;
use ort::session::Session;
use ort::value::Tensor;
use std::path::{Path, PathBuf};

const MODNET_W: usize = 384;
const MODNET_H: usize = 288;
const SELFIE_W: usize = 256;
const SELFIE_H: usize = 256;
const POSE_W: usize = 192;
const POSE_H: usize = 192;
const KINECT_FOCAL_PX: f32 = 531.15;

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
    seg_input_buf: Vec<f32>,
    pose_input_buf: Vec<u8>,
    seg_small_mask: Vec<f32>,
}

impl AiVisionEngine {
    /// 自動搜尋執行檔旁或工作目錄下的 `models/` 資料夾並載入 ONNX 模型（優先啟用 DirectML GPU 加速）
    pub fn load_default() -> Self {
        let env = ort::init()
            .with_name("kinect_studio_ai")
            .with_execution_providers([ep::DirectML::default().build()])
            .build()
            .or_else(|_| ort::init().with_name("kinect_studio_ai").build())
            .ok();

        let model_dir = find_models_dir();
        let modnet_path = model_dir.as_ref().map(|d| d.join("modnet_portrait.onnx"));
        let selfie_path = model_dir
            .as_ref()
            .map(|d| d.join("selfie_segmentation.onnx"));
        let pose_path = model_dir.as_ref().map(|d| d.join("movenet_lightning.onnx"));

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

        let (seg_w, seg_h) = match seg_kind {
            Some(SegModelKind::ModNet) => (MODNET_W, MODNET_H),
            _ => (SELFIE_W, SELFIE_H),
        };

        Self {
            _env: env,
            seg_session,
            seg_kind,
            pose_session,
            seg_input_buf: vec![0.0f32; 3 * seg_h * seg_w],
            pose_input_buf: vec![0u8; POSE_H * POSE_W * 4],
            seg_small_mask: vec![0.0f32; seg_h * seg_w],
        }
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
        let sl = kp(idx_sl);
        let sr = kp(idx_sr);
        let el = kp(idx_el);
        let er = kp(idx_er);
        let wl = kp(idx_wl);
        let wr = kp(idx_wr);

        if nose.2 < 0.22
            || sl.2 < 0.22
            || sr.2 < 0.22
            || el.2 < 0.18
            || er.2 < 0.18
            || wl.2 < 0.18
            || wr.2 < 0.18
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
        let rgba = vec![128u8; VCAM_WIDTH * VCAM_HEIGHT * 4];
        let mut mask = Vec::new();
        assert!(engine.segment_foreground(&rgba, &mut mask));
        assert_eq!(mask.len(), VCAM_WIDTH * VCAM_HEIGHT);
        let _ = engine.estimate_skeleton(&rgba, true);
    }
}
