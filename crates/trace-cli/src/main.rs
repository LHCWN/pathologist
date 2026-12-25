#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::ffi::OsStr;
use std::path::PathBuf;
use std::time::Instant;
use trace_analysis::{AnalyzeOptions, ResolutionKind};
use trace_db::{
    basename, export_bundle, export_ecma_with_bridge_facts, export_linked_bundle,
    export_to_sqlite_with_bridge_facts, open_db, BundleExportOptions, BundleLinks,
    EcmaExportOptions, ExportOptions, NativeBridgeEvidence,
};
use trace_pipeline::{
    AnalysisSpec, BridgeKind, BridgeSpec, CxxAnalysis, EcmaAnalysisOptions, EcmaBridgeFacts,
    LanguageId as SelectedLanguage, Pipeline, PipelineConfig,
};
use trace_preproc::PreprocessOptions;

mod build_info;
mod missing_headers;
mod snapshot_link;

#[cfg(test)]
#[path = "../build_support.rs"]
mod build_support;

#[derive(Parser)]
#[command(
    name = "trace",
    version = build_info::TRACE_VERSION,
    about = "Call graph and pointer analysis for C/C++, JavaScript, TypeScript, and ArkTS"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Commands {
    /// Analyze source files and write results to SQLite.
    #[command(group(clap::ArgGroup::new("compiler_discovery")
        .args(["compiler_predefines", "system_includes", "canonical_system_headers"]).multiple(true)))]
    Analyze {
        /// Source tree or ECMA source file.
        target: PathBuf,
        /// Output SQLite database path.
        #[arg(short, long, default_value = "trace.db")]
        output: PathBuf,
        /// Languages to analyze: `cxx`, `ecma` (aliases: `arkts`, `js`, `ts`), or a comma-separated list.
        #[arg(
            long,
            value_delimiter = ',',
            default_value = "cxx",
            default_value_if("ecma_all", "true", "all")
        )]
        languages: Vec<String>,
        /// Write a multi-language database bundle (`trace.meta.db`,
        /// `trace.cxx.db`, `trace.ecma.db`) into DIR.
        #[arg(long, value_name = "DIR", conflicts_with = "output")]
        bundle: Option<PathBuf>,
        /// Analyze C/C++ and ECMA and enable every implemented cross-language bridge.
        #[arg(long, requires = "bundle")]
        ecma_all: bool,
        /// Link ArkTS native declarations to registered C++ implementations in a mixed bundle.
        #[arg(long, requires = "bundle")]
        link_ani: bool,
        /// Link ECMA calls to C/C++ exports registered through OpenHarmony NAPI.
        #[arg(long)]
        link_napi: bool,
        /// Embed runtime endpoint evidence in a standalone language database.
        #[arg(long, conflicts_with = "bundle")]
        emit_bridge_facts: bool,
        /// Index an additional ECMA API directory (repeatable).
        #[arg(long = "ecma-api-root", value_name = "DIR")]
        ecma_api_roots: Vec<PathBuf>,
        /// Add include search path (repeatable).
        #[arg(long = "include")]
        includes: Vec<PathBuf>,
        /// Apply proposed include roots and repeat indexing until no new root is found.
        #[arg(long)]
        apply_include_candidates: bool,
        /// Define preprocessor macro NAME or NAME=VALUE (repeatable).
        #[arg(short = 'D')]
        defines: Vec<String>,
        /// Compilation database path (default: TARGET/compile_commands.json,
        /// then TARGET/build/compile_commands.json).
        #[arg(long)]
        compile_commands: Option<PathBuf>,
        /// Reject inputs such as headers and ECMA API roots outside the target tree.
        #[arg(long)]
        require_local_inputs: bool,
        /// Query compilation-command compilers for system header paths;
        /// without commands, uses host GCC/Clang (must match the target SDK).
        #[arg(long)]
        system_includes: bool,
        /// Lower the host compiler's standard headers once, as one shared
        /// prelude, instead of per translation unit (implies
        /// --system-includes; bare-tree indexing only). One standard-library
        /// configuration serves every unit (experimental).
        #[arg(long)]
        canonical_system_headers: bool,
        /// Lower project headers once into the shared canonical header IR
        /// without replaying them in each TU preamble (implies
        /// --canonical-system-headers; experimental, trades TU-local header
        /// resolution for large-tree speed and memory).
        #[arg(long)]
        canonical_project_headers: bool,
        /// Include directly included project headers as a compact
        /// declaration/type preamble while lowering TUs in canonical-project
        /// mode (implies --canonical-project-headers; experimental).
        #[arg(long)]
        canonical_project_declarations: bool,
        /// Import allowlisted target compiler predefined macros (opt-in).
        #[arg(long)]
        compiler_predefines: bool,
        /// Fallback compiler; compilation-command drivers take precedence.
        #[arg(long, requires = "compiler_discovery")]
        compiler: Option<PathBuf>,
        /// Fallback compiler configuration argument (repeatable).
        #[arg(long, requires = "compiler", allow_hyphen_values = true)]
        compiler_arg: Vec<String>,
        /// Link commands database path (default: auto-discovery).
        #[arg(long)]
        link_commands: Option<PathBuf>,
        /// Disable the bare-tree test/mock directory partition.
        #[arg(long, conflicts_with = "test_dirs")]
        no_test_partition: bool,
        /// Replace the default test, tests, mock, mocks directory names (repeatable).
        #[arg(long = "test-dir")]
        test_dirs: Vec<String>,
        /// Number of parallel jobs for indexing (parse/lower).
        #[arg(long)]
        jobs: Option<usize>,
        /// Abort the whole analyze process after N seconds (watchdog).
        #[arg(long)]
        timeout_secs: Option<u64>,
        /// Include points-to debug table and its locations in output (also retains points-to in memory during analysis).
        #[arg(long)]
        debug_points_to: bool,
        /// Disable IPC proxy/stub bridge edge detection (enabled by default).
        #[arg(long)]
        no_ipc: bool,
        /// Export full IR detail (types, all variables, PAG locations). Default: call graph + arg-flow only.
        #[arg(long)]
        full_export: bool,
        /// Function-model TOML file (repeatable; overrides built-ins by name).
        #[arg(long = "models")]
        models: Vec<PathBuf>,
        /// Macro whose expansions are ignored during lowering (repeatable; supports wildcards like TAG_LOG*).
        #[arg(long = "ignore-macro")]
        ignore_macros: Vec<String>,
        /// Ignore standard OpenHarmony logging macros (HILOG_*, TAG_LOG*, HIVIEW_LOG*, MEDIA_*_LOG, LOGD, LOGI, LOGW, LOGE, LOGF).
        #[arg(long)]
        ignore_logging: bool,
        /// Dependency root: a tree the target builds against but that is not
        /// under analysis (repeatable). Its headers contribute declarations;
        /// its sources are never translation units and its bodies contribute
        /// no call sites or value flow.
        #[arg(long = "dep")]
        deps: Vec<PathBuf>,
        /// Explore feasible configuration variants for conditional code regions (#59).
        #[arg(long)]
        explore: bool,
        /// Maximum number of configuration variants to explore per translation unit (#59).
        #[arg(long, default_value_t = 4)]
        explore_budget: usize,
        /// Record per-function call-order graphs for `inspect sequence`
        /// (opt-in; see docs/USAGE.md, "Call sequencing").
        #[arg(long)]
        sequencing: bool,
        /// Solver work budget in worklist pops. The default scales with the
        /// PAG constraint count (800 000 + 6/constraint); 0 = unlimited.
        /// `TRACE_SOLVE_BUDGET_POPS` overrides this for experimentation.
        #[arg(long)]
        solve_budget_pops: Option<u64>,
        /// Solver wall-clock budget in seconds. Off by default; 0 = no time
        /// limit. Checked every 10 000 pops, so a run can overshoot by the
        /// checkpoint interval plus the pop in flight, and the stop point is
        /// non-deterministic across runs with different machine load.
        #[arg(long)]
        solve_budget_secs: Option<u64>,
    },
    /// Link independently analyzed snapshots into a native graph or mixed bundle.
    Merge {
        /// C/C++ SQLite snapshots to link into one cross-repository graph.
        #[arg(required_unless_present = "cxx")]
        inputs: Vec<PathBuf>,
        /// Output native graph for positional inputs [default: unified.db].
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// C/C++ database produced with --emit-bridge-facts.
        #[arg(long, requires_all = ["ecma", "bundle"], conflicts_with_all = ["inputs", "output"])]
        cxx: Option<PathBuf>,
        /// ECMA database produced with --emit-bridge-facts.
        #[arg(long, requires = "cxx")]
        ecma: Option<PathBuf>,
        /// Publish both snapshots and their catalog in this directory.
        #[arg(long, requires = "cxx")]
        bundle: Option<PathBuf>,
        /// Print detailed linking diagnostics.
        #[arg(short, long)]
        verbose: bool,
    },
    /// Inspect an existing analysis database.
    Inspect {
        /// Path to SQLite database.
        db: PathBuf,
        #[command(subcommand)]
        command: InspectCommands,
    },
}

