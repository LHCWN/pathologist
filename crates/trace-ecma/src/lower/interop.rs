//! Resolve module receivers after all ECMA bodies have been lowered. Only
//! value identities travel here. Callable values use ordinary ECMA flow.
use super::*;
use trace_ir::Language;

#[derive(Default)]
pub(super) struct Pending {
    pub(super) loads: FxHashMap<VarId, Load>,
    pub(super) written: FxHashSet<VarId>,
    pub(super) unknown_values: FxHashSet<VarId>,
    pub(super) unknown_returns: FxHashSet<FnId>,
    global_writes: FxHashMap<FnId, GlobalWrites>,
    global_slots: FxHashMap<VarId, String>,
    // None records an unknown global property write or a replacement of globalThis.
    loader_writes: FxHashSet<Option<&'static str>>,
    member_writes: MemberWrites,
    members: Vec<Member>,
    candidates: Vec<bool>,
    pub(super) track_writes: bool,
    pub(super) global_values: FxHashSet<VarId>,
    pub(super) method_receivers: FxHashMap<FnId, VarId>,
    pub(super) method_classes: FxHashMap<FnId, ReceiverClass>,
    pub(super) constructions: Vec<(FnId, VarId)>,
    pub(super) direct_classes: FxHashSet<SymbolRef>,
    pub(super) base_values: Vec<VarId>,
    pub(super) constructed: FxHashMap<VarId, (SymbolRef, Option<FnId>)>,
    pub(super) constructor_returns: FxHashSet<FnId>,
    pub(super) symbol_objects: FxHashMap<SymbolRef, VarId>,
    pub(super) object_symbols: FxHashMap<VarId, SymbolRef>,
    pub(super) storage_reads: FxHashMap<VarId, StorageRead>,
    pub(super) default_aliases: Vec<(VarId, VarId)>,
    pub(super) object_values: ObjectValues,
    pub(super) spread_arguments: FxHashMap<usize, SpreadArguments>,
    rebound_objects: FxHashSet<SymbolRef>,
    rebound_functions: FxHashSet<FnId>,
    rest_params: FxHashSet<VarId>,
}

#[derive(Default)]
pub(super) struct ObjectValues {
    projections: FxHashMap<VarId, Projection>,
    pub(super) contents: FxHashMap<VarId, Vec<StoredValue>>,
    pub(super) spreads: FxHashMap<VarId, Vec<VarId>>,
    pub(super) unknown_spreads: FxHashSet<VarId>,
    pub(super) stores: Vec<(VarId, StoredValue)>,
    properties: FxHashMap<String, usize>,
    pub(super) external_receivers: FxHashMap<usize, VarId>,
}

#[derive(Default)]
struct GlobalEscapes<'a> {
    roots: Vec<(FileId, VarId)>,
    // Each call owns a contiguous range of argument roots and an optional receiver.
    calls: Vec<(std::ops::Range<usize>, Option<VarId>)>,
    slots: FxHashSet<&'a str>,
}

