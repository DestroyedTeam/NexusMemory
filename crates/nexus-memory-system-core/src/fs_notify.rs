//! Zero-Dependency OS Kernel Event Multiplexer & File-Push Watcher (`kqueue` on macOS, `inotify` on Linux).
//!
//! Multiplexes BOTH `nexusd`'s IPC listener socket AND up to `MAX_KERNEL_WATCH_FDS` filesystem
//! watches natively in the kernel:
//! - **macOS**: Single native `kqueue(2)` with `EVFILT_READ` on `listener_fd` + `EVFILT_VNODE` on
//!   watched paths — zero `poll(kq_fd)` quirks, **< 1 ms** instant push wakeup, 0% idle CPU!
//! - **Linux**: Native `inotify_init1(2)` + `libc::poll([listener_fd, inotify_fd])`.

use std::collections::HashSet;
use std::path::PathBuf;

pub const MAX_KERNEL_WATCH_FDS: usize = 128;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WaitWakeup {
    pub ipc_ready: bool,
    pub fs_ready: bool,
    pub timed_out: bool,
}

#[cfg(target_os = "macos")]
mod imp {
    use super::{WaitWakeup, MAX_KERNEL_WATCH_FDS};
    use std::collections::{HashMap, HashSet};
    use std::ffi::CString;
    use std::os::fd::RawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    pub struct KernelFsWatcher {
        kq_fd: RawFd,
        listener_registered: Option<RawFd>,
        watched: HashMap<PathBuf, RawFd>,
    }

