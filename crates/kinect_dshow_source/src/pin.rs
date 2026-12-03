//! DirectShow 輸出擷取 Pin（`IPin` + `IAMStreamConfig` + `IKsPropertySet`）與枚舉器實作

use crate::{
    MEDIASUBTYPE_RGB32_GUID, PIN_CATEGORY_CAPTURE_GUID, dec_object_count, dshow_log,
    inc_object_count, to_wide_null,
};
use kinect_vcam_ipc::{RGBA_FRAME_BYTES, VCAM_HEIGHT, VCAM_WIDTH};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::{E_INVALIDARG, E_NOTIMPL, E_POINTER, FALSE, S_FALSE, S_OK, TRUE};
use windows::Win32::Graphics::Gdi::BITMAPINFOHEADER;
use windows::Win32::Media::DirectShow::{
    AMPROPERTY_PIN_CATEGORY, ALLOCATOR_PROPERTIES, IAMStreamConfig, IAMStreamConfig_Impl,
    IBaseFilter, IEnumMediaTypes, IEnumMediaTypes_Impl, IEnumPins, IEnumPins_Impl, IMemAllocator,
    IMemInputPin, IPin, IPin_Impl, PINDIR_OUTPUT, PIN_DIRECTION, PIN_INFO, VFW_E_NOT_CONNECTED,
    VFW_E_TYPE_NOT_ACCEPTED, VIDEO_STREAM_CONFIG_CAPS,
};
use windows::Win32::Media::KernelStreaming::{
    IKsPropertySet, IKsPropertySet_Impl, KSDATAFORMAT_TYPE_VIDEO,
};
use windows::Win32::Media::MediaFoundation::{AM_MEDIA_TYPE, FORMAT_VideoInfo, VIDEOINFOHEADER};
use windows::Win32::System::Com::{CoTaskMemAlloc, CoTaskMemFree};
use windows::core::{GUID, HRESULT, Interface, PWSTR, implement};

/// DirectShow 標準 Pin 屬性集：`AMPROPSETID_Pin`
const AMPROPSETID_PIN_GUID: GUID = GUID::from_u128(0x9b00_f101_1567_11d1_b3f1_00aa003761c5);

/// 建立 640×480 @ 30fps `RGB32` 的 `AM_MEDIA_TYPE`（配置於 `CoTaskMemAlloc`）
unsafe fn alloc_rgb32_media_type() -> *mut AM_MEDIA_TYPE {
    let mt = unsafe { CoTaskMemAlloc(std::mem::size_of::<AM_MEDIA_TYPE>()) as *mut AM_MEDIA_TYPE };
    if mt.is_null() {
        return std::ptr::null_mut();
    }
    let vih_size = std::mem::size_of::<VIDEOINFOHEADER>();
    let vih = unsafe { CoTaskMemAlloc(vih_size) as *mut VIDEOINFOHEADER };
    if vih.is_null() {
        unsafe { CoTaskMemFree(Some(mt as *const c_void)) };
        return std::ptr::null_mut();
    }
    unsafe {
        std::ptr::write_bytes(vih, 0, 1);
        (*vih).rcSource.right = VCAM_WIDTH as i32;
        (*vih).rcSource.bottom = VCAM_HEIGHT as i32;
        (*vih).rcTarget.right = VCAM_WIDTH as i32;
        (*vih).rcTarget.bottom = VCAM_HEIGHT as i32;
        (*vih).dwBitRate = (VCAM_WIDTH * VCAM_HEIGHT * 4 * 8 * 30) as u32;
        (*vih).AvgTimePerFrame = 333_333;
        (*vih).bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: VCAM_WIDTH as i32,
            biHeight: VCAM_HEIGHT as i32,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: 0, // BI_RGB
            biSizeImage: RGBA_FRAME_BYTES as u32,
            ..Default::default()
        };

        std::ptr::write_bytes(mt, 0, 1);
        (*mt).majortype = KSDATAFORMAT_TYPE_VIDEO;
        (*mt).subtype = MEDIASUBTYPE_RGB32_GUID;
        (*mt).bFixedSizeSamples = TRUE;
        (*mt).bTemporalCompression = FALSE;
        (*mt).lSampleSize = RGBA_FRAME_BYTES as u32;
        (*mt).formattype = FORMAT_VideoInfo;
        (*mt).cbFormat = vih_size as u32;
        (*mt).pbFormat = vih as *mut u8;
    }
    mt
}

