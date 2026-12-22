//! Test suite: the `postgres` module against a PostgreSQL server.
//!
//! A case is a silt program in this directory with the output it must
//! write, `<case>.silt` and `<case>.stdout`, run through the built `silt`
//! binary as a user would run it. The program takes the server's URL
//! from the environment variable `SILT_TEST_POSTGRES_URL`.
//!
//! Without the variable there is no server to ask: a case then says on
//! stderr that it was skipped, and passes. In CI (`CI` is set) it fails
//! instead: there the job that runs this suite starts the server and
//! sets the variable, and a run that tested nothing must not be green.
//! `tests/README.md` says how to run the suite.
//!
//! A case whose first lines are `-- env: NAME=value` runs with those
//! variables set; one whose first lines have `-- exit: N` ends with that
//! status (else 0), and its stderr is `<case>.stderr` if that exists
//! (else empty).
//!
//! The example of docs/stdlib/postgres.md is a case too: the program and
//! the output the page shows (`the_docs_example`).

#![cfg(feature = "postgres")]

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// The variable that holds the server's URL.
const URL: &str = "SILT_TEST_POSTGRES_URL";

/// A case that has not exited after this long has failed.
const CASE_TIMEOUT: Duration = Duration::from_secs(60);

fn cases_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/database")
}

/// Whether there is a server to run a case against. Without one the
/// case is skipped, with a line on stderr, except in CI, where that is
/// a failure.
fn server_is_named() -> bool {
    if std::env::var_os(URL).is_some_and(|url| !url.is_empty()) {
        return true;
    }
    assert!(
        std::env::var_os("CI").is_none(),
        "{URL} is not set: in CI a database case is never skipped"
    );
    eprintln!("database case SKIPPED: {URL} is not set (see tests/README.md)");
    false
}

/// Run the case `name` and hold its output against `<name>.stdout`.
fn case(name: &str) {
    if !server_is_named() {
        return;
    }
    let file = format!("{name}.silt");
    let expected = std::fs::read_to_string(cases_dir().join(format!("{name}.stdout")))
        .unwrap_or_else(|e| panic!("{name}.stdout: {e}"));
    let source = std::fs::read_to_string(cases_dir().join(&file)).expect("read the program");
    let header = source.lines().take_while(|line| line.starts_with("-- "));
    let vars: Vec<(String, String)> = header
        .clone()
        .filter_map(|line| line.strip_prefix("-- env: "))
        .map(|var| var.split_once('=').expect("`-- env: NAME=value`"))
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    let mut header = header.filter_map(|line| line.strip_prefix("-- exit: "));
    let exit = header
        .next()
        .map_or(0, |n| n.parse().expect("`-- exit: N`"));
    let stderr = std::fs::read_to_string(cases_dir().join(format!("{name}.stderr")));
    let ending = Ending {
        exit,
        stderr: stderr.unwrap_or_default(),
    };
    run(name, &source, &vars, &expected, &ending);
}

/// How a case ends: its exit status and its stderr.
#[derive(Default)]
struct Ending {
    exit: i32,
    stderr: String,
}

/// The example of docs/stdlib/postgres.md runs, and prints what the
/// page says it prints. It takes the server's URL from `DATABASE_URL`.
#[test]
fn the_docs_example() {
    if !server_is_named() {
        return;
    }
    let page = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/stdlib/postgres.md");
    let page = std::fs::read_to_string(page).expect("read docs/stdlib/postgres.md");
    let example = page
        .split("\n## Example\n")
        .nth(1)
        .expect("an Example section");
    let mut blocks = example.split("```text\n").skip(1);
    let mut block = || {
        let block = blocks.next().expect("a ```text block");
        block.split("```").next().expect("the block").to_string()
    };
    let (source, expected) = (block(), block());
    let url = std::env::var(URL).expect("the server's URL");
    run(
        "the_docs_example",
        &source,
        &[("DATABASE_URL".to_string(), url)],
        &expected,
        &Ending::default(),
    );
}

