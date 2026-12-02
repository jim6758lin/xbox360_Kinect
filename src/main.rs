//! Xbox 360 Kinect 俯仰角控制工具（CLI PoC）
//!
//! 用於測試透過 Rust 呼叫 `Kinect10.dll` 讀取與調整 Kinect v1 馬達角度，
//! 以及驗證與 `kinect_webcam.ax` 同時運行時的相容性。

use kinect_tilt::kinect::{
    describe_hresult, ELEVATION_MAX, ELEVATION_MIN, KinectRuntime, KinectSensor, S_OK,
};
use kinect_tilt::vcam::{
    VirtualCameraSession, diagnose_mf_enumeration, enumerate_existing_cameras,
    registered_vcam_dll_path,
};
use std::env;
use std::io::{self, Write};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

/// 互動模式下的馬達最小操作間隔（避免觸發 SDK 限流與保護塑膠齒輪）
const MOTOR_COOLDOWN: Duration = Duration::from_millis(1200);

/// 程式主進入點：解析命令列參數並派發對應功能
fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let command = args.first().map(|s| s.as_str()).unwrap_or("status");

    // 處理說明與虛擬鏡頭狀態指令（不需佔用 Kinect 硬體）
    if matches!(command, "help" | "-h" | "--help") {
        print_usage();
        return ExitCode::SUCCESS;
    }
    if command == "vcam-status" {
        return match cmd_vcam_status() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("[錯誤] {}", e);
                ExitCode::FAILURE
            }
        };
    }
    if command == "vcam-enum" {
        return match enumerate_existing_cameras() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("[錯誤] {}", e);
                ExitCode::FAILURE
            }
        };
    }
    if command == "vcam-diag" {
        return match diagnose_mf_enumeration() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("[錯誤] {}", e);
                ExitCode::FAILURE
            }
        };
    }
    if command == "vcam-test" {
        let secs = args
            .get(1)
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(15);
        return match cmd_vcam_test(secs) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("[錯誤] {}", e);
                ExitCode::FAILURE
            }
        };
    }

    // 載入 Kinect10.dll 並取得預設感測器
    let runtime = match KinectRuntime::load() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("[錯誤] {}", e);
            return ExitCode::FAILURE;
        }
    };

    let count = match runtime.sensor_count() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[錯誤] {}", e);
            return ExitCode::FAILURE;
        }
    };

    if count <= 0 {
        eprintln!("[錯誤] 偵測不到任何已連接的 Kinect v1 感測器（數量：{}）", count);
        eprintln!("請確認 Xbox 360 Kinect 的 USB 與獨立電源皆已接妥。");
        return ExitCode::FAILURE;
    }

    let mut sensor = match runtime.open_sensor(0) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[錯誤] {}", e);
            return ExitCode::FAILURE;
        }
    };

    // 依照子命令執行對應動作
    let result = match command {
        "status" => cmd_status(count, &mut sensor),
        "get" => cmd_get(&mut sensor),
        "set" => {
            let Some(val_str) = args.get(1) else {
                eprintln!("[錯誤] 請指定目標角度，例如：kinect_tilt set 5");
                return ExitCode::FAILURE;
            };
            match val_str.parse::<i32>() {
                Ok(angle) => cmd_set(&mut sensor, angle),
                Err(_) => Err(format!("無法解析角度數值：'{}'（請輸入整數）", val_str)),
            }
        }
        "up" => {
            let step = parse_optional_step(args.get(1), 3);
            match step {
                Ok(delta) => cmd_relative(&mut sensor, delta),
                Err(e) => Err(e),
            }
        }
        "down" => {
            let step = parse_optional_step(args.get(1), 3);
            match step {
                Ok(delta) => cmd_relative(&mut sensor, -delta),
                Err(e) => Err(e),
            }
        }
        "center" | "reset" => cmd_set(&mut sensor, 0),
        "interactive" | "i" => cmd_interactive(&mut sensor),
        other => {
            eprintln!("[錯誤] 未知指令：'{}'\n", other);
            print_usage();
            return ExitCode::FAILURE;
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("[錯誤] {}", e);
            ExitCode::FAILURE
        }
    }
}

/// 印出 CLI 使用說明
fn print_usage() {
    println!("Kinect 360 俯仰角控制工具 (Rust PoC)");
    println!("用法：");
    println!("  kinect_tilt status          顯示感測器狀態、目前角度與加速度計讀數（預設）");
    println!("  kinect_tilt get             僅輸出目前俯仰角（度）");
    println!(
        "  kinect_tilt set <角度>       設定指定角度（範圍：{} ~ {}）",
        ELEVATION_MIN, ELEVATION_MAX
    );
    println!("  kinect_tilt up [步進度數]    向上抬高指定度數（預設 3°）");
    println!("  kinect_tilt down [步進度數]  向下壓低指定度數（預設 3°）");
    println!("  kinect_tilt center          歸零回到水平位置 (0°)");
    println!("  kinect_tilt interactive     進入互動式調整模式（附帶馬達冷卻保護）");
    println!("  kinect_tilt vcam-status     檢查 Win11 原生虛擬鏡頭 COM 註冊狀態");
    println!("  kinect_tilt vcam-test [秒]  啟動測試模式虛擬鏡頭（不需 Kinect，供驗證系統辨識）");
}

