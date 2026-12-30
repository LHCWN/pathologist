//! Configured C/C++ source evidence shared by native bridge passes.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use trace_cxx::{parse_source_with_lang, ParseResult, SourceLang};
use trace_ir::{CallSite, FileId, FnId, Program, Span, TargetId};
use trace_preproc::LineMap;
use tree_sitter::Node;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfiguredSource {
    text: Arc<str>,
    line_map: Arc<LineMap>,
}

/// A unique prepared source per registrar translation unit. Conflicting
/// variants cannot safely supply evidence for a merged registration.
#[derive(Debug)]
pub(crate) struct SourceViews {
    ani: bool,
    napi: bool,
    units: Mutex<BTreeMap<PathBuf, ObservedSource>>,
    non_builder_files: Mutex<std::collections::HashSet<PathBuf>>,
}

#[derive(Debug)]
struct ObservedSource {
    source: Option<ConfiguredSource>,
    source_observed: bool,
    field_variants: Vec<ConfiguredSource>,
    builder_variants: Vec<ConfiguredSource>,
}

impl trace_preproc::IndexedSourceObserver for SourceViews {
    fn observe(&self, unit: &Path, text: &Arc<str>, line_map: &Arc<LineMap>) {
        let registry_field = self.ani && text.contains("implementations_");
        let has_ani = self.ani
            && (registry_field
                || (text.contains("Exports") && text.contains("GetInstance"))
                || [
                    "Module_BindNativeFunctions",
                    "Namespace_BindNativeFunctions",
                    "Class_BindNativeMethods",
                    "Class_BindStaticNativeMethods",
                ]
                .into_iter()
                .any(|binder| {
                    text.match_indices(binder).any(|(offset, _)| {
                        let prefix = text[..offset].trim_end();
                        prefix.ends_with("->") || prefix.ends_with('.')
                    })
                }));
        let has_napi = self.napi
            && (text.contains("napi_register_module_v1")
                || text
                    .match_indices("napi_module_register")
                    .any(|(offset, name)| {
                        text[offset + name.len()..]
                            .trim_start()
                            .strip_prefix('(')
                            .is_some_and(|args| {
                                args.trim_start_matches(|ch: char| ch == '(' || ch.is_whitespace())
                                    .starts_with('&')
                            })
                    }));
        // Headers can be lowered separately from the registrar's prepared TU.
        // Keep only candidate owner headers and remember conflicting variants.
        let header = self.ani
            && matches!(
                unit.extension().and_then(|ext| ext.to_str()),
                Some("h" | "hh" | "hpp" | "hxx" | "inc" | "inl")
            );
        let owner_header = header
            && text.contains('"')
            && text.split(';').any(|part| {
                part.contains('"')
                    && part.contains('=')
                    && (part.contains("constexpr")
                        || (part.contains("const") && part.contains("char")))
            });
        let builder_candidate = self.ani
            && (text.contains("BuildNamespace")
                || text.contains("BuildSignatureDescriptor")
                || text.contains("Namespace::Descriptor")
                || (text.contains("Descriptor")
                    && text.contains("Namespace")
                    && (text.contains("class Namespace") || text.contains("struct Namespace"))));
        if self.ani && !builder_candidate {
            let mut seen = self.non_builder_files.lock().expect("indexed source views");
            for path in &line_map.files {
                let unit_path = path == unit;
                let is_header = matches!(
                    path.extension().and_then(|ext| ext.to_str()),
                    Some("h" | "hh" | "hpp" | "hxx" | "inc" | "inl")
                );
                if (unit_path || is_header) && !seen.contains(path) {
                    seen.insert(path.clone());
                }
            }
        }
        if !has_ani && !has_napi && !header && !builder_candidate {
            return;
        }
        let source_observation = has_ani || has_napi || header;
        let configured = || ConfiguredSource {
            text: text.clone(),
            line_map: line_map.clone(),
        };
        let source = (has_ani || has_napi || owner_header).then(configured);
        let builder_source = builder_candidate.then(configured);
        let mut views = self.units.lock().expect("indexed source views");
        match views.entry(unit.to_path_buf()) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(ObservedSource {
                    source_observed: source_observation,
                    field_variants: source.iter().filter(|_| registry_field).cloned().collect(),
                    builder_variants: builder_source.into_iter().collect(),
                    source,
                });
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let observed = entry.get_mut();
                if let Some(view) = source.as_ref().filter(|_| registry_field) {
                    if !observed.field_variants.contains(view) {
                        observed.field_variants.push(view.clone());
                    }
                }
                if let Some(view) = builder_source {
                    if !observed.builder_variants.contains(&view) {
                        observed.builder_variants.push(view);
                    }
                }
                if source_observation {
                    if !observed.source_observed {
                        observed.source = source;
                        observed.source_observed = true;
                    } else if observed.source != source {
                        observed.source = None;
                    }
                }
            }
        }
    }
}

