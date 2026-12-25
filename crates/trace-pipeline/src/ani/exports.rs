//! OpenHarmony's constructor-populated ANI Exports registry.

use super::{declared_binding, implementation_name, AniBinding, RegistrationFact};
use crate::bridge_source::{
    children, declarator_name, descendants, literal_string, resolve_implementation, text,
    SourceViews,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use trace_ir::{CallSite, FileId, FnId, Program, Span};
use tree_sitter::Node;

pub(super) struct Producers<'a> {
    program: &'a Program,
    views: &'a SourceViews,
    files: &'a BTreeMap<&'a Path, FileId>,
    root: &'a Path,
    calls: BTreeMap<FileId, BTreeMap<Span, Vec<&'a CallSite>>>,
    getters: BTreeMap<FnId, Vec<&'a CallSite>>,
}

impl<'a> Producers<'a> {
    pub(super) fn new(
        program: &'a Program,
        views: &'a SourceViews,
        files: &'a BTreeMap<&'a Path, FileId>,
        root: &'a Path,
    ) -> Self {
        let mut calls = BTreeMap::<_, BTreeMap<_, Vec<_>>>::new();
        let mut getters = BTreeMap::<_, Vec<_>>::new();
        for site in &program.symbols.call_sites {
            if site.unevaluated {
                continue;
            }
            if site.callee_name.as_str() == "Exports::GetInstance" {
                getters.entry(site.caller).or_default().push(site);
                continue;
            }
            if site.callee_name.as_str() != "Exports::AddMethod" {
                continue;
            }
            let span = site.expansion_span.unwrap_or(site.span);
            calls
                .entry(site.tu.unwrap_or(span.file))
                .or_default()
                .entry(span)
                .or_default()
                .push(site);
        }
        Self {
            program,
            views,
            files,
            root,
            calls,
            getters,
        }
    }

