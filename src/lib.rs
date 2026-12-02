//! Xbox 360 Kinect 控制與虛擬鏡頭核心函式庫
//!
//! 匯出 `kinect`（硬體控制與串流）與 `vcam`（Windows 11 原生虛擬鏡頭）模組，
//! 供 CLI 工具（`kinect_tilt`）與圖形介面工具（`kinect_tilt_gui`）共用。

pub mod kinect;
pub mod vcam;
