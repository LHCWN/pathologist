#include "api.hpp"

namespace refs {
void pick(Item &&value) {}
void pick_pointer(int *&&value) {}
void Handler::take(Item &&value) {}

void incomplete(Item &&value) {}
RvalueResult *pick_result(Item &&) { static RvalueResult result; return &result; }
}
