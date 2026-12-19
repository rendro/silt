//! The concurrency core against the scheduler double: every step of a
//! test is one call, so each interleaving is written down and nothing
//! depends on time or on threads (but for the last test, which only
//! counts).

use std::sync::Arc;
use std::time::Duration;

use super::double::Double;
use super::*;
use crate::value::Value;
use crate::vm::VmError;

const MS: Duration = Duration::from_millis(1);

fn recv(channel: &Arc<Channel>) -> Wait {
    Wait::new(vec![Arm::Recv(channel.clone())])
}

fn send(channel: &Arc<Channel>, value: i64) -> Wait {
    Wait::new(vec![Arm::Send(channel.clone(), Value::Int(value))])
}

fn demand(channel: &Arc<Channel>) -> Wait {
    Wait::new(vec![Arm::Demand(channel.clone(), None)])
}

/// The arm and the value of a completed receive.
fn received(fired: Fired) -> (usize, i64) {
    match fired {
        Fired::Arm(arm, Outcome::Received(Value::Int(value))) => (arm, value),
        other => panic!("expected a received value, got {other:?}"),
    }
}

fn resumed(double: &Double, task: u64) -> Fired {
    match double.resume(task) {
        Resumed::Fired(fired) => fired,
        Resumed::Cancelled => panic!("task {task} was cancelled"),
        Resumed::Expired => panic!("the time of task {task} was over"),
    }
}

fn try_value(channel: &Channel, double: &Double) -> Option<i64> {
    match channel.try_receive(double) {
        TryReceive::Value(Value::Int(value)) => Some(value),
        TryReceive::Empty => None,
        other => panic!("expected a value or empty, got {other:?}"),
    }
}

// ── Rendezvous ──────────────────────────────────────────────────────

#[test]
fn rendezvous_send_completes_a_parked_receive() {
    let d = Double::new();
    let ch = Channel::new(0, 0);
    assert!(d.block(1, recv(&ch)).is_none());
    assert_eq!(ch.waiting(), (1, 0));

    let sent = d.block(2, send(&ch, 7)).expect("a receiver is parked");
    assert!(matches!(sent, Fired::Arm(0, Outcome::Sent)));
    assert_eq!(d.woken(), [1]);
    assert_eq!(received(resumed(&d, 1)), (0, 7));
    assert_eq!(ch.queued(), (0, 0));
}

#[test]
fn rendezvous_receive_completes_a_parked_send() {
    let d = Double::new();
    let ch = Channel::new(0, 0);
    assert!(d.block(1, send(&ch, 7)).is_none());
    assert_eq!(ch.waiting(), (0, 1));
    // A parked sender is no receiver: a second send finds nobody.
    assert!(matches!(
        ch.try_send(Value::Int(8), &d),
        TrySend::Full(Value::Int(8))
    ));

    let got = d.block(2, recv(&ch)).expect("a sender is parked");
    assert_eq!(received(got), (0, 7));
    assert_eq!(d.woken(), [1]);
    assert!(matches!(resumed(&d, 1), Fired::Arm(0, Outcome::Sent)));
}

#[test]
fn try_receive_takes_the_value_of_a_parked_rendezvous_sender() {
    let d = Double::new();
    let ch = Channel::new(0, 0);
    assert!(d.block(1, send(&ch, 7)).is_none());
    assert_eq!(try_value(&ch, &d), Some(7));
    assert_eq!(d.woken(), [1]);
    assert_eq!(try_value(&ch, &d), None);
}

#[test]
fn one_receive_completes_one_rendezvous_send() {
    let d = Double::new();
    let ch = Channel::new(0, 0);
    assert!(d.block(1, send(&ch, 10)).is_none());
    assert!(d.block(2, send(&ch, 20)).is_none());

    assert_eq!(try_value(&ch, &d), Some(10));
    assert_eq!(d.woken(), [1]);
    assert!(d.is_parked(2));

    assert_eq!(try_value(&ch, &d), Some(20));
    assert_eq!(d.woken(), [2]);
}

#[test]
fn try_send_without_receiver_on_rendezvous_is_full() {
    let d = Double::new();
    let ch = Channel::new(0, 0);
    assert!(matches!(ch.try_send(Value::Int(1), &d), TrySend::Full(_)));
    assert!(ch.is_empty());
}

// ── Buffered ────────────────────────────────────────────────────────

#[test]
fn buffer_keeps_order_and_a_receive_admits_one_parked_sender() {
    let d = Double::new();
    let ch = Channel::new(0, 2);
    assert!(matches!(ch.try_send(Value::Int(1), &d), TrySend::Sent));
    assert!(matches!(ch.try_send(Value::Int(2), &d), TrySend::Sent));
    assert!(matches!(ch.try_send(Value::Int(3), &d), TrySend::Full(_)));
    assert!(d.block(1, send(&ch, 3)).is_none());
    assert!(d.block(2, send(&ch, 4)).is_none());

    assert_eq!(try_value(&ch, &d), Some(1));
    assert_eq!(d.woken(), [1]);
    assert_eq!(ch.len(), 2);
    assert!(d.is_parked(2));

    assert_eq!(try_value(&ch, &d), Some(2));
    assert_eq!(d.woken(), [2]);
    assert_eq!(try_value(&ch, &d), Some(3));
    assert_eq!(try_value(&ch, &d), Some(4));
    assert_eq!(try_value(&ch, &d), None);
    assert!(d.woken().is_empty());
}

#[test]
fn a_send_hands_its_value_to_a_parked_receiver_not_to_the_buffer() {
    let d = Double::new();
    let ch = Channel::new(0, 1);
    assert!(d.block(1, recv(&ch)).is_none());
    assert!(d.block(2, recv(&ch)).is_none());

    assert!(matches!(ch.try_send(Value::Int(5), &d), TrySend::Sent));
    assert!(ch.is_empty());
    assert_eq!(d.woken(), [1]);
    assert_eq!(received(resumed(&d, 1)), (0, 5));
    assert!(d.is_parked(2));
}

// ── Select ──────────────────────────────────────────────────────────

fn select_recv(a: &Arc<Channel>, b: &Arc<Channel>) -> Wait {
    Wait::new(vec![Arm::Recv(a.clone()), Arm::Recv(b.clone())])
}

#[test]
fn a_select_on_two_rendezvous_channels_completes_one_send() {
    let d = Double::new();
    let (a, b) = (Channel::new(0, 0), Channel::new(1, 0));
    assert!(d.block(1, select_recv(&a, &b)).is_none());
    assert_eq!((a.waiting(), b.waiting()), ((1, 0), (1, 0)));

    assert!(d.block(2, send(&a, 1)).is_some());
    // The select has its value: it is no receiver on `b` any more.
    assert_eq!(b.waiting(), (0, 0));
    assert!(d.block(3, send(&b, 2)).is_none());
    assert_eq!(d.woken(), [1]);

    assert_eq!(received(resumed(&d, 1)), (0, 1));
    // Back from its wait, the select is off the other queue.
    assert_eq!(b.queued(), (0, 1));
    assert_eq!(try_value(&b, &d), Some(2));
    assert_eq!(d.woken(), [3]);
}

#[test]
fn a_select_completes_its_first_ready_arm_only() {
    let d = Double::new();
    let (a, b) = (Channel::new(0, 1), Channel::new(1, 1));
    assert!(matches!(a.try_send(Value::Int(1), &d), TrySend::Sent));
    assert!(matches!(b.try_send(Value::Int(2), &d), TrySend::Sent));

    let fired = d.block(1, select_recv(&a, &b)).expect("both are ready");
    assert_eq!(received(fired), (0, 1));
    assert_eq!((a.len(), b.len()), (0, 1));
    let fired = d.block(1, select_recv(&a, &b)).expect("b is ready");
    assert_eq!(received(fired), (1, 2));
}

#[test]
fn a_send_passes_over_a_select_that_another_arm_completed() {
    let d = Double::new();
    let (a, b) = (Channel::new(0, 0), Channel::new(1, 0));
    assert!(d.block(1, select_recv(&a, &b)).is_none());
    assert!(d.block(2, recv(&b)).is_none());

    assert!(d.block(3, send(&a, 1)).is_some());
    // Task 1 is still first on `b`, with its wait over.
    assert_eq!(b.queued(), (2, 0));
    assert!(d.block(3, send(&b, 2)).is_some());
    assert_eq!(d.woken(), [1, 2]);
    assert_eq!(received(resumed(&d, 1)), (0, 1));
    assert_eq!(received(resumed(&d, 2)), (0, 2));
}

#[test]
fn the_send_and_the_receive_arm_of_one_select_do_not_meet() {
    let d = Double::new();
    let a = Channel::new(0, 0);
    let both = Wait::new(vec![
        Arm::Send(a.clone(), Value::Int(1)),
        Arm::Recv(a.clone()),
    ]);
    assert!(d.block(1, both).is_none());
    assert_eq!(a.waiting(), (1, 1));

    assert_eq!(received(d.block(2, recv(&a)).expect("a sender")), (0, 1));
    assert_eq!(d.woken(), [1]);
    assert!(matches!(resumed(&d, 1), Fired::Arm(0, Outcome::Sent)));
    assert_eq!(a.queued(), (0, 0));
}

#[test]
fn two_selects_that_cross_complete_one_arm_each() {
    let d = Double::new();
    let (a, b) = (Channel::new(0, 0), Channel::new(1, 0));
    let first = Wait::new(vec![
        Arm::Send(a.clone(), Value::Int(1)),
        Arm::Recv(b.clone()),
    ]);
    let second = Wait::new(vec![
        Arm::Send(b.clone(), Value::Int(2)),
        Arm::Recv(a.clone()),
    ]);
    assert!(d.block(1, first).is_none());

    // The send on `b` comes first in the second select, and task 1
    // receives there: that arm is completed and the other is not.
    let fired = d.block(2, second).expect("task 1 receives on b");
    assert!(matches!(fired, Fired::Arm(0, Outcome::Sent)));
    assert_eq!(d.woken(), [1]);
    assert_eq!(received(resumed(&d, 1)), (1, 2));
    // Task 1's value was never sent.
    assert_eq!((a.queued(), b.queued()), ((0, 0), (0, 0)));
    assert_eq!(try_value(&a, &d), None);
}

#[test]
fn a_select_on_one_channel_twice_is_completed_once() {
    let d = Double::new();
    let a = Channel::new(0, 0);
    assert!(d.block(1, select_recv(&a, &a)).is_none());
    assert_eq!(a.waiting(), (2, 0));
    assert!(d.block(2, send(&a, 1)).is_some());
    assert!(d.block(3, send(&a, 2)).is_none());
    assert_eq!(d.woken(), [1]);
    assert_eq!(received(resumed(&d, 1)), (0, 1));
}

// ── Close ───────────────────────────────────────────────────────────

