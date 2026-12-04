#pragma once

namespace refs {
struct Item {};

void pick(Item &);
void pick(Item &&);
void pick_pointer(int *&);
void pick_pointer(int *&&);

struct Handler {
    void take(Item &);
    void take(Item &&);
};

struct LvalueResult { void Run() {} };
struct RvalueResult { void Run() {} };
LvalueResult *pick_result(Item &);
RvalueResult *pick_result(Item &&);
}
