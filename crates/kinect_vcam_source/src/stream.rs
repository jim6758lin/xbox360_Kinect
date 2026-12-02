//! `IMFMediaStream2` 與 `IKsControl` COM 實作模組
//!
//! 實作虛擬鏡頭的單一 640x480 @ 30fps 視訊串流（優先提供 NV12，備援 RGB32）。
//! 每次 FrameServer 呼叫 `RequestSample` 時，從共享記憶體讀取最新 Kinect RGBA 畫面
//! （若 GUI 未啟動則產出動態待命測試畫面），轉換為目標格式後以精準 QPC 時間戳回傳。

use crate::{dec_object_count, inc_object_count, vcam_log};
use kinect_vcam_ipc::{
    NV12_FRAME_BYTES, RGBA_FRAME_BYTES, SharedFrameConsumer, VCAM_FPS, VCAM_HEIGHT, VCAM_WIDTH,
    convert_rgba_to_nv12, convert_rgba_to_rgb32, render_standby_rgba,
};
use std::ffi::c_void;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{E_POINTER, ERROR_SET_NOT_FOUND, S_OK};
use windows::Win32::Media::KernelStreaming::{
    IKsControl, IKsControl_Impl, KSIDENTIFIER, PINNAME_VIDEO_CAPTURE,
};
use windows::Win32::Media::MediaFoundation::{
    IMFAsyncCallback, IMFAsyncResult, IMFAttributes, IMFMediaBuffer, IMFMediaEvent,
    IMFMediaEventGenerator_Impl, IMFMediaEventQueue, IMFMediaSource, IMFMediaStream_Impl,
    IMFMediaStream2, IMFMediaStream2_Impl, IMFSample, IMFStreamDescriptor, IMFMediaType,
    MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, MEMediaSample, MEStreamPaused, MEStreamStarted,
    MEStreamStopped, MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES,
    MF_DEVICESTREAM_FRAMESERVER_SHARED, MF_DEVICESTREAM_STREAM_CATEGORY,
    MF_DEVICESTREAM_STREAM_ID, MF_E_INVALIDREQUEST, MF_E_SHUTDOWN, MF_MT_ALL_SAMPLES_INDEPENDENT,
    MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FIXED_SIZE_SAMPLES, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_PIXEL_ASPECT_RATIO,
    MF_MT_SAMPLE_SIZE, MF_MT_SUBTYPE, MF_STREAM_STATE, MF_STREAM_STATE_PAUSED,
    MF_STREAM_STATE_RUNNING, MF_STREAM_STATE_STOPPED, MFCreate2DMediaBuffer, MFCreateAttributes,
    MFCreateEventQueue, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFCreateStreamDescriptor, MFGetSystemTime, MFMediaType_Video, MFSampleExtension_Token,
    MFVideoFormat_NV12, MFVideoFormat_RGB32, MFVideoInterlace_Progressive,
};
use windows::core::{ComObject, GUID, HRESULT, IUnknown, Interface, PROPVARIANT, Result, implement};

/// 30 FPS 單幀持續時間（100 奈秒為單位：10_000_000 / 30 = 333_333）
const SAMPLE_DURATION_HNS: i64 = 10_000_000 / (VCAM_FPS as i64);

/// 30 FPS 單幀目標間隔
const FRAME_INTERVAL: Duration = Duration::from_micros(33_333);

/// 打包兩個 32 位元整數為 Media Foundation 64 位元屬性（用於 FrameSize / FrameRate / AspectRatio）
#[inline]
fn pack_u64(high: u32, low: u32) -> u64 {
    ((high as u64) << 32) | (low as u64)
}

/// 建立 640x480 @ 30fps 的 NV12 媒體類型描述
fn create_nv12_media_type() -> Result<IMFMediaType> {
    let mt = unsafe { MFCreateMediaType()? };
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        mt.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        mt.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)?;
        mt.SetUINT64(
            &MF_MT_FRAME_SIZE,
            pack_u64(VCAM_WIDTH as u32, VCAM_HEIGHT as u32),
        )?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(VCAM_FPS, 1))?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;
        mt.SetUINT32(&MF_MT_DEFAULT_STRIDE, VCAM_WIDTH as u32)?;
        mt.SetUINT32(&MF_MT_SAMPLE_SIZE, NV12_FRAME_BYTES as u32)?;
        mt.SetUINT32(
            &MF_MT_AVG_BITRATE,
            (VCAM_WIDTH * VCAM_HEIGHT * 12 * VCAM_FPS as usize) as u32,
        )?;
    }
    Ok(mt)
}

