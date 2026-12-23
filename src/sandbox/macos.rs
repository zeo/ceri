use super::{
    File, IPC_READ_ENV, IPC_WRITE_ENV, ResourceLimits, SandboxError, SandboxedChild,
    SandboxedCommand,
};
use std::ffi::{CStr, c_char};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;

#[repr(C)]
struct RLimit {
    current: u64,
    maximum: u64,
}

unsafe extern "C" {
    fn fcntl(fd: i32, command: i32, ...) -> i32;
    fn getrlimit(resource: i32, limit: *mut RLimit) -> i32;
    fn setrlimit(resource: i32, limit: *const RLimit) -> i32;
    fn sandbox_init(profile: *const c_char, flags: u64, error: *mut *mut c_char) -> i32;
    fn sandbox_free_error(error: *mut c_char);
}

const F_SETFD: i32 = 2;
const RLIMIT_CORE: i32 = 4;
const RLIMIT_AS: i32 = 5;
const RLIMIT_NPROC: i32 = 7;
const RLIMIT_NOFILE: i32 = 8;

// everything is refused but reading what the system ships: no network, no processes, no
// services and none of the user's files, which the host passes over the pipes instead
const RENDERER_PROFILE: &CStr = c"(version 1)
(deny default)
(allow file-read* (subpath \"/System\") (subpath \"/Library/Fonts\") (subpath \"/usr/lib\")
    (subpath \"/usr/share\") (subpath \"/private/var/db/timezone\") (literal \"/private/etc/localtime\")
    (literal \"/dev/urandom\") (literal \"/dev/random\"))
(allow file-read-metadata (literal \"/\") (literal \"/etc\") (literal \"/var\"))
(allow sysctl-read)
(allow process-info* (target self))
(allow signal (target self))";

// shuts the calling process in for good, every thread of it
pub fn enter_renderer_sandbox() -> Result<(), SandboxError> {
    let mut error = std::ptr::null_mut();
    // SAFETY: the profile is terminated, and an error is a string to free
    unsafe {
        if sandbox_init(RENDERER_PROFILE.as_ptr(), 0, &mut error) == 0 {
            return Ok(());
        }
        let message = match error.is_null() {
            true => "the profile was refused".to_string(),
            false => {
                let message = CStr::from_ptr(error).to_string_lossy().into_owned();
                sandbox_free_error(error);
                message
            }
        };
        Err(SandboxError::new("sandbox_init", message))
    }
}

// lowers a limit and never raises one, with calls that are safe between fork and exec
fn cap(resource: i32, cap: u64) -> io::Result<()> {
    let mut limit = RLimit {
        current: 0,
        maximum: 0,
    };
    // SAFETY: the limit lives across both calls
    unsafe {
        if getrlimit(resource, &mut limit) != 0 {
            return Err(io::Error::last_os_error());
        }
        limit.maximum = limit.maximum.min(cap);
        limit.current = limit.current.min(limit.maximum);
        if setrlimit(resource, &limit) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub(super) fn spawn_sandboxed(spec: &SandboxedCommand) -> Result<SandboxedChild, SandboxError> {
    let failed = |error: io::Error| SandboxError::new("spawn", error.to_string());
    let mut command = std::process::Command::new(&spec.program);
    command.args(&spec.args);
    if spec.clear_env {
        command.env_clear();
    }
    command.envs(spec.envs.iter().map(|(key, value)| (key, value)));
    if let Some(dir) = &spec.current_dir {
        command.current_dir(dir);
    }
    let pipes = match spec.ipc_pipes {
        true => {
            let (child_read, host_write) = io::pipe().map_err(failed)?;
            let (host_read, child_write) = io::pipe().map_err(failed)?;
            command.env(IPC_READ_ENV, child_read.as_raw_fd().to_string());
            command.env(IPC_WRITE_ENV, child_write.as_raw_fd().to_string());
            Some(((child_read, child_write), (host_read, host_write)))
        }
        false => None,
    };
    let inherited = pipes
        .as_ref()
        .map(|((read, write), _)| [read.as_raw_fd(), write.as_raw_fd()]);
    let limits = spec.resource_limits.unwrap_or(ResourceLimits {
        core_bytes: None,
        max_open_files: None,
        address_space_bytes: None,
        max_processes: None,
    });
    // SAFETY: the closure only makes async-signal-safe calls, and allocates nothing
    unsafe {
        command.pre_exec(move || {
            for fd in inherited.into_iter().flatten() {
                if fcntl(fd, F_SETFD, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            for (resource, limit) in [
                (RLIMIT_CORE, limits.core_bytes),
                (RLIMIT_NOFILE, limits.max_open_files),
                (RLIMIT_AS, limits.address_space_bytes),
                (RLIMIT_NPROC, limits.max_processes),
            ] {
                if let Some(limit) = limit {
                    cap(resource, limit)?;
                }
            }
            Ok(())
        });
    }
    let child = command.spawn().map_err(failed)?;
    // the child's ends close here, so its exit ends the host's reads
    let ipc = pipes.map(|(_, (read, write))| {
        (
            File::from(OwnedFd::from(read)),
            File::from(OwnedFd::from(write)),
        )
    });
    Ok(SandboxedChild { child, ipc })
}
