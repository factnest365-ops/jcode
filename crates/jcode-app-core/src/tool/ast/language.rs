//! Tree-sitter language registry and per-language symbol extraction.
//!
//! Mirrors `pi-tree-sitter` semantics: code is parsed with tree-sitter on
//! demand (no caching), and per-language extractors map grammar-specific node
//! types to a unified `Kind`. The parser is fault-tolerant, so files with
//! syntax errors still yield symbols.

use tree_sitter::{Language, Node, Parser};

/// Unified symbol kinds, mirroring pi-tree-sitter's unified Symbol kind.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Function,
    Method,
    Class,
    Struct,
    Interface,
    Enum,
    Trait,
    Impl,
    Type,
    Module,
    Namespace,
    Const,
    Static,
    Var,
    Record,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Function => "function",
            Kind::Method => "method",
            Kind::Class => "class",
            Kind::Struct => "struct",
            Kind::Interface => "interface",
            Kind::Enum => "enum",
            Kind::Trait => "trait",
            Kind::Impl => "impl",
            Kind::Type => "type",
            Kind::Module => "module",
            Kind::Namespace => "namespace",
            Kind::Const => "const",
            Kind::Static => "static",
            Kind::Var => "var",
            Kind::Record => "record",
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        Some(match s {
            "function" => Kind::Function,
            "method" => Kind::Method,
            "class" => Kind::Class,
            "struct" => Kind::Struct,
            "interface" => Kind::Interface,
            "enum" => Kind::Enum,
            "trait" => Kind::Trait,
            "impl" => Kind::Impl,
            "type" => Kind::Type,
            "module" => Kind::Module,
            "namespace" => Kind::Namespace,
            "const" => Kind::Const,
            "static" => Kind::Static,
            "var" => Kind::Var,
            "record" => Kind::Record,
            _ => return None,
        })
    }
}

/// Languages with symbol extractors. `TypeScript` and `Tsx` share the
/// tree-sitter-typescript grammars; plain JavaScript files parse with the TSX
/// grammar (a superset of JS).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LanguageId {
    Rust,
    Python,
    TypeScript,
    Tsx,
    Go,
    Java,
    C,
    Cpp,
    Bash,
    Ruby,
    Php,
    CSharp,
}

impl LanguageId {
    pub fn extensions(self) -> &'static [&'static str] {
        match self {
            LanguageId::Rust => &["rs"],
            LanguageId::Python => &["py", "pyi"],
            LanguageId::TypeScript => &["ts", "mts", "cts"],
            LanguageId::Tsx => &["tsx", "js", "jsx", "mjs", "cjs"],
            LanguageId::Go => &["go"],
            LanguageId::Java => &["java"],
            LanguageId::C => &["c", "h"],
            LanguageId::Cpp => &["cpp", "cc", "cxx", "hpp", "hh", "hxx"],
            LanguageId::Bash => &["sh", "bash"],
            LanguageId::Ruby => &["rb"],
            LanguageId::Php => &["php"],
            LanguageId::CSharp => &["cs"],
        }
    }

    pub fn language(self) -> Language {
        match self {
            LanguageId::Rust => tree_sitter_rust::LANGUAGE.into(),
            LanguageId::Python => tree_sitter_python::LANGUAGE.into(),
            LanguageId::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            LanguageId::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            LanguageId::Go => tree_sitter_go::LANGUAGE.into(),
            LanguageId::Java => tree_sitter_java::LANGUAGE.into(),
            LanguageId::C => tree_sitter_c::LANGUAGE.into(),
            LanguageId::Cpp => tree_sitter_cpp::LANGUAGE.into(),
            LanguageId::Bash => tree_sitter_bash::LANGUAGE.into(),
            LanguageId::Ruby => tree_sitter_ruby::LANGUAGE.into(),
            LanguageId::Php => tree_sitter_php::LANGUAGE_PHP.into(),
            LanguageId::CSharp => tree_sitter_c_sharp::LANGUAGE.into(),
        }
    }

    pub fn from_extension(ext: &str) -> Option<LanguageId> {
        for lang in Self::ALL_LANGUAGES {
            if lang.extensions().contains(&ext) {
                return Some(*lang);
            }
        }
        None
    }

    pub const ALL_LANGUAGES: &'static [LanguageId] = &[
        LanguageId::Rust,
        LanguageId::Python,
        LanguageId::TypeScript,
        LanguageId::Tsx,
        LanguageId::Go,
        LanguageId::Java,
        LanguageId::C,
        LanguageId::Cpp,
        LanguageId::Bash,
        LanguageId::Ruby,
        LanguageId::Php,
        LanguageId::CSharp,
    ];
}

