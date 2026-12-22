mod interop;
use crate::collect;
use crate::model::{ClassDecl, EcmaUnit, FnDecl, ModuleDecl, ReceiverHint, SourceSpan};
use crate::normalize;
use crate::normalize::char_column;
use crate::resolve::{self, ExternalImport, ImportTarget, ResolvedProject, SymbolRef};
use crate::{
    EcmaClass, EcmaEnum, EcmaExport, EcmaFacts, EcmaFunctionInfo, EcmaFunctionKind, EcmaImport,
    EcmaImportKind, EcmaInterface, EcmaModule, EcmaModuleId, EcmaNapiMember, EcmaOptions,
    EcmaOutput, EcmaSymbolKind, EcmaTypeAlias, UiMode,
};
use rustc_hash::{FxHashMap, FxHashSet};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use trace_ir::{
    CallSite, CallSiteDetails, CvQualification, DiagnosticSeverity, FileId, FlowConstraint, FnId,
    Function, Linkage, ReturnFlow, Span, StorageClass, TempKind, VarId, Variable,
};
use tree_sitter::{Node, Parser};

// A long chain can traverse several lowering routines for every syntax node.
// Keep the recursive path bounded even on a test thread's stack.
const MAX_LOWERING_DEPTH: usize = 96;
const MAX_CALLEE_TEXT_BYTES: usize = 512;

pub(crate) fn build_program(root: &Path, opts: &EcmaOptions) -> Result<EcmaOutput, String> {
    let root = trace_ir::canonicalize(root);
    if !root.exists() {
        return Err(format!("ECMA target does not exist: {}", root.display()));
    }
    if root.is_file() && !crate::is_ecma_path(&root) {
        return Err(format!("unsupported ECMA source {}", root.display()));
    }
    let key_root = if root.is_file() {
        root.parent().unwrap_or(&root)
    } else {
        &root
    };
    let mut seen = FxHashSet::default();
    let mut files = Vec::new();
    for (base, prefix) in std::iter::once((root.clone(), String::new())).chain(
        opts.api_roots
            .iter()
            .enumerate()
            .map(|(index, path)| (trace_ir::canonicalize(path), format!("<api{index}>/"))),
    ) {
        if opts.require_local_inputs && !base.starts_with(key_root) {
            return Err(format!(
                "ECMA API root is outside the target tree: {}",
                base.display()
            ));
        }
        if !prefix.is_empty() && !base.is_dir() {
            return Err(format!(
                "ECMA API root is not a directory: {}",
                base.display()
            ));
        }
        for path in crate::discover::discover_ecma_files(&base) {
            let path = trace_ir::canonicalize(&path);
            if opts.require_local_inputs && !path.starts_with(key_root) {
                return Err(format!(
                    "ECMA source is outside the target tree: {}",
                    path.display()
                ));
            }
            if seen.insert(path.clone()) {
                let key_base = if prefix.is_empty() { key_root } else { &base };
                let key = format!("{prefix}{}", module_key(key_base, &path));
                files.push((path, key, !prefix.is_empty()));
            }
        }
    }
    let mut program = trace_ir::Program::new(root.clone());
    let mut facts = EcmaFacts::default();
    if files.is_empty() {
        return Ok(EcmaOutput { program, facts });
    }

    let parsed_files = parse_ecma_files_parallel(&files, opts.jobs)?;
    let mut units = Vec::with_capacity(files.len());
    for ((path, module_key, is_external), parsed) in files.into_iter().zip(parsed_files) {
        let ParsedEcmaFile {
            language,
            source,
            line_starts,
            decls,
            package,
            parse_errors,
            invalid_utf8_line,
        } = parsed;
        let file = program
            .symbols
            .add_file_interned_with_language(&path, language);
        if let Some(line) = invalid_utf8_line {
            program.diagnostics.push(trace_ir::Diagnostic {
                severity: DiagnosticSeverity::Warning,
                file: Some(file),
                line,
                message: "invalid UTF-8 decoded with replacement characters".into(),
                stage: "ecma".into(),
            });
        }
        facts.add_module(EcmaModule {
            id: EcmaModuleId(0),
            file,
            module_key: module_key.clone(),
            path: path.clone(),
            language,
            package,
            is_external,
        });
        units.push(EcmaUnit {
            path,
            module_key,
            source,
            line_starts,
            decls,
            file,
            language,
            parse_errors,
        });
    }

    let mut lowerer = Lowerer::new(&mut program, &mut facts, &root, units, opts);
    lowerer.register();
    lowerer.lower()?;
    lowerer.resolve_interop();
    lowerer.finish();
    Ok(EcmaOutput { program, facts })
}

struct ParsedEcmaFile {
    language: trace_ir::Language,
    source: String,
    line_starts: Vec<usize>,
    decls: ModuleDecl,
    package: Option<String>,
    parse_errors: (usize, u32),
    invalid_utf8_line: Option<u32>,
}

fn parse_ecma_file(path: &Path) -> Result<ParsedEcmaFile, String> {
    let language = crate::discover::language_of(path)
        .ok_or_else(|| format!("unsupported ECMA source {}", path.display()))?;
    let bytes = std::fs::read(path).map_err(|error| format!("read {}: {error}", path.display()))?;
    let (source, invalid_utf8_line) = match String::from_utf8(bytes) {
        Ok(source) => (source, None),
        Err(error) => {
            let first_invalid = error.utf8_error().valid_up_to();
            let bytes = error.into_bytes();
            let line = bytes[..first_invalid]
                .iter()
                .filter(|&&byte| byte == b'\n')
                .count() as u32
                + 1;
            (String::from_utf8_lossy(&bytes).into_owned(), Some(line))
        }
    };
    let ParsedEcmaSource {
        tree,
        native_ranges,
        package,
    } = parse_ecma_source(language, &source, path)?;
    let parse_errors = parse_errors(tree.root_node());
    let line_starts = normalize::line_starts(&source);
    let declaration_file = path.file_name().is_some_and(|name| {
        let name = name.to_string_lossy();
        name.ends_with(".d.ts") || name.ends_with(".d.ets") || name.ends_with(".d.ats")
    });
    let decls = collect::collect(
        &tree,
        &source,
        &line_starts,
        &native_ranges,
        declaration_file,
    );
    Ok(ParsedEcmaFile {
        language,
        source,
        line_starts,
        decls,
        package,
        parse_errors,
        invalid_utf8_line,
    })
}

fn parse_ecma_files_parallel(
    files: &[(PathBuf, String, bool)],
    jobs: usize,
) -> Result<Vec<ParsedEcmaFile>, String> {
    let jobs = if jobs == 0 { 1 } else { jobs }.min(files.len()).max(1);
    if jobs == 1 || files.len() <= 1 {
        return files
            .iter()
            .map(|(path, _, _)| parse_ecma_file(path))
            .collect();
    }
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<Result<ParsedEcmaFile, String>>>> =
        Mutex::new((0..files.len()).map(|_| None).collect());
    std::thread::scope(|scope| -> Result<(), String> {
        let mut handles = Vec::with_capacity(jobs);
        for worker in 0..jobs {
            let handle = std::thread::Builder::new()
                .name(format!("trace-ecma-parse-{worker}"))
                .stack_size(16 * 1024 * 1024)
                .spawn_scoped(scope, || loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some((path, _, _)) = files.get(index) else {
                        break;
                    };
                    let parsed = parse_ecma_file(path);
                    let mut guard = results.lock().unwrap_or_else(|error| error.into_inner());
                    guard[index] = Some(parsed);
                })
                .map_err(|error| format!("spawn ECMA parse worker: {error}"))?;
            handles.push(handle);
        }
        drop(handles);
        Ok(())
    })?;
    let parsed = results
        .into_inner()
        .unwrap_or_else(|error| error.into_inner());
    let mut ordered = Vec::with_capacity(parsed.len());
    for entry in parsed {
        ordered.push(entry.expect("every ECMA file parsed exactly once")?);
    }
    Ok(ordered)
}

fn module_key(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .map(|relative| relative.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.to_string_lossy().replace('\\', "/"))
}

#[derive(Debug, Clone)]
enum Binding {
    Value(VarId),
    Direct(FnId),
    Symbol(SymbolRef),
    ExternalImport(ExternalImport),
}