#[derive(Subcommand)]
enum InspectCommands {
    /// Show stored analysis diagnostics (missing includes, parse issues, solver limits).
    Diagnostics {
        /// Exact pipeline stage, e.g. preprocess, parse, or analyze.
        #[arg(long)]
        stage: Option<String>,
        /// Filter by diagnostic severity.
        #[arg(long, value_parser = ["error", "warning", "info"])]
        severity: Option<String>,
        /// Only diagnostics whose source path contains this literal substring.
        #[arg(long)]
        file: Option<String>,
        /// Output format.
        #[arg(long, value_enum, default_value = "text")]
        format: DiagnosticFormat,
    },
    /// List call graph edges.
    Calls {
        /// Filter edges whose caller name equals FN or ends with `::FN`
        /// (C++ qualified methods: `--from OnEventProxy` matches
        /// `ns::Plugin::OnEventProxy`).
        #[arg(long)]
        from: Option<String>,
        /// Filter edges whose callee name equals FN or ends with `::FN`.
        #[arg(long)]
        to: Option<String>,
        /// Only edges whose call-site or callee file path contains this substring.
        /// For a synthetic edge with no call site, match its caller definition file.
        #[arg(long)]
        file: Option<String>,
        /// JSON config file listing regex patterns for function names to keep.
        /// An edge is shown when its caller or callee matches any pattern.
        #[arg(long = "callgraph-filter")]
        callgraph_filter: Option<PathBuf>,
        /// Hide edges whose caller or callee comes from a dependency root.
        #[arg(long = "exclude-deps")]
        exclude_deps: bool,
    },
    /// Call graph around the function containing FILE:LINE.
    ///
    /// A bundle catalog follows ANI and NAPI edges between its member databases.
    /// `--direction down` follows callees, `up` follows callers.
    Callgraph {
        /// Inspect the complete graph, including synthetic lambda functions.
        #[arg(long)]
        show_lambdas: bool,
        /// File path substring (e.g. basename) locating the start function.
        #[arg(long)]
        file: String,
        /// Line inside the start function (start <= line <= end).
        #[arg(long)]
        line: i64,
        /// Traversal depth limit.
        #[arg(long, default_value_t = 3)]
        depth: u32,
        /// Traversal direction: `down` (callees) or `up` (callers).
        #[arg(long, default_value = "down")]
        direction: String,
        /// Graph output format: `text`, `json`, `graphviz`, or `mermaid`.
        #[arg(long, value_enum, default_value = "text")]
        format: OutputFormat,
        /// JSON config file listing regex patterns for function names to keep.
        /// Only edges whose caller or callee matches are shown.
        #[arg(long = "callgraph-filter")]
        callgraph_filter: Option<PathBuf>,
    },
    /// Value-flow (dataflow) graph for the variable declared at FILE:LINE:COL.
    ///
    /// Lookup matches declarations; with several candidates on the line the
    /// one covering COL wins, else the nearest column is used.
    Dataflow {
        /// File path substring (e.g. basename) locating the symbol.
        #[arg(long)]
        file: String,
        /// Declaration line of the symbol.
        #[arg(long)]
        line: i64,
        /// Column of the symbol (1-based); disambiguates same-line symbols.
        #[arg(long)]
        col: i64,
        /// Traversal depth limit.
        #[arg(long, default_value_t = 3)]
        depth: u32,
        /// Traversal direction: `down` (where values flow) or `up`
        /// (where they come from).
        #[arg(long, default_value = "down")]
        direction: String,
        /// Graph output format: `text`, `json`, `graphviz`, or `mermaid`.
        #[arg(long, value_enum, default_value = "text")]
        format: OutputFormat,
    },
    /// Two-stage value slice from a variable or field access at
    /// FILE:LINE:COL, annotated with execution contexts.
    ///
    /// Stage 1 follows value flow backwards to the value's sources
    /// (allocations, addresses, globals, entry parameters); stage 2 follows
    /// it forwards from each source to its sinks. Edges where the value may
    /// change hands between threads, tasks or IPC requests are flagged as
    /// cross-context: a hint, not a proven race.
    Slice {
        /// File path substring (e.g. basename) locating the expression.
        #[arg(long)]
        file: String,
        /// Line of the variable or field access.
        #[arg(long)]
        line: i64,
        /// Column inside the identifier (1-based).
        #[arg(long)]
        col: i64,
        /// The identifier at the position, when the source file the database
        /// records cannot be read from here.
        #[arg(long)]
        name: Option<String>,
        /// Stage 1 depth limit (edges followed backwards from the start).
        #[arg(long = "up-depth", default_value_t = trace_db::SliceOptions::default().up_depth)]
        up_depth: u32,
        /// Stage 2 depth limit (edges followed forwards from each source).
        #[arg(long = "down-depth", default_value_t = trace_db::SliceOptions::default().down_depth)]
        down_depth: u32,
        /// Output format: `text` (for people) or `json` (for tools).
        #[arg(long, value_enum, default_value = "text")]
        format: OutputFormat,
    },
    /// Call chains (paths) between two functions no longer than depth.
    #[command(alias = "chains")]
    Callchain {
        /// Inspect the complete graph, including synthetic lambda functions.
        #[arg(long)]
        show_lambdas: bool,
        /// Start function name, C++ qualified suffix, or FILE:LINE (e.g. `main` or `main.c:10`).
        #[arg(long)]
        from: Option<String>,
        /// Target function name, C++ qualified suffix, or FILE:LINE (e.g. `target` or `main.c:20`).
        #[arg(long)]
        to: Option<String>,
        /// File path substring locating the start function.
        #[arg(long = "from-file")]
        from_file: Option<String>,
        /// Line inside the start function.
        #[arg(long = "from-line")]
        from_line: Option<i64>,
        /// File path substring locating the target function.
        #[arg(long = "to-file")]
        to_file: Option<String>,
        /// Line inside the target function.
        #[arg(long = "to-line")]
        to_line: Option<i64>,
        /// Maximum traversal depth (path length in call hops).
        #[arg(long, default_value_t = 5)]
        depth: u32,
        /// Traversal direction: `down` (callees) or `up` (callers).
        #[arg(long, default_value = "down")]
        direction: String,
        /// Maximum number of chains to return (0 for unlimited).
        #[arg(long, default_value_t = 100)]
        limit: usize,
        /// Graph output format: `text`, `json`, `graphviz`, or `mermaid`.
        #[arg(long, value_enum, default_value = "text")]
        format: OutputFormat,
        /// JSON config file listing regex patterns for function names to keep.
        #[arg(long = "callgraph-filter")]
        callgraph_filter: Option<PathBuf>,
    },
    /// Bounded call sequence of a function, from a call, or between two
    /// calls, from a database analysed with `--sequencing`.
    ///
    /// Callees are inlined up to `--depth`; loops stay back edges, and
    /// unknown callees, omitted bodies, recursion, thread/task starts and IPC
    /// bridges are shown as boundaries. With `--to-*`, the relation of the
    /// two calls is reported (docs/USAGE.md, "Call sequencing").
    Sequence {
        /// Function name, C++ qualified suffix, or FILE:LINE: every variant
        /// of its body.
        #[arg(long, conflicts_with_all = ["line", "col", "callee"])]
        function: Option<String>,
        /// File path substring locating the starting call (or narrowing
        /// `--function` to the bodies compiled from or written in it).
        #[arg(long)]
        file: Option<String>,
        /// Line of the starting call (its spelling or macro invocation).
        #[arg(long, requires = "file")]
        line: Option<i64>,
        /// Column of the starting call, when the line holds several.
        #[arg(long, requires = "line")]
        col: Option<i64>,
        /// Callee name of the starting call, when the line holds several.
        #[arg(long, requires = "line")]
        callee: Option<String>,
        /// File path substring locating the second call.
        #[arg(long = "to-file", requires = "to_line")]
        to_file: Option<String>,
        /// Line of the second call.
        #[arg(
            long = "to-line",
            requires_all = ["to_file", "line"],
            conflicts_with = "function"
        )]
        to_line: Option<i64>,
        /// Column of the second call.
        #[arg(long = "to-col", requires = "to_line")]
        to_col: Option<i64>,
        /// Callee name of the second call.
        #[arg(long = "to-callee", requires = "to_line")]
        to_callee: Option<String>,
        /// Call levels inlined below the starting function.
        #[arg(long, default_value_t = trace_db::SequenceOptions::default().depth)]
        depth: u32,
        /// Events shown across all inlined functions.
        #[arg(long = "max-events", default_value_t = trace_db::SequenceOptions::default().max_events)]
        max_events: usize,
        /// Function graphs shown, the starting ones included.
        #[arg(long = "max-frames", default_value_t = trace_db::SequenceOptions::default().max_frames)]
        max_frames: usize,
        /// Targets of one call considered for inlining.
        #[arg(long = "max-targets", default_value_t = trace_db::SequenceOptions::default().max_targets)]
        max_targets: usize,
        /// Inline the callbacks thread and task starts run (still unordered
        /// against the starter).
        #[arg(long = "inline-contexts")]
        inline_contexts: bool,
        /// Output format: `text`, `json`, `graphviz`, or `mermaid`.
        #[arg(long, value_enum, default_value = "text")]
        format: OutputFormat,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum OutputFormat {
    Text,
    Json,
    Graphviz,
    Mermaid,
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum DiagnosticFormat {
    Text,
    Json,
}

impl OutputFormat {
    fn to_render(self) -> trace_db::RenderFormat {
        match self {
            OutputFormat::Text => trace_db::RenderFormat::Text,
            OutputFormat::Json => trace_db::RenderFormat::Json,
            OutputFormat::Graphviz => trace_db::RenderFormat::Graphviz,
            OutputFormat::Mermaid => trace_db::RenderFormat::Mermaid,
        }
    }
}

/// Whether `analyze` should re-execute under libmalloc's space-efficient
/// mode, given `MallocSpaceEfficient` as found in the environment: an
/// explicit `0` or `1` stands; anything else (unset, empty or invalid, which
/// libmalloc warns about on every run) is replaced by `1`.
#[cfg_attr(
    not(all(target_os = "macos", not(feature = "mimalloc"))),
    allow(dead_code)
)]
fn wants_space_efficient_malloc(mode: Option<&OsStr>) -> bool {
    !matches!(mode.and_then(OsStr::to_str), Some("0") | Some("1"))
}

