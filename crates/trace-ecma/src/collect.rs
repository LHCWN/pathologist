use crate::model::{
    AliasDecl, ClassDecl, EnumDecl, ExportDecl, ExportSource, FnDecl, ImportDecl, InterfaceDecl,
    ModuleDecl, ParamDecl, ReceiverHint, SourceSpan, StarExport, VariableDecl,
};
use crate::normalize::{char_column, native_before, native_within};
use crate::{EcmaFunctionKind, EcmaImportKind, EcmaSymbolKind};
use std::borrow::Cow;
use std::ops::Range;
use tree_sitter::{Node, Tree};

pub(crate) fn collect(
    tree: &Tree,
    source: &str,
    line_starts: &[usize],
    native_ranges: &[Range<usize>],
    declaration_file: bool,
) -> ModuleDecl {
    let mut collector = Collector {
        source,
        line_starts,
        native_ranges,
        decls: ModuleDecl::default(),
    };
    collector.statements(tree.root_node(), "", false, true, declaration_file);
    collector.decls
}

struct Collector<'a> {
    source: &'a str,
    line_starts: &'a [usize],
    native_ranges: &'a [Range<usize>],
    decls: ModuleDecl,
}

pub(crate) fn local_class(
    node: Node<'_>,
    prefix: &str,
    source: &str,
    line_starts: &[usize],
) -> ClassDecl {
    Collector {
        source,
        line_starts,
        native_ranges: &[],
        decls: ModuleDecl::default(),
    }
    .class_declaration(
        node,
        prefix,
        false,
        false,
        node.kind() == "struct_declaration",
    )
}

