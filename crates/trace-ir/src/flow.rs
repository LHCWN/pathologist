use crate::{FieldId, FnId, TypeId, VarId};
use std::sync::Arc;

/// Abstract value returned from a function body (may-analysis: union all return sites).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ReturnFlow {
    AddrOfVar {
        src: VarId,
    },
    AddrOfFn {
        callee: FnId,
    },
    Copy {
        src: VarId,
    },
    /// Return value is whatever `callee` returns (expanded after all TUs are merged).
    Call {
        callee_name: String,
        /// The returned call's own value destination for call-site field models.
        result: VarId,
    },
    /// Address of a returned reference's original lvalue. Expanded only by
    /// address consumers; value consumers keep the ordinary return facts.
    LvalueAddress(Box<ReturnFlow>),
}

/// A callable supplied to `std::bind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BindTarget {
    Function(FnId),
    Value(VarId),
}

/// One argument a `std::bind` holds for the callable it wraps
/// ([`FlowConstraint::BindCallable`]; docs/IR.md, "Bound callables").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoundArg {
    /// A value the binder keeps, passed to the callable as it was written.
    Stored(VarId),
    /// A temporary holding an explicit address such as `&x`.
    AddressOf(VarId),
    /// A member address represented by its base variable when lowering
    /// cannot construct a precise field or element address.
    MemberAddress(VarId),
    /// A trailing expansion supplying any number of arguments.
    Pack(VarId),
    /// A named function passed as a stored argument.
    Function(FnId),
    /// `std::placeholders::_n`, which the invocation's argument `n` fills
    /// (`n` is 1-based, as it is spelled).
    Placeholder(u32),
    /// An argument the site records no value for (a literal): it holds its
    /// position in the callable's parameters but supplies no value.
    Opaque,
}

/// Storage identity for a container with index-insensitive element flow.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ContainerOwner {
    Variable(VarId),
    Field {
        class: TypeId,
        name: Arc<str>,
    },
    /// The elements carried by containers stored in another container's
    /// element cell. `instance` is the inner container specialization, so
    /// nested containers of distinct types keep distinct cells.
    Nested(Arc<NestedContainerOwner>),
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub struct NestedContainerOwner {
    pub parent: ContainerOwner,
    pub instance: Arc<str>,
}

impl ContainerOwner {
    pub fn nested(parent: Self, instance: Arc<str>) -> Self {
        Self::Nested(Arc::new(NestedContainerOwner { parent, instance }))
    }

    /// The root variable of a variable-owned cell, even through nested cells.
    pub fn root_var(&self) -> Option<VarId> {
        match self {
            Self::Variable(var) => Some(*var),
            Self::Field { .. } => None,
            Self::Nested(nested) => nested.parent.root_var(),
        }
    }
}

/// Overload selection retained for a direct allocation return.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CallReturnBinding {
    Occurrence(crate::CallOccurrence),
    /// An empty list suppresses ordinary name lookup for a template-id whose
    /// template declaration was unavailable.
    InitializerDeclarations(Vec<InitializerCall>),
}

/// A selected file-scope declaration and the arguments lowered for it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct InitializerCall {
    pub callee: FnId,
    /// Values keyed by explicit formal slot, including synthetic pack slots.
    pub args: Vec<(u32, VarId)>,
}

/// Statement-level flow facts extracted during IR lowering.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FlowConstraint {
    /// `dst = src` (pointer assignment)
    Copy { dst: VarId, src: VarId },
    /// `dst = &var`
    AddrOfVar { dst: VarId, src: VarId },
    /// `dst = &function`
    AddrOfFn { dst: VarId, callee: FnId },
    /// `dst = *src`
    Load { dst: VarId, src: VarId },
    /// `*dst = src` (store through pointer)
    Store { dst: VarId, src: VarId },
    /// `dst = src->field` or struct field address.
    /// `field_name` carries the human-readable name resolved during lowering;
    /// the solver uses it to reject pointees whose struct type has a different
    /// field at the same positional index.
    GepField {
        dst: VarId,
        base: VarId,
        field: FieldId,
        field_name: String,
    },
    /// `dst` points to the owner's summary cell for elements of `element` type.
    ContainerElement {
        dst: VarId,
        owner: ContainerOwner,
        element: TypeId,
    },
    /// Function-pointer array initializer: any subscript may target any listed callee.
    ArrayFnMember { array: VarId, callee: FnId },
    /// `dst = callee()` — callee resolved by name at PAG build in the scope
    /// of `caller`, the function the call is written in (`None` for a
    /// file-scope initializer). See `docs/IR.md`, "Return-value flow".
    CallReturn {
        dst: VarId,
        callee_name: Arc<str>,
        caller: Option<FnId>,
        binding: Option<Box<CallReturnBinding>>,
    },
    /// Return from an exact, already-resolved function (not name-only lookup).
    /// Used for selected free operators and after merge when a file-scope
    /// initializer has no CallSite.
    CallReturnResolved { dst: VarId, callee: FnId },
    /// Address of a reference returned by a direct file-scope getter.
    /// Resolved after merge in the destination's file and link target.
    CallReferenceReturn { dst: VarId, callee_name: String },
    /// Address returned by a selected free/member declaration at file scope.
    /// Match definitions by signature and destination scope after merge,
    /// then bind the retained values by explicit formal slot.
    CallReferenceReturnDeclared {
        dst: VarId,
        callee: FnId,
        args: Vec<(u32, VarId)>,
    },
    /// `dst = callee_var()` — callee resolved at analysis time from the
    /// function-pointer variable's points-to set (indirect / virtual calls).
    CallReturnIndirect { dst: VarId, callee_var: VarId },
    /// `dst = new T(...)` — allocate a fresh heap location and point `dst` to
    /// it, so the constructor's implicit `this` has concrete pointees.
    NewHeap { dst: VarId },
    /// `dst` points at the given string literal (interned; copies propagate).
    StringConst { dst: VarId, value: String },
    /// Explicit null pointer value. No abstract location or pointee is created.
    NullPointer { dst: VarId },
    /// Step through a smart pointer's overloaded `->`/`*` or modeled `get`.
    /// `src` holds the wrapper value; `dst` is a pointee-typed receiver or
    /// raw pointer, whose pointee type filters the admitted locations. See
    /// `docs/IR.md`, "Smart-pointer unwrap".
    UnwrapPointer { dst: VarId, src: VarId },
    /// `dst` holds the callable `std::bind` built, with `args` bound in order.
    /// The solver reads the receiver from the first argument when the
    /// resolved function needs one. The bind
    /// itself runs nothing; the callable runs where `dst` is invoked. See
    /// `docs/IR.md`, "Bound callables".
    BindCallable {
        dst: VarId,
        target: BindTarget,
        args: Vec<BoundArg>,
    },
}

