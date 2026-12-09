//! Match explicit ANI bindings against indexed ArkTS declarations.

use crate::bridge_source::{
    callee_name, children, cxx_key, declarator_name, descendants, file_ids, literal,
    resolve_implementation, stable_local, text, SourceViews,
};
use std::collections::{BTreeMap, BTreeSet};
use trace_ecma::{EcmaFacts, EcmaFunctionInfo, EcmaFunctionKind};
use trace_ir::{CallSite, FileId, FnId, Language, Program, Span, TypeDesc, TypeId};
use tree_sitter::Node;

/// A synthetic edge from an ArkTS declaration to a C++ definition. The
/// registration position refers to the C++ source table entry.
#[derive(Debug)]
pub struct AniBridge {
    pub arkts: FnId,
    pub cxx: FnId,
    pub arkts_key: String,
    pub cxx_key: String,
    pub registration: Span,
    pub owner: String,
    pub signature: Option<String>,
}

#[derive(Debug, Default)]
pub struct AniLinks {
    pub bridges: Vec<AniBridge>,
    pub diagnostics: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BindingKind {
    Namespace,
    Static,
    Instance,
}

impl BindingKind {
    fn from_binder(name: &str) -> Option<Self> {
        match name {
            "Namespace_BindNativeFunctions" => Some(Self::Namespace),
            "Class_BindStaticNativeMethods" => Some(Self::Static),
            "Class_BindNativeMethods" => Some(Self::Instance),
            _ => None,
        }
    }

    fn lookup(self) -> &'static str {
        match self {
            Self::Namespace => "FindNamespace",
            Self::Static | Self::Instance => "FindClass",
        }
    }

    fn accepts(self, function: &EcmaFunctionInfo, program: &Program) -> bool {
        match self {
            Self::Namespace => function.kind == EcmaFunctionKind::Function,
            Self::Static => {
                function.kind == EcmaFunctionKind::Method
                    && program.symbols.function(function.fn_id).is_static_member
            }
            Self::Instance => {
                function.kind == EcmaFunctionKind::Method
                    && !program.symbols.function(function.fn_id).is_static_member
            }
        }
    }
}

