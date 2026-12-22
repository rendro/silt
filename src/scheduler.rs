//! The scheduler: tasks on a pool of worker threads, and the threads
//! that run silt code of their own.
//!
//! Every piece of running silt code is a task to the scheduler, whoever
//! drives it:
//!
//! - a task of a call (`task.join`, `task.deadline`, ...), a stage of a
//!   stream and the handler of an HTTP request are run slice by slice by
//!   the workers;
//! - the program itself (`fn main`, a test, a REPL entry) is run by
//!   its own thread (`Scheduler::enter`).
//!
//! Each of them waits in the same place, the registry of parked tasks
//! ([`Parking`]), for the same thing, a [`Wait`]: a spawned task is
//! taken off its worker and put back on the run queue when its wait
//! ends; a thread waits where it is (`Scheduler::block_thread`) and,
//! where there are no workers, runs the queued tasks while it does.
//!
//! # Deadlock, and the end of a program
//!
//! Tasks are counted by owner (`Vm::set_task_owner`): the program, or one
//! test of a test run, with which the tasks of its file's top-level
//! code count (`Vm::set_task_owner_within`). The tasks of an owner have
//! come to a stop when each has ended or waits, none of the waits
//! will end by itself (it has no deadline, and it is not on a channel
//! that a timer will close or that a stop signal is sent into), and no I/O operation that one of them
//! waits for is in flight (`Scheduler::external`). That is checked
//! when one of them parks or ends and when something external of
//! theirs ends; it is exact and stays true, so the event that
//! completes it sees it.
//!
//! - If the program's own thread is in a wait then, the program is
//!   deadlocked: the wait fails with the error.
//!
//! A timer that will close a channel which no task waits on wakes
//! nobody, and holds nothing up. Once the program's own code has
//! ended, nothing is waited for: `Scheduler::stop_tasks` ends the
//! owner's tasks where they are.
//!
//! # A panic of the runtime
//!
//! A panic inside a builtin, a host function, an I/O operation or the
//! host's clock is caught where that is called, and is the error of
//! the call. A panic anywhere else on a thread of the runtime (a
//! worker, the timer's thread, a thread of the I/O pool) is a bug of
//! the runtime itself, whose state is not to be trusted after it: it
//! ends the program. It is caught at the top of the thread
//! (`Inner::fail`), no worker takes another task, and the program's
//! own thread gives the panic on, out of the call of the VM it is in
//! or makes next (`Scheduler::give_panic_on`): where a panic of the
//! program's own code on that thread comes out. That is all the
//! library does: it never ends an embedder's process. In a process
//! that is silt's own ([`exit_on_panic`], which the `silt` command
//! calls) no such panic is caught: it ends the process where it is
//! raised, on the thread that raised it, whatever the program's
//! thread is doing.

use parking_lot::{Condvar, Mutex, ReentrantMutex};
use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::panic::{AssertUnwindSafe, PanicHookInfo, UnwindSafe, catch_unwind, resume_unwind};
use std::sync::Arc;
use std::sync::Once;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use crate::runtime::handle::{StageOf, TaskHandle};
use crate::runtime::sync::channel::{Holding, let_go_held, task_slice};
use crate::runtime::sync::{
    self, Channel, Counted, Counts, Fired, Parking, Resumed, Source, TaskId, Wait, Waiting,
};
use crate::source::Span;
use crate::value::Value;
use crate::vm::{HostIo, Vm, VmError};

#[cfg(any(test, feature = "test-hooks"))]
pub mod test_support;

/// Maximum number of live (active + blocked + queued) tasks the scheduler allows.
pub(crate) const MAX_TASKS: usize = 100_000;

/// Stack size of every scheduler worker thread, in bytes.
///
/// A silt call takes a frame of the VM and no native stack, however it
/// is made, and a value that is nested deeply is compared, hashed,
/// shown and dropped on none. What still goes down a value on the
/// worker's native stack is its encoding as JSON or TOML, to the bound
/// those have (`MAX_ENCODE_DEPTH` levels, src/builtins/data.rs): in a
/// debug build that takes megabytes, more than the platform default
/// for a spawned thread (2 MiB) holds. A native stack overflow aborts
/// the whole process.
///
/// On 64-bit targets the value equals the main thread's reserve
/// (`SILT_STACK_SIZE` in `src/cli/mod.rs`, 256 MiB), so a program can
/// work on the same values inside a task as outside of it. The
/// size is a reservation of address space: memory is committed page by
/// page as the stack grows, so a worker that never recurses deeply
/// costs what it cost before. There are `max(cores, 2)` workers; on a
/// 64-core machine they reserve 16 GiB of a 128 TiB address space.
///
/// On 32-bit targets the address space is the limit (2 to 4 GiB for
/// everything), so workers get 16 MiB there: 8 times the default, and
/// 64 workers still fit.
pub(crate) const WORKER_STACK_BYTES: usize = if cfg!(target_pointer_width = "64") {
    256 * 1024 * 1024
} else {
    16 * 1024 * 1024
};

/// How many failures that nothing read are shown for each owner; the
/// rest are counted. Past these, a failure is kept only while the
/// program can still read it (it holds the stage whose output it is): a
/// long-running program whose stages keep failing must not grow without
/// bound.
const MAX_SHOWN_FAILURES: usize = 64;

/// Why a text is no duration that silt can wait for ([`parse_duration`]).
#[derive(Debug, PartialEq, Eq)]
enum NoDuration {
    /// It is no whole number above 0 with a unit.
    NotOne,
    /// It is one, longer than a count of seconds holds.
    TooLong,
}

/// A duration like `"30s"`, `"500ms"`, `"5m"`, `"2h"`: a whole number
/// above 0 with a unit.
fn parse_duration(s: &str) -> Result<Duration, NoDuration> {
    let s = s.trim();
    let unit_start = s
        .find(|c: char| c.is_alphabetic())
        .ok_or(NoDuration::NotOne)?;
    let (num_part, unit) = s.split_at(unit_start);
    let per = match unit.trim().to_lowercase().as_str() {
        "ms" => None,
        "s" | "sec" | "secs" => Some(1),
        "m" | "min" | "mins" => Some(60),
        "h" | "hr" | "hrs" => Some(3600),
        _ => return Err(NoDuration::NotOne),
    };
    let digits = num_part.trim();
    let n: u64 = match digits.parse() {
        Ok(n @ 1..) => n,
        // (Digits alone, too many for the count.)
        Err(_) if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => {
            return Err(NoDuration::TooLong);
        }
        _ => return Err(NoDuration::NotOne),
    };
    match per {
        None => Ok(Duration::from_millis(n)),
        Some(per) => n
            .checked_mul(per)
            .map(Duration::from_secs)
            .ok_or(NoDuration::TooLong),
    }
}

/// The value of the environment variable `name`; `None` where it is
/// not set or empty.
fn setting(name: &str) -> Option<String> {
    std::env::var_os(name)
        .map(|value| value.to_string_lossy().into_owned())
        .filter(|value| !value.trim().is_empty())
}

/// `SILT_IO_TIMEOUT`: `Ok(None)` where it is not set, the error's text
/// where silt cannot read it.
fn io_timeout_setting() -> Result<Option<Duration>, String> {
    let Some(value) = setting("SILT_IO_TIMEOUT") else {
        return Ok(None);
    };
    match parse_duration(&value) {
        Ok(timeout) => Ok(Some(timeout)),
        Err(NoDuration::NotOne) => Err(format!(
            "SILT_IO_TIMEOUT='{value}' is not a duration: write a whole number above 0 with a unit, as in 500ms, 5s, 2m or 1h"
        )),
        Err(NoDuration::TooLong) => Err(format!(
            "SILT_IO_TIMEOUT='{value}' is longer than silt can wait: write a shorter duration, as in 500ms, 5s, 2m or 1h"
        )),
    }
}

/// `SILT_TIME_SLICE`: `Ok(None)` where it is not set, the error's text
/// where silt cannot read it.
fn time_slice_setting() -> Result<Option<usize>, String> {
    let Some(value) = setting("SILT_TIME_SLICE") else {
        return Ok(None);
    };
    match value.trim().parse::<usize>() {
        Ok(slice) if slice > 0 => Ok(Some(slice)),
        _ => Err(format!(
            "SILT_TIME_SLICE='{value}' is not a number of steps: write a whole number above 0, as in 500"
        )),
    }
}

/// `SILT_FRAME_BUDGET`, in MiB: `Ok(None)` where it is not set, the
/// error's text where silt cannot read it.
pub(crate) fn frame_budget_setting() -> Result<Option<usize>, String> {
    let Some(value) = setting("SILT_FRAME_BUDGET") else {
        return Ok(None);
    };
    match value.trim().parse::<usize>() {
        Ok(mib) if mib > 0 => Ok(Some(mib)),
        _ => Err(format!(
            "SILT_FRAME_BUDGET='{value}' is not a number of MiB: write a whole number above 0, as in 64"
        )),
    }
}

/// What is wrong with the runtime's settings in the environment
/// (`SILT_IO_TIMEOUT`, `SILT_TIME_SLICE`, `SILT_FRAME_BUDGET`), if
/// anything. `silt run` and `silt test` refuse to start then: a safety
/// setting with a typo would otherwise be silently not there.
pub(crate) fn settings_error() -> Option<String> {
    io_timeout_setting()
        .err()
        .or_else(|| time_slice_setting().err())
        .or_else(|| frame_budget_setting().err())
}

/// What the error of an I/O operation says when the wait for it ended
/// at `SILT_IO_TIMEOUT`. (A `task.deadline` ends the function it runs,
/// not a wait of it: see `builtins::concurrency`.)
pub(crate) const IO_TIMEOUT: &str = "I/O timeout (SILT_IO_TIMEOUT exceeded)";

/// Result of running a task's VM for one time slice.
pub(crate) enum SliceResult {
    /// Time slice expired; task is still runnable.
    Yielded,
    /// Task completed with a value.
    Completed(Value),
    /// Task failed with an error.
    Failed(VmError),
    /// The task waits for this.
    Blocked(Wait),
}

/// A lightweight task scheduled on the M:N thread pool.
struct Task {
    id: usize,
    vm: Vm,
    handle: Arc<TaskHandle>,
    /// The tasks it is counted with: those of its owner.
    group: Arc<Group>,
    /// Whether a slice of it has run. A task that is cancelled before
    /// its first slice is dropped without running; one that has run
    /// goes on for the steps a cancelled task has
    /// ([`Inner::late_slice`]).
    ran: bool,
}

/// The tasks of one owner (`Vm::set_task_owner`): the program, or one
/// test of a test run. Whether a program is deadlocked, and whether it
/// has ended, is asked of its own tasks: what an earlier test left
/// behind does not count.
struct Group {
    owner: u64,
    /// The tasks that have not ended: spawned tasks, and threads that
    /// are running silt code.
    live: AtomicUsize,
    /// What can end a wait of one of them from outside the tasks: I/O
    /// operations in flight. See [`External`]. (The deadline of a wait
    /// is seen on the wait.)
    external: AtomicUsize,
    /// The tasks that wait or are on their way into a wait: never
    /// fewer than those that wait. A look without a lock that spares
    /// most of the exact ones.
    parking: AtomicUsize,
    /// Those that wait, as the registry counts them: a second look
    /// without a lock, which spares the exact one unless every task
    /// waits and no wait will end ([`Inner::check`]).
    waits: Counts,
    /// Set while its tasks are being stopped
    /// ([`Scheduler::stop_tasks`]): none of them runs another slice
    /// or enters a wait.
    stopped: AtomicBool,
}

/// The scheduler of one program.
pub(crate) struct Scheduler {
    inner: Arc<Inner>,
    /// The worker threads, started by the first task.
    workers: Mutex<Option<Vec<thread::JoinHandle<()>>>>,
}

/// Who waits in the registry of parked tasks.
// Nearly every sleeper is a task.
#[allow(clippy::large_enum_variant)]
enum Sleeper {
    /// A spawned task: it goes back on the run queue.
    Task(Task),
    /// A thread that runs silt code of its own: it is told.
    Thread(Arc<ThreadPark>),
}

impl Counted for Sleeper {
    /// A sleeper is counted with the tasks of its owner.
    fn counts(&self) -> &Counts {
        match self {
            Sleeper::Task(task) => &task.group.waits,
            Sleeper::Thread(park) => &park.group.waits,
        }
    }
}

/// Where a thread that waits finds how its wait ended, and sleeps
/// until it has.
struct ThreadPark {
    state: Mutex<ThreadState>,
    wake: Condvar,
    /// The spawned task whose slice the thread runs, if it is a
    /// worker's.
    task: Option<usize>,
    /// The tasks that the code on the thread counts with: those of
    /// its owner (`Vm::set_task_owner`).
    group: Arc<Group>,
}

#[derive(Default)]
struct ThreadState {
    resumed: Option<Resumed>,
    /// There may be something to do for the thread while it waits: a
    /// task to run where there are no workers, a deadline to keep
    /// where there is no timer thread.
    poked: bool,
}

struct Inner {
    /// Which scheduler of the process this is.
    id: u64,
    /// The scheduler itself, for a look that is to come again later
    /// ([`stops_pending`]).
    me: Weak<Inner>,
    queue: Mutex<RunQueue>,
    /// The length of the queue, for a look without its lock.
    queued: AtomicUsize,
    /// How many workers look for a task without sleeping.
    spinning: AtomicUsize,
    /// The workers wait here for a task.
    work: Condvar,
    /// The threads that wait in [`Scheduler::block_thread`].
    waiting_threads: Mutex<Vec<Arc<ThreadPark>>>,
    shutdown: AtomicBool,
    /// Whether worker threads run the queue.
    has_workers: AtomicBool,
    /// The spawned tasks that have not ended, for `MAX_TASKS`.
    spawned: AtomicUsize,
    /// The tasks by owner.
    groups: Mutex<HashMap<u64, Arc<Group>>>,
    parking: Parking<Sleeper>,
    /// What the program's own thread waits for, while it waits: it is
    /// told when its tasks can do nothing more.
    main: Mutex<Option<Main>>,
    /// The verdict, between the check that gave it and the program's
    /// thread that raises it.
    deadlock: Mutex<Option<VmError>>,
    /// Test-only: the event whose check gave the verdict ([`GivenAt`]).
    #[cfg(test)]
    verdict_given_at: Mutex<Option<&'static str>>,
    /// The names of the waits of threads.
    next_thread_wait: AtomicU64,
    /// The owner tag of the tasks spawned outside any task
    /// (`Scheduler::set_owner`).
    owner: AtomicU64,
    /// The owner tag of the tasks that are there besides those of
    /// `owner`; 0 for none.
    outer: AtomicU64,
    /// Whether the thread that runs the program knows this scheduler
    /// (`StartedSchedulers`).
    registered: AtomicBool,
    /// Whether a task or an I/O operation was ever started
    /// ([`Scheduler::begin`]): until then no thread of the runtime that
    /// may read the environment exists.
    begun: AtomicBool,
    /// The thread that fires the timer waits here for the next
    /// deadline, or for an earlier one to be armed.
    timer_lock: Mutex<TimerThread>,
    timer_wake: Condvar,
    /// Global I/O timeout from `SILT_IO_TIMEOUT`. When set, every wait
    /// for I/O ends after it.
    global_io_timeout: Option<Duration>,
    /// Tasks that ended with an error, kept for the report of failures
    /// that nothing read. See `report_unread_failures`.
    failed_tasks: Mutex<FailedTasks>,
    /// Set when a front end takes the failures that nothing read itself
    /// (`Scheduler::collect_unread_failures`): the scheduler prints none.
    collecting: AtomicBool,
    /// The host's clock and stderr.
    io: HostIo,
    /// Set when a thread of the runtime has panicked
    /// ([`Inner::fail`]): no task runs another slice, and the
    /// program's thread gives the panic on.
    broken: AtomicBool,
    /// That panic.
    panic: Mutex<Panicked>,
    /// The code of the first `process.exit` that ended the run
    /// ([`Scheduler::exit`]).
    exit: OnceLock<u8>,
    /// The flag of the REPL entry that runs, which a Ctrl-C sets
    /// ([`Scheduler::interrupt`]).
    entry: Mutex<Option<Arc<AtomicBool>>>,
    /// Test-only: where the runtime is to panic, once at each
    /// ([`PanicAt`]).
    #[cfg(any(test, feature = "test-hooks"))]
    panic_at: Mutex<Vec<PanicAt>>,
    /// Test-only: whether the next call of a builtin is to panic
    /// ([`PanicAt::Builtin`]). (Not in the list above: every call of a
    /// builtin asks, and reads this without a lock.)
    #[cfg(any(test, feature = "test-hooks"))]
    panic_in_a_builtin: AtomicBool,
    /// Test-only: the same for the next call a worker makes
    /// ([`PanicAt::BuiltinOfATask`]).
    #[cfg(any(test, feature = "test-hooks"))]
    panic_in_a_builtin_of_a_task: AtomicBool,
    /// Test-only: how often the stop of a stream stage of this scheduler
    /// has done its work (`Scheduler::count_a_stage_stop`).
    #[cfg(test)]
    stage_stops: AtomicUsize,
    /// Test-only: how many inputs the merges of streams have looked at
    /// or waited for ([`Scheduler::count_looks`]).
    #[cfg(test)]
    looks: AtomicUsize,
}

/// The panic of a thread of the runtime ([`Inner::fail`]).
#[derive(Default)]
struct Panicked {
    /// What it was raised with, until the program's thread takes it.
    payload: Option<Box<dyn Any + Send>>,
    /// Its message, for a call of the VM that comes after that.
    text: String,
}

/// Test-only: a place in the runtime's own code, outside every catch
/// of a builtin's or a host function's panic, where a test makes the
/// runtime panic once (`silt::vm::panic_for_test`). No silt program
/// can make it panic there.
#[cfg(any(test, feature = "test-hooks"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanicAt {
    /// On the worker that is about to run a slice of the spawned task
    /// with this id (`<handle:id>`), when the task has run before: a
    /// task that waited is lost as it is woken. A test's task must
    /// certainly have such a slice. A `time.sleep` makes it so (it
    /// always ends the slice); a receive does not (it may find its
    /// value there, and the task goes on in its first slice).
    Task(usize),
    /// On the program's own thread, when a wait of its code has ended.
    Program,
    /// On the timer's thread, when a deadline is due. Every deadline
    /// of a wait goes through the timer then, one that had passed
    /// when its wait began too (`Timer::fire_every_deadline`).
    Timer,
    /// On a thread of the I/O pool, when its operation has returned
    /// and before the value is handed to the waiter.
    Io,
    /// On the thread that drops the VM, as the scheduler is shut down.
    Shutdown,
    /// On a thread that is unwinding from a panic, as it drops a VM:
    /// a second panic while the first is on its way.
    Unwinding,
    /// Inside the next call of a builtin, on the thread that makes
    /// it. This one is no panic of the runtime: it is the error of
    /// the call, as a panic of a builtin's own code would be.
    Builtin,
    /// The same inside the next call of a builtin that a worker
    /// makes: in a spawned task. (The first call of a builtin in any
    /// program is on the program's own thread.)
    BuiltinOfATask,
}

/// The tasks that wait for a worker.
#[derive(Default)]
struct RunQueue {
    tasks: VecDeque<Task>,
    /// How many workers sleep until a task comes.
    sleepers: usize,
}

/// The thread that fires the timer.
#[derive(PartialEq)]
enum TimerThread {
    /// No deadline has needed it yet.
    Idle,
    Running,
    /// It could not be started: the threads that wait and the workers
    /// without work fire the timer. (While every worker runs a task
    /// and no thread waits, nobody does: a deadline is then late by
    /// as long as that lasts.)
    Unavailable,
}

/// What the program's own thread waits for.
#[derive(Clone)]
struct Main {
    /// The tasks of the owner it runs code for.
    group: Arc<Group>,
    /// The tasks that are there besides, and count with them
    /// (`Vm::set_task_owner_within`).
    outer: Option<Arc<Group>>,
    waits: MainWaits,
}

impl Main {
    /// The thread that calls is the program's own, and `group` its
    /// owner's tasks.
    fn of_this_thread(inner: &Inner, group: Arc<Group>, waits: MainWaits) -> Main {
        let outer = inner.outer.load(Ordering::SeqCst);
        Main {
            group,
            outer: (outer != 0).then(|| inner.group_of(outer)),
            waits,
        }
    }

    /// Whether the tasks of `owner` are among those it waits on.
    fn counts(&self, owner: u64) -> bool {
        self.group.owner == owner || self.outer.as_ref().is_some_and(|g| g.owner == owner)
    }

    fn groups(&self) -> impl Iterator<Item = &Arc<Group>> {
        std::iter::once(&self.group).chain(&self.outer)
    }
}

#[derive(Clone)]
enum MainWaits {
    /// In a wait of the program's code: when no task it waits on can
    /// go on, that is a deadlock, and the wait fails.
    Blocked(TaskId),
    /// For its tasks to have ended, each stopped where it was
    /// ([`Scheduler::stop_tasks`]).
    Stopping(Arc<ThreadPark>),
}

/// Something outside the tasks that can end a wait, for as long as it
/// lives: an I/O operation in flight, a thread that serves the
/// program. While one exists the program is neither deadlocked nor
/// ended. It is dropped after the last thing it does for a task has
/// returned.
pub(crate) struct External(Arc<Inner>, Arc<Group>);

impl Drop for External {
    fn drop(&mut self) {
        self.1.external.fetch_sub(1, Ordering::SeqCst);
        self.0.check(&self.1);
    }
}

thread_local! {
    /// What silt code the thread is running: it is a worker in a slice,
    /// or holds a [`Running`], and is counted for it.
    static CURRENT: RefCell<Option<Current>> = const { RefCell::new(None) };
}

/// The silt code that a thread runs, which is of one scheduler. A host
/// function may run a program in a `Vm` of its own: the thread runs that
/// program's code then, until it returns, and nothing of the program
/// around it (its task, its owner) is the inner one's.
struct Current {
    /// The scheduler ([`Inner::id`]).
    scheduler: u64,
    /// The task whose slice it is: the spawner of a task the slice
    /// starts (`runtime::family`), which has its owner. None for the
    /// program's own code.
    task: Option<Arc<TaskHandle>>,
}

/// A thread that is running silt code of its own, from
/// [`Scheduler::enter`] until it is dropped: it counts as a task.
pub(crate) struct Running {
    inner: Arc<Inner>,
    /// The tasks it counts with, and what the thread ran before (code of
    /// another scheduler, or nothing); `None` for a guard taken on a
    /// thread that was counted already.
    counted: Option<(Arc<Group>, Option<Current>)>,
    /// The code ended by a failure ([`Running::failed`]).
    failed: bool,
    /// The feeders its takes hold back until it waits or ends
    /// ([`Holding`]); with `counted`.
    holding: Option<Holding>,
}

