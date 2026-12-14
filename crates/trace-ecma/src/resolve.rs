use crate::model::{EcmaUnit, ExportSource, SourceSpan};
use crate::EcmaOptions;
use crate::{EcmaImportKind, EcmaSymbolKind};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use trace_ir::FnId;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct SymbolRef {
    pub module: usize,
    pub path: String,
    pub kind: EcmaSymbolKind,
}

#[derive(Debug, Clone)]
pub(crate) enum ImportTarget {
    Symbol(SymbolRef),
    External(ExternalImport),
}

#[derive(Debug, Clone)]
pub(crate) struct ExternalImport {
    pub specifier: String,
    pub kind: EcmaImportKind,
    pub imported_name: Option<String>,
}

impl ExternalImport {
    pub fn name(&self) -> String {
        let exported = self.imported_name.as_deref().unwrap_or("default");
        format!("{}#{exported}", self.specifier)
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ModuleSymbols {
    pub functions: FxHashMap<String, Vec<FnId>>,
    pub classes: FxHashSet<String>,
    pub namespaces: FxHashSet<String>,
    pub interfaces: FxHashSet<String>,
    pub enums: FxHashSet<String>,
    pub aliases: FxHashSet<String>,
    pub exports: BTreeMap<String, ResolvedExport>,
    pub type_exports: BTreeMap<String, ResolvedExport>,
    pub import_modules: Vec<Option<usize>>,
    pub ambiguous_exports: Vec<(String, SourceSpan)>,
}

impl ModuleSymbols {
    pub fn kind_of(&self, path: &str) -> EcmaSymbolKind {
        if self.functions.contains_key(path) {
            EcmaSymbolKind::Function
        } else if self.classes.contains(path) {
            EcmaSymbolKind::Class
        } else if self.namespaces.contains(path) {
            EcmaSymbolKind::Namespace
        } else if self.interfaces.contains(path) {
            EcmaSymbolKind::Interface
        } else if self.enums.contains(path) {
            EcmaSymbolKind::Enum
        } else if self.aliases.contains(path) {
            EcmaSymbolKind::TypeAlias
        } else {
            EcmaSymbolKind::Variable
        }
    }

    pub fn fn_ids(&self, path: &str) -> Option<&Vec<FnId>> {
        self.functions.get(path)
    }

    pub fn exported(&self, name: &str, types: bool) -> Option<&ResolvedExport> {
        types
            .then(|| self.type_exports.get(name))
            .flatten()
            .or_else(|| self.exports.get(name))
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ResolvedProject {
    pub modules: Vec<ModuleSymbols>,
    pub imports: Vec<FxHashMap<String, ImportTarget>>,
    pub type_imports: Vec<FxHashMap<String, SymbolRef>>,
    default_objects: Vec<Option<SymbolRef>>,
    default_types: Vec<Option<SymbolRef>>,
}

impl ResolvedProject {
    pub fn default_object(&self, symbol: &SymbolRef, types: bool) -> Option<&SymbolRef> {
        let objects = if types {
            &self.default_types
        } else {
            &self.default_objects
        };
        default_object(objects, symbol)
    }
}

fn default_object<'a>(
    objects: &'a [Option<SymbolRef>],
    symbol: &SymbolRef,
) -> Option<&'a SymbolRef> {
    if symbol.kind == EcmaSymbolKind::Variable && symbol.path == "default" {
        return objects[symbol.module].as_ref();
    }
    None
}

/// Resolve module specifiers and exports for a set of parsed units.
pub(crate) fn resolve_project(
    units: &[EcmaUnit],
    path_fns: &[FxHashMap<String, Vec<FnId>>],
    root: &Path,
    opts: &EcmaOptions,
) -> ResolvedProject {
    let api_roots = api_roots(root, opts);
    let module_by_path: FxHashMap<PathBuf, usize> = units
        .iter()
        .enumerate()
        .map(|(index, unit)| (unit.path.clone(), index))
        .collect();

    let mut modules: Vec<ModuleSymbols> = units
        .iter()
        .enumerate()
        .map(|(index, unit)| {
            let mut symbols = ModuleSymbols {
                functions: path_fns[index].clone(),
                ..ModuleSymbols::default()
            };
            for class in unit
                .decls
                .classes
                .iter()
                .filter(|class| class.namespace_body.is_none())
            {
                symbols.classes.insert(class.path.clone());
            }
            for namespace in &unit.decls.namespaces {
                symbols.namespaces.insert(namespace.clone());
            }
            for interface in &unit.decls.interfaces {
                symbols.interfaces.insert(interface.path.clone());
            }
            for enum_decl in &unit.decls.enums {
                symbols.enums.insert(enum_decl.path.clone());
            }
            for alias in &unit.decls.aliases {
                symbols.aliases.insert(alias.path.clone());
            }
            symbols
        })
        .collect();

    let mut links = Vec::with_capacity(units.len());
    for (index, unit) in units.iter().enumerate() {
        let resolve =
            |specifier: &str| resolve_specifier(&unit.path, specifier, &api_roots, &module_by_path);
        let targets: Vec<_> = unit
            .decls
            .imports
            .iter()
            .map(|import| resolve(&import.specifier))
            .collect();
        let imported: FxHashMap<_, _> = unit
            .decls
            .imports
            .iter()
            .zip(&targets)
            .filter(|(import, _)| !import.local_name.is_empty())
            .map(|(import, &target)| {
                (
                    import.local_name.as_str(),
                    (import_link(import, target), import.is_type_only),
                )
            })
            .collect();
        let explicit = unit
            .decls
            .exports
            .iter()
            .map(|export| {
                let (link, imported_type_only) = match &export.source {
                    ExportSource::Local(path) => {
                        imported.get(path.as_str()).cloned().unwrap_or_else(|| {
                            let kind = modules[index].kind_of(path);
                            (
                                ExportLink::Symbol(SymbolRef {
                                    module: index,
                                    path: path.clone(),
                                    kind: if kind == EcmaSymbolKind::Variable {
                                        export.kind
                                    } else {
                                        kind
                                    },
                                }),
                                false,
                            )
                        })
                    }
                    ExportSource::Reexport {
                        specifier,
                        imported_name,
                    } => (
                        resolve(specifier).map_or(ExportLink::Missing, |module| {
                            ExportLink::Named(module, imported_name.clone())
                        }),
                        false,
                    ),
                    ExportSource::ReexportNamespace { specifier } => {
                        (namespace_link(resolve(specifier)), false)
                    }
                };
                (
                    export.exported_name.clone(),
                    (link, export.span, export.is_type_only || imported_type_only),
                )
            })
            .collect();
        let stars = unit
            .decls
            .star_exports
            .iter()
            .filter_map(|star| {
                resolve(&star.specifier).map(|target| (target, star.span, star.is_type_only))
            })
            .collect();
        links.push(ExportLinks { explicit, stars });
        modules[index].import_modules = targets;
    }

    for (index, module) in modules.iter_mut().enumerate() {
        for (name, span) in exported_names(&links, index) {
            let (runtime, types) = resolve_export(&links, index, &name);
            let ambiguous_types = matches!(types, ExportResolution::Ambiguous);
            if let ExportResolution::Found(symbol, span) = types {
                if !matches!(&runtime, ExportResolution::Found(runtime, _) if runtime == &symbol) {
                    module.type_exports.insert(
                        name.clone(),
                        ResolvedExport {
                            symbol,
                            span,
                            is_type_only: true,
                        },
                    );
                }
            }
            match runtime {
                ExportResolution::Found(symbol, span) => {
                    module.exports.insert(
                        name,
                        ResolvedExport {
                            symbol,
                            span,
                            is_type_only: false,
                        },
                    );
                }
                ExportResolution::Ambiguous => module.ambiguous_exports.push((name, span)),
                ExportResolution::Missing if ambiguous_types => {
                    module.ambiguous_exports.push((name, span))
                }
                ExportResolution::Missing => {}
            }
        }
    }

    let default_objects = resolve_default_objects(units, &modules, false);
    let default_types = resolve_default_objects(units, &modules, true);
    for module in &mut modules {
        for export in module.type_exports.values_mut() {
            if let Some(symbol) = default_object(&default_types, &export.symbol) {
                export.symbol = symbol.clone();
            }
        }
    }

    let imports = units
        .iter()
        .zip(&modules)
        .map(|(unit, module)| {
            unit.decls
                .imports
                .iter()
                .zip(&module.import_modules)
                .filter_map(|(import, &target)| {
                    if import.is_type_only || import.kind == EcmaImportKind::SideEffect {
                        return None;
                    }
                    let symbol = match import_link(import, target) {
                        ExportLink::Symbol(symbol) => Some(symbol),
                        ExportLink::Named(module, name) => modules[module]
                            .exports
                            .get(&name)
                            .filter(|export| !export.is_type_only)
                            .map(|export| export.symbol.clone())
                            .filter(|symbol| {
                                !matches!(
                                    symbol.kind,
                                    EcmaSymbolKind::TypeAlias | EcmaSymbolKind::Interface
                                )
                            }),
                        ExportLink::Missing => None,
                    };
                    let binding = if let Some(symbol) = symbol {
                        ImportTarget::Symbol(symbol)
                    } else {
                        ImportTarget::External(ExternalImport {
                            specifier: import.specifier.clone(),
                            kind: import.kind,
                            imported_name: import.imported_name.clone(),
                        })
                    };
                    Some((import.local_name.clone(), binding))
                })
                .collect()
        })
        .collect();

    let type_imports = units
        .iter()
        .zip(&modules)
        .map(|(unit, module)| {
            unit.decls
                .imports
                .iter()
                .zip(&module.import_modules)
                .filter_map(|(import, &target)| {
                    let symbol = match import_link(import, target) {
                        ExportLink::Symbol(symbol) => symbol,
                        ExportLink::Named(module, name) => {
                            modules[module].exported(&name, true)?.symbol.clone()
                        }
                        ExportLink::Missing => return None,
                    };
                    let symbol = default_object(&default_types, &symbol).unwrap_or(&symbol);
                    is_class_or_namespace(symbol)
                        .then(|| (import.local_name.clone(), symbol.clone()))
                })
                .collect()
        })
        .collect();

    ResolvedProject {
        modules,
        imports,
        type_imports,
        default_objects,
        default_types,
    }
}

fn is_class_or_namespace(symbol: &SymbolRef) -> bool {
    matches!(
        symbol.kind,
        EcmaSymbolKind::Class | EcmaSymbolKind::Namespace
    )
}

/// Retain the declaration behind a default value cell for member and type lookup.
fn resolve_default_objects(
    units: &[EcmaUnit],
    modules: &[ModuleSymbols],
    types: bool,
) -> Vec<Option<SymbolRef>> {
    let mut candidates: Vec<_> = units
        .iter()
        .enumerate()
        .map(|(index, unit)| {
            let name = unit.decls.default_identifier.as_ref()?;
            let module = &modules[index];
            if let Some((import, &target)) = unit
                .decls
                .imports
                .iter()
                .zip(&module.import_modules)
                .find(|(import, _)| &import.local_name == name && (types || !import.is_type_only))
            {
                return match import_link(import, target) {
                    ExportLink::Symbol(symbol) => Some(symbol),
                    ExportLink::Named(from, name) => {
                        Some(modules[from].exported(&name, types)?.symbol.clone())
                    }
                    ExportLink::Missing => None,
                };
            }
            let symbol = SymbolRef {
                module: index,
                path: name.clone(),
                kind: module.kind_of(name),
            };
            is_class_or_namespace(&symbol).then_some(symbol)
        })
        .collect();
    let mut objects = vec![None; units.len()];
    for index in 0..units.len() {
        let mut pending = Vec::new();
        let mut cursor = index;
        let object = loop {
            let Some(symbol) = candidates[cursor].take() else {
                break objects[cursor].clone();
            };
            pending.push(cursor);
            if is_class_or_namespace(&symbol) {
                break Some(symbol);
            }
            if symbol.kind != EcmaSymbolKind::Variable || symbol.path != "default" {
                break None;
            }
            // Revisiting a cell finds an empty candidate, so pure cycles have no object.
            cursor = symbol.module;
        };
        for module in pending {
            objects[module] = object.clone();
        }
    }
    objects
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedExport {
    pub symbol: SymbolRef,
    pub span: SourceSpan,
    pub is_type_only: bool,
}

#[derive(Clone)]
enum ExportLink {
    Symbol(SymbolRef),
    Named(usize, String),
    Missing,
}

struct ExportLinks {
    explicit: BTreeMap<String, (ExportLink, SourceSpan, bool)>,
    stars: Vec<(usize, SourceSpan, bool)>,
}

fn import_link(import: &crate::model::ImportDecl, target: Option<usize>) -> ExportLink {
    match import.kind {
        EcmaImportKind::Namespace => namespace_link(target),
        EcmaImportKind::Named | EcmaImportKind::Default => {
            target.map_or(ExportLink::Missing, |module| {
                ExportLink::Named(
                    module,
                    import
                        .imported_name
                        .as_deref()
                        .unwrap_or("default")
                        .to_owned(),
                )
            })
        }
        EcmaImportKind::SideEffect => ExportLink::Missing,
    }
}

fn namespace_link(target: Option<usize>) -> ExportLink {
    target.map_or(ExportLink::Missing, |module| {
        ExportLink::Symbol(SymbolRef {
            module,
            path: String::new(),
            kind: EcmaSymbolKind::Namespace,
        })
    })
}

fn exported_names(links: &[ExportLinks], module: usize) -> BTreeMap<String, SourceSpan> {
    let mut names: BTreeMap<_, _> = links[module]
        .explicit
        .iter()
        .map(|(name, (_, span, _))| (name.clone(), *span))
        .collect();
    let mut visited = FxHashSet::default();
    visited.insert(module);
    for &(target, origin, _) in &links[module].stars {
        let mut pending = vec![target];
        while let Some(target) = pending.pop() {
            if !visited.insert(target) {
                continue;
            }
            for name in links[target]
                .explicit
                .keys()
                .filter(|name| name.as_str() != "default")
            {
                names.entry(name.clone()).or_insert(origin);
            }
            pending.extend(links[target].stars.iter().map(|&(target, _, _)| target));
        }
    }
    names
}

#[derive(Default)]
enum ExportResolution {
    #[default]
    Missing,
    Found(SymbolRef, SourceSpan),
    Ambiguous,
}

impl ExportResolution {
    fn add(&mut self, symbol: &SymbolRef, span: SourceSpan) {
        match self {
            Self::Missing => *self = Self::Found(symbol.clone(), span),
            Self::Found(previous, _) if previous != symbol => *self = Self::Ambiguous,
            _ => {}
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ExportMode {
    Both,
    Runtime,
    TypeOnly,
}

impl ExportMode {
    fn through(self, type_only: bool) -> Option<Self> {
        match (self, type_only) {
            (Self::Runtime, true) => None,
            (_, true) => Some(Self::TypeOnly),
            (_, false) => Some(self),
        }
    }
}

fn resolve_export(
    links: &[ExportLinks],
    module: usize,
    name: &str,
) -> (ExportResolution, ExportResolution) {
    let mut pending = vec![(module, name, ExportMode::Both, None)];
    let mut visited = FxHashSet::default();
    let mut runtime = ExportResolution::Missing;
    let mut types = ExportResolution::Missing;
    while let Some((module, name, mode, origin)) = pending.pop() {
        if !visited.insert((module, name, mode)) {
            continue;
        }
        let module = &links[module];
        if let Some((link, span, type_only)) = module.explicit.get(name) {
            let span = origin.unwrap_or(*span);
            let type_only = *type_only
                || matches!(link, ExportLink::Symbol(symbol)
                if matches!(symbol.kind, EcmaSymbolKind::Interface | EcmaSymbolKind::TypeAlias));
            if let Some(next) = mode.through(type_only) {
                match link {
                    ExportLink::Symbol(symbol) if next == ExportMode::TypeOnly => {
                        types.add(symbol, span);
                    }
                    ExportLink::Symbol(symbol) => runtime.add(symbol, span),
                    ExportLink::Named(module, name) => {
                        pending.push((*module, name, next, Some(span)))
                    }
                    ExportLink::Missing => {}
                }
            }
            if type_only && mode != ExportMode::TypeOnly && name != "default" {
                // A type-only explicit binding shadows type exports. A
                // runtime name can still arrive through an ordinary star.
                pending.extend(
                    module
                        .stars
                        .iter()
                        .rev()
                        .filter(|&&(_, _, type_only)| !type_only)
                        .map(|&(target, span, _)| {
                            (
                                target,
                                name,
                                ExportMode::Runtime,
                                Some(origin.unwrap_or(span)),
                            )
                        }),
                );
            }
        } else if name != "default" {
            pending.extend(
                module
                    .stars
                    .iter()
                    .rev()
                    .filter_map(|&(target, span, type_only)| {
                        mode.through(type_only)
                            .map(|next| (target, name, next, Some(origin.unwrap_or(span))))
                    }),
            );
        }
    }
    (runtime, types)
}

fn resolve_specifier(
    importer: &Path,
    specifier: &str,
    api_roots: &[PathBuf],
    module_by_path: &FxHashMap<PathBuf, usize>,
) -> Option<usize> {
    if specifier.starts_with('.') || Path::new(specifier).is_absolute() {
        let base = if Path::new(specifier).is_absolute() {
            PathBuf::from(specifier)
        } else {
            importer
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(specifier)
        };
        return probe_path(&base, module_by_path);
    }

    for root in api_roots {
        let literal = root.join(specifier);
        if let Some(index) = probe_path(&literal, module_by_path) {
            return Some(index);
        }
        let dotted = root.join(specifier.replace('.', "/"));
        if let Some(index) = probe_path(&dotted, module_by_path) {
            return Some(index);
        }
    }

    None
}

fn probe_path(path: &Path, modules: &FxHashMap<PathBuf, usize>) -> Option<usize> {
    let lookup = |path: &Path| {
        modules
            .get(path)
            .copied()
            .or_else(|| modules.get(&trace_ir::canonicalize(path)).copied())
    };
    if let Some(index) = lookup(path) {
        return Some(index);
    }
    if path.extension().is_some_and(|ext| ext == "js") {
        for extension in ["ts", "d.ts"] {
            if let Some(index) = lookup(&path.with_extension(extension)) {
                return Some(index);
            }
        }
    }

    // API names such as @ohos.router contain dots unrelated to extensions.
    if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
        for extension in ["ets", "ats", "ts", "js", "d.ets", "d.ats", "d.ts"] {
            if let Some(index) = lookup(&path.with_file_name(format!("{name}.{extension}"))) {
                return Some(index);
            }
        }
    }
    for extension in ["ets", "ats", "ts", "js", "d.ets", "d.ats", "d.ts"] {
        if let Some(index) = lookup(&path.join(format!("index.{extension}"))) {
            return Some(index);
        }
    }
    None
}

fn api_roots(root: &Path, opts: &EcmaOptions) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push = |path: PathBuf| {
        if path.is_dir() {
            let canonical = trace_ir::canonicalize(&path);
            if !roots.contains(&canonical) {
                roots.push(canonical);
            }
        }
    };
    let root = if root.is_file() {
        root.parent().unwrap_or(root)
    } else {
        root
    };
    push(root.to_path_buf());
    for path in &opts.api_roots {
        push(path.clone());
    }
    for relative in [
        "frameworks/ets/ets",
        "ets",
        "api",
        "src/main/ets",
        "interface_sdk-js/api",
    ] {
        push(root.join(relative));
    }
    roots
}