/// A relay before the server of `url`, on a port of its own: the URL that
/// goes through it. `pass` gets the client's end of each connection and
/// the server's.
fn relay(url: &str, pass: impl Fn(TcpStream, TcpStream) + Send + 'static) -> String {
    let (before, rest) = url.split_once('@').expect("a user in the URL");
    let (server, path) = rest.split_once('/').expect("a database in the URL");
    let server = match server.contains(':') {
        true => server.to_string(),
        false => format!("{server}:5432"),
    };
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port for the relay");
    let port = listener.local_addr().expect("the relay's port").port();
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            pass(client, TcpStream::connect(&server).expect("the server"));
        }
    });
    format!("{before}@127.0.0.1:{port}/{path}")
}

/// On a thread of its own: pass on what `from` sends to `to`, each piece
/// when `look` has seen it, until `look` says no or an end is closed;
/// then `ended`.
fn pass_on(
    mut from: TcpStream,
    mut to: TcpStream,
    mut look: impl FnMut(&[u8]) -> bool + Send + 'static,
    ended: impl FnOnce(TcpStream) + Send + 'static,
) {
    std::thread::spawn(move || {
        let mut buf = [0; 65536];
        while let Ok(n @ 1..) = from.read(&mut buf) {
            if !look(&buf[..n]) || to.write_all(&buf[..n]).is_err() {
                break;
            }
        }
        ended(to);
    });
}

fn has(sent: &[u8], words: &str) -> bool {
    (sent.windows(words.len())).any(|window| window == words.as_bytes())
}

/// A relay ([`relay`]) that passes everything on, until a client has sent
/// `COMMIT` or the words `cut here`: it takes the server's answer to that,
/// so what was sent has run, and closes the client's connection instead of
/// passing the answer on.
fn relay_that_loses_an_answer(url: &str) -> String {
    relay(url, |client, server| {
        let cut = Arc::new(AtomicBool::new(false));
        let cuts = cut.clone();
        let (from, to) = (client.try_clone().unwrap(), server.try_clone().unwrap());
        let sent = move |sent: &[u8]| {
            if has(sent, "COMMIT") || has(sent, "cut here") {
                cuts.store(true, Ordering::SeqCst);
            }
            true
        };
        pass_on(from, to, sent, |to| drop(to.shutdown(Shutdown::Write)));
        let answered = move |_: &[u8]| !cut.load(Ordering::SeqCst);
        pass_on(server, client, answered, |to| {
            drop(to.shutdown(Shutdown::Both))
        });
    })
}

/// A relay ([`relay`]) that holds back what a client sends with the words
/// `hold here` until the server has answered a cancel request that came
/// after it: the request finds no statement to cancel.
fn relay_that_lets_a_cancel_pass(url: &str) -> String {
    let answered = Arc::new((Mutex::new(0), Condvar::new()));
    relay(url, move |client, server| {
        // The first message of a cancel request is its length and this.
        const CANCEL: [u8; 4] = 80877102_u32.to_be_bytes();
        let cancels = Arc::new(AtomicBool::new(false));
        let (is_cancel, waits) = (cancels.clone(), answered.clone());
        let (from, to) = (client.try_clone().unwrap(), server.try_clone().unwrap());
        let mut first = true;
        let sent = move |sent: &[u8]| {
            if std::mem::take(&mut first) && sent.get(4..8) == Some(&CANCEL) {
                is_cancel.store(true, Ordering::SeqCst);
            }
            if has(sent, "hold here") {
                let count = waits.0.lock().unwrap();
                let before = *count;
                drop(waits.1.wait_while(count, |count| *count == before).unwrap());
            }
            true
        };
        pass_on(from, to, sent, |to| drop(to.shutdown(Shutdown::Write)));
        let answered = answered.clone();
        pass_on(
            server,
            client,
            |_| true,
            move |to| {
                let _ = to.shutdown(Shutdown::Both);
                if cancels.load(Ordering::SeqCst) {
                    *answered.0.lock().unwrap() += 1;
                    answered.1.notify_all();
                }
            },
        );
    })
}

