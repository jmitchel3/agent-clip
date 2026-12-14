//! Event-driven watching via macOS kqueue: zero-polling store change detection,
//! terminal input multiplexing, and instant SIGWINCH resize notifications.

use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Darwin can reject /dev/tty with both EVFILT_READ and POLLNVAL. select(2)
/// still handles it, including the timeout needed to refresh a quiet picker.
pub fn readable<const N: usize>(fds: [RawFd; N], timeout: Duration) -> io::Result<[bool; N]> {
    let mut set: libc::fd_set = unsafe { std::mem::zeroed() };
    let mut nfds = 0;
    for fd in fds {
        if fd < 0 || fd as usize >= libc::FD_SETSIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid terminal descriptor",
            ));
        }
        unsafe { libc::FD_SET(fd, &mut set) };
        nfds = nfds.max(fd + 1);
    }
    let mut tv = libc::timeval {
        tv_sec: timeout.as_secs() as libc::time_t,
        tv_usec: timeout.subsec_micros() as libc::suseconds_t,
    };
    let rc = unsafe { libc::select(nfds, &mut set, std::ptr::null_mut(), std::ptr::null_mut(), &mut tv) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fds.map(|fd| unsafe { libc::FD_ISSET(fd, &set) }))
}

#[derive(Default, Debug, Clone, Copy)]
pub struct WatchEvent {
    pub store: bool,
    pub tty: bool,
    pub resized: bool,
}

pub struct StoreWatch {
    kq: RawFd,
    dir_fd: RawFd,
    file_fd: Option<RawFd>,
    waiters_fd: Option<RawFd>,
    file_ino: Option<u64>,
    store_path: PathBuf,
}

fn open_evtonly(path: &Path) -> io::Result<RawFd> {
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_EVTONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(fd)
    }
}

