//! Starting the host's two processes.

use std::ffi::c_void;
use std::fs::File;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_NOT_ALL_ASSIGNED, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
    HANDLE_FLAG_INHERIT, HLOCAL, LUID, LocalFree, SetHandleInformation, WAIT_FAILED, WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW, SDDL_REVISION_1,
    SE_FILE_OBJECT, SetNamedSecurityInfoW, SetSecurityInfo,
};
use windows::Win32::Security::{
    AdjustTokenPrivileges, CreateRestrictedToken, DACL_SECURITY_INFORMATION, DISABLE_MAX_PRIVILEGE,
    DuplicateTokenEx, GetLengthSid, GetSecurityDescriptorDacl, GetSecurityDescriptorSacl,
    GetTokenInformation, LABEL_SECURITY_INFORMATION, LOGON32_LOGON_SERVICE,
    LOGON32_PROVIDER_DEFAULT, LogonUserW, LookupPrivilegeValueW,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_PRIVILEGE_REMOVED,
    SECURITY_ATTRIBUTES, SID_AND_ATTRIBUTES, SecurityIdentification, SetTokenInformation,
    TOKEN_ALL_ACCESS, TOKEN_DUPLICATE, TOKEN_GROUPS, TOKEN_MANDATORY_LABEL, TOKEN_PRIVILEGES,
    TOKEN_QUERY, TOKEN_USER, TokenIntegrityLevel, TokenLogonSid, TokenPrimary, TokenPrivileges,
    TokenSessionId, TokenUser, WRITE_RESTRICTED,
};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_FIRST_PIPE_INSTANCE,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_NONE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileInformationByHandle, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, READ_CONTROL,
    SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WRITE_DAC,
};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows::Win32::System::Pipes::{
    CreateNamedPipeW, CreatePipe, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    PIPE_WAIT, PeekNamedPipe,
};
use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateEventW,
    CreateProcessAsUserW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
    GetCurrentProcess, GetExitCodeProcess, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcessToken, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, SetEvent,
    TerminateProcess, UpdateProcThreadAttribute, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::core::{PCWSTR, PWSTR};

use super::quote_arg;

/// Privileges the session host keeps; every other one is removed from its token.
const KEEP_PRIVILEGES: &[&str] = &[
    "SeChangeNotifyPrivilege",
    // Raising the GPU and capture thread priority.
    "SeIncreaseBasePriorityPrivilege",
    "SeCreateGlobalPrivilege",
];

/// The network host's only privilege: opening its files by path without rights on every folder
/// above them.
const NETWORK_KEEP_PRIVILEGES: &[&str] = &["SeChangeNotifyPrivilege"];

/// The service's data folder: full access for SYSTEM and administrators, inherited by what is
/// created inside; nothing from the folder above.
pub const DATA_DIR_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// A file in the service's data folder.
pub const DATA_FILE_SDDL: &str = "D:P(A;;FA;;;SY)(A;;FA;;;BA)";

/// The network host's data folder: full access for SYSTEM, administrators and LocalService,
/// inherited by what is created inside; nothing from the folder above.
pub const NETWORK_DIR_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;LS)";

/// Low integrity, inherited by what is created in the network host's folder.
pub const NETWORK_DIR_LABEL_SDDL: &str = "S:(ML;OICI;NW;;;LW)";
/// The same for a file created there before the label was set.
pub const NETWORK_FILE_LABEL_SDDL: &str = "S:(ML;;NW;;;LW)";

/// Group attributes: SE_GROUP_INTEGRITY and SE_GROUP_LOGON_ID.
const SE_GROUP_INTEGRITY: u32 = 0x20;
const SE_GROUP_LOGON_ID: u32 = 0xC000_0000;

/// The low integrity level (S-1-16-4096).
const LOW_INTEGRITY_SID: &str = "S-1-16-4096";
/// Everyone and RESTRICTED: what a write to a system object is let through by, in the second access
/// check a write-restricted token goes through.
const EVERYONE_SID: &str = "S-1-1-0";
const RESTRICTED_SID: &str = "S-1-5-12";

/// The link pipe: SYSTEM only.
const LINK_SDDL: &str = "D:P(A;;GA;;;SY)";
const LINK_BUFFER: u32 = 1 << 20;

/// Log files are started over above this size; the previous one is kept as `.old`.
const MAX_LOG: u64 = 10 * 1024 * 1024;

/// A handle closed on drop.
pub struct Owned(HANDLE);

