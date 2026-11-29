//! What a task waits for, and the park that starts the wait.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Weak};
use std::time::Duration;

use super::cell::Completion;
use super::channel::{Channel, Own, OwnHolds, State, TryReceive, TrySend};
use super::queue::{Waiter, Wakes};
use super::timer::{Timer, TimerId};
use super::token::{Fired, Outcome, Resumed, TaskId, Token, Wake, is_set};
use crate::value::Value;

/// One thing a wait can end on.
pub(crate) enum Arm {
    /// A value from the channel, or its close.
    Recv(Arc<Channel>),
    /// The channel takes the value, or is closed.
    Send(Arc<Channel>, Value),
    /// The cell is complete.
    Cell(Arc<dyn Completion>),
    /// The channel asks for a value: a reader waits for one or looked
    /// for one, or its buffer has room; or it is closed. What feeds
    /// the channel waits so before it takes anything to feed it with.
    /// It takes nothing from the channel: the wait of a task that
    /// takes nothing new is refused it, as a receive. The stage's own
    /// output, with its hold counted ([`Own`]) until the task is queued.
    Demand(Arc<Channel>, Option<Own>),
}

impl Arm {
    /// What the task is queued on, and the value of a send.
    fn split(self) -> (Source, Option<Value>) {
        match self {
            Arm::Recv(channel) => (Source::Recv(channel), None),
            Arm::Send(channel, value) => (Source::Send(channel), Some(value)),
            Arm::Cell(cell) => (Source::Cell(cell), None),
            Arm::Demand(channel, own) => {
                let ends = channel.closes_by_timer() || channel.fed_from_outside();
                let holds = own.as_ref().map(Own::holds);
                (Source::Demand(Arc::downgrade(&channel), holds, ends), None)
            }
        }
    }

    /// A count of a stage's hold of its output, to be kept until the
    /// wait has begun. (The arm keeps its own until it is split: the
    /// source it gives counts its looks at the output where the stage
    /// does.)
    fn take_own(&mut self) -> Option<Own> {
        match self {
            Arm::Demand(_, own) => own.as_ref().map(Own::again),
            _ => None,
        }
    }
}

/// What a task waits for: the first arm that can be completed, or the
/// deadline if it comes first. A receive, a send or a join is a wait
/// with one arm; a `select` has several; a sleep has none and a
/// deadline. With no arm and no deadline the wait ends only by a
/// cancel.
pub(crate) struct Wait {
    pub arms: Vec<Arm>,
    /// A reading of the clock's monotonic time (see
    /// [`Timer::deadline_after`]).
    pub deadline: Option<Duration>,
    /// The arm that is tried first; the others follow in their order,
    /// around the end. A `select` picks it at random, so that of
    /// several arms that are ready none is always the one taken.
    pub first: usize,
    /// The cancel flag of the task that waits. Whoever cancels the
    /// task sets it first. From then on the task waits for nothing,
    /// and nobody completes an arm for it: a wait that is open ends
    /// only by the cancel, and one that begins is not queued
    /// ([`Park::Cancelled`]). And the task takes nothing new: of a
    /// wait that begins, a send that can be done at once is done (the
    /// task gives what it holds) and a cell that is complete is found
    /// so, but no receive is tried, whether or not a value is there.
    /// A wait that begins when the time of its task is over
    /// ([`Wait::task_deadline`]) is under the same rule.
    pub cancel: Option<Arc<AtomicBool>>,
    /// The time at which the task that waits is over (a reading like
    /// [`Wait::deadline`]): the task of a function that
    /// `task.deadline` runs has one. It ends the wait like the wait's
    /// own deadline, in the same claim of the same token, so the wait
    /// ends by an arm or by it and never by both; but the task does
    /// not go on then ([`Resumed::Expired`](super::Resumed)). The
    /// scheduler puts it on the waits of the task, like the cancel
    /// flag.
    pub task_deadline: Option<Duration>,
    /// `false` for the one wait that the deadline of its task does not
    /// end ([`Wait::unbounded`]).
    pub bounded: bool,
    /// `true` for a wait that a cancel of its task does not end
    /// ([`Wait::stays`]).
    pub(crate) stays: bool,
}

