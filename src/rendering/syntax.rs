//! Small, dependency-free syntax highlighting shared by the native reader and
//! the HTML/PDF writers.
//!
//! The highlighter is deliberately a lexer rather than a rewriter. Every emitted
//! span is a byte range into the original source, so callers can add color while
//! preserving fenced code exactly. Unknown languages produce no spans and the
//! original code is still rendered verbatim. Work is linear in the source size.

use std::ops::Range;

/// A semantic class that all three renderers can theme independently.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum TokenKind {
    Keyword,
    Type,
    Function,
    String,
    Number,
    Comment,
    Operator,
    Punctuation,
    Property,
    Attribute,
    Tag,
    Builtin,
    Literal,
    Meta,
    Inserted,
    Deleted,
}

impl TokenKind {
    /// Class name compatible with the highlight.js stylesheet vocabulary.
    pub(crate) fn css_class(self) -> &'static str {
        match self {
            Self::Keyword => "hljs-keyword",
            Self::Type => "hljs-type",
            Self::Function => "hljs-title",
            Self::String => "hljs-string",
            Self::Number => "hljs-number",
            Self::Comment => "hljs-comment",
            Self::Operator => "hljs-operator",
            Self::Punctuation => "hljs-punctuation",
            Self::Property => "hljs-attr",
            Self::Attribute => "hljs-attr",
            Self::Tag => "hljs-tag",
            Self::Builtin => "hljs-built_in",
            Self::Literal => "hljs-literal",
            Self::Meta => "hljs-meta",
            Self::Inserted => "hljs-addition",
            Self::Deleted => "hljs-deletion",
        }
    }

    /// Shared light-theme colors. PDF converts these to device RGB and the
    /// reader uses them as GPUI HSLA values.
    pub(crate) fn color(self) -> u32 {
        match self {
            Self::Keyword => 0x943f73,
            Self::Type => 0x8a5a12,
            Self::Function => 0x2d609e,
            Self::String => 0x39734a,
            Self::Number => 0x9a521e,
            Self::Comment => 0x748179,
            Self::Operator => 0x7b4c82,
            Self::Punctuation => 0x5d665f,
            Self::Property => 0x28717b,
            Self::Attribute => 0x8a5a12,
            Self::Tag => 0x943f73,
            Self::Builtin => 0x245f9b,
            Self::Literal => 0x9a521e,
            Self::Meta => 0x6b5d45,
            Self::Inserted => 0x39734a,
            Self::Deleted => 0xa0473f,
        }
    }
}

/// A colored byte range in the original code source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodeSpan {
    pub range: Range<usize>,
    pub kind: TokenKind,
}

