//! A channel: a buffer, a queue of parked receivers and a queue of
//! parked senders, behind one lock.
//!
//! The party that makes an operation possible completes it under the
//! lock. A receiver that finds a parked sender takes the sender's value
//! out of its waiter; a sender that finds a parked receiver puts the
//! value into the receiver's token. The peer is woken with the
//! operation done: it never looks at the channel again.
//!
//! A third queue holds the feeders that wait to be asked for a value
//! ([`Arm::Demand`](super::Arm)): a stream stage takes from its input
//! only when its reader asks for a value.

use parking_lot::Mutex;
use std::cell::RefCell;
use std::collections::VecDeque;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use super::queue::{Waiter, Wakes};
use super::timer::{Timer, TimerId};
use super::token::{Fired, Outcome, Token, Wake};
use crate::runtime::handle::TaskHandle;
use crate::value::Value;
use crate::vm::VmError;

/// How a channel was closed.
#[derive(Clone, Default)]
pub struct Close {
    /// Why, when the producer failed: every receiver that finds the
    /// channel closed and empty gets it.
    pub failure: Option<Arc<VmError>>,
    /// The task of the stream stage whose failure it is. A read that
    /// raises the failure handles it ([`Close::raise`]); a failure that
    /// no read raised is reported when the program ends.
    pub stage: Option<Arc<TaskHandle>>,
}

impl std::fmt::Debug for Close {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Close")
            .field("failure", &self.failure)
            .field("stage", &self.stage.as_ref().map(|stage| stage.id))
            .finish()
    }
}

impl Close {
    /// A receive found the channel closed and empty: the failure of the
    /// stage that fed it, if it failed, which counts as read from now on.
    pub fn raise(self) -> Result<(), VmError> {
        if let Some(stage) = &self.stage {
            stage.mark_read();
        }
        match self.failure {
            Some(failure) => Err(VmError::raised_from(&failure)),
            None => Ok(()),
        }
    }
}

/// The result of a send that does not wait.
#[derive(Debug)]
pub enum TrySend {
    Sent,
    /// No receiver is parked and the buffer has no room; the value
    /// comes back.
    Full(Value),
    /// The channel is closed; the value is dropped.
    Closed(Close),
}

/// The result of a receive that does not wait.
#[derive(Debug)]
pub enum TryReceive {
    Value(Value),
    /// The buffer is empty and no sender is parked.
    Empty,
    /// The channel is closed and empty.
    Closed(Close),
}

pub struct Channel {
    id: usize,
    capacity: usize,
    /// What is done when its readers give the channel up: tell whoever
    /// feeds it to stop. `true` when a reader cut it
    /// ([`Channel::abandon`]), `false` when the last one let it go
    /// (`Channel`'s `Drop`).
    on_abandon: OnceLock<Box<dyn Fn(bool) + Send + Sync>>,
    /// What is done at once where its readers let it go (it is
    /// dropped), before the stop of its feeder, which is deferred: it
    /// gives the channels that feed the feeder, which are let go of
    /// with it ([`Channel::let_go_of_feeders`]).
    on_let_go: OnceLock<Box<dyn Fn() -> Vec<Arc<Channel>> + Send + Sync>>,
    /// What its readers do when they start to drain the channel
    /// ([`Channel::drain`]), and when the last of them stops before its
    /// end ([`Channel::undrain`]): drain what feeds it, and no more.
    on_drain: OnceLock<(Undrain, Box<dyn Fn(&dyn Wake) + Send + Sync>)>,
    /// The timer that is to close it (`channel.timeout`), and its
    /// entry there: set once, when the timer is told. The timer does
    /// not hold the channel; a channel that is dropped before its time
    /// takes its entry out.
    timer: OnceLock<(Weak<Timer>, TimerId)>,
    /// Something outside the program sends into it (a stop signal,
    /// `process.stop_signals`): set once, when it is made.
    from_outside: OnceLock<()>,
    /// The stream function whose stage feeds it (`stream.map`, ...):
    /// a stream's channel is only read ([`Channel::fed_by`]).
    fed_by: OnceLock<&'static str>,
    /// The channel its feeder passes on (`stream.from_fn`: the one its
    /// function sends into), and whether the feeder holds a value it
    /// took from there: a receive that finds this one empty while the
    /// feeder holds none takes from there ([`Channel::relay_from`]). Set
    /// once, when the channel is made.
    relay: OnceLock<(Arc<Channel>, Arc<AtomicBool>)>,
    pub(super) state: Mutex<State>,
}

/// What a channel's feeder does when the last reader that drained the
/// channel stops ([`Channel::drain_feeder_with`]).
type Undrain = Box<dyn Fn() + Send + Sync>;