impl Running {
    /// The code ended by a failure: what it printed is waited for only
    /// while the reader takes some of it, so that the failure is said
    /// even where the output is stuck (a pipe nobody reads).
    pub(crate) fn failed(&mut self) {
        self.failed = true;
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some((group, before)) = self.counted.take() {
            // What the code printed is written out before the call
            // that ran it returns (and the thread still counts while
            // it waits for that).
            if thread::panicking() || self.failed {
                self.inner.io.drain_failing(LAST_WORDS);
            } else {
                self.inner.io.drain();
            }
            if let Some(holding) = self.holding.take() {
                holding.end(&self.inner.parking);
            }
            let _ = CURRENT.try_with(|current| current.replace(before));
            group.live.fetch_sub(1, Ordering::SeqCst);
            self.inner.check(&group);
        }
    }
}

impl Scheduler {
    /// Create a new scheduler (does NOT start worker threads yet). Its
    /// deadlines are read on the clock of `io`, and its reports go to
    /// the stderr of `io`.
    pub(crate) fn new(io: HostIo) -> Self {
        // (A value silt cannot read is refused before the program
        // starts: `settings_error`.)
        let global_io_timeout = io_timeout_setting().ok().flatten();
        let timer = sync::Timer::new(io.clone());
        let inner = Arc::new_cyclic(|inner: &Weak<Inner>| {
            let ready = inner.clone();
            static SCHEDULERS: AtomicU64 = AtomicU64::new(0);
            Inner {
                id: SCHEDULERS.fetch_add(1, Ordering::Relaxed),
                me: inner.clone(),
                queue: Mutex::default(),
                queued: AtomicUsize::new(0),
                spinning: AtomicUsize::new(0),
                work: Condvar::new(),
                waiting_threads: Mutex::new(Vec::new()),
                shutdown: AtomicBool::new(false),
                has_workers: AtomicBool::new(false),
                spawned: AtomicUsize::new(0),
                groups: Mutex::new(HashMap::new()),
                parking: Parking::new(timer, move |sleeper, resumed| {
                    // Without a scheduler the task is dropped.
                    if let Some(inner) = ready.upgrade() {
                        inner.ready(sleeper, resumed);
                    }
                }),
                main: Mutex::new(None),
                deadlock: Mutex::new(None),
                #[cfg(test)]
                verdict_given_at: Mutex::new(None),
                next_thread_wait: AtomicU64::new(0),
                owner: AtomicU64::new(0),
                outer: AtomicU64::new(0),
                registered: AtomicBool::new(false),
                begun: AtomicBool::new(false),
                timer_lock: Mutex::new(TimerThread::Idle),
                timer_wake: Condvar::new(),
                global_io_timeout,
                failed_tasks: Mutex::new(FailedTasks::default()),
                collecting: AtomicBool::new(false),
                io,
                broken: AtomicBool::new(false),
                panic: Mutex::default(),
                exit: OnceLock::new(),
                entry: Mutex::default(),
                #[cfg(any(test, feature = "test-hooks"))]
                panic_at: Mutex::new(Vec::new()),
                #[cfg(any(test, feature = "test-hooks"))]
                panic_in_a_builtin: AtomicBool::new(false),
                #[cfg(any(test, feature = "test-hooks"))]
                panic_in_a_builtin_of_a_task: AtomicBool::new(false),
                #[cfg(test)]
                stage_stops: AtomicUsize::new(0),
                #[cfg(test)]
                looks: AtomicUsize::new(0),
            }
        });
        Scheduler {
            inner,
            workers: Mutex::new(None),
        }
    }

    /// Ensure worker threads are running.
    ///
    /// Returns an error if not a single worker thread could be started.
    /// If some but not all could be started, the scheduler runs with
    /// those.
    #[cfg(not(target_arch = "wasm32"))]
    fn ensure_workers(&self) -> Result<(), String> {
        let mut guard = self.workers.lock();
        if guard.is_some() {
            return Ok(());
        }

        let num_workers = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .max(2); // At least 2 workers to avoid deadlocks

        let mut handles = Vec::with_capacity(num_workers);
        // Workers reserve `WORKER_STACK_BYTES`. Where the system refuses
        // a reservation that large (an address-space limit, strict
        // overcommit), the first worker falls back to the default stack,
        // and the rest follow it; the program runs.
        let mut stack_bytes = Some(WORKER_STACK_BYTES);
        while handles.len() < num_workers {
            let inner = self.inner.clone();
            let mut builder = thread::Builder::new().name("silt-worker".into());
            if let Some(bytes) = stack_bytes {
                builder = builder.stack_size(bytes);
            }
            let spawned = builder.spawn(move || worker_loop(inner));
            match spawned {
                Ok(handle) => handles.push(handle),
                Err(_) if handles.is_empty() && stack_bytes.is_some() => stack_bytes = None,
                Err(e) if handles.is_empty() => {
                    return Err(format!("cannot start a scheduler worker thread: {e}"));
                }
                // The workers started so far run the tasks.
                Err(_) => break,
            }
        }
        self.inner.has_workers.store(true, Ordering::SeqCst);
        *guard = Some(handles);
        Ok(())
    }

    /// Report on the host's stderr every task of this scheduler that
    /// failed and whose error nothing read (the output of a stream stage
    /// that nobody read) and no cancel dismissed. Each failure is
    /// reported once, so the call can be repeated. Returns the number of
    /// failures that this call reported.
    ///
    /// It runs by itself when the scheduler is dropped and when the
    /// thread that spawned the first task ends. A caller that ends the
    /// process in another way (`std::process::exit`) calls it before
    /// that.
    ///
    /// While the failures are collected (`collect_unread_failures`),
    /// this reports nothing: the front end takes them with
    /// `take_unread_failures` and reports them.
    pub(crate) fn report_unread_failures(&self) -> usize {
        report_unread_failures(&self.inner)
    }

    /// Whether a task of the program has failed and nothing has read
    /// the failure or dismissed it: the program ends by a failure then.
    pub(crate) fn has_unread_failures(&self) -> bool {
        let tasks = self.inner.failed_tasks.lock();
        tasks.owners.values().any(|failed| {
            failed.counted > 0 || failed.handles.iter().any(|h| h.has_unread_failure())
        })
    }

    /// From now on, keep the failures that nothing read for
    /// [`Scheduler::take_unread_failures`], instead of printing them on
    /// the host's stderr. This is for the front end that runs the
    /// program (`silt run`, `silt test`, the REPL, the oracle of the
    /// tests): it decides when a failure counts and renders the report
    /// with the program's files. It cannot be undone, and it is this
    /// scheduler's alone: another VM's goes on printing its own.
    ///
    /// A failure that is not taken is never reported: the front end
    /// takes them when the program has ended ([`Vm::stop_tasks`]), after
    /// which no task can fail.
    pub(crate) fn collect_unread_failures(&self) {
        self.inner.collecting.store(true, Ordering::SeqCst);
    }

    /// Take every failure of the current owner's tasks that has been
    /// recorded since the last take, that nothing read and that no
    /// cancel dismissed. Each failure is given out once. Those of
    /// another owner stay: a stream of a test file's top-level code may
    /// be read by a later test.
    pub(crate) fn take_unread_failures(&self) -> UnreadFailures {
        let owner = self.inner.current_owner();
        // The lock is released at the end of this statement; the
        // handles are dropped after that.
        let given = self.inner.failed_tasks.lock().take(owner);
        let failures = given
            .shown
            .into_iter()
            .map(|(handle, error)| UnreadFailure::of(&handle, error))
            .collect();
        UnreadFailures {
            failures,
            not_shown: given.not_shown,
        }
    }

    /// Start the task `id`, whose VM `vm` has its first frame and
    /// whose result goes to `handle`.
    ///
    /// Returns an error if the live-task count has reached the
    /// scheduler's hard task limit.
    pub(crate) fn submit(
        &self,
        id: usize,
        mut vm: Vm,
        handle: Arc<TaskHandle>,
    ) -> Result<(), VmError> {
        self.begin();
        // The stages that were stopped first: their slots count.
        run_deferred();
        vm.cancelled = Some(handle.cancel_flag());
        vm.deadline = handle.deadline();
        vm.late = handle.deadline().map(|_| handle.late());
        vm.over = handle.deadline().map(|_| handle.over_flag());
        if self.inner.shutdown.load(Ordering::SeqCst) {
            return Err(VmError::ending(
                "cannot spawn a task: the VM that ran the program has been dropped".into(),
            ));
        }
        if self.inner.broken.load(Ordering::SeqCst) {
            return Err(VmError::ending(
                "cannot spawn a task: a thread of the runtime has panicked".into(),
            ));
        }
        // A target without threads runs the tasks on the threads that
        // wait ([`Scheduler::block_thread`]).
        #[cfg(not(target_arch = "wasm32"))]
        self.ensure_workers().map_err(VmError::new)?;
        let current = self.inner.spawned.load(Ordering::SeqCst);
        if current >= MAX_TASKS {
            return Err(VmError::new(format!(
                "task limit exceeded: {} tasks running (max {MAX_TASKS})",
                current
            )));
        }
        // The thread that spawns the first task is the one that runs
        // the program. When it ends, the program has ended: see
        // `StartedSchedulers`.
        if !self.inner.registered.swap(true, Ordering::SeqCst) {
            let _ = STARTED_HERE.try_with(|started| {
                started
                    .schedulers
                    .borrow_mut()
                    .push(Arc::downgrade(&self.inner));
            });
        }
        // A task spawned in the slice of another is that one's: a cancel
        // of the spawner reaches it. One spawned by a task that has been
        // cancelled is cancelled at once, and never runs. Not a stream's
        // stage: as a cancel of the spawner does not go into one
        // (`family::running_below`), the stage is its stream's, and ends
        // when the stream's readers let it go. The spawner may still hand
        // the stream on in its last steps, and whoever has it then reads
        // it whole.
        if let Some(spawner) = self.inner.in_slice(Arc::clone)
            && crate::runtime::family::spawned(&spawner, &handle)
            && handle.stage_of().is_none()
        {
            handle.cancel_spawned(self.wake());
        }
        let group = self.inner.group(handle.owner());
        self.inner.spawned.fetch_add(1, Ordering::SeqCst);
        group.live.fetch_add(1, Ordering::SeqCst);
        self.inner.enqueue(Task {
            id,
            vm,
            handle,
            group,
            ran: false,
        });
        Ok(())
    }

    /// What every operation on a channel or a cell is given: it hands
    /// the tasks whose wait the operation ended back to this scheduler.
    pub(crate) fn wake(&self) -> &dyn sync::Wake {
        &self.inner.parking
    }

    /// A slice of the code that this thread runs has ended: the feeders
    /// it held back go on (`Holding`), as they do after a task's slice.
    pub(crate) fn slice_ended(&self) {
        let_go_held(&self.inner.parking);
    }

    /// A cancel of the task `handle` (a stream stage that nobody reads
    /// any more, a deadline's function that its caller let go of). What
    /// becomes of the task depends on where it is:
    ///
    /// - It waits: its wait ends without taking or sending anything,
    ///   and the task is ended there.
    /// - It has never run: it is dropped without running.
    /// - It runs, or is to run again: a wait that had ended when the
    ///   cancel came stays ended, and the value a receive of the task
    ///   was handed, or that the operation it waited for gave, is the
    ///   task's to use. The task goes on for a counted number of steps
    ///   ([`LATE_STEPS`], as a task past its deadline does) and is
    ///   ended where they are used up, or before that at the first
    ///   wait that cannot end at once (`Inner::run_once`). It takes
    ///   nothing new in them: an operation that would ends it too
    ///   (`Vm::takes_nothing_new`).
    ///
    /// The cancel also reaches every task that `handle`'s task spawned
    /// and that still runs, and every one that those spawned, also
    /// below a task that has returned ([`Inner::cancel_below`]). All of
    /// them have their result when this returns.
    pub(crate) fn cancel(&self, handle: &TaskHandle) {
        // The flag first: a task that is about to park reads it, and a
        // task it spawns from now on is cancelled at once. Then what it
        // spawned, before whoever waits for it learns of the cancel.
        handle.mark_cancelled();
        self.inner.cancel_below(handle);
        handle.cancel(self.wake());
        self.inner.parking.cancel(TaskId(handle.id as u64));
    }

    /// Stop the task `handle`, a task of a `task.join` or a
    /// `task.background` whose call is over: as a cancel of a task
    /// above it reaches it (a failure it had stands, and the tasks it
    /// spawned are stopped too), and as such a cancel ends its wait.
    pub(crate) fn stop_task(&self, handle: &TaskHandle) {
        handle.mark_cancelled();
        self.inner.cancel_below(handle);
        handle.cancel_spawned(self.wake());
        self.inner.parking.cancel(TaskId(handle.id as u64));
    }

    /// Close `channel` when the clock reads `deadline`. Until then a
    /// task that waits on the channel has a wait that will end.
    pub(crate) fn close_at(&self, deadline: Duration, channel: &Arc<Channel>) {
        let timer = self.inner.parking.timer();
        timer.close_at(deadline, channel);
        self.inner.timer_armed();
    }

    /// When a wait for I/O that starts now ends without a result:
    /// `SILT_IO_TIMEOUT` from now, if it is set.
    pub(crate) fn io_deadline(&self) -> Option<Duration> {
        self.inner
            .global_io_timeout
            .and_then(|timeout| self.inner.io.deadline_after(timeout))
    }

    /// The calling thread starts to run silt code of its own: it counts
    /// as a task until the guard is dropped. Nothing changes for a
    /// thread that counts already, with this scheduler's tasks.
    pub(crate) fn enter(&self) -> Running {
        let scheduler = self.inner.id;
        let ours = |current: &RefCell<Option<Current>>| {
            (current.borrow().as_ref()).is_some_and(|current| current.scheduler == scheduler)
        };
        let counted = (!CURRENT.with(ours)).then(|| {
            let group = self.inner.group(self.inner.current_owner());
            group.live.fetch_add(1, Ordering::SeqCst);
            let task = None;
            let before = CURRENT.with(|it| it.replace(Some(Current { scheduler, task })));
            (group, before)
        });
        Running {
            inner: self.inner.clone(),
            holding: counted.as_ref().map(|_| Holding::begin()),
            counted,
            failed: false,
        }
    }

    /// The owner tag of the tasks spawned from now on outside any task
    /// (by the thread that runs the program), and, if it is not 0,
    /// that of the tasks that count with them. See
    /// [`Vm::set_task_owner`] and [`Vm::set_task_owner_within`].
    pub(crate) fn set_owner(&self, owner: u64, outer: u64) {
        self.inner.outer.store(outer, Ordering::SeqCst);
        self.inner.owner.store(owner, Ordering::SeqCst);
    }

    /// Test-only: the stop of a stream stage of this scheduler does its
    /// work (src/builtins/stream.rs, `stage_on`).
    #[cfg(test)]
    pub(crate) fn count_a_stage_stop(&self) {
        self.inner.stage_stops.fetch_add(1, Ordering::SeqCst);
    }

    /// Test-only: a merge looks at `inputs` inputs, or waits for them.
    #[cfg(test)]
    pub(crate) fn count_looks(&self, inputs: usize) {
        self.inner.looks.fetch_add(inputs, Ordering::SeqCst);
    }

    /// The owner tag of a task spawned here and now.
    pub(crate) fn current_owner(&self) -> u64 {
        self.inner.current_owner()
    }

    /// A task or an I/O operation starts: from now on a thread other
    /// than the program's own may run code that reads the environment
    /// (a task's builtins, a name lookup of the I/O pool). It stays so
    /// for as long as the scheduler lives: a REPL session's, a
    /// program's.
    pub(crate) fn begin(&self) {
        self.inner.begun.store(true, Ordering::SeqCst);
    }

    /// Whether a task or an I/O operation was ever started
    /// ([`Scheduler::begin`]).
    pub(crate) fn begun(&self) -> bool {
        self.inner.begun.load(Ordering::SeqCst)
    }

    /// See [`External`]. It counts for the owner of the code that asks.
    pub(crate) fn external(&self) -> External {
        let group = self.inner.group(self.inner.current_owner());
        group.external.fetch_add(1, Ordering::SeqCst);
        External(self.inner.clone(), group)
    }

    /// The program's own code fails with an error that nothing
    /// catches: what its tasks have failed with by now is reported,
    /// though the frames it leaves let go of the streams they held.
    /// Called before those are dropped, by the thread that ran the code.
    pub(crate) fn keep_failures(&self) {
        let owner = self.inner.current_owner();
        self.inner.failed_tasks.lock().keep(owner);
    }

    /// The program's own code has ended: its tasks are stopped where
    /// they are. One that waits is dropped; one that runs ends with
    /// the slice it is in; none starts a wait or another slice.
    /// Returns when all have ended. What they had failed with by then
    /// stays to be reported; I/O that they started is not waited for.
    /// Called by the thread that ran the code, for the owner it ran it
    /// for (`Vm::set_task_owner`): a test stops its own tasks only.
    pub(crate) fn stop_tasks(&self) {
        let group = self.inner.group(self.inner.current_owner());
        // The streams that the code left were left while it ran: their
        // failures are dismissed (a stop may still be to run, of a thread
        // outside a slice: the timer's, as it ended a task by its
        // deadline).
        run_deferred();
        // What has failed by now is reported: a task that is dropped
        // lets go of the streams it held, and the stops of their stages
        // dismiss no failure of theirs, whenever they run.
        self.keep_failures();
        // The flag first: a task on its way into a wait reads it.
        group.stopped.store(true, Ordering::SeqCst);
        self.drop_waiting(&group);
        #[cfg(any(test, feature = "test-hooks"))]
        if END_RACE.swap(false, Ordering::SeqCst) {
            run_deferred();
            eprintln!("silt test hook: the deferred stops ran after the end");
        }
        self.wait_until_stopped(&group);
        group.stopped.store(false, Ordering::SeqCst);
    }

    /// Drop the tasks of `group` that wait.
    fn drop_waiting(&self, group: &Group) {
        let inner = &self.inner;
        let left: Vec<TaskId> = inner.parking.inspect(|waiting| {
            let of_owner =
                |waiting: &&Waiting<'_, Sleeper>| owner_of(waiting.sleeper) == group.owner;
            waiting.iter().filter(of_owner).map(|w| w.task).collect()
        });
        for task in left {
            inner.parking.end(task);
        }
    }

    /// What `look` gives, called while every task of the calling
    /// thread's owner waits and none can go on: `look` must not wait.
    /// Nothing if they do not come to that within a few milliseconds (a
    /// task computes). The thread runs no silt code of its own.
    #[cfg(feature = "repl")]
    pub(crate) fn while_all_wait<R>(&self, look: impl Fn() -> R) -> Option<R> {
        let group = self.inner.group(self.inner.current_owner());
        for wait in 0..20 {
            run_deferred();
            let found = self.inner.parking.inspect(|waiting| {
                let own = waiting
                    .iter()
                    .filter(|w| owner_of(w.sleeper) == group.owner);
                (own.count() == group.live.load(Ordering::SeqCst)).then(&look)
            });
            if found.is_some() {
                return found;
            }
            thread::sleep(Duration::from_micros(50 * wait));
        }
        None
    }

    /// The calling thread, the program's own, waits for the tasks of
    /// `group`, which have been told to stop, to have ended.
    fn wait_until_stopped(&self, group: &Arc<Group>) {
        let inner = &self.inner;
        let park = Arc::new(ThreadPark {
            state: Mutex::default(),
            wake: Condvar::new(),
            task: None,
            group: group.clone(),
        });
        let waits = MainWaits::Stopping(park.clone());
        *inner.main.lock() = Some(Main::of_this_thread(inner, group.clone(), waits));
        inner.check(group);
        inner.waiting_threads.lock().push(park.clone());
        let _ = inner.sleep_thread(&park);
        inner
            .waiting_threads
            .lock()
            .retain(|other| !Arc::ptr_eq(other, &park));
        *inner.main.lock() = None;
        // The wait is over too when a thread of the runtime panicked.
        inner.give_panic_on();
    }

    /// The calling thread waits for `wait` and gets how it ended. It
    /// counts as a task while it waits, if it does not already (a
    /// thread after [`Scheduler::enter`], a worker in a slice). `who`
    /// says whether the thread is the program's own: that one gets
    /// the error when the program is deadlocked. The other error is
    /// that the program has ended.
    pub(crate) fn block_thread(&self, wait: Wait, who: Blocks) -> Result<Fired, VmError> {
        let main = matches!(who, Blocks::Program);
        let inner = &self.inner;
        let _counted = self.enter();
        // The feeders that the code held back go on before it waits
        // (`Holding`): it may wait for what they do. (Not those of a
        // program around this one: `enter` has put its list aside.)
        let_go_held(&inner.parking);
        let group = inner.group(inner.current_owner());
        // The names of spawned tasks count up from 0.
        let id = TaskId(u64::MAX - inner.next_thread_wait.fetch_add(1, Ordering::Relaxed));
        if main {
            let waits = MainWaits::Blocked(id);
            *inner.main.lock() = Some(Main::of_this_thread(inner, group.clone(), waits));
        }
        let timed = wait.deadline.is_some();
        let park = Arc::new(ThreadPark {
            state: Mutex::default(),
            wake: Condvar::new(),
            task: inner.in_slice(|task| task.id),
            group: group.clone(),
        });
        let sleeper = Sleeper::Thread(park.clone());
        // Counted as on its way into the wait until the wait has ended
        // (`ready`: not as late as when the thread has woken), or was
        // over at once.
        group.parking.fetch_add(1, Ordering::SeqCst);
        // (As a task, a thread begins no wait once the program has exited
        // or the tasks that it counts with are being stopped: whoever
        // stops them has been through those that wait.)
        // Nor the program's own once a Ctrl-C has stopped its REPL entry.
        let interrupted = || {
            let entry = inner.entry.lock();
            main && entry.as_ref().is_some_and(|it| it.load(Ordering::SeqCst))
        };
        let refused = || {
            group.stopped.load(Ordering::SeqCst) || inner.exit.get().is_some() || interrupted()
        };
        // What the code let go of before it waits is stopped first, as
        // for a task.
        run_deferred();
        let resumed = match inner.parking.park(id, sleeper, wait, refused) {
            Some((_, resumed)) => {
                group.parking.fetch_sub(1, Ordering::SeqCst);
                resumed
            }
            None => {
                // What its wait let go of as it parked (the last hold of
                // the stream it feeds) is stopped too: the thread runs
                // no more until its wait ends, which the stop may do.
                run_deferred();
                if timed {
                    inner.timer_armed();
                }
                #[cfg(test)]
                let at = GivenAt::event("a thread parked");
                inner.check(&group);
                #[cfg(test)]
                drop(at);
                inner.wait_thread(&park)
            }
        };
        // The verdict is the program's thread's, and so is the panic
        // of a thread of the runtime, which ended the wait of every
        // thread: the others get the error of a program that is gone.
        let verdict = if main {
            *inner.main.lock() = None;
            inner.give_panic_on();
            inner.deadlock.lock().take()
        } else {
            None
        };
        match resumed {
            Resumed::Fired(fired) => Ok(fired),
            // (No thread has a deadline of its task: only a spawned
            // task's wait expires.)
            Resumed::Cancelled | Resumed::Expired => Err(match verdict {
                Some(verdict) => {
                    // A task that failed is the usual reason why the
                    // counterparty of the wait is missing: it is
                    // reported before the verdict.
                    let _ = report_unread_failures(inner);
                    verdict
                }
                None if interrupted() => VmError::interrupted(),
                None => VmError::ending("the VM that ran the program has been dropped".into()),
            }),
        }
    }
}

