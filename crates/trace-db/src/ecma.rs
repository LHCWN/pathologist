//! SQLite export for the ECMA satellite database and the multi-language
//! bundle metadata database.
//!
//! The C/C++ database keeps its historical schema. ECMA has a standalone
//! schema because its units are modules, not translation units; the bundle
//! metadata database names each language database and carries stable symbol
//! ownership for ECMA exports.

use crate::identity::{database_identity, record_database_identity};
use crate::schema::SCHEMA_VERSION;
use crate::{export_to_sqlite, ExportOptions};
use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use trace_analysis::{AnalysisResult, Pag};
use trace_ecma::EcmaFacts;
use trace_ir::{DiagnosticSeverity, FnId, Linkage, Program, Span, SYNTHETIC_CALL_SITE};

pub const ECMA_SCHEMA_VERSION: i64 = 2;
pub const META_SCHEMA_VERSION: i64 = 3;

pub const ECMA_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS analysis_run (
    id INTEGER PRIMARY KEY,
    trace_version TEXT NOT NULL,
    schema_version INTEGER NOT NULL,
    target_root TEXT NOT NULL,
    created_at TEXT NOT NULL,
    options_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS files (
    id INTEGER PRIMARY KEY,
    path TEXT NOT NULL UNIQUE,
    sha256 TEXT NOT NULL,
    is_dep INTEGER NOT NULL DEFAULT 0,
    language TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS modules (
    id INTEGER PRIMARY KEY,
    file_id INTEGER NOT NULL REFERENCES files(id),
    module_key TEXT NOT NULL UNIQUE,
    path TEXT NOT NULL,
    language TEXT NOT NULL,
    is_external INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS imports (
    id INTEGER PRIMARY KEY,
    module_id INTEGER NOT NULL REFERENCES modules(id),
    local_name TEXT NOT NULL,
    specifier TEXT NOT NULL,
    imported_name TEXT,
    kind TEXT NOT NULL,
    is_type_only INTEGER NOT NULL,
    resolved_module_id INTEGER REFERENCES modules(id),
    file_id INTEGER NOT NULL REFERENCES files(id),
    line INTEGER NOT NULL,
    col INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS exports (
    id INTEGER PRIMARY KEY,
    module_id INTEGER NOT NULL REFERENCES modules(id),
    exported_name TEXT NOT NULL,
    symbol_key TEXT NOT NULL,
    kind TEXT NOT NULL,
    is_default INTEGER NOT NULL,
    is_type_only INTEGER NOT NULL,
    file_id INTEGER NOT NULL REFERENCES files(id),
    line INTEGER NOT NULL,
    col INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS classes (
    id INTEGER PRIMARY KEY,
    module_id INTEGER NOT NULL REFERENCES modules(id),
    symbol_key TEXT NOT NULL,
    name TEXT NOT NULL,
    qualified_name TEXT NOT NULL,
    base TEXT,
    implements_json TEXT NOT NULL,
    is_component INTEGER NOT NULL,
    file_id INTEGER NOT NULL REFERENCES files(id),
    line INTEGER NOT NULL,
    col INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS interfaces (
    id INTEGER PRIMARY KEY,
    module_id INTEGER NOT NULL REFERENCES modules(id),
    symbol_key TEXT NOT NULL,
    name TEXT NOT NULL,
    qualified_name TEXT NOT NULL,
    extends_json TEXT NOT NULL,
    file_id INTEGER NOT NULL REFERENCES files(id),
    line INTEGER NOT NULL,
    col INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS enums (
    id INTEGER PRIMARY KEY,
    module_id INTEGER NOT NULL REFERENCES modules(id),
    symbol_key TEXT NOT NULL,
    name TEXT NOT NULL,
    qualified_name TEXT NOT NULL,
    file_id INTEGER NOT NULL REFERENCES files(id),
    line INTEGER NOT NULL,
    col INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS type_aliases (
    id INTEGER PRIMARY KEY,
    module_id INTEGER NOT NULL REFERENCES modules(id),
    symbol_key TEXT NOT NULL,
    name TEXT NOT NULL,
    qualified_name TEXT NOT NULL,
    file_id INTEGER NOT NULL REFERENCES files(id),
    line INTEGER NOT NULL,
    col INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS functions (
    id INTEGER PRIMARY KEY,
    symbol_key TEXT NOT NULL UNIQUE,
    module_id INTEGER REFERENCES modules(id),
    name TEXT NOT NULL,
    qualified_name TEXT NOT NULL,
    kind TEXT NOT NULL,
    file_id INTEGER NOT NULL REFERENCES files(id),
    line_start INTEGER NOT NULL,
    line_end INTEGER NOT NULL,
    is_defined INTEGER NOT NULL,
    is_exported INTEGER NOT NULL,
    is_native INTEGER NOT NULL,
    is_async INTEGER NOT NULL,
    is_generator INTEGER NOT NULL,
    linkage TEXT NOT NULL,
    signature TEXT NOT NULL,
    is_dep INTEGER NOT NULL DEFAULT 0,
    is_weak INTEGER NOT NULL DEFAULT 0,
    target_id INTEGER
);

CREATE TABLE IF NOT EXISTS call_sites (
    id INTEGER PRIMARY KEY,
    caller_fn_id INTEGER NOT NULL REFERENCES functions(id),
    file_id INTEGER NOT NULL REFERENCES files(id),
    line INTEGER NOT NULL,
    col INTEGER NOT NULL,
    expansion_file_id INTEGER,
    expansion_line INTEGER,
    expansion_col INTEGER,
    callee_text TEXT NOT NULL,
    is_direct INTEGER NOT NULL,
    callee_var INTEGER,
    return_dst INTEGER
);

CREATE TABLE IF NOT EXISTS call_edges (
    id INTEGER PRIMARY KEY,
    call_site_id INTEGER REFERENCES call_sites(id),
    caller_fn_id INTEGER NOT NULL REFERENCES functions(id),
    callee_fn_id INTEGER NOT NULL REFERENCES functions(id),
    resolution TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS diagnostics (
    id INTEGER PRIMARY KEY,
    severity TEXT NOT NULL,
    file_id INTEGER REFERENCES files(id),
    line INTEGER NOT NULL,
    message TEXT NOT NULL,
    stage TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_ecma_modules_file ON modules(file_id);
CREATE INDEX IF NOT EXISTS idx_ecma_functions_module ON functions(module_id);
CREATE INDEX IF NOT EXISTS idx_ecma_functions_name ON functions(name);
CREATE INDEX IF NOT EXISTS idx_ecma_call_edges_caller ON call_edges(caller_fn_id);
CREATE INDEX IF NOT EXISTS idx_ecma_call_edges_callee ON call_edges(callee_fn_id);
CREATE INDEX IF NOT EXISTS idx_ecma_call_edges_site ON call_edges(call_site_id);

"#;

const META_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS analysis_run (
    id INTEGER PRIMARY KEY,
    trace_version TEXT NOT NULL,
    schema_version INTEGER NOT NULL,
    target_root TEXT NOT NULL,
    created_at TEXT NOT NULL,
    options_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS databases (
    db_id INTEGER PRIMARY KEY,
    language TEXT NOT NULL,
    relative_path TEXT NOT NULL UNIQUE,
    schema_version INTEGER NOT NULL,
    content_digest BLOB NOT NULL
);

CREATE TABLE IF NOT EXISTS symbol_owners (
    symbol_key TEXT NOT NULL,
    language TEXT NOT NULL,
    db_id INTEGER NOT NULL REFERENCES databases(db_id),
    PRIMARY KEY (symbol_key, language)
);

CREATE TABLE language_bridges (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL,
    resolution TEXT NOT NULL,
    call_site_id INTEGER NOT NULL,
    caller_db_id INTEGER NOT NULL REFERENCES databases(db_id),
    caller_fn_id INTEGER NOT NULL,
    caller_symbol_key TEXT NOT NULL,
    callee_db_id INTEGER NOT NULL REFERENCES databases(db_id),
    callee_fn_id INTEGER NOT NULL,
    callee_symbol_key TEXT NOT NULL
);

CREATE INDEX idx_bridge_caller ON language_bridges (caller_db_id, caller_fn_id);
CREATE INDEX idx_bridge_callee ON language_bridges (callee_db_id, callee_fn_id);

CREATE TABLE bridge_sites (
    id INTEGER PRIMARY KEY,
    bridge_id INTEGER NOT NULL REFERENCES language_bridges(id),
    file_path TEXT NOT NULL,
    line INTEGER NOT NULL,
    col INTEGER NOT NULL,
    owner TEXT NOT NULL,
    signature TEXT
);

CREATE TABLE bridge_diagnostics (
    id INTEGER PRIMARY KEY,
    message TEXT NOT NULL
);
"#;

pub struct EcmaExportOptions<'a> {
    pub output: &'a Path,
    pub trace_version: &'a str,
}

/// Export one ECMA satellite program and its analysis.
pub fn export_ecma_to_sqlite(
    program: &Program,
    facts: &EcmaFacts,
    analysis: &AnalysisResult,
    opts: &EcmaExportOptions<'_>,
) -> Result<()> {
    export_ecma_with_bridge_facts(program, facts, analysis, opts, None)
}

/// Export an ECMA snapshot with optional versioned bridge evidence.
pub fn export_ecma_with_bridge_facts(
    program: &Program,
    facts: &EcmaFacts,
    analysis: &AnalysisResult,
    opts: &EcmaExportOptions<'_>,
    bridge_facts: Option<&str>,
) -> Result<()> {
    write_snapshot(opts.output, ECMA_SCHEMA, |conn| {
        conn.execute(
            "INSERT INTO analysis_run (trace_version, schema_version, target_root, created_at, options_json) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                opts.trace_version,
                ECMA_SCHEMA_VERSION,
                program.root.display().to_string(),
                chrono_lite_now(),
                serde_json::json!({
                    "languages": ["ecma"],
                    "solver_partial": !analysis.solve.converged,
                    "solver_pops": analysis.solve.pops,
                    "solve_budget_pops": analysis.solve.budget_pops,
                    "solve_budget_secs": analysis.solve.budget_secs,
                })
                .to_string(),
            ],
        )?;

        export_files(conn, program)?;
        export_modules(conn, facts)?;
        export_imports(conn, facts)?;
        export_exports(conn, facts)?;
        export_classes(conn, facts)?;
        export_interfaces(conn, facts)?;
        export_enums(conn, facts)?;
        export_aliases(conn, facts)?;
        export_functions(conn, program, facts)?;
        export_call_sites(conn, program)?;
        export_call_edges(conn, analysis)?;
        export_diagnostics(conn, program, analysis)?;
        write_bridge_facts(conn, bridge_facts)?;
        Ok(())
    })
}

pub(crate) fn write_bridge_facts(conn: &Connection, facts: Option<&str>) -> Result<()> {
    if let Some(payload) = facts {
        conn.execute_batch(
            "CREATE TABLE bridge_facts (
                version INTEGER PRIMARY KEY CHECK (version = 1),
                payload TEXT NOT NULL
             );",
        )?;
        conn.execute("INSERT INTO bridge_facts VALUES (1, ?1)", [payload])?;
    }
    Ok(())
}

/// Symbol key shared by native bridge extraction and snapshot export.
pub fn native_bridge_key(program: &Program, root: &Path, id: FnId) -> String {
    let function = program.symbols.function(id);
    let path = &program.symbols.files[function.file.0 as usize].path;
    let path = path
        .strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    let image = function
        .target
        .and_then(|id| program.link_targets.iter().find(|target| target.id == id))
        .map_or("", |target| target.name.as_str());
    format!(
        "cxx:{path}:{}:{}#{}@{image}",
        function.span.line, function.span.col, function.name
    )
}

pub(crate) fn write_native_bridge_keys(
    conn: &Connection,
    program: &Program,
    endpoints: &BTreeSet<FnId>,
) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE bridge_native_endpoints (
        function_id INTEGER PRIMARY KEY REFERENCES functions(id),
        symbol_key TEXT NOT NULL
    );",
    )?;
    let root = trace_ir::canonicalize(&program.root);
    let mut insert = conn.prepare("INSERT INTO bridge_native_endpoints VALUES (?1, ?2)")?;
    for &id in endpoints {
        if !program
            .symbols
            .function_by_id(id)
            .is_some_and(|function| function.is_defined)
        {
            bail!(
                "cannot export native bridge key for undefined or missing function {}",
                id.0
            );
        }
        insert.execute(params![id.0, native_bridge_key(program, &root, id)])?;
    }
    Ok(())
}

/// Load evidence and the immutable snapshot identity that scopes its local IDs.
pub fn read_bridge_facts(path: &Path) -> Result<(crate::DatabaseIdentity, String)> {
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    if !crate::table_exists(&conn, "bridge_facts")? {
        bail!(
            "{} has no bridge facts; analyze with --emit-bridge-facts",
            path.display()
        );
    }
    let (version, facts): (i64, String) = conn
        .query_row("SELECT version, payload FROM bridge_facts", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .with_context(|| format!("read bridge facts from {}", path.display()))?;
    if version != 1 {
        bail!(
            "unsupported bridge facts version {version} in {}",
            path.display()
        );
    }
    Ok((database_identity(&conn)?, facts))
}

fn write_snapshot(
    output: &Path,
    schema: &str,
    write: impl FnOnce(&Connection) -> Result<()>,
) -> Result<()> {
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let temp = tempfile::NamedTempFile::new_in(parent)?.into_temp_path();
    {
        let conn = Connection::open(&temp)?;
        conn.execute_batch("PRAGMA foreign_keys = ON; BEGIN IMMEDIATE;")?;
        conn.execute_batch(schema)?;
        write(&conn)?;
        record_database_identity(&conn)?;
        conn.execute_batch("COMMIT;")?;
    }
    temp.persist(output)
        .with_context(|| format!("publish {}", output.display()))?;
    Ok(())
}

fn export_files(conn: &Connection, program: &Program) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO files (id, path, sha256, is_dep, language) VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    for file in &program.symbols.files {
        stmt.execute(params![
            file.id.0,
            file.path.display().to_string(),
            "",
            file.is_dep as i32,
            file.language.as_str(),
        ])?;
    }
    Ok(())
}

fn export_modules(conn: &Connection, facts: &EcmaFacts) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO modules (id, file_id, module_key, path, language, is_external) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    for module in &facts.modules {
        stmt.execute(params![
            module.id.0,
            module.file.0,
            module.module_key,
            module.path.display().to_string(),
            module.language.as_str(),
            module.is_external as i32,
        ])?;
    }
    Ok(())
}

fn export_imports(conn: &Connection, facts: &EcmaFacts) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO imports (id, module_id, local_name, specifier, imported_name, kind, is_type_only, resolved_module_id, file_id, line, col) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
    )?;
    for (index, import) in facts.imports.iter().enumerate() {
        stmt.execute(params![
            index as i64 + 1,
            import.module.0,
            import.local_name,
            import.specifier,
            import.imported_name,
            import_kind(import.kind),
            import.is_type_only,
            import.resolved_module.map(|module| module.0),
            import.span.file.0,
            import.span.line,
            import.span.col,
        ])?;
    }
    Ok(())
}

fn export_exports(conn: &Connection, facts: &EcmaFacts) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO exports (id, module_id, exported_name, symbol_key, kind, is_default, is_type_only, file_id, line, col) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
    )?;
    for (index, export) in facts.exports.iter().enumerate() {
        stmt.execute(params![
            index as i64 + 1,
            export.module.0,
            export.exported_name,
            export.symbol_key,
            symbol_kind(export.kind),
            export.is_default,
            export.is_type_only,
            export.span.file.0,
            export.span.line,
            export.span.col,
        ])?;
    }
    Ok(())
}

fn export_classes(conn: &Connection, facts: &EcmaFacts) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO classes (id, module_id, symbol_key, name, qualified_name, base, implements_json, is_component, file_id, line, col) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
    )?;
    for (index, class) in facts.classes.iter().enumerate() {
        stmt.execute(params![
            index as i64 + 1,
            class.module.0,
            class.symbol_key,
            class.name,
            class.qualified_name,
            class.base,
            serde_json::to_string(&class.implements)?,
            class.is_component as i32,
            class.span.file.0,
            class.span.line,
            class.span.col,
        ])?;
    }
    Ok(())
}