    pub(super) fn recover(
        &self,
        registry_unit: FileId,
        binder: &CallSite,
        tree: Node<'_>,
        body: Node<'_>,
        source: &str,
        position: impl Fn(Node<'_>) -> Option<Span>,
    ) -> Option<Vec<RegistrationFact>> {
        let registrar = self.program.symbols.function(binder.caller);
        if self.calls.is_empty()
            || registrar.name != "RegisterNativeMethods"
            || !registry_binder(body, source)
            || unique_function_body(tree, source, "RegisterNativeMethods") != Some(body)
        {
            return None;
        }
        let registry = registry_owners(tree, source, &position, self.program)?;
        let registry_dir = self.program.symbols.files[registry_unit.0 as usize]
            .path
            .parent()?;
        let target = registrar.target;
        let symbols = &self.program.symbols;
        let registry_definition = |name| {
            let body = unique_function_body(tree, source, name)?;
            let start = position(body.parent()?)?;
            let end = position(body)?;
            let mut candidates = symbols
                .resolve_function_candidates_in_target(name, Some(registry_unit), target)
                .into_iter()
                .filter(|&id| {
                    let function = symbols.function(id);
                    function.is_defined
                        && function.target == target
                        && function.span.file == start.file
                        && (start.line..=end.line).contains(&function.span.line)
                });
            candidates.next().filter(|_| candidates.next().is_none())
        };
        let add_method = registry_definition("Exports::AddMethod")?;
        let get_instance = registry_definition("Exports::GetInstance")?;
        let reaches = |site, unit, expected| {
            symbols
                .callees_in_tu(site, Some(&self.program.types), unit)
                .as_slice()
                == [expected]
        };
        let in_registry_scope = |unit: FileId, site: &CallSite| {
            let path = &symbols.files[unit.0 as usize].path;
            symbols.function(site.caller).target == target
                && (target.is_some() || path.starts_with(registry_dir))
        };
        let external_getters: BTreeSet<_> = self
            .getters
            .values()
            .flatten()
            .filter_map(|site| {
                let span = site.expansion_span.unwrap_or(site.span);
                let unit = site.tu.unwrap_or(span.file);
                (in_registry_scope(unit, site)
                    && symbols
                        .callees_in_tu(site, Some(&self.program.types), unit)
                        .contains(&get_instance))
                .then_some((unit, span.file))
            })
            .collect();
        let mut getter_files = BTreeSet::new();
        for (unit, spelling_file) in external_getters {
            let mut observed = false;
            for file in [unit, spelling_file] {
                let path = &symbols.files[file.0 as usize].path;
                if file == registry_unit {
                    observed = true;
                } else if self.views.unique_source(path).is_some() {
                    observed = true;
                    getter_files.insert(file);
                }
            }
            if !observed {
                return None;
            }
        }
        // The getter and a field access can be in different translation
        // units. Include field users even if they never call the getter.
        let linked_units: BTreeSet<_> = self
            .program
            .link_targets
            .iter()
            .filter(|image| Some(image.id) == target)
            .flat_map(|image| image.sources.iter().copied())
            .flat_map(|unit| {
                std::iter::once(unit).chain(
                    symbols
                        .included_headers(unit)
                        .into_iter()
                        .flatten()
                        .copied(),
                )
            })
            .collect();
        // A header may have several configured variants. Each must be
        // safe, but unrelated differences need not invalidate the registry.
        for (path, variants) in self.views.registry_field_units() {
            let Some(&unit) = self.files.get(path.as_path()) else {
                continue;
            };
            if unit == registry_unit
                || !(getter_files.contains(&unit)
                    || linked_units.contains(&unit)
                    || (target.is_none() && path.starts_with(registry_dir)))
            {
                continue;
            }
            for view in variants {
                let parsed = view.parse().ok()?;
                if registry_field_uses(
                    parsed.tree.root_node(),
                    parsed.source.as_ref(),
                    self.program,
                )
                .any(|node| {
                    view.position(self.files, node)
                        .is_none_or(|span| !registry.field_sites.contains(&span))
                }) {
                    return None;
                }
            }
        }
        let mut facts = Vec::new();
        for (&unit, calls) in &self.calls {
            let path = &self.program.symbols.files[unit.0 as usize].path;
            let additions: Vec<_> = calls
                .values()
                .flatten()
                .filter(|site| in_registry_scope(unit, site))
                .filter_map(|site| {
                    let targets = symbols.callees_in_tu(site, Some(&self.program.types), unit);
                    targets
                        .contains(&add_method)
                        .then_some((*site, targets.as_slice() == [add_method]))
                })
                .collect();
            if additions.is_empty() {
                continue;
            }
            let view = self.views.unique_source(path)?;
            let parsed = view.parse().ok()?;
            let source = parsed.source.as_ref();
            let mut found = BTreeMap::<_, Vec<_>>::new();
            for node in
                descendants(parsed.tree.root_node()).filter(|n| n.kind() == "call_expression")
            {
                let Some(producer) = producer(node, source) else {
                    continue;
                };
                let Some(span) = view.position(self.files, producer.field) else {
                    continue;
                };
                found
                    .entry((span, producer.initializer))
                    .or_default()
                    .push(producer);
            }
            for (site, unique_target) in additions {
                let span = site.expansion_span.unwrap_or(site.span);
                let caller = symbols.function(site.caller);
                let initializer = caller.name.rsplit("::").next()?;
                // Without a source key, the indexed addition can compete
                // with any registration in this registry.
                let [producer] = found.get(&(span, initializer))?.as_slice() else {
                    return None;
                };
                let Some(owner) = registry
                    .owners
                    .get(producer.module.as_deref()?)
                    .filter(|owner| !owner.is_empty())
                else {
                    if registry.enumerates_modules {
                        return None;
                    }
                    continue;
                };
                let member = producer.member.as_ref()?;
                let verified_receiver = self.getters.get(&site.caller).is_some_and(|getters| {
                    matches!(getters.as_slice(), [getter] if reaches(getter, unit, get_instance))
                });
                let resolved = if !unique_target
                    || !verified_receiver
                    || producer.implementation.is_none()
                {
                    Err(format!(
                        "unverified ANI Exports producer at {}:{}",
                        path.display(),
                        span.line
                    ))
                } else if !caller.params.is_empty() || caller.variadic {
                    Err(format!(
                        "ANI Exports producer for {owner}.{member} has parameters"
                    ))
                } else {
                    producer.implementation.and_then(|implementation| implementation_name(implementation, source))
                        .filter(|implementation| !implementation.is_template)
                        .and_then(|implementation| {
                            resolve_implementation(self.program, caller, unit, &implementation.name).1
                        })
                        .ok_or_else(|| format!("ANI Exports implementation for {owner}.{member} has no unique C++ definition"))
                };
                facts.push(RegistrationFact {
                    binding: AniBinding::Instance,
                    owner: owner.clone(),
                    member: member.clone(),
                    signature: None,
                    site: span,
                    implementation: resolved
                        .map(|id| (id, trace_db::native_bridge_key(self.program, self.root, id))),
                });
            }
        }
        (!facts.is_empty()).then_some(facts)
    }
}

fn same_tokens(left: &str, right: &str) -> bool {
    fn tokens(text: &str) -> impl Iterator<Item = trace_preproc::TokenKind> + use<> {
        trace_preproc::Lexer::new(text, trace_preproc::Language::Cpp)
            .tokenize()
            .into_iter()
            .filter(|token| !token.is_newline())
            .map(|token| token.kind)
    }
    left == right || tokens(left).eq(tokens(right))
}

fn spells(node: Node<'_>, source: &str, expected: &str) -> bool {
    same_tokens(text(node, source), expected)
}

fn declared_name<'src>(declarator: Node<'_>, source: &'src str) -> Option<&'src str> {
    Some(text(declared_binding(declarator)?, source))
}

fn unique_function_body<'tree>(tree: Node<'tree>, source: &str, name: &str) -> Option<Node<'tree>> {
    let mut definitions = descendants(tree)
        .filter(|node| node.kind() == "function_definition")
        .filter(|node| {
            node.child_by_field_name("declarator")
                .and_then(|decl| declared_name(decl, source))
                .is_some_and(|found| same_tokens(found, name))
        })
        .filter_map(|node| node.child_by_field_name("body"));
    definitions.next().filter(|_| definitions.next().is_none())
}

