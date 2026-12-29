//! The commit-msg hook, run on temporary message files.

use std::process::Command;

/// Far more than a pipe holds, so a reader that stops early breaks the writer.
const PIPE_OVERFLOW_BYTES: usize = 4 * 1024 * 1024;

#[test]
fn commit_msg_hook_refuses_only_co_authored_by() {
    let trailer = "x\n\nCo-Authored-By: A <a@b>\n";
    let filler = "filler line\n".repeat(PIPE_OVERFLOW_BYTES / "filler line\n".len());
    let long = format!("{trailer}{filler}");
    let cases = [
        ("trailer", trailer, false),
        ("mixed case", "x\n\n  cO-aUtHoReD-bY: A <a@b>\n", false),
        ("assisted-by", "x\n\nAssisted-by: T (M)\n", true),
        ("commented out", "x\n\n# Co-Authored-By: A <a@b>\n", true),
        ("early trailer in a long message", long.as_str(), false),
    ];

    let hook = concat!(env!("CARGO_MANIFEST_DIR"), "/.githooks/commit-msg");
    let dir = tempfile::tempdir().unwrap();
    let message = dir.path().join("message");
    for (name, text, accepted) in cases {
        std::fs::write(&message, text).unwrap();
        let output = Command::new(hook).arg(&message).output().unwrap();
        assert_eq!(output.status.success(), accepted, "{name}: {output:?}");
    }
}
