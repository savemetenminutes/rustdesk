//! Client-process watchdog of the Flutter windows and the video-to-texture path, written to the RustDesk log.
//!
//! Inputs:
//! - `heartbeat(window_id, lag_ms, pointer_downs, frames)`: called by every window isolate once per second
//!   (`main_ui_heartbeat`) from a `Timer.periodic`; `lag_ms` is the isolate's own event-loop lag, measured by the
//!   timer's drift; `pointer_downs` is the isolate's total of `PointerDownEvent`s seen by `GestureBinding`; `frames`
//!   is the isolate's total of `FrameTiming`s, which the engine reports after `eglSwapBuffers` returned.
//! - Windows: `native_input::DOWNS`, the mouse-button presses Windows delivered to the Flutter GUI thread.
//! - Windows: `present`, every `IDXGISwapChain::Present` / `IDXGISwapChain1::Present1` of the process (ANGLE's
//!   `SwapChain11::present`) with its `HRESULT`, and the process's local video memory usage and budget.
//! - `record_video(display, path, delivered)`: called by `VideoRenderer::on_rgba()` / `VideoRenderer::on_texture()`
//!   for every frame; `delivered` is `false` when the frame was dropped before the texture plugin call.
//!
//! Output lines (`log::info!` / `log::warn!`, kept by the release log filter):
//! - `[ui-watchdog] STALL window=<id> heartbeat_age_ms=<n>`: a window isolate missed its heartbeat for
//!   `STALL_AFTER`; `[ui-watchdog] RESUME window=<id> stalled_ms=<n>` when it returns; `[ui-watchdog] GONE window=<id>`
//!   after `GONE_AFTER` without a heartbeat (a closed window).
//! - `[ui-watchdog] LAG window=<id> lag_ms=<n>`: an isolate reported an event-loop lag above `LAG_WARN_MS`.
//! - `[ui-watchdog] VIDEO-STALL display=<n> path=<p> dropped=<n>`: frames arrive for `VIDEO_STALL_AFTER` and none is
//!   delivered to the texture plugin.
//! - `[ui-watchdog] INPUT-LOST native_downs=<n> dart_downs_unchanged_ms=<n>`: Windows delivered
//!   `INPUT_LOST_CLICKS` presses and no isolate's `pointer_downs` changed for `INPUT_LOST_AFTER`;
//!   `[ui-watchdog] INPUT-RESUME` when an isolate reports a pointer-down again.
//! - `[ui-watchdog] PRESENT-FAIL hwnd=<h> title=<t> hr=<hr> removed_reason=<hr> ...`: a `Present` of the window's
//!   swap chain returned a failure `HRESULT` (ANGLE logs it and returns `EGL_SUCCESS`, so the engine keeps reporting
//!   frames); repeated every `PRESENT_FAIL_REPEAT` while it fails; `[ui-watchdog] PRESENT-RESUME` when a `Present`
//!   of that swap chain succeeds again.
//! - `[ui-watchdog] PRESENT-STALL dart_frames=<n> presents=0`: the isolates rasterized frames for `PRESENT_STALL_AFTER`
//!   and the process made no `Present` call; `[ui-watchdog] PRESENT-RESUME-ALL` when `Present` calls return.
//! - `[ui-watchdog] VRAM-PRESSURE gpu=<used>MiB/<total>MiB proc_dxgi=<usage>MiB/<budget>MiB`: the dedicated video
//!   memory used on the whole adapter (`\GPU Adapter Memory(*)\Dedicated Usage`, all processes) reached
//!   `VRAM_PRESSURE` of `DXGI_ADAPTER_DESC::DedicatedVideoMemory`; `[ui-watchdog] VRAM-OK` below `VRAM_OK`.
//!   `proc_dxgi` is the process's own local usage and budget from `IDXGIAdapter3::QueryVideoMemoryInfo`.
//! - `[ui-watchdog] ALIVE ...`: every `ALIVE_INTERVAL`, each window's heartbeat age, max lag and frames, each
//!   display's delivered/dropped counts, each swap chain's ok/occluded/failed `Present` counts, the video memory
//!   usage and budget, and the native and Dart pointer-down counts since the previous `ALIVE` line.
//!
//! The external watcher (`rd-diag-watch.ps1`) triggers a process dump and the per-window UI state dump
//! (`diag-request`, see `diag_request_stamp()`) on `STALL`, `LAG`, `VIDEO-STALL` and `INPUT-LOST`.

use hbb_common::log;
use std::{
    collections::HashMap,
    sync::{Mutex, Once},
    time::{Duration, Instant},
};

const STALL_AFTER: Duration = Duration::from_secs(5);
const GONE_AFTER: Duration = Duration::from_secs(60);
const LAG_WARN_MS: i64 = 2000;
const VIDEO_STALL_AFTER: Duration = Duration::from_secs(5);
const ALIVE_INTERVAL: Duration = Duration::from_secs(300);
const TICK: Duration = Duration::from_secs(1);

