//! Runs what the state asks for on threads, and sends back what came of it.

use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::{io, thread};

use crate::cli::short_path;
use crate::config::{Config, Source};
use crate::discover::discover;
use crate::fetch::{fetch_all, read_all};
use crate::git::{Git, Stop};
use crate::platform::open_page;
use crate::text::Clean;
use crate::tui::app::{Effect, Msg};
use crate::tui::view::Empty;

/// Runs effects on threads. Dropping it stops every running git and waits until
/// they are gone.
///
/// It does not wait for the threads. One of them can be deep in a large folder,
/// or stuck in one on a network, where nothing can stop it. Such a thread starts
/// no more git and ends with the program.
pub struct Worker {
    git: Git,
    source: Source,
    tx: Sender<Msg>,
    quit: Stop,
}

impl Worker {
    /// A worker that reads the config at `source` and sends its results to `tx`.
    pub fn new(git: Git, source: Source, tx: Sender<Msg>) -> Self {
        let quit = Stop::default();
        Self {
            git: git.ending_with(&quit),
            source,
            tx,
            quit,
        }
    }

    /// Start on this and return at once. Leaving the program is not done here,
    /// so `Quit` and `Interrupt` do nothing.
    pub fn perform(&mut self, effect: Effect) {
        let tx = self.tx.clone();
        match effect {
            Effect::Refresh => {
                let (git, source) = (self.git.clone(), self.source.clone());
                let started = start(move || refresh(&git, &source, &tx));
                // Without an answer the view would wait for this refresh for ever.
                if let Err(error) = started {
                    let why = Clean::new(&format!("Could not start a thread: {error}"));
                    send(&self.tx, Msg::LoadFailed(why));
                }
            }
            Effect::Open(page) => {
                let shown = page.clone();
                let started = start(move || {
                    if !open_page(&page) {
                        send(&tx, Msg::NotOpened(page));
                    }
                });
                if started.is_err() {
                    send(&self.tx, Msg::NotOpened(shown));
                }
            }
            Effect::Quit | Effect::Interrupt => {}
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.quit.now();
        // Nothing listens for signals with this stop. The call is used for what
        // else it does: it returns once no git runs, and none can start then.
        self.quit.exit_on_signal();
    }
}

/// Unlike `thread::spawn`, this does not panic when there is no room for a thread.
fn start(work: impl FnOnce() + Send + 'static) -> io::Result<()> {
    thread::Builder::new().spawn(work).map(drop)
}

/// Nobody listens once the view has closed, and then nobody needs to know.
fn send(tx: &Sender<Msg>, msg: Msg) {
    let _ = tx.send(msg);
}

/// Find the repos, read them, then fetch each. Sends `Loaded` and then one
/// `Fetched` for each repo in it, or only `LoadFailed`.
fn refresh(git: &Git, source: &Source, tx: &Sender<Msg>) {
    let config = match source.load() {
        Ok(config) => config,
        Err(error) => return send(tx, Msg::LoadFailed(Clean::new(&error.to_string()))),
    };
    let repos = discover(&config);
    let statuses = read_all(git, &repos);
    send(tx, Msg::Loaded(statuses, where_searched(&config, source)));
    fetch_all(git, &repos, &|status| {
        send(tx, Msg::Fetched(Box::new(status)));
    });
}

/// What to name if this config leads to no repos.
fn where_searched(config: &Config, source: &Source) -> Empty {
    let short = |path: &Path| PathBuf::from(short_path(path, &source.home).as_str());
    let roots = config.roots.iter();
    Empty {
        config: short(&source.path),
        roots: roots.map(|root| (short(&root.path), root.depth)).collect(),
    }
}
