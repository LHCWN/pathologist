//! Match explicit ANI bindings against indexed ArkTS declarations.

use crate::bridge_source::{
    callee_name, children, declarator_name, descendants, file_ids, is_std_array, literal,
    literal_string, resolve_implementation, resolve_implementation_in_scope, shared_library_owners,
    stable_local, text, SourceViews,
};
use crate::bridges::{AniBinding, AniDeclaration, AniRegistrations, RegistrationFact};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use trace_ecma::{EcmaFacts, EcmaFunctionKind, EcmaModule};
use trace_ir::{
    CallSite, FileId, FlowConstraint, FnId, Language, Program, ReturnFlow, Span, StorageClass,
    TypeDesc, TypeId,
};
use tree_sitter::Node;

mod exports;

impl AniBinding {
    fn from_binder(name: &str) -> Option<Self> {
        match name {
            "Module_BindNativeFunctions" => Some(Self::Module),
            "Namespace_BindNativeFunctions" => Some(Self::Namespace),
            "Class_BindStaticNativeMethods" => Some(Self::Static),
            "Class_BindNativeMethods" => Some(Self::Instance),
            _ => None,
        }
    }

    fn lookup(self) -> &'static str {
        match self {
            Self::Module => "FindModule",
            Self::Namespace => "FindNamespace",
            Self::Static | Self::Instance => "FindClass",
        }
    }
}

pub(crate) fn declarations(arkts: &Program, facts: &EcmaFacts) -> Vec<AniDeclaration> {
    let mut packages = BTreeMap::new();
    let mut declarations: Vec<_> = facts
        .functions
        .values()
        .filter_map(|function| {
            let module = facts.module(function.module)?;
            if !function.is_native || module.language != Language::ArkTs {
                return None;
            }
            let symbol = arkts.symbols.function(function.fn_id);
            if symbol.is_defined {
                return None;
            }
            let scope = function
                .qualified_name
                .rsplit_once('.')
                .map(|(scope, _)| scope);
            let kinds = match function.kind {
                EcmaFunctionKind::Method if symbol.is_static_member => vec![AniBinding::Static],
                EcmaFunctionKind::Method | EcmaFunctionKind::Constructor => {
                    vec![AniBinding::Instance]
                }
                EcmaFunctionKind::Function if scope.is_none() => {
                    vec![AniBinding::Module, AniBinding::Namespace]
                }
                EcmaFunctionKind::Function => vec![AniBinding::Namespace],
                _ => return None,
            };
            let configured = module
                .package
                .is_none()
                .then(|| configured_package(module, &mut packages))
                .flatten();
            let key = module.arkts_module_path();
            let stem = key.rsplit('/').next().unwrap_or(key);
            let path = key.replace('/', ".");
            let mut owners = match (&module.package, scope) {
                (Some(package), Some(scope)) => vec![
                    format!("{package}.{scope}"),
                    format!("{package}.{stem}.{scope}"),
                    format!("{package}.{path}.{scope}"),
                ],
                (Some(package), None) => {
                    vec![format!("{package}.{stem}"), format!("{package}.{path}")]
                }
                (None, Some(scope)) => {
                    vec![
                        scope.to_owned(),
                        format!("{stem}.{scope}"),
                        format!("{path}.{scope}"),
                    ]
                }
                (None, None) => vec![stem.to_owned(), path],
            };
            if let Some((package, module_path)) = configured {
                let mut owner = format!("{package}.{}", module_path.replace('/', "."));
                if let Some(scope) = scope {
                    owner.push('.');
                    owner.push_str(scope);
                }
                owners.push(owner);
            }
            owners.sort();
            owners.dedup();
            Some(AniDeclaration {
                function: function.fn_id,
                symbol_key: function.symbol_key.clone(),
                member: if function.kind == EcmaFunctionKind::Constructor {
                    "<ctor>".into()
                } else {
                    function.name.clone()
                },
                owners,
                kinds,
                arity: Some(symbol.params.len()),
            })
        })
        .collect();
    declarations.sort_by_key(|declaration| declaration.function);
    declarations
}

fn configured_package(
    module: &EcmaModule,
    configs: &mut BTreeMap<PathBuf, Option<(String, PathBuf)>>,
) -> Option<(String, String)> {
    for directory in module.path.parent()?.ancestors() {
        let Some((package, root)) = configs
            .entry(directory.to_path_buf())
            .or_insert_with(|| read_package_config(directory))
        else {
            continue;
        };
        if let Ok(relative) = module.path.strip_prefix(root) {
            let path = relative.to_str()?;
            let path = [".d.ets", ".d.ats", ".ets", ".ats"]
                .into_iter()
                .find_map(|suffix| path.strip_suffix(suffix))?;
            return Some((
                package.clone(),
                path.replace(std::path::MAIN_SEPARATOR, "/"),
            ));
        }
    }
    None
}

