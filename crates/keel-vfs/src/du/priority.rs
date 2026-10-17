//! Background priority for the scan's walker threads (Task 81 `low_priority`): lower CPU
//! priority and throttled disk I/O, so a scan does not compete with the user's work.

/// Lowers the calling thread to background CPU and I/O priority. Best effort: a failure
/// leaves the thread as it was.
#[cfg(target_os = "macos")]
pub(crate) fn lower_this_thread() {
    // PRIO_DARWIN_THREAD with who 0 is the calling thread; PRIO_DARWIN_BG also throttles I/O.
    let r = unsafe { libc::setpriority(libc::PRIO_DARWIN_THREAD, 0, libc::PRIO_DARWIN_BG) };
    if r != 0 {
        tracing::debug!(
            "du: background priority: {}",
            std::io::Error::last_os_error()
        );
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn lower_this_thread() {
    // On Linux nice and the I/O class are per thread when given a thread id.
    let tid = unsafe { libc::gettid() };
    if unsafe { libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, 10) } != 0 {
        tracing::debug!("du: thread nice: {}", std::io::Error::last_os_error());
    }
    const IOPRIO_WHO_PROCESS: libc::c_long = 1;
    const IOPRIO_CLASS_IDLE: libc::c_long = 3 << 13;
    let r = unsafe {
        libc::syscall(
            libc::SYS_ioprio_set,
            IOPRIO_WHO_PROCESS,
            tid as libc::c_long,
            IOPRIO_CLASS_IDLE,
        )
    };
    if r != 0 {
        tracing::debug!("du: idle I/O class: {}", std::io::Error::last_os_error());
    }
}

#[cfg(windows)]
pub(crate) fn lower_this_thread() {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
    };
    // Background mode lowers both the thread's CPU and its I/O priority.
    if let Err(e) = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) } {
        tracing::debug!("du: background priority: {e}");
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub(crate) fn lower_this_thread() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lowering_a_thread_takes_effect() {
        std::thread::spawn(|| {
            lower_this_thread();
            #[cfg(target_os = "macos")]
            assert_eq!(unsafe { libc::getpriority(libc::PRIO_DARWIN_THREAD, 0) }, 1);
            #[cfg(target_os = "linux")]
            assert_eq!(
                unsafe { libc::getpriority(libc::PRIO_PROCESS, libc::gettid() as libc::id_t) },
                10
            );
        })
        .join()
        .unwrap();
    }
}