pub(super) struct State {
    capacity: usize,
    buf: VecDeque<Value>,
    closed: Option<Close>,
    /// Parked receivers, oldest first. One whose wait is open is here
    /// only while the buffer is empty.
    pub(super) recvq: VecDeque<Waiter>,
    /// Parked senders with their values, oldest first. One whose wait
    /// is open is here only while the buffer is full (always, for
    /// capacity 0).
    pub(super) sendq: VecDeque<Waiter>,
    /// Parked feeders that wait to be asked for a value, oldest first.
    /// One whose wait is open is here only while nobody asks.
    pub(super) demandq: VecDeque<Waiter>,
    /// Whether a reader asks for a value that no send has given yet: a
    /// receive found the channel empty, and the value it asked for has
    /// not been sent since.
    asked: bool,
    /// How many of its readers read it to the end ([`Channel::drain`]):
    /// while one does, a feeder may fill the buffer without being asked.
    drainers: usize,
    /// How many values a feeder may hold in the buffer without being
    /// asked, when the reader does not drain the channel: the capacity
    /// for `stream.buffered`, none for any other stream stage.
    ahead: usize,
    /// How many waiters whose wait has ended were left on the queues
    /// since they were last swept ([`Channel::forget`]).
    stale: usize,
    /// The channel itself, for the list of a thread that holds its
    /// feeders back ([`State::hold`]).
    me: Weak<Channel>,
}

impl Drop for State {
    fn drop(&mut self) {
        // On no native stack, however deep the values that wait nest:
        // a channel may hold a channel that holds a channel.
        if !self.buf.is_empty() {
            crate::value::drop_held(Vec::from(std::mem::take(&mut self.buf)));
        }
    }
}

impl State {
    pub(super) fn send(&mut self, value: Value, wakes: &mut Wakes) -> TrySend {
        if let Some(close) = &self.closed {
            return TrySend::Closed(close.clone());
        }
        while let Some(receiver) = self.recvq.pop_front() {
            if let Some(claim) = receiver.token.claim() {
                claim.fire(Fired::Arm(receiver.arm, Outcome::Received(value)), wakes);
                // Another receiver that is parked still asks.
                self.asked = !self.recvq.is_empty();
                return TrySend::Sent;
            }
            // That wait ended on another arm, by its deadline or by a
            // cancel: the value goes to the next receiver.
        }
        // The value is for whoever asked last: it waits for them here.
        self.asked = false;
        if self.buf.len() < self.capacity {
            self.buf.push_back(value);
            TrySend::Sent
        } else {
            TrySend::Full(value)
        }
    }

    pub(super) fn receive(&mut self, wakes: &mut Wakes) -> TryReceive {
        if let Some(taken) = self.take(wakes) {
            return taken;
        }
        // A receive that finds nothing asks for a value, whether it
        // waits for one or not: a later read gets it.
        self.asked = true;
        self.wake_feeders(wakes);
        TryReceive::Empty
    }

    /// What a receive finds, if it finds something: the oldest value, or
    /// the close of a channel that is closed and empty. `None` asks for
    /// nothing.
    fn take(&mut self, wakes: &mut Wakes) -> Option<TryReceive> {
        if let Some(value) = self.buf.pop_front() {
            // The place that came free goes to the oldest parked sender.
            match self.take_from_sender(wakes) {
                Some(value) => self.buf.push_back(value),
                // Otherwise there is room now, which a feeder may use.
                None if self.demand().is_some()
                    && !self.demandq.is_empty()
                    && (self.refills() || !self.hold()) =>
                {
                    self.wake_feeders(wakes)
                }
                None => {}
            }
            return Some(TryReceive::Value(value));
        }
        if let Some(value) = self.take_from_sender(wakes) {
            return Some(TryReceive::Value(value));
        }
        self.closed.clone().map(TryReceive::Closed)
    }

    /// Whether the channel is empty and open.
    fn is_empty_and_open(&self) -> bool {
        self.buf.is_empty() && self.closed.is_none()
    }

    /// A receive that does not wait, of a channel whose feeder relays
    /// the one of `fed` ([`Channel::relay_from`]), under the locks of
    /// both: when this one is empty and open while the feeder holds no
    /// value it took (`passing`), from `fed`, as the feeder would.
    pub(super) fn receive_relayed(
        &mut self,
        fed: &mut State,
        passing: &AtomicBool,
        wakes: &mut Wakes,
    ) -> TryReceive {
        // (Set before the feeder takes, under no lock: read under both,
        // a take of the feeder's comes after this one, or is seen here.)
        if self.is_empty_and_open() && !passing.load(Ordering::SeqCst) {
            return fed.take(wakes).unwrap_or(TryReceive::Empty);
        }
        self.receive(wakes)
    }

