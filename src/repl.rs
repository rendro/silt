use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use rustyline::completion::{Completer, Pair};
use rustyline::error::ReadlineError;
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::history::DefaultHistory;
use rustyline::validate::Validator;
use rustyline::{Context, Editor, Helper};

use crate::builtins::registry::docs::signature_block;
use crate::cli::println;
use crate::defs::ModuleId;
use crate::diagnostic::{Diagnostic, FilesFrom, render_human};
use crate::intern;
use crate::lexer::Lexer;
use crate::session::{Config, Entry, LockPolicy, ProjectSetup, Session};
use crate::source::{FileId, SourceMap, Span};
use crate::typechecker::names::Binding;
use crate::types::{Pred, Scheme, Type, substitute_vars};
use crate::value::Value;
use crate::vm::Vm;

/// Compute the path to the REPL history file.
///
/// Resolution order (first match wins):
/// 1. `$SILT_HISTORY_FILE` if set — lets tests and power users override.
/// 2. `$XDG_DATA_HOME/silt/history` on Linux/macOS if `XDG_DATA_HOME` is set.
/// 3. `$HOME/.local/share/silt/history` on Linux/macOS.
/// 4. `%APPDATA%\silt\history` on Windows.
/// 5. `None` — caller should skip history load/save gracefully.
///
/// The parent directory is created on a best-effort basis; errors are ignored.
fn history_path() -> Option<PathBuf> {
    // Explicit override wins over everything else.
    if let Ok(p) = std::env::var("SILT_HISTORY_FILE")
        && !p.is_empty()
    {
        let path = PathBuf::from(p);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        return Some(path);
    }

    #[cfg(target_os = "windows")]
    {
        if let Ok(appdata) = std::env::var("APPDATA")
            && !appdata.is_empty()
        {
            let mut p = PathBuf::from(appdata);
            p.push("silt");
            let _ = std::fs::create_dir_all(&p);
            p.push("history");
            return Some(p);
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
            && !xdg.is_empty()
        {
            let mut p = PathBuf::from(xdg);
            p.push("silt");
            let _ = std::fs::create_dir_all(&p);
            p.push("history");
            return Some(p);
        }
        if let Ok(home) = std::env::var("HOME")
            && !home.is_empty()
        {
            let mut p = PathBuf::from(home);
            p.push(".local");
            p.push("share");
            p.push("silt");
            let _ = std::fs::create_dir_all(&p);
            p.push("history");
            return Some(p);
        }
    }

    None
}

// ── Tab completion helper ───────────────────────────────────────────

struct SiltHelper {
    /// The session, asked for its names when `<Tab>` is pressed: an
    /// entry does not pay for a list that nobody may ask for.
    repl: Rc<RefCell<Repl>>,
}

impl Completer for SiltHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        let (start, names) = self.repl.borrow().completions_at(line, pos);
        let matches: Vec<Pair> = (names.into_iter())
            .map(|n| Pair {
                display: n.clone(),
                replacement: n,
            })
            .collect();
        Ok((start, matches))
    }
}

impl Hinter for SiltHelper {
    type Hint = String;
}
impl Highlighter for SiltHelper {}
impl Validator for SiltHelper {}
impl Helper for SiltHelper {}

// ── REPL ────────────────────────────────────────────────────────────

pub(crate) fn run_repl() {
    let cwd = std::env::current_dir().unwrap_or_default();
    let repl = Rc::new(RefCell::new(Repl::new(ProjectSetup::Discover(cwd))));
    let helper = SiltHelper { repl: repl.clone() };

    let mut rl: Editor<SiltHelper, DefaultHistory> = match Editor::new() {
        Ok(editor) => editor,
        Err(err) => {
            eprintln!("silt repl: failed to initialize terminal: {err}");
            crate::scheduler::exit_with_status(1);
        }
    };
    rl.set_helper(Some(helper));
    // A SIGINT from outside (`kill -INT`) while the prompt waits ends the
    // read as Ctrl-C at the keyboard does: the entry is dropped and a
    // fresh prompt shown. The editor notes the signal in a pipe, and
    // watches that pipe only while it also waits for an external
    // printer: without one, the read of the terminal retries the
    // interrupted read and the signal is lost (the typed text stays and
    // the next keys go on with it). The printer is kept for the session
    // and never used.
    #[cfg(unix)]
    let _sigint_watch = rl.create_external_printer().ok();
    let history_path = history_path();
    if let Some(ref p) = history_path {
        let _ = rl.load_history(p);
    }

    // The failures that nothing reads (a stream stage's whose output
    // nobody reads) are taken and shown when the session ends
    // (`report_task_failures`), rendered for the REPL instead of by the
    // scheduler. Not after each input: the stage may still be bound, and
    // a later input may read it.
    repl.borrow().vm.collect_unread_failures();

    println!("Silt REPL (type :quit to exit, :help for commands)");
    let problems = repl.borrow_mut().project_problems();
    for d in problems {
        eprintln!("{}", repl.borrow().render(&d));
    }

    let mut buffer = String::new();
    // Whether the entry being read is open because a delimiter, a
    // string or a block comment of it is (not because a line ended in
    // an operator).
    let mut delimiter_open = false;
    // Whether the entry being read is the expression of a `:type`
    // command, which more lines can finish as they can any entry.
    let mut typing = false;
    // Input that is not typed at a terminal (a pipe, a file) is read as
    // a file is: a line that starts with an operator that goes on with
    // the line above (`|>`, `.`) goes on with the entry before it
    // (`next_line_goes_on`). Its lines are read through the stdin the
    // entries' programs read.
    let piped = {
        use std::io::IsTerminal;
        !std::io::stdin().is_terminal()
    };
    repl.borrow_mut().at_the_prompt = !piped;

    loop {
        // An entry, or a task of one, has called `process.exit`.
        if repl.borrow().exited().is_some() {
            break;
        }
        let prompt = if buffer.is_empty() {
            "silt> "
        } else {
            "  ... "
        };

        // (A panic of the helper, which the editor calls while it holds
        // the terminal, unwinds through the editor: the terminal is put
        // back before the process ends.)
        let read = match piped {
            true => read_piped_line(),
            false => crate::scheduler::unwinding(|| rl.readline(prompt)),
        };
        match read {
            // A task of an earlier entry may have called `process.exit`
            // while the line was being read: the session has ended, and
            // the line does not run.
            Ok(_) if repl.borrow().exited().is_some() => break,
            Ok(line) => {
                // (A line goes into the entry as it was typed: the
                // spaces at its end can be in a string that goes on.)
                let mut line = line.as_str();

                // A command (`command_of`) is one also while an entry is
                // being read: the entry is dropped, and the REPL says so.
                // (In the text of a string or a block comment that is
                // still open, a line is text.)
                if !buffer.is_empty()
                    && command_of(line).is_some()
                    && !Lexer::new(FileId::default(), &buffer)
                        .tokenize()
                        .is_cut_short()
                {
                    buffer.clear();
                    delimiter_open = false;
                    typing = false;
                    crate::scheduler::report(|| {
                        eprintln!("the entry being read is dropped: the line is a REPL command")
                    });
                }

                if buffer.is_empty() {
                    // (A command between a comment and a declaration: the
                    // comment documents nothing, as nothing can stand
                    // between them in a file.)
                    let trimmed = line.trim();
                    if starts_with_colon(trimmed) {
                        repl.borrow_mut().pending_doc.clear();
                    }
                    match command_of(line) {
                        Some(("quit" | "q", "")) => break,
                        Some(("help" | "h", "")) => {
                            print_help();
                            continue;
                        }
                        Some((name @ ("quit" | "q" | "help" | "h"), _)) => {
                            crate::scheduler::report(|| eprintln!(":{name} takes no argument"));
                            continue;
                        }
                        Some(("type", "")) => {
                            show_type(&mut rl, &mut repl.borrow_mut(), "");
                            continue;
                        }
                        Some(("type", expression)) => {
                            typing = true;
                            line = expression;
                        }
                        // (`:doc`.)
                        Some((_, name)) => {
                            let _ = rl.add_history_entry(trimmed);
                            show_doc(&repl.borrow(), name);
                            continue;
                        }
                        None if trimmed.is_empty() => {
                            // (A blank line between a comment and a
                            // declaration: the comment documents nothing,
                            // as in a file.)
                            repl.borrow_mut().pending_doc.clear();
                            continue;
                        }
                        // (No entry starts with `:`: a line that does and
                        // is no command is a command mistyped.)
                        None if starts_with_colon(trimmed) => {
                            crate::scheduler::report(|| {
                                eprintln!(
                                    "unknown REPL command '{trimmed}'; type :help for the list"
                                )
                            });
                            continue;
                        }
                        None => {}
                    }
                }

                // An entry that is being read was open at the end of the
                // line before. A line without a closer and without a
                // quote leaves it open: it is not lexed again for such a
                // line, so a list of thousands of lines that is pasted
                // is read once, at its last line.
                let still_open = delimiter_open && !line.contains([')', ']', '}', '"']);
                if buffer.is_empty() {
                    buffer = line.to_string();
                } else {
                    buffer.push('\n');
                    buffer.push_str(line);
                }
                if still_open {
                    continue;
                }

                // An input that more lines can finish (an open
                // delimiter of code, a string or a block comment that
                // is not closed, or a last line that ends in an
                // operator) goes on in the next line: the lexer says so.
                let lexed = Lexer::new(FileId::default(), &buffer).tokenize();
                delimiter_open = lexed.ends_open();
                if delimiter_open || lexed.ends_in_operator() || (piped && next_line_goes_on()) {
                    continue;
                }

                let input = std::mem::take(&mut buffer);
                let was_typing = std::mem::take(&mut typing);
                run_entry(&mut rl, &mut repl.borrow_mut(), &input, was_typing);
            }
            Err(ReadlineError::Interrupted) => {
                buffer.clear();
                delimiter_open = false;
                typing = false;
                println!("^C");
            }
            // The input ends: an entry that was still being read is
            // evaluated (or typed) as it is, and says what it lacks.
            Err(ReadlineError::Eof) => {
                let input = std::mem::take(&mut buffer);
                run_entry(&mut rl, &mut repl.borrow_mut(), &input, typing);
                break;
            }
            Err(err) => {
                let text = format!("error: {err}");
                crate::scheduler::report(|| eprintln!("{text}"));
                break;
            }
        }
    }

    // Failures that no input read. A stage that is still running when
    // the session ends is not reported, nor is any after a
    // `process.exit`.
    let exited = repl.borrow().exited();
    if exited.is_none() {
        report_task_failures(&repl.borrow());
    }

    if let Some(ref p) = history_path {
        let _ = rl.save_history(p);
    }
    // The session ends with the exit's code, as `:quit` ends it with 0.
    if let Some(code) = exited {
        crate::scheduler::exit_with_status(i32::from(code));
    }
}

/// The names of the REPL's commands, each written after a `:`.
const COMMANDS: [&str; 6] = ["help", "h", "quit", "q", "type", "doc"];

/// The REPL command `line` is, by its name, and what follows the name
/// (`:type 1 + 2`: `type` and `1 + 2`): after its leading spaces, `:`
/// and the name of a command, then the end of the line or a space. The
/// one rule, at an empty entry and in an entry being read. Any other
/// line is code, also one that starts with `:` in an entry being read
/// (`: Int) -> Int { n }`, a parameter's type on a line of its own),
/// however far in it stands.
fn command_of(line: &str) -> Option<(&'static str, &str)> {
    let rest = line.trim_start().strip_prefix(':')?;
    COMMANDS.iter().find_map(|&name| {
        let after = rest.strip_prefix(name)?;
        (after.chars().next().is_none_or(char::is_whitespace)).then(|| (name, after.trim()))
    })
}

/// Whether `line` starts with `:` (not `::`).
fn starts_with_colon(line: &str) -> bool {
    line.starts_with(':') && !line.starts_with("::")
}

/// `:type input`: the diagnostics of the expression `input` and its
/// type.
fn show_type(rl: &mut Editor<SiltHelper, DefaultHistory>, repl: &mut Repl, input: &str) {
    let _ = rl.add_history_entry(format!(":type {input}").trim_end());
    if input.is_empty() {
        crate::scheduler::report(|| eprintln!(":type needs an expression, as in :type [1, 2]"));
        return;
    }
    if repl.names_a_module(input) {
        crate::scheduler::report(|| {
            eprintln!("`{input}` is a module, not a value; `:doc {input}` lists what it declares")
        });
        return;
    }
    let Ok(typed) = repl.type_of(input) else {
        crate::scheduler::report(|| eprintln!(":type takes an expression, not a declaration"));
        return;
    };
    let errors: Vec<String> = typed.diagnostics.iter().map(|d| repl.render(d)).collect();
    crate::scheduler::report(|| {
        for error in &errors {
            eprintln!("{error}");
        }
        if let Some(ty) = &typed.ty {
            println!("{ty}");
        }
    });
}