/// A named symbol with its source range.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Symbol {
    pub kind: Kind,
    pub name: String,
    /// 1-based inclusive line range.
    pub start_line: usize,
    pub end_line: usize,
    pub start_byte: usize,
    pub end_byte: usize,
}

/// Parse `source` with `lang` and return its symbols in source order.
pub fn collect_symbols(lang: LanguageId, source: &str) -> Vec<Symbol> {
    let mut parser = Parser::new();
    // Unsupported languages never reach this point (the caller resolves the
    // grammar by extension first); a failed set_language is a programming
    // error and returns no symbols rather than panicking.
    if parser.set_language(&lang.language()).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    walk(lang, tree.root_node(), None, source, &mut out);
    out
}

/// Walk the tree, emitting symbols. `container` is the kind of the nearest
/// enclosing class-like symbol, used to promote functions to methods.
fn walk(lang: LanguageId, node: Node<'_>, container: Option<Kind>, source: &str, out: &mut Vec<Symbol>) {
    let own = classify(lang, node, container);
    if let Some((kind, is_container)) = own {
        if let Some(name) = name_of(lang, node, source) {
            out.push(Symbol {
                kind,
                name,
                start_line: node.start_position().row + 1,
                end_line: node.end_position().row + 1,
                start_byte: node.start_byte(),
                end_byte: node.end_byte(),
            });
        }
        let next = if is_container { Some(kind) } else { container };
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            walk(lang, child, next, source, out);
        }
        return;
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        walk(lang, child, container, source, out);
    }
}

