//! `IMFMediaSourceEx`、`IMFGetService`、`IKsControl` COM 實作模組
//!
//! 實作 Windows 11 FrameServer 所要求的虛擬鏡頭媒體來源物件，負責暴露
//! Sensor Profile、Presentation Descriptor，並協調單一視訊串流（Stream 0）的啟動與停止。

use crate::stream::VirtualCamMediaStream;
use crate::{dec_object_count, inc_object_count, vcam_log};
use std::ffi::c_void;
use std::sync::Mutex;
use windows::Win32::Foundation::{
    E_INVALIDARG, E_NOTIMPL, E_POINTER, ERROR_SET_NOT_FOUND, S_OK,
};
use windows::Win32::Media::KernelStreaming::{
    IKsControl, IKsControl_Impl, KSCAMERAPROFILE_Legacy, KSIDENTIFIER,
};
use windows::Win32::Media::MediaFoundation::{
    IMFAsyncCallback, IMFAsyncResult, IMFAttributes, IMFGetService, IMFGetService_Impl,
    IMFMediaEvent, IMFMediaEventGenerator_Impl, IMFMediaEventQueue, IMFMediaSource,
    IMFMediaSource_Impl, IMFMediaSourceEx, IMFMediaSourceEx_Impl, IMFPresentationDescriptor,
    IMFSensorProfile, IMFSensorProfileCollection, IMFStreamDescriptor,
    MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, MENewStream, MESourceStarted, MESourceStopped,
    MEUpdatedStream, MF_DEVICEMFT_SENSORPROFILE_COLLECTION,
    MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_E_INVALID_STATE_TRANSITION,
    MF_E_INVALIDSTREAMNUMBER, MF_E_SHUTDOWN, MF_E_UNSUPPORTED_SERVICE, MF_MEDIASOURCE_SERVICE,
    MFCreateAttributes, MFCreateEventQueue, MFCreatePresentationDescriptor,
    MFCreateSensorProfile, MFCreateSensorProfileCollection, MFMEDIASOURCE_IS_LIVE,
};
use windows::core::{
    ComObject, GUID, HRESULT, IUnknown, Interface, PCWSTR, PROPVARIANT, Result, implement,
};

/// 媒體來源內部受互斥鎖保護的可變狀態
struct SourceInner {
    shutdown: bool,
    started_once: bool,
    stream: Option<ComObject<VirtualCamMediaStream>>,
}

/// 實作 `IMFMediaSourceEx`、`IMFGetService`、`IKsControl` 的虛擬鏡頭媒體來源
#[implement(IMFMediaSourceEx, IMFGetService, IKsControl)]
pub(crate) struct VirtualCamMediaSource {
    event_queue: IMFMediaEventQueue,
    source_attributes: IMFAttributes,
    presentation_desc: IMFPresentationDescriptor,
    inner: Mutex<SourceInner>,
}

