//! A pseudo terminal with the tool in it, and somebody who types there.

use std::{
    fs::File,
    io::{Read, Write},
    mem::zeroed,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    ptr::null_mut,
    time::{Duration, Instant},
};

/// Builds for tests are slow, and other tests run at the same time.
const LONGEST: Duration = Duration::from_secs(30);

pub struct Terminal {
    child: Child,
    ours: File,
    /// The other side, where the program is.
    theirs: OwnedFd,
    screen: Screen,
    /// In which line the latest prompt is.
    prompt: usize,
    /// How often the enter key was pressed since then.
    entered: usize,
}

impl Terminal {
    /// Starts a session and waits for its prompt.
    pub fn start(home: &Path, columns: u16, args: &[&str]) -> Terminal {
        Terminal::with(home, columns, args, |_| ())
    }

    pub fn with(home: &Path, columns: u16, args: &[&str], change: impl FnOnce(&mut Command)) -> Terminal {
        let (mut ours, mut theirs) = (0, 0);
        let mut size = libc::winsize { ws_row: 50, ws_col: columns, ws_xpixel: 0, ws_ypixel: 0 };
        assert_eq!(unsafe { libc::openpty(&mut ours, &mut theirs, null_mut(), null_mut(), &mut size) }, 0);
        let (ours, theirs) = unsafe { (File::from_raw_fd(ours), OwnedFd::from_raw_fd(theirs)) };
        let mut command = Command::new(env!("CARGO_BIN_EXE_asmsql"));
        command.args(args).current_dir(home).env("HOME", home).env("TERM", "xterm").env("NO_COLOR", "1").env_remove("XDG_CONFIG_HOME").env_remove("XDG_STATE_HOME");
        command.stdin(Stdio::from(theirs.try_clone().unwrap())).stdout(Stdio::from(theirs.try_clone().unwrap())).stderr(Stdio::from(theirs.try_clone().unwrap()));
        change(&mut command);
        unsafe {
            // Only then does Ctrl-C get to it. If a shell has started the tests in the background, it would be ignored.
            command.pre_exec(|| {
                libc::setsid();
                libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0);
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                Ok(())
            })
        };
        let mut terminal = Terminal { child: command.spawn().unwrap(), ours, theirs, screen: Screen::default(), prompt: 0, entered: 0 };
        terminal.wait_for("\n> ");
        terminal
    }

    pub fn types(&mut self, text: impl AsRef<[u8]>) {
        self.ours.write_all(text.as_ref()).unwrap();
        self.entered += text.as_ref().iter().filter(|byte| **byte == b'\r').count();
    }

    /// Types something and the enter key, and returns what comes before the next prompt. Times are left out.
    pub fn enter(&mut self, text: &str) -> String {
        self.types(text);
        let output = self.prompt + self.entered + 1;
        self.types("\r");
        let prompt = self.prompt;
        self.wait(&format!("the prompt after {text:?}"), |screen| screen.row > prompt && screen.text().ends_with("\n> "));
        let shown = self.shown();
        let new: Vec<&str> = shown.split('\n').skip(output).collect();
        new[..new.len() - 1].iter().map(|line| without_time(line) + "\n").collect()
    }

    /// Everything so far, without blanks at the end of lines except for the last one.
    pub fn shown(&self) -> String {
        self.screen.text()
    }

    /// Waits until everything that's there ends like this.
    pub fn wait_for(&mut self, end: &str) {
        self.wait(&format!("{end:?}"), |screen| screen.text().ends_with(end));
    }

    /// Waits until the prompt is gone, because something runs.
    pub fn wait_until_it_runs(&mut self) {
        let start = Instant::now();
        while !self.is_usual() {
            assert!(start.elapsed() < LONGEST, "{}", self.shown());
            self.read(Duration::from_millis(10));
        }
    }

    /// Whether the terminal does the editing, and not the program.
    pub fn is_usual(&self) -> bool {
        unsafe {
            let mut settings: libc::termios = zeroed();
            assert_eq!(libc::tcgetattr(self.theirs.as_raw_fd(), &mut settings), 0);
            settings.c_lflag & libc::ICANON != 0
        }
    }

    pub fn send(&self, signal: i32) {
        unsafe { libc::kill(self.child.id() as i32, signal) };
    }

    pub fn ends_after(&mut self, text: &str) -> ExitStatus {
        self.types(text);
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(start.elapsed() < LONGEST, "it still runs after {text:?}:\n{}", self.shown());
            self.read(Duration::from_millis(10));
        }
    }

    fn wait(&mut self, what: &str, is_done: impl Fn(&Screen) -> bool) {
        let start = Instant::now();
        while !is_done(&self.screen) {
            assert!(start.elapsed() < LONGEST, "there should be {what}:\n{}", self.shown());
            self.read(Duration::from_millis(100));
        }
        if self.shown().ends_with("\n> ") {
            (self.prompt, self.entered) = (self.screen.row, 0);
        }
    }

    /// Reads what the program has written, if there's something before the time is over.
    fn read(&mut self, patience: Duration) {
        let mut asked = libc::pollfd { fd: self.ours.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut asked, 1, patience.as_millis() as i32) } == 1 && asked.revents & libc::POLLIN != 0 {
            let mut bytes = [0; 4096];
            let count = self.ours.read(&mut bytes).unwrap();
            self.screen.write(&bytes[..count]);
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // After a test that has failed.
        _ = self.child.kill();
        _ = self.child.wait();
    }
}

