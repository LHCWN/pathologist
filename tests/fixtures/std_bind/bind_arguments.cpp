#include "callbacks.h"

void DerefHit() {}
void ReadBoundCallback(Callback callback) { callback(); }
void ReadBoundReference(Callback& callback) { callback(); }
struct BindArgumentWorker {
    void run(Callback callback) { callback(); }
};

void bind_dereferenced_callback(Callback* slot) {
    auto job = std::bind(ReadBoundCallback, *slot);
    job();
}
void bind_dereferenced_reference(Callback* slot) {
    auto job = std::bind(ReadBoundReference, *slot);
    job();
}
void bind_member_with_dereferenced_callback(Callback* slot) {
    BindArgumentWorker worker;
    auto job = std::bind(&BindArgumentWorker::run, &worker, *slot);
    job();
}
using BoundReader = void (*)(Callback);
void bind_dereferenced_target_and_callback(BoundReader* target, Callback* slot) {
    auto job = std::bind(*target, *slot);
    job();
}
void pass_slots() {
    Callback callback = DerefHit;
    BoundReader target = ReadBoundCallback;
    bind_dereferenced_callback(&callback);
    bind_dereferenced_reference(&callback);
    bind_member_with_dereferenced_callback(&callback);
    bind_dereferenced_target_and_callback(&target, &callback);
}

extern "C" void* memset(void*, int, decltype(sizeof(0)));
void bind_clear() {
    int payload;
    auto job = std::bind(memset, &payload, 0, sizeof(payload));
    job();
}

void ForwardBoundAddress(void (*callback)(void*), void* address);
void ReceiveBoundAddress(void* address) {}
void bind_forwarded_address() {
    int payload;
    auto job = std::bind(ForwardBoundAddress, ReceiveBoundAddress, &payload);
    job();
}

struct BindFieldSource { void* member; };
struct BindFieldDestination { void* member; };
int bind_alias_payload;
void BindAlias(void* dst, void* src);
void bind_precise_member_address() {
    BindFieldSource source;
    BindFieldDestination destination;
    source.member = &bind_alias_payload;
    auto job = std::bind(BindAlias, &destination.member, &source.member);
    job();
}
void bind_fallback_member_address() {
    BindFieldSource source;
    void* slots[2];
    source.member = &bind_alias_payload;
    auto job = std::bind(BindAlias, &slots[1], &source.member);
    job();
}