/// `:doc name`: what [`Repl::session_doc`] says of the declaration
/// `name` of the session, else what [`doc_text`] says of the builtin
/// `name`.
fn show_doc(repl: &Repl, name: &str) {
    let text = repl.session_doc(name).or_else(|| repl.builtin_doc(name));
    crate::scheduler::report(|| match (name, text) {
        ("", _) => eprintln!(":doc needs a name, as in :doc list.map"),
        (_, Some(text)) => println!("{text}"),
        (_, None) => eprintln!("no builtin and no declaration of this session is named '{name}'"),
    });
}

/// Run the entry `input` that was read whole: the expression of a
/// `:type` when `typing`, else an entry to evaluate.
fn run_entry(
    rl: &mut Editor<SiltHelper, DefaultHistory>,
    repl: &mut Repl,
    input: &str,
    typing: bool,
) {
    match typing {
        true => show_type(rl, repl, input.trim()),
        false => evaluate(rl, repl, input.trim()),
    }
}

/// The runtime of the session, whose entry a Ctrl-C stops.
static RUNTIME: std::sync::Mutex<std::sync::Weak<crate::scheduler::Scheduler>> =
    std::sync::Mutex::new(std::sync::Weak::new());

/// A stop signal came that no program waits for, while an entry typed at
/// a terminal ran (`interrupt`: a Ctrl-C): a Ctrl-C stops the entry. The
/// next one ends the process as the system ends it, for an entry in a
/// call that does not return. So does the first while a program reads the
/// terminal: that read cannot be stopped, and would take what is typed at
/// the prompt.
fn stop_signal(interrupt: bool) {
    if !interrupt || crate::builtins::stdin::is_being_read() {
        crate::scheduler::exit_by_signal(interrupt);
    }
    let runtime = RUNTIME.lock().unwrap_or_else(|e| e.into_inner()).upgrade();
    if let Some(runtime) = runtime {
        // (The terminal has written `^C`.)
        crate::scheduler::report(|| eprintln!());
        runtime.interrupt();
    }
}

/// Evaluate the entry `input`, and show its diagnostics and its value.
fn evaluate(rl: &mut Editor<SiltHelper, DefaultHistory>, repl: &mut Repl, input: &str) {
    if input.is_empty() {
        return;
    }
    let _ = rl.add_history_entry(input);
    // (A Ctrl-C of an entry before has put the system's way back.)
    if repl.at_the_prompt {
        *RUNTIME.lock().unwrap_or_else(|e| e.into_inner()) =
            std::sync::Arc::downgrade(repl.vm.scheduler());
        repl.vm.set_interruptible(true);
        crate::builtins::process::when_untaken(stop_signal);
    }
    let evaluation = repl.eval(input);
    let errors: Vec<String> = (evaluation.diagnostics.iter())
        .map(|d| repl.render(d))
        .collect();
    let shown = match &evaluation.value {
        Some(value) if !matches!(value, Value::Unit) => Some(repl.echo(value)),
        _ => None,
    };
    repl.vm.set_interruptible(false);
    // (What an entry was told by a runtime that has panicked is not
    // its error: the process is ending.)
    crate::scheduler::report(|| {
        for error in &errors {
            eprintln!("{error}");
        }
        if let Some((shown, failure)) = &shown {
            println!("{shown}");
            if let Some(failure) = failure {
                eprintln!("note: {failure}");
            }
        }
    });
}

/// What `:type` found: the diagnostics of the expression, warnings too,
/// and its type, when it has no error.
pub(crate) struct Typed {
    pub diagnostics: Vec<Diagnostic>,
    pub ty: Option<String>,
}

/// `:type` was given declarations, not an expression.
#[derive(Debug)]
pub(crate) struct NotAnExpression;

/// The type `scheme` stands for as `:type` writes it: its type variables
/// as letters, in the order they first appear, and what it asks of them
/// (`Fn(List(a)) -> List(a) where a: Compare`), the bounds of one
/// variable joined by `+` as the reference pages write them (`where a:
/// Equal + Display`). A type constructor variable is `m`, `n`, ...
/// (`Fn(m(Int)) -> m(Int) where m: Functor`). A variable the scheme does
/// not quantify is `_`, as in a diagnostic. A type or trait is written
/// as `named` says, given its definition and name (`<repl:1>.T` for one
/// a later entry declared again), else by its name.
pub(crate) fn written_scheme(
    scheme: &Scheme,
    named: impl Fn(crate::defs::DefId, intern::Symbol) -> Option<String>,
) -> String {
    let letters = scheme.lettering();
    let show = |ty: &Type| -> String {
        Type::show_all(&[ty], |r, _| named(r.id.0, r.name))
            .pop()
            .unwrap_or_default()
    };
    let mut text = show(&substitute_vars(&scheme.ty, &letters));
    // Each lettered variable's bounds, in the order of the letters.
    let mut bounds: Vec<(String, Vec<String>)> = Vec::new();
    for pred in &scheme.preds {
        let Pred::Trait {
            tr, args, subject, ..
        } = pred
        else {
            continue;
        };
        let subject = substitute_vars(subject, &letters);
        if !matches!(subject, Type::Rigid(_)) {
            continue;
        }
        let mut bound = named(tr.id.0, tr.name).unwrap_or_else(|| tr.to_string());
        if !args.is_empty() {
            let args: Vec<String> = (args.iter())
                .map(|arg| show(&substitute_vars(arg, &letters)))
                .collect();
            bound.push_str(&format!("({})", args.join(", ")));
        }
        let subject = subject.to_string();
        match bounds.iter_mut().find(|(s, _)| *s == subject) {
            Some((_, traits)) if traits.contains(&bound) => {}
            Some((_, traits)) => traits.push(bound),
            None => bounds.push((subject, vec![bound])),
        }
    }
    bounds.sort_by(|(a, _), (b, _)| a.cmp(b));
    if !bounds.is_empty() {
        let bounds: Vec<String> = (bounds.iter())
            .map(|(subject, traits)| format!("{subject}: {}", traits.join(" + ")))
            .collect();
        text.push_str(&format!(" where {}", bounds.join(", ")));
    }
    text
}

/// What `:doc name` shows of the builtin `name`, a line that states it
/// and, where the docs have one, a line that says what it is:
/// - a function or a constant: its signature and its summary;
/// - a module (`string`): its types, traits and opaque types, then the
///   signature of each of its functions, in the order of their names;
/// - a type (`Option`, `json.Value`) or a trait (`Display`,
///   `json.Encode`): its declaration, as the language card writes it,
///   and the first paragraph of its section of the reference pages;
/// - a variant (`Some`, `channel.Message`): the declaration of its
///   enum, and the first paragraph of its section, or else its enum's;
/// - a type of the prelude (`Int`, `List`): its name and arguments,
///   and what the page of its module says first; a type of a builtin
///   module is found by its module (`regex.Regex`), as `time.Weekday`
///   is, since its bare name is no builtin.
///
/// Of a function or a module whose cargo feature is not built, it also
/// says what it needs. `None` when no builtin has the name.
pub(crate) fn doc_text(name: &str) -> Option<String> {
    use crate::builtins::registry::docs;
    let registry = crate::builtins::registry::registry();
    let with_summary = |line: String, summary: Option<String>| match summary {
        Some(summary) => format!("{line}\n{summary}"),
        None => line,
    };
    if let Some(module) = registry.module(name) {
        let mut text = docs::module_lines(module, true).join("\n");
        if let Some(feature) = module.feature.filter(|_| !module.enabled) {
            let needs = crate::module::needs_feature(&format!("`{name}`"), feature);
            text.push_str(&format!("\n{needs}"));
        }
        return Some(text);
    }
    let row = match name.split_once('.') {
        Some((module, function)) => (registry.module(module))
            .and_then(|m| m.rows.iter().find(|row| row.name == function))
            .and_then(|row| {
                let label = row.qualified_signature(module).map(|(label, _)| label);
                Some((label.or_else(|| signature_block(module, function))?, row))
            }),
        None => (registry.prelude.iter())
            .find(|row| row.name == name)
            .map(|row| (row.signature.to_string(), row)),
    };
    if let Some((signature, row)) = row {
        let mut text = format!("{signature}\n{}", row.summary);
        if !row.enabled {
            let module = registry.module(row.module);
            let feature = match module.is_some_and(|m| !m.enabled) {
                true => module.and_then(|m| m.feature),
                false => row.feature,
            };
            if let Some(feature) = feature {
                let needs = crate::module::needs_feature(&format!("`{name}`"), feature);
                text.push_str(&format!("\n{needs}"));
            }
        }
        return Some(text);
    }
    if let Some(line) = docs::type_line(name) {
        return Some(with_summary(line, docs::type_summary(name)));
    }
    if let Some(line) = docs::trait_line(name) {
        let summary = match name.contains('.') {
            true => docs::section_summary(name),
            false => docs::prelude_trait_summary(name),
        };
        return Some(with_summary(line, summary));
    }
    if let Some((line, enum_name)) = docs::variant_enum(name) {
        let variant = name.rsplit('.').next().unwrap_or(name);
        let summary = (docs::section_summary(name))
            .or_else(|| docs::variant_meaning(&enum_name, variant))
            .or_else(|| docs::type_summary(&enum_name));
        return Some(with_summary(line, summary));
    }
    // A method of a trait of a module (`json.Encode.encode`).
    if let Some((owner, member)) = name.rsplit_once('.')
        && owner.contains('.')
        && let Some(text) = docs::trait_method_text(owner, member)
    {
        return Some(text);
    }
    // A variant by its enum (`Option.Some`) and a method by its trait
    // (`Number.from_int`), as code writes them.
    if let Some((owner, member)) = name.split_once('.')
        && registry.module(owner).is_none()
    {
        if docs::variant_enum(member).is_some_and(|(_, enum_name)| enum_name == owner) {
            return doc_text(member);
        }
        return docs::trait_method_text(owner, member);
    }
    let builtin = (crate::types::builtins::BUILTIN_TYPES.iter()).find(|t| {
        t.name == name
            && t.name.chars().all(char::is_alphabetic)
            && crate::types::builtins::is_prelude_name(t.name)
    })?;
    let params: Vec<String> = (b'a'..)
        .take(builtin.arity? as usize)
        .map(|c| char::from(c).to_string())
        .collect();
    let line = match params.is_empty() {
        true => format!("type {name}  -- builtin"),
        false => format!("type {name}({})  -- builtin", params.join(", ")),
    };
    let summary = docs::module_docs()
        .get(name.to_lowercase().as_str())
        .cloned();
    Some(with_summary(line, summary))
}

/// A REPL session: one compilation session, to which each input is
/// added as a cell of its own (`<repl:n>`), and the VM that runs the
/// cells. A cell sees what the cells before it that ran define; a cell
/// with an error, static or at run time, binds no name. One with a static
/// error leaves the session as it was; one that failed when it ran has
/// done what it did before that (`Session::fail_cell`).
pub struct Repl {
    session: Session,
    vm: Vm,
    /// The code its entries wrote, for what of it can still run.
    written: crate::vm::held::Written,
    /// The working directory, against which the files of the session are
    /// named.
    cwd: Option<PathBuf>,
    /// The last cell that ran to its end: later inputs see what its
    /// scope binds.
    committed: Option<ModuleId>,
    /// The warnings shown so far, each by its place and message: a
    /// module read for one input is not warned about again under the
    /// next.
    warned: HashSet<(Span, String)>,
    /// The inputs of nothing but comments since the last other input,
    /// one a line: the doc comment of the declaration the next input
    /// starts with, as comments directly above it are in a file.
    pending_doc: String,
    /// The doc comments that inputs of comments gave the declarations
    /// of the next input, by the span of the declared name.
    input_docs: HashMap<Span, String>,
    /// Whether the entries are typed at a terminal, each read by itself,
    /// not read from a pipe or a file as a file is read.
    at_the_prompt: bool,
}

/// What evaluating one input gives.
pub struct Evaluation {
    /// Its diagnostics: the static ones, warnings too, and the runtime
    /// error that stopped it.
    pub diagnostics: Vec<Diagnostic>,
    /// The value it returned, when it ran: the value of its statements,
    /// or `()` for declarations.
    pub value: Option<Value>,
    /// Whether it ran to the end, so that later inputs see what it binds.
    pub committed: bool,
}

impl Repl {
    /// A REPL session in the project `project`.
    pub fn new(project: ProjectSetup) -> Repl {
        let cwd = match &project {
            ProjectSetup::Discover(dir) | ProjectSetup::Script(dir) => Some(dir.clone()),
            ProjectSetup::None => None,
        };
        let mut session = Session::new(Config {
            project,
            lock: LockPolicy::Update,
            host: Vec::new(),
            builtins: crate::session::Builtins::All,
        });
        // (Each check keeps how its module writes the other modules'
        // types, which `:type` and `:doc` write as its messages do.)
        session.set_for_editor(true);
        Repl {
            session,
            vm: Vm::new(crate::HostIo::process()),
            written: Default::default(),
            cwd,
            committed: None,
            warned: HashSet::new(),
            pending_doc: String::new(),
            input_docs: HashMap::new(),
            at_the_prompt: false,
        }
    }

