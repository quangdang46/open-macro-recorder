//! Shared harness for lib tests that create real Slint components.
//!
//! The Slint platform is bound to the thread that first initializes
//! it: the platform context is thread-local, the event-loop proxy
//! it registers is process-global and can only be set once, and
//! the winit event loop behind it cannot be recreated at all
//! ("EventLoop can't be recreated"). libtest runs every test on
//! its own thread, so when several component-creating tests share
//! one test process, whichever runs first initializes the platform
//! on its (short-lived) thread and every later one fails to
//! initialize it again on theirs — each such test passes alone in
//! a fresh process but fails in the full suite. A plain serial
//! lock cannot fix that, because the tests still run on different
//! threads one after another.
//!
//! Instead, all component-creating tests dispatch their body to one
//! dedicated, process-lifetime UI thread. The platform initializes
//! exactly once, on that thread, and the bodies run serially there
//! (one thread, jobs in arrival order), so no two forms are ever
//! alive at once and no body ever touches the platform from the
//! wrong thread. Panics are caught on the UI thread and resumed on
//! the calling test thread, so assertion failures report exactly
//! as they would without the harness and one failing body does not
//! poison the thread for the next test.
//!
//! Any new lib test that constructs a Slint component (or otherwise
//! initializes the platform — including indirectly, e.g. a panic
//! path that reports through a real exception dialog) must run its
//! body through [`run_on_ui_thread`]; everything the body creates — components,
//! `Rc`s, callbacks — must be created inside the body, since only
//! the body itself crosses threads.

use std::sync::{mpsc, Mutex, OnceLock};

type Job = Box<dyn FnOnce() + Send + 'static>;

thread_local! {
    /// Set on the dedicated UI thread so a (hypothetical) nested
    /// dispatch runs inline instead of deadlocking on itself.
    static ON_UI_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn job_sender() -> &'static Mutex<mpsc::Sender<Job>> {
    static SENDER: OnceLock<Mutex<mpsc::Sender<Job>>> = OnceLock::new();
    SENDER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("ui-test-harness".to_string())
            .spawn(move || {
                ON_UI_THREAD.with(|flag| flag.set(true));
                // The sender lives in a static, so this loop runs
                // for the life of the test process; the thread is
                // intentionally never joined.
                while let Ok(job) = rx.recv() {
                    job();
                }
            })
            .expect("spawn ui-test-harness thread");
        Mutex::new(tx)
    })
}

/// Run `body` on the dedicated UI thread and wait for it to finish,
/// resuming any panic it raised on the calling thread.
pub(crate) fn run_on_ui_thread(body: impl FnOnce() + Send + 'static) {
    if ON_UI_THREAD.with(|flag| flag.get()) {
        body();
        return;
    }
    let (done_tx, done_rx) = mpsc::channel::<Result<(), Box<dyn std::any::Any + Send + 'static>>>();
    let job: Job = Box::new(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
        // The caller may have given up only if it panicked sending,
        // which it cannot; ignore a disconnected receiver anyway so
        // the UI thread itself never panics here.
        let _ = done_tx.send(result);
    });
    job_sender()
        .lock()
        .expect("ui-test-harness sender lock poisoned")
        .send(job)
        .expect("ui-test-harness thread died before accepting a test body");
    match done_rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(payload)) => std::panic::resume_unwind(payload),
        Err(_) => panic!("ui-test-harness thread died while running a test body"),
    }
}
