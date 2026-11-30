//! The private stack of keyed operations (`rtci-crypto/src/key_stack.rs`, docs/key-erasure.md;
//! RFC 7714 section 13.1: "All keys MUST be properly erased when no longer needed").
//!
//! An operation here stands for a provider's keyed call: it writes a mark over part of its
//! frame, as a provider leaves a form of its key in its own. The tests then look at the
//! private stacks themselves (the process owns that memory, so they are read directly, on
//! every platform): the mark is where the operation ran, stays there while no key is retired,
//! and is gone once one is, on the thread that retires it, on an idle thread, on a thread that
//! was inside another operation, after a panic and after the thread ended.
//!
//! A process of its own (an integration test), so that no other test retires a key meanwhile;
//! the tests still run one at a time, since every retirement wipes every stack.

#![cfg(feature = "test-support")]

use std::ops::Range;
use std::sync::{Mutex, MutexGuard, mpsc};

use rtci_crypto::key_stack::{self, Mechanism, test_support as stacks};

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

const MARK: u8 = 0xc7;

/// Fills `N` bytes of its own frame with `MARK` and returns where they are.
#[inline(never)]
fn leave_marks<const N: usize>() -> usize {
    let mut area = [0u8; N];
    for byte in area.iter_mut() {
        // SAFETY: a valid, aligned, exclusive reference into `area`.
        unsafe { std::ptr::write_volatile(byte, MARK) };
    }
    std::hint::black_box(&mut area);
    area.as_ptr() as usize
}

/// [`leave_marks`] below a frame of 256 bytes, so that the marks lie well below the caller.
#[inline(never)]
fn leave_marks_deeper<const N: usize>() -> usize {
    let mut pad = [0u8; 256];
    std::hint::black_box(&mut pad);
    leave_marks::<N>()
}

/// How many of the `len` bytes at `at` hold `MARK`. For dead frames of the calling thread's
/// current stack only.
#[inline(always)]
fn marks_at(at: usize, len: usize) -> usize {
    let mut marks = 0;
    let mut offset = 0;
    while offset < len {
        // SAFETY: stack this thread owns, below its current frame; read, never written.
        if unsafe { std::ptr::read_volatile((at + offset) as *const u8) } == MARK {
            marks += 1;
        }
        offset += 1;
    }
    marks
}

/// How many bytes of the private stack at `range` hold `MARK` and how many are not zero;
/// `None` while a thread is on it.
fn held_in(range: &Range<usize>) -> Option<(usize, usize)> {
    let mut found = None;
    let mut known = false;
    stacks::each_stack(|seen| {
        if seen.range == *range {
            known = true;
            found = seen.bytes.map(|bytes| {
                (
                    bytes.iter().filter(|&&b| b == MARK).count(),
                    bytes.iter().filter(|&&b| b != 0).count(),
                )
            });
        }
    });
    assert!(known, "no private stack at {range:#x?}");
    found
}

/// This thread's private stack, clean; `None` (and a line saying so) where the build has none.
fn clean_stack(test: &str) -> Option<Range<usize>> {
    let Some(range) = stacks::this_thread() else {
        println!("KEY STACK {test}: no private stack in this build: nothing to measure");
        assert_eq!(key_stack::mechanism(), Mechanism::Overwrite);
        return None;
    };
    key_stack::key_retired();
    assert_eq!(held_in(&range), Some((0, 0)), "a clean stack to start from");
    Some(range)
}

/// The targets that have the private stack use it, and a thread gets one; elsewhere, and with
/// `--cfg rtci_key_stack_fallback`, the mechanism is the overwrite.
#[test]
fn the_private_stack_is_the_mechanism_where_the_target_has_it() {
    let _serial = serial();
    let expected = if cfg!(all(
        not(miri),
        not(rtci_key_stack_fallback),
        any(
            all(
                target_arch = "x86_64",
                any(
                    all(target_os = "linux", target_env = "gnu"),
                    target_os = "macos",
                    all(target_os = "windows", target_env = "msvc")
                )
            ),
            all(
                target_arch = "aarch64",
                any(
                    all(target_os = "linux", target_env = "gnu"),
                    target_os = "macos"
                )
            )
        )
    )) {
        Mechanism::PrivateStack
    } else {
        Mechanism::Overwrite
    };
    assert_eq!(key_stack::mechanism(), expected);
    assert_eq!(
        stacks::this_thread().is_some(),
        expected == Mechanism::PrivateStack,
        "a thread has a private stack exactly where the mechanism is the private stack"
    );
    println!("KEY STACK mechanism: {expected:?}");
}