fn read_package_config(directory: &Path) -> Option<(String, PathBuf)> {
    let (input, template) = match std::fs::read_to_string(directory.join("arktsconfig.json")) {
        Ok(input) => (input, false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (
            std::fs::read_to_string(directory.join("arktsconfig.in.json")).ok()?,
            true,
        ),
        Err(_) => return None,
    };
    let config: serde_json::Value = serde_json::from_str(&input).ok()?;
    let options = config.get("compilerOptions")?;
    let package = options.get("package")?.as_str()?;
    let root = options.get("rootDir")?.as_str()?;
    let root = if template {
        match root.strip_prefix("${CMAKE_CURRENT_SOURCE_DIR}")? {
            "" => "",
            suffix => suffix.strip_prefix('/')?,
        }
    } else {
        root
    };
    if package.is_empty() || package.contains(['$', '{', '}']) || root.contains(['$', '{', '}']) {
        return None;
    }
    let root = trace_ir::canonicalize(&directory.join(root));
    root.is_dir().then(|| (package.to_owned(), root))
}

/// Extract configured native registrations while source and native scope are available.
pub(crate) fn extract(cxx: &Program, views: &SourceViews) -> AniRegistrations {
    let mut registrations = AniRegistrations::default();
    let mut binders: BTreeMap<(FileId, u32, u32), Vec<&CallSite>> = BTreeMap::new();
    let mut lookup_positions = BTreeMap::<_, Vec<_>>::new();
    for site in &cxx.symbols.call_sites {
        if site.unevaluated {
            continue;
        }
        let span = site.expansion_span.unwrap_or(site.span);
        let name = callee_name(site);
        if AniBinding::from_binder(name).is_some() {
            binders
                .entry((span.file, span.line, span.col))
                .or_default()
                .push(site);
        } else if matches!(name, "FindModule" | "FindNamespace" | "FindClass") {
            lookup_positions.entry((span, name)).or_default().push(site);
        }
    }
    // A GN source set can have a second copy of the same binder in the
    // shared library that owns it. Keep the call in the actual link image.
    let owners = shared_library_owners(cxx);
    let target = |site: &CallSite| cxx.symbols.function(site.caller).target;
    for sites in binders
        .values_mut()
        .filter(|sites| !owners.is_empty() && sites.len() > 1)
    {
        let copies: BTreeSet<_> = sites
            .iter()
            .map(|site| (site.tu, target(site), callee_name(site)))
            .collect();
        sites.retain(|site| {
            target(site)
                .and_then(|id| owners.get(&id))
                .is_none_or(|&owner| !copies.contains(&(site.tu, Some(owner), callee_name(site))))
        });
    }
    registrations.binders = Some(binders.values().map(Vec::len).sum());
    registrations.tables = Some(0);
    if binders.is_empty() {
        return registrations;
    }
    let static_owners: BTreeSet<_> = lookup_positions
        .values()
        .flatten()
        .filter_map(|site| lookup_argument(cxx, site))
        .filter(|var| var.storage == StorageClass::FileStatic)
        .map(|var| var.id)
        .collect();
    let mut addressed = BTreeSet::new();
    let mut owner_values = BTreeMap::new();
    for fact in &cxx.flow {
        if let FlowConstraint::AddrOfVar { src, .. } = *fact {
            if static_owners.contains(&src) {
                addressed.insert(src);
            }
        }
        if matches!(fact, FlowConstraint::Store { .. }) {
            continue;
        }
        let Some(dst) = fact.vars().next().filter(|id| static_owners.contains(id)) else {
            continue;
        };
        let value = match fact {
            FlowConstraint::StringConst { value, .. } => Some(value.as_str()),
            _ => None,
        };
        owner_values
            .entry(dst)
            .and_modify(|seen| {
                if *seen != value {
                    *seen = None;
                }
            })
            .or_insert(value);
    }
    addressed.extend(
        cxx.fn_returns
            .values()
            .flatten()
            .filter_map(|flow| match flow {
                ReturnFlow::AddrOfVar { .. } | ReturnFlow::LvalueAddress(_) => flow.var(),
                _ => None,
            })
            .filter(|var| static_owners.contains(var)),
    );
    let root = trace_ir::canonicalize(&cxx.root);
    let file_ids = file_ids(cxx);
    let owner_headers: BTreeSet<_> = lookup_positions
        .values()
        .flatten()
        .filter_map(|site| {
            let variable = lookup_argument(cxx, site)?;
            let invocation_file = site.expansion_span.unwrap_or(site.span).file;
            (variable.fn_id.is_none() && variable.span.file != invocation_file)
                .then_some(variable.span.file)
        })
        .collect();
    let mut header_constants = BTreeMap::new();
    for header in owner_headers {
        let path = &cxx.symbols.files[header.0 as usize].path;
        let Some(source) = views.unique_source(path) else {
            continue;
        };
        let Ok(parsed) = source.parse() else { continue };
        for ((span, name), (value, immutable)) in
            owner_constants(parsed.tree.root_node(), parsed.source.as_ref(), |node| {
                source.position(&file_ids, node)
            })
        {
            if span.file == header && immutable {
                header_constants.insert((span, name.to_owned()), value.to_owned());
            }
        }
    }
    let units: BTreeSet<_> = binders
        .values()
        .flatten()
        .map(|site| {
            site.tu
                .unwrap_or(site.expansion_span.unwrap_or(site.span).file)
        })
        .collect();
    // A caller outside the owning TU can invalidate an otherwise local proof.
    let helpers: BTreeSet<_> = binders.values().flatten().map(|site| site.caller).collect();
    let names: BTreeSet<_> = helpers
        .iter()
        .map(|&id| cxx.symbols.function(id).name.rsplit("::").next().unwrap())
        .collect();
    let mut incoming = Incoming::new();
    let mut registrar_calls = RegistrarCalls::new();
    for site in &cxx.symbols.call_sites {
        if site.unevaluated {
            continue;
        }
        let owner_args = site
            .var_args
            .iter()
            .filter(|(_, var)| static_owners.contains(var));
        for &(position, var) in owner_args {
            if !addressed.contains(&var) && !owner_argument_is_by_value(cxx, site, position) {
                addressed.insert(var);
            }
        }
        if helpers.contains(&site.caller) {
            registrar_calls
                .entry((site.caller, site.expansion_span.unwrap_or(site.span)))
                .or_default()
                .push(site);
        }
        if !site.is_direct || !names.contains(callee_name(site)) {
            continue;
        }
        let targets = cxx.symbols.callees_of_with_types(site, Some(&cxx.types));
        for &target in targets.iter().filter(|id| helpers.contains(id)) {
            incoming
                .entry(target)
                .or_default()
                .push((site, targets.len() == 1));
        }
    }
    let exports = exports::Producers::new(cxx, views, &file_ids, &root);
    for unit in units {
        let unit_path = &cxx.symbols.files[unit.0 as usize].path;
        let Some(configured) = views.unique_source(unit_path) else {
            registrations.diagnostics.push(format!(
                "no unique configured ANI registration source for {}",
                unit_path.display()
            ));
            continue;
        };
        let Ok(parsed) = configured.parse() else {
            registrations.diagnostics.push(format!(
                "could not parse ANI registration source for {}",
                unit_path.display()
            ));
            continue;
        };
        let source = parsed.source.as_ref();
        let position = |node: Node<'_>| configured.position(&file_ids, node);
        let constants = owner_constants(parsed.tree.root_node(), source, position);
        let mut unstable_owners = addressed.clone();
        let mut write_targets = None;
        for &id in &static_owners {
            let var = cxx.symbols.variable(id);
            let key = (var.span, var.name.as_str());
            let Some(&(value, false)) = constants.get(&key) else {
                continue;
            };
            if owner_values
                .get(&id)
                .is_some_and(|&indexed| indexed != Some(value))
                || write_targets
                    .get_or_insert_with(|| owner_write_targets(parsed.tree.root_node(), source))
                    .iter()
                    .any(|&target| writes_owner(cxx, unit, target, source, var))
            {
                unstable_owners.insert(id);
            }
        }
        let signatures = signature_constants(parsed.tree.root_node(), source);
        let bodies: Vec<_> = descendants(parsed.tree.root_node())
            .filter(|node| node.kind() == "function_definition")
            .filter_map(|node| node.child_by_field_name("body"))
            .collect();
        let mut arguments = BTreeMap::new();
        let mut returns = BTreeMap::new();
        for &body in &bodies {
            for call in descendants(body).filter(|n| n.kind() == "call_expression") {
                let Some(name) = call.child_by_field_name("function") else {
                    continue;
                };
                let leaf = name.child_by_field_name("field").unwrap_or(name);
                if text(leaf, source)
                    .rsplit("::")
                    .next()
                    .is_some_and(|name| names.contains(name.trim()))
                {
                    if let Some(span) = position(call) {
                        arguments
                            .entry(span)
                            .or_insert_with(Vec::new)
                            .push((body, call));
                    }
                }
                // A returned handle needs an indexed lookup and a single,
                // unchanged return in the helper that owns the lookup.
                if let Some(find) = Call::parse(call, source).filter(|find| {
                    matches!(find.name, "FindClass" | "FindNamespace" | "FindModule")
                }) {
                    let Some(sites) = lookup_sites(&find, position, &lookup_positions) else {
                        continue;
                    };
                    if let Some(origin) = returned_origin(body, &find, source) {
                        for indexed in sites.iter().filter(|site| {
                            cxx.symbols
                                .call_translation_units(site)
                                .any(|tu| tu == unit)
                        }) {
                            returns
                                .entry(indexed.caller)
                                .or_insert_with(Vec::new)
                                .push(origin);
                        }
                    }
                }
            }
        }
        let evidence = Owners {
            cxx,
            source,
            unit,
            arguments,
            returns,
            incoming: &incoming,
            registrar_calls: &registrar_calls,
        };
        for body in bodies {
            let calls: Vec<_> = descendants(body)
                .filter_map(|node| Call::parse(node, source))
                .collect();
            for call in &calls {
                let Some(kind) = AniBinding::from_binder(call.name) else {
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
                let owner = |handle: &str| {
                    let mut finds = calls.iter().filter(|find| {
                        find.matches_owner(kind, call.receiver, handle, call.node, source)
                    });
                    if let Some(find) = finds.next() {
                        if finds.next().is_some() {
                            return None;
                        }
                        let indexed = lookup_site(find, position, &lookup_positions, site.caller)?;
                        if site.receiver.is_some() && indexed.receiver != site.receiver {
                            return None;
                        }
                        let name = lookup_name(
                            cxx,
                            indexed,
                            find,
                            source,
                            &constants,
                            &header_constants,
                            &unstable_owners,
                            body,
                        )?;
                        return Some((Some(find.node), name));
                    }
                    if let Some(init) = initializer(body, handle, call.node, source) {
                        let value = init.child_by_field_name("value")?;
                        return Some((
                            Some(init),
                            evidence.returned(site, call, kind, value, position(value)?)?,
                        ));
                    }
                    let name =
                        evidence.forwarded(site, call, kind, handle, |find, caller, outer| {
                            let indexed = lookup_site(find, position, &lookup_positions, caller)?;
                            lookup_name(
                                cxx,
                                indexed,
                                find,
                                source,
                                &constants,
                                &header_constants,
                                &unstable_owners,
                                outer,
                            )
                        })?;
                    Some((None, name))
                };
                let Some(registration) = registration(
                    body,
                    call,
                    source,
                    &signatures,
                    |name| {
                        cxx.symbols
                            .function(site.caller)
                            .params
                            .iter()
                            .any(|&p| cxx.symbols.variable(p).name == name)
                    },
                    owner,
                    |data, init| {
                        let Some(declaration) = init
                            .child_by_field_name("declarator")
                            .and_then(declarator_name)
                            .and_then(position)
                        else {
                            return false;
                        };
                        [data.node, data.field]
                            .into_iter()
                            .filter_map(position)
                            .any(|span| {
                                let Some(sites) = registrar_calls.get(&(site.caller, span)) else {
                                    return false;
                                };
                                let mut calls =
                                    sites.iter().filter(|edge| callee_name(edge) == data.name);
                                let Some(edge) = calls.next() else {
                                    return false;
                                };
                                calls.next().is_none()
                                    && edge.receiver.is_some_and(|var| {
                                        let var = cxx.symbols.variable(var);
                                        var.fn_id.is_none()
                                            && var.span.file == declaration.file
                                            && var.span.line == declaration.line
                                    })
                            })
                    },
                    |node, index, table| {
                        position(node).is_some_and(|span| {
                            table_argument_is_copy(
                                cxx,
                                &registrar_calls,
                                site.caller,
                                unit,
                                span,
                                index,
                                table,
                            )
                        })
                    },
                ) else {
                    if kind == AniBinding::Instance {
                        if let Some(mut entries) = exports.recover(
                            unit,
                            site,
                            parsed.tree.root_node(),
                            body,
                            source,
                            position,
                        ) {
                            *registrations.tables.get_or_insert(0) += 1;
                            registrations.entries.append(&mut entries);
                            continue;
                        }
                    }
                    registrations.diagnostics.push(format!(
                        "unsupported ANI registration at {}:{}:{} ({})",
                        cxx.symbols.files[file.0 as usize].path.display(),
                        location.line,
                        location.col,
                        call.name
                    ));
                    continue;
                };
                let caller = cxx.symbols.function(site.caller);
                *registrations.tables.get_or_insert(0) += 1;
                for entry in registration.entries {
                    let span = position(entry.node).filter(|span| span.file == file);
                    let implementation = entry.implementation.and_then(|target| {
                        let name = target.name.as_str();
                        if span.is_none() {
                            return Err(
                                "ANI table entry has no unique registration position".into()
                            );
                        }
                        if registration.file_scope.is_none()
                            && !name.contains("::")
                            && (caller
                                .params
                                .iter()
                                .any(|&param| cxx.symbols.variable(param).name == name)
                                || local_in_scope(body, entry.node, name, source))
                        {
                            return Err(format!("ANI implementation {name} is a local binding"));
                        }
                        let (name, implementation) = match &registration.file_scope {
                            Some(scope) => resolve_implementation_in_scope(
                                cxx,
                                caller.target,
                                unit,
                                (!scope.is_empty()).then_some(scope.as_str()),
                                name,
                            ),
                            None => resolve_implementation(cxx, caller, unit, name),
                        };
                        implementation
                            .filter(|&id| {
                                let function = cxx.symbols.function(id);
                                !target.is_template
                                    || ((function.is_free_function_template
                                        || function.is_member_template)
                                        && cxx
                                            .symbols
                                            .resolve_function_candidates_in_target(
                                                &function.name,
                                                Some(unit),
                                                caller.target,
                                            )
                                            .as_slice()
                                            == [id])
                            })
                            .map(|id| (id, trace_db::native_bridge_key(cxx, &root, id)))
                            .ok_or_else(|| {
                                format!("ANI implementation {name} has no unique C++ definition")
                            })
                    });
                    registrations.entries.push(RegistrationFact {
                        binding: kind,
                        owner: registration.owner.to_owned(),
                        member: entry.name.to_owned(),
                        signature: entry.signature,
                        site: span.unwrap_or(location),
                        implementation,
                    });
                }
            }
        }
    }
    registrations.diagnostics.sort();
    registrations.diagnostics.dedup();
    registrations
}

struct Call<'tree, 'src> {
    node: Node<'tree>,
    field: Node<'tree>,
    receiver: &'src str,
    name: &'src str,
    args: Vec<Node<'tree>>,
}

impl<'tree, 'src> Call<'tree, 'src> {
    fn matches_owner(
        &self,
        kind: AniBinding,
        env: &str,
        handle: &str,
        before: Node<'_>,
        source: &str,
    ) -> bool {
        self.name == kind.lookup()
            && self.receiver == env
            && self.node.end_byte() <= before.start_byte()
            && matches!(self.args.as_slice(), [_, output] if output.kind()=="pointer_expression"
                && output.child_by_field_name("argument").is_some_and(|arg|text(arg,source)==handle)
                && text(*output,source).starts_with('&'))
    }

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

fn initializer<'tree>(
    scope: Node<'tree>,
    name: &str,
    before: Node<'_>,
    source: &str,
) -> Option<Node<'tree>> {
    let mut found = children(scope)
        .into_iter()
        .filter(|n| n.kind() == "declaration" && n.end_byte() <= before.start_byte())
        .flat_map(children)
        .filter(|node| {
            node.kind() == "init_declarator"
                && node
                    .child_by_field_name("declarator")
                    .and_then(declarator_name)
                    .is_some_and(|n| text(n, source) == name)
        });
    let init = found.next()?;
    found.next().is_none().then_some(init)
}

type LookupSites<'a> = BTreeMap<(Span, &'a str), Vec<&'a CallSite>>;

