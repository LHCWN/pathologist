//! Runtime endpoint evidence and source-independent matching.

use crate::{BridgeKind, BridgeLinks, BridgeSpec, PipelineError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use trace_ir::{FnId, Span};

/// Native runtime evidence retained independently of the C/C++ program.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct NativeBridgeFacts {
    pub(crate) ani: AniRegistrations,
    pub(crate) napi: NapiRegistrations,
}

impl NativeBridgeFacts {
    /// Native function IDs referenced by the projected registration evidence.
    pub fn endpoint_ids(&self) -> BTreeSet<FnId> {
        self.ani
            .entries
            .iter()
            .filter_map(|entry| entry.implementation.as_ref().ok().map(|(id, _)| *id))
            .chain(self.napi.keys.keys().copied())
            .collect()
    }
}

/// Managed endpoint evidence retained independently of the ECMA program.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct EcmaBridgeFacts {
    pub(crate) ani: Vec<AniDeclaration>,
    pub(crate) napi: Vec<NapiMember>,
}

/// Shared matcher for mixed and independently exported language snapshots.
pub fn link_facts(
    native: &NativeBridgeFacts,
    ecma: &EcmaBridgeFacts,
    passes: &[BridgeSpec],
) -> Result<BridgeLinks, PipelineError> {
    let mut links = BridgeLinks::default();
    for bridge in passes {
        match bridge.kind {
            BridgeKind::Ani => links.ani = link_ani(&native.ani, &ecma.ani),
            BridgeKind::Napi => links.napi = link_napi(&native.napi, &ecma.napi),
            BridgeKind::RuntimeCallback => {
                return Err(PipelineError::Unsupported(
                    "the requested cross-language bridge",
                ));
            }
        }
    }
    Ok(links)
}

/// Coverage of the projected bridge evidence, independent of solver scheduling.
/// A descriptor can be used at multiple ECMA sites or by multiple import forms.
#[derive(Debug, Default, Clone, Copy)]
pub struct BridgeCoverage {
    pub binders: Option<usize>,
    pub tables: Option<usize>,
    pub entries: usize,
    pub resolved: usize,
    pub endpoints: usize,
    pub matched: usize,
    pub sites: usize,
}

