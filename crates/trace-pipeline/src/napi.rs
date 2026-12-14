//! Match ECMA NAPI uses with configured OpenHarmony module registrations.

use crate::bridge_source::{
    callee_name, children, cxx_key, descendants, file_ids, literal, resolve_implementation,
    stable_local, text, SourceViews,
};
use std::collections::{BTreeMap, BTreeSet};
use trace_ecma::EcmaFacts;
use trace_ir::{CallSite, FileId, FlowConstraint, FnId, Function, Linkage, Program, Span, VarId};
use tree_sitter::Node;

#[derive(Debug)]
pub struct NapiBridge {
    pub ecma: FnId,
    pub cxx: FnId,
    pub ecma_key: String,
    pub cxx_key: String,
    pub registration: Span,
    pub module: String,
}

#[derive(Debug, Default)]
pub struct NapiLinks {
    pub bridges: Vec<NapiBridge>,
    pub diagnostics: Vec<String>,
}

type Methods = BTreeMap<String, Vec<Option<(FnId, Span)>>>;
type Calls<'a> = BTreeMap<(Span, &'a str), Vec<&'a CallSite>>;
type Copies = BTreeMap<VarId, Vec<VarId>>;

pub(crate) fn link_napi(cxx: &Program, facts: &EcmaFacts, views: &SourceViews) -> NapiLinks {
    let mut links = NapiLinks::default();
    if facts.napi_members.is_empty() {
        return links;
    }
    let units: BTreeSet<_> = cxx
        .symbols
        .call_sites
        .iter()
        .filter(|site| {
            !site.unevaluated && site.is_direct && is_napi_api(cxx, site, "napi_module_register")
        })
        .map(|site| site.tu.unwrap_or(site.span.file))
        .collect();
    let mut calls_by_unit = BTreeMap::<FileId, Calls<'_>>::new();
    for site in &cxx.symbols.call_sites {
        let unit = site.tu.unwrap_or(site.span.file);
        if units.contains(&unit) && !site.unevaluated && site.is_direct {
            calls_by_unit
                .entry(unit)
                .or_default()
                .entry((site.expansion_span.unwrap_or(site.span), callee_name(site)))
                .or_default()
                .push(site);
        }
    }
    let files = file_ids(cxx);
    let mut copies = Copies::new();
    for flow in &cxx.flow {
        if let FlowConstraint::Copy { dst, src } = *flow {
            copies.entry(src).or_default().push(dst);
        }
    }
    let mut registry = BTreeMap::<String, Vec<Methods>>::new();
    for (unit, calls) in calls_by_unit {
        let path = &cxx.symbols.files[unit.0 as usize].path;
        let Some((configured, parsed)) = views.unique_source(path).and_then(|source| {
            let parsed = source.parse().ok()?;
            Some((source, parsed))
        }) else {
            links.diagnostics.push(format!(
                "no unique configured NAPI source for {}",
                path.display()
            ));
            continue;
        };
        let position = |n| configured.position(&files, n);
        let root = parsed.tree.root_node();
        let source = parsed.source.as_ref();
        let definitions = Definitions::new(root, source, &calls, position);
        for (&id, definition) in &definitions.bodies {
            let registrar = cxx.symbols.function(id);
            for call in &definition.calls {
                if !is_napi_api(cxx, call.site, "napi_module_register") {
                    continue;
                }
                if let Some((module, initializer)) =
                    module_registration(root, call, registrar, cxx, source)
                {
                    let methods = resolve_implementation(cxx, registrar, unit, &initializer)
                        .1
                        .and_then(|init| {
                            definitions.methods(init, unit, cxx, source, position, &copies)
                        })
                        .unwrap_or_default();
                    registry.entry(module.to_owned()).or_default().push(methods);
                }
            }
        }
    }
    let root = trace_ir::canonicalize(&cxx.root);
    let members: BTreeMap<_, _> = facts.napi_members.iter().collect();
    for (&ecma, member) in members {
        let Some(modules) = registry.get(&member.module_name) else {
            continue;
        };
        let [module] = modules.as_slice() else {
            links
                .diagnostics
                .push(format!("ambiguous NAPI module {}", member.module_name));
            continue;
        };
        if module.is_empty() {
            links.diagnostics.push(format!(
                "no supported NAPI descriptors for {}",
                member.module_name
            ));
            continue;
        }
        let Some(entries) = module.get(&member.export_name) else {
            continue;
        };
        let Some(&(target, _)) = entries.iter().flatten().next() else {
            continue;
        };
        if entries
            .iter()
            .any(|entry| !matches!(entry, Some((id, _)) if *id == target))
        {
            links.diagnostics.push(format!(
                "ambiguous NAPI export {}.{}",
                member.module_name, member.export_name
            ));
            continue;
        }
        let Some(function) = facts.function(ecma) else {
            continue;
        };
        let positions: BTreeSet<_> = entries.iter().flatten().map(|&(_, span)| span).collect();
        for registration in positions {
            links.bridges.push(NapiBridge {
                ecma,
                cxx: target,
                ecma_key: function.symbol_key.clone(),
                cxx_key: cxx_key(cxx, &root, target),
                registration,
                module: member.module_name.clone(),
            });
        }
    }
    links.diagnostics.sort();
    links.diagnostics.dedup();
    links
}

