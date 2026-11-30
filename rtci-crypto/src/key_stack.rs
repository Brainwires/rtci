//! Keyed operations on a private stack.
//!
//! A provider's keyed operation leaves forms of its key in its own stack frames (AWS-LC's
//! AEAD and HMAC, ring's ChaCha20-Poly1305 and portable AES-GCM, RustCrypto's portable AES and
//! SHA-1; docs/key-erasure.md). Left in the dead frames of an ordinary stack, those bytes do
//! not stay there: a later value built over the frames and moved into the heap carries them in
//! the bytes no field writes, into a block that can be freed, unerased, before the key is
//! retired. RFC 7714 section 13.1 ("All keys MUST be properly erased when no longer needed")
//! then cannot be met at retirement, which is why each such operation used to be followed by
//! an overwrite of the stack below it.
//!
//! Here the operation runs with the stack pointer inside a region no other code runs on: one
//! private stack per thread, made on the thread's first keyed operation. What the operation
//! spills stays in that region until it is wiped, and it is wiped when a key is retired
//! ([`key_retired`]), not after every record.
//!
//! # What is guaranteed, and why
//!
//! Terms. A stack is *held* by its thread from `native::enter` to `native::Stack::leave`
//! of its outermost operation (`OWNER` in its state word), and by a thread that wipes it from
//! elsewhere for the duration of the wipe (`WIPER`). Only the stack's own thread sets `OWNER`;
//! `WIPER` is set only with the registry lock held. Both are taken with a compare-and-swap on
//! the one state word, so at most one is set at any instant, and the memory of a stack is only
//! ever written by whoever holds it.
//!
//! 1. **Containment.** While a record operation runs, the stack pointer is inside the private
//!    region, so every frame of the operation, the provider's included, lies there. What
//!    crosses back to the ordinary stack is the operation's result, a `Plain` value (every
//!    byte initialised, so no stale byte travels in it), written through a pointer. A set-up
//!    operation (`setup`, `crypto::on_erased_stack`) starts on a clean (all zero) private
//!    stack and may return any value: bytes of that value no field writes were zero when the
//!    frames that built it were entered.
//! 2. **Retirement.** [`key_retired`] returns only when every registered stack is, or was at
//!    some instant during the call, in one of two conditions: wiped (all zero), or held by its
//!    own thread with `REQUEST` set. Proof: the call visits every stack under the registry
//!    lock and loops on that stack's state word until one compare-and-swap succeeds: idle and
//!    dirty to `WIPER` (it then wipes and clears the word), or `OWNER` to `OWNER | REQUEST`;
//!    a word that reads zero is a stack that was wiped and not used since. `DIRTY_STACKS`
//!    only lets the call return early when no stack is dirty: it is raised before an
//!    operation runs on a clean stack and lowered after a wipe has finished.
//!    A call made from inside a key set-up of the calling thread is deferred to the moment
//!    that set-up returns (it wipes its own stack then, and sweeps the others once): the
//!    temporary keys of a derivation are dropped inside it, one sweep each otherwise.
//! 3. **A stack in use.** A thread that leaves its outermost operation with `REQUEST` set
//!    wipes its stack before it releases it: the release is a compare-and-swap that expects
//!    the word without `REQUEST`, so a request set at any instant before the release is seen.
//!    A set-up operation wipes on leaving in any case, and so does one that panicked.
//! 4. **Why that is enough.** The key being retired is no longer used by anyone (the caller
//!    owns it: `Drop`, or `&mut` access to the object that held it), so every operation that
//!    used it returned before [`key_retired`] was called, and what such an operation left is
//!    on a stack that was dirty at that time. Each such stack is wiped before the call
//!    returns, or, if its thread is inside another operation at that instant, before that
//!    operation returns (3).
//! 5. **Thread exit.** A thread's stack is wiped, unregistered and unmapped when the thread
//!    ends (a thread-local destructor); the registry lock keeps a sweep from touching a stack
//!    that is being unmapped.
//!
//! What a wipe covers: from the lowest address the operations since the last wipe were
//! declared to reach (`record_depth` in `secret.rs`, each path's measured depth, the same
//! figures the overwrite used) to the top. The kilobyte below that mark is read first: any
//! non-zero byte there means an operation went deeper than declared, and the whole stack is
//! then wiped ([`depth_exceeded`] counts it). An operation that goes deeper without touching
//! that kilobyte (a frame holding more than a kilobyte it never writes, there) leaves its
//! deeper bytes in the private region until the thread ends; they cannot leave it (1).
//!
//! # What it costs
//!
//! Per operation: one thread-local read, two compare-and-swaps on a word only this thread
//! writes in steady state, and the switch (a call through a frame that sets the stack pointer).
//! No fill, no allocation, no system call. A wipe is one fill of the dirty extent.
//!
//! # What is not covered
//!
//! Registers; a signal delivered while the thread is on the private stack (its frame is then
//! on the private stack, and is wiped with it); an operation that overflows the private stack
//! faults on its guard page; nothing here locks the stack's pages into memory (`mlock` would
//! take the process's small locked-memory allowance from the application, which may need it).
//!
//! # Targets
//!
//! x86-64 and AArch64 Linux (GNU) and macOS, x86-64 Windows (MSVC). Elsewhere, under Miri,
//! with `--cfg rtci_key_stack_fallback`, when a thread's stack cannot be made, and for the one
//! operation that finds its stack held by a wiper, the operation runs on the ordinary stack
//! and the stack below it is overwritten afterwards, as before ([`Mechanism::Overwrite`]).
//! Shadow stacks (x86 CET, AArch64 GCS) need nothing: the switch is a call and a return that
//! pair, and it never returns to an address other than the one its call pushed.

use std::any::Any;
#[cfg(any(test, feature = "test-support"))]
use std::ops::Range;
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

/// How what a keyed operation leaves on the stack is erased in this build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mechanism {
    /// The operation runs on the thread's private stack, wiped when a key is retired.
    PrivateStack,
    /// The operation runs on the ordinary stack, which is overwritten below it afterwards.
    Overwrite,
}

/// The mechanism this build uses on this target (a thread whose private stack cannot be made
/// uses [`Mechanism::Overwrite`] whatever this says).
#[must_use]
pub fn mechanism() -> Mechanism {
    if native::AVAILABLE {
        Mechanism::PrivateStack
    } else {
        Mechanism::Overwrite
    }
}

