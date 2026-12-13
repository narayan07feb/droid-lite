//! A shell in a pseudo terminal and the screen it draws, for the Terminal tab. No UI code.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::num::NonZeroU16;
use std::path::Path;
use std::process::{Child, Command, ExitStatus};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::{Duration, Instant};

/// Lines kept above the screen. Each cell takes 32 bytes: 32 MB at 200 columns.
const SCROLLBACK: usize = 5_000;
/// Output is read in pieces of this size; at most [`QUEUED`] wait, then the shell waits for us.
const PIECE: usize = 4096;
const QUEUED: usize = 16;
/// Key presses, pastes and answers that wait for a program that does not read; more are dropped.
const TYPED: usize = 1024;
/// The most time one frame spends on output: a flood (`yes`) never holds the window.
const BUDGET: Duration = Duration::from_millis(4);
/// The same in a hidden window, which gets only a few turns a second and draws nothing.
const HIDDEN_BUDGET: Duration = Duration::from_millis(50);
/// How long a closed shell may take to end (it passes the hangup on to its jobs) before it is killed.
const GRACE: Duration = Duration::from_millis(300);

/// The user's shell. A window opened from the Finder may have no `SHELL`. `DROID_LITE_SHELL`: tests.
pub fn shell() -> OsString {
    ["DROID_LITE_SHELL", "SHELL"]
        .iter()
        .find_map(|k| std::env::var_os(k).filter(|s| !s.is_empty()))
        .unwrap_or_else(|| if cfg!(target_os = "macos") { "/bin/zsh" } else { "/bin/sh" }.into())
}

pub struct Terminal {
    parser: vt100::Parser<Answers>,
    output: Receiver<Vec<u8>>,
    /// To the thread that writes: a program that does not read its input never blocks the window.
    input: SyncSender<Vec<u8>>,
    master: std::fs::File,
    child: Child,
    ended: Option<ExitStatus>,
}

impl Terminal {
    /// Starts `shell` as a login shell in `dir`.
    pub fn start(
        shell: &OsStr,
        dir: &Path,
        rows: u16,
        cols: u16,
        ctx: &egui::Context,
    ) -> io::Result<Terminal> {
        let mut cmd = Command::new(shell);
        cmd.arg("-l")
            .current_dir(dir)
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor");
        if ["LC_ALL", "LC_CTYPE", "LANG"].iter().all(|k| std::env::var_os(k).is_none()) {
            cmd.env("LANG", if cfg!(target_os = "macos") { "en_US.UTF-8" } else { "C.UTF-8" });
        }
        let (rows, cols) = (size(rows), size(cols));
        let (master, child) = spawn(cmd, rows.get(), cols.get())?;
        let (out, output) = sync_channel::<Vec<u8>>(QUEUED);
        let (input, typed) = sync_channel::<Vec<u8>>(TYPED);
        // a job that outlives the shell keeps the terminal open, so its end is not the end of the output
        let (pid, c) = (child.id(), ctx.clone());
        std::thread::spawn(move || {
            wait_for(pid);
            c.request_repaint();
        });
        let terminal = Terminal {
            parser: vt100::Parser::new_with_callbacks(rows, cols, SCROLLBACK, Answers::default()),
            output,
            input,
            master,
            child,
            ended: None,
        };
        // from here an error ends the shell (Drop)
        let (mut from, mut to) = (terminal.master.try_clone()?, terminal.master.try_clone()?);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let mut piece = [0; PIECE];
            // the end of the shell is 0 bytes on macOS and an error (EIO) on Linux
            loop {
                match from.read(&mut piece) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        // after the terminal closed, what still comes is read and dropped: a job that
                        // was detached goes on, and the shell can end (macOS waits for the output)
                        if out.send(piece[..n].to_vec()).is_ok() {
                            ctx.request_repaint();
                        }
                    }
                }
            }
            ctx.request_repaint();
        });
        std::thread::spawn(move || {
            while let Ok(bytes) = typed.recv() {
                if to.write_all(&bytes).is_err() {
                    return;
                }
            }
        });
        Ok(terminal)
    }

    /// Takes the output that arrived, for a bounded time. True when the screen changed.
    pub fn poll(&mut self, ctx: &egui::Context) -> bool {
        let hidden = ctx.input(|i| i.viewport().visible() == Some(false));
        let budget = if hidden { HIDDEN_BUDGET } else { BUDGET };
        let start = Instant::now();
        let mut changed = false;
        while let Ok(piece) = self.output.try_recv() {
            self.parser.process(&piece);
            changed = true;
            if start.elapsed() > budget {
                ctx.request_repaint();
                break;
            }
        }
        let answers = std::mem::take(&mut self.parser.callbacks_mut().0);
        if !answers.is_empty() {
            self.send(answers);
        }
        changed
    }

    /// How the shell ended, once it has.
    pub fn ended(&mut self) -> Option<ExitStatus> {
        if self.ended.is_none() {
            self.ended = self.child.try_wait().ok().flatten();
        }
        self.ended
    }

    fn ends_within(&mut self, wait: Duration) -> bool {
        let end = Instant::now() + wait;
        while self.ended().is_none() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        self.ended.is_some()
    }

    pub fn send(&self, bytes: Vec<u8>) {
        let _ = self.input.try_send(bytes); // full, or the shell ended: nothing reads it
    }

    /// Pasted text, as typed. Control characters are left out: text from a web page can neither end the
    /// bracketed paste early nor press a key.
    pub fn paste(&self, text: &str) {
        let mut s: String = text
            .replace("\r\n", "\n")
            .chars()
            .filter(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t'))
            .map(|c| if c == '\n' { '\r' } else { c })
            .collect();
        if self.screen().bracketed_paste() {
            s = format!("\x1b[200~{s}\x1b[201~");
        }
        self.send(s.into_bytes());
    }

    /// True when the size changed.
    pub fn resize(&mut self, rows: u16, cols: u16) -> bool {
        let (rows, cols) = (size(rows), size(cols));
        let changed = self.screen().size() != (rows, cols);
        if changed {
            self.parser.screen_mut().set_size(rows, cols);
            set_size(&self.master, rows.get(), cols.get());
        }
        changed
    }

    pub fn screen(&self) -> &vt100::Screen {
        self.parser.screen()
    }

    /// Shows the text `back` lines above the newest; it stops at the oldest line kept.
    pub fn scroll_to(&mut self, back: usize) {
        self.parser.screen_mut().set_scrollback(back);
    }
}

