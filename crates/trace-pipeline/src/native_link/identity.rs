//! Persistent identities for unchanged native snapshots. See docs/ANALYSIS.md,
//! "Stable merged call-edge IDs" for the format and scope of the contract.

use anyhow::{bail, Context, Result};
use rusqlite::Connection;
use rustc_hash::FxHashMap;
use sha2::{Digest, Sha256};

#[derive(Clone, Copy)]
pub(super) enum Domain {
    Input,
    CallEdge,
    LocalFunction,
    CallSite,
    LinkingOrigin,
    Target,
    SourceFunction,
}

impl Domain {
    fn tag(self) -> &'static [u8] {
        match self {
            Self::Input => b"native-link/input-v2",
            Self::CallEdge => b"native-link/call-edge-v2",
            Self::LocalFunction => b"native-link/local-function-v2",
            Self::CallSite => b"native-link/call-site-v2",
            Self::LinkingOrigin => b"native-link/linking-origin-v2",
            Self::Target => b"native-link/target-v2",
            Self::SourceFunction => b"native-link/source-function-v2",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Identity([u8; 32]);

impl Identity {
    pub(super) fn hash(domain: Domain, parts: &[&[u8]]) -> Self {
        let mut hash = Sha256::new();
        for part in std::iter::once(domain.tag()).chain(parts.iter().copied()) {
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part);
        }
        Self(hash.finalize().into())
    }

    pub(super) fn input(database: trace_db::DatabaseIdentity) -> Self {
        Self::hash(Domain::Input, &[database.as_bytes()])
    }

    pub(super) fn local(self, kind: Domain, id: i64) -> Self {
        Self::hash(kind, &[self.bytes(), &id.to_be_bytes()])
    }

    pub(super) fn bytes(&self) -> &[u8] {
        &self.0
    }

    pub(super) fn edge(caller: Self, callee: Self, site: Option<Self>) -> Self {
        Self::hash(
            Domain::CallEdge,
            &[
                caller.bytes(),
                callee.bytes(),
                site.as_ref().map_or(&[], Self::bytes),
            ],
        )
    }

    pub(super) fn edge_id(self) -> i64 {
        i64::from_be_bytes(self.0[..8].try_into().unwrap()) & i64::MAX
    }
}

pub(super) fn read(
    conn: &Connection,
    table: &str,
    column: &str,
) -> Result<FxHashMap<i64, Identity>> {
    let mut stmt = conn.prepare(&format!("SELECT {column}, identity FROM {table}"))?;
    let mut rows = stmt.query([])?;
    let mut identities = FxHashMap::default();
    while let Some(row) = rows.next()? {
        let id = row.get(0)?;
        let bytes: Vec<u8> = row.get(1)?;
        let bytes = bytes.try_into().map_err(|bytes: Vec<u8>| {
            anyhow::anyhow!(
                "{table} row {id} has {} identity bytes; expected 32",
                bytes.len()
            )
        })?;
        if identities.insert(id, Identity(bytes)).is_some() {
            bail!("duplicate {table} identity for row {id}");
        }
    }
    Ok(identities)
}

pub(super) fn inherited(
    metadata: Option<&FxHashMap<i64, Identity>>,
    id: i64,
) -> Result<Option<Identity>> {
    metadata
        .map(|m| {
            m.get(&id)
                .copied()
                .with_context(|| format!("missing stable identity for row {id}"))
        })
        .transpose()
}

/// Never probe for another numeric ID on collision: the answer would depend
/// on the other inputs. An identical identity denotes the same retained edge.
pub(super) fn register(seen: &mut FxHashMap<i64, Identity>, identity: Identity) -> Result<bool> {
    let id = identity.edge_id();
    if let Some(previous) = seen.get(&id) {
        if previous != &identity {
            bail!("stable call-edge ID collision at {id}; output was not published");
        }
        return Ok(false);
    }
    seen.insert(id, identity);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_two_ids_match_the_published_encoding() {
        // Fixed vectors keep future refactors from silently renumbering IDs.
        let input = Identity::hash(Domain::Input, &[&[7; 32]]);
        let caller = input.local(Domain::LocalFunction, 1);
        let callee = input.local(Domain::LocalFunction, 2);
        let site = input.local(Domain::CallSite, 3);
        assert_eq!(
            Identity::edge(caller, callee, Some(site)).edge_id(),
            1_210_374_681_037_502_628
        );
        assert_eq!(
            Identity::edge(caller, callee, None).edge_id(),
            1_802_671_972_414_354_877
        );
    }

    #[test]
    fn collisions_fail_in_both_orders_and_duplicates_keep_the_id() {
        let a = Identity([0; 32]);
        let mut b = a;
        b.0[31] = 1;
        for (first, second) in [(a, b), (b, a)] {
            let mut seen = FxHashMap::default();
            assert!(register(&mut seen, first).unwrap());
            assert!(!register(&mut seen, first).unwrap());
            assert!(register(&mut seen, second)
                .unwrap_err()
                .to_string()
                .contains("collision"));
        }
    }
}
