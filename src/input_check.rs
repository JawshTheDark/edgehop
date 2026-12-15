//! Windows: do this computer's keys and mouse really reach our input hooks?
//!
//! Windows has several ways of quietly not calling a low-level hook, and none
//! of them tells us: a program running as administrator is in front (its
//! keyboard input is hidden from normal programs), a system screen is up (a
//! permission prompt, the lock screen), the hook was removed for being slow,
//! or our own window is in front while this process listens to raw input (the
//! window library asks for that by default: see [`stop_raw_input`]).
//!
//! The mouse can keep working while the keyboard doesn't, so "some input
//! arrived lately" proves nothing about the other. Instead of guessing, we
//! ask: press a marked key that types nothing and nudge the mouse by nothing,
//! and see whether each hook saw its own. The hooks swallow them, so no
//! program ever receives them.
use crate::win32::*;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// Marks our own test events (in `dwExtraInfo`).
pub const MARK: usize = 0x4564_6745;
/// A virtual key no keyboard has and no program uses.
const VK_UNASSIGNED: u16 = 0xE8;

static KEYS_SEEN: AtomicU32 = AtomicU32::new(0);
static MOUSE_SEEN: AtomicU32 = AtomicU32::new(0);
/// Tick when the last test ended (0: none yet). Our test events count as
/// input to Windows too; anything newer than this came from the user.
static LAST_TEST: AtomicU32 = AtomicU32::new(0);

/// The hooks report each marked event here.
pub fn saw_key() {
    KEYS_SEEN.fetch_add(1, Relaxed);
}
pub fn saw_mouse() {
    MOUSE_SEEN.fetch_add(1, Relaxed);
}