impl Binding {
    fn variable(&self) -> Option<VarId> {
        match self {
            Self::Value(var) => Some(*var),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
struct RegisteredFn {
    fn_id: FnId,
    path: String,
    start_byte: usize,
    kind: EcmaFunctionKind,
    class_name: Option<String>,
    params: Vec<(Option<String>, VarId)>,
    this_var: Option<VarId>,
    is_defined: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct ReceiverClass {
    symbol: SymbolRef,
    static_side: bool,
}

impl ReceiverClass {
    fn instance(symbol: SymbolRef) -> Self {
        Self {
            symbol,
            static_side: false,
        }
    }

    fn static_object(symbol: SymbolRef) -> Self {
        Self {
            symbol,
            static_side: true,
        }
    }
}

struct Lowerer<'a> {
    program: &'a mut trace_ir::Program,
    facts: &'a mut EcmaFacts,
    root: PathBuf,
    units: Vec<EcmaUnit>,
    opts: EcmaOptions,
    resolved: Option<ResolvedProject>,
    path_fns: Vec<FxHashMap<String, Vec<FnId>>>,
    module_inits: Vec<FnId>,
    registered: Vec<Vec<RegisteredFn>>,
    decl_fns: Vec<FxHashMap<usize, FnId>>,
    getters: FxHashSet<FnId>,
    setters: FxHashSet<FnId>,
    fn_params: FxHashMap<FnId, Vec<(Option<String>, VarId)>>,
    externals: FxHashMap<String, FnId>,
    component_classes: Vec<FxHashSet<String>>,
    class_paths: Vec<FxHashMap<usize, String>>,
    local_class_methods: Vec<FxHashMap<usize, std::ops::Range<usize>>>,
    module_scopes: Vec<FxHashMap<String, Binding>>,
    namespace_cells: Vec<FxHashMap<usize, FxHashMap<String, Binding>>>,
    static_fields: Vec<FxHashMap<String, VarId>>,
    scopes: Vec<FxHashMap<String, Binding>>,
    fn_scope: usize,
    current_unit: usize,
    current_fn: FnId,
    current_path: String,
    current_class: Option<String>,
    static_this: bool,
    this_var: Option<VarId>,
    // An absent key is untyped. A conflicting hint stays ambiguous through copies.
    var_class: FxHashMap<VarId, Option<ReceiverClass>>,
    interop: interop::Pending,
    lowered: FxHashSet<FnId>,
    lowering_depth: usize,
    limited_units: FxHashSet<usize>,
}

impl<'a> Lowerer<'a> {
    fn new(
        program: &'a mut trace_ir::Program,
        facts: &'a mut EcmaFacts,
        root: &Path,
        units: Vec<EcmaUnit>,
        opts: &EcmaOptions,
    ) -> Self {
        let count = units.len();
        let interop = interop::Pending::for_units(&units);
        Self {
            program,
            facts,
            root: root.to_path_buf(),
            units,
            opts: opts.clone(),
            resolved: None,
            path_fns: vec![FxHashMap::default(); count],
            module_inits: Vec::with_capacity(count),
            registered: vec![Vec::new(); count],
            decl_fns: vec![FxHashMap::default(); count],
            getters: FxHashSet::default(),
            setters: FxHashSet::default(),
            fn_params: FxHashMap::default(),
            externals: FxHashMap::default(),
            component_classes: vec![FxHashSet::default(); count],
            class_paths: vec![FxHashMap::default(); count],
            local_class_methods: vec![FxHashMap::default(); count],
            module_scopes: vec![FxHashMap::default(); count],
            namespace_cells: vec![FxHashMap::default(); count],
            static_fields: vec![FxHashMap::default(); count],
            scopes: Vec::new(),
            fn_scope: 0,
            current_unit: 0,
            current_fn: FnId(0),
            current_path: String::new(),
            current_class: None,
            static_this: false,
            this_var: None,
            var_class: FxHashMap::default(),
            interop,
            lowered: FxHashSet::default(),
            lowering_depth: 0,
            limited_units: FxHashSet::default(),
        }
    }

    fn register(&mut self) {
        for unit_index in 0..self.units.len() {
            self.register_module_init(unit_index);
            let functions = self.units[unit_index].decls.functions.clone();
            for decl in &functions {
                self.register_decl(unit_index, decl, None);
            }
            let classes = self.units[unit_index].decls.classes.clone();
            for class in &classes {
                self.register_class(unit_index, class);
            }
            self.register_metadata(unit_index);
        }
        for paths in &mut self.path_fns {
            for ids in paths.values_mut() {
                for is_static in [false, true] {
                    if ids.iter().any(|&id| {
                        let function = self.program.symbols.function(id);
                        function.is_defined && function.is_static_member == is_static
                    }) {
                        ids.retain(|&id| {
                            let function = self.program.symbols.function(id);
                            function.is_defined || function.is_static_member != is_static
                        });
                    }
                }
            }
        }
        self.resolved = Some(resolve::resolve_project(
            &self.units,
            &self.path_fns,
            &self.root,
            &self.opts,
        ));
    }

    fn register_class(&mut self, unit: usize, class: &ClassDecl) -> String {
        let path = if let Some(body) = class.namespace_body {
            let path = format!("{}@{}", class.path, class.start_byte);
            self.namespace_cells[unit].entry(body).or_default().insert(
                class.name.clone(),
                Binding::Symbol(SymbolRef {
                    module: unit,
                    path: path.clone(),
                    kind: EcmaSymbolKind::Class,
                }),
            );
            path
        } else {
            class.path.clone()
        };
        self.class_paths[unit].insert(class.start_byte, path.clone());
        if self.interop.track_writes && class.base.is_none() {
            self.interop.direct_classes.insert(SymbolRef {
                module: unit,
                path: path.clone(),
                kind: EcmaSymbolKind::Class,
            });
        }
        let module_key = &self.units[unit].module_key;
        self.facts.classes.push(EcmaClass {
            module: self.facts.module_by_key[module_key],
            symbol_key: internal_name(module_key, &path),
            name: class.name.clone(),
            qualified_name: class.path.clone(),
            base: class.base.clone(),
            implements: class.implements.clone(),
            is_component: class.is_component,
            span: to_span(self.units[unit].file, class.span),
        });
        if !class.is_component || self.opts.ui != UiMode::Skip {
            if class.is_component {
                self.component_classes[unit].insert(path.clone());
            }
            for method in &class.methods {
                self.register_decl(unit, method, Some(&path));
            }
        }
        path
    }

    fn register_metadata(&mut self, unit_index: usize) {
        let module_key = self.units[unit_index].module_key.clone();
        let file = self.units[unit_index].file;
        let module = self.facts.module_by_key[&module_key];
        let interfaces = self.units[unit_index].decls.interfaces.clone();
        for interface in interfaces {
            self.facts.interfaces.push(EcmaInterface {
                module,
                symbol_key: internal_name(&module_key, &interface.path),
                name: interface.name.clone(),
                qualified_name: interface.path.clone(),
                extends: interface.extends.clone(),
                span: to_span(file, interface.span),
            });
        }
        let enums = self.units[unit_index].decls.enums.clone();
        for enum_decl in enums {
            self.facts.enums.push(EcmaEnum {
                module,
                symbol_key: internal_name(&module_key, &enum_decl.path),
                name: enum_decl.name.clone(),
                qualified_name: enum_decl.path.clone(),
                span: to_span(file, enum_decl.span),
            });
        }
        let aliases = self.units[unit_index].decls.aliases.clone();
        for alias in aliases {
            self.facts.aliases.push(EcmaTypeAlias {
                module,
                symbol_key: internal_name(&module_key, &alias.path),
                name: alias.name.clone(),
                qualified_name: alias.path.clone(),
                span: to_span(file, alias.span),
            });
        }
    }

    fn register_module_init(&mut self, unit_index: usize) {
        let module_key = self.units[unit_index].module_key.clone();
        let file = self.units[unit_index].file;
        let name = internal_name(&module_key, "<module>");
        let span = Span::new(file, 1, 1);
        let id = self.program.symbols.alloc_fn_id();
        let fn_id = make_function(
            self.program,
            id,
            file,
            name,
            span,
            1,
            Vec::new(),
            Vec::new(),
            true,
            false,
            false,
        );
        self.module_inits.push(fn_id);
        self.facts.add_function(EcmaFunctionInfo {
            fn_id,
            module: self.facts.module_by_key[&module_key],
            symbol_key: internal_name(&module_key, "<module>"),
            name: "<module>".into(),
            qualified_name: "<module>".into(),
            kind: EcmaFunctionKind::ModuleInit,
            is_exported: false,
            is_native: false,
            is_async: false,
            is_generator: false,
            span,
        });
    }

    fn register_decl(&mut self, unit_index: usize, decl: &FnDecl, class_path: Option<&str>) {
        let module_key = self.units[unit_index].module_key.clone();
        let file = self.units[unit_index].file;
        let span = to_span(file, decl.span);
        let unknown = self.program.types.unknown();
        let fn_id = self.program.symbols.alloc_fn_id();
        let mut params = Vec::with_capacity(decl.params.len());
        let mut param_vars = Vec::with_capacity(decl.params.len());
        for (index, param) in decl.params.iter().enumerate() {
            let var_id = self.program.symbols.alloc_var_id();
            params.push(var_id);
            param_vars.push((param.name.clone(), var_id));
            self.program.symbols.add_variable(Variable {
                is_synthetic: false,
                id: var_id,
                name: param
                    .name
                    .clone()
                    .unwrap_or_else(|| format!("$param{index}")),
                type_id: unknown,
                storage: StorageClass::Param,
                fn_id: Some(fn_id),
                param_index: Some(index as u32),
                span: to_span(file, param.span),
                // Untyped ECMA parameters can hold function references.
                is_pointer: true,
                is_defined: true,
                is_weak: false,
                target: None,
                is_namespaced: false,
                qualified_name: None,
                c_linkage: false,
                is_static_member: false,
                temp: None,
            });
        }
        let declared_in_class = class_path.is_some();
        let path =
            class_path.map_or_else(|| decl.path.clone(), |class| scoped_path(class, &decl.name));
        let mut internal = internal_name(&module_key, &path);
        if decl.namespace_body.is_some() || self.path_fns[unit_index].contains_key(&path) {
            internal.push_str(&format!("@{}:{}", span.line, span.col));
        }
        let is_defined = decl.is_defined;
        let symbol_key = internal.clone();
        let registered_id = make_function(
            self.program,
            fn_id,
            file,
            internal,
            span,
            decl.span.end_line,
            params,
            Vec::new(),
            is_defined,
            declared_in_class,
            decl.is_static,
        );
        let fn_id = registered_id;
        // Adopt the surviving id if registration merged (it does not for the
        // unique names this frontend produces).
        for (_, var) in &param_vars {
            if let Some(variable) = self.program.symbols.variables.get_mut(var.0 as usize) {
                variable.fn_id = Some(fn_id);
            }
        }
        let this_var = if declared_in_class {
            Some(self.make_variable(fn_id, "this", span, StorageClass::Local, None, false, None))
        } else {
            None
        };
        if let Some(var) = this_var.filter(|_| self.interop.track_writes) {
            self.interop.method_receivers.insert(fn_id, var);
            let symbol = SymbolRef {
                module: unit_index,
                path: class_path.unwrap().to_owned(),
                kind: EcmaSymbolKind::Class,
            };
            let receiver = if decl.is_static {
                ReceiverClass::static_object(symbol)
            } else {
                ReceiverClass::instance(symbol)
            };
            self.interop.method_classes.insert(fn_id, receiver);
        }
        if decl.is_getter {
            self.getters.insert(fn_id);
        }
        if decl.is_setter {
            self.setters.insert(fn_id);
        }
        if let Some(body) = decl.namespace_body {
            let scope = self.namespace_cells[unit_index].entry(body).or_default();
            let slot = scope
                .entry(decl.name.clone())
                .or_insert(Binding::Direct(fn_id));
            if matches!(slot, Binding::Direct(old) if is_defined && !self.program.symbols.function(*old).is_defined)
            {
                *slot = Binding::Direct(fn_id);
            }
        } else {
            let ids = self.path_fns[unit_index].entry(path).or_default();
            if is_defined
                && ids
                    .first()
                    .is_some_and(|&first| !self.program.symbols.function(first).is_defined)
            {
                ids.insert(0, fn_id);
            } else {
                ids.push(fn_id);
            }
        }
        self.decl_fns[unit_index].insert(decl.start_byte, fn_id);
        self.fn_params.insert(fn_id, param_vars.clone());
        let module = self.facts.module_by_key[&module_key];
        self.facts.add_function(EcmaFunctionInfo {
            fn_id,
            module,
            symbol_key,
            name: decl.name.clone(),
            qualified_name: decl.path.clone(),
            kind: decl.kind,
            is_exported: decl.is_exported,
            is_native: decl.is_native,
            is_async: decl.is_async,
            is_generator: decl.is_generator,
            span,
        });
        self.registered[unit_index].push(RegisteredFn {
            fn_id,
            path: decl.path.clone(),
            start_byte: decl.start_byte,
            kind: decl.kind,
            class_name: class_path.map(str::to_owned),
            params: param_vars,
            this_var,
            is_defined,
        });
    }

    fn lower(&mut self) -> Result<(), String> {
        // Make every module's cells available before evaluating any import or
        // initializer, including when two modules import each other.
        for unit_index in 0..self.units.len() {
            self.prepare_module(unit_index);
        }
        self.prepare_module_receivers()?;
        for unit_index in 0..self.units.len() {
            let source = &self.units[unit_index];
            let tree = parse_ecma_source(source.language, &source.source, &source.path)?.tree;
            self.lower_module_init(unit_index, &tree);
        }
        // Module initialization can establish receiver facts used by a body in
        // another module. Keep the initialization pass ahead of body lowering.
        for unit_index in 0..self.units.len() {
            if self.registered[unit_index]
                .iter()
                .all(|f| !f.is_defined || self.lowered.contains(&f.fn_id))
            {
                continue;
            }
            let source = &self.units[unit_index];
            let tree = parse_ecma_source(source.language, &source.source, &source.path)?.tree;
            self.lower_registered(unit_index, &tree);
        }
        Ok(())
    }

    fn finish(&mut self) {
        let resolved = self.resolved.as_ref().expect("registered modules");
        for (unit, symbols) in self.units.iter().zip(&resolved.modules) {
            let module = self.facts.module_by_key[&unit.module_key];
            let file = unit.file;
            for (import, target) in unit.decls.imports.iter().zip(&symbols.import_modules) {
                self.facts.imports.push(EcmaImport {
                    module,
                    local_name: import.local_name.clone(),
                    specifier: import.specifier.clone(),
                    imported_name: import.imported_name.clone(),
                    kind: import.kind,
                    is_type_only: import.is_type_only,
                    resolved_module: target.map(|index| self.facts.modules[index].id),
                    span: to_span(file, import.span),
                });
            }
            for (name, export) in symbols.exports.iter().chain(&symbols.type_exports) {
                let symbol = &export.symbol;
                let target_key = &self.units[symbol.module].module_key;
                let path = if symbol.path.is_empty() {
                    "<module>"
                } else {
                    &symbol.path
                };
                let function = symbols_for_function(resolved, symbol)
                    .and_then(|id| self.facts.functions.get_mut(&id));
                let symbol_key = function
                    .map(|info| {
                        info.is_exported |= !export.is_type_only;
                        info.symbol_key.clone()
                    })
                    .unwrap_or_else(|| internal_name(target_key, path));
                self.facts.exports.push(EcmaExport {
                    module,
                    exported_name: name.clone(),
                    symbol_key,
                    kind: symbol.kind,
                    is_default: name == "default",
                    is_type_only: export.is_type_only,
                    span: to_span(file, export.span),
                });
            }
            for (name, span) in &symbols.ambiguous_exports {
                self.program.diagnostics.push(trace_ir::Diagnostic {
                    severity: DiagnosticSeverity::Warning,
                    file: Some(file),
                    line: span.line,
                    message: format!("ambiguous star export {name:?}"),
                    stage: "ecma".into(),
                });
            }
        }
        for unit in &self.units {
            let file = unit.file;
            let (errors, line) = unit.parse_errors;
            if errors > 0 {
                self.program.diagnostics.push(trace_ir::Diagnostic {
                    severity: DiagnosticSeverity::Warning,
                    file: Some(file),
                    line,
                    message: format!("ECMA parser recovered from {errors} syntax error(s)"),
                    stage: "ecma".into(),
                });
            }
        }
    }

    fn prepare_module(&mut self, unit_index: usize) {
        let unit = &self.units[unit_index];
        let file = unit.file;
        let mut scope = self.initial_scope(unit_index);
        let variables = unit.decls.variables.clone();
        let mut namespace_cells = std::mem::take(&mut self.namespace_cells[unit_index]);
        for declaration in variables {
            let (bindings, key) = if let Some(body) = declaration.namespace_body {
                let (_, name) = declaration
                    .path
                    .rsplit_once('.')
                    .expect("namespace variable");
                (namespace_cells.entry(body).or_default(), name)
            } else {
                (&mut scope, declaration.path.as_str())
            };
            if bindings.get(key).and_then(Binding::variable).is_some() {
                continue;
            }
            let var = self.make_variable(
                self.module_inits[unit_index],
                &declaration.path,
                to_span(file, declaration.span),
                StorageClass::Local,
                None,
                false,
                None,
            );
            bindings.insert(key.to_owned(), Binding::Value(var));
        }

        if crate::discover::language_of(&self.units[unit_index].path)
            == Some(trace_ir::Language::JavaScript)
        {
            let declarations = self.units[unit_index].decls.functions.clone();
            for decl in declarations.into_iter().filter(|decl| {
                decl.kind == EcmaFunctionKind::Function && decl.namespace_body.is_none()
            }) {
                let Some(ids) = self.path_fns[unit_index].get(&decl.path).cloned() else {
                    continue;
                };
                let var = self.make_variable(
                    self.module_inits[unit_index],
                    &decl.path,
                    to_span(file, decl.span),
                    StorageClass::Local,
                    None,
                    false,
                    None,
                );
                for id in ids {
                    self.emit_addr_of_fn(var, id);
                }
                scope.insert(decl.path, Binding::Value(var));
            }
        }
        self.module_scopes[unit_index] = scope;
        self.namespace_cells[unit_index] = namespace_cells;

        let classes = self.units[unit_index].decls.classes.clone();
        for class in classes {
            let path = self.class_paths[unit_index][&class.start_byte].clone();
            self.prepare_class_fields(unit_index, self.module_inits[unit_index], &class, &path);
        }
    }

    fn prepare_class_fields(&mut self, unit: usize, owner: FnId, class: &ClassDecl, path: &str) {
        if class.is_component && self.opts.ui == UiMode::Skip {
            return;
        }
        for (name, span) in &class.static_fields {
            let path = scoped_path(path, name);
            let var = self.make_variable(
                owner,
                &path,
                to_span(self.units[unit].file, *span),
                StorageClass::Local,
                None,
                false,
                None,
            );
            self.static_fields[unit].insert(path, var);
        }
    }

    fn prepare_module_receivers(&mut self) -> Result<(), String> {
        let mut aliases = FxHashMap::<_, Vec<_>>::default();
        let mut objects = Vec::new();
        let mut classes = Vec::new();
        let mut pending = Vec::new();
        for (index, (unit, scope)) in self.units.iter().zip(&self.module_scopes).enumerate() {
            let mut expressions = Vec::new();
            for declaration in &unit.decls.variables {
                let Some(var) = scope.get(&declaration.path).and_then(Binding::variable) else {
                    continue;
                };
                match &declaration.receiver {
                    Some(ReceiverHint::Alias(name)) if !declaration.path.contains('.') => {
                        let src = match scope.get(name) {
                            Some(Binding::Symbol(symbol)) => {
                                if let Some(object) = self.symbol_object(symbol) {
                                    objects.push((var, object));
                                }
                                self.symbol_value(symbol)
                            }
                            binding => binding.and_then(Binding::variable),
                        };
                        if let Some(src) = src {
                            aliases.entry(src).or_default().push(var);
                        }
                    }
                    Some(ReceiverHint::ClassExpression(byte)) => expressions.push((var, *byte)),
                    _ => {}
                }
            }
            if !expressions.is_empty() {
                classes.push((index, expressions));
            }
        }

        // Class identities are available to importing modules and `new` hints
        // before any initializer or method body is evaluated.
        for (var, object) in objects {
            if self.merge_receiver(var, Some(ReceiverClass::static_object(object))) {
                pending.push(var);
            }
        }
        self.current_path = "<module>".into();
        for (unit, expressions) in classes {
            let source = &self.units[unit];
            let tree = parse_ecma_source(source.language, &source.source, &source.path)?.tree;
            self.current_unit = unit;
            self.current_fn = self.module_inits[unit];
            for (var, byte) in expressions {
                let Some(node) = tree
                    .root_node()
                    .named_descendant_for_byte_range(byte, byte + 1)
                else {
                    continue;
                };
                let Some(class) = std::iter::successors(Some(node), |node| node.parent())
                    .find(|node| node.start_byte() == byte && node.kind() == "class")
                else {
                    continue;
                };
                if let Some(symbol) = self.prepare_local_class(class) {
                    self.merge_receiver(var, Some(ReceiverClass::static_object(symbol)));
                    pending.push(var);
                }
            }
        }
        self.propagate_receiver_aliases(&mut pending, &aliases);

        let mut instances = Vec::new();
        for (unit, module) in self.units.iter().enumerate() {
            self.current_unit = unit;
            self.scopes = vec![self.module_scopes[unit].clone()];
            for declaration in &module.decls.variables {
                let class = match &declaration.receiver {
                    Some(ReceiverHint::Annotation(name)) => self.class_symbol_by_text(name, true),
                    Some(ReceiverHint::Constructor(name)) => self.class_symbol_by_text(name, false),
                    _ => None,
                };
                let var = self.scopes[0]
                    .get(&declaration.path)
                    .and_then(Binding::variable);
                if let (Some(var), Some(class)) = (var, class) {
                    instances.push((var, class));
                }
            }
        }
        self.scopes.clear();
        for (var, class) in instances {
            if self.merge_receiver(var, Some(ReceiverClass::instance(class))) {
                pending.push(var);
            }
        }
        self.propagate_receiver_aliases(&mut pending, &aliases);
        Ok(())
    }

    fn propagate_receiver_aliases(
        &mut self,
        pending: &mut Vec<VarId>,
        aliases: &FxHashMap<VarId, Vec<VarId>>,
    ) {
        while let Some(src) = pending.pop() {
            if let Some(copies) = aliases.get(&src) {
                let class = self.var_class[&src].clone();
                for &dst in copies {
                    if self.merge_receiver(dst, class.clone()) {
                        pending.push(dst);
                    }
                }
            }
        }
    }

    fn lower_module_init(&mut self, unit_index: usize, tree: &tree_sitter::Tree) {
        self.scopes = vec![self.module_scopes[unit_index].clone()];
        self.fn_scope = 0;
        self.current_unit = unit_index;
        self.current_fn = self.module_inits[unit_index];
        self.current_path = "<module>".into();
        self.current_class = None;
        self.this_var = None;
        let root = tree.root_node();
        self.hoist_vars(root);
        self.prepare_block(root, true);
        for child in root.named_children(&mut root.walk()) {
            self.top_level(child, "");
        }
        // Namespace bindings were allocated up front. Preserve the additional
        // function-scoped variables hoisted from the module body.
        self.module_scopes[unit_index] = self.scopes.pop().expect("module scope");
    }

    fn top_level(&mut self, node: Node<'_>, namespace: &str) {
        let node = collect::wrapped_namespace(node).unwrap_or(node);
        match node.kind() {
            "export_statement" => {
                if let Some(declaration) = node.child_by_field_name("declaration") {
                    self.top_level(declaration, namespace);
                } else if let Some(value) = node.child_by_field_name("value") {
                    if !is_declaration_or_closure(value.kind()) {
                        let dst = self.scopes[0].get("default").and_then(Binding::variable);
                        if let (Some(dst), Some(function)) =
                            (dst, self.default_callable(value, node))
                        {
                            self.emit_addr_of_fn(dst, function);
                        } else if let (Some(dst), Some(src)) = (dst, self.expr(value)) {
                            self.copy_value(dst, src);
                        }
                    } else if !is_closure(value.kind()) {
                        self.top_level(value, namespace);
                    }
                }
            }
            "internal_module" => {
                if let (Some(name), Some(body)) = (
                    node.child_by_field_name("name"),
                    node.child_by_field_name("body"),
                ) {
                    let path = scoped_path(namespace, &self.text(name));
                    let scope =
                        self.namespace_scope(self.current_unit, &path, Some(node.start_byte()));
                    self.scopes.push(scope);
                    let saved = std::mem::replace(&mut self.fn_scope, self.scopes.len() - 1);
                    self.hoist_vars(body);
                    for child in body.named_children(&mut body.walk()) {
                        self.top_level(child, &path);
                    }
                    self.fn_scope = saved;
                    self.scopes.pop();
                }
            }
            "class_declaration" | "class" | "abstract_class_declaration" | "struct_declaration" => {
                if let Some(path) = self.class_paths[self.current_unit]
                    .get(&node.start_byte())
                    .cloned()
                {
                    self.class_initializers(node, &path);
                }
            }
            "import_statement"
            | "function_declaration"
            | "generator_function_declaration"
            | "function_signature"
            | "interface_declaration"
            | "enum_declaration"
            | "type_alias_declaration"
            | "ambient_declaration" => {}
            _ => self.statement(node),
        }
    }

    /// Snapshot an identifier initialized from a known callable in a module
    /// prefix made of declarations with no side effects. Other expressions
    /// use the ordinary may-flow into the separate default cell.
    fn default_callable(&self, value: Node<'_>, export: Node<'_>) -> Option<FnId> {
        if value.kind() != "identifier" {
            return None;
        }
        let module = export.parent().filter(|node| node.kind() == "program")?;
        let declarations = &self.decl_fns[self.current_unit];
        fn unwrap_export(node: Node<'_>) -> Node<'_> {
            if node.kind() == "export_statement" {
                node.child_by_field_name("declaration").unwrap_or(node)
            } else {
                node
            }
        }
        let mut known = FxHashMap::default();
        for node in module.named_children(&mut module.walk()).map(unwrap_export) {
            if matches!(
                node.kind(),
                "function_declaration" | "generator_function_declaration"
            ) {
                if let (Some(name), Some(&function)) = (
                    node.child_by_field_name("name"),
                    declarations.get(&node.start_byte()),
                ) {
                    known.insert(self.text(name), function);
                }
            }
        }
        for node in module
            .named_children(&mut module.walk())
            .take_while(|node| *node != export)
            .filter(|node| !node.is_extra())
            .map(unwrap_export)
        {
            match node.kind() {
                "function_declaration"
                | "generator_function_declaration"
                | "function_signature"
                | "type_alias_declaration"
                | "interface_declaration" => {}
                "lexical_declaration" | "variable_declaration" => {
                    for binding in node
                        .named_children(&mut node.walk())
                        .filter(|node| !node.is_extra())
                    {
                        let name = binding
                            .child_by_field_name("name")
                            .filter(|name| name.kind() == "identifier")?;
                        let function = match binding.child_by_field_name("value") {
                            Some(value) => match value.kind() {
                                "identifier" => known.get(&self.text(value)).copied(),
                                kind if is_closure(kind) => {
                                    declarations.get(&value.start_byte()).copied()
                                }
                                "number" | "string" | "true" | "false" | "null" => None,
                                _ => return None,
                            },
                            None => None,
                        };
                        let name = self.text(name);
                        if let Some(function) = function {
                            known.insert(name, function);
                        } else {
                            known.remove(&name);
                        }
                    }
                }
                _ => return None,
            }
        }
        known.get(&self.text(value)).copied()
    }

    fn class_initializers(&mut self, class: Node<'_>, path: &str) {
        if class.kind() == "struct_declaration" && self.opts.ui == UiMode::Skip {
            return;
        }
        let Some(body) = class.child_by_field_name("body") else {
            return;
        };
        if let Some(heritage) = class
            .named_children(&mut class.walk())
            .find(|node| node.kind() == "class_heritage")
        {
            for value in heritage
                .named_children(&mut heritage.walk())
                .filter(|node| node.kind() == "extends_clause")
                .filter_map(|node| node.child_by_field_name("value"))
            {
                if let Some(base) = self.expr(value).filter(|_| self.interop.track_writes) {
                    self.interop.base_values.push(base);
                }
            }
        }
        for member in body.named_children(&mut body.walk()) {
            if let Some(key) = member
                .child_by_field_name("name")
                .filter(|name| name.kind() == "computed_property_name")
            {
                self.expr(key);
            }
        }
        let previous_class = self.current_class.replace(path.to_owned());
        let previous_static = std::mem::replace(&mut self.static_this, true);
        let previous_this = self.this_var;
        if self.interop.track_writes {
            self.this_var = None;
        }
        let mut cursor = body.walk();
        let static_members = body.named_children(&mut cursor);
        for member in static_members.filter(|member| {
            member.kind() == "class_static_block"
                || (member.kind() == "public_field_definition"
                    && member
                        .children(&mut member.walk())
                        .any(|child| child.kind() == "static"))
        }) {
            if self.interop.track_writes && self.this_var.is_none() {
                self.this_var = Some(self.symbol_object_value(
                    SymbolRef {
                        module: self.current_unit,
                        path: path.to_owned(),
                        kind: EcmaSymbolKind::Class,
                    },
                    body,
                ));
            }
            match member.kind() {
                "public_field_definition" => {
                    if let Some(value) = member
                        .child_by_field_name("value")
                        .filter(|value| !is_closure(value.kind()))
                    {
                        if let Some(src) = self.expr(value) {
                            let path = member.child_by_field_name("name").map(|name| {
                                scoped_path(
                                    self.current_class.as_deref().expect("class scope"),
                                    &collect::name_text(
                                        name,
                                        &self.units[self.current_unit].source,
                                    ),
                                )
                            });
                            if let Some(&dst) = path
                                .as_ref()
                                .and_then(|path| self.static_fields[self.current_unit].get(path))
                            {
                                self.program.flow.push(FlowConstraint::Copy { dst, src });
                            }
                        }
                    }
                }
                "class_static_block" => {
                    if let Some(block) = member.child_by_field_name("body") {
                        self.scopes.push(FxHashMap::default());
                        let previous_scope =
                            std::mem::replace(&mut self.fn_scope, self.scopes.len() - 1);
                        self.lower_body(block);
                        self.fn_scope = previous_scope;
                        self.scopes.pop();
                    }
                }
                _ => {}
            }
        }
        if class.kind() == "struct_declaration" {
            // Components are constructed by ArkUI. Index their initializers
            // even when there is no explicit constructor body to visit.
            self.static_this = false;
            self.this_var = None;
            for member in body.named_children(&mut body.walk()) {
                if member.kind() == "public_field_definition"
                    && !member
                        .children(&mut member.walk())
                        .any(|child| child.kind() == "static")
                {
                    if let Some(value) = member
                        .child_by_field_name("value")
                        .filter(|value| !is_closure(value.kind()))
                    {
                        self.expr(value);
                    }
                }
            }
        }
        self.static_this = previous_static;
        self.current_class = previous_class;
        self.this_var = previous_this;
    }

    fn lower_registered(&mut self, unit_index: usize, tree: &tree_sitter::Tree) {
        let registered = self.registered[unit_index].clone();
        let module_scope = self.module_scopes[unit_index].clone();
        let root = tree.root_node();
        self.current_unit = unit_index;
        for function in registered {
            if !function.is_defined || self.lowered.contains(&function.fn_id) {
                continue;
            }
            let Some((declaration, body)) = find_callable(root, function.start_byte) else {
                continue;
            };
            let owner = function.class_name.as_deref().unwrap_or(&function.path);
            self.scopes = vec![module_scope.clone()];
            let mut namespace = owner;
            let mut enclosing = Vec::new();
            while let Some((parent, _)) = namespace.rsplit_once('.') {
                enclosing.push(parent);
                namespace = parent;
            }
            let mut bodies = collect::enclosing_namespaces(declaration).collect::<Vec<_>>();
            let mut body_path = String::new();
            for namespace in enclosing.into_iter().rev() {
                let body = bodies.last().and_then(|node| {
                    let name = node.child_by_field_name("name")?;
                    let path = scoped_path(&body_path, &self.text_in(unit_index, name));
                    (path == namespace).then_some(node.start_byte())
                });
                if body.is_some() {
                    bodies.pop();
                    body_path = namespace.to_owned();
                }
                self.scopes
                    .push(self.namespace_scope(unit_index, namespace, body));
            }
            self.lower_registered_function(&function, declaration, body);
            self.scopes.clear();
        }
    }

    fn lower_registered_function(
        &mut self,
        function: &RegisteredFn,
        declaration: Node<'_>,
        body: Node<'_>,
    ) {
        let scopes = self.scopes.len();
        if let Some(name) = function_expression_name(declaration) {
            self.scopes.push(FxHashMap::from_iter([(
                self.text(name),
                Binding::Direct(function.fn_id),
            )]));
        }
        self.scopes.push(
            function
                .params
                .iter()
                .filter_map(|(name, var)| Some((name.clone()?, Binding::Value(*var))))
                .collect(),
        );
        let previous_scope = std::mem::replace(&mut self.fn_scope, self.scopes.len() - 1);
        let previous_fn = std::mem::replace(&mut self.current_fn, function.fn_id);
        let previous_path = std::mem::replace(&mut self.current_path, function.path.clone());
        let previous_class =
            std::mem::replace(&mut self.current_class, function.class_name.clone());
        let is_static = self
            .program
            .symbols
            .function(function.fn_id)
            .is_static_member;
        let previous_static = std::mem::replace(&mut self.static_this, is_static);
        let previous_this = std::mem::replace(&mut self.this_var, function.this_var);
        for ((param, name), (_, var)) in collect::parameter_nodes(declaration)
            .into_iter()
            .zip(&function.params)
        {
            if name.is_none() {
                self.declare_pattern(collect::parameter_pattern(param), self.fn_scope);
            }
            self.record_rest_parameter(param, *var);
            if let Some(class) = param
                .child_by_field_name("type")
                .and_then(|ty| self.type_symbol(ty))
            {
                self.merge_receiver(*var, Some(ReceiverClass::instance(class)));
            }
        }
        self.parameter_initializers(declaration);
        self.lowered.insert(function.fn_id);
        let ui_build = function.kind == EcmaFunctionKind::Method
            && self
                .current_class
                .as_ref()
                .is_some_and(|class| self.component_classes[self.current_unit].contains(class))
            && function.path.ends_with(".build");
        if ui_build {
            self.lower_ui_body(body);
        } else {
            self.lower_body(body);
        }
        self.scopes.truncate(scopes);
        self.fn_scope = previous_scope;
        self.current_fn = previous_fn;
        self.current_path = previous_path;
        self.current_class = previous_class;
        self.static_this = previous_static;
        self.this_var = previous_this;
    }

    fn namespace_scope(
        &self,
        unit: usize,
        path: &str,
        body: Option<usize>,
    ) -> FxHashMap<String, Binding> {
        let mut scope = namespace_bindings(&self.module_scopes[unit], path);
        if let Some(private) = body.and_then(|body| self.namespace_cells[unit].get(&body)) {
            scope.extend(private.clone());
        }
        scope
    }

    fn initial_scope(&self, unit_index: usize) -> FxHashMap<String, Binding> {
        let decls = &self.units[unit_index].decls;
        let mut scope = FxHashMap::default();
        for (path, kind) in decls
            .functions
            .iter()
            .filter(|decl| decl.namespace_body.is_none())
            .map(|decl| (&decl.path, EcmaSymbolKind::Function))
            .chain(
                decls
                    .classes
                    .iter()
                    .filter(|decl| decl.namespace_body.is_none())
                    .map(|decl| (&decl.path, EcmaSymbolKind::Class)),
            )
            .chain(
                decls
                    .namespaces
                    .iter()
                    .map(|path| (path, EcmaSymbolKind::Namespace)),
            )
        {
            scope.insert(
                path.clone(),
                Binding::Symbol(SymbolRef {
                    module: unit_index,
                    path: path.clone(),
                    kind,
                }),
            );
        }
        let resolved = self.resolved.as_ref().expect("registered modules");
        for (name, target) in &resolved.imports[unit_index] {
            let binding = match target {
                ImportTarget::Symbol(symbol) => Binding::Symbol(symbol.clone()),
                ImportTarget::External(import) => Binding::ExternalImport(import.clone()),
            };
            scope.insert(name.clone(), binding);
        }
        scope
    }

    // ---- statements ----------------------------------------------------

    fn lower_body(&mut self, body: Node<'_>) {
        if body.kind() == "statement_block" {
            if self.interop.active(self.current_unit) && !interop::always_exits(body) {
                self.interop.unknown_returns.insert(self.current_fn);
            }
            self.hoist_vars(body);
            self.statement(body);
        } else {
            self.return_value(body);
        }
    }

    fn return_value(&mut self, expression: Node<'_>) {
        if self.interop.track_writes
            && self
                .facts
                .function(self.current_fn)
                .is_some_and(|f| f.kind == EcmaFunctionKind::Constructor)
        {
            self.interop.constructor_returns.insert(self.current_fn);
        }
        if let Some(src) = self.expr(expression) {
            self.program
                .fn_returns
                .entry(self.current_fn)
                .or_default()
                .push(ReturnFlow::Copy { src });
        } else if self.interop.active(self.current_unit) {
            self.interop.unknown_returns.insert(self.current_fn);
        }
    }

    fn statement(&mut self, node: Node<'_>) {
        if self.enter_lowering(node) {
            self.lower_statement(node);
            self.lowering_depth -= 1;
        }
    }

    fn enter_lowering(&mut self, node: Node<'_>) -> bool {
        if self.lowering_depth < MAX_LOWERING_DEPTH {
            self.lowering_depth += 1;
            return true;
        }
        if self.limited_units.insert(self.current_unit) {
            let span = self.span(node);
            self.program.diagnostics.push(trace_ir::Diagnostic {
                severity: DiagnosticSeverity::Warning,
                file: Some(span.file),
                line: span.line,
                message: "ECMA lowering depth limit reached; nested code omitted".into(),
                stage: "ecma".into(),
            });
        }
        false
    }

    fn lower_statement(&mut self, node: Node<'_>) {
        match node.kind() {
            "for_in_statement" => self.for_in(node),
            "statement_block" | "for_statement" | "switch_body" => {
                self.scopes.push(FxHashMap::default());
                self.prepare_block(node, false);
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    self.statement(child);
                }
                self.scopes.pop();
            }
            "lexical_declaration" | "variable_declaration" => self.variable_declaration(node),
            "return_statement" => {
                if let Some(expression) = first_expression(node) {
                    self.return_value(expression);
                } else if self.interop.active(self.current_unit) {
                    self.interop.unknown_returns.insert(self.current_fn);
                }
            }
            "if_statement" | "else_clause" => self.if_statement(node),
            "try_statement" | "finally_clause" | "while_statement" | "do_statement"
            | "switch_statement" | "switch_case" | "switch_default" | "labeled_statement" => {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    self.statement(child);
                }
            }
            "catch_clause" => self.catch_clause(node),
            "function_declaration" | "generator_function_declaration" => self.nested_function(node),
            _ => {
                self.expr(node);
            }
        }
    }

    fn if_statement(&mut self, node: Node<'_>) {
        // An else-if chain is nested syntax without a new lexical scope.
        let mut cursor = node.walk();
        loop {
            let branch = cursor.node();
            if matches!(branch.kind(), "if_statement" | "else_clause") {
                if cursor.goto_first_child() {
                    continue;
                }
            } else if branch.is_named() {
                self.statement(branch);
            }
            if branch == node {
                return;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() || cursor.node() == node {
                    return;
                }
            }
        }
    }

    fn for_in(&mut self, node: Node<'_>) {
        self.scopes.push(FxHashMap::default());
        let left = node.child_by_field_name("left");
        let kind = node.child_by_field_name("kind");
        let pattern = self.interop.track_writes
            && left.is_some_and(|left| matches!(left.kind(), "array_pattern" | "object_pattern"));
        if let Some(left) = left.filter(|_| kind.is_none() && !pattern) {
            self.record_local_write(left, None);
        }
        let mut destination = None;
        if let Some(left) = left.filter(|left| left.kind() == "identifier") {
            destination = match kind.map(|kind| kind.kind()) {
                Some("let" | "const") => Some(self.declare_in_scope(left, self.scopes.len() - 1)),
                Some("var") => {
                    let var = self.declare_in_scope(left, self.fn_scope);
                    if self.interop.track_writes
                        && self.program.symbols.variable(var).span != self.span(left)
                    {
                        self.interop.written.insert(var);
                    }
                    Some(var)
                }
                _ => self
                    .lookup(&self.text(left))
                    .and_then(|binding| binding.variable()),
            };
        } else if let Some(left) = left {
            if let Some(kind) = kind {
                let scope = if kind.kind() == "var" {
                    self.fn_scope
                } else {
                    self.scopes.len() - 1
                };
                self.declare_pattern(left, scope);
                self.record_pattern_write(left, scope);
            }
            if !pattern {
                self.expr(left);
            }
        }
        if let Some(right) = node.child_by_field_name("right") {
            if let Some(dst) = destination.filter(|_| {
                right.kind() == "array"
                    && node
                        .child_by_field_name("operator")
                        .is_some_and(|op| op.kind() == "of")
            }) {
                for element in right
                    .named_children(&mut right.walk())
                    .filter(|child| !child.is_extra())
                {
                    if let Some(src) = self.expr(element) {
                        self.program.flow.push(FlowConstraint::Copy { dst, src });
                    } else if self.interop.track_writes {
                        self.interop.unknown_values.insert(dst);
                    }
                }
            } else {
                self.expr(right);
            }
        }
        if let Some(left) = left.filter(|_| pattern) {
            self.pattern_initializers(left, kind.is_none());
        }
        if let Some(body) = node.child_by_field_name("body") {
            self.statement(body);
        }
        self.scopes.pop();
    }

    fn prepare_block(&mut self, block: Node<'_>, module: bool) {
        let scope = self.scopes.len() - 1;
        for node in block.named_children(&mut block.walk()) {
            let node = node
                .child_by_field_name("declaration")
                .filter(|_| node.kind() == "export_statement")
                .unwrap_or(node);
            match node.kind() {
                "lexical_declaration" => self.declare_variables(node, scope),
                "switch_case" | "switch_default" => self.prepare_block(node, module),
                "function_declaration" | "generator_function_declaration" if !module => {
                    if let Some(name) = node.child_by_field_name("name") {
                        self.declare_in_scope(name, scope);
                    }
                }
                "class_declaration" | "abstract_class_declaration" | "struct_declaration"
                    if !module =>
                {
                    if let Some(class) = self.prepare_local_class(node) {
                        self.bind_class_name(node, &class);
                    }
                }
                _ => {}
            }
        }
    }

    fn hoist_vars(&mut self, block: Node<'_>) {
        let mut pending = vec![block];
        while let Some(node) = pending.pop() {
            if node.kind() == "for_in_statement"
                && node
                    .child_by_field_name("kind")
                    .is_some_and(|kind| kind.kind() == "var")
            {
                if let Some(left) = node.child_by_field_name("left") {
                    self.declare_pattern(left, self.fn_scope);
                }
            }
            if node.kind() == "variable_declaration" {
                self.declare_variables(node, self.fn_scope);
            } else if !is_declaration_or_closure(node.kind()) && node.kind() != "internal_module" {
                let mut cursor = node.walk();
                let children: Vec<_> = node.named_children(&mut cursor).collect();
                pending.extend(children.into_iter().rev());
            }
        }
    }

    fn declare_variables(&mut self, declaration: Node<'_>, scope: usize) {
        for declarator in declaration.named_children(&mut declaration.walk()) {
            if let Some(name) = declarator.child_by_field_name("name") {
                self.declare_pattern(name, scope);
            }
        }
    }

    fn declare_in_scope(&mut self, name: Node<'_>, scope: usize) -> VarId {
        let text = self.text(name);
        if let Some(var) = self.scopes[scope]
            .get(&text)
            .and_then(|binding| binding.variable())
        {
            return var;
        }
        let var = self.make_variable(
            self.current_fn,
            &text,
            self.span(name),
            StorageClass::Local,
            None,
            false,
            None,
        );
        self.scopes[scope].insert(text, Binding::Value(var));
        var
    }

    fn catch_clause(&mut self, node: Node<'_>) {
        self.scopes.push(FxHashMap::default());
        if let Some(parameter) = node.child_by_field_name("parameter") {
            self.declare_pattern(parameter, self.scopes.len() - 1);
            if self.interop.track_writes {
                self.pattern_initializers(parameter, false);
            }
        }
        if let Some(body) = node.child_by_field_name("body") {
            self.statement(body);
        }
        self.scopes.pop();
    }

    fn variable_declaration(&mut self, node: Node<'_>) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if child.kind() != "variable_declarator" {
                continue;
            }
            let Some(name_node) = child.child_by_field_name("name") else {
                continue;
            };
            let scope = if node.kind() == "variable_declaration" {
                self.fn_scope
            } else {
                self.scopes.len() - 1
            };
            if name_node.kind() != "identifier" {
                self.declare_pattern(name_node, scope);
                if let Some(value) = child.child_by_field_name("value") {
                    self.expr(value);
                    if self.interop.track_writes {
                        self.pattern_initializers(name_node, false);
                    }
                    self.record_pattern_write(name_node, scope);
                }
                continue;
            }
            let var = self.declare_in_scope(name_node, scope);
            let class = child
                .child_by_field_name("type")
                .and_then(|node| self.type_symbol(node));
            let value = child.child_by_field_name("value");
            if let Some(value) = value {
                if let Some(src) = self.expr(value) {
                    self.copy_value(var, src);
                } else if self.interop.track_writes {
                    self.interop.unknown_values.insert(var);
                }
            }
            if let Some(symbol) = class {
                self.merge_receiver(var, Some(ReceiverClass::instance(symbol)));
            }
        }
    }