/// 建立 640x480 @ 30fps 的 RGB32 媒體類型描述（作為備援色彩格式）
fn create_rgb32_media_type() -> Result<IMFMediaType> {
    let mt = unsafe { MFCreateMediaType()? };
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        mt.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        mt.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)?;
        mt.SetUINT64(
            &MF_MT_FRAME_SIZE,
            pack_u64(VCAM_WIDTH as u32, VCAM_HEIGHT as u32),
        )?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(VCAM_FPS, 1))?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;
        mt.SetUINT32(&MF_MT_DEFAULT_STRIDE, (VCAM_WIDTH * 4) as u32)?;
        mt.SetUINT32(&MF_MT_SAMPLE_SIZE, RGBA_FRAME_BYTES as u32)?;
        mt.SetUINT32(
            &MF_MT_AVG_BITRATE,
            (VCAM_WIDTH * VCAM_HEIGHT * 32 * VCAM_FPS as usize) as u32,
        )?;
    }
    Ok(mt)
}

/// 串流內部受互斥鎖保護的可變狀態
struct StreamInner {
    shutdown: bool,
    state: MF_STREAM_STATE,
    parent_source: Option<IMFMediaSource>,
    consumer: Option<SharedFrameConsumer>,
    rgba_scratch: Vec<u8>,
    frame_counter: u64,
    last_sample_instant: Option<Instant>,
}

/// 實作 `IMFMediaStream2` 與 `IKsControl` 的虛擬鏡頭視訊串流
#[implement(IMFMediaStream2, IKsControl)]
pub(crate) struct VirtualCamMediaStream {
    event_queue: IMFMediaEventQueue,
    stream_desc: IMFStreamDescriptor,
    stream_attrs: IMFAttributes,
    inner: Mutex<StreamInner>,
}

impl VirtualCamMediaStream {
    /// 建立 Stream 0，設定 FrameServer 必要的串流屬性與 NV12 / RGB32 媒體類型
    pub(crate) fn create() -> Result<ComObject<Self>> {
        let event_queue = unsafe { MFCreateEventQueue()? };

        let mt_nv12 = create_nv12_media_type()?;
        let mt_rgb32 = create_rgb32_media_type()?;
        let media_types = [Some(mt_nv12.clone()), Some(mt_rgb32)];

        // 建立 Stream Descriptor 並將 NV12 設為預設目前格式
        let stream_desc = unsafe { MFCreateStreamDescriptor(0, &media_types)? };
        unsafe {
            let handler = stream_desc.GetMediaTypeHandler()?;
            handler.SetCurrentMediaType(&mt_nv12)?;

            // 在 Stream Descriptor 寫入 Windows 11 FrameServer 必要屬性
            stream_desc.SetGUID(&MF_DEVICESTREAM_STREAM_CATEGORY, &PINNAME_VIDEO_CAPTURE)?;
            stream_desc.SetUINT32(&MF_DEVICESTREAM_STREAM_ID, 0)?;
            stream_desc.SetUINT32(&MF_DEVICESTREAM_FRAMESERVER_SHARED, 1)?;
            stream_desc.SetUINT32(&MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES, 1)?;
        }

        // 建立獨立的 Stream Attributes 供 IMFMediaSourceEx::GetStreamAttributes 回傳
        let mut attrs_opt: Option<IMFAttributes> = None;
        unsafe {
            MFCreateAttributes(&mut attrs_opt, 4)?;
        }
        let stream_attrs = attrs_opt.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
        unsafe {
            stream_attrs.SetGUID(&MF_DEVICESTREAM_STREAM_CATEGORY, &PINNAME_VIDEO_CAPTURE)?;
            stream_attrs.SetUINT32(&MF_DEVICESTREAM_STREAM_ID, 0)?;
            stream_attrs.SetUINT32(&MF_DEVICESTREAM_FRAMESERVER_SHARED, 1)?;
            stream_attrs.SetUINT32(&MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES, 1)?;
        }

        inc_object_count();
        Ok(Self {
            event_queue,
            stream_desc,
            stream_attrs,
            inner: Mutex::new(StreamInner {
                shutdown: false,
                state: MF_STREAM_STATE_STOPPED,
                parent_source: None,
                consumer: SharedFrameConsumer::try_open(),
                rgba_scratch: vec![0u8; RGBA_FRAME_BYTES],
                frame_counter: 0,
                last_sample_instant: None,
            }),
        }
        .into())
    }

    /// 綁定所屬父媒體來源（將於 Shutdown 時釋放）
    pub(crate) fn set_parent_source(&self, source: IMFMediaSource) {
        self.inner.lock().unwrap().parent_source = Some(source);
    }

    /// 取得串流描述子
    pub(crate) fn stream_descriptor(&self) -> IMFStreamDescriptor {
        self.stream_desc.clone()
    }

    /// 取得串流屬性容器
    pub(crate) fn stream_attributes(&self) -> IMFAttributes {
        self.stream_attrs.clone()
    }

