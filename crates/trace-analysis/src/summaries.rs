//! Configurable function models (inter-procedural summaries).
//!
//! A model relates the parameters of one function to each other (and to its
//! return value) so data flows through bodyless callees such as libc's
//! `memcpy_s` or project-specific wrappers. Models are matched by function
//! name at every resolved call site. See `docs/MODELS.md` ("Function
//! models") for semantics and the configuration format.

use rustc_hash::{FxHashMap, FxHashSet};
use std::borrow::Cow;
use std::cell::{OnceCell, RefCell};
use std::sync::Arc;
use trace_ir::{
    CallOccurrence, CallReturnBinding, ContainerModel, ContainerModels, FnId, Function, Program,
    TempKind, VarId,
};

/// One parameter relation of a function model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// `pts(param[dst]) ⊇ pts(param[src])` after the call.
    Alias { dst: u32, src: u32 },
    /// Bulk content copy `*dst <- *src` (memcpy family); realized as
    /// [`Effect::Alias`] over-approximation (see docs/MODELS.md).
    MemCopy { dst: u32, src: u32 },
    /// `*param[ptr] = param[value]`.
    ContentStore { ptr: u32, value: u32 },
    /// Register an event object in the epoll summary (see docs/MODELS.md).
    EpollRegister { param: u32 },
    /// Receive registered event objects into this buffer.
    EpollWait { param: u32 },
    /// Return value may be `param[param]` (bodyless callees only).
    ReturnAlias { param: u32 },
    /// Returns a fresh storage location (malloc family; bodyless callees).
    ReturnHeap,
    /// Return value may point at the named field of the object a pointer
    /// parameter points at: `return &param[param]->field`, and, because a
    /// load through the result reads that field, `return param[param]->field`
    /// for a pointer-typed member (accessor/getter functions; bodyless
    /// callees; docs/MODELS.md, "Accessor getters").
    ReturnField { param: u32, field: String },
    /// Terminator: memory reachable via `param[param]` is zeroed by this
    /// call. Introduces no values; kills are not modeled (flow-insensitive).
    Clears { param: u32 },
    /// Return value may be the address of an in-tree function whose name
    /// equals a string constant in `param[name_param]` (`dlsym` family).
    Dlsym { name_param: u32 },
    /// The callee may invoke the callback in `param[param]`, passing it
    /// `args`, in an execution context of kind `context`, or in none when
    /// `context` is `None`: a model that only wraps the callback
    /// keeps the call edge and the argument wiring but starts
    /// nothing. Parameter indexes count explicit arguments, excluding a
    /// member's `this`. Not restricted to a bodyless callee, unlike the
    /// effects above that introduce a value.
    Invoke {
        param: u32,
        args: InvokeArgs,
        context: Option<ContextKind>,
        /// A value of this class the callee passes ahead of `args` to a
        /// callback whose first parameter is declared of it
        /// (`std::jthread`'s `std::stop_token`).
        supplies: Option<String>,
        /// Applies only at a call whose argument the test names passes it
        /// (`std::async`'s launch policy).
        when: Option<ArgType>,
    },
    /// The model names a virtual member a framework calls (`Thread::Run`):
    /// the member and every override of it the tree defines is the entry of
    /// an execution context of kind `context`, which no call site starts.
    Entry { context: ContextKind },
    /// A bodyless framework callee dispatches across IPC to this qualified
    /// member or an in-tree implementation (docs/MODELS.md, "OpenHarmony
    /// IPC bridges"). Call edges only; no parcel or pointer value flow.
    Ipc { target: String },
}

/// Where a callback an [`Effect::Invoke`] model runs executes, as the model
/// states it (`docs/MODELS.md`, "Execution contexts"). An IPC stub handler
/// is an [`ContextKind::IpcHandler`] context without a model; either way,
/// every IPC handler context is self-concurrent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
///
/// Declared in spelling order, so the derived `Ord` orders kinds as
/// [`ContextKind::as_str`] spells them (`execution_contexts.kind`).
pub enum ContextKind {
    /// A request handler on the IPC worker pool, which may run it twice at
    /// once.
    IpcHandler,
    /// A task on a pool of worker threads.
    PoolTask,
    /// A task on a queue that runs its tasks one at a time.
    SerialTask,
    /// A new thread (`pthread_create`, `std::thread`).
    Thread,
    /// The model does not say, or the callback may run on the caller's own
    /// thread.
    Unknown,
}

impl ContextKind {
    const ALL: [Self; 5] = [
        Self::Thread,
        Self::PoolTask,
        Self::SerialTask,
        Self::IpcHandler,
        Self::Unknown,
    ];

    /// The spelling in a `--models` file and in `execution_contexts.kind`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Thread => "thread",
            Self::PoolTask => "pool_task",
            Self::SerialTask => "serial_task",
            Self::IpcHandler => "ipc_handler",
            Self::Unknown => "unknown",
        }
    }

    fn parse(spelling: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == spelling)
    }
}

/// The arguments an [`Effect::Invoke`] callback is called with, as positions
/// among the modelled callee's own parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvokeArgs {
    /// Exactly these, in the callback's parameter order; none for a
    /// zero-argument callback.
    Listed(Vec<u32>),
    /// Every parameter from this position on (`std::thread(f, args...)`).
    Rest(u32),
}

impl InvokeArgs {
    /// The callee parameter passed as the callback's `formal`-th parameter.
    pub fn actual_for(&self, formal: u32) -> Option<u32> {
        match self {
            Self::Listed(args) => args.get(formal as usize).copied(),
            Self::Rest(from) => from.checked_add(formal),
        }
    }

    /// Whether these pass callee parameter `param` on.
    fn forwards(&self, param: u32) -> bool {
        match self {
            Self::Listed(args) => args.contains(&param),
            Self::Rest(from) => *from <= param,
        }
    }

    /// Whether any argument is forwarded at all.
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Listed(args) if args.is_empty())
    }
}

/// A test on the argument a call passes at `param` (`docs/MODELS.md`,
/// "Function models"): whether it is (`is`) or is not a value of the class
/// or enumeration `class`, as its recorded value's declared type says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgType {
    pub param: u32,
    pub class: String,
    pub is: bool,
}

/// The type [`is_value_of`] tests a value against for the class or
/// enumeration named `class`; built once per test rather than per value.
pub(crate) fn class_type(class: &str) -> trace_ir::TypeDesc {
    trace_ir::TypeDesc::Struct {
        name: class.to_string(),
        fields: Vec::new(),
    }
}

/// Whether a value declared of type `desc` is a value of the class or
/// enumeration `named` ([`class_type`]): `Some(true)` when its type is that
/// class, however qualified (`std::launch`, or `launch` under a `using`),
/// `Some(false)` when it cannot be, and `None` when lowering could not tell
/// (an unresolved type, read as `int`, or a guessed class), which the
/// analysis reads both ways.
pub(crate) fn is_value_of(
    types: &trace_ir::TypeTable,
    desc: &trace_ir::TypeDesc,
    named: &trace_ir::TypeDesc,
) -> Option<bool> {
    if !trace_ir::may_name_same_type_in(types, desc, named) {
        Some(false)
    } else if desc.is_class_like() && trace_ir::may_name_same_type(desc, named) {
        Some(true)
    } else {
        None
    }
}

/// The effects of a model that only runs one callback, in a `context`: one
/// unconditional [`Effect::Invoke`] that supplies no argument of its own.
fn starts(param: u32, args: InvokeArgs, context: ContextKind) -> Vec<Effect> {
    invokes(param, args, Some(context))
}

/// The effects of a model that only wraps one callback: the same
/// [`Effect::Invoke`], which starts no execution context
/// (`docs/MODELS.md`, "Callable wrappers").
fn wraps(param: u32, args: InvokeArgs) -> Vec<Effect> {
    invokes(param, args, None)
}

fn invokes(param: u32, args: InvokeArgs, context: Option<ContextKind>) -> Vec<Effect> {
    vec![Effect::Invoke {
        param,
        args,
        context,
        supplies: None,
        when: None,
    }]
}

