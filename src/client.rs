//! Client: connects to the server and replays keyboard/mouse events locally.
use crate::files;
use crate::transfer::{self, Manifest};
use crate::recovery::now_ms;
use crate::inject::{self, Injector};
use crate::net;
use crate::proto::*;
use crate::state::{lk, AppState};
use std::collections::HashSet;
use std::io;
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

pub struct ClientEngine {
    /// The client thread has finished (held keys released, "away" undone).
    done: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    current: Arc<Mutex<Option<TcpStream>>>,
}

/// Lets the watchdog see whether the connection loop is still making progress.
/// The login-screen service sets this while the signed-in user's own Edgehop
/// runs: don't connect (the server would take the connection from theirs).
pub static STAND_DOWN: AtomicBool = AtomicBool::new(false);
/// Keyboard and mouse only: no clipboard, no files, no logs, no pairing. Set
/// by the login-screen service, which runs as root: a server must never be
/// able to make it read or write files.
pub static INPUT_ONLY: AtomicBool = AtomicBool::new(false);
/// `--accept-pairing` (for a computer with no screen to click on): trust the
/// first server that answers, as every client did before 0.6.
pub static ACCEPT_PAIRING: AtomicBool = AtomicBool::new(false);

struct Liveness {
    /// `recovery::now_ms()` when the loop last handled a message.
    progress: AtomicU64,
    /// Paired and receiving pings (so silence means something is stuck).
    connected: AtomicBool,
}

impl ClientEngine {
    pub fn start(app: Arc<AppState>) -> ClientEngine {
        let stop = Arc::new(AtomicBool::new(false));
        let current = Arc::new(Mutex::new(None));
        let live = Arc::new(Liveness { progress: AtomicU64::new(now_ms()), connected: AtomicBool::new(false) });
        let (st, cur, lv) = (stop.clone(), current.clone(), live.clone());
        let done = Arc::new(AtomicBool::new(false));
        let d = done.clone();
        thread::Builder::new()
            .name("client".into())
            .spawn(move || {
                run(app, st, cur, lv);
                d.store(true, Ordering::Relaxed);
            })
            .expect("spawn client thread");
        let (st, cur) = (stop.clone(), current.clone());
        thread::Builder::new()
            .name("client-watchdog".into())
            .spawn(move || watchdog(st, cur, live))
            .expect("spawn watchdog");
        ClientEngine { stop, current, done }
    }

    pub fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(s) = lk(&self.current).take() {
            let _ = s.shutdown(Shutdown::Both);
        }
        // Give the client thread a moment to let go of held keys and undo
        // "away" (hidden pointer, dimmed screen): callers often exit right
        // after this, and those would otherwise be left as they are.
        let start = std::time::Instant::now();
        while !self.done.load(Ordering::Relaxed) && start.elapsed() < Duration::from_millis(2500) {
            thread::sleep(Duration::from_millis(20));
        }
    }
}

/// The server pings every second. If the connection loop stops handling
/// messages, first clear stuck helper processes and force a reconnect; if it
/// is still stuck after that, restart edgehop.
fn watchdog(stop: Arc<AtomicBool>, current: Arc<Mutex<Option<TcpStream>>>, live: Arc<Liveness>) {
    let mut nudged = false;
    let mut ticks = 0u64;
    while !stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_secs(1));
        let stuck_ms = now_ms().saturating_sub(live.progress.load(Ordering::Relaxed));
        // Every 5 minutes: proof of life, so a log shows when a link died.
        ticks += 1;
        if ticks % 300 == 0 && live.connected.load(Ordering::Relaxed) {
            log::info!("still connected; last message from the server {stuck_ms} ms ago");
        }
        if !live.connected.load(Ordering::Relaxed) || stuck_ms < 8000 {
            nudged = false;
            continue;
        }
        if !nudged {
            log::warn!("connection loop stuck for {} s; clearing stuck helpers and reconnecting", stuck_ms / 1000);
            crate::recovery::kill_child_helpers();
            if let Some(s) = lk(&current).as_ref() {
                let _ = s.shutdown(Shutdown::Both);
            }
            nudged = true;
        } else if stuck_ms > 25_000 {
            crate::recovery::restart_self("client connection loop stuck");
        }
    }
}

