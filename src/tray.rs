//! Windows 系統匣常駐與全域快捷鍵模組（Phase 7）
//!
//! 透過獨立 Win32 訊息迴圈執行緒建立系統匣圖示（`Shell_NotifyIconW`）、
//! 右鍵快捷選單與全域快捷鍵（`RegisterHotKey`），即使主視窗縮小隱藏至系統匣，
//! 仍可在任何應用程式中隨時微調 Kinect 仰角或切換暫離遮罩。

use eframe::egui;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateDIBSection, DIB_RGB_COLORS, DeleteObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
    VK_DOWN, VK_H, VK_M, VK_UP,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos,
    GetMessageW, HICON, ICONINFO, IsWindowVisible, LoadIconW, MF_SEPARATOR, MF_STRING, MSG,
    PostMessageW, PostQuitMessage, RegisterClassW, SW_HIDE, SW_RESTORE, SW_SHOW,
    SetForegroundWindow, ShowWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TrackPopupMenu,
    TranslateMessage, WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_HOTKEY, WM_LBUTTONUP,
    WM_RBUTTONUP, WNDCLASSW,
};
use windows::core::PCWSTR;

/// 自訂視窗訊息：系統匣圖示回呼與主動結束執行緒通知
const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
const WM_TRAY_EXIT: u32 = WM_APP + 2;

/// 右鍵選單項目 ID
const MENU_SHOW_HIDE: usize = 1001;
const MENU_TOGGLE_AWAY: usize = 1002;
const MENU_TOGGLE_VCAM: usize = 1003;
const MENU_TILT_UP: usize = 1004;
const MENU_TILT_DOWN: usize = 1005;
const MENU_TILT_ZERO: usize = 1006;
const MENU_EXIT_APP: usize = 1007;

/// 全域快捷鍵 ID（搭配 Ctrl + Alt）
const HK_TOGGLE_AWAY: i32 = 1; // Ctrl + Alt + M
const HK_TILT_UP: i32 = 2;     // Ctrl + Alt + Up
const HK_TILT_DOWN: i32 = 3;   // Ctrl + Alt + Down
const HK_TILT_ZERO: i32 = 4;   // Ctrl + Alt + 0
const HK_SHOW_HIDE: i32 = 5;   // Ctrl + Alt + H

/// 由系統匣選單或全域快捷鍵觸發的事件
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ToggleWindow,
    ToggleAwayMask,
    ToggleMirror,
    ToggleVirtualCam,
    TiltDelta(i32),
    TiltZero,
    ExitApp,
}

/// 系統匣與全域快捷鍵服務控制代碼（於 `Drop` 時自動移除圖示並結束背景執行緒）
pub struct TrayController {
    hwnd_raw: usize,
    hotkeys_enabled: Arc<AtomicBool>,
    thread_handle: Option<JoinHandle<()>>,
}

impl TrayController {
    /// 啟動系統匣圖示與全域快捷鍵背景訊息執行緒
    pub fn start(
        ctx: egui::Context,
        action_tx: Sender<TrayAction>,
        initial_hotkeys_enabled: bool,
        force_exit: Arc<AtomicBool>,
        window_visible: Arc<AtomicBool>,
        main_hwnd: Arc<AtomicUsize>,
    ) -> Self {
        let hotkeys_enabled = Arc::new(AtomicBool::new(initial_hotkeys_enabled));
        let hk_flag = Arc::clone(&hotkeys_enabled);

        let (hwnd_tx, hwnd_rx) = std::sync::mpsc::channel::<usize>();
        let handle = thread::spawn(move || {
            run_tray_message_loop(
                ctx,
                action_tx,
                hk_flag,
                force_exit,
                window_visible,
                main_hwnd,
                hwnd_tx,
            );
        });

        let hwnd_raw = hwnd_rx.recv().unwrap_or(0);
        Self {
            hwnd_raw,
            hotkeys_enabled,
            thread_handle: Some(handle),
        }
    }

    /// 動態更新是否啟用全域快捷鍵
    pub fn set_hotkeys_enabled(&self, enabled: bool) {
        self.hotkeys_enabled.store(enabled, Ordering::Relaxed);
    }
}