fn register(kq: RawFd, ev: &libc::kevent) -> io::Result<()> {
    let rc = unsafe {
        libc::kevent(
            kq,
            ev as *const libc::kevent,
            1,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        )
    };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

impl StoreWatch {
    pub fn new(dir: &Path, store_path: &Path) -> io::Result<Self> {
        let _ = fs::create_dir_all(dir);
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return Err(io::Error::last_os_error());
        }
        unsafe { libc::fcntl(kq, libc::F_SETFD, libc::FD_CLOEXEC) };

        let dir_fd = match open_evtonly(dir) {
            Ok(fd) => fd,
            Err(e) => {
                unsafe { libc::close(kq) };
                return Err(e);
            }
        };

        let dir_ev = libc::kevent {
            ident: dir_fd as libc::uintptr_t,
            filter: libc::EVFILT_VNODE,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: libc::NOTE_WRITE | libc::NOTE_EXTEND | libc::NOTE_RENAME | libc::NOTE_DELETE,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        if let Err(e) = register(kq, &dir_ev) {
            unsafe {
                libc::close(dir_fd);
                libc::close(kq);
            }
            return Err(e);
        }

        let mut w = Self {
            kq,
            dir_fd,
            file_fd: None,
            waiters_fd: None,
            file_ino: None,
            store_path: store_path.to_path_buf(),
        };
        w.arm_file();
        Ok(w)
    }

    /// Re-arm the store file vnode watch only when its inode changed (or appeared/disappeared).
    pub fn arm_file(&mut self) {
        let current_ino = fs::metadata(&self.store_path).ok().map(|m| m.ino());
        if current_ino == self.file_ino && self.file_fd.is_some() == current_ino.is_some() {
            return;
        }
        if let Some(old) = self.file_fd.take() {
            unsafe { libc::close(old) };
        }
        self.file_ino = None;
        if let Ok(fd) = open_evtonly(&self.store_path) {
            let ev = libc::kevent {
                ident: fd as libc::uintptr_t,
                filter: libc::EVFILT_VNODE,
                flags: libc::EV_ADD | libc::EV_CLEAR,
                fflags: libc::NOTE_WRITE
                    | libc::NOTE_EXTEND
                    | libc::NOTE_DELETE
                    | libc::NOTE_RENAME
                    | libc::NOTE_ATTRIB,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            if register(self.kq, &ev).is_ok() {
                self.file_fd = Some(fd);
                self.file_ino = fs::metadata(&self.store_path).ok().map(|m| m.ino());
            } else {
                unsafe { libc::close(fd) };
            }
        }
    }

    /// Only the picker needs notifications about waiter presence.
    pub fn watch_waiters(&mut self, dir: &Path) -> io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let fd = open_evtonly(dir)?;
        let ev = libc::kevent {
            ident: fd as libc::uintptr_t,
            filter: libc::EVFILT_VNODE,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: libc::NOTE_WRITE | libc::NOTE_RENAME | libc::NOTE_DELETE,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        if let Err(e) = register(self.kq, &ev) {
            unsafe { libc::close(fd) };
            return Err(e);
        }
        if let Some(old) = self.waiters_fd.replace(fd) {
            unsafe { libc::close(old) };
        }
        Ok(())
    }

    pub fn add_read_fd(&self, fd: RawFd) -> io::Result<()> {
        let ev = libc::kevent {
            ident: fd as libc::uintptr_t,
            filter: libc::EVFILT_READ,
            flags: libc::EV_ADD | libc::EV_ENABLE,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        register(self.kq, &ev)
    }

    pub fn add_sigwinch(&self) -> io::Result<()> {
        // Ensure SIGWINCH does not interrupt syscalls while kqueue delivers it cleanly.
        unsafe { libc::signal(libc::SIGWINCH, libc::SIG_IGN) };
        let ev = libc::kevent {
            ident: libc::SIGWINCH as libc::uintptr_t,
            filter: libc::EVFILT_SIGNAL,
            flags: libc::EV_ADD | libc::EV_ENABLE,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        register(self.kq, &ev)
    }

    pub fn wait(&mut self, timeout: Option<Duration>) -> io::Result<WatchEvent> {
        let mut events: [libc::kevent; 16] = unsafe { std::mem::zeroed() };
        let ts = timeout.map(|d| libc::timespec {
            tv_sec: d.as_secs() as libc::time_t,
            tv_nsec: d.subsec_nanos() as libc::c_long,
        });
        let ts_ptr = ts.as_ref().map_or(std::ptr::null(), |t| t as *const libc::timespec);
        let n = unsafe {
            libc::kevent(
                self.kq,
                std::ptr::null(),
                0,
                events.as_mut_ptr(),
                events.len() as libc::c_int,
                ts_ptr,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(WatchEvent::default());
            }
            return Err(err);
        }
        let mut out = WatchEvent::default();
        for ev in &events[..n as usize] {
            match ev.filter {
                libc::EVFILT_VNODE => out.store = true,
                libc::EVFILT_READ => out.tty = true,
                libc::EVFILT_SIGNAL => out.resized = true,
                _ => {}
            }
        }
        if out.store {
            self.arm_file();
        }
        Ok(out)
    }
}

impl Drop for StoreWatch {
    fn drop(&mut self) {
        if let Some(fd) = self.file_fd.take() {
            unsafe { libc::close(fd) };
        }
        if let Some(fd) = self.waiters_fd.take() {
            unsafe { libc::close(fd) };
        }
        unsafe {
            libc::close(self.dir_fd);
            libc::close(self.kq);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn kqueue_wakes_immediately_on_atomic_rename() {
        let dir = std::env::temp_dir().join(format!("agent-clip-watch-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store = dir.join("clips.jsonl");
        fs::write(&store, "{\"id\":1}\n").unwrap();

        let mut w = StoreWatch::new(&dir, &store).unwrap();
        let store_clone = store.clone();
        let tmp = dir.join("clips.tmp");
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(25));
            fs::write(&tmp, "{\"id\":1,\"status\":\"succeeded\"}\n").unwrap();
            fs::rename(&tmp, &store_clone).unwrap();
        });

        let ev = w.wait(Some(Duration::from_secs(2))).unwrap();
        handle.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert!(ev.store, "expected kqueue vnode wakeup on atomic rename");
    }
}
