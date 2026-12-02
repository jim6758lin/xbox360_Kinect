//! 建置腳本：自動繪製多解析度自訂應用程式圖示（`assets/app.ico`）並連結進 Windows 執行檔資源

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/app.rc");

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let assets_dir = manifest_dir.join("assets");
    let _ = fs::create_dir_all(&assets_dir);

    let ico_path = assets_dir.join("app.ico");
    let ico_bytes = build_multi_size_ico(&[16, 32, 48, 256]);
    fs::write(&ico_path, ico_bytes).expect("無法寫入 assets/app.ico");

    // 同時輸出 64x64 RGBA 原始像素供 eframe 視窗標題列使用
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let icon_64 = render_studio_icon_rgba(64);
    fs::write(out_dir.join("icon_64.rgba"), &icon_64).expect("無法寫入 icon_64.rgba");

    // 使用 Windows SDK rc.exe 將圖示資源編譯並連結至執行檔
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let rc_path = assets_dir.join("app.rc");
        let res_path = out_dir.join("app.res");
        if let Some(rc_exe) = find_rc_exe() {
            let status = Command::new(rc_exe)
                .args([
                    "/nologo",
                    "/fo",
                    &res_path.to_string_lossy(),
                    &rc_path.to_string_lossy(),
                ])
                .status();
            if status.is_ok_and(|s| s.success()) {
                println!("cargo:rustc-link-arg-bins={}", res_path.display());
            }
        }
    }
}

/// 尋找本機 Windows SDK 中的 `rc.exe`
fn find_rc_exe() -> Option<PathBuf> {
    let base = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if let Ok(entries) = fs::read_dir(base) {
        let mut versions: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|x| x.path())).collect();
        versions.sort();
        versions.reverse();
        for v in versions {
            let candidate = v.join("x64").join("rc.exe");
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    None
}

