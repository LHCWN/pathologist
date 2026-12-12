// Minimal NAPI definitions for the standalone linking demo.
using napi_env = void *;
using napi_value = void *;
using napi_callback_info = void *;
using napi_callback = napi_value (*)(napi_env, napi_callback_info);

struct napi_property_descriptor {
    const char *utf8name;
    napi_value name;
    napi_callback method;
    napi_callback getter;
    napi_callback setter;
    napi_value value;
    int attributes;
    void *data;
};

struct napi_module {
    int nm_version;
    napi_value (*nm_register_func)(napi_env, napi_value);
    const char *nm_modname;
};

void napi_module_register(napi_module *);
int napi_define_properties(napi_env, napi_value, unsigned, const napi_property_descriptor *);

#define DECLARE_NAPI_FUNCTION(name, callback) {name, nullptr, callback, nullptr, nullptr, nullptr, 0, nullptr}

namespace demo {
static napi_value Adjust(napi_value value) { return value; }
static napi_value Echo(napi_env env, napi_callback_info) { return Adjust(env); }
static napi_value Ping(napi_env env, napi_callback_info) { return env; }

static void RegisterExtra(napi_env env, napi_value exports)
{
    const napi_property_descriptor extra[] = {
        {.utf8name = "ping", .method = Ping},
        {.utf8name = "neverPublished", .method = Echo},
    };
    napi_define_properties(env, exports, 1, extra);
}

static napi_value Init(napi_env env, napi_value exports)
{
    const napi_property_descriptor methods[] = {
        DECLARE_NAPI_FUNCTION("echo", Echo),
    };
    napi_define_properties(env, exports, sizeof(methods) / sizeof(methods[0]), methods);
    RegisterExtra(env, exports);
    return exports;
}

static napi_module module = {
    .nm_version = 1,
    .nm_register_func = Init,
    .nm_modname = "trace_demo",
};

extern "C" __attribute__((constructor)) void RegisterDemo()
{
    napi_module_register(&module);
}
}
