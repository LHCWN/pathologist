struct Exports {
    static Exports *GetInstance();
    void AddMethod(const char *, const char *, void *);
    std::vector<std::string> GetModules();
    const std::vector<std::pair<std::string, void *>> &GetMethods(const std::string &module);
    std::map<std::string, std::vector<std::pair<std::string, void *>>> implementations_;
};

Exports *Exports::GetInstance()
{
    static Exports *instance = nullptr;
    if (instance == nullptr) {
        instance = new Exports();
    }
    return instance;
}

void Exports::AddMethod(const char *module, const char *name, void *impl)
{
    auto it = implementations_.find(module);
    if (it == implementations_.end()) {
        it = implementations_.insert(std::make_pair(module, std::vector<std::pair<std::string, void *>>())).first;
    }
    it->second.emplace_back(std::make_pair(name, impl));
}

const std::vector<std::pair<std::string, void *>> &Exports::GetMethods(const std::string &module)
{
    auto it = implementations_.find(module);
    return it->second;
}

std::vector<std::string> Exports::GetModules()
{
    std::vector<std::string> result;
    for (auto &it : implementations_) {
        result.push_back(it.first);
    }
    return result;
}

static std::map<std::string, std::string> g_moduleClasses = {{"ExportsKey", "@demo.generated.Worker.Worker"}};

static std::string GetModuleClass(const std::string &module)
{
    auto moduleClass = g_moduleClasses.find(module);
    if (moduleClass != g_moduleClasses.end()) {
        return moduleClass->second;
    }
    return "";
}

struct ani_native_function {
    const char *name;
    const char *signature;
    void *pointer;
};
using ani_class = void *;
struct ani_env {
    int FindClass(const char *, ani_class *);
    int Class_BindNativeMethods(ani_class, const ani_native_function *, unsigned long);
};
enum { ANI_OK };

static bool RegisterNativeMethods(ani_env *env, ani_class cls, const std::vector<std::pair<std::string, void *>> &impls)
{
    std::vector<ani_native_function> methods;
    methods.reserve(impls.size());
    for (const auto &[name, impl] : impls) {
        ani_native_function method;
        method.name = name.c_str();
        method.pointer = impl;
        method.signature = nullptr;
        methods.push_back(method);
    }
    return env->Class_BindNativeMethods(cls, methods.data(), methods.size()) == ANI_OK;
}

static bool RegisterModules(ani_env *env)
{
    Exports *inst = Exports::GetInstance();
    for (const auto &module : inst->GetModules()) {
        std::string moduleClass = GetModuleClass(module);
        if (moduleClass.empty()) { return false; }
        ani_class cls = nullptr;
        env->FindClass(moduleClass.c_str(), &cls);
        if (cls == nullptr) { return false; }
        if (!RegisterNativeMethods(env, cls, inst->GetMethods(module))) { return false; }
    }
    return true;
}

extern "C" int ANI_Constructor(ani_env *env)
{
    if (!RegisterModules(env)) { return 1; }
    return ANI_OK;
}
