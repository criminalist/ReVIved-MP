//! Hardware identity: a stable machine fingerprint plus the server-side pepper.
//!
//! The client collects only stable, non-personal machine identifiers (on Windows: the Windows
//! `MachineGuid` and the system volume serial number), hashes them into a [`Hwid`], and sends that
//! 32-byte value. The server never stores it directly: it applies [`HwidPepper`] (an HMAC-SHA-256
//! key that lives beside the database, not in it) and stores the resulting [`HwidKey`]. That means
//!
//! * a stolen database dump does not reveal fingerprints that could be replayed elsewhere, and
//! * a client cannot forge another account's stored key without the server's pepper.
//!
//! A hardware change (a new disk, a Windows reinstall that resets `MachineGuid`) produces a new
//! fingerprint; that is intentional and is handled by an explicit rebind through the players API.

use std::fmt;
use std::str::FromStr;

use hmac::{Hmac, Mac};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Length of a fingerprint and of a peppered key, in bytes.
pub const HWID_LEN: usize = 32;
/// Length of the hexadecimal form.
pub const HWID_HEX_LEN: usize = HWID_LEN * 2;

/// Domain separator so these hashes can never collide with another use of SHA-256 in the project.
const HWID_DOMAIN: &[u8] = b"revived.hwid.v1";
/// Separate domain for the server-side HMAC, so `pepper.key(hwid)` is not just `sha256(pepper||hwid)`.
const KEY_DOMAIN: &[u8] = b"revived.hwid.key.v1";

/// Failures while collecting or parsing a hardware id.
#[derive(Debug, Error)]
pub enum HwidError {
    /// Hex input must be exactly 64 characters.
    #[error("a hardware id needs 64 hexadecimal characters, got {got}")]
    HexLength {
        /// Number of characters supplied.
        got: usize,
    },
    /// Stored keys must be exactly 32 bytes.
    #[error("a hardware key needs 32 bytes, got {got}")]
    ByteLength {
        /// Number of bytes supplied.
        got: usize,
    },
    /// A character outside `0-9a-fA-F`.
    #[error("a hardware id must contain only hexadecimal characters")]
    NotHex,
    /// The pepper environment variable is missing.
    #[error("the hardware-id pepper is not set in {0}")]
    MissingPepper(String),
    /// A Windows API call failed.
    #[cfg_attr(not(windows), allow(dead_code))]
    #[error("cannot read the Windows machine identity: {0}")]
    Windows(String),
    /// HWID collection is only implemented on Windows; other platforms can still hash raw parts.
    #[error("collecting a hardware id is not supported on this platform")]
    Unsupported,
}

/// A client machine fingerprint: a 32-byte SHA-256 digest of stable machine identifiers.
///
/// This value travels over the network. Do not store it as-is; pepper it with [`HwidPepper`] first.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Hwid([u8; HWID_LEN]);

impl Hwid {
    /// Wrap an already-computed digest (for example, one received from a trusted launcher).
    pub fn from_bytes(bytes: [u8; HWID_LEN]) -> Self {
        Self(bytes)
    }

    /// Hash labelled parts into a fingerprint. Labels and lengths are included, so
    /// `[("ab", b"c")]` and `[("a", b"bc")]` produce different ids.
    pub fn from_parts(parts: &[(&str, &[u8])]) -> Self {
        let mut hash = Sha256::new();
        hash.update((HWID_DOMAIN.len() as u32).to_be_bytes());
        hash.update(HWID_DOMAIN);
        hash.update((parts.len() as u32).to_be_bytes());
        for (label, value) in parts {
            hash.update((label.len() as u32).to_be_bytes());
            hash.update(label.as_bytes());
            hash.update((value.len() as u64).to_be_bytes());
            hash.update(value);
        }
        let digest = hash.finalize();
        let mut out = [0u8; HWID_LEN];
        out.copy_from_slice(&digest);
        Self(out)
    }

    /// Convenience for a single already-normalised machine id.
    pub fn from_machine_id(raw: &str) -> Self {
        Self::from_parts(&[("machine-id", raw.as_bytes())])
    }

    /// Parse the 64-character hexadecimal form.
    pub fn parse(text: &str) -> Result<Self, HwidError> {
        parse_hex_32(text).map(Self)
    }

    /// Raw digest bytes.
    pub fn as_bytes(&self) -> &[u8; HWID_LEN] {
        &self.0
    }

    /// Borrow the digest as a byte slice (for binding to `bytea`).
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }

    /// Lowercase hexadecimal form.
    pub fn to_hex(&self) -> String {
        hex(&self.0)
    }

    /// Collect the fingerprint of the machine this code runs on.
    ///
    /// Windows uses `HKLM\SOFTWARE\Microsoft\Cryptography\MachineGuid` plus the serial number of
    /// the volume Windows is installed on. Both are stable across reboots and game updates; a
    /// reinstall or disk replacement legitimately changes them.
    ///
    /// Other platforms return [`HwidError::Unsupported`] so the crate still builds on the Linux CI
    /// and server machines; callers there can use [`Hwid::from_parts`] with their own identifiers.
    pub fn current() -> Result<Self, HwidError> {
        #[cfg(windows)]
        {
            let guid = windows_machine_guid()?;
            let volume = windows_system_volume_serial()?;
            Ok(Self::from_parts(&[
                ("windows-machine-guid", guid.as_bytes()),
                ("windows-system-volume", &volume.to_le_bytes()),
            ]))
        }
        #[cfg(not(windows))]
        {
            Err(HwidError::Unsupported)
        }
    }
}

