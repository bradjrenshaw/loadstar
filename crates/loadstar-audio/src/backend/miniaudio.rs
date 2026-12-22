//! Device layer through a vendored miniaudio (`vendor/miniaudio`), compiled into this crate.
//! miniaudio picks the best backend it can (WASAPI with `IAudioClient3` low-latency shared
//! mode, then DirectSound, then WinMM on Windows; CoreAudio, ALSA, PulseAudio, JACK elsewhere),
//! handles default-device changes, and asks us for interleaved f32 stereo frames. Its own
//! engine, spatializer and resampler are compiled out — Loadstar's mixer produces every sample.
//!
//! Only four C functions cross the boundary (see `loadstar_ma.c`), so miniaudio upgrades never
//! touch Rust code.

#![allow(unsafe_code)]

use std::ffi::{CStr, c_char, c_void};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use super::{StreamInfo, StreamStatus};
use crate::commands::{Command, Garbage};
use crate::engine::{Engine, EngineConfig};

type Callback = unsafe extern "C" fn(user: *mut c_void, out: *mut f32, frames: u32);

unsafe extern "C" {
    fn ls_ma_open(
        sample_rate: u32,
        period_frames: u32,
        cb: Callback,
        user: *mut c_void,
        out_rate: *mut u32,
        out_period: *mut u32,
        out_backend: *mut *const c_char,
        out_result: *mut i32,
    ) -> *mut c_void;
    fn ls_ma_start(handle: *mut c_void) -> i32;
    fn ls_ma_close(handle: *mut c_void);
    fn ls_ma_result_description(result: i32) -> *const c_char;
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MiniaudioConfig {
    /// 0 = the device's native rate.
    pub sample_rate: u32,
    /// 0 = the smallest sensible period (about 3 ms; the driver may clamp it up) — except on
    /// macOS, where 0 keeps the buffer size the host process already runs at (see `open`).
    pub period_frames: usize,
    pub master_gain: f32,
    pub voice_cap: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MiniaudioError(pub String);

/// Everything the data callback touches. Boxed so its address is stable while miniaudio holds
/// the pointer; only the audio thread uses it once the device has started.
struct State {
    engine: Option<Engine>,
    inbox: rtrb::Consumer<Command>,
    garbage: rtrb::Producer<Garbage>,
    finished: rtrb::Producer<(u32, u64)>,
    scheduled: bool,
    heartbeat: Arc<AtomicBool>,
}

pub struct MiniaudioStream {
    stop: mpsc::Sender<()>,
    worker: Option<std::thread::JoinHandle<()>>,
    #[cfg(test)]
    pub(crate) disconnected: Arc<AtomicBool>,
    pub info: StreamInfo,
    pub backend_name: String,
    status: Arc<StreamStatus>,
}

impl MiniaudioStream {
    pub fn status(&self) -> &StreamStatus {
        &self.status
    }
}

impl Drop for MiniaudioStream {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

unsafe extern "C" fn data_callback(user: *mut c_void, out: *mut f32, frames: u32) {
    // SAFETY: the worker keeps the State box alive until close joins the callback. miniaudio calls
    // this from one thread at a time, and the game thread never touches `State` after start.
    let state = unsafe { &mut *(user as *mut State) };
    state.heartbeat.store(true, Ordering::Relaxed);
    if !state.scheduled {
        state.scheduled = true;
        schedule_realtime();
    }
    // SAFETY: miniaudio provides interleaved stereo output.
    mix(state, unsafe {
        std::slice::from_raw_parts_mut(out, frames as usize * 2)
    });
}

fn mix(state: &mut State, out: &mut [f32]) {
    let Some(engine) = state.engine.as_mut() else {
        return;
    };

    while let Ok(cmd) = state.inbox.pop() {
        engine.run(cmd);
    }
    let block = engine.config().block_frames * 2;
    for chunk in out.chunks_mut(block) {
        engine.process(chunk);
    }
    // Nothing below allocates or frees: finished ids and released objects move into the rings;
    // what a full ring refuses waits for the next period.
    let finished = &mut state.finished;
    engine.drain_finished(|f| {
        let _ = finished.push(f);
    });
    let garbage = &mut state.garbage;
    engine.drain_garbage(|g| garbage.push(g).map_err(|rtrb::PushError::Full(g)| g));
}

/// The default output device's IO buffer size as this process currently has it (macOS: what the
/// host's own audio runs at; 512 unless the host asked for something else). `None` elsewhere.
#[cfg(target_os = "macos")]
fn host_buffer_frames() -> Option<u32> {
    #[repr(C)]
    struct Address {
        selector: u32,
        scope: u32,
        element: u32,
    }
    #[link(name = "CoreAudio", kind = "framework")]
    unsafe extern "C" {
        fn AudioObjectGetPropertyData(
            object: u32,
            address: *const Address,
            qualifier_size: u32,
            qualifier: *const c_void,
            size: *mut u32,
            data: *mut c_void,
        ) -> i32;
    }
    const SYSTEM_OBJECT: u32 = 1;
    const GLOBAL: u32 = u32::from_be_bytes(*b"glob");
    let get = |object: u32, selector: &[u8; 4]| -> Option<u32> {
        let address = Address {
            selector: u32::from_be_bytes(*selector),
            scope: GLOBAL,
            element: 0,
        };
        let (mut value, mut size) = (0u32, 4u32);
        // SAFETY: a valid address record and a 4-byte out value of the stated size.
        let status = unsafe {
            AudioObjectGetPropertyData(
                object,
                &address,
                0,
                std::ptr::null(),
                &mut size,
                &mut value as *mut u32 as *mut c_void,
            )
        };
        (status == 0).then_some(value)
    };
    // kAudioHardwarePropertyDefaultOutputDevice, then kAudioDevicePropertyBufferFrameSize.
    let device = get(SYSTEM_OBJECT, b"dOut")?;
    get(device, b"fsiz").filter(|&f| (64..=8192).contains(&f))
}

#[cfg(not(target_os = "macos"))]
fn host_buffer_frames() -> Option<u32> {
    None
}

/// MMCSS "Pro Audio" for miniaudio's thread — the same scheduling the direct backend uses.
fn schedule_realtime() {
    #[cfg(windows)]
    unsafe {
        let mut index = 0u32;
        let _ = windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW(
            windows::core::w!("Pro Audio"),
            &mut index,
        );
    }
}

/// Open the default playback device. Blocks until the device is initialised (the achieved
/// format is needed to size the engine) and started.
pub fn open(
    cfg: MiniaudioConfig,
    inbox: rtrb::Consumer<Command>,
    garbage: rtrb::Producer<Garbage>,
    finished: rtrb::Producer<(u32, u64)>,
) -> Result<MiniaudioStream, MiniaudioError> {
    let status = Arc::new(StreamStatus::default());
    let (ready, opened) = mpsc::sync_channel(1);
    let (stop, shutdown) = mpsc::channel();
    let live = status.clone();
    let pulse = Arc::new(AtomicBool::new(false));
    #[cfg(test)]
    let disconnected = Arc::new(AtomicBool::new(false));
    #[cfg(test)]
    let missing = disconnected.clone();
    // Keep COM context creation and destruction on one thread. Only this worker
    // owns the device; the game thread never waits for a reconnect.
    let worker = std::thread::Builder::new()
        .name("Loadstar output".into())
        .spawn(move || {
            let mut state = Box::new(State {
                engine: None,
                inbox,
                garbage,
                finished,
                scheduled: false,
                heartbeat: pulse.clone(),
            });
            let (mut handle, info, name) = match start(cfg, &mut state, &live) {
                Ok(device) => device,
                Err(e) => {
                    let _ = ready.send(Err(e));
                    return;
                }
            };
            let _ = ready.send(Ok((info, name)));
            let mut retry = cfg;
            retry.sample_rate = info.sample_rate;
            let mut scratch = vec![0.0; (info.sample_rate as usize / 50) * 2];
            #[cfg(test)]
            let available = || !missing.load(Ordering::Relaxed);
            #[cfg(not(test))]
            let available = || true;
            let wait = Duration::from_secs(1);
            while let Err(mpsc::RecvTimeoutError::Timeout) = shutdown.recv_timeout(wait) {
                if available() && pulse.swap(false, Ordering::Relaxed) {
                    continue;
                }
                // Automatic routing did not restore callbacks. Close joins the old
                // callback before the worker accesses the mixer or opens another device.
                unsafe { ls_ma_close(handle) };
                live.running.store(false, Ordering::Relaxed);
                state.scheduled = false;
                loop {
                    pulse.store(false, Ordering::Relaxed);
                    if available()
                        && let Ok((new_handle, _, _)) = start(retry, &mut state, &live)
                    {
                        handle = new_handle;
                        live.reopen_count.fetch_add(1, Ordering::Relaxed);
                        break;
                    }
                    // Keep the command queue draining and let short cues expire offline.
                    for _ in 0..50 {
                        if !matches!(
                            shutdown.recv_timeout(Duration::from_millis(20)),
                            Err(mpsc::RecvTimeoutError::Timeout)
                        ) {
                            return;
                        }
                        mix(&mut state, &mut scratch);
                    }
                }
            }
            unsafe { ls_ma_close(handle) };
            live.running.store(false, Ordering::Relaxed);
        })
        .map_err(|e| MiniaudioError(e.to_string()))?;
    let (info, backend_name) = opened.recv().map_err(|e| MiniaudioError(e.to_string()))??;
    Ok(MiniaudioStream {
        stop,
        worker: Some(worker),
        info,
        backend_name,
        status,
        #[cfg(test)]
        disconnected,
    })
}

fn start(
    cfg: MiniaudioConfig,
    state: &mut Box<State>,
    status: &StreamStatus,
) -> Result<(*mut c_void, StreamInfo, String), MiniaudioError> {
    // miniaudio only takes the IAudioClient3 low-latency path when a specific period is
    // requested (0 means its 10 ms default), so ask for ~3 ms; the driver clamps it up if needed.
    // Likewise `sample_rate` should stay 0: an application-set rate disables that path.
    //
    // Not on macOS. There the IO buffer size belongs to the PROCESS (one value per process and
    // device), so asking for 128 frames also put the host game's own audio — its music and
    // effects, through a different library — on 3 ms deadlines, and all of it crackled whenever
    // the machine was briefly busy (Balatro, on every switch back into its window). Keep what
    // the host already runs at.
    let requested_period = if cfg.period_frames != 0 {
        cfg.period_frames as u32
    } else {
        host_buffer_frames().unwrap_or(128)
    };
    let (mut rate, mut period, mut backend, mut result) =
        (0u32, 0u32, std::ptr::null::<c_char>(), 0i32);
    let user = std::ptr::from_mut(&mut **state).cast();
    // SAFETY: plain FFI call; out-pointers are valid locals.
    let handle = unsafe {
        ls_ma_open(
            cfg.sample_rate,
            requested_period,
            data_callback,
            user,
            &mut rate,
            &mut period,
            &mut backend,
            &mut result,
        )
    };
    if handle.is_null() {
        return Err(MiniaudioError(describe(result)));
    }
    let backend_name = if backend.is_null() {
        "unknown".to_string()
    } else {
        // SAFETY: miniaudio returns a static NUL-terminated string.
        unsafe { CStr::from_ptr(backend) }
            .to_string_lossy()
            .into_owned()
    };
    if backend_name.eq_ignore_ascii_case("null") {
        unsafe { ls_ma_close(handle) };
        return Err(MiniaudioError("no playback endpoint".into()));
    }
    let info = StreamInfo {
        sample_rate: rate,
        period_frames: period.max(1) as usize,
        channels: 2,
    };

    state.engine.get_or_insert_with(|| {
        Engine::new(EngineConfig {
            sample_rate: info.sample_rate,
            block_frames: info.period_frames,
            master_gain: cfg.master_gain,
            voice_cap: cfg.voice_cap,
        })
    });
    // SAFETY: valid handle from ls_ma_open.
    let started = unsafe { ls_ma_start(handle) };
    if started != 0 {
        unsafe { ls_ma_close(handle) };
        return Err(MiniaudioError(format!(
            "start failed: {}",
            describe(started)
        )));
    }
    status.running.store(true, Ordering::Relaxed);
    // A period under 5 ms only happens on a low-latency path (IAudioClient3 or equivalent).
    status.low_latency.store(
        info.period_frames as f32 * 1000.0 / info.sample_rate as f32 <= 5.0,
        Ordering::Relaxed,
    );

    Ok((handle, info, backend_name))
}

fn describe(result: i32) -> String {
    // SAFETY: returns a static string for every code.
    let s = unsafe { CStr::from_ptr(ls_ma_result_description(result)) };
    format!("miniaudio: {} ({result})", s.to_string_lossy())
}
