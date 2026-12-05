//! Over-the-air updates (docs/OTA.md): A/B slots in `ota_0`/`ota_1`, the boot
//! check that drives rollback, the slot writer shared by the Wi-Fi download
//! and the BLE transfer, and the supervisor that confirms or rolls back an
//! image on trial.
//!
//! Decisions (header checks, record state machine, health verdict) live in
//! `tank_core::ota` with host tests; this module only does the flash and
//! otadata I/O around them.
//!
//! The bootloader espflash ships is built without
//! `CONFIG_BOOTLOADER_APP_ROLLBACK_ENABLE`: it boots `NEW`/`PENDING_VERIFY`
//! entries like valid ones and skips `INVALID`/`ABORTED` entries
//! (ESP-IDF v6.1 `bootloader_common_ota_select_invalid`). So this module sets
//! the states itself and counts trial boots in the OTA record.

use alloc::boxed::Box;
use alloc::vec;
use core::sync::atomic::{AtomicBool, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex as Raw;
use embassy_sync::mutex::Mutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
use esp_bootloader_esp_idf::partitions;
use esp_storage::FlashStorageError;
use heapless::String;
use log::{error, info, warn};
use sha2::Digest;
use tank_core::partition::{self as part, OtaData, OtaEntry, OtaLayout, State as PartState, TableError};
use tank_core::ota::{
    self as core_ota, BootAction, BootInput, ErrKind, Gate, HEADER_LEN, Hasher, Header, ImgState, Info, OtaRecord,
    OtaReport, Session, Source, Status, Verdict,
};

use crate::app::flash::with_flash;
use crate::app::state::{DEVICE_ID, LEVEL, uptime_s};

/// Release public keys trusted by this firmware (`keys/*.pub.hex`). To
/// rotate: ship a firmware trusting old + new, then sign with the new key.
pub const TRUSTED_KEYS: [[u8; 32]; 1] = [hex32(include_str!("../../keys/ota-release-ed25519.pub.hex"))];

/// version_code of the running firmware (from Cargo.toml's `version`).
pub const FW_CODE: u32 = match core_ota::version_code(env!("CARGO_PKG_VERSION")) {
    Some(c) => c,
    None => panic!("Cargo.toml version must be x.y.z with parts < 1000"),
};

pub const FW_VERSION: &str = env!("CARGO_PKG_VERSION");

const SECTOR: usize = 4096;
/// BLE flow control: bytes the phone may send past the last ACK, and how
/// often the device ACKs. 2 KB ≈ 9-12 packets, below trouble-host's 16-packet pool.
pub const BLE_WINDOW_BYTES: u16 = 2048;
pub const BLE_ACK_EVERY: u32 = 1024;
/// A BLE session survives a disconnect this long, for resume.
const BLE_SESSION_KEEP: Duration = Duration::from_secs(600);
/// Trial watchdog (RWDT): reset if the supervisor stops running.
const WATCHDOG_S: u64 = 30;

const fn hex32(s: &str) -> [u8; 32] {
    const fn nib(c: u8) -> u8 {
        match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            b'A'..=b'F' => c - b'A' + 10,
            _ => panic!("bad hex in public key file"),
        }
    }
    let b = s.as_bytes();
    assert!(b.len() >= 64, "public key file must hold 64 hex chars");
    let mut out = [0u8; 32];
    let mut i = 0;
    while i < 32 {
        out[i] = nib(b[2 * i]) << 4 | nib(b[2 * i + 1]);
        i += 1;
    }
    out
}

/// Power hook: refuse OTA on low battery once voltage telemetry exists.
/// Always true until then (see docs/OTA.md §2 and the solar/battery plan).
pub fn power_ok() -> bool {
    true
}

// --- shared state -----------------------------------------------------------

struct OtaState {
    rec: OtaRecord,
    /// Running slot, 0 or 1.
    slot: u8,
    /// Partitions are OTA-capable (otadata + two app slots found).
    capable: bool,
    layout: Option<OtaLayout>,
    session: Session,
    off: u32,
    len: u32,
    /// Error of the current/last session, for the BLE info JSON.
    session_err: Option<ErrKind>,
    /// Most recent Wi-Fi attempt in this boot: (version_code, when).
    last_try: Option<(u32, Instant)>,
}

