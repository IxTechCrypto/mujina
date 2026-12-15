//! Streaming ESP32-S3 OTA firmware validator, ESP-IDF flash sink, and rollback guard.

use std::sync::atomic::{AtomicBool, Ordering};

pub const ESP_IMAGE_MAGIC: u8 = 0xE9;
pub const ESP32S3_CHIP_ID: u16 = 0x0009;
pub const ESP_PARTITION_TABLE_MAGIC: [u8; 2] = [0xAA, 0x50];
pub const ESP_APP_DESC_MAGIC: u32 = 0xABCD_5432;
pub const MERGED_PARTITION_TABLE_OFFSET: usize = 0x8000;
pub const MERGED_APP_OFFSET: usize = 0x10000;
pub const APP_DESC_OFFSET: usize = 0x20;
pub const HEADER_PEEK_BYTES: usize = 0x24;
pub const MIN_APP_BYTES: usize = 0x200;
pub const DEFAULT_MAX_OTA_BYTES: usize = 4 * 1024 * 1024;

static OTA_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OtaImageKind {
    RawApp,
    MergedImage,
}

impl OtaImageKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RawApp => "raw",
            Self::MergedImage => "merged",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OtaError {
    InvalidSize(String),
    PayloadTooLarge(String),
    InvalidFormat(String),
    Busy,
    FlashError(String),
    IoError(String),
}

impl OtaError {
    pub fn http_status(&self) -> &'static str {
        match self {
            Self::InvalidSize(_) | Self::InvalidFormat(_) => "400 Bad Request",
            Self::PayloadTooLarge(_) => "413 Payload Too Large",
            Self::Busy => "409 Conflict",
            Self::FlashError(_) => "500 Internal Server Error",
            Self::IoError(_) => "408 Request Timeout",
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::InvalidSize(m)
            | Self::PayloadTooLarge(m)
            | Self::InvalidFormat(m)
            | Self::FlashError(m)
            | Self::IoError(m) => m.as_str(),
            Self::Busy => "firmware update already in progress",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtaSummary {
    pub kind: OtaImageKind,
    pub app_bytes_written: usize,
    pub next_partition: String,
}

pub trait OtaSink {
    fn begin(&mut self, expected_app_bytes: usize) -> Result<(), OtaError>;
    fn write(&mut self, data: &[u8]) -> Result<(), OtaError>;
    fn finish(&mut self) -> Result<String, OtaError>;
}

/// Process-wide OTA upload lock. Clears on drop unless `keep_locked_for_reboot()` is called.
pub struct OtaLockGuard {
    keep_locked: bool,
}

impl OtaLockGuard {
    pub fn try_acquire() -> Result<Self, OtaError> {
        if OTA_IN_PROGRESS
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(OtaError::Busy);
        }
        Ok(Self { keep_locked: false })
    }

    pub fn keep_locked_for_reboot(&mut self) {
        self.keep_locked = true;
    }
}

impl Drop for OtaLockGuard {
    fn drop(&mut self) {
        if !self.keep_locked {
            OTA_IN_PROGRESS.store(false, Ordering::Release);
        }
    }
}

/// Pure streaming validator supporting both raw ESP32-S3 app `.bin` and merged 16 MB `.bin`
/// (stripping `0..0x10000` so bootloader, partition table, and NVS stay intact).
pub struct OtaStreamValidator {
    total_upload_bytes: usize,
    max_partition_bytes: usize,
    total_received: usize,
    prefix: [u8; HEADER_PEEK_BYTES],
    prefix_len: usize,
    kind: Option<OtaImageKind>,
    part_magic: [u8; 2],
    part_magic_len: usize,
    app_prefix: [u8; HEADER_PEEK_BYTES],
    app_prefix_len: usize,
    expected_app_bytes: usize,
    app_bytes_written: usize,
    began: bool,
}

impl OtaStreamValidator {
    pub fn new(total_upload_bytes: usize, max_partition_bytes: usize) -> Result<Self, OtaError> {
        if total_upload_bytes < MIN_APP_BYTES {
            return Err(OtaError::InvalidSize(format!(
                "firmware too small ({total_upload_bytes} bytes; minimum {MIN_APP_BYTES})"
            )));
        }
        if total_upload_bytes > max_partition_bytes.saturating_add(MERGED_APP_OFFSET) {
            return Err(OtaError::PayloadTooLarge(format!(
                "firmware too large ({total_upload_bytes} bytes)"
            )));
        }
        Ok(Self {
            total_upload_bytes,
            max_partition_bytes,
            total_received: 0,
            prefix: [0u8; HEADER_PEEK_BYTES],
            prefix_len: 0,
            kind: None,
            part_magic: [0u8; 2],
            part_magic_len: 0,
            app_prefix: [0u8; HEADER_PEEK_BYTES],
            app_prefix_len: 0,
            expected_app_bytes: 0,
            app_bytes_written: 0,
            began: false,
        })
    }

