//! Configurable multi-language composition.
//!
//! C/C++ is the primary language and owns the primary [`Program`]. Additional
//! languages are optional satellites: each frontend emits its own common
//! `Program` plus typed satellite facts, and each language-specific analysis
//! runs over that program independently. This crate owns the plan; it does not
//! contain language lowering or a joint solver.
//!
//! The dependency direction is `trace-pipeline -> trace-cxx`/`trace-ecma`.

mod ani;
mod bridge_source;
mod bridges;
mod napi;
mod native_link;
mod snapshot_link;

pub use bridges::{
    link_facts, AniBridge, AniLinks, BridgeCoverage, EcmaBridgeFacts, NapiBridge, NapiLinks,
    NativeBridgeFacts,
};

pub use native_link::{LinkWarningKind, NativeLinkReport, NativeLinkWarning};
pub use snapshot_link::{bundle_bridges, SnapshotLink, SnapshotLinkReport};

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use trace_analysis::{analyze_with_options, AnalysisResult, AnalyzeOptions, Pag};
use trace_ecma::{EcmaOptions, EcmaOutput};
use trace_ir::Program;
use trace_preproc::PreprocessOptions;

/// Identity of a language participating in one pipeline run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum LanguageId {
    Cxx,
    Ecma,
}

impl LanguageId {
    pub const fn as_str(self) -> &'static str {
        match self {
            LanguageId::Cxx => "cxx",
            LanguageId::Ecma => "ecma",
        }
    }
}

impl fmt::Display for LanguageId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Configuration for one optional satellite frontend.
#[derive(Debug, Clone)]
pub enum SatelliteConfig {
    Ecma(Box<EcmaOptions>),
}

impl SatelliteConfig {
    pub fn ecma(options: EcmaOptions) -> Self {
        Self::Ecma(Box::new(options))
    }

    pub const fn language(&self) -> LanguageId {
        match self {
            SatelliteConfig::Ecma(_) => LanguageId::Ecma,
        }
    }
}

/// An analysis engine over one frontend program.
///
/// `Cxx` and `Ecma` run the shared solver on their own program. Cross-language
/// joining is a late-link stage, not an analysis kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnalysisKind {
    Cxx,
    Ecma,
}

impl AnalysisKind {
    pub const fn language(self) -> LanguageId {
        match self {
            AnalysisKind::Cxx => LanguageId::Cxx,
            AnalysisKind::Ecma => LanguageId::Ecma,
        }
    }
}

/// Worklist limits for an ECMA solver run.
#[derive(Debug, Clone, Copy, Default)]
pub struct EcmaAnalysisOptions {
    pub solve_budget_pops: Option<u64>,
    pub solve_budget_secs: Option<u64>,
}

/// An analysis and the options that apply to its language.
#[derive(Debug, Clone)]
pub enum AnalysisSpec {
    Cxx(AnalyzeOptions),
    Ecma(EcmaAnalysisOptions),
}

impl AnalysisSpec {
    pub fn new(kind: AnalysisKind) -> Self {
        match kind {
            AnalysisKind::Cxx => Self::Cxx(AnalyzeOptions::default()),
            AnalysisKind::Ecma => Self::Ecma(EcmaAnalysisOptions::default()),
        }
    }

    pub const fn kind(&self) -> AnalysisKind {
        match self {
            Self::Cxx(_) => AnalysisKind::Cxx,
            Self::Ecma(_) => AnalysisKind::Ecma,
        }
    }
}

/// C/C++ export consumes the native solver graph and its results.
#[derive(Debug)]
pub struct CxxAnalysis {
    pub pag: Pag,
    pub result: AnalysisResult,
}

/// The ECMA export uses the ECMA index and its solved graph.
pub struct EcmaAnalysis {
    pub output: EcmaOutput,
    pub result: AnalysisResult,
}

/// A cross-language bridge pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BridgeKind {
    /// ArkTS `native` declarations -> ANI registration tables.
    Ani,
    /// JS `requireNapi`/imports -> NAPI module exports.
    Napi,
    /// Native runtime callbacks into JS/ArkTS lifecycle or observer methods.
    RuntimeCallback,
}

impl BridgeKind {
    /// Bridge passes available in a mixed analysis plan.
    pub const IMPLEMENTED: [Self; 2] = [Self::Ani, Self::Napi];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Ani => "ani",
            Self::Napi => "napi",
            Self::RuntimeCallback => "runtime_callback",
        }
    }
}

#[derive(Debug, Default)]
pub struct BridgeLinks {
    pub ani: AniLinks,
    pub napi: NapiLinks,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BridgeSpec {
    pub kind: BridgeKind,
}

impl BridgeSpec {
    pub const fn new(kind: BridgeKind) -> Self {
        Self { kind }
    }
}

/// The complete plan for one pipeline run.
#[derive(Debug, Clone)]
pub struct PipelineConfig {
    pub jobs: usize,
    /// Collect runtime registration evidence even for a standalone native run.
    pub collect_bridge_facts: bool,
    /// Primary C/C++ frontend. `None` for an ECMA-only run.
    pub cxx: Option<PreprocessOptions>,
    /// Optional satellite frontends.
    pub satellites: Vec<SatelliteConfig>,
    pub analyses: Vec<AnalysisSpec>,
    /// Run selected bridge passes after the language-local analyses.
    pub bridges: Vec<BridgeSpec>,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self::cxx()
    }
}

impl PipelineConfig {
    /// C/C++ only: the historical behavior.
    pub fn cxx() -> Self {
        Self {
            jobs: default_jobs(),
            collect_bridge_facts: false,
            cxx: Some(PreprocessOptions::new()),
            satellites: Vec::new(),
            analyses: vec![AnalysisSpec::new(AnalysisKind::Cxx)],
            bridges: Vec::new(),
        }
    }

    /// ECMA only: JS/TS/ArkTS indexing and call graph.
    pub fn ecma() -> Self {
        Self {
            jobs: default_jobs(),
            collect_bridge_facts: false,
            cxx: None,
            satellites: vec![SatelliteConfig::ecma(EcmaOptions::default())],
            analyses: vec![AnalysisSpec::new(AnalysisKind::Ecma)],
            bridges: Vec::new(),
        }
    }

    /// Both the primary C/C++ program and the optional ECMA satellite.
    pub fn all() -> Self {
        Self {
            jobs: default_jobs(),
            collect_bridge_facts: false,
            cxx: Some(PreprocessOptions::new()),
            satellites: vec![SatelliteConfig::ecma(EcmaOptions::default())],
            analyses: vec![
                AnalysisSpec::new(AnalysisKind::Cxx),
                AnalysisSpec::new(AnalysisKind::Ecma),
            ],
            bridges: Vec::new(),
        }
    }

    pub fn with_jobs(mut self, jobs: usize) -> Self {
        self.jobs = jobs.max(1);
        self
    }

    pub fn with_cxx_options(mut self, options: PreprocessOptions) -> Self {
        self.cxx = Some(options);
        self
    }

    pub fn with_ecma_options(mut self, options: EcmaOptions) -> Self {
        match self.satellites.first_mut() {
            Some(SatelliteConfig::Ecma(existing)) => **existing = options,
            None => self.satellites.push(SatelliteConfig::ecma(options)),
        }
        self
    }

    /// Configure or schedule the analysis for this language.
    pub fn with_analysis(mut self, analysis: AnalysisSpec) -> Self {
        if let Some(existing) = self
            .analyses
            .iter_mut()
            .find(|item| item.kind() == analysis.kind())
        {
            *existing = analysis;
        } else {
            self.analyses.push(analysis);
        }
        self
    }
}

impl EcmaBridgeFacts {
    pub fn collect(output: &EcmaOutput) -> Self {
        let EcmaOutput { program, facts } = output;
        Self {
            ani: ani::declarations(program, facts),
            napi: napi::members(facts),
        }
    }
}

/// Each enabled frontend owns its index, even for index-only plans.
#[derive(Debug, Default)]
pub struct ProgramBundle {
    pub cxx: Option<PrimaryIndex>,
    pub ecma: Option<EcmaOutput>,
}

/// A language result is present only when its solver was scheduled.
#[derive(Debug, Default)]
pub struct PipelineResult {
    pub programs: ProgramBundle,
    pub cxx: Option<CxxAnalysis>,
    pub ecma: Option<AnalysisResult>,
    pub ani: AniLinks,
    pub napi: NapiLinks,
}

#[derive(Debug)]
pub enum PipelineError {
    Build {
        language: LanguageId,
        message: String,
    },
    DuplicateSatellite(LanguageId),
    MissingProgram(AnalysisKind),
    MissingAnalysis(AnalysisKind),
    DuplicateAnalysis(AnalysisKind),
    MissingBridgeInputs,
    Unsupported(&'static str),
}

impl fmt::Display for PipelineError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PipelineError::Build { language, message } => {
                write!(formatter, "{language} frontend failed: {message}")
            }
            PipelineError::DuplicateSatellite(language) => {
                write!(formatter, "duplicate {language} satellite")
            }
            PipelineError::MissingProgram(kind) => {
                write!(formatter, "{kind:?} analysis requires its frontend program")
            }
            PipelineError::MissingAnalysis(kind) => {
                write!(
                    formatter,
                    "{kind:?} analysis is absent from the pipeline plan"
                )
            }
            PipelineError::DuplicateAnalysis(kind) => {
                write!(formatter, "duplicate {kind:?} analysis")
            }
            PipelineError::MissingBridgeInputs => {
                formatter.write_str("cross-language linking requires C/C++ and ECMA indexes and native facts for each requested bridge")
            }
            PipelineError::Unsupported(feature) => {
                write!(
                    formatter,
                    "pipeline feature is not implemented yet: {feature}"
                )
            }
        }
    }
}

impl std::error::Error for PipelineError {}

/// A primary program and any compact native registration evidence.
#[derive(Debug)]
pub struct PrimaryIndex {
    pub program: Program,
    pub bridge_facts: NativeBridgeFacts,
}

/// A configured pipeline. Construct it from a [`PipelineConfig`] and call
/// [`Pipeline::run`].
#[derive(Debug, Clone)]
pub struct Pipeline {
    config: PipelineConfig,
}

impl Pipeline {
    pub fn new(config: PipelineConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &PipelineConfig {
        &self.config
    }

    /// Update frontend options between indexing attempts.
    pub fn config_mut(&mut self) -> &mut PipelineConfig {
        &mut self.config
    }

    /// Index the primary program and extract any requested registration facts.
    pub fn index_primary(&self, root: &Path) -> Result<Option<PrimaryIndex>, PipelineError> {
        let Some(options) = &self.config.cxx else {
            return Ok(None);
        };
        let jobs = self.config.jobs.max(1);
        let ani = self.config.collect_bridge_facts || self.has_bridge(BridgeKind::Ani);
        let napi = self.config.collect_bridge_facts || self.has_bridge(BridgeKind::Napi);
        let source_views =
            (ani || napi).then(|| Arc::new(bridge_source::SourceViews::new(ani, napi)));
        let mut configured;
        let options = if let Some(views) = &source_views {
            configured = options.clone();
            configured.source_observer = Some(views.clone());
            if napi {
                configured.default_missing_header_macros = napi::HEADER_MACROS;
            }
            &configured
        } else {
            options
        };
        let program = match self.analysis(AnalysisKind::Cxx) {
            Some(AnalysisSpec::Cxx(analysis)) => trace_cxx::build_program_for_analysis_with_models(
                root,
                options,
                jobs,
                analysis.models.container_models(),
            ),
            _ => trace_cxx::build_program_with_jobs(root, options, jobs),
        }
        .map_err(|message| PipelineError::Build {
            language: LanguageId::Cxx,
            message,
        })?;
        let mut bridge_facts = NativeBridgeFacts::default();
        if let Some(views) = source_views {
            if ani {
                bridge_facts.ani = ani::extract(&program, &views);
            }
            if napi {
                bridge_facts.napi = napi::extract(&program, &views);
            }
        }
        Ok(Some(PrimaryIndex {
            program,
            bridge_facts,
        }))
    }

    pub fn solve_cxx(&self, index: &PrimaryIndex) -> Result<CxxAnalysis, PipelineError> {
        let Some(AnalysisSpec::Cxx(options)) = self.analysis(AnalysisKind::Cxx) else {
            return Err(PipelineError::MissingAnalysis(AnalysisKind::Cxx));
        };
        let (pag, result) = analyze_with_options(&index.program, options.clone());
        Ok(CxxAnalysis { pag, result })
    }

    fn index_ecma(&self, root: &Path) -> Result<Option<EcmaOutput>, PipelineError> {
        let Some(options) = self
            .config
            .satellites
            .iter()
            .map(|SatelliteConfig::Ecma(options)| options)
            .next()
        else {
            return Ok(None);
        };
        let mut options = options.clone();
        if options.jobs == 0 {
            options.jobs = self.config.jobs;
        }
        trace_ecma::build_program(root, &options)
            .map(Some)
            .map_err(|message| PipelineError::Build {
                language: LanguageId::Ecma,
                message,
            })
    }

    fn analyze_ecma_index(&self, output: &EcmaOutput) -> Result<AnalysisResult, PipelineError> {
        let Some(AnalysisSpec::Ecma(options)) = self.analysis(AnalysisKind::Ecma) else {
            return Err(PipelineError::MissingAnalysis(AnalysisKind::Ecma));
        };
        // The current ECMA adapter needs only the solved graph. Release its PAG here.
        let (_, result) = analyze_with_options(
            &output.program,
            AnalyzeOptions {
                retain_points_to: false,
                models: Default::default(),
                solve_budget_pops: options.solve_budget_pops,
                solve_budget_secs: options.solve_budget_secs,
                enable_ipc: false,
            },
        );
        Ok(result)
    }

    pub fn solve_ecma(&self, root: &Path) -> Result<EcmaAnalysis, PipelineError> {
        self.validate()?;
        let output = self
            .index_ecma(root)?
            .ok_or(PipelineError::MissingProgram(AnalysisKind::Ecma))?;
        let result = self.analyze_ecma_index(&output)?;
        Ok(EcmaAnalysis { output, result })
    }

    #[allow(
        dead_code,
        reason = "shared by the public Pipeline::run and build_programs APIs"
    )]
    fn index(&self, root: &Path) -> Result<ProgramBundle, PipelineError> {
        Ok(ProgramBundle {
            cxx: self.index_primary(root)?,
            ecma: self.index_ecma(root)?,
        })
    }

    /// Build configured frontends, then run analyses in plan order.
    #[allow(
        dead_code,
        reason = "public combined pipeline entry point used by integration tests and embedders"
    )]
    pub fn run(&self, root: &Path) -> Result<PipelineResult, PipelineError> {
        self.validate()?;
        let programs = self.index(root)?;
        if !self.config.bridges.is_empty() && (programs.cxx.is_none() || programs.ecma.is_none()) {
            return Err(PipelineError::MissingBridgeInputs);
        }
        let mut cxx = None;
        let mut ecma = None;
        for spec in &self.config.analyses {
            let missing = PipelineError::MissingProgram(spec.kind());
            match spec {
                AnalysisSpec::Cxx(_) => {
                    cxx = Some(self.solve_cxx(programs.cxx.as_ref().ok_or(missing)?)?)
                }
                AnalysisSpec::Ecma(_) => {
                    ecma = Some(self.analyze_ecma_index(programs.ecma.as_ref().ok_or(missing)?)?)
                }
            }
        }
        let BridgeLinks { ani, napi } = match (&programs.cxx, &programs.ecma) {
            (Some(native), Some(managed)) => self.link_bridges(native, managed)?,
            _ => BridgeLinks::default(),
        };
        Ok(PipelineResult {
            programs,
            cxx,
            ecma,
            ani,
            napi,
        })
    }

    /// Link already indexed graphs after solving their language-local edges.
    pub fn link_bridges(
        &self,
        cxx: &PrimaryIndex,
        ecma: &EcmaOutput,
    ) -> Result<BridgeLinks, PipelineError> {
        self.validate()?;
        if self.config.bridges.is_empty() {
            return Ok(BridgeLinks::default());
        }
        if (self.has_bridge(BridgeKind::Ani) && cxx.bridge_facts.ani.binders.is_none())
            || (self.has_bridge(BridgeKind::Napi) && cxx.bridge_facts.napi.binders.is_none())
        {
            return Err(PipelineError::MissingBridgeInputs);
        }
        let ecma = EcmaBridgeFacts::collect(ecma);
        link_facts(&cxx.bridge_facts, &ecma, &self.config.bridges)
    }

    fn has_bridge(&self, kind: BridgeKind) -> bool {
        self.config.bridges.contains(&BridgeSpec::new(kind))
    }

    fn analysis(&self, kind: AnalysisKind) -> Option<&AnalysisSpec> {
        self.config
            .analyses
            .iter()
            .find(|analysis| analysis.kind() == kind)
    }

    /// Check that the selected stages can run together before indexing.
    pub fn validate(&self) -> Result<(), PipelineError> {
        if self
            .config
            .bridges
            .iter()
            .any(|bridge| !BridgeKind::IMPLEMENTED.contains(&bridge.kind))
        {
            return Err(PipelineError::Unsupported(
                "the requested cross-language bridge",
            ));
        }
        if self
            .config
            .bridges
            .iter()
            .enumerate()
            .any(|(index, bridge)| self.config.bridges[..index].contains(bridge))
        {
            return Err(PipelineError::Unsupported(
                "repeated cross-language bridge passes",
            ));
        }
        self.validate_frontends()?;
        let mut kinds = Vec::new();
        for spec in &self.config.analyses {
            let kind = spec.kind();
            if kinds.contains(&kind) {
                return Err(PipelineError::DuplicateAnalysis(kind));
            }
            kinds.push(kind);
            let configured = match kind {
                AnalysisKind::Cxx => self.config.cxx.is_some(),
                AnalysisKind::Ecma => self
                    .config
                    .satellites
                    .iter()
                    .any(|s| s.language() == kind.language()),
            };
            if !configured {
                return Err(PipelineError::MissingProgram(kind));
            }
        }
        if !self.config.bridges.is_empty()
            && (!kinds.contains(&AnalysisKind::Cxx) || !kinds.contains(&AnalysisKind::Ecma))
        {
            return Err(PipelineError::MissingBridgeInputs);
        }
        Ok(())
    }

    fn validate_frontends(&self) -> Result<(), PipelineError> {
        let mut languages = Vec::new();
        for satellite in &self.config.satellites {
            let language = satellite.language();
            if languages.contains(&language) {
                return Err(PipelineError::DuplicateSatellite(language));
            }
            languages.push(language);
        }
        Ok(())
    }
}

