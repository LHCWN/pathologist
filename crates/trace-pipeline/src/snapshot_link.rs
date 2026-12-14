//! Link independently analyzed SQLite snapshots.

use crate::{
    link_facts, native_link::link_native_snapshots, AniBridge, BridgeKind, BridgeLinks, BridgeSpec,
    NapiBridge, NativeLinkReport,
};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use trace_db::{export_snapshot_bundle, read_bridge_facts, BundleBridge, BundleLinks, BundlePaths};

/// The inputs and publication mode of a snapshot linking run.
pub enum SnapshotLink<'a> {
    Native {
        inputs: &'a [PathBuf],
        output: &'a Path,
    },
    Mixed {
        cxx: &'a Path,
        ecma: &'a Path,
        output: &'a Path,
        version: &'a str,
    },
}

pub enum SnapshotLinkReport {
    Native(NativeLinkReport),
    Mixed {
        paths: BundlePaths,
        registration_sites: usize,
        coverage: [crate::BridgeCoverage; 2],
        diagnostics: Vec<String>,
    },
}

impl SnapshotLink<'_> {
    pub fn run(self) -> Result<SnapshotLinkReport> {
        match self {
            Self::Native { inputs, output } => {
                link_native_snapshots(inputs, output).map(SnapshotLinkReport::Native)
            }
            Self::Mixed {
                cxx,
                ecma,
                output,
                version,
            } => link_mixed(cxx, ecma, output, version),
        }
    }
}

/// Project shared matcher results into catalog export rows.
pub fn bundle_bridges<'a>(ani: &'a [AniBridge], napi: &'a [NapiBridge]) -> Vec<BundleBridge<'a>> {
    ani.iter()
        .map(|bridge| BundleBridge {
            kind: "ani",
            caller: bridge.arkts,
            callee: bridge.cxx,
            caller_key: &bridge.arkts_key,
            callee_key: &bridge.cxx_key,
            registration: bridge.registration,
            owner: &bridge.owner,
            signature: bridge.signature.as_deref(),
        })
        .chain(napi.iter().map(|bridge| BundleBridge {
            kind: "napi",
            caller: bridge.ecma,
            callee: bridge.cxx,
            caller_key: &bridge.ecma_key,
            callee_key: &bridge.cxx_key,
            registration: bridge.registration,
            owner: &bridge.module,
            signature: None,
        }))
        .collect()
}

fn link_mixed(cxx: &Path, ecma: &Path, output: &Path, version: &str) -> Result<SnapshotLinkReport> {
    let (cxx_identity, native) = read_bridge_facts(cxx)?;
    let (ecma_identity, managed) = read_bridge_facts(ecma)?;
    let native = serde_json::from_str(&native).context("read native bridge facts")?;
    let managed = serde_json::from_str(&managed).context("read ECMA bridge facts")?;
    let passes = BridgeKind::IMPLEMENTED.map(BridgeSpec::new);
    let BridgeLinks { ani, napi } = link_facts(&native, &managed, &passes)?;
    let bridges = bundle_bridges(&ani.bridges, &napi.bridges);
    let diagnostics: Vec<_> = ani
        .diagnostics
        .into_iter()
        .chain(napi.diagnostics)
        .collect();
    let paths = export_snapshot_bundle(
        (cxx, cxx_identity),
        (ecma, ecma_identity),
        output,
        version,
        BundleLinks {
            passes: &BridgeKind::IMPLEMENTED.map(BridgeKind::name),
            bridges: &bridges,
            diagnostics: &diagnostics,
        },
    )?;
    Ok(SnapshotLinkReport::Mixed {
        paths,
        registration_sites: bridges.len(),
        coverage: [ani.coverage, napi.coverage],
        diagnostics,
    })
}