    /// What a feeder that waits to be asked for a value finds:
    /// [`Outcome::Asked`] when a reader asks, or the buffer has room
    /// that the feeder may fill unasked (its reader drains the channel,
    /// or it may hold values ahead), [`Outcome::Closed`] when nobody
    /// will ask any more.
    pub(super) fn demand(&self) -> Option<Outcome> {
        if let Some(close) = &self.closed {
            return Some(Outcome::Closed(close.clone()));
        }
        (self.asked || self.buf.len() < self.room()).then_some(Outcome::Asked)
    }

    /// How many values a feeder may hold in the buffer unasked.
    fn room(&self) -> usize {
        match self.drainers {
            0 => self.ahead,
            _ => self.capacity,
        }
    }

    /// Whether a value taken from the buffer wakes the feeders that
    /// wait for room at once: when the buffer is down to half its room
    /// (or a reader asks). Above that, the thread that took the value
    /// holds them back ([`State::hold`]), so that a feeder fills half
    /// the buffer in one go and not a value each time a value is taken:
    /// each wake hands a task from one thread to another, which costs
    /// more than a value.
    fn refills(&self) -> bool {
        self.asked || self.buf.len() <= self.room() / 2
    }

    /// Hold back the feeders that wait for room, until the slice of the
    /// thread that took a value ends (see [`Holding`]). `false` where no
    /// slice runs on the thread: they are woken at once then.
    fn hold(&self) -> bool {
        HELD.with(|held| match &mut *held.borrow_mut() {
            Some(channels) => {
                if !channels.iter().any(|held| held.ptr_eq(&self.me)) {
                    channels.push(self.me.clone());
                }
                true
            }
            None => false,
        })
    }

    /// A reader asks, or room came free: every feeder that waits for
    /// that goes on.
    fn wake_feeders(&mut self, wakes: &mut Wakes) {
        while let Some(feeder) = self.demandq.pop_front() {
            if let Some(claim) = feeder.token.claim() {
                claim.fire(Fired::Arm(feeder.arm, Outcome::Asked), wakes);
            }
        }
    }

    /// Complete the send of the oldest parked sender whose wait is
    /// open, and give its value.
    fn take_from_sender(&mut self, wakes: &mut Wakes) -> Option<Value> {
        while let Some(mut sender) = self.sendq.pop_front() {
            if let Some(claim) = sender.token.claim() {
                claim.fire(Fired::Arm(sender.arm, Outcome::Sent), wakes);
                return sender.payload.take();
            }
        }
        None
    }

    /// [`Channel::close_after`] under the lock.
    #[cfg(feature = "postgres")]
    fn close_after(&mut self, last: Value, close: Close, wakes: &mut Wakes) -> bool {
        if self.closed.is_some() {
            return false;
        }
        if let TrySend::Full(last) = self.send(last, wakes) {
            self.buf.push_back(last);
        }
        self.close(close, wakes)
    }

    fn close(&mut self, close: Close, wakes: &mut Wakes) -> bool {
        if self.closed.is_some() {
            return false;
        }
        // The values of parked senders were never sent and are dropped;
        // the buffer stays for later receives. A receiver is parked
        // only when the buffer is empty. A feeder that waits to be
        // asked learns that nobody will.
        let queues = self.sendq.drain(..).chain(self.recvq.drain(..));
        for waiter in queues.chain(self.demandq.drain(..)) {
            if let Some(claim) = waiter.token.claim() {
                claim.fire(
                    Fired::Arm(waiter.arm, Outcome::Closed(close.clone())),
                    wakes,
                );
            }
        }
        self.closed = Some(close);
        true
    }
}

thread_local! {
    /// The channels whose feeders a take on this thread holds back
    /// ([`State::hold`]) while it runs a slice: `None` where no slice
    /// runs ([`Holding`]).
    static HELD: RefCell<Option<Vec<Weak<Channel>>>> = const { RefCell::new(None) };
}

/// A slice of silt code runs on this thread: a take from a buffer may
/// hold back the feeders that wait for room in it, until
/// [`Holding::end`] or [`let_go_held`]. Whoever runs a slice lets go
/// of them before the thread waits, and before its task waits or ends:
/// a feeder is never held back while its reader waits, so it is never
/// what a deadlock waits for. (Its reader may wait for something that
/// the feeder does on its next value, not for the next value itself.)
pub(crate) struct Holding {
    outer: Option<Vec<Weak<Channel>>>,
    ended: bool,
}

impl Holding {
    pub(crate) fn begin() -> Holding {
        let outer = HELD.with(|held| held.replace(Some(Vec::new())));
        Holding {
            outer,
            ended: false,
        }
    }

