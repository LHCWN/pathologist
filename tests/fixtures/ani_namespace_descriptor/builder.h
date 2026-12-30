#ifndef ANI_SIGNATURE_BUILDER_H
#define ANI_SIGNATURE_BUILDER_H

namespace std {
class string {
public:
    const char *c_str() const;
};
class string_view {
public:
    string_view(const char *);
};
} // namespace std

namespace arkts::ani_signature {
class Namespace {
public:
    std::string Descriptor() const;
};
class Builder {
public:
    static Namespace BuildNamespace(std::string_view fullName);
};
class SignatureBuilder {
public:
    SignatureBuilder();
    SignatureBuilder &AddClass(std::string_view fullName);
    std::string BuildSignatureDescriptor();
};
} // namespace arkts::ani_signature

#endif