    impl KernelFsWatcher {
        pub fn new() -> Option<Self> {
            // SAFETY: `kqueue()` takes no arguments and returns a new fd or -1.
            let kq_fd = unsafe { libc::kqueue() };
            if kq_fd < 0 {
                return None;
            }
            unsafe {
                libc::fcntl(kq_fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            Some(Self {
                kq_fd,
                listener_registered: None,
                watched: HashMap::new(),
            })
        }

        pub fn watched_count(&self) -> usize {
            self.watched.len()
        }

        fn ensure_listener_registered(&mut self, listener_fd: RawFd) {
            if self.listener_registered == Some(listener_fd) {
                return;
            }
            let ev = libc::kevent {
                ident: listener_fd as libc::uintptr_t,
                filter: libc::EVFILT_READ,
                flags: libc::EV_ADD | libc::EV_ENABLE,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            unsafe {
                libc::kevent(
                    self.kq_fd,
                    &ev as *const libc::kevent,
                    1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                );
            }
            self.listener_registered = Some(listener_fd);
        }

        /// Synchronize watched paths cleanly within `MAX_KERNEL_WATCH_FDS` (closing removed fds).
        pub fn sync_paths(&mut self, desired: &[PathBuf]) {
            let mut keep: HashSet<PathBuf> = HashSet::new();
            for p in desired {
                if keep.len() >= MAX_KERNEL_WATCH_FDS {
                    break;
                }
                if p.exists() {
                    keep.insert(p.clone());
                }
            }

            let to_remove: Vec<PathBuf> = self
                .watched
                .keys()
                .filter(|p| !keep.contains(*p))
                .cloned()
                .collect();
            for p in to_remove {
                if let Some(fd) = self.watched.remove(&p) {
                    unsafe {
                        libc::close(fd);
                    }
                }
            }

            for p in keep {
                if self.watched.contains_key(&p) || self.watched.len() >= MAX_KERNEL_WATCH_FDS {
                    continue;
                }
                let Ok(cpath) = CString::new(p.as_os_str().as_bytes()) else {
                    continue;
                };
                // SAFETY: `cpath` is NUL-terminated; O_EVTONLY opens an event-only vnode fd.
                let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_EVTONLY | libc::O_CLOEXEC) };
                if fd < 0 {
                    continue;
                }
                let ev = libc::kevent {
                    ident: fd as libc::uintptr_t,
                    filter: libc::EVFILT_VNODE,
                    flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_CLEAR,
                    fflags: libc::NOTE_WRITE
                        | libc::NOTE_EXTEND
                        | libc::NOTE_ATTRIB
                        | libc::NOTE_DELETE
                        | libc::NOTE_RENAME,
                    data: 0,
                    udata: std::ptr::null_mut(),
                };
                let rc = unsafe {
                    libc::kevent(
                        self.kq_fd,
                        &ev as *const libc::kevent,
                        1,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null(),
                    )
                };
                if rc < 0 {
                    unsafe {
                        libc::close(fd);
                    }
                } else {
                    self.watched.insert(p, fd);
                }
            }
        }

        /// Wait natively in XNU `kevent(2)` for EITHER an incoming IPC socket connection OR a
        /// kernel filesystem change (`EVFILT_VNODE`), bounded by `timeout_ms`.
        pub fn wait_for_ipc_or_fs(&mut self, listener_fd: RawFd, timeout_ms: i32) -> WaitWakeup {
            self.ensure_listener_registered(listener_fd);
            let mut events: [libc::kevent; 32] = unsafe { std::mem::zeroed() };
            let ts = libc::timespec {
                tv_sec: (timeout_ms.max(0) / 1000) as libc::time_t,
                tv_nsec: ((timeout_ms.max(0) % 1000) as libc::c_long) * 1_000_000,
            };
            let n = unsafe {
                libc::kevent(
                    self.kq_fd,
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    events.len() as libc::c_int,
                    &ts as *const libc::timespec,
                )
            };
            if n == 0 {
                return WaitWakeup {
                    ipc_ready: false,
                    fs_ready: false,
                    timed_out: true,
                };
            }
            if n < 0 {
                return WaitWakeup::default();
            }
            let mut wakeup = WaitWakeup::default();
            for ev in &events[..(n as usize)] {
                if ev.filter == libc::EVFILT_READ && ev.ident == listener_fd as libc::uintptr_t {
                    wakeup.ipc_ready = true;
                } else if ev.filter == libc::EVFILT_VNODE {
                    wakeup.fs_ready = true;
                    if (ev.fflags & (libc::NOTE_DELETE | libc::NOTE_RENAME)) != 0 {
                        let dead_fd = ev.ident as RawFd;
                        if let Some(dead_path) = self
                            .watched
                            .iter()
                            .find(|(_, &fd)| fd == dead_fd)
                            .map(|(p, _)| p.clone())
                        {
                            self.watched.remove(&dead_path);
                            unsafe {
                                libc::close(dead_fd);
                            }
                        }
                    }
                }
            }
            wakeup
        }

        /// Drain any self-generated pending `EVFILT_VNODE` events (leaving `EVFILT_READ` intact).
        pub fn drain_fs_events(&mut self) -> usize {
            let mut events: [libc::kevent; 32] = unsafe { std::mem::zeroed() };
            let zero_ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            let mut total = 0usize;
            for _ in 0..4 {
                let n = unsafe {
                    libc::kevent(
                        self.kq_fd,
                        std::ptr::null(),
                        0,
                        events.as_mut_ptr(),
                        events.len() as libc::c_int,
                        &zero_ts as *const libc::timespec,
                    )
                };
                if n <= 0 {
                    break;
                }
                let mut saw_vnode = false;
                for ev in &events[..(n as usize)] {
                    if ev.filter == libc::EVFILT_VNODE {
                        saw_vnode = true;
                        total += 1;
                    }
                }
                if !saw_vnode || (n as usize) < events.len() {
                    break;
                }
            }
            total
        }
    }

