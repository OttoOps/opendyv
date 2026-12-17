use std::fs::File;
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{addr_of_mut, null_mut};

use anyhow::{Result, ensure};
use tempfile::{Builder, NamedTempFile};
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetTokenInformation, IsWellKnownSid,
    OWNER_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER, TokenUser, WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE,
};
use windows_sys::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

pub(super) fn winget_owns(exe: &Path) -> io::Result<bool> {
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY};

    for (hive, view) in [
        (HKEY_CURRENT_USER, KEY_WOW64_64KEY),
        (HKEY_LOCAL_MACHINE, KEY_WOW64_64KEY),
        (HKEY_LOCAL_MACHINE, KEY_WOW64_32KEY),
    ] {
        let entries = match RegKey::predef(hive)
            .open_subkey_with_flags(r"Software\Microsoft\Windows\CurrentVersion\Uninstall", KEY_READ | view)
        {
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            result => result?,
        };
        for name in entries.enum_keys() {
            let entry = entries.open_subkey_with_flags(name?, KEY_READ | view)?;
            if super::install::portable_install(exe, |key| entry.get_value(key))? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(super) fn preflight(dir: &Path, image: &File) -> Result<(File, File)> {
    let directory = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir)?;
    private(&directory)?;
    private(image)?;
    let lock = File::options().create(true).truncate(false).write(true).open(dir.join(".opendyv-update.lock"))?;
    Ok((directory, lock))
}

pub(super) fn private(file: &File) -> Result<()> {
    let mut token = null_mut();
    let mut user = [0usize; 32];
    let mut owner = null_mut();
    let mut acl = null_mut();
    let mut descriptor = null_mut();
    let mut length = 0;
    // The token buffer owns the user SID. GetSecurityInfo owns the other SIDs until LocalFree.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let token = OwnedHandle::from_raw_handle(token);
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            user.as_mut_ptr().cast(),
            std::mem::size_of_val(&user) as u32,
            &mut length,
        ) == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        let user_sid = (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        let error = GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut descriptor,
        );
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error as i32).into());
        }
        let safe = !owner.is_null()
            && EqualSid(owner, user_sid) != 0
            && !acl.is_null()
            && (0..(*acl).AceCount).all(|index| {
                let mut ace = null_mut();
                if GetAce(acl, index.into(), &mut ace) == 0
                    || u32::from((*ace.cast::<ACE_HEADER>()).AceType) != ACCESS_ALLOWED_ACE_TYPE
                {
                    return false;
                }
                let sid = addr_of_mut!((*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart).cast();
                EqualSid(sid, user_sid) != 0
                    || IsWellKnownSid(sid, WinLocalSystemSid) != 0
                    || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
            });
        LocalFree(descriptor);
        ensure!(safe, "update requires a private, user-owned Windows installation, update manually");
    }
    Ok(())
}

pub(super) fn stage(dir: &Path) -> io::Result<NamedTempFile> {
    Builder::new().prefix(".opendyv-").suffix(".exe").make_in(dir, |path| {
        File::options()
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_DELETE)
            .access_mode(FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE)
            .open(path)
    })
}

pub(super) fn replace(staged: NamedTempFile, target: &Path) -> std::io::Result<()> {
    use std::mem::{offset_of, size_of, size_of_val};
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_RENAME_INFO, FileRenameInfoEx, SetFileInformationByHandle};
    use windows_sys::Win32::System::WindowsProgramming::{
        FILE_RENAME_FLAG_POSIX_SEMANTICS, FILE_RENAME_FLAG_REPLACE_IF_EXISTS,
    };

    let file = staged.as_file();
    let name: Vec<u16> = target.as_os_str().encode_wide().collect();
    let length = size_of_val(name.as_slice());
    let bytes = size_of::<FILE_RENAME_INFO>() + length;
    let mut buffer = vec![0usize; bytes.div_ceil(size_of::<usize>())];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    // FILE_RENAME_INFO ends in a variable-length UTF-16 name. The zeroed allocation is pointer-aligned.
    let ok = unsafe {
        (*info).Anonymous.Flags = FILE_RENAME_FLAG_POSIX_SEMANTICS | FILE_RENAME_FLAG_REPLACE_IF_EXISTS;
        (*info).FileNameLength = length as u32;
        let dest = info.byte_add(offset_of!(FILE_RENAME_INFO, FileName)).cast::<u16>();
        dest.copy_from_nonoverlapping(name.as_ptr(), name.len());
        SetFileInformationByHandle(file.as_raw_handle(), FileRenameInfoEx, info.cast(), bytes as u32)
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn has_package_identity() -> Result<bool> {
    use windows_sys::Win32::Foundation::{APPMODEL_ERROR_NO_PACKAGE, ERROR_INSUFFICIENT_BUFFER};
    use windows_sys::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName;

    let mut length = 0;
    match unsafe { GetCurrentPackageFullName(&mut length, std::ptr::null_mut()) } {
        APPMODEL_ERROR_NO_PACKAGE => Ok(false),
        ERROR_INSUFFICIENT_BUFFER => Ok(true),
        error => Err(std::io::Error::from_raw_os_error(error as i32).into()),
    }
}
