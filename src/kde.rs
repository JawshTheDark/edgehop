//! KDE Plasma integration over D-Bus (Linux client):
//! - which window is under the pointer (a small KWin script calls us back),
//!   so dropped files land in the Dolphin folder / desktop you let go on and
//!   drags are only captured from file managers;
//! - hiding the pointer (KWin's hide-cursor effect) and dimming the screen
//!   (KDE's ScreenBrightness service) while the mouse is on another computer.
use crate::state::lk;
use dbus::blocking::stdintf::org_freedesktop_dbus::Properties;
use dbus::blocking::Connection;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{mpsc, Arc, Mutex, Weak};
use std::time::Duration;

const SERVICE: &str = "org.edgehop.Client";
const SCRIPT_NAME: &str = "edgehop-window-at";
const TIMEOUT: Duration = Duration::from_millis(1500);

const SCRIPT: &str = r#"// edgehop: report the window under the pointer.
(function () {
    var p = workspace.cursorPos;
    var wins = workspace.stackingOrder;
    for (var i = wins.length - 1; i >= 0; i--) {
        var w = wins[i];
        try {
            if (w.minimized || w.hidden || w.dock || w.deleted) continue;
            var g = w.frameGeometry;
            if (p.x >= g.x && p.x < g.x + g.width && p.y >= g.y && p.y < g.y + g.height) {
                callDBus("org.edgehop.Client", "/", "org.edgehop.Client", "WindowAt",
                         String(w.resourceClass), String(w.caption), String(w.pid), w.desktopWindow ? "1" : "0");
                return;
            }
        } catch (e) {}
    }
    callDBus("org.edgehop.Client", "/", "org.edgehop.Client", "WindowAt", "", "", "0", "0");
})();
"#;

const POINTER_SCRIPT_NAME: &str = "edgehop-pointer";

/// Sharing from Plasma on Wayland: KWin is the only one who knows where the
/// pointer is, so it tells us whenever the pointer touches a screen edge.
const POINTER_SCRIPT: &str = r#"// edgehop: report the pointer when it reaches a screen edge.
(function () {
    var last = "";
    function report() {
        var p = workspace.cursorPos;
        var x = Math.floor(p.x), y = Math.floor(p.y);
        var edge = false;
        var outs = workspace.screens;
        for (var i = 0; i < outs.length; i++) {
            var g = outs[i].geometry;
            if (x >= g.x && x < g.x + g.width && y >= g.y && y < g.y + g.height) {
                edge = x <= g.x || y <= g.y || x >= g.x + g.width - 1 || y >= g.y + g.height - 1;
                break;
            }
        }
        var key = edge ? x + "," + y : "";
        if (key === last) return;
        last = key;
        if (edge) callDBus("org.edgehop.Client", "/", "org.edgehop.Client", "Pointer", String(x), String(y));
    }
    workspace.cursorPosChanged.connect(report);
})();
"#;

pub type PointerFn = Box<dyn Fn(i32, i32) + Send + Sync>;
static POINTER: Mutex<Option<PointerFn>> = Mutex::new(None);
/// Where "which window is under the pointer" answers go: the current Kde.
/// The D-Bus service itself is published once per run; a second one (after
/// sharing restarts) would only queue for the name and never be called.
static WINDOW_REPLIES: Mutex<Option<mpsc::Sender<WinInfo>>> = Mutex::new(None);
static SERVE: std::sync::Once = std::sync::Once::new();

#[derive(Debug, Clone)]
pub struct WinInfo {
    pub class: String,
    pub caption: String,
    pub desktop: bool,
}

#[derive(Default)]
struct Away {
    /// The mouse is on another computer.
    is_away: bool,
    /// Requested dim level while away (None = don't dim).
    dim_percent: Option<u8>,
    hid_pointer: bool,
    /// (display object name, brightness before dimming)
    dimmed: Vec<(String, i32)>,
}

struct Inner {
    conn: Mutex<Connection>,
    replies: Mutex<mpsc::Receiver<WinInfo>>,
    script: PathBuf,
    away: Mutex<Away>,
}

