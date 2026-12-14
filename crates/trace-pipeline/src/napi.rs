//! Match ECMA NAPI uses with configured OpenHarmony module registrations.

use crate::bridge_source::{
    callee_name, children, descendants, file_ids, is_std_array, literal, resolve_implementation,
    shared_library_owners, stable_local, text, SourceViews,
};
use crate::bridges::{Methods, NapiMember, NapiRegistrations};
use std::collections::{BTreeMap, BTreeSet};
use trace_ecma::EcmaFacts;
use trace_ir::{
    CallSite, FileId, FlowConstraint, FnId, Function, Linkage, Program, Span, TargetId, VarId,
};
use tree_sitter::Node;

const NODE_MODEL: &str = "node-module-v1";
const NODE_ENTRY_POINT: &str = "napi_register_module_v1";
const PROPERTY_APIS: &[&str] = &[
    "napi_define_properties",
    "napi_set_named_property",
    "napi_set_property",
    "napi_delete_property",
];

pub(crate) const HEADER_MACROS: &[trace_preproc::MissingHeaderMacro] = &[
    trace_preproc::MissingHeaderMacro {
        header: "node_api.h",
        language: trace_preproc::Language::Cpp,
        name: "NAPI_MODULE",
        params: &["name", "init"],
        replacement: r#"extern "C" napi_value napi_register_module_v1(napi_env env, napi_value exports) { return init(env, exports); }"#,
        model: NODE_MODEL,
    },
];

type Calls<'a> = BTreeMap<(Span, &'a str), Vec<&'a CallSite>>;
type Copies = BTreeMap<VarId, Vec<VarId>>;

pub(crate) fn members(facts: &EcmaFacts) -> Vec<NapiMember> {
    let mut members: Vec<_> = facts
        .napi_members
        .iter()
        .filter_map(|(&id, member)| {
            Some(NapiMember {
                function: id,
                symbol_key: facts.function(id)?.symbol_key.clone(),
                module: member.module_name.clone(),
                name: member.export_name.clone(),
            })
        })
        .collect();
    members.sort_by_key(|member| member.function);
    members
}