impl Drop for TrayController {
    /// 通知背景訊息迴圈清除系統匣圖示並退出
    fn drop(&mut self) {
        if self.hwnd_raw != 0 {
            let hwnd = HWND(self.hwnd_raw as *mut _);
            unsafe {
                let _ = PostMessageW(hwnd, WM_TRAY_EXIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(handle) = self.thread_handle.take() {
            let _ = handle.join();
        }
    }
}

/// 儲存於系統匣隱藏視窗 `GWLP_USERDATA` 的狀態指標包裝（僅在訊息迴圈執行緒存取）
struct TrayWindowContext {
    ctx: egui::Context,
    action_tx: Sender<TrayAction>,
    hotkeys_enabled: Arc<AtomicBool>,
    force_exit: Arc<AtomicBool>,
    window_visible: Arc<AtomicBool>,
    main_hwnd: Arc<AtomicUsize>,
}

/// 取得主視窗 Win32 HWND（若尚未快取則依視窗標題搜尋並快取）
fn resolve_main_hwnd(main_hwnd: &AtomicUsize) -> Option<HWND> {
    let cached = main_hwnd.load(Ordering::SeqCst);
    if cached != 0 {
        return Some(HWND(cached as *mut _));
    }
    let title = to_wide_null("Kinect 360 Studio — 通用虛擬鏡頭、手勢與即時特效");
    let found = unsafe { FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr())) }.ok()?;
    if !found.0.is_null() {
        main_hwnd.store(found.0 as usize, Ordering::SeqCst);
        Some(found)
    } else {
        None
    }
}

/// 直接透過 Win32 `ShowWindow` 切換主視窗顯示／隱藏（完全繞過 eframe 隱藏時不喚醒的問題）
fn dispatch_tray_toggle_window(ctx: &TrayWindowContext) {
    if let Some(target_hwnd) = resolve_main_hwnd(&ctx.main_hwnd) {
        let currently_visible = unsafe { IsWindowVisible(target_hwnd).as_bool() };
        let next_visible = !currently_visible;
        ctx.window_visible.store(next_visible, Ordering::SeqCst);
        unsafe {
            if next_visible {
                let _ = ShowWindow(target_hwnd, SW_RESTORE);
                let _ = ShowWindow(target_hwnd, SW_SHOW);
                let _ = SetForegroundWindow(target_hwnd);
            } else {
                let _ = ShowWindow(target_hwnd, SW_HIDE);
            }
        }
        if next_visible {
            ctx.ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.ctx.request_repaint();
        }
        return;
    }

    let next_visible = !ctx.window_visible.load(Ordering::SeqCst);
    ctx.window_visible.store(next_visible, Ordering::SeqCst);
    ctx.ctx
        .send_viewport_cmd(egui::ViewportCommand::Visible(next_visible));
    if next_visible {
        ctx.ctx
            .send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }
    ctx.ctx.request_repaint();
}

/// 將 Rust 字串轉為結尾含 0 的 UTF-16 緩衝區
fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

/// 產生 32x32 藍青色攝影機圖示作為系統匣圖示（免外部 `.ico` 檔案）
unsafe fn create_tray_icon() -> Option<HICON> {
    const SIZE: i32 = 32;
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: SIZE,
            biHeight: -SIZE, // Top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bits_ptr: *mut std::ffi::c_void = ptr::null_mut();
    let hbm_color = unsafe {
        CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
    }
    .ok()?;
    if bits_ptr.is_null() {
        unsafe {
            let _ = DeleteObject(hbm_color);
        }
        return None;
    }

    // 繪製圓角藍底＋中央白色鏡頭圓環（BGRA 格式）
    let pixels = unsafe { std::slice::from_raw_parts_mut(bits_ptr as *mut u8, (SIZE * SIZE * 4) as usize) };
    for y in 0..SIZE {
        for x in 0..SIZE {
            let idx = ((y * SIZE + x) * 4) as usize;
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let dist = (dx * dx + dy * dy).sqrt();

            if dist > 14.8 {
                pixels[idx..idx + 4].copy_from_slice(&[0, 0, 0, 0]);
            } else if dist < 4.5 {
                // 鏡頭核心（亮青色）
                pixels[idx..idx + 4].copy_from_slice(&[248, 189, 56, 255]);
            } else if dist < 7.8 {
                // 鏡頭白環
                pixels[idx..idx + 4].copy_from_slice(&[245, 245, 245, 255]);
            } else {
                // 深藍底色
                pixels[idx..idx + 4].copy_from_slice(&[190, 95, 30, 255]);
            }
        }
    }

    let hbm_mask = unsafe {
        CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
    }
    .ok()?;

    let icon_info = ICONINFO {
        fIcon: true.into(),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: hbm_mask,
        hbmColor: hbm_color,
    };
    let hicon = unsafe { CreateIconIndirect(&icon_info) }.ok();
    unsafe {
        let _ = DeleteObject(hbm_color);
        let _ = DeleteObject(hbm_mask);
    }
    hicon
}

/// 註冊或註銷系統全域快捷鍵（`Ctrl + Alt + M / H / Up / Down / 0`）
unsafe fn register_all_hotkeys(hwnd: HWND) {
    let mods = HOT_KEY_MODIFIERS(MOD_CONTROL.0 | MOD_ALT.0 | MOD_NOREPEAT.0);
    unsafe {
        let _ = RegisterHotKey(hwnd, HK_TOGGLE_AWAY, mods, VK_M.0 as u32);
        let _ = RegisterHotKey(hwnd, HK_TILT_UP, mods, VK_UP.0 as u32);
        let _ = RegisterHotKey(hwnd, HK_TILT_DOWN, mods, VK_DOWN.0 as u32);
        let _ = RegisterHotKey(hwnd, HK_TILT_ZERO, mods, b'0' as u32);
        let _ = RegisterHotKey(hwnd, HK_SHOW_HIDE, mods, VK_H.0 as u32);
    }
}

/// 解除所有全域快捷鍵註冊
unsafe fn unregister_all_hotkeys(hwnd: HWND) {
    for id in [
        HK_TOGGLE_AWAY,
        HK_TILT_UP,
        HK_TILT_DOWN,
        HK_TILT_ZERO,
        HK_SHOW_HIDE,
    ] {
        unsafe {
            let _ = UnregisterHotKey(hwnd, id);
        }
    }
}

/// 顯示系統匣右鍵功能選單
unsafe fn show_tray_context_menu(hwnd: HWND, ctx: &TrayWindowContext) {
    let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
        return;
    };

