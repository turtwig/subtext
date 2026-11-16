//! One-line commands on a Unix socket.
//!
//! The daemon binds `$XDG_RUNTIME_DIR/subtext.sock`. A client writes
//! `toggle`, `show`, or `hide` and exits. A stale socket file is removed
//! when nothing is listening. Without `XDG_RUNTIME_DIR` the socket lives in
//! a `0700` directory under `/tmp`.

use std::collections::VecDeque;
use std::fs;
use std::future::poll_fn;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, mpsc};
use std::task::{Poll, Waker};
use std::thread;
use std::time::Duration;

use iced::Subscription;
use iced::futures::SinkExt;
use iced::futures::Stream;

/// How long the client waits for the daemon loop to take a command.
const ANSWER_WAIT: Duration = Duration::from_secs(3);

/// A pid file younger than this is still starting. Do not replace it.
const SETTLED: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Toggle,
    Show,
    Hide,
}

impl Command {
    pub fn parse(line: &str) -> Option<Self> {
        match line.trim() {
            "toggle" => Some(Self::Toggle),
            "show" => Some(Self::Show),
            "hide" => Some(Self::Hide),
            _ => None,
        }
    }
}

impl std::fmt::Display for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Toggle => "toggle",
            Self::Show => "show",
            Self::Hide => "hide",
        })
    }
}

#[derive(Debug)]
pub enum BindError {
    AlreadyRunning,
    Io(io::Error),
}

impl std::fmt::Display for BindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyRunning => f.write_str("subtext is already running"),
            Self::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for BindError {}

impl From<io::Error> for BindError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

struct Queued {
    command: Command,
    ack: mpsc::Sender<()>,
}

struct Inbox {
    queue: VecDeque<Queued>,
    waker: Option<Waker>,
    /// Ack for the command the UI has been given and has not answered.
    pending: Option<mpsc::Sender<()>>,
    ack_waker: Option<Waker>,
}

static INBOX: Mutex<Inbox> = Mutex::new(Inbox {
    queue: VecDeque::new(),
    waker: None,
    pending: None,
    ack_waker: None,
});

pub fn socket_path() -> PathBuf {
    runtime_dir().join("subtext.sock")
}

fn pid_path() -> PathBuf {
    runtime_dir().join("subtext.pid")
}

pub fn bind_default() -> Result<UnixListener, BindError> {
    bind_at(&socket_path())
}

/// Accept commands for the life of the process. The UI subscription only
/// drains the queue, so restarting that subscription does not drop the socket.
pub fn install(listener: UnixListener) {
    write_pid();
    thread::spawn(move || serve(listener));
}

pub fn send(command: Command) -> io::Result<()> {
    send_to(&socket_path(), command)
}

/// The resident process has been up long enough that a missing answer means
/// it is stuck, not still starting.
pub fn resident_is_settled() -> bool {
    let Ok(meta) = fs::metadata(pid_path()) else {
        return false;
    };
    meta.modified()
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age >= SETTLED)
}