struct IndexedCall<'tree, 'index> {
    node: Node<'tree>,
    site: &'index CallSite,
    name: String,
    args: Vec<Node<'tree>>,
}

struct Definition<'tree, 'index> {
    body: Node<'tree>,
    calls: Vec<IndexedCall<'tree, 'index>>,
}

struct Definitions<'tree, 'index> {
    bodies: BTreeMap<FnId, Definition<'tree, 'index>>,
}

impl<'tree, 'index> Definitions<'tree, 'index> {
    fn new(
        root: Node<'tree>,
        source: &str,
        calls: &Calls<'index>,
        position: impl Fn(Node<'tree>) -> Option<Span>,
    ) -> Self {
        let mut bodies = BTreeMap::new();
        let mut duplicates = BTreeSet::new();
        for function in descendants(root).filter(|node| node.kind() == "function_definition") {
            let Some(body) = function.child_by_field_name("body") else {
                continue;
            };
            let indexed: Vec<_> = descendants(body)
                .filter_map(|node| {
                    if node.kind() != "call_expression"
                        || enclosing_function(node) != Some(function)
                    {
                        return None;
                    }
                    let name = function_name(node.child_by_field_name("function")?, source)?;
                    let leaf = name.rsplit("::").next()?;
                    let [site] = calls.get(&(position(node)?, leaf))?.as_slice() else {
                        return None;
                    };
                    Some(IndexedCall {
                        node,
                        site,
                        name,
                        args: children(node.child_by_field_name("arguments")?),
                    })
                })
                .collect();
            let Some(first) = indexed.first() else {
                continue;
            };
            let id = first.site.caller;
            if indexed.iter().any(|call| call.site.caller != id) {
                continue;
            }
            if bodies
                .insert(
                    id,
                    Definition {
                        body,
                        calls: indexed,
                    },
                )
                .is_some()
            {
                duplicates.insert(id);
            }
        }
        bodies.retain(|id, _| !duplicates.contains(id));
        Self { bodies }
    }

    fn methods(
        &self,
        init: FnId,
        unit: FileId,
        cxx: &Program,
        source: &str,
        position: impl Fn(Node<'tree>) -> Option<Span>,
        copies: &Copies,
    ) -> Option<Methods> {
        let initializer = self.bodies.get(&init)?;
        let function = cxx.symbols.function(init);
        let &exports = function.params.get(1)?;
        let name = &cxx.symbols.variable(exports).name;
        if !descendants(initializer.body).any(|node| {
            node.kind() == "return_statement"
                && enclosing_function(node) == initializer.body.parent()
                && matches!(children(node).as_slice(), [value] if text(unwrap_parens(*value), source) == name)
                && stable_local(initializer.body, node, name, None, source)
        }) {
            return None;
        }
        let mut bodies = BTreeSet::from([init]);
        for call in &initializer.calls {
            if call.args.len() == 2 && forwards_parameters(cxx, initializer, call, source) {
                let helper = call
                    .site
                    .callee_fn_id
                    .filter(|id| self.bodies.contains_key(id))
                    .or_else(|| resolve_implementation(cxx, function, unit, &call.name).1);
                if let Some(helper) = helper {
                    bodies.insert(helper);
                }
            }
        }
        let mut methods = Methods::new();
        for id in bodies {
            let Some(definition) = self.bodies.get(&id) else {
                continue;
            };
            let function = cxx.symbols.function(id);
            let Some(&exports) = function.params.get(1) else {
                continue;
            };
            let aliases = export_aliases(exports, copies);
            for call in &definition.calls {
                let api = call.name.trim_start_matches("::");
                if !matches!(
                    api,
                    "napi_define_properties"
                        | "napi_set_named_property"
                        | "napi_set_property"
                        | "napi_delete_property"
                ) || !is_napi_api(cxx, call.site, api)
                {
                    continue;
                }
                let entries = match api {
                    "napi_define_properties" => {
                        if !forwards_parameters(cxx, definition, call, source) {
                            if writes_exports(call.site, &aliases) {
                                return None;
                            }
                            continue;
                        }
                        descriptor_table(definition.body, call, source)?
                    }
                    _ if !writes_exports(call.site, &aliases) => continue,
                    "napi_set_named_property" => {
                        if let Some(name) = call
                            .args
                            .get(2)
                            .and_then(|node| literal(unwrap_parens(*node), source))
                        {
                            methods.entry(name.to_owned()).or_default().push(None);
                            continue;
                        }
                        return None;
                    }
                    "napi_set_property" | "napi_delete_property" => {
                        return None;
                    }
                    _ => continue,
                };
                for entry in entries {
                    let (name, target) = descriptor(entry, source)?;
                    let found = target.and_then(|target| {
                        if local_binding(cxx, function, &target) {
                            return None;
                        }
                        let target = resolve_implementation(cxx, function, unit, &target).1?;
                        Some((target, position(entry)?))
                    });
                    methods.entry(name.to_owned()).or_default().push(found);
                }
            }
        }
        Some(methods)
    }
}

fn is_napi_api(program: &Program, site: &CallSite, name: &str) -> bool {
    site.callee_fn_id
        .and_then(|id| program.symbols.function_by_id(id))
        .is_some_and(|target| target.name == name && target.linkage == Linkage::External)
}

fn export_aliases(exports: VarId, copies: &Copies) -> BTreeSet<VarId> {
    let mut aliases = BTreeSet::new();
    let mut pending = vec![exports];
    while let Some(var) = pending.pop() {
        if aliases.insert(var) {
            pending.extend(copies.get(&var).into_iter().flatten().copied());
        }
    }
    aliases
}

fn writes_exports(site: &CallSite, aliases: &BTreeSet<VarId>) -> bool {
    let mut objects = site.var_args.iter().filter(|(pos, _)| *pos == 1).peekable();
    objects.peek().is_none() || objects.any(|(_, var)| aliases.contains(var))
}

fn enclosing_function(node: Node<'_>) -> Option<Node<'_>> {
    std::iter::successors(node.parent(), |parent| parent.parent())
        .find(|parent| matches!(parent.kind(), "function_definition" | "lambda_expression"))
}

fn enclosing_namespace(node: Node<'_>, source: &str) -> String {
    let mut parts: Vec<_> = std::iter::successors(node.parent(), |parent| parent.parent())
        .filter(|parent| parent.kind() == "namespace_definition")
        .map(|parent| {
            parent
                .child_by_field_name("name")
                .map_or("(anonymous)", |name| text(name, source))
        })
        .collect();
    parts.reverse();
    parts
        .join("::")
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect()
}

fn module_registration<'src>(
    root: Node<'_>,
    call: &IndexedCall<'_, '_>,
    registrar: &Function,
    cxx: &Program,
    source: &'src str,
) -> Option<(&'src str, String)> {
    let [arg] = call.args.as_slice() else {
        return None;
    };
    let name_node = address_argument(*arg, source)?;
    if name_node.kind() != "identifier" {
        return None;
    }
    let name = text(name_node, source);
    if local_binding(cxx, registrar, name) {
        return None;
    }
    let scope = enclosing_namespace(call.node, source);
    let mut records = descendants(root).filter_map(|node| {
        if node.kind() != "declaration"
            || enclosing_function(node).is_some()
            || enclosing_namespace(node, source) != scope
            || text(node.child_by_field_name("type")?, source) != "napi_module"
            || !children(node)
                .iter()
                .any(|&child| text(child, source) == "static")
        {
            return None;
        }
        initialized(node, name, source, false)
    });
    let (declared_name, values) = records.next()?;
    if records.next().is_some()
        || descendants(root).any(|part| {
            part.kind() == "identifier"
                && text(part, source) == name
                && part != declared_name
                && part != name_node
                && (scope.is_empty() || {
                    let containing = enclosing_namespace(part, source);
                    containing == scope
                        || containing
                            .strip_prefix(&scope)
                            .is_some_and(|tail| tail.starts_with("::"))
                })
        })
    {
        return None;
    }
    let module = literal(
        unwrap_parens(field(values, ".nm_modname", 4, source)?),
        source,
    )?;
    let init = field(values, ".nm_register_func", 3, source)?;
    Some((module, callback_name(init, source)?))
}

fn forwards_parameters(
    cxx: &Program,
    definition: &Definition<'_, '_>,
    call: &IndexedCall<'_, '_>,
    source: &str,
) -> bool {
    let params = &cxx.symbols.function(call.site.caller).params;
    if let [_, exports] = params.as_slice() {
        params.iter().enumerate().all(|(pos, param)| {
            call.args
                .get(pos)
                .is_some_and(|arg| unwrap_parens(*arg).kind() == "identifier")
                && call.site.var_args.contains(&(pos as u32, *param))
        }) && stable_local(
            definition.body,
            call.node,
            &cxx.symbols.variable(*exports).name,
            None,
            source,
        )
    } else {
        false
    }
}

fn local_binding(cxx: &Program, function: &Function, name: &str) -> bool {
    !name.contains("::")
        && function
            .params
            .iter()
            .chain(&function.locals)
            .any(|&var| cxx.symbols.variable(var).name == name)
}

fn descriptor_table<'tree>(
    body: Node<'tree>,
    call: &IndexedCall<'tree, '_>,
    source: &str,
) -> Option<Vec<Node<'tree>>> {
    let [_, _, count, arg] = call.args.as_slice() else {
        return None;
    };
    if arg.kind() != "identifier" {
        return None;
    }
    let name = text(*arg, source);
    let mut tables = children(body).into_iter().filter_map(|node| {
        if node.start_byte() >= call.node.start_byte()
            || node.kind() != "declaration"
            || text(node.child_by_field_name("type")?, source) != "napi_property_descriptor"
        {
            return None;
        }
        initialized(node, name, source, true)
    });
    let (declared_name, values) = tables.next()?;
    if tables.next().is_some()
        || descendants(body).any(|part| {
            part.start_byte() < call.node.start_byte()
                && part != declared_name
                && part.kind() == "identifier"
                && text(part, source) == name
        })
    {
        return None;
    }
    let entries = children(values);
    let count = unwrap_parens(*count);
    let size = if count.kind() == "number_literal" {
        text(count, source).parse::<usize>().ok()?
    } else {
        let count: String = text(count, source)
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let prefix = format!("sizeof({name})/");
        let denominator = count.strip_prefix(&prefix)?;
        if denominator != "sizeof(napi_property_descriptor)"
            && denominator != format!("sizeof({name}[0])")
            && denominator != format!("sizeof(*{name})")
        {
            return None;
        }
        entries.len()
    };
    (size <= entries.len()).then(|| entries.into_iter().take(size).collect())
}

