//! The portable launchers opt into file logging. Foreground commands and
//! systemd retain the normal stdout/stderr streams.
mod files;

use files::{Logs, Stream};
use std::{
    fmt, io,
    sync::{Mutex, mpsc},
    thread,
    time::{Duration, Instant, SystemTime},
};

macro_rules! event {
    ($($arg:tt)*) => { $crate::service_log::diagnostic(format_args!($($arg)*)) };
}
macro_rules! out {
    ($($arg:tt)*) => { $crate::service_log::output(format_args!($($arg)*)) };
}
pub(crate) use {event, out};

struct Writer {
    sender: mpsc::SyncSender<(Stream, String)>,
    thread: thread::JoinHandle<()>,
}

static WRITER: Mutex<Option<Writer>> = Mutex::new(None);

pub fn start(port: u16) -> io::Result<()> {
    let mut writer = WRITER.lock().unwrap();
    if writer.is_some() {
        return Err(io::Error::other("service logging already started"));
    }
    let logs = Logs::open(std::env::current_dir()?.join(".cache"), port)?;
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
    emit(Stream::Stderr, args);
}

pub(crate) fn output(args: fmt::Arguments<'_>) {
    emit(Stream::Stdout, args);
}

fn emit(stream: Stream, args: fmt::Arguments<'_>) {
    let sender = WRITER.lock().unwrap().as_ref().map(|w| w.sender.clone());
    if let Some(sender) = sender {
        if sender.send((stream, format!("{args}\n"))).is_ok() {
            return;
        }
    }
    match stream {
        Stream::Stdout => println!("{args}"),
        Stream::Stderr => eprintln!("{args}"),
    }
}

fn run(logs: Logs, receiver: mpsc::Receiver<(Stream, String)>, interval: Duration) {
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
            Ok((stream, line)) => {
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
