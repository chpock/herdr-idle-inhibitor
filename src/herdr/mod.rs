mod address;
pub mod discovery;
pub mod protocol;

/// Starting a monitor requires a positive reply for this installation.
/// Unlike periodic monitoring, only a transport failure allows a fallback.
pub(crate) async fn verify_start(r: &discovery::Registration) -> anyhow::Result<()> {
    use address::Peer;
    use futures_util::{StreamExt, stream::FuturesOrdered};
    use protocol::Failure;
    use std::time::Duration;

    let caller = Peer {
        address: r.endpoint.clone(),
        identity: r.socket_id,
        session: String::new(),
    };
    let transient =
        |e: &Failure| matches!(e, Failure::Absent | Failure::Unavailable | Failure::Timeout);
    let mut result = protocol::installation_at(&caller).await;
    if result.as_ref().is_err_and(transient) {
        tokio::time::sleep(Duration::from_secs(1)).await;
        result = protocol::installation_at(&caller).await;
    }
    // A transport failure alone cannot authorize startup. Only then consult
    // siblings, without giving a newly-bound caller socket a second identity.
    // Discovery is bounded to two seconds and each plugin.list to one. Run
    // sibling checks together so even seven silent peers cost one timeout.
    if result.as_ref().is_err_and(transient) {
        let mut seen = std::collections::BTreeSet::from([caller.address]);
        let peers = r
            .running_endpoints()
            .await?
            .into_iter()
            .map(|(address, _)| address)
            .filter(|address| seen.insert(address.clone()))
            .take(protocol::PEER_ATTEMPTS - 1)
            .map(Peer::capture)
            .collect::<Vec<_>>();
        // Consume replies in discovery order: a fast positive must not override
        // a preceding disable, removal, malformed response or API rejection.
        let mut checks: FuturesOrdered<_> = peers.iter().map(protocol::installation_at).collect();
        while let Some(reply) = checks.next().await {
            result = reply;
            if !result.as_ref().is_err_and(transient) {
                break;
            }
        }
    }
    let plugin = result.map_err(|_| anyhow::anyhow!("cannot verify plugin enablement"))?;
    anyhow::ensure!(
        plugin.is_some_and(|p| p.enabled && p.path == r.plugin_root),
        "plugin disabled, absent or no longer installed here"
    );
    Ok(())
}

// Serde also accepts positional arrays for derived structs. Herdr uses named
// fields: ["t", "working"] cannot stand in for an agent object. Forward only
// maps, without buffering unrelated fields in a separate JSON tree.
struct Object<T>(T);

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for Object<T> {
    fn deserialize<D: serde::Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        use serde::de::{MapAccess, Visitor, value::MapAccessDeserializer};
        use std::marker::PhantomData;

        struct NamedFields<T>(PhantomData<T>);
        impl<'de, T: serde::Deserialize<'de>> Visitor<'de> for NamedFields<T> {
            type Value = Object<T>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Object)
            }
        }
        input.deserialize_map(NamedFields(PhantomData))
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod transport_tests;
