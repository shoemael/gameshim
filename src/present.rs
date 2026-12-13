use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tracing::debug;
use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
use windows_sys::Win32::System::Diagnostics::Etw::{
    CONTROLTRACE_HANDLE, CloseTrace, ControlTraceW, EVENT_CONTROL_CODE_ENABLE_PROVIDER,
    EVENT_RECORD, EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_LOGFILEW, EVENT_TRACE_PROPERTIES,
    EVENT_TRACE_REAL_TIME_MODE, EVENT_TRACE_TYPE_START, EnableTraceEx2, OpenTraceW,
    PROCESS_TRACE_MODE_EVENT_RECORD, PROCESS_TRACE_MODE_REAL_TIME, PROCESSTRACE_HANDLE,
    ProcessTrace, StartTraceW, TRACE_LEVEL_INFORMATION, WNODE_FLAG_TRACED_GUID,
};
use windows_sys::core::GUID;

/// Microsoft-Windows-DXGI provider: {CA11C036-0102-4A2D-A6AD-F03CFED5D3C9}
const GUID_DXGI: GUID = GUID {
    data1: 0xca11_c036,
    data2: 0x0102,
    data3: 0x4a2d,
    data4: [0xa6, 0xad, 0xf0, 0x3c, 0xfe, 0xd5, 0xd3, 0xc9],
};

/// Microsoft-Windows-D3D9 provider: {783ACA0A-790E-4D7F-8451-AA850511C6B9}
const GUID_D3D9: GUID = GUID {
    data1: 0x783a_ca0a,
    data2: 0x790e,
    data3: 0x4d7f,
    data4: [0x84, 0x51, 0xaa, 0x85, 0x05, 0x11, 0xc6, 0xb9],
};

const DXGI_PRESENT_START_ID: u16 = 42;
const D3D9_PRESENT_START_ID: u16 = 1;
const MAX_FRAME_SAMPLES: usize = 180;
const SESSION_NAME: &str = "GameShimPresentTrace";

#[derive(Debug, Clone, Copy)]
pub struct PresentStats {
    pub fps: f32,
    pub one_pct_low_fps: f32,
    /// Coefficient of variation (stddev / mean) of frame intervals: very low (<0.05) when locked on V-Sync/frame cap.
    pub frame_time_cv: f32,
}

struct PidPresentHistory {
    last_etw_ts_100ns: i64,
    last_seen: Instant,
    /// Recent `(etw_ts_100ns, frame_interval_ms)` samples
    frames: VecDeque<(i64, f32)>,
}

type SharedPresentMap = Arc<Mutex<HashMap<u32, PidPresentHistory>>>;

#[repr(C)]
struct TracePropertiesBuffer {
    props: EVENT_TRACE_PROPERTIES,
    logger_name: [u16; 64],
}

impl TracePropertiesBuffer {
    fn new() -> Self {
        let mut buf: Self = unsafe { core::mem::zeroed() };
        buf.props.Wnode.BufferSize = core::mem::size_of::<Self>() as u32;
        buf.props.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        // ClientContext = 2 selects SystemTime (exact 100-nanosecond intervals).
        buf.props.Wnode.ClientContext = 2;
        buf.props.LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
        buf.props.BufferSize = 4; // 4 KB buffers flush frequently during active 3D rendering
        buf.props.MinimumBuffers = 4;
        buf.props.MaximumBuffers = 16;
        buf.props.FlushTimer = 1;
        buf.props.LoggerNameOffset = core::mem::offset_of!(Self, logger_name) as u32;

        for (i, ch) in SESSION_NAME.encode_utf16().enumerate() {
            if i + 1 < buf.logger_name.len() {
                buf.logger_name[i] = ch;
            }
        }
        buf
    }
}

/// Lightweight real-time ETW listener for DXGI / D3D9 swapchain `Present` events.
/// Measures per-process rendered FPS, 1% low FPS, and frame-pacing steadiness.
pub struct PresentTracker {
    session_handle: CONTROLTRACE_HANDLE,
    trace_handle: PROCESSTRACE_HANDLE,
    shared: SharedPresentMap,
    worker: Option<JoinHandle<()>>,
}

