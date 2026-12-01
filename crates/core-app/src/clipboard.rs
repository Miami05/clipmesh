//! The real system clipboard: reads, writes (passwords marked "do not keep"),
//! and the password-manager detection from [`crate::sensitive`].

use core_clip::Clipboard;

use crate::sensitive;

/// The real system clipboard (text only).
pub struct SystemClipboard {
    cb: arboard::Clipboard,
    /// Which app the current clip was copied in (Apple Passwords adds no marker).
    source: sensitive::SourceTracker,
    /// Hash of the last password received from a peer, so it can be cleared when
    /// sync stops even if the 30 s timer did not run out yet.
    secret: Option<blake3::Hash>,
}

impl SystemClipboard {
    /// The app the current clip was copied in, if known (macOS).
    pub fn source_app(&self) -> Option<&str> {
        self.source.app()
    }

    /// Opens the system clipboard.
    pub fn open() -> anyhow::Result<Self> {
        let cb = arboard::Clipboard::new()
            .map_err(|e| anyhow::anyhow!("cannot open the clipboard: {e}"))?;
        Ok(Self {
            cb,
            source: sensitive::SourceTracker::default(),
            secret: None,
        })
    }

    /// Writes `text`, retrying while another app (e.g. a Windows clipboard
    /// manager) holds the clipboard for a moment. `secret` marks it so clipboard
    /// history, cloud clipboard and clipboard managers skip it.
    fn write(&mut self, text: &str, secret: bool) -> anyhow::Result<()> {
        let mut last_err = None;
        for attempt in 0..5u64 {
            match set_marked(self.cb.set(), secret).text(text.to_owned()) {
                Ok(()) => {
                    // Hash what the clipboard really holds (Windows cuts at NUL),
                    // so the clean-up on exit recognises it.
                    self.secret = secret.then(|| {
                        let now = self.cb.get_text().unwrap_or_else(|_| text.to_owned());
                        blake3::hash(now.as_bytes())
                    });
                    return Ok(());
                }
                Err(arboard::Error::ClipboardOccupied) => {
                    last_err = Some(arboard::Error::ClipboardOccupied);
                    std::thread::sleep(std::time::Duration::from_millis(50 * (attempt + 1)));
                }
                Err(e) => return Err(anyhow::anyhow!("cannot write the clipboard: {e}")),
            }
        }
        Err(anyhow::anyhow!(
            "cannot write the clipboard: {}",
            last_err.map(|e| e.to_string()).unwrap_or_default()
        ))
    }

    /// Clears a received password that is still on the clipboard (sync stopping).
    /// Retries a few times while another app holds the clipboard.
    pub fn wipe_secret(&mut self) {
        let Some(h) = self.secret else { return };
        for attempt in 0..5u64 {
            let token = sensitive::change_token();
            match self.cb.get_text() {
                Ok(t) if blake3::hash(t.as_bytes()) == h => {}
                Ok(_) | Err(arboard::Error::ContentNotAvailable) => {
                    self.secret = None; // replaced or emptied
                    return;
                }
                Err(_) => {
                    std::thread::sleep(std::time::Duration::from_millis(100 * (attempt + 1)));
                    continue;
                }
            }
            if sensitive::change_token() != token {
                continue; // a new copy arrived: look again
            }
            if self.cb.clear().is_ok() {
                self.secret = None;
                eprintln!("cleared the received password from the clipboard");
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100 * (attempt + 1)));
        }
        eprintln!("could not clear the received password - clear the clipboard yourself");
    }
}

/// Adds the platform's "do not keep this" markers to a clipboard write.
fn set_marked(set: arboard::Set<'_>, secret: bool) -> arboard::Set<'_> {
    if !secret {
        return set;
    }
    #[cfg(windows)]
    {
        use arboard::SetExtWindows;
        set.exclude_from_history()
            .exclude_from_cloud()
            .exclude_from_monitoring()
    }
    #[cfg(target_os = "macos")]
    {
        use arboard::SetExtApple;
        set.exclude_from_history()
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use arboard::SetExtLinux;
        set.exclude_from_history()
    }
}

impl Clipboard for SystemClipboard {
    fn is_sensitive(&mut self) -> bool {
        // Both checks always run, so the tracker sees every change.
        let marked = sensitive::current_clip_is_sensitive();
        let from_password_app = self
            .source
            .update(sensitive::change_token(), sensitive::frontmost_app);
        marked || from_password_app
    }

    fn change_token(&mut self) -> Option<u64> {
        sensitive::change_token()
    }

    fn get_text(&mut self) -> anyhow::Result<Option<String>> {
        match self.cb.get_text() {
            Ok(t) => Ok(Some(t)),
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(e) => Err(anyhow::anyhow!("cannot read the clipboard: {e}")),
        }
    }

    fn set_text(&mut self, text: &str) -> anyhow::Result<()> {
        self.write(text, false)
    }

    fn set_secret(&mut self, text: &str) -> anyhow::Result<()> {
        self.write(text, true)
    }

    fn clear(&mut self) -> anyhow::Result<()> {
        // Forget the password only once it is really gone, so the exit wipe can
        // still try if this fails.
        self.cb
            .clear()
            .map_err(|e| anyhow::anyhow!("cannot clear the clipboard: {e}"))?;
        self.secret = None;
        Ok(())
    }
}
