//! Programs from Microsoft Store packages, such as the `python.exe` and `pwsh.exe` that the Store
//! puts on PATH. Windows starts their children outside the job of their parent, and the program
//! itself too when it is not the first of a command (`cmd /c python`). A time limit or the end of
//! fastsh would leave those running. [`Strays`] finds them by their parent and puts them into the
//! job. Asking Windows to keep them there (`PROC_THREAD_ATTRIBUTE_DESKTOP_APP_POLICY`) is no
//! option: they would then write to the package's private copy of `%APPDATA%`.
//!
//! A child with a window of its own is left alone, as `wt` and the installers that `winget` starts
//! are meant to go on.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{APPMODEL_ERROR_NO_PACKAGE, FILETIME};
use windows_sys::Win32::Storage::Packaging::Appx::GetPackageFullName;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, IsProcessInJob};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
};

use crate::runner_win::{create_kill_on_close_job, job_process_ids, OwnedHandle};

/// Pauses between two looks: the first one and the longest one. A look lists all processes, which
/// takes about 3 ms, so a short command without a Store program gets none.
const PAUSES: (Duration, Duration) = (Duration::from_millis(200), Duration::from_secs(10));
const PAUSES_WITH_STORE_APP: (Duration, Duration) =
    (Duration::from_millis(30), Duration::from_millis(500));
const IMAGE_SUBSYSTEM_WINDOWS_CUI: u16 = 3;

/// While the handle is open, Windows does not give the process ID to another process.
struct Member {
    process: OwnedHandle,
    created: u64,
    /// A Store program that is not the first of a command already has a job, and only an empty one
    /// goes inside that. Closing this handle ends the program.
    _own_job: Option<OwnedHandle>,
}

/// Finds the processes that belong to a job and are not in it.
pub(crate) struct Strays {
    /// The first process of the command, and every stray found so far.
    family: HashMap<u32, Member>,
    has_store_app: bool,
    pause: Duration,
    next: Instant,
}

impl Strays {
    /// `pid` is the first process of the command.
    pub(crate) fn new(pid: u32) -> Self {
        let first = open(pid, 0);
        let has_store_app = first.as_ref().is_some_and(|m| is_packaged(&m.process));
        let pause = if has_store_app { PAUSES_WITH_STORE_APP.0 } else { PAUSES.0 };
        Self {
            family: first.map(|m| (pid, m)).into_iter().collect(),
            has_store_app,
            pause,
            next: Instant::now() + pause,
        }
    }

    /// Whether the end of this process is worth a look.
    pub(crate) fn had_store_app(&self, pid: u32) -> bool {
        self.has_store_app && self.family.contains_key(&pid)
    }

    /// When to call [`Self::bring_back`] next.
    pub(crate) fn next(&self) -> Instant {
        self.next
    }

    /// Puts the processes that Windows started outside `job` into it. Those that cannot go there
    /// end with `self`.
    pub(crate) fn bring_back(&mut self, job: &OwnedHandle) {
        // The children of a process that ended before the snapshot are all in the snapshot.
        let ended: Vec<u32> = self
            .family
            .iter()
            .filter(|(_, m)| unsafe { WaitForSingleObject(m.process.raw(), 0) } == 0)
            .map(|(pid, _)| *pid)
            .collect();
        let members: HashMap<u32, Member> = job_process_ids(job)
            .into_iter()
            .filter_map(|pid| Some((pid, open(pid, 0)?)))
            .collect();
        let processes = snapshot();
        let mut known = 0;
        while known != self.family.len() + 1 {
            known = self.family.len() + 1;
            for (pid, parent) in &processes {
                if self.family.contains_key(pid) || members.contains_key(pid) {
                    continue;
                }
                let Some(parent) = self.family.get(parent).or_else(|| members.get(parent)) else {
                    continue;
                };
                if let Some(stray) = take_stray(*pid, parent.created, job) {
                    self.family.insert(*pid, stray);
                    self.has_store_app = true;
                }
            }
        }
        for pid in ended {
            self.family.remove(&pid);
        }
        let longest = if self.has_store_app { PAUSES_WITH_STORE_APP.1 } else { PAUSES.1 };
        self.pause = (self.pause * 2).min(longest);
        self.next = Instant::now() + self.pause;
    }
}

