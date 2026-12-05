//! Saved passwords in the OS credential store:
//! - Windows: Windows Credential Manager
//! - macOS: macOS Keychain (`Security.framework`)
//! - Linux: freedesktop.org Secret Service (`libsecret-1.so.0` — GNOME Keyring / KDE Wallet)

const SERVICE: &str = "TapFeed";
const OLD_SERVICE: &str = "Tapo-Viewer";

pub fn account(kind: &str, host: &str, user: &str) -> String {
    format!("{kind}:{}@{}", user.trim().to_lowercase(), host.trim().to_lowercase())
}

// ===========================================================================
// Windows: Credential Manager (100% unchanged)
// ===========================================================================
#[cfg(target_os = "windows")]
mod imp {
    use super::{OLD_SERVICE, SERVICE};
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::Security::Credentials::{
        CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE,
        CRED_TYPE_GENERIC,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn from_wide(p: *const u16) -> String {
        if p.is_null() {
            return String::new();
        }
        unsafe {
            let len = (0..).take_while(|&i| *p.add(i) != 0).count();
            String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
        }
    }

    pub(super) fn read(target: &str) -> Option<(String, String)> {
        unsafe {
            let mut cred: *mut CREDENTIALW = null_mut();
            if CredReadW(wide(target).as_ptr(), CRED_TYPE_GENERIC, 0, &mut cred) == 0 || cred.is_null() {
                return None;
            }
            let c = &*cred;
            let blob = if c.CredentialBlob.is_null() || c.CredentialBlobSize == 0 {
                &[][..]
            } else {
                std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize)
            };
            let units: Vec<u16> = blob.as_chunks::<2>().0.iter().map(|&b| u16::from_le_bytes(b)).collect();
            let password = String::from_utf16_lossy(&units);
            let user = from_wide(c.UserName);
            CredFree(cred as *const _);
            Some((user, password))
        }
    }

    pub(super) fn write(target: &str, user: &str, password: &str) -> Result<(), String> {
        let mut target_w = wide(target);
        let mut user_w = wide(user);
        let mut blob: Vec<u8> = password.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let cred = CREDENTIALW {
            Flags: 0,
            Type: CRED_TYPE_GENERIC,
            TargetName: target_w.as_mut_ptr(),
            Comment: null_mut(),
            LastWritten: FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 },
            CredentialBlobSize: blob.len() as u32,
            CredentialBlob: blob.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            AttributeCount: 0,
            Attributes: null_mut(),
            TargetAlias: null_mut(),
            UserName: user_w.as_mut_ptr(),
        };
        if unsafe { CredWriteW(&cred, 0) } == 0 {
            return Err(format!("Credential Manager refused to save ({})", std::io::Error::last_os_error()));
        }
        Ok(())
    }

    pub(super) fn delete(target: &str) {
        unsafe {
            CredDeleteW(wide(target).as_ptr(), CRED_TYPE_GENERIC, 0);
        }
    }

    pub(super) fn target_for(account: &str) -> String {
        format!("{SERVICE}/{account}")
    }

    pub fn load(account: &str) -> Option<String> {
        if let Some((_, pw)) = read(&target_for(account)) {
            return Some(pw);
        }
        let legacy = [
            format!("{OLD_SERVICE}/{account}"),
            OLD_SERVICE.to_string(),
            format!("{account}@{OLD_SERVICE}"),
        ];
        for t in legacy {
            if let Some((user, pw)) = read(&t) {
                if user == account {
                    let _ = write(&target_for(account), account, &pw);
                    return Some(pw);
                }
            }
        }
        None
    }

    pub fn save(account: &str, password: &str) -> Result<(), String> {
        write(&target_for(account), account, password)
    }

    pub fn remove(account: &str) {
        delete(&target_for(account));
        delete(&format!("{OLD_SERVICE}/{account}"));
        if let Some((user, _)) = read(OLD_SERVICE) {
            if user == account {
                delete(OLD_SERVICE);
            }
        }
        delete(&format!("{account}@{OLD_SERVICE}"));
    }
}

// ===========================================================================
// macOS: Keychain Services (Security.framework)
// ===========================================================================
#[cfg(target_os = "macos")]
mod imp {
    use super::{OLD_SERVICE, SERVICE};
    use std::ffi::{c_char, c_void};
    use std::ptr::{null, null_mut};

    const ERR_SEC_SUCCESS: i32 = 0;
    const ERR_SEC_DUPLICATE_ITEM: i32 = -25299;

