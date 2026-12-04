//! Windows restricted-token materialization.
//!
//! Every Win32 failure returns before `CreateProcessAsUserW`. This file has no unrestricted
//! spawn path: a missing token, a failed grant, or a failed integrity change is an error, and the
//! caller prints `windows-acl-run:` and exits 127.

use std::ffi::c_void;
use std::path::Path;

use super::windows_acl::{AclMode, ExplicitAccess, GRANT_MASK, PreparedRun, WORLD_DELETE_CHILD};

const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
const TOKEN_ASSIGN_PRIMARY: u32 = 0x0001;
const TOKEN_DUPLICATE: u32 = 0x0002;
const TOKEN_QUERY: u32 = 0x0008;
const TOKEN_ADJUST_DEFAULT: u32 = 0x0080;
const SE_GROUP_LOGON_ID: u32 = 0xC000_0000;
const DISABLE_MAX_PRIVILEGE: u32 = 0x1;
const WRITE_RESTRICTED: u32 = 0x8;
const WIN_WORLD_SID: i32 = 1;
const WIN_LOW_LABEL_SID: i32 = 66;
const TOKEN_GROUPS: i32 = 2;
const TOKEN_DEFAULT_DACL: i32 = 6;
const TOKEN_INTEGRITY_LEVEL: i32 = 25;
const SE_GROUP_INTEGRITY: u32 = 0x0000_0020;
const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
const LABEL_SECURITY_INFORMATION: u32 = 0x0000_0010;
const SE_FILE_OBJECT: i32 = 1;
const GRANT_ACCESS: u32 = 1;
const DENY_ACCESS: u32 = 3;
const REVOKE_ACCESS: u32 = 4;
const SUB_CONTAINERS_AND_OBJECTS_INHERIT: u32 = 0x3;
const CONTAINER_INHERIT_ACE: u32 = 0x2;
const ACL_REVISION: u32 = 2;
const LPTR: u32 = 0x0040;
const SYSTEM_MANDATORY_LABEL_NO_WRITE_UP: u32 = 0x1;
const SUB_CONTAINERS_AND_OBJECTS_INHERIT_ACE: u32 = 0x3;
const SECURITY_MAX_SID_SIZE: u32 = 68;
const INVALID_HANDLE: isize = -1;
const WAIT_OBJECT_0: u32 = 0;
const CREATE_UNICODE_ENVIRONMENT: u32 = 0x0000_0400;
const STARTF_USESTDHANDLES: u32 = 0x0000_0100;
const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;

type Handle = *mut c_void;

#[repr(C)]
struct SidAndAttributes {
    sid: *mut c_void,
    attributes: u32,
}

#[repr(C)]
struct StartupInfoW {
    cb: u32,
    reserved: *mut u16,
    desktop: *mut u16,
    title: *mut u16,
    x: u32,
    y: u32,
    x_size: u32,
    y_size: u32,
    x_count_chars: u32,
    y_count_chars: u32,
    fill_attribute: u32,
    flags: u32,
    show_window: u16,
    cb_reserved2: u16,
    lp_reserved2: *mut u8,
    std_input: Handle,
    std_output: Handle,
    std_error: Handle,
}

#[repr(C)]
struct ProcessInformation {
    process: Handle,
    thread: Handle,
    process_id: u32,
    thread_id: u32,
}