    fn nested_function(&mut self, node: Node<'_>) {
        if let Some(name) = node.child_by_field_name("name") {
            let dst = self.declare_in_scope(name, self.scopes.len() - 1);
            if let Some((_, src)) = self.closure(node) {
                self.copy_value(dst, src);
            }
        }
    }

    fn prepare_local_class(&mut self, node: Node<'_>) -> Option<SymbolRef> {
        if node.kind() == "struct_declaration" && self.opts.ui == UiMode::Skip {
            return None;
        }
        let unit = self.current_unit;
        let byte = node.start_byte();
        let path = if let Some(path) = self.class_paths[unit].get(&byte) {
            path.clone()
        } else {
            let prefix = format!("{}$class@{byte}.", self.current_path);
            let class = collect::local_class(
                node,
                &prefix,
                &self.units[unit].source,
                &self.units[unit].line_starts,
            );
            let start = self.registered[unit].len();
            let path = self.register_class(unit, &class);
            self.local_class_methods[unit].insert(byte, start..self.registered[unit].len());
            self.prepare_class_fields(unit, self.current_fn, &class, &path);
            path
        };
        Some(SymbolRef {
            module: unit,
            path,
            kind: EcmaSymbolKind::Class,
        })
    }

    fn bind_class_name(&mut self, node: Node<'_>, class: &SymbolRef) {
        if let Some(name) = node.child_by_field_name("name") {
            let name = self.text(name);
            self.scopes
                .last_mut()
                .expect("class scope")
                .insert(name, Binding::Symbol(class.clone()));
        }
    }