fn export_interfaces(conn: &Connection, facts: &EcmaFacts) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO interfaces (id, module_id, symbol_key, name, qualified_name, extends_json, file_id, line, col) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )?;
    for (index, interface) in facts.interfaces.iter().enumerate() {
        stmt.execute(params![
            index as i64 + 1,
            interface.module.0,
            interface.symbol_key,
            interface.name,
            interface.qualified_name,
            serde_json::to_string(&interface.extends)?,
            interface.span.file.0,
            interface.span.line,
            interface.span.col,
        ])?;
    }
    Ok(())
}

fn export_enums(conn: &Connection, facts: &EcmaFacts) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO enums (id, module_id, symbol_key, name, qualified_name, file_id, line, col) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?;
    for (index, enum_decl) in facts.enums.iter().enumerate() {
        stmt.execute(params![
            index as i64 + 1,
            enum_decl.module.0,
            enum_decl.symbol_key,
            enum_decl.name,
            enum_decl.qualified_name,
            enum_decl.span.file.0,
            enum_decl.span.line,
            enum_decl.span.col,
        ])?;
    }
    Ok(())
}

fn export_aliases(conn: &Connection, facts: &EcmaFacts) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO type_aliases (id, module_id, symbol_key, name, qualified_name, file_id, line, col) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?;
    for (index, alias) in facts.aliases.iter().enumerate() {
        stmt.execute(params![
            index as i64 + 1,
            alias.module.0,
            alias.symbol_key,
            alias.name,
            alias.qualified_name,
            alias.span.file.0,
            alias.span.line,
            alias.span.col,
        ])?;
    }
    Ok(())
}

