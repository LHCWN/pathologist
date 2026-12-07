use crate::common::{fixture, has_edge, only_function};
use trace_analysis::{analyze, ResolutionKind};
use trace_ir::ParameterReferenceKind::{Lvalue, Rvalue};
use trace_parse::build_program_with_jobs;
use trace_preproc::PreprocessOptions;

#[test]
fn cpp_reference_overloads_merge_with_their_own_definitions() {
    let root = fixture("cpp_parameter_reference_identity");
    for jobs in [1, 8] {
        let program = build_program_with_jobs(&root, &PreprocessOptions::new(), jobs).unwrap();
        let symbols = &program.symbols;
        for name in ["refs::pick", "refs::pick_pointer", "refs::Handler::take"] {
            let overloads = symbols.functions_named(name);
            assert_eq!(overloads.len(), 2, "{name}: {overloads:?}");
            for (kind, path) in [(Lvalue, "lvalue.cpp"), (Rvalue, "rvalue.cpp")] {
                let function = overloads
                    .iter()
                    .map(|&id| symbols.function(id))
                    .find(|f| symbols.explicit_params(f).unwrap().reference_kind(0) == Some(kind))
                    .unwrap_or_else(|| panic!("{name} is missing its {kind:?} overload"));
                assert!(function.is_defined, "{function:?}");
                assert!(symbols.files[function.file.0 as usize].path.ends_with(path));
            }
        }

        let (_, analysis) = analyze(&program);
        let caller = only_function(&program, "refs::call_incomplete");
        let edges: Vec<_> = analysis
            .call_edges
            .iter()
            .filter(|e| e.caller == caller)
            .collect();
        assert_eq!(edges.len(), 1, "{edges:?}");
        let callee = symbols.function(edges[0].callee);
        assert_eq!(callee.name, "refs::incomplete");
        assert!(!callee.is_defined, "{callee:?}");
        assert_eq!(edges[0].resolution, ResolutionKind::External);
        assert_eq!(
            symbols.explicit_params(callee).unwrap().reference_kind(0),
            Some(Lvalue)
        );
    }
}

#[test]
fn cpp_class_lvalue_keeps_the_chained_receiver_and_converting_overload() {
    let root = fixture("cpp_parameter_reference_identity");
    let program = build_program_with_jobs(&root, &PreprocessOptions::new(), 2).unwrap();
    let (_, analysis) = analyze(&program);
    assert_eq!(
        program
            .symbols
            .functions_named("refs::take_converted")
            .len(),
        2
    );
    for (caller, name) in [
        ("refs::call_chained", "refs::pick_result"),
        ("refs::call_conversion", "refs::take_converted"),
    ] {
        let caller = only_function(&program, caller);
        let targets: Vec<_> = analysis
            .call_edges
            .iter()
            .filter(|edge| edge.caller == caller)
            .map(|edge| program.symbols.function(edge.callee))
            .filter(|target| target.name == name)
            .collect();
        assert_eq!(targets.len(), 1, "{targets:?}");
        let reference = program
            .symbols
            .explicit_params(targets[0])
            .unwrap()
            .reference(0)
            .unwrap();
        // The conversion yields a pointer temporary, despite the source being an lvalue.
        assert_eq!(
            reference.kind,
            if name == "refs::pick_result" {
                Lvalue
            } else {
                Rvalue
            }
        );
        assert_eq!(
            reference.binds_class,
            name == "refs::pick_result",
            "{reference:?}"
        );
    }
    for caller in [
        "refs::call_chained",
        "refs::call_named_rvalue",
        "refs::call_local",
    ] {
        assert!(has_edge(
            &program,
            &analysis,
            caller,
            "refs::LvalueResult::Run",
            ResolutionKind::Direct
        ));
        assert!(!has_edge(
            &program,
            &analysis,
            caller,
            "refs::RvalueResult::Run",
            ResolutionKind::Direct
        ));
    }
}

