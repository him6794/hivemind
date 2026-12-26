//! The Windows sandbox for the model server.
//!
//! The server and its bridge run in one AppContainer profile that holds no capability, so the container has no
//! network access and can read and write only what the caller grants. Both processes start suspended inside a
//! job object, which limits memory and process count, restricts UI access, and ends both processes when it
//! closes. Process mitigation policies turn off win32k system calls, remote image loads, extension points and
//! dynamic code. The bridge reaches the server on loopback inside the container, and the Worker reaches the
//! bridge only through anonymous pipes, so nothing outside the container can connect to the server.
//!
//! The grants a sandbox holds are reference-counted per path and removed when the last holder drops them.

use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::mem::{size_of, size_of_val, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Mutex, OnceLock, PoisonError};

use windows_sys::core::{PCWSTR, PWSTR};
use windows_sys::Win32::Foundation::{
    LocalFree, SetHandleInformation, GENERIC_READ, GENERIC_WRITE, HANDLE, HANDLE_FLAG_INHERIT,
    INVALID_HANDLE_VALUE, TRUE,
};
use windows_sys::Win32::Security::Authorization::{
    GetNamedSecurityInfoW, SetEntriesInAclW, SetNamedSecurityInfoW, ACCESS_MODE, EXPLICIT_ACCESS_W,
    GRANT_ACCESS, NO_MULTIPLE_TRUSTEE, REVOKE_ACCESS, SE_FILE_OBJECT, TRUSTEE_IS_SID,
    TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
};
use windows_sys::Win32::Security::Isolation::{
    CreateAppContainerProfile, DeriveAppContainerSidFromAppContainerName,
};
use windows_sys::Win32::Security::{
    FreeSid, GetLengthSid, ACL, DACL_SECURITY_INFORMATION, NO_INHERITANCE, SECURITY_ATTRIBUTES,
    SECURITY_CAPABILITIES, SUB_CONTAINERS_AND_OBJECTS_INHERIT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, DELETE, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ,
    FILE_GENERIC_WRITE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicUIRestrictions,
    JobObjectExtendedLimitInformation, SetInformationJobObject, JOBOBJECT_BASIC_UI_RESTRICTIONS,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::SystemServices::JOB_OBJECT_UILIMIT_ALL;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
    InitializeProcThreadAttributeList, ResumeThread, TerminateProcess, UpdateProcThreadAttribute,
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT,
    PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW,
};

/// The AppContainer profile every model server runs in.
pub const PROFILE_NAME: &str = "hivemind.llm.host";

/// `HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS)`: the profile was created earlier.
const ERROR_ALREADY_EXISTS_HRESULT: i32 = 0x8007_00B7_u32 as i32;
/// The exit code `GetExitCodeProcess` reports while a process runs.
const STILL_ACTIVE: u32 = 259;
/// Maximum processes in the job: the server and its bridge.
pub const JOB_PROCESS_LIMIT: u32 = 2;

/// Mitigation policies applied when the processes are created. Bit positions from the Windows SDK (WinBase.h).
/// BLOCK_NON_MICROSOFT_BINARIES is left out on purpose: it would refuse the unsigned engine DLLs.
const MITIGATION_POLICY: u64 = (1 << 28) // WIN32K_SYSTEM_CALL_DISABLE_ALWAYS_ON
    | (1 << 32) // EXTENSION_POINT_DISABLE_ALWAYS_ON
    | (1 << 36) // PROHIBIT_DYNAMIC_CODE_ALWAYS_ON
    | (1 << 52) // IMAGE_LOAD_NO_REMOTE_ALWAYS_ON
    | (1 << 56); // IMAGE_LOAD_NO_LOW_LABEL_ALWAYS_ON

/// Rights for a folder that holds program files.
pub const READ_EXECUTE: u32 = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE;
/// Rights for a file the sandbox only reads.
pub const READ: u32 = FILE_GENERIC_READ;
/// Rights for the scratch folder the sandbox writes into.
pub const MODIFY: u32 = FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE | DELETE;

fn wide(value: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain(Some(0)).collect()
}

fn check(code: u32) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