/// Build the configured frontend programs for callers that manage analysis.
#[allow(
    dead_code,
    reason = "public program-building API used by integration tests and embedders"
)]
pub fn build_programs(
    root: &Path,
    config: &PipelineConfig,
) -> Result<ProgramBundle, PipelineError> {
    let mut config = config.clone();
    config.bridges.clear();
    let pipeline = Pipeline::new(config);
    pipeline.validate_frontends()?;
    pipeline.index(root)
}

/// Index and solve an ECMA-only project.
#[allow(
    dead_code,
    reason = "public ECMA analysis entry point used by integration tests and embedders"
)]
pub fn analyze_ecma(
    root: &Path,
    options: &EcmaOptions,
    solve_budget_pops: Option<u64>,
    solve_budget_secs: Option<u64>,
) -> Result<(EcmaOutput, AnalysisResult), PipelineError> {
    let pipeline = Pipeline::new(
        PipelineConfig::ecma()
            .with_ecma_options(options.clone())
            .with_analysis(AnalysisSpec::Ecma(EcmaAnalysisOptions {
                solve_budget_pops,
                solve_budget_secs,
            })),
    );
    let EcmaAnalysis { output, result } = pipeline.solve_ecma(root)?;
    Ok((output, result))
}

fn default_jobs() -> usize {
    std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_plan_is_cxx_only() {
        let config = PipelineConfig::default();
        assert!(config.cxx.is_some());
        assert!(config.satellites.is_empty());
        assert!(matches!(config.analyses.as_slice(), [AnalysisSpec::Cxx(_)]));
    }

    #[test]
    fn builds_and_analyzes_ecma_fixture() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("main.ts"),
            "export function main(): void { helper(); }\nexport function helper(): void {}\n",
        )
        .unwrap();
        let result = Pipeline::new(PipelineConfig::ecma())
            .run(dir.path())
            .unwrap();
        assert!(result.programs.cxx.is_none());
        let ecma = result.programs.ecma.as_ref().expect("ECMA satellite");
        assert!(!ecma.facts.modules.is_empty());
        assert!(result.cxx.is_none());
        assert!(result.ecma.is_some());
    }

    #[test]
    fn composes_and_analyzes_cpp_and_ecma() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("main.c"),
            "int helper(void) { return 1; }\nint main(void) { return helper(); }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("main.ts"),
            "export function ecmaMain(): void {}\n",
        )
        .unwrap();
        let result = Pipeline::new(PipelineConfig::all())
            .run(dir.path())
            .unwrap();
        let cpp = result
            .programs
            .cxx
            .as_ref()
            .map(|index| &index.program)
            .expect("C/C++ program");
        assert!(cpp.symbols.functions.iter().any(|f| f.name == "helper"));
        let ecma = result.programs.ecma.as_ref().expect("ECMA satellite");
        assert!(!ecma.facts.modules.is_empty());
        assert!(ecma
            .program
            .symbols
            .functions
            .iter()
            .any(|f| f.name.ends_with("#ecmaMain")));
        assert!(result.cxx.is_some() && result.ecma.is_some());
    }

    #[test]
    fn analysis_options_apply_to_their_own_program() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.c"), "int main(void) { return 0; }").unwrap();
        std::fs::write(
            dir.path().join("main.js"),
            "function f() {} const callback = f; callback();",
        )
        .unwrap();
        let result = Pipeline::new(
            PipelineConfig::all()
                .with_analysis(AnalysisSpec::Cxx(AnalyzeOptions {
                    solve_budget_pops: Some(5),
                    ..Default::default()
                }))
                .with_analysis(AnalysisSpec::Ecma(EcmaAnalysisOptions {
                    solve_budget_pops: Some(20),
                    ..Default::default()
                })),
        )
        .run(dir.path())
        .unwrap();
        if std::env::var("TRACE_SOLVE_BUDGET_POPS").is_err() {
            assert_eq!(result.cxx.unwrap().result.solve.budget_pops, Some(5));
            assert_eq!(result.ecma.unwrap().solve.budget_pops, Some(20));
        }
    }

    #[test]
    fn ani_registration_uses_the_shared_library_copy_of_a_source_set() {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in [
            (
                "demo.ets",
                include_str!("../../../tests/fixtures/ani_bridge/demo.ets"),
            ),
            (
                "BUILD.gn",
                r#"
                ohos_source_set("impl") { sources = ["native.cpp"] }
                ohos_shared_library("demo") { deps = [":impl"] }
                "#,
            ),
        ] {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        let fixture = include_str!("../../../tests/fixtures/ani_bridge/native.cpp");
        let (definitions, registrar) = fixture.split_once("int RegisterDemo").unwrap();
        let (lookup, table) = registrar.split_once("    NativeTable functions").unwrap();
        let forwarded = format!(
            "{definitions}static int bind(ani_env *env, ani_namespace *ns) {{\n    NativeTable functions{table}\nint RegisterDemo{lookup}    return bind(env, ns);\n}}\n"
        );
        let returned = format!(
            r#"{definitions}
static ani_namespace *lookup(ani_env *env) {{
    ani_namespace *ns;
    env->FindNamespace("demo", &ns);
    return ns;
}}
int RegisterDemo(ani_env *env) {{
    ani_namespace *ns = lookup(env);
    NativeTable functions = {{
        ani_native_function{{"nativeEcho", "i:i", reinterpret_cast<void *>(Echo)}},
    }};
    return env->Namespace_BindNativeFunctions(ns, functions.data(), functions.size());
}}
"#
        );
        let pipeline = Pipeline::new(PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Ani)],
            ..PipelineConfig::all().with_jobs(1)
        });
        for source in [fixture, &returned, &forwarded] {
            std::fs::write(dir.path().join("native.cpp"), source).unwrap();
            let run = pipeline.run(dir.path()).unwrap();
            let native = run.programs.cxx.unwrap().program;
            let lookup_targets: std::collections::BTreeSet<_> = native
                .symbols
                .call_sites
                .iter()
                .filter(|site| site.callee_name.as_str().ends_with("FindNamespace"))
                .map(|site| native.symbols.function(site.caller).target.unwrap())
                .collect();
            assert_eq!(lookup_targets.len(), 2);
            assert_eq!(run.ani.coverage.binders, Some(1), "{:?}", run.ani);
            let [bridge] = run.ani.bridges.as_slice() else {
                panic!("{:?}", run.ani)
            };
            let owner = native.symbols.function(bridge.cxx).target.unwrap();
            assert!(native
                .link_targets
                .iter()
                .any(|target| target.id == owner && target.name.ends_with(":demo")));
        }
    }

    #[test]
    fn ani_returned_handle_and_const_table_require_stable_inputs() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("demo.ets"),
            include_str!("../../../tests/fixtures/ani_bridge/demo.ets"),
        )
        .unwrap();
        let fixture = include_str!("../../../tests/fixtures/ani_bridge/native.cpp");
        let (definitions, _) = fixture.split_once("int RegisterDemo").unwrap();
        let source = format!(
            r#"{definitions}
static const NativeTable functions = {{
    ani_native_function{{"nativeEcho", "i:i", reinterpret_cast<void *>(Echo)}},
}};
static ani_namespace *lookup(ani_env *env) {{
    ani_namespace *ns;
    env->FindNamespace("demo", &ns);
    return ns;
}}
int RegisterDemo(ani_env *env) {{
    ani_namespace *ns = lookup(env);
    return env->Namespace_BindNativeFunctions(ns, functions.data(), functions.size());
}}
"#
        );
        let pipeline = Pipeline::new(PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Ani)],
            ..PipelineConfig::all().with_jobs(1)
        });
        for (cpp, count) in [
            (source.clone(), 1),
            (source.replace("return ns;", "ns=nullptr; return ns;"), 0),
            (
                source.replace("static const NativeTable", "static NativeTable"),
                0,
            ),
            (
                source.replace("return ns;", "if (!env) return nullptr; return ns;"),
                0,
            ),
            (
                source.replace("lookup(env);", "lookup(env); ns=nullptr;"),
                0,
            ),
        ] {
            std::fs::write(dir.path().join("native.cpp"), cpp).unwrap();
            let result = pipeline.run(dir.path()).unwrap();
            assert_eq!(result.ani.bridges.len(), count, "{:?}", result.ani);
        }
    }

    #[test]
    fn ani_global_table_resolves_implementation_in_its_own_scope() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("demo.ets"),
            include_str!("../../../tests/fixtures/ani_bridge/demo.ets"),
        )
        .unwrap();
        let fixture = include_str!("../../../tests/fixtures/ani_bridge/native.cpp");
        let (definitions, binder) = fixture.split_once("int RegisterDemo").unwrap();
        let (lookup, table) = binder.split_once("    NativeTable functions").unwrap();
        let (table, tail) = table
            .split_once("    return env->Namespace_BindNativeFunctions")
            .unwrap();
        let cpp = format!(
            r#"{definitions}
static const NativeTable functions{table}
struct Registrar {{
    static int Echo(ani_env *, int value) {{ return value; }}
    int RegisterDemo(ani_env *env);
}};
int Registrar::RegisterDemo{lookup}
    return env->Namespace_BindNativeFunctions{tail}
"#
        );
        let pipeline = Pipeline::new(PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Ani)],
            ..PipelineConfig::all().with_jobs(1)
        });
        for (source, expected) in [
            (cpp.clone(), "Echo"),
            (format!("namespace addon {{\n{cpp}\n}}"), "addon::Echo"),
        ] {
            std::fs::write(dir.path().join("native.cpp"), source).unwrap();
            let run = pipeline.run(dir.path()).unwrap();
            let [bridge] = run.ani.bridges.as_slice() else {
                panic!("{:?}", run.ani)
            };
            let native = run.programs.cxx.unwrap().program;
            assert_eq!(native.symbols.function(bridge.cxx).name, expected);
        }
        let shadowed = cpp.replace(
            "struct Registrar {",
            r#"struct Registrar {
    NativeTable functions = { ani_native_function{"nativeEcho", "i:i", nullptr} };"#,
        );
        std::fs::write(dir.path().join("native.cpp"), shadowed).unwrap();
        assert!(pipeline.run(dir.path()).unwrap().ani.bridges.is_empty());
    }

    #[test]
    fn inferred_library_survives_offline_projection_without_scoping_the_tree() {
        let dir = tempfile::tempdir().unwrap();
        let fixture =
            include_str!("../../../tests/fixtures/runtime_bridge_facts/native/runtime.cpp");
        let cpp = fixture
            .split_once("extern \"C\" napi_value napi_register_module_v1")
            .unwrap()
            .0;
        std::fs::write(
            dir.path().join("runtime.cpp"),
            format!("{cpp}\n#include <node_api.h>\nNAPI_MODULE(IGNORED,Init)\n"),
        )
        .unwrap();
        std::fs::write(dir.path().join("unrelated.cpp"), "void other() {}").unwrap();
        std::fs::write(
            dir.path().join("load.js"),
            "let vm=requireNapiPreview('demo.so',false); vm.createRuntime();",
        )
        .unwrap();
        let gn = r#"ohos_source_set("impl"){sources=["runtime.cpp"]} ohos_shared_library("demo"){deps=[":impl"]}"#;
        let pipeline = Pipeline::new(PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Napi)],
            ..PipelineConfig::all().with_jobs(1)
        });
        for (extra, expected) in [("", 1), ("shared_library(\"other\"){deps=[\":impl\"]}", 0)] {
            std::fs::write(dir.path().join("BUILD.gn"), format!("{gn}\n{extra}")).unwrap();
            let result = pipeline.run(dir.path()).unwrap();
            let native = result.programs.cxx.unwrap();
            let managed = EcmaBridgeFacts::collect(&result.programs.ecma.unwrap());
            let saved = serde_json::to_string(&native.bridge_facts).unwrap();
            let linked = link_facts(
                &serde_json::from_str(&saved).unwrap(),
                &managed,
                &pipeline.config().bridges,
            )
            .unwrap();
            assert_eq!(linked.napi.bridges.len(), expected, "{:?}", linked.napi);
            assert_eq!(linked.napi.coverage.sites, result.napi.coverage.sites);
            if expected > 0 {
                assert!(linked
                    .napi
                    .diagnostics
                    .iter()
                    .any(|d| d.contains("inferred NAPI module demo")));
                assert!(native
                    .program
                    .symbols
                    .function(linked.napi.bridges[0].cxx)
                    .target
                    .is_none());
            }
        }
    }

    #[test]
    fn ani_forwarded_owner_requires_agreement_and_accepts_result_wrappers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("demo.ets"),
            include_str!("../../../tests/fixtures/ani_bridge/demo.ets"),
        )
        .unwrap();
        let fixture = include_str!("../../../tests/fixtures/ani_bridge/native.cpp");
        let (prefix, body) = fixture.split_once("    NativeTable functions").unwrap();
        let (definitions, lookup) = prefix.split_once("int RegisterDemo").unwrap();
        let body = body
            .replace("return env->", "return check(env->")
            .replace("functions.size());", "functions.size()));");
        let cpp=format!("{definitions}int check(int);\nstatic int bind(ani_env *env, ani_namespace *ns) {{\n    NativeTable functions{body}\nint RegisterDemo{lookup}return bind(env,ns);\n}}");
        for (extra, expected) in [
            ("", 1),
            (
                r#"int other(ani_env *env) { ani_namespace *ns; env->FindNamespace("other", &ns); return bind(env, ns); }"#,
                0,
            ),
            (
                "int other(ani_env *env, ani_namespace *ns) { return bind(env,ns); }",
                0,
            ),
        ] {
            std::fs::write(dir.path().join("demo.cpp"), format!("{cpp}\n{extra}")).unwrap();
            let run = Pipeline::new(PipelineConfig {
                bridges: BridgeKind::IMPLEMENTED.map(BridgeSpec::new).to_vec(),
                ..PipelineConfig::all().with_jobs(1)
            })
            .run(dir.path())
            .unwrap();
            assert_eq!(run.ani.coverage.binders, Some(1));
            assert_eq!(run.ani.coverage.tables, Some(expected), "{:?}", run.ani);
            assert_eq!(run.ani.bridges.len(), expected);
        }
        let qualified = cpp
            .replace("static int bind", "namespace detail { static int bind")
            .replace("\nint RegisterDemo", "\n}\nint RegisterDemo")
            .replace("return bind(", "return detail::bind(");
        let member = cpp
            .replace(
                "static int bind",
                "struct Helper { int bind(ani_env *, ani_namespace *); };\nint Helper::bind",
            )
            .replace("return bind(", "Helper helper; return helper.bind(");
        let pipeline = Pipeline::new(PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Ani)],
            ..PipelineConfig::all().with_jobs(1)
        });
        for cpp in [qualified, member] {
            std::fs::write(dir.path().join("demo.cpp"), &cpp).unwrap();
            let run = pipeline.run(dir.path()).unwrap();
            assert_eq!(run.ani.bridges.len(), 1, "{cpp}\n{:?}", run.ani);
        }
        std::fs::write(
            dir.path().join("demo.cpp"),
            cpp.replace("static int bind", "int bind"),
        )
        .unwrap();
        std::fs::write(dir.path().join("other.cpp"), format!(r#"{definitions}
int bind(ani_env *, ani_namespace *);
int other(ani_env *env) {{ ani_namespace *ns; env->FindNamespace("other", &ns); return bind(env, ns); }}
"#)).unwrap();
        let run = Pipeline::new(PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Ani)],
            ..PipelineConfig::all().with_jobs(1)
        })
        .run(dir.path())
        .unwrap();
        assert_eq!(run.ani.coverage.binders, Some(1));
        assert!(run.ani.bridges.is_empty(), "{:?}", run.ani);
        let program = &run.programs.cxx.as_ref().unwrap().program;
        let mut calls = program
            .symbols
            .call_sites
            .iter()
            .filter(|site| site.callee_name.as_str() == "bind");
        let resolve = |site| {
            program
                .symbols
                .callees_of_with_types(site, Some(&program.types))
        };
        let first = resolve(calls.next().unwrap());
        assert_eq!(first.len(), 1);
        assert!(program.symbols.function(first[0]).is_defined);
        assert_eq!(resolve(calls.next().unwrap()), first);
    }

    #[test]
    fn napi_tracks_loads_through_arguments_returns_and_aliases() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("demo.cpp"),
            include_str!("../../../tests/fixtures/napi_bridge/native.cpp"),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("demo.js"),
            r#"
            function load(){ return requireNapiPreview('libtrace_demo.so', false); }
            function use(mod){ const alias=mod; alias.echo(); }
            let m=load(); use(m);
            require('./trace_demo.node').ping();
            function shadow(requireNapiPreview){ requireNapiPreview('trace_demo', false).fake(); }
            function mixed(x){ x.conflict(); }
            mixed(m); mixed(requireNapi('other'));
            let replaced = requireNapi('trace_demo'); replaced = {}; replaced.bad();
        "#,
        )
        .unwrap();
        let run = Pipeline::new(PipelineConfig {
            bridges: BridgeKind::IMPLEMENTED.map(BridgeSpec::new).to_vec(),
            ..PipelineConfig::all().with_jobs(1)
        })
        .run(dir.path())
        .unwrap();
        assert_eq!(run.napi.coverage.endpoints, 2, "{:?}", run.napi);
        assert_eq!(run.napi.coverage.matched, 2);
        assert_eq!(run.napi.bridges.len(), 2);
    }

    #[test]
    fn missing_node_header_recovers_unbound_property_api_in_modeled_initializer() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let source = include_str!("../../../tests/fixtures/runtime_bridge_facts/native/runtime.cpp")
            .replace(
                r#"extern "C" int napi_define_properties(napi_env, napi_value, unsigned, const napi_property_descriptor *);"#,
                "",
            );
        let (body, entry) = source
            .split_once(r#"extern "C" napi_value napi_register_module_v1"#)
            .unwrap();
        let node_entry = format!(
            "{body}\n#include <node_api.h>\nnamespace addon {{ NAPI_MODULE(IGNORED, ::Init) }}\n"
        );
        let cpp_entry = format!("{body}napi_value napi_register_module_v1{entry}");
        let native = root.join("module.cpp");
        // The prototype is visible to whole-program recovery, not to the
        // translation unit containing the modeled Node entry point.
        std::fs::write(root.join("api.cpp"), r#"
            struct napi_property_descriptor;
            extern "C" int napi_define_properties(void *, void *, unsigned, const napi_property_descriptor *);
        "#).unwrap();
        std::fs::write(
            root.join("BUILD.gn"),
            r#"
            ohos_shared_library("ets_interop_js_napi") { sources = ["module.cpp", "api.cpp"] }
        "#,
        )
        .unwrap();
        std::fs::write(
            root.join("load.ts"),
            "const v = requireNapi('ets_interop_js_napi'); v.createRuntime();",
        )
        .unwrap();
        let local_pointer = node_entry.replace(
            "    napi_define_properties(env, exports, desc.size(), desc.data());",
            "    int (*napi_define_properties)(napi_env, napi_value, unsigned, const napi_property_descriptor *) = nullptr;\n    napi_define_properties(env, exports, desc.size(), desc.data());",
        );
        let mut options = PreprocessOptions::new();
        options.missing_header_macros = &[
            trace_preproc::MissingHeaderMacro {
                header: "custom_api.h",
                language: trace_preproc::Language::Cpp,
                name: "CUSTOM_API",
                params: &["name"],
                replacement: "int name() { return 1; }",
                model: "custom-api",
            },
            trace_preproc::MissingHeaderMacro {
                header: "custom_api.h",
                language: trace_preproc::Language::Cpp,
                name: "CUSTOM_ZERO",
                params: &[],
                replacement: "int zero_entry() { return 0; }",
                model: "custom-api",
            },
        ];
        let pipeline = Pipeline::new(PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Napi)],
            ..PipelineConfig::all().with_jobs(1).with_cxx_options(options)
        });
        let qualified = node_entry.replace(
            "    napi_define_properties(",
            "    ::napi_define_properties(",
        );
        for (fixture, count) in [
            (node_entry, 1),
            (qualified, 1),
            (cpp_entry, 0),
            (local_pointer, 0),
        ] {
            std::fs::write(
                &native,
                format!("{fixture}\n#include <custom_api.h>\nCUSTOM_API(custom_entry)\nCUSTOM_ZERO(\n)\n"),
            )
            .unwrap();
            let run = pipeline.run(root).unwrap();
            assert_eq!(run.napi.coverage.tables, Some(count), "{:?}", run.napi);
            assert_eq!(run.napi.bridges.len(), count, "{:?}", run.napi);
            let cxx = &run.programs.cxx.as_ref().unwrap().program;
            assert!(cxx
                .symbols
                .functions
                .iter()
                .any(|f| f.name == "custom_entry" && f.is_defined));
            assert!(cxx
                .symbols
                .functions
                .iter()
                .any(|f| f.name == "zero_entry" && f.is_defined));
            if count == 1 {
                let sites: Vec<_> = cxx
                    .symbols
                    .call_sites
                    .iter()
                    .filter(|site| {
                        site.callee_name.as_str().trim_start_matches("::")
                            == "napi_define_properties"
                    })
                    .collect();
                assert!(
                    sites.iter().any(|site| {
                        if site.callee_name.as_str().starts_with("::") {
                            site.callee_fn_id.is_some_and(|id| {
                                let target = cxx.symbols.function(id);
                                !target.is_defined && target.name == "::napi_define_properties"
                            })
                        } else {
                            !site.is_direct
                                && site.callee_var.is_none()
                                && site.callee_fn_id.is_none()
                        }
                    }),
                    "{sites:?}"
                );
                let ecma = EcmaBridgeFacts::collect(run.programs.ecma.as_ref().unwrap());
                let native = &run.programs.cxx.as_ref().unwrap().bridge_facts;
                let offline = link_facts(native, &ecma, &pipeline.config.bridges).unwrap();
                assert_eq!(offline.napi.coverage.sites, run.napi.coverage.sites);
            }
        }
    }

    #[test]
    fn missing_node_header_model_uses_invocation_line_and_rejects_blank_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let fixture =
            include_str!("../../../tests/fixtures/runtime_bridge_facts/native/runtime.cpp");
        let (body, _) = fixture
            .split_once("extern \"C\" napi_value napi_register_module_v1")
            .unwrap();
        std::fs::write(root.join("load.js"), "requireNapi('demo').createRuntime();").unwrap();
        std::fs::write(
            root.join("BUILD.gn"),
            r#"shared_library("demo") { sources = ["module.cpp"] }"#,
        )
        .unwrap();
        let pipeline = Pipeline::new(PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Napi)],
            ..PipelineConfig::all().with_jobs(1)
        });
        let prefix = format!("{body}\n#include <node_api.h>\n#include \"wrapper.h\"\n");
        for (wrapper, invocation, expected) in [
            ("NAPI_MODULE(dummy,x)", "REGISTER(Init)", 1),
            ("NAPI_MODULE(,x)", "REGISTER(Init)", 0),
            ("NAPI_MODULE(dummy,x)", "NAPI_MODULE(\n, Init)", 0),
        ] {
            std::fs::write(
                root.join("wrapper.h"),
                format!("\n#define REGISTER(x) {wrapper}\n"),
            )
            .unwrap();
            std::fs::write(root.join("module.cpp"), format!("{prefix}{invocation}\n")).unwrap();
            let run = pipeline.run(root).unwrap();
            assert_eq!(run.napi.bridges.len(), expected, "{:?}", run.napi);
            assert_eq!(run.napi.coverage.binders, Some(expected));
            let native = run.programs.cxx.unwrap();
            let line = prefix.lines().count() as u32 + 1;
            let modeled: Vec<_> = native
                .program
                .diagnostics
                .iter()
                .filter(|d| d.message.starts_with("node-module-v1:"))
                .collect();
            let [diagnostic] = modeled.as_slice() else {
                panic!("{modeled:?}")
            };
            assert!(
                native.program.symbols.files[diagnostic.file.unwrap().0 as usize]
                    .path
                    .ends_with("module.cpp")
            );
            assert_eq!(diagnostic.line, line, "{invocation}");
            assert!(native
                .bridge_facts
                .napi
                .diagnostics
                .iter()
                .any(|d| d.contains(&format!("module.cpp:{line}: {}", diagnostic.message))));
        }
    }

    #[test]
    fn napi_registration_uses_the_shared_library_copy_of_a_source_set() {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in [
            (
                "native.cpp",
                include_str!("../../../tests/fixtures/runtime_bridge_facts/native/runtime.cpp"),
            ),
            (
                "load.ts",
                "const v = requireNapi('ets_interop_js_napi'); v.createRuntime();",
            ),
            (
                "BUILD.gn",
                r#"
                ohos_source_set("impl") { sources = ["native.cpp"] }
                ohos_shared_library("ets_interop_js_napi") { deps = [":impl"] }
            "#,
            ),
        ] {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        let file = dir.path().join("native.cpp");
        let source = std::fs::read_to_string(&file)
            .unwrap()
            .replace(
                "template<typename T> struct array",
                "template<typename T, unsigned N = 1> struct array",
            )
            .replace(
                "const std::array desc",
                "constexpr std::array<napi_property_descriptor, 1> desc",
            )
            .replace("T slot;", "T slots[N];")
            .replace(
                "const T *data() const { return &slot; }",
                "const T *data() const { return slots; }",
            )
            .replace(" desc = {", " desc = {{")
            .replace(
                "};\n    napi_define_properties",
                "}};\n    napi_define_properties",
            );
        std::fs::write(file, source).unwrap();
        let pipeline = Pipeline::new(PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Napi)],
            ..PipelineConfig::all().with_jobs(1)
        });
        let run = pipeline.run(dir.path()).unwrap();
        assert_eq!(run.napi.coverage.binders, Some(1));
        let [bridge] = run.napi.bridges.as_slice() else {
            panic!("{:?}", run.napi)
        };
        let native = run.programs.cxx.unwrap().program;
        let owner = native.symbols.function(bridge.cxx).target.unwrap();
        assert!(native
            .link_targets
            .iter()
            .any(|target| target.id == owner && target.name.ends_with(":ets_interop_js_napi")));

        let build = dir.path().join("BUILD.gn");
        let shared = std::fs::read_to_string(&build).unwrap();
        std::fs::write(
            dir.path().join("other.js"),
            "requireNapiPreview('other.so', false).createRuntime();",
        )
        .unwrap();
        for (spec, binders) in [
            (
                format!(
                    r#"{shared}
                ohos_shared_library("other") {{ deps = [":impl"] }}"#
                ),
                3,
            ),
            (
                r#"source_set("other.node") { sources = ["native.cpp"] }"#.into(),
                1,
            ),
        ] {
            std::fs::write(&build, spec).unwrap();
            let run = pipeline.run(dir.path()).unwrap();
            assert_eq!(run.napi.coverage.binders, Some(binders), "{:?}", run.napi);
            assert!(run.napi.bridges.is_empty(), "{:?}", run.napi);
            assert!(run
                .programs
                .cxx
                .unwrap()
                .bridge_facts
                .napi
                .modules
                .is_empty());
        }
    }

    #[test]
    fn napi_member_provenance_precedes_annotations_and_requires_agreement() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("demo.ts"),
            r#"
            import { replaceUnknown } from './replace';
            class Demo { echo() {} }
            class Factory { load() { return requireNapi('demo'); } }
            class AnnotatedFactory { load() { return requireNapi('wrong'); } }
            export function method() { const c = new Factory(); c.load().echo(); }
            function replace(factory: Factory) { factory.load = () => ({ echo() {} }); }
            export function replacedLoaderMethod() {
                const factory = new Factory(); replace(factory); factory.load().echo();
            }
            export function replacedLoaderMethodAcrossModules() {
                const factory = new Factory(); replaceUnknown(factory, 'load'); factory.load().echo();
            }
            export function nativeMethod() {
                const native: AnnotatedFactory = requireNapi('demo'); native.load().echo();
            }
            export function typed() { const native: Demo = requireNapi('demo'); native.echo(); }
            export function ordinary(native: Demo) { native.echo(); }
            class Accessor { get echo() { return () => {}; } }
            export function typedGetter() { const native: Accessor = requireNapi('demo'); native.echo(); }
            export function ordinaryGetter(native: Accessor) { native.echo(); }
            export function compound() { let mod = requireNapi('demo'); mod += ''; mod.echo(); }
            export function update() { let mod = requireNapi('demo'); ++mod; mod.echo(); }
            export function reusedVar() {
                var native = requireNapi('demo');
                for (var native of [{ echo() {} }]) native.echo();
            }
            export function replacedMember() {
                const native = requireNapi('demo'); native.echo = () => {}; native.echo();
            }
            export function replacedViaAlias() {
                const native = requireNapi('demo'); const alias = native;
                alias['echo'] = () => {}; native.echo();
            }
            export function readThroughAlias() {
                const native = requireNapi('demo'); const alias = native;
                native.echo = () => {}; alias.echo();
            }
            function readThroughParameter(value) { value.echo(); }
            export function passReplaced() {
                const native = requireNapi('demo'); native.echo = () => {};
                readThroughParameter(native);
            }
            export function unrelatedMember() {
                const native = requireNapi('demo'); native.other = () => {}; native.echo();
            }
            export function arrayWrite() {
                let mod = requireNapi('demo'); [mod] = [{ echo() {} }]; mod.echo();
            }
            export function objectWrite() {
                let mod = requireNapi('demo'); ({ value: [mod = {}] } = { value: [{}] }); mod.echo();
            }
            export function objectShorthandWrite() {
                let mod = requireNapi('demo'); ({ mod } = { mod: {} }); mod.echo();
            }
            export function patternRead() {
                const native = requireNapi('demo'); let slot; ({ [native]: slot = native } = {});
                native.echo();
            }
            export function fork() {
                const mod = flag ? requireNapi('demo') : { echo() {} }; mod.echo();
            }
            function maybeReturn() {
                if (flag) return requireNapi('demo');
                return { echo() {} };
            }
            export function wrapper() { maybeReturn().echo(); }
            function maybeUndefined() { if (flag) return requireNapi('demo'); }
            export function implicit() { maybeUndefined().echo(); }
            function alwaysReturns() {
                if (flag) return requireNapi('demo');
                else return requireNapi('demo');
            }
            export function verifiedWrapper() { alwaysReturns().echo(); }
            export function global() {
                globalThis.slot = globalThis.requireNapi('demo');
                globalThis.slot.echo();
            }
            export function globalCompeting() {
                globalThis.slot = globalThis.requireNapi('demo');
                globalThis.slot.echo();
                if (flag) globalThis.slot++;
            }
            function localGlobal(globalThis) { globalThis.requireNapi = () => ({}); }
            export function bareShadow() {
                { let requireNapi; requireNapi = () => ({}); }
                requireNapi('demo').echo();
            }
        "#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("replace.ts"),
            "export function replaceUnknown(factory: any, key: string) { factory[key] = () => ({}); }",
        )
        .unwrap();
        let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
        let callees = |name: &str| -> Vec<&str> {
            ecma.program
                .symbols
                .call_sites
                .iter()
                .filter_map(|site| {
                    let caller = ecma.facts.function(site.caller)?;
                    if caller.name != name || !site.callee_name.as_str().ends_with(".echo") {
                        return None;
                    }
                    Some(
                        ecma.facts
                            .function(site.callee_fn_id?)?
                            .qualified_name
                            .as_str(),
                    )
                })
                .collect()
        };
        for name in [
            "typed",
            "typedGetter",
            "method",
            "unrelatedMember",
            "bareShadow",
            "patternRead",
            "verifiedWrapper",
            "global",
        ] {
            assert_eq!(callees(name), ["@ohos.demo#echo"], "{name}");
        }
        assert_eq!(callees("ordinary"), ["Demo.echo"]);
        assert_eq!(callees("ordinaryGetter"), ["Accessor.echo"]);
        for name in [
            "compound",
            "update",
            "reusedVar",
            "replacedMember",
            "replacedViaAlias",
            "readThroughAlias",
            "readThroughParameter",
            "arrayWrite",
            "objectWrite",
            "objectShorthandWrite",
            "fork",
            "wrapper",
            "implicit",
            "globalCompeting",
        ] {
            let targets = callees(name);
            assert_eq!(targets.len(), 1, "{name}");
            assert_ne!(targets[0], "@ohos.demo#echo", "{name}");
        }
        assert_eq!(callees("replacedLoaderMethod"), ["factory.load().echo"]);
        assert_eq!(
            callees("replacedLoaderMethodAcrossModules"),
            ["factory.load().echo"]
        );
        assert_eq!(callees("nativeMethod"), ["native.load().echo"]);
    }

    #[test]
    fn napi_node_writes_follow_cached_paths_and_preserve_hyphenated_names() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("main.js"),
            r#"
            const addon = require('./my-addon.node');
            const alias = addon;
            alias.echo = replacement;
            require('./my-addon.node').echo();
            require('./sub/../my-addon.node').echo();
            require('./my-addon.node').other();
            addon.intact = replacement;
            require('./sub/my-addon.node').intact();
            const dynamic = require('./dynamic.node');
            dynamic[key] = replacement;
            require('./dynamic.node').unknown();
            requireNapiPreview('libmy-addon.so', false).preview();
            "#,
        )
        .unwrap();
        let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
        let mut exports: Vec<_> = ecma
            .facts
            .napi_members
            .values()
            .map(|member| (member.module_name.as_str(), member.export_name.as_str()))
            .collect();
        exports.sort_unstable();
        assert_eq!(
            exports,
            [
                ("my-addon", "intact"),
                ("my-addon", "other"),
                ("my-addon", "preview")
            ]
        );
    }

    #[test]
    fn napi_node_bare_requests_do_not_supply_filename_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for path in ["a", "b", "node_modules/pkg"] {
            std::fs::create_dir_all(root.join(path)).unwrap();
        }
        std::fs::write(root.join("node_modules/pkg/demo.node"), "").unwrap();
        std::fs::write(
            root.join("a/use.js"),
            "const addon = require('pkg/demo.node'); addon.ping = replacement; addon.other();",
        )
        .unwrap();
        let absolute = root
            .join("absolute.node")
            .to_str()
            .unwrap()
            .replace('\\', "/");
        let absolute = serde_json::to_string(&absolute).unwrap();
        std::fs::write(
            root.join("b/use.js"),
            format!(
                r#"
            require('pkg/demo.node').ping();
            require('demo.node').literal();
            require('../addons/explicit.node').intact();
            require('./local.node').local();
            require({absolute}).absolute();
        "#
            ),
        )
        .unwrap();
        let ecma = trace_ecma::build_program(root, &Default::default()).unwrap();
        let mut exports: Vec<_> = ecma
            .facts
            .napi_members
            .values()
            .map(|member| (member.module_name.as_str(), member.export_name.as_str()))
            .collect();
        exports.sort_unstable();
        assert_eq!(
            exports,
            [
                ("absolute", "absolute"),
                ("explicit", "intact"),
                ("local", "local")
            ]
        );
    }

    #[test]
    fn napi_node_unsupported_entry_points_remain_competing_modules() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let supported =
            include_str!("../../../tests/fixtures/runtime_bridge_facts/native/runtime.cpp");
        let commands: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|name| {
                serde_json::json!({"directory": ".", "file": format!("{name}.cpp"),
                "arguments": ["c++", "-c", &format!("{name}.cpp"), "-o", &format!("{name}.o")]})
            })
            .collect();
        let links: Vec<_> = ["a", "b"].into_iter().map(|name| {
            serde_json::json!({"directory": ".",
                "arguments": ["c++", "-shared", &format!("{name}.o"), "-o", &format!("{name}/demo.node")]})
        }).collect();
        std::fs::write(
            root.join("compile_commands.json"),
            serde_json::to_vec(&commands).unwrap(),
        )
        .unwrap();
        std::fs::write(
            root.join("link_commands.json"),
            serde_json::to_vec(&links).unwrap(),
        )
        .unwrap();
        std::fs::write(root.join("a.cpp"), supported).unwrap();
        std::fs::write(root.join("b.cpp"), "void Setup() {}").unwrap();
        std::fs::write(
            root.join("load.js"),
            "require('./a/demo.node').createRuntime();",
        )
        .unwrap();
        let pipeline = Pipeline::new(PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Napi)],
            ..PipelineConfig::all().with_jobs(1)
        });
        assert_eq!(pipeline.run(root).unwrap().napi.bridges.len(), 1);

        std::fs::write(
            root.join("load.js"),
            "require('./b/demo.node').createRuntime();",
        )
        .unwrap();
        for initializer in ["Setup(); return Init(env, exports);", "return exports;"] {
            let source = supported.replace("return Init(env, exports);", initializer);
            std::fs::write(root.join("b.cpp"), format!("void Setup() {{}}\n{source}")).unwrap();
            let run = pipeline.run(root).unwrap();
            assert!(run.napi.bridges.is_empty(), "{initializer}: {:?}", run.napi);
            assert_eq!(run.napi.coverage.binders, Some(2));
            assert_eq!(run.napi.coverage.tables, Some(1));
            assert!(run
                .napi
                .diagnostics
                .iter()
                .any(|message| message.starts_with("unsupported NAPI initializer")));
            assert!(run
                .napi
                .diagnostics
                .iter()
                .any(|message| message == "ambiguous NAPI module demo"));
            let ecma = EcmaBridgeFacts::collect(run.programs.ecma.as_ref().unwrap());
            let native = &run.programs.cxx.as_ref().unwrap().bridge_facts;
            let offline = link_facts(native, &ecma, &pipeline.config.bridges).unwrap();
            assert!(offline.napi.bridges.is_empty());
            assert_eq!(offline.napi.diagnostics, run.napi.diagnostics);
        }
    }

    #[test]
    fn napi_unknown_member_writes_invalidate_every_export_through_aliases() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("main.ts"),
            r#"
            function call(value) { value.echo(); value.other(); }
            export function dynamic(key) {
                const native = requireNapi('dynamic'); const alias = native;
                native[key] = () => {}; call(alias);
            }
            export function computed() {
                const native = requireNapi('computed'); const alias = native;
                alias['ec' + 'ho'] = () => {}; native.echo(); native.other();
            }
            requireNapi('intact').echo();
            "#,
        )
        .unwrap();
        let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
        let exports: Vec<_> = ecma
            .facts
            .napi_members
            .values()
            .map(|member| (member.module_name.as_str(), member.export_name.as_str()))
            .collect();
        assert_eq!(exports, [("intact", "echo")]);
    }

    #[test]
    fn napi_global_slot_use_requires_no_intervening_calls() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("main.ts"),
            r#"
            function overwrite() { globalThis.slot = {}; }
            export function replaced() {
                globalThis.slot = globalThis.requireNapi('replaced');
                overwrite();
                globalThis.slot.echo();
            }
            export function constructed() {
                globalThis.slot = globalThis.requireNapi('constructed');
                new Unknown();
                globalThis.slot.echo();
            }
            export function aliasWrite() {
                const alias = globalThis;
                globalThis.aliased = requireNapi('aliased');
                alias.aliased = { echo() {} };
                globalThis.aliased.echo();
            }
            export function repeated() {
                globalThis.slot = globalThis.requireNapi('repeated');
                globalThis.slot.first();
                globalThis.slot.echo();
            }
            export function looped(flag) {
                globalThis.slot = globalThis.requireNapi('looped');
                while (flag) { globalThis.slot.echo(); overwrite(); }
            }
            export function immediate() {
                globalThis.slot = globalThis.requireNapi('immediate')
                function later() { overwrite(); }
                return globalThis.slot.echo(overwrite());
            }
            export function nested() {
                globalThis.slot = requireNapi('nested');
                function unused() { globalThis.slot = {}; }
                globalThis.slot.echo();
            }
            export function arrow() {
                globalThis.slot = requireNapi('arrow');
                const unused = () => { globalThis.slot = {}; };
                globalThis.slot.echo();
            }
            export function invokeNested() {
                globalThis.slot = requireNapi('called');
                function overwriteSlot() { globalThis.slot = {}; }
                overwriteSlot();
                globalThis.slot.echo();
            }
            export function computedName() {
                globalThis.slot = requireNapi('computed');
                const local = { [(globalThis.slot = {}, 'method')]() {} };
                globalThis.slot.echo();
            }
            "#,
        )
        .unwrap();
        let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
        let mut exports: Vec<_> = ecma
            .facts
            .napi_members
            .values()
            .map(|member| (member.module_name.as_str(), member.export_name.as_str()))
            .collect();
        exports.sort_unstable();
        assert_eq!(
            exports,
            [
                ("arrow", "echo"),
                ("immediate", "echo"),
                ("nested", "echo"),
                ("repeated", "first")
            ]
        );
    }

    #[test]
    fn napi_loader_writes_block_matching_loads_in_other_modules() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("a-load.ts"),
            r#"
            export function load() {
                requireNapi('demo').direct();
                globalThis.slot = globalThis.requireNapi('demo'); globalThis.slot.slotExport();
                require('./demo.node').nodeExport();
                requireNapiPreview('demo.so').preview();
            }
            "#,
        )
        .unwrap();
        for (writer, expected) in [
            (
                "globalThis.requireNapi = substitute;",
                &["nodeExport", "preview"][..],
            ),
            (
                "function replace() { globalThis['requireNapi'] = substitute; } replace();",
                &["nodeExport", "preview"],
            ),
            (
                "function replace(x = (globalThis.requireNapi = substitute)) {} replace();",
                &["nodeExport", "preview"],
            ),
            (
                "const replace = (x = (globalThis.requireNapi = substitute)) => {}; replace();",
                &["nodeExport", "preview"],
            ),
            (
                "function replace({x = (globalThis.requireNapi = substitute)}) {} replace({});",
                &["nodeExport", "preview"],
            ),
            (
                "function replace() { requireNapi = substitute; } replace();",
                &["nodeExport", "preview"],
            ),
            (
                "require = substitute;",
                &["direct", "preview", "slotExport"],
            ),
            (
                "const globals = globalThis; const alias = globals; alias['requireNapi'] = substitute;",
                &["nodeExport", "preview"],
            ),
            (
                "let globals; globals = globalThis; globals.requireNapi = substitute;",
                &["nodeExport", "preview"],
            ),
            (
                "function replace(globalThis) { const alias = globalThis; alias.requireNapi = substitute; }",
                &["direct", "nodeExport", "preview", "slotExport"],
            ),
            ("const globals = globalThis; globals[key] = substitute;", &[]),
            ("globalThis[key] = substitute;", &[]),
        ] {
            std::fs::write(dir.path().join("z-write.ts"), writer).unwrap();
            let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
            let mut exports: Vec<_> = ecma
                .facts
                .napi_members
                .values()
                .map(|member| member.export_name.as_str())
                .collect();
            exports.sort_unstable();
            assert_eq!(exports, expected, "{writer}");
        }
    }

    #[test]
    fn napi_member_writes_follow_arguments_across_modules() {
        let dir = tempfile::tempdir().unwrap();
        for (name, source) in [
            (
                "main.ts",
                r#"
                import { relay } from './relay';
                const native = requireNapi('demo');
                const arg = native;
                relay(arg);
                native.echo();
                native.other();
                requireNapi('intact').echo();
            "#,
            ),
            (
                "relay.ts",
                r#"
                import { overwrite } from './write';
                export function relay(o: any) { overwrite(o); }
            "#,
            ),
            (
                "write.ts",
                "export function overwrite(o: any) { const alias = o; alias.echo = () => {}; }",
            ),
        ] {
            std::fs::write(dir.path().join(name), source).unwrap();
        }
        let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
        let mut exports: Vec<_> = ecma
            .facts
            .napi_members
            .values()
            .map(|member| (member.module_name.as_str(), member.export_name.as_str()))
            .collect();
        exports.sort_unstable();
        assert_eq!(exports, [("demo", "other"), ("intact", "echo")]);
        let site = ecma
            .program
            .symbols
            .call_sites
            .iter()
            .find(|site| site.callee_name.as_str() == "native.echo")
            .unwrap();
        assert_eq!(
            ecma.facts
                .function(site.callee_fn_id.unwrap())
                .unwrap()
                .qualified_name,
            "native.echo"
        );
    }

    #[test]
    fn napi_wrapper_proofs_respect_rest_bindings_loop_writes_and_replaced_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("main.ts"),
            r#"
            function rest(...items: any[]) { items.map(value => value); }
            const arrow = (...items: any[]) => items.forEach(value => value);
            rest(requireNapi('rest'));
            arrow(requireNapi('arrow'));

            function arrayLoop() {
                var value = requireNapi('array_loop');
                for (var [value] of [[{}]]) {}
                value.echo();
            }
            function objectLoop() {
                var value = requireNapi('object_loop');
                for (var { nested: [value] } of [{ nested: [{}] }]) {
                    let value = requireNapi('shadowed');
                    value.echo();
                }
                value.echo();
            }
            function destructured() {
                var api = requireNapi('destructured');
                var {api} = {api: {echo() {}}};
                api.echo();
            }
            const {requireNapiPreview} = {requireNapiPreview: () => ({echo() {}})};
            requireNapiPreview('shadowed_preview.so').echo();

            function consume(value) { value.echo(); }
            function other(value) { value.other(); }
            consume(requireNapi('reassigned'));
            other(requireNapi('competing'));
            let alias = other;
            alias = consume;
            alias({ echo() {}, other() {} });

            function singleTarget(value) { value.echo(); }
            singleTarget(requireNapi('single_target'));
            let assigned;
            assigned = singleTarget;
            assigned({ echo() {} });

            function stable(value) { value.echo(); }
            const unchanged = stable;
            unchanged(requireNapi('stable'));

            class Replaced {
                constructor() { this.load = () => ({ echo() {} }); }
                load() { return requireNapi('replaced'); }
            }
            class ReplacedByCopy {
                constructor() { const alias = this; alias['load'] = () => ({ echo() {} }); }
                load() { return requireNapi('replaced_by_copy'); }
            }
            class Intact {
                constructor() { this.other = () => {}; }
                load() { return requireNapi('intact'); }
            }
            const replaced = new Replaced();
            replaced.load().echo();
            new ReplacedByCopy().load().echo();
            new Intact().load().echo();
            "#,
        )
        .unwrap();
        let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
        let mut exports: Vec<_> = ecma
            .facts
            .napi_members
            .values()
            .map(|member| (member.module_name.as_str(), member.export_name.as_str()))
            .collect();
        exports.sort_unstable();
        assert_eq!(
            exports,
            [("intact", "echo"), ("shadowed", "echo"), ("stable", "echo")]
        );
    }

    #[test]
    fn napi_return_aliases_invalidate_writes_before_proving_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        for (file, source) in [
            (
                "main.ts",
                r#"
                function identity(x) { return x; }
                class Factory { load() { return requireNapi('replaced'); } }
                const f = new Factory();
                const alias = identity(f);
                alias.load = () => ({ echo() {} });
                f.load().echo();

                class Replaced {
                    constructor() { this.load = () => ({ echo() {} }); }
                    load() { return requireNapi('this_replaced'); }
                    run() { this.load().echo(); }
                }
                class Intact {
                    load() { return requireNapi('intact'); }
                    run() { this.load().echo(); }
                }
                new Replaced().run();
                new Intact().run();

                async function promise() { return requireNapi('promise'); }
                function* generator() { return requireNapi('iterator'); }
                promise().then(console.log);
                generator().next();

                const api = requireNapi('returned_receiver');
                function get() { return api; }
                get().echo = () => 1;
                api.echo();
            "#,
            ),
            (
                "nested.ts",
                r#"
                const api = requireNapi('unknown_receiver');
                const box = { m: api };
                box.m.echo = () => {};
                api.echo();
                api.ping();
            "#,
            ),
        ] {
            std::fs::write(dir.path().join(file), source).unwrap();
        }
        let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
        let mut exports: Vec<_> = ecma
            .facts
            .napi_members
            .values()
            .map(|member| (member.module_name.as_str(), member.export_name.as_str()))
            .collect();
        exports.sort_unstable();
        assert_eq!(exports, [("intact", "echo"), ("unknown_receiver", "ping")]);
    }

    #[test]
    fn napi_getters_and_methods_require_an_indexed_receiver_origin() {
        for (source, expected) in [
            ("class F { get load() { return requireNapi('demo'); } } new F().load.echo();", true),
            ("class F { get load() { return requireNapi('demo'); } } const x: F = requireNapi('other'); x.load.echo();", false),
            ("class F { get load() { return requireNapi('demo'); } } const x: F = { load: { echo() {} } }; x.load.echo();", false),
            ("class F { load() { return requireNapi('demo'); } } new F().load().echo();", true),
            ("class F { load() { return requireNapi('demo'); } } const x: F = new Fake(); x.load().echo();", false),
            ("class F { load() { return requireNapi('demo'); } } const x: F = new Fake(); const load = x.load; load().echo();", false),
            ("class F { load() { return requireNapi('demo'); } } let C: any = F; C = Fake; new C().load().echo();", false),
            ("class F { load() { return requireNapi('demo'); } } F = Fake; new F().load().echo();", false),
            ("class F { constructor() { return { load() {} }; } load() { return requireNapi('demo'); } } new F().load().echo();", false),
            ("class B { constructor() { this.load = () => ({}); } } class F extends B { load() { return requireNapi('demo'); } } new F().load().echo();", false),
            ("class F { constructor() { this.poison(); } poison() { this.load = () => ({}); } load() { return requireNapi('demo'); } run() { this.load().echo(); } } new F().run();", false),
            ("class F { static load() { return requireNapi('demo'); } } const K = F; K.load().echo();", true),
            ("namespace N { export function load() { return requireNapi('demo'); } } N.load().echo();", true),
            ("class F { static load() { return requireNapi('demo'); } } let K = F; K = { load() {} }; K.load().echo();", false),
            ("class F { static load() { return requireNapi('demo'); } } F.load = () => ({}); F.load().echo();", false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("main.ts"), source).unwrap();
            let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
            let found = ecma.facts.napi_members.values().any(|member| member.export_name == "echo");
            assert_eq!(found, expected, "{source}");
        }
    }

    #[test]
    fn napi_this_origin_ignores_mutation_only_edges_and_escaped_methods() {
        let dir = tempfile::tempdir().unwrap();
        let source = r#"
            class F {
                load() { return requireNapi('demo'); }
                run() { this.load().echo(); }
            }
            function maybe(flag: boolean): F {
                if (flag) return new F();
                return { load() { return { echo() {} }; } } as any;
            }
        "#;
        for (extra, expected) in [
            ("new F().run();", true),
            ("const dummy: any = {}; dummy.x = 1; new F().run();", true),
            ("const m: F = maybe(false); m.run();", false),
            ("const dummy: any = {}; dummy.x = 1; const m: F = maybe(false); m.run();", false),
            ("const f = new F(); f.run(); const run = f.run; run();", false),
            ("const f = new F(); f.run(); invoke(f.run); function invoke(fn) { fn.call({ load() { return {echo() {}}; } }); }", false),
            ("new F().run(); function getRun() { return new F().run; } getRun().call(fake);", false),
            ("const f = new F(); f.run(); function call(fn = f.run) { fn.call(fake); } call();", false),
        ] {
            std::fs::write(dir.path().join("main.ts"), format!("{source}\n{extra}")).unwrap();
            let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
            assert_eq!(!ecma.facts.napi_members.is_empty(), expected, "{extra}");
        }
    }

    #[test]
    fn napi_recursive_this_keeps_the_callers_receiver_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let class = "class F { load() { return requireNapi('demo'); } run(n) { if (n) this.run(n - 1); this.load().echo(); } }";
        for (calls, expected) in [
            ("new F().run(1);", true),
            ("", false),
            ("new F().run(1); const f: F = fake; f.run(1);", false),
            (
                "new F().run(1); const f = new F(); f.load = () => ({}); f.run(1);",
                false,
            ),
        ] {
            std::fs::write(dir.path().join("main.ts"), format!("{class}\n{calls}")).unwrap();
            let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
            assert_eq!(
                ecma.facts
                    .napi_members
                    .values()
                    .any(|member| member.export_name == "echo"),
                expected,
                "{calls}"
            );
        }
    }

    #[test]
    fn napi_reads_of_static_storage_require_the_original_object() {
        let dir = tempfile::tempdir().unwrap();
        for (source, expected) in [
            ("class C { static m = requireNapi('demo'); } const K = C; K.m.echo();", true),
            ("const C = class { static m = requireNapi('demo'); }; C.m.echo();", true),
            ("class C { static m = requireNapi('demo'); } const K = C; const x = K['m']; x.echo();", true),
            ("class C { static m = requireNapi('demo'); } let K = C; K = { m: { echo() {} } }; K.m.echo();", false),
            ("class C { static m = requireNapi('demo'); } let K = C; K = { m: { echo() {} } }; K['m'].echo();", false),
            ("class C { static m = requireNapi('demo'); } let K = C; K = { m: { echo() {} } }; const x = K.m; x.echo();", false),
            ("class C { static m = requireNapi('demo'); } C = { m: { echo() {} } }; C.m.echo();", false),
            ("namespace N { export const m = requireNapi('demo'); } const K = N; K.m.echo();", true),
            ("namespace N { export const m = requireNapi('demo'); } let K = N; K = { m: { echo() {} } }; K.m.echo();", false),
            ("class C { static m = requireNapi('demo'); static run() { this.m.echo(); } } C.run();", true),
            ("class C { static m = requireNapi('demo'); static { this.m.echo(); } }", true),
            ("class C { static m = requireNapi('demo'); static run() { this.m.echo(); } } class Sub extends C { static m = { echo() {} }; } Sub.run();", false),
            ("class C { static m = requireNapi('demo'); static run() { this.m.echo(); } } class Sub extends C { static m = { echo() {} }; } C.run(); Sub.run();", false),
            ("namespace N { export class C { static m = requireNapi('demo'); } } N.C.m.echo();", true),
            ("namespace N { export class C { static m = requireNapi('demo'); } } N = { C: { m: { echo() {} } } }; N.C.m.echo();", false),
            ("namespace N { export class C { static m = requireNapi('demo'); } } const K = N; K.C = {}; N.C.m.echo();", false),
            ("namespace N { export class C { static m = requireNapi('demo'); } } N['C'] = {}; N.C.m.echo();", false),
            ("namespace N { export class C { static load() { return requireNapi('demo'); } } } const K = N; K[key] = {}; N.C.load().echo();", false),
            ("namespace N { export class C { static load() { return requireNapi('demo'); } } } const box = { n: N }; box.n.C = {}; N.C.load().echo();", false),
            ("namespace N { export class C { static m = requireNapi('demo'); } } const args = [N]; function replace(x) { x.C = {}; } replace(...args); N.C.m.echo();", false),
            ("namespace A { export namespace B { export class C { static m = requireNapi('demo'); } } } const K = A; K.B = {}; A.B.C.m.echo();", false),
            ("namespace N { export class C { static m = requireNapi('demo'); } } const K = N; K.other = {}; N.C.m.echo();", true),
            ("class C { static m = requireNapi('demo'); static { const s = this; s.m = {}; } } C.m.echo();", false),
            ("class C { static load() { return requireNapi('demo'); } static { const s = this; s.load = () => ({}); } } C.load().echo();", false),
            ("function poison(c) { c.m = {}; } class C { static m = requireNapi('demo'); static other = poison(this); } C.m.echo();", false),
            ("class C { static m = requireNapi('demo'); static self = this; } C.self.m = {}; C.m.echo();", false),
            ("class C { static m = requireNapi('demo'); static run() { this.m.echo(); } } class Sub extends (flag ? C : Object) {} C.run();", false),
            ("class C { static m = requireNapi('demo'); static run() { this.m.echo(); } } class Other {} let B = Other; B = C; class Sub extends B {} C.run();", false),
            ("class C { static m = requireNapi('demo'); static run() { this.m.echo(); } } function id(x) { return x; } class Sub extends id(C) {} C.run();", false),
            ("class C { static m = requireNapi('demo'); static run() { this.m.echo(); } } class Sub extends mixin(C) {} C.run();", false),
            ("class C { static m = requireNapi('demo'); static run() { this.m.echo(); } } const holders = { C }; class Sub extends holders.C {} C.run();", false),
            ("class C { static m = requireNapi('demo'); static run() { this.m.echo(); } } class Sub extends Error {} C.run();", true),
            ("class C { static m = requireNapi('demo'); static run() { this.m.echo(); } } C.run(); invoke(C.run);", false),
        ] {
            std::fs::write(dir.path().join("main.ts"), source).unwrap();
            let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
            assert_eq!(!ecma.facts.napi_members.is_empty(), expected, "{source}");
        }
    }

    #[test]
    fn napi_writes_follow_awaited_aliases_and_unmodeled_global_receivers() {
        let dir = tempfile::tempdir().unwrap();
        for source in [
            "const api = requireNapi('demo'); async function get() { return api; } async function patch() { (await get()).echo = () => {}; api.echo(); }",
            "class F { load() { return requireNapi('demo'); } } const f = new F(); async function id(x) { return x; } async function patch() { (await id(f)).load = () => ({}); f.load().echo(); }",
            "const box = { g: globalThis }; box.g.requireNapi = fake; requireNapi('demo').echo();",
            "function run() { const box = { g: globalThis }; globalThis.slot = requireNapi('demo'); box.g.slot = { echo() {} }; globalThis.slot.echo(); }",
            "const box = { g: globalThis }; box.g[key] = fake; requireNapi('demo').echo();",
        ] {
            std::fs::write(dir.path().join("main.ts"), source).unwrap();
            let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
            assert!(ecma.facts.napi_members.is_empty(), "{source}");
        }
    }

    #[test]
    fn napi_value_reads_and_possible_arguments_preserve_mutation_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let cases = [
            ("slot alias write", "function f() { globalThis.m = requireNapi('demo'); const a = globalThis.m; a.ping = 0; globalThis.m.ping(); }", false),
            ("slot alias read", "function f() { globalThis.m = requireNapi('demo'); const a = globalThis.m; a.ping(); }", true),
            ("destructuring initializer", "const m = requireNapi('demo'); const {x = (m.ping = () => 0)} = {}; m.ping();", false),
            ("default parameter mutation", "const m = requireNapi('demo'); function change(x = m) { x.ping = 0; } change(); m.ping();", false),
            ("arrow default parameter mutation", "const m = requireNapi('demo'); const change = (x = m) => { x.ping = 0; }; change(); m.ping();", false),
            ("default parameter with no proven actual", "const m = requireNapi('demo'); function change(x = m) { x.ping(); } change();", false),
            ("default callable parameter", "function use(x) { x.ping(); } use(requireNapi('demo')); function run(fn = use) { fn({}); } run();", false),
            ("default callable binding", "function use(x) { x.ping(); } use(requireNapi('demo')); const {fn = use} = {}; fn({});", false),
            ("default in loop object pattern", "const m = requireNapi('demo'); for (const {x = m} of [{}]) { x.ping = 0; } m.ping();", false),
            ("default in loop array pattern", "const m = requireNapi('demo'); for (const [x = m] of [[]]) { x.ping = 0; } m.ping();", false),
            ("default in assignment object pattern", "const m = requireNapi('demo'); let x; ({x = m} = {}); x.ping = 0; m.ping();", false),
            ("default in assignment array pattern", "const m = requireNapi('demo'); let x; [x = m] = []; x.ping = 0; m.ping();", false),
            ("default in catch pattern", "const m = requireNapi('demo'); try { throw {}; } catch ({x = m}) { x.ping = 0; } m.ping();", false),
            ("default side effect in catch pattern", "const m = requireNapi('demo'); try { throw {}; } catch ({x = (m.ping = 0)}) {} m.ping();", false),
            ("loader replacement in catch pattern", "try { throw {}; } catch ({x = (globalThis.requireNapi = fake)}) {} requireNapi('demo').ping();", false),
            ("computed declaration pattern key", "const m = requireNapi('demo'); const {[(m.ping = 0, 'x')]: x} = {}; m.ping();", false),
            ("computed parameter pattern key", "const m = requireNapi('demo'); function run({[(m.ping = 0, 'x')]: x}) {} run({}); m.ping();", false),
            ("member target in assignment pattern", "function get() { return m; } const m = requireNapi('demo'); [get().ping] = [0]; m.ping();", false),
            ("argument after a spread", "const m = requireNapi('demo'); function change(x) { x.ping = 0; } change(...[], m); m.ping();", false),
            ("argument inside a literal spread", "const m = requireNapi('demo'); function change(x) { x.ping = 0; } change(...[m]); m.ping();", false),
            ("nonliteral spread", "const m = requireNapi('demo'); const args = [m]; function change(x) { x.ping = 0; } change(...args); m.ping();", false),
            ("nonliteral spread with a trailing argument", "const m = requireNapi('demo'); const other = {}; function getArgs() { return [m]; } function change(x) { x.ping = 0; } change(...getArgs(), other); m.ping();", false),
            ("spread parameter written through another call", "const m = requireNapi('demo'); const args = [m]; function change(x) { write(x); } function write(x) { x.ping = 0; } change(...args); m.ping();", false),
            ("spread parameter with unknown written property", "const m = requireNapi('demo'); const args = [m]; function change(x) { x[key] = 0; } change(...args); m.ping();", false),
            ("unrelated property written through a spread", "const m = requireNapi('demo'); const args = [m]; function change(x) { x.other = 0; } change(...args); m.ping();", true),
            ("write through a known argument before a spread", "const m = requireNapi('demo'); const args = [m]; const other = {}; function change(x, y) { x.ping = 0; } change(other, ...args); m.ping();", true),
            ("spread with no proven argument positions", "const m = requireNapi('demo'); function change(x) { x.ping(); } change(...[], m);", false),
            ("yield result", "function* gen() { const x = yield requireNapi('demo'); x.ping(); }", false),
            ("yield operand", "function* gen() { yield requireNapi('demo').ping(); }", true),
        ];
        let actual: Vec<_> = cases
            .iter()
            .map(|&(name, source, _)| {
                std::fs::write(dir.path().join("main.ts"), source).unwrap();
                let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
                (
                    name,
                    ecma.facts
                        .napi_members
                        .values()
                        .any(|member| member.module_name == "demo" && member.export_name == "ping"),
                )
            })
            .collect();
        assert_eq!(actual, cases.map(|(name, _, expected)| (name, expected)));
    }

    #[test]
    fn napi_tracks_wrapped_property_writes_and_ignores_non_runtime_parameters() {
        for (source, expected) in [
            ("class C { static m = requireNapi('demo'); } C.m.echo();", true),
            ("class C { static m = requireNapi('demo'); } C.m = { echo() {} } as any; C.m.echo();", false),
            ("class C { static m = requireNapi('demo'); } C.m.echo = () => {}; C.m['echo'](); C.m.echo();", false),
            ("namespace N { export let m = requireNapi('demo'); } N.m = {}; N.m.echo();", false),
            ("namespace N { export let m = requireNapi('demo'); } N.m.echo = () => {}; N.m.echo();", false),
            ("class C { static g = globalThis; } C.g.requireNapi = fake; requireNapi('demo').echo();", false),
            ("const n = requireNapi('demo'); (n satisfies any).echo = () => {}; n.echo();", false),
            ("function f(){ globalThis.slot = requireNapi('demo'); (globalThis as any).slot = {}; globalThis.slot.echo(); }", false),
            ("function f(){ globalThis.slot = requireNapi('demo'); globalThis!.slot = {}; globalThis.slot.echo(); }", false),
            ("function f(){ globalThis.slot = requireNapi('demo'); (globalThis satisfies any).slot = {}; globalThis.slot.echo(); }", false),
            ("function run(this: void, fake: any, native: any) { fake.echo(); } run({ echo() {} }, requireNapi('demo'));", false),
            ("function run(this: void, native: any) { native.echo(); } run(requireNapi('demo'));", true),
            ("function poison(this: void, target: any) { target.echo = () => {}; } const ok = requireNapi('demo'); poison(ok); ok.echo();", false),
            ("const load = async () => requireNapi('demo'); load().echo();", false),
            ("function use(x) { x.echo(); } function getUse() { return use; } use(requireNapi('demo')); getUse()({ echo() {} });", false),
            ("function use(x) { x.echo(); } class Box { get fn() { return use; } } use(requireNapi('demo')); new Box().fn({ echo() {} });", false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("main.ts"), source).unwrap();
            let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
            assert_eq!(ecma.facts.napi_members.values().any(|member| member.export_name == "echo"), expected, "{source}");
        }
    }

    #[test]
    fn napi_negative_evidence_in_modules_without_a_literal_load() {
        for (main, other) in [
            ("import { maybeLoad } from './other'; export function load(){ return requireNapi('demo'); } maybeLoad().echo();",
             "import { load } from './main'; import fallback from 'external'; export const maybeLoad = flag ? load : fallback;"),
            ("import './other'; requireNapi('demo').echo();",
             "function getGlobal() { return globalThis; } getGlobal().requireNapi = fake;"),
            ("import './other'; requireNapi('demo').echo();",
             "async function getGlobal() { return globalThis; } async function patch() { (await getGlobal()).requireNapi = fake; }"),
            ("import './other'; globalThis.slot = requireNapi('demo'); globalThis.slot.echo();",
             "const box = { g: {} }; const alias = box; Object.assign(alias, { g: globalThis }); box.g.slot = fake;"),
            ("import './other'; requireNapi('demo').echo();",
             "const box = { g: globalThis }; box.g.requireNapi = fake;"),
            ("import './other'; requireNapi('demo').echo();",
             "[globalThis][0].requireNapi = fake;"),
            ("import './other'; requireNapi('demo').echo();",
             "const globals = [globalThis]; globals[i][key] = fake;"),
            ("import { save } from './other'; const box = {}; save(box); box.g.requireNapi = fake; requireNapi('demo').echo();",
             "export function save(target) { target.g = globalThis; }"),
            ("import { breakIt } from './other'; export class F { poison() { this.load = () => ({}); } load() { return requireNapi('demo'); } } const f = new F(); breakIt(f); f.load().echo();",
             "import { F } from './main'; export function breakIt(f: F) { f.poison(); }"),
            ("import './other'; export function use(x) { x.echo(); } use(requireNapi('demo'));",
             "import { use } from './main'; function run(fn = use) { fn({}); } run();"),
            ("import { poison } from './other'; const m = requireNapi('demo'); poison({}, m); m.echo();",
             "export function poison(...items) { items[1].echo = () => {}; }"),
            ("import { poison } from './other'; const m = requireNapi('demo'); poison({}, ...[m]); m.echo();",
             "export function poison(...items) { const receiver = items[1]; receiver.echo = () => {}; }"),
            ("import { poison } from './other'; const m = requireNapi('demo'); const args = [m]; poison({}, ...args); m.echo();",
             "export function poison(...items) { items[1][key] = () => {}; }"),
            ("import { poison } from './other'; const m = requireNapi('demo'); poison(m); m.echo();",
             "export function poison(...items) { delete items[0].echo; }"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("main.ts"), main).unwrap();
            std::fs::write(dir.path().join("other.ts"), other).unwrap();
            let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
            assert!(ecma.facts.napi_members.is_empty(), "{main}");
        }
    }

    #[test]
    fn napi_global_member_reads_do_not_turn_other_writes_into_loader_writes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.ts"), "requireNapi('demo').echo();").unwrap();
        for (other, expected) in [
            ("function update(view, key) { view[key].style = 1; } globalThis.__getUIContext__();", true),
            ("const globals = globalThis; globals[key] = fake;", false),
            ("class A { g; run(fake) { this.g = globalThis; this.g.requireNapi = fake; } } new A().run(1);", false),
            ("class A { g; run(fake) { this.g = globalThis; this.g[key] = fake; } } new A().run(1);", false),
            ("const box = {}; box.g = globalThis; box.g.requireNapi = fake;", false),
            ("globalThis.box = { g: globalThis }; globalThis.box.g.requireNapi = fake;", false),
            ("globalThis.box = { g: globalThis, local: {} }; globalThis.box.local.requireNapi = fake;", true),
            ("globalThis.box = { g: globalThis }; function run(globalThis) { globalThis.box.g.requireNapi = fake; } run({ box: { g: {} } });", true),
            ("class Box { static g; } Box.g = globalThis; Box.g.requireNapi = fake;", false),
            ("class Box { static g; } Box['g'] ??= globalThis; Box.g[key] = fake;", false),
            ("class B { init() { this.g = globalThis; } run() { this.g.requireNapi = fake; } } class A extends B {} const a = new A(); a.init(); a.run();", false),
            ("class B { constructor(g) { this.g = g; } } class A extends B { constructor() { super(globalThis); } } const a = new A(); a.g.requireNapi = fake;", false),
            ("class B { init() { this.g = globalThis; } } class A extends B { run() { this.init(); this.g.requireNapi = fake; } } new A().run();", false),
            ("class B { static g = globalThis; } class A extends B {} A.g.requireNapi = fake;", false),
            ("class B { get g() { return globalThis; } } class A extends B {} new A().g.requireNapi = fake;", false),
            ("function forward(...args) { use(...args); } function use(x) { x.requireNapi = fake; } forward(globalThis);", false),
            ("const box = { g: {} }; install({ target: box, global: globalThis }); box.g.requireNapi = fake;", false),
            ("const box = { g: {} }; install([box], globalThis); box.g.requireNapi = fake;", false),
            ("class A { run() { this.g ??= globalThis; this.g.requireNapi = fake; } } new A().run();", false),
            ("class A { run() { this.requireNapi += 1; } } function patch(a: A) { a.run(); } patch(globalThis);", false),
            ("const a = [{}]; a.push(globalThis); a[1].requireNapi = fake;", false),
            ("const box = { g: {} }; Object.assign(box, { g: globalThis }); box.g.requireNapi = fake;", false),
            ("const box = { local: {} }; const other = {}; Object.assign(other, { g: globalThis }); box.local.requireNapi = fake;", true),
            ("const a = []; a.push(globalThis); a[0].requireNapi = fake;", false),
            ("const box = Object.assign({}, { g: globalThis }); box.g.requireNapi = fake;", false),
            ("class A { constructor(private g) {} } const a = new A(globalThis); a.g.requireNapi = fake;", false),
            ("const a = [globalThis]; a[0].requireNapi = fake;", false),
            ("const a = []; a[0] = globalThis; a[0].requireNapi = fake;", false),
            ("const box = {}; const alias = box; alias.g = globalThis; box.g.requireNapi = fake;", false),
            ("const box = { inner: {} }; box.inner.g = globalThis; box.inner.g.requireNapi = fake;", false),
            ("function save(target) { target.g = globalThis; } const box = {}; save(box); box.g.requireNapi = fake;", false),
            ("const inner = {}; const box = { inner }; box.inner.g = globalThis; inner.g[key] = fake;", false),
            ("const inner = {}; const box = {}; box.inner = inner; box.inner.g = globalThis; inner.g.requireNapi = fake;", false),
            ("const inner = {}; const source = {inner}; const box = {...source}; box.inner.g = globalThis; inner.g.requireNapi = fake;", false),
            ("const source = {g: globalThis}; const box = {...source}; box.g.requireNapi = fake;", false),
            ("const source = {local: {}, g: globalThis}; const box = {...source}; box.local.requireNapi = fake;", true),
            ("const target = {}; const box = {...makeBox()}; box.inner.g = globalThis; target.g.requireNapi = fake;", false),
            ("const target = {local: {}}; const box = {...makeBox()}; box.inner.g = globalThis; target.local.requireNapi = fake;", true),
            ("const box = {local: {}}; box.g = globalThis; box.local.requireNapi = fake;", true),
            ("const box = {inner: {local: {}}}; box.inner.g = globalThis; box.inner.local.requireNapi = fake;", true),
            ("const inner = {}; const other = {}; const box = { 'inner': inner, other }; box['inner'].g = globalThis; other.g.requireNapi = fake;", true),
            ("const box = {}; box.g = globalThis; const other = {}; other.g.requireNapi = fake;", true),
            ("const box = {}; function inspect(x) {} const other = {}; inspect(box); inspect(other); box.g = globalThis; other.g.requireNapi = fake;", true),
            ("const box = {}; box.next = box; const other = {}; other.g = globalThis; box.next.g.requireNapi = fake;", true),
            ("const box = { globals: globalThis }; box.globals[key] = fake;", false),
            ("(0, globalThis).requireNapi += 1;", false),
            ("(0, globalThis)['requireNapi']++;", false),
            ("(0, globalThis).requireNapi ??= fake;", false),
            ("delete (0, globalThis).requireNapi;", false),
            ("const local = {}; (globalThis, local).requireNapi += 1;", true),
        ] {
            std::fs::write(dir.path().join("other.ts"), other).unwrap();
            let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
            assert_eq!(!ecma.facts.napi_members.is_empty(), expected, "{other}");
        }
        std::fs::write(
            dir.path().join("setup.ts"),
            "globalThis.box = { g: globalThis };",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("other.ts"),
            "globalThis.box.g.requireNapi = fake;",
        )
        .unwrap();
        let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
        assert!(ecma.facts.napi_members.is_empty());
    }

    #[test]
    fn napi_opaque_calls_only_expose_their_own_arguments_and_receiver() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("main.ts"),
            "import './patch'; import './write'; requireNapi('demo').echo();",
        )
        .unwrap();
        std::fs::write(root.join("shared.ts"), "export const cache = { map: {} };").unwrap();
        std::fs::write(
            root.join("write.ts"),
            "import { cache } from './shared'; export function put(k, v) { cache.map[k] = v; }",
        )
        .unwrap();
        for (calls, expected) in [
            ("debug(globalThis); debug(cache);", true),
            ("debug(globalThis); cache.clear();", true),
            ("debug(cache, globalThis);", false),
            ("cache.set(globalThis);", false),
        ] {
            std::fs::write(
                root.join("patch.ts"),
                format!("import {{ cache }} from './shared'; {calls}"),
            )
            .unwrap();
            let ecma = trace_ecma::build_program(root, &Default::default()).unwrap();
            assert_eq!(!ecma.facts.napi_members.is_empty(), expected, "{calls}");
        }
        std::fs::write(root.join("shared.ts"), "class Cache { map = {}; put(k, v) { this.map[k] = v; } } export const cache = new Cache();").unwrap();
        std::fs::write(
            root.join("write.ts"),
            "import { cache } from './shared'; cache.put('x', 1);",
        )
        .unwrap();
        std::fs::write(
            root.join("patch.ts"),
            "import { cache } from './shared'; debug(globalThis); cache.clear();",
        )
        .unwrap();
        let ecma = trace_ecma::build_program(root, &Default::default()).unwrap();
        assert_eq!(ecma.facts.napi_members.len(), 1);
    }

    #[test]
    fn napi_opaque_mutations_follow_shared_receivers_across_modules() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("main.ts"),
            "import './patch'; import './write'; requireNapi('demo').echo();",
        )
        .unwrap();
        for (initial, replacement, receiver) in [
            ("{ g: {} }", "{ g: globalThis }", "box.g"),
            (
                "{ inner: { g: {} } }",
                "{ inner: { g: globalThis } }",
                "box.inner.g",
            ),
            (
                "{ inner: original }",
                "{ inner: { next: { g: globalThis } } }",
                "box.inner.next.g",
            ),
        ] {
            std::fs::write(
                root.join("shared.ts"),
                format!(
                    "const original = {{ next: {{ g: {{}} }} }}; export const box = {initial}; export const other = {initial};"
                ),
            )
            .unwrap();
            std::fs::write(
                root.join("write.ts"),
                format!("import {{ box }} from './shared'; {receiver}.requireNapi = fake;"),
            )
            .unwrap();
            for (target, expected) in [("other", true), ("box", false)] {
                std::fs::write(
                    root.join("patch.ts"),
                    format!("import {{ {target} }} from './shared'; Object.assign({target}, {replacement});"),
                )
                .unwrap();
                let ecma = trace_ecma::build_program(root, &Default::default()).unwrap();
                assert_eq!(
                    !ecma.facts.napi_members.is_empty(),
                    expected,
                    "{target}: {receiver}"
                );
            }
        }
    }

    #[test]
    fn napi_loader_evidence_requires_complete_lowering_across_modules() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("main.ts"),
            "import { keep } from '@ohos.kept'; keep(); requireNapi('demo').echo();",
        )
        .unwrap();
        let write = format!(
            "{}globalThis.requireNapi = fake{};",
            "(".repeat(120),
            ")".repeat(120)
        );
        std::fs::write(dir.path().join("other.ts"), write).unwrap();
        let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
        assert!(ecma
            .program
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("depth limit")));
        assert!(ecma
            .program
            .symbols
            .call_sites
            .iter()
            .any(|site| site.callee_name.as_str() == "requireNapi"));
        let exports = ecma
            .facts
            .napi_members
            .values()
            .map(|member| member.export_name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(exports, ["keep"]);
    }

    #[test]
    fn napi_receiver_budget_handles_large_unrelated_modules() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.ts"), "requireNapi('demo').echo();").unwrap();
        let mut table = format!("const table = [{}];", "{},".repeat(1000));
        for i in 0..50 {
            table.push_str(&format!("function set{i}(k,v) {{ table[k].f{i} = v; }}"));
        }
        let mut visitor = String::from("class Visitor { dispatch(node, ctx) {");
        for i in 0..200 {
            visitor.push_str(&format!("this.visit{i}(node, ctx);"));
        }
        visitor.push('}');
        for i in 0..200 {
            visitor.push_str(&format!(
                "visit{i}(node, ctx) {{ ctx.p{i} = node; this.dispatch(node, ctx); }}"
            ));
        }
        visitor.push('}');
        for source in [table, visitor] {
            std::fs::write(dir.path().join("other.ts"), source).unwrap();
            let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
            assert_eq!(ecma.facts.napi_members.len(), 1);
        }
    }

    #[test]
    fn napi_escape_walk_shares_helper_inputs_across_modules() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("main.ts"),
            "requireNapi('demo').echo(); const w = globalThis.innerWidth;",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("util.ts"),
            "export function orDefault(v, d) { return v ?? d; }",
        )
        .unwrap();
        let calls = (0..10)
            .map(|i| format!("log(orDefault(x.p{i}, 0));"))
            .collect::<String>();
        for i in 0..400 {
            std::fs::write(dir.path().join(format!("set{i}.ts")), format!(
                "import {{ orDefault }} from './util'; export function set{i}(o, x, k) {{ o.view.width = 1; o.view[k] = 2; {calls} }}"
            )).unwrap();
        }
        let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
        assert_eq!(ecma.facts.napi_members.len(), 1);
    }

    #[test]
    fn napi_loader_evidence_requires_complete_receiver_propagation() {
        use std::fmt::Write as _;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("main.ts"),
            "import { keep } from '@ohos.kept'; keep(); requireNapi('demo').echo();",
        )
        .unwrap();
        for known_keys in [false, true] {
            let mut writes = String::from("const box = {};");
            for index in 0..1100 {
                let key = if known_keys {
                    format!(".p{index}")
                } else {
                    "[key]".into()
                };
                writeln!(
                    writes,
                    "const v{index} = {{}}; box{key} = v{index}; box{key}.g = v{index};"
                )
                .unwrap();
            }
            std::fs::write(dir.path().join("other.ts"), writes).unwrap();

            let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
            assert!(
                ecma.program.diagnostics.iter().any(|diagnostic| diagnostic
                    .message
                    .contains("receiver provenance work limit")),
                "known_keys = {known_keys}"
            );
            let exports = ecma
                .facts
                .napi_members
                .values()
                .map(|member| member.export_name.as_str())
                .collect::<Vec<_>>();
            assert_eq!(exports, ["keep"]);
        }
    }

    #[test]
    fn napi_nested_receiver_writes_follow_object_contents_across_modules() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("main.ts"),
            r#"
            import { poison } from './other';
            const native = requireNapi('demo');
            const other = requireNapi('other');
            const box = { inner: { native } };
            poison(box);
            native.echo();
            native.ping();
            other.echo();
        "#,
        )
        .unwrap();
        for (body, expected) in [
            (
                "box.inner.native.echo = () => {};",
                &["demo#ping", "other#echo"][..],
            ),
            (
                "const alias = box.inner['native']; delete alias.echo;",
                &["demo#ping", "other#echo"],
            ),
            (
                "delete box.inner.native.echo;",
                &["demo#ping", "other#echo"],
            ),
            ("box.inner.native[key] = () => {};", &["other#echo"]),
            (
                "box.echo = () => {};",
                &["demo#echo", "demo#ping", "other#echo"],
            ),
        ] {
            std::fs::write(
                dir.path().join("other.ts"),
                format!("export function poison(box) {{ {body} }}"),
            )
            .unwrap();
            let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
            let mut endpoints: Vec<_> = ecma
                .facts
                .napi_members
                .values()
                .map(|member| format!("{}#{}", member.module_name, member.export_name))
                .collect();
            endpoints.sort_unstable();
            assert_eq!(endpoints, expected, "{body}");
        }
    }

    #[test]
    fn napi_deferred_method_arguments_require_agreement() {
        let dir = tempfile::tempdir().unwrap();
        let source = r#"
            class Worker { run(arg) { arg.ping(); } }
            const worker = new Worker();
            const api = requireNapi('demo');
            worker.run(api);
        "#;
        for (extra, calls, expected) in [
            ("", 1, &[("demo", "ping")][..]),
            ("worker.run({});", 2, &[]),
        ] {
            std::fs::write(dir.path().join("main.ts"), format!("{source}{extra}")).unwrap();
            let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
            let methods: Vec<_> = ecma
                .program
                .symbols
                .call_sites
                .iter()
                .filter(|site| site.callee_name.as_str() == "worker.run")
                .map(|site| {
                    ecma.facts
                        .function(site.callee_fn_id.unwrap())
                        .unwrap()
                        .qualified_name
                        .as_str()
                })
                .collect();
            assert_eq!(methods, vec!["Worker.run"; calls]);
            let exports: Vec<_> = ecma
                .facts
                .napi_members
                .values()
                .map(|member| (member.module_name.as_str(), member.export_name.as_str()))
                .collect();
            assert_eq!(exports, expected, "{extra}");
        }
    }

    #[test]
    fn napi_module_scope_bare_loader_writes_respect_shadowing() {
        let dir = tempfile::tempdir().unwrap();
        for (write, expected) in [
            ("requireNapi = fakeLoader;", &[][..]),
            (
                "{ let requireNapi; requireNapi = fakeLoader; }",
                &[("demo", "ping")],
            ),
        ] {
            std::fs::write(
                dir.path().join("main.ts"),
                format!("{write}\nconst api = requireNapi('demo'); api.ping();"),
            )
            .unwrap();
            let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
            let exports: Vec<_> = ecma
                .facts
                .napi_members
                .values()
                .map(|member| (member.module_name.as_str(), member.export_name.as_str()))
                .collect();
            assert_eq!(exports, expected, "{write}");
        }
    }

    #[test]
    fn napi_parameter_proof_accounts_for_calls_from_other_modules() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("main.ts"),
            r#"
            export function invoke(x: any) { x.ping(); }
            export function callback(x: any) { x.ping(); }
            function conflicting(x: any) { x.ping(); }
            function local(x: any) { x.ping(); }
            invoke(requireNapi('demo'));
            callback(requireNapi('demo'));
            conflicting(requireNapi('demo'));
            const conflictingAlias = conflicting;
            conflictingAlias({ ping() {} });
            const localAlias = local;
            const callLocal = localAlias;
            callLocal(requireNapi('demo'));
            "#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("other.ts"),
            r#"
            import { invoke, callback } from './main';
            const alias = invoke; alias({ ping() {} });
            function apply(fn) { fn({ ping() {} }); }
            apply(callback);
            "#,
        )
        .unwrap();
        let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
        let callees: Vec<_> = ecma
            .program
            .symbols
            .call_sites
            .iter()
            .filter(|site| site.callee_name.as_str() == "x.ping")
            .map(|site| {
                (
                    ecma.facts.function(site.caller).unwrap().name.as_str(),
                    ecma.facts
                        .function(site.callee_fn_id.unwrap())
                        .unwrap()
                        .qualified_name
                        .as_str(),
                )
            })
            .collect();
        assert_eq!(
            callees,
            [
                ("invoke", "x.ping"),
                ("callback", "x.ping"),
                ("conflicting", "x.ping"),
                ("local", "@ohos.demo#ping")
            ]
        );
    }

    #[test]
    fn ets_runtime_requires_a_known_loader_and_unique_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let source = r#"
            export function work(): int { return 1; }
            export class Worker {
                static run(): int { return 2; }
                static set sink(value: int) {}
                static get read(): int { return 3; }
            }
        "#;
        std::fs::write(dir.path().join("demo.ets"), source).unwrap();
        std::fs::write(
            dir.path().join("main.ts"),
            r#"
            let vm=requireNapiPreview('ets_interop_js_napi.so',false);
            function call(){const f=vm.getFunction('Ldemo/ETSGLOBAL;', 'work'); f();}
            function invoke(){const C=vm.getClass('Ldemo/Worker;'); C.run();}
            class Hint { get run() { return 0; } }
            function readClass() { const C: Hint = vm.getClass('Ldemo/Worker;'); const value = C.run; }
            function accessors(){const C=vm.getClass('Ldemo/Worker;'); C.sink(1); C.read();}
            function fake(vm){const f=vm.getFunction('Ldemo/ETSGLOBAL;', 'work'); f();}
            function missing(){const f=vm.getFunction('Lother/ETSGLOBAL;', 'work'); f();}
        "#,
        )
        .unwrap();
        for duplicate in [false, true] {
            if duplicate {
                std::fs::create_dir(dir.path().join("other")).unwrap();
                std::fs::write(dir.path().join("other/demo.ets"), source).unwrap();
            }
            let (output, result) =
                analyze_ecma(dir.path(), &EcmaOptions::default(), None, None).unwrap();
            assert!(result.call_edges.iter().any(|edge| {
                output
                    .facts
                    .function(edge.caller)
                    .is_some_and(|caller| caller.name == "readClass")
                    && output
                        .facts
                        .function(edge.callee)
                        .is_some_and(|target| target.qualified_name == "Hint.run")
            }));
            let mut calls: Vec<_> = result
                .call_edges
                .iter()
                .filter_map(|edge| {
                    let target = output.facts.function(edge.callee)?;
                    matches!(
                        target.qualified_name.as_str(),
                        "work" | "Worker.run" | "Worker.sink" | "Worker.read"
                    )
                    .then(|| output.facts.function(edge.caller).unwrap().name.as_str())
                })
                .collect();
            calls.sort();
            if duplicate {
                assert!(calls.is_empty());
            } else {
                assert_eq!(calls, ["call", "invoke"]);
            }
        }
    }

    #[test]
    fn ets_descriptors_resolve_package_module_and_relative_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("nested")).unwrap();
        std::fs::write(
            root.join("nested/Intl.ats"),
            r#"
            package std.core;
            export function work(): int { return 1; }
            export class Worker { static run(): int { return 2; } }
        "#,
        )
        .unwrap();
        std::fs::write(
            root.join("nested/util.ets"),
            r#"
            export function helper(): int { return 3; }
        "#,
        )
        .unwrap();
        std::fs::write(
            root.join("main.js"),
            r#"
            const vm = requireNapi('ets_interop_js_napi');
            function packaged() { vm.getFunction('Lstd/core/Intl/ETSGLOBAL;', 'work')(); }
            function packageOnly() { vm.getFunction('Lstd/core/ETSGLOBAL;', 'work')(); }
            function packagePath() { vm.getFunction('Lstd/core/nested/Intl/ETSGLOBAL;', 'work')(); }
            function method() { vm.getClass('Lstd/core/Intl/Worker;').run(); }
            function relative() { vm.getFunction('Lnested/util/ETSGLOBAL;', 'helper')(); }
            function unknown() { vm.getFunction('Lother/util/ETSGLOBAL;', 'helper')(); }
        "#,
        )
        .unwrap();

        let (output, result) = analyze_ecma(root, &EcmaOptions::default(), None, None).unwrap();
        let mut calls = result
            .call_edges
            .iter()
            .filter_map(|edge| {
                let target = output.facts.function(edge.callee)?.qualified_name.as_str();
                matches!(target, "work" | "Worker.run" | "helper").then(|| {
                    (
                        output.facts.function(edge.caller).unwrap().name.as_str(),
                        target,
                    )
                })
            })
            .collect::<Vec<_>>();
        calls.sort_unstable();
        assert_eq!(
            calls,
            [
                ("method", "Worker.run"),
                ("packageOnly", "work"),
                ("packagePath", "work"),
                ("packaged", "work"),
                ("relative", "helper"),
            ]
        );
    }

    #[test]
    fn pipeline_rejects_bridge_passes_with_one_frontend() {
        let dir = tempfile::tempdir().unwrap();
        for config in [PipelineConfig::cxx(), PipelineConfig::ecma()] {
            let pipeline = Pipeline::new(PipelineConfig {
                bridges: vec![BridgeSpec::new(BridgeKind::Ani)],
                ..config
            });
            assert!(matches!(
                pipeline.run(dir.path()),
                Err(PipelineError::MissingBridgeInputs)
            ));
        }
    }

    #[test]
    fn ani_resolves_packaged_class_and_module_owners() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("nested")).unwrap();
        std::fs::write(
            dir.path().join("nested/Intl.d.ats"),
            "package std.core;\n\
             export class Worker { static native nativeEcho(value: int): int; }\n\
             export native function nativeEcho(value: int): int;\n",
        )
        .unwrap();
        let fixture = include_str!("../../../tests/fixtures/ani_bridge/native.cpp");
        let class = fixture
            .replace("ani_namespace", "ani_class")
            .replace("FindNamespace", "FindClass")
            .replace(
                "Namespace_BindNativeFunctions",
                "Class_BindStaticNativeMethods",
            );
        let module = fixture
            .replace("ani_namespace", "ani_module")
            .replace("FindNamespace", "FindModule")
            .replace(
                "Namespace_BindNativeFunctions",
                "Module_BindNativeFunctions",
            );
        let pipeline = Pipeline::new(PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Ani)],
            ..PipelineConfig::all().with_jobs(1)
        });
        for (source, owner, expected) in [
            (class.as_str(), "std.core.Worker", "Worker.nativeEcho"),
            (
                class.as_str(),
                "Lstd/core/Intl/Worker;",
                "Worker.nativeEcho",
            ),
            (
                class.as_str(),
                "Lstd/core/nested/Intl/Worker;",
                "Worker.nativeEcho",
            ),
            (module.as_str(), "Lstd/core/Intl;", "nativeEcho"),
            (module.as_str(), "Lstd/core/nested/Intl;", "nativeEcho"),
            (fixture, "std.core.Intl.ETSGLOBAL", "nativeEcho"),
        ] {
            std::fs::write(
                dir.path().join("native.cpp"),
                source.replace("\"demo\"", &format!("\"{owner}\"")),
            )
            .unwrap();
            let result = pipeline.run(dir.path()).unwrap();
            let [bridge] = result.ani.bridges.as_slice() else {
                panic!("{owner}: {:?}", result.ani)
            };
            let ecma = result.programs.ecma.unwrap();
            assert_eq!(
                ecma.facts.function(bridge.arkts).unwrap().qualified_name,
                expected
            );
        }
    }

    #[test]
    fn ani_runs_after_both_analyses_and_respects_static_binding() {
        let dir = tempfile::tempdir().unwrap();
        let cpp = include_str!("../../../tests/fixtures/ani_bridge/native.cpp")
            .replace("ani_namespace", "ani_class")
            .replace("FindNamespace", "FindClass")
            .replace(
                "Namespace_BindNativeFunctions",
                "Class_BindStaticNativeMethods",
            )
            .replace(r#""demo""#, r#""demo.Service""#);
        std::fs::write(dir.path().join("native.cpp"), cpp).unwrap();
        let config = PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Ani)],
            ..PipelineConfig::all().with_jobs(1)
        };
        let pipeline = Pipeline::new(config);
        for (modifier, expected) in [("static ", 1), ("", 0)] {
            let arkts =
                format!("export class Service {{ {modifier}native nativeEcho(value: int): int; }}");
            std::fs::write(dir.path().join("demo.d.ets"), arkts).unwrap();
            let output = pipeline.run(dir.path()).unwrap();
            assert!(output.cxx.is_some() && output.ecma.is_some());
            assert_eq!(output.ani.bridges.len(), expected, "{:#?}", output.ani);
        }
    }

    #[test]
    fn ani_binds_constructors_and_keeps_known_entries_in_a_partial_table() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("demo.ets"),
            "export class Service { native constructor(); native nativeEcho(): int; }",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("owner.h"),
            "namespace bindings { constexpr const char *owner = \"demo.Service\"; }",
        )
        .unwrap();
        let cpp = include_str!("../../../tests/fixtures/ani_bridge/native.cpp")
            .replace("ani_namespace", "ani_class")
            .replace("FindNamespace", "FindClass")
            .replace("Namespace_BindNativeFunctions", "Class_BindNativeMethods")
            .replace("struct NativeTable {\n    ani_native_function item;", "struct NativeTable {\n    ani_native_function item, other;")
            .replace("int RegisterDemo", "#include \"owner.h\"\nint RegisterDemo")
            .replace("\"demo\"", "bindings::owner")
            .replace("\"nativeEcho\", \"i:i\"", "\"<ctor>\", \":\"")
            .replace("reinterpret_cast<void *>(Echo)},", "reinterpret_cast<void *>(Echo)},\n        ani_native_function{\"nativeEcho\", nullptr, reinterpret_cast<void *>(unsupported())},");
        std::fs::write(dir.path().join("native.cpp"), cpp).unwrap();
        let run = Pipeline::new(PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Ani)],
            ..PipelineConfig::all().with_jobs(1)
        })
        .run(dir.path())
        .unwrap();
        let [bridge] = run.ani.bridges.as_slice() else {
            panic!("{:?}", run.ani);
        };
        assert_eq!(
            run.programs
                .ecma
                .unwrap()
                .facts
                .function(bridge.arkts)
                .unwrap()
                .kind,
            trace_ecma::EcmaFunctionKind::Constructor
        );
        assert!(run
            .ani
            .diagnostics
            .iter()
            .any(|message| message.contains("unsupported ANI implementation expression")));
    }

    #[test]
    fn ani_signatures_distinguish_overloads_with_different_arity() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("demo.ets"),
            r#"
            export namespace demo {
                export native function nativeEcho(value: int): int;
                export native function nativeEcho(value: int, other: double): int;
            }
        "#,
        )
        .unwrap();
        let cpp = include_str!("../../../tests/fixtures/ani_bridge/native.cpp")
            .replace(
                "ani_native_function item;",
                "ani_native_function item, other;",
            )
            .replace("static int Echo", "template <typename T> static int Echo")
            .replace(
                "int RegisterDemo",
                "static int Other(ani_env *, int a, double) { return a; }\n\
                 namespace { constexpr char other_signature[] = \"id\" \":i\"; }\n\
                 int RegisterDemo",
            )
            .replace(
                "reinterpret_cast<void *>(Echo)},",
                r#"reinterpret_cast<void *>(Echo<int>)},
                ani_native_function{"nativeEcho", other_signature, reinterpret_cast<void *>(Other)},"#,
            );
        let path = dir.path().join("native.cpp");
        std::fs::write(&path, &cpp).unwrap();
        let pipeline = Pipeline::new(PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Ani)],
            ..PipelineConfig::all().with_jobs(1)
        });
        let run = pipeline.run(dir.path()).unwrap();
        assert_eq!(run.ani.bridges.len(), 2, "{:?}", run.ani);
        let cxx = run.programs.cxx.unwrap();
        let ecma = run.programs.ecma.unwrap();
        for bridge in &run.ani.bridges {
            let actual = ecma.program.symbols.function(bridge.arkts).params.len();
            let native = cxx.program.symbols.function(bridge.cxx);
            assert_eq!(native.name, if actual == 1 { "Echo" } else { "Other" });
        }
        assert!(run
            .ani
            .bridges
            .iter()
            .any(|bridge| bridge.signature.as_deref() == Some("id:i")));

        let shadowed = cpp.replace(
            "NativeTable functions",
            "const char *other_signature = nullptr;\nNativeTable functions",
        );
        for source in [shadowed, cpp.replace("\"i:i\"", "\"A{ii}:i\"")] {
            std::fs::write(&path, source).unwrap();
            let run = pipeline.run(dir.path()).unwrap();
            assert!(run.ani.bridges.is_empty(), "{:?}", run.ani);
        }
    }

    #[test]
    fn ani_header_macro_uses_the_owner_in_the_invoking_function() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("demo.ets"),
            include_str!("../../../tests/fixtures/ani_bridge/demo.ets"),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("find.h"),
            "#define FIND_OWNER(env, owner, ns) env->FindNamespace(owner, &ns)\n",
        )
        .unwrap();
        let fixture = include_str!("../../../tests/fixtures/ani_bridge/native.cpp").replace(
            r#"if (env->FindNamespace("demo", &ns)"#,
            r#"const char *owner = "demo";
    if (FIND_OWNER(env, owner, ns)"#,
        );
        let pipeline = Pipeline::new(PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Ani)],
            ..PipelineConfig::all().with_jobs(1)
        });
        for (before, expected) in [("", 1), (r#"owner = "other";"#, 0)] {
            let source =
                fixture.replace("if (FIND_OWNER", &format!("{before}\n    if (FIND_OWNER"));
            std::fs::write(
                dir.path().join("native.cpp"),
                format!("#include \"find.h\"\n{source}"),
            )
            .unwrap();
            let run = pipeline.run(dir.path()).unwrap();
            assert_eq!(run.ani.bridges.len(), expected, "{:?}", run.ani);
        }
    }

    #[test]
    fn ani_header_macro_recovers_the_owner_declared_in_its_header() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("demo.ets"),
            include_str!("../../../tests/fixtures/ani_bridge/demo.ets"),
        )
        .unwrap();
        let fixture = include_str!("../../../tests/fixtures/ani_bridge/native.cpp")
            .replace(r#"env->FindNamespace("demo", &ns)"#, "FIND_OWNER(env, ns)");
        std::fs::write(
            dir.path().join("native.cpp"),
            format!("#include \"find.h\"\n{fixture}"),
        )
        .unwrap();
        let pipeline = Pipeline::new(PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Ani)],
            ..PipelineConfig::all().with_jobs(1)
        });
        for qualifier in ["constexpr", "const"] {
            std::fs::write(
                dir.path().join("find.h"),
                format!("{qualifier} char owner[] = \"demo\";\n#define FIND_OWNER(env, ns) env->FindNamespace(owner, &ns)\n"),
            )
            .unwrap();
            let run = pipeline.run(dir.path()).unwrap();
            assert_eq!(run.ani.bridges.len(), 1, "{qualifier}: {:?}", run.ani);
            assert_eq!(run.ani.bridges[0].owner, "demo");
        }
    }

    #[test]
    fn ani_owner_constants_follow_the_indexed_declaration() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("demo.ets"),
            include_str!("../../../tests/fixtures/ani_bridge/demo.ets"),
        )
        .unwrap();
        let fixture = include_str!("../../../tests/fixtures/ani_bridge/native.cpp");
        let native = dir.path().join("native.cpp");
        let pipeline = Pipeline::new(PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Ani)],
            ..PipelineConfig::all().with_jobs(1)
        });
        let qualified = fixture.replace("\"demo\"", "A::owner");
        for constants in [
            "namespace A { constexpr char owner[] = \"demo\"; } namespace B { constexpr char owner[] = \"other\"; }\n",
            "namespace A { inline constexpr auto owner = \"demo\"; } namespace B { inline constexpr auto owner = \"other\"; }\n",
            "namespace A { inline const char owner[] = \"demo\"; } namespace B { inline const char owner[] = \"other\"; }\n",
        ] {
            std::fs::write(dir.path().join("owners.h"), constants).unwrap();
            for prefix in [constants, "#include \"owners.h\"\n"] {
                std::fs::write(&native, format!("{prefix}{qualified}")).unwrap();
                let run = pipeline.run(dir.path()).unwrap();
                assert_eq!(run.ani.bridges.len(), 1, "{prefix}: {:?}", run.ani);
                assert_eq!(run.ani.bridges[0].owner, "demo");
            }
        }
        let mutable = fixture.replace("\"demo\"", "owner").replace(
            "    if (env->FindNamespace",
            "    change(owner);\n    if (env->FindNamespace",
        );
        std::fs::write(&native, format!("static char owner[] = \"demo\";\nvoid change(char *p) {{ p[0] = 'x'; }}\n{mutable}")).unwrap();
        assert!(pipeline.run(dir.path()).unwrap().ani.bridges.is_empty());
        let literal_owner = fixture.replace("\"demo\"", "owner");
        for (local, expected) in [
            (r#"auto owner = "demo";"#, 1),
            (r#"auto owner = "demo"; owner = "other";"#, 0),
            (r#"char owner[] = "demo";"#, 0),
        ] {
            let source = literal_owner.replace(
                "    if (env->FindNamespace",
                &format!("    {local}\n    if (env->FindNamespace"),
            );
            std::fs::write(&native, source).unwrap();
            assert_eq!(
                pipeline.run(dir.path()).unwrap().ani.bridges.len(),
                expected,
                "{local}"
            );
        }
        for (extra, expected) in [
            ("", 1),
            ("void shadow() { int owner = 0; owner = 1; }", 1),
            ("void shadow(const char *&owner) { owner = \"other\"; }", 1),
            ("void shadow(const char *(&owner)) { owner = \"other\"; }", 1),
            ("void shadow(int owner) { ++owner; }", 1),
            ("void shadow() { for (int owner = 0; owner < 2; ++owner) {} }", 1),
            ("struct Box { int owner; void change() { owner = 1; } };", 1),
            (
                "struct Box { int owner; }; void change(Box &box) { box.owner = 1; }",
                1,
            ),
            ("namespace Other { static const char *owner = \"other\"; } void change() { ::Other::owner = \"changed\"; }", 1),
            (r#"namespace Other { static const char *owner = "other"; } void change() { Other::owner = "changed"; }"#, 1),
            (r#"namespace N { namespace Other { static const char *owner = "other"; } void change() { Other::owner = "changed"; } }"#, 1),
            ("struct Config { const char *&name; Config() : name(owner) {} };", 0),
            ("struct Config { const char *&owner; Config() : owner(::owner) {} };", 0),
            ("struct Config { const char *&name = owner; };", 0),
            ("struct Config { const char *&name; }; Config c{owner};", 0),
            ("void set(const char *&name = owner) {} void change() { set(); }", 0),
            ("void change() { owner = \"other\"; }", 0),
            ("void change() { ++owner; }", 0),
            ("void change() { { int owner = 0; owner = 1; } ++owner; }", 0),
            ("void change(int owner) { ++::owner; }", 0),
            (
                "void change() { const char *&ref = owner; ref = \"other\"; }",
                0,
            ),
            (
                "void change() { void inspect(int owner); owner = \"other\"; }",
                0,
            ),
        ] {
            std::fs::write(
                &native,
                format!("static const char *owner = \"demo\";\n{extra}\n{literal_owner}"),
            )
            .unwrap();
            let run = pipeline.run(dir.path()).unwrap();
            assert_eq!(run.ani.bridges.len(), expected, "{extra}: {:?}", run.ani);
        }
        let escaped = literal_owner.replace(
            "    if (env->FindNamespace",
            "    getOwner() = \"other\";\n    if (env->FindNamespace",
        );
        std::fs::write(native, format!("static const char *owner = \"demo\";\nconst char *&getOwner() {{ return owner; }}\n{escaped}")).unwrap();
        assert!(pipeline.run(dir.path()).unwrap().ani.bridges.is_empty());
    }

    #[test]
    fn ani_file_static_owner_arguments_require_a_proven_value_parameter() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("demo.ets"),
            include_str!("../../../tests/fixtures/ani_bridge/demo.ets"),
        )
        .unwrap();
        let fixture = include_str!("../../../tests/fixtures/ani_bridge/native.cpp")
            .replace("\"demo\"", "owner");
        let pipeline = Pipeline::new(PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Ani)],
            ..PipelineConfig::all().with_jobs(1)
        });
        for (before_lookup, bridges) in [
            ("inspect(owner);", 1),
            ("mutate(owner);", 0),
            ("void (*change)(const char *&) = mutate; change(owner);", 0),
            ("unindexed(owner);", 0),
        ] {
            let source = fixture.replace(
                "    if (env->FindNamespace",
                &format!("    {before_lookup}\n    if (env->FindNamespace"),
            );
            std::fs::write(
                dir.path().join("native.cpp"),
                format!("static const char *owner = \"demo\";\nvoid inspect(const char *);\nvoid mutate(const char *&p) {{ p = \"other\"; }}\n{source}"),
            )
            .unwrap();
            let run = pipeline.run(dir.path()).unwrap();
            assert_eq!(
                run.ani.bridges.len(),
                bridges,
                "{before_lookup}: {:?}",
                run.ani
            );
        }
    }

    #[test]
    fn ani_prefers_same_signature_implementation_in_the_registrar_unit() {
        let dir = tempfile::tempdir().unwrap();
        let managed = include_str!("../../../tests/fixtures/ani_bridge/demo.ets");
        let native = include_str!("../../../tests/fixtures/ani_bridge/native.cpp")
            .replace("static int Echo", "int Echo");
        for (file, namespace) in [("first", "demo"), ("second", "other")] {
            std::fs::write(
                dir.path().join(format!("{file}.ets")),
                managed.replace("demo", namespace),
            )
            .unwrap();
        }
        let second = native
            .replace("RegisterDemo", "RegisterOther")
            .replace("\"demo\"", "\"other\"");
        std::fs::write(dir.path().join("first.cpp"), &native).unwrap();
        let pipeline = Pipeline::new(PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Ani)],
            ..PipelineConfig::all().with_jobs(1)
        });
        for (variant, expected) in [
            (&second, 2),
            (
                &second.replace(
                    "Echo(ani_env *, int value)",
                    "Echo(ani_env *, double value)",
                ),
                0,
            ),
        ] {
            std::fs::write(dir.path().join("second.cpp"), variant).unwrap();
            let run = pipeline.run(dir.path()).unwrap();
            assert_eq!(run.ani.bridges.len(), expected, "{:?}", run.ani);
            let native = &run.programs.cxx.unwrap().program.symbols;
            for bridge in &run.ani.bridges {
                let implementation = native.function(bridge.cxx);
                assert_eq!(implementation.file, bridge.registration.file);
            }
        }
    }

    #[test]
    fn ani_uses_expanded_targets_and_rejects_shadowing_and_aliases() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("demo.ets"),
            include_str!("../../../tests/fixtures/ani_bridge/demo.ets"),
        )
        .unwrap();
        let fixture = include_str!("../../../tests/fixtures/ani_bridge/native.cpp");
        let registrar = "int RegisterDemo(ani_env *env) {";
        let shadowed = fixture.replace(
            registrar,
            &format!("namespace ns {{ auto Echo = &adjust;\n{registrar}"),
        ) + "\n}";
        let inputs = [
            (fixture.replace(registrar, &format!("#define BIND(e, n, t) e->Namespace_BindNativeFunctions(n, t.data(), t.size())\n{registrar}")).replace("env->Namespace_BindNativeFunctions(ns, functions.data(), functions.size())", "BIND(env, ns, functions)"), Some("Echo")),
            (fixture.replace("    NativeTable functions", "    { int Echo = 1; }\n    NativeTable functions"), Some("Echo")),
            (fixture.replace("const ani_native_function *data() const", "ani_native_function *data()").replace("    return env->Namespace_Bind", "    auto *p = functions.data(); p->address = nullptr;\n    return env->Namespace_Bind"), None),
            (fixture.replace("    const ani_native_function *data() const", "    void clear() { item.address = nullptr; }\n    const ani_native_function *data() const").replace("    return env->Namespace_Bind", "    functions.clear();\n    return env->Namespace_Bind"), None),
            (fixture.replace(registrar, &format!("static void Clear(NativeTable &table) {{ table.item.address = nullptr; }}\n{registrar}")).replace("    return env->Namespace_Bind", "    Clear(functions);\n    return env->Namespace_Bind"), None),
            (fixture.replace(registrar, &format!("static void ClearCopy(NativeTable table) {{ table.item.address = nullptr; }}\n{registrar}")).replace("    return env->Namespace_Bind", "    ClearCopy(functions);\n    return env->Namespace_Bind"), Some("Echo")),
            (fixture.replace(registrar, &format!("struct Clear {{ Clear(NativeTable &table) {{ table.item.address = nullptr; }} }};\n{registrar}")).replace("    return env->Namespace_Bind", "    Clear clear{functions};\n    return env->Namespace_Bind"), None),
            (fixture.replace(registrar, &format!("struct Clear {{ Clear(NativeTable &table) {{ table.item.address = nullptr; }} }};\n{registrar}")).replace("    return env->Namespace_Bind", "    Clear clear = functions;\n    return env->Namespace_Bind"), None),
            (fixture.replace(registrar, &format!("struct Clear {{ Clear(NativeTable &table) {{ table.item.address = nullptr; }} }};\n{registrar}")).replace("    return env->Namespace_Bind", "    new Clear(functions);\n    return env->Namespace_Bind"), None),
            (fixture.replace("    void *address;", "    mutable void *address;\n    ani_native_function(const char *n, const char *s, void *a) : name(n), signature(s), address(a) {}\n    ani_native_function(const ani_native_function &src) : name(src.name), signature(src.signature), address(src.address) { src.address = nullptr; }").replace(registrar, &format!("static void Copy(NativeTable table) {{}}\n{registrar}")).replace("    return env->Namespace_Bind", "    Copy(functions);\n    return env->Namespace_Bind"), None),
            (fixture.replace(registrar, &format!("static int Alt(ani_env *, int value) {{ return value; }}\n#define Echo Alt\n{registrar}")), Some("Alt")),
            (fixture.replace("    if (env->FindNamespace(\"demo\", &ns) != 0) {", "    auto status = env->FindNamespace(\"demo\", &ns);\n    if (status != 0) {"), Some("Echo")),
            (shadowed.replace("*>(Echo)", "*>(::Echo)"), Some("Echo")),
            (shadowed, None),
            (fixture.replace("    return env->Namespace_Bind", "    auto& entry = functions.item; entry.address = nullptr;\n    return env->Namespace_Bind"), None),
            (fixture.replace("    if (env->FindNamespace", "    auto& alias = ns;\n    if (env->FindNamespace").replace("    return env->Namespace_Bind", "    alias = nullptr;\n    return env->Namespace_Bind"), None),
        ];
        let pipeline = Pipeline::new(PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Ani)],
            ..PipelineConfig::all().with_jobs(1)
        });
        for (source, expected) in inputs {
            std::fs::write(dir.path().join("native.cpp"), source).unwrap();
            let output = pipeline.run(dir.path()).unwrap();
            let cpp = &output.programs.cxx.as_ref().unwrap().program;
            let targets = output
                .ani
                .bridges
                .iter()
                .map(|edge| cpp.symbols.function(edge.cxx).name.as_str())
                .collect::<Vec<_>>();
            assert_eq!(
                targets,
                expected.into_iter().collect::<Vec<_>>(),
                "{:#?}",
                output.ani
            );
        }
    }

    #[test]
    fn ani_namespace_descriptor_recovers_builder_chain_and_keeps_entries() {
        let dir = tempfile::tempdir().unwrap();
        let fixture = include_str!("../../../tests/fixtures/ani_namespace_descriptor/native.cpp");
        for (name, source) in [
            (
                "builder.h",
                include_str!("../../../tests/fixtures/ani_namespace_descriptor/builder.h"),
            ),
            (
                "demo.ets",
                include_str!("../../../tests/fixtures/ani_namespace_descriptor/demo.ets"),
            ),
            ("native.cpp", fixture),
        ] {
            std::fs::write(dir.path().join(name), source).unwrap();
        }
        let pipeline = Pipeline::new(PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Ani)],
            ..PipelineConfig::all().with_jobs(1)
        });
        let run = pipeline.run(dir.path()).unwrap();
        let mut linked: Vec<_> = run
            .ani
            .bridges
            .iter()
            .map(|bridge| {
                let ecma = run.programs.ecma.as_ref().unwrap();
                let cxx = &run.programs.cxx.as_ref().unwrap().program;
                (
                    ecma.facts
                        .function(bridge.arkts)
                        .unwrap()
                        .qualified_name
                        .clone(),
                    cxx.symbols.function(bridge.cxx).name.clone(),
                    bridge.owner.clone(),
                    bridge.registration.line,
                    bridge.registration.col,
                    bridge.signature.clone(),
                )
            })
            .collect();
        linked.sort();
        assert_eq!(
            linked,
            [
                (
                    "demo.get".into(),
                    "ANI_GetWithCallback".into(),
                    "demo".into(),
                    41,
                    9,
                    Some("C{std.core.String}C{std.core.Function2}C{std.core.Options}:".into()),
                ),
                (
                    "demo.get".into(),
                    "ANI_GetWithPromise".into(),
                    "demo".into(),
                    42,
                    9,
                    Some("C{std.core.String}C{std.core.Options}:".into()),
                ),
                (
                    "demo.getSync".into(),
                    "ANI_GetSync".into(),
                    "demo".into(),
                    43,
                    9,
                    None,
                ),
                (
                    "demo.getSyncWithUniqueId".into(),
                    "ANI_GetSyncWithUniqueId".into(),
                    "demo".into(),
                    44,
                    9,
                    None,
                ),
            ],
            "{:?}",
            run.ani
        );
        assert!(run.ani.diagnostics.is_empty(), "{:?}", run.ani);

        let plain = fixture.replace(
            "SignatureBuilder get_SignatureBuilder {};",
            "SignatureBuilder get_SignatureBuilder;",
        );
        std::fs::write(dir.path().join("native.cpp"), plain).unwrap();
        assert_eq!(pipeline.run(dir.path()).unwrap().ani.bridges.len(), 4);

        let unresolved = fixture.replace(
            "getWithPromise_SignatureStr.c_str()",
            "unsupportedSignature()",
        );
        std::fs::write(dir.path().join("native.cpp"), unresolved).unwrap();
        let partial = pipeline.run(dir.path()).unwrap();
        let mut native: Vec<_> = partial
            .ani
            .bridges
            .iter()
            .map(|bridge| {
                partial
                    .programs
                    .cxx
                    .as_ref()
                    .unwrap()
                    .program
                    .symbols
                    .function(bridge.cxx)
                    .name
                    .clone()
            })
            .collect();
        native.sort();
        assert_eq!(
            native,
            [
                "ANI_GetSync".to_owned(),
                "ANI_GetSyncWithUniqueId".to_owned()
            ],
            "{:?}",
            partial.ani
        );
        assert!(
            partial
                .ani
                .diagnostics
                .iter()
                .any(|message| message.contains("ambiguous ArkTS native declaration demo.get")),
            "{:?}",
            partial.ani
        );
    }

    #[test]
    fn ani_namespace_descriptor_rejects_unverified_chains() {
        let dir = tempfile::tempdir().unwrap();
        let header = include_str!("../../../tests/fixtures/ani_namespace_descriptor/builder.h");
        let managed = include_str!("../../../tests/fixtures/ani_namespace_descriptor/demo.ets");
        let fixture = include_str!("../../../tests/fixtures/ani_namespace_descriptor/native.cpp");
        std::fs::write(dir.path().join("builder.h"), header).unwrap();
        std::fs::write(dir.path().join("demo.ets"), managed).unwrap();
        let pipeline = Pipeline::new(PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Ani)],
            ..PipelineConfig::all().with_jobs(1)
        });
        let run = |source: &str| {
            std::fs::write(dir.path().join("native.cpp"), source).unwrap();
            pipeline.run(dir.path()).unwrap()
        };
        assert_eq!(run(fixture).ani.bridges.len(), 4);
        let shadowed = fixture.replace(
            "using namespace arkts::ani_signature;",
            "namespace lookalike {\n\
             class Namespace { public: std::string Descriptor() const; };\n\
             class Builder { public: static Namespace BuildNamespace(std::string_view fullName); };\n\
             }\n\
             using namespace lookalike;",
        );
        for (label, source) in [
            ("shadowed builder", shadowed),
            (
                "descriptor reassignment",
                fixture.replace(
                    "    ani_namespace *ns;",
                    "    namespaceDescriptor = \"other\";\n    ani_namespace *ns;",
                ),
            ),
            (
                "descriptor escape",
                fixture
                    .replace(
                        "static int ANI_GetWithCallback(",
                        "void inspect(const std::string &);\nstatic int ANI_GetWithCallback(",
                    )
                    .replace(
                        "    ani_namespace *ns;",
                        "    inspect(namespaceDescriptor);\n    ani_namespace *ns;",
                    ),
            ),
            (
                "descriptor alias",
                fixture.replace(
                    "    ani_namespace *ns;",
                    "    const std::string &alias = namespaceDescriptor;\n    ani_namespace *ns;",
                ),
            ),
        ] {
            let output = run(&source);
            assert!(output.ani.bridges.is_empty(), "{label}: {:?}", output.ani);
            assert!(
                output
                    .ani
                    .diagnostics
                    .iter()
                    .any(|message| message.contains("unsupported ANI registration")),
                "{label}: {:?}",
                output.ani
            );
        }
    }

    #[test]
    fn ani_namespace_descriptor_rejects_conflicting_configured_variants() {
        let dir = tempfile::tempdir().unwrap();
        let header = include_str!("../../../tests/fixtures/ani_namespace_descriptor/builder.h");
        let managed = include_str!("../../../tests/fixtures/ani_namespace_descriptor/demo.ets");
        let fixture = include_str!("../../../tests/fixtures/ani_namespace_descriptor/native.cpp");
        std::fs::write(dir.path().join("builder.h"), header).unwrap();
        std::fs::write(dir.path().join("demo.ets"), managed).unwrap();
        std::fs::write(dir.path().join("native.cpp"), fixture).unwrap();
        let write_commands = |entries: Vec<serde_json::Value>| {
            std::fs::write(
                dir.path().join("compile_commands.json"),
                serde_json::to_vec(&entries).unwrap(),
            )
            .unwrap();
        };
        let command = |file: &str, extra: Option<&str>| {
            let mut arguments = vec!["c++".to_string()];
            if let Some(extra) = extra {
                arguments.push(extra.to_string());
            }
            arguments.extend(["-c".into(), file.into(), "-o".into(), format!("{file}.o")]);
            serde_json::json!({
                "directory": dir.path(),
                "file": file,
                "arguments": arguments,
            })
        };
        let pipeline = Pipeline::new(PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Ani)],
            ..PipelineConfig::all().with_jobs(1)
        });

        let owner_variant = fixture.replace(
            "    Namespace myNamespace = Builder::BuildNamespace(\"demo\");",
            "#ifdef OTHER\n    Namespace myNamespace = Builder::BuildNamespace(\"other\");\n#else\n    Namespace myNamespace = Builder::BuildNamespace(\"demo\");\n#endif",
        );
        std::fs::write(dir.path().join("native.cpp"), &owner_variant).unwrap();
        write_commands(vec![
            command("native.cpp", None),
            command("native.cpp", Some("-DOTHER")),
        ]);
        let output = pipeline.run(dir.path()).unwrap();
        assert!(output.ani.bridges.is_empty(), "{:?}", output.ani);
        assert!(
            output
                .ani
                .diagnostics
                .iter()
                .any(|message| message.contains("no unique configured ANI registration source")),
            "{:?}",
            output.ani
        );

        std::fs::write(dir.path().join("native.cpp"), fixture).unwrap();
        let builder_variant = header.replace(
            "class Builder {\npublic:\n    static Namespace BuildNamespace(std::string_view fullName);\n};",
            "class Builder {\npublic:\n#ifdef OTHER\n    static Namespace BuildNamespace(std::string_view fullName, int extra);\n#else\n    static Namespace BuildNamespace(std::string_view fullName);\n#endif\n};",
        );
        std::fs::write(dir.path().join("builder.h"), &builder_variant).unwrap();
        std::fs::write(
            dir.path().join("other.cpp"),
            "#include \"builder.h\"\nint Other() { return 0; }\n",
        )
        .unwrap();
        write_commands(vec![command("native.cpp", None)]);
        let output = pipeline.run(dir.path()).unwrap();
        assert_eq!(output.ani.bridges.len(), 4, "{:?}", output.ani);
        write_commands(vec![
            command("native.cpp", None),
            command("other.cpp", Some("-DOTHER")),
        ]);
        let output = pipeline.run(dir.path()).unwrap();
        assert!(output.ani.bridges.is_empty(), "{:?}", output.ani);
        assert!(
            output
                .ani
                .diagnostics
                .iter()
                .any(|message| message.contains("unsupported ANI registration")),
            "{:?}",
            output.ani
        );
    }

    #[test]
    fn napi_discards_overwritten_exports_and_ambiguous_module_names() {
        let dir = tempfile::tempdir().unwrap();
        let js = include_str!("../../../tests/fixtures/napi_bridge/demo.js");
        std::fs::write(
            dir.path().join("demo.js"),
            format!(
            "{js}\nfunction shadow(requireNapi) {{ requireNapi('trace_demo').neverPublished(); }}"
        ),
        )
        .unwrap();
        let native = dir.path().join("native.cpp");
        let source = include_str!("../../../tests/fixtures/napi_bridge/native.cpp");
        let pipeline = Pipeline::new(PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Napi)],
            ..PipelineConfig::all().with_jobs(1)
        });

        let reopened = source.replace(
            "extern \"C\" __attribute__",
            "}\nnamespace demo {\nextern \"C\" __attribute__",
        );
        std::fs::write(&native, reopened).unwrap();
        assert_eq!(pipeline.run(dir.path()).unwrap().napi.bridges.len(), 3);

        let overwritten = source.replace("namespace demo {", "void napi_set_named_property(napi_env, napi_value, const char *, napi_value);\nnamespace demo {")
            .replace("    RegisterExtra(env, exports);", "    RegisterExtra(env, exports);\n    auto alias = exports;\n    napi_set_named_property(env, alias, \"echo\", nullptr);");
        let global_alias = overwritten
            .replace(
                "namespace demo {",
                "static napi_value alias;\nnamespace demo {",
            )
            .replace("auto alias = exports;", "alias = exports;");
        let shadowed = source.replace("static napi_value Init", "static int napi_define_properties(napi_env, napi_value, unsigned, const napi_property_descriptor *) { return 0; }\nstatic napi_value Init");
        for fixture in [overwritten, global_alias, shadowed] {
            std::fs::write(&native, fixture).unwrap();
            let run = pipeline.run(dir.path()).unwrap();
            assert_eq!(run.napi.bridges.len(), 1, "{:#?}", run.napi);
            let cpp = &run.programs.cxx.as_ref().unwrap().program;
            assert_eq!(
                cpp.symbols.function(run.napi.bridges[0].cxx).name,
                "demo::Ping"
            );
        }

        let internal_api = source.replace(
            "void napi_module_register(napi_module *);",
            "static void napi_module_register(napi_module *) {}",
        );
        std::fs::write(&native, internal_api).unwrap();
        assert!(pipeline.run(dir.path()).unwrap().napi.bridges.is_empty());

        std::fs::write(&native, source).unwrap();
        std::fs::write(
            dir.path().join("other.cpp"),
            source
                .replace("namespace demo", "namespace other")
                .replace("RegisterDemo()", "RegisterOther()"),
        )
        .unwrap();
        let run = pipeline.run(dir.path()).unwrap();
        assert!(run.napi.bridges.is_empty());
        assert_eq!(run.napi.diagnostics, ["ambiguous NAPI module trace_demo"]);
    }

    #[test]
    fn rejects_duplicate_satellites() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("main.ts"),
            "export function main(): void {}\n",
        )
        .unwrap();
        let config = PipelineConfig {
            satellites: vec![
                SatelliteConfig::ecma(EcmaOptions::default()),
                SatelliteConfig::ecma(EcmaOptions::default()),
            ],
            analyses: Vec::new(),
            ..PipelineConfig::ecma()
        };
        let error = Pipeline::new(config).run(dir.path()).unwrap_err();
        assert!(
            matches!(error, PipelineError::DuplicateSatellite(LanguageId::Ecma)),
            "{error:?}"
        );
    }

    #[test]
    fn linking_indexed_programs_requires_each_requested_native_fact_set() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("native.cpp"), "void empty() {}\n").unwrap();
        std::fs::write(dir.path().join("main.ts"), "function main() {}\n").unwrap();
        let linking = Pipeline::new(PipelineConfig {
            bridges: vec![
                BridgeSpec::new(BridgeKind::Ani),
                BridgeSpec::new(BridgeKind::Napi),
            ],
            ..PipelineConfig::all().with_jobs(1)
        });
        let ecma = trace_ecma::build_program(dir.path(), &Default::default()).unwrap();
        for passes in [
            vec![],
            vec![BridgeSpec::new(BridgeKind::Ani)],
            linking.config.bridges.clone(),
        ] {
            let complete = passes.len() == 2;
            let indexing = Pipeline::new(PipelineConfig {
                bridges: passes,
                ..PipelineConfig::all().with_jobs(1)
            });
            let index = indexing.index_primary(dir.path()).unwrap().unwrap();
            let result = linking.link_bridges(&index, &ecma);
            if complete {
                let result = result.unwrap();
                assert!(result.ani.bridges.is_empty() && result.napi.bridges.is_empty());
            } else {
                assert!(matches!(result, Err(PipelineError::MissingBridgeInputs)));
            }
        }
    }

    #[test]
    fn rejects_bridge_passes_until_implemented() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.c"), "int main(void) { return 0; }\n").unwrap();
        let config = PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::RuntimeCallback)],
            ..PipelineConfig::cxx()
        };
        let error = Pipeline::new(config).run(dir.path()).unwrap_err();
        assert!(matches!(error, PipelineError::Unsupported(_)));
    }

    #[test]
    fn build_programs_skips_analyses() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.ts"), "export function f(): void {}\n").unwrap();
        let programs = build_programs(dir.path(), &PipelineConfig::ecma()).unwrap();
        assert!(programs.cxx.is_none());
        assert!(programs.ecma.is_some());
    }

    #[test]
    fn indexing_only_uses_the_selected_container_models() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("main.cpp"),
            r#"
            template <typename T> struct Bag { void put(T); T& operator[](int); };
            void target() {}
            void run() { Bag<void (*)()> bag; bag.put(target); bag[0](); }
        "#,
        )
        .unwrap();
        let models = trace_analysis::FnModelSet::from_toml_str(
            r#"
            [[container]]
            name = "Bag"
            element = 0
            operations = [
                { kind = "store", method = "put", arity = 1, value = 0 },
                { kind = "access", method = "operator[]", arity = 1 },
            ]
        "#,
        )
        .unwrap();
        let config = PipelineConfig::cxx().with_analysis(AnalysisSpec::Cxx(AnalyzeOptions {
            models: models.into(),
            ..Default::default()
        }));
        let indexed = build_programs(dir.path(), &config).unwrap();
        let analyzed = Pipeline::new(config).run(dir.path()).unwrap();
        let count = |program: &Program| {
            program
                .flow
                .iter()
                .filter(|flow| matches!(flow, trace_ir::FlowConstraint::ContainerElement { .. }))
                .count()
        };
        let expected = count(&analyzed.programs.cxx.as_ref().unwrap().program);
        assert!(expected > 0);
        assert_eq!(count(&indexed.cxx.unwrap().program), expected);
    }
}
