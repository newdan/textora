use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

use chacha20poly1305::aead::rand_core::{OsRng, RngCore};
use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};
use rustix::fs::{Mode, OFlags};
use tempfile::NamedTempFile;
use zeroize::Zeroizing;

use super::{CredentialVault, SensitiveText, Source, sync_directory};

const CREDENTIALS: &str = "credentials";
const KEY_FILE: &str = "credentials.key";
const FORMAT: &[u8] = b"Notora/Synology/v1";
const KEY_BYTES: usize = 32;
const NONCE_BYTES: usize = 24;
const TAG_BYTES: usize = 16;
const MAX_PASSWORD_BYTES: usize = 64 * 1024;
const MAX_RECORD_BYTES: usize = FORMAT.len() + NONCE_BYTES + MAX_PASSWORD_BYTES + TAG_BYTES;
const PRIVATE_DIRECTORY: u32 = 0o700;
const PRIVATE_FILE: u32 = 0o600;

fn record_path(vault: &CredentialVault, source: &Source) -> PathBuf {
    vault.profile.join(CREDENTIALS).join(format!("{}.enc", source.id))
}

// Authenticate the destination, even if a copied workspace reuses an existing source UUID.
fn associated_bytes(source: &Source) -> Vec<u8> {
    let mut binding = FORMAT.to_vec();
    binding.extend_from_slice(source.id.as_bytes());
    binding.extend_from_slice(&(source.server.len() as u64).to_be_bytes());
    binding.extend_from_slice(source.server.as_bytes());
    binding.extend_from_slice(source.account.as_bytes());
    binding
}

pub(super) fn read(vault: &CredentialVault, source: &Source) -> io::Result<SensitiveText> {
    let mut record = Vec::new();
    open_private(&record_path(vault, source))?
        .take((MAX_RECORD_BYTES + 1) as u64)
        .read_to_end(&mut record)?;
    if record.len() > MAX_RECORD_BYTES {
        return Err(ErrorKind::InvalidData.into());
    }
    let (nonce, ciphertext) = record
        .strip_prefix(FORMAT)
        .and_then(|body| body.split_at_checked(NONCE_BYTES))
        .ok_or(ErrorKind::InvalidData)?;
    let cipher = load_cipher(key_directory(vault)?)?;
    let payload = Payload { msg: ciphertext, aad: &associated_bytes(source) };
    let plaintext = Zeroizing::new(
        cipher.decrypt(XNonce::from_slice(nonce), payload).map_err(|_| ErrorKind::InvalidData)?,
    );
    let password = std::str::from_utf8(&plaintext).map_err(|_| ErrorKind::InvalidData)?;
    Ok(SensitiveText::new(password.to_owned()))
}

pub(super) fn write(
    vault: &CredentialVault,
    source: &Source,
    password: &SensitiveText,
) -> io::Result<()> {
    let secret = password.expose().as_bytes();
    if secret.len() > MAX_PASSWORD_BYTES {
        return Err(ErrorKind::InvalidInput.into());
    }
    let directory = vault.profile.join(CREDENTIALS);
    ensure_private_directory(&directory)?;
    let cipher = load_or_create_cipher(key_directory(vault)?)?;
    let mut nonce = [0; NONCE_BYTES];
    OsRng.try_fill_bytes(&mut nonce).map_err(|_| io::Error::other("系统随机数不可用"))?;
    let payload = Payload { msg: secret, aad: &associated_bytes(source) };
    let ciphertext =
        cipher.encrypt(XNonce::from_slice(&nonce), payload).map_err(|_| ErrorKind::InvalidData)?;
    let mut staged = NamedTempFile::new_in(&directory)?;
    staged.write_all(FORMAT)?;
    staged.write_all(&nonce)?;
    staged.write_all(&ciphertext)?;
    staged.as_file().sync_all()?;
    staged.persist(record_path(vault, source))?;
    sync_directory(&directory)
}

pub(super) fn remove(vault: &CredentialVault, source: &Source) -> io::Result<()> {
    let directory = vault.profile.join(CREDENTIALS);
    match check_directory(&directory).and_then(|()| fs::remove_file(record_path(vault, source))) {
        Ok(()) => sync_directory(&directory),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn key_directory(vault: &CredentialVault) -> io::Result<&Path> {
    vault.key_directory.as_deref().ok_or_else(|| ErrorKind::NotFound.into())
}

fn load_cipher(directory: &Path) -> io::Result<XChaCha20Poly1305> {
    let mut file = open_private(&directory.join(KEY_FILE))?;
    if file.metadata()?.len() != KEY_BYTES as u64 {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut key = Zeroizing::new([0; KEY_BYTES]);
    file.read_exact(&mut *key)?;
    Ok(XChaCha20Poly1305::new((&*key).into()))
}

fn load_or_create_cipher(directory: &Path) -> io::Result<XChaCha20Poly1305> {
    match load_cipher(directory) {
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        result => return result,
    }
    ensure_private_directory(directory)?;
    let mut key = Zeroizing::new([0; KEY_BYTES]);
    OsRng.try_fill_bytes(&mut *key).map_err(|_| io::Error::other("系统随机数不可用"))?;
    let mut staged = NamedTempFile::new_in(directory)?;
    staged.write_all(&*key)?;
    staged.as_file().sync_all()?;
    // Concurrent first logins must all use the same winning key.
    match staged.persist_noclobber(directory.join(KEY_FILE)) {
        Ok(_) => sync_directory(directory)?,
        Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.error),
    }
    load_cipher(directory)
}

fn ensure_private_directory(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(PRIVATE_DIRECTORY).create(path)?;
    check_directory(path)
}

fn check_directory(path: &Path) -> io::Result<()> {
    let attributes = fs::symlink_metadata(path)?;
    if !attributes.is_dir() || !private_mode(&attributes, PRIVATE_DIRECTORY) {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn private_mode(attributes: &fs::Metadata, mode: u32) -> bool {
    attributes.uid() == rustix::process::geteuid().as_raw() && attributes.mode() & 0o777 == mode
}

fn open_private(path: &Path) -> io::Result<File> {
    check_directory(path.parent().ok_or(ErrorKind::InvalidInput)?)?;
    let options = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let file = File::from(rustix::fs::open(path, options, Mode::empty())?);
    let attributes = file.metadata()?;
    if !attributes.is_file() || attributes.nlink() != 1 || !private_mode(&attributes, PRIVATE_FILE)
    {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}
