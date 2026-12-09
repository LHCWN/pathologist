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
mod napi;

pub use ani::{AniBridge, AniLinks};
pub use napi::{NapiBridge, NapiLinks};

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use trace_analysis::{analyze_with_options, AnalysisResult, AnalyzeOptions, Pag};
use trace_ecma::{EcmaFacts, EcmaOptions, EcmaOutput};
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

    fn solve(&self, program: &Program) -> AnalysisRecord {
        let options = match self {
            Self::Cxx(options) => options.clone(),
            Self::Ecma(options) => AnalyzeOptions {
                retain_points_to: false,
                models: Default::default(),
                solve_budget_pops: options.solve_budget_pops,
                solve_budget_secs: options.solve_budget_secs,
                enable_ipc: false,
            },
        };
        let (pag, result) = analyze_with_options(program, options);
        AnalysisRecord {
            kind: self.kind(),
            pag,
            result,
        }
    }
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

/// One satellite frontend's program and its typed language facts.
#[derive(Debug)]
pub struct SatelliteOutput {
    pub language: LanguageId,
    pub program: Program,
    pub facts: SatelliteFacts,
}

/// Typed facts that belong to a satellite, never to the C/C++ core.
#[derive(Debug)]
pub enum SatelliteFacts {
    Ecma(EcmaFacts),
}

impl SatelliteFacts {
    pub const fn language(&self) -> LanguageId {
        match self {
            SatelliteFacts::Ecma(_) => LanguageId::Ecma,
        }
    }
}

/// Programs built by one pipeline run.
///
/// The C/C++ program is primary. Satellites are optional and carry their own
/// facts; there is no merged multi-language `Program`.
#[derive(Debug, Default)]
pub struct ProgramBundle {
    pub cxx: Option<Program>,
    pub satellites: Vec<SatelliteOutput>,
}

impl ProgramBundle {
    pub fn primary(&self) -> Option<&Program> {
        self.cxx.as_ref()
    }

    pub fn satellite(&self, language: LanguageId) -> Option<&SatelliteOutput> {
        self.satellites
            .iter()
            .find(|satellite| satellite.language == language)
    }

    pub fn satellite_mut(&mut self, language: LanguageId) -> Option<&mut SatelliteOutput> {
        self.satellites
            .iter_mut()
            .find(|satellite| satellite.language == language)
    }