    let items: &[(Option<(usize, &str)>, bool)] = &[
        (Some((MENU_SHOW_HIDE, "顯示 / 隱藏主視窗 (Ctrl+Alt+H)")), false),
        (Some((MENU_TOGGLE_AWAY, "切換暫離圖卡遮罩 (Ctrl+Alt+M)")), false),
        (Some((MENU_TOGGLE_VCAM, "啟動 / 停止虛擬鏡頭")), false),
        (None, true),
        (Some((MENU_TILT_UP, "Kinect 上抬 +2° (Ctrl+Alt+↑)")), false),
        (Some((MENU_TILT_DOWN, "Kinect 壓低 -2° (Ctrl+Alt+↓)")), false),
        (Some((MENU_TILT_ZERO, "Kinect 歸零 0° (Ctrl+Alt+0)")), false),
        (None, true),
        (Some((MENU_EXIT_APP, "完全結束 Kinect 360 Studio")), false),
    ];

    for (item, is_sep) in items {
        if *is_sep {
            unsafe {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            }
        } else if let Some((id, label)) = item {
            let wide = to_wide_null(label);
            unsafe {
                let _ = AppendMenuW(menu, MF_STRING, *id, PCWSTR(wide.as_ptr()));
            }
        }
    }

    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            0,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
    }
    ctx.ctx.request_repaint();
}

/// 執行系統匣與全域快捷鍵的 Win32 訊息迴圈
fn run_tray_message_loop(
    ctx: egui::Context,
    action_tx: Sender<TrayAction>,
    hotkeys_enabled: Arc<AtomicBool>,
    force_exit: Arc<AtomicBool>,
    window_visible: Arc<AtomicBool>,
    main_hwnd: Arc<AtomicUsize>,
    hwnd_tx: Sender<usize>,
) {
    let class_name = to_wide_null("Kinect360StudioTrayWndClass");
    let hinstance = unsafe { GetModuleHandleW(None) }.unwrap_or_default();

    let wc = WNDCLASSW {
        lpfnWndProc: Some(tray_wnd_proc),
        hInstance: hinstance.into(),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    unsafe {
        RegisterClassW(&wc);
    }

    let wnd_ctx = Box::new(TrayWindowContext {
        ctx: ctx.clone(),
        action_tx,
        hotkeys_enabled,
        force_exit,
        window_visible,
        main_hwnd,
    });
    let ctx_ptr = Box::into_raw(wnd_ctx);

    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR::null(),
            Default::default(),
            0,
            0,
            0,
            0,
            None,
            None,
            hinstance,
            Some(ctx_ptr as *const _),
        )
    }
    .unwrap_or_default();

    if hwnd.0.is_null() {
        unsafe {
            drop(Box::from_raw(ctx_ptr));
        }
        let _ = hwnd_tx.send(0);
        return;
    }

    // 儲存使用者資料指標供 WndProc 讀取
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
            hwnd,
            windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
            ctx_ptr as isize,
        );
    }

    // 優先載入執行檔內嵌的精美圖示資源 (ID=1)，若無則退回動態繪製圖示
    let hicon_res = unsafe { LoadIconW(hinstance, PCWSTR(1usize as *const u16)) }.ok();
    let (hicon, owns_icon) = match hicon_res {
        Some(ic) => (Some(ic), false),
        None => (unsafe { create_tray_icon() }, true),
    };
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY_CALLBACK,
        hIcon: hicon.unwrap_or_default(),
        ..Default::default()
    };
    let tip = "Kinect 360 Studio (左鍵顯示視窗 / 右鍵選單)";
    let tip_wide: Vec<u16> = tip.encode_utf16().collect();
    let copy_len = tip_wide.len().min(nid.szTip.len() - 1);
    nid.szTip[..copy_len].copy_from_slice(&tip_wide[..copy_len]);

    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
        register_all_hotkeys(hwnd);
    }

    let _ = hwnd_tx.send(hwnd.0 as usize);

    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, HWND::default(), 0, 0).into() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        unregister_all_hotkeys(hwnd);
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        if owns_icon {
            if let Some(ic) = hicon {
                let _ = DestroyIcon(ic);
            }
        }
        drop(Box::from_raw(ctx_ptr));
    }
}