/// 檢查 Windows 11 原生虛擬鏡頭 COM DLL 是否已完成系統註冊
fn cmd_vcam_status() -> Result<(), String> {
    println!("=== Win11 原生虛擬鏡頭狀態 ===");
    match registered_vcam_dll_path() {
        Some(path) => {
            println!("COM 註冊狀態：已註冊");
            println!("DLL 檔案路徑：{}", path);
        }
        None => {
            println!("COM 註冊狀態：尚未註冊（或 DLL 路徑無效）");
            println!("請以系統管理員身分執行 register_vcam.ps1 完成一次性註冊。");
        }
    }
    Ok(())
}

/// 啟動虛擬鏡頭並輸出動態待命測試畫面指定秒數，供驗證 Windows 11 系統相機辨識
fn cmd_vcam_test(seconds: u64) -> Result<(), String> {
    println!("正在啟動 Windows 11 原生虛擬鏡頭（測試 {} 秒）...", seconds);
    let session = VirtualCameraSession::start()?;
    println!(
        "[成功] 虛擬鏡頭「{}」已啟動！請立即在 Windows 11 相機或視訊軟體中確認畫面。",
        session.friendly_name()
    );
    thread::sleep(Duration::from_secs(seconds));
    println!("測試結束，正在停止並移除虛擬鏡頭...");
    drop(session);
    println!("已乾淨移除虛擬鏡頭。");
    Ok(())
}

/// 解析可選的步進角度參數（確保為正整數）
fn parse_optional_step(arg: Option<&String>, default_step: i32) -> Result<i32, String> {
    match arg {
        None => Ok(default_step),
        Some(s) => {
            let val = s
                .parse::<i32>()
                .map_err(|_| format!("無法解析步進度數：'{}'", s))?;
            if val <= 0 {
                return Err("步進度數必須大於 0".to_string());
            }
            Ok(val)
        }
    }
}

/// 顯示感測器完整狀態、目前俯仰角與加速度計資料
fn cmd_status(count: i32, sensor: &mut KinectSensor<'_>) -> Result<(), String> {
    let status_hr = sensor.status();
    println!("=== Xbox 360 Kinect 狀態 ===");
    println!("偵測到感測器數量：{}", count);
    println!("裝置連線狀態    ：{}", describe_hresult(status_hr));
    println!("初始化旗標      ：0x{:08X}", sensor.initialization_flags());

    if status_hr != S_OK {
        println!("[提示] 感測器目前非 S_OK 狀態，仍將嘗試讀取馬達資訊...");
    }

    // 嘗試讀取馬達仰角
    match sensor.get_elevation_angle() {
        Ok(angle) => println!("目前俯仰角      ：{}°（範圍 {}° ~ +{}°）", angle, ELEVATION_MIN, ELEVATION_MAX),
        Err(e) => println!("目前俯仰角      ：讀取失敗（{}）", e),
    }

    // 嘗試讀取加速度計並換算大約傾角（鏡頭朝下時重力在 +Z 軸投影為正，因此仰角取負號）
    match sensor.get_accelerometer() {
        Ok(acc) => {
            let pitch_deg = (-acc.z).atan2(-acc.y).to_degrees();
            let roll_deg = acc.x.atan2(-acc.y).to_degrees();
            println!(
                "加速度計 (g)    ：X={:+.3}, Y={:+.3}, Z={:+.3}",
                acc.x, acc.y, acc.z
            );
            println!(
                "估算機身姿態    ：前後仰角 {:+.1}° / 左右橫滾 {:+.1}°",
                pitch_deg, roll_deg
            );
        }
        Err(e) => println!("加速度計 (g)    ：讀取失敗（{}）", e),
    }

    println!(
        "初始化模式      ：{}",
        match sensor.init_flags_used() {
            None => "無需主動呼叫 NuiInitialize（零衝突）".to_string(),
            Some(0) => "NuiInitialize(0)（不佔用影像/深度串流）".to_string(),
            Some(0x1000_0000) => "NuiInitialize(USES_AUDIO)（僅音訊旗標，不佔用影像串流）".to_string(),
            Some(flags) => format!("NuiInitialize(0x{:08X})（備援模式，可能佔用串流）", flags),
        }
    );

    Ok(())
}

