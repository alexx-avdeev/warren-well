//! Over-the-air update logic shared by the Wi-Fi and BLE paths (see
//! `docs/OTA.md`): the signed `.wwota` release header, version codes, the
//! acceptance checks, the persisted OTA record with its boot / confirm /
//! rollback state machine, and the small JSON shapes reported to the server
//! and over BLE.
//!
//! Nothing here touches flash; the firmware (`src/app/ota.rs`) feeds this
//! module what it reads from otadata and writes back what it decides.

use core::fmt::Write as _;

use ed25519_dalek::{Signature, VerifyingKey};
use heapless::String;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Total header length in front of the app image.
pub const HEADER_LEN: usize = 256;
/// The signature covers header bytes `0..SIGNED_LEN`.
pub const SIGNED_LEN: usize = 192;
pub const MAGIC: [u8; 8] = *b"WWOTA\0\0\x01";
pub const FORMAT: u16 = 1;
pub const PRODUCT: &[u8; 16] = b"warren-well-tank";
pub const CHIP: &str = "esp32c6";
/// Boots allowed for a new image to confirm itself before it is rolled back.
pub const MAX_BOOT_ATTEMPTS: u8 = 3;
/// Uptime after which an unconfirmed image is rolled back.
pub const CONFIRM_DEADLINE_S: u64 = 600;
/// Minimum healthy uptime before an image may be confirmed.
pub const MIN_ALIVE_S: u64 = 60;
/// A version that failed transiently is retried at most this often.
pub const TRANSIENT_RETRY_S: u64 = 3600;
/// Hard cap of the BLE info JSON (fits one notification at ATT MTU 185).
pub const INFO_MAX: usize = 180;

/// Status codes shared by the BLE protocol and `ota.err` (docs/OTA.md §6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum Status {
    Ok = 0,
    Busy = 1,
    BadHeader = 2,
    BadSignature = 3,
    WrongProduct = 4,
    NotNewer = 5,
    TooLarge = 6,
    BadOffset = 7,
    FlashError = 8,
    HashMismatch = 9,
    NoSession = 10,
    PendingVerify = 11,
    LowBattery = 12,
    NotPending = 13,
}

impl Status {
    pub const fn code(self) -> u8 {
        self as u8
    }

    pub const fn name(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Busy => "busy",
            Status::BadHeader => "bad_header",
            Status::BadSignature => "bad_signature",
            Status::WrongProduct => "wrong_product",
            Status::NotNewer => "not_newer",
            Status::TooLarge => "too_large",
            Status::BadOffset => "bad_offset",
            Status::FlashError => "flash_error",
            Status::HashMismatch => "hash_mismatch",
            Status::NoSession => "no_session",
            Status::PendingVerify => "pending_verify",
            Status::LowBattery => "low_battery",
            Status::NotPending => "not_pending",
        }
    }
}

/// Why an update attempt failed or was rolled back (`ota.err`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrKind {
    Status(Status),
    /// The new image reset or crashed `MAX_BOOT_ATTEMPTS` times, or the
    /// bootloader could not load it.
    BootFailed,
    /// Not confirmed within `CONFIRM_DEADLINE_S`.
    NoConfirm,
    /// Non-200 HTTP status on the download.
    Http(u16),
    Connect,
    Timeout,
    /// Transfer cut short (connection dropped, power loss before activation).
    Interrupted,
}

impl ErrKind {
    /// Permanent failures block the version until an explicit retry; the
    /// others are retried at a later check-in.
    pub fn is_permanent(self) -> bool {
        matches!(
            self,
            ErrKind::BootFailed
                | ErrKind::NoConfirm
                | ErrKind::Status(
                    Status::BadHeader
                        | Status::BadSignature
                        | Status::WrongProduct
                        | Status::TooLarge
                        | Status::HashMismatch
                )
        )
    }

    pub fn name(self) -> String<16> {
        let mut s = String::new();
        match self {
            ErrKind::Status(st) => {
                let _ = s.push_str(st.name());
            }
            ErrKind::BootFailed => {
                let _ = s.push_str("boot_failed");
            }
            ErrKind::NoConfirm => {
                let _ = s.push_str("no_confirm");
            }
            ErrKind::Http(code) => {
                let _ = write!(s, "http_{code}");
            }
            ErrKind::Connect => {
                let _ = s.push_str("connect");
            }
            ErrKind::Timeout => {
                let _ = s.push_str("timeout");
            }
            ErrKind::Interrupted => {
                let _ = s.push_str("interrupted");
            }
        }
        s
    }
}