/// Classify a node as a symbol. Returns `(kind, is_container)`. A `Function`
/// inside a class-like container becomes a `Method`.
fn classify(lang: LanguageId, node: Node<'_>, container: Option<Kind>) -> Option<(Kind, bool)> {
    use Kind::*;
    let k = node.kind();
    let base = match (lang, k) {
        (LanguageId::Rust, "function_item") => Some((Function, false)),
        (LanguageId::Rust, "struct_item") => Some((Struct, true)),
        (LanguageId::Rust, "enum_item") => Some((Enum, true)),
        (LanguageId::Rust, "trait_item") => Some((Trait, true)),
        (LanguageId::Rust, "impl_item") => Some((Impl, true)),
        (LanguageId::Rust, "mod_item") => Some((Module, true)),
        (LanguageId::Rust, "type_item") => Some((Type, false)),
        (LanguageId::Rust, "const_item") => Some((Const, false)),
        (LanguageId::Rust, "static_item") => Some((Static, false)),
        (LanguageId::Rust, "union_item") => Some((Type, false)),
        (LanguageId::Python, "function_definition") => Some((Function, false)),
        (LanguageId::Python, "class_definition") => Some((Class, true)),
        // `decorated_definition` is a passthrough: the inner function/class
        // definition emits (decorator identifiers are not symbols).
        (LanguageId::Python, "decorated_definition") => None,
        (LanguageId::TypeScript | LanguageId::Tsx, "function_declaration")
        | (LanguageId::TypeScript | LanguageId::Tsx, "generator_function_declaration") => {
            Some((Function, false))
        }
        (LanguageId::TypeScript | LanguageId::Tsx, "class_declaration") => Some((Class, true)),
        (LanguageId::TypeScript, "interface_declaration") => Some((Interface, true)),
        (LanguageId::TypeScript, "type_alias_declaration") => Some((Type, false)),
        (LanguageId::TypeScript, "enum_declaration") => Some((Enum, true)),
        (LanguageId::TypeScript | LanguageId::Tsx, "method_definition") => Some((Method, false)),
        (LanguageId::TypeScript | LanguageId::Tsx, "variable_declarator") => {
            let parent = node.parent().map(|p| p.kind());
            // `var` -> variable_declaration; `let`/`const` -> lexical_declaration.
            if matches!(parent, Some("variable_declaration" | "lexical_declaration")) {
                Some((Var, false))
            } else {
                None
            }
        }
        (LanguageId::Go, "function_declaration") => Some((Function, false)),
        (LanguageId::Go, "method_declaration") => Some((Method, false)),
        (LanguageId::Go, "type_spec") => {
            let kind = match node.child_by_field_name("type").map(|t| t.kind()) {
                Some("struct_type") => Struct,
                Some("interface_type") => Interface,
                _ => Type,
            };
            Some((kind, kind == Struct || kind == Interface))
        }
        (LanguageId::Go, "const_spec") => Some((Const, false)),
        (LanguageId::Go, "var_spec") => Some((Var, false)),
        (LanguageId::Java, "class_declaration") => Some((Class, true)),
        (LanguageId::Java, "interface_declaration") => Some((Interface, true)),
        (LanguageId::Java, "enum_declaration") => Some((Enum, true)),
        (LanguageId::Java, "record_declaration") => Some((Record, true)),
        (LanguageId::Java, "annotation_type_declaration") => Some((Type, true)),
        (LanguageId::Java, "method_declaration") => Some((Method, false)),
        (LanguageId::Java, "constructor_declaration") => Some((Method, false)),
        (LanguageId::C | LanguageId::Cpp, "function_definition") => Some((Function, false)),
        (LanguageId::C | LanguageId::Cpp, "struct_specifier") => Some((Struct, true)),
        (LanguageId::C | LanguageId::Cpp, "union_specifier") => Some((Type, true)),
        (LanguageId::C | LanguageId::Cpp, "enum_specifier") => Some((Enum, true)),
        (LanguageId::Cpp, "class_specifier") => Some((Class, true)),
        (LanguageId::Cpp, "namespace_definition") => Some((Namespace, true)),
        (LanguageId::C | LanguageId::Cpp, "type_definition")
        | (LanguageId::C | LanguageId::Cpp, "typedef_declaration") => Some((Type, false)),
        // A method declared inside a class body (`void draw();`) is a
        // `field_declaration` whose declarator is a function declarator.
        (LanguageId::Cpp, "field_declaration") => {
            let is_function = node
                .child_by_field_name("declarator")
                .is_some_and(is_function_declarator);
            if is_function {
                Some((Function, false))
            } else {
                None
            }
        },
        (LanguageId::Bash, "function_definition") => Some((Function, false)),
        (LanguageId::Ruby, "method") | (LanguageId::Ruby, "singleton_method") => {
            Some((Method, false))
        }
        (LanguageId::Ruby, "class") => Some((Class, true)),
        (LanguageId::Ruby, "module") => Some((Module, true)),
        (LanguageId::Php, "function_definition") => Some((Function, false)),
        (LanguageId::Php, "class_declaration") => Some((Class, true)),
        (LanguageId::Php, "interface_declaration") => Some((Interface, true)),
        (LanguageId::Php, "trait_declaration") => Some((Trait, true)),
        (LanguageId::Php, "enum_declaration") => Some((Enum, true)),
        (LanguageId::Php, "method_declaration") => Some((Method, false)),
        (LanguageId::Php, "namespace_definition") => Some((Namespace, true)),
        (LanguageId::CSharp, "class_declaration") => Some((Class, true)),
        (LanguageId::CSharp, "struct_declaration") => Some((Struct, true)),
        (LanguageId::CSharp, "interface_declaration") => Some((Interface, true)),
        (LanguageId::CSharp, "enum_declaration") => Some((Enum, true)),
        (LanguageId::CSharp, "record_declaration") => Some((Record, true)),
        (LanguageId::CSharp, "method_declaration") => Some((Method, false)),
        (LanguageId::CSharp, "constructor_declaration") => Some((Method, false)),
        (LanguageId::CSharp, "namespace_declaration") => Some((Namespace, true)),
        _ => None,
    }?;
    Some((promote(base.0, container), base.1))
}

