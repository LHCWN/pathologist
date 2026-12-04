#include "api.hpp"

namespace std { template<class T> T &&move(T &value); }

namespace refs {
using Alias = Item &;

void pick(Alias &&value) {}
void pick_pointer(int *&value) {}
void Handler::take(Item &value) {}

void incomplete(Item &);
void call_incomplete(Item &value) { incomplete(value); }

LvalueResult *pick_result(Item &) { static LvalueResult result; return &result; }
void call_chained(Item &value) { pick_result(value)->Run(); }
void call_named_rvalue(Item &&value) { pick_result(value)->Run(); }
void call_local() { Item value; pick_result(value)->Run(); }
void call_temporary() { pick_result(Item{})->Run(); }
void call_constructed_temporary() { pick_result(Item())->Run(); }
void call_xvalue(Item &value) { pick_result(static_cast<Item &&>(value))->Run(); }

void const_pick(const Item &) {}
void const_pick(Item &) {}
void call_const_pick() { const_pick(Item{}); }

LvalueResult *pick_default(Item &) { return nullptr; }
RvalueResult *pick_default(Item &, int) { return nullptr; }
RvalueResult *pick_default(Item &&, int = 0) { return nullptr; }
void call_default(Item &value) { pick_default(value)->Run(); }

using ItemRvalue = Item &&;
LvalueResult *pick_alias(Item &) { return nullptr; }
RvalueResult *pick_alias(ItemRvalue) { return nullptr; }
void call_alias(Item &value) { pick_alias(value)->Run(); }

LvalueResult *pick_named_rvalue_alias(Item &) { return nullptr; }
RvalueResult *pick_named_rvalue_alias(ItemRvalue value) { return nullptr; }
void call_named_rvalue_alias(Item &value) { pick_named_rvalue_alias(value)->Run(); }

LvalueResult *pick_grouped_alias(Item &) { return nullptr; }
RvalueResult *pick_grouped_alias(ItemRvalue (value) = Item{}) { return nullptr; }
void call_grouped_alias(Item &value) { pick_grouped_alias(value)->Run(); }

LvalueResult *pick_named_lvalue_alias(Alias value) { return nullptr; }
RvalueResult *pick_named_lvalue_alias(Item &&) { return nullptr; }
void call_named_lvalue_alias() { pick_named_lvalue_alias(Item{})->Run(); }

LvalueResult *pick_qualified_alias(const Alias value) { return nullptr; }
RvalueResult *pick_qualified_alias(Item &&) { return nullptr; }
void call_qualified_alias() { pick_qualified_alias(Item{})->Run(); }

using ConstItemRef = const Item &;
LvalueResult *pick_const_alias(Item &) { return nullptr; }
RvalueResult *pick_const_alias(ConstItemRef value) { return nullptr; }
void call_const_alias() { pick_const_alias(Item{})->Run(); }

void call_rvalue_member(Handler &handler) {
    auto member = static_cast<void (Handler::*)(Item &&)>(&Handler::take);
    (handler.*member)(Item{});
}
using LvalueMember = void (Handler::*)(Item &);
void call_lvalue_member(Handler &handler, Item &value) {
    auto member = static_cast<LvalueMember>(&Handler::take);
    (handler.*member)(value);
}

using T = int &;
template<class T> void forward_value(T &&);
template<class U> void forward_value(U &&value) {}
void call_template() { forward_value(0); }

struct Convertible { operator Convertible *(); };
using Converted = Convertible *;
using ConvertedRvalue = Converted &&;
void take_converted(ConvertedRvalue value) {}
void take_converted(Convertible &&) {}
void call_conversion(Convertible &value) { take_converted(value); }

struct MoveBase {
    MoveBase(const MoveBase &) {}
    MoveBase(MoveBase &&) {}
};
struct MoveDerived : MoveBase {
    MoveDerived(MoveBase &&value) : MoveBase(std::move(value)) {}
};
}