impl Scheduler {
    /// The program has called `process.exit(code)`, and that ends the
    /// run ([`crate::vm::Exit::EndsRun`]). The first call's code is the
    /// run's; a later one changes nothing. From here on no task runs
    /// another slice or begins a wait, every wait of the program ends,
    /// the threads that wait are told, and no failure of a task is
    /// recorded or reported: the program's own thread ends with the
    /// error of the exit (`Vm::run`).
    pub(crate) fn exit(&self, code: u8) {
        let inner = &self.inner;
        // The code first: a task or a thread on its way into a wait
        // reads it, and is refused the wait.
        if inner.exit.set(code).is_err() {
            return;
        }
        let waiting: Vec<TaskId> =
            (inner.parking).inspect(|waiting| waiting.iter().map(|w| w.task).collect());
        for task in waiting {
            inner.parking.end(task);
        }
        inner.poke_threads();
    }

    /// The code of the `process.exit` that ended the run, once there
    /// has been one ([`Scheduler::exit`]).
    pub(crate) fn exit_code(&self) -> Option<u8> {
        self.inner.exit.get().copied()
    }

    /// `entry` is the cancel flag of the VM that runs the program, while
    /// it runs a REPL entry; none when the entry is over.
    #[cfg(feature = "repl")]
    pub(crate) fn set_entry(&self, entry: Option<Arc<AtomicBool>>) {
        *self.inner.entry.lock() = entry;
    }

    /// Stop the REPL entry that runs, if one does, as a cancel stops a
    /// task: at its next step, or in its wait. Tasks go on.
    #[cfg(feature = "repl")]
    pub(crate) fn interrupt(&self) {
        let inner = &self.inner;
        // The flag first: a thread on its way into a wait reads it.
        match &*inner.entry.lock() {
            Some(entry) => entry.store(true, Ordering::SeqCst),
            None => return,
        }
        let waits = inner.main.lock().as_ref().map(|main| main.waits.clone());
        if let Some(MainWaits::Blocked(id)) = waits {
            inner.parking.end(id);
        }
    }

    /// If a thread of the runtime has panicked, the panic goes on
    /// here, on the calling thread: the program's own, between two
    /// slices of its code, where no catch of a builtin's panic is
    /// around it. See [`Inner::fail`].
    pub(crate) fn give_panic_on(&self) {
        self.inner.give_panic_on();
    }

    /// Whether a thread of the runtime has panicked ([`Inner::fail`]).
    pub(crate) fn is_broken(&self) -> bool {
        self.inner.broken.load(Ordering::SeqCst)
    }

    /// What a thread of the runtime that is not the scheduler's own
    /// raises when a panic has escaped to its top.
    pub(crate) fn alarm(&self) -> Alarm {
        Alarm(Arc::downgrade(&self.inner))
    }

    /// Test-only: the runtime panics once at `at`, beside the places
    /// it was told before.
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn panic_for_test(&self, at: PanicAt) {
        match at {
            PanicAt::Builtin => (self.inner.panic_in_a_builtin).store(true, Ordering::SeqCst),
            PanicAt::BuiltinOfATask => {
                (self.inner.panic_in_a_builtin_of_a_task).store(true, Ordering::SeqCst)
            }
            at => {
                // A deadline that has passed when its wait begins is
                // fired by the timer too: the panic does not depend on
                // how quickly a short wait began.
                if at == PanicAt::Timer {
                    self.inner.parking.timer().fire_every_deadline();
                }
                self.inner.panic_at.lock().push(at)
            }
        }
    }

    /// Test-only: panic on the calling thread, which is inside the
    /// call of a builtin, if a test asked for it
    /// ([`PanicAt::Builtin`]).
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn panic_in_a_builtin_for_test(&self) {
        let asked = &self.inner.panic_in_a_builtin;
        if asked.load(Ordering::Relaxed) && asked.swap(false, Ordering::SeqCst) {
            panic!("a panic made for a test: {:?}", PanicAt::Builtin);
        }
        let asked = &self.inner.panic_in_a_builtin_of_a_task;
        if asked.load(Ordering::Relaxed)
            && thread::current().name() == Some("silt-worker")
            && asked.swap(false, Ordering::SeqCst)
        {
            panic!("a panic made for a test: {:?}", PanicAt::BuiltinOfATask);
        }
    }

    /// Test-only: panic on the calling thread if it is unwinding from
    /// a panic and a test asked for a second one
    /// ([`PanicAt::Unwinding`]).
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn panic_while_unwinding_for_test(&self) {
        (self.inner).panic_for_test(|at| at == PanicAt::Unwinding && thread::panicking());
    }

    /// Test-only: panic on the calling thread, the program's own, if
    /// a test asked for it ([`PanicAt::Program`]).
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn panic_of_the_program_for_test(&self) {
        self.inner.panic_for_test(|at| at == PanicAt::Program);
    }
}

thread_local! {
    /// Whether a panic raised on this thread, outside every catch of
    /// a call's panic, is one of silt's own code: the command's own
    /// thread ([`exit_on_panic`]) and the threads of a runtime (a
    /// worker, the timer's thread, a thread of the I/O pool;
    /// [`a_thread_of_the_runtime`]).
    static ITS_PANICS_ARE_SILTS: Cell<bool> = const { Cell::new(false) };
    /// How many catches that make a panic the error of a call
    /// ([`catch_as_error`]) are around what this thread runs now, and
    /// calls that a panic is to unwind ([`unwinding`]).
    static CATCHES: Cell<u32> = const { Cell::new(0) };
}

/// The calling thread is a thread of a runtime: a panic that nothing
/// catches as the error of a call is the runtime's own. Each such
/// thread says so first thing.
pub(crate) fn a_thread_of_the_runtime() {
    ITS_PANICS_ARE_SILTS.with(|silts| silts.set(true));
}

/// `catch_unwind` where a panic is the error of what was called, and
/// the thread goes on: a builtin, a host function, an I/O operation,
/// the host's clock or output, a request of the language server. In
/// silt's own process the hook leaves a panic raised inside `call` to
/// this catch ([`exit_on_panic`]); a panic raised anywhere else on a
/// thread of silt's is the runtime's own and ends the process there.
#[inline]
pub(crate) fn catch_as_error<R>(call: impl FnOnce() -> R + UnwindSafe) -> thread::Result<R> {
    let around = CATCHES.with(|catches| catches.replace(catches.get() + 1));
    let caught = catch_unwind(call);
    CATCHES.with(|catches| catches.set(around));
    caught
}

/// Run `call` so that a panic raised inside it unwinds the calling
/// thread, as every panic does without the hook of [`exit_on_panic`]:
/// what the unwinding puts back is put back (the terminal, which the
/// REPL's line editor holds while it reads a line). On the command's
/// own thread the panic then reaches the top of the thread and ends
/// the process there ([`exit_with_internal_error`]).
#[cfg(feature = "repl")]
pub(crate) fn unwinding<R>(call: impl FnOnce() -> R) -> R {
    struct Around(u32);
    impl Drop for Around {
        fn drop(&mut self) {
            let _ = CATCHES.try_with(|catches| catches.set(self.0));
        }
    }
    let _around = Around(CATCHES.with(|catches| catches.replace(catches.get() + 1)));
    call()
}

/// The process is silt's own, not an embedder's, and the calling
/// thread is the command's own. From now on a panic of silt's own code
/// ends the process at once, where it is raised and on the thread
/// that raised it: Rust's lines for the panic, the internal-error
/// line, status 101 (`InternalError::end`). Such a panic is one
/// raised on the calling thread or on a thread of a runtime, outside
/// every catch that makes a panic the error of a call
/// (`catch_as_error`) and outside what is run to unwind
/// (`unwinding`). The `silt` command calls this first thing on
/// its thread. Nothing else does, and nothing an embedder does by
/// using the library sets it: without it the panic is caught at the
/// top of the runtime's thread, comes out of the embedder's call of
/// the VM, and its process lives.
///
/// It is done in Rust's panic hook, which runs before the panicking
/// thread unwinds: the process's end is decided at the moment of the
/// panic, not when the panic has reached the top of its thread, and
/// no other thread can end the process with a status of its own in
/// between. Rust's lines for a panic are written under one lock, and
/// only while the process is not ending:
///
/// - a panic of silt's own code that is the first to end the process
///   writes them, then the internal-error line;
/// - a panic of silt's own code that comes when the process is
///   already ending, with a status or with the internal error, writes
///   nothing, and its thread waits for the end;
/// - any other panic (the error of a call, or a thread that is not
///   silt's) writes them as it always did and goes on to its catch,
///   but writes nothing once the process is ending with the internal
///   error: nothing follows that line.
///
/// So a process has Rust's lines for a panic of silt's own code, the
/// internal-error line and the status 101 all together or none of
/// them. (A stdout whose reader has gone does not kill a process that
/// is ending so: `no_death_by_a_closed_stdout`. A death by the closed
/// pipe that the kernel decided before, for a write at SIGPIPE's
/// default, is not silt's to stop: on macOS a pending default-action
/// kill acts like SIGKILL, and a thread that panics in that moment can
/// still get Rust's lines out before the process is gone.)
pub(crate) fn exit_on_panic() {
    ITS_PANICS_ARE_SILTS.with(|silts| silts.set(true));
    static HOOKED: Once = Once::new();
    HOOKED.call_once(|| {
        let rusts = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic| at_a_panic(&*rusts, panic)));
    });
}

/// The lock under which Rust's lines for a panic and the reports of
/// the command ([`report`]) are written: the lines of two panics do
/// not mix, and neither a line of another panic nor a report comes
/// after those of the panic that ends the process. (A thread may take
/// it again: a write of a report can panic.)
static PANIC_LINES: ReentrantMutex<()> = ReentrantMutex::new(());

/// How long the process waits for Rust's lines of the panic that ends
/// it. They go to stderr, which can be held up without end (a pipe
/// that is full and that nobody reads), and with a backtrace they
/// take a while. When it runs out the last words are said without the
/// rest of them, by another thread ([`InternalError::end`]). A stderr
/// that is a file is not held up for ever, only slow at times: it is
/// waited for without a bound ([`stderr_is_a_file`]).
const RUSTS_LINES: Duration = Duration::from_secs(10);

/// Whether the process's stderr is a file. A write to a file can be
/// slow (a disk that is busy, a backtrace that takes a while to make)
/// but always ends, unlike a write to a pipe or a terminal that nobody
/// reads: the process waits for Rust's lines and the internal-error
/// line on it without a bound, and they are not lost to a slow
/// moment. (They were: the bounds ran out on a busy machine, and the
/// process ended with 101 and without the line.)
fn stderr_is_a_file() -> bool {
    #[cfg(unix)]
    let stderr = std::os::fd::AsFd::as_fd(&std::io::stderr()).try_clone_to_owned();
    #[cfg(windows)]
    let stderr = std::os::windows::io::AsHandle::as_handle(&std::io::stderr()).try_clone_to_owned();
    #[cfg(any(unix, windows))]
    return stderr
        .map(std::fs::File::from)
        .and_then(|file| file.metadata())
        .is_ok_and(|metadata| metadata.is_file());
    #[cfg(not(any(unix, windows)))]
    false
}