struct WindowState {
    last: Instant,
    stalled_since: Option<Instant>,
    max_lag_ms: i64,
    pointer_downs: i64,
    frames: i64,
    frames_logged: i64,
}

#[derive(Default)]
struct VideoState {
    delivered: u64,
    dropped: u64,
    delivered_logged: u64,
    dropped_logged: u64,
    last_delivered: Option<Instant>,
    last_frame: Option<Instant>,
    stalled: bool,
}

lazy_static::lazy_static! {
    static ref WINDOWS: Mutex<HashMap<i64, WindowState>> = Mutex::new(HashMap::new());
    static ref VIDEO: Mutex<HashMap<(usize, &'static str), VideoState>> = Mutex::new(HashMap::new());
}

static START: Once = Once::new();

fn start() {
    START.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("ui-watchdog".to_owned())
            .spawn(run);
        log::info!("[ui-watchdog] started");
    });
}

pub fn heartbeat(window_id: i64, lag_ms: i64, pointer_downs: i64, frames: i64) {
    start();
    let now = Instant::now();
    let mut windows = WINDOWS.lock().unwrap();
    let w = windows.entry(window_id).or_insert_with(|| WindowState {
        last: now,
        stalled_since: None,
        max_lag_ms: 0,
        pointer_downs,
        frames,
        frames_logged: frames,
    });
    w.pointer_downs = pointer_downs;
    w.frames = frames;
    if let Some(since) = w.stalled_since.take() {
        log::warn!(
            "[ui-watchdog] RESUME window={} stalled_ms={}",
            window_id,
            now.duration_since(since).as_millis() + STALL_AFTER.as_millis()
        );
    }
    w.last = now;
    w.max_lag_ms = w.max_lag_ms.max(lag_ms);
    if lag_ms >= LAG_WARN_MS {
        log::warn!("[ui-watchdog] LAG window={} lag_ms={}", window_id, lag_ms);
    }
}

pub fn record_video(display: usize, path: &'static str, delivered: bool) {
    let now = Instant::now();
    let mut video = VIDEO.lock().unwrap();
    let v = video.entry((display, path)).or_default();
    v.last_frame = Some(now);
    if delivered {
        v.delivered += 1;
        v.last_delivered = Some(now);
        if v.stalled {
            v.stalled = false;
            log::warn!("[ui-watchdog] VIDEO-RESUME display={} path={}", display, path);
        }
    } else {
        v.dropped += 1;
    }
}

