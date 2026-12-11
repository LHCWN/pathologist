//! Prove that selected callback-table fields can use only their local cells.

use rustc_hash::{FxHashMap, FxHashSet};
use trace_ir::{FlowConstraint, Program, StorageClass, TypeDesc, VarId};

#[derive(Debug, Default)]
pub(crate) struct FieldIsolation {
    pub roots: FxHashSet<VarId>,
    pub bases: FxHashSet<VarId>,
    pub addresses: FxHashSet<VarId>,
}

impl FieldIsolation {
    pub fn find(program: &Program) -> Self {
        use FlowConstraint::{AddrOfVar, GepField, Load, Store};

        if program.layouts_unioned {
            return Self::default();
        }
        let symbols = &program.symbols;
        let is_root = |id| {
            symbols.variable_by_id(id).is_some_and(|v| {
                v.storage == StorageClass::Local
                    && v.fn_id.is_some()
                    && !v.is_synthetic
                    && !v.is_pointer
                    && !program.reference_bindings.contains(&id)
                    && matches!(
                        program.types.get(v.type_id).desc.as_ref(),
                        TypeDesc::Struct { .. }
                    )
            })
        };

        let mut disqualified = FxHashSet::default();
        let mut aliases = FxHashMap::default();
        for flow in &program.flow {
            if let AddrOfVar { dst, src } = *flow {
                if !is_root(src) {
                    continue;
                }
                let owner = symbols.variable(src).fn_id;
                let dst_var = symbols.variable(dst);
                if dst_var.storage != StorageClass::Local || dst_var.fn_id != owner || is_root(dst)
                {
                    disqualified.insert(src);
                } else if let Some(other) = aliases.insert(dst, src) {
                    if other != src {
                        disqualified.extend([other, src]);
                    }
                }
            }
        }

        let mut roots = FxHashSet::default();
        let mut addresses = FxHashMap::default();
        for flow in &program.flow {
            let GepField {
                dst,
                base,
                field,
                field_name,
            } = flow
            else {
                continue;
            };
            let root = if let Some(&root) = aliases.get(base) {
                root
            } else if is_root(*base) {
                *base
            } else {
                continue;
            };
            let owner = symbols.variable(root);
            let member = program.types.get(owner.type_id).layout.fields.get(field);
            let address = symbols.variable(*dst);
            if address.fn_id != owner.fn_id
                || address.storage != StorageClass::Local
                || !address.is_synthetic
                || !member.is_some_and(|m| {
                    let ty = program.types.get(m.type_id).desc.as_ref();
                    m.name == *field_name
                        && matches!(ty.pointee().unwrap_or(ty), TypeDesc::FnPtr { .. })
                })
            {
                disqualified.insert(root);
                continue;
            }
            if let Some(other) = addresses.insert(*dst, (root, *base, *field)) {
                if other != (root, *base, *field) {
                    disqualified.extend([other.0, root]);
                }
            }
            roots.insert(root);
        }
        roots.retain(|root| !disqualified.contains(root));
        if roots.is_empty() {
            return Self::default();
        }
        aliases.retain(|_, root| roots.contains(root));
        addresses.retain(|_, (root, _, _)| roots.contains(root));

        // Track every use of the object, its simple aliases and its field addresses.
        // A whole-object operation or an address that leaves these roles defeats
        // the proof even if the address has no points-to facts at the time of use.
        let reject =
            |var, object_allowed: bool, address_allowed: bool, rejected: &mut FxHashSet<_>| {
                if !object_allowed {
                    if roots.contains(&var) {
                        rejected.insert(var);
                    }
                    if let Some(&root) = aliases.get(&var) {
                        rejected.insert(root);
                    }
                }
                if !address_allowed {
                    if let Some(&(root, _, _)) = addresses.get(&var) {
                        rejected.insert(root);
                    }
                }
            };
        for flow in &program.flow {
            match *flow {
                GepField {
                    dst, base, field, ..
                } => {
                    let tracked = addresses
                        .get(&dst)
                        .is_some_and(|&(_, b, f)| b == base && f == field);
                    reject(base, tracked, false, &mut disqualified);
                    reject(dst, false, tracked, &mut disqualified);
                }
                AddrOfVar { dst, src } if aliases.get(&dst) == Some(&src) => {
                    reject(dst, true, false, &mut disqualified);
                    reject(src, true, false, &mut disqualified);
                }
                Load { dst, src } => {
                    reject(dst, false, false, &mut disqualified);
                    reject(src, false, true, &mut disqualified);
                }
                Store { dst, src } => {
                    reject(dst, false, true, &mut disqualified);
                    reject(src, false, false, &mut disqualified);
                }
                _ => {
                    for var in flow.vars() {
                        reject(var, false, false, &mut disqualified);
                    }
                }
            }
        }
        for site in &symbols.call_sites {
            for var in site
                .var_args
                .iter()
                .map(|&(_, var)| var)
                .chain(site.receiver)
                .chain(site.callee_var)
                .chain(site.return_dst)
                .chain(site.address_return_dst())
            {
                reject(var, false, false, &mut disqualified);
            }
        }
        for var in program
            .fn_returns
            .values()
            .flatten()
            .filter_map(|ret| ret.var())
        {
            reject(var, false, false, &mut disqualified);
        }
        for &var in &program.implicit_copy_vars {
            reject(var, false, false, &mut disqualified);
        }

        roots.retain(|root| !disqualified.contains(root));
        let mut result = Self {
            roots,
            ..Self::default()
        };
        for (address, (root, base, _)) in addresses {
            if result.roots.contains(&root) {
                result.bases.insert(base);
                result.addresses.insert(address);
            }
        }
        result
    }
}
