//! ESP-IDF partition table and otadata, parsed and encoded without any flash
//! access, so the OTA code does not depend on `esp-bootloader-esp-idf`'s
//! partition reader (which failed on the board, see docs/OTA.md §11) and the
//! formats are host-tested.
//!
//! Formats (ESP-IDF `esp_partition_info_t`, `esp_ota_select_entry_t`):
//!
//! * Partition table at flash 0x8000, 32-byte entries
//!   `magic 0x50AA (LE bytes AA 50), type, subtype, offset u32, size u32,
//!   label[16], flags u32`, followed by an MD5 entry (`EB EB …`) and 0xFF.
//! * otadata: two 4 KB sectors, each starting with
//!   `seq u32, label[20], state u32, crc u32` where
//!   `crc = CRC-32(seq LE bytes)` with init 0 / xorout 0xFFFFFFFF
//!   (`esp_rom_crc32_le(UINT32_MAX, …)`; seq 1 → 0x4743989A). The bootloader
//!   boots the entry with the highest `seq` among those with a good CRC and a
//!   state other than INVALID/ABORTED, slot `(seq - 1) % 2`.

pub const TABLE_OFFSET: u32 = 0x8000;
pub const TABLE_MAX_LEN: usize = 0xC00;
pub const ENTRY_LEN: usize = 32;
pub const OTADATA_SECTOR: u32 = 0x1000;

const ENTRY_MAGIC: [u8; 2] = [0xAA, 0x50];
const TYPE_APP: u8 = 0x00;
const TYPE_DATA: u8 = 0x01;
const SUBTYPE_OTA_0: u8 = 0x10;
const SUBTYPE_OTA_1: u8 = 0x11;
const SUBTYPE_DATA_OTA: u8 = 0x00;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub offset: u32,
    pub size: u32,
}

/// What the OTA code needs from the partition table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OtaLayout {
    pub otadata: Region,
    pub slots: [Region; 2],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableError {
    /// The first entry has no partition magic.
    NoEntries,
    MissingOtadata,
    MissingOta0,
    MissingOta1,
    /// otadata is not 2 × 4 KB.
    BadOtadataSize,
}

impl OtaLayout {
    pub fn parse(table: &[u8]) -> Result<Self, TableError> {
        let mut otadata = None;
        let mut slots = [None, None];
        let mut any = false;
        for e in table.chunks_exact(ENTRY_LEN) {
            if e[0..2] != ENTRY_MAGIC {
                break; // MD5 entry or end of table
            }
            any = true;
            let r = Region {
                offset: u32::from_le_bytes([e[4], e[5], e[6], e[7]]),
                size: u32::from_le_bytes([e[8], e[9], e[10], e[11]]),
            };
            match (e[2], e[3]) {
                (TYPE_DATA, SUBTYPE_DATA_OTA) => otadata = otadata.or(Some(r)),
                (TYPE_APP, SUBTYPE_OTA_0) => slots[0] = slots[0].or(Some(r)),
                (TYPE_APP, SUBTYPE_OTA_1) => slots[1] = slots[1].or(Some(r)),
                _ => {}
            }
        }
        if !any {
            return Err(TableError::NoEntries);
        }
        let otadata = otadata.ok_or(TableError::MissingOtadata)?;
        if otadata.size != 2 * OTADATA_SECTOR {
            return Err(TableError::BadOtadataSize);
        }
        Ok(OtaLayout {
            otadata,
            slots: [slots[0].ok_or(TableError::MissingOta0)?, slots[1].ok_or(TableError::MissingOta1)?],
        })
    }

    /// Slot whose region starts at `paddr` (the flash address mapped at the
    /// start of the running image).
    pub fn slot_at(&self, paddr: u32) -> Option<u8> {
        self.slots.iter().position(|r| r.offset == paddr).map(|i| i as u8)
    }
}

/// otadata entry state (`esp_ota_img_states_t`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    New,
    PendingVerify,
    Valid,
    Invalid,
    Aborted,
    Undefined,
    Other(u32),
}

impl State {
    pub fn from_raw(v: u32) -> Self {
        match v {
            0 => State::New,
            1 => State::PendingVerify,
            2 => State::Valid,
            3 => State::Invalid,
            4 => State::Aborted,
            0xFFFF_FFFF => State::Undefined,
            o => State::Other(o),
        }
    }

    pub fn raw(self) -> u32 {
        match self {
            State::New => 0,
            State::PendingVerify => 1,
            State::Valid => 2,
            State::Invalid => 3,
            State::Aborted => 4,
            State::Undefined => 0xFFFF_FFFF,
            State::Other(o) => o,
        }
    }
}

