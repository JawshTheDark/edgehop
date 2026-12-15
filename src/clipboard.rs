//! Clipboard access: text, and file lists for dragging files across screens.
//! On Wayland we speak the desktop's own protocol for clipboard tools
//! (data-control). Never through wl-paste and wl-copy where that works: up to
//! 2.2 they don't know the version KDE has had since Plasma 6.5, and open an
//! invisible window that takes the keyboard focus instead, at each use, just
//! as someone starts typing. Elsewhere text goes through arboard.
use std::cell::RefCell;
use std::path::PathBuf;
use std::time::Instant;

const MAX_LEN: usize = 4 * 1024 * 1024;
/// Largest image we'll move (PNG bytes): a 4K screenshot fits comfortably.
const MAX_IMAGE: usize = 12 * 1024 * 1024;

thread_local! {
    // Kept alive per thread: on X11 the clipboard owner must outlive the copy.
    static BOARD: RefCell<Option<arboard::Clipboard>> = const { RefCell::new(None) };
}

fn with_board<R>(f: impl FnOnce(&mut arboard::Clipboard) -> R) -> Option<R> {
    BOARD.with(|b| {
        let mut g = b.borrow_mut();
        if g.is_none() {
            *g = arboard::Clipboard::new().ok();
        }
        g.as_mut().map(f)
    })
}

#[cfg(target_os = "linux")]
fn on_path(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(bin).exists()))
        .unwrap_or(false)
}

pub fn get() -> Option<String> {
    let start = Instant::now();
    #[cfg(target_os = "linux")]
    if linux::wayland() {
        let t = linux::read(linux::Kind::Text, MAX_LEN).and_then(|b| String::from_utf8(b).ok());
        log::debug!(
            "read text: {} ({} ms)",
            t.as_ref().map_or("none".to_string(), |t| format!("{} chars", t.chars().count())),
            start.elapsed().as_millis()
        );
        return t;
    }
    match with_board(|b| b.get_text()) {
        Some(Ok(t)) => {
            log::debug!("read text: {} chars ({} ms)", t.chars().count(), start.elapsed().as_millis());
            (t.len() <= MAX_LEN).then_some(t)
        }
        Some(Err(e)) => {
            log::debug!("no text on the clipboard ({e})");
            None
        }
        None => {
            log::warn!("clipboard unavailable");
            None
        }
    }
}

/// Copy text. False if it isn't on the clipboard now.
pub fn set(text: &str) -> bool {
    if text.len() > MAX_LEN {
        log::warn!("not setting {} chars of text: over the {} limit", text.len(), crate::files::human(MAX_LEN as u64));
        return false;
    }
    log::debug!("setting clipboard text ({} chars)", text.chars().count());
    #[cfg(target_os = "linux")]
    if linux::wayland() {
        return linux::write(linux::Kind::Text, text.as_bytes());
    }
    if let Some(Ok(())) = with_board(|b| b.set_text(text.to_string())) {
        return true;
    }
    // Clipboard owner may have gone stale; retry with a fresh handle.
    log::debug!("setting text failed; retrying with a fresh clipboard handle");
    BOARD.with(|b| *b.borrow_mut() = None);
    match with_board(|b| b.set_text(text.to_string())) {
        Some(Ok(())) => true,
        Some(Err(e)) => {
            log::warn!("couldn't set clipboard text: {e}");
            false
        }
        None => false,
    }
}

// ---------------------------------------------------------------------------
// Images (as PNG)
// ---------------------------------------------------------------------------

/// The clipboard image as PNG bytes, if the clipboard holds an image.
pub fn get_image_png() -> Option<Vec<u8>> {
    #[cfg(target_os = "linux")]
    if linux::wayland() {
        let png = linux::read(linux::Kind::Png, MAX_IMAGE)?;
        if png.len() >= MAX_IMAGE {
            log::warn!("the copied image is over the {} limit; not sharing it", crate::files::human(MAX_IMAGE as u64));
            return None;
        }
        return (!png.is_empty()).then_some(png);
    }
    let start = Instant::now();
    let img = match with_board(|b| b.get_image()) {
        Some(Ok(img)) => img,
        Some(Err(e)) => {
            log::debug!("no image on the clipboard ({e})");
            return None;
        }
        None => return None,
    };
    let png = encode_png(img.width as u32, img.height as u32, &img.bytes)?;
    log::debug!(
        "read image {}x{} -> PNG {} ({} ms)",
        img.width,
        img.height,
        crate::files::human(png.len() as u64),
        start.elapsed().as_millis()
    );
    if png.len() >= MAX_IMAGE {
        log::warn!("clipboard image is {}; over the {} limit", crate::files::human(png.len() as u64), crate::files::human(MAX_IMAGE as u64));
        return None;
    }
    Some(png)
}