/// Says that a key is no longer needed: every private stack is wiped before this returns,
/// except one whose thread is inside a keyed operation at that instant, which that thread
/// wipes before the operation returns (the module documentation has the argument). Called
/// from inside a key set-up (a temporary key of a derivation dropped there), it is carried out
/// when that set-up returns: its own stack is wiped then in any case, and the others are swept
/// once, not once per temporary key.
///
/// The built-in providers call it when a keyed object is dropped, and the engine when it
/// retires keys (an SRTP context dropped or re-keyed, a DTLS epoch retired). An application
/// that supplies its own provider calls it when it destroys key material of its own. When no
/// stack holds anything it is one atomic load.
pub fn key_retired() {
    native::retire();
}

/// Runs one record operation of the engine's own on the private stack, where the build has
/// one and while [`crate::set_record_stack_erasure`] is on; as it is otherwise. `work` says
/// whether it succeeded and hands everything else back through what it borrows.
///
/// For record work that builds a value derived from key material in its own frame before it
/// calls the provider, and that the provider may be called directly for: the DTLS 1.3 record
/// nonce is the write IV XORed with the sequence number, so the nonce of a record with
/// sequence number 0 is the IV, in the frame that built it and in the provider's.
#[inline]
pub fn record_operation(work: impl FnOnce() -> bool) -> bool {
    crate::secret::on_key_stack::<{ crate::secret::record_depth::ENGINE_RECORD }, bool>(work)
}

/// A value every byte of which is initialised: no padding, no enum whose variants leave bytes
/// unwritten. Such a value can be copied from the private stack to the ordinary one without
/// carrying a stale byte with it.
///
/// # Safety
///
/// The type has no padding and no uninitialised byte in any value, and is not key material.
pub(crate) unsafe trait Plain: Copy {}
// SAFETY: no padding, every byte initialised.
unsafe impl Plain for () {}
// SAFETY: one byte, always 0 or 1.
unsafe impl Plain for bool {}

/// One record operation: on the private stack, in place when the thread is on it already, or
/// (no private stack) in a frame of its own with `DEPTH` bytes of stack below overwritten
/// afterwards. `DEPTH` is how much stack the operation was measured to dirty
/// (`secret::record_depth`): what a later wipe covers, or what the overwrite covers.
#[inline]
pub(crate) fn record<const DEPTH: usize, R: Plain>(work: impl FnOnce() -> R) -> R {
    match native::enter(DEPTH, false) {
        native::Entry::Nested(_) => work(),
        native::Entry::Switched(stack) => {
            // SAFETY: `enter` gave this thread the stack, and it is not running on it.
            let outcome = unsafe { stack.call(work) };
            stack.leave(outcome.is_err());
            finish(outcome)
        }
        native::Entry::Unavailable => overwrite_after::<DEPTH, R>(work),
    }
}

/// One key set-up: on the private stack, which is clean when `work` starts and wiped when it
/// has returned; in place when the thread is on the private stack already, the stack below
/// then wiped down to the lowest address declared; or (no private stack) in a frame of its own
/// with `OVERWRITE` bytes of stack below overwritten afterwards. `PRIVATE` is the depth
/// declared on the private stack.
#[inline]
pub(crate) fn setup<const PRIVATE: usize, const OVERWRITE: usize, R>(
    work: impl FnOnce() -> R,
) -> R {
    match native::enter(PRIVATE, true) {
        native::Entry::Nested(stack) => {
            let value = own_frame(work);
            stack.wipe_below();
            value
        }
        native::Entry::Switched(stack) => {
            // SAFETY: `enter` gave this thread the stack, and it is not running on it.
            let outcome = unsafe { stack.call(work) };
            stack.leave(true);
            finish(outcome)
        }
        native::Entry::Unavailable => overwrite_after::<OVERWRITE, R>(work),
    }
}

/// Wipes the private stack below the caller when the thread is running on it, and says
/// whether it was: [`crate::scrub_stack`] on a private stack.
#[inline]
pub(crate) fn scrub_in_place() -> bool {
    match native::nested() {
        Some(stack) => {
            stack.wipe_below();
            true
        }
        None => false,
    }
}

#[inline(never)]
fn own_frame<R>(work: impl FnOnce() -> R) -> R {
    work()
}

/// The fallback: `work` in a frame of its own, then `DEPTH` bytes of stack below overwritten.
#[inline(always)]
fn overwrite_after<const DEPTH: usize, R>(work: impl FnOnce() -> R) -> R {
    let value = own_frame(work);
    crate::secret::scrub_stack_bytes::<DEPTH>();
    value
}