fn run() {
    let mut last_alive = Instant::now();
    #[cfg(windows)]
    let mut hooked = false;
    let mut dart_downs: i64 = 0;
    let mut dart_downs_changed = Instant::now();
    let mut native_at_change: u64 = 0;
    let mut native_logged: u64 = 0;
    let mut input_lost = false;
    #[cfg(windows)]
    let mut present_watch = present::Watch::new();
    loop {
        std::thread::sleep(TICK);
        let now = Instant::now();
        #[cfg(windows)]
        if !hooked {
            hooked = native_input::install();
        }
        #[cfg(windows)]
        {
            let dart_frames: i64 = WINDOWS.lock().unwrap().values().map(|w| w.frames).sum();
            present_watch.tick(now, dart_frames);
        }
        #[cfg(windows)]
        let native = native_input::DOWNS.load(std::sync::atomic::Ordering::Relaxed);
        #[cfg(not(windows))]
        let native: u64 = 0;
        {
            let total: i64 = WINDOWS.lock().unwrap().values().map(|w| w.pointer_downs).sum();
            if total != dart_downs {
                dart_downs = total;
                dart_downs_changed = now;
                native_at_change = native;
                if input_lost {
                    input_lost = false;
                    log::warn!("[ui-watchdog] INPUT-RESUME dart_downs={} native_downs={}", total, native);
                }
            } else if !input_lost
                && native.saturating_sub(native_at_change) >= INPUT_LOST_CLICKS
                && now.duration_since(dart_downs_changed) >= INPUT_LOST_AFTER
            {
                input_lost = true;
                log::warn!(
                    "[ui-watchdog] INPUT-LOST native_downs={} dart_downs_unchanged_ms={}",
                    native - native_at_change,
                    now.duration_since(dart_downs_changed).as_millis()
                );
            }
        }
        {
            let mut windows = WINDOWS.lock().unwrap();
            for (id, w) in windows.iter_mut() {
                let age = now.duration_since(w.last);
                if age >= STALL_AFTER && w.stalled_since.is_none() {
                    w.stalled_since = Some(now);
                    log::warn!(
                        "[ui-watchdog] STALL window={} heartbeat_age_ms={}",
                        id,
                        age.as_millis()
                    );
                }
            }
            // A closed window's isolate stops beating for good; it is forgotten after `GONE_AFTER`.
            windows.retain(|id, w| {
                let gone = now.duration_since(w.last) >= GONE_AFTER;
                if gone {
                    log::info!("[ui-watchdog] GONE window={}", id);
                }
                !gone
            });
        }
        {
            let mut video = VIDEO.lock().unwrap();
            for ((display, path), v) in video.iter_mut() {
                let recent_frames = v.last_frame.map_or(false, |t| now.duration_since(t) < TICK * 2);
                let delivered_age = v.last_delivered.map_or(Duration::MAX, |t| now.duration_since(t));
                if recent_frames && delivered_age >= VIDEO_STALL_AFTER && !v.stalled {
                    v.stalled = true;
                    log::warn!(
                        "[ui-watchdog] VIDEO-STALL display={} path={} dropped={}",
                        display,
                        path,
                        v.dropped
                    );
                }
            }
        }
        if now.duration_since(last_alive) >= ALIVE_INTERVAL {
            last_alive = now;
            let mut parts = Vec::new();
            for (id, w) in WINDOWS.lock().unwrap().iter_mut() {
                parts.push(format!(
                    "w{}:age={}ms,maxlag={}ms,frames={}",
                    id,
                    now.duration_since(w.last).as_millis(),
                    w.max_lag_ms,
                    w.frames - w.frames_logged
                ));
                w.max_lag_ms = 0;
                w.frames_logged = w.frames;
            }
            #[cfg(windows)]
            parts.push(present_watch.alive());
            for ((display, path), v) in VIDEO.lock().unwrap().iter_mut() {
                parts.push(format!(
                    "d{}/{}:delivered={},dropped={}",
                    display,
                    path,
                    v.delivered - v.delivered_logged,
                    v.dropped - v.dropped_logged
                ));
                v.delivered_logged = v.delivered;
                v.dropped_logged = v.dropped;
            }
            parts.push(format!(
                "native_downs={} dart_downs_total={}",
                native - native_logged,
                dart_downs
            ));
            native_logged = native;
            log::info!("[ui-watchdog] ALIVE {}", parts.join(" "));
        }
    }
}

/// Mouse-button presses that Windows delivers to the Flutter GUI thread, counted by a `WH_MOUSE` thread hook
/// (`SetWindowsHookExW` with `hmod` NULL and the GUI thread id: a local hook whose procedure runs on that thread
/// during `GetMessage` / `PeekMessage`).
#[cfg(windows)]
mod native_input {
    use hbb_common::log;
    use std::sync::atomic::{AtomicU64, Ordering};
    use winapi::{
        shared::{
            minwindef::{BOOL, DWORD, LPARAM, LRESULT, TRUE, WPARAM},
            windef::HWND,
        },
        um::winuser::{
            CallNextHookEx, EnumWindows, GetClassNameW, GetWindowThreadProcessId, SetWindowsHookExW, HC_ACTION,
            WH_MOUSE, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_RBUTTONDOWN, WM_XBUTTONDOWN,
        },
    };

    pub static DOWNS: AtomicU64 = AtomicU64::new(0);

    unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION {
            match wparam as u32 {
                WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => {
                    DOWNS.fetch_add(1, Ordering::Relaxed);
                }
                _ => {}
            }
        }
        CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
    }

    unsafe extern "system" fn find_gui_thread(hwnd: HWND, out: LPARAM) -> BOOL {
        let mut pid: DWORD = 0;
        let tid = GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != std::process::id() {
            return TRUE;
        }
        let mut buf = [0u16; 64];
        let n = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as _);
        let class = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
        if class == "FLUTTER_RUNNER_WIN32_WINDOW" || class == "RustdeskMultiWindow" {
            *(out as *mut DWORD) = tid;
            return 0;
        }
        TRUE
    }

    /// Installs the hook on the thread of the process's Flutter window; `false` while no such window exists.
    pub fn install() -> bool {
        unsafe {
            let mut tid: DWORD = 0;
            EnumWindows(Some(find_gui_thread), &mut tid as *mut DWORD as LPARAM);
            if tid == 0 {
                return false;
            }
            let h = SetWindowsHookExW(WH_MOUSE, Some(hook_proc), std::ptr::null_mut(), tid);
            log::info!("[ui-watchdog] native mouse hook thread={} installed={}", tid, !h.is_null());
            !h.is_null()
        }
    }
}

/// Clicks Windows delivered vs. clicks the window isolates reported (`heartbeat(.., pointer_downs)`): `INPUT-LOST`
/// when `INPUT_LOST_CLICKS` native presses arrive and no isolate reports a pointer-down for `INPUT_LOST_AFTER`.
const INPUT_LOST_CLICKS: u64 = 5;
const INPUT_LOST_AFTER: Duration = Duration::from_secs(10);