impl Drop for Terminal {
    /// The shell gets the hangup a closed terminal window sends (it ends its jobs), then a kill.
    fn drop(&mut self) {
        if self.ended().is_some() {
            return;
        }
        self.output = sync_channel(0).1; // the reader thread no longer waits for us
        hang_up(&self.child);
        if !self.ends_within(GRACE) {
            let _ = self.child.kill();
            self.ends_within(GRACE); // never longer: this is the window's thread
        }
    }
}

fn size(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).unwrap_or(NonZeroU16::MIN)
}

/// Answers a program waits for (`gh` asks where the cursor is before it draws a menu). Each is a fixed
/// text or a number: nothing on the screen can come back as typed input. The title and the clipboard
/// requests stay without an answer.
#[derive(Default)]
struct Answers(Vec<u8>);

impl vt100::Callbacks for Answers {
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        _: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let first = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        match (i1, first, c) {
            (None, 0, 'c') => self.0.extend(b"\x1b[?6c"), // a plain VT102
            (None, 5, 'n') => self.0.extend(b"\x1b[0n"),
            (None, 6, 'n') => {
                let (row, col) = screen.cursor_position();
                self.0.extend(format!("\x1b[{};{}R", row + 1, col + 1).bytes());
            }
            _ => {}
        }
    }
}