impl From<Status> for ErrKind {
    fn from(s: Status) -> Self {
        ErrKind::Status(s)
    }
}

/// `major * 1_000_000 + minor * 1_000 + patch` for an `x.y.z` version with
/// every part below 1000. Anything else (pre-release tags, 4 parts) is `None`.
pub const fn version_code(v: &str) -> Option<u32> {
    let b = v.as_bytes();
    let mut parts = [0u32; 3];
    let mut idx = 0;
    let mut digits = 0;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'.' {
            if digits == 0 || idx == 2 {
                return None;
            }
            idx += 1;
            digits = 0;
        } else if c.is_ascii_digit() {
            if digits == 3 {
                return None;
            }
            parts[idx] = parts[idx] * 10 + (c - b'0') as u32;
            digits += 1;
        } else {
            return None;
        }
        i += 1;
    }
    if idx != 2 || digits == 0 {
        return None;
    }
    Some(parts[0] * 1_000_000 + parts[1] * 1_000 + parts[2])
}

/// First 8 bytes of SHA-256 over the raw 32-byte public key.
pub fn key_id(public_key: &[u8; 32]) -> [u8; 8] {
    let h = Sha256::digest(public_key);
    let mut id = [0u8; 8];
    id.copy_from_slice(&h[..8]);
    id
}

/// Parsed release header. The signature is checked separately with
/// [`verify_signature`] on the raw bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub flags: u32,
    pub version: String<32>,
    pub version_code: u32,
    pub image_size: u32,
    pub image_sha256: [u8; 32],
    pub build_unix: u64,
    pub key_id: [u8; 8],
}

fn le_u16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn le_u32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn nul_str(b: &[u8]) -> Option<&str> {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    if b[end..].iter().any(|&c| c != 0) {
        return None;
    }
    core::str::from_utf8(&b[..end]).ok()
}

impl Header {
    /// Structural checks: magic, length, format, product and chip.
    pub fn parse(raw: &[u8; HEADER_LEN]) -> Result<Self, Status> {
        if raw[0..8] != MAGIC || le_u16(raw, 8) as usize != HEADER_LEN || le_u16(raw, 10) != FORMAT {
            return Err(Status::BadHeader);
        }
        if &raw[16..32] != PRODUCT || nul_str(&raw[32..40]) != Some(CHIP) {
            return Err(Status::WrongProduct);
        }
        let version = nul_str(&raw[40..72]).ok_or(Status::BadHeader)?;
        let version_code_field = le_u32(raw, 72);
        if version_code(version) != Some(version_code_field) {
            return Err(Status::BadHeader);
        }
        let mut image_sha256 = [0u8; 32];
        image_sha256.copy_from_slice(&raw[80..112]);
        let mut build = [0u8; 8];
        build.copy_from_slice(&raw[112..120]);
        let mut key_id = [0u8; 8];
        key_id.copy_from_slice(&raw[120..128]);
        let mut v = String::new();
        let _ = v.push_str(version);
        Ok(Header {
            flags: le_u32(raw, 12),
            version: v,
            version_code: version_code_field,
            image_size: le_u32(raw, 76),
            image_sha256,
            build_unix: u64::from_le_bytes(build),
            key_id,
        })
    }

    /// Header bytes with a zero signature (the host tool signs `0..SIGNED_LEN`).
    pub fn encode_unsigned(&self) -> [u8; HEADER_LEN] {
        let mut raw = [0u8; HEADER_LEN];
        raw[0..8].copy_from_slice(&MAGIC);
        raw[8..10].copy_from_slice(&(HEADER_LEN as u16).to_le_bytes());
        raw[10..12].copy_from_slice(&FORMAT.to_le_bytes());
        raw[12..16].copy_from_slice(&self.flags.to_le_bytes());
        raw[16..32].copy_from_slice(PRODUCT);
        raw[32..32 + CHIP.len()].copy_from_slice(CHIP.as_bytes());
        raw[40..40 + self.version.len()].copy_from_slice(self.version.as_bytes());
        raw[72..76].copy_from_slice(&self.version_code.to_le_bytes());
        raw[76..80].copy_from_slice(&self.image_size.to_le_bytes());
        raw[80..112].copy_from_slice(&self.image_sha256);
        raw[112..120].copy_from_slice(&self.build_unix.to_le_bytes());
        raw[120..128].copy_from_slice(&self.key_id);
        raw
    }