    pub fn push(&mut self, mut chunk: &[u8], sink: &mut impl OtaSink) -> Result<(), OtaError> {
        if chunk.is_empty() {
            return Ok(());
        }
        if self.total_received.saturating_add(chunk.len()) > self.total_upload_bytes {
            return Err(OtaError::InvalidSize(String::from(
                "upload exceeded Content-Length",
            )));
        }

        while !chunk.is_empty() {
            if self.kind.is_none() {
                let take = (HEADER_PEEK_BYTES - self.prefix_len).min(chunk.len());
                self.prefix[self.prefix_len..self.prefix_len + take]
                    .copy_from_slice(&chunk[..take]);
                self.prefix_len += take;
                self.total_received += take;
                chunk = &chunk[take..];

                if self.prefix_len == HEADER_PEEK_BYTES {
                    self.classify_prefix(sink)?;
                }
                continue;
            }

            match self.kind.expect("checked above") {
                OtaImageKind::RawApp => {
                    sink.write(chunk)?;
                    self.app_bytes_written += chunk.len();
                    self.total_received += chunk.len();
                    chunk = &[];
                }
                OtaImageKind::MergedImage => {
                    let pos = self.total_received;
                    if pos < MERGED_APP_OFFSET {
                        let end_pos = pos + chunk.len();
                        // Capture 0x8000..0x8002 partition table magic as it streams past
                        if pos < MERGED_PARTITION_TABLE_OFFSET + 2
                            && end_pos > MERGED_PARTITION_TABLE_OFFSET
                        {
                            for i in 0..2 {
                                let target = MERGED_PARTITION_TABLE_OFFSET + i;
                                if target >= pos && target < end_pos {
                                    self.part_magic[i] = chunk[target - pos];
                                    self.part_magic_len = self.part_magic_len.max(i + 1);
                                }
                            }
                            if end_pos >= MERGED_PARTITION_TABLE_OFFSET + 2
                                && self.part_magic != ESP_PARTITION_TABLE_MAGIC
                            {
                                return Err(OtaError::InvalidFormat(String::from(
                                    "missing ESP-IDF partition table at 0x8000",
                                )));
                            }
                        }
                        let skip = (MERGED_APP_OFFSET - pos).min(chunk.len());
                        self.total_received += skip;
                        chunk = &chunk[skip..];
                    } else if !self.began {
                        let take = (HEADER_PEEK_BYTES - self.app_prefix_len).min(chunk.len());
                        self.app_prefix[self.app_prefix_len..self.app_prefix_len + take]
                            .copy_from_slice(&chunk[..take]);
                        self.app_prefix_len += take;
                        self.total_received += take;
                        chunk = &chunk[take..];

                        if self.app_prefix_len == HEADER_PEEK_BYTES {
                            validate_esp32s3_app_header(&self.app_prefix)?;
                            sink.begin(self.expected_app_bytes)?;
                            self.began = true;
                            sink.write(&self.app_prefix)?;
                            self.app_bytes_written += self.app_prefix.len();
                        }
                    } else {
                        sink.write(chunk)?;
                        self.app_bytes_written += chunk.len();
                        self.total_received += chunk.len();
                        chunk = &[];
                    }
                }
            }
        }

        Ok(())
    }