/// 打包多個尺寸（16 / 32 / 48 / 256）為標準 Windows `.ico`（BMP DIB 格式）
fn build_multi_size_ico(sizes: &[u32]) -> Vec<u8> {
    let mut images: Vec<(u32, Vec<u8>)> = Vec::new();
    for &sz in sizes {
        let rgba = render_studio_icon_rgba(sz);
        let dib = encode_ico_dib(sz, &rgba);
        images.push((sz, dib));
    }

    let count = images.len() as u16;
    let mut out = Vec::new();
    // ICONDIR 標頭 (6 bytes)
    out.extend_from_slice(&0u16.to_le_bytes()); // Reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // Type = 1 (ICON)
    out.extend_from_slice(&count.to_le_bytes());

    let mut offset = 6u32 + (images.len() as u32) * 16;
    for (sz, dib) in &images {
        let dim = if *sz >= 256 { 0u8 } else { *sz as u8 };
        out.push(dim); // Width
        out.push(dim); // Height
        out.push(0); // ColorCount
        out.push(0); // Reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // Planes
        out.extend_from_slice(&32u16.to_le_bytes()); // BitCount
        out.extend_from_slice(&(dib.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += dib.len() as u32;
    }

    for (_, dib) in images {
        out.extend_from_slice(&dib);
    }
    out
}

/// 將 RGBA8 像素編碼為 `.ico` 內嵌的 32-bit DIB（Bottom-Up BGRA + AND Mask）
fn encode_ico_dib(size: u32, rgba: &[u8]) -> Vec<u8> {
    let w = size as usize;
    let h = size as usize;
    let mask_stride = ((w + 31) / 32) * 4;
    let mut buf = Vec::with_capacity(40 + w * h * 4 + mask_stride * h);

    // BITMAPINFOHEADER (40 bytes)
    buf.extend_from_slice(&40u32.to_le_bytes());
    buf.extend_from_slice(&(size as i32).to_le_bytes());
    buf.extend_from_slice(&((size * 2) as i32).to_le_bytes()); // 含 AND mask 高度加倍
    buf.extend_from_slice(&1u16.to_le_bytes()); // Planes
    buf.extend_from_slice(&32u16.to_le_bytes()); // BitCount
    buf.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    buf.extend_from_slice(&((w * h * 4) as u32).to_le_bytes());
    buf.extend_from_slice(&0i32.to_le_bytes());
    buf.extend_from_slice(&0i32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());

    // Bottom-Up BGRA 像素
    for y in (0..h).rev() {
        for x in 0..w {
            let idx = (y * w + x) * 4;
            buf.push(rgba[idx + 2]); // B
            buf.push(rgba[idx + 1]); // G
            buf.push(rgba[idx]);     // R
            buf.push(rgba[idx + 3]); // A
        }
    }

    // AND Mask (全 0，由 32-bit Alpha 通道決定透明度)
    buf.resize(buf.len() + mask_stride * h, 0);
    buf
}

/// 使用抗鋸齒 SDF 繪製「Kinect 360 Studio」深色圓角方塊＋三鏡頭感測器標誌
fn render_studio_icon_rgba(size: u32) -> Vec<u8> {
    let mut out = vec![0u8; (size * size * 4) as usize];
    let inv_s = 1.0 / size as f32;

    for py in 0..size {
        for px in 0..size {
            let u = (px as f32 + 0.5) * inv_s - 0.5;
            let v = (py as f32 + 0.5) * inv_s - 0.5;

            // 外框圓角矩形 SDF
            let box_sdf = sd_rounded_box(u, v, 0.43, 0.43, 0.11);
            let aa = (1.0 - (box_sdf / inv_s + 0.5)).clamp(0.0, 1.0);
            if aa <= 0.001 {
                continue;
            }

            // 深藍石板背景漸層
            let t = (v + 0.5).clamp(0.0, 1.0);
            let mut r = 16.0 + t * 14.0;
            let mut g = 23.0 + t * 18.0;
            let mut b = 40.0 + t * 26.0;

            // 外框發光青藍描邊
            let border = (1.0 - (box_sdf.abs() / (inv_s * 1.6))).clamp(0.0, 1.0);
            r = r * (1.0 - border * 0.7) + 56.0 * (border * 0.7);
            g = g * (1.0 - border * 0.7) + 189.0 * (border * 0.7);
            b = b * (1.0 - border * 0.7) + 248.0 * (border * 0.7);

            // 中央 Kinect 感測器橫條（Visor）
            let visor_sdf = sd_rounded_box(u, v + 0.02, 0.34, 0.14, 0.06);
            if visor_sdf < 0.0 {
                r = 10.0;
                g = 14.0;
                b = 24.0;
            }
            let visor_edge = (1.0 - (visor_sdf.abs() / (inv_s * 1.2))).clamp(0.0, 1.0);
            r = r * (1.0 - visor_edge * 0.65) + 14.0 * (visor_edge * 0.65);
            g = g * (1.0 - visor_edge * 0.65) + 165.0 * (visor_edge * 0.65);
            b = b * (1.0 - visor_edge * 0.65) + 233.0 * (visor_edge * 0.65);

            // 下方底座支架線條
            let stand_sdf = sd_rounded_box(u, v - 0.24, 0.18, 0.035, 0.015);
            if stand_sdf < 0.0 {
                r = 56.0;
                g = 189.0;
                b = 248.0;
            }

            // 中央主彩色鏡頭（發光青藍外環＋深邃鏡片＋高光反光點）
            let d_center = ((u * u) + (v + 0.02) * (v + 0.02)).sqrt();
            if d_center < 0.105 {
                if d_center > 0.075 {
                    r = 56.0;
                    g = 189.0;
                    b = 248.0;
                } else {
                    r = 22.0;
                    g = 78.0;
                    b = 138.0;
                }
            }
            let d_glint = ((u + 0.028) * (u + 0.028) + (v + 0.048) * (v + 0.048)).sqrt();
            if d_glint < 0.022 {
                r = 240.0;
                g = 249.0;
                b = 255.0;
            }

            // 左右兩顆紅外線／深度感測小鏡頭
            let d_left = ((u + 0.21) * (u + 0.21) + (v + 0.02) * (v + 0.02)).sqrt();
            let d_right = ((u - 0.21) * (u - 0.21) + (v + 0.02) * (v + 0.02)).sqrt();
            if d_left < 0.042 {
                r = 52.0;
                g = 211.0;
                b = 153.0;
            }
            if d_right < 0.042 {
                r = 244.0;
                g = 63.0;
                b = 94.0;
            }

            let idx = ((py * size + px) * 4) as usize;
            out[idx] = r.clamp(0.0, 255.0) as u8;
            out[idx + 1] = g.clamp(0.0, 255.0) as u8;
            out[idx + 2] = b.clamp(0.0, 255.0) as u8;
            out[idx + 3] = (aa * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
    out
}

/// 圓角矩形有號距離場（SDF）
fn sd_rounded_box(px: f32, py: f32, bx: f32, by: f32, radius: f32) -> f32 {
    let qx = px.abs() - bx + radius;
    let qy = py.abs() - by + radius;
    let out_dist = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let in_dist = qx.max(qy).min(0.0);
    out_dist + in_dist - radius
}