impl Wait {
    pub(crate) fn new(arms: Vec<Arm>) -> Wait {
        Wait {
            arms,
            deadline: None,
            first: 0,
            cancel: None,
            task_deadline: None,
            bounded: true,
            stays: false,
        }
    }

    /// A wait that a cancel of its task does not end, neither when it
    /// begins nor while it is open, and whose arms are completed for a
    /// cancelled task as for any: what it waits for is the end of tasks
    /// that the same cancel reaches, which end by it themselves. The
    /// frames that own tasks wait so (`task.join` and the calls like
    /// it, `task.deadline`): a stop that reaches the caller waits for
    /// every task it reaches below it, however deep, before the caller
    /// ends.
    pub(crate) fn stays(self) -> Wait {
        Wait {
            stays: true,
            ..self
        }
    }

    /// A wait that the deadline of its task does not end: what it
    /// waits for ends by that time itself. The wait of `task.deadline`
    /// for the task of its function is one: that task's time is no
    /// later than the caller's.
    pub(crate) fn unbounded(self) -> Wait {
        Wait {
            bounded: false,
            ..self
        }
    }

    /// The wait of a task whose time is over at `task_deadline`,
    /// unless the wait is [unbounded](Wait::unbounded).
    pub(crate) fn task_deadline(self, task_deadline: Option<Duration>) -> Wait {
        match self.bounded {
            true => Wait {
                task_deadline,
                ..self
            },
            false => self,
        }
    }

    pub(crate) fn deadline(self, deadline: Option<Duration>) -> Wait {
        Wait { deadline, ..self }
    }

    pub(crate) fn first(self, first: usize) -> Wait {
        Wait { first, ..self }
    }

    /// The wait of a task whose cancel flag is `cancel`, unless the
    /// wait [stays](Wait::stays).
    pub(crate) fn cancel(self, cancel: Option<Arc<AtomicBool>>) -> Wait {
        match self.stays {
            false => Wait { cancel, ..self },
            true => self,
        }
    }
}

/// An arm without its value: what a parked task is queued on.
#[derive(Clone)]
pub(crate) enum Source {
    Recv(Arc<Channel>),
    Send(Arc<Channel>),
    Cell(Arc<dyn Completion>),
    /// Held weakly: what feeds a channel and waits to be asked does not
    /// keep it. A stream's output that its readers have let go of is
    /// dropped while its stage waits so, and that stops the stage
    /// (`Channel`'s `Drop`). A wait on a channel that is gone ends as on
    /// a closed one. With the place where the stage counts its holds of
    /// the output, if it counts them: a look at the channel through the
    /// source after the wait has begun holds it counted, as the stage's
    /// own hold (`demanded`). And whether the channel ends by itself
    /// ([`Source::ends_by_itself`]), read when the arm is split, while the
    /// arm holds the channel: a channel says so from the time it is made,
    /// and the registry asks under its locks, where a counted look could
    /// wake a task that waits for the stage to let go, and so take a lock
    /// of the registry a second time.
    Demand(Weak<Channel>, Option<Arc<OwnHolds>>, bool),
}

/// `what` of the channel of a `Demand` source, if it is still there. Held
/// for the look as the stage holds its output: counted where the stage
/// counts its holds, and the count dropped after the channel. An uncounted
/// hold could be the last one when the stream's reader lets the output go
/// in that moment: the let-go would come after the reader had ended,
/// and a call that waits for the reader would ask who holds the stream
/// meanwhile, find it held, and take it for one handed on
/// (`OwnHolds::holders`).
pub(super) fn demanded<R>(
    channel: &Weak<Channel>,
    holds: Option<&Arc<OwnHolds>>,
    what: impl FnOnce(&Channel) -> R,
) -> Option<R> {
    let (channel, own) = match holds {
        Some(holds) => {
            let (channel, own) = holds.hold()?;
            (channel, Some(own))
        }
        None => (channel.upgrade()?, None),
    };
    let result = what(&channel);
    drop(channel);
    drop(own);
    Some(result)
}

