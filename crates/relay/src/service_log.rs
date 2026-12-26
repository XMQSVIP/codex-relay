//! The portable launchers opt into file logging. Foreground commands and
//! systemd retain the normal stdout/stderr streams.
mod files;
mod settings;
use files::{Logs, Stream};
pub(crate) use settings::{Config, Settings};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};
use std::{
    fmt, io,
    sync::{Mutex, mpsc},
    thread,
    time::{Duration, Instant, SystemTime},
};

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "UPPERCASE")]
#[repr(u8)]
pub(crate) enum Level {
    Off,
    Error,
    Warn,
    Info,
    Debug,
}
static BASE: AtomicU8 = AtomicU8::new(Level::Info as u8);
static UNTIL: AtomicU64 = AtomicU64::new(0);
fn apply(level: Level, until: u64) {
    BASE.store(level as u8, Relaxed);
    UNTIL.store(until, Relaxed);
}
pub(crate) fn debug_enabled() -> bool {
    let until = UNTIL.load(Relaxed);
    until != 0 && crate::now_ms() < until
}
pub(crate) fn enabled(level: Level) -> bool {
    BASE.load(Relaxed) >= level as u8 || debug_enabled()
}

macro_rules! event {
    ($($arg:tt)*) => {
        if $crate::service_log::enabled($crate::service_log::Level::Warn) {
            $crate::service_log::warn(format_args!($($arg)*))
        }
    };
}
macro_rules! out {
    ($($arg:tt)*) => { $crate::service_log::output(format_args!($($arg)*)) };
}
pub(crate) use {event, out};

enum Message {
    Line(Stream, String),
    Clear(mpsc::Sender<io::Result<()>>),
    Configure(Config, mpsc::Sender<io::Result<()>>),
}
struct Writer {
    sender: mpsc::SyncSender<Message>,
    thread: thread::JoinHandle<()>,
}

static WRITER: Mutex<Option<Writer>> = Mutex::new(None);

pub fn start(port: u16, files: bool) -> io::Result<()> {
    let config = Settings::load("data/accounts/service-log.json".into())?.initialize();
    if !files {
        return Ok(());
    }
    let mut writer = WRITER.lock().unwrap();
    if writer.is_some() {
        return Err(io::Error::other("service logging already started"));
    }
    let logs = Logs::open(std::env::current_dir()?.join(".cache"), port, config)?;
    // Keep filesystem work off the async runtime, with bounded backpressure.
    let (sender, receiver) = mpsc::sync_channel(128);
    let thread = thread::Builder::new()
        .name("service-log".into())
        .spawn(move || run(logs, receiver, Duration::from_secs(3600)))?;
    *writer = Some(Writer { sender, thread });
    Ok(())
}

pub fn finish() {
    let writer = WRITER.lock().unwrap().take();
    if let Some(writer) = writer {
        drop(writer.sender);
        let _ = writer.thread.join();
    }
}

pub fn diagnostic(args: fmt::Arguments<'_>) {
    if enabled(Level::Error) {
        emit(Stream::Stderr, args, false);
    }
}
pub(crate) fn warn(args: fmt::Arguments<'_>) {
    emit(Stream::Stderr, args, false)
}
pub(crate) fn debug(args: fmt::Arguments<'_>) {
    if debug_enabled() {
        emit(Stream::Stderr, args, true)
    }
}
pub(crate) fn output(args: fmt::Arguments<'_>) {
    if enabled(Level::Info) {
        emit(Stream::Stdout, args, false);
    }
}
fn sender() -> Option<mpsc::SyncSender<Message>> {
    WRITER.lock().unwrap().as_ref().map(|w| w.sender.clone())
}
fn control(
    sender: mpsc::SyncSender<Message>,
    message: impl FnOnce(mpsc::Sender<io::Result<()>>) -> Message,
) -> io::Result<()> {
    let (tx, rx) = mpsc::channel();
    sender
        .send(message(tx))
        .map_err(|_| io::ErrorKind::BrokenPipe)?;
    rx.recv().map_err(|_| io::ErrorKind::BrokenPipe)?
}
pub(crate) fn clear() -> io::Result<()> {
    control(sender().ok_or(io::ErrorKind::Unsupported)?, Message::Clear)
}
fn configure_files(config: Config) -> io::Result<()> {
    if let Some(tx) = sender() {
        control(tx, |reply| Message::Configure(config, reply))?;
    }
    Ok(())
}
// A full queue consumes a DEBUG record without falling back to stderr.
fn enqueue(sender: &mpsc::SyncSender<Message>, line: Message, lossy: bool) -> bool {
    if lossy {
        !matches!(
            sender.try_send(line),
            Err(mpsc::TrySendError::Disconnected(_))
        )
    } else {
        sender.send(line).is_ok()
    }
}
fn emit(stream: Stream, args: fmt::Arguments<'_>, lossy: bool) {
    if let Some(sender) = sender()
        && enqueue(&sender, Message::Line(stream, format!("{args}\n")), lossy)
    {
        return;
    }
    match stream {
        Stream::Stdout => println!("{args}"),
        Stream::Stderr => eprintln!("{args}"),
    }
}

fn run(mut logs: Logs, receiver: mpsc::Receiver<Message>, interval: Duration) {
    let mut deadline = Instant::now() + interval;
    loop {
        // Check the deadline even with a constantly busy channel.
        if Instant::now() >= deadline {
            if let Err(error) = logs.clean(SystemTime::now()) {
                eprintln!("service_log_cleanup_failed: {error}");
            }
            deadline = Instant::now() + interval;
        }
        match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Message::Clear(reply)) => {
                let _ = reply.send(logs.clear());
            }
            Ok(Message::Configure(config, reply)) => {
                let _ = reply.send(logs.configure(config));
            }
            Ok(Message::Line(stream, line)) => {
                if let Err(error) = logs.append(stream, line) {
                    eprintln!("service_log_write_failed: {error}");
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

#[cfg(test)]
mod tests;
