//! Privileged helper lifecycle. Executable identity and active session are checked
//! before attaching a channel; children belong to a kill-on-close job.
use super::pipe::Handle;
use crate::i18n::t;
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::time::Duration;
use windows::{
    Win32::{
        Foundation::*,
        Security::*,
        System::{JobObjects::*, RemoteDesktop::*, SystemServices::*, Threading::*},
    },
    core::{PCWSTR, PWSTR, w},
};

pub(crate) use super::super::desktop_state::{active_session, remote_session, session};

/// Whether a user is signed in to `session`; overlays never draw over the
/// logon screen.
pub(crate) fn logged_on(session: u32) -> bool {
    use windows::{Win32::System::RemoteDesktop::*, core::PWSTR};
    if session == u32::MAX {
        return false;
    }
    unsafe {
        let mut text = PWSTR::null();
        let mut bytes = 0;
        if WTSQuerySessionInformationW(None, session, WTSUserName, &mut text, &mut bytes).is_err() {
            return false;
        }
        let available = !text.is_null() && bytes > 2 && *text.0 != 0;
        if !text.is_null() {
            WTSFreeMemory(text.0.cast());
        }
        available
    }
}

pub(crate) fn image(pid: u32) -> Result<std::path::PathBuf> {
    let process = Handle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)? });
    let mut path = vec![0u16; 32768];
    let mut size = path.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut size,
        )?;
    }
    Ok(String::from_utf16(&path[..size as usize])?.into())
}
pub(crate) fn verify_image(pid: u32) -> Result<()> {
    verify_path(image(pid)?)
}
pub(crate) fn verify_path(path: std::path::PathBuf) -> Result<()> {
    ensure!(
        image_hash(&path)? == image_hash(&std::env::current_exe()?)?,
        "{}",
        t().system.service_image_mismatch
    );
    Ok(())
}
/// SHA-256 of an executable. Each file version is read once per process: the
/// open handle's volume, file index, size and write time key the cache, so a
/// replaced or rewritten file is hashed again.
pub(crate) fn image_hash(path: &std::path::Path) -> Result<String> {
    use std::io::Read;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    static HASHES: std::sync::Mutex<Vec<([u32; 6], String)>> = std::sync::Mutex::new(Vec::new());
    let mut file = std::fs::File::open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info)? };
    let key = [
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
        info.nFileSizeLow,
        info.ftLastWriteTime.dwHighDateTime,
        info.ftLastWriteTime.dwLowDateTime,
    ];
    let hashes = || HASHES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, hash)) = hashes().iter().find(|(known, _)| *known == key) {
        return Ok(hash.clone());
    }
    let mut digest = Sha256::new();
    let mut bytes = [0; 65536];
    loop {
        let n = file.read(&mut bytes)?;
        if n == 0 {
            break;
        }
        digest.update(&bytes[..n]);
    }
    let hash = format!("{:x}", digest.finalize());
    hashes().push((key, hash.clone()));
    Ok(hash)
}
fn privilege(name: PCWSTR) -> Result<()> {
    let mut token = HANDLE::default();
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )?;
    }
    let token = Handle(token);
    let mut luid = LUID::default();
    unsafe {
        LookupPrivilegeValueW(None, name, &mut luid)?;
    }
    let privileges = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    unsafe {
        AdjustTokenPrivileges(token.0, false, Some(&privileges), 0, None, None)?;
        ensure!(
            GetLastError() != ERROR_NOT_ALL_ASSIGNED,
            "{}",
            t().system.service_missing_privilege
        );
    }
    Ok(())
}
pub(crate) struct Agent {
    pub process: Handle,
    pub pid: u32,
    _job: Handle,
    stop: Option<Handle>,
}
impl Agent {
    pub fn start_user(session: u32) -> Result<Self> {
        Self::start_role(session, "", "user-background")
    }
    pub fn start(session: u32, pipe: &str) -> Result<Self> {
        Self::start_role(session, pipe, "input-agent")
    }
    pub fn start_session_agent(session: u32, pipe: &str) -> Result<Self> {
        Self::start_role(session, pipe, "session-agent")
    }
    /// One display change on the shown desktop (`display::secure`).
    pub fn start_display(session: u32, job: &str) -> Result<Self> {
        ensure!(
            job.len() < 24_000 && job.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "{}",
            t().system.service_invalid_arguments
        );
        Self::start_role(session, job, "display-agent")
    }
    /// The exit code; the agent is ended after `timeout`.
    pub fn wait(&self, timeout: Duration) -> Result<u32> {
        unsafe {
            ensure!(
                WaitForSingleObject(self.process.0, timeout.as_millis() as u32) == WAIT_OBJECT_0,
                "{}",
                t().system.display_secure_timeout
            );
            let mut code = 0;
            GetExitCodeProcess(self.process.0, &mut code)?;
            Ok(code)
        }
    }
    /// Launch Session 0 `host-core` strictly as `LocalService` + Service SID
    /// confined to Session 0 (never switches `TokenSessionId` to a user session,
    /// never grants `TokenUIAccess`, never opens interactive `WinSta0\Default`).
    pub fn start_host_core() -> Result<Self> {
        privilege(w!("SeTcbPrivilege"))?;
        privilege(w!("SeAssignPrimaryTokenPrivilege"))?;
        privilege(w!("SeIncreaseQuotaPrivilege"))?;
        let token = host_token(0)?;
        let job = Handle(unsafe { CreateJobObjectW(None, None)? });
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&limits) as u32,
            )?;
        }
        let exe = std::env::current_exe()?;
        let exe = exe
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("{}", t().system.service_invalid_path))?;
        ensure!(!exe.contains('"'), "{}", t().system.service_invalid_arguments);
        let stop = {
            use windows::Win32::Security::Authorization::*;
            let name: Vec<u16> =
                crate::product::global_object(&format!("HostCore.Stop.{}", std::process::id()))
                    .encode_utf16()
                    .chain(Some(0))
                    .collect();
            let sddl: Vec<u16> =
                format!("D:P(A;;GA;;;SY)(A;;0x00100000;;;{})", super::vault::host_sid()?)
                    .encode_utf16()
                    .chain(Some(0))
                    .collect();
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR(sddl.as_ptr()),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    None,
                )?;
            }
            let attributes = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor.0,
                bInheritHandle: false.into(),
            };
            let event =
                unsafe { CreateEventW(Some(&attributes), true, false, PCWSTR(name.as_ptr())) };
            unsafe {
                let _ = windows::Win32::Foundation::LocalFree(Some(HLOCAL(descriptor.0)));
            }
            Handle(event?)
        };
        let mut command: Vec<u16> = format!("\"{exe}\" host-core --parent {}", std::process::id())
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let path: Vec<u16> = exe.encode_utf16().chain(Some(0)).collect();
        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            ..Default::default()
        };
        let mut environment = std::ptr::null_mut();
        unsafe {
            windows::Win32::System::Environment::CreateEnvironmentBlock(
                &mut environment,
                Some(token.0),
                false,
            )?;
        }
        let data = super::vault::host_data()?;
        let block = environment_with(
            environment,
            &[
                ("FARWING_SERVICE_PID", std::process::id().to_string()),
                ("LOCALAPPDATA", data.display().to_string()),
            ],
        );
        unsafe {
            let _ = windows::Win32::System::Environment::DestroyEnvironmentBlock(environment);
        }
        let mut info = PROCESS_INFORMATION::default();
        unsafe {
            CreateProcessAsUserW(
                Some(token.0),
                PCWSTR(path.as_ptr()),
                Some(PWSTR(command.as_mut_ptr())),
                None,
                None,
                false,
                CREATE_NO_WINDOW | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT,
                Some(block.as_ptr().cast()),
                None,
                &startup,
                &mut info,
            )?;
        }
        let process = Handle(info.hProcess);
        let thread = Handle(info.hThread);
        if let Err(error) = unsafe { AssignProcessToJobObject(job.0, process.0) } {
            unsafe {
                let _ = TerminateProcess(process.0, 1);
            }
            return Err(error.into());
        }
        if unsafe { ResumeThread(thread.0) } == u32::MAX {
            anyhow::bail!("{}", t().system.service_input_session_start_failed)
        }
        Ok(Self {
            process,
            pid: info.dwProcessId,
            _job: job,
            stop: Some(stop),
        })
    }
    pub fn stop_gracefully(self) {
        if let Some(stop) = &self.stop {
            unsafe {
                let _ = SetEvent(stop.0);
                let _ = WaitForSingleObject(self.process.0, 8000);
            }
        }
    }
    fn start_role(session: u32, pipe: &str, role: &str) -> Result<Self> {
        ensure!(
            session != u32::MAX,
            "{}",
            t().system.service_no_windows_session
        );
        privilege(w!("SeTcbPrivilege"))?;
        privilege(w!("SeAssignPrimaryTokenPrivilege"))?;
        privilege(w!("SeIncreaseQuotaPrivilege"))?;
        let primary = if role == "user-background" {
            let mut token = HANDLE::default();
            unsafe {
                WTSQueryUserToken(session, &mut token)?;
            }
            Handle(token)
        } else {
            let mut token = HANDLE::default();
            unsafe {
                OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_DUPLICATE | TOKEN_QUERY,
                    &mut token,
                )?;
            }
            let token = Handle(token);
            let mut primary = HANDLE::default();
            unsafe {
                DuplicateTokenEx(
                    token.0,
                    TOKEN_ALL_ACCESS,
                    None,
                    SecurityImpersonation,
                    TokenPrimary,
                    &mut primary,
                )?;
            }
            let primary = Handle(primary);
            unsafe {
                SetTokenInformation(
                    primary.0,
                    TokenSessionId,
                    (&session as *const u32).cast(),
                    4,
                )?;
                if role == "session-agent" {
                    // Only the privileged interactive session-agent draws host
                    // overlays/annotations. GUI/files/clipboard keep their user token.
                    let enabled = 1u32;
                    if let Err(error) = SetTokenInformation(
                        primary.0,
                        TokenUIAccess,
                        (&enabled as *const u32).cast(),
                        4,
                    ) {
                        tracing::warn!(%error, "host overlay UIAccess unavailable; fullscreen annotations may be occluded");
                    }
                }
            }
            primary
        };
        let job = Handle(unsafe { CreateJobObjectW(None, None)? });
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = if role == "user-background" {
            JOB_OBJECT_LIMIT(0)
        } else {
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        };
        unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&limits) as u32,
            )?;
        }
        let exe = std::env::current_exe()?;
        let exe = exe
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("{}", t().system.service_invalid_path))?;
        ensure!(
            !exe.contains('"') && !pipe.contains('"'),
            "{}",
            t().system.service_invalid_arguments
        );
        let stop = None;
        let arguments = match role {
            "display-agent" => format!(" --job \"{pipe}\""),
            _ => format!(" --pipe \"{pipe}\""),
        };
        let mut command: Vec<u16> = if role == "user-background" {
            format!("\"{exe}\" gui --background")
        } else {
            format!(
                "\"{exe}\" {role}{arguments} --parent {}",
                std::process::id()
            )
        }
        .encode_utf16()
        .chain(Some(0))
        .collect();
        let path: Vec<u16> = exe.encode_utf16().chain(Some(0)).collect();
        let mut desktop: Vec<u16> = "winsta0\\default".encode_utf16().chain(Some(0)).collect();
        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            ..Default::default()
        };
        struct Environment(*mut std::ffi::c_void);
        impl Drop for Environment {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe {
                        let _ =
                            windows::Win32::System::Environment::DestroyEnvironmentBlock(self.0);
                    }
                }
            }
        }
        let mut environment = Environment(std::ptr::null_mut());
        if role == "user-background" {
            unsafe {
                windows::Win32::System::Environment::CreateEnvironmentBlock(
                    &mut environment.0,
                    Some(primary.0),
                    false,
                )?;
            }
        }
        let mut info = PROCESS_INFORMATION::default();
        unsafe {
            CreateProcessAsUserW(
                Some(primary.0),
                PCWSTR(path.as_ptr()),
                Some(PWSTR(command.as_mut_ptr())),
                None,
                None,
                false,
                CREATE_NO_WINDOW | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT,
                (!environment.0.is_null()).then_some(environment.0.cast_const()),
                None,
                &startup,
                &mut info,
            )?;
        }
        let process = Handle(info.hProcess);
        let thread = Handle(info.hThread);
        if let Err(error) = unsafe { AssignProcessToJobObject(job.0, process.0) } {
            unsafe {
                let _ = TerminateProcess(process.0, 1);
            }
            return Err(error.into());
        }
        if unsafe { ResumeThread(thread.0) } == u32::MAX {
            anyhow::bail!("{}", t().system.service_input_session_start_failed)
        }
        Ok(Self {
            process,
            pid: info.dwProcessId,
            _job: job,
            stop,
        })
    }
    pub fn alive(&self) -> bool {
        unsafe { WaitForSingleObject(self.process.0, 0) == WAIT_TIMEOUT }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_rewritten_image_is_hashed_again() {
        let dir = std::env::temp_dir().join(format!("farwing-image-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("image.bin");
        std::fs::write(&path, b"first").unwrap();
        let first = super::image_hash(&path).unwrap();
        assert_eq!(super::image_hash(&path).unwrap(), first);
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"other").unwrap();
        assert_ne!(super::image_hash(&path).unwrap(), first);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[link(name = "advapi32", kind = "raw-dylib")]
unsafe extern "system" {
    /// `LogonUserExW` with extra token groups (TCB privilege required).
    fn LogonUserExExW(
        username: PCWSTR,
        domain: PCWSTR,
        password: PCWSTR,
        logon_type: u32,
        provider: u32,
        groups: *const TOKEN_GROUPS,
        token: *mut HANDLE,
        logon_sid: *mut PSID,
        profile: *mut *mut std::ffi::c_void,
        profile_length: *mut u32,
        quotas: *mut QUOTA_LIMITS,
    ) -> windows::core::BOOL;
}

/// The background host's token: LocalService with the service's own SID
/// (`vault::host_sid`) as an extra group, for `session`.
pub(crate) fn host_token(session: u32) -> Result<Handle> {
    use windows::Win32::Security::Authorization::ConvertStringSidToSidW;
    privilege(w!("SeTcbPrivilege"))?;
    let host: Vec<u16> = super::vault::host_sid()?.encode_utf16().chain(Some(0)).collect();
    let mut sid = PSID::default();
    unsafe { ConvertStringSidToSidW(PCWSTR(host.as_ptr()), &mut sid)? };
    let groups = TOKEN_GROUPS {
        GroupCount: 1,
        Groups: [SID_AND_ATTRIBUTES {
            Sid: sid,
            Attributes: (SE_GROUP_MANDATORY | SE_GROUP_ENABLED_BY_DEFAULT | SE_GROUP_ENABLED) as u32,
        }],
    };
    let mut logon = HANDLE::default();
    let result = unsafe {
        LogonUserExExW(
            w!("LocalService"),
            w!("NT AUTHORITY"),
            PCWSTR::null(),
            LOGON32_LOGON_SERVICE.0,
            LOGON32_PROVIDER_DEFAULT.0,
            &groups,
            &mut logon,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    }
    .ok();
    unsafe {
        let _ = windows::Win32::Foundation::LocalFree(Some(HLOCAL(sid.0)));
    }
    result?;
    let logon = Handle(logon);
    let mut primary = HANDLE::default();
    unsafe {
        DuplicateTokenEx(logon.0, TOKEN_ALL_ACCESS, None, SecurityImpersonation, TokenPrimary, &mut primary)?;
    }
    let primary = Handle(primary);
    unsafe {
        SetTokenInformation(primary.0, TokenSessionId, (&session as *const u32).cast(), 4)?;
    }
    Ok(primary)
}

/// A copy of an environment block (`CreateEnvironmentBlock`) with
/// `variables` set (replaced when present): e.g. `FARWING_SERVICE_PID`, by
/// which the child verifies the service.
fn environment_with(block: *mut std::ffi::c_void, variables: &[(&str, String)]) -> Vec<u16> {
    let mut copy = Vec::new();
    let mut at = block.cast::<u16>();
    // Variables end with an empty string.
    unsafe {
        loop {
            let mut length = 0;
            while *at.add(length) != 0 {
                length += 1;
            }
            if length == 0 {
                break;
            }
            let entry = std::slice::from_raw_parts(at, length + 1);
            let text = String::from_utf16_lossy(&entry[..length]);
            let replaced = variables.iter().any(|(name, _)| {
                text.len() > name.len()
                    && text[..name.len()].eq_ignore_ascii_case(name)
                    && text.as_bytes()[name.len()] == b'='
            });
            if !replaced {
                copy.extend_from_slice(entry);
            }
            at = at.add(length + 1);
        }
    }
    for (name, value) in variables {
        copy.extend(format!("{name}={value}").encode_utf16().chain(Some(0)));
    }
    copy.push(0);
    copy
}