/// On macOS, run `analyze` under libmalloc's space-efficient mode, which
/// keeps the indexing peak at the live heap size (policy: OPTIONS.md, "trace
/// analyze"; measurements: docs/EVAL_REPORT.md, "macOS space-efficient
/// malloc"). libmalloc reads the option before `main`, so the binary
/// re-executes itself once with `MallocSpaceEfficient=1`, keeping `argv[0]`
/// and the pid; a failed exec continues on the default configuration. A
/// build with the `mimalloc` feature does not use libmalloc and never
/// re-executes. The mode in effect is reported on stderr.
fn select_space_efficient_malloc() {
    #[cfg(all(target_os = "macos", not(feature = "mimalloc")))]
    {
        use std::os::unix::process::CommandExt;
        /// Returns only when the exec failed.
        fn reexec() -> std::io::Error {
            let exe = match std::env::current_exe() {
                Ok(exe) => exe,
                Err(err) => return err,
            };
            let mut args = std::env::args_os();
            let mut command = std::process::Command::new(exe);
            if let Some(arg0) = args.next() {
                command.arg0(arg0);
            }
            command.args(args).env("MallocSpaceEfficient", "1").exec()
        }
        let mode = std::env::var_os("MallocSpaceEfficient");
        if wants_space_efficient_malloc(mode.as_deref()) {
            let err = reexec();
            eprintln!("malloc: default (re-exec failed: {err})");
        } else if mode.as_deref() == Some(OsStr::new("1")) {
            eprintln!("malloc: space-efficient");
        } else {
            eprintln!("malloc: default");
        }
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Analyze {
            target,
            output,
            languages,
            bundle,
            ecma_all,
            link_ani,
            link_napi,
            emit_bridge_facts,
            ecma_api_roots,
            includes,
            apply_include_candidates,
            defines,
            compile_commands,
            require_local_inputs,
            system_includes,
            canonical_system_headers,
            canonical_project_headers,
            canonical_project_declarations,
            compiler_predefines,
            compiler,
            compiler_arg,
            link_commands,
            no_test_partition,
            test_dirs,
            jobs,
            timeout_secs,
            debug_points_to,
            full_export,
            models,
            ignore_macros,
            ignore_logging,
            deps,
            no_ipc,
            explore,
            explore_budget,
            sequencing,
            solve_budget_pops,
            solve_budget_secs,
        } => run_analyze(
            target,
            output,
            languages,
            bundle,
            ecma_all,
            link_ani,
            link_napi,
            emit_bridge_facts,
            ecma_api_roots,
            includes,
            apply_include_candidates,
            defines,
            compile_commands,
            require_local_inputs,
            system_includes,
            canonical_system_headers,
            canonical_project_headers,
            canonical_project_declarations,
            compiler_predefines,
            compiler,
            compiler_arg,
            link_commands,
            no_test_partition,
            test_dirs,
            jobs,
            timeout_secs,
            debug_points_to,
            full_export,
            models,
            ignore_macros,
            ignore_logging,
            deps,
            no_ipc,
            explore,
            explore_budget,
            sequencing,
            solve_budget_pops,
            solve_budget_secs,
        ),
        Commands::Merge {
            inputs,
            output,
            cxx,
            ecma,
            bundle,
            verbose,
        } => snapshot_link::run(inputs, output, cxx, ecma, bundle, verbose),
        Commands::Inspect { db, command } => run_inspect(db, command),
    }
}

