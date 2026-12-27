//! Files only the current user may open.

use std::fs::OpenOptions;

/// Creates `path`, which must not exist, for reading and writing.
#[cfg(not(windows))]
pub(super) fn create_new(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    options().read(true).write(true).create_new(true).open(path)
}

/// Options that create a file as `0600` on Unix. Windows has no such option: a
/// file that holds data needs [`create_new`].
pub(super) fn options() -> OpenOptions {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

#[cfg(windows)]
pub(super) use windows::create_new;

#[cfg(windows)]
mod windows {
    use super::super::wide;
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::Path;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{
        GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// Memory a Windows call allocated for its caller.
    struct Local(*mut c_void);

    impl Drop for Local {
        fn drop(&mut self) {
            // SAFETY: `self.0` came from `LocalAlloc` and is freed once.
            unsafe { LocalFree(self.0 as _) };
        }
    }

    fn check(ok: i32) -> io::Result<()> {
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(())
    }

    /// The user this process runs as, like `S-1-5-21-...`.
    fn current_user() -> io::Result<String> {
        let mut token = null_mut();
        // SAFETY: `token` is valid for writes.
        check(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) })?;
        // SAFETY: the call above opened it, and nothing else closes it.
        let token = unsafe { OwnedHandle::from_raw_handle(token as _) };

        let mut len = 0;
        // SAFETY: a length of 0 only asks for the size needed.
        unsafe {
            GetTokenInformation(
                token.as_raw_handle() as _,
                TokenUser,
                null_mut(),
                0,
                &mut len,
            )
        };
        // `u64`s, as `TOKEN_USER` holds a pointer and must be aligned.
        let mut buf = vec![0u64; (len as usize).max(size_of::<TOKEN_USER>()).div_ceil(8)];
        // SAFETY: `buf` has at least `len` bytes.
        check(unsafe {
            GetTokenInformation(
                token.as_raw_handle() as _,
                TokenUser,
                buf.as_mut_ptr().cast(),
                len,
                &mut len,
            )
        })?;

        let mut text = null_mut();
        // SAFETY: the call above filled `buf` with a `TOKEN_USER`, whose SID is in it too.
        check(unsafe {
            let user = &*buf.as_ptr().cast::<TOKEN_USER>();
            ConvertSidToStringSidW(user.User.Sid, &mut text)
        })?;
        let _text = Local(text.cast());
        // SAFETY: `text` is NUL-terminated and lives until `_text` is dropped.
        let sid = unsafe {
            let len = (0..).take_while(|&i| *text.add(i) != 0).count();
            std::slice::from_raw_parts(text, len)
        };

        Ok(String::from_utf16_lossy(sid))
    }

    /// Creates `path`, which must not exist, for reading and writing. The access list
    /// is there from the start: one set later would not stop a handle opened before.
    pub(in crate::fsio) fn create_new(path: &Path) -> io::Result<File> {
        // Protected (`P`), so nothing is inherited from the directory.
        let sddl: Vec<u16> = format!("D:P(A;;FA;;;{})\0", current_user()?)
            .encode_utf16()
            .collect();
        let mut descriptor = null_mut();
        // SAFETY: `sddl` is NUL-terminated and `descriptor` is valid for writes.
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        })?;
        let descriptor = Local(descriptor as _);
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: 0,
        };
        let name = wide(path)?;
        // SAFETY: `name` is NUL-terminated, and it and `attributes` outlive the call.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                &attributes,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                null::<c_void>() as _,
            )
        };

        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: the handle was just opened, and nothing else closes it.
        Ok(unsafe { File::from_raw_handle(handle as _) })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use windows_sys::Win32::Security::Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
            SE_FILE_OBJECT,
        };
        use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;

        fn access_list(path: &Path) -> String {
            let name = wide(path).unwrap();
            let mut descriptor = null_mut();
            let mut text = null_mut();
            let mut len = 0;
            // SAFETY: every pointer is valid, and the strings are NUL-terminated.
            unsafe {
                let failed = GetNamedSecurityInfoW(
                    name.as_ptr(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    &mut descriptor,
                );
                assert_eq!(failed, 0);
                let _descriptor = Local(descriptor as _);
                check(ConvertSecurityDescriptorToStringSecurityDescriptorW(
                    descriptor,
                    SDDL_REVISION_1,
                    DACL_SECURITY_INFORMATION,
                    &mut text,
                    &mut len,
                ))
                .unwrap();
                let _text = Local(text.cast());
                let units = std::slice::from_raw_parts(text, len as usize);
                String::from_utf16_lossy(units)
                    .trim_end_matches('\0')
                    .to_string()
            }
        }

        #[test]
        fn only_the_current_user_is_on_the_access_list() {
            let dir = tempfile::tempdir().unwrap();
            let (new, renamed) = (dir.path().join("new"), dir.path().join("renamed"));
            drop(create_new(&new).unwrap());
            crate::fsio::rename(&new, &renamed).unwrap();

            let list = access_list(&renamed);
            assert!(list.starts_with("D:P"), "{list}");
            assert_eq!(list.matches("(A;").count(), 1, "{list}");
        }
    }
}