fn closed(fired: Fired) -> (usize, Close) {
    match fired {
        Fired::Arm(arm, Outcome::Closed(close)) => (arm, close),
        other => panic!("expected a close, got {other:?}"),
    }
}

#[test]
fn close_wakes_every_parked_receiver() {
    let d = Double::new();
    let ch = Channel::new(0, 0);
    assert!(d.block(1, recv(&ch)).is_none());
    assert!(d.block(2, recv(&ch)).is_none());

    assert!(ch.close(Close::default(), &d));
    assert_eq!(d.woken(), [1, 2]);
    assert!(closed(resumed(&d, 1)).1.failure.is_none());
    assert_eq!(closed(resumed(&d, 2)).0, 0);
    assert!(ch.is_closed());

    // Closed is what everybody finds from now on.
    assert!(matches!(ch.try_receive(&d), TryReceive::Closed(_)));
    assert!(matches!(ch.try_send(Value::Int(1), &d), TrySend::Closed(_)));
    closed(d.block(3, recv(&ch)).expect("closed"));
    closed(d.block(3, send(&ch, 1)).expect("closed"));
    assert!(!ch.close(Close::default(), &d));
    assert!(d.woken().is_empty());
}

#[test]
fn close_wakes_parked_senders_and_their_values_are_not_sent() {
    let d = Double::new();
    let ch = Channel::new(0, 0);
    assert!(d.block(1, send(&ch, 1)).is_none());
    assert!(d.block(2, send(&ch, 2)).is_none());

    assert!(ch.close(Close::default(), &d));
    assert_eq!(d.woken(), [1, 2]);
    closed(resumed(&d, 1));
    closed(resumed(&d, 2));
    assert!(matches!(ch.try_receive(&d), TryReceive::Closed(_)));
}

#[test]
fn buffered_values_are_received_after_the_close() {
    let d = Double::new();
    let ch = Channel::new(0, 2);
    assert!(matches!(ch.try_send(Value::Int(1), &d), TrySend::Sent));
    assert!(matches!(ch.try_send(Value::Int(2), &d), TrySend::Sent));
    assert!(d.block(1, send(&ch, 3)).is_none());

    assert!(ch.close(Close::default(), &d));
    assert_eq!(d.woken(), [1]);
    closed(resumed(&d, 1));
    assert_eq!(received(d.block(2, recv(&ch)).expect("buffered")), (0, 1));
    assert_eq!(try_value(&ch, &d), Some(2));
    assert!(matches!(ch.try_receive(&d), TryReceive::Closed(_)));
}

#[test]
fn a_close_carries_its_failure_to_every_receiver_and_the_first_close_stands() {
    let d = Double::new();
    let ch = Channel::new(0, 0);
    assert!(d.block(1, recv(&ch)).is_none());

    let failure = Some(Arc::new(VmError::new("division by zero".into())));
    assert!(ch.close(
        Close {
            failure,
            stage: None
        },
        &d
    ));
    assert!(!ch.close(Close::default(), &d));

    let message = |close: Close| close.failure.expect("a failure").message.clone();
    assert_eq!(message(closed(resumed(&d, 1)).1), "division by zero");
    let TryReceive::Closed(close) = ch.try_receive(&d) else {
        panic!("closed");
    };
    assert_eq!(message(close), "division by zero");
}

#[test]
fn closing_both_channels_of_a_select_wakes_it_once() {
    let d = Double::new();
    let (a, b) = (Channel::new(0, 0), Channel::new(1, 0));
    assert!(d.block(1, select_recv(&a, &b)).is_none());
    assert!(b.close(Close::default(), &d));
    assert!(a.close(Close::default(), &d));
    assert_eq!(d.woken(), [1]);
    assert_eq!(closed(resumed(&d, 1)).0, 1);
}

// ── Cancel ──────────────────────────────────────────────────────────

#[test]
fn a_cancelled_receiver_takes_no_value() {
    let d = Double::new();
    let (rendezvous, buffered) = (Channel::new(0, 0), Channel::new(1, 1));
    assert!(d.block(1, recv(&rendezvous)).is_none());
    assert!(d.block(2, recv(&buffered)).is_none());
    assert!(d.cancel(1));
    assert!(d.cancel(2));
    assert_eq!(d.woken(), [1, 2]);

    // Before either task has run again: nobody receives.
    assert!(matches!(
        rendezvous.try_send(Value::Int(1), &d),
        TrySend::Full(_)
    ));
    assert!(matches!(
        buffered.try_send(Value::Int(2), &d),
        TrySend::Sent
    ));
    assert_eq!(buffered.len(), 1);
    assert!(matches!(d.resume(1), Resumed::Cancelled));
    assert!(matches!(d.resume(2), Resumed::Cancelled));
    assert_eq!((rendezvous.queued(), buffered.queued()), ((0, 0), (0, 0)));
    assert!(d.woken().is_empty());
}

#[test]
fn a_value_passes_a_cancelled_receiver_and_reaches_the_next() {
    let d = Double::new();
    let ch = Channel::new(0, 0);
    assert!(d.block(1, recv(&ch)).is_none());
    assert!(d.block(2, recv(&ch)).is_none());
    assert!(d.cancel(1));
    assert_eq!(ch.waiting(), (1, 0));

    assert!(d.block(3, send(&ch, 9)).is_some());
    assert_eq!(d.woken(), [1, 2]);
    assert_eq!(received(resumed(&d, 2)), (0, 9));
}

#[test]
fn a_cancelled_sender_sends_nothing() {
    let d = Double::new();
    let (rendezvous, buffered) = (Channel::new(0, 0), Channel::new(1, 1));
    assert!(matches!(
        buffered.try_send(Value::Int(0), &d),
        TrySend::Sent
    ));
    assert!(d.block(1, send(&rendezvous, 1)).is_none());
    assert!(d.block(2, send(&buffered, 2)).is_none());
    assert!(d.cancel(1));
    assert!(d.cancel(2));

    assert_eq!(try_value(&rendezvous, &d), None);
    assert_eq!(try_value(&buffered, &d), Some(0));
    assert_eq!(try_value(&buffered, &d), None);
    assert_eq!(d.woken(), [1, 2]);
}

#[test]
fn a_cancel_after_the_wait_ended_changes_nothing() {
    let d = Double::new();
    let ch = Channel::new(0, 0);
    assert!(d.block(1, recv(&ch)).is_none());
    assert!(d.block(2, send(&ch, 4)).is_some());
    assert!(!d.cancel(1));
    assert_eq!(d.woken(), [1]);
    assert_eq!(received(resumed(&d, 1)), (0, 4));

    assert!(d.block(3, recv(&ch)).is_none());
    assert!(d.cancel(3));
    assert!(!d.cancel(3));
    assert_eq!(d.woken(), [3]);
}

#[test]
fn a_cancelled_select_is_taken_off_every_queue_and_out_of_the_timer() {
    let d = Double::new();
    let (a, b) = (Channel::new(0, 0), Channel::new(1, 0));
    let cell = Cell::<i64>::new();
    let wait = Wait::new(vec![
        Arm::Recv(a.clone()),
        Arm::Send(b.clone(), Value::Int(1)),
        Arm::Cell(cell.clone()),
    ])
    .deadline(d.timer.deadline_after(10 * MS));
    assert!(d.block(1, wait).is_none());
    assert_eq!((a.queued(), b.queued()), ((1, 0), (0, 1)));
    assert_eq!((cell.waiting(), d.timer.pending()), (1, 1));

    assert!(d.cancel(1));
    assert_eq!(
        (a.waiting(), b.waiting(), cell.waiting()),
        ((0, 0), (0, 0), 0)
    );
    // The scheduler drops a cancelled task without running it.
    d.drop_task(1);
    assert_eq!((a.queued(), b.queued()), ((0, 0), (0, 0)));
    assert_eq!(d.timer.pending(), 0);
    assert_eq!(d.advance(20 * MS), 0);
    assert_eq!(d.woken(), [1]);
}

#[test]
fn a_select_tries_its_arms_from_the_first_it_names() {
    let d = Double::new();
    let (a, b) = (Channel::new(0, 1), Channel::new(1, 1));
    for round in 0..4 {
        assert!(matches!(a.try_send(Value::Int(10), &d), TrySend::Sent));
        assert!(matches!(b.try_send(Value::Int(20), &d), TrySend::Sent));
        let fired = d
            .block(1, select_recv(&a, &b).first(round))
            .expect("both arms are ready");
        let (other, expected) = if round % 2 == 0 {
            (&b, (0, 10))
        } else {
            (&a, (1, 20))
        };
        assert_eq!(received(fired), expected);
        assert!(try_value(other, &d).is_some());
    }
}

// ── Between park and commit ─────────────────────────────────────────

fn park_only(d: &Double, task: u64, wait: Wait) -> Parked {
    match park(TaskId(task), wait, &d.timer, d) {
        Park::Parked(parked) => parked,
        Park::Ready(fired) => panic!("expected a park, got {fired:?}"),
        Park::Cancelled => panic!("expected a park, got a cancel"),
        Park::Expired => panic!("expected a park, got the end of the task"),
    }
}

#[test]
fn a_wait_that_ends_before_the_commit_wakes_nobody() {
    let d = Double::new();
    let ch = Channel::new(0, 0);
    let parked = park_only(&d, 1, recv(&ch));
    assert_eq!(parked.sources().len(), 1);
    let parked = parked.finish().expect_err("the wait is open");

    // The double would fail the test on a wake: task 1 is not parked.
    assert!(matches!(ch.try_send(Value::Int(3), &d), TrySend::Sent));
    assert!(!parked.token().commit());
    let Ok(Resumed::Fired(fired)) = parked.finish() else {
        panic!("the wait has ended");
    };
    assert_eq!(received(fired), (0, 3));
}

#[test]
fn a_cancel_before_the_commit_wakes_nobody() {
    let d = Double::new();
    let ch = Channel::new(0, 0);
    let parked = park_only(&d, 1, recv(&ch));
    assert!(parked.token().cancel(&d));
    assert!(!parked.token().commit());
    assert!(matches!(parked.finish(), Ok(Resumed::Cancelled)));
    assert!(matches!(ch.try_send(Value::Int(3), &d), TrySend::Full(_)));
}

#[test]
fn a_dropped_task_leaves_no_waiter_behind() {
    let d = Double::new();
    let (a, b, c) = (Channel::new(0, 0), Channel::new(1, 0), Channel::new(2, 0));
    assert!(d.block(1, select_recv(&a, &b)).is_none());
    assert!(d.block(2, send(&c, 1)).is_none());
    d.drop_task(1);
    d.drop_task(2);
    assert_eq!(
        (a.queued(), b.queued(), c.queued()),
        ((0, 0), (0, 0), (0, 0))
    );
    assert!(matches!(a.try_send(Value::Int(1), &d), TrySend::Full(_)));
    assert_eq!(try_value(&c, &d), None);
    assert!(d.woken().is_empty());
}