const OPENHARMONY_LOGGING_MACROS: &[&str] = &[
    "HILOG_*",
    "TAG_LOG*",
    "HIVIEW_LOG*",
    "MEDIA_*_LOG",
    "LOGD",
    "LOGI",
    "LOGW",
    "LOGE",
    "LOGF",
];

fn parse_languages(values: &[String]) -> Result<Vec<SelectedLanguage>> {
    let mut languages = Vec::new();
    for value in values {
        for part in value.split(',') {
            let part = part.trim();
            let selected = match part {
                "cxx" | "c++" | "cpp" => &[SelectedLanguage::Cxx][..],
                "ecma" | "arkts" | "ts" | "js" => &[SelectedLanguage::Ecma][..],
                "all" => &[SelectedLanguage::Cxx, SelectedLanguage::Ecma][..],
                "" => bail!("empty language in --languages"),
                other => {
                    bail!("unknown language {other:?} in --languages (want cxx, ecma, or all)")
                }
            };
            for language in selected {
                if !languages.contains(language) {
                    languages.push(*language);
                }
            }
        }
    }
    if languages.is_empty() {
        bail!("--languages requires at least one language");
    }
    Ok(languages)
}

fn report_ecma(
    target: &std::path::Path,
    pipeline: &Pipeline,
) -> Result<(trace_ecma::EcmaOutput, trace_analysis::AnalysisResult)> {
    let start = Instant::now();
    let trace_pipeline::EcmaAnalysis {
        output,
        result: analysis,
    } = pipeline.solve_ecma(target)?;
    eprintln!(
        "ecma: {:.1}s ({} modules, {} functions, {} edges)",
        start.elapsed().as_secs_f64(),
        output.facts.modules.len(),
        output.program.symbols.functions.len(),
        analysis.call_edges.len(),
    );
    if !analysis.solve.converged {
        eprintln!(
            "warning: ECMA solver stopped after {} worklist pops; results are partial",
            analysis.solve.pops
        );
    }
    Ok((output, analysis))
}

