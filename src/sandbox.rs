use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::path::PathBuf;

pub const IPC_READ_ENV: &str = "CERI_IPC_READ";
pub const IPC_WRITE_ENV: &str = "CERI_IPC_WRITE";

// windows job object limit flags from winnt.h
const JOB_OBJECT_LIMIT_ACTIVE_PROCESS: u32 = 0x0000_0008;
const JOB_OBJECT_LIMIT_PROCESS_MEMORY: u32 = 0x0000_0100;
const JOB_OBJECT_LIMIT_JOB_MEMORY: u32 = 0x0000_0200;
const JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION: u32 = 0x0000_0400;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

// windows job object ui restriction flags from winnt.h
const JOB_OBJECT_UILIMIT_HANDLES: u32 = 0x0000_0001;
const JOB_OBJECT_UILIMIT_READCLIPBOARD: u32 = 0x0000_0002;
const JOB_OBJECT_UILIMIT_WRITECLIPBOARD: u32 = 0x0000_0004;
const JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS: u32 = 0x0000_0008;
const JOB_OBJECT_UILIMIT_DISPLAYSETTINGS: u32 = 0x0000_0010;
const JOB_OBJECT_UILIMIT_GLOBALATOMS: u32 = 0x0000_0020;
const JOB_OBJECT_UILIMIT_DESKTOP: u32 = 0x0000_0040;
const JOB_OBJECT_UILIMIT_EXITWINDOWS: u32 = 0x0000_0080;

// windows process mitigation policy bitmasks from winnt.h
const MITIGATION_PROHIBIT_DYNAMIC_CODE: u32 = 1 << 0;
const MITIGATION_STRICT_HANDLE_RAISE: u32 = 1 << 0;
const MITIGATION_STRICT_HANDLE_PERMANENT: u32 = 1 << 1;
const MITIGATION_DISABLE_EXTENSION_POINTS: u32 = 1 << 0;
const MITIGATION_NO_REMOTE_IMAGES: u32 = 1 << 0;
const MITIGATION_NO_LOW_LABEL_IMAGES: u32 = 1 << 1;
const MITIGATION_PREFER_SYSTEM32_IMAGES: u32 = 1 << 2;
const MITIGATION_NO_CHILD_PROCESS_CREATION: u32 = 1 << 0;
const MITIGATION_MICROSOFT_SIGNED_ONLY: u32 = 1 << 0;

// linux namespace clone flags from linux/sched.h
const CLONE_NEWIPC: i32 = 0x0800_0000;
const CLONE_NEWUSER: i32 = 0x1000_0000;
const CLONE_NEWNET: i32 = 0x4000_0000;

// windows restricted token flags from winbase.h
const TOKEN_FLAG_DISABLE_MAX_PRIVILEGE: u32 = 0x0000_0001;
const TOKEN_FLAG_SANDBOX_INERT: u32 = 0x0000_0002;
const TOKEN_FLAG_LUA_TOKEN: u32 = 0x0000_0004;
const TOKEN_FLAG_WRITE_RESTRICTED: u32 = 0x0000_0008;

// linux classic bpf and seccomp abi constants from linux/filter.h, linux/seccomp.h, linux/audit.h
const BPF_LD: u16 = 0x00;
const BPF_W: u16 = 0x00;
const BPF_ABS: u16 = 0x20;
const BPF_JMP: u16 = 0x05;
const BPF_JEQ: u16 = 0x10;
const BPF_K: u16 = 0x00;
const BPF_RET: u16 = 0x06;
const BPF_MAXINSNS: usize = 4096;

const SECCOMP_DATA_NR_OFFSET: u32 = 0;
const SECCOMP_DATA_ARCH_OFFSET: u32 = 4;

const AUDIT_ARCH_X86_64: u32 = 0xC000_003E;
const AUDIT_ARCH_AARCH64: u32 = 0xC000_00B7;

const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const SECCOMP_RET_KILL_THREAD: u32 = 0x0000_0000;
const SECCOMP_RET_TRAP: u32 = 0x0003_0000;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
const SECCOMP_RET_ALLOW: u32 = 0x7FFF_0000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxError {
    operation: &'static str,
    detail: String,
}

impl SandboxError {
    fn new(operation: &'static str, detail: impl Into<String>) -> Self {
        Self {
            operation,
            detail: detail.into(),
        }
    }

    pub fn operation(&self) -> &'static str {
        self.operation
    }

    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl fmt::Display for SandboxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sandbox {} failed: {}", self.operation, self.detail)
    }
}

impl std::error::Error for SandboxError {}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UiRestrictions {
    pub handles: bool,
    pub read_clipboard: bool,
    pub write_clipboard: bool,
    pub system_parameters: bool,
    pub display_settings: bool,
    pub global_atoms: bool,
    pub desktop: bool,
    pub exit_windows: bool,
}

impl UiRestrictions {
    pub const fn renderer_default() -> Self {
        Self {
            handles: true,
            read_clipboard: true,
            write_clipboard: true,
            system_parameters: true,
            display_settings: true,
            global_atoms: true,
            desktop: true,
            exit_windows: true,
        }
    }

    pub const fn raw_bits(self) -> u32 {
        let mut bits = 0;
        if self.handles {
            bits |= JOB_OBJECT_UILIMIT_HANDLES;
        }
        if self.read_clipboard {
            bits |= JOB_OBJECT_UILIMIT_READCLIPBOARD;
        }
        if self.write_clipboard {
            bits |= JOB_OBJECT_UILIMIT_WRITECLIPBOARD;
        }
        if self.system_parameters {
            bits |= JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS;
        }
        if self.display_settings {
            bits |= JOB_OBJECT_UILIMIT_DISPLAYSETTINGS;
        }
        if self.global_atoms {
            bits |= JOB_OBJECT_UILIMIT_GLOBALATOMS;
        }
        if self.desktop {
            bits |= JOB_OBJECT_UILIMIT_DESKTOP;
        }
        if self.exit_windows {
            bits |= JOB_OBJECT_UILIMIT_EXITWINDOWS;
        }
        bits
    }