fn initialized<'tree>(
    node: Node<'tree>,
    name: &str,
    source: &str,
    array: bool,
) -> Option<(Node<'tree>, Node<'tree>)> {
    let init = node.child_by_field_name("declarator")?;
    let mut id = init.child_by_field_name("declarator")?;
    if array {
        if id.kind() != "array_declarator" || id.child_by_field_name("size").is_some() {
            return None;
        }
        id = id.child_by_field_name("declarator")?;
    }
    let values = init.child_by_field_name("value")?;
    (id.kind() == "identifier"
        && text(id, source) == name
        && values.kind() == "initializer_list"
        && !values.has_error())
    .then_some((id, values))
}

fn descriptor<'src>(node: Node<'_>, source: &'src str) -> Option<(&'src str, Option<String>)> {
    if node.kind() != "initializer_list" {
        return None;
    }
    let name = literal(unwrap_parens(field(node, ".utf8name", 0, source)?), source)?;
    let method = field(node, ".method", 2, source).and_then(|node| callback_name(node, source));
    Some((name, method))
}

fn field<'tree>(node: Node<'tree>, name: &str, index: usize, source: &str) -> Option<Node<'tree>> {
    let entries = children(node);
    if entries.iter().any(|node| node.kind() == "initializer_pair") {
        entries.into_iter().find_map(|part| {
            let designator = part.child_by_field_name("designator")?;
            let designator = text(designator, source);
            (designator.starts_with('.') && designator[1..].trim() == &name[1..])
                .then(|| part.child_by_field_name("value"))
                .flatten()
        })
    } else {
        entries.get(index).copied()
    }
}

fn unwrap_parens(mut node: Node<'_>) -> Node<'_> {
    while node.kind() == "parenthesized_expression" {
        let Some(inner) = children(node).first().copied() else {
            break;
        };
        node = inner;
    }
    node
}

fn address_argument<'tree>(node: Node<'tree>, source: &str) -> Option<Node<'tree>> {
    let node = unwrap_parens(node);
    if node.kind() != "pointer_expression" || !text(node, source).starts_with('&') {
        return None;
    }
    node.child_by_field_name("argument").map(unwrap_parens)
}

fn callback_name(node: Node<'_>, source: &str) -> Option<String> {
    let node = unwrap_parens(node);
    function_name(address_argument(node, source).unwrap_or(node), source)
}

fn function_name(node: Node<'_>, source: &str) -> Option<String> {
    if !matches!(node.kind(), "identifier" | "qualified_identifier") {
        return None;
    }
    let name = text(node, source)
        .split("::")
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("::");
    (!name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b':')))
    .then_some(name)
}