    pub fn finish(self, sink: &mut impl OtaSink) -> Result<OtaSummary, OtaError> {
        if self.total_received != self.total_upload_bytes {
            return Err(OtaError::IoError(format!(
                "upload truncated ({} of {} bytes received)",
                self.total_received, self.total_upload_bytes
            )));
        }
        let Some(kind) = self.kind else {
            return Err(OtaError::InvalidFormat(String::from(
                "incomplete firmware header",
            )));
        };
        if !self.began || self.app_bytes_written != self.expected_app_bytes {
            return Err(OtaError::InvalidFormat(format!(
                "app byte count mismatch (wrote {}, expected {})",
                self.app_bytes_written, self.expected_app_bytes
            )));
        }
        let next_partition = sink.finish()?;
        Ok(OtaSummary {
            kind,
            app_bytes_written: self.app_bytes_written,
            next_partition,
        })
    }

    fn classify_prefix(&mut self, sink: &mut impl OtaSink) -> Result<(), OtaError> {
        if &self.prefix[..4] == b"\x7fELF" {
            return Err(OtaError::InvalidFormat(String::from(
                "raw ELF binary rejected; upload an ESP32-S3 .bin image",
            )));
        }
        if &self.prefix[..8] == b"MJBUNDL1"
            || &self.prefix[..4] == b"KDIM"
            || u32::from_be_bytes([
                self.prefix[0],
                self.prefix[1],
                self.prefix[2],
                self.prefix[3],
            ]) == 0x2705_1956
        {
            return Err(OtaError::InvalidFormat(String::from(
                "Nano 3S firmware rejected; upload a NerdQX ESP32-S3 .bin",
            )));
        }
        if self.prefix[0] != ESP_IMAGE_MAGIC {
            return Err(OtaError::InvalidFormat(String::from(
                "not an ESP32 firmware image (missing 0xE9 magic)",
            )));
        }
        let chip_id = u16::from_le_bytes([self.prefix[12], self.prefix[13]]);
        if chip_id != ESP32S3_CHIP_ID {
            return Err(OtaError::InvalidFormat(format!(
                "wrong ESP chip family (chip_id={chip_id}); expected ESP32-S3 (9)"
            )));
        }

        let app_desc_magic = u32::from_le_bytes([
            self.prefix[APP_DESC_OFFSET],
            self.prefix[APP_DESC_OFFSET + 1],
            self.prefix[APP_DESC_OFFSET + 2],
            self.prefix[APP_DESC_OFFSET + 3],
        ]);
        if app_desc_magic == ESP_APP_DESC_MAGIC {
            if self.total_upload_bytes > self.max_partition_bytes {
                return Err(OtaError::PayloadTooLarge(format!(
                    "app image ({} bytes) exceeds {} byte OTA slot",
                    self.total_upload_bytes, self.max_partition_bytes
                )));
            }
            self.kind = Some(OtaImageKind::RawApp);
            self.expected_app_bytes = self.total_upload_bytes;
            sink.begin(self.expected_app_bytes)?;
            self.began = true;
            sink.write(&self.prefix)?;
            self.app_bytes_written += self.prefix.len();
        } else {
            if self.total_upload_bytes < MERGED_APP_OFFSET + MIN_APP_BYTES {
                return Err(OtaError::InvalidFormat(String::from(
                    "merged image too small to contain app at 0x10000",
                )));
            }
            let app_len = self.total_upload_bytes - MERGED_APP_OFFSET;
            if app_len > self.max_partition_bytes {
                return Err(OtaError::PayloadTooLarge(
                    "merged app exceeds 4 MiB OTA slot; use an unpadded merged .bin or raw app .bin"
                        .to_owned(),
                ));
            }
            self.kind = Some(OtaImageKind::MergedImage);
            self.expected_app_bytes = app_len;
        }
        Ok(())
    }
}

fn validate_esp32s3_app_header(hdr: &[u8; HEADER_PEEK_BYTES]) -> Result<(), OtaError> {
    if hdr[0] != ESP_IMAGE_MAGIC {
        return Err(OtaError::InvalidFormat(String::from(
            "invalid ESP32-S3 app header at 0x10000 (missing 0xE9 magic)",
        )));
    }
    let chip_id = u16::from_le_bytes([hdr[12], hdr[13]]);
    if chip_id != ESP32S3_CHIP_ID {
        return Err(OtaError::InvalidFormat(format!(
            "wrong ESP chip family at 0x10000 (chip_id={chip_id}); expected ESP32-S3 (9)"
        )));
    }
    let app_desc_magic = u32::from_le_bytes([
        hdr[APP_DESC_OFFSET],
        hdr[APP_DESC_OFFSET + 1],
        hdr[APP_DESC_OFFSET + 2],
        hdr[APP_DESC_OFFSET + 3],
    ]);
    if app_desc_magic != ESP_APP_DESC_MAGIC {
        return Err(OtaError::InvalidFormat(String::from(
            "invalid ESP32-S3 app header at 0x10000 (missing esp_app_desc_t)",
        )));
    }
    Ok(())
}

#[cfg(feature = "esp32s3")]
const OTA_WITH_SEQUENTIAL_WRITES: usize = 0xFFFF_FFFE;

#[cfg(feature = "esp32s3")]
unsafe fn partition_label_str(part: *const esp_idf_svc::sys::esp_partition_t) -> String {
    if part.is_null() {
        return String::from("unknown");
    }
    let raw = &(*part).label;
    let bytes: Vec<u8> = raw
        .iter()
        .map(|&c| c as u8)
        .take_while(|&b| b != 0)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(feature = "esp32s3")]
pub fn running_partition_label() -> String {
    unsafe {
        let part = esp_idf_svc::sys::esp_ota_get_running_partition();
        if part.is_null() {
            String::from("factory")
        } else {
            partition_label_str(part)
        }
    }
}

#[cfg(not(feature = "esp32s3"))]
pub fn running_partition_label() -> String {
    String::from("factory")
}

/// Confirm the running OTA image (cancelling automatic rollback) if it is in `PENDING_VERIFY`.
#[cfg(feature = "esp32s3")]
pub fn confirm_running_ota_image() {
    unsafe {
        let part = esp_idf_svc::sys::esp_ota_get_running_partition();
        if part.is_null() {
            return;
        }
        let mut state: esp_idf_svc::sys::esp_ota_img_states_t = 0;
        let rc = esp_idf_svc::sys::esp_ota_get_state_partition(part, &mut state);
        if rc == esp_idf_svc::sys::ESP_OK
            && state == esp_idf_svc::sys::esp_ota_img_states_t_ESP_OTA_IMG_PENDING_VERIFY
        {
            let mark_rc = esp_idf_svc::sys::esp_ota_mark_app_valid_cancel_rollback();
            let label = partition_label_str(part);
            if mark_rc == esp_idf_svc::sys::ESP_OK {
                log::info!("OTA image in '{label}' confirmed valid (rollback cancelled)");
            } else {
                log::warn!("esp_ota_mark_app_valid_cancel_rollback failed on '{label}': {mark_rc}");
            }
        }
    }
}

#[cfg(feature = "esp32s3")]
pub struct EspOtaSink {
    update_part: *const esp_idf_svc::sys::esp_partition_t,
    handle: esp_idf_svc::sys::esp_ota_handle_t,
    active: bool,
}

#[cfg(feature = "esp32s3")]
impl EspOtaSink {
    pub fn new() -> Result<(Self, usize), OtaError> {
        let part = unsafe { esp_idf_svc::sys::esp_ota_get_next_update_partition(core::ptr::null()) };
        if part.is_null() {
            return Err(OtaError::FlashError(String::from(
                "no OTA update partition available",
            )));
        }
        let size = unsafe { (*part).size as usize };
        Ok((
            Self {
                update_part: part,
                handle: 0,
                active: false,
            },
            size,
        ))
    }
}

#[cfg(feature = "esp32s3")]
impl OtaSink for EspOtaSink {
    fn begin(&mut self, _expected_app_bytes: usize) -> Result<(), OtaError> {
        let rc = unsafe {
            esp_idf_svc::sys::esp_ota_begin(
                self.update_part,
                OTA_WITH_SEQUENTIAL_WRITES,
                &mut self.handle,
            )
        };
        if rc != esp_idf_svc::sys::ESP_OK {
            return Err(OtaError::FlashError(format!("esp_ota_begin failed: {rc}")));
        }
        self.active = true;
        Ok(())
    }