/// A presentation name for the fence's language token. Keep unfamiliar names
/// and dialects as authored instead of replacing them with a lexer family.
pub(crate) fn code_language_name(language: &str) -> &str {
    match language.to_ascii_lowercase().as_str() {
        "go" | "golang" => "Go",
        "js" | "javascript" => "JavaScript",
        "ts" | "typescript" => "TypeScript",
        "py" | "python" | "python3" => "Python",
        "rs" | "rust" => "Rust",
        "cpp" | "c++" => "C++",
        "cs" | "c#" | "csharp" => "C#",
        "md" | "markdown" => "Markdown",
        "c" => "C",
        "css" => "CSS",
        "scss" => "SCSS",
        "html" => "HTML",
        "json" => "JSON",
        "jsonc" => "JSONC",
        "php" => "PHP",
        "sql" => "SQL",
        "svg" => "SVG",
        "toml" => "TOML",
        "xml" => "XML",
        "yaml" | "yml" => "YAML",
        _ => language,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Language {
    Rust,
    JavaScript,
    TypeScript,
    Python,
    Go,
    C,
    Cpp,
    Java,
    CSharp,
    Shell,
    Sql,
    Json,
    Yaml,
    Toml,
    Html,
    Css,
    Markdown,
    Diff,
    Ruby,
    Php,
    Swift,
    Kotlin,
    Lua,
    R,
    Dart,
    Dockerfile,
    Ini,
}

impl Language {
    fn from_info(info: &str) -> Option<Self> {
        let info = info
            .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        Some(match info.as_str() {
            "rust" | "rs" => Self::Rust,
            "js" | "javascript" | "jsx" | "mjs" | "cjs" | "node" => Self::JavaScript,
            "ts" | "typescript" | "tsx" => Self::TypeScript,
            "py" | "python" | "python3" => Self::Python,
            "go" | "golang" => Self::Go,
            "c" | "h" => Self::C,
            "cpp" | "c++" | "cc" | "cxx" | "hpp" | "hxx" => Self::Cpp,
            "java" => Self::Java,
            "cs" | "c#" | "csharp" => Self::CSharp,
            "sh" | "bash" | "zsh" | "shell" | "console" | "shell-session" => Self::Shell,
            "sql" | "postgres" | "postgresql" | "sqlite" => Self::Sql,
            "json" | "jsonc" => Self::Json,
            "yaml" | "yml" => Self::Yaml,
            "toml" => Self::Toml,
            "html" | "htm" | "xml" | "svg" | "xhtml" => Self::Html,
            "css" | "scss" | "sass" | "less" => Self::Css,
            "md" | "markdown" | "commonmark" => Self::Markdown,
            "diff" | "patch" => Self::Diff,
            "rb" | "ruby" => Self::Ruby,
            "php" => Self::Php,
            "swift" => Self::Swift,
            "kt" | "kotlin" => Self::Kotlin,
            "lua" => Self::Lua,
            "r" => Self::R,
            "dart" => Self::Dart,
            "dockerfile" | "docker" => Self::Dockerfile,
            "ini" | "cfg" | "conf" | "properties" => Self::Ini,
            _ => return None,
        })
    }

    fn line_comment(self) -> Option<&'static str> {
        match self {
            Self::Rust
            | Self::JavaScript
            | Self::TypeScript
            | Self::Go
            | Self::C
            | Self::Cpp
            | Self::Java
            | Self::CSharp
            | Self::Swift
            | Self::Kotlin
            | Self::Dart => Some("//"),
            Self::Php => Some("//"),
            Self::Python
            | Self::Ruby
            | Self::Shell
            | Self::R
            | Self::Yaml
            | Self::Toml
            | Self::Dockerfile
            | Self::Ini => Some("#"),
            Self::Sql => Some("--"),
            Self::Lua => Some("--"),
            Self::Json | Self::Html | Self::Css | Self::Markdown | Self::Diff => None,
        }
    }

    fn supports_block_comments(self) -> bool {
        matches!(
            self,
            Self::Rust
                | Self::JavaScript
                | Self::TypeScript
                | Self::Go
                | Self::C
                | Self::Cpp
                | Self::Java
                | Self::CSharp
                | Self::Css
                | Self::Sql
                | Self::Php
                | Self::Swift
                | Self::Kotlin
                | Self::Dart
        )
    }

    fn is_literal(self, word: &str) -> bool {
        match word {
            "true" | "false" | "null" | "nil" | "None" | "NoneType" | "undefined" | "nullptr"
            | "NaN" | "Infinity" | "iota" => true,
            "True" | "False" if self == Self::Python => true,
            "yes" | "no" | "on" | "off" if matches!(self, Self::Yaml | Self::Toml) => true,
            _ => matches!(self, Self::Yaml | Self::Toml) && matches!(word, "~" | "Null"),
        }
    }

    fn keyword(self, word: &str) -> bool {
        match self {
            Self::Rust => matches!(
                word,
                "as" | "async"
                    | "await"
                    | "break"
                    | "const"
                    | "continue"
                    | "crate"
                    | "dyn"
                    | "else"
                    | "enum"
                    | "extern"
                    | "fn"
                    | "for"
                    | "if"
                    | "impl"
                    | "in"
                    | "let"
                    | "loop"
                    | "match"
                    | "mod"
                    | "move"
                    | "mut"
                    | "pub"
                    | "ref"
                    | "return"
                    | "static"
                    | "struct"
                    | "super"
                    | "trait"
                    | "unsafe"
                    | "use"
                    | "where"
                    | "self"
                    | "while"
                    | "union"
                    | "macro_rules"
            ),
            Self::JavaScript | Self::TypeScript => matches!(
                word,
                "as" | "async"
                    | "await"
                    | "break"
                    | "case"
                    | "catch"
                    | "class"
                    | "const"
                    | "continue"
                    | "debugger"
                    | "default"
                    | "delete"
                    | "do"
                    | "else"
                    | "export"
                    | "extends"
                    | "finally"
                    | "for"
                    | "from"
                    | "function"
                    | "get"
                    | "if"
                    | "import"
                    | "in"
                    | "instanceof"
                    | "let"
                    | "new"
                    | "of"
                    | "return"
                    | "set"
                    | "static"
                    | "super"
                    | "switch"
                    | "this"
                    | "throw"
                    | "try"
                    | "typeof"
                    | "var"
                    | "void"
                    | "while"
                    | "with"
                    | "yield"
                    | "implements"
                    | "interface"
                    | "namespace"
                    | "type"
                    | "declare"
                    | "readonly"
                    | "abstract"
                    | "keyof"
                    | "infer"
                    | "satisfies"
                    | "unknown"
                    | "never"
                    | "any"
            ),
            Self::Python => matches!(
                word,
                "and"
                    | "as"
                    | "assert"
                    | "async"
                    | "await"
                    | "break"
                    | "class"
                    | "continue"
                    | "def"
                    | "del"
                    | "elif"
                    | "else"
                    | "except"
                    | "finally"
                    | "for"
                    | "from"
                    | "global"
                    | "if"
                    | "import"
                    | "in"
                    | "is"
                    | "lambda"
                    | "match"
                    | "case"
                    | "nonlocal"
                    | "not"
                    | "or"
                    | "pass"
                    | "raise"
                    | "return"
                    | "try"
                    | "while"
                    | "with"
                    | "yield"
            ),
            Self::Go => matches!(
                word,
                "break"
                    | "case"
                    | "chan"
                    | "const"
                    | "continue"
                    | "default"
                    | "defer"
                    | "else"
                    | "fallthrough"
                    | "for"
                    | "func"
                    | "go"
                    | "goto"
                    | "if"
                    | "import"
                    | "interface"
                    | "map"
                    | "package"
                    | "range"
                    | "return"
                    | "select"
                    | "struct"
                    | "switch"
                    | "type"
                    | "var"
            ),
            Self::C => matches!(
                word,
                "auto"
                    | "break"
                    | "case"
                    | "const"
                    | "continue"
                    | "default"
                    | "do"
                    | "else"
                    | "enum"
                    | "extern"
                    | "for"
                    | "goto"
                    | "if"
                    | "inline"
                    | "register"
                    | "restrict"
                    | "return"
                    | "sizeof"
                    | "static"
                    | "struct"
                    | "switch"
                    | "typedef"
                    | "union"
                    | "volatile"
                    | "while"
                    | "_Alignas"
                    | "_Atomic"
                    | "_Generic"
                    | "_Noreturn"
                    | "_Static_assert"
                    | "_Thread_local"
            ),
            Self::Cpp => matches!(
                word,
                "alignas"
                    | "alignof"
                    | "and"
                    | "asm"
                    | "auto"
                    | "break"
                    | "case"
                    | "catch"
                    | "class"
                    | "concept"
                    | "const"
                    | "consteval"
                    | "constexpr"
                    | "constinit"
                    | "const_cast"
                    | "continue"
                    | "co_await"
                    | "co_return"
                    | "co_yield"
                    | "decltype"
                    | "default"
                    | "delete"
                    | "do"
                    | "dynamic_cast"
                    | "else"
                    | "enum"
                    | "explicit"
                    | "export"
                    | "extern"
                    | "false"
                    | "for"
                    | "friend"
                    | "goto"
                    | "if"
                    | "inline"
                    | "mutable"
                    | "namespace"
                    | "new"
                    | "noexcept"
                    | "not"
                    | "nullptr"
                    | "operator"
                    | "or"
                    | "private"
                    | "protected"
                    | "public"
                    | "register"
                    | "reinterpret_cast"
                    | "requires"
                    | "return"
                    | "sizeof"
                    | "static"
                    | "static_assert"
                    | "static_cast"
                    | "struct"
                    | "switch"
                    | "template"
                    | "this"
                    | "thread_local"
                    | "throw"
                    | "true"
                    | "try"
                    | "typedef"
                    | "typeid"
                    | "typename"
                    | "union"
                    | "using"
                    | "virtual"
                    | "void"
                    | "volatile"
                    | "while"
            ),
            Self::Java => matches!(
                word,
                "abstract"
                    | "assert"
                    | "break"
                    | "case"
                    | "catch"
                    | "class"
                    | "const"
                    | "continue"
                    | "default"
                    | "do"
                    | "else"
                    | "enum"
                    | "extends"
                    | "final"
                    | "finally"
                    | "for"
                    | "goto"
                    | "if"
                    | "implements"
                    | "import"
                    | "instanceof"
                    | "interface"
                    | "native"
                    | "new"
                    | "package"
                    | "private"
                    | "protected"
                    | "public"
                    | "record"
                    | "return"
                    | "sealed"
                    | "static"
                    | "strictfp"
                    | "super"
                    | "switch"
                    | "synchronized"
                    | "this"
                    | "throw"
                    | "throws"
                    | "transient"
                    | "try"
                    | "var"
                    | "volatile"
                    | "while"
                    | "yield"
            ),
            Self::CSharp => matches!(
                word,
                "abstract"
                    | "as"
                    | "async"
                    | "await"
                    | "base"
                    | "break"
                    | "case"
                    | "catch"
                    | "checked"
                    | "class"
                    | "const"
                    | "continue"
                    | "default"
                    | "delegate"
                    | "do"
                    | "else"
                    | "enum"
                    | "event"
                    | "explicit"
                    | "extern"
                    | "finally"
                    | "fixed"
                    | "for"
                    | "foreach"
                    | "goto"
                    | "if"
                    | "implicit"
                    | "in"
                    | "interface"
                    | "internal"
                    | "is"
                    | "lock"
                    | "namespace"
                    | "new"
                    | "operator"
                    | "out"
                    | "override"
                    | "params"
                    | "private"
                    | "protected"
                    | "public"
                    | "readonly"
                    | "record"
                    | "ref"
                    | "return"
                    | "sealed"
                    | "sizeof"
                    | "stackalloc"
                    | "static"
                    | "struct"
                    | "switch"
                    | "this"
                    | "throw"
                    | "try"
                    | "typeof"
                    | "unchecked"
                    | "unsafe"
                    | "using"
                    | "virtual"
                    | "volatile"
                    | "while"
                    | "with"
                    | "yield"
            ),
            Self::Shell => matches!(
                word,
                "case"
                    | "do"
                    | "done"
                    | "elif"
                    | "else"
                    | "esac"
                    | "fi"
                    | "for"
                    | "function"
                    | "if"
                    | "in"
                    | "select"
                    | "then"
                    | "time"
                    | "until"
                    | "while"
                    | "export"
                    | "local"
                    | "readonly"
                    | "declare"
                    | "return"
                    | "break"
                    | "continue"
            ),
            Self::Sql => matches!(
                word,
                "add"
                    | "all"
                    | "alter"
                    | "and"
                    | "any"
                    | "as"
                    | "asc"
                    | "begin"
                    | "between"
                    | "by"
                    | "case"
                    | "check"
                    | "column"
                    | "commit"
                    | "constraint"
                    | "create"
                    | "cross"
                    | "database"
                    | "default"
                    | "delete"
                    | "desc"
                    | "distinct"
                    | "drop"
                    | "else"
                    | "end"
                    | "exists"
                    | "foreign"
                    | "from"
                    | "full"
                    | "group"
                    | "having"
                    | "in"
                    | "index"
                    | "inner"
                    | "insert"
                    | "into"
                    | "is"
                    | "join"
                    | "key"
                    | "left"
                    | "like"
                    | "limit"
                    | "not"
                    | "null"
                    | "offset"
                    | "on"
                    | "or"
                    | "order"
                    | "outer"
                    | "primary"
                    | "references"
                    | "right"
                    | "rollback"
                    | "select"
                    | "set"
                    | "table"
                    | "then"
                    | "transaction"
                    | "union"
                    | "unique"
                    | "update"
                    | "using"
                    | "values"
                    | "view"
                    | "when"
                    | "where"
                    | "with"
            ),
            Self::Yaml | Self::Toml | Self::Json => false,
            Self::Html | Self::Css => false,
            Self::Markdown => false,
            Self::Diff => false,
            Self::Ruby => matches!(
                word,
                "alias"
                    | "and"
                    | "begin"
                    | "break"
                    | "case"
                    | "class"
                    | "def"
                    | "defined"
                    | "do"
                    | "else"
                    | "elsif"
                    | "end"
                    | "ensure"
                    | "false"
                    | "for"
                    | "if"
                    | "in"
                    | "module"
                    | "next"
                    | "nil"
                    | "not"
                    | "or"
                    | "redo"
                    | "rescue"
                    | "retry"
                    | "return"
                    | "self"
                    | "super"
                    | "then"
                    | "true"
                    | "undef"
                    | "unless"
                    | "until"
                    | "when"
                    | "while"
                    | "yield"
            ),
            Self::Php => matches!(
                word,
                "abstract"
                    | "and"
                    | "array"
                    | "as"
                    | "break"
                    | "callable"
                    | "case"
                    | "catch"
                    | "class"
                    | "clone"
                    | "const"
                    | "continue"
                    | "declare"
                    | "default"
                    | "do"
                    | "echo"
                    | "else"
                    | "elseif"
                    | "empty"
                    | "enddeclare"
                    | "endfor"
                    | "endforeach"
                    | "endif"
                    | "endswitch"
                    | "endwhile"
                    | "enum"
                    | "eval"
                    | "exit"
                    | "extends"
                    | "final"
                    | "finally"
                    | "fn"
                    | "for"
                    | "foreach"
                    | "function"
                    | "global"
                    | "goto"
                    | "if"
                    | "implements"
                    | "include"
                    | "include_once"
                    | "instanceof"
                    | "insteadof"
                    | "interface"
                    | "isset"
                    | "list"
                    | "match"
                    | "namespace"
                    | "new"
                    | "or"
                    | "print"
                    | "private"
                    | "protected"
                    | "public"
                    | "readonly"
                    | "require"
                    | "require_once"
                    | "return"
                    | "static"
                    | "switch"
                    | "throw"
                    | "trait"
                    | "try"
                    | "unset"
                    | "use"
                    | "var"
                    | "while"
                    | "xor"
                    | "yield"
            ),
            Self::Swift => matches!(
                word,
                "associatedtype"
                    | "class"
                    | "deinit"
                    | "enum"
                    | "extension"
                    | "fileprivate"
                    | "func"
                    | "import"
                    | "init"
                    | "inout"
                    | "internal"
                    | "let"
                    | "operator"
                    | "private"
                    | "protocol"
                    | "public"
                    | "rethrows"
                    | "static"
                    | "struct"
                    | "subscript"
                    | "typealias"
                    | "var"
                    | "break"
                    | "case"
                    | "catch"
                    | "continue"
                    | "default"
                    | "defer"
                    | "do"
                    | "else"
                    | "fallthrough"
                    | "for"
                    | "guard"
                    | "if"
                    | "in"
                    | "repeat"
                    | "return"
                    | "switch"
                    | "throw"
                    | "try"
                    | "where"
                    | "while"
                    | "as"
                    | "await"
                    | "is"
                    | "nil"
                    | "self"
                    | "super"
            ),
            Self::Kotlin => matches!(
                word,
                "as" | "break"
                    | "class"
                    | "continue"
                    | "do"
                    | "else"
                    | "false"
                    | "for"
                    | "fun"
                    | "if"
                    | "in"
                    | "interface"
                    | "is"
                    | "null"
                    | "object"
                    | "package"
                    | "return"
                    | "super"
                    | "this"
                    | "throw"
                    | "true"
                    | "try"
                    | "typealias"
                    | "typeof"
                    | "val"
                    | "var"
                    | "when"
                    | "while"
                    | "by"
                    | "catch"
                    | "constructor"
                    | "delegate"
                    | "dynamic"
                    | "field"
                    | "file"
                    | "finally"
                    | "get"
                    | "import"
                    | "init"
                    | "param"
                    | "property"
                    | "receiver"
                    | "set"
                    | "setparam"
                    | "where"
                    | "actual"
                    | "abstract"
                    | "annotation"
                    | "companion"
                    | "const"
                    | "crossinline"
                    | "data"
                    | "enum"
                    | "expect"
                    | "external"
                    | "final"
                    | "infix"
                    | "inline"
                    | "inner"
                    | "internal"
                    | "lateinit"
                    | "noinline"
                    | "open"
                    | "operator"
                    | "out"
                    | "override"
                    | "private"
                    | "protected"
                    | "public"
                    | "reified"
                    | "sealed"
                    | "suspend"
                    | "tailrec"
                    | "vararg"
            ),
            Self::Lua => matches!(
                word,
                "and"
                    | "break"
                    | "do"
                    | "else"
                    | "elseif"
                    | "end"
                    | "false"
                    | "for"
                    | "function"
                    | "goto"
                    | "if"
                    | "in"
                    | "local"
                    | "nil"
                    | "not"
                    | "or"
                    | "repeat"
                    | "return"
                    | "then"
                    | "true"
                    | "until"
                    | "while"
            ),
            Self::R => matches!(
                word,
                "break"
                    | "else"
                    | "for"
                    | "function"
                    | "if"
                    | "in"
                    | "next"
                    | "repeat"
                    | "return"
                    | "while"
                    | "TRUE"
                    | "FALSE"
                    | "NULL"
                    | "Inf"
                    | "NaN"
                    | "NA"
            ),
            Self::Dart => matches!(
                word,
                "abstract"
                    | "as"
                    | "assert"
                    | "async"
                    | "await"
                    | "break"
                    | "case"
                    | "catch"
                    | "class"
                    | "const"
                    | "continue"
                    | "covariant"
                    | "default"
                    | "deferred"
                    | "do"
                    | "dynamic"
                    | "else"
                    | "enum"
                    | "export"
                    | "extends"
                    | "extension"
                    | "external"
                    | "factory"
                    | "false"
                    | "final"
                    | "finally"
                    | "for"
                    | "Function"
                    | "get"
                    | "hide"
                    | "if"
                    | "implements"
                    | "import"
                    | "in"
                    | "interface"
                    | "is"
                    | "late"
                    | "library"
                    | "mixin"
                    | "new"
                    | "null"
                    | "on"
                    | "operator"
                    | "part"
                    | "required"
                    | "rethrow"
                    | "return"
                    | "sealed"
                    | "set"
                    | "show"
                    | "static"
                    | "super"
                    | "switch"
                    | "sync"
                    | "this"
                    | "throw"
                    | "true"
                    | "try"
                    | "typedef"
                    | "var"
                    | "void"
                    | "when"
                    | "while"
                    | "with"
                    | "yield"
            ),
            Self::Dockerfile => matches!(
                word,
                "FROM"
                    | "RUN"
                    | "CMD"
                    | "LABEL"
                    | "MAINTAINER"
                    | "EXPOSE"
                    | "ENV"
                    | "ADD"
                    | "COPY"
                    | "ENTRYPOINT"
                    | "VOLUME"
                    | "USER"
                    | "WORKDIR"
                    | "ARG"
                    | "ONBUILD"
                    | "STOPSIGNAL"
                    | "HEALTHCHECK"
                    | "SHELL"
            ),
            Self::Ini => false,
        }
    }

    fn is_type(self, word: &str) -> bool {
        match word {
            "String" | "str" | "bool" | "i8" | "i16" | "i32" | "i64" | "i128" | "isize" | "u8"
            | "u16" | "u32" | "u64" | "u128" | "usize" | "f32" | "f64" | "char" | "Vec"
            | "Option" | "Result" | "Box" | "Rc" | "Arc" | "HashMap" | "HashSet"
                if matches!(
                    self,
                    Self::Rust
                        | Self::Java
                        | Self::CSharp
                        | Self::Kotlin
                        | Self::Swift
                        | Self::Dart
                ) =>
            {
                true
            }
            "int" | "float" | "double" | "long" | "short" | "byte" | "boolean" | "unsigned"
            | "signed"
                if !matches!(self, Self::Python | Self::Ruby | Self::Shell | Self::Lua) =>
            {
                true
            }
            "number" | "string" | "boolean" | "object" | "symbol" | "bigint"
                if matches!(self, Self::TypeScript) =>
            {
                true
            }
            "byte" | "rune" | "error" | "any" if matches!(self, Self::Go) => true,
            "byte" | "sbyte" | "short" | "ushort" | "uint" | "ulong" | "decimal" | "object"
                if matches!(self, Self::CSharp) =>
            {
                true
            }
            _ => false,
        }
    }

    fn is_builtin(self, word: &str) -> bool {
        match self {
            Self::Python => matches!(
                word,
                "abs"
                    | "all"
                    | "any"
                    | "bool"
                    | "bytes"
                    | "callable"
                    | "chr"
                    | "classmethod"
                    | "dict"
                    | "dir"
                    | "enumerate"
                    | "eval"
                    | "filter"
                    | "float"
                    | "format"
                    | "frozenset"
                    | "getattr"
                    | "hasattr"
                    | "hash"
                    | "help"
                    | "hex"
                    | "id"
                    | "input"
                    | "int"
                    | "isinstance"
                    | "issubclass"
                    | "iter"
                    | "len"
                    | "list"
                    | "map"
                    | "max"
                    | "min"
                    | "next"
                    | "object"
                    | "oct"
                    | "open"
                    | "ord"
                    | "pow"
                    | "print"
                    | "property"
                    | "range"
                    | "repr"
                    | "reversed"
                    | "round"
                    | "set"
                    | "setattr"
                    | "slice"
                    | "sorted"
                    | "staticmethod"
                    | "str"
                    | "sum"
                    | "super"
                    | "tuple"
                    | "type"
                    | "zip"
                    | "self"
                    | "cls"
                    | "Exception"
                    | "ValueError"
                    | "TypeError"
                    | "KeyError"
                    | "RuntimeError"
            ),
            Self::JavaScript | Self::TypeScript => matches!(
                word,
                "Array"
                    | "Boolean"
                    | "Date"
                    | "Error"
                    | "JSON"
                    | "Map"
                    | "Math"
                    | "Number"
                    | "Object"
                    | "Promise"
                    | "RegExp"
                    | "Set"
                    | "String"
                    | "Symbol"
                    | "console"
                    | "document"
                    | "globalThis"
                    | "window"
                    | "require"
                    | "module"
                    | "process"
                    | "setTimeout"
                    | "clearTimeout"
            ),
            Self::Rust => matches!(
                word,
                "Some"
                    | "None"
                    | "Ok"
                    | "Err"
                    | "println"
                    | "print"
                    | "format"
                    | "vec"
                    | "panic"
                    | "assert"
                    | "assert_eq"
                    | "todo"
                    | "unimplemented"
            ),
            Self::Go => matches!(
                word,
                "append"
                    | "cap"
                    | "clear"
                    | "close"
                    | "complex"
                    | "copy"
                    | "delete"
                    | "imag"
                    | "len"
                    | "make"
                    | "max"
                    | "min"
                    | "new"
                    | "panic"
                    | "print"
                    | "println"
                    | "real"
                    | "recover"
            ),
            Self::C | Self::Cpp => matches!(
                word,
                "printf"
                    | "fprintf"
                    | "sprintf"
                    | "malloc"
                    | "calloc"
                    | "realloc"
                    | "free"
                    | "memcpy"
                    | "memset"
                    | "stdout"
                    | "stderr"
                    | "stdin"
            ),
            Self::Ruby => matches!(
                word,
                "puts"
                    | "print"
                    | "p"
                    | "require"
                    | "require_relative"
                    | "attr_reader"
                    | "attr_writer"
                    | "attr_accessor"
                    | "include"
                    | "extend"
                    | "raise"
            ),
            Self::Shell => matches!(
                word,
                "echo"
                    | "printf"
                    | "cd"
                    | "pwd"
                    | "read"
                    | "test"
                    | "true"
                    | "false"
                    | "source"
                    | "alias"
                    | "unalias"
                    | "set"
                    | "unset"
                    | "shift"
                    | "trap"
                    | "command"
                    | "builtin"
                    | "type"
                    | "exec"
                    | "exit"
                    | "eval"
            ),
            _ => false,
        }
    }
}

/// Highlight `source` for a fenced-code language name. Spans cover only colored
/// ranges, never overlap, and always index the original UTF-8 string.
pub(crate) fn highlight(language: Option<&str>, source: &str) -> Vec<CodeSpan> {
    if source.is_empty() {
        return Vec::new();
    }
    let Some(language) = language.and_then(Language::from_info) else {
        return Vec::new();
    };
    match language {
        Language::Html => highlight_html(source),
        Language::Css => highlight_css(source),
        Language::Json => highlight_json(source),
        Language::Yaml => highlight_yaml(source),
        Language::Toml => highlight_toml(source),
        Language::Markdown => highlight_markdown(source),
        Language::Diff => highlight_diff(source),
        Language::Ini => highlight_ini(source),
        _ => highlight_generic(language, source),
    }
}

struct Highlighter<'a> {
    source: &'a str,
    bytes: &'a [u8],
    at: usize,
    language: Language,
    spans: Vec<CodeSpan>,
}