impl Owned {
    /// The raw value, as a child that inherits it sees it.
    pub fn value(&self) -> usize {
        self.0.0 as usize
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: we own the handle.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

/// The session at the PC's own screen and keyboard, if there is one right now.
pub fn console_session() -> Option<u32> {
    // SAFETY: no arguments.
    let id = unsafe { WTSGetActiveConsoleSessionId() };
    (id != u32::MAX).then_some(id)
}

/// Ends a [`Child::wait_or`] early, from any thread: an auto-reset event. Never closed, since the
/// service's control handler holds it for as long as the process runs.
#[derive(Clone, Copy)]
pub struct Signal(usize);

impl Signal {
    pub fn new() -> anyhow::Result<Self> {
        // SAFETY: an unnamed event no child inherits.
        let event = unsafe { CreateEventW(None, false, false, None) }.context("CreateEvent")?;
        Ok(Self(event.0 as usize))
    }

    pub fn set(self) {
        // SAFETY: our own event, never closed.
        let _ = unsafe { SetEvent(HANDLE(self.0 as *mut _)) };
    }
}

pub struct Child {
    process: Owned,
    job: Owned,
    pub session: u32,
    pub pid: u32,
}

impl Child {
    /// The exit code, once the host has exited.
    pub fn exit_code(&self) -> Option<u32> {
        if !self.wait(Duration::ZERO) {
            return None;
        }
        let mut code = 0;
        // SAFETY: a valid process handle.
        unsafe { GetExitCodeProcess(self.process.0, &mut code) }.ok()?;
        Some(code)
    }

    /// True once the host has exited, waiting up to `timeout`.
    pub fn wait(&self, timeout: Duration) -> bool {
        let ms = timeout.as_millis().min(u128::from(u32::MAX - 1)) as u32;
        // SAFETY: a valid process handle.
        unsafe { WaitForSingleObject(self.process.0, ms) == WAIT_OBJECT_0 }
    }

    /// Returns once the host has exited or `signal` is set, or after `timeout`.
    pub fn wait_or(&self, signal: Signal, timeout: Duration) {
        let ms = timeout.as_millis().min(u128::from(u32::MAX - 1)) as u32;
        let handles = [HANDLE(signal.0 as *mut _), self.process.0];
        // SAFETY: two valid handles.
        if unsafe { WaitForMultipleObjects(&handles, false, ms) } == WAIT_FAILED {
            // The caller loops: a wait that fails at once must not make it spin.
            std::thread::sleep(super::SUPERVISE_POLL);
        }
    }

    pub fn kill(&self) {
        // SAFETY: a valid job handle.
        let _ = unsafe { TerminateJobObject(self.job.0, 1) };
    }
}

/// Starts `exe args` as SYSTEM in `session`, its output appended to `log`.
pub fn spawn(
    session: u32,
    exe: &Path,
    args: &[String],
    log: &Path,
    inherit: &[usize],
) -> anyhow::Result<Child> {
    let token = host_token(session)?;
    spawn_as(&token, r"winsta0\default", session, exe, args, log, inherit)
}

/// Starts `exe args` with `token` (from [`network_token`]), in session 0, like [`spawn`].
pub fn spawn_network(
    token: &Owned,
    exe: &Path,
    args: &[String],
    log: &Path,
    inherit: &[usize],
) -> anyhow::Result<Child> {
    spawn_as(token, "", 0, exe, args, log, inherit)
}

fn spawn_as(
    token: &Owned,
    desktop: &str,
    session: u32,
    exe: &Path,
    args: &[String],
    log: &Path,
    inherit: &[usize],
) -> anyhow::Result<Child> {
    let env = Environment::new(token)?;
    let log = open_log(log)?;
    let log_handle = HANDLE(log.as_raw_handle());
    // SAFETY: `log` is open and owned here, so its handle is valid.
    unsafe { SetHandleInformation(log_handle, HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT) }
        .context("log handle")?;
    let job = kill_on_close_job()?;

    let mut command_line = wide(&command_line(exe, args));
    let exe_w = wide(&exe.display().to_string());
    let dir_w = wide(
        &exe.parent()
            .context("the service exe has no folder")?
            .display()
            .to_string(),
    );
    let mut desktop = wide(desktop);

    let attrs = AttributeList::new(1)?;
    let handles: Vec<HANDLE> = std::iter::once(log_handle)
        .chain(inherit.iter().map(|&h| HANDLE(h as *mut _)))
        .collect();
    // SAFETY: `handles` outlives process creation; the size is its own.
    unsafe {
        UpdateProcThreadAttribute(
            attrs.list(),
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            Some(handles.as_ptr().cast()),
            size_of_val(handles.as_slice()),
            None,
            None,
        )
    }
    .context("handle list")?;

    let mut si = STARTUPINFOEXW::default();
    si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    si.StartupInfo.lpDesktop = PWSTR(desktop.as_mut_ptr());
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.StartupInfo.hStdOutput = log_handle;
    si.StartupInfo.hStdError = log_handle;
    si.lpAttributeList = attrs.list();
    let mut pi = PROCESS_INFORMATION::default();
    // SAFETY: every pointer is valid for the call; the strings are NUL-terminated and the command
    // line is writable.
    unsafe {
        CreateProcessAsUserW(
            Some(token.0),
            PCWSTR(exe_w.as_ptr()),
            Some(PWSTR(command_line.as_mut_ptr())),
            None,
            None,
            true,
            CREATE_SUSPENDED
                | CREATE_UNICODE_ENVIRONMENT
                | EXTENDED_STARTUPINFO_PRESENT
                | CREATE_NO_WINDOW,
            Some(env.0),
            PCWSTR(dir_w.as_ptr()),
            &si.StartupInfo,
            &mut pi,
        )
    }
    .context("CreateProcessAsUser")?;
    let process = Owned(pi.hProcess);
    let thread = Owned(pi.hThread);
    // SAFETY: valid handles from CreateProcessAsUserW.
    unsafe {
        if let Err(e) = AssignProcessToJobObject(job.0, process.0) {
            let _ = TerminateProcess(process.0, 1);
            return Err(e).context("job object");
        }
        if ResumeThread(thread.0) == u32::MAX {
            let e = windows::core::Error::from_thread();
            let _ = TerminateProcess(process.0, 1);
            return Err(e).context("ResumeThread");
        }
    }
    Ok(Child {
        process,
        job,
        session,
        pid: pi.dwProcessId,
    })
}

/// The command line that gives a program `exe` and `args` back as its arguments.
fn command_line(exe: &Path, args: &[String]) -> String {
    std::iter::once(exe.display().to_string())
        .chain(args.iter().cloned())
        .map(|a| quote_arg(&a))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The service's SYSTEM token, as a primary token in `session` without the privileges the host
/// doesn't need.
fn host_token(session: u32) -> anyhow::Result<Owned> {
    let mut own = HANDLE::default();
    // SAFETY: the pseudo handle needs no closing.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE | TOKEN_QUERY, &mut own) }
        .context("OpenProcessToken")?;
    let own = Owned(own);
    let mut dup = HANDLE::default();
    // SAFETY: `own` is a valid token handle.
    unsafe {
        DuplicateTokenEx(
            own.0,
            TOKEN_ALL_ACCESS,
            None,
            SecurityIdentification,
            TokenPrimary,
            &mut dup,
        )
    }
    .context("DuplicateTokenEx")?;
    let token = Owned(dup);
    // SAFETY: `token` was just duplicated with full access, and the pointer and size are those of
    // `session`, the u32 this class takes.
    unsafe {
        SetTokenInformation(
            token.0,
            TokenSessionId,
            (&raw const session).cast::<c_void>(),
            size_of::<u32>() as u32,
        )
    }
    .context("SetTokenInformation(TokenSessionId)")?;
    strip_privileges(&token, KEEP_PRIVILEGES)?;
    Ok(token)
}

/// A LocalService token for the network host, cut down three ways.
pub fn network_token(low_integrity: bool) -> anyhow::Result<Owned> {
    let (user, domain) = (wide("LocalService"), wide("NT AUTHORITY"));
    let mut token = HANDLE::default();
    // SAFETY: NUL-terminated strings; `token` receives a handle we own.
    unsafe {
        LogonUserW(
            PCWSTR(user.as_ptr()),
            PCWSTR(domain.as_ptr()),
            PCWSTR::null(),
            LOGON32_LOGON_SERVICE,
            LOGON32_PROVIDER_DEFAULT,
            &mut token,
        )
    }
    .context("LogonUser(LocalService)")?;
    let logon = Owned(token);
    match restrict_network_token(&logon, low_integrity) {
        Ok(token) => Ok(token),
        Err(e) => {
            tracing::warn!(
                "could not restrict the network host's token, using LocalService's: {e:#}"
            );
            strip_privileges(&logon, NETWORK_KEEP_PRIVILEGES)?;
            Ok(logon)
        }
    }
}

fn restrict_network_token(logon: &Owned, low_integrity: bool) -> anyhow::Result<Owned> {
    let user_buf = token_info(logon, TokenUser)?;
    // SAFETY: GetTokenInformation(TokenUser) wrote a TOKEN_USER.
    let user_sid = unsafe { (*user_buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let groups_buf = token_info(logon, TokenLogonSid)?;
    let groups = groups_buf.as_ptr().cast::<TOKEN_GROUPS>();
    // SAFETY: a TOKEN_GROUPS whose entries follow it.
    let logon_sids: Vec<PSID> = unsafe {
        std::slice::from_raw_parts(
            (&raw const (*groups).Groups).cast::<SID_AND_ATTRIBUTES>(),
            (*groups).GroupCount as usize,
        )
    }
    .iter()
    .filter(|g| g.Attributes & SE_GROUP_LOGON_ID == SE_GROUP_LOGON_ID)
    .map(|g| g.Sid)
    .collect();
    let everyone = Sid::new(EVERYONE_SID)?;
    let restricted = Sid::new(RESTRICTED_SID)?;

    let restricting: Vec<SID_AND_ATTRIBUTES> = std::iter::once(user_sid)
        .chain(logon_sids)
        .chain([everyone.0, restricted.0])
        .map(|sid| SID_AND_ATTRIBUTES {
            Sid: sid,
            Attributes: 0,
        })
        .collect();
    let mut restricted_token = HANDLE::default();
    // SAFETY: every SID outlives the call; DISABLE_MAX_PRIVILEGE removes all privileges but
    // SeChangeNotify.
    unsafe {
        CreateRestrictedToken(
            logon.0,
            DISABLE_MAX_PRIVILEGE | WRITE_RESTRICTED,
            None,
            None,
            Some(&restricting),
            &mut restricted_token,
        )
    }
    .context("CreateRestrictedToken")?;
    let token = Owned(restricted_token);

    if low_integrity {
        set_low_integrity(&token)?;
    }
    strip_privileges(&token, NETWORK_KEEP_PRIVILEGES)?;
    Ok(token)
}

fn set_low_integrity(token: &Owned) -> anyhow::Result<()> {
    let low = Sid::new(LOW_INTEGRITY_SID)?;
    let label = TOKEN_MANDATORY_LABEL {
        Label: SID_AND_ATTRIBUTES {
            Sid: low.0,
            Attributes: SE_GROUP_INTEGRITY,
        },
    };
    // SAFETY: a TOKEN_MANDATORY_LABEL, with a SID kept alive by `low`.
    unsafe {
        SetTokenInformation(
            token.0,
            TokenIntegrityLevel,
            (&raw const label).cast::<c_void>(),
            size_of::<TOKEN_MANDATORY_LABEL>() as u32 + GetLengthSid(low.0),
        )
    }
    .context("SetTokenInformation(TokenIntegrityLevel)")
}

/// A token's information of `class`, in a buffer aligned for the structure.
fn token_info(
    token: &Owned,
    class: windows::Win32::Security::TOKEN_INFORMATION_CLASS,
) -> anyhow::Result<Vec<u64>> {
    let mut len = 0u32;
    // SAFETY: a size query; fails with the size needed.
    let _ = unsafe { GetTokenInformation(token.0, class, None, 0, &mut len) };
    let mut buf = vec![0u64; (len as usize).div_ceil(8).max(1)];
    // SAFETY: `buf` is writable for `len` bytes.
    unsafe { GetTokenInformation(token.0, class, Some(buf.as_mut_ptr().cast()), len, &mut len) }
        .context("GetTokenInformation")?;
    Ok(buf)
}

/// A SID from its string form, freed on drop.
struct Sid(PSID);

impl Sid {
    fn new(s: &str) -> anyhow::Result<Self> {
        let w = wide(s);
        let mut sid = PSID::default();
        // SAFETY: NUL-terminated; `sid` is freed in drop.
        unsafe { ConvertStringSidToSidW(PCWSTR(w.as_ptr()), &mut sid) }.context("SID")?;
        Ok(Self(sid))
    }
}

impl Drop for Sid {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSidToSidW.
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

fn strip_privileges(token: &Owned, keep: &[&str]) -> anyhow::Result<()> {
    let mut len = 0u32;
    // SAFETY: a size query; fails with the size needed.
    let _ = unsafe { GetTokenInformation(token.0, TokenPrivileges, None, 0, &mut len) };
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    // SAFETY: `buf` is writable for `len` bytes.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenPrivileges,
            Some(buf.as_mut_ptr().cast()),
            len,
            &mut len,
        )
    }
    .context("GetTokenInformation(TokenPrivileges)")?;
    let keep: Vec<LUID> = keep
        .iter()
        .filter_map(|name| {
            let mut luid = LUID::default();
            // SAFETY: a NUL-terminated name.
            unsafe { LookupPrivilegeValueW(None, PCWSTR(wide(name).as_ptr()), &mut luid) }
                .ok()
                .map(|()| luid)
        })
        .collect();
    let tp = buf.as_mut_ptr().cast::<TOKEN_PRIVILEGES>();
    // SAFETY: GetTokenInformation wrote a TOKEN_PRIVILEGES with PrivilegeCount entries into `buf`.
    let privileges = unsafe {
        std::slice::from_raw_parts_mut(
            (&raw mut (*tp).Privileges).cast::<windows::Win32::Security::LUID_AND_ATTRIBUTES>(),
            (*tp).PrivilegeCount as usize,
        )
    };
    for p in privileges.iter_mut() {
        let kept = keep
            .iter()
            .any(|k| k.LowPart == p.Luid.LowPart && k.HighPart == p.Luid.HighPart);
        if !kept {
            p.Attributes = SE_PRIVILEGE_REMOVED;
        }
    }
    // SAFETY: `tp` points at a valid TOKEN_PRIVILEGES.
    unsafe { AdjustTokenPrivileges(token.0, false, Some(tp), 0, None, None) }
        .context("AdjustTokenPrivileges")?;
    // SAFETY: no arguments.
    if unsafe { GetLastError() } == ERROR_NOT_ALL_ASSIGNED {
        anyhow::bail!("could not remove the host's privileges");
    }
    Ok(())
}

struct Environment(*mut c_void);

impl Environment {
    fn new(token: &Owned) -> anyhow::Result<Self> {
        let mut env = std::ptr::null_mut();
        // SAFETY: `env` receives a block freed in drop.
        unsafe { CreateEnvironmentBlock(&mut env, Some(token.0), false) }
            .context("CreateEnvironmentBlock")?;
        Ok(Self(env))
    }
}

impl Drop for Environment {
    fn drop(&mut self) {
        // SAFETY: from CreateEnvironmentBlock.
        let _ = unsafe { DestroyEnvironmentBlock(self.0) };
    }
}

struct AttributeList(Vec<u64>);

impl AttributeList {
    fn new(count: u32) -> anyhow::Result<Self> {
        let mut size = 0usize;
        // SAFETY: a size query; fails with the size needed.
        let _ = unsafe { InitializeProcThreadAttributeList(None, count, None, &mut size) };
        let buf = vec![0u64; size.div_ceil(8)];
        let list = LPPROC_THREAD_ATTRIBUTE_LIST(buf.as_ptr().cast_mut().cast());
        // SAFETY: the buffer is `size` bytes, aligned.
        unsafe { InitializeProcThreadAttributeList(Some(list), count, None, &mut size) }
            .context("InitializeProcThreadAttributeList")?;
        Ok(Self(buf))
    }

    fn list(&self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        LPPROC_THREAD_ATTRIBUTE_LIST(self.0.as_ptr().cast_mut().cast())
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        // SAFETY: initialized in new.
        unsafe { DeleteProcThreadAttributeList(self.list()) };
    }
}

fn kill_on_close_job() -> anyhow::Result<Owned> {
    // SAFETY: an unnamed job with default security.
    let job = Owned(unsafe { CreateJobObjectW(None, PCWSTR::null()) }.context("CreateJobObject")?);
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: `info` is the structure the class names.
    unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&raw const info).cast(),
            size_of_val(&info) as u32,
        )
    }
    .context("SetInformationJobObject")?;
    Ok(job)
}

/// Opens `path` for appending, starting over (keeping one `.old`) once it is large.
pub fn open_log(path: &Path) -> anyhow::Result<File> {
    if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_LOG) {
        let _ = std::fs::rename(path, path.with_extension("log.old"));
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open {}", path.display()))
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Two connected ends of a fresh pipe, both inheritable: one for each process.
pub fn link_pipe() -> anyhow::Result<(Owned, Owned)> {
    let name = format!(r"\\.\pipe\web-stream-link-{}", super::random_hex()?);
    let name_w = wide(&name);
    let sd = SecurityDescriptor::new(LINK_SDDL)?;
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0.0,
        bInheritHandle: true.into(),
    };
    // SAFETY: `name_w` is NUL-terminated and `sa` valid for the call.
    let server = unsafe {
        CreateNamedPipeW(
            PCWSTR(name_w.as_ptr()),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            LINK_BUFFER,
            LINK_BUFFER,
            0,
            Some(&sa),
        )
    };
    if server.is_invalid() {
        return Err(windows::core::Error::from_thread()).context("CreateNamedPipe");
    }
    let server = Owned(server);
    // SAFETY: as above.
    let client = unsafe {
        CreateFileW(
            PCWSTR(name_w.as_ptr()),
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_NONE,
            Some(&sa),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            None,
        )
    }
    .context("open the link pipe")?;
    Ok((server, Owned(client)))
}

/// A pipe the network host writes one byte to as the first thing its own code does, before it
/// touches the network.
pub fn alive_pipe() -> anyhow::Result<(Owned, Owned)> {
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: true.into(),
    };
    let (mut read, mut write) = (HANDLE::default(), HANDLE::default());
    // SAFETY: the out pointers and `sa` are valid for the call.
    unsafe { CreatePipe(&mut read, &mut write, Some(&sa), 0) }.context("CreatePipe")?;
    Ok((Owned(read), Owned(write)))
}

