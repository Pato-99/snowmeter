//! Hardware-independent logic of the snow meter.
//!
//! Everything here is plain `core` code so it can be unit-tested on the host:
//! `cd snowmeter-core && cargo test --target x86_64-unknown-linux-gnu`
#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod ota;
pub mod portal;
pub mod settings;

pub mod tfluna {
    //! Parser for the TF-Luna UART protocol (default mode, 115200 8N1).
    //!
    //! Every frame is 9 bytes:
    //! `0x59 0x59 DistL DistH AmpL AmpH TempL TempH Checksum`
    //! where the checksum is the low byte of the sum of the first 8 bytes.

    pub const HEADER: u8 = 0x59;
    pub const FRAME_LEN: usize = 9;

    /// Signal strength below this value is unreliable according to the datasheet.
    pub const MIN_AMPLITUDE: u16 = 100;
    /// Amplitude reported when the receiver is saturated (e.g. by direct sunlight).
    pub const SATURATED_AMPLITUDE: u16 = 0xFFFF;
    /// Readings outside this range (cm) are treated as invalid.
    pub const MIN_DISTANCE_CM: u16 = 10;
    pub const MAX_DISTANCE_CM: u16 = 900;

    #[derive(Debug, Clone, Copy, PartialEq)]
    pub struct Frame {
        pub distance_cm: u16,
        pub amplitude: u16,
        /// Raw chip temperature; °C = raw / 8 - 256.
        pub temp_raw: u16,
    }

    impl Frame {
        pub fn temperature_c(&self) -> f32 {
            self.temp_raw as f32 / 8.0 - 256.0
        }

        /// Whether the sensor itself considers this reading trustworthy.
        pub fn is_valid(&self) -> bool {
            self.amplitude >= MIN_AMPLITUDE
                && self.amplitude != SATURATED_AMPLITUDE
                && (MIN_DISTANCE_CM..=MAX_DISTANCE_CM).contains(&self.distance_cm)
        }
    }

    /// Byte-at-a-time frame parser that resynchronises on garbage.
    #[derive(Debug, Default)]
    pub struct Parser {
        buf: [u8; FRAME_LEN],
        len: usize,
        checksum_errors: u32,
    }

    impl Parser {
        pub const fn new() -> Self {
            Self {
                buf: [0; FRAME_LEN],
                len: 0,
                checksum_errors: 0,
            }
        }

        pub fn checksum_errors(&self) -> u32 {
            self.checksum_errors
        }

        /// Feed one byte; returns a frame once a complete, checksum-valid one arrived.
        pub fn push(&mut self, byte: u8) -> Option<Frame> {
            if self.len < 2 {
                if byte == HEADER {
                    self.buf[self.len] = byte;
                    self.len += 1;
                } else {
                    self.len = 0;
                }
                return None;
            }

            self.buf[self.len] = byte;
            self.len += 1;
            if self.len < FRAME_LEN {
                return None;
            }
            self.len = 0;

            let sum = self.buf[..8]
                .iter()
                .fold(0u8, |acc, b| acc.wrapping_add(*b));
            if sum != self.buf[8] {
                self.checksum_errors = self.checksum_errors.wrapping_add(1);
                return None;
            }

            let le = |i: usize| u16::from_le_bytes([self.buf[i], self.buf[i + 1]]);
            Some(Frame {
                distance_cm: le(2),
                amplitude: le(4),
                temp_raw: le(6),
            })
        }
    }
}

pub mod sht40 {
    //! Sensirion SHT40 temperature/humidity sensor (I2C, address 0x44).
    //!
    //! A measurement is: write one command byte, wait, read 6 bytes
    //! `T_msb T_lsb T_crc RH_msb RH_lsb RH_crc`.

    pub const ADDRESS: u8 = 0x44;
    /// Measure with high repeatability; result ready after max. 8.3 ms.
    pub const CMD_MEASURE_HIGH: u8 = 0xFD;
    pub const MEASURE_HIGH_DURATION_MS: u64 = 10;
    pub const CMD_SOFT_RESET: u8 = 0x94;

    #[derive(Debug, Clone, Copy, PartialEq)]
    pub struct Reading {
        pub temperature_c: f32,
        pub humidity_pct: f32,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Error {
        Crc,
    }