#[link(name = "kernel32")]
#[link(name = "advapi32")]
unsafe extern "system" {
    fn GetCurrentProcessId() -> u32;
    fn OpenProcess(access: u32, inherit: i32, process_id: u32) -> Handle;
    fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
    fn CloseHandle(handle: Handle) -> i32;
    fn GetLastError() -> u32;
    fn LocalAlloc(flags: u32, bytes: usize) -> *mut c_void;
    fn LocalFree(memory: *mut c_void) -> *mut c_void;
    fn GetLengthSid(sid: *mut c_void) -> u32;
    fn CopySid(destination_length: u32, destination: *mut c_void, source: *mut c_void) -> i32;
    fn IsValidSid(sid: *mut c_void) -> i32;
    fn CreateWellKnownSid(
        sid_type: i32,
        domain: *mut c_void,
        sid: *mut c_void,
        size: *mut u32,
    ) -> i32;
    fn ConvertStringSidToSidW(string: *const u16, sid: *mut *mut c_void) -> i32;
    fn GetTokenInformation(
        token: Handle,
        class: i32,
        information: *mut c_void,
        length: u32,
        needed: *mut u32,
    ) -> i32;
    fn SetTokenInformation(token: Handle, class: i32, information: *mut c_void, length: u32)
    -> i32;
    fn CreateRestrictedToken(
        existing: Handle,
        flags: u32,
        disable_count: u32,
        disable: *mut c_void,
        delete_count: u32,
        delete_privileges: *mut c_void,
        restrict_count: u32,
        restrict: *const SidAndAttributes,
        new_token: *mut Handle,
    ) -> i32;
    fn InitializeAcl(acl: *mut c_void, length: u32, revision: u32) -> i32;
    fn AddMandatoryAce(
        acl: *mut c_void,
        revision: u32,
        flags: u32,
        policy: u32,
        sid: *mut c_void,
    ) -> i32;
    fn SetEntriesInAclW(
        count: u32,
        entries: *const ExplicitAccess,
        old: *mut c_void,
        new_acl: *mut *mut c_void,
    ) -> u32;
    fn GetNamedSecurityInfoW(
        name: *const u16,
        object_type: i32,
        information: u32,
        owner: *mut *mut c_void,
        group: *mut *mut c_void,
        dacl: *mut *mut c_void,
        sacl: *mut *mut c_void,
        descriptor: *mut *mut c_void,
    ) -> u32;
    fn SetNamedSecurityInfoW(
        name: *mut u16,
        object_type: i32,
        information: u32,
        owner: *mut c_void,
        group: *mut c_void,
        dacl: *mut c_void,
        sacl: *mut c_void,
    ) -> u32;
    fn GetStdHandle(kind: u32) -> Handle;
    fn SetHandleInformation(handle: Handle, mask: u32, flags: u32) -> i32;
    fn CreateProcessAsUserW(
        token: Handle,
        application: *const u16,
        command: *mut u16,
        process_attributes: *mut c_void,
        thread_attributes: *mut c_void,
        inherit_handles: i32,
        creation_flags: u32,
        environment: *mut c_void,
        cwd: *const u16,
        startup: *mut StartupInfoW,
        information: *mut ProcessInformation,
    ) -> i32;
    fn WaitForSingleObject(handle: Handle, millis: u32) -> u32;
    fn GetExitCodeProcess(process: Handle, code: *mut u32) -> i32;
    fn SetEnvironmentVariableW(name: *const u16, value: *const u16) -> i32;
}

struct Owned(Handle);

impl Owned {
    fn new(handle: Handle) -> Result<Self, String> {
        if handle.is_null() || handle as isize == INVALID_HANDLE {
            return Err(format!("Win32 {}: null handle", unsafe { GetLastError() }));
        }
        Ok(Self(handle))
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CloseHandle(self.0) };
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn win32_error(api: &str) -> String {
    format!("{api} failed (Win32 {})", unsafe { GetLastError() })
}

fn well_known(kind: i32) -> Result<*mut c_void, String> {
    let sid = unsafe { LocalAlloc(LPTR, SECURITY_MAX_SID_SIZE as usize) };
    if sid.is_null() {
        return Err(win32_error("LocalAlloc"));
    }
    let mut size = SECURITY_MAX_SID_SIZE;
    let created = unsafe { CreateWellKnownSid(kind, std::ptr::null_mut(), sid, &mut size) };
    if created == 0 || unsafe { IsValidSid(sid) } == 0 {
        unsafe { LocalFree(sid) };
        return Err(win32_error("CreateWellKnownSid"));
    }
    Ok(sid)
}

fn parse_sid(text: &str) -> Result<*mut c_void, String> {
    let mut sid = std::ptr::null_mut();
    let encoded = wide(text);
    if unsafe { ConvertStringSidToSidW(encoded.as_ptr(), &mut sid) } == 0 || sid.is_null() {
        return Err(format!("ConvertStringSidToSidW failed for {text}"));
    }
    Ok(sid)
}

fn free_sid(sid: *mut c_void) {
    if !sid.is_null() {
        unsafe { LocalFree(sid) };
    }
}

fn current_token() -> Result<Owned, String> {
    let process = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION, 0, GetCurrentProcessId()) };
    let process = Owned::new(process).map_err(|_| win32_error("OpenProcess"))?;
    let mut token = std::ptr::null_mut();
    let access = TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ADJUST_DEFAULT | TOKEN_ASSIGN_PRIMARY;
    if unsafe { OpenProcessToken(process.0, access, &mut token) } == 0 {
        return Err(win32_error("OpenProcessToken"));
    }
    Owned::new(token).map_err(|_| win32_error("OpenProcessToken"))
}