impl fmt::Display for Hwid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for Hwid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = self.to_hex();
        write!(f, "Hwid({}…{})", &text[..8], &text[text.len() - 8..])
    }
}

impl FromStr for Hwid {
    type Err = HwidError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

impl Serialize for Hwid {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for Hwid {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

/// The server-side secret used to turn a client fingerprint into a storable [`HwidKey`].
///
/// Keep it out of the database and out of logs: load it from the environment
/// ([`HwidPepper::from_env`]) or a secret manager. Rotating it invalidates every binding, so a
/// rotation needs a planned re-bind of all accounts.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct HwidPepper([u8; HWID_LEN]);

impl HwidPepper {
    /// Wrap 32 secret bytes (for example, from a secret manager).
    pub fn from_bytes(bytes: [u8; HWID_LEN]) -> Self {
        Self(bytes)
    }

    /// Generate a fresh random pepper (32 bytes from the OS CSPRNG).
    pub fn generate() -> Self {
        let mut bytes = [0u8; HWID_LEN];
        OsRng.fill_bytes(&mut bytes);
        Self(bytes)
    }

    /// Parse a 64-character hexadecimal pepper.
    pub fn parse(text: &str) -> Result<Self, HwidError> {
        parse_hex_32(text).map(Self)
    }

    /// Load a hexadecimal pepper from an environment variable.
    pub fn from_env(name: &str) -> Result<Self, HwidError> {
        let text = std::env::var(name).map_err(|_| HwidError::MissingPepper(name.to_string()))?;
        Self::parse(&text)
    }

    /// Hexadecimal form, for storing the secret in a secret manager. Never log it.
    pub fn to_hex(&self) -> String {
        hex(&self.0)
    }

    /// Turn a client fingerprint into the key stored in `player_hwids.hwid`.
    pub fn key(&self, hwid: &Hwid) -> HwidKey {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.0).expect("HMAC accepts keys of any length");
        mac.update(KEY_DOMAIN);
        mac.update(hwid.as_slice());
        let digest = mac.finalize().into_bytes();
        let mut out = [0u8; HWID_LEN];
        out.copy_from_slice(&digest);
        HwidKey(out)
    }
}

impl fmt::Debug for HwidPepper {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HwidPepper(***)")
    }
}

/// A peppered hardware id, ready for the database.
///
/// Comparisons against it are constant-time only at the HMAC level; the value itself is not secret
/// in the same sense as [`HwidPepper`], but it is still personal data and should not be logged.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HwidKey([u8; HWID_LEN]);

impl HwidKey {
    /// Wrap 32 bytes (tests, migration tools, restores).
    pub fn from_bytes(bytes: [u8; HWID_LEN]) -> Self {
        Self(bytes)
    }

    /// Decode a row from `player_hwids.hwid`.
    pub fn from_slice(bytes: &[u8]) -> Result<Self, HwidError> {
        let array: [u8; HWID_LEN] = bytes
            .try_into()
            .map_err(|_| HwidError::ByteLength { got: bytes.len() })?;
        Ok(Self(array))
    }

    /// Raw bytes for binding to `bytea`.
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for HwidKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HwidKey(***)")
    }
}

fn parse_hex_32(text: &str) -> Result<[u8; HWID_LEN], HwidError> {
    let bytes = text.as_bytes();
    if bytes.len() != HWID_HEX_LEN {
        return Err(HwidError::HexLength { got: bytes.len() });
    }
    let mut out = [0u8; HWID_LEN];
    for (index, pair) in bytes.chunks(2).enumerate() {
        let high = nibble(pair[0]).ok_or(HwidError::NotHex)?;
        let low = nibble(pair[1]).ok_or(HwidError::NotHex)?;
        out[index] = (high << 4) | low;
    }
    Ok(out)
}

fn nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        // Writing to a String cannot fail.
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(windows)]
fn windows_machine_guid() -> Result<String, HwidError> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};

    fn wide(text: &str) -> Vec<u16> {
        OsStr::new(text)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    let subkey = wide(r"SOFTWARE\Microsoft\Cryptography");
    let value = wide("MachineGuid");
    let mut buffer = [0u16; 128];
    let mut size = (buffer.len() * std::mem::size_of::<u16>()) as u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if rc != 0 {
        return Err(HwidError::Windows(format!(
            "RegGetValueW(MachineGuid) returned {rc}"
        )));
    }
    let units = (size as usize / std::mem::size_of::<u16>()).min(buffer.len());
    let end = buffer[..units]
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(units);
    let guid = String::from_utf16_lossy(&buffer[..end]);
    if guid.trim().is_empty() {
        return Err(HwidError::Windows("MachineGuid is empty".into()));
    }
    Ok(guid)
}

