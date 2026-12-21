//! JavaScript, TypeScript and ArkTS frontend for trace.
//!
//! Parses ECMA sources with `tree-sitter-arkts`, lowers functions, classes,
//! imports/exports and call sites into a satellite [`trace_ir::Program`], and
//! keeps the ECMA-specific facts in [`EcmaFacts`]. The shared C/C++ core does
//! not contain ECMA payloads; the pipeline carries both halves in a
//! satellite output.
//!
//! See [`docs/ECMA.md`](../../docs/ECMA.md).

mod collect;
mod discover;
mod facts;
mod lower;
mod model;
mod normalize;
mod resolve;

pub use discover::{discover_ecma_files, is_ecma_path, language_of, ECMA_EXTENSIONS};
pub use facts::*;

use std::path::Path;
use trace_ir::Program;

/// How much of an ArkTS `struct` component body to lower.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiMode {
    /// Lower methods and event-handler closures, but not ArkUI component
    /// construction or modifier calls.
    #[default]
    Methods,
    /// Skip `struct` declarations entirely.
    Skip,
}

/// Options for one ECMA indexing run.
#[derive(Debug, Clone, Default)]
pub struct EcmaOptions {
    /// Additional directories that contain API declaration modules
    /// (`@ohos.*`, `application.*`, ...).
    pub api_roots: Vec<std::path::PathBuf>,
    /// Require canonical input paths to stay inside the target directory.
    pub require_local_inputs: bool,
    pub ui: UiMode,
    /// Worker count for parallel per-file parsing; 0 means serial when called
    /// directly, while the pipeline fills it from its configured jobs.
    pub jobs: usize,
}

/// The ECMA satellite handoff: a common `Program` plus ECMA-only facts.
#[derive(Debug)]
pub struct EcmaOutput {
    pub program: Program,
    pub facts: EcmaFacts,
}

impl EcmaOutput {
    pub fn into_parts(self) -> (Program, EcmaFacts) {
        (self.program, self.facts)
    }
}

/// Build a satellite program from every ECMA source under `root`.
pub fn build_program(root: &Path, opts: &EcmaOptions) -> Result<EcmaOutput, String> {
    lower::build_program(root, opts)
}
