//! core-clip — clipboard model for clipmesh: the `Clipboard` abstraction, a loop
//! guard that stops clips bouncing between devices, and the sync loop.

use std::sync::{Arc, Mutex};

pub mod sync;

/// Name of this crate.
pub const CRATE_NAME: &str = "core-clip";

/// A system clipboard (text only for now).
pub trait Clipboard {
    /// Current text on the clipboard; `None` if empty or not text.
    fn get_text(&mut self) -> anyhow::Result<Option<String>>;
    /// Replaces the clipboard with `text`.
    fn set_text(&mut self, text: &str) -> anyhow::Result<()>;
    /// True if the current clip is marked sensitive (password managers mark their
    /// copies). Sensitive clips are never sent.
    fn is_sensitive(&mut self) -> bool {
        false
    }
    /// A number that changes whenever the clipboard changes; `None` if unknown.
    fn change_token(&mut self) -> Option<u64> {
        None
    }
    /// Writes a password received from a peer, marked so that clipboard history,
    /// cloud clipboard and clipboard managers leave it alone.
    fn set_secret(&mut self, text: &str) -> anyhow::Result<()> {
        self.set_text(text)
    }
    /// Empties the clipboard.
    fn clear(&mut self) -> anyhow::Result<()> {
        self.set_text("")
    }
}

impl<T: Clipboard + ?Sized> Clipboard for &mut T {
    fn set_secret(&mut self, text: &str) -> anyhow::Result<()> {
        (**self).set_secret(text)
    }
    fn clear(&mut self) -> anyhow::Result<()> {
        (**self).clear()
    }
    fn change_token(&mut self) -> Option<u64> {
        (**self).change_token()
    }
    fn get_text(&mut self) -> anyhow::Result<Option<String>> {
        (**self).get_text()
    }
    fn set_text(&mut self, text: &str) -> anyhow::Result<()> {
        (**self).set_text(text)
    }
    fn is_sensitive(&mut self) -> bool {
        (**self).is_sensitive()
    }
}

/// In-memory clipboard for tests. Clones share the same contents.
#[derive(Clone, Default)]
pub struct MemClipboard {
    inner: Arc<Mutex<Option<String>>>,
    sensitive: Arc<std::sync::atomic::AtomicBool>,
    /// Counts every write, like the OS change counters.
    changes: Arc<std::sync::atomic::AtomicU64>,
}