pub struct Kde {
    inner: Arc<Inner>,
}

fn kwriteconfig(file: &str, group: &str, key: &str, value: &str) {
    let _ = Command::new("kwriteconfig6")
        .args(["--file", file, "--group", group, "--key", key, value])
        .status();
}

impl Kde {
    /// Connect if we're in a Plasma session.
    pub fn connect() -> Option<Kde> {
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_uppercase();
        if !desktop.contains("KDE") {
            return None;
        }
        let conn = Connection::new_session().map_err(|e| log::warn!("KDE hooks off: no session bus: {e}")).ok()?;

        let (tx, rx) = mpsc::channel();
        *lk(&WINDOW_REPLIES) = Some(tx);
        SERVE.call_once(|| {
            let _ = std::thread::Builder::new().name("kde-dbus".into()).spawn(move || loop {
                // If the session bus drops us (e.g. after a Plasma restart), publish again.
                if let Err(e) = serve() {
                    log::warn!("KDE hooks: can't publish {SERVICE}: {e}; retrying");
                }
                std::thread::sleep(Duration::from_secs(3));
            });
        });

        let script = crate::files::received_root().with_file_name("edgehop-window-at.js");
        if let Some(dir) = script.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        std::fs::write(&script, SCRIPT).ok()?;

        // Dolphin shows the full folder path in its title, so a drop knows where it landed.
        kwriteconfig("dolphinrc", "General", "ShowFullPathInTitlebar", "true");
        // The hide-cursor effect, used only while the mouse is elsewhere: hide fast.
        kwriteconfig("kwinrc", "Effect-hidecursor", "InactivityDuration", "1");
        kwriteconfig("kwinrc", "Effect-hidecursor", "HideOnTyping", "false");

        let inner = Arc::new(Inner {
            conn: Mutex::new(conn),
            replies: Mutex::new(rx),
            script,
            away: Mutex::new(note_path().and_then(|p| std::fs::read_to_string(p).ok()).map(|s| Away::recall(&s)).unwrap_or_default()),
        });
        // Left over from an Edgehop that died while the mouse was away.
        let leftover = {
            let a = lk(&inner.away);
            a.hid_pointer || !a.dimmed.is_empty()
        };
        if leftover {
            log::info!("putting back the screen brightness and pointer from last time");
            inner.back();
        }
        // While away, keep the screen bright whenever media is playing.
        let weak: Weak<Inner> = Arc::downgrade(&inner);
        std::thread::Builder::new()
            .name("kde-media".into())
            .spawn(move || loop {
                std::thread::sleep(Duration::from_secs(2));
                let Some(inner) = weak.upgrade() else { break };
                inner.follow_media();
            })
            .ok()?;
        log::info!("KDE hooks ready (KWin scripting, cursor effect, screen brightness, media-aware dimming)");
        Some(Kde { inner })
    }

    pub fn window_under_pointer(&self) -> Option<WinInfo> {
        self.inner.window_under_pointer()
    }

    pub fn away(&self, hide_pointer: bool, dim_percent: Option<u8>) {
        self.inner.away(hide_pointer, dim_percent)
    }

    pub fn back(&self) {
        self.inner.back()
    }

    /// Have KWin call `f` with the pointer position whenever it reaches a
    /// screen edge (None: stop). Returns whether KWin accepted the script.
    pub fn report_pointer(&self, f: Option<PointerFn>) -> bool {
        let on = f.is_some();
        *lk(&POINTER) = f;
        let conn = self.inner.conn();
        let scripting = conn.with_proxy("org.kde.KWin", "/Scripting", TIMEOUT);
        let _: Result<(bool,), _> = scripting.method_call("org.kde.kwin.Scripting", "unloadScript", (POINTER_SCRIPT_NAME,));
        if !on {
            return true;
        }
        let path = self.inner.script.with_file_name("edgehop-pointer.js");
        if let Err(e) = std::fs::write(&path, POINTER_SCRIPT) {
            log::warn!("can't write the KWin pointer script: {e}");
            return false;
        }
        let loaded: Result<(i32,), _> = scripting.method_call(
            "org.kde.kwin.Scripting",
            "loadScript",
            (path.to_string_lossy().into_owned(), POINTER_SCRIPT_NAME),
        );
        let id = match loaded {
            Ok((id,)) if id >= 0 => id,
            other => {
                log::warn!("KWin loadScript (pointer) failed: {other:?}");
                return false;
            }
        };
        let script = conn.with_proxy("org.kde.KWin", format!("/Scripting/Script{id}"), TIMEOUT);
        match script.method_call::<(), _, _, _>("org.kde.kwin.Script", "run", ()) {
            Ok(()) => true,
            Err(e) => {
                log::warn!("KWin pointer script didn't start: {e}");
                false
            }
        }
    }
}