fn lookup_sites<'a, 'index, 'tree>(
    find: &Call<'tree, 'index>,
    position: impl Fn(Node<'tree>) -> Option<Span>,
    sites: &'index LookupSites<'a>,
) -> Option<&'index [&'a CallSite]> {
    [find.node, find.field]
        .into_iter()
        .find_map(|n| sites.get(&(position(n)?, find.name)))
        .map(Vec::as_slice)
}

fn lookup_site<'a, 'tree>(
    find: &Call<'tree, '_>,
    position: impl Fn(Node<'tree>) -> Option<Span>,
    sites: &LookupSites<'a>,
    caller: FnId,
) -> Option<&'a CallSite> {
    let mut matches = lookup_sites(find, position, sites)?
        .iter()
        .copied()
        .filter(|site| site.caller == caller);
    let site = matches.next()?;
    matches.next().is_none().then_some(site)
}

type OwnerConstants<'src> = BTreeMap<(Span, &'src str), (&'src str, bool)>;

fn owner_argument_is_by_value(program: &Program, site: &CallSite, position: u32) -> bool {
    let Some(index) = position
        .checked_sub(u32::from(site.args_bound_past_this))
        .filter(|_| site.is_direct)
        .map(|index| index as usize)
    else {
        return false;
    };
    let symbols = &program.symbols;
    let mut contexts = symbols.call_translation_units(site).peekable();
    contexts.peek().is_some()
        && contexts.all(|unit| {
            let targets = symbols.callees_in_tu(site, Some(&program.types), unit);
            !targets.is_empty()
                && targets.into_iter().all(|target| {
                    let function = symbols.function(target);
                    function.reference_params.get(index) == Some(&false)
                        && function
                            .pack_positions
                            .first()
                            .is_none_or(|&pack| index < pack as usize)
                        && function
                            .parameter_references
                            .get(index)
                            .is_none_or(Option::is_none)
                        && function
                            .parameter_reference_kinds
                            .get(index)
                            .is_none_or(Option::is_none)
                })
        })
}

fn lookup_argument<'a>(program: &'a Program, site: &CallSite) -> Option<&'a trace_ir::Variable> {
    let position = u32::from(site.args_bound_past_this);
    let mut arguments = site.var_args.iter().filter(|&&(slot, _)| slot == position);
    let &(_, id) = arguments.next()?;
    arguments
        .next()
        .is_none()
        .then(|| program.symbols.variable(id))
}