/// A deadline that ends a statement of a transaction before the server
/// has the statement: the server does nothing with the cancel request, and
/// is asked again until the statement ends. (It was asked once: the
/// statement ran on, here for ten minutes, and the transaction's next
/// statement and its end waited for it.)
#[test]
fn a_cancel_that_comes_before_its_statement_is_sent_again() {
    if !server_is_named() {
        return;
    }
    let url = std::env::var(URL).expect("the server's URL");
    let source = r#"
import env
import option
import postgres
import task
import time

type N { n: Int }

fn said(answer: Option(Result(Int, postgres.PostgresError))) -> String {
  match answer {
    None -> "the deadline ended it"
    Some(Ok(_)) -> "it ran"
    Some(Err(e)) -> "Err: {e}"
  }
}

fn main() -> Result((), postgres.PostgresError) {
  let pool = postgres.connect_with(
    env.get("HELD") |> option.unwrap_or(""),
    #{ "max_pool_size": 1 },
  )?
  let rest = "SELECT pg_sleep(600) /* hold here */"
  let _ = postgres.query(pool, "SELECT 1 AS n", (), N)?
  let late = task.deadline(time.ms(500)) { -> postgres.transact(pool) { tx -> postgres.execute(tx, rest, ()) } }
  println("a deadline over the transaction: {said(late)}")
  println("the pool's one connection answers: {postgres.query(pool, "SELECT 1 AS n", (), N)?}")
  let done = postgres.transact(pool) { tx ->
    let late = task.deadline(time.ms(500)) { -> postgres.execute(tx, rest, ()) }
    println("a deadline over the statement: {said(late)}")
    println("the next statement: {said(Some(postgres.execute(tx, "SELECT 1", ())))}")
    Ok(1)
  }
  println("the transaction: {said(Some(done))}")
  Ok(())
}
"#;
    let expected = "\
a deadline over the transaction: the deadline ended it
the pool's one connection answers: [N { n: 1 }]
a deadline over the statement: the deadline ended it
the next statement: Err: postgres transaction aborted; rollback required
the transaction: Err: postgres transaction aborted; rollback required
";
    run(
        "a_cancel_that_comes_before_its_statement_is_sent_again",
        source,
        &[("HELD".to_string(), relay_that_lets_a_cancel_pass(&url))],
        expected,
        &Ending::default(),
    );
}

/// A connection lost while the `COMMIT` waits for its answer is
/// `CommitUnknown`: the transaction was committed here, and the program
/// can tell that from the `Closed` of a connection lost before, after
/// which nothing is committed. (0.62.0 said `Closed` for both, and the
/// page that no error stands for a committed transaction.) A commit that
/// the server refuses is the server's error.
#[test]
fn a_connection_lost_during_commit_is_commit_unknown() {
    if !server_is_named() {
        return;
    }
    let url = std::env::var(URL).expect("the server's URL");
    let source = r#"
import env
import list
import option
import postgres

type V { v: Int }

fn said(answer: Result(Int, postgres.PostgresError)) -> String {
  match answer {
    Ok(n) -> "Ok({n})"
    Err(postgres.CommitUnknown) -> "CommitUnknown: {postgres.CommitUnknown}"
    Err(postgres.Closed) -> "Closed"
    Err(postgres.Query(_, code)) -> "Query {code}"
    Err(e) -> "another: {e}"
  }
}

fn main() -> Result((), postgres.PostgresError) {
  let db = postgres.connect(env.get("SILT_TEST_POSTGRES_URL") |> option.unwrap_or(""))?
  let _ = postgres.execute(db, "DROP TABLE IF EXISTS silt_commit_unknown", ())?
  let _ = postgres.execute(
    db,
    "CREATE TABLE silt_commit_unknown (v int8 UNIQUE DEFERRABLE INITIALLY DEFERRED)",
    (),
  )?
  let cut = postgres.connect(env.get("CUT") |> option.unwrap_or(""))?
  let insert = "INSERT INTO silt_commit_unknown VALUES ($1)"
  let lost = postgres.transact(cut) { tx -> postgres.execute(tx, insert, (1,)) }
  println("lost during COMMIT: {said(lost)}")
  let before = postgres.transact(cut) { tx ->
    let _ = postgres.execute(tx, insert, (2,))?
    postgres.execute(tx, "SELECT 'cut here'", ())
  }
  println("lost before it: {said(before)}")
  let unseen = postgres.transact(cut) { tx ->
    let n = postgres.execute(tx, insert, (3,))?
    let _ = postgres.execute(tx, "SELECT 'cut here'", ())
    Ok(n)
  }
  println("lost before it, and the callback says Ok: {said(unseen)}")
  let twice = postgres.transact(db) { tx -> postgres.execute(tx, insert, (1,)) }
  println("refused by the server: {said(twice)}")
  let rows = postgres.query(db, "SELECT v FROM silt_commit_unknown ORDER BY v", (), V)?
  println("in the table: {list.map(rows) { row -> row.v }}")
  let _ = postgres.execute(db, "DROP TABLE silt_commit_unknown", ())?
  Ok(())
}
"#;
    let expected = "\
lost during COMMIT: CommitUnknown: postgres connection lost during COMMIT: whether the transaction was committed is not known
lost before it: Closed
lost before it, and the callback says Ok: Closed
refused by the server: Query 23505
in the table: [1]
";
    run(
        "a_connection_lost_during_commit_is_commit_unknown",
        source,
        &[("CUT".to_string(), relay_that_loses_an_answer(&url))],
        expected,
        &Ending::default(),
    );
}