    /// Total `.wwota` file length.
    pub fn file_len(&self) -> u32 {
        HEADER_LEN as u32 + self.image_size
    }
}

/// Check the Ed25519 signature against the trusted key with a matching `key_id`.
pub fn verify_signature(raw: &[u8; HEADER_LEN], trusted: &[[u8; 32]]) -> Result<(), Status> {
    let id = &raw[120..128];
    let key = trusted
        .iter()
        .find(|k| key_id(k) == id)
        .ok_or(Status::BadSignature)?;
    let vk = VerifyingKey::from_bytes(key).map_err(|_| Status::BadSignature)?;
    let mut sig = [0u8; 64];
    sig.copy_from_slice(&raw[SIGNED_LEN..HEADER_LEN]);
    vk.verify_strict(&raw[..SIGNED_LEN], &Signature::from_bytes(&sig))
        .map_err(|_| Status::BadSignature)
}

/// Device state that decides whether an update may start.
#[derive(Debug, Clone, Copy)]
pub struct Gate {
    pub running_code: u32,
    pub slot_size: u32,
    /// Running image is still on trial.
    pub img_pending: bool,
    /// `ota::power_ok()`; false refuses with `low_battery`.
    pub power_ok: bool,
}

/// Parse, authenticate and check a header for installation (docs/OTA.md §2).
/// `file_len` is what the transport announced (Content-Length or BLE BEGIN).
pub fn accept(raw: &[u8; HEADER_LEN], trusted: &[[u8; 32]], gate: &Gate, file_len: Option<u32>) -> Result<Header, Status> {
    let h = Header::parse(raw)?;
    verify_signature(raw, trusted)?;
    check_gate(gate)?;
    if h.version_code <= gate.running_code {
        return Err(Status::NotNewer);
    }
    if h.image_size > gate.slot_size || file_len.is_some_and(|l| l != h.file_len()) {
        return Err(Status::TooLarge);
    }
    Ok(h)
}

/// The checks that do not need a header (also run before a download starts).
pub fn check_gate(gate: &Gate) -> Result<(), Status> {
    if gate.img_pending {
        return Err(Status::PendingVerify);
    }
    if !gate.power_ok {
        return Err(Status::LowBattery);
    }
    Ok(())
}

// --- persisted record and state machine ------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Source {
    #[default]
    Wifi,
    Ble,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Last {
    #[default]
    None,
    Ok,
    Failed,
    RolledBack,
}

impl Last {
    pub const fn name(self) -> &'static str {
        match self {
            Last::None => "none",
            Last::Ok => "ok",
            Last::Failed => "failed",
            Last::RolledBack => "rolled_back",
        }
    }
}

/// Stored in the `nvs` map (key 2). Field order is the postcard format: only
/// append fields, and bump `RECORD_VERSION` if a field changes meaning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OtaRecord {
    pub version: u8,
    /// version_code of an activated image that has not been confirmed; 0 = none.
    pub pending_code: u32,
    pub pending_slot: u8,
    pub boot_attempts: u8,
    pub source: Source,
    pub last: Last,
    pub last_code: u32,
    pub err: Option<ErrKind>,
    /// Version not to install again without `force` (permanent failure).
    pub blocked_code: u32,
    /// Install attempts started, ever (`ota.n`).
    pub n: u32,
    /// The pending image already decided to roll itself back (set just
    /// before it marks itself invalid), so the fallback image knows why.
    pub rollback_err: Option<ErrKind>,
}

pub const RECORD_VERSION: u8 = 1;

/// otadata entry state (mirrors `esp_bootloader_esp_idf::ota::OtaImageState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImgState {
    New,
    PendingVerify,
    Valid,
    Invalid,
    Aborted,
    Undefined,
}

/// What the firmware read at boot.
#[derive(Debug, Clone, Copy)]
pub struct BootInput {
    /// Both otadata entries are empty.
    pub otadata_empty: bool,
    /// Slot the running image was loaded from.
    pub booted_slot: u8,
    /// Slot of the highest-sequence otadata entry (ignores its state).
    pub selected_slot: u8,
    /// State of that highest-sequence entry.
    pub state: ImgState,
}

