//! Devices around you: every clipmesh device announces itself on the local
//! network (mDNS, service `_clipmesh._udp.local`) and listens for the others.
//!
//! Only device keys (and addresses) are announced, no names: iroh would also
//! publish extra data to its public lookup service. Being "nearby" proves
//! nothing: who may sync is still decided by pairing. A network that blocks
//! multicast just shows nobody nearby; paired devices still connect over the
//! relay.
//!
//! The mDNS library can stop listening for good without telling anyone (on
//! Windows, one oversized packet on the network is enough), so the listener is
//! rebuilt every minute, with a short overlap so the list does not flicker.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::anyhow;
use iroh::EndpointId;
use iroh::address_lookup::{
    AddressLookup, EndpointData, Error as AddressLookupError, Item as AddressLookupItem,
};
use iroh_mdns_address_lookup::{DiscoveryEvent, MdnsAddressLookup};
use n0_future::StreamExt;
use n0_future::boxed::BoxStream;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::node::Node;

/// mDNS service name: only clipmesh devices see each other, not other iroh apps.
pub const SERVICE: &str = "clipmesh";
/// The listener is replaced this often (heals a listener that died silently).
const REBUILD: Duration = Duration::from_secs(60);
/// After a rebuild, devices the old listener saw count until the new one had
/// time to hear them again.
const WARM_UP: Duration = Duration::from_secs(5);
/// A device that went quiet still counts as nearby this long (Wi-Fi hiccups).
const GRACE: Duration = Duration::from_secs(10);

/// The clipmesh devices currently seen on the local network (without this one).
/// Stops watching when dropped.
pub struct Nearby {
    rx: watch::Receiver<BTreeSet<EndpointId>>,
    task: tokio::task::JoinHandle<()>,
}

impl Nearby {
    /// A live view of the set; `changed()` fires when a device appears or leaves.
    pub fn watch(&self) -> watch::Receiver<BTreeSet<EndpointId>> {
        self.rx.clone()
    }
}

impl Drop for Nearby {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Who is nearby, with a grace period for devices that just went quiet and a
/// carry-over from the previous listener while a new one warms up.
#[derive(Default)]
pub struct Seen {
    here: BTreeSet<EndpointId>,
    gone: BTreeMap<EndpointId, Instant>,
    carry: BTreeSet<EndpointId>,
    carry_until: Option<Instant>,
}

impl Seen {
    /// The listener reported `id`.
    pub fn discovered(&mut self, id: EndpointId) {
        self.gone.remove(&id);
        self.here.insert(id);
    }

    /// The listener says `id` went away (it still counts for [`GRACE`]).
    pub fn expired(&mut self, id: EndpointId, now: Instant) {
        if self.here.remove(&id) {
            self.gone.insert(id, now);
        }
    }

    /// A new listener starts empty: keep showing what the old one saw for a bit.
    pub fn restart(&mut self, now: Instant) {
        self.carry = self.now(now);
        self.carry_until = Some(now + WARM_UP);
        self.here.clear();
    }