static STATE: Mutex<Raw, OtaState> = Mutex::new(OtaState {
    rec: OtaRecord {
        version: core_ota::RECORD_VERSION,
        pending_code: 0,
        pending_slot: 0,
        boot_attempts: 0,
        source: Source::Wifi,
        last: core_ota::Last::None,
        last_code: 0,
        err: None,
        blocked_code: 0,
        n: 0,
        rollback_err: None,
    },
    slot: 0,
    capable: false,
    layout: None,
    session: Session::Idle,
    off: 0,
    len: 0,
    session_err: None,
    last_try: None,
});

/// Running image is on trial (not yet confirmed).
static TRIAL: AtomicBool = AtomicBool::new(false);
/// Any HTTP response from the farm server during this boot.
static SERVER_REACHED: AtomicBool = AtomicBool::new(false);
/// A phone sent CONFIRM during this trial (latched).
static BLE_CONFIRM: AtomicBool = AtomicBool::new(false);
/// One OTA session at a time (Wi-Fi download or BLE transfer).
static BUSY: AtomicBool = AtomicBool::new(false);

/// Something in the BLE info JSON changed.
pub static INFO_CHANGED: Signal<Raw, ()> = Signal::new();

pub fn on_trial() -> bool {
    TRIAL.load(Ordering::Relaxed)
}

/// Called by the reporter on every HTTP response from the server.
pub fn server_reached() {
    if !SERVER_REACHED.swap(true, Ordering::Relaxed) && on_trial() {
        info!("ota: server reached on trial image");
    }
}

pub async fn report_block() -> OtaReport {
    let st = STATE.lock().await;
    OtaReport::new(&st.rec, st.slot, on_trial())
}

pub async fn info_json() -> String<{ core_ota::INFO_MAX }> {
    let id = DEVICE_ID.lock().await.clone();
    let st = STATE.lock().await;
    let (last, lc, err) = match st.session_err {
        // A failed session's error is the freshest news for the phone.
        Some(e) => ("failed", st.rec.last_code, Some(e)),
        None => (st.rec.last.name(), st.rec.last_code, st.rec.err),
    };
    Info {
        id: &id,
        fw: FW_VERSION,
        code: FW_CODE,
        img: if on_trial() { "pending" } else { "valid" },
        ota: st.session.name(),
        off: st.off,
        len: st.len,
        last,
        lc: (lc != 0).then_some(lc),
        err: err.map(ErrKind::name),
    }
    .to_json()
}

async fn set_session(session: Session, off: u32, len: u32, err: Option<ErrKind>) {
    {
        let mut st = STATE.lock().await;
        st.session = session;
        st.off = off;
        st.len = len;
        st.session_err = err;
    }
    INFO_CHANGED.signal(());
}

async fn update_record(f: impl FnOnce(&mut OtaRecord)) {
    let rec = {
        let mut st = STATE.lock().await;
        f(&mut st.rec);
        st.rec
    };
    crate::app::storage::save_ota_record(&rec).await;
}

// --- flash helpers ----------------------------------------------------------
//
// The partition table and otadata are read with aligned `read_nor` through
// the one shared `FlashStorage` and parsed by `tank_core::partition` (host
// tested against the table installed on the board). 0.2.0 used
// esp-bootloader-esp-idf's reader on a second, stolen `FlashStorage`, which
// failed on the board; that reader still runs once at boot as a diagnostic.

/// Word-aligned buffer: `read_nor` reads straight into it.
#[repr(C, align(4))]
struct Aligned<const N: usize>([u8; N]);

#[derive(Debug)]
#[allow(dead_code)] // fields are only read through Debug, in the boot log
enum LayoutError {
    Read(FlashStorageError),
    Table(TableError),
}

fn read_layout() -> Result<OtaLayout, LayoutError> {
    let mut buf = Box::new(Aligned([0u8; part::TABLE_MAX_LEN]));
    with_flash(|f| f.read_nor(part::TABLE_OFFSET, &mut buf.0)).map_err(LayoutError::Read)?;
    OtaLayout::parse(&buf.0).map_err(LayoutError::Table)
}