/// Has the user touched the keyboard or mouse since the last test? Without
/// this, testing would itself keep the computer from ever going to sleep.
pub fn used_since_last_test() -> bool {
    let last = LAST_TEST.load(Relaxed);
    last == 0 || last_input_tick().wrapping_sub(last) as i32 > 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Health {
    pub keys: bool,
    pub mouse: bool,
}

impl Health {
    pub fn ok(self) -> bool {
        self.keys && self.mouse
    }
}

/// Send the marked events and see which hooks get them. `mouse`: whether
/// there is a mouse hook to test (game mode removes it). Not for the hook
/// thread: it waits for that thread to answer.
pub fn test(mouse: bool) -> Health {
    let (k0, m0) = (KEYS_SEEN.load(Relaxed), MOUSE_SEEN.load(Relaxed));
    let key = |flags| INPUT {
        type_: INPUT_KEYBOARD,
        u: INPUT_U { ki: KEYBDINPUT { wVk: VK_UNASSIGNED, wScan: 0, dwFlags: flags, time: 0, dwExtraInfo: MARK } },
    };
    // There and back: if the hook is gone, the pointer still ends where it was.
    let nudge = |dx| INPUT {
        type_: INPUT_MOUSE,
        u: INPUT_U { mi: MOUSEINPUT { dx, dy: 0, mouseData: 0, dwFlags: MOUSEEVENTF_MOVE, time: 0, dwExtraInfo: MARK } },
    };
    let mut events = vec![key(0), key(KEYEVENTF_KEYUP)];
    if mouse {
        events.extend([nudge(1), nudge(-1)]);
    }
    unsafe {
        SendInput(events.len() as u32, events.as_ptr(), std::mem::size_of::<INPUT>() as i32);
    }
    let start = Instant::now();
    let health = loop {
        let h = Health {
            keys: KEYS_SEEN.load(Relaxed) != k0,
            mouse: !mouse || MOUSE_SEEN.load(Relaxed) != m0,
        };
        if h.ok() || start.elapsed() > Duration::from_millis(250) {
            break h;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    LAST_TEST.store(unsafe { GetTickCount() }.max(1), Relaxed);
    health
}

/// What to do about a failed test, worst case last. Each is tried, then the
/// test runs again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Remedy {
    Reinstall,
    TakeFocus,
    GiveUp,
}

/// Work through the remedies until the test passes. `away`: the mouse is on
/// another computer (only then is it worth taking the focus from a window).
/// Returns the last result and what was tried.
pub fn heal(away: bool, mut test: impl FnMut() -> Health, mut apply: impl FnMut(Remedy)) -> (Health, Vec<Remedy>) {
    let mut tried = Vec::new();
    let mut h = test();
    for r in [Remedy::Reinstall, Remedy::TakeFocus] {
        if h.ok() || (r == Remedy::TakeFocus && !away) {
            break;
        }
        apply(r);
        tried.push(r);
        h = test();
    }
    if !h.ok() {
        tried.push(Remedy::GiveUp);
    }
    (h, tried)
}

/// Why typing can't reach another computer right now, for the user.
pub fn explain(front: Option<&str>, system_screen: bool) -> String {
    match front {
        _ if system_screen => {
            "The mouse came back here: Windows is showing a system screen, and hides the keyboard from Edgehop meanwhile".into()
        }
        Some(p) => format!(
            "The mouse came back here: Windows hides the keyboard from Edgehop while {p} is in front (it runs as \
             administrator). Click another window first"
        ),
        None => "The mouse came back here: this computer's keyboard stopped reaching Edgehop".into(),
    }
}

// ---------------------------------------------------------------------------
// Raw input
// ---------------------------------------------------------------------------

#[repr(C)]
struct RAWINPUTDEVICE {
    usage_page: u16,
    usage: u16,
    flags: u32,
    hwnd: HANDLE,
}

#[link(name = "user32")]
extern "system" {
    fn RegisterRawInputDevices(devices: *const RAWINPUTDEVICE, count: u32, size: u32) -> i32;
    fn CreateWindowExW(
        ex: u32,
        class: *const u16,
        title: *const u16,
        style: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        parent: HANDLE,
        menu: HANDLE,
        inst: HANDLE,
        param: *mut std::ffi::c_void,
    ) -> HANDLE;
    fn SetWindowPos(hwnd: HANDLE, after: HANDLE, x: i32, y: i32, w: i32, h: i32, flags: u32) -> i32;
    fn SetLayeredWindowAttributes(hwnd: HANDLE, key: u32, alpha: u8, flags: u32) -> i32;
    fn IsWindow(hwnd: HANDLE) -> i32;
}

/// The window library listens to raw keyboard and mouse input while our
/// window is in front. Windows then stops calling this process's own keyboard
/// hook for as long as it is: with Edgehop's window in front, nothing typed
/// reached the other computer. We don't use that input, so switch it off.
/// Call once the window exists.
pub fn stop_raw_input() {
    const RIDEV_REMOVE: u32 = 1;
    let device = |usage| RAWINPUTDEVICE { usage_page: 1, usage, flags: RIDEV_REMOVE, hwnd: std::ptr::null_mut() };
    let devices = [device(2), device(6)]; // mouse, keyboard
    let ok = unsafe { RegisterRawInputDevices(devices.as_ptr(), 2, std::mem::size_of::<RAWINPUTDEVICE>() as u32) } != 0;
    if ok {
        log::debug!("raw input off: typing reaches other computers with Edgehop's window in front too");
    } else {
        log::warn!("couldn't switch raw input off: {}", std::io::Error::last_os_error());
    }
}

// ---------------------------------------------------------------------------
// Focus: a tiny window of ours to put in front of an administrator's
// ---------------------------------------------------------------------------

static WINDOW: AtomicIsize = AtomicIsize::new(0);
static BEFORE: AtomicIsize = AtomicIsize::new(0);
static TAKEN: AtomicBool = AtomicBool::new(false);

const SWP_SHOWWINDOW: u32 = 0x0040;

/// Put a one-pixel, all but invisible window of ours in front, at the spot
/// where the hidden pointer is parked. On the hook thread (it has the message
/// loop the window needs).
pub fn take_focus(x: i32, y: i32) {
    const WS_POPUP: u32 = 0x8000_0000;
    const EX: u32 = 0x8 | 0x80 | 0x8_0000; // topmost, tool window (not in the taskbar), layered
    unsafe {
        let mut hwnd = WINDOW.load(Relaxed) as HANDLE;
        if hwnd.is_null() || IsWindow(hwnd) == 0 {
            let null = std::ptr::null_mut;
            let (class, title) = (wide("STATIC"), wide("Edgehop keyboard"));
            hwnd = CreateWindowExW(EX, class.as_ptr(), title.as_ptr(), WS_POPUP, x, y, 1, 1, null(), null(), GetModuleHandleW(std::ptr::null()), std::ptr::null_mut());
            if hwnd.is_null() {
                log::warn!("couldn't make a window to take the keyboard: {}", std::io::Error::last_os_error());
                return;
            }
            SetLayeredWindowAttributes(hwnd, 0, 1, 2);
            WINDOW.store(hwnd as isize, Relaxed);
        }
        if !TAKEN.swap(true, Relaxed) {
            BEFORE.store(foreground_root(), Relaxed);
        }
        SetWindowPos(hwnd, -1isize as HANDLE, x, y, 1, 1, SWP_SHOWWINDOW);
        SetForegroundWindow(hwnd);
        if foreground_root() != hwnd as isize {
            // Windows doesn't let just anyone take the foreground; a click does.
            // The pointer is parked right here, over our window.
            SetCursorPos(x, y);
            click();
        }
    }
}

/// The mouse is back: give the window that was in front its focus back,
/// unless the user has already moved on to another.
pub fn give_focus_back() {
    if !TAKEN.swap(false, Relaxed) {
        return;
    }
    let (ours, before) = (WINDOW.load(Relaxed), BEFORE.swap(0, Relaxed));
    unsafe {
        if foreground_root() == ours && before != 0 && IsWindow(before as HANDLE) != 0 {
            SetForegroundWindow(before as HANDLE);
        }
        ShowWindow(ours as HANDLE, SW_HIDE);
    }
}

pub fn focus_taken() -> bool {
    TAKEN.load(Relaxed)
}

fn click() {
    let press = |flags| INPUT {
        type_: INPUT_MOUSE,
        u: INPUT_U { mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    };
    let events = [press(MOUSEEVENTF_LEFTDOWN), press(MOUSEEVENTF_LEFTUP)];
    unsafe {
        SendInput(2, events.as_ptr(), std::mem::size_of::<INPUT>() as i32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: Health = Health { keys: true, mouse: true };
    const NO_KEYS: Health = Health { keys: false, mouse: true };

    /// Run `heal` against a list of test results, in order.
    fn run(away: bool, results: &[Health]) -> (Health, Vec<Remedy>, usize) {
        let mut tests = 0;
        let (h, tried) = heal(
            away,
            || {
                tests += 1;
                results[tests - 1]
            },
            |_| {},
        );
        (h, tried, tests)
    }

    #[test]
    fn healthy_hooks_are_left_alone() {
        assert_eq!(run(true, &[GOOD]), (GOOD, vec![], 1));
    }

    #[test]
    fn a_dead_keyboard_hook_is_noticed_while_the_mouse_still_works() {
        assert_eq!(run(true, &[NO_KEYS, GOOD]), (GOOD, vec![Remedy::Reinstall], 2));
    }

    #[test]
    fn an_administrator_in_front_means_taking_the_focus_then_giving_up() {
        assert_eq!(run(true, &[NO_KEYS, NO_KEYS, GOOD]), (GOOD, vec![Remedy::Reinstall, Remedy::TakeFocus], 3));
        let (h, tried, _) = run(true, &[NO_KEYS; 3]);
        assert!(!h.ok());
        assert_eq!(tried, vec![Remedy::Reinstall, Remedy::TakeFocus, Remedy::GiveUp]);
    }

    #[test]
    fn focus_is_never_taken_while_the_mouse_is_here() {
        let (_, tried, _) = run(false, &[NO_KEYS; 3]);
        assert_eq!(tried, vec![Remedy::Reinstall, Remedy::GiveUp]);
    }

    #[test]
    fn the_message_names_the_program() {
        assert!(explain(Some("Taskmgr.exe"), false).contains("Taskmgr.exe"));
        assert!(explain(None, true).contains("system screen"));
    }

    unsafe extern "system" fn hook(code: i32, w: usize, l: isize) -> isize {
        if code >= 0 && (*(l as *const KBDLLHOOKSTRUCT)).dwExtraInfo == MARK {
            saw_key();
            return 1;
        }
        CallNextHookEx(std::ptr::null_mut(), code, w, l)
    }

    /// The fault behind "typing doesn't reach the other computer": with a
    /// window of the library we use in front, our keyboard hook is never
    /// called until raw input is off. Needs a desktop, and takes the focus
    /// for a second: `cargo test own_window -- --ignored`.
    #[test]
    #[ignore]
    fn keys_reach_the_hook_with_our_own_window_in_front() {
        use winit::application::ApplicationHandler;
        use winit::event_loop::{ActiveEventLoop, EventLoop};
        use winit::platform::{pump_events::EventLoopExtPumpEvents, windows::EventLoopBuilderExtWindows};
        use winit::window::{Window, WindowId};
        #[derive(Default)]
        struct App(Option<Window>);
        impl ApplicationHandler for App {
            fn resumed(&mut self, el: &ActiveEventLoop) {
                let a = Window::default_attributes().with_title("Edgehop input test").with_inner_size(winit::dpi::LogicalSize::new(240, 60));
                self.0 = Some(el.create_window(a).unwrap());
            }
            fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: winit::event::WindowEvent) {}
        }
        std::thread::spawn(|| unsafe {
            SetWindowsHookExW(WH_KEYBOARD_LL, hook, GetModuleHandleW(std::ptr::null()), 0);
            let mut m: MSG = std::mem::zeroed();
            while GetMessageW(&mut m, std::ptr::null_mut(), 0, 0) > 0 {}
        });
        let mut el = EventLoop::builder().with_any_thread(true).build().unwrap();
        let mut app = App::default();
        let mut pump = |ms: u64| {
            let end = Instant::now() + Duration::from_millis(ms);
            while Instant::now() < end {
                el.pump_app_events(Some(Duration::from_millis(5)), &mut app);
            }
        };
        pump(300);
        let hwnd = unsafe { FindWindowW(std::ptr::null(), wide("Edgehop input test").as_ptr()) };
        for _ in 0..10 {
            if foreground_root() == hwnd as isize {
                break;
            }
            tap_keys(&[(0x12, true), (0x12, false)]); // lets a background program come forward
            unsafe { SetForegroundWindow(hwnd) };
            pump(100);
        }
        assert_eq!(foreground_root(), hwnd as isize, "the test window must be in front");
        // The test waits; the window must keep answering meanwhile.
        let mut check = || {
            let t = std::thread::spawn(|| test(false));
            pump(400);
            t.join().unwrap().keys
        };
        assert!(!check(), "the fault: no keys while raw input is on");
        stop_raw_input();
        assert!(check(), "keys arrive once it's off");
    }
}
