//! Held-out tests for the `ripgrep-posix-classes` task, adapted from the tests
//! of ripgrep commit `109c400` ("feat: add POSIX character class support in
//! bracket expressions"). They use only the public `globset` API.

use globset::Glob;

fn is_match(pattern: &str, path: &str) -> bool {
    Glob::new(pattern)
        .unwrap_or_else(|e| panic!("{pattern}: {e}"))
        .compile_matcher()
        .is_match(path)
}

/// Every ASCII character except `/` (a path separator in globset), each as a
/// one-character path.
fn ascii() -> impl Iterator<Item = char> {
    (0u8..=0x7f).map(char::from).filter(|&c| c != '/')
}

#[test]
fn posix_classes_match_exactly_their_ascii_members() {
    let classes: [(&str, fn(&char) -> bool); 12] = [
        ("alnum", |c| c.is_ascii_alphanumeric()),
        ("alpha", |c| c.is_ascii_alphabetic()),
        ("blank", |c| *c == ' ' || *c == '\t'),
        ("cntrl", |c| c.is_ascii_control()),
        ("digit", |c| c.is_ascii_digit()),
        ("graph", |c| c.is_ascii_graphic()),
        ("lower", |c| c.is_ascii_lowercase()),
        ("print", |c| c.is_ascii_graphic() || *c == ' '),
        ("punct", |c| c.is_ascii_punctuation()),
        ("space", |c| matches!(c, ' ' | '\t' | '\n' | '\x0b' | '\x0c' | '\r')),
        ("upper", |c| c.is_ascii_uppercase()),
        ("xdigit", |c| c.is_ascii_hexdigit()),
    ];
    for (name, member) in classes {
        let pattern = format!("[[:{name}:]]");
        for c in ascii() {
            assert_eq!(
                is_match(&pattern, &c.to_string()),
                member(&c),
                "{pattern} on {c:?}"
            );
        }
    }
}

#[test]
fn posix_classes_can_be_negated() {
    for pattern in ["[![:digit:]]", "[^[:digit:]]"] {
        assert!(is_match(pattern, "a"), "{pattern}");
        assert!(is_match(pattern, " "), "{pattern}");
        assert!(!is_match(pattern, "5"), "{pattern}");
    }
    assert!(is_match("[![:space:]]", "x"));
    assert!(!is_match("[![:space:]]", "\t"));
}

#[test]
fn posix_classes_combine_with_characters_ranges_and_classes() {
    for (pattern, yes, no) in [
        ("[[:digit:]a-f]", &["c", "7"][..], &["g", "F"][..]),
        ("[a-f[:digit:]]", &["a", "0"][..], &["z"][..]),
        ("[a[:space:]]", &["a", " "][..], &["b"][..]),
        ("[[:digit:][:alpha:]]", &["a", "Z", "5"][..], &[" ", "_"][..]),
        ("[[:digit:][:alpha:]_]", &["_", "q"][..], &["-"][..]),
        ("[-[:digit:]]", &["-", "3"][..], &["a"][..]),
        ("[[:digit:]-]", &["-", "8"][..], &["a"][..]),
    ] {
        for path in yes {
            assert!(is_match(pattern, path), "{pattern} on {path}");
        }
        for path in no {
            assert!(!is_match(pattern, path), "{pattern} on {path}");
        }
    }
}

#[test]
fn posix_classes_work_inside_file_name_globs() {
    assert!(is_match("foo[[:space:]]bar.txt", "foo bar.txt"));
    assert!(is_match("foo[[:space:]]bar.txt", "foo\tbar.txt"));
    assert!(!is_match("foo[[:space:]]bar.txt", "fooXbar.txt"));
    assert!(is_match("test[[:digit:]].txt", "test9.txt"));
    assert!(!is_match("test[[:digit:]].txt", "testa.txt"));
    assert!(is_match("**/v[[:digit:]][[:digit:]].log", "logs/old/v42.log"));
    assert!(!is_match("**/v[[:digit:]][[:digit:]].log", "logs/v4x.log"));
}

#[test]
fn posix_classes_are_ascii_only() {
    for pattern in ["[[:alpha:]]", "[[:alnum:]]", "[[:lower:]]", "[[:print:]]", "[[:graph:]]"] {
        assert!(!is_match(pattern, "é"), "{pattern}");
        assert!(!is_match(pattern, "ß"), "{pattern}");
    }
    assert!(!is_match("[[:space:]]", "\u{a0}"));
}

#[test]
fn existing_bracket_syntax_is_unchanged() {
    for (pattern, yes, no) in [
        ("[ab]", &["a", "b"][..], &["c"][..]),
        ("[!a]", &["b"][..], &["a"][..]),
        ("[^a]", &["b"][..], &["a"][..]),
        ("[a-z]", &["m"][..], &["M", "0"][..]),
        ("[[]", &["["][..], &["a"][..]),
        ("[]]", &["]"][..], &["a"][..]),
        ("[*]", &["*"][..], &["a"][..]),
        ("[:]", &[":"][..], &["a"][..]),
        ("[a:]", &["a", ":"][..], &["b"][..]),
        ("x[[]y", &["x[y"][..], &["xy"][..]),
    ] {
        for path in yes {
            assert!(is_match(pattern, path), "{pattern} on {path}");
        }
        for path in no {
            assert!(!is_match(pattern, path), "{pattern} on {path}");
        }
    }
}