#[test]
fn cpp_reference_overloads_do_not_share_default_arguments() {
    let root = fixture("cpp_parameter_reference_identity");
    let program = build_program_with_jobs(&root, &PreprocessOptions::new(), 2).unwrap();
    let (_, analysis) = analyze(&program);
    let caller = only_function(&program, "refs::call_default");
    let edges: Vec<_> = analysis
        .call_edges
        .iter()
        .filter(|e| e.caller == caller)
        .collect();
    assert_eq!(edges.len(), 2, "{edges:?}");
    assert!(has_edge(
        &program,
        &analysis,
        "refs::call_default",
        "refs::LvalueResult::Run",
        ResolutionKind::Direct
    ));
    let target = edges
        .iter()
        .map(|edge| program.symbols.function(edge.callee))
        .find(|target| target.name == "refs::pick_default")
        .unwrap();
    assert_eq!(target.explicit_arity, Some(1));
}

#[test]
fn cpp_class_temporaries_select_the_right_chained_receiver() {
    let root = fixture("cpp_parameter_reference_identity");
    let program = build_program_with_jobs(&root, &PreprocessOptions::new(), 2).unwrap();
    let (_, analysis) = analyze(&program);
    for caller in [
        "refs::call_temporary",
        "refs::call_constructed_temporary",
        "refs::call_xvalue",
    ] {
        assert!(
            has_edge(
                &program,
                &analysis,
                caller,
                "refs::RvalueResult::Run",
                ResolutionKind::Direct
            ),
            "{caller}"
        );
        assert!(
            !has_edge(
                &program,
                &analysis,
                caller,
                "refs::LvalueResult::Run",
                ResolutionKind::Direct
            ),
            "{caller}"
        );
    }
    let caller = only_function(&program, "refs::call_const_pick");
    let edges: Vec<_> = analysis
        .call_edges
        .iter()
        .filter(|edge| edge.caller == caller)
        .collect();
    assert_eq!(edges.len(), 1, "{edges:?}");
    let target = program.symbols.function(edges[0].callee);
    assert_eq!(target.name, "refs::const_pick");
    let reference = program
        .symbols
        .explicit_params(target)
        .unwrap()
        .reference(0)
        .unwrap();
    assert_eq!(reference.kind, Lvalue);
    assert!(!reference.rejects_rvalues, "{reference:?}");
}

#[test]
fn cpp_class_reference_alias_constrains_overload_selection() {
    let root = fixture("cpp_parameter_reference_identity");
    let program = build_program_with_jobs(&root, &PreprocessOptions::new(), 2).unwrap();
    let (_, analysis) = analyze(&program);
    for (suffix, receiver, kind) in [
        ("alias", "LvalueResult", Lvalue),
        ("named_rvalue_alias", "LvalueResult", Lvalue),
        ("grouped_alias", "LvalueResult", Lvalue),
        ("named_lvalue_alias", "RvalueResult", Rvalue),
        ("qualified_alias", "RvalueResult", Rvalue),
        ("const_alias", "RvalueResult", Lvalue),
    ] {
        let caller = format!("refs::call_{suffix}");
        assert!(
            has_edge(
                &program,
                &analysis,
                &caller,
                &format!("refs::{receiver}::Run"),
                ResolutionKind::Direct
            ),
            "{caller}"
        );
        let caller_id = only_function(&program, &caller);
        let picker = format!("refs::pick_{suffix}");
        let overloads = program.symbols.functions_named(&picker);
        assert_eq!(overloads.len(), 2, "{picker}");
        for id in overloads {
            let function = program.symbols.function(id);
            let reference = program
                .symbols
                .explicit_params(function)
                .unwrap()
                .reference(0);
            assert!(
                reference.is_some_and(|reference| reference.binds_class),
                "{picker}: {reference:?}"
            );
        }
        let targets: Vec<_> = analysis
            .call_edges
            .iter()
            .filter(|edge| edge.caller == caller_id)
            .map(|edge| program.symbols.function(edge.callee))
            .filter(|target| target.name == picker)
            .collect();
        assert_eq!(targets.len(), 1, "{caller}: {targets:?}");
        assert_eq!(
            program
                .symbols
                .explicit_params(targets[0])
                .unwrap()
                .reference_kind(0),
            Some(kind),
            "{caller}"
        );
    }
}