impl FlowConstraint {
    /// Every variable the constraint names, destination first.
    pub fn vars(&self) -> impl Iterator<Item = VarId> + '_ {
        let (first, second) = match *self {
            FlowConstraint::Copy { dst, src }
            | FlowConstraint::Load { dst, src }
            | FlowConstraint::Store { dst, src }
            | FlowConstraint::AddrOfVar { dst, src }
            | FlowConstraint::UnwrapPointer { dst, src } => (dst, Some(src)),
            FlowConstraint::GepField { dst, base, .. } => (dst, Some(base)),
            FlowConstraint::ContainerElement { dst, ref owner, .. } => (dst, owner.root_var()),
            FlowConstraint::CallReturnIndirect { dst, callee_var } => (dst, Some(callee_var)),
            FlowConstraint::BindCallable { dst, target, .. } => (
                dst,
                match target {
                    BindTarget::Function(_) => None,
                    BindTarget::Value(var) => Some(var),
                },
            ),
            FlowConstraint::ArrayFnMember { array, .. } => (array, None),
            FlowConstraint::AddrOfFn { dst, .. }
            | FlowConstraint::CallReturn { dst, .. }
            | FlowConstraint::CallReturnResolved { dst, .. }
            | FlowConstraint::CallReferenceReturn { dst, .. }
            | FlowConstraint::CallReferenceReturnDeclared { dst, .. }
            | FlowConstraint::NewHeap { dst }
            | FlowConstraint::StringConst { dst, .. }
            | FlowConstraint::NullPointer { dst } => (dst, None),
        };
        std::iter::once(first)
            .chain(second)
            .chain(
                self.initializer_calls()
                    .flat_map(|(_, args)| args.iter().map(|&(_, var)| var)),
            )
            .chain(self.held_vars())
    }

    /// Selected initializer declarations and the actuals associated with each.
    pub fn initializer_calls(&self) -> impl Iterator<Item = (FnId, &[(u32, VarId)])> + '_ {
        let (reference, value) = match self {
            Self::CallReferenceReturnDeclared { callee, args, .. } => {
                (Some((*callee, args.as_slice())), &[][..])
            }
            Self::CallReturn { binding, .. } => match binding.as_deref() {
                Some(CallReturnBinding::InitializerDeclarations(calls)) => (None, calls.as_slice()),
                _ => (None, &[][..]),
            },
            _ => (None, &[][..]),
        };
        reference
            .into_iter()
            .chain(value.iter().map(|call| (call.callee, call.args.as_slice())))
    }

    /// The variables this constraint holds besides its operands: a bound
    /// callable's stored arguments (including any receiver), which are values of the
    /// function the bind is written in. Empty for every other kind.
    pub fn held_vars(&self) -> impl Iterator<Item = VarId> + '_ {
        let args: &[BoundArg] = match self {
            FlowConstraint::BindCallable { args, .. } => args,
            _ => &[],
        };
        args.iter().copied().filter_map(|arg| match arg {
            BoundArg::Stored(var)
            | BoundArg::AddressOf(var)
            | BoundArg::MemberAddress(var)
            | BoundArg::Pack(var) => Some(var),
            BoundArg::Function(_) | BoundArg::Placeholder(_) | BoundArg::Opaque => None,
        })
    }
}

impl ReturnFlow {
    /// The variable the return names, if any.
    pub fn var(&self) -> Option<VarId> {
        match *self {
            ReturnFlow::AddrOfVar { src } | ReturnFlow::Copy { src } => Some(src),
            ReturnFlow::LvalueAddress(ref flow) => flow.var(),
            ReturnFlow::Call { result, .. } => Some(result),
            ReturnFlow::AddrOfFn { .. } => None,
        }
    }
}