#[inline(always)]
fn finish<R>(outcome: Result<R, Box<dyn Any + Send>>) -> R {
    match outcome {
        Ok(value) => value,
        // The work panicked on the private stack and was caught there: the panic goes on from
        // the ordinary stack, after the private one has been wiped and released.
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// Test support: whether the exact depth of each key set-up is measured when it returns. Off
/// unless a test turns it on: the depth is found by reading the whole stack, 72 µs for
/// 256 KiB, and the benchmarks are built with `test-support` too (a dev-dependency of their
/// crates), where that read made every set-up row 72 µs (bench run 46407724361).
#[cfg(any(test, feature = "test-support"))]
static MEASURE_SETUP_DEPTH: AtomicBool = AtomicBool::new(false);
/// Test support: whether the bytes wiped and read are counted.
#[cfg(any(test, feature = "test-support"))]
static COUNT_BYTES: AtomicBool = AtomicBool::new(false);
/// Test support: bytes the wipes have written, and bytes the stacks' own code has read (the
/// check below a wipe's mark; the depth instrument), while they were counted.
#[cfg(any(test, feature = "test-support"))]
static BYTES_WIPED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(any(test, feature = "test-support"))]
static BYTES_READ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[inline(always)]
#[allow(unused_variables, dead_code)]
fn count(wiped: usize, read: usize) {
    #[cfg(any(test, feature = "test-support"))]
    if COUNT_BYTES.load(Ordering::Relaxed) {
        BYTES_WIPED.fetch_add(wiped, Ordering::Relaxed);
        BYTES_READ.fetch_add(read, Ordering::Relaxed);
    }
}

/// Test support: operations with the fallback only, whatever the target has.
#[cfg(any(test, feature = "test-support"))]
static FORCE_OVERWRITE: AtomicBool = AtomicBool::new(false);

#[inline(always)]
fn overwrite_forced() -> bool {
    #[cfg(any(test, feature = "test-support"))]
    {
        FORCE_OVERWRITE.load(Ordering::Relaxed)
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        false
    }
}

/// How many times a wipe found bytes below the lowest address its operations had declared:
/// an operation went deeper than its measured depth, and the whole stack was wiped instead.
#[must_use]
pub fn depth_exceeded() -> usize {
    native::DEPTH_EXCEEDED.load(Ordering::Relaxed)
}

/// Test support: what the tests of this workspace need to see of the private stacks. Not part
/// of the supported API.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support {
    use super::*;

    /// One private stack, as [`each_stack`] shows it.
    pub struct Seen<'a> {
        /// The usable bytes' address range.
        pub range: Range<usize>,
        /// The bytes, when no thread held the stack; `None` for a stack in use.
        pub bytes: Option<&'a [u8]>,
    }

    /// Calls `see` for every private stack of the process, with its bytes when it is not in
    /// use. No stack is created, wiped or released meanwhile.
    pub fn each_stack(see: impl FnMut(Seen<'_>)) {
        native::each_stack(see);
    }

    /// For every private stack: its range, whether it was in use, and how many of its bytes
    /// are not zero (0 for a stack in use).
    #[must_use]
    pub fn stacks() -> Vec<(Range<usize>, bool, usize)> {
        let mut all = Vec::new();
        each_stack(|seen| {
            let nonzero = seen
                .bytes
                .map_or(0, |bytes| bytes.iter().filter(|&&b| b != 0).count());
            all.push((seen.range, seen.bytes.is_none(), nonzero));
        });
        all
    }

    /// The calling thread's private stack, made if it has none yet: its usable address range.
    /// `None` where there is no private stack.
    #[must_use]
    pub fn this_thread() -> Option<Range<usize>> {
        native::this_thread()
    }

    /// The deepest any key set-up of the process has dirtied its private stack so far, in
    /// bytes from the top, measured exactly when each returned (0 where there is no private
    /// stack): what `record_depth::KEY_SETUP` has to cover.
    #[must_use]
    pub fn deepest_setup() -> usize {
        native::DEEPEST_SETUP.load(Ordering::Relaxed)
    }

    /// Turns the measurement behind [`deepest_setup`] on or off: it reads the whole stack
    /// when a key set-up returns. Off by default.
    pub fn measure_setup_depth(on: bool) {
        MEASURE_SETUP_DEPTH.store(on, Ordering::Relaxed);
    }

    /// Turns the counting behind [`bytes_wiped_and_read`] on or off. Off by default.
    pub fn count_bytes(on: bool) {
        COUNT_BYTES.store(on, Ordering::Relaxed);
    }

    /// The bytes the private stacks' wipes have written and the bytes their own checks have
    /// read (the kilobyte below a wipe's mark; the depth measurement when it is on), while
    /// [`count_bytes`] was on.
    #[must_use]
    pub fn bytes_wiped_and_read() -> (usize, usize) {
        (
            BYTES_WIPED.load(Ordering::Relaxed),
            BYTES_READ.load(Ordering::Relaxed),
        )
    }

    /// How deep a key set-up is declared to reach on the private stack, from the top, in this
    /// build: what the wipe after it covers ([`deepest_setup`] must stay under it).
    #[must_use]
    pub fn setup_depth_declared() -> usize {
        native::SETUP_OVERHEAD + crate::secret::record_depth::KEY_SETUP
    }

    /// Makes every operation use the overwrite fallback (`true`) or the target's mechanism.
    pub fn force_overwrite(forced: bool) {
        FORCE_OVERWRITE.store(forced, Ordering::Relaxed);
    }

    /// A record operation declared 4 KiB deep, whatever `set_record_stack_erasure` says.
    pub fn record<R: Copy>(work: impl FnOnce() -> R) -> R {
        /// Test values are plain integers and arrays of them.
        #[derive(Clone, Copy)]
        struct Carried<R>(R);
        // SAFETY: test support; the tests pass integers, booleans and arrays of them.
        unsafe impl<R: Copy> Plain for Carried<R> {}
        super::record::<4096, Carried<R>>(|| Carried(work())).0
    }

    /// A record operation that does nothing: what entering and leaving the private stack
    /// costs (the `Crypto/StackSwitch` benchmark).
    pub fn empty_record() {
        super::record::<4096, ()>(|| {
            std::hint::black_box(());
        });
    }

    /// A key set-up declared 4 KiB deep (`crypto::on_erased_stack` with a small depth).
    pub fn setup<R>(work: impl FnOnce() -> R) -> R {
        super::setup::<4096, 4096, R>(work)
    }

    /// [`crate::scrub_stack`]'s part on a private stack: whether the thread was on one.
    pub fn scrub_in_place() -> bool {
        super::scrub_in_place()
    }

    /// A key set-up that only wipes below itself: whether it ran on a private stack.
    pub fn empty_setup() -> bool {
        setup(scrub_in_place)
    }

    /// Runs `work` (which makes record operations) on a wiped private stack and returns how
    /// deep it dirtied that stack, exactly (the lowest non-zero byte), and how deep its
    /// operations declared. `None` where there is no private stack or the thread is on it.
    pub fn measure(work: impl FnOnce()) -> Option<(usize, usize)> {
        native::measure(work)
    }
}

#[cfg(all(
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
            any(all(target_os = "linux", target_env = "gnu"), target_os = "macos")
        )
    )
))]
mod native {
    use std::any::Any;
    use std::mem::{ManuallyDrop, MaybeUninit};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::atomic::{AtomicUsize, Ordering, compiler_fence};
    use std::sync::{Mutex, MutexGuard};

    pub(super) const AVAILABLE: bool = true;

    /// The usable size of a private stack: 256 KiB, and 1 MiB in an unoptimised build
    /// (`debug_assertions`). Address space, not memory: only the pages an operation touches
    /// are ever resident (on Windows the size is commit charge). The deepest covered path was
    /// measured at 5.3 KiB (AWS-LC's HMAC, `secret::record_depth`) and key set-up at about
    /// 3 KiB optimised, 61.5 KB unoptimised, where every depth is declared as 128 KiB. The
    /// rest is for what else can run there: a signal handler, an application's own provider
    /// under a key set-up, and a panic hook that resolves a backtrace where the panic happened.
    const STACK_BYTES: usize = if cfg!(debug_assertions) {
        1024 * 1024
    } else {
        256 * 1024
    };
    /// Where the first frame starts below the top: room for the 32 bytes a Windows callee may
    /// write above its return address, kept on every target.
    const ENTRY: usize = 64;
    /// What the frames between the switch and the work use (the callback, `catch_unwind`, the
    /// closure), added to every depth declared from the top.
    const SWITCH_FRAMES: usize = 256;
    /// What every depth declared from the top is raised by.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) const SETUP_OVERHEAD: usize = ENTRY + SWITCH_FRAMES;
    /// How much stack below the declared mark a wipe reads to see that nothing went deeper.
    const TRIPWIRE: usize = 1024;