#[allow(clippy::too_many_arguments)]
fn lookup_name<'src>(
    program: &Program,
    site: &CallSite,
    find: &Call<'_, 'src>,
    source: &'src str,
    constants: &OwnerConstants<'src>,
    header_constants: &'src BTreeMap<(Span, String), String>,
    unstable_owners: &BTreeSet<trace_ir::VarId>,
    body: Node<'_>,
) -> Option<&'src str> {
    let arg = *find.args.first()?;
    if let Some(name) = literal(arg, source) {
        return Some(name);
    }
    let spelling = text(arg, source);
    let qualified = (arg.kind() == "qualified_identifier").then(|| {
        spelling
            .split("::")
            .map(str::trim)
            .collect::<Vec<_>>()
            .join("::")
    });
    let name = qualified
        .as_deref()
        .unwrap_or(spelling)
        .trim_start_matches("::");
    let leaf = name.rsplit("::").next()?;
    let var = lookup_argument(program, site)?;
    if var.name != leaf || (name.contains("::") && var.lookup_name() != name) {
        return None;
    }
    if let Some(&(value, immutable)) = constants.get(&(var.span, leaf)) {
        if immutable
            || (var.storage == StorageClass::FileStatic && !unstable_owners.contains(&var.id))
        {
            return Some(value);
        }
    }
    if var.span.file != site.expansion_span.unwrap_or(site.span).file {
        return header_constants
            .get(&(var.span, leaf.to_owned()))
            .map(String::as_str);
    }
    if var.fn_id != Some(site.caller) || name != leaf {
        return None;
    }
    let init = initializer(body, name, find.node, source)?;
    // A local pointer initialized from a literal must not have escaped.
    let pointer = match init.child_by_field_name("declarator")?.kind() {
        "pointer_declarator" => true,
        "identifier" => text(init.parent()?.child_by_field_name("type")?, source) == "auto",
        _ => false,
    };
    if !pointer
        || !stable_local(body, find.node, name, Some(init), source)
        || descendants(body).any(|n| {
            n.start_byte() >= init.end_byte()
                && n.start_byte() < find.node.start_byte()
                && n.kind() == "identifier"
                && text(n, source) == name
        })
    {
        return None;
    }
    literal(init.child_by_field_name("value")?, source)
}