    /// `diagnostics` without the warnings shown under an earlier input,
    /// in the order every printer shows them (`in_print_order`).
    fn not_shown_yet(&mut self, diagnostics: &[Diagnostic]) -> Vec<Diagnostic> {
        let mut new: Vec<Diagnostic> = (diagnostics.iter())
            .filter(|d| d.is_error() || self.warned.insert((d.span, d.message.clone())))
            .cloned()
            .collect();
        crate::diagnostic::in_print_order(self.session.sources(), &mut new);
        new
    }

    /// The problems of the project the session is in, which no input
    /// reports.
    pub(crate) fn project_problems(&mut self) -> Vec<Diagnostic> {
        self.session.project_problems()
    }

    /// The text of a value an entry gave, as `println` would write it,
    /// and where a `Display` impl of it failed and the text is its
    /// structure, the note that says so (its place as the session's
    /// files show it).
    pub fn show(&mut self, value: &Value) -> (String, Option<String>) {
        let (text, failure) = self.vm.show_text(value);
        let note = failure.map(|failure| failure.note(&self.files()));
        (text, note)
    }

    /// The text the prompt echoes of the value an entry gave: a string in
    /// quotes and escaped, as a program writes it and as it is shown
    /// inside a structure (`""`, `"3"`); any other value as [`Repl::show`]
    /// shows it.
    pub(crate) fn echo(&mut self, value: &Value) -> (String, Option<String>) {
        match value {
            Value::String(text, _) => {
                let mut quoted = String::from("\"");
                // (Writing to a String cannot fail.)
                let _ = crate::lexer::escape_into(&mut quoted, text);
                quoted.push('"');
                (quoted, None)
            }
            _ => self.show(value),
        }
    }

    /// Whether `input` is the name of a module an earlier input imported
    /// (or its alias), which `:type` cannot type: it is no value.
    pub(crate) fn names_a_module(&self, input: &str) -> bool {
        let Some(analysis) = self
            .committed
            .and_then(|id| self.session.module_analysis(id))
        else {
            return false;
        };
        matches!(
            analysis.scope.values.get(&intern::intern(input)),
            Some(Binding::Module(_))
        )
    }

    /// Add `input` as the next cell.
    fn add_cell(&mut self, input: &str) -> FileId {
        let file = self.session.add_cell(input.to_string());
        if self.session.a_check_waits() {
            let held = self.written.held(&mut self.vm);
            self.session.code_is_held(held);
        }
        file
    }

    /// Check, compile and run `input` as the next cell.
    pub fn eval(&mut self, input: &str) -> Evaluation {
        // An input of nothing but comments documents the declaration the
        // next input starts with; any other input takes what came before.
        let comments_only = {
            let lexed = Lexer::new(FileId::default(), input).tokenize();
            !lexed.comments.is_empty()
                && matches!(
                    lexed.tokens[..],
                    [crate::lexer::Tok {
                        kind: crate::lexer::Token::Eof,
                        ..
                    }]
                )
        };
        let doc = match comments_only {
            true => String::new(),
            false => std::mem::take(&mut self.pending_doc),
        };
        let file = self.add_cell(input);
        let analysis = self.session.analyze(file);
        let (diagnostics, failed) = (analysis.diagnostics.clone(), analysis.has_errors());
        let mut diagnostics = self.not_shown_yet(&diagnostics);
        if self.at_the_prompt {
            diagnostics = with_leading_operator_help(input, file, diagnostics);
        }
        let mut evaluation = Evaluation {
            diagnostics,
            value: None,
            committed: false,
        };
        if failed {
            return evaluation;
        }
        // (What the entry's code would run with a dictionary no type
        // decides: an error of running it, not of `:type`.)
        let refusals = (self.session.module_analysis(self.session.module_of(file)))
            .map(|analysis| analysis.ast.run_refusals.clone())
            .unwrap_or_default();
        if !refusals.is_empty() {
            evaluation.diagnostics.extend(refusals);
            crate::diagnostic::in_print_order(self.session.sources(), &mut evaluation.diagnostics);
            return evaluation;
        }
        let program = match self.session.compile(file, Entry::Cell) {
            Ok(program) => program,
            Err(errors) => {
                evaluation.diagnostics.extend(errors);
                crate::diagnostic::in_print_order(
                    self.session.sources(),
                    &mut evaluation.diagnostics,
                );
                return evaluation;
            }
        };
        self.vm.name_files(std::sync::Arc::new(FilesFrom {
            sources: program.files.clone(),
            dir: self.cwd.clone(),
        }));
        let result = self.vm.run_cell(&program);
        self.written.note(&program);
        match result {
            Ok(value) => {
                self.session.commit_cell(file);
                self.committed = Some(self.session.module_of(file));
                if comments_only {
                    if !self.pending_doc.is_empty() {
                        self.pending_doc.push('\n');
                    }
                    self.pending_doc.push_str(input);
                } else if let Some(doc) = crate::parser::doc_above(&doc) {
                    self.keep_input_doc(file, doc);
                }
                evaluation.value = Some(value);
                evaluation.committed = true;
            }
            // A `process.exit` ends the session: nothing to report.
            Err(e) if e.exit.is_some() => {}
            Err(e) => {
                let is_set = |slot| self.vm.global(slot).is_some();
                self.session.fail_cell(file, &is_set);
                evaluation.diagnostics.push(e.to_diagnostic());
            }
        }
        evaluation
    }

    /// The code of the `process.exit` that an entry, or a task of one,
    /// called: the session has ended.
    pub(crate) fn exited(&self) -> Option<u8> {
        self.vm.scheduler().exit_code()
    }

    /// What `:type input` shows: `input` checked as the next entry, and
    /// the type of its value if it has no error. The entry is not run,
    /// and no later entry sees it. `Err` when it is declarations, which
    /// have no value.
    pub(crate) fn type_of(&mut self, input: &str) -> Result<Typed, NotAnExpression> {
        let file = self.add_cell(input);
        let analysis = self.session.analyze(file);
        let (diagnostics, failed) = (analysis.diagnostics.clone(), analysis.has_errors());
        if failed {
            return Ok(Typed {
                diagnostics: self.not_shown_yet(&diagnostics),
                ty: None,
            });
        }
        let scheme = self
            .session
            .cell_value_scheme(file)
            .ok_or(NotAnExpression)?;
        Ok(Typed {
            diagnostics: self.not_shown_yet(&diagnostics),
            ty: Some(written_scheme(&scheme, |def, name| {
                self.session.shadowed_cell_name(file, def, name)
            })),
        })
    }

    /// Keep `doc`, which inputs of comments gave the input `file`, as
    /// the doc comment of the declaration that input starts with (a
    /// function, a type or a trait) when it has none of its own.
    fn keep_input_doc(&mut self, file: FileId, doc: String) {
        use crate::ast::Decl;
        let module = self.session.module_of(file);
        let Some(program) = self.session.graph().module(module).ast.as_ref() else {
            return;
        };
        // (An input of statements is the body of a function whose name
        // is the whole input.)
        let none = |doc: &Option<String>| doc.as_deref().is_none_or(|doc| doc.trim().is_empty());
        // The input's first declaration, of those it wrote (the session
        // adds some of its own, at no place of the input).
        let first = (program.decls.iter())
            .filter_map(|decl| {
                let span = match decl {
                    Decl::TraitImpl(t) => t.header_span,
                    _ => decl.span(),
                };
                (span.file == file && span.is_in_source()).then_some((span.start, decl))
            })
            .min_by_key(|(start, _)| *start)
            .map(|(_, decl)| decl);
        let name_span = match first {
            Some(Decl::Fn(f)) if none(&f.doc) && f.name_span != f.span => f.name_span,
            Some(Decl::Type(t)) if none(&t.doc) => t.name_span,
            Some(Decl::Trait(t)) if none(&t.doc) => t.name_span,
            // (A `let` by its own span, whatever its pattern binds:
            // `let (a, b) = (1, 2)`.)
            Some(Decl::Let { doc, span, .. }) if none(doc) => *span,
            _ => return,
        };
        self.input_docs.insert(name_span, doc);
    }

    /// What `:doc` says of the builtin `name`; of a type, with the line
    /// of the impls the session's entries write for it under its
    /// declaration, as of a declared type.
    fn builtin_doc(&self, name: &str) -> Option<String> {
        let text = doc_text(name)?;
        // (A type of a builtin module by its module, `json.Value`.)
        let def = match name.rsplit_once('.') {
            Some((module, ty)) => (crate::defs::builtin_types().iter())
                .position(|(known, of)| *known == ty && *of == Some(module))
                .map(|k| crate::defs::DefId(k as u32)),
            None => crate::defs::builtin_type_id(name).map(|ty| ty.0),
        };
        let impls = def.and_then(|def| self.impls_line(def));
        let Some(impls) = impls else {
            return Some(text);
        };
        let declaration = (crate::builtins::registry::docs::type_line(name))
            .filter(|line| text.starts_with(line.as_str()))
            .unwrap_or_else(|| text.lines().next().unwrap_or_default().to_string());
        let (declaration, rest) = text.split_at(declaration.len());
        Some(format!("{declaration}\n{impls}{rest}"))
    }

    /// The line of the impls the session's entries write for the type
    /// `def` (see [`Session::impls_for`]).
    fn impls_line(&self, def: crate::defs::DefId) -> Option<String> {
        crate::session::impls_line(&self.session.impls_for(def, &self.files()))
    }

    /// What `:doc name` shows of a name the next input sees that an
    /// earlier input declared or imported, `None` when it is no such
    /// name:
    /// - a function, `f` or `m.f` (of a module an earlier input
    ///   imported): its signature, as `:doc` writes a builtin's and its
    ///   types as `:type` writes them, and its doc comment;
    /// - a type, a trait (`T`, `m.T`): its declaration as the session
    ///   sees it (`Session::declared_text`), and its doc comment;
    /// - a variant (`A`, `T.A`): the declaration of its type and that
    ///   type's doc comment;
    /// - a method of a trait (`Sh.sh`): its signature as the trait
    ///   writes it (`Session::declared_method_text`), and the method's
    ///   doc comment, else the trait's.
    pub(crate) fn session_doc(&self, name: &str) -> Option<String> {
        let (text, doc) = self.session_doc_parts(name)?;
        Some(match doc {
            Some(doc) => format!("{text}\n{doc}"),
            None => text,
        })
    }

