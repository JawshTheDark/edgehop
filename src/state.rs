//! State shared between the GUI, tray and the network/input engine.
use crate::config::{Config, Role};
use crate::net::Discovered;
use crate::{client, server};
use std::collections::VecDeque;
use std::sync::mpsc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};

pub fn lk<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct PairRequest {
    pub id: u64,
    pub name: String,
    pub key: String,
    pub code: String,
    pub addr: String,
    pub reply: mpsc::Sender<bool>,
}

#[derive(Clone, Debug)]
pub struct ConnectedInfo {
    pub name: String,
    pub addr: String,
    pub os: String,
    pub width: i32,
    pub height: i32,
}

pub enum Engine {
    Server(server::ServerEngine),
    Client(client::ClientEngine),
}

impl Engine {
    fn stop(self) {
        match self {
            Engine::Server(s) => s.stop(),
            Engine::Client(c) => c.stop(),
        }
    }
}

/// A file transfer in progress (shown in the header).
pub struct TransferStatus {
    pub label: String,
    pub total: u64,
    pub done: Arc<std::sync::atomic::AtomicU64>,
    pub started: std::time::Instant,
}

pub struct AppState {
    pub config: Mutex<Config>,
    pub status: Mutex<String>,
    pub connected_ok: Mutex<bool>,
    /// The latest problem the user was told about, and when.
    pub alert: Mutex<Option<(String, std::time::Instant)>>,
    pub active_screen: Mutex<String>,
    pub connected: Mutex<Vec<ConnectedInfo>>,
    pub pending: Mutex<Vec<PairRequest>>,
    pub discovered: Mutex<Vec<Discovered>>,
    pub pairing_code: Mutex<Option<String>>,
    /// Client: the computer asking to be trusted (shown with the code).
    pub pair_with: Mutex<Option<String>>,
    /// Client: the user's answer to "pair with this computer?".
    pub pair_answer: Mutex<Option<bool>>,
    pub key_mismatch: Mutex<Option<String>>,
    pub logs: Mutex<VecDeque<LogLine>>,
    pub ctx: Mutex<Option<eframe::egui::Context>>,
    pub engine: Mutex<Option<Engine>>,
    /// Counts starts and stops, so a retry knows if it's been overtaken.
    starts: std::sync::atomic::AtomicU64,
    pub transfer: Mutex<Option<TransferStatus>>,
    /// Logs sent by other computers for a diagnostics report.
    pub remote_logs: Mutex<std::collections::HashMap<String, String>>,
    /// The window is open (on Linux it closes into the tray and opens anew).
    pub window_open: AtomicBool,
    /// The tray icon is showing (Linux: a tray host is running).
    pub tray_shown: AtomicBool,
    /// Game mode is on, and why (sharing computer).
    pub game_mode: Mutex<Option<String>>,
    /// Linux: the tray asked for the window while it was closed.
    open_request: (Mutex<bool>, Condvar),
    /// The newest release, and checking for / installing it.
    pub update: Mutex<crate::update::UpdateState>,
}

impl AppState {
    pub fn new(cfg: Config) -> Arc<AppState> {
        Arc::new(AppState {
            config: Mutex::new(cfg),
            status: Mutex::new("Stopped".into()),
            connected_ok: Mutex::new(false),
            alert: Mutex::new(None),
            active_screen: Mutex::new(String::new()),
            connected: Mutex::new(Vec::new()),
            pending: Mutex::new(Vec::new()),
            discovered: Mutex::new(Vec::new()),
            pairing_code: Mutex::new(None),
            pair_with: Mutex::new(None),
            pair_answer: Mutex::new(None),
            key_mismatch: Mutex::new(None),
            logs: Mutex::new(VecDeque::new()),
            ctx: Mutex::new(None),
            engine: Mutex::new(None),
            starts: Default::default(),
            transfer: Mutex::new(None),
            remote_logs: Mutex::new(std::collections::HashMap::new()),
            window_open: AtomicBool::new(false),
            tray_shown: AtomicBool::new(false),
            game_mode: Mutex::new(None),
            update: Mutex::new(Default::default()),
            open_request: (Mutex::new(false), Condvar::new()),
        })
    }

    /// Game mode on or off by hand (sharing computer).
    pub fn set_game_mode(&self, on: bool, why: &str) {
        if let Some(Engine::Server(s)) = lk(&self.engine).as_ref() {
            s.set_game_mode(on, why);
        }
    }