fn export_functions(conn: &Connection, program: &Program, facts: &EcmaFacts) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO functions (id, symbol_key, module_id, name, qualified_name, kind, file_id, line_start, line_end, \
         is_defined, is_exported, is_native, is_async, is_generator, linkage, signature, is_dep, is_weak, target_id) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
    )?;
    for func in &program.symbols.functions {
        let info = facts.function(func.id);
        let (
            symbol_key,
            module,
            name,
            qualified_name,
            kind,
            is_exported,
            is_native,
            is_async,
            is_generator,
        ) = match info {
            Some(info) => (
                info.symbol_key.as_str(),
                Some(info.module.0),
                info.name.as_str(),
                info.qualified_name.as_str(),
                function_kind(info.kind),
                info.is_exported,
                info.is_native,
                info.is_async,
                info.is_generator,
            ),
            None => (
                func.name.as_str(),
                None,
                func.name.as_str(),
                func.name.as_str(),
                "external",
                false,
                false,
                false,
                false,
            ),
        };
        stmt.execute(params![
            func.id.0,
            symbol_key,
            module,
            name,
            qualified_name,
            kind,
            func.file.0,
            func.span.line,
            func.end_line.max(func.span.line),
            func.is_defined as i32,
            is_exported as i32,
            is_native as i32,
            is_async as i32,
            is_generator as i32,
            linkage(func.linkage),
            "",
            program.is_dep_file(func.file) as i32,
            func.is_weak as i32,
            func.target.map(|target| target.0),
        ])?;
    }
    Ok(())
}

