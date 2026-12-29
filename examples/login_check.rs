//! Checks that git's saved login still works when git has no terminal.
//!
//! Give it the https address of a private repo. It only reads, and it never
//! prints what git said.

use std::process::ExitCode;

use outbox::git::{FETCH_LIMIT, Git};

const SCHEME: &str = "https://";
/// Switches off every login helper, including those set for one address.
const NO_HELPERS: [&str; 2] = ["-c", "credential.helper="];

const FAILURE: u8 = 1;
/// Bad usage, or a repo that cannot answer the question.
const NOT_CHECKED: u8 = 2;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [address] = args.as_slice() else {
        return usage();
    };
    // An "@" could put a password in the address.
    if !address.starts_with(SCHEME) || address.contains('@') {
        return usage();
    }
    match check(address) {
        Ok((line, code)) => {
            println!("{line}");
            ExitCode::from(code)
        }
        Err(error) => {
            eprintln!("cannot run git: {error}");
            ExitCode::from(NOT_CHECKED)
        }
    }
}

fn usage() -> ExitCode {
    eprintln!("usage: login_check https://HOST/OWNER/PRIVATE-REPO");
    ExitCode::from(NOT_CHECKED)
}

fn check(address: &str) -> std::io::Result<(&'static str, u8)> {
    if can_read(&NO_HELPERS, address)? {
        return Ok(("not a private repo: this proves nothing", NOT_CHECKED));
    }
    Ok(if can_read(&[], address)? {
        ("success", 0)
    } else {
        ("failure", FAILURE)
    })
}

fn can_read(settings: &[&str], address: &str) -> std::io::Result<bool> {
    let args = [settings, &["ls-remote", "--quiet", address, "HEAD"]].concat();
    let out = Git::default().run(&std::env::temp_dir(), &args, Some(FETCH_LIMIT))?;
    Ok(out.ok())
}
