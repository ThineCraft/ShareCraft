//! Setting a folder's permissions from SDDL text (`SetKernelObjectSecurity`), reading its access
//! list back, and whether this process is elevated. Calling Windows takes unsafe code, which the
//! crate denies everywhere else.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::null_mut;

use crate::settings_file::acl_windows::{Local, account_name, sid_text};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_SHARING_VIOLATION, ERROR_SUCCESS, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW, SDDL_REVISION_1,
    SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_REVISION, AddAce, CreatePrivateObjectSecurityEx,
    DACL_SECURITY_INFORMATION, DestroyPrivateObjectSecurity, EqualSid, GENERIC_MAPPING,
    GROUP_SECURITY_INFORMATION, GetAce, GetKernelObjectSecurity, GetSecurityDescriptorControl,
    GetSecurityDescriptorDacl, GetSecurityDescriptorGroup, GetSecurityDescriptorOwner,
    GetTokenInformation, INHERITED_ACE, InitializeAcl, InitializeSecurityDescriptor,
    OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_AUTO_INHERIT_REQ,
    SE_DACL_AUTO_INHERITED, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR,
    SEF_AVOID_OWNER_CHECK, SEF_AVOID_PRIVILEGE_CHECK, SEF_DACL_AUTO_INHERIT,
    SEF_DEFAULT_GROUP_FROM_PARENT, SEF_DEFAULT_OWNER_FROM_PARENT, SetKernelObjectSecurity,
    SetSecurityDescriptorControl, SetSecurityDescriptorDacl, SetSecurityDescriptorGroup,
    SetSecurityDescriptorOwner, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ALL_ACCESS,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_EXECUTE,
    FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle, OPEN_EXISTING, READ_CONTROL,
    WRITE_DAC, WRITE_OWNER,
};

/// `SECURITY_DESCRIPTOR_REVISION` (in a part of `windows-sys` not otherwise needed).
const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// `path` as a NUL-terminated UTF-16 name.
fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
    let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    if name.iter().filter(|&&unit| unit == 0).count() > 1 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(name)
}

/// The security descriptor `sddl` describes, as Windows reads it; freed when dropped.
fn descriptor(sddl: &str) -> io::Result<Local> {
    let text: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: `text` is NUL-terminated and lives until the call returns; `descriptor` is valid
    // for a write, and the size is not asked for.
    let made = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            text.as_ptr(),
            SDDL_REVISION_1,
            &raw mut descriptor,
            null_mut(),
        )
    };
    if made == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Local(descriptor))
}

/// Makes the folder `path` (its parent must be there) with the owner and access list of `sddl`
/// from the start, so it is never open to more. An access list that is not protected is made
/// with what the parent passes on already added: given an access list, Windows makes it the
/// whole of the folder's, protected, and Administrators, the owner of a part made for a service
/// alone, could then not even open it to set it (CI round 1). [`apply`] afterwards sets it
/// again.
pub(super) fn create(path: &Path, sddl: &str) -> io::Result<()> {
    let name = wide_path(path)?;
    let descriptor = descriptor(sddl)?;
    let wanted = parts(descriptor.0)?;
    // Kept alive while `made` points into them.
    let full;
    let mut made;
    let security: PSECURITY_DESCRIPTOR = if wanted.protected || wanted.dacl.is_null() {
        descriptor.0
    } else {
        let parent_path = path
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no folder above it"))?;
        let (parent, _) =
            open_own(parent_path, READ_CONTROL, false).map_err(|e| at(parent_path, &e))?;
        let mut parent = read_descriptor(&parent).map_err(|e| at(parent_path, &e))?;
        let group = parts(parent.as_mut_ptr().cast())?.group;
        let mut creator_of = creator(wanted.owner, group, wanted.dacl, false, false)?;
        full = inherited(parent.as_mut_ptr().cast(), creator_of.as_ptr(), true)?;
        let full_parts = parts(full.0)?;
        made = creator(wanted.owner, null_mut(), full_parts.dacl, false, false)?;
        made.as_ptr()
    };
    let attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
        lpSecurityDescriptor: security,
        bInheritHandle: 0,
    };
    // SAFETY: `name` is NUL-terminated; `attributes` points to the live descriptor and both live
    // until the call returns.
    if unsafe { CreateDirectoryW(name.as_ptr(), &raw const attributes) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The owner of `path`: its identifier as text, and its account's name if Windows knows it.
/// The caller has checked that `path` is not a link.
pub(super) fn owner(path: &Path) -> io::Result<(String, Option<String>)> {
    let name = wide_path(path)?;
    let mut owner: PSID = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: `name` is NUL-terminated and lives until the call returns; the out pointers are
    // valid for writes, and those not asked for are null.
    let code = unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &raw mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &raw mut descriptor,
        )
    };
    if code != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(code.cast_signed()));
    }
    // `owner` points into the descriptor, which lives until this function returns.
    let _descriptor = Local(descriptor);
    if owner.is_null() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "no owner"));
    }
    Ok((sid_text(owner)?, account_name(owner)))
}

