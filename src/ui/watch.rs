//! One thread waits on the manual refresh event and overlapped, recursive NT directory watches.
use super::*;
use crate::stats::Agent;
use std::{
    collections::HashSet,
    path::PathBuf,
    time::{Duration, Instant},
};
use windows_sys::Win32::{Storage::FileSystem::*, System::IO::*};

struct Watch {
    agent: Agent,
    root: PathBuf,
    file: HANDLE,
    // Both addresses stay stable across vector reallocations until completion.
    io: Box<OVERLAPPED>,
    buf: Box<[u32; 4096]>,
    pending: bool,
}

impl Watch {
    unsafe fn open(agent: Agent, root: PathBuf) -> Option<Self> {
        let file = CreateFileW(
            wide(&root.to_string_lossy()).as_ptr(),
            FILE_LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            null_mut(),
        );
        if file == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut io = Box::<OVERLAPPED>::default();
        io.hEvent = CreateEventW(null(), 1, 0, null());
        let mut w = Self {
            agent,
            root,
            file,
            io,
            buf: Box::new([0; 4096]),
            pending: false,
        };
        if !w.io.hEvent.is_null() && w.arm() {
            Some(w)
        } else {
            None
        }
    }
    unsafe fn arm(&mut self) -> bool {
        ResetEvent(self.io.hEvent);
        self.pending = ReadDirectoryChangesW(
            self.file,
            self.buf.as_mut_ptr().cast(),
            size_of::<[u32; 4096]>() as u32,
            1,
            FILE_NOTIFY_CHANGE_FILE_NAME
                | FILE_NOTIFY_CHANGE_SIZE
                | FILE_NOTIFY_CHANGE_LAST_WRITE
                | FILE_NOTIFY_CHANGE_DIR_NAME,
            null_mut(),
            &mut *self.io,
            None,
        ) != 0;
        self.pending
    }
    unsafe fn drain(&mut self, dirs: &mut HashSet<(Agent, PathBuf)>) -> bool {
        let mut n = 0;
        let ok = GetOverlappedResult(self.file, &*self.io, &mut n, 1) != 0;
        self.pending = false;
        if !ok || n == 0 {
            return false;
        }
        let mut i = 0;
        while i + 12 <= n as usize {
            // FILE_NOTIFY_INFORMATION: byte offset, action, UTF-16 byte count, name.
            let p = &self.buf[i / 4..];
            let next = p[0] as usize;
            let len = p[2] as usize;
            if i + 12 + len > n as usize || len % 2 != 0 {
                return false;
            }
            let name = String::from_utf16_lossy(std::slice::from_raw_parts(
                p[3..].as_ptr().cast(),
                len / 2,
            ));
            if name.ends_with(".jsonl")
                || name.ends_with(".zst")
                || name.ends_with(".zstd")
                || name.ends_with(".db")
                || name.ends_with(".db-wal")
            {
                let mut parent = self.root.join(name);
                parent.pop();
                dirs.insert((self.agent, parent));
            }
            if next == 0 {
                break;
            }
            i += next;
        }
        self.arm()
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        unsafe {
            if self.pending {
                CancelIoEx(self.file, &*self.io);
                let mut n = 0;
                GetOverlappedResult(self.file, &*self.io, &mut n, 1);
            }
            CloseHandle(self.file);
            CloseHandle(self.io.hEvent);
        }
    }
}

pub(super) fn run(window: usize, signal: usize, tx: mpsc::Sender<Option<Snapshot>>) {
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        let kick = signal as HANDLE;
        let mut watchers: Vec<Watch> = vec![];
        let mut index = scan::Index::default();
        let mut full = true;
        let mut last = Instant::now();
        let mut dirs = HashSet::new();
        loop {
            if full {
                for (agent, path) in scan::roots() {
                    if watchers.len() < 63
                        && !watchers.iter().any(|w| w.root == path)
                        && path.is_dir()
                    {
                        if let Some(w) = Watch::open(agent, path) {
                            watchers.push(w)
                        }
                    }
                }
                last = Instant::now();
            }
            if full || !dirs.is_empty() {
                let changes: Vec<_> = dirs.drain().collect();
                let next = index.refresh((!full).then_some(&changes)).ok();
                if tx.send(next).is_err() || PostMessageW(window as HWND, UPDATE, 0, 0) == 0 {
                    break;
                }
            }
            let handles: Vec<_> = std::iter::once(kick)
                .chain(watchers.iter().map(|w| w.io.hEvent))
                .collect();
            let ms = Duration::from_secs(60)
                .saturating_sub(last.elapsed())
                .as_millis() as u32;
            let wait = WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, ms);
            full = matches!(wait, WAIT_TIMEOUT | WAIT_OBJECT_0 | WAIT_FAILED) || ms == 0;
            if wait == WAIT_FAILED {
                watchers.clear();
                WaitForSingleObject(kick, 10000);
            }
            if !full && WaitForSingleObject(kick, 1600) == WAIT_OBJECT_0 {
                full = true;
            }
            watchers.retain_mut(|w| {
                if WaitForSingleObject(w.io.hEvent, 0) != WAIT_OBJECT_0 {
                    return true;
                }
                if w.drain(&mut dirs) {
                    true
                } else {
                    full = true;
                    false
                }
            });
        }
    }
}
