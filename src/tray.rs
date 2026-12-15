//! System tray icon: tray-icon on Windows/macOS, StatusNotifierItem (ksni) on Linux.
use crate::state::AppState;
use std::sync::Arc;

#[cfg(any(windows, target_os = "macos"))]
pub struct Tray {
    _icon: tray_icon::TrayIcon,
}

#[cfg(any(windows, target_os = "macos"))]
pub fn create(app: Arc<AppState>) -> Option<Tray> {
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let menu = Menu::new();
    // Fixed ids: the handler below is set once per run, however many tries
    // the icon takes (at sign-in the taskbar may not be there yet).
    let open = MenuItem::with_id("open", "Open Edgehop", true, None);
    let game = MenuItem::with_id("game", "Game mode on/off (Scroll Lock)", true, None);
    let updates = MenuItem::with_id("updates", "Check for updates", true, None);
    let restart = MenuItem::with_id("restart", "Restart Edgehop", true, None);
    let quit = MenuItem::with_id("quit", "Quit Edgehop", true, None);
    menu.append(&open).ok()?;
    menu.append(&game).ok()?;
    menu.append(&PredefinedMenuItem::separator()).ok()?;
    menu.append(&updates).ok()?;
    menu.append(&restart).ok()?;
    menu.append(&quit).ok()?;
    let a = app.clone();
    MenuEvent::set_event_handler(Some(move |e: MenuEvent| match e.id.0.as_str() {
        "open" => crate::platform::show_window(&a),
        "game" => a.toggle_game_mode("the tray menu"),
        "updates" => {
            crate::platform::show_window(&a);
            crate::update::check_now(&a);
        }
        "restart" => {
            a.stop_engine();
            crate::recovery::restart_self("restart requested from the tray");
        }
        "quit" => a.quit(),
        _ => {}
    }));
    let a = app.clone();
    TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
        if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
            crate::platform::show_window(&a);
        }
    }));

    let icon = Icon::from_rgba(crate::icon::rgba(32), 32, 32).ok()?;
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("Edgehop")
        .with_icon(icon)
        .build()
        .map_err(|e| {
            log::debug!("tray icon unavailable: {e}");
            #[cfg(windows)]
            leftovers::clear();
        })
        .ok()?;
    log::info!("tray icon ready");
    Some(Tray { _icon: tray })
}

/// Windows: is the taskbar there to put an icon in?
#[cfg(windows)]
pub fn taskbar_ready() -> bool {
    use crate::win32::{wide, FindWindowW};
    !unsafe { FindWindowW(wide("Shell_TrayWnd").as_ptr(), std::ptr::null()) }.is_null()
}

/// About to exit: take our icon out of the taskbar. Windows would leave it
/// there until the pointer passes over it, so restarting a few times looked
/// like several Edgehops running.
pub fn remove_icon() {
    #[cfg(windows)]
    leftovers::remove_icons();
}

/// The tray library makes a hidden window per icon, and leaves it behind when
/// the icon couldn't be made. Each of those adds an icon of its own, with a
/// dead menu, as soon as the taskbar (re)appears.
#[cfg(windows)]
mod leftovers {
    use crate::win32::{wide, HANDLE};

    #[link(name = "user32")]
    extern "system" {
        fn FindWindowExW(parent: HANDLE, after: HANDLE, class: *const u16, title: *const u16) -> HANDLE;
        fn GetWindowThreadProcessId(hwnd: HANDLE, pid: *mut u32) -> u32;
        fn DestroyWindow(hwnd: HANDLE) -> i32;
    }
    #[link(name = "shell32")]
    #[allow(clashing_extern_declarations)] // update.rs needs more of its fields
    extern "system" {
        fn Shell_NotifyIconW(what: u32, data: *mut IconId) -> i32;
    }

    /// NOTIFYICONDATAW (976 bytes), of which only these fields matter for
    /// removing one.
    #[repr(C)]
    struct IconId {
        size: u32,
        hwnd: HANDLE,
        id: u32,
        rest: [u32; 240],
    }

    fn windows() -> Vec<HANDLE> {
        let class = wide("tray_icon_app");
        let (mut out, mut last) = (Vec::new(), std::ptr::null_mut());
        loop {
            last = unsafe { FindWindowExW(std::ptr::null_mut(), last, class.as_ptr(), std::ptr::null()) };
            if last.is_null() {
                return out;
            }
            let mut pid = 0;
            unsafe { GetWindowThreadProcessId(last, &mut pid) };
            if pid == std::process::id() {
                out.push(last);
            }
        }
    }

    /// Right after a failed try, on the same thread (windows can only be
    /// destroyed by the thread that made them).
    pub fn clear() {
        for w in windows() {
            unsafe { DestroyWindow(w) };
        }
    }