#[cfg(unix)]
fn winsize(rows: u16, cols: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

/// `cmd` as the leader of a new session whose terminal is the returned file.
#[cfg(unix)]
fn spawn(mut cmd: Command, rows: u16, cols: u16) -> io::Result<(std::fs::File, Child)> {
    use std::os::fd::{FromRawFd, OwnedFd};
    let (mut master, mut slave) = (-1, -1);
    let mut size = winsize(rows, cols);
    // SAFETY: both file numbers are written by the call; no name and no settings are asked for
    let r = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut size, // macOS asks for a `*mut`, Linux for a `*const`
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openpty just opened both and nothing else owns them
    let (master, slave) = unsafe { (std::fs::File::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    // a Gradle or adb started later must not keep this terminal open
    // shortcut: one started by another thread before the next lines does, until it ends; take
    // posix_openpt with O_CLOEXEC if that is ever seen
    for fd in [std::os::fd::AsRawFd::as_raw_fd(&master), std::os::fd::AsRawFd::as_raw_fd(&slave)] {
        // SAFETY: an open file number of ours
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    // Backspace takes out a whole é, not one of its bytes, where the terminal itself edits the line
    // SAFETY: an open terminal of ours; `t` is only used once the call filled it
    unsafe {
        let mut t = std::mem::zeroed::<libc::termios>();
        let fd = std::os::fd::AsRawFd::as_raw_fd(&slave);
        if libc::tcgetattr(fd, &raw mut t) == 0 {
            t.c_iflag |= libc::IUTF8;
            libc::tcsetattr(fd, libc::TCSANOW, &raw const t);
        }
    }
    cmd.stdin(slave.try_clone()?).stdout(slave.try_clone()?).stderr(slave);
    // SAFETY: only system calls that are safe between fork and exec
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut cmd, || {
            // an app started by `nohup` or by `&` in a script passes "ignore the hangup" or "ignore
            // Ctrl+C" on to every command
            for signal in 1..32 {
                libc::signal(signal, libc::SIG_DFL); // the two that cannot change stay as they are
            }
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn()?;
    Ok((master, child)) // `cmd` and its copies of the slave close here
}

#[cfg(unix)]
fn set_size(master: &std::fs::File, rows: u16, cols: u16) {
    let size = winsize(rows, cols);
    // SAFETY: reads one winsize
    unsafe { libc::ioctl(std::os::fd::AsRawFd::as_raw_fd(master), libc::TIOCSWINSZ as _, &size) };
}

/// Returns once the child `pid` ended, and leaves it to be reaped by its owner. If that was first, it
/// returns at once.
#[cfg(unix)]
fn wait_for(pid: u32) {
    // SAFETY: the call fills `info`, which is not read
    unsafe {
        let mut info = std::mem::zeroed::<libc::siginfo_t>();
        while libc::waitid(libc::P_PID, pid as _, &raw mut info, libc::WEXITED | libc::WNOWAIT) < 0
            && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
        {}
    }
}

/// Only for a child that is not reaped yet: until then its pid cannot be another's.
#[cfg(unix)]
fn hang_up(child: &Child) {
    // SAFETY: a signal to our own child
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGHUP) };
}

#[cfg(not(unix))]
fn spawn(_: Command, _: u16, _: u16) -> io::Result<(std::fs::File, Child)> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "The terminal needs macOS or Linux"))
}

#[cfg(not(unix))]
fn set_size(_: &std::fs::File, _: u16, _: u16) {}

#[cfg(not(unix))]
fn hang_up(_: &Child) {}

#[cfg(not(unix))]
fn wait_for(_: u32) {}