// ── Cells ───────────────────────────────────────────────────────────

fn join(cell: &Arc<Cell<i64>>) -> Wait {
    Wait::new(vec![Arm::Cell(cell.clone())])
}

#[test]
fn a_cell_wakes_every_waiter_once_and_keeps_its_first_value() {
    let d = Double::new();
    let cell = Cell::<i64>::new();
    assert!(d.block(1, join(&cell)).is_none());
    assert!(d.block(2, join(&cell)).is_none());
    assert_eq!(cell.get(), None);

    assert_eq!(cell.complete(42, &d), Ok(()));
    assert_eq!(d.woken(), [1, 2]);
    assert!(matches!(resumed(&d, 1), Fired::Arm(0, Outcome::Done)));
    assert!(matches!(resumed(&d, 2), Fired::Arm(0, Outcome::Done)));
    assert_eq!(cell.complete(43, &d), Err(43));
    assert_eq!(cell.get(), Some(&42));

    let fired = d.block(3, join(&cell)).expect("complete");
    assert!(matches!(fired, Fired::Arm(0, Outcome::Done)));
    assert!(d.woken().is_empty());
}

#[test]
fn a_cell_and_a_channel_in_one_wait_end_it_once() {
    let d = Double::new();
    let ch = Channel::new(0, 0);
    let cell = Cell::<i64>::new();
    let wait = || Wait::new(vec![Arm::Cell(cell.clone()), Arm::Recv(ch.clone())]);

    assert!(d.block(1, wait()).is_none());
    assert!(d.block(2, send(&ch, 5)).is_some());
    assert_eq!(cell.complete(1, &d), Ok(()));
    assert_eq!(d.woken(), [1]);
    assert_eq!(received(resumed(&d, 1)), (1, 5));

    // The other way round: the cell first.
    let (ch, cell) = (Channel::new(1, 0), Cell::<i64>::new());
    let wait = Wait::new(vec![Arm::Cell(cell.clone()), Arm::Recv(ch.clone())]);
    assert!(d.block(1, wait).is_none());
    assert_eq!(cell.complete(1, &d), Ok(()));
    assert!(d.block(2, send(&ch, 5)).is_none());
    assert_eq!(d.woken(), [1]);
    assert!(matches!(resumed(&d, 1), Fired::Arm(0, Outcome::Done)));
}

// ── Timer ───────────────────────────────────────────────────────────

#[test]
fn a_deadline_ends_the_wait_when_the_clock_reaches_it() {
    let d = Double::new();
    let ch = Channel::new(0, 0);
    let deadline = d.timer.deadline_after(10 * MS);
    assert!(d.block(1, recv(&ch).deadline(deadline)).is_none());
    assert_eq!(d.timer.pending(), 1);
    assert_eq!(d.timer.next_deadline(), deadline);

    assert_eq!(d.advance(9 * MS), 0);
    assert!(d.woken().is_empty());
    assert_eq!(d.advance(MS), 1);
    assert_eq!(d.woken(), [1]);
    assert_eq!(d.timer.pending(), 0);

    // Still on the channel's queue, and no receiver.
    assert!(matches!(ch.try_send(Value::Int(1), &d), TrySend::Full(_)));
    assert!(matches!(resumed(&d, 1), Fired::Deadline));
    assert_eq!(ch.queued(), (0, 0));
}

#[test]
fn an_arm_that_wins_disarms_the_deadline() {
    let d = Double::new();
    let ch = Channel::new(0, 0);
    let deadline = d.timer.deadline_after(10 * MS);
    assert!(d.block(1, recv(&ch).deadline(deadline)).is_none());
    assert!(d.block(2, send(&ch, 1)).is_some());
    // The entry counts until the task is back from its wait.
    assert_eq!(d.timer.pending(), 1);
    assert_eq!(received(resumed(&d, 1)), (0, 1));
    assert_eq!(d.timer.pending(), 0);
    assert_eq!(d.timer.real_wait(), None);
    assert_eq!(d.advance(20 * MS), 0);
    assert_eq!(d.woken(), [1]);
}

#[test]
fn a_deadline_that_has_passed_ends_the_wait_unless_an_arm_is_ready() {
    let d = Double::new();
    let ch = Channel::new(0, 1);
    d.clock.advance(5 * MS);
    let now = Some(d.timer.now());
    assert!(matches!(
        d.block(1, recv(&ch).deadline(now)),
        Some(Fired::Deadline)
    ));
    assert_eq!((ch.queued(), d.timer.pending()), ((0, 0), 0));

    assert!(matches!(ch.try_send(Value::Int(1), &d), TrySend::Sent));
    assert_eq!(
        received(d.block(1, recv(&ch).deadline(now)).unwrap()),
        (0, 1)
    );
}

/// Test-only: a timer told to fire every deadline gets the one that had
/// passed when its wait began too, and fires it at its next look.
#[test]
fn a_timer_that_fires_every_deadline_gets_one_that_has_passed() {
    let d = Double::new();
    d.timer.fire_every_deadline();
    let ch = Channel::new(0, 1);
    d.clock.advance(5 * MS);
    let now = Some(d.timer.now());
    assert!(d.block(1, recv(&ch).deadline(now)).is_none());
    assert!(d.block(2, Wait::new(Vec::new()).deadline(now)).is_none());
    assert_eq!(d.timer.real_wait(), Some(Duration::ZERO));
    assert_eq!(d.timer.fire_due(&d), 2);
    assert_eq!(d.woken(), [1, 2]);
    assert!(matches!(resumed(&d, 1), Fired::Deadline));
    assert!(matches!(resumed(&d, 2), Fired::Deadline));
    assert_eq!((ch.queued(), d.timer.pending()), ((0, 0), 0));

    // An arm that is ready still ends the wait at once.
    assert!(matches!(ch.try_send(Value::Int(1), &d), TrySend::Sent));
    assert_eq!(
        received(d.block(1, recv(&ch).deadline(now)).unwrap()),
        (0, 1)
    );
}

// ── The deadline of the task ────────────────────────────────────────

/// A wait of a task whose time is over at `ms` from now.
fn until(d: &Double, wait: Wait, ms: u32) -> Wait {
    wait.task_deadline(d.timer.deadline_after(ms * MS))
}

#[test]
fn the_time_of_the_task_ends_its_wait_and_nothing_is_taken() {
    let d = Double::new();
    let ch = Channel::new(0, 1);
    assert!(d.block(1, until(&d, recv(&ch), 10)).is_none());
    assert_eq!(d.advance(9 * MS), 0);
    assert!(d.is_parked(1));
    assert_eq!(d.advance(MS), 1);
    assert_eq!(d.woken(), [1]);
    assert!(matches!(d.resume(1), Resumed::Expired));
    // The task is on no queue: a value sent now stays in the channel.
    assert_eq!(ch.waiting(), (0, 0));
    assert!(matches!(ch.try_send(Value::Int(1), &d), TrySend::Sent));
    assert_eq!(try_value(&ch, &d), Some(1));
}

#[test]
fn an_arm_that_wins_is_the_task_s_and_its_time_passes_over_the_wait() {
    let d = Double::new();
    // A receive that a send completes.
    let ch = Channel::new(0, 0);
    assert!(d.block(1, until(&d, recv(&ch), 10)).is_none());
    assert!(d.block(2, send(&ch, 7)).is_some());
    assert_eq!(d.woken(), [1]);
    // The time comes before the task has run again: its entry in the
    // timer finds the wait ended, and the value is the task's.
    assert_eq!(d.advance(20 * MS), 1);
    assert!(d.woken().is_empty());
    assert_eq!(received(resumed(&d, 1)), (0, 7));

    // A send that a receive completes.
    let ch = Channel::new(1, 0);
    assert!(d.block(3, until(&d, send(&ch, 8), 10)).is_none());
    assert_eq!(received(d.block(4, recv(&ch)).unwrap()), (0, 8));
    assert_eq!(d.advance(20 * MS), 1);
    assert!(matches!(resumed(&d, 3), Fired::Arm(0, Outcome::Sent)));
    // A task that has run again is out of the timer.
    assert_eq!(d.timer.pending(), 0);
}

#[test]
fn a_send_that_the_time_of_the_task_ends_is_not_sent() {
    let d = Double::new();
    let ch = Channel::new(0, 0);
    assert!(d.block(1, until(&d, send(&ch, 7), 10)).is_none());
    assert_eq!(d.advance(10 * MS), 1);
    assert!(matches!(d.resume(1), Resumed::Expired));
    // No receiver finds the value.
    assert_eq!(try_value(&ch, &d), None);
    assert_eq!(ch.waiting(), (0, 0));
}

/// The wait of a task whose time is over is the wait of a task that
/// was cancelled, but for the name of its refusal: it gives, it takes
/// nothing new, it waits for nothing.
#[test]
fn a_wait_that_begins_when_the_time_is_over_gives_and_takes_nothing() {
    let d = Double::new();
    let now = Some(d.timer.now());
    a_wait_of_a_task_that_takes_nothing_new(
        &d,
        |wait| wait.task_deadline(now),
        |park| matches!(park, Park::Expired),
    );
}

#[test]
fn of_the_wait_s_own_time_and_the_task_s_the_earlier_one_ends_the_wait() {
    let d = Double::new();
    let ch = Channel::new(0, 0);
    let own = |d: &Double, ms: u32| recv(&ch).deadline(d.timer.deadline_after(ms * MS));
    // The wait's own time first: the task goes on, as without a time
    // of its own.
    assert!(d.block(1, until(&d, own(&d, 5), 10)).is_none());
    assert_eq!(d.timer.pending(), 1);
    assert_eq!(d.advance(5 * MS), 1);
    assert!(matches!(resumed(&d, 1), Fired::Deadline));
    // The task's time first: the task ends.
    assert!(d.block(2, until(&d, own(&d, 10), 5)).is_none());
    assert_eq!(d.advance(5 * MS), 1);
    assert!(matches!(d.resume(2), Resumed::Expired));
    assert_eq!(d.advance(20 * MS), 0);
    // The same reading: it is the task's.
    assert!(d.block(3, until(&d, own(&d, 5), 5)).is_none());
    assert_eq!(d.advance(5 * MS), 1);
    assert!(matches!(d.resume(3), Resumed::Expired));
    assert_eq!(ch.waiting(), (0, 0));
}

#[test]
fn a_wait_that_is_not_bounded_outlasts_the_time_of_its_task() {
    let d = Double::new();
    let cell: Arc<Cell<i64>> = Cell::new();
    let wait = join(&cell).unbounded();
    let wait = wait.task_deadline(d.timer.deadline_after(5 * MS));
    assert!(wait.task_deadline.is_none());
    assert!(d.block(1, wait).is_none());
    assert_eq!(d.advance(20 * MS), 0);
    assert!(d.is_parked(1));
    assert!(cell.complete(1, &d).is_ok());
    assert!(matches!(resumed(&d, 1), Fired::Arm(0, Outcome::Done)));
}