#[cfg(windows)]
fn windows_system_volume_serial() -> Result<u32, HwidError> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW;
    use windows_sys::Win32::System::SystemInformation::GetWindowsDirectoryW;

    let mut directory = [0u16; 260];
    let length = unsafe { GetWindowsDirectoryW(directory.as_mut_ptr(), directory.len() as u32) };
    if length == 0 || length as usize >= directory.len() {
        return Err(HwidError::Windows(format!(
            "GetWindowsDirectoryW returned {length} (error {})",
            unsafe { GetLastError() }
        )));
    }
    // "C:\Windows" -> "C:\"; the volume API wants a root path.
    if length < 3 || directory[1] != u16::from(b':') {
        return Err(HwidError::Windows(
            "unexpected Windows directory path".into(),
        ));
    }
    let root = [directory[0], directory[1], directory[2], 0];
    let mut serial = 0u32;
    let mut max_component = 0u32;
    let mut flags = 0u32;
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            std::ptr::null_mut(),
            0,
            &mut serial,
            &mut max_component,
            &mut flags,
            std::ptr::null_mut(),
            0,
        )
    };
    if ok == 0 {
        return Err(HwidError::Windows(format!(
            "GetVolumeInformationW returned 0 (error {})",
            unsafe { GetLastError() }
        )));
    }
    Ok(serial)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trip() {
        let hwid = Hwid::from_parts(&[("test", b"machine")]);
        let text = hwid.to_hex();
        assert_eq!(text.len(), HWID_HEX_LEN);
        assert_eq!(Hwid::parse(&text).unwrap(), hwid);
        assert_eq!(Hwid::from_str(&text).unwrap(), hwid);
        assert_eq!(
            Hwid::parse(&text.to_uppercase()).unwrap(),
            hwid,
            "hex is case-insensitive"
        );
    }

    #[test]
    fn parts_are_unambiguous() {
        let split_the_other_way =
            Hwid::from_parts(&[("ab", b"c")]) != Hwid::from_parts(&[("a", b"bc")]);
        assert!(
            split_the_other_way,
            "labels and lengths must be part of the hash"
        );
        assert_ne!(
            Hwid::from_parts(&[("a", b"1"), ("b", b"2")]),
            Hwid::from_parts(&[("b", b"2"), ("a", b"1")])
        );
        assert_eq!(
            Hwid::from_parts(&[("a", b"1")]),
            Hwid::from_parts(&[("a", b"1")])
        );
    }

    #[test]
    fn rejects_bad_hex() {
        assert!(matches!(
            Hwid::parse("00"),
            Err(HwidError::HexLength { got: 2 })
        ));
        assert!(matches!(
            Hwid::parse(&"0".repeat(63)),
            Err(HwidError::HexLength { got: 63 })
        ));
        let mut text = "0".repeat(64);
        text.replace_range(10..11, "g");
        assert!(matches!(Hwid::parse(&text), Err(HwidError::NotHex)));
        assert_eq!(
            HwidKey::from_slice(&[0u8; 31]).unwrap_err().to_string(),
            "a hardware key needs 32 bytes, got 31"
        );
    }

    #[test]
    fn pepper_separates_keys() {
        let hwid = Hwid::from_parts(&[("test", b"machine")]);
        let a = HwidPepper::from_bytes([7u8; HWID_LEN]);
        let b = HwidPepper::from_bytes([8u8; HWID_LEN]);
        assert_eq!(a.key(&hwid), a.key(&hwid));
        assert_ne!(a.key(&hwid), b.key(&hwid));
        assert_ne!(
            a.key(&hwid),
            a.key(&Hwid::from_parts(&[("test", b"other")]))
        );
        assert_eq!(
            HwidKey::from_slice(a.key(&hwid).as_slice()).unwrap(),
            a.key(&hwid)
        );
    }

    #[test]
    fn generated_peppers_are_random() {
        assert_ne!(HwidPepper::generate(), HwidPepper::generate());
    }

    #[test]
    fn pepper_hex_round_trip() {
        let pepper = HwidPepper::from_bytes([0xabu8; HWID_LEN]);
        assert_eq!(HwidPepper::parse(&pepper.to_hex()).unwrap(), pepper);
        assert_eq!(pepper.to_hex().len(), HWID_HEX_LEN);
    }

    #[test]
    fn missing_pepper_names_the_variable() {
        let name = "REVIVED_DB_TEST_PEPPER_THAT_DOES_NOT_EXIST";
        let err = HwidPepper::from_env(name).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("the hardware-id pepper is not set in {name}")
        );
    }

    #[cfg(windows)]
    #[test]
    fn current_is_stable_when_available() {
        if let Ok(first) = Hwid::current() {
            assert_eq!(first, Hwid::current().unwrap());
        }
    }
}
