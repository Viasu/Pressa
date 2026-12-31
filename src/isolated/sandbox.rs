//! Create a capability-free Low Privilege AppContainer before the reader executes.
//! Use a fresh temporary profile without filesystem ACL changes or firewall exceptions.
use std::{
    fs::File,
    io,
    mem::{size_of, size_of_val},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::{
    Win32::{
        Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Security::{FreeSid, Isolation::CreateAppContainerProfile, SECURITY_CAPABILITIES},
        System::{
            Com::CoCreateGuid, JobObjects::*, Pipes::CreatePipe,
            SystemInformation::GetSystemDirectoryW, Threading::*,
            WindowsProgramming::PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT,
        },
    },
    core::GUID,
};

fn check(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn inherit(source: &impl AsRawHandle) -> io::Result<OwnedHandle> {
    // SAFETY: duplicate is newly owned, with no increase in access rights.
    unsafe {
        let process = GetCurrentProcess();
        let mut h = null_mut();
        check(DuplicateHandle(
            process,
            source.as_raw_handle(),
            process,
            &mut h,
            0,
            1,
            DUPLICATE_SAME_ACCESS,
        ))?;
        Ok(OwnedHandle::from_raw_handle(h))
    }
}

#[path = "lease.rs"]
mod lease;
pub use lease::recover;

struct Identity(HANDLE, lease::Lease);
impl Drop for Identity {
    fn drop(&mut self) {
        // Also run on early cancellation and startup failures.
        let _ = self.1.cleanup();
        // SAFETY: SID ownership was transferred by CreateAppContainerProfile.
        unsafe {
            FreeSid(self.0);
        }
    }
}

fn identity() -> io::Result<Identity> {
    // A new identity per pass avoids reusing named objects or loopback exemptions.
    unsafe {
        let mut id = GUID::from_u128(0);
        let hr = CoCreateGuid(&mut id);
        if hr < 0 {
            return Err(io::Error::from_raw_os_error(hr));
        }
        let name = format!(
            "PineZip.Reader.{:08x}{:04x}{:04x}{:016x}",
            id.data1,
            id.data2,
            id.data3,
            u64::from_be_bytes(id.data4)
        );
        let record = lease::Lease::create(&name)?;
        let name = &record.name;
        let mut sid = null_mut();
        let hr = CreateAppContainerProfile(
            name.as_ptr(),
            name.as_ptr(),
            name.as_ptr(),
            null(),
            0,
            &mut sid,
        );
        if hr < 0 {
            // A failed create does not establish ownership of an existing profile.
            record.discard()?;
            return Err(io::Error::from_raw_os_error(hr));
        }
        Ok(Identity(sid, record))
    }
}

fn job() -> io::Result<OwnedHandle> {
    // SAFETY: the job handle is unique and limits live through SetInformationJobObject.
    unsafe {
        let raw = CreateJobObjectW(null(), null());
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let handle = OwnedHandle::from_raw_handle(raw);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_PROCESS_MEMORY
            | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
            | JOB_OBJECT_LIMIT_PROCESS_TIME
            | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        limits.BasicLimitInformation.ActiveProcessLimit = 1;
        limits.BasicLimitInformation.PerProcessUserTimeLimit = 120 * 10_000_000;
        limits.ProcessMemoryLimit = 384 << 20;
        check(SetInformationJobObject(
            raw,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        ))?;
        Ok(handle)
    }
}

pub struct Worker {
    process: OwnedHandle,
    job: OwnedHandle,
    identity: Identity,
}
impl Worker {
    pub fn profile_name(&self) -> String {
        String::from_utf16_lossy(&self.identity.1.name)
            .trim_end_matches(char::from(0))
            .to_owned()
    }

    pub fn try_wait(&mut self) -> io::Result<Option<u32>> {
        // SAFETY: process handle is owned until drop.
        unsafe {
            match WaitForSingleObject(self.process.as_raw_handle(), 0) {
                WAIT_TIMEOUT => Ok(None),
                WAIT_OBJECT_0 => {
                    let mut code = 0;
                    check(GetExitCodeProcess(self.process.as_raw_handle(), &mut code))?;
                    self.identity
                        .1
                        .cleanup()
                        .map_err(|e| io::Error::other(format!("{}: {e}", self.profile_name())))?;
                    Ok(Some(code))
                }
                _ => Err(io::Error::last_os_error()),
            }
        }
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        // SAFETY: terminate only our job. Wait before reusing the shared archive offset.
        unsafe {
            TerminateJobObject(self.job.as_raw_handle(), 6);
            WaitForSingleObject(self.process.as_raw_handle(), 5000);
        }
    }
}

struct Attributes(LPPROC_THREAD_ATTRIBUTE_LIST);
impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: attribute storage and its referenced values outlive this guard.
        unsafe {
            DeleteProcThreadAttributeList(self.0);
        }
    }
}