/// What the firmware must do next. The record has already been updated and
/// must be persisted *before* acting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootAction {
    /// Write otadata selecting `booted_slot` as `VALID` (first boot after a
    /// USB flash), then run normally.
    InitOtadata,
    /// Mark the selected entry `VALID` (state undefined), then run normally.
    MarkValid,
    /// Run normally.
    Normal,
    /// The image is on trial: set `PENDING_VERIFY`, start the watchdog, try
    /// to confirm. `attempt` is 1-based.
    Trial { attempt: u8 },
    /// Mark the selected entry `INVALID` and reset.
    RollBack,
}

impl OtaRecord {
    pub fn new() -> Self {
        OtaRecord {
            version: RECORD_VERSION,
            ..Default::default()
        }
    }

    pub fn has_pending(&self) -> bool {
        self.pending_code != 0
    }

    fn finish(&mut self, last: Last, code: u32, err: Option<ErrKind>) {
        self.last = last;
        self.last_code = code;
        self.err = err;
        if let Some(e) = err
            && e.is_permanent()
        {
            self.blocked_code = code;
        }
        self.pending_code = 0;
        self.pending_slot = 0;
        self.boot_attempts = 0;
        self.rollback_err = None;
    }

    /// Decide what to do at boot (docs/OTA.md §5).
    pub fn on_boot(&mut self, b: &BootInput) -> BootAction {
        if b.otadata_empty {
            // USB flash: whatever was pending is gone.
            if self.has_pending() {
                let code = self.pending_code;
                self.finish(Last::Failed, code, Some(ErrKind::Interrupted));
            }
            return BootAction::InitOtadata;
        }
        if b.selected_slot != b.booted_slot {
            // The bootloader skipped the selected entry (marked invalid by a
            // rollback, or its image did not load) and fell back to us.
            if self.has_pending() {
                let code = self.pending_code;
                let err = self.rollback_err.unwrap_or(ErrKind::BootFailed);
                self.finish(Last::RolledBack, code, Some(err));
            }
            return BootAction::Normal;
        }
        match b.state {
            ImgState::New | ImgState::PendingVerify => {
                self.boot_attempts = self.boot_attempts.saturating_add(1);
                if self.boot_attempts > MAX_BOOT_ATTEMPTS {
                    self.rollback_err = Some(ErrKind::BootFailed);
                    BootAction::RollBack
                } else {
                    BootAction::Trial {
                        attempt: self.boot_attempts,
                    }
                }
            }
            ImgState::Valid | ImgState::Undefined => {
                if self.has_pending() {
                    if b.booted_slot == self.pending_slot {
                        // Confirmed, but the record write was lost.
                        let code = self.pending_code;
                        self.finish(Last::Ok, code, None);
                    } else {
                        // Power lost between writing the record and switching
                        // otadata: nothing was activated.
                        let code = self.pending_code;
                        self.finish(Last::Failed, code, Some(ErrKind::Interrupted));
                    }
                }
                if b.state == ImgState::Undefined {
                    BootAction::MarkValid
                } else {
                    BootAction::Normal
                }
            }
            // The bootloader never boots these; only reachable if it was
            // replaced. Treat as running normally.
            ImgState::Invalid | ImgState::Aborted => BootAction::Normal,
        }
    }

    /// An install attempt is starting (`ota.n += 1`).
    pub fn start_attempt(&mut self) {
        self.n = self.n.wrapping_add(1);
    }

    /// The attempt failed before anything was activated.
    pub fn attempt_failed(&mut self, code: u32, err: ErrKind) {
        self.finish(Last::Failed, code, Some(err));
    }

    /// A verified image was written to `slot`; it becomes pending and the
    /// firmware switches otadata and reboots.
    pub fn activated(&mut self, code: u32, slot: u8, source: Source) {
        self.pending_code = code;
        self.pending_slot = slot;
        self.boot_attempts = 0;
        self.source = source;
        self.rollback_err = None;
    }

    /// The running trial image passed its health check.
    pub fn confirmed(&mut self, running_code: u32) {
        if self.blocked_code == running_code {
            self.blocked_code = 0;
        }
        self.finish(Last::Ok, running_code, None);
    }

    /// The running trial image gives up (`NoConfirm`); the firmware marks it
    /// invalid and resets, the fallback image records the outcome.
    pub fn give_up(&mut self, err: ErrKind) {
        self.rollback_err = Some(err);
    }

