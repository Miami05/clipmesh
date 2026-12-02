//! Devices around you: every clipmesh device announces itself on the local
//! network (mDNS, service `_clipmesh._udp.local`) and listens for the others.
//!
//! Only device keys are announced (no names: iroh would also publish extra data
//! to its public lookup service). Being "nearby" proves nothing: who may sync is
//! still decided by pairing. A network that blocks multicast just shows nobody
//! nearby; paired devices still connect over the relay.

use std::collections::BTreeSet;

use anyhow::anyhow;
use iroh::EndpointId;
use iroh_mdns_address_lookup::{DiscoveryEvent, MdnsAddressLookup};
use n0_future::StreamExt;
use tokio::sync::watch;

use crate::node::Node;

/// mDNS service name: only clipmesh devices see each other, not other iroh apps.
pub const SERVICE: &str = "clipmesh";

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

impl Node {
    /// Starts local-network discovery. With `announce`, this device is visible
    /// to the others too (and they learn its local addresses, so a paired device
    /// connects directly, even without internet). Without it, it only looks.
    pub fn nearby(&self, announce: bool) -> anyhow::Result<Nearby> {
        let me = self.endpoint_id();
        let mdns = MdnsAddressLookup::builder()
            .service_name(SERVICE)
            .advertise(announce)
            .build(me)
            .map_err(|e| anyhow!("local network discovery is not available: {e}"))?;
        self.ep
            .address_lookup()
            .map_err(|e| anyhow!("local network discovery is not available: {e}"))?
            .add(mdns.clone());
        let (tx, rx) = watch::channel(BTreeSet::new());
        let task = tokio::spawn(async move {
            let mut events = mdns.subscribe().await;
            while let Some(event) = events.next().await {
                match event {
                    DiscoveryEvent::Discovered { endpoint_info, .. } => {
                        let id = endpoint_info.endpoint_id;
                        if id != me {
                            tx.send_if_modified(|s| s.insert(id));
                        }
                    }
                    DiscoveryEvent::Expired { endpoint_id } => {
                        tx.send_if_modified(|s| s.remove(&endpoint_id));
                    }
                    _ => {}
                }
            }
        });
        Ok(Nearby { rx, task })
    }
}