#[cfg(test)]
impl Terminal {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }
    pub fn is_over(&self) -> bool {
        self.ended.is_some()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh() -> Terminal {
        let ctx = egui::Context::default();
        let mut t = Terminal::start(OsStr::new("/bin/sh"), Path::new("/"), 24, 80, &ctx).unwrap();
        t.send(b"PS1='ready> '\r".to_vec());
        until(&mut t, "a prompt", |t| t.screen().contents().trim_end().ends_with("ready>"));
        t
    }

    fn until(t: &mut Terminal, what: &str, ok: impl Fn(&mut Terminal) -> bool) {
        let ctx = egui::Context::default();
        let end = Instant::now() + Duration::from_secs(10);
        while !ok(t) {
            assert!(Instant::now() < end, "{what}:\n{}", t.screen().contents());
            t.poll(&ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fn shows(t: &mut Terminal, text: &str) {
        until(t, text, |t| t.screen().contents().contains(text));
    }

    #[test]
    fn a_shell_runs_in_a_terminal_of_the_given_size() {
        let mut t = sh();
        t.send("stty size; echo $((6*7)) é; pwd; echo $TERM\r".into());
        shows(&mut t, "24 80\n42 é\n/\nxterm-256color");
        t.resize(30, 100);
        t.send(b"stty size\r".to_vec());
        shows(&mut t, "30 100");
        t.resize(0, 0); // a panel dragged to nothing
        assert_eq!(t.screen().size(), (NonZeroU16::MIN, NonZeroU16::MIN));
    }

    #[test]
    fn ctrl_c_stops_the_running_command_and_the_shell_lives_on() {
        let mut t = sh();
        t.send(b"echo started; sleep 1000\r".to_vec());
        until(&mut t, "started", |t| t.screen().contents().contains("\nstarted"));
        t.send(vec![0x03]);
        t.send(b"echo after-$((1+1))\r".to_vec());
        shows(&mut t, "after-2");
    }

    #[test]
    fn a_closed_terminal_ends_its_shell_and_its_command() {
        let mut t = sh();
        t.send(b"sleep 1000 & echo pid-$!-end; fg\r".to_vec());
        until(&mut t, "the pid", |t| t.screen().contents().contains("-end\n"));
        let text = t.screen().contents();
        let pid: i32 = text.split("\npid-").nth(1).unwrap().split('-').next().unwrap().parse().unwrap();
        let shell = t.child.id() as i32;
        let lives = |pid| unsafe { libc::kill(pid, 0) } == 0;
        assert!(lives(pid) && lives(shell));
        let start = Instant::now();
        drop(t);
        assert!(!lives(shell), "the shell is reaped");
        assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
        let end = Instant::now() + Duration::from_secs(5);
        while lives(pid) {
            assert!(Instant::now() < end, "its command still runs");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_shell_that_ignores_the_hangup_is_killed() {
        let mut t = sh();
        t.send(b"trap '' HUP; echo trapped-$((1+1))\r".to_vec());
        shows(&mut t, "trapped-2");
        let shell = t.child.id() as i32;
        drop(t);
        assert_ne!(unsafe { libc::kill(shell, 0) }, 0);
    }

    #[test]
    fn the_end_of_the_shell_is_seen() {
        let mut t = sh();
        assert!(t.ended().is_none());
        t.send(b"exit 3\r".to_vec());
        until(&mut t, "the end", |t| t.ended().is_some());
        assert_eq!(t.ended().unwrap().code(), Some(3));
    }

    /// The two files of the terminal close in every program the app starts: otherwise a Gradle started
    /// later keeps a closed shell's terminal open.
    #[test]
    fn other_programs_do_not_get_the_terminal() {
        use std::os::fd::AsRawFd;
        let t = sh();
        let flags = unsafe { libc::fcntl(t.master.as_raw_fd(), libc::F_GETFD) };
        assert_eq!(flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
    }

    #[test]
    fn a_flood_takes_a_bounded_time_per_frame() {
        let mut t = sh();
        let (tx, rx) = sync_channel(5000);
        for _ in 0..5000 {
            tx.send(b"y\r\n".repeat(PIECE / 3)).unwrap(); // 20 MB: seconds of work
        }
        t.output = rx;
        let start = Instant::now();
        assert!(t.poll(&egui::Context::default()));
        assert!(start.elapsed() < Duration::from_secs(1), "{:?}", start.elapsed());
        let left = t.output.try_iter().count();
        assert!((1..5000).contains(&left), "{left}");
    }

    /// A job left behind keeps the terminal open: the window still hears that the shell ended.
    #[test]
    fn the_end_of_the_shell_asks_for_a_frame() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let ctx = egui::Context::default();
        let asked = std::sync::Arc::new(AtomicBool::new(false));
        let a = asked.clone();
        ctx.set_request_repaint_callback(move |_| a.store(true, Ordering::SeqCst));
        let mut t = Terminal::start(OsStr::new("/bin/sh"), Path::new("/"), 24, 80, &ctx).unwrap();
        let end = Instant::now() + Duration::from_secs(10);
        t.send(b"nohup sleep 12 > /dev/null 2>&1 & sleep 1; exit\r".to_vec());
        // only frames that were asked for look at the shell
        while t.ended.is_none() {
            assert!(Instant::now() < end, "no frame was asked for:\n{}", t.screen().contents());
            if asked.swap(false, Ordering::SeqCst) {
                ctx.run_ui(Default::default(), |_| {}).textures_delta.clear(); // egui asks once per frame
                t.poll(&ctx);
                t.ended();
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn backspace_takes_out_a_whole_character() {
        let mut t = sh();
        t.send(b"echo go-$((1+1)); wc -c\r".to_vec());
        shows(&mut t, "go-2"); // the shell no longer edits the line
        t.send("aé\x7fb\r\x04".into());
        // a, b and the line end: half an é does not show on the screen, but it counts
        until(&mut t, "3 bytes", |t| t.screen().contents().lines().any(|l| l.trim() == "3"));
    }

    #[test]
    fn answers_to_a_program_that_does_not_read_do_not_pile_up() {
        let mut t = sh();
        let (tx, rx) = sync_channel(TYPED);
        t.input = tx;
        for _ in 0..TYPED + 10 {
            t.send(b"x".to_vec());
        }
        assert_eq!(rx.try_iter().count(), TYPED);
    }

    /// The program reads none of it: more than the terminal's own buffer holds, and the caller goes on.
    #[test]
    fn typing_to_a_program_that_does_not_read_never_blocks() {
        let mut t = sh();
        t.send(b"echo busy-$((1+1)); sleep 1000\r".to_vec());
        shows(&mut t, "busy-2");
        let start = Instant::now();
        t.paste(&"line\n".repeat(200_000));
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn pasted_text_cannot_press_keys() {
        let sent = |text: &str, bracketed: bool| {
            let mut t = sh();
            let (tx, rx) = sync_channel(1);
            t.input = tx;
            if bracketed {
                t.parser.process(b"\x1b[?2004h");
            }
            t.paste(text);
            String::from_utf8(rx.recv().unwrap()).unwrap()
        };
        assert_eq!(sent("a\r\nb\tc\n", false), "a\rb\tc\r");
        let evil = "ls\x1b[20\x1b[201~1~\nrm x\x03\u{9b}201~";
        assert_eq!(sent(evil, true), "\x1b[200~ls[20[201~1~\rrm x201~\x1b[201~");
    }

    #[test]
    fn only_questions_with_a_harmless_answer_are_answered() {
        let mut p = vt100::Parser::new_with_callbacks(size(24), size(80), 0, Answers::default());
        p.process(b"ab\x1b[6n\x1b[5n\x1b[c");
        assert_eq!(p.callbacks().0, b"\x1b[1;3R\x1b[0n\x1b[?6c");
        p.callbacks_mut().0.clear();
        // the title, the clipboard, the window size, settings, a second kind of device question
        p.process(b"\x1b]2;rm x\x07\x1b[21t\x1b]52;c;?\x07\x1b]52;c;cm0=\x07\x1b[18t\x1b]10;?\x07\x1b[>c\x1bP$qm\x1b\\\x05");
        assert_eq!(p.callbacks().0, b"");
    }

    /// As in an app that `nohup` or a script's `&` started.
    #[test]
    fn commands_do_not_inherit_ignored_signals() {
        // SAFETY: no code here uses this signal
        unsafe { libc::signal(libc::SIGUSR1, libc::SIG_IGN) };
        let mut t = sh();
        t.send(b"sh -c 'kill -USR1 $$; echo still-$((1+1))'; echo over-$((1+1))\r".to_vec());
        shows(&mut t, "over-2");
        unsafe { libc::signal(libc::SIGUSR1, libc::SIG_DFL) };
        assert!(!t.screen().contents().contains("still-2"));
    }

    /// The closed terminal no longer takes output: the job that floods it ends, and nothing waits.
    #[test]
    fn closing_during_a_flood_takes_no_time_and_a_detached_job_goes_on() {
        let file = std::env::temp_dir().join(format!("droid-lite-term-{}", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let mut t = sh();
        // more output than the waiting pieces and the terminal's own buffer hold, then the mark
        let job = "i=0; while [ $i -lt 9000 ]; do i=$((i+1)); echo some-words-to-fill-it-$i || exit; done; echo x >";
        let line = format!("(trap '' HUP; {job} {}) & sleep 1000\r", file.display());
        t.send(line.into_bytes());
        until(&mut t, "the flood", |t| {
            t.screen().contents().lines().any(|l| l.starts_with("some-words-"))
        });
        let start = Instant::now();
        drop(t);
        assert!(start.elapsed() < Duration::from_secs(1), "{:?}", start.elapsed());
        let end = Instant::now() + Duration::from_secs(10);
        while !file.exists() {
            assert!(Instant::now() < end, "the detached job stands still");
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = std::fs::remove_file(&file);
    }
}
