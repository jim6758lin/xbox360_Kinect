//! `IMFActivate` COM 實作模組
//!
//! Windows 11 `FrameServer` 在啟動虛擬鏡頭時，會先依 CLSID 實例化 `IMFActivate`，
//! 注入虛擬鏡頭符號連結等屬性，再呼叫 `ActivateObject(IID_IMFMediaSource)` 建立媒體來源。

use crate::source::VirtualCamMediaSource;
use crate::{dec_object_count, inc_object_count, vcam_log};
use std::ffi::c_void;
use std::sync::Mutex;
use windows::Win32::Foundation::{BOOL, E_POINTER};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFActivate_Impl, IMFAttributes, IMFAttributes_Impl, IMFMediaSource,
    MF_ATTRIBUTE_TYPE, MF_ATTRIBUTES_MATCH_TYPE, MFCreateAttributes,
};
use windows::core::{GUID, IUnknown, Interface, PCWSTR, PROPVARIANT, PWSTR, Result, implement};

/// 實作 `IMFActivate`（繼承自 `IMFAttributes`）供 FrameServer 啟動虛擬鏡頭媒體來源
#[implement(IMFActivate)]
pub(crate) struct VirtualCamActivate {
    attributes: IMFAttributes,
    source: Mutex<Option<IMFMediaSource>>,
}

impl VirtualCamActivate {
    /// 建立新的 `VirtualCamActivate` 實例並配置內部屬性容器
    pub(crate) fn new() -> Result<Self> {
        let mut attrs: Option<IMFAttributes> = None;
        unsafe {
            MFCreateAttributes(&mut attrs, 8)?;
        }
        inc_object_count();
        Ok(Self {
            attributes: attrs.ok_or_else(|| windows::core::Error::from(E_POINTER))?,
            source: Mutex::new(None),
        })
    }
}

impl Drop for VirtualCamActivate {
    /// 釋放物件時遞減 COM 存活計數
    fn drop(&mut self) {
        dec_object_count();
    }
}

impl IMFActivate_Impl for VirtualCamActivate_Impl {
    /// 建立或回傳 `VirtualCamMediaSource` 並查詢呼叫端指定的介面
    fn ActivateObject(&self, riid: *const GUID, ppv: *mut *mut c_void) -> Result<()> {
        if ppv.is_null() || riid.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *ppv = std::ptr::null_mut();
        }

        let target_iid = unsafe { *riid };
        vcam_log(&format!("Activate::ActivateObject IID={:?}", target_iid));

        let mut guard = self.source.lock().unwrap();
        let src = if let Some(existing) = guard.as_ref() {
            existing.clone()
        } else {
            let created = VirtualCamMediaSource::create(&self.attributes)?;
            *guard = Some(created.clone());
            created
        };

        let hr = unsafe { src.query(&target_iid, ppv) };
        if hr.is_err() {
            vcam_log(&format!(
                "Activate::ActivateObject QueryInterface failed hr=0x{:08X}",
                hr.0 as u32
            ));
            return Err(hr.into());
        }
        Ok(())
    }

    /// 關閉已啟動的媒體來源物件
    fn ShutdownObject(&self) -> Result<()> {
        vcam_log("Activate::ShutdownObject");
        if let Some(src) = self.source.lock().unwrap().take() {
            unsafe {
                let _ = src.Shutdown();
            }
        }
        Ok(())
    }

    /// 中斷與已啟動媒體來源的參考連結（不主動呼叫 Shutdown）
    fn DetachObject(&self) -> Result<()> {
        vcam_log("Activate::DetachObject");
        let _ = self.source.lock().unwrap().take();
        Ok(())
    }
}

// ============================================================================
// 將 IMFAttributes 所有方法完整委派給內部 MFCreateAttributes 實例
// ============================================================================
impl IMFAttributes_Impl for VirtualCamActivate_Impl {
    fn GetItem(&self, guidkey: *const GUID, pvalue: *mut PROPVARIANT) -> Result<()> {
        let opt = (!pvalue.is_null()).then_some(pvalue);
        unsafe { self.attributes.GetItem(guidkey, opt) }
    }

    fn GetItemType(&self, guidkey: *const GUID) -> Result<MF_ATTRIBUTE_TYPE> {
        unsafe { self.attributes.GetItemType(guidkey) }
    }

    fn CompareItem(&self, guidkey: *const GUID, value: *const PROPVARIANT) -> Result<BOOL> {
        unsafe { self.attributes.CompareItem(guidkey, value) }
    }

    fn Compare(
        &self,
        ptheirs: Option<&IMFAttributes>,
        matchtype: MF_ATTRIBUTES_MATCH_TYPE,
    ) -> Result<BOOL> {
        unsafe { self.attributes.Compare(ptheirs, matchtype) }
    }

    fn GetUINT32(&self, guidkey: *const GUID) -> Result<u32> {
        unsafe { self.attributes.GetUINT32(guidkey) }
    }

    fn GetUINT64(&self, guidkey: *const GUID) -> Result<u64> {
        unsafe { self.attributes.GetUINT64(guidkey) }
    }

    fn GetDouble(&self, guidkey: *const GUID) -> Result<f64> {
        unsafe { self.attributes.GetDouble(guidkey) }
    }

    fn GetGUID(&self, guidkey: *const GUID) -> Result<GUID> {
        unsafe { self.attributes.GetGUID(guidkey) }
    }

