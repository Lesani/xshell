//! Diagnostics of the shared crates (`xshell-protocol`, `xshell-hostlink`, …): a line on
//! stderr, unless the program set a sink. The Desktop sets one, so these lines get a
//! timestamp and also reach its log file (Lesani/xshell#155); the Daemon sets none (its
//! stderr is its log file already).

use std::sync::OnceLock;

/// Where [`diag!`](crate::diag) lines go instead of stderr.
pub type Sink = fn(std::fmt::Arguments<'_>);

static SINK: OnceLock<Sink> = OnceLock::new();

/// Send every later diagnostic to `sink`. Only the first call counts; `false` for later ones.
pub fn set_sink(sink: Sink) -> bool {
    SINK.set(sink).is_ok()
}

#[doc(hidden)]
pub fn write(msg: std::fmt::Arguments<'_>) {
    match SINK.get() {
        Some(sink) => write_to(*sink, msg),
        None => eprintln!("{msg}"),
    }
}

thread_local! {
    /// This thread is inside the sink.
    static IN_SINK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `msg` to `sink`, or to stderr when the sink is already running on this thread (it called
/// `diag!` itself) or panics: a faulty sink never recurses or unwinds into the caller.
/// (A release build that aborts on panic still ends in the panic hook.)
fn write_to(sink: Sink, msg: std::fmt::Arguments<'_>) {
    if IN_SINK.with(|s| s.replace(true)) {
        eprintln!("{msg}");
        return;
    }
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink(msg)));
    IN_SINK.with(|s| s.set(false));
    if r.is_err() {
        eprintln!("{msg}");
    }
}

/// `diag!("xshell: …", …)`: like `eprintln!`, through the program's sink when it set one.
#[macro_export]
macro_rules! diag {
    ($($arg:tt)*) => {
        $crate::diag::write(format_args!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        static CALLS: Cell<u32> = const { Cell::new(0) };
    }

    fn recursive(msg: std::fmt::Arguments<'_>) {
        CALLS.with(|c| c.set(c.get() + 1));
        // A sink that logs through `diag!` again: the inner call goes to stderr.
        write_to(recursive, msg);
    }

    fn panicking(_: std::fmt::Arguments<'_>) {
        CALLS.with(|c| c.set(c.get() + 1));
        panic!("sink failed");
    }

    #[test]
    fn a_sink_that_calls_diag_runs_once() {
        CALLS.with(|c| c.set(0));
        write_to(recursive, format_args!("one"));
        assert_eq!(CALLS.with(Cell::get), 1);
        // The guard is reset: the next line reaches the sink again.
        write_to(recursive, format_args!("two"));
        assert_eq!(CALLS.with(Cell::get), 2);
    }

    #[test]
    fn a_panicking_sink_does_not_unwind_into_the_caller() {
        CALLS.with(|c| c.set(0));
        write_to(panicking, format_args!("one"));
        write_to(panicking, format_args!("two"));
        assert_eq!(CALLS.with(Cell::get), 2);
    }
}
