namespace std {
    template<typename T> struct array {
        T slot;
        const T *data() const { return &slot; }
        unsigned size() const { return 1; }
    };
    template<typename T> array(T) -> array<T>;
}

struct ani_class;
struct ani_module;
struct ani_native_function { const char *name; const char *signature; void *address; };
struct ani_env {
    int FindModule(const char *, ani_module **);
    int FindClass(const char *, ani_class **);
    int Module_BindNativeFunctions(ani_module *, const ani_native_function *, unsigned);
    int Class_BindStaticNativeMethods(ani_class *, const ani_native_function *, unsigned);
};
struct Table {
    ani_native_function slot;
    const ani_native_function *data() const { return &slot; }
    unsigned size() const { return 1; }
};
static int DisplayName(int value) { return value; }
static long NativeTestFunc(long value) { return value; }
void Register(ani_env *env) {
    ani_class *klass;
    env->FindClass("std.core.Intl.DisplayNames", &klass);
    const auto methods = std::array {ani_native_function{"ofNative", "i:" "i", reinterpret_cast<void *>(DisplayName)}};
    env->Class_BindStaticNativeMethods(klass, methods.data(), methods.size());
    ani_module *module;
    env->FindModule("std.core.Intl", &module);
    const Table functions = {ani_native_function{"nativeTestFunction", "l:l", reinterpret_cast<void *>(NativeTestFunc)}};
    env->Module_BindNativeFunctions(module, functions.data(), functions.size());
}

using napi_env = void *;
using napi_value = void *;
using napi_callback_info = void *;
using napi_callback = napi_value (*)(napi_env, napi_callback_info);
struct napi_property_descriptor {
    const char *utf8name;
    void *name;
    napi_callback method;
    void *getter, *setter, *value;
    int flags;
    void *data;
};
extern "C" int napi_define_properties(napi_env, napi_value, unsigned, const napi_property_descriptor *);
static napi_value CreateRuntimeViaAni(napi_env, napi_callback_info) { return nullptr; }
static napi_value Init(napi_env env, napi_value exports) {
    const std::array desc = {
        napi_property_descriptor{"createRuntime", 0, CreateRuntimeViaAni, 0, 0, 0, 0, 0}
    };
    napi_define_properties(env, exports, desc.size(), desc.data());
    return exports;
}
extern "C" napi_value napi_register_module_v1(napi_env env, napi_value exports) {
    return Init(env, exports);
}