impl PresentTracker {
    /// Starts the real-time ETW Present session if process privileges permit (Administrator / Performance Log Users).
    /// Returns `None` cleanly when running unprivileged so NVML + CPU telemetry continue uninterrupted.
    pub fn try_start() -> Option<Self> {
        let mut session_name_utf16: Vec<u16> = SESSION_NAME
            .encode_utf16()
            .chain(core::iter::once(0))
            .collect();

        // Clean up any leftover session from an earlier abnormal termination.
        let mut stop_buf = TracePropertiesBuffer::new();
        unsafe {
            ControlTraceW(
                CONTROLTRACE_HANDLE { Value: 0 },
                session_name_utf16.as_ptr(),
                &mut stop_buf.props,
                EVENT_TRACE_CONTROL_STOP,
            );
        }

        let mut start_buf = TracePropertiesBuffer::new();
        let mut session_handle = CONTROLTRACE_HANDLE { Value: 0 };
        let rc = unsafe {
            StartTraceW(
                &mut session_handle,
                session_name_utf16.as_ptr(),
                &mut start_buf.props,
            )
        };
        if rc != 0 {
            if rc == ERROR_ACCESS_DENIED {
                debug!(
                    "ETW Present session requires Administrator rights; running on NVML + CPU telemetry"
                );
            } else {
                debug!(
                    "StartTraceW returned Win32 error {rc}; continuing without ETW Present telemetry"
                );
            }
            return None;
        }

        // Enable DXGI and D3D9 Present providers.
        unsafe {
            let _ = EnableTraceEx2(
                session_handle,
                &GUID_DXGI,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER,
                TRACE_LEVEL_INFORMATION as u8,
                u64::MAX,
                0,
                0,
                core::ptr::null(),
            );
            let _ = EnableTraceEx2(
                session_handle,
                &GUID_D3D9,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER,
                TRACE_LEVEL_INFORMATION as u8,
                u64::MAX,
                0,
                0,
                core::ptr::null(),
            );
        }

        let shared: SharedPresentMap = Arc::new(Mutex::new(HashMap::new()));
        let callback_shared = Box::new(shared.clone());
        let callback_ctx_ptr = Box::into_raw(callback_shared);

        let mut logfile: EVENT_TRACE_LOGFILEW = unsafe { core::mem::zeroed() };
        logfile.LoggerName = session_name_utf16.as_mut_ptr();
        logfile.Anonymous1.ProcessTraceMode =
            PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
        logfile.Anonymous2.EventRecordCallback = Some(present_event_callback);
        logfile.Context = callback_ctx_ptr as *mut core::ffi::c_void;

        let trace_handle = unsafe { OpenTraceW(&mut logfile) };
        if trace_handle.Value == u64::MAX || trace_handle.Value == 0 {
            unsafe {
                drop(Box::from_raw(callback_ctx_ptr));
                let mut cleanup_buf = TracePropertiesBuffer::new();
                ControlTraceW(
                    session_handle,
                    session_name_utf16.as_ptr(),
                    &mut cleanup_buf.props,
                    EVENT_TRACE_CONTROL_STOP,
                );
            }
            return None;
        }

        let handle_val = trace_handle.Value;
        let ctx_addr = callback_ctx_ptr as usize;
        let worker = std::thread::Builder::new()
            .name("gameshim-etw-present".into())
            .spawn(move || {
                let th = PROCESSTRACE_HANDLE { Value: handle_val };
                unsafe {
                    let _ = ProcessTrace(&th, 1, core::ptr::null(), core::ptr::null());
                    // SAFETY: `ProcessTrace` has returned, so `present_event_callback` will never be invoked again.
                    drop(Box::from_raw(ctx_addr as *mut SharedPresentMap));
                }
            })
            .ok()?;

        Some(Self {
            session_handle,
            trace_handle,
            shared,
            worker: Some(worker),
        })
    }

