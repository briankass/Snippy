//! Global shortcuts: Print Screen and Win+Shift+S open Snippy instead of the Windows
//! Snipping Tool.
//!
//! Windows reserves Win+Shift+S for itself (RegisterHotKey can't take it), so this uses a
//! low-level keyboard hook that sees keys before the shell does and swallows the ones we
//! handle.
//!
//! Low-level hooks are fragile: Windows *silently removes* a hook whose callback doesn't
//! return quickly (LowLevelHooksTimeout), and it deprioritises background apps with no
//! visible window — exactly Snippy's state when it's hidden in the tray. So:
//! * the callback never blocks: it only `try_send`s into a bounded queue; a separate
//!   notifier thread wakes the UI;
//! * the hook thread runs at the highest priority and the process opts out of power
//!   throttling;
//! * raw keyboard input (a separate channel Windows never times out) watches for our keys:
//!   if raw input sees Print Screen / Win+Shift+S but the hook didn't, the hook was dropped
//!   and is re-installed on the spot (logged to the diagnostics log);
//! * a watchdog also re-installs the hook every couple of seconds.
//!
//! Limitation (by Windows design): low-level hooks don't see keys while a program running
//! as administrator has focus.

#![cfg_attr(not(windows), allow(dead_code))] // the hook itself is Windows-only

use crate::AppEvent;
use eframe::egui;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hotkey {
    PrintScreen,
    WinShiftS,
}

static PRINT_SCREEN: AtomicBool = AtomicBool::new(false);
static WIN_SHIFT_S: AtomicBool = AtomicBool::new(false);
/// Close a Windows Snipping Tool that pops up right after a shortcut Snippy handled.
static CLOSE_SNIPPING_TOOL: AtomicBool = AtomicBool::new(true);
/// Filled by the hook callback (never blocks: bounded + `try_send`).
static QUEUE: OnceLock<SyncSender<Hotkey>> = OnceLock::new();

/// A key-down starts a new press (fire!) unless it's auto-repeat of a press we're already
/// handling. If the matching key-up was somehow missed, a gap longer than any auto-repeat
/// interval also counts as a new press, so a shortcut can never get stuck.
fn new_press(swallowing: &AtomicBool, last_down: &std::sync::atomic::AtomicU32, now: u32) -> bool {
    let gap = now.wrapping_sub(last_down.swap(now, Ordering::Relaxed));
    let was = swallowing.swap(true, Ordering::Relaxed);
    !was || gap > 700
}

/// Enables/disables each shortcut (cheap; the hook stays installed).
pub fn configure(print_screen: bool, win_shift_s: bool, close_snipping_tool: bool) {
    PRINT_SCREEN.store(print_screen, Ordering::Relaxed);
    WIN_SHIFT_S.store(win_shift_s, Ordering::Relaxed);
    CLOSE_SNIPPING_TOOL.store(close_snipping_tool, Ordering::Relaxed);
}

/// Called from the hook callback: must return immediately. Returns whether it was queued.
fn fire(h: Hotkey) -> bool {
    QUEUE.get().is_some_and(|q| q.try_send(h).is_ok())
}