    /// The set to show at `now`.
    pub fn now(&self, now: Instant) -> BTreeSet<EndpointId> {
        let mut out = self.here.clone();
        out.extend(
            self.gone
                .iter()
                .filter(|(_, t)| now.duration_since(**t) < GRACE)
                .map(|(id, _)| *id),
        );
        if self.carry_until.is_some_and(|t| now < t) {
            out.extend(self.carry.iter().copied());
        }
        out
    }
}

/// The mDNS announcer as the endpoint sees it: registered once, while the
/// instance inside is replaced every [`REBUILD`] (the endpoint's address lookup
/// list has no way to remove a single service). The endpoint hands its current
/// addresses to `publish`; they are passed on to each new instance.
#[derive(Debug, Default)]
struct Announcer {
    inner: Mutex<Option<MdnsAddressLookup>>,
    data: Mutex<Option<EndpointData>>,
}

impl Announcer {
    fn replace(&self, new: MdnsAddressLookup) {
        if let Some(data) = lock(&self.data).as_ref() {
            new.publish(data);
        }
        *lock(&self.inner) = Some(new);
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl AddressLookup for Announcer {
    fn publish(&self, data: &EndpointData) {
        *lock(&self.data) = Some(data.clone());
        if let Some(inner) = lock(&self.inner).as_ref() {
            inner.publish(data);
        }
    }

    fn resolve(
        &self,
        endpoint_id: EndpointId,
    ) -> Option<BoxStream<Result<AddressLookupItem, AddressLookupError>>> {
        lock(&self.inner).as_ref()?.resolve(endpoint_id)
    }
}

impl Node {
    /// Starts local-network discovery. With `announce`, this device is visible
    /// to the others too (and they learn its local addresses, so a paired device
    /// connects directly, even without internet). Without it, it only looks.
    pub fn nearby(&self, announce: bool) -> anyhow::Result<Nearby> {
        let me = self.endpoint_id();
        let announcer = if announce {
            let a = Arc::new(Announcer::default());
            a.replace(build(me, true)?);
            self.ep
                .address_lookup()
                .map_err(|e| anyhow!("local network discovery is not available: {e}"))?
                .add(a.clone());
            Some(a)
        } else {
            None
        };
        // A silent listener of its own for the device list: the announcer hides
        // "discovered" events for a device it is looking up (e.g. dialling).
        // Built here, so a failure is reported at once.
        let first = build(me, false)?;
        let (tx, rx) = watch::channel(BTreeSet::new());
        let task = tokio::spawn(listen(me, announcer, first, tx));
        Ok(Nearby { rx, task })
    }
}

fn build(me: EndpointId, announce: bool) -> anyhow::Result<MdnsAddressLookup> {
    MdnsAddressLookup::builder()
        .service_name(SERVICE)
        .advertise(announce)
        .build(me)
        .map_err(|e| anyhow!("local network discovery is not available: {e}"))
}

/// Runs listeners one after another (each for [`REBUILD`]), replaces the
/// announcer at the same pace, and keeps `tx` up to date.
async fn listen(
    me: EndpointId,
    announcer: Option<Arc<Announcer>>,
    first: MdnsAddressLookup,
    tx: watch::Sender<BTreeSet<EndpointId>>,
) {
    let mut seen = Seen::default();
    let mut next = Some(first);
    loop {
        let listener = match next.take() {
            Some(l) => l,
            None => match build(me, false) {
                Ok(l) => l,
                Err(_) => {
                    tokio::time::sleep(REBUILD).await;
                    continue;
                }
            },
        };
        let mut events = listener.subscribe().await;
        let rebuild_at = Instant::now() + REBUILD;
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                event = events.next() => match event {
                    Some(DiscoveryEvent::Discovered { endpoint_info, .. }) => {
                        if endpoint_info.endpoint_id != me {
                            seen.discovered(endpoint_info.endpoint_id);
                        }
                    }
                    Some(DiscoveryEvent::Expired { endpoint_id }) => {
                        seen.expired(endpoint_id, Instant::now());
                    }
                    Some(_) => {}
                    None => break,
                },
                // Grace periods and the warm-up end without an event.
                _ = tick.tick() => {}
                _ = tokio::time::sleep_until(rebuild_at) => break,
            }
            let shown = seen.now(Instant::now());
            tx.send_if_modified(|s| {
                let changed = *s != shown;
                *s = shown;
                changed
            });
        }
        // Fresh instances (a dead one heals here). The new announcer starts
        // before the old one stops, so this device never goes quiet.
        if let Some(a) = &announcer
            && let Ok(new) = build(me, true)
        {
            a.replace(new);
        }
        next = build(me, false).ok();
        seen.restart(Instant::now());
        drop(listener);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> EndpointId {
        iroh::SecretKey::from_bytes(&[n; 32]).public()
    }

    #[test]
    fn a_device_that_goes_quiet_counts_for_the_grace_period() {
        let t0 = Instant::now();
        let mut s = Seen::default();
        s.discovered(id(1));
        s.expired(id(1), t0);
        assert!(s.now(t0 + Duration::from_secs(5)).contains(&id(1)));
        assert!(!s.now(t0 + GRACE + Duration::from_secs(1)).contains(&id(1)));
        // Back before the grace ran out: simply here again.
        s.discovered(id(1));
        assert!(s.now(t0 + GRACE * 3).contains(&id(1)));
    }

    #[test]
    fn a_rebuild_does_not_flicker_and_then_forgets_who_left() {
        let t0 = Instant::now();
        let mut s = Seen::default();
        s.discovered(id(1));
        s.discovered(id(2));
        s.restart(t0);
        // The new listener has heard only device 1 so far.
        s.discovered(id(1));
        let during = s.now(t0 + Duration::from_secs(1));
        assert!(during.contains(&id(1)) && during.contains(&id(2)));
        let after = s.now(t0 + WARM_UP + Duration::from_secs(1));
        assert!(after.contains(&id(1)) && !after.contains(&id(2)));
    }

    #[test]
    fn expiry_of_an_unknown_device_is_ignored() {
        let t0 = Instant::now();
        let mut s = Seen::default();
        s.expired(id(3), t0);
        assert!(s.now(t0).is_empty());
    }
}