    /// Returns recent frame presentation metrics for `pid` within the last `1.2s`, pruning stale entries.
    pub fn stats_for_pid(&self, pid: u32) -> Option<PresentStats> {
        let mut map = self.shared.lock().ok()?;
        let now = Instant::now();
        map.retain(|_, h| now.duration_since(h.last_seen) < Duration::from_secs(3));

        let hist = map.get(&pid)?;
        if now.duration_since(hist.last_seen) > Duration::from_millis(1200) || hist.frames.len() < 6
        {
            return None;
        }

        let latest_ts = hist.last_etw_ts_100ns;
        // Window of ~1.0 second (10_000_000 * 100ns)
        let cutoff_ts = latest_ts.saturating_sub(10_000_000);
        let mut recent: Vec<f32> = hist
            .frames
            .iter()
            .filter(|&&(ts, ms)| ts >= cutoff_ts && ms > 0.25 && ms < 250.0)
            .map(|&(_, ms)| ms)
            .collect();

        if recent.len() < 5 {
            return None;
        }

        let n = recent.len() as f32;
        let mean_ms: f32 = recent.iter().sum::<f32>() / n;
        if mean_ms <= 0.01 {
            return None;
        }

        let variance: f32 = recent
            .iter()
            .map(|&ms| {
                let d = ms - mean_ms;
                d * d
            })
            .sum::<f32>()
            / n;
        let cv = variance.sqrt() / mean_ms;

        recent.sort_by(|a, b| a.partial_cmp(b).unwrap_or(core::cmp::Ordering::Equal));
        let p99_idx = ((recent.len() - 1) * 99) / 100;
        let p99_ms = recent[p99_idx].max(mean_ms);

        Some(PresentStats {
            fps: 1000.0 / mean_ms,
            one_pct_low_fps: 1000.0 / p99_ms,
            frame_time_cv: cv,
        })
    }
}

impl Drop for PresentTracker {
    fn drop(&mut self) {
        let session_name_utf16: Vec<u16> = SESSION_NAME
            .encode_utf16()
            .chain(core::iter::once(0))
            .collect();
        unsafe {
            let _ = CloseTrace(self.trace_handle);
            let mut stop_buf = TracePropertiesBuffer::new();
            let _ = ControlTraceW(
                self.session_handle,
                session_name_utf16.as_ptr(),
                &mut stop_buf.props,
                EVENT_TRACE_CONTROL_STOP,
            );
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

unsafe extern "system" fn present_event_callback(record: *mut EVENT_RECORD) {
    if record.is_null() {
        return;
    }
    let rec = unsafe { &*record };
    if rec.UserContext.is_null() {
        return;
    }

    let desc = &rec.EventHeader.EventDescriptor;
    if desc.Opcode != EVENT_TRACE_TYPE_START as u8 {
        return;
    }

    let provider = &rec.EventHeader.ProviderId;
    let is_present = (guid_eq(provider, &GUID_DXGI) && desc.Id == DXGI_PRESENT_START_ID)
        || (guid_eq(provider, &GUID_D3D9) && desc.Id == D3D9_PRESENT_START_ID);
    if !is_present {
        return;
    }

    let pid = rec.EventHeader.ProcessId;
    if pid == 0 {
        return;
    }
    let ts_100ns = rec.EventHeader.TimeStamp;
    let shared = unsafe { &*(rec.UserContext as *const SharedPresentMap) };
    if let Ok(mut map) = shared.lock() {
        let now = Instant::now();
        let entry = map.entry(pid).or_insert_with(|| PidPresentHistory {
            last_etw_ts_100ns: ts_100ns,
            last_seen: now,
            frames: VecDeque::with_capacity(MAX_FRAME_SAMPLES),
        });

        let delta_100ns = ts_100ns - entry.last_etw_ts_100ns;
        entry.last_etw_ts_100ns = ts_100ns;
        entry.last_seen = now;

        // Ignore duplicate/sub-swapchain presents within <0.25ms and pauses >500ms
        if (2_500..=5_000_000).contains(&delta_100ns) {
            let ms = (delta_100ns as f32) / 10_000.0;
            if entry.frames.len() >= MAX_FRAME_SAMPLES {
                entry.frames.pop_front();
            }
            entry.frames.push_back((ts_100ns, ms));
        }
    }
}

#[inline]
fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}
