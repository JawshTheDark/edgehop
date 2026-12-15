//! Application messages carried inside the encrypted Noise channel.
use crate::transfer::Manifest;
use serde::{Deserialize, Serialize};

/// 4: big messages may come in parts; `Welcome` says the server's version.
pub const PROTOCOL_VERSION: u32 = 4;

/// Shared clipboard content.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "kind")]
pub enum Clip {
    Text { text: String },
    /// A PNG image, base64-encoded (screenshots, snips, copied pictures).
    Image { png: String },
    /// Files or folders copied in a file manager. Only the list travels here;
    /// the contents are pulled over parallel data connections when needed.
    Files { manifest: Manifest },
}

/// Mouse buttons on the wire.
pub const BTN_LEFT: u8 = 1;
pub const BTN_RIGHT: u8 = 2;
pub const BTN_MIDDLE: u8 = 3;
pub const BTN_BACK: u8 = 4;
pub const BTN_FORWARD: u8 = 5;

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "t")]
pub enum ToServer {
    Hello {
        name: String,
        width: i32,
        height: i32,
        os: String,
        version: u32,
    },
    Clipboard {
        text: String,
    },
    ClipboardImage {
        png: String,
    },
    Pong,
    /// This computer's recent log (answer to `GetLogs`).
    Logs {
        text: String,
    },
    /// Reply to `FilesGrab`: what was being dragged here (empty = not files).
    FilesGrabbed {
        files: Vec<String>,
    },
    /// First message on a file-transfer data connection (instead of Hello).
    DataHello {
        id: u64,
    },
    /// Files copied on this client (sent when the mouse leaves it).
    ClipboardFiles {
        manifest: Manifest,
    },
    /// Files dragged from this client and dropped on the server.
    DropOffer {
        manifest: Manifest,
    },
    /// One part of a big message (see outgoing.rs).
    Part {
        id: u32,
        last: bool,
        data: String,
    },
}

/// Coordinates are pixels in the client's own screen space (0..width, 0..height).
/// Key codes are Linux evdev codes (see keymap.rs). Wheel units are 1/120 of a notch.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "t")]
pub enum ToClient {
    PairPending { code: String },
    Welcome {
        server_name: String,
        /// 0: a server from before 0.6.3, which doesn't say.
        #[serde(default)]
        version: u32,
    },
    PairRejected,
    Enter { x: i32, y: i32 },
    Leave,
    Move { x: i32, y: i32 },
    Button { button: u8, down: bool },
    Wheel { dx: i32, dy: i32 },
    Key { code: u16, down: bool },
    Clipboard { text: String },
    ClipboardImage { png: String },
    Ping,
    /// This computer connected again (another copy of Edgehop on it): this
    /// connection is being closed in favour of the new one.
    Replaced,
    /// Log this much ("info", "debug", "trace").
    SetLogLevel { level: String },
    /// Send your recent log (for a diagnostics report).
    GetLogs,
    /// A drag is being pushed off this screen: report which files it carries.
    FilesGrab,
    /// The drag was dropped on another screen: send these files to the server.
    FilesSend { paths: Vec<String> },
    /// Files copied on the server: pull them, then put them on the clipboard.
    ClipboardFiles { manifest: Manifest },
    /// Files dragged from the server and dropped here: pull them into place.
    DropOffer { manifest: Manifest },
    /// Open `count` data connections and serve transfer `id` from the outbox.
    OpenData { id: u64, count: u8 },
    /// One part of a big message (see outgoing.rs).
    Part { id: u32, last: bool, data: String },
}

impl crate::outgoing::Wire for ToServer {
    fn part(id: u32, last: bool, data: String) -> Self {
        ToServer::Part { id, last, data }
    }
}

impl crate::outgoing::Wire for ToClient {
    fn part(id: u32, last: bool, data: String) -> Self {
        ToClient::Part { id, last, data }
    }
    fn replaced_by(&self, next: &Self) -> bool {
        matches!((self, next), (ToClient::Move { .. }, ToClient::Move { .. }))
    }
}

impl Clip {
    /// "text (12 chars)", "image (340 KB)", "files: “movie.mkv” (1.2 GB)".
    pub fn describe(&self) -> String {
        match self {
            Clip::Text { text } => format!("text ({} chars)", text.chars().count()),
            Clip::Image { png } => format!("image ({})", crate::files::human(png.len() as u64 * 3 / 4)),
            Clip::Files { manifest } => format!("files: {}", manifest.describe()),
        }
    }
}

/// A key for logs: which one only if it doesn't type anything. Logs get
/// shared, and would otherwise hold whatever was typed, passwords included.
pub fn key_name(code: u16) -> String {
    if crate::flight::types_text(code) {
        "a typing key".into()
    } else {
        format!("key {code}")
    }
}

/// How messages appear in logs: never with what was typed or copied.
pub trait Brief {
    fn brief(&self) -> String;
}

fn shorten(msg: &impl std::fmt::Debug) -> String {
    let s = format!("{msg:?}");
    match s.char_indices().nth(150) {
        Some((i, _)) if s.len() > 160 => format!("{}… ({} bytes)", &s[..i], s.len()),
        _ => s,
    }
}

impl Brief for ToClient {
    fn brief(&self) -> String {
        match self {
            ToClient::Key { code, down } => format!("{} {}", key_name(*code), if *down { "down" } else { "up" }),
            ToClient::Clipboard { text } => format!("Clipboard: text ({} chars)", text.chars().count()),
            ToClient::ClipboardImage { png } => format!("Clipboard: image ({})", crate::files::human(png.len() as u64 * 3 / 4)),
            ToClient::Part { id, last, data } => format!("part of {id} ({} bytes{})", data.len(), if *last { ", the last" } else { "" }),
            m => shorten(m),
        }
    }
}

impl Brief for ToServer {
    fn brief(&self) -> String {
        match self {
            ToServer::Clipboard { text } => format!("Clipboard: text ({} chars)", text.chars().count()),
            ToServer::ClipboardImage { png } => format!("Clipboard: image ({})", crate::files::human(png.len() as u64 * 3 / 4)),
            ToServer::Logs { text } => format!("Logs ({} lines)", text.lines().count()),
            ToServer::Part { id, last, data } => format!("part of {id} ({} bytes{})", data.len(), if *last { ", the last" } else { "" }),
            m => shorten(m),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logs_never_show_what_was_typed_or_copied() {
        for code in 1..=255u16 {
            let shown = ToClient::Key { code, down: true }.brief();
            assert_eq!(shown.contains(&code.to_string()), !crate::flight::types_text(code), "{shown}");
        }
        assert!(!ToClient::Clipboard { text: "hunter2".into() }.brief().contains("hunter2"));
        assert!(!ToServer::Clipboard { text: "hunter2".into() }.brief().contains("hunter2"));
        assert!(!ToClient::Part { id: 1, last: true, data: "hunter2".into() }.brief().contains("hunter2"));
    }

    #[test]
    fn messages_from_older_versions_still_read() {
        let w: ToClient = serde_json::from_str(r#"{"t":"Welcome","server_name":"pc"}"#).unwrap();
        assert!(matches!(w, ToClient::Welcome { version: 0, .. }));
    }
}
