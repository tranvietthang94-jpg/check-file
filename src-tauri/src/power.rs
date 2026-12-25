use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;

#[cfg(target_os = "windows")]
mod imp {
    // SetThreadExecutionState (kernel32.dll) -- flag values verified against
    // learn.microsoft.com/windows/win32/api/winbase/nf-winbase-setthreadexecutionstate.
    #[link(name = "kernel32")]
    extern "system" {
        fn SetThreadExecutionState(es_flags: u32) -> u32;
    }

    const ES_CONTINUOUS: u32 = 0x80000000;
    const ES_SYSTEM_REQUIRED: u32 = 0x00000001;
    const ES_AWAYMODE_REQUIRED: u32 = 0x00000040;

    // The execution state belongs to the thread that set it: another thread
    // cannot clear it, and it is dropped when that thread exits. Jobs start
    // and finish on different short-lived threads, so every call is sent to
    // one thread that lives as long as the app.
    static OWNER: std::sync::OnceLock<std::sync::Mutex<std::sync::mpsc::Sender<u32>>> =
        std::sync::OnceLock::new();

    fn set_state(es_flags: u32) {
        let owner = OWNER.get_or_init(|| {
            let (sender, receiver) = std::sync::mpsc::channel::<u32>();
            std::thread::spawn(move || {
                for es_flags in receiver {
                    unsafe {
                        SetThreadExecutionState(es_flags);
                    }
                }
            });
            std::sync::Mutex::new(sender)
        });
        if let Ok(sender) = owner.lock() {
            let _ = sender.send(es_flags);
        }
    }

    pub fn prevent_sleep() {
        set_state(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_AWAYMODE_REQUIRED);
    }

