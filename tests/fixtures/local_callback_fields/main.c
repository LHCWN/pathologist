typedef void (*Callback)(void);
struct Table { Callback run; };

static void alpha(void) {}
static void beta(void) {}
static void added(void) {}
static void registered(void) {}

void separate(void) {
    struct Table first = {alpha}, second = {beta};
    first.run();
    second.run();
}

void through_alias(void) {
    struct Table first = {alpha}, second = {beta};
    struct Table *address = &first;
    address->run = added;
    address->run();
    second.run();
}

extern void register_table(struct Table *);

void escapes(void) {
    struct Table object = {registered};
    register_table(&object);
    object.run();
}

static void invoke_parameter(struct Table *p) { p->run(); }

void pass_to_helper(void) {
    struct Table object = {registered};
    invoke_parameter(&object);
}