fn take_stray(pid: u32, parent_created: u64, job: &OwnedHandle) -> Option<Member> {
    let mut member = open(pid, PROCESS_SET_QUOTA | PROCESS_TERMINATE)?;
    // An older process belongs to an earlier owner of the parent's ID.
    if member.created < parent_created {
        return None;
    }
    let mut inside = 0;
    let known = unsafe { IsProcessInJob(member.process.raw(), job.raw(), &mut inside) };
    if known == 0 || inside != 0 || !has_console(&member.process) {
        return None;
    }
    let move_into =
        |job: &OwnedHandle| unsafe { AssignProcessToJobObject(job.raw(), member.process.raw()) } != 0;
    if !move_into(job) {
        let own = create_kill_on_close_job().ok().filter(move_into)?;
        member._own_job = Some(own);
    }
    Some(member)
}

fn open(pid: u32, more_rights: u32) -> Option<Member> {
    let rights = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | more_rights;
    let process = OwnedHandle(unsafe { OpenProcess(rights, 0, pid) });
    if !process.is_valid() {
        return None;
    }
    let [mut created, mut exit, mut kernel, mut user] = [FILETIME::default(); 4];
    let ok = unsafe {
        GetProcessTimes(process.raw(), &mut created, &mut exit, &mut kernel, &mut user)
    };
    (ok != 0).then(|| Member {
        process,
        created: (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime),
        _own_job: None,
    })
}

fn is_packaged(process: &OwnedHandle) -> bool {
    let mut len = 0;
    let status = unsafe { GetPackageFullName(process.raw(), &mut len, std::ptr::null_mut()) };
    status != APPMODEL_ERROR_NO_PACKAGE && len > 0
}

/// Whether the program is made for a console. `false` if its file cannot be read.
fn has_console(process: &OwnedHandle) -> bool {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    if unsafe { QueryFullProcessImageNameW(process.raw(), 0, buf.as_mut_ptr(), &mut len) } == 0 {
        return false;
    }
    let path = PathBuf::from(OsString::from_wide(&buf[..len as usize]));
    let subsystem = || -> std::io::Result<u16> {
        let mut file = std::fs::File::open(path)?;
        let (mut offset, mut value) = ([0u8; 4], [0u8; 2]);
        file.seek(SeekFrom::Start(0x3C))?;
        file.read_exact(&mut offset)?;
        // The signature and the file header take 24 bytes, and the field stands 68 bytes later.
        file.seek(SeekFrom::Start(u64::from(u32::from_le_bytes(offset)) + 24 + 68))?;
        file.read_exact(&mut value)?;
        Ok(u16::from_le_bytes(value))
    };
    subsystem().is_ok_and(|s| s == IMAGE_SUBSYSTEM_WINDOWS_CUI)
}

/// Every process with the ID of the one that started it.
fn snapshot() -> Vec<(u32, u32)> {
    let mut list = Vec::with_capacity(512);
    let snapshot = OwnedHandle(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) });
    if !snapshot.is_valid() {
        return list;
    }
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut found = unsafe { Process32FirstW(snapshot.raw(), &mut entry) };
    while found != 0 {
        list.push((entry.th32ProcessID, entry.th32ParentProcessID));
        found = unsafe { Process32NextW(snapshot.raw(), &mut entry) };
    }
    list
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    /// A process that starts another one, both outside any job of ours, stands in for a program
    /// from a package.
    #[test]
    fn children_outside_the_job_are_found_and_end_with_it() {
        let mut root = Command::new("cmd.exe")
            .args(["/d", "/c", "ping -n 30 127.0.0.1"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let job = create_kill_on_close_job().unwrap();
        let mut strays = Strays::new(root.id());
        assert!(!strays.has_store_app, "cmd.exe is not from a package");

        let limit = Instant::now() + Duration::from_secs(10);
        while strays.family.len() < 2 {
            assert!(Instant::now() < limit, "ping was not found");
            std::thread::sleep(Duration::from_millis(20));
            strays.bring_back(&job);
        }
        assert_eq!(crate::runner_win::active_process_count(&job), Some(1));
        assert!(root.try_wait().unwrap().is_none(), "the root itself stays as it is");

        crate::runner_win::terminate_job(&job, 1);
        root.wait().unwrap(); // cmd.exe goes on once its ping is gone, and ends.
        strays.bring_back(&job);
        assert!(strays.family.is_empty());
    }

    #[test]
    fn programs_with_a_window_are_told_apart() {
        let me = open(std::process::id(), 0).unwrap();
        assert!(has_console(&me.process) && !is_packaged(&me.process));
    }
}