    /// Should a server offer be installed now? `last_try` = (code, seconds
    /// since that attempt) of the most recent attempt in this boot.
    pub fn wants_offer(&self, running_code: u32, offer_code: u32, force: bool, last_try: Option<(u32, u64)>) -> bool {
        if offer_code <= running_code {
            return false;
        }
        if self.blocked_code == offer_code && !force {
            return false;
        }
        match last_try {
            Some((code, ago)) if code == offer_code => ago >= TRANSIENT_RETRY_S,
            _ => true,
        }
    }
}

/// Health check for confirming a trial image (docs/OTA.md §5).
#[derive(Debug, Clone, Copy, Default)]
pub struct Health {
    pub uptime_s: u64,
    pub level_samples: u32,
    pub server_reached: bool,
    pub ble_confirm: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Wait,
    Confirm,
    RollBack,
}

impl Health {
    /// Locally alive: may accept a BLE CONFIRM.
    pub fn alive(&self) -> bool {
        self.uptime_s >= MIN_ALIVE_S && self.level_samples > 0
    }

    pub fn verdict(&self) -> Verdict {
        if self.alive() && (self.server_reached || self.ble_confirm) {
            Verdict::Confirm
        } else if self.uptime_s >= CONFIRM_DEADLINE_S {
            Verdict::RollBack
        } else {
            Verdict::Wait
        }
    }
}

// --- JSON shapes ------------------------------------------------------------

/// `ota` block in reports and enrolment (docs/OTA.md §3).
#[derive(Debug, Clone, Serialize)]
pub struct OtaReport {
    pub slot: u8,
    pub img: &'static str,
    pub last: &'static str,
    pub last_code: Option<u32>,
    pub err: Option<String<16>>,
    pub n: u32,
}

impl OtaReport {
    pub fn new(rec: &OtaRecord, slot: u8, img_pending: bool) -> Self {
        OtaReport {
            slot,
            img: if img_pending { "pending" } else { "valid" },
            last: rec.last.name(),
            last_code: (rec.last_code != 0).then_some(rec.last_code),
            err: rec.err.map(ErrKind::name),
            n: rec.n,
        }
    }
}

/// Session state shown in the BLE info JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Session {
    #[default]
    Idle,
    Rx,
    Verify,
    Done,
    Error,
}

impl Session {
    pub const fn name(self) -> &'static str {
        match self {
            Session::Idle => "idle",
            Session::Rx => "rx",
            Session::Verify => "verify",
            Session::Done => "done",
            Session::Error => "error",
        }
    }
}

/// BLE info characteristic (docs/OTA.md §6), at most [`INFO_MAX`] bytes.
#[derive(Debug, Clone, Serialize)]
pub struct Info<'a> {
    pub id: &'a str,
    pub fw: &'a str,
    pub code: u32,
    pub img: &'static str,
    pub ota: &'static str,
    pub off: u32,
    pub len: u32,
    pub last: &'static str,
    pub lc: Option<u32>,
    pub err: Option<String<16>>,
}

impl Info<'_> {
    pub fn to_json(&self) -> String<INFO_MAX> {
        serde_json_core::to_string(self).unwrap_or_default()
    }
}