fn promote(kind: Kind, container: Option<Kind>) -> Kind {
    if kind == Kind::Function
        && matches!(
            container,
            Some(
                Kind::Class
                    | Kind::Struct
                    | Kind::Impl
                    | Kind::Interface
                    | Kind::Trait
            )
        )
    {
        Kind::Method
    } else {
        kind
    }
}

/// Extract the symbol name from a classified node.
fn name_of(lang: LanguageId, node: Node<'_>, source: &str) -> Option<String> {
    let text = |n: Node<'_>| n.utf8_text(source.as_bytes()).ok().map(str::to_string);
    match (lang, node.kind()) {
        (LanguageId::Rust, "impl_item") => {
            // impl Foo / impl Trait for Foo
            let ty = node.child_by_field_name("type").and_then(text);
            let trait_path = node.child_by_field_name("trait").and_then(text);
            match (trait_path, ty) {
                (Some(t), Some(ty)) => Some(format!("impl {t} for {ty}")),
                (None, Some(ty)) => Some(format!("impl {ty}")),
                _ => None,
            }
        }
        (LanguageId::TypeScript | LanguageId::Tsx, "variable_declarator") => {
            let name = node.child_by_field_name("name")?;
            match name.kind() {
                "identifier" => text(name),
                _ => None,
            }
        }
        (LanguageId::C | LanguageId::Cpp, "function_definition")
        | (LanguageId::C | LanguageId::Cpp, "field_declaration")
        | (LanguageId::C | LanguageId::Cpp, "type_definition")
        | (LanguageId::C | LanguageId::Cpp, "typedef_declaration") => {
            node.child_by_field_name("declarator").and_then(|d| c_declarator_name(d, source))
        }
        _ => node.child_by_field_name("name").and_then(text),
    }
}

/// Resolve a C/C++ declarator chain to the underlying identifier.
fn c_declarator_name(node: Node<'_>, source: &str) -> Option<String> {
    let text = |n: Node<'_>| n.utf8_text(source.as_bytes()).ok().map(str::to_string);
    match node.kind() {
        "identifier" | "field_identifier" | "type_identifier" => text(node),
        "qualified_identifier" | "destructor_name" => text(node),
        // tree-sitter-c parses `typedef unsigned long size_t;` with the
        // declarator slot holding a bare `primitive_type`.
        "primitive_type" => text(node),
        "function_declarator" | "pointer_declarator" | "array_declarator"
        | "parenthesized_declarator" | "abstract_pointer_declarator" => node
            .child_by_field_name("declarator")
            .and_then(|d| c_declarator_name(d, source)),
        "init_declarator" => node
            .child_by_field_name("declarator")
            .and_then(|d| c_declarator_name(d, source)),
        "type_declarator" => node
            .child_by_field_name("declarator")
            .and_then(|d| c_declarator_name(d, source)),
        _ => None,
    }
}