/// A record operation runs with its frames inside the thread's private stack, and its value
/// comes back.
#[test]
fn a_record_operation_runs_on_the_threads_private_stack() {
    let _serial = serial();
    let Some(range) = clean_stack("record") else {
        return;
    };
    let here = 0u8;
    let outside = std::hint::black_box(&raw const here) as usize;
    assert!(
        !range.contains(&outside),
        "the test's own frame is on the ordinary stack"
    );
    let inside = stacks::record(leave_marks::<1024>);
    assert!(
        range.contains(&inside),
        "the operation's frame at {inside:#x} is not in the private stack {range:#x?}: it ran \
         on the ordinary stack"
    );
    assert_eq!(stacks::record(|| 7u32), 7);
    assert_eq!(stacks::record(|| [1u8, 2, 3]), [1, 2, 3]);
}

/// What an operation leaves stays on the private stack (no fill after the operation) until a
/// key is retired, and is gone when `key_retired` returns.
#[test]
fn retiring_a_key_wipes_what_operations_left_on_this_threads_stack() {
    let _serial = serial();
    let Some(range) = clean_stack("retire") else {
        return;
    };
    stacks::record(leave_marks::<1024>);
    let (marks, _) = held_in(&range).expect("an idle stack");
    assert!(
        marks >= 1024,
        "{marks} marks on the private stack after the operation: it did not run there, or it \
         was wiped without a key being retired"
    );
    key_stack::key_retired();
    assert_eq!(
        held_in(&range),
        Some((0, 0)),
        "marks and non-zero bytes left on the private stack after a key was retired"
    );
}

/// A key retired on one thread wipes the private stack of another thread that is idle.
#[test]
fn a_key_retired_on_another_thread_wipes_an_idle_stack() {
    let _serial = serial();
    if clean_stack("idle").is_none() {
        return;
    }
    let (ready, at) = mpsc::channel();
    let (release, wait) = mpsc::channel::<()>();
    let worker = std::thread::spawn(move || {
        let range = stacks::this_thread().expect("a private stack");
        stacks::record(leave_marks::<1024>);
        ready.send(range).expect("the test thread");
        // Idle, and alive: its stack stays mapped and registered.
        wait.recv().expect("the test thread");
    });
    let range = at.recv().expect("the worker");
    let (marks, _) = held_in(&range).expect("an idle stack");
    assert!(marks >= 1024, "{marks} marks on the idle worker's stack");
    key_stack::key_retired();
    assert_eq!(
        held_in(&range),
        Some((0, 0)),
        "the idle worker's private stack after a key was retired on another thread"
    );
    release.send(()).expect("the worker");
    worker.join().expect("the worker");
}

/// A key retired inside a key set-up (a temporary key of a derivation) is carried out when the
/// set-up returns: the other threads' stacks are swept then, once.
#[test]
fn a_key_retired_inside_a_setup_is_carried_out_when_the_setup_returns() {
    let _serial = serial();
    if clean_stack("retired inside a set-up").is_none() {
        return;
    }
    let (ready, at) = mpsc::channel();
    let (release, wait) = mpsc::channel::<()>();
    let worker = std::thread::spawn(move || {
        let range = stacks::this_thread().expect("a private stack");
        stacks::record(leave_marks::<1024>);
        ready.send(range).expect("the test thread");
        wait.recv().expect("the test thread");
    });
    let range = at.recv().expect("the worker");
    let inside = stacks::setup(|| {
        leave_marks::<64>();
        key_stack::key_retired();
        held_in(&range)
    });
    let (marks, _) = inside.expect("an idle stack");
    assert!(
        marks >= 1024,
        "{marks} marks on the idle worker's stack while the set-up was still running"
    );
    assert_eq!(
        held_in(&range),
        Some((0, 0)),
        "the idle worker's private stack after the set-up that retired a key returned"
    );
    release.send(()).expect("the worker");
    worker.join().expect("the worker");
}