#[test]
fn a_cancel_and_the_time_of_the_task_end_a_wait_once() {
    let d = Double::new();
    let ch = Channel::new(0, 0);
    // Cancelled first: the timer passes over the wait.
    assert!(d.block(1, until(&d, recv(&ch), 10)).is_none());
    assert!(d.cancel(1));
    assert_eq!(d.advance(10 * MS), 1);
    assert_eq!(d.woken(), [1]);
    assert!(matches!(d.resume(1), Resumed::Cancelled));
    // Over first: the cancel finds no wait to end.
    assert!(d.block(2, until(&d, recv(&ch), 10)).is_none());
    assert_eq!(d.advance(10 * MS), 1);
    assert!(!d.cancel(2));
    assert_eq!(d.woken(), [2]);
    assert!(matches!(d.resume(2), Resumed::Expired));
}

#[test]
fn a_wait_with_no_arm_is_a_sleep_and_sleeps_end_in_deadline_order() {
    let d = Double::new();
    let sleep = |d: &Double, ms: u32| Wait::new(vec![]).deadline(d.timer.deadline_after(ms * MS));
    assert!(d.block(1, sleep(&d, 30)).is_none());
    assert!(d.block(2, sleep(&d, 10)).is_none());
    assert!(d.block(3, sleep(&d, 10)).is_none());
    assert_eq!(d.timer.pending(), 3);
    // On an embedder's clock the driver polls: only the clock knows
    // when its 10 ms have passed.
    assert_eq!(d.timer.real_wait(), Some(MS));

    assert_eq!(d.advance(10 * MS), 2);
    assert_eq!(d.woken(), [2, 3]);
    assert_eq!(d.advance(100 * MS), 1);
    assert_eq!(d.woken(), [1]);
    assert!(matches!(resumed(&d, 1), Fired::Deadline));
}

#[test]
fn the_timer_closes_a_channel_at_its_time() {
    let d = Double::new();
    let ch = Channel::new(0, 0);
    let deadline = d.timer.deadline_after(10 * MS).unwrap();
    assert!(!ch.closes_by_timer());
    let id = d.timer.close_at(deadline, &ch);
    assert!(ch.closes_by_timer());
    assert_eq!(id.deadline(), deadline);
    assert!(d.block(1, recv(&ch)).is_none());

    assert_eq!(d.advance(10 * MS), 1);
    assert!(ch.is_closed());
    assert_eq!(d.woken(), [1]);
    closed(resumed(&d, 1));
    assert_eq!(d.timer.pending(), 0);
    assert!(!d.timer.disarm(id));

    let held = Channel::new(1, 0);
    let id = d.timer.close_at(d.timer.now() + MS, &held);
    assert!(d.timer.disarm(id));
    assert_eq!(d.timer.pending(), 0);
}

/// A channel that a timer is to close and that nobody has any more
/// takes its entry out of the timer as it is dropped: a timeout that
/// lost its select is not kept until its time.
#[test]
fn a_dropped_channel_takes_its_timer_entry_out() {
    let d = Double::new();
    let deadline = d.timer.deadline_after(10 * MS).unwrap();
    let ch = Channel::new(0, 0);
    let id = d.timer.close_at(deadline, &ch);
    assert_eq!((d.timer.armed(), d.timer.pending()), (1, 1));
    drop(ch);
    assert_eq!((d.timer.armed(), d.timer.pending()), (0, 0));
    assert!(!d.timer.disarm(id));
    assert_eq!(d.advance(10 * MS), 0);
}

#[test]
fn a_clock_that_panicked_ends_every_timed_wait() {
    use crate::vm::{Buffer, Clock, HostIo};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Breaks(Arc<AtomicBool>);
    impl Clock for Breaks {
        fn now(&self) -> Duration {
            Duration::ZERO
        }
        fn monotonic(&self) -> Duration {
            assert!(!self.0.load(Ordering::SeqCst), "no time");
            Duration::ZERO
        }
        fn sleep(&self, _: Duration) {}
    }

    let d = Double::new();
    let broken = Arc::new(AtomicBool::new(false));
    let timer = Timer::new(HostIo::buffer(&Buffer::new()).clock(Breaks(broken.clone())));
    let ch = Channel::new(0, 0);
    let wait = recv(&ch).deadline(timer.deadline_after(Duration::from_secs(3600)));
    let Park::Parked(parked) = park(TaskId(1), wait, &timer, &d) else {
        panic!("nothing to receive");
    };
    assert_eq!(timer.fire_due(&d), 0);

    broken.store(true, Ordering::SeqCst);
    assert_eq!(timer.fire_due(&d), 1);
    assert!(matches!(
        parked.finish(),
        Ok(Resumed::Fired(Fired::Deadline))
    ));
    assert_eq!(timer.pending(), 0);
}

// ── Long queues ─────────────────────────────────────────────────────

#[test]
fn leaving_a_long_queue_costs_no_search_and_leaves_no_more_than_it_holds() {
    let d = Double::new();
    let ch = Channel::new(0, 0);
    const WAITERS: u64 = 1_000;
    for task in 0..WAITERS {
        assert!(d.block(task, recv(&ch)).is_none());
    }
    // A waiter that is served is off the queue with the operation.
    assert!(matches!(ch.try_send(Value::Int(1), &d), TrySend::Sent));
    assert_eq!(received(resumed(&d, 0)), (0, 1));
    assert_eq!(ch.queued(), (WAITERS as usize - 1, 0));

    // Cancelled waiters may stay for a while, but never more of them
    // than waiters that still wait, and nobody is served through them.
    for task in 1..WAITERS - 10 {
        assert!(d.cancel(task));
        d.drop_task(task);
        let (queued, _) = ch.queued();
        let (waiting, _) = ch.waiting();
        assert!(
            queued <= 2 * waiting.max(16),
            "{queued} queued, {waiting} wait"
        );
    }
    assert_eq!(ch.waiting(), (10, 0));
    assert_eq!(ch.queued(), (10, 0));
    d.woken();
    assert!(matches!(ch.try_send(Value::Int(2), &d), TrySend::Sent));
    assert_eq!(d.woken(), [WAITERS - 10]);
    assert_eq!(received(resumed(&d, WAITERS - 10)), (0, 2));
}

// ── The cancel flag ─────────────────────────────────────────────────

/// A wait that begins with its task's flag set is the wait of a task
/// that takes nothing new and waits for nothing: a send that can be
/// done at once is done (the task gives what it holds), a cell that is
/// complete is found so, and no receive is tried, whether or not a
/// value is there. A wait of which no such arm is ready is refused
/// with nothing taken, nothing sent and nothing left on a queue or in
/// the timer.
#[test]
fn a_wait_whose_flag_is_set_gives_and_takes_nothing() {
    use std::sync::atomic::AtomicBool;

    let d = Double::new();
    let flag = Arc::new(AtomicBool::new(true));
    a_wait_of_a_task_that_takes_nothing_new(
        &d,
        |wait| wait.cancel(Some(flag.clone())),
        |park| matches!(park, Park::Cancelled),
    );
}

/// What holds for the waits that a task which takes nothing new
/// begins: `of_such_a_task` makes a wait one of them, and `refused`
/// knows the refusal it is given.
fn a_wait_of_a_task_that_takes_nothing_new(
    d: &Double,
    of_such_a_task: impl Fn(Wait) -> Wait,
    refused: fn(Park) -> bool,
) {
    let begin = |task: u64, wait: Wait| park(TaskId(task), of_such_a_task(wait), &d.timer, d);

    // One arm. A receive: of an empty channel, of a value that is
    // there, of a closed channel, all refused; the value stays.
    let ch = Channel::new(0, 1);
    assert!(refused(begin(1, recv(&ch))));
    assert!(matches!(ch.try_send(Value::Int(1), d), TrySend::Sent));
    assert!(refused(begin(1, recv(&ch))));
    assert_eq!((ch.len(), ch.queued()), (1, (0, 0)));
    let closed = Channel::new(4, 1);
    assert!(closed.close(Close::default(), d));
    assert!(refused(begin(1, recv(&closed))));
    // A wait to be asked takes nothing new either: refused though the
    // buffer has room, and left on no queue.
    let room = Channel::new(5, 1);
    assert!(refused(begin(1, demand(&room))));
    assert_eq!(room.feeders(), 0);
    // A send: into a full channel refused, into room done.
    assert!(refused(begin(1, send(&ch, 2))));
    assert_eq!(try_value(&ch, d), Some(1));
    let sent = begin(1, send(&ch, 3));
    assert!(matches!(sent, Park::Ready(Fired::Arm(0, Outcome::Sent))));
    assert_eq!(try_value(&ch, d), Some(3));

    // A sender that waits is not served: its value is not taken. A
    // receiver that waits is: it is given the value.
    let meet = Channel::new(1, 0);
    assert!(d.block(2, send(&meet, 7)).is_none());
    assert!(refused(begin(1, recv(&meet))));
    assert!(d.woken().is_empty());
    assert_eq!(meet.waiting(), (0, 1));
    assert_eq!(try_value(&meet, d), Some(7));
    assert_eq!(d.woken(), [2]);
    assert!(matches!(resumed(d, 2), Fired::Arm(0, Outcome::Sent)));
    assert!(d.block(3, recv(&meet)).is_none());
    let sent = begin(1, send(&meet, 8));
    assert!(matches!(sent, Park::Ready(Fired::Arm(0, Outcome::Sent))));
    assert_eq!(d.woken(), [3]);
    assert_eq!(received(resumed(d, 3)), (0, 8));

    // Several arms: a receive arm with a value there is passed over,
    // whichever arm is tried first; the send arm that is ready, or the
    // cell that is complete, is the one. None of them ready: refused,
    // and nothing is queued. A deadline of the wait that has passed
    // does not make it a timeout: the task ends there.
    let (a, b) = (Channel::new(2, 1), Channel::new(3, 1));
    assert!(matches!(a.try_send(Value::Int(4), d), TrySend::Sent));
    assert!(matches!(b.try_send(Value::Int(5), d), TrySend::Sent));
    let cell = Cell::<i64>::new();
    let arms = || {
        vec![
            Arm::Recv(a.clone()),
            Arm::Send(b.clone(), Value::Int(9)),
            Arm::Cell(cell.clone()),
        ]
    };
    for first in 0..3 {
        assert!(refused(begin(1, Wait::new(arms()).first(first))));
    }
    let over = Wait::new(arms()).deadline(d.timer.deadline_after(Duration::ZERO));
    assert!(refused(begin(1, over)));
    let sleep = Wait::new(vec![]).deadline(d.timer.deadline_after(Duration::ZERO));
    assert!(refused(begin(1, sleep)));
    assert!(refused(begin(1, Wait::new(vec![]))));
    assert_eq!(
        (a.queued(), b.queued(), cell.waiting()),
        ((0, 0), (0, 0), 0)
    );
    assert_eq!((a.len(), b.len(), d.timer.pending()), (1, 1, 0));
    assert!(cell.complete(1, d).is_ok());
    let done = begin(1, Wait::new(arms()));
    assert!(matches!(done, Park::Ready(Fired::Arm(2, Outcome::Done))));
    assert_eq!(try_value(&b, d), Some(5));
    let sent = begin(1, Wait::new(arms()).first(0));
    assert!(matches!(sent, Park::Ready(Fired::Arm(1, Outcome::Sent))));
    assert_eq!((try_value(&a, d), try_value(&b, d)), (Some(4), Some(9)));
    assert!(d.woken().is_empty());
}