/// Link supported registrations after both frontends have resolved their own
/// symbols. Language-local IDs are carried beside keys for snapshot joins.
pub(crate) fn link_ani(
    cxx: &Program,
    arkts: &Program,
    facts: &EcmaFacts,
    views: &SourceViews,
) -> AniLinks {
    let mut declarations: BTreeMap<&str, Vec<&EcmaFunctionInfo>> = BTreeMap::new();
    for function in facts.functions.values().filter(|f| f.is_native) {
        if facts
            .module(function.module)
            .is_some_and(|module| module.language == Language::ArkTs)
        {
            declarations
                .entry(&function.name)
                .or_default()
                .push(function);
        }
    }
    let mut links = AniLinks::default();
    if declarations.is_empty() {
        return links;
    }

    let mut binders: BTreeMap<(FileId, u32, u32), Vec<&CallSite>> = BTreeMap::new();
    let mut lookups = BTreeMap::<_, Vec<_>>::new();
    for site in &cxx.symbols.call_sites {
        if site.unevaluated {
            continue;
        }
        let span = site.expansion_span.unwrap_or(site.span);
        let name = callee_name(site);
        if BindingKind::from_binder(name).is_some() {
            binders
                .entry((span.file, span.line, span.col))
                .or_default()
                .push(site);
        } else if matches!(name, "FindNamespace" | "FindClass") {
            lookups
                .entry((site.caller, span.file, span.line, span.col, name))
                .or_default()
                .push(site);
        }
    }
    let root = trace_ir::canonicalize(&cxx.root);
    let mut candidates: BTreeMap<FnId, Vec<AniBridge>> = BTreeMap::new();
    let mut unresolved = BTreeSet::new();
    let file_ids = file_ids(cxx);
    let units: BTreeSet<_> = binders
        .values()
        .flatten()
        .map(|site| {
            site.tu
                .unwrap_or(site.expansion_span.unwrap_or(site.span).file)
        })
        .collect();
    for unit in units {
        let unit_path = &cxx.symbols.files[unit.0 as usize].path;
        let Some(configured) = views.unique_source(unit_path) else {
            links.diagnostics.push(format!(
                "no unique configured ANI registration source for {}",
                unit_path.display()
            ));
            continue;
        };
        let Ok(parsed) = configured.parse() else {
            links.diagnostics.push(format!(
                "could not parse ANI registration source for {}",
                unit_path.display()
            ));
            continue;
        };
        let source = parsed.source.as_ref();
        let position = |node: Node<'_>| configured.position(&file_ids, node);
        let constants = owner_constants(parsed.tree.root_node(), source, position);
        for function in
            descendants(parsed.tree.root_node()).filter(|node| node.kind() == "function_definition")
        {
            let Some(body) = function.child_by_field_name("body") else {
                continue;
            };
            let calls: Vec<_> = descendants(body)
                .filter_map(|node| Call::parse(node, source))
                .collect();
            for call in &calls {
                let Some(kind) = BindingKind::from_binder(call.name) else {
                    continue;
                };
                let Some((location, sites)) =
                    [call.node, call.field].into_iter().find_map(|node| {
                        let span = position(node)?;
                        Some((span, binders.get(&(span.file, span.line, span.col))?))
                    })
                else {
                    continue;
                };
                let file = location.file;
                let Some(site) = sites.first().filter(|_| sites.len() == 1) else {
                    continue;
                };
                if site.tu.unwrap_or(file) != unit || callee_name(site) != call.name {
                    continue;
                }
                let Some(registration) = registration(
                    body,
                    call,
                    kind,
                    &calls,
                    source,
                    |node, index, table| {
                        position(node).is_some_and(|span| {
                            table_argument_is_copy(cxx, site.caller, unit, span, index, table)
                        })
                    },
                    |lookup| {
                        let sites = [lookup.node, lookup.field].into_iter().find_map(|node| {
                            let at = position(node)?;
                            lookups.get(&(site.caller, at.file, at.line, at.col, lookup.name))
                        })?;
                        let [lookup_site] = sites.as_slice() else {
                            return None;
                        };
                        if site.receiver.is_some() && lookup_site.receiver != site.receiver {
                            return None;
                        }
                        let argument = *lookup.args.first()?;
                        Some(literal(argument, source).or_else(|| {
                            let argument = text(argument, source);
                            let mut vars = lookup_site.var_args.iter().filter_map(|&(_, var)| {
                                let var = cxx.symbols.variable(var);
                                (var.name == argument && var.span.file == file).then_some(var)
                            });
                            let var = vars.next()?;
                            if vars.next().is_some() {
                                return None;
                            }
                            constants
                                .get(&(var.span.file, var.span.line, var.name.as_str()))
                                .copied()
                        }))
                    },
                ) else {
                    continue;
                };
                let caller = cxx.symbols.function(site.caller);
                for entry in registration.entries {
                    let Some(named) = declarations.get(entry.name) else {
                        continue;
                    };
                    let found: Vec<_> = named
                        .iter()
                        .copied()
                        .filter(|function| {
                            kind.accepts(function, arkts)
                                && owner_matches(function, facts, registration.owner)
                                && !arkts.symbols.function(function.fn_id).is_defined
                        })
                        .collect();
                    if found.len() != 1 {
                        if found.len() > 1 {
                            links.diagnostics.push(format!(
                                "ambiguous ArkTS native declaration {}.{}",
                                registration.owner, entry.name
                            ));
                        }
                        continue;
                    }
                    let name = entry.implementation.as_str();
                    let Some(span) = position(entry.node).filter(|span| span.file == file) else {
                        unresolved.insert(found[0].fn_id);
                        continue;
                    };
                    let shadowed = !name.contains("::")
                        && (caller
                            .params
                            .iter()
                            .any(|&param| cxx.symbols.variable(param).name == name)
                            || local_in_scope(body, entry.node, name, source));
                    if shadowed {
                        unresolved.insert(found[0].fn_id);
                        links.diagnostics.push(format!(
                            "ANI implementation {name} is a local binding for {}.{}",
                            registration.owner, entry.name
                        ));
                        continue;
                    }
                    let (name, implementation) = resolve_implementation(cxx, caller, unit, name);
                    let Some(implementation) = implementation else {
                        unresolved.insert(found[0].fn_id);
                        links.diagnostics.push(format!(
                            "ANI implementation {name} has no unique C++ definition for {}.{}",
                            registration.owner, entry.name
                        ));
                        continue;
                    };
                    let declaration = found[0];
                    candidates
                        .entry(declaration.fn_id)
                        .or_default()
                        .push(AniBridge {
                            arkts: declaration.fn_id,
                            cxx: implementation,
                            arkts_key: declaration.symbol_key.clone(),
                            cxx_key: cxx_key(cxx, &root, implementation),
                            registration: span,
                            owner: registration.owner.to_owned(),
                            signature: entry.signature.map(str::to_owned),
                        });
                }
            }
        }
    }

    for (declaration, entries) in candidates {
        if unresolved.contains(&declaration) {
            continue;
        }
        if entries.iter().any(|edge| edge.cxx != entries[0].cxx) {
            links.diagnostics.push(format!(
                "conflicting ANI registrations for {}",
                entries[0].arkts_key
            ));
        } else {
            let mut seen = BTreeSet::new();
            links.bridges.extend(entries.into_iter().filter(|edge| {
                seen.insert((
                    edge.registration.file,
                    edge.registration.line,
                    edge.registration.col,
                ))
            }));
        }
    }
    links.diagnostics.sort();
    links.diagnostics.dedup();
    links
}