/// Modification time (ms since the Unix epoch) of `diag-request` in the config directory, 0 when absent. Every
/// window isolate polls it and writes its `[ui-dump]` when the value changes.
pub fn diag_request_stamp() -> i64 {
    std::fs::metadata(hbb_common::config::Config::path("diag-request"))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64)
}

/// `Present` calls of the process's DXGI swap chains, counted by patching the `Present` (slot `SLOT_PRESENT`) and
/// `Present1` (slot `SLOT_PRESENT1`) entries of the `IDXGISwapChain1` vtables that `dxgi.dll` hands out for a
/// flip-model and a blt-model swap chain of a hardware D3D11 device. Every swap chain of the same class shares the
/// vtable, ANGLE's included, so already created swap chains are covered.
///
/// ANGLE's `SwapChain11::present` logs a failed `Present` and returns `EGL_SUCCESS`; the engine then reports the frame
/// as rasterized while the window keeps its last presented image. The hook records the `HRESULT` the engine never sees.
#[cfg(windows)]
mod present {
    use hbb_common::log;
    use std::{
        cell::Cell,
        collections::HashMap,
        ptr::{null, null_mut},
        sync::{
            atomic::{AtomicU64, AtomicUsize, Ordering},
            Mutex,
        },
        time::{Duration, Instant},
    };
    use winapi::{
        ctypes::c_void,
        shared::{
            dxgi::{
                CreateDXGIFactory1, IDXGIAdapter, IDXGIDevice, IDXGISwapChain, DXGI_PRESENT_TEST,
                DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_SWAP_EFFECT_SEQUENTIAL,
            },
            dxgi1_2::{
                IDXGIFactory2, IDXGISwapChain1, DXGI_ALPHA_MODE_UNSPECIFIED, DXGI_PRESENT_PARAMETERS,
                DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
            },
            dxgi1_4::{IDXGIAdapter3, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO},
            dxgiformat::DXGI_FORMAT_B8G8R8A8_UNORM,
            dxgitype::{DXGI_SAMPLE_DESC, DXGI_USAGE_RENDER_TARGET_OUTPUT},
            dxgi::DXGI_ADAPTER_DESC,
            minwindef::{DWORD, UINT},
            windef::HWND,
            winerror::{DXGI_STATUS_OCCLUDED, HRESULT},
        },
        um::{
            d3d11::{D3D11CreateDevice, ID3D11Device, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION},
            d3dcommon::D3D_DRIVER_TYPE_HARDWARE,
            memoryapi::VirtualProtect,
            pdh::{
                PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
                PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_LARGE, PDH_HCOUNTER, PDH_HQUERY, PDH_STATUS,
            },
            unknwnbase::IUnknown,
            winnt::PAGE_READWRITE,
            winuser::{CreateWindowExW, DestroyWindow, InternalGetWindowText, IsWindow, WS_POPUP},
        },
        Interface,
    };

    const SLOT_PRESENT: usize = 8;
    const SLOT_PRESENT1: usize = 22;
    const MAX_VTABLES: usize = 4;
    const PRESENT_STALL_AFTER: Duration = Duration::from_secs(10);
    const PRESENT_STALL_FRAMES: i64 = 10;
    const PRESENT_FAIL_REPEAT: Duration = Duration::from_secs(60);
    const VRAM_PRESSURE: f64 = 0.95;
    const VRAM_OK: f64 = 0.85;
    const INSTALL_ATTEMPTS: u32 = 3;

    type PresentFn = unsafe extern "system" fn(*mut IDXGISwapChain, UINT, UINT) -> HRESULT;
    type Present1Fn =
        unsafe extern "system" fn(*mut IDXGISwapChain1, UINT, UINT, *const DXGI_PRESENT_PARAMETERS) -> HRESULT;

    #[allow(clippy::declare_interior_mutable_const)]
    const ZERO: AtomicUsize = AtomicUsize::new(0);
    static VTABLES: [AtomicUsize; MAX_VTABLES] = [ZERO; MAX_VTABLES];
    static ORIG_PRESENT: [AtomicUsize; MAX_VTABLES] = [ZERO; MAX_VTABLES];
    static ORIG_PRESENT1: [AtomicUsize; MAX_VTABLES] = [ZERO; MAX_VTABLES];
    static PRESENTS: AtomicU64 = AtomicU64::new(0);

    thread_local! {
        /// `Present1` MAY call `Present` through the vtable; only the outermost call is recorded.
        static DEPTH: Cell<u32> = Cell::new(0);
    }