    pub fn toggle_game_mode(&self, why: &str) {
        if let Some(Engine::Server(s)) = lk(&self.engine).as_ref() {
            s.toggle_game_mode(why);
        }
    }

    /// Ask for the window (it's closed: the main thread opens it).
    pub fn request_window(&self) {
        let (flag, cv) = &self.open_request;
        *lk(flag) = true;
        cv.notify_all();
    }

    /// The window is up: requests made while it was opening are answered.
    pub fn window_opened(&self) {
        *lk(&self.open_request.0) = false;
    }

    /// Block until something asks for the window.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn wait_for_window_request(&self) {
        let (flag, cv) = &self.open_request;
        let mut g = lk(flag);
        while !*g {
            g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        *g = false;
    }

    /// Has the window been asked for, and not opened yet?
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn window_wanted(&self) -> bool {
        *lk(&self.open_request.0)
    }

    pub fn tray_is_shown(&self) -> bool {
        self.tray_shown.load(Ordering::Relaxed)
    }

    pub fn repaint(&self) {
        if let Some(ctx) = lk(&self.ctx).as_ref() {
            ctx.request_repaint();
        }
    }

    pub fn set_status(&self, s: impl Into<String>, ok: bool) {
        let s = s.into();
        let changed = *lk(&self.status) != s;
        if changed {
            log::info!("status: {s}");
        }
        *lk(&self.status) = s;
        *lk(&self.connected_ok) = ok;
        self.repaint();
    }

    /// Something the user has to know about now: in the window, and as a
    /// notification for when the window isn't open. The connection is fine.
    pub fn problem(&self, text: &str) {
        self.set_status(text, true);
        *lk(&self.alert) = Some((text.to_string(), std::time::Instant::now()));
        crate::update::notify("Edgehop", text);
    }

    pub fn cfg(&self) -> Config {
        lk(&self.config).clone()
    }

    pub fn update_config(&self, f: impl FnOnce(&mut Config)) {
        let snapshot = {
            let mut c = lk(&self.config);
            f(&mut c);
            // Saved before the lock is let go, so two changes at once can't
            // land on disk in the wrong order.
            c.save();
            c.clone()
        };
        if let Some(Engine::Server(s)) = lk(&self.engine).as_ref() {
            s.apply_config(&snapshot);
        }
        self.repaint();
    }

    pub fn start_engine(self: &Arc<Self>) {
        self.stop_engine();
        let role = lk(&self.config).role;
        let engine = match role {
            Role::Server => match server::ServerEngine::start(self.clone()) {
                Ok(e) => Engine::Server(e),
                Err(e) => {
                    log::error!("{e}");
                    self.set_status(e.clone(), false);
                    // Not for good: the other program may go away. Told once.
                    if lk(&self.alert).as_ref().map(|a| &a.0) != Some(&e) {
                        *lk(&self.alert) = Some((e.clone(), std::time::Instant::now()));
                        crate::update::notify("Edgehop isn't sharing", &e);
                    }
                    let app = self.clone();
                    let this = self.starts.load(Ordering::Relaxed);
                    let _ = std::thread::Builder::new().name("retry".into()).spawn(move || {
                        std::thread::sleep(std::time::Duration::from_secs(5));
                        // Unless it was started or stopped by hand meanwhile.
                        if app.starts.load(Ordering::Relaxed) == this && !app.is_running() {
                            app.start_engine();
                        }
                    });
                    return;
                }
            },
            Role::Client => Engine::Client(client::ClientEngine::start(self.clone())),
        };
        if role == Role::Server {
            *lk(&self.alert) = None; // whatever was wrong, it works now
        }
        *lk(&self.engine) = Some(engine);
    }

    pub fn stop_engine(&self) {
        self.starts.fetch_add(1, Ordering::Relaxed);
        let e = lk(&self.engine).take();
        if let Some(e) = e {
            e.stop();
        }
        lk(&self.connected).clear();
        for p in lk(&self.pending).drain(..) {
            let _ = p.reply.send(false);
        }
        *lk(&self.pairing_code) = None;
        *lk(&self.pair_with) = None;
        *lk(&self.pair_answer) = None;
        // A new engine starts with game mode off.
        *lk(&self.game_mode) = None;
        *lk(&self.active_screen) = String::new();
        self.set_status("Stopped", false);
    }