    #[link(name = "Security", kind = "framework")]
    extern "C" {
        fn SecKeychainFindGenericPassword(
            keychain_or_array: *const c_void,
            service_name_length: u32,
            service_name: *const c_char,
            account_name_length: u32,
            account_name: *const c_char,
            password_length: *mut u32,
            password_data: *mut *mut c_void,
            item_ref: *mut *mut c_void,
        ) -> i32;

        fn SecKeychainAddGenericPassword(
            keychain: *mut c_void,
            service_name_length: u32,
            service_name: *const c_char,
            account_name_length: u32,
            account_name: *const c_char,
            password_length: u32,
            password_data: *const c_void,
            item_ref: *mut *mut c_void,
        ) -> i32;

        fn SecKeychainItemModifyAttributesAndData(
            item_ref: *mut c_void,
            attr_list: *const c_void,
            length: u32,
            data: *const c_void,
        ) -> i32;

        fn SecKeychainItemDelete(item_ref: *mut c_void) -> i32;
        fn SecKeychainItemFreeContent(attr_list: *mut c_void, data: *mut c_void) -> i32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(cf: *const c_void);
    }

    fn find(service: &str, account: &str) -> Option<String> {
        unsafe {
            let mut pw_len: u32 = 0;
            let mut pw_ptr: *mut c_void = null_mut();
            let status = SecKeychainFindGenericPassword(
                null(),
                service.len() as u32,
                service.as_ptr() as *const c_char,
                account.len() as u32,
                account.as_ptr() as *const c_char,
                &mut pw_len,
                &mut pw_ptr,
                null_mut(),
            );
            if status != ERR_SEC_SUCCESS {
                return None;
            }
            let out = if pw_ptr.is_null() || pw_len == 0 {
                String::new()
            } else {
                let bytes = std::slice::from_raw_parts(pw_ptr as *const u8, pw_len as usize);
                String::from_utf8_lossy(bytes).into_owned()
            };
            if !pw_ptr.is_null() {
                let _ = SecKeychainItemFreeContent(null_mut(), pw_ptr);
            }
            Some(out)
        }
    }

    fn delete_one(service: &str, account: &str) {
        unsafe {
            let mut item: *mut c_void = null_mut();
            let status = SecKeychainFindGenericPassword(
                null(),
                service.len() as u32,
                service.as_ptr() as *const c_char,
                account.len() as u32,
                account.as_ptr() as *const c_char,
                null_mut(),
                null_mut(),
                &mut item,
            );
            if status == ERR_SEC_SUCCESS && !item.is_null() {
                let _ = SecKeychainItemDelete(item);
                CFRelease(item);
            }
        }
    }

    pub fn load(account: &str) -> Option<String> {
        if let Some(pw) = find(SERVICE, account) {
            return Some(pw);
        }
        if let Some(pw) = find(OLD_SERVICE, account) {
            let _ = save(account, &pw);
            return Some(pw);
        }
        None
    }

    pub fn save(account: &str, password: &str) -> Result<(), String> {
        unsafe {
            let status = SecKeychainAddGenericPassword(
                null_mut(),
                SERVICE.len() as u32,
                SERVICE.as_ptr() as *const c_char,
                account.len() as u32,
                account.as_ptr() as *const c_char,
                password.len() as u32,
                password.as_ptr() as *const c_void,
                null_mut(),
            );
            if status == ERR_SEC_SUCCESS {
                return Ok(());
            }
            if status == ERR_SEC_DUPLICATE_ITEM {
                let mut item: *mut c_void = null_mut();
                let find_st = SecKeychainFindGenericPassword(
                    null(),
                    SERVICE.len() as u32,
                    SERVICE.as_ptr() as *const c_char,
                    account.len() as u32,
                    account.as_ptr() as *const c_char,
                    null_mut(),
                    null_mut(),
                    &mut item,
                );
                if find_st == ERR_SEC_SUCCESS && !item.is_null() {
                    let mod_st = SecKeychainItemModifyAttributesAndData(
                        item,
                        null(),
                        password.len() as u32,
                        password.as_ptr() as *const c_void,
                    );
                    CFRelease(item);
                    if mod_st == ERR_SEC_SUCCESS {
                        return Ok(());
                    }
                    return Err(format!("Keychain refused to update item (OSStatus {mod_st})"));
                }
            }
            Err(format!("Keychain refused to save item (OSStatus {status})"))
        }
    }

    pub fn remove(account: &str) {
        delete_one(SERVICE, account);
        delete_one(OLD_SERVICE, account);
    }
}

