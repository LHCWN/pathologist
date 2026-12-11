#include <initializer_list>

struct HeapTable { void (*run)(); };
struct LocalTable { void (*run)(); };
struct ParenTable { void (*run)(); };
struct TemporaryTable { void (*run)(); };
struct TemporaryInitTable { void (*run)(); };
struct ResultTable { void (*run)(); };

static void heap_callback() {}
static void local_callback() {}
static void paren_callback() {}
static void temporary_callback() {}
static void temporary_initializer_callback() {}
static void result_callback() {}

static void invoke_heap_copy(HeapTable *table) { table->run(); }

void copy_into_heap() {
    HeapTable source = {heap_callback};
    invoke_heap_copy(new HeapTable{source});
}

void copy_into_local() {
    LocalTable source = {local_callback};
    LocalTable destination{source};
    destination.run();
}

void copy_with_parentheses() {
    ParenTable source = {paren_callback};
    ParenTable destination(source);
    destination.run();
}

static void invoke_temporary(TemporaryTable table) { table.run(); }

void copy_into_temporary() {
    TemporaryTable source = {temporary_callback};
    invoke_temporary(TemporaryTable{source});
}

void copy_through_temporary() {
    TemporaryInitTable source = {temporary_initializer_callback};
    TemporaryInitTable destination = TemporaryInitTable{source};
    destination.run();
}

static ResultTable make_table() {
    ResultTable source = {result_callback};
    return source;
}

void copy_call_result() {
    ResultTable destination{make_table()};
    destination.run();
}

struct ArgumentTable { void (*run)(); };
struct ReturnTable { void (*run)(); };
struct AssignmentTable { void (*run)(); };
struct AliasedAssignmentTable { void (*run)(); };
struct CaptureTable { void (*run)(); };
struct TypedCaptureTable { void (*run)(); };
struct ExceptionTable { void (*run)(); };
struct StatementTable { void (*run)(); };

static void argument_callback() {}
static void return_callback() {}
static void assignment_callback() {}
static void aliased_assignment_callback() {}
static void capture_callback() {}
static void typed_capture_callback() {}
static void exception_callback() {}
static void statement_callback() {}

static void invoke_braced_argument(ArgumentTable table) { table.run(); }
static void invoke_braced_return(ReturnTable table) { table.run(); }
static void invoke_capture(CaptureTable table) { table.run(); }
static void invoke_typed_capture(TypedCaptureTable table) { table.run(); }
static void invoke_statement_result(StatementTable table) { table.run(); }

void copy_braced_argument() {
    ArgumentTable source = {argument_callback};
    invoke_braced_argument({source});
}

static ReturnTable make_braced_return() {
    ReturnTable source = {return_callback};
    return {source};
}

void copy_braced_return() {
    invoke_braced_return(make_braced_return());
}

extern void expose_assignment_source(AssignmentTable *);

void copy_braced_assignment() {
    AssignmentTable source = {assignment_callback};
    expose_assignment_source(&source);
    AssignmentTable destination;
    destination = {source};
    destination.run();
}

void copy_braced_assignment_through_alias() {
    AliasedAssignmentTable source = {aliased_assignment_callback};
    AliasedAssignmentTable destination;
    AliasedAssignmentTable *alias = &destination;
    *alias = {source};
    destination.run();
}

void copy_braced_capture() {
    CaptureTable source = {capture_callback};
    [copy{source}] { invoke_capture(copy); }();
}

void copy_typed_capture() {
    TypedCaptureTable source = {typed_capture_callback};
    [copy = TypedCaptureTable{source}] { invoke_typed_capture(copy); }();
}

void copy_through_exception() {
    ExceptionTable source = {exception_callback};
    try {
        throw source;
    } catch (const ExceptionTable &caught) {
        caught.run();
    }
}

void copy_through_statement_expression() {
    invoke_statement_result(({
        StatementTable source = {statement_callback};
        source;
    }));
}

struct FieldTable { void (*run)(); };
struct MemberPointerTable { void (*run)(); };
struct PointerTable { void (*run)(); };
struct DereferenceTable { void (*run)(); };
struct ReboundTable { void (*run)(); };
struct FieldArgumentTable { void (*run)(); };
struct ConditionalTable { void (*run)(); };
struct ValueCatchTable { void (*run)(); };
struct RangeTable { void (*run)(); };

static void from_cpp_field() {}
static void unrelated_cpp_field() {}
static void from_member_pointer() {}
static void from_pointer_braces() {}
static void from_dereference() {}
static void before_rebinding() {}
static void after_rebinding() {}
static void from_field_argument() {}
static void from_conditional_store() {}
static void from_value_catch() {}
static void from_braced_range() {}

void copy_cpp_field() {
    FieldTable source{from_cpp_field}, destination;
    FieldTable unrelated{unrelated_cpp_field};
    destination.run = source.run;
    destination.run();
}

void call_member_pointer() {
    MemberPointerTable source{from_member_pointer};
    auto field = &MemberPointerTable::run;
    (source.*field)();
}

void pointer_braces() {
    PointerTable source{from_pointer_braces};
    PointerTable *alias{&source};
    alias->run();
}