#[derive(Clone, Copy)]
struct Returned<'a> {
    lookup: &'a str,
    env: &'a str,
    owner: &'a str,
}

fn returned_origin<'src>(
    body: Node<'_>,
    find: &Call<'_, 'src>,
    source: &'src str,
) -> Option<Returned<'src>> {
    let mut returns = descendants(body).filter(|n| n.kind() == "return_statement");
    let ret = returns.next()?;
    let values = children(ret);
    let [value] = values.as_slice() else {
        return None;
    };
    let handle = text(*value, source);
    if returns.next().is_some()
        || value.kind() != "identifier"
        || find.node.end_byte() > ret.start_byte()
        || !stable_local(body, ret, handle, Some(find.node), source)
    {
        return None;
    }
    let [name, output] = find.args.as_slice() else {
        return None;
    };
    if output.kind() != "pointer_expression"
        || !text(*output, source).starts_with('&')
        || text(output.child_by_field_name("argument")?, source) != handle
    {
        return None;
    }
    Some(Returned {
        lookup: find.name,
        env: find.receiver,
        owner: literal(*name, source)?,
    })
}

type RegistrarCalls<'a> = BTreeMap<(FnId, Span), Vec<&'a CallSite>>;
type Incoming<'a> = BTreeMap<FnId, Vec<(&'a CallSite, bool)>>;
struct Owners<'tree, 'src, 'a> {
    cxx: &'a Program,
    unit: FileId,
    source: &'src str,
    arguments: BTreeMap<Span, Vec<(Node<'tree>, Node<'tree>)>>,
    incoming: &'a Incoming<'a>,
    registrar_calls: &'a RegistrarCalls<'a>,
    returns: BTreeMap<FnId, Vec<Returned<'src>>>,
}