    /// See [`Repl::session_doc`]: the declaration and its doc comment
    /// apart. Of a module an earlier input imported (`shapes`, or its
    /// alias), what it declares: its types and traits as they were
    /// written, then its functions' signatures and its `let`s' types,
    /// as `:doc` lists a builtin module.
    fn session_doc_parts(&self, name: &str) -> Option<(String, Option<String>)> {
        use crate::ast::Decl;
        use crate::defs::DefKind;
        let session = &self.session;
        let committed = self.committed?;
        let scope = &session.module_analysis(committed)?.scope;
        if !name.contains('.')
            && let Some(Binding::Module(id)) = scope.values.get(&intern::intern(name))
        {
            if let Some(builtin) = id.builtin_name() {
                return Some((doc_text(builtin)?, None));
            }
            let exports = &session.module_analysis(*id)?.scope.exports;
            let sorted = |bindings: &HashMap<intern::Symbol, Binding>| {
                let mut members: Vec<(String, crate::defs::DefId)> = (bindings.iter())
                    .filter_map(|(member, binding)| match binding {
                        Binding::Def(def) => Some((intern::resolve(*member), *def)),
                        _ => None,
                    })
                    .collect();
                members.sort();
                members
            };
            let (types, values) = (sorted(&exports.types), sorted(&exports.values));
            let declared = |kinds: fn(&DefKind) -> bool,
                            members: &[(String, crate::defs::DefId)]| {
                (members.iter())
                    .filter(|(_, def)| kinds(&session.defs().get(*def).kind))
                    .filter_map(|(member, _)| {
                        Some(self.session_doc_parts(&format!("{name}.{member}"))?.0)
                    })
                    .collect::<Vec<String>>()
            };
            let mut lines = declared(
                |k| matches!(k, DefKind::Type(_) | DefKind::TypeAlias),
                &types,
            );
            lines.extend(declared(|k| matches!(k, DefKind::Trait(_)), &types));
            lines.extend(declared(
                |k| matches!(k, DefKind::Fn | DefKind::Let),
                &values,
            ));
            return Some((lines.join("\n"), None));
        }
        let def_of = |binding: Option<&Binding>| match binding {
            Some(Binding::Def(id)) => Some(*id),
            _ => None,
        };
        let either = |values: &HashMap<intern::Symbol, Binding>,
                      types: &HashMap<intern::Symbol, Binding>,
                      name: &str| {
            let name = intern::intern(name);
            def_of(values.get(&name)).or_else(|| def_of(types.get(&name)))
        };
        // A variant by its type (`T.A`), a method by its trait (`Sh.sh`).
        let member_of = |owner: Option<crate::defs::DefId>, member| {
            let owner = owner?;
            match session.defs().get(owner).kind {
                DefKind::Type(_) => {
                    let variant = (session.defs().variants(owner).iter().copied())
                        .find(|v| intern::resolve(session.defs().get(*v).name) == member)?;
                    Some((variant, None))
                }
                DefKind::Trait(_) => Some((owner, Some(member))),
                _ => None,
            }
        };
        // The definition, and for `Trait.method` the method's name: as
        // the next entry sees it, the variants of an earlier entry's enum
        // too.
        let (def, method) = match name.split_once('.') {
            None => (either(&scope.values, &scope.types, name))
                .or_else(|| def_of(scope.implied().get(&intern::intern(name))))
                .map(|def| (def, None))?,
            Some((first, member)) => match scope.values.get(&intern::intern(first)) {
                // (Of a module, also `m.T.A` and `m.Sh.sh`.)
                Some(Binding::Module(id)) => {
                    let exports = &session.module_analysis(*id)?.scope.exports;
                    match member.split_once('.') {
                        None => (either(&exports.values, &exports.types, member)?, None),
                        Some((owner, member)) => {
                            member_of(def_of(exports.types.get(&intern::intern(owner))), member)?
                        }
                    }
                }
                _ => member_of(def_of(scope.types.get(&intern::intern(first))), member)?,
            },
        };
        let entry = session.defs().get(def);
        // An item of a builtin module (`import time.{ Weekday }`): what
        // `:doc` says of it by its module.
        if let Some(module) = entry.module.builtin_name() {
            let method = method.map(|m| format!(".{m}")).unwrap_or_default();
            return Some((
                self.builtin_doc(&format!("{module}.{}{method}", entry.name))?,
                None,
            ));
        }
        // (The declaration as parsed: the session gives up the check of a
        // cell that a later cell imports no longer.)
        let declared_in = |def: &crate::defs::Def| session.graph().module(def.module).ast.as_ref();
        let doc_text = |doc: Option<&String>, span: Span| {
            (doc.filter(|doc| !doc.trim().is_empty()))
                .or_else(|| self.input_docs.get(&span))
                .map(|doc| doc.trim_end().to_string())
                .filter(|doc| !doc.trim().is_empty())
        };
        let with_doc = |text: String, doc: Option<String>| (text, doc);
        match entry.kind {
            // A function: its signature as the checker wrote it, as `:doc`
            // writes a builtin's and hover a function's (`fn stats.top(xs:
            // List(a), n: Int) -> List(a) where a: Compare`).
            DefKind::Fn => {
                let program = declared_in(entry)?;
                let decl = (program.decls.iter()).find_map(|decl| match decl {
                    Decl::Fn(f) if f.name_span == entry.span => Some(f),
                    _ => None,
                })?;
                let file = session.cell_file(committed)?;
                let named = |def, name| session.shadowed_cell_name(file, def, name);
                let text = session.tables().signature_of(def)?.written(
                    &format!("fn {name}"),
                    true,
                    &|ty| Type::show_all(&[ty], |r, _| named(r.id.0, r.name)).remove(0),
                    &|tr| named(tr.id.0, tr.name).unwrap_or_else(|| tr.to_string()),
                );
                Some(with_doc(text, doc_text(decl.doc.as_ref(), decl.name_span)))
            }
            DefKind::Type(_) | DefKind::TypeAlias | DefKind::Variant { .. } => {
                let ty_def = match entry.kind {
                    DefKind::Variant { ty, .. } => ty.0,
                    _ => def,
                };
                let ty = session.defs().get(ty_def);
                let program = declared_in(ty)?;
                let decl = (program.decls.iter()).find_map(|decl| match decl {
                    Decl::Type(t) if t.name_span == ty.span => Some(t),
                    _ => None,
                })?;
                // (An opaque type of a module the session imported by its
                // header; one of an earlier input as it was written.)
                let outside = session.cell_file(ty.module).is_none();
                let mut text = session.declared_text(ty_def, outside)?;
                // (Of the type itself, the impls written for it.)
                if def == ty_def
                    && let Some(impls) = self.impls_line(def)
                {
                    text.push_str(&format!("\n{impls}"));
                }
                Some(with_doc(text, doc_text(decl.doc.as_ref(), decl.name_span)))
            }
            DefKind::Trait(_) => {
                let program = declared_in(entry)?;
                let decl = (program.decls.iter()).find_map(|decl| match decl {
                    Decl::Trait(t) if t.name_span == entry.span => Some(t),
                    _ => None,
                })?;
                let own = doc_text(decl.doc.as_ref(), decl.name_span);
                let Some(method) = method else {
                    return Some(with_doc(session.declared_text(def, true)?, own));
                };
                // A method by its trait: the method as hover shows it,
                // its signature and its doc comment, else the trait's.
                let found = (decl.methods.iter()).find(|m| intern::resolve(m.name) == method)?;
                let doc = (found.doc.as_ref())
                    .map(|doc| doc.trim_end().to_string())
                    .filter(|doc| !doc.trim().is_empty())
                    .or(own);
                Some(with_doc(session.declared_method_text(def, method)?, doc))
            }
            // A `let`: its name and type, as `:type` writes it.
            DefKind::Let => {
                let program = declared_in(entry)?;
                let (doc, span) = (program.decls.iter()).find_map(|decl| match decl {
                    Decl::Let {
                        pattern, doc, span, ..
                    } if (pattern.binders().iter()).any(|(_, at)| *at == entry.span) => {
                        Some((doc.as_ref(), *span))
                    }
                    _ => None,
                })?;
                let scheme = session.def_scheme(def)?;
                let file = session.cell_file(committed)?;
                let ty = written_scheme(&scheme, |def, name| {
                    session.shadowed_cell_name(file, def, name)
                });
                Some(with_doc(format!("{name}: {ty}"), doc_text(doc, span)))
            }
            _ => None,
        }
    }

    /// The names `<Tab>` offers now: those of [`builtin_names`], and
    /// every name the next input sees of the inputs that ran (see
    /// `ModuleScope::completion_names`). An input that did not run to its
    /// end adds none and takes none away.
    /// What <Tab> offers for the word that ends at `pos` in `line`: where
    /// the word starts, and the names that start with it (none for no
    /// word). The word is what the lexer reads before `pos`, as the
    /// editor's completion reads it (`lexer::before_word`), with the
    /// names and dots right in front of it (`string.sp`, which only
    /// the names of `string` start with), and a command's colon first
    /// on the line (`:d`).
    pub fn completions_at(&self, line: &str, pos: usize) -> (usize, Vec<String>) {
        use crate::lexer::{Token, before_word, is_word};
        let lexed = Lexer::new(FileId::default(), &line[..pos]).tokenize();
        let (before, mut start) = before_word(&lexed.tokens, pos);
        for (at, tok) in before.iter().enumerate().rev() {
            let joined = tok.span.end as usize == start;
            let command = at == 0 && tok.kind == Token::Colon;
            if !joined || !(is_word(tok) || tok.kind == Token::Dot || command) {
                break;
            }
            start = tok.span.start as usize;
        }
        let prefix = &line[start..pos];
        if prefix.is_empty() {
            return (pos, Vec::new());
        }
        let names = (self.completion_names().into_iter())
            .filter(|n| n.starts_with(prefix))
            .collect();
        (start, names)
    }

    pub fn completion_names(&self) -> Vec<String> {
        let mut names = builtin_names();
        let session = &self.session;
        if let Some(analysis) = self.committed.and_then(|id| session.module_analysis(id)) {
            let scope = analysis.scope.completion_names(session.defs(), |id| {
                session.module_analysis(id).map(|a| &a.scope.exports)
            });
            names.extend(scope.into_iter().map(|(name, _)| name));
        }
        names.sort();
        names.dedup();
        names
    }

    /// `d` rendered for the terminal.
    pub(crate) fn render(&self, d: &Diagnostic) -> String {
        render_human(&self.files(), d)
    }

    /// How the REPL names the files of its diagnostics: a cell as
    /// `<repl:n>`, a module file by its path from the working directory.
    fn files(&self) -> FilesFrom<&SourceMap, &Path> {
        FilesFrom {
            sources: self.session.sources(),
            dir: self.cwd.as_deref(),
        }
    }
}

/// `diagnostics` of the entry `input` (the cell `file`) typed at the
/// prompt, with help on the error at its first token when that token is
/// an operator that goes on with the line above (`|>`, `.`): at the
/// prompt each entry is read by itself, so it has no line above.
fn with_leading_operator_help(
    input: &str,
    file: FileId,
    diagnostics: Vec<Diagnostic>,
) -> Vec<Diagnostic> {
    let Some(first) = Lexer::new(file, input).tokenize().tokens.into_iter().next() else {
        return diagnostics;
    };
    if !first.kind.continues_a_line() {
        return diagnostics;
    }
    let mut helped = false;
    (diagnostics.into_iter())
        .map(|d| {
            if helped || !d.is_error() || d.span.file != file || d.span.start != first.span.start {
                return d;
            }
            helped = true;
            d.with_help(format!(
                "a line that starts with `{}` goes on with the line above it in a file and in \
                 piped input; at the prompt, end the line above with `{}`, or put the whole \
                 expression in ( )",
                first.kind, first.kind
            ))
        })
        .collect()
}

/// The next line of input that is not typed at a terminal, read as
/// the editor reads it: without its line end.
fn read_piped_line() -> Result<String, ReadlineError> {
    match crate::builtins::stdin::stdin().next_line() {
        Ok(Some(line)) => Ok(line),
        Ok(None) => Err(ReadlineError::Eof),
        Err(err) => Err(ReadlineError::Io(err)),
    }
}

/// Whether the entry read so far from input that is not typed at a
/// terminal goes on in the lines after it, as in a file: the first of
/// them that is not blank or only comments starts with an operator that
/// continues a line (`|>`, `.`, `&&`; not `+` or `-`, which start a
/// statement). Only the lines stdin already has are looked at, and none
/// is taken: a line not written yet (a program that sends an entry and
/// waits for its answer) does not hold the entry, and a line that does
/// not go on with it is left to the program the entry runs
/// (`io.read_line`).
fn next_line_goes_on() -> bool {
    let mut stdin = crate::builtins::stdin::stdin();
    for n in 0.. {
        let Some(line) = stdin.line_ahead(n) else {
            return false;
        };
        let lexed = Lexer::new(FileId::default(), &line).tokenize();
        match lexed.tokens.first() {
            Some(tok) if !matches!(tok.kind, crate::lexer::Token::Eof) => {
                return tok.kind.continues_a_line();
            }
            // (A block comment or a string that is still open at the
            // line's end: not a line of comments.)
            _ if lexed.is_cut_short() => return false,
            _ => {}
        }
    }
    false
}

/// Report on stderr the failures so far that nothing read (a stream
/// stage's whose output nobody read). The REPL calls it when the
/// session ends: until then the stage may still be bound, and an input
/// may read it.
fn report_task_failures(repl: &Repl) {
    let taken = repl.vm.take_unread_failures();
    let mut texts: Vec<String> = Vec::new();
    for failure in &taken.failures {
        texts.push(repl.render(&failure.report_error().to_diagnostic()));
    }
    if let Some(not_shown) = &taken.not_shown {
        texts.push(repl.render(&not_shown.diagnostic()));
    }
    crate::scheduler::report(|| {
        for text in &texts {
            eprintln!("{text}");
        }
    });
}

/// The names `<Tab>` offers before any input: the REPL's commands, the
/// keywords and the prelude's names. A builtin module's members are
/// offered once it is imported (see `ModuleScope::completion_names`).
pub fn builtin_names() -> Vec<String> {
    let mut names: Vec<String> = COMMANDS.iter().map(|name| format!(":{name}")).collect();
    // Language keywords + reserved-word-shaped literals, from the lexer.
    // Parity lock: `tests/cli/repl_keyword_parity_with_lexer_tests.rs`.
    let keywords = crate::lexer::KEYWORDS
        .iter()
        .chain(crate::lexer::KEYWORD_LITERALS);
    names.extend(keywords.map(|kw| kw.to_string()));
    let prelude = crate::typechecker::names::prelude_names();
    names.extend(prelude.into_iter().map(|(name, _)| intern::resolve(name)));
    names.sort();
    names.dedup();
    names
}