    fn lower_local_class(&mut self, node: Node<'_>) -> Option<VarId> {
        let class = self.prepare_local_class(node)?;
        let expression = node.kind() == "class";
        if expression {
            self.scopes.push(FxHashMap::default());
        }
        self.bind_class_name(node, &class);
        self.class_initializers(node, &class.path);
        let unit = class.module;
        let methods = self.local_class_methods[unit]
            .get(&node.start_byte())
            .cloned()
            .unwrap_or_default();
        let methods = self.registered[unit][methods].to_vec();
        for method in methods.into_iter().filter(|method| method.is_defined) {
            if let Some((decl, body)) = find_callable(node, method.start_byte) {
                if !self.lowered.contains(&method.fn_id) {
                    self.lower_registered_function(&method, decl, body);
                }
            }
        }
        if expression {
            self.scopes.pop();
            if self.interop.track_writes {
                return Some(self.symbol_object_value(class, node));
            }
            let value = self.temp(node, TempKind::Ret);
            self.merge_receiver(value, Some(ReceiverClass::static_object(class)));
            return Some(value);
        }
        None
    }

    // ---- expressions ---------------------------------------------------

    // All parameter names shadow outer bindings while defaults run.
    fn parameter_initializers(&mut self, function: Node<'_>) {
        if !self.interop.track_writes {
            return;
        }
        if let Some(list) = function.child_by_field_name("parameters") {
            for param in list.named_children(&mut list.walk()) {
                let pattern = collect::parameter_pattern(param);
                if let Some(value) = param.child_by_field_name("value") {
                    self.default_initializer(pattern, value);
                }
                self.pattern_initializers(pattern, false);
            }
        }
    }

    fn pattern_initializers(&mut self, pattern: Node<'_>, assign: bool) {
        match pattern.kind() {
            "object_pattern" | "array_pattern" | "pair_pattern" | "rest_pattern" => {
                for child in pattern.named_children(&mut pattern.walk()) {
                    self.pattern_initializers(child, assign);
                }
            }
            "assignment_pattern" | "object_assignment_pattern" => {
                if let Some(left) = pattern.child_by_field_name("left") {
                    if let Some(value) = pattern.child_by_field_name("right") {
                        self.default_initializer(left, value);
                    }
                    self.pattern_initializers(left, assign);
                }
            }
            "computed_property_name" => {
                self.expr(pattern);
            }
            "member_expression" | "subscript_expression" if assign => {
                let receiver = self.member_assignment_receiver(pattern);
                self.record_local_write(pattern, receiver);
            }
            "identifier" | "shorthand_property_identifier_pattern" if assign => {
                self.record_local_write(pattern, None);
            }
            _ => {}
        }
    }

    fn default_initializer(&mut self, pattern: Node<'_>, value: Node<'_>) {
        let src = self.expr(value);
        if matches!(
            pattern.kind(),
            "identifier" | "shorthand_property_identifier_pattern"
        ) {
            if let (Some(src), Some(Binding::Value(dst))) = (src, self.lookup(&self.text(pattern)))
            {
                self.interop.default_aliases.push((dst, src));
            }
        }
    }

    fn expr(&mut self, node: Node<'_>) -> Option<VarId> {
        if !self.enter_lowering(node) {
            return None;
        }
        let result = self.lower_expr(node);
        self.lowering_depth -= 1;
        result
    }