impl VirtualCamMediaSource {
    /// 建立並初始化 `VirtualCamMediaSource` 與其所屬的 Stream 0
    pub(crate) fn create(activate_attrs: &IMFAttributes) -> Result<IMFMediaSource> {
        // 建立事件佇列與來源屬性容器
        let event_queue = unsafe { MFCreateEventQueue()? };
        let mut attrs_opt: Option<IMFAttributes> = None;
        unsafe {
            MFCreateAttributes(&mut attrs_opt, 8)?;
        }
        let source_attributes = attrs_opt.ok_or_else(|| windows::core::Error::from(E_POINTER))?;

        // 複製符號連結屬性（由 FrameServer 透過 IMFActivate 注入）
        if let Ok(len) =
            unsafe { activate_attrs.GetStringLength(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK) }
        {
            let mut buf = vec![0u16; (len + 1) as usize];
            let mut out_len = 0u32;
            if unsafe {
                activate_attrs.GetString(
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                    &mut buf,
                    Some(&mut out_len),
                )
            }
            .is_ok()
            {
                let _ = unsafe {
                    source_attributes.SetString(
                        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                        PCWSTR(buf.as_ptr()),
                    )
                };
            }
        }

        // 設定色彩串流來源類型旗標（MFFrameSourceTypes_Color = 0x0001）
        unsafe {
            source_attributes.SetUINT32(&MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES, 1)?;
        }

        // 建立 Windows 11 FrameServer 需要的 Sensor Profile Collection（Legacy Profile）
        if let Ok(collection) = build_sensor_profile_collection() {
            let _ = unsafe {
                source_attributes.SetUnknown(&MF_DEVICEMFT_SENSORPROFILE_COLLECTION, &collection)
            };
        }

        // 建立 Stream 0 並組裝 Presentation Descriptor
        let stream_obj = VirtualCamMediaStream::create()?;
        let sd: IMFStreamDescriptor = stream_obj.stream_descriptor();
        let descriptors = [Some(sd)];
        let presentation_desc = unsafe { MFCreatePresentationDescriptor(Some(&descriptors))? };
        unsafe {
            presentation_desc.SelectStream(0)?;
        }

        inc_object_count();
        let source_com: ComObject<VirtualCamMediaSource> = Self {
            event_queue,
            source_attributes,
            presentation_desc,
            inner: Mutex::new(SourceInner {
                shutdown: false,
                started_once: false,
                stream: Some(stream_obj.clone()),
            }),
        }
        .into();

        // 將父來源介面注入 Stream 0（於 Shutdown 時清除避免循環參考）
        let media_source_ex: IMFMediaSourceEx = source_com.to_interface();
        let media_source_iface: IMFMediaSource = media_source_ex.cast()?;
        stream_obj.set_parent_source(media_source_iface.clone());

        vcam_log("MediaSource::create succeeded");
        Ok(media_source_iface)
    }
}

impl Drop for VirtualCamMediaSource {
    /// 釋放媒體來源時遞減存活計數
    fn drop(&mut self) {
        dec_object_count();
    }
}

/// 建立符合 FrameServer 規範的 `IMFSensorProfileCollection`（宣告支援 Legacy 攝影機設定檔）
fn build_sensor_profile_collection() -> Result<IMFSensorProfileCollection> {
    let collection: IMFSensorProfileCollection = unsafe { MFCreateSensorProfileCollection()? };
    let profile: IMFSensorProfile =
        unsafe { MFCreateSensorProfile(&KSCAMERAPROFILE_Legacy, 0, PCWSTR::null())? };
    unsafe {
        // 允許 Stream 0 採用所有已宣告的媒體類型
        let _ = profile.AddProfileFilter(0, windows::core::w!("((RES==;FRT<=30,1;SUT==))"));
        collection.AddProfile(&profile)?;
    }
    Ok(collection)
}

// ============================================================================
// IMFMediaEventGenerator：委派給內部 MFCreateEventQueue
// ============================================================================
impl IMFMediaEventGenerator_Impl for VirtualCamMediaSource_Impl {
    fn GetEvent(&self, dwflags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> Result<IMFMediaEvent> {
        unsafe { self.event_queue.GetEvent(dwflags.0) }
    }

    fn BeginGetEvent(
        &self,
        pcallback: Option<&IMFAsyncCallback>,
        punkstate: Option<&IUnknown>,
    ) -> Result<()> {
        unsafe { self.event_queue.BeginGetEvent(pcallback, punkstate) }
    }

    fn EndGetEvent(&self, presult: Option<&IMFAsyncResult>) -> Result<IMFMediaEvent> {
        unsafe { self.event_queue.EndGetEvent(presult) }
    }

    fn QueueEvent(
        &self,
        met: u32,
        guidextendedtype: *const GUID,
        hrstatus: HRESULT,
        pvvalue: *const PROPVARIANT,
    ) -> Result<()> {
        unsafe {
            self.event_queue
                .QueueEventParamVar(met, guidextendedtype, hrstatus, pvvalue)
        }
    }
}

// ============================================================================
// IMFMediaSource：生命週期、串流啟動與停止控制
// ============================================================================
impl IMFMediaSource_Impl for VirtualCamMediaSource_Impl {
    /// 宣告本來源為即時串流（Live Source）
    fn GetCharacteristics(&self) -> Result<u32> {
        if self.inner.lock().unwrap().shutdown {
            return Err(MF_E_SHUTDOWN.into());
        }
        Ok(MFMEDIASOURCE_IS_LIVE.0 as u32)
    }