struct Projection {
    base: VarId,
    property: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct StoredValue {
    property: Option<usize>,
    value: VarId,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ObjectAccess {
    Read { projection: VarId, spread: bool },
    Store(StoredValue),
    Write(usize),
}

impl ObjectValues {
    fn property_id(&mut self, name: String) -> usize {
        let next = self.properties.len();
        *self.properties.entry(name).or_insert(next)
    }

    pub(super) fn record_projection(&mut self, dst: VarId, base: VarId, name: Option<String>) {
        let property = name.map(|name| self.property_id(name));
        self.projections.insert(dst, Projection { base, property });
    }

    pub(super) fn stored_value(&mut self, value: VarId, name: Option<String>) -> StoredValue {
        let property = name.map(|name| self.property_id(name));
        StoredValue { property, value }
    }

    fn propagate<I: Iterator<Item = VarId>>(
        &mut self,
        sources: impl Fn(VarId) -> I,
        mut unknown: FxHashSet<VarId>,
        writes: &mut MemberWrites,
        globals: &FxHashSet<VarId>,
        escapes: GlobalEscapes<'_>,
        file: impl Fn(VarId) -> FileId,
    ) -> Option<()> {
        let mut groups: Vec<_> = writes
            .named
            .iter_mut()
            .map(|(name, receivers)| (Some(name.as_str()), receivers))
            .chain(std::iter::once((None, &mut writes.unknown)))
            .collect();
        // Unknown keys and receivers can combine unrelated parts of a large
        // program. Bound the work independently of wall-clock time.
        let mut remaining = (self.stores.len()
            + self.projections.len()
            + groups.iter().map(|(_, vars)| vars.len()).sum::<usize>())
        .saturating_mul(32)
        .max(1 << 20);
        let stores = std::mem::take(&mut self.stores);
        let mut pending: Vec<_> = stores
            .into_iter()
            .map(|(receiver, value)| (receiver, ObjectAccess::Store(value)))
            .collect();
        for (index, (_, vars)) in groups.iter().enumerate() {
            pending.extend(vars.iter().map(|&var| (var, ObjectAccess::Write(index))));
        }
        let mut accesses = FxHashMap::<_, FxHashSet<_>>::default();
        let mut readers = FxHashMap::<_, Vec<_>>::default();
        let mut projected_values = FxHashMap::<_, FxHashSet<_>>::default();
        let mut active_projections = FxHashSet::default();
        let mut opaque_stores = FxHashSet::default();
        while let Some((receiver, access)) = pending.pop() {
            remaining = remaining.checked_sub(1)?;
            let mut aliases = sources(receiver).peekable();
            let read = match access {
                ObjectAccess::Read { projection, spread } => {
                    // A spread copies the requested property, never its source
                    // object. If that source is opaque, the copied value is unknown.
                    let opaque_spread = spread
                        && aliases.peek().is_none()
                        && !self.contents.contains_key(&receiver)
                        && !self.projections.contains_key(&receiver);
                    if (opaque_spread
                        || unknown.contains(&receiver)
                        || self.unknown_spreads.contains(&receiver))
                        && unknown.insert(projection)
                    {
                        pending.extend(
                            accesses[&projection]
                                .iter()
                                .map(|&access| (projection, access)),
                        );
                    }
                    Some(projection)
                }
                ObjectAccess::Write(index) if unknown.contains(&receiver) => {
                    if let Some(name) = groups[index].0 {
                        writes.any_receiver_named.insert(name.to_owned());
                    } else {
                        writes.any_receiver_unknown = true;
                    }
                    None
                }
                _ => None,
            };
            let first_access = accesses.entry(receiver).or_default().insert(access);
            // A store on an opaque receiver may affect any object's matching property.
            let opaque_store = match access {
                ObjectAccess::Store(value)
                    if unknown.contains(&receiver) && opaque_stores.insert(value) =>
                {
                    Some(value)
                }
                _ => None,
            };
            if !first_access && opaque_store.is_none() {
                continue;
            }
            if first_access {
                pending.extend(aliases.map(|source| (source, access)));
                if let Some(projection) = self.projections.get(&receiver) {
                    pending.push((
                        projection.base,
                        ObjectAccess::Read {
                            projection: receiver,
                            spread: false,
                        },
                    ));
                    pending.extend(
                        projected_values
                            .get(&receiver)
                            .into_iter()
                            .flatten()
                            .map(|&value| (value, access)),
                    );
                }
                if let Some(projection) = read {
                    pending.extend(self.spreads.get(&receiver).into_iter().flatten().map(
                        |&source| {
                            (
                                source,
                                ObjectAccess::Read {
                                    projection,
                                    spread: true,
                                },
                            )
                        },
                    ));
                }
            }

            // Resume accesses when the base supplies a value for the projected
            // property. Unknown keys can match any property.
            let mut project = |projection, stored: StoredValue| {
                remaining = remaining.checked_sub(1)?;
                let property = self.projections[&projection].property;
                if property.is_some() && stored.property.is_some() && property != stored.property {
                    return Some(());
                }
                if projected_values
                    .entry(projection)
                    .or_default()
                    .insert(stored.value)
                {
                    pending.extend(
                        accesses[&projection]
                            .iter()
                            .map(|&access| (stored.value, access)),
                    );
                }
                (pending.len() <= remaining).then_some(())
            };
            if let Some(value) = opaque_store {
                for &projection in &active_projections {
                    project(projection, value)?;
                }
            }
            if !first_access {
                continue;
            }
            match access {
                ObjectAccess::Read { projection, .. } => {
                    if active_projections.insert(projection) {
                        for &value in &opaque_stores {
                            project(projection, value)?;
                        }
                    }
                    readers.entry(receiver).or_default().push(projection);
                    for &value in self.contents.get(&receiver).into_iter().flatten() {
                        project(projection, value)?;
                    }
                }
                ObjectAccess::Store(value) => {
                    self.contents.entry(receiver).or_default().push(value);
                    for &projection in readers.get(&receiver).into_iter().flatten() {
                        project(projection, value)?;
                    }
                }
                ObjectAccess::Write(index) => {
                    groups[index].1.insert(receiver);
                }
            }
            if pending.len() > remaining {
                return None;
            }
        }
        // A known property value is only a lower bound when an opaque
        // call could also have modified the same object through an alias.
        let GlobalEscapes {
            roots,
            slots,
            calls,
        } = escapes;
        if roots.is_empty() {
            return Some(());
        }
        groups.retain(|(name, vars)| {
            name.is_none_or(|key| loader_name(key).is_some() || slots.contains(key))
                && vars.iter().any(|var| self.projections.contains_key(var))
        });
        if groups.is_empty() {
            return Some(());
        }
        // Build the reverse graph once for all candidate files. Propagating
        // from globals handles cycles and shared helper inputs in linear work.
        let mut work: Vec<_> = roots.iter().map(|&(_, var)| var).collect();
        let mut reverse = FxHashMap::<_, Vec<_>>::default();
        let mut seen = FxHashSet::default();
        let mut reaches_global = FxHashSet::default();
        while let Some(var) = work.pop() {
            remaining = remaining.checked_sub(1)?;
            if !seen.insert(var) {
                continue;
            }
            if globals.contains(&var) {
                reaches_global.insert(var);
                continue;
            }
            let values = sources(var)
                .chain(
                    self.contents
                        .get(&var)
                        .into_iter()
                        .flatten()
                        .map(|stored| stored.value),
                )
                .chain(self.spreads.get(&var).into_iter().flatten().copied())
                .chain(projected_values.get(&var).into_iter().flatten().copied());
            for value in values {
                if work.len() >= remaining {
                    return None;
                }
                reverse.entry(value).or_default().push(var);
                work.push(value);
            }
        }
        work.extend(reaches_global.iter().copied());
        while let Some(var) = work.pop() {
            for &parent in reverse.get(&var).into_iter().flatten() {
                remaining = remaining.checked_sub(1)?;
                if reaches_global.insert(parent) {
                    work.push(parent);
                }
            }
        }
        // A shared receiver is exposed only by a call that also receives
        // the global object. Unrelated calls in the same file stay separate.
        for (range, receiver) in calls {
            let args = &roots[range];
            if args.iter().any(|(_, var)| reaches_global.contains(var)) {
                work.extend(receiver);
                work.extend(args.iter().map(|&(_, var)| var));
            }
        }
        let escaped_files: FxHashSet<_> = roots
            .into_iter()
            .filter_map(|(unit, var)| reaches_global.contains(&var).then_some(unit))
            .collect();
        let mut exposed = FxHashSet::default();
        while let Some(var) = work.pop() {
            remaining = remaining.checked_sub(1)?;
            if !exposed.insert(var) {
                continue;
            }
            work.extend(
                sources(var).chain(projected_values.get(&var).into_iter().flatten().copied()),
            );
            if work.len() > remaining {
                return None;
            }
        }
        // Replacing box.inner also invalidates reads of box.inner.g.
        // Follow dependent reads only: the old value of inner can still
        // be reached independently and was not itself passed to the call.
        let mut affected = FxHashSet::default();
        work.extend(exposed);
        while let Some(base) = work.pop() {
            if let Some(reads) = readers.remove(&base) {
                remaining = remaining.checked_sub(reads.len())?;
                work.extend(reads.into_iter().filter(|&read| affected.insert(read)));
            }
        }
        if let Some(&global) = globals.iter().min() {
            for (_, receivers) in groups {
                if receivers.iter().any(|&var| {
                    affected.contains(&var)
                        || (self.projections.contains_key(&var)
                            && !projected_values.contains_key(&var)
                            && escaped_files.contains(&file(var)))
                }) {
                    receivers.insert(global);
                }
            }
        }
        Some(())
    }
}

pub(super) struct SpreadArguments {
    pub(super) first_slot: usize,
    pub(super) values: Vec<VarId>,
    pub(super) unknown_elements: bool,
}

pub(super) struct StorageRead {
    pub(super) receiver: VarId,
    pub(super) owner: SymbolRef,
    pub(super) property: String,
}

pub(super) struct Load {
    pub(super) loader: &'static str,
    pub(super) module: String,
    pub(super) node_path: Option<PathBuf>,
}

pub(super) fn loader_name(name: &str) -> Option<&'static str> {
    match name {
        "requireNapi" => Some("requireNapi"),
        "requireNapiPreview" => Some("requireNapiPreview"),
        "require" => Some("require"),
        _ => None,
    }
}

impl Pending {
    pub(super) fn for_units(units: &[EcmaUnit]) -> Self {
        // Only files with a possible literal load need deferred resolution.
        let candidates: Vec<_> = units
            .iter()
            .map(|u| {
                u.source.contains("requireNapi")
                    || (u.source.contains("require") && u.source.contains(".node"))
            })
            .collect();
        let track_writes = candidates.iter().any(|&candidate| candidate);
        Self {
            track_writes,
            candidates,
            ..Self::default()
        }
    }