fn export_call_sites(conn: &Connection, program: &Program) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO call_sites (id, caller_fn_id, file_id, line, col, expansion_file_id, expansion_line, \
         expansion_col, callee_text, is_direct, callee_var, return_dst) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
    )?;
    for site in &program.symbols.call_sites {
        stmt.execute(params![
            site.id.0,
            site.caller.0,
            site.span.file.0,
            site.span.line,
            site.span.col,
            site.expansion_span.map(|span| span.file.0),
            site.expansion_span.map(|span| span.line),
            site.expansion_span.map(|span| span.col),
            site.callee_name.as_str(),
            site.is_direct as i32,
            site.callee_var.map(|var| var.0),
            site.return_dst.map(|var| var.0),
        ])?;
    }
    Ok(())
}

fn export_call_edges(conn: &Connection, analysis: &AnalysisResult) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO call_edges (id, call_site_id, caller_fn_id, callee_fn_id, resolution) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    for (index, edge) in analysis.call_edges.iter().enumerate() {
        let site = (edge.call_site != SYNTHETIC_CALL_SITE).then_some(edge.call_site.0);
        stmt.execute(params![
            index as i64 + 1,
            site,
            edge.caller.0,
            edge.callee.0,
            resolution(edge.resolution),
        ])?;
    }
    Ok(())
}

fn export_diagnostics(
    conn: &Connection,
    program: &Program,
    analysis: &AnalysisResult,
) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO diagnostics (id, severity, file_id, line, message, stage) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    let mut next_id = 1i64;
    for diagnostic in &program.diagnostics {
        stmt.execute(params![
            next_id,
            severity(diagnostic.severity),
            diagnostic.file.map(|file| file.0),
            diagnostic.line,
            diagnostic.message,
            diagnostic.stage,
        ])?;
        next_id += 1;
    }
    if !analysis.solve.converged {
        stmt.execute(params![
            next_id,
            "warning",
            None::<i64>,
            0i64,
            format!(
                "solver stopped early: {} of {} worklist pops processed; the result is a monotone partial fixpoint",
                analysis.solve.pops,
                analysis
                    .solve
                    .budget_pops
                    .map(|budget| budget.to_string())
                    .unwrap_or_else(|| "unlimited".into())
            ),
            "analyze",
        ])?;
    }
    Ok(())
}

fn import_kind(kind: trace_ecma::EcmaImportKind) -> &'static str {
    use trace_ecma::EcmaImportKind;
    match kind {
        EcmaImportKind::Named => "named",
        EcmaImportKind::Default => "default",
        EcmaImportKind::Namespace => "namespace",
        EcmaImportKind::SideEffect => "side_effect",
    }
}

fn symbol_kind(kind: trace_ecma::EcmaSymbolKind) -> &'static str {
    use trace_ecma::EcmaSymbolKind;
    match kind {
        EcmaSymbolKind::Function => "function",
        EcmaSymbolKind::Class => "class",
        EcmaSymbolKind::Interface => "interface",
        EcmaSymbolKind::Enum => "enum",
        EcmaSymbolKind::TypeAlias => "type_alias",
        EcmaSymbolKind::Namespace => "namespace",
        EcmaSymbolKind::Variable => "variable",
    }
}

fn function_kind(kind: trace_ecma::EcmaFunctionKind) -> &'static str {
    use trace_ecma::EcmaFunctionKind;
    match kind {
        EcmaFunctionKind::Function => "function",
        EcmaFunctionKind::Method => "method",
        EcmaFunctionKind::Constructor => "constructor",
        EcmaFunctionKind::Closure => "closure",
        EcmaFunctionKind::ModuleInit => "module_init",
        EcmaFunctionKind::NamespaceMember => "namespace_member",
        EcmaFunctionKind::External => "external",
    }
}

fn linkage(linkage: Linkage) -> &'static str {
    match linkage {
        Linkage::External => "external",
        Linkage::Internal => "internal",
        Linkage::None => "none",
    }
}

fn resolution(resolution: trace_analysis::ResolutionKind) -> &'static str {
    use trace_analysis::ResolutionKind;
    match resolution {
        ResolutionKind::Direct => "direct",
        ResolutionKind::Indirect => "indirect",
        ResolutionKind::Ambiguous => "ambiguous",
        ResolutionKind::External => "external",
        ResolutionKind::IpcBridge => "ipc",
    }
}

fn severity(severity: DiagnosticSeverity) -> &'static str {
    match severity {
        DiagnosticSeverity::Error => "error",
        DiagnosticSeverity::Warning => "warning",
        DiagnosticSeverity::Info => "info",
    }
}

fn chrono_lite_now() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}", duration.as_secs())
}

/// Options for exporting a multi-language bundle.
pub struct BundleExportOptions<'a> {
    pub output_dir: &'a Path,
    pub target_root: &'a Path,
    pub trace_version: &'a str,
    pub include_points_to: bool,
    pub full_detail: bool,
    pub model_files: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct BundlePaths {
    pub meta: PathBuf,
    pub cxx: Option<PathBuf>,
    pub ecma: Option<PathBuf>,
}

/// A late-bound ECMA to C++ edge with its registration provenance.
pub struct BundleBridge<'a> {
    pub kind: &'a str,
    pub caller: FnId,
    pub callee: FnId,
    pub caller_key: &'a str,
    pub callee_key: &'a str,
    pub registration: Span,
    pub owner: &'a str,
    pub signature: Option<&'a str>,
}

#[derive(Default)]
pub struct BundleLinks<'a> {
    pub passes: &'a [&'a str],
    pub bridges: &'a [BundleBridge<'a>],
    pub diagnostics: &'a [String],
}

/// Export the primary C/C++ program and optional ECMA satellite into a
/// three-database bundle. The C/C++ database keeps its historical schema.
pub fn export_bundle(
    cxx: Option<(&Program, &Pag, &AnalysisResult)>,
    ecma: Option<(&Program, &EcmaFacts, &AnalysisResult)>,
    opts: &BundleExportOptions<'_>,
) -> Result<BundlePaths> {
    export_linked_bundle(cxx, ecma, opts, BundleLinks::default())
}