    pub fn remove_icons() {
        const NIM_DELETE: u32 = 2;
        for hwnd in windows() {
            for id in 0..64 {
                let mut icon = IconId { size: 976, hwnd, id, rest: [0; 240] };
                if unsafe { Shell_NotifyIconW(NIM_DELETE, &mut icon) } != 0 {
                    log::debug!("took the tray icon away");
                    crate::state::flush_logs();
                    break;
                }
            }
        }
    }

    #[cfg(test)]
    #[test]
    fn icon_data_is_laid_out_as_windows_expects() {
        assert!(std::mem::size_of::<IconId>() >= 976);
        assert_eq!(std::mem::offset_of!(IconId, hwnd), 8);
        assert_eq!(std::mem::offset_of!(IconId, id), 16);
    }
}

#[cfg(target_os = "linux")]
pub struct Tray;

#[cfg(target_os = "linux")]
struct KTray {
    app: Arc<AppState>,
}

#[cfg(target_os = "linux")]
impl ksni::Tray for KTray {
    fn id(&self) -> String {
        "Edgehop".into()
    }
    fn title(&self) -> String {
        "Edgehop".into()
    }
    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let rgba = crate::icon::rgba(32);
        let argb = rgba.chunks(4).flat_map(|p| [p[3], p[0], p[1], p[2]]).collect();
        vec![ksni::Icon { width: 32, height: 32, data: argb }]
    }
    fn activate(&mut self, _x: i32, _y: i32) {
        crate::platform::show_window(&self.app);
    }
    fn watcher_online(&self) {
        log::info!("tray icon is showing");
        self.app.tray_shown.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    fn watcher_offine(&self) -> bool {
        log::warn!("the desktop's tray went away; closing the window will quit Edgehop until it's back");
        self.app.tray_shown.store(false, std::sync::atomic::Ordering::Relaxed);
        true // keep the service: the tray may come back
    }
    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::*;
        let newer = crate::state::lk(&self.app.update).release.as_ref().map(|r| (r.version.clone(), r.asset.is_some()));
        let update_item: ksni::MenuItem<Self> = match newer {
            Some((v, true)) => StandardItem {
                label: format!("Update to Edgehop {v}"),
                activate: Box::new(|t: &mut Self| {
                    crate::platform::show_window(&t.app);
                    crate::update::install(&t.app);
                }),
                ..Default::default()
            }
            .into(),
            Some((v, false)) => StandardItem {
                label: format!("Edgehop {v} is available…"),
                activate: Box::new(|t: &mut Self| crate::platform::show_window(&t.app)),
                ..Default::default()
            }
            .into(),
            None => StandardItem {
                label: "Check for updates".into(),
                activate: Box::new(|t: &mut Self| {
                    crate::platform::show_window(&t.app);
                    crate::update::check_now(&t.app);
                }),
                ..Default::default()
            }
            .into(),
        };
        vec![
            StandardItem {
                label: "Open Edgehop".into(),
                activate: Box::new(|t: &mut Self| crate::platform::show_window(&t.app)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Game mode on/off (Scroll Lock)".into(),
                activate: Box::new(|t: &mut Self| t.app.toggle_game_mode("the tray menu")),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            update_item,
            StandardItem {
                label: "Restart Edgehop".into(),
                activate: Box::new(|t: &mut Self| {
                    t.app.stop_engine();
                    crate::recovery::restart_self("restart requested from the tray")
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Quit Edgehop".into(),
                activate: Box::new(|t: &mut Self| t.app.quit()),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// Linux: the running tray, to rebuild its menu when something in it changes.
#[cfg(target_os = "linux")]
static HANDLE: std::sync::Mutex<Option<ksni::Handle<KTray>>> = std::sync::Mutex::new(None);

#[cfg(target_os = "linux")]
pub fn create(app: Arc<AppState>) -> Option<Tray> {
    // On a thread of our own: the library's gives up for good the first time
    // the desktop's message bus goes away (or is slow at sign-in).
    let made = std::thread::Builder::new().name("tray".into()).spawn(move || loop {
        let service = ksni::TrayService::new(KTray { app: app.clone() });
        *crate::state::lk(&HANDLE) = Some(service.handle());
        if let Some(Err(e)) = crate::recovery::guard("tray icon", || service.run()) {
            log::warn!("tray icon: {e}; trying again");
        }
        *crate::state::lk(&HANDLE) = None;
        app.tray_shown.store(false, std::sync::atomic::Ordering::Relaxed);
        std::thread::sleep(std::time::Duration::from_secs(3));
    });
    made.ok().map(|_| Tray)
}

/// The menu shows something new (an update): rebuild it. Linux only; the
/// other systems' menus don't change.
pub fn refresh() {
    #[cfg(target_os = "linux")]
    if let Some(h) = crate::state::lk(&HANDLE).as_ref() {
        h.update(|_| {});
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub struct Tray;

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub fn create(_app: Arc<AppState>) -> Option<Tray> {
    None
}