    /// Until the value is dropped, no take on this thread holds a feeder
    /// back, whatever list a slice around it keeps.
    fn suspend() -> Holding {
        let outer = HELD.with(|held| held.replace(None));
        Holding {
            outer,
            ended: false,
        }
    }

    /// The slice has ended: the feeders it held back are woken, where
    /// they still wait for room their channel has.
    pub(crate) fn end(mut self, wake: &dyn Wake) {
        self.ended = true;
        let held = HELD.with(|held| held.replace(self.outer.take()));
        let_go(held.unwrap_or_default(), wake);
    }
}

impl Drop for Holding {
    fn drop(&mut self) {
        // What a suspend kept is back. (A slice that a panic unwinds ends
        // the run of every task, `Inner::fail`: what it held back is
        // dropped.)
        if !self.ended {
            let _ = HELD.try_with(|held| held.replace(self.outer.take()));
        }
    }
}

/// One slice of a task, `slice`: its takes hold feeders back until it
/// returns, and then they are woken. What follows the slice until the
/// guard it gives is dropped (the task's park, its end) holds nothing
/// back: a take there wakes at once, as where no slice runs. It does
/// not go on the list of a thread around it either, such as the thread
/// that waits and runs the tasks itself where no worker does (the
/// playground): that thread counts as waiting, and nobody would let go
/// of what its list held while it waits.
pub(crate) fn task_slice<R>(wake: &dyn Wake, slice: impl FnOnce() -> R) -> (R, Holding) {
    let outside = Holding::suspend();
    let holding = Holding::begin();
    let result = slice();
    holding.end(wake);
    (result, outside)
}

/// Wake the feeders that the slice running on this thread has held back
/// so far, as at its end: the thread is about to wait.
pub(crate) fn let_go_held(wake: &dyn Wake) {
    let held = HELD.with(|held| held.borrow_mut().as_mut().map(std::mem::take));
    let_go(held.unwrap_or_default(), wake);
}

/// How many channels the slice running on this thread holds back.
#[cfg(test)]
pub(crate) fn held_count() -> usize {
    HELD.with(|held| held.borrow().as_ref().map_or(0, Vec::len))
}

fn let_go(held: Vec<Weak<Channel>>, wake: &dyn Wake) {
    for channel in held.iter().filter_map(Weak::upgrade) {
        channel.wake_held(wake);
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        // Nobody has the channel any more, so nobody waits for its
        // close: the timer lets its entry go now, not at its time.
        if let Some((timer, id)) = self.timer.get()
            && let Some(timer) = timer.upgrade()
        {
            timer.disarm(*id);
        }
        // The output of a feeder (a stream's stage, which holds it
        // weakly) that every reader has let go of: the feeder is told
        // to stop, as by `abandon`. Not here: a channel is dropped
        // wherever its last holder lets it go, maybe under a lock that
        // the stop takes (`scheduler::run_deferred`). What takes no
        // lock is done here (`Channel::let_go_of_feeders`).
        self.let_go_of_feeders();
        if let Some(stop) = self.on_abandon.take() {
            crate::scheduler::defer(move || stop(false));
        }
    }
}

/// The holds that a stream's stage has of its own output, counted
/// (`Pipe::output`, and its wait to be asked until it is queued: an
/// [`Own`] for each). The stage holds the output weakly, and strongly
/// only for a moment, in a look or a send; but a reader that lets go of
/// it in that moment is not its last holder, and the let-go (`Channel`'s
/// `Drop`) comes after that reader has ended. A call that waits for the
/// reader asks here ([`OwnHolds::holders`]) whether the stream is still
/// held by somebody else, and when the stage holds it at that moment it
/// waits for the stage to let it go and asks again.
pub(crate) struct OwnHolds {
    out: Weak<Channel>,
    scheduler: Weak<crate::scheduler::Scheduler>,
    state: Mutex<OwnState>,
    /// How many holds were taken ([`OwnHolds::hold`]), for the tests.
    #[cfg(test)]
    taken: AtomicUsize,
}

#[derive(Default)]
struct OwnState {
    /// How many [`Own`]s there are: counted before the stage takes the
    /// output, uncounted after it has let it go.
    count: usize,
    /// Completed when the count comes to 0, for whoever asked while it
    /// was not.
    released: Option<Arc<super::Cell<()>>>,
}

/// What [`OwnHolds::holders`] finds.
pub(crate) enum Holders {
    /// Somebody other than the stage holds the output.
    Held,
    /// Nobody does: the output is gone, or going.
    Gone,
    /// The stage holds it now: ask again when the cell is complete.
    Busy(Arc<super::Cell<()>>),
}