fn logon_sid(token: Handle) -> Result<*mut c_void, String> {
    let mut needed = 0u32;
    unsafe {
        GetTokenInformation(token, TOKEN_GROUPS, std::ptr::null_mut(), 0, &mut needed);
    }
    if needed < 4 {
        return Err(win32_error("GetTokenInformation TokenGroups"));
    }
    let mut buffer = vec![0u8; needed as usize];
    if unsafe {
        GetTokenInformation(
            token,
            TOKEN_GROUPS,
            buffer.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    } == 0
    {
        return Err(win32_error("GetTokenInformation TokenGroups"));
    }
    let count = u32::from_le_bytes(buffer[0..4].try_into().expect("count"));
    for index in 0..count {
        let base = 8 + index as usize * 16;
        if base + 12 > buffer.len() {
            break;
        }
        let sid = usize::from_le_bytes(buffer[base..base + 8].try_into().expect("pointer"))
            as *mut c_void;
        let attributes = u32::from_le_bytes(buffer[base + 8..base + 12].try_into().expect("attr"));
        if attributes & SE_GROUP_LOGON_ID != SE_GROUP_LOGON_ID || sid.is_null() {
            continue;
        }
        let length = unsafe { GetLengthSid(sid) };
        if length == 0 {
            return Err(win32_error("GetLengthSid"));
        }
        let copy = unsafe { LocalAlloc(LPTR, length as usize) };
        if copy.is_null() || unsafe { CopySid(length, copy, sid) } == 0 {
            free_sid(copy);
            return Err(win32_error("CopySid"));
        }
        return Ok(copy);
    }
    Err("CreateRestrictedToken prerequisite failed: no logon SID".to_owned())
}

fn grant_or_revoke(
    path: &Path,
    capability: *mut c_void,
    world: *mut c_void,
    low: *mut c_void,
    revoke: bool,
) -> Result<(), String> {
    let encoded = wide(&path.display().to_string());
    let mut owner = std::ptr::null_mut();
    let mut group = std::ptr::null_mut();
    let mut dacl = std::ptr::null_mut();
    let mut sacl = std::ptr::null_mut();
    let mut descriptor = std::ptr::null_mut();
    let read = unsafe {
        GetNamedSecurityInfoW(
            encoded.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION,
            &mut owner,
            &mut group,
            &mut dacl,
            &mut sacl,
            &mut descriptor,
        )
    };
    if read != 0 {
        return Err(format!("GetNamedSecurityInfoW failed (Win32 {read})"));
    }
    let entries = if revoke {
        vec![ExplicitAccess::new(
            capability as u64,
            REVOKE_ACCESS,
            0,
            SUB_CONTAINERS_AND_OBJECTS_INHERIT,
        )]
    } else {
        vec![
            ExplicitAccess::new(
                world as u64,
                DENY_ACCESS,
                WORLD_DELETE_CHILD,
                CONTAINER_INHERIT_ACE,
            ),
            ExplicitAccess::new(
                capability as u64,
                GRANT_ACCESS,
                GRANT_MASK,
                SUB_CONTAINERS_AND_OBJECTS_INHERIT,
            ),
        ]
    };
    let mut merged = std::ptr::null_mut();
    let merge =
        unsafe { SetEntriesInAclW(entries.len() as u32, entries.as_ptr(), dacl, &mut merged) };
    if merge != 0 || merged.is_null() {
        free_sid(descriptor);
        return Err(format!("SetEntriesInAclW failed (Win32 {merge})"));
    }
    let label = if revoke {
        std::ptr::null_mut()
    } else {
        match low_label(low) {
            Ok(label) => label,
            Err(error) => {
                free_sid(descriptor);
                free_sid(merged);
                return Err(error);
            }
        }
    };
    let mut mutable_name = encoded.clone();
    // Keep an existing Low label on revoke. Removing it requires proving that no other
    // capability grant remains on the directory; keeping it is harmless and fail-closed.
    let information = if revoke {
        DACL_SECURITY_INFORMATION
    } else {
        DACL_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION
    };
    let applied = unsafe {
        SetNamedSecurityInfoW(
            mutable_name.as_mut_ptr(),
            SE_FILE_OBJECT,
            information,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            merged,
            label,
        )
    };
    free_sid(descriptor);
    free_sid(merged);
    free_sid(label);
    if applied != 0 {
        return Err(format!("SetNamedSecurityInfoW failed (Win32 {applied})"));
    }
    Ok(())
}

fn low_label(low: *mut c_void) -> Result<*mut c_void, String> {
    let sid_length = unsafe { GetLengthSid(low) };
    if sid_length == 0 {
        return Err(win32_error("GetLengthSid"));
    }
    let length = 8 + 8 + sid_length;
    let acl = unsafe { LocalAlloc(LPTR, length as usize) };
    if acl.is_null() {
        return Err(win32_error("LocalAlloc"));
    }
    if unsafe { InitializeAcl(acl, length, ACL_REVISION) } == 0
        || unsafe {
            AddMandatoryAce(
                acl,
                ACL_REVISION,
                SUB_CONTAINERS_AND_OBJECTS_INHERIT_ACE,
                SYSTEM_MANDATORY_LABEL_NO_WRITE_UP,
                low,
            )
        } == 0
    {
        free_sid(acl);
        return Err(win32_error("AddMandatoryAce"));
    }
    Ok(acl)
}

fn restricted_token(current: Handle, restricting: &[*mut c_void]) -> Result<Owned, String> {
    let packed: Vec<SidAndAttributes> = restricting
        .iter()
        .map(|sid| SidAndAttributes {
            sid: *sid,
            attributes: 0,
        })
        .collect();
    let mut created = std::ptr::null_mut();
    let ok = unsafe {
        CreateRestrictedToken(
            current,
            DISABLE_MAX_PRIVILEGE | WRITE_RESTRICTED,
            0,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            packed.len() as u32,
            packed.as_ptr(),
            &mut created,
        )
    };
    if ok == 0 {
        return Err(win32_error("CreateRestrictedToken"));
    }
    Owned::new(created).map_err(|_| win32_error("CreateRestrictedToken"))
}

fn lower_integrity(token: Handle, low: *mut c_void) -> Result<(), String> {
    let mut info = [0u8; 16];
    info[..8].copy_from_slice(&(low as u64).to_le_bytes());
    info[8..12].copy_from_slice(&SE_GROUP_INTEGRITY.to_le_bytes());
    if unsafe {
        SetTokenInformation(
            token,
            TOKEN_INTEGRITY_LEVEL,
            info.as_mut_ptr().cast(),
            info.len() as u32,
        )
    } == 0
    {
        return Err(win32_error("SetTokenInformation TokenIntegrityLevel"));
    }
    Ok(())
}

fn default_dacl(token: Handle, sid: *mut c_void) -> Result<(), String> {
    let mut needed = 0u32;
    unsafe {
        GetTokenInformation(
            token,
            TOKEN_DEFAULT_DACL,
            std::ptr::null_mut(),
            0,
            &mut needed,
        );
    }
    if needed == 0 {
        return Err(win32_error("GetTokenInformation TokenDefaultDacl"));
    }
    let mut current = vec![0u8; needed as usize];
    if unsafe {
        GetTokenInformation(
            token,
            TOKEN_DEFAULT_DACL,
            current.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    } == 0
    {
        return Err(win32_error("GetTokenInformation TokenDefaultDacl"));
    }
    let old = usize::from_le_bytes(current[..8].try_into().expect("pointer")) as *mut c_void;
    if old.is_null() {
        return Err("restricted token has no default DACL".to_owned());
    }
    let entry = ExplicitAccess::new(
        sid as u64,
        GRANT_ACCESS,
        0x1F_01FF,
        SUB_CONTAINERS_AND_OBJECTS_INHERIT,
    );
    let mut merged = std::ptr::null_mut();
    let merge = unsafe { SetEntriesInAclW(1, &entry, old, &mut merged) };
    if merge != 0 || merged.is_null() {
        return Err(format!("SetEntriesInAclW failed (Win32 {merge})"));
    }
    let mut info = (merged as u64).to_le_bytes();
    let set = unsafe {
        SetTokenInformation(
            token,
            TOKEN_DEFAULT_DACL,
            info.as_mut_ptr().cast(),
            info.len() as u32,
        )
    };
    free_sid(merged);
    if set == 0 {
        return Err(win32_error("SetTokenInformation TokenDefaultDacl"));
    }
    Ok(())
}

fn spawn(token: Handle, run: &PreparedRun) -> Result<i32, String> {
    let command = wide(&run.command_line);
    let cwd = wide(&run.cwd);
    let mut startup = StartupInfoW {
        cb: std::mem::size_of::<StartupInfoW>() as u32,
        reserved: std::ptr::null_mut(),
        desktop: std::ptr::null_mut(),
        title: std::ptr::null_mut(),
        x: 0,
        y: 0,
        x_size: 0,
        y_size: 0,
        x_count_chars: 0,
        y_count_chars: 0,
        fill_attribute: 0,
        flags: STARTF_USESTDHANDLES,
        show_window: 0,
        cb_reserved2: 0,
        lp_reserved2: std::ptr::null_mut(),
        std_input: unsafe { GetStdHandle(0xFFFF_FFF6) },
        std_output: unsafe { GetStdHandle(0xFFFF_FFF5) },
        std_error: unsafe { GetStdHandle(0xFFFF_FFF4) },
    };
    for handle in [startup.std_input, startup.std_output, startup.std_error] {
        if !handle.is_null() && handle as isize != INVALID_HANDLE {
            unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) };
        }
    }
    let mut info = ProcessInformation {
        process: std::ptr::null_mut(),
        thread: std::ptr::null_mut(),
        process_id: 0,
        thread_id: 0,
    };
    let mut command_buffer = command;
    let created = unsafe {
        CreateProcessAsUserW(
            token,
            std::ptr::null(),
            command_buffer.as_mut_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            1,
            CREATE_UNICODE_ENVIRONMENT,
            std::ptr::null_mut(),
            cwd.as_ptr(),
            &mut startup,
            &mut info,
        )
    };
    if created == 0 {
        return Err(win32_error("CreateProcessAsUserW"));
    }
    let process = Owned::new(info.process).map_err(|_| win32_error("CreateProcessAsUserW"))?;
    let _thread = Owned::new(info.thread).ok();
    if unsafe { WaitForSingleObject(process.0, 0xFFFF_FFFF) } != WAIT_OBJECT_0 {
        return Err(win32_error("WaitForSingleObject"));
    }
    let mut code = 1u32;
    if unsafe { GetExitCodeProcess(process.0, &mut code) } == 0 {
        return Err(win32_error("GetExitCodeProcess"));
    }
    Ok(code as i32)
}

