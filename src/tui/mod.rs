//! The full screen view: its event loop, and taking over the terminal and
//! giving it back.

pub mod app;
pub mod refresh;
pub mod view;
pub mod worker;

use std::io::{self, stdout};
use std::mem::ManuallyDrop;
use std::panic;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::cursor::Show;
use ratatui::crossterm::event::{self, Event};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::{DefaultTerminal, Frame, Terminal};
use rustix::process::{Signal, getpid, kill_process};

use crate::cli::{DONE, INTERRUPTED, discard_typed};
use crate::config::Source;
use crate::git::{Git, Stop, StopLevel};
use crate::platform::clock;
use app::{App, Effect, Msg};
use view::{Theme, draw};
use worker::Worker;

/// How long the loop waits for a key before it looks for results and signals.
const KEY_WAIT: Duration = Duration::from_millis(50);
/// How long a push question is on the screen before `y` can answer it. For the
/// person who types just as it appears. Keys from before are kept out by
/// `Question`, however late they arrive.
const ARM_AFTER: Duration = Duration::from_millis(250);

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
    let mut question = Question::default();
    loop {
        // Before the results, which are noted with this time.
        if let Some(code) = act(app.update(Msg::Tick(clock())), worker) {
            return Ok(code);
        }
        for result in results.try_iter() {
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
        if app.take_changed() {
            display.draw(|frame| {
                // The size that is drawn, which a resize event can lag behind.
                let area = frame.area();
                app.set_window(area.width, area.height);
                draw(frame, &app, app.searched(), theme);
            })?;
            // If the size was new, this drawing has it already.
            app.take_changed();
            question.drawn(app.needs_arming(), Instant::now());
        }
        if question.needs_wake(Instant::now(), &events.reads, discard_typed)? {
            wake_reader()?;
        }
        match events.inputs.recv_timeout(KEY_WAIT) {
            Ok(input) => {
                if let Some(code) = take(input, &mut app, worker, &mut question, discard_typed)? {
                    return Ok(code);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("nothing reads the keys any more"));
            }
        }
    }
}

/// How far a question on the screen is from being answered by `y`.
///
/// No key that was typed before the question was drawn may answer it. Waiting
/// and emptying the queues cannot ensure that: the thread that reads keys can
/// hold one for any length of time, and Crossterm can hold more behind it. So
/// once `ARM_AFTER` is over, what the terminal holds is thrown away, a new round
/// of reads begins, and the reader is woken with a signal that Crossterm
/// reports as a new size. Only a new size from a read of that round arms the
/// question.
///
/// This relies on Crossterm 0.29: `try_read` in its
/// `src/event/source/unix/mio.rs` first returns every key it has decoded, and
/// looks at the signal only when none is left. So all that was read before the
/// round began is in front of that new size, and is dropped.
#[derive(Default)]
struct Question {
    /// When it was first drawn. None if there is none or it is armed.
    since: Option<Instant>,
    round: Option<Round>,
}

/// The reads of which one has to report a new size.
struct Round {
    number: u64,
    /// When the reader was last woken for it. None if it has to be now.
    woken: Option<Instant>,
}

impl Question {
    /// Call after each drawing. Only the first one of a question counts, so
    /// that what causes more cannot put the answer off for ever.
    fn drawn(&mut self, unarmed: bool, now: Instant) {
        if unarmed {
            self.since.get_or_insert(now);
        } else {
            *self = Self::default();
        }
    }