    /// Start showing a transfer; returns the byte counter to advance.
    pub fn begin_transfer(&self, label: String, total: u64) -> Arc<std::sync::atomic::AtomicU64> {
        let done = Arc::new(std::sync::atomic::AtomicU64::new(0));
        log::info!("{label} ({})", crate::files::human(total));
        *lk(&self.transfer) =
            Some(TransferStatus { label, total, done: done.clone(), started: std::time::Instant::now() });
        self.repaint();
        done
    }

    pub fn end_transfer(&self) {
        if let Some(t) = lk(&self.transfer).take() {
            let secs = t.started.elapsed().as_secs_f64().max(0.001);
            let bytes = t.done.load(std::sync::atomic::Ordering::Relaxed);
            log::info!(
                "transfer finished: {} in {:.1} s ({}/s)",
                crate::files::human(bytes),
                secs,
                crate::files::human((bytes as f64 / secs) as u64)
            );
        }
        self.repaint();
    }

    /// Change the log level here (and, as the server, on every connected computer).
    pub fn set_log_level_everywhere(&self, level: &str) {
        // For this run only, and an hour at most (see set_log_level).
        set_log_level(level);
        if let Some(Engine::Server(s)) = lk(&self.engine).as_ref() {
            s.broadcast(crate::proto::ToClient::SetLogLevel { level: level.to_string() });
        }
    }

    /// Ask connected computers for their logs; false if this isn't the server.
    pub fn request_remote_logs(&self) -> bool {
        match lk(&self.engine).as_ref() {
            Some(Engine::Server(s)) => {
                s.broadcast(crate::proto::ToClient::GetLogs);
                true
            }
            _ => false,
        }
    }

    pub fn is_running(&self) -> bool {
        lk(&self.engine).is_some()
    }

    /// Bring the main window forward (e.g. for a pairing request).
    pub fn attention(&self) {
        crate::platform::show_window(self);
    }

    pub fn quit(&self) -> ! {
        log::info!("quitting");
        // Whatever gets stuck below, "quit" means quit.
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(5));
            crate::platform::exit_now(0);
        });
        self.stop_engine();
        // A cursor hidden while the mouse was away must not stay hidden.
        crate::platform::restore_cursor();
        flush_logs();
        crate::platform::exit_now(0);
    }
}

// ---------------------------------------------------------------------------
// Logging into a ring buffer shown in the GUI.
// ---------------------------------------------------------------------------

static SINK: OnceLock<Arc<AppState>> = OnceLock::new();
const ROTATE_AT: u64 = 8 * 1024 * 1024;
/// Older files kept: edgehop.1.log (the latest) to edgehop.4.log.
const KEEP_FILES: u32 = 4;
/// Detailed logging is for reproducing a problem: it ends by itself.
const DETAIL_FOR: std::time::Duration = std::time::Duration::from_secs(3600);
const KEEP_IN_MEMORY: usize = 3000;

/// One line in the in-app activity log.
#[derive(Clone, Debug)]
pub struct LogLine {
    pub level: log::Level,
    pub text: String,
}

/// edgehop.log next to the received-files cache; older ones are edgehop.1.log and so on.
pub fn log_path() -> std::path::PathBuf {
    crate::files::received_root().with_file_name("edgehop.log")
}

pub fn previous_log_path() -> std::path::PathBuf {
    older_log(1)
}

fn older_log(n: u32) -> std::path::PathBuf {
    log_path().with_file_name(format!("edgehop.{n}.log"))
}

fn rotate() {
    let _ = std::fs::remove_file(older_log(KEEP_FILES));
    for n in (1..KEEP_FILES).rev() {
        let _ = std::fs::rename(older_log(n), older_log(n + 1));
    }
    let _ = std::fs::rename(log_path(), older_log(1));
}

/// Before 0.6.3, detailed logs held every key typed, passwords included.
/// Delete what those versions left, once.
fn drop_old_logs() {
    let done = log_path().with_file_name("logs-without-typing");
    if done.exists() {
        return;
    }
    for p in std::iter::once(log_path()).chain((1..=KEEP_FILES).map(older_log)) {
        let _ = std::fs::remove_file(p);
    }
    let _ = std::fs::write(done, "Edgehop's logs from before 0.6.3 were deleted: they could hold what was typed.\n");
}