/// What esp-bootloader-esp-idf's partition reader says, for the boot log.
fn crate_reader_diagnostic() {
    let mut buf = vec![0u8; partitions::PARTITION_TABLE_MAX_LEN];
    let r = with_flash(|f| partitions::read_partition_table(f, &mut buf).map(|pt| pt.len()));
    match r {
        Ok(n) => info!("ota: diag: crate partition reader ok ({n} entries)"),
        Err(e) => warn!("ota: diag: crate partition reader failed: {e:?}"),
    }
}

/// Flash address mapped at the start of the running image (MMU entry 0),
/// as esp-bootloader-esp-idf's `booted_partition` reads it on the C6.
fn booted_paddr() -> u32 {
    critical_section::with(|_| unsafe {
        ((0x6000_2000 + 0x380) as *mut u32).write_volatile(0); // SPI_MEM_MMU_ITEM_INDEX
        (((0x6000_2000 + 0x37c) as *const u32).read_volatile() & 0xff) << 16 // SPI_MEM_MMU_ITEM_CONTENT
    })
}

fn otadata_sector(lay: &OtaLayout, i: usize) -> u32 {
    lay.otadata.offset + i as u32 * part::OTADATA_SECTOR
}

fn read_otadata(lay: &OtaLayout) -> Result<OtaData, FlashStorageError> {
    let mut d = [None, None];
    for (i, e) in d.iter_mut().enumerate() {
        let mut b = Aligned([0u8; part::ENTRY_LEN]);
        with_flash(|f| f.read_nor(otadata_sector(lay, i), &mut b.0))?;
        *e = OtaEntry::decode(&b.0);
    }
    Ok(OtaData(d))
}

/// Erase one otadata sector and write `e` at its start (as ESP-IDF does).
fn write_otadata(lay: &OtaLayout, sector: usize, e: OtaEntry) -> Result<(), FlashStorageError> {
    let at = otadata_sector(lay, sector);
    let b = Aligned(e.encode());
    with_flash(|f| {
        f.erase(at, at + part::OTADATA_SECTOR)?;
        f.write_nor(at, &b.0)
    })?;
    info!("ota: otadata[{sector}] = seq {} {:?} (slot {})", e.seq, e.state, e.slot());
    Ok(())
}

fn img_state(s: PartState) -> ImgState {
    match s {
        PartState::New => ImgState::New,
        PartState::PendingVerify => ImgState::PendingVerify,
        PartState::Valid => ImgState::Valid,
        PartState::Invalid => ImgState::Invalid,
        PartState::Aborted => ImgState::Aborted,
        PartState::Undefined | PartState::Other(_) => ImgState::Undefined,
    }
}

async fn cached_layout() -> Option<OtaLayout> {
    STATE.lock().await.layout
}

/// Rewrite the selected otadata entry (the running image) with `state`.
fn set_state_in(lay: &OtaLayout, state: PartState) {
    let r = read_otadata(lay).map(|d| d.with_state(state));
    match r {
        Ok(Some((sector, e))) => {
            if let Err(err) = write_otadata(lay, sector, e) {
                error!("ota: writing otadata state {state:?} failed: {err:?}");
            }
        }
        Ok(None) => error!("ota: otadata empty; cannot set {state:?}"),
        Err(err) => error!("ota: reading otadata failed: {err:?}"),
    }
}

async fn set_state(state: PartState) {
    if let Some(lay) = cached_layout().await {
        set_state_in(&lay, state);
    }
}

/// Mark the running trial image invalid and reset; the bootloader then boots
/// the previous slot.
pub fn roll_back_now() -> ! {
    warn!("ota: rolling back to the previous image");
    // Called from the boot path (state not shared yet) and from tasks; never
    // wait on the async lock here.
    let lay = STATE.try_lock().ok().and_then(|st| st.layout).or_else(|| read_layout().ok());
    if let Some(lay) = lay {
        set_state_in(&lay, PartState::Invalid);
    }
    esp_hal::system::software_reset()
}

// --- boot -------------------------------------------------------------------