impl<'a> Highlighter<'a> {
    fn new(language: Language, source: &'a str) -> Self {
        Self {
            source,
            bytes: source.as_bytes(),
            at: 0,
            language,
            spans: Vec::new(),
        }
    }

    fn push(&mut self, start: usize, end: usize, kind: TokenKind) {
        if start >= end {
            return;
        }
        if let Some(last) = self.spans.last_mut()
            && last.range.end == start
            && last.kind == kind
        {
            last.range.end = end;
            return;
        }
        self.spans.push(CodeSpan {
            range: start..end,
            kind,
        });
    }

    fn starts(&self, text: &str) -> bool {
        self.bytes[self.at..].starts_with(text.as_bytes())
    }

    fn run(&mut self) {
        while self.at < self.bytes.len() {
            let b = self.bytes[self.at];
            if b.is_ascii_whitespace() {
                self.at += 1;
                continue;
            }
            if self.comment() || self.string() {
                continue;
            }
            if b == b'#' && matches!(self.language, Language::C | Language::Cpp) {
                let end = self.line_end(self.at);
                self.push(self.at, end, TokenKind::Meta);
                self.at = end;
                continue;
            }
            if b.is_ascii_digit() || (b == b'.' && self.peek(1).is_some_and(|b| b.is_ascii_digit()))
            {
                let end = self.number(self.at);
                self.push(self.at, end, TokenKind::Number);
                self.at = end;
                continue;
            }
            if is_identifier_start(b) {
                let start = self.at;
                self.at += 1;
                while self.at < self.bytes.len() && is_identifier_continue(self.bytes[self.at]) {
                    self.at += 1;
                }
                let word = &self.source[start..self.at];
                let mut kind = if self.language.is_literal(word) {
                    TokenKind::Literal
                } else if self.language.keyword(word) {
                    TokenKind::Keyword
                } else if self.language.is_type(word) {
                    TokenKind::Type
                } else if self.language.is_builtin(word) {
                    TokenKind::Builtin
                } else {
                    TokenKind::Punctuation
                };
                if kind == TokenKind::Punctuation {
                    if self.previous_nonspace(self.at) == Some(b'.') {
                        kind = TokenKind::Property;
                    } else if self.next_nonspace(self.at) == Some(b'(') {
                        kind = TokenKind::Function;
                    } else if word.chars().next().is_some_and(char::is_uppercase)
                        && matches!(
                            self.language,
                            Language::C
                                | Language::Cpp
                                | Language::Java
                                | Language::CSharp
                                | Language::Swift
                                | Language::Kotlin
                                | Language::Dart
                        )
                    {
                        kind = TokenKind::Type;
                    }
                }
                if kind != TokenKind::Punctuation {
                    self.push(start, self.at, kind);
                }
                continue;
            }
            let start = self.at;
            self.at += 1;
            if is_operator_byte(b) {
                while self.at < self.bytes.len() && is_operator_byte(self.bytes[self.at]) {
                    self.at += 1;
                }
                self.push(start, self.at, TokenKind::Operator);
            }
        }
    }