impl OwnHolds {
    pub(crate) fn new(
        out: &Arc<Channel>,
        scheduler: &Arc<crate::scheduler::Scheduler>,
    ) -> Arc<Self> {
        Arc::new(OwnHolds {
            out: Arc::downgrade(out),
            scheduler: Arc::downgrade(scheduler),
            state: Mutex::default(),
            #[cfg(test)]
            taken: AtomicUsize::new(0),
        })
    }

    /// The output, held by the stage, while somebody has it; the hold is
    /// counted until the [`Own`] is dropped, which is after the output.
    pub(crate) fn hold(self: &Arc<Self>) -> Option<(Arc<Channel>, Own)> {
        #[cfg(test)]
        self.taken.fetch_add(1, Ordering::SeqCst);
        self.state.lock().count += 1;
        let own = Own(self.clone());
        let out = self.out.upgrade()?;
        Some((out, own))
    }

    /// How many holds were taken.
    #[cfg(test)]
    pub(crate) fn taken(&self) -> usize {
        self.taken.load(Ordering::SeqCst)
    }

    /// Who holds the output besides the stage. Exact when the stage holds
    /// it not at all: every hold of the stage is counted, before it takes
    /// the output and until after it lets it go.
    pub(crate) fn holders(&self) -> Holders {
        let mut state = self.state.lock();
        if state.count > 0 {
            let released = state.released.get_or_insert_with(super::Cell::new);
            return Holders::Busy(released.clone());
        }
        match self.out.strong_count() {
            0 => Holders::Gone,
            _ => Holders::Held,
        }
    }
}

/// One counted hold of a stage's output ([`OwnHolds::hold`]).
pub(crate) struct Own(Arc<OwnHolds>);

impl Own {
    /// Another count of the same hold, dropped on its own.
    pub(crate) fn again(&self) -> Own {
        self.0.state.lock().count += 1;
        Own(self.0.clone())
    }

    /// Where the stage counts its holds.
    pub(crate) fn holds(&self) -> Arc<OwnHolds> {
        self.0.clone()
    }
}

impl Drop for Own {
    fn drop(&mut self) {
        let released = {
            let mut state = self.0.state.lock();
            state.count -= 1;
            match state.count {
                0 => state.released.take(),
                _ => None,
            }
        };
        if let Some(released) = released
            && let Some(scheduler) = self.0.scheduler.upgrade()
        {
            let _ = released.complete((), scheduler.wake());
        }
    }
}

impl Channel {
    /// The entry `id` of `timer` closes the channel. Told once, before
    /// anybody else has the channel.
    pub(super) fn set_timer(&self, timer: Weak<Timer>, id: TimerId) {
        let set = self.timer.set((timer, id));
        debug_assert!(set.is_ok(), "one timer closes a channel");
    }

    /// Whether a timer will close the channel, or has: a wait on it
    /// ends without anybody's doing. (Nobody waits on it once it is
    /// closed, so the answer need not change then.)
    pub fn closes_by_timer(&self) -> bool {
        self.timer.get().is_some()
    }

    /// Something outside the program may send into the channel at any
    /// time (`process.stop_signals`): a wait on it ends without anybody's
    /// doing, as one on a channel a timer closes. Told once, when it is
    /// made, before anybody else has the channel.
    pub(crate) fn set_fed_from_outside(&self) {
        let _ = self.from_outside.set(());
    }

    /// Whether something outside the program may send into the channel
    /// ([`Channel::set_fed_from_outside`]).
    pub(crate) fn fed_from_outside(&self) -> bool {
        self.from_outside.get().is_some()
    }

    /// A channel that buffers up to `capacity` values. With capacity 0
    /// a send completes only when a receiver takes the value.
    pub fn new(id: usize, capacity: usize) -> Arc<Channel> {
        Channel::fed(id, capacity, capacity)
    }

    /// A channel that buffers up to `capacity` values, of which its
    /// feeder may hold `ahead` without being asked for them (see
    /// [`Arm::Demand`](super::Arm)) unless its reader drains it.
    pub fn fed(id: usize, capacity: usize, ahead: usize) -> Arc<Channel> {
        Arc::new_cyclic(|me| Channel {
            id,
            capacity,
            on_abandon: OnceLock::new(),
            on_let_go: OnceLock::new(),
            on_drain: OnceLock::new(),
            timer: OnceLock::new(),
            from_outside: OnceLock::new(),
            fed_by: OnceLock::new(),
            relay: OnceLock::new(),
            state: Mutex::new(State {
                capacity,
                buf: VecDeque::new(),
                closed: None,
                recvq: VecDeque::new(),
                sendq: VecDeque::new(),
                demandq: VecDeque::new(),
                asked: false,
                drainers: 0,
                ahead,
                stale: 0,
                me: me.clone(),
            }),
        })
    }