    /// CRC-8 as used by Sensirion: polynomial 0x31, init 0xFF.
    pub fn crc8(data: &[u8]) -> u8 {
        let mut crc = 0xFFu8;
        for &b in data {
            crc ^= b;
            for _ in 0..8 {
                crc = if crc & 0x80 != 0 { (crc << 1) ^ 0x31 } else { crc << 1 };
            }
        }
        crc
    }

    /// Decode the 6-byte measurement response.
    pub fn parse(buf: &[u8; 6]) -> Result<Reading, Error> {
        if crc8(&buf[0..2]) != buf[2] || crc8(&buf[3..5]) != buf[5] {
            return Err(Error::Crc);
        }
        let t = u16::from_be_bytes([buf[0], buf[1]]) as f32;
        let rh = u16::from_be_bytes([buf[3], buf[4]]) as f32;
        Ok(Reading {
            temperature_c: -45.0 + 175.0 * t / 65535.0,
            // the formula can exceed 0..100 slightly; the datasheet says to clamp
            humidity_pct: (-6.0 + 125.0 * rh / 65535.0).clamp(0.0, 100.0),
        })
    }
}

/// Fixed-capacity buffer of the most recent samples.
pub struct SampleWindow<const N: usize> {
    buf: [u16; N],
    len: usize,
    next: usize,
}

impl<const N: usize> Default for SampleWindow<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> SampleWindow<N> {
    pub const fn new() -> Self {
        Self {
            buf: [0; N],
            len: 0,
            next: 0,
        }
    }

    pub fn push(&mut self, v: u16) {
        self.buf[self.next] = v;
        self.next = (self.next + 1) % N;
        self.len = (self.len + 1).min(N);
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn clear(&mut self) {
        self.len = 0;
        self.next = 0;
    }

    /// Mean of the samples left after dropping the lowest and highest
    /// `trim` fraction (0.0 = plain mean, 0.25 = interquartile mean).
    ///
    /// Like the median it ignores outliers (snowflakes, stray reflections),
    /// but averaging the middle samples gives sub-unit resolution.
    pub fn trimmed_mean(&self, trim: f32) -> Option<f32> {
        if self.len == 0 {
            return None;
        }
        let mut tmp = [0u16; N];
        let tmp = &mut tmp[..self.len];
        tmp.copy_from_slice(&self.buf[..self.len]);
        tmp.sort_unstable();
        let cut = ((self.len as f32 * trim.clamp(0.0, 0.49)) as usize).min((self.len - 1) / 2);
        let kept = &tmp[cut..self.len - cut];
        let sum: u32 = kept.iter().map(|&v| u32::from(v)).sum();
        Some(sum as f32 / kept.len() as f32)
    }

    /// Median of the stored samples (lower median for even counts).
    pub fn median(&self) -> Option<u16> {
        if self.len == 0 {
            return None;
        }
        let mut tmp = [0u16; N];
        let tmp = &mut tmp[..self.len];
        tmp.copy_from_slice(&self.buf[..self.len]);
        tmp.sort_unstable();
        Some(tmp[(self.len - 1) / 2])
    }
}

/// Largest accepted sensor tilt from vertical, in degrees.
pub const MAX_TILT_DEG: f32 = 60.0;

/// Snow depth in cm.
///
/// `ground_cm` is the calibrated distance to bare ground and `distance_cm` the current
/// distance, both measured along the beam. `tilt_deg` is the beam's angle from vertical;
/// since both distances are slant distances, the vertical depth is their difference
/// times cos(tilt). Small negative values (noise around zero) are clamped to 0.
pub fn snow_depth_cm(ground_cm: f32, distance_cm: f32, tilt_deg: f32) -> f32 {
    let tilt = tilt_deg.clamp(0.0, MAX_TILT_DEG).to_radians();
    ((ground_cm - distance_cm) * libm::cosf(tilt)).max(0.0)
}

#[cfg(test)]
mod tests {
    use super::tfluna::*;
    use super::*;

    fn frame_bytes(dist: u16, amp: u16, temp: u16) -> [u8; 9] {
        let mut f = [0x59, 0x59, 0, 0, 0, 0, 0, 0, 0];
        f[2..4].copy_from_slice(&dist.to_le_bytes());
        f[4..6].copy_from_slice(&amp.to_le_bytes());
        f[6..8].copy_from_slice(&temp.to_le_bytes());
        f[8] = f[..8].iter().fold(0u8, |a, b| a.wrapping_add(*b));
        f
    }