// ===========================================================================
// Linux: freedesktop.org Secret Service via libsecret-1.so.0 (non-variadic API)
// ===========================================================================
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod imp {
    use super::{OLD_SERVICE, SERVICE};
    use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
    use std::ptr::{null, null_mut};
    use std::sync::OnceLock;

    #[repr(C)]
    struct SecretSchemaAttribute {
        name: *const c_char,
        attr_type: c_int,
    }

    #[repr(C)]
    struct SecretSchema {
        name: *const c_char,
        flags: c_int,
        attributes: [SecretSchemaAttribute; 32],
        reserved: c_int,
        reserved1: *mut c_void,
        reserved2: *mut c_void,
        reserved3: *mut c_void,
        reserved4: *mut c_void,
        reserved5: *mut c_void,
        reserved6: *mut c_void,
        reserved7: *mut c_void,
    }

    unsafe impl Sync for SecretSchema {}

    #[repr(C)]
    #[allow(dead_code)]
    struct GError {
        domain: u32,
        code: c_int,
        message: *const c_char,
    }

    static SCHEMA: SecretSchema = {
        const ZERO: SecretSchemaAttribute = SecretSchemaAttribute { name: null(), attr_type: 0 };
        let mut attrs = [ZERO; 32];
        attrs[0] = SecretSchemaAttribute {
            name: b"service\0".as_ptr() as *const c_char,
            attr_type: 0, // SECRET_SCHEMA_ATTRIBUTE_STRING
        };
        attrs[1] = SecretSchemaAttribute {
            name: b"account\0".as_ptr() as *const c_char,
            attr_type: 0,
        };
        SecretSchema {
            name: b"com.zaifears.tapfeed.Password\0".as_ptr() as *const c_char,
            flags: 0, // SECRET_SCHEMA_NONE
            attributes: attrs,
            reserved: 0,
            reserved1: null_mut(),
            reserved2: null_mut(),
            reserved3: null_mut(),
            reserved4: null_mut(),
            reserved5: null_mut(),
            reserved6: null_mut(),
            reserved7: null_mut(),
        }
    };

    struct LibSecret {
        _secret: libloading::Library,
        _glib: libloading::Library,
        storev_sync: unsafe extern "C" fn(
            *const SecretSchema,
            *mut c_void,
            *const c_char,
            *const c_char,
            *const c_char,
            *mut c_void,
            *mut *mut GError,
        ) -> c_int,
        lookupv_sync: unsafe extern "C" fn(
            *const SecretSchema,
            *mut c_void,
            *mut c_void,
            *mut *mut GError,
        ) -> *mut c_char,
        clearv_sync: unsafe extern "C" fn(
            *const SecretSchema,
            *mut c_void,
            *mut c_void,
            *mut *mut GError,
        ) -> c_int,
        password_free: unsafe extern "C" fn(*mut c_char),
        hash_new: unsafe extern "C" fn(
            unsafe extern "C" fn(*const c_void) -> c_uint,
            unsafe extern "C" fn(*const c_void, *const c_void) -> c_int,
        ) -> *mut c_void,
        hash_insert: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> c_int,
        hash_unref: unsafe extern "C" fn(*mut c_void),
        str_hash: unsafe extern "C" fn(*const c_void) -> c_uint,
        str_equal: unsafe extern "C" fn(*const c_void, *const c_void) -> c_int,
        error_free: unsafe extern "C" fn(*mut GError),
    }

    unsafe impl Send for LibSecret {}
    unsafe impl Sync for LibSecret {}

    fn api() -> Option<&'static LibSecret> {
        static API: OnceLock<Option<LibSecret>> = OnceLock::new();
        API.get_or_init(|| unsafe {
            let secret = libloading::Library::new("libsecret-1.so.0").ok()?;
            let glib = libloading::Library::new("libglib-2.0.so.0").ok()?;
            let storev_sync = *secret.get(b"secret_password_storev_sync\0").ok()?;
            let lookupv_sync = *secret.get(b"secret_password_lookupv_sync\0").ok()?;
            let clearv_sync = *secret.get(b"secret_password_clearv_sync\0").ok()?;
            let password_free = *secret.get(b"secret_password_free\0").ok()?;
            let hash_new = *glib.get(b"g_hash_table_new\0").ok()?;
            let hash_insert = *glib.get(b"g_hash_table_insert\0").ok()?;
            let hash_unref = *glib.get(b"g_hash_table_unref\0").ok()?;
            let str_hash = *glib.get(b"g_str_hash\0").ok()?;
            let str_equal = *glib.get(b"g_str_equal\0").ok()?;
            let error_free = *glib.get(b"g_error_free\0").ok()?;
            Some(LibSecret {
                _secret: secret,
                _glib: glib,
                storev_sync,
                lookupv_sync,
                clearv_sync,
                password_free,
                hash_new,
                hash_insert,
                hash_unref,
                str_hash,
                str_equal,
                error_free,
            })
        })
        .as_ref()
    }

    fn cstr(s: &str) -> CString {
        CString::new(s).unwrap_or_else(|_| CString::new("").unwrap())
    }

    unsafe fn with_attrs<T>(
        lib: &LibSecret,
        service: &str,
        account: &str,
        f: impl FnOnce(*mut c_void) -> T,
    ) -> T {
        let k_srv = cstr("service");
        let v_srv = cstr(service);
        let k_acc = cstr("account");
        let v_acc = cstr(account);
        let table = (lib.hash_new)(lib.str_hash, lib.str_equal);
        (lib.hash_insert)(table, k_srv.as_ptr() as *mut c_void, v_srv.as_ptr() as *mut c_void);
        (lib.hash_insert)(table, k_acc.as_ptr() as *mut c_void, v_acc.as_ptr() as *mut c_void);
        let res = f(table);
        (lib.hash_unref)(table);
        res
    }

    fn lookup(service: &str, account: &str) -> Option<String> {
        let lib = api()?;
        unsafe {
            with_attrs(lib, service, account, |attrs| {
                let mut err: *mut GError = null_mut();
                let ptr = (lib.lookupv_sync)(&SCHEMA, attrs, null_mut(), &mut err);
                if !err.is_null() {
                    (lib.error_free)(err);
                    return None;
                }
                if ptr.is_null() {
                    return None;
                }
                let out = CStr::from_ptr(ptr).to_string_lossy().into_owned();
                (lib.password_free)(ptr);
                Some(out)
            })
        }
    }

    pub fn load(account: &str) -> Option<String> {
        if let Some(pw) = lookup(SERVICE, account) {
            return Some(pw);
        }
        if let Some(pw) = lookup(OLD_SERVICE, account) {
            let _ = save(account, &pw);
            return Some(pw);
        }
        None
    }

    pub fn save(account: &str, password: &str) -> Result<(), String> {
        let lib = api().ok_or_else(|| "libsecret-1.so.0 not available for saving passwords".to_string())?;
        let label = cstr(&format!("{SERVICE}/{account}"));
        let pw = cstr(password);
        // SECRET_COLLECTION_DEFAULT = "default"
        let collection = cstr("default");
        unsafe {
            with_attrs(lib, SERVICE, account, |attrs| {
                let mut err: *mut GError = null_mut();
                let ok = (lib.storev_sync)(
                    &SCHEMA,
                    attrs,
                    collection.as_ptr(),
                    label.as_ptr(),
                    pw.as_ptr(),
                    null_mut(),
                    &mut err,
                );
                if !err.is_null() {
                    let msg = if (*err).message.is_null() {
                        "Secret Service refused to save".to_string()
                    } else {
                        CStr::from_ptr((*err).message).to_string_lossy().into_owned()
                    };
                    (lib.error_free)(err);
                    return Err(msg);
                }
                if ok == 0 {
                    return Err("Secret Service refused to save".into());
                }
                Ok(())
            })
        }
    }

    pub fn remove(account: &str) {
        let Some(lib) = api() else { return };
        for srv in [SERVICE, OLD_SERVICE] {
            unsafe {
                with_attrs(lib, srv, account, |attrs| {
                    let mut err: *mut GError = null_mut();
                    let _ = (lib.clearv_sync)(&SCHEMA, attrs, null_mut(), &mut err);
                    if !err.is_null() {
                        (lib.error_free)(err);
                    }
                });
            }
        }
    }
}

pub fn load(account: &str) -> Option<String> {
    imp::load(account)
}

pub fn save(account: &str, password: &str) -> Result<(), String> {
    imp::save(account, password)
}

pub fn remove(account: &str) {
    imp::remove(account)
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::imp::{read, target_for, write};
    use super::*;

    /// Writes test entries to Credential Manager and removes them: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn reads_old_name_and_copies() {
        let acc = "camera:tapfeed-selftest@192.0.2.1";
        remove(acc);
        write(&format!("{OLD_SERVICE}/{acc}"), acc, "pässwörd 1").unwrap();
        assert_eq!(load(acc).as_deref(), Some("pässwörd 1"), "old 2.0 entry is read");
        assert!(read(&target_for(acc)).is_some(), "and copied under the new name");
        remove(acc);
        assert!(load(acc).is_none(), "forget removes both");

        write(&format!("{acc}@{OLD_SERVICE}"), acc, "py").unwrap();
        assert_eq!(load(acc).as_deref(), Some("py"), "Python keyring layout is read");
        remove(acc);
        assert!(load(acc).is_none());
    }
}
