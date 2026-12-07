//! Guards the vendored patched libsql copy (#367, #704) while allowing builds
//! against either the published registry crate or `--config .cargo/patched-libsql.toml`.

use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read_lf(path: &std::path::Path) -> Option<String> {
    Some(std::fs::read_to_string(path).ok()?.replace("\r\n", "\n"))
}

#[test]
fn vendored_libsql_preserves_double_close_and_failed_open_fixes() {
    let connection = repo_root()
        .join("vendor")
        .join("libsql")
        .join("src")
        .join("local")
        .join("connection.rs");
    let source = read_lf(&connection).expect("read vendor/libsql/src/local/connection.rs");

    let disconnect = source
        .split("pub fn disconnect(&mut self)")
        .nth(1)
        .expect("vendored libsql defines Connection::disconnect");
    let body = disconnect
        .split("\n    }")
        .next()
        .expect("disconnect has a body");
    let close = body.find("sqlite3_close_v2(self.raw)");
    let null = body.find("self.raw = std::ptr::null_mut()");
    assert!(close.is_some() && null.is_some() && close < null);

    let connect = source
        .split("pub(crate) fn connect(db: &Database) -> Result<Connection>")
        .nth(1)
        .expect("vendored libsql defines Connection::connect");
    let failure = connect
        .split("Unable to open connection to local database")
        .next()
        .expect("connect reports open failures");
    assert!(failure.contains("if !raw.is_null()") && failure.contains("sqlite3_close_v2(raw)"));
}

#[test]
fn patched_config_routes_libsql_through_vendor() {
    let cfg = read_lf(&repo_root().join(".cargo").join("patched-libsql.toml"))
        .expect("read .cargo/patched-libsql.toml");
    assert!(cfg.contains("[patch.crates-io]"));
    assert!(cfg.contains("vendor/libsql"));
}
