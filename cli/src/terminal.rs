//! Raw mode is only entered by the foreground picker, confirmation prompt or
//! command runner. Signal handlers only set a flag; restore the terminal in
//! normal control flow, before acting on the signal or exiting the process.
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicI32, Ordering};

pub const STOP_SIGNALS: [i32; 3] = [libc::SIGTERM, libc::SIGHUP, libc::SIGINT];
static STOP: AtomicI32 = AtomicI32::new(0);

extern "C" fn stop(signal: i32) {
    STOP.store(signal, Ordering::Relaxed);
}

pub fn stop_signal() -> Option<i32> {
    let signal = STOP.load(Ordering::Relaxed);
    (signal != 0).then_some(signal)
}

pub struct RawMode {
    // Keep the terminal open even if the caller's file is dropped first.
    tty: File,
    saved: libc::termios,
    previous: Vec<(i32, libc::sigaction)>,
}

fn set_mode(tty: &File, mode: &libc::termios) -> io::Result<()> {
    loop {
        if unsafe { libc::tcsetattr(tty.as_raw_fd(), libc::TCSANOW, mode) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

impl RawMode {
    pub fn original_settings(&self) -> libc::termios {
        self.saved
    }

    pub fn enter(tty: &File) -> io::Result<Self> {
        let mut saved = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(tty.as_raw_fd(), &mut saved) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut guard = Self {
            tty: tty.try_clone()?,
            saved,
            previous: Vec::with_capacity(STOP_SIGNALS.len()),
        };
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = stop as libc::sighandler_t;
        // No SA_RESTART: a sleeping input loop should wake on shutdown.
        for signal in STOP_SIGNALS {
            let mut old = unsafe { std::mem::zeroed() };
            if unsafe { libc::sigaction(signal, &action, &mut old) } != 0 {
                return Err(io::Error::last_os_error());
            }
            guard.previous.push((signal, old));
        }
        let mut raw = saved;
        unsafe { libc::cfmakeraw(&mut raw) };
        set_mode(tty, &raw)?;
        Ok(guard)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = set_mode(&self.tty, &self.saved);
        for (signal, previous) in &self.previous {
            unsafe { libc::sigaction(*signal, previous, std::ptr::null_mut()) };
        }
    }
}
