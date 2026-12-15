//! The client's clipboard, on one thread: changes land in the order they
//! happened, nothing slow holds up input, and what's sent to the sharing
//! computer is only what really changed here.
use crate::files;
use crate::outgoing::Outgoing;
use crate::proto::{Clip, ToServer};
use crate::transfer::{self, Manifest};
use std::path::PathBuf;
use std::sync::mpsc;

pub enum Job {
    /// Copied on another computer.
    Set(Clip),
    /// Files that have arrived here, from this offer (None: a drag's, which
    /// may have come with nothing copied).
    SetFiles(Vec<PathBuf>, Option<Manifest>),
    /// The mouse left: send what was copied here since last time.
    Share { to: Outgoing<ToServer>, me: String },
}

/// What's on this computer's clipboard, as far as anyone has already been told.
#[derive(Default)]
struct Known {
    clip: Option<Clip>,
}

impl Known {
    /// Does `now` need sending?
    fn is_news(&self, now: &Clip) -> bool {
        match (&self.clip, now) {
            (Some(Clip::Text { text: a }), Clip::Text { text: b }) => a.trim() != b.trim(),
            (known, now) => known.as_ref() != Some(now),
        }
    }
}

pub fn start() -> mpsc::Sender<Job> {
    let (tx, rx) = mpsc::channel::<Job>();
    let _ = std::thread::Builder::new().name("clipboard".into()).spawn(move || {
        let mut known = Known::default();
        for job in rx {
            crate::recovery::guard("clipboard worker", || run(job, &mut known));
        }
    });
    tx
}

fn run(job: Job, known: &mut Known) {
    match job {
        Job::Set(clip) => {
            let done = match &clip {
                Clip::Text { text } => crate::clipboard::set(text),
                Clip::Image { png } => files::unb64(png).is_some_and(|b| crate::clipboard::set_image_png(&b)),
                Clip::Files { .. } => false, // those come as SetFiles, once they're here
            };
            settle(known, clip, done);
        }
        Job::SetFiles(paths, manifest) => {
            let done = crate::clipboard::set_files(&paths).is_some();
            if done {
                transfer::mark_received(&paths);
            }
            if let Some(manifest) = manifest {
                settle(known, Clip::Files { manifest }, done);
            }
        }
        Job::Share { to, me } => {
            let Some(now) = read(&me) else { return };
            log::debug!("clipboard here: {}", now.describe());
            if !known.is_news(&now) {
                log::debug!("clipboard unchanged since last time; not sending");
                return;
            }
            known.clip = Some(now.clone());
            to.send_big(match now {
                Clip::Text { text } => ToServer::Clipboard { text },
                Clip::Image { png } => ToServer::ClipboardImage { png },
                Clip::Files { manifest } => ToServer::ClipboardFiles { manifest },
            });
        }
    }
}

/// After trying to put `clip` here. If that failed, what's still here is
/// older than what was copied over there: remember it as old, or it would be
/// sent back as if it had just been copied, over the newer one.
fn settle(known: &mut Known, clip: Clip, done: bool) {
    if done {
        known.clip = Some(clip);
    } else {
        log::warn!("couldn't put {} on this computer's clipboard", clip.describe());
        if let Some(old) = read("") {
            known.clip = Some(old);
        }
    }
}

fn read(me: &str) -> Option<Clip> {
    if let Some(paths) = crate::clipboard::get_files() {
        if transfer::is_received(&paths) {
            return None; // files we received: nothing new to send back
        }
        return match transfer::outbox().offer(me, &paths) {
            Ok(manifest) => Some(Clip::Files { manifest }),
            Err(e) => {
                log::warn!("couldn't read the copied files: {e}");
                None
            }
        };
    }
    match crate::clipboard::get().filter(|t| !t.trim().is_empty()) {
        Some(t) if t.contains("edgehop-probe") => None,
        Some(text) => Some(Clip::Text { text }),
        None => crate::clipboard::get_image_png().map(|p| Clip::Image { png: files::b64(&p) }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(t: &str) -> Clip {
        Clip::Text { text: t.into() }
    }

    #[test]
    fn only_news_is_sent() {
        let mut k = Known::default();
        assert!(k.is_news(&text("a")));
        k.clip = Some(text("a"));
        assert!(!k.is_news(&text("a")) && !k.is_news(&text("a\n")), "a tool may add or drop a line end");
        assert!(k.is_news(&text("b")));
        assert!(k.is_news(&Clip::Image { png: "x".into() }));
    }
}