impl SourceViews {
    pub(crate) fn new(ani: bool, napi: bool) -> Self {
        Self {
            ani,
            napi,
            units: Mutex::default(),
            non_builder_files: Mutex::default(),
        }
    }

    pub(crate) fn unique_source(&self, unit: &Path) -> Option<ConfiguredSource> {
        self.units
            .lock()
            .expect("indexed source views")
            .get(unit)?
            .source
            .clone()
    }

    pub(crate) fn registry_field_units(&self) -> Vec<(PathBuf, Vec<ConfiguredSource>)> {
        self.units
            .lock()
            .expect("indexed source views")
            .iter()
            .filter(|(_, observed)| !observed.field_variants.is_empty())
            .map(|(path, observed)| (path.clone(), observed.field_variants.clone()))
            .collect()
    }

    pub(crate) fn file_seen_without_builder_markers(&self, path: &Path) -> bool {
        self.non_builder_files
            .lock()
            .expect("indexed source views")
            .contains(path)
    }

    pub(crate) fn builder_units(&self) -> Vec<(PathBuf, Vec<ConfiguredSource>)> {
        self.units
            .lock()
            .expect("indexed source views")
            .iter()
            .filter(|(_, observed)| !observed.builder_variants.is_empty())
            .map(|(path, observed)| (path.clone(), observed.builder_variants.clone()))
            .collect()
    }
}

impl ConfiguredSource {
    pub(crate) fn parse(&self) -> Result<ParseResult, String> {
        parse_source_with_lang(self.text.clone(), SourceLang::Cpp)
    }

    pub(crate) fn has_file(&self, path: &Path) -> bool {
        self.line_map.files.iter().any(|file| file == path)
    }

    pub(crate) fn position(&self, files: &BTreeMap<&Path, FileId>, node: Node<'_>) -> Option<Span> {
        let entry = self.line_map.lookup(node.start_byte())?;
        let (file, line, col) = if entry.expansion_file == u32::MAX {
            (entry.file, entry.line, entry.col)
        } else {
            (
                entry.expansion_file,
                entry.expansion_line,
                entry.expansion_col,
            )
        };
        let path = self.line_map.files.get(file as usize)?;
        Some(Span::new(*files.get(path.as_path())?, line, col))
    }
}

pub(crate) fn file_ids(program: &Program) -> BTreeMap<&Path, FileId> {
    program
        .symbols
        .files
        .iter()
        .enumerate()
        .map(|(index, file)| (file.path.as_path(), FileId(index as u32)))
        .collect()
}

pub(crate) fn shared_library_owners(program: &Program) -> BTreeMap<TargetId, TargetId> {
    program
        .link_targets
        .iter()
        .filter_map(|target| Some((target.id, target.shared_library_owner?)))
        .collect()
}

pub(crate) fn callee_name(site: &CallSite) -> &str {
    site.callee_name
        .as_str()
        .rsplit("::")
        .next()
        .unwrap_or_default()
}

pub(crate) fn resolve_implementation<'a>(
    program: &Program,
    registrar: &trace_ir::Function,
    file: FileId,
    name: &'a str,
) -> (&'a str, Option<FnId>) {
    let scope = registrar.name.rsplit_once("::").map(|(scope, _)| scope);
    resolve_implementation_in_scope(program, registrar.target, file, scope, name)
}

pub(crate) fn resolve_implementation_in_scope<'a>(
    program: &Program,
    target: Option<TargetId>,
    file: FileId,
    mut scope: Option<&str>,
    name: &'a str,
) -> (&'a str, Option<FnId>) {
    let relative = !name.starts_with("::");
    let name = name.trim_start_matches("::");
    let resolve = |candidate: &str| {
        if program.symbols.file_static_named(file, candidate).is_some()
            || program.symbols.global_named(target, candidate).is_some()
        {
            return Some(None);
        }
        defined_candidates(program, target, file, candidate)
    };
    if relative {
        while let Some(current) = scope {
            if let Some(found) = resolve(&format!("{current}::{name}")) {
                return (name, found);
            }
            scope = current.rsplit_once("::").map(|(parent, _)| parent);
        }
    }
    (name, resolve(name).flatten())
}