fn owner_matches(function: &EcmaFunctionInfo, facts: &EcmaFacts, owner: &str) -> bool {
    let owner = owner
        .strip_prefix('L')
        .and_then(|name| name.strip_suffix(';'))
        .unwrap_or(owner);
    let owner = owner.replace('/', ".");
    let declaration_owner = function
        .qualified_name
        .rsplit_once('.')
        .map(|(scope, _)| scope);
    let module = facts
        .module(function.module)
        .expect("indexed native module");
    let key = module
        .module_key
        .strip_suffix(".ets")
        .unwrap_or(&module.module_key);
    let stem = key.rsplit('/').next().unwrap_or(key);
    let path = key.replace('/', ".");
    if let Some(scope) = declaration_owner {
        owner == scope || owner == format!("{stem}.{scope}") || owner == format!("{path}.{scope}")
    } else {
        owner == stem || owner == path
    }
}

struct Call<'tree, 'src> {
    node: Node<'tree>,
    field: Node<'tree>,
    receiver: &'src str,
    name: &'src str,
    args: Vec<Node<'tree>>,
}

impl<'tree, 'src> Call<'tree, 'src> {
    fn parse(node: Node<'tree>, source: &'src str) -> Option<Self> {
        if node.kind() != "call_expression" {
            return None;
        }
        let function = node.child_by_field_name("function")?;
        if function.kind() != "field_expression" {
            return None;
        }
        let receiver = function.child_by_field_name("argument")?;
        if receiver.kind() != "identifier" {
            return None;
        }
        let field = function.child_by_field_name("field")?;
        Some(Self {
            node,
            field,
            receiver: text(receiver, source),
            name: text(field, source),
            args: children(node.child_by_field_name("arguments")?),
        })
    }
}

struct Registration<'tree, 'src> {
    owner: &'src str,
    entries: Vec<Entry<'tree, 'src>>,
}

struct Entry<'tree, 'src> {
    node: Node<'tree>,
    name: &'src str,
    signature: Option<&'src str>,
    implementation: String,
}