/// Whether the class a function is recorded under, `recorded`, may be the
/// class `model` names (`docs/MODELS.md`, "Model matching"). A class the
/// tree declares is the class its name says. One it never
/// declares is named as written, or, spelled bare, in the innermost namespace
/// it is written in (`undeclared_class_guess` in lowering); C++ lookup from
/// there finds a class of an enclosing namespace too. So `recorded` may be
/// `model` when, past the trailing segments they share (the class name at
/// least), `recorded` keeps no namespace or one nested in `model`'s:
/// `AppExecFwk::EventHandler` and `OHOS::Camera::ThreadPool` may be
/// `OHOS::AppExecFwk::EventHandler` and `OHOS::ThreadPool`;
/// `OHOS::HiviewDFX::EventHandler` is not the former.
pub(crate) fn class_may_be(model: &str, recorded: &str, declared: bool) -> bool {
    let model = model.trim_start_matches("::");
    let recorded = recorded.trim_start_matches("::");
    if model == recorded {
        return true;
    }
    if declared {
        return false;
    }
    let shared = model
        .rsplit("::")
        .zip(recorded.rsplit("::"))
        .take_while(|(m, r)| m == r)
        .count();
    if shared == 0 {
        return false;
    }
    let model_scope = model.split("::").count() - shared;
    let recorded_scope = recorded.split("::").count() - shared;
    recorded_scope == 0
        || (recorded_scope >= model_scope
            && model
                .split("::")
                .zip(recorded.split("::"))
                .take(model_scope)
                .all(|(m, r)| m == r))
}

/// A per-function summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FnModel {
    pub name: String,
    pub effects: Vec<Effect>,
}

impl FnModel {
    fn new(name: &str, effects: Vec<Effect>) -> Self {
        Self {
            name: name.to_string(),
            effects,
        }
    }
}

/// Model set: built-in defaults plus user configuration, keyed by name and
/// matched to functions through [`ModelLookup`]. Later registrations override
/// earlier ones of the same name.
#[derive(Debug, Default, Clone)]
pub struct FnModelSet {
    by_name: FxHashMap<String, FnModel>,
    /// Built-in models for C APIs that can share a name with C++ overloads.
    c_api_models: FxHashSet<String>,
    /// Class → the model registered for its constructor (`C` → `C::C`).
    constructors: FxHashMap<String, String>,
    /// Member name → the qualified models of that name (`PostTask` →
    /// `OHOS::AppExecFwk::EventHandler::PostTask`), sorted, for matching a
    /// member of a class that may be or derive from the model's.
    members: FxHashMap<String, Vec<String>>,
    noise_macros: Vec<String>,
    containers: Arc<ContainerModels>,
}

impl FnModelSet {
    /// Built-in libc / secure-libc defaults.
    pub fn builtin() -> Self {
        let mut set = Self {
            containers: Arc::clone(ContainerModels::builtin()),
            ..Self::default()
        };
        let mut reg = |name: &str, effects: Vec<Effect>| set.register(FnModel::new(name, effects));
        // Task, thread and timer primitives (`docs/MODELS.md`, "Built-in
        // models"): each runs one callback, in the context it states.
        use ContextKind::{PoolTask, SerialTask, Thread};
        // The callback alone.
        for (name, param, context) in [
            ("ffrt::submit", 0, PoolTask),
            ("ffrt::submit_h", 0, PoolTask),
            ("ffrt::queue::submit", 0, SerialTask),
            ("ffrt::queue::submit_h", 0, SerialTask),
            ("ffrt_submit_base", 0, PoolTask),
            ("ffrt_submit_h_base", 0, PoolTask),
            ("ffrt_queue_submit", 1, SerialTask),
            ("ffrt_queue_submit_h", 1, SerialTask),
            ("OHOS::ThreadPool::AddTask", 0, PoolTask),
            ("OHOS::Utils::Timer::Register", 0, SerialTask),
        ] {
            reg(name, starts(param, InvokeArgs::Listed(Vec::new()), context));
        }
        // The callback and the one argument it is called with.
        for (name, param, arg, context) in [
            ("HdfWorkInit", 1, 2, SerialTask),
            ("HdfDelayedWorkInit", 1, 2, SerialTask),
            ("OsalTimerCreate", 2, 3, Thread),
            ("pthread_create", 2, 3, Thread),
        ] {
            reg(name, starts(param, InvokeArgs::Listed(vec![arg]), context));
        }
        // A callable and everything after it; `std::jthread` hands a
        // callable that takes a stop token its own first.
        reg(
            "std::thread::thread",
            starts(0, InvokeArgs::Rest(1), Thread),
        );
        reg(
            "std::jthread::jthread",
            vec![Effect::Invoke {
                param: 0,
                args: InvokeArgs::Rest(1),
                context: Some(Thread),
                supplies: Some("std::stop_token".into()),
                when: None,
            }],
        );
        // An event handler's `PostTask` family: the callback first, then a
        // name, delay or priority.
        for method in [
            "PostTask",
            "PostImmediateTask",
            "PostHighPriorityTask",
            "PostIdleTask",
            "PostSyncTask",
            "PostTimingTask",
            "PostTaskAtFront",
        ] {
            reg(
                &format!("OHOS::AppExecFwk::EventHandler::{method}"),
                starts(0, InvokeArgs::Listed(Vec::new()), SerialTask),
            );
        }
        // AAFwk's task handler: every `SubmitTask`/`SubmitTaskJust` overload
        // takes the callback first, then a name, delay, QoS or attribute. The
        // handler forwards the task to its ffrt queue (`SubmitTaskInner` calls
        // `ffrt::submit_h` or `ffrt::queue::submit_h`, whose models state the
        // context), so this wrapper only keeps the callback reachable from the
        // submission site as the `PostTask` family does, without adding a
        // second context beside the queue's own.
        for method in ["SubmitTask", "SubmitTaskJust"] {
            reg(
                &format!("OHOS::AAFwk::TaskHandlerWrap::{method}"),
                wraps(0, InvokeArgs::Listed(Vec::new())),
            );
        }
        // The callable first, or after a launch policy.
        reg(
            "std::async",
            [(0, 1, false), (1, 2, true)]
                .into_iter()
                .map(|(param, rest, policy)| Effect::Invoke {
                    param,
                    args: InvokeArgs::Rest(rest),
                    context: Some(Thread),
                    supplies: None,
                    when: Some(ArgType {
                        param: 0,
                        class: "std::launch".into(),
                        is: policy,
                    }),
                })
                .collect(),
        );
        // Retain the legacy reachability edge for a packaged task's
        // unbound callable. Bind expressions produce separate callable values.
        reg(
            "std::packaged_task::packaged_task",
            wraps(0, InvokeArgs::Rest(1)),
        );
        // Virtual members a framework runs on its own thread, queue or pool.
        for (name, context) in [
            ("OHOS::Thread::Run", Thread),
            ("OHOS::AppExecFwk::EventHandler::ProcessEvent", SerialTask),
            (
                "OHOS::IRemoteObject::DeathRecipient::OnRemoteDied",
                ContextKind::IpcHandler,
            ),
        ] {
            reg(name, vec![Effect::Entry { context }]);
        }
        for n in ["zalloc", "kmalloc", "OsalMemAlloc", "OsalMemCalloc"] {
            reg(n, vec![Effect::ReturnHeap]);
        }
        for n in ["dlsym", "dlvsym", "GetProcAddress"] {
            reg(n, vec![Effect::Dlsym { name_param: 1 }]);
        }
        let mut reg = |name: &str, effects| {
            set.register(FnModel::new(name, effects));
            set.c_api_models.insert(name.to_owned());
        };
        for name in ["malloc", "calloc"] {
            reg(name, vec![Effect::ReturnHeap]);
        }
        reg(
            "realloc",
            vec![Effect::ReturnAlias { param: 0 }, Effect::ReturnHeap],
        );
        for n in ["memcpy", "memmove", "strcpy", "strncpy"] {
            reg(n, vec![Effect::MemCopy { dst: 0, src: 1 }]);
        }
        // Secure variants carry an extra destMax argument in slot 1.
        for n in [
            "memcpy_s",
            "memmove_s",
            "strcpy_s",
            "strncpy_s",
            "strcat_s",
            "strncat_s",
        ] {
            reg(n, vec![Effect::MemCopy { dst: 0, src: 2 }]);
        }
        for n in ["memset", "memset_s"] {
            reg(n, vec![Effect::Clears { param: 0 }]);
        }
        for (name, effect) in [
            ("epoll_ctl", Effect::EpollRegister { param: 3 }),
            ("epoll_wait", Effect::EpollWait { param: 1 }),
            ("epoll_pwait", Effect::EpollWait { param: 1 }),
            ("epoll_pwait2", Effect::EpollWait { param: 1 }),
        ] {
            reg(name, vec![effect]);
        }
        set
    }

