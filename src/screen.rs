//! The terminal while the TUI has it: its modes, switched on and off
//! together, and what comes at sessy from outside (signals, the terminal
//! going away).

use crossterm::cursor::Show;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::backend::CrosstermBackend;
use std::io::{self, BufWriter, IsTerminal, Write};
use std::mem::ManuallyDrop;

/// (Not dropped: that shows the cursor again, which `leave` has done, and
/// panics when the terminal is gone.)
pub type Terminal = ManuallyDrop<ratatui::Terminal<CrosstermBackend<BufWriter<Box<dyn Write>>>>>;

/// Where the TUI is drawn, and with what.
#[derive(Debug, Clone, Copy)]
pub struct Screen {
    /// On stderr: stdout is for the picked session's ID (`--print`).
    pub on_stderr: bool,
    pub mouse: bool,
}

impl Screen {
    fn out(&self) -> Box<dyn Write> {
        if self.on_stderr { Box::new(io::stderr()) } else { Box::new(io::stdout()) }
    }

    /// Whether what's drawn still gets to a terminal.
    pub fn is_there(&self) -> bool {
        let is_terminal =
            if self.on_stderr { io::stderr().is_terminal() } else { io::stdout().is_terminal() };
        is_terminal && !self.hung_up()
    }

    /// The other end has gone (its window closed), though what's left still
    /// says it's a terminal.
    #[cfg(unix)]
    fn hung_up(&self) -> bool {
        let fd = if self.on_stderr { libc::STDERR_FILENO } else { libc::STDOUT_FILENO };
        let mut poll = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
        // SAFETY: one valid pollfd, and no waiting.
        let ready = unsafe { libc::poll(&mut poll, 1, 0) };
        if ready > 0 && poll.revents & libc::POLLNVAL != 0 {
            // macOS can't poll /dev/tty. Writing nothing to it fails once
            // it's gone.
            // SAFETY: no bytes are read from the pointer.
            let written = unsafe { libc::write(fd, [0u8].as_ptr().cast(), 0) };
            return written < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EIO);
        }
        ready > 0 && poll.revents & (libc::POLLHUP | libc::POLLERR) != 0
    }

    #[cfg(not(unix))]
    fn hung_up(&self) -> bool {
        false
    }

    /// Take over the terminal, until `leave`; a panic gives it back too.
    pub fn open(self) -> io::Result<Terminal> {
        let error = |why: String| io::Error::other(format!("sessy needs a terminal ({})", why));
        if !self.is_there() {
            let stream = if self.on_stderr { "stderr" } else { "stdout" };
            return Err(error(format!("{} isn't one", stream)));
        }
        self.enter().map_err(|e| error(e.to_string()))?;
        self.leave_on_panic();
        self.end_when_gone();
        self.terminal().inspect_err(|_| self.leave())
    }

    fn terminal(&self) -> io::Result<Terminal> {
        ratatui::Terminal::new(CrosstermBackend::new(BufWriter::new(self.out()))).map(ManuallyDrop::new)
    }

    /// End sessy once its terminal has gone, which it isn't always told
    /// (SIGHUP can be ignored, as under `nohup`). Not from the event loop:
    /// crossterm reads a terminal that's gone over and over and never returns.
    fn end_when_gone(self) {
        std::thread::spawn(move || {
            while self.is_there() {
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            std::process::exit(129); // as SIGHUP would
        });
    }

    /// Switch the terminal to the TUI's modes.
    pub fn enter(&self) -> io::Result<()> {
        enable_raw_mode()?;
        let mut out = self.out();
        if let Err(e) = execute!(out, EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(e);
        }
        // Kitty keyboard protocol: without it, terminals send legacy codes in
        // which Cmd/Alt+Backspace are indistinguishable from plain Backspace
        // (or never delivered). After entering the alternate screen: each
        // screen has its own flags.
        //
        // Terminals without it ignore the request, so it's sent without
        // checking first: the check waits two seconds for a terminal that
        // doesn't answer, and (with stdout captured by `$(sessy --print)`)
        // puts its question in front of the session ID. Windows consoles
        // don't take it at all.
        if cfg!(unix) {
            let flags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES;
            let _ = execute!(out, PushKeyboardEnhancementFlags(flags));
        }
        let _ = execute!(out, EnableBracketedPaste);
        if self.mouse {
            let _ = execute!(out, EnableMouseCapture);
        }
        Ok(())
    }

    /// Give the terminal back as it was.
    pub fn leave(&self) {
        let mut out = self.out();
        if self.mouse {
            let _ = execute!(out, DisableMouseCapture);
        }
        let _ = execute!(out, DisableBracketedPaste);
        if cfg!(unix) {
            let _ = execute!(out, PopKeyboardEnhancementFlags);
        }
        let _ = execute!(out, LeaveAlternateScreen, Show);
        let _ = disable_raw_mode();
    }

    /// If sessy panics, leave before the message prints; otherwise it's lost
    /// with the alternate screen, and the shell stays in raw mode.
    fn leave_on_panic(self) {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // A background worker's panic is caught there (the preview shows
            // nothing, a match line stays lowercase); the TUI carries on, so
            // leave the terminal, and the screen, alone.
            if std::thread::current().name() != Some("main") {
                return;
            }
            self.leave();
            previous(info);
        }));
    }
}