#[test]
fn nothing_is_completed_for_a_waiter_once_its_flag_is_set() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let d = Double::new();
    let ch = Channel::new(0, 0);
    let cell = Cell::<i64>::new();
    let flag = Arc::new(AtomicBool::new(false));
    let wait = Wait::new(vec![Arm::Recv(ch.clone()), Arm::Cell(cell.clone())])
        .deadline(d.timer.deadline_after(MS))
        .cancel(Some(flag.clone()));
    assert!(d.block(1, wait).is_none());
    assert!(d.block(2, recv(&ch)).is_none());

    // The canceller has set the flag and not yet ended the wait: the
    // value passes the task and reaches the next receiver, and neither
    // the cell nor the deadline ends its wait.
    flag.store(true, Ordering::SeqCst);
    assert!(matches!(ch.try_send(Value::Int(5), &d), TrySend::Sent));
    assert!(cell.complete(1, &d).is_ok());
    assert_eq!(d.advance(2 * MS), 1);
    assert_eq!(d.woken(), [2]);
    assert_eq!(received(resumed(&d, 2)), (0, 5));

    assert!(d.cancel(1));
    assert_eq!(d.woken(), [1]);
    assert!(matches!(d.resume(1), Resumed::Cancelled));
}

// ── The parked tasks ────────────────────────────────────────────────

/// A registry on the double's timer whose tasks are numbers, and the
/// tasks it has handed back.
type Ready = Arc<parking_lot::Mutex<Vec<(u64, Resumed)>>>;

/// The tasks of these tests, whatever their number, are of one kind.
static NUMBERS: Counts = Counts {
    waiting: std::sync::atomic::AtomicUsize::new(0),
    ending: std::sync::atomic::AtomicUsize::new(0),
};

impl Counted for u64 {
    fn counts(&self) -> &Counts {
        &NUMBERS
    }
}

fn parking(d: &Double) -> (Arc<Parking<u64>>, Ready) {
    let ready = Ready::default();
    let sink = ready.clone();
    let parking = Parking::new(d.timer.clone(), move |task, resumed| {
        sink.lock().push((task, resumed));
    });
    (Arc::new(parking), ready)
}

/// Park task `task` with its flag clear.
fn rest(p: &Parking<u64>, task: u64, wait: Wait) -> Option<Resumed> {
    p.park(TaskId(task), task, wait, || false)
        .map(|(back, resumed)| {
            assert_eq!(back, task);
            resumed
        })
}

/// The one task handed back since the last call.
fn handed_back(ready: &Ready) -> (u64, Resumed) {
    let mut ready = std::mem::take(&mut *ready.lock());
    assert_eq!(ready.len(), 1, "one task is handed back");
    ready.pop().expect("one task")
}

#[test]
fn a_parked_task_is_handed_back_with_what_its_wait_ended_on() {
    let d = Double::new();
    let (p, ready) = parking(&d);
    let ch = Channel::new(0, 0);
    assert!(rest(&p, 1, recv(&ch)).is_none());
    assert!(p.is_parked(TaskId(1)));
    assert_eq!(p.waiting(), 1);

    // The sender's wait is over at once: it keeps its task.
    let Some(Resumed::Fired(sent)) = rest(&p, 2, send(&ch, 7)) else {
        panic!("a receiver is parked");
    };
    assert!(matches!(sent, Fired::Arm(0, Outcome::Sent)));
    let (task, Resumed::Fired(fired)) = handed_back(&ready) else {
        panic!("task 1 was not cancelled");
    };
    assert_eq!((task, received(fired)), (1, (0, 7)));
    assert_eq!((p.waiting(), ch.queued()), (0, (0, 0)));
    assert!(!p.is_parked(TaskId(1)));
}

#[test]
fn a_cancelled_parked_task_is_handed_back_and_takes_nothing() {
    let d = Double::new();
    let (p, ready) = parking(&d);
    let ch = Channel::new(0, 2);
    let wait = recv(&ch).deadline(d.timer.deadline_after(10 * MS));
    assert!(rest(&p, 1, wait).is_none());

    assert!(p.cancel(TaskId(1)));
    assert!(matches!(handed_back(&ready), (1, Resumed::Cancelled)));
    // It is off the queue and out of the timer, and the values stay.
    assert_eq!(
        (ch.queued(), d.timer.pending(), p.waiting()),
        ((0, 0), 0, 0)
    );
    assert!(matches!(ch.try_send(Value::Int(1), &*p), TrySend::Sent));
    assert!(matches!(ch.try_send(Value::Int(2), &*p), TrySend::Sent));
    assert_eq!(ch.len(), 2);
    // A second cancel, and a cancel of a task that is not parked.
    assert!(!p.cancel(TaskId(1)));
    assert!(!p.cancel(TaskId(9)));
    assert!(ready.lock().is_empty());
}

/// A task that is to begin no wait at all (its owner's tasks are
/// stopped) completes no arm, ready or not.
#[test]
fn a_task_that_is_refused_completes_no_arm() {
    let d = Double::new();
    let (p, ready) = parking(&d);
    let ch = Channel::new(0, 2);
    assert!(matches!(ch.try_send(Value::Int(1), &*p), TrySend::Sent));

    let back = p.park(TaskId(1), 1, recv(&ch), || true);
    assert!(matches!(back, Some((1, Resumed::Cancelled))));
    assert_eq!((ch.len(), ch.queued(), p.waiting()), (1, (0, 0), 0));
    assert!(ready.lock().is_empty());
}

/// The cancel flag of the task is the wait's own: a task whose flag is
/// set when it gets to its wait keeps the task and goes on when a send
/// of the wait can be done, and is handed back cancelled otherwise: a
/// receive is not tried, and the value that is there stays.
#[test]
fn a_task_that_is_cancelled_gives_what_it_holds_and_is_refused_a_wait() {
    use std::sync::atomic::AtomicBool;

    let d = Double::new();
    let (p, ready) = parking(&d);
    let ch = Channel::new(0, 2);
    assert!(matches!(ch.try_send(Value::Int(1), &*p), TrySend::Sent));
    let flag = Arc::new(AtomicBool::new(true));
    let cancelled = |wait: Wait| wait.cancel(Some(flag.clone()));

    let back = p.park(TaskId(1), 1, cancelled(recv(&ch)), || false);
    assert!(matches!(back, Some((1, Resumed::Cancelled))));
    let back = p.park(TaskId(1), 1, cancelled(send(&ch, 2)), || false);
    let sent = Resumed::Fired(Fired::Arm(0, Outcome::Sent));
    assert!(matches!(back, Some((1, done)) if format!("{done:?}") == format!("{sent:?}")));
    let back = p.park(TaskId(1), 1, cancelled(send(&ch, 3)), || false);
    assert!(matches!(back, Some((1, Resumed::Cancelled))));
    assert_eq!((ch.len(), ch.queued(), p.waiting()), (2, (0, 0), 0));
    assert!(ready.lock().is_empty());
}

/// The flag is set after the wait has looked at it and before the task
/// is in the registry: the canceller found no entry, and the task
/// finds the flag. It is not left parked, and a value sent then finds
/// no receiver.
#[test]
fn a_cancel_that_misses_the_registry_is_found_by_the_flag_of_the_wait() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let d = Double::new();
    let (p, ready) = parking(&d);
    let ch = Channel::new(0, 0);
    let flag = Arc::new(AtomicBool::new(false));
    // The canceller looks for the entry before the task has begun its
    // wait, and finds none; it has set the flag when the registry
    // looks again, with the task on the queue of its arm.
    let looks = AtomicUsize::new(0);
    let cancel_between = || {
        match looks.fetch_add(1, Ordering::SeqCst) {
            0 => assert!(!p.cancel(TaskId(1)), "no entry yet"),
            _ => {
                assert_eq!(ch.queued(), (1, 0), "the task is on the queue");
                flag.store(true, Ordering::SeqCst);
            }
        }
        false
    };
    let wait = recv(&ch).cancel(Some(flag.clone()));
    let back = p.park(TaskId(1), 1, wait, cancel_between);
    assert!(matches!(back, Some((1, Resumed::Cancelled))));
    assert_eq!((ch.queued(), p.waiting()), ((0, 0), 0));
    assert!(matches!(ch.try_send(Value::Int(1), &*p), TrySend::Full(_)));
    assert!(ready.lock().is_empty());
}

#[test]
fn a_cancel_that_misses_the_registry_is_found_by_the_flag() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let d = Double::new();
    let (p, ready) = parking(&d);
    let ch = Channel::new(0, 0);
    // The flag is clear when the task starts to park and set when it
    // is in the registry: the cancel came in between and found no
    // entry.
    let reads = AtomicUsize::new(0);
    let flag = || {
        let set = reads.fetch_add(1, Ordering::SeqCst) > 0;
        if set {
            assert!(!p.is_parked(TaskId(1)), "not given up yet");
        } else {
            assert!(!p.cancel(TaskId(1)));
        }
        set
    };
    let back = p.park(TaskId(1), 1, recv(&ch), flag);
    assert!(matches!(back, Some((1, Resumed::Cancelled))));
    assert_eq!((ch.queued(), p.waiting()), ((0, 0), 0));
    assert!(matches!(ch.try_send(Value::Int(1), &*p), TrySend::Full(_)));
    assert!(ready.lock().is_empty());
}

#[test]
fn a_wait_that_ends_while_the_task_is_parked_keeps_the_task() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let d = Double::new();
    let (p, ready) = parking(&d);
    let ch = Channel::new(0, 0);
    // A sender on another thread gets in after the task is on the
    // queue and before its worker has given it up.
    let reads = AtomicUsize::new(0);
    let flag = || {
        if reads.fetch_add(1, Ordering::SeqCst) == 1 {
            assert!(matches!(ch.try_send(Value::Int(5), &*p), TrySend::Sent));
        }
        false
    };
    let Some((1, Resumed::Fired(fired))) = p.park(TaskId(1), 1, recv(&ch), flag) else {
        panic!("the wait ended before the task was given up");
    };
    assert_eq!(received(fired), (0, 5));
    assert_eq!((ch.queued(), p.waiting()), ((0, 0), 0));
    assert!(ready.lock().is_empty());
}

