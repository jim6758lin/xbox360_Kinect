//! Windows 開機自動啟動管理模組（透過 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 寫入目前執行檔路徑）

use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegDeleteValueW,
    RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::core::PCWSTR;

const RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const VALUE_NAME: &str = "Kinect360Studio";

/// 將字串轉為以 null 結尾的 UTF-16 向量
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 檢查目前使用者是否已設定「開機自動啟動」
pub fn is_autostart_enabled() -> bool {
    let subkey = to_wide(RUN_SUBKEY);
    let val_name = to_wide(VALUE_NAME);
    unsafe {
        let mut hkey = Default::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        )
        .is_err()
        {
            return false;
        }
        let mut dtype = REG_VALUE_TYPE(0);
        let mut cb_data = 0u32;
        let exists = RegQueryValueExW(
            hkey,
            PCWSTR(val_name.as_ptr()),
            None,
            Some(&mut dtype),
            None,
            Some(&mut cb_data),
        )
        .is_ok();
        let _ = RegCloseKey(hkey);
        exists && cb_data > 2
    }
}

/// 開啟或關閉 Windows 開機自動啟動（寫入／移除目前執行檔的完整路徑）
pub fn set_autostart_enabled(enabled: bool) -> Result<(), String> {
    let subkey = to_wide(RUN_SUBKEY);
    let val_name = to_wide(VALUE_NAME);
    unsafe {
        let mut hkey = Default::default();
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_WRITE,
            &mut hkey,
        )
        .ok()
        .map_err(|e| format!("無法開啟 Windows 啟動登錄檔機碼：{}", e))?;

        let res = if enabled {
            let exe = std::env::current_exe()
                .map_err(|e| format!("無法取得目前執行檔路徑：{}", e))?;
            let quoted = format!("\"{}\"", exe.display());
            let wide_val = to_wide(&quoted);
            let bytes = std::slice::from_raw_parts(
                wide_val.as_ptr() as *const u8,
                wide_val.len() * std::mem::size_of::<u16>(),
            );
            RegSetValueExW(
                hkey,
                PCWSTR(val_name.as_ptr()),
                0,
                REG_SZ,
                Some(bytes),
            )
            .ok()
            .map_err(|e| format!("寫入開機自動啟動失敗：{}", e))
        } else {
            // 若原本不存在該機碼值則視為成功關閉
            let _ = RegDeleteValueW(hkey, PCWSTR(val_name.as_ptr()));
            Ok(())
        };

        let _ = RegCloseKey(hkey);
        res
    }
}