    fn lower_expr(&mut self, node: Node<'_>) -> Option<VarId> {
        match node.kind() {
            "class_declaration" | "class" | "abstract_class_declaration" | "struct_declaration" => {
                self.lower_local_class(node)
            }
            "function_declaration"
            | "generator_function_declaration"
            | "function_signature"
            | "method_definition"
            | "method_signature"
            | "abstract_method_signature"
            | "public_field_definition"
            | "class_static_block"
            | "internal_module"
            | "interface_declaration"
            | "enum_declaration"
            | "type_alias_declaration"
            | "ambient_declaration"
            | "import_statement"
            | "export_statement" => None,
            "call_expression" => self.call(node),
            "new_expression" => self.new_expression(node),
            "identifier" => self.identifier_value(node),
            "this" => self.this_var,
            "member_expression" => match self.read_member(node, false) {
                Some(Callee::Direct(callee)) => {
                    let dst = self.temp(node, TempKind::Ret);
                    self.emit_addr_of_fn(dst, callee);
                    Some(dst)
                }
                Some(Callee::Indirect(var)) => Some(var),
                _ => None,
            },
            "arrow_function" | "function_expression" | "generator_function" => {
                self.closure(node).map(|(_, var)| var)
            }
            "yield_expression" if self.interop.track_writes => {
                // The caller supplies the result when resuming the generator.
                if let Some(operand) = first_expression(node) {
                    self.expr(operand);
                }
                None
            }
            "parenthesized_expression"
            | "non_null_expression"
            | "as_expression"
            | "satisfies_expression"
            | "await_expression"
            | "yield_expression" => first_expression(node).and_then(|child| self.expr(child)),
            "assignment_expression" => self.assignment(node, false),
            "augmented_assignment_expression"
                if node
                    .child_by_field_name("operator")
                    .is_some_and(|operator| matches!(operator.kind(), "??=" | "||=" | "&&=")) =>
            {
                self.assignment(node, true)
            }
            "augmented_assignment_expression" | "update_expression" => {
                let operand = node
                    .child_by_field_name("left")
                    .or_else(|| node.child_by_field_name("argument"));
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    if Some(child) == operand {
                        let (target, receiver) = self.read_write_operand(child);
                        self.record_local_write(target, receiver);
                    } else {
                        self.expr(child);
                    }
                }
                None
            }
            "unary_expression" => {
                let mut unary = node;
                while unary.kind() == "unary_expression" {
                    let argument = unary.child_by_field_name("argument")?;
                    if unary
                        .child_by_field_name("operator")
                        .is_some_and(|op| op.kind() == "delete")
                    {
                        let target = unwrap_value(argument);
                        if matches!(target.kind(), "member_expression" | "subscript_expression") {
                            let receiver = self.member_assignment_receiver(target);
                            self.record_local_write(target, receiver);
                            return None;
                        }
                        self.record_local_write(target, None);
                    }
                    unary = argument;
                }
                self.expr(unary);
                None
            }
            "binary_expression" => self.binary_expression(node),
            "ternary_expression" => {
                if let Some(condition) = node.child_by_field_name("condition") {
                    self.expr(condition);
                }
                let left = node
                    .child_by_field_name("consequence")
                    .and_then(|child| self.expr(child));
                let right = node
                    .child_by_field_name("alternative")
                    .and_then(|child| self.expr(child));
                self.join_values(node, left, right)
            }
            "sequence_expression" => {
                let mut result = None;
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    result = self.expr(child);
                }
                result
            }
            "object" | "array" if self.interop.track_writes => Some(self.object_value(node)),
            "subscript_expression" if self.interop.track_writes => {
                self.read_subscript(node, &mut None)
            }
            _ => {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    self.expr(child);
                }
                None
            }
        }
    }

    fn object_value(&mut self, node: Node<'_>) -> VarId {
        let mut values = Vec::new();
        let mut spreads = Vec::new();
        let mut unknown_spread = false;
        for child in node.named_children(&mut node.walk()) {
            let (value, name) = match child.kind() {
                "pair" => {
                    let name = child.child_by_field_name("key").and_then(|key| {
                        self.expr(key);
                        let text = self.text(key);
                        match key.kind() {
                            "property_identifier" => Some(text),
                            "string" => Some(text.get(1..text.len().checked_sub(1)?)?.into()),
                            _ => None,
                        }
                    });
                    let value = child
                        .child_by_field_name("value")
                        .and_then(|value| self.expr(value));
                    (value, name)
                }
                "shorthand_property_identifier" => {
                    (self.identifier_value(child), Some(self.text(child)))
                }
                "spread_element" => {
                    if let Some(source) = first_expression(child).and_then(|value| self.expr(value))
                    {
                        spreads.push(source);
                    } else {
                        unknown_spread = true;
                    }
                    continue;
                }
                _ => (self.expr(child), None),
            };
            if let Some(value) = value {
                let name = name.filter(|name| name != "__proto__" && !name.contains('\\'));
                values.push(self.interop.object_values.stored_value(value, name));
            }
        }
        let var = self.temp(node, TempKind::Ret);
        // Empty literals still have an identity when reached through an alias.
        let objects = &mut self.interop.object_values;
        objects.contents.insert(var, values);
        if !spreads.is_empty() {
            objects.spreads.insert(var, spreads);
        }
        if unknown_spread {
            objects.unknown_spreads.insert(var);
        }
        var
    }

    fn member_projection(&mut self, node: Node<'_>, base: VarId) -> VarId {
        let var = self.temp(node, TempKind::Ret);
        let name = self
            .member_write_name(node)
            .filter(|name| !name.contains('\\'));
        self.interop
            .object_values
            .record_projection(var, base, name);
        var
    }

    fn join_values(
        &mut self,
        node: Node<'_>,
        left: Option<VarId>,
        right: Option<VarId>,
    ) -> Option<VarId> {
        match (left, right) {
            (Some(left), Some(right)) if left != right => {
                let dst = self.temp(node, TempKind::Ret);
                for src in [left, right] {
                    self.copy_value(dst, src);
                }
                Some(dst)
            }
            (Some(src), None) | (None, Some(src)) if self.interop.track_writes => {
                let dst = self.temp(node, TempKind::Ret);
                self.copy_value(dst, src);
                self.interop.unknown_values.insert(dst);
                Some(dst)
            }
            _ => left.or(right),
        }
    }

    fn binary_expression(&mut self, node: Node<'_>) -> Option<VarId> {
        // Left-associative chains put the first operand at the bottom of the
        // syntax tree. Visit it first and retain the order of the right operands.
        let mut outer = Vec::new();
        let mut current = node;
        let mut left = current.child_by_field_name("left");
        while let Some(inner) = left.filter(|child| child.kind() == "binary_expression") {
            outer.push(current);
            current = inner;
            left = current.child_by_field_name("left");
        }
        let mut value = left.and_then(|child| self.expr(child));
        for expression in std::iter::once(current).chain(outer.into_iter().rev()) {
            let right = expression
                .child_by_field_name("right")
                .and_then(|child| self.expr(child));
            let operator = expression.child_by_field_name("operator");
            value = if operator.is_some_and(|op| matches!(op.kind(), "||" | "??" | "&&")) {
                self.join_values(expression, value, right)
            } else {
                None
            };
        }
        value
    }

    fn assignment(&mut self, node: Node<'_>, logical: bool) -> Option<VarId> {
        let left = node.child_by_field_name("left")?;
        if self.interop.track_writes && matches!(left.kind(), "array_pattern" | "object_pattern") {
            let value = node
                .child_by_field_name("right")
                .and_then(|right| self.expr(right));
            self.pattern_initializers(left, true);
            return value;
        }
        let mut receiver = None;
        let mut left_target = left;
        let dst = if left.kind() == "identifier" {
            self.lookup(&self.text(left))
                .and_then(|binding| binding.variable())
        } else if !logical && matches!(left.kind(), "member_expression" | "subscript_expression") {
            receiver = self.member_assignment_receiver(left);
            None
        } else {
            (left_target, receiver) = self.read_write_operand(left);
            None
        };
        let right = node.child_by_field_name("right");
        let src = right.and_then(|right| self.expr(right));
        if let Some(src) =
            src.filter(|_| !logical && right.is_some_and(|r| r.kind() == "call_expression"))
        {
            self.record_global_loader(node, left, src);
        }
        if self.interop.track_writes {
            if let (Some(base), Some(value)) = (receiver, src) {
                let name = self
                    .member_write_name(left_target)
                    .filter(|name| !name.contains('\\'));
                let stored = self.interop.object_values.stored_value(value, name);
                self.interop.object_values.stores.push((base, stored));
            }
        }
        self.record_local_write(left_target, receiver);
        if let (Some(dst), Some(src)) = (dst, src) {
            if dst != src {
                self.copy_value(dst, src);
            }
        }
        if logical {
            dst.or_else(|| self.join_values(node, None, src))
        } else {
            src
        }
    }

    // Compound writes read the member and write to the same evaluated receiver.
    fn read_write_operand<'tree>(&mut self, target: Node<'tree>) -> (Node<'tree>, Option<VarId>) {
        let target = unwrap_value(target);
        let mut receiver = None;
        match target.kind() {
            "member_expression" if self.interop.track_writes => {
                self.read_member_with_receiver(target, false, &mut receiver);
            }
            "subscript_expression" if self.interop.track_writes => {
                self.read_subscript(target, &mut receiver);
            }
            _ => {
                self.expr(target);
            }
        }
        // Indexed reads can resolve a field or nested class without evaluating
        // its base. Recover the class or namespace identity without a second read.
        if self.interop.track_writes && receiver.is_none() {
            receiver = target
                .child_by_field_name("object")
                .and_then(|object| self.member_object(object));
        }
        (target, receiver)
    }

    fn read_subscript(&mut self, node: Node<'_>, receiver: &mut Option<VarId>) -> Option<VarId> {
        if let Some(value) = self.read_storage(node).or_else(|| self.member_object(node)) {
            return Some(value);
        }
        *receiver = self.member_assignment_receiver(node);
        Some(self.member_projection(node, (*receiver)?))
    }

    fn member_assignment_receiver(&mut self, target: Node<'_>) -> Option<VarId> {
        let receiver = target
            .child_by_field_name("object")
            .and_then(|object| self.expr(object));
        if let Some(index) = target.child_by_field_name("index") {
            self.expr(index);
        }
        receiver
    }

    fn copy_value(&mut self, dst: VarId, src: VarId) {
        self.program.flow.push(FlowConstraint::Copy { dst, src });
        if let Some(class) = self.var_class.get(&src).cloned() {
            self.merge_receiver(dst, class);
        }
    }

    fn merge_receiver(&mut self, var: VarId, class: Option<ReceiverClass>) -> bool {
        use std::collections::hash_map::Entry;
        match self.var_class.entry(var) {
            Entry::Vacant(slot) => {
                slot.insert(class);
                true
            }
            Entry::Occupied(mut slot) if slot.get().is_some() && slot.get() != &class => {
                slot.insert(None);
                true
            }
            _ => false,
        }
    }

    fn receiver_class(&self, var: VarId) -> Option<&ReceiverClass> {
        self.var_class.get(&var)?.as_ref()
    }

    fn static_receiver_symbol(&self, var: VarId) -> Option<SymbolRef> {
        self.receiver_class(var)
            .filter(|class| class.static_side)
            .map(|class| class.symbol.clone())
    }

    fn call(&mut self, node: Node<'_>) -> Option<VarId> {
        // Evaluate a call used immediately as a callee or receiver before
        // its containing call. Walking that spine keeps fluent chains on the heap.
        let mut chain = Vec::new();
        let mut inner = node;
        let mut function = inner.child_by_field_name("function")?;
        loop {
            let expression = unwrap_value(function);
            let receiver = expression
                .child_by_field_name("object")
                .zip(expression.child_by_field_name("property"))
                .filter(|_| expression.kind() == "member_expression");
            let value = receiver.map_or(expression, |(object, _)| object);
            let Some(next) = value
                .child_by_field_name("function")
                .filter(|_| value.kind() == "call_expression")
            else {
                break;
            };
            chain.push((inner, function, expression, receiver));
            inner = value;
            function = next;
        }
        let callee = self.resolve_callee(function);
        let mut result = self.emit_call(inner, function, callee);
        for (call, spelling, callee, receiver) in chain.into_iter().rev() {
            let callee = if let Some((receiver, property)) = receiver {
                let property = self.text(property);
                let member = self.resolve_value_member(result, callee, receiver, &property, true);
                self.finish_member(callee, member)
            } else {
                Callee::Indirect(result)
            };
            result = self.emit_call(call, spelling, Some(callee));
        }
        Some(result)
    }

    fn emit_call(&mut self, node: Node<'_>, function: Node<'_>, callee: Option<Callee>) -> VarId {
        let args = self.call_arguments(node);
        let dst = self.temp(node, TempKind::Ret);
        if self.interop.active(self.current_unit) {
            if let Some(module) = self.napi_load(node) {
                self.interop.loads.insert(dst, module);
            }
        }
        self.record_call(node, self.callee_text(function), callee, args, Some(dst));
        dst
    }

    fn new_expression(&mut self, node: Node<'_>) -> Option<VarId> {
        let constructor = node.child_by_field_name("constructor")?;
        let name = self.text(constructor);
        let mut class = self
            .symbol_expression(constructor)
            .filter(|symbol| symbol.kind == EcmaSymbolKind::Class)
            .or_else(|| self.class_symbol_by_text(&name, false));
        let mut callee = None;
        if class.is_none() {
            callee = self.resolve_callee(constructor);
            if let Some(Callee::Indirect(var)) = &callee {
                class = self
                    .static_receiver_symbol(*var)
                    .filter(|symbol| symbol.kind == EcmaSymbolKind::Class);
            }
        }
        if let Some(class) = &class {
            callee = self.constructor_of(class).map(Callee::Direct);
        }
        let args = self.call_arguments(node);
        let dst = self.temp(node, TempKind::New);
        if self.interop.track_writes {
            if let Some(symbol) = self
                .indexed_symbol_expression(constructor)
                .filter(|symbol| self.interop.direct_classes.contains(symbol))
            {
                let ctor = self.constructor_of(&symbol);
                self.interop.constructed.insert(dst, (symbol, ctor));
            }
        }
        if let Some(class) = class {
            self.merge_receiver(dst, Some(ReceiverClass::instance(class)));
        }
        if let Some(callee) = callee {
            if self.interop.track_writes {
                if let Callee::Direct(id) = callee {
                    self.interop.constructions.push((id, dst));
                }
            }
            self.record_call(node, format!("new {name}"), Some(callee), args, None);
        }
        Some(dst)
    }

    fn call_arguments(&mut self, node: Node<'_>) -> CallArguments {
        let mut args = CallArguments::default();
        if let Some(arguments) = node.child_by_field_name("arguments") {
            let mut known_positions = true;
            let mut cursor = arguments.walk();
            let arguments = arguments
                .named_children(&mut cursor)
                .filter(|arg| !arg.is_extra());
            for (position, argument) in (0u32..).zip(arguments) {
                if argument.kind() == "spread_element" {
                    known_positions = false;
                    if self.interop.track_writes {
                        let spread = args.spread.get_or_insert_with(|| interop::SpreadArguments {
                            first_slot: position as usize,
                            values: Vec::new(),
                            unknown_elements: false,
                        });
                        self.spread_values(argument, spread);
                        continue;
                    }
                }
                if let Some(value) = self.expr(argument) {
                    if known_positions {
                        args.vars.push((position, value));
                        if let Some(&id) = self.decl_fns[self.current_unit]
                            .get(&argument.start_byte())
                            .filter(|_| is_closure(argument.kind()))
                        {
                            args.functions.push((position, id));
                        }
                    } else if let Some(spread) = &mut args.spread {
                        spread.values.push(value);
                    }
                }
            }
        }
        args
    }

    fn spread_values(&mut self, spread: Node<'_>, args: &mut interop::SpreadArguments) {
        let Some(iterable) = first_expression(spread) else {
            args.unknown_elements = true;
            return;
        };
        let iterable = unwrap_value(iterable);
        if iterable.kind() == "array" {
            for element in iterable
                .named_children(&mut iterable.walk())
                .filter(|node| !node.is_extra())
            {
                if element.kind() == "spread_element" {
                    self.spread_values(element, args);
                } else {
                    args.values.extend(self.expr(element));
                }
            }
        } else {
            self.expr(iterable);
            args.unknown_elements = true;
        }
    }

    fn record_call(
        &mut self,
        node: Node<'_>,
        spelling: String,
        callee: Option<Callee>,
        args: CallArguments,
        return_dst: Option<VarId>,
    ) {
        let (callee_fn_id, callee_var) = match callee {
            Some(Callee::Direct(id)) => (Some(id), None),
            Some(Callee::Indirect(var)) => (None, Some(var)),
            Some(Callee::External(name)) => (Some(self.external(&name, node)), None),
            Some(Callee::ExternalMember(name, receiver)) => {
                self.interop
                    .object_values
                    .external_receivers
                    .insert(self.program.symbols.call_sites.len(), receiver);
                (Some(self.external(&name, node)), None)
            }
            Some(Callee::Member(receiver, property, fallback)) => {
                self.defer_member(receiver, property, fallback, node);
                (None, None)
            }
            Some(Callee::Napi(name, member)) => {
                let id = self.external(&name, node);
                self.facts.napi_members.insert(id, member);
                (Some(id), None)
            }
            None => (None, None),
        };
        if let Some(dst) = return_dst {
            if let Some(callee_var) = callee_var {
                self.program
                    .flow
                    .push(FlowConstraint::CallReturnIndirect { dst, callee_var });
            } else if let Some(callee) = callee_fn_id {
                self.program
                    .flow
                    .push(FlowConstraint::CallReturnResolved { dst, callee });
            }
        }
        let id = self.program.symbols.alloc_call_id();
        let callee_name = self.program.symbols.intern_call_name(spelling.trim());
        if let Some(spread) = args
            .spread
            .filter(|spread| spread.unknown_elements || !spread.values.is_empty())
        {
            self.interop
                .spread_arguments
                .insert(self.program.symbols.call_sites.len(), spread);
        }
        self.program.symbols.call_sites.push(CallSite {
            id,
            caller: self.current_fn,
            callee_name,
            callee_var,
            callee_fn_id,
            var_args: args.vars,
            details: CallSiteDetails::boxed(args.functions, Vec::new(), Vec::new(), None),
            args_bound_past_this: false,
            span: self.span(node),
            expansion_span: None,
            is_direct: callee_var.is_none(),
            in_loop: false,
            unevaluated: false,
            receiver_class: None,
            exact_receiver: false,
            return_dst,
            receiver: None,
            tu: Some(self.units[self.current_unit].file),
        });
    }

    fn identifier_value(&mut self, node: Node<'_>) -> Option<VarId> {
        let name = self.text(node);
        let binding = self.lookup(&name);
        if binding.is_none() && name == "globalThis" && self.interop.track_writes {
            let value = self.temp(node, TempKind::Ret);
            self.interop.global_values.insert(value);
            return Some(value);
        }
        let ids = match binding? {
            Binding::Value(var) => return Some(var),
            Binding::Direct(id) => vec![id],
            Binding::Symbol(symbol) => {
                if let Some(var) = self.symbol_value(&symbol) {
                    return Some(var);
                }
                if let Some(object) = self.symbol_object(&symbol) {
                    if self.interop.track_writes
                        && matches!(
                            symbol.kind,
                            EcmaSymbolKind::Class | EcmaSymbolKind::Namespace
                        )
                    {
                        return Some(self.symbol_object_value(object, node));
                    }
                    let value = self.temp(node, TempKind::Ret);
                    self.merge_receiver(value, Some(ReceiverClass::static_object(object)));
                    return Some(value);
                }
                if symbol.kind != EcmaSymbolKind::Function {
                    return None;
                }
                self.path_fns[symbol.module].get(&symbol.path)?.clone()
            }
            _ => return None,
        };
        let dst = self.temp(node, TempKind::Ret);
        for fn_id in ids {
            self.emit_addr_of_fn(dst, fn_id);
        }
        Some(dst)
    }

    fn symbol_value(&self, symbol: &SymbolRef) -> Option<VarId> {
        if matches!(
            symbol.kind,
            EcmaSymbolKind::Variable | EcmaSymbolKind::Function
        ) {
            self.module_scopes[symbol.module]
                .get(&symbol.path)
                .and_then(Binding::variable)
        } else {
            None
        }
    }

    fn closure(&mut self, node: Node<'_>) -> Option<(FnId, VarId)> {
        let fn_id = if let Some(&id) = self.decl_fns[self.current_unit].get(&node.start_byte()) {
            id
        } else {
            let id = self.new_closure(node);
            self.decl_fns[self.current_unit].insert(node.start_byte(), id);
            id
        };
        let dst = self.temp(node, TempKind::Ret);
        self.emit_addr_of_fn(dst, fn_id);
        if !self.lowered.contains(&fn_id) {
            self.lowered.insert(fn_id);
            if let Some(body) = node.child_by_field_name("body") {
                let saved_scopes = std::mem::take(&mut self.scopes);
                let mut scope = FxHashMap::default();
                let params = self.fn_params.get(&fn_id).cloned().unwrap_or_default();
                if params.is_empty() {
                    let mut created = Vec::new();
                    for (index, (param, name)) in
                        collect::parameter_nodes(node).into_iter().enumerate()
                    {
                        let name = name.map(|name| self.text(name));
                        let var = self.make_variable(
                            fn_id,
                            name.as_deref().unwrap_or("$param"),
                            self.span(param),
                            StorageClass::Param,
                            Some(index as u32),
                            false,
                            None,
                        );
                        self.record_rest_parameter(param, var);
                        if let Some(name) = &name {
                            scope.insert(name.clone(), Binding::Value(var));
                        }
                        created.push((name, var));
                    }
                    self.fn_params.insert(fn_id, created);
                } else {
                    if self.interop.track_writes {
                        for ((param, _), (_, var)) in
                            collect::parameter_nodes(node).into_iter().zip(&params)
                        {
                            self.record_rest_parameter(param, *var);
                        }
                    }
                    for (name, var) in params {
                        if let Some(name) = name {
                            scope.insert(name, Binding::Value(var));
                        }
                    }
                }
                self.scopes = saved_scopes;
                let self_name = function_expression_name(node);
                if let Some(name) = self_name {
                    self.scopes.push(FxHashMap::from_iter([(
                        self.text(name),
                        Binding::Direct(fn_id),
                    )]));
                }
                self.scopes.push(scope);
                let saved_fn_scope = std::mem::replace(&mut self.fn_scope, self.scopes.len() - 1);
                let saved_fn = self.current_fn;
                let saved_path = std::mem::take(&mut self.current_path);
                let saved_class = self.current_class.clone();
                let saved_this = self.this_var;
                self.current_fn = fn_id;
                self.current_path = self
                    .facts
                    .function(fn_id)
                    .expect("closure facts")
                    .qualified_name
                    .clone();
                self.this_var = if node.kind() == "arrow_function" {
                    saved_this
                } else {
                    None
                };
                if node.kind() != "arrow_function" {
                    self.current_class = None;
                }
                for (param, name) in collect::parameter_nodes(node) {
                    if name.is_none() {
                        self.declare_pattern(collect::parameter_pattern(param), self.fn_scope);
                    }
                }
                self.parameter_initializers(node);
                self.lower_body(body);
                self.fn_scope = saved_fn_scope;
                self.current_fn = saved_fn;
                self.current_path = saved_path;
                self.current_class = saved_class;
                self.this_var = saved_this;
                self.scopes.pop();
                if self_name.is_some() {
                    self.scopes.pop();
                }
            }
        }
        Some((fn_id, dst))
    }

    fn new_closure(&mut self, node: Node<'_>) -> FnId {
        let module_key = self.units[self.current_unit].module_key.clone();
        let file = self.units[self.current_unit].file;
        let span = self.span(node);
        let start = node.start_position();
        let unit = &self.units[self.current_unit];
        let path = format!(
            "{}$closure@{}:{}",
            self.current_path,
            start.row + 1,
            char_column(&unit.source, &unit.line_starts, start.row, start.column)
        );
        let params = Vec::new();
        let internal = internal_name(&module_key, &path);
        let id = self.program.symbols.alloc_fn_id();
        let registered = make_function(
            self.program,
            id,
            file,
            internal,
            span,
            node.end_position().row as u32 + 1,
            params,
            Vec::new(),
            true,
            false,
            false,
        );
        let module = self.facts.module_by_key[&module_key];
        let (is_async, is_generator) = collect::callable_flags(node);
        self.facts.add_function(EcmaFunctionInfo {
            fn_id: registered,
            module,
            symbol_key: internal_name(&module_key, &path),
            name: "$closure".into(),
            qualified_name: path,
            kind: EcmaFunctionKind::Closure,
            is_exported: false,
            is_native: false,
            is_async,
            is_generator,
            span,
        });
        registered
    }

    // ---- callee resolution --------------------------------------------

    fn resolve_callee(&mut self, function: Node<'_>) -> Option<Callee> {
        let mut function = function;
        while matches!(
            function.kind(),
            "parenthesized_expression"
                | "non_null_expression"
                | "as_expression"
                | "satisfies_expression"
        ) {
            function = first_expression(function)?;
        }
        match function.kind() {
            "identifier" => {
                let name = self.text(function);
                match self.lookup(&name) {
                    Some(Binding::Value(var)) => Some(Callee::Indirect(var)),
                    Some(Binding::Direct(id)) => Some(Callee::Direct(id)),
                    Some(Binding::Symbol(symbol)) => {
                        self.symbol_callee(&symbol).or(Some(Callee::External(name)))
                    }
                    Some(Binding::ExternalImport(import))
                        if import.kind != EcmaImportKind::Namespace =>
                    {
                        let name = import.name();
                        let module = import.specifier.strip_prefix("@ohos.");
                        match (module, import.imported_name.as_deref()) {
                            (Some(module), Some(export))
                                if import.kind == EcmaImportKind::Named && export != "default" =>
                            {
                                Some(Callee::napi(name, module, export))
                            }
                            _ => Some(Callee::External(name)),
                        }
                    }
                    _ => Some(Callee::External(name)),
                }
            }
            "member_expression" => self.read_member(function, true),
            _ => self
                .expr(function)
                .map(Callee::Indirect)
                .or_else(|| Some(Callee::External(self.callee_text(function)))),
        }
    }

    fn read_member(&mut self, node: Node<'_>, is_call: bool) -> Option<Callee> {
        self.read_member_with_receiver(node, is_call, &mut None)
    }

    fn read_member_with_receiver(
        &mut self,
        node: Node<'_>,
        is_call: bool,
        receiver: &mut Option<VarId>,
    ) -> Option<Callee> {
        if let Some(var) = self.global_load(node).or_else(|| self.read_storage(node)) {
            return Some(Callee::Indirect(var));
        }
        if !is_call && self.interop.track_writes {
            if let Some(var) = self.member_object(node) {
                return Some(Callee::Indirect(var));
            }
        }
        let member = self.resolve_member(node, is_call, receiver)?;
        Some(self.finish_member(node, member))
    }

    fn finish_member(&mut self, node: Node<'_>, member: Callee) -> Callee {
        if matches!(member, Callee::Direct(id) if self.getters.contains(&id))
            || matches!(
                member,
                Callee::Member(_, _, interop::MemberFallback::GetterRead(_))
            )
        {
            let result = self.temp(node, TempKind::Ret);
            self.record_call(
                node,
                self.callee_text(node),
                Some(member),
                CallArguments::default(),
                Some(result),
            );
            Callee::Indirect(result)
        } else {
            member
        }
    }

    fn member_object(&mut self, node: Node<'_>) -> Option<VarId> {
        let symbol = self.indexed_symbol_expression(node).filter(|symbol| {
            matches!(
                symbol.kind,
                EcmaSymbolKind::Class | EcmaSymbolKind::Namespace
            )
        })?;
        Some(self.symbol_object_value(symbol, node))
    }

    fn resolve_member(
        &mut self,
        node: Node<'_>,
        is_call: bool,
        receiver: &mut Option<VarId>,
    ) -> Option<Callee> {
        let object = node.child_by_field_name("object")?;
        let property = self.text(node.child_by_field_name("property")?);
        let property = property.as_str();
        if object.kind() == "this" {
            if let Some(class) = &self.current_class {
                *receiver = self.this_var;
                let fallback =
                    self.member_by_path(self.current_unit, class, property, self.static_this);
                if let Some(var) = self
                    .this_var
                    .filter(|_| self.should_defer_member(is_call, Some(&fallback)))
                {
                    return Some(self.deferred_member(
                        var,
                        object,
                        property,
                        is_call,
                        Some(fallback),
                    ));
                }
                return Some(fallback);
            }
        }
        if let Some(var) = self.read_storage(object) {
            *receiver = Some(var);
            return Some(self.resolve_value_member(var, node, object, property, is_call));
        }
        if let Some(symbol) = self.symbol_expression(object) {
            if matches!(
                symbol.kind,
                EcmaSymbolKind::Class | EcmaSymbolKind::Namespace
            ) {
                let fallback = self.member_callee(&symbol, property, true);
                if self.should_defer_member(is_call, Some(&fallback)) {
                    let observed = self
                        .indexed_symbol_expression(object)
                        .filter(|s| s == &symbol);
                    let var = if let Some(symbol) = observed {
                        self.symbol_object_value(symbol, object)
                    } else {
                        self.temp(object, TempKind::Ret)
                    };
                    return Some(self.deferred_member(
                        var,
                        object,
                        property,
                        is_call,
                        Some(fallback),
                    ));
                }
                return Some(fallback);
            }
            if let Some(var) = self.symbol_value(&symbol) {
                *receiver = Some(var);
                return Some(self.resolve_value_member(var, node, object, property, is_call));
            }
        }
        if object.kind() == "identifier" {
            if let Some(Binding::ExternalImport(import)) = self.lookup(&self.text(object)) {
                let name = if import.kind == EcmaImportKind::Namespace {
                    format!("{}#{property}", import.specifier)
                } else {
                    format!("{}.{property}", import.name())
                };
                if matches!(
                    import.kind,
                    EcmaImportKind::Default | EcmaImportKind::Namespace
                ) {
                    if let Some(module) = import.specifier.strip_prefix("@ohos.") {
                        return Some(Callee::napi(name, module, property));
                    }
                }
                return Some(Callee::External(name));
            }
        }
        if let Some(var) = self.expr(object) {
            *receiver = Some(var);
            return Some(self.resolve_value_member(var, node, object, property, is_call));
        }
        Some(Callee::External(
            self.external_member_name(node, object, property),
        ))
    }

    fn resolve_value_member(
        &mut self,
        var: VarId,
        node: Node<'_>,
        object: Node<'_>,
        property: &str,
        is_call: bool,
    ) -> Callee {
        let class = self.receiver_class(var);
        let mut fallback =
            class.map(|class| self.member_callee(&class.symbol, property, class.static_side));
        if self.interop.track_writes {
            if let (Some(Callee::Indirect(field)), Some(class)) =
                (fallback.as_ref(), class.filter(|class| class.static_side))
            {
                fallback = Some(Callee::Indirect(self.guard_storage_read(
                    object,
                    *field,
                    Some(var),
                    class.symbol.clone(),
                    property.to_owned(),
                )));
            }
        }
        if self.should_defer_member(is_call, fallback.as_ref()) {
            return self.deferred_member(var, object, property, is_call, fallback);
        }
        if is_call
            && self.interop.track_writes
            && matches!(fallback, None | Some(Callee::External(_)))
        {
            let name = match fallback {
                Some(Callee::External(name)) => name,
                _ => self.external_member_name(node, object, property),
            };
            return Callee::ExternalMember(name, var);
        }
        if !is_call
            && self.interop.track_writes
            && matches!(fallback, None | Some(Callee::External(_)))
        {
            return Callee::Indirect(self.member_projection(node, var));
        }
        fallback
            .unwrap_or_else(|| Callee::External(self.external_member_name(node, object, property)))
    }

    fn should_defer_member(&self, is_call: bool, fallback: Option<&Callee>) -> bool {
        (is_call && self.interop.active(self.current_unit))
            || self.interop.track_writes
                && matches!(fallback, Some(Callee::Direct(id)) if is_call || self.getters.contains(id))
    }

    fn deferred_member(
        &self,
        var: VarId,
        object: Node<'_>,
        property: &str,
        is_call: bool,
        fallback: Option<Callee>,
    ) -> Callee {
        use interop::MemberFallback;
        let fallback = match fallback {
            Some(Callee::Direct(id)) if self.getters.contains(&id) => {
                if is_call {
                    MemberFallback::Getter(id, self.span(object))
                } else {
                    MemberFallback::GetterRead(id)
                }
            }
            Some(Callee::Direct(id)) => MemberFallback::Direct(id),
            Some(Callee::Indirect(var)) => MemberFallback::Indirect(var),
            Some(Callee::External(name)) => MemberFallback::External(Some(name)),
            None => MemberFallback::External(None),
            _ => unreachable!("ordinary member lookup returned an interop callee"),
        };
        Callee::Member(var, property.into(), fallback)
    }

    fn napi_load(&self, node: Node<'_>) -> Option<interop::Load> {
        if node.kind() != "call_expression" {
            return None;
        }
        let function = node.child_by_field_name("function")?;
        let global = self.global_property(function);
        let loader = if let Some(name) = global.as_deref() {
            interop::loader_name(name)?
        } else {
            if function.kind() != "identifier" {
                return None;
            }
            let name = self.text(function);
            if self.lookup(&name).is_some() {
                return None;
            }
            interop::loader_name(&name)?
        };
        let arguments = node.child_by_field_name("arguments")?;
        let mut cursor = arguments.walk();
        let args: Vec<_> = arguments
            .named_children(&mut cursor)
            .filter(|node| !node.is_extra())
            .collect();
        let name = match args.as_slice() {
            [name] => *name,
            [name, mode]
                if (loader == "requireNapiPreview"
                    || (loader == "requireNapi" && global.is_some()))
                    && matches!(mode.kind(), "true" | "false") =>
            {
                *name
            }
            _ => return None,
        };
        if name.kind() != "string" {
            return None;
        }
        let name = self.text(name);
        let raw = name.get(1..name.len().checked_sub(1)?)?;
        let module = match loader {
            "require" => raw.rsplit('/').next()?.strip_suffix(".node")?,
            "requireNapiPreview" => raw
                .strip_suffix(".so")
                .map(|stem| stem.strip_prefix("lib").unwrap_or(stem))
                .unwrap_or(raw),
            _ => raw,
        };
        let filename =
            loader == "require" || (loader == "requireNapiPreview" && raw.ends_with(".so"));
        if module.is_empty()
            || !module.bytes().all(|byte| {
                byte.is_ascii_alphanumeric()
                    || matches!(byte, b'_' | b'.')
                    || (filename && byte == b'-')
            })
        {
            return None;
        }
        let node_path = if loader == "require" {
            let path = Path::new(raw);
            // A bare request uses Node's package lookup, not the caller's directory.
            if raw.contains('\\')
                || !(path.is_absolute() || raw.starts_with("./") || raw.starts_with("../"))
            {
                return None;
            }
            let directory = self.units[self.current_unit].path.parent()?;
            Some(trace_ir::resolve_against(directory, path))
        } else {
            None
        };
        Some(interop::Load {
            loader,
            node_path,
            module: module.to_owned(),
        })
    }

    fn global_property(&self, node: Node<'_>) -> Option<String> {
        let property = self.global_property_spelling(node)?;
        self.lookup("globalThis").is_none().then_some(property)
    }

    fn global_property_spelling(&self, node: Node<'_>) -> Option<String> {
        if node.kind() != "member_expression" {
            return None;
        }
        let base = unwrap_value(node.child_by_field_name("object")?);
        let property = node.child_by_field_name("property")?;
        (base.kind() == "identifier" && self.text(base) == "globalThis")
            .then(|| self.text(property))
    }

    fn symbol_expression(&self, node: Node<'_>) -> Option<SymbolRef> {
        self.symbol_expression_within(node, MAX_LOWERING_DEPTH)
    }

    fn symbol_expression_within(&self, node: Node<'_>, remaining: usize) -> Option<SymbolRef> {
        let remaining = remaining.checked_sub(1)?;
        let node = unwrap_value(node);
        let symbol = match node.kind() {
            "identifier" => self.runtime_symbol(&self.text(node)),
            "member_expression" => {
                let object =
                    self.symbol_expression_within(node.child_by_field_name("object")?, remaining)?;
                let property = self.text(node.child_by_field_name("property")?);
                self.namespace_member(&object, &property, false)
            }
            _ => None,
        }?;
        Some(self.static_symbol(symbol, false))
    }

    // Declaration bindings carry an identity. Value bindings can only offer a
    // receiver hint, which must be checked against their inputs and writes.
    fn indexed_symbol_expression(&self, node: Node<'_>) -> Option<SymbolRef> {
        self.indexed_symbol_expression_within(node, MAX_LOWERING_DEPTH)
    }

    fn indexed_symbol_expression_within(
        &self,
        node: Node<'_>,
        remaining: usize,
    ) -> Option<SymbolRef> {
        let remaining = remaining.checked_sub(1)?;
        let node = unwrap_value(node);
        match node.kind() {
            "identifier" => match self.lookup(&self.text(node))? {
                Binding::Symbol(symbol) => Some(symbol),
                _ => None,
            },
            "member_expression" | "subscript_expression" => {
                let base = self.indexed_symbol_expression_within(
                    node.child_by_field_name("object")?,
                    remaining,
                )?;
                self.namespace_member(&base, &self.member_write_name(node)?, false)
            }
            _ => None,
        }
    }

    fn value_storage(&self, node: Node<'_>) -> Option<VarId> {
        let node = unwrap_value(node);
        match node.kind() {
            "identifier" => match self.lookup(&self.text(node))? {
                Binding::Symbol(symbol) => self.symbol_value(&symbol),
                binding => binding.variable(),
            },
            "member_expression" | "subscript_expression" => {
                let object = unwrap_value(node.child_by_field_name("object")?);
                self.member_storage(node, object).map(|(field, _, _)| field)
            }
            _ => None,
        }
    }

    fn member_storage(
        &self,
        node: Node<'_>,
        object: Node<'_>,
    ) -> Option<(VarId, SymbolRef, String)> {
        let property = self.member_write_name(node)?;
        let owner = if object.kind() == "this" && self.static_this {
            SymbolRef {
                module: self.current_unit,
                path: self.current_class.clone()?,
                kind: EcmaSymbolKind::Class,
            }
        } else {
            self.symbol_expression(object)?
        };
        let field = if owner.kind == EcmaSymbolKind::Class {
            let path = format!("{}.{property}", owner.path);
            self.static_fields[owner.module].get(&path).copied()
        } else {
            self.symbol_value(&self.namespace_member(&owner, &property, false)?)
        }?;
        Some((field, owner, property))
    }

    fn read_storage(&mut self, node: Node<'_>) -> Option<VarId> {
        if !self.interop.track_writes {
            return None;
        }
        let node = unwrap_value(node);
        let Some(object) = node.child_by_field_name("object").map(unwrap_value) else {
            return self.value_storage(node);
        };
        let (field, owner, property) = self.member_storage(node, object)?;
        let receiver = if object.kind() == "this" {
            Some(
                self.this_var
                    .unwrap_or_else(|| self.symbol_object_value(owner.clone(), object)),
            )
        } else if let Some(symbol) = self
            .indexed_symbol_expression(object)
            .filter(|symbol| symbol == &owner)
        {
            Some(self.symbol_object_value(symbol, object))
        } else if object.kind() == "identifier" {
            self.value_storage(object)
        } else {
            None
        };
        Some(self.guard_storage_read(node, field, receiver, owner, property))
    }

    // The ordinary graph keeps the modeled field value. Native provenance
    // requires the object to agree with the field's owner after lowering.
    fn guard_storage_read(
        &mut self,
        node: Node<'_>,
        field: VarId,
        receiver: Option<VarId>,
        owner: SymbolRef,
        property: String,
    ) -> VarId {
        let result = self.temp(node, TempKind::Ret);
        self.copy_value(result, field);
        if let Some(receiver) = receiver {
            self.interop.storage_reads.insert(
                result,
                interop::StorageRead {
                    receiver,
                    owner,
                    property,
                },
            );
        } else {
            self.interop.unknown_values.insert(result);
        }
        result
    }

    fn symbol_object_value(&mut self, symbol: SymbolRef, node: Node<'_>) -> VarId {
        if let Some(&var) = self.interop.symbol_objects.get(&symbol) {
            return var;
        }
        let var = self.temp(node, TempKind::Ret);
        self.merge_receiver(var, Some(ReceiverClass::static_object(symbol.clone())));
        self.interop.object_symbols.insert(var, symbol.clone());
        self.interop.symbol_objects.insert(symbol, var);
        var
    }

    fn runtime_symbol(&self, name: &str) -> Option<SymbolRef> {
        match self.lookup(name)? {
            Binding::Symbol(symbol) => Some(symbol),
            Binding::Value(var) => self.static_receiver_symbol(var),
            _ => None,
        }
    }

    fn static_symbol(&self, symbol: SymbolRef, types: bool) -> SymbolRef {
        self.resolved
            .as_ref()
            .expect("registered modules")
            .default_object(&symbol, types)
            .cloned()
            .or_else(|| {
                if types {
                    return None;
                }
                self.symbol_value(&symbol)
                    .and_then(|var| self.static_receiver_symbol(var))
            })
            .unwrap_or(symbol)
    }

    fn symbol_object(&self, symbol: &SymbolRef) -> Option<SymbolRef> {
        let symbol = self.static_symbol(symbol.clone(), false);
        matches!(
            symbol.kind,
            EcmaSymbolKind::Class | EcmaSymbolKind::Namespace
        )
        .then_some(symbol)
    }

    fn namespace_member(
        &self,
        symbol: &SymbolRef,
        property: &str,
        types: bool,
    ) -> Option<SymbolRef> {
        if symbol.kind != EcmaSymbolKind::Namespace {
            return None;
        }
        let resolved = self.resolved.as_ref()?;
        let module = &resolved.modules[symbol.module];
        if symbol.path.is_empty() {
            return module
                .exported(property, types)
                .map(|export| export.symbol.clone());
        }
        let path = format!("{}.{property}", symbol.path);
        let kind = module.kind_of(&path);
        let member = SymbolRef {
            module: symbol.module,
            path,
            kind,
        };
        (kind != EcmaSymbolKind::Variable || self.symbol_value(&member).is_some()).then_some(member)
    }

    fn symbol_callee(&self, symbol: &SymbolRef) -> Option<Callee> {
        self.symbol_value(symbol)
            .map(Callee::Indirect)
            .or_else(|| symbols_for_function(self.resolved.as_ref()?, symbol).map(Callee::Direct))
    }

    fn member_callee(&self, symbol: &SymbolRef, property: &str, is_static: bool) -> Callee {
        if symbol.kind == EcmaSymbolKind::Class {
            return self.member_by_path(symbol.module, &symbol.path, property, is_static);
        }
        let module = &self.units[symbol.module];
        let path = if symbol.path.is_empty() {
            property.to_owned()
        } else {
            format!("{}.{property}", symbol.path)
        };
        let target = self
            .namespace_member(symbol, property, false)
            .and_then(|target| self.symbol_callee(&target));
        target.unwrap_or_else(|| Callee::External(internal_name(&module.module_key, &path)))
    }

    fn member_by_path(
        &self,
        module: usize,
        class: &str,
        property: &str,
        is_static: bool,
    ) -> Callee {
        let path = format!("{class}.{property}");
        if is_static {
            if let Some(&field) = self.static_fields[module].get(&path) {
                return Callee::Indirect(field);
            }
        }
        self.path_fns[module]
            .get(&path)
            .and_then(|ids| {
                ids.iter().copied().find(|&id| {
                    !self.setters.contains(&id)
                        && self.program.symbols.function(id).is_static_member == is_static
                })
            })
            .map_or_else(
                || Callee::External(internal_name(&self.units[module].module_key, &path)),
                Callee::Direct,
            )
    }

    fn constructor_of(&self, symbol: &SymbolRef) -> Option<FnId> {
        let path = format!("{}.constructor", symbol.path);
        self.path_fns[symbol.module]
            .get(&path)?
            .iter()
            .copied()
            .find(|id| {
                self.facts
                    .function(*id)
                    .is_some_and(|info| info.kind == EcmaFunctionKind::Constructor)
            })
    }

    fn type_symbol(&self, annotation: Node<'_>) -> Option<SymbolRef> {
        let text = self.text(annotation);
        let text = text.trim_start_matches(':').trim();
        self.class_symbol_by_text(text, true)
    }

    fn class_symbol_by_text(&self, text: &str, types: bool) -> Option<SymbolRef> {
        let text = strip_type_arguments(text);
        let mut names = text.split('.').map(str::trim);
        let name = names.next()?;
        let mut symbol = if name == "this" {
            SymbolRef {
                module: self.current_unit,
                path: self.current_class.clone()?,
                kind: EcmaSymbolKind::Class,
            }
        } else if types {
            self.scopes
                .iter()
                .skip(1)
                .rev()
                .find_map(|scope| match scope.get(name) {
                    Some(Binding::Symbol(symbol))
                        if matches!(
                            symbol.kind,
                            EcmaSymbolKind::Class | EcmaSymbolKind::Namespace
                        ) =>
                    {
                        Some(symbol.clone())
                    }
                    _ => None,
                })
                .or_else(|| {
                    self.resolved.as_ref()?.type_imports[self.current_unit]
                        .get(name)
                        .cloned()
                })
                .or_else(|| match self.lookup(name)? {
                    Binding::Symbol(symbol) => Some(symbol),
                    _ => None,
                })?
        } else {
            self.runtime_symbol(name)?
        };
        symbol = self.static_symbol(symbol, types);
        for name in names {
            symbol = self.static_symbol(self.namespace_member(&symbol, name, types)?, types);
        }
        (symbol.kind == EcmaSymbolKind::Class).then_some(symbol)
    }

    // ---- helpers -------------------------------------------------------

    fn text(&self, node: Node<'_>) -> String {
        self.text_in(self.current_unit, node)
    }

    fn callee_text(&self, node: Node<'_>) -> String {
        if node.byte_range().len() <= MAX_CALLEE_TEXT_BYTES {
            return self.text(node);
        }
        let unit = &self.units[self.current_unit];
        let source = &unit.source;
        let end = node.end_byte();
        let tail_end = source.floor_char_boundary(end.min(source.len()));
        let start = source.ceil_char_boundary(tail_end.saturating_sub(64));
        format!(
            "<{}@{}..{}>…{}",
            unit.module_key,
            node.start_byte(),
            end,
            &source[start..tail_end]
        )
    }

    fn external_member_name(&self, node: Node<'_>, object: Node<'_>, property: &str) -> String {
        if node.byte_range().len() > MAX_CALLEE_TEXT_BYTES {
            self.callee_text(node)
        } else {
            format!("{}.{property}", self.text(object))
        }
    }

    fn text_in(&self, unit: usize, node: Node<'_>) -> String {
        node.utf8_text(self.units[unit].source.as_bytes())
            .unwrap_or("")
            .to_owned()
    }

    fn span(&self, node: Node<'_>) -> Span {
        let start = node.start_position();
        let unit = &self.units[self.current_unit];
        Span::new(
            unit.file,
            start.row as u32 + 1,
            char_column(&unit.source, &unit.line_starts, start.row, start.column),
        )
    }

    fn lookup(&self, name: &str) -> Option<Binding> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).cloned())
    }

    #[allow(clippy::too_many_arguments)]
    fn make_variable(
        &mut self,
        fn_id: FnId,
        name: &str,
        span: Span,
        storage: StorageClass,
        param_index: Option<u32>,
        is_synthetic: bool,
        temp: Option<TempKind>,
    ) -> VarId {
        let id = self.program.symbols.alloc_var_id();
        let type_id = self.program.types.unknown();
        self.program.symbols.add_variable(Variable {
            is_synthetic,
            id,
            name: name.into(),
            type_id,
            storage,
            fn_id: Some(fn_id),
            param_index,
            span,
            // Keep argument copies active as these untyped cells gain callable targets.
            is_pointer: true,
            is_defined: true,
            is_weak: false,
            target: None,
            is_namespaced: false,
            qualified_name: None,
            c_linkage: false,
            is_static_member: false,
            temp,
        });
        if let Some(function) = self.program.symbols.function_mut(fn_id) {
            if storage == StorageClass::Param {
                function.params.push(id);
                function.explicit_arity = Some(function.params.len() as u32);
            } else {
                function.locals.push(id);
            }
        }
        id
    }

    fn temp(&mut self, node: Node<'_>, kind: TempKind) -> VarId {
        let span = self.span(node);
        self.make_variable(
            self.current_fn,
            kind.prefix(),
            span,
            StorageClass::Local,
            None,
            true,
            Some(kind),
        )
    }

    fn emit_addr_of_fn(&mut self, dst: VarId, callee: FnId) {
        self.program
            .flow
            .push(FlowConstraint::AddrOfFn { dst, callee });
    }

    fn external(&mut self, name: &str, node: Node<'_>) -> FnId {
        self.external_at(name, self.current_unit, self.span(node))
    }

    fn external_at(&mut self, name: &str, unit: usize, span: Span) -> FnId {
        if let Some(&id) = self.externals.get(name) {
            return id;
        }
        let module_key = self.units[unit].module_key.clone();
        let file = self.units[unit].file;

        let internal = format!("ecma:external#{name}");
        let id = self.program.symbols.alloc_fn_id();
        let id = make_function(
            self.program,
            id,
            file,
            internal,
            span,
            span.line,
            Vec::new(),
            Vec::new(),
            false,
            false,
            false,
        );
        let module = self.facts.module_by_key[&module_key];
        self.facts.add_function(EcmaFunctionInfo {
            fn_id: id,
            module,
            symbol_key: format!("ecma:external#{name}"),
            name: name.into(),
            qualified_name: name.into(),
            kind: EcmaFunctionKind::External,
            is_exported: false,
            is_native: false,
            is_async: false,
            is_generator: false,
            span,
        });
        self.externals.insert(name.into(), id);
        id
    }

    fn lower_ui_body(&mut self, body: Node<'_>) {
        let mut cursor = body.walk();
        loop {
            let node = cursor.node();
            if is_closure(node.kind()) {
                self.closure(node);
            } else if cursor.goto_first_child() {
                continue;
            }
            if node == body {
                return;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() || cursor.node() == body {
                    return;
                }
            }
        }
    }
}