/// True when the declarator chain is (or wraps) a function declarator, i.e.
/// the declaration names a function rather than a field or variable.
fn is_function_declarator(node: Node<'_>) -> bool {
    match node.kind() {
        "function_declarator" => true,
        "pointer_declarator" | "array_declarator" | "parenthesized_declarator"
        | "abstract_pointer_declarator" => node
            .child_by_field_name("declarator")
            .is_some_and(is_function_declarator),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(lang: LanguageId, source: &str) -> Vec<(Kind, String, usize, usize)> {
        collect_symbols(lang, source)
            .into_iter()
            .map(|s| (s.kind, s.name, s.start_line, s.end_line))
            .collect()
    }

    #[test]
    fn rust_functions_structs_and_impl_methods() {
        let src = "fn main() {}\nstruct Config {}\nenum Mode { A }\nimpl Config {\n  fn new() -> Self { Self }\n}\n";
        let found = names(LanguageId::Rust, src);
        assert!(found.contains(&(Kind::Function, "main".into(), 1, 1)));
        assert!(found.contains(&(Kind::Struct, "Config".into(), 2, 2)));
        assert!(found.contains(&(Kind::Enum, "Mode".into(), 3, 3)));
        assert!(found.contains(&(Kind::Impl, "impl Config".into(), 4, 6)));
        assert!(found.contains(&(Kind::Method, "new".into(), 5, 5)));
    }

    #[test]
    fn python_functions_classes_and_methods() {
        let src = "def top():\n    pass\n\nclass Greeter:\n    def hello(self):\n        pass\n\n@decorator\ndef decorated():\n    pass\n";
        let found = names(LanguageId::Python, src);
        assert!(found.contains(&(Kind::Function, "top".into(), 1, 2)));
        assert!(found.contains(&(Kind::Class, "Greeter".into(), 4, 6)));
        assert!(found.contains(&(Kind::Method, "hello".into(), 5, 6)));
        // The decorator line is not part of the function body span.
        assert!(found.contains(&(Kind::Function, "decorated".into(), 9, 10)));
    }

    #[test]
    fn typescript_symbols() {
        let src = "export function run() {}\nclass App {\n  render() {}\n}\ninterface Shape {}\ntype Alias = string;\nenum Color { Red }\nconst x = 1;\n";
        let found = names(LanguageId::TypeScript, src);
        assert!(found.contains(&(Kind::Function, "run".into(), 1, 1)));
        assert!(found.contains(&(Kind::Class, "App".into(), 2, 4)));
        assert!(found.contains(&(Kind::Method, "render".into(), 3, 3)));
        assert!(found.contains(&(Kind::Interface, "Shape".into(), 5, 5)));
        assert!(found.contains(&(Kind::Type, "Alias".into(), 6, 6)));
        assert!(found.contains(&(Kind::Enum, "Color".into(), 7, 7)));
        assert!(found.contains(&(Kind::Var, "x".into(), 8, 8)));
    }

    #[test]
    fn go_symbols() {
        let src = "package main\nfunc main() {}\nfunc (s *Srv) Serve() {}\ntype User struct { Name string }\ntype Reader interface { Read() }\nconst Max = 10\nvar Err = errors.New(\"x\")\n";
        let found = names(LanguageId::Go, src);
        assert!(found.contains(&(Kind::Function, "main".into(), 2, 2)));
        assert!(found.contains(&(Kind::Method, "Serve".into(), 3, 3)));
        assert!(found.contains(&(Kind::Struct, "User".into(), 4, 4)));
        assert!(found.contains(&(Kind::Interface, "Reader".into(), 5, 5)));
        assert!(found.contains(&(Kind::Const, "Max".into(), 6, 6)));
        assert!(found.contains(&(Kind::Var, "Err".into(), 7, 7)));
    }

    #[test]
    fn java_symbols() {
        let src = "public class Main {\n  public int add(int a, int b) { return a + b; }\n}\ninterface Run { void go(); }\nenum Mode { A, B }\nrecord Point(int x, int y) {}\n";
        let found = names(LanguageId::Java, src);
        assert!(found.contains(&(Kind::Class, "Main".into(), 1, 3)));
        assert!(found.contains(&(Kind::Method, "add".into(), 2, 2)));
        assert!(found.contains(&(Kind::Interface, "Run".into(), 4, 4)));
        assert!(found.contains(&(Kind::Enum, "Mode".into(), 5, 5)));
        assert!(found.contains(&(Kind::Record, "Point".into(), 6, 6)));
    }

    #[test]
    fn c_symbols() {
        let src = "struct Point { int x; int y; };\ntypedef unsigned long size_t;\nint add(int a, int b) { return a + b; }\nenum Color { RED, GREEN }\n";
        let found = names(LanguageId::C, src);
        assert!(found.contains(&(Kind::Struct, "Point".into(), 1, 1)));
        assert!(found.contains(&(Kind::Type, "size_t".into(), 2, 2)));
        assert!(found.contains(&(Kind::Function, "add".into(), 3, 3)));
        assert!(found.contains(&(Kind::Enum, "Color".into(), 4, 4)));
    }

    #[test]
    fn cpp_methods_in_class() {
        let src = "class Widget {\n  void draw();\n};\nint helper() { return 1; }\nnamespace net { void send() {} }\n";
        let found = names(LanguageId::Cpp, src);
        assert!(found.contains(&(Kind::Class, "Widget".into(), 1, 3)));
        assert!(found.contains(&(Kind::Method, "draw".into(), 2, 2)));
        assert!(found.contains(&(Kind::Function, "helper".into(), 4, 4)));
        assert!(found.contains(&(Kind::Namespace, "net".into(), 5, 5)));
    }

    #[test]
    fn bash_functions() {
        let src = "#!/bin/bash\nfunction greet() {\n  echo hi\n}\nrun() {\n  greet\n}\n";
        let found = names(LanguageId::Bash, src);
        assert!(found.contains(&(Kind::Function, "greet".into(), 2, 4)));
        assert!(found.contains(&(Kind::Function, "run".into(), 5, 7)));
    }

    #[test]
    fn ruby_symbols() {
        let src = "class App\n  def render\n  end\nend\nmodule Util\n  def self.helper\n  end\nend\n";
        let found = names(LanguageId::Ruby, src);
        assert!(found.contains(&(Kind::Class, "App".into(), 1, 4)));
        assert!(found.contains(&(Kind::Method, "render".into(), 2, 3)));
        assert!(found.contains(&(Kind::Module, "Util".into(), 5, 8)));
    }

    #[test]
    fn php_functions_methods_classes() {
        let src = "<?php\nfunction helper() {}\nclass User {\n  public function name() {}\n}\ninterface Repo {}\nnamespace App\\Core;\n";
        let found = names(LanguageId::Php, src);
        assert!(found.contains(&(Kind::Function, "helper".into(), 2, 2)));
        assert!(found.contains(&(Kind::Class, "User".into(), 3, 5)));
        assert!(found.contains(&(Kind::Method, "name".into(), 4, 4)));
        assert!(found.contains(&(Kind::Interface, "Repo".into(), 6, 6)));
    }

    #[test]
    fn csharp_symbols() {
        let src = "namespace App {\n  public class User {\n    public string Name() { return \"\"; }\n  }\n  public interface IRepo { }\n}\npublic enum Mode { A }\n";
        let found = names(LanguageId::CSharp, src);
        assert!(found.contains(&(Kind::Namespace, "App".into(), 1, 6)));
        assert!(found.contains(&(Kind::Class, "User".into(), 2, 4)));
        assert!(found.contains(&(Kind::Method, "Name".into(), 3, 3)));
        assert!(found.contains(&(Kind::Interface, "IRepo".into(), 5, 5)));
        assert!(found.contains(&(Kind::Enum, "Mode".into(), 7, 7)));
    }

    #[test]
    fn extension_resolution() {
        assert_eq!(LanguageId::from_extension("rs"), Some(LanguageId::Rust));
        assert_eq!(LanguageId::from_extension("py"), Some(LanguageId::Python));
        assert_eq!(LanguageId::from_extension("ts"), Some(LanguageId::TypeScript));
        assert_eq!(LanguageId::from_extension("js"), Some(LanguageId::Tsx));
        assert_eq!(LanguageId::from_extension("hpp"), Some(LanguageId::Cpp));
        assert_eq!(LanguageId::from_extension("txt"), None);
    }
}
