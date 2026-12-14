use anyhow::Result;
use std::io::Write;
use std::path::PathBuf;
use trace_pipeline::{LinkWarningKind, NativeLinkReport, SnapshotLink, SnapshotLinkReport};

pub(crate) fn run(
    inputs: Vec<PathBuf>,
    output: Option<PathBuf>,
    cxx: Option<PathBuf>,
    ecma: Option<PathBuf>,
    bundle: Option<PathBuf>,
    verbose: bool,
) -> Result<()> {
    if let (Some(cxx), Some(ecma), Some(bundle)) = (cxx, ecma, bundle) {
        let report = SnapshotLink::Mixed {
            cxx: &cxx,
            ecma: &ecma,
            output: &bundle,
            version: crate::build_info::TRACE_VERSION,
        }
        .run()?;
        let SnapshotLinkReport::Mixed {
            paths,
            registration_sites,
            coverage: [ani, napi],
            diagnostics,
        } = report
        else {
            unreachable!("mixed link plan produces a mixed report");
        };
        eprintln!("ANI: {ani}\nNAPI: {napi}");
        eprintln!(
            "linked {registration_sites} registration sites, {} diagnostics (bundle: {})",
            diagnostics.len(),
            paths.meta.display()
        );
        if verbose {
            for message in diagnostics {
                eprintln!("  {message}");
            }
        }
        return Ok(());
    }

    let output = output.unwrap_or_else(|| PathBuf::from("unified.db"));
    eprintln!(
        "trace merge: merging {} database(s) into {}...",
        inputs.len(),
        output.display()
    );
    let report = SnapshotLink::Native {
        inputs: &inputs,
        output: &output,
    }
    .run()?;
    let SnapshotLinkReport::Native(report) = report else {
        unreachable!("native link plan produces a native report");
    };
    render_native_report(report, &output, verbose)
}

fn render_native_report(
    report: NativeLinkReport,
    output: &std::path::Path,
    verbose: bool,
) -> Result<()> {
    let mut stderr = std::io::stderr().lock();
    render_warnings(&report, verbose, &mut stderr)?;
    drop(stderr);

    eprintln!(
        "\nmerge complete: \
         {} databases -> {} \
         ({} files, {} functions [{} defined, {} decls], {} call edges \
         [{} cross-repo resolved, {} unresolved external, {} ambiguous, {} IPC bridges and {} member calls reconstructed])",
        report.input_dbs.len(),
        output.display(),
        report.files_total,
        report.functions_total,
        report.functions_defined,
        report.functions_declarations,
        report.call_edges_total,
        report.cross_repo_calls_resolved,
        report.external_calls_unresolved,
        report.ambiguous_calls,
        report.ipc_bridges_added,
        report.member_calls_added,
    );

    Ok(())
}

