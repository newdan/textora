use std::ptr::{NonNull, null_mut};

use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, GetLastError};
use windows_sys::Win32::Security::Credentials::{
    CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC,
    CRED_TYPE_MAXIMUM, CREDENTIALW, CredDeleteW, CredFree, CredGetSessionTypes, CredReadW,
    CredWriteW,
};
use zeroize::{Zeroize, Zeroizing};

use super::{CREDENTIAL_SERVICE, SensitiveText, Source};

pub(super) fn available() -> bool {
    let mut maximum_persist = [0; CRED_TYPE_MAXIMUM as usize];
    // The array holds one writable entry for each credential type requested.
    let checked = unsafe { CredGetSessionTypes(CRED_TYPE_MAXIMUM, maximum_persist.as_mut_ptr()) };
    checked != 0 && maximum_persist[CRED_TYPE_GENERIC as usize] >= CRED_PERSIST_LOCAL_MACHINE
}

pub(super) fn read(source: &Source) -> Option<SensitiveText> {
    let target = credential_target(source);
    let mut credential = null_mut();
    // The target is NUL-terminated and the output pointer is writable for this call.
    if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) } == 0 {
        return None;
    }
    let credential = ReadCredential(NonNull::new(credential)?);
    // CredReadW allocated the record, which stays live until ReadCredential is dropped.
    let record = unsafe { credential.0.as_ref() };
    let length = record.CredentialBlobSize;
    if length == 0 {
        return Some(SensitiveText::new(String::new()));
    }
    if length > CRED_MAX_CREDENTIAL_BLOB_SIZE || record.CredentialBlob.is_null() {
        return None;
    }
    // The blob belongs to the same allocation and is exclusively owned by this call.
    let bytes = unsafe { std::slice::from_raw_parts_mut(record.CredentialBlob, length as usize) };
    let password = std::str::from_utf8(bytes).ok().map(|text| SensitiveText::new(text.to_owned()));
    bytes.zeroize();
    password
}

pub(super) fn write(source: &Source, password: &SensitiveText) -> bool {
    let bytes = password.expose().as_bytes();
    if bytes.len() > CRED_MAX_CREDENTIAL_BLOB_SIZE as usize {
        return false;
    }
    let mut target = credential_target(source);
    let mut secret = Zeroizing::new(bytes.to_vec());
    let credential = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: target.as_mut_ptr(),
        CredentialBlobSize: secret.len() as u32,
        CredentialBlob: if secret.is_empty() { null_mut() } else { secret.as_mut_ptr() },
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        ..CREDENTIALW::default()
    };
    // The target and credential blob remain allocated until the synchronous call returns.
    let written = unsafe { CredWriteW(&credential, 0) };
    written != 0
}

pub(super) fn remove(source: &Source) -> bool {
    let target = credential_target(source);
    // The target is NUL-terminated. Read the last error immediately if deletion fails.
    unsafe {
        CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) != 0 || GetLastError() == ERROR_NOT_FOUND
    }
}

fn credential_target(source: &Source) -> Vec<u16> {
    format!("{CREDENTIAL_SERVICE}/{}", source.id).encode_utf16().chain([0]).collect()
}

struct ReadCredential(NonNull<CREDENTIALW>);

impl Drop for ReadCredential {
    fn drop(&mut self) {
        // This owner is constructed only from a successful CredReadW allocation.
        unsafe { CredFree(self.0.as_ptr().cast()) };
    }
}