pub struct BootResult {
    pub rec: OtaRecord,
    /// The record changed and must be persisted before going on.
    pub save: bool,
    /// After saving, call [`roll_back_now`].
    pub roll_back: bool,
}

/// Run once, right after the heap and before any radio, sensor or task. The
/// caller persists the record (boot-attempt count, rollback reason) before
/// anything that could crash, then calls [`publish_record`].
pub fn boot_check(mut rec: OtaRecord) -> BootResult {
    let before = rec;
    let disabled = |rec| BootResult { rec, save: false, roll_back: false };
    crate_reader_diagnostic();
    let lay = match read_layout() {
        Ok(l) => l,
        Err(e) => {
            let cap = with_flash(|f| f.capacity());
            error!(
                "ota: partition table at {:#x} unusable: {e:?} (flash capacity {cap:#x}); OTA disabled",
                part::TABLE_OFFSET
            );
            return disabled(rec);
        }
    };
    let paddr = booted_paddr();
    let Some(booted) = lay.slot_at(paddr) else {
        warn!("ota: running image at {paddr:#x} is not in ota_0/ota_1 ({lay:?}); OTA disabled");
        return disabled(rec);
    };
    let data = match read_otadata(&lay) {
        Ok(d) => d,
        Err(e) => {
            error!("ota: otadata at {:#x} unreadable: {e:?}; OTA disabled", lay.otadata.offset);
            return disabled(rec);
        }
    };
    let active = data.active().and_then(|i| data.0[i]);
    if let Some(a) = active
        && a.slot() != booted
    {
        warn!("ota: otadata selects slot {} but slot {booted} is running", a.slot());
    }
    let input = BootInput {
        otadata_empty: data.is_empty(),
        booted_slot: booted,
        selected_slot: active.map_or(0, |a| a.slot()),
        state: active.map_or(ImgState::Undefined, |a| img_state(a.state)),
    };
    let action = rec.on_boot(&input);
    info!(
        "ota: fw {FW_VERSION} ({FW_CODE}) in slot {booted}, otadata {:?} -> {action:?}",
        data.0
    );
    {
        // Not yet shared; no other task runs.
        let mut st = STATE.try_lock().expect("ota state free at boot");
        st.slot = booted;
        st.capable = true;
        st.layout = Some(lay);
    }
    let changed = rec != before;
    match action {
        BootAction::InitOtadata => {
            let (sector, e) = data.select(booted, PartState::Valid);
            if let Err(err) = write_otadata(&lay, sector, e) {
                error!("ota: initialising otadata failed: {err:?}");
            }
        }
        BootAction::MarkValid => set_state_in(&lay, PartState::Valid),
        BootAction::Normal => {}
        BootAction::Trial { attempt } => {
            warn!("ota: new image on trial, boot {attempt}/{}", core_ota::MAX_BOOT_ATTEMPTS);
            set_state_in(&lay, PartState::PendingVerify);
            TRIAL.store(true, Ordering::Relaxed);
        }
        BootAction::RollBack => {
            error!("ota: new image failed {} boots", core_ota::MAX_BOOT_ATTEMPTS);
            return BootResult { rec, save: true, roll_back: true };
        }
    }
    BootResult { rec, save: changed, roll_back: false }
}

/// Make the (persisted) boot record visible to the reporter and BLE.
pub fn publish_record(rec: OtaRecord) {
    if let Ok(mut st) = STATE.try_lock() {
        st.rec = rec;
    }
}

// --- supervisor -------------------------------------------------------------

/// On a trial boot, arm the RTC watchdog (system reset after
/// `WATCHDOG_S`) right after the boot check, before radios, BLE and the
/// sensor start, so a hang anywhere in init resets the board and costs the
/// image a boot attempt. [`supervisor_task`] feeds it from then on.
pub fn arm_trial_watchdog(rwdt: &mut esp_hal::rtc_cntl::Rwdt) {
    if !on_trial() {
        return;
    }
    use esp_hal::rtc_cntl::{RwdtStage, RwdtStageAction};
    rwdt.set_stage_action(RwdtStage::Stage0, RwdtStageAction::ResetSystem);
    rwdt.set_timeout(RwdtStage::Stage0, esp_hal::time::Duration::from_secs(WATCHDOG_S));
    rwdt.enable();
    info!("ota: trial watchdog armed ({WATCHDOG_S} s)");
}