impl Inner {
    /// The session bus connection, reconnected if it went away.
    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        let mut c = lk(&self.conn);
        let alive = c
            .with_proxy("org.freedesktop.DBus", "/org/freedesktop/DBus", Duration::from_millis(500))
            .method_call::<(), _, _, _>("org.freedesktop.DBus.Peer", "Ping", ())
            .is_ok();
        if !alive {
            if let Ok(fresh) = Connection::new_session() {
                log::warn!("KDE hooks: lost the session bus; reconnected");
                *c = fresh;
            }
        }
        c
    }

    /// Ask KWin which window is under the pointer right now.
    fn window_under_pointer(&self) -> Option<WinInfo> {
        let conn = self.conn();
        let rx = lk(&self.replies);
        while rx.try_recv().is_ok() {}
        let scripting = conn.with_proxy("org.kde.KWin", "/Scripting", TIMEOUT);
        let _: Result<(bool,), _> = scripting.method_call("org.kde.kwin.Scripting", "unloadScript", (SCRIPT_NAME,));
        let path = self.script.to_string_lossy().into_owned();
        let (id,): (i32,) = scripting
            .method_call("org.kde.kwin.Scripting", "loadScript", (path, SCRIPT_NAME))
            .map_err(|e| log::warn!("KWin loadScript failed: {e}"))
            .ok()?;
        let info = if id >= 0 {
            let script = conn.with_proxy("org.kde.KWin", format!("/Scripting/Script{id}"), TIMEOUT);
            let run: Result<(), _> = script.method_call("org.kde.kwin.Script", "run", ());
            if let Err(e) = run {
                log::warn!("KWin script run failed: {e}");
            }
            rx.recv_timeout(Duration::from_millis(1000)).ok()
        } else {
            None
        };
        let _: Result<(bool,), _> = scripting.method_call("org.kde.kwin.Scripting", "unloadScript", (SCRIPT_NAME,));
        info.filter(|w| !w.class.is_empty() || w.desktop)
    }

    /// The mouse went to another computer: hide the pointer, dim the screen
    /// (unless something is playing).
    fn away(&self, hide_pointer: bool, dim_percent: Option<u8>) {
        let conn = self.conn();
        let mut st = lk(&self.away);
        st.is_away = true;
        st.dim_percent = dim_percent;
        if hide_pointer && !st.hid_pointer {
            let fx = conn.with_proxy("org.kde.KWin", "/Effects", TIMEOUT);
            let loaded = fx
                .method_call::<(bool,), _, _, _>("org.kde.kwin.Effects", "isEffectLoaded", ("hidecursor",))
                .map(|(b,)| b)
                .unwrap_or(true);
            if !loaded {
                let r: Result<(bool,), _> = fx.method_call("org.kde.kwin.Effects", "loadEffect", ("hidecursor",));
                log::debug!("hide pointer: loadEffect(hidecursor) -> {r:?}");
                st.hid_pointer = true;
            } else {
                log::debug!("hide pointer: the effect is already on (left as is)");
            }
        }
        if dim_percent.is_some() && st.dimmed.is_empty() {
            if media_playing(&conn) {
                log::debug!("media is playing: not dimming");
            } else {
                dim(&conn, &mut st);
            }
        }
        st.remember();
    }

    /// Called every couple of seconds: undim while media plays, dim again after.
    fn follow_media(&self) {
        let conn = self.conn();
        let mut st = lk(&self.away);
        if !st.is_away || st.dim_percent.is_none() {
            return;
        }
        let playing = media_playing(&conn);
        if playing && !st.dimmed.is_empty() {
            log::info!("media started playing: restoring brightness");
            undim(&conn, &mut st);
        } else if !playing && st.dimmed.is_empty() {
            dim(&conn, &mut st);
        }
        st.remember();
    }

    /// The mouse is back: show the pointer, restore brightness.
    fn back(&self) {
        let conn = self.conn();
        let mut st = lk(&self.away);
        st.is_away = false;
        if st.hid_pointer {
            let fx = conn.with_proxy("org.kde.KWin", "/Effects", TIMEOUT);
            let r: Result<(), _> = fx.method_call("org.kde.kwin.Effects", "unloadEffect", ("hidecursor",));
            log::debug!("show pointer: unloadEffect(hidecursor) -> {r:?}");
            st.hid_pointer = false;
        }
        undim(&conn, &mut st);
        st.remember();
    }
}