impl<'tree, 'src> Owners<'tree, 'src, '_> {
    fn returned(
        &self,
        site: &CallSite,
        call: &Call<'_, '_>,
        kind: AniBinding,
        value: Node<'_>,
        span: Span,
    ) -> Option<&'src str> {
        if value.kind() != "call_expression" {
            return None;
        }
        let args = children(value.child_by_field_name("arguments")?);
        let [env] = args.as_slice() else { return None };
        if text(*env, self.source) != call.receiver {
            return None;
        }
        let symbols = &self.cxx.symbols;
        let [edge] = self.registrar_calls.get(&(site.caller, span))?.as_slice() else {
            return None;
        };
        if !edge.is_direct {
            return None;
        }
        let targets = symbols.callees_in_tu(edge, Some(&self.cxx.types), self.unit);
        let [target] = targets.as_slice() else {
            return None;
        };
        let [origin] = self.returns.get(target)?.as_slice() else {
            return None;
        };
        let [param] = symbols.function(*target).params.as_slice() else {
            return None;
        };
        (origin.lookup == kind.lookup() && symbols.variable(*param).name == origin.env)
            .then_some(origin.owner)
    }

    fn forwarded(
        &self,
        site: &CallSite,
        call: &Call<'_, '_>,
        kind: AniBinding,
        handle: &str,
        lookup: impl Fn(&Call<'tree, 'src>, FnId, Node<'tree>) -> Option<&'src str>,
    ) -> Option<&'src str> {
        let registrar = self.cxx.symbols.function(site.caller);
        let slot = |name: &str| {
            registrar
                .params
                .iter()
                .position(|&id| self.cxx.symbols.variable(id).name == name)
        };
        let handle_slot = slot(handle)?;
        let env_slot = slot(call.receiver)?;
        let mut owner = None;
        for &(edge, unique) in self.incoming.get(&site.caller)? {
            if !unique
                || self
                    .cxx
                    .symbols
                    .call_translation_units(edge)
                    .any(|tu| tu != self.unit)
            {
                return None;
            }
            let [(outer, invoke)] = self
                .arguments
                .get(&edge.expansion_span.unwrap_or(edge.span))?
                .as_slice()
            else {
                return None;
            };
            let args = children(invoke.child_by_field_name("arguments")?);
            let actual = |index: usize| {
                let index = index.checked_sub(usize::from(edge.args_bound_past_this))?;
                let arg: Node<'_> = *args.get(index)?;
                (arg.kind() == "identifier").then(|| text(arg, self.source))
            };
            let name = actual(handle_slot)?;
            let env = actual(env_slot)?;
            let mut finds = descendants(*outer)
                .filter_map(|n| Call::parse(n, self.source))
                .filter(|find| find.matches_owner(kind, env, name, *invoke, self.source));
            let find = finds.next()?;
            if finds.next().is_some()
                || !stable_local(*outer, *invoke, name, Some(find.node), self.source)
            {
                return None;
            }
            let found = lookup(&find, edge.caller, *outer)?;
            if owner.replace(found).is_some_and(|old| old != found) {
                return None;
            }
        }
        owner
    }
}

struct Registration<'tree, 'src> {
    owner: &'src str,
    entries: Vec<Entry<'tree, 'src>>,
    file_scope: Option<String>,
}

struct Entry<'tree, 'src> {
    node: Node<'tree>,
    name: &'src str,
    signature: Option<String>,
    implementation: Result<Implementation, String>,
}

struct Implementation {
    name: String,
    is_template: bool,
}