    /// 啟動串流並送出 `MEStreamStarted` 事件
    pub(crate) fn start(&self, start_pos: *const PROPVARIANT) -> Result<()> {
        let mut guard = self.inner.lock().unwrap();
        if guard.shutdown {
            return Err(MF_E_SHUTDOWN.into());
        }
        guard.state = MF_STREAM_STATE_RUNNING;
        guard.last_sample_instant = None;
        unsafe {
            self.event_queue.QueueEventParamVar(
                MEStreamStarted.0 as u32,
                &GUID::zeroed(),
                S_OK,
                start_pos,
            )?;
        }
        vcam_log("MediaStream::start -> RUNNING");
        Ok(())
    }

    /// 停止串流並送出 `MEStreamStopped` 事件
    pub(crate) fn stop(&self) -> Result<()> {
        let mut guard = self.inner.lock().unwrap();
        if guard.shutdown {
            return Err(MF_E_SHUTDOWN.into());
        }
        guard.state = MF_STREAM_STATE_STOPPED;
        unsafe {
            self.event_queue.QueueEventParamVar(
                MEStreamStopped.0 as u32,
                &GUID::zeroed(),
                S_OK,
                std::ptr::null(),
            )?;
        }
        vcam_log("MediaStream::stop -> STOPPED");
        Ok(())
    }

    /// 關閉串流並釋放父來源參考與共享記憶體映射
    pub(crate) fn shutdown(&self) {
        let mut guard = self.inner.lock().unwrap();
        if !guard.shutdown {
            guard.shutdown = true;
            guard.state = MF_STREAM_STATE_STOPPED;
            guard.parent_source = None;
            guard.consumer = None;
            unsafe {
                let _ = self.event_queue.Shutdown();
            }
        }
    }

    /// 判斷目前協商出的輸出格式是否為 RGB32（預設為 NV12）
    fn is_rgb32_selected(&self) -> bool {
        let Ok(handler) = (unsafe { self.stream_desc.GetMediaTypeHandler() }) else {
            return false;
        };
        let Ok(mt) = (unsafe { handler.GetCurrentMediaType() }) else {
            return false;
        };
        let Ok(subtype) = (unsafe { mt.GetGUID(&MF_MT_SUBTYPE) }) else {
            return false;
        };
        subtype == MFVideoFormat_RGB32
    }

    /// 依據目前 RGBA8 緩衝區建立一個 Media Foundation `IMFSample`（NV12 使用 2D 緩衝區相容 IMF2DBuffer）
    fn build_video_sample(&self, rgba: &[u8], use_rgb32: bool) -> Result<IMFSample> {
        let byte_len = if use_rgb32 {
            RGBA_FRAME_BYTES
        } else {
            NV12_FRAME_BYTES
        };

        // NV12 優先使用 MFCreate2DMediaBuffer，同時提供 IMFMediaBuffer 與 IMF2DBuffer 介面給 FrameServer / Chromium
        let buffer: IMFMediaBuffer = if use_rgb32 {
            unsafe { MFCreateMemoryBuffer(byte_len as u32)? }
        } else {
            let fourcc_nv12 = u32::from_le_bytes(*b"NV12");
            unsafe {
                MFCreate2DMediaBuffer(VCAM_WIDTH as u32, VCAM_HEIGHT as u32, fourcc_nv12, false)
                    .or_else(|_| MFCreateMemoryBuffer(byte_len as u32))?
            }
        };
        let mut raw_ptr: *mut u8 = std::ptr::null_mut();
        unsafe {
            buffer.Lock(&mut raw_ptr, None, None)?;
        }

        if !raw_ptr.is_null() {
            let dst = unsafe { std::slice::from_raw_parts_mut(raw_ptr, byte_len) };
            if use_rgb32 {
                convert_rgba_to_rgb32(rgba, dst);
            } else {
                convert_rgba_to_nv12(rgba, dst);
            }
        }

        unsafe {
            buffer.Unlock()?;
            buffer.SetCurrentLength(byte_len as u32)?;
        }

        let sample: IMFSample = unsafe { MFCreateSample()? };
        let timestamp = unsafe { MFGetSystemTime() };
        unsafe {
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(timestamp)?;
            sample.SetSampleDuration(SAMPLE_DURATION_HNS)?;
        }
        Ok(sample)
    }
}

impl Drop for VirtualCamMediaStream {
    /// 釋放串流物件時遞減存活計數
    fn drop(&mut self) {
        dec_object_count();
    }
}