fn print_help() {
    println!("Commands:");
    println!("  :help, :h      Show this help");
    println!("  :quit, :q      Exit the REPL");
    println!("  :type <expr>   Show the type of an expression without running it");
    println!(
        "  :doc <name>    Show the signature and docs of a builtin (list.map, Option, string) or of what an input declared or imported"
    );
    println!("  <Tab>          Autocomplete builtins and user-defined names");
    println!();
    println!("Enter expressions to evaluate, or declarations (fn, type, trait, import).");
    println!(
        "Multi-line input: an open brace, paren, bracket, string or block comment, or a line that ends in an operator (+, |>, =, -> ...), continues on the next line."
    );
    println!(
        "Piped input is read as a file is: a line that starts with |> or another operator but + and - also goes on with the entry before it."
    );
    println!("A brace in a string starts an interpolation: write \\{{ for the character itself.");
    println!(
        "A command (:type, :doc, :help, :quit) is one also while an input goes on: the lines read so far are dropped."
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── builtin_names tests ────────────────────────────────────────

    #[test]
    fn builtin_names_non_empty_and_sorted() {
        let names = builtin_names();
        assert!(!names.is_empty(), "builtin_names should not be empty");
        for window in names.windows(2) {
            assert!(
                window[0] <= window[1],
                "builtin_names not sorted: {:?} > {:?}",
                window[0],
                window[1]
            );
        }
    }

    #[test]
    fn builtin_names_hold_no_module_member_or_module_variant() {
        let names = builtin_names();
        for absent in [
            "list.map",
            "string.split",
            "math.pi",
            "Message",
            "Monday",
            "GET",
        ] {
            assert!(!names.contains(&absent.to_string()), "offered {absent}");
        }
        for present in ["Int", "Option", "Some", "None", "Ok", "Err", "println"] {
            assert!(names.contains(&present.to_string()), "missing {present}");
        }
    }

    #[test]
    fn builtin_names_contains_keywords() {
        let names = builtin_names();
        for kw in [":quit", "fn", "let"] {
            assert!(names.contains(&kw.to_string()), "missing keyword: {kw}");
        }
    }

    #[test]
    fn builtin_names_contains_globals() {
        let names = builtin_names();
        for g in ["print", "println", "Ok", "None"] {
            assert!(names.contains(&g.to_string()), "missing global: {g}");
        }
    }

    #[test]
    fn builtin_names_no_duplicates() {
        let names = builtin_names();
        let mut seen = std::collections::HashSet::new();
        for name in &names {
            assert!(seen.insert(name), "duplicate entry: {name}");
        }
    }

    // ── Evaluation ────────────────────────────────────────────────

    fn repl() -> Repl {
        Repl::new(ProjectSetup::None)
    }

    /// An entry holds declarations and then statements: a paste of
    /// several lines is one entry.
    #[test]
    fn an_entry_holds_declarations_and_then_statements() {
        let mut repl = repl();
        let evaluation = repl.eval("let a = 1\nfn twice(n: Int) -> Int { n * 2 }\ntwice(a) + 1");
        assert_eq!(evaluation.value, Some(Value::Int(3)));
        assert_eq!(repl.eval("twice(a)").value, Some(Value::Int(2)));
        let evaluation = repl.eval("import list\nlist.sum([1, 2])");
        assert_eq!(evaluation.value, Some(Value::Int(3)));
        // One entry: an error in it, or its failure, binds no name.
        assert!(!repl.eval("let b = 1\nb + \"x\"").committed);
        assert!(!repl.eval("let c = 1\nc / 0").committed);
        assert!(!repl.eval("b").committed && !repl.eval("c").committed);
        // The value's type is `:type`'s, also behind a declaration.
        let typed = repl.type_of("let d = 1\nd == 1").expect("a value");
        assert_eq!(typed.ty.as_deref(), Some("Bool"));
        // Behind a declaration on its line it is no statement.
        assert!(!repl.eval("let e = 1 e").committed);
    }

    /// A Ctrl-C stops the entry that runs, computing or waiting, and the
    /// session goes on.
    #[test]
    fn a_ctrl_c_stops_the_entry_that_runs() {
        let mut repl = repl();
        assert!(repl.eval("import task\nimport channel\nimport time").committed);
        assert!(repl.eval("fn on(n: Int) -> Int { on(n + 1) }").committed);
        let scheduler = repl.vm.scheduler().clone();
        let waits = [
            "on(0)",
            "channel.receive(channel.new(1))",
            "task.join(task.spawn { -> on(0) })",
            "time.sleep(time.seconds(1000))",
        ];
        for entry in waits {
            repl.vm.set_interruptible(true);
            let stopper = {
                let scheduler = scheduler.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    scheduler.interrupt();
                })
            };
            let evaluation = repl.eval(entry);
            stopper.join().expect("the stopper ends");
            repl.vm.set_interruptible(false);
            assert!(!evaluation.committed, "`{entry}` is stopped");
            assert_eq!(evaluation.diagnostics.last().map(|d| &*d.message), Some("stopped by Ctrl-C"));
            assert_eq!(repl.eval("1 + 1").value, Some(Value::Int(2)));
        }
    }

    /// An entry that starts with an operator that goes on with the line
    /// above gets help at the prompt, where each entry is read by itself;
    /// read from a pipe or a file, where such a line goes on with the
    /// entry above it, it gets none (R16 RP-2: the help said piped input
    /// goes on, to piped input).
    #[test]
    fn an_entry_that_starts_with_a_continuing_operator_gets_help_only_at_the_prompt() {
        let shown = |at_the_prompt: bool| {
            let mut repl = repl();
            repl.at_the_prompt = at_the_prompt;
            let evaluation = repl.eval("|> string.length");
            (evaluation.diagnostics.iter())
                .map(|d| repl.render(d))
                .collect::<String>()
        };
        let (at_the_prompt, piped) = (shown(true), shown(false));
        assert!(
            at_the_prompt.contains(
                "help: a line that starts with `|>` goes on with the line above it in a file \
                 and in piped input; at the prompt, end the line above with `|>`, or put the \
                 whole expression in ( )"
            ),
            "{at_the_prompt}"
        );
        assert!(piped.contains("expected expression, found |>"), "{piped}");
        assert!(!piped.contains("help:"), "{piped}");
    }

    /// A command is `:` and a command's name, then the end of the line or
    /// a space, however far in the line stands; any other line is code
    /// (R15 review of #611: the column must not decide).
    #[test]
    fn a_command_is_a_colon_and_a_command_name_wherever_the_line_starts() {
        for (line, command) in [
            (":type 1", ("type", "1")),
            ("  :type 1", ("type", "1")),
            (":q", ("q", "")),
            ("\t:doc list.map", ("doc", "list.map")),
            (":help", ("help", "")),
            (":quit  ", ("quit", "")),
            (":help me", ("help", "me")),
            (":h x", ("h", "x")),
        ] {
            assert_eq!(command_of(line), Some(command), "`{line}`");
        }
        for line in [
            ": Int) -> Int { n }",
            "  : Int)",
            ":x",
            ":typex",
            "::q",
            "q",
            ":type(1)",
        ] {
            assert_eq!(command_of(line), None, "`{line}`");
        }
    }

    /// An entry's check walks no declaration of the entries before it
    /// while none of them left a check waiting, a session's usual state,
    /// so an entry costs no more the more entries came before it (R15
    /// RP-7: 2,000 entries took 27 s). Once an earlier entry leaves a
    /// check waiting, the walk finds what is still in reach.
    #[test]
    fn an_entry_walks_the_earlier_entries_only_when_a_check_waits() {
        let mut repl = repl();
        for i in 0..200 {
            value(&mut repl, &format!("let v{i} = {i}"));
            value(&mut repl, &format!("fn f{i}(x: Int) -> Int {{ x + v{i} }}"));
        }
        let before = crate::typechecker::cell_walk_steps();
        assert_eq!(value(&mut repl, "f199(1)"), "200");
        assert_eq!(crate::typechecker::cell_walk_steps() - before, 0);
        value(&mut repl, "import channel");
        value(&mut repl, "let ch = channel.new(4)");
        value(
            &mut repl,
            "fn g() {\n  match channel.receive(ch) {\n    Some(m) -> println(m * m)\n    None -> ()\n  }\n}",
        );
        let before = crate::typechecker::cell_walk_steps();
        assert_eq!(value(&mut repl, "f1(1)"), "2");
        let walked = crate::typechecker::cell_walk_steps() - before;
        assert!(walked >= 400, "{walked}");
    }

    /// A bound an entry leaves to a later entry, which decides the type
    /// it is of (what is sent on a channel), gets its evidence from the
    /// later entry: the earlier entry's evidence names it as pending, the
    /// later entry's has it, the impl for the type it decided.
    #[test]
    fn a_bound_a_later_entry_decides_gets_its_evidence_there() {
        let mut repl = repl();
        let setup = [
            "trait Greet { fn greet(self) -> String }",
            "trait Greet for Int { fn greet(self) -> String { \"int\" } }",
            "fn hello(x: a) -> String where a: Greet { Greet.greet(x) }",
            "import channel",
            "let ch = channel.new(4)",
            "fn f() -> String {\n  match channel.receive(ch) {\n    Some(m) -> hello(m)\n    None -> \"none\"\n  }\n}",
        ];
        for entry in setup {
            let evaluation = repl.eval(entry);
            assert!(
                evaluation.committed,
                "`{entry}` must run: {:?}",
                evaluation.diagnostics
            );
        }
        let earlier = repl.committed.expect("a committed entry");
        let evaluation = repl.eval("channel.send(ch, 3)");
        assert!(evaluation.committed, "{:?}", evaluation.diagnostics);
        let later = repl.committed.expect("the entry that decides");
        let late = (repl.session.module_analysis(later))
            .map(|analysis| analysis.ast.late_evidence.clone())
            .unwrap_or_default();
        match late.as_slice() {
            [(pending, crate::evidence::Evidence::Impl { .. })] => {
                assert_eq!(pending.cell, earlier, "{late:?}")
            }
            other => panic!("expected the impl of Greet for Int, got {other:?}"),
        }
        assert_eq!(value(&mut repl, "f()"), "int");
    }

    /// An entry whose value is general in a bound of a program's trait
    /// shows it as it is, of no type: no dictionary is passed for the
    /// bound, and a method taken as a value is shown as the trait's.
    #[test]
    fn an_entry_general_in_a_bound_shows_its_value() {
        let mut repl = repl();
        let setup = [
            "trait Nm { fn nm(self) -> String }",
            "trait Nm for Int { fn nm(self) -> String { \"i\" } }",
            "fn greet2(x: a) -> String where a: Nm { Nm.nm(x) }",
            "let shout = { x -> \"{Nm.nm(x)}!\" }",
            "let (h, n) = (greet2, 1)",
        ];
        for entry in setup {
            let evaluation = repl.eval(entry);
            assert!(
                evaluation.committed,
                "`{entry}` must run: {:?}",
                evaluation.diagnostics
            );
        }
        assert_eq!(value(&mut repl, "greet2"), "<fn:greet2>");
        assert_eq!(value(&mut repl, "Nm.nm"), "<fn:Nm.nm>");
        assert_eq!(value(&mut repl, "(greet2, 1)"), "(<fn:greet2>, 1)");
        assert_eq!(value(&mut repl, "Some(greet2)"), "Some(<fn:greet2>)");
        assert_eq!(value(&mut repl, "shout"), "<fn:shout>");
        assert_eq!(value(&mut repl, "h"), "<fn:greet2>");
        assert_eq!(value(&mut repl, "h(n)"), "i");
        assert_eq!(value(&mut repl, "shout(n)"), "i!");
    }

    /// `json.Decode` impls for two instantiations of one generic type,
    /// written in two entries: each decodes its own, the first before and
    /// after the second is written, and another instantiation has none.
    #[test]
    fn decode_impls_for_two_instantiations_in_two_entries() {
        let mut repl = repl();
        let setup = [
            "import json",
            "type Box(a) { v: a }",
            "trait json.Decode for Box(Int) {\n  fn decode(v: json.Value) -> Result(Self, json.JsonError) { Ok(Box { v: 1 }) }\n}",
        ];
        for entry in setup {
            let evaluation = repl.eval(entry);
            assert!(
                evaluation.committed,
                "`{entry}` must run: {:?}",
                evaluation.diagnostics
            );
        }
        assert_eq!(
            value(&mut repl, "json.parse(\"1\", Box(Int))"),
            "Ok(Box { v: 1 })"
        );
        let evaluation = repl.eval(
            "trait json.Decode for Box(String) {\n  fn decode(v: json.Value) -> Result(Self, json.JsonError) { Ok(Box { v: \"s\" }) }\n}",
        );
        assert!(evaluation.committed, "{:?}", evaluation.diagnostics);
        assert_eq!(
            value(&mut repl, "json.parse(\"1\", Box(String))"),
            "Ok(Box { v: \"s\" })"
        );
        assert_eq!(
            value(&mut repl, "json.parse(\"1\", Box(Int))"),
            "Ok(Box { v: 1 })"
        );
        assert_eq!(
            value(&mut repl, "Box(String).decode(json.Null)"),
            "Ok(Box { v: \"s\" })"
        );
        let evaluation = repl.eval("json.parse(\"1\", Box(Bool))");
        assert!(!evaluation.committed);
        assert_eq!(
            (evaluation.diagnostics.iter())
                .map(|d| d.message.clone())
                .collect::<Vec<_>>(),
            [
                "`json.parse` cannot decode `Box(Bool)`: `Box(Bool)` has no decoder: the impls are for `Box(Int)` and `Box(String)`"
            ]
        );
    }

    /// A top-level `let` of a method that makes `Self` through a generic
    /// type names the type with its arguments (`Box(Int).mk`), so its
    /// type is the entry's own: through the bare type (`Box.mk`) it is
    /// refused, with them it decodes at that type, and at a type the
    /// decoder refuses it is refused there.
    #[test]
    fn a_let_of_a_method_making_self_names_its_type_with_its_arguments() {
        let mut repl = repl();
        let setup = [
            "import json",
            "type Box(a) { v: a }",
            "trait Mk: json.Decode {\n  fn mk(s: String) -> Result(Self, json.JsonError) { json.parse(s, Self) }\n}",
            "trait Mk for Box(a) where a: json.Decode {}",
        ];
        for entry in setup {
            let evaluation = repl.eval(entry);
            assert!(
                evaluation.committed,
                "`{entry}` must run: {:?}",
                evaluation.diagnostics
            );
        }
        let messages = |repl: &mut Repl, entry: &str| -> Vec<String> {
            let evaluation = repl.eval(entry);
            assert!(!evaluation.committed, "`{entry}` must be refused");
            (evaluation.diagnostics.iter())
                .map(|d| d.message.clone())
                .collect()
        };
        assert_eq!(
            messages(&mut repl, "let top = Box.mk"),
            ["`Box` takes 1 type argument here: write `Box(a)`"]
        );
        assert_eq!(messages(&mut repl, "let bad = Box(Set(Int)).mk").len(), 1);
        let evaluation = repl.eval("let top = Box(Int).mk");
        assert!(evaluation.committed, "{:?}", evaluation.diagnostics);
        assert_eq!(
            value(&mut repl, "top(\"\\{\\\"v\\\": 3}\")"),
            "Ok(Box { v: 3 })"
        );
        let evaluation = repl.eval("let wrapped = { s -> Box(Int).mk(s) }");
        assert!(evaluation.committed, "{:?}", evaluation.diagnostics);
        assert_eq!(
            value(&mut repl, "wrapped(\"\\{\\\"v\\\": 4}\")"),
            "Ok(Box { v: 4 })"
        );
    }

    /// A later entry adds an impl of a trait for a type at another trait
    /// argument; one that fails takes its impl back, and the impl is
    /// added again by a later entry.
    #[test]
    fn a_later_entry_adds_an_impl_at_another_trait_argument() {
        let mut repl = repl();
        let setup = [
            "trait From(e) { fn from(source: e) -> Self }",
            "type A { A(Int), S(String) }",
            "trait From(Int) for A { fn from(e: Int) -> A { A(e) } }",
            "fn sh(a: A) -> String {\n  match a {\n    A(n) -> \"a{n}\"\n    S(s) -> \"s{s}\"\n  }\n}",
        ];
        for entry in setup {
            let evaluation = repl.eval(entry);
            assert!(
                evaluation.committed,
                "`{entry}` must run: {:?}",
                evaluation.diagnostics
            );
        }
        assert_eq!(value(&mut repl, "sh(A.from(1))"), "a1");
        let failing =
            "trait From(String) for A { fn from(e: String) -> A { S(e) } }\nlet z: Int = \"s\"";
        assert!(!repl.eval(failing).committed, "`{failing}` must fail");
        assert_eq!(value(&mut repl, "sh(A.from(2))"), "a2");
        let added = "trait From(String) for A { fn from(e: String) -> A { S(e) } }";
        assert!(repl.eval(added).committed, "`{added}` must run");
        assert_eq!(value(&mut repl, "sh(A.from(\"x\"))"), "sx");
        assert_eq!(value(&mut repl, "sh(A.from(3))"), "a3");
    }

    /// An entry is its own definition: a trait argument nothing in it
    /// decides is an error there, never one a later entry decides.
    #[test]
    fn an_entry_whose_trait_argument_nothing_in_it_decides_fails() {
        let mut repl = repl();
        let setup = [
            "trait Conv(b) { fn conv(self) -> b }",
            "trait Conv(String) for Int { fn conv(self) -> String { \"s{self}\" } }",
            "trait Conv(Bool) for Int { fn conv(self) -> Bool { true } }",
        ];
        for entry in setup {
            let evaluation = repl.eval(entry);
            assert!(
                evaluation.committed,
                "`{entry}` must run: {:?}",
                evaluation.diagnostics
            );
        }
        let undecided = repl.eval("let x = Conv.conv(6)");
        assert!(!undecided.committed, "the entry must fail");
        let messages: Vec<&str> = (undecided.diagnostics.iter())
            .map(|d| d.message.as_str())
            .collect();
        assert!(
            messages
                .iter()
                .any(|m| m.starts_with("cannot decide which impl of 'Conv(_)'")),
            "{messages:?}"
        );
        assert!(
            !messages
                .iter()
                .any(|m| m.contains("compiler bug") || m.contains("pending")),
            "{messages:?}"
        );
        let decided = "let y: String = Conv.conv(6)";
        assert!(repl.eval(decided).committed, "`{decided}` must run");
        assert_eq!(value(&mut repl, "y"), "s6");
    }

    /// A closure whose decode only its parameters' values decide is of
    /// one type, as in a file: a use in its own entry decides it, and
    /// one nothing in its entry decides fails there, as a top-level
    /// `let` nothing in its module decides does. (Its code is made with
    /// the entry: a later entry's call would decode a type not known.)
    #[test]
    fn a_closure_whose_decode_nothing_in_its_entry_decides_fails() {
        let mut repl = repl();
        let setup = [
            "import json",
            "type Box(a) { v: a }",
            "trait Dec: json.Decode {\n  fn again(self, s: String) -> Result(Self, json.JsonError) { json.parse(s, Self) }\n}",
            "trait Dec for Box(a) where a: json.Decode {}",
        ];
        for entry in setup {
            let evaluation = repl.eval(entry);
            assert!(
                evaluation.committed,
                "`{entry}` must run: {:?}",
                evaluation.diagnostics
            );
        }
        let closure = "let k = { x, s -> Dec.again(Box { v: x }, s) }";
        let undecided = repl.eval(closure);
        assert!(!undecided.committed, "the entry must fail");
        let messages: Vec<&str> = (undecided.diagnostics.iter())
            .map(|d| d.message.as_str())
            .collect();
        assert_eq!(
            messages,
            ["the type of top-level let 'k' is not fully known here: \
              Fn(_, String) -> Result(Box(_), json.JsonError)"]
        );
        let used = format!("{closure}\nlet r = k(1, \"\\{{\\\"v\\\": 2}}\")");
        assert!(repl.eval(&used).committed, "`{used}` must run");
        assert_eq!(value(&mut repl, "r"), "Ok(Box { v: 2 })");
        assert_eq!(
            value(&mut repl, r#"k(3, "\{\"v\": 4}")"#),
            "Ok(Box { v: 4 })"
        );
        let other = repl.eval(r#"k("a", "\{\"v\": \"b\"}")"#);
        assert!(!other.committed, "a call at another type must fail");
    }

    /// A value a parameter's held type makes, kept in a local nothing
    /// uses, is of the type the function is given: the function is
    /// defined, and runs (the owner's card G1).
    #[test]
    fn a_value_made_from_a_held_type_and_kept_runs() {
        let mut repl = repl();
        let setup = [
            "trait Zero { fn zero() -> Self }",
            "type Rec { n: Int }",
            "trait Zero for Rec { fn zero() -> Self { Rec { n: 0 } } }",
            "fn g(t) {\n  let _z = t.zero()\n  1\n}",
        ];
        for entry in setup {
            let evaluation = repl.eval(entry);
            assert!(
                evaluation.committed,
                "`{entry}` must run: {:?}",
                evaluation.diagnostics
            );
        }
        assert_eq!(value(&mut repl, "g(Rec)"), "1");
    }

    /// The value `input` returns, which must run.
    /// An alias an entry writes of a closure of an earlier entry is that
    /// closure for the recursion check: with a function of the same entry
    /// that takes the old one's place and calls the alias, the group is
    /// checked whole, as in a file, and the old function stays. (The
    /// terminal reads one declaration per entry; an entry of the session
    /// can hold several.)
    #[test]
    fn an_alias_of_an_earlier_closure_with_a_redefinition_in_its_entry_is_checked() {
        let mut repl = repl();
        for entry in ["fn f(n: Int) -> Int { n }", "let g = { n -> 1 + f(n) }"] {
            let evaluation = repl.eval(entry);
            assert!(evaluation.committed, "{:?}", evaluation.diagnostics);
        }
        // (Through a chain of two aliases too.)
        for entry in [
            "let h = g\nfn f(n: Int) -> Int { match n { 0 -> 0\n _ -> h(n - 1) } }",
            "let h = g\nlet k = h\nfn f(n: Int) -> Int { match n { 0 -> 0\n _ -> k(n - 1) } }",
        ] {
            let evaluation = repl.eval(entry);
            let messages: Vec<&str> = (evaluation.diagnostics.iter())
                .map(|d| d.message.as_str())
                .collect();
            assert!(!evaluation.committed, "`{entry}`: {messages:?}");
            assert!(
                messages.contains(&"this call of `f` takes a frame for every round"),
                "`{entry}`: {messages:?}"
            );
            assert_eq!(value(&mut repl, "g(5)"), "6");
        }
    }

    fn value(repl: &mut Repl, input: &str) -> String {
        let evaluation = repl.eval(input);
        let messages: Vec<&str> = evaluation
            .diagnostics
            .iter()
            .map(|d| d.message.as_str())
            .collect();
        assert!(evaluation.committed, "`{input}` must run: {messages:?}");
        format!(
            "{}",
            evaluation.value.expect("a committed cell has a value")
        )
    }

    /// An entry that fails leaves every table of the session as it was
    /// before it: what its check entered is forgotten when the next
    /// entry is added, and it wrote over nothing. One failing entry of
    /// each kind that enters rows, in a session that has a type, two
    /// traits with a method of one name, an impl, a function and a
    /// `let`.
    #[test]
    fn a_failed_entry_leaves_the_session_tables_as_they_were() {
        let mut repl = repl();
        let setup = [
            "type U { U(Int) }",
            "trait A { fn m(self) -> String }\ntrait A for U { fn m(self) -> String { \"a\" } }",
            "trait B { fn m(self) -> Int }",
            "fn f(u: U) -> String { \"{u}\" }",
            "let n = 1",
        ];
        for entry in setup {
            let evaluation = repl.eval(entry);
            assert!(evaluation.committed, "`{entry}` must run");
        }
        let failing = [
            "trait Display for U { fn display(self) -> String { 3 } }",
            "trait Display for U { fn display(self) -> String { \"x\" } }\nlet z: Int = \"s\"",
            "trait B for U { fn m(self) -> Int { \"bad\" } }",
            "type U { U(Int), V }\nlet z: Int = \"s\"",
            "type Pair = (U, U)\nlet z: Int = \"s\"",
            "fn f(u: U) -> String { 3 }",
            "type W { w: U }\ntrait C { fn c(self) -> Int }\ntrait C for W { fn c(self) -> Int { nope } }",
            "let n: String = 2",
            "f(1)",
        ];
        for entry in failing {
            let before = repl.session.tables().fingerprint();
            let evaluation = repl.eval(entry);
            assert!(!evaluation.committed, "`{entry}` must fail");
            assert_ne!(
                repl.session.tables().fingerprint(),
                before,
                "the check of `{entry}` enters rows (or the test shows nothing)"
            );
            // The next entry drops what the failed one declared.
            repl.session.add_cell(String::new());
            assert_eq!(
                repl.session.tables().fingerprint(),
                before,
                "after the failed entry `{entry}`"
            );
        }
        // The session is what it was.
        assert_eq!(value(&mut repl, "A.m(U(1))"), "a");
        assert_eq!(value(&mut repl, "f(U(2))"), "U(2)");
    }

    /// An entry that failed had defined `f` again and handed on a
    /// closure that calls it: the first `f` is back, the closure calls
    /// that one, and so its check stays when no name leads to it.
    #[test]
    fn what_a_failed_entry_handed_on_calls_the_definition_that_stands() {
        let mut repl = repl();
        for entry in [
            "import channel",
            "let c = channel.new(4)",
            "let keep = channel.new(4)",
            "fn f() {\n  match channel.receive(c) {\n    Some(v) -> \"{v * v}\"\n    None -> \"none\"\n  }\n}",
        ] {
            assert!(repl.eval(entry).committed, "`{entry}` must run");
        }
        let failed = "fn f() { \"new\" }\n\
             let sent = channel.send(keep, { -> f() })\n\
             let boom = 1 / 0";
        assert_eq!(errors(&mut repl, failed), ["division by zero"]);
        value(&mut repl, "let f = 1");
        assert_eq!(errors(&mut repl, "channel.send(c, \"a\")").len(), 1);
        value(&mut repl, "channel.send(c, 3)");
        let call = "match channel.receive(keep) {\n  Some(g) -> g()\n  None -> \"nothing\"\n}";
        assert_eq!(value(&mut repl, call), "9");
    }

    /// An entry that failed when it ran and decided a type an earlier
    /// entry left open stays whole, unnamed: the type it declared and sent
    /// is the channel's, with its impl, though no name leads to it.
    /// (An entry of several declarations, which a terminal does not take.)
    #[test]
    fn an_entry_that_failed_when_it_ran_keeps_what_it_decided() {
        let mut repl = repl();
        for entry in [
            "import channel",
            "trait N { fn n(self) -> String }",
            "let c = channel.new(4)",
            "fn read() {\n  match channel.receive(c) {\n    Some(v) -> N.n(v)\n    None -> \"none\"\n  }\n}",
        ] {
            assert!(repl.eval(entry).committed, "`{entry}` must run");
        }
        let failed = "type P { x: Int }\n\
             trait N for P { fn n(self) -> String { \"P {self.x}\" } }\n\
             let sent = channel.send(c, P { x: 7 })\n\
             let boom = 1 / 0";
        assert_eq!(errors(&mut repl, failed), ["division by zero"]);
        for entry in ["sent", "P { x: 1 }"] {
            assert!(!errors(&mut repl, entry).is_empty(), "`{entry}` is unbound");
        }
        assert_eq!(
            errors(&mut repl, "channel.send(c, \"a\")"),
            ["type mismatch: expected <repl:5>.P, got String"]
        );
        assert_eq!(value(&mut repl, "read()"), "P 7");
        // The name is free for another type, which is not the channel's.
        value(&mut repl, "type P { x: Int }");
        assert!(!errors(&mut repl, "channel.send(c, P { x: 1 })").is_empty());
    }

    /// The session keeps the analysis of the last entry that ran, which
    /// the next entry imports, and of no entry before it: an entry's
    /// analysis holds every name the entry saw, so keeping all of them
    /// cost the square of the session's length. What an earlier entry
    /// declared is still seen, and an error that points into an earlier
    /// entry still shows that entry's text and place.
    #[test]
    fn the_session_keeps_the_analysis_of_one_entry() {
        /// Evaluate `input` and note its cell: that of an entry that
        /// ran is the session's last, that of one that failed is where
        /// its error points.
        fn eval(repl: &mut Repl, cells: &mut Vec<ModuleId>, input: &str) -> Evaluation {
            let evaluation = repl.eval(input);
            cells.push(match evaluation.committed {
                true => repl.committed.expect("an entry ran"),
                false => (repl.session).module_of(evaluation.diagnostics[0].span.file),
            });
            evaluation
        }
        let analysed = |repl: &Repl, cells: &[ModuleId]| -> Vec<bool> {
            (cells.iter())
                .map(|cell| repl.session.module_analysis(*cell).is_some())
                .collect()
        };
        let (mut repl, mut cells) = (repl(), Vec::new());
        assert!(eval(&mut repl, &mut cells, "fn inverse(x) { 100 / x }").committed);
        assert!(eval(&mut repl, &mut cells, "type P { x: Int }").committed);
        assert_eq!(analysed(&repl, &cells), [false, true]);
        // An entry that fails has its analysis until the next entry.
        assert!(!eval(&mut repl, &mut cells, "let wrong: Int = \"s\"").committed);
        assert_eq!(analysed(&repl, &cells), [false, true, true]);
        assert!(!eval(&mut repl, &mut cells, "1 / 0").committed);
        assert_eq!(analysed(&repl, &cells), [false, true, false, true]);
        assert!(eval(&mut repl, &mut cells, "let p = P { x: 4 }").committed);
        assert_eq!(analysed(&repl, &cells), [false, false, false, false, true]);

        // What the first entries declared is there, by name and by type.
        assert_eq!(value(&mut repl, "inverse(p.x)"), "25");
        // An error in the code of the first entry: its text, its place.
        let evaluation = repl.eval("inverse(p.x - 4)");
        assert!(!evaluation.committed);
        let shown: Vec<String> = (evaluation.diagnostics.iter())
            .map(|d| repl.render(d))
            .collect();
        let shown = shown.join("\n");
        assert!(shown.contains("division by zero"), "{shown}");
        assert!(shown.contains("<repl:1>:1:17"), "{shown}");
        assert!(shown.contains("1 | fn inverse(x) { 100 / x }"), "{shown}");
        // A type error that names a type of the second entry.
        let wrong = errors(&mut repl, "let q: P = 1");
        assert_eq!(wrong, ["type mismatch: expected P, got Int"]);
    }

    /// The error messages of `input`, which must not run.
    fn errors(repl: &mut Repl, input: &str) -> Vec<String> {
        let evaluation = repl.eval(input);
        assert!(!evaluation.committed, "`{input}` must fail");
        evaluation
            .diagnostics
            .iter()
            .filter(|d| d.is_error())
            .map(|d| d.message.clone())
            .collect()
    }

    /// `:type` checks its input as the next entry, but does not run it,
    /// and no later entry sees what it declares.
    #[test]
    fn a_typed_entry_is_not_run_and_binds_nothing() {
        let mut repl = repl();
        value(&mut repl, "let n = 1");
        let typed = repl.type_of("n + 1").expect("an expression");
        assert_eq!(typed.ty.as_deref(), Some("Int"));
        assert!(repl.type_of("fn f() { 1 }").is_err());
        assert_eq!(errors(&mut repl, "f()"), ["undefined variable 'f'"]);
        assert_eq!(value(&mut repl, "n"), "1");
    }

    #[test]
    fn eval_simple_values() {
        let mut repl = repl();
        assert_eq!(value(&mut repl, "1 + 2"), "3");
        assert_eq!(value(&mut repl, r#""hello""#), "hello");
        assert_eq!(value(&mut repl, "true"), "true");
    }

    #[test]
    fn a_field_of_an_earlier_record_value() {
        let mut repl = repl();
        value(&mut repl, "type Point { x: Int, y: Int }");
        value(&mut repl, "let p = Point { x: 42, y: 7 }");
        assert_eq!(value(&mut repl, "p.x"), "42");
    }

    #[test]
    fn a_call_of_a_function_field_of_an_earlier_record_value() {
        let mut repl = repl();
        value(&mut repl, "type P { d: Fn(Int) -> Int }");
        value(&mut repl, "let p = P { d: { x -> x + 1 } }");
        assert_eq!(value(&mut repl, "p.d(5)"), "6");
    }

    #[test]
    fn an_earlier_import_stays() {
        let mut repl = repl();
        value(&mut repl, "import list");
        assert_eq!(value(&mut repl, "list.sum([1, 2, 3])"), "6");
        value(&mut repl, "import string.{ to_upper }");
        assert_eq!(value(&mut repl, r#"to_upper("a")"#), "A");
    }

    /// Several imports in one entry are initialised like a file's: in
    /// the order `silt fmt` writes them, whichever line stands first.
    /// (An entry of two lines is what a pasted text gives.) Of two
    /// modules whose initialisers both fail, the one that comes first
    /// in that order is the one that is reached.
    #[test]
    fn the_imports_of_one_entry_are_initialised_in_their_one_order() {
        for entry in ["import a\nimport b", "import b\nimport a"] {
            let dir = std::path::PathBuf::from("/silt-repl-test");
            let mut repl = Repl::new(ProjectSetup::Script(dir.clone()));
            for module in ["a", "b"] {
                repl.session.set_overlay(
                    &dir.join(format!("{module}.silt")),
                    format!("pub let v: Int = panic(\"{module} is initialised\")\n"),
                );
            }
            let evaluation = repl.eval(entry);
            let messages: Vec<&str> = evaluation
                .diagnostics
                .iter()
                .map(|d| d.message.as_str())
                .collect();
            assert_eq!(messages, ["panic: a is initialised"], "`{entry}`");
        }
    }

    /// A function of an earlier entry that hands its type to a function
    /// of the opaque type's own module, which decodes or encodes it,
    /// takes the opaque type in a later entry, as in a file; one that
    /// decodes or encodes it itself, or also does, does not.
    #[test]
    fn an_earlier_entry_hands_an_opaque_type_to_its_module() {
        let dir = std::path::PathBuf::from("/silt-repl-opaque");
        let mut repl = Repl::new(ProjectSetup::Script(dir.clone()));
        repl.session.set_overlay(
            &dir.join("mail.silt"),
            [
                "import json",
                "pub opaque type Email { addr: String }",
                "pub fn mk(addr: String) -> Email { Email { addr: addr } }",
                "pub fn load(s: String, type a) -> Result(a, json.JsonError) where a: json.Decode { json.parse(s, a) }",
                "pub fn show(x: a) -> String where a: json.Encode { json.stringify(x) }",
            ]
            .join("\n"),
        );
        let setup = [
            "import json",
            "import mail",
            "type Box(a) { v: a }",
            "fn boxed(s: String, type a) -> Result(Box(a), json.JsonError) where a: json.Decode { mail.load(s, Box(a)) }",
            "fn sh(x: a) -> String where a: json.Encode { mail.show(Box { v: x }) }",
            "fn outer(s: String, type a) -> Result(Box(a), json.JsonError) where a: json.Decode { boxed(s, a) }",
            "fn bad(s: String, type a) -> Result(a, json.JsonError) where a: json.Decode { json.parse(s, a) }",
            "fn sh2(x: a) -> String where a: json.Encode { json.stringify(x) }",
            "fn mixed(s: String, type a) -> Result(a, json.JsonError) where a: json.Decode {\n  let _ = mail.load(s, a)\n  json.parse(s, a)\n}",
        ];
        for entry in setup {
            let evaluation = repl.eval(entry);
            assert!(
                evaluation.committed,
                "`{entry}` must run: {:?}",
                evaluation.diagnostics
            );
        }
        assert_eq!(
            value(
                &mut repl,
                "boxed(\"\\{\\\"v\\\": \\{\\\"addr\\\": \\\"x\\\"}}\", mail.Email)"
            ),
            "Ok(Box { v: Email { addr: \"x\" } })"
        );
        assert_eq!(
            value(
                &mut repl,
                "outer(\"\\{\\\"v\\\": \\{\\\"addr\\\": \\\"y\\\"}}\", mail.Email)"
            ),
            "Ok(Box { v: Email { addr: \"y\" } })"
        );
        assert_eq!(
            value(&mut repl, "sh(mail.mk(\"q\"))"),
            "{\"v\":{\"addr\":\"q\"}}"
        );
        for refused in [
            "bad(\"\\{\\\"addr\\\": \\\"x\\\"}\", mail.Email)",
            "sh2(mail.mk(\"q\"))",
            "mixed(\"\\{\\\"addr\\\": \\\"x\\\"}\", mail.Email)",
        ] {
            let evaluation = repl.eval(refused);
            assert!(!evaluation.committed, "`{refused}` must be refused");
            assert!(
                (evaluation.diagnostics.iter())
                    .any(|d| d.message.contains("outside module 'mail': it is opaque")),
                "`{refused}`: {:?}",
                evaluation.diagnostics
            );
        }
    }

    /// A `let` of an earlier entry's function that hands its type to the
    /// opaque type's own module (`let k = f`, of `f` -> `mail.load`) takes
    /// the opaque type in a later entry, as calling the function does; a
    /// `let` of one that decodes it itself, or of the decoder, does not.
    #[test]
    fn a_let_of_an_earlier_entry_hands_an_opaque_type_to_its_module() {
        let dir = std::path::PathBuf::from("/silt-repl-opaque-let");
        let mut repl = Repl::new(ProjectSetup::Script(dir.clone()));
        repl.session.set_overlay(
            &dir.join("mail.silt"),
            [
                "import json",
                "pub opaque type Email { addr: String }",
                "pub fn load(s: String, type a) -> Result(a, json.JsonError) where a: json.Decode { json.parse(s, a) }",
            ]
            .join("\n"),
        );
        let setup = [
            "import json",
            "import mail",
            "fn f(s: String, type a) -> Result(a, json.JsonError) where a: json.Decode { mail.load(s, a) }",
            "fn g(s: String, type a) -> Result(a, json.JsonError) where a: json.Decode { f(s, a) }",
            "fn bad(s: String, type a) -> Result(a, json.JsonError) where a: json.Decode { json.parse(s, a) }",
            "let k1 = f",
            "let k = g",
            "let kb = bad",
            "let kp = json.parse",
        ];
        for entry in setup {
            let evaluation = repl.eval(entry);
            assert!(
                evaluation.committed,
                "`{entry}` must run: {:?}",
                evaluation.diagnostics
            );
        }
        let text = "\"\\{\\\"addr\\\": \\\"x\\\"}\"";
        assert_eq!(
            value(&mut repl, &format!("k1({text}, mail.Email)")),
            "Ok(Email { addr: \"x\" })"
        );
        assert_eq!(
            value(&mut repl, &format!("k({text}, mail.Email)")),
            "Ok(Email { addr: \"x\" })"
        );
        for refused in ["kb", "kp"] {
            let entry = format!("{refused}({text}, mail.Email)");
            let evaluation = repl.eval(&entry);
            assert!(!evaluation.committed, "`{entry}` must be refused");
            assert!(
                (evaluation.diagnostics.iter())
                    .any(|d| d.message.contains("outside module 'mail': it is opaque")),
                "`{entry}`: {:?}",
                evaluation.diagnostics
            );
        }
    }

    #[test]
    fn an_inferred_return_type_is_seen_by_later_cells() {
        let mut repl = repl();
        value(&mut repl, "fn f() { 9 }");
        value(&mut repl, "fn g() { f() + 1 }");
        value(&mut repl, "let h = g()");
        assert_eq!(value(&mut repl, "h"), "10");
    }

    #[test]
    fn an_inferred_polymorphic_function_stays_polymorphic() {
        let mut repl = repl();
        value(&mut repl, "fn id(x) { x }");
        assert_eq!(value(&mut repl, "id(5)"), "5");
        assert_eq!(value(&mut repl, r#"id("hi")"#), "hi");
    }

    #[test]
    fn variants_of_an_earlier_enum_qualified_and_bare() {
        let mut repl = repl();
        value(&mut repl, "type S { C(Int) }");
        value(&mut repl, "let c = S.C(1)");
        assert_eq!(value(&mut repl, "match c { S.C(n) -> n }"), "1");
        value(&mut repl, "type Color { Red, Green }");
        value(&mut repl, "let col = Color.Red");
        assert_eq!(
            value(&mut repl, "match col {\n  Color.Red -> 1\n  Green -> 2\n}"),
            "1"
        );
    }

    #[test]
    fn an_input_of_comments_documents_the_declaration_of_the_next_input() {
        let mut repl = repl();
        value(&mut repl, "-- Halves.");
        value(&mut repl, "fn half(n: Int) -> Int {\n  n / 2\n}");
        assert_eq!(
            repl.session_doc("half").as_deref(),
            Some("fn half(n: Int) -> Int\nHalves.")
        );
        // Two inputs of comments are two lines of one doc comment.
        value(&mut repl, "-- Two kinds.");
        value(&mut repl, "-- The second line.");
        value(&mut repl, "type T { A, B }");
        assert_eq!(
            repl.session_doc("T").as_deref(),
            Some("type T { A, B }\nTwo kinds.\nThe second line.")
        );
        // Another input between them takes the comment.
        value(&mut repl, "-- Not this one's.");
        value(&mut repl, "1 + 1");
        value(&mut repl, "fn third(n: Int) -> Int { n / 3 }");
        assert_eq!(
            repl.session_doc("third").as_deref(),
            Some("fn third(n: Int) -> Int")
        );
    }

    #[test]
    fn doc_takes_the_types_variants_and_traits_of_the_session_as_code_writes_them() {
        let mut repl = repl();
        value(&mut repl, "type T {\n  A,\n  B(Int),\n}");
        let t = "type T {\n  A,\n  B(Int),\n}";
        for name in ["T", "A", "T.B"] {
            assert_eq!(repl.session_doc(name).as_deref(), Some(t), ":doc {name}");
        }
        assert_eq!(repl.session_doc("T.C"), None);
        value(&mut repl, "-- Shows it short.");
        value(&mut repl, "trait Sh { fn sh(self) -> String }");
        let sh = "trait Sh {\n  fn sh(self) -> String\n}\nShows it short.";
        assert_eq!(repl.session_doc("Sh").as_deref(), Some(sh));
        // (A method: its signature, and the trait's doc comment, the
        // method having none.)
        assert_eq!(
            repl.session_doc("Sh.sh").as_deref(),
            Some("fn sh(self) -> String\nShows it short.")
        );
        assert_eq!(repl.session_doc("Sh.other"), None);
        // (After a later input too: the variants the next input sees.)
        for name in ["T", "A", "T.B"] {
            assert_eq!(repl.session_doc(name).as_deref(), Some(t), ":doc {name}");
        }
    }

    #[test]
    fn doc_takes_a_builtin_variant_by_its_enum_and_a_method_by_its_trait() {
        for (written, bare) in [
            ("Option.Some", "Some"),
            ("Step.Stop", "Stop"),
            ("Result.Ok", "Ok"),
        ] {
            let text = doc_text(written);
            assert!(text.is_some(), ":doc {written}");
            assert_eq!(text, doc_text(bare), ":doc {written}");
        }
        assert_eq!(doc_text("Option.Ok"), None);
        let text = doc_text("Number.from_int").expect(":doc Number.from_int");
        assert!(text.starts_with("fn from_int(n: Int) -> Self\n"), "{text}");
        assert_eq!(doc_text("Number.to_int"), None);
        // (A method of a trait of a module.)
        let text = doc_text("json.Encode.encode").expect(":doc json.Encode.encode");
        assert!(
            text.starts_with("fn encode(self) -> json.Value\n"),
            "{text}"
        );
        assert_eq!(doc_text("json.Encode.decode"), None);
    }

    #[test]
    fn doc_of_a_let_is_its_type_and_its_doc_comment() {
        let mut repl = repl();
        value(&mut repl, "-- The count.");
        value(&mut repl, "let k = 3");
        assert_eq!(repl.session_doc("k").as_deref(), Some("k: Int\nThe count."));
        value(&mut repl, "let g = { n: Int -> n + k }");
        assert_eq!(repl.session_doc("g").as_deref(), Some("g: Fn(Int) -> Int"));
        // (Of a `let` of a tuple or a record pattern too: for each name
        // it binds.)
        value(&mut repl, "-- The pair.");
        value(&mut repl, "let (a, b) = (1, \"two\")");
        assert_eq!(repl.session_doc("a").as_deref(), Some("a: Int\nThe pair."));
        assert_eq!(
            repl.session_doc("b").as_deref(),
            Some("b: String\nThe pair.")
        );
        value(&mut repl, "type P { x: Int, y: Int }");
        value(&mut repl, "-- The point.");
        value(&mut repl, "let P { x, y } = P { x: 1, y: 2 }");
        assert_eq!(repl.session_doc("y").as_deref(), Some("y: Int\nThe point."));
    }

    #[test]
    fn a_declaration_behind_an_empty_line_or_a_comment_is_a_declaration() {
        let mut repl = repl();
        value(&mut repl, "\nfn f() { 7 }");
        assert_eq!(value(&mut repl, "f()"), "7");
        value(&mut repl, "-- eight\n\nfn g() { 8 }");
        assert_eq!(value(&mut repl, "g()"), "8");
        value(&mut repl, "\n\nlet n = 9");
        assert_eq!(value(&mut repl, "\nn"), "9");
    }

    #[test]
    fn an_error_leaves_the_session_as_it_was() {
        let mut repl = repl();
        value(&mut repl, "let y = 1");
        assert!(!errors(&mut repl, "let x =").is_empty());
        assert!(!errors(&mut repl, "1 + 2.5").is_empty());
        // A redefinition with a type error does not replace `y`.
        assert!(!errors(&mut repl, r#"let y = 1 + "a""#).is_empty());
        assert_eq!(value(&mut repl, "y"), "1");
        // Nor does one that fails when it runs.
        assert!(!errors(&mut repl, "let y = 1 / 0").is_empty());
        assert_eq!(value(&mut repl, "y + 1"), "2");
        // A cell that failed binds nothing.
        assert!(!errors(&mut repl, "let z = 1 / 0").is_empty());
        let messages = errors(&mut repl, "z");
        assert!(
            messages.iter().any(|m| m.contains("'z'")),
            "`z` must be undefined: {messages:?}"
        );
    }

    #[test]
    fn a_function_defined_again_replaces_it_for_every_caller() {
        let mut repl = repl();
        value(&mut repl, "fn f() { 1 }");
        value(&mut repl, "fn g() { f() }");
        value(&mut repl, "let call_f = { -> f() }");
        value(&mut repl, "let taken = f");
        value(&mut repl, "fn f() { 2 }");
        assert_eq!(value(&mut repl, "g()"), "2");
        assert_eq!(value(&mut repl, "call_f()"), "2");
        assert_eq!(value(&mut repl, "f()"), "2");
        // A function value taken before is the function it was then.
        assert_eq!(value(&mut repl, "taken()"), "1");
        // Another type is refused while code of the session names it,
        // and the old one stays.
        let messages = errors(&mut repl, r#"fn f() { "two" }"#);
        assert!(
            messages
                .iter()
                .any(|m| m.contains("'call_f' and 'g' use it")),
            "{messages:?}"
        );
        assert_eq!(value(&mut repl, "g()"), "2");
        // Defined again in the same entry as its users, it is accepted.
        // (An entry of several declarations, which a terminal does not
        // take.)
        value(
            &mut repl,
            "fn f() -> String { \"two\" }\nfn g() -> String { f() }\nlet call_f = { -> f() }",
        );
        assert_eq!(value(&mut repl, "g()"), "two");
        // A `let` binds a name again as before: the code that named the
        // old one keeps it, whatever the new one's type.
        value(&mut repl, "let x = 1");
        value(&mut repl, "fn get_x() { x }");
        value(&mut repl, r#"let x = "s""#);
        assert_eq!(value(&mut repl, "get_x() + 1"), "2");
        assert_eq!(value(&mut repl, "x"), "s");
        // A `let` that binds a name again reads its old value.
        value(&mut repl, "let n = 10");
        value(&mut repl, "let n = n + 1");
        assert_eq!(value(&mut repl, "n"), "11");
    }

    /// An entry that defines a function again and then fails gives the
    /// old one back to its callers.
    #[test]
    fn a_function_defined_again_by_an_entry_that_fails_is_given_back() {
        let mut repl = repl();
        value(&mut repl, "fn f() -> Int { 1 }");
        value(&mut repl, "fn g() -> Int { f() }");
        let messages = errors(&mut repl, "fn f() -> Int { 2 }\nlet boom = 1 / (g() - 2)");
        assert!(
            messages.iter().any(|m| m.contains("division by zero")),
            "{messages:?}"
        );
        assert_eq!(value(&mut repl, "g()"), "1");
        assert_eq!(value(&mut repl, "f()"), "1");
        value(&mut repl, "fn f() -> Int { 3 }");
        assert_eq!(value(&mut repl, "g()"), "3");
    }

    // ── DX2: completion filters on module prefix ──────────────────
    //
    // When the user types a module-qualified prefix like `string.` and
    // hits Tab, the REPL must offer ONLY entries beginning with that
    // module name — never entries from other modules. The key invariant
    // is that `.` is NOT in the word-boundary set used by
    // `SiltHelper::complete`, so the prefix stays `string.` and matches
    // narrow to `string.*`.

    #[test]
    fn test_repl_completion_filters_on_module_prefix() {
        use rustyline::Context;
        use rustyline::completion::Completer;
        use rustyline::history::DefaultHistory;

        let repl = Rc::new(RefCell::new(Repl::new(ProjectSetup::None)));
        assert!(repl.borrow_mut().eval("import string").committed);
        let helper = SiltHelper { repl: repl.clone() };
        let history = DefaultHistory::new();
        let ctx = Context::new(&history);

        // Case 1: `string.` — bare module prefix with trailing dot.
        let line = "string.";
        let (_start, matches) = helper
            .complete(line, line.len(), &ctx)
            .expect("complete must not fail");
        let replacements: Vec<String> = matches.iter().map(|p| p.replacement.clone()).collect();
        assert!(
            !replacements.is_empty(),
            "expected at least one completion for `string.`, got none"
        );
        assert!(
            replacements.iter().any(|r| r == "string.trim"),
            "expected `string.trim` in completions for `string.`, got: {replacements:?}"
        );
        assert!(
            replacements.iter().all(|r| r.starts_with("string.")),
            "all completions for `string.` must begin with `string.`, got: {replacements:?}"
        );
        assert!(
            !replacements.iter().any(|r| r.starts_with("list.")),
            "completions for `string.` must NOT include `list.*`, got: {replacements:?}"
        );

        // Case 2: `string.tr` — narrower prefix; only tr-prefixed suffixes.
        let line = "string.tr";
        let (_start, matches) = helper
            .complete(line, line.len(), &ctx)
            .expect("complete must not fail");
        let replacements: Vec<String> = matches.iter().map(|p| p.replacement.clone()).collect();
        assert!(
            replacements.iter().any(|r| r == "string.trim"),
            "expected `string.trim` in completions for `string.tr`, got: {replacements:?}"
        );
        assert!(
            replacements.iter().all(|r| r.starts_with("string.tr")),
            "all completions for `string.tr` must begin with `string.tr`, got: {replacements:?}"
        );
    }
}
