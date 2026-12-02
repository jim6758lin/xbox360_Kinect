//! Xbox 360 Kinect 控制、即時特效與虛擬鏡頭核心函式庫
//!
//! 匯出 `effects`（即時影像調校與遮罩）、`kinect`（硬體控制與串流）與
//! `vcam`（Windows 11 原生虛擬鏡頭）模組，供 CLI 與圖形介面工具共用。

pub mod effects;
pub mod kinect;
pub mod vcam;