impl Source {
    /// Whether this is a wait that ends without any task's doing: on a
    /// channel that a timer will close, or that something outside the
    /// program sends into (a stop signal).
    pub(crate) fn ends_by_itself(&self) -> bool {
        let ends = |channel: &Channel| channel.closes_by_timer() || channel.fed_from_outside();
        match self {
            Source::Recv(channel) | Source::Send(channel) => ends(channel),
            Source::Demand(_, _, by_itself) => *by_itself,
            Source::Cell(_) => false,
        }
    }

    /// The channel it is on; `None` for a cell, and for a channel that
    /// is gone. (For [`park`], which holds the counts of a stage's holds
    /// of its output until the wait has begun.)
    fn channel(&self) -> Option<Arc<Channel>> {
        match self {
            Source::Recv(channel) | Source::Send(channel) => Some(channel.clone()),
            Source::Demand(channel, ..) => channel.upgrade(),
            Source::Cell(_) => None,
        }
    }
}

/// The result of [`park`].
pub(crate) enum Park {
    /// The wait ended at once: the task goes on.
    Ready(Fired),
    /// The task is on the queues of its arms.
    Parked(Parked),
    /// The task's cancel flag was set when the wait began
    /// ([`Wait::cancel`]) and none of the arms that are tried then (a
    /// send, a cell) could be completed at once: nothing was taken or
    /// sent.
    Cancelled,
    /// The time of the task was over when the wait began
    /// ([`Wait::task_deadline`]) and none of the arms that are tried
    /// then (a send, a cell) could be completed at once: nothing was
    /// taken or sent.
    Expired,
}

