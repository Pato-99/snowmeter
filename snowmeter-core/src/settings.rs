//! Runtime settings (Wi-Fi, MQTT, setup portal) and their binary format in flash.
//!
//! Layout: `MAGIC` (4 B), version (1 B), the string fields as length (1 B) + UTF-8 bytes,
//! the MQTT port (2 B, little endian), then a CRC-32 of everything before it (4 B, little endian).
//! Version 1 has the five Wi-Fi/MQTT strings; version 2 adds the setup portal name and password.
//! Erased flash (all `0xFF`) or a damaged record fails the magic or CRC check and reads as "nothing stored".

use alloc::string::String;

const MAGIC: [u8; 4] = *b"SNOW";
const VERSION: u8 = 2;

/// Largest encoded record: header + 7 strings with their length bytes + port + CRC.
pub const MAX_ENCODED_LEN: usize = 5
    + (1 + MAX_SSID)
    + (1 + MAX_WIFI_PASSWORD)
    + (1 + MAX_HOST)
    + (1 + MAX_MQTT_FIELD) * 2
    + (1 + MAX_AP_NAME)
    + (1 + MAX_AP_PASSWORD)
    + 2
    + 4;

pub const MAX_SSID: usize = 32;
pub const MIN_WIFI_PASSWORD: usize = 8;
pub const MAX_WIFI_PASSWORD: usize = 64;
pub const MAX_HOST: usize = 253;
pub const MAX_MQTT_FIELD: usize = 64;
pub const DEFAULT_MQTT_PORT: u16 = 1883;
/// The portal network is `<ap_name>-xxxxxx`, at most 32 bytes in total.
pub const MAX_AP_NAME: usize = 25;
pub const DEFAULT_AP_NAME: &str = "snowmeter";
pub const MIN_AP_PASSWORD: usize = 8;
pub const MAX_AP_PASSWORD: usize = 63;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Settings {
    pub wifi_ssid: String,
    /// Empty = open network.
    pub wifi_password: String,
    /// IPv4 address or DNS name.
    pub mqtt_host: String,
    pub mqtt_port: u16,
    /// Empty = connect without credentials.
    pub mqtt_user: String,
    pub mqtt_password: String,
    /// Setup portal network name prefix; empty = [`DEFAULT_AP_NAME`].
    pub ap_name: String,
    /// Setup portal WPA2 password; empty = not set yet (records from version 1).
    pub ap_password: String,
}

impl Settings {
    /// Checks the limits that the Wi-Fi driver and the MQTT client impose.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.wifi_ssid.is_empty() || self.wifi_ssid.len() > MAX_SSID {
            return Err("Wi-Fi name must be 1 to 32 bytes long.");
        }
        let pw = self.wifi_password.len();
        if pw != 0 && !(MIN_WIFI_PASSWORD..=MAX_WIFI_PASSWORD).contains(&pw) {
            return Err("Wi-Fi password must be 8 to 64 characters long (or empty for an open network).");
        }
        let host = self.mqtt_host.as_str();
        if host.is_empty() || host.len() > MAX_HOST || host.contains(char::is_whitespace) {
            return Err("MQTT broker must be an IPv4 address or a host name.");
        }
        if host.ends_with(".local") {
            return Err("mDNS .local names are not supported. Use the broker's IP address.");
        }
        if self.mqtt_port == 0 {
            return Err("MQTT port must be 1 to 65535.");
        }
        if self.mqtt_user.len() > MAX_MQTT_FIELD || self.mqtt_password.len() > MAX_MQTT_FIELD {
            return Err("MQTT user and password can be at most 64 bytes long.");
        }
        if self.ap_name.len() > MAX_AP_NAME || !self.ap_name.chars().all(|c| c.is_ascii_graphic()) {
            return Err("Setup network name can have at most 25 letters, digits or symbols, without spaces.");
        }
        let ap = self.ap_password.len();
        if ap != 0 && !(MIN_AP_PASSWORD..=MAX_AP_PASSWORD).contains(&ap) {
            return Err("Setup network password must be 8 to 63 characters long.");
        }
        Ok(())
    }

    /// Encodes the settings into `buf`; returns the used length. `buf` must hold
    /// [`MAX_ENCODED_LEN`] bytes. Call [`Settings::validate`] first.
    pub fn encode(&self, buf: &mut [u8]) -> Result<usize, &'static str> {
        self.validate()?;
        let mut w = Writer { buf, pos: 0 };
        w.put(&MAGIC)?;
        w.put(&[VERSION])?;
        for s in self.strings() {
            w.put(&[s.len() as u8])?;
            w.put(s.as_bytes())?;
        }
        w.put(&self.mqtt_port.to_le_bytes())?;
        let crc = crc32(&w.buf[..w.pos]);
        w.put(&crc.to_le_bytes())?;
        Ok(w.pos)
    }

    /// Decodes a record; `None` for erased flash, an unknown version or a bad CRC.
    pub fn decode(data: &[u8]) -> Option<Self> {
        let mut r = Reader { data, pos: 0 };
        if r.take(4)? != MAGIC {
            return None;
        }
        let count = match r.take(1)?[0] {
            1 => 5,
            2 => 7,
            _ => return None,
        };
        let mut fields: [String; 7] = Default::default();
        for f in &mut fields[..count] {
            let len = r.take(1)?[0] as usize;
            *f = String::from(core::str::from_utf8(r.take(len)?).ok()?);
        }
        let port = u16::from_le_bytes(r.take(2)?.try_into().ok()?);
        let body_len = r.pos;
        let crc = u32::from_le_bytes(r.take(4)?.try_into().ok()?);
        if crc != crc32(&data[..body_len]) {
            return None;
        }
        let [wifi_ssid, wifi_password, mqtt_host, mqtt_user, mqtt_password, ap_name, ap_password] = fields;
        let s = Self {
            wifi_ssid,
            wifi_password,
            mqtt_host,
            mqtt_port: port,
            mqtt_user,
            mqtt_password,
            ap_name,
            ap_password,
        };
        s.validate().ok()?;
        Some(s)
    }

    fn strings(&self) -> [&str; 7] {
        [
            &self.wifi_ssid,
            &self.wifi_password,
            &self.mqtt_host,
            &self.mqtt_user,
            &self.mqtt_password,
            &self.ap_name,
            &self.ap_password,
        ]
    }
}

