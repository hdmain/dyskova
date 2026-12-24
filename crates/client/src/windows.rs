//! Windows specifics: accounts, and who may read the data folder.

use anyhow::{Context, Result};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// The system, administrators and the account that creates the folder.
const PRIVATE: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;";

fn wide(text: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain([0]).collect()
}

/// Identifier of the account that runs this program.
pub fn current_user() -> Result<String> {
    let mut token = std::ptr::null_mut();
    // SAFETY: the pseudo handle of the process is always valid, and `token` is
    // a valid place for the result.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(std::io::Error::last_os_error()).context("cannot read the current user");
    }
    // Aligned for TOKEN_USER and large enough for it with the longest SID.
    let mut buffer = [0u64; 32];
    let mut len = 0;
    // SAFETY: `buffer` has the given size, and the token is closed only once.
    let ok = unsafe {
        let size = size_of_val(&buffer) as u32;
        let ok = GetTokenInformation(token, TokenUser, buffer.as_mut_ptr().cast(), size, &mut len);
        CloseHandle(token);
        ok
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error()).context("cannot read the current user");
    }
    let mut text = std::ptr::null_mut();
    // SAFETY: the buffer was filled with a TOKEN_USER whose SID points into it.
    // The text is a zero-terminated string that is freed after copying.
    unsafe {
        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 {
            return Err(std::io::Error::last_os_error()).context("cannot read the current user");
        }
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        Ok(sid)
    }
}

/// Creates the data folder. It holds the access token of this device and files
/// from the disk, and it may be anywhere, also where everybody can read.
pub fn create_private_dir(dir: &Path) -> Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let rules = wide(format!("{PRIVATE}{})", current_user()?));
    let mut descriptor = std::ptr::null_mut();
    // SAFETY: all strings end with zero, and the descriptor is freed after its
    // only use.
    unsafe {
        let converted = ConvertStringSecurityDescriptorToSecurityDescriptorW(
            rules.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        );
        if converted == 0 {
            return Err(std::io::Error::last_os_error()).context("cannot set access rules");
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let created = CreateDirectoryW(wide(dir).as_ptr(), &attributes);
        let error = std::io::Error::last_os_error();
        LocalFree(descriptor);
        if created == 0 {
            return Err(error).with_context(|| format!("cannot create {}", dir.display()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_data_folder_is_private() {
        assert!(current_user().unwrap().starts_with("S-1-5-"));
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("new").join("data");
        create_private_dir(&dir).unwrap();
        create_private_dir(&dir).unwrap();
        std::fs::write(dir.join("secret"), "x").unwrap();
        let out = std::process::Command::new("icacls").arg(&dir).output().unwrap();
        let rules = String::from_utf8_lossy(&out.stdout).into_owned();
        assert_eq!(rules.matches("(OI)(CI)(F)").count(), 3, "{rules}");
        assert!(!rules.contains("(I)"), "nothing is inherited: {rules}");
    }
}