impl std::fmt::Display for BridgeCoverage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(count) = self.binders {
            write!(f, "{count} registration calls, ")?;
        }
        if let Some(count) = self.tables {
            write!(f, "{count} tables, ")?;
        }
        write!(
            f,
            "{}/{} resolved entries, {}/{} matched endpoints, {} matched registration sites",
            self.resolved, self.entries, self.matched, self.endpoints, self.sites
        )
    }
}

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
    pub coverage: BridgeCoverage,
    pub bridges: Vec<AniBridge>,
    pub diagnostics: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) enum AniBinding {
    Module,
    Namespace,
    Static,
    Instance,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct AniDeclaration {
    pub(crate) function: FnId,
    pub(crate) symbol_key: String,
    pub(crate) member: String,
    pub(crate) owners: Vec<String>,
    pub(crate) kinds: Vec<AniBinding>,
    #[serde(default)]
    pub(crate) arity: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub(crate) struct AniRegistrations {
    #[serde(default)]
    pub(crate) tables: Option<usize>,
    #[serde(default)]
    pub(crate) binders: Option<usize>,
    pub(crate) entries: Vec<RegistrationFact>,
    pub(crate) diagnostics: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct RegistrationFact {
    pub(crate) binding: AniBinding,
    pub(crate) owner: String,
    pub(crate) member: String,
    pub(crate) signature: Option<String>,
    pub(crate) site: Span,
    pub(crate) implementation: Result<(FnId, String), String>,
}

/// Match compact endpoint facts with no dependency on programs or source.
fn link_ani(registrations: &AniRegistrations, declarations: &[AniDeclaration]) -> AniLinks {
    let mut indexed = BTreeMap::<_, Vec<_>>::new();
    for declaration in declarations {
        for owner in &declaration.owners {
            for &kind in &declaration.kinds {
                indexed
                    .entry((kind, owner.as_str(), declaration.member.as_str()))
                    .or_default()
                    .push(declaration);
            }
        }
    }
    let mut links = AniLinks {
        diagnostics: registrations.diagnostics.clone(),
        ..AniLinks::default()
    };
    let mut candidates: BTreeMap<FnId, Vec<AniBridge>> = BTreeMap::new();
    let mut unresolved = BTreeSet::new();
    for entry in &registrations.entries {
        let owner = entry
            .owner
            .strip_prefix('L')
            .and_then(|name| name.strip_suffix(';'))
            .unwrap_or(&entry.owner)
            .replace('/', ".");
        let member = entry.member.as_str();
        let found = indexed.get(&(entry.binding, owner.as_str(), member));
        // ArkTS places top-level definitions in the module's ETSGLOBAL class.
        // A runtime namespace lookup can bind that class by its full name.
        let module_globals = (entry.binding == AniBinding::Namespace)
            .then(|| owner.strip_suffix(".ETSGLOBAL"))
            .flatten()
            .and_then(|module| indexed.get(&(AniBinding::Module, module, member)));
        let found = match (found, module_globals) {
            (Some(namespace), Some(globals))
                if !namespace
                    .iter()
                    .map(|decl| decl.function)
                    .eq(globals.iter().map(|decl| decl.function)) =>
            {
                unresolved.extend(namespace.iter().chain(globals).map(|decl| decl.function));
                links.diagnostics.push(format!(
                    "ambiguous ArkTS native declaration {}.{}",
                    entry.owner, entry.member
                ));
                continue;
            }
            (matches, globals) => matches.or(globals),
        };
        let Some(found) = found else {
            links.diagnostics.push(format!(
                "no ArkTS native declaration for {}.{}",
                entry.owner, entry.member
            ));
            continue;
        };
        let declaration = match found.as_slice() {
            [declaration] => Some(*declaration),
            _ if found.iter().all(|declaration| declaration.arity.is_some()) => entry
                .signature
                .as_deref()
                .and_then(ani_arity)
                .and_then(|arity| {
                    let mut candidates = found
                        .iter()
                        .copied()
                        .filter(|decl| decl.arity == Some(arity));
                    candidates.next().filter(|_| candidates.next().is_none())
                }),
            _ => None,
        };
        let Some(declaration) = declaration else {
            let arity = entry.signature.as_deref().and_then(ani_arity);
            unresolved.extend(
                found
                    .iter()
                    .filter(|decl| {
                        arity
                            .zip(decl.arity)
                            .is_none_or(|(expected, actual)| expected == actual)
                    })
                    .map(|decl| decl.function),
            );
            links.diagnostics.push(format!(
                "ambiguous ArkTS native declaration {}.{}",
                entry.owner, entry.member
            ));
            continue;
        };
        let (id, key) = match &entry.implementation {
            Ok(target) => target,
            Err(message) => {
                unresolved.insert(declaration.function);
                links
                    .diagnostics
                    .push(format!("{message} for {}.{}", entry.owner, entry.member));
                continue;
            }
        };
        candidates
            .entry(declaration.function)
            .or_default()
            .push(AniBridge {
                arkts: declaration.function,
                cxx: *id,
                arkts_key: declaration.symbol_key.clone(),
                cxx_key: key.clone(),
                registration: entry.site,
                owner: entry.owner.clone(),
                signature: entry.signature.clone(),
            });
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
    links.coverage = BridgeCoverage {
        binders: registrations.binders,
        tables: registrations.tables,
        entries: registrations.entries.len(),
        resolved: registrations
            .entries
            .iter()
            .filter(|e| e.implementation.is_ok())
            .count(),
        endpoints: declarations.len(),
        matched: links
            .bridges
            .iter()
            .map(|e| e.arkts)
            .collect::<BTreeSet<_>>()
            .len(),
        sites: links.bridges.len(),
    };
    links.diagnostics.sort();
    links.diagnostics.dedup();
    links
}

/// Count top-level ANI descriptor types. Object, enum, array, and union
/// bodies belong to a single type, even when they contain nested descriptors.
fn ani_arity(signature: &str) -> Option<usize> {
    fn descriptor(rest: &mut &str, depth: usize) -> Option<()> {
        if depth == 64 {
            return None;
        }
        let kind = *rest.as_bytes().first()?;
        if !kind.is_ascii() {
            return None;
        }
        *rest = &rest[1..];
        match kind {
            b'z' | b'c' | b'b' | b's' | b'i' | b'l' | b'f' | b'd' | b'Y' | b'N' | b'U' => {}
            b'A' => {
                *rest = rest.strip_prefix('{')?;
                descriptor(rest, depth + 1)?;
                *rest = rest.strip_prefix('}')?;
            }
            b'X' => {
                *rest = rest.strip_prefix('{')?;
                descriptor(rest, depth + 1)?;
                while !rest.starts_with('}') {
                    descriptor(rest, depth + 1)?;
                }
                *rest = &rest[1..];
            }
            b'C' | b'E' | b'P' => {
                let (name, tail) = rest.strip_prefix('{')?.split_once('}')?;
                if name.split('.').any(str::is_empty)
                    || name
                        .chars()
                        .any(|c| c.is_whitespace() || c.is_control() || "{/:;".contains(c))
                {
                    return None;
                }
                *rest = tail;
            }
            _ => return None,
        }
        Some(())
    }
    fn types(mut rest: &str) -> Option<usize> {
        let mut count = 0;
        while !rest.is_empty() {
            descriptor(&mut rest, 0)?;
            count += 1;
        }
        Some(count)
    }
    let (args, result) = signature.split_once(':')?;
    (types(result)? <= 1).then_some(())?;
    types(args)
}

#[derive(Debug)]
pub struct NapiBridge {
    pub ecma: FnId,
    pub cxx: FnId,
    pub ecma_key: String,
    pub cxx_key: String,
    pub registration: Span,
    pub module: String,
}

#[derive(Debug, Default)]
pub struct NapiLinks {
    pub coverage: BridgeCoverage,
    pub bridges: Vec<NapiBridge>,
    pub diagnostics: Vec<String>,
}

pub(crate) type Methods = BTreeMap<String, Vec<Option<(FnId, Span)>>>;
#[derive(Debug, Serialize, Deserialize, Default)]
pub(crate) struct NapiRegistrations {
    #[serde(default)]
    pub(crate) binders: Option<usize>,
    pub(crate) modules: BTreeMap<String, Vec<Methods>>,
    pub(crate) keys: BTreeMap<FnId, String>,
    pub(crate) diagnostics: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct NapiMember {
    pub(crate) function: FnId,
    pub(crate) symbol_key: String,
    pub(crate) module: String,
    pub(crate) name: String,
}

fn link_napi(registrations: &NapiRegistrations, members: &[NapiMember]) -> NapiLinks {
    let mut links = NapiLinks {
        diagnostics: registrations.diagnostics.clone(),
        ..NapiLinks::default()
    };
    for member in members {
        let Some(modules) = registrations.modules.get(&member.module) else {
            continue;
        };
        let [module] = modules.as_slice() else {
            links
                .diagnostics
                .push(format!("ambiguous NAPI module {}", member.module));
            continue;
        };
        if module.is_empty() {
            links.diagnostics.push(format!(
                "no supported NAPI descriptors for {}",
                member.module
            ));
            continue;
        }
        let Some(entries) = module.get(&member.name) else {
            continue;
        };
        let Some(&(target, _)) = entries.iter().flatten().next() else {
            continue;
        };
        if entries
            .iter()
            .any(|entry| !matches!(entry, Some((id, _)) if *id == target))
        {
            links.diagnostics.push(format!(
                "ambiguous NAPI export {}.{}",
                member.module, member.name
            ));
            continue;
        }
        let Some(key) = registrations.keys.get(&target) else {
            continue;
        };
        let positions: BTreeSet<_> = entries.iter().flatten().map(|&(_, span)| span).collect();
        for registration in positions {
            links.bridges.push(NapiBridge {
                ecma: member.function,
                cxx: target,
                ecma_key: member.symbol_key.clone(),
                cxx_key: key.clone(),
                registration,
                module: member.module.clone(),
            });
        }
    }
    let tables = registrations
        .modules
        .values()
        .flatten()
        .filter(|table| !table.is_empty());
    let entries = tables.clone().flat_map(|table| table.values().flatten());
    links.coverage = BridgeCoverage {
        binders: registrations.binders,
        tables: Some(tables.count()),
        entries: entries.clone().count(),
        resolved: entries.filter(|e| e.is_some()).count(),
        endpoints: members
            .iter()
            .map(|member| member.function)
            .collect::<BTreeSet<_>>()
            .len(),
        matched: links
            .bridges
            .iter()
            .map(|e| e.ecma)
            .collect::<BTreeSet<_>>()
            .len(),
        sites: links.bridges.len(),
    };
    links.diagnostics.sort();
    links.diagnostics.dedup();
    links
}

#[cfg(test)]
mod tests {
    use super::*;
    use trace_ir::FileId;

    #[test]
    fn ani_overload_arity_requires_complete_nested_descriptors() {
        assert_eq!(
            ani_arity("X{A{C{std.core.String}}E{demo.Kind}}i:A{A{i}}"),
            Some(2)
        );
        assert_eq!(
            ani_arity("C{std.core.String}P{demo.Options}:X{C{std.core.Null}}"),
            Some(2)
        );
        for invalid in [
            "A{ii}:i",
            "X{A{ii}i}:i",
            "C{{demo.Class}}:i",
            "X{}:i",
            "i:A{ii}",
            "i:ii",
        ] {
            assert_eq!(ani_arity(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn napi_coverage_counts_distinct_managed_function_ids() {
        let registrations = NapiRegistrations {
            keys: BTreeMap::from([(FnId(3), "cxx:a".into()), (FnId(4), "cxx:b".into())]),
            modules: BTreeMap::from([(
                "demo".into(),
                vec![BTreeMap::from([
                    (
                        "a".into(),
                        vec![Some((FnId(3), Span::new(FileId(0), 1, 1)))],
                    ),
                    (
                        "b".into(),
                        vec![Some((FnId(4), Span::new(FileId(0), 2, 1)))],
                    ),
                ])],
            )]),
            ..NapiRegistrations::default()
        };
        let members =
            [(FnId(1), "a"), (FnId(1), "b"), (FnId(2), "missing")].map(|(function, name)| {
                NapiMember {
                    function,
                    symbol_key: format!("ecma:{}", function.0),
                    module: "demo".into(),
                    name: name.into(),
                }
            });
        let links = link_napi(&registrations, &members);
        assert_eq!(links.coverage.endpoints, 2);
        assert_eq!(links.coverage.matched, 1);
        assert_eq!(links.coverage.sites, 2);
    }
}
