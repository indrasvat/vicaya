use super::*;
use crate::state::{Action, FocusTarget};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

const CHILD_CASE: &str = "VICAYA_TEST_PTY_CASE";
const BUDGET: Duration = Duration::from_secs(5);
const ALT_ENTER: &[u8] = b"\x1b[?1049h";
const ALT_LEAVE: &[u8] = b"\x1b[?1049l";
const CURSOR_SHOW: &[u8] = b"\x1b[?25h";

#[test]
fn pty_child() {
    let Ok(case) = std::env::var(CHILD_CASE) else {
        return;
    };
    run_with(|| {
        if case == "panic" {
            panic!("isolated PTY panic");
        }
        let mut app = AppState::new();
        if case == "worker panic" {
            let _ = std::thread::spawn(|| panic!("background PTY panic")).join();
            println!("last UI frame");
            app.quit();
        }
        if case == "clipboard wait" {
            copy_to_clipboard("fixture.txt", &mut app);
            app.quit();
        }
        if case == "editor wait" {
            app.open_in_editor = Some("fixture.txt".into());
            app.quit();
        }
        app.preview.is_visible = true;
        app.search.focus = match case.as_str() {
            "results" => FocusTarget::Results,
            "preview" => FocusTarget::Preview,
            _ => FocusTarget::Input,
        };
        app.mode = match case.as_str() {
            "help" => AppMode::Help,
            "drishti" => AppMode::DrishtiSwitcher,
            "kriya" => AppMode::KriyaSuchi,
            "preview search" => AppMode::PreviewSearch,
            "ksetra" => AppMode::KsetraInput,
            "confirm" => AppMode::Confirm(Action::Quit),
            _ => AppMode::Search,
        };
        app.search.set_results(vec![vicaya_index::SearchResult {
            path: "fixture.txt".into(),
            name: "fixture.txt".into(),
            score: 1.0,
            size: 1,
            mtime: 0,
        }]);
        app
    })
    .unwrap();
}

struct Pty {
    child: Child,
    master: Option<File>,
    slave: Option<File>,
    output: Vec<u8>,
    state: tempfile::TempDir,
}

impl Pty {
    fn spawn(case: &str) -> Self {
        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize {
            ws_row: 30,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: openpty initializes the two owned descriptors on success.
        let (master, slave) = unsafe {
            assert_eq!(
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &raw mut size
                ),
                0,
                "{}",
                io::Error::last_os_error()
            );
            let master = File::from_raw_fd(master);
            let slave = File::from_raw_fd(slave);
            for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
                assert_eq!(libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC), 0);
            }
            assert_eq!(
                libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK),
                0
            );
            (master, slave)
        };
        let state = tempfile::tempdir_in("/tmp").unwrap();
        fs::write(state.path().join("fixture.txt"), "preview contents").unwrap();
        let ordinary = "#!/bin/sh\nprintf '%s\n' \"$0\" >> actions\n";
        let waiting = "#!/bin/sh\nprintf 'helper PID %s\n' \"$$\"\nread line < helper-fifo\n";
        let editor = r#"#!/bin/sh