fn check_bool(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// The SID of the AppContainer profile, copied out of the buffer the API allocated.
#[derive(Clone)]
pub struct ContainerSid {
    bytes: Vec<u8>,
}

impl ContainerSid {
    /// Creates the profile if it does not exist yet, and returns its SID. No capability is granted.
    pub fn ensure(name: &str) -> io::Result<Self> {
        let name = wide(name);
        let mut sid: *mut c_void = ptr::null_mut();
        // SAFETY: the name is a valid null-terminated wide string for the call. The display name and description
        // reuse it. No capabilities are passed, so the profile has no network access.
        let mut hr = unsafe {
            CreateAppContainerProfile(
                name.as_ptr(),
                name.as_ptr(),
                name.as_ptr(),
                ptr::null(),
                0,
                &mut sid,
            )
        };
        if hr == ERROR_ALREADY_EXISTS_HRESULT {
            // SAFETY: as above. The derived SID is allocated by the API and freed below.
            hr = unsafe { DeriveAppContainerSidFromAppContainerName(name.as_ptr(), &mut sid) };
        }
        if hr < 0 {
            return Err(io::Error::other(format!(
                "the AppContainer profile is not available (HRESULT 0x{:08X})",
                hr as u32
            )));
        }
        // SAFETY: `sid` is a valid SID from the API. Its length is read before the copy, and the API's buffer is
        // freed once it has been copied.
        let bytes = unsafe {
            let length = GetLengthSid(sid) as usize;
            let copy = std::slice::from_raw_parts(sid as *const u8, length).to_vec();
            FreeSid(sid);
            copy
        };
        Ok(Self { bytes })
    }

    fn as_psid(&self) -> *mut c_void {
        self.bytes.as_ptr() as *mut c_void
    }
}

/// Sets or removes this SID's ACE on one path. `mode` is `GRANT_ACCESS` or `REVOKE_ACCESS`.
fn set_access(
    path: &Path,
    sid: &ContainerSid,
    mode: ACCESS_MODE,
    mask: u32,
    inheritance: u32,
) -> io::Result<()> {
    let target = wide(path.as_os_str());
    let mut old_acl: *mut ACL = ptr::null_mut();
    let mut descriptor: *mut c_void = ptr::null_mut();
    // SAFETY: `target` is a valid wide path. The out pointers are valid for the write. The descriptor the API
    // returns owns `old_acl`, so it is freed exactly once below.
    let read = unsafe {
        GetNamedSecurityInfoW(
            target.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut old_acl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    check(read)?;

    let result = (|| -> io::Result<()> {
        let entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: mask,
            grfAccessMode: mode,
            grfInheritance: inheritance,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: ptr::null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_UNKNOWN,
                ptstrName: sid.as_psid() as PWSTR,
            },
        };
        let mut new_acl: *mut ACL = ptr::null_mut();
        // SAFETY: the entry and the old ACL are valid for the call. The new ACL is freed below.
        check(unsafe { SetEntriesInAclW(1, &entry, old_acl, &mut new_acl) })?;
        // SAFETY: `target` is valid, and `new_acl` is the ACL the call above produced.
        let applied = check(unsafe {
            SetNamedSecurityInfoW(
                target.as_ptr() as PCWSTR,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                new_acl,
                ptr::null_mut(),
            )
        });
        // SAFETY: `new_acl` came from SetEntriesInAclW, and it is not used after this.
        unsafe { LocalFree(new_acl as *mut c_void) };
        applied
    })();

    // SAFETY: the descriptor came from GetNamedSecurityInfoW, and `old_acl` lives inside it.
    unsafe { LocalFree(descriptor) };
    result
}

/// The rights each live holder asked for on one path. The path's ACE is their union.
type Holders = HashMap<PathBuf, Vec<(u32, u32)>>;

fn holders() -> &'static Mutex<Holders> {
    static HOLDERS: OnceLock<Mutex<Holders>> = OnceLock::new();
    HOLDERS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Writes the path's ACE to match its holders: the union of their rights, or nothing when none is left.
fn apply(path: &Path, sid: &ContainerSid, holding: &[(u32, u32)]) -> io::Result<()> {
    // The revoke can find nothing to remove on a first grant, so its result is not checked.
    let _ = set_access(path, sid, REVOKE_ACCESS, 0, NO_INHERITANCE);
    if holding.is_empty() {
        return Ok(());
    }
    let mask = holding.iter().fold(0u32, |acc, &(mask, _)| acc | mask);
    let inheritance = holding.iter().fold(0u32, |acc, &(_, flags)| acc | flags);
    set_access(path, sid, GRANT_ACCESS, mask, inheritance)
}

/// The grants one sandbox holds. Dropping it releases each of them.
pub struct Grants {
    sid: ContainerSid,
    held: Vec<(PathBuf, u32, u32)>,
}

impl Grants {
    pub fn new(sid: ContainerSid) -> Self {
        Self {
            sid,
            held: Vec::new(),
        }
    }

    /// Grants `mask` on `path`. No folder above it needs a grant: an AppContainer token bypasses traverse
    /// checking. That was verified on C: with no grant on any parent folder (2026-12-02). The code never writes
    /// a drive root's security descriptor, which hung on the development machine.
    pub fn grant(&mut self, path: &Path, mask: u32, inheritance: u32) -> io::Result<()> {
        self.hold(path, mask, inheritance)
    }

    fn hold(&mut self, path: &Path, mask: u32, inheritance: u32) -> io::Result<()> {
        let mut table = holders().lock().unwrap_or_else(PoisonError::into_inner);
        let outcome = {
            let list = table.entry(path.to_path_buf()).or_default();
            list.push((mask, inheritance));
            let outcome = apply(path, &self.sid, list);
            if outcome.is_err() {
                list.pop();
            }
            outcome
        };
        if let Err(error) = outcome {
            if table.get(path).is_some_and(Vec::is_empty) {
                table.remove(path);
            }
            return Err(error);
        }
        self.held.push((path.to_path_buf(), mask, inheritance));
        Ok(())
    }
}

impl Drop for Grants {
    fn drop(&mut self) {
        let mut table = holders().lock().unwrap_or_else(PoisonError::into_inner);
        for (path, mask, inheritance) in self.held.drain(..) {
            let Some(list) = table.get_mut(&path) else {
                continue;
            };
            if let Some(index) = list.iter().position(|entry| *entry == (mask, inheritance)) {
                list.swap_remove(index);
            }
            if list.is_empty() {
                table.remove(&path);
                let _ = set_access(&path, &self.sid, REVOKE_ACCESS, 0, NO_INHERITANCE);
            } else {
                let _ = apply(&path, &self.sid, list);
            }
        }
    }
}

/// A job object. It limits the processes bound to it and ends them when the last handle closes.
pub struct Job {
    handle: OwnedHandle,
}

impl Job {
    /// A job with a total memory limit, a process limit, and no UI access.
    pub fn new(memory_limit_bytes: u64, active_processes: u32) -> io::Result<Self> {
        // SAFETY: null attributes and a null name create an unnamed job.
        let raw = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a new handle that nothing else owns.
        let handle = unsafe { OwnedHandle::from_raw_handle(raw as RawHandle) };
        // SAFETY: a zeroed limit struct is valid, and its fields are set before use.
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
            | JOB_OBJECT_LIMIT_JOB_MEMORY;
        limits.BasicLimitInformation.ActiveProcessLimit = active_processes;
        limits.JobMemoryLimit = memory_limit_bytes as usize;
        set_job_info(&handle, JobObjectExtendedLimitInformation, &limits)?;
        let ui = JOBOBJECT_BASIC_UI_RESTRICTIONS {
            UIRestrictionsClass: JOB_OBJECT_UILIMIT_ALL,
        };
        set_job_info(&handle, JobObjectBasicUIRestrictions, &ui)?;
        Ok(Self { handle })
    }
}

fn set_job_info<T>(
    job: &OwnedHandle,
    class: windows_sys::Win32::System::JobObjects::JOBOBJECTINFOCLASS,
    info: &T,
) -> io::Result<()> {
    // SAFETY: `info` is a plain struct, and the length passed is its size. The job handle is valid.
    check_bool(unsafe {
        SetInformationJobObject(
            job.as_raw_handle() as HANDLE,
            class,
            info as *const T as *const c_void,
            size_of::<T>() as u32,
        )
    })
}

/// An anonymous pipe as `(read end, write end)`. Both ends are inheritable until `keep_private` is applied.
pub fn anonymous_pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let attributes = inheritable();
    let mut read: HANDLE = ptr::null_mut();
    let mut write: HANDLE = ptr::null_mut();
    // SAFETY: both out pointers are valid for the write, and the attributes live for the call.
    check_bool(unsafe { CreatePipe(&mut read, &mut write, &attributes, 0) })?;
    // SAFETY: both handles were just created, and nothing else owns them.
    Ok(unsafe {
        (
            OwnedHandle::from_raw_handle(read as RawHandle),
            OwnedHandle::from_raw_handle(write as RawHandle),
        )
    })
}