#[test]
fn a_deadline_hands_the_task_back() {
    let d = Double::new();
    let (p, ready) = parking(&d);
    let ch = Channel::new(0, 0);
    let wait = recv(&ch).deadline(d.timer.deadline_after(10 * MS));
    assert!(rest(&p, 1, wait).is_none());

    d.clock.advance(10 * MS);
    assert_eq!(d.timer.fire_due(&*p), 1);
    assert!(matches!(
        handed_back(&ready),
        (1, Resumed::Fired(Fired::Deadline))
    ));
    assert_eq!((ch.queued(), d.timer.pending()), ((0, 0), 0));
}

/// A wait with a deadline leaves no timer entry behind, whichever way
/// its task ends before the deadline: cancelled before it parks,
/// cancelled between the park and the registry, its wait over before
/// it is given up, cancelled while parked, or dropped at shutdown.
#[test]
fn a_deadline_entry_does_not_outlive_its_wait() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let d = Double::new();
    let (p, ready) = parking(&d);
    let ch = Channel::new(0, 0);
    let timed = || recv(&ch).deadline(d.timer.deadline_after(10 * MS));
    let left = || (d.timer.pending(), ch.queued(), p.waiting());
    let nothing = (0, (0, 0), 0);

    // The flag is set when the task gets to its wait.
    let flag = Arc::new(AtomicBool::new(true));
    let back = p.park(TaskId(1), 1, timed().cancel(Some(flag)), || false);
    assert!(matches!(back, Some((1, Resumed::Cancelled))));
    assert_eq!(left(), nothing);

    // The cancel comes while the task is on its way into the registry.
    let reads = AtomicUsize::new(0);
    let back = p.park(TaskId(2), 2, timed(), || {
        reads.fetch_add(1, Ordering::SeqCst) > 0
    });
    assert!(matches!(back, Some((2, Resumed::Cancelled))));
    assert_eq!(left(), nothing);

    // The wait is over before the task is given up.
    let reads = AtomicUsize::new(0);
    let back = p.park(TaskId(3), 3, timed(), || {
        if reads.fetch_add(1, Ordering::SeqCst) == 1 {
            assert!(matches!(ch.try_send(Value::Int(5), &*p), TrySend::Sent));
        }
        false
    });
    assert!(matches!(back, Some((3, Resumed::Fired(_)))));
    assert_eq!(left(), nothing);

    // Cancelled while parked.
    assert!(rest(&p, 4, timed()).is_none());
    assert_eq!(d.timer.pending(), 1);
    assert!(p.cancel(TaskId(4)));
    assert!(matches!(handed_back(&ready), (4, Resumed::Cancelled)));
    assert_eq!(left(), nothing);

    // Dropped at shutdown.
    assert!(rest(&p, 5, timed()).is_none());
    assert_eq!(p.shutdown(), [(TaskId(5), 5)]);
    assert_eq!(left(), nothing);
    assert_eq!(d.advance(20 * MS), 0);
    assert!(ready.lock().is_empty());
}

#[test]
fn shutdown_gives_every_parked_task_and_leaves_nothing_queued() {
    let d = Double::new();
    let (p, ready) = parking(&d);
    let (a, b) = (Channel::new(0, 0), Channel::new(1, 0));
    let cell = Cell::<i64>::new();
    assert!(rest(&p, 2, send(&a, 1)).is_none());
    let wait = Wait::new(vec![Arm::Recv(b.clone()), Arm::Cell(cell.clone())])
        .deadline(d.timer.deadline_after(10 * MS));
    assert!(rest(&p, 1, wait).is_none());

    let tasks = p.shutdown();
    assert_eq!(tasks, [(TaskId(1), 1), (TaskId(2), 2)]);
    assert_eq!((a.queued(), b.queued()), ((0, 0), (0, 0)));
    assert_eq!((cell.waiting(), d.timer.pending(), p.waiting()), (0, 0, 0));
    // Nothing reaches a task that is gone, and nothing parks any more.
    assert_eq!(try_value(&a, &d), None);
    assert!(cell.complete(1, &*p).is_ok());
    assert!(matches!(rest(&p, 3, recv(&b)), Some(Resumed::Cancelled)));
    assert_eq!(b.queued(), (0, 0));
    assert!(p.shutdown().is_empty());
    assert!(ready.lock().is_empty());
}

#[test]
fn the_waiting_tasks_are_shown_with_what_they_wait_on() {
    let d = Double::new();
    let (p, ready) = parking(&d);
    let (a, b) = (Channel::new(4, 0), Channel::new(5, 0));
    let shown = || {
        p.inspect(|waiting| {
            waiting
                .iter()
                .map(|waiting| {
                    let on: Vec<String> = waiting
                        .on
                        .iter()
                        .map(|source| match source {
                            Source::Recv(channel) => format!("receive {}", channel.id()),
                            Source::Send(channel) => format!("send {}", channel.id()),
                            Source::Demand(channel, ..) => {
                                format!("demand {}", channel.upgrade().map_or(0, |c| c.id()))
                            }
                            Source::Cell(_) => "cell".to_string(),
                        })
                        .collect();
                    assert_eq!(*waiting.sleeper, waiting.task.0);
                    (waiting.task.0, on.join(" "), waiting.deadline.is_some())
                })
                .collect::<Vec<_>>()
        })
    };
    assert!(shown().is_empty(), "nothing waits");

    assert!(rest(&p, 2, send(&b, 1)).is_none());
    let wait = select_recv(&a, &a).deadline(d.timer.deadline_after(MS));
    assert!(rest(&p, 1, wait).is_none());
    assert_eq!(
        shown(),
        [
            (1, "receive 4 receive 4".to_string(), true),
            (2, "send 5".to_string(), false),
        ]
    );
    assert_eq!(p.waiting(), 2);

    // The deadline hands task 1 back: it waits no longer.
    d.clock.advance(MS);
    assert_eq!(d.timer.fire_due(&*p), 1);
    assert!(matches!(
        handed_back(&ready),
        (1, Resumed::Fired(Fired::Deadline))
    ));
    assert_eq!(shown(), [(2, "send 5".to_string(), false)]);
}

// ── Demand ──────────────────────────────────────────────────────────

/// What a feeder that was asked finds.
fn asked(fired: Fired) -> bool {
    matches!(fired, Fired::Arm(0, Outcome::Asked))
}

#[test]
fn a_feeder_waits_until_a_receiver_parks() {
    let d = Double::new();
    let ch = Channel::new(0, 0);
    assert!(d.block(1, demand(&ch)).is_none());
    assert_eq!(ch.feeders(), 1);

    // The receive finds nothing, asks, and parks.
    assert!(d.block(2, recv(&ch)).is_none());
    assert_eq!(d.woken(), [1]);
    assert!(asked(resumed(&d, 1)));
    assert_eq!(ch.feeders(), 0);
    // The feeder's value goes to the receiver, and nobody asks again.
    assert!(matches!(ch.try_send(Value::Int(7), &d), TrySend::Sent));
    assert_eq!(d.woken(), [2]);
    assert_eq!(received(resumed(&d, 2)), (0, 7));
    assert!(d.block(1, demand(&ch)).is_none());
    assert!(d.woken().is_empty());
}

#[test]
fn a_receive_that_does_not_wait_asks_for_a_later_one() {
    let d = Double::new();
    let ch = Channel::new(0, 0);
    // `try_receive` finds nothing: it asks all the same.
    assert_eq!(try_value(&ch, &d), None);
    assert!(asked(d.block(1, demand(&ch)).expect("a reader asked")));
    // The value has no receiver now: it waits as a parked send, which
    // answers the ask, and the next read gets it.
    assert!(d.block(1, send(&ch, 7)).is_none());
    assert!(d.block(3, demand(&ch)).is_none());
    assert_eq!(try_value(&ch, &d), Some(7));
    assert_eq!(d.woken(), [1]);
    assert!(matches!(resumed(&d, 1), Fired::Arm(0, Outcome::Sent)));
    // That read took a value and asked for none.
    assert!(d.is_parked(3));
}

#[test]
fn a_feeder_of_a_buffer_goes_on_while_the_buffer_has_room() {
    let d = Double::new();
    let ch = Channel::new(0, 2);
    assert!(asked(d.block(1, demand(&ch)).expect("room")));
    assert!(matches!(ch.try_send(Value::Int(1), &d), TrySend::Sent));
    assert!(asked(d.block(1, demand(&ch)).expect("room")));
    assert!(matches!(ch.try_send(Value::Int(2), &d), TrySend::Sent));
    assert!(d.block(1, demand(&ch)).is_none());
    // A receive makes room.
    assert_eq!(try_value(&ch, &d), Some(1));
    assert_eq!(d.woken(), [1]);
    assert!(asked(resumed(&d, 1)));
}

#[test]
fn a_close_tells_a_feeder_that_nobody_will_ask() {
    let d = Double::new();
    let ch = Channel::new(0, 0);
    assert!(d.block(1, demand(&ch)).is_none());
    assert!(ch.close(Close::default(), &d));
    assert_eq!(d.woken(), [1]);
    assert!(matches!(resumed(&d, 1), Fired::Arm(0, Outcome::Closed(_))));
    // A feeder that begins to wait on a closed channel learns it at once.
    assert!(matches!(
        d.block(2, demand(&ch)),
        Some(Fired::Arm(0, Outcome::Closed(_)))
    ));
}

#[test]
fn a_feeder_that_is_cancelled_or_dropped_leaves_no_waiter() {
    let d = Double::new();
    let ch = Channel::new(0, 0);
    assert!(d.block(1, demand(&ch)).is_none());
    assert!(d.cancel(1));
    assert!(matches!(d.resume(1), Resumed::Cancelled));
    assert!(d.block(2, demand(&ch)).is_none());
    d.drop_task(2);
    assert_eq!(ch.feeders(), 0);
    // An ask now wakes nobody.
    assert_eq!(try_value(&ch, &d), None);
    assert_eq!(d.woken(), [1]);
}

#[test]
fn a_drained_channel_lets_its_feeder_fill_the_buffer_and_no_more() {
    let d = Double::new();
    let ch = Channel::fed(0, 2, 0);
    assert!(d.block(1, demand(&ch)).is_none());
    // Its reader reads it to the end: the feeder goes on unasked.
    ch.drain(&d);
    assert_eq!(d.woken(), [1]);
    assert!(asked(resumed(&d, 1)));
    for value in 1..=2 {
        assert!(matches!(ch.try_send(Value::Int(value), &d), TrySend::Sent));
    }
    // The buffer is full: the feeder waits for room.
    assert!(d.block(1, demand(&ch)).is_none());
    assert_eq!(try_value(&ch, &d), Some(1));
    assert_eq!(d.woken(), [1]);
    assert!(asked(resumed(&d, 1)));
}

