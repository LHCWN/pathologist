/// Source language of an indexed file or symbol.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
pub enum Language {
    C,
    #[default]
    Cpp,
    JavaScript,
    TypeScript,
    ArkTs,
}

impl Language {
    pub fn is_ecma(self) -> bool {
        matches!(
            self,
            Language::JavaScript | Language::TypeScript | Language::ArkTs
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Language::C => "c",
            Language::Cpp => "cpp",
            Language::JavaScript => "javascript",
            Language::TypeScript => "typescript",
            Language::ArkTs => "arkts",
        }
    }
}