    fn write(&mut self, data: &[u8]) -> Result<(), OtaError> {
        if data.is_empty() {
            return Ok(());
        }
        let rc = unsafe {
            esp_idf_svc::sys::esp_ota_write(self.handle, data.as_ptr() as *const _, data.len())
        };
        if rc != esp_idf_svc::sys::ESP_OK {
            return Err(OtaError::FlashError(format!("esp_ota_write failed: {rc}")));
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<String, OtaError> {
        // esp_ota_end frees the handle even on error, so disarm Drop first.
        self.active = false;
        let rc = unsafe { esp_idf_svc::sys::esp_ota_end(self.handle) };
        if rc != esp_idf_svc::sys::ESP_OK {
            return Err(OtaError::FlashError(format!(
                "esp_ota_end image verification failed: {rc}"
            )));
        }
        let set_rc = unsafe { esp_idf_svc::sys::esp_ota_set_boot_partition(self.update_part) };
        if set_rc != esp_idf_svc::sys::ESP_OK {
            return Err(OtaError::FlashError(format!(
                "esp_ota_set_boot_partition failed: {set_rc}"
            )));
        }
        Ok(unsafe { partition_label_str(self.update_part) })
    }
}

#[cfg(feature = "esp32s3")]
impl Drop for EspOtaSink {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            unsafe {
                let _ = esp_idf_svc::sys::esp_ota_abort(self.handle);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MockSink {
        began: bool,
        expected: usize,
        written: Vec<u8>,
        finished: bool,
    }

    impl OtaSink for MockSink {
        fn begin(&mut self, expected_app_bytes: usize) -> Result<(), OtaError> {
            self.began = true;
            self.expected = expected_app_bytes;
            Ok(())
        }
        fn write(&mut self, data: &[u8]) -> Result<(), OtaError> {
            self.written.extend_from_slice(data);
            Ok(())
        }
        fn finish(&mut self) -> Result<String, OtaError> {
            self.finished = true;
            Ok(String::from("ota_0"))
        }
    }

    fn make_raw_app(len: usize, chip_id: u16) -> Vec<u8> {
        let mut buf = vec![0x5Au8; len];
        buf[0] = ESP_IMAGE_MAGIC;
        buf[12..14].copy_from_slice(&chip_id.to_le_bytes());
        buf[APP_DESC_OFFSET..APP_DESC_OFFSET + 4]
            .copy_from_slice(&ESP_APP_DESC_MAGIC.to_le_bytes());
        buf
    }

    fn make_merged_image(app_len: usize, chip_id: u16, include_part_magic: bool) -> Vec<u8> {
        let mut buf = vec![0xFFu8; MERGED_APP_OFFSET + app_len];
        buf[0] = ESP_IMAGE_MAGIC;
        buf[12..14].copy_from_slice(&chip_id.to_le_bytes());
        if include_part_magic {
            buf[MERGED_PARTITION_TABLE_OFFSET..MERGED_PARTITION_TABLE_OFFSET + 2]
                .copy_from_slice(&ESP_PARTITION_TABLE_MAGIC);
        }
        let app = make_raw_app(app_len, chip_id);
        buf[MERGED_APP_OFFSET..].copy_from_slice(&app);
        buf
    }

    #[test]
    fn streams_raw_app_across_arbitrary_chunk_sizes() {
        let raw = make_raw_app(1024, ESP32S3_CHIP_ID);
        for &chunk_sz in &[1usize, 17, 36, 512, 1024] {
            let mut sink = MockSink::default();
            let mut v = OtaStreamValidator::new(raw.len(), DEFAULT_MAX_OTA_BYTES).unwrap();
            for c in raw.chunks(chunk_sz) {
                v.push(c, &mut sink).unwrap();
            }
            let summary = v.finish(&mut sink).unwrap();
            assert_eq!(summary.kind, OtaImageKind::RawApp);
            assert_eq!(summary.app_bytes_written, raw.len());
            assert_eq!(summary.next_partition, "ota_0");
            assert!(sink.finished);
            assert_eq!(sink.written, raw);
        }
    }

    #[test]
    fn streams_merged_image_and_strips_first_64k() {
        let merged = make_merged_image(1024, ESP32S3_CHIP_ID, true);
        for &chunk_sz in &[17usize, 512, 4096, 70000] {
            let mut sink = MockSink::default();
            let mut v = OtaStreamValidator::new(merged.len(), DEFAULT_MAX_OTA_BYTES).unwrap();
            for c in merged.chunks(chunk_sz) {
                v.push(c, &mut sink).unwrap();
            }
            let summary = v.finish(&mut sink).unwrap();
            assert_eq!(summary.kind, OtaImageKind::MergedImage);
            assert_eq!(summary.app_bytes_written, 1024);
            assert_eq!(sink.written, &merged[MERGED_APP_OFFSET..]);
        }
    }

    #[test]
    fn rejects_invalid_headers_before_touching_sink() {
        let mut elf = vec![0u8; 1024];
        elf[..4].copy_from_slice(b"\x7fELF");
        let mut sink = MockSink::default();
        let mut v = OtaStreamValidator::new(elf.len(), DEFAULT_MAX_OTA_BYTES).unwrap();
        assert!(matches!(v.push(&elf, &mut sink), Err(OtaError::InvalidFormat(_))));
        assert!(!sink.began);

        let mut bundle = vec![0u8; 1024];
        bundle[..8].copy_from_slice(b"MJBUNDL1");
        let mut sink = MockSink::default();
        let mut v = OtaStreamValidator::new(bundle.len(), DEFAULT_MAX_OTA_BYTES).unwrap();
        assert!(matches!(v.push(&bundle, &mut sink), Err(OtaError::InvalidFormat(_))));
        assert!(!sink.began);

        let wrong_chip = make_raw_app(1024, 0x0000);
        let mut sink = MockSink::default();
        let mut v = OtaStreamValidator::new(wrong_chip.len(), DEFAULT_MAX_OTA_BYTES).unwrap();
        assert!(matches!(
            v.push(&wrong_chip, &mut sink),
            Err(OtaError::InvalidFormat(_))
        ));
        assert!(!sink.began);

        let bad_merged = make_merged_image(1024, ESP32S3_CHIP_ID, false);
        let mut sink = MockSink::default();
        let mut v = OtaStreamValidator::new(bad_merged.len(), DEFAULT_MAX_OTA_BYTES).unwrap();
        assert!(matches!(
            v.push(&bad_merged, &mut sink),
            Err(OtaError::InvalidFormat(_))
        ));
        assert!(!sink.began);
    }

    #[test]
    fn rejects_oversized_and_truncated_uploads() {
        assert!(matches!(
            OtaStreamValidator::new(100, DEFAULT_MAX_OTA_BYTES),
            Err(OtaError::InvalidSize(_))
        ));
        assert!(matches!(
            OtaStreamValidator::new(DEFAULT_MAX_OTA_BYTES + MERGED_APP_OFFSET + 1, DEFAULT_MAX_OTA_BYTES),
            Err(OtaError::PayloadTooLarge(_))
        ));

        let raw = make_raw_app(1024, ESP32S3_CHIP_ID);
        let mut sink = MockSink::default();
        let mut v = OtaStreamValidator::new(raw.len(), DEFAULT_MAX_OTA_BYTES).unwrap();
        v.push(&raw[..512], &mut sink).unwrap();
        assert!(matches!(v.finish(&mut sink), Err(OtaError::IoError(_))));
    }

    #[test]
    fn ota_lock_guard_prevents_concurrent_updates() {
        let g1 = OtaLockGuard::try_acquire().expect("first acquire");
        assert!(matches!(OtaLockGuard::try_acquire(), Err(OtaError::Busy)));
        drop(g1);
        let _g2 = OtaLockGuard::try_acquire().expect("re-acquire after drop");
    }
}