// Match this specific bridge adapter. A name like AddMethod or a vector of
// descriptors alone cannot connect a producer to this binder.
fn registry_binder(body: Node<'_>, source: &str) -> bool {
    spells(
        body,
        source,
        r#"{
        std::vector<ani_native_function> methods;
        methods.reserve(impls.size());
        for (const auto &[name, impl] : impls) {
            ani_native_function method;
            method.name = name.c_str();
            method.pointer = impl;
            method.signature = nullptr;
            methods.push_back(method);
        }
        return env->Class_BindNativeMethods(cls, methods.data(), methods.size()) == ANI_OK;
    }"#,
    )
}

// Only exclude an implicit or explicit this access when the enclosing
// class declares its own field. An arbitrary pointer may still be Exports*.
fn unrelated_field(node: Node<'_>, source: &str, program: &Program) -> bool {
    if node
        .parent()
        .is_some_and(|parent| parent.kind() == "qualified_identifier")
    {
        return false;
    }
    if let Some(access) = node.parent().filter(|n| n.kind() == "field_expression") {
        if access.child_by_field_name("field") == Some(node)
            && !access
                .child_by_field_name("argument")
                .is_some_and(|base| base.kind() == "this")
        {
            return false;
        }
    }
    // Out-of-line definitions may be indexed separately from the class header.
    let ancestors = || std::iter::successors(node.parent(), |n| n.parent());
    if let Some(owner) = ancestors()
        .find(|n| n.kind() == "function_definition")
        .and_then(|f| f.child_by_field_name("declarator"))
        .and_then(|decl| declared_name(decl, source))
        .and_then(|name| name.rsplit_once("::"))
        .map(|(owner, _)| owner.trim())
    {
        return owner.rsplit("::").next().map(str::trim) != Some("Exports")
            && super::scoped_lookup(node, source, owner, |name| {
                program.types.class_type_id(name)
            })
            .and_then(|id| program.types.field_id_by_name(id, "implementations_"))
            .is_some();
    }
    let Some(class) =
        ancestors().find(|n| matches!(n.kind(), "class_specifier" | "struct_specifier"))
    else {
        return false;
    };
    class
        .child_by_field_name("name")
        .is_some_and(|name| text(name, source) != "Exports")
        && class.child_by_field_name("body").is_some_and(|body| {
            children(body).into_iter().any(|field| {
                field.kind() == "field_declaration"
                    && field
                        .children_by_field_name("declarator", &mut field.walk())
                        .any(|decl| declared_name(decl, source) == Some("implementations_"))
            })
        })
}

fn registry_field_uses<'tree, 'src>(
    tree: Node<'tree>,
    source: &'src str,
    program: &'src Program,
) -> impl Iterator<Item = Node<'tree>> + use<'tree, 'src> {
    descendants(tree).filter(move |&node| {
        matches!(node.kind(), "identifier" | "field_identifier")
            && text(node, source) == "implementations_"
            && !unrelated_field(node, source, program)
            && !node.parent().is_some_and(|parent| {
                parent.kind() == "field_declaration"
                    && parent
                        .children_by_field_name("declarator", &mut parent.walk())
                        .any(|declarator| declarator == node)
            })
    })
}

struct Registry {
    enumerates_modules: bool,
    owners: BTreeMap<String, String>,
    field_sites: BTreeSet<Span>,
}