/// Makes the new file `path` (`CREATE_NEW`) with the owner and access list of `sddl` from the
/// start, open for writing. The handle may write whatever the access list says: Windows grants
/// the creator what it asked for.
pub(crate) fn create_private_file(path: &Path, sddl: &str) -> io::Result<std::fs::File> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    let name = wide_path(path)?;
    let descriptor = descriptor(sddl)?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    // SAFETY: `name` is NUL-terminated; `attributes` points to the live descriptor and both live
    // until the call returns; no template.
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_WRITE,
            0,
            &raw const attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the handle was just opened, is valid, and nothing else owns it.
    Ok(std::fs::File::from(unsafe {
        OwnedHandle::from_raw_handle(handle)
    }))
}

/// A handle Windows opened, closed when dropped.
struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle was opened by `open_own` and is not used after this.
        unsafe { CloseHandle(self.0) };
    }
}

/// `error` with `path` in front, so a failure deep in a folder says where.
fn at(path: &Path, error: &io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

/// Opens `path` itself, never what a junction or link there leads to
/// (`FILE_FLAG_OPEN_REPARSE_POINT`), for `access`; with `pin`, no one may delete or rename it
/// while it is open, so a folder cannot be swapped for a junction while what it holds is
/// changed. Answers the handle and the file's attributes.
fn open_own(path: &Path, access: u32, pin: bool) -> io::Result<(Handle, u32)> {
    let name = wide_path(path)?;
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE | if pin { 0 } else { FILE_SHARE_DELETE };
    // SAFETY: `name` is NUL-terminated and lives until the call returns; no security attributes
    // and no template.
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            // Reading the attributes too, for the check below; NTFS grants it to whoever may
            // list the folder above.
            access | FILE_READ_ATTRIBUTES,
            share,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let handle = Handle(handle);
    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is open and `information` is valid for a write.
    if unsafe { GetFileInformationByHandle(handle.0, &raw mut information) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((handle, information.dwFileAttributes))
}

/// The owner, group and access list of the open file `handle`, as a self-relative descriptor in
/// a buffer aligned for it.
fn read_descriptor(handle: &Handle) -> io::Result<Vec<u64>> {
    let what = OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let mut needed = 0_u32;
    // SAFETY: asking for the size alone; nothing is written but `needed`.
    unsafe { GetKernelObjectSecurity(handle.0, what, null_mut(), 0, &raw mut needed) };
    if needed == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buffer = vec![0_u64; (needed as usize).div_ceil(8)];
    let length = u32::try_from(buffer.len() * 8).map_err(io::Error::other)?;
    // SAFETY: the buffer is `length` bytes, valid for writes.
    if unsafe {
        GetKernelObjectSecurity(
            handle.0,
            what,
            buffer.as_mut_ptr().cast(),
            length,
            &raw mut needed,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(buffer)
}

/// The owner, group and access list of the descriptor `descriptor` (pointers into it, null when
/// it has none), and whether its access list is protected from inheriting.
struct Parts {
    owner: PSID,
    group: PSID,
    dacl: *mut ACL,
    protected: bool,
}

fn parts(descriptor: PSECURITY_DESCRIPTOR) -> io::Result<Parts> {
    let (mut present, mut defaulted) = (0, 0);
    let mut parts = Parts {
        owner: null_mut(),
        group: null_mut(),
        dacl: null_mut(),
        protected: false,
    };
    // SAFETY: `descriptor` is a live descriptor; the out pointers are valid for writes.
    let read = unsafe {
        GetSecurityDescriptorDacl(
            descriptor,
            &raw mut present,
            &raw mut parts.dacl,
            &raw mut defaulted,
        ) != 0
            && GetSecurityDescriptorOwner(descriptor, &raw mut parts.owner, &raw mut defaulted) != 0
            && GetSecurityDescriptorGroup(descriptor, &raw mut parts.group, &raw mut defaulted) != 0
    };
    if !read {
        return Err(io::Error::last_os_error());
    }
    if present == 0 {
        parts.dacl = null_mut();
    }
    let (mut control, mut revision) = (0_u16, 0_u32);
    // SAFETY: as above.
    if unsafe { GetSecurityDescriptorControl(descriptor, &raw mut control, &raw mut revision) } == 0
    {
        return Err(io::Error::last_os_error());
    }
    parts.protected = control & SE_DACL_PROTECTED != 0;
    Ok(parts)
}

/// An absolute descriptor made here, and the access list it points to.
struct Creator {
    descriptor: Vec<u64>,
    _dacl: Vec<u64>,
}

impl Creator {
    fn as_ptr(&mut self) -> PSECURITY_DESCRIPTOR {
        self.descriptor.as_mut_ptr().cast()
    }
}

/// A descriptor with `owner` and `group` (each may be null) and the entries of `dacl` (none if
/// it is null), without those it inherited when `explicit_only`, protected when `protected`:
/// what a file's permissions are made from before what its folder passes on is added.
fn creator(
    owner: PSID,
    group: PSID,
    dacl: *const ACL,
    explicit_only: bool,
    protected: bool,
) -> io::Result<Creator> {
    let mut entries: Vec<(*const c_void, u32)> = Vec::new();
    let mut revision = ACL_REVISION;
    if !dacl.is_null() {
        // SAFETY: `dacl` is a live access list.
        let (count, list_revision) = unsafe { ((*dacl).AceCount, (*dacl).AclRevision) };
        revision = u32::from(list_revision).max(ACL_REVISION);
        for index in 0..u32::from(count) {
            let mut entry: *mut c_void = null_mut();
            // SAFETY: `dacl` is a valid access list and `entry` is valid for a write.
            if unsafe { GetAce(dacl, index, &raw mut entry) } == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: every entry starts with a header, and `GetAce` returned one of this list.
            let header = unsafe { *entry.cast::<ACE_HEADER>() };
            if explicit_only && u32::from(header.AceFlags) & INHERITED_ACE != 0 {
                continue;
            }
            entries.push((entry.cast_const(), u32::from(header.AceSize)));
        }
    }
    let size = size_of::<ACL>()
        + entries
            .iter()
            .map(|(_, size)| *size as usize)
            .sum::<usize>();
    let mut list = vec![0_u64; size.div_ceil(8)];
    let list_size = u32::try_from(list.len() * 8).map_err(io::Error::other)?;
    let list_ptr: *mut ACL = list.as_mut_ptr().cast();
    // SAFETY: `list` is `list_size` bytes, aligned for an access list.
    if unsafe { InitializeAcl(list_ptr, list_size, revision) } == 0 {
        return Err(io::Error::last_os_error());
    }
    for (entry, size) in entries {
        // SAFETY: `entry` is an entry of `size` bytes in the live `dacl`; the list has room for
        // all of them; `u32::MAX` adds at the end.
        if unsafe { AddAce(list_ptr, revision, u32::MAX, entry, size) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    let mut made = Creator {
        descriptor: vec![0_u64; size_of::<SECURITY_DESCRIPTOR>().div_ceil(8)],
        _dacl: list,
    };
    let descriptor = made.as_ptr();
    // SAFETY: `descriptor` is a buffer large enough for an absolute descriptor; owner, group
    // and access list point to memory that outlives it (the caller's descriptors and `_dacl`).
    let built = unsafe {
        InitializeSecurityDescriptor(descriptor, SECURITY_DESCRIPTOR_REVISION) != 0
            && SetSecurityDescriptorOwner(descriptor, owner, 0) != 0
            && SetSecurityDescriptorGroup(descriptor, group, 0) != 0
            && SetSecurityDescriptorDacl(descriptor, 1, list_ptr, 0) != 0
            && (!protected
                || SetSecurityDescriptorControl(descriptor, SE_DACL_PROTECTED, SE_DACL_PROTECTED)
                    != 0)
    };
    if !built {
        return Err(io::Error::last_os_error());
    }
    Ok(made)
}

/// A descriptor `CreatePrivateObjectSecurityEx` made, freed when dropped.
struct Private(PSECURITY_DESCRIPTOR);

impl Drop for Private {
    fn drop(&mut self) {
        // SAFETY: the descriptor was made by `CreatePrivateObjectSecurityEx` and is not used
        // after this.
        unsafe { DestroyPrivateObjectSecurity(&raw const self.0) };
    }
}

/// The descriptor of a file (a folder when `folder`) made from `creator` in a folder with the
/// descriptor `parent`: `creator`'s own entries, then those `parent` passes on (none if
/// `creator` is protected), marked inherited.
fn inherited(
    parent: PSECURITY_DESCRIPTOR,
    creator: PSECURITY_DESCRIPTOR,
    folder: bool,
) -> io::Result<Private> {
    let mapping = GENERIC_MAPPING {
        GenericRead: FILE_GENERIC_READ,
        GenericWrite: FILE_GENERIC_WRITE,
        GenericExecute: FILE_GENERIC_EXECUTE,
        GenericAll: FILE_ALL_ACCESS,
    };
    let flags = SEF_DACL_AUTO_INHERIT
        | SEF_AVOID_OWNER_CHECK
        | SEF_AVOID_PRIVILEGE_CHECK
        | SEF_DEFAULT_OWNER_FROM_PARENT
        | SEF_DEFAULT_GROUP_FROM_PARENT;
    let mut made: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: both descriptors are live; `made` and `mapping` are valid; no object type and no
    // token (owner and group come from `creator` or `parent`).
    if unsafe {
        CreatePrivateObjectSecurityEx(
            parent,
            creator,
            &raw mut made,
            std::ptr::null(),
            i32::from(folder),
            flags,
            null_mut(),
            &raw const mapping,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(Private(made))
}

/// Sets the access list of the open file `handle`, and its owner when `owner`, to those of
/// `descriptor`, on that file alone: `SetKernelObjectSecurity` passes nothing on.
fn set(handle: &Handle, descriptor: PSECURITY_DESCRIPTOR, owner: bool) -> io::Result<()> {
    let what = DACL_SECURITY_INFORMATION | if owner { OWNER_SECURITY_INFORMATION } else { 0 };
    // Kept marked as taking part in inheritance (`SE_DACL_AUTO_INHERITED`), as
    // `SetNamedSecurityInfoW` leaves it: without the mark, what is made in the folder later gets
    // the folder's entries as its own, not as inherited ones, and an entry later taken off the
    // folder stays on them (CI round 2: `prepare --final` left the installer on db's files).
    let mark = SE_DACL_AUTO_INHERIT_REQ | SE_DACL_AUTO_INHERITED;
    // SAFETY: the handle is open with `WRITE_DAC` (and `WRITE_OWNER` when `owner`); the
    // descriptor is live and only its inheritance marks change.
    if unsafe { SetSecurityDescriptorControl(descriptor, mark, mark) } == 0
        || unsafe { SetKernelObjectSecurity(handle.0, what, descriptor) } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Sets the access list of `path`, and its owner when `sddl` names one, to those of `sddl`. A
/// protected access list (`D:P`) drops what `path` inherited; any other keeps inheriting from
/// its folder. The change is passed on to what `path` holds as Windows would, but never through
/// a junction or link (final review I3): this walks the folders itself, holding each open so it
/// cannot be swapped for a junction meanwhile, and leaves every reparse point, and what it leads
/// to, as it is. A file or folder below that inherits nothing (protected) is left as it is.
pub(crate) fn apply(path: &Path, sddl: &str) -> io::Result<()> {
    let wanted = descriptor(sddl)?;
    let wanted_parts = parts(wanted.0)?;
    if wanted_parts.dacl.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the permissions name no access list",
        ));
    }
    // Only what the owner's own rights allow (reading and changing the access list), unless
    // the owner must change: a folder `create` made for a service alone gives Administrators,
    // its owner, nothing more (CI round 1).
    let (mut top, mut attributes) =
        open_own(path, READ_CONTROL | WRITE_DAC, true).map_err(|e| at(path, &e))?;
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is a junction or link", path.display()),
        ));
    }
    let mut current = read_descriptor(&top).map_err(|e| at(path, &e))?;
    let mut current_parts = parts(current.as_mut_ptr().cast())?;
    // SAFETY: both identifiers are null or point into live descriptors.
    let set_owner = !wanted_parts.owner.is_null()
        && (current_parts.owner.is_null()
            || unsafe { EqualSid(wanted_parts.owner, current_parts.owner) } == 0);
    if set_owner {
        drop(top);
        (top, attributes) = open_own(path, READ_CONTROL | WRITE_DAC | WRITE_OWNER, true)
            .map_err(|e| at(path, &e))?;
        if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is a junction or link", path.display()),
            ));
        }
        current = read_descriptor(&top).map_err(|e| at(path, &e))?;
        current_parts = parts(current.as_mut_ptr().cast())?;
    }
    let parent_path = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} has no folder above it", path.display()),
        )
    })?;
    let (parent, _) =
        open_own(parent_path, READ_CONTROL, false).map_err(|e| at(parent_path, &e))?;
    let mut parent = read_descriptor(&parent).map_err(|e| at(parent_path, &e))?;
    let owner = if set_owner {
        wanted_parts.owner
    } else {
        current_parts.owner
    };
    let mut made = creator(
        owner,
        current_parts.group,
        wanted_parts.dacl,
        false,
        wanted_parts.protected,
    )?;
    let folder = attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
    let new = inherited(parent.as_mut_ptr().cast(), made.as_ptr(), folder)?;
    set(&top, new.0, set_owner).map_err(|e| at(path, &e))?;
    if folder {
        pass_on(&top, path)?;
    }
    Ok(())
}