    fn comment(&mut self) -> bool {
        if self.language == Language::Lua && self.starts("--[[") {
            let end = self
                .source
                .get(self.at + 4..)
                .and_then(|rest| rest.find("]]"))
                .map(|end| self.at + 4 + end + 2)
                .unwrap_or(self.source.len());
            self.push(self.at, end, TokenKind::Comment);
            self.at = end;
            return true;
        }
        if self.language.supports_block_comments() && self.starts("/*") {
            let end = self
                .source
                .get(self.at + 2..)
                .and_then(|rest| rest.find("*/"))
                .map(|end| self.at + 2 + end + 2)
                .unwrap_or(self.source.len());
            self.push(self.at, end, TokenKind::Comment);
            self.at = end;
            return true;
        }
        let Some(marker) = self.language.line_comment() else {
            return false;
        };
        if !self.starts(marker) {
            return false;
        }
        if marker == "#" && self.at > 0 {
            let previous = self.bytes[self.at - 1];
            if matches!(previous, b'$' | b'{' | b'\\') {
                return false;
            }
        }
        let end = self.line_end(self.at);
        self.push(self.at, end, TokenKind::Comment);
        self.at = end;
        true
    }

    fn string(&mut self) -> bool {
        if self.language == Language::Rust {
            let prefix = self.rust_raw_prefix(self.at);
            if let Some(end) = prefix {
                self.push(self.at, end, TokenKind::String);
                self.at = end;
                return true;
            }
        }
        if self.language == Language::Python {
            for quote in ["\"\"\"", "'''"] {
                if self.starts(quote) {
                    let end = self.delimited_multiline(self.at + 3, quote.as_bytes());
                    self.push(self.at, end, TokenKind::String);
                    self.at = end;
                    return true;
                }
            }
        }
        if self.language == Language::Lua && self.starts("[[") {
            let end = self
                .source
                .get(self.at + 2..)
                .and_then(|rest| rest.find("]]"))
                .map(|end| self.at + 2 + end + 2)
                .unwrap_or(self.source.len());
            self.push(self.at, end, TokenKind::String);
            self.at = end;
            return true;
        }
        let quote = self.bytes[self.at];
        if !matches!(quote, b'"' | b'\'' | b'`') {
            return false;
        }
        if self.language == Language::Rust && quote == b'\'' {
            let end = self.delimited(self.at + 1, b"'");
            if end > self.at + 2 && self.bytes.get(end - 1) == Some(&b'\'') {
                self.push(self.at, end, TokenKind::String);
                self.at = end;
                return true;
            }
            self.push(self.at, self.at + 1, TokenKind::Punctuation);
            self.at += 1;
            return true;
        }
        let allow_newline = quote == b'`';
        let end = if allow_newline {
            self.delimited_multiline(self.at + 1, b"`")
        } else {
            self.delimited(self.at + 1, &[quote])
        };
        self.push(self.at, end, TokenKind::String);
        self.at = end;
        true
    }