/// 複製 `AM_MEDIA_TYPE` 至呼叫端提供的結構
unsafe fn copy_media_type(dst: &mut AM_MEDIA_TYPE, src: &AM_MEDIA_TYPE) {
    *dst = src.clone();
    if src.cbFormat > 0 && !src.pbFormat.is_null() {
        let pb = unsafe { CoTaskMemAlloc(src.cbFormat as usize) as *mut u8 };
        if !pb.is_null() {
            unsafe {
                std::ptr::copy_nonoverlapping(src.pbFormat, pb, src.cbFormat as usize);
            }
            dst.pbFormat = pb;
        } else {
            dst.cbFormat = 0;
            dst.pbFormat = std::ptr::null_mut();
        }
    }
    dst.pUnk = std::mem::ManuallyDrop::new(None);
}

/// 檢查媒體格式是否為本 Pin 支援的 640×480 RGB32
fn is_supported_media_type(pmt: &AM_MEDIA_TYPE) -> bool {
    if pmt.majortype != KSDATAFORMAT_TYPE_VIDEO || pmt.subtype != MEDIASUBTYPE_RGB32_GUID {
        return false;
    }
    if pmt.formattype == FORMAT_VideoInfo
        && pmt.cbFormat as usize >= std::mem::size_of::<VIDEOINFOHEADER>()
        && !pmt.pbFormat.is_null()
    {
        let vih = unsafe { &*(pmt.pbFormat as *const VIDEOINFOHEADER) };
        return vih.bmiHeader.biWidth == VCAM_WIDTH as i32
            && vih.bmiHeader.biHeight.abs() == VCAM_HEIGHT as i32;
    }
    true
}

/// DirectShow 輸出擷取 Pin
#[implement(IPin, IAMStreamConfig, IKsPropertySet)]
pub struct KinectDShowPin {
    filter_raw: usize,
    filter_alive: Arc<AtomicBool>,
    connected_to: Mutex<Option<IPin>>,
    mem_input: Mutex<Option<IMemInputPin>>,
    allocator: Mutex<Option<IMemAllocator>>,
}

impl KinectDShowPin {
    pub fn new(filter_raw: usize, filter_alive: Arc<AtomicBool>) -> Self {
        inc_object_count();
        Self {
            filter_raw,
            filter_alive,
            connected_to: Mutex::new(None),
            mem_input: Mutex::new(None),
            allocator: Mutex::new(None),
        }
    }

    /// 由 `IPin` 轉回底層 `KinectDShowPin` 參考（供 Filter 存取推流目標與配置器）
    pub fn from_ipin(pin: &IPin) -> Option<&'static KinectDShowPin> {
        let impl_ref: &KinectDShowPin = unsafe { windows_core::AsImpl::as_impl(pin) };
        Some(unsafe { &*(impl_ref as *const KinectDShowPin) })
    }

    pub fn connected_sink(&self) -> Option<(IMemInputPin, IMemAllocator)> {
        let mem = self.mem_input.lock().unwrap().clone()?;
        let alloc = self.allocator.lock().unwrap().clone()?;
        Some((mem, alloc))
    }

    pub fn commit_allocator(&self) {
        if let Some(alloc) = self.allocator.lock().unwrap().as_ref() {
            unsafe {
                let _ = alloc.Commit();
            }
        }
    }

    pub fn decommit_allocator(&self) {
        if let Some(alloc) = self.allocator.lock().unwrap().as_ref() {
            unsafe {
                let _ = alloc.Decommit();
            }
        }
    }
}

impl Drop for KinectDShowPin {
    fn drop(&mut self) {
        dec_object_count();
    }
}

impl IPin_Impl for KinectDShowPin_Impl {
    fn Connect(
        &self,
        preceivepin: Option<&IPin>,
        pmt: *const AM_MEDIA_TYPE,
    ) -> windows::core::Result<()> {
        let Some(receive_pin) = preceivepin else {
            return Err(E_POINTER.into());
        };
        if !pmt.is_null() && !is_supported_media_type(unsafe { &*pmt }) {
            return Err(VFW_E_TYPE_NOT_ACCEPTED.into());
        }

        let mt_ptr = unsafe { alloc_rgb32_media_type() };
        if mt_ptr.is_null() {
            return Err(E_POINTER.into());
        }
        let res = unsafe { receive_pin.ReceiveConnection(&self.cast::<IPin>()?, mt_ptr) };
        unsafe {
            if !(*mt_ptr).pbFormat.is_null() {
                CoTaskMemFree(Some((*mt_ptr).pbFormat as *const c_void));
            }
            CoTaskMemFree(Some(mt_ptr as *const c_void));
        }
        res?;

        let mem_input: IMemInputPin = receive_pin.cast()?;
        let allocator = unsafe { mem_input.GetAllocator()? };
        let req = ALLOCATOR_PROPERTIES {
            cBuffers: 2,
            cbBuffer: RGBA_FRAME_BYTES as i32,
            cbAlign: 1,
            cbPrefix: 0,
        };
        unsafe {
            let _actual = allocator.SetProperties(&req)?;
            mem_input.NotifyAllocator(&allocator, FALSE)?;
        }

        *self.connected_to.lock().unwrap() = Some(receive_pin.clone());
        *self.mem_input.lock().unwrap() = Some(mem_input);
        *self.allocator.lock().unwrap() = Some(allocator);
        dshow_log("KinectDShowPin::Connect OK");
        Ok(())
    }

