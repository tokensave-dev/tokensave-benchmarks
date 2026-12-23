//! Reference test for the `ripgrep-sibling-root-test` task, adapted from the
//! unit test of ripgrep commit `a95835b` to use only the public API. The grader
//! uses it to check the pinned revision and the restored bug before any trial.
//! The agent never sees it, and it does not grade the agent's tests.

#![cfg(unix)]

use ignore::gitignore::GitignoreBuilder;

fn is_ignored(root: &str, rule: &str, path: &str) -> bool {
    let mut builder = GitignoreBuilder::new(root);
    builder.add_line(None, rule).unwrap();
    builder.build().unwrap().matched(path, false).is_ignore()
}

#[test]
fn a_sibling_with_the_same_start_is_outside_the_root() {
    assert!(!is_ignored("/home/foo", "/bar", "/home/foobar"));
    assert!(!is_ignored("/home/foo", "bar", "/home/foobar"));
}

#[test]
fn paths_inside_the_root_are_relative_to_it() {
    assert!(is_ignored("/home/foo", "/bar", "/home/foo/bar"));
    assert!(is_ignored("/home/foo/", "/bar", "/home/foo/bar"));
}