/// The panic hook of silt's own process ([`exit_on_panic`]); `rusts`
/// is the hook that was there before, which writes Rust's lines.
fn at_a_panic(rusts: &(dyn Fn(&PanicHookInfo<'_>) + Sync + Send), panic: &PanicHookInfo<'_>) {
    // (A thread whose locals are gone is ending: not one of silt's.)
    let silts = ITS_PANICS_ARE_SILTS.try_with(Cell::get).unwrap_or(false)
        && CATCHES.try_with(Cell::get).unwrap_or(0) == 0;
    if !silts {
        let _lines = PANIC_LINES.lock();
        if ENDING.load(Ordering::SeqCst) != WITH_INTERNAL_ERROR {
            rusts(panic);
        }
        return;
    }
    // The state first, before anything is waited for: from here on no
    // other thread ends the process.
    let first = ENDING.compare_exchange(
        RUNNING,
        WITH_INTERNAL_ERROR,
        Ordering::SeqCst,
        Ordering::SeqCst,
    );
    if first.is_err() {
        loop {
            thread::park();
        }
    }
    no_death_by_a_closed_stdout();
    let text = panic.payload_as_str().unwrap_or(crate::vm::NO_PANIC_TEXT);
    // (If no thread can be started, nothing bounds the wait.)
    if !stderr_is_a_file() {
        let _ = thread::Builder::new().name("silt-exit".into()).spawn({
            let text = text.to_string();
            move || {
                thread::sleep(RUSTS_LINES);
                InternalError(()).end(&text)
            }
        });
    }
    let lines = PANIC_LINES.lock();
    rusts(panic);
    drop(lines);
    InternalError(()).end(text)
}

/// The process is ending with the internal error: from here on a
/// write to a stdout that its reader has closed is an error of the
/// write, and no signal that kills the process. (The `silt` command
/// sets SIGPIPE to its default, so that a program whose reader has
/// gone dies quietly; this process is to end with the internal-error
/// line and status 101, and its last words flush stdout.)
///
/// The disposition is set under the lock of the command's reports, which
/// a write to stderr holds while it ignores the signal for itself
/// (`vm::io::without_sigpipe`): that write puts back what it found,
/// and must not put back the default over this. The lock is waited for
/// no longer than the last words: a write held up by a full pipe keeps
/// it.
fn no_death_by_a_closed_stdout() {
    let _lines = PANIC_LINES.try_lock_for(LAST_WORDS);
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

/// The calling thread has the state for the internal error: it ends
/// the process ([`InternalError::end`]).
struct InternalError(());

/// How the process ends, from the moment a thread of silt sets out to
/// end it: with a status of the program's or the command's
/// ([`exit_with_status`]), or with the internal error
/// ([`exit_with_internal_error`]). Whoever changes it from `RUNNING`
/// ends the process; every other thread that comes to end it waits
/// for that. So the internal-error line and the status 101 go
/// together: a process never has one without the other.
static ENDING: AtomicU8 = AtomicU8::new(RUNNING);
const RUNNING: u8 = 0;
const WITH_STATUS: u8 = 1;
const WITH_INTERNAL_ERROR: u8 = 2;

/// The calling thread sets out to end the process as `how`. If
/// another thread has set out before it, this one waits for the
/// process to end and never returns.
fn end_as(how: u8) {
    let first = ENDING.compare_exchange(RUNNING, how, Ordering::SeqCst, Ordering::SeqCst);
    if first.is_err() {
        loop {
            thread::park();
        }
    }
}

/// End the process with `status`: how the `silt` command ends once a
/// program may have started threads (after a run, after the tests, on
/// a closed stdout). If a thread of a runtime has panicked and is
/// ending the process with the internal error, the process ends with
/// that, not with `status`.
///
/// A panic of silt's own code that comes after this was called writes
/// nothing, and the process ends with `status` ([`exit_on_panic`]).
pub(crate) fn exit_with_status(status: i32) -> ! {
    end_as(WITH_STATUS);
    std::process::exit(status)
}

/// End the process by the stop signal that came (`interrupt`: SIGINT,
/// else SIGTERM) as the system ends a process that does not listen for
/// it, once the command has said what it stopped: the parent sees it die
/// of the signal, so a shell's loop or script that ran it stops too
/// (`src/watch.rs` ends the same way). On Windows, with the status the
/// system ends a process with on a Ctrl-C.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn exit_by_signal(interrupt: bool) -> ! {
    end_as(WITH_STATUS);
    #[cfg(unix)]
    {
        let signal = if interrupt {
            libc::SIGINT
        } else {
            libc::SIGTERM
        };
        // SAFETY: signal(2), the signal set calls, pthread_sigmask(3) and
        // raise(3) are given a valid signal number and a set of their own.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, signal);
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
            libc::raise(signal);
        }
        // (Only if the signal did not end the process: the status a shell
        // gives a process that it did.)
        std::process::exit(128 + signal)
    }
    #[cfg(windows)]
    {
        let _ = interrupt;
        // STATUS_CONTROL_C_EXIT.
        std::process::exit(0xC000_013A_u32 as i32)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = interrupt;
        std::process::exit(1)
    }
}

/// Which of two ends of a program run by the `silt` command came first:
/// its failure (a runtime error of `main`, a `main` that returned `Err`,
/// failures that nothing read), which is reported and
/// ends the process with 1, or a `process.exit`, which reports nothing
/// and ends it with its code. The one that comes first is the end: a
/// report never stands beside the code of an exit, and an exit that
/// comes after the failure is ignored.
static PROGRAM_END: AtomicU8 = AtomicU8::new(OPEN);
const OPEN: u8 = 0;
const FAILED: u8 = 1;
const EXITED: u8 = 2;

/// The program run by the `silt` command has failed, and the command
/// is about to report it and end the process with 1: called before
/// anything of the report is made. From here on a `process.exit` of the
/// program is ignored: the thread that calls it waits for the end. If
/// the program has called `process.exit` first, the calling thread
/// waits for that to end the process, and never returns.
pub(crate) fn claim_program_failure() {
    let first = PROGRAM_END.compare_exchange(OPEN, FAILED, Ordering::SeqCst, Ordering::SeqCst);
    if first == Err(EXITED) {
        loop {
            thread::park();
        }
    }
}

/// End the process with `code`, from whichever thread of a program
/// calls `process.exit(code)` under `silt run`
/// ([`crate::vm::Exit::EndsProcess`]): no task is waited for, and
/// nothing is reported. If the program has failed first
/// ([`claim_program_failure`]), or another exit came first, the
/// calling thread waits for that end instead.
///
/// What the program printed and stdout still holds is written out
/// first, all of it, waiting for the reader as a normal end does: what
/// the output's writers hold (`vm::io`'s lanes), as long as their
/// reader takes some of it within [`LAST_WORDS`], then stdout's buffer.
/// stdout's lock is taken for that and kept until the process is gone,
/// so nothing is printed after the exit. Only the wait for the lock is
/// bounded: another task's write that holds it, held up by a full
/// pipe, is waited for no longer than the last words of an internal
/// error ([`LAST_WORDS`]), and nothing is flushed then. (stderr holds
/// nothing: it is not buffered.)
pub(crate) fn exit_from_the_program(code: u8) -> ! {
    use std::io::Write;
    let first = PROGRAM_END.compare_exchange(OPEN, EXITED, Ordering::SeqCst, Ordering::SeqCst);
    if first.is_err() {
        loop {
            thread::park();
        }
    }
    end_as(WITH_STATUS);
    // What the program printed and the writers still hold goes first,
    // as long as their readers take it.
    crate::vm::drain_process_output(LAST_WORDS);
    // A print to stdout that failed after it had returned is the
    // program's failure, as it would have been at the print: reported,
    // and the status is 1.
    let code = match crate::vm::unraised_process_stdout_failure() {
        Some(why) => {
            let _ = crate::vm::write_stderr(&format!(
                "error[runtime]: cannot write to stdout: {why}
"
            ));
            1
        }
        None => code,
    };
    let (locked, has_lock) = std::sync::mpsc::channel();
    let (done, flushed) = std::sync::mpsc::channel();
    let flushes = move || {
        let mut stdout = std::io::stdout().lock();
        let _ = locked.send(());
        let _ = stdout.flush();
        let _ = done.send(());
        loop {
            thread::park();
        }
    };
    // (No thread: std's clean-up at the exit flushes stdout if its
    // lock is free.)
    if thread::Builder::new()
        .name("silt-exit".into())
        .spawn(flushes)
        .is_ok()
        && has_lock.recv_timeout(LAST_WORDS).is_ok()
    {
        let _ = flushed.recv();
    }
    std::process::exit(i32::from(code))
}

/// Run `write`, a write to the process's stderr for the program, under
/// the lock of the command's reports ([`report`]): no report is
/// written while it runs. (The lock is reentrant: a report may make
/// such a write.)
#[cfg(unix)]
pub(crate) fn with_report_lock<R>(write: impl FnOnce() -> R) -> R {
    let _lines = PANIC_LINES.lock();
    write()
}

/// [`report`] of `text` on the process's stderr, a write that is
/// dropped where stderr's reader has gone, as the program's writes to
/// stderr are: the report of a failed program under `silt run`, which
/// a closed stderr must not turn into the death of a closed pipe
/// (status 141).
///
/// What stdout holds of a line that has no end yet (`print("partial ")`
/// before the failure) was printed first: it is written out before the
/// report, as a program's own write to stderr writes it first, where the
/// two go to one place (`2>&1`). That is waited for no longer than
/// [`LAST_WORDS`], so that a stdout nobody reads cannot hold the report
/// up (tests/cli/stuck_stdout_tests.rs): the line then comes at the
/// exit, after the report, as before. Where that line is out and stdout
/// and stderr are one place, the report starts on a line of its own
/// where the last text the program wrote, to either, left a partial line
/// (`print("out ")` and then `io.eprintln("err")` leave a whole one);
/// where stdout goes elsewhere, where the last text it wrote to stderr
/// did. Nothing is added to a whole line, nor to stdout.
pub(crate) fn report_on_stderr(text: &str) {
    report_on_stderr_within(text, LAST_WORDS);
}

/// [`report_on_stderr`], waiting for stdout no longer than `wait`: what
/// is left of [`LAST_WORDS`] to a caller that has waited for the
/// output already.
pub(crate) fn report_on_stderr_within(text: &str, wait: Duration) {
    let mut own_line = false;
    if !text.is_empty() {
        use std::io::Write;
        let (done, flushed) = std::sync::mpsc::channel();
        let flushes = move || {
            let _ = std::io::stdout().lock().flush();
            let _ = done.send(());
        };
        let flushed = thread::Builder::new()
            .name("silt-report-flush".into())
            .spawn(flushes)
            .is_ok()
            && flushed.recv_timeout(wait).is_ok();
        own_line = match crate::vm::stdout_and_stderr_are_one() {
            true => flushed && !crate::vm::output_ends_a_line(),
            false => !crate::vm::stderr_ends_a_line(),
        };
    }
    report(|| {
        let _ = match own_line {
            true => crate::vm::write_stderr(&format!("\n{text}")),
            false => crate::vm::write_stderr(text),
        };
    });
}

/// Write a report of the `silt` command's own with `write`, while a
/// program's threads may exist: a program's runtime error, the
/// failures that nothing read, a test's result, the errors of
/// a REPL entry. If the process is ending with the internal error
/// nothing is written, and the calling thread waits for the end and
/// never returns: what a thread of a broken runtime was told is not
/// the program's error, and nothing of the command's follows the
/// internal-error line.
///
/// The look and the write are one step, under the lock of the panics'
/// lines. A panic of silt's own code that comes while a report is
/// being written takes the state at once and its lines wait for the
/// report: the report stands whole before them. (They were two steps,
/// and a panic between them put the report after the line.)
///
/// `write` only writes. The text is made before the call: making it
/// can run code of the program (a `Display` of its own), and a report
/// that is held up holds up the lines of a panic, for as long as the
/// process waits for them.
pub(crate) fn report(write: impl FnOnce()) {
    let lines = PANIC_LINES.lock();
    if ENDING.load(Ordering::SeqCst) == WITH_INTERNAL_ERROR {
        // (Without the lock: the panic that ends the process writes
        // its lines under it.)
        drop(lines);
        loop {
            thread::park();
        }
    }
    write();
}

/// End the process after a panic of silt's own code, which `payload`
/// was raised with: one line on stderr says that this is a bug in
/// silt (Rust has written the panic's thread, place and message when
/// it happened), what the program had printed is flushed, and the
/// status is 101, as Rust's own for a panic.
///
/// For the `silt` command, which calls it for a panic that reached the
/// top of its own thread. After [`exit_on_panic`] that is a panic
/// which did not end the process where it was raised: one raised on a
/// thread that is not silt's and passed on to the command's (the
/// formatter's), or one that was to unwind (`unwinding`). If the
/// process is already ending nothing is written, and it ends as it
/// was going to.
pub(crate) fn exit_with_internal_error(payload: &Box<dyn Any + Send>) -> ! {
    end_as(WITH_INTERNAL_ERROR);
    no_death_by_a_closed_stdout();
    // A panic that is writing Rust's lines ends them first, if it does
    // so in time: nothing follows the internal-error line.
    match stderr_is_a_file() {
        true => drop(PANIC_LINES.lock()),
        false => drop(PANIC_LINES.try_lock_for(LAST_WORDS)),
    }
    InternalError(()).end(crate::vm::panic_message(payload))
}

/// How long the thread that ends the process waits for the
/// internal-error line and the flush of stdout: both can be held up
/// without end by the program (a thread of it blocked in a write to a
/// pipe that nobody reads holds stdout's lock). When it runs out, what
/// is lost is the last text the program printed without a line end,
/// or, where stderr is what is blocked, the line itself. (A stderr that
/// is a file is waited for without a bound: [`stderr_is_a_file`].)
pub(crate) const LAST_WORDS: Duration = Duration::from_secs(1);

/// Set by the thread that says the last words: there is one
/// ([`InternalError::end`]).
static LAST_WORDS_BEGUN: AtomicBool = AtomicBool::new(false);

impl InternalError {
    /// The last words and the exit: see [`exit_with_internal_error`].
    /// One thread says them; another that comes here (the one that
    /// waited for Rust's lines in the place of the panicking thread,
    /// or that thread after all) waits for the end.
    fn end(self, text: &str) -> ! {
        use std::io::Write;
        if LAST_WORDS_BEGUN.swap(true, Ordering::SeqCst) {
            loop {
                thread::park();
            }
        }
        let line = format!(
            "silt: internal error: {text}. This is a bug in silt, not in your program: please \
             report it.\n"
        );
        // The thread that ends the process waits for nothing of the
        // program's without a bound: the line and the flush are each
        // another thread's, since stderr and stdout can each be held
        // up without end. (`exit` runs no destructor, so nobody else
        // flushes.)
        let (done, waits) = std::sync::mpsc::channel();
        let (line_said, line_waits) = std::sync::mpsc::channel::<()>();
        let says = {
            let (line, done) = (line.clone(), done.clone());
            move || {
                let _ = std::io::stderr().write_all(line.as_bytes());
                drop(line_said);
                let _ = done.send(());
            }
        };
        // The flush keeps stdout's lock until the process is gone:
        // std's clean-up at the exit flushes stdout itself if it gets
        // the lock, and that flush would wait for a stdout that is
        // held up. The program's text comes after the line, if the
        // line is written within half the time.
        let flushes = move || {
            let _ = line_waits.recv_timeout(LAST_WORDS / 2);
            // What the output's writers still hold first (they take
            // stdout's lock to write it).
            crate::vm::drain_process_output(LAST_WORDS / 4);
            let mut stdout = std::io::stdout().lock();
            let _ = stdout.flush();
            let _ = done.send(());
            loop {
                thread::park();
            }
        };
        let exit_thread = || thread::Builder::new().name("silt-exit".into());
        let mut awaited = 0;
        if stderr_is_a_file() {
            // Waited for without a bound: the line from here.
            says();
            awaited += 1;
        } else {
            match exit_thread().spawn(says) {
                Ok(_) => awaited += 1,
                // No thread: the line from here.
                Err(_) => {
                    let _ = std::io::stderr().write_all(line.as_bytes());
                }
            }
        }
        // (No thread: nothing is flushed.)
        if exit_thread().spawn(flushes).is_ok() {
            awaited += 1;
        }
        let until = std::time::Instant::now() + LAST_WORDS;
        for _ in 0..awaited {
            let left = until.saturating_duration_since(std::time::Instant::now());
            if waits.recv_timeout(left).is_err() {
                break;
            }
        }
        // The exit itself does not wait for a writer either: std's
        // clean-up of stdout takes its lock only if the lock is free,
        // and the thread that flushes, or a thread of the program that
        // is blocked in a write, holds it.
        std::process::exit(101)
    }
}

/// How a thread of the runtime that the scheduler did not start (a
/// thread of the I/O pool) says that a panic escaped to its top
/// ([`Inner::fail`]). It does not keep the scheduler alive: when the
/// program is gone there is nobody to give the panic to, and it is
/// dropped.
pub(crate) struct Alarm(Weak<Inner>);

impl Alarm {
    pub(crate) fn raise(&self, payload: Box<dyn Any + Send>) {
        if let Some(inner) = self.0.upgrade() {
            inner.fail(payload);
        }
    }
}

impl Inner {
    /// A panic escaped to the top of a thread of the runtime: a
    /// worker, the timer's thread, a thread of the I/O pool. (A panic
    /// inside a builtin, a host function or an I/O operation never
    /// comes here: it is caught at the call and is the call's error.)
    /// The state of the runtime is not to be trusted from here on (a
    /// queue or a wait may be half updated, a task is lost), so the
    /// program ends: no worker takes another task, and the program's
    /// own thread gives the panic on ([`Inner::give_panic_on`]), now
    /// if it waits, else after the slice it is running or at its next
    /// call of the VM.
    ///
    /// The thread that calls this has stopped using the runtime. What
    /// is touched here is the panic's own slot and flag, and the list
    /// of the threads that wait with the two flags of each: a list and
    /// flags, which no panic leaves half written, behind locks that a
    /// panic releases and does not poison.
    ///
    /// No panic comes here in silt's own process: there it has ended
    /// the process where it was raised ([`exit_on_panic`]).
    fn fail(&self, payload: Box<dyn Any + Send>) {
        let first = {
            let mut panic = self.panic.lock();
            // The first panic is the one that is reported; what
            // follows it on a runtime that is broken says nothing new.
            let first = !self.broken.swap(true, Ordering::SeqCst);
            if first {
                panic.text = crate::vm::panic_message(&payload).to_string();
                panic.payload = Some(payload);
            }
            first
        };
        if first {
            self.poke_threads();
        }
    }

    /// See [`Scheduler::give_panic_on`]. The thread that comes first
    /// resumes the panic itself; a call that comes later panics with
    /// its message.
    fn give_panic_on(&self) {
        if !self.broken.load(Ordering::SeqCst) {
            return;
        }
        let mut panic = self.panic.lock();
        let payload = panic.payload.take();
        let text = panic.text.clone();
        drop(panic);
        match payload {
            Some(payload) => resume_unwind(payload),
            None => panic!("a thread of this VM's runtime has panicked: {text}"),
        }
    }

    /// Whether the workers and the timer's thread are to end: the
    /// program is gone, or a thread of the runtime has panicked.
    fn ending(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst) || self.broken.load(Ordering::SeqCst)
    }

    /// Test-only: panic if a test asked for a panic at a place that
    /// `here` says this is.
    #[cfg(any(test, feature = "test-hooks"))]
    fn panic_for_test(&self, here: impl Fn(PanicAt) -> bool) {
        let mut at = self.panic_at.lock();
        if let Some(asked) = at.iter().position(|place| here(*place)) {
            let place = at.remove(asked);
            panic!("a panic made for a test: {place:?}");
        }
    }

    /// The owner tag of a task spawned here and now: that of the task
    /// whose slice the thread runs, or the one set for the program.
    fn current_owner(&self) -> u64 {
        (self.in_slice(|task| task.owner())).unwrap_or_else(|| self.owner.load(Ordering::SeqCst))
    }

    /// What `read` says of the task of this scheduler whose slice the
    /// thread runs, if it runs one ([`Current`]).
    fn in_slice<T>(&self, read: impl FnOnce(&Arc<TaskHandle>) -> T) -> Option<T> {
        let task = |current: &RefCell<Option<Current>>| {
            let current = current.borrow();
            let current = current.as_ref().filter(|it| it.scheduler == self.id)?;
            current.task.as_ref().map(read)
        };
        CURRENT.try_with(task).ok().flatten()
    }

    /// The tasks of `owner`. A thread keeps the group it asked for
    /// last: nearly every call is for the same owner as the one
    /// before. (A group stays for as long as its scheduler.)
    fn group(&self, owner: u64) -> Arc<Group> {
        thread_local! {
            /// The scheduler ([`Inner::id`]) and the group of this
            /// thread's last call.
            static LAST: RefCell<Option<(u64, Arc<Group>)>> = const { RefCell::new(None) };
        }
        LAST.with(|last| {
            let mut last = last.borrow_mut();
            if let Some((scheduler, group)) = &*last
                && *scheduler == self.id
                && group.owner == owner
            {
                return group.clone();
            }
            let group = self.group_of(owner);
            *last = Some((self.id, group.clone()));
            group
        })
    }

    /// [`Inner::group`], looked up.
    fn group_of(&self, owner: u64) -> Arc<Group> {
        let mut groups = self.groups.lock();
        let group = groups.entry(owner).or_insert_with(|| {
            Arc::new(Group {
                owner,
                live: AtomicUsize::new(0),
                external: AtomicUsize::new(0),
                parking: AtomicUsize::new(0),
                waits: Counts::default(),
                stopped: AtomicBool::new(false),
            })
        });
        group.clone()
    }

    /// Put a task on the run queue.
    fn enqueue(&self, task: Task) {
        let mut queue = self.queue.lock();
        if self.shutdown.load(Ordering::SeqCst) {
            // It never runs: dropped with the queue unlocked.
            drop(queue);
            self.end_task(task);
            return;
        }
        queue.tasks.push_back(task);
        self.queued.store(queue.tasks.len(), Ordering::SeqCst);
        if self.has_workers.load(Ordering::SeqCst) {
            // A worker that looks for a task finds this one, without
            // anybody being woken.
            if queue.sleepers > 0 && self.spinning.load(Ordering::SeqCst) == 0 {
                self.work.notify_one();
            }
        } else {
            drop(queue);
            self.poke_threads();
        }
    }

    /// The next task for a worker; `None` when the scheduler has shut
    /// down, or a thread of the runtime has panicked. A worker that
    /// finds no task looks on for a moment before it sleeps: in a
    /// program whose tasks wake each other, the next one comes within
    /// microseconds, and putting a thread to sleep and waking it costs
    /// more than that.
    #[cfg(not(target_arch = "wasm32"))]
    fn next_task(&self) -> Option<Task> {
        /// How many workers look on at a time.
        const LOOKING: usize = 2;
        loop {
            {
                let mut queue = self.queue.lock();
                if self.ending() {
                    return None;
                }
                if let Some(task) = self.pop(&mut queue) {
                    return Some(task);
                }
            }
            if more_than_one_core() {
                let looks = self.spinning.fetch_add(1, Ordering::SeqCst) < LOOKING;
                let mut found = false;
                if looks {
                    let until = std::time::Instant::now() + SPIN;
                    while !found && std::time::Instant::now() < until {
                        found = self.queued.load(Ordering::SeqCst) > 0 || self.ending();
                        std::hint::spin_loop();
                    }
                }
                self.spinning.fetch_sub(1, Ordering::SeqCst);
                if found {
                    continue;
                }
            }
            // A task queued since the look above is found here: who
            // queued it saw this worker looking and woke nobody.
            let mut queue = self.queue.lock();
            if self.ending() {
                return None;
            }
            if let Some(task) = self.pop(&mut queue) {
                return Some(task);
            }
            // Where there is no timer thread, a worker without work is
            // one of the threads that fire the timer: it sleeps until
            // the next deadline, not until there is a task. (Whoever
            // arms a deadline then tells the workers under the queue's
            // lock, so the look here does not miss it.)
            let deadline = match *self.timer_lock.lock() {
                TimerThread::Unavailable => self.parking.timer().real_wait(),
                TimerThread::Idle | TimerThread::Running => None,
            };
            queue.sleepers += 1;
            match deadline {
                None => self.work.wait(&mut queue),
                Some(wait) => {
                    let _ = self.work.wait_for(&mut queue, wait);
                }
            }
            queue.sleepers -= 1;
            drop(queue);
            if deadline.is_some() && self.parking.timer().fire_due(&self.parking) > 0 {
                self.check_after_the_timer();
            }
        }
    }

    /// Take the first task off the queue. If more are left and nobody
    /// is on the way to them, a sleeping worker is woken.
    fn pop(&self, queue: &mut RunQueue) -> Option<Task> {
        let task = queue.tasks.pop_front()?;
        self.queued.store(queue.tasks.len(), Ordering::SeqCst);
        if !queue.tasks.is_empty()
            && queue.sleepers > 0
            && self.spinning.load(Ordering::SeqCst) == 0
        {
            self.work.notify_one();
        }
        Some(task)
    }

    /// Tell the threads that wait that there may be something for
    /// them to do.
    fn poke_threads(&self) {
        let threads = self.waiting_threads.lock().clone();
        for thread in threads {
            thread.state.lock().poked = true;
            thread.wake.notify_one();
        }
    }

    /// The task is ended by its deadline (`TaskHandle::deadline`): a
    /// wait of it ended by that time, having taken and sent nothing,
    /// or it computed on past it. It unwinds as a cancelled task does:
    /// no further instruction of it runs, and what its frames hold is
    /// given up.
    ///
    /// That comes first, and then the task's end is told: whoever
    /// waits for it (`task.deadline`) finds the function's I/O given
    /// up, a connection it was reading shut down.
    fn expire_task(&self, task: Task) {
        self.expire(task, false);
    }

    /// [`Inner::expire_task`]; `after_slice` as for [`Inner::end`].
    fn expire(&self, task: Task, after_slice: bool) {
        let Task {
            vm, handle, group, ..
        } = task;
        drop(vm);
        // What the function spawned and still runs ends with it, as on
        // a cancel, before whoever waits for the function learns of its
        // end. (The task is in hand here: it spawns nothing meanwhile.)
        self.cancel_below(&handle);
        handle.expire(&self.parking);
        handle.stop(&self.parking);
        drop(handle);
        if after_slice {
            run_deferred();
        }
        self.ended(&group);
    }

    /// Whether the time of the task is over (`TaskHandle::deadline`),
    /// asked at the start of a slice. This is where the task learns
    /// it: the handle is told (`TaskHandle::set_over`) before the
    /// slice's first instruction, and from then on the task takes
    /// nothing new (`Vm::takes_nothing_new` reads the handle's flag,
    /// not the clock). Once the time is over the clock is not asked
    /// again.
    fn over(&self, task: &Task) -> bool {
        let handle = &task.handle;
        if handle.is_over() {
            return true;
        }
        let passed = |deadline| self.parking.timer().now() >= deadline;
        let over = handle.deadline().is_some_and(passed);
        if over {
            handle.set_over();
        }
        over
    }

    /// One slice of a task whose time was over when the slice began,
    /// or that was cancelled by then: its result, and whether the work
    /// the task may still do is used up with it ([`LATE_STEPS`]).
    ///
    /// The task runs a step at a time, so that every such step is
    /// counted, whatever ends the slices the steps run in: a task
    /// that only does waits that are over at once never runs a slice
    /// out. The count is the handle's, and one for a task and the tasks
    /// of the deadlines inside it that have its time
    /// (`TaskHandle::late`): the work past a deadline is bounded in
    /// total, and a task that is past its deadline and cancelled has
    /// the one count, not two. Nothing resets it. (A slice that began
    /// in time, and before a cancel, is not counted, also when the
    /// time passed or the cancel came in it: a task that was given a
    /// value before that has the whole count to return it.)
    fn late_slice(task: &mut Task, slice: usize) -> (SliceResult, bool) {
        let mut ran = 0;
        loop {
            let result = task.vm.execute_slice(1);
            ran += 1;
            let spent = task.handle.count_late(1) >= LATE_STEPS;
            match result {
                // (A slice the task gave away is one that ran out
                // here: it has little left to give way for.)
                SliceResult::Yielded if !spent && ran < slice => {}
                result => return (result, spent),
            }
        }
    }

    /// Cancel the tasks below `handle` in the tree of who spawned whom
    /// that still run (`runtime::family`): a cancel of the task, or its
    /// end by its deadline, reaches them. One that has ended keeps its
    /// result, and a failure of it is still reported.
    fn cancel_below(&self, handle: &TaskHandle) {
        for task in crate::runtime::family::running_below(handle) {
            task.cancel_spawned(&self.parking);
            self.parking.cancel(TaskId(task.id as u64));
        }
    }

    /// A task has ended: it completed, failed, or was cancelled.
    fn end_task(&self, task: Task) {
        self.end(task, false);
    }

    /// [`Inner::end_task`]. `after_slice` where the task's slice has
    /// just run and the runtime holds no lock: the stops of the
    /// streams that it let go of (in its frames, in its result) are
    /// run here, while it still counts. (Another thread may have taken
    /// them first: nothing is decided about the tasks while a stop is
    /// pending, [`TAKEN`]; a stop dismisses a failure in the stream it
    /// stops, and one after the end could not,
    /// [`TaskHandle::keep_failure`].)
    fn end(&self, task: Task, after_slice: bool) {
        self.end_recording(task, after_slice, false);
    }

    /// [`Inner::end`], for a task that failed with a failure that
    /// nothing has read when `unread` holds (`TaskHandle::fail`): it is
    /// recorded for the report once the frames are gone, and before the
    /// task stops counting, so the end of the program finds it. (A stage
    /// holds its output, upgraded from its `Weak`, while its frame closes
    /// it: recorded before that, the failure of a stage whose last reader
    /// had let it go meanwhile was in the record until the stage let go
    /// of the output too, and a report then showed it.)
    fn end_recording(&self, task: Task, after_slice: bool, unread: bool) {
        // Its frames are abandoned before it stops counting.
        let Task {
            vm, handle, group, ..
        } = task;
        drop(vm);
        if unread {
            record_failed_task(self, &handle);
        }
        // Then whoever waits for its end (a stop) is told,
        // while it still counts: a wait for it is never seen as stuck.
        handle.stop(&self.parking);
        drop(handle);
        if after_slice {
            run_deferred();
        }
        self.ended(&group);
    }

    /// A task of `group` is gone: it counts no longer.
    fn ended(&self, group: &Group) {
        self.spawned.fetch_sub(1, Ordering::SeqCst);
        group.live.fetch_sub(1, Ordering::SeqCst);
        #[cfg(test)]
        let _at = GivenAt::event("a task ended");
        self.check(group);
    }

    /// The wait of `sleeper` has ended.
    fn ready(&self, sleeper: Sleeper, resumed: Resumed) {
        match sleeper {
            Sleeper::Task(mut task) => {
                task.group.parking.fetch_sub(1, Ordering::SeqCst);
                match resumed {
                    Resumed::Fired(fired) => {
                        task.vm.woken = Some(fired);
                        self.enqueue(task);
                    }
                    Resumed::Cancelled => self.end_task(task),
                    Resumed::Expired => self.expire_task(task),
                }
            }
            Sleeper::Thread(park) => {
                park.group.parking.fetch_sub(1, Ordering::SeqCst);
                park.state.lock().resumed = Some(resumed);
                park.wake.notify_one();
            }
        }
    }

    /// The calling thread waits until its wait has ended. Where no
    /// worker runs the queue, it does; where no thread fires the
    /// timer, it does.
    fn wait_thread(self: &Arc<Self>, park: &Arc<ThreadPark>) -> Resumed {
        // Most waits of a thread are short: its counterpart is a task
        // that answers within microseconds. Looking for the answer for
        // that long first saves putting the thread to sleep and waking
        // it, which costs more than the wait.
        // Not while tasks wait for a worker: then the processors are
        // busy, and the answer is not next.
        let idle = || self.queued.load(Ordering::SeqCst) <= 1;
        if self.has_workers.load(Ordering::SeqCst) && more_than_one_core() && idle() {
            let until = std::time::Instant::now() + SPIN;
            loop {
                if let Some(resumed) = park.state.lock().resumed.take() {
                    return resumed;
                }
                if std::time::Instant::now() >= until {
                    break;
                }
                std::hint::spin_loop();
            }
        }
        // From here the thread can be told that there is something to
        // do for it.
        self.waiting_threads.lock().push(park.clone());
        let resumed = self.sleep_thread(park);
        self.waiting_threads
            .lock()
            .retain(|other| !Arc::ptr_eq(other, park));
        resumed
    }

    fn sleep_thread(self: &Arc<Self>, park: &ThreadPark) -> Resumed {
        loop {
            // A thread of the runtime has panicked: nothing ends the
            // wait any more, and it is over (`Inner::fail` pokes the
            // threads that wait).
            if self.broken.load(Ordering::SeqCst) {
                return Resumed::Cancelled;
            }
            // Nor once the program has exited: its thread waits for
            // nothing more (`Scheduler::exit` pokes the threads).
            if self.exit.get().is_some() {
                return Resumed::Cancelled;
            }
            // What there is to do for a thread that waits.
            if !self.has_workers.load(Ordering::SeqCst) {
                let task = self.pop(&mut self.queue.lock());
                if let Some(task) = task {
                    self.run_slice(task, false);
                    // What the slice let go of, as a worker runs it after
                    // its slice: a stop that nobody ran would hold every
                    // look at the tasks ([`TAKEN`]), and this thread is
                    // the only one there is.
                    run_deferred();
                    if let Some(resumed) = park.state.lock().resumed.take() {
                        return resumed;
                    }
                    continue;
                }
            }
            let timer = self.parking.timer();
            let next = match *self.timer_lock.lock() {
                TimerThread::Unavailable => timer.real_wait(),
                TimerThread::Idle | TimerThread::Running => None,
            };
            if next.is_some_and(|next| next.is_zero()) {
                if timer.fire_due(&self.parking) > 0 {
                    self.check_after_the_timer();
                }
                // (What a task that its deadline ended let go of.)
                run_deferred();
                if let Some(resumed) = park.state.lock().resumed.take() {
                    return resumed;
                }
                continue;
            }
            // A poke since the look above is not lost: it is noted
            // under the lock that the sleep gives up.
            let mut state = park.state.lock();
            if let Some(resumed) = state.resumed.take() {
                return resumed;
            }
            // A target without threads cannot put this thread to sleep,
            // and has no other that would wake it: nothing happens
            // before the next deadline, and the clock lets the time up
            // to it pass.
            #[cfg(target_arch = "wasm32")]
            if next.is_some() {
                drop(state);
                timer.pass_to_next_deadline();
                if timer.fire_due(&self.parking) > 0 {
                    self.check_after_the_timer();
                }
                run_deferred();
                continue;
            }
            if !state.poked {
                match next {
                    None => park.wake.wait(&mut state),
                    Some(next) => {
                        let _ = park.wake.wait_for(&mut state, next);
                    }
                }
            }
            state.poked = false;
            if let Some(resumed) = state.resumed.take() {
                return resumed;
            }
            drop(state);
            if next.is_some() && timer.fire_due(&self.parking) > 0 {
                self.check_after_the_timer();
            }
            run_deferred();
        }
    }

    /// A deadline was put in the timer: the thread that fires the
    /// timer is started, or told to look again.
    fn timer_armed(self: &Arc<Self>) {
        let mut thread = self.timer_lock.lock();
        if *thread == TimerThread::Idle {
            let inner = self.clone();
            let started = thread::Builder::new()
                .name("silt-timer".into())
                .spawn(move || timer_loop(inner));
            *thread = match started {
                Ok(_) => TimerThread::Running,
                Err(_) => TimerThread::Unavailable,
            };
        }
        match *thread {
            TimerThread::Running => {
                self.timer_wake.notify_one();
            }
            // A thread that waits, or a worker without work, may wait
            // for longer than up to the new deadline.
            _ => {
                drop(thread);
                self.poke_threads();
                drop(self.queue.lock());
                self.work.notify_all();
            }
        }
    }

    /// Run a task for one slice, and do what its end asks for.
    ///
    /// `on_worker` when a worker runs it: a task whose slice ran out
    /// then goes on where it is while no other task waits for a worker
    /// ([`Inner::keeps_on`]). A thread that runs tasks while it waits
    /// gives the task back after its slice, to look at its own wait.
    fn run_slice(self: &Arc<Self>, task: Task, on_worker: bool) {
        /// How often in a row a task whose wait was over at once goes
        /// on without giving way.
        const GO_ON: usize = 16;
        let mut task = task;
        let mut slices = 0;
        loop {
            match self.run_once(task, on_worker) {
                Some(again) => task = again,
                None => return,
            }
            slices += 1;
            if slices >= GO_ON && !(on_worker && self.keeps_on()) {
                break;
            }
        }
        self.enqueue(task);
    }

    /// Whether a task that a worker runs goes on there after a slice,
    /// instead of going through the run queue: while no other task is
    /// queued, it would be the next one taken off it, by this worker or
    /// by another one that is woken for it, on a processor whose caches
    /// do not have it. Asked again after every slice, so a task that is
    /// queued meanwhile waits no longer than a slice.
    ///
    /// The worker makes the checks that it would make looking for its
    /// next task ([`Inner::next_task`]): it stops when the scheduler
    /// shuts down or a thread of the runtime has panicked, and where
    /// there is no timer thread it fires the deadlines that are due,
    /// which may wake tasks that are then queued.
    fn keeps_on(&self) -> bool {
        if self.ending() {
            return false;
        }
        if *self.timer_lock.lock() == TimerThread::Unavailable
            && self.parking.timer().fire_due(&self.parking) > 0
        {
            self.check_after_the_timer();
        }
        self.queued.load(Ordering::SeqCst) == 0
    }

    /// One slice of a task. `Some` when the task can go on at once: the
    /// slice ended in a wait that was over at once, and the task has
    /// its result; or, on a worker (`on_worker`), the slice ran out and
    /// the task keeps the worker ([`Inner::keeps_on`]).
    fn run_once(self: &Arc<Self>, mut task: Task, on_worker: bool) -> Option<Task> {
        // A task that was stopped with its owner's runs no further,
        // nor does one of a program that has exited, nor one that was
        // cancelled before its first slice.
        let cancelled = task.handle.is_cancelled();
        if task.group.stopped.load(Ordering::SeqCst)
            || self.exit.get().is_some()
            || (cancelled && !task.ran)
        {
            self.end(task, true);
            return None;
        }
        #[cfg(any(test, feature = "test-hooks"))]
        self.panic_for_test(|at| at == PanicAt::Task(task.id) && task.ran);
        // The tasks that this slice spawns belong to the owner of this
        // task. See `Vm::set_task_owner`.
        let runs = Current {
            scheduler: self.id,
            task: Some(task.handle.clone()),
        };
        let before = CURRENT.with(|current| current.replace(Some(runs)));
        let slice = task.vm.slice_steps();
        // A task whose time is over runs on for a counted number of
        // steps and is ended, by its deadline, where they are used up:
        // after the step that used them up, or at the entry of the
        // wait that step began, of which no arm is tried then. It is
        // never ended at the start of a slice, nor in a slice that it
        // ends by returning or failing.
        //
        // A task that was cancelled and is not waiting does the same,
        // on the same count, however it came to be here: its wait had
        // ended when the cancel came (it has what it was given to
        // use), its last slice ran out, or the cancel came while it
        // ran. It is ended as a cancelled task; and before the steps
        // are used up at its first wait that cannot end at once, which
        // is refused it below, as it is refused a task whose time is
        // over, or at the first operation that would take something
        // new, which begins a wait that nothing can end
        // (`Vm::takes_nothing_new`).
        // The feeders the slice holds back go on before the task waits
        // or ends; its park and its end hold nothing back (`task_slice`).
        let ((result, spent), _outside) =
            task_slice(&self.parking, || match cancelled || self.over(&task) {
                true => Self::late_slice(&mut task, slice),
                false => (task.vm.execute_slice(slice), false),
            });
        task.ran = true;
        // (What this gives back is dropped out of the borrow.)
        let _ = CURRENT.with(|current| current.replace(before));

        match result {
            SliceResult::Yielded | SliceResult::Blocked(_) if spent => {
                // The cancel has given the handle its result.
                match task.handle.is_cancelled() {
                    true => self.end(task, true),
                    false => self.expire(task, true),
                }
            }
            SliceResult::Yielded if on_worker && self.keeps_on() => return Some(task),
            SliceResult::Yielded => self.enqueue(task),
            SliceResult::Completed(value) => {
                task.handle.complete(Ok(value), &self.parking);
                self.end(task, true);
            }
            SliceResult::Failed(error) => {
                // A failure that nothing reads (the output of a stream
                // stage that nobody reads) is reported when the program
                // ends, so it is recorded as the task ends. `fail`
                // returns false if the task had been cancelled before (its
                // handle keeps the cancellation as its result then), or
                // its output let go of.
                let error = task.vm.enrich_error(error);
                // A task of a `task.join` or a `task.background` fails
                // its call, which raises the failure (or notes it, under
                // the first): it is never one that nothing read.
                let unread = match task.handle.together() {
                    Some((together, role)) => {
                        let _ = task.handle.complete(Err(error.clone()), &self.parking);
                        together.failed(role, error, &self.parking);
                        false
                    }
                    None => task.handle.fail(error, &self.parking),
                };
                self.end_recording(task, true, unread);
            }
            SliceResult::Blocked(wait) => {
                // What the task let go of before it waits is stopped
                // first (a stream it left): its stop comes before
                // whatever the task's peer does in answer to the wait.
                run_deferred();
                // The task's own: its cancel flag and its deadline.
                // Every wait of a task comes through here, whichever
                // frame of it waits.
                let wait = wait
                    .cancel(Some(task.handle.cancel_flag()))
                    .task_deadline(task.handle.deadline());
                let timed = wait.deadline.is_some() || wait.task_deadline.is_some();
                let group = task.group.clone();
                let id = TaskId(task.id as u64);
                // Counted as on its way into the wait until the wait
                // has ended (`ready`), or was over at once.
                group.parking.fetch_add(1, Ordering::SeqCst);
                // A task that is stopped with its owner's begins no
                // wait, nor does one of a program that has exited. One
                // that is cancelled, or whose time is over, does a send
                // that is ready and is refused the wait otherwise: that
                // is the wait's own to say.
                let back = self.parking.park(id, Sleeper::Task(task), wait, || {
                    group.stopped.load(Ordering::SeqCst) || self.exit.get().is_some()
                });
                match back {
                    Some((Sleeper::Task(mut task), Resumed::Fired(fired))) => {
                        group.parking.fetch_sub(1, Ordering::SeqCst);
                        task.vm.woken = Some(fired);
                        return Some(task);
                    }
                    Some((sleeper, resumed)) => self.ready(sleeper, resumed),
                    None => {
                        if timed {
                            self.timer_armed();
                        }
                        #[cfg(test)]
                        let _at = GivenAt::event("a task parked");
                        self.check(&group);
                    }
                }
            }
        }
        None
    }

    /// The tasks of `group` may have come to a stop, each ended or
    /// waiting with nothing of theirs pending. If the program's own
    /// thread waits on them, it is told: a wait of its code fails as a
    /// deadlock; a wait for the program's end is over.
    ///
    /// Called after every event that can complete such a stop: a task
    /// of the group parks or ends, something external of it ends. The
    /// stop stays once it is there, so the last of those events sees
    /// it.
    fn check(&self, group: &Group) {
        // After a panic of the runtime the counts say nothing, and the
        // program's thread has been told.
        if self.broken.load(Ordering::SeqCst) {
            return;
        }
        // A first look without a lock.
        if group.parking.load(Ordering::SeqCst) < group.live.load(Ordering::SeqCst) {
            return;
        }
        let Some(main) = self.main.lock().clone() else {
            return;
        };
        if !main.counts(group.owner) {
            return;
        }
        // Stopped tasks have ended when none is left: whatever is
        // pending for them has nobody to wake.
        let id = match &main.waits {
            MainWaits::Blocked(id) => *id,
            MainWaits::Stopping(park) => {
                if main.group.live.load(Ordering::SeqCst) == 0 {
                    park.state.lock().resumed = Some(Resumed::Cancelled);
                    park.wake.notify_one();
                }
                return;
            }
        };
        if group.external.load(Ordering::SeqCst) > 0 {
            return;
        }
        // A stop that is pending may wake a task: the look comes again
        // when it has run ([`TAKEN`]).
        if stops_pending(self) {
            return;
        }
        // A second look without a lock, at what the registry counts:
        // a stop needs every live task to wait, and no wait that will
        // end. Most waits end here, while other tasks run or sleep, so
        // a wait costs the same however many tasks wait besides. (The
        // counts of a wait are kept before its check is called, so the
        // check of the last event before a stop sees them all.)
        let sum = |of: fn(&Group) -> &AtomicUsize| -> usize {
            main.groups().map(|g| of(g).load(Ordering::SeqCst)).sum()
        };
        if sum(|g| &g.waits.waiting) != sum(|g| &g.live) || sum(|g| &g.waits.ending) > 0 {
            return;
        }
        // The exact look: with the registry held, nothing parks or
        // wakes, and the counts are of the same moment.
        let stopped = self.parking.inspect(|waiting| {
            let own: Vec<&Waiting<'_, Sleeper>> = waiting
                .iter()
                .filter(|waiting| main.counts(owner_of(waiting.sleeper)))
                .collect();
            let count = |of: fn(&Group) -> &AtomicUsize| -> usize {
                main.groups().map(|g| of(g).load(Ordering::SeqCst)).sum()
            };
            // A wait that will end without anybody's doing: one with a
            // deadline, or one on a channel that a timer will close or
            // that a stop signal is sent into. A timer whose channel
            // nobody waits on wakes nobody.
            let will_end = |waiting: &&Waiting<'_, Sleeper>| {
                waiting.deadline.is_some() || waiting.on.iter().any(Source::ends_by_itself)
            };
            let stopped = own.len() == count(|g| &g.live)
                && !own.iter().any(will_end)
                && count(|g| &g.external) == 0;
            stopped.then(|| verdict(&own, id))
        });
        // (No verdict of tasks that have stopped: the program's thread is
        // not among those that wait, its wait is over or not yet begun.)
        if let Some(verdict) = stopped.flatten() {
            #[cfg(test)]
            {
                *self.verdict_given_at.lock() = GivenAt::now();
            }
            *self.deadlock.lock() = Some(verdict);
            self.parking.end(id);
        }
    }

    /// [`Inner::check`] for every owner: after a timer has done
    /// something that woke nobody.
    fn check_all(&self) {
        let groups: Vec<Arc<Group>> = self.groups.lock().values().cloned().collect();
        for group in groups {
            self.check(&group);
        }
    }

    /// [`Inner::check_all`] after the timer has fired: what it woke
    /// may have run to a stop since, before this look (its own end
    /// looks too; whichever comes first gives a verdict).
    fn check_after_the_timer(&self) {
        #[cfg(test)]
        let _at = GivenAt::event("a timer fired");
        self.check_all();
    }
}