pub(crate) fn extract(cxx: &Program, views: &SourceViews) -> NapiRegistrations {
    let mut registrations = NapiRegistrations {
        binders: Some(0),
        ..Default::default()
    };
    // Carry modeled invocations into both source and offline catalog diagnostics.
    for diagnostic in &cxx.diagnostics {
        if diagnostic.stage == "preprocess" && diagnostic.message.starts_with(NODE_MODEL) {
            if let Some(file) = diagnostic.file {
                let path = &cxx.symbols.files[file.0 as usize].path;
                registrations.diagnostics.push(format!(
                    "{}:{}: {}",
                    path.display(),
                    diagnostic.line,
                    diagnostic.message
                ));
            }
        }
    }
    // An entry point can establish a competing module even if its body has
    // no indexable initializer call.
    let mut node_entries: BTreeMap<_, _> = cxx
        .symbols
        .functions
        .iter()
        .filter(|registrar| registrar.is_defined && is_node_entry_point(registrar))
        .map(|registrar| {
            (
                registrar.id,
                (registrar.tu.unwrap_or(registrar.file), registrar.target),
            )
        })
        .collect();
    let units: BTreeSet<_> = cxx
        .symbols
        .call_sites
        .iter()
        .filter(|site| {
            !site.unevaluated
                && site.is_direct
                && (is_napi_api(cxx, site, "napi_module_register")
                    || is_node_entry_point(cxx.symbols.function(site.caller)))
        })
        .map(|site| site.tu.unwrap_or(site.span.file))
        .chain(node_entries.values().map(|&(unit, _)| unit))
        .collect();
    let mut calls_by_unit: BTreeMap<(FileId, Option<TargetId>), Calls<'_>> = node_entries
        .values()
        .map(|&key| (key, Calls::new()))
        .collect();
    for site in &cxx.symbols.call_sites {
        let unit = site.tu.unwrap_or(site.span.file);
        if units.contains(&unit)
            && !site.unevaluated
            && (site.is_direct
                || (site.callee_var.is_none()
                    && PROPERTY_APIS.contains(&site.callee_name.as_str().trim_start_matches("::"))))
        {
            calls_by_unit
                .entry((unit, cxx.symbols.function(site.caller).target))
                .or_default()
                .entry((site.expansion_span.unwrap_or(site.span), callee_name(site)))
                .or_default()
                .push(site);
        }
    }
    if calls_by_unit.is_empty() {
        return registrations;
    }
    // GN can index a source set both on its own and in the shared library
    // that links it. Prefer the library scope when both copies are available.
    let owners = shared_library_owners(cxx);
    let redundant: BTreeSet<_> = calls_by_unit
        .keys()
        .filter_map(|&(file, target)| {
            let owner = *owners.get(&target?)?;
            calls_by_unit
                .contains_key(&(file, Some(owner)))
                .then_some((file, target))
        })
        .collect();
    for key in &redundant {
        calls_by_unit.remove(key);
    }
    node_entries.retain(|_, key| !redundant.contains(key));
    let files = file_ids(cxx);
    // Follow registration locals and copies into shared storage.
    let functions: BTreeSet<_> = calls_by_unit
        .values()
        .flat_map(|calls| calls.values().flatten().map(|site| site.caller))
        .collect();
    let mut copies = Copies::new();
    for flow in &cxx.flow {
        if let FlowConstraint::Copy { dst, src } = *flow {
            if cxx
                .symbols
                .variable(dst)
                .fn_id
                .is_none_or(|id| functions.contains(&id))
            {
                copies.entry(src).or_default().push(dst);
            }
        }
    }
    let mut node_methods = BTreeMap::new();
    for ((unit, target), calls) in calls_by_unit {
        if calls.is_empty() {
            continue;
        }
        let path = &cxx.symbols.files[unit.0 as usize].path;
        let Some((configured, parsed)) = views.unique_source(path).and_then(|source| {
            let parsed = source.parse().ok()?;
            Some((source, parsed))
        }) else {
            registrations.diagnostics.push(format!(
                "no unique configured NAPI source for {}",
                path.display()
            ));
            continue;
        };
        let position = |n| configured.position(&files, n);
        let root = parsed.tree.root_node();
        let source = parsed.source.as_ref();
        let definitions = Definitions::new(root, source, unit, &calls, position);
        for (&id, definition) in &definitions.bodies {
            let registrar = cxx.symbols.function(id);
            if node_entries.get(&id) == Some(&(unit, target)) {
                if let Some(init) = exported_initializer(cxx, registrar, unit, definition, source) {
                    node_methods.insert(
                        id,
                        definitions
                            .methods(init, cxx, source, position, &copies)
                            .unwrap_or_default(),
                    );
                }
            }
            for call in &definition.calls {
                if !is_napi_api(cxx, call.site, "napi_module_register") {
                    continue;
                }
                *registrations.binders.get_or_insert(0) += 1;
                if let Some((module, initializer)) =
                    module_registration(root, call, registrar, cxx, source)
                {
                    let methods = resolve_implementation(cxx, registrar, unit, &initializer)
                        .1
                        .and_then(|init| definitions.methods(init, cxx, source, position, &copies))
                        .unwrap_or_default();
                    registrations
                        .modules
                        .entry(module.to_owned())
                        .or_default()
                        .push(methods);
                } else {
                    registrations.diagnostics.push(format!(
                        "unsupported napi_module_register at {}:{}",
                        path.display(),
                        call.site.span.line
                    ));
                }
            }
        }
    }
    for (id, (unit, _)) in node_entries {
        let registrar = cxx.symbols.function(id);
        let path = &cxx.symbols.files[unit.0 as usize].path;
        *registrations.binders.get_or_insert(0) += 1;
        let Some((module, inferred)) = module_identity(cxx, registrar, unit) else {
            registrations.diagnostics.push(format!(
                "no unique shared library for NAPI entry point in {}",
                path.display()
            ));
            continue;
        };
        if inferred {
            registrations.diagnostics.push(format!(
                "{}: inferred NAPI module {module} from GN shared library",
                path.display()
            ));
        }
        let methods = node_methods.remove(&id).unwrap_or_else(|| {
            registrations.diagnostics.push(format!(
                "unsupported NAPI initializer for {}",
                path.display()
            ));
            Methods::new()
        });
        registrations
            .modules
            .entry(module)
            .or_default()
            .push(methods);
    }
    let root = trace_ir::canonicalize(&cxx.root);
    let ids: BTreeSet<_> = registrations
        .modules
        .values()
        .flatten()
        .flat_map(|methods| methods.values().flatten().flatten().map(|&(id, _)| id))
        .collect();
    registrations.keys = ids
        .into_iter()
        .map(|id| (id, trace_db::native_bridge_key(cxx, &root, id)))
        .collect();
    registrations.diagnostics.sort();
    registrations.diagnostics.dedup();
    registrations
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
    unit: FileId,
    bodies: BTreeMap<FnId, Definition<'tree, 'index>>,
}