/// Signals that end sessy, or stop it: noted here and acted on by the event
/// loop, so the terminal is given back first.
#[cfg(unix)]
pub struct Signals {
    end: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(unix)]
impl Signals {
    pub fn watch() -> Self {
        use signal_hook::consts::{SIGHUP, SIGINT, SIGQUIT, SIGTERM, SIGTSTP};
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        let (end, stop, again) = (Arc::default(), Arc::default(), Arc::new(AtomicBool::new(false)));
        for signal in [SIGTERM, SIGHUP, SIGINT, SIGQUIT] {
            // A second one doesn't wait for sessy to be done.
            let _ = signal_hook::flag::register_conditional_shutdown(signal, 128 + signal, Arc::clone(&again));
            let _ = signal_hook::flag::register(signal, Arc::clone(&again));
            let _ = signal_hook::flag::register_usize(signal, Arc::clone(&end), signal as usize);
        }
        let _ = signal_hook::flag::register(SIGTSTP, Arc::clone(&stop));
        Self { end, stop }
    }

    /// The signal asking sessy to end, once there's one.
    pub fn end(&self) -> Option<i32> {
        match self.end.load(std::sync::atomic::Ordering::Relaxed) {
            0 => None,
            signal => Some(signal as i32),
        }
    }

    /// Stop, if asked to since the last call (`kill -TSTP`), with the
    /// terminal given back until sessy is continued. Returns whether it did;
    /// `terminal` starts out empty then.
    pub fn stop_if_asked(&self, screen: &Screen, terminal: &mut Terminal) -> io::Result<bool> {
        if !self.stop.swap(false, std::sync::atomic::Ordering::Relaxed) {
            return Ok(false);
        }
        screen.leave();
        let _ = signal_hook::low_level::emulate_default_handler(signal_hook::consts::SIGTSTP);
        screen.enter()?;
        // (Its `clear` asks where the cursor is, and fails without an answer.)
        *terminal = screen.terminal()?;
        Ok(true)
    }

    /// End the way `signal` ends a program that doesn't handle it, which is
    /// what the shell reports.
    pub fn die(signal: i32) -> ! {
        let _ = signal_hook::low_level::emulate_default_handler(signal);
        std::process::exit(128 + signal);
    }
}

#[cfg(not(unix))]
pub struct Signals;

#[cfg(not(unix))]
impl Signals {
    pub fn watch() -> Self {
        Self
    }

    pub fn end(&self) -> Option<i32> {
        None
    }

    pub fn stop_if_asked(&self, _: &Screen, _: &mut Terminal) -> io::Result<bool> {
        Ok(false)
    }

    pub fn die(signal: i32) -> ! {
        std::process::exit(128 + signal);
    }
}