impl MemClipboard {
    /// Marks the current contents as sensitive (like a password manager would).
    pub fn set_sensitive(&self, on: bool) {
        self.sensitive
            .store(on, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Clipboard for MemClipboard {
    fn is_sensitive(&mut self) -> bool {
        self.sensitive.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn change_token(&mut self) -> Option<u64> {
        Some(self.changes.load(std::sync::atomic::Ordering::SeqCst))
    }

    fn set_secret(&mut self, text: &str) -> anyhow::Result<()> {
        self.set_text(text)?;
        self.set_sensitive(true);
        Ok(())
    }

    fn clear(&mut self) -> anyhow::Result<()> {
        *self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("clipboard lock poisoned"))? = None;
        self.set_sensitive(false);
        self.changes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    fn get_text(&mut self) -> anyhow::Result<Option<String>> {
        Ok(self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("clipboard lock poisoned"))?
            .clone())
    }

    fn set_text(&mut self, text: &str) -> anyhow::Result<()> {
        *self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("clipboard lock poisoned"))? = Some(text.to_owned());
        self.changes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

/// Remembers the last clip seen (local or remote) by hash, so that the same text is
/// sent only once and a clip received from a peer is never sent back.
///
/// With the clipboard's change token, copying the same text *again* counts as a
/// new copy (the other device may have replaced or cleared it meanwhile), but
/// only for a text this device really sent: a clip received from a peer is never
/// sent back, and one that was only seeded (there at start, or copied while
/// paused) never leaves because some app rewrote the clipboard.
#[derive(Default)]
pub struct LoopGuard {
    last: Option<blake3::Hash>,
    /// `last` was sent (or deliberately held back as a password) by this device,
    /// so copying it again counts as a new copy.
    sent: bool,
    /// The last text this device handled as a password. It is always treated as
    /// one again, even if a later rewrite of the clipboard lost its marker.
    secret: Option<blake3::Hash>,
    /// The clipboard's change token when `last` was last confirmed.
    token: Option<u64>,
}

impl LoopGuard {
    /// Call with the current local clipboard text. Returns true if it is a new local
    /// copy that should be sent to peers.
    pub fn local_change(&mut self, text: &str) -> bool {
        if text.is_empty() {
            return false;
        }
        let h = blake3::hash(text.as_bytes());
        if self.last == Some(h) {
            return false;
        }
        self.last = Some(h);
        self.sent = false;
        true
    }

    /// Records `text` as sent to the peer (see [`LoopGuard::sync_token`]).
    pub fn sent(&mut self, text: &str) {
        self.local_change(text);
        self.sent = !text.is_empty();
    }

    /// Records `text` as a password this device sent or held back: copying it
    /// again counts as a new copy, and it is always handled as a password.
    pub fn handled_secret(&mut self, text: &str) {
        self.sent(text);
        if !text.is_empty() {
            self.secret = Some(blake3::hash(text.as_bytes()));
        }
    }

    /// True if `text` is the last text this device handled as a password.
    pub fn was_secret(&self, text: &str) -> bool {
        !text.is_empty() && self.secret == Some(blake3::hash(text.as_bytes()))
    }

    /// Marks what is on the clipboard now as seen without sending it (at start
    /// and after a pause), with its change token. A clip received from a peer
    /// keeps that mark, so it is never sent back.
    pub fn seed(&mut self, text: &str, token: Option<u64>) {
        let h = blake3::hash(text.as_bytes());
        if self.last != Some(h) {
            self.last = (!text.is_empty()).then_some(h);
            self.sent = false;
        }
        self.token = token;
    }

    /// Records the clipboard's change token for what is on it now (after a write
    /// or a seed), so that only a later change counts as a copy.
    pub fn set_token(&mut self, token: Option<u64>) {
        if token.is_some() {
            self.token = token;
        }
    }

    /// Call on every look at the clipboard with its text and change token. If the
    /// user copied the text this device last sent again (the token moved), it
    /// counts as new.
    pub fn sync_token(&mut self, text: &str, token: Option<u64>) {
        let Some(t) = token else { return };
        if let Some(old) = self.token
            && old != t
            && self.sent
            && self.last == Some(blake3::hash(text.as_bytes()))
        {
            self.last = None;
        }
        self.token = Some(t);
    }

    /// True if `text` would count as a new local copy (does not record it).
    pub fn is_new(&self, text: &str) -> bool {
        !text.is_empty() && self.last != Some(blake3::hash(text.as_bytes()))
    }

    /// Call right after writing a clip received from a peer to the local clipboard,
    /// with what the clipboard now actually holds (it may differ from what was sent).
    pub fn applied_remote(&mut self, text: &str) {
        self.last = Some(blake3::hash(text.as_bytes()));
        self.sent = false;
    }

    /// Call when the clipboard is seen empty or holding non-text, so that copying the
    /// same text again later counts as a new copy.
    pub fn reset(&mut self) {
        self.last = None;
        self.sent = false;
        self.token = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_name_matches() {
        assert_eq!(CRATE_NAME, "core-clip");
    }

    #[test]
    fn new_copy_is_sent() {
        let mut g = LoopGuard::default();
        assert!(g.local_change("a"));
        assert!(g.local_change("b"));
    }

    #[test]
    fn same_copy_twice_sent_once() {
        let mut g = LoopGuard::default();
        assert!(g.local_change("a"));
        assert!(!g.local_change("a"));
    }

    #[test]
    fn remote_clip_is_not_echoed() {
        let mut g = LoopGuard::default();
        g.applied_remote("from peer");
        assert!(!g.local_change("from peer"));
        assert!(g.local_change("typed locally"));
    }

    #[test]
    fn same_text_after_clear_is_sent_again() {
        let mut g = LoopGuard::default();
        assert!(g.local_change("a"));
        g.reset();
        assert!(g.local_change("a"));
    }

    #[test]
    fn copying_the_same_text_again_counts_as_new() {
        let mut g = LoopGuard::default();
        g.sync_token("a", Some(1));
        assert!(g.is_new("a"));
        g.sent("a");
        // Same look again: nothing new.
        g.sync_token("a", Some(1));
        assert!(!g.is_new("a"));
        // Copied again: the token moved.
        g.sync_token("a", Some(2));
        assert!(g.is_new("a"));
        g.sent("a");
        // Without a token, only the text counts.
        g.sync_token("a", None);
        assert!(!g.is_new("a"));
    }

    #[test]
    fn a_received_clip_is_not_sent_back_when_the_token_moves() {
        let mut g = LoopGuard::default();
        g.applied_remote("from peer");
        g.set_token(Some(5));
        g.sync_token("from peer", Some(6));
        assert!(!g.local_change("from peer"));
    }

    #[test]
    fn a_seed_keeps_a_received_clip_marked_as_received() {
        let mut g = LoopGuard::default();
        g.applied_remote("from peer");
        g.set_token(Some(1));
        // Resume after a pause: the received clip is still on the clipboard.
        g.seed("from peer", Some(1));
        g.sync_token("from peer", Some(2));
        assert!(!g.local_change("from peer"), "never sent back");
        // A seeded text (there at start, or copied while paused) never leaves
        // because the token moved; once really sent, a re-copy goes out again.
        let mut g = LoopGuard::default();
        g.seed("mine", Some(1));
        g.sync_token("mine", Some(2));
        assert!(
            !g.is_new("mine"),
            "an app rewrote it, nobody copied it to send"
        );
        g.sent("other");
        g.sync_token("other", Some(3));
        g.sync_token("other", Some(4));
        assert!(g.is_new("other"));
    }

    #[test]
    fn a_password_stays_a_password() {
        let mut g = LoopGuard::default();
        g.handled_secret("pw");
        assert!(g.was_secret("pw"));
        assert!(!g.was_secret("other"));
        // Copied again (token moved): new, and still a password.
        g.set_token(Some(1));
        g.sync_token("pw", Some(2));
        assert!(g.is_new("pw"));
        g.reset();
        assert!(
            g.was_secret("pw"),
            "kept even when the clipboard was emptied"
        );
    }

    #[test]
    fn empty_text_is_ignored() {
        let mut g = LoopGuard::default();
        assert!(!g.local_change(""));
    }

    #[test]
    fn mem_clipboard_clones_share_contents() {
        let mut a = MemClipboard::default();
        let mut b = a.clone();
        assert_eq!(a.get_text().unwrap(), None);
        b.set_text("x").unwrap();
        assert_eq!(a.get_text().unwrap().as_deref(), Some("x"));
    }
}