/// Copy an image. False if it isn't on the clipboard now.
pub fn set_image_png(png: &[u8]) -> bool {
    log::debug!("setting clipboard image (PNG {})", crate::files::human(png.len() as u64));
    #[cfg(target_os = "linux")]
    if linux::wayland() {
        return linux::write(linux::Kind::Png, png);
    }
    let Some((w, h, rgba)) = decode_png(png) else {
        log::warn!("received image isn't a readable PNG");
        return false;
    };
    let img = arboard::ImageData { width: w as usize, height: h as usize, bytes: rgba.into() };
    if matches!(with_board(|b| b.set_image(img.clone())), Some(Ok(()))) {
        return true;
    }
    BOARD.with(|b| *b.borrow_mut() = None);
    matches!(with_board(|b| b.set_image(img)), Some(Ok(())))
}

#[allow(dead_code)]
fn encode_png(w: u32, h: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        let mut wr = enc.write_header().ok()?;
        wr.write_image_data(rgba).ok()?;
    }
    Some(out)
}

/// PNG -> (width, height, RGBA8).
#[allow(dead_code)]
fn decode_png(png: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut dec = png::Decoder::new(std::io::Cursor::new(png));
    dec.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = dec.read_info().ok()?;
    // A few bytes of PNG can claim to be millions of pixels each way: don't
    // set aside memory for more than any real screenshot (64 megapixels).
    let (w, h) = (reader.info().width as u64, reader.info().height as u64);
    if w * h > 64_000_000 {
        log::warn!("ignoring a {w}x{h} clipboard image: too large");
        return None;
    }
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => buf.chunks(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
        png::ColorType::GrayscaleAlpha => buf.chunks(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
        png::ColorType::Grayscale => buf.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        _ => return None,
    };
    Some((info.width, info.height, rgba))
}

#[cfg(test)]
mod image_tests {
    use super::*;

    #[test]
    fn png_round_trip() {
        let (w, h) = (3u32, 2u32);
        let rgba: Vec<u8> = (0..w * h * 4).map(|i| (i * 7 % 256) as u8).collect();
        let png = encode_png(w, h, &rgba).unwrap();
        assert_eq!(&png[1..4], b"PNG");
        assert_eq!(decode_png(&png).unwrap(), (w, h, rgba));
    }
}

// ---------------------------------------------------------------------------
// File lists
// ---------------------------------------------------------------------------

/// Files on the clipboard (as a file manager's Copy leaves them).
pub fn get_files() -> Option<Vec<PathBuf>> {
    let files = get_files_inner();
    if let Some(f) = &files {
        log::debug!("clipboard holds {} file(s): {:?}", f.len(), f.iter().take(5).collect::<Vec<_>>());
    }
    files
}

fn get_files_inner() -> Option<Vec<PathBuf>> {
    #[cfg(windows)]
    return crate::win32::clipboard_files();
    #[cfg(target_os = "linux")]
    return linux::get_files();
    #[cfg(target_os = "macos")]
    return crate::mac_files::clipboard_files();
    #[allow(unreachable_code)]
    None
}

/// Put files on the clipboard so the file manager's Paste copies them.
/// Returns the text form that was set (used to avoid echoing it as text).
pub fn set_files(paths: &[PathBuf]) -> Option<String> {
    log::debug!("putting {} file(s) on the clipboard: {:?}", paths.len(), paths.iter().take(5).collect::<Vec<_>>());
    let r = set_files_inner(paths);
    if r.is_none() {
        log::warn!("couldn't put files on the clipboard");
    }
    r
}

fn set_files_inner(paths: &[PathBuf]) -> Option<String> {
    #[cfg(windows)]
    return crate::win32::set_clipboard_files(paths).then(String::new);
    #[cfg(target_os = "linux")]
    return linux::set_files(paths);
    #[cfg(target_os = "macos")]
    return crate::mac_files::set_clipboard_files(paths).then(|| get().unwrap_or_default());
    #[allow(unreachable_code)]
    {
        let _ = paths;
        None
    }
}

/// Detects whether a Copy that we trigger actually put files on the clipboard,
/// and afterwards puts back what the user had: the Copy is only how we learn
/// what was being dragged, it must not change this computer's clipboard.
#[cfg_attr(target_os = "macos", allow(dead_code))] // a Mac reads the drag pasteboard instead
pub struct Probe {
    #[cfg(windows)]
    seq: u32,
    saved_text: Option<String>,
    saved_files: Option<Vec<PathBuf>>,
    /// A copied picture (PNG), when there were neither files nor text.
    saved_image: Option<Vec<u8>>,
    /// Our marker is on the clipboard: what replaces it is new.
    #[cfg(not(windows))]
    marked: bool,
}

#[cfg(not(windows))]
#[cfg_attr(target_os = "macos", allow(dead_code))]
const SENTINEL: &str = "\u{2063}edgehop-probe";

#[cfg_attr(target_os = "macos", allow(dead_code))]
impl Probe {
    /// Call just before injecting Ctrl+C.
    pub fn start() -> Probe {
        let saved_files = get_files();
        let saved_text = if saved_files.is_some() { None } else { get() };
        // A screenshot or copied picture must survive this too.
        let saved_image = if saved_files.is_some() || saved_text.is_some() { None } else { get_image_png() };
        #[cfg(windows)]
        {
            Probe { seq: unsafe { crate::win32::GetClipboardSequenceNumber() }, saved_text, saved_files, saved_image }
        }
        #[cfg(not(windows))]
        {
            // No change counter on Linux: park a marker so stale files aren't mistaken for new ones.
            let saved_text = saved_text.filter(|t| t != SENTINEL);
            let marked = set(SENTINEL);
            Probe { saved_text, saved_files, saved_image, marked }
        }
    }

    /// Wait (up to ~1 s) for the Copy to land; returns the files if it copied files.
    pub fn files(&self) -> Option<Vec<PathBuf>> {
        #[cfg(not(windows))]
        if !self.marked {
            return None; // files copied earlier would pass for the dragged ones
        }
        for _ in 0..25 {
            std::thread::sleep(std::time::Duration::from_millis(40));
            #[cfg(windows)]
            let changed = unsafe { crate::win32::GetClipboardSequenceNumber() } != self.seq;
            #[cfg(not(windows))]
            let changed = get().as_deref().map(str::trim) != Some(SENTINEL);
            if changed {
                // Give the file manager a moment to finish publishing every format.
                std::thread::sleep(std::time::Duration::from_millis(60));
                return get_files();
            }
        }
        None
    }

    /// Put back what the user had before our Copy.
    pub fn restore(self) {
        if let Some(files) = self.saved_files {
            set_files(&files);
        } else if let Some(text) = self.saved_text {
            set(&text);
        } else if let Some(png) = self.saved_image {
            set_image_png(&png);
        } else {
            // It was empty: not our marker, and not the files our Copy put
            // there (they'd be offered to the other computer as "copied").
            #[cfg(target_os = "linux")]
            if linux::clear() {
                return;
            }
            set("");
        }
    }
}

// ---------------------------------------------------------------------------
#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum Kind {
        Text,
        Png,
        Files,
    }

    /// How this Wayland desktop lets a background program at the clipboard.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Way {
        /// Its data-control protocol: no window, no focus.
        Native,
        /// It has none (GNOME): wl-paste and wl-copy, focus and all.
        Tools,
        No,
    }

    fn way() -> Way {
        use wl_clipboard_rs::paste::{get_mime_types, ClipboardType, Error, Seat};
        static WAY: Mutex<Option<Way>> = Mutex::new(None);
        if std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return Way::No;
        }
        let mut known = WAY.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(w) = *known {
            return w;
        }
        let tools = || if on_path("wl-paste") { Way::Tools } else { Way::No };
        let w = match in_time("look at the clipboard", || get_mime_types(ClipboardType::Regular, Seat::Unspecified)) {
            Some(Ok(_)) | Some(Err(Error::ClipboardEmpty | Error::NoSeats | Error::NoMimeType)) => Way::Native,
            Some(Err(Error::MissingProtocol { .. })) => tools(),
            // Nothing to conclude from a desktop that's starting or stopping.
            Some(Err(e)) => {
                log::debug!("clipboard: {e}");
                return tools();
            }
            None => return tools(),
        };
        log::info!(
            "clipboard: {}",
            match w {
                Way::Native => "directly, through the desktop's clipboard protocol",
                Way::Tools => "through wl-clipboard (this desktop has no protocol for it)",
                Way::No => "through X11",
            }
        );
        *known = Some(w);
        w
    }

    pub fn wayland() -> bool {
        way() != Way::No
    }

    /// Programs can take forever to hand over what they copied: wait this
    /// long, then leave that thread to its fate (and don't collect many).
    fn in_time<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        static WAITING: AtomicUsize = AtomicUsize::new(0);
        if WAITING.load(Ordering::Relaxed) >= 8 {
            log::warn!("couldn't {what}: too many earlier tries are still waiting");
            return None;
        }
        WAITING.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
            WAITING.fetch_sub(1, Ordering::Relaxed);
            if let Ok(r) = r {
                let _ = tx.send(r);
            }
        });
        let r = rx.recv_timeout(Duration::from_millis(1500));
        if r.is_err() {
            log::warn!("couldn't {what} within 1.5 s; gave up");
        }
        r.ok()
    }

    /// What's on the clipboard, as this kind of thing (at most `max` bytes).
    pub fn read(kind: Kind, max: usize) -> Option<Vec<u8>> {
        use wl_clipboard_rs::paste::{get_contents, ClipboardType, Error, MimeType, Seat};
        if way() == Way::Tools {
            return match kind {
                Kind::Text => capture_max("wl-paste", &["--no-newline", "--type", "text"], max),
                Kind::Files => capture_max("wl-paste", &["--no-newline", "--type", "text/uri-list"], max),
                Kind::Png => {
                    let types = capture("wl-paste", &["--list-types"])?;
                    String::from_utf8_lossy(&types).lines().any(|l| l.trim() == "image/png").then_some(())?;
                    capture_max("wl-paste", &["--type", "image/png"], max)
                }
            };
        }
        let r = in_time("read the clipboard", move || {
            let mime = match kind {
                Kind::Text => MimeType::Text,
                Kind::Png => MimeType::Specific("image/png"),
                Kind::Files => MimeType::Specific("text/uri-list"),
            };
            let (pipe, _) = get_contents(ClipboardType::Regular, Seat::Unspecified, mime)?;
            let mut data = Vec::new();
            let _ = pipe.take(max as u64).read_to_end(&mut data);
            Ok::<_, Error>(data)
        })?;
        match r {
            Ok(data) => Some(data),
            Err(Error::ClipboardEmpty | Error::NoMimeType) => None, // nothing of that kind
            Err(e) => {
                log::warn!("couldn't read the clipboard: {e}");
                None
            }
        }
    }

    /// Put this on the clipboard; we keep handing it out until something else
    /// is copied.
    pub fn write(kind: Kind, data: &[u8]) -> bool {
        use wl_clipboard_rs::copy::{MimeSource, MimeType, Options, Source};
        if way() == Way::Tools {
            return match kind {
                Kind::Text => feed("wl-copy", &[], data),
                Kind::Png => feed("wl-copy", &["--type", "image/png"], data),
                Kind::Files => feed("wl-copy", &["--type", "text/uri-list"], data),
            };
        }
        let bytes = |d: &[u8]| Source::Bytes(d.to_vec().into_boxed_slice());
        let as_type = |t: &str, d: &[u8]| MimeSource { source: bytes(d), mime_type: MimeType::Specific(t.into()) };
        let sources = match kind {
            Kind::Text => vec![MimeSource { source: bytes(data), mime_type: MimeType::Text }],
            Kind::Png => vec![as_type("image/png", data)],
            // The second is what GNOME's and some other file managers look for.
            Kind::Files => {
                let list = String::from_utf8_lossy(data);
                let gnome = format!("copy\n{}", list.lines().collect::<Vec<_>>().join("\n"));
                vec![as_type("text/uri-list", data), as_type("x-special/gnome-copied-files", gnome.as_bytes())]
            }
        };
        match in_time("set the clipboard", move || Options::new().copy_multi(sources)) {
            Some(Ok(())) => true,
            Some(Err(e)) => {
                log::warn!("couldn't set the clipboard: {e}");
                false
            }
            None => false,
        }
    }

    pub fn clear() -> bool {
        use wl_clipboard_rs::copy::{clear, ClipboardType, Seat};
        way() == Way::Native && matches!(in_time("clear the clipboard", || clear(ClipboardType::Regular, Seat::All)), Some(Ok(())))
    }

    /// Run a command and capture stdout (read concurrently so big output can't stall it).
    fn capture(cmd: &str, args: &[&str]) -> Option<Vec<u8>> {
        capture_max(cmd, args, MAX_LEN)
    }

    fn capture_max(cmd: &str, args: &[&str], max: usize) -> Option<Vec<u8>> {
        let mut child = Command::new(cmd).args(args).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
        let mut out = child.stdout.take()?;
        let reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out.by_ref().take(max as u64).read_to_end(&mut buf);
            buf
        });
        let start = Instant::now();
        let ok = loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        // Normal when the clipboard has no data of that type.
                        log::debug!("{cmd} {args:?} exited with {status}");
                    }
                    break status.success();
                }
                Ok(None) if start.elapsed() < Duration::from_millis(1500) => std::thread::sleep(Duration::from_millis(5)),
                _ => {
                    log::warn!("{cmd} {args:?} didn't finish in 1.5 s; gave up");
                    let _ = child.kill();
                    let _ = child.wait();
                    break false;
                }
            }
        };
        let buf = reader.join().ok()?;
        ok.then_some(buf)
    }

    fn feed(cmd: &str, args: &[&str], data: &[u8]) -> bool {
        let child = Command::new(cmd).args(args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => {
                log::warn!("couldn't run {cmd}: {e} (is it installed?)");
                return false;
            }
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(data);
        }
        // wl-copy normally hands the data to a background copy of itself and
        // exits at once. If it can't take the clipboard (e.g. the screen is
        // locked) it waits forever — never let that block us.
        let start = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        log::warn!("{cmd} {args:?} exited with {status}");
                    }
                    return status.success();
                }
                Ok(None) if start.elapsed() < Duration::from_secs(2) => std::thread::sleep(Duration::from_millis(10)),
                _ => {
                    log::warn!("{cmd} didn't finish in 2 s (screen locked?); clipboard not updated");
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
            }
        }
    }

    fn uri_encode(path: &std::path::Path) -> String {
        use std::os::unix::ffi::OsStrExt;
        let mut s = String::from("file://");
        for &b in path.as_os_str().as_bytes() {
            if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
                s.push(b as char);
            } else {
                s.push_str(&format!("%{b:02X}"));
            }
        }
        s
    }

    fn uri_decode(uri: &str) -> Option<PathBuf> {
        use std::os::unix::ffi::OsStringExt;
        let rest = uri.strip_prefix("file://")?;
        let rest = rest.strip_prefix("localhost").unwrap_or(rest);
        let b = rest.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'%' && i + 2 < b.len() {
                if let Ok(v) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).ok()?, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
            out.push(b[i]);
            i += 1;
        }
        Some(PathBuf::from(std::ffi::OsString::from_vec(out)))
    }

    pub fn get_files() -> Option<Vec<PathBuf>> {
        let raw = if wayland() {
            read(Kind::Files, MAX_LEN)?
        } else if on_path("xclip") {
            capture("xclip", &["-selection", "clipboard", "-t", "text/uri-list", "-o"])?
        } else {
            return None;
        };
        let text = String::from_utf8_lossy(&raw);
        let files: Vec<PathBuf> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .filter_map(uri_decode)
            .filter(|p| p.exists())
            .collect();
        (!files.is_empty()).then_some(files)
    }

    pub fn set_files(paths: &[PathBuf]) -> Option<String> {
        let list: String = paths.iter().map(|p| uri_encode(p) + "\r\n").collect();
        let done = if wayland() {
            write(Kind::Files, list.as_bytes())
        } else if on_path("xclip") {
            feed("xclip", &["-selection", "clipboard", "-t", "text/uri-list", "-i"], list.as_bytes())
        } else {
            false
        };
        if !done {
            return None;
        }
        Some(list)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn uri_round_trip() {
            let p = PathBuf::from("/home/j/My Files/ünï #1.txt");
            let u = uri_encode(&p);
            assert!(u.starts_with("file:///home/j/My%20Files/"));
            assert_eq!(uri_decode(&u).unwrap(), p);
        }

        /// On a real Wayland desktop: everything we share, there and back.
        /// `cargo test wayland_clipboard -- --ignored` (replaces what's copied).
        #[test]
        #[ignore]
        fn wayland_clipboard_round_trip() {
            assert!(way() == Way::Native, "this desktop should be spoken to directly");
            for n in 0..10 {
                let text = format!("round {n}: naïve 日本語");
                assert!(super::super::set(&text));
                assert_eq!(super::super::get().as_deref(), Some(text.as_str()));
                assert!(get_files().is_none() && super::super::get_image_png().is_none());
            }
            let png = crate::icon::png(64);
            assert!(super::super::set_image_png(&png));
            assert_eq!(super::super::get_image_png().as_deref(), Some(&png[..]));
            assert!(super::super::get().is_none(), "an image isn't text");
            let file = std::env::temp_dir().join("edgehop clipboard test.txt");
            std::fs::write(&file, "x").unwrap();
            assert!(set_files(&[file.clone()]).is_some());
            assert_eq!(get_files(), Some(vec![file]));
            assert!(clear());
            assert!(super::super::get().is_none());
        }
    }
}
