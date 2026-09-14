//! Native Windows process access with query/read permissions only.
//!
//! Opening a process never changes privileges or launches an elevated helper.
//! Callers must separately verify the module fingerprints before decoding data.

#[cfg(any(all(windows, target_pointer_width = "64"), test))]
fn is_master_duel_executable(path: &[u16]) -> bool {
    let name = path
        .rsplit(|&ch| ch == u16::from(b'\\') || ch == u16::from(b'/'))
        .next()
        .unwrap_or_default();
    let expected = b"masterduel.exe";
    name.len() == expected.len()
        && name.iter().zip(expected).all(|(&actual, &expected)| {
            let lowercase = if (u16::from(b'A')..=u16::from(b'Z')).contains(&actual) {
                actual + u16::from(b'a' - b'A')
            } else {
                actual
            };
            lowercase == u16::from(expected)
        })
}

#[cfg(all(windows, target_pointer_width = "64"))]
mod platform {
    use super::is_master_duel_executable;
    use crate::memory::{Module, ReadMemory};
    use crate::{Error, Result};
    use std::ffi::{c_void, OsString};
    use std::mem::size_of;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;
    use std::ptr::{self, NonNull};

    type Handle = *mut c_void;
    type Bool = i32;

    const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
    const PROCESS_VM_READ: u32 = 0x0010;
    const READ_ACCESS: u32 = PROCESS_QUERY_INFORMATION | PROCESS_VM_READ;
    const LIST_MODULES_ALL: u32 = 0x03;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_INVALID_HANDLE: u32 = 6;
    const ERROR_INVALID_PARAMETER: u32 = 87;
    const ERROR_PARTIAL_COPY: u32 = 299;
    const ERROR_NOT_FOUND: u32 = 1168;
    const PATH_CAPACITY: usize = 32768;
    const MAX_MODULES: usize = 4096;