pub const ENV_KEYS: [&str; 4] = ["APPDATA", "LOCALAPPDATA", "SystemRoot", "USERPROFILE"];

pub fn launch(exe: &Path, mode: &str, input: &File) -> io::Result<(Worker, File)> {
    let path: Vec<u16> = exe.as_os_str().encode_wide().chain([0]).collect();
    let mut command: Vec<u16> = format!("pinezip-reader.exe {mode}")
        .encode_utf16()
        .chain([0])
        .collect();
    let job = job()?;
    let sid = identity().map_err(|e| io::Error::other(format!("AppContainer SID: {e}")))?;
    let input = inherit(input)?;
    // SAFETY: pointers below refer to initialized structures, handles and buffers
    // retained through CreateProcessW. Only stdin and stdout are inherited.
    unsafe {
        let (mut rd, mut wr) = (null_mut(), null_mut());
        check(CreatePipe(&mut rd, &mut wr, null(), 128 << 10))?;
        let output = File::from_raw_handle(rd);
        let pipe = OwnedHandle::from_raw_handle(wr);
        let writer = inherit(&pipe)?;
        let handles = [input.as_raw_handle(), writer.as_raw_handle()];
        let jobs = [job.as_raw_handle()];
        let caps = SECURITY_CAPABILITIES {
            AppContainerSid: sid.0,
            ..Default::default()
        };
        let opt_out = PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT;
        // Only the standalone test harness can create the comparison token.
        #[cfg(test)]
        let opt_out = if mode == "network-comparison" {
            0
        } else {
            opt_out
        };
        let mut bytes = 0;
        InitializeProcThreadAttributeList(null_mut(), 4, 0, &mut bytes);
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let list = storage.as_mut_ptr().cast();
        check(InitializeProcThreadAttributeList(list, 4, 0, &mut bytes))?;
        let _guard = Attributes(list);
        for (key, data, len) in [
            (
                PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
                (&raw const caps).cast(),
                size_of_val(&caps),
            ),
            (
                PROC_THREAD_ATTRIBUTE_ALL_APPLICATION_PACKAGES_POLICY,
                (&raw const opt_out).cast(),
                size_of_val(&opt_out),
            ),
            (
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                handles.as_ptr().cast(),
                size_of_val(&handles),
            ),
            (
                PROC_THREAD_ATTRIBUTE_JOB_LIST,
                jobs.as_ptr().cast(),
                size_of_val(&jobs),
            ),
        ] {
            check(UpdateProcThreadAttribute(
                list,
                0,
                key as usize,
                data,
                len,
                null_mut(),
                null(),
            ))?;
        }
        let mut info = STARTUPINFOEXW::default();
        info.StartupInfo.cb = size_of_val(&info) as u32;
        info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        info.StartupInfo.hStdInput = handles[0];
        info.StartupInfo.hStdOutput = handles[1];
        info.lpAttributeList = list;
        let mut system = [0u16; 32768];
        let len = GetSystemDirectoryW(system.as_mut_ptr(), system.len() as u32);
        if len == 0 || len as usize >= system.len() {
            return Err(io::Error::last_os_error());
        }
        let mut pi = PROCESS_INFORMATION::default();
        // Windows needs profile locations to initialize the container. Do not pass PATH or credentials.
        let mut env = Vec::<u16>::new();
        for key in ENV_KEYS {
            if let Some(value) = std::env::var_os(key) {
                env.extend(key.encode_utf16());
                env.push(b'=' as u16);
                env.extend(value.encode_wide());
                env.push(0);
            }
        }
        if env.is_empty() {
            return Err(io::Error::other("missing system environment"));
        }
        env.push(0);
        check(CreateProcessW(
            path.as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            1,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            env.as_ptr().cast(),
            system.as_ptr(),
            &info.StartupInfo,
            &mut pi,
        ))
        .map_err(|e| io::Error::other(format!("CreateProcessW: {e}")))?;
        drop(OwnedHandle::from_raw_handle(pi.hThread));
        Ok((
            Worker {
                process: OwnedHandle::from_raw_handle(pi.hProcess),
                job,
                identity: sid,
            },
            output,
        ))
    }
}