/// Passes the access list of the folder `folder`, open as `handle`, on to what it holds, and
/// on down: every file and folder keeps its own entries and gets those its folder passes on.
/// Reparse points are neither changed nor entered; protected ones are left as they are.
fn pass_on(handle: &Handle, folder: &Path) -> io::Result<()> {
    let mut parent = read_descriptor(handle).map_err(|e| at(folder, &e))?;
    for entry in std::fs::read_dir(folder).map_err(|e| at(folder, &e))? {
        let path = entry.map_err(|e| at(folder, &e))?.path();
        let access = READ_CONTROL | WRITE_DAC;
        let (child, attributes) = match open_own(&path, access, true) {
            Ok(opened) => opened,
            // Gone meanwhile: nothing to set.
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            // A file another program holds open and lets be deleted (PostgreSQL does): it need
            // not be pinned, only a folder does.
            Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION.cast_signed()) => {
                let (child, attributes) =
                    open_own(&path, access, false).map_err(|e| at(&path, &e))?;
                if attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
                    && attributes & FILE_ATTRIBUTE_DIRECTORY != 0
                {
                    return Err(at(&path, &e));
                }
                (child, attributes)
            }
            Err(e) => return Err(at(&path, &e)),
        };
        if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            continue;
        }
        let mut current = read_descriptor(&child).map_err(|e| at(&path, &e))?;
        let current_parts = parts(current.as_mut_ptr().cast())?;
        if current_parts.protected {
            continue;
        }
        let mut made = creator(
            current_parts.owner,
            current_parts.group,
            current_parts.dacl,
            true,
            false,
        )?;
        let is_folder = attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
        let new = inherited(parent.as_mut_ptr().cast(), made.as_ptr(), is_folder)?;
        set(&child, new.0, false).map_err(|e| at(&path, &e))?;
        if is_folder {
            pass_on(&child, &path)?;
        }
    }
    Ok(())
}