    impl Drop for KernelFsWatcher {
        fn drop(&mut self) {
            for (_, fd) in self.watched.drain() {
                unsafe {
                    libc::close(fd);
                }
            }
            if self.kq_fd >= 0 {
                unsafe {
                    libc::close(self.kq_fd);
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::{WaitWakeup, MAX_KERNEL_WATCH_FDS};
    use std::collections::{HashMap, HashSet};
    use std::ffi::CString;
    use std::os::fd::RawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    pub struct KernelFsWatcher {
        in_fd: RawFd,
        watched: HashMap<PathBuf, libc::c_int>,
    }

    impl KernelFsWatcher {
        pub fn new() -> Option<Self> {
            let in_fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            if in_fd < 0 {
                return None;
            }
            Some(Self {
                in_fd,
                watched: HashMap::new(),
            })
        }

        pub fn watched_count(&self) -> usize {
            self.watched.len()
        }

        pub fn sync_paths(&mut self, desired: &[PathBuf]) {
            let mut keep: HashSet<PathBuf> = HashSet::new();
            for p in desired {
                if keep.len() >= MAX_KERNEL_WATCH_FDS {
                    break;
                }
                if p.exists() {
                    keep.insert(p.clone());
                }
            }
            let to_remove: Vec<PathBuf> = self
                .watched
                .keys()
                .filter(|p| !keep.contains(*p))
                .cloned()
                .collect();
            for p in to_remove {
                if let Some(wd) = self.watched.remove(&p) {
                    unsafe {
                        libc::inotify_rm_watch(self.in_fd, wd);
                    }
                }
            }
            let mask = libc::IN_MODIFY
                | libc::IN_CLOSE_WRITE
                | libc::IN_MOVED_TO
                | libc::IN_CREATE
                | libc::IN_DELETE
                | libc::IN_ATTRIB;
            for p in keep {
                if self.watched.contains_key(&p) || self.watched.len() >= MAX_KERNEL_WATCH_FDS {
                    continue;
                }
                let Ok(cpath) = CString::new(p.as_os_str().as_bytes()) else {
                    continue;
                };
                let wd = unsafe { libc::inotify_add_watch(self.in_fd, cpath.as_ptr(), mask) };
                if wd >= 0 {
                    self.watched.insert(p, wd);
                }
            }
        }

        pub fn wait_for_ipc_or_fs(&mut self, listener_fd: RawFd, timeout_ms: i32) -> WaitWakeup {
            let mut pfds = [
                libc::pollfd {
                    fd: listener_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.in_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, timeout_ms) };
            if rc == 0 {
                return WaitWakeup {
                    ipc_ready: false,
                    fs_ready: false,
                    timed_out: true,
                };
            }
            if rc < 0 {
                return WaitWakeup::default();
            }
            let fs_ready = (pfds[1].revents & libc::POLLIN) != 0;
            if fs_ready {
                let _ = self.drain_fs_events();
            }
            WaitWakeup {
                ipc_ready: (pfds[0].revents & libc::POLLIN) != 0,
                fs_ready,
                timed_out: false,
            }
        }

        pub fn drain_fs_events(&mut self) -> usize {
            let mut buf = [0u8; 4096];
            let mut total = 0usize;
            loop {
                let n = unsafe {
                    libc::read(self.in_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
                };
                if n <= 0 {
                    break;
                }
                total += 1;
            }
            total
        }
    }

    impl Drop for KernelFsWatcher {
        fn drop(&mut self) {
            if self.in_fd >= 0 {
                unsafe {
                    libc::close(self.in_fd);
                }
            }
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod imp {
    #[cfg(unix)]
    use super::WaitWakeup;
    use std::path::PathBuf;

    pub struct KernelFsWatcher;

    impl KernelFsWatcher {
        pub fn new() -> Option<Self> {
            None
        }
        pub fn watched_count(&self) -> usize {
            0
        }
        pub fn sync_paths(&mut self, _desired: &[PathBuf]) {}
        pub fn drain_fs_events(&mut self) -> usize {
            0
        }
        #[cfg(unix)]
        pub fn wait_for_ipc_or_fs(
            &mut self,
            listener_fd: std::os::fd::RawFd,
            timeout_ms: i32,
        ) -> WaitWakeup {
            let mut pfd = libc::pollfd {
                fd: listener_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd as *mut libc::pollfd, 1, timeout_ms) };
            WaitWakeup {
                ipc_ready: rc > 0 && (pfd.revents & libc::POLLIN) != 0,
                fs_ready: false,
                timed_out: rc == 0,
            }
        }
    }
}

pub use imp::KernelFsWatcher;

/// Helper to deduplicate existing paths while keeping deterministic order within the fd cap.
pub fn dedup_existing_watch_paths(candidates: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for p in candidates {
        if out.len() >= MAX_KERNEL_WATCH_FDS {
            break;
        }
        if p.exists() && seen.insert(p.clone()) {
            out.push(p);
        }
    }
    out
}