/// Whether anything was written to the pipe whose read end this is.
pub fn pipe_has_data(read: &Owned) -> bool {
    let mut available = 0u32;
    // SAFETY: `read` is an open pipe handle and `available` valid.
    unsafe { PeekNamedPipe(read.0, None, 0, None, Some(&mut available), None) }.is_ok()
        && available > 0
}

/// Sets the DACL of the folder `path` from `sddl`, replacing what it inherited, through a handle:
/// refused if the folder is a junction or other reparse point.
pub fn secure_dir(path: &Path, sddl: &str) -> anyhow::Result<()> {
    set_dacl(path, sddl, true)
}

/// The same for a plain file.
pub fn secure_file(path: &Path, sddl: &str) -> anyhow::Result<()> {
    set_dacl(path, sddl, false)
}

/// Sets the mandatory integrity label of the folder `path` from `sddl`, through a handle that
/// refuses a junction (see [`secure_dir`]).
pub fn label_dir(path: &Path, sddl: &str) -> anyhow::Result<()> {
    set_label(path, sddl, true)
}

/// The same for a plain file.
pub fn label_file(path: &Path, sddl: &str) -> anyhow::Result<()> {
    set_label(path, sddl, false)
}

/// Whether something with these attributes is a folder (or file, without `want_dir`) itself, not a
/// junction or link to one elsewhere: SYSTEM must not be led to change another's permissions.
fn is_plain(attributes: FILE_FLAGS_AND_ATTRIBUTES, want_dir: bool) -> bool {
    attributes.contains(FILE_ATTRIBUTE_DIRECTORY) == want_dir
        && !attributes.contains(FILE_ATTRIBUTE_REPARSE_POINT)
}