    fn ReceiveConnection(
        &self,
        _pconnector: Option<&IPin>,
        _pmt: *const AM_MEDIA_TYPE,
    ) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Disconnect(&self) -> windows::core::Result<()> {
        *self.connected_to.lock().unwrap() = None;
        *self.mem_input.lock().unwrap() = None;
        *self.allocator.lock().unwrap() = None;
        Ok(())
    }

    fn ConnectedTo(&self) -> windows::core::Result<IPin> {
        self.connected_to
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| VFW_E_NOT_CONNECTED.into())
    }

    fn ConnectionMediaType(&self, pmt: *mut AM_MEDIA_TYPE) -> windows::core::Result<()> {
        if pmt.is_null() {
            return Err(E_POINTER.into());
        }
        if self.connected_to.lock().unwrap().is_none() {
            return Err(VFW_E_NOT_CONNECTED.into());
        }
        let mt_ptr = unsafe { alloc_rgb32_media_type() };
        unsafe {
            copy_media_type(&mut *pmt, &*mt_ptr);
            if !(*mt_ptr).pbFormat.is_null() {
                CoTaskMemFree(Some((*mt_ptr).pbFormat as *const c_void));
            }
            CoTaskMemFree(Some(mt_ptr as *const c_void));
        }
        Ok(())
    }

    fn QueryPinInfo(&self, pinfo: *mut PIN_INFO) -> windows::core::Result<()> {
        if pinfo.is_null() {
            return Err(E_POINTER.into());
        }
        let info = unsafe { &mut *pinfo };
        // 僅在 Filter 尚未卸載時透過非擁有指標借用並 AddRef，避免 COM 循環參考洩漏
        info.pFilter = if self.filter_alive.load(Ordering::Acquire) && self.filter_raw != 0 {
            let ptr = self.filter_raw as *mut c_void;
            let borrowed = unsafe { IBaseFilter::from_raw_borrowed(&ptr) };
            std::mem::ManuallyDrop::new(borrowed.cloned())
        } else {
            std::mem::ManuallyDrop::new(None)
        };
        info.dir = PINDIR_OUTPUT;
        let name_w = to_wide_null("Capture");
        let n = name_w.len().min(info.achName.len());
        info.achName[..n].copy_from_slice(&name_w[..n]);
        Ok(())
    }

    fn QueryDirection(&self) -> windows::core::Result<PIN_DIRECTION> {
        Ok(PINDIR_OUTPUT)
    }

    fn QueryId(&self) -> windows::core::Result<PWSTR> {
        let name_w = to_wide_null("Capture");
        let bytes = name_w.len() * 2;
        let ptr = unsafe { CoTaskMemAlloc(bytes) as *mut u16 };
        if ptr.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            std::ptr::copy_nonoverlapping(name_w.as_ptr(), ptr, name_w.len());
        }
        Ok(PWSTR(ptr))
    }

    fn QueryAccept(&self, pmt: *const AM_MEDIA_TYPE) -> HRESULT {
        if pmt.is_null() {
            return E_POINTER;
        }
        if is_supported_media_type(unsafe { &*pmt }) {
            S_OK
        } else {
            S_FALSE
        }
    }

    fn EnumMediaTypes(&self) -> windows::core::Result<IEnumMediaTypes> {
        Ok(KinectEnumMediaTypes::new(0).into())
    }

    fn QueryInternalConnections(
        &self,
        _apintop: *mut Option<IPin>,
        npin: *mut u32,
    ) -> windows::core::Result<()> {
        if !npin.is_null() {
            unsafe { *npin = 0 };
        }
        Err(E_NOTIMPL.into())
    }

    fn EndOfStream(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn BeginFlush(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn EndFlush(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn NewSegment(&self, _tstart: i64, _tstop: i64, _drate: f64) -> windows::core::Result<()> {
        Ok(())
    }
}

impl IAMStreamConfig_Impl for KinectDShowPin_Impl {
    fn SetFormat(&self, pmt: *const AM_MEDIA_TYPE) -> windows::core::Result<()> {
        if pmt.is_null() {
            return Err(E_POINTER.into());
        }
        if is_supported_media_type(unsafe { &*pmt }) {
            Ok(())
        } else {
            Err(VFW_E_TYPE_NOT_ACCEPTED.into())
        }
    }

    fn GetFormat(&self) -> windows::core::Result<*mut AM_MEDIA_TYPE> {
        let ptr = unsafe { alloc_rgb32_media_type() };
        if ptr.is_null() {
            Err(E_POINTER.into())
        } else {
            Ok(ptr)
        }
    }

    fn GetNumberOfCapabilities(
        &self,
        picount: *mut i32,
        pisize: *mut i32,
    ) -> windows::core::Result<()> {
        dshow_log("KinectDShowPin::GetNumberOfCapabilities");
        if picount.is_null() || pisize.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *picount = 1;
            *pisize = std::mem::size_of::<VIDEO_STREAM_CONFIG_CAPS>() as i32;
        }
        Ok(())
    }

    fn GetStreamCaps(
        &self,
        iindex: i32,
        ppmt: *mut *mut AM_MEDIA_TYPE,
        pscc: *mut u8,
    ) -> windows::core::Result<()> {
        dshow_log(&format!("KinectDShowPin::GetStreamCaps idx={}", iindex));
        if iindex != 0 {
            return Err(S_FALSE.into());
        }
        if ppmt.is_null() || pscc.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *ppmt = alloc_rgb32_media_type();
            let caps = &mut *(pscc as *mut VIDEO_STREAM_CONFIG_CAPS);
            *caps = VIDEO_STREAM_CONFIG_CAPS {
                guid: FORMAT_VideoInfo,
                VideoStandard: 0,
                InputSize: windows::Win32::Foundation::SIZE {
                    cx: VCAM_WIDTH as i32,
                    cy: VCAM_HEIGHT as i32,
                },
                MinCroppingSize: windows::Win32::Foundation::SIZE {
                    cx: VCAM_WIDTH as i32,
                    cy: VCAM_HEIGHT as i32,
                },
                MaxCroppingSize: windows::Win32::Foundation::SIZE {
                    cx: VCAM_WIDTH as i32,
                    cy: VCAM_HEIGHT as i32,
                },
                CropGranularityX: 1,
                CropGranularityY: 1,
                CropAlignX: 1,
                CropAlignY: 1,
                MinOutputSize: windows::Win32::Foundation::SIZE {
                    cx: VCAM_WIDTH as i32,
                    cy: VCAM_HEIGHT as i32,
                },
                MaxOutputSize: windows::Win32::Foundation::SIZE {
                    cx: VCAM_WIDTH as i32,
                    cy: VCAM_HEIGHT as i32,
                },
                OutputGranularityX: 1,
                OutputGranularityY: 1,
                StretchTapsX: 0,
                StretchTapsY: 0,
                ShrinkTapsX: 0,
                ShrinkTapsY: 0,
                MinFrameInterval: 333_333,
                MaxFrameInterval: 333_333,
                MinBitsPerSecond: (VCAM_WIDTH * VCAM_HEIGHT * 4 * 8 * 30) as i32,
                MaxBitsPerSecond: (VCAM_WIDTH * VCAM_HEIGHT * 4 * 8 * 30) as i32,
            };
        }
        Ok(())
    }
}