/// `1 row, 0.5 ms` changes each time.
fn without_time(line: &str) -> String {
    match line.rsplit_once(", ") {
        Some((rows, time)) if rows.ends_with(" row") || rows.ends_with(" rows") => format!("{rows}, … {}", time.split(' ').nth(1).unwrap()),
        _ => line.into(),
    }
}

/// What a terminal shows after everything that was written to it, as far as the tool needs it. Lines never go away at the top.
#[derive(Default)]
struct Screen {
    lines: Vec<Vec<char>>,
    row: usize,
    column: usize,
    /// The start of a character or of a command that isn't complete yet.
    rest: Vec<u8>,
}

impl Screen {
    fn text(&self) -> String {
        // What's empty below the cursor was there before.
        let last = self.lines.iter().rposition(|line| !line.is_empty()).unwrap_or(0).max(self.row);
        let lines = self.lines.iter().take(last + 1).enumerate().map(|(at, line)| {
            let line: String = line.iter().collect();
            // A prompt ends with a blank.
            if at == last { line } else { line.trim_end().into() }
        });
        lines.collect::<Vec<_>>().join("\n")
    }

    fn write(&mut self, bytes: &[u8]) {
        self.rest.extend(bytes);
        let whole = match std::str::from_utf8(&self.rest) {
            Ok(_) => self.rest.len(),
            Err(error) => error.valid_up_to(),
        };
        let text = String::from_utf8(self.rest.drain(..whole).collect()).unwrap();
        let mut left = &text[..];
        while let Some(character) = left.chars().next() {
            let after = &left[character.len_utf8()..];
            if character != '\x1b' {
                self.character(character);
                left = after;
                continue;
            }
            // All commands have a letter at their end.
            let Some(end) = after.find(|c: char| c.is_ascii_alphabetic()) else { break };
            self.command(&after[..end], after.as_bytes()[end]);
            left = &after[end + 1..];
        }
        self.rest.splice(..0, left.bytes());
    }

    fn line(&mut self) -> &mut Vec<char> {
        self.lines.resize(self.lines.len().max(self.row + 1), vec![]);
        &mut self.lines[self.row]
    }

    fn character(&mut self, character: char) {
        match character {
            '\n' => {
                self.row += 1;
                self.line();
            }
            '\r' => self.column = 0,
            _ => {
                let column = self.column;
                let line = self.line();
                line.resize(line.len().max(column + 1), ' ');
                line[column] = character;
                self.column += 1;
            }
        }
    }

    fn command(&mut self, arguments: &str, name: u8) {
        let number = || arguments.trim_start_matches('[').parse().unwrap_or(1);
        match name {
            b'A' => self.row -= number(),
            b'B' => self.row += number(),
            b'C' => self.column += number(),
            b'D' => self.column -= number(),
            b'K' | b'J' => {
                let column = self.column;
                self.line().truncate(column);
                if name == b'J' {
                    self.lines.truncate(self.row + 1);
                }
            }
            // Settings, such as for marking what's pasted.
            b'h' | b'l' if arguments.starts_with("[?") => {}
            _ => panic!("the terminal doesn't know {arguments:?} {:?}", name as char),
        }
    }
}