    fn rust_raw_prefix(&self, start: usize) -> Option<usize> {
        let mut at = start;
        if self.bytes.get(at) == Some(&b'b') {
            at += 1;
        }
        if self.bytes.get(at) != Some(&b'r') {
            return None;
        }
        at += 1;
        while self.bytes.get(at) == Some(&b'#') {
            at += 1;
        }
        if self.bytes.get(at) != Some(&b'"') {
            return None;
        }
        let hashes = at - start - if self.bytes[start] == b'b' { 2 } else { 1 };
        let mut closing = String::from("\"");
        closing.extend(std::iter::repeat_n('#', hashes));
        let end = self
            .source
            .get(at + 1..)
            .and_then(|rest| rest.find(&closing))
            .map(|end| at + 1 + end + closing.len())
            .unwrap_or(self.source.len());
        Some(end)
    }

    fn delimited(&self, start: usize, terminator: &[u8]) -> usize {
        let mut at = start;
        while at < self.bytes.len() {
            if self.bytes[at] == b'\\' {
                at = (at + 2).min(self.bytes.len());
                continue;
            }
            if self.bytes[at..].starts_with(terminator) {
                return at + terminator.len();
            }
            if self.bytes[at] == b'\n' {
                return at;
            }
            at += 1;
        }
        self.source.len()
    }

    fn delimited_multiline(&self, start: usize, terminator: &[u8]) -> usize {
        let mut at = start;
        while at < self.bytes.len() {
            if self.bytes[at] == b'\\' {
                at = (at + 2).min(self.bytes.len());
                continue;
            }
            if self.bytes[at..].starts_with(terminator) {
                return at + terminator.len();
            }
            at += 1;
        }
        self.source.len()
    }

    fn number(&self, start: usize) -> usize {
        let mut at = start;
        while at < self.bytes.len() {
            let b = self.bytes[at];
            if b.is_ascii_alphanumeric() || b == b'_' {
                at += 1;
                continue;
            }
            if b == b'.' {
                if self.bytes.get(at + 1) == Some(&b'.') {
                    break;
                }
                at += 1;
                continue;
            }
            if matches!(b, b'+' | b'-')
                && at > start
                && matches!(self.bytes[at - 1], b'e' | b'E' | b'p' | b'P')
            {
                at += 1;
                continue;
            }
            break;
        }
        at
    }

    fn next_nonspace(&self, mut at: usize) -> Option<u8> {
        while at < self.bytes.len() {
            if !self.bytes[at].is_ascii_whitespace() {
                return Some(self.bytes[at]);
            }
            at += 1;
        }
        None
    }

    fn previous_nonspace(&self, mut at: usize) -> Option<u8> {
        while at > 0 {
            at -= 1;
            if !self.bytes[at].is_ascii_whitespace() {
                return Some(self.bytes[at]);
            }
        }
        None
    }

    fn line_end(&self, mut at: usize) -> usize {
        while at < self.bytes.len() && self.bytes[at] != b'\n' {
            at += 1;
        }
        at
    }

    fn peek(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.at + offset).copied()
    }
}

fn highlight_generic(language: Language, source: &str) -> Vec<CodeSpan> {
    let mut highlighter = Highlighter::new(language, source);
    highlighter.run();
    highlighter.spans
}

fn scan_quoted(source: &str, start: usize, quote: u8, multiline: bool) -> usize {
    let bytes = source.as_bytes();
    let mut at = start + 1;
    while at < bytes.len() {
        if bytes[at] == b'\\' {
            at = (at + 2).min(bytes.len());
            continue;
        }
        if bytes[at] == quote {
            return at + 1;
        }
        if bytes[at] == b'\n' && !multiline {
            return at;
        }
        at += 1;
    }
    bytes.len()
}

fn scan_identifier(source: &str, start: usize) -> usize {
    let bytes = source.as_bytes();
    let mut at = start + 1;
    while at < bytes.len() && is_identifier_continue(bytes[at]) {
        at += 1;
    }
    at
}

fn scan_number(source: &str, start: usize) -> usize {
    let bytes = source.as_bytes();
    let mut at = start;
    while at < bytes.len() {
        let b = bytes[at];
        if b.is_ascii_alphanumeric() || b == b'_' {
            at += 1;
        } else if b == b'.' && bytes.get(at + 1) != Some(&b'.') {
            at += 1;
        } else if matches!(b, b'+' | b'-')
            && at > start
            && matches!(bytes[at - 1], b'e' | b'E' | b'p' | b'P')
        {
            at += 1;
        } else {
            break;
        }
    }
    at
}

fn is_identifier_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || matches!(byte, b'_' | b'$' | b'@')
}

