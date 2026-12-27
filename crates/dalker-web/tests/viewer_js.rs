//! Runs the tests of the web client's scripts with Node.js, which CI's machines have.

use std::process::Command;

#[test]
fn frame_generations() {
    let test = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/frame_generations.js");
    let out = match Command::new("node").arg(test).output() {
        Ok(out) => out,
        Err(e) if std::env::var_os("CI").is_none() => {
            eprintln!("skipped: Node.js is not installed ({e})");
            return;
        }
        Err(e) => panic!("run node: {e}"),
    };
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