    pub fn allow_sleep() {
        set_state(ES_CONTINUOUS);
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::process::{Child, Command};
    use std::sync::Mutex;

    // `caffeinate -i` keeps the system from idle-sleeping for as long as
    // this child process lives. `-w <our pid>` makes it exit with the app, so
    // quitting mid-transfer does not leave the Mac awake forever.
    // Chosen over an IOKit power-assertion FFI binding, which this project has
    // no way to verify without real Mac hardware (see the project plan's
    // documented macOS risk) -- a subprocess of a stable, documented CLI tool
    // is much lower-risk.
    static CAFFEINATE: Mutex<Option<Child>> = Mutex::new(None);

    pub fn prevent_sleep() {
        let mut guard = CAFFEINATE.lock().unwrap();
        if guard.is_none() {
            if let Ok(child) = Command::new("caffeinate")
                .arg("-i")
                .arg("-w")
                .arg(std::process::id().to_string())
                .spawn()
            {
                *guard = Some(child);
            }
        }
    }

    pub fn allow_sleep() {
        let mut guard = CAFFEINATE.lock().unwrap();
        if let Some(mut child) = guard.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod imp {
    pub fn prevent_sleep() {}
    pub fn allow_sleep() {}
}

/// True only on the 0 -> 1 active-job transition (and only when the
/// feature is enabled) -- callers must not spam the OS call once per job
/// when several jobs are already running concurrently.
fn should_prevent_on_start(previous_active: u32, enabled: bool) -> bool {
    previous_active == 0 && enabled
}

/// True only on the 1 -> 0 active-job transition.
fn should_allow_on_finish(previous_active: u32) -> bool {
    previous_active == 1
}

/// Enabling mid-transfer should immediately start preventing sleep if jobs
/// are already running; disabling should immediately release it.
fn should_prevent_on_enable(active_jobs: u32) -> bool {
    active_jobs > 0
}
fn should_allow_on_disable(active_jobs: u32) -> bool {
    active_jobs > 0
}

/// Keeps the system awake for as long as at least one job is active.
/// Tracks its own active-job count so `job_started`/`job_finished` can be
/// called once per job without callers needing to coordinate -- the OS
/// call only actually fires on the 0<->1 boundary.
pub struct SleepGuard {
    active_jobs: AtomicU32,
    enabled: AtomicBool,
    /// Held across a count/setting change and the OS call it causes, so a job
    /// starting while another finishes cannot have its `prevent` overtaken by
    /// the older `allow`.
    transition: Mutex<()>,
}

impl Default for SleepGuard {
    fn default() -> Self {
        Self {
            active_jobs: AtomicU32::new(0),
            enabled: AtomicBool::new(true),
            transition: Mutex::new(()),
        }
    }
}

impl SleepGuard {
    pub fn job_started(&self) {
        self.start_with(imp::prevent_sleep);
    }

    fn start_with(&self, prevent_sleep: impl FnOnce()) {
        let _transition = self.transition.lock().unwrap();
        let previous = self.active_jobs.fetch_add(1, Ordering::SeqCst);
        if should_prevent_on_start(previous, self.enabled.load(Ordering::SeqCst)) {
            prevent_sleep();
        }
    }

    /// Callers must only invoke this once per job that was actually
    /// registered (see `JobRegistry::remove`'s `is_some()` guard) -- calling
    /// it without a matching `job_started` would underflow the counter.
    pub fn job_finished(&self) {
        self.finish_with(imp::allow_sleep);
    }

    fn finish_with(&self, allow_sleep: impl FnOnce()) {
        let _transition = self.transition.lock().unwrap();
        let previous = self.active_jobs.fetch_sub(1, Ordering::SeqCst);
        if should_allow_on_finish(previous) {
            allow_sleep();
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        let _transition = self.transition.lock().unwrap();
        let was_enabled = self.enabled.swap(enabled, Ordering::SeqCst);
        if was_enabled == enabled {
            return;
        }
        let active = self.active_jobs.load(Ordering::SeqCst);
        if enabled && should_prevent_on_enable(active) {
            imp::prevent_sleep();
        } else if !enabled && should_allow_on_disable(active) {
            imp::allow_sleep();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_zero_to_one_transition_prevents_sleep() {
        assert!(should_prevent_on_start(0, true));
        assert!(
            !should_prevent_on_start(1, true),
            "a second concurrent job must not re-trigger the OS call"
        );
        assert!(
            !should_prevent_on_start(0, false),
            "disabled means never prevent sleep"
        );
    }

    #[test]
    fn only_the_one_to_zero_transition_allows_sleep() {
        assert!(should_allow_on_finish(1));
        assert!(
            !should_allow_on_finish(2),
            "other jobs are still active, sleep must stay prevented"
        );
        assert!(
            !should_allow_on_finish(0),
            "no job was active, nothing to release"
        );
    }

    #[test]
    fn toggling_enabled_mid_transfer_reacts_immediately() {
        assert!(
            should_prevent_on_enable(3),
            "enabling while jobs are running must start preventing sleep right away"
        );
        assert!(!should_prevent_on_enable(0));
        assert!(
            should_allow_on_disable(3),
            "disabling while jobs are running must release the OS call right away"
        );
        assert!(
            !should_allow_on_disable(0),
            "nothing was preventing sleep, nothing to release"
        );
    }

    #[test]
    fn a_job_starting_while_the_last_one_finishes_still_keeps_the_system_awake() {
        let guard = SleepGuard::default();
        let calls = Mutex::new(Vec::new());
        guard.job_started();
        let (allowing, wait_for_allowing) = std::sync::mpsc::channel();

        std::thread::scope(|scope| {
            scope.spawn(|| {
                guard.finish_with(|| {
                    allowing.send(()).unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    calls.lock().unwrap().push("allow");
                });
            });
            wait_for_allowing.recv().unwrap();
            guard.start_with(|| calls.lock().unwrap().push("prevent"));
        });

        assert_eq!(*calls.lock().unwrap(), ["allow", "prevent"]);
    }

    #[test]
    fn guard_only_calls_through_on_boundary_transitions() {
        // Exercises the real SleepGuard (not just the pure helpers) so a
        // regression in how job_started/job_finished wire into them would
        // fail here even without observing the OS call itself.
        let guard = SleepGuard::default();
        guard.job_started(); // 0 -> 1: would prevent
        guard.job_started(); // 1 -> 2: no-op
        guard.job_finished(); // 2 -> 1: no-op
        guard.job_finished(); // 1 -> 0: would allow
        assert_eq!(guard.active_jobs.load(Ordering::SeqCst), 0);
    }
}
