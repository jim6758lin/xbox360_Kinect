//! Xbox 360 Kinect 控制、通用攝影機擷取、即時特效與虛擬鏡頭核心函式庫
//!
//! 匯出 `effects`（即時影像調校、風格濾鏡與虛擬背景）、`kinect`（Kinect 1.8 控制與串流）、
//! `webcam`（通用 Windows 攝影機擷取）與 `vcam`（Windows 11 原生虛擬鏡頭）模組。

pub mod effects;
pub mod kinect;
pub mod vcam;
pub mod webcam;