pub fn export_linked_bundle(
    cxx: Option<(&Program, &Pag, &AnalysisResult)>,
    ecma: Option<(&Program, &EcmaFacts, &AnalysisResult)>,
    opts: &BundleExportOptions<'_>,
    links: BundleLinks<'_>,
) -> Result<BundlePaths> {
    if !links.passes.is_empty() || !links.bridges.is_empty() {
        let (Some((cxx, _, _)), Some((ecma, facts, _))) = (cxx, ecma) else {
            bail!("bridge export requires both language databases");
        };
        for bridge in links.bridges {
            if facts
                .function(bridge.caller)
                .is_none_or(|f| f.symbol_key != bridge.caller_key)
                || ecma.symbols.function_by_id(bridge.caller).is_none()
                || cxx
                    .symbols
                    .function_by_id(bridge.callee)
                    .is_none_or(|f| !f.is_defined)
            {
                bail!(
                    "unknown bridge endpoint: {} -> {}",
                    bridge.caller_key,
                    bridge.callee_key
                );
            }
        }
    }
    if cxx.is_none() && ecma.is_none() {
        bail!("bundle export requires at least one language database");
    }
    fs::create_dir_all(opts.output_dir)
        .with_context(|| format!("create bundle directory {}", opts.output_dir.display()))?;

    let cxx_path = cxx.map(|_| opts.output_dir.join("trace.cxx.db"));
    let ecma_path = ecma.map(|_| opts.output_dir.join("trace.ecma.db"));
    let meta = opts.output_dir.join("trace.meta.db");
    let stage = tempfile::tempdir_in(opts.output_dir)?;
    let mut databases = Vec::new();

    if let Some((program, pag, analysis)) = cxx {
        let path = stage.path().join("trace.cxx.db");
        export_to_sqlite(
            program,
            pag,
            analysis,
            &ExportOptions {
                output: path.clone(),
                trace_version: opts.trace_version.to_owned(),
                include_points_to: opts.include_points_to,
                full_detail: opts.full_detail,
                model_files: opts.model_files.clone(),
            },
        )?;
        let conn = Connection::open(path)?;
        databases.push(DatabaseEntry {
            language: "cxx",
            relative_path: "trace.cxx.db",
            schema_version: SCHEMA_VERSION,
            identity: *database_identity(&conn)?.as_bytes(),
        });
    }

    if let Some((program, facts, analysis)) = ecma {
        let path = stage.path().join("trace.ecma.db");
        export_ecma_to_sqlite(
            program,
            facts,
            analysis,
            &EcmaExportOptions {
                output: &path,
                trace_version: opts.trace_version,
            },
        )?;
        let conn = Connection::open(path)?;
        databases.push(DatabaseEntry {
            language: "ecma",
            relative_path: "trace.ecma.db",
            schema_version: ECMA_SCHEMA_VERSION,
            identity: *database_identity(&conn)?.as_bytes(),
        });
    }

    let symbols: BTreeSet<_> = ecma
        .into_iter()
        .flat_map(|(_, facts, _)| {
            facts
                .exports
                .iter()
                .map(|export| export.symbol_key.as_str())
                .chain(
                    facts
                        .functions
                        .values()
                        .filter(|function| function.is_exported)
                        .map(|function| function.symbol_key.as_str()),
                )
        })
        .collect();
    export_meta(
        &stage.path().join("trace.meta.db"),
        opts.target_root,
        opts.trace_version,
        &databases,
        symbols,
        |file| {
            cxx?.0
                .symbols
                .files
                .get(file.0 as usize)
                .map(|file| file.path.display().to_string())
        },
        &links,
    )?;
    finish_bundle(opts.output_dir, stage, cxx_path, ecma_path, meta)
}

/// Assemble the regular catalog from two independently produced snapshots.
pub fn export_snapshot_bundle(
    cxx: (&Path, crate::DatabaseIdentity),
    ecma: (&Path, crate::DatabaseIdentity),
    output_dir: &Path,
    trace_version: &str,
    links: BundleLinks<'_>,
) -> Result<BundlePaths> {
    let cxx_path = output_dir.join("trace.cxx.db");
    let ecma_path = output_dir.join("trace.ecma.db");
    let meta_path = output_dir.join("trace.meta.db");
    let canonical_input = |path: &Path| {
        path.canonicalize()
            .with_context(|| format!("failed to access input snapshot {}", path.display()))
    };
    let inputs = [canonical_input(cxx.0)?, canonical_input(ecma.0)?];
    for destination in [&cxx_path, &ecma_path, &meta_path] {
        match destination.canonicalize() {
            Ok(path) if inputs.contains(&path) => bail!(
                "bundle output '{}' matches an input snapshot; cannot overwrite an active input snapshot",
                destination.display()
            ),
            Ok(_) => {},
            Err(err) if err.kind() == ErrorKind::NotFound => {},
            Err(err) => return Err(err).with_context(|| format!("check bundle output {}", destination.display())),
        }
    }
    fs::create_dir_all(output_dir)?;
    let stage = tempfile::tempdir_in(output_dir)?;
    let mut databases = Vec::new();
    let mut connections = Vec::new();
    for (language, input, relative_path, supported) in [
        ("cxx", cxx, "trace.cxx.db", crate::SUPPORTED_SCHEMA_VERSIONS),
        ("ecma", ecma, "trace.ecma.db", &[ECMA_SCHEMA_VERSION][..]),
    ] {
        let path = stage.path().join(relative_path);
        fs::copy(input.0, &path)
            .with_context(|| format!("stage {language} snapshot {}", input.0.display()))?;
        let conn = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let schema_version =
            conn.query_row("SELECT schema_version FROM analysis_run", [], |row| {
                row.get(0)
            })?;
        if !supported.contains(&schema_version) || database_identity(&conn)? != input.1 {
            bail!(
                "incompatible or replaced {language} snapshot {}",
                input.0.display()
            );
        }
        databases.push(DatabaseEntry {
            language,
            relative_path,
            schema_version,
            identity: *input.1.as_bytes(),
        });
        connections.push(conn);
    }
    let native = &connections[0];
    let managed = &connections[1];
    crate::use_raw_relations(native)?;
    if !links.bridges.is_empty() && !crate::table_exists(native, "bridge_native_endpoints")? {
        bail!("C/C++ snapshot has no native bridge endpoint keys; re-analyze with --emit-bridge-facts");
    }
    let mut files = BTreeMap::new();
    let mut native_endpoint = native.prepare("SELECT is_defined FROM functions WHERE id = ?1")?;
    let mut managed_endpoint = managed.prepare("SELECT symbol_key FROM functions WHERE id = ?1")?;
    let mut file = native.prepare("SELECT path FROM files WHERE id = ?1")?;
    let mut checked_native = BTreeMap::new();
    let mut checked_managed = BTreeSet::new();
    for bridge in links.bridges {
        let key = match checked_native.entry(bridge.callee) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let defined = native_endpoint
                    .query_row([bridge.callee.0], |row| row.get::<_, bool>(0))
                    .with_context(|| {
                        format!("unknown native bridge endpoint: {}", bridge.callee_key)
                    })?;
                if !defined {
                    bail!("native bridge endpoint has no body: {}", bridge.callee_key);
                }
                let key = native
                    .prepare_cached(
                        "SELECT symbol_key FROM bridge_native_endpoints WHERE function_id = ?1",
                    )?
                    .query_row([bridge.callee.0], |row| row.get::<_, String>(0))
                    .with_context(|| {
                        format!(
                            "missing native bridge endpoint key for function {}",
                            bridge.callee.0
                        )
                    })?;
                entry.insert(key)
            }
        };
        if key != bridge.callee_key {
            bail!(
                "native bridge endpoint key mismatch for function {}: expected {}, got {}",
                bridge.callee.0,
                key,
                bridge.callee_key
            );
        }
        if checked_managed.insert((bridge.caller, bridge.caller_key))
            && managed_endpoint
                .query_row([bridge.caller.0], |row| row.get::<_, String>(0))
                .with_context(|| {
                    format!("unknown managed bridge endpoint: {}", bridge.caller_key)
                })?
                != bridge.caller_key
        {
            bail!("unknown managed bridge endpoint: {}", bridge.caller_key);
        }
        if let std::collections::btree_map::Entry::Vacant(entry) =
            files.entry(bridge.registration.file)
        {
            entry.insert(
                file.query_row([bridge.registration.file.0], |row| row.get::<_, String>(0))?,
            );
        }
    }
    let symbols = managed.prepare(
        "SELECT symbol_key FROM exports UNION SELECT symbol_key FROM functions WHERE is_exported",
    )?.query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    let root = managed.query_row("SELECT target_root FROM analysis_run", [], |row| {
        row.get::<_, String>(0)
    })?;
    export_meta(
        &stage.path().join("trace.meta.db"),
        Path::new(&root),
        trace_version,
        &databases,
        symbols.iter().map(String::as_str),
        |file| files.get(&file).cloned(),
        &links,
    )?;
    drop((native_endpoint, managed_endpoint, file));
    drop(connections);
    finish_bundle(
        output_dir,
        stage,
        Some(cxx_path),
        Some(ecma_path),
        meta_path,
    )
}