/// "error" | "warn" | "info" | "debug" | "trace" -> filter.
pub fn parse_level(name: &str) -> Option<log::LevelFilter> {
    match name.trim().to_ascii_lowercase().as_str() {
        "error" => Some(log::LevelFilter::Error),
        "warn" | "warning" => Some(log::LevelFilter::Warn),
        "info" => Some(log::LevelFilter::Info),
        "debug" => Some(log::LevelFilter::Debug),
        "trace" => Some(log::LevelFilter::Trace),
        _ => None,
    }
}

/// Change how much is logged, right away.
pub fn set_log_level(name: &str) {
    if let Some(l) = parse_level(name) {
        if log::max_level() != l {
            log::set_max_level(l);
            log::info!("log level is now {}", l.to_string().to_lowercase());
            static CHANGE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let this = CHANGE.fetch_add(1, Ordering::Relaxed) + 1;
            if l > log::LevelFilter::Info {
                let _ = std::thread::Builder::new().name("log-detail".into()).spawn(move || {
                    std::thread::sleep(DETAIL_FOR);
                    if CHANGE.load(Ordering::Relaxed) == this {
                        log::info!("detailed logging has been on for an hour: switching it off");
                        match SINK.get() {
                            Some(app) => app.set_log_level_everywhere("info"),
                            None => set_log_level("info"),
                        }
                    }
                });
            }
        }
    }
}

pub fn log_level_name() -> String {
    log::max_level().to_string().to_lowercase()
}

struct Logger;

enum LogMsg {
    Line(log::Level, String),
    /// Reply once everything sent before this is written.
    Flush(std::sync::mpsc::Sender<()>),
}

/// Lines go to a writer thread: logging never waits on the disk or the
/// window. That matters most inside the input hooks, where Windows stops
/// waiting after a moment and lets the key through to this computer too.
static LOG_TX: OnceLock<std::sync::mpsc::Sender<LogMsg>> = OnceLock::new();

impl log::Log for Logger {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::max_level() && m.target().starts_with("edgehop")
    }
    fn log(&self, r: &log::Record) {
        if !self.enabled(r.metadata()) {
            return;
        }
        let (h, m, sec, ms) = crate::platform::local_clock();
        let thread = std::thread::current();
        let module = r.target().strip_prefix("edgehop::").unwrap_or(r.target());
        let line = format!(
            "{h:02}:{m:02}:{sec:02}.{ms:03} {:5} [{}] {module}: {}",
            r.level(),
            thread.name().unwrap_or("-"),
            r.args()
        );
        match LOG_TX.get() {
            Some(tx) => {
                let _ = tx.send(LogMsg::Line(r.level(), line));
            }
            None => print_err(&line),
        }
    }
    fn flush(&self) {
        flush_logs();
    }
}

