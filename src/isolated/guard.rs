//! Verify the effective token before processing even the first byte of input.
use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::null_mut,
};
use windows_sys::Win32::{Security::*, System::Threading::*};

fn token_value(token: &OwnedHandle, class: TOKEN_INFORMATION_CLASS) -> io::Result<u32> {
    let mut data = [0usize; 32];
    let mut written = 0;
    // SAFETY: these token classes return a DWORD or TOKEN_GROUPS starting with a DWORD.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            class,
            data.as_mut_ptr().cast(),
            size_of_val(&data) as u32,
            &mut written,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if written < 4 {
        return Err(io::Error::other("short token information"));
    }
    Ok(data[0] as u32)
}

pub fn verify() -> io::Result<()> {
    if package_access()? {
        return Err(io::Error::other(
            "ALL APPLICATION PACKAGES was not disabled",
        ));
    }
    Ok(())
}

pub(super) fn package_access() -> io::Result<bool> {
    let mut raw = null_mut();
    // SAFETY: OpenProcessToken returns a new owned query/duplicate handle.
    let token = unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY | TOKEN_DUPLICATE, &mut raw) == 0 {
            return Err(io::Error::last_os_error());
        }
        OwnedHandle::from_raw_handle(raw)
    };
    if token_value(&token, TokenIsAppContainer)? != 1
        || token_value(&token, TokenCapabilities)? != 0
    {
        return Err(io::Error::other("expected capability-free AppContainer"));
    }
    check_package_access(&token)
}

// Class 46 is unavailable on some Windows builds. Check the actual permission:
// Everyone + ALL APPLICATION PACKAGES must not grant this token read access.
fn check_package_access(token: &OwnedHandle) -> io::Result<bool> {
    use windows_sys::{Win32::Foundation::LocalFree, core::w};
    // SAFETY: SID strings are constants, the descriptor is LocalFree'd after AccessCheck,
    // and the owned impersonation token is used only for a local access check.
    unsafe {
        let mut raw = null_mut();
        if DuplicateToken(token.as_raw_handle(), SecurityIdentification, &mut raw) == 0 {
            return Err(io::Error::last_os_error());
        }
        let client = OwnedHandle::from_raw_handle(raw);
        let mut descriptor = null_mut();
        if Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW(
            w!("O:SYG:SYD:(A;;0x1;;;WD)(A;;0x1;;;S-1-15-2-1)"),
            1,
            &mut descriptor,
            null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut privileges = [0usize; 64];
        let mut len = size_of_val(&privileges) as u32;
        let (mut granted, mut allowed) = (0, 0);
        let result = AccessCheck(
            descriptor,
            client.as_raw_handle(),
            1,
            &GENERIC_MAPPING::default(),
            privileges.as_mut_ptr().cast(),
            &mut len,
            &mut granted,
            &mut allowed,
        );
        let err = io::Error::last_os_error();
        LocalFree(descriptor);
        if result == 0 {
            return Err(err);
        }
        Ok(allowed != 0)
    }
}