/// Run the program `source` as `<name>.silt`, with the environment
/// variables `vars`, and hold its output against `expected` and its end
/// against `ending`.
fn run(name: &str, source: &str, vars: &[(String, String)], expected: &str, ending: &Ending) {
    let file = format!("{name}.silt");
    // The program runs in a directory of its own, so nothing `silt`
    // writes lands in the source tree.
    let scratch = std::env::temp_dir().join(format!("silt-database-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).expect("create scratch dir");
    std::fs::write(scratch.join(&file), source).expect("write the program");

    let mut child = Command::new(env!("CARGO_BIN_EXE_silt"))
        .args(["run", &file])
        .envs(vars.iter().map(|(name, value)| (name, value)))
        .current_dir(&scratch)
        .env("NO_COLOR", "1")
        .env_remove("FORCE_COLOR")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn silt");
    // Read the pipes on their own threads so a large output cannot block
    // the child while this thread waits for it.
    let mut out_pipe = child.stdout.take().expect("stdout");
    let mut err_pipe = child.stderr.take().expect("stderr");
    let out_reader = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = out_pipe.read_to_end(&mut s);
        s
    });
    let err_reader = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = err_pipe.read_to_end(&mut s);
        s
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait().expect("try_wait") {
            Some(status) => break Some(status),
            None if started.elapsed() >= CASE_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    let stdout = String::from_utf8_lossy(&out_reader.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&err_reader.join().unwrap_or_default()).into_owned();
    let _ = std::fs::remove_dir_all(&scratch);

    let shown = format!("--- stdout\n{stdout}--- stderr\n{stderr}");
    let Some(status) = status else {
        panic!("{file} did not exit within {CASE_TIMEOUT:?}\n{shown}");
    };
    assert_eq!(
        status.code(),
        Some(ending.exit),
        "{file}: exit status\n{shown}"
    );
    assert_eq!(stderr, ending.stderr, "{file}: stderr\n{shown}");
    assert_eq!(stdout, expected, "{file}: stdout\n{shown}");
}

/// One test for each listed case, and one that holds the list against
/// the directory.
macro_rules! cases {
    ($($name:ident),* $(,)?) => {
        $(
            #[test]
            fn $name() {
                case(stringify!($name));
            }
        )*

        /// Every program in the directory is a case above, and every
        /// case has its program: a file that nobody runs holds nothing.
        #[test]
        fn every_program_is_a_case() {
            let mut listed = vec![$(format!("{}.silt", stringify!($name))),*];
            listed.sort();
            let mut found: Vec<String> = std::fs::read_dir(cases_dir())
                .expect("read tests/database")
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|file| file.ends_with(".silt"))
                .collect();
            found.sort();
            assert_eq!(found, listed);
        }
    };
}

