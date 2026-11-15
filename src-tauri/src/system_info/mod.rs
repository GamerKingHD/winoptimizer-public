pub mod battery;
pub mod env_vars;
pub mod hardware;
pub mod network;
pub mod os;
pub mod updates;

/// Read a `REG_SZ`/`REG_EXPAND_SZ` value from `HKLM\...` or `HKCU\...` (the first
/// segment of `key` names the hive). `None` for an unknown hive, an unopenable key, or a
/// missing or non-string value. Strings longer than 4096 UTF-16 units are not returned.
pub(super) fn get_registry_string(key: &str, value_name: &str) -> Option<String> {
    let (hive_str, path) = if let Some(pos) = key.find('\\') {
        (&key[..pos], key[pos + 1..].to_string())
    } else {
        return None;
    };

    use windows::core::*;
    use windows::Win32::System::Registry::*;

    let hive = match hive_str {
        "HKLM" => HKEY_LOCAL_MACHINE,
        "HKCU" => HKEY_CURRENT_USER,
        _ => return None,
    };

    unsafe {
        let mut hkey = std::mem::zeroed();
        if RegOpenKeyExW(hive, &HSTRING::from(&path), Some(0), KEY_READ, &mut hkey).is_err() {
            return None;
        }

        let mut buf = [0u16; 4096];
        let mut buf_size = (buf.len() * 2) as u32;
        let mut value_type = REG_VALUE_TYPE::default();

        let result = RegQueryValueExW(
            hkey,
            &HSTRING::from(value_name),
            None,
            Some(&mut value_type as *mut REG_VALUE_TYPE),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut buf_size),
        );

        let _ = RegCloseKey(hkey);

        if result.is_ok() && (value_type == REG_SZ || value_type == REG_EXPAND_SZ) {
            let len = (buf_size as usize / 2).saturating_sub(1);
            Some(String::from_utf16_lossy(&buf[..len]))
        } else {
            None
        }
    }
}