impl IKsPropertySet_Impl for KinectDShowPin_Impl {
    fn Set(
        &self,
        _guidpropset: *const GUID,
        _dwpropid: u32,
        _pinstancedata: *const c_void,
        _cbinstancedata: u32,
        _ppropdata: *const c_void,
        _cbpropdata: u32,
    ) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Get(
        &self,
        guidpropset: *const GUID,
        dwpropid: u32,
        _pinstancedata: *const c_void,
        _cbinstancedata: u32,
        ppropdata: *mut c_void,
        cbpropdata: u32,
        pcbreturned: *mut u32,
    ) -> windows::core::Result<()> {
        if guidpropset.is_null() {
            return Err(E_POINTER.into());
        }
        if unsafe { *guidpropset } != AMPROPSETID_PIN_GUID
            || dwpropid != AMPROPERTY_PIN_CATEGORY.0 as u32
        {
            return Err(E_NOTIMPL.into());
        }
        if !pcbreturned.is_null() {
            unsafe { *pcbreturned = std::mem::size_of::<GUID>() as u32 };
        }
        if ppropdata.is_null() {
            return Ok(());
        }
        if (cbpropdata as usize) < std::mem::size_of::<GUID>() {
            return Err(E_INVALIDARG.into());
        }
        unsafe {
            *(ppropdata as *mut GUID) = PIN_CATEGORY_CAPTURE_GUID;
        }
        dshow_log("KinectDShowPin::IKsPropertySet::Get PIN_CATEGORY_CAPTURE OK");
        Ok(())
    }