#[allow(clippy::too_many_arguments)]
fn registration<'tree, 'src>(
    body: Node<'tree>,
    call: &Call<'tree, 'src>,
    source: &'src str,
    signatures: &BTreeMap<&str, (Node<'tree>, String)>,
    is_parameter: impl Fn(&str) -> bool,
    owner: impl FnOnce(&str) -> Option<(Option<Node<'tree>>, &'src str)>,
    is_file_table: impl Fn(&Call<'tree, 'src>, Node<'tree>) -> bool,
    argument_is_copy: impl Fn(Node<'tree>, usize, &str) -> bool,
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
    let (binding, owner) = owner(handle)?;
    let local = initializer(body, table.receiver, call.node, source);
    let table_init = local.or_else(|| {
        if is_parameter(table.receiver) {
            return None;
        }
        // Only file-scope immutable tables in the same lexical scope.
        let scope = body.parent()?.parent()?;
        if !matches!(scope.kind(), "translation_unit" | "declaration_list") {
            return None;
        }
        let init = initializer(scope, table.receiver, call.node, source)?;
        (children(init.parent()?)
            .iter()
            .any(|&n| matches!(text(n, source), "const" | "constexpr"))
            && is_file_table(&table, init))
        .then_some(init)
    })?;
    let mut list = table_init.child_by_field_name("value")?;
    if list.kind() == "compound_literal_expression"
        && is_std_array(list.child_by_field_name("type")?, source)
    {
        list = list.child_by_field_name("value")?;
    }
    if list.kind() != "initializer_list" || list.has_error() {
        return None;
    }
    let mentions_table = |node| {
        descendants(node)
            .any(|part| part.kind() == "identifier" && text(part, source) == table.receiver)
    };
    if !stable_local(body, call.node, handle, binding, source)
        || !stable_local(body, call.node, table.receiver, local, source)
        || descendants(body)
            .take_while(|node| node.start_byte() < call.node.start_byte())
            .any(|earlier| {
                // An enclosing expression consumes the binder result after the call.
                if earlier.end_byte() > call.node.end_byte() {
                    return false;
                }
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
        .map(|node| entry(node, source, signatures))
        .collect::<Option<Vec<_>>>()?;
    let file_scope = local.is_none().then(|| namespace_scope(table_init, source));
    Some(Registration {
        owner,
        entries,
        file_scope,
    })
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
    calls: &RegistrarCalls,
    registrar: FnId,
    unit: FileId,
    span: Span,
    index: usize,
    name: &str,
) -> bool {
    let symbols = &cxx.symbols;
    let mut sites = calls
        .get(&(registrar, span))
        .into_iter()
        .flatten()
        .copied()
        .filter(|site| symbols.call_translation_units(site).any(|tu| tu == unit));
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

fn namespace_scope(node: Node<'_>, source: &str) -> String {
    let mut namespaces: Vec<_> = std::iter::successors(node.parent(), |node| node.parent())
        .filter(|node| node.kind() == "namespace_definition")
        .filter_map(|node| node.child_by_field_name("name"))
        .collect();
    namespaces.reverse();
    namespaces
        .into_iter()
        .flat_map(|node| text(node, source).split("::"))
        .map(str::trim)
        .map(|part| {
            part.strip_prefix("inline")
                .filter(|rest| rest.starts_with(char::is_whitespace))
                .map_or(part, str::trim_start)
        })
        .collect::<Vec<_>>()
        .join("::")
}

// Preprocessing may insert whitespace between a scope operator and its name.
fn scoped_lookup<T>(
    node: Node<'_>,
    source: &str,
    spelling: &str,
    lookup: impl Fn(&str) -> Option<T>,
) -> Option<T> {
    let name = spelling
        .split("::")
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("::");
    if let Some(absolute) = name.strip_prefix("::") {
        return lookup(absolute);
    }
    let namespaces = namespace_scope(node, source);
    let mut scope = namespaces.as_str();
    while !scope.is_empty() {
        if let Some(value) = lookup(&format!("{scope}::{name}")) {
            return Some(value);
        }
        scope = scope.rsplit_once("::").map_or("", |(parent, _)| parent);
    }
    lookup(&name)
}

fn owner_write_targets<'tree>(root: Node<'tree>, source: &str) -> Vec<Node<'tree>> {
    descendants(root)
        .filter_map(|node| match node.kind() {
            "assignment_expression" => node.child_by_field_name("left"),
            "update_expression" => node.child_by_field_name("argument"),
            "pointer_expression" if text(node, source).starts_with('&') => {
                node.child_by_field_name("argument")
            }
            // Constructor arguments and aggregate elements may bind reference
            // members even when the member declaration is in another file.
            "field_initializer" => children(node)
                .into_iter()
                .find(|child| child.kind() == "argument_list"),
            "initializer_list" => Some(node),
            "init_declarator" | "field_declaration" | "optional_parameter_declaration"
                if node
                    .child_by_field_name("declarator")
                    .is_some_and(|declarator| {
                        descendants(declarator).any(|part| part.kind() == "reference_declarator")
                    }) =>
            {
                node.child_by_field_name("value")
                    .or_else(|| node.child_by_field_name("default_value"))
            }
            _ => None,
        })
        .collect()
}

fn writes_owner(
    program: &Program,
    unit: FileId,
    target: Node<'_>,
    source: &str,
    owner: &trace_ir::Variable,
) -> bool {
    let mut pending = vec![target];
    while let Some(node) = pending.pop() {
        match node.kind() {
            "identifier" if text(node, source) == owner.name => {
                if !has_owner_shadow(node, source, owner) {
                    return true;
                }
            }
            "identifier" | "subscript_expression" => {}
            "field_expression" => {
                // An ordinary member or the object used to reach it does
                // not name the file-static pointer's storage.
                if owner.is_static_member
                    && node
                        .child_by_field_name("field")
                        .is_some_and(|field| text(field, source) == owner.name)
                {
                    return true;
                }
            }
            "qualified_identifier" => {
                let spelling = text(node, source);
                if spelling
                    .rsplit("::")
                    .next()
                    .is_none_or(|leaf| leaf.trim() != owner.name)
                {
                    continue;
                }
                let binding = scoped_lookup(node, source, spelling, |name| {
                    program
                        .symbols
                        .file_static_named(unit, name)
                        .or_else(|| program.symbols.global_named(owner.target, name))
                });
                if binding.is_some_and(|id| id != owner.id) {
                    continue;
                }
                return true;
            }
            _ => pending.extend(children(node)),
        }
    }
    false
}

fn declared_binding(mut node: Node<'_>) -> Option<Node<'_>> {
    loop {
        match node.kind() {
            "identifier" | "field_identifier" | "qualified_identifier" => return Some(node),
            "reference_declarator" | "parenthesized_declarator" => {
                node = node
                    .named_children(&mut node.walk())
                    .find(|child| !child.is_extra())?;
            }
            _ => node = node.child_by_field_name("declarator")?,
        }
    }
}

fn has_owner_shadow(node: Node<'_>, source: &str, owner: &trace_ir::Variable) -> bool {
    let declares = |declaration: Node<'_>| {
        declaration
            .children_by_field_name("declarator", &mut declaration.walk())
            .filter_map(declared_binding)
            .any(|binding| {
                matches!(binding.kind(), "identifier" | "field_identifier")
                    && text(binding, source) == owner.name
            })
    };
    let local = |stmt: Node<'_>| {
        stmt.kind() == "declaration"
            && declares(stmt)
            && !children(stmt)
                .into_iter()
                .any(|part| text(part, source) == "extern")
    };
    std::iter::successors(Some(node), |child| child.parent()).any(|child| {
        let Some(parent) = child.parent() else {
            return false;
        };
        if parent.kind() == "compound_statement" {
            return std::iter::successors(child.prev_named_sibling(), |stmt| {
                stmt.prev_named_sibling()
            })
            .any(local);
        }
        if parent.kind() == "for_statement" {
            return parent
                .child_by_field_name("initializer")
                .is_some_and(|init| init != child && local(init));
        }
        if parent.kind() == "field_declaration_list" && !owner.is_static_member {
            return children(parent)
                .into_iter()
                .any(|field| field.kind() == "field_declaration" && declares(field));
        }
        if !matches!(parent.kind(), "function_definition" | "lambda_expression")
            || parent.child_by_field_name("body") != Some(child)
        {
            return false;
        }
        parent
            .child_by_field_name("declarator")
            .filter(|declarator| {
                declarator.kind() == "abstract_function_declarator"
                    || declarator
                        .child_by_field_name("declarator")
                        .is_some_and(|name| {
                            matches!(
                                name.kind(),
                                "identifier" | "field_identifier" | "qualified_identifier"
                            )
                        })
            })
            .and_then(|declarator| declarator.child_by_field_name("parameters"))
            .is_some_and(|params| children(params).into_iter().any(declares))
    })
}

fn owner_constants<'src>(
    root: Node<'_>,
    source: &'src str,
    position: impl Fn(Node<'_>) -> Option<Span>,
) -> OwnerConstants<'src> {
    let mut conflicts = BTreeSet::new();
    let mut constants = BTreeMap::new();
    for (identity, value) in descendants(root)
        .filter(|node| node.kind() == "declaration")
        .flat_map(|node| {
            let children = children(node);
            let constexpr = children
                .iter()
                .any(|&part| text(part, source) == "constexpr");
            let const_char = children.iter().any(|&part| text(part, source) == "const")
                && children.iter().any(|&part| text(part, source) == "char");
            children
                .into_iter()
                .map(move |child| (child, constexpr, const_char))
        })
        .filter(|(node, _, _)| node.kind() == "init_declarator")
        .filter_map(|(node, constexpr, const_char)| {
            let declarator = node.child_by_field_name("declarator")?;
            let name = declarator_name(declarator)?;
            let value = literal(node.child_by_field_name("value")?, source)?;
            // C++ lowering anchors initialized variables at the declarator,
            // which can begin with `*` before the identifier.
            let span = position(node)?;
            let name = text(name, source);
            let immutable = constexpr || (const_char && declarator.kind() == "array_declarator");
            (immutable || declarator.kind() == "pointer_declarator")
                .then_some(((span, name), (value, immutable)))
        })
    {
        if constants.insert(identity, value).is_some() {
            conflicts.insert(identity);
        }
    }
    constants.retain(|identity, _| !conflicts.contains(identity));
    constants
}

fn descriptor_fields<'tree>(node: Node<'tree>, source: &str) -> Option<[Node<'tree>; 3]> {
    if node.kind() != "compound_literal_expression"
        || text(node.child_by_field_name("type")?, source) != "ani_native_function"
    {
        return None;
    }
    children(node.child_by_field_name("value")?).try_into().ok()
}

fn signature_constants<'tree, 'src>(
    root: Node<'tree>,
    source: &'src str,
) -> BTreeMap<&'src str, (Node<'tree>, String)> {
    let mut candidates = BTreeMap::new();
    let mut declarations = children(root);
    // A file-scope unnamed namespace makes its members visible in this TU.
    for namespace in children(root).into_iter().filter(|node| {
        node.kind() == "namespace_definition" && node.child_by_field_name("name").is_none()
    }) {
        declarations.extend(
            namespace
                .child_by_field_name("body")
                .into_iter()
                .flat_map(children),
        );
    }
    for declaration in declarations
        .into_iter()
        .filter(|node| node.kind() == "declaration")
    {
        let qualifiers = children(declaration);
        if !qualifiers
            .iter()
            .any(|&node| matches!(text(node, source), "const" | "constexpr"))
            || !qualifiers.iter().any(|&node| text(node, source) == "char")
            || qualifiers
                .iter()
                .any(|&node| text(node, source) == "volatile")
        {
            continue;
        }
        for node in qualifiers
            .into_iter()
            .filter(|node| node.kind() == "init_declarator")
        {
            let Some(array) = node
                .child_by_field_name("declarator")
                .filter(|node| node.kind() == "array_declarator")
            else {
                continue;
            };
            let Some(name) = array
                .child_by_field_name("declarator")
                .filter(|node| node.kind() == "identifier")
            else {
                continue;
            };
            let Some(value) = node
                .child_by_field_name("value")
                .and_then(|value| literal_string(value, source))
            else {
                continue;
            };
            candidates.insert(text(name, source), (name, value));
        }
    }
    // Only accept unqualified names whose uses are all ANI signature slots.
    // Another declaration, alias, write, or qualified use invalidates the name.
    for node in descendants(root) {
        if candidates.is_empty() {
            break;
        }
        if !matches!(
            node.kind(),
            "identifier" | "field_identifier" | "type_identifier" | "namespace_identifier"
        ) {
            continue;
        }
        let name = text(node, source);
        if let Some((declaration, _)) = candidates.get(name) {
            if *declaration != node
                && !node
                    .parent()
                    .and_then(|values| values.parent())
                    .and_then(|descriptor| descriptor_fields(descriptor, source))
                    .is_some_and(|[_, signature, _]| signature == node)
            {
                candidates.remove(name);
            }
        }
    }
    candidates
}