/// Test-only: which event the check that runs on this thread follows,
/// while it runs (a task's end, a task's park). The check that gives a
/// deadlock verdict notes it (`Inner::verdict_given_at`), so a test
/// can say that the verdict came with the last event of the program,
/// not later, without measuring a time.
#[cfg(test)]
struct GivenAt(Option<&'static str>);

#[cfg(test)]
thread_local! {
    static GIVEN_AT: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
impl GivenAt {
    /// The checks on this thread follow `event` until the value is
    /// dropped.
    fn event(event: &'static str) -> GivenAt {
        GivenAt(GIVEN_AT.with(|at| at.replace(Some(event))))
    }

    /// The event the checks on this thread follow now.
    fn now() -> Option<&'static str> {
        GIVEN_AT.with(std::cell::Cell::get)
    }
}

#[cfg(test)]
impl Drop for GivenAt {
    fn drop(&mut self) {
        GIVEN_AT.with(|at| at.set(self.0));
    }
}

/// The owner of the code that waits.
fn owner_of(sleeper: &Sleeper) -> u64 {
    match sleeper {
        Sleeper::Task(task) => task.handle.owner(),
        Sleeper::Thread(park) => park.group.owner,
    }
}

/// The deadlock error for the program's thread, whose wait is `main`,
/// from the waits of its owner's tasks. `None` if its own wait is not
/// among them.
fn verdict(own: &[&Waiting<'_, Sleeper>], main: TaskId) -> Option<VmError> {
    let mine = own.iter().find(|waiting| waiting.task == main)?;
    let what = match mine.on {
        [Source::Recv(_)] => "channel receive with no counterparty",
        [Source::Send(_)] => "channel send with no counterparty",
        // The cell of a `task.join` or a `task.background` names its
        // call, and so does the end of a `task.deadline`'s function.
        [Source::Cell(cell)] => cell.call().unwrap_or("a wait for a task"),
        _ => "channel select with no counterparty",
    };
    let what = match mine.on {
        [Source::Cell(_)] => format!("{what} with no progress possible"),
        _ => what.to_string(),
    };
    let mut verdict = VmError::ending(format!("deadlock on main thread: {what}"));
    for (line, at) in waits_of_the_others(own, main) {
        verdict = match at {
            Some(at) => verdict.with_help_at(line, at),
            None => verdict.with_help(line),
        };
    }
    Some(verdict)
}

/// What each parked task besides the program's own waits on, one line
/// each, for the deadlock report. A line about a stream stage names the
/// stage and the call that started it: the place of the call, where the
/// line has `{at}`, is shown by whoever renders the report.
///
/// The tasks of a `task.join` or a `task.background` come first, and
/// last the stages that wait for their output to be read: beside a task
/// that is stuck, the streams that nobody reads yet say little. Tasks with
/// the same line are one line, with their number.
fn waits_of_the_others(own: &[&Waiting<'_, Sleeper>], main: TaskId) -> Vec<(String, Option<Span>)> {
    /// How many lines are listed.
    const LISTED: usize = 8;
    // (A stage that only relays what another task of its call sends is
    // left out: that task's line names the call, and its wait.)
    let relays = |waiting: &Waiting<'_, Sleeper>| match waiting.sleeper {
        Sleeper::Task(task) => task.handle.stage_of().is_some_and(|stage| stage.relays),
        Sleeper::Thread(_) => false,
    };
    let rank = |waiting: &Waiting<'_, Sleeper>| {
        let Sleeper::Task(task) = waiting.sleeper else {
            return 1;
        };
        let Some(stage) = task.handle.stage_of() else {
            return usize::from(task.handle.together().is_none());
        };
        let on_its_reader = |source: &Source| match source {
            Source::Send(channel) => stage.output == channel.id(),
            Source::Demand(..) => true,
            Source::Recv(_) | Source::Cell(_) => false,
        };
        1 + usize::from(waiting.on.iter().all(on_its_reader))
    };
    let mut others: Vec<&&Waiting<'_, Sleeper>> = own
        .iter()
        .filter(|waiting| waiting.task != main && !relays(waiting))
        .collect();
    others.sort_by_key(|waiting| rank(waiting));
    let line = |waiting: &Waiting<'_, Sleeper>| {
        let stage = match waiting.sleeper {
            Sleeper::Task(task) => task.handle.stage_of(),
            Sleeper::Thread(_) => None,
        };
        // What feeds the stream of a builtin waits for its stop too,
        // which comes when the readers let the stream go: no task's
        // doing, not named.
        let feeds = stage.is_none() && waiting.on.iter().any(|s| matches!(s, Source::Demand(..)));
        // A wait for a task's result is one for its stop too, which has
        // no name: the task is named once.
        let named = |s: &Source| matches!(s, Source::Cell(cell) if cell.label().is_some());
        let names_a_task = waiting.on.iter().any(named);
        let unsaid = |s: &Source| matches!(s, Source::Cell(cell) if feeds || names_a_task && cell.label().is_none());
        let mut on: Vec<String> = waiting
            .on
            .iter()
            .filter(|source| !unsaid(source))
            .map(|source| match source {
                // A stream stage receives from its inputs; a channel
                // that its function receives from is named.
                Source::Recv(channel)
                    if stage.is_some_and(|stage| stage.inputs.contains(&channel.id())) =>
                {
                    "for its input".to_string()
                }
                Source::Recv(channel) => format!("to receive from <channel:{}>", channel.id()),
                // A stream stage sends on its output, and waits there
                // for its reader to ask for a value or to make room;
                // a channel that its function sends to is named.
                Source::Send(channel)
                    if stage.is_some_and(|stage| stage.output == channel.id()) =>
                {
                    "for its output to be read".to_string()
                }
                // What feeds the stream of a builtin waits for room
                // as a send does (`postgres.stream`).
                Source::Demand(channel, ..) if stage.is_none() => match channel.upgrade() {
                    Some(channel) => format!("to send to <channel:{}>", channel.id()),
                    None => "for its output to be read".to_string(),
                },
                Source::Demand(..) => "for its output to be read".to_string(),
                Source::Send(channel) => format!("to send to <channel:{}>", channel.id()),
                Source::Cell(cell) => match cell.label() {
                    Some(label) => format!("for {label} to end"),
                    None => "for a task to end".to_string(),
                },
            })
            .collect();
        // (A stage that waits on several inputs waits for its input.)
        on.dedup();
        let on = on.join(", or ");
        if let Some(&StageOf {
            name, source, at, ..
        }) = stage
        {
            // A source is told apart from the stages after it, as
            // the docs of `stream` tell them apart.
            let what = match source {
                true => "source",
                false => "stage",
            };
            return match at {
                Some(at) => (
                    format!("the `{name}` {what} at {{at}} waits {on}"),
                    Some(at),
                ),
                None => (format!("the `{name}` {what} waits {on}"), None),
            };
        }
        // A task of a `task.join` or a `task.background` is named
        // by what it is there, and the place of its function (of a
        // worker, which has none of its own: the call).
        if let Sleeper::Task(task) = waiting.sleeper
            && let Some((_, role)) = task.handle.together()
        {
            let what = role.what();
            return match task.handle.start_site() {
                Some(at) => (format!("{what} at {{at}} waits {on}"), Some(at)),
                None => (format!("{what} waits {on}"), None),
            };
        }
        let task = match waiting.sleeper {
            Sleeper::Task(task) => Some(task.id),
            Sleeper::Thread(park) => park.task,
        };
        let who = match task {
            Some(id) => format!("task <handle:{id}>"),
            None => "a thread of the runtime".to_string(),
        };
        (format!("{who} waits {on}"), None)
    };
    // The lines, in their order, each with how many tasks have it.
    let mut counted: Vec<((String, Option<Span>), usize)> = Vec::new();
    let mut places = std::collections::HashMap::new();
    for waiting in &others {
        let line = line(waiting);
        let next = counted.len();
        match *places.entry(line.clone()).or_insert(next) {
            at if at == next => counted.push((line, 1)),
            at => counted[at].1 += 1,
        }
    }
    let left: usize = counted.iter().skip(LISTED).map(|(_, tasks)| tasks).sum();
    let mut lines: Vec<(String, Option<Span>)> = (counted.into_iter().take(LISTED))
        .map(|((line, at), tasks)| match tasks {
            1 => (line, at),
            _ => (format!("{line} ({tasks} of them)"), at),
        })
        .collect();
    if left > 0 {
        lines.push((format!("{left} more tasks wait"), None));
    }
    lines
}

/// How long a thread looks for the end of its wait before it sleeps.
const SPIN: Duration = Duration::from_micros(50);

fn more_than_one_core() -> bool {
    static MORE: OnceLock<bool> = OnceLock::new();
    *MORE.get_or_init(|| thread::available_parallelism().is_ok_and(|n| n.get() > 1))
}

/// How many steps a task runs before it gives way, unless
/// `SILT_TIME_SLICE` says otherwise.
const STANDARD_SLICE: usize = 2000;

/// How many steps the function of a `task.deadline` may run in all
/// after its time is over, the functions of the deadlines inside it
/// included: one standard slice, whatever the slice of the VM. It is
/// what a function that was given a value in time has to return it.
/// A task that is cancelled while it is not waiting has the same
/// steps, from the first slice that begins after the cancel: what a
/// task that was handed a value has to pass it on.
const LATE_STEPS: usize = STANDARD_SLICE;

/// How many steps a task runs before it gives way (`SILT_TIME_SLICE`).
pub(crate) fn time_slice() -> usize {
    static SLICE: OnceLock<usize> = OnceLock::new();
    *SLICE.get_or_init(|| {
        time_slice_setting()
            .ok()
            .flatten()
            .unwrap_or(STANDARD_SLICE)
    })
}