/// Stops a handle from being inherited by processes started later.
pub fn keep_private(handle: &OwnedHandle) -> io::Result<()> {
    // SAFETY: the handle is valid for as long as `handle` lives.
    check_bool(unsafe {
        SetHandleInformation(handle.as_raw_handle() as HANDLE, HANDLE_FLAG_INHERIT, 0)
    })
}

fn inheritable() -> SECURITY_ATTRIBUTES {
    SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: ptr::null_mut(),
        bInheritHandle: TRUE,
    }
}

/// The null device, as an inheritable handle, for a child's stdin or an unused output.
fn null_device() -> io::Result<OwnedHandle> {
    let path = wide("NUL");
    let attributes = inheritable();
    // SAFETY: `path` is a valid wide string for the call, and the attributes live for the call.
    let raw = unsafe {
        CreateFileW(
            path.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &attributes,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the handle was just created, and nothing else owns it.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw as RawHandle) })
}

/// The list of attributes a process is created with. It is freed when dropped.
struct AttributeList {
    buffer: Vec<u8>,
}

impl AttributeList {
    fn new(count: u32) -> io::Result<Self> {
        let mut size: usize = 0;
        // SAFETY: a null list with a size out pointer only reports the size needed.
        unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), count, 0, &mut size) };
        let mut buffer = vec![0u8; size];
        let list = buffer.as_mut_ptr() as *mut c_void;
        // SAFETY: `buffer` is `size` bytes, as the call above reported.
        check_bool(unsafe { InitializeProcThreadAttributeList(list, count, 0, &mut size) })?;
        Ok(Self { buffer })
    }

    fn as_list(&self) -> *mut c_void {
        self.buffer.as_ptr() as *mut c_void
    }

    fn set<T>(&mut self, attribute: u32, value: &mut T) -> io::Result<()> {
        // SAFETY: `value` lives until the process is created, which is before this list is dropped.
        check_bool(unsafe {
            UpdateProcThreadAttribute(
                self.as_list(),
                0,
                attribute as usize,
                value as *mut T as *const c_void,
                size_of::<T>(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        })
    }

    fn set_slice<T>(&mut self, attribute: u32, values: &[T]) -> io::Result<()> {
        // SAFETY: `values` lives until the process is created, which is before this list is dropped.
        check_bool(unsafe {
            UpdateProcThreadAttribute(
                self.as_list(),
                0,
                attribute as usize,
                values.as_ptr() as *const c_void,
                size_of_val(values),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        })
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        // SAFETY: the list was initialized in `new`, and it is deleted once.
        unsafe { DeleteProcThreadAttributeList(self.as_list()) };
    }
}

/// Quotes one argument the way the C runtime splits a command line.
pub fn quote_argument(argument: &str) -> String {
    if !argument.is_empty() && !argument.contains([' ', '\t', '"']) {
        return argument.to_owned();
    }
    let mut quoted = String::from("\"");
    let mut backslashes = 0;
    for character in argument.chars() {
        match character {
            '\\' => backslashes += 1,
            '"' => {
                quoted.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            _ => {
                quoted.extend(std::iter::repeat_n('\\', backslashes));
                backslashes = 0;
                quoted.push(character);
            }
        }
    }
    quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
    quoted.push('"');
    quoted
}

/// The environment block a process is created with: `NAME=value` pairs, each ended by NUL, and one more NUL.
pub fn environment_block(pairs: &[(String, String)]) -> Vec<u16> {
    let mut block = Vec::new();
    for (name, value) in pairs {
        block.extend(format!("{name}={value}").encode_utf16());
        block.push(0);
    }
    block.push(0);
    block
}

/// One process to start in the container.
struct Spawn<'a> {
    program: &'a Path,
    args: &'a [String],
    env: &'a [(String, String)],
    cwd: &'a Path,
    stdin: RawHandle,
    stdout: RawHandle,
    stderr: RawHandle,
}

/// Starts a process in the container and binds it to `job`. It starts suspended, so the job owns it before it runs.
fn start_in_container(job: &Job, sid: &ContainerSid, spawn: &Spawn) -> io::Result<OwnedHandle> {
    let command_line_text = std::iter::once(spawn.program.to_string_lossy().into_owned())
        .chain(spawn.args.iter().cloned())
        .map(|argument| quote_argument(&argument))
        .collect::<Vec<_>>()
        .join(" ");
    let mut command_line = wide(command_line_text);
    let mut environment = environment_block(spawn.env);
    let mut inherited: Vec<HANDLE> = Vec::new();
    for raw in [spawn.stdin, spawn.stdout, spawn.stderr] {
        let handle = raw as HANDLE;
        if !inherited.contains(&handle) {
            inherited.push(handle);
        }
    }

    let mut capabilities = SECURITY_CAPABILITIES {
        AppContainerSid: sid.as_psid(),
        Capabilities: ptr::null_mut(),
        CapabilityCount: 0,
        Reserved: 0,
    };
    let mut mitigation: u64 = MITIGATION_POLICY;
    let mut attributes = AttributeList::new(3)?;
    attributes.set(
        PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
        &mut capabilities,
    )?;
    attributes.set_slice(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &inherited)?;
    attributes.set(PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY, &mut mitigation)?;

    // SAFETY: a zeroed startup struct is valid, and the fields used are set below.
    let mut startup: STARTUPINFOEXW = unsafe { zeroed() };
    startup.StartupInfo = STARTUPINFOW {
        cb: size_of::<STARTUPINFOEXW>() as u32,
        dwFlags: STARTF_USESTDHANDLES,
        hStdInput: spawn.stdin as HANDLE,
        hStdOutput: spawn.stdout as HANDLE,
        hStdError: spawn.stderr as HANDLE,
        ..unsafe { zeroed() }
    };
    startup.lpAttributeList = attributes.as_list();

    let application = wide(spawn.program.as_os_str());
    let cwd = wide(spawn.cwd.as_os_str());
    // SAFETY: a zeroed process-information struct is valid, and the API fills it in.
    let mut info: PROCESS_INFORMATION = unsafe { zeroed() };
    let flags = EXTENDED_STARTUPINFO_PRESENT
        | CREATE_UNICODE_ENVIRONMENT
        | CREATE_NO_WINDOW
        | CREATE_SUSPENDED;
    // SAFETY: every buffer passed lives until the call returns. The startup struct is an extended one, and the
    // flag says so.
    check_bool(unsafe {
        CreateProcessW(
            application.as_ptr(),
            command_line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            TRUE,
            flags,
            environment.as_mut_ptr() as *const c_void,
            cwd.as_ptr(),
            &startup as *const STARTUPINFOEXW as *const STARTUPINFOW,
            &mut info,
        )
    })?;
    // SAFETY: the API returned these two handles to us, and nothing else owns them.
    let process = unsafe { OwnedHandle::from_raw_handle(info.hProcess as RawHandle) };
    let thread = unsafe { OwnedHandle::from_raw_handle(info.hThread as RawHandle) };

    // SAFETY: the job and the process handle are valid. A process that cannot join the job must not run.
    if let Err(error) = check_bool(unsafe {
        AssignProcessToJobObject(job.handle.as_raw_handle() as HANDLE, info.hProcess)
    }) {
        // SAFETY: the process is still suspended and owned by us.
        unsafe { TerminateProcess(info.hProcess, 1) };
        return Err(error);
    }
    // SAFETY: the thread handle is valid and suspended.
    if unsafe { ResumeThread(info.hThread) } == u32::MAX {
        let error = io::Error::last_os_error();
        // SAFETY: the process is ours, and it never ran.
        unsafe { TerminateProcess(info.hProcess, 1) };
        return Err(error);
    }
    drop(thread);
    Ok(process)
}

/// Everything the server needs to start in the sandbox.
pub struct Plan<'a> {
    pub server_program: &'a Path,
    pub server_args: &'a [String],
    pub bridge_program: &'a Path,
    pub bridge_port: u16,
    /// The folder with the engine and its DLLs, and the bridge. Read and execute only.
    pub runtime_dir: &'a Path,
    /// Files the server reads, such as the model and the API key file. Read only.
    pub read_files: &'a [PathBuf],
    /// The folder the server writes into, and its working folder.
    pub scratch_dir: &'a Path,
    pub memory_limit_bytes: u64,
}

/// A running sandbox: the server, its bridge, and the Worker's ends of the bridge's pipes.
pub struct Sandbox {
    pub server: OwnedHandle,
    pub bridge: OwnedHandle,
    pub job: Job,
    pub grants: Grants,
    /// The Worker writes to the bridge's stdin here.
    pub to_bridge: File,
    /// The Worker reads the bridge's stdout here.
    pub from_bridge: File,
    /// The Worker reads the server's and the bridge's output here.
    pub log: File,
}

/// Starts the server and its bridge in the sandbox, with the grants and limits in `plan`.
pub fn start(plan: &Plan) -> io::Result<Sandbox> {
    let sid = ContainerSid::ensure(PROFILE_NAME)?;
    let mut grants = Grants::new(sid.clone());
    grants.grant(
        plan.runtime_dir,
        READ_EXECUTE,
        SUB_CONTAINERS_AND_OBJECTS_INHERIT,
    )?;
    for file in plan.read_files {
        grants.grant(file, READ, NO_INHERITANCE)?;
    }
    grants.grant(plan.scratch_dir, MODIFY, SUB_CONTAINERS_AND_OBJECTS_INHERIT)?;

    let job = Job::new(plan.memory_limit_bytes, JOB_PROCESS_LIMIT)?;
    let (bridge_stdin_read, bridge_stdin) = anonymous_pipe()?;
    let (bridge_stdout, bridge_stdout_write) = anonymous_pipe()?;
    let (log, log_write) = anonymous_pipe()?;
    keep_private(&bridge_stdin)?;
    keep_private(&bridge_stdout)?;
    keep_private(&log)?;

    let nul = null_device()?;
    let environment = sandbox_environment(plan.runtime_dir, plan.scratch_dir);
    let server = start_in_container(
        &job,
        &sid,
        &Spawn {
            program: plan.server_program,
            args: plan.server_args,
            env: &environment,
            cwd: plan.scratch_dir,
            stdin: nul.as_raw_handle(),
            stdout: log_write.as_raw_handle(),
            stderr: log_write.as_raw_handle(),
        },
    )?;
    let bridge_args = vec!["--port".to_owned(), plan.bridge_port.to_string()];
    let bridge = start_in_container(
        &job,
        &sid,
        &Spawn {
            program: plan.bridge_program,
            args: &bridge_args,
            env: &environment,
            cwd: plan.scratch_dir,
            stdin: bridge_stdin_read.as_raw_handle(),
            stdout: bridge_stdout_write.as_raw_handle(),
            stderr: log_write.as_raw_handle(),
        },
    )?;
    // The children hold their own copies. The Worker's copies of their pipe ends are closed here, so the Worker
    // reads end of file once a child exits.
    drop((nul, bridge_stdin_read, bridge_stdout_write, log_write));

    Ok(Sandbox {
        server,
        bridge,
        job,
        grants,
        to_bridge: File::from(bridge_stdin),
        from_bridge: File::from(bridge_stdout),
        log: File::from(log),
    })
}

/// What a process that only uses its stdin and stdout needs to start in the sandbox.
pub struct PipePlan<'a> {
    pub program: &'a Path,
    pub args: &'a [String],
    /// The folder with the engine and its DLLs. Read and execute only.
    pub runtime_dir: &'a Path,
    /// Files the process reads. Read only.
    pub read_files: &'a [PathBuf],
    /// The folder the process may write into, and its working folder.
    pub scratch_dir: &'a Path,
    pub memory_limit_bytes: u64,
}