#[allow(clippy::too_many_arguments)]
fn run_analyze(
    target: PathBuf,
    output: PathBuf,
    languages: Vec<String>,
    bundle: Option<PathBuf>,
    ecma_all: bool,
    link_ani: bool,
    link_napi: bool,
    emit_bridge_facts: bool,
    ecma_api_roots: Vec<PathBuf>,
    includes: Vec<PathBuf>,
    apply_include_candidates: bool,
    defines: Vec<String>,
    compile_commands: Option<PathBuf>,
    require_local_inputs: bool,
    system_includes: bool,
    canonical_system_headers: bool,
    canonical_project_headers: bool,
    canonical_project_declarations: bool,
    compiler_predefines: bool,
    compiler: Option<PathBuf>,
    compiler_arg: Vec<String>,
    link_commands: Option<PathBuf>,
    no_test_partition: bool,
    test_dirs: Vec<String>,
    jobs: Option<usize>,
    timeout_secs: Option<u64>,
    debug_points_to: bool,
    full_export: bool,
    model_files: Vec<PathBuf>,
    ignore_macros: Vec<String>,
    ignore_logging: bool,
    deps: Vec<PathBuf>,
    no_ipc: bool,
    explore: bool,
    explore_budget: usize,
    sequencing: bool,
    solve_budget_pops: Option<u64>,
    solve_budget_secs: Option<u64>,
) -> Result<()> {
    let languages = parse_languages(&languages)?;
    let has_cxx = languages.contains(&SelectedLanguage::Cxx);
    let has_ecma = languages.contains(&SelectedLanguage::Ecma);
    if ecma_all && !(has_cxx && has_ecma) {
        bail!("--ecma-all requires mixed C/C++ and ECMA analysis (use --languages all)");
    }
    if !has_ecma && (bundle.is_some() || !ecma_api_roots.is_empty()) {
        bail!("--bundle and --ecma-api-root require ECMA analysis");
    }
    if has_cxx && has_ecma && bundle.is_none() {
        bail!("mixed C/C++ and ECMA analysis requires --bundle DIR");
    }
    if link_ani && !(has_cxx && has_ecma) {
        bail!("--link-ani requires mixed C/C++ and ECMA analysis");
    }
    if link_napi && !(has_cxx && has_ecma) {
        bail!("--link-napi requires mixed C/C++ and ECMA analysis");
    }
    if !has_cxx && (debug_points_to || full_export) {
        bail!("--debug-points-to and --full-export require C/C++ analysis");
    }
    let mut config = if !has_cxx {
        PipelineConfig::ecma()
    } else if has_ecma {
        PipelineConfig::all()
    } else {
        PipelineConfig::cxx()
    };
    if has_ecma {
        config = config
            .with_ecma_options(trace_ecma::EcmaOptions {
                api_roots: ecma_api_roots,
                require_local_inputs,
                ..Default::default()
            })
            .with_analysis(AnalysisSpec::Ecma(EcmaAnalysisOptions {
                solve_budget_pops,
                solve_budget_secs,
            }));
    }
    config.bridges.extend(
        BridgeKind::IMPLEMENTED
            .into_iter()
            .filter(|kind| {
                ecma_all
                    || (*kind == BridgeKind::Ani && link_ani)
                    || (*kind == BridgeKind::Napi && link_napi)
            })
            .map(BridgeSpec::new),
    );
    config.collect_bridge_facts = emit_bridge_facts;
    if let Some(jobs) = jobs {
        config = config.with_jobs(jobs);
    }
    if has_cxx {
        select_space_efficient_malloc();
    }
    if let Some(secs) = timeout_secs {
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(secs));
            eprintln!("error: timed out after {secs}s");
            if has_cxx {
                trace_cxx::remove_spill_dir();
            }
            std::process::exit(124);
        });
    }
    if !has_cxx {
        let (ecma, analysis) = report_ecma(&target, &Pipeline::new(config))?;
        let destination = if let Some(bundle) = bundle.as_deref() {
            export_bundle(
                None,
                Some((&ecma.program, &ecma.facts, &analysis)),
                &BundleExportOptions {
                    output_dir: bundle,
                    target_root: &ecma.program.root,
                    trace_version: build_info::TRACE_VERSION,
                    include_points_to: false,
                    full_detail: false,
                    model_files: Vec::new(),
                },
            )?
            .meta
        } else {
            let facts = emit_bridge_facts
                .then(|| serde_json::to_string(&EcmaBridgeFacts::collect(&ecma)))
                .transpose()?;
            export_ecma_with_bridge_facts(
                &ecma.program,
                &ecma.facts,
                &analysis,
                &EcmaExportOptions {
                    output: &output,
                    trace_version: build_info::TRACE_VERSION,
                },
                facts.as_deref(),
            )?;
            output
        };
        eprintln!("wrote {}", destination.display());
        return Ok(());
    }
    let mut models = trace_analysis::FnModelSet::builtin();
    for path in &model_files {
        let src = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read models file {}", path.display()))?;
        models
            .merge_toml_str(&src)
            .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    }
    let models = std::sync::Arc::new(models);
    if model_files.is_empty() {
        eprintln!(
            "models: built-in ({} functions); add --models <file.toml> for project-specific summaries",
            models.len()
        );
    } else {
        eprintln!(
            "models: {} functions (built-ins + {} config file(s))",
            models.len(),
            model_files.len()
        );
    }
    let mut opts = PreprocessOptions::new();
    opts.test_partition = trace_ir::TestPartition::from_options(no_test_partition, test_dirs)
        .map_err(anyhow::Error::msg)?;
    // An explicitly named database that is not there is a mistyped flag. Auto
    // discovery stays silent, but failing here beats returning a plausible
    // index built from the inferred configuration the flag meant to replace.
    if let Some(path) = &compile_commands {
        if !path.is_file() {
            bail!(
                "compilation database does not exist or is not a file: {}",
                path.display()
            );
        }
    }
    opts.compilation_database = compile_commands;
    opts.system_includes = system_includes
        || canonical_system_headers
        || canonical_project_headers
        || canonical_project_declarations;
    opts.canonical_project_headers = canonical_project_headers || canonical_project_declarations;
    opts.canonical_project_declarations = canonical_project_declarations;
    opts.canonical_system_headers =
        canonical_system_headers || canonical_project_headers || canonical_project_declarations;
    opts.compiler_predefines = compiler_predefines;
    opts.compiler = match compiler {
        Some(path) if path.is_relative() && path.components().count() > 1 => {
            Some(std::env::current_dir()?.join(path))
        }
        compiler => compiler,
    };
    opts.compiler_args = compiler_arg;
    opts.link_commands = link_commands;
    let root_canon = trace_ir::canonicalize(&target);
    let input_boundary = require_local_inputs
        .then(|| std::sync::Arc::new(trace_preproc::InputBoundary::new(root_canon.clone())));
    opts.input_boundary = input_boundary.clone();
    for dep in deps {
        if !dep.is_dir() {
            bail!(
                "dependency root does not exist or is not a directory: {}",
                dep.display()
            );
        }
        // A dependency root inside the analyzed tree is supported; one that
        // *contains* it is not. Every discovered source would be classified as
        // a dependency, leaving no translation units, and the failure would
        // surface far downstream as "no C/C++ source files found under
        // <target>" — blaming the tree rather than the flag that emptied it.
        let dep_canon = trace_ir::canonicalize(&dep);
        if root_canon.starts_with(&dep_canon) {
            let relation = if root_canon == dep_canon {
                "is"
            } else {
                "contains"
            };
            bail!(
                "dependency root {} {} the analysis root {}: every source under it would be \
                 treated as a dependency, leaving nothing to analyze. Pass --dep a subtree \
                 that excludes the code under analysis, or drop the flag.",
                dep_canon.display(),
                relation,
                root_canon.display()
            );
        }
        opts = opts.with_dep(dep_canon);
    }
    for inc in includes {
        opts.include_paths.push(inc);
    }
    for def in defines {
        if let Some((name, value)) = def.split_once('=') {
            opts = opts.with_define(name, value);
        } else {
            opts = opts.with_define(def, "1");
        }
    }
    opts = opts
        .with_explore(explore)
        .with_explore_budget(explore_budget)
        .with_call_sequencing(sequencing);

    let mut effective_ignored_macros = Vec::new();
    if ignore_logging {
        for &m in OPENHARMONY_LOGGING_MACROS {
            effective_ignored_macros.push(m.to_string());
        }
    }
    for m in models.noise_macros() {
        if !effective_ignored_macros.contains(m) {
            effective_ignored_macros.push(m.clone());
        }
    }
    for m in ignore_macros {
        if !effective_ignored_macros.contains(&m) {
            effective_ignored_macros.push(m);
        }
    }
    opts.ignored_macros = effective_ignored_macros;

    // Include paths pointing outside the analyzed tree make twin headers
    // (same basename, different tree) resolve to the wrong copy, which
    // silently starves translation units. Warn loudly — this misconfiguration
    // previously produced silent false negatives.
    // The C API repeats this check (`outside_root_warning`, trace-capi);
    // keep the containment predicate in step with it.
    // A declared dependency root is part of the analysis tree for this
    // purpose: its headers are meant to be reached from outside `target`.
    let nests = |a: &PathBuf, b: &PathBuf| a.starts_with(b) || b.starts_with(a);
    let outside: Vec<PathBuf> = opts
        .include_paths
        .iter()
        .map(|p| trace_ir::canonicalize(p))
        .filter(|c| !nests(c, &root_canon) && !opts.dep_roots.iter().any(|d| nests(c, d)))
        .collect();
    if !outside.is_empty() {
        eprintln!(
            "warning: {} include path(s) lie outside the analysis tree {};",
            outside.len(),
            root_canon.display()
        );
        eprintln!("         headers may resolve to twins in another tree and lose definitions:");
        for p in outside.iter().take(5) {
            eprintln!("           {}", p.display());
        }
        if outside.len() > 5 {
            eprintln!("           ... and {} more", outside.len() - 5);
        }
    }

    let check_input_boundary = || -> anyhow::Result<()> {
        if let Some(boundary) = &input_boundary {
            if let Some(path) = boundary.external_paths().first() {
                bail!(
                    "external analysis input cannot be verified under --require-local-inputs: {}",
                    path.display()
                );
            }
        }
        Ok(())
    };
    let mut pipeline = Pipeline::new(config.with_cxx_options(opts).with_analysis(
        AnalysisSpec::Cxx(AnalyzeOptions {
            retain_points_to: debug_points_to,
            models,
            solve_budget_pops,
            solve_budget_secs,
            enable_ipc: !no_ipc,
        }),
    ));
    let t0 = Instant::now();
    let mut include_candidates = missing_headers::IncludeCandidates::default();
    let mut pass = 0;
    let primary = loop {
        let index = pipeline
            .index_primary(&target)?
            .context("C/C++ frontend was not selected")?;
        check_input_boundary()?;
        if !apply_include_candidates {
            break index;
        }
        let opts = pipeline
            .config_mut()
            .cxx
            .as_mut()
            .expect("configured C/C++ frontend");
        let (candidates, diagnostics) = include_candidates
            .additional_roots(&index.program, opts)
            .map_err(|e| anyhow::anyhow!(e))?;
        // Conflict checks can read compilation metadata as well.
        check_input_boundary()?;
        eprint!("{diagnostics}");
        if candidates.is_empty() {
            break index;
        }
        pass += 1;
        eprintln!(
            "include-candidates: applying {} candidate include root(s) (pass {pass})",
            candidates.len()
        );
        for root in &candidates {
            eprintln!("  {}", root.display());
        }
        opts.include_paths.extend(candidates);
        // The previous index drops before rebuilding large source trees.
    };
    let program = &primary.program;
    eprintln!(
        "index: {:.1}s ({} files, {} functions, {} flow)",
        t0.elapsed().as_secs_f64(),
        program.symbols.files.len(),
        program.symbols.functions.len(),
        program.flow.len(),
    );
    eprint!("{}", missing_headers::summary(program, system_includes));

    let t1 = Instant::now();
    let CxxAnalysis {
        pag,
        result: analysis,
    } = pipeline.solve_cxx(&primary)?;
    if !analysis.solve.converged {
        eprintln!(
            "warning: solver stopped before convergence ({} pops of {}{}), results are partial — \
             see the `analyze` diagnostic and analysis_run.options_json.solver_partial in {}",
            analysis.solve.pops,
            match analysis.solve.budget_pops {
                Some(b) => b.to_string(),
                None => "unlimited".to_owned(),
            },
            match analysis.solve.budget_secs {
                Some(s) => format!("; {}s time budget", s),
                None => String::new(),
            },
            output.display()
        );
    }
    let indirect = analysis
        .call_edges
        .iter()
        .filter(|e| e.resolution == ResolutionKind::Indirect)
        .count();
    eprintln!(
        "analyze: {:.1}s ({} edges, {} indirect)",
        t1.elapsed().as_secs_f64(),
        analysis.call_edges.len(),
        indirect,
    );

    if let Some(bundle) = bundle.as_deref() {
        let (ecma_output, ecma_analysis) = report_ecma(&target, &pipeline)?;
        let links = pipeline.link_bridges(&primary, &ecma_output)?;
        let ani = links.ani;
        let napi = links.napi;
        let bridges = trace_pipeline::bundle_bridges(&ani.bridges, &napi.bridges);
        if pipeline
            .config()
            .bridges
            .contains(&BridgeSpec::new(BridgeKind::Ani))
        {
            eprintln!(
                "ANI: {}, {} diagnostics",
                ani.coverage,
                ani.diagnostics.len()
            );
        }
        if pipeline
            .config()
            .bridges
            .contains(&BridgeSpec::new(BridgeKind::Napi))
        {
            eprintln!(
                "NAPI: {}, {} diagnostics",
                napi.coverage,
                napi.diagnostics.len()
            );
        }
        let passes: Vec<_> = pipeline
            .config()
            .bridges
            .iter()
            .map(|bridge| bridge.kind.name())
            .collect();
        let mut diagnostics = ani.diagnostics;
        diagnostics.extend(napi.diagnostics);

        let t2 = Instant::now();
        let paths = export_linked_bundle(
            Some((program, &pag, &analysis)),
            Some((&ecma_output.program, &ecma_output.facts, &ecma_analysis)),
            &BundleExportOptions {
                output_dir: bundle,
                target_root: &program.root,
                trace_version: build_info::TRACE_VERSION,
                include_points_to: debug_points_to,
                full_detail: full_export,
                model_files: model_files
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect(),
            },
            BundleLinks {
                passes: &passes,
                bridges: &bridges,
                diagnostics: &diagnostics,
            },
        )?;
        eprintln!(
            "export: {:.1}s (bundle: {})",
            t2.elapsed().as_secs_f64(),
            paths.meta.display()
        );
        eprintln!(
            "analysis complete: C/C++ {} functions, ECMA {} functions, {} C/C++ edges, {} ECMA edges",
            program.symbols.functions.len(),
            ecma_output.program.symbols.functions.len(),
            analysis.call_edges.len(),
            ecma_analysis.call_edges.len(),
        );
        return Ok(());
    }

    let facts = emit_bridge_facts
        .then(|| serde_json::to_string(&primary.bridge_facts))
        .transpose()?;
    let endpoints = facts.as_ref().map(|_| primary.bridge_facts.endpoint_ids());
    let mut program = primary.program;
    let t2 = Instant::now();
    export_to_sqlite_with_bridge_facts(
        &program,
        &pag,
        &analysis,
        &ExportOptions {
            output: output.clone(),
            trace_version: build_info::TRACE_VERSION.to_owned(),
            include_points_to: debug_points_to,
            full_detail: full_export,
            model_files: model_files
                .iter()
                .map(|p| p.display().to_string())
                .collect(),
        },
        facts
            .as_deref()
            .zip(endpoints.as_ref())
            .map(|(payload, endpoints)| NativeBridgeEvidence { payload, endpoints }),
    )
    .with_context(|| format!("failed to export to {}", output.display()))?;
    // Source provenance export also consumes the lowered flow and return facts.
    program.release_flow();
    eprintln!("export: {:.1}s", t2.elapsed().as_secs_f64());

    let mut direct_edges = 0usize;
    let mut indirect_edges = 0usize;
    let mut external_edges = 0usize;
    let mut ipc_edges = 0usize;
    for e in &analysis.call_edges {
        match e.resolution {
            // Ambiguous groups with direct in the summary: both are
            // statically-name-resolved; ambiguity only means several
            // same-name candidates, not pointer indirection.
            trace_analysis::ResolutionKind::Direct | trace_analysis::ResolutionKind::Ambiguous => {
                direct_edges += 1
            }
            trace_analysis::ResolutionKind::Indirect => indirect_edges += 1,
            trace_analysis::ResolutionKind::External => external_edges += 1,
            trace_analysis::ResolutionKind::IpcBridge => ipc_edges += 1,
        }
    }
    eprintln!(
        "analysis complete: {} functions ({} external), {} call edges ({} direct, {} indirect, {} external, {} ipc), {} arg-flow edges -> {}",
        program.symbols.functions.len(),
        program
            .symbols
            .functions
            .iter()
            .filter(|f| !f.is_defined)
            .count(),
        analysis.call_edges.len(),
        direct_edges,
        indirect_edges,
        external_edges,
        ipc_edges,
        analysis.arg_flow_edges.len(),
        output.display()
    );
    let diagnostic_count = program.diagnostics.len() + usize::from(!analysis.solve.converged);
    if diagnostic_count > 0 {
        eprintln!(
            "{diagnostic_count} diagnostic(s) recorded; view with: trace inspect {} diagnostics",
            output.display()
        );
    }
    Ok(())
}

