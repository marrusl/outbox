//! Unpushed work across many git repos: read it, then push or pull what was picked.
//!
//! A push cannot be made without a confirmation:
//! ```compile_fail,E0451
//! # fn f(target: outbox::status::PushTarget) {
//! let push = outbox::push::ConfirmedPush { target, count: 1 };
//! # }
//! ```

pub mod batch;
pub mod cli;
pub mod config;
pub mod discover;
pub mod fetch;
pub mod git;
pub mod platform;
pub mod pull;
pub mod push;
pub mod remote;
pub mod setup;
pub mod status;
pub mod text;
pub mod tui;