fn sleep_unless_stopped(stop: &AtomicBool, d: Duration) {
    let mut left = d;
    while !stop.load(Ordering::Relaxed) && !left.is_zero() {
        let step = left.min(Duration::from_millis(100));
        thread::sleep(step);
        left -= step;
    }
}

fn run(app: Arc<AppState>, stop: Arc<AtomicBool>, current: Arc<Mutex<Option<TcpStream>>>, live: Arc<Liveness>) {
    // Desktop integration: KDE/KWin on Linux, Explorer + cursor on Windows.
    // Away/back (D-Bus calls that can be slow) run in order on their own
    // thread so they never hold up input or the connection.
    let hooks = crate::platform::client_hooks();
    let (away_tx, away_rx) = std::sync::mpsc::channel::<Option<(bool, Option<u8>)>>();
    if let Some(h) = hooks.clone() {
        let _ = thread::Builder::new().name("desktop".into()).spawn(move || {
            for cmd in away_rx {
                crate::recovery::guard("desktop hooks", || match cmd {
                    Some((hide, dim)) => h.away(hide, dim),
                    None => h.back(),
                });
            }
        });
    }
    inject::set_ctrl_is_command(app.cfg().ctrl_is_command);
    #[cfg(target_os = "linux")]
    {
        // This computer may rearrange Ctrl and Super (e.g. Super works as
        // Ctrl, Mac-style): send the keys that arrive as the ones pressed.
        let setting = app.cfg().swap_ctrl_super;
        let found = crate::keyfix::refresh();
        let fix = crate::keyfix::effective(setting);
        log::info!("keyboard: {}", found.report);
        log::info!(
            "keys from the server: {} ({})",
            if fix.is_empty() { "sent as pressed".to_string() } else { format!("sent as {fix:?} (pressed, sent)") },
            match setting {
                None => "found automatically",
                Some(_) => "Ctrl/Super switch in Settings",
            }
        );
        inject::set_key_fix(fix);
    }
    let mut said = String::new();
    let mut injector = loop {
        match inject::create() {
            Ok(i) => break i,
            Err(e) => {
                // Said once, not every ten seconds for as long as it lasts.
                if e != said {
                    log::error!("{e}");
                    said = e.clone();
                }
                app.set_status(e, false);
                // It may come good (a device node appearing at boot, a permission granted).
                sleep_unless_stopped(&stop, Duration::from_secs(10));
                if stop.load(Ordering::Relaxed) {
                    return;
                }
            }
        }
    };
    // Keys and buttons we pressed on this computer; released whenever a
    // connection ends, however it ended, so nothing stays stuck down.
    let mut held = Held::default();
    while !stop.load(Ordering::Relaxed) {
        if STAND_DOWN.load(Ordering::Relaxed) {
            sleep_unless_stopped(&stop, Duration::from_millis(500));
            continue;
        }
        // A crash in here must still release what's held, below.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            session(&app, &stop, &current, injector.as_mut(), hooks.as_deref(), &away_tx, &mut held, &live)
        }))
        .unwrap_or_else(|_| Err(io::Error::other("the connection handler crashed")));
        live.connected.store(false, Ordering::Relaxed);
        for k in held.keys.drain() {
            injector.key(k, false);
        }
        for b in held.buttons.drain() {
            injector.button(b, false);
        }
        let wait = match result {
            Ok(wait) => wait,
            Err(e) => {
                if !stop.load(Ordering::Relaxed) {
                    log::info!("connection: {e}");
                    let s = lk(&app.status).clone();
                    if !s.starts_with("Server identity") && !s.starts_with("Found") && !s.starts_with("Searching") {
                        app.set_status(format!("Disconnected ({e}) — retrying"), false);
                    }
                }
                Duration::from_secs(2)
            }
        };
        *lk(&app.pairing_code) = None;
        *lk(&app.pair_with) = None;
        *lk(&current) = None;
        let _ = away_tx.send(None);
        sleep_unless_stopped(&stop, wait);
    }
    // Stopping: undo "away" here and now (the helper thread may not get to it
    // before the program exits).
    drop(away_tx);
    if let Some(h) = &hooks {
        crate::recovery::guard("desktop hooks", || h.back());
    }
}