impl Scheduler {
    /// End the scheduler with the program that used it: report the
    /// failures that nothing read (nothing can read one any more), tell
    /// the workers and the timer thread to end, and drop
    /// the tasks that wait for a worker or for anything else. A task
    /// submitted later is refused.
    ///
    /// The threads are not waited for: each ends when the slice it is
    /// running returns.
    pub(crate) fn shutdown(&self) {
        let inner = &self.inner;
        #[cfg(any(test, feature = "test-hooks"))]
        inner.panic_for_test(|at| at == PanicAt::Shutdown);
        let _ = report_unread_failures(inner);
        inner.shutdown.store(true, Ordering::SeqCst);
        {
            let _timer = inner.timer_lock.lock();
            inner.timer_wake.notify_all();
        }
        // Detach the workers.
        drop(self.workers.lock().take());
        // The tasks are dropped after the queue's lock is released.
        let waiting: Vec<Task> = inner.queue.lock().tasks.drain(..).collect();
        inner.queued.store(0, Ordering::SeqCst);
        inner.work.notify_all();
        for task in waiting {
            inner.end_task(task);
        }
        // The parked tasks never run again either: each comes off
        // every queue and out of the timer, and its frames are
        // abandoned. A thread that waits is told that the program is
        // gone.
        for (_, sleeper) in inner.parking.shutdown() {
            inner.ready(sleeper, Resumed::Cancelled);
        }
    }
}

impl Drop for Scheduler {
    fn drop(&mut self) {
        // Reached with its workers still attached only when no VM was
        // dropped first (`shutdown`).
        let workers = self.workers.lock().take();
        self.shutdown();
        if let Some(workers) = workers {
            // A worker may run a task whose end drops the last
            // reference to the runtime, and with it this scheduler: a
            // thread cannot join itself.
            let me = thread::current().id();
            for w in workers {
                if w.thread().id() == me {
                    std::mem::forget(w);
                } else {
                    let _ = w.join();
                }
            }
        }
    }
}

/// A worker: take a task off the queue, run it for a slice, again.
/// A panic that escapes it, from a slice or from the scheduler's own
/// code, ends the program ([`Inner::fail`]); the worker has stopped
/// using the runtime when it says so, and ends.
#[cfg(not(target_arch = "wasm32"))]
fn worker_loop(inner: Arc<Inner>) {
    a_thread_of_the_runtime();
    let work = AssertUnwindSafe(|| {
        while let Some(task) = inner.next_task() {
            inner.run_slice(task, true);
            run_deferred();
        }
    });
    if let Err(payload) = catch_unwind(work) {
        inner.fail(payload);
    }
}

/// The thread that fires the timer: wait for the next deadline, or for
/// an earlier one to be armed, and end the waits that are due. A panic
/// that escapes it ends the program, as a worker's does.
fn timer_loop(inner: Arc<Inner>) {
    a_thread_of_the_runtime();
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| fire_timers(&inner))) {
        inner.fail(payload);
    }
}

fn fire_timers(inner: &Inner) {
    let timer = inner.parking.timer().clone();
    loop {
        {
            let mut thread = inner.timer_lock.lock();
            if inner.ending() {
                return;
            }
            match timer.real_wait() {
                None => inner.timer_wake.wait(&mut thread),
                Some(wait) if wait.is_zero() => {}
                Some(wait) => {
                    let _ = inner.timer_wake.wait_for(&mut thread, wait);
                }
            }
        }
        if inner.ending() {
            return;
        }
        #[cfg(any(test, feature = "test-hooks"))]
        inner.panic_for_test(|at| at == PanicAt::Timer);
        // A deadline that ended nobody's wait (a channel that closed
        // unheard) may have been the last thing pending.
        if timer.fire_due(&inner.parking) > 0 {
            inner.check_after_the_timer();
        }
        // What a task that its deadline ended let go of (`expire_task`).
        run_deferred();
    }
}

/// Failed tasks kept for the report of failures that nothing read, per
/// owner. Each scheduler has one.
#[derive(Default)]
struct FailedTasks {
    owners: BTreeMap<u64, Failed>,
    /// Test-only: the most handles one owner's record has held.
    #[cfg(test)]
    most_held: usize,
}

/// The failed tasks of one owner.
#[derive(Default)]
struct Failed {
    /// The handles of tasks that ended with an error, in the order of
    /// their failures. Whether a reader has received the error since,
    /// or a cancel has dismissed it, is read from the handle at report
    /// time. Kept: each one that nothing has read and whose handle the
    /// program still holds (through the stage's output), and of the
    /// others the first `MAX_SHOWN_FAILURES`
    /// ([`Failed::count_unreachable`]).
    handles: Vec<Arc<TaskHandle>>,
    /// How many of the kept handles the program held at the last
    /// sweep. The next sweep comes
    /// when there are as many again besides: a program that holds its
    /// failed tasks pays little per failure, and one that lets them go
    /// keeps the record at about `MAX_SHOWN_FAILURES`.
    held: usize,
    /// The failures past those kept that nothing could handle any
    /// more: they are only counted.
    counted: usize,
    /// Where the first of those was started, if that is a place in the
    /// program.
    first_counted: Option<crate::source::Span>,
}

impl Failed {
    /// The first half of a sweep: let go of each handle whose failure
    /// has been read or dismissed. Returns the handles let go: dropped
    /// by the caller after it has released the lock, they no longer
    /// count as holders of the tasks, which the second half reads
    /// ([`Failed::count_unreachable`]).
    fn let_go_handled(&mut self) -> Vec<Arc<TaskHandle>> {
        let (kept, gone) = std::mem::take(&mut self.handles)
            .into_iter()
            .partition(|handle| handle.has_unread_failure());
        self.handles = kept;
        gone
    }

    /// The second half of a sweep. Of the failures that nothing has
    /// read, keep each whose handle the program still holds (it may read
    /// it yet, or let go of the stage, which dismisses it), and the first
    /// `MAX_SHOWN_FAILURES` of those that only the record holds: they
    /// are the errors the report can show. Every other one can never be
    /// read or dismissed any more, so its failure is counted at once.
    /// Returns the handles let go.
    fn count_unreachable(&mut self) -> Vec<Arc<TaskHandle>> {
        let mut gone = Vec::new();
        let mut kept = Vec::with_capacity(self.handles.len());
        let mut only_here = 0;
        self.held = 0;
        for handle in std::mem::take(&mut self.handles) {
            if !handle.has_unread_failure() {
                gone.push(handle);
            } else if Arc::strong_count(&handle) > 1 {
                self.held += 1;
                kept.push(handle);
            } else if only_here < MAX_SHOWN_FAILURES {
                only_here += 1;
                kept.push(handle);
            } else {
                if handle.take_unread_failure().is_some() {
                    self.counted += 1;
                    if self.first_counted.is_none() {
                        self.first_counted = started_at(&handle);
                    }
                }
                gone.push(handle);
            }
        }
        self.handles = kept;
        gone
    }
}

impl FailedTasks {
    /// Keep the handle of a task that ended with an error. Returns the
    /// handles that were let go (the first half of a sweep), which the
    /// caller drops after it has released the lock on the record, and
    /// whether the second half is to follow then
    /// ([`FailedTasks::count_unreachable`]).
    fn record(&mut self, handle: &Arc<TaskHandle>) -> (Vec<Arc<TaskHandle>>, bool) {
        let failed = self.owners.entry(handle.owner()).or_default();
        let mut let_go = Vec::new();
        let sweep = failed.handles.len() >= MAX_SHOWN_FAILURES + 2 * failed.held;
        if sweep {
            let_go = failed.let_go_handled();
        }
        failed.handles.push(handle.clone());
        #[cfg(test)]
        {
            self.most_held = self.most_held.max(failed.handles.len());
        }
        (let_go, sweep)
    }

    /// The second half of the sweep of `owner`'s failures
    /// ([`Failed::count_unreachable`]); the caller drops the handles
    /// let go after it has released the lock.
    fn count_unreachable(&mut self, owner: u64) -> Vec<Arc<TaskHandle>> {
        match self.owners.get_mut(&owner) {
            Some(failed) => failed.count_unreachable(),
            None => Vec::new(),
        }
    }

    /// The code of `owner` has ended: the failures of its tasks that
    /// nothing has read are kept for the report
    /// ([`TaskHandle::keep_failure`]).
    fn keep(&self, owner: u64) {
        if let Some(failed) = self.owners.get(&owner) {
            for handle in &failed.handles {
                handle.keep_failure();
            }
        }
    }

    /// Take the record of `owner` out, and give out each failure it held
    /// that nothing has read and no cancel has dismissed, once: up to
    /// `MAX_SHOWN_FAILURES` with their errors, in the order of the
    /// failures; of the rest, how many there are. The handles are dropped
    /// by the caller, after it has released the lock on the record.
    fn take(&mut self, owner: u64) -> Given {
        let failed = self.owners.remove(&owner).unwrap_or_default();
        let mut given = Given {
            not_shown: (failed.counted > 0).then_some(NotShown {
                count: failed.counted,
                first_at: failed.first_counted,
            }),
            ..Given::default()
        };
        for handle in failed.handles {
            match handle.take_unread_failure() {
                Some(error) if given.shown.len() < MAX_SHOWN_FAILURES => {
                    given.shown.push((handle, error));
                }
                Some(_) => {
                    let first = given.not_shown.get_or_insert_with(|| NotShown {
                        count: 0,
                        first_at: started_at(&handle),
                    });
                    first.count += 1;
                    given.rest.push(handle);
                }
                None => given.rest.push(handle),
            }
        }
        given
    }
}

/// What [`FailedTasks::take`] gives out.
#[derive(Default)]
struct Given {
    /// The failures to show: each task's handle, and its error.
    shown: Vec<(Arc<TaskHandle>, VmError)>,
    /// How many more failures there were, if any.
    not_shown: Option<NotShown>,
    /// The other handles, to be dropped with the rest.
    rest: Vec<Arc<TaskHandle>>,
}

/// Where the task `handle` was started, for the report of failures
/// that are not shown: the call of its stage, else the call that started
/// it, if that is a place in the program.
fn started_at(handle: &TaskHandle) -> Option<crate::source::Span> {
    (handle.stage_of().and_then(|stage| stage.at)).or_else(|| handle.start_site())
}

/// Keep the handle of a task that ended with an error, for the report
/// of failures that nothing read.
fn record_failed_task(inner: &Inner, handle: &Arc<TaskHandle>) {
    // A program that has exited reports no failure: which tasks had
    // failed by then is a race.
    if inner.exit.get().is_some() {
        return;
    }
    let record = &inner.failed_tasks;
    let (handled_since, sweep) = record.lock().record(handle);
    // Dropped after the lock has been released: from then on they hold
    // no task whose failure they took.
    drop(handled_since);
    if sweep {
        let unreachable = record.lock().count_unreachable(handle.owner());
        drop(unreachable);
    }
}

/// Report on stderr every recorded task of this scheduler that failed,
/// whose error nothing has read and that no cancel has dismissed.
/// A failure is reported once: the record is emptied and each handle
/// gives its error out once. Returns the number of failures that this
/// call reported, those that were counted but not shown included.
///
/// The report has no file name and no source line: the scheduler knows
/// neither, so it renders through a source map with no files. A front end
/// that knows the program's files collects the failures instead
/// (`Scheduler::collect_unread_failures`), takes them and renders them
/// itself; this reports nothing then.
fn report_unread_failures(inner: &Inner) -> usize {
    // (Nothing after the internal-error line: the failures of a
    // process that is ending with it stay unreported.)
    if ENDING.load(Ordering::SeqCst) == WITH_INTERNAL_ERROR
        || inner.collecting.load(Ordering::SeqCst)
    {
        return 0;
    }
    let given = inner.failed_tasks.lock().take(inner.current_owner());
    // (Nor after a `process.exit` that ended the run: what had failed
    // before it is dropped.)
    if inner.exit.get().is_some() {
        return 0;
    }
    // The scheduler knows no files: the diagnostics show no place.
    let no_files = crate::source::SourceMap::new();
    let mut reported = 0;
    let mut report = String::new();
    for (handle, error) in given.shown {
        reported += 1;
        let failure = UnreadFailure::of(&handle, error);
        let d = failure.report_error().to_diagnostic();
        report.push_str(&crate::diagnostic::render_human(&no_files, &d));
        report.push('\n');
    }
    if let Some(NotShown {
        count: not_shown, ..
    }) = given.not_shown
    {
        reported += not_shown;
        let d = crate::diagnostic::Diagnostic::error(
            crate::diagnostic::Code::UnreadFailure,
            crate::source::Span::BUILTIN,
            UnreadFailures::not_shown_message(not_shown),
        );
        report.push_str(&crate::diagnostic::render_human(&no_files, &d));
        report.push('\n');
    }
    if !report.is_empty() {
        inner.io.err(&report);
    }
    reported
}

/// What is to be done where the runtime holds no lock of its own: the
/// stops of stream stages whose output every reader has let go of
/// (`Channel`'s `Drop`). A channel is dropped wherever its last holder
/// lets it go, maybe under the lock of another channel or of the
/// registry of waits, which the stop (a cancel of the stage's task)
/// takes. They are run after each slice a worker runs, after each slice
/// of a thread that runs silt code and before it waits or sleeps, and
/// before a task is spawned ([`run_deferred`]).
static DEFERRED: std::sync::Mutex<Vec<Box<dyn FnOnce() + Send>>> =
    std::sync::Mutex::new(Vec::new());

/// Whether [`DEFERRED`] has anything: the look without its lock.
static DEFERRED_ANY: AtomicBool = AtomicBool::new(false);

/// Do `stop` where the runtime holds no lock ([`DEFERRED`]).
pub(crate) fn defer(stop: impl FnOnce() + Send + 'static) {
    #[cfg(any(test, feature = "test-hooks"))]
    let Some(stop) = stop_race(Box::new(stop)) else {
        return;
    };
    let mut deferred = DEFERRED.lock().unwrap_or_else(|e| e.into_inner());
    deferred.push(Box::new(stop));
    DEFERRED_ANY.store(true, Ordering::SeqCst);
}

/// How many batches of stops threads have taken from [`DEFERRED`] and
/// not run to their end yet ([`Taken`]), and the schedulers whose look
/// at their tasks found stops pending ([`stops_pending`]). A stop is in
/// the queue or counted here from the moment it is deferred until it has
/// run: it is taken and counted under the queue's lock.
///
/// The rule this keeps: nothing is decided about the tasks of a program
/// (that it is deadlocked, that it has ended) while a stop is pending.
/// A stop may wake a task, and whoever deferred or took it may count for
/// nothing by then: a task that let go of a stream as it parked (its wait
/// held the stream's output last), a worker that took the stop after its
/// slice, whose task has parked or ended, the timer's thread. The look
/// that found stops pending comes again when the last batch has run.
static TAKEN: std::sync::Mutex<Pending> = std::sync::Mutex::new(Pending {
    batches: 0,
    looks: Vec::new(),
});

/// What [`TAKEN`] holds.
struct Pending {
    batches: usize,
    looks: Vec<Weak<Inner>>,
}

/// A batch of stops taken from [`DEFERRED`]: counted in [`TAKEN`] until
/// it is dropped, after its stops have run (or with them, if one
/// panicked). The last one to end looks again for the schedulers that
/// found stops pending.
struct Taken(Vec<Box<dyn FnOnce() + Send>>);

impl Taken {
    /// Take what the queue has, counted; `None` when it has nothing.
    fn take() -> Option<Taken> {
        let mut deferred = DEFERRED.lock().unwrap_or_else(|e| e.into_inner());
        if deferred.is_empty() {
            DEFERRED_ANY.store(false, Ordering::SeqCst);
            return None;
        }
        // Counted first, and only then no longer in the queue: a look
        // between the two ([`stops_pending`], which takes neither lock of
        // the queue) sees the batch one way or the other. (Cleared first,
        // a look in between saw no stop pending: a false deadlock.)
        TAKEN.lock().unwrap_or_else(|e| e.into_inner()).batches += 1;
        #[cfg(any(test, feature = "test-hooks"))]
        take_gap_for_test();
        DEFERRED_ANY.store(false, Ordering::SeqCst);
        Some(Taken(std::mem::take(&mut *deferred)))
    }

    fn run(mut self) {
        for stop in std::mem::take(&mut self.0) {
            stop();
        }
    }
}

impl Drop for Taken {
    fn drop(&mut self) {
        let looks = {
            let mut taken = TAKEN.lock().unwrap_or_else(|e| e.into_inner());
            taken.batches -= 1;
            // (Stops deferred meanwhile are taken by whoever deferred
            // them, and the end of that batch looks again.)
            match taken.batches == 0 && !DEFERRED_ANY.load(Ordering::SeqCst) {
                true => std::mem::take(&mut taken.looks),
                false => Vec::new(),
            }
        };
        for inner in looks.iter().filter_map(Weak::upgrade) {
            #[cfg(test)]
            let _at = GivenAt::event("the stops pending ran");
            inner.check_all();
        }
    }
}

/// Run what was deferred ([`defer`]), and what that defers in turn. The
/// caller holds no lock of the runtime.
pub(crate) fn run_deferred() {
    while DEFERRED_ANY.load(Ordering::SeqCst) {
        if let Some(taken) = Taken::take() {
            taken.run();
        }
    }
}

/// Whether a stop is deferred, or taken and not yet run; if so, `inner`
/// looks at its tasks again when the last of them has run ([`TAKEN`]).
fn stops_pending(inner: &Inner) -> bool {
    let mut taken = TAKEN.lock().unwrap_or_else(|e| e.into_inner());
    let pending = taken.batches > 0 || DEFERRED_ANY.load(Ordering::SeqCst);
    if pending {
        if !taken.looks.iter().any(|look| look.ptr_eq(&inner.me)) {
            taken.looks.push(inner.me.clone());
        }
        #[cfg(any(test, feature = "test-hooks"))]
        if taken.batches > 0 {
            stop_race_waited();
        }
    }
    pending
}

/// Test-only: a stop race was forced ([`force_the_stop_race`]), and has not
/// been run yet.
#[cfg(any(test, feature = "test-hooks"))]
static STOP_RACE: AtomicBool = AtomicBool::new(false);

/// Test-only: whether a look has found taken stops pending since the
/// race was forced.
#[cfg(any(test, feature = "test-hooks"))]
static STOP_RACE_WAITED: (std::sync::Mutex<bool>, std::sync::Condvar) =
    (std::sync::Mutex::new(false), std::sync::Condvar::new());

/// Test-only (`SILT_TEST_STOP_RACE` in a build with `test-hooks`): the
/// first stop that is deferred (the test's program defers it as a task
/// lets go of a stream) is taken, as it is deferred, by a thread of the
/// hook's own, which counts
/// for nothing, as a worker after its slice does, and which runs it only
/// once a look at the tasks has found it pending ([`stops_pending`]). (It
/// is never in the queue, so no other thread can take it first.)
/// That is the order in which such a worker took a stop an ending task
/// had just deferred: the task stopped counting with its stop not yet
/// run, and the program was judged deadlocked.
/// Forced so, it needs no time; the hook says on stderr when the stops
/// have run.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub(crate) fn force_the_stop_race() {
    STOP_RACE.store(true, Ordering::SeqCst);
}

/// Test-only: `stop` is deferred; the hook's thread takes it if a race
/// is forced where this is ([`force_the_stop_race`]), else it is given
/// back to be queued.
#[cfg(any(test, feature = "test-hooks"))]
fn stop_race(stop: Box<dyn FnOnce() + Send>) -> Option<Box<dyn FnOnce() + Send>> {
    // (Whatever thread defers it: a stream's output is let go of last by
    // whoever drops it last, the task or main, or a stage's park that held
    // it for a moment.)
    if !STOP_RACE.swap(false, Ordering::SeqCst) {
        return Some(stop);
    }
    // (Counted as taken from this moment: never in the queue.)
    TAKEN.lock().unwrap_or_else(|e| e.into_inner()).batches += 1;
    let taken = Taken(vec![stop]);
    std::thread::spawn(move || {
        let (waited, woken) = &STOP_RACE_WAITED;
        let mut waited = waited.lock().unwrap_or_else(|e| e.into_inner());
        while !*waited {
            waited = woken.wait(waited).unwrap_or_else(|e| e.into_inner());
        }
        drop(waited);
        // (Counted until the line is out: whoever waits sees it.)
        let mut taken = taken;
        for stop in std::mem::take(&mut taken.0) {
            stop();
        }
        // (And what they deferred in turn, as `run_deferred` does.)
        run_deferred();
        eprintln!("silt test hook: a thread that counts for nothing ran the stops");
        drop(taken);
    });
    None
}

/// Test-only: a take that is to wait between its two steps (counted,
/// not yet out of the queue) tells the first and waits for the second.
#[cfg(any(test, feature = "test-hooks"))]
static TAKE_GAP: std::sync::Mutex<
    Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
> = std::sync::Mutex::new(None);

/// Test-only: the next take of stops waits between its two steps, there
/// says so on the first channel given back, and goes on when the
/// second is sent on.
#[cfg(test)]
fn pause_the_next_take() -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (in_gap, told) = std::sync::mpsc::channel();
    let (go, gone) = std::sync::mpsc::channel();
    *TAKE_GAP.lock().unwrap_or_else(|e| e.into_inner()) = Some((in_gap, gone));
    (told, go)
}

/// Test-only: where a take waits between its two steps
/// ([`pause_the_next_take`]).
#[cfg(any(test, feature = "test-hooks"))]
fn take_gap_for_test() {
    let pause = TAKE_GAP.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some((in_gap, go)) = pause {
        let _ = in_gap.send(());
        let _ = go.recv();
    }
}

/// Test-only: a look has found taken stops pending.
#[cfg(any(test, feature = "test-hooks"))]
fn stop_race_waited() {
    let (waited, woken) = &STOP_RACE_WAITED;
    *waited.lock().unwrap_or_else(|e| e.into_inner()) = true;
    woken.notify_all();
}

/// Test-only: [`force_the_end_race`] was called.
#[cfg(any(test, feature = "test-hooks"))]
static END_RACE: AtomicBool = AtomicBool::new(false);

/// Test-only (`SILT_TEST_END_RACE` in a build with `test-hooks`): at the
/// next end of the program, what was deferred is run right after the
/// program's thread has dropped the tasks that still wait (the stops of
/// the streams they held are deferred then), before the failures are
/// taken. A worker that has just ended the last task may do that at
/// that moment, after its slice; it once made such a stop dismiss a
/// failure in a stream that a task held to the end. Forced so, the order
/// needs no time; the hook says on stderr that it ran.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub(crate) fn force_the_end_race() {
    END_RACE.store(true, Ordering::SeqCst);
}

/// The schedulers whose workers a thread has started.
///
/// The thread that spawns the first task of a program is the thread
/// that runs the program. When that thread ends, the program has ended,
/// and the failures that nothing read are reported. Tasks that are
/// still parked keep the scheduler itself alive, so its `Drop` alone
/// would not be reached in a program that leaves a task behind.
///
/// This is a thread-local with a destructor. It runs when the thread
/// returns. Whether it runs when the thread calls
/// `std::process::exit` depends on the platform; a caller that ends
/// the process that way calls `Scheduler::report_unread_failures`
/// first.
struct StartedSchedulers {
    schedulers: RefCell<Vec<Weak<Inner>>>,
}