    /// The model named for the function or call named `name`
    /// (`docs/MODELS.md`, "Model matching", rules 1-3): the exact name;
    /// else the constructor's model for a class name, which is how a
    /// temporary is recorded when the unit never saw the class
    /// (`std::thread(f, x)`); else the last `::` segment, so `::dlsym` /
    /// `ns::dlsym` share the POSIX model. Authoritative for every effect of
    /// the function: an empty one disables. The analysis matches through
    /// [`ModelLookup`], which applies these rules to `dlsym`, `invoke` and
    /// `entry` and `ipc` effects only and falls back to the class rule.
    pub fn get_for_callee(&self, name: &str) -> Option<&FnModel> {
        if let Some(m) = self.by_name.get(name) {
            return Some(m);
        }
        if let Some(m) = self
            .constructors
            .get(name)
            .and_then(|c| self.by_name.get(c))
        {
            return Some(m);
        }
        name.rsplit("::")
            .next()
            .filter(|s| !s.is_empty() && *s != name)
            .and_then(|s| self.by_name.get(s))
    }

    /// The model rules 1-3 name for the function or call named `name`, for
    /// effects of `group` (`docs/MODELS.md`, "Model matching"). Argument
    /// and return effects take only the exact name, written or after a
    /// leading `::` or `std::`, which name the same C library function; the
    /// other groups take [`Self::get_for_callee`]'s rules.
    fn named(&self, name: &str, group: EffectGroup) -> Option<&FnModel> {
        match group {
            EffectGroup::Args | EffectGroup::Return => {
                let global = trace_ir::strip_leading_scope(name);
                let unstd = global.strip_prefix("std::").unwrap_or(global);
                [name, global, unstd]
                    .into_iter()
                    .find_map(|n| self.by_name.get(n))
            }
            EffectGroup::Dlsym | EffectGroup::Invoke | EffectGroup::Entry | EffectGroup::Ipc => {
                self.get_for_callee(name)
            }
        }
    }

    /// The matcher one analysis of `program` looks every model up through
    /// (`docs/MODELS.md`, "Model matching").
    pub fn lookup<'m>(&'m self, program: &'m Program) -> ModelLookup<'m> {
        ModelLookup {
            models: self,
            program,
            member_models: RefCell::default(),
            argument_models: RefCell::default(),
            allocation_targets: OnceCell::new(),
        }
    }

    pub fn register(&mut self, model: FnModel) {
        self.c_api_models.remove(&model.name);
        if let Some((class, last)) = model.name.rsplit_once("::") {
            if class.rsplit("::").next() == Some(last) {
                self.constructors
                    .insert(class.to_string(), model.name.clone());
            }
            let members = self.members.entry(last.to_string()).or_default();
            if let Err(at) = members.binary_search(&model.name) {
                members.insert(at, model.name.clone());
            }
        }
        self.by_name.insert(model.name.clone(), model);
    }

    #[allow(
        dead_code,
        reason = "public model lookup used by integration tests and embedders"
    )]
    pub fn get(&self, name: &str) -> Option<&FnModel> {
        self.by_name.get(name)
    }

    pub fn len(&self) -> usize {
        self.by_name.len()
    }

    #[allow(
        dead_code,
        reason = "public model-set size API used by tests and embedders"
    )]
    pub fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &FnModel> {
        self.by_name.values()
    }

    pub fn noise_macros(&self) -> &[String] {
        &self.noise_macros
    }

    pub fn container_models(&self) -> &Arc<ContainerModels> {
        &self.containers
    }

    pub fn add_noise_macro(&mut self, name: impl Into<String>) {
        let name = name.into();
        if !self.noise_macros.contains(&name) {
            self.noise_macros.push(name);
        }
    }

    /// Parse a TOML configuration string (the contents of one `--models`
    /// file). Entries override same-name models already in `self`.
    pub fn merge_toml_str(&mut self, s: &str) -> Result<(), String> {
        let cfg: ModelsConfig = toml::from_str(s).map_err(|e| e.to_string())?;
        if let Some(version) = cfg.version {
            if version != 1 {
                return Err(format!(
                    "unsupported models config version {version}; expected 1"
                ));
            }
        }
        for container in cfg.container {
            Arc::make_mut(&mut self.containers).register(container)?;
        }
        for raw in cfg.model {
            let effects = raw
                .effects
                .iter()
                .map(effect_from_toml)
                .collect::<Result<Vec<_>, _>>()?;
            if !raw.name.contains("::") && effects.iter().any(|e| matches!(e, Effect::Entry { .. }))
            {
                return Err(format!(
                    "model {:?}: an `entry` names a member, `Class::method`",
                    raw.name
                ));
            }
            // An explicitly empty model is allowed: it overrides (and thus
            // disables) a same-name built-in.
            self.register(FnModel {
                name: raw.name,
                effects,
            });
        }
        if let Some(noise) = cfg.noise {
            for m in noise.macros {
                self.add_noise_macro(m);
            }
        }
        Ok(())
    }

    /// Parse a TOML configuration into a fresh set on top of the built-ins.
    #[allow(
        dead_code,
        reason = "public TOML model configuration API used by integration tests and embedders"
    )]
    pub fn from_toml_str(s: &str) -> Result<Self, String> {
        let mut set = Self::builtin();
        set.merge_toml_str(s)?;
        Ok(set)
    }
}

/// Which part of the analysis applies an effect. A member model another
/// class's member takes is chosen per group (`docs/MODELS.md`, "Model
/// matching"): the first matching model with an effect of the group, so a
/// nearer model that has none does not hide a farther one that has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectGroup {
    /// Argument effects, including epoll registration/receipt: at each resolved call.
    Args,
    /// `return_alias`, `return_heap`, `return_field`: into a bodyless callee's
    /// call result.
    Return,
    /// `dlsym`.
    Dlsym,
    /// `invoke`: a callback the callee runs.
    Invoke,
    /// `entry`: a member a framework calls.
    Entry,
    /// `ipc`: a bodyless framework call crosses an opaque IPC boundary.
    Ipc,
}

impl Effect {
    /// The part of the analysis that applies this effect.
    fn group(&self) -> EffectGroup {
        match self {
            Self::Alias { .. }
            | Self::MemCopy { .. }
            | Self::ContentStore { .. }
            | Self::EpollRegister { .. }
            | Self::EpollWait { .. }
            | Self::Clears { .. } => EffectGroup::Args,
            Self::ReturnAlias { .. } | Self::ReturnHeap | Self::ReturnField { .. } => {
                EffectGroup::Return
            }
            Self::Dlsym { .. } => EffectGroup::Dlsym,
            Self::Invoke { .. } => EffectGroup::Invoke,
            Self::Entry { .. } => EffectGroup::Entry,
            Self::Ipc { .. } => EffectGroup::Ipc,
        }
    }
}

impl FnModel {
    /// Whether any effect of this model is of `group`.
    fn has(&self, group: EffectGroup) -> bool {
        self.effects.iter().any(|e| e.group() == group)
    }
}

#[derive(Debug, Default)]
pub(crate) struct AllocationTargets {
    sites: FxHashMap<(FnId, VarId, Option<CallOccurrence>), Vec<FnId>>,
}

