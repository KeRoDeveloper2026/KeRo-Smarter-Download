//! Small helpers for the program's own keys under HKEY_CURRENT_USER:
//! write one string value (making the key when it is not there yet), read
//! one back, or remove a whole key tree. Everything lives in the user's
//! own part of the registry, so none of this needs an administrator.
//! The value name "" is the key's own (default) value.
//!
//! On other systems the same functions do nothing, so the program still
//! builds and runs there; only Windows ever sees a registry.

#[cfg(windows)]
mod imp {
    use anyhow::bail;
    use windows_sys::Win32::Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS,
    };
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_EXPAND_SZ,
        REG_OPTION_NON_VOLATILE, REG_SZ,
    };

    /// A registry key that is closed when it goes out of scope, on every
    /// path out of the function that opened it.
    struct Key(HKEY);

    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: self.0 came from a successful open/create in this
            // module and is closed exactly here, once.
            unsafe { RegCloseKey(self.0) };
        }
    }

    /// `s` as UTF-16 with the NUL the registry functions ask for.
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn create_key(path: &str) -> anyhow::Result<Key> {
        let wpath = wide(path);
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: wpath is NUL-terminated and lives for the call, and key
        // is a valid out pointer. No class and no security attributes.
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                wpath.as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                std::ptr::null(),
                &mut key,
                std::ptr::null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            bail!("could not create the registry key {path} (error {status})");
        }
        Ok(Key(key))
    }

    /// Ok(None) when the key is simply not there.
    fn open_key(path: &str) -> anyhow::Result<Option<Key>> {
        let wpath = wide(path);
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: as create_key, with read access only.
        let status =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, wpath.as_ptr(), 0, KEY_READ, &mut key) };
        match status {
            ERROR_SUCCESS => Ok(Some(Key(key))),
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(None),
            _ => bail!("could not open the registry key {path} (error {status})"),
        }
    }

    pub fn set_string(path: &str, name: &str, value: &str) -> anyhow::Result<()> {
        let key = create_key(path)?;
        let wname = wide(name);
        let wvalue = wide(value);
        // SAFETY: the value bytes are the UTF-16 of `value` including its
        // NUL, and their byte count is what cbdata says.
        let status = unsafe {
            RegSetValueExW(
                key.0,
                wname.as_ptr(),
                0,
                REG_SZ,
                wvalue.as_ptr() as *const u8,
                (wvalue.len() * 2) as u32,
            )
        };
        if status != ERROR_SUCCESS {
            bail!("could not write the registry value in {path} (error {status})");
        }
        Ok(())
    }

    pub fn get_string(path: &str, name: &str) -> anyhow::Result<Option<String>> {
        let Some(key) = open_key(path)? else {
            return Ok(None);
        };
        let wname = wide(name);
        let mut ty: u32 = 0;
        let mut size: u32 = 0;
        // SAFETY: first call only asks for the type and the byte count, so
        // the data pointer is null and the size starts at 0.
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                wname.as_ptr(),
                std::ptr::null(),
                &mut ty,
                std::ptr::null_mut(),
                &mut size,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if status != ERROR_SUCCESS {
            bail!("could not read the registry value in {path} (error {status})");
        }
        if ty != REG_SZ && ty != REG_EXPAND_SZ {
            bail!("the registry value in {path} is not a string");
        }
        let mut buf = vec![0u8; size as usize];
        // SAFETY: buf has room for the `size` bytes the first call
        // reported, and size is updated to what was really read.
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                wname.as_ptr(),
                std::ptr::null(),
                &mut ty,
                buf.as_mut_ptr(),
                &mut size,
            )
        };
        if status != ERROR_SUCCESS {
            bail!("could not read the registry value in {path} (error {status})");
        }
        buf.truncate(size as usize);
        let mut units: Vec<u16> = buf
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        while units.last() == Some(&0) {
            units.pop();
        }
        Ok(Some(String::from_utf16_lossy(&units)))
    }

    pub fn delete_tree(path: &str) -> anyhow::Result<()> {
        let wpath = wide(path);
        // SAFETY: wpath is NUL-terminated and lives for the call.
        let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wpath.as_ptr()) };
        match status {
            // Deleting a key that is not there is the wanted end state.
            ERROR_SUCCESS | ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(()),
            _ => bail!("could not delete the registry key {path} (error {status})"),
        }
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn set_string(_path: &str, _name: &str, _value: &str) -> anyhow::Result<()> {
        Ok(())
    }

    pub fn get_string(_path: &str, _name: &str) -> anyhow::Result<Option<String>> {
        Ok(None)
    }

    pub fn delete_tree(_path: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

pub use imp::{delete_tree, get_string, set_string};