/// Stop a resident subtext that is no longer answering. A reused pid whose
/// command is not `subtext` is left alone.
pub fn stop_resident() {
    let Ok(text) = fs::read_to_string(pid_path()) else {
        return;
    };
    let Ok(pid) = text.trim().parse::<i32>() else {
        return;
    };
    if pid <= 1 || pid as u32 == std::process::id() || !process_is_subtext(pid) {
        return;
    }
    signal(pid, 15);
    let proc = format!("/proc/{pid}");
    for _ in 0..50 {
        if !Path::new(&proc).exists() {
            let _ = fs::remove_file(socket_path());
            let _ = fs::remove_file(pid_path());
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    signal(pid, 9);
    thread::sleep(Duration::from_millis(50));
    let _ = fs::remove_file(socket_path());
    let _ = fs::remove_file(pid_path());
}

/// The UI loop has taken one command. The waiting client then reads `ok`.
pub fn ack() {
    let mut inbox = inbox();
    if let Some(ack) = inbox.pending.take() {
        let _ = ack.send(());
    }
    if let Some(waker) = inbox.ack_waker.take() {
        drop(inbox);
        waker.wake();
    }
}

pub fn subscription() -> Subscription<Command> {
    Subscription::run(listen)
}

fn listen() -> impl Stream<Item = Command> + Send + 'static {
    iced::stream::channel(1, async |mut sender| {
        loop {
            let queued = poll_fn(|cx| {
                let mut inbox = inbox();
                if let Some(queued) = inbox.queue.pop_front() {
                    return Poll::Ready(queued);
                }
                inbox.waker = Some(cx.waker().clone());
                if let Some(queued) = inbox.queue.pop_front() {
                    inbox.waker = None;
                    Poll::Ready(queued)
                } else {
                    Poll::Pending
                }
            })
            .await;
            {
                let mut inbox = inbox();
                inbox.pending = Some(queued.ack);
            }
            if sender.send(queued.command).await.is_err() {
                return;
            }
            poll_fn(|cx| {
                let mut inbox = inbox();
                if inbox.pending.is_none() {
                    return Poll::Ready(());
                }
                inbox.ack_waker = Some(cx.waker().clone());
                if inbox.pending.is_none() {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
            .await;
        }
    })
}

fn serve(listener: UnixListener) {
    for incoming in listener.incoming() {
        let Ok(stream) = incoming else {
            continue;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() {
            continue;
        }
        let Some(command) = Command::parse(&line) else {
            continue;
        };
        let (ack, wait) = mpsc::channel();
        enqueue(command, ack);
        if wait.recv_timeout(ANSWER_WAIT).is_err() {
            continue;
        }
        let mut stream = reader.into_inner();
        let _ = writeln!(stream, "ok");
        let _ = stream.flush();
    }
}

fn enqueue(command: Command, ack: mpsc::Sender<()>) {
    let mut inbox = inbox();
    inbox.queue.push_back(Queued { command, ack });
    if let Some(waker) = inbox.waker.take() {
        drop(inbox);
        waker.wake();
    }
}

fn inbox() -> std::sync::MutexGuard<'static, Inbox> {
    INBOX.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn write_pid() {
    let _ = fs::write(pid_path(), format!("{}\n", std::process::id()));
}

fn process_is_subtext(pid: i32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|comm| comm.trim() == "subtext")
}

fn signal(pid: i32, sig: i32) {
    unsafe {
        kill(pid, sig);
    }
}

unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

fn bind_at(path: &Path) -> Result<UnixListener, BindError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if path.exists() {
        match UnixStream::connect(path) {
            Ok(stream) => {
                drop(stream);
                return Err(BindError::AlreadyRunning);
            }
            Err(_) => {
                let _ = fs::remove_file(path);
            }
        }
    }
    let listener = UnixListener::bind(path)?;
    if let Ok(meta) = fs::metadata(path) {
        let mut permissions = meta.permissions();
        permissions.set_mode(0o600);
        let _ = fs::set_permissions(path, permissions);
    }
    Ok(listener)
}

fn send_to(path: &Path, command: Command) -> io::Result<()> {
    transact(path, command, ANSWER_WAIT)
}

fn transact(path: &Path, command: Command, wait: Duration) -> io::Result<()> {
    let mut stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(wait))?;
    stream.set_write_timeout(Some(Duration::from_millis(500)))?;
    writeln!(stream, "{command}")?;
    stream.flush()?;
    let mut line = String::new();
    let read = BufReader::new(stream).read_line(&mut line)?;
    if read == 0 || line.trim() != "ok" {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "drawer did not answer",
        ));
    }
    Ok(())
}

fn runtime_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        return PathBuf::from(dir);
    }
    let dir = std::env::temp_dir().join(format!("subtext-{}", uid()));
    if let Err(error) = prepare_private_dir(&dir) {
        eprintln!("subtext: runtime dir {}: {error}", dir.display());
    }
    dir
}

/// The fallback under `/tmp` is not created by the session, so it does not
/// inherit the privacy of `XDG_RUNTIME_DIR`. Keep it owner-only.
fn prepare_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "runtime directory is a symlink",
        ));
    }
    let mut permissions = meta.permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(dir, permissions)
}

fn uid() -> u32 {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| {
                let rest = line.strip_prefix("Uid:")?;
                rest.split_whitespace().next()?.parse().ok()
            })
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_three_commands() {
        assert_eq!(Command::parse("toggle\n"), Some(Command::Toggle));
        assert_eq!(Command::parse("  show"), Some(Command::Show));
        assert_eq!(Command::parse("hide"), Some(Command::Hide));
        assert_eq!(Command::parse("quit"), None);
    }

    #[test]
    fn command_round_trips_over_a_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("subtext.sock");
        let listener = bind_at(&path).unwrap();
        let server = thread::spawn(move || {
            let stream = listener.accept().unwrap().0;
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let command = Command::parse(&line).unwrap();
            let mut stream = reader.into_inner();
            writeln!(stream, "ok").unwrap();
            command
        });
        send_to(&path, Command::Show).unwrap();
        assert_eq!(server.join().unwrap(), Command::Show);
    }

    #[test]
    fn a_server_that_does_not_answer_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("subtext.sock");
        let listener = bind_at(&path).unwrap();
        let server = thread::spawn(move || {
            let stream = listener.accept().unwrap().0;
            let mut line = String::new();
            let _ = BufReader::new(stream).read_line(&mut line);
            thread::sleep(Duration::from_millis(200));
        });
        let error = transact(&path, Command::Toggle, Duration::from_millis(40)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        server.join().unwrap();
    }

    #[test]
    fn the_fallback_runtime_dir_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("subtext-user");
        fs::create_dir(&path).unwrap();
        let mut loose = fs::metadata(&path).unwrap().permissions();
        loose.set_mode(0o755);
        fs::set_permissions(&path, loose).unwrap();
        prepare_private_dir(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn second_bind_fails_while_the_socket_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("subtext.sock");
        let _listener = bind_at(&path).unwrap();
        assert!(matches!(bind_at(&path), Err(BindError::AlreadyRunning)));
    }
}
