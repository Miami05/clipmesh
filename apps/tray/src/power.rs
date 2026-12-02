//! Sleep and wake. Neither Tauri nor tao report them, so this asks the OS
//! directly: Windows calls back on suspend/resume, macOS posts NSWorkspace
//! notifications. (Logout and shutdown already arrive as `RunEvent::Exit`.)
//!
//! `on_change(true)` runs just before sleep, `on_change(false)` after waking.

/// Starts watching; errors are only logged (the app works without it, a
/// received password is then cleared by its 30 s timer instead).
pub fn watch(on_change: impl Fn(bool) + Send + Sync + 'static) {
    if let Err(e) = imp::watch(Box::new(on_change)) {
        eprintln!("sleep/wake events are not available: {e:#}");
    }
}

type Hook = Box<dyn Fn(bool) + Send + Sync>;

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::sync::OnceLock;

    use windows_sys::Win32::System::Power::{
        DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, PowerRegisterSuspendResumeNotification,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND,
    };

    use super::Hook;

    static HOOK: OnceLock<Hook> = OnceLock::new();

    unsafe extern "system" fn callback(_: *const c_void, kind: u32, _: *const c_void) -> u32 {
        if let Some(hook) = HOOK.get() {
            match kind {
                PBT_APMSUSPEND => hook(true),
                PBT_APMRESUMEAUTOMATIC => hook(false),
                _ => {}
            }
        }
        0
    }

    pub fn watch(hook: Hook) -> anyhow::Result<()> {
        HOOK.set(hook)
            .map_err(|_| anyhow::anyhow!("already watching"))?;
        // Must stay valid for as long as the registration: the whole run.
        let params = Box::leak(Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(callback),
            Context: std::ptr::null_mut(),
        }));
        let mut registration = std::ptr::null_mut();
        // SAFETY: `params` lives for the rest of the process; the callback only
        // reads a OnceLock.
        let rc = unsafe {
            PowerRegisterSuspendResumeNotification(
                DEVICE_NOTIFY_CALLBACK,
                (params as *mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS).cast(),
                &mut registration,
            )
        };
        if rc != 0 {
            anyhow::bail!("PowerRegisterSuspendResumeNotification failed ({rc})");
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ptr::NonNull;
    use std::sync::Arc;

    use block2::RcBlock;
    use objc2_app_kit::{
        NSWorkspace, NSWorkspaceDidWakeNotification, NSWorkspaceWillSleepNotification,
    };
    use objc2_foundation::NSNotification;

    use super::Hook;

    pub fn watch(hook: Hook) -> anyhow::Result<()> {
        let hook = Arc::new(hook);
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        let on_sleep = hook.clone();
        let sleep = RcBlock::new(move |_: NonNull<NSNotification>| on_sleep(true));
        let wake = RcBlock::new(move |_: NonNull<NSNotification>| hook(false));
        // SAFETY: the names are AppKit's own constants; no object filter; the
        // blocks only call a Send + Sync closure. The observers are kept for
        // the whole run (never removed).
        unsafe {
            let a = center.addObserverForName_object_queue_usingBlock(
                Some(NSWorkspaceWillSleepNotification),
                None,
                None,
                &sleep,
            );
            let b = center.addObserverForName_object_queue_usingBlock(
                Some(NSWorkspaceDidWakeNotification),
                None,
                None,
                &wake,
            );
            std::mem::forget(a);
            std::mem::forget(b);
        }
        Ok(())
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod imp {
    use super::Hook;

    pub fn watch(_hook: Hook) -> anyhow::Result<()> {
        anyhow::bail!("not supported on this system yet")
    }
}