/// The entries of `path`'s access list: identifier, access mask and flags, in order.
pub(super) fn dacl_entries(path: &Path) -> io::Result<Vec<(String, u32, u8)>> {
    let name = wide_path(path)?;
    let mut dacl: *mut ACL = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: `name` is NUL-terminated and lives until the call returns; the out pointers are
    // valid for writes, and those not asked for are null.
    let code = unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &raw mut dacl,
            null_mut(),
            &raw mut descriptor,
        )
    };
    if code != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(code.cast_signed()));
    }
    let _descriptor = Local(descriptor);
    if dacl.is_null() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "no access list"));
    }
    // SAFETY: `dacl` is a non-null access list inside the live descriptor.
    let count = unsafe { (*dacl).AceCount };
    let mut entries = Vec::with_capacity(usize::from(count));
    for index in 0..u32::from(count) {
        let mut entry: *mut c_void = null_mut();
        // SAFETY: `dacl` is a valid access list and `entry` is valid for a write.
        if unsafe { GetAce(dacl, index, &raw mut entry) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let entry = entry.cast::<ACCESS_ALLOWED_ACE>();
        // SAFETY: every entry starts with a header, and `GetAce` returned one of this list.
        let header = unsafe { (*entry).Header };
        if header.AceType != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("an access entry of type {}", header.AceType),
            ));
        }
        // SAFETY: an entry of type 0 is laid out as `ACCESS_ALLOWED_ACE`; its identifier starts
        // at `SidStart` and lies inside the entry.
        let (mask, sid) = unsafe { ((*entry).Mask, (&raw mut (*entry).SidStart).cast()) };
        entries.push((sid_text(sid)?, mask, header.AceFlags));
    }
    Ok(entries)
}