    /// A thread's slice that held back the feeders of the channel has
    /// ended: those that still wait for room it has are woken.
    fn wake_held(&self, wake: &dyn Wake) {
        let mut wakes = Wakes::default();
        {
            let mut state = self.state.lock();
            if state.demand().is_some() {
                state.wake_feeders(&mut wakes);
            }
        }
        wakes.send(wake);
    }

    pub fn id(&self) -> usize {
        self.id
    }

    /// The channel is the output of a stage of the stream function
    /// `name`: the program reads it and sends nothing into it. Set once,
    /// when the stage is made.
    pub fn set_fed_by(&self, name: &'static str) {
        let _ = self.fed_by.set(name);
    }

    /// The stream function whose stage feeds the channel, if one does.
    pub fn fed_by(&self) -> Option<&'static str> {
        self.fed_by.get().copied()
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Send `value` if a receiver is parked or the buffer has room.
    pub fn try_send(&self, value: Value, wake: &dyn Wake) -> TrySend {
        let mut wakes = Wakes::default();
        let result = self.state.lock().send(value, &mut wakes);
        wakes.send(wake);
        result
    }

    /// The channel's feeder passes on what is sent into `from`
    /// (`stream.from_fn`), and `passing` holds while it has a value it
    /// took from there and has not yet passed on (it is true from before
    /// its take until after its send): a receive that does not wait, and
    /// finds the channel empty while the feeder holds none, takes straight
    /// from `from`, as the feeder would. Set once, when the channel is
    /// made, before anybody reads it.
    pub(crate) fn relay_from(&self, from: Arc<Channel>, passing: Arc<AtomicBool>) {
        let _ = self.relay.set((from, passing));
    }

    /// Take the oldest value: from the buffer, or from a parked sender;
    /// for a channel whose feeder relays another one
    /// ([`Channel::relay_from`]) and holds no value it took, from that
    /// one.
    pub fn try_receive(&self, wake: &dyn Wake) -> TryReceive {
        self.try_receive_unless(None, wake)
            .unwrap_or_else(|| unreachable!("a receive with no stop is never stopped"))
    }

    /// [`Channel::try_receive`] by a task that may be stopped: `stop` (its
    /// cancel flag) is read under the lock of the channel, and when it is
    /// set nothing is taken (`None`). So a value that is sent after the
    /// stop was set, by the thread that set it, is never taken: a stage
    /// that ran when `channel.close` stopped it takes nothing that is sent
    /// after the close has returned. (Read before the lock, a stage that
    /// ran between the look and the take took it.)
    pub(crate) fn try_receive_unless(
        &self,
        stop: Option<&AtomicBool>,
        wake: &dyn Wake,
    ) -> Option<TryReceive> {
        let stopped = || stop.is_some_and(|stop| stop.load(Ordering::SeqCst));
        let mut wakes = Wakes::default();
        let result = match self.relay.get() {
            Some((from, passing)) => self.receive_relayed(from, passing, stopped, &mut wakes),
            None => {
                let mut state = self.state.lock();
                (!stopped()).then(|| state.receive(&mut wakes))
            }
        };
        wakes.send(wake);
        result
    }

    /// Whether a receive would find something: a value, a parked sender's
    /// value, or the close. (Not one that it would take from the channel
    /// that the feeder relays.) A channel with nothing is asked for a
    /// value when `ask` is given, as by a receive that finds nothing.
    pub(crate) fn has_something(&self, ask: Option<&dyn Wake>) -> bool {
        let mut wakes = Wakes::default();
        let mut state = self.state.lock();
        if !state.is_empty_and_open() || !state.sendq.is_empty() {
            return true;
        }
        if let Some(wake) = ask {
            state.asked = true;
            state.wake_feeders(&mut wakes);
            drop(state);
            wakes.send(wake);
        }
        false
    }

    /// The channel the feeder of this one relays, and whether the feeder
    /// holds a value it took from there ([`Channel::relay_from`]): what
    /// a wait on several channels locks and takes from as
    /// [`Channel::try_receive`] does ([`State::receive_relayed`]).
    pub(super) fn relay(&self) -> Option<(&Arc<Channel>, &AtomicBool)> {
        self.relay.get().map(|(from, passing)| (from, &**passing))
    }