#[derive(Default)]
struct CallArguments {
    vars: Vec<(u32, VarId)>,
    functions: Vec<(u32, FnId)>,
    spread: Option<interop::SpreadArguments>,
}

fn is_closure(kind: &str) -> bool {
    matches!(
        kind,
        "arrow_function" | "function_expression" | "generator_function"
    )
}

#[derive(Debug, Clone)]
enum Callee {
    Direct(FnId),
    Indirect(VarId),
    External(String),
    ExternalMember(String, VarId),
    Napi(String, EcmaNapiMember),
    Member(VarId, String, interop::MemberFallback),
}

impl Callee {
    fn napi(spelling: String, module: &str, export: &str) -> Self {
        Self::Napi(
            spelling,
            EcmaNapiMember {
                module_name: module.to_owned(),
                export_name: export.to_owned(),
            },
        )
    }
}

fn symbols_for_function(resolved: &ResolvedProject, symbol: &SymbolRef) -> Option<FnId> {
    if symbol.kind != EcmaSymbolKind::Function {
        return None;
    }
    resolved.modules[symbol.module]
        .fn_ids(&symbol.path)?
        .first()
        .copied()
}

fn internal_name(module_key: &str, path: &str) -> String {
    format!("ecma:{module_key}#{path}")
}

fn to_span(file: FileId, span: SourceSpan) -> Span {
    Span::new(file, span.line, span.col)
}