/bin/stty isig
trap 'printf "editor handled SIGINT\n"' INT
trap '' HUP
printf 'helper PID %s\n' "$$"
exec 3<helper-fifo
printf 'editor ready\n'
{ read -r line <&3 || read -r line <&3; } && printf '%s\n' "$line" > fixture.txt
"#;
        if case.ends_with(" wait") {
            let fifo = std::ffi::CString::new(
                state
                    .path()
                    .join("helper-fifo")
                    .as_os_str()
                    .as_encoded_bytes(),
            )
            .unwrap();
            // SAFETY: the NUL-terminated path is in this test's private state.
            assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        }
        for tool in ["pbcopy", "xclip", "open", "xdg-open", "editor"] {
            let path = state.path().join(tool);
            let stand_in = if case == "editor wait" && tool == "editor" {
                editor
            } else if case == "clipboard wait" && matches!(tool, "pbcopy" | "xclip") {
                waiting
            } else {
                ordinary
            };
            fs::write(&path, stand_in).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "app::terminal_pty_tests::pty_child",
                "--nocapture",
            ])
            .env(CHILD_CASE, case)
            .env("VICAYA_DIR", state.path())
            .env("VICAYA_NO_UPDATE_CHECK", "1")
            .env("PATH", state.path())
            .env("EDITOR", state.path().join("editor"))
            .env("TERM", "xterm-256color")
            .current_dir(state.path())
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave.try_clone().unwrap());
        // SAFETY: the child uses only async-signal-safe calls before exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        Self {
            child,
            master: Some(master),
            slave: Some(slave),
            output: Vec::new(),
            state,
        }
    }

    fn read(&mut self, timeout: Duration) {
        let mut fd = libc::pollfd {
            fd: self.master.as_ref().map_or(-1, AsRawFd::as_raw_fd),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: the pollfd points at a live PTY master.
        if unsafe { libc::poll(&mut fd, 1, timeout.as_millis() as i32) } > 0 {
            let mut buffer = [0; 8192];
            while let Ok(n @ 1..) = self.master.as_mut().unwrap().read(&mut buffer) {
                self.output.extend_from_slice(&buffer[..n]);
            }
        }
    }

    fn contains(&self, bytes: &[u8]) -> bool {
        self.output
            .windows(bytes.len())
            .any(|window| window == bytes)
    }

    fn wait_for(&mut self, bytes: &[u8]) {
        let deadline = Instant::now() + BUDGET;
        while !self.contains(bytes) {
            self.read(Duration::from_millis(20));
            assert!(
                self.child.try_wait().unwrap().is_none() && Instant::now() < deadline,
                "PTY did not show {:?}; output: {:?}",
                String::from_utf8_lossy(bytes),
                String::from_utf8_lossy(&self.output[self.output.len().saturating_sub(500)..]),
            );
        }
    }

    fn wait_exit(&mut self) -> ExitStatus {
        let deadline = Instant::now() + BUDGET;
        loop {
            self.read(Duration::from_millis(20));
            if let Some(status) = self.child.try_wait().unwrap() {
                self.read(Duration::ZERO);
                return status;
            }
            assert!(Instant::now() < deadline, "PTY child did not exit");
        }
    }

    fn signal(&mut self, sig: libc::c_int) -> io::Result<()> {
        let pid = self.child.id().to_string();
        let identity = Command::new("/bin/ps")
            .args(["-ww", "-p", &pid, "-o", "lstart=", "-o", "command="])
            .output()?;
        let identity = String::from_utf8_lossy(&identity.stdout);
        if !identity.contains("app::terminal_pty_tests::pty_child")
            || identity.split_whitespace().count() < 6
            || self.child.try_wait()?.is_some()
        {
            return Err(io::Error::other(format!(
                "could not verify PTY child {pid}"
            )));
        }
        // SAFETY: exclusively owned child, checked above and unreaped until after kill.
        if unsafe { libc::kill(self.child.id() as libc::pid_t, sig) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn echo(&self) -> bool {
        // macOS revokes the slave when its session leader exits; the master
        // still exposes the terminal modes.
        // SAFETY: tcgetattr writes to valid storage on success.
        unsafe {
            let mut mode = std::mem::MaybeUninit::<libc::termios>::uninit();
            assert_eq!(
                libc::tcgetattr(self.master.as_ref().unwrap().as_raw_fd(), mode.as_mut_ptr()),
                0
            );
            mode.assume_init().c_lflag & libc::ECHO != 0
        }
    }

    fn assert_restored(&self) {
        assert!(self.echo(), "PTY echo is still off");
        assert!(self.contains(ALT_LEAVE), "alternate screen is still active");
        assert!(self.contains(CURSOR_SHOW), "cursor is still hidden");
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) && self.signal(libc::SIGKILL).is_ok() {
            let _ = self.child.wait();
        }
    }
}

#[test]
fn panic_restores_the_pty_before_printing() {
    let mut pty = Pty::spawn("panic");
    assert!(!pty.wait_exit().success());
    pty.assert_restored();
    let output = String::from_utf8_lossy(&pty.output);
    assert!(output.find("\x1b[?1049l").unwrap() < output.find("isolated PTY panic").unwrap());
    assert_eq!(output.matches("\x1b[?1049l").count(), 1);
}

#[test]
fn worker_panic_reports_after_the_last_frame_and_restore() {
    let mut pty = Pty::spawn("worker panic");
    pty.wait_exit();
    pty.assert_restored();
    let output = String::from_utf8_lossy(&pty.output);
    let frame = output.find("last UI frame").unwrap();
    let restored = output.find("\x1b[?1049l").unwrap();
    let diagnostic = output.find("background PTY panic").unwrap();
    assert!(frame < restored && restored < diagnostic, "{output:?}");
}

fn open_helper_fifo(pty: &mut Pty) -> File {
    pty.wait_for(b"helper PID ");
    let deadline = Instant::now() + BUDGET;
    loop {
        if let Ok(writer) = fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(pty.state.path().join("helper-fifo"))
        {
            return writer;
        }
        assert!(Instant::now() < deadline);
        pty.read(Duration::from_millis(20));
    }
}

#[test]
fn termination_interrupts_clipboard_wait_and_reaps_the_child() {
    let mut pty = Pty::spawn("clipboard wait");
    let _fifo = open_helper_fifo(&mut pty);
    pty.wait_for(b"\r\n");
    let output = String::from_utf8_lossy(&pty.output);
    let pid = output
        .split("helper PID ")
        .last()
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();
    pty.signal(libc::SIGTERM).unwrap();
    assert_eq!(pty.wait_exit().signal(), Some(libc::SIGTERM));
    pty.assert_restored();
    let status = Command::new("/bin/ps")
        .args(["-p", &pid, "-o", "pid="])
        .output()
        .unwrap();
    assert!(status.stdout.is_empty(), "clipboard helper still exists");
}

#[test]
fn ctrl_c_reaches_the_editor_and_vicaya_still_exits_normally() {
    let mut pty = Pty::spawn("editor wait");
    let mut fifo = open_helper_fifo(&mut pty);
    pty.wait_for(b"editor ready");
    assert!(pty.echo());
    pty.master.as_mut().unwrap().write_all(b"\x03").unwrap();
    pty.wait_for(b"editor handled SIGINT");
    fifo.write_all(b"saved after Ctrl-C\n").unwrap();
    assert!(pty.wait_exit().success());
    assert_eq!(
        fs::read_to_string(pty.state.path().join("fixture.txt")).unwrap(),
        "saved after Ctrl-C\n"
    );
}

#[test]
fn term_exits_vicaya_while_the_editor_can_still_save() {
    let mut pty = Pty::spawn("editor wait");
    let mut fifo = open_helper_fifo(&mut pty);
    pty.wait_for(b"editor ready");
    pty.signal(libc::SIGTERM).unwrap();
    assert_eq!(pty.wait_exit().signal(), Some(libc::SIGTERM));
    pty.assert_restored();
    fifo.write_all(b"saved after vicaya exited\n").unwrap();
    let deadline = Instant::now() + BUDGET;
    while fs::read_to_string(pty.state.path().join("fixture.txt"))
        .as_deref()
        .ok()
        != Some("saved after vicaya exited\n")
    {
        assert!(Instant::now() < deadline, "editor did not save");
        pty.read(Duration::from_millis(20));
    }
}

#[test]
fn signals_restore_the_pty() {
    for sig in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
        let mut pty = Pty::spawn("results");
        pty.wait_for(b"\x1b[?25l");
        assert!(!pty.echo(), "PTY never entered raw mode");
        pty.signal(sig).unwrap();
        assert_eq!(pty.wait_exit().signal(), Some(sig));
        pty.assert_restored();
    }
}

#[test]
fn closing_the_terminal_exits_the_tui() {
    let mut pty = Pty::spawn("results");
    pty.wait_for(b"\x1b[?25l");
    drop(pty.master.take());
    drop(pty.slave.take());
    assert_eq!(pty.wait_exit().signal(), Some(libc::SIGHUP));
}

#[test]
fn paste_is_a_single_search_edit_in_every_mode() {
    for case in [
        "results",
        "input",
        "preview",
        "help",
        "drishti",
        "kriya",
        "preview search",
        "ksetra",
        "confirm",
    ] {
        let mut pty = Pty::spawn(case);
        pty.wait_for(ALT_ENTER);
        pty.master
            .as_mut()
            .unwrap()
            .write_all(b"\x1b[200~yropq\r\njkm\x1b[201~")
            .unwrap();
        pty.wait_for(b"yropq jkm");
        assert!(
            pty.contains(b"\x1b[?2004h"),
            "{case}: bracketed paste is off"
        );
        pty.master.as_mut().unwrap().write_all(b"\x03").unwrap();
        assert!(pty.wait_exit().success(), "{case}: paste ran an action");
        assert!(
            !pty.state.path().join("actions").exists(),
            "{case}: opened or copied a file"
        );
    }
}