fn is_identifier_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$' | b'-')
}

fn is_operator_byte(byte: u8) -> bool {
    matches!(
        byte,
        b'+' | b'-'
            | b'*'
            | b'/'
            | b'%'
            | b'='
            | b'!'
            | b'<'
            | b'>'
            | b'&'
            | b'|'
            | b'^'
            | b'~'
            | b'?'
            | b':'
    )
}

fn push_span(spans: &mut Vec<CodeSpan>, start: usize, end: usize, kind: TokenKind) {
    if start >= end {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.range.end == start
        && last.kind == kind
    {
        last.range.end = end;
        return;
    }
    spans.push(CodeSpan {
        range: start..end,
        kind,
    });
}

fn highlight_html(source: &str) -> Vec<CodeSpan> {
    let bytes = source.as_bytes();
    let mut spans = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if source[at..].starts_with("<!--") {
            let end = source[at + 4..]
                .find("-->")
                .map(|end| at + 4 + end + 3)
                .unwrap_or(bytes.len());
            push_span(&mut spans, at, end, TokenKind::Comment);
            at = end;
            continue;
        }
        if source[at..].starts_with("<!") || source[at..].starts_with("<?") {
            let end = source[at..]
                .find('>')
                .map(|end| at + end + 1)
                .unwrap_or(bytes.len());
            push_span(&mut spans, at, end, TokenKind::Meta);
            at = end;
            continue;
        }
        if bytes[at] == b'<' {
            let end = html_tag(source, at, &mut spans);
            at = end.max(at + 1);
            continue;
        }
        at += 1;
    }
    spans
}

fn html_tag(source: &str, start: usize, spans: &mut Vec<CodeSpan>) -> usize {
    let bytes = source.as_bytes();
    let mut at = start + 1;
    push_span(spans, start, at, TokenKind::Punctuation);
    if bytes.get(at) == Some(&b'/') {
        push_span(spans, at, at + 1, TokenKind::Punctuation);
        at += 1;
    }
    while bytes.get(at).is_some_and(|b| b.is_ascii_whitespace()) {
        at += 1;
    }
    let name_start = at;
    while bytes
        .get(at)
        .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.'))
    {
        at += 1;
    }
    push_span(spans, name_start, at, TokenKind::Tag);
    while at < bytes.len() {
        if bytes[at].is_ascii_whitespace() {
            at += 1;
            continue;
        }
        if bytes[at] == b'>' {
            push_span(spans, at, at + 1, TokenKind::Punctuation);
            return at + 1;
        }
        if bytes[at] == b'/' {
            push_span(spans, at, at + 1, TokenKind::Punctuation);
            at += 1;
            continue;
        }
        if matches!(bytes[at], b'"' | b'\'') {
            let end = scan_quoted(source, at, bytes[at], true);
            push_span(spans, at, end, TokenKind::String);
            at = end;
            continue;
        }
        if bytes[at] == b'=' {
            push_span(spans, at, at + 1, TokenKind::Operator);
            at += 1;
            continue;
        }
        let attr_start = at;
        while at < bytes.len()
            && !bytes[at].is_ascii_whitespace()
            && !matches!(bytes[at], b'=' | b'>' | b'/')
        {
            at += 1;
        }
        push_span(spans, attr_start, at, TokenKind::Attribute);
    }
    bytes.len()
}

fn highlight_css(source: &str) -> Vec<CodeSpan> {
    let bytes = source.as_bytes();
    let mut spans = Vec::new();
    let mut at = 0;
    let mut in_block = false;
    let mut expect_property = false;
    let mut in_value = false;
    while at < bytes.len() {
        let b = bytes[at];
        if b.is_ascii_whitespace() {
            at += 1;
            continue;
        }
        if source[at..].starts_with("/*") {
            let end = source[at + 2..]
                .find("*/")
                .map(|end| at + 2 + end + 2)
                .unwrap_or(bytes.len());
            push_span(&mut spans, at, end, TokenKind::Comment);
            at = end;
            continue;
        }
        if matches!(b, b'"' | b'\'') {
            let end = scan_quoted(source, at, b, false);
            push_span(&mut spans, at, end, TokenKind::String);
            at = end;
            continue;
        }
        if b == b'#' {
            let mut end = at + 1;
            while bytes
                .get(end)
                .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            {
                end += 1;
            }
            push_span(&mut spans, at, end, TokenKind::Number);
            at = end;
            continue;
        }
        if b == b'@' {
            let end = scan_identifier(source, at);
            push_span(&mut spans, at, end, TokenKind::Meta);
            at = end;
            continue;
        }
        match b {
            b'{' => {
                in_block = true;
                expect_property = true;
                in_value = false;
                push_span(&mut spans, at, at + 1, TokenKind::Punctuation);
                at += 1;
            }
            b'}' => {
                in_block = false;
                expect_property = false;
                in_value = false;
                push_span(&mut spans, at, at + 1, TokenKind::Punctuation);
                at += 1;
            }
            b':' if in_block && expect_property => {
                in_value = true;
                expect_property = false;
                push_span(&mut spans, at, at + 1, TokenKind::Operator);
                at += 1;
            }
            b';' => {
                in_value = false;
                expect_property = in_block;
                push_span(&mut spans, at, at + 1, TokenKind::Punctuation);
                at += 1;
            }
            _ if b.is_ascii_digit() => {
                let end = scan_number(source, at);
                push_span(&mut spans, at, end, TokenKind::Number);
                at = end;
            }
            _ if is_identifier_start(b) => {
                let end = scan_identifier(source, at);
                let word = &source[at..end];
                let kind = if in_block && expect_property {
                    TokenKind::Property
                } else if in_value && matches!(word, "important" | "inherit" | "initial" | "unset")
                {
                    TokenKind::Keyword
                } else {
                    TokenKind::Tag
                };
                push_span(&mut spans, at, end, kind);
                at = end;
            }
            _ if b.is_ascii_punctuation() => {
                push_span(&mut spans, at, at + 1, TokenKind::Punctuation);
                at += 1;
            }
            _ => at += 1,
        }
    }
    spans
}

fn highlight_json(source: &str) -> Vec<CodeSpan> {
    let bytes = source.as_bytes();
    let mut spans = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let b = bytes[at];
        if b.is_ascii_whitespace() {
            at += 1;
            continue;
        }
        if source[at..].starts_with("//") {
            let end = source[at..]
                .find('\n')
                .map(|end| at + end)
                .unwrap_or(bytes.len());
            push_span(&mut spans, at, end, TokenKind::Comment);
            at = end;
            continue;
        }
        if source[at..].starts_with("/*") {
            let end = source[at + 2..]
                .find("*/")
                .map(|end| at + 2 + end + 2)
                .unwrap_or(bytes.len());
            push_span(&mut spans, at, end, TokenKind::Comment);
            at = end;
            continue;
        }
        if b == b'"' {
            let end = scan_quoted(source, at, b, false);
            let kind = if next_non_whitespace(bytes, end) == Some(b':') {
                TokenKind::Property
            } else {
                TokenKind::String
            };
            push_span(&mut spans, at, end, kind);
            at = end;
            continue;
        }
        if b == b'-' || b.is_ascii_digit() {
            let end = scan_number(source, at);
            if end > at {
                push_span(&mut spans, at, end, TokenKind::Number);
                at = end;
                continue;
            }
        }
        if is_identifier_start(b) {
            let end = scan_identifier(source, at);
            let kind = if matches!(&source[at..end], "true" | "false" | "null") {
                TokenKind::Literal
            } else {
                TokenKind::Punctuation
            };
            push_span(&mut spans, at, end, kind);
            at = end;
            continue;
        }
        if b.is_ascii_punctuation() {
            push_span(&mut spans, at, at + 1, TokenKind::Punctuation);
        }
        at += 1;
    }
    spans
}

fn next_non_whitespace(bytes: &[u8], mut at: usize) -> Option<u8> {
    while at < bytes.len() {
        if !bytes[at].is_ascii_whitespace() {
            return Some(bytes[at]);
        }
        at += 1;
    }
    None
}