fn registry_owners<'tree>(
    tree: Node<'tree>,
    source: &str,
    position: impl Fn(Node<'tree>) -> Option<Span>,
    program: &Program,
) -> Option<Registry> {
    let matches_body = |name, expected| {
        unique_function_body(tree, source, name).is_some_and(|body| spells(body, source, expected))
    };
    let add = unique_function_body(tree, source, "Exports::AddMethod")?;
    let parameters = add
        .parent()?
        .child_by_field_name("declarator")?
        .child_by_field_name("parameters")?;
    // The body identifies the roles, but producer() reads arguments by position.
    if !children(parameters)
        .into_iter()
        .map(|param| declared_name(param, source))
        .eq([Some("module"), Some("name"), Some("impl")])
    {
        return None;
    }
    if !matches_body(
        "Exports::GetInstance",
        r#"{
        static Exports *instance = nullptr;
        if (instance == nullptr) { instance = new Exports(); }
        return instance;
    }"#,
    ) || !spells(
        add,
        source,
        r#"{
        auto it = implementations_.find(module);
        if (it == implementations_.end()) {
            it = implementations_.insert(
                std::make_pair(module, std::vector<std::pair<std::string, void *>>())
            ).first;
        }
        it->second.emplace_back(std::make_pair(name, impl));
    }"#,
    ) {
        return None;
    }
    let get_methods = unique_function_body(tree, source, "Exports::GetMethods")?;
    let definition = get_methods.parent()?;
    let return_type = definition.child_by_field_name("type")?;
    let declarator = definition.child_by_field_name("declarator")?;
    if !spells(
        return_type,
        source,
        "std::vector<std::pair<std::string, void *>>",
    ) || declarator.kind() != "reference_declarator"
        || declarator.child(0).is_none_or(|token| token.kind() != "&")
        || !children(definition)
            .into_iter()
            .any(|part| part.kind() == "type_qualifier" && spells(part, source, "const"))
    {
        return None;
    }
    let getter = children(get_methods);
    let (lookup, result) = match getter.as_slice() {
        [lookup, result] => (lookup, result),
        [lookup, guard, result]
            if guard_exits(
                *guard,
                source,
                "(it == implementations_.end())",
                "throw_statement",
            ) =>
        {
            (lookup, result)
        }
        _ => return None,
    };
    if !spells(*lookup, source, "auto it = implementations_.find(module);")
        || !spells(*result, source, "return it->second;")
    {
        return None;
    }
    let get_modules = unique_function_body(tree, source, "Exports::GetModules").filter(|&body| {
        spells(
            body,
            source,
            r#"{
            std::vector<std::string> result;
            for (auto &it : implementations_) { result.push_back(it.first); }
            return result;
        }"#,
        )
    });
    // Reject uses outside the verified methods, including accesses that
    // hand out mutable aliases to the registry's storage.
    let verified = [Some(add), Some(get_methods), get_modules];
    let mut field_sites = BTreeSet::new();
    for node in registry_field_uses(tree, source, program) {
        if !verified
            .into_iter()
            .flatten()
            .any(|body| body.byte_range().contains(&node.start_byte()))
        {
            return None;
        }
        field_sites.extend(position(node));
    }
    let constructor = children(unique_function_body(tree, source, "ANI_Constructor")?);
    let statements = constructor_after_env_setup(&constructor, source);
    if let Some((module, owner)) = fixed_owner(statements, source) {
        return Some(Registry {
            enumerates_modules: false,
            owners: BTreeMap::from([(module, owner)]),
            field_sites,
        });
    }
    if !statements.first().is_some_and(|&node| {
        guard_exits(node, source, "(!RegisterModules(env))", "return_statement")
    }) || get_modules.is_none()
        || !matches_body(
            "GetModuleClass",
            r#"{
            auto moduleClass = g_moduleClasses.find(module);
            if (moduleClass != g_moduleClasses.end()) { return moduleClass->second; }
            return "";
        }"#,
        )
        || !registered_module_loop(
            unique_function_body(tree, source, "RegisterModules")?,
            source,
        )
    {
        return None;
    }
    let mut maps = descendants(tree).filter_map(|node| {
        if node.kind() != "init_declarator"
            || text(node.child_by_field_name("declarator")?, source) != "g_moduleClasses"
        {
            return None;
        }
        let declaration = node.parent()?;
        if declaration.parent()?.kind() != "translation_unit"
            || !children(declaration)
                .into_iter()
                .any(|part| spells(part, source, "static"))
        {
            return None;
        }
        let value = node.child_by_field_name("value")?;
        (value.kind() == "initializer_list").then_some(value)
    });
    let initializer = maps.next().filter(|_| maps.next().is_none())?;
    let getter = unique_function_body(tree, source, "GetModuleClass")?;
    if descendants(tree).any(|node| {
        node.kind() == "identifier"
            && text(node, source) == "g_moduleClasses"
            && node
                .parent()
                .and_then(|parent| parent.child_by_field_name("value"))
                != Some(initializer)
            && !(getter.start_byte()..getter.end_byte()).contains(&node.start_byte())
    }) {
        return None;
    }
    let mut owners = BTreeMap::new();
    for pair in children(initializer) {
        let fields = children(pair);
        let [module, owner] = fields.as_slice() else {
            return None;
        };
        let previous = owners.insert(
            literal_string(*module, source)?,
            literal_string(*owner, source)?,
        );
        if previous.is_some() {
            return None;
        }
    }
    Some(Registry {
        enumerates_modules: true,
        owners,
        field_sites,
    })
}

fn guard_exits(node: Node<'_>, source: &str, condition: &str, exit_kind: &str) -> bool {
    node.kind() == "if_statement"
        && node.child_by_field_name("alternative").is_none()
        && node
            .child_by_field_name("condition")
            .is_some_and(|test| spells(test, source, condition))
        && node
            .child_by_field_name("consequence")
            .is_some_and(|block| {
                block.kind() == exit_kind
                    || children(block)
                        .last()
                        .is_some_and(|node| node.kind() == exit_kind)
            })
}

fn registered_module_loop(body: Node<'_>, source: &str) -> bool {
    let statements = children(body);
    let [instance, modules, success] = statements.as_slice() else {
        return false;
    };
    let Some(loop_body) = modules.child_by_field_name("body") else {
        return false;
    };
    if !spells(*instance, source, "Exports *inst = Exports::GetInstance();")
        || !same_tokens(
            &source[modules.start_byte()..loop_body.start_byte()],
            "for (const auto &module : inst->GetModules())",
        )
        || !spells(*success, source, "return true;")
    {
        return false;
    }
    let steps = children(loop_body);
    let [owner, empty, handle, lookup, missing, bind] = steps.as_slice() else {
        return false;
    };
    spells(
        *owner,
        source,
        "std::string moduleClass = GetModuleClass(module);",
    ) && spells(*handle, source, "ani_class cls = nullptr;")
        && spells(
            *lookup,
            source,
            "env->FindClass(moduleClass.c_str(), &cls);",
        )
        && guard_exits(*empty, source, "(moduleClass.empty())", "return_statement")
        && guard_exits(*missing, source, "(cls == nullptr)", "return_statement")
        && guard_exits(
            *bind,
            source,
            "(!RegisterNativeMethods(env, cls, inst->GetMethods(module)))",
            "return_statement",
        )
}

