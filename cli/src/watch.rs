//! Event-driven watching via macOS kqueue: zero-polling store change detection,
//! terminal input multiplexing, and instant SIGWINCH resize notifications.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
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
    kq: OwnedFd,
    _dir: File,
    file: Option<File>,
    waiters: Option<(PathBuf, File)>,
    store_path: PathBuf,
}

// A rename can occur between opening and registering a vnode. Compare the
// actual open descriptor with the current path, never two reads of the path.
fn same_inode(file: &File, path: &Path) -> bool {
    match (file.metadata(), path.metadata()) {
        (Ok(a), Ok(b)) => a.ino() == b.ino() && a.dev() == b.dev(),
        _ => false,
    }
}

fn watch_path(kq: &OwnedFd, path: &Path, flags: u32) -> io::Result<File> {
    let file = File::options().read(true).custom_flags(libc::O_EVTONLY).open(path)?;
    let event = libc::kevent {
        ident: file.as_raw_fd() as libc::uintptr_t,
        filter: libc::EVFILT_VNODE,
        flags: libc::EV_ADD | libc::EV_CLEAR,
        fflags: flags,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    register(kq.as_raw_fd(), &event)?;
    Ok(file)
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
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the kqueue descriptor is newly allocated and owned here.
        let kq = unsafe { OwnedFd::from_raw_fd(fd) };
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let dir = watch_path(
            &kq,
            dir,
            libc::NOTE_WRITE | libc::NOTE_EXTEND | libc::NOTE_RENAME | libc::NOTE_DELETE,
        )?;
        let mut watch = Self {
            kq,
            _dir: dir,
            file: None,
            waiters: None,
            store_path: store_path.to_owned(),
        };
        watch.arm_file()?;
        Ok(watch)
    }

    /// Watch appends on the current file and atomic replacements in its parent.
    fn arm_file(&mut self) -> io::Result<()> {
        if self
            .file
            .as_ref()
            .is_some_and(|file| same_inode(file, &self.store_path))
        {
            return Ok(());
        }
        let flags = libc::NOTE_WRITE | libc::NOTE_EXTEND | libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_ATTRIB;
        self.file = match watch_path(&self.kq, &self.store_path, flags) {
            Ok(file) => Some(file),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        Ok(())
    }

    /// Only the picker needs notifications about waiter presence.
    pub fn watch_waiters(&mut self, dir: &Path) -> io::Result<()> {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let file = watch_path(&self.kq, dir, libc::NOTE_WRITE | libc::NOTE_RENAME | libc::NOTE_DELETE)?;
        self.waiters = Some((dir.to_owned(), file));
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
        register(self.kq.as_raw_fd(), &ev)
    }

    pub fn add_signal(&self, signal: i32) -> io::Result<()> {
        let ev = libc::kevent {
            ident: signal as libc::uintptr_t,
            filter: libc::EVFILT_SIGNAL,
            flags: libc::EV_ADD | libc::EV_ENABLE,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        register(self.kq.as_raw_fd(), &ev)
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
                self.kq.as_raw_fd(),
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
                libc::EVFILT_SIGNAL if ev.ident == libc::SIGWINCH as libc::uintptr_t => out.resized = true,
                _ => {}
            }
        }
        if out.store {
            self.arm_file()?;
            if let Some((dir, file)) = &self.waiters {
                if !same_inode(file, dir) {
                    self.watch_waiters(&dir.clone())?;
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn watches_follow_replaced_store_and_waiter_directory() {
        let dir = std::env::temp_dir().join(format!("agent-clip-watch-rearm-{}", std::process::id()));
        let store = dir.join("clips.jsonl");
        let waiters = dir.join("waiters");
        let mut watch = StoreWatch::new(&dir, &store).unwrap();
        watch.watch_waiters(&waiters).unwrap();
        fs::write(&store, "{}").unwrap();
        assert!(watch.wait(Some(Duration::from_secs(2))).unwrap().store);
        fs::write(dir.join("replacement"), "[]").unwrap();
        fs::rename(dir.join("replacement"), &store).unwrap();
        fs::rename(&waiters, dir.join("old")).unwrap();
        fs::create_dir(&waiters).unwrap();
        assert!(watch.wait(Some(Duration::from_secs(2))).unwrap().store);
        assert!(same_inode(watch.file.as_ref().unwrap(), &store));
        assert!(same_inode(&watch.waiters.as_ref().unwrap().1, &waiters));
        fs::write(waiters.join("new.json"), "{}").unwrap();
        assert!(watch.wait(Some(Duration::from_secs(2))).unwrap().store);
        drop(watch);
        fs::remove_dir_all(dir).unwrap();
    }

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