/// What "away" changed on this desktop, on disk for as long as it lasts: if
/// Edgehop dies meanwhile, the next one puts it back (and doesn't take the
/// dimmed level for the normal one).
fn note_path() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR").map(|d| PathBuf::from(d).join("edgehop-away"))
}

impl Away {
    fn remember(&self) {
        let Some(path) = note_path() else { return };
        if !self.hid_pointer && self.dimmed.is_empty() {
            let _ = std::fs::remove_file(path);
            return;
        }
        let mut s = String::new();
        if self.hid_pointer {
            s.push_str("pointer\n");
        }
        for (name, level) in &self.dimmed {
            s.push_str(&format!("dimmed {level} {name}\n"));
        }
        let _ = std::fs::write(path, s);
    }

    fn recall(s: &str) -> Away {
        let mut a = Away::default();
        for l in s.lines() {
            if l == "pointer" {
                a.hid_pointer = true;
            } else if let Some((level, name)) = l.strip_prefix("dimmed ").and_then(|r| r.split_once(' ')) {
                if let Ok(level) = level.parse() {
                    a.dimmed.push((name.to_string(), level));
                }
            }
        }
        a
    }
}

impl Drop for Kde {
    fn drop(&mut self) {
        self.inner.back();
    }
}

fn dim(conn: &Connection, st: &mut Away) {
    let Some(pct) = st.dim_percent else { return };
    for name in displays(conn) {
        let d = conn.with_proxy("org.kde.ScreenBrightness", format!("/org/kde/ScreenBrightness/{name}"), TIMEOUT);
        let (Ok(cur), Ok(max)) = (
            d.get::<i32>("org.kde.ScreenBrightness.Display", "Brightness"),
            d.get::<i32>("org.kde.ScreenBrightness.Display", "MaxBrightness"),
        ) else {
            continue;
        };
        let target = (cur as i64 * pct as i64 / 100).max(max as i64 / 50) as i32;
        if target < cur {
            let r: Result<(), _> = d.method_call("org.kde.ScreenBrightness.Display", "SetBrightness", (target, 1u32));
            if r.is_ok() {
                st.dimmed.push((name, cur));
            }
        }
    }
}

fn undim(conn: &Connection, st: &mut Away) {
    for (name, level) in st.dimmed.drain(..) {
        let d = conn.with_proxy("org.kde.ScreenBrightness", format!("/org/kde/ScreenBrightness/{name}"), TIMEOUT);
        let r: Result<(), _> = d.method_call("org.kde.ScreenBrightness.Display", "SetBrightness", (level, 1u32));
        log::debug!("restore brightness of {name} to {level}: {r:?}");
    }
}