    fn GetStringLength(&self, guidkey: *const GUID) -> Result<u32> {
        unsafe { self.attributes.GetStringLength(guidkey) }
    }

    fn GetString(
        &self,
        guidkey: *const GUID,
        pwszvalue: PWSTR,
        cchbufsize: u32,
        pcchlength: *mut u32,
    ) -> Result<()> {
        if pwszvalue.is_null() {
            return Err(E_POINTER.into());
        }
        let slice = unsafe { std::slice::from_raw_parts_mut(pwszvalue.0, cchbufsize as usize) };
        let opt_len = (!pcchlength.is_null()).then_some(pcchlength);
        unsafe { self.attributes.GetString(guidkey, slice, opt_len) }
    }

    fn GetAllocatedString(
        &self,
        guidkey: *const GUID,
        ppwszvalue: *mut PWSTR,
        pcchlength: *mut u32,
    ) -> Result<()> {
        unsafe {
            self.attributes
                .GetAllocatedString(guidkey, ppwszvalue, pcchlength)
        }
    }

    fn GetBlobSize(&self, guidkey: *const GUID) -> Result<u32> {
        unsafe { self.attributes.GetBlobSize(guidkey) }
    }

    fn GetBlob(
        &self,
        guidkey: *const GUID,
        pbuf: *mut u8,
        cbbufsize: u32,
        pcbblobsize: *mut u32,
    ) -> Result<()> {
        if pbuf.is_null() {
            return Err(E_POINTER.into());
        }
        let slice = unsafe { std::slice::from_raw_parts_mut(pbuf, cbbufsize as usize) };
        let opt_size = (!pcbblobsize.is_null()).then_some(pcbblobsize);
        unsafe { self.attributes.GetBlob(guidkey, slice, opt_size) }
    }

    fn GetAllocatedBlob(
        &self,
        guidkey: *const GUID,
        ppbuf: *mut *mut u8,
        pcbsize: *mut u32,
    ) -> Result<()> {
        unsafe { self.attributes.GetAllocatedBlob(guidkey, ppbuf, pcbsize) }
    }

    fn GetUnknown(&self, guidkey: *const GUID, riid: *const GUID, ppv: *mut *mut c_void) -> Result<()> {
        if riid.is_null() || ppv.is_null() {
            return Err(E_POINTER.into());
        }
        let unk: IUnknown = unsafe { self.attributes.GetUnknown(guidkey)? };
        unsafe { unk.query(riid, ppv).ok() }
    }

    fn SetItem(&self, guidkey: *const GUID, value: *const PROPVARIANT) -> Result<()> {
        unsafe { self.attributes.SetItem(guidkey, value) }
    }

    fn DeleteItem(&self, guidkey: *const GUID) -> Result<()> {
        unsafe { self.attributes.DeleteItem(guidkey) }
    }

    fn DeleteAllItems(&self) -> Result<()> {
        unsafe { self.attributes.DeleteAllItems() }
    }

    fn SetUINT32(&self, guidkey: *const GUID, unvalue: u32) -> Result<()> {
        unsafe { self.attributes.SetUINT32(guidkey, unvalue) }
    }

    fn SetUINT64(&self, guidkey: *const GUID, unvalue: u64) -> Result<()> {
        unsafe { self.attributes.SetUINT64(guidkey, unvalue) }
    }

    fn SetDouble(&self, guidkey: *const GUID, fvalue: f64) -> Result<()> {
        unsafe { self.attributes.SetDouble(guidkey, fvalue) }
    }

    fn SetGUID(&self, guidkey: *const GUID, guidvalue: *const GUID) -> Result<()> {
        unsafe { self.attributes.SetGUID(guidkey, guidvalue) }
    }

    fn SetString(&self, guidkey: *const GUID, wszvalue: &PCWSTR) -> Result<()> {
        unsafe { self.attributes.SetString(guidkey, *wszvalue) }
    }

    fn SetBlob(&self, guidkey: *const GUID, pbuf: *const u8, cbbufsize: u32) -> Result<()> {
        let slice = if pbuf.is_null() || cbbufsize == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(pbuf, cbbufsize as usize) }
        };
        unsafe { self.attributes.SetBlob(guidkey, slice) }
    }

    fn SetUnknown(&self, guidkey: *const GUID, punknown: Option<&IUnknown>) -> Result<()> {
        unsafe { self.attributes.SetUnknown(guidkey, punknown) }
    }

    fn LockStore(&self) -> Result<()> {
        unsafe { self.attributes.LockStore() }
    }

    fn UnlockStore(&self) -> Result<()> {
        unsafe { self.attributes.UnlockStore() }
    }

    fn GetCount(&self) -> Result<u32> {
        unsafe { self.attributes.GetCount() }
    }

    fn GetItemByIndex(
        &self,
        unindex: u32,
        pguidkey: *mut GUID,
        pvalue: *mut PROPVARIANT,
    ) -> Result<()> {
        let opt = (!pvalue.is_null()).then_some(pvalue);
        unsafe { self.attributes.GetItemByIndex(unindex, pguidkey, opt) }
    }

    fn CopyAllItems(&self, pdest: Option<&IMFAttributes>) -> Result<()> {
        unsafe { self.attributes.CopyAllItems(pdest) }
    }
}