fn line_bounds(source: &str, start: usize) -> (usize, usize) {
    let bytes = source.as_bytes();
    let mut end = start;
    while end < bytes.len() && bytes[end] != b'\n' {
        end += 1;
    }
    let content_end = if end > start && bytes[end.saturating_sub(1)] == b'\r' {
        end - 1
    } else {
        end
    };
    (content_end, (end + 1).min(bytes.len()))
}

fn highlight_yaml(source: &str) -> Vec<CodeSpan> {
    let mut spans = Vec::new();
    let mut at = 0;
    while at < source.len() {
        let (end, next) = line_bounds(source, at);
        let line = &source[at..end];
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        if trimmed.starts_with("---") || trimmed.starts_with("...") {
            push_span(&mut spans, at + indent, end, TokenKind::Meta);
        } else {
            let comment = yaml_comment(line);
            let content_end = at + comment.unwrap_or(line.len());
            let content = &source[at..content_end];
            let key_colon = yaml_key_colon(content);
            if let Some(colon) = key_colon {
                let key_start = content
                    .find(|c: char| !c.is_whitespace() && c != '-')
                    .map(|offset| at + offset)
                    .unwrap_or(at);
                if key_start < at + colon {
                    push_span(&mut spans, key_start, at + colon, TokenKind::Property);
                }
                push_span(&mut spans, at + colon, at + colon + 1, TokenKind::Operator);
                scan_yaml_values(source, at + colon + 1, content_end, &mut spans);
            } else {
                scan_yaml_values(source, at, content_end, &mut spans);
            }
            if let Some(comment) = comment {
                push_span(&mut spans, at + comment, end, TokenKind::Comment);
            }
        }
        at = next;
    }
    spans
}

fn yaml_comment(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut quote = None;
    let mut at = 0;
    while at < bytes.len() {
        let b = bytes[at];
        if let Some(q) = quote {
            if b == b'\\' {
                at += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
        } else if matches!(b, b'"' | b'\'') {
            quote = Some(b);
        } else if b == b'#' && (at == 0 || bytes[at - 1].is_ascii_whitespace()) {
            return Some(at);
        }
        at += 1;
    }
    None
}

fn yaml_key_colon(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut quote = None;
    for (at, &b) in bytes.iter().enumerate() {
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
            continue;
        }
        if matches!(b, b'"' | b'\'') {
            quote = Some(b);
            continue;
        }
        if b == b'#' && (at == 0 || bytes[at - 1].is_ascii_whitespace()) {
            return None;
        }
        if b == b':'
            && (at + 1 == bytes.len()
                || bytes[at + 1].is_ascii_whitespace()
                || bytes[at + 1] == b'#')
        {
            return Some(at);
        }
    }
    None
}

fn scan_yaml_values(source: &str, start: usize, end: usize, spans: &mut Vec<CodeSpan>) {
    let bytes = source.as_bytes();
    let mut at = start;
    while at < end {
        let b = bytes[at];
        if b.is_ascii_whitespace() || b == b'-' || matches!(b, b'[' | b']' | b'{' | b'}' | b',') {
            at += 1;
            continue;
        }
        if matches!(b, b'"' | b'\'') {
            let value_end = scan_quoted(source, at, b, false).min(end);
            push_span(spans, at, value_end, TokenKind::String);
            at = value_end.max(at + 1);
            continue;
        }
        if matches!(b, b'&' | b'*' | b'!') {
            let value_end = scan_identifier(source, at).max(at + 1).min(end);
            push_span(spans, at, value_end, TokenKind::Meta);
            at = value_end;
            continue;
        }
        if b.is_ascii_digit()
            || (b == b'-' && bytes.get(at + 1).is_some_and(|b| b.is_ascii_digit()))
        {
            let value_end = scan_number(source, at).min(end);
            push_span(spans, at, value_end, TokenKind::Number);
            at = value_end;
            continue;
        }
        if is_identifier_start(b) {
            let value_end = scan_identifier(source, at).min(end);
            let word = &source[at..value_end];
            let kind = if matches!(
                word,
                "true" | "false" | "null" | "Null" | "~" | "yes" | "no" | "on" | "off"
            ) {
                TokenKind::Literal
            } else {
                TokenKind::Punctuation
            };
            if kind == TokenKind::Literal {
                push_span(spans, at, value_end, kind);
            }
            at = value_end;
            continue;
        }
        at += 1;
    }
}

fn highlight_toml(source: &str) -> Vec<CodeSpan> {
    let mut spans = Vec::new();
    let mut at = 0;
    while at < source.len() {
        let (end, next) = line_bounds(source, at);
        let line = &source[at..end];
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        if trimmed.starts_with('#') {
            push_span(&mut spans, at + indent, end, TokenKind::Comment);
        } else if trimmed.starts_with('[') {
            push_span(&mut spans, at + indent, end, TokenKind::Tag);
        } else {
            let comment = yaml_comment(line);
            let content_end = at + comment.unwrap_or(line.len());
            if let Some(equal) = source[at..content_end].find('=') {
                let key_start = source[at..at + equal]
                    .find(|c: char| !c.is_whitespace())
                    .map(|offset| at + offset)
                    .unwrap_or(at);
                push_span(&mut spans, key_start, at + equal, TokenKind::Property);
                push_span(&mut spans, at + equal, at + equal + 1, TokenKind::Operator);
                scan_yaml_values(source, at + equal + 1, content_end, &mut spans);
            } else {
                scan_yaml_values(source, at, content_end, &mut spans);
            }
            if let Some(comment) = comment {
                push_span(&mut spans, at + comment, end, TokenKind::Comment);
            }
        }
        at = next;
    }
    spans
}

fn highlight_ini(source: &str) -> Vec<CodeSpan> {
    let mut spans = Vec::new();
    let mut at = 0;
    while at < source.len() {
        let (end, next) = line_bounds(source, at);
        let line = &source[at..end];
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        if trimmed.starts_with(';') || trimmed.starts_with('#') {
            push_span(&mut spans, at + indent, end, TokenKind::Comment);
        } else if trimmed.starts_with('[') && trimmed.ends_with(']') {
            push_span(&mut spans, at + indent, end, TokenKind::Tag);
        } else if let Some(equal) = line.find('=') {
            let key_start = line[..equal]
                .find(|c: char| !c.is_whitespace())
                .map(|offset| at + offset)
                .unwrap_or(at);
            push_span(&mut spans, key_start, at + equal, TokenKind::Property);
            push_span(&mut spans, at + equal, at + equal + 1, TokenKind::Operator);
            scan_yaml_values(source, at + equal + 1, end, &mut spans);
        } else if let Some(comment) = yaml_comment(line) {
            push_span(&mut spans, at + comment, end, TokenKind::Comment);
        }
        at = next;
    }
    spans
}

fn highlight_markdown(source: &str) -> Vec<CodeSpan> {
    let mut spans = Vec::new();
    let mut at = 0;
    while at < source.len() {
        let (end, next) = line_bounds(source, at);
        let line = &source[at..end];
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            push_span(&mut spans, at + indent, end, TokenKind::Meta);
            at = next;
            continue;
        }
        let mut skip_inline = false;
        if trimmed.starts_with('#') {
            let hashes = trimmed.chars().take_while(|c| *c == '#').count();
            push_span(
                &mut spans,
                at + indent,
                at + indent + hashes,
                TokenKind::Meta,
            );
            push_span(&mut spans, at + indent + hashes, end, TokenKind::Function);
            skip_inline = true;
        } else if trimmed.starts_with('>') {
            push_span(&mut spans, at + indent, at + indent + 1, TokenKind::Meta);
        } else if trimmed.starts_with("- ") {
            push_span(
                &mut spans,
                at + indent,
                at + indent + 1,
                TokenKind::Punctuation,
            );
        }
        if !skip_inline {
            let bytes = source.as_bytes();
            let mut cursor = at;
            while cursor < end {
                if bytes[cursor] == b'`' {
                    let close = bytes[cursor + 1..end]
                        .iter()
                        .position(|byte| *byte == b'`')
                        .map(|offset| cursor + 1 + offset + 1)
                        .unwrap_or(end);
                    push_span(&mut spans, cursor, close, TokenKind::String);
                    cursor = close;
                    continue;
                }
                if bytes[cursor] == b'[' {
                    if let Some(close) =
                        bytes[cursor + 1..end].iter().position(|byte| *byte == b']')
                    {
                        let label_end = cursor + 1 + close;
                        push_span(&mut spans, cursor, label_end + 1, TokenKind::Function);
                        cursor = label_end + 1;
                        continue;
                    }
                }
                cursor += 1;
            }
        }
        at = next;
    }
    spans
}