    #[test]
    fn parses_frame_after_garbage() {
        let mut p = Parser::new();
        let mut out = None;
        for b in [0x00, 0x59, 0x13, 0xFF].iter().chain(frame_bytes(153, 2000, 2248).iter()) {
            if let Some(f) = p.push(*b) {
                out = Some(f);
            }
        }
        let f = out.expect("frame");
        assert_eq!(f.distance_cm, 153);
        assert_eq!(f.amplitude, 2000);
        assert!((f.temperature_c() - 25.0).abs() < 0.01);
        assert!(f.is_valid());
    }

    #[test]
    fn rejects_bad_checksum() {
        let mut p = Parser::new();
        let mut bytes = frame_bytes(100, 500, 2048);
        bytes[8] ^= 1;
        assert!(bytes.iter().all(|b| p.push(*b).is_none()));
        assert_eq!(p.checksum_errors(), 1);
        // and recovers on the next good frame
        let ok = frame_bytes(100, 500, 2048);
        assert!(ok.iter().filter_map(|b| p.push(*b)).next().is_some());
    }

    #[test]
    fn validity() {
        let f = |d, a| Frame { distance_cm: d, amplitude: a, temp_raw: 2048 };
        assert!(!f(150, 50).is_valid());
        assert!(!f(150, 0xFFFF).is_valid());
        assert!(!f(0, 1000).is_valid());
        assert!(f(150, 1000).is_valid());
    }

    #[test]
    fn median_and_window() {
        let mut w = SampleWindow::<4>::new();
        assert_eq!(w.median(), None);
        for v in [10, 500, 12, 11] {
            w.push(v);
        }
        assert_eq!(w.median(), Some(11));
        w.push(13); // overwrites 10
        assert_eq!(w.len(), 4);
        assert_eq!(w.median(), Some(12));
    }

    #[test]
    fn depth() {
        assert_eq!(snow_depth_cm(150.0, 120.0, 0.0), 30.0);
        assert_eq!(snow_depth_cm(150.0, 152.0, 0.0), 0.0);
    }

    #[test]
    fn depth_with_tilt() {
        // 50 cm of snow seen at 30 deg: slant difference is 50 / cos(30) = 57.735 cm
        let depth = snow_depth_cm(173.2, 116.0, 30.0); // 173.2 - 116 = 57.2 slant
        assert!((depth - 57.2 * 0.866_025).abs() < 0.01, "{depth}");
        // out-of-range tilt is clamped to MAX_TILT_DEG (cos 60 = 0.5)
        assert!((snow_depth_cm(200.0, 100.0, 89.0) - 50.0).abs() < 0.01);
    }

    #[test]
    fn sht40_crc_datasheet_example() {
        assert_eq!(sht40::crc8(&[0xBE, 0xEF]), 0x92);
    }

    #[test]
    fn sht40_parse() {
        // T raw 0x6666 -> -45 + 175 * 0.4 = 25.0 C; RH raw 0x8000 -> ~56.5 %
        let mut b = [0x66, 0x66, 0, 0x80, 0x00, 0];
        b[2] = sht40::crc8(&b[0..2]);
        b[5] = sht40::crc8(&b[3..5]);
        let r = sht40::parse(&b).unwrap();
        assert!((r.temperature_c - 25.0).abs() < 0.01, "{r:?}");
        assert!((r.humidity_pct - 56.5).abs() < 0.01, "{r:?}");
        // clamped at 0 % for very low raw values
        let mut b = [0x66, 0x66, 0, 0x00, 0x00, 0];
        b[2] = sht40::crc8(&b[0..2]);
        b[5] = sht40::crc8(&b[3..5]);
        assert_eq!(sht40::parse(&b).unwrap().humidity_pct, 0.0);
        b[5] ^= 1;
        assert_eq!(sht40::parse(&b), Err(sht40::Error::Crc));
    }

    #[test]
    fn trimmed_mean() {
        let mut w = SampleWindow::<8>::new();
        assert_eq!(w.trimmed_mean(0.25), None);
        // half the samples 21, half 22, plus two outliers (a snowflake and a dropout)
        for v in [21, 22, 21, 22, 21, 22, 3, 900] {
            w.push(v);
        }
        // 8 samples, trim 2 from each end -> [21, 21, 22, 22] -> 21.5
        assert_eq!(w.trimmed_mean(0.25), Some(21.5));
        // single sample
        let mut w = SampleWindow::<8>::new();
        w.push(42);
        assert_eq!(w.trimmed_mean(0.25), Some(42.0));
    }
}