impl<'tree, 'index> Definitions<'tree, 'index> {
    fn new(
        root: Node<'tree>,
        source: &str,
        unit: FileId,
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
        Self { unit, bodies }
    }

    fn methods(
        &self,
        init: FnId,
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
            if call.site.is_direct
                && call.args.len() == 2
                && forwards_parameters(cxx, initializer, call, source)
            {
                let helper = call
                    .site
                    .callee_fn_id
                    .filter(|id| self.bodies.contains_key(id))
                    .or_else(|| resolve_implementation(cxx, function, self.unit, &call.name).1);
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
                if !PROPERTY_APIS.contains(&api) || !is_property_api(cxx, call.site, self.unit, api)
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
                        let target = resolve_implementation(cxx, function, self.unit, &target).1?;
                        Some((target, position(entry)?))
                    });
                    methods.entry(name.to_owned()).or_default().push(found);
                }
            }
        }
        Some(methods)
    }
}

/// The ABI erases the macro token. Prefer an actual link output.
fn module_identity(
    program: &Program,
    registrar: &Function,
    unit: FileId,
) -> Option<(String, bool)> {
    let mut owners = program.link_targets.iter().filter(|target| {
        registrar
            .target
            .map_or_else(|| target.sources.contains(&unit), |id| id == target.id)
    });
    let target = owners.next()?;
    if owners.next().is_some() {
        return None;
    }
    if let Some(name) = &target.shared_library_hint {
        let owns_source = target.sources.contains(&unit)
            || program.link_targets.iter().any(|source_set| {
                source_set.shared_library_owner == Some(target.id)
                    && source_set.sources.contains(&unit)
            });
        return owns_source.then(|| (name.clone(), true));
    }
    registrar.target?;
    if target.output_is_synthetic {
        return None;
    }
    let output = target.output.file_name()?.to_str()?;
    let name = if let Some(name) = output.strip_suffix(".node") {
        name
    } else {
        let stem = output.strip_suffix(".so")?;
        stem.strip_prefix("lib").unwrap_or(stem)
    };
    Some((name.to_owned(), false))
}

fn is_node_entry_point(function: &Function) -> bool {
    function.c_linkage
        && function.linkage == Linkage::External
        && function.name.rsplit("::").next() == Some(NODE_ENTRY_POINT)
}

fn exported_initializer(
    program: &Program,
    registrar: &Function,
    unit: FileId,
    definition: &Definition<'_, '_>,
    source: &str,
) -> Option<FnId> {
    let statements = children(definition.body);
    let [statement] = statements.as_slice() else {
        return None;
    };
    let [call] = definition.calls.as_slice() else {
        return None;
    };
    if statement.kind() != "return_statement"
        || !call.site.is_direct
        || children(*statement).as_slice() != [call.node]
        || call.args.len() != 2
        || !forwards_parameters(program, definition, call, source)
        || local_binding(program, registrar, &call.name)
    {
        return None;
    }
    resolve_implementation(program, registrar, unit, &call.name).1
}