    /// The stack's own thread is on it.
    const OWNER: usize = 1;
    /// Another thread is wiping or reading it (registry lock held).
    const WIPER: usize = 2;
    /// A key was retired while the stack's thread was on it: wipe when leaving.
    const REQUEST: usize = 4;
    /// The stack may hold non-zero bytes.
    const DIRTY: usize = 8;

    /// How many stacks are dirty: [`retire`] returns at once when none is.
    static DIRTY_STACKS: AtomicUsize = AtomicUsize::new(0);
    pub(super) static DEPTH_EXCEEDED: AtomicUsize = AtomicUsize::new(0);
    /// Test support: the deepest any key set-up dirtied its stack.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) static DEEPEST_SETUP: AtomicUsize = AtomicUsize::new(0);
    static REGISTRY: Mutex<Vec<Registered>> = Mutex::new(Vec::new());

    struct Registered(*const Stack);
    // SAFETY: a `Stack` is only reached through the registry with its lock held, and its
    // fields are atomics and constants; the memory it describes is touched only by whoever
    // holds the stack (the module documentation).
    unsafe impl Send for Registered {}

    fn registry() -> MutexGuard<'static, Vec<Registered>> {
        REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One thread's private stack. Aligned so that two threads' control blocks never share a
    /// cache line: the state word is written on every operation.
    #[repr(align(128))]
    pub(super) struct Stack {
        state: AtomicUsize,
        /// The lowest address that may be non-zero; `top` after a wipe. Read and written only
        /// by whoever holds the stack.
        low_water: AtomicUsize,
        /// The usable bytes: `[base, top)`, zero-filled when mapped.
        base: usize,
        top: usize,
        /// The whole mapping, guard pages included.
        map: usize,
        map_len: usize,
        /// What the Windows thread environment block must say while on this stack.
        #[cfg(windows)]
        teb: [usize; 4],
        /// The stack's thread is inside a key set-up (which wipes the stack when it returns).
        /// Read and written by that thread only.
        in_setup: AtomicUsize,
        /// A key was retired inside that set-up: the other stacks are swept when it returns.
        /// Read and written by that thread only.
        sweep_owed: AtomicUsize,
    }

    pub(super) enum Entry {
        /// The thread is on its private stack already: run in place.
        Nested(&'static Stack),
        /// The thread now holds its stack: switch to it.
        Switched(&'static Stack),
        /// No private stack for this operation: overwrite instead.
        Unavailable,
    }

    #[inline(always)]
    fn stack_pointer() -> usize {
        let here = 0u8;
        std::hint::black_box(&raw const here) as usize
    }

    /// The calling thread's stack, made on first use. The reference is valid until the thread
    /// ends, and only this thread uses it this way.
    #[inline]
    fn current() -> Option<&'static Stack> {
        let stack = tls::get();
        if stack.addr() > tls::NONE {
            // SAFETY: a registered stack of this thread, freed only by its exit.
            Some(unsafe { &*stack })
        } else if stack.is_null() {
            create()
        } else {
            None
        }
    }

    #[cold]
    #[inline(never)]
    fn create() -> Option<&'static Stack> {
        let Some((map, map_len, base, top)) = os::map(STACK_BYTES) else {
            tls::set(std::ptr::without_provenance_mut(tls::NONE));
            return None;
        };
        let stack = Box::into_raw(Box::new(Stack {
            state: AtomicUsize::new(0),
            low_water: AtomicUsize::new(top),
            base,
            top,
            map,
            map_len,
            #[cfg(windows)]
            teb: [top, base, map, 0],
            in_setup: AtomicUsize::new(0),
            sweep_owed: AtomicUsize::new(0),
        }));
        registry().push(Registered(stack));
        if tls::set(stack) {
            // SAFETY: just made, registered, and this thread's until it ends.
            Some(unsafe { &*stack })
        } else {
            // No thread-local slot (or the thread is ending): nothing would ever free it.
            // SAFETY: made above, known to no one else once it is out of the registry.
            unsafe { destroy(stack) };
            None
        }
    }

    /// Unregisters, wipes, unmaps and frees a stack: its thread is ending.
    ///
    /// # Safety
    ///
    /// `stack` came from [`create`], its thread is not on it and never uses it again.
    pub(super) unsafe fn destroy(stack: *mut Stack) {
        {
            let mut all = registry();
            all.retain(|known| !std::ptr::eq(known.0, stack));
            // With the registry lock held and the stack out of the registry no sweep holds it
            // or will: its memory is this thread's alone.
            // SAFETY: the caller's contract.
            let stack = unsafe { &*stack };
            if stack.state.load(Ordering::SeqCst) & DIRTY != 0 {
                // SAFETY: `[base, top)` is the stack's usable mapping, held by no one else.
                unsafe { zero(stack.base, stack.top) };
                DIRTY_STACKS.fetch_sub(1, Ordering::SeqCst);
            }
            os::unmap(stack.map, stack.map_len);
        }
        // SAFETY: the box `create` made, freed once.
        drop(unsafe { Box::from_raw(stack) });
    }

    /// Zeroes `[from, to)`.
    ///
    /// # Safety
    ///
    /// The range lies in a stack's usable mapping and the caller holds that stack.
    unsafe fn zero(from: usize, to: usize) {
        if from < to {
            // SAFETY: the caller's contract; bytes, any value valid.
            unsafe { std::ptr::write_bytes(from as *mut u8, 0, to - from) };
            super::count(to - from, 0);
            compiler_fence(Ordering::SeqCst);
        }
    }

    /// Takes the calling thread's stack for an operation declared `depth` bytes deep. With
    /// `clean` the stack is wiped first if it holds anything.
    #[inline]
    pub(super) fn enter(depth: usize, clean: bool) -> Entry {
        let Some(stack) = current() else {
            return Entry::Unavailable;
        };
        let state = stack.state.load(Ordering::Relaxed);
        if state & OWNER != 0 {
            // Only this thread sets OWNER on its stack: it is running on it.
            stack.lower_to(stack_pointer().saturating_sub(depth));
            return Entry::Nested(stack);
        }
        // `state` is now zero, DIRTY, or has WIPER: the exchange fails on a wiper, and on a
        // wiper that came since the load.
        if super::overwrite_forced()
            || state & !DIRTY != 0
            || stack
                .state
                .compare_exchange(state, OWNER | DIRTY, Ordering::SeqCst, Ordering::Relaxed)
                .is_err()
        {
            return Entry::Unavailable;
        }
        if state == 0 {
            DIRTY_STACKS.fetch_add(1, Ordering::SeqCst);
        } else if clean {
            stack.wipe_all();
        }
        if clean {
            stack.in_setup.store(1, Ordering::Relaxed);
        }
        stack.lower_to(
            stack
                .top
                .saturating_sub(ENTRY + SWITCH_FRAMES)
                .saturating_sub(depth),
        );
        Entry::Switched(stack)
    }

