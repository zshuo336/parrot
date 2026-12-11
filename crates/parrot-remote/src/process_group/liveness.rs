//! Read OS group liveness while the unreaped guardian still pins its identity.
//! Zombies have relinquished their resources; a dead Linux thread-group leader
//! does not prove that its other threads have done so.
use std::{collections::BTreeSet, time::Instant};

fn check_deadline(deadline: Instant) -> Result<(), String> {
    if Instant::now() >= deadline {
        Err("gateway group retirement observation deadline".into())
    } else {
        Ok(())
    }
}

#[cfg(any(target_os = "macos", test))]
fn any_live_member<T>(
    members: impl IntoIterator<Item = T>,
    deadline: Instant,
    mut observe: impl FnMut(T) -> Result<bool, String>,
) -> Result<bool, String> {
    let mut failure = None;
    for member in members {
        check_deadline(deadline)?;
        let result = observe(member);
        check_deadline(deadline)?;
        match result {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(error) => {
                failure.get_or_insert(error);
            }
        }
    }
    // One observed live member proves liveness. Proving absence requires every
    // member to be observable, so an earlier read error must survive this scan.
    failure.map_or(Ok(false), Err)
}

#[cfg(target_os = "linux")]
fn disappeared(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
}

#[cfg(target_os = "linux")]
fn stat(path: &std::path::Path) -> Result<Option<(i32, i32, u8)>, String> {
    use std::io::Read;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if disappeared(&error) => return Ok(None),
        Err(error) => return Err(format!("read {}: {error}", path.display())),
    };
    let mut bytes = Vec::new();
    if let Err(error) = file.take(4097).read_to_end(&mut bytes) {
        if disappeared(&error) {
            return Ok(None);
        }
        return Err(error.to_string());
    }
    if bytes.len() > 4096 {
        return Err("process stat exceeds retirement observation limit".into());
    }
    // comm can contain spaces, parentheses and non-UTF-8 bytes.
    let end = bytes
        .iter()
        .rposition(|b| *b == b')')
        .ok_or("invalid process stat")?;
    let fields: Vec<_> = bytes[end + 1..]
        .split(u8::is_ascii_whitespace)
        .filter(|part| !part.is_empty())
        .take(4)
        .collect();
    if fields.len() != 4 || fields[0].len() != 1 {
        return Err("invalid process stat fields".into());
    }
    // Linux can report pgrp=-1 while a task loses its group during exit.
    // pid_t is signed; that value cannot match our pinned positive PGID.
    let group = std::str::from_utf8(fields[2])
        .map_err(|e| e.to_string())?
        .parse::<i32>()
        .map_err(|e| format!("{}: pgrp {:?}: {e}", path.display(), fields[2]))?;
    let session = std::str::from_utf8(fields[3])
        .map_err(|e| e.to_string())?
        .parse::<i32>()
        .map_err(|e| e.to_string())?;
    Ok(Some((group, session, fields[0][0])))
}