    /// 複製並回傳 Presentation Descriptor
    fn CreatePresentationDescriptor(&self) -> Result<IMFPresentationDescriptor> {
        if self.inner.lock().unwrap().shutdown {
            return Err(MF_E_SHUTDOWN.into());
        }
        unsafe { self.presentation_desc.Clone() }
    }

    /// 啟動媒體來源與被選取的 Stream 0，並依序送出 `MENewStream`/`MEUpdatedStream` 與 `MESourceStarted`
    fn Start(
        &self,
        ppresentationdescriptor: Option<&IMFPresentationDescriptor>,
        pguidtimeformat: *const GUID,
        pvarstartposition: *const PROPVARIANT,
    ) -> Result<()> {
        vcam_log("MediaSource::Start");
        if !pguidtimeformat.is_null() {
            let tf = unsafe { *pguidtimeformat };
            if tf != GUID::zeroed() {
                return Err(E_INVALIDARG.into());
            }
        }

        let mut guard = self.inner.lock().unwrap();
        if guard.shutdown {
            return Err(MF_E_SHUTDOWN.into());
        }

        let Some(stream_obj) = guard.stream.clone() else {
            return Err(MF_E_SHUTDOWN.into());
        };

        // 確認 Stream 0 是否在 Presentation Descriptor 中被選取
        let mut selected = true;
        if let Some(pd) = ppresentationdescriptor {
            let mut is_sel = windows::Win32::Foundation::FALSE;
            let mut sd: Option<IMFStreamDescriptor> = None;
            if unsafe { pd.GetStreamDescriptorByIndex(0, &mut is_sel, &mut sd) }.is_ok() {
                selected = is_sel.as_bool();
            }
        }

        // 先送出 MENewStream（首次）或 MEUpdatedStream（後續），再送出 MESourceStarted
        if selected {
            let event_type = if guard.started_once {
                MEUpdatedStream.0 as u32
            } else {
                MENewStream.0 as u32
            };
            guard.started_once = true;

            let stream_unk: IUnknown = stream_obj.to_interface();
            unsafe {
                self.event_queue
                    .QueueEventParamUnk(event_type, &GUID::zeroed(), S_OK, &stream_unk)?;
            }
        }

        unsafe {
            self.event_queue.QueueEventParamVar(
                MESourceStarted.0 as u32,
                &GUID::zeroed(),
                S_OK,
                pvarstartposition,
            )?;
        }

        if selected {
            stream_obj.start(pvarstartposition)?;
        }

        Ok(())
    }

    /// 停止串流與媒體來源，並送出 `MESourceStopped`
    fn Stop(&self) -> Result<()> {
        vcam_log("MediaSource::Stop");
        let guard = self.inner.lock().unwrap();
        if guard.shutdown {
            return Err(MF_E_SHUTDOWN.into());
        }

        if let Some(stream_obj) = &guard.stream {
            let _ = stream_obj.stop();
        }

        unsafe {
            self.event_queue.QueueEventParamVar(
                MESourceStopped.0 as u32,
                &GUID::zeroed(),
                S_OK,
                std::ptr::null(),
            )?;
        }
        Ok(())
    }

    /// 即時串流來源不支援暫停，依 Media Foundation 規範回傳 `MF_E_INVALID_STATE_TRANSITION`
    fn Pause(&self) -> Result<()> {
        Err(MF_E_INVALID_STATE_TRANSITION.into())
    }

