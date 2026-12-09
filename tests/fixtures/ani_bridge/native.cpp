// Minimal ANI declarations so the demo can be indexed without an SDK.
struct ani_namespace;
struct ani_native_function {
    const char *name;
    const char *signature;
    void *address;
};

struct ani_env {
    int FindNamespace(const char *name, ani_namespace **result);
    int Namespace_BindNativeFunctions(ani_namespace *owner,
        const ani_native_function *entries, unsigned count);
};

struct NativeTable {
    ani_native_function item;

    const ani_native_function *data() const { return &item; }
    unsigned size() const { return 1; }
};

static int adjust(int value) { return value + 1; }

static int Echo(ani_env *, int value) {
    return adjust(value);
}

int RegisterDemo(ani_env *env) {
    ani_namespace *ns = nullptr;
    if (env->FindNamespace("demo", &ns) != 0) {
        return 1;
    }
    NativeTable functions = {
        ani_native_function{"nativeEcho", "i:i", reinterpret_cast<void *>(Echo)},
    };
    return env->Namespace_BindNativeFunctions(ns, functions.data(), functions.size());
}