/// 僅讀取並顯示目前俯仰角
fn cmd_get(sensor: &mut KinectSensor<'_>) -> Result<(), String> {
    let angle = sensor.get_elevation_angle()?;
    println!("{}°", angle);
    Ok(())
}

/// 設定絕對俯仰角並於移動後回讀實際位置
fn cmd_set(sensor: &mut KinectSensor<'_>, target: i32) -> Result<(), String> {
    let clamped = target.clamp(ELEVATION_MIN, ELEVATION_MAX);
    if clamped != target {
        println!(
            "[提示] 輸入角度 {}° 超出硬體範圍，已自動限制為 {}°",
            target, clamped
        );
    }

    println!("正在將 Kinect 調整至 {}°...", clamped);
    sensor.set_elevation_angle(clamped)?;

    // 稍候片刻再讀取實際角度，確認馬達已到位
    thread::sleep(Duration::from_millis(300));
    match sensor.get_elevation_angle() {
        Ok(actual) => println!("調整完成！目前實際俯仰角：{}°", actual),
        Err(_) => println!("已送出調整指令至 {}°。", clamped),
    }
    Ok(())
}

/// 依據目前角度進行相對增減調整
fn cmd_relative(sensor: &mut KinectSensor<'_>, delta: i32) -> Result<(), String> {
    let current = sensor.get_elevation_angle()?;
    let target = (current + delta).clamp(ELEVATION_MIN, ELEVATION_MAX);
    println!("目前角度：{}°，目標角度：{}°（變化 {:+}°）", current, target, target - current);
    if target == current {
        println!("已達硬體極限角度，無需移動馬達。");
        return Ok(());
    }
    cmd_set(sensor, target)
}

/// 互動式終端微調模式（方便邊看視訊預覽邊調整角度，並內建馬達冷卻保護）
fn cmd_interactive(sensor: &mut KinectSensor<'_>) -> Result<(), String> {
    println!("=== Kinect 互動式俯仰角控制 ===");
    println!("輸入指令後按 Enter：");
    println!("  u / +      向上 3°     |  d / -      向下 3°");
    println!("  uu / ++    向上 6°     |  dd / --    向下 6°");
    println!("  0 / c      歸零 (0°)   |  數字       直接設定角度（如 10 或 -8）");
    println!("  r          重新讀取    |  q          離開");
    println!("（為保護馬達齒輪，兩次移動間自動保留 1.2 秒冷卻時間）\n");

    let mut last_move: Option<Instant> = None;
    let stdin = io::stdin();

    // 啟動時先顯示目前角度
    if let Ok(angle) = sensor.get_elevation_angle() {
        println!("目前角度：{}°", angle);
    }

    loop {
        print!("kinect> ");
        io::stdout().flush().ok();

        let mut line = String::new();
        if stdin.read_line(&mut line).is_err() {
            break;
        }
        let input = line.trim();
        if input.is_empty() {
            continue;
        }
        if matches!(input, "q" | "quit" | "exit") {
            println!("已離開互動模式。");
            break;
        }
        if input == "r" {
            match sensor.get_elevation_angle() {
                Ok(a) => println!("目前角度：{}°", a),
                Err(e) => eprintln!("[錯誤] {}", e),
            }
            continue;
        }

        // 解析目標角度或相對變化量
        let target_result: Result<i32, String> = match input {
            "u" | "+" => sensor.get_elevation_angle().map(|a| a + 3),
            "uu" | "++" => sensor.get_elevation_angle().map(|a| a + 6),
            "d" | "-" => sensor.get_elevation_angle().map(|a| a - 3),
            "dd" | "--" => sensor.get_elevation_angle().map(|a| a - 6),
            "c" | "center" => Ok(0),
            num => num
                .parse::<i32>()
                .map_err(|_| format!("無效指令：'{}'（可輸入 u/d/0/數字/r/q）", num)),
        };

        let target = match target_result {
            Ok(t) => t.clamp(ELEVATION_MIN, ELEVATION_MAX),
            Err(e) => {
                eprintln!("[錯誤] {}", e);
                continue;
            }
        };

        // 檢查馬達冷卻時間，若間隔太短自動等待補齊
        if let Some(prev) = last_move {
            let elapsed = prev.elapsed();
            if elapsed < MOTOR_COOLDOWN {
                let wait = MOTOR_COOLDOWN - elapsed;
                println!("（馬達冷卻保護中，等待 {:.1} 秒...）", wait.as_secs_f32());
                thread::sleep(wait);
            }
        }

        match sensor.set_elevation_angle(target) {
            Ok(applied) => {
                last_move = Some(Instant::now());
                println!("已調整至 {}°", applied);
            }
            Err(e) => eprintln!("[錯誤] {}", e),
        }
    }

    Ok(())
}