fn is_declaration_or_closure(kind: &str) -> bool {
    matches!(
        kind,
        "function_declaration"
            | "generator_function_declaration"
            | "function_signature"
            | "class_declaration"
            | "class"
            | "abstract_class_declaration"
            | "struct_declaration"
            | "internal_module"
            | "interface_declaration"
            | "enum_declaration"
            | "type_alias_declaration"
            | "arrow_function"
            | "function_expression"
            | "generator_function"
    )
}

fn strip_type_arguments(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut depth = 0i32;
    for ch in text.trim().chars() {
        match ch {
            '<' => depth += 1,
            '>' => depth -= 1,
            _ if depth == 0 => result.push(ch),
            _ => {}
        }
    }
    result.trim().to_owned()
}

#[allow(clippy::too_many_arguments)]
fn make_function(
    program: &mut trace_ir::Program,
    id: FnId,
    file: FileId,
    name: String,
    span: Span,
    end_line: u32,
    params: Vec<VarId>,
    locals: Vec<VarId>,
    is_defined: bool,
    declared_in_class: bool,
    is_static_member: bool,
) -> FnId {
    let return_type = program.types.unknown();
    let arity = params.len() as u32;
    let function = Function {
        id,
        name,
        linkage: Linkage::External,
        return_type,
        params,
        locals,
        span,
        end_line,
        file,
        is_defined,
        is_weak: false,
        target: None,
        param_type_ids: Vec::new(),
        explicit_arity: Some(arity),
        owner_unresolved: false,
        variadic: false,
        pack_positions: Vec::new(),
        non_deduced_pack: false,
        defaulted_in_class: false,
        is_deleted: false,
        is_explicit_constructor: false,
        declared_in_class,
        is_member_template: false,
        is_free_function_template: false,
        allocator_template: None,
        is_static_member,
        is_const_member: false,
        ref_qualifier: None,
        return_cv: CvQualification::default(),
        default_args: 0,
        reference_params: Vec::new(),
        parameter_reference_kinds: Vec::new().into_boxed_slice(),
        parameter_references: Vec::new(),
        parameter_specializations: Vec::new().into_boxed_slice(),
        is_virtual: false,
        is_final: false,
        is_cpp: false,
        c_linkage: false,
        tu: Some(file),
    };
    program.symbols.add_function(function)
}