/// Confirms the trial image once healthy, or rolls it back. Feeds the RWDT
/// armed by [`arm_trial_watchdog`] every 5 s, unconditionally, from this
/// task only: if the executor wedges (a task that never yields) this task
/// stops running and the board resets, which counts as a failed boot
/// attempt. It is deliberately not tied to the level task's sample counter
/// (the sample interval is configurable); a level task that never produces
/// a sample fails the health check and is rolled back at the 10-minute
/// deadline instead.
#[embassy_executor::task]
pub async fn supervisor_task(mut rwdt: esp_hal::rtc_cntl::Rwdt) {
    if !on_trial() {
        return;
    }
    loop {
        Timer::after(Duration::from_secs(5)).await;
        rwdt.feed();
        let health = core_ota::Health {
            uptime_s: uptime_s(),
            level_samples: LEVEL.try_get().map_or(0, |s| s.sample_no),
            server_reached: SERVER_REACHED.load(Ordering::Relaxed),
            ble_confirm: BLE_CONFIRM.load(Ordering::Relaxed),
        };
        match health.verdict() {
            Verdict::Wait => {}
            Verdict::Confirm => {
                info!(
                    "ota: image confirmed (server {}, phone {})",
                    health.server_reached, health.ble_confirm
                );
                set_state(PartState::Valid).await;
                TRIAL.store(false, Ordering::Relaxed);
                update_record(|r| r.confirmed(FW_CODE)).await;
                INFO_CHANGED.signal(());
                rwdt.disable();
                return;
            }
            Verdict::RollBack => {
                warn!("ota: not confirmed within {} s", core_ota::CONFIRM_DEADLINE_S);
                update_record(|r| r.give_up(ErrKind::NoConfirm)).await;
                roll_back_now();
            }
        }
    }
}

/// Health status for a BLE CONFIRM (latched; applied by the supervisor once
/// the local alive check passes).
pub async fn ble_confirm() -> Status {
    if !on_trial() {
        return Status::NotPending;
    }
    BLE_CONFIRM.store(true, Ordering::Relaxed);
    info!("ota: phone confirmed the trial image");
    Status::Ok
}

// --- slot writer --------------------------------------------------------------

/// Releases the OTA lock when dropped.
struct BusyGuard;

impl BusyGuard {
    fn take() -> Option<Self> {
        (!BUSY.swap(true, Ordering::AcqRel)).then_some(BusyGuard)
    }
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::Release);
    }
}

/// Streams one `.wwota` file into the inactive slot. Shared by both paths.
pub struct Writer {
    _busy: BusyGuard,
    lay: OtaLayout,
    slot: u8,
    base: u32,
    size: u32,
    source: Source,
    file_len: u32,
    off: u32,
    header_raw: [u8; HEADER_LEN],
    header: Option<Header>,
    file_hash: Hasher,
    img_hash: Hasher,
    sector: Box<[u8]>,
    fill: usize,
    /// Image bytes already in flash.
    flushed: u32,
}

impl Writer {
    /// Start a session. `file_len` is the announced total (Content-Length or
    /// BLE BEGIN). Counts the attempt (`ota.n`).
    pub async fn begin(file_len: u32, source: Source) -> Result<Self, Status> {
        let busy = BusyGuard::take().ok_or(Status::Busy)?;
        let (slot, lay) = {
            let st = STATE.lock().await;
            (st.slot, st.layout)
        };
        let lay = lay.ok_or(Status::FlashError)?;
        core_ota::check_gate(&gate(0))?;
        let next = 1 - slot;
        let part::Region { offset: base, size } = lay.slots[next as usize];
        if file_len <= HEADER_LEN as u32 || file_len - HEADER_LEN as u32 > size {
            return Err(Status::TooLarge);
        }
        update_record(|r| r.start_attempt()).await;
        set_session(Session::Rx, 0, file_len, None).await;
        info!("ota: {source:?} session for {file_len} bytes into slot {next} at {base:#x}");
        Ok(Writer {
            _busy: busy,
            lay,
            slot: next,
            base,
            size,
            source,
            file_len,
            off: 0,
            header_raw: [0; HEADER_LEN],
            header: None,
            file_hash: Hasher::new(),
            img_hash: Hasher::new(),
            sector: vec![0xFFu8; SECTOR].into_boxed_slice(),
            fill: 0,
            flushed: 0,
        })
    }