    pub(super) fn active(&self, unit: usize) -> bool {
        self.candidates[unit]
    }
}

#[derive(Default)]
struct GlobalWrites {
    // None means this function has competing writes to the slot.
    slots: FxHashMap<String, Option<GlobalLoad>>,
    barriers: Vec<usize>,
    clobbered: bool,
}

struct GlobalLoad {
    assignment: usize,
    end: usize,
    value: Option<VarId>,
}

impl GlobalWrites {
    fn collect(lowerer: &Lowerer<'_>, body: Node<'_>) -> Self {
        let mut writes = Self::default();
        let mut pending = vec![body];
        while let Some(node) = pending.pop() {
            match node.kind() {
                "call_expression" | "new_expression" | "await_expression" | "yield_expression" => {
                    // A call's effects follow evaluation of its callee and arguments.
                    writes.barriers.push(node.end_byte());
                }
                "while_statement" | "do_statement" | "for_statement" | "for_in_statement" => {
                    // A previous iteration may have already changed the slot.
                    writes.barriers.push(node.start_byte() + 1);
                }
                _ => {}
            }
            let operand = match node.kind() {
                "assignment_expression" | "augmented_assignment_expression" => {
                    node.child_by_field_name("left")
                }
                "for_in_statement" if node.child_by_field_name("kind").is_none() => {
                    node.child_by_field_name("left")
                }
                "update_expression" => node.child_by_field_name("argument"),
                "unary_expression"
                    if node
                        .child_by_field_name("operator")
                        .is_some_and(|operator| operator.kind() == "delete") =>
                {
                    node.child_by_field_name("argument")
                }
                _ => None,
            };
            if let Some(operand) = operand {
                for_each_write_target(operand, &mut |target| {
                    writes.record(lowerer, body, node, target);
                });
                if writes.clobbered {
                    break;
                }
            }
            if owns_function_body(node.kind()) {
                // A nested callable's computed name is evaluated here.
                // Its parameters and body only run when it is invoked.
                pending.extend(node.child_by_field_name("name"));
            } else {
                pending.extend(
                    node.named_children(&mut node.walk())
                        .filter(|part| !part.is_extra()),
                );
            }
        }
        writes.barriers.sort_unstable();
        writes
    }