impl Drop for StartedSchedulers {
    fn drop(&mut self) {
        for scheduler in self.schedulers.get_mut().drain(..) {
            if let Some(inner) = scheduler.upgrade() {
                let _ = report_unread_failures(&inner);
            }
        }
    }
}

thread_local! {
    static STARTED_HERE: StartedSchedulers = const {
        StartedSchedulers {
            schedulers: RefCell::new(Vec::new()),
        }
    };
}

// ── Who started a task, and the failures that nothing read ──────────

/// Whose thread waits in [`Scheduler::block_thread`].
#[derive(Clone, Copy)]
pub(crate) enum Blocks {
    /// A thread of the runtime.
    Thread,
    /// The program's own, which is told of a deadlock.
    Program,
}

/// The first line of the report of a failure of a task of the runtime
/// that is no stage (the handler of an `http.serve` that a test
/// started, which called `process.exit`) and that nothing read.
fn unread_task_failure_headline(message: &str) -> String {
    format!("a task failed and its failure was never read: {message}")
}

/// What the report of a stream stage's failure that nobody read advises.
const UNREAD_STAGE_FAILURE_HELP: &str =
    "read its output, where the failure is raised, or drop the stage if you don't need it";

/// The first line of the report of a stream stage's failure that
/// nobody read.
fn unread_stage_failure_headline(stage: &str, message: &str) -> String {
    format!("a `{stage}` stage failed and its output was never read: {message}")
}

/// A task that failed, whose error nothing read and that no cancel
/// dismissed: a stream stage whose output nobody read, or a task of the
/// runtime that is no stage (the handler of an `http.serve` that a test
/// started). Given out by `Scheduler::take_unread_failures`.
#[derive(Debug, Clone)]
pub struct UnreadFailure {
    /// The name of the stream stage the task ran (`stream.map`): its
    /// failure was in its output, which nobody read.
    pub stage: Option<&'static str>,
    /// The place of the call that started the stage, if it failed with
    /// the failure of an earlier stage, which it read from its input.
    pub stage_call: Option<crate::source::Span>,
    /// The error the task ended with, as the task raised it.
    pub error: VmError,
}

impl UnreadFailure {
    /// The failure `error` of the task `handle`.
    fn of(handle: &TaskHandle, error: VmError) -> UnreadFailure {
        UnreadFailure {
            stage: handle.stage(),
            stage_call: handle.stage_call_of_a_failed_input(),
            error,
        }
    }

    /// The error to report: the task's error, with a message that names
    /// the stage and a help line that says what to do. Span and call
    /// stack are the task's; those of a stage that failed with an
    /// earlier stage's failure are its call's: the stage the report
    /// names.
    pub(crate) fn report_error(&self) -> VmError {
        let mut error = self.error.clone();
        if let Some(at) = self.stage_call {
            error.span = Some(at);
            error.call_stack.clear();
        }
        match self.stage {
            Some(stage) => {
                error.message = unread_stage_failure_headline(stage, &self.error.message);
                error.with_help(UNREAD_STAGE_FAILURE_HELP)
            }
            None => {
                error.message = unread_task_failure_headline(&self.error.message);
                error
            }
        }
    }
}

/// The failures that nothing read, as `Scheduler::take_unread_failures`
/// gives them out.
#[derive(Debug, Default)]
pub struct UnreadFailures {
    /// The failures to show, in the order in which the tasks failed:
    /// at most `MAX_SHOWN_FAILURES`.
    pub failures: Vec<UnreadFailure>,
    /// The failed tasks that are not shown, if any.
    pub not_shown: Option<NotShown>,
}

/// The failures beyond the `MAX_SHOWN_FAILURES`
/// that are shown.
#[derive(Debug, Clone)]
pub struct NotShown {
    /// How many failed.
    pub count: usize,
    /// Where the first of them was started (the call of its stage), if
    /// that is a place in the program.
    pub first_at: Option<crate::source::Span>,
}

impl NotShown {
    /// The report of these failures, at the place where the first of
    /// them was started.
    pub(crate) fn diagnostic(&self) -> crate::diagnostic::Diagnostic {
        let at = self.first_at.unwrap_or(crate::source::Span::BUILTIN);
        crate::diagnostic::Diagnostic::error(
            crate::diagnostic::Code::UnreadFailure,
            at,
            UnreadFailures::not_shown_message(self.count),
        )
        .with_help(not_shown_help(self.count))
    }
}

/// What the report of `count` failures that are not shown advises.
fn not_shown_help(count: usize) -> String {
    let started = match count {
        1 => "its stage was started here",
        _ => "the stage of the first of them was started here",
    };
    format!("{started}: {UNREAD_STAGE_FAILURE_HELP}")
}

impl UnreadFailures {
    /// The message that reports `count` more failures, which are not
    /// shown. It names no place: which tasks they were is not told.
    pub(crate) fn not_shown_message(count: usize) -> String {
        let failed = match count {
            1 => "failure was",
            _ => "failures were",
        };
        format!(
            "{count} more {failed} never read (at most {MAX_SHOWN_FAILURES} failures are shown)"
        )
    }
}

#[cfg(test)]
mod tests {
    use crate::vm::{Output, Vm, VmError};
    use crate::{HostIo, Value};
    use parking_lot::Mutex;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    /// An output that keeps what was printed and when.
    #[derive(Clone, Default)]
    struct Timed(Arc<Mutex<Vec<(String, Instant)>>>);

    impl Output for Timed {
        fn write(&self, text: &str) -> std::io::Result<()> {
            self.0.lock().push((text.to_string(), Instant::now()));
            Ok(())
        }
    }

    impl Timed {
        /// When `line` was printed.
        fn at(&self, line: &str) -> Instant {
            let printed = self.0.lock();
            let found = printed.iter().find(|(text, _)| text.trim_end() == line);
            found.unwrap_or_else(|| panic!("`{line}` was printed")).1
        }
    }

    fn run(source: &str) -> (Result<Value, VmError>, Timed, Instant) {
        let (program, given) =
            crate::session::testing::compile_given(source).expect("the program compiles");
        let out = Timed::default();
        let mut vm = Vm::new(HostIo::new(out.clone(), out.clone()));
        let result = vm
            .run_program(&program)
            .map(|()| given.last().unwrap_or(Value::Unit));
        (result, out, Instant::now())
    }

    /// [`run`], with the event whose check gave the deadlock verdict
    /// ([`super::GivenAt`]). A verdict is given by the last event of a
    /// deadlocked program itself, not by a later look: that is what a
    /// test asks here, not how soon after it the verdict came (a time
    /// that a busy machine stretches: a CI runner took 109 ms once).
    fn run_given(source: &str) -> (Result<Value, VmError>, Option<&'static str>) {
        let (program, given) =
            crate::session::testing::compile_given(source).expect("the program compiles");
        let out = Timed::default();
        let mut vm = Vm::new(HostIo::new(out.clone(), out));
        let result = vm
            .run_program(&program)
            .map(|()| given.last().unwrap_or(Value::Unit));
        let at = *vm.scheduler().inner.verdict_given_at.lock();
        (result, at)
    }

    /// The verdict was given at `event`, the last event of the program,
    /// or by another look that an event of the program makes, never by
    /// one that nothing made. Each look that can give it is named
    /// (`GivenAt`), so which one did is no matter of time:
    /// - the park of the program's thread: its task sleeps 150 ms first,
    ///   so that the thread has parked by then, but where a busy machine
    ///   held the thread up for longer, its park was the last event;
    /// - the look that the check of the event left for when the stops
    ///   pending then had run: the stops are those of every program of
    ///   the process (`DEFERRED`), and a test beside this one may have
    ///   had one pending at that moment (1 run in 200 of the scheduler's
    ///   tests, four at once);
    /// - the look after the timer fired the task's sleep: the task may run
    ///   to its park or its end on a worker before the timer's thread
    ///   looks, and then that look comes first.
    fn assert_given_by_the_last(at: Option<&'static str>, event: &str) {
        assert!(
            at == Some(event)
                || at == Some("a thread parked")
                || at == Some("the stops pending ran")
                || at == Some("a timer fired"),
            "the verdict was given at {at:?}, not at the last event ({event})"
        );
    }

    fn assert_deadlock(result: Result<Value, VmError>, what: &str) {
        let error = result.expect_err("the program is deadlocked");
        assert_eq!(error.message, format!("deadlock on main thread: {what}"));
    }

    /// The verdict is asked of the tasks of one owner. What another
    /// owner left on the same scheduler (a task asleep for an hour, a
    /// task that waits) neither delays it nor is counted in it.
    ///
    /// A thread that outlives its VM (it finishes an I/O operation
    /// that nobody waits for) and panics then has nobody to give the
    /// panic to. In a process that is not silt's own, as this one,
    /// that is all: the panic is dropped and the process lives.
    #[test]
    fn a_panic_after_the_vm_is_gone_is_dropped_in_an_embedders_process() {
        let scheduler = super::Scheduler::new(HostIo::buffer(&crate::vm::Buffer::new()));
        let alarm = scheduler.alarm();
        drop(scheduler);
        alarm.raise(Box::new("after the end"));
    }

    #[test]
    fn a_deadlock_is_asked_of_the_tasks_of_one_owner() {
        let compile = |source: &str| {
            crate::session::testing::compile_str(source).expect("the program compiles")
        };
        // The function of each stream holds the stream itself, so
        // that it is not stopped when `main` lets go of it: the tasks
        // stay when the program has returned. It holds it past `work`:
        // with `work()` its tail call, the function let go of its own
        // stream there, whose stop then ended it, maybe before its send
        // to `ready` (a false deadlock of `main`, now and then).
        let leaves_tasks = compile(
            r#"
import channel
import stream
import time
fn kept(work: Fn() -> ()) -> () {
  let hand: Channel(Channel(Int)) = channel.new(1)
  let s = stream.from_fn { _ ->
    let mine = channel.receive(hand)
    work()
    let _ = mine
  }
  channel.send(hand, s)
}
fn main() {
  let never: Channel(Int) = channel.new(0)
  kept({ -> time.sleep(time.hours(1)) })
  kept({ -> let _ = channel.receive(never) })
  let ready = channel.new(0)
  kept({ -> channel.send(ready, 1) })
  let _ = channel.receive(ready)
}
"#,
        );
        let deadlocked = compile(
            r#"
import channel
import stream
fn main() {
  let never: Channel(Int) = channel.new(0)
  let s = stream.from_fn { _ -> let _ = channel.receive(never) }
  let _ = channel.receive(never)
  let _ = s
}
"#,
        );
        let out = Timed::default();
        let mut vm = Vm::new(HostIo::new(out.clone(), out.clone()));
        vm.set_task_owner(1);
        let first = vm.run_program(&leaves_tasks);
        vm.set_task_owner(2);
        // Not timed: the verdict comes at all only if the first owner's
        // task asleep for an hour does not hold it up (a hanging test of
        // the lib suite is ended after five minutes as a failure,
        // .config/nextest.toml). It once asserted that the run took
        // under 30 s of the wall clock.
        let second = vm.run_program(&deadlocked);
        assert_eq!(first.map_err(|e| e.message), Ok(()));
        let error = second.expect_err("the second program is deadlocked");
        assert_eq!(
            error.message,
            "deadlock on main thread: channel receive with no counterparty"
        );
        // Its own task is listed, the first owner's two are not.
        assert_eq!(error.help.len(), 1, "{:?}", error.help);
    }

    /// Where the timer thread cannot be started, the threads that
    /// wait and the workers without work fire the timer: sleeps,
    /// timeouts and timeout channels still end, on the program's own
    /// thread and in tasks, also while the program's thread computes
    /// and never waits, and the program ends when its tasks have.
    #[test]
    fn without_a_timer_thread_the_waiting_threads_fire_the_timer() {
        let program = crate::session::testing::compile_str(
            r#"
import channel
import stream
import task
import time

fn busy(woke) {
  match channel.try_receive(woke) {
    channel.Message(_) -> ()
    _ -> busy(woke)
  }
}

fn main() {
  -- main never waits here: the task's sleep ends all the same.
  let woke = channel.new(1)
  let sleeper: Channel(Int) = stream.from_fn { _ ->
    time.sleep(time.ms(5))
    channel.send(woke, ())
  }
  busy(woke)
  println("a task woke while main was busy")
  time.sleep(time.ms(5))
  println("main slept")
  let ch = channel.new(0)
  let sender = { ->
    time.sleep(time.ms(5))
    channel.send(ch, 1)
  }
  task.background([sender]) { ->
    match channel.receive_timeout(ch, time.ms(20000)) {
      channel.Message(v) -> println("got {v}")
      _ -> println("timed out")
    }
  }
  match channel.select([channel.Recv(ch), channel.Recv(channel.timeout(time.ms(5)))]) {
    channel.Received(_, None) -> println("the timeout channel closed")
    _ -> println("something else")
  }
  println("main returns")
  let _ = sleeper
}
"#,
        )
        .expect("the program compiles");
        let out = Timed::default();
        let mut vm = Vm::new(HostIo::new(out.clone(), out.clone()));
        *vm.scheduler().inner.timer_lock.lock() = super::TimerThread::Unavailable;
        let result = vm.run_program(&program);
        vm.stop_tasks();
        assert_eq!(result.map_err(|e| e.message), Ok(()));
        let printed: Vec<String> = out.0.lock().iter().map(|(text, _)| text.clone()).collect();
        assert_eq!(
            printed.concat(),
            "a task woke while main was busy\nmain slept\ngot 1\nthe timeout channel closed\n\
             main returns\n"
        );
        assert!(*vm.scheduler().inner.timer_lock.lock() == super::TimerThread::Unavailable);
    }

    #[test]
    fn a_deadlock_is_reported_when_the_last_task_parks() {
        let (result, at) = run_given(
            r#"
import channel
import stream
import time
fn main() {
  let a = channel.new(0)
  let b: Channel(Int) = channel.new(0)
  let waits: Channel(Int) = stream.from_fn { _ ->
    time.sleep(time.ms(150))
    println("last")
    let _ = channel.receive(b)
  }
  host.give(channel.receive(a))
  let _ = waits
}
import host
"#,
        );
        assert_deadlock(result, "channel receive with no counterparty");
        assert_given_by_the_last(at, "a task parked");
    }

    #[test]
    fn a_deadlock_is_reported_when_the_last_task_ends() {
        let (result, at) = run_given(
            r#"
import channel
import stream
import time
fn main() {
  let ch = channel.new(0)
  let ends: Channel(Int) = stream.from_fn { _ ->
    time.sleep(time.ms(150))
    println("last")
  }
  channel.send(ch, 1)
  let _ = ends
}
"#,
        );
        assert_deadlock(result, "channel send with no counterparty");
        assert_given_by_the_last(at, "a task ended");
    }