    pub fn program(&self, language: LanguageId) -> Option<&Program> {
        match language {
            LanguageId::Cxx => self.primary(),
            LanguageId::Ecma => self
                .satellite(LanguageId::Ecma)
                .map(|satellite| &satellite.program),
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (LanguageId, &Program)> + '_ {
        self.cxx
            .iter()
            .map(|program| (LanguageId::Cxx, program))
            .chain(
                self.satellites
                    .iter()
                    .map(|satellite| (satellite.language, &satellite.program)),
            )
    }

    pub fn len(&self) -> usize {
        usize::from(self.cxx.is_some()) + self.satellites.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// One completed analysis and the engine that produced it.
#[derive(Debug)]
pub struct AnalysisRecord {
    pub kind: AnalysisKind,
    pub pag: Pag,
    pub result: AnalysisResult,
}

/// Everything produced by a pipeline run.
#[derive(Debug, Default)]
pub struct PipelineResult {
    pub programs: ProgramBundle,
    pub analyses: Vec<AnalysisRecord>,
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
                formatter.write_str("ANI linking requires both C/C++ and ECMA analyses")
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

/// A primary program and the configured source evidence retained for linking.
pub struct PrimaryIndex {
    pub program: Program,
    source_views: Option<Arc<bridge_source::SourceViews>>,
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

    /// Build the primary program using the C++ models selected for analysis.
    pub fn build_primary(&self, root: &Path) -> Result<Option<Program>, PipelineError> {
        Ok(self.index_primary(root)?.map(|index| index.program))
    }

    /// Index the primary program and keep configured source evidence for any
    /// selected bridge passes.
    pub fn index_primary(&self, root: &Path) -> Result<Option<PrimaryIndex>, PipelineError> {
        let Some(options) = &self.config.cxx else {
            return Ok(None);
        };
        let jobs = self.config.jobs.max(1);
        let ani = self.has_bridge(BridgeKind::Ani);
        let napi = self.has_bridge(BridgeKind::Napi);
        let source_views =
            (ani || napi).then(|| Arc::new(bridge_source::SourceViews::new(ani, napi)));
        let mut configured;
        let options = if let Some(views) = &source_views {
            configured = options.clone();
            configured.source_observer = Some(views.clone());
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
        Ok(Some(PrimaryIndex {
            program,
            source_views,
        }))
    }

    /// Solve an already indexed primary program, for callers that inspect or
    /// refine the index before running the solver.
    pub fn analyze_primary(&self, program: &Program) -> Result<AnalysisRecord, PipelineError> {
        self.analysis(AnalysisKind::Cxx)
            .ok_or(PipelineError::MissingAnalysis(AnalysisKind::Cxx))
            .map(|analysis| analysis.solve(program))
    }

    /// Run the ECMA branch, for callers that manage primary indexing separately.
    pub fn run_ecma(&self, root: &Path) -> Result<(EcmaOutput, AnalysisRecord), PipelineError> {
        self.validate()?;
        let analysis = self
            .analysis(AnalysisKind::Ecma)
            .ok_or(PipelineError::MissingAnalysis(AnalysisKind::Ecma))?;
        let satellite = self
            .config
            .satellites
            .iter()
            .find(|item| item.language() == LanguageId::Ecma);
        let Some(SatelliteConfig::Ecma(options)) = satellite else {
            return Err(PipelineError::MissingProgram(AnalysisKind::Ecma));
        };
        let output = index_ecma(root, options)?;
        let record = analysis.solve(&output.program);
        Ok((output, record))
    }

    /// Build configured frontends, then run analyses in plan order.
    pub fn run(&self, root: &Path) -> Result<PipelineResult, PipelineError> {
        self.validate()?;
        let primary = self.index_primary(root)?;
        let satellites = self.build_satellites(root)?;
        let ecma = satellites
            .iter()
            .find(|output| output.language == LanguageId::Ecma);
        let mut analyses = Vec::with_capacity(self.config.analyses.len());
        for spec in &self.config.analyses {
            let kind = spec.kind();
            let program = match kind {
                AnalysisKind::Cxx => primary.as_ref().map(|index| &index.program),
                AnalysisKind::Ecma => ecma.map(|output| &output.program),
            }
            .ok_or(PipelineError::MissingProgram(kind))?;
            analyses.push(spec.solve(program));
        }
        let BridgeLinks { ani, napi } = if self.config.bridges.is_empty() {
            BridgeLinks::default()
        } else {
            let cxx = primary.as_ref().ok_or(PipelineError::MissingBridgeInputs)?;
            let ecma = ecma.ok_or(PipelineError::MissingBridgeInputs)?;
            let SatelliteFacts::Ecma(facts) = &ecma.facts;
            self.link_bridges(cxx, &ecma.program, facts)?
        };
        let programs = ProgramBundle {
            cxx: primary.map(|index| index.program),
            satellites,
        };
        Ok(PipelineResult {
            programs,
            analyses,
            ani,
            napi,
        })
    }

    /// Link already indexed graphs after solving their language-local edges.
    pub fn link_bridges(
        &self,
        cxx: &PrimaryIndex,
        ecma: &Program,
        facts: &EcmaFacts,
    ) -> Result<BridgeLinks, PipelineError> {
        self.validate()?;
        if self.config.bridges.is_empty() {
            return Ok(BridgeLinks::default());
        }
        let views = cxx
            .source_views
            .as_ref()
            .ok_or(PipelineError::MissingBridgeInputs)?;
        let mut links = BridgeLinks::default();
        for bridge in &self.config.bridges {
            match bridge.kind {
                BridgeKind::Ani => links.ani = ani::link_ani(&cxx.program, ecma, facts, views),
                BridgeKind::Napi => links.napi = napi::link_napi(&cxx.program, facts, views),
                BridgeKind::RuntimeCallback => unreachable!("validated bridge pass"),
            }
        }
        Ok(links)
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

    fn build_satellites(&self, root: &Path) -> Result<Vec<SatelliteOutput>, PipelineError> {
        let mut satellites = Vec::with_capacity(self.config.satellites.len());
        for satellite in &self.config.satellites {
            let output = match satellite {
                SatelliteConfig::Ecma(options) => {
                    let EcmaOutput { program, facts } = index_ecma(root, options)?;
                    SatelliteOutput {
                        language: LanguageId::Ecma,
                        program,
                        facts: SatelliteFacts::Ecma(facts),
                    }
                }
            };
            satellites.push(output);
        }
        Ok(satellites)
    }
}

fn index_ecma(root: &Path, options: &EcmaOptions) -> Result<EcmaOutput, PipelineError> {
    trace_ecma::build_program(root, options).map_err(|message| PipelineError::Build {
        language: LanguageId::Ecma,
        message,
    })
}

/// Build the configured frontend programs for callers that manage analysis.
pub fn build_programs(
    root: &Path,
    config: &PipelineConfig,
) -> Result<ProgramBundle, PipelineError> {
    let mut config = config.clone();
    config.bridges.clear();
    let pipeline = Pipeline::new(config);
    pipeline.validate_frontends()?;
    Ok(ProgramBundle {
        cxx: pipeline.build_primary(root)?,
        satellites: pipeline.build_satellites(root)?,
    })
}

/// Index and solve an ECMA-only project.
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
    let (output, analysis) = pipeline.run_ecma(root)?;
    Ok((output, analysis.result))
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
        let ecma = result
            .programs
            .satellite(LanguageId::Ecma)
            .expect("ECMA satellite");
        assert!(matches!(ecma.facts, SatelliteFacts::Ecma(_)));
        assert_eq!(result.analyses.len(), 1);
        assert_eq!(result.analyses[0].kind, AnalysisKind::Ecma);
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
        let cpp = result.programs.primary().expect("C/C++ program");
        assert!(cpp.symbols.functions.iter().any(|f| f.name == "helper"));
        let ecma = result
            .programs
            .satellite(LanguageId::Ecma)
            .expect("ECMA satellite");
        assert!(matches!(ecma.facts, SatelliteFacts::Ecma(_)));
        assert!(ecma
            .program
            .symbols
            .functions
            .iter()
            .any(|f| f.name.ends_with("#ecmaMain")));
        assert_eq!(result.analyses.len(), 2);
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
            assert_eq!(result.analyses[0].result.solve.budget_pops, Some(5));
            assert_eq!(result.analyses[1].result.solve.budget_pops, Some(20));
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
            .replace(r#""demo""#, r#""Service""#);
        std::fs::write(dir.path().join("native.cpp"), cpp).unwrap();
        let config = PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Ani)],
            ..PipelineConfig::all().with_jobs(1)
        };
        let pipeline = Pipeline::new(config);
        for (modifier, expected) in [("static ", 1), ("", 0)] {
            let arkts =
                format!("export class Service {{ {modifier}native nativeEcho(value: int): int; }}");
            std::fs::write(dir.path().join("demo.ets"), arkts).unwrap();
            let output = pipeline.run(dir.path()).unwrap();
            assert_eq!(output.analyses.len(), 2);
            assert_eq!(output.ani.bridges.len(), expected, "{:#?}", output.ani);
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
            let cpp = output.programs.primary().unwrap();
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
        let shadowed = source.replace("static napi_value Init", "static int napi_define_properties(napi_env, napi_value, unsigned, const napi_property_descriptor *) { return 0; }\nstatic napi_value Init");
        for fixture in [overwritten, shadowed] {
            std::fs::write(&native, fixture).unwrap();
            let run = pipeline.run(dir.path()).unwrap();
            assert_eq!(run.napi.bridges.len(), 1, "{:#?}", run.napi);
            let cpp = run.programs.primary().unwrap();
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
        assert_eq!(programs.len(), 1);
        assert_eq!(
            programs
                .satellite(LanguageId::Ecma)
                .map(|satellite| satellite.language),
            Some(LanguageId::Ecma)
        );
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
        let expected = count(analyzed.programs.primary().unwrap());
        assert!(expected > 0);
        assert_eq!(count(indexed.primary().unwrap()), expected);
    }
}