cases!(
    select_one,
    cancel_of_a_statement_in_flight,
    cancelled_task_starts_no_statement,
    deadline_over_a_statement_in_flight,
    stream_closed_by_its_receiver,
    errors_of_statements,
    connect_errors,
    connect_to_a_server_that_never_answers,
    stream_left_unread,
    stream_of_a_cancelled_reader,
    stream_left_unread_in_a_transaction,
    cancel_of_a_statement_in_a_transaction,
    deadline_over_a_statement_in_a_transaction,
    deadline_while_waiting_for_a_connection,
    cancel_request_reaches_no_other_statement,
    io_timeout_leaves_a_commit_alone,
    transaction_used_after_its_end,
    aborted_transaction_is_not_committed,
    callback_deadline_aborts_its_transaction,
    rows_of_every_decoded_type,
    rows_that_do_not_fit,
    bytes_as_a_field_or_in_a_list_is_read,
    a_record_in_a_field_decodes_an_enum_by_json_s_rules,
    parameters_of_every_type,
    execute_counts_and_returning,
    stream_and_cursor_of_a_record_type,
    a_parameter_that_cannot_be_sent,
    dates_go_back_as_they_were_read,
    an_instant_is_a_timestamptz,
    a_pool_opens_connections_when_it_needs_them,
    a_channel_is_notified_under_the_name_it_was_listened_on,
    a_connection_the_server_ended_is_not_taken,
    a_statement_that_never_got_the_connection_gives_up,
    a_statement_behind_its_own_unread_stream_fails,
    a_cursor_ends_at_a_batch_that_fails,
    a_statement_right_after_the_server_ends_its_sessions_runs,
    a_listen_nobody_waits_for_gives_its_connection_back,
    a_listener_left_open_ends_with_its_program,
    a_listener_ends_when_its_pool_is_closed,
    a_listener_whose_connection_is_lost_says_so,
    a_document_silt_does_not_read_says_why,
    a_document_of_the_most_levels_is_read,
    a_connect_nobody_waits_for_leaves_no_session,
    a_pool_statement_without_its_connection_is_not_sent,
    a_parameter_is_written_as_its_json_encode_impl_says,
    a_field_is_decoded_by_its_json_decode_impl,
    a_generic_type_with_an_impl_is_decoded_by_it,
    an_impl_error_in_a_field_is_the_columns_type_mismatch,
    a_row_type_with_an_impl_is_decoded_by_it,
    a_stream_ends_at_an_impls_error,
    channel_each_raises_the_failure_of_a_streams_impl,
    channel_receive_raises_the_failure_of_a_streams_impl,
    a_stream_with_impls_keeps_its_rows_errors_and_end,
    a_streams_impl_that_fails_after_many_rows_fails_their_reader,
    a_stream_with_impls_ends_with_its_reader,
    a_stream_gives_its_connection_back_however_its_reader_ends,
    a_stream_with_impls_gives_its_connection_back_however_its_reader_ends,
    a_stream_of_a_transaction_ends_with_its_reader,
    a_stream_cut_by_the_end_of_its_transaction_says_so,
    a_stream_with_impls_sends_each_row_when_it_is_finished,
    a_streams_impl_that_calls_env_set_fails_its_reader,
    a_stream_whose_impl_waits_forever_is_a_deadlock,
    a_statement_behind_its_own_unread_stream_of_impls_fails,
    json_cells_of_every_shape,
    a_json_array_with_a_number_beyond_float_is_a_type_mismatch,
    json_cell_parts_are_decoded_by_their_impls_in_order,
    transaction_control_on_a_pool_is_refused,
    transaction_control_inside_transact_is_refused,
    a_connection_goes_back_to_the_pool_reset,
    a_session_the_reset_refuses_is_never_handed_out,
    a_copy_or_a_deallocate_leaves_no_harm_for_the_next_statement,
    a_row_type_past_the_limits_on_a_route_is_the_querys_err,
    a_stream_read_to_its_end_in_its_transaction_ends_cleanly,
);