#[derive(Default)]
struct Held {
    keys: HashSet<u16>,
    buttons: HashSet<u8>,
}

/// Opens extra encrypted connections to the server for file transfers.
#[derive(Clone)]
struct Dialer {
    addr: SocketAddr,
    key: Vec<u8>,
    server_key: String,
}

impl Dialer {
    fn open(&self, id: u64) -> io::Result<(net::FrameSender, net::FrameReceiver)> {
        let s = TcpStream::connect_timeout(&self.addr, Duration::from_secs(4))?;
        s.set_read_timeout(Some(Duration::from_secs(60)))?;
        let net::Handshaked { mut tx, rx, remote_key, .. } = net::connect_handshake(s, &self.key)?;
        if remote_key != self.server_key {
            return Err(io::Error::other("server identity changed"));
        }
        tx.send(&ToServer::DataHello { id })?;
        Ok((tx, rx))
    }

    /// Open up to `n` connections in parallel.
    fn open_many(&self, id: u64, n: usize) -> Vec<(net::FrameSender, net::FrameReceiver)> {
        let start = std::time::Instant::now();
        let handles: Vec<_> = (0..n)
            .map(|_| {
                let d = self.clone();
                thread::spawn(move || d.open(id))
            })
            .collect();
        let mut conns = Vec::new();
        for h in handles {
            match h.join() {
                Ok(Ok(c)) => conns.push(c),
                Ok(Err(e)) => log::warn!("transfer connection failed: {e}"),
                Err(_) => log::warn!("transfer connection thread crashed"),
            }
        }
        log::debug!("opened {}/{n} transfer connection(s) in {} ms", conns.len(), start.elapsed().as_millis());
        conns
    }
}

/// Pull files the server offered, over parallel connections.
fn fetch_from_server(app: &AppState, dialer: &Dialer, m: &Manifest, dest: &std::path::Path) -> io::Result<Vec<std::path::PathBuf>> {
    let conns = dialer.open_many(m.id, app.cfg().transfer_conns.clamp(1, 16) as usize);
    if conns.is_empty() {
        return Err(io::Error::other("couldn't open a transfer connection"));
    }
    let done = app.begin_transfer(format!("Receiving {} from {}", m.describe(), m.from), m.total);
    let r = transfer::fetch(m, conns, dest, &done);
    app.end_transfer();
    r
}

fn resolve(addr: &str) -> io::Result<SocketAddr> {
    let a = addr.trim();
    let with_port = if a.parse::<SocketAddr>().is_ok() || (a.contains(':') && !a.contains("::") && a.rsplit(':').next().map_or(false, |p| p.parse::<u16>().is_ok())) {
        a.to_string()
    } else if a.contains(':') && !a.starts_with('[') {
        format!("[{a}]:{}", net::DEFAULT_PORT)
    } else {
        format!("{a}:{}", net::DEFAULT_PORT)
    };
    with_port
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::other(format!("can't resolve {a}")))
}

