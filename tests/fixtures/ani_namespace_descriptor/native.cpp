#include "builder.h"

using namespace arkts::ani_signature;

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

static int ANI_GetWithCallback(ani_env *, int, int, int) { return 0; }
static int ANI_GetWithPromise(ani_env *, int, int) { return 0; }
static int ANI_GetSync(ani_env *, int, int) { return 1; }
static int ANI_GetSyncWithUniqueId(ani_env *, int, int) { return 2; }

int RegisterDemo(ani_env *env)
{
    Namespace myNamespace = Builder::BuildNamespace("demo");
    std::string namespaceDescriptor = myNamespace.Descriptor();
    ani_namespace *ns;
    if (env->FindNamespace(namespaceDescriptor.c_str(), &ns) != 0) {
        return 1;
    }
    SignatureBuilder get_SignatureBuilder {};
    get_SignatureBuilder
        .AddClass("std.core.String")
        .AddClass("std.core.Function2")
        .AddClass("std.core.Options");
    std::string get_SignatureStr = get_SignatureBuilder.BuildSignatureDescriptor();
    std::string getWithPromise_SignatureStr =
        "C{std.core.String}"
        "C{std.core.Options}:";
    std::array methods = {
        ani_native_function { "get", get_SignatureStr.c_str(), reinterpret_cast<void *>(ANI_GetWithCallback) },
        ani_native_function { "get", getWithPromise_SignatureStr.c_str(), reinterpret_cast<void *>(ANI_GetWithPromise) },
        ani_native_function { "getSync", nullptr, reinterpret_cast<void *>(ANI_GetSync) },
        ani_native_function { "getSyncWithUniqueId", nullptr, reinterpret_cast<void *>(ANI_GetSyncWithUniqueId) },
    };
    return env->Namespace_BindNativeFunctions(ns, methods.data(), methods.size());
}