/// Starts the notifier thread that turns queued hotkeys into app events + UI wake-ups.
/// Returns false if already started.
fn start_notifier(ctx: &egui::Context, tx: Sender<AppEvent>) -> bool {
    let (qtx, qrx) = mpsc::sync_channel::<Hotkey>(16);
    if QUEUE.set(qtx).is_err() {
        return false;
    }
    let ctx = ctx.clone();
    std::thread::Builder::new()
        .name("snippy-hotkey-notify".into())
        .spawn(move || {
            for h in qrx {
                crate::diag::log(&format!("shortcut: {h:?} -> waking Snippy"));
                if tx.send(AppEvent::Hotkey(h)).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
        })
        .ok();
    true
}

#[cfg(windows)]
pub fn install(ctx: &egui::Context, tx: Sender<AppEvent>) {
    if !start_notifier(ctx, tx) {
        return; // already installed
    }
    imp::opt_out_of_power_throttling();
    imp::start_diagnostics();
    std::thread::Builder::new()
        .name("snippy-hotkeys".into())
        .spawn(|| unsafe { imp::run() })
        .ok();
}

#[cfg(not(windows))]
pub fn install(ctx: &egui::Context, tx: Sender<AppEvent>) {
    start_notifier(ctx, tx);
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::sync::atomic::{AtomicIsize, AtomicU32, AtomicU8};
    use windows::core::w;
    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::SystemInformation::GetTickCount;
    use windows::Win32::UI::Input::{
        GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RIDEV_INPUTSINK,
        RID_INPUT, RIM_TYPEKEYBOARD,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentThread, ProcessPowerThrottling, SetProcessInformation, SetThreadPriority,
        PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
        THREAD_PRIORITY_TIME_CRITICAL,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
        VIRTUAL_KEY, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT, VK_SNAPSHOT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassW, SetTimer,
        SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HC_ACTION, HHOOK, HWND_MESSAGE, KBDLLHOOKSTRUCT,
        LLKHF_INJECTED, MSG, RI_KEY_BREAK, WH_KEYBOARD_LL, WINDOW_EX_STYLE, WINDOW_STYLE, WM_INPUT, WM_KEYDOWN,
        WM_SYSKEYDOWN, WM_TIMER, WNDCLASSW,
    };

    /// How often the hook is re-installed anyway, in case Windows silently removed it.
    const REINSTALL_MS: u32 = 2_000;
    /// If raw input sees one of our keys and the hook hasn't seen it within this long, the
    /// hook was dropped.
    const MISS_WINDOW_MS: u32 = 400;

    /// The installed hook (an `HHOOK`), owned by the hook thread.
    static CURRENT: AtomicIsize = AtomicIsize::new(0);
    /// `GetTickCount` when the hook last saw one of our keys go down.
    static HOOK_SAW: AtomicU32 = AtomicU32::new(0);
    static MODULE: AtomicIsize = AtomicIsize::new(0);

    /// True while we're swallowing an `S` press (so its key-up is swallowed too).
    static SWALLOWING_S: AtomicBool = AtomicBool::new(false);
    static SWALLOWING_PRTSC: AtomicBool = AtomicBool::new(false);

    /// Hidden in the tray, Snippy has no visible window and Windows 11 may throttle it,
    /// which can make the hook miss its deadline. Opt out of that.
    pub fn opt_out_of_power_throttling() {
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: 0, // 0 = "don't throttle execution speed"
        };
        unsafe {
            let _ = SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                &state as *const _ as *const _,
                std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            );
        }
    }

    fn held(vk: VIRTUAL_KEY) -> bool {
        unsafe { (GetAsyncKeyState(vk.0 as i32) as u16) & 0x8000 != 0 }
    }

    /// Releasing Win after a swallowed key would open the Start menu (the shell thinks Win
    /// was tapped alone). A harmless dummy key press in between prevents that.
    fn suppress_start_menu() {
        const VK_DUMMY: VIRTUAL_KEY = VIRTUAL_KEY(0xFF);
        let key = |flags: KEYBD_EVENT_FLAGS| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VK_DUMMY, wScan: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
        };
        unsafe {
            SendInput(&[key(KEYBD_EVENT_FLAGS(0)), key(KEYEVENTF_KEYUP)], std::mem::size_of::<INPUT>() as i32);
        }
    }

    /// The hook callback. Keep it tiny: no locks, no allocation, no blocking calls.
    unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            let down = wparam.0 as u32 == WM_KEYDOWN || wparam.0 as u32 == WM_SYSKEYDOWN;
            let injected = kb.flags.0 & LLKHF_INJECTED.0 != 0;
            track_modifier(kb.vkCode, down);
            let is_prtsc = kb.vkCode == VK_SNAPSHOT.0 as u32;
            let is_s = kb.vkCode == b'S' as u32;
            if !is_prtsc && !is_s {
                return CallNextHookEx(None, code, wparam, lparam);
            }
            resync_tracked();
            let m = mods();
            let mut swallow = false;
            let mut fired = None;
            if !injected {
                let now = GetTickCount();
                if is_prtsc {
                    if down {
                        HOOK_SAW.store(now, Ordering::Relaxed);
                    }
                    if PRINT_SCREEN.load(Ordering::Relaxed) {
                        // Plain Print Screen (Alt+PrtSc etc. keep their Windows behaviour).
                        if down && m & (M_ALT | M_CTRL | M_SHIFT) == 0 {
                            if new_press(&SWALLOWING_PRTSC, &LAST_PRTSC_DOWN, now) {
                                fired = Some(fire(Hotkey::PrintScreen));
                            }
                            swallow = true;
                        } else if !down && SWALLOWING_PRTSC.swap(false, Ordering::Relaxed) {
                            swallow = true;
                        }
                    }
                } else if WIN_SHIFT_S.load(Ordering::Relaxed) {
                    if down && is_win_shift_s_combo() {
                        HOOK_SAW.store(now, Ordering::Relaxed);
                        if new_press(&SWALLOWING_S, &LAST_S_DOWN, now) {
                            fired = Some(fire(Hotkey::WinShiftS));
                        }
                        suppress_start_menu();
                        swallow = true;
                    } else if !down && SWALLOWING_S.swap(false, Ordering::Relaxed) {
                        // The S release ends the press even if Win was let go first.
                        swallow = true;
                    }
                }
            }
            // Log Print Screen always; S only in a shortcut context (never plain typing).
            if is_prtsc || any_mods() & M_WIN != 0 || swallow {
                record(KeyRecord {
                    source: Source::Hook,
                    prtsc: is_prtsc,
                    down,
                    mods: m,
                    async_mods: async_mods(),
                    tracked_mods: tracked_mods(),
                    injected,
                    swallowed: swallow,
                    fired,
                });
            }
            if swallow {
                return LRESULT(1);
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }

    static LAST_PRTSC_DOWN: AtomicU32 = AtomicU32::new(0);
    static LAST_S_DOWN: AtomicU32 = AtomicU32::new(0);

    const M_SHIFT: u8 = 1;
    const M_CTRL: u8 = 2;
    const M_ALT: u8 = 4;
    const M_WIN: u8 = 8;

    // Modifier state tracked from the key events the hook sees (left/right separately).
    // Windows' GetAsyncKeyState can report a stale modifier (e.g. right after windows
    // appear/disappear), which made Print Screen look like Shift+Print Screen and fall
    // through to the Snipping Tool. A modifier counts as held only if BOTH agree.
    static TRACKED: AtomicU8 = AtomicU8::new(0);

    fn track_modifier(vk: u32, down: bool) {
        let bit: u8 = match vk {
            0xA0 => 1,   // VK_LSHIFT
            0xA1 => 2,   // VK_RSHIFT
            0xA2 => 4,   // VK_LCONTROL
            0xA3 => 8,   // VK_RCONTROL
            0xA4 => 16,  // VK_LMENU (Alt)
            0xA5 => 32,  // VK_RMENU
            0x5B => 64,  // VK_LWIN
            0x5C => 128, // VK_RWIN
            _ => return,
        };
        if down {
            TRACKED.fetch_or(bit, Ordering::Relaxed);
            LAST_MOD_DOWN.store(unsafe { GetTickCount() }, Ordering::Relaxed);
            LAST_MOD_DOWN_BITS.fetch_or(bit, Ordering::Relaxed);
        } else {
            TRACKED.fetch_and(!bit, Ordering::Relaxed);
            LAST_MOD_DOWN_BITS.fetch_and(!bit, Ordering::Relaxed);
        }
    }

    /// When a modifier last went down (for the "fast burst" allowance).
    static LAST_MOD_DOWN: AtomicU32 = AtomicU32::new(0);
    static LAST_MOD_DOWN_BITS: AtomicU8 = AtomicU8::new(0);
    /// How long after a modifier key-down our own tracking may vouch for it.
    const BURST_MS: u32 = 300;

    /// Collapses left/right bits into M_* flags.
    fn collapse(t: u8) -> u8 {
        let mut m = 0;
        if t & 3 != 0 {
            m |= M_SHIFT;
        }
        if t & 12 != 0 {
            m |= M_CTRL;
        }
        if t & 48 != 0 {
            m |= M_ALT;
        }
        if t & 192 != 0 {
            m |= M_WIN;
        }
        m
    }

    /// Left/right modifier bits according to Windows.
    fn async_lr() -> u8 {
        let mut t = 0;
        for (i, vk) in [0xA0u16, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0x5B, 0x5C].into_iter().enumerate() {
            if held(VIRTUAL_KEY(vk)) {
                t |= 1 << i;
            }
        }
        t
    }

    /// Drops tracked modifiers Windows says aren't held, unless they just went down (a
    /// fast burst Windows hasn't caught up with yet). Run periodically so a missed
    /// key-up can never leave a modifier "stuck".
    fn resync_tracked() {
        let recent = unsafe { GetTickCount() }.wrapping_sub(LAST_MOD_DOWN.load(Ordering::Relaxed)) <= BURST_MS;
        let keep = async_lr() | if recent { LAST_MOD_DOWN_BITS.load(Ordering::Relaxed) } else { 0 };
        TRACKED.fetch_and(keep, Ordering::Relaxed);
    }

    fn tracked_mods() -> u8 {
        let t = TRACKED.load(Ordering::Relaxed);
        let mut m = 0;
        if t & 3 != 0 {
            m |= M_SHIFT;
        }
        if t & 12 != 0 {
            m |= M_CTRL;
        }
        if t & 48 != 0 {
            m |= M_ALT;
        }
        if t & 192 != 0 {
            m |= M_WIN;
        }
        m
    }

    fn async_mods() -> u8 {
        let mut m = 0;
        if held(VK_SHIFT) {
            m |= M_SHIFT;
        }
        if held(VK_CONTROL) {
            m |= M_CTRL;
        }
        if held(VK_MENU) {
            m |= M_ALT;
        }
        if held(VK_LWIN) || held(VK_RWIN) {
            m |= M_WIN;
        }
        m
    }

    /// Modifiers held according to both our own tracking and Windows. Used to *exclude*
    /// combinations (e.g. Shift+Print Screen), so a stale reading can't block a shortcut.
    fn mods() -> u8 {
        tracked_mods() & async_mods()
    }

    /// Modifiers held according to either source. Used where a modifier is *required*:
    /// keyboards with a dedicated snip key (e.g. Microsoft Designer Compact) send
    /// Win, Shift and S in one burst, and Windows' own state can lag behind it, while the
    /// hook has already seen the Win and Shift key-downs.
    fn any_mods() -> u8 {
        // Our tracking may only *add* a modifier during a fast burst (it went down within
        // BURST_MS). Otherwise Windows decides — so a stale tracked modifier (missed
        // key-up) can never turn a plain "S" into Win+Shift+S.
        let recent = unsafe { GetTickCount() }.wrapping_sub(LAST_MOD_DOWN.load(Ordering::Relaxed)) <= BURST_MS;
        let burst = if recent { collapse(LAST_MOD_DOWN_BITS.load(Ordering::Relaxed) & TRACKED.load(Ordering::Relaxed)) } else { 0 };
        async_mods() | burst
    }

    /// Win+Shift+S: Win and Shift held (Windows, or a just-pressed burst), Ctrl/Alt not held.
    fn is_win_shift_s_combo() -> bool {
        let need = any_mods();
        need & M_WIN != 0 && need & M_SHIFT != 0 && mods() & (M_CTRL | M_ALT) == 0
    }

    // ── Diagnostics: the hook and the raw-input watcher queue small records (never
    //    blocking); a background thread writes them and watches for the Snipping Tool.

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Source {
        Hook,
        Raw,
    }

    #[derive(Clone, Copy)]
    struct KeyRecord {
        source: Source,
        prtsc: bool,
        down: bool,
        mods: u8,
        async_mods: u8,
        tracked_mods: u8,
        injected: bool,
        swallowed: bool,
        /// `Some(true)` = handed to Snippy; `Some(false)` = queue full; `None` = not fired.
        fired: Option<bool>,
    }

    static RECORDS: OnceLock<SyncSender<KeyRecord>> = OnceLock::new();

    fn record(r: KeyRecord) {
        if let Some(q) = RECORDS.get() {
            let _ = q.try_send(r);
        }
    }

    fn mods_text(m: u8) -> String {
        let mut v = Vec::new();
        for (bit, name) in [(M_WIN, "Win"), (M_CTRL, "Ctrl"), (M_ALT, "Alt"), (M_SHIFT, "Shift")] {
            if m & bit != 0 {
                v.push(name);
            }
        }
        if v.is_empty() { "none".into() } else { v.join("+") }
    }

    /// A watcher is running until this tick (0 = none). New presses extend it instead of
    /// starting another one.
    static WATCH_UNTIL: AtomicU32 = AtomicU32::new(0);
    const WATCH_MS: u32 = 4000;

    /// After a shortcut press, watches ~2.5 s for Windows' own capture UI and closes it
    /// (if enabled and Snippy handled the press):
    /// * `ScreenClippingHost.exe` — the built-in capture overlay Windows opens for
    ///   Win+Shift+S even when the key is swallowed. It holds no user data, so whenever it
    ///   shows a window during the watch it is closed. (No before/after comparison: it's
    ///   often resident and shows its overlay at the same instant as the press.)
    /// * `SnippingTool.exe` — only closed if it *started after* the press, so an open
    ///   Snipping Tool with unsaved work is never touched.
    fn watch_for_snipping_tool(key: &'static str, handled: bool) {
        use crate::diag::snipping_tool as st;
        let now = unsafe { GetTickCount() };
        let already = WATCH_UNTIL.swap(now.wrapping_add(WATCH_MS), Ordering::Relaxed);
        if already != 0 && already.wrapping_sub(now) as i32 > 0 {
            return; // a watcher is running; it now watches longer
        }
        let before: Vec<u32> = st::processes().into_iter().filter(|(_, n)| n == "snippingtool.exe").map(|(p, _)| p).collect();
        std::thread::spawn(move || {
            let close = handled && CLOSE_SNIPPING_TOOL.load(Ordering::Relaxed);
            let start = std::time::Instant::now();
            let initial = st::processes();
            let initial_vis = st::visible_windows_of(&initial.iter().map(|(p, _)| *p).collect::<Vec<_>>()).len();
            crate::diag::log(&format!(
                "snipping check after {key}: running [{}], {initial_vis} visible window(s)",
                initial.iter().map(|(p, n)| format!("{n}:{p}")).collect::<Vec<_>>().join(", ")
            ));
            // Every window that shows up during the watch is logged (program and window
            // class, no titles), to identify whatever Windows opens; plus, right away, the
            // big always-on-top windows already on screen (an overlay may appear at the
            // same instant as the press).
            let mut names = st::process_names();
            let mut seen: std::collections::HashSet<isize> = std::collections::HashSet::new();
            for w in st::visible_windows() {
                seen.insert(w.hwnd);
                let (ww, wh) = (w.rect[2] - w.rect[0], w.rect[3] - w.rect[1]);
                if w.topmost && ww >= 600 && wh >= 400 {
                    crate::diag::log(&format!("snipping check: big topmost window already up: {}", st::describe(&w, &names)));
                }
            }
            let mut acted = false;
            loop {
                let procs = st::processes();
                let ms = start.elapsed().as_millis();
                for w in st::visible_windows() {
                    if seen.insert(w.hwnd) {
                        if !names.contains_key(&w.pid) {
                            names = st::process_names();
                        }
                        crate::diag::log(&format!("snipping check: new window ~{ms} ms after {key}: {}", st::describe(&w, &names)));
                    }
                }
                // Windows' capture overlay host.
                let host: Vec<u32> = procs.iter().filter(|(_, n)| n == "screenclippinghost.exe").map(|(p, _)| *p).collect();
                if !host.is_empty() && !st::visible_windows_of(&host).is_empty() {
                    let outcome = if close {
                        let n = host.iter().filter(|p| st::close_politely(**p)).count();
                        if n > 0 { "closed it" } else { "couldn't close it" }
                    } else if handled {
                        "left it (auto-close is off)"
                    } else {
                        "left it (key went to Windows)"
                    };
                    crate::diag::log(&format!("snipping check: ScreenClippingHost.exe overlay VISIBLE ~{ms} ms after {key} -> {outcome}"));
                    acted = true;
                    if !close {
                        break;
                    }
                }
                // The Snipping Tool app: only if it started after the press.
                for (pid, name) in procs.iter().filter(|(p, n)| n == "snippingtool.exe" && !before.contains(p)) {
                    let outcome = if close {
                        if st::close_politely(*pid) { "closed it" } else { "couldn't close it" }
                    } else {
                        "left it"
                    };
                    crate::diag::log(&format!("snipping check: {name} STARTED ~{ms} ms after {key} -> {outcome}"));
                    acted = true;
                }
                let t = unsafe { GetTickCount() };
                if (WATCH_UNTIL.load(Ordering::Relaxed).wrapping_sub(t) as i32) <= 0 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(80));
            }
            WATCH_UNTIL.store(0, Ordering::Relaxed);
            if !acted {
                crate::diag::log("snipping check: nothing appeared");
            }
        });
    }

    /// Starts the thread that logs key records and checks whether the Windows Snipping
    /// Tool shows up after one of our shortcuts.
    pub fn start_diagnostics() {
        let (tx, rx) = mpsc::sync_channel::<KeyRecord>(64);
        if RECORDS.set(tx).is_err() {
            return;
        }
        std::thread::Builder::new()
            .name("snippy-key-diag".into())
            .spawn(move || {
                for r in rx {
                    let key = if r.prtsc { "Print Screen" } else { "S" };
                    let line = match r.source {
                        Source::Hook => format!(
                            "key: hook  {key} {}  mods={}{}{}  -> {}{}",
                            if r.down { "down" } else { "up" },
                            mods_text(r.mods),
                            if r.async_mods != r.tracked_mods {
                                format!(" (Windows says {}, keys say {})", mods_text(r.async_mods), mods_text(r.tracked_mods))
                            } else {
                                String::new()
                            },
                            if r.injected { " (injected)" } else { "" },
                            if r.swallowed { "swallowed" } else { "PASSED THROUGH to Windows" },
                            match r.fired {
                                Some(true) => ", sent to Snippy",
                                Some(false) => ", NOT sent (queue full)",
                                None => "",
                            }
                        ),
                        Source::Raw => format!("key: raw   {key} down  mods={}", mods_text(r.mods)),
                    };
                    crate::diag::log(&line);
                    // After a shortcut press: does the Windows Snipping Tool pop up anyway?
                    // (It can, through paths a keyboard hook can't block: another hook
                    // that runs before ours, or keyboard software launching it directly.)
                    if r.down && r.source == Source::Hook && (r.swallowed || r.prtsc || r.mods & M_WIN != 0) {
                        watch_for_snipping_tool(key, r.swallowed);
                    }
                }
            })
            .ok();
    }

    fn module() -> Option<HINSTANCE> {
        let m = MODULE.load(Ordering::Relaxed);
        (m != 0).then_some(HINSTANCE(m as *mut _))
    }

    /// Installs a fresh hook *before* removing the old one, so no key slips through in
    /// between (the newest hook runs first and swallows ours).
    unsafe fn reinstall() -> bool {
        match SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook), module(), 0) {
            Ok(fresh) => {
                let old = CURRENT.swap(fresh.0 as isize, Ordering::Relaxed);
                if old != 0 {
                    let _ = UnhookWindowsHookEx(HHOOK(old as *mut _));
                }
                true
            }
            Err(e) => {
                crate::diag::log(&format!("keyboard hook: install failed: {e}"));
                false
            }
        }
    }

    /// Is `vk` (going down now) one of the shortcuts we're supposed to catch?
    fn is_our_shortcut(vk: u16) -> bool {
        let m = mods();
        (vk == VK_SNAPSHOT.0 && PRINT_SCREEN.load(Ordering::Relaxed) && m & (M_ALT | M_CTRL | M_SHIFT) == 0)
            || (vk == b'S' as u16 && WIN_SHIFT_S.load(Ordering::Relaxed) && is_win_shift_s_combo())
    }

    /// Raw input watcher: sees every key regardless of hooks. If one of our shortcuts went
    /// by and the hook didn't see it, Windows dropped the hook: put it back immediately.
    unsafe extern "system" fn watcher_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if msg == WM_INPUT {
            let mut raw = RAWINPUT::default();
            let mut size = std::mem::size_of::<RAWINPUT>() as u32;
            let got = GetRawInputData(
                HRAWINPUT(lparam.0 as *mut _),
                RID_INPUT,
                Some(&mut raw as *mut _ as *mut _),
                &mut size,
                std::mem::size_of::<RAWINPUTHEADER>() as u32,
            );
            if got != u32::MAX && raw.header.dwType == RIM_TYPEKEYBOARD.0 {
                let kb = raw.data.keyboard;
                let key_down = (kb.Flags as u32 & RI_KEY_BREAK) == 0;
                let win = any_mods() & M_WIN != 0;
                if key_down && (kb.VKey == VK_SNAPSHOT.0 || (kb.VKey == b'S' as u16 && win)) {
                    record(KeyRecord {
                        source: Source::Raw,
                        prtsc: kb.VKey == VK_SNAPSHOT.0,
                        down: true,
                        mods: mods(),
                        async_mods: async_mods(),
                        tracked_mods: tracked_mods(),
                        injected: false,
                        swallowed: false,
                        fired: None,
                    });
                }
                if key_down && is_our_shortcut(kb.VKey) {
                    let since = GetTickCount().wrapping_sub(HOOK_SAW.load(Ordering::Relaxed));
                    if since > MISS_WINDOW_MS {
                        let name = if kb.VKey == VK_SNAPSHOT.0 { "Print Screen" } else { "Win+Shift+S" };
                        let ok = reinstall();
                        crate::diag::log(&format!(
                            "keyboard hook missed {name} (Windows had dropped it); re-installed: {}",
                            if ok { "ok" } else { "FAILED" }
                        ));
                    }
                }
            }
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    /// A hidden message-only window registered for raw keyboard input.
    unsafe fn create_watcher() {
        let class = w!("SnippyHotkeyWatcher");
        let wc = WNDCLASSW { lpfnWndProc: Some(watcher_proc), hInstance: module().unwrap_or_default(), lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc);
        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!(""),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            module(),
            None,
        ) else {
            crate::diag::log("keyboard hook: couldn't create the raw-input watcher window");
            return;
        };
        let dev = RAWINPUTDEVICE { usUsagePage: 0x01, usUsage: 0x06, dwFlags: RIDEV_INPUTSINK, hwndTarget: hwnd };
        if let Err(e) = RegisterRawInputDevices(&[dev], std::mem::size_of::<RAWINPUTDEVICE>() as u32) {
            crate::diag::log(&format!("keyboard hook: raw input registration failed: {e}"));
        }
    }

    pub unsafe fn run() {
        // Answer key events promptly even when the system is busy.
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        if let Ok(m) = GetModuleHandleW(None) {
            MODULE.store(m.0 as isize, Ordering::Relaxed);
        }
        if reinstall() {
            crate::diag::log("keyboard hook: installed");
        }
        create_watcher();
        // A thread timer (no window): WM_TIMER arrives through this thread's message loop.
        SetTimer(None, 0, REINSTALL_MS, None);

        // Low-level hooks are called through this thread's message loop.
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == WM_TIMER && msg.hwnd.0.is_null() {
                reinstall();
                resync_tracked();
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    /// Simulates the hook's handling of one key: `down(t)` returns whether it fires.
    struct Key {
        swallowing: AtomicBool,
        last: AtomicU32,
    }
    impl Key {
        fn new() -> Self {
            Key { swallowing: AtomicBool::new(false), last: AtomicU32::new(0) }
        }
        fn down(&self, t: u32) -> bool {
            new_press(&self.swallowing, &self.last, t)
        }
        fn up(&self) {
            self.swallowing.store(false, Ordering::Relaxed);
        }
    }

    #[test]
    fn fires_once_per_press_not_on_auto_repeat() {
        let k = Key::new();
        assert!(k.down(10_000));
        // held: auto-repeat after ~500 ms, then every ~33 ms
        assert!(!k.down(10_500));
        assert!(!k.down(10_533));
        assert!(!k.down(10_566));
        k.up();
        assert!(k.down(11_200)); // next real press
    }

    #[test]
    fn missed_key_up_cannot_get_stuck() {
        // The v0.7.5 bug: the S release went unseen (Win let go first), so every later
        // press looked like auto-repeat. A pause longer than auto-repeat = a new press.
        let k = Key::new();
        assert!(k.down(20_000));
        // no up() — key-up missed
        assert!(k.down(23_000));
        assert!(k.down(26_800));
        assert!(!k.down(26_833)); // but real auto-repeat still doesn't re-fire
    }
}
