//! The one `FlashStorage` in the firmware, shared by the config store
//! (`nvs`, via [`SharedFlash`]) and the OTA code (partition table, otadata,
//! app slots, via [`with_flash`]).
//!
//! 0.2.0 created a second instance with `FLASH::steal()` for OTA; that
//! instance failed to read the partition table on the board while the config
//! store's instance worked (docs/OTA.md §11). One instance, created once from
//! the real peripheral, removes that difference.

use core::cell::RefCell;

use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex as Raw;
use embedded_storage::nor_flash::{ErrorType, MultiwriteNorFlash, NorFlash, ReadNorFlash};
use esp_hal::peripherals::FLASH;
use esp_storage::{FlashStorage, FlashStorageError};

static FLASH_DEV: Mutex<Raw, RefCell<Option<FlashStorage<'static>>>> = Mutex::new(RefCell::new(None));

/// Take the peripheral. Call once, before anything uses flash.
pub fn init(flash: FLASH<'static>) {
    let dev = FlashStorage::new(flash);
    log::info!(
        "flash: {} KB detected, encryption {}",
        dev.capacity() / 1024,
        esp_storage::flash_encryption()
    );
    FLASH_DEV.lock(|f| *f.borrow_mut() = Some(dev));
}

/// Run `f` with exclusive access. Flash operations are synchronous, so this
/// never waits for long; `f` must not call back into `with_flash`.
pub fn with_flash<R>(f: impl FnOnce(&mut FlashStorage<'static>) -> R) -> R {
    FLASH_DEV.lock(|cell| f(cell.borrow_mut().as_mut().expect("flash::init not called")))
}

/// `NorFlash` handle over the shared instance, for `sequential-storage`.
pub struct SharedFlash;

impl ErrorType for SharedFlash {
    type Error = FlashStorageError;
}

impl ReadNorFlash for SharedFlash {
    const READ_SIZE: usize = <FlashStorage<'static> as ReadNorFlash>::READ_SIZE;

    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        with_flash(|f| ReadNorFlash::read(f, offset, bytes))
    }

    fn capacity(&self) -> usize {
        with_flash(|f| ReadNorFlash::capacity(f))
    }
}

impl NorFlash for SharedFlash {
    const WRITE_SIZE: usize = <FlashStorage<'static> as NorFlash>::WRITE_SIZE;
    const ERASE_SIZE: usize = <FlashStorage<'static> as NorFlash>::ERASE_SIZE;

    fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        with_flash(|f| NorFlash::erase(f, from, to))
    }

    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        with_flash(|f| NorFlash::write(f, offset, bytes))
    }
}

impl MultiwriteNorFlash for SharedFlash {}