/// 系統匣隱藏視窗的 Win32 訊息處理函式
unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr_raw = unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
            hwnd,
            windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
        )
    };
    let ctx_opt = if ptr_raw != 0 {
        Some(unsafe { &*(ptr_raw as *const TrayWindowContext) })
    } else {
        None
    };

    match msg {
        WM_TRAY_CALLBACK => {
            if let Some(ctx) = ctx_opt {
                match lparam.0 as u32 {
                    WM_LBUTTONUP => {
                        dispatch_tray_toggle_window(ctx);
                    }
                    WM_RBUTTONUP => unsafe {
                        show_tray_context_menu(hwnd, ctx);
                    },
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            if let Some(ctx) = ctx_opt {
                let action = match wparam.0 & 0xFFFF {
                    MENU_SHOW_HIDE => Some(TrayAction::ToggleWindow),
                    MENU_TOGGLE_AWAY => Some(TrayAction::ToggleAwayMask),
                    MENU_TOGGLE_VCAM => Some(TrayAction::ToggleVirtualCam),
                    MENU_TILT_UP => Some(TrayAction::TiltDelta(2)),
                    MENU_TILT_DOWN => Some(TrayAction::TiltDelta(-2)),
                    MENU_TILT_ZERO => Some(TrayAction::TiltZero),
                    MENU_EXIT_APP => Some(TrayAction::ExitApp),
                    _ => None,
                };
                if let Some(act) = action {
                    if act == TrayAction::ExitApp {
                        ctx.force_exit.store(true, Ordering::SeqCst);
                        let _ = ctx.action_tx.send(TrayAction::ExitApp);
                        if let Some(target_hwnd) = resolve_main_hwnd(&ctx.main_hwnd) {
                            unsafe {
                                let _ = ShowWindow(target_hwnd, SW_SHOW);
                                let _ = PostMessageW(target_hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
                            }
                        }
                        ctx.ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                        ctx.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        ctx.ctx.request_repaint();
                        unsafe {
                            let _ = DestroyWindow(hwnd);
                        }
                        // 安全保底：若背景裝置阻塞導致 900ms 內未退出，強制結束行程
                        thread::spawn(|| {
                            thread::sleep(std::time::Duration::from_millis(900));
                            std::process::exit(0);
                        });
                    } else if act == TrayAction::ToggleWindow {
                        dispatch_tray_toggle_window(ctx);
                    } else {
                        let _ = ctx.action_tx.send(act);
                        ctx.ctx.request_repaint();
                    }
                }
            }
            LRESULT(0)
        }
        WM_HOTKEY => {
            if let Some(ctx) = ctx_opt {
                if ctx.hotkeys_enabled.load(Ordering::Relaxed) {
                    let action = match wparam.0 as i32 {
                        HK_TOGGLE_AWAY => Some(TrayAction::ToggleAwayMask),
                        HK_TILT_UP => Some(TrayAction::TiltDelta(2)),
                        HK_TILT_DOWN => Some(TrayAction::TiltDelta(-2)),
                        HK_TILT_ZERO => Some(TrayAction::TiltZero),
                        HK_SHOW_HIDE => Some(TrayAction::ToggleWindow),
                        _ => None,
                    };
                    if let Some(act) = action {
                        if act == TrayAction::ToggleWindow {
                            dispatch_tray_toggle_window(ctx);
                        } else {
                            let _ = ctx.action_tx.send(act);
                            ctx.ctx.request_repaint();
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_TRAY_EXIT => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