/// SHA-256 helper re-exported so the firmware and the host tool hash the same way.
pub type Hasher = Sha256;

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    // Throwaway key for tests only; never used for releases.
    const TEST_SEED: [u8; 32] = [7u8; 32];

    fn test_key() -> SigningKey {
        SigningKey::from_bytes(&TEST_SEED)
    }

    fn header(version: &str, image: &[u8]) -> Header {
        let mut v = String::new();
        v.push_str(version).unwrap();
        Header {
            flags: 0,
            version_code: version_code(version).unwrap(),
            version: v,
            image_size: image.len() as u32,
            image_sha256: Sha256::digest(image).into(),
            build_unix: 1_765_000_000,
            key_id: key_id(&test_key().verifying_key().to_bytes()),
        }
    }

    fn signed(h: &Header) -> [u8; HEADER_LEN] {
        let mut raw = h.encode_unsigned();
        let sig = test_key().sign(&raw[..SIGNED_LEN]);
        raw[SIGNED_LEN..].copy_from_slice(&sig.to_bytes());
        raw
    }

    fn trusted() -> [[u8; 32]; 1] {
        [test_key().verifying_key().to_bytes()]
    }

    fn gate(running: u32) -> Gate {
        Gate {
            running_code: running,
            slot_size: 0x40_0000,
            img_pending: false,
            power_ok: true,
        }
    }

    #[test]
    fn version_codes() {
        assert_eq!(version_code("0.2.0"), Some(2000));
        assert_eq!(version_code("1.20.3"), Some(1_020_003));
        assert_eq!(version_code("999.999.999"), Some(999_999_999));
        for bad in ["", "1", "1.2", "1.2.3.4", "1..2", "1.2.", "1000.0.0", "1.2.3-rc1", "a.b.c"] {
            assert_eq!(version_code(bad), None, "{bad}");
        }
    }

    #[test]
    fn header_roundtrip_and_signature() {
        let h = header("0.3.0", b"image bytes");
        let raw = signed(&h);
        assert_eq!(Header::parse(&raw).unwrap(), h);
        assert_eq!(verify_signature(&raw, &trusted()), Ok(()));
        let ok = accept(&raw, &trusted(), &gate(2000), Some(h.file_len())).unwrap();
        assert_eq!(ok.version_code, 3000);
        assert_eq!(&raw[0..8], b"WWOTA\0\0\x01");
    }

    #[test]
    fn tampering_breaks_signature() {
        let h = header("0.3.0", b"image bytes");
        let mut raw = signed(&h);
        raw[80] ^= 1; // image hash
        assert_eq!(accept(&raw, &trusted(), &gate(2000), None), Err(Status::BadSignature));
        let mut raw = signed(&h);
        raw[200] ^= 1; // signature
        assert_eq!(verify_signature(&raw, &trusted()), Err(Status::BadSignature));
        // Unknown key id.
        let other = SigningKey::from_bytes(&[9u8; 32]).verifying_key().to_bytes();
        assert_eq!(verify_signature(&signed(&h), &[other]), Err(Status::BadSignature));
    }

    #[test]
    fn structural_checks() {
        let h = header("0.3.0", b"x");
        let mut raw = signed(&h);
        raw[0] = b'X';
        assert_eq!(Header::parse(&raw), Err(Status::BadHeader));
        let mut raw = signed(&h);
        raw[16] = b'W';
        assert_eq!(Header::parse(&raw), Err(Status::WrongProduct));
        let mut raw = signed(&h);
        raw[32..40].copy_from_slice(b"esp32s3\0");
        assert_eq!(Header::parse(&raw), Err(Status::WrongProduct));
        let mut raw = signed(&h);
        raw[72] ^= 1; // version_code disagrees with the version string
        assert_eq!(Header::parse(&raw), Err(Status::BadHeader));
    }

    #[test]
    fn acceptance_gate() {
        let h = header("0.3.0", b"x");
        let raw = signed(&h);
        assert_eq!(accept(&raw, &trusted(), &gate(3000), None), Err(Status::NotNewer));
        assert_eq!(accept(&raw, &trusted(), &gate(4000), None), Err(Status::NotNewer));
        assert_eq!(accept(&raw, &trusted(), &gate(2000), Some(999)), Err(Status::TooLarge));
        let mut g = gate(2000);
        g.slot_size = 0;
        assert_eq!(accept(&raw, &trusted(), &g, None), Err(Status::TooLarge));
        let mut g = gate(2000);
        g.img_pending = true;
        assert_eq!(accept(&raw, &trusted(), &g, None), Err(Status::PendingVerify));
        let mut g = gate(2000);
        g.power_ok = false;
        assert_eq!(accept(&raw, &trusted(), &g, None), Err(Status::LowBattery));
    }

    fn boot(rec: &mut OtaRecord, booted: u8, selected: u8, state: ImgState) -> BootAction {
        rec.on_boot(&BootInput {
            otadata_empty: false,
            booted_slot: booted,
            selected_slot: selected,
            state,
        })
    }

    #[test]
    fn first_boot_after_usb_flash() {
        let mut rec = OtaRecord::new();
        let a = rec.on_boot(&BootInput {
            otadata_empty: true,
            booted_slot: 0,
            selected_slot: 0,
            state: ImgState::Undefined,
        });
        assert_eq!(a, BootAction::InitOtadata);
        assert_eq!(boot(&mut rec, 0, 0, ImgState::Undefined), BootAction::MarkValid);
        assert_eq!(boot(&mut rec, 0, 0, ImgState::Valid), BootAction::Normal);
    }

    #[test]
    fn successful_update() {
        let mut rec = OtaRecord::new();
        rec.start_attempt();
        rec.activated(3000, 1, Source::Wifi);
        assert_eq!(boot(&mut rec, 1, 1, ImgState::New), BootAction::Trial { attempt: 1 });
        rec.confirmed(3000);
        assert_eq!((rec.last, rec.last_code, rec.err, rec.pending_code), (Last::Ok, 3000, None, 0));
        assert_eq!(rec.n, 1);
        assert_eq!(boot(&mut rec, 1, 1, ImgState::Valid), BootAction::Normal);
    }

    #[test]
    fn crash_loop_rolls_back_after_three_boots() {
        let mut rec = OtaRecord::new();
        rec.activated(3000, 1, Source::Ble);
        for attempt in 1..=MAX_BOOT_ATTEMPTS {
            assert_eq!(boot(&mut rec, 1, 1, ImgState::PendingVerify), BootAction::Trial { attempt });
        }
        assert_eq!(boot(&mut rec, 1, 1, ImgState::PendingVerify), BootAction::RollBack);
        // Firmware marks the entry invalid; the bootloader falls back to slot 0.
        assert_eq!(boot(&mut rec, 0, 1, ImgState::Invalid), BootAction::Normal);
        assert_eq!(rec.last, Last::RolledBack);
        assert_eq!(rec.err, Some(ErrKind::BootFailed));
        assert_eq!(rec.blocked_code, 3000);
        assert!(!rec.has_pending());
        // Next boots stay normal.
        assert_eq!(boot(&mut rec, 0, 1, ImgState::Invalid), BootAction::Normal);
        assert_eq!(rec.last, Last::RolledBack);
    }

    #[test]
    fn no_confirm_rolls_back_with_reason() {
        let mut rec = OtaRecord::new();
        rec.activated(3000, 1, Source::Wifi);
        assert_eq!(boot(&mut rec, 1, 1, ImgState::New), BootAction::Trial { attempt: 1 });
        rec.give_up(ErrKind::NoConfirm);
        assert_eq!(boot(&mut rec, 0, 1, ImgState::Invalid), BootAction::Normal);
        assert_eq!((rec.last, rec.err), (Last::RolledBack, Some(ErrKind::NoConfirm)));
        assert_eq!(rec.blocked_code, 3000);
    }

    #[test]
    fn image_that_never_loads_counts_as_boot_failed() {
        let mut rec = OtaRecord::new();
        rec.activated(3000, 1, Source::Wifi);
        // Bootloader could not load slot 1 and booted slot 0 again.
        assert_eq!(boot(&mut rec, 0, 1, ImgState::New), BootAction::Normal);
        assert_eq!((rec.last, rec.err), (Last::RolledBack, Some(ErrKind::BootFailed)));
    }

    #[test]
    fn power_loss_between_record_and_otadata() {
        let mut rec = OtaRecord::new();
        rec.activated(3000, 1, Source::Wifi);
        assert_eq!(boot(&mut rec, 0, 0, ImgState::Valid), BootAction::Normal);
        assert_eq!((rec.last, rec.err), (Last::Failed, Some(ErrKind::Interrupted)));
        assert_eq!(rec.blocked_code, 0, "transient, not blocked");
    }

    #[test]
    fn lost_confirm_write_is_recovered() {
        let mut rec = OtaRecord::new();
        rec.activated(3000, 1, Source::Wifi);
        assert_eq!(boot(&mut rec, 1, 1, ImgState::Valid), BootAction::Normal);
        assert_eq!(rec.last, Last::Ok);
    }

    #[test]
    fn blocked_and_force_and_transient_retry() {
        let mut rec = OtaRecord::new();
        rec.attempt_failed(3000, ErrKind::Status(Status::HashMismatch));
        assert_eq!(rec.blocked_code, 3000);
        assert!(!rec.wants_offer(2000, 3000, false, None));
        assert!(rec.wants_offer(2000, 3000, true, None));
        assert!(rec.wants_offer(2000, 4000, false, None), "a newer version is not blocked");
        assert!(!rec.wants_offer(3000, 3000, true, None), "never reinstall");

        let mut rec = OtaRecord::new();
        rec.attempt_failed(3000, ErrKind::Http(503));
        assert_eq!(rec.blocked_code, 0);
        assert!(!rec.wants_offer(2000, 3000, false, Some((3000, 60))));
        assert!(!rec.wants_offer(2000, 3000, true, Some((3000, 60))));
        assert!(rec.wants_offer(2000, 3000, false, Some((3000, TRANSIENT_RETRY_S))));
        assert!(rec.wants_offer(2000, 3000, false, Some((2500, 60))));
    }

    #[test]
    fn confirming_a_blocked_version_unblocks_it() {
        let mut rec = OtaRecord::new();
        rec.blocked_code = 3000;
        rec.activated(3000, 1, Source::Ble);
        rec.confirmed(3000);
        assert_eq!(rec.blocked_code, 0);
    }

    #[test]
    fn health_verdicts() {
        let mut h = Health {
            uptime_s: 30,
            level_samples: 1,
            server_reached: true,
            ble_confirm: false,
        };
        assert_eq!(h.verdict(), Verdict::Wait, "too early");
        h.uptime_s = 61;
        assert_eq!(h.verdict(), Verdict::Confirm);
        h.server_reached = false;
        assert_eq!(h.verdict(), Verdict::Wait);
        h.ble_confirm = true;
        assert_eq!(h.verdict(), Verdict::Confirm);
        h.ble_confirm = false;
        h.uptime_s = CONFIRM_DEADLINE_S;
        assert_eq!(h.verdict(), Verdict::RollBack);
        h.level_samples = 0;
        h.server_reached = true;
        assert_eq!(h.verdict(), Verdict::RollBack, "level task never ran");
        assert!(!h.alive());
    }

    #[test]
    fn empty_record_after_usb_flash_reports_nothing_false() {
        // 0.1.x never wrote nvs key 2, so the first 0.2.x boot starts from
        // OtaRecord::new() (also used when the stored record does not decode).
        let states = [
            ImgState::New,
            ImgState::PendingVerify,
            ImgState::Valid,
            ImgState::Invalid,
            ImgState::Aborted,
            ImgState::Undefined,
        ];
        for empty in [true, false] {
            for booted in 0..2u8 {
                for selected in 0..2u8 {
                    for state in states {
                        let mut rec = OtaRecord::new();
                        rec.on_boot(&BootInput {
                            otadata_empty: empty,
                            booted_slot: booted,
                            selected_slot: selected,
                            state,
                        });
                        assert_eq!(rec.last, Last::None, "{empty} {booted} {selected} {state:?}");
                        assert_eq!((rec.blocked_code, rec.err, rec.n), (0, None, 0));
                    }
                }
            }
        }
        // Bytes that are not a record do not decode (storage then uses new()).
        assert!(postcard::from_bytes::<OtaRecord>(&[]).is_err());
        assert!(postcard::from_bytes::<OtaRecord>(&[1, 0xff, 0xff]).is_err());
    }

    #[test]
    fn record_postcard_roundtrip() {
        let mut rec = OtaRecord::new();
        rec.activated(3000, 1, Source::Ble);
        rec.err = Some(ErrKind::Http(404));
        rec.n = 7;
        let mut buf = [0u8; 64];
        let used = postcard::to_slice(&rec, &mut buf).unwrap();
        assert!(used.len() < 48, "{} bytes", used.len());
        let back: OtaRecord = postcard::from_bytes(used).unwrap();
        assert_eq!(back, rec);
    }

    #[test]
    fn err_names() {
        assert_eq!(ErrKind::Http(404).name().as_str(), "http_404");
        assert_eq!(ErrKind::Status(Status::PendingVerify).name().as_str(), "pending_verify");
        assert_eq!(ErrKind::NoConfirm.name().as_str(), "no_confirm");
    }

    #[test]
    fn info_json_fits_worst_case() {
        let info = Info {
            id: "f0f5bd0bece4",
            fw: "999.999.999",
            code: 999_999_999,
            img: "pending",
            ota: "verify",
            off: 4_194_560,
            len: 4_194_560,
            last: "rolled_back",
            lc: Some(999_999_999),
            err: Some(ErrKind::Status(Status::PendingVerify).name()),
        };
        let s = info.to_json();
        assert!(!s.is_empty() && s.len() <= INFO_MAX, "{} bytes: {s}", s.len());
    }

    #[test]
    fn report_block_shape() {
        let mut rec = OtaRecord::new();
        rec.confirmed(2000);
        rec.n = 3;
        let s: String<160> = serde_json_core::to_string(&OtaReport::new(&rec, 1, false)).unwrap();
        assert_eq!(
            s.as_str(),
            r#"{"slot":1,"img":"valid","last":"ok","last_code":2000,"err":null,"n":3}"#
        );
    }
}