/// Print link diagnostics to `out`, grouped by kind. Collision details are
/// always shown; unresolved/weak details need `--verbose`.
fn render_warnings(
    report: &NativeLinkReport,
    verbose: bool,
    out: &mut impl Write,
) -> std::io::Result<()> {
    if report.warnings.is_empty() {
        return Ok(());
    }

    let mut collisions = Vec::new();
    let mut unresolved = Vec::new();
    let mut weak_overrides = Vec::new();
    let mut duplicates = Vec::new();
    let mut without_contexts = Vec::new();
    let mut without_sequencing = Vec::new();
    let mut without_linking = Vec::new();

    for w in &report.warnings {
        match w.kind {
            LinkWarningKind::MultipleDefinitions => collisions.push(w),
            LinkWarningKind::UnresolvedExternal => unresolved.push(w),
            LinkWarningKind::WeakOverride => weak_overrides.push(w),
            LinkWarningKind::DuplicateInput => duplicates.push(w),
            LinkWarningKind::MissingExecutionContexts => without_contexts.push(w),
            LinkWarningKind::MissingSequencing => without_sequencing.push(w),
            LinkWarningKind::MissingLinkingFacts => without_linking.push(w),
        }
    }

    writeln!(
        out,
        "\nwarning: merge diagnostics: {} collision(s), {} unresolved external symbol(s), {} weak override(s)",
        collisions.len(),
        unresolved.len(),
        weak_overrides.len()
    )?;

    // Always display multiple definition collisions in full: they are critical ODR / linking conflicts.
    if !collisions.is_empty() {
        writeln!(out, "  Collisions (multiple strong definitions):")?;
        for (i, w) in collisions.iter().enumerate() {
            writeln!(out, "    {}. [collision] {}", i + 1, w.message)?;
        }
    }

    for w in &duplicates {
        writeln!(out, "    [duplicate-input] {}", w.message)?;
    }
    for w in &without_linking {
        writeln!(out, "    [no-linking-facts] {}", w.message)?;
    }
    for w in &without_contexts {
        writeln!(out, "    [no-execution-contexts] {}", w.message)?;
    }
    for w in &without_sequencing {
        writeln!(out, "    [no-sequencing] {}", w.message)?;
    }

    if verbose {
        if !unresolved.is_empty() {
            writeln!(out, "  Unresolved external functions:")?;
            for (i, w) in unresolved.iter().enumerate() {
                writeln!(out, "    {}. [unresolved] {}", i + 1, w.message)?;
            }
        }
        if !weak_overrides.is_empty() {
            writeln!(out, "  Weak symbol overrides:")?;
            for (i, w) in weak_overrides.iter().enumerate() {
                writeln!(out, "    {}. [weak-override] {}", i + 1, w.message)?;
            }
        }
    } else if !unresolved.is_empty() || !weak_overrides.is_empty() {
        writeln!(
            out,
            "  (pass --verbose to see detailed locations for all {} diagnostics)",
            report.warnings.len()
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use trace_pipeline::{NativeLinkReport, NativeLinkWarning};

    fn warning(kind: LinkWarningKind, message: &str) -> NativeLinkWarning {
        NativeLinkWarning {
            kind,
            message: message.to_string(),
            symbol: None,
            file_id: None,
            line: 0,
        }
    }

    fn mixed_report() -> NativeLinkReport {
        NativeLinkReport {
            warnings: vec![
                warning(LinkWarningKind::MultipleDefinitions, "collision one"),
                warning(LinkWarningKind::MultipleDefinitions, "collision two"),
                warning(LinkWarningKind::UnresolvedExternal, "missing callee"),
                warning(LinkWarningKind::WeakOverride, "weak wins"),
                warning(LinkWarningKind::DuplicateInput, "same input twice"),
                warning(LinkWarningKind::MissingExecutionContexts, "old export"),
                warning(LinkWarningKind::MissingSequencing, "no sequencing"),
                warning(LinkWarningKind::MissingLinkingFacts, "no linking facts"),
            ],
            ..NativeLinkReport::default()
        }
    }

    fn rendered(report: &NativeLinkReport, verbose: bool) -> String {
        let mut out = Vec::new();
        render_warnings(report, verbose, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn warnings_report_each_kind_and_hide_details_without_verbose() {
        let report = mixed_report();
        let text = rendered(&report, false);

        assert!(text.starts_with(
            "\nwarning: merge diagnostics: 2 collision(s), 1 unresolved external symbol(s), 1 weak override(s)"
        ));
        assert!(text.contains("  Collisions (multiple strong definitions):"));
        assert!(text.contains("    1. [collision] collision one"));
        assert!(text.contains("    2. [collision] collision two"));
        assert!(text.contains("    [duplicate-input] same input twice"));
        assert!(text.contains("    [no-linking-facts] no linking facts"));
        assert!(text.contains("    [no-execution-contexts] old export"));
        assert!(text.contains("    [no-sequencing] no sequencing"));
        assert!(text.contains("  (pass --verbose to see detailed locations for all 8 diagnostics)"));
        assert!(!text.contains("[unresolved]"));
        assert!(!text.contains("[weak-override]"));
    }

    #[test]
    fn verbose_warnings_include_unresolved_and_weak_details() {
        let text = rendered(&mixed_report(), true);

        assert!(text.contains("  Unresolved external functions:"));
        assert!(text.contains("    1. [unresolved] missing callee"));
        assert!(text.contains("  Weak symbol overrides:"));
        assert!(text.contains("    1. [weak-override] weak wins"));
        assert!(!text.contains("pass --verbose"));
    }

    #[test]
    fn no_warnings_render_nothing() {
        assert_eq!(rendered(&NativeLinkReport::default(), false), "");
    }
}
