use rustc_hash::FxHashMap;
use std::fmt;
use std::path::PathBuf;
use trace_ir::{FileId, FnId, Language, Span};

/// Identity of one indexed ECMA module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EcmaModuleId(pub u32);

impl fmt::Display for EcmaModuleId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "EcmaModuleId({})", self.0)
    }
}

/// What an ECMA-module symbol is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EcmaSymbolKind {
    Function,
    Class,
    Interface,
    Enum,
    TypeAlias,
    Namespace,
    Variable,
}

/// What kind of function an [`EcmaFunctionInfo`] describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EcmaFunctionKind {
    Function,
    Method,
    Constructor,
    Closure,
    ModuleInit,
    NamespaceMember,
    /// A call target no indexed module defines.
    External,
}

/// One indexed ECMA module (one source file).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EcmaModule {
    pub id: EcmaModuleId,
    pub file: FileId,
    /// Root-relative, slash-normalized identity used in symbol keys.
    pub module_key: String,
    pub path: PathBuf,
    pub language: Language,
    /// Declared ArkTS package. Source paths still identify individual modules.
    pub package: Option<String>,
    /// The module was found in an additional API root outside project discovery.
    pub is_external: bool,
}

impl EcmaModule {
    /// The slash-separated module path without an ArkTS source or declaration suffix.
    pub fn arkts_module_path(&self) -> &str {
        [".d.ets", ".d.ats", ".ets", ".ats"]
            .into_iter()
            .find_map(|suffix| self.module_key.strip_suffix(suffix))
            .unwrap_or(&self.module_key)
    }
}

/// How an imported binding is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EcmaImportKind {
    Named,
    Default,
    Namespace,
    SideEffect,
}

/// One imported binding and its source module, when indexed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EcmaImport {
    pub module: EcmaModuleId,
    pub local_name: String,
    pub specifier: String,
    /// `None` for a default or namespace import.
    pub imported_name: Option<String>,
    pub kind: EcmaImportKind,
    pub is_type_only: bool,
    pub resolved_module: Option<EcmaModuleId>,
    pub span: Span,
}

/// One exported name of a module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EcmaExport {
    pub module: EcmaModuleId,
    pub exported_name: String,
    /// The stable identity of the exported symbol.
    pub symbol_key: String,
    pub kind: EcmaSymbolKind,
    pub is_default: bool,
    pub is_type_only: bool,
    pub span: Span,
}

/// A class, including an ArkTS `struct` component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EcmaClass {
    pub module: EcmaModuleId,
    pub symbol_key: String,
    pub name: String,
    pub qualified_name: String,
    pub base: Option<String>,
    pub implements: Vec<String>,
    pub is_component: bool,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EcmaInterface {
    pub module: EcmaModuleId,
    pub symbol_key: String,
    pub name: String,
    pub qualified_name: String,
    pub extends: Vec<String>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EcmaEnum {
    pub module: EcmaModuleId,
    pub symbol_key: String,
    pub name: String,
    pub qualified_name: String,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EcmaTypeAlias {
    pub module: EcmaModuleId,
    pub symbol_key: String,
    pub name: String,
    pub qualified_name: String,
    pub span: Span,
}

/// Function-level facts the C/C++ `Function` record does not carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EcmaFunctionInfo {
    pub fn_id: FnId,
    pub module: EcmaModuleId,
    pub symbol_key: String,
    pub name: String,
    pub qualified_name: String,
    pub kind: EcmaFunctionKind,
    pub is_exported: bool,
    /// An explicit ArkTS `native` declaration.
    pub is_native: bool,
    pub is_async: bool,
    pub is_generator: bool,
    pub span: Span,
}

/// Native member named by an unresolved OpenHarmony import or a literal NAPI load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EcmaNapiMember {
    pub module_name: String,
    pub export_name: String,
}

/// ECMA-language facts produced beside a satellite [`trace_ir::Program`].
///
/// This payload belongs to `trace-ecma`; the shared C/C++ core does not carry
/// it. It is the source for the ECMA database and for cross-language bridges.
#[derive(Debug, Clone, Default)]
pub struct EcmaFacts {
    pub modules: Vec<EcmaModule>,
    pub module_by_key: FxHashMap<String, EcmaModuleId>,
    pub imports: Vec<EcmaImport>,
    pub exports: Vec<EcmaExport>,
    pub classes: Vec<EcmaClass>,
    pub interfaces: Vec<EcmaInterface>,
    pub enums: Vec<EcmaEnum>,
    pub aliases: Vec<EcmaTypeAlias>,
    pub functions: FxHashMap<FnId, EcmaFunctionInfo>,
    /// External function IDs used as the ECMA endpoints of late NAPI links.
    pub napi_members: FxHashMap<FnId, EcmaNapiMember>,
}

impl EcmaFacts {
    pub fn module(&self, id: EcmaModuleId) -> Option<&EcmaModule> {
        self.modules
            .get(id.0 as usize)
            .filter(|module| module.id == id)
    }

    pub fn function(&self, id: FnId) -> Option<&EcmaFunctionInfo> {
        self.functions.get(&id)
    }

    pub fn add_module(&mut self, module: EcmaModule) -> EcmaModuleId {
        let id = EcmaModuleId(self.modules.len() as u32);
        self.module_by_key.insert(module.module_key.clone(), id);
        self.modules.push(EcmaModule { id, ..module });
        id
    }

    pub fn module_id(&self, key: &str) -> Option<EcmaModuleId> {
        self.module_by_key.get(key).copied()
    }

    pub(crate) fn add_function(&mut self, info: EcmaFunctionInfo) {
        self.functions.insert(info.fn_id, info);
    }
}