/// A key retired while a thread is inside an operation cannot wipe that thread's stack from
/// outside; the thread wipes it before the operation returns.
#[test]
fn a_key_retired_while_a_stack_is_in_use_is_wiped_when_the_operation_returns() {
    let _serial = serial();
    if clean_stack("in use").is_none() {
        return;
    }
    let (ready, at) = mpsc::channel();
    let (release, wait) = mpsc::channel::<()>();
    let worker = std::thread::spawn(move || {
        let range = stacks::this_thread().expect("a private stack");
        // The retired key's operation: it has returned, its marks are on the stack.
        stacks::record(leave_marks::<1024>);
        // Another operation, in which the thread stays while the key is retired.
        let inside = (ready.clone(), range, &wait);
        stacks::record(move || {
            leave_marks::<512>();
            inside.0.send(Some(inside.1)).expect("the test thread");
            inside.2.recv().is_ok()
        });
        ready.send(None).expect("the test thread");
        // Idle, and alive, until the test has read the stack: a thread that ends takes its
        // stack with it.
        wait.recv().expect("the test thread");
    });
    let range = at.recv().expect("the worker").expect("the range");
    assert_eq!(held_in(&range), None, "the worker is on its stack");
    key_stack::key_retired();
    assert_eq!(
        held_in(&range),
        None,
        "the worker is still on its stack: it was not wiped from here"
    );
    release.send(()).expect("the worker");
    assert!(at.recv().expect("the worker").is_none());
    assert_eq!(
        held_in(&range),
        Some((0, 0)),
        "the worker's private stack after its operation returned: a key was retired while it \
         was in use, so it must have wiped it on the way out"
    );
    release.send(()).expect("the worker");
    worker.join().expect("the worker");
}

/// An operation started on the private stack runs in place: a record operation inside a key
/// set-up, a set-up inside a set-up (which wipes below itself when it returns), and
/// `scrub_stack`'s wipe.
#[test]
fn nested_operations_run_in_place() {
    let _serial = serial();
    let Some(range) = clean_stack("nested") else {
        return;
    };
    let (outer, inner) = stacks::setup(|| {
        let outer = leave_marks::<64>();
        let inner = stacks::record(leave_marks_deeper::<64>);
        (outer, inner)
    });
    assert!(
        range.contains(&outer),
        "the set-up ran on the private stack"
    );
    assert!(
        range.contains(&inner),
        "the nested record operation ran on the private stack"
    );
    assert!(inner < outer, "the nested operation's frame lies below");

    // Without a wipe the marks are still there when the nested operation has returned (so the
    // reading below sees what a wipe removes) ...
    let left = stacks::setup(|| {
        let at = stacks::record(leave_marks_deeper::<1024>);
        marks_at(at, 1024)
    });
    assert_eq!(left, 1024, "a nested record operation's marks, no wipe yet");
    // ... a nested set-up wipes below itself ...
    let left = stacks::setup(|| {
        let at = stacks::setup(leave_marks_deeper::<1024>);
        marks_at(at, 1024)
    });
    assert_eq!(
        left, 0,
        "marks left below a nested set-up that has returned"
    );
    // ... and so does the wipe `scrub_stack` makes on a private stack.
    let (on_private, left) = stacks::setup(|| {
        let at = stacks::record(leave_marks_deeper::<1024>);
        let on_private = stacks::scrub_in_place();
        (on_private, marks_at(at, 1024))
    });
    assert!(
        on_private,
        "the thread is on its private stack inside a set-up"
    );
    assert_eq!(
        left, 0,
        "marks left below `scrub_stack` on the private stack"
    );
    assert!(
        !stacks::scrub_in_place(),
        "the thread is on the ordinary stack again"
    );
    assert_eq!(
        held_in(&range),
        Some((0, 0)),
        "a set-up wipes the stack when it returns"
    );
}

/// A key set-up starts on a clean private stack (what record operations left is wiped first)
/// and leaves a clean one.
#[test]
fn a_key_setup_starts_and_ends_with_a_clean_stack() {
    let _serial = serial();
    let Some(range) = clean_stack("set-up") else {
        return;
    };
    let at = stacks::record(leave_marks_deeper::<1024>);
    let (marks, _) = held_in(&range).expect("an idle stack");
    assert!(marks >= 1024, "{marks} marks before the set-up");
    let left = stacks::setup(|| marks_at(at, 1024));
    assert_eq!(
        left, 0,
        "marks of an earlier operation seen from inside a set-up"
    );
    stacks::setup(leave_marks_deeper::<1024>);
    assert_eq!(
        held_in(&range),
        Some((0, 0)),
        "the private stack after a set-up, no key retired"
    );
}

