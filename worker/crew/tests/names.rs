//! In a program of its own, because the language counts for all of it.

use nexus_crew::builtin_name;
use nexus_language::Language;

/// The bus knows a helper by the name, also while a task goes on.
#[test]
fn another_language_does_not_make_another_helper() {
    Language::from_code("zh").unwrap().select();
    let name = builtin_name();
    Language::from_code("en").unwrap().select();
    assert_eq!(builtin_name(), name);
}