/// A drained channel of four whose feeder filled it and waits for room.
fn full_of_four(d: &Double) -> Arc<Channel> {
    let ch = Channel::fed(0, 4, 0);
    ch.drain(d);
    for value in 1..=4 {
        assert!(matches!(ch.try_send(Value::Int(value), d), TrySend::Sent));
    }
    assert!(d.block(1, demand(&ch)).is_none());
    ch
}

#[test]
fn a_feeder_that_waits_for_room_is_woken_when_half_the_buffer_is_free() {
    let d = Double::new();
    let ch = full_of_four(&d);
    let slice = channel::Holding::begin();
    // One value taken in a slice: the feeder is held back.
    assert_eq!(try_value(&ch, &d), Some(1));
    assert!(d.woken().is_empty());
    // Half the buffer free: it is woken, to fill the half in one go.
    assert_eq!(try_value(&ch, &d), Some(2));
    assert_eq!(d.woken(), [1]);
    assert!(asked(resumed(&d, 1)));
    slice.end(&d);
    assert!(d.woken().is_empty());
}

#[test]
fn the_end_of_the_slice_wakes_the_feeder_it_held_back() {
    let d = Double::new();
    let ch = full_of_four(&d);
    let slice = channel::Holding::begin();
    assert_eq!(try_value(&ch, &d), Some(1));
    assert!(d.woken().is_empty());
    // The slice ends (its task waits for something else, or ends): the
    // feeder goes on with the room there is.
    slice.end(&d);
    assert_eq!(d.woken(), [1]);
    assert!(asked(resumed(&d, 1)));
}

#[test]
fn a_thread_that_is_about_to_wait_wakes_the_feeder_it_held_back() {
    let d = Double::new();
    let ch = full_of_four(&d);
    let slice = channel::Holding::begin();
    assert_eq!(try_value(&ch, &d), Some(1));
    channel::let_go_held(&d);
    assert_eq!(d.woken(), [1]);
    assert!(asked(resumed(&d, 1)));
    // The slice goes on, holding back afresh.
    assert!(matches!(ch.try_send(Value::Int(5), &d), TrySend::Sent));
    assert!(d.block(1, demand(&ch)).is_none());
    assert_eq!(try_value(&ch, &d), Some(2));
    assert!(d.woken().is_empty());
    slice.end(&d);
    assert_eq!(d.woken(), [1]);
}

#[test]
fn a_receive_arm_that_takes_a_value_holds_the_feeder_back_until_the_slice_ends() {
    let d = Double::new();
    let ch = full_of_four(&d);
    let slice = channel::Holding::begin();
    // A receive or a select that finds a value takes it at once.
    let fired = d.block(2, recv(&ch)).expect("a value");
    assert_eq!(received(fired), (0, 1));
    let (other, input) = (Channel::new(1, 0), ch.clone());
    let select = Wait::new(vec![Arm::Recv(other), Arm::Recv(input)]);
    assert_eq!(received(d.block(2, select).expect("a value")), (1, 2));
    assert_eq!(d.woken(), [1]);
    assert!(asked(resumed(&d, 1)));
    for value in 5..=6 {
        assert!(matches!(ch.try_send(Value::Int(value), &d), TrySend::Sent));
    }
    assert!(d.block(1, demand(&ch)).is_none());
    assert_eq!(received(d.block(2, recv(&ch)).expect("a value")), (0, 3));
    assert!(d.woken().is_empty());
    slice.end(&d);
    assert_eq!(d.woken(), [1]);
}

#[test]
fn a_task_slice_holds_back_until_it_returns_and_its_park_holds_nothing() {
    let d = Double::new();
    let ch = full_of_four(&d);
    // The slice takes one value: held back until the slice returns.
    let (taken, outside) = channel::task_slice(&d, || {
        let taken = try_value(&ch, &d);
        assert!(d.woken().is_empty());
        taken
    });
    assert_eq!(taken, Some(1));
    assert_eq!(d.woken(), [1]);
    assert!(asked(resumed(&d, 1)));
    // The task's park takes a value at once: the feeder is woken then.
    assert!(matches!(ch.try_send(Value::Int(5), &d), TrySend::Sent));
    assert!(d.block(1, demand(&ch)).is_none());
    assert_eq!(received(d.block(2, recv(&ch)).expect("a value")), (0, 2));
    assert_eq!(d.woken(), [1]);
    drop(outside);
}

#[test]
fn a_task_run_by_a_waiting_thread_holds_nothing_on_that_thread_s_list() {
    let d = Double::new();
    let ch = full_of_four(&d);
    // The program's thread runs code (its own list is open), then waits
    // and, with no worker, runs a task itself.
    let thread = channel::Holding::begin();
    channel::let_go_held(&d);
    let ((), outside) = channel::task_slice(&d, || {});
    // The task's park takes a value from the full buffer: nobody would let
    // go of the waiting thread's list, so the feeder is woken now.
    assert_eq!(received(d.block(2, recv(&ch)).expect("a value")), (0, 1));
    assert_eq!(d.woken(), [1]);
    assert!(asked(resumed(&d, 1)));
    drop(outside);
    thread.end(&d);
    assert!(d.woken().is_empty());
}

/// A drained channel `id` of eight whose feeder, task `task`, filled it
/// and waits for room.
fn full_of_eight(d: &Double, id: usize, task: u64) -> Arc<Channel> {
    let ch = Channel::fed(id, 8, 0);
    ch.drain(d);
    for value in 1..=8 {
        assert!(matches!(ch.try_send(Value::Int(value), d), TrySend::Sent));
    }
    assert!(d.block(task, demand(&ch)).is_none());
    ch
}

#[test]
fn a_slice_that_takes_from_two_streams_in_turn_lists_each_once() {
    let d = Double::new();
    let (a, b) = (full_of_eight(&d, 0, 1), full_of_eight(&d, 1, 2));
    let slice = channel::Holding::begin();
    for value in 1..=3 {
        assert_eq!(try_value(&a, &d), Some(value));
        assert_eq!(try_value(&b, &d), Some(value));
    }
    assert!(d.woken().is_empty());
    assert_eq!(channel::held_count(), 2);
    slice.end(&d);
    let mut woken = d.woken();
    woken.sort();
    assert_eq!(woken, [1, 2]);
}

#[test]
fn a_take_where_no_slice_runs_wakes_the_feeder_at_once() {
    let d = Double::new();
    let ch = full_of_four(&d);
    assert_eq!(try_value(&ch, &d), Some(1));
    assert_eq!(d.woken(), [1]);
    assert!(asked(resumed(&d, 1)));
}

#[test]
fn a_feeder_held_back_learns_of_a_close_at_once() {
    let d = Double::new();
    let ch = full_of_four(&d);
    let slice = channel::Holding::begin();
    assert_eq!(try_value(&ch, &d), Some(1));
    assert!(ch.close(Close::default(), &d));
    assert_eq!(d.woken(), [1]);
    assert!(matches!(resumed(&d, 1), Fired::Arm(0, Outcome::Closed(_))));
    slice.end(&d);
    assert!(d.woken().is_empty());
}

#[test]
fn room_in_a_channel_that_is_not_drained_wakes_no_feeder() {
    let d = Double::new();
    let ch = Channel::fed(0, 2, 0);
    // A value in the buffer that a reader once asked for.
    assert_eq!(try_value(&ch, &d), None);
    assert!(matches!(ch.try_send(Value::Int(1), &d), TrySend::Sent));
    assert!(d.block(1, demand(&ch)).is_none());
    // Taking it makes room, but nobody asked for another.
    assert_eq!(try_value(&ch, &d), Some(1));
    assert!(d.woken().is_empty());
}

#[test]
fn the_first_drain_drains_what_feeds_the_channel() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let d = Double::new();
    let (ch, input) = (Channel::fed(0, 2, 0), Channel::fed(1, 2, 0));
    let drains = Arc::new(AtomicUsize::new(0));
    let (counted, fed) = (drains.clone(), input.clone());
    let (uncounted, unfed) = (drains.clone(), input.clone());
    ch.drain_feeder_with(
        move |wake| {
            counted.fetch_add(1, Ordering::SeqCst);
            fed.drain(wake);
        },
        move || {
            uncounted.fetch_add(1, Ordering::SeqCst);
            unfed.undrain();
        },
    );
    ch.drain(&d);
    ch.drain(&d);
    assert_eq!(drains.load(Ordering::SeqCst), 1);
    assert!(input.is_draining());
    // One of its two readers stops before the end: the other still
    // drains it. When the last stops, what feeds it is drained no more.
    ch.undrain();
    assert!(ch.is_draining() && input.is_draining());
    ch.undrain();
    assert!(!ch.is_draining() && !input.is_draining());
    assert_eq!(drains.load(Ordering::SeqCst), 2);
}

#[test]
fn a_channel_whose_last_drainer_stopped_lets_its_feeder_fill_no_more() {
    let d = Double::new();
    let ch = Channel::fed(0, 4, 0);
    ch.drain(&d);
    assert!(matches!(ch.try_send(Value::Int(1), &d), TrySend::Sent));
    ch.undrain();
    // Room, but nobody asks: the feeder waits.
    assert!(d.block(1, demand(&ch)).is_none());
    assert!(d.woken().is_empty());
}

#[test]
fn a_select_asks_each_channel_it_finds_empty() {
    let d = Double::new();
    let (a, b) = (Channel::new(0, 0), Channel::new(1, 0));
    assert!(d.block(1, demand(&a)).is_none());
    assert!(d.block(2, demand(&b)).is_none());
    assert!(d.block(3, select_recv(&a, &b)).is_none());
    assert_eq!(d.woken(), [1, 2]);
    assert!(asked(resumed(&d, 1)));
    assert!(asked(resumed(&d, 2)));
    // The first value ends the select; the other waits for a later read.
    assert!(matches!(a.try_send(Value::Int(1), &d), TrySend::Sent));
    assert!(matches!(b.try_send(Value::Int(2), &d), TrySend::Full(_)));
    assert_eq!(received(resumed(&d, 3)), (0, 1));
}