    fn record(
        &mut self,
        lowerer: &Lowerer<'_>,
        body: Node<'_>,
        node: Node<'_>,
        mut target: Node<'_>,
    ) {
        loop {
            // The write may be in a different lexical block than the load.
            if let Some(name) = lowerer.global_property_spelling(target) {
                let load = node
                    .parent()
                    .filter(|stmt| {
                        body.kind() == "statement_block"
                            && node.kind() == "assignment_expression"
                            && node.child_by_field_name("left") == Some(target)
                            && stmt.kind() == "expression_statement"
                            && stmt.parent() == Some(body)
                    })
                    .map(|stmt| GlobalLoad {
                        assignment: node.start_byte(),
                        end: stmt.end_byte(),
                        value: None,
                    });
                self.slots
                    .entry(name)
                    .and_modify(|entry| *entry = None)
                    .or_insert(load);
                return;
            }
            if target.kind() == "identifier" && lowerer.text(target) == "globalThis" {
                self.clobbered = true;
                return;
            }
            let Some(base) = target.child_by_field_name("object").or_else(|| {
                let inner = unwrap_value(target);
                (inner != target).then_some(inner)
            }) else {
                return;
            };
            target = base;
        }
    }
}

fn for_each_write_target<'tree>(node: Node<'tree>, visit: &mut impl FnMut(Node<'tree>)) {
    let child = match node.kind() {
        "array_pattern" | "object_pattern" => {
            for child in node
                .named_children(&mut node.walk())
                .filter(|n| !n.is_extra())
            {
                for_each_write_target(child, visit);
            }
            return;
        }
        "pair_pattern" => node.child_by_field_name("value"),
        "assignment_pattern" | "object_assignment_pattern" => node.child_by_field_name("left"),
        "rest_pattern" | "parenthesized_expression" | "non_null_expression" => {
            first_expression(node)
        }
        _ => {
            visit(node);
            return;
        }
    };
    if let Some(child) = child {
        for_each_write_target(child, visit);
    }
}

fn owns_function_body(kind: &str) -> bool {
    is_closure(kind)
        || matches!(
            kind,
            "function_declaration" | "generator_function_declaration" | "method_definition"
        )
}

fn write_scope(mut node: Node<'_>) -> Node<'_> {
    while let Some(parent) = node.parent() {
        if owns_function_body(parent.kind()) && parent.child_by_field_name("body") == Some(node) {
            break;
        }
        node = parent;
    }
    node
}

struct Member {
    site: usize,
    unit: usize,
    receiver: VarId,
    namespace: Option<SymbolRef>,
    property: String,
    descriptor: Option<Vec<String>>,
    fallback: MemberFallback,
}

#[derive(Debug, Clone)]
pub(super) enum MemberFallback {
    Direct(FnId),
    Indirect(VarId),
    Getter(FnId, Span),
    GetterRead(FnId),
    External(Option<String>),
}

// Require every input of a slot to agree. Cycles without a proof,
// reassigned bindings and unrelated arguments stay unresolved.
#[derive(Default)]
struct Inputs(FxHashMap<VarId, Vec<VarId>>);

#[derive(Default)]
struct MemberWrites {
    named: FxHashMap<String, FxHashSet<VarId>>,
    unknown: FxHashSet<VarId>,
    any_receiver_named: FxHashSet<String>,
    any_receiver_unknown: bool,
    unresolved_named: FxHashMap<String, FxHashSet<FileId>>,
    unresolved_unknown: FxHashSet<FileId>,
}

impl MemberWrites {
    fn tracks_receivers(&self) -> bool {
        !self.named.is_empty() || !self.unknown.is_empty()
    }

    fn matches_any_receiver(&self, property: &str) -> bool {
        self.any_receiver_unknown || self.any_receiver_named.contains(property)
    }

    fn matching(&self, property: &str) -> impl Fn(VarId) -> bool + '_ {
        let any_receiver = self.matches_any_receiver(property);
        let named = self.named.get(property);
        move |var| {
            any_receiver
                || self.unknown.contains(&var)
                || named.is_some_and(|vars| vars.contains(&var))
        }
    }

    fn unresolved(&self, property: &str, file: FileId) -> bool {
        self.unresolved_unknown.contains(&file)
            || self
                .unresolved_named
                .get(property)
                .is_some_and(|files| files.contains(&file))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CallableInput {
    Function(FnId),
    Alias(VarId),
}

enum CallableSources {
    One(CallableInput),
    Many(Vec<CallableInput>),
}

impl CallableSources {
    fn insert(&mut self, input: CallableInput) {
        match self {
            Self::One(first) if *first != input => *self = Self::Many(vec![*first, input]),
            Self::Many(inputs) if !inputs.contains(&input) => inputs.push(input),
            _ => {}
        }
    }

    fn as_slice(&self) -> &[CallableInput] {
        match self {
            Self::One(input) => std::slice::from_ref(input),
            Self::Many(inputs) => inputs,
        }
    }
}

impl Inputs {
    fn new(
        program: &trace_ir::Program,
        facts: &EcmaFacts,
        pending: &mut Pending,
        inherited_values: impl Iterator<Item = VarId>,
    ) -> Option<Self> {
        let Pending {
            written,
            loads,
            unknown_returns,
            members,
            member_writes,
            global_values,
            global_slots,
            method_receivers,
            method_classes,
            constructions,
            constructed,
            base_values,
            constructor_returns,
            object_symbols,
            symbol_objects,
            storage_reads,
            default_aliases,
            object_values,
            spread_arguments,
            rebound_objects,
            rebound_functions,
            rest_params,
            ..
        } = pending;
        let file = |v: VarId| program.symbols.variable(v).span.file;
        let implicit_receiver = |var: VarId| {
            program
                .symbols
                .variable(var)
                .fn_id
                .and_then(|id| method_receivers.get(&id))
                == Some(&var)
        };
        let files: FxHashSet<_> = loads.keys().map(|&v| file(v)).collect();
        let active = |v| files.contains(&file(v));
        let mut inputs = Self::default();
        let mut mutation_inputs = Self::default();
        let mut opaque_base_calls = FxHashMap::default();
        let mut spread_inputs: FxHashMap<VarId, Vec<&[VarId]>> = FxHashMap::default();
        let mut unknown_spread_params = FxHashSet::default();
        let mut this_receivers = Self::default();
        let track_aliases = member_writes.tracks_receivers() || !base_values.is_empty();
        if track_aliases {
            for &(dst, src) in default_aliases.iter() {
                mutation_inputs.0.entry(dst).or_default().push(src);
            }
        }
        let synchronous = |id| {
            facts
                .function(id)
                .is_some_and(|f| !f.is_async && !f.is_generator)
        };
        let mut callables = FxHashMap::default();
        for flow in &program.flow {
            let (dst, input) = match *flow {
                FlowConstraint::AddrOfFn { dst, callee } => (dst, CallableInput::Function(callee)),
                FlowConstraint::Copy { dst, src } => {
                    if active(dst) {
                        inputs.0.entry(dst).or_default().push(src);
                    } else if track_aliases {
                        mutation_inputs.0.entry(dst).or_default().push(src);
                    }
                    (dst, CallableInput::Alias(src))
                }
                _ => continue,
            };
            // Keep every distinct source so ambiguous calls can invalidate
            // the parameter proofs of all their possible targets.
            callables
                .entry(dst)
                .and_modify(|sources: &mut CallableSources| sources.insert(input))
                .or_insert(CallableSources::One(input));
        }
        for &(id, receiver) in constructions.iter() {
            if let Some(&this_var) = method_receivers.get(&id) {
                this_receivers.add_receiver(this_var, receiver);
            }
        }
        // Index potential callees and their argument aliases before testing
        // whether any deferred method can supply a return value.
        let mut calls = Vec::new();
        let mut members = members.iter().peekable();
        let mut escaped = FxHashSet::default();
        let mut escapes = GlobalEscapes::default();
        let track_escapes = !global_values.is_empty() && !object_values.projections.is_empty();
        if track_escapes {
            escapes
                .slots
                .extend(global_slots.values().map(String::as_str));
        }
        if track_escapes && !base_values.is_empty() {
            escapes
                .roots
                .extend(inherited_values.map(|var| (file(var), var)));
            escapes.roots.extend(
                object_values
                    .stores
                    .iter()
                    .filter(|(receiver, _)| {
                        implicit_receiver(*receiver) || object_symbols.contains_key(receiver)
                    })
                    .map(|(receiver, stored)| (file(*receiver), stored.value)),
            );
        }
        let mut uncertain_call_inputs = FxHashSet::default();
        let mut callable_actuals: Vec<_> = program
            .fn_returns
            .values()
            .flatten()
            .filter_map(|flow| match *flow {
                ReturnFlow::Copy { src } => Some(src),
                _ => None,
            })
            .chain(default_aliases.iter().map(|&(_, src)| src))
            .collect();
        for (index, site) in program.symbols.call_sites.iter().enumerate() {
            let spread = spread_arguments.get(&index);
            // Returned or passed callable values can introduce callers beyond
            // the calls for which we have a unique argument proof.
            callable_actuals.extend(site.var_args.iter().map(|&(_, actual)| actual));
            if let Some(spread) = spread {
                callable_actuals.extend(spread.values.iter().copied());
            }
            while let Some(var) = callable_actuals.pop() {
                let Some(sources) = callables.get(&var).filter(|_| escaped.insert(var)) else {
                    continue;
                };
                for input in sources.as_slice() {
                    match *input {
                        CallableInput::Alias(src) => callable_actuals.push(src),
                        CallableInput::Function(id) => {
                            let target = program.symbols.function(id);
                            if files.contains(&target.span.file) {
                                uncertain_call_inputs.extend(target.params.iter().copied());
                                uncertain_call_inputs.extend(method_receivers.get(&id).copied());
                            }
                        }
                    }
                }
            }
            let member = members.next_if(|member| member.site == index);
            if let Some(Member {
                fallback: MemberFallback::Getter(id, _),
                receiver,
                ..
            }) = member
            {
                if let Some(&this_var) = method_receivers.get(id) {
                    this_receivers.add_receiver(this_var, *receiver);
                }
                continue;
            }
            let (direct, indirect) = match member.map(|member| &member.fallback) {
                Some(MemberFallback::Direct(id) | MemberFallback::GetterRead(id)) => {
                    (Some(*id), None)
                }
                Some(MemberFallback::Indirect(var)) => (None, Some(*var)),
                _ => (site.callee_fn_id, site.callee_var),
            };
            let proven = direct.or_else(|| {
                Self::callable(indirect?, &mut callables, |var| {
                    written.contains(&var) || storage_reads.contains_key(&var)
                })
            });
            let alternatives = if let (None, Some(var)) = (proven, indirect) {
                Self::possible_callables(var, &callables)
            } else {
                Vec::new()
            };
            if track_escapes
                && (site.return_dst.is_none()
                    || proven.is_none_or(|id| !program.symbols.function(id).is_defined))
            {
                let receiver = member
                    .map(|m| m.receiver)
                    .or_else(|| object_values.external_receivers.get(&index).copied());
                let start = escapes.roots.len();
                let actuals = site.var_args.iter().map(|&(_, var)| var).chain(
                    spread
                        .into_iter()
                        .flat_map(|args| args.values.iter().copied()),
                );
                for var in actuals {
                    escapes.roots.push((site.span.file, var));
                }
                // Before store propagation, contents holds fresh literal
                // temporaries and rest parameters. Expand only the literal
                // tree passed here, without following aliases to older values.
                let mut next = start;
                while next < escapes.roots.len() {
                    let (_, arg) = escapes.roots[next];
                    next += 1;
                    if !rest_params.contains(&arg) {
                        if let Some(values) = object_values.contents.get(&arg) {
                            escapes
                                .roots
                                .extend(values.iter().map(|v| (site.span.file, v.value)));
                        }
                    }
                }
                let end = escapes.roots.len();
                if start != end {
                    escapes.calls.push((start..end, receiver));
                }
            }
            if !base_values.is_empty()
                && proven.is_none_or(|id| !program.symbols.function(id).is_defined)
                && (!site.var_args.is_empty() || spread.is_some_and(|args| !args.values.is_empty()))
            {
                if let Some(dst) = site.return_dst {
                    // An opaque mixin may return or extend a class it receives.
                    opaque_base_calls.insert(dst, index);
                }
            }
            for id in proven.into_iter().chain(alternatives) {
                let target = program.symbols.function(id);
                if !target.is_defined {
                    continue;
                }
                if let Some(&this_var) = method_receivers.get(&id) {
                    if let Some(member) = member {
                        this_receivers.add_receiver(this_var, member.receiver);
                    } else if site.return_dst.is_some() {
                        uncertain_call_inputs.insert(this_var);
                    }
                }
                if track_aliases {
                    let rest = target
                        .params
                        .last()
                        .filter(|param| rest_params.contains(param));
                    for &(slot, actual) in &site.var_args {
                        if let Some(&param) = target.params.get(slot as usize).or(rest) {
                            if rest == Some(&param) {
                                object_values.contents.entry(param).or_default().push(
                                    StoredValue {
                                        property: None,
                                        value: actual,
                                    },
                                );
                            } else {
                                mutation_inputs.0.entry(param).or_default().push(actual);
                            }
                        }
                    }
                    if let Some(spread) = spread {
                        // Each possible slot shares the call site's candidates.
                        let first_slot = rest.map_or(spread.first_slot, |_| {
                            spread.first_slot.min(target.params.len() - 1)
                        });
                        for &param in target.params.iter().skip(first_slot) {
                            if !spread.values.is_empty() {
                                if rest == Some(&param) {
                                    object_values.contents.entry(param).or_default().extend(
                                        spread.values.iter().map(|&value| StoredValue {
                                            property: None,
                                            value,
                                        }),
                                    );
                                } else {
                                    spread_inputs.entry(param).or_default().push(&spread.values);
                                }
                            }
                            if spread.unknown_elements {
                                if rest == Some(&param) {
                                    object_values.unknown_spreads.insert(param);
                                } else {
                                    unknown_spread_params.insert(param);
                                }
                            }
                        }
                    }
                    // Awaited async results can alias the returned object.
                    if let Some(dst) = site
                        .return_dst
                        .filter(|_| facts.function(id).is_some_and(|f| !f.is_generator))
                    {
                        mutation_inputs.add_returns(program, dst, id);
                    }
                }
                if files.contains(&target.span.file) {
                    calls.push((site, target, member, proven.is_some()));
                }
            }
        }
        written.extend(uncertain_call_inputs);
        // Node caches exports by resolved filename. Link repeated loads in
        // both directions for mutations only, keeping call results distinct.
        if member_writes.tracks_receivers() {
            let mut first = FxHashMap::default();
            for (&var, load) in loads.iter() {
                if let Some(path) = load.node_path.as_deref() {
                    let peer = *first.entry(path).or_insert(var);
                    if peer != var {
                        mutation_inputs.0.entry(var).or_default().push(peer);
                        mutation_inputs.0.entry(peer).or_default().push(var);
                    }
                }
            }
        }
        // Keep expression-local temporaries for source attribution, but
        // give every unshadowed globalThis read the same receiver origin.
        let global_object = global_values.iter().copied().min();
        let receiver_sources = |var| {
            inputs
                .sources_with(&mutation_inputs, var)
                .chain(this_receivers.0.get(&var).into_iter().flatten())
                .chain(
                    spread_inputs
                        .get(&var)
                        .into_iter()
                        .flatten()
                        .flat_map(|slots| slots.iter()),
                )
                .copied()
                .chain(global_object.filter(|&root| root != var && global_values.contains(&var)))
        };
        object_values.propagate(
            receiver_sources,
            unknown_spread_params,
            member_writes,
            global_values,
            escapes,
            file,
        )?;

        // These are possible bases, so keep every reachable class even when
        // the corresponding value cannot prove a unique receiver.
        let mut inherited_classes = FxHashSet::default();
        let mut seen = FxHashSet::default();
        let mut bases = std::mem::take(base_values);
        while let Some(var) = bases.pop() {
            if seen.insert(var) {
                if let Some(symbol) = object_symbols
                    .get(&var)
                    .filter(|s| s.kind == EcmaSymbolKind::Class)
                {
                    inherited_classes.insert(symbol);
                }
                bases.extend(inputs.sources_with(&mutation_inputs, var).copied());
                if let Some(&index) = opaque_base_calls.get(&var) {
                    bases.extend(
                        program.symbols.call_sites[index]
                            .var_args
                            .iter()
                            .map(|&(_, var)| var),
                    );
                    if let Some(spread) = spread_arguments.get(&index) {
                        bases.extend(spread.values.iter().copied());
                    }
                }
                bases.extend(object_values.projections.get(&var).map(|read| read.base));
                bases.extend(
                    object_values
                        .spreads
                        .get(&var)
                        .into_iter()
                        .flatten()
                        .copied(),
                );
                bases.extend(
                    object_values
                        .contents
                        .get(&var)
                        .into_iter()
                        .flatten()
                        .map(|stored| stored.value),
                );
                bases.extend(
                    spread_inputs
                        .get(&var)
                        .into_iter()
                        .flatten()
                        .flat_map(|values| values.iter().copied()),
                );
            }
        }

        let object_rebound = |owner: &SymbolRef, use_file| {
            if rebound_objects.contains(owner) {
                return true;
            }
            let mut path = owner.path.as_str();
            while let Some((parent, member)) = path.rsplit_once('.') {
                let namespace = SymbolRef {
                    module: owner.module,
                    path: parent.to_owned(),
                    kind: EcmaSymbolKind::Namespace,
                };
                if rebound_objects.contains(&namespace)
                    || member_writes.unresolved(member, use_file)
                    || member_writes.matches_any_receiver(member)
                    || symbol_objects
                        .get(&namespace)
                        .is_some_and(|&var| member_writes.matching(member)(var))
                {
                    return true;
                }
                path = parent;
            }
            false
        };

        // Confirm dispatch against the copy graph and writes through actuals
        // before adding any positive argument or return provenance.
        for (site, target, member, in_scope) in &mut calls {
            *in_scope = *in_scope
                && target.span.file == site.span.file
                && !rebound_functions.contains(&target.id)
                && (member.is_some()
                    || site.return_dst.is_none()
                    || !method_classes.contains_key(&target.id))
                && member.is_none_or(|member| {
                    let replaced = member_writes.matching(&member.property);
                    if member_writes.unresolved(&member.property, site.span.file) {
                        return false;
                    }
                    let is_this = implicit_receiver(member.receiver);
                    let Some(symbol) = method_classes
                        .get(&target.id)
                        .map(|class| &class.symbol)
                        .or(member.namespace.as_ref())
                    else {
                        return false;
                    };
                    let static_side = method_classes
                        .get(&target.id)
                        .is_none_or(|class| class.static_side);
                    if object_rebound(symbol, site.span.file)
                        || (is_this && static_side && inherited_classes.contains(symbol))
                    {
                        return false;
                    }
                    inputs
                        .resolve_with(
                            is_this.then_some(&this_receivers),
                            member.receiver,
                            |var| {
                                if static_side {
                                    return (object_symbols.get(&var) == Some(symbol))
                                        .then_some(());
                                }
                                let (constructed, ctor) = constructed.get(&var)?;
                                (constructed == symbol
                                    && ctor.is_none_or(|id| {
                                        program.symbols.function(id).is_defined
                                            && !constructor_returns.contains(&id)
                                    }))
                                .then_some(())
                            },
                            |var| {
                                written.contains(&var)
                                    || storage_reads.contains_key(&var)
                                    || replaced(var)
                            },
                        )
                        .is_some()
                });
        }
        let is_written = &*written;
        let rejected_reads: Vec<_> = storage_reads
            .iter()
            .filter_map(|(&value, read)| {
                let is_this = implicit_receiver(read.receiver);
                if !active(value)
                    || object_rebound(&read.owner, file(value))
                    || (is_this && inherited_classes.contains(&read.owner))
                    || member_writes.unresolved(&read.property, file(value))
                {
                    return Some(value);
                }
                let property_is_written = member_writes.matching(&read.property);
                inputs
                    .resolve_with(
                        is_this.then_some(&this_receivers),
                        read.receiver,
                        |var| (object_symbols.get(&var) == Some(&read.owner)).then_some(()),
                        |var| {
                            is_written.contains(&var)
                                || storage_reads.contains_key(&var)
                                || property_is_written(var)
                        },
                    )
                    .is_none()
                    .then_some(value)
            })
            .collect();
        written.extend(rejected_reads);
        for (site, target, _, in_scope) in calls {
            if !in_scope {
                // Cross-file and uncertain dispatch can invalidate a proof,
                // but cannot provide positive actual or return provenance.
                written.extend(target.params.iter().copied());
                continue;
            }
            for (slot, &param) in target.params.iter().enumerate() {
                if rest_params.contains(&param) {
                    continue;
                }
                let actual = site
                    .var_args
                    .iter()
                    .find(|(i, _)| *i as usize == slot)
                    .map(|&(_, v)| v);
                inputs
                    .0
                    .entry(param)
                    .or_default()
                    .push(actual.unwrap_or(param));
            }
            if let Some(dst) = site
                .return_dst
                .filter(|_| synchronous(target.id) && !unknown_returns.contains(&target.id))
            {
                inputs.add_returns(program, dst, target.id);
            }
        }
        Some(inputs)
    }

    fn add_returns(&mut self, program: &trace_ir::Program, dst: VarId, id: FnId) {
        for ret in program.fn_returns.get(&id).into_iter().flatten() {
            if let ReturnFlow::Copy { src } = *ret {
                self.0.entry(dst).or_default().push(src);
            }
        }
    }

    // Cache only successful resolutions so a negative proof still has
    // access to every possible target through the original copy graph.
    fn callable(
        mut var: VarId,
        callables: &mut FxHashMap<VarId, CallableSources>,
        blocked: impl Fn(VarId) -> bool,
    ) -> Option<FnId> {
        let mut path = Vec::new();
        let mut seen = FxHashSet::default();
        let target = loop {
            if blocked(var) {
                return None;
            }
            match callables.get(&var)? {
                CallableSources::One(CallableInput::Function(target)) => break *target,
                CallableSources::One(CallableInput::Alias(src)) if seen.insert(var) => {
                    path.push(var);
                    var = *src;
                }
                _ => return None,
            }
        };
        for var in path {
            callables.insert(var, CallableSources::One(CallableInput::Function(target)));
        }
        Some(target)
    }

    fn possible_callables(
        start: VarId,
        callables: &FxHashMap<VarId, CallableSources>,
    ) -> Vec<FnId> {
        let Some(sources) = callables.get(&start) else {
            return Vec::new();
        };
        if let CallableSources::One(CallableInput::Function(id)) = sources {
            return vec![*id];
        }
        let mut pending = vec![start];
        let mut seen = FxHashSet::default();
        let mut targets = Vec::new();
        while let Some(var) = pending.pop() {
            if !seen.insert(var) {
                continue;
            }
            for input in callables
                .get(&var)
                .map(CallableSources::as_slice)
                .unwrap_or_default()
            {
                match *input {
                    CallableInput::Function(id) if !targets.contains(&id) => targets.push(id),
                    CallableInput::Function(_) => {}
                    CallableInput::Alias(src) => pending.push(src),
                }
            }
        }
        targets
    }

    fn add_receiver(&mut self, this_var: VarId, receiver: VarId) {
        // Recursion through `this` supplies no new receiver.
        if receiver != this_var {
            self.0.entry(this_var).or_default().push(receiver);
        }
    }

    fn sources_with<'a>(&'a self, other: &'a Self, var: VarId) -> impl Iterator<Item = &'a VarId> {
        self.0
            .get(&var)
            .into_iter()
            .flatten()
            .chain(other.0.get(&var).into_iter().flatten())
    }

    fn resolve<T: Eq>(
        &self,
        start: VarId,
        seed: impl Fn(VarId) -> Option<T>,
        written: impl Fn(VarId) -> bool,
    ) -> Option<T> {
        self.resolve_with(None, start, seed, written)
    }

    fn resolve_with<T: Eq>(
        &self,
        additional: Option<&Self>,
        start: VarId,
        seed: impl Fn(VarId) -> Option<T>,
        written: impl Fn(VarId) -> bool,
    ) -> Option<T> {
        if written(start) {
            return None;
        }
        if !self.0.contains_key(&start)
            && additional.is_none_or(|inputs| !inputs.0.contains_key(&start))
        {
            return seed(start);
        }
        let mut pending = vec![start];
        let mut seen = FxHashSet::default();
        let mut value = None;
        while let Some(var) = pending.pop() {
            if written(var) {
                return None;
            }
            if !seen.insert(var) {
                continue;
            }
            if let Some(seed) = seed(var) {
                if value.as_ref().is_some_and(|v| *v != seed) {
                    return None;
                }
                value = Some(seed);
            } else {
                let mut sources = self
                    .0
                    .get(&var)
                    .into_iter()
                    .flatten()
                    .chain(
                        additional
                            .and_then(|inputs| inputs.0.get(&var))
                            .into_iter()
                            .flatten(),
                    )
                    .peekable();
                sources.peek()?;
                for &source in sources {
                    if source == var {
                        return None;
                    }
                    pending.push(source);
                }
            }
        }
        value
    }
}

impl Lowerer<'_> {
    pub(super) fn record_rest_parameter(&mut self, param: Node<'_>, var: VarId) {
        if self.interop.track_writes && collect::parameter_pattern(param).kind() == "rest_pattern" {
            self.interop.rest_params.insert(var);
        }
    }

    pub(super) fn declare_pattern(&mut self, pattern: Node<'_>, scope: usize) {
        for_each_write_target(pattern, &mut |target| {
            if matches!(
                target.kind(),
                "identifier" | "shorthand_property_identifier_pattern"
            ) {
                self.declare_in_scope(target, scope);
            }
        });
    }

    pub(super) fn record_pattern_write(&mut self, operand: Node<'_>, scope: usize) {
        if !self.interop.track_writes {
            return;
        }
        for_each_write_target(operand, &mut |target| {
            if matches!(
                target.kind(),
                "identifier" | "shorthand_property_identifier_pattern"
            ) {
                if let Some(var) = self.scopes[scope]
                    .get(&self.text(target))
                    .and_then(Binding::variable)
                {
                    self.interop.written.insert(var);
                }
            }
        });
    }

    pub(super) fn record_local_write(&mut self, operand: Node<'_>, receiver: Option<VarId>) {
        if !self.interop.track_writes {
            return;
        }
        for_each_write_target(operand, &mut |target| match target.kind() {
            "identifier" | "shorthand_property_identifier_pattern" => {
                let name = self.text(target);
                if let Some(binding) = self.lookup(&name) {
                    if let Some(var) = binding.variable() {
                        self.interop.written.insert(var);
                    } else {
                        match binding {
                            Binding::Direct(id) => {
                                self.interop.rebound_functions.insert(id);
                            }
                            Binding::Symbol(symbol) => self.record_symbol_write(symbol),
                            _ => {}
                        }
                    }
                } else if name == "globalThis" {
                    self.record_global_write(None);
                } else {
                    self.record_global_write(Some(&name));
                }
            }
            "member_expression" | "subscript_expression" => {
                self.record_member_write(target, (target == operand).then_some(receiver).flatten());
            }
            _ => {}
        });
    }

    fn record_member_write(&mut self, target: Node<'_>, evaluated: Option<VarId>) {
        if let Some(var) = self.value_storage(target) {
            self.interop.written.insert(var);
        } else if let Some(symbol) = self.indexed_symbol_expression(target) {
            self.record_symbol_write(symbol);
        }
        let Some(object) = target.child_by_field_name("object").map(unwrap_value) else {
            return;
        };
        let property = self.member_write_name(target);
        if object.kind() == "identifier"
            && self.text(object) == "globalThis"
            && self.lookup("globalThis").is_none()
        {
            self.record_global_write(property.as_deref());
            return;
        }
        let receiver = evaluated.or_else(|| {
            let mut base = object;
            // Some indexed member reads already resolved a storage binding.
            while matches!(base.kind(), "member_expression" | "subscript_expression")
                && self.value_storage(base).is_none()
            {
                base = unwrap_value(base.child_by_field_name("object")?);
            }
            let var = if base.kind() == "this" {
                self.this_var
            } else {
                self.value_storage(base).or_else(|| {
                    let symbol = self.indexed_symbol_expression(base)?;
                    matches!(
                        symbol.kind,
                        EcmaSymbolKind::Class | EcmaSymbolKind::Namespace
                    )
                    .then(|| self.symbol_object_value(symbol, base))
                })
            }?;
            if base == object {
                Some(var)
            } else {
                Some(self.member_projection(object, var))
            }
        });
        let writes = &mut self.interop.member_writes;
        if receiver.is_none_or(|var| self.interop.object_values.projections.contains_key(&var)) {
            let file = self.units[self.current_unit].file;
            if let Some(property) = &property {
                writes
                    .unresolved_named
                    .entry(property.clone())
                    .or_default()
                    .insert(file);
            } else {
                writes.unresolved_unknown.insert(file);
            }
        }
        let Some(receiver) = receiver else { return };
        let vars = match property {
            Some(property) => writes.named.entry(property).or_default(),
            None => &mut writes.unknown,
        };
        vars.insert(receiver);
    }

    fn record_symbol_write(&mut self, symbol: SymbolRef) {
        if matches!(
            symbol.kind,
            EcmaSymbolKind::Class | EcmaSymbolKind::Namespace
        ) {
            self.interop.rebound_objects.insert(symbol);
        } else if let Some(var) = self.symbol_value(&symbol) {
            self.interop.written.insert(var);
        } else if let Some(Callee::Direct(id)) = self.symbol_callee(&symbol) {
            self.interop.rebound_functions.insert(id);
        }
    }

    pub(super) fn member_write_name(&self, target: Node<'_>) -> Option<String> {
        if let Some(property) = target.child_by_field_name("property") {
            return Some(self.text(property));
        }
        let index = target
            .child_by_field_name("index")
            .filter(|n| n.kind() == "string")?;
        let text = self.text(index);
        text.get(1..text.len().checked_sub(1)?)
            .filter(|p| !p.contains('\\'))
            .map(str::to_owned)
    }

    fn record_global_write(&mut self, property: Option<&str>) {
        let loader = match property {
            Some(name) => match loader_name(name) {
                Some(loader) => Some(loader),
                None => return,
            },
            None => None,
        };
        self.interop.loader_writes.insert(loader);
    }

    pub(super) fn record_global_loader(
        &mut self,
        assignment: Node<'_>,
        left: Node<'_>,
        src: VarId,
    ) {
        if !self.interop.loads.contains_key(&src) {
            return;
        }
        let Some(property) = self.global_property(left) else {
            return;
        };
        if !self.interop.global_writes.contains_key(&self.current_fn) {
            let writes = GlobalWrites::collect(self, write_scope(assignment));
            self.interop.global_writes.insert(self.current_fn, writes);
        }
        let slot = self
            .interop
            .global_writes
            .get_mut(&self.current_fn)
            .filter(|writes| !writes.clobbered)
            .and_then(|writes| writes.slots.get_mut(&property));
        if let Some(Some(load)) = slot {
            if load.assignment == assignment.start_byte() {
                load.value = Some(src);
                self.interop.global_slots.insert(src, property);
            }
        }
    }

    pub(super) fn global_load(&self, object: Node<'_>) -> Option<VarId> {
        let writes = self.interop.global_writes.get(&self.current_fn)?;
        let property = self.global_property(object)?;
        let load = writes.slots.get(&property)?.as_ref()?;
        let at = object.start_byte();
        let first_barrier = writes.barriers.partition_point(|&end| end <= load.end);
        if load.end > at
            || writes
                .barriers
                .get(first_barrier)
                .is_some_and(|&end| end <= at)
        {
            return None;
        }
        load.value
    }

    pub(super) fn defer_member(
        &mut self,
        receiver: VarId,
        property: String,
        fallback: MemberFallback,
        node: Node<'_>,
    ) {
        let descriptor = matches!(property.as_str(), "getFunction" | "getClass")
            .then(|| literal_arguments(self, node))
            .flatten();
        let namespace = self
            .static_receiver_symbol(receiver)
            .filter(|symbol| symbol.kind == EcmaSymbolKind::Namespace);
        self.interop.members.push(Member {
            site: self.program.symbols.call_sites.len(),
            unit: self.current_unit,
            receiver,
            namespace,
            property,
            descriptor,
            fallback,
        });
    }

    pub(super) fn resolve_interop(&mut self) {
        let mut pending = std::mem::take(&mut self.interop);
        pending.written.extend(pending.unknown_values.drain());
        // A skipped subtree can replace a process-wide loader or mutate an
        // alias in another module. Keep ordinary dispatch through the fallbacks.
        let complete = self.limited_units.is_empty();
        pending.loads.retain(|_, load| {
            complete
                && !pending.loader_writes.contains(&Some(load.loader))
                && !pending.loader_writes.contains(&None)
        });
        let inherited_values = self
            .static_fields
            .iter()
            .flat_map(|fields| fields.values().copied())
            .chain(
                self.getters
                    .iter()
                    .flat_map(|id| self.program.fn_returns.get(id).into_iter().flatten())
                    .filter_map(|ret| match *ret {
                        ReturnFlow::Copy { src } => Some(src),
                        _ => None,
                    }),
            );
        let inputs = if pending.loads.is_empty() {
            Inputs::default()
        } else if let Some(inputs) =
            Inputs::new(self.program, self.facts, &mut pending, inherited_values)
        {
            inputs
        } else {
            pending.loads.clear();
            self.program.diagnostics.push(trace_ir::Diagnostic {
                severity: DiagnosticSeverity::Warning,
                file: None,
                line: 0,
                message: "ECMA receiver provenance work limit reached; loader-derived NAPI evidence omitted".into(),
                stage: "ecma".into(),
            });
            Inputs::default()
        };
        let Pending {
            mut loads,
            written,
            members,
            member_writes,
            global_values,
            global_slots,
            candidates,
            ..
        } = pending;
        // Writes through copies of globalThis can replace loaders and slots.
        let mut clobbered = FxHashMap::default();
        // A receiver that could not be modeled blocks member matches in its
        // own file. Treating it as a process-wide loader write also requires
        // evidence that the written receiver can hold the global object.
        let unknown_global_write = member_writes.any_receiver_unknown
            || !member_writes.unknown.is_disjoint(&global_values);
        let mut replaced_global = |property| {
            unknown_global_write
                || member_writes.any_receiver_named.contains(property)
                || *clobbered.entry(property).or_insert_with(|| {
                    member_writes
                        .named
                        .get(property)
                        .is_some_and(|receivers| !receivers.is_disjoint(&global_values))
                })
        };
        if !global_values.is_empty()
            || unknown_global_write
            || !member_writes.any_receiver_named.is_empty()
        {
            loads.retain(|var, load| {
                !replaced_global(load.loader)
                    && !global_slots
                        .get(var)
                        .is_some_and(|slot| replaced_global(slot.as_str()))
            });
        }
        let written = &written;
        let blocked = |property: &str, file| {
            let unresolved = member_writes.unresolved(property, file);
            let replaced = member_writes.matching(property);
            move |var| unresolved || written.contains(&var) || replaced(var)
        };
        let mut classes = FxHashMap::default();
        let mut remaining = Vec::new();

        for member in members {
            let file = self.units[member.unit].file;
            if !candidates[member.unit] || matches!(member.fallback, MemberFallback::GetterRead(_))
            {
                remaining.push(member);
                continue;
            }
            let Some(module) = inputs.resolve(
                member.receiver,
                |var| loads.get(&var).map(|load| &load.module),
                blocked(&member.property, file),
            ) else {
                remaining.push(member);
                continue;
            };
            let site = &self.program.symbols.call_sites[member.site];
            let dst = site.return_dst;
            let name = format!("@ohos.{module}#{}", member.property);
            let id = self.external_at(&name, member.unit, site.span);
            self.facts.napi_members.insert(
                id,
                EcmaNapiMember {
                    module_name: module.clone(),
                    export_name: member.property.clone(),
                },
            );
            self.bind_member(member.site, id);
            if module != "ets_interop_js_napi" {
                continue;
            }
            let (Some(dst), Some(args)) = (dst, member.descriptor) else {
                continue;
            };

            match (member.property.as_str(), args.as_slice()) {
                ("getFunction", [owner, name]) => {
                    if let Some(function) =
                        descriptor_path(owner).and_then(|path| self.ets_method(&path, name, true))
                    {
                        self.emit_addr_of_fn(dst, function);
                    }
                }
                ("getClass", [owner]) => {
                    if let Some(class) = descriptor_path(owner) {
                        classes.insert(dst, class);
                    }
                }
                _ => {}
            }
        }
        for member in remaining {
            let site = &self.program.symbols.call_sites[member.site];
            let target = (!classes.is_empty()
                && !matches!(member.fallback, MemberFallback::GetterRead(_)))
            .then(|| {
                inputs.resolve(
                    member.receiver,
                    |var| classes.get(&var),
                    blocked(&member.property, site.span.file),
                )
            })
            .flatten()
            .and_then(|class| self.ets_method(class, &member.property, false));
            if let Some(id) = target {
                self.bind_member(member.site, id);
                continue;
            }
            match member.fallback {
                MemberFallback::Direct(id) | MemberFallback::GetterRead(id) => {
                    self.bind_member(member.site, id)
                }
                MemberFallback::Indirect(var) => self.bind_indirect_member(member.site, var),
                MemberFallback::Getter(getter, span) => {
                    // Ordinary dispatch calls the getter, then invokes the
                    // returned value. Emit that access only on this path.
                    let mut access = site.clone();
                    let dst = self.make_variable(
                        access.caller,
                        TempKind::Ret.prefix(),
                        span,
                        StorageClass::Local,
                        None,
                        true,
                        Some(TempKind::Ret),
                    );
                    access.id = self.program.symbols.alloc_call_id();
                    access.span = span;
                    access.var_args.clear();
                    access.details = None;
                    access.return_dst = Some(dst);
                    self.program.symbols.call_sites.push(access);
                    self.bind_member(self.program.symbols.call_sites.len() - 1, getter);
                    self.bind_indirect_member(member.site, dst);
                }
                MemberFallback::External(name) => {
                    let name = name.unwrap_or_else(|| site.callee_name.as_str().to_owned());
                    let id = self.external_at(&name, member.unit, site.span);
                    self.bind_member(member.site, id);
                }
            }
        }
    }

    fn bind_indirect_member(&mut self, index: usize, callee_var: VarId) {
        let site = &mut self.program.symbols.call_sites[index];
        site.callee_var = Some(callee_var);
        site.is_direct = false;
        if let Some(dst) = site.return_dst {
            self.program
                .flow
                .push(FlowConstraint::CallReturnIndirect { dst, callee_var });
        }
    }

    fn bind_member(&mut self, index: usize, callee: FnId) {
        let site = &mut self.program.symbols.call_sites[index];
        site.callee_fn_id = Some(callee);
        if let Some(dst) = site.return_dst {
            self.program
                .flow
                .push(FlowConstraint::CallReturnResolved { dst, callee });
        }
    }
}

/// Prove that a wrapper cannot also return undefined by falling through.
pub(super) fn always_exits(node: Node<'_>) -> bool {
    match node.kind() {
        "return_statement" | "throw_statement" => true,
        "statement_block" => node
            .named_children(&mut node.walk())
            .filter(|child| !child.is_extra())
            .any(always_exits),
        "if_statement" => ["consequence", "alternative"]
            .into_iter()
            .all(|field| node.child_by_field_name(field).is_some_and(always_exits)),
        "else_clause" => first_expression(node).is_some_and(always_exits),
        _ => false,
    }
}

fn literal_arguments(lowerer: &Lowerer<'_>, node: Node<'_>) -> Option<Vec<String>> {
    let args = node.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    let result = args
        .named_children(&mut cursor)
        .filter(|n| !n.is_extra())
        .map(|arg| {
            if arg.kind() != "string" {
                return None;
            }
            let text = lowerer.text(arg);
            let value = text.get(1..text.len().checked_sub(1)?)?;
            (!value.contains('\\')).then(|| value.to_owned())
        })
        .collect();
    result
}

fn descriptor_path(descriptor: &str) -> Option<String> {
    let path = descriptor.strip_prefix('L')?.strip_suffix(';')?;
    (!path.is_empty()).then(|| path.replace('/', "."))
}

fn matches_module_owner(module: &EcmaModule, owner: &str) -> bool {
    let path = module.arkts_module_path();
    let stem = path.rsplit('/').next().unwrap_or(path);
    let owner = if let Some(package) = module.package.as_deref() {
        if package == owner {
            return true;
        }
        let Some(owner) = owner
            .strip_prefix(package)
            .and_then(|suffix| suffix.strip_prefix('.'))
        else {
            return false;
        };
        owner
    } else {
        owner
    };
    stem == owner
        || path
            .bytes()
            .map(|byte| if byte == b'/' { b'.' } else { byte })
            .eq(owner.bytes())
}

// Query the existing per-module function index only for observed descriptors.
// Do not materialize an additional catalog of every ArkTS method.
impl Lowerer<'_> {
    fn ets_method(&self, owner: &str, name: &str, global: bool) -> Option<FnId> {
        let (module_owner, class) = owner.rsplit_once('.')?;
        if global != (class == "ETSGLOBAL") {
            return None;
        }
        let path = if global {
            name.to_owned()
        } else {
            format!("{class}.{name}")
        };
        let mut result = None;
        for (unit, module) in self.facts.modules.iter().enumerate() {
            if module.language != Language::ArkTs || module.is_external {
                continue;
            }
            if !matches_module_owner(module, module_owner) {
                continue;
            }
            for &id in self.path_fns[unit].get(&path).into_iter().flatten() {
                let function = self.program.symbols.function(id);
                let kind = self.facts.function(id)?.kind;
                if !function.is_defined
                    || !(if global {
                        kind == EcmaFunctionKind::Function
                    } else {
                        kind == EcmaFunctionKind::Method
                            && function.is_static_member
                            && !self.getters.contains(&id)
                            && !self.setters.contains(&id)
                    })
                {
                    continue;
                }
                if result.replace(id).is_some() {
                    return None;
                }
            }
        }
        result
    }
}