#[cfg(target_os = "linux")]
fn member_live(
    path: &std::path::Path,
    group: u32,
    session_scope: bool,
    deadline: Instant,
) -> Result<bool, String> {
    check_deadline(deadline)?;
    let Some((actual_group, actual_session, state)) = stat(&path.join("stat"))? else {
        return Ok(false);
    };
    if (if session_scope {
        actual_session
    } else {
        actual_group
    }) != group as i32
    {
        return Ok(false);
    }
    if !matches!(state, b'Z' | b'X' | b'x') {
        return Ok(true);
    }
    let tasks = match std::fs::read_dir(path.join("task")) {
        Ok(tasks) => tasks,
        Err(error) if disappeared(&error) => return Ok(false),
        Err(error) => return Err(error.to_string()),
    };
    for task in tasks {
        check_deadline(deadline)?;
        let task = match task {
            Ok(task) => task,
            Err(error) if disappeared(&error) => continue,
            Err(error) => return Err(error.to_string()),
        };
        if let Some((actual_group, actual_session, state)) = stat(&task.path().join("stat"))? {
            if (if session_scope {
                actual_session
            } else {
                actual_group
            }) == group as i32
                && !matches!(state, b'Z' | b'X' | b'x')
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(target_os = "linux")]
fn has_live_scope(group: u32, session_scope: bool, deadline: Instant) -> Result<bool, String> {
    for process in std::fs::read_dir("/proc").map_err(|e| e.to_string())? {
        check_deadline(deadline)?;
        let process = match process {
            Ok(process) => process,
            Err(error) if disappeared(&error) => continue,
            Err(error) => return Err(error.to_string()),
        };
        if process
            .file_name()
            .as_encoded_bytes()
            .iter()
            .all(u8::is_ascii_digit)
            && member_live(&process.path(), group, session_scope, deadline)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Return every live process group observed inside a pinned session.
///
/// A session leader is not required to keep descendants in its process group:
/// Ray and other runtimes may call `setpgrp()` while retaining the same
/// session.  Retirement must therefore snapshot all groups before signalling
/// the leader group.  The caller still owns the session leader, so these IDs
/// remain scoped to that session rather than to arbitrary process IDs.
#[cfg(target_os = "linux")]
pub(super) fn session_groups(session: u32, deadline: Instant) -> Result<Vec<u32>, String> {
    let mut groups = BTreeSet::new();
    for process in std::fs::read_dir("/proc").map_err(|e| e.to_string())? {
        check_deadline(deadline)?;
        let process = match process {
            Ok(process) => process,
            Err(error) if disappeared(&error) => continue,
            Err(error) => return Err(error.to_string()),
        };
        if !process
            .file_name()
            .as_encoded_bytes()
            .iter()
            .all(u8::is_ascii_digit)
        {
            continue;
        }
        let Some((group, actual_session, state)) = stat(&process.path().join("stat"))? else {
            continue;
        };
        if actual_session == session as i32 && group > 0 && !matches!(state, b'Z' | b'X' | b'x') {
            groups.insert(group as u32);
        }
    }
    Ok(groups.into_iter().collect())
}

#[cfg(target_os = "macos")]
fn list_pids(group: Option<u32>, deadline: Instant) -> Result<Vec<i32>, String> {
    // Darwin sys/proc_info.h. proc_listpids returns bytes for both filters.
    const PROC_ALL_PIDS: u32 = 1;
    const PROC_PGRP_ONLY: u32 = 2;
    let (filter, id) = group.map_or((PROC_ALL_PIDS, 0), |id| (PROC_PGRP_ONLY, id));
    let mut pids = vec![0i32; 256];
    loop {
        check_deadline(deadline)?;
        let capacity = std::mem::size_of_val(pids.as_slice());
        let bytes = unsafe {
            *libc::__error() = 0;
            libc::proc_listpids(filter, id, pids.as_mut_ptr().cast(), capacity as i32)
        };
        if bytes <= 0 {
            let error = std::io::Error::last_os_error();
            if group.is_some()
                && bytes == 0
                && matches!(error.raw_os_error(), Some(0) | Some(libc::ESRCH))
            {
                return Ok(Vec::new());
            }
            return Err(format!(
                "list gateway processes: {error} (returned {bytes})"
            ));
        }
        let bytes = bytes as usize;
        if bytes > capacity || !bytes.is_multiple_of(size_of::<i32>()) {
            return Err(format!("invalid gateway process list size: {bytes}"));
        }
        if bytes < capacity {
            pids.truncate(bytes / size_of::<i32>());
            return Ok(pids);
        }
        if pids.len() >= 65536 {
            return Err("gateway process list exceeds retirement observation limit".into());
        }
        pids.resize(pids.len() * 2, 0);
    }
}

#[cfg(target_os = "macos")]
fn in_session(pid: i32, session: u32) -> Result<bool, String> {
    let sid = unsafe { libc::getsid(pid) };
    if sid != -1 {
        return Ok(sid == session as i32);
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(false);
    }
    Err(format!("read gateway session: {error}"))
}

#[cfg(target_os = "macos")]
fn complete_bsd_info(bytes: i32) -> Result<bool, String> {
    let expected = size_of::<libc::proc_bsdinfo>() as i32;
    if bytes == expected {
        return Ok(true);
    }
    if bytes > 0 {
        return Err(format!(
            "read gateway BSD info: returned {bytes} bytes, expected {expected}"
        ));
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(false);
    }
    Err(format!("read gateway BSD info: {error} (returned {bytes})"))
}

#[cfg(target_os = "macos")]
fn live_member_group(pid: i32, session: Option<u32>) -> Result<Option<u32>, String> {
    if pid <= 0 {
        return Ok(None);
    }
    if let Some(sid) = session {
        // Avoid requesting BSD process details for unrelated users.
        if !in_session(pid, sid)? {
            return Ok(None);
        }
    }
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let bytes = unsafe {
        *libc::__error() = 0;
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size_of::<libc::proc_bsdinfo>() as i32,
        )
    };
    if !complete_bsd_info(bytes)? {
        return Ok(None);
    }
    // SAFETY: the kernel returned the complete PROC_PIDTBSDINFO structure.
    let info = unsafe { info.assume_init() };
    if info.pbi_status == libc::SZOMB || info.pbi_pgid == 0 {
        return Ok(None);
    }
    if let Some(sid) = session {
        if !in_session(pid, sid)? {
            return Ok(None);
        }
    }
    Ok(Some(info.pbi_pgid))
}

#[cfg(target_os = "macos")]
fn has_live_scope(group: u32, session_scope: bool, deadline: Instant) -> Result<bool, String> {
    let session = session_scope.then_some(group);
    let pids = list_pids((!session_scope).then_some(group), deadline)?;
    any_live_member(pids, deadline, |pid| {
        Ok(live_member_group(pid, session)?.is_some_and(|pgid| session_scope || pgid == group))
    })
}

#[cfg(target_os = "macos")]
pub(super) fn session_groups(session: u32, deadline: Instant) -> Result<Vec<u32>, String> {
    let mut groups = BTreeSet::new();
    for pid in list_pids(None, deadline)? {
        check_deadline(deadline)?;
        if let Some(group) = live_member_group(pid, Some(session))? {
            groups.insert(group);
        }
    }
    check_deadline(deadline)?;
    Ok(groups.into_iter().collect())
}

/// Observe a pinned process group without signalling any enumerated PID.
pub fn has_live_group(group: u32, deadline: Instant) -> Result<bool, String> {
    has_live_scope(group, false, deadline)
}

/// Ray workers may create their own groups within the guardian's session.
/// Success requires their exit too, even though only the owned leader group
/// receives signals. A member that escaped the group can cause a failure receipt.
pub(super) fn has_live_session(session: u32, deadline: Instant) -> Result<bool, String> {
    has_live_scope(session, true, deadline)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[cfg(target_os = "macos")]
    #[test]
    fn all_processes_includes_launchd_and_the_caller() {
        let pids = list_pids(None, Instant::now() + Duration::from_secs(5)).unwrap();
        assert!(
            pids.contains(&1),
            "missing launchd from {} PID slots",
            pids.len()
        );
        assert!(pids.contains(&(std::process::id() as i32)));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn bsd_info_interprets_errno_only_after_a_failed_read() {
        let expected = size_of::<libc::proc_bsdinfo>() as i32;
        unsafe {
            *libc::__error() = libc::ESRCH;
        }
        assert_eq!(complete_bsd_info(expected), Ok(true));
        unsafe {
            *libc::__error() = libc::ESRCH;
        }
        assert!(complete_bsd_info(expected - 1)
            .unwrap_err()
            .contains("bytes"));
        unsafe {
            *libc::__error() = libc::ESRCH;
        }
        assert_eq!(complete_bsd_info(0), Ok(false));
        unsafe {
            *libc::__error() = libc::EPERM;
        }
        assert!(complete_bsd_info(0)
            .unwrap_err()
            .contains("read gateway BSD info"));
    }

    fn scan(results: impl IntoIterator<Item = Result<bool, String>>) -> Result<bool, String> {
        any_live_member(results, Instant::now() + Duration::from_secs(5), |r| r)
    }

    #[test]
    fn inaccessible_member_does_not_hide_a_later_live_member() {
        assert_eq!(
            scan([Err("permission denied".into()), Ok(false), Ok(true)]),
            Ok(true)
        );
        assert_eq!(scan([Ok(true), Err("permission denied".into())]), Ok(true));
    }

    #[test]
    fn read_failures_never_prove_a_group_is_empty() {
        assert_eq!(
            scan([Ok(false), Err("permission denied".into()), Ok(false)]),
            Err("permission denied".into())
        );
        assert_eq!(scan([Err("io failure".into())]), Err("io failure".into()));
        assert_eq!(scan([Ok(false), Ok(false)]), Ok(false));
        assert_eq!(scan([]), Ok(false));
    }

    #[test]
    fn a_live_result_after_the_deadline_does_not_hide_the_timeout() {
        let deadline = Instant::now();
        assert!(any_live_member([true], deadline, |_| panic!("already expired")).is_err());
        let deadline = Instant::now() + Duration::from_millis(10);
        assert!(any_live_member([true], deadline, |_| {
            while Instant::now() < deadline {
                std::hint::spin_loop();
            }
            Ok(true)
        })
        .is_err());
    }
}