/// Start the wait `wait` of `task`.
///
/// The arms are tried in their order, from [`Wait::first`] on, and the
/// first that can be completed now is completed: the wait is over. If none can and the
/// deadline has passed, the wait ends with [`Fired::Deadline`].
/// Otherwise the task is queued on every arm and in `timer`; see the
/// [module documentation](super) for what the scheduler does with the
/// [`Parked`].
///
/// When the task's cancel flag is set ([`Wait::cancel`]), or the time
/// of the task is over ([`Wait::task_deadline`]), the task takes
/// nothing new and waits for nothing: its receive and demand arms are
/// not tried
/// (`takes_nothing_new`, below), a send that can be done at once is
/// done and a cell that is complete is found so, and if none of those
/// ends the wait the task is not queued: [`Park::Cancelled`],
/// [`Park::Expired`]. The two differ in the name of the refusal only.
pub(crate) fn park(task: TaskId, wait: Wait, timer: &Arc<Timer>, wake: &dyn Wake) -> Park {
    let Wait {
        mut arms,
        deadline,
        first,
        cancel,
        task_deadline,
        bounded: _,
        stays,
    } = wait;
    // A stage's holds of its output stay counted until the wait has
    // begun: the channel is held below until then. (Dropped last.)
    let _owns: Vec<Own> = arms.iter_mut().filter_map(Arm::take_own).collect();
    // The clock is an embedder's code: it is not called under a lock.
    let now = (deadline.is_some() || task_deadline.is_some()).then(|| timer.now());
    let over = |at: Option<Duration>| at.is_some_and(|at| now.is_some_and(|now| now >= at));
    // (A test may have every deadline go through the timer.)
    let expired = over(deadline) && timer.ends_passed_deadlines_at_once();
    let task_expired = over(task_deadline);
    let times = Times {
        deadline,
        expired,
        task_deadline,
        task_expired,
    };
    // The usual wait: one send or one receive.
    if arms.len() == 1 && !matches!(arms[0], Arm::Cell(_)) {
        let arm = arms.pop().expect("one arm");
        return park_one(task, arm, times, cancel, timer, wake);
    }
    let mut payloads = Vec::with_capacity(arms.len());
    let mut sources = Vec::with_capacity(arms.len());
    for arm in arms {
        let (source, payload) = arm.split();
        sources.push(source);
        payloads.push(payload);
    }
    // All channels of the wait are locked together, in address order,
    // from the first look at an arm until the task is on every queue.
    // So while this task completes an arm no peer can find it on the
    // queue of another, and ending a wait never takes more than one
    // claim: that of the peer.
    // (Held here until the task is queued: a channel of a `Demand` arm
    // is not dropped meanwhile.) With them, the channel that the feeder
    // of a `Recv` arm's channel relays (`stream.from_fn`): the look at
    // the arm takes from there as `Channel::try_receive` does, so what
    // the function of `stream.from_fn` has sent is ready for the wait
    // as for a read that does not wait.
    let mut channels: Vec<Arc<Channel>> = sources.iter().filter_map(Source::channel).collect();
    let relayed: Vec<Arc<Channel>> = sources
        .iter()
        .filter_map(|source| match source {
            Source::Recv(channel) => channel.relay().map(|(from, _)| from.clone()),
            _ => None,
        })
        .collect();
    channels.extend(relayed);
    channels.sort_by_key(Arc::as_ptr);
    channels.dedup_by(|a, b| Arc::ptr_eq(a, b));
    let lock_of = |channel: &Arc<Channel>| {
        channels
            .binary_search_by_key(&Arc::as_ptr(channel), Arc::as_ptr)
            .expect("every channel of the wait is locked")
    };
    let mut states: Vec<_> = channels.iter().map(|c| c.state.lock()).collect();

    // Read under the locks: an operation on one of the channels that
    // comes after this look finds the task on the queue, with its
    // flag, or not there at all.
    let cancelled = is_set(&cancel);
    let no_takes = takes_nothing_new(cancelled, task_expired);

    let mut wakes = Wakes::default();
    let mut ready = None;
    let count = sources.len();
    for arm in (0..count).map(|i| (first + i) % count) {
        let source = &sources[arm];
        let outcome = match source {
            Source::Recv(_) | Source::Demand(..) if no_takes => None,
            Source::Demand(channel, ..) => match channel.upgrade() {
                Some(channel) => states[lock_of(&channel)].demand(),
                None => Some(Outcome::Closed(super::channel::Close::default())),
            },
            Source::Recv(channel) => {
                let taken = match channel.relay() {
                    Some((from, passing)) => {
                        let (state, fed) = two_states(&mut states, lock_of(channel), lock_of(from));
                        match state.receive_relayed(fed, passing, &mut wakes) {
                            // Nothing to take: the look asks the feeder
                            // for a value, as a receive does, so that it
                            // goes on while the wait is parked.
                            TryReceive::Empty => state.receive(&mut wakes),
                            taken => taken,
                        }
                    }
                    None => states[lock_of(channel)].receive(&mut wakes),
                };
                match taken {
                    TryReceive::Value(value) => Some(Outcome::Received(value)),
                    TryReceive::Closed(close) => Some(Outcome::Closed(close)),
                    TryReceive::Empty => None,
                }
            }
            Source::Send(channel) => {
                let value = payloads[arm].take().expect("a send arm has its value");
                match states[lock_of(channel)].send(value, &mut wakes) {
                    TrySend::Sent => Some(Outcome::Sent),
                    TrySend::Closed(close) => Some(Outcome::Closed(close)),
                    TrySend::Full(value) => {
                        payloads[arm] = Some(value);
                        None
                    }
                }
            }
            Source::Cell(cell) => cell.is_done().then_some(Outcome::Done),
        };
        if let Some(outcome) = outcome {
            ready = Some(Fired::Arm(arm, outcome));
            break;
        }
    }
    if ready.is_none() && cancelled {
        return Park::Cancelled;
    }
    if ready.is_none() && task_expired {
        return Park::Expired;
    }
    if ready.is_none() && expired {
        ready = Some(Fired::Deadline);
    }
    if let Some(fired) = ready {
        drop(states);
        wakes.send(wake);
        return Park::Ready(fired);
    }

    let token = Token::new(task, cancel, stays);
    for (arm, source) in sources.iter().enumerate() {
        let waiter = Waiter {
            token: token.clone(),
            arm,
            payload: payloads[arm].take(),
        };
        match source {
            Source::Recv(channel) => states[lock_of(channel)].recvq.push_back(waiter),
            Source::Send(channel) => states[lock_of(channel)].sendq.push_back(waiter),
            // (Held in `channels`: there.)
            Source::Demand(channel, ..) => {
                if let Some(channel) = channel.upgrade() {
                    states[lock_of(&channel)].demandq.push_back(waiter);
                }
            }
            Source::Cell(_) => {}
        }
    }
    drop(states);
    // From here a peer may end the wait at any moment. A cell that was
    // completed since the look above ends it here; the token is not
    // parked yet, so this task does not reach `wakes`.
    for (arm, source) in sources.iter().enumerate() {
        if let Source::Cell(cell) = source {
            let waiter = Waiter {
                token: token.clone(),
                arm,
                payload: None,
            };
            cell.enqueue(waiter, &mut wakes);
        }
    }
    // A receive that found its channel empty asked for a value: the
    // feeder that waited to be asked goes on.
    wakes.send(wake);
    let timer = times.arm(timer, &token);
    Park::Parked(Parked {
        token,
        sources,
        timer,
    })
}