    pub const fn from_raw_bits(bits: u32) -> Self {
        Self {
            handles: bits & JOB_OBJECT_UILIMIT_HANDLES != 0,
            read_clipboard: bits & JOB_OBJECT_UILIMIT_READCLIPBOARD != 0,
            write_clipboard: bits & JOB_OBJECT_UILIMIT_WRITECLIPBOARD != 0,
            system_parameters: bits & JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS != 0,
            display_settings: bits & JOB_OBJECT_UILIMIT_DISPLAYSETTINGS != 0,
            global_atoms: bits & JOB_OBJECT_UILIMIT_GLOBALATOMS != 0,
            desktop: bits & JOB_OBJECT_UILIMIT_DESKTOP != 0,
            exit_windows: bits & JOB_OBJECT_UILIMIT_EXITWINDOWS != 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JobLimits {
    pub active_process_limit: Option<u32>,
    pub process_memory_limit: Option<usize>,
    pub job_memory_limit: Option<usize>,
    pub kill_on_close: bool,
    pub die_on_unhandled_exception: bool,
    pub ui_restrictions: UiRestrictions,
}

impl JobLimits {
    pub const fn renderer_default() -> Self {
        Self {
            active_process_limit: Some(1),
            process_memory_limit: None,
            job_memory_limit: None,
            kill_on_close: true,
            die_on_unhandled_exception: true,
            ui_restrictions: UiRestrictions::renderer_default(),
        }
    }

    pub const fn basic_limit_flags(&self) -> u32 {
        let mut flags = 0;
        if self.active_process_limit.is_some() {
            flags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
        }
        if self.process_memory_limit.is_some() {
            flags |= JOB_OBJECT_LIMIT_PROCESS_MEMORY;
        }
        if self.job_memory_limit.is_some() {
            flags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
        }
        if self.kill_on_close {
            flags |= JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        }
        if self.die_on_unhandled_exception {
            flags |= JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
        }
        flags
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MitigationPolicy {
    pub prohibit_dynamic_code: bool,
    pub strict_handle_checks: bool,
    pub disable_extension_points: bool,
    pub no_remote_images: bool,
    pub no_low_label_images: bool,
    pub prefer_system32_images: bool,
    pub no_child_process_creation: bool,
    pub block_non_microsoft_binaries: bool,
}

impl MitigationPolicy {
    pub const fn renderer_default(allow_jit: bool) -> Self {
        Self {
            prohibit_dynamic_code: !allow_jit,
            strict_handle_checks: true,
            disable_extension_points: true,
            no_remote_images: true,
            no_low_label_images: true,
            prefer_system32_images: true,
            no_child_process_creation: true,
            block_non_microsoft_binaries: false,
        }
    }

    pub const fn dynamic_code_flags(&self) -> u32 {
        if self.prohibit_dynamic_code {
            MITIGATION_PROHIBIT_DYNAMIC_CODE
        } else {
            0
        }
    }

    pub const fn strict_handle_flags(&self) -> u32 {
        if self.strict_handle_checks {
            MITIGATION_STRICT_HANDLE_RAISE | MITIGATION_STRICT_HANDLE_PERMANENT
        } else {
            0
        }
    }

    pub const fn extension_point_flags(&self) -> u32 {
        if self.disable_extension_points {
            MITIGATION_DISABLE_EXTENSION_POINTS
        } else {
            0
        }
    }

    pub const fn image_load_flags(&self) -> u32 {
        let mut flags = 0;
        if self.no_remote_images {
            flags |= MITIGATION_NO_REMOTE_IMAGES;
        }
        if self.no_low_label_images {
            flags |= MITIGATION_NO_LOW_LABEL_IMAGES;
        }
        if self.prefer_system32_images {
            flags |= MITIGATION_PREFER_SYSTEM32_IMAGES;
        }
        flags
    }

    pub const fn child_process_flags(&self) -> u32 {
        if self.no_child_process_creation {
            MITIGATION_NO_CHILD_PROCESS_CREATION
        } else {
            0
        }
    }

    pub const fn signature_flags(&self) -> u32 {
        if self.block_non_microsoft_binaries {
            MITIGATION_MICROSOFT_SIGNED_ONLY
        } else {
            0
        }
    }

    // 64-bit process creation mitigation policy bitmask from winbase.h
    pub const fn creation_mitigation_mask(&self) -> u64 {
        let mut mask = 0u64;
        if self.strict_handle_checks {
            mask |= 1u64 << 24;
        }
        if self.disable_extension_points {
            mask |= 1u64 << 32;
        }
        if self.prohibit_dynamic_code {
            mask |= 1u64 << 36;
        }
        if self.block_non_microsoft_binaries {
            mask |= 1u64 << 44;
        }
        if self.no_remote_images {
            mask |= 1u64 << 52;
        }
        if self.no_low_label_images {
            mask |= 1u64 << 56;
        }
        if self.prefer_system32_images {
            mask |= 1u64 << 60;
        }
        mask
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MitigationStatus {
    pub prohibit_dynamic_code: bool,
    pub strict_handle_checks: bool,
    pub disable_extension_points: bool,
    pub no_remote_images: bool,
    pub no_low_label_images: bool,
    pub prefer_system32_images: bool,
    pub no_child_process_creation: bool,
    pub block_non_microsoft_binaries: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NamespaceConfig {
    pub user: bool,
    pub net: bool,
    pub ipc: bool,
    pub fallback_if_unsupported: bool,
}

impl NamespaceConfig {
    pub const fn renderer_default() -> Self {
        Self {
            user: true,
            net: true,
            ipc: true,
            fallback_if_unsupported: true,
        }
    }

    pub const fn unshare_flags(self) -> i32 {
        let mut flags = 0;
        if self.user {
            flags |= CLONE_NEWUSER;
        }
        if self.net {
            flags |= CLONE_NEWNET;
        }
        if self.ipc {
            flags |= CLONE_NEWIPC;
        }
        flags
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamespaceCapabilities {
    pub user_net_ipc: bool,
    pub detail: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RestrictedTokenConfig {
    pub disable_max_privilege: bool,
    pub sandbox_inert: bool,
    pub lua_token: bool,
    pub write_restricted: bool,
    pub restrict_to_restricted_code_sid: bool,
    pub low_integrity: bool,
}

impl RestrictedTokenConfig {
    pub const fn renderer_default() -> Self {
        Self {
            disable_max_privilege: true,
            sandbox_inert: false,
            lua_token: true,
            write_restricted: false,
            restrict_to_restricted_code_sid: true,
            low_integrity: true,
        }
    }

    // strips privileges, turns admin sids deny-only, and lowers integrity to low without
    // requiring a restricted-code acl on the executable path
    pub const fn low_integrity_worker() -> Self {
        Self {
            disable_max_privilege: true,
            sandbox_inert: false,
            lua_token: true,
            write_restricted: false,
            restrict_to_restricted_code_sid: false,
            low_integrity: true,
        }
    }

    // initial spawn token for two-stage workers that link user32.dll: strips privileges and
    // admin sids at CreateProcessAsUserW, then lowers to low integrity post-init before page load
    pub const fn worker_initial_token() -> Self {
        Self {
            disable_max_privilege: true,
            sandbox_inert: false,
            lua_token: true,
            write_restricted: false,
            restrict_to_restricted_code_sid: false,
            low_integrity: false,
        }
    }

    pub const fn raw_flags(&self) -> u32 {
        let mut flags = 0;
        if self.disable_max_privilege {
            flags |= TOKEN_FLAG_DISABLE_MAX_PRIVILEGE;
        }
        if self.sandbox_inert {
            flags |= TOKEN_FLAG_SANDBOX_INERT;
        }
        if self.lua_token {
            flags |= TOKEN_FLAG_LUA_TOKEN;
        }
        if self.write_restricted {
            flags |= TOKEN_FLAG_WRITE_RESTRICTED;
        }
        flags
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResourceLimits {
    pub core_bytes: Option<u64>,
    pub max_open_files: Option<u64>,
    pub address_space_bytes: Option<u64>,
    pub max_processes: Option<u64>,
}

impl ResourceLimits {
    pub const fn renderer_default() -> Self {
        Self {
            core_bytes: Some(0),
            max_open_files: None,
            address_space_bytes: None,
            max_processes: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeccompArch {
    X86_64,
    Aarch64,
}

impl SeccompArch {
    pub const fn current() -> Option<Self> {
        #[cfg(target_arch = "x86_64")]
        {
            Some(Self::X86_64)
        }
        #[cfg(target_arch = "aarch64")]
        {
            Some(Self::Aarch64)
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            None
        }
    }

    pub const fn audit_arch(self) -> u32 {
        match self {
            Self::X86_64 => AUDIT_ARCH_X86_64,
            Self::Aarch64 => AUDIT_ARCH_AARCH64,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SeccompAction {
    KillProcess,
    KillThread,
    Trap,
    Errno(u16),
    Allow,
}

impl SeccompAction {
    pub const fn raw(self) -> u32 {
        match self {
            Self::KillProcess => SECCOMP_RET_KILL_PROCESS,
            Self::KillThread => SECCOMP_RET_KILL_THREAD,
            Self::Trap => SECCOMP_RET_TRAP,
            Self::Errno(code) => SECCOMP_RET_ERRNO | (code as u32),
            Self::Allow => SECCOMP_RET_ALLOW,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SockFilter {
    pub code: u16,
    pub jt: u8,
    pub jf: u8,
    pub k: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SockFprog {
    pub len: u16,
    pub filter: *const SockFilter,
}

const _: () = assert!(size_of::<SockFilter>() == 8);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<SockFprog>() == 16);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeccompFilter {
    arch: SeccompArch,
    default_action: SeccompAction,
    rules: BTreeMap<u32, SeccompAction>,
}

impl SeccompFilter {
    pub fn new(arch: SeccompArch, default_action: SeccompAction) -> Self {
        Self {
            arch,
            default_action,
            rules: BTreeMap::new(),
        }
    }

    pub fn for_current_arch(default_action: SeccompAction) -> Result<Self, SandboxError> {
        let arch = SeccompArch::current().ok_or_else(|| {
            SandboxError::new(
                "seccomp_arch",
                "unsupported target architecture for seccomp",
            )
        })?;
        Ok(Self::new(arch, default_action))
    }

    pub fn arch(&self) -> SeccompArch {
        self.arch
    }

    pub fn default_action(&self) -> SeccompAction {
        self.default_action
    }

    pub fn allow(mut self, syscall: u32) -> Self {
        self.rules.insert(syscall, SeccompAction::Allow);
        self
    }

    pub fn allow_many(mut self, syscalls: &[u32]) -> Self {
        for &syscall in syscalls {
            self.rules.insert(syscall, SeccompAction::Allow);
        }
        self
    }

    pub fn rule(mut self, syscall: u32, action: SeccompAction) -> Self {
        self.rules.insert(syscall, action);
        self
    }

    pub fn compile(&self) -> Result<Vec<SockFilter>, SandboxError> {
        // group rules by target action so each chunk shares a single return instruction while
        // keeping every bpf relative jump offset strictly within u8 bounds
        let mut by_action: BTreeMap<SeccompAction, Vec<u32>> = BTreeMap::new();
        for (&syscall, &action) in &self.rules {
            if action != self.default_action {
                by_action.entry(action).or_default().push(syscall);
            }
        }

        let mut program = Vec::with_capacity(self.rules.len() + 8);
        // validate seccomp_data.arch before inspecting syscall numbers
        program.push(SockFilter {
            code: BPF_LD | BPF_W | BPF_ABS,
            jt: 0,
            jf: 0,
            k: SECCOMP_DATA_ARCH_OFFSET,
        });
        program.push(SockFilter {
            code: BPF_JMP | BPF_JEQ | BPF_K,
            jt: 1,
            jf: 0,
            k: self.arch.audit_arch(),
        });
        program.push(SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_KILL_PROCESS,
        });
        program.push(SockFilter {
            code: BPF_LD | BPF_W | BPF_ABS,
            jt: 0,
            jf: 0,
            k: SECCOMP_DATA_NR_OFFSET,
        });

        for (action, syscalls) in by_action {
            for chunk in syscalls.chunks(254) {
                let len = chunk.len();
                for (index, &nr) in chunk.iter().enumerate() {
                    let is_last = index + 1 == len;
                    program.push(SockFilter {
                        code: BPF_JMP | BPF_JEQ | BPF_K,
                        jt: (len - 1 - index) as u8,
                        jf: u8::from(is_last),
                        k: nr,
                    });
                }
                program.push(SockFilter {
                    code: BPF_RET | BPF_K,
                    jt: 0,
                    jf: 0,
                    k: action.raw(),
                });
            }
        }

        program.push(SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: self.default_action.raw(),
        });

        if program.len() > BPF_MAXINSNS {
            return Err(SandboxError::new(
                "seccomp_compile",
                format!(
                    "filter program has {} instructions, exceeding BPF_MAXINSNS ({})",
                    program.len(),
                    BPF_MAXINSNS
                ),
            ));
        }
        Ok(program)
    }
}

// second-stage linux seccomp policy installed by a renderer worker after exec and ipc fd open;
// denies process spawning, tracing, io_uring, bpf, kexec, namespace/mount escapes, and raw sockets
pub fn renderer_seccomp_filter() -> Result<SeccompFilter, SandboxError> {
    const EPERM: u16 = 1;
    let arch = SeccompArch::current().ok_or_else(|| {
        SandboxError::new(
            "seccomp_arch",
            "unsupported target architecture for seccomp",
        )
    })?;
    let denied: &[u32] = match arch {
        SeccompArch::X86_64 => &[
            41,  // socket
            42,  // connect
            43,  // accept
            49,  // bind
            50,  // listen
            57,  // fork
            58,  // vfork
            59,  // execve
            101, // ptrace
            135, // personality
            155, // pivot_root
            161, // chroot
            165, // mount
            166, // umount2
            167, // swapon
            168, // swapoff
            169, // reboot
            175, // init_module
            176, // delete_module
            246, // kexec_load
            248, // add_key
            249, // request_key
            250, // keyctl
            272, // unshare
            288, // accept4
            298, // perf_event_open
            304, // open_by_handle_at
            308, // setns
            310, // process_vm_readv
            311, // process_vm_writev
            313, // finit_module
            320, // kexec_file_load
            321, // bpf
            322, // execveat
            323, // userfaultfd
            425, // io_uring_setup
            426, // io_uring_enter
            427, // io_uring_register
            428, // open_tree
            429, // move_mount
            430, // fsopen
            432, // fsmount
        ],
        SeccompArch::Aarch64 => &[
            39,  // umount2
            40,  // mount
            41,  // pivot_root
            51,  // chroot
            92,  // personality
            97,  // unshare
            104, // kexec_load
            105, // init_module
            106, // delete_module
            117, // ptrace
            142, // reboot
            198, // socket
            200, // bind
            201, // listen
            202, // accept
            203, // connect
            217, // add_key
            218, // request_key
            219, // keyctl
            221, // execve
            224, // swapon
            225, // swapoff
            241, // perf_event_open
            242, // accept4
            265, // open_by_handle_at
            268, // setns
            270, // process_vm_readv
            271, // process_vm_writev
            273, // finit_module
            280, // bpf
            281, // execveat
            282, // userfaultfd
            294, // kexec_file_load
            425, // io_uring_setup
            426, // io_uring_enter
            427, // io_uring_register
            428, // open_tree
            429, // move_mount
            430, // fsopen
            432, // fsmount
        ],
    };
    let mut filter = SeccompFilter::new(arch, SeccompAction::Allow);
    for &nr in denied {
        filter = filter.rule(nr, SeccompAction::Errno(EPERM));
    }
    Ok(filter)
}

#[cfg(target_os = "windows")]
fn parse_ipc_pair(read_raw: &str, write_raw: &str) -> Result<(usize, usize), SandboxError> {
    let parse = |text: &str, name: &str| -> Result<usize, SandboxError> {
        let val = text
            .parse::<usize>()
            .map_err(|_| SandboxError::new("open_ipc", format!("invalid {name} handle")))?;
        if val == 0 || val == usize::MAX {
            return Err(SandboxError::new("open_ipc", format!("null {name} handle")));
        }
        Ok(val)
    };
    let r = parse(read_raw, IPC_READ_ENV)?;
    let w = parse(write_raw, IPC_WRITE_ENV)?;
    if r == w {
        return Err(SandboxError::new(
            "open_ipc",
            "ipc read and write handles must be distinct",
        ));
    }
    Ok((r, w))
}

#[cfg(unix)]
fn parse_ipc_pair(read_raw: &str, write_raw: &str) -> Result<(i32, i32), SandboxError> {
    let parse = |text: &str, name: &str| -> Result<i32, SandboxError> {
        let fd = text
            .parse::<i32>()
            .map_err(|_| SandboxError::new("open_ipc", format!("invalid {name} fd")))?;
        if fd < 0 {
            return Err(SandboxError::new("open_ipc", format!("negative {name} fd")));
        }
        Ok(fd)
    };
    let r = parse(read_raw, IPC_READ_ENV)?;
    let w = parse(write_raw, IPC_WRITE_ENV)?;
    if r == w {
        return Err(SandboxError::new(
            "open_ipc",
            "ipc read and write fds must be distinct",
        ));
    }
    Ok((r, w))
}

// opens the inherited ipc pipe pair passed by SandboxedCommand::ipc_pipes(true) at most once
pub fn open_inherited_ipc() -> Result<(File, File), SandboxError> {
    use std::sync::atomic::{AtomicBool, Ordering};

    static IPC_TAKEN: AtomicBool = AtomicBool::new(false);

    let read_raw = std::env::var(IPC_READ_ENV)
        .map_err(|_| SandboxError::new("open_ipc", format!("{IPC_READ_ENV} is not set")))?;
    let write_raw = std::env::var(IPC_WRITE_ENV)
        .map_err(|_| SandboxError::new("open_ipc", format!("{IPC_WRITE_ENV} is not set")))?;
    let (r, w) = parse_ipc_pair(&read_raw, &write_raw)?;
    if IPC_TAKEN
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err(SandboxError::new(
            "open_ipc",
            "inherited ipc pipes were already opened",
        ));
    }

    #[cfg(target_os = "windows")]
    {
        use std::ffi::c_void;
        use std::os::windows::io::FromRawHandle;
        // safety: parent explicitly inherited these distinct anonymous pipe handles once via handle list
        Ok(unsafe {
            (
                File::from_raw_handle(r as *mut c_void),
                File::from_raw_handle(w as *mut c_void),
            )
        })
    }

    #[cfg(unix)]
    {
        use std::os::fd::FromRawFd;
        // safety: parent cleared fd_cloexec on these distinct anonymous pipe fds once for this child
        Ok(unsafe { (File::from_raw_fd(r), File::from_raw_fd(w)) })
    }
}

#[derive(Clone, Debug)]
pub struct SandboxedCommand {
    program: OsString,
    args: Vec<OsString>,
    envs: Vec<(OsString, OsString)>,
    clear_env: bool,
    ipc_pipes: bool,
    current_dir: Option<PathBuf>,
    job_limits: Option<JobLimits>,
    mitigations: Option<MitigationPolicy>,
    restricted_token: Option<RestrictedTokenConfig>,
    resource_limits: Option<ResourceLimits>,
    no_new_privs: bool,
    dumpable: Option<bool>,
    seccomp: Option<SeccompFilter>,
    namespaces: Option<NamespaceConfig>,
}

impl SandboxedCommand {
    pub fn new(program: impl Into<OsString>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            envs: Vec::new(),
            clear_env: false,
            ipc_pipes: false,
            current_dir: None,
            job_limits: None,
            mitigations: None,
            restricted_token: None,
            resource_limits: None,
            no_new_privs: false,
            dumpable: None,
            seccomp: None,
            namespaces: None,
        }
    }

    pub fn arg(&mut self, arg: impl Into<OsString>) -> &mut Self {
        self.args.push(arg.into());
        self
    }

    pub fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        for arg in args {
            self.args.push(arg.into());
        }
        self
    }

    pub fn env(&mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> &mut Self {
        self.envs.push((key.into(), value.into()));
        self
    }

    pub fn envs<I, K, V>(&mut self, vars: I) -> &mut Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<OsString>,
        V: Into<OsString>,
    {
        for (key, value) in vars {
            self.envs.push((key.into(), value.into()));
        }
        self
    }

    pub fn clear_env(&mut self, clear: bool) -> &mut Self {
        self.clear_env = clear;
        self
    }

    pub fn ipc_pipes(&mut self, enabled: bool) -> &mut Self {
        self.ipc_pipes = enabled;
        self
    }

    pub fn current_dir(&mut self, dir: impl Into<PathBuf>) -> &mut Self {
        self.current_dir = Some(dir.into());
        self
    }

    pub fn job_limits(&mut self, limits: JobLimits) -> &mut Self {
        self.job_limits = Some(limits);
        self
    }

    pub fn mitigations(&mut self, policy: MitigationPolicy) -> &mut Self {
        self.mitigations = Some(policy);
        self
    }

    pub fn restricted_token(&mut self, config: RestrictedTokenConfig) -> &mut Self {
        self.restricted_token = Some(config);
        self
    }

    pub fn resource_limits(&mut self, limits: ResourceLimits) -> &mut Self {
        self.resource_limits = Some(limits);
        self
    }

    pub fn no_new_privs(&mut self, enabled: bool) -> &mut Self {
        self.no_new_privs = enabled;
        self
    }

    // linux resets PR_SET_DUMPABLE to 1 on execve of non-setuid binaries so workers must also
    // call set_dumpable(false) after exec
    pub fn dumpable(&mut self, dumpable: bool) -> &mut Self {
        self.dumpable = Some(dumpable);
        self
    }

    pub fn seccomp(&mut self, filter: SeccompFilter) -> &mut Self {
        self.seccomp = Some(filter);
        self
    }

    pub fn namespaces(&mut self, config: NamespaceConfig) -> &mut Self {
        self.namespaces = Some(config);
        self
    }

    fn validate(&self) -> Result<(), SandboxError> {
        if self.program.is_empty() || os_str_contains_nul(&self.program) {
            return Err(SandboxError::new(
                "validate_args",
                "program path is empty or contains embedded NUL",
            ));
        }
        for arg in &self.args {
            if os_str_contains_nul(arg) {
                return Err(SandboxError::new(
                    "validate_args",
                    "command argument contains embedded NUL",
                ));
            }
        }
        if let Some(dir) = &self.current_dir
            && os_str_contains_nul(dir.as_os_str())
        {
            return Err(SandboxError::new(
                "validate_args",
                "current_dir contains embedded NUL",
            ));
        }
        for (key, value) in &self.envs {
            if key.is_empty() || os_str_contains_nul(key) || os_str_contains_eq(key) {
                return Err(SandboxError::new(
                    "validate_args",
                    "environment key is empty or contains NUL or '='",
                ));
            }
            if os_str_contains_nul(value) {
                return Err(SandboxError::new(
                    "validate_args",
                    "environment value contains embedded NUL",
                ));
            }
        }
        Ok(())
    }

    pub fn spawn(&self) -> Result<SandboxedChild, SandboxError> {
        self.validate()?;
        #[cfg(target_os = "windows")]
        {
            win::spawn_sandboxed(self)
        }
        #[cfg(target_os = "linux")]
        {
            linux::spawn_sandboxed(self)
        }
        #[cfg(target_os = "macos")]
        {
            macos::spawn_sandboxed(self)
        }
        #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
        {
            let mut cmd = std::process::Command::new(&self.program);
            cmd.args(&self.args);
            if self.clear_env {
                cmd.env_clear();
            }
            for (k, v) in &self.envs {
                cmd.env(k, v);
            }
            if let Some(dir) = &self.current_dir {
                cmd.current_dir(dir);
            }
            let child = cmd
                .spawn()
                .map_err(|error| SandboxError::new("spawn", error.to_string()))?;
            Ok(SandboxedChild { child, ipc: None })
        }
    }
}

#[cfg(all(test, target_os = "windows"))]
pub(crate) fn run_isolated_command_output(
    program: &std::ffi::OsStr,
    args: &[&std::ffi::OsStr],
    envs: &[(&std::ffi::OsStr, &std::ffi::OsStr)],
) -> Result<std::process::Output, SandboxError> {
    win::run_isolated_command_output(program, args, envs)
}

#[cfg(all(test, not(target_os = "windows")))]
pub(crate) fn run_isolated_command_output(
    program: &std::ffi::OsStr,
    args: &[&std::ffi::OsStr],
    envs: &[(&std::ffi::OsStr, &std::ffi::OsStr)],
) -> Result<std::process::Output, SandboxError> {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output()
        .map_err(|error| SandboxError::new("run_isolated_command_output", error.to_string()))
}

fn os_str_contains_nul(s: &std::ffi::OsStr) -> bool {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;
        s.encode_wide().any(|u| u == 0)
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        s.as_bytes().contains(&0)
    }
    #[cfg(not(any(target_os = "windows", unix)))]
    {
        s.to_string_lossy().contains('\0')
    }
}

fn os_str_contains_eq(s: &std::ffi::OsStr) -> bool {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;
        s.encode_wide().any(|u| u == b'=' as u16)
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        s.as_bytes().contains(&b'=')
    }
    #[cfg(not(any(target_os = "windows", unix)))]
    {
        s.to_string_lossy().contains('=')
    }
}

// encodes one argument using microsoft c runtime argv quoting rules
#[cfg(any(target_os = "windows", test))]
fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty()
        && !arg
            .chars()
            .any(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '"'))
    {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

#[cfg(target_os = "windows")]
fn build_windows_command_line(program: &std::ffi::OsStr, args: &[OsString]) -> String {
    let mut line = quote_windows_arg(&program.to_string_lossy());
    for arg in args {
        line.push(' ');
        line.push_str(&quote_windows_arg(&arg.to_string_lossy()));
    }
    line
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
pub struct SandboxedChild {
    child: std::process::Child,
    ipc: Option<(File, File)>,
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
impl SandboxedChild {
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    pub fn take_ipc(&mut self) -> Option<(File, File)> {
        self.ipc.take()
    }

    pub fn try_wait(&mut self) -> Result<Option<i32>, SandboxError> {
        let status = self
            .child
            .try_wait()
            .map_err(|error| SandboxError::new("try_wait", error.to_string()))?;
        Ok(status.map(|s| s.code().unwrap_or(-1)))
    }

    pub fn wait(&mut self) -> Result<i32, SandboxError> {
        let status = self
            .child
            .wait()
            .map_err(|error| SandboxError::new("wait", error.to_string()))?;
        Ok(status.code().unwrap_or(-1))
    }

    pub fn kill(&mut self) -> Result<(), SandboxError> {
        self.child
            .kill()
            .map_err(|error| SandboxError::new("kill", error.to_string()))
    }
}

#[cfg(target_os = "macos")]
#[path = "sandbox/macos.rs"]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::enter_renderer_sandbox;

#[cfg(target_os = "windows")]
mod win {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::sync::{Mutex, OnceLock};
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation,
        WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows::Win32::Security::{
        CREATE_RESTRICTED_TOKEN_FLAGS, CreateRestrictedToken, CreateWellKnownSid, GetLengthSid,
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, IsTokenRestricted, PSID,
        SECURITY_ATTRIBUTES, SID_AND_ATTRIBUTES, SetTokenInformation, TOKEN_ADJUST_DEFAULT,
        TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
        TokenIntegrityLevel, WinLowLabelSid, WinRestrictedCodeSid,
    };
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows::Win32::System::Pipes::CreatePipe;
    use windows::Win32::System::Threading::{
        CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, CreateProcessW,
        DETACHED_PROCESS, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
        GetCurrentProcess, GetExitCodeProcess, GetProcessMitigationPolicy, INFINITE,
        InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcessToken,
        PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY,
        PROCESS_INFORMATION, PROCESS_MITIGATION_POLICY, ProcessChildProcessPolicy,
        ProcessDynamicCodePolicy, ProcessExtensionPointDisablePolicy, ProcessImageLoadPolicy,
        ProcessSignaturePolicy, ProcessStrictHandleCheckPolicy, ResumeThread, STARTUPINFOEXW,
        SetProcessMitigationPolicy, TerminateProcess, UpdateProcThreadAttribute,
        WaitForSingleObject,
    };
    use windows::core::{PCWSTR, PWSTR, s, w};

    // serializes transient HANDLE_FLAG_INHERIT windows across CreateProcess calls in this process
    static SPAWN_INHERIT_LOCK: Mutex<()> = Mutex::new(());

    const PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY: usize = 0x0002_000E;
    const PROCESS_CREATION_CHILD_PROCESS_RESTRICTED: u32 = 1;

    const JOB_OBJECT_BASIC_UI_RESTRICTIONS_CLASS: i32 = 4;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
    const SECURITY_MAX_SID_SIZE: usize = 68;
    const SE_GROUP_INTEGRITY: u32 = 0x0000_0020;
    pub const SECURITY_MANDATORY_LOW_RID: u32 = 0x0000_1000;

    #[repr(C)]
    struct MandatoryLabelBuf {
        label: TOKEN_MANDATORY_LABEL,
        sid: [u32; SECURITY_MAX_SID_SIZE / 4],
    }

    fn set_token_low_integrity(token: HANDLE) -> Result<(), SandboxError> {
        let mut buf = MandatoryLabelBuf {
            label: TOKEN_MANDATORY_LABEL::default(),
            sid: [0u32; SECURITY_MAX_SID_SIZE / 4],
        };
        let mut label_len = size_of_val(&buf.sid) as u32;
        let psid = PSID(buf.sid.as_mut_ptr().cast());
        // safety: buf.sid is u32-aligned and sized to SECURITY_MAX_SID_SIZE
        unsafe { CreateWellKnownSid(WinLowLabelSid, None, Some(psid), &raw mut label_len) }
            .map_err(|error| {
                SandboxError::new("CreateWellKnownSid(low_label)", error.to_string())
            })?;
        buf.label.Label = SID_AND_ATTRIBUTES {
            Sid: psid,
            Attributes: SE_GROUP_INTEGRITY,
        };
        // safety: psid was populated by CreateWellKnownSid and sits contiguously inside buf
        let sid_len = unsafe { GetLengthSid(psid) } as usize;
        let total_len = (size_of::<TOKEN_MANDATORY_LABEL>() + sid_len) as u32;
        // safety: buf holds TOKEN_MANDATORY_LABEL followed immediately by sid bytes
        unsafe {
            SetTokenInformation(
                token,
                TokenIntegrityLevel,
                (&raw const buf).cast(),
                total_len,
            )
        }
        .map_err(|error| {
            SandboxError::new(
                "SetTokenInformation(TokenIntegrityLevel)",
                error.to_string(),
            )
        })
    }

    // irreversibly lowers the calling process's primary token to low mandatory integrity (0x1000)
    pub fn lower_current_process_integrity_to_low() -> Result<(), SandboxError> {
        let mut raw = HANDLE::default();
        // safety: current process pseudo-handle is valid and receives a new token handle
        unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_DEFAULT | TOKEN_QUERY,
                &raw mut raw,
            )
        }
        .map_err(|error| SandboxError::new("OpenProcessToken(current)", error.to_string()))?;
        let token = OwnedHandle(raw);
        set_token_low_integrity(token.0)?;
        let rid = query_token_integrity_rid(token.0)?;
        if rid != SECURITY_MANDATORY_LOW_RID {
            return Err(SandboxError::new(
                "SetTokenInformation(TokenIntegrityLevel)",
                format!(
                    "expected low integrity rid 0x{SECURITY_MANDATORY_LOW_RID:x}, got 0x{rid:x}"
                ),
            ));
        }
        Ok(())
    }

    fn query_token_integrity_rid(token: HANDLE) -> Result<u32, SandboxError> {
        let mut needed = 0u32;
        // safety: probes required buffer byte length for TokenIntegrityLevel
        let _ =
            unsafe { GetTokenInformation(token, TokenIntegrityLevel, None, 0, &raw mut needed) };
        if needed == 0 {
            return Err(last_win32_error("GetTokenInformation(TokenIntegrityLevel)"));
        }
        let words = (needed as usize).div_ceil(size_of::<u64>());
        let mut storage = vec![0u64; words];
        // safety: storage is 8-byte aligned and sized to at least `needed` bytes
        unsafe {
            GetTokenInformation(
                token,
                TokenIntegrityLevel,
                Some(storage.as_mut_ptr().cast()),
                (storage.len() * size_of::<u64>()) as u32,
                &raw mut needed,
            )
        }
        .map_err(|error| {
            SandboxError::new(
                "GetTokenInformation(TokenIntegrityLevel)",
                error.to_string(),
            )
        })?;
        // safety: kernel wrote a valid TOKEN_MANDATORY_LABEL with SID into storage
        let sid = unsafe {
            (*storage.as_ptr().cast::<TOKEN_MANDATORY_LABEL>())
                .Label
                .Sid
        };
        // safety: sid belongs to the token label buffer which stays live across the queries
        let count_ptr = unsafe { GetSidSubAuthorityCount(sid) };
        if count_ptr.is_null() {
            return Err(last_win32_error("GetSidSubAuthorityCount"));
        }
        // safety: count_ptr is non-null and points to the sub-authority count byte
        let count = unsafe { *count_ptr };
        if count == 0 {
            return Err(SandboxError::new(
                "GetSidSubAuthorityCount",
                "integrity sid has zero sub-authorities",
            ));
        }
        // safety: final sub-authority in a mandatory label sid holds the integrity rid
        let rid_ptr = unsafe { GetSidSubAuthority(sid, u32::from(count - 1)) };
        if rid_ptr.is_null() {
            return Err(last_win32_error("GetSidSubAuthority"));
        }
        // safety: rid_ptr points to the valid u32 sub-authority inside storage
        Ok(unsafe { *rid_ptr })
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct JobObjectBasicUiRestrictions {
        ui_restrictions_class: u32,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(size_of::<JobObjectBasicLimitInformation>() == 64);
        assert!(size_of::<IoCounters>() == 48);
        assert!(size_of::<JobObjectExtendedLimitInformation>() == 144);
        assert!(size_of::<JobObjectBasicUiRestrictions>() == 4);
    };

    type FarProc = unsafe extern "system" fn() -> isize;
    type CreateJobObjectWFn = unsafe extern "system" fn(*const c_void, *const u16) -> *mut c_void;
    type SetInformationJobObjectFn =
        unsafe extern "system" fn(*mut c_void, i32, *const c_void, u32) -> i32;
    type QueryInformationJobObjectFn =
        unsafe extern "system" fn(*mut c_void, i32, *mut c_void, u32, *mut u32) -> i32;
    type AssignProcessToJobObjectFn = unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32;
    type TerminateJobObjectFn = unsafe extern "system" fn(*mut c_void, u32) -> i32;

    struct JobObjectApi {
        create: CreateJobObjectWFn,
        set_info: SetInformationJobObjectFn,
        query_info: QueryInformationJobObjectFn,
        assign: AssignProcessToJobObjectFn,
        terminate: TerminateJobObjectFn,
    }

    fn job_api() -> Result<&'static JobObjectApi, SandboxError> {
        static API: OnceLock<Option<JobObjectApi>> = OnceLock::new();
        API.get_or_init(|| {
            // safety: kernel32.dll is permanently loaded in every windows process and each export
            // matches its documented jobapi2.h / winbase.h signature
            unsafe {
                let module = GetModuleHandleW(w!("kernel32.dll")).ok()?;
                let create = GetProcAddress(module, s!("CreateJobObjectW"))?;
                let set_info = GetProcAddress(module, s!("SetInformationJobObject"))?;
                let query_info = GetProcAddress(module, s!("QueryInformationJobObject"))?;
                let assign = GetProcAddress(module, s!("AssignProcessToJobObject"))?;
                let terminate = GetProcAddress(module, s!("TerminateJobObject"))?;
                Some(JobObjectApi {
                    create: std::mem::transmute::<FarProc, CreateJobObjectWFn>(create),
                    set_info: std::mem::transmute::<FarProc, SetInformationJobObjectFn>(set_info),
                    query_info: std::mem::transmute::<FarProc, QueryInformationJobObjectFn>(
                        query_info,
                    ),
                    assign: std::mem::transmute::<FarProc, AssignProcessToJobObjectFn>(assign),
                    terminate: std::mem::transmute::<FarProc, TerminateJobObjectFn>(terminate),
                })
            }
        })
        .as_ref()
        .ok_or_else(|| SandboxError::new("job_object_api", "kernel32 job object exports missing"))
    }

    fn last_win32_error(operation: &'static str) -> SandboxError {
        // safety: reads the current thread's win32 last-error slot
        let code = unsafe { GetLastError().0 };
        SandboxError::new(operation, format!("win32 error {code}"))
    }

    pub struct JobObject {
        handle: HANDLE,
    }

    // safety: windows kernel job handles are thread-safe kernel objects
    unsafe impl Send for JobObject {}
    unsafe impl Sync for JobObject {}

    impl JobObject {
        pub fn new() -> Result<Self, SandboxError> {
            let api = job_api()?;
            // safety: null security attributes and null name create an anonymous job object
            let raw = unsafe { (api.create)(std::ptr::null(), std::ptr::null()) };
            if raw.is_null() {
                return Err(last_win32_error("CreateJobObjectW"));
            }
            Ok(Self {
                handle: HANDLE(raw),
            })
        }

        pub fn with_limits(limits: &JobLimits) -> Result<Self, SandboxError> {
            let job = Self::new()?;
            job.set_limits(limits)?;
            Ok(job)
        }

        pub fn set_limits(&self, limits: &JobLimits) -> Result<(), SandboxError> {
            let api = job_api()?;
            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = limits.basic_limit_flags();
            if let Some(active) = limits.active_process_limit {
                info.basic_limit_information.active_process_limit = active;
            }
            if let Some(process_mem) = limits.process_memory_limit {
                info.process_memory_limit = process_mem;
            }
            if let Some(job_mem) = limits.job_memory_limit {
                info.job_memory_limit = job_mem;
            }
            // safety: info matches extended limit information abi and size
            let ok = unsafe {
                (api.set_info)(
                    self.handle.0,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    (&raw const info).cast(),
                    size_of::<JobObjectExtendedLimitInformation>() as u32,
                )
            };
            if ok == 0 {
                return Err(last_win32_error("SetInformationJobObject(extended_limits)"));
            }

            let ui = JobObjectBasicUiRestrictions {
                ui_restrictions_class: limits.ui_restrictions.raw_bits(),
            };
            // safety: ui matches basic ui restrictions abi and size
            let ok = unsafe {
                (api.set_info)(
                    self.handle.0,
                    JOB_OBJECT_BASIC_UI_RESTRICTIONS_CLASS,
                    (&raw const ui).cast(),
                    size_of::<JobObjectBasicUiRestrictions>() as u32,
                )
            };
            if ok == 0 {
                return Err(last_win32_error("SetInformationJobObject(ui_restrictions)"));
            }
            Ok(())
        }

        pub fn query_limits(&self) -> Result<JobLimits, SandboxError> {
            let api = job_api()?;
            let mut info = JobObjectExtendedLimitInformation::default();
            let mut returned = 0u32;
            // safety: info buffer matches extended limit information abi and size
            let ok = unsafe {
                (api.query_info)(
                    self.handle.0,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    (&raw mut info).cast(),
                    size_of::<JobObjectExtendedLimitInformation>() as u32,
                    &raw mut returned,
                )
            };
            if ok == 0 {
                return Err(last_win32_error(
                    "QueryInformationJobObject(extended_limits)",
                ));
            }

            let mut ui = JobObjectBasicUiRestrictions::default();
            let mut ui_returned = 0u32;
            // safety: ui buffer matches basic ui restrictions abi and size
            let ok = unsafe {
                (api.query_info)(
                    self.handle.0,
                    JOB_OBJECT_BASIC_UI_RESTRICTIONS_CLASS,
                    (&raw mut ui).cast(),
                    size_of::<JobObjectBasicUiRestrictions>() as u32,
                    &raw mut ui_returned,
                )
            };
            if ok == 0 {
                return Err(last_win32_error(
                    "QueryInformationJobObject(ui_restrictions)",
                ));
            }

            let flags = info.basic_limit_information.limit_flags;
            Ok(JobLimits {
                active_process_limit: (flags & JOB_OBJECT_LIMIT_ACTIVE_PROCESS != 0)
                    .then_some(info.basic_limit_information.active_process_limit),
                process_memory_limit: (flags & JOB_OBJECT_LIMIT_PROCESS_MEMORY != 0)
                    .then_some(info.process_memory_limit),
                job_memory_limit: (flags & JOB_OBJECT_LIMIT_JOB_MEMORY != 0)
                    .then_some(info.job_memory_limit),
                kill_on_close: flags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE != 0,
                die_on_unhandled_exception: flags & JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION
                    != 0,
                ui_restrictions: UiRestrictions::from_raw_bits(ui.ui_restrictions_class),
            })
        }

        pub fn assign_process(&self, process: HANDLE) -> Result<(), SandboxError> {
            let api = job_api()?;
            // safety: caller passes a valid windows process handle
            let ok = unsafe { (api.assign)(self.handle.0, process.0) };
            if ok == 0 {
                return Err(last_win32_error("AssignProcessToJobObject"));
            }
            Ok(())
        }

        pub fn assign_current_process(&self) -> Result<(), SandboxError> {
            // safety: current process pseudo-handle is valid for the calling process
            let current = unsafe { GetCurrentProcess() };
            self.assign_process(current)
        }

        pub fn terminate(&self, exit_code: u32) -> Result<(), SandboxError> {
            let api = job_api()?;
            // safety: self.handle is an owned open job object handle
            let ok = unsafe { (api.terminate)(self.handle.0, exit_code) };
            if ok == 0 {
                return Err(last_win32_error("TerminateJobObject"));
            }
            Ok(())
        }

        pub fn raw_handle(&self) -> HANDLE {
            self.handle
        }
    }

    impl Drop for JobObject {
        fn drop(&mut self) {
            if !self.handle.is_invalid() {
                // safety: handle was created by job creation and is owned solely by self
                let _ = unsafe { CloseHandle(self.handle) };
            }
        }
    }

    fn set_u32_mitigation(
        policy: PROCESS_MITIGATION_POLICY,
        flags: u32,
        name: &'static str,
    ) -> Result<(), SandboxError> {
        if flags == 0 {
            return Ok(());
        }
        // safety: every supported policy struct in winnt.h is a 4-byte dword flags union
        unsafe { SetProcessMitigationPolicy(policy, (&raw const flags).cast(), size_of::<u32>()) }
            .map_err(|error| SandboxError::new(name, error.to_string()))
    }

    fn get_u32_mitigation(
        process: HANDLE,
        policy: PROCESS_MITIGATION_POLICY,
        name: &'static str,
    ) -> Result<u32, SandboxError> {
        let mut flags = 0u32;
        // safety: flags buffer matches the 4-byte policy layout for these mitigation classes
        unsafe {
            GetProcessMitigationPolicy(process, policy, (&raw mut flags).cast(), size_of::<u32>())
        }
        .map_err(|error| SandboxError::new(name, error.to_string()))?;
        Ok(flags)
    }

    pub fn apply_process_mitigations(policy: &MitigationPolicy) -> Result<(), SandboxError> {
        set_u32_mitigation(
            ProcessDynamicCodePolicy,
            policy.dynamic_code_flags(),
            "SetProcessMitigationPolicy(dynamic_code)",
        )?;
        set_u32_mitigation(
            ProcessStrictHandleCheckPolicy,
            policy.strict_handle_flags(),
            "SetProcessMitigationPolicy(strict_handle_check)",
        )?;
        set_u32_mitigation(
            ProcessExtensionPointDisablePolicy,
            policy.extension_point_flags(),
            "SetProcessMitigationPolicy(extension_point_disable)",
        )?;
        set_u32_mitigation(
            ProcessImageLoadPolicy,
            policy.image_load_flags(),
            "SetProcessMitigationPolicy(image_load)",
        )?;
        set_u32_mitigation(
            ProcessChildProcessPolicy,
            policy.child_process_flags(),
            "SetProcessMitigationPolicy(child_process)",
        )?;
        set_u32_mitigation(
            ProcessSignaturePolicy,
            policy.signature_flags(),
            "SetProcessMitigationPolicy(signature)",
        )?;
        Ok(())
    }

    fn query_mitigations_for_handle(process: HANDLE) -> Result<MitigationStatus, SandboxError> {
        let dynamic = get_u32_mitigation(
            process,
            ProcessDynamicCodePolicy,
            "GetProcessMitigationPolicy(dynamic_code)",
        )?;
        let handles = get_u32_mitigation(
            process,
            ProcessStrictHandleCheckPolicy,
            "GetProcessMitigationPolicy(strict_handle_check)",
        )?;
        let ext = get_u32_mitigation(
            process,
            ProcessExtensionPointDisablePolicy,
            "GetProcessMitigationPolicy(extension_point_disable)",
        )?;
        let image = get_u32_mitigation(
            process,
            ProcessImageLoadPolicy,
            "GetProcessMitigationPolicy(image_load)",
        )?;
        let child = get_u32_mitigation(
            process,
            ProcessChildProcessPolicy,
            "GetProcessMitigationPolicy(child_process)",
        )?;
        let signature = get_u32_mitigation(
            process,
            ProcessSignaturePolicy,
            "GetProcessMitigationPolicy(signature)",
        )?;
        Ok(MitigationStatus {
            prohibit_dynamic_code: dynamic & MITIGATION_PROHIBIT_DYNAMIC_CODE != 0,
            strict_handle_checks: handles & MITIGATION_STRICT_HANDLE_RAISE != 0,
            disable_extension_points: ext & MITIGATION_DISABLE_EXTENSION_POINTS != 0,
            no_remote_images: image & MITIGATION_NO_REMOTE_IMAGES != 0,
            no_low_label_images: image & MITIGATION_NO_LOW_LABEL_IMAGES != 0,
            prefer_system32_images: image & MITIGATION_PREFER_SYSTEM32_IMAGES != 0,
            no_child_process_creation: child & MITIGATION_NO_CHILD_PROCESS_CREATION != 0,
            block_non_microsoft_binaries: signature & MITIGATION_MICROSOFT_SIGNED_ONLY != 0,
        })
    }

    pub fn query_process_mitigations() -> Result<MitigationStatus, SandboxError> {
        // safety: current process pseudo-handle is valid for the calling process
        let process = unsafe { GetCurrentProcess() };
        query_mitigations_for_handle(process)
    }

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // safety: wrapper exclusively owns the handle passed at construction
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }

    pub struct RestrictedToken {
        handle: HANDLE,
    }

    // safety: windows access token handles are thread-safe kernel objects
    unsafe impl Send for RestrictedToken {}
    unsafe impl Sync for RestrictedToken {}

    impl RestrictedToken {
        pub fn from_current_process(config: &RestrictedTokenConfig) -> Result<Self, SandboxError> {
            let mut raw_token = HANDLE::default();
            // safety: current process pseudo-handle is valid and receives a new handle
            unsafe {
                OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_ASSIGN_PRIMARY | TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ADJUST_DEFAULT,
                    &raw mut raw_token,
                )
            }
            .map_err(|error| SandboxError::new("OpenProcessToken", error.to_string()))?;
            let source = OwnedHandle(raw_token);

            // align sid storage on u32 as required for windows sid structs
            let mut sid_storage = [0u32; SECURITY_MAX_SID_SIZE / 4];
            let mut restricting = [SID_AND_ATTRIBUTES::default(); 1];
            let restricting_slice = if config.restrict_to_restricted_code_sid {
                let mut sid_len = size_of_val(&sid_storage) as u32;
                let psid = PSID(sid_storage.as_mut_ptr().cast());
                // safety: sid_storage is aligned and sized to the maximum sid byte length
                unsafe {
                    CreateWellKnownSid(WinRestrictedCodeSid, None, Some(psid), &raw mut sid_len)
                }
                .map_err(|error| SandboxError::new("CreateWellKnownSid", error.to_string()))?;
                restricting[0] = SID_AND_ATTRIBUTES {
                    Sid: psid,
                    Attributes: 0,
                };
                Some(&restricting[..])
            } else {
                None
            };

            let mut restricted = HANDLE::default();
            // safety: source handle has duplicate access and sid_storage lives across the call
            unsafe {
                CreateRestrictedToken(
                    source.0,
                    CREATE_RESTRICTED_TOKEN_FLAGS(config.raw_flags()),
                    None,
                    None,
                    restricting_slice,
                    &raw mut restricted,
                )
            }
            .map_err(|error| SandboxError::new("CreateRestrictedToken", error.to_string()))?;

            let token = Self { handle: restricted };

            if config.low_integrity {
                set_token_low_integrity(token.handle)?;
            }

            Ok(token)
        }

        pub fn is_restricted(&self) -> bool {
            // safety: self.handle is an owned open token handle
            unsafe { IsTokenRestricted(self.handle) }.is_ok()
        }

        pub fn integrity_rid(&self) -> Result<u32, SandboxError> {
            query_token_integrity_rid(self.handle)
        }

        pub fn raw_handle(&self) -> HANDLE {
            self.handle
        }
    }

    impl Drop for RestrictedToken {
        fn drop(&mut self) {
            if !self.handle.is_invalid() {
                // safety: handle was created as a restricted token and is owned solely by self
                let _ = unsafe { CloseHandle(self.handle) };
            }
        }
    }

    struct ProcThreadAttrList {
        _storage: Vec<u64>,
        ptr: LPPROC_THREAD_ATTRIBUTE_LIST,
    }

    impl ProcThreadAttrList {
        fn new(attribute_count: u32) -> Result<Self, SandboxError> {
            let mut size = 0usize;
            // safety: first call queries the required byte length for the attribute list
            let _ = unsafe {
                InitializeProcThreadAttributeList(None, attribute_count, Some(0), &raw mut size)
            };
            if size == 0 {
                return Err(last_win32_error("InitializeProcThreadAttributeList(size)"));
            }
            let words = size.div_ceil(size_of::<u64>());
            let mut storage = vec![0u64; words];
            let ptr = LPPROC_THREAD_ATTRIBUTE_LIST(storage.as_mut_ptr().cast());
            // safety: storage is 8-byte aligned and at least `size` bytes long
            unsafe {
                InitializeProcThreadAttributeList(
                    Some(ptr),
                    attribute_count,
                    Some(0),
                    &raw mut size,
                )
            }
            .map_err(|error| {
                SandboxError::new("InitializeProcThreadAttributeList", error.to_string())
            })?;
            Ok(Self {
                _storage: storage,
                ptr,
            })
        }

        unsafe fn update(
            &self,
            attribute: usize,
            value: *const c_void,
            size: usize,
        ) -> Result<(), SandboxError> {
            // safety: caller guarantees value outlives the attribute list and matches attribute size
            unsafe {
                UpdateProcThreadAttribute(self.ptr, 0, attribute, Some(value), size, None, None)
            }
            .map_err(|error| SandboxError::new("UpdateProcThreadAttribute", error.to_string()))
        }
    }

    impl Drop for ProcThreadAttrList {
        fn drop(&mut self) {
            // safety: ptr was initialized as a proc thread attribute list and outlives uses
            unsafe { DeleteProcThreadAttributeList(self.ptr) };
        }
    }

    pub struct SandboxedChild {
        pid: u32,
        process: OwnedHandle,
        job: Option<JobObject>,
        ipc: Option<(File, File)>,
    }

    // safety: process, job, and file handles are thread-safe windows kernel objects
    unsafe impl Send for SandboxedChild {}

    impl SandboxedChild {
        pub fn id(&self) -> u32 {
            self.pid
        }

        pub fn job(&self) -> Option<&JobObject> {
            self.job.as_ref()
        }

        pub fn take_ipc(&mut self) -> Option<(File, File)> {
            self.ipc.take()
        }

        pub fn query_mitigations(&self) -> Result<MitigationStatus, SandboxError> {
            query_mitigations_for_handle(self.process.0)
        }

        pub fn integrity_rid(&self) -> Result<u32, SandboxError> {
            let mut raw = HANDLE::default();
            // safety: self.process.0 is an owned process handle with query access
            unsafe { OpenProcessToken(self.process.0, TOKEN_QUERY, &raw mut raw) }
                .map_err(|error| SandboxError::new("OpenProcessToken(child)", error.to_string()))?;
            let token = OwnedHandle(raw);
            query_token_integrity_rid(token.0)
        }

        pub fn try_wait(&mut self) -> Result<Option<i32>, SandboxError> {
            // safety: self.process.0 is an owned open process handle
            let wait = unsafe { WaitForSingleObject(self.process.0, 0) };
            if wait == WAIT_TIMEOUT {
                return Ok(None);
            }
            if wait != WAIT_OBJECT_0 {
                return Err(last_win32_error("WaitForSingleObject"));
            }
            let mut code = 0u32;
            // safety: process has exited and code receives the exit status
            unsafe { GetExitCodeProcess(self.process.0, &raw mut code) }
                .map_err(|error| SandboxError::new("GetExitCodeProcess", error.to_string()))?;
            Ok(Some(code as i32))
        }

        pub fn wait(&mut self) -> Result<i32, SandboxError> {
            // safety: self.process.0 is an owned open process handle
            let wait = unsafe { WaitForSingleObject(self.process.0, INFINITE) };
            if wait != WAIT_OBJECT_0 {
                return Err(last_win32_error("WaitForSingleObject"));
            }
            let mut code = 0u32;
            // safety: process has exited and code receives the exit status
            unsafe { GetExitCodeProcess(self.process.0, &raw mut code) }
                .map_err(|error| SandboxError::new("GetExitCodeProcess", error.to_string()))?;
            Ok(code as i32)
        }

        pub fn kill(&mut self) -> Result<(), SandboxError> {
            // safety: self.process.0 is an owned open process handle
            unsafe { TerminateProcess(self.process.0, 1) }
                .map_err(|error| SandboxError::new("TerminateProcess", error.to_string()))
        }
    }

    fn to_wide_null(text: &std::ffi::OsStr) -> Vec<u16> {
        text.encode_wide().chain(std::iter::once(0)).collect()
    }

    fn create_anonymous_pipe() -> Result<(OwnedHandle, OwnedHandle), SandboxError> {
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: false.into(),
        };
        let mut read = HANDLE::default();
        let mut write = HANDLE::default();
        // safety: sa describes non-inheritable anonymous pipe handles and out pointers stay live
        unsafe { CreatePipe(&raw mut read, &raw mut write, Some(&raw const sa), 0) }
            .map_err(|error| SandboxError::new("CreatePipe", error.to_string()))?;
        Ok((OwnedHandle(read), OwnedHandle(write)))
    }

    fn mark_inheritable(handle: HANDLE) -> Result<(), SandboxError> {
        // safety: handle is a valid open pipe handle owned by this process
        unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT) }
            .map_err(|error| SandboxError::new("SetHandleInformation", error.to_string()))
    }

    struct InheritFlagGuard<'a> {
        handles: &'a [HANDLE],
        armed: usize,
    }

    impl<'a> InheritFlagGuard<'a> {
        fn new(handles: &'a [HANDLE]) -> Result<Self, SandboxError> {
            let mut guard = Self { handles, armed: 0 };
            for &handle in handles {
                mark_inheritable(handle)?;
                guard.armed += 1;
            }
            Ok(guard)
        }
    }

    impl Drop for InheritFlagGuard<'_> {
        fn drop(&mut self) {
            for &handle in &self.handles[..self.armed] {
                // safety: clears global inherit bit before handles drop or spawn lock releases
                let _ = unsafe {
                    SetHandleInformation(handle, HANDLE_FLAG_INHERIT.0, Default::default())
                };
            }
        }
    }

    // retain only windows loader roots when stripping parent environment so user secrets never leak
    fn is_minimal_windows_env_key(key: &std::ffi::OsStr) -> bool {
        let lower = key.to_string_lossy().to_ascii_lowercase();
        matches!(lower.as_str(), "systemroot" | "windir" | "systemdrive")
    }

    fn build_windows_env_block(clear_env: bool, extra: &[(OsString, OsString)]) -> Vec<u16> {
        let mut entries: Vec<(OsString, OsString)> = if clear_env {
            std::env::vars_os()
                .filter(|(k, _)| is_minimal_windows_env_key(k))
                .collect()
        } else {
            std::env::vars_os().collect()
        };
        for (key, value) in extra {
            let key_lower = key.to_string_lossy().to_ascii_lowercase();
            entries.retain(|(existing, _)| {
                existing.to_string_lossy().to_ascii_lowercase() != key_lower
            });
            entries.push((key.clone(), value.clone()));
        }
        entries.sort_by(|a, b| {
            let a_str = a.0.to_string_lossy();
            let b_str = b.0.to_string_lossy();
            // hidden per-drive variables starting with '=' must precede normal keys on windows
            (!a_str.starts_with('='), a_str.to_ascii_lowercase())
                .cmp(&(!b_str.starts_with('='), b_str.to_ascii_lowercase()))
        });
        let mut block = Vec::new();
        for (key, value) in entries {
            block.extend(key.encode_wide());
            block.push(b'=' as u16);
            block.extend(value.encode_wide());
            block.push(0);
        }
        if block.is_empty() {
            block.push(0);
        }
        block.push(0);
        block
    }

    // pass explicit lpApplicationName for direct paths to avoid CreateProcess space-splitting search
    fn resolve_windows_application_name(program: &std::ffi::OsStr) -> Option<Vec<u16>> {
        let has_path_marker = program
            .encode_wide()
            .any(|unit| unit == b'\\' as u16 || unit == b'/' as u16 || unit == b':' as u16);
        if has_path_marker || std::path::Path::new(program).is_file() {
            Some(to_wide_null(program))
        } else {
            None
        }
    }

    pub(super) fn spawn_sandboxed(cmd: &SandboxedCommand) -> Result<SandboxedChild, SandboxError> {
        let wide_app = resolve_windows_application_name(&cmd.program);
        let command_line = build_windows_command_line(&cmd.program, &cmd.args);
        let mut wide_cmd: Vec<u16> = command_line
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let wide_dir = cmd
            .current_dir
            .as_ref()
            .map(|dir| to_wide_null(dir.as_os_str()));

        let mut extra_envs = cmd.envs.clone();
        // pipes start non-inheritable and stay closed to sibling CreateProcess calls until launch
        let mut child_pipe_handles: Vec<HANDLE> = Vec::new();
        let mut child_pipe_guards: Vec<OwnedHandle> = Vec::new();
        let mut host_pipes: Option<(OwnedHandle, OwnedHandle)> = None;
        if cmd.ipc_pipes {
            let (child_read, host_write) = create_anonymous_pipe()?;
            let (host_read, child_write) = create_anonymous_pipe()?;
            child_pipe_handles.push(child_read.0);
            child_pipe_handles.push(child_write.0);
            extra_envs.push((
                OsString::from(IPC_READ_ENV),
                OsString::from((child_read.0.0 as usize).to_string()),
            ));
            extra_envs.push((
                OsString::from(IPC_WRITE_ENV),
                OsString::from((child_write.0.0 as usize).to_string()),
            ));
            child_pipe_guards.push(child_read);
            child_pipe_guards.push(child_write);
            host_pipes = Some((host_read, host_write));
        }

        let env_block = (cmd.clear_env || !extra_envs.is_empty())
            .then(|| build_windows_env_block(cmd.clear_env, &extra_envs));

        let mitigation_mask = cmd
            .mitigations
            .map_or(0, |policy| policy.creation_mitigation_mask());
        let child_policy_val = PROCESS_CREATION_CHILD_PROCESS_RESTRICTED;
        let restrict_children = cmd
            .mitigations
            .is_some_and(|policy| policy.no_child_process_creation);

        let token = match &cmd.restricted_token {
            Some(cfg) => Some(RestrictedToken::from_current_process(cfg)?),
            None => None,
        };

        let attr_count = u32::from(mitigation_mask != 0)
            + u32::from(restrict_children)
            + u32::from(!child_pipe_handles.is_empty());

        // detached_process avoids spawning conhost.exe which child-process restriction blocks
        let mut flags = CREATE_SUSPENDED | EXTENDED_STARTUPINFO_PRESENT | DETACHED_PROCESS;
        if env_block.is_some() {
            flags |= CREATE_UNICODE_ENVIRONMENT;
        }
        let inherit_handles = !child_pipe_handles.is_empty();
        let env_ptr = env_block.as_ref().map(|buf| buf.as_ptr().cast::<c_void>());
        let app_ptr = wide_app
            .as_ref()
            .map_or(PCWSTR::null(), |buf| PCWSTR(buf.as_ptr()));
        let dir_ptr = wide_dir
            .as_ref()
            .map_or(PCWSTR::null(), |buf| PCWSTR(buf.as_ptr()));
        let mut info = PROCESS_INFORMATION::default();
        {
            let _inherit_lock = inherit_handles
                .then(|| SPAWN_INHERIT_LOCK.lock().unwrap_or_else(|e| e.into_inner()));
            // move child pipe ends into this locked scope so inherit clear + close finish before unlock
            let _child_guards = child_pipe_guards;
            let _inherit_guard = inherit_handles
                .then(|| InheritFlagGuard::new(&child_pipe_handles))
                .transpose()?;
            let attr_list = if attr_count > 0 {
                let list = ProcThreadAttrList::new(attr_count)?;
                if mitigation_mask != 0 {
                    // safety: mitigation_mask stays live on the stack until after process creation
                    unsafe {
                        list.update(
                            PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY as usize,
                            (&raw const mitigation_mask).cast(),
                            size_of::<u64>(),
                        )?;
                    }
                }
                if restrict_children {
                    // safety: child_policy_val stays live on the stack until after process creation
                    unsafe {
                        list.update(
                            PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY,
                            (&raw const child_policy_val).cast(),
                            size_of::<u32>(),
                        )?;
                    }
                }
                if inherit_handles {
                    // safety: child_pipe_handles stays live across process creation and limits
                    // handle inheritance strictly to the two ipc pipe handles
                    unsafe {
                        list.update(
                            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                            child_pipe_handles.as_ptr().cast(),
                            child_pipe_handles.len() * size_of::<HANDLE>(),
                        )?;
                    }
                }
                Some(list)
            } else {
                None
            };

            let mut startup = STARTUPINFOEXW::default();
            startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            if let Some(list) = &attr_list {
                startup.lpAttributeList = list.ptr;
            }

            // safety: wide_cmd is mutable null-terminated utf-16, startup.cb matches extended startupinfo,
            // and wide_app, attr_list, env_block, and handle list payloads stay live across the call
            let created = unsafe {
                if let Some(token) = &token {
                    CreateProcessAsUserW(
                        Some(token.raw_handle()),
                        app_ptr,
                        Some(PWSTR(wide_cmd.as_mut_ptr())),
                        None,
                        None,
                        inherit_handles,
                        flags,
                        env_ptr,
                        dir_ptr,
                        (&raw const startup).cast(),
                        &raw mut info,
                    )
                } else {
                    CreateProcessW(
                        app_ptr,
                        Some(PWSTR(wide_cmd.as_mut_ptr())),
                        None,
                        None,
                        inherit_handles,
                        flags,
                        env_ptr,
                        dir_ptr,
                        (&raw const startup).cast(),
                        &raw mut info,
                    )
                }
            };
            created.map_err(|error| SandboxError::new("CreateProcess", error.to_string()))?;
        }

        let process = OwnedHandle(info.hProcess);
        let thread = OwnedHandle(info.hThread);

        let job = if let Some(limits) = &cmd.job_limits {
            let job = match JobObject::with_limits(limits) {
                Ok(job) => job,
                Err(error) => {
                    // safety: kill suspended child so no orphan leaks on setup failure
                    let _ = unsafe { TerminateProcess(process.0, 1) };
                    return Err(error);
                }
            };
            if let Err(error) = job.assign_process(process.0) {
                // safety: kill suspended child if job assignment fails
                let _ = unsafe { TerminateProcess(process.0, 1) };
                return Err(error);
            }
            Some(job)
        } else {
            None
        };

        // safety: thread.0 is the suspended primary thread of the newly created process
        if unsafe { ResumeThread(thread.0) } == u32::MAX {
            let err = last_win32_error("ResumeThread");
            // safety: terminate child that failed to resume
            let _ = unsafe { TerminateProcess(process.0, 1) };
            return Err(err);
        }

        let ipc = host_pipes.map(|(host_read, host_write)| {
            let r = host_read.0.0;
            let w = host_write.0.0;
            std::mem::forget(host_read);
            std::mem::forget(host_write);
            // safety: transfers ownership of the valid host pipe handles to std::fs::File
            unsafe { (File::from_raw_handle(r), File::from_raw_handle(w)) }
        });

        Ok(SandboxedChild {
            pid: info.dwProcessId,
            process,
            job,
            ipc,
        })
    }

    #[cfg(test)]
    pub(super) fn run_isolated_command_output(
        program: &std::ffi::OsStr,
        args: &[&std::ffi::OsStr],
        envs: &[(&std::ffi::OsStr, &std::ffi::OsStr)],
    ) -> Result<std::process::Output, SandboxError> {
        use std::io::Read;
        use std::os::windows::process::ExitStatusExt;
        use windows::Win32::System::Threading::STARTF_USESTDHANDLES;
        let wide_app = resolve_windows_application_name(program);
        let args_os: Vec<OsString> = args.iter().map(|arg| (*arg).to_os_string()).collect();
        let command_line = build_windows_command_line(program, &args_os);
        let mut wide_cmd: Vec<u16> = command_line
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let extra_envs: Vec<(OsString, OsString)> = envs
            .iter()
            .map(|(k, v)| ((*k).to_os_string(), (*v).to_os_string()))
            .collect();
        let env_block =
            (!extra_envs.is_empty()).then(|| build_windows_env_block(false, &extra_envs));

        let (stdin_read, stdin_write) = create_anonymous_pipe()?;
        let (stdout_read, stdout_write) = create_anonymous_pipe()?;
        let (stderr_read, stderr_write) = create_anonymous_pipe()?;
        let child_handles = [stdin_read.0, stdout_write.0, stderr_write.0];

        let mut info = PROCESS_INFORMATION::default();
        {
            let _inherit_lock = SPAWN_INHERIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            // close parent copies of stdio child handles + stdin write before releasing lock
            let _child_guards = (stdin_read, stdin_write, stdout_write, stderr_write);
            let _inherit_guard = InheritFlagGuard::new(&child_handles)?;
            let attr_list = ProcThreadAttrList::new(1)?;
            // safety: child_handles stays live across CreateProcessW and restricts inherited
            // handles strictly to this command's own stdio pipes
            unsafe {
                attr_list.update(
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                    child_handles.as_ptr().cast(),
                    size_of_val(&child_handles),
                )?;
            }

            let mut startup = STARTUPINFOEXW::default();
            startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            startup.StartupInfo.hStdInput = child_handles[0];
            startup.StartupInfo.hStdOutput = child_handles[1];
            startup.StartupInfo.hStdError = child_handles[2];
            startup.lpAttributeList = attr_list.ptr;

            let mut flags = EXTENDED_STARTUPINFO_PRESENT;
            if env_block.is_some() {
                flags |= CREATE_UNICODE_ENVIRONMENT;
            }
            let app_ptr = wide_app
                .as_ref()
                .map_or(PCWSTR::null(), |buf| PCWSTR(buf.as_ptr()));
            let env_ptr = env_block.as_ref().map(|buf| buf.as_ptr().cast::<c_void>());
            // safety: wide_cmd is mutable null-terminated utf-16, startup.cb matches
            // extended startupinfo, and wide_app, attr_list, env_block, and handles stay live
            unsafe {
                CreateProcessW(
                    app_ptr,
                    Some(PWSTR(wide_cmd.as_mut_ptr())),
                    None,
                    None,
                    true,
                    flags,
                    env_ptr,
                    PCWSTR::null(),
                    (&raw const startup).cast(),
                    &raw mut info,
                )
            }
            .map_err(|error| SandboxError::new("CreateProcessW(isolated)", error.to_string()))?;
        }

        let process = OwnedHandle(info.hProcess);
        let _thread = OwnedHandle(info.hThread);

        let stdout_raw = stdout_read.0.0;
        let stderr_raw = stderr_read.0.0;
        std::mem::forget(stdout_read);
        std::mem::forget(stderr_read);
        // safety: parent owns both read ends after child/write handles closed above
        let mut stdout_file = unsafe { File::from_raw_handle(stdout_raw) };
        let mut stderr_file = unsafe { File::from_raw_handle(stderr_raw) };

        let (out_res, err_res) = std::thread::scope(|scope| {
            let stderr_thread = scope.spawn(move || {
                let mut buf = Vec::new();
                stderr_file.read_to_end(&mut buf).map(|_| buf)
            });
            let mut out_buf = Vec::new();
            let out_res = stdout_file.read_to_end(&mut out_buf).map(|_| out_buf);
            let err_res = stderr_thread
                .join()
                .unwrap_or_else(|_| Err(std::io::Error::other("stderr reader thread panicked")));
            (out_res, err_res)
        });

        // safety: process.0 is an owned process handle created above
        let wait = unsafe { WaitForSingleObject(process.0, INFINITE) };
        if wait != WAIT_OBJECT_0 {
            return Err(last_win32_error("WaitForSingleObject(isolated)"));
        }
        let mut code = 0u32;
        // safety: process has exited so code receives its exit status
        unsafe { GetExitCodeProcess(process.0, &raw mut code) }.map_err(|error| {
            SandboxError::new("GetExitCodeProcess(isolated)", error.to_string())
        })?;

        let stdout =
            out_res.map_err(|error| SandboxError::new("read(stdout)", error.to_string()))?;
        let stderr =
            err_res.map_err(|error| SandboxError::new("read(stderr)", error.to_string()))?;
        Ok(std::process::Output {
            status: std::process::ExitStatus::from_raw(code),
            stdout,
            stderr,
        })
    }
}

#[cfg(target_os = "windows")]
pub use win::{
    JobObject, RestrictedToken, SECURITY_MANDATORY_LOW_RID, SandboxedChild,
    apply_process_mitigations, lower_current_process_integrity_to_low, query_process_mitigations,
};

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::io;

    const PR_GET_DUMPABLE: i32 = 3;
    const PR_SET_DUMPABLE: i32 = 4;
    const PR_SET_SECCOMP: i32 = 22;
    const PR_SET_NO_NEW_PRIVS: i32 = 38;
    const PR_GET_NO_NEW_PRIVS: i32 = 39;

    const SECCOMP_MODE_FILTER: usize = 2;
    const SECCOMP_SET_MODE_FILTER: usize = 1;
    const SECCOMP_FILTER_FLAG_TSYNC: usize = 1;

    #[cfg(target_arch = "x86_64")]
    const SYS_SECCOMP: isize = 317;
    #[cfg(target_arch = "aarch64")]
    const SYS_SECCOMP: isize = 277;

    const RLIMIT_CORE: i32 = 4;
    const RLIMIT_NPROC: i32 = 6;
    const RLIMIT_NOFILE: i32 = 7;
    const RLIMIT_AS: i32 = 9;
    const RLIM_INFINITY: u64 = u64::MAX;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct RLimit {
        rlim_cur: u64,
        rlim_max: u64,
    }

    unsafe extern "C" {
        fn prctl(option: i32, ...) -> i32;
        fn syscall(number: isize, ...) -> isize;
        fn getrlimit(resource: i32, rlim: *mut RLimit) -> i32;
        fn setrlimit(resource: i32, rlim: *const RLimit) -> i32;
        fn pipe2(fds: *mut i32, flags: i32) -> i32;
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
        fn unshare(flags: i32) -> i32;
        fn fork() -> i32;
        fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
        fn _exit(status: i32) -> !;
    }

    const O_CLOEXEC: i32 = 0x80000;
    const F_SETFD: i32 = 2;

    fn namespace_error_allows_fallback(errno: i32) -> bool {
        // eperm, eacces, einval, enosys, eusers cover restricted/disabled user namespaces
        matches!(errno, 1 | 13 | 22 | 38 | 87)
    }

    // probes unprivileged user+net+ipc namespace support in a throwaway child so parent stays intact
    pub fn probe_user_namespaces() -> NamespaceCapabilities {
        // safety: fork isolates unshare to a throwaway child that immediately calls _exit
        let pid = unsafe { fork() };
        if pid < 0 {
            return NamespaceCapabilities {
                user_net_ipc: false,
                detail: Some(io::Error::last_os_error().to_string()),
            };
        }
        if pid == 0 {
            let flags = CLONE_NEWUSER | CLONE_NEWNET | CLONE_NEWIPC;
            // safety: unshare and _exit are async-signal-safe syscalls
            let rc = unsafe { unshare(flags) };
            let code = if rc == 0 {
                0
            } else {
                io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(1)
                    .clamp(1, 250)
            };
            unsafe { _exit(code) };
        }
        let mut status = 0i32;
        // safety: waitpid reaps the forked probe child
        if unsafe { waitpid(pid, &raw mut status, 0) } != pid {
            return NamespaceCapabilities {
                user_net_ipc: false,
                detail: Some(io::Error::last_os_error().to_string()),
            };
        }
        let exited = (status & 0x7f) == 0;
        let code = (status >> 8) & 0xff;
        if exited && code == 0 {
            NamespaceCapabilities {
                user_net_ipc: true,
                detail: None,
            }
        } else {
            let err = io::Error::from_raw_os_error(code);
            NamespaceCapabilities {
                user_net_ipc: false,
                detail: Some(err.to_string()),
            }
        }
    }

    fn os_error(operation: &'static str) -> SandboxError {
        SandboxError::new(operation, io::Error::last_os_error().to_string())
    }

    pub fn set_no_new_privs() -> Result<(), SandboxError> {
        // safety: no_new_privs prctl takes four trailing integer arguments (1, 0, 0, 0)
        let rc = unsafe { prctl(PR_SET_NO_NEW_PRIVS, 1usize, 0usize, 0usize, 0usize) };
        if rc != 0 {
            return Err(os_error("prctl(PR_SET_NO_NEW_PRIVS)"));
        }
        Ok(())
    }

    pub fn no_new_privs() -> Result<bool, SandboxError> {
        // safety: queries the calling thread's no_new_privs bit
        let rc = unsafe { prctl(PR_GET_NO_NEW_PRIVS, 0usize, 0usize, 0usize, 0usize) };
        if rc < 0 {
            return Err(os_error("prctl(PR_GET_NO_NEW_PRIVS)"));
        }
        Ok(rc == 1)
    }

    pub fn set_dumpable(dumpable: bool) -> Result<(), SandboxError> {
        // safety: dumpable prctl accepts 0 or 1 as its second argument
        let rc = unsafe {
            prctl(
                PR_SET_DUMPABLE,
                usize::from(dumpable),
                0usize,
                0usize,
                0usize,
            )
        };
        if rc != 0 {
            return Err(os_error("prctl(PR_SET_DUMPABLE)"));
        }
        Ok(())
    }

    pub fn is_dumpable() -> Result<bool, SandboxError> {
        // safety: returns the dumpable flag or -1 on error
        let rc = unsafe { prctl(PR_GET_DUMPABLE, 0usize, 0usize, 0usize, 0usize) };
        if rc < 0 {
            return Err(os_error("prctl(PR_GET_DUMPABLE)"));
        }
        Ok(rc != 0)
    }

    fn cap_rlimit(resource: i32, cap: u64, name: &'static str) -> Result<(), SandboxError> {
        let mut current = RLimit::default();
        // safety: current is a valid writable rlimit struct
        if unsafe { getrlimit(resource, &raw mut current) } != 0 {
            return Err(os_error(name));
        }
        let target = cap.min(current.rlim_max);
        let next = RLimit {
            rlim_cur: target.min(current.rlim_cur),
            rlim_max: target,
        };
        // safety: next only lowers or preserves rlim_max so unprivileged callers may apply it
        if unsafe { setrlimit(resource, &raw const next) } != 0 {
            return Err(os_error(name));
        }
        Ok(())
    }

    fn read_rlimit(resource: i32, name: &'static str) -> Result<Option<u64>, SandboxError> {
        let mut current = RLimit::default();
        // safety: current is a valid writable rlimit struct
        if unsafe { getrlimit(resource, &raw mut current) } != 0 {
            return Err(os_error(name));
        }
        Ok((current.rlim_cur != RLIM_INFINITY).then_some(current.rlim_cur))
    }

    pub fn apply_rlimits(limits: &ResourceLimits) -> Result<(), SandboxError> {
        if let Some(core) = limits.core_bytes {
            cap_rlimit(RLIMIT_CORE, core, "setrlimit(RLIMIT_CORE)")?;
        }
        if let Some(nofile) = limits.max_open_files {
            cap_rlimit(RLIMIT_NOFILE, nofile, "setrlimit(RLIMIT_NOFILE)")?;
        }
        if let Some(as_bytes) = limits.address_space_bytes {
            cap_rlimit(RLIMIT_AS, as_bytes, "setrlimit(RLIMIT_AS)")?;
        }
        if let Some(nproc) = limits.max_processes {
            cap_rlimit(RLIMIT_NPROC, nproc, "setrlimit(RLIMIT_NPROC)")?;
        }
        Ok(())
    }

    pub fn query_rlimits() -> Result<ResourceLimits, SandboxError> {
        Ok(ResourceLimits {
            core_bytes: read_rlimit(RLIMIT_CORE, "getrlimit(RLIMIT_CORE)")?,
            max_open_files: read_rlimit(RLIMIT_NOFILE, "getrlimit(RLIMIT_NOFILE)")?,
            address_space_bytes: read_rlimit(RLIMIT_AS, "getrlimit(RLIMIT_AS)")?,
            max_processes: read_rlimit(RLIMIT_NPROC, "getrlimit(RLIMIT_NPROC)")?,
        })
    }

    impl SeccompFilter {
        pub fn install(&self) -> Result<(), SandboxError> {
            self.install_with_tsync(false)
        }

        // atomically installs the filter on every thread in the process via seccomp TSYNC
        pub fn install_all_threads(&self) -> Result<(), SandboxError> {
            self.install_with_tsync(true)
        }

        fn install_with_tsync(&self, tsync: bool) -> Result<(), SandboxError> {
            let current = SeccompArch::current().ok_or_else(|| {
                SandboxError::new("seccomp_install", "unsupported target architecture")
            })?;
            if self.arch != current {
                return Err(SandboxError::new(
                    "seccomp_install",
                    "filter architecture does not match host architecture",
                ));
            }
            let instructions = self.compile()?;
            set_no_new_privs()?;
            let prog = SockFprog {
                len: instructions.len() as u16,
                filter: instructions.as_ptr(),
            };
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            if tsync {
                // safety: prog points to instructions which stays live for the duration of seccomp(2)
                let rc = unsafe {
                    syscall(
                        SYS_SECCOMP,
                        SECCOMP_SET_MODE_FILTER,
                        SECCOMP_FILTER_FLAG_TSYNC,
                        &raw const prog,
                    )
                };
                if rc == 0 {
                    return Ok(());
                }
                return Err(os_error("seccomp(SECCOMP_FILTER_FLAG_TSYNC)"));
            }
            let _ = tsync;
            // safety: prog points to instructions which stays live for the duration of prctl
            let rc = unsafe {
                prctl(
                    PR_SET_SECCOMP,
                    SECCOMP_MODE_FILTER,
                    (&raw const prog) as usize,
                    0usize,
                    0usize,
                )
            };
            if rc != 0 {
                return Err(os_error("prctl(PR_SET_SECCOMP)"));
            }
            Ok(())
        }
    }

    pub struct SandboxedChild {
        child: std::process::Child,
        ipc: Option<(File, File)>,
    }

    fn exit_status_code(status: std::process::ExitStatus) -> i32 {
        use std::os::unix::process::ExitStatusExt;
        status
            .code()
            .unwrap_or_else(|| status.signal().map_or(-1, |sig| -sig))
    }

    impl SandboxedChild {
        pub fn id(&self) -> u32 {
            self.child.id()
        }

        pub fn take_ipc(&mut self) -> Option<(File, File)> {
            self.ipc.take()
        }

        pub fn try_wait(&mut self) -> Result<Option<i32>, SandboxError> {
            let status = self
                .child
                .try_wait()
                .map_err(|error| SandboxError::new("try_wait", error.to_string()))?;
            Ok(status.map(exit_status_code))
        }

        pub fn wait(&mut self) -> Result<i32, SandboxError> {
            let status = self
                .child
                .wait()
                .map_err(|error| SandboxError::new("wait", error.to_string()))?;
            Ok(exit_status_code(status))
        }

        pub fn kill(&mut self) -> Result<(), SandboxError> {
            self.child
                .kill()
                .map_err(|error| SandboxError::new("kill", error.to_string()))
        }
    }

    fn create_cloexec_pipe() -> Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd), SandboxError> {
        use std::os::fd::FromRawFd;

        let mut fds = [-1i32; 2];
        // safety: pipe2 writes two valid cloexec file descriptors into fds on success
        if unsafe { pipe2(fds.as_mut_ptr(), O_CLOEXEC) } != 0 {
            return Err(os_error("pipe2"));
        }
        // safety: fds[0] and fds[1] are freshly opened pipe fds owned solely by us
        Ok(unsafe {
            (
                std::os::fd::OwnedFd::from_raw_fd(fds[0]),
                std::os::fd::OwnedFd::from_raw_fd(fds[1]),
            )
        })
    }

    fn cap_rlimit_raw(resource: i32, cap: u64) -> io::Result<()> {
        let mut current = RLimit::default();
        // safety: async-signal-safe getrlimit syscall into stack struct
        if unsafe { getrlimit(resource, &raw mut current) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let target = cap.min(current.rlim_max);
        let next = RLimit {
            rlim_cur: target.min(current.rlim_cur),
            rlim_max: target,
        };
        // safety: async-signal-safe setrlimit syscall lowering or preserving rlim_max
        if unsafe { setrlimit(resource, &raw const next) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn spawn_sandboxed(spec: &SandboxedCommand) -> Result<SandboxedChild, SandboxError> {
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;

        // compile seccomp bpf before fork so pre_exec performs zero heap allocations
        let compiled_seccomp = match &spec.seccomp {
            Some(filter) => {
                let current = SeccompArch::current().ok_or_else(|| {
                    SandboxError::new("seccomp_install", "unsupported target architecture")
                })?;
                if filter.arch() != current {
                    return Err(SandboxError::new(
                        "seccomp_install",
                        "filter architecture does not match host architecture",
                    ));
                }
                Some(filter.compile()?)
            }
            None => None,
        };

        let mut _child_fd_guards = Vec::new();
        let mut child_inherit_fds: Option<(i32, i32)> = None;
        let mut host_pipes: Option<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> = None;
        if spec.ipc_pipes {
            let (child_read, host_write) = create_cloexec_pipe()?;
            let (host_read, child_write) = create_cloexec_pipe()?;
            child_inherit_fds = Some((child_read.as_raw_fd(), child_write.as_raw_fd()));
            _child_fd_guards.push(child_read);
            _child_fd_guards.push(child_write);
            host_pipes = Some((host_read, host_write));
        }

        let rlimits = spec.resource_limits;
        let dumpable = spec.dumpable;
        let namespaces = spec.namespaces;
        let want_no_new_privs = spec.no_new_privs || compiled_seccomp.is_some();

        let mut command = std::process::Command::new(&spec.program);
        command.args(&spec.args);
        if spec.clear_env {
            command.env_clear();
        }
        for (k, v) in &spec.envs {
            command.env(k, v);
        }
        if let Some((r_fd, w_fd)) = child_inherit_fds {
            command.env(IPC_READ_ENV, r_fd.to_string());
            command.env(IPC_WRITE_ENV, w_fd.to_string());
        }
        if let Some(dir) = &spec.current_dir {
            command.current_dir(dir);
        }
        // safety: closure invokes only async-signal-safe fcntl, unshare, prctl, and
        // getrlimit/setrlimit syscalls with no heap allocations or locks after fork
        unsafe {
            command.pre_exec(move || {
                if let Some((r_fd, w_fd)) = child_inherit_fds
                    && (fcntl(r_fd, F_SETFD, 0) != 0 || fcntl(w_fd, F_SETFD, 0) != 0)
                {
                    return Err(io::Error::last_os_error());
                }
                if let Some(ns) = namespaces {
                    let flags = ns.unshare_flags();
                    if flags != 0 && unshare(flags) != 0 {
                        let err = io::Error::last_os_error();
                        let allow_fallback = ns.fallback_if_unsupported
                            && err
                                .raw_os_error()
                                .is_some_and(namespace_error_allows_fallback);
                        if !allow_fallback {
                            return Err(err);
                        }
                    }
                }
                if let Some(flag) = dumpable {
                    let rc = prctl(PR_SET_DUMPABLE, usize::from(flag), 0usize, 0usize, 0usize);
                    if rc != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                if let Some(limits) = rlimits {
                    if let Some(core) = limits.core_bytes {
                        cap_rlimit_raw(RLIMIT_CORE, core)?;
                    }
                    if let Some(nofile) = limits.max_open_files {
                        cap_rlimit_raw(RLIMIT_NOFILE, nofile)?;
                    }
                    if let Some(as_bytes) = limits.address_space_bytes {
                        cap_rlimit_raw(RLIMIT_AS, as_bytes)?;
                    }
                    if let Some(nproc) = limits.max_processes {
                        cap_rlimit_raw(RLIMIT_NPROC, nproc)?;
                    }
                }
                if want_no_new_privs {
                    let rc = prctl(PR_SET_NO_NEW_PRIVS, 1usize, 0usize, 0usize, 0usize);
                    if rc != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                if let Some(instructions) = &compiled_seccomp {
                    let prog = SockFprog {
                        len: instructions.len() as u16,
                        filter: instructions.as_ptr(),
                    };
                    let rc = prctl(
                        PR_SET_SECCOMP,
                        SECCOMP_MODE_FILTER,
                        (&raw const prog) as usize,
                        0usize,
                        0usize,
                    );
                    if rc != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let child = command
            .spawn()
            .map_err(|error| SandboxError::new("spawn", error.to_string()))?;
        // close parent's copies of child pipe ends so child crash yields immediate eof
        drop(_child_fd_guards);
        let ipc = host_pipes
            .map(|(host_read, host_write)| (File::from(host_read), File::from(host_write)));
        Ok(SandboxedChild { child, ipc })
    }
}

#[cfg(target_os = "linux")]
pub use linux::{
    SandboxedChild, apply_rlimits, is_dumpable, no_new_privs, probe_user_namespaces, query_rlimits,
    set_dumpable, set_no_new_privs,
};

#[cfg(test)]
mod tests {
    use super::*;

    // minimal classic bpf evaluator matching linux kernel seccomp_data evaluation
    fn eval_bpf(program: &[SockFilter], arch: u32, nr: u32) -> u32 {
        let mut pc = 0usize;
        let mut acc = 0u32;
        loop {
            let insn = program[pc];
            match insn.code {
                c if c == BPF_LD | BPF_W | BPF_ABS => {
                    acc = match insn.k {
                        SECCOMP_DATA_NR_OFFSET => nr,
                        SECCOMP_DATA_ARCH_OFFSET => arch,
                        other => panic!("unexpected seccomp_data offset {other}"),
                    };
                    pc += 1;
                }
                c if c == BPF_JMP | BPF_JEQ | BPF_K => {
                    let jump = if acc == insn.k { insn.jt } else { insn.jf };
                    pc += 1 + usize::from(jump);
                }
                c if c == BPF_RET | BPF_K => return insn.k,
                other => panic!("unexpected bpf opcode 0x{other:x}"),
            }
        }
    }

    #[test]
    fn job_limits_and_ui_restrictions_roundtrip_bits() {
        let ui = UiRestrictions::renderer_default();
        assert_eq!(ui.raw_bits(), 0xFF);
        assert_eq!(UiRestrictions::from_raw_bits(ui.raw_bits()), ui);

        let partial = UiRestrictions {
            handles: true,
            read_clipboard: true,
            desktop: true,
            ..UiRestrictions::default()
        };
        assert_eq!(UiRestrictions::from_raw_bits(partial.raw_bits()), partial);

        let limits = JobLimits::renderer_default();
        assert_eq!(
            limits.basic_limit_flags(),
            JOB_OBJECT_LIMIT_ACTIVE_PROCESS
                | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
                | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION
        );
    }

    #[test]
    fn mitigation_policy_preserves_jit_when_requested() {
        let with_jit = MitigationPolicy::renderer_default(true);
        assert_eq!(with_jit.dynamic_code_flags(), 0);
        assert_eq!(
            with_jit.strict_handle_flags(),
            MITIGATION_STRICT_HANDLE_RAISE | MITIGATION_STRICT_HANDLE_PERMANENT
        );
        assert_eq!(
            with_jit.extension_point_flags(),
            MITIGATION_DISABLE_EXTENSION_POINTS
        );
        assert_eq!(
            with_jit.image_load_flags(),
            MITIGATION_NO_REMOTE_IMAGES
                | MITIGATION_NO_LOW_LABEL_IMAGES
                | MITIGATION_PREFER_SYSTEM32_IMAGES
        );
        assert_eq!(
            with_jit.child_process_flags(),
            MITIGATION_NO_CHILD_PROCESS_CREATION
        );

        let no_jit = MitigationPolicy::renderer_default(false);
        assert_eq!(
            no_jit.dynamic_code_flags(),
            MITIGATION_PROHIBIT_DYNAMIC_CODE
        );
    }

    #[test]
    fn seccomp_filter_bytecode_enforces_arch_allowlist_and_overrides() {
        let filter = SeccompFilter::new(SeccompArch::X86_64, SeccompAction::KillProcess)
            .allow_many(&[0, 1, 60, 231])
            .rule(63, SeccompAction::Errno(1))
            .rule(39, SeccompAction::Trap);
        let program = filter.compile().expect("filter should compile");

        // wrong architecture always kills immediately regardless of syscall number
        assert_eq!(
            eval_bpf(&program, AUDIT_ARCH_AARCH64, 0),
            SeccompAction::KillProcess.raw()
        );
        assert_eq!(
            eval_bpf(&program, AUDIT_ARCH_AARCH64, 231),
            SeccompAction::KillProcess.raw()
        );

        for allowed in [0, 1, 60, 231] {
            assert_eq!(
                eval_bpf(&program, AUDIT_ARCH_X86_64, allowed),
                SeccompAction::Allow.raw()
            );
        }
        assert_eq!(
            eval_bpf(&program, AUDIT_ARCH_X86_64, 63),
            SeccompAction::Errno(1).raw()
        );
        assert_eq!(
            eval_bpf(&program, AUDIT_ARCH_X86_64, 39),
            SeccompAction::Trap.raw()
        );
        assert_eq!(
            eval_bpf(&program, AUDIT_ARCH_X86_64, 59),
            SeccompAction::KillProcess.raw()
        );
    }

    #[test]
    fn seccomp_filter_chunks_more_than_255_rules_without_jump_overflow() {
        let mut filter = SeccompFilter::new(SeccompArch::X86_64, SeccompAction::Errno(1));
        for nr in 0..320u32 {
            filter = filter.allow(nr);
        }
        let program = filter.compile().expect("large filter should compile");
        for nr in 0..320u32 {
            assert_eq!(
                eval_bpf(&program, AUDIT_ARCH_X86_64, nr),
                SeccompAction::Allow.raw(),
                "syscall {nr} should be allowed"
            );
        }
        assert_eq!(
            eval_bpf(&program, AUDIT_ARCH_X86_64, 320),
            SeccompAction::Errno(1).raw()
        );
    }

    #[test]
    fn seccomp_filter_rejects_programs_exceeding_bpf_maxinsns() {
        let mut filter = SeccompFilter::new(SeccompArch::X86_64, SeccompAction::KillProcess);
        for nr in 0..4200u32 {
            filter = filter.allow(nr);
        }
        let error = filter.compile().expect_err("oversized filter must error");
        assert_eq!(error.operation(), "seccomp_compile");
    }

    #[test]
    fn renderer_seccomp_filter_denies_modern_mount_keyring_and_personality() {
        let Some(arch) = SeccompArch::current() else {
            return;
        };
        let filter = renderer_seccomp_filter().expect("renderer filter");
        let program = filter.compile().expect("compiled renderer filter");
        let audit = arch.audit_arch();
        let eperm = SeccompAction::Errno(1).raw();
        let check_denied: &[u32] = match arch {
            SeccompArch::X86_64 => &[135, 248, 249, 250, 428, 429, 430, 432],
            SeccompArch::Aarch64 => &[92, 217, 218, 219, 428, 429, 430, 432],
        };
        for &nr in check_denied {
            assert_eq!(
                eval_bpf(&program, audit, nr),
                eperm,
                "syscall {nr} must return eperm"
            );
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_job_object_applies_and_queries_limits() {
        let limits = JobLimits {
            active_process_limit: Some(2),
            process_memory_limit: Some(128 * 1024 * 1024),
            job_memory_limit: Some(256 * 1024 * 1024),
            kill_on_close: true,
            die_on_unhandled_exception: true,
            ui_restrictions: UiRestrictions::renderer_default(),
        };
        let job = JobObject::with_limits(&limits).expect("job object should initialize");
        assert!(!job.raw_handle().is_invalid());
        let queried = job.query_limits().expect("job limits should query back");
        assert_eq!(queried, limits);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_process_mitigations_query_and_apply_safe_image_policy() {
        let before = query_process_mitigations().expect("mitigation query should succeed");
        // only apply non-destructive image load hardening on the shared test process so jit and
        // child-process tests elsewhere in the workspace stay unaffected
        let safe = MitigationPolicy {
            no_remote_images: true,
            prefer_system32_images: true,
            ..MitigationPolicy::default()
        };
        apply_process_mitigations(&safe).expect("image load mitigation should apply");
        let after = query_process_mitigations().expect("mitigation query should succeed");
        assert!(after.no_remote_images);
        assert!(after.prefer_system32_images);
        assert_eq!(after.prohibit_dynamic_code, before.prohibit_dynamic_code);
        assert_eq!(
            after.no_child_process_creation,
            before.no_child_process_creation
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_restricted_token_creates_and_reports_restricted_status() {
        let restricted =
            RestrictedToken::from_current_process(&RestrictedTokenConfig::renderer_default())
                .expect("restricted token should be created");
        assert!(!restricted.raw_handle().is_invalid());
        assert!(restricted.is_restricted());
        assert_eq!(
            restricted.integrity_rid().expect("query integrity rid"),
            SECURITY_MANDATORY_LOW_RID
        );

        let priv_only = RestrictedToken::from_current_process(&RestrictedTokenConfig {
            disable_max_privilege: true,
            restrict_to_restricted_code_sid: false,
            ..RestrictedTokenConfig::default()
        })
        .expect("privilege-stripped token should be created");
        assert!(!priv_only.raw_handle().is_invalid());
        // win32 restriction check reports presence of restricting sids only
        assert!(!priv_only.is_restricted());
        assert!(
            priv_only.integrity_rid().expect("query integrity rid") > SECURITY_MANDATORY_LOW_RID
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_child_process_enforces_no_new_privs_rlimits_and_seccomp_filter() {
        const EPERM: i32 = 1;
        #[cfg(target_arch = "x86_64")]
        const SYS_GETPID: u32 = 39;
        #[cfg(target_arch = "x86_64")]
        const SYS_UNAME: u32 = 63;
        #[cfg(target_arch = "x86_64")]
        const SYS_EXIT: u32 = 60;
        #[cfg(target_arch = "x86_64")]
        const SYS_EXIT_GROUP: u32 = 231;

        #[cfg(target_arch = "aarch64")]
        const SYS_GETPID: u32 = 172;
        #[cfg(target_arch = "aarch64")]
        const SYS_UNAME: u32 = 160;
        #[cfg(target_arch = "aarch64")]
        const SYS_EXIT: u32 = 93;
        #[cfg(target_arch = "aarch64")]
        const SYS_EXIT_GROUP: u32 = 94;

        unsafe extern "C" {
            fn fork() -> i32;
            fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
            fn syscall(number: isize, ...) -> isize;
            fn __errno_location() -> *mut i32;
        }

        // safety: fork isolates seccomp and prctl state mutations to a dedicated child process
        let pid = unsafe { fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            let exit_now = |code: isize| -> ! {
                // safety: exit_group is explicitly allowed by the child filter
                unsafe {
                    syscall(SYS_EXIT_GROUP as isize, code);
                }
                loop {
                    std::hint::spin_loop();
                }
            };

            if set_dumpable(false).is_err() || is_dumpable().unwrap_or(true) {
                exit_now(10);
            }
            if apply_rlimits(&ResourceLimits::renderer_default()).is_err() {
                exit_now(11);
            }
            match query_rlimits() {
                Ok(limits) if limits.core_bytes == Some(0) => {}
                _ => exit_now(12),
            }

            let filter = match SeccompFilter::for_current_arch(SeccompAction::Errno(EPERM as u16)) {
                Ok(f) => f.allow_many(&[SYS_GETPID, SYS_EXIT, SYS_EXIT_GROUP]),
                Err(_) => exit_now(13),
            };
            if filter.install().is_err() {
                exit_now(14);
            }
            // allowlist permits getpid
            // safety: getpid takes no arguments and is in the installed allowlist
            let child_pid = unsafe { syscall(SYS_GETPID as isize) };
            if child_pid <= 0 {
                exit_now(15);
            }
            // denied syscall must fail with eperm rather than reaching the kernel handler
            let mut uts = [0u8; 512];
            // safety: uname buffer is large enough for struct utsname even if allowed
            let rc = unsafe { syscall(SYS_UNAME as isize, uts.as_mut_ptr()) };
            // safety: __errno_location returns the calling thread's errno slot
            let err = unsafe { *__errno_location() };
            if rc != -1 || err != EPERM {
                exit_now(16);
            }
            exit_now(0);
        }

        let mut status = 0i32;
        // safety: waits on the child pid returned by fork
        let waited = unsafe { waitpid(pid, &raw mut status, 0) };
        assert_eq!(waited, pid);
        let exited = (status & 0x7f) == 0;
        let exit_code = (status >> 8) & 0xff;
        assert!(
            exited && exit_code == 0,
            "child sandbox check failed (status=0x{status:x}, code={exit_code})"
        );
    }

    #[test]
    fn windows_command_line_quoting_and_creation_mitigation_mask() {
        assert_eq!(quote_windows_arg("plain"), "plain");
        assert_eq!(quote_windows_arg("with space"), "\"with space\"");
        assert_eq!(quote_windows_arg(r#"a"b"#), r#""a\"b""#);
        assert_eq!(quote_windows_arg(r"C:\path\"), r"C:\path\");
        assert_eq!(quote_windows_arg(r"C:\my path\"), r#""C:\my path\\""#);

        let with_jit = MitigationPolicy::renderer_default(true).creation_mitigation_mask();
        assert_eq!(with_jit & (1u64 << 36), 0);
        assert_eq!(with_jit & (1u64 << 44), 0);
        assert_ne!(with_jit & (1u64 << 24), 0);
        assert_ne!(with_jit & (1u64 << 32), 0);
        assert_ne!(with_jit & (1u64 << 52), 0);
        assert_ne!(with_jit & (1u64 << 56), 0);
        assert_ne!(with_jit & (1u64 << 60), 0);

        let no_jit = MitigationPolicy::renderer_default(false).creation_mitigation_mask();
        assert_ne!(no_jit & (1u64 << 36), 0);

        let ms_only = MitigationPolicy {
            block_non_microsoft_binaries: true,
            ..MitigationPolicy::renderer_default(true)
        };
        assert_eq!(ms_only.signature_flags(), MITIGATION_MICROSOFT_SIGNED_ONLY);
        assert_ne!(ms_only.creation_mitigation_mask() & (1u64 << 44), 0);

        let ns = NamespaceConfig::renderer_default();
        assert_eq!(
            ns.unshare_flags(),
            CLONE_NEWUSER | CLONE_NEWNET | CLONE_NEWIPC
        );
        assert!(ns.fallback_if_unsupported);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_sandboxed_command_enforces_block_non_ms_dlls_and_child_process_block() {
        let policy = MitigationPolicy {
            block_non_microsoft_binaries: true,
            no_child_process_creation: true,
            ..MitigationPolicy::renderer_default(true)
        };
        let mut cmd = SandboxedCommand::new(r"C:\Windows\System32\cmd.exe");
        cmd.args(["/c", "exit", "0"])
            .clear_env(true)
            .job_limits(JobLimits::renderer_default())
            .mitigations(policy);
        let mut child = cmd.spawn().expect("ms-signed cmd should spawn");
        let mit = child.query_mitigations().expect("query child mitigations");
        assert!(mit.block_non_microsoft_binaries);
        assert!(mit.no_child_process_creation);
        assert!(mit.strict_handle_checks);
        assert_eq!(child.wait().expect("cmd exit"), 0);

        // verify kernel blocks nested child process creation under no_child_process_creation
        let mut nested = SandboxedCommand::new(r"C:\Windows\System32\cmd.exe");
        nested
            .args(["/c", r"C:\Windows\System32\cmd.exe", "/c", "exit", "0"])
            .clear_env(true)
            .mitigations(MitigationPolicy {
                no_child_process_creation: true,
                ..MitigationPolicy::default()
            });
        let mut blocked = nested.spawn().expect("outer cmd should spawn");
        assert_ne!(
            blocked.wait().expect("outer cmd exit"),
            0,
            "nested child process creation should fail under child-process block"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_sandboxed_command_launches_in_job_with_mitigations() {
        let exe = std::env::current_exe().expect("test executable path");
        let mut cmd = SandboxedCommand::new(exe);
        cmd.args(["--exact", "__ceri_sandbox_noop__", "--quiet"])
            .job_limits(JobLimits::renderer_default())
            .mitigations(MitigationPolicy::renderer_default(true));
        let mut child = cmd.spawn().expect("sandboxed child should spawn");
        assert!(child.id() > 0);
        let queried = child
            .job()
            .expect("child should carry job handle")
            .query_limits()
            .expect("job limits should query");
        assert_eq!(queried, JobLimits::renderer_default());
        let mit = child
            .query_mitigations()
            .expect("child mitigations should query");
        assert!(!mit.prohibit_dynamic_code);
        assert!(mit.strict_handle_checks);
        assert!(mit.disable_extension_points);
        assert!(mit.no_remote_images);
        assert!(mit.no_low_label_images);
        assert!(mit.prefer_system32_images);
        assert!(mit.no_child_process_creation);
        assert_eq!(child.wait().expect("child should exit"), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_sandboxed_command_launches_with_no_new_privs_and_rlimits() {
        let exe = std::env::current_exe().expect("test executable path");
        let mut cmd = SandboxedCommand::new(exe);
        cmd.args(["--exact", "__ceri_sandbox_noop__", "--quiet"])
            .no_new_privs(true)
            .dumpable(false)
            .resource_limits(ResourceLimits::renderer_default());
        let mut child = cmd.spawn().expect("sandboxed linux child should spawn");
        assert!(child.id() > 0);
        assert_eq!(child.wait().expect("child should exit"), 0);
    }

    #[test]
    fn renderer_seccomp_filter_blocks_exec_and_network_syscalls_and_allows_io() {
        let filter = renderer_seccomp_filter().expect("filter builds for current arch");
        let program = filter.compile().expect("filter compiles");
        let arch = filter.arch().audit_arch();

        #[cfg(target_arch = "x86_64")]
        let (allow_read, denied): (u32, &[u32]) = (
            0,
            &[
                41, 59, 101, 246, 298, 304, 310, 311, 320, 321, 323, 425, 426, 427,
            ],
        );
        #[cfg(target_arch = "aarch64")]
        let (allow_read, denied): (u32, &[u32]) = (
            63,
            &[
                104, 117, 198, 221, 241, 265, 270, 271, 280, 282, 294, 425, 426, 427,
            ],
        );

        assert_eq!(
            eval_bpf(&program, arch, allow_read),
            SeccompAction::Allow.raw()
        );
        for &nr in denied {
            assert_eq!(
                eval_bpf(&program, arch, nr),
                SeccompAction::Errno(1).raw(),
                "syscall {nr} must be denied with eperm"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_renderer_seccomp_filter_denies_socket_creation_in_kernel() {
        const EPERM: i32 = 1;
        const AF_INET: isize = 2;
        const SOCK_STREAM: isize = 1;
        #[cfg(target_arch = "x86_64")]
        const SYS_SOCKET: isize = 41;
        #[cfg(target_arch = "x86_64")]
        const SYS_PTRACE: isize = 101;
        #[cfg(target_arch = "x86_64")]
        const SYS_KEXEC_LOAD: isize = 246;
        #[cfg(target_arch = "x86_64")]
        const SYS_BPF: isize = 321;
        #[cfg(target_arch = "x86_64")]
        const SYS_IO_URING_SETUP: isize = 425;
        #[cfg(target_arch = "x86_64")]
        const SYS_EXIT_GROUP: isize = 231;
        #[cfg(target_arch = "aarch64")]
        const SYS_SOCKET: isize = 198;
        #[cfg(target_arch = "aarch64")]
        const SYS_PTRACE: isize = 117;
        #[cfg(target_arch = "aarch64")]
        const SYS_KEXEC_LOAD: isize = 104;
        #[cfg(target_arch = "aarch64")]
        const SYS_BPF: isize = 280;
        #[cfg(target_arch = "aarch64")]
        const SYS_IO_URING_SETUP: isize = 425;
        #[cfg(target_arch = "aarch64")]
        const SYS_EXIT_GROUP: isize = 94;

        unsafe extern "C" {
            fn fork() -> i32;
            fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
            fn syscall(number: isize, ...) -> isize;
            fn __errno_location() -> *mut i32;
        }

        // safety: isolates seccomp installation to a dedicated child process
        let pid = unsafe { fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            let exit_now = |code: isize| -> ! {
                unsafe {
                    syscall(SYS_EXIT_GROUP, code);
                }
                loop {
                    std::hint::spin_loop();
                }
            };
            let filter = match renderer_seccomp_filter() {
                Ok(f) => f,
                Err(_) => exit_now(10),
            };
            if filter.install().is_err() {
                exit_now(11);
            }
            let check_eperm = |rc: isize, fail_code: isize| {
                // safety: __errno_location returns the calling thread's errno slot
                let err = unsafe { *__errno_location() };
                if rc != -1 || err != EPERM {
                    exit_now(fail_code);
                }
            };
            // safety: each blocked syscall is intercepted by our seccomp filter before kernel entry
            check_eperm(
                unsafe { syscall(SYS_SOCKET, AF_INET, SOCK_STREAM, 0isize) },
                12,
            );
            check_eperm(
                unsafe { syscall(SYS_PTRACE, 0isize, 0isize, 0isize, 0isize) },
                13,
            );
            check_eperm(unsafe { syscall(SYS_IO_URING_SETUP, 0isize, 0isize) }, 14);
            check_eperm(unsafe { syscall(SYS_BPF, 0isize, 0isize, 0isize) }, 15);
            check_eperm(
                unsafe { syscall(SYS_KEXEC_LOAD, 0isize, 0isize, 0isize, 0isize) },
                16,
            );
            exit_now(0);
        }
        let mut status = 0i32;
        assert_eq!(unsafe { waitpid(pid, &raw mut status, 0) }, pid);
        assert_eq!(status & 0x7f, 0);
        assert_eq!((status >> 8) & 0xff, 0);
    }

    #[test]
    fn sandboxed_command_rejects_embedded_nul_and_invalid_env_keys() {
        let bad_prog = SandboxedCommand::new("bad\0prog");
        assert_eq!(
            bad_prog.spawn().err().expect("must fail").operation(),
            "validate_args"
        );

        let empty_prog = SandboxedCommand::new("");
        assert_eq!(
            empty_prog.spawn().err().expect("must fail").operation(),
            "validate_args"
        );

        let mut bad_arg = SandboxedCommand::new("echo");
        bad_arg.arg("ok").arg("bad\0arg");
        assert_eq!(
            bad_arg.spawn().err().expect("must fail").operation(),
            "validate_args"
        );

        let mut bad_dir = SandboxedCommand::new("echo");
        bad_dir.current_dir("dir\0bad");
        assert_eq!(
            bad_dir.spawn().err().expect("must fail").operation(),
            "validate_args"
        );

        let mut bad_env_key = SandboxedCommand::new("echo");
        bad_env_key.env("A=B", "1");
        assert_eq!(
            bad_env_key.spawn().err().expect("must fail").operation(),
            "validate_args"
        );

        let mut bad_env_val = SandboxedCommand::new("echo");
        bad_env_val.env("GOOD_KEY", "bad\0val");
        assert_eq!(
            bad_env_val.spawn().err().expect("must fail").operation(),
            "validate_args"
        );

        // identical read and write descriptors must be rejected before wrapping in File
        assert_eq!(
            parse_ipc_pair("42", "42")
                .expect_err("equal ipc descriptors must fail")
                .operation(),
            "open_ipc"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    #[ignore]
    fn windows_low_integrity_child_entry() {
        use std::io::Write;
        if let Ok(ms_raw) = std::env::var("CERI_SANDBOX_SLEEP_MS") {
            let ms = ms_raw.parse::<u64>().unwrap_or(0);
            std::thread::sleep(std::time::Duration::from_millis(ms));
            println!("isolated-sleep-ok");
            return;
        }
        if std::env::var_os("CERI_SANDBOX_WIN_CHECK").is_none() {
            return;
        }
        let (_reader, mut writer) = open_inherited_ipc().expect("child ipc pipes");
        let second_rejected = open_inherited_ipc()
            .err()
            .is_some_and(|err| err.operation() == "open_ipc");
        lower_current_process_integrity_to_low().expect("post-init low integrity drop");
        let leaked =
            std::env::var_os("USERPROFILE").is_some() || std::env::var_os("APPDATA").is_some();
        let kept = std::env::var("CERI_SANDBOX_WIN_CHECK").ok();
        let reply: &[u8] = if second_rejected && !leaked && kept.as_deref() == Some("1") {
            b"ok"
        } else {
            b"bad"
        };
        writer.write_all(reply).expect("write ipc reply");
        writer.flush().expect("flush ipc reply");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_sandboxed_command_spawns_with_low_integrity_token_and_stripped_env() {
        use std::io::Read;

        // non-user32 system binary launches directly under a low-integrity restricted token
        let mut cmd_low = SandboxedCommand::new(r"C:\Windows\System32\cmd.exe");
        cmd_low
            .args(["/c", "exit", "0"])
            .clear_env(true)
            .restricted_token(RestrictedTokenConfig::low_integrity_worker())
            .job_limits(JobLimits::renderer_default());
        let mut low_child = cmd_low.spawn().expect("low-integrity cmd should spawn");
        assert_eq!(
            low_child
                .integrity_rid()
                .expect("query low-integrity child rid"),
            SECURITY_MANDATORY_LOW_RID
        );
        assert_eq!(low_child.wait().expect("low-integrity cmd exit"), 0);

        // two-stage worker spawns with CreateProcessAsUserW restricted token, stripped env,
        // job limits, and mitigations, then drops primary token integrity to low post-init
        let exe = std::env::current_exe().expect("test executable path");
        let mut cmd = SandboxedCommand::new(exe);
        cmd.args([
            "--exact",
            "sandbox::tests::windows_low_integrity_child_entry",
            "--ignored",
            "--nocapture",
        ])
        .clear_env(true)
        .env("CERI_SANDBOX_WIN_CHECK", "1")
        .ipc_pipes(true)
        .restricted_token(RestrictedTokenConfig::worker_initial_token())
        .job_limits(JobLimits::renderer_default())
        .mitigations(MitigationPolicy::renderer_default(true));
        let mut child = cmd.spawn().expect("restricted worker child should spawn");
        let (mut reader, _writer) = child.take_ipc().expect("host ipc pipes");
        let mut reply = String::new();
        reader.read_to_string(&mut reply).expect("read child reply");
        assert_eq!(
            child.integrity_rid().expect("query worker integrity rid"),
            SECURITY_MANDATORY_LOW_RID
        );
        assert_eq!(reply, "ok");
        assert_eq!(child.wait().expect("child exit"), 0);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_concurrent_isolated_command_never_inherits_sandbox_ipc_pipes() {
        use std::io::Read;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let exe = std::env::current_exe().expect("test executable path");
        let isolated_done = Arc::new(AtomicBool::new(false));
        let done_flag = Arc::clone(&isolated_done);
        let iso_exe = exe.clone();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let iso_barrier = Arc::clone(&barrier);

        let isolated_thread = std::thread::spawn(move || {
            iso_barrier.wait();
            let out = run_isolated_command_output(
                iso_exe.as_os_str(),
                &[
                    std::ffi::OsStr::new("--exact"),
                    std::ffi::OsStr::new("sandbox::tests::windows_low_integrity_child_entry"),
                    std::ffi::OsStr::new("--ignored"),
                    std::ffi::OsStr::new("--nocapture"),
                ],
                &[(
                    std::ffi::OsStr::new("CERI_SANDBOX_SLEEP_MS"),
                    std::ffi::OsStr::new("1200"),
                )],
            );
            done_flag.store(true, Ordering::Release);
            out
        });

        barrier.wait();
        for cycle in 0..4 {
            let mut cmd = SandboxedCommand::new(&exe);
            cmd.args([
                "--exact",
                "sandbox::tests::windows_low_integrity_child_entry",
                "--ignored",
                "--nocapture",
            ])
            .clear_env(true)
            .env("CERI_SANDBOX_SLEEP_MS", "5000")
            .ipc_pipes(true)
            .restricted_token(RestrictedTokenConfig::worker_initial_token())
            .job_limits(JobLimits::renderer_default())
            .mitigations(MitigationPolicy::renderer_default(true));
            let mut child = cmd.spawn().expect("sandboxed child should spawn");
            let (mut host_read, host_write) = child.take_ipc().expect("host ipc pipes");
            drop(host_write);
            child.kill().expect("kill sandboxed sleep child");
            let _ = child.wait().expect("reap killed child");

            let eof_start = std::time::Instant::now();
            let mut buf = Vec::new();
            host_read
                .read_to_end(&mut buf)
                .expect("ipc read must reach eof cleanly");
            assert!(buf.is_empty());
            assert!(
                eof_start.elapsed() < std::time::Duration::from_millis(500),
                "cycle {cycle}: sibling isolated command leaked ipc pipe handle (eof={:?})",
                eof_start.elapsed()
            );
        }

        let output = isolated_thread
            .join()
            .expect("join isolated command thread")
            .expect("run_isolated_command_output");
        assert!(isolated_done.load(Ordering::Acquire));
        assert!(output.status.success(), "status={:?}", output.status);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("isolated-sleep-ok"), "stdout={stdout}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore]
    fn linux_post_exec_sandbox_child_entry() {
        use std::io::Write;
        if std::env::var_os("CERI_SANDBOX_LINUX_CHECK").is_none() {
            return;
        }
        let (_reader, mut writer) = open_inherited_ipc().expect("child ipc pipes");
        let second_rejected = open_inherited_ipc()
            .err()
            .is_some_and(|err| err.operation() == "open_ipc");
        set_dumpable(false).expect("post-exec set_dumpable(false)");
        let dumpable_off = !is_dumpable().expect("query dumpable");
        let nnp = no_new_privs().expect("query no_new_privs");
        let leaked = std::env::var_os("HOME").is_some() || std::env::var_os("PATH").is_some();
        let kept = std::env::var("CERI_SANDBOX_LINUX_CHECK").ok();
        if std::env::var_os("CERI_SANDBOX_LINUX_NS_CHECK").is_some() {
            let net = std::fs::read_link("/proc/self/ns/net")
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let ipc = std::fs::read_link("/proc/self/ns/ipc")
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let line = format!("net={net};ipc={ipc}");
            writer.write_all(line.as_bytes()).expect("write ns reply");
            writer.flush().expect("flush ns reply");
            return;
        }
        let reply: &[u8] =
            if second_rejected && dumpable_off && nnp && !leaked && kept.as_deref() == Some("1") {
                b"ok"
            } else {
                b"bad"
            };
        writer.write_all(reply).expect("write ipc reply");
        writer.flush().expect("flush ipc reply");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_sandboxed_command_enforces_post_exec_dumpable_and_stripped_env() {
        use std::io::Read;
        let exe = std::env::current_exe().expect("test executable path");
        let mut cmd = SandboxedCommand::new(exe);
        cmd.args([
            "--exact",
            "sandbox::tests::linux_post_exec_sandbox_child_entry",
            "--ignored",
            "--nocapture",
        ])
        .clear_env(true)
        .env("CERI_SANDBOX_LINUX_CHECK", "1")
        .ipc_pipes(true)
        .no_new_privs(true)
        .dumpable(false)
        .resource_limits(ResourceLimits::renderer_default());
        let mut child = cmd.spawn().expect("sandboxed linux child should spawn");
        let (mut reader, _writer) = child.take_ipc().expect("host ipc pipes");
        let mut reply = String::new();
        reader.read_to_string(&mut reply).expect("read child reply");
        let exit_code = child.wait().expect("child exit");
        assert_eq!(
            (reply.as_str(), exit_code),
            ("ok", 0),
            "child exited with 0x{:08x}",
            exit_code as u32
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_namespace_capability_probe_and_isolated_child_spawn() {
        use std::io::Read;

        let caps = probe_user_namespaces();
        let parent_net = std::fs::read_link("/proc/self/ns/net")
            .expect("parent net ns")
            .to_string_lossy()
            .into_owned();
        let parent_ipc = std::fs::read_link("/proc/self/ns/ipc")
            .expect("parent ipc ns")
            .to_string_lossy()
            .into_owned();

        let exe = std::env::current_exe().expect("test executable path");
        let mut cmd = SandboxedCommand::new(&exe);
        cmd.args([
            "--exact",
            "sandbox::tests::linux_post_exec_sandbox_child_entry",
            "--ignored",
            "--nocapture",
        ])
        .clear_env(true)
        .env("CERI_SANDBOX_LINUX_CHECK", "1")
        .env("CERI_SANDBOX_LINUX_NS_CHECK", "1")
        .ipc_pipes(true)
        .namespaces(NamespaceConfig::renderer_default())
        .no_new_privs(true)
        .dumpable(false)
        .resource_limits(ResourceLimits::renderer_default());
        let mut child = cmd.spawn().expect("namespace-isolated child should spawn");
        let (mut reader, _writer) = child.take_ipc().expect("host ipc pipes");
        let mut reply = String::new();
        reader.read_to_string(&mut reply).expect("read ns reply");
        assert_eq!(child.wait().expect("child exit"), 0);

        let child_net = reply
            .split(';')
            .find_map(|part| part.strip_prefix("net="))
            .unwrap_or("");
        let child_ipc = reply
            .split(';')
            .find_map(|part| part.strip_prefix("ipc="))
            .unwrap_or("");
        assert!(!child_net.is_empty() && !child_ipc.is_empty(), "{reply}");
        if caps.user_net_ipc {
            assert_ne!(
                child_net, parent_net,
                "child should enter isolated network namespace"
            );
            assert_ne!(
                child_ipc, parent_ipc,
                "child should enter isolated ipc namespace"
            );
        }

        // fallback_if_unsupported gracefully recovers when net-only unshare lacks cap_sys_admin
        let mut fallback_cmd = SandboxedCommand::new(&exe);
        fallback_cmd
            .args([
                "--exact",
                "sandbox::tests::linux_post_exec_sandbox_child_entry",
                "--ignored",
                "--nocapture",
            ])
            .clear_env(true)
            .env("CERI_SANDBOX_LINUX_CHECK", "1")
            .ipc_pipes(true)
            .namespaces(NamespaceConfig {
                user: false,
                net: true,
                ipc: false,
                fallback_if_unsupported: true,
            })
            .no_new_privs(true);
        let mut fallback_child = fallback_cmd
            .spawn()
            .expect("fallback_if_unsupported must allow spawn when unprivileged net ns fails");
        let (mut fb_reader, _fb_writer) = fallback_child.take_ipc().expect("fb pipes");
        let mut fb_reply = String::new();
        fb_reader.read_to_string(&mut fb_reply).expect("fb reply");
        assert_eq!(fb_reply, "ok");
        assert_eq!(fallback_child.wait().expect("fb exit"), 0);
    }
}