fn finish_bundle(
    output_dir: &Path,
    stage: tempfile::TempDir,
    cxx_path: Option<PathBuf>,
    ecma_path: Option<PathBuf>,
    meta: PathBuf,
) -> Result<BundlePaths> {
    // Serialise writers and publish the catalog last. Readers compare each
    // member's persisted identity to the catalog and fail on a mismatch; do not
    // replace a bundle while it is being inspected.
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(output_dir.join(".trace-bundle.lock"))?;
    lock.lock()?;
    let members: Vec<_> = cxx_path
        .iter()
        .chain(&ecma_path)
        .map(PathBuf::as_path)
        .collect();
    if meta.try_exists()? && !meta.is_dir() {
        let old = Connection::open_with_flags(&meta, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("read existing bundle catalog {}", meta.display()))?;
        let mut query =
            old.prepare("SELECT relative_path FROM databases ORDER BY relative_path")?;
        let old_members = query
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if old_members.iter().map(Path::new).ne(members
            .iter()
            .map(|path| Path::new(path.file_name().expect("bundle filename"))))
        {
            bail!(
                "bundle members would change in {}; choose a different --bundle directory",
                output_dir.display()
            );
        }
    }
    publish_bundle(stage, &members, &meta)?;

    Ok(BundlePaths {
        meta,
        cxx: cxx_path,
        ecma: ecma_path,
    })
}

fn publish_bundle(stage: tempfile::TempDir, members: &[&Path], meta: &Path) -> Result<()> {
    let destinations = members.iter().copied().chain(std::iter::once(meta));
    for path in destinations.clone() {
        if path.is_dir() {
            bail!("bundle output is a directory: {}", path.display());
        }
    }

    // Preserve old members under the writer lock before replacing any live path.
    let previous = stage.path().join("previous");
    fs::create_dir(&previous)?;
    let mut backups = Vec::with_capacity(members.len());
    for &path in members {
        let backup = previous.join(path.file_name().expect("bundle filename"));
        match fs::hard_link(path, &backup) {
            Ok(()) => backups.push(Some(backup)),
            Err(err) if err.kind() == ErrorKind::NotFound => backups.push(None),
            Err(_) => {
                fs::copy(path, &backup).with_context(|| format!("back up {}", path.display()))?;
                backups.push(Some(backup));
            }
        }
    }

    for (published, path) in destinations.enumerate() {
        let name = path.file_name().expect("bundle filename");
        if let Err(err) = fs::rename(stage.path().join(name), path) {
            let publish_error =
                anyhow::Error::new(err).context(format!("publish {}", path.display()));
            let mut rollback_errors = Vec::new();
            for (&path, backup) in members.iter().zip(&backups).take(published).rev() {
                let result = match backup {
                    Some(backup) => fs::rename(backup, path),
                    None => fs::remove_file(path),
                };
                if let Err(err) = result {
                    rollback_errors.push(format!("{}: {err}", path.display()));
                }
            }
            if rollback_errors.is_empty() {
                return Err(publish_error);
            }
            let retained = stage.keep().join("previous");
            return Err(publish_error.context(format!(
                "bundle rollback failed for {}. Previous files retained in {}",
                rollback_errors.join(", "),
                retained.display()
            )));
        }
    }
    Ok(())
}

struct DatabaseEntry<'a> {
    language: &'a str,
    relative_path: &'a str,
    schema_version: i64,
    identity: [u8; 32],
}

fn export_meta<'a>(
    output: &Path,
    target_root: &Path,
    trace_version: &str,
    databases: &[DatabaseEntry<'_>],
    ecma_symbols: impl IntoIterator<Item = &'a str>,
    file_path: impl Fn(trace_ir::FileId) -> Option<String>,
    links: &BundleLinks<'_>,
) -> Result<()> {
    write_snapshot(output, META_SCHEMA, |conn| {
        conn.execute(
            "INSERT INTO analysis_run (trace_version, schema_version, target_root, created_at, options_json) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                trace_version,
                META_SCHEMA_VERSION,
                target_root.display().to_string(),
                chrono_lite_now(),
                serde_json::json!({
                    "bundle": true,
                    "bridge_passes": links.passes,
                    "languages": databases.iter().map(|entry| entry.language).collect::<Vec<_>>(),
                })
                .to_string(),
            ],
        )?;
        for (db_id, entry) in (1i64..).zip(databases.iter()) {
            conn.execute(
                "INSERT INTO databases (db_id, language, relative_path, schema_version, content_digest) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    db_id,
                    entry.language,
                    entry.relative_path,
                    entry.schema_version,
                    entry.identity.as_slice(),
                ],
            )?;
        }
        if let Some((db_id, _)) = (1i64..)
            .zip(databases)
            .find(|(_, entry)| entry.language == "ecma")
        {
            let mut insert = conn.prepare_cached(
                "INSERT OR IGNORE INTO symbol_owners (symbol_key, language, db_id)
                 VALUES (?1, 'ecma', ?2)",
            )?;
            for symbol in ecma_symbols {
                insert.execute(params![symbol, db_id])?;
            }
        }
        if !links.bridges.is_empty() {
            write_bridges(conn, databases, file_path, links.bridges)?;
        }
        for message in links.diagnostics {
            conn.execute(
                "INSERT INTO bridge_diagnostics (message) VALUES (?1)",
                [message],
            )?;
        }
        Ok(())
    })
}