fn warn_partial_solve(info: trace_db::SolverInfo, input: &str) {
    if info.partial {
        let budget = match (info.budget_pops, info.budget_secs) {
            (Some(p), Some(s)) => format!("{p} pops / {s}s"),
            (Some(p), None) => format!("{p} pops"),
            (None, Some(s)) => format!("unlimited pops / {s}s"),
            (None, None) => "unlimited".to_owned(),
        };
        eprintln!(
            "warning: {input} holds a partial solve ({} pops under {}, converged=false); \
             treat queries as answering a truncated fixpoint",
            info.pops, budget
        );
    }
}

fn run_inspect(db: PathBuf, command: InspectCommands) -> Result<()> {
    let conn = open_db(&db)?;
    if let Ok(info) = trace_db::solver_outcome(&conn) {
        warn_partial_solve(info, "this database");
    }
    match command {
        InspectCommands::Diagnostics {
            stage,
            severity,
            file,
            format,
        } => {
            let rows = trace_db::diagnostics(
                &conn,
                stage.as_deref(),
                severity.as_deref(),
                file.as_deref(),
            )?;
            match format {
                DiagnosticFormat::Json => println!("{}", serde_json::to_string_pretty(&rows)?),
                DiagnosticFormat::Text => {
                    if rows.is_empty() {
                        println!("No matching diagnostics.");
                    }
                    for row in rows {
                        if let Some(file) = &row.file {
                            print!("{file}:{}: ", row.line);
                        }
                        println!("{} [{}]: {}", row.severity, row.stage, row.message);
                    }
                }
            }
        }
        InspectCommands::Calls {
            from,
            to,
            file,
            callgraph_filter,
            exclude_deps,
        } => {
            let edges = trace_db::call_edges(
                &conn,
                &trace_db::CallEdgeFilter {
                    from: from.as_deref(),
                    to: to.as_deref(),
                    file: file.as_deref(),
                    exclude_deps,
                },
            )?;
            let filter = match callgraph_filter {
                Some(p) => Some(trace_db::CallGraphFilter::from_file(&p)?),
                None => None,
            };
            for e in edges {
                if let Some(f) = &filter {
                    if !f.matches(&e.caller_name) && !f.matches(&e.callee_name) {
                        continue;
                    }
                }
                // Synthesized externals carry no callee file of their own; a
                // `[file]` tag would present an arbitrary call site's file.
                let callee_tag = e
                    .callee_path
                    .as_deref()
                    .map(|p| format!(" [{}]", basename(p)))
                    .unwrap_or_default();
                match (e.call_site_path, e.call_site_line) {
                    // Real call sites.
                    (Some(cf), Some(l)) => println!(
                        "{caller} ({basename_of_call_site}:{l}) -> {callee}{callee_tag} \
                         ({res})",
                        basename_of_call_site = basename(&cf),
                        callee = e.callee_name,
                        res = e.resolution,
                        caller = e.caller_name,
                    ),
                    // Synthetic IPC bridge edges have no source call site.
                    _ => println!(
                        "{caller} -> {callee}{callee_tag} ({res})",
                        callee = e.callee_name,
                        res = e.resolution,
                        caller = e.caller_name,
                    ),
                }
            }
        }
        InspectCommands::Callgraph {
            show_lambdas,
            file,
            line,
            depth,
            direction,
            format,
            callgraph_filter,
        } => {
            let dir = trace_db::Direction::parse(&direction)?;
            if depth == 0 {
                anyhow::bail!("depth must be >= 1");
            }
            let (start, mut graph) = if let Some(bundle) =
                trace_db::bundle_call_graph(&conn, &db, &file, line, dir, depth, show_lambdas)?
            {
                for (language, outcome) in bundle.partial_members {
                    warn_partial_solve(outcome, &format!("bundle member {language}"));
                }
                (bundle.start, bundle.graph)
            } else {
                if show_lambdas {
                    trace_db::use_raw_relations(&conn)?;
                }
                let start = trace_db::require_function_at(&conn, &file, line)?;
                let graph = trace_db::call_graph(&conn, start.id, dir, depth)?;
                (start, graph)
            };
            if let Some(p) = callgraph_filter {
                let filter = trace_db::CallGraphFilter::from_file(&p)?;
                trace_db::filter_query_graph(&mut graph, &filter);
            }
            let dir_word = match dir {
                trace_db::Direction::Down => "callees",
                trace_db::Direction::Up => "callers",
            };
            let unresolved = graph.nodes.keys().filter(|&&id| id < 0).count();
            let summary = if unresolved == 0 {
                format!(
                    "{} functions, {} edges",
                    graph.nodes.len(),
                    graph.edges.len()
                )
            } else {
                format!(
                    "{} functions, {} unresolved calls, {} edges",
                    graph.nodes.len() - unresolved,
                    unresolved,
                    graph.edges.len()
                )
            };
            let meta = trace_db::GraphMeta {
                title: &format!("callgraph from {start} ({dir_word}, depth {depth}):"),
                direction: dir_word,
                depth,
                summary: &summary,
            };
            let out =
                trace_db::render_graph(
                    &graph,
                    format.to_render(),
                    &meta,
                    &mut |id, out| match graph.nodes.get(&id) {
                        Some(n) => out.push_str(&format!(
                            "{} ({})",
                            n.label,
                            if n.detail.is_empty() { "?" } else { &n.detail }
                        )),
                        None => out.push_str(&format!("fn{id}")),
                    },
                );
            print!("{out}");
        }
        InspectCommands::Dataflow {
            file,
            line,
            col,
            depth,
            direction,
            format,
        } => {
            let dir = trace_db::Direction::parse(&direction)?;
            if depth == 0 {
                anyhow::bail!("depth must be >= 1");
            }
            if line <= 0 || col <= 0 {
                anyhow::bail!("line and column must be >= 1 (positions are 1-based)");
            }
            trace_db::require_source_dataflow_metadata(&conn)?;
            let cands = trace_db::require_symbols_at(&conn, &file, line, col)?;
            let best = &cands[0];
            let exact = best.covers(line, col);
            if !exact && cands.len() == 1 {
                eprintln!(
                    "note: no declaration exactly at {file}:{line}:{col}; using {} [var#{}]",
                    best, best.var_id
                );
            }
            if cands.len() > 1 {
                let same_line = cands
                    .iter()
                    .filter(|s| s.path == best.path && s.line == line)
                    .count();
                let same_line_other_files = cands
                    .iter()
                    .filter(|s| s.path != best.path && s.line == line)
                    .count();
                let nearby = cands.len() - same_line - same_line_other_files;
                let candidate_word = |count| {
                    if count == 1 {
                        "candidate"
                    } else {
                        "candidates"
                    }
                };
                let describe = |s: &trace_db::SymbolRef| {
                    format!(
                        "{} [var#{}] at {}:{}:{}",
                        s.name, s.var_id, s.path, s.line, s.col
                    )
                };
                let others = cands[1..]
                    .iter()
                    .take(5)
                    .map(describe)
                    .collect::<Vec<_>>()
                    .join(", ");
                let more = if cands.len() > 6 {
                    format!(" … (+{} more)", cands.len() - 6)
                } else {
                    String::new()
                };
                let prefix = if exact {
                    String::new()
                } else {
                    format!("no declaration exactly at {file}:{line}:{col}; ")
                };
                eprintln!("note: {prefix}{same_line} same-line {} in the selected file, {same_line_other_files} same-line {} in other matching files, {nearby} nearby {}; using {} (others: {others}{more})", candidate_word(same_line), candidate_word(same_line_other_files), candidate_word(nearby), describe(best));
            }
            let graph = trace_db::dataflow_view(&conn, std::slice::from_ref(best), dir, depth)?;
            let dir_word = match dir {
                trace_db::Direction::Down => "down",
                trace_db::Direction::Up => "up",
            };
            let meta = trace_db::GraphMeta {
                title: &format!(
                    "dataflow for {} [var#{}] at {}:{}:{} ({dir_word}, visible depth {depth}):",
                    best.name, best.var_id, best.path, best.line, best.col
                ),
                direction: dir_word,
                depth,
                summary: &format!(
                    "{} entities, {} possible transitions",
                    graph.nodes.len(),
                    graph.edges.len()
                ),
            };
            let out = trace_db::render_dataflow(&graph, format.to_render(), &meta);
            print!("{out}");
        }
        InspectCommands::Slice {
            file,
            line,
            col,
            name,
            up_depth,
            down_depth,
            format,
        } => {
            let start = trace_db::resolve_slice_start(&conn, &file, line, col, name.as_deref())?;
            let slice = trace_db::value_slice(
                &conn,
                &start,
                &trace_db::SliceOptions {
                    up_depth,
                    down_depth,
                },
            )?;
            print!("{}", trace_db::render_slice(&slice, format.to_render())?);
        }
        InspectCommands::Callchain {
            show_lambdas,
            from,
            to,
            from_file,
            from_line,
            to_file,
            to_line,
            depth,
            direction,
            limit,
            format,
            callgraph_filter,
        } => {
            if show_lambdas {
                trace_db::use_raw_relations(&conn)?;
            }
            let dir = trace_db::Direction::parse(&direction)?;
            let start = trace_db::resolve_function_target(
                &conn,
                from.as_deref(),
                from_file.as_deref(),
                from_line,
            )?;
            let target = trace_db::resolve_function_target(
                &conn,
                to.as_deref(),
                to_file.as_deref(),
                to_line,
            )?;
            let mut result = trace_db::call_chains(
                &conn,
                start.id,
                target.id,
                dir,
                depth,
                if limit == 0 { None } else { Some(limit) },
            )?;
            let labels = trace_db::load_function_labels(&conn)?;
            if let Some(p) = callgraph_filter {
                let filter = trace_db::CallGraphFilter::from_file(&p)?;
                trace_db::filter_call_chains(&mut result, &filter, &labels);
            }
            let out = trace_db::render_call_chains(
                &result,
                format.to_render(),
                &start,
                &target,
                dir,
                depth,
                &labels,
            );
            print!("{out}");
        }
        InspectCommands::Sequence {
            function,
            file,
            line,
            col,
            callee,
            to_file,
            to_line,
            to_col,
            to_callee,
            depth,
            max_events,
            max_frames,
            max_targets,
            inline_contexts,
            format,
        } => {
            let scope = match (function, file, line) {
                (Some(name), file, _) => {
                    trace_db::resolve_sequence_function(&conn, &name, file.as_deref())?
                }
                (None, Some(file), Some(line)) => {
                    let from = trace_db::resolve_event(&conn, &file, line, col, callee.as_deref())?;
                    match (to_file, to_line) {
                        (Some(to_file), Some(to_line)) => {
                            let to = trace_db::resolve_event(
                                &conn,
                                &to_file,
                                to_line,
                                to_col,
                                to_callee.as_deref(),
                            )?;
                            trace_db::SequenceScope::Between(from, to)
                        }
                        _ => trace_db::SequenceScope::From(from),
                    }
                }
                _ => {
                    // A database that cannot answer says so before the usage.
                    trace_db::require_sequencing(&conn)?;
                    anyhow::bail!("give --function NAME, or --file FILE --line N")
                }
            };
            let graph = trace_db::sequence_graph(
                &conn,
                &scope,
                &trace_db::SequenceOptions {
                    depth,
                    max_events,
                    max_frames,
                    max_targets,
                    inline_contexts,
                },
            )?;
            print!("{}", trace_db::render_sequence(&graph, format.to_render())?);
        }
    }
    Ok(())
}