    /// [`Channel::try_receive`] of a channel whose feeder relays `from`.
    /// Under the locks of both, so the feeder takes nothing from `from`
    /// meanwhile: what it passes on and what is taken here come in the
    /// order they were sent. Only while the feeder holds no value it took
    /// (`passing`): one it is passing on comes first.
    /// What `from` gives is that of the feeder's end too, once it is
    /// closed and empty: the close, with the failure of what fed it. A
    /// receive that finds both empty then asks for nothing: what is sent
    /// into `from` later waits there for the next one, and the feeder
    /// is woken only by a wait (it parks on the channel, which asks).
    fn receive_relayed(
        &self,
        from: &Channel,
        passing: &AtomicBool,
        stopped: impl Fn() -> bool,
        wakes: &mut Wakes,
    ) -> Option<TryReceive> {
        // In address order, as a wait on several channels locks them.
        let (mut state, mut fed) = if std::ptr::from_ref(self) < std::ptr::from_ref(from) {
            let state = self.state.lock();
            (state, from.state.lock())
        } else {
            let fed = from.state.lock();
            (self.state.lock(), fed)
        };
        (!stopped()).then(|| state.receive_relayed(&mut fed, passing, wakes))
    }

    /// Close the channel. Every parked sender and receiver is woken
    /// with [`Outcome::Closed`]; buffered values stay to be received.
    /// `false` when the channel was closed already: the first close
    /// stands.
    pub fn close(&self, close: Close, wake: &dyn Wake) -> bool {
        let mut wakes = Wakes::default();
        let closed = self.state.lock().close(close, &mut wakes);
        wakes.send(wake);
        closed
    }

    /// Close the channel after one more value, `last`: a parked receiver
    /// takes it, or it goes in after the values the buffer holds, past
    /// the channel's capacity if need be (a stream cut short ends with
    /// what says so). `false` when the channel was closed already: the
    /// first close stands, and `last` is dropped.
    #[cfg(feature = "postgres")]
    pub(crate) fn close_after(&self, last: Value, close: Close, wake: &dyn Wake) -> bool {
        let mut wakes = Wakes::default();
        let closed = self.state.lock().close_after(last, close, &mut wakes);
        wakes.send(wake);
        closed
    }

    /// The channel is the output of something that is to stop when
    /// nobody reads the output any more: `stop` tells it to, with `true`
    /// when a reader cut the channel ([`Channel::abandon`]) and `false`
    /// when its readers let it go. Where the channel is dropped, `let_go`
    /// is done at once and `stop` is deferred. `let_go` takes no lock
    /// that is held where a channel is dropped, and gives the channels
    /// that feed the feeder that it held last, which are let go of with
    /// it (none after its first call). Set once, when the channel is made.
    pub fn stop_feeder_with(
        &self,
        let_go: impl Fn() -> Vec<Arc<Channel>> + Send + Sync + 'static,
        stop: impl Fn(bool) + Send + Sync + 'static,
    ) {
        let _ = self.on_let_go.set(Box::new(let_go));
        let _ = self.on_abandon.set(Box::new(stop));
    }

    /// What is done at once where the channel is let go of with the
    /// stream it feeds (`Channel::let_go_of_feeders`), or dropped, for a
    /// channel whose feeder has no stop of its own here: the channel that
    /// the function of `stream.from_fn` sends into, and the stream of
    /// `postgres.stream`. Set once, when the channel is made.
    pub(crate) fn let_go_with(&self, let_go: impl Fn() + Send + Sync + 'static) {
        let _ = self.on_let_go.set(Box::new(move || {
            let_go();
            Vec::new()
        }));
    }

    /// Every reader has let the channel go: what its feeder does at once
    /// (`Channel::stop_feeder_with`), and so for each channel that feeds
    /// it and that nobody else holds, up the chain, in one pass. The
    /// feeder lets go of its hold of them here, so they are let go of now,
    /// as the channel is, and their stops follow. (A stage holds its
    /// inputs until it has stopped: let go of only then, a failure up the
    /// chain stayed unread for as long as the stop waited.) A channel that
    /// somebody else holds is left to them, whole.
    fn let_go_of_feeders(&self) {
        let Some(let_go) = self.on_let_go.get() else {
            return;
        };
        let mut feeding = let_go();
        while let Some(input) = feeding.pop() {
            if let Some(let_go) = input.on_let_go.get() {
                feeding.extend(let_go());
            }
            // (Where this was the last holder of `input`, its drop finds
            // it let go of already.)
        }
    }

    /// The reader of the channel reads no more. If the channel is the
    /// output of a feeder ([`Channel::stop_feeder_with`]), the feeder is
    /// told to stop, and the channel is closed; any other channel is left
    /// as it is, for its other readers. The stop comes first: it takes
    /// hold of what it cuts with it before the close wakes the feeder,
    /// which lets go of that then. (A stage's stop closes its output
    /// itself once it holds them: `stage_on`.)
    pub fn abandon(&self, wake: &dyn Wake) {
        if let Some(stop) = self.on_abandon.get() {
            stop(true);
            self.close(Close::default(), wake);
        }
    }