    #[repr(C)]
    struct ModuleInfo {
        base: *mut c_void,
        image_size: u32,
        entry_point: *mut c_void,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit_handle: Bool, process_id: u32) -> Handle;
        fn CloseHandle(handle: Handle) -> Bool;
        fn GetLastError() -> u32;
        fn QueryFullProcessImageNameW(
            process: Handle,
            flags: u32,
            name: *mut u16,
            size: *mut u32,
        ) -> Bool;
        fn IsWow64Process(process: Handle, is_wow64: *mut Bool) -> Bool;
        fn ReadProcessMemory(
            process: Handle,
            address: *const c_void,
            buffer: *mut c_void,
            size: usize,
            bytes_read: *mut usize,
        ) -> Bool;
    }

    #[link(name = "psapi")]
    extern "system" {
        fn EnumProcessModulesEx(
            process: Handle,
            modules: *mut Handle,
            buffer_bytes: u32,
            needed_bytes: *mut u32,
            filter: u32,
        ) -> Bool;
        fn GetModuleInformation(
            process: Handle,
            module: Handle,
            information: *mut ModuleInfo,
            information_bytes: u32,
        ) -> Bool;
        fn GetModuleFileNameExW(
            process: Handle,
            module: Handle,
            filename: *mut u16,
            capacity: u32,
        ) -> u32;
    }

    fn os_error(code: u32) -> Error {
        match code {
            ERROR_ACCESS_DENIED => Error::AccessDenied,
            ERROR_INVALID_HANDLE | ERROR_INVALID_PARAMETER | ERROR_NOT_FOUND => {
                Error::ProcessUnavailable
            }
            _ => Error::MemoryRead { os_code: code },
        }
    }

    /// Owns one handle opened with exactly `0x0410` access rights.
    ///
    /// This type has no `Clone` implementation. Module handles obtained from
    /// PSAPI are borrowed module addresses and are never passed to CloseHandle.
    pub struct WindowsProcess {
        handle: NonNull<c_void>,
        pid: u32,
    }

    impl WindowsProcess {
        /// Open only a 64-bit process whose executable basename is masterduel.exe.
        pub fn open(pid: u32) -> Result<Self> {
            // SAFETY: OpenProcess takes scalar arguments. The returned handle
            // becomes uniquely owned immediately so every subsequent error closes it.
            let raw = unsafe { OpenProcess(READ_ACCESS, 0, pid) };
            let handle = NonNull::new(raw).ok_or_else(|| os_error(unsafe { GetLastError() }))?;
            let process = Self { handle, pid };

            let mut path = vec![0u16; PATH_CAPACITY];
            let mut length = path.len() as u32;
            // SAFETY: path and length are writable for the declared sizes;
            // process retains ownership of its valid handle throughout the call.
            if unsafe {
                QueryFullProcessImageNameW(process.raw(), 0, path.as_mut_ptr(), &mut length)
            } == 0
            {
                return Err(os_error(unsafe { GetLastError() }));
            }
            let length = length as usize;
            if length == 0 || length >= path.len() || path[..length].contains(&0) {
                return Err(Error::InvalidData("invalid process image path"));
            }
            if !is_master_duel_executable(&path[..length]) {
                return Err(Error::InvalidData(
                    "target executable must be masterduel.exe",
                ));
            }

            let mut is_wow64 = 0;
            // SAFETY: is_wow64 is a writable BOOL and the handle is owned here.
            if unsafe { IsWow64Process(process.raw(), &mut is_wow64) } == 0 {
                return Err(os_error(unsafe { GetLastError() }));
            }
            if is_wow64 != 0 {
                return Err(Error::UnsupportedPlatform);
            }
            Ok(process)
        }

        pub fn pid(&self) -> u32 {
            self.pid
        }

        fn raw(&self) -> Handle {
            self.handle.as_ptr()
        }

        pub fn modules(&self) -> Result<Vec<Module>> {
            let mut handles = vec![ptr::null_mut(); 128];
            let mut complete = false;
            // A changing module list must not cause an unbounded resize loop.
            for _ in 0..8 {
                let mut needed = 0u32;
                let available = (handles.len() * size_of::<Handle>()) as u32;
                // SAFETY: handles is a writable, initialized HMODULE array;
                // available is its byte capacity and needed is a writable DWORD.
                if unsafe {
                    EnumProcessModulesEx(
                        self.raw(),
                        handles.as_mut_ptr(),
                        available,
                        &mut needed,
                        LIST_MODULES_ALL,
                    )
                } == 0
                {
                    return Err(os_error(unsafe { GetLastError() }));
                }
                if needed as usize % size_of::<Handle>() != 0 {
                    return Err(Error::InvalidData("invalid module-list size"));
                }
                let count = needed as usize / size_of::<Handle>();
                if count == 0 {
                    return Err(Error::ProcessUnavailable);
                }
                if count > MAX_MODULES {
                    return Err(Error::InvalidData("module-list bound exceeded"));
                }
                if needed <= available {
                    handles.truncate(count);
                    complete = true;
                    break;
                }
                handles.resize(count, ptr::null_mut());
            }
            if !complete {
                return Err(Error::UnstableSnapshot);
            }

            let mut modules = Vec::with_capacity(handles.len());
            for module in handles {
                if module.is_null() {
                    return Err(Error::UnstableSnapshot);
                }
                let mut information = ModuleInfo {
                    base: ptr::null_mut(),
                    image_size: 0,
                    entry_point: ptr::null_mut(),
                };
                // SAFETY: information has the repr(C) MODULEINFO layout and
                // the declared size. module is a borrowed PSAPI module address.
                if unsafe {
                    GetModuleInformation(
                        self.raw(),
                        module,
                        &mut information,
                        size_of::<ModuleInfo>() as u32,
                    )
                } == 0
                {
                    return Err(os_error(unsafe { GetLastError() }));
                }
                if information.base.is_null() || information.image_size == 0 {
                    return Err(Error::UnstableSnapshot);
                }
                let mut filename = vec![0u16; PATH_CAPACITY];
                // SAFETY: filename is writable for its complete UTF-16 capacity.
                let length = unsafe {
                    GetModuleFileNameExW(
                        self.raw(),
                        module,
                        filename.as_mut_ptr(),
                        filename.len() as u32,
                    )
                };
                if length == 0 {
                    return Err(os_error(unsafe { GetLastError() }));
                }
                let length = length as usize;
                // A successful PSAPI call can still truncate the path. Refuse
                // a full buffer rather than fingerprinting an incomplete path.
                if length >= filename.len() - 1 || filename[..length].contains(&0) {
                    return Err(Error::InvalidData("module path is truncated or invalid"));
                }
                let path = PathBuf::from(OsString::from_wide(&filename[..length]));
                let name = path
                    .file_name()
                    .ok_or(Error::InvalidData("module path has no basename"))?
                    .to_string_lossy()
                    .into_owned();
                modules.push(Module {
                    name,
                    path,
                    base: information.base as usize as u64,
                    size: u64::from(information.image_size),
                });
            }
            Ok(modules)
        }
    }

    impl ReadMemory for WindowsProcess {
        fn read_exact(&self, address: u64, output: &mut [u8]) -> Result<()> {
            // Never leave caller-visible partial process data after any failure.
            output.fill(0);
            if output.is_empty() {
                return Ok(());
            }
            let start = usize::try_from(address)
                .map_err(|_| Error::InvalidData("memory address is out of range"))?;
            start
                .checked_add(output.len())
                .ok_or(Error::InvalidData("memory address overflow"))?;
            if start == 0 {
                return Err(Error::InvalidData("null memory address"));
            }
            let mut bytes_read = 0usize;
            // SAFETY: the foreign address is never dereferenced locally. The
            // output slice and bytes_read are writable for their declared sizes.
            let success = unsafe {
                ReadProcessMemory(
                    self.raw(),
                    start as *const c_void,
                    output.as_mut_ptr().cast(),
                    output.len(),
                    &mut bytes_read,
                )
            };
            if success == 0 {
                let code = unsafe { GetLastError() };
                output.fill(0);
                return Err(os_error(code));
            }
            if bytes_read != output.len() {
                output.fill(0);
                return Err(Error::MemoryRead {
                    os_code: ERROR_PARTIAL_COPY,
                });
            }
            Ok(())
        }
    }

    impl Drop for WindowsProcess {
        fn drop(&mut self) {
            // SAFETY: this is the sole owner of the real OpenProcess handle.
            // A Drop implementation cannot report CloseHandle errors; no raw
            // handle is exposed or reused after this call.
            unsafe {
                CloseHandle(self.raw());
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn access_mask_contains_only_query_and_read() {
            assert_eq!(READ_ACCESS, 0x0410);
        }

        #[test]
        fn win32_failures_use_structured_errors() {
            assert!(matches!(os_error(5), Error::AccessDenied));
            assert!(matches!(os_error(6), Error::ProcessUnavailable));
            assert!(matches!(os_error(87), Error::ProcessUnavailable));
            assert!(matches!(os_error(299), Error::MemoryRead { os_code: 299 }));
        }
    }
}

#[cfg(not(all(windows, target_pointer_width = "64")))]
mod platform {
    use crate::memory::{Module, ReadMemory};
    use crate::{Error, Result};

    pub struct WindowsProcess {
        pid: u32,
    }

    impl WindowsProcess {
        pub fn open(_pid: u32) -> Result<Self> {
            Err(Error::UnsupportedPlatform)
        }

        pub fn pid(&self) -> u32 {
            self.pid
        }

        pub fn modules(&self) -> Result<Vec<Module>> {
            Err(Error::UnsupportedPlatform)
        }
    }

    impl ReadMemory for WindowsProcess {
        fn read_exact(&self, _address: u64, output: &mut [u8]) -> Result<()> {
            output.fill(0);
            Err(Error::UnsupportedPlatform)
        }
    }
}

pub use platform::WindowsProcess;

#[cfg(test)]
mod tests {
    use super::is_master_duel_executable;

    fn accepts(path: &str) -> bool {
        is_master_duel_executable(&path.encode_utf16().collect::<Vec<_>>())
    }

    #[test]
    fn validates_only_the_executable_basename() {
        assert!(accepts(r"E:\Different Library\游戏\masterduel.exe"));
        assert!(accepts(r"C:\GAMES\MASTERDUEL.EXE"));
        assert!(!accepts(r"C:\Games\masterduel.exe.bak"));
        assert!(!accepts(r"C:\Games\not-masterduel.exe"));
        assert!(!accepts(r"C:\masterduel.exe\other.exe"));
        assert!(!accepts(r"C:\masterduel.exe\"));
        assert!(!accepts(""));
    }
}
