using Callback = void (*)();

struct Api {
    Callback run;
};

static void copied_callback() {}
static void first_callback() {}
static void second_callback() {}

void separate_cpp() {
    Api first = {first_callback}, second = {second_callback};
    first.run();
    second.run();
}

static void invoke_copy(Api *api) { api->run(); }

void copy_callback_table() {
    Api source = {copied_callback};
    source.run();
    invoke_copy(new Api(source));
}
