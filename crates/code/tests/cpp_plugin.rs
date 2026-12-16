//! Integration test for the dynamic `lang-cpp` tree-sitter grammar plugin (#386).

use std::path::PathBuf;

fn built_cpp_plugin_path() -> Option<PathBuf> {
    #[cfg(windows)]
    let lib_name = "footnote_lang_cpp.dll";
    #[cfg(target_os = "macos")]
    let lib_name = "libfootnote_lang_cpp.dylib";
    #[cfg(all(unix, not(target_os = "macos")))]
    let lib_name = "libfootnote_lang_cpp.so";

    let mut candidates = Vec::new();
    if let Ok(explicit) = std::env::var("FOOTNOTE_LANG_CPP_PATH") {
        candidates.push(PathBuf::from(explicit));
    }
    if let Ok(target_dir) = std::env::var("CARGO_TARGET_DIR") {
        candidates.push(PathBuf::from(target_dir).join("release").join(lib_name));
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    candidates.push(
        manifest_dir
            .join("..")
            .join("lang-cpp")
            .join("target")
            .join("release")
            .join(lib_name),
    );
    candidates.into_iter().find(|p| p.is_file())
}

#[test]
fn loads_built_lang_cpp_plugin_and_parses_cpp_snippet() {
    let Some(plugin_path) = built_cpp_plugin_path() else {
        eprintln!("skipping: footnote-lang-cpp release library not built");
        return;
    };

    let lang = footnote_code::load_cpp_language_from(&plugin_path)
        .expect("freshly built lang-cpp plugin should load cleanly");

    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&lang)
        .expect("tree-sitter Parser should accept loaded C++ language");

    let src = r#"
namespace demo {
class Greeter {
public:
    int greet(int count) const {
        return count + 1;
    }
};
}
int main() {
    demo::Greeter g;
    return g.greet(41);
}
"#;

    let tree = parser.parse(src, None).expect("C++ source should parse");
    let root = tree.root_node();
    assert!(
        !root.has_error(),
        "parsed C++ AST should have no syntax errors"
    );
    assert_eq!(root.kind(), "translation_unit");

    let sexp = root.to_sexp();
    assert!(
        sexp.contains("namespace_definition"),
        "expected namespace_definition in {sexp}"
    );
    assert!(
        sexp.contains("class_specifier"),
        "expected class_specifier in {sexp}"
    );
    assert!(
        sexp.contains("function_definition"),
        "expected function_definition in {sexp}"
    );
}
