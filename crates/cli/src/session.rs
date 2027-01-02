//! A session with somebody who types, which is what `asmsql` without a statement starts. Everything lasts until its end: views, temporary tables, what was attached, and what's known about files.

use crate::{
    history::History,
    print::{Printer, print_error},
    table::printable_lines,
    typing::Typing,
    words::Jumps,
};
use runtime::{Cancel, Engine, Init, Session};
use rustyline::{Behavior, CompletionType, Config, Editor, config::BellStyle, error::ReadlineError, history::MemHistory};
use std::{
    fs::{self, OpenOptions},
    io::{self, ErrorKind, IsTerminal, Write},
    mem::zeroed,
    sync::Mutex,
};

/// What there is besides SQL: the name, what comes after it, and what it does.
pub const COMMANDS: [(&str, &str, &str); 5] = [
    (".help", "", "shows this"),
    (".quit", "", "ends the session, and so do exit, quit and Ctrl-D"),
    (".read", "<file>", "runs the statements in a file"),
    (".record", "on|off", "shows what was decided while each statement ran"),
    (".timing", "on|off", "shows how much code was generated for each result, and how long that took"),
];

const KEYS: &str = "
Everything else is SQL. A statement can have several lines, and ends with a semicolon.
The tab key completes words, names of columns and tables, and paths in quotes. Ctrl-C stops a statement, and Ctrl-R searches
for something that you have typed before. Views and tables are gone at the end of the session, unless the views are in
~/.config/asmsql/init.sql.";

/// Whether a line is complete without a semicolon, because it isn't SQL. Nothing in SQL starts with a point, and people who know `psql` start with a backslash.
pub fn is_command(line: &str) -> bool {
    line.starts_with(['.', '\\']) || word_as_command(line).is_some()
}

/// As in other tools.
fn word_as_command(line: &str) -> Option<&'static str> {
    match line.trim_end().trim_end_matches(';') {
        "exit" | "quit" => Some(".quit"),
        "help" => Some(".help"),
        _ => None,
    }
}

/// What a signal needs to know about the session.
struct Running {
    /// Stops the script that's running.
    cancel: Cancel,
    /// How the terminal worked before the session.
    terminal: libc::termios,
}

static RUNNING: Mutex<Option<Running>> = Mutex::new(None);

/// Whether the process goes on after a signal. In a session, Ctrl-C only stops the script that's running.
pub fn goes_on_after(signal: i32) -> bool {
    let running = RUNNING.lock().unwrap();
    let Some(Running { cancel, terminal }) = &*running else { return false };
    // The prompt does the editing on its own.
    let is_at_prompt = settings_of_terminal().c_lflag & libc::ICANON == 0;
    if signal == libc::SIGINT {
        if !is_at_prompt {
            cancel.cancel();
        }
        return true;
    }
    // Nobody could see what they type after that otherwise.
    if is_at_prompt {
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, terminal) };
        // It also marks what's pasted.
        _ = OpenOptions::new().write(true).open("/dev/tty").and_then(|mut terminal| terminal.write_all(b"\x1b[?2004l\n"));
    }
    false
}

fn settings_of_terminal() -> libc::termios {
    unsafe {
        let mut settings = zeroed();
        libc::tcgetattr(libc::STDIN_FILENO, &mut settings);
        settings
    }
}

/// Runs what somebody types until they end it.
pub fn converse(engine: &'static Engine, init: Option<Init>, mut timing: bool) -> Result<(), ReadlineError> {
    eprintln!("asmsql {}, .help shows what there is besides SQL", env!("CARGO_PKG_VERSION"));
    let terminal = settings_of_terminal();
    let mut session = engine.session();
    if let Some(Err(error)) = init.map(|init| session.start(&init)) {
        print_error(&error, session.can_spill());
    }
    let config = Config::builder()
        // If results go to a file, the prompt doesn't.
        .behavior(if io::stdout().is_terminal() { Behavior::Stdio } else { Behavior::PreferTerm })
        .bell_style(BellStyle::None)
        .completion_type(CompletionType::List)
        .completion_show_all_if_ambiguous(true)
        .max_history_size(History::MOST)?
        .build();
    let statements = MemHistory::with_config(&config);
    let mut editor = Editor::<Typing, MemHistory>::with_history(config, statements)?;
    let jumps = Jumps::default();
    jumps.bind(&mut editor);
    editor.set_helper(Some(Typing::new(session.beside(), jumps)));
    let (mut history, before) = History::open();
    for statement in before {
        editor.add_history_entry(statement)?;
    }
    loop {
        // Ctrl-C can come before the script has started.
        let cancel = Cancel::new();
        *RUNNING.lock().unwrap() = Some(Running { cancel: cancel.clone(), terminal });
        editor.helper_mut().expect("it was set").start(session.beside());
        let line = editor.readline("> ");
        editor.helper().expect("it was set").stop();
        let line = match line {
            Ok(line) => line,
            Err(ReadlineError::Interrupted) => continue,
            Err(ReadlineError::Eof) => return Ok(()),
            // Such as from a paste in another encoding. That's no reason to lose the tables of the session.
            Err(ReadlineError::Io(error)) if error.kind() == ErrorKind::InvalidData => {
                eprintln!("error: this wasn't UTF-8");
                continue;
            }
            Err(error) => return Err(error),
        };
        let line = line.trim_end();
        // Statements that are the same as the one before aren't added.
        if !line.is_empty() && editor.add_history_entry(line)? {
            history.add(line);
        }
        if !is_command(line) {
            run(&mut session, line, &cancel, timing);
            continue;
        }
        let (name, argument) = line.split_once(' ').unwrap_or((word_as_command(line).unwrap_or(line), ""));
        let argument = argument.trim();
        match name {
            ".help" => {
                COMMANDS.iter().for_each(|(name, argument, what)| println!("{:<16}{what}", format!("{name} {argument}")));
                println!("{KEYS}");
            }
            ".quit" => return Ok(()),
            ".read" => match fs::read_to_string(argument.trim_matches('\'')) {
                Ok(sql) => run(&mut session, &sql, &cancel, timing),
                Err(error) => eprintln!("error: {}", printable_lines(&format!("{argument}: {error}"))),
            },
            ".record" => switch(&mut session.records, "records", argument),
            ".timing" => switch(&mut timing, "timings", argument),
            _ => eprintln!("error: there's no command {}. .help shows those that there are", printable_lines(name)),
        }
    }
}

/// Turns something on or off.
fn switch(is_on: &mut bool, name: &str, to: &str) {
    *is_on = match to {
        "on" => true,
        "off" => false,
        _ => !*is_on,
    };
    println!("{name} are {}", if *is_on { "on" } else { "off" });
}

fn run(session: &mut Session, sql: &str, cancel: &Cancel, timing: bool) {
    let mut printer = Printer::new(timing);
    if let Err(error) = session.run(sql, cancel, |result| printer.print(&result)) {
        print_error(&error, session.can_spill());
    }
}