fn registration<'tree, 'src>(
    body: Node<'tree>,
    call: &Call<'tree, 'src>,
    kind: BindingKind,
    calls: &[Call<'tree, 'src>],
    source: &'src str,
    argument_is_copy: impl Fn(Node<'tree>, usize, &str) -> bool,
    lookup_owner: impl Fn(&Call<'tree, 'src>) -> Option<Option<&'src str>>,
) -> Option<Registration<'tree, 'src>> {
    let [handle, data, count] = call.args.as_slice() else {
        return None;
    };
    if handle.kind() != "identifier" {
        return None;
    }
    let handle = text(*handle, source);
    let table = Call::parse(*data, source)?;
    let size = Call::parse(*count, source)?;
    if table.name != "data"
        || size.name != "size"
        || table.receiver != size.receiver
        || !table.args.is_empty()
        || !size.args.is_empty()
    {
        return None;
    }
    let mut owners = calls.iter().filter(|lookup| {
        lookup.name == kind.lookup()
            && lookup.receiver == call.receiver
            && lookup.node.start_byte() < call.node.start_byte()
            && matches!(lookup.args.as_slice(), [_, output] if output.kind() == "pointer_expression"
                && output.child_by_field_name("argument").is_some_and(|arg| text(arg, source) == handle)
                && text(*output, source).starts_with('&'))
    }).filter_map(|lookup| Some((lookup, lookup_owner(lookup)?)));
    let (lookup, owner) = owners.next()?;
    let owner = owner?;
    if owners.next().is_some() {
        return None;
    }

    let mut tables = children(body)
        .into_iter()
        .filter(|node| node.kind() == "declaration" && node.start_byte() < call.node.start_byte())
        .flat_map(children)
        .filter(|node| node.kind() == "init_declarator")
        .filter(|node| {
            node.child_by_field_name("declarator")
                .is_some_and(|name| text(name, source) == table.receiver)
        });
    let table_init = tables.next()?;
    let list = table_init.child_by_field_name("value")?;
    if tables.next().is_some() || list.kind() != "initializer_list" || list.has_error() {
        return None;
    }
    let mentions_table = |node| {
        descendants(node)
            .any(|part| part.kind() == "identifier" && text(part, source) == table.receiver)
    };
    if !stable_local(body, call.node, handle, Some(lookup.node), source)
        || !stable_local(body, call.node, table.receiver, Some(table_init), source)
        || descendants(body)
            .take_while(|node| node.start_byte() < call.node.start_byte())
            .any(|earlier| {
                earlier
                    .child_by_field_name("function")
                    .is_some_and(mentions_table)
                    || (earlier.kind() == "new_expression"
                        && earlier
                            .child_by_field_name("placement")
                            .is_some_and(mentions_table))
                    || invocation_arguments(earlier).is_some_and(|args| {
                        let args = if matches!(args.kind(), "argument_list" | "initializer_list") {
                            children(args)
                        } else {
                            vec![args]
                        };
                        args.into_iter().enumerate().any(|(index, arg)| {
                            mentions_table(arg)
                                && (arg.kind() != "identifier"
                                    || !argument_is_copy(earlier, index, table.receiver))
                        })
                    })
            })
    {
        return None;
    }
    let entries = children(list)
        .into_iter()
        .map(|node| entry(node, source))
        .collect::<Option<Vec<_>>>()?;
    Some(Registration { owner, entries })
}

fn invocation_arguments(node: Node<'_>) -> Option<Node<'_>> {
    match node.kind() {
        "call_expression" | "new_expression" => node.child_by_field_name("arguments"),
        "init_declarator" => node.child_by_field_name("value").filter(|value| {
            matches!(
                value.kind(),
                "argument_list" | "initializer_list" | "identifier" | "parenthesized_expression"
            )
        }),
        "compound_literal_expression" => node
            .child_by_field_name("value")
            .filter(|value| matches!(value.kind(), "argument_list" | "initializer_list")),
        _ => None,
    }
}

fn table_argument_is_copy(
    cxx: &Program,
    registrar: FnId,
    unit: FileId,
    span: Span,
    index: usize,
    name: &str,
) -> bool {
    let symbols = &cxx.symbols;
    let mut sites = symbols.call_sites.iter().filter(|site| {
        site.caller == registrar
            && !site.unevaluated
            && site.expansion_span.unwrap_or(site.span) == span
            && symbols.call_translation_units(site).any(|tu| tu == unit)
    });
    let Some(site) = sites.next() else {
        return false;
    };
    if sites.next().is_some() || !site.is_direct {
        return false;
    }
    let candidates = symbols.callees_in_tu(site, Some(&cxx.types), unit);
    let [target] = candidates.as_slice() else {
        return false;
    };
    let target = symbols.function(*target);
    let position = index as u32 + u32::from(site.args_bound_past_this);
    let mut actuals = site.var_args.iter().filter(|(slot, _)| *slot == position);
    let Some(&(_, actual)) = actuals.next() else {
        return false;
    };
    let actual = symbols.variable(actual);
    if actuals.next().is_some()
        || actual.name != name
        || actual.fn_id != Some(registrar)
        || target.reference_params.get(index) != Some(&false)
        || target
            .parameter_references
            .get(index)
            .is_some_and(Option::is_some)
    {
        return false;
    }
    let Some(params) = symbols.explicit_params(target) else {
        return false;
    };
    let desc = cxx.types.get(actual.type_id).desc.as_ref();
    params.reference(index).is_none()
        && params.get(index) == Some(actual.type_id)
        && matches!(desc, TypeDesc::Struct { .. })
        && table_copy_is_trivial(cxx, desc, &mut BTreeSet::new())
}

fn table_copy_is_trivial(cxx: &Program, desc: &TypeDesc, active: &mut BTreeSet<TypeId>) -> bool {
    match desc {
        TypeDesc::Struct { name, .. } => {
            let Some(id) = cxx.types.tag_declaration(desc) else {
                return false;
            };
            if cxx.types.has_user_provided_constructor(name)
                || cxx.has_bases(name)
                || cxx.symbols.functions.iter().any(|function| {
                    function
                        .name
                        .rsplit_once("::")
                        .is_some_and(|(owner, member)| {
                            owner == name && (function.is_virtual || member.starts_with('~'))
                        })
                })
                || !active.insert(id)
            {
                return false;
            }
            let TypeDesc::Struct { fields, .. } = cxx.types.get(id).desc.as_ref() else {
                unreachable!("struct tag resolves to a struct");
            };
            let trivial = !fields.is_empty()
                && fields.iter().all(|(field, field_type)| {
                    !cxx.types.field_is_reference(name, field)
                        && table_copy_is_trivial(cxx, field_type, active)
                });
            active.remove(&id);
            trivial
        }
        TypeDesc::Array {
            elem,
            size: Some(_),
        } => table_copy_is_trivial(cxx, elem, active),
        TypeDesc::Bool
        | TypeDesc::Char
        | TypeDesc::Short
        | TypeDesc::Int
        | TypeDesc::Long
        | TypeDesc::LongLong
        | TypeDesc::Float
        | TypeDesc::Double
        | TypeDesc::SizeT
        | TypeDesc::Ptr(_)
        | TypeDesc::FnPtr { .. }
        | TypeDesc::MemberPointer { .. } => true,
        _ => false,
    }
}

fn local_in_scope(body: Node<'_>, use_site: Node<'_>, name: &str, source: &str) -> bool {
    descendants(body)
        .take_while(|node| node.start_byte() <= use_site.start_byte())
        .filter(|node| {
            matches!(
                node.kind(),
                "declaration" | "for_range_loop" | "parameter_declaration"
            )
        })
        .any(|declaration| {
            let scope = std::iter::successors(Some(declaration), |node| node.parent())
                .find(|node| {
                    matches!(
                        node.kind(),
                        "compound_statement"
                            | "if_statement"
                            | "switch_statement"
                            | "while_statement"
                            | "for_statement"
                            | "for_range_loop"
                            | "catch_clause"
                            | "lambda_expression"
                    )
                })
                .unwrap_or(body);
            scope.byte_range().contains(&use_site.start_byte())
                && declaration
                    .children_by_field_name("declarator", &mut declaration.walk())
                    .filter_map(declarator_name)
                    .any(|id| id.end_byte() <= use_site.start_byte() && text(id, source) == name)
        })
}

fn owner_constants<'src>(
    root: Node<'_>,
    source: &'src str,
    position: impl Fn(Node<'_>) -> Option<Span>,
) -> BTreeMap<(FileId, u32, &'src str), &'src str> {
    descendants(root)
        .filter(|node| node.kind() == "declaration")
        .filter(|node| {
            children(*node)
                .iter()
                .any(|&part| text(part, source) == "constexpr")
        })
        .flat_map(children)
        .filter(|node| node.kind() == "init_declarator")
        .filter_map(|node| {
            let name = declarator_name(node.child_by_field_name("declarator")?)?;
            let value = literal(node.child_by_field_name("value")?, source)?;
            let span = position(name)?;
            Some(((span.file, span.line, text(name, source)), value))
        })
        .collect()
}

fn entry<'tree, 'src>(node: Node<'tree>, source: &'src str) -> Option<Entry<'tree, 'src>> {
    if node.kind() != "compound_literal_expression"
        || text(node.child_by_field_name("type")?, source) != "ani_native_function"
    {
        return None;
    }
    let body = node.child_by_field_name("value")?;
    let fields = children(body);
    let [name, signature, implementation] = fields.as_slice() else {
        return None;
    };
    let name = literal(*name, source)?;
    let signature = if text(*signature, source) == "nullptr" {
        None
    } else {
        Some(literal(*signature, source)?)
    };
    let mut target = *implementation;
    if target.kind() == "call_expression" {
        let cast = target.child_by_field_name("function")?;
        let cast_name = cast.child_by_field_name("name")?;
        if text(cast_name, source) != "reinterpret_cast" {
            return None;
        }
        let args = children(target.child_by_field_name("arguments")?);
        let [argument] = args.as_slice() else {
            return None;
        };
        target = *argument;
    }
    if target.kind() == "pointer_expression" && text(target, source).starts_with('&') {
        target = target.child_by_field_name("argument")?;
    }
    let implementation = text(target, source)
        .split("::")
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("::");
    let identifier = |piece: &str| {
        let mut chars = piece.bytes();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == b'_')
    };
    if !matches!(target.kind(), "identifier" | "qualified_identifier")
        || !implementation
            .trim_start_matches("::")
            .split("::")
            .all(identifier)
    {
        return None;
    }
    Some(Entry {
        node,
        name,
        signature,
        implementation,
    })
}