/// Returns how long to wait before reconnecting.
fn session(
    app: &Arc<AppState>,
    stop: &AtomicBool,
    current: &Mutex<Option<TcpStream>>,
    inj: &mut dyn Injector,
    hooks: Option<&dyn crate::platform::DesktopHooks>,
    away_tx: &std::sync::mpsc::Sender<Option<(bool, Option<u8>)>>,
    held: &mut Held,
    live: &Liveness,
) -> io::Result<Duration> {
    let cfg = app.cfg();

    // 1. Find the server.
    let addr = if !cfg.server_address.trim().is_empty() {
        app.set_status(format!("Connecting to {}…", cfg.server_address.trim()), false);
        resolve(&cfg.server_address)?
    } else {
        if lk(&app.discovered).is_empty() {
            app.set_status("Searching for a server on your network…", false);
        }
        // Where the paired server was last time: asked directly as well.
        let known: Vec<std::net::IpAddr> = cfg
            .trusted_server
            .as_ref()
            .and(cfg.last_server_address.as_deref())
            .and_then(|a| a.parse().ok())
            .into_iter()
            .collect();
        let found = net::discover(Duration::from_millis(1500), &known);
        log::debug!(
            "discovery: {}",
            if found.is_empty() {
                "no servers answered".to_string()
            } else {
                found.iter().map(|d| format!("{} at {}", d.info.name, d.addr)).collect::<Vec<_>>().join(", ")
            }
        );
        *lk(&app.discovered) = found.clone();
        app.repaint();
        let pick = match &cfg.trusted_server {
            Some(t) => found.iter().find(|d| d.info.key == t.key),
            None if found.len() == 1 => found.first(),
            None => None,
        };
        match pick {
            Some(d) => d.addr,
            None => {
                let msg = match (&cfg.trusted_server, found.len()) {
                    (Some(t), _) => format!("Searching for {}… (or enter its address)", t.name),
                    (None, 0) => "Searching for a server on your network…".to_string(),
                    (None, n) => format!("Found {n} servers — choose one below"),
                };
                app.set_status(msg, false);
                return Ok(Duration::from_secs(2));
            }
        }
    };

    // 2. Connect + authenticate.
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(4))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    *lk(current) = Some(stream.try_clone()?);
    if stop.load(Ordering::Relaxed) {
        return Ok(Duration::ZERO);
    }
    let net::Handshaked { mut tx, mut rx, remote_key, code } =
        net::connect_handshake(stream, &cfg.private_key_bytes())?;

    if let Some(t) = &cfg.trusted_server {
        if t.key != remote_key {
            *lk(&app.key_mismatch) = Some(net::fingerprint(&remote_key));
            app.set_status(
                format!("Server identity changed at {addr}! Click \"Forget server\" only if you reinstalled it."),
                false,
            );
            return Ok(Duration::from_secs(10));
        }
    }
    *lk(&app.key_mismatch) = None;

    // A computer this one hasn't paired with gets nothing until the user
    // says so *here*, having compared the code on both screens. The code
    // comes from this connection's own handshake, never from the other side:
    // a computer in the middle would make the two screens show different
    // codes. Until then nothing it sends is acted on: anything on the network
    // can answer a search and claim to be the server.
    let mut confirmed = cfg.trusted_server.is_some();
    let mut welcomed: Option<String> = None;
    if !confirmed {
        if INPUT_ONLY.load(Ordering::Relaxed) {
            return Err(io::Error::other("not paired with this server (pair in Edgehop first)"));
        }
        let who = lk(&app.discovered)
            .iter()
            .find(|d| d.addr == addr)
            .map(|d| format!("{} ({})", d.info.name, addr.ip()))
            .unwrap_or_else(|| addr.to_string());
        *lk(&app.pair_answer) = ACCEPT_PAIRING.load(Ordering::Relaxed).then_some(true);
        *lk(&app.pair_with) = Some(who.clone());
        *lk(&app.pairing_code) = Some(code.clone());
        log::info!("{who} isn't paired with this computer yet; pairing code {code}");
        app.set_status(format!("Pair with {who}? Check that it shows code {code}"), false);
        app.attention();
    }

    let (w, h) = cfg.screen_override.unwrap_or_else(|| inj.screen_size());
    inj.set_screen_size(w, h);
    if cfg.screen_override.is_none() && cfg.last_screen != Some((w, h)) {
        app.update_config(|c| c.last_screen = Some((w, h)));
    }
    tx.send(&ToServer::Hello {
        name: cfg.name.clone(),
        width: w,
        height: h,
        os: std::env::consts::OS.to_string(),
        version: PROTOCOL_VERSION,
    })?;

    // 3. Pairing (if new) then the event loop. The sender is shared with
    // background threads that answer drags and stream files.
    let tx = Arc::new(Mutex::new(tx));
    // Pairing waits for people (the server gives up after 3 minutes); a
    // paired server answers at once.
    rx.set_read_timeout(Some(Duration::from_secs(if confirmed { 20 } else { 200 })))?;
    // What the last drag off this screen carried: the only files the server
    // may then ask for.
    let grabbed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    #[cfg(target_os = "macos")]
    let mut drag_count = crate::mac_files::drag_change_count();
    let dialer = Dialer { addr, key: cfg.private_key_bytes(), server_key: remote_key.clone() };
    let Held { keys, buttons } = held;
    // Shared with the background clipboard threads.
    let last_clip: Arc<Mutex<Option<Clip>>> = Arc::new(Mutex::new(None));
    let mut server_name = String::from("server");

    loop {
        let mut msg = match rx.recv::<ToClient>() {
            Ok(m) => m,
            // A message this version doesn't know (a newer Edgehop on the server).
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                log::debug!("the server sent a message this version doesn't understand: {e}");
                continue;
            }
            Err(e) => return Err(e),
        };
        live.progress.store(now_ms(), Ordering::Relaxed);
        if !matches!(msg, ToClient::Ping | ToClient::Move { .. }) {
            log::trace!("<- {}", crate::proto::brief(&msg));
        }
        if !confirmed {
            match *lk(&app.pair_answer) {
                Some(true) => confirmed = true,
                Some(false) => {
                    *lk(&app.pairing_code) = None;
                    app.set_status("Pairing cancelled", false);
                    return Ok(Duration::from_secs(15));
                }
                None => {}
            }
            if !confirmed {
                match msg {
                    ToClient::Ping => lk(&tx).send(&ToServer::Pong)?,
                    ToClient::PairRejected => {
                        *lk(&app.pairing_code) = None;
                        app.set_status("The server declined pairing", false);
                        return Ok(Duration::from_secs(15));
                    }
                    ToClient::Welcome { server_name: n } => {
                        app.set_status(format!("{n} approved. Check the code and click Pair on this computer"), false);
                        app.attention();
                        welcomed = Some(n);
                    }
                    // Its copy of the code is not to be shown: ours is the one that counts.
                    _ => {}
                }
                continue;
            }
            // Just confirmed here. If the server already welcomed us, that counts now.
            if let Some(n) = welcomed.take() {
                if matches!(msg, ToClient::Ping) {
                    lk(&tx).send(&ToServer::Pong)?;
                }
                msg = ToClient::Welcome { server_name: n };
            } else if !matches!(msg, ToClient::Welcome { .. } | ToClient::PairRejected | ToClient::Ping) {
                app.set_status("Waiting for approval on the server", false);
                continue;
            }
        }
        if INPUT_ONLY.load(Ordering::Relaxed) {
            match msg {
                ToClient::FilesGrab => {
                    lk(&tx).send(&ToServer::FilesGrabbed { files: Vec::new() })?;
                    continue;
                }
                ToClient::FilesSend { .. }
                | ToClient::OpenData { .. }
                | ToClient::ClipboardFiles { .. }
                | ToClient::DropOffer { .. }
                | ToClient::Clipboard { .. }
                | ToClient::ClipboardImage { .. }
                | ToClient::GetLogs
                | ToClient::SetLogLevel { .. } => continue,
                _ => {}
            }
        }
        match msg {
            ToClient::PairPending { .. } => {
                app.set_status("Waiting for approval on the server", false);
            }
            ToClient::PairRejected => {
                *lk(&app.pairing_code) = None;
                app.set_status("The server declined pairing", false);
                return Ok(Duration::from_secs(15));
            }
            ToClient::Welcome { server_name: n } => {
                *lk(&app.pairing_code) = None;
                *lk(&app.pair_with) = None;
                server_name = n.clone();
                if app.cfg().trusted_server.as_ref().map(|t| &t.key) != Some(&remote_key) {
                    let (n2, k) = (n.clone(), remote_key.clone());
                    app.update_config(|c| c.trusted_server = Some(crate::config::Peer { name: n2, key: k }));
                    log::info!("paired with server {n} (code {code})");
                }
                let ip = addr.ip().to_string();
                if app.cfg().last_server_address.as_deref() != Some(ip.as_str()) {
                    app.update_config(|c| c.last_server_address = Some(ip));
                }
                rx.set_read_timeout(Some(Duration::from_secs(12)))?;
                live.connected.store(true, Ordering::Relaxed);
                app.set_status(format!("Connected to {n} ({w}×{h})"), true);
            }
            ToClient::Enter { x, y } => {
                log::debug!("mouse arrived at ({x}, {y})");
                crate::flight::rec("enter", "x y", &[x as i64, y as i64]);
                let _ = away_tx.send(None);
                inj.move_to(x, y);
                *lk(&app.active_screen) = cfg.name.clone();
                app.repaint();
            }
            ToClient::Move { x, y } => {
                crate::flight::rec("move", "x y", &[x as i64, y as i64]);
                inj.move_to(x, y)
            }
            ToClient::Button { button, down } => {
                if down {
                    buttons.insert(button);
                    // Mac: a drag that starts after this press changes the drag pasteboard.
                    #[cfg(target_os = "macos")]
                    if button == crate::proto::BTN_LEFT {
                        drag_count = crate::mac_files::drag_change_count();
                    }
                } else {
                    buttons.remove(&button);
                }
                inj.button(button, down);
            }
            ToClient::Wheel { dx, dy } => inj.wheel(dx, dy),
            ToClient::Key { code, down } => {
                if down {
                    keys.insert(code);
                } else {
                    keys.remove(&code);
                }
                inj.key(code, down);
            }
            ToClient::Leave => {
                log::debug!("mouse left for {server_name}");
                crate::flight::note("leave", format!("mouse left for {server_name}"));
                for k in keys.drain() {
                    inj.key(k, false);
                }
                for b in buttons.drain() {
                    inj.button(b, false);
                }
                *lk(&app.active_screen) = server_name.clone();
                app.repaint();
                let now = app.cfg();
                if now.hide_pointer_when_away {
                    inj.move_to(w - 1, h - 1); // park it out of the way
                }
                let _ = away_tx.send(Some((
                    now.hide_pointer_when_away,
                    now.dim_when_away.then_some(now.dim_level.clamp(5, 90)),
                )));
                if now.clipboard {
                    // Clipboard helpers can be slow (or stuck while the screen is
                    // locked): read it off the input thread.
                    let (tx2, last) = (tx.clone(), last_clip.clone());
                    let me = cfg.name.clone();
                    thread::spawn(move || {
                        let clip = if let Some(paths) = crate::clipboard::get_files() {
                            if transfer::is_received(&paths) {
                                return; // files we received: nothing new to send back
                            }
                            match transfer::outbox().offer(&me, &paths) {
                                Ok(manifest) => Clip::Files { manifest },
                                Err(e) => {
                                    log::warn!("couldn't read the copied files: {e}");
                                    return;
                                }
                            }
                        } else {
                            let text = crate::clipboard::get().filter(|t| !t.trim().is_empty());
                            match text {
                                Some(t) if t.contains("edgehop-probe") => return,
                                Some(text) => Clip::Text { text },
                                None => match crate::clipboard::get_image_png() {
                                    Some(p) => Clip::Image { png: files::b64(&p) },
                                    None => return,
                                },
                            }
                        };
                        log::debug!("clipboard here: {}", clip.describe());
                        let fresh = match (&*lk(&last), &clip) {
                            (Some(Clip::Text { text: a }), Clip::Text { text: b }) => a.trim() != b.trim(),
                            (prev, now) => prev.as_ref() != Some(now),
                        };
                        if !fresh {
                            log::debug!("clipboard unchanged since last time; not sending");
                        }
                        if fresh {
                            *lk(&last) = Some(clip.clone());
                            let msg = match clip {
                                Clip::Text { text } => ToServer::Clipboard { text },
                                Clip::Image { png } => ToServer::ClipboardImage { png },
                                Clip::Files { manifest } => ToServer::ClipboardFiles { manifest },
                            };
                            let _ = lk(&tx2).send(&msg);
                        }
                    });
                }
            }
            ToClient::Clipboard { text } => {
                if app.cfg().clipboard {
                    *lk(&last_clip) = Some(Clip::Text { text: text.clone() });
                    thread::spawn(move || crate::clipboard::set(&text));
                }
            }
            ToClient::ClipboardImage { png } => {
                if app.cfg().clipboard {
                    *lk(&last_clip) = Some(Clip::Image { png: png.clone() });
                    thread::spawn(move || {
                        if let Some(bytes) = files::unb64(&png) {
                            crate::clipboard::set_image_png(&bytes);
                            log::info!("clipboard image received ({})", files::human(bytes.len() as u64));
                        }
                    });
                }
            }
            ToClient::Ping => lk(&tx).send(&ToServer::Pong)?,
            ToClient::Replaced => {
                // Without this the two copies take turns knocking each other off.
                log::warn!(
                    "{server_name} took a newer connection from this computer: another copy of Edgehop is \
                     running here; this one waits 30 s before trying again"
                );
                app.set_status("Another copy of Edgehop on this computer is connected", false);
                return Ok(Duration::from_secs(30));
            }
            ToClient::SetLogLevel { level } => {
                if level != crate::state::log_level_name() {
                    crate::state::set_log_level(&level);
                    app.update_config(|c| c.log_level = level);
                }
            }
            ToClient::GetLogs => {
                let tx2 = tx.clone();
                thread::spawn(move || {
                    let mut text = crate::diag::local_log(6000);
                    text.push_str(&format!("\n\n---- system: {} ----\n", crate::platform::environment()));
                    text.push_str(&crate::flight::dump());
                    log::debug!("sending my log to the server ({} lines)", text.lines().count());
                    let _ = lk(&tx2).send(&ToServer::Logs { text });
                });
            }
            ToClient::FilesGrab => {
                lk(&grabbed).clear();
                // Mac: the drag pasteboard says what the drag carries; nothing
                // needs typing into whatever app the drag came from.
                #[cfg(target_os = "macos")]
                {
                    let files: Vec<String> = if crate::mac_files::drag_change_count() != drag_count {
                        crate::mac_files::drag_files().iter().map(|p| p.to_string_lossy().into_owned()).collect()
                    } else {
                        Vec::new()
                    };
                    log::info!("drag off the edge carries {} item(s)", files.len());
                    if !files.is_empty() {
                        // Esc cancels the drag here; it carries on on the other computer.
                        inj.key(1, true);
                        inj.key(1, false);
                    }
                    *lk(&grabbed) = files.clone();
                    lk(&tx).send(&ToServer::FilesGrabbed { files })?;
                }
                // Elsewhere: cancel the drag in the file manager (Esc) and copy
                // the selection it was dragging (Ctrl+C).
                #[cfg(not(target_os = "macos"))]
                {
                    if let Some(false) = hooks.and_then(|h| h.drag_source_ok()) {
                        log::info!("drag off the edge isn't from a file manager; not carrying it");
                        lk(&tx).send(&ToServer::FilesGrabbed { files: Vec::new() })?;
                        continue;
                    }
                    let probe = crate::clipboard::Probe::start();
                    // Esc cancels the drag; give the file manager a moment, then Ctrl+C.
                    inj.key(1, true);
                    inj.key(1, false);
                    thread::sleep(Duration::from_millis(200));
                    let modifier = inject::copy_modifier();
                    for (code, down) in [(modifier, true), (46, true), (46, false), (modifier, false)] {
                        inj.key(code, down);
                    }
                    let (tx2, grabbed2) = (tx.clone(), grabbed.clone());
                    thread::spawn(move || {
                        let found = probe.files();
                        probe.restore();
                        let files: Vec<String> =
                            found.unwrap_or_default().iter().map(|p| p.to_string_lossy().into_owned()).collect();
                        log::info!("drag off the edge carries {} item(s)", files.len());
                        *lk(&grabbed2) = files.clone();
                        let _ = lk(&tx2).send(&ToServer::FilesGrabbed { files });
                    });
                }
            }
            ToClient::FilesSend { paths } => {
                // A drag from here was dropped on the server: offer the files.
                // Only what that drag carried: the server names the paths, and
                // must not be able to ask for any file it likes.
                let carried = std::mem::take(&mut *lk(&grabbed));
                let asked = paths.len();
                let paths: Vec<String> = paths.into_iter().filter(|p| carried.contains(p)).collect();
                if paths.len() != asked {
                    log::warn!("{server_name} asked for {} file(s) that weren't in the drag; not sending those", asked - paths.len());
                }
                if paths.is_empty() {
                    continue;
                }
                let (tx2, me) = (tx.clone(), cfg.name.clone());
                thread::spawn(move || {
                    let paths: Vec<std::path::PathBuf> = paths.into_iter().map(Into::into).collect();
                    match transfer::outbox().offer(&me, &paths) {
                        Ok(manifest) => {
                            let _ = lk(&tx2).send(&ToServer::DropOffer { manifest });
                        }
                        Err(e) => log::warn!("couldn't read the dragged files: {e}"),
                    }
                });
            }
            ToClient::OpenData { id, count } => {
                // The server is pulling files from us.
                match transfer::outbox().get(id) {
                    Some(offered) => {
                        for _ in 0..count.clamp(1, 16) {
                            let (d, o) = (dialer.clone(), offered.clone());
                            thread::spawn(move || match d.open(id) {
                                Ok((mut dtx, mut drx)) => {
                                    if let Err(e) = transfer::serve(&mut dtx, &mut drx, &o) {
                                        log::warn!("transfer connection: {e}");
                                    }
                                }
                                Err(e) => log::warn!("couldn't open a transfer connection: {e}"),
                            });
                        }
                    }
                    None => log::warn!("server asked for files we no longer offer"),
                }
            }
            ToClient::ClipboardFiles { manifest } => {
                let now = app.cfg();
                if !now.clipboard {
                    continue;
                }
                if manifest.from != server_name {
                    log::info!("files copied on {} can only be pasted on {} for now", manifest.from, server_name);
                    continue;
                }
                if manifest.total > now.clipboard_files_max_gb as u64 * (1 << 30) {
                    let msg = format!("{} on {} is too big for the clipboard; drag it instead", manifest.describe(), manifest.from);
                    files::notify("Edgehop", &msg);
                    app.set_status(msg, true);
                    continue;
                }
                if let Some(paths) = transfer::cached(&manifest) {
                    crate::clipboard::set_files(&paths);
                    transfer::mark_received(&paths);
                    *lk(&last_clip) = Some(Clip::Files { manifest });
                    continue;
                }
                if !transfer::begin_fetch(&manifest) {
                    continue;
                }
                let (app2, d, last) = (app.clone(), dialer.clone(), last_clip.clone());
                thread::spawn(move || {
                    let r = fetch_from_server(&app2, &d, &manifest, &transfer::new_drop_dir());
                    transfer::end_fetch(&manifest);
                    match r {
                        Ok(paths) => {
                            transfer::remember(&manifest, &paths);
                            crate::clipboard::set_files(&paths);
                            transfer::mark_received(&paths);
                            let msg = format!("{} from {} is ready to paste", manifest.describe(), manifest.from);
                            *lk(&last) = Some(Clip::Files { manifest });
                            files::notify("Files ready", &msg);
                            app2.set_status(msg, true);
                        }
                        Err(e) => {
                            log::warn!("copying files failed: {e}");
                            app2.set_status(format!("Copying files failed: {e}"), false);
                        }
                    }
                });
            }
            ToClient::DropOffer { manifest } => {
                // The drop just happened: the folder under the pointer is the target.
                let folder = hooks.and_then(|h| h.drop_folder());
                let (app2, d) = (app.clone(), dialer.clone());
                thread::spawn(move || {
                    let dest = folder.clone().unwrap_or_else(transfer::new_drop_dir);
                    match fetch_from_server(&app2, &d, &manifest, &dest) {
                        Ok(paths) => {
                            // In a folder already: leave the clipboard alone.
                            if folder.is_none() {
                                crate::clipboard::set_files(&paths);
                            }
                            transfer::mark_received(&paths);
                            let msg = match &folder {
                                Some(dir) => format!("{} dropped into {}", manifest.describe(), dir.display()),
                                None => format!("{} is on the clipboard. Paste with Ctrl+V.", manifest.describe()),
                            };
                            files::notify(&format!("Files from {}", manifest.from), &msg);
                            app2.set_status(msg, true);
                        }
                        Err(e) => {
                            log::warn!("receiving dropped files failed: {e}");
                            app2.set_status(format!("Receiving files failed: {e}"), false);
                        }
                    }
                });
            }
        }
    }
}