impl<'a> Collector<'a> {
    fn text(&self, node: Node<'_>) -> &'a str {
        node.utf8_text(self.source.as_bytes()).unwrap_or("")
    }

    fn span(&self, node: Node<'_>) -> SourceSpan {
        let start = node.start_position();
        let end = node.end_position();
        SourceSpan::new(
            start.row as u32 + 1,
            char_column(self.source, self.line_starts, start.row, start.column),
            end.row as u32 + 1,
        )
    }

    fn statements(
        &mut self,
        node: Node<'_>,
        prefix: &str,
        exported: bool,
        top_level: bool,
        ambient: bool,
    ) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            self.statement(child, prefix, exported, top_level, ambient);
        }
    }

    fn statement(
        &mut self,
        node: Node<'_>,
        prefix: &str,
        exported: bool,
        top_level: bool,
        ambient: bool,
    ) {
        match node.kind() {
            "import_statement" if top_level => self.import(node),
            "export_statement" => self.export(node, prefix, ambient),
            "ambient_declaration" => {
                self.statements(node, prefix, exported, top_level, true);
            }
            "function_declaration" | "generator_function_declaration" | "function_signature" => {
                self.function(node, prefix, exported, ambient);
            }
            "class_declaration" | "abstract_class_declaration" => {
                self.class(node, prefix, exported, ambient, false);
            }
            "struct_declaration" => {
                self.class(node, prefix, exported, ambient, true);
            }
            "internal_module" => self.namespace(node, prefix, ambient),
            "expression_statement" => {
                if let Some(namespace) = wrapped_namespace(node) {
                    self.namespace(namespace, prefix, ambient);
                }
            }
            "interface_declaration" => {
                self.interface(node, prefix);
            }
            "enum_declaration" => {
                self.enum_decl(node, prefix);
            }
            "type_alias_declaration" => {
                self.alias(node, prefix);
            }
            "lexical_declaration" | "variable_declaration" => {
                self.variables(node, prefix, exported);
            }
            _ => {}
        }
    }

    fn export(&mut self, node: Node<'_>, prefix: &str, ambient: bool) {
        let is_default = has_child(node, "default");
        let is_type_only = has_child(node, "type");

        if let Some(decl) = node.child_by_field_name("declaration") {
            self.exported_declaration(decl, prefix, is_default, ambient);
            return;
        }
        if let Some(value) = node.child_by_field_name("value") {
            self.export_default_value(value, prefix, ambient);
            return;
        }
        if let Some(source_node) = node.child_by_field_name("source") {
            let specifier = name_text(source_node, self.source).into_owned();
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                match child.kind() {
                    "export_clause" => {
                        self.reexport_clause(child, &specifier, prefix, is_type_only);
                    }
                    "namespace_export" => {
                        self.reexport_namespace(child, &specifier, is_type_only);
                    }
                    _ => {}
                }
            }
            if prefix.is_empty() && has_child(node, "*") {
                self.decls.star_exports.push(StarExport {
                    specifier,
                    is_type_only,
                    span: self.span(node),
                });
            }
            return;
        }
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if child.kind() == "export_clause" {
                self.local_export_clause(child, prefix, is_type_only);
            }
        }
    }

    fn exported_declaration(
        &mut self,
        decl: Node<'_>,
        prefix: &str,
        is_default: bool,
        ambient: bool,
    ) {
        let mut name = declaration_name(decl, self.source);
        if name.is_empty() && is_default {
            name = "default".into();
        }
        match decl.kind() {
            "ambient_declaration" => {
                for child in decl.named_children(&mut decl.walk()) {
                    self.exported_declaration(child, prefix, is_default, true);
                }
            }
            "function_declaration" | "generator_function_declaration" | "function_signature" => {
                self.function(decl, prefix, true, ambient);
                self.push_local_export(decl, &name, prefix, EcmaSymbolKind::Function, is_default);
            }
            "class" | "class_declaration" | "abstract_class_declaration" => {
                self.class(decl, prefix, true, ambient, false);
                self.push_local_export(decl, &name, prefix, EcmaSymbolKind::Class, is_default);
            }
            "struct_declaration" => {
                self.class(decl, prefix, true, ambient, true);
                self.push_local_export(decl, &name, prefix, EcmaSymbolKind::Class, is_default);
            }
            "interface_declaration" => {
                self.interface(decl, prefix);
                self.push_local_export(decl, &name, prefix, EcmaSymbolKind::Interface, is_default);
            }
            "enum_declaration" => {
                self.enum_decl(decl, prefix);
                self.push_local_export(decl, &name, prefix, EcmaSymbolKind::Enum, is_default);
            }
            "type_alias_declaration" => {
                self.alias(decl, prefix);
                self.push_local_export(decl, &name, prefix, EcmaSymbolKind::TypeAlias, is_default);
            }
            "internal_module" => {
                self.namespace(decl, prefix, ambient);
                self.push_local_export(decl, &name, prefix, EcmaSymbolKind::Namespace, is_default);
            }
            _ => {
                self.statement(decl, prefix, true, false, ambient);
            }
        }
    }

    fn export_default_value(&mut self, value: Node<'_>, prefix: &str, ambient: bool) {
        if !prefix.is_empty() {
            return;
        }
        match value.kind() {
            "internal_module"
            | "class"
            | "class_declaration"
            | "abstract_class_declaration"
            | "struct_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "type_alias_declaration"
            | "function_declaration"
            | "generator_function_declaration"
            | "function_signature" => {
                self.exported_declaration(value, prefix, true, ambient);
            }
            "arrow_function" | "function_expression" | "generator_function" => {
                let name = "default";
                let path = join_path(prefix, name);
                self.decls
                    .functions
                    .push(self.value_function(value, &path, name, true, true));
                self.decls.exports.push(ExportDecl {
                    exported_name: "default".into(),
                    source: ExportSource::Local(path),
                    is_type_only: false,
                    kind: EcmaSymbolKind::Function,
                    span: self.span(value),
                });
            }
            _ => {
                if value.kind() == "identifier" {
                    self.decls.default_identifier = Some(self.text(value).into());
                }
                self.decls.variables.push(VariableDecl {
                    path: "default".into(),
                    span: self.span(value),
                    namespace_body: None,
                    receiver: self.receiver_hint(None, Some(value)),
                });
                self.push_local_export(value, "default", prefix, EcmaSymbolKind::Variable, true);
            }
        }
    }

    fn push_local_export(
        &mut self,
        node: Node<'_>,
        name: &str,
        prefix: &str,
        kind: EcmaSymbolKind,
        is_default: bool,
    ) {
        if name.is_empty() || !prefix.is_empty() {
            return;
        }
        let local = join_path(prefix, name);
        self.decls.exports.push(ExportDecl {
            exported_name: if is_default { "default" } else { name }.into(),
            source: ExportSource::Local(local),
            is_type_only: matches!(kind, EcmaSymbolKind::TypeAlias | EcmaSymbolKind::Interface),
            kind,
            span: self.span(node),
        });
    }

    fn local_export_clause(&mut self, clause: Node<'_>, prefix: &str, is_type_only: bool) {
        if !prefix.is_empty() {
            return;
        }
        let mut cursor = clause.walk();
        for specifier in clause.named_children(&mut cursor) {
            if specifier.kind() != "export_specifier" {
                continue;
            }
            let Some(name) = specifier.child_by_field_name("name") else {
                continue;
            };
            let name = name_text(name, self.source);
            let alias = specifier
                .child_by_field_name("alias")
                .map(|n| name_text(n, self.source))
                .unwrap_or_else(|| name.clone());
            self.decls.exports.push(ExportDecl {
                exported_name: alias.into(),
                source: ExportSource::Local(join_path(prefix, &name)),
                is_type_only: is_type_only || has_child(specifier, "type"),
                kind: EcmaSymbolKind::Variable,
                span: self.span(specifier),
            });
        }
    }

    fn reexport_clause(
        &mut self,
        clause: Node<'_>,
        specifier: &str,
        prefix: &str,
        is_type_only: bool,
    ) {
        if !prefix.is_empty() {
            return;
        }
        let mut cursor = clause.walk();
        for export_specifier in clause.named_children(&mut cursor) {
            if export_specifier.kind() != "export_specifier" {
                continue;
            }
            let Some(name) = export_specifier.child_by_field_name("name") else {
                continue;
            };
            let name = name_text(name, self.source);
            let alias = export_specifier
                .child_by_field_name("alias")
                .map(|n| name_text(n, self.source))
                .unwrap_or_else(|| name.clone());
            self.decls.exports.push(ExportDecl {
                exported_name: alias.into(),
                source: ExportSource::Reexport {
                    specifier: specifier.into(),
                    imported_name: name.into(),
                },
                is_type_only: is_type_only || has_child(export_specifier, "type"),
                kind: EcmaSymbolKind::Variable,
                span: self.span(export_specifier),
            });
        }
    }

    fn reexport_namespace(
        &mut self,
        namespace_export: Node<'_>,
        specifier: &str,
        is_type_only: bool,
    ) {
        let mut cursor = namespace_export.walk();
        for child in namespace_export.named_children(&mut cursor) {
            if matches!(child.kind(), "identifier" | "string") {
                self.decls.exports.push(ExportDecl {
                    exported_name: name_text(child, self.source).into_owned(),
                    source: ExportSource::ReexportNamespace {
                        specifier: specifier.into(),
                    },
                    is_type_only,
                    kind: EcmaSymbolKind::Namespace,
                    span: self.span(namespace_export),
                });
            }
        }
    }

    fn import(&mut self, node: Node<'_>) {
        let Some(source_node) = node.child_by_field_name("source") else {
            return;
        };
        let specifier = name_text(source_node, self.source).into_owned();
        let is_type_only = has_child(node, "type");
        let mut clauses = Vec::new();
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if child.kind() != "import_clause" {
                continue;
            }
            let mut clause_cursor = child.walk();
            for clause in child.named_children(&mut clause_cursor) {
                clauses.push(clause);
            }
        }
        if clauses.is_empty() {
            self.decls.imports.push(ImportDecl {
                local_name: String::new(),
                specifier,
                imported_name: None,
                kind: EcmaImportKind::SideEffect,
                is_type_only,
                span: self.span(node),
            });
            return;
        }
        for clause in clauses {
            match clause.kind() {
                "identifier" => self.decls.imports.push(ImportDecl {
                    local_name: self.text(clause).into(),
                    specifier: specifier.clone(),
                    imported_name: None,
                    kind: EcmaImportKind::Default,
                    is_type_only,
                    span: self.span(clause),
                }),
                "namespace_import" => {
                    let Some(local) = clause
                        .named_children(&mut clause.walk())
                        .find(|child| child.kind() == "identifier")
                    else {
                        continue;
                    };
                    self.decls.imports.push(ImportDecl {
                        local_name: self.text(local).into(),
                        specifier: specifier.clone(),
                        imported_name: None,
                        kind: EcmaImportKind::Namespace,
                        is_type_only,
                        span: self.span(clause),
                    });
                }
                "named_imports" => {
                    let mut named_cursor = clause.walk();
                    for specifier_node in clause.named_children(&mut named_cursor) {
                        if specifier_node.kind() != "import_specifier" {
                            continue;
                        }
                        let Some(name) = specifier_node.child_by_field_name("name") else {
                            continue;
                        };
                        let name = name_text(name, self.source);
                        let alias = specifier_node
                            .child_by_field_name("alias")
                            .map(|n| name_text(n, self.source))
                            .unwrap_or_else(|| name.clone());
                        self.decls.imports.push(ImportDecl {
                            local_name: alias.into(),
                            specifier: specifier.clone(),
                            imported_name: Some(name.into()),
                            kind: EcmaImportKind::Named,
                            is_type_only: is_type_only || has_child(specifier_node, "type"),
                            span: self.span(specifier_node),
                        });
                    }
                }
                _ => {}
            }
        }
    }

    fn function(&mut self, node: Node<'_>, prefix: &str, exported: bool, ambient: bool) {
        let name_node = node.child_by_field_name("name");
        let name = name_node.map(|n| self.text(n)).unwrap_or("default");
        let path = join_path(prefix, name);
        let body = node.child_by_field_name("body");
        let is_native = self.is_native(node, name_node);
        let is_defined = body.is_some() && !ambient && !is_native;
        let (is_async, is_generator) = callable_flags(node);
        self.decls.functions.push(FnDecl {
            path,
            name: name.into(),
            kind: EcmaFunctionKind::Function,
            start_byte: node.start_byte(),
            span: self.span(node),
            is_native,
            is_async,
            is_generator,
            is_defined,
            is_exported: exported,
            params: self.params(node),
            is_static: false,
            namespace_body: if exported {
                None
            } else {
                enclosing_namespaces(node)
                    .next()
                    .map(|body| body.start_byte())
            },
            is_getter: false,
            is_setter: false,
        });
    }

    fn class(
        &mut self,
        node: Node<'_>,
        prefix: &str,
        exported: bool,
        ambient: bool,
        is_component: bool,
    ) {
        let mut class = self.class_declaration(node, prefix, exported, ambient, is_component);
        if !exported {
            class.namespace_body = enclosing_namespaces(node)
                .next()
                .map(|body| body.start_byte());
        }
        self.decls.classes.push(class);
    }

    fn class_declaration(
        &self,
        node: Node<'_>,
        prefix: &str,
        exported: bool,
        ambient: bool,
        is_component: bool,
    ) -> ClassDecl {
        let name = node
            .child_by_field_name("name")
            .map(|n| self.text(n))
            .unwrap_or("default");
        let path = join_path(prefix, name);
        let (base, implements) = self.class_heritage(node);
        let mut methods = Vec::new();
        let mut static_fields = Vec::new();
        if let Some(body) = node.child_by_field_name("body") {
            let mut cursor = body.walk();
            for child in body.named_children(&mut cursor) {
                match child.kind() {
                    "method_definition" | "method_signature" | "abstract_method_signature" => {
                        if let Some(mut method) = self.method(child, &path, ambient) {
                            method.is_exported = exported;
                            methods.push(method);
                        }
                    }
                    "public_field_definition" => {
                        if let Some(mut field) = self.field_function(child, &path) {
                            field.is_exported = exported;
                            methods.push(field);
                        } else if has_child(child, "static")
                            && child.child_by_field_name("value").is_some()
                        {
                            if let Some(name) = child.child_by_field_name("name").filter(|name| {
                                matches!(name.kind(), "property_identifier" | "string")
                            }) {
                                static_fields.push((
                                    name_text(name, self.source).into_owned(),
                                    self.span(name),
                                ));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        ClassDecl {
            path,
            name: name.into(),
            start_byte: node.start_byte(),
            namespace_body: None,
            span: self.span(node),
            is_component,
            base,
            implements,
            methods,
            static_fields,
        }
    }

    fn method(&self, node: Node<'_>, class_path: &str, ambient: bool) -> Option<FnDecl> {
        let name_node = node.child_by_field_name("name")?;
        let name = name_text(name_node, self.source);
        if name.is_empty() || name_node.kind() == "private_property_identifier" {
            return None;
        }
        let body = node.child_by_field_name("body");
        let is_native = self.is_native(node, Some(name_node));
        let is_static = has_child(node, "static");
        let (is_async, is_generator) = callable_flags(node);
        let is_defined = body.is_some() && !ambient && !is_native;
        let is_getter = has_child(node, "get");
        let is_setter = has_child(node, "set");
        let kind = if !is_static && !is_getter && !is_setter && name == "constructor" {
            EcmaFunctionKind::Constructor
        } else {
            EcmaFunctionKind::Method
        };
        Some(FnDecl {
            path: format!("{class_path}.{name}"),
            name: name.into(),
            kind,
            start_byte: node.start_byte(),
            span: self.span(node),
            is_native,
            is_async,
            is_generator,
            is_defined,
            is_exported: true,
            params: self.params(node),
            is_static,
            namespace_body: None,
            is_getter,
            is_setter,
        })
    }

    fn field_function(&self, node: Node<'_>, class_path: &str) -> Option<FnDecl> {
        let name_node = node.child_by_field_name("name")?;
        let name = name_text(name_node, self.source);
        let value = node.child_by_field_name("value")?;
        if !matches!(
            value.kind(),
            "arrow_function" | "function_expression" | "generator_function"
        ) {
            return None;
        }
        let path = format!("{class_path}.{name}");
        let mut decl = self.value_function(value, &path, &name, true, false);
        decl.is_static = node
            .children(&mut node.walk())
            .take_while(|child| child.start_byte() < name_node.start_byte())
            .any(|child| child.kind() == "static");
        Some(decl)
    }

    fn value_function(
        &self,
        value: Node<'_>,
        path: &str,
        name: &str,
        is_exported: bool,
        is_default: bool,
    ) -> FnDecl {
        let body = value.child_by_field_name("body");
        let is_native = self.is_native(value, None);
        let (is_async, is_generator) = callable_flags(value);
        FnDecl {
            path: path.into(),
            name: if is_default { "default" } else { name }.into(),
            kind: EcmaFunctionKind::Closure,
            start_byte: value.start_byte(),
            span: self.span(value),
            is_native,
            is_async,
            is_generator,
            is_defined: body.is_some() && !is_native,
            is_exported,
            params: self.params(value),
            is_static: false,
            namespace_body: None,
            is_getter: false,
            is_setter: false,
        }
    }

    fn namespace(&mut self, node: Node<'_>, prefix: &str, ambient: bool) {
        let name = node
            .child_by_field_name("name")
            .map(|n| self.text(n))
            .unwrap_or("");
        if name.is_empty() {
            return;
        }
        let path = join_path(prefix, name);
        self.decls.namespaces.push(path.clone());
        if let Some(body) = node.child_by_field_name("body") {
            self.statements(body, &format!("{path}."), ambient, false, ambient);
        }
    }

    fn interface(&mut self, node: Node<'_>, prefix: &str) {
        let name = node
            .child_by_field_name("name")
            .map(|n| self.text(n))
            .unwrap_or("");
        if name.is_empty() {
            return;
        }
        let heading = self.text(node);
        let extends = heading
            .split("extends")
            .nth(1)
            .map(|rest| {
                rest.split('{')
                    .next()
                    .unwrap_or("")
                    .split(',')
                    .map(|part| part.trim().to_owned())
                    .filter(|part| !part.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        self.decls.interfaces.push(InterfaceDecl {
            path: join_path(prefix, name),
            name: name.into(),
            span: self.span(node),
            extends,
        });
    }

    fn enum_decl(&mut self, node: Node<'_>, prefix: &str) {
        let name = node
            .child_by_field_name("name")
            .map(|n| self.text(n))
            .unwrap_or("");
        if name.is_empty() {
            return;
        }
        self.decls.enums.push(EnumDecl {
            path: join_path(prefix, name),
            name: name.into(),
            span: self.span(node),
        });
    }

    fn alias(&mut self, node: Node<'_>, prefix: &str) {
        let name = node
            .child_by_field_name("name")
            .map(|n| self.text(n))
            .unwrap_or("");
        if name.is_empty() {
            return;
        }
        self.decls.aliases.push(AliasDecl {
            path: join_path(prefix, name),
            name: name.into(),
            span: self.span(node),
        });
    }

    fn variables(&mut self, node: Node<'_>, prefix: &str, exported: bool) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if child.kind() != "variable_declarator" {
                continue;
            }
            let Some(name_node) = child.child_by_field_name("name") else {
                continue;
            };
            if name_node.kind() != "identifier" {
                continue;
            }
            let name = self.text(name_node);
            let path = join_path(prefix, name);
            let value = child.child_by_field_name("value");
            let namespace_body = (!exported)
                .then(|| {
                    enclosing_namespaces(node)
                        .next()
                        .map(|scope| scope.start_byte())
                })
                .flatten();
            self.decls.variables.push(VariableDecl {
                path: path.clone(),
                span: self.span(name_node),
                namespace_body,
                receiver: self.receiver_hint(child.child_by_field_name("type"), value),
            });
            let closure = value.filter(|value| {
                matches!(
                    value.kind(),
                    "arrow_function" | "function_expression" | "generator_function"
                )
            });
            if let Some(value) = closure.filter(|_| namespace_body.is_none()) {
                self.decls
                    .functions
                    .push(self.value_function(value, &path, name, exported, false));
                if exported && prefix.is_empty() {
                    self.decls.exports.push(ExportDecl {
                        exported_name: name.into(),
                        source: ExportSource::Local(path),
                        is_type_only: false,
                        kind: EcmaSymbolKind::Function,
                        span: self.span(child),
                    });
                }
            } else if exported && prefix.is_empty() {
                self.decls.exports.push(ExportDecl {
                    exported_name: name.into(),
                    source: ExportSource::Local(join_path(prefix, name)),
                    is_type_only: false,
                    kind: EcmaSymbolKind::Variable,
                    span: self.span(child),
                });
            }
        }
    }

    fn receiver_hint(
        &self,
        annotation: Option<Node<'_>>,
        value: Option<Node<'_>>,
    ) -> Option<ReceiverHint> {
        if let Some(annotation) = annotation {
            return Some(ReceiverHint::Annotation(
                self.text(annotation).trim_start_matches(':').trim().into(),
            ));
        }
        let mut value = value?;
        while matches!(
            value.kind(),
            "parenthesized_expression"
                | "as_expression"
                | "satisfies_expression"
                | "non_null_expression"
        ) {
            value = value
                .named_children(&mut value.walk())
                .find(|child| !child.is_extra())?;
        }
        match value.kind() {
            "identifier" => Some(ReceiverHint::Alias(self.text(value).into())),
            "class" => Some(ReceiverHint::ClassExpression(value.start_byte())),
            "new_expression" => Some(ReceiverHint::Constructor(
                self.text(value.child_by_field_name("constructor")?).into(),
            )),
            _ => None,
        }
    }

    fn params(&self, node: Node<'_>) -> Vec<ParamDecl> {
        parameter_nodes(node)
            .into_iter()
            .map(|(param, name)| ParamDecl {
                name: name.map(|name| self.text(name).to_owned()),
                span: self.span(param),
            })
            .collect()
    }

    fn is_native(&self, node: Node<'_>, name: Option<Node<'_>>) -> bool {
        if native_before(self.source, self.native_ranges, node.start_byte()) {
            return true;
        }
        name.is_some_and(|name| {
            native_within(self.native_ranges, node.start_byte(), name.start_byte())
        })
    }

    fn class_heritage(&self, node: Node<'_>) -> (Option<String>, Vec<String>) {
        let Some(heritage) = node
            .named_children(&mut node.walk())
            .find(|child| child.kind() == "class_heritage")
        else {
            return (None, Vec::new());
        };
        let mut base = None;
        let mut implements = Vec::new();
        for clause in heritage.named_children(&mut heritage.walk()) {
            match clause.kind() {
                "extends_clause" => {
                    if let Some(value) = clause.child_by_field_name("value") {
                        let end = clause
                            .child_by_field_name("type_arguments")
                            .map_or(value.end_byte(), |args| args.end_byte());
                        base = self.source.get(value.start_byte()..end).map(str::to_owned);
                    }
                }
                "implements_clause" => implements.extend(
                    clause
                        .named_children(&mut clause.walk())
                        .filter(|node| !node.is_extra())
                        .map(|node| self.text(node).to_owned()),
                ),
                _ => {}
            }
        }
        (base, implements)
    }
}

pub(crate) fn wrapped_namespace(node: Node<'_>) -> Option<Node<'_>> {
    (node.kind() == "expression_statement")
        .then(|| {
            node.named_children(&mut node.walk())
                .find(|child| child.kind() == "internal_module")
        })
        .flatten()
}

fn has_child(node: Node<'_>, kind: &str) -> bool {
    node.children(&mut node.walk())
        .any(|child| child.kind() == kind)
}

pub(crate) fn callable_flags(node: Node<'_>) -> (bool, bool) {
    (
        has_child(node, "async"),
        node.kind().starts_with("generator_") || has_child(node, "*"),
    )
}

pub(crate) fn enclosing_namespaces(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    std::iter::successors(node.parent(), |node| node.parent())
        .filter(|node| node.kind() == "internal_module")
}

pub(crate) fn parameter_nodes(node: Node<'_>) -> Vec<(Node<'_>, Option<Node<'_>>)> {
    if let Some(param) = node.child_by_field_name("parameter") {
        return vec![(
            param,
            Some(param).filter(|param| param.kind() == "identifier"),
        )];
    }
    let Some(list) = node.child_by_field_name("parameters") else {
        return Vec::new();
    };
    list.named_children(&mut list.walk())
        .filter(|param| !param.is_extra())
        .filter_map(|param| {
            let name = parameter_pattern(param);
            if name.kind() == "this" {
                return None;
            }
            let name = match name.kind() {
                "identifier" => Some(name),
                "rest_pattern" => name
                    .named_child(0)
                    .filter(|child| child.kind() == "identifier"),
                _ => None,
            };
            Some((param, name))
        })
        .collect()
}

pub(crate) fn parameter_pattern(param: Node<'_>) -> Node<'_> {
    param
        .child_by_field_name("name")
        .or_else(|| param.child_by_field_name("pattern"))
        .unwrap_or(param)
}

fn declaration_name(decl: Node<'_>, source: &str) -> String {
    decl.child_by_field_name("name")
        .and_then(|node| node.utf8_text(source.as_bytes()).ok())
        .unwrap_or("")
        .to_owned()
}

fn join_path(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_owned()
    } else {
        format!("{prefix}{name}")
    }
}

pub(crate) fn name_text<'a>(node: Node<'_>, source: &'a str) -> Cow<'a, str> {
    let raw = node.utf8_text(source.as_bytes()).unwrap_or_default();
    if node.kind() != "string" {
        return Cow::Borrowed(raw);
    }
    let Some(value) = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
    else {
        return Cow::Borrowed(raw);
    };
    if !value.contains('\\') {
        return Cow::Borrowed(value);
    }
    decode_string_name(value).map_or(Cow::Borrowed(raw), Cow::Owned)
}

fn decode_string_name(value: &str) -> Option<String> {
    let mut chars = value.chars().peekable();
    let mut units = Vec::new();
    while let Some(ch) = chars.next() {
        let ch = if ch == '\\' {
            match chars.next()? {
                'b' => '\u{8}',
                'f' => '\u{c}',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'v' => '\u{b}',
                '0' => '\0',
                '\r' => {
                    chars.next_if_eq(&'\n');
                    continue;
                }
                '\n' | '\u{2028}' | '\u{2029}' => continue,
                'u' if chars.next_if_eq(&'{').is_some() => {
                    let mut code = 0u32;
                    while let Some(digit) = chars.next_if(|&ch| ch != '}') {
                        code = code.checked_mul(16)?.checked_add(digit.to_digit(16)?)?;
                    }
                    chars.next_if_eq(&'}')?;
                    char::from_u32(code)?
                }
                ch @ ('x' | 'u') => {
                    let digits = if ch == 'x' { 2 } else { 4 };
                    let mut unit = 0u16;
                    for _ in 0..digits {
                        unit = unit * 16 + chars.next()?.to_digit(16)? as u16;
                    }
                    units.push(unit);
                    continue;
                }
                other => other,
            }
        } else {
            ch
        };
        units.extend_from_slice(ch.encode_utf16(&mut [0; 2]));
    }
    String::from_utf16(&units).ok()
}