fn is_napi_api(program: &Program, site: &CallSite, name: &str) -> bool {
    site.callee_fn_id
        .and_then(|id| program.symbols.function_by_id(id))
        .is_some_and(|target| target.name == name && target.linkage == Linkage::External)
}

fn is_property_api(program: &Program, site: &CallSite, unit: FileId, name: &str) -> bool {
    if site.callee_var.is_some() || site.callee_name.as_str().trim_start_matches("::") != name {
        return false;
    }
    if is_napi_api(program, site, name) {
        return true;
    }
    if site.callee_name.as_str().starts_with("::") {
        if site.callee_fn_id.is_some_and(|id| {
            let target = program.symbols.function(id);
            target.name != name && target.name != site.callee_name.as_str()
        }) {
            return false;
        }
        let target = program.symbols.function(site.caller).target;
        let candidates =
            program
                .symbols
                .resolve_function_candidates_in_target(name, Some(unit), target);
        return matches!(candidates.as_slice(), [id] if {
            let function = program.symbols.function(*id);
            function.name == name && function.linkage == Linkage::External
                && program.symbols.fallback_admits(*id, unit)
        });
    }
    if site.callee_fn_id.is_some() {
        return false;
    }
    // With missing headers the TU can have a bare, unbound call even when
    // the whole index contains the API prototype. Use the same scoped
    // resolver as the native graph. Require agreement with the indexed API.
    let callees = program
        .symbols
        .callees_in_tu(site, Some(&program.types), unit);
    let [id] = callees.as_slice() else {
        return false;
    };
    let target = program.symbols.function(*id);
    target.name == name && target.linkage == Linkage::External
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
    if arg.kind() == "call_expression" {
        return descriptor_std_array(body, call, *count, *arg, source);
    }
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

fn descriptor_std_array<'tree>(
    body: Node<'tree>,
    call: &IndexedCall<'tree, '_>,
    count: Node<'tree>,
    data: Node<'tree>,
    source: &str,
) -> Option<Vec<Node<'tree>>> {
    fn receiver<'a>(expression: Node<'_>, method: &str, source: &'a str) -> Option<&'a str> {
        let field = expression.child_by_field_name("function")?;
        let owner = field.child_by_field_name("argument")?;
        (expression.kind() == "call_expression"
            && field.kind() == "field_expression"
            && owner.kind() == "identifier"
            && text(field.child_by_field_name("field")?, source) == method
            && children(expression.child_by_field_name("arguments")?).is_empty())
        .then(|| text(owner, source))
    }
    let name = receiver(data, "data", source)?;
    if receiver(count, "size", source)? != name {
        return None;
    }
    let mut tables = children(body).into_iter().filter_map(|node| {
        if node.kind() != "declaration"
            || node.start_byte() >= call.node.start_byte()
            || !is_std_array(node.child_by_field_name("type")?, source)
            || !children(node)
                .iter()
                .any(|&part| matches!(text(part, source), "const" | "constexpr"))
        {
            return None;
        }
        initialized(node, name, source, false)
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
    // std::array can brace-initialize its backing array explicitly.
    if let [inner] = entries.as_slice() {
        if inner.kind() == "initializer_list" {
            let nested = children(*inner);
            if nested.iter().all(|entry| {
                matches!(
                    entry.kind(),
                    "initializer_list" | "compound_literal_expression"
                )
            }) {
                return Some(nested);
            }
        }
    }
    Some(entries)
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
    let node = match node.kind() {
        "initializer_list" => node,
        "compound_literal_expression"
            if text(node.child_by_field_name("type")?, source) == "napi_property_descriptor" =>
        {
            node.child_by_field_name("value")?
        }
        _ => return None,
    };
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