    /// Whether to wake the reader now. Begins the round once it is time.
    ///
    /// The reader is woken again and again: a read that began before the round
    /// uses up a signal, and Crossterm can miss one that comes with a key.
    fn needs_wake(
        &mut self,
        now: Instant,
        reads: &AtomicU64,
        discard: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<bool> {
        let long_enough = |since| now.duration_since(since) >= ARM_AFTER;
        if !self.since.is_some_and(long_enough) {
            return Ok(false);
        }
        let round = match &mut self.round {
            Some(round) => round,
            None => {
                // In this order, or a read of the new round could find a key
                // that should be thrown away.
                discard()?;
                self.round.insert(Round {
                    number: reads.fetch_add(1, Ordering::SeqCst) + 1,
                    woken: None,
                })
            }
        };
        let recent = |woken| now.duration_since(woken) < KEY_WAIT;
        if round.woken.is_some_and(recent) {
            return Ok(false);
        }
        round.woken = Some(now);
        Ok(true)
    }

    /// Whether a new size from this read shows that no older key is left.
    fn is_settled_by(&mut self, read: u64) -> bool {
        let Some(round) = &mut self.round else {
            return false;
        };
        if read != round.number {
            round.woken = None;
        }
        read == round.number
    }
}

/// Make the reader report a new size, although it is the same one.
fn wake_reader() -> io::Result<()> {
    Ok(kill_process(getpid(), Signal::WINCH)?)
}

/// Act on one input. Returns the exit code if it ends the view.
fn take(
    input: Input,
    app: &mut App,
    worker: &mut Worker,
    question: &mut Question,
    discard: impl FnOnce() -> io::Result<()>,
) -> io::Result<Option<u8>> {
    let mut code = None;
    match input.event? {
        Event::Key(key) => code = act(app.update(Msg::Key(key)), worker),
        Event::Resize(columns, rows) => {
            // At once and not only with the next drawing, which would miss that
            // the window was too small for a moment.
            app.set_window(columns, rows);
            if app.needs_arming() && question.is_settled_by(input.read) {
                // Works around Crossterm 0.29, which can report a new size and
                // forget that there also was a key. It then finds that key only
                // together with the next one, which is too late to drop it.
                discard()?;
                app.arm();
            }
        }
        // Mouse, focus and paste events are never asked for.
        _ => {}
    }
    if !app.needs_arming() {
        // Answered, closed, armed or out of sight. If it comes into sight
        // again, it counts from its next drawing.
        *question = Question::default();
    }
    Ok(code)
}

/// Have these effects done. Returns the exit code if one of them is to leave.
fn act(effects: Vec<Effect>, worker: &mut Worker) -> Option<u8> {
    for effect in effects {
        match effect {
            Effect::Quit => return Some(DONE),
            Effect::Interrupt => return Some(INTERRUPTED),
            _ => worker.perform(effect),
        }
    }
    None
}

/// One thing that was read from the terminal.
struct Input {
    /// The round in which this read began.
    read: u64,
    event: io::Result<Event>,
}

/// What the reading thread sends, in the order it was read.
struct Events {
    inputs: Receiver<Input>,
    /// The number of the current round of reads.
    reads: Arc<AtomicU64>,
}

/// Read keys and resizes on a thread of their own, which lasts until the
/// program ends or reading fails.
///
/// Works around Crossterm 0.29: once the terminal is gone its input functions,
/// with or without a time limit, never return and use a full core. The loop in
/// its `src/event/source/unix/mio.rs` goes on after an end of input and after
/// most errors.
fn read_events() -> io::Result<Events> {
    let (sender, inputs) = mpsc::channel();
    let reads = Arc::new(AtomicU64::new(0));
    let current = Arc::clone(&reads);
    thread::Builder::new().spawn(move || {
        loop {
            // Before the read, so that a read with this number began after the
            // terminal was emptied for the round. It can still return a key that
            // Crossterm decoded earlier, but not a new size before that key.
            let read = current.load(Ordering::SeqCst);
            let event = event::read();
            let failed = event.is_err();
            if sender.send(Input { read, event }).is_err() || failed {
                return;
            }
        }
    })?;
    Ok(Events { inputs, reads })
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

#[cfg(test)]
mod tests {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::app::Overlay;
    use super::app::tests::unarmed_with;
    use super::*;
    use crate::status::sample;

    /// The loop's state with a question on the screen, and a time that only
    /// moves when told to.
    struct Rig {
        app: App,
        worker: Worker,
        question: Question,
        reads: AtomicU64,
        now: Instant,
        /// How often the terminal's own queue was emptied.
        discarded: usize,
    }

    impl Rig {
        /// The question has just been drawn for the first time.
        fn new() -> Self {
            let source = Source {
                path: "/none".into(),
                home: "/none".into(),
            };
            let mut rig = Self {
                app: unarmed_with(&[sample("api", 1, 0)]),
                worker: Worker::new(Git::default(), source, mpsc::channel().0),
                question: Question::default(),
                reads: AtomicU64::new(0),
                now: Instant::now(),
                discarded: 0,
            };
            rig.draw();
            rig
        }

        fn draw(&mut self) {
            self.question.drawn(self.app.needs_arming(), self.now);
        }

        /// Whether the reader is woken after this much more time.
        fn wakes_after(&mut self, time: Duration) -> bool {
            self.now += time;
            let discard = || {
                self.discarded += 1;
                Ok(())
            };
            let wakes = self.question.needs_wake(self.now, &self.reads, discard);
            wakes.unwrap()
        }

        fn take(&mut self, read: u64, event: Event) {
            let input = Input {
                read,
                event: Ok(event),
            };
            let discard = || {
                self.discarded += 1;
                Ok(())
            };
            let taken = take(
                input,
                &mut self.app,
                &mut self.worker,
                &mut self.question,
                discard,
            );
            assert_eq!(taken.unwrap(), None);
        }

        fn key(&mut self, read: u64, key: KeyCode) {
            self.take(read, Event::Key(KeyEvent::new(key, KeyModifiers::NONE)));
        }

        /// A `y` from this round of reads. Returns whether it pushes.
        fn yes(&mut self, read: u64) -> bool {
            self.key(read, KeyCode::Char('y'));
            self.app.running()
        }
    }

    const NORMAL: Event = Event::Resize(100, 30);
    const SMALL: Event = Event::Resize(79, 24);

    #[test]
    fn a_y_that_was_read_early_never_counts_however_late_it_comes() {
        let mut rig = Rig::new();
        assert!(!rig.wakes_after(ARM_AFTER - Duration::from_millis(1)));
        assert!(!rig.yes(0));
        assert!(rig.wakes_after(Duration::from_millis(1)));
        assert_eq!((rig.discarded, rig.reads.load(Ordering::SeqCst)), (1, 1));
        // The time is over and the queues are empty. The reader held these.
        for _ in 0..3 {
            assert!(!rig.yes(0));
        }
        // It was already waiting when the round began, so a key may be behind it.
        rig.take(0, NORMAL);
        assert!(rig.app.needs_arming() && !rig.yes(0));
        assert!(!rig.yes(1)); // decoded before, and only read now
        assert!(rig.wakes_after(Duration::ZERO)); // that size used the signal up
        assert_eq!(rig.discarded, 1);
        rig.take(1, NORMAL);
        assert!(!rig.app.needs_arming());
        // Again, for a key that Crossterm left in the terminal.
        assert_eq!(rig.discarded, 2);
        assert!(rig.yes(1));
    }

    #[test]
    fn a_sign_that_never_comes_never_arms_and_leaving_still_works() {
        let mut rig = Rig::new();
        for _ in 0..1000 {
            // Woken again each time, in case the signal was missed.
            assert!(rig.wakes_after(ARM_AFTER));
            assert!(!rig.wakes_after(KEY_WAIT / 2));
            rig.draw();
            assert!(!rig.yes(1));
        }
        assert!(rig.app.needs_arming());
        rig.key(0, KeyCode::Esc);
        assert!(matches!(rig.app.overlay, Overlay::None));
        assert!(!rig.wakes_after(ARM_AFTER));
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let mut rig = Rig::new();
        let input = Input {
            read: 0,
            event: Ok(Event::Key(ctrl_c)),
        };
        let taken = take(
            input,
            &mut rig.app,
            &mut rig.worker,
            &mut rig.question,
            || Ok(()),
        );
        assert_eq!(taken.unwrap(), Some(INTERRUPTED));
    }

    #[test]
    fn a_question_hidden_between_two_drawings_starts_over() {
        // Armed, in the middle of its time, and while the reader is awaited.
        for stage in 0..3 {
            let mut rig = Rig::new();
            if stage == 1 {
                rig.now += ARM_AFTER / 2;
            } else {
                assert!(rig.wakes_after(ARM_AFTER));
            }
            if stage == 2 {
                rig.take(1, NORMAL);
                assert!(!rig.app.needs_arming());
            }
            // The size may even come from the awaited read.
            rig.take(1, SMALL);
            rig.take(1, NORMAL);
            assert!(!rig.yes(1), "{stage}");
            // Nothing counts before the next drawing, which is due, and then all
            // of the time.
            assert!(!rig.wakes_after(ARM_AFTER * 2), "{stage}");
            assert!(rig.app.take_changed(), "{stage}");
            rig.draw();
            assert!(!rig.wakes_after(ARM_AFTER / 2), "{stage}");
            assert!(rig.wakes_after(ARM_AFTER / 2), "{stage}");
            // A sign from before is no sign now.
            let round = rig.reads.load(Ordering::SeqCst);
            rig.take(round - 1, NORMAL);
            assert!(!rig.yes(round), "{stage}");
            rig.take(round, NORMAL);
            assert!(rig.yes(round), "{stage}");
        }
    }

    #[test]
    fn input_that_never_pauses_does_not_keep_it_from_arming() {
        let mut rig = Rig::new();
        // Each step of the loop takes one key, so signals and results are looked
        // at in between.
        let mut keys = 0;
        while !rig.wakes_after(Duration::from_millis(1)) {
            assert!(!rig.yes(0));
            rig.draw();
            keys += 1;
        }
        assert_eq!(Duration::from_millis(keys + 1), ARM_AFTER);
        for _ in 0..100 {
            assert!(!rig.yes(1));
        }
        rig.take(1, NORMAL);
        assert!(rig.yes(1));
    }

    #[test]
    fn waking_the_reader_draws_nothing_and_arming_draws_once() {
        let mut rig = Rig::new();
        rig.take(0, NORMAL);
        rig.app.take_changed(); // the first size it is told
        for second in 0..100 {
            assert!(rig.wakes_after(ARM_AFTER));
            // Woken for a read of an earlier round, with the timer going on.
            rig.take(0, NORMAL);
            let tick = Msg::Tick(Duration::from_secs(second));
            assert_eq!(rig.app.update(tick), []);
            assert!(!rig.app.take_changed() && rig.app.needs_arming());
        }
        rig.take(1, NORMAL);
        assert!(rig.app.take_changed() && !rig.app.take_changed());
        assert!(!rig.app.needs_arming());
    }
}