/// Letting go of the last channel of a chain of fed channels (it is
/// dropped) lets go of every channel that feeds it, up the chain and
/// across a feeder with two inputs, at once and each once, though the
/// feeders still hold their inputs (`Channel::let_go_of_feeders`): a
/// stage holds its inputs until it has stopped, and the failure of a
/// stage up the chain is dismissed as the end of the chain is let go of,
/// not when the deferred stops have run.
#[test]
fn letting_go_of_the_end_of_a_chain_lets_go_of_every_feeder_once() {
    use std::sync::Weak;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let chain: Vec<Arc<Channel>> = (0..4).map(|id| Channel::fed(id, 2, 0)).collect();
    // 0 is fed by 1, 1 by 2 and 3.
    let feeds: [&[usize]; 4] = [&[1], &[2, 3], &[], &[]];
    let let_go: Vec<Arc<AtomicUsize>> = (0..4).map(|_| Arc::default()).collect();
    for (id, channel) in chain.iter().enumerate() {
        let (count, once) = (let_go[id].clone(), AtomicBool::new(false));
        let inputs: Vec<Weak<Channel>> = feeds[id]
            .iter()
            .map(|&i| Arc::downgrade(&chain[i]))
            .collect();
        channel.stop_feeder_with(
            move || match once.swap(true, Ordering::SeqCst) {
                true => Vec::new(),
                false => {
                    count.fetch_add(1, Ordering::SeqCst);
                    inputs.iter().filter_map(Weak::upgrade).collect()
                }
            },
            |_| {},
        );
    }
    let counts = || {
        let_go
            .iter()
            .map(|n| n.load(Ordering::SeqCst))
            .collect::<Vec<_>>()
    };
    let mut chain = chain.into_iter();
    drop(chain.next());
    assert_eq!(counts(), [1, 1, 1, 1]);
    // The others, dropped later (their stages have stopped), let go of
    // nothing more.
    drop(chain);
    assert_eq!(counts(), [1, 1, 1, 1]);
}

/// A reader that cuts a feeder's output stops the feeder before the
/// output closes: the stop takes hold of what it cuts with it while the
/// feeder still holds it. (Closed first, a stage that the close woke let
/// go of its inputs, the stop found none to cut, and the stage before it
/// was stopped later, from wherever its output was dropped: a
/// `stream.buffered` took a value sent after `channel.close` had
/// returned.)
#[test]
fn a_cut_stops_the_feeder_before_the_output_closes() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let d = Double::new();
    let out = Channel::fed(0, 2, 0);
    let open_at_the_stop = Arc::new(AtomicBool::new(false));
    let (flag, watched) = (open_at_the_stop.clone(), Arc::downgrade(&out));
    out.stop_feeder_with(Vec::new, move |cut| {
        let open = watched.upgrade().is_some_and(|out| !out.is_closed());
        flag.store(cut && open, Ordering::SeqCst);
    });
    out.abandon(&d);
    assert!(
        open_at_the_stop.load(Ordering::SeqCst),
        "the output closed before the stop"
    );
    assert!(out.is_closed());
}

/// A receive by a task whose cancel is set takes nothing, though a value
/// is there: the flag is read under the lock of the channel, so a value
/// sent after the cancel was set is never taken. Without a stop, or with
/// one not set, it is a receive.
#[test]
fn a_receive_of_a_stopped_task_takes_nothing() {
    use std::sync::atomic::AtomicBool;

    let d = Double::new();
    let ch = Channel::new(0, 2);
    assert!(matches!(ch.try_send(Value::Int(1), &d), TrySend::Sent));
    let stop = AtomicBool::new(true);
    assert!(ch.try_receive_unless(Some(&stop), &d).is_none());
    assert_eq!(ch.len(), 1, "the value stays");
    stop.store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        ch.try_receive_unless(Some(&stop), &d),
        Some(TryReceive::Value(Value::Int(1)))
    ));
    assert!(matches!(ch.try_receive(&d), TryReceive::Empty));
}

// ── Threads ─────────────────────────────────────────────────────────

/// Four threads cross two rendezvous channels with selects whose arms
/// are in opposite orders. Every value sent is received exactly once,
/// and the test ends: no lock order is violated and no wake is lost.
#[test]
fn selects_on_threads_deliver_every_value_once() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::{self, Thread};

    const ROUNDS: i64 = 2_000;

    /// Each task is a thread; a wake unparks it.
    struct Threads {
        threads: parking_lot::Mutex<Vec<Option<Thread>>>,
        woken: Vec<AtomicBool>,
    }
    impl Wake for Threads {
        fn wake(&self, task: TaskId) {
            let task = task.0 as usize;
            assert!(!self.woken[task].swap(true, Ordering::SeqCst), "two wakes");
            let thread = self.threads.lock()[task].clone();
            thread.expect("a task's thread is known").unpark();
        }
    }
    impl Threads {
        fn wait(&self, task: usize, wait: Wait, timer: &Arc<Timer>) -> Fired {
            let parked = match park(TaskId(task as u64), wait, timer, self) {
                Park::Ready(fired) => return fired,
                Park::Parked(parked) => parked,
                Park::Cancelled => panic!("nobody cancels"),
                Park::Expired => panic!("no task has a deadline"),
            };
            if parked.token().commit() {
                while !self.woken[task].swap(false, Ordering::SeqCst) {
                    thread::park();
                }
            }
            match parked.finish() {
                Ok(Resumed::Fired(fired)) => fired,
                _ => panic!("woken with the wait open, or cancelled"),
            }
        }
    }

    let sched = Arc::new(Threads {
        threads: parking_lot::Mutex::new(vec![None; 4]),
        woken: (0..4).map(|_| AtomicBool::new(false)).collect(),
    });
    let timer = Double::new().timer;
    let (a, b) = (Channel::new(0, 0), Channel::new(1, 0));

    let handles: Vec<_> = (0..4usize)
        .map(|task| {
            let (sched, timer) = (sched.clone(), timer.clone());
            let (first, second) = if task % 2 == 0 {
                (a.clone(), b.clone())
            } else {
                (b.clone(), a.clone())
            };
            thread::spawn(move || {
                sched.threads.lock()[task] = Some(thread::current());
                let mut got = Vec::new();
                for round in 0..ROUNDS {
                    if task < 2 {
                        let value = Value::Int(task as i64 * ROUNDS + round);
                        let arms = vec![
                            Arm::Send(first.clone(), value.clone()),
                            Arm::Send(second.clone(), value),
                        ];
                        let fired = sched.wait(task, Wait::new(arms), &timer);
                        assert!(matches!(fired, Fired::Arm(_, Outcome::Sent)));
                    } else {
                        let arms = vec![Arm::Recv(first.clone()), Arm::Recv(second.clone())];
                        got.push(received(sched.wait(task, Wait::new(arms), &timer)).1);
                    }
                }
                got
            })
        })
        .collect();

    let mut got: Vec<i64> = handles
        .into_iter()
        .flat_map(|handle| handle.join().expect("no thread panicked"))
        .collect();
    got.sort_unstable();
    assert_eq!(got, (0..2 * ROUNDS).collect::<Vec<_>>());
    assert_eq!((a.queued(), b.queued()), ((0, 0), (0, 0)));
}

/// A capacity is a limit, not memory taken up front (as
/// docs/stdlib/channel-task.md says of `channel.new`): a channel of the
/// largest capacity has room for no value until one is sent, and the
/// room grows with what it holds, not with its capacity.
#[test]
fn a_large_capacity_takes_no_memory_up_front() {
    let channel = Channel::new(1, crate::value::MAX_COLLECTION_LEN);
    assert_eq!(channel.buffer_room(), 0);
    let double = Double::new();
    for value in 0..3 {
        assert!(
            double.block(1, send(&channel, value)).is_some(),
            "the send waits"
        );
    }
    assert!(channel.buffer_room() < 1000, "{}", channel.buffer_room());
}

// ── A stage's output, looked at through its wait ─────────────────────

/// A stage's output and where the stage counts its holds of it, with a
/// reader that holds the output.
fn stage_output() -> (
    Arc<crate::scheduler::Scheduler>,
    Arc<Channel>,
    Arc<super::channel::OwnHolds>,
) {
    let scheduler = crate::vm::Vm::new(crate::HostIo::process())
        .scheduler()
        .clone();
    let reader = Channel::fed(0, 1, 0);
    let holds = super::channel::OwnHolds::new(&reader, &scheduler);
    (scheduler, reader, holds)
}

fn is_busy(holds: &super::channel::OwnHolds) -> bool {
    matches!(holds.holders(), super::channel::Holders::Busy(_))
}

/// A look at the output through the wait of its stage (the source of a
/// `Demand` arm, after the wait has begun) holds it as the stage does:
/// counted. A call that asks who holds the stream meanwhile waits for
/// the look to end. Uncounted, the look could be the last holder of a
/// stream whose reader had just let it go: the call found it held, took
/// it for a stream handed on, and returned while its stage still ran.
#[test]
fn a_look_through_a_stage_s_wait_is_a_counted_hold_of_its_output() {
    let (_scheduler, reader, holds) = stage_output();
    let weak = Arc::downgrade(&reader);
    let busy = super::wait::demanded(&weak, Some(&holds), |_| is_busy(&holds));
    assert_eq!(busy, Some(true));
    assert!(matches!(holds.holders(), super::channel::Holders::Held));
    drop(reader);
    assert!(matches!(holds.holders(), super::channel::Holders::Gone));
    assert_eq!(super::wait::demanded(&weak, Some(&holds), |_| ()), None);
    assert!(!is_busy(&holds));
}

/// The counts a wait to be asked takes of the stage's holds are all given
/// back: while it waits, after a look at whether it ends by itself, and
/// once it is over; and while it waits the stage holds nothing.
#[test]
fn a_wait_to_be_asked_gives_back_every_count_it_took() {
    let d = Double::new();
    let (_scheduler, reader, holds) = stage_output();
    let (out, own) = holds.hold().expect("the reader holds the output");
    assert!(is_busy(&holds));
    let parked = park_only(&d, 1, Wait::new(vec![Arm::Demand(out, Some(own))]));
    assert!(matches!(holds.holders(), super::channel::Holders::Held));
    assert!(!parked.sources()[0].ends_by_itself());
    assert!(matches!(holds.holders(), super::channel::Holders::Held));
    drop(parked);
    assert!(matches!(holds.holders(), super::channel::Holders::Held));
    drop(reader);
    assert!(matches!(holds.holders(), super::channel::Holders::Gone));
}

/// The registry asks whether a wait ends by itself under its own locks
/// (`Parking::park`, the scheduler's look at the tasks that wait). For a
/// wait to be asked the answer takes no hold of the stage's output: a
/// counted hold, given back, could wake a task that waits for the stage to
/// let go, and that wake takes a lock of the registry, a second time on
/// that thread.
#[test]
fn whether_a_wait_to_be_asked_ends_by_itself_takes_no_hold_of_the_output() {
    let d = Double::new();
    let (_scheduler, reader, holds) = stage_output();
    let (out, own) = holds.hold().expect("the reader holds the output");
    let parked = park_only(&d, 1, Wait::new(vec![Arm::Demand(out, Some(own))]));
    let taken = holds.taken();
    assert!(!parked.sources()[0].ends_by_itself());
    assert_eq!(holds.taken(), taken, "the look took a hold of the output");
    drop(parked);
    drop(reader);
}