/// What an operation touches of its stack of its own accord, counted, in the configuration
/// the benchmarks run (nothing turned on but the counters): a record operation and a
/// retirement with nothing to wipe write and read nothing; an empty key set-up wipes no more
/// than its declared depth and reads no more than the kilobyte below its mark. (The depth
/// measurement once read the whole stack on every set-up, in the benchmarks too: 72 µs each,
/// bench run 46407724361.)
#[test]
fn an_empty_setup_wipes_no_more_than_its_declared_depth() {
    let _serial = serial();
    if clean_stack("counted").is_none() {
        return;
    }
    // What `stacks::setup` and `stacks::record` declare (4 KiB), with the switch's own frames.
    const DECLARED: usize = 4096 + 512;
    let counted = |work: &dyn Fn()| {
        stacks::count_bytes(true);
        let (wiped, read) = stacks::bytes_wiped_and_read();
        work();
        let (wiped_after, read_after) = stacks::bytes_wiped_and_read();
        stacks::count_bytes(false);
        (wiped_after - wiped, read_after - read)
    };
    assert_eq!(
        counted(&|| stacks::record(|| ())),
        (0, 0),
        "a record operation wipes and reads nothing"
    );
    key_stack::key_retired();
    assert_eq!(counted(&stacks::empty_record), (0, 0));
    key_stack::key_retired();
    assert_eq!(
        counted(&key_stack::key_retired),
        (0, 0),
        "a retirement with nothing to wipe"
    );
    let (wiped, read) = counted(&|| stacks::setup(|| ()));
    println!("KEY STACK counted: an empty set-up wiped {wiped} bytes and read {read}");
    assert!(wiped > 0, "a set-up wipes when it returns");
    assert!(
        wiped <= DECLARED,
        "an empty set-up wiped {wiped} bytes, more than the {DECLARED} it declares"
    );
    assert!(
        read <= 1024,
        "an empty set-up read {read} bytes of its stack, more than the kilobyte below its mark"
    );
    // A set-up with `scrub_stack`'s wipe inside it: twice the declared depth at most.
    let (wiped, read) = counted(&|| {
        stacks::empty_setup();
    });
    assert!(
        wiped <= 2 * DECLARED && read <= 1024,
        "{wiped} wiped, {read} read"
    );
}

/// A panic inside an operation is caught on the private stack and goes on from the ordinary
/// one; the stack is wiped on that path and usable afterwards.
#[test]
fn a_panic_inside_an_operation_leaves_a_clean_usable_stack() {
    let _serial = serial();
    let Some(range) = clean_stack("panic") else {
        return;
    };
    for setup in [false, true] {
        let caught = std::panic::catch_unwind(|| {
            let work = || {
                leave_marks::<1024>();
                if std::hint::black_box(true) {
                    panic!("inside the operation");
                }
            };
            if setup {
                stacks::setup(work);
            } else {
                stacks::record(work);
            }
        });
        let panic = caught.expect_err("the panic reaches the caller");
        assert_eq!(
            panic.downcast_ref::<&str>().copied(),
            Some("inside the operation")
        );
        assert_eq!(
            held_in(&range),
            Some((0, 0)),
            "the private stack after an operation panicked (set-up: {setup})"
        );
        let inside = stacks::record(leave_marks::<64>);
        assert!(range.contains(&inside), "the stack is usable again");
        key_stack::key_retired();
    }
}

/// A backtrace taken on the private stack walks back through the switch without a fault.
#[test]
fn a_backtrace_can_be_taken_on_the_private_stack() {
    let _serial = serial();
    if clean_stack("backtrace").is_none() {
        return;
    }
    // Captured on the private stack (the walk through the switch); resolved to text here.
    let trace = stacks::setup(std::backtrace::Backtrace::force_capture);
    let frames = trace.to_string().lines().count();
    println!("KEY STACK backtrace: {frames} lines");
    assert!(frames > 0);
}

/// An operation may use several pages of the private stack (on Windows each new page goes
/// through the stack probe, which reads the stack bounds the switch set), and one that goes
/// deeper than it declared is still wiped whole.
#[test]
fn an_operation_deeper_than_declared_is_wiped_whole() {
    let _serial = serial();
    let Some(range) = clean_stack("deeper") else {
        return;
    };
    let before = key_stack::depth_exceeded();
    stacks::record(leave_marks::<512>);
    key_stack::key_retired();
    assert_eq!(held_in(&range), Some((0, 0)));
    assert_eq!(
        key_stack::depth_exceeded(),
        before,
        "an operation within its declared depth was counted as exceeding it"
    );
    // Declared 4 KiB, uses more than 12 KiB.
    let inside = stacks::record(leave_marks::<{ 3 * 4096 }>);
    assert!(range.contains(&inside));
    let (marks, _) = held_in(&range).expect("an idle stack");
    assert!(marks >= 3 * 4096, "{marks} marks");
    key_stack::key_retired();
    assert_eq!(
        held_in(&range),
        Some((0, 0)),
        "bytes left by an operation that went deeper than it declared"
    );
    assert!(
        key_stack::depth_exceeded() > before,
        "the wipe did not notice that an operation went deeper than declared"
    );
}