/// CRC-32 as ESP-IDF computes it for otadata (`esp_rom_crc32_le(UINT32_MAX, …)`).
pub fn otadata_crc(seq: u32) -> u32 {
    let mut crc: u32 = 0; // = !UINT32_MAX
    for b in seq.to_le_bytes() {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OtaEntry {
    pub seq: u32,
    pub state: State,
}

impl OtaEntry {
    /// `None` for an erased sector or a bad CRC.
    pub fn decode(b: &[u8; ENTRY_LEN]) -> Option<Self> {
        let seq = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        let state = u32::from_le_bytes([b[24], b[25], b[26], b[27]]);
        let crc = u32::from_le_bytes([b[28], b[29], b[30], b[31]]);
        (seq != u32::MAX && crc == otadata_crc(seq)).then_some(OtaEntry {
            seq,
            state: State::from_raw(state),
        })
    }

    pub fn encode(&self) -> [u8; ENTRY_LEN] {
        let mut b = [0xFFu8; ENTRY_LEN];
        b[0..4].copy_from_slice(&self.seq.to_le_bytes());
        b[24..28].copy_from_slice(&self.state.raw().to_le_bytes());
        b[28..32].copy_from_slice(&otadata_crc(self.seq).to_le_bytes());
        b
    }

    pub fn slot(&self) -> u8 {
        (self.seq.wrapping_sub(1) % 2) as u8
    }

    /// The bootloader would consider booting it.
    pub fn bootable(&self) -> bool {
        !matches!(self.state, State::Invalid | State::Aborted)
    }
}

/// Both otadata sectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OtaData(pub [Option<OtaEntry>; 2]);

impl OtaData {
    pub fn is_empty(&self) -> bool {
        self.0.iter().all(Option::is_none)
    }

    /// Index (0/1) of the entry with the highest seq and a good CRC, whatever
    /// its state: the "selected" entry, which the firmware's state updates
    /// target.
    pub fn selected(&self) -> Option<usize> {
        match self.0 {
            [Some(a), Some(b)] => Some(if a.seq >= b.seq { 0 } else { 1 }),
            [Some(_), None] => Some(0),
            [None, Some(_)] => Some(1),
            [None, None] => None,
        }
    }

    /// Index of the entry the bootloader boots (highest seq among bootable).
    pub fn active(&self) -> Option<usize> {
        let ok = |i: usize| self.0[i].filter(|e| e.bootable());
        match (ok(0), ok(1)) {
            (Some(a), Some(b)) => Some(if a.seq >= b.seq { 0 } else { 1 }),
            (Some(_), None) => Some(0),
            (None, Some(_)) => Some(1),
            (None, None) => None,
        }
    }

    /// The write that makes the bootloader boot `slot` with `state`: which
    /// sector to rewrite and the entry to put there. Never touches the sector
    /// holding the currently selected entry, so a power cut during the write
    /// leaves the old selection intact.
    pub fn select(&self, slot: u8, state: State) -> (usize, OtaEntry) {
        let max_seq = self.0.iter().flatten().map(|e| e.seq).max().unwrap_or(0);
        let mut seq = max_seq + 1;
        if (seq - 1) % 2 != slot as u32 {
            seq += 1;
        }
        let sector = match self.selected() {
            Some(i) => 1 - i,
            None => 0,
        };
        (sector, OtaEntry { seq, state })
    }

    /// Rewrite of the selected entry with a new state (same seq).
    pub fn with_state(&self, state: State) -> Option<(usize, OtaEntry)> {
        let i = self.selected()?;
        let e = self.0[i]?;
        Some((i, OtaEntry { seq: e.seq, state }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// First 0xC0 bytes of `espflash partition-table --to-binary partitions.csv`
    /// (espflash 4.6.0), the table installed on the board.
    const TABLE: [u8; 0xC0] = {
        let mut t = [0xFFu8; 0xC0];
        let rows: [[u8; 32]; 6] = [
            [
                0xaa, 0x50, 0x01, 0x02, 0x00, 0x90, 0x00, 0x00, 0x00, 0x60, 0x00, 0x00, b'n', b'v', b's', 0, 0, 0, 0, 0, 0,
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
            [
                0xaa, 0x50, 0x01, 0x01, 0x00, 0xf0, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, b'p', b'h', b'y', b'_', b'i',
                b'n', b'i', b't', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
            [
                0xaa, 0x50, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x20, 0x00, 0x00, b'o', b't', b'a', b'd', b'a',
                b't', b'a', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
            [
                0xaa, 0x50, 0x00, 0x10, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x40, 0x00, b'o', b't', b'a', b'_', b'0', 0,
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
            [
                0xaa, 0x50, 0x00, 0x11, 0x00, 0x00, 0x42, 0x00, 0x00, 0x00, 0x40, 0x00, b'o', b't', b'a', b'_', b'1', 0,
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
            [
                0xeb, 0xeb, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x65,
                0xf0, 0x86, 0xe4, 0x8c, 0x12, 0x42, 0x30, 0xf3, 0xb6, 0x65, 0x3b, 0xe6, 0x6a, 0x0b, 0xdc,
            ],
        ];
        let mut r = 0;
        while r < 6 {
            let mut c = 0;
            while c < 32 {
                t[r * 32 + c] = rows[r][c];
                c += 1;
            }
            r += 1;
        }
        t
    };

    #[test]
    fn parses_the_installed_table() {
        let mut buf = [0xFFu8; TABLE_MAX_LEN];
        buf[..TABLE.len()].copy_from_slice(&TABLE);
        let l = OtaLayout::parse(&buf).unwrap();
        assert_eq!(l.otadata, Region { offset: 0x10000, size: 0x2000 });
        assert_eq!(l.slots[0], Region { offset: 0x20000, size: 0x40_0000 });
        assert_eq!(l.slots[1], Region { offset: 0x42_0000, size: 0x40_0000 });
        assert_eq!(l.slot_at(0x20000), Some(0));
        assert_eq!(l.slot_at(0x42_0000), Some(1));
        assert_eq!(l.slot_at(0x10000), None);
    }

    #[test]
    fn rejects_the_old_factory_table() {
        // espflash default: nvs, phy_init, factory at 0x10000.
        let mut buf = [0xFFu8; 96];
        buf[..64].copy_from_slice(&TABLE[..64]);
        buf[64..96].copy_from_slice(&[
            0xaa, 0x50, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0xf0, 0x00, b'f', b'a', b'c', b't', b'o', b'r',
            b'y', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ]);
        assert_eq!(OtaLayout::parse(&buf), Err(TableError::MissingOtadata));
        assert_eq!(OtaLayout::parse(&[0xFF; 64]), Err(TableError::NoEntries));
    }

    #[test]
    fn crc_matches_esp_idf() {
        // Known ESP-IDF otadata values (esp_rom_crc32_le(UINT32_MAX, &seq, 4)).
        assert_eq!(otadata_crc(1), 0x4743_989A);
        assert_eq!(otadata_crc(2), 0x55F6_3774);
        assert_eq!(otadata_crc(3), 0xED4A_5011);
    }

    fn sector(seq: u32, state: State) -> [u8; 32] {
        OtaEntry { seq, state }.encode()
    }

    #[test]
    fn entry_roundtrip_and_bootloader_written_entry() {
        // What the bootloader wrote on the board ("Set actual ota_seq=1").
        let mut b = [0xFFu8; 32];
        b[0..4].copy_from_slice(&1u32.to_le_bytes());
        b[28..32].copy_from_slice(&0x4743_989Au32.to_le_bytes());
        let e = OtaEntry::decode(&b).unwrap();
        assert_eq!((e.seq, e.state, e.slot()), (1, State::Undefined, 0));
        assert!(OtaEntry::decode(&[0xFF; 32]).is_none(), "erased");
        let mut bad = sector(2, State::Valid);
        bad[28] ^= 1;
        assert!(OtaEntry::decode(&bad).is_none(), "bad crc");
        assert_eq!(OtaEntry::decode(&sector(2, State::Valid)).unwrap().slot(), 1);
    }

    #[test]
    fn selection_follows_the_bootloader() {
        let e = |seq, state| Some(OtaEntry { seq, state });
        let d = OtaData([e(1, State::Valid), e(2, State::New)]);
        assert_eq!((d.selected(), d.active()), (Some(1), Some(1)));
        let d = OtaData([e(1, State::Valid), e(2, State::Invalid)]);
        assert_eq!((d.selected(), d.active()), (Some(1), Some(0)), "rolled back");
        let d = OtaData([None, None]);
        assert!(d.is_empty() && d.active().is_none());
    }

    #[test]
    fn select_writes_the_other_sector_with_the_right_seq() {
        let e = |seq, state| Some(OtaEntry { seq, state });
        // Empty → slot 0 is seq 1 in sector 0; slot 1 is seq 2 (not 0).
        assert_eq!(OtaData([None, None]).select(0, State::Valid), (0, OtaEntry { seq: 1, state: State::Valid }));
        assert_eq!(OtaData([None, None]).select(1, State::Valid).1.seq, 2);
        // Bootloader-initialised (seq 1 in sector 0) → update to slot 1.
        let d = OtaData([e(1, State::Undefined), None]);
        assert_eq!(d.select(1, State::New), (1, OtaEntry { seq: 2, state: State::New }));
        // Running slot 1 (seq 2 in sector 1) → update to slot 0: seq 3, sector 0.
        let d = OtaData([e(1, State::Valid), e(2, State::Valid)]);
        assert_eq!(d.select(0, State::New), (0, OtaEntry { seq: 3, state: State::New }));
        // After a rollback from slot 1 (seq 2 invalid), updating slot 1 again
        // uses seq 4 in sector 0, never the sector with the selected entry.
        let d = OtaData([e(1, State::Valid), e(2, State::Invalid)]);
        let (sec, ent) = d.select(1, State::New);
        assert_eq!((sec, ent.seq, ent.slot()), (0, 4, 1));
        let after = OtaData([Some(ent), e(2, State::Invalid)]);
        assert_eq!(after.active(), Some(0));
        assert_eq!(after.0[0].unwrap().slot(), 1);
    }

    #[test]
    fn with_state_targets_the_selected_entry() {
        let e = |seq, state| Some(OtaEntry { seq, state });
        let d = OtaData([e(1, State::Valid), e(2, State::PendingVerify)]);
        assert_eq!(d.with_state(State::Valid), Some((1, OtaEntry { seq: 2, state: State::Valid })));
        assert_eq!(OtaData([None, None]).with_state(State::Valid), None);
    }
}