    /// The calling thread's stack when the thread is running on it.
    #[inline]
    pub(super) fn nested() -> Option<&'static Stack> {
        let stack = tls::get();
        if stack.addr() > tls::NONE {
            // SAFETY: a registered stack of this thread, freed only by its exit.
            let stack = unsafe { &*stack };
            (stack.state.load(Ordering::Relaxed) & OWNER != 0).then_some(stack)
        } else {
            None
        }
    }

    struct Job<F, R> {
        work: ManuallyDrop<F>,
        value: MaybeUninit<R>,
        panic: Option<Box<dyn Any + Send>>,
    }

    /// What runs first on the private stack: the work, with a panic caught here so that
    /// nothing unwinds through the switch.
    unsafe extern "C" fn run<F: FnOnce() -> R, R>(job: *mut u8) {
        let job = job.cast::<Job<F, R>>();
        // SAFETY: `call` passes its own `Job`, alive across the switch, and takes the work
        // out exactly once, here.
        unsafe {
            let work = ManuallyDrop::take(&mut (*job).work);
            match catch_unwind(AssertUnwindSafe(work)) {
                Ok(value) => {
                    (*job).value.write(value);
                }
                Err(panic) => (*job).panic = Some(panic),
            }
        }
    }

    impl Stack {
        /// Declares that the stack may be dirtied down to `address`.
        #[inline]
        fn lower_to(&self, address: usize) {
            let address = (address & !15).max(self.base);
            if address < self.low_water.load(Ordering::Relaxed) {
                self.low_water.store(address, Ordering::Relaxed);
            }
        }

        /// Runs `work` with the stack pointer on this stack.
        ///
        /// # Safety
        ///
        /// The calling thread holds the stack (`enter` returned `Switched`) and is not on it.
        #[inline]
        pub(super) unsafe fn call<F: FnOnce() -> R, R>(
            &self,
            work: F,
        ) -> Result<R, Box<dyn Any + Send>> {
            let mut job = Job::<F, R> {
                work: ManuallyDrop::new(work),
                value: MaybeUninit::uninit(),
                panic: None,
            };
            #[cfg(windows)]
            let teb = self.teb.as_ptr();
            #[cfg(not(windows))]
            let teb = std::ptr::null();
            // SAFETY: `[base, top)` is mapped, writable, held by this thread and not in use;
            // `top - ENTRY` is 16-byte aligned; `run` does not unwind.
            unsafe {
                arch::call_on(
                    (&raw mut job).cast::<u8>(),
                    run::<F, R>,
                    self.top - ENTRY,
                    teb,
                );
            }
            match job.panic.take() {
                Some(panic) => Err(panic),
                // SAFETY: `run` wrote the value when the work did not panic.
                None => Ok(unsafe { job.value.assume_init() }),
            }
        }

        /// Releases the stack after the outermost operation. Wipes it first when asked to,
        /// and when a key was retired meanwhile.
        #[inline]
        pub(super) fn leave(&self, wipe: bool) {
            // The exchange expects the word without REQUEST: a request set at any instant
            // before the release makes it fail, and the stack is wiped before it is released.
            if !wipe
                && self
                    .state
                    .compare_exchange(OWNER | DIRTY, DIRTY, Ordering::SeqCst, Ordering::Relaxed)
                    .is_ok()
            {
                return;
            }
            #[cfg(any(test, feature = "test-support"))]
            if super::MEASURE_SETUP_DEPTH.load(Ordering::Relaxed)
                && self.in_setup.load(Ordering::Relaxed) != 0
            {
                self.note_setup_depth();
            }
            self.wipe_all();
            self.state.store(0, Ordering::SeqCst);
            DIRTY_STACKS.fetch_sub(1, Ordering::SeqCst);
            self.in_setup.store(0, Ordering::Relaxed);
            // Keys retired inside the set-up that has just returned: this stack is wiped; the
            // others are swept now, once.
            if self.sweep_owed.swap(0, Ordering::Relaxed) != 0 {
                retire();
            }
        }

        /// Test support: how deep the set-up that is returning dirtied the stack, exactly.
        #[cfg(any(test, feature = "test-support"))]
        fn note_setup_depth(&self) {
            // SAFETY: the calling thread holds the stack and is not on it.
            let bytes =
                unsafe { std::slice::from_raw_parts(self.base as *const u8, self.top - self.base) };
            let used = bytes
                .iter()
                .position(|&byte| byte != 0)
                .map_or(0, |lowest| bytes.len() - lowest);
            DEEPEST_SETUP.fetch_max(used, Ordering::Relaxed);
            super::count(0, bytes.len());
        }

        /// Wipes everything the operations since the last wipe may have left. The caller
        /// holds the stack and nothing is running on it.
        fn wipe_all(&self) {
            let low = self.low_water.load(Ordering::Relaxed);
            let trip = low.saturating_sub(TRIPWIRE).max(self.base);
            super::count(0, low - trip);
            // SAFETY: `[trip, low)` is in the usable mapping, and the caller holds the stack.
            // Folded without an early exit, eight bytes at a time (both ends are 16-byte
            // aligned): a loop that stops at the first non-zero byte reads a byte at a time,
            // which cost more than the fill itself.
            let within = unsafe { std::slice::from_raw_parts(trip as *const u8, low - trip) }
                .as_chunks::<8>()
                .0
                .iter()
                .fold(0u64, |any, word| any | u64::from_ne_bytes(*word))
                == 0;
            let from = if within {
                low
            } else {
                // An operation went deeper than it declared: everything goes.
                DEPTH_EXCEEDED.fetch_add(1, Ordering::Relaxed);
                self.base
            };
            // SAFETY: in the usable mapping, and the caller holds the stack.
            unsafe { zero(from, self.top) };
            self.low_water.store(self.top, Ordering::Relaxed);
        }

        /// Wipes the stack below the caller's frames, down to the lowest address declared.
        /// Only while the calling thread is running on this stack.
        #[inline(never)]
        pub(super) fn wipe_below(&self) {
            let low = self.low_water.load(Ordering::Relaxed);
            super::count(stack_pointer().saturating_sub(low), 0);
            // SAFETY: the thread is on this stack, so its stack pointer is above `low`, which
            // is 16-byte aligned and in the usable mapping; everything from `low` up to the
            // stack pointer inside `zero_below` belongs to no live frame.
            unsafe { arch::zero_below(low) };
        }

        /// A key was retired: wipe this stack, or ask its thread to.
        fn retire(&self) {
            loop {
                let state = self.state.load(Ordering::SeqCst);
                if state == 0 {
                    return;
                }
                if state & OWNER != 0 {
                    if state & REQUEST != 0
                        || self
                            .state
                            .compare_exchange(
                                state,
                                state | REQUEST,
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            )
                            .is_ok()
                    {
                        return;
                    }
                } else if state & WIPER == 0
                    && self
                        .state
                        .compare_exchange(state, state | WIPER, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                {
                    // Idle and dirty, now held here: its thread's next operation sees WIPER
                    // and does not come onto it.
                    self.wipe_all();
                    self.state.store(0, Ordering::SeqCst);
                    DIRTY_STACKS.fetch_sub(1, Ordering::SeqCst);
                    return;
                }
            }
        }
    }

    pub(super) fn retire() {
        if DIRTY_STACKS.load(Ordering::SeqCst) == 0 {
            return;
        }
        // Inside a key set-up of this thread (a temporary key of a derivation dropped there):
        // the set-up wipes this stack when it returns and sweeps the others then, once,
        // instead of once per temporary key.
        if let Some(stack) = nested()
            && stack.in_setup.load(Ordering::Relaxed) != 0
        {
            stack.sweep_owed.store(1, Ordering::Relaxed);
            return;
        }
        for known in registry().iter() {
            // SAFETY: registered stacks are freed only with the registry lock held.
            unsafe { (*known.0).retire() };
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn each_stack(mut see: impl FnMut(super::test_support::Seen<'_>)) {
        for known in registry().iter() {
            // SAFETY: registered stacks are freed only with the registry lock held.
            let stack = unsafe { &*known.0 };
            let range = stack.base..stack.top;
            let state = stack.state.load(Ordering::SeqCst);
            if state & OWNER == 0
                && stack
                    .state
                    .compare_exchange(state, state | WIPER, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                // SAFETY: held as a wiper: nothing runs on the stack or writes it.
                let bytes = unsafe {
                    std::slice::from_raw_parts(stack.base as *const u8, stack.top - stack.base)
                };
                see(super::test_support::Seen {
                    range,
                    bytes: Some(bytes),
                });
                stack.state.store(state, Ordering::SeqCst);
            } else {
                see(super::test_support::Seen { range, bytes: None });
            }
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn this_thread() -> Option<std::ops::Range<usize>> {
        current().map(|stack| stack.base..stack.top)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn measure(work: impl FnOnce()) -> Option<(usize, usize)> {
        let stack = current()?;
        if stack.state.load(Ordering::SeqCst) & OWNER != 0 {
            return None;
        }
        {
            // With the registry lock held no sweep holds the stack, and its own thread (this
            // one) is not on it: the memory is this function's.
            let _all = registry();
            let state = stack.state.load(Ordering::SeqCst);
            // Everything goes, the whole stack, so that every non-zero byte afterwards is
            // the work's.
            // SAFETY: see above.
            unsafe { zero(stack.base, stack.top) };
            stack.low_water.store(stack.top, Ordering::Relaxed);
            stack.state.store(0, Ordering::SeqCst);
            if state & DIRTY != 0 {
                DIRTY_STACKS.fetch_sub(1, Ordering::SeqCst);
            }
        }
        work();
        let _all = registry();
        // SAFETY: as above.
        let bytes =
            unsafe { std::slice::from_raw_parts(stack.base as *const u8, stack.top - stack.base) };
        let used = bytes
            .iter()
            .position(|&byte| byte != 0)
            .map_or(0, |lowest| bytes.len() - lowest);
        let declared = stack.top - stack.low_water.load(Ordering::Relaxed);
        Some((used, declared))
    }

    /// The thread-local slot holding the thread's stack, and the destructor that frees it.
    #[cfg(unix)]
    mod tls {
        use super::Stack;
        use std::ffi::c_void;
        use std::sync::OnceLock;

        /// In the slot: this thread has no private stack and does not try again.
        pub(super) const NONE: usize = 1;

        /// A POSIX thread-specific key, not a `thread_local!`: reading it calls nothing that
        /// could save registers on the caller's stack (Apple's first access to a thread-local
        /// variable in a thread does: it saved a round key held in a vector register,
        /// docs/key-erasure.md), and its destructor runs when the thread ends.
        static KEY: OnceLock<Option<libc::pthread_key_t>> = OnceLock::new();

        unsafe extern "C" fn thread_exit(value: *mut c_void) {
            if value.addr() > NONE {
                // SAFETY: the slot held a stack of `create`, and the thread is ending.
                unsafe { super::destroy(value.cast::<Stack>()) };
            }
        }

        #[inline]
        pub(super) fn get() -> *mut Stack {
            match KEY.get() {
                // SAFETY: a key `pthread_key_create` made, never deleted.
                Some(Some(key)) => unsafe { libc::pthread_getspecific(*key) }.cast::<Stack>(),
                Some(None) => std::ptr::without_provenance_mut(NONE),
                None => std::ptr::null_mut(),
            }
        }

        pub(super) fn set(stack: *mut Stack) -> bool {
            let key = KEY.get_or_init(|| {
                let mut key: libc::pthread_key_t = 0;
                // SAFETY: a valid out-pointer and a destructor with the C signature.
                (unsafe { libc::pthread_key_create(&mut key, Some(thread_exit)) } == 0)
                    .then_some(key)
            });
            match key {
                // SAFETY: a key `pthread_key_create` made, never deleted.
                Some(key) => unsafe {
                    libc::pthread_setspecific(*key, stack.cast::<c_void>()) == 0
                },
                None => false,
            }
        }
    }

    #[cfg(windows)]
    mod tls {
        use super::Stack;
        use std::cell::Cell;

        pub(super) const NONE: usize = 1;

        thread_local! {
            static CURRENT: Cell<*mut Stack> = const { Cell::new(std::ptr::null_mut()) };
            static EXIT: Exit = const { Exit };
        }

        struct Exit;

        impl Drop for Exit {
            fn drop(&mut self) {
                let stack = CURRENT.replace(std::ptr::null_mut());
                if stack.addr() > NONE {
                    // SAFETY: the slot held a stack of `create`, and the thread is ending.
                    unsafe { super::destroy(stack) };
                }
            }
        }

        #[inline]
        pub(super) fn get() -> *mut Stack {
            CURRENT.get()
        }

        pub(super) fn set(stack: *mut Stack) -> bool {
            // The destructor is registered by the first access; when the thread is already
            // running its destructors there is none to register, and no stack is kept.
            if stack.addr() > NONE && EXIT.try_with(|_| ()).is_err() {
                return false;
            }
            CURRENT.set(stack);
            true
        }
    }

    /// The stack's memory: a mapping of its own with an inaccessible page on each side.
    #[cfg(unix)]
    mod os {
        /// Maps a stack of at least `bytes` usable bytes: `(map, map_len, base, top)`.
        pub(super) fn map(bytes: usize) -> Option<(usize, usize, usize, usize)> {
            // SAFETY: `sysconf` with a valid name.
            let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
                .ok()
                .filter(|page| page.is_power_of_two())?;
            let usable = bytes.next_multiple_of(page);
            let map_len = usable + 2 * page;
            #[cfg(target_os = "linux")]
            let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_STACK;
            #[cfg(not(target_os = "linux"))]
            let flags = libc::MAP_PRIVATE | libc::MAP_ANON;
            // SAFETY: a new anonymous mapping, no address hint, nothing shared.
            let map =
                unsafe { libc::mmap(std::ptr::null_mut(), map_len, libc::PROT_NONE, flags, -1, 0) };
            if map == libc::MAP_FAILED {
                return None;
            }
            let map = map as usize;
            let base = map + page;
            // SAFETY: `[base, base + usable)` lies inside the mapping just made.
            if unsafe {
                libc::mprotect(
                    base as *mut libc::c_void,
                    usable,
                    libc::PROT_READ | libc::PROT_WRITE,
                )
            } != 0
            {
                unmap(map, map_len);
                return None;
            }
            // Kept out of core dumps where the system can: best effort.
            #[cfg(target_os = "linux")]
            // SAFETY: advice on the mapping just made; a failure changes nothing.
            unsafe {
                libc::madvise(base as *mut libc::c_void, usable, libc::MADV_DONTDUMP);
            }
            Some((map, map_len, base, base + usable))
        }

        pub(super) fn unmap(map: usize, map_len: usize) {
            // SAFETY: a mapping `map` made, unmapped once, in use by no one.
            unsafe { libc::munmap(map as *mut libc::c_void, map_len) };
        }
    }

    #[cfg(windows)]
    mod os {
        use std::ffi::c_void;

        const MEM_COMMIT: u32 = 0x1000;
        const MEM_RESERVE: u32 = 0x2000;
        const MEM_RELEASE: u32 = 0x8000;
        const PAGE_NOACCESS: u32 = 0x01;
        const PAGE_READWRITE: u32 = 0x04;
        /// The page size of every x86-64 Windows.
        const PAGE: usize = 4096;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn VirtualAlloc(
                address: *mut c_void,
                size: usize,
                allocation_type: u32,
                protect: u32,
            ) -> *mut c_void;
            fn VirtualFree(address: *mut c_void, size: usize, free_type: u32) -> i32;
        }

        /// Reserves a stack of at least `bytes` usable bytes and commits all of them (so a
        /// stack probe finds every page present): `(map, map_len, base, top)`. The pages on
        /// each side stay reserved and inaccessible.
        pub(super) fn map(bytes: usize) -> Option<(usize, usize, usize, usize)> {
            let usable = bytes.next_multiple_of(PAGE);
            let map_len = usable + 2 * PAGE;
            // SAFETY: a new reservation, no address hint.
            let map =
                unsafe { VirtualAlloc(std::ptr::null_mut(), map_len, MEM_RESERVE, PAGE_NOACCESS) };
            if map.is_null() {
                return None;
            }
            let map = map as usize;
            let base = map + PAGE;
            // SAFETY: `[base, base + usable)` lies inside the reservation just made.
            let committed =
                unsafe { VirtualAlloc(base as *mut c_void, usable, MEM_COMMIT, PAGE_READWRITE) };
            if committed.is_null() {
                unmap(map, map_len);
                return None;
            }
            Some((map, map_len, base, base + usable))
        }

        pub(super) fn unmap(map: usize, _map_len: usize) {
            // SAFETY: a reservation `map` made, released once, in use by no one.
            unsafe { VirtualFree(map as *mut c_void, 0, MEM_RELEASE) };
        }
    }

    /// The switch itself, and the fill that runs without a frame.
    mod arch {
        use std::arch::naked_asm;

        pub(super) type Callback = unsafe extern "C" fn(*mut u8);

        /// Calls `callback(argument)` with the stack pointer at `stack_pointer` and returns
        /// on the caller's stack. The frame keeps the caller's stack pointer in the frame
        /// pointer and says so in its unwind information, so a debugger, a profiler and a
        /// backtrace walk from the private stack back onto the caller's.
        ///
        /// # Safety
        ///
        /// `stack_pointer` is 16-byte aligned, inside writable memory nothing else uses, with
        /// at least 32 bytes above it and enough below for `callback`; `callback` does not
        /// unwind; on Windows `teb` points to the stack's base, limit, deallocation base and
        /// guaranteed bytes.
        #[cfg(all(target_arch = "x86_64", not(windows)))]
        #[unsafe(naked)]
        pub(super) unsafe extern "C" fn call_on(
            argument: *mut u8,
            callback: Callback,
            stack_pointer: usize,
            teb: *const usize,
        ) {
            naked_asm!(
                ".cfi_startproc",
                "push rbp",
                ".cfi_adjust_cfa_offset 8",
                ".cfi_rel_offset rbp, 0",
                "mov rbp, rsp",
                ".cfi_def_cfa_register rbp",
                "mov rsp, rdx",
                "call rsi",
                "mov rsp, rbp",
                "pop rbp",
                ".cfi_def_cfa rsp, 8",
                ".cfi_restore rbp",
                "ret",
                ".cfi_endproc",
            )
        }

        /// As above, on Windows: the thread environment block's stack bounds are what the
        /// stack probes (`__chkstk`) and the exception dispatcher go by, so they say the
        /// private stack's while on it and the thread's own again afterwards (the fields
        /// `corosensei` and `psm` set: StackBase, StackLimit, DeallocationStack,
        /// GuaranteedStackBytes, and the 32-bit exception list for Wine).
        #[cfg(all(target_arch = "x86_64", windows))]
        #[unsafe(naked)]
        pub(super) unsafe extern "C" fn call_on(
            argument: *mut u8,
            callback: Callback,
            stack_pointer: usize,
            teb: *const usize,
        ) {
            naked_asm!(
                ".seh_proc {this}",
                "push rbp",
                ".seh_pushreg rbp",
                "push qword ptr gs:[0x1748]",
                ".seh_stackalloc 8",
                "push qword ptr gs:[0x1478]",
                ".seh_stackalloc 8",
                "push qword ptr gs:[0x10]",
                ".seh_stackalloc 8",
                "push qword ptr gs:[0x8]",
                ".seh_stackalloc 8",
                "push qword ptr gs:[0x0]",
                ".seh_stackalloc 8",
                "mov rbp, rsp",
                ".seh_setframe rbp, 0",
                ".seh_endprologue",
                "mov rsp, r8",
                "mov qword ptr gs:[0x0], -1",
                "mov rax, [r9]",
                "mov gs:[0x8], rax",
                "mov rax, [r9 + 8]",
                "mov gs:[0x10], rax",
                "mov rax, [r9 + 16]",
                "mov gs:[0x1478], rax",
                "mov rax, [r9 + 24]",
                "mov gs:[0x1748], rax",
                "call rdx",
                "mov rsp, rbp",
                "pop qword ptr gs:[0x0]",
                "pop qword ptr gs:[0x8]",
                "pop qword ptr gs:[0x10]",
                "pop qword ptr gs:[0x1478]",
                "pop qword ptr gs:[0x1748]",
                "pop rbp",
                "ret",
                ".seh_endproc",
                this = sym call_on,
            )
        }

        #[cfg(target_arch = "aarch64")]
        #[unsafe(naked)]
        pub(super) unsafe extern "C" fn call_on(
            argument: *mut u8,
            callback: Callback,
            stack_pointer: usize,
            teb: *const usize,
        ) {
            naked_asm!(
                ".cfi_startproc",
                // `bti c`: a landing pad where branch target identification is on.
                "hint #34",
                "stp x29, x30, [sp, #-16]!",
                ".cfi_def_cfa_offset 16",
                ".cfi_offset x29, -16",
                ".cfi_offset x30, -8",
                "mov x29, sp",
                ".cfi_def_cfa_register x29",
                "mov sp, x2",
                "blr x1",
                "mov sp, x29",
                ".cfi_def_cfa_register sp",
                "ldp x29, x30, [sp], #16",
                ".cfi_def_cfa_offset 0",
                ".cfi_restore x29",
                ".cfi_restore x30",
                "ret",
                ".cfi_endproc",
            )
        }

        /// Zeroes the stack from `low` up to the stack pointer: everything below the
        /// caller's frame. It has no frame of its own and calls nothing, so there is no gap
        /// between what it zeroes and the caller.
        ///
        /// # Safety
        ///
        /// `low` is 16-byte aligned and writable up to the stack pointer, and no live frame
        /// lies below the caller's.
        #[cfg(all(target_arch = "x86_64", not(windows)))]
        #[unsafe(naked)]
        pub(super) unsafe extern "C" fn zero_below(low: usize) {
            // `rep stosq`: the string store does not read a cache line before it overwrites
            // it whole, which a loop of ordinary stores does. With such a loop over 16 KiB
            // the SRTP set-up rows were 8 to 17 % slower than with the 32 KiB `memset`s the
            // private stack replaced (bench run 46401936349); the loop is the likely cause,
            // not a measured one. The count is
            // whole quadwords: `low` is 16-byte aligned and the stack pointer 8-byte aligned.
            naked_asm!(
                ".cfi_startproc",
                "mov rcx, rsp",
                "sub rcx, rdi",
                "jbe 2f",
                "shr rcx, 3",
                "xor eax, eax",
                "rep stosq",
                "2:",
                "ret",
                ".cfi_endproc",
            )
        }

        #[cfg(all(target_arch = "x86_64", windows))]
        #[unsafe(naked)]
        pub(super) unsafe extern "C" fn zero_below(low: usize) {
            // As above. `rdi` is put back before returning; nothing in between can raise an
            // exception that would be unwound through here (a fault in the store ends the
            // process), so the frame carries no unwind information.
            naked_asm!(
                "mov r8, rdi",
                "mov rdi, rcx",
                "mov rcx, rsp",
                "sub rcx, rdi",
                "jbe 2f",
                "shr rcx, 3",
                "xor eax, eax",
                "rep stosq",
                "2:",
                "mov rdi, r8",
                "ret",
            )
        }

        #[cfg(target_arch = "aarch64")]
        #[unsafe(naked)]
        pub(super) unsafe extern "C" fn zero_below(low: usize) {
            naked_asm!(
                ".cfi_startproc",
                "hint #34",
                "mov x1, sp",
                "2:",
                "subs x2, x1, x0",
                "b.ls 4f",
                "cmp x2, #64",
                "b.lo 3f",
                "stp xzr, xzr, [x0]",
                "stp xzr, xzr, [x0, #16]",
                "stp xzr, xzr, [x0, #32]",
                "stp xzr, xzr, [x0, #48]",
                "add x0, x0, #64",
                "b 2b",
                "3:",
                "stp xzr, xzr, [x0], #16",
                "cmp x0, x1",
                "b.lo 3b",
                "4:",
                "ret",
                ".cfi_endproc",
            )
        }
    }
}

/// No private stack on this target: every operation takes the overwrite.
#[cfg(not(all(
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
            any(all(target_os = "linux", target_env = "gnu"), target_os = "macos")
        )
    )
)))]
mod native {
    use std::any::Any;
    use std::sync::atomic::AtomicUsize;

