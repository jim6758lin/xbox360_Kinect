//! DirectShow `IBaseFilter` + `IAMFilterMiscFlags` + `IPersist` 實作（管理輸出 Pin 與 30fps 推流執行緒）

use crate::pin::{KinectDShowPin, KinectEnumPins};
use crate::{dec_object_count, dshow_log, inc_object_count, to_wide_null};
use kinect_vcam_ipc::{
    CLSID_KINECT_DSHOW_SOURCE, DSHOW_FRIENDLY_NAME, RGBA_FRAME_BYTES, SharedFrameConsumer,
    convert_rgba_to_rgb32_bottom_up, render_standby_rgba,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{E_FAIL, E_POINTER, TRUE};
use windows::Win32::Media::DirectShow::{
    AM_FILTER_MISC_FLAGS_IS_SOURCE, FILTER_INFO, FILTER_STATE, IAMFilterMiscFlags,
    IAMFilterMiscFlags_Impl, IBaseFilter, IBaseFilter_Impl, IEnumPins, IFilterGraph,
    IMediaFilter_Impl, IPin, State_Paused, State_Running, State_Stopped,
};
use windows::Win32::Media::IReferenceClock;
use windows::Win32::System::Com::IPersist_Impl;
use windows::core::{GUID, Interface, PCWSTR, PWSTR, implement};

/// 30fps 影格間隔（100ns 單位：333,333）
const FRAME_DURATION_100NS: i64 = 333_333;

/// DirectShow 視訊來源 Filter
#[implement(IBaseFilter, IAMFilterMiscFlags)]
pub struct KinectDShowFilter {
    state: Mutex<FILTER_STATE>,
    graph_raw: Mutex<usize>,
    clock: Mutex<Option<IReferenceClock>>,
    pin_slot: Mutex<Option<IPin>>,
    alive: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    push_thread: Mutex<Option<JoinHandle<()>>>,
}

impl KinectDShowFilter {
    /// 建立 DirectShow Source Filter
    pub fn new() -> Self {
        inc_object_count();
        Self {
            state: Mutex::new(State_Stopped),
            graph_raw: Mutex::new(0),
            clock: Mutex::new(None),
            pin_slot: Mutex::new(None),
            alive: Arc::new(AtomicBool::new(true)),
            stop_flag: Arc::new(AtomicBool::new(false)),
            push_thread: Mutex::new(None),
        }
    }

    /// 取得或延遲建立唯一輸出 Capture Pin（以非擁有 Filter 指標避免 COM 循環參考）
    fn get_or_create_pin(&self) -> IPin {
        let mut guard = self.pin_slot.lock().unwrap();
        if let Some(p) = guard.as_ref() {
            return p.clone();
        }
        let filter_iface: IBaseFilter = unsafe { self.cast().unwrap() };
        let pin: IPin =
            KinectDShowPin::new(filter_iface.as_raw() as usize, Arc::clone(&self.alive)).into();
        *guard = Some(pin.clone());
        pin
    }

    /// 啟動背景 30fps 推流執行緒（若已連接下遊 `IMemInputPin`）
    fn start_push_thread(&self) {
        let mut th_guard = self.push_thread.lock().unwrap();
        if th_guard.is_some() {
            return;
        }
        let pin_iface = self.get_or_create_pin();
        let Some(pin_impl) = KinectDShowPin::from_ipin(&pin_iface) else {
            return;
        };
        let Some((mem_input, allocator)) = pin_impl.connected_sink() else {
            return;
        };

        self.stop_flag.store(false, Ordering::SeqCst);
        let stop_flag = Arc::clone(&self.stop_flag);
        let mem_raw = mem_input.into_raw() as usize;
        let alloc_raw = allocator.into_raw() as usize;

        dshow_log("KinectDShowFilter::start_push_thread");
        let handle = thread::spawn(move || {
            let mem_input = unsafe {
                windows::Win32::Media::DirectShow::IMemInputPin::from_raw(
                    mem_raw as *mut std::ffi::c_void,
                )
            };
            let allocator = unsafe {
                windows::Win32::Media::DirectShow::IMemAllocator::from_raw(
                    alloc_raw as *mut std::ffi::c_void,
                )
            };

            let mut consumer = SharedFrameConsumer::try_open();
            let mut rgba_buf = vec![0u8; RGBA_FRAME_BYTES];
            let mut bgrx_buf = vec![0u8; RGBA_FRAME_BYTES];
            let mut frame_idx: u64 = 0;
            let frame_interval = Duration::from_micros(33_333);
            let mut next_deadline = Instant::now();

            while !stop_flag.load(Ordering::Relaxed) {
                if consumer.is_none() {
                    consumer = SharedFrameConsumer::try_open();
                }

                let got_live = consumer
                    .as_ref()
                    .and_then(|c| c.read_latest_rgba(&mut rgba_buf))
                    .is_some();
                if !got_live {
                    render_standby_rgba(frame_idx, &mut rgba_buf);
                }
                convert_rgba_to_rgb32_bottom_up(&rgba_buf, &mut bgrx_buf);

                let mut sample_opt: Option<windows::Win32::Media::DirectShow::IMediaSample> = None;
                if unsafe { allocator.GetBuffer(&mut sample_opt, None, None, 0) }.is_err() {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                let Some(sample) = sample_opt else {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                };

                unsafe {
                    if let Ok(ptr) = sample.GetPointer() {
                        let size = sample.GetSize() as usize;
                        let copy_len = size.min(bgrx_buf.len());
                        std::ptr::copy_nonoverlapping(bgrx_buf.as_ptr(), ptr, copy_len);
                        let _ = sample.SetActualDataLength(copy_len as i32);
                    }
                    let t_start = (frame_idx as i64) * FRAME_DURATION_100NS;
                    let t_end = t_start + FRAME_DURATION_100NS;
                    let _ = sample.SetTime(Some(&t_start), Some(&t_end));
                    let _ = sample.SetSyncPoint(TRUE);
                    let hr = mem_input.Receive(&sample);
                    if hr.is_err() {
                        break;
                    }
                }

                frame_idx = frame_idx.wrapping_add(1);
                next_deadline += frame_interval;
                let now = Instant::now();
                if next_deadline > now {
                    thread::sleep(next_deadline - now);
                } else {
                    next_deadline = now;
                }
            }
            dshow_log("KinectDShowFilter push thread exited");
        });
        *th_guard = Some(handle);
    }

    /// 停止背景推流執行緒
    fn stop_push_thread(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(handle) = self.push_thread.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

impl Drop for KinectDShowFilter {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        self.stop_push_thread();
        dec_object_count();
    }
}

impl IPersist_Impl for KinectDShowFilter_Impl {
    fn GetClassID(&self) -> windows::core::Result<GUID> {
        Ok(CLSID_KINECT_DSHOW_SOURCE)
    }
}

impl IMediaFilter_Impl for KinectDShowFilter_Impl {
    fn Stop(&self) -> windows::core::Result<()> {
        self.stop_push_thread();
        if let Ok(pin_iface) = self.pin_slot.lock().map(|g| g.clone()) {
            if let Some(p) = pin_iface {
                if let Some(pin_impl) = KinectDShowPin::from_ipin(&p) {
                    pin_impl.decommit_allocator();
                }
            }
        }
        *self.state.lock().unwrap() = State_Stopped;
        Ok(())
    }

    fn Pause(&self) -> windows::core::Result<()> {
        if let Some(pin_impl) = KinectDShowPin::from_ipin(&self.get_or_create_pin()) {
            pin_impl.commit_allocator();
        }
        *self.state.lock().unwrap() = State_Paused;
        Ok(())
    }

    fn Run(&self, _tstart: i64) -> windows::core::Result<()> {
        if let Some(pin_impl) = KinectDShowPin::from_ipin(&self.get_or_create_pin()) {
            pin_impl.commit_allocator();
        }
        *self.state.lock().unwrap() = State_Running;
        self.start_push_thread();
        Ok(())
    }

    fn GetState(&self, _dwmillisecondstimeout: u32) -> windows::core::Result<FILTER_STATE> {
        Ok(*self.state.lock().unwrap())
    }

    fn SetSyncSource(&self, pclock: Option<&IReferenceClock>) -> windows::core::Result<()> {
        *self.clock.lock().unwrap() = pclock.cloned();
        Ok(())
    }

    fn GetSyncSource(&self) -> windows::core::Result<IReferenceClock> {
        self.clock.lock().unwrap().clone().ok_or_else(|| E_FAIL.into())
    }
}

impl IBaseFilter_Impl for KinectDShowFilter_Impl {
    fn EnumPins(&self) -> windows::core::Result<IEnumPins> {
        dshow_log("KinectDShowFilter::EnumPins");
        let pin = self.get_or_create_pin();
        Ok(KinectEnumPins::new(vec![pin]).into())
    }

    fn FindPin(&self, id: &PCWSTR) -> windows::core::Result<IPin> {
        let req = unsafe { id.to_string().unwrap_or_default() };
        if req == "Capture" || req == "0" {
            Ok(self.get_or_create_pin())
        } else {
            Err(windows::Win32::Media::DirectShow::VFW_E_NOT_FOUND.into())
        }
    }

    fn QueryFilterInfo(&self, pinfo: *mut FILTER_INFO) -> windows::core::Result<()> {
        if pinfo.is_null() {
            return Err(E_POINTER.into());
        }
        let info = unsafe { &mut *pinfo };
        let name_w = to_wide_null(DSHOW_FRIENDLY_NAME);
        let copy_len = name_w.len().min(info.achName.len());
        info.achName[..copy_len].copy_from_slice(&name_w[..copy_len]);
        let raw = *self.graph_raw.lock().unwrap();
        info.pGraph = if raw != 0 {
            let ptr = raw as *mut std::ffi::c_void;
            let borrowed = unsafe { IFilterGraph::from_raw_borrowed(&ptr) };
            std::mem::ManuallyDrop::new(borrowed.cloned())
        } else {
            std::mem::ManuallyDrop::new(None)
        };
        Ok(())
    }

    fn JoinFilterGraph(
        &self,
        pgraph: Option<&IFilterGraph>,
        _pname: &PCWSTR,
    ) -> windows::core::Result<()> {
        // 依 DirectShow 規範僅保存非擁有指標，避免 Filter 與 FilterGraph 相互強參考
        *self.graph_raw.lock().unwrap() = pgraph.map_or(0, |g| g.as_raw() as usize);
        Ok(())
    }

    fn QueryVendorInfo(&self) -> windows::core::Result<PWSTR> {
        Err(windows::Win32::Foundation::E_NOTIMPL.into())
    }
}

impl IAMFilterMiscFlags_Impl for KinectDShowFilter_Impl {
    fn GetMiscFlags(&self) -> u32 {
        AM_FILTER_MISC_FLAGS_IS_SOURCE.0 as u32
    }
}
