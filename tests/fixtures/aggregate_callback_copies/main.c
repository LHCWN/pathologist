struct ArrayTable { void (*run)(void); };
struct DesignatedTable { void (*run)(void); };

static void array_callback(void) {}
static void designated_callback(void) {}

void copy_into_array(void) {
    struct ArrayTable source = {array_callback};
    struct ArrayTable tables[] = {source};
    tables[0].run();
}

void copy_through_alias(void) {
    struct DesignatedTable source = {designated_callback};
    const struct DesignatedTable *alias = &source;
    struct DesignatedTable tables[1] = {[0] = *alias};
    tables[0].run();
}

static void from_c_field(void) {}
static void unrelated_c_field(void) {}
static void from_pointer_array(void) {}
static void from_statement_value(void) {}
static void from_assignment_value(void) {}
static void from_generic(void) {}
static void from_compound_array(void) {}
static void outer_callback(void) {}
static void inner_callback(void) {}

struct CFieldTable { void (*run)(void); };
struct PointerArrayTable { void (*run)(void); };
struct StatementValueTable { void (*run)(void); };
struct AssignmentValueTable { void (*run)(void); };
struct GenericTable { void (*run)(void); };
struct CompoundArrayTable { void (*run)(void); };
struct ShadowTable { void (*run)(void); };

void copy_c_field(void) {
    struct CFieldTable source = {from_c_field}, destination;
    struct CFieldTable unrelated = {unrelated_c_field};
    destination.run = source.run;
    destination.run();
}

void pointer_array(void) {
    struct PointerArrayTable source = {from_pointer_array};
    struct PointerArrayTable *aliases[] = {&source};
    aliases[0]->run();
}

void copy_statement_value(void) {
    struct StatementValueTable source = {from_statement_value};
    struct StatementValueTable destination = ({ source; });
    destination.run();
}

void copy_assignment_value(void) {
    struct AssignmentValueTable source = {from_assignment_value}, intermediate;
    struct AssignmentValueTable destination = intermediate = source;
    destination.run();
}

static void invoke_generic(struct GenericTable table) { table.run(); }
void copy_generic_selection(void) {
    struct GenericTable source = {from_generic};
    invoke_generic(_Generic(0, int: source));
}

struct GenericResultTable { void (*run)(void); };
static void from_generic_result(void) {}
static void unselected_generic_result(void) {}

void copy_generic_result(void) {
    struct GenericResultTable source = {from_generic_result};
    struct GenericResultTable other = {unselected_generic_result};
    struct GenericResultTable destination = _Generic(0, unsigned int: other, int: source);
    destination.run();
}

struct GenericIsolationTable { void (*run)(void); };
static void generic_first(void) {}
static void generic_second(void) {}

void unselected_generic_keeps_isolation(void) {
    typedef unsigned int Unsigned;
    struct GenericIsolationTable first = {generic_first}, second = {generic_second};
    (void)_Generic(0, int: 1, default: first);
    (void)_Generic((Unsigned)0, int: second, default: 1);
    first.run();
    second.run();
}

void copy_compound_array_element(void) {
    struct CompoundArrayTable source = {from_compound_array};
    struct CompoundArrayTable destination = (struct CompoundArrayTable[]){source}[0];
    destination.run();
}

void shadowed_c_tables(void) {
    struct ShadowTable table = {outer_callback};
    {
        struct ShadowTable table = {inner_callback};
        table.run();
    }
    table.run();
}