fn set_label(path: &Path, sddl: &str, want_dir: bool) -> anyhow::Result<()> {
    let sd = SecurityDescriptor::new(sddl)?;
    let mut present = windows::core::BOOL::default();
    let mut defaulted = windows::core::BOOL::default();
    let mut sacl = std::ptr::null_mut();
    // SAFETY: `sd` is a valid descriptor; `sacl` points into it.
    unsafe { GetSecurityDescriptorSacl(sd.0, &mut present, &mut sacl, &mut defaulted) }
        .context("GetSecurityDescriptorSacl")?;
    let path_w = wide(&path.display().to_string());
    // SAFETY: the path is NUL-terminated and outlives the call; the handle is closed by `Owned`.
    let handle = Owned(
        unsafe {
            CreateFileW(
                PCWSTR(path_w.as_ptr()),
                FILE_READ_ATTRIBUTES.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        }
        .with_context(|| format!("open {} for its label", path.display()))?,
    );
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: a valid handle and a structure to fill.
    unsafe { GetFileInformationByHandle(handle.0, &mut info) }
        .context("GetFileInformationByHandle")?;
    let attributes = FILE_FLAGS_AND_ATTRIBUTES(info.dwFileAttributes);
    if !is_plain(attributes, want_dir) || (!want_dir && info.nNumberOfLinks != 1) {
        anyhow::bail!(
            "{} is not a plain {}",
            path.display(),
            if want_dir { "folder" } else { "file" }
        );
    }
    // SAFETY: the path is NUL-terminated, and `sacl` is null or points into `sd`; both outlive the
    // call.
    unsafe {
        SetNamedSecurityInfoW(
            PCWSTR(path_w.as_ptr()),
            SE_FILE_OBJECT,
            LABEL_SECURITY_INFORMATION,
            None,
            None,
            None,
            Some(sacl.cast_const()),
        )
    }
    .ok()
    .with_context(|| format!("set the integrity label of {}", path.display()))
}

fn set_dacl(path: &Path, sddl: &str, want_dir: bool) -> anyhow::Result<()> {
    let sd = SecurityDescriptor::new(sddl)?;
    let path_w = wide(&path.display().to_string());
    // SAFETY: a NUL-terminated path; the handle is closed by `Owned`.
    let dir = Owned(
        unsafe {
            CreateFileW(
                PCWSTR(path_w.as_ptr()),
                (READ_CONTROL | WRITE_DAC | FILE_READ_ATTRIBUTES).0,
                if want_dir {
                    FILE_SHARE_READ
                } else {
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE
                },
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        }
        .with_context(|| format!("open {}", path.display()))?,
    );
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: a valid handle and a structure to fill.
    unsafe { GetFileInformationByHandle(dir.0, &mut info) }
        .context("GetFileInformationByHandle")?;
    let attributes = FILE_FLAGS_AND_ATTRIBUTES(info.dwFileAttributes);
    if !is_plain(attributes, want_dir) {
        let what = if want_dir { "folder" } else { "file" };
        anyhow::bail!("{} is not a plain {what}", path.display());
    }
    let mut present = windows::core::BOOL::default();
    let mut defaulted = windows::core::BOOL::default();
    let mut dacl = std::ptr::null_mut();
    // SAFETY: `sd` is a valid descriptor; `dacl` points into it.
    unsafe { GetSecurityDescriptorDacl(sd.0, &mut present, &mut dacl, &mut defaulted) }
        .context("GetSecurityDescriptorDacl")?;
    // SAFETY: a valid handle opened with WRITE_DAC, and a DACL that outlives the call.
    unsafe {
        SetSecurityInfo(
            dir.0,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(dacl.cast_const()),
            None,
        )
    }
    .ok()
    .with_context(|| format!("set the permissions of {}", path.display()))
}

/// A security descriptor from SDDL, freed on drop.
struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

impl SecurityDescriptor {
    fn new(sddl: &str) -> anyhow::Result<Self> {
        let sddl = wide(sddl);
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `sddl` is NUL-terminated; `sd` is freed in drop.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
        }
        .context("security descriptor")?;
        Ok(Self(sd))
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::windows::io::{FromRawHandle, IntoRawHandle, OwnedHandle};
    use std::os::windows::process::CommandExt;
    use std::process::{ChildStdin, Command, Stdio};
    use std::time::Instant;

    use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_NORMAL};

    use super::*;

    #[test]
    fn a_command_line_quotes_the_exe_and_each_argument_that_needs_it() {
        let exe = Path::new(r"C:\Program Files\web-stream\ws-host.exe");
        let args = ["service".to_string(), String::new(), r"D:\my data\".into()];
        assert_eq!(
            command_line(exe, &args),
            r#""C:\Program Files\web-stream\ws-host.exe" service "" "D:\my data\\""#
        );
        assert_eq!(command_line(Path::new("a.exe"), &[]), "a.exe");
    }

    #[test]
    fn wide_strings_end_with_a_nul() {
        assert_eq!(wide("aé"), [0x61, 0xe9, 0]);
        assert_eq!(wide(""), [0]);
    }

    #[test]
    fn a_log_goes_on_until_it_is_large_and_then_starts_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.log");
        let old = dir.path().join("host.log.old");
        let write = |text: &str| {
            let mut log = open_log(&path).unwrap();
            log.write_all(text.as_bytes()).unwrap();
        };
        write("one ");
        write("two");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one two");
        assert!(!old.exists());

        let log = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        log.set_len(MAX_LOG).unwrap();
        drop(open_log(&path).unwrap());
        assert!(!old.exists(), "not over the limit yet");
        log.set_len(MAX_LOG + 1).unwrap();
        drop(log);
        write("three");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "three");
        assert_eq!(std::fs::metadata(&old).unwrap().len(), MAX_LOG + 1);
    }

    /// A mistyped one would only fail on a PC with the service, as SYSTEM.
    #[test]
    fn the_security_descriptors_and_sids_are_valid() {
        for sddl in [
            DATA_DIR_SDDL,
            DATA_FILE_SDDL,
            NETWORK_DIR_SDDL,
            NETWORK_DIR_LABEL_SDDL,
            NETWORK_FILE_LABEL_SDDL,
            LINK_SDDL,
        ] {
            assert!(SecurityDescriptor::new(sddl).is_ok(), "{sddl}");
        }
        assert!(SecurityDescriptor::new("D:P(A;;FA;;;nobody)").is_err());
        for sid in [LOW_INTEGRITY_SID, EVERYONE_SID, RESTRICTED_SID] {
            assert!(Sid::new(sid).is_ok(), "{sid}");
        }
        assert!(Sid::new("S-one").is_err());
    }

    #[test]
    fn a_link_is_never_plain() {
        let dir = FILE_ATTRIBUTE_DIRECTORY;
        let link = FILE_ATTRIBUTE_REPARSE_POINT;
        assert!(is_plain(dir, true));
        assert!(!is_plain(dir, false));
        for file in [FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_ARCHIVE] {
            assert!(is_plain(file, false));
            assert!(!is_plain(file, true));
            assert!(!is_plain(file | link, false));
        }
        assert!(!is_plain(dir | link, true));
        assert!(!is_plain(dir | link, false));
    }

    /// Refused before anything is changed.
    #[test]
    fn permissions_go_only_on_the_kind_of_thing_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a");
        std::fs::write(&file, "x").unwrap();
        for e in [
            secure_dir(&file, DATA_DIR_SDDL),
            secure_file(dir.path(), DATA_FILE_SDDL),
            label_dir(&file, NETWORK_DIR_LABEL_SDDL),
            label_file(dir.path(), NETWORK_FILE_LABEL_SDDL),
        ] {
            let e = e.unwrap_err().to_string();
            assert!(e.contains("is not a plain"), "{e}");
        }
        std::fs::write(&file, "still writable").unwrap();
    }

    #[test]
    fn the_alive_pipe_tells_whether_anything_was_written() {
        let (read, write) = alive_pipe().unwrap();
        assert!(!pipe_has_data(&read));
        // SAFETY: an open pipe handle that `file` owns from here on: `write` is forgotten.
        let mut file = unsafe { File::from_raw_handle(write.0.0) };
        std::mem::forget(write);
        file.write_all(&[1]).unwrap();
        assert!(pipe_has_data(&read));
        // Still there once the writer has gone, which is when the service looks.
        drop(file);
        assert!(pipe_has_data(&read));
    }

    /// Far longer than a wait takes that something ends.
    const LONG: Duration = Duration::from_secs(60);
    /// For a wait nothing ends. A failed wait returns after `SUPERVISE_POLL`, so this has to be
    /// longer to tell the two apart.
    const SHORT: Duration = Duration::from_secs(1);

    /// A process that runs until its input is dropped: cmd, reading its commands from there.
    fn child() -> (Child, ChildStdin) {
        let mut process = Command::new("cmd.exe")
            .args(["/d", "/q"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW.0)
            .spawn()
            .unwrap();
        let input = process.stdin.take().unwrap();
        let pid = process.id();
        let process = OwnedHandle::from(process).into_raw_handle();
        let child = Child {
            process: Owned(HANDLE(process)),
            // None: only `kill` uses it.
            job: Owned(HANDLE::default()),
            session: 0,
            pid,
        };
        (child, input)
    }

    /// How long `wait_or` took.
    fn wait_or(child: &Child, signal: Signal, timeout: Duration) -> Duration {
        let start = Instant::now();
        child.wait_or(signal, timeout);
        start.elapsed()
    }

    /// Whether a wait of [`SHORT`] ran its full time, give or take the timer's resolution.
    fn timed_out(took: Duration) -> bool {
        took >= SHORT - Duration::from_millis(100)
    }

    #[test]
    fn a_signal_set_before_the_wait_ends_one_wait() {
        let (child, _input) = child();
        let signal = Signal::new().unwrap();
        signal.set();
        assert!(wait_or(&child, signal, LONG) < LONG / 2);
        assert!(timed_out(wait_or(&child, signal, SHORT)), "used up");
        assert!(!child.wait(Duration::ZERO), "still running");
    }

    #[test]
    fn a_signal_from_another_thread_ends_the_wait() {
        let (child, _input) = child();
        let signal = Signal::new().unwrap();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(200));
                signal.set();
            });
            assert!(wait_or(&child, signal, LONG) < LONG / 2);
        });
        assert!(!child.wait(Duration::ZERO), "still running");
    }

    #[test]
    fn the_process_exiting_ends_the_wait() {
        let (child, input) = child();
        let signal = Signal::new().unwrap();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(200));
                drop(input);
            });
            assert!(wait_or(&child, signal, LONG) < LONG / 2);
        });
        assert!(child.wait(Duration::ZERO), "exited");
    }

    #[test]
    fn a_wait_nothing_ends_times_out() {
        let (child, _input) = child();
        let signal = Signal::new().unwrap();
        assert!(timed_out(wait_or(&child, signal, SHORT)));
        assert!(!child.wait(Duration::ZERO), "still running");
    }
}