/// A running sandbox of one process, with the Worker's ends of its pipes.
pub struct PipeSandbox {
    pub job: Job,
    pub grants: Grants,
    pub stdin: File,
    pub stdout: File,
    pub log: File,
}

/// Starts one process in the sandbox that is reached over its stdin and stdout only.
pub fn start_piped(plan: &PipePlan) -> io::Result<PipeSandbox> {
    let sid = ContainerSid::ensure(PROFILE_NAME)?;
    let mut grants = Grants::new(sid.clone());
    grants.grant(
        plan.runtime_dir,
        READ_EXECUTE,
        SUB_CONTAINERS_AND_OBJECTS_INHERIT,
    )?;
    for file in plan.read_files {
        grants.grant(file, READ, NO_INHERITANCE)?;
    }
    grants.grant(plan.scratch_dir, MODIFY, SUB_CONTAINERS_AND_OBJECTS_INHERIT)?;

    let job = Job::new(plan.memory_limit_bytes, 1)?;
    let (stdin_read, stdin) = anonymous_pipe()?;
    let (stdout, stdout_write) = anonymous_pipe()?;
    let (log, log_write) = anonymous_pipe()?;
    keep_private(&stdin)?;
    keep_private(&stdout)?;
    keep_private(&log)?;
    // The process handle is not kept: the job ends the process, and its stdout reports the end.
    start_in_container(
        &job,
        &sid,
        &Spawn {
            program: plan.program,
            args: plan.args,
            env: &sandbox_environment(plan.runtime_dir, plan.scratch_dir),
            cwd: plan.scratch_dir,
            stdin: stdin_read.as_raw_handle(),
            stdout: stdout_write.as_raw_handle(),
            stderr: log_write.as_raw_handle(),
        },
    )?;
    // The child holds its own copies, so the Worker reads end of file once it exits.
    drop((stdin_read, stdout_write, log_write));

    Ok(PipeSandbox {
        job,
        grants,
        stdin: File::from(stdin),
        stdout: File::from(stdout),
        log: File::from(log),
    })
}