    fn QuerySupported(
        &self,
        guidpropset: *const GUID,
        dwpropid: u32,
    ) -> windows::core::Result<u32> {
        if guidpropset.is_null() {
            return Err(E_POINTER.into());
        }
        if unsafe { *guidpropset } == AMPROPSETID_PIN_GUID
            && dwpropid == AMPROPERTY_PIN_CATEGORY.0 as u32
        {
            Ok(1) // KSPROPERTY_SUPPORT_GET
        } else {
            Err(E_NOTIMPL.into())
        }
    }
}

/// Pin 枚舉器（`IEnumPins`）
#[implement(IEnumPins)]
pub struct KinectEnumPins {
    pins: Vec<IPin>,
    index: Mutex<usize>,
}

impl KinectEnumPins {
    pub fn new(pins: Vec<IPin>) -> Self {
        Self {
            pins,
            index: Mutex::new(0),
        }
    }
}

impl IEnumPins_Impl for KinectEnumPins_Impl {
    fn Next(
        &self,
        cpins: u32,
        pppins: *mut Option<IPin>,
        pcfetched: *mut u32,
    ) -> HRESULT {
        if pppins.is_null() {
            return E_POINTER;
        }
        let mut idx = self.index.lock().unwrap();
        let mut fetched = 0u32;
        while fetched < cpins && *idx < self.pins.len() {
            unsafe {
                *pppins.add(fetched as usize) = Some(self.pins[*idx].clone());
            }
            *idx += 1;
            fetched += 1;
        }
        if !pcfetched.is_null() {
            unsafe { *pcfetched = fetched };
        }
        if fetched == cpins { S_OK } else { S_FALSE }
    }

    fn Skip(&self, cpins: u32) -> windows::core::Result<()> {
        let mut idx = self.index.lock().unwrap();
        let next = (*idx).saturating_add(cpins as usize);
        if next <= self.pins.len() {
            *idx = next;
            Ok(())
        } else {
            *idx = self.pins.len();
            Err(S_FALSE.into())
        }
    }

    fn Reset(&self) -> windows::core::Result<()> {
        *self.index.lock().unwrap() = 0;
        Ok(())
    }

    fn Clone(&self) -> windows::core::Result<IEnumPins> {
        let idx = *self.index.lock().unwrap();
        let e = KinectEnumPins::new(self.pins.clone());
        *e.index.lock().unwrap() = idx;
        Ok(e.into())
    }
}

/// 媒體格式枚舉器（`IEnumMediaTypes`）
#[implement(IEnumMediaTypes)]
pub struct KinectEnumMediaTypes {
    index: Mutex<usize>,
}

impl KinectEnumMediaTypes {
    pub fn new(start: usize) -> Self {
        Self {
            index: Mutex::new(start),
        }
    }
}

impl IEnumMediaTypes_Impl for KinectEnumMediaTypes_Impl {
    fn Next(
        &self,
        cmediatypes: u32,
        ppmediatypes: *mut *mut AM_MEDIA_TYPE,
        pcfetched: *mut u32,
    ) -> HRESULT {
        if ppmediatypes.is_null() {
            return E_POINTER;
        }
        let mut idx = self.index.lock().unwrap();
        let mut fetched = 0u32;
        if fetched < cmediatypes && *idx == 0 {
            unsafe {
                *ppmediatypes = alloc_rgb32_media_type();
            }
            *idx = 1;
            fetched = 1;
        }
        if !pcfetched.is_null() {
            unsafe { *pcfetched = fetched };
        }
        if fetched == cmediatypes { S_OK } else { S_FALSE }
    }

    fn Skip(&self, cmediatypes: u32) -> windows::core::Result<()> {
        let mut idx = self.index.lock().unwrap();
        if *idx == 0 && cmediatypes == 0 {
            Ok(())
        } else if *idx == 0 && cmediatypes == 1 {
            *idx = 1;
            Ok(())
        } else {
            *idx = 1;
            Err(S_FALSE.into())
        }
    }

    fn Reset(&self) -> windows::core::Result<()> {
        *self.index.lock().unwrap() = 0;
        Ok(())
    }

    fn Clone(&self) -> windows::core::Result<IEnumMediaTypes> {
        let idx = *self.index.lock().unwrap();
        Ok(KinectEnumMediaTypes::new(idx).into())
    }
}