struct Writer<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl Writer<'_> {
    fn put(&mut self, bytes: &[u8]) -> Result<(), &'static str> {
        let end = self.pos + bytes.len();
        self.buf
            .get_mut(self.pos..end)
            .ok_or("settings buffer too small")?
            .copy_from_slice(bytes);
        self.pos = end;
        Ok(())
    }
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.data.get(self.pos..self.pos + n)?;
        self.pos += n;
        Some(s)
    }
}

/// CRC-32 (IEEE 802.3), bitwise; speed doesn't matter for a few hundred bytes.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Settings {
        Settings {
            wifi_ssid: "home wifi".into(),
            wifi_password: "pässword123".into(),
            mqtt_host: "192.168.1.10".into(),
            mqtt_port: 1883,
            mqtt_user: "snow".into(),
            mqtt_password: "".into(),
            ap_name: "garden".into(),
            ap_password: "portalpass".into(),
        }
    }

    #[test]
    fn crc32_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn round_trip() {
        let mut buf = [0xFFu8; MAX_ENCODED_LEN];
        let n = sample().encode(&mut buf).unwrap();
        assert_eq!(Settings::decode(&buf[..n]), Some(sample()));
        // trailing erased flash is ignored
        assert_eq!(Settings::decode(&buf), Some(sample()));
    }

    #[test]
    fn longest_record_fits() {
        let s = Settings {
            wifi_ssid: "s".repeat(MAX_SSID),
            wifi_password: "p".repeat(MAX_WIFI_PASSWORD),
            mqtt_host: "h".repeat(MAX_HOST),
            mqtt_port: 65535,
            mqtt_user: "u".repeat(MAX_MQTT_FIELD),
            mqtt_password: "q".repeat(MAX_MQTT_FIELD),
            ap_name: "a".repeat(MAX_AP_NAME),
            ap_password: "w".repeat(MAX_AP_PASSWORD),
        };
        let mut buf = [0u8; MAX_ENCODED_LEN];
        assert_eq!(s.encode(&mut buf), Ok(MAX_ENCODED_LEN));
        assert_eq!(Settings::decode(&buf), Some(s));
    }

    #[test]
    fn erased_or_corrupt_flash_reads_as_none() {
        assert_eq!(Settings::decode(&[0xFF; 64]), None);
        assert_eq!(Settings::decode(&[]), None);
        let mut buf = [0u8; MAX_ENCODED_LEN];
        let n = sample().encode(&mut buf).unwrap();
        for i in 0..n {
            let mut bad = buf;
            bad[i] ^= 0x01;
            assert_eq!(Settings::decode(&bad[..n]), None, "flipped bit in byte {i}");
        }
        assert_eq!(Settings::decode(&buf[..n - 1]), None);
    }

    /// A record written by the first firmware with the portal (format version 1).
    #[test]
    fn reads_version_1_records() {
        let mut rec = alloc::vec::Vec::from(*b"SNOW\x01");
        for f in ["home", "wifisecret", "10.0.0.2", "snow", "mqttsecret"] {
            rec.push(f.len() as u8);
            rec.extend_from_slice(f.as_bytes());
        }
        rec.extend_from_slice(&1883u16.to_le_bytes());
        let crc = crc32(&rec);
        rec.extend_from_slice(&crc.to_le_bytes());
        let s = Settings::decode(&rec).unwrap();
        assert_eq!(s.wifi_ssid, "home");
        assert_eq!(s.mqtt_password, "mqttsecret");
        assert_eq!(s.mqtt_port, 1883);
        assert_eq!((s.ap_name.as_str(), s.ap_password.as_str()), ("", ""));
    }

    #[test]
    fn validation() {
        let ok = sample();
        assert!(ok.validate().is_ok());
        let open = Settings { wifi_password: "".into(), ..sample() };
        assert!(open.validate().is_ok());
        for bad in [
            Settings { wifi_ssid: "".into(), ..sample() },
            Settings { wifi_ssid: "x".repeat(33), ..sample() },
            Settings { wifi_password: "short".into(), ..sample() },
            Settings { mqtt_host: "".into(), ..sample() },
            Settings { mqtt_host: "broker.local".into(), ..sample() },
            Settings { mqtt_host: "a b".into(), ..sample() },
            Settings { mqtt_port: 0, ..sample() },
            Settings { mqtt_user: "u".repeat(65), ..sample() },
            Settings { ap_name: "x".repeat(26), ..sample() },
            Settings { ap_name: "snow meter".into(), ..sample() },
            Settings { ap_password: "short".into(), ..sample() },
            Settings { ap_password: "x".repeat(64), ..sample() },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
            assert!(bad.encode(&mut [0u8; MAX_ENCODED_LEN]).is_err());
        }
    }
}
