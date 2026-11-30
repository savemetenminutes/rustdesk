//! Client-process watchdog of the Flutter windows and the video-to-texture path, written to the RustDesk log.
//!
//! Inputs:
//! - `heartbeat(window_id, lag_ms, pointer_downs)`: called by every window isolate once per second
//!   (`main_ui_heartbeat`) from a `Timer.periodic`; `lag_ms` is the isolate's own event-loop lag, measured by the
//!   timer's drift; `pointer_downs` is the isolate's total of `PointerDownEvent`s seen by `GestureBinding`.
//! - Windows: `native_input::DOWNS`, the mouse-button presses Windows delivered to the Flutter GUI thread.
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
//! - `[ui-watchdog] ALIVE ...`: every `ALIVE_INTERVAL`, each window's heartbeat age and max lag, each display's
//!   delivered/dropped counts, and the native and Dart pointer-down counts since the previous `ALIVE` line.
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

pub fn heartbeat(window_id: i64, lag_ms: i64, pointer_downs: i64) {
    start();
    let now = Instant::now();
    let mut windows = WINDOWS.lock().unwrap();
    let w = windows.entry(window_id).or_insert_with(|| WindowState {
        last: now,
        stalled_since: None,
        max_lag_ms: 0,
        pointer_downs,
    });
    w.pointer_downs = pointer_downs;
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
    loop {
        std::thread::sleep(TICK);
        let now = Instant::now();
        #[cfg(windows)]
        if !hooked {
            hooked = native_input::install();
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
                    "w{}:age={}ms,maxlag={}ms",
                    id,
                    now.duration_since(w.last).as_millis(),
                    w.max_lag_ms
                ));
                w.max_lag_ms = 0;
            }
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