/// Is any media player (MPRIS: browsers, Spotify, VLC, ...) playing right now?
fn media_playing(conn: &Connection) -> bool {
    let bus = conn.with_proxy("org.freedesktop.DBus", "/org/freedesktop/DBus", TIMEOUT);
    let Ok((names,)) = bus.method_call::<(Vec<String>,), _, _, _>("org.freedesktop.DBus", "ListNames", ()) else {
        log::debug!("media check: couldn't list D-Bus names");
        return false;
    };
    names.iter().filter(|n| n.starts_with("org.mpris.MediaPlayer2.")).any(|n| {
        conn.with_proxy(n.as_str(), "/org/mpris/MediaPlayer2", Duration::from_millis(500))
            .get::<String>("org.mpris.MediaPlayer2.Player", "PlaybackStatus")
            .map_or(false, |s| s == "Playing")
    })
}

fn displays(conn: &Connection) -> Vec<String> {
    conn.with_proxy("org.kde.ScreenBrightness", "/org/kde/ScreenBrightness", TIMEOUT)
        .get::<Vec<String>>("org.kde.ScreenBrightness", "DisplaysDBusNames")
        .unwrap_or_default()
}

/// Publish org.edgehop.Client so the KWin script can report back.
fn serve() -> Result<(), dbus::Error> {
    let c = Connection::new_session()?;
    c.request_name(SERVICE, false, true, false)?;
    let mut cr = dbus_crossroads::Crossroads::new();
    let iface = cr.register(SERVICE, |b: &mut dbus_crossroads::IfaceBuilder<()>| {
        b.method(
            "WindowAt",
            ("class", "caption", "pid", "desktop"),
            (),
            |_, _, (class, caption, _pid, desktop): (String, String, String, String)| {
                if let Some(tx) = lk(&WINDOW_REPLIES).as_ref() {
                    let _ = tx.send(WinInfo { class, caption, desktop: desktop == "1" });
                }
                Ok(())
            },
        );
        b.method("Pointer", ("x", "y"), (), |_, _, (x, y): (String, String)| {
            if let (Ok(x), Ok(y), Some(f)) = (x.parse::<i32>(), y.parse::<i32>(), lk(&POINTER).as_ref()) {
                f(x, y);
            }
            Ok(())
        });
    });
    cr.insert("/", &[iface], ());
    cr.serve(&c)
}

/// Is this window a place files can be dragged from / dropped onto?
pub fn is_file_manager(w: &WinInfo) -> bool {
    let c = w.class.to_lowercase();
    w.desktop || ["dolphin", "nautilus", "nemo", "thunar", "pcmanfm", "caja", "krusader"].iter().any(|f| c.contains(f))
}

/// The folder a drop onto this window should land in.
pub fn drop_folder(w: &WinInfo) -> Option<PathBuf> {
    let dirs = directories::UserDirs::new()?;
    if w.desktop {
        return dirs.desktop_dir().map(|d| d.to_path_buf());
    }
    if !w.class.to_lowercase().contains("dolphin") {
        return None;
    }
    // "/home/me/Pictures — Dolphin" (full path in title) or "Pictures — Dolphin".
    let title = w.caption.rsplit_once(" — ").or_else(|| w.caption.rsplit_once(" - ")).map_or(&*w.caption, |(t, _)| t);
    let title = title.trim().trim_end_matches(" (Modified)");
    let p = PathBuf::from(title);
    if p.is_absolute() && p.is_dir() {
        return Some(p);
    }
    let home = dirs.home_dir().to_path_buf();
    if title == "Home" {
        return Some(home);
    }
    let guess = home.join(title);
    guess.is_dir().then_some(guess)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_what_to_put_back() {
        let a = Away::recall("pointer\ndimmed 812 display0\nnonsense\n");
        assert!(a.hid_pointer);
        assert_eq!(a.dimmed, vec![("display0".to_string(), 812)]);
    }

    #[test]
    fn dolphin_titles_resolve_to_folders() {
        let tmp = std::env::temp_dir();
        let w = WinInfo { class: "org.kde.dolphin".into(), caption: format!("{} — Dolphin", tmp.display()), desktop: false };
        assert_eq!(drop_folder(&w), Some(tmp));
        let other = WinInfo { class: "firefox".into(), caption: "x".into(), desktop: false };
        assert!(drop_folder(&other).is_none());
        assert!(!is_file_manager(&other));
        assert!(is_file_manager(&WinInfo { class: "plasmashell".into(), caption: String::new(), desktop: true }));
    }
}