fn constructor_after_env_setup<'a, 'tree>(
    statements: &'a [Node<'tree>],
    source: &str,
) -> &'a [Node<'tree>] {
    if let [environment, check, rest @ ..] = statements {
        if spells(*environment, source, "ani_env *env;")
            && ["1", "ANI_VERSION_1"].into_iter().any(|version| {
                let shape =
                    format!("if (vm->GetEnv({version}, &env) != ANI_OK) {{ return ANI_ERROR; }}");
                spells(*check, source, &shape)
            })
        {
            return rest;
        }
    }
    statements
}

fn fixed_owner(statements: &[Node<'_>], source: &str) -> Option<(String, String)> {
    let [declaration, handle, lookup, missing, instance, bind, ..] = statements else {
        return None;
    };
    if !spells(*handle, source, "ani_class cls = nullptr;")
        || !spells(*lookup, source, "env->FindClass(testClass, &cls);")
        || !guard_exits(*missing, source, "(cls == nullptr)", "return_statement")
        || !spells(*instance, source, "Exports *inst = Exports::GetInstance();")
    {
        return None;
    }
    let mut cursor = declaration.walk();
    let mut declarators = declaration.children_by_field_name("declarator", &mut cursor);
    let declaration = declarators
        .next()
        .filter(|_| declarators.next().is_none())?;
    let name = declarator_name(declaration.child_by_field_name("declarator")?)?;
    if text(name, source) != "testClass" {
        return None;
    }
    let owner = literal_string(declaration.child_by_field_name("value")?, source)?;
    let condition = bind.child_by_field_name("condition")?;
    let mut calls = descendants(condition).filter(|node| node.kind() == "call_expression");
    calls.next()?;
    let args = children(calls.next()?.child_by_field_name("arguments")?);
    let [module] = args.as_slice() else {
        return None;
    };
    let spelling = text(*module, source);
    let module = literal_string(*module, source)?;
    let shape = format!("(!RegisterNativeMethods(env, cls, inst->GetMethods({spelling})))");
    guard_exits(*bind, source, &shape, "return_statement").then_some((module, owner))
}

struct Producer<'tree, 'src> {
    field: Node<'tree>,
    initializer: &'src str,
    module: Option<String>,
    member: Option<String>,
    implementation: Option<Node<'tree>>,
}

fn producer<'tree, 'src>(call: Node<'tree>, source: &'src str) -> Option<Producer<'tree, 'src>> {
    let function = call.child_by_field_name("function")?;
    let field = function.child_by_field_name("field")?;
    if text(field, source) != "AddMethod" {
        return None;
    }
    let definition = std::iter::successors(call.parent(), |node| node.parent())
        .find(|node| node.kind() == "function_definition")?;
    let initializer = declared_name(definition.child_by_field_name("declarator")?, source)?
        .rsplit("::")
        .next()?
        .trim();
    let args = children(call.child_by_field_name("arguments")?);
    let module = args.first().and_then(|&node| literal_string(node, source));
    let member = args.get(1).and_then(|&node| literal_string(node, source));
    let direct_body = definition.child_by_field_name("body").is_some_and(|body| {
        let statements = children(body);
        matches!(statements.as_slice(), [expression] if expression.kind() == "expression_statement" && call.parent() == Some(*expression))
    });
    let implementation = (direct_body
        && args.len() == 3
        && function
            .child_by_field_name("argument")
            .is_some_and(|receiver| spells(receiver, source, "Exports::GetInstance()"))
        && children(definition).into_iter().any(|part| {
            part.kind() == "attribute_specifier"
                && spells(part, source, "__attribute__((constructor))")
        }))
    .then(|| args[2]);
    Some(Producer {
        field,
        initializer,
        module,
        member,
        implementation,
    })
}

#[cfg(test)]
mod tests {
    use crate::{BridgeKind, BridgeSpec, Pipeline, PipelineConfig};
    use std::fs;

    #[test]
    fn registry_tokens_keep_identifier_and_literal_spelling() {
        assert!(super::same_tokens(
            "method.pointer = impl;",
            "method.pointer=impl;"
        ));
        assert!(!super::same_tokens(
            "method.pointer = impl;",
            "method.pointer = other;"
        ));
        assert!(!super::same_tokens(r#""demo""#, r#""other""#));
        assert!(!super::same_tokens("0", "1"));
    }

    #[test]
    fn links_constructor_exports_with_a_source_configured_owner() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        fs::create_dir_all(root.join("managed/generated")).unwrap();
        fs::create_dir(root.join("foreign")).unwrap();
        fs::create_dir(root.join("native")).unwrap();
        fs::write(
            root.join("arktsconfig.in.json"),
            r#"{"compilerOptions":{"package":"@demo","rootDir":"${CMAKE_CURRENT_SOURCE_DIR}/managed"}}"#,
        )
        .unwrap();
        fs::write(
            root.join("managed/generated/Worker.ets"),
            "export class Worker { native _Echo(): int; native _Next(): int; native _Other(): int; }",
        )
        .unwrap();
        let source = r#"
            struct Exports {
                static Exports *GetInstance();
                void AddMethod(const char *, const char *, void *);
            };
            #define REGISTER(module, member)                          \
                __attribute__((constructor)) static void add_##member() { \
                    Exports::GetInstance()->AddMethod(#module, "_" #member, reinterpret_cast<void *>(impl_##member)); \
                }
            int impl_Echo() { return 1; }
            int impl_Next() { return 2; }
            #define REGISTER_BOTH() REGISTER(ExportsKey, Echo) REGISTER(ExportsKey, Next)
            REGISTER_BOTH()
        "#;
        let producer_path = root.join("native/producer.cpp");
        fs::write(&producer_path, source).unwrap();
        fs::write(
            root.join("foreign/producer.cpp"),
            source.replace("Echo", "Other").replace("Next", "Excluded"),
        )
        .unwrap();
        fs::write(
            root.join("native/unrelated.cpp"),
            source
                .replace("struct Exports {", "namespace { struct Exports {")
                .replace(
                    "static Exports *GetInstance();",
                    "static Exports *GetInstance() { static Exports instance; return &instance; }",
                )
                .replace(
                    "void AddMethod(const char *, const char *, void *);",
                    "void AddMethod(const char *, const char *, void *) {}",
                )
                .replace("};", "}; }")
                .replace("Echo", "Other")
                .replace("Next", "Unrelated"),
        )
        .unwrap();
        let registry = include_str!("../../../../tests/fixtures/ani_exports_registry/registry.cpp");
        let registry_path = root.join("native/registry.cpp");
        fs::write(&registry_path, registry).unwrap();
        let config = PipelineConfig {
            bridges: vec![BridgeSpec::new(BridgeKind::Ani)],
            ..PipelineConfig::all().with_jobs(1)
        };
        let pipeline = Pipeline::new(config);
        let result = pipeline.run(root).unwrap();
        let [first, second] = result.ani.bridges.as_slice() else {
            panic!("{:?}", result.ani);
        };
        let cxx = result.programs.cxx.unwrap().program;
        assert_eq!(first.registration, second.registration);
        for (bridge, name) in [(first, "impl_Echo"), (second, "impl_Next")] {
            assert_eq!(bridge.owner, "@demo.generated.Worker.Worker");
            assert_eq!(cxx.symbols.function(bridge.cxx).name, name);
        }
        assert!(cxx.symbols.files[first.registration.file.0 as usize]
            .path
            .ends_with("native/producer.cpp"));

        let config_path = root.join("arktsconfig.in.json");
        let template = fs::read_to_string(&config_path).unwrap();
        fs::remove_file(&config_path).unwrap();
        let local = root.join("managed/arktsconfig.in.json");
        fs::write(&local, template.replace("/managed", "")).unwrap();
        assert_eq!(pipeline.run(root).unwrap().ani.bridges.len(), 2);
        fs::remove_file(local).unwrap();
        fs::write(config_path, template).unwrap();

        let header = root.join("native/exports.h");
        let (decl, body) = registry.split_once("};").unwrap();
        fs::write(
            &header,
            format!("{decl}}};\n#ifdef TRACE_X\ninline void extra() {{}}\n#endif\n"),
        )
        .unwrap();
        fs::write(&registry_path, format!("#include \"exports.h\"\n{body}")).unwrap();
        let (_, macros) = source.split_once("};").unwrap();
        fs::write(
            &producer_path,
            format!("#define TRACE_X\n#include \"exports.h\"\n{macros}"),
        )
        .unwrap();
        assert_eq!(pipeline.run(root).unwrap().ani.bridges.len(), 2);
        fs::write(
            &header,
            format!("{decl}}};\n#ifdef TRACE_X\ninline void wipe(Exports *e) {{ e->implementations_.clear(); }}\n#endif\n"),
        )
        .unwrap();
        assert!(pipeline.run(root).unwrap().ani.bridges.is_empty());
        fs::remove_file(header).unwrap();
        fs::write(&producer_path, source).unwrap();
        fs::write(&registry_path, registry).unwrap();
        let other = root.join("native/other.cpp");
        fs::write(&other, "struct Other { std::vector<int> implementations_; void add() { implementations_.push_back(1); } };").unwrap();
        assert_eq!(pipeline.run(root).unwrap().ani.bridges.len(), 2);
        for definition in [
            "namespace ns { struct Other { std::vector<int> implementations_; void add(); }; void Other::add() { implementations_.push_back(1); } }",
            "namespace ns { struct Other { std::vector<int> implementations_; void add(); }; } void ns::Other::add() { implementations_.push_back(1); }",
            "struct Outer { struct Inner { std::vector<int> implementations_; void add(); }; }; void Outer::Inner::add() { implementations_.push_back(1); }",
        ] {
            fs::write(&other, definition).unwrap();
            assert_eq!(pipeline.run(root).unwrap().ani.bridges.len(), 2, "{definition}");
        }
        let other_header = root.join("native/other.h");
        for (field, access) in [
            ("implementations_", "implementations_."),
            ("*implementations_", "this->implementations_->"),
        ] {
            fs::write(
                &other_header,
                format!("struct Other {{ std::vector<int> {field}; void add(); }};"),
            )
            .unwrap();
            fs::write(
                &other,
                format!("#include \"other.h\"\nvoid Other::add() {{ {access}push_back(1); }}"),
            )
            .unwrap();
            assert_eq!(pipeline.run(root).unwrap().ani.bridges.len(), 2, "{field}");
        }
        fs::remove_file(other_header).unwrap();
        fs::remove_file(other).unwrap();

        let split_producer = source.replace("AddMethod(#module,", "AddMethod(\"Exports\" \"Key\",");
        let split_map = registry.replace(
            r#"{"ExportsKey", "@demo.generated.Worker.Worker"}"#,
            r#"{"Exports" "Key", "@demo.generated." "Worker.Worker"}"#,
        );
        for (label, producers, registry) in [
            ("producer module", split_producer.as_str(), registry),
            ("module map", source, split_map.as_str()),
        ] {
            fs::write(&producer_path, producers).unwrap();
            fs::write(&registry_path, registry).unwrap();
            let result = pipeline.run(root).unwrap();
            assert_eq!(result.ani.bridges.len(), 2, "{label}: {:?}", result.ani);
            assert!(
                result.ani.diagnostics.is_empty(),
                "{label}: {:?}",
                result.ani
            );
        }
        fs::write(&producer_path, source).unwrap();

        fs::write(
            &registry_path,
            format!(
                r#"{registry}
            struct Other {{ int implementations_; static void clear(); }};
            void Other::clear() {{
                auto field = &Exports::implementations_;
                (Exports::GetInstance()->*field).clear();
            }}
            __attribute__((constructor)) static void clearQualified() {{ Other::clear(); }}
        "#
            ),
        )
        .unwrap();
        assert!(pipeline.run(root).unwrap().ani.bridges.is_empty());

        let swapped = registry.replace(
            "const char *module, const char *name",
            "const char *name, const char *module",
        );
        fs::write(&registry_path, swapped).unwrap();
        assert!(pipeline.run(root).unwrap().ani.bridges.is_empty());
        fs::write(&registry_path, registry).unwrap();

        fs::write(&producer_path, format!(r#"{source}
            int alternative() {{ return 3; }}
            __attribute__((constructor)) static void addAlternative() {{
                int unused = 0;
                Exports::GetInstance()->AddMethod("ExportsKey", "_Echo", reinterpret_cast<void *>(alternative));
            }}
        "#)).unwrap();
        let conflicting = pipeline.run(root).unwrap();
        let [bridge] = conflicting.ani.bridges.as_slice() else {
            panic!("{:?}", conflicting.ani);
        };
        assert!(bridge.arkts_key.ends_with("Worker._Next"));
        assert!(conflicting
            .ani
            .diagnostics
            .iter()
            .any(|message| message.contains("Worker._Echo")));

        let (definitions, _) = source.rsplit_once("REGISTER_BOTH()").unwrap();
        fs::write(
            &producer_path,
            format!(r#"{definitions}
            REGISTER(ExportsKey, Next)
            __attribute__((constructor)) static void add_Echo(int impl_Echo) {{
                Exports::GetInstance()->AddMethod("ExportsKey", "_Echo", reinterpret_cast<void *>(impl_Echo));
            }}
            "#),
        ).unwrap();
        let shadowed = pipeline.run(root).unwrap();
        let [bridge] = shadowed.ani.bridges.as_slice() else {
            panic!("{:?}", shadowed.ani);
        };
        let symbols = &shadowed.programs.cxx.as_ref().unwrap().program.symbols;
        assert_eq!(symbols.function(bridge.cxx).name, "impl_Next");
        assert!(shadowed
            .ani
            .diagnostics
            .iter()
            .any(|message| message.contains("._Echo has parameters")));
        fs::write(&producer_path, source).unwrap();

        fs::write(
            &producer_path,
            format!("{source}\nint impl_Other() {{ return 3; }}\nREGISTER(Unlisted, Other)"),
        )
        .unwrap();
        assert!(pipeline.run(root).unwrap().ani.bridges.is_empty());
        fs::write(
            &registry_path,
            registry.replace(r#"{{"ExportsKey""#, r#"{{"AEmpty", ""}, {"ExportsKey""#),
        )
        .unwrap();
        fs::write(
            &producer_path,
            format!("{source}\nint impl_Other() {{ return 3; }}\nREGISTER(AEmpty, Other)"),
        )
        .unwrap();
        assert!(pipeline.run(root).unwrap().ani.bridges.is_empty());
        fs::write(&registry_path, registry).unwrap();
        let owner = r#""@demo.generated.Worker.Worker""#;
        let module = r#""ExportsKey""#;
        for (declarator, owner, module) in [
            ("auto testClass", owner, module),
            ("const char *testClass", owner, module),
            ("const char testClass[]", owner, module),
            (
                "auto testClass",
                r#""@demo.generated." "Worker.Worker""#,
                r#""Exports" "Key""#,
            ),
        ] {
            let fixed_registry = registry.replace(
                "if (!RegisterModules(env)) { return 1; }",
                &format!(
                    r#"
    {declarator} = {owner};
    ani_class cls = nullptr;
    env->FindClass(testClass, &cls);
    if (cls == nullptr) {{ return 1; }}
    Exports *inst = Exports::GetInstance();
    if (!RegisterNativeMethods(env, cls, inst->GetMethods({module}))) {{ return 1; }}"#
                ),
            );
            fs::write(&registry_path, fixed_registry).unwrap();
            let fixed = pipeline.run(root).unwrap();
            assert_eq!(fixed.ani.bridges.len(), 2, "{declarator}: {:?}", fixed.ani);
            assert!(fixed
                .ani
                .bridges
                .iter()
                .all(|bridge| bridge.owner == "@demo.generated.Worker.Worker"));
        }

        fs::write(&producer_path, source).unwrap();
        fs::write(
            &registry_path,
            registry.replace("method.pointer = impl;", "method.pointer = nullptr;"),
        )
        .unwrap();
        let disconnected = pipeline.run(root).unwrap();
        assert!(disconnected.ani.bridges.is_empty());

        fs::write(&registry_path, registry.replace(
            "    if (!RegisterModules(env))",
            "    Exports::GetInstance()->implementations_.clear();\n    if (!RegisterModules(env))",
        )).unwrap();
        assert!(pipeline.run(root).unwrap().ani.bridges.is_empty());

        let clear_registry = r#"
            __attribute__((constructor)) static void clearRegistry() {
                Exports::GetInstance()->implementations_.clear();
            }
        "#;
        fs::write(&registry_path, format!("{registry}\n{clear_registry}")).unwrap();
        assert!(pipeline.run(root).unwrap().ani.bridges.is_empty());
        fs::write(&registry_path, registry).unwrap();
        let clearing_unit = root.join("native/clear.cpp");
        let declaration = registry
            .split_once("Exports *Exports::GetInstance()")
            .unwrap()
            .0;
        fs::write(&clearing_unit, format!("{declaration}\n{clear_registry}")).unwrap();
        assert!(pipeline.run(root).unwrap().ani.bridges.is_empty());
        let clearing_header = root.join("native/clear.h");
        fs::write(&clearing_header, format!("{declaration}\n{clear_registry}")).unwrap();
        fs::write(&clearing_unit, "#include \"clear.h\"\n").unwrap();
        assert!(pipeline.run(root).unwrap().ani.bridges.is_empty());
        fs::write(
            &clearing_header,
            format!("{declaration}\ninline void observeRegistry() {{ Exports::GetInstance(); }}"),
        )
        .unwrap();
        assert_eq!(pipeline.run(root).unwrap().ani.bridges.len(), 2);
        fs::remove_file(clearing_unit).unwrap();
        fs::remove_file(clearing_header).unwrap();

        let mutable_getter = registry.replace(
            "const std::vector<std::pair<std::string, void *>> &",
            "std::vector<std::pair<std::string, void *>> &",
        );
        let clear_result = clear_registry.replace("implementations_", "GetMethods(\"ExportsKey\")");
        fs::write(&registry_path, format!("{mutable_getter}\n{clear_result}")).unwrap();
        assert!(pipeline.run(root).unwrap().ani.bridges.is_empty());
        let reference_alias = registry.replace(
            "const std::vector<std::pair<std::string, void *>> &",
            "const Methods &",
        );
        fs::write(&registry_path, format!("using Methods = std::vector<std::pair<std::string, void *>> &;\n{reference_alias}\n{clear_result}")).unwrap();
        assert!(pipeline.run(root).unwrap().ani.bridges.is_empty());
        fs::write(&registry_path, registry).unwrap();

        let wipe = root.join("native/wipe.cpp");
        let startup = root.join("native/startup.cpp");
        fs::write(
            &wipe,
            format!("{declaration}\nvoid wipe(Exports *e) {{ e->implementations_.clear(); }}"),
        )
        .unwrap();
        fs::write(&startup, format!("{declaration}\nvoid wipe(Exports *);\n__attribute__((constructor)) static void start() {{ wipe(Exports::GetInstance()); }}")).unwrap();
        assert!(pipeline.run(root).unwrap().ani.bridges.is_empty());
        fs::remove_file(wipe).unwrap();
        fs::remove_file(startup).unwrap();

        fs::write(
            &registry_path,
            format!("{registry}\nvoid replaceOwner() {{ g_moduleClasses[\"ExportsKey\"] = \"Other\"; }}"),
        )
        .unwrap();
        let mutable_owner = pipeline.run(root).unwrap();
        assert!(mutable_owner.ani.bridges.is_empty());
    }
}