impl AllocationTargets {
    pub(crate) fn candidates(
        &self,
        program: &Program,
        name: &str,
        caller: Option<FnId>,
        dst: VarId,
        binding: Option<&CallReturnBinding>,
    ) -> Cow<'_, [FnId]> {
        let occurrence = match binding {
            Some(CallReturnBinding::InitializerDeclarations(calls)) => {
                let mut candidates = Vec::new();
                let calls = calls.iter().map(|call| (call.callee, call.args.as_slice()));
                for (callee, _) in
                    program
                        .symbols
                        .initializer_call_targets(dst, calls, &program.types)
                {
                    if !candidates.contains(&callee) {
                        candidates.push(callee);
                    }
                }
                return Cow::Owned(candidates);
            }
            Some(CallReturnBinding::Occurrence(occurrence)) => Some(*occurrence),
            None => None,
        };
        // Ordinary lookup can name a different namespace than the target
        // selected by ADL. Its leaf identifies the allocation candidate index.
        let name = if trace_ir::is_allocator_name(name) {
            if let Some(selected) =
                caller.and_then(|caller| self.sites.get(&(caller, dst, occurrence)))
            {
                return Cow::Borrowed(selected);
            }
            name.trim_start_matches("::")
        } else {
            name
        };
        Cow::Owned(program.symbols.call_return_candidates(caller, dst, name))
    }
}

/// The one matcher every model lookup of an analysis goes through
/// (`docs/MODELS.md`, "Model matching"): the model named for the function
/// (`FnModelSet::named`), else the member models of a class the
/// function's class may be or derive from, chosen per [`EffectGroup`]. The class rule's candidates for a name are
/// computed once and kept, so the passes that look the same function up
/// (call sites, callbacks, framework entries) walk its class hierarchy once.
pub struct ModelLookup<'m> {
    models: &'m FnModelSet,
    program: &'m Program,
    /// Function name → the member models the class rule admits for it,
    /// nearest class first, then by model name.
    member_models: RefCell<FxHashMap<String, Vec<&'m FnModel>>>,
    /// Per-callee argument-model lookup; every call edge consults this, and
    /// most functions have no model.
    argument_models: RefCell<FxHashMap<FnId, Option<&'m FnModel>>>,
    /// Lowering's selected targets for allocations with a recorded call site.
    allocation_targets: OnceCell<Arc<AllocationTargets>>,
}

impl<'m> ModelLookup<'m> {
    pub(crate) fn has_return_fields(&self) -> bool {
        self.models.iter().any(|model| {
            model
                .effects
                .iter()
                .any(|effect| matches!(effect, Effect::ReturnField { .. }))
        })
    }