    #[test]
    fn a_deadlock_is_reported_when_the_last_timer_has_fired() {
        let start = Instant::now();
        let (result, _, end) = run(r#"
import channel
import task
import time
fn main() {
  let ch: Channel(Int) = channel.new(0)
  let timer: Channel(Int) = channel.timeout(time.ms(150))
  task.join([{ -> let _ = channel.receive(timer) }, { -> let _ = channel.receive(ch) }])
}
"#);
        assert_deadlock(result, "task.join with no progress possible");
        // Not before the timer: while it is pending, a wait can end.
        let took = end.duration_since(start);
        assert!(
            took >= Duration::from_millis(150),
            "the verdict came after {took:?}"
        );
    }

    #[test]
    fn a_program_without_tasks_is_deadlocked_at_once() {
        let (result, _, _) = run(r#"
import channel
fn main() {
  let a = channel.new(0)
  let b = channel.new(0)
  host.give(channel.select([channel.Recv(a), channel.Send(b, 1)]))
}
import host
"#);
        assert_deadlock(result, "channel select with no counterparty");
    }

    /// 20 pipelines that are cut short (`repeat |> take(3)`, and a
    /// `first` of a long range) leave no stage behind: every source is
    /// stopped when nobody reads it any more, so no task is left to
    /// use a processor or to keep a thread.
    #[test]
    fn a_truncated_pipeline_leaves_no_task() {
        let (program, given) = crate::session::testing::compile_given(
            r#"
import list
import stream
fn main() {
  let all = 1..20 |> list.map { i ->
    stream.repeat(i) |> stream.map({ x -> x + 1 }) |> stream.take(3) |> stream.collect
  }
  let _ = stream.from_range(1, 1000000) |> stream.map({ x -> x }) |> stream.first
  host.give(list.length(all))
}
import host
"#,
        )
        .expect("the program compiles");
        let mut vm = Vm::new(HostIo::buffer(&crate::Buffer::new()));
        let result = vm.run_program(&program);
        assert!(result.is_ok(), "got {result:?}");
        assert_eq!(given.last(), Some(Value::Int(20)));
        // The stages end on the workers, a moment after the sinks.
        let limit = Instant::now() + Duration::from_secs(10);
        let spawned = || vm.scheduler().inner.spawned.load(Ordering::SeqCst);
        while spawned() > 0 && Instant::now() < limit {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(spawned(), 0, "stages are left");
        assert_eq!(vm.scheduler().inner.parking.waiting(), 0);
    }

    /// The function of a `stream.from_fn` that sends without end is
    /// stopped when nobody reads its stream any more: its reader reads no
    /// further (`take`, `first`), closes it, or lets it go (a function
    /// that read one value and returned). So is one that closed its
    /// channel and goes on. No task is left.
    #[test]
    fn a_from_fn_stream_that_nobody_reads_leaves_no_task() {
        let (program, given) = crate::session::testing::compile_given(
            r#"
import channel
import list
import stream
import time
fn counting() {
  stream.from_fn { ch ->
    let send = { i ->
      channel.send(ch, i)
      send(i + 1)
    }
    send(0)
  }
}
fn first_of(s) {
  channel.receive(s)
}
fn main() {
  let taken = counting() |> stream.take(2) |> stream.collect
  let _ = counting() |> stream.first
  let closed = counting()
  let _ = channel.receive(closed)
  channel.close(closed)
  let _ = first_of(counting())
  -- A feed that closed its channel and waits on is stopped too.
  let _ = stream.from_fn({ ch ->
    channel.close(ch)
    let wait = { ->
      time.sleep(time.ms(1))
      wait()
    }
    wait()
  }) |> stream.collect
  host.give(list.length(taken))
}
import host
"#,
        )
        .expect("the program compiles");
        let mut vm = Vm::new(HostIo::buffer(&crate::Buffer::new()));
        let result = vm.run_program(&program);
        assert!(result.is_ok(), "got {result:?}");
        assert_eq!(given.last(), Some(Value::Int(2)));
        let limit = Instant::now() + Duration::from_secs(10);
        let spawned = || vm.scheduler().inner.spawned.load(Ordering::SeqCst);
        while spawned() > 0 && Instant::now() < limit {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(spawned(), 0, "feeds or stages are left");
        assert_eq!(vm.scheduler().inner.parking.waiting(), 0);
    }

    #[test]
    fn a_wait_that_a_task_can_end_is_no_deadlock() {
        // The task is busy for many slices while the program waits.
        let (result, _, _) = run(r#"
import channel
import task
fn spin(n, acc) {
  match n {
    0 -> acc
    _ -> spin(n - 1, acc + 1)
  }
}
fn main() {
  let ch = channel.new(0)
  host.give(task.background([{ -> channel.send(ch, spin(300000, 0)) }]) { ->
    when let Some(n) = channel.receive(ch) else { panic("closed") }
    n
  })
}
import host
"#);
        assert!(matches!(result, Ok(Value::Int(300000))), "got {result:?}");
    }

    /// A wait costs the same however many tasks wait besides: the
    /// look at every task that waits (`Parking::inspect`) comes only
    /// when the counts say that a stop is there. Before, each of the
    /// sleeps and ping-pongs here beside idle tasks took such a look,
    /// at all of them: at tens of thousands of idle tasks a program
    /// ran 20 to 60 times slower. The looks are counted, not timed.
    #[test]
    fn a_wait_beside_idle_tasks_does_not_look_at_them() {
        let program = crate::session::testing::compile_str(
            r#"
import channel
import list
import task
import time
fn main() {
  let never: Channel(Int) = channel.new(0)
  let idle = list.map(1..100) { _ -> { -> let _ = channel.receive(never) } }
  task.background(idle) { ->
    task.join([{ -> list.each(1..200) { _ -> time.sleep(time.micros(1)) } }])
    let ping = channel.new(0)
    let pong = channel.new(0)
    let partner = { -> channel.each(ping) { v -> channel.send(pong, v) } }
    task.join([partner, { ->
      list.each(1..200) { i ->
        channel.send(ping, i)
        let _ = channel.receive(pong)
      }
      channel.close(ping)
    }])
  }
}
"#,
        )
        .expect("compiles");
        let mut vm = Vm::new(HostIo::buffer(&crate::vm::Buffer::new()));
        let result = vm.run_program(&program);
        assert_eq!(result.map_err(|e| e.message), Ok(()));
        let looks = vm.scheduler().inner.parking.inspections();
        assert!(looks <= 10, "{looks} looks at every waiting task");
    }

    /// A `channel.timeout` that lost its select is let go with the
    /// select, not kept in the timer until its time: the documented
    /// timeout idiom in a message loop held about 400 bytes per message
    /// for as long as the timeout.
    #[test]
    fn a_timeout_that_lost_its_select_leaves_the_timer() {
        let program = crate::session::testing::compile_str(
            r#"
import channel
import list
import time
fn main() {
  let inbox = channel.new(1)
  let kept = channel.timeout(time.minutes(10))
  list.each(1..1000) { i ->
    channel.send(inbox, i)
    match channel.select([channel.Recv(inbox), channel.Recv(channel.timeout(time.minutes(10)))]) {
      channel.Received(_, Some(_)) -> ()
      _ -> panic("the message wins")
    }
  }
  match channel.try_receive(kept) {
    channel.Empty -> ()
    _ -> panic("a timeout that is held stays")
  }
}
"#,
        )
        .expect("compiles");
        let mut vm = Vm::new(HostIo::buffer(&crate::vm::Buffer::new()));
        let result = vm.run_program(&program);
        assert_eq!(result.map_err(|e| e.message), Ok(()));
        // The one that `kept` held, until it was dropped at the end of
        // `main`.
        assert_eq!(vm.scheduler().inner.parking.timer().pending(), 0);
    }

    /// A failed stage, recorded as the scheduler records one.
    fn failed_stage(scheduler: &super::Scheduler, id: usize) -> Arc<super::TaskHandle> {
        let handle = Arc::new(super::TaskHandle::new(id));
        let error = VmError::new("division by zero".to_string());
        assert!(handle.fail(error, &scheduler.inner.parking));
        super::record_failed_task(&scheduler.inner, &handle);
        handle
    }

    /// A failure that has happened when the owner's code ends is
    /// reported, though a stop of its task comes after that: the stop
    /// of a stream stage whose output a task held to the end, and let
    /// go of as it was dropped with the end. The stop runs at the next
    /// `run_deferred` of any thread, maybe a worker's while the report
    /// is under way; it dismissed the failure then, and the program
    /// ended with exit 0 and no report
    /// (wave7_s1__a_failure_the_next_stage_raised_is_reported_once).
    #[test]
    fn a_stop_after_the_end_dismisses_no_failure() {
        let out = crate::vm::Buffer::new();
        let scheduler = super::Scheduler::new(HostIo::buffer(&out));
        let stage = failed_stage(&scheduler, 7);
        scheduler.stop_tasks();
        // What the stop of the stage does.
        scheduler.cancel(&stage);
        assert_eq!(scheduler.report_unread_failures(), 1);
        assert!(out.take().contains("division by zero"));
    }

    /// A failure of a stage whose output every reader has let go of is
    /// dismissed as the output is dropped, before the stop that the drop
    /// defers has run: a report while the stop waits (as `run_program`
    /// returns) shows none. That holds for a failure that comes after the
    /// drop too (the stage was past its last look at its output).
    #[test]
    fn a_failure_is_dismissed_as_the_output_is_let_go_before_the_stop_runs() {
        let out = crate::vm::Buffer::new();
        let scheduler = super::Scheduler::new(HostIo::buffer(&out));
        // Failed, then let go of.
        let stage = failed_stage(&scheduler, 7);
        stage.let_go();
        assert_eq!(scheduler.report_unread_failures(), 0, "{}", out.take());
        // Let go of, then failed: `fail` says that nothing is unread,
        // and the scheduler records nothing.
        let later = Arc::new(super::TaskHandle::new(8));
        later.let_go();
        let error = VmError::new("division by zero".to_string());
        assert!(!later.fail(error, &scheduler.inner.parking));
        assert!(!later.has_unread_failure());
        assert!(later.try_get().is_some_and(|result| result.is_err()));
    }

    /// An output that is let go of after the owner's code has ended (a
    /// task held it to the end and was dropped with it) dismisses
    /// nothing, as the stop that comes then does not
    /// (`a_stop_after_the_end_dismisses_no_failure`).
    #[test]
    fn an_output_let_go_after_the_end_dismisses_no_failure() {
        let out = crate::vm::Buffer::new();
        let scheduler = super::Scheduler::new(HostIo::buffer(&out));
        let stage = failed_stage(&scheduler, 7);
        scheduler.stop_tasks();
        stage.let_go();
        assert_eq!(scheduler.report_unread_failures(), 1);
        assert!(out.take().contains("division by zero"));
    }

    /// A stop that is still to run when the tasks have come to a stop
    /// (a thread outside a slice let the stream go: the timer's, as it
    /// ended a task by its deadline) runs before the end: the stream
    /// was left, and the failure in it is dismissed, on every run.
    #[test]
    fn a_stop_still_to_run_when_the_tasks_stop_runs_before_the_end() {
        let out = crate::vm::Buffer::new();
        let scheduler = Arc::new(super::Scheduler::new(HostIo::buffer(&out)));
        let stage = failed_stage(&scheduler, 7);
        let (stops, stopped) = (scheduler.clone(), stage.clone());
        super::defer(move || stops.cancel(&stopped));
        scheduler.stop_tasks();
        assert_eq!(scheduler.report_unread_failures(), 0, "{}", out.take());
    }

    /// Stopping a chain of stages does the work of each stage's stop
    /// once: closing the end of a chain of 300 stages runs 300 stops. (Each
    /// stage abandons its inputs again as it ends, and each abandon ran the
    /// stop again, which walked the rest of the chain: 2,000 stages took 6 s
    /// to close, 12,000 did not end.)
    #[test]
    fn a_chain_of_stages_stops_in_one_pass() {
        let program = crate::session::testing::compile_str(
            r#"
import channel
import list
import stream

fn main() {
  let c = channel.new(4)
  let s = 1..299 |> list.fold(stream.map(c) { x -> x }) { acc, _ -> stream.map(acc) { x -> x + 1 } }
  channel.send(c, 1)
  println(channel.receive(s))
  channel.close(s)
  channel.send(c, 2)
  channel.close(c)
  println("the input holds {stream.length(c)} of 1")
}
"#,
        )
        .expect("the program compiles");
        let out = crate::vm::Buffer::new();
        let mut vm = Vm::new(HostIo::buffer(&out));
        let result = vm.run_program(&program);
        vm.stop_tasks();
        assert_eq!(result.map_err(|e| e.message), Ok(()));
        assert_eq!(out.take(), "Some(300)\nthe input holds 1 of 1\n");
        let stops = vm.scheduler().inner.stage_stops.load(Ordering::SeqCst);
        assert_eq!(
            stops, 300,
            "the stops of 300 stages did their work {stops} times"
        );
    }

    /// A `stream.merge` does not look at every input for every value: of
    /// 1,000 inputs with 10 values each, all there, it looks at one or
    /// two for each value. (It waited for all of them each time: 5
    /// million, and 4,000 inputs took 27 s.)
    #[test]
    fn a_merge_does_not_look_at_every_input_for_each_value() {
        let program = crate::session::testing::compile_str(
            r#"
import channel
import list
import stream

fn main() {
  let inputs = list.map(1..1000) { i ->
    let ch = channel.new(10)
    list.each(1..10) { n -> channel.send(ch, i * n) }
    channel.close(ch)
    ch
  }
  println(stream.merge(inputs) |> stream.fold(0) { sum, n -> sum + n })
}
"#,
        )
        .expect("the program compiles");
        let out = crate::vm::Buffer::new();
        let mut vm = Vm::new(HostIo::buffer(&out));
        let result = vm.run_program(&program);
        assert_eq!(result.map_err(|e| e.message), Ok(()));
        assert_eq!(out.take(), "27527500\n");
        let looks = vm.scheduler().inner.looks.load(Ordering::SeqCst);
        assert!(looks <= 2 * 10_000, "{looks} looks for 10,000 values");
    }

    /// A thread that is not the program's own (one of the I/O pool that
    /// sends the rows of a stream) and comes to a wait after the stop of
    /// the tasks has been through those that wait gets no wait: nothing
    /// would end it, and the stop waited for the thread for ever.
    #[test]
    fn a_thread_begins_no_wait_while_the_tasks_are_stopped() {
        use crate::runtime::sync::{Arm, Wait};
        let out = HostIo::buffer(&crate::vm::Buffer::new());
        let scheduler = Arc::new(super::Scheduler::new(out));
        let group = scheduler.inner.group(scheduler.current_owner());
        group.stopped.store(true, Ordering::SeqCst);
        let (tell, told) = std::sync::mpsc::channel();
        let on_the_thread = scheduler.clone();
        std::thread::spawn(move || {
            let never = Arc::new(super::TaskHandle::new(0));
            let wait = Wait::new(vec![Arm::Cell(never.done())]);
            let ended = on_the_thread.block_thread(wait, super::Blocks::Thread);
            let _ = tell.send(ended.is_err());
        });
        assert_eq!(told.recv_timeout(Duration::from_secs(20)), Ok(true));
        assert_eq!(group.live.load(Ordering::SeqCst), 0);
    }

    /// A look at the tasks while a thread takes stops out of the queue
    /// sees them pending, at every moment of the take: here between its
    /// two steps. (The take cleared the queue's flag before it counted
    /// the batch: a look in between saw nothing pending, and gave a
    /// false deadlock.)
    #[test]
    fn a_look_during_a_take_sees_the_stops_pending() {
        let scheduler = super::Scheduler::new(HostIo::buffer(&crate::vm::Buffer::new()));
        let (in_gap, go) = super::pause_the_next_take();
        super::defer(|| {});
        let taker = std::thread::spawn(super::run_deferred);
        in_gap.recv().expect("the take is between its steps");
        let pending = super::stops_pending(&scheduler.inner);
        go.send(()).expect("the take goes on");
        taker.join().expect("the stops ran");
        assert!(pending, "a look in the take's gap saw no stop pending");
    }

    /// The most failed tasks of one owner the record may hold when
    /// nothing but the record holds them: the 64 it can show, and past
    /// them those whose handles are still held as a sweep looks (each
    /// worker's task that is ending, the one the program has just
    /// started), twice, for the sweep's slack. The bound is wide, so
    /// that no timing reaches it; a record that keeps failures it
    /// should let go holds one or two a round and passes it at once.
    fn failure_record_bound() -> usize {
        2 * super::MAX_SHOWN_FAILURES + 2 * workers()
    }

    /// What the reports of a program say, once its tasks have ended:
    /// the failures shown with the text `what`, the failures counted in
    /// all; and the most failed tasks its record held at a time.
    fn failure_reports(source: &str, what: &str) -> (String, usize, usize, usize) {
        let program = crate::session::testing::compile_str(source).expect("compiles");
        let out = crate::vm::Buffer::new();
        let mut vm = Vm::new(HostIo::buffer(&out));
        let result = vm.run_program(&program);
        assert_eq!(result.map_err(|e| e.message), Ok(()));
        vm.stop_tasks();
        let most = vm.scheduler().inner.failed_tasks.lock().most_held;
        let printed = out.take();
        let shown = printed.matches(what).count();
        let counted: usize = printed
            .split(" more failure")
            .filter_map(|before| before.rsplit(' ').next()?.parse::<usize>().ok())
            .sum();
        (printed, shown, counted, most)
    }

    /// Past the 64 failures that are shown, the failures that nothing
    /// read are counted: a program that holds 100 stages that failed
    /// (a top-level binding holds them to the end; `stream.buffered`
    /// reads ahead without being asked) has 64 of them shown with their
    /// errors and the other 36 counted.
    #[test]
    fn past_the_shown_failures_the_others_are_counted() {
        let program = crate::session::testing::compile_str(
            r#"
import list
import stream
let held: List(Channel(Int)) = list.map(1..100) { i ->
  stream.from_list([0]) |> stream.map { _ -> panic("held {i}") } |> stream.buffered(1)
}
fn main() {
  ()
}
"#,
        )
        .expect("compiles");
        let out = crate::vm::Buffer::new();
        let mut vm = Vm::new(HostIo::buffer(&out));
        // Taken once, when the stages have ended: a report while they
        // run could show a `stream.map`'s failure that its
        // `stream.buffered` had not read yet.
        vm.collect_unread_failures();
        assert_eq!(vm.run_program(&program).map_err(|e| e.message), Ok(()));
        let tasks = vm.scheduler().inner.group(0);
        while tasks.live.load(Ordering::SeqCst) > 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        vm.stop_tasks();
        let taken = vm.take_unread_failures();
        let counted = taken.not_shown.map_or(0, |more| more.count);
        assert_eq!(taken.failures.len(), super::MAX_SHOWN_FAILURES);
        assert_eq!(taken.failures.len() + counted, 100);
        assert!(
            (taken.failures.iter()).all(|f| f.stage == Some("stream.buffered")),
            "{:?}",
            taken.failures
        );
        assert_eq!(
            out.take(),
            "",
            "nothing is printed while the failures are collected"
        );
    }

    /// A failed stage that the program lets go of is stopped, and its
    /// failure is dismissed: a program that makes stages that fail and
    /// lets go of them reports none, and its record of failed tasks lets
    /// go of them as it goes (it held about 840 bytes per failure when
    /// every one was kept). Counted, not timed: the record holds no more
    /// than a few past the 64, however many fail.
    ///
    /// No report can come early: the output of each stage is dropped
    /// before `main` returns, or by the stage's own frame as the stage
    /// ends (it holds the output for a moment as it closes it), and that
    /// is before its failure is recorded (`Inner::end_recording`); the
    /// drop dismisses the failure at once (`TaskHandle::let_go`). It
    /// once did so only in the stop that the drop defers, and the report
    /// as `run_program` returns showed a failure whose stop had not run
    /// yet (about 1 run in 2,400, with four such programs at once beside
    /// four busy cores).
    #[test]
    fn failures_that_nothing_can_read_any_more_are_not_kept() {
        let (printed, shown, counted, most) = failure_reports(
            r#"
import channel
import list
import stream
fn main() {
  list.each(1..1000) { i ->
    let s = stream.map(stream.from_list([0, 1])) { x -> 10 / (x - x) + i }
    let _ = channel.try_receive(s)
  }
}
"#,
            "its output was never read",
        );
        assert_eq!(shown + counted, 0, "{printed}");
        // Not 1000 (`failure_record_bound`).
        let bound = failure_record_bound();
        assert!(
            most <= bound,
            "the record held {most} failures (at most {bound})"
        );
    }

    /// As many workers as `Scheduler::ensure_workers` starts.
    fn workers() -> usize {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .max(2)
    }

    /// Wait until nothing holds the runtime any more: every worker and
    /// the timer's thread have ended, and every task is dropped. A
    /// worker that ran a task on for ever would hold it for ever.
    fn wait_for_the_end(inner: std::sync::Weak<super::Inner>) {
        while inner.strong_count() > 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// A task that computes and never waits keeps its worker while no
    /// other task is queued (`Inner::keeps_on`). It looks after every
    /// slice: a task spawned while every worker computes runs, and here
    /// it is the one that ends their work.
    #[test]
    fn a_task_that_computes_does_not_hold_back_one_spawned_after_it() {
        let (result, out, _) = run(&format!(
            r#"
import channel
import list
import task

fn busy(stop) {{
  match channel.try_receive(stop) {{
    channel.Closed -> ()
    _ -> busy(stop)
  }}
}}

fn main() {{
  let stop = channel.new(1)
  let busy_ones = list.map(1..{workers}) {{ _ -> {{ -> busy(stop) }} }}
  task.join([..busy_ones, {{ -> channel.close(stop) }}])
  println("all ended")
}}
"#,
            workers = workers()
        ));
        assert_eq!(result.map_err(|e| e.message), Ok(Value::Unit));
        out.at("all ended");
    }

    /// A stop ends a task that computes alone, on a worker it keeps
    /// (the helper of a `task.background` whose body has returned): the
    /// program's receive is then a deadlock, which it is not while the
    /// task lives.
    #[test]
    fn a_stop_ends_a_lone_task_that_never_waits() {
        let (result, _, _) = run(r#"
import channel
import task
import time

fn forever(n) {
  forever(n + 1)
}

fn main() {
  task.background([{ -> forever(0) }]) { -> time.sleep(time.ms(5)) }
  host.give(channel.receive(channel.new(0)))
}
import host
"#);
        assert_deadlock(result, "channel receive with no counterparty");
    }

    /// The same for the end of a `task.deadline`.
    #[test]
    fn a_deadline_ends_a_lone_task_that_never_waits() {
        let (result, out, _) = run(r#"
import channel
import task
import time

fn forever(n) {
  forever(n + 1)
}

fn main() {
  match task.deadline(time.ms(5), { -> forever(0) }) {
    Some(_) -> println("returned")
    None -> println("over")
  }
  host.give(channel.receive(channel.new(0)))
}
import host
"#);
        assert_deadlock(result, "channel receive with no counterparty");
        out.at("over");
    }

    /// The function of a stream that a top-level binding holds computes
    /// for ever, also after `main` has returned.
    const COMPUTES_ALONE: &str = r#"
import stream
import task
import time

fn forever(n) {
  forever(n + 1)
}

let computes: Channel(Int) = stream.from_fn { _ -> forever(0) }

fn main() {
  task.join([{ -> time.sleep(time.ms(5)) }])
}
"#;

    /// The scheduler shuts down while a worker keeps a task that
    /// computes: the worker stops it and ends.
    #[test]
    fn a_shutdown_stops_a_task_that_keeps_its_worker() {
        let program = crate::session::testing::compile_str(COMPUTES_ALONE).expect("compiles");
        let mut vm = Vm::new(HostIo::buffer(&crate::vm::Buffer::new()));
        let result = vm.run_program(&program);
        assert_eq!(result.map_err(|e| e.message), Ok(()));
        let inner = Arc::downgrade(&vm.scheduler().inner);
        drop(vm);
        wait_for_the_end(inner);
    }

    /// A thread of the runtime panics while a worker keeps a task that
    /// computes: the worker stops it and ends.
    #[test]
    fn a_panic_of_the_runtime_stops_a_task_that_keeps_its_worker() {
        let program = crate::session::testing::compile_str(COMPUTES_ALONE).expect("compiles");
        let mut vm = Vm::new(HostIo::buffer(&crate::vm::Buffer::new()));
        // The piece of the `task.join`, as its sleep ends: the third
        // task (the function of the stream and its stage are the first
        // two).
        vm.scheduler().panic_for_test(super::PanicAt::Task(2));
        let joined = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = vm.run_program(&program);
        }));
        assert!(joined.is_err(), "the join gives the panic");
        let inner = Arc::downgrade(&vm.scheduler().inner);
        drop(vm);
        wait_for_the_end(inner);
    }

    /// A stream that nothing can read any more is closed, and its
    /// stages end: a loop that reads one value of each of 1,000 streams
    /// and leaves them keeps no stage of them. (They stayed, parked: two
    /// tasks for each stream, and in a longer loop the task limit.)
    /// The bound leaves room for the stages of the last streams, which
    /// may still be running their last steps.
    #[test]
    fn streams_left_by_a_loop_keep_no_stage() {
        let (program, _) = crate::session::testing::compile_given(
            r#"
import channel
import list
import stream
fn main() {
  list.each(1..1000) { i ->
    let s = stream.from_range(i, i + 100) |> stream.map { x -> x + 1 }
    let _ = channel.receive(s)
  }
}
"#,
        )
        .expect("the program compiles");
        let out = Timed::default();
        let mut vm = Vm::new(HostIo::new(out.clone(), out));
        vm.run_program(&program).expect("the program runs");
        let left = vm.scheduler().inner.spawned.load(Ordering::SeqCst);
        assert!(left <= 64, "{left} stages of left streams are still there");
    }

    /// One output that takes both streams of a program, as `2>&1` does:
    /// each write is noted with the stream it came by.
    #[derive(Clone)]
    struct Joined(Arc<Mutex<Vec<String>>>, &'static str);

    impl Output for Joined {
        fn write(&self, text: &str) -> std::io::Result<()> {
            self.0.lock().push(format!("{}{}", self.1, text));
            Ok(())
        }
    }

    /// The writer keeps the order of the prints to stdout and to stderr:
    /// a line of each, in turn, come out in turn. (There were two
    /// writers, one for each stream, and with `2>&1` the lines of one
    /// stream came first.)
    #[test]
    fn prints_to_stdout_and_stderr_keep_their_order() {
        let (program, _) = crate::session::testing::compile_given(
            r#"
import io
import list
fn main() {
  list.each(1..300) { i ->
    println("out {i}")
    io.eprintln("err {i}")
  }
}
"#,
        )
        .expect("the program compiles");
        let lines = Arc::new(Mutex::new(Vec::new()));
        let io = HostIo::queued(Joined(lines.clone(), "1:"), Joined(lines.clone(), "2:"));
        Vm::new(io).run_program(&program).expect("the program runs");
        let got = lines.lock().clone();
        let expected: Vec<String> = (1..=300)
            .flat_map(|i| [format!("1:out {i}\n"), format!("2:err {i}\n")])
            .collect();
        assert_eq!(got, expected);
    }

    /// An output whose writes wait until the gate is opened: a reader
    /// that takes nothing for now.
    #[derive(Clone, Default)]
    struct Gated {
        open: Arc<(Mutex<bool>, parking_lot::Condvar)>,
        text: Arc<Mutex<String>>,
    }

    impl Output for Gated {
        fn write(&self, text: &str) -> std::io::Result<()> {
            let (open, opened) = &*self.open;
            let mut is_open = open.lock();
            while !*is_open {
                opened.wait(&mut is_open);
            }
            self.text.lock().push_str(text);
            Ok(())
        }
    }

    /// Prints into an output that takes nothing park their tasks, and
    /// the program's other tasks and its deadlines go on: twelve tasks
    /// that print more than the writer holds (more than there are
    /// workers) do not stop a task that computes, and a deadline around
    /// a print that waits ends it. When the reader takes the output,
    /// every line is there, whole, each task's lines in their order.
    /// (A print wrote on the worker that ran it: with the output held
    /// up, every worker was soon held in a print, and nothing else ran.)
    #[test]
    fn prints_that_wait_for_the_output_hold_up_nothing_else() {
        let (program, given) = crate::session::testing::compile_given(
            r#"
import io
import list
import string
import task
import time
fn main() {
  let line = string.repeat("x", 1000)
  let printers = list.map(1..12) { p ->
    { -> list.each(1..100) { i -> println("{p} {i} {line}") } }
  }
  task.join([..printers, { ->
    let computed = list.fold(task.map([1000], 1) { n -> list.fold(1..n, 0) { acc, i -> acc + i } }, 0) { a, b -> a + b }
    let cut = task.deadline(time.ms(50)) { -> list.each(1..100) { _ -> println(line) } }
    host.give("computed {computed}; the deadline: {cut}")
    io.eprintln("on stderr, after them all")
  }])
}
import host
"#,
        )
        .expect("the program compiles");
        let out = Gated::default();
        let err = Timed::default();
        let ran = {
            let (out, err) = (out.clone(), err.clone());
            std::thread::spawn(move || {
                let mut vm = Vm::new(HostIo::queued(out, err));
                vm.run_program(&program)
            })
        };
        // The task that computes, and the deadline, while the output
        // takes nothing. (Told through the host: stderr goes through the
        // same writer, after stdout, and waits with it.)
        let limit = Instant::now() + Duration::from_secs(60);
        let said = loop {
            if let Some(Value::String(text, _)) = given.last() {
                break text.to_string();
            }
            assert!(
                Instant::now() < limit,
                "the program stopped while its output took nothing"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(said, "computed 500500; the deadline: None");
        assert!(err.0.lock().is_empty(), "stderr waits behind stdout");
        // The reader takes it all.
        {
            let (open, opened) = &*out.open;
            *open.lock() = true;
            opened.notify_all();
        }
        ran.join().unwrap().expect("the program ends");
        let said: Vec<String> = err.0.lock().iter().map(|(text, _)| text.clone()).collect();
        assert_eq!(said, ["on stderr, after them all\n"]);
        let text = out.text.lock().clone();
        let mut next = [1; 13];
        for line in text.lines() {
            let mut parts = line.splitn(3, ' ');
            let (Some(p), Some(i), Some(rest)) = (parts.next(), parts.next(), parts.next()) else {
                // A line of the deadline's prints that went out before
                // the cut: all of it, or none.
                assert_eq!(line, "x".repeat(1000));
                continue;
            };
            let (p, i): (usize, usize) = (p.parse().unwrap(), i.parse().unwrap());
            assert_eq!(rest, "x".repeat(1000), "a line is whole");
            assert_eq!(i, next[p], "the lines of task {p} are in their order");
            next[p] += 1;
        }
        assert!(
            next[1..].iter().all(|n| *n == 101),
            "every line is there: {next:?}"
        );
    }
}
