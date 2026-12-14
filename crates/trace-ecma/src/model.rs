use crate::{EcmaFunctionKind, EcmaImportKind, EcmaSymbolKind};

/// Original-file position captured before a [`trace_ir::FileId`] is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SourceSpan {
    pub line: u32,
    pub col: u32,
    pub end_line: u32,
}

impl SourceSpan {
    pub fn new(line: u32, col: u32, end_line: u32) -> Self {
        Self {
            line,
            col,
            end_line,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ParamDecl {
    pub name: Option<String>,
    pub span: SourceSpan,
}

#[derive(Debug, Clone)]
pub struct FnDecl {
    /// Module-local path (`f`, `Class.method`, `Namespace.f`).
    pub path: String,
    pub name: String,
    pub kind: EcmaFunctionKind,
    pub start_byte: usize,
    pub span: SourceSpan,
    pub is_native: bool,
    pub is_async: bool,
    pub is_generator: bool,
    pub is_defined: bool,
    pub is_exported: bool,
    pub params: Vec<ParamDecl>,
    pub is_static: bool,
    pub namespace_body: Option<usize>,
    pub is_getter: bool,
    pub is_setter: bool,
}

#[derive(Debug, Clone)]
pub struct ClassDecl {
    pub path: String,
    pub name: String,
    pub start_byte: usize,
    pub namespace_body: Option<usize>,
    pub span: SourceSpan,
    pub is_component: bool,
    pub base: Option<String>,
    pub implements: Vec<String>,
    pub methods: Vec<FnDecl>,
    pub static_fields: Vec<(String, SourceSpan)>,
}

#[derive(Debug, Clone)]
pub struct InterfaceDecl {
    pub path: String,
    pub name: String,
    pub span: SourceSpan,
    pub extends: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct EnumDecl {
    pub path: String,
    pub name: String,
    pub span: SourceSpan,
}

#[derive(Debug, Clone)]
pub struct AliasDecl {
    pub path: String,
    pub name: String,
    pub span: SourceSpan,
}

#[derive(Debug, Clone)]
pub struct ImportDecl {
    pub local_name: String,
    pub specifier: String,
    /// `None` for a default or namespace import.
    pub imported_name: Option<String>,
    pub kind: EcmaImportKind,
    pub is_type_only: bool,
    pub span: SourceSpan,
}

#[derive(Debug, Clone)]
pub enum ExportSource {
    Local(String),
    Reexport {
        specifier: String,
        imported_name: String,
    },
    ReexportNamespace {
        specifier: String,
    },
}

#[derive(Debug, Clone)]
pub struct ExportDecl {
    pub exported_name: String,
    pub source: ExportSource,
    pub is_type_only: bool,
    pub kind: EcmaSymbolKind,
    pub span: SourceSpan,
}

#[derive(Debug, Clone)]
pub struct StarExport {
    pub specifier: String,
    pub is_type_only: bool,
    pub span: SourceSpan,
}

#[derive(Debug, Clone)]
pub struct VariableDecl {
    pub path: String,
    pub span: SourceSpan,
    pub namespace_body: Option<usize>,
    pub receiver: Option<ReceiverHint>,
}

#[derive(Debug, Clone)]
pub enum ReceiverHint {
    Annotation(String),
    Constructor(String),
    Alias(String),
    ClassExpression(usize),
}

#[derive(Debug, Clone, Default)]
pub struct ModuleDecl {
    pub imports: Vec<ImportDecl>,
    pub exports: Vec<ExportDecl>,
    pub star_exports: Vec<StarExport>,
    pub functions: Vec<FnDecl>,
    pub variables: Vec<VariableDecl>,
    pub classes: Vec<ClassDecl>,
    pub interfaces: Vec<InterfaceDecl>,
    pub enums: Vec<EnumDecl>,
    pub aliases: Vec<AliasDecl>,
    pub namespaces: Vec<String>,
    pub default_identifier: Option<String>,
}

pub struct EcmaUnit {
    pub path: std::path::PathBuf,
    pub module_key: String,
    pub source: String,
    pub line_starts: Vec<usize>,
    pub decls: ModuleDecl,
    pub file: trace_ir::FileId,
    pub language: trace_ir::Language,
    /// `(count, first line)` from the initial parse, retained after its tree is dropped.
    pub parse_errors: (usize, u32),
}