fn unwrap_value(mut node: Node<'_>) -> Node<'_> {
    while matches!(
        node.kind(),
        "parenthesized_expression"
            | "as_expression"
            | "non_null_expression"
            | "satisfies_expression"
    ) {
        let Some(inner) = first_expression(node) else {
            break;
        };
        node = inner;
    }
    node
}

fn first_expression(node: Node<'_>) -> Option<Node<'_>> {
    node.named_children(&mut node.walk())
        .find(|child| !child.is_extra())
}

fn scoped_path(namespace: &str, name: &str) -> String {
    if namespace.is_empty() {
        name.to_owned()
    } else {
        format!("{namespace}.{name}")
    }
}

fn namespace_bindings(
    module: &FxHashMap<String, Binding>,
    namespace: &str,
) -> FxHashMap<String, Binding> {
    let prefix = format!("{namespace}.");
    module
        .iter()
        .filter_map(|(path, binding)| {
            let name = path
                .strip_prefix(&prefix)
                .filter(|name| !name.contains('.'))?;
            Some((name.to_owned(), binding.clone()))
        })
        .collect()
}

fn function_expression_name(node: Node<'_>) -> Option<Node<'_>> {
    matches!(node.kind(), "function_expression" | "generator_function")
        .then(|| node.child_by_field_name("name"))
        .flatten()
}

fn find_callable(root: Node<'_>, start_byte: usize) -> Option<(Node<'_>, Node<'_>)> {
    let mut node = root.descendant_for_byte_range(start_byte, start_byte + 1)?;
    while node.start_byte() == start_byte {
        if let Some(body) = node.child_by_field_name("body") {
            return Some((node, body));
        }
        node = node.parent()?;
    }
    None
}

thread_local! {
    static ARKTS_PARSER: RefCell<Parser> = RefCell::new({
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_arkts::LANGUAGE.into())
            .expect("load ArkTS grammar");
        parser
    });
}

struct ParsedEcmaSource {
    tree: tree_sitter::Tree,
    native_ranges: Vec<std::ops::Range<usize>>,
    package: Option<String>,
}

/// Parse one module with offset-preserving normalization. Trees are dropped
/// after declaration collection and re-parsed during lowering instead of
/// keeping all module trees alive together.
fn parse_ecma_source(
    language: trace_ir::Language,
    source: &str,
    path: &Path,
) -> Result<ParsedEcmaSource, String> {
    let package = (language == trace_ir::Language::ArkTs)
        .then(|| normalize::package_header(source))
        .flatten();
    let masked = package.as_ref().map(|(_, range)| {
        let mut text = source.as_bytes().to_vec();
        for byte in &mut text[range.clone()] {
            if !matches!(*byte, b'\r' | b'\n') {
                *byte = b' ';
            }
        }
        String::from_utf8(text).expect("package masking preserves UTF-8")
    });
    let parser_input = masked.as_deref().unwrap_or(source);
    ARKTS_PARSER.with(|cell| {
        let mut parser = cell.borrow_mut();
        let mut tree = parser
            .parse(parser_input, None)
            .ok_or_else(|| format!("parse {}", path.display()))?;
        let mut native_ranges = Vec::new();
        if language == trace_ir::Language::ArkTs && tree.root_node().has_error() {
            let normalized = normalize::normalize(parser_input, &tree);
            if !normalized.native_ranges.is_empty() {
                tree = parser
                    .parse(&normalized.text, None)
                    .ok_or_else(|| format!("parse {}", path.display()))?;
                native_ranges = normalized.native_ranges;
            }
        }
        Ok(ParsedEcmaSource {
            tree,
            native_ranges,
            package: package.map(|(name, _)| name),
        })
    })
}

fn parse_errors(root: Node<'_>) -> (usize, u32) {
    if !root.has_error() {
        return (0, 1);
    }
    let mut count = 0;
    let mut line = u32::MAX;
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.is_error() || node.is_missing() {
            count += 1;
            line = line.min(node.start_position().row as u32 + 1);
        }
        stack.extend(
            node.children(&mut node.walk())
                .filter(|child| child.has_error() || child.is_missing()),
        );
    }
    (count, line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_expressions_preserve_calls_in_the_rest_of_the_module() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("deep.ts");
        let unary = "!".repeat(20_000);
        let chain = ".next()".repeat(1_000);
        let binary = " + leaf()".repeat(1_000);
        let nested = format!("{}leaf(){}", "(".repeat(1_000), ")".repeat(1_000));
        let branches = "if (cond) leaf(); else ".repeat(1_000);
        std::fs::write(
            &input,
            format!("function leaf() {{}}\n{unary}leaf();\nleaf(){binary};\nstart(){chain};\nleaf();\n{nested};\n{branches}leaf();\n"),
        )
        .unwrap();
        let result = build_program(&input, &EcmaOptions::default()).unwrap();
        let sites = &result.program.symbols.call_sites;
        for line in [2, 5] {
            assert!(sites
                .iter()
                .any(|site| site.span.line == line && site.callee_name.as_str() == "leaf"));
        }
        for line in [3, 7] {
            assert_eq!(
                sites
                    .iter()
                    .filter(|site| site.span.line == line && site.callee_name.as_str() == "leaf")
                    .count(),
                1_001
            );
        }
        assert_eq!(
            sites.iter().filter(|site| site.span.line == 4).count(),
            1_001
        );
        assert!(result
            .program
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.line == 6 && diagnostic.message.contains("depth limit")));
    }

    #[test]
    fn component_fields_emit_call_sites() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("component.ets");
        std::fs::write(&input, "function createListener() {}\n@Component\nstruct Popup {\n private listener = createListener();\n build() {}\n}\n").unwrap();
        let result = build_program(&input, &EcmaOptions::default()).unwrap();
        assert!(result
            .program
            .symbols
            .call_sites
            .iter()
            .any(|site| site.span.line == 4 && site.callee_name.as_str() == "createListener"));
        let skipped = build_program(
            &input,
            &EcmaOptions {
                ui: crate::UiMode::Skip,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(skipped.program.symbols.call_sites.is_empty());
    }

    #[test]
    fn if_walk_leaves_following_statements_to_the_enclosing_body() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("branch.ts");
        std::fs::write(
            &input,
            "function first(flag: boolean) { if (flag) inside(); else alternative(); after(); }\n\
             function second() { outside(); }",
        )
        .unwrap();
        let result = build_program(&input, &EcmaOptions::default()).unwrap();
        let mut calls = result
            .program
            .symbols
            .call_sites
            .iter()
            .map(|site| {
                let caller = result.facts.function(site.caller).unwrap();
                (caller.qualified_name.as_str(), site.callee_name.as_str())
            })
            .collect::<Vec<_>>();
        calls.sort_unstable();
        assert_eq!(
            calls,
            [
                ("first", "after"),
                ("first", "alternative"),
                ("first", "inside"),
                ("second", "outside")
            ]
        );
    }

    #[test]
    fn ui_walk_leaves_closures_in_following_methods_to_their_owners() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("component.ets");
        std::fs::write(
            &input,
            "@Component\nstruct Popup {\n\
                build() { Button('Open').onClick(() => inside()); }\n\
                later() { const callback = () => outside(); callback(); }\n\
             }",
        )
        .unwrap();
        let result = build_program(&input, &EcmaOptions::default()).unwrap();
        for (callee, owner) in [
            ("inside", "Popup.build$closure@"),
            ("outside", "Popup.later$closure@"),
        ] {
            let mut sites = result
                .program
                .symbols
                .call_sites
                .iter()
                .filter(|site| site.callee_name.as_str() == callee);
            let site = sites
                .next()
                .unwrap_or_else(|| panic!("missing call to {callee}"));
            assert!(sites.next().is_none(), "duplicate call to {callee}");
            let caller = result.facts.function(site.caller).unwrap();
            assert!(
                caller.qualified_name.starts_with(owner),
                "{}",
                caller.qualified_name
            );
        }
    }
}