#[cfg(test)]
mod malloc_mode_tests {
    use super::wants_space_efficient_malloc;
    use std::ffi::OsStr;

    #[test]
    fn an_explicit_valid_choice_stands() {
        for value in ["0", "1"] {
            assert!(
                !wants_space_efficient_malloc(Some(OsStr::new(value))),
                "{value:?}"
            );
        }
    }

    #[test]
    fn an_unset_empty_or_invalid_value_is_replaced() {
        // libmalloc prints "MallocSpaceEfficient must be 0 or 1" for the
        // set values on every run; re-executing with `1` silences it.
        assert!(wants_space_efficient_malloc(None));
        for value in ["", "true", "2"] {
            assert!(
                wants_space_efficient_malloc(Some(OsStr::new(value))),
                "{value:?}"
            );
        }
    }
}

#[cfg(test)]
mod compiler_options_tests {
    use super::{Cli, Commands};
    use clap::Parser;

    #[test]
    fn compiler_predefines_are_independent_and_fallback_accepts_hyphen_values() {
        for extra in [
            vec![],
            vec!["--system-includes"],
            vec!["--compiler-predefines"],
            vec!["--system-includes", "--compiler", "clang"],
        ] {
            let args = ["trace", "analyze", "."].into_iter().chain(extra);
            assert!(Cli::try_parse_from(args).is_ok());
        }
        let cli = Cli::try_parse_from([
            "trace",
            "analyze",
            ".",
            "--compiler-predefines",
            "--system-includes",
            "--compiler",
            "clang",
            "--compiler-arg",
            "--target=aarch64-linux-gnu",
            "--compiler-arg=-m64",
        ])
        .unwrap();
        let Commands::Analyze {
            compiler_arg,
            compiler_predefines,
            system_includes,
            ..
        } = cli.command
        else {
            panic!("analyze");
        };
        assert_eq!(compiler_arg, ["--target=aarch64-linux-gnu", "-m64"]);
        assert!(compiler_predefines && system_includes);
    }