    pub(super) const AVAILABLE: bool = false;
    pub(super) static DEPTH_EXCEEDED: AtomicUsize = AtomicUsize::new(0);
    #[cfg(any(test, feature = "test-support"))]
    pub(super) static DEEPEST_SETUP: AtomicUsize = AtomicUsize::new(0);
    #[cfg(any(test, feature = "test-support"))]
    pub(super) const SETUP_OVERHEAD: usize = 0;

    /// Never made here.
    pub(super) enum Stack {}

    #[allow(dead_code)]
    pub(super) enum Entry {
        Nested(&'static Stack),
        Switched(&'static Stack),
        Unavailable,
    }

    impl Stack {
        pub(super) unsafe fn call<F: FnOnce() -> R, R>(
            &self,
            _work: F,
        ) -> Result<R, Box<dyn Any + Send>> {
            match *self {}
        }

        pub(super) fn leave(&self, _wipe: bool) {
            match *self {}
        }

        pub(super) fn wipe_below(&self) {
            match *self {}
        }
    }

    #[inline(always)]
    pub(super) fn enter(_depth: usize, _clean: bool) -> Entry {
        let _ = super::overwrite_forced();
        Entry::Unavailable
    }

    #[inline(always)]
    pub(super) fn nested() -> Option<&'static Stack> {
        None
    }

    pub(super) fn retire() {}

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn each_stack(_see: impl FnMut(super::test_support::Seen<'_>)) {}

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn this_thread() -> Option<std::ops::Range<usize>> {
        None
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn measure(_work: impl FnOnce()) -> Option<(usize, usize)> {
        None
    }
}