static DereferenceTable *get_pointer(DereferenceTable *p) { return p; }
void copy_call_dereference() {
    DereferenceTable source{from_dereference};
    DereferenceTable destination{*get_pointer(&source)};
    destination.run();
}

void rebind_pointer() {
    ReboundTable first{before_rebinding}, second{after_rebinding};
    ReboundTable *alias = &first;
    alias = {&second};
    alias->run();
}

static void invoke_field_argument(FieldArgumentTable table) { table.run(); }
void pass_field_in_braces() {
    FieldArgumentTable source{from_field_argument};
    invoke_field_argument({source.run});
}

void copy_into_conditional(bool choice) {
    ConditionalTable source{from_conditional_store}, first, second;
    (choice ? first : second) = {source};
    first.run();
    second.run();
}

void catch_by_value() {
    ValueCatchTable source{from_value_catch};
    try {
        throw source;
    } catch (ValueCatchTable caught) {
        caught.run();
    }
}

void copy_braced_range() {
    RangeTable table{from_braced_range};
    for (RangeTable table : {table}) {
        table.run();
    }
}

struct ParenHeapTable { void (*run)(); };
struct ParenTemporaryTable { void (*run)(); };
struct IteratorTable { void (*run)(); };
struct ConditionalMemberTable { void (*run)(); };
struct DeducedFieldTable { void (*run)(); };

static void from_paren_heap() {}
static void from_paren_temporary() {}
static void from_iterator_range() {}
static void from_first_receiver() {}
static void from_second_receiver() {}
static void from_deduced_field_pointer() {}
static void unrelated_deduced_field_pointer() {}

void call_paren_heap() {
    ParenHeapTable source{from_paren_heap};
    auto *copy = new ParenHeapTable(source.run);
    copy->run();
}

static void invoke_paren_temporary(ParenTemporaryTable table) { table.run(); }
void pass_paren_temporary() {
    ParenTemporaryTable source{from_paren_temporary};
    invoke_paren_temporary(ParenTemporaryTable(source.run));
}

struct IteratorRange {
    IteratorTable *start;
    IteratorTable *begin() { return start; }
    IteratorTable *end() { return start + 1; }
};

void copy_iterator_range() {
    IteratorTable source{from_iterator_range};
    IteratorRange range;
    range.start = &source;
    for (IteratorTable table : range) {
        table.run();
    }
}

void call_conditional_member_pointer(bool pick) {
    ConditionalMemberTable first{from_first_receiver}, second{from_second_receiver};
    auto field = &ConditionalMemberTable::run;
    ((pick ? first : second).*field)();
}

void store_deduced_field_pointer() {
    DeducedFieldTable source{from_deduced_field_pointer}, destination;
    DeducedFieldTable unrelated{unrelated_deduced_field_pointer};
    auto pointer = &source.run;
    destination.run = *pointer;
    destination.run();
}

struct ParenLocalTable { void (*run)(); };
struct StaticCastTable { void (*run)(); };
struct CStyleCastTable { void (*run)(); };
struct ConditionalSubscriptTable { void (*run)(); };

static void from_paren_local() {}
static void from_static_cast() {}
static void from_c_style_cast() {}
static void from_first_subscript() {}
static void from_second_subscript() {}

void call_paren_local() {
    ParenLocalTable source{from_paren_local};
    ParenLocalTable destination(source.run);
    destination.run();
}

static void invoke_static_cast(StaticCastTable table) { table.run(); }
void pass_static_cast() {
    StaticCastTable source{from_static_cast};
    invoke_static_cast(static_cast<StaticCastTable>(source.run));
}

static void invoke_c_style_cast(CStyleCastTable table) { table.run(); }
void pass_c_style_cast() {
    CStyleCastTable source{from_c_style_cast};
    invoke_c_style_cast((CStyleCastTable)source.run);
}

struct UnaryLocalTable { void (*run)(); };
struct UnaryCastTable { void (*run)(); };
struct DiscardedCastTable { void (*run)(); };

static void from_unary_local() {}
static void from_unary_cast() {}
static void from_first_discarded_cast() {}
static void from_second_discarded_cast() {}

void call_unary_local() {
    UnaryLocalTable source{from_unary_local};
    UnaryLocalTable destination(+source.run);
    destination.run();
}

static void invoke_unary_cast(UnaryCastTable table) { table.run(); }
void pass_unary_cast() {
    UnaryCastTable source{from_unary_cast};
    invoke_unary_cast(static_cast<UnaryCastTable>(+source.run));
}

void discard_aggregate_casts() {
    DiscardedCastTable first{from_first_discarded_cast}, second{from_second_discarded_cast};
    (void)(static_cast<DiscardedCastTable>(first.run));
    static_cast<void>((DiscardedCastTable)second.run);
    static_cast<DiscardedCastTable>(second.run);
    first.run();
    second.run();
}

void call_conditional_subscript(bool pick) {
    ConditionalSubscriptTable first{from_first_subscript}, second{from_second_subscript};
    auto *p = &first, *q = &second;
    ConditionalSubscriptTable destination{(pick ? p : q)[0]};
    destination.run();
}