fn defined_candidates(
    program: &Program,
    target: Option<TargetId>,
    file: FileId,
    name: &str,
) -> Option<Option<FnId>> {
    let candidates =
        program
            .symbols
            .function_address_candidates_in_tu(name, file, target, &program.types);
    if candidates.is_empty() {
        return None;
    }
    let mut defined = candidates
        .into_iter()
        .filter(|&id| program.symbols.function(id).is_defined);
    Some(defined.next().filter(|_| defined.next().is_none()))
}

pub(crate) fn literal<'a>(node: Node<'_>, source: &'a str) -> Option<&'a str> {
    if node.kind() != "string_literal" {
        return None;
    }
    let value = text(node, source).strip_prefix('"')?.strip_suffix('"')?;
    (!value.contains(['\\', '"'])).then_some(value)
}

pub(crate) fn literal_string(node: Node<'_>, source: &str) -> Option<String> {
    if node.kind() == "concatenated_string" {
        children(node)
            .into_iter()
            .map(|part| literal(part, source))
            .collect()
    } else {
        literal(node, source).map(str::to_owned)
    }
}

pub(crate) fn is_std_array(node: Node<'_>, source: &str) -> bool {
    fn base_name(node: Node<'_>) -> Option<Node<'_>> {
        if node.kind() == "template_type" {
            node.child_by_field_name("name")
        } else {
            Some(node)
        }
    }
    let Some(base) = base_name(node).filter(|node| node.kind() == "qualified_identifier") else {
        return false;
    };
    base.child_by_field_name("scope")
        .is_some_and(|scope| text(scope, source) == "std")
        && base
            .child_by_field_name("name")
            .and_then(base_name)
            .is_some_and(|name| text(name, source) == "array")
}

pub(crate) fn descendants(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    let mut stack = vec![node];
    std::iter::from_fn(move || {
        let node = stack.pop()?;
        stack.extend(children(node).into_iter().rev());
        Some(node)
    })
}

pub(crate) fn children(node: Node<'_>) -> Vec<Node<'_>> {
    node.named_children(&mut node.walk())
        .filter(|child| !child.is_extra())
        .collect()
}

pub(crate) fn text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    node.utf8_text(source.as_bytes()).unwrap_or_default()
}

/// Prove the local or parameter is stable up to a registration call.
/// A local binding occurs inside the body. A parameter enters with the body.
pub(crate) fn stable_local(
    body: Node<'_>,
    call: Node<'_>,
    name: &str,
    binding: Option<Node<'_>>,
    source: &str,
) -> bool {
    let mut declarations = 0;
    let bound_at = binding.map_or(0, |node| node.end_byte());
    let refers_to_local = |target| {
        descendants(target).any(|part| part.kind() == "identifier" && text(part, source) == name)
    };
    for node in descendants(body).take_while(|node| node.start_byte() < call.start_byte()) {
        if node.kind() == "declaration" {
            let mut cursor = node.walk();
            declarations += node
                .children_by_field_name("declarator", &mut cursor)
                .filter_map(declarator_name)
                .filter(|&declarator| text(declarator, source) == name)
                .count();
        } else if node.kind() == "init_declarator" {
            if let (Some(declarator), Some(value)) = (
                node.child_by_field_name("declarator"),
                node.child_by_field_name("value"),
            ) {
                let reference =
                    descendants(declarator).any(|part| part.kind() == "reference_declarator");
                if reference && refers_to_local(value) {
                    return false;
                }
            }
        } else {
            let destination = match node.kind() {
                "pointer_expression"
                    if text(node, source).starts_with('&')
                        && !binding.is_some_and(|binding| {
                            binding.byte_range().contains(&node.start_byte())
                        }) =>
                {
                    node.child_by_field_name("argument")
                }
                "assignment_expression" if node.start_byte() >= bound_at => {
                    node.child_by_field_name("left")
                }
                "update_expression" if node.start_byte() >= bound_at => {
                    node.child_by_field_name("argument")
                }
                _ => None,
            };
            if destination.is_some_and(refers_to_local) {
                return false;
            }
        }
    }
    declarations == usize::from(binding.is_some())
}

pub(crate) fn declarator_name(mut node: Node<'_>) -> Option<Node<'_>> {
    while node.kind() != "identifier" {
        node = node.child_by_field_name("declarator")?;
    }
    Some(node)
}