    /// The model that gives the function named `name` its effects of
    /// `group`, if any.
    pub fn model(&self, name: &str, group: EffectGroup) -> Option<&'m FnModel> {
        self.find(name, group, |model| model.has(group).then_some(()))
            .map(|(model, ())| model)
    }

    pub(crate) fn argument_model(&self, callee: &Function) -> Option<&'m FnModel> {
        if let Some(&hit) = self.argument_models.borrow().get(&callee.id) {
            return hit;
        }
        let model = self.model(&callee.name, EffectGroup::Args).filter(|model| {
            !self.models.c_api_models.contains(&model.name) || Self::can_name_c_api(callee)
        });
        self.argument_models.borrow_mut().insert(callee.id, model);
        model
    }

    pub(crate) fn allocation_targets(&self) -> &Arc<AllocationTargets> {
        self.allocation_targets
            .get_or_init(|| Arc::new(self.collect_allocation_targets()))
    }

    pub(crate) fn return_model(
        &self,
        name: &str,
        candidates: &[FnId],
        selected: bool,
    ) -> Option<(&'m FnModel, Option<&'m [VarId]>)> {
        let Some(model) = self.model(name, EffectGroup::Return) else {
            // Ordinary lookup can name a different namespace from the
            // allocator that won ADL. Resolve the model and formal parameters
            // together from the ranked target.
            if !selected || !trace_ir::is_allocator_name(name) {
                return None;
            }
            return candidates.iter().find_map(|&id| {
                let callee = self.program.symbols.function(id);
                if !trace_ir::is_allocator_name(&callee.name) {
                    return None;
                }
                let model = self.model(&callee.name, EffectGroup::Return)?;
                (!self.models.c_api_models.contains(&model.name) || Self::can_name_c_api(callee))
                    .then_some((
                        model,
                        (!callee.params.is_empty()).then_some(callee.params.as_slice()),
                    ))
            });
        };
        let guarded = self.models.c_api_models.contains(&model.name);
        let mut eligible = candidates
            .iter()
            .map(|&id| self.program.symbols.function(id))
            .filter(|callee| !guarded || Self::can_name_c_api(callee))
            .peekable();
        if !candidates.is_empty() && eligible.peek().is_none() {
            return None;
        }
        let params = eligible
            .find(|callee| !callee.params.is_empty())
            .map(|callee| callee.params.as_slice());
        Some((model, params))
    }

    fn collect_allocation_targets(&self) -> AllocationTargets {
        let mut targets = AllocationTargets::default();
        for site in &self.program.symbols.call_sites {
            let Some(dst) = site
                .return_dst
                .filter(|_| !site.unevaluated && site.callee_var.is_none())
            else {
                continue;
            };
            let spelling = site.callee_name.as_str();
            // Additional ranked overloads of the same call site append
            // their numeric ID to the spelling.
            let name = spelling
                .rsplit_once("::")
                .filter(|(_, suffix)| suffix.parse::<u32>().is_ok())
                .map_or(spelling, |(name, _)| name);
            // ADL can select a namespace's own overload even when the
            // return fact names the global allocator from ordinary lookup.
            if !trace_ir::is_allocator_name(name) {
                continue;
            }
            let occurrence = (self.program.symbols.variable(dst).temp
                != Some(TempKind::ReturnedCall))
            .then(|| site.occurrence());
            targets
                .sites
                .entry((site.caller, dst, occurrence))
                .or_default()
                .extend(self.program.callees_of(site));
        }
        targets
    }

    fn can_name_c_api(callee: &Function) -> bool {
        // Calls without a declaration may still name a C API outside the
        // index. A declared C++ overload has its own linker symbol.
        !callee.is_cpp || callee.c_linkage || callee.explicit_arity.is_none()
    }

    /// The `entry` model the function named `name` is the member of or an
    /// override of, with the context it states (`docs/MODELS.md`,
    /// "Execution contexts").
    pub fn entry(&self, name: &str) -> Option<(&'m FnModel, ContextKind)> {
        self.find(name, EffectGroup::Entry, |model| {
            model.effects.iter().find_map(|effect| match effect {
                Effect::Entry { context } => Some(*context),
                _ => None,
            })
        })
    }

    /// The first model for the function named `name`, in matching order
    /// for effects of `group`, that `pick` accepts, with what `pick` took
    /// from it.
    fn find<T>(
        &self,
        name: &str,
        group: EffectGroup,
        pick: impl Fn(&'m FnModel) -> Option<T>,
    ) -> Option<(&'m FnModel, T)> {
        let accept = |model: &'m FnModel| pick(model).map(|t| (model, t));
        if let Some(model) = self.models.named(name, group) {
            return accept(model);
        }
        let (class, member) = trace_ir::last_scope_split(name)?;
        let candidates = self.models.members.get(member)?;
        if let Some(matched) = self.member_models.borrow().get(name) {
            return matched.iter().copied().find_map(accept);
        }
        // `ancestor_closure` is breadth-first, so a model's first match is
        // its nearest one.
        let mut ranked: Vec<(usize, &'m str)> = Vec::new();
        let mut seen: FxHashSet<&str> = FxHashSet::default();
        for (class, d) in self.program.ancestor_closure(class) {
            let declared = self.program.types.is_struct_declared(class);
            for model_name in candidates {
                let (model_class, _) = model_name
                    .rsplit_once("::")
                    .expect("a member model is qualified");
                if class_may_be(model_class, class, declared) && seen.insert(model_name) {
                    ranked.push((d, model_name));
                }
            }
        }
        // Nearest class first, then model name: not the order the bases of
        // a class are declared in.
        ranked.sort_unstable();
        let matched: Vec<&'m FnModel> = ranked
            .into_iter()
            .map(|(_, model_name)| &self.models.by_name[model_name])
            .collect();
        let found = matched.iter().copied().find_map(accept);
        self.member_models
            .borrow_mut()
            .insert(name.to_string(), matched);
        found
    }
}

#[derive(serde::Deserialize)]
struct ModelsConfig {
    #[serde(default)]
    version: Option<u64>,
    #[serde(rename = "model", default)]
    model: Vec<RawModel>,
    #[serde(default)]
    container: Vec<ContainerModel>,
    #[serde(default)]
    noise: Option<RawNoise>,
}

#[derive(serde::Deserialize)]
struct RawNoise {
    #[serde(default)]
    macros: Vec<String>,
}

#[derive(serde::Deserialize)]
struct RawModel {
    name: String,
    #[serde(default)]
    effects: Vec<RawEffect>,
}

#[derive(serde::Deserialize)]
struct RawEffect {
    kind: String,
    target: Option<String>,
    dst: Option<u32>,
    src: Option<u32>,
    ptr: Option<u32>,
    value: Option<u32>,
    param: Option<u32>,
    field: Option<String>,
    args: Option<Vec<u32>>,
    rest: Option<u32>,
    context: Option<String>,
    supplies: Option<String>,
    if_arg: Option<RawArgType>,
    unless_arg: Option<RawArgType>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawArgType {
    param: u32,
    #[serde(rename = "type")]
    class: String,
}

fn effect_from_toml(raw: &RawEffect) -> Result<Effect, String> {
    let need = |v: Option<u32>, field: &str, kind: &str| -> Result<u32, String> {
        v.ok_or_else(|| format!("effect kind {kind:?} requires `{field}`"))
    };
    if raw.kind != "ipc" && raw.target.is_some() {
        return Err(format!("effect kind {:?} takes no `target`", raw.kind));
    }
    if raw.kind != "return_field" && raw.field.is_some() {
        return Err(format!("effect kind {:?} takes no `field`", raw.kind));
    }
    if raw.kind != "invoke"
        && (raw.args.is_some()
            || raw.rest.is_some()
            || raw.supplies.is_some()
            || raw.if_arg.is_some()
            || raw.unless_arg.is_some())
    {
        return Err(format!(
            "effect kind {:?} takes no `args`, `rest`, `supplies`, `if_arg` or `unless_arg`",
            raw.kind
        ));
    }
    if !matches!(raw.kind.as_str(), "invoke" | "entry") && raw.context.is_some() {
        return Err(format!("effect kind {:?} takes no `context`", raw.kind));
    }
    // `none` is the one spelling that is no kind: the callback is wrapped,
    // not started ([`Effect::Invoke`]), so only an `invoke` may say it.
    let context = |wrapping_allowed: bool| match raw.context.as_deref() {
        None => Ok(Some(ContextKind::Unknown)),
        Some("none") if wrapping_allowed => Ok(None),
        Some(spelling) => ContextKind::parse(spelling).map(Some).ok_or_else(|| {
            let expected: Vec<&str> = ContextKind::ALL
                .iter()
                .map(|k| k.as_str())
                .chain(wrapping_allowed.then_some("none"))
                .collect();
            format!(
                "unknown context {spelling:?} (expected {})",
                expected.join(", ")
            )
        }),
    };
    match raw.kind.as_str() {
        "ipc" => {
            if [raw.dst, raw.src, raw.ptr, raw.value, raw.param]
                .iter()
                .any(Option::is_some)
            {
                return Err(
                    "effect kind \"ipc\" takes only `target`: it names no parameter".into(),
                );
            }
            let target = raw
                .target
                .as_deref()
                .unwrap_or("")
                .trim()
                .trim_start_matches("::");
            if !target
                .rsplit_once("::")
                .is_some_and(|(class, method)| !class.is_empty() && !method.is_empty())
                || target.chars().any(char::is_whitespace)
                || target.contains(['<', '>', '*', '&', '~', '(', ')'])
                || target.split("::").any(|part| {
                    let mut chars = part.chars();
                    part == "operator"
                        || !chars.next().is_some_and(|c| c == '_' || c.is_alphabetic())
                        || chars.any(|c| c != '_' && !c.is_alphanumeric())
                })
            {
                return Err(
                    "effect kind \"ipc\" requires `target` naming a member, `Class::method`".into(),
                );
            }
            Ok(Effect::Ipc {
                target: target.into(),
            })
        }
        "alias" => Ok(Effect::Alias {
            dst: need(raw.dst, "dst", "alias")?,
            src: need(raw.src, "src", "alias")?,
        }),
        "mem_copy" => Ok(Effect::MemCopy {
            dst: need(raw.dst, "dst", "mem_copy")?,
            src: need(raw.src, "src", "mem_copy")?,
        }),
        "content_store" => Ok(Effect::ContentStore {
            ptr: need(raw.ptr, "ptr", "content_store")?,
            value: need(raw.value, "value", "content_store")?,
        }),
        "epoll_register" => Ok(Effect::EpollRegister {
            param: need(raw.param, "param", "epoll_register")?,
        }),
        "epoll_wait" => Ok(Effect::EpollWait {
            param: need(raw.param, "param", "epoll_wait")?,
        }),
        "return_alias" => Ok(Effect::ReturnAlias {
            param: need(raw.param, "param", "return_alias")?,
        }),
        "return_heap" => Ok(Effect::ReturnHeap),
        "return_field" => {
            if [raw.dst, raw.src, raw.ptr, raw.value]
                .iter()
                .any(Option::is_some)
            {
                return Err(
                    "effect kind \"return_field\" takes only `param` and `field`: \
                     it names the object and its member"
                        .into(),
                );
            }
            let field = raw
                .field
                .as_deref()
                .map(str::trim)
                .filter(|field| {
                    let mut chars = field.chars();
                    chars.next().is_some_and(|c| c == '_' || c.is_alphabetic())
                        && chars.all(|c| c == '_' || c.is_alphanumeric())
                })
                .ok_or_else(|| {
                    "effect kind \"return_field\" requires `field`, a member name".to_string()
                })?;
            Ok(Effect::ReturnField {
                param: need(raw.param, "param", "return_field")?,
                field: field.into(),
            })
        }
        "invoke" => {
            let param = need(raw.param, "param", "invoke")?;
            let args = match (&raw.args, raw.rest) {
                (Some(_), Some(_)) => {
                    return Err("effect kind \"invoke\" takes `args` or `rest`, not both".into())
                }
                (_, Some(from)) => InvokeArgs::Rest(from),
                (args, None) => InvokeArgs::Listed(args.clone().unwrap_or_default()),
            };
            if args.forwards(param) {
                return Err(format!(
                    "effect kind \"invoke\" passes the callback (param {param}) to itself"
                ));
            }
            let class = |spelling: &str, field: &str| {
                let class = spelling.trim().trim_start_matches("::");
                if class.is_empty() || class.contains(['<', '>', '*', '&', ' ']) {
                    Err(format!(
                        "effect kind \"invoke\": `{field}` names a class or enumeration, \
                         not {spelling:?}"
                    ))
                } else {
                    Ok(class.to_string())
                }
            };
            let supplies = raw
                .supplies
                .as_deref()
                .map(|s| class(s, "supplies"))
                .transpose()?;
            let when = match (&raw.if_arg, &raw.unless_arg) {
                (Some(_), Some(_)) => {
                    return Err(
                        "effect kind \"invoke\" takes `if_arg` or `unless_arg`, not both".into(),
                    )
                }
                (Some(test), None) | (None, Some(test)) => Some(ArgType {
                    param: test.param,
                    class: class(&test.class, "type")?,
                    is: raw.if_arg.is_some(),
                }),
                (None, None) => None,
            };
            Ok(Effect::Invoke {
                param,
                args,
                context: context(true)?,
                supplies,
                when,
            })
        }
        "entry" => {
            let operands = [raw.dst, raw.src, raw.ptr, raw.value, raw.param];
            if operands.iter().any(Option::is_some) {
                return Err(
                    "effect kind \"entry\" takes only `context`: it names no parameter".into(),
                );
            }
            Ok(Effect::Entry {
                // `none` is refused for an entry above, so this is a kind
                // or the `unknown` default.
                context: context(false)?.unwrap_or(ContextKind::Unknown),
            })
        }
        "clears" => Ok(Effect::Clears {
            param: need(raw.param, "param", "clears")?,
        }),
        "dlsym" => Ok(Effect::Dlsym {
            name_param: need(raw.param, "param", "dlsym")?,
        }),
        other => Err(format!(
            "unknown effect kind {other:?} (expected alias, mem_copy, content_store, \
             epoll_register, epoll_wait, return_alias, return_heap, return_field, clears, \
             dlsym, invoke, entry, ipc)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_models_require_a_qualified_target_without_value_operands() {
        for effect in [
            "{ kind = 'ipc' }",
            "{ kind = 'ipc', target = 'OpenFile' }",
            "{ kind = 'ipc', target = 'Stub::' }",
            "{ kind = 'ipc', target = \"Stub::\\tOpenFile\" }",
            "{ kind = 'ipc', target = \"Stub::\\nOpenFile\" }",
            "{ kind = 'ipc', target = 'A::~A' }",
            "{ kind = 'ipc', target = 'A::operator()' }",
            "{ kind = 'ipc', target = 'Stub::OpenFile', param = 0 }",
            "{ kind = 'ipc', target = 'Stub::OpenFile', args = [] }",
            "{ kind = 'ipc', target = 'Stub::OpenFile', context = 'thread' }",
            "{ kind = 'return_heap', target = 'Stub::OpenFile' }",
        ] {
            let config = format!("[[model]]\nname = 'send'\neffects = [{effect}]");
            assert!(FnModelSet::from_toml_str(&config).is_err(), "{config}");
        }
        let models = FnModelSet::from_toml_str(
            "[[model]]\nname = 'send'\neffects = [{ kind = 'ipc', target = '::Stub::OpenFile' }]",
        )
        .unwrap();
        assert_eq!(
            models.get("send").unwrap().effects,
            vec![Effect::Ipc {
                target: "Stub::OpenFile".into()
            }]
        );
    }

    #[test]
    fn epoll_models_are_configurable() {
        let mut models = FnModelSet::builtin();
        assert_eq!(
            models.get("epoll_ctl").unwrap().effects,
            vec![Effect::EpollRegister { param: 3 }]
        );
        for name in ["epoll_wait", "epoll_pwait", "epoll_pwait2"] {
            assert_eq!(
                models.get(name).unwrap().effects,
                vec![Effect::EpollWait { param: 1 }]
            );
        }
        models
            .merge_toml_str(
                r#"
version = 1
[[model]]
name = "register_wrapper"
effects = [{kind = "epoll_register", param = 0}]
[[model]]
name = "wait_wrapper"
effects = [{kind = "epoll_wait", param = 2}]
[[model]]
name = "epoll_ctl"
effects = []
"#,
            )
            .unwrap();
        assert!(models.get("epoll_ctl").unwrap().effects.is_empty());
        assert_eq!(
            models.get("register_wrapper").unwrap().effects,
            vec![Effect::EpollRegister { param: 0 }]
        );
        assert_eq!(
            models.get("wait_wrapper").unwrap().effects,
            vec![Effect::EpollWait { param: 2 }]
        );
        for kind in ["epoll_register", "epoll_wait"] {
            let config = format!(
                "version = 1\n[[model]]\nname = \"bad\"\neffects = [{{kind = \"{kind}\"}}]\n"
            );
            assert!(models
                .merge_toml_str(&config)
                .unwrap_err()
                .contains("requires `param`"));
        }
    }

    #[test]
    fn builtin_covers_secure_variants_with_shifted_src() {
        let m = FnModelSet::builtin();
        assert_eq!(
            m.get("memcpy").unwrap().effects,
            vec![Effect::MemCopy { dst: 0, src: 1 }]
        );
        assert_eq!(
            m.get("memcpy_s").unwrap().effects,
            vec![Effect::MemCopy { dst: 0, src: 2 }]
        );
        assert_eq!(
            m.get("memset_s").unwrap().effects,
            vec![Effect::Clears { param: 0 }]
        );
        assert!(m.get("realloc").is_some());
        assert_eq!(
            m.get("dlsym").unwrap().effects,
            vec![Effect::Dlsym { name_param: 1 }]
        );
        assert_eq!(
            m.get_for_callee("::dlsym").unwrap().effects,
            vec![Effect::Dlsym { name_param: 1 }]
        );
        assert!(m.get("nope").is_none());
    }

    #[test]
    fn toml_config_parses_and_overrides_builtin() {
        let cfg = r#"
version = 1

[[model]]
name = "memcpy_s"
effects = [ { kind = "clears", param = 0 } ]

[[model]]
name = "MyWrapper"
effects = [
    { kind = "mem_copy", dst = 1, src = 0 },
    { kind = "content_store", ptr = 2, value = 3 },
]

[[model]]
name = "MyDlsym"
effects = [ { kind = "dlsym", param = 1 } ]
"#;
        let m = FnModelSet::from_toml_str(cfg).unwrap();
        assert_eq!(
            m.get("memcpy_s").unwrap().effects,
            vec![Effect::Clears { param: 0 }],
            "user config overrides builtin"
        );
        assert_eq!(
            m.get("MyWrapper").unwrap().effects,
            vec![
                Effect::MemCopy { dst: 1, src: 0 },
                Effect::ContentStore { ptr: 2, value: 3 }
            ]
        );
        assert_eq!(
            m.get("MyDlsym").unwrap().effects,
            vec![Effect::Dlsym { name_param: 1 }]
        );
        // Untouched built-ins survive.
        assert_eq!(
            m.get("memcpy").unwrap().effects,
            vec![Effect::MemCopy { dst: 0, src: 1 }]
        );
    }

    #[test]
    fn toml_config_version_must_be_supported() {
        assert!(FnModelSet::from_toml_str("version = 1\n").is_ok());
        assert!(FnModelSet::from_toml_str("").is_ok());
        let error = FnModelSet::from_toml_str("version = 2\n").unwrap_err();
        assert!(error.contains("version 2"), "{error}");
    }

    #[test]
    fn toml_rejects_unknown_kind_and_missing_fields() {
        assert!(FnModelSet::from_toml_str(
            "[[model]]\nname = \"x\"\neffects = [{ kind = \"wat\" }]\n"
        )
        .is_err());
        assert!(FnModelSet::from_toml_str(
            "[[model]]\nname = \"x\"\neffects = [{ kind = \"alias\", dst = 0 }]\n"
        )
        .is_err());
    }

    #[test]
    fn builtin_thread_entries_forward_arguments() {
        let m = FnModelSet::builtin();
        let effects = |name: &str| m.get(name).unwrap().effects.clone();
        assert_eq!(
            effects("pthread_create"),
            starts(2, InvokeArgs::Listed(vec![3]), ContextKind::Thread)
        );
        assert_eq!(
            effects("std::thread::thread"),
            starts(0, InvokeArgs::Rest(1), ContextKind::Thread)
        );
        assert_eq!(
            effects("ffrt::queue::submit"),
            starts(0, InvokeArgs::Listed(Vec::new()), ContextKind::SerialTask)
        );
    }

    #[test]
    fn toml_invoke_states_the_context_it_starts() {
        let load = |effect: &str| {
            FnModelSet::from_toml_str(&format!("[[model]]\nname = \"x\"\neffects = [{effect}]\n"))
        };
        for kind in [
            ContextKind::Thread,
            ContextKind::PoolTask,
            ContextKind::SerialTask,
            ContextKind::IpcHandler,
            ContextKind::Unknown,
        ] {
            let set = load(&format!(
                r#"{{ kind = "invoke", param = 0, context = "{}" }}"#,
                kind.as_str()
            ))
            .unwrap();
            assert_eq!(
                set.get("x").unwrap().effects,
                starts(0, InvokeArgs::Listed(Vec::new()), kind)
            );
        }
        let unstated = load(r#"{ kind = "invoke", param = 0 }"#).unwrap();
        assert_eq!(
            unstated.get("x").unwrap().effects,
            starts(0, InvokeArgs::Listed(Vec::new()), ContextKind::Unknown),
            "a model that does not say what it starts starts an unknown context"
        );
        assert!(load(r#"{ kind = "invoke", param = 0, context = "fiber" }"#).is_err());
        assert!(
            load(r#"{ kind = "alias", dst = 0, src = 1, context = "thread" }"#).is_err(),
            "only `invoke` starts a context"
        );
    }

    #[test]
    fn toml_invoke_may_only_wrap_its_callback() {
        let load = |effect: &str| {
            FnModelSet::from_toml_str(&format!("[[model]]\nname = \"x\"\neffects = [{effect}]\n"))
        };
        let wrapping =
            load(r#"{ kind = "invoke", param = 0, rest = 1, context = "none" }"#).unwrap();
        assert_eq!(
            wrapping.get("x").unwrap().effects,
            wraps(0, InvokeArgs::Rest(1)),
            "`none` states that the callback is wrapped, not started"
        );
        assert!(
            load(r#"{ kind = "entry", context = "none" }"#).is_err(),
            "an entry is where a context starts, so it has to name one"
        );
        assert!(load(r#"{ kind = "alias", dst = 0, src = 1, context = "none" }"#).is_err());
    }

    #[test]
    fn builtin_wrappers_start_no_context() {
        let m = FnModelSet::builtin();
        assert!(m.get("std::bind").is_none());
        assert_eq!(
            m.get("std::packaged_task::packaged_task").unwrap().effects,
            wraps(0, InvokeArgs::Rest(1)),
        );
    }

    #[test]
    fn toml_invoke_takes_listed_or_rest_arguments() {
        let m = FnModelSet::from_toml_str(
            r#"
[[model]]
name = "plain"
effects = [{ kind = "invoke", param = 0 }]
[[model]]
name = "listed"
effects = [{ kind = "invoke", param = 1, args = [2, 0] }]
[[model]]
name = "rest"
effects = [{ kind = "invoke", param = 0, rest = 1 }]
"#,
        )
        .unwrap();
        let effects = |name: &str| m.get(name).unwrap().effects.clone();
        assert_eq!(
            effects("plain"),
            starts(0, InvokeArgs::Listed(Vec::new()), ContextKind::Unknown)
        );
        assert_eq!(
            effects("listed"),
            starts(1, InvokeArgs::Listed(vec![2, 0]), ContextKind::Unknown)
        );
        assert_eq!(
            effects("rest"),
            starts(0, InvokeArgs::Rest(1), ContextKind::Unknown)
        );
        assert!(
            FnModelSet::from_toml_str(
                "[[model]]\nname = \"x\"\neffects = [{ kind = \"invoke\", param = 0, args = [1], rest = 2 }]\n"
            )
            .is_err(),
            "`args` and `rest` are alternatives"
        );
    }

    #[test]
    fn toml_invoke_supplies_a_leading_value_and_tests_an_argument() {
        let load = |effect: &str| {
            FnModelSet::from_toml_str(&format!("[[model]]\nname = \"x\"\neffects = [{effect}]\n"))
        };
        let effects = |effect: &str| load(effect).unwrap().get("x").unwrap().effects.clone();
        assert_eq!(
            effects(r#"{ kind = "invoke", param = 0, rest = 1, supplies = "::std::stop_token" }"#),
            vec![Effect::Invoke {
                param: 0,
                args: InvokeArgs::Rest(1),
                context: Some(ContextKind::Unknown),
                supplies: Some("std::stop_token".into()),
                when: None,
            }]
        );
        for (field, is) in [("if_arg", true), ("unless_arg", false)] {
            assert_eq!(
                effects(&format!(
                    r#"{{ kind = "invoke", param = 1, rest = 2, {field} = {{ param = 0, type = "std::launch" }} }}"#
                )),
                vec![Effect::Invoke {
                    param: 1,
                    args: InvokeArgs::Rest(2),
                    context: Some(ContextKind::Unknown),
                    when: Some(ArgType {
                        param: 0,
                        class: "std::launch".into(),
                        is,
                    }),
                    supplies: None,
                }],
                "{field}"
            );
        }
        for effect in [
            r#"{ kind = "alias", dst = 0, src = 1, supplies = "T" }"#,
            r#"{ kind = "alias", dst = 0, src = 1, if_arg = { param = 0, type = "T" } }"#,
            r#"{ kind = "invoke", param = 0, supplies = "" }"#,
            r#"{ kind = "invoke", param = 0, supplies = "std::vector<int>" }"#,
            r#"{ kind = "invoke", param = 1, if_arg = { param = 0, type = "T *" } }"#,
            r#"{ kind = "invoke", param = 1, if_arg = { param = 0 } }"#,
            r#"{ kind = "invoke", param = 1, if_arg = { param = 0, type = "T", is = true } }"#,
            r#"{ kind = "invoke", param = 1, if_arg = { param = 0, type = "T" }, unless_arg = { param = 0, type = "T" } }"#,
        ] {
            assert!(load(effect).is_err(), "{effect}");
        }
    }

    #[test]
    fn a_value_is_of_a_class_by_its_declared_type_or_may_be_when_unresolved() {
        use trace_ir::{TypeDesc, TypeTable};
        let mut types = TypeTable::new();
        let class = |name: &str| TypeDesc::Struct {
            name: name.into(),
            fields: Vec::new(),
        };
        types.note_guessed_class("Policy");
        for (desc, verdict) in [
            (class("std::launch"), Some(true)),
            (class("launch"), Some(true)),
            (class("std::function<void()>"), Some(false)),
            (
                TypeDesc::FnPtr {
                    ret: Box::new(TypeDesc::Void),
                    params: Vec::new(),
                },
                Some(false),
            ),
            (TypeDesc::Ptr(Box::new(class("std::launch"))), Some(false)),
            (TypeDesc::Unknown, None),
            (TypeDesc::Int, None),
            (class("Policy"), None),
        ] {
            assert_eq!(
                is_value_of(&types, &desc, &class_type("std::launch")),
                verdict,
                "{desc:?}"
            );
        }
    }

    #[test]
    fn invoke_args_map_formals_to_call_site_positions() {
        let listed = InvokeArgs::Listed(vec![3, 1]);
        assert_eq!(listed.actual_for(0), Some(3));
        assert_eq!(listed.actual_for(1), Some(1));
        assert_eq!(listed.actual_for(2), None);
        let rest = InvokeArgs::Rest(1);
        assert_eq!(rest.actual_for(0), Some(1));
        assert_eq!(rest.actual_for(4), Some(5));
    }

    #[test]
    fn constructor_model_covers_a_temporary_of_its_class() {
        let m = FnModelSet::builtin();
        assert!(m.get("std::thread").is_none(), "one registration");
        assert_eq!(
            m.get_for_callee("std::thread").unwrap().name,
            "std::thread::thread"
        );
        let off =
            FnModelSet::from_toml_str("[[model]]\nname = \"std::thread::thread\"\neffects = []\n")
                .unwrap();
        assert!(off
            .get_for_callee("std::thread")
            .unwrap()
            .effects
            .is_empty());
    }

    #[test]
    fn toml_rejects_misplaced_invoke_arguments() {
        let load = |effect: &str| {
            FnModelSet::from_toml_str(&format!("[[model]]\nname = \"x\"\neffects = [{effect}]\n"))
        };
        for effect in [
            r#"{ kind = "return_alias", param = 0, rest = 1 }"#,
            r#"{ kind = "alias", dst = 0, src = 1, args = [2] }"#,
            r#"{ kind = "invoke", param = 1, args = [1] }"#,
            r#"{ kind = "invoke", param = 2, rest = 1 }"#,
        ] {
            assert!(load(effect).is_err(), "{effect}");
        }
        assert!(load(r#"{ kind = "invoke", param = 0, rest = 1 }"#).is_ok());
    }

    #[test]
    fn return_field_names_a_parameter_and_a_member() {
        let load = |effect: &str| {
            FnModelSet::from_toml_str(&format!(
                "[[model]]\nname = \"get_ops\"\neffects = [{effect}]\n"
            ))
        };
        let set = load(r#"{ kind = "return_field", param = 0, field = "ops" }"#)
            .expect("a field-returning getter");
        assert_eq!(
            set.get("get_ops").unwrap().effects,
            vec![Effect::ReturnField {
                param: 0,
                field: "ops".into()
            }]
        );
        for effect in [
            r#"{ kind = "return_field" }"#,
            r#"{ kind = "return_field", param = 0 }"#,
            r#"{ kind = "return_field", field = "ops" }"#,
            r#"{ kind = "return_field", param = 0, field = "" }"#,
            r#"{ kind = "return_field", param = 0, field = "a b" }"#,
            r#"{ kind = "return_field", param = 0, field = "a.b" }"#,
            r#"{ kind = "return_field", param = 0, field = "a->b" }"#,
            r#"{ kind = "return_field", param = 0, field = "a::b" }"#,
            r#"{ kind = "return_field", param = 0, field = "ops", dst = 1 }"#,
            r#"{ kind = "return_heap", field = "ops" }"#,
            r#"{ kind = "alias", dst = 0, src = 1, field = "ops" }"#,
        ] {
            assert!(load(effect).is_err(), "{effect}");
        }
    }

    #[test]
    fn empty_model_disables_builtin() {
        let set =
            FnModelSet::from_toml_str("[[model]]\nname = \"memcpy\"\neffects = []\n").unwrap();
        assert!(set.get("memcpy").unwrap().effects.is_empty());
        // Unrelated built-ins stay intact.
        assert!(!set.get("memset_s").unwrap().effects.is_empty());
    }

    #[test]
    fn builtin_task_primitives_name_their_callback_and_context() {
        let m = FnModelSet::builtin();
        let effects = |name: &str| {
            m.get(name)
                .unwrap_or_else(|| panic!("{name}"))
                .effects
                .clone()
        };
        let none = || InvokeArgs::Listed(Vec::new());
        for name in ["ffrt::submit", "ffrt::submit_h"] {
            assert_eq!(
                effects(name),
                starts(0, none(), ContextKind::PoolTask),
                "{name}"
            );
        }
        for name in ["ffrt::queue::submit", "ffrt::queue::submit_h"] {
            assert_eq!(
                effects(name),
                starts(0, none(), ContextKind::SerialTask),
                "{name}"
            );
        }
        for name in ["ffrt_submit_base", "ffrt_submit_h_base"] {
            assert_eq!(
                effects(name),
                starts(0, none(), ContextKind::PoolTask),
                "{name}"
            );
        }
        for name in ["ffrt_queue_submit", "ffrt_queue_submit_h"] {
            assert_eq!(
                effects(name),
                starts(1, none(), ContextKind::SerialTask),
                "{name}"
            );
        }
        for method in [
            "PostTask",
            "PostImmediateTask",
            "PostHighPriorityTask",
            "PostIdleTask",
            "PostSyncTask",
            "PostTimingTask",
            "PostTaskAtFront",
        ] {
            let name = format!("OHOS::AppExecFwk::EventHandler::{method}");
            assert_eq!(
                effects(&name),
                starts(0, none(), ContextKind::SerialTask),
                "{name}"
            );
        }
        assert_eq!(
            effects("OHOS::ThreadPool::AddTask"),
            starts(0, none(), ContextKind::PoolTask)
        );
        assert_eq!(
            effects("OHOS::Utils::Timer::Register"),
            starts(0, none(), ContextKind::SerialTask)
        );
        for name in ["HdfWorkInit", "HdfDelayedWorkInit"] {
            assert_eq!(
                effects(name),
                starts(1, InvokeArgs::Listed(vec![2]), ContextKind::SerialTask),
                "{name}"
            );
        }
        assert_eq!(
            effects("OsalTimerCreate"),
            starts(2, InvokeArgs::Listed(vec![3]), ContextKind::Thread)
        );
        let policy = |is: bool| {
            Some(ArgType {
                param: 0,
                class: "std::launch".into(),
                is,
            })
        };
        assert_eq!(
            effects("std::async"),
            vec![
                Effect::Invoke {
                    param: 0,
                    args: InvokeArgs::Rest(1),
                    context: Some(ContextKind::Thread),
                    when: policy(false),
                    supplies: None,
                },
                Effect::Invoke {
                    param: 1,
                    args: InvokeArgs::Rest(2),
                    context: Some(ContextKind::Thread),
                    when: policy(true),
                    supplies: None,
                },
            ],
            "the callable first unless a launch policy is"
        );
        assert_eq!(
            effects("std::jthread::jthread"),
            vec![Effect::Invoke {
                param: 0,
                args: InvokeArgs::Rest(1),
                context: Some(ContextKind::Thread),
                supplies: Some("std::stop_token".into()),
                when: None,
            }]
        );
        assert_eq!(
            effects("std::packaged_task::packaged_task"),
            wraps(0, InvokeArgs::Rest(1)),
            "the callable the task stores, of any arity: the signature is the task's"
        );
        for (name, context) in [
            ("OHOS::Thread::Run", ContextKind::Thread),
            (
                "OHOS::AppExecFwk::EventHandler::ProcessEvent",
                ContextKind::SerialTask,
            ),
            (
                "OHOS::IRemoteObject::DeathRecipient::OnRemoteDied",
                ContextKind::IpcHandler,
            ),
        ] {
            assert_eq!(effects(name), vec![Effect::Entry { context }], "{name}");
        }
    }

    #[test]
    fn a_class_name_may_be_the_models_as_c_plus_plus_lookup_finds_it() {
        // Written as declared, or with leading namespaces left out.
        assert!(class_may_be("OHOS::ThreadPool", "OHOS::ThreadPool", true));
        assert!(class_may_be(
            "OHOS::AppExecFwk::EventHandler",
            "AppExecFwk::EventHandler",
            false
        ));
        // A class the tree never declares is named in the innermost
        // namespace it is written in; lookup there finds an outer one.
        assert!(class_may_be(
            "OHOS::ThreadPool",
            "OHOS::Camera::ThreadPool",
            false
        ));
        assert!(class_may_be("OHOS::Thread", "OHOS::Camera::Thread", false));
        assert!(class_may_be("Executor", "OHOS::Camera::Executor", false));
        // Not from a sibling namespace, and never a class the tree declares
        // under another name.
        assert!(!class_may_be(
            "OHOS::AppExecFwk::EventHandler",
            "OHOS::HiviewDFX::EventHandler",
            false
        ));
        assert!(!class_may_be(
            "OHOS::Thread",
            "OHOS::HiviewDFX::Thread",
            true
        ));
        assert!(!class_may_be("OHOS::ThreadPool", "OHOS::Pool", false));
        assert!(!class_may_be(
            "OHOS::ThreadPool",
            "ThreadPool::Inner",
            false
        ));
    }

    #[test]
    fn toml_entry_states_the_context_an_override_runs_in() {
        let load = |name: &str, effect: &str| {
            FnModelSet::from_toml_str(&format!(
                "[[model]]\nname = \"{name}\"\neffects = [{effect}]\n"
            ))
        };
        let set = load("Loop::Run", r#"{ kind = "entry", context = "thread" }"#).unwrap();
        assert_eq!(
            set.get("Loop::Run").unwrap().effects,
            vec![Effect::Entry {
                context: ContextKind::Thread
            }]
        );
        let unstated = load("Loop::Run", r#"{ kind = "entry" }"#).unwrap();
        assert_eq!(
            unstated.get("Loop::Run").unwrap().effects,
            vec![Effect::Entry {
                context: ContextKind::Unknown
            }]
        );
        assert!(
            load("Run", r#"{ kind = "entry", context = "thread" }"#).is_err(),
            "an entry is a member of a class"
        );
        for effect in [
            r#"{ kind = "entry", param = 0 }"#,
            r#"{ kind = "entry", args = [1] }"#,
            r#"{ kind = "entry", rest = 1 }"#,
        ] {
            assert!(load("Loop::Run", effect).is_err(), "{effect}");
        }
    }

    #[test]
    fn noise_macros_parsed_from_toml() {
        let cfg = r#"
[noise]
macros = ["TAG_LOG*", "HILOG_*", "LOGD"]
"#;
        let set = FnModelSet::from_toml_str(cfg).unwrap();
        assert_eq!(set.noise_macros(), &["TAG_LOG*", "HILOG_*", "LOGD"]);
    }
}