#[test]
fn cpp_member_pointer_cast_selects_the_declared_reference_kind() {
    let root = fixture("cpp_parameter_reference_identity");
    let program = build_program_with_jobs(&root, &PreprocessOptions::new(), 2).unwrap();
    let (_, analysis) = analyze(&program);
    for (name, kind) in [
        ("refs::call_rvalue_member", Rvalue),
        ("refs::call_lvalue_member", Lvalue),
    ] {
        let caller = only_function(&program, name);
        let edges: Vec<_> = analysis
            .call_edges
            .iter()
            .filter(|edge| edge.caller == caller)
            .collect();
        assert!(!edges.is_empty(), "{name}");
        for edge in edges {
            assert_eq!(edge.resolution, ResolutionKind::Indirect, "{name}");
            let target = program.symbols.function(edge.callee);
            assert_eq!(target.name, "refs::Handler::take", "{name}");
            assert_eq!(
                program
                    .symbols
                    .explicit_params(target)
                    .unwrap()
                    .reference_kind(0),
                Some(kind),
                "{name}: {target:?}"
            );
        }
    }
}

#[test]
fn cpp_template_parameter_hides_reference_alias() {
    let root = fixture("cpp_parameter_reference_identity");
    let program = build_program_with_jobs(&root, &PreprocessOptions::new(), 2).unwrap();
    let id = only_function(&program, "refs::forward_value");
    let function = program.symbols.function(id);
    assert!(function.is_defined, "{function:?}");
    assert_eq!(
        program
            .symbols
            .explicit_params(function)
            .unwrap()
            .reference_kind(0),
        Some(Rvalue)
    );
    let (_, analysis) = analyze(&program);
    assert!(has_edge(
        &program,
        &analysis,
        "refs::call_template",
        "refs::forward_value",
        ResolutionKind::Direct
    ));
}

#[test]
fn cpp_constructor_reference_selection_uses_the_original_argument() {
    let root = fixture("cpp_parameter_reference_identity");
    let program = build_program_with_jobs(&root, &PreprocessOptions::new(), 2).unwrap();
    let (_, analysis) = analyze(&program);
    let caller = only_function(&program, "refs::MoveDerived::MoveDerived");
    assert!(analysis.call_edges.iter().any(|edge| {
        let target = program.symbols.function(edge.callee);
        edge.caller == caller
            && edge.resolution == ResolutionKind::Direct
            && target.name == "refs::MoveBase::MoveBase"
            && program
                .symbols
                .explicit_params(target)
                .unwrap()
                .reference_kind(0)
                == Some(Rvalue)
    }));
}

#[test]
fn cpp_virtual_override_survives_dependent_reference_collapsing() {
    let root = fixture("cpp_parameter_reference_identity");
    let program = build_program_with_jobs(&root, &PreprocessOptions::new(), 2).unwrap();
    let (_, analysis) = analyze(&program);
    assert!(has_edge(
        &program,
        &analysis,
        "refs::call_virtual_pick",
        "refs::VirtualDerived::pick",
        ResolutionKind::Direct
    ));
    assert!(has_edge(
        &program,
        &analysis,
        "refs::call_virtual_fixed",
        "refs::VirtualBase::fixed",
        ResolutionKind::Direct
    ));
    assert!(!has_edge(
        &program,
        &analysis,
        "refs::call_virtual_fixed",
        "refs::VirtualDerived::fixed",
        ResolutionKind::Direct
    ));
}

#[test]
fn cpp_only_the_unary_standard_move_proves_an_xvalue() {
    let root = fixture("cpp_parameter_reference_identity");
    let program = build_program_with_jobs(&root, &PreprocessOptions::new(), 2).unwrap();
    let (_, analysis) = analyze(&program);
    for name in ["refs::lib::call_shadowed_move", "refs::call_move_algorithm"] {
        let caller = only_function(&program, name);
        assert!(
            analysis.call_edges.iter().any(|edge| {
                let target = program.symbols.function(edge.callee);
                edge.caller == caller
                    && target.name == "refs::pick_result"
                    && program
                        .symbols
                        .explicit_params(target)
                        .unwrap()
                        .reference_kind(0)
                        == Some(Lvalue)
            }),
            "{name}"
        );
    }
    assert!(has_edge(
        &program,
        &analysis,
        "refs::lib::call_global_move",
        "refs::RvalueResult::Run",
        ResolutionKind::Direct
    ));
}