    #[test]
    fn canonical_system_headers_select_a_compiler_like_system_includes() {
        let cli = Cli::try_parse_from([
            "trace",
            "analyze",
            ".",
            "--canonical-system-headers",
            "--compiler",
            "clang",
        ])
        .unwrap();
        let Commands::Analyze {
            canonical_system_headers,
            system_includes,
            ..
        } = cli.command
        else {
            panic!("analyze");
        };
        // `run_analyze` turns on system-include discovery for the flag.
        assert!(canonical_system_headers && !system_includes);
        assert!(Cli::try_parse_from(["trace", "analyze", ".", "--compiler", "clang"]).is_err());
    }

    #[test]
    fn canonical_project_headers_is_an_opt_in_analyze_flag() {
        let cli =
            Cli::try_parse_from(["trace", "analyze", ".", "--canonical-project-headers"]).unwrap();
        let Commands::Analyze {
            canonical_system_headers,
            canonical_project_headers,
            ..
        } = cli.command
        else {
            panic!("analyze");
        };
        assert!(canonical_project_headers && !canonical_system_headers);
    }

    #[test]
    fn canonical_project_declarations_is_an_opt_in_analyze_flag() {
        let cli =
            Cli::try_parse_from(["trace", "analyze", ".", "--canonical-project-declarations"])
                .unwrap();
        let Commands::Analyze {
            canonical_system_headers,
            canonical_project_headers,
            canonical_project_declarations,
            ..
        } = cli.command
        else {
            panic!("analyze");
        };
        assert!(
            canonical_project_declarations
                && !canonical_project_headers
                && !canonical_system_headers
        );
    }

    #[test]
    fn sequencing_is_opt_in() {
        let sequencing = |args: &[&str]| {
            let cli = Cli::try_parse_from(["trace", "analyze", "."].iter().chain(args)).unwrap();
            let Commands::Analyze { sequencing, .. } = cli.command else {
                panic!("analyze");
            };
            sequencing
        };
        assert!(!sequencing(&[]));
        assert!(sequencing(&["--sequencing"]));
    }

    #[test]
    fn fallback_flags_require_explicit_discovery_and_driver() {
        for extra in [
            vec!["--compiler", "clang"],
            vec!["--compiler-arg=-m32"],
            vec!["--compiler-predefines", "--compiler-arg=-m32"],
        ] {
            let args = ["trace", "analyze", "."].into_iter().chain(extra);
            assert!(Cli::try_parse_from(args).is_err());
        }
    }
}

#[cfg(test)]
mod sequence_options_tests {
    use super::Cli;
    use clap::Parser;

    fn parses(extra: &[&str]) -> bool {
        let args = ["trace", "inspect", "x.db", "sequence"].iter().chain(extra);
        Cli::try_parse_from(args).is_ok()
    }

    #[test]
    fn a_second_call_needs_a_starting_call() {
        let to = ["--to-file", "b.c", "--to-line", "12"];
        assert!(!parses(&to), "--to-line without --line");
        assert!(parses(
            &[&["--file", "b.c", "--line", "10"][..], &to[..]].concat()
        ));
        assert!(!parses(&[&["--function", "run"][..], &to[..]].concat()));
    }
}

#[cfg(test)]
mod language_options_tests {
    use super::{parse_languages, SelectedLanguage};

    #[test]
    fn language_lists_are_deduplicated_and_expand_all() {
        assert_eq!(
            parse_languages(&["cxx,ecma".into()]).unwrap(),
            vec![SelectedLanguage::Cxx, SelectedLanguage::Ecma]
        );
        assert_eq!(
            parse_languages(&["all".into()]).unwrap(),
            vec![SelectedLanguage::Cxx, SelectedLanguage::Ecma]
        );
        assert_eq!(
            parse_languages(&["ecma".into(), "ecma".into()]).unwrap(),
            vec![SelectedLanguage::Ecma]
        );
    }

    #[test]
    fn unknown_languages_are_rejected() {
        assert!(parse_languages(&["rust".into()]).is_err());
        assert!(parse_languages(&[String::new()]).is_err());
    }
}
