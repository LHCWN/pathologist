namespace std {}

namespace custom {
struct Tag {};
struct Job {
    void operator()() const {}
};
Job bind(void (*callback)(), Tag tag);
}

void AdlTarget() {}
void via_adl() {
    using namespace std;
    custom::Tag tag;
    auto job = bind(AdlTarget, tag);
    job();
}

void MissingBindTarget() {}
void missing_bind_declaration() {
    using namespace std;
    auto job = bind(MissingBindTarget);
    job();
}

void ExplicitBindTarget() {}
void explicit_bind_import() {
    using std::bind;
    auto job = bind(ExplicitBindTarget);
    job();
}