fn write_bridges(
    conn: &Connection,
    databases: &[DatabaseEntry<'_>],
    file_path: impl Fn(trace_ir::FileId) -> Option<String>,
    bridges: &[BundleBridge<'_>],
) -> Result<()> {
    let database_id = |language| {
        (1i64..)
            .zip(databases)
            .find(|(_, entry)| entry.language == language)
            .map(|(id, _)| id)
            .context("bridge endpoint database is missing")
    };
    let caller_db = database_id("ecma")?;
    let callee_db = database_id("cxx")?;
    let mut rows = BTreeMap::<_, Vec<_>>::new();
    for bridge in bridges {
        rows.entry((bridge.kind, bridge.caller_key, bridge.callee_key))
            .or_default()
            .push(bridge);
    }
    let mut insert = conn.prepare(
        "INSERT INTO language_bridges VALUES (?1, ?2, 'language_bridge', ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )?;
    let mut sites = conn.prepare(
        "INSERT INTO bridge_sites (bridge_id, file_path, line, col, owner, signature) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    let mut owners = conn.prepare(
        "INSERT OR IGNORE INTO symbol_owners (symbol_key, language, db_id) VALUES (?1, ?2, ?3)",
    )?;
    for (id, ((kind, caller_key, callee_key), entries)) in (1i64..).zip(rows) {
        let first = entries[0];
        owners.execute(params![caller_key, "ecma", caller_db])?;
        owners.execute(params![callee_key, "cxx", callee_db])?;
        insert.execute(params![
            id,
            kind,
            SYNTHETIC_CALL_SITE.0,
            caller_db,
            first.caller.0,
            caller_key,
            callee_db,
            first.callee.0,
            callee_key,
        ])?;
        for entry in entries {
            let span = entry.registration;
            let path = file_path(span.file).context("bridge registration file is missing")?;
            sites.execute(params![
                id,
                path,
                span.line,
                span.col,
                entry.owner,
                entry.signature
            ])?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use trace_analysis::analyze;
    use trace_ecma::EcmaOptions;

    #[test]
    fn read_bridge_facts_rejects_missing_empty_and_unsupported_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.db");
        let conn = Connection::open(&path).unwrap();
        let error = || read_bridge_facts(&path).unwrap_err().to_string();
        assert!(error().contains("no bridge facts"));
        conn.execute_batch("CREATE TABLE bridge_facts (version INTEGER PRIMARY KEY, payload TEXT)")
            .unwrap();
        assert!(error().contains("read bridge facts"));
        conn.execute("INSERT INTO bridge_facts VALUES (2, '{}')", [])
            .unwrap();
        assert!(error().contains("unsupported bridge facts version 2"));
    }

    #[test]
    fn snapshot_bundle_links_legacy_native_graphs_and_rejects_invalid_endpoints() {
        let dir = tempfile::tempdir().unwrap();
        let cxx = dir.path().join("native.db");
        let ecma = dir.path().join("managed.db");
        let native = Connection::open(&cxx).unwrap();
        native
            .execute_batch(
                "CREATE TABLE analysis_run (schema_version INTEGER);
            CREATE TABLE functions (id INTEGER PRIMARY KEY, is_defined INTEGER);
            INSERT INTO functions VALUES (1, 1), (2, 0), (4, 1);
            CREATE TABLE files (id INTEGER PRIMARY KEY, path TEXT);
            INSERT INTO files VALUES (1, 'native.cpp');
            CREATE TABLE bridge_native_endpoints (function_id INTEGER PRIMARY KEY, symbol_key TEXT);
            INSERT INTO bridge_native_endpoints VALUES (1, 'cxx:native.cpp:1:5#Echo@'), (4, 'cxx:native.cpp:1:28#Echo@');",
            )
            .unwrap();
        let managed = Connection::open(&ecma).unwrap();
        managed
            .execute_batch(
                "CREATE TABLE analysis_run (schema_version INTEGER, target_root TEXT);
            CREATE TABLE functions (id INTEGER PRIMARY KEY, symbol_key TEXT, is_exported INTEGER);
            CREATE TABLE exports (symbol_key TEXT);
            INSERT INTO functions VALUES (1, 'managed#echo', 1);",
            )
            .unwrap();
        managed
            .execute(
                "INSERT INTO analysis_run VALUES (?1, '.')",
                [ECMA_SCHEMA_VERSION],
            )
            .unwrap();
        let managed_id = database_identity(&managed).unwrap();
        let mut bridge = BundleBridge {
            kind: "napi",
            caller: FnId(1),
            callee: FnId(1),
            caller_key: "managed#echo",
            callee_key: "cxx:native.cpp:1:5#Echo@",
            registration: Span::new(trace_ir::FileId(1), 4, 2),
            owner: "demo",
            signature: None,
        };
        let publish = |id, output: &Path, bridges: &[BundleBridge<'_>]| {
            export_snapshot_bundle(
                (&cxx, id),
                (&ecma, managed_id),
                output,
                "test",
                BundleLinks {
                    passes: &["napi"],
                    bridges,
                    diagnostics: &[],
                },
            )
        };
        for version in [7, 8] {
            native
                .execute_batch(&format!(
                    "DELETE FROM analysis_run; INSERT INTO analysis_run VALUES ({version});"
                ))
                .unwrap();
            let id = database_identity(&native).unwrap();
            let paths = publish(
                id,
                &dir.path().join(format!("bundle-{version}")),
                std::slice::from_ref(&bridge),
            )
            .unwrap();
            assert!(paths.meta.is_file());
        }
        let rejected = dir.path().join("rejected");
        let id = database_identity(&native).unwrap();
        assert!(
            publish(managed_id, &rejected, std::slice::from_ref(&bridge))
                .unwrap_err()
                .to_string()
                .contains("incompatible or replaced cxx snapshot")
        );
        for (callee, message) in [
            (FnId(2), "native bridge endpoint has no body"),
            (FnId(3), "unknown native bridge endpoint"),
            (FnId(4), "native bridge endpoint key mismatch"),
        ] {
            bridge.callee = callee;
            assert!(publish(id, &rejected, std::slice::from_ref(&bridge))
                .unwrap_err()
                .to_string()
                .contains(message));
        }
        bridge.callee = FnId(1);
        let incorrect_key = BundleBridge {
            callee_key: "cxx:native.cpp:1:28#Echo@",
            ..bridge
        };
        let repeated = [bridge, incorrect_key];
        assert!(publish(id, &rejected, &repeated)
            .unwrap_err()
            .to_string()
            .contains("native bridge endpoint key mismatch"));
        let [mut bridge, _] = repeated;
        bridge.caller = FnId(3);
        assert!(publish(id, &rejected, std::slice::from_ref(&bridge))
            .unwrap_err()
            .to_string()
            .contains("unknown managed bridge endpoint"));
        bridge.caller = FnId(1);
        native
            .execute_batch("DROP TABLE bridge_native_endpoints")
            .unwrap();
        let id = database_identity(&native).unwrap();
        assert!(publish(id, &rejected, std::slice::from_ref(&bridge))
            .unwrap_err()
            .to_string()
            .contains("no native bridge endpoint keys"));
        native.execute_batch("UPDATE analysis_run SET schema_version = 9; CREATE TABLE lambda_owners (id INTEGER);").unwrap();
        let id = database_identity(&native).unwrap();
        assert!(publish(id, &rejected, std::slice::from_ref(&bridge))
            .unwrap_err()
            .to_string()
            .contains("incomplete raw graph: raw_functions"));
        assert_eq!(rejected.read_dir().unwrap().count(), 0);
    }

    #[test]
    fn snapshot_bundle_rejects_all_input_destination_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("bundle");
        fs::create_dir(&out).unwrap();
        let other = dir.path().join("other.db");
        fs::write(&other, "other input").unwrap();
        let identity = database_identity(&Connection::open_in_memory().unwrap()).unwrap();
        for name in ["trace.cxx.db", "trace.ecma.db", "trace.meta.db"] {
            let input = out.join(name);
            fs::write(&input, "protected input").unwrap();
            for (cxx, ecma) in [(&input, &other), (&other, &input)] {
                let err = export_snapshot_bundle(
                    (cxx, identity),
                    (ecma, identity),
                    &out,
                    "test",
                    BundleLinks::default(),
                )
                .unwrap_err();
                assert!(
                    err.to_string().contains("matches an input snapshot"),
                    "{err:#}"
                );
                assert_eq!(fs::read_to_string(&input).unwrap(), "protected input");
                assert_eq!(out.read_dir().unwrap().count(), 1);
            }
            fs::remove_file(input).unwrap();
        }
        #[cfg(unix)]
        {
            let input = dir.path().join("native.db");
            fs::write(&input, "protected input").unwrap();
            let destination = out.join("trace.ecma.db");
            std::os::unix::fs::symlink(&input, &destination).unwrap();
            let err = export_snapshot_bundle(
                (&input, identity),
                (&other, identity),
                &out,
                "test",
                BundleLinks::default(),
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("matches an input snapshot"),
                "{err:#}"
            );
            assert_eq!(fs::read_link(&destination).unwrap(), input);
        }
    }

    #[test]
    fn exports_ecma_schema_and_call_graph() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("main.ts"),
            "export function helper(): void {}\nexport function main(): void { helper(); }\n",
        )
        .unwrap();
        let output = trace_ecma::build_program(dir.path(), &EcmaOptions::default()).unwrap();
        let (_pag, analysis) = analyze(&output.program);
        let db = dir.path().join("trace.ecma.db");
        export_ecma_to_sqlite(
            &output.program,
            &output.facts,
            &analysis,
            &EcmaExportOptions {
                output: &db,
                trace_version: "test",
            },
        )
        .unwrap();
        let conn = Connection::open(db).unwrap();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM modules", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert!(
            conn.query_row("SELECT COUNT(*) FROM call_edges", [], |row| row
                .get::<_, i64>(0))
                .unwrap()
                >= 1
        );
        assert!(record_database_identity(&conn).is_ok());
    }

    #[test]
    fn exports_bundle_metadata() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("main.ts"),
            "export function main(): void {}\n",
        )
        .unwrap();
        let output = trace_ecma::build_program(dir.path(), &EcmaOptions::default()).unwrap();
        let (_pag, analysis) = analyze(&output.program);
        let paths = export_bundle(
            None,
            Some((&output.program, &output.facts, &analysis)),
            &BundleExportOptions {
                output_dir: dir.path(),
                target_root: dir.path(),
                trace_version: "test",
                include_points_to: false,
                full_detail: false,
                model_files: Vec::new(),
            },
        )
        .unwrap();
        assert!(paths.meta.is_file());
        assert!(paths.ecma.as_ref().is_some_and(|path| path.is_file()));
        let conn = Connection::open(paths.meta).unwrap();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM databases", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert!(
            conn.query_row("SELECT COUNT(*) FROM symbol_owners", [], |row| row
                .get::<_, i64>(0))
                .unwrap()
                >= 1
        );
    }

    #[test]
    fn bundle_publish_restores_members_if_catalog_replacement_fails() {
        let dir = tempfile::tempdir().unwrap();
        let cxx = dir.path().join("trace.cxx.db");
        let ecma = dir.path().join("trace.ecma.db");
        let meta = dir.path().join("trace.meta.db");
        fs::write(&cxx, "old C++").unwrap();
        fs::write(&meta, "old catalog").unwrap();

        for previous_ecma in [None, Some("old ECMA")] {
            if let Some(contents) = previous_ecma {
                fs::write(&ecma, contents).unwrap();
            }
            let stage = tempfile::tempdir_in(dir.path()).unwrap();
            fs::write(stage.path().join("trace.cxx.db"), "new C++").unwrap();
            fs::write(stage.path().join("trace.ecma.db"), "new ECMA").unwrap();
            // Leave out the staged catalog to fail the last rename on any platform.
            let error = publish_bundle(stage, &[&cxx, &ecma], &meta).unwrap_err();
            assert!(error.to_string().contains("trace.meta.db"), "{error:#}");
            assert_eq!(fs::read_to_string(&cxx).unwrap(), "old C++");
            assert_eq!(fs::read_to_string(&meta).unwrap(), "old catalog");
            if let Some(contents) = previous_ecma {
                assert_eq!(fs::read_to_string(&ecma).unwrap(), contents);
            } else {
                assert!(!ecma.exists());
            }
        }
    }

    #[test]
    fn empty_bundle_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let error = export_bundle(
            None,
            None,
            &BundleExportOptions {
                output_dir: dir.path(),
                target_root: dir.path(),
                trace_version: "test",
                include_points_to: false,
                full_detail: false,
                model_files: Vec::new(),
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("at least one"));
    }

    #[test]
    fn diagnostic_severity_is_stable() {
        assert_eq!(severity(DiagnosticSeverity::Error), "error");
        assert_eq!(severity(DiagnosticSeverity::Warning), "warning");
        assert_eq!(severity(DiagnosticSeverity::Info), "info");
    }
}
