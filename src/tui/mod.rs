//! The full screen view: its event loop, and taking over the terminal and
//! giving it back.

pub mod app;
pub mod view;
pub mod worker;

use std::io::{self, stdout};
use std::mem::ManuallyDrop;
use std::panic;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::cursor::Show;
use ratatui::crossterm::event::{self, Event};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::{DefaultTerminal, Frame, Terminal};

use crate::cli::{DONE, INTERRUPTED};
use crate::config::Source;
use crate::git::{Git, Stop, StopLevel};
use app::{App, Effect, Msg};
use view::{TWO_PANES, Theme, draw, page};
use worker::Worker;

/// How long the loop waits for a key before it looks for results and signals.
const KEY_WAIT: Duration = Duration::from_millis(50);

/// Open the full screen view. Returns the exit code.
///
/// Standard input and output have to be a terminal. The config is read again on
/// every refresh, and a problem with it shows in the view. An error means that
/// the terminal could not be used, or that a thread panicked. Either way the
/// terminal is as before and no git runs when this returns.
pub fn run(source: Source) -> io::Result<u8> {
    let stop = Stop::default();
    stop.listen(INTERRUPTED)?;
    // Until the terminal is given back, signals only ask the loop to end.
    let Some(_running) = stop.hold() else {
        return Ok(INTERRUPTED);
    };
    let (tx, results) = mpsc::channel();
    // With this stop as well, so that a signal reaches git at once.
    let mut worker = Worker::new(Git::default().ending_with(&stop), source, tx);
    // The display is gone at the end of this, so the terminal is back before the
    // wait for git, which can take 2 seconds.
    let ended =
        Display::open().and_then(|mut display| follow(&mut display, &mut worker, &results, &stop));
    drop(worker);
    // Only now, because a signal can also come during that wait.
    if stop.level() != StopLevel::Run {
        // Also when the terminal went away, where an error may have come first.
        return Ok(INTERRUPTED);
    }
    ended
}

/// Draw what is known and act on keys until something ends the view. Returns
/// the exit code.
fn follow(
    display: &mut Display,
    worker: &mut Worker,
    results: &Receiver<Msg>,
    stop: &Stop,
) -> io::Result<u8> {
    let theme = Theme::new(std::env::var_os("NO_COLOR").as_deref());
    let events = read_events()?;
    let mut app = App::new();
    worker.perform(Effect::Refresh);
    let mut changed = true;
    loop {
        for result in results.try_iter() {
            changed = true;
            if let Some(code) = act(app.update(result), worker) {
                return Ok(code);
            }
        }
        if stop.level() != StopLevel::Run {
            return Ok(INTERRUPTED);
        }
        if let Some(panic) = display.panicked() {
            return Err(io::Error::other(format!("a thread {panic}")));
        }
        // Before the next key, so that a key always acts on what was shown.
        if changed {
            display.draw(|frame| {
                // The size that is drawn, which a resize event can lag behind.
                let area = frame.area();
                app.set_layout(area.width >= TWO_PANES, page(area.height));
                draw(frame, &app, app.searched(), theme);
            })?;
            changed = false;
        }
        match events.recv_timeout(KEY_WAIT) {
            Ok(Ok(Event::Key(key))) => {
                changed = true;
                if let Some(code) = act(app.update(Msg::Key(key)), worker) {
                    return Ok(code);
                }
            }
            Ok(Ok(Event::Resize(..))) => changed = true,
            // Mouse, focus and paste events are never asked for.
            Ok(Ok(_)) | Err(RecvTimeoutError::Timeout) => {}
            Ok(Err(error)) => return Err(error),
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("nothing reads the keys any more"));
            }
        }
    }
}

/// Have these effects done. Returns the exit code if one of them is to leave.
fn act(effects: Vec<Effect>, worker: &mut Worker) -> Option<u8> {
    for effect in effects {
        match effect {
            Effect::Quit => return Some(DONE),
            Effect::Interrupt => return Some(INTERRUPTED),
            Effect::Refresh | Effect::Open(_) => worker.perform(effect),
        }
    }
    None
}

/// Read keys and resizes on a thread of their own, which lasts until the
/// program ends or reading fails.
///
/// Works around Crossterm 0.29: once the terminal is gone its input functions,
/// with or without a time limit, never return and use a full core. The loop in
/// its `src/event/source/unix/mio.rs` goes on after an end of input and after
/// most errors.
fn read_events() -> io::Result<Receiver<io::Result<Event>>> {
    let (sender, events) = mpsc::channel();
    thread::Builder::new().spawn(move || {
        loop {
            let event = event::read();
            let failed = event.is_err();
            if sender.send(event).is_err() || failed {
                return;
            }
        }
    })?;
    Ok(events)
}

/// The terminal while the view has it. Dropping it gives the terminal back.
///
/// So does a panic on the thread that opened it, before the message is printed.
/// A panic on another thread prints nothing, because that would land on the
/// drawn screen. `panicked` has its message.
pub struct Display {
    /// Never dropped. Works around Ratatui, whose `Terminal` shows the cursor
    /// when dropped and prints an error if it cannot. That print panics when the
    /// terminal is gone. `give_back` shows the cursor.
    terminal: ManuallyDrop<DefaultTerminal>,
    /// Only for its `Drop`, and to look at `panicked`.
    hold: Hold,
}

/// What the panic hook shares with the display.
struct Shared {
    /// Whether the terminal still has to be given back.
    open: bool,
    /// The first panic on another thread.
    panicked: Option<String>,
}

struct Hold(Arc<Mutex<Shared>>);

impl Display {
    /// Take over the terminal, or leave it as it was.
    pub fn open() -> io::Result<Self> {
        enable_raw_mode()?;
        let hold = Hold::new();
        execute!(stdout(), EnterAlternateScreen)?;
        let terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
        Ok(Self {
            terminal: ManuallyDrop::new(terminal),
            hold,
        })
    }

    /// Draw one frame, at the size the window has now.
    pub fn draw(&mut self, render: impl FnOnce(&mut Frame)) -> io::Result<()> {
        self.terminal.draw(render).map(drop)
    }

    /// Where and why another thread panicked, if one did.
    pub fn panicked(&self) -> Option<String> {
        lock(&self.hold.0).panicked.clone()
    }
}

impl Hold {
    /// Watch for panics from here on.
    fn new() -> Self {
        let shared = Arc::new(Mutex::new(Shared {
            open: true,
            panicked: None,
        }));
        let for_hook = Arc::clone(&shared);
        let owner = thread::current().id();
        let before = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            let mut shared = lock(&for_hook);
            if shared.open && thread::current().id() != owner {
                // Only the first: a panic can cause others, in threads that wait
                // for the one that ended.
                shared.panicked.get_or_insert_with(|| info.to_string());
                return;
            }
            give_back(&mut shared);
            drop(shared);
            before(info);
        }));
        Self(shared)
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        give_back(&mut lock(&self.0));
    }
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Give the terminal back, once. If it is gone there is nobody to tell, so
/// errors are ignored, and one step that fails does not keep the other from
/// being tried.
fn give_back(shared: &mut Shared) {
    if !shared.open {
        return;
    }
    shared.open = false;
    let _ = disable_raw_mode();
    let _ = execute!(stdout(), LeaveAlternateScreen, Show);
}