fn highlight_diff(source: &str) -> Vec<CodeSpan> {
    let mut spans = Vec::new();
    let mut at = 0;
    while at < source.len() {
        let (end, next) = line_bounds(source, at);
        let line = &source[at..end];
        if line.starts_with("+++") || line.starts_with("---") {
            push_span(&mut spans, at, end, TokenKind::Meta);
        } else if line.starts_with('+') {
            push_span(&mut spans, at, end, TokenKind::Inserted);
        } else if line.starts_with('-') {
            push_span(&mut spans, at, end, TokenKind::Deleted);
        } else if line.starts_with("@@") || line.starts_with("diff ") || line.starts_with("index ")
        {
            push_span(&mut spans, at, end, TokenKind::Meta);
        }
        at = next;
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    fn visible(source: &str, spans: &[CodeSpan]) -> String {
        let mut out = String::new();
        let mut at = 0;
        for span in spans {
            assert!(span.range.start >= at, "overlap at {}", span.range.start);
            assert!(span.range.end <= source.len());
            assert!(source.is_char_boundary(span.range.start));
            assert!(source.is_char_boundary(span.range.end));
            out.push_str(&source[at..span.range.start]);
            out.push_str(&source[span.range.clone()]);
            at = span.range.end;
        }
        out.push_str(&source[at..]);
        out
    }

    fn kind_at<'a>(source: &'a str, spans: &'a [CodeSpan], needle: &str) -> Option<TokenKind> {
        let start = source.find(needle)?;
        spans
            .iter()
            .find(|span| span.range.start <= start && span.range.end >= start + needle.len())
            .map(|span| span.kind)
    }

    #[test]
    fn spans_preserve_source_and_classify_rust() {
        let source =
            "// note\npub fn main() {\n    let value: u32 = 42;\n    println!(\"ok\");\n}\n";
        let spans = highlight(Some("rust"), source);
        assert_eq!(visible(source, &spans), source);
        assert_eq!(kind_at(source, &spans, "// note"), Some(TokenKind::Comment));
        assert_eq!(kind_at(source, &spans, "pub"), Some(TokenKind::Keyword));
        assert_eq!(kind_at(source, &spans, "main"), Some(TokenKind::Function));
        assert_eq!(kind_at(source, &spans, "u32"), Some(TokenKind::Type));
        assert_eq!(kind_at(source, &spans, "42"), Some(TokenKind::Number));
        assert_eq!(kind_at(source, &spans, "\"ok\""), Some(TokenKind::String));
    }

    #[test]
    fn go_rust_and_python_aliases_share_their_canonical_lexers() {
        for alias in ["go", "golang"] {
            let source = "func main() {\n    value := 42\n}\n";
            let spans = highlight(Some(alias), source);
            assert_eq!(visible(source, &spans), source);
            assert_eq!(kind_at(source, &spans, "func"), Some(TokenKind::Keyword));
            assert_eq!(kind_at(source, &spans, "42"), Some(TokenKind::Number));
        }
        for alias in ["rust", "rs"] {
            let source = "fn main() { let value: u32 = 42; }";
            let spans = highlight(Some(alias), source);
            assert_eq!(visible(source, &spans), source);
            assert_eq!(kind_at(source, &spans, "fn"), Some(TokenKind::Keyword));
            assert_eq!(kind_at(source, &spans, "u32"), Some(TokenKind::Type));
        }
        for alias in ["python", "py", "python3"] {
            let source =
                "def check_poem_pattern(poem_lines):\n    \"\"\"检测格律\"\"\"\n    return 5\n";
            let spans = highlight(Some(alias), source);
            assert_eq!(visible(source, &spans), source);
            assert_eq!(kind_at(source, &spans, "def"), Some(TokenKind::Keyword));
            assert_eq!(
                kind_at(source, &spans, "\"\"\"检测格律\"\"\""),
                Some(TokenKind::String)
            );
        }
    }

    #[test]
    fn handles_multiline_strings_html_css_yaml_and_diff() {
        let python = "value = \"\"\"first\nsecond\"\"\"\n";
        let python_spans = highlight(Some("python"), python);
        assert_eq!(visible(python, &python_spans), python);
        assert_eq!(
            kind_at(python, &python_spans, "\"\"\"first\nsecond\"\"\""),
            Some(TokenKind::String)
        );

        let html = "<!-- c -->\n<div class=\"x\">text<br></div>";
        let spans = highlight(Some("html"), html);
        assert_eq!(visible(html, &spans), html);
        assert_eq!(kind_at(html, &spans, "div"), Some(TokenKind::Tag));
        assert_eq!(kind_at(html, &spans, "\"x\""), Some(TokenKind::String));

        let css = ".box { color: #fff; margin: 1rem; }";
        let spans = highlight(Some("css"), css);
        assert_eq!(visible(css, &spans), css);
        assert_eq!(kind_at(css, &spans, "color"), Some(TokenKind::Property));

        let yaml = "name: demo\nitems:\n  - one\n";
        let spans = highlight(Some("yaml"), yaml);
        assert_eq!(visible(yaml, &spans), yaml);
        assert_eq!(kind_at(yaml, &spans, "name"), Some(TokenKind::Property));

        let diff = "@@ -1 +1 @@\n-old\n+new\n";
        let spans = highlight(Some("diff"), diff);
        assert_eq!(visible(diff, &spans), diff);
        assert_eq!(kind_at(diff, &spans, "-old"), Some(TokenKind::Deleted));
        assert_eq!(kind_at(diff, &spans, "+new"), Some(TokenKind::Inserted));
    }

    #[test]
    fn markdown_inline_markers_advance_safely_through_unicode() {
        let source = "输入😀`C:\\notes`[说明](https://example.test/中文)\n\
😀`emoji` [链接](https://example.test/🚀)\n\
未匹配 [括号 与 `未闭合\n";
        let spans = highlight(Some("markdown"), source);

        assert_eq!(visible(source, &spans), source);
        for text in ["`C:\\notes`", "[说明]", "[链接]"] {
            let start = source.find(text).expect("Markdown marker is present");
            let kind = if text.starts_with('`') {
                TokenKind::String
            } else {
                TokenKind::Function
            };
            assert!(
                spans.contains(&CodeSpan {
                    range: start..start + text.len(),
                    kind,
                }),
                "exact span for {text:?}"
            );
        }
    }

    #[test]
    fn markdown_fixture_unicode_table_highlights_without_losing_text() {
        let demo = include_str!("../../examples/full-demo/home.zh-en.md");
        let marker = "````markdown\n";
        let start = demo.find(marker).expect("fixture has a Markdown sample") + marker.len();
        let rest = &demo[start..];
        let close = rest.find("\n````").expect("Markdown sample is fenced");
        let source = &rest[..close];
        let spans = highlight(Some("markdown"), source);

        assert_eq!(visible(source, &spans), source);
        assert_eq!(
            kind_at(source, &spans, "`C:\\\\notes`"),
            Some(TokenKind::String)
        );
    }

    #[test]
    fn unknown_empty_and_unicode_sources_are_safe_and_linear() {
        assert!(highlight(Some("not-a-language"), "fn main() {}").is_empty());
        assert!(highlight(Some("rust"), "").is_empty());
        let source = "fn 主() { let s = \"中文\"; }";
        let spans = highlight(Some("rust"), source);
        assert_eq!(visible(source, &spans), source);
        let large = "let value = 123;\n".repeat(5000);
        let spans = highlight(Some("rust"), &large);
        assert_eq!(visible(&large, &spans), large);
        assert!(spans.len() < 30_000);
    }
}