/// A thread's private stack is unregistered (wiped and unmapped) when the thread ends.
#[test]
fn a_threads_stack_goes_when_the_thread_ends() {
    let _serial = serial();
    if clean_stack("thread exit").is_none() {
        return;
    }
    // By its range, not by counting stacks: the thread of the test that ran before this one
    // may still be ending, and its stack goes whenever it does (macOS, run 46407745962).
    let (ready, at) = mpsc::channel();
    let (release, wait) = mpsc::channel::<()>();
    let worker = std::thread::spawn(move || {
        let range = stacks::this_thread().expect("a private stack");
        stacks::record(leave_marks::<1024>);
        ready.send(range).expect("the test thread");
        wait.recv().expect("the test thread");
    });
    let range = at.recv().expect("the worker");
    let registered =
        |range: &Range<usize>| stacks::stacks().iter().any(|(known, ..)| known == range);
    assert!(registered(&range), "the worker's stack is registered");
    release.send(()).expect("the worker");
    worker.join().expect("the worker");
    // No thread makes a stack meanwhile (the other tests wait for this one), so the range is
    // not one a new stack took.
    assert!(
        !registered(&range),
        "the ended thread's stack is still registered"
    );
    // Nothing dirty is left behind in the count either: a retirement has nothing to do.
    key_stack::key_retired();
}

/// Many threads at once: operations, set-ups and retirements interleaved; every value comes
/// back, and after a last retirement no stack holds anything.
#[test]
fn many_threads_operate_and_retire_at_once() {
    let _serial = serial();
    if clean_stack("many threads").is_none() {
        return;
    }
    const THREADS: usize = 16;
    const ROUNDS: usize = 300;
    let (ready, at) = mpsc::channel();
    let start = std::sync::Arc::new(std::sync::Barrier::new(THREADS));
    let mut workers = Vec::new();
    let mut releases = Vec::new();
    for id in 0..THREADS {
        let ready = ready.clone();
        let start = start.clone();
        let (release, wait) = mpsc::channel::<()>();
        releases.push(release);
        workers.push(std::thread::spawn(move || {
            let range = stacks::this_thread().expect("a private stack");
            start.wait();
            for round in 0..ROUNDS {
                let value = stacks::record(|| {
                    leave_marks::<256>();
                    round * 31 + id
                });
                assert_eq!(value, round * 31 + id);
                if round % 7 == id % 7 {
                    key_stack::key_retired();
                }
                if round % 5 == id % 5 {
                    let value = stacks::setup(|| {
                        leave_marks::<128>();
                        stacks::record(leave_marks::<64>);
                        round + id
                    });
                    assert_eq!(value, round + id);
                }
            }
            stacks::record(leave_marks::<256>);
            ready.send(range).expect("the test thread");
            wait.recv().expect("the test thread");
        }));
    }
    let ranges: Vec<_> = (0..THREADS).map(|_| at.recv().expect("a worker")).collect();
    key_stack::key_retired();
    for range in &ranges {
        assert_eq!(
            held_in(range),
            Some((0, 0)),
            "a worker's private stack after the last retirement"
        );
    }
    for release in releases {
        release.send(()).expect("a worker");
    }
    for worker in workers {
        worker.join().expect("a worker");
    }
}

/// The fallback (targets without a private stack; here forced): the operation runs on the
/// ordinary stack, and the stack below it is overwritten when it has returned.
#[test]
fn the_fallback_runs_on_the_ordinary_stack_and_overwrites_it() {
    let _serial = serial();
    let private = stacks::this_thread();
    stacks::force_overwrite(true);
    let at = stacks::record(leave_marks_deeper::<1024>);
    // Read at once, with no call in between: a call's frame would overwrite the area.
    let left = marks_at(at, 1024);
    stacks::force_overwrite(false);
    if let Some(range) = private {
        assert!(
            !range.contains(&at),
            "with the fallback forced the operation still ran on the private stack"
        );
    }
    assert_eq!(
        left, 0,
        "marks left in the dead frames of the ordinary stack: the fallback did not overwrite \
         the stack below the operation"
    );
    // A set-up takes the fallback the same way.
    stacks::force_overwrite(true);
    let at = stacks::setup(leave_marks_deeper::<1024>);
    let left = marks_at(at, 1024);
    stacks::force_overwrite(false);
    assert_eq!(left, 0, "marks left below a set-up that took the fallback");
}