    pub fn offset(&self) -> u32 {
        self.off
    }

    pub fn file_len(&self) -> u32 {
        self.file_len
    }

    /// version_code from the header, once it has been accepted.
    pub fn version_code(&self) -> Option<u32> {
        self.header.as_ref().map(|h| h.version_code)
    }

    /// Append the next bytes of the file.
    pub fn push(&mut self, mut data: &[u8]) -> Result<(), Status> {
        if self.off as usize + data.len() > self.file_len as usize {
            return Err(Status::TooLarge);
        }
        self.file_hash.update(data);
        if (self.off as usize) < HEADER_LEN {
            let take = (HEADER_LEN - self.off as usize).min(data.len());
            self.header_raw[self.off as usize..self.off as usize + take].copy_from_slice(&data[..take]);
            self.off += take as u32;
            data = &data[take..];
            if self.off as usize == HEADER_LEN {
                let h = core_ota::accept(&self.header_raw, &TRUSTED_KEYS, &gate(self.size), Some(self.file_len))?;
                info!("ota: header ok: {} ({}) {} bytes", h.version, h.version_code, h.image_size);
                self.header = Some(h);
            }
        }
        while !data.is_empty() {
            let take = (SECTOR - self.fill).min(data.len());
            self.sector[self.fill..self.fill + take].copy_from_slice(&data[..take]);
            self.img_hash.update(&data[..take]);
            self.fill += take;
            self.off += take as u32;
            data = &data[take..];
            if self.fill == SECTOR {
                self.flush()?;
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Status> {
        if self.fill == 0 {
            return Ok(());
        }
        let at = self.base + self.flushed;
        self.sector[self.fill..].fill(0xFF);
        let sector = &self.sector;
        with_flash(|f| f.erase(at, at + SECTOR as u32).and_then(|_| f.write_nor(at, sector)))
            .map_err(|e| {
                error!("ota: flash write at {at:#x} failed: {e:?}");
                Status::FlashError
            })?;
        self.flushed += self.fill as u32;
        self.fill = 0;
        Ok(())
    }

    /// Verify everything and switch otadata to the new slot. The caller then
    /// reboots. `file_sha256` is the transport hash if one was announced.
    pub async fn finish(mut self, file_sha256: Option<[u8; 32]>) -> Result<(), Status> {
        if self.off != self.file_len {
            return Err(Status::BadOffset);
        }
        let header = self.header.clone().ok_or(Status::BadHeader)?;
        set_session(Session::Verify, self.off, self.file_len, None).await;
        self.flush()?;
        let img: [u8; 32] = core::mem::replace(&mut self.img_hash, Hasher::new()).finalize().into();
        let file: [u8; 32] = core::mem::replace(&mut self.file_hash, Hasher::new()).finalize().into();
        if img != header.image_sha256 || file_sha256.is_some_and(|f| f != file) {
            return Err(Status::HashMismatch);
        }
        // Read the slot back: catches flash write errors.
        let mut h = Hasher::new();
        let mut buf = Aligned([0u8; 1024]);
        let mut done = 0u32;
        while done < header.image_size {
            let n = (header.image_size - done).min(buf.0.len() as u32) as usize;
            // read_nor wants a multiple of 4; the slot has room past the image.
            let rd = (n + 3) & !3;
            let at = self.base + done;
            with_flash(|f| f.read_nor(at, &mut buf.0[..rd])).map_err(|e| {
                error!("ota: read-back at {at:#x} failed: {e:?}");
                Status::FlashError
            })?;
            h.update(&buf.0[..n]);
            done += n as u32;
        }
        let back: [u8; 32] = h.finalize().into();
        if back != header.image_sha256 {
            error!("ota: flash read-back differs from the image");
            return Err(Status::HashMismatch);
        }
        // Record first: if power fails before otadata switches, the next boot
        // sees a stale pending record and reports `interrupted`.
        let (code, slot, source) = (header.version_code, self.slot, self.source);
        update_record(|r| r.activated(code, slot, source)).await;
        read_otadata(&self.lay)
            .and_then(|d| {
                let (sector, e) = d.select(slot, PartState::New);
                write_otadata(&self.lay, sector, e)
            })
            .map_err(|e| {
            error!("ota: switching otadata failed: {e:?}");
            Status::FlashError
        })?;
        info!("ota: {} activated in slot {slot}; rebooting", header.version);
        set_session(Session::Done, self.off, self.file_len, None).await;
        Ok(())
    }

    /// Record a failed session (nothing was activated).
    pub async fn fail(code: Option<u32>, err: ErrKind, off: u32, len: u32) {
        warn!("ota: session failed: {}", err.name());
        if let Some(c) = code {
            update_record(|r| r.attempt_failed(c, err)).await;
        }
        set_session(Session::Error, off, len, Some(err)).await;
    }
}

fn gate(slot_size: u32) -> Gate {
    Gate {
        running_code: FW_CODE,
        slot_size,
        img_pending: on_trial(),
        power_ok: power_ok(),
    }
}

/// Reboot shortly after a successful activation.
pub async fn reboot_into_new_image() -> ! {
    Timer::after(Duration::from_millis(1000)).await;
    esp_hal::system::software_reset()
}

// --- Wi-Fi offer bookkeeping ------------------------------------------------

/// Should the reporter install this offer now?
pub async fn wants_offer(code: u32, force: bool) -> bool {
    ble_expire().await;
    if on_trial() || BUSY.load(Ordering::Relaxed) {
        return false;
    }
    let st = STATE.lock().await;
    if !st.capable {
        return false;
    }
    let last_try = st.last_try.map(|(c, at)| (c, at.elapsed().as_secs()));
    st.rec.wants_offer(FW_CODE, code, force, last_try)
}

pub async fn note_wifi_try(code: u32) {
    STATE.lock().await.last_try = Some((code, Instant::now()));
}

// --- BLE session ------------------------------------------------------------

struct BleSession {
    writer: Writer,
    file_sha: [u8; 32],
    /// Set while no phone is connected; dropped after `BLE_SESSION_KEEP`.
    paused_at: Option<Instant>,
    last_ack: u32,
}

static BLE: Mutex<Raw, Option<BleSession>> = Mutex::new(None);

/// BLE control responses (docs/OTA.md §6).
pub mod rsp {
    pub const BEGIN: u8 = 0x81;
    pub const ACK: u8 = 0x82;
    pub const ERROR: u8 = 0x83;
    pub const FINISH: u8 = 0x84;
    pub const ABORT: u8 = 0x85;
    pub const CONFIRM: u8 = 0x86;
}

pub type Reply = heapless::Vec<u8, 8>;

fn reply(parts: &[&[u8]]) -> Reply {
    let mut v = Reply::new();
    for p in parts {
        let _ = v.extend_from_slice(p);
    }
    v
}

pub fn error_reply(st: Status, expected: u32) -> Reply {
    reply(&[&[rsp::ERROR, st.code()], &expected.to_le_bytes()])
}

/// What the GATT layer should do after a command.
pub enum After {
    Nothing,
    Reboot,
}

/// BEGIN: `01 u32 file_len 32B file_sha256`.
pub async fn ble_begin(cmd: &[u8]) -> Reply {
    let status_reply = |st: Status, off: u32| reply(&[&[rsp::BEGIN, st.code()], &off.to_le_bytes(), &BLE_WINDOW_BYTES.to_le_bytes()]);
    if cmd.len() < 37 {
        return status_reply(Status::BadHeader, 0);
    }
    let file_len = u32::from_le_bytes([cmd[1], cmd[2], cmd[3], cmd[4]]);
    let mut sha = [0u8; 32];
    sha.copy_from_slice(&cmd[5..37]);
    let mut slot = BLE.lock().await;
    if let Some(s) = slot.as_mut() {
        if s.file_sha == sha && s.writer.file_len() == file_len {
            s.paused_at = None;
            let off = s.writer.offset();
            s.last_ack = off;
            info!("ota: BLE resume at {off}");
            set_session(Session::Rx, off, file_len, None).await;
            return status_reply(Status::Ok, off);
        }
        info!("ota: BLE BEGIN for a different file, dropping the old session");
        *slot = None;
    }
    match Writer::begin(file_len, Source::Ble).await {
        Ok(writer) => {
            *slot = Some(BleSession {
                writer,
                file_sha: sha,
                paused_at: None,
                last_ack: 0,
            });
            status_reply(Status::Ok, 0)
        }
        Err(st) => {
            warn!("ota: BLE BEGIN refused: {}", st.name());
            set_session(Session::Error, 0, file_len, Some(st.into())).await;
            status_reply(st, 0)
        }
    }
}

/// Data write `u32 offset + payload`. Returns a control notification to send, if any.
pub async fn ble_data(data: &[u8]) -> Option<Reply> {
    if data.len() < 5 {
        return None;
    }
    let off = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let mut slot = BLE.lock().await;
    let Some(s) = slot.as_mut() else {
        return Some(error_reply(Status::NoSession, 0));
    };
    let expected = s.writer.offset();
    if off != expected {
        // Duplicates of data we already have are ignored; a gap means a
        // packet was dropped: ask for a resend from `expected`.
        return (off > expected).then(|| error_reply(Status::BadOffset, expected));
    }
    if let Err(st) = s.writer.push(&data[4..]) {
        let (code, len) = (s.writer.version_code(), s.writer.file_len());
        *slot = None;
        Writer::fail(code, st.into(), expected, len).await;
        return Some(error_reply(st, expected));
    }
    let now = s.writer.offset();
    let len = s.writer.file_len();
    if now - s.last_ack >= BLE_ACK_EVERY || now == len {
        s.last_ack = now;
        if now % (16 * 1024) < BLE_ACK_EVERY || now == len {
            set_session(Session::Rx, now, len, None).await;
        }
        return Some(reply(&[&[rsp::ACK], &now.to_le_bytes()]));
    }
    None
}

pub async fn ble_finish() -> (Reply, After) {
    let Some(s) = BLE.lock().await.take() else {
        return (reply(&[&[rsp::FINISH, Status::NoSession.code()]]), After::Nothing);
    };
    let (code, off, len) = (s.writer.version_code(), s.writer.offset(), s.writer.file_len());
    match s.writer.finish(Some(s.file_sha)).await {
        Ok(()) => (reply(&[&[rsp::FINISH, 0]]), After::Reboot),
        Err(st) => {
            Writer::fail(code, st.into(), off, len).await;
            (reply(&[&[rsp::FINISH, st.code()]]), After::Nothing)
        }
    }
}

pub async fn ble_abort() -> Reply {
    if BLE.lock().await.take().is_some() {
        info!("ota: BLE session aborted by the phone");
        set_session(Session::Idle, 0, 0, None).await;
    }
    reply(&[&[rsp::ABORT, 0]])
}

pub async fn ble_confirm_cmd() -> Reply {
    reply(&[&[rsp::CONFIRM, ble_confirm().await.code()]])
}

/// The phone disconnected: keep the session for a while so it can resume.
pub async fn ble_disconnected() {
    if let Some(s) = BLE.lock().await.as_mut() {
        s.paused_at = Some(Instant::now());
        info!("ota: BLE session paused at {}", s.writer.offset());
    }
}

/// Drop a paused BLE session that was not resumed in time.
pub async fn ble_expire() {
    let mut slot = BLE.lock().await;
    if let Some(s) = slot.as_ref()
        && s.paused_at.is_some_and(|t| t.elapsed() > BLE_SESSION_KEEP)
    {
        let (code, off, len) = (s.writer.version_code(), s.writer.offset(), s.writer.file_len());
        *slot = None;
        drop(slot);
        Writer::fail(code, ErrKind::Interrupted, off, len).await;
    }
}