/// The states of two different channels of a wait, locked together
/// ([`park`]): `one` and `other` are their places in `states`.
fn two_states<T: std::ops::DerefMut<Target = State>>(
    states: &mut [T],
    one: usize,
    other: usize,
) -> (&mut State, &mut State) {
    assert_ne!(one, other, "a channel relays another one");
    if one < other {
        let (low, high) = states.split_at_mut(other);
        (&mut low[one], &mut high[0])
    } else {
        let (low, high) = states.split_at_mut(one);
        (&mut high[0], &mut low[other])
    }
}

/// Whether the task of a wait that begins takes nothing new: its
/// receive arms are not tried then. That holds for a task that was
/// cancelled (`cancelled`: its flag is set) and for one whose time is
/// over (`task_expired`). This is the one condition;
/// `Vm::takes_nothing_new` is the same one for the operations that
/// look before they wait.
fn takes_nothing_new(cancelled: bool, task_expired: bool) -> bool {
    cancelled || task_expired
}

/// The two times that can end a wait, and whether each had come when
/// the wait began.
#[derive(Copy, Clone)]
struct Times {
    deadline: Option<Duration>,
    expired: bool,
    task_deadline: Option<Duration>,
    task_expired: bool,
}

impl Times {
    /// Put the wait of `token` in the timer: one entry, at the earlier
    /// of the two times, which says whose time it is. When both are
    /// the same reading it is the task's.
    fn arm(self, timer: &Arc<Timer>, token: &Arc<Token>) -> Option<(Arc<Timer>, TimerId)> {
        let id = match (self.deadline, self.task_deadline) {
            (Some(own), Some(task)) if own < task => timer.fire_at(own, token.clone()),
            (_, Some(task)) => timer.expire_at(task, token.clone()),
            (Some(own), None) => timer.fire_at(own, token.clone()),
            (None, None) => return None,
        };
        Some((timer.clone(), id))
    }
}

