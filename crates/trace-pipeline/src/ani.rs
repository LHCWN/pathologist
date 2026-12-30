//! Match explicit ANI bindings against indexed ArkTS declarations.

use crate::bridge_source::{
    callee_name, children, declarator_name, descendants, file_ids, is_std_array, literal,
    literal_string, resolve_implementation, resolve_implementation_in_scope, shared_library_owners,
    stable_local, text, ConfiguredSource, SourceViews,
};
use crate::bridges::{AniBinding, AniDeclaration, AniRegistrations, RegistrationFact};
use std::cell::RefCell;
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
    let mut chain_positions = BTreeMap::<(Span, &'static str), Vec<&CallSite>>::new();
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
        } else if let Some(name) = match name {
            "BuildNamespace" => Some("BuildNamespace"),
            "BuildSignatureDescriptor" => Some("BuildSignatureDescriptor"),
            "Descriptor" => Some("Descriptor"),
            "c_str" => Some("c_str"),
            _ => None,
        } {
            chain_positions.entry((span, name)).or_default().push(site);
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
    let builder_evidence = BuilderEvidence::new(views);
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
                            &builder_evidence,
                            &file_ids,
                            unit,
                            &chain_positions,
                            &position,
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
                                &builder_evidence,
                                &file_ids,
                                unit,
                                &chain_positions,
                                &position,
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
                    |node| {
                        local_signature_value(
                            cxx,
                            &builder_evidence,
                            &file_ids,
                            unit,
                            site.caller,
                            node,
                            call.node,
                            body,
                            source,
                            &chain_positions,
                            &position,
                        )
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
fn lookup_name<'tree, 'src>(
    program: &Program,
    site: &CallSite,
    find: &Call<'tree, 'src>,
    source: &'src str,
    constants: &OwnerConstants<'src>,
    header_constants: &'src BTreeMap<(Span, String), String>,
    unstable_owners: &BTreeSet<trace_ir::VarId>,
    body: Node<'tree>,
    builder: &BuilderEvidence<'_>,
    file_ids: &BTreeMap<&Path, FileId>,
    unit: FileId,
    chain_positions: &BTreeMap<(Span, &'static str), Vec<&CallSite>>,
    position: &impl Fn(Node<'tree>) -> Option<Span>,
) -> Option<&'src str> {
    let arg = *find.args.first()?;
    if let Some(name) = literal(arg, source) {
        return Some(name);
    }
    if let Some(name) = descriptor_owner(
        program,
        builder,
        file_ids,
        unit,
        site,
        find,
        body,
        source,
        chain_positions,
        position,
    ) {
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

struct MethodCall<'tree, 'src> {
    node: Node<'tree>,
    receiver_name: &'src str,
    args: Vec<Node<'tree>>,
}

fn method_call<'tree, 'src>(
    node: Node<'tree>,
    source: &'src str,
    method: &str,
) -> Option<MethodCall<'tree, 'src>> {
    if node.kind() != "call_expression" {
        return None;
    }
    let function = node.child_by_field_name("function")?;
    if function.kind() != "field_expression" {
        return None;
    }
    let field = function.child_by_field_name("field")?;
    if text(field, source) != method {
        return None;
    }
    let receiver = function.child_by_field_name("argument")?;
    if receiver.kind() != "identifier" {
        return None;
    }
    let args = children(node.child_by_field_name("arguments")?);
    Some(MethodCall {
        node,
        receiver_name: text(receiver, source),
        args,
    })
}

fn build_namespace_call<'tree, 'src>(node: Node<'tree>, source: &'src str) -> Option<&'src str> {
    if node.kind() != "call_expression" {
        return None;
    }
    let mut callee = node.child_by_field_name("function")?;
    if callee.kind() == "qualified_identifier" {
        loop {
            match callee.kind() {
                "qualified_identifier" => callee = callee.child_by_field_name("name")?,
                "identifier" => break,
                _ => return None,
            }
        }
    } else if callee.kind() != "identifier" {
        return None;
    }
    if text(callee, source) != "BuildNamespace" {
        return None;
    }
    let args = children(node.child_by_field_name("arguments")?);
    let [arg] = args.as_slice() else {
        return None;
    };
    literal(*arg, source)
}

fn normalize_qualified_spelling(spelling: &str) -> String {
    spelling
        .split("::")
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("::")
}

fn scoped_type_name(statement: Node<'_>, name: &str, source: &str) -> String {
    let local_scope = std::iter::successors(statement.parent(), |node| node.parent()).any(|node| {
        matches!(
            node.kind(),
            "compound_statement"
                | "function_definition"
                | "lambda_expression"
                | "class_specifier"
                | "struct_specifier"
                | "union_specifier"
        )
    });
    let prefix = namespace_scope(statement, source);
    if local_scope || prefix.is_empty() {
        name.to_owned()
    } else {
        format!("{prefix}::{name}")
    }
}

fn expected_type_spelling(node: Option<Node<'_>>, source: &str) -> Option<String> {
    node.map(|node| normalize_qualified_spelling(text(node, source)))
}

fn statement_shadows_name(
    statement: Node<'_>,
    name: &str,
    expected_owner: &str,
    source: &str,
) -> bool {
    match statement.kind() {
        "class_specifier" | "struct_specifier" | "union_specifier" | "enum_specifier" => {
            statement
                .child_by_field_name("name")
                .is_some_and(|node| text(node, source).trim() == name)
                && scoped_type_name(statement, name, source) != expected_owner
        }
        "namespace_definition" => statement.child_by_field_name("name").is_some_and(|node| {
            let qualified = normalize_qualified_spelling(text(node, source));
            qualified.split("::").next() == Some(name) && qualified != expected_owner
        }),
        "alias_declaration" => {
            let alias = statement
                .child_by_field_name("name")
                .map(|node| normalize_qualified_spelling(text(node, source)));
            alias.as_deref() == Some(name)
                && expected_type_spelling(statement.child_by_field_name("type"), source).as_deref()
                    != Some(expected_owner)
        }
        "type_definition" => {
            let declares = {
                let mut cursor = statement.walk();
                let matched = statement
                    .children_by_field_name("declarator", &mut cursor)
                    .filter_map(declarator_name)
                    .any(|node| text(node, source) == name);
                matched
            };
            declares
                && expected_type_spelling(statement.child_by_field_name("type"), source).as_deref()
                    != Some(expected_owner)
        }
        "declaration" | "field_declaration" => {
            if let Some(child) = children(statement).into_iter().find(|child| {
                matches!(
                    child.kind(),
                    "class_specifier" | "struct_specifier" | "union_specifier" | "enum_specifier"
                ) && child
                    .child_by_field_name("name")
                    .is_some_and(|node| text(node, source).trim() == name)
            }) {
                return scoped_type_name(statement, name, source) != expected_owner
                    && child.child_by_field_name("name").is_some();
            }
            if children(statement).into_iter().any(|child| {
                child.kind() == "alias_declaration"
                    && statement_shadows_name(child, name, expected_owner, source)
            }) {
                return true;
            }
            let declared = {
                let mut cursor = statement.walk();
                let matched = statement
                    .children_by_field_name("declarator", &mut cursor)
                    .filter_map(declarator_name)
                    .any(|node| text(node, source) == name);
                matched
            };
            declared
        }
        "function_definition" => statement
            .child_by_field_name("declarator")
            .and_then(declarator_name)
            .is_some_and(|node| text(node, source) == name),
        _ => false,
    }
}

fn local_shadow_at(node: Node<'_>, name: &str, expected_owner: &str, source: &str) -> bool {
    let mut child = node;
    let mut parent = node.parent();
    while let Some(scope) = parent {
        if matches!(
            scope.kind(),
            "compound_statement" | "declaration_list" | "translation_unit"
        ) {
            let mut previous = child.prev_named_sibling();
            while let Some(statement) = previous {
                if statement_shadows_name(statement, name, expected_owner, source) {
                    return true;
                }
                previous = statement.prev_named_sibling();
            }
        }
        child = scope;
        parent = scope.parent();
    }
    false
}

fn build_namespace_callee_shadowed(call: Node<'_>, source: &str) -> bool {
    let Some(function) = call.child_by_field_name("function") else {
        return true;
    };
    let spelling = normalize_qualified_spelling(text(function, source));
    let parts: Vec<_> = spelling.split("::").collect();
    if parts.len() < 2 {
        return false;
    }
    let owner = parts[..parts.len() - 1].join("::");
    let expected_owner = "arkts::ani_signature::Builder";
    if owner == expected_owner {
        return false;
    }
    let leaf_owner = parts[parts.len() - 2];
    local_shadow_at(call, leaf_owner, expected_owner, source)
}

fn lookup_repeated_with_later_identifiers(
    find: Node<'_>,
    first: &str,
    second: &str,
    source: &str,
) -> bool {
    let mut ancestor = find.parent();
    while let Some(node) = ancestor {
        if matches!(
            node.kind(),
            "for_statement" | "for_range_loop" | "while_statement" | "do_statement"
        ) && descendants(node).any(|part| {
            part.start_byte() >= find.end_byte()
                && part.kind() == "identifier"
                && matches!(text(part, source), name if name == first || name == second)
        }) {
            return true;
        }
        ancestor = node.parent();
    }
    false
}

fn chain_site<'a, 'tree>(
    positions: &BTreeMap<(Span, &'static str), Vec<&'a CallSite>>,
    name: &'static str,
    node: Node<'tree>,
    position: &impl Fn(Node<'tree>) -> Option<Span>,
    caller: FnId,
) -> Option<&'a CallSite> {
    let span = position(node)?;
    let sites = positions.get(&(span, name))?;
    let mut matches = sites.iter().copied().filter(|site| site.caller == caller);
    let site = matches.next()?;
    matches.next().is_none().then_some(site)
}

fn unique_callee(program: &Program, site: &CallSite, unit: FileId) -> Option<FnId> {
    let targets = program
        .symbols
        .callees_in_tu(site, Some(&program.types), unit);
    let [target] = targets.as_slice() else {
        return None;
    };
    Some(*target)
}

fn described_class_name(program: &Program, type_id: TypeId) -> Option<&str> {
    match program.types.get(type_id).desc.as_ref() {
        TypeDesc::Struct { name, .. } | TypeDesc::Union { name, .. } => Some(name.as_str()),
        _ => None,
    }
}

fn identifiers_between(body: Node<'_>, start: usize, end: usize, name: &str, source: &str) -> bool {
    descendants(body).any(|node| {
        node.kind() == "identifier"
            && node.start_byte() >= start
            && node.start_byte() < end
            && text(node, source) == name
    })
}

fn only_signature_reads_between(
    body: Node<'_>,
    start: usize,
    end: usize,
    name: &str,
    source: &str,
) -> bool {
    descendants(body).all(|node| {
        if node.kind() != "identifier"
            || node.start_byte() < start
            || node.start_byte() >= end
            || text(node, source) != name
        {
            return true;
        }
        let Some(access) = node
            .parent()
            .filter(|parent| parent.kind() == "field_expression")
        else {
            return false;
        };
        let Some(call) = access
            .parent()
            .filter(|parent| parent.kind() == "call_expression")
        else {
            return false;
        };
        access.child_by_field_name("argument") == Some(node)
            && access
                .child_by_field_name("field")
                .is_some_and(|field| text(field, source) == "c_str")
            && call.child_by_field_name("function") == Some(access)
            && call
                .child_by_field_name("arguments")
                .is_some_and(|args| children(args).is_empty())
    })
}

type ScanKey = (usize, usize, String);

#[derive(Clone)]
struct ScannedDeclaration {
    tokens: Vec<trace_preproc::TokenKind>,
    node_span: Option<Span>,
    binding_span: Option<Span>,
    parameter_count: Option<usize>,
    parameter_is_text: bool,
}

#[derive(Clone, Default)]
struct DeclarationScan {
    declarations: Vec<ScannedDeclaration>,
}

struct BuilderEvidence<'a> {
    views: &'a SourceViews,
    units: Vec<(PathBuf, Vec<crate::bridge_source::ConfiguredSource>)>,
    scans: RefCell<BTreeMap<ScanKey, Option<DeclarationScan>>>,
}

impl<'a> BuilderEvidence<'a> {
    fn new(views: &'a SourceViews) -> Self {
        Self {
            views,
            units: views.builder_units(),
            scans: RefCell::default(),
        }
    }

    fn file_seen_without_builder_markers(&self, path: &Path) -> bool {
        self.views.file_seen_without_builder_markers(path)
    }

    fn scan_view(
        &self,
        unit_index: usize,
        variant_index: usize,
        view: &ConfiguredSource,
        file_ids: &BTreeMap<&Path, FileId>,
        expected: &str,
    ) -> Option<DeclarationScan> {
        let key = (unit_index, variant_index, expected.to_owned());
        if let Some(cached) = self.scans.borrow().get(&key) {
            return cached.clone();
        }
        let scan = view.parse().ok().map(|parsed| {
            let source = parsed.source.as_ref();
            let declarations = qualified_declarations(parsed.tree.root_node(), source, expected)
                .into_iter()
                .map(|(node, binding, qualified)| {
                    let node_span = view.position(file_ids, node);
                    let binding_span = view.position(file_ids, binding);
                    let mut tokens = vec![trace_preproc::TokenKind::Identifier(qualified)];
                    tokens.extend(
                        trace_preproc::Lexer::new(
                            &source[node.byte_range()],
                            trace_preproc::Language::Cpp,
                        )
                        .tokenize()
                        .into_iter()
                        .filter(|token| {
                            !token.is_newline()
                                && !matches!(token.kind, trace_preproc::TokenKind::Eof)
                        })
                        .map(|token| token.kind),
                    );
                    let (parameter_count, parameter_is_text) =
                        declaration_parameter_info(binding, source)
                            .map_or((None, false), |(count, text)| (Some(count), text));
                    ScannedDeclaration {
                        tokens,
                        node_span,
                        binding_span,
                        parameter_count,
                        parameter_is_text,
                    }
                })
                .collect();
            DeclarationScan { declarations }
        });
        self.scans.borrow_mut().insert(key, scan.clone());
        scan
    }

    fn declaration_is_source_backed(
        &self,
        program: &Program,
        file_ids: &BTreeMap<&Path, FileId>,
        unit: FileId,
        id: FnId,
        expected: &'static str,
    ) -> bool {
        if program.symbols.is_synthetic_function(id) {
            return false;
        }
        let function = program.symbols.function(id);
        let mut requirements = BTreeSet::from([(function.span.file, function.span)]);
        let Some(unit_info) = program.symbols.files.get(unit.0 as usize) else {
            return false;
        };
        let unit_path = &unit_info.path;
        for (unit_index, (path, variants)) in self.units.iter().enumerate() {
            if path != unit_path {
                continue;
            }
            for (variant_index, view) in variants.iter().enumerate() {
                let Some(scan) =
                    self.scan_view(unit_index, variant_index, view, file_ids, expected)
                else {
                    return false;
                };
                for declaration in scan.declarations {
                    if let Some(span) = declaration.binding_span.or(declaration.node_span) {
                        requirements.insert((span.file, span));
                    }
                }
            }
        }
        for (file, target_span) in requirements {
            let Some(info) = program.symbols.files.get(file.0 as usize) else {
                return false;
            };
            let path = &info.path;
            if self.file_seen_without_builder_markers(path) {
                return false;
            }
            let mut expected_tokens = None;
            for (unit_index, (_, variants)) in self.units.iter().enumerate() {
                for (variant_index, view) in variants.iter().enumerate() {
                    if !view.has_file(path) {
                        continue;
                    }
                    let Some(scan) =
                        self.scan_view(unit_index, variant_index, view, file_ids, expected)
                    else {
                        return false;
                    };
                    let mut tokens = Vec::new();
                    let mut span_matches = false;
                    for declaration in scan.declarations {
                        let Some(node_span) = declaration.node_span else {
                            continue;
                        };
                        if node_span.file != file {
                            continue;
                        }
                        if node_span == target_span || declaration.binding_span == Some(target_span)
                        {
                            span_matches = true;
                        }
                        if !tokens.contains(&declaration.tokens) {
                            tokens.push(declaration.tokens);
                        }
                    }
                    if tokens.is_empty() || !span_matches {
                        return false;
                    }
                    if expected_tokens.as_ref().is_some_and(|old| *old != tokens) {
                        return false;
                    }
                    expected_tokens = Some(tokens);
                }
            }
            if expected_tokens.is_none() {
                return false;
            }
        }
        true
    }
}

fn declared_binding_leaf<'a>(binding: Node<'_>, source: &'a str) -> Option<&'a str> {
    let leaf = if binding.kind() == "qualified_identifier" {
        let mut current = binding;
        while current.kind() == "qualified_identifier" {
            current = current.child_by_field_name("name")?;
        }
        current
    } else {
        binding
    };
    matches!(leaf.kind(), "identifier" | "field_identifier").then(|| text(leaf, source))
}

fn qualified_declaration_name(
    binding: Node<'_>,
    declaration: Node<'_>,
    source: &str,
) -> Option<String> {
    let raw = text(binding, source);
    let absolute = raw.trim_start().starts_with("::");
    let declared = raw
        .split("::")
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("::");
    if declared.is_empty() {
        return None;
    }
    let mut levels = Vec::new();
    for ancestor in std::iter::successors(declaration.parent(), |node| node.parent()) {
        match ancestor.kind() {
            "namespace_definition" => {
                let Some(name) = ancestor.child_by_field_name("name") else {
                    continue;
                };
                let spelling = text(name, source)
                    .split("::")
                    .map(str::trim)
                    .map(|part| {
                        part.strip_prefix("inline")
                            .filter(|rest| rest.starts_with(char::is_whitespace))
                            .map_or(part, str::trim_start)
                    })
                    .collect::<Vec<_>>()
                    .join("::");
                if !spelling.is_empty() {
                    levels.push(spelling);
                }
            }
            "class_specifier" | "struct_specifier" => {
                let Some(name) = ancestor.child_by_field_name("name") else {
                    continue;
                };
                let spelling = text(name, source).trim();
                if !spelling.is_empty() {
                    levels.push(spelling.to_owned());
                }
            }
            _ => {}
        }
    }
    levels.reverse();
    let prefix = levels.join("::");
    if absolute || prefix.is_empty() || declared.starts_with(&format!("{prefix}::")) {
        Some(declared)
    } else {
        Some(format!("{prefix}::{declared}"))
    }
}

fn is_function_declarator(node: Node<'_>) -> bool {
    node.kind() == "function_declarator"
        || descendants(node).any(|child| child.kind() == "function_declarator")
}

fn qualified_declarations<'tree>(
    root: Node<'tree>,
    source: &str,
    expected: &str,
) -> Vec<(Node<'tree>, Node<'tree>, String)> {
    let leaf = expected.rsplit("::").next().unwrap_or(expected);
    let mut found = Vec::new();
    for node in descendants(root) {
        let binding = match node.kind() {
            "function_definition" => node
                .child_by_field_name("declarator")
                .filter(|&declarator| is_function_declarator(declarator))
                .and_then(declared_binding)
                .filter(|&binding| declared_binding_leaf(binding, source) == Some(leaf)),
            "declaration" | "field_declaration" => {
                let mut cursor = node.walk();
                let binding = node
                    .children_by_field_name("declarator", &mut cursor)
                    .filter(|&declarator| is_function_declarator(declarator))
                    .filter_map(declared_binding)
                    .find(|&binding| declared_binding_leaf(binding, source) == Some(leaf));
                binding
            }
            _ => None,
        };
        let Some(binding) = binding else {
            continue;
        };
        let Some(qualified) = qualified_declaration_name(binding, node, source) else {
            continue;
        };
        let relative_match =
            qualified.contains("::") && expected.ends_with(&format!("::{qualified}"));
        if qualified != expected && !relative_match {
            continue;
        }
        found.push((node, binding, qualified));
    }
    found
}

fn is_standard_string_type(name: &str) -> bool {
    let base = name
        .trim()
        .trim_start_matches("::")
        .split('<')
        .next()
        .unwrap_or_default()
        .trim();
    matches!(
        base,
        "std::string"
            | "std::basic_string"
            | "std::__cxx11::string"
            | "std::__cxx11::basic_string"
            | "std::__1::string"
            | "std::__1::basic_string"
            | "std::__ndk1::string"
            | "std::__ndk1::basic_string"
            | "std::pmr::string"
            | "std::pmr::basic_string"
    )
}

fn is_standard_string_view_type(name: &str) -> bool {
    let base = name
        .trim()
        .trim_start_matches("::")
        .split('<')
        .next()
        .unwrap_or_default()
        .trim();
    matches!(
        base,
        "std::string_view"
            | "std::basic_string_view"
            | "std::__cxx11::string_view"
            | "std::__cxx11::basic_string_view"
            | "std::__1::string_view"
            | "std::__1::basic_string_view"
            | "std::__ndk1::string_view"
            | "std::__ndk1::basic_string_view"
    )
}

fn is_namespace_text_type(program: &Program, type_id: TypeId) -> bool {
    match program.types.get(type_id).desc.as_ref() {
        TypeDesc::Struct { name, .. } | TypeDesc::Union { name, .. } => {
            is_standard_string_view_type(name) || is_standard_string_type(name)
        }
        TypeDesc::Ptr(inner) => matches!(inner.as_ref(), TypeDesc::Char),
        TypeDesc::Array { elem, .. } => matches!(elem.as_ref(), TypeDesc::Char),
        _ => false,
    }
}

fn namespace_text_spelling_ok(spelling: &str) -> bool {
    let compact = spelling
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("")
        .replace("const", "")
        .replace("volatile", "")
        .replace('&', "");
    let compact = compact.trim_start_matches("::");
    let base = compact.split('<').next().unwrap_or(compact);
    matches!(
        base,
        "std::string_view"
            | "std::basic_string_view"
            | "std::__cxx11::string_view"
            | "std::__cxx11::basic_string_view"
            | "std::__1::string_view"
            | "std::__1::basic_string_view"
            | "std::__ndk1::string_view"
            | "std::__ndk1::basic_string_view"
            | "std::string"
            | "std::basic_string"
            | "std::__cxx11::string"
            | "std::__cxx11::basic_string"
            | "std::__1::string"
            | "std::__1::basic_string"
            | "std::__ndk1::string"
            | "std::__ndk1::basic_string"
            | "char*"
    )
}

fn declaration_parameter_info(binding: Node<'_>, source: &str) -> Option<(usize, bool)> {
    let declarator = std::iter::successors(Some(binding), |node| node.parent()).find(|node| {
        node.kind() == "function_declarator" && node.byte_range().contains(&binding.start_byte())
    })?;
    let parameters = declarator.child_by_field_name("parameters")?;
    let params = children(parameters);
    let count = params.len();
    if count != 1 {
        return Some((count, false));
    }
    let parameter = params[0];
    let Some(type_node) = parameter.child_by_field_name("type") else {
        return Some((count, false));
    };
    let spelling = text(type_node, source);
    if namespace_text_spelling_ok(spelling) {
        return Some((count, true));
    }
    let compact_type = spelling
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("")
        .replace("const", "")
        .replace("volatile", "")
        .trim_start_matches("::")
        .to_owned();
    let is_char = matches!(type_node.kind(), "primitive_type" | "sized_type_specifier")
        && compact_type == "char";
    let pointer_or_array = parameter
        .child_by_field_name("declarator")
        .is_some_and(|declarator| {
            let spelling = text(declarator, source);
            matches!(declarator.kind(), "pointer_declarator" | "array_declarator")
                || spelling.contains('*')
                || spelling.contains('[')
        });
    Some((count, is_char && pointer_or_array))
}

impl BuilderEvidence<'_> {
    fn declaration_accepts_args(
        &self,
        program: &Program,
        file_ids: &BTreeMap<&Path, FileId>,
        id: FnId,
        expected: &str,
        expects_text: bool,
    ) -> bool {
        let function = program.symbols.function(id);
        let target_files = [function.file, function.span.file];
        let mut found = false;
        for (unit_index, (_, variants)) in self.units.iter().enumerate() {
            for (variant_index, view) in variants.iter().enumerate() {
                if !target_files.iter().any(|&file| {
                    program
                        .symbols
                        .files
                        .get(file.0 as usize)
                        .is_some_and(|info| view.has_file(&info.path))
                }) {
                    continue;
                }
                let Some(scan) =
                    self.scan_view(unit_index, variant_index, view, file_ids, expected)
                else {
                    return false;
                };
                for declaration in scan.declarations {
                    if declaration.node_span != Some(function.span)
                        && declaration.binding_span != Some(function.span)
                    {
                        continue;
                    }
                    found = true;
                    let ok = if expects_text {
                        declaration.parameter_count == Some(1) && declaration.parameter_is_text
                    } else {
                        declaration.parameter_count == Some(0)
                    };
                    if !ok {
                        return false;
                    }
                }
            }
        }
        found
    }
}

fn namespace_builder_accepts_text(
    program: &Program,
    builder: &BuilderEvidence<'_>,
    file_ids: &BTreeMap<&Path, FileId>,
    _unit: FileId,
    target: FnId,
    expected: &'static str,
) -> bool {
    let function = program.symbols.function(target);
    if let Some(params) = program.symbols.explicit_params(function) {
        return params.len() == 1
            && params
                .get(0)
                .is_some_and(|type_id| is_namespace_text_type(program, type_id));
    }
    builder.declaration_accepts_args(program, file_ids, target, expected, true)
}

fn c_str_owner_matches(program: &Program, target: FnId, string_type: &str) -> bool {
    let function = program.symbols.function(target);
    let Some(owner) = function.name.strip_suffix("::c_str") else {
        return false;
    };
    !function.is_function_template()
        && is_standard_string_type(string_type)
        && is_standard_string_type(owner)
}

fn signature_string_parts(node: Node<'_>, source: &str) -> Option<String> {
    if node.kind() == "initializer_list" {
        let parts = children(node)
            .into_iter()
            .map(|part| literal_string(part, source))
            .collect::<Option<Vec<_>>>()?;
        (!parts.is_empty()).then(|| parts.join("."))
    } else {
        literal_string(node, source)
    }
}

type FluentCall<'tree, 'src> = (&'src str, Vec<Node<'tree>>);
type FluentChain<'tree, 'src> = (&'src str, Vec<FluentCall<'tree, 'src>>);

struct BuilderCall<'tree, 'src> {
    method: &'src str,
    args: Vec<Node<'tree>>,
    requires_reference: bool,
}

fn fluent_chain<'tree, 'src>(
    node: Node<'tree>,
    source: &'src str,
) -> Option<FluentChain<'tree, 'src>> {
    if node.kind() != "call_expression" {
        return None;
    }
    let function = node.child_by_field_name("function")?;
    if function.kind() != "field_expression" {
        return None;
    }
    let field = function.child_by_field_name("field")?;
    let method = text(field, source);
    let receiver = function.child_by_field_name("argument")?;
    let args = children(node.child_by_field_name("arguments")?);
    match receiver.kind() {
        "identifier" => Some((text(receiver, source), vec![(method, args)])),
        "call_expression" => {
            let (base, mut calls) = fluent_chain(receiver, source)?;
            calls.push((method, args));
            Some((base, calls))
        }
        _ => None,
    }
}

fn inside_nested_function(node: Node<'_>, body: Node<'_>) -> bool {
    let mut parent = node.parent();
    while let Some(current) = parent {
        if current == body {
            return false;
        }
        if matches!(current.kind(), "lambda_expression" | "function_definition") {
            return true;
        }
        parent = current.parent();
    }
    false
}

fn chain_has_unstable_control_flow(
    body: Node<'_>,
    start: usize,
    end: usize,
    covered: &[std::ops::Range<usize>],
) -> bool {
    descendants(body).any(|node| {
        let position = node.start_byte();
        if position < start || position >= end || inside_nested_function(node, body) {
            return false;
        }
        match node.kind() {
            "goto_statement" | "labeled_statement" => true,
            "if_statement" | "switch_statement" | "for_statement" | "for_range_loop"
            | "while_statement" | "do_statement" | "try_statement" => {
                let range = node.byte_range();
                covered
                    .iter()
                    .any(|call| range.start <= call.start && range.end >= call.end)
            }
            _ => false,
        }
    })
}

fn signature_builder_calls<'tree, 'src>(
    body: Node<'tree>,
    builder_name: &str,
    start: usize,
    end: usize,
    source: &'src str,
) -> Option<Vec<BuilderCall<'tree, 'src>>> {
    let mut calls = Vec::new();
    let mut covered = Vec::new();
    for statement in children(body) {
        if statement.end_byte() <= start || statement.start_byte() >= end {
            continue;
        }
        let mentions = descendants(statement).any(|node| {
            node.kind() == "identifier"
                && node.start_byte() >= start
                && node.start_byte() < end
                && text(node, source) == builder_name
        });
        if !mentions {
            continue;
        }
        if statement.kind() != "expression_statement" {
            return None;
        }
        let expression = children(statement);
        let [expression] = expression.as_slice() else {
            return None;
        };
        let (base, chain) = fluent_chain(*expression, source)?;
        if base != builder_name {
            return None;
        }
        let count = chain.len();
        for (index, (method, args)) in chain.into_iter().enumerate() {
            calls.push(BuilderCall {
                method,
                args,
                requires_reference: index + 1 < count,
            });
        }
        covered.push(statement.byte_range());
    }
    if chain_has_unstable_control_flow(body, start, end, &covered) {
        return None;
    }
    for node in descendants(body) {
        if node.kind() == "identifier"
            && node.start_byte() >= start
            && node.start_byte() < end
            && text(node, source) == builder_name
            && !covered
                .iter()
                .any(|range| range.contains(&node.start_byte()))
        {
            return None;
        }
    }
    (!calls.is_empty()).then_some(calls)
}

fn signature_from_builder_calls(calls: &[BuilderCall<'_, '_>], source: &str) -> Option<String> {
    let mut params = String::new();
    let mut result = None;
    for call in calls {
        let method = call.method;
        let (is_return, kind) = if let Some(rest) = method.strip_prefix("Add") {
            (false, rest)
        } else {
            (true, method.strip_prefix("SetReturn")?)
        };
        let descriptor = match kind {
            "Class" | "Enum" | "Partial" | "Required" => {
                let [arg] = call.args.as_slice() else {
                    return None;
                };
                let name = signature_string_parts(*arg, source)?;
                let prefix = match kind {
                    "Enum" => "E",
                    "Partial" => "P",
                    _ => "C",
                };
                format!("{prefix}{{{name}}}")
            }
            "Undefined" | "Null" | "Any" | "Boolean" | "Char" | "Byte" | "Short" | "Int"
            | "Long" | "Float" | "Double" => {
                if !call.args.is_empty() {
                    return None;
                }
                match kind {
                    "Undefined" => "C{std.core.Object}".to_owned(),
                    "Null" => "C{std.core.Null}".to_owned(),
                    "Any" => "Y".to_owned(),
                    "Boolean" => "z".to_owned(),
                    "Char" => "c".to_owned(),
                    "Byte" => "b".to_owned(),
                    "Short" => "s".to_owned(),
                    "Int" => "i".to_owned(),
                    "Long" => "l".to_owned(),
                    "Float" => "f".to_owned(),
                    "Double" => "d".to_owned(),
                    _ => unreachable!(),
                }
            }
            _ => return None,
        };
        if is_return {
            result = Some(descriptor);
        } else {
            params.push_str(&descriptor);
        }
    }
    params.push(':');
    if let Some(result) = result {
        params.push_str(&result);
    }
    Some(params)
}

fn signature_builder_call_is_valid(
    program: &Program,
    builder: &BuilderEvidence<'_>,
    file_ids: &BTreeMap<&Path, FileId>,
    unit: FileId,
    target: Option<trace_ir::TargetId>,
    call: &BuilderCall<'_, '_>,
) -> bool {
    let method = call.method;
    let kind = method
        .strip_prefix("Add")
        .or_else(|| method.strip_prefix("SetReturn"));
    let Some(kind) = kind else {
        return false;
    };
    let expects_text = matches!(kind, "Class" | "Enum" | "Partial" | "Required");
    let full_name = format!("arkts::ani_signature::SignatureBuilder::{method}");
    let candidates =
        program
            .symbols
            .resolve_function_candidates_in_target(&full_name, Some(unit), target);
    if candidates.is_empty() {
        return false;
    }
    let mut compatible = Vec::new();
    for id in candidates {
        let function = program.symbols.function(id);
        let accepts = if let Some(params) = program.symbols.explicit_params(function) {
            if expects_text {
                params.len() == 1
                    && params
                        .get(0)
                        .is_some_and(|type_id| is_namespace_text_type(program, type_id))
            } else {
                params.is_empty()
            }
        } else {
            builder.declaration_accepts_args(program, file_ids, id, &full_name, expects_text)
        };
        if accepts {
            compatible.push(id);
        }
    }
    if compatible.is_empty() {
        return false;
    }
    if call.requires_reference {
        return compatible.into_iter().all(|id| {
            let function = program.symbols.function(id);
            program.reference_returns.contains(&id)
                && !program.rvalue_reference_returns.contains(&id)
                && described_class_name(program, function.return_type)
                    == Some("arkts::ani_signature::SignatureBuilder")
        });
    }
    true
}

fn builder_init_is_default(init: Node<'_>, source: &str) -> bool {
    if init.kind() != "init_declarator" {
        return true;
    }
    init.child_by_field_name("value").is_none_or(|value| {
        let spelling = text(value, source).trim();
        spelling == "{}"
            || spelling == "()"
            || (matches!(value.kind(), "argument_list" | "initializer_list")
                && children(value).is_empty())
    })
}

fn signature_builder_declaration<'tree>(
    scope: Node<'tree>,
    name: &str,
    before: Node<'_>,
    source: &str,
) -> Option<Node<'tree>> {
    let mut found = None;
    for declaration in children(scope) {
        if declaration.kind() != "declaration" || declaration.end_byte() > before.start_byte() {
            continue;
        }
        for child in children(declaration) {
            let matched = if child.kind() == "init_declarator" {
                child
                    .child_by_field_name("declarator")
                    .and_then(declarator_name)
                    .is_some_and(|declarator| text(declarator, source) == name)
            } else {
                child.kind() == "identifier" && text(child, source) == name
            };
            if !matched {
                continue;
            }
            if found.is_some() {
                return None;
            }
            found = Some(child);
        }
    }
    found
}

#[allow(clippy::too_many_arguments)]
fn signature_builder_value(
    program: &Program,
    builder: &BuilderEvidence<'_>,
    file_ids: &BTreeMap<&Path, FileId>,
    unit: FileId,
    caller: FnId,
    signature_var: trace_ir::VarId,
    value: Node<'_>,
    body: Node<'_>,
    source: &str,
    chain_positions: &BTreeMap<(Span, &'static str), Vec<&CallSite>>,
    position: &impl Fn(Node<'_>) -> Option<Span>,
) -> Option<String> {
    let build = method_call(value, source, "BuildSignatureDescriptor")?;
    if !build.args.is_empty() {
        return None;
    }
    let builder_name = build.receiver_name;
    let build_site = chain_site(
        chain_positions,
        "BuildSignatureDescriptor",
        build.node,
        position,
        caller,
    )?;
    if !build_site.is_direct || build_site.return_dst != Some(signature_var) {
        return None;
    }
    let builder_var_id = build_site.receiver?;
    let builder_var = program.symbols.variable(builder_var_id);
    if builder_var.fn_id != Some(caller)
        || builder_var.name != builder_name
        || builder_var.is_synthetic
    {
        return None;
    }
    if builder_var.storage != StorageClass::Local {
        return None;
    }
    let builder_binding = signature_builder_declaration(body, builder_name, build.node, source)?;
    if builder_var.span != position(builder_binding)?
        || !builder_init_is_default(builder_binding, source)
        || described_class_name(program, builder_var.type_id)?
            != "arkts::ani_signature::SignatureBuilder"
        || !stable_local(
            body,
            build.node,
            builder_name,
            Some(builder_binding),
            source,
        )
    {
        return None;
    }
    let target = unique_callee(program, build_site, unit)?;
    if program.symbols.is_synthetic_function(target) {
        return None;
    }
    let function = program.symbols.function(target);
    if function.name != "arkts::ani_signature::SignatureBuilder::BuildSignatureDescriptor"
        || function.is_function_template()
        || !builder.declaration_is_source_backed(
            program,
            file_ids,
            unit,
            target,
            "arkts::ani_signature::SignatureBuilder::BuildSignatureDescriptor",
        )
    {
        return None;
    }
    let signature_var_type =
        described_class_name(program, program.symbols.variable(signature_var).type_id)?;
    if described_class_name(program, function.return_type)? != signature_var_type {
        return None;
    }
    let calls = signature_builder_calls(
        body,
        builder_name,
        builder_binding.end_byte(),
        build.node.start_byte(),
        source,
    )?;
    let signature = signature_from_builder_calls(&calls, source)?;
    for call in &calls {
        if !signature_builder_call_is_valid(
            program,
            builder,
            file_ids,
            unit,
            builder_var.target,
            call,
        ) {
            return None;
        }
    }
    Some(signature)
}

#[allow(clippy::too_many_arguments)]
fn local_signature_value(
    program: &Program,
    builder: &BuilderEvidence<'_>,
    file_ids: &BTreeMap<&Path, FileId>,
    unit: FileId,
    caller: FnId,
    signature_node: Node<'_>,
    binder: Node<'_>,
    body: Node<'_>,
    source: &str,
    chain_positions: &BTreeMap<(Span, &'static str), Vec<&CallSite>>,
    position: &impl Fn(Node<'_>) -> Option<Span>,
) -> Option<String> {
    let c_str_call = method_call(signature_node, source, "c_str")?;
    if !c_str_call.args.is_empty() {
        return None;
    }
    let name = c_str_call.receiver_name;
    let c_site = chain_site(chain_positions, "c_str", c_str_call.node, position, caller)?;
    if !c_site.is_direct {
        return None;
    }
    let var_id = c_site.receiver?;
    let var = program.symbols.variable(var_id);
    if var.fn_id != Some(caller)
        || var.name != name
        || var.is_synthetic
        || var.storage != StorageClass::Local
    {
        return None;
    }
    let init = initializer(body, name, signature_node, source)?;
    if init.child_by_field_name("declarator")?.kind() != "identifier"
        || var.span != position(init)?
        || !stable_local(body, binder, name, Some(init), source)
        || !only_signature_reads_between(body, init.end_byte(), binder.end_byte(), name, source)
    {
        return None;
    }
    if lookup_repeated_with_later_identifiers(binder, name, name, source) {
        return None;
    }
    let c_target = unique_callee(program, c_site, unit)?;
    let string_type = described_class_name(program, var.type_id)?;
    if !c_str_owner_matches(program, c_target, string_type) {
        return None;
    }
    let value = init.child_by_field_name("value")?;
    if let Some(literal) = literal_string(value, source) {
        return Some(literal);
    }
    signature_builder_value(
        program,
        builder,
        file_ids,
        unit,
        caller,
        var_id,
        value,
        body,
        source,
        chain_positions,
        position,
    )
}

#[allow(clippy::too_many_arguments)]
fn descriptor_owner<'tree, 'src>(
    program: &Program,
    builder: &BuilderEvidence<'_>,
    file_ids: &BTreeMap<&Path, FileId>,
    unit: FileId,
    site: &CallSite,
    find: &Call<'tree, 'src>,
    body: Node<'tree>,
    source: &'src str,
    chain_positions: &BTreeMap<(Span, &'static str), Vec<&CallSite>>,
    position: &impl Fn(Node<'tree>) -> Option<Span>,
) -> Option<&'src str> {
    if find.name != "FindNamespace" {
        return None;
    }
    let caller = site.caller;
    let arg = *find.args.first()?;
    let conversion = method_call(arg, source, "c_str")?;
    if !conversion.args.is_empty() {
        return None;
    }
    let descriptor_name = conversion.receiver_name;
    let c_str_site = chain_site(chain_positions, "c_str", conversion.node, position, caller)?;
    if !c_str_site.is_direct {
        return None;
    }
    let c_str_target = unique_callee(program, c_str_site, unit)?;
    let arg_var = lookup_argument(program, site)?;
    if c_str_site.return_dst != Some(arg_var.id) {
        return None;
    }
    let descriptor_var_id = c_str_site.receiver?;
    let descriptor_var = program.symbols.variable(descriptor_var_id);
    if descriptor_var.fn_id != Some(caller)
        || descriptor_var.name != descriptor_name
        || descriptor_var.storage != StorageClass::Local
    {
        return None;
    }
    let descriptor_init = initializer(body, descriptor_name, find.node, source)?;
    if descriptor_init.child_by_field_name("declarator")?.kind() != "identifier"
        || descriptor_var.span != position(descriptor_init)?
        || !stable_local(
            body,
            find.node,
            descriptor_name,
            Some(descriptor_init),
            source,
        )
        || identifiers_between(
            body,
            descriptor_init.end_byte(),
            find.node.start_byte(),
            descriptor_name,
            source,
        )
    {
        return None;
    }
    let descriptor_call = method_call(
        descriptor_init.child_by_field_name("value")?,
        source,
        "Descriptor",
    )?;
    if !descriptor_call.args.is_empty() {
        return None;
    }
    let builder_name = descriptor_call.receiver_name;
    let descriptor_site = chain_site(
        chain_positions,
        "Descriptor",
        descriptor_call.node,
        position,
        caller,
    )?;
    if !descriptor_site.is_direct {
        return None;
    }
    let builder_var_id = descriptor_site.receiver?;
    if descriptor_site.return_dst != Some(descriptor_var_id) {
        return None;
    }
    let descriptor_target = unique_callee(program, descriptor_site, unit)?;
    if program.symbols.is_synthetic_function(descriptor_target) {
        return None;
    }
    let descriptor_function = program.symbols.function(descriptor_target);
    if descriptor_function.name != "arkts::ani_signature::Namespace::Descriptor"
        || descriptor_function.is_function_template()
        || !builder.declaration_is_source_backed(
            program,
            file_ids,
            unit,
            descriptor_target,
            "arkts::ani_signature::Namespace::Descriptor",
        )
    {
        return None;
    }
    let builder_var = program.symbols.variable(builder_var_id);
    if builder_var.fn_id != Some(caller)
        || builder_var.name != builder_name
        || builder_var.storage != StorageClass::Local
    {
        return None;
    }
    let descriptor_type = described_class_name(program, descriptor_var.type_id)?;
    if described_class_name(program, descriptor_function.return_type)? != descriptor_type {
        return None;
    }
    if !c_str_owner_matches(program, c_str_target, descriptor_type) {
        return None;
    }
    let builder_init = initializer(body, builder_name, descriptor_call.node, source)?;
    if builder_init.child_by_field_name("declarator")?.kind() != "identifier"
        || builder_var.span != position(builder_init)?
        || !stable_local(body, find.node, builder_name, Some(builder_init), source)
        || identifiers_between(
            body,
            builder_init.end_byte(),
            descriptor_call.node.start_byte(),
            builder_name,
            source,
        )
        || identifiers_between(
            body,
            descriptor_call.node.end_byte(),
            find.node.start_byte(),
            builder_name,
            source,
        )
    {
        return None;
    }
    let builder_call = builder_init.child_by_field_name("value")?;
    if build_namespace_callee_shadowed(builder_call, source) {
        return None;
    }
    let literal_name = build_namespace_call(builder_call, source)?;
    let builder_site = chain_site(
        chain_positions,
        "BuildNamespace",
        builder_call,
        position,
        caller,
    )?;
    if !builder_site.is_direct || builder_site.return_dst != Some(builder_var_id) {
        return None;
    }
    let builder_target = unique_callee(program, builder_site, unit)?;
    if program.symbols.is_synthetic_function(builder_target) {
        return None;
    }
    let builder_function = program.symbols.function(builder_target);
    if builder_function.name != "arkts::ani_signature::Builder::BuildNamespace"
        || builder_function.is_function_template()
        || !namespace_builder_accepts_text(
            program,
            builder,
            file_ids,
            unit,
            builder_target,
            "arkts::ani_signature::Builder::BuildNamespace",
        )
        || !builder.declaration_is_source_backed(
            program,
            file_ids,
            unit,
            builder_target,
            "arkts::ani_signature::Builder::BuildNamespace",
        )
    {
        return None;
    }
    let builder_type = described_class_name(program, builder_var.type_id)?;
    if builder_type != "arkts::ani_signature::Namespace"
        || described_class_name(program, builder_function.return_type)? != builder_type
        || lookup_repeated_with_later_identifiers(find.node, descriptor_name, builder_name, source)
    {
        return None;
    }
    Some(literal_name)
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
    local_signature: impl Fn(Node<'tree>) -> Option<String>,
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
        .map(|node| entry(node, source, signatures, &local_signature))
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
    local_signature: impl Fn(Node<'tree>) -> Option<String>,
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
            .or_else(|| local_signature(signature))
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