/// Whether this process's token is elevated; false if that cannot be read.
pub(super) fn is_elevated() -> bool {
    let mut token: HANDLE = null_mut();
    // SAFETY: the current process's handle is always valid and `token` is valid for a write.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) } == 0 {
        return false;
    }
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut size = 0;
    // SAFETY: `elevation` is a `TOKEN_ELEVATION`, the size passed is its own, and `size` is valid
    // for a write.
    let done = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            (&raw mut elevation).cast(),
            u32::try_from(size_of::<TOKEN_ELEVATION>()).unwrap_or(0),
            &raw mut size,
        )
    };
    // SAFETY: `token` was opened above and is not used again.
    unsafe { CloseHandle(token) };
    done != 0 && elevation.TokenIsElevated != 0
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::install_windows::{StatePart, state_sddl};
    use crate::settings_file::acl_windows::{current_user_sid, service_sid};

    // Windows reads each part's permissions text; nothing is set.
    #[test]
    fn install_windows_sddl_is_accepted_by_windows() {
        let server = service_sid("ShareCraft").unwrap();
        let postgres = service_sid("ShareCraftPostgreSQL").unwrap();
        let me = current_user_sid().unwrap();
        for part in [StatePart::Root].into_iter().chain(StatePart::INSIDE) {
            for installer in [None, Some(me.as_str())] {
                let sddl = state_sddl(part, &server, &postgres, installer);
                assert!(descriptor(&sddl).is_ok(), "{sddl}");
            }
        }
        let tls = super::super::tls_files::tls_sddl(&server);
        assert!(descriptor(&tls).is_ok(), "{tls}");
        assert!(descriptor("D:(A;;XX;;;nonsense)").is_err());
    }

    /// A folder on NTFS (H: here, the runner's temporary folder elsewhere) for real permissions.
    fn ntfs_temp() -> tempfile::TempDir {
        if Path::new(r"H:\").is_dir() {
            tempfile::tempdir_in(r"H:\").unwrap()
        } else {
            tempfile::tempdir().unwrap()
        }
    }

    fn protected(path: &Path) -> bool {
        let (handle, _) = open_own(path, READ_CONTROL, false).unwrap();
        let mut buffer = read_descriptor(&handle).unwrap();
        parts(buffer.as_mut_ptr().cast()).unwrap().protected
    }

    fn mklink_junction(link: &Path, target: &Path) {
        let done = std::process::Command::new("cmd.exe")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(done.status.success(), "{done:?}");
    }

    const OTHER: &str = "S-1-5-80-1";
    const PG: &str = "S-1-5-80-2";

    // Final review I3: the permissions are passed on as Windows would (own entries kept, the
    // folder's added as inherited), but never through a junction: what it leads to is left as
    // it was. Only this test's own folders change.
    #[test]
    fn install_windows_apply_passes_on_but_never_through_a_junction() {
        let temp = ntfs_temp();
        let me = current_user_sid().unwrap();
        let top = temp.path().join("top");
        let sub = top.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("file.txt"), "x").unwrap();
        // An entry of the file's own, which stays.
        apply(&sub.join("file.txt"), "D:(A;;FR;;;S-1-5-32-545)").unwrap();
        let target = temp.path().join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("kept.txt"), "kept").unwrap();
        let link = sub.join("link");
        mklink_junction(&link, &target);
        let before = (
            dacl_entries(&target).unwrap(),
            dacl_entries(&target.join("kept.txt")).unwrap(),
        );

        let root = format!(
            "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{me})(A;OINP;0x1200a9;;;{OTHER})"
        );
        for _ in 0..2 {
            apply(&top, &root).unwrap();
            apply(&sub, &format!("D:(A;OICI;FA;;;{PG})")).unwrap();
        }
        assert!(protected(&top));
        assert!(!protected(&sub));
        let entries = dacl_entries(&sub).unwrap();
        // Its own entry, then those of `top` it inherits (OI|CI|inherited); the OI|NP entry
        // reaches the files directly in `top` only.
        assert_eq!(
            entries,
            vec![
                (PG.to_owned(), FILE_ALL_ACCESS, 0x03),
                ("S-1-5-18".to_owned(), FILE_ALL_ACCESS, 0x13),
                ("S-1-5-32-544".to_owned(), FILE_ALL_ACCESS, 0x13),
                (me.clone(), FILE_ALL_ACCESS, 0x13),
            ]
        );
        let file = dacl_entries(&sub.join("file.txt")).unwrap();
        assert_eq!(
            file,
            vec![
                ("S-1-5-32-545".to_owned(), FILE_GENERIC_READ, 0x00),
                (PG.to_owned(), FILE_ALL_ACCESS, 0x10),
                ("S-1-5-18".to_owned(), FILE_ALL_ACCESS, 0x10),
                ("S-1-5-32-544".to_owned(), FILE_ALL_ACCESS, 0x10),
                (me.clone(), FILE_ALL_ACCESS, 0x10),
            ]
        );
        let after = (
            dacl_entries(&target).unwrap(),
            dacl_entries(&target.join("kept.txt")).unwrap(),
        );
        assert_eq!(after, before, "the permissions went through the junction");
        for (sid, ..) in after.0.iter().chain(&after.1) {
            assert!(sid != PG && sid != OTHER, "{after:?}");
        }
        // A junction at the top is refused.
        let error = apply(&link, &root).unwrap_err();
        assert!(error.to_string().contains("junction"), "{error}");
        assert_eq!(
            (
                dacl_entries(&target).unwrap(),
                dacl_entries(&target.join("kept.txt")).unwrap()
            ),
            before
        );
        // The junction goes, not what it leads to.
        std::fs::remove_dir(&link).unwrap();
        assert!(target.join("kept.txt").is_file());
    }

    // Final review I3, db's `prepare --final`: an entry taken off a folder goes from what it
    // holds too.
    #[test]
    fn install_windows_apply_takes_an_entry_off_what_the_folder_holds() {
        let temp = ntfs_temp();
        let me = current_user_sid().unwrap();
        let top = temp.path().join("top");
        let db = top.join("db");
        std::fs::create_dir_all(db.join("base")).unwrap();
        std::fs::write(db.join("base").join("1"), "x").unwrap();
        apply(
            &top,
            &format!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{me})"),
        )
        .unwrap();
        apply(&db, &format!("D:(A;OICI;FA;;;{PG})(A;OICI;FA;;;{OTHER})")).unwrap();
        let file = db.join("base").join("1");
        assert!(
            dacl_entries(&file)
                .unwrap()
                .iter()
                .any(|(sid, ..)| sid == OTHER)
        );
        apply(&db, &format!("D:(A;OICI;FA;;;{PG})")).unwrap();
        for path in [db.clone(), db.join("base"), file] {
            let entries = dacl_entries(&path).unwrap();
            assert!(entries.iter().all(|(sid, ..)| sid != OTHER), "{entries:?}");
            assert!(entries.iter().any(|(sid, ..)| sid == PG), "{entries:?}");
        }
    }

    // CI round 2: a file made in a folder `create` made gets its entries as inherited ones, so
    // an entry taken off the folder later goes from the file too (db's `prepare --final`).
    #[test]
    fn install_windows_what_a_created_folder_gets_later_follows_it() {
        let temp = ntfs_temp();
        let me = current_user_sid().unwrap();
        let top = temp.path().join("top");
        std::fs::create_dir(&top).unwrap();
        apply(
            &top,
            &format!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{me})"),
        )
        .unwrap();
        let db = top.join("db");
        let sddl = format!("O:{me}D:(A;OICI;FA;;;{PG})(A;OICI;FA;;;{OTHER})");
        create(&db, &sddl).unwrap();
        apply(&db, &sddl).unwrap();
        let file = db.join("PG_VERSION");
        std::fs::write(&file, "18\n").unwrap();
        let made = dacl_entries(&file).unwrap();
        assert!(
            made.iter().all(|(_, _, flags)| flags & 0x10 != 0),
            "{made:?}"
        );
        apply(&db, &format!("O:{me}D:(A;OICI;FA;;;{PG})")).unwrap();
        for path in [db.clone(), file] {
            let entries = dacl_entries(&path).unwrap();
            assert!(entries.iter().all(|(sid, ..)| sid != OTHER), "{entries:?}");
            assert!(entries.iter().any(|(sid, ..)| sid == PG), "{entries:?}");
        }
    }

    // CI round 1: a folder `create` made with an access list for a service alone (as data and
    // logs are) leaves its owner only the owner's rights, which hold no `WRITE_OWNER`; setting
    // the same owner again must not need it.
    #[test]
    fn install_windows_apply_on_a_folder_only_its_owner_may_change() {
        let temp = ntfs_temp();
        let me = current_user_sid().unwrap();
        let folder = temp.path().join("data");
        let sddl = format!("O:{me}D:(A;OICI;0x1301bf;;;{OTHER})");
        create(&folder, &sddl).unwrap();
        // Made with what its folder passes on, not protected.
        assert!(!protected(&folder));
        let made = dacl_entries(&folder).unwrap();
        assert!(
            made.iter().any(|(_, _, flags)| flags & 0x10 != 0),
            "{made:?}"
        );
        apply(&folder, &sddl).unwrap();
        let entries = dacl_entries(&folder).unwrap();
        assert_eq!(
            entries.first(),
            Some(&(OTHER.to_owned(), 0x0013_01bf, 0x03))
        );
        // What it inherits came on too.
        assert!(
            entries.iter().any(|(_, _, flags)| flags & 0x10 != 0),
            "{entries:?}"
        );
        // Given back to this user so the folder can go.
        apply(&folder, &format!("O:{me}D:(A;OICI;FA;;;{me})")).unwrap();
    }

    // Final review C2: the file is made with exactly the permissions given.
    #[test]
    fn install_windows_private_file_has_its_permissions_from_the_start() {
        use std::io::Write;
        let temp = ntfs_temp();
        let me = current_user_sid().unwrap();
        let path = temp.path().join("secret");
        let mut file =
            create_private_file(&path, &format!("D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FR;;;{me})"))
                .unwrap();
        file.write_all(b"written").unwrap();
        drop(file);
        assert!(protected(&path));
        assert_eq!(
            dacl_entries(&path).unwrap(),
            vec![
                ("S-1-5-18".to_owned(), FILE_ALL_ACCESS, 0),
                ("S-1-5-32-544".to_owned(), FILE_ALL_ACCESS, 0),
                (me, FILE_GENERIC_READ, 0),
            ]
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"written");
        // Never over a file that is there.
        assert!(create_private_file(&path, "D:P(A;;FA;;;SY)").is_err());
    }
}