/// Write a line to stderr, ignoring failure. (`eprintln!` panics when the
/// write fails, which is what happens to a program Task Scheduler starts.)
pub fn print_err(line: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

/// Copy log lines to stderr only where someone reads it: a terminal, or the
/// systemd journal. Elsewhere it may be a pipe nobody empties, which would
/// eventually block.
/// Why the log file couldn't be opened, if it couldn't.
static LOG_OPEN_ERROR: Mutex<Option<String>> = Mutex::new(None);

pub fn log_open_error() -> Option<String> {
    lk(&LOG_OPEN_ERROR).clone()
}

fn echo_to_stderr() -> bool {
    use std::io::IsTerminal;
    std::io::stderr().is_terminal() || std::env::var_os("INVOCATION_ID").is_some()
}

/// Wait (briefly) until every line logged so far is on disk. Call before exiting.
pub fn flush_logs() {
    if let Some(tx) = LOG_TX.get() {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        if tx.send(LogMsg::Flush(done_tx)).is_ok() {
            let _ = done_rx.recv_timeout(std::time::Duration::from_secs(1));
        }
    }
}

/// The writer thread: file (with rotation), stderr and the in-app activity
/// log, a batch at a time.
fn write_logs(rx: std::sync::mpsc::Receiver<LogMsg>, file: Option<std::fs::File>, mut size: u64) {
    use std::io::Write;
    let mut out = file.map(std::io::BufWriter::new);
    let mut day = String::new();
    while let Ok(first) = rx.recv() {
        let mut batch = vec![first];
        while batch.len() < 512 {
            match rx.try_recv() {
                Ok(m) => batch.push(m),
                Err(_) => break,
            }
        }
        let mut lines = Vec::with_capacity(batch.len());
        let mut waiting = Vec::new();
        for m in batch {
            match m {
                LogMsg::Line(level, text) => lines.push(LogLine { level, text }),
                LogMsg::Flush(done) => waiting.push(done),
            }
        }
        if out.is_none() {
            // The file couldn't be opened (or reopened after rotating): try again.
            out = std::fs::OpenOptions::new().create(true).append(true).open(log_path()).ok().map(std::io::BufWriter::new);
        }
        let echo = echo_to_stderr();
        let today = crate::platform::local_datetime()[..10].to_string();
        if today != day && !lines.is_empty() {
            if let (Some(w), false) = (out.as_mut(), day.is_empty()) {
                let _ = writeln!(w, "---- {today} ----"); // the lines only have times
            }
            day = today;
        }
        for l in &lines {
            if echo {
                print_err(&l.text);
            }
            if size > ROTATE_AT {
                // Keep a few previous files; start a fresh one.
                if let Some(mut w) = out.take() {
                    let _ = w.flush();
                }
                rotate();
                out = std::fs::OpenOptions::new().create(true).append(true).open(log_path()).ok().map(std::io::BufWriter::new);
                size = 0;
                // Every file says what wrote it, and from when its times are.
                if let Some(w) = out.as_mut() {
                    let _ = writeln!(w, "Edgehop {} on {}, continued {}", env!("CARGO_PKG_VERSION"), std::env::consts::OS, crate::platform::local_datetime());
                }
            }
            if let Some(w) = out.as_mut() {
                if writeln!(w, "{}", l.text).is_ok() {
                    size += l.text.len() as u64 + 1;
                }
            }
        }
        if let Some(w) = out.as_mut() {
            let _ = w.flush();
        }
        if let Some(app) = SINK.get() {
            if !lines.is_empty() {
                let mut logs = lk(&app.logs);
                logs.extend(lines);
                while logs.len() > KEEP_IN_MEMORY {
                    logs.pop_front();
                }
            }
        }
        for done in waiting {
            let _ = done.send(());
        }
    }
}

#[cfg(test)]
mod log_writer_tests {
    use super::*;

    #[test]
    fn lines_reach_the_file_and_flush_waits_for_them() {
        let dir = std::env::temp_dir().join(format!("edgehop-log-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.log");
        let file = std::fs::OpenOptions::new().create(true).append(true).open(&path).ok();
        let (tx, rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || write_logs(rx, file, 0));
        for i in 0..1000 {
            tx.send(LogMsg::Line(log::Level::Trace, format!("line {i}"))).unwrap();
        }
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        tx.send(LogMsg::Flush(done_tx)).unwrap();
        done_rx.recv_timeout(std::time::Duration::from_secs(5)).expect("flush answered");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("line 0\n") && text.contains("line 999\n"), "every line written before the flush answers");
        drop(tx);
        writer.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Start logging. Level: `--trace`/`--debug` flag, else EDGEHOP_LOG, else the setting.
pub fn init_logger(app: Arc<AppState>, args: &[String]) {
    let configured = app.cfg().log_level;
    let _ = SINK.set(app);
    let path = log_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    drop_old_logs();
    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let file = match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        Ok(f) => Some(f),
        Err(e) => {
            *lk(&LOG_OPEN_ERROR) = Some(e.to_string());
            None
        }
    };
    let (tx, rx) = std::sync::mpsc::channel();
    if std::thread::Builder::new().name("log-writer".into()).spawn(move || write_logs(rx, file, size)).is_ok() {
        let _ = LOG_TX.set(tx);
    }
    let _ = log::set_boxed_logger(Box::new(Logger));
    let level = if args.iter().any(|a| a == "--trace") {
        "trace".to_string()
    } else if args.iter().any(|a| a == "--debug") {
        "debug".to_string()
    } else {
        std::env::var("EDGEHOP_LOG").unwrap_or(configured)
    };
    log::set_max_level(parse_level(&level).unwrap_or(log::LevelFilter::Info));
}