/// Applies the prepared grants and spawns under the restricted token.
///
/// # Errors
///
/// Returns the Win32 API that failed. The child is not created on that path.
pub fn spawn_restricted(run: &PreparedRun) -> Result<i32, String> {
    let token = current_token()?;
    let logon = logon_sid(token.0)?;
    let world = match well_known(WIN_WORLD_SID) {
        Ok(sid) => sid,
        Err(error) => {
            free_sid(logon);
            return Err(error);
        }
    };
    let low = match well_known(WIN_LOW_LABEL_SID) {
        Ok(sid) => sid,
        Err(error) => {
            free_sid(logon);
            free_sid(world);
            return Err(error);
        }
    };
    let workspace = match run.workspace_sid.as_deref().map(parse_sid).transpose() {
        Ok(sid) => sid,
        Err(error) => {
            free_sid(logon);
            free_sid(world);
            free_sid(low);
            return Err(error);
        }
    };
    let temp = match run.temp_sid.as_deref().map(parse_sid).transpose() {
        Ok(sid) => sid,
        Err(error) => {
            free_sid(logon);
            free_sid(world);
            free_sid(low);
            free_sid(workspace.unwrap_or(std::ptr::null_mut()));
            return Err(error);
        }
    };
    let mut granted_temp = false;
    let outcome = (|| {
        if run.manage_dacls {
            if let Some(sid) = workspace {
                grant_or_revoke(&run.workspace, sid, world, low, false)?;
            }
            if let Some(sid) = temp {
                grant_or_revoke(&run.private_temp, sid, world, low, false)?;
                granted_temp = true;
            }
        }
        let mut restricting = vec![logon, world];
        if run.mode == AclMode::WorkspaceWrite {
            let Some(workspace_sid) = workspace else {
                return Err("workspace-write requires a workspace SID".to_owned());
            };
            restricting.push(workspace_sid);
            if let Some(temp_sid) = temp {
                restricting.push(temp_sid);
            }
        }
        if restricting.iter().any(|sid| sid.is_null()) {
            return Err("restricting SID list is empty".to_owned());
        }
        let restricted = restricted_token(token.0, &restricting)?;
        lower_integrity(restricted.0, low)?;
        let dacl_sid = temp.or(workspace).unwrap_or(world);
        default_dacl(restricted.0, dacl_sid)?;
        if let Some(temp_dir) = run.private_temp_env.as_deref() {
            let name_tmp = wide("TMP");
            let name_temp = wide("TEMP");
            let value = wide(temp_dir);
            if unsafe { SetEnvironmentVariableW(name_tmp.as_ptr(), value.as_ptr()) } == 0
                || unsafe { SetEnvironmentVariableW(name_temp.as_ptr(), value.as_ptr()) } == 0
            {
                return Err(win32_error("SetEnvironmentVariableW"));
            }
        }
        spawn(restricted.0, run)
    })();
    if granted_temp && let Some(sid) = temp {
        let _ = grant_or_revoke(&run.private_temp, sid, world, low, true);
    }
    free_sid(logon);
    free_sid(world);
    free_sid(low);
    free_sid(workspace.unwrap_or(std::ptr::null_mut()));
    free_sid(temp.unwrap_or(std::ptr::null_mut()));
    outcome
}