// ============================================================================
// IMFMediaEventGenerator：委派給串流獨立事件佇列
// ============================================================================
impl IMFMediaEventGenerator_Impl for VirtualCamMediaStream_Impl {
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
// IMFMediaStream：提供影格取樣與串流資訊
// ============================================================================
impl IMFMediaStream_Impl for VirtualCamMediaStream_Impl {
    fn GetMediaSource(&self) -> Result<IMFMediaSource> {
        let guard = self.inner.lock().unwrap();
        if guard.shutdown {
            return Err(MF_E_SHUTDOWN.into());
        }
        guard
            .parent_source
            .clone()
            .ok_or_else(|| windows::core::Error::from(MF_E_SHUTDOWN))
    }

    fn GetStreamDescriptor(&self) -> Result<IMFStreamDescriptor> {
        if self.inner.lock().unwrap().shutdown {
            return Err(MF_E_SHUTDOWN.into());
        }
        Ok(self.stream_desc.clone())
    }

    /// 回應 FrameServer 的影格請求：節流至 30 FPS 並推送最新共享記憶體畫面（或待命測試圖）
    fn RequestSample(&self, ptoken: Option<&IUnknown>) -> Result<()> {
        let use_rgb32 = self.is_rgb32_selected();

        // 在鎖外進行節流等待，避免長時間阻塞其他控制方法
        let sleep_needed = {
            let guard = self.inner.lock().unwrap();
            if guard.shutdown {
                return Err(MF_E_SHUTDOWN.into());
            }
            if guard.state != MF_STREAM_STATE_RUNNING {
                return Err(MF_E_INVALIDREQUEST.into());
            }
            guard.last_sample_instant.and_then(|prev| {
                let elapsed = prev.elapsed();
                FRAME_INTERVAL.checked_sub(elapsed)
            })
        };

        if let Some(wait) = sleep_needed {
            std::thread::sleep(wait);
        }

        // 讀取最新 RGBA 影格並建立 IMFSample
        let sample = {
            let mut guard = self.inner.lock().unwrap();
            if guard.shutdown {
                return Err(MF_E_SHUTDOWN.into());
            }
            if guard.state != MF_STREAM_STATE_RUNNING {
                return Err(MF_E_INVALIDREQUEST.into());
            }

            // 若尚未開啟共享記憶體消費者，延遲重試開啟
            if guard.consumer.is_none() {
                guard.consumer = SharedFrameConsumer::try_open();
            }

            let frame_idx = guard.frame_counter;
            guard.frame_counter = guard.frame_counter.wrapping_add(1);

            let inner = &mut *guard;
            let got_live = if let Some(consumer) = inner.consumer.as_ref() {
                consumer.read_latest_rgba(&mut inner.rgba_scratch).is_some()
            } else {
                false
            };

            if !got_live {
                render_standby_rgba(frame_idx, &mut inner.rgba_scratch);
            }

            inner.last_sample_instant = Some(Instant::now());
            self.build_video_sample(&inner.rgba_scratch, use_rgb32)?
        };

        // 若呼叫端附帶同步 Token，依 Media Foundation 規範掛載至樣本屬性
        if let Some(tok) = ptoken {
            unsafe {
                sample.SetUnknown(&MFSampleExtension_Token, tok)?;
            }
        }

        let sample_unk: IUnknown = sample.cast()?;
        unsafe {
            self.event_queue.QueueEventParamUnk(
                MEMediaSample.0 as u32,
                &GUID::zeroed(),
                S_OK,
                &sample_unk,
            )?;
        }
        Ok(())
    }
}

// ============================================================================
// IMFMediaStream2：回應 FrameServer 串流狀態切換（Running / Paused / Stopped）
// ============================================================================
impl IMFMediaStream2_Impl for VirtualCamMediaStream_Impl {
    fn SetStreamState(&self, value: MF_STREAM_STATE) -> Result<()> {
        vcam_log(&format!("MediaStream2::SetStreamState {:?}", value));
        let mut guard = self.inner.lock().unwrap();
        if guard.shutdown {
            return Err(MF_E_SHUTDOWN.into());
        }
        if guard.state == value {
            return Ok(());
        }
        guard.state = value;
        let event_id = if value == MF_STREAM_STATE_RUNNING {
            MEStreamStarted.0 as u32
        } else if value == MF_STREAM_STATE_PAUSED {
            MEStreamPaused.0 as u32
        } else {
            MEStreamStopped.0 as u32
        };
        unsafe {
            self.event_queue.QueueEventParamVar(
                event_id,
                &GUID::zeroed(),
                S_OK,
                std::ptr::null(),
            )?;
        }
        Ok(())
    }

    fn GetStreamState(&self) -> Result<MF_STREAM_STATE> {
        let guard = self.inner.lock().unwrap();
        if guard.shutdown {
            return Err(MF_E_SHUTDOWN.into());
        }
        Ok(guard.state)
    }
}

// ============================================================================
// IKsControl：回應串流層級 KS 屬性查詢
// ============================================================================
impl IKsControl_Impl for VirtualCamMediaStream_Impl {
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