    /// 徹底關閉來源與所有串流，並打破與 Stream 0 的循環參考
    fn Shutdown(&self) -> Result<()> {
        vcam_log("MediaSource::Shutdown");
        let mut guard = self.inner.lock().unwrap();
        if !guard.shutdown {
            guard.shutdown = true;
            if let Some(stream_obj) = guard.stream.take() {
                stream_obj.shutdown();
            }
            unsafe {
                let _ = self.event_queue.Shutdown();
            }
        }
        Ok(())
    }
}

// ============================================================================
// IMFMediaSourceEx：提供來源屬性與串流屬性給 FrameServer
// ============================================================================
impl IMFMediaSourceEx_Impl for VirtualCamMediaSource_Impl {
    fn GetSourceAttributes(&self) -> Result<IMFAttributes> {
        if self.inner.lock().unwrap().shutdown {
            return Err(MF_E_SHUTDOWN.into());
        }
        Ok(self.source_attributes.clone())
    }

    fn GetStreamAttributes(&self, dwstreamidentifier: u32) -> Result<IMFAttributes> {
        let guard = self.inner.lock().unwrap();
        if guard.shutdown {
            return Err(MF_E_SHUTDOWN.into());
        }
        if dwstreamidentifier != 0 {
            return Err(MF_E_INVALIDSTREAMNUMBER.into());
        }
        let Some(stream_obj) = &guard.stream else {
            return Err(MF_E_SHUTDOWN.into());
        };
        Ok(stream_obj.stream_attributes())
    }

    /// 本來源使用軟體 CPU 緩衝區，回傳 `E_NOTIMPL` 通知 FrameServer 不需建立 D3D 紋理管線
    fn SetD3DManager(&self, _pmanager: Option<&IUnknown>) -> Result<()> {
        vcam_log("MediaSource::SetD3DManager -> E_NOTIMPL (CPU buffer mode)");
        Err(E_NOTIMPL.into())
    }
}

// ============================================================================
// IMFGetService：回應 FrameServer 服務查詢
// ============================================================================
impl IMFGetService_Impl for VirtualCamMediaSource_Impl {
    fn GetService(
        &self,
        guidservice: *const GUID,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> Result<()> {
        if guidservice.is_null() || riid.is_null() || ppvobject.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *ppvobject = std::ptr::null_mut();
        }

        let svc = unsafe { *guidservice };
        let iid = unsafe { *riid };
        if svc == MF_MEDIASOURCE_SERVICE {
            use windows_core::IUnknownImpl;
            let unk: IUnknown = self.to_interface();
            let hr = unsafe { unk.query(&iid, ppvobject) };
            return hr.ok();
        }
        Err(MF_E_UNSUPPORTED_SERVICE.into())
    }
}

// ============================================================================
// IKsControl：回應系統相機屬性查詢（無自訂 KS 屬性時標準回傳 ERROR_SET_NOT_FOUND）
// ============================================================================
impl IKsControl_Impl for VirtualCamMediaSource_Impl {
    fn KsProperty(
        &self,
        _property: *const KSIDENTIFIER,
        _propertylength: u32,
        _propertydata: *mut c_void,
        _datalength: u32,
        bytesreturned: *mut u32,
    ) -> Result<()> {
        if !bytesreturned.is_null() {
            unsafe {
                *bytesreturned = 0;
            }
        }
        Err(HRESULT::from_win32(ERROR_SET_NOT_FOUND.0).into())
    }

    fn KsMethod(
        &self,
        _method: *const KSIDENTIFIER,
        _methodlength: u32,
        _methoddata: *mut c_void,
        _datalength: u32,
        bytesreturned: *mut u32,
    ) -> Result<()> {
        if !bytesreturned.is_null() {
            unsafe {
                *bytesreturned = 0;
            }
        }
        Err(HRESULT::from_win32(ERROR_SET_NOT_FOUND.0).into())
    }

    fn KsEvent(
        &self,
        _event: *const KSIDENTIFIER,
        _eventlength: u32,
        _eventdata: *mut c_void,
        _datalength: u32,
        bytesreturned: *mut u32,
    ) -> Result<()> {
        if !bytesreturned.is_null() {
            unsafe {
                *bytesreturned = 0;
            }
        }
        Err(HRESULT::from_win32(ERROR_SET_NOT_FOUND.0).into())
    }
}