    #[derive(Default)]
    struct Chain {
        hwnd: usize,
        ok: u64,
        occluded: u64,
        failed: u64,
        last_fail_hr: HRESULT,
        removed_reason: Option<HRESULT>,
        ok_seen: u64,
        failed_seen: u64,
        logged: (u64, u64, u64),
        failing_since: Option<Instant>,
        last_fail_log: Option<Instant>,
    }

    lazy_static::lazy_static! {
        static ref CHAINS: Mutex<HashMap<usize, Chain>> = Mutex::new(HashMap::new());
    }

    unsafe fn slot_of(this: *mut c_void) -> usize {
        let vt = *(this as *const usize);
        (0..MAX_VTABLES).find(|i| VTABLES[*i].load(Ordering::Acquire) == vt).unwrap_or(0)
    }

    unsafe fn hwnd_of(sc: *mut IDXGISwapChain) -> usize {
        let mut sc1: *mut IDXGISwapChain1 = null_mut();
        if (*sc).QueryInterface(&IDXGISwapChain1::uuidof(), &mut sc1 as *mut _ as _) < 0 || sc1.is_null() {
            return 0;
        }
        let mut h: HWND = null_mut();
        (*sc1).GetHwnd(&mut h);
        (*sc1).Release();
        h as usize
    }

    unsafe fn removed_reason(sc: *mut IDXGISwapChain) -> Option<HRESULT> {
        let mut dev: *mut ID3D11Device = null_mut();
        if (*sc).GetDevice(&ID3D11Device::uuidof(), &mut dev as *mut _ as _) < 0 || dev.is_null() {
            return None;
        }
        let r = (*dev).GetDeviceRemovedReason();
        (*dev).Release();
        Some(r)
    }

    unsafe fn record(sc: *mut IDXGISwapChain, hr: HRESULT) {
        PRESENTS.fetch_add(1, Ordering::Relaxed);
        let hwnd = hwnd_of(sc);
        let mut chains = CHAINS.lock().unwrap();
        let c = chains.entry(sc as usize).or_default();
        if c.hwnd != hwnd {
            *c = Chain { hwnd, ..Default::default() };
        }
        if hr < 0 {
            c.failed += 1;
            c.last_fail_hr = hr;
            if c.removed_reason.is_none() {
                c.removed_reason = removed_reason(sc);
            }
        } else if hr == DXGI_STATUS_OCCLUDED {
            c.occluded += 1;
        } else {
            c.ok += 1;
        }
    }

    fn enter() -> bool {
        DEPTH.with(|d| {
            let v = d.get();
            d.set(v + 1);
            v == 0
        })
    }

    fn leave() {
        DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }

    unsafe extern "system" fn present_hook(this: *mut IDXGISwapChain, sync: UINT, flags: UINT) -> HRESULT {
        let orig: PresentFn = std::mem::transmute(ORIG_PRESENT[slot_of(this as _)].load(Ordering::Acquire));
        let outer = enter();
        let hr = orig(this, sync, flags);
        leave();
        if outer && flags & DXGI_PRESENT_TEST == 0 {
            record(this, hr);
        }
        hr
    }

    unsafe extern "system" fn present1_hook(
        this: *mut IDXGISwapChain1,
        sync: UINT,
        flags: UINT,
        params: *const DXGI_PRESENT_PARAMETERS,
    ) -> HRESULT {
        let orig: Present1Fn = std::mem::transmute(ORIG_PRESENT1[slot_of(this as _)].load(Ordering::Acquire));
        let outer = enter();
        let hr = orig(this, sync, flags, params);
        leave();
        if outer && flags & DXGI_PRESENT_TEST == 0 {
            record(this as *mut IDXGISwapChain, hr);
        }
        hr
    }

    /// Patches `SLOT_PRESENT` and `SLOT_PRESENT1` of the vtable `vt`; `false` when it is already patched or no slot
    /// of `VTABLES` is free.
    unsafe fn patch(vt: *mut usize) -> bool {
        let vtu = vt as usize;
        for i in 0..MAX_VTABLES {
            let cur = VTABLES[i].load(Ordering::Acquire);
            if cur == vtu {
                return false;
            }
            if cur != 0 {
                continue;
            }
            ORIG_PRESENT[i].store(*vt.add(SLOT_PRESENT), Ordering::Release);
            ORIG_PRESENT1[i].store(*vt.add(SLOT_PRESENT1), Ordering::Release);
            VTABLES[i].store(vtu, Ordering::Release);
            let base = vt.add(SLOT_PRESENT) as *mut c_void;
            let len = (SLOT_PRESENT1 - SLOT_PRESENT + 1) * std::mem::size_of::<usize>();
            let mut old: DWORD = 0;
            if VirtualProtect(base as _, len, PAGE_READWRITE, &mut old) == 0 {
                VTABLES[i].store(0, Ordering::Release);
                return false;
            }
            std::ptr::write_volatile(vt.add(SLOT_PRESENT), present_hook as usize);
            std::ptr::write_volatile(vt.add(SLOT_PRESENT1), present1_hook as usize);
            VirtualProtect(base as _, len, old, &mut old);
            return true;
        }
        false
    }

