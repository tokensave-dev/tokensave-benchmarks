//! Compiled together with the agent's module, outside the trial checkout.
#[path = "session_notes/mod.rs"]
mod session_notes;

#[cfg(test)]
mod held_out {
    use super::session_notes::{fits, notes_file};
    use std::path::Path;

    #[test]
    fn builds_the_path_under_the_home_directory() {
        let home = Path::new("base").join("home");
        let expected = home
            .join(".tokensave")
            .join("cache")
            .join("notes")
            .join("session-notes.json");
        assert_eq!(notes_file(&home), expected);
    }

    #[test]
    fn limits_the_size_in_bytes() {
        assert!(fits(""));
        assert!(fits(&"a".repeat(65_536)));
        assert!(!fits(&"a".repeat(65_537)));
        // 32,768 characters of two bytes, then one more.
        assert!(fits(&"\u{e9}".repeat(32_768)));
        assert!(!fits(&"\u{e9}".repeat(32_769)));
    }

    #[test]
    fn limits_the_number_of_lines() {
        assert!(fits(&"a\n".repeat(499)));
        assert!(fits(&vec!["a"; 500].join("\n")));
        assert!(!fits(&vec!["a"; 501].join("\n")));
    }
}