fn entry<'tree, 'src>(
    node: Node<'tree>,
    source: &'src str,
    signatures: &BTreeMap<&str, (Node<'tree>, String)>,
) -> Option<Entry<'tree, 'src>> {
    let [name, signature, implementation] = descriptor_fields(node, source)?;
    let name = literal(name, source)?;
    let parsed_signature = if text(signature, source) == "nullptr" {
        Some(None)
    } else {
        literal_string(signature, source)
            .or_else(|| {
                let (declaration, value) = signatures.get(text(signature, source))?;
                (signature.kind() == "identifier"
                    && declaration.end_byte() < signature.start_byte())
                .then(|| value.clone())
            })
            .map(Some)
    };
    let named = if parsed_signature.is_none() {
        Err(format!(
            "unsupported ANI signature expression {}",
            text(signature, source)
        ))
    } else {
        implementation_name(implementation, source).ok_or_else(|| {
            format!(
                "unsupported ANI implementation expression {}",
                text(implementation, source)
            )
        })
    };
    Some(Entry {
        node,
        name,
        signature: parsed_signature.flatten(),
        implementation: named,
    })
}

fn implementation_name(mut target: Node<'_>, source: &str) -> Option<Implementation> {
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
    let mut leaf = target;
    while leaf.kind() == "qualified_identifier" {
        leaf = leaf.child_by_field_name("name")?;
    }
    let is_template = matches!(leaf.kind(), "template_function" | "template_method");
    let end = if is_template {
        leaf.child_by_field_name("name")?.end_byte()
    } else if leaf.kind() == "identifier" {
        leaf.end_byte()
    } else {
        return None;
    };
    let name = source[target.start_byte()..end]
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
    if !name.trim_start_matches("::").split("::").all(identifier) {
        return None;
    }
    Some(Implementation { name, is_template })
}