    /// Creates a hardware D3D11 device, one flip-model and one blt-model swap chain on hidden windows, patches their
    /// vtables, and keeps the device's `IDXGIAdapter3` for `QueryVideoMemoryInfo`.
    unsafe fn install(adapter_out: &mut *mut IDXGIAdapter3) -> Result<usize, String> {
        let mut dev: *mut ID3D11Device = null_mut();
        let hr = D3D11CreateDevice(
            null_mut(),
            D3D_DRIVER_TYPE_HARDWARE,
            null_mut(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            null(),
            0,
            D3D11_SDK_VERSION,
            &mut dev,
            null_mut(),
            null_mut(),
        );
        if hr < 0 || dev.is_null() {
            return Err(format!("D3D11CreateDevice hr={:#010x}", hr));
        }
        let mut dxgi_dev: *mut IDXGIDevice = null_mut();
        if (*dev).QueryInterface(&IDXGIDevice::uuidof(), &mut dxgi_dev as *mut _ as _) >= 0 && !dxgi_dev.is_null() {
            let mut ad: *mut IDXGIAdapter = null_mut();
            if (*dxgi_dev).GetAdapter(&mut ad) >= 0 && !ad.is_null() {
                let mut ad3: *mut IDXGIAdapter3 = null_mut();
                if (*ad).QueryInterface(&IDXGIAdapter3::uuidof(), &mut ad3 as *mut _ as _) >= 0 {
                    *adapter_out = ad3;
                }
                (*ad).Release();
            }
            (*dxgi_dev).Release();
        }
        let mut factory: *mut IDXGIFactory2 = null_mut();
        let hr = CreateDXGIFactory1(&IDXGIFactory2::uuidof(), &mut factory as *mut _ as _);
        if hr < 0 || factory.is_null() {
            (*dev).Release();
            return Err(format!("CreateDXGIFactory1 hr={:#010x}", hr));
        }
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        let mut patched = 0;
        for (effect, count) in [(DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, 2), (DXGI_SWAP_EFFECT_SEQUENTIAL, 1)] {
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                WS_POPUP,
                0,
                0,
                16,
                16,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
            );
            if hwnd.is_null() {
                continue;
            }
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: 16,
                Height: 16,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: 0,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: count,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: effect,
                AlphaMode: DXGI_ALPHA_MODE_UNSPECIFIED,
                Flags: 0,
            };
            let mut sc: *mut IDXGISwapChain1 = null_mut();
            let hr = (*factory).CreateSwapChainForHwnd(dev as *mut IUnknown, hwnd, &desc, null(), null_mut(), &mut sc);
            if hr >= 0 && !sc.is_null() {
                if patch(*(sc as *const *mut usize)) {
                    patched += 1;
                }
                (*sc).Release();
            } else {
                log::warn!("[ui-watchdog] present hook: CreateSwapChainForHwnd effect={} hr={:#010x}", effect, hr);
            }
            DestroyWindow(hwnd);
        }
        (*factory).Release();
        (*dev).Release();
        if VTABLES[0].load(Ordering::Acquire) == 0 {
            return Err("no vtable patched".to_owned());
        }
        Ok(patched)
    }

    unsafe fn title(hwnd: usize) -> String {
        let mut buf = [0u16; 128];
        let n = InternalGetWindowText(hwnd as HWND, buf.as_mut_ptr(), buf.len() as _);
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }

    /// Dedicated video memory in use on the whole adapter, all processes: the sum of the `\GPU Adapter Memory(*)\Dedicated
    /// Usage` instances whose name starts with the adapter's `luid_0x<HighPart>_0x<LowPart>`; the total is
    /// `DXGI_ADAPTER_DESC::DedicatedVideoMemory`.
    struct AdapterMemory {
        query: PDH_HQUERY,
        counter: PDH_HCOUNTER,
        luid_prefix: String,
        total: u64,
        used: Option<u64>,
    }

    /// `PDH_MORE_DATA` (`pdhmsg.h`), returned by `PdhGetFormattedCounterArrayW` for the buffer-size call.
    const PDH_MORE_DATA: PDH_STATUS = 0x800007D2u32 as PDH_STATUS;
    const ADAPTER_MEMORY_EVERY: u32 = 5;

    impl AdapterMemory {
        unsafe fn open(adapter: *mut IDXGIAdapter3) -> Option<Self> {
            if adapter.is_null() {
                return None;
            }
            let mut desc: DXGI_ADAPTER_DESC = std::mem::zeroed();
            if (*adapter).GetDesc(&mut desc) < 0 {
                return None;
            }
            let mut query: PDH_HQUERY = null_mut();
            if PdhOpenQueryW(null(), 0, &mut query) != 0 {
                return None;
            }
            let path: Vec<u16> = "\\GPU Adapter Memory(*)\\Dedicated Usage\0".encode_utf16().collect();
            let mut counter: PDH_HCOUNTER = null_mut();
            if PdhAddEnglishCounterW(query, path.as_ptr(), 0, &mut counter) != 0 {
                PdhCloseQuery(query);
                return None;
            }
            Some(AdapterMemory {
                query,
                counter,
                luid_prefix: format!(
                    "luid_0x{:08x}_0x{:08x}",
                    desc.AdapterLuid.HighPart as u32, desc.AdapterLuid.LowPart
                ),
                total: desc.DedicatedVideoMemory as u64,
                used: None,
            })
        }

        unsafe fn sample(&mut self) {
            self.used = None;
            if PdhCollectQueryData(self.query) != 0 {
                return;
            }
            let (mut size, mut count): (DWORD, DWORD) = (0, 0);
            if PdhGetFormattedCounterArrayW(self.counter, PDH_FMT_LARGE, &mut size, &mut count, null_mut())
                != PDH_MORE_DATA
            {
                return;
            }
            let mut buf = vec![0u64; (size as usize + 7) / 8];
            let items = buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
            if PdhGetFormattedCounterArrayW(self.counter, PDH_FMT_LARGE, &mut size, &mut count, items) != 0 {
                return;
            }
            let mut used = 0u64;
            for i in 0..count as usize {
                let item = &*items.add(i);
                let mut len = 0;
                while *item.szName.add(len) != 0 {
                    len += 1;
                }
                let name = String::from_utf16_lossy(std::slice::from_raw_parts(item.szName, len)).to_lowercase();
                if name.starts_with(&self.luid_prefix) {
                    used += (*item.FmtValue.u.largeValue()).max(0) as u64;
                }
            }
            self.used = Some(used);
        }
    }

    pub struct Watch {
        attempts: u32,
        installed: bool,
        adapter: *mut IDXGIAdapter3,
        adapter_memory: Option<AdapterMemory>,
        ticks: u32,
        stall_presents: u64,
        stall_frames: i64,
        stall_since: Instant,
        stalled: bool,
        vram_pressure: bool,
    }

    impl Watch {
        pub fn new() -> Self {
            Watch {
                attempts: 0,
                installed: false,
                adapter: null_mut(),
                adapter_memory: None,
                ticks: 0,
                stall_presents: 0,
                stall_frames: 0,
                stall_since: Instant::now(),
                stalled: false,
                vram_pressure: false,
            }
        }

        /// `(usage, budget)` of the process's local video memory as `IDXGIAdapter3::QueryVideoMemoryInfo` reports it,
        /// bytes.
        fn vram(&self) -> Option<(u64, u64)> {
            if self.adapter.is_null() {
                return None;
            }
            let mut info: DXGI_QUERY_VIDEO_MEMORY_INFO = unsafe { std::mem::zeroed() };
            let hr = unsafe { (*self.adapter).QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info) };
            (hr >= 0).then_some((info.CurrentUsage, info.Budget))
        }

        /// `(used, total)` dedicated video memory of the whole adapter, bytes, from the last `AdapterMemory::sample`.
        fn gpu(&self) -> Option<(u64, u64)> {
            let m = self.adapter_memory.as_ref()?;
            Some((m.used?, m.total))
        }

        fn vram_text(&self) -> String {
            let gpu = match self.gpu() {
                Some((u, t)) => format!("gpu={}MiB/{}MiB", u >> 20, t >> 20),
                None => "gpu=?".to_owned(),
            };
            match self.vram() {
                Some((u, b)) => format!("{} proc_dxgi={}MiB/{}MiB", gpu, u >> 20, b >> 20),
                None => format!("{} proc_dxgi=?", gpu),
            }
        }

        pub fn tick(&mut self, now: Instant, dart_frames: i64) {
            if !self.installed && self.attempts < INSTALL_ATTEMPTS {
                self.attempts += 1;
                match unsafe { install(&mut self.adapter) } {
                    Ok(n) => {
                        self.installed = true;
                        self.adapter_memory = unsafe { AdapterMemory::open(self.adapter) };
                        if let Some(m) = self.adapter_memory.as_mut() {
                            unsafe { m.sample() };
                        }
                        log::info!("[ui-watchdog] present hook installed vtables={} {}", n, self.vram_text());
                    }
                    Err(e) => log::warn!("[ui-watchdog] present hook attempt {} failed: {}", self.attempts, e),
                }
                self.stall_presents = PRESENTS.load(Ordering::Relaxed);
                self.stall_frames = dart_frames;
                self.stall_since = now;
            }
            let presents = PRESENTS.load(Ordering::Relaxed);
            if presents != self.stall_presents || dart_frames < self.stall_frames {
                if self.stalled && presents != self.stall_presents {
                    self.stalled = false;
                    log::warn!(
                        "[ui-watchdog] PRESENT-RESUME-ALL stalled_ms={}",
                        now.duration_since(self.stall_since).as_millis()
                    );
                }
                self.stall_presents = presents;
                self.stall_frames = dart_frames;
                self.stall_since = now;
            } else if !self.stalled
                && dart_frames - self.stall_frames >= PRESENT_STALL_FRAMES
                && now.duration_since(self.stall_since) >= PRESENT_STALL_AFTER
            {
                self.stalled = true;
                log::warn!(
                    "[ui-watchdog] PRESENT-STALL dart_frames={} presents=0 since_ms={} hook_installed={} {}",
                    dart_frames - self.stall_frames,
                    now.duration_since(self.stall_since).as_millis(),
                    self.installed,
                    self.vram_text()
                );
            }
            let vram = self.vram_text();
            let mut lines = Vec::new();
            {
                let mut chains = CHAINS.lock().unwrap();
                chains.retain(|_, c| unsafe { IsWindow(c.hwnd as HWND) } != 0);
                for (sc, c) in chains.iter_mut() {
                    if c.failed > c.failed_seen {
                        let t = unsafe { title(c.hwnd) };
                        let reason = c.removed_reason.map_or("?".to_owned(), |r| format!("{:#010x}", r));
                        if c.failing_since.is_none() {
                            c.failing_since = Some(now);
                            c.last_fail_log = Some(now);
                            lines.push(format!(
                                "[ui-watchdog] PRESENT-FAIL swapchain={:#x} hwnd={:#x} title=\"{}\" hr={:#010x} removed_reason={} failed={} ok={} {}",
                                sc, c.hwnd, t, c.last_fail_hr, reason, c.failed, c.ok, vram
                            ));
                        } else if c.last_fail_log.map_or(true, |l| now.duration_since(l) >= PRESENT_FAIL_REPEAT) {
                            c.last_fail_log = Some(now);
                            lines.push(format!(
                                "[ui-watchdog] PRESENT-FAIL-CONT swapchain={:#x} hwnd={:#x} title=\"{}\" hr={:#010x} removed_reason={} failed={} ok={} failing_ms={} {}",
                                sc,
                                c.hwnd,
                                t,
                                c.last_fail_hr,
                                reason,
                                c.failed,
                                c.ok,
                                c.failing_since.map_or(0, |f| now.duration_since(f).as_millis()),
                                vram
                            ));
                        }
                    } else if c.ok > c.ok_seen {
                        if let Some(since) = c.failing_since.take() {
                            lines.push(format!(
                                "[ui-watchdog] PRESENT-RESUME swapchain={:#x} hwnd={:#x} failing_ms={} failed={}",
                                sc,
                                c.hwnd,
                                now.duration_since(since).as_millis(),
                                c.failed
                            ));
                            c.removed_reason = None;
                        }
                    }
                    c.failed_seen = c.failed;
                    c.ok_seen = c.ok;
                }
            }
            for l in lines {
                log::warn!("{}", l);
            }
            self.ticks = self.ticks.wrapping_add(1);
            if self.ticks % ADAPTER_MEMORY_EVERY == 0 {
                if let Some(m) = self.adapter_memory.as_mut() {
                    unsafe { m.sample() };
                }
            }
            if let Some((u, t)) = self.gpu() {
                let ratio = if t == 0 { 0.0 } else { u as f64 / t as f64 };
                if !self.vram_pressure && ratio >= VRAM_PRESSURE {
                    self.vram_pressure = true;
                    log::warn!("[ui-watchdog] VRAM-PRESSURE {}", self.vram_text());
                } else if self.vram_pressure && ratio < VRAM_OK {
                    self.vram_pressure = false;
                    log::warn!("[ui-watchdog] VRAM-OK {}", self.vram_text());
                }
            }
        }

        /// Per swap chain `ok`/`occluded`/`failed` `Present` counts since the previous call, and the video memory.
        pub fn alive(&mut self) -> String {
            let mut parts = Vec::new();
            for (_, c) in CHAINS.lock().unwrap().iter_mut() {
                parts.push(format!(
                    "p{:#x}:ok={},occl={},fail={}",
                    c.hwnd,
                    c.ok - c.logged.0,
                    c.occluded - c.logged.1,
                    c.failed - c.logged.2
                ));
                c.logged = (c.ok, c.occluded, c.failed);
            }
            parts.push(format!("present_hook={} {}", self.installed, self.vram_text()));
            parts.join(" ")
        }
    }
}