/// The few variables the sandboxed processes see. The Worker's own environment is not passed on.
fn sandbox_environment(runtime_dir: &Path, scratch_dir: &Path) -> Vec<(String, String)> {
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_owned());
    let path = format!("{};{}\\System32", runtime_dir.display(), system_root);
    let scratch = scratch_dir.display().to_string();
    vec![
        ("SystemRoot".to_owned(), system_root),
        ("PATH".to_owned(), path),
        ("TEMP".to_owned(), scratch.clone()),
        ("TMP".to_owned(), scratch),
    ]
}

/// The exit code of a process, or `None` while it still runs.
pub fn exit_code(process: &OwnedHandle) -> io::Result<Option<u32>> {
    let mut code: u32 = 0;
    // SAFETY: the process handle is valid, and the out pointer is valid for the write.
    check_bool(unsafe { GetExitCodeProcess(process.as_raw_handle() as HANDLE, &mut code) })?;
    Ok(if code == STILL_ACTIVE {
        None
    } else {
        Some(code)
    })
}

/// Ends a process. Failure is ignored: the job ends it when the sandbox is dropped anyway.
pub fn terminate(process: &OwnedHandle) {
    // SAFETY: the process handle is valid for the call.
    unsafe { TerminateProcess(process.as_raw_handle() as HANDLE, 1) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_quoted_the_way_the_c_runtime_splits_them() {
        assert_eq!(quote_argument("plain"), "plain");
        assert_eq!(quote_argument(""), "\"\"");
        assert_eq!(quote_argument(r"C:\a b\c.exe"), r#""C:\a b\c.exe""#);
        assert_eq!(quote_argument(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quote_argument(r"trail\"), r"trail\");
        assert_eq!(quote_argument(r"x y\"), r#""x y\\""#);
    }

    #[test]
    fn the_environment_block_ends_with_an_empty_entry() {
        let block = environment_block(&[("A".to_owned(), "1".to_owned())]);
        let text: Vec<u16> = "A=1".encode_utf16().chain([0, 0]).collect();
        assert_eq!(block, text);
    }

    #[test]
    fn the_mitigation_bits_match_the_sdk_values() {
        assert_eq!(
            MITIGATION_POLICY & (1 << 44),
            0,
            "unsigned engine DLLs stay loadable"
        );
        assert_ne!(MITIGATION_POLICY & (1 << 28), 0);
        assert_ne!(MITIGATION_POLICY & (1 << 56), 0);
    }
}