/// [`park`] for a wait whose one arm is on a channel: the same steps,
/// with one lock and nothing to sort.
fn park_one(
    task: TaskId,
    arm: Arm,
    times: Times,
    cancel: Option<Arc<AtomicBool>>,
    timer: &Arc<Timer>,
    wake: &dyn Wake,
) -> Park {
    let Times {
        expired,
        task_expired,
        ..
    } = times;
    let mut wakes = Wakes::default();
    let (source, token) = match arm.split() {
        // A receive, or a wait to be asked: the two take nothing that
        // is sent, so a task that takes nothing new is refused both.
        (source @ (Source::Recv(_) | Source::Demand(..)), _) => {
            // A channel that is gone (the readers of a stream's output
            // have let it go) ends the wait as a closed one.
            let Some(channel) = source.channel() else {
                return Park::Ready(Fired::Arm(
                    0,
                    Outcome::Closed(super::channel::Close::default()),
                ));
            };
            let mut state = channel.state.lock();
            let cancelled = is_set(&cancel);
            let outcome = match takes_nothing_new(cancelled, task_expired) {
                true => None,
                false if matches!(source, Source::Demand(..)) => state.demand(),
                false => match state.receive(&mut wakes) {
                    TryReceive::Value(value) => Some(Outcome::Received(value)),
                    TryReceive::Closed(close) => Some(Outcome::Closed(close)),
                    TryReceive::Empty => None,
                },
            };
            let ready = match outcome {
                Some(outcome) => Some(Fired::Arm(0, outcome)),
                None if cancelled => return Park::Cancelled,
                None if task_expired => return Park::Expired,
                None => expired.then_some(Fired::Deadline),
            };
            if let Some(fired) = ready {
                drop(state);
                wakes.send(wake);
                return Park::Ready(fired);
            }
            let token = Token::new(task, cancel, false);
            let queue = match source {
                Source::Demand(..) => &mut state.demandq,
                _ => &mut state.recvq,
            };
            queue.push_back(Waiter {
                token: token.clone(),
                arm: 0,
                payload: None,
            });
            drop(state);
            (source, token)
        }
        (Source::Send(channel), Some(value)) => {
            let mut state = channel.state.lock();
            let cancelled = is_set(&cancel);
            let (outcome, value) = match state.send(value, &mut wakes) {
                TrySend::Sent => (Some(Outcome::Sent), None),
                TrySend::Closed(close) => (Some(Outcome::Closed(close)), None),
                TrySend::Full(value) => (None, Some(value)),
            };
            let ready = match outcome {
                Some(outcome) => Some(Fired::Arm(0, outcome)),
                None if cancelled => return Park::Cancelled,
                None if task_expired => return Park::Expired,
                None => expired.then_some(Fired::Deadline),
            };
            if let Some(fired) = ready {
                drop(state);
                wakes.send(wake);
                return Park::Ready(fired);
            }
            let token = Token::new(task, cancel, false);
            state.sendq.push_back(Waiter {
                token: token.clone(),
                arm: 0,
                payload: value,
            });
            drop(state);
            (Source::Send(channel), token)
        }
        _ => unreachable!("the one arm is on a channel"),
    };
    // A receive that found its channel empty asked for a value: the
    // feeder that waited to be asked goes on.
    wakes.send(wake);
    let timer = times.arm(timer, &token);
    Park::Parked(Parked {
        token,
        sources: vec![source],
        timer,
    })
}

/// A task's place on the queues of its wait. The task owns it while it
/// waits; dropping it takes the task off every queue and out of the
/// timer.
pub(crate) struct Parked {
    token: Arc<Token>,
    sources: Vec<Source>,
    timer: Option<(Arc<Timer>, TimerId)>,
}

impl Parked {
    /// The wait's token: what a cancel of the task needs
    /// ([`Token::cancel`]).
    pub(crate) fn token(&self) -> &Arc<Token> {
        &self.token
    }

    /// What the task is queued on, in the order of the wait's arms.
    pub(crate) fn sources(&self) -> &[Source] {
        &self.sources
    }

    /// The wait's deadline.
    pub(crate) fn deadline(&self) -> Option<Duration> {
        self.timer.as_ref().map(|(_, id)| id.deadline())
    }

    /// How the wait ended. While it is still open the `Parked` comes
    /// back.
    pub(crate) fn finish(self) -> Result<Resumed, Parked> {
        match self.token.take() {
            Some(resumed) => Ok(resumed),
            None => Err(self),
        }
    }
}

impl Drop for Parked {
    fn drop(&mut self) {
        // A task that is dropped while it waits takes nothing more.
        self.token.abandon();
        // The queue of the arm that ended the wait has let go of the
        // token already: for a wait with one arm that is all.
        let ended_by = self.token.ended_by();
        for (arm, source) in self.sources.iter().enumerate() {
            if ended_by == Some(arm) {
                continue;
            }
            match source {
                Source::Recv(channel) | Source::Send(channel) => channel.forget(&self.token),
                // (Outside the registry's locks: a counted look may wake a
                // task, through the stage's released cell.)
                Source::Demand(channel, holds, _) => {
                    let _ = demanded(channel, holds.as_ref(), |channel| {
                        channel.forget(&self.token)
                    });
                }
                Source::Cell(cell) => cell.forget(&self.token),
            }
        }
        if let Some((timer, id)) = self.timer.take() {
            timer.disarm(id);
        }
    }
}
