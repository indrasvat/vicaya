//! Restore the user's terminal before leaving the TUI.

use crossterm::{
    cursor::Show,
    event::{DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use std::sync::{
    atomic::{AtomicBool, AtomicI32, Ordering},
    Mutex, Once,
};
use std::{cell::Cell, io};

static HOOK: Once = Once::new();
static ACTIVE: AtomicBool = AtomicBool::new(false);
static PANICKED: AtomicBool = AtomicBool::new(false);
static WORKER_PANIC: Mutex<Option<String>> = Mutex::new(None);
static SIGNAL: AtomicI32 = AtomicI32::new(0);
static EDITOR_ACTIVE: AtomicBool = AtomicBool::new(false);

thread_local! {
    static UI_THREAD: Cell<bool> = const { Cell::new(false) };
}

pub struct TerminalGuard;

impl TerminalGuard {
    pub fn enter() -> io::Result<Self> {
        HOOK.call_once(|| {
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                if ACTIVE.load(Ordering::Relaxed) {
                    if UI_THREAD.get() {
                        restore();
                    } else {
                        WORKER_PANIC
                            .lock()
                            .unwrap()
                            .get_or_insert_with(|| info.to_string());
                        PANICKED.store(true, Ordering::Release);
                        return;
                    }
                }
                previous(info);
            }));
        });
        enable_raw_mode()?;
        UI_THREAD.set(true);
        PANICKED.store(false, Ordering::Relaxed);
        ACTIVE.store(true, Ordering::Relaxed);
        let guard = Self;
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        )?;
        Ok(guard)
    }
}

fn restore() {
    let _ = disable_raw_mode();
    let mut stdout = io::stdout().lock();
    let _ = execute!(stdout, DisableBracketedPaste, DisableMouseCapture);
    if ACTIVE.swap(false, Ordering::Relaxed) {
        let _ = execute!(stdout, LeaveAlternateScreen);
    }
    let _ = execute!(stdout, Show);
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore();
        UI_THREAD.set(false);
        if let Some(message) = WORKER_PANIC.lock().unwrap().take() {
            eprintln!("{message}");
        }
    }
}

pub fn interrupted() -> bool {
    SIGNAL.load(Ordering::Relaxed) != 0 || worker_panicked()
}

pub fn worker_panicked() -> bool {
    PANICKED.load(Ordering::Acquire)
}

pub struct ShutdownSignals(Vec<(libc::c_int, libc::sigaction)>);

extern "C" fn record_signal(signal: libc::c_int) {
    if matches!(signal, libc::SIGINT | libc::SIGQUIT) && EDITOR_ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    let _ = SIGNAL.compare_exchange(0, signal, Ordering::Relaxed, Ordering::Relaxed);
}

impl ShutdownSignals {
    pub fn install() -> io::Result<Self> {
        SIGNAL.store(0, Ordering::Relaxed);
        let mut guard = Self(Vec::new());
        for signal in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT] {
            // SAFETY: all signals are valid; sigaction fills previous before it is read.
            unsafe {
                let mut previous: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(signal, std::ptr::null(), &mut previous) == -1 {
                    return Err(io::Error::last_os_error());
                }
                if previous.sa_sigaction == libc::SIG_IGN {
                    continue;
                }
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = record_signal as *const () as libc::sighandler_t;
                libc::sigemptyset(&mut action.sa_mask);
                if libc::sigaction(signal, &action, std::ptr::null_mut()) == -1 {
                    return Err(io::Error::last_os_error());
                }
                guard.0.push((signal, previous));
            }
        }
        Ok(guard)
    }

    pub fn reraise_pending(&self) {
        let signal = SIGNAL.load(Ordering::Relaxed);
        if signal != 0 {
            // SAFETY: the recorded termination signal is valid. The terminal is
            // already restored. Re-deliver to this process with its default action.
            unsafe {
                libc::signal(signal, libc::SIG_DFL);
                libc::raise(signal);
            }
            std::process::exit(128 + signal);
        }
    }

    pub fn while_editing<T>(&self, edit: impl FnOnce() -> T) -> T {
        // Keep caught dispositions so exec resets them in the editor. Only
        // this process ignores interactive interrupts for the duration.
        EDITOR_ACTIVE.store(true, Ordering::Relaxed);
        self.reraise_pending();
        let result = edit();
        EDITOR_ACTIVE.store(false, Ordering::Relaxed);
        self.reraise_pending();
        result
    }
}

impl Drop for ShutdownSignals {
    fn drop(&mut self) {
        for (signal, previous) in &self.0 {
            // SAFETY: previous is the disposition returned by sigaction for signal.
            unsafe { libc::sigaction(*signal, previous, std::ptr::null_mut()) };
        }
    }
}