    pub fn is_closed(&self) -> bool {
        self.state.lock().closed.is_some()
    }

    /// A reader of the channel reads it to the end: its feeder may fill
    /// the buffer without waiting to be asked for each value, until
    /// every such reader has ended or stopped ([`Channel::undrain`]).
    /// The first of them drains what feeds the channel, for a channel
    /// that a feeder set up with [`Channel::drain_feeder_with`].
    pub fn drain(&self, wake: &dyn Wake) {
        let mut wakes = Wakes::default();
        {
            let mut state = self.state.lock();
            state.drainers += 1;
            if state.drainers > 1 {
                return;
            }
            if state.demand().is_some() {
                state.wake_feeders(&mut wakes);
            }
        }
        wakes.send(wake);
        if let Some((_, drain)) = self.on_drain.get() {
            drain(wake);
        }
    }

    /// A reader that drains the channel stopped before its end: it asks
    /// for nothing more. When it was the last, the feeder goes back to
    /// waiting to be asked for each value, and so does what feeds it.
    /// (Asking less wakes nobody.)
    pub(crate) fn undrain(&self) {
        {
            let mut state = self.state.lock();
            if state.drainers == 0 {
                return;
            }
            state.drainers -= 1;
            if state.drainers > 0 {
                return;
            }
        }
        if let Some((undrain, _)) = self.on_drain.get() {
            undrain();
        }
    }

    /// The channel is the output of something that reads its own
    /// inputs to the end while a reader reads the channel to the end:
    /// `drain` drains them, and `undrain` drains them no more. Set once,
    /// when the channel is made.
    pub fn drain_feeder_with(
        &self,
        drain: impl Fn(&dyn Wake) + Send + Sync + 'static,
        undrain: impl Fn() + Send + Sync + 'static,
    ) {
        let _ = self.on_drain.set((Box::new(undrain), Box::new(drain)));
    }

    /// Whether a reader of the channel reads it to the end.
    pub fn is_draining(&self) -> bool {
        self.state.lock().drainers > 0
    }

    /// Whether a feeder may take a value for the channel's reader now:
    /// a reader asks, or the buffer has room, and the channel is open.
    /// (A wait on [`Arm::Demand`](super::Arm) waits for it.)
    pub fn is_asked(&self) -> bool {
        matches!(self.state.lock().demand(), Some(Outcome::Asked))
    }

    /// The number of buffered values.
    pub fn len(&self) -> usize {
        self.state.lock().buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// How many open waits are parked here, as (receivers, senders).
    pub fn waiting(&self) -> (usize, usize) {
        let state = self.state.lock();
        let open = |queue: &VecDeque<Waiter>| queue.iter().filter(|w| w.token.is_waiting()).count();
        (open(&state.recvq), open(&state.sendq))
    }

    /// How many values the buffer has room for without growing: what
    /// the channel's memory holds for values, whatever its capacity.
    #[cfg(test)]
    pub(super) fn buffer_room(&self) -> usize {
        self.state.lock().buf.capacity()
    }

    /// How many feeders wait here to be asked for a value.
    #[cfg(test)]
    pub(crate) fn feeders(&self) -> usize {
        self.state.lock().demandq.len()
    }

    /// The length of the two queues, with waiters whose wait has ended
    /// and that nobody has taken off yet.
    #[cfg(test)]
    pub(super) fn queued(&self) -> (usize, usize) {
        let state = self.state.lock();
        (state.recvq.len(), state.sendq.len())
    }

    /// The wait of `token` has ended otherwise than by an operation on
    /// this channel (its task was cancelled or dropped, its deadline
    /// passed, another arm of its select was completed): its waiters
    /// here are of no use any more.
    ///
    /// On short queues they are taken off at once. On long ones that
    /// would cost the length of the queue each time, so they stay,
    /// where every operation passes over them, and are swept out
    /// together once they are half of what is queued: leaving a queue
    /// costs a constant on average, however many wait.
    pub(super) fn forget(&self, token: &Arc<Token>) {
        /// Up to this many waiters, a queue is searched.
        const SHORT: usize = 32;
        let mut state = self.state.lock();
        let queued = state.recvq.len() + state.sendq.len() + state.demandq.len();
        if queued <= SHORT {
            state.recvq.retain(|waiter| !waiter.is(token));
            state.sendq.retain(|waiter| !waiter.is(token));
            state.demandq.retain(|waiter| !waiter.is(token));
            return;
        }
        state.stale += 1;
        if state.stale * 2 >= queued {
            state.recvq.retain(|waiter| waiter.token.is_waiting());
            state.sendq.retain(|waiter| waiter.token.is_waiting());
            state.demandq.retain(|waiter| waiter.token.is_waiting());
            state.stale = 0;
        }
    }
}
