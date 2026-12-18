//! Persistent data in the flash `nvs` partition, and the "start the setup portal" request
//! that survives a software reset.
//!
//! esp-radio keeps its own NVS data in RAM, so the `nvs` partition is free:
//! - sector 0: the settings record (`snowmeter_core::settings`)
//! - sector 1: the OTA trial record: which app slot is on trial and how often it booted

use alloc::vec;
use core::cell::RefCell;

use embassy_sync::blocking_mutex::{Mutex, raw::CriticalSectionRawMutex};
use esp_bootloader_esp_idf::partitions::{self, DataPartitionSubType, PartitionType};
use esp_storage::FlashStorage;
use log::{info, warn};
use snowmeter_core::settings::{MAX_ENCODED_LEN, Settings};

const SECTOR: u32 = 4096;
const TRIAL_MAGIC: [u8; 4] = *b"TRY1";

pub struct Store {
    flash: FlashStorage<'static>,
    /// Absolute flash address of the `nvs` partition.
    offset: u32,
}

impl Store {
    /// Finds the `nvs` partition; `None` (and a log message) if the partition table has none.
    pub fn new(mut flash: FlashStorage<'static>) -> Option<Self> {
        let mut table_buf = vec![0u8; partitions::PARTITION_TABLE_MAX_LEN];
        let table = match partitions::read_partition_table(&mut flash, &mut table_buf) {
            Ok(t) => t,
            Err(e) => {
                warn!("settings: cannot read the partition table: {e:?}");
                return None;
            }
        };
        let Ok(Some(nvs)) = table.find_partition(PartitionType::Data(DataPartitionSubType::Nvs))
        else {
            warn!("settings: no nvs partition, settings cannot be saved");
            return None;
        };
        if nvs.len() < 2 * SECTOR {
            warn!("settings: nvs partition too small");
            return None;
        }
        info!(
            "settings: nvs partition at {:#x} ({} KiB)",
            nvs.offset(),
            nvs.len() / 1024
        );
        Some(Self {
            flash,
            offset: nvs.offset(),
        })
    }

    /// The whole flash, for OTA. Stay out of the `nvs` partition.
    pub fn flash(&mut self) -> &mut FlashStorage<'static> {
        &mut self.flash
    }

    pub fn load(&mut self) -> Option<Settings> {
        let mut buf = vec![0u8; MAX_ENCODED_LEN];
        if let Err(e) = self.flash.read(self.offset, &mut buf) {
            warn!("settings: flash read failed: {e:?}");
            return None;
        }
        Settings::decode(&buf)
    }

    /// Writes the record (the sector is erased and rewritten). Uses a 4 KiB stack buffer
    /// inside esp-storage.
    pub fn save(&mut self, settings: &Settings) -> Result<(), &'static str> {
        let mut buf = vec![0xFFu8; MAX_ENCODED_LEN.next_multiple_of(4)];
        let len = settings.encode(&mut buf)?;
        // Flash writes must be a multiple of 4 bytes; the padding stays 0xFF.
        let len = len.next_multiple_of(4);
        self.flash
            .write(self.offset, &buf[..len])
            .map_err(|_| "flash write failed")?;
        match self.load() {
            Some(ref s) if s == settings => Ok(()),
            _ => Err("settings did not read back correctly"),
        }
    }

    /// `(OTA slot number, boots so far)` of the image on trial.
    pub fn trial(&mut self) -> Option<(u8, u8)> {
        let mut buf = [0u8; 8];
        self.flash.read(self.offset + SECTOR, &mut buf).ok()?;
        (buf[..4] == TRIAL_MAGIC).then_some((buf[4], buf[5]))
    }

    pub fn set_trial(&mut self, slot: u8, boots: u8) {
        let mut buf = [0xFFu8; 8];
        buf[..4].copy_from_slice(&TRIAL_MAGIC);
        buf[4] = slot;
        buf[5] = boots;
        if self.flash.write(self.offset + SECTOR, &buf).is_err() {
            warn!("OTA: writing the trial record failed");
        }
    }

    pub fn clear_trial(&mut self) {
        if self
            .flash
            .erase(self.offset + SECTOR, self.offset + 2 * SECTOR)
            .is_err()
        {
            warn!("OTA: clearing the trial record failed");
        }
    }
}

// ---------------------------------------------------------------------------
// Shared instance (after boot): flash operations are short and blocking anyway.
// ---------------------------------------------------------------------------

static STORE: Mutex<CriticalSectionRawMutex, RefCell<Option<Store>>> =
    Mutex::new(RefCell::new(None));

pub fn share(store: Store) {
    STORE.lock(|s| *s.borrow_mut() = Some(store));
}

/// Runs `f` with the shared store; `None` if there is none (no `nvs` partition).
pub fn with<R>(f: impl FnOnce(&mut Store) -> R) -> Option<R> {
    STORE.lock(|s| s.borrow_mut().as_mut().map(f))
}

// ---------------------------------------------------------------------------
// Boot request (RTC fast memory keeps its content across a software reset)
// ---------------------------------------------------------------------------

const PORTAL_REQUEST: u32 = 0x5E70_9A11;

#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut BOOT_REQUEST: u32 = 0;

/// Reboots into the setup portal.
pub fn reboot_into_portal() -> ! {
    // SAFETY: single core; only touched here and in `take_portal_request`.
    unsafe { (&raw mut BOOT_REQUEST).write_volatile(PORTAL_REQUEST) };
    esp_hal::system::software_reset()
}

/// Whether the previous run asked for the portal. Clears the request, so the next boot is normal.
pub fn take_portal_request() -> bool {
    // SAFETY: see `reboot_into_portal`. After power-on the value is random, hence the magic number.
    unsafe {
        let requested = (&raw const BOOT_REQUEST).read_volatile() == PORTAL_REQUEST;
        (&raw mut BOOT_REQUEST).write_volatile(0);
        requested
    }
}
