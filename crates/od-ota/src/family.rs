//! Dual-channel OTA firmware family classification and fail-closed compatibility gate.
//!
//! Enforces strict isolation between:
//! - [`FirmwareFamily::Rodie`] (Unified Compressed OTA `0x00A0..=0x00A3`, `rodie-*` version tag)
//! - [`FirmwareFamily::StockOpenDisplay`] (official upstream OpenDisplay firmware using
//!   MCUboot SMP, Silabs AppLoader `.gbl`, Nordic Legacy DFU `.zip`, or stock ESP-IDF OTA)
//!
//! Cross-flashing (`Stock -> Rodie` or `Rodie -> Stock`) and unrecognized/corrupt image
//! headers always fail closed before any OTA command is transmitted.

use od_proto::identity::FirmwareVersion;

use crate::wire::OtaTarget;

/// MCUboot image header magic (`0x96F3_B83D` little-endian).
pub const MCUBOOT_MAGIC_LE: [u8; 4] = [0x3D, 0xB8, 0xF3, 0x96];
/// Minimum valid MCUboot header size in bytes (`struct image_header`).
pub const MCUBOOT_HEADER_MIN_LEN: usize = 32;

/// Silicon Labs Gecko Bootloader `.gbl` v3 header tag (`0x03A6_17EB` little-endian).
pub const SILABS_GBL_MAGIC_LE: [u8; 4] = [0xEB, 0x17, 0xA6, 0x03];
/// Minimum valid Silabs GBL header size in bytes (tag + length + header payload).
pub const SILABS_GBL_MIN_LEN: usize = 16;

/// PKZIP local file header magic (`PK\x03\x04`) used by Nordic Legacy DFU `.zip` packages.
pub const PKZIP_LOCAL_HEADER_MAGIC: [u8; 4] = [0x50, 0x4B, 0x03, 0x04];
/// Minimum PKZIP local file header size in bytes.
pub const PKZIP_LOCAL_HEADER_MIN_LEN: usize = 30;

/// UF2 block start magic 0 (`0x0A32_4655` little-endian, `"UF2\n"`).
pub const UF2_MAGIC_START0_LE: [u8; 4] = [0x55, 0x46, 0x32, 0x0A];
/// UF2 block start magic 1 (`0x9E5D_5157` little-endian).
pub const UF2_MAGIC_START1_LE: [u8; 4] = [0x57, 0x51, 0x5D, 0x9E];

/// ELF binary magic (`\x7FELF`).
pub const ELF_MAGIC: [u8; 4] = [0x7F, b'E', b'L', b'F'];

/// ESP-IDF `esp_image_header_t` magic byte at offset 0.
pub const ESP32_IMAGE_HEADER_MAGIC: u8 = 0xE9;
/// Maximum legal segment count in `esp_image_header_t`.
pub const ESP32_MAX_SEGMENTS: u8 = 16;
/// Byte offset of `esp_app_desc_t` inside a valid ESP-IDF application binary.
pub const ESP_APP_DESC_OFFSET: usize = 0x20;
/// `ESP_APP_DESC_MAGIC_WORD` (`0xABCD_5432` little-endian) at offset `0x20`.
pub const ESP_APP_DESC_MAGIC_LE: [u8; 4] = [0x32, 0x54, 0xCD, 0xAB];
/// Byte offset of `esp_app_desc_t::project_name` (`[u8; 32]`).
pub const ESP_APP_DESC_PROJECT_NAME_OFFSET: usize = 0x50;
/// Length of `esp_app_desc_t::project_name` field in bytes.
pub const ESP_APP_DESC_PROJECT_NAME_LEN: usize = 32;
/// Minimum image length needed to inspect `esp_app_desc_t::project_name`.
pub const ESP_APP_DESC_MIN_IMAGE_LEN: usize =
    ESP_APP_DESC_PROJECT_NAME_OFFSET + ESP_APP_DESC_PROJECT_NAME_LEN;

/// Minimum Cortex-M core vector table length (16 entries * 4 bytes).
pub const CORTEX_M_VECTOR_TABLE_MIN_LEN: usize = 64;
/// Positive Rodie firmware marker embedded in `.rodata` of every Rodie nRF raw app
/// (`od_device::ota::build_identity_hash_with_header_using`).
///
/// Generic Cortex-M vector tables lacking this marker are rejected as
/// [`ImageClassificationError::UnrecognizedFormat`].
pub const RODIE_NRF_IMAGE_MARKER: &[u8] = b"rodie-active:";
/// Minimum length of a valid Rodie nRF raw app image (64 B vector table + marker).
pub const RODIE_NRF_RAW_MIN_LEN: usize =
    CORTEX_M_VECTOR_TABLE_MIN_LEN + RODIE_NRF_IMAGE_MARKER.len();
/// Base of Cortex-M internal SRAM on nRF52840 / nRF54L15.
pub const NRF_SRAM_BASE: u32 = 0x2000_0000;
/// Upper bound of Cortex-M internal SRAM accepted for Rodie nRF raw app images.
pub const NRF_SRAM_END: u32 = 0x2008_0000;
/// Minimum app flash address for Rodie nRF raw app reset vector (above MBR/boot).
pub const NRF_APP_FLASH_MIN: u32 = 0x0000_1000;
/// Upper bound of internal flash address for Rodie nRF raw app reset vector (2 MiB).
pub const NRF_APP_FLASH_MAX: u32 = 0x0020_0000;

/// Authoritative firmware family running on a target device or packaged in an OTA image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirmwareFamily {
    /// Rodie firmware (Unified Compressed OTA `0x00A0..=0x00A3`, `rodie-*` version tag).
    Rodie,
    /// Official upstream Stock OpenDisplay firmware (MCUboot SMP / Silabs AppLoader /
    /// Nordic Legacy DFU / stock ESP-IDF OTA).
    StockOpenDisplay,
}

/// Classified binary format of an OTA firmware image.
///
/// Every variant belongs to strictly one [`FirmwareFamily`]. Empty, truncated,
/// unsupported container (UF2/ELF), or unrecognized images fail closed via
/// [`ImageClassificationError`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtaImageFormat {
    /// Rodie raw Cortex-M (`embassy-boot`) application binary (nRF52840 / nRF54L15).
    RodieNrfRawApp,
    /// Rodie ESP-IDF application binary (`0xE9` + `esp_app_desc_t` with `rodie-*` / `od-device-*` project name).
    RodieEsp32App,
    /// Official Stock OpenDisplay MCUboot image (`0x96F3B83D` LE magic, >= 32 B header).
    StockMcuboot,
    /// Official Stock OpenDisplay Silicon Labs Gecko Bootloader `.gbl` image (`0x03A617EB` LE magic).
    StockSilabsGbl,
    /// Official Stock OpenDisplay Nordic Legacy DFU `.zip` package (`PK\x03\x04` magic).
    StockNordicLegacyDfuZip,
    /// Official Stock OpenDisplay ESP-IDF application binary (`0xE9` + `esp_app_desc_t` with non-Rodie project name).
    StockEsp32App,
}

impl OtaImageFormat {
    /// Returns the sole [`FirmwareFamily`] allowed to receive this image format.
    pub const fn family(self) -> FirmwareFamily {
        match self {
            Self::RodieNrfRawApp | Self::RodieEsp32App => FirmwareFamily::Rodie,
            Self::StockMcuboot
            | Self::StockSilabsGbl
            | Self::StockNordicLegacyDfuZip
            | Self::StockEsp32App => FirmwareFamily::StockOpenDisplay,
        }
    }

    /// Returns the canonical OTA transport channel for this image format.
    pub const fn channel(self) -> OtaChannel {
        match self {
            Self::RodieNrfRawApp | Self::RodieEsp32App => OtaChannel::RodieUnified,
            Self::StockMcuboot => OtaChannel::StockMcubootSmp,
            Self::StockSilabsGbl => OtaChannel::StockSilabsAppLoader,
            Self::StockNordicLegacyDfuZip => OtaChannel::StockNordicLegacyDfu,
            Self::StockEsp32App => OtaChannel::StockEsp32Ota,
        }
    }
}

/// Host OTA transport channel selected after compatibility validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtaChannel {
    /// Rodie Unified Compressed OTA (`0x00A0..=0x00A3`) over BLE `0x2446` or LAN/Thread TCP.
    RodieUnified,
    /// Official Stock OpenDisplay MCUmgr SMP over BLE GATT.
    StockMcubootSmp,
    /// Official Stock OpenDisplay Silicon Labs AppLoader BLE OTA (`.gbl`).
    StockSilabsAppLoader,
    /// Official Stock OpenDisplay Nordic Legacy BLE DFU (`.zip`).
    StockNordicLegacyDfu,
    /// Official Stock OpenDisplay ESP-IDF OTA streaming.
    StockEsp32Ota,
}

impl OtaChannel {
    /// Returns the [`FirmwareFamily`] served by this OTA channel.
    pub const fn family(self) -> FirmwareFamily {
        match self {
            Self::RodieUnified => FirmwareFamily::Rodie,
            Self::StockMcubootSmp
            | Self::StockSilabsAppLoader
            | Self::StockNordicLegacyDfu
            | Self::StockEsp32Ota => FirmwareFamily::StockOpenDisplay,
        }
    }
}

/// Failure returned when an OTA image cannot be classified into a known format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageClassificationError {
    /// Image payload is empty (`0` bytes).
    Empty,
    /// Image starts with a recognized magic prefix but is too short to hold a valid header.
    TruncatedHeader,
    /// Image is a non-OTA container format (e.g., USB UF2 or ELF executable).
    UnsupportedContainer,
    /// Image header does not match any supported Rodie or Stock OpenDisplay OTA format.
    UnrecognizedFormat,
}

/// Failure returned when a device's firmware family cannot be positively determined.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FamilyDetectionError {
    /// `CMD_FIRMWARE_VERSION` (`0x0043`) contained an empty or whitespace-only build tag.
    MissingVersionTag,
    /// `CMD_FIRMWARE_VERSION` (`0x0043`) build tag did not positively identify either
    /// [`FirmwareFamily::Rodie`] or [`FirmwareFamily::StockOpenDisplay`].
    UnrecognizedVersionTag,
}

/// Fail-closed rejection returned when target device and image belong to different families.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtaCompatibilityError {
    /// Attempted to flash an official Stock OpenDisplay image onto a Rodie device.
    StockImageForRodieDevice { image_format: OtaImageFormat },
    /// Attempted to flash a Rodie image onto an official Stock OpenDisplay device.
    RodieImageForStockDevice { image_format: OtaImageFormat },
}

/// Rejection returned when a Rodie image format does not match the selected chip target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtaTargetArchitectureError {
    /// Selected `--target` chip family does not match the classified Rodie binary architecture.
    ArchitectureMismatch {
        target: OtaTarget,
        image_format: OtaImageFormat,
    },
}

/// Single-use, non-`Clone`, non-`Copy` witness token proving that a target device's
/// [`FirmwareFamily`] and an image's [`OtaImageFormat`] were verified compatible by
/// [`validate_ota_compatibility`].
///
/// Private fields prevent callers from forging a permit without passing the compatibility gate:
///
/// ```compile_fail
/// use od_ota::family::{FirmwareFamily, OtaCompatibilityPermit, OtaImageFormat};
///
/// let _forged = OtaCompatibilityPermit {
///     target_family: FirmwareFamily::Rodie,
///     image_format: OtaImageFormat::StockMcuboot,
/// };
/// ```
///
/// Valid permits can only be obtained via [`validate_ota_compatibility`]:
///
/// ```
/// use od_ota::family::{
///     validate_ota_compatibility, FirmwareFamily, OtaChannel, OtaImageFormat,
/// };
///
/// let permit = validate_ota_compatibility(
///     FirmwareFamily::Rodie,
///     OtaImageFormat::RodieNrfRawApp,
/// )
/// .expect("Rodie -> Rodie is compatible");
/// assert_eq!(permit.target_family(), FirmwareFamily::Rodie);
/// assert_eq!(permit.image_format(), OtaImageFormat::RodieNrfRawApp);
/// assert_eq!(permit.channel(), OtaChannel::RodieUnified);
/// ```
#[must_use = "OtaCompatibilityPermit proves family isolation and must be passed to the OTA uploader"]
#[derive(Debug, PartialEq, Eq)]
pub struct OtaCompatibilityPermit {
    target_family: FirmwareFamily,
    image_format: OtaImageFormat,
}

impl OtaCompatibilityPermit {
    /// Validated target device firmware family.
    pub const fn target_family(&self) -> FirmwareFamily {
        self.target_family
    }

    /// Validated OTA image format.
    pub const fn image_format(&self) -> OtaImageFormat {
        self.image_format
    }

    /// Canonical OTA channel corresponding to the validated family and format.
    pub const fn channel(&self) -> OtaChannel {
        self.image_format.channel()
    }
}

/// Fail-closed compatibility gate enforcing strict isolation between
/// [`FirmwareFamily::Rodie`] and [`FirmwareFamily::StockOpenDisplay`].
///
/// Cross-flashing (`Stock -> Rodie` or `Rodie -> Stock`) is unconditionally rejected.
pub const fn validate_ota_compatibility(
    target_family: FirmwareFamily,
    image_format: OtaImageFormat,
) -> Result<OtaCompatibilityPermit, OtaCompatibilityError> {
    let image_family = image_format.family();
    match (target_family, image_family) {
        (FirmwareFamily::Rodie, FirmwareFamily::Rodie)
        | (FirmwareFamily::StockOpenDisplay, FirmwareFamily::StockOpenDisplay) => {
            Ok(OtaCompatibilityPermit {
                target_family,
                image_format,
            })
        }
        (FirmwareFamily::Rodie, FirmwareFamily::StockOpenDisplay) => {
            Err(OtaCompatibilityError::StockImageForRodieDevice { image_format })
        }
        (FirmwareFamily::StockOpenDisplay, FirmwareFamily::Rodie) => {
            Err(OtaCompatibilityError::RodieImageForStockDevice { image_format })
        }
    }
}

/// Verifies that a Rodie OTA image's CPU architecture matches the requested [`OtaTarget`].
pub const fn validate_rodie_target_architecture(
    target: OtaTarget,
    image_format: OtaImageFormat,
) -> Result<(), OtaTargetArchitectureError> {
    match (target, image_format) {
        (OtaTarget::Nrf52840 | OtaTarget::Nrf54L15, OtaImageFormat::RodieNrfRawApp)
        | (
            OtaTarget::Esp32C3 | OtaTarget::Esp32S3 | OtaTarget::Esp32C6,
            OtaImageFormat::RodieEsp32App,
        ) => Ok(()),
        (
            OtaTarget::Nrf52840
            | OtaTarget::Nrf54L15
            | OtaTarget::Esp32C3
            | OtaTarget::Esp32S3
            | OtaTarget::Esp32C6,
            OtaImageFormat::RodieNrfRawApp
            | OtaImageFormat::RodieEsp32App
            | OtaImageFormat::StockMcuboot
            | OtaImageFormat::StockSilabsGbl
            | OtaImageFormat::StockNordicLegacyDfuZip
            | OtaImageFormat::StockEsp32App,
        ) => Err(OtaTargetArchitectureError::ArchitectureMismatch {
            target,
            image_format,
        }),
    }
}

/// Classifies a target device's [`FirmwareFamily`] from its decoded `CMD_FIRMWARE_VERSION`
/// (`0x0043`) reply.
pub fn classify_device_family_from_version(
    fw: &FirmwareVersion<'_>,
) -> Result<FirmwareFamily, FamilyDetectionError> {
    classify_device_family_from_commit(fw.commit)
}

/// Classifies a target device's [`FirmwareFamily`] from its `CMD_FIRMWARE_VERSION`
/// commit/build tag string.
///
/// Requires positive identification for both families:
/// - [`FirmwareFamily::Rodie`]: `"rodie"` or `"rodie-<tag>"` (case-insensitive).
/// - [`FirmwareFamily::StockOpenDisplay`]: `"opendisplay"` / `"opendisplay-<tag>"`
///   (case-insensitive), or a 7..=40 ASCII hex git commit SHA (optionally suffixed
///   with `"-dirty"`).
///
/// Fails closed with [`FamilyDetectionError::MissingVersionTag`] on empty/whitespace
/// tags or [`FamilyDetectionError::UnrecognizedVersionTag`] on ambiguous identifiers.
pub fn classify_device_family_from_commit(
    commit: &str,
) -> Result<FirmwareFamily, FamilyDetectionError> {
    let bytes = trim_ascii_whitespace(commit.as_bytes());
    if bytes.is_empty() {
        return Err(FamilyDetectionError::MissingVersionTag);
    }
    if is_rodie_identifier(bytes) {
        Ok(FirmwareFamily::Rodie)
    } else if is_stock_opendisplay_identifier(bytes) {
        Ok(FirmwareFamily::StockOpenDisplay)
    } else {
        Err(FamilyDetectionError::UnrecognizedVersionTag)
    }
}

/// Classifies raw (uncompressed) OTA image bytes into a strongly-typed [`OtaImageFormat`].
///
/// Fails closed on empty inputs, truncated headers, non-OTA containers (UF2, ELF),
/// and unrecognized/corrupt headers.
pub fn classify_ota_image(bytes: &[u8]) -> Result<OtaImageFormat, ImageClassificationError> {
    if bytes.is_empty() {
        return Err(ImageClassificationError::Empty);
    }

    if bytes.len() >= 4 {
        let magic4 = [bytes[0], bytes[1], bytes[2], bytes[3]];

        // 1. Official Stock MCUboot image (`0x96F3_B83D` LE).
        if magic4 == MCUBOOT_MAGIC_LE {
            if bytes.len() < MCUBOOT_HEADER_MIN_LEN {
                return Err(ImageClassificationError::TruncatedHeader);
            }
            let hdr_size = u16::from_le_bytes([bytes[8], bytes[9]]);
            if usize::from(hdr_size) < MCUBOOT_HEADER_MIN_LEN {
                return Err(ImageClassificationError::UnrecognizedFormat);
            }
            return Ok(OtaImageFormat::StockMcuboot);
        }

        // 2. Official Stock Silicon Labs Gecko Bootloader `.gbl` (`0x03A6_17EB` LE).
        if magic4 == SILABS_GBL_MAGIC_LE {
            if bytes.len() < SILABS_GBL_MIN_LEN {
                return Err(ImageClassificationError::TruncatedHeader);
            }
            return Ok(OtaImageFormat::StockSilabsGbl);
        }

        // 3. Official Stock Nordic Legacy DFU `.zip` (`PK\x03\x04`).
        if magic4 == PKZIP_LOCAL_HEADER_MAGIC {
            if bytes.len() < PKZIP_LOCAL_HEADER_MIN_LEN {
                return Err(ImageClassificationError::TruncatedHeader);
            }
            return Ok(OtaImageFormat::StockNordicLegacyDfuZip);
        }

        // 4. Explicit rejection of non-OTA container formats (UF2, ELF).
        if magic4 == ELF_MAGIC {
            return Err(ImageClassificationError::UnsupportedContainer);
        }
        if magic4 == UF2_MAGIC_START0_LE
            && bytes.len() >= 8
            && [bytes[4], bytes[5], bytes[6], bytes[7]] == UF2_MAGIC_START1_LE
        {
            return Err(ImageClassificationError::UnsupportedContainer);
        }
    }

    // 5. ESP-IDF application binary (`0xE9` header + `esp_app_desc_t` at 0x20).
    if bytes[0] == ESP32_IMAGE_HEADER_MAGIC {
        if bytes.len() < ESP_APP_DESC_MIN_IMAGE_LEN {
            return Err(ImageClassificationError::TruncatedHeader);
        }
        let seg_count = bytes[1];
        if seg_count == 0 || seg_count > ESP32_MAX_SEGMENTS {
            return Err(ImageClassificationError::UnrecognizedFormat);
        }
        let app_desc_magic = [
            bytes[ESP_APP_DESC_OFFSET],
            bytes[ESP_APP_DESC_OFFSET + 1],
            bytes[ESP_APP_DESC_OFFSET + 2],
            bytes[ESP_APP_DESC_OFFSET + 3],
        ];
        if app_desc_magic != ESP_APP_DESC_MAGIC_LE {
            return Err(ImageClassificationError::UnrecognizedFormat);
        }
        let raw_name = &bytes[ESP_APP_DESC_PROJECT_NAME_OFFSET
            ..ESP_APP_DESC_PROJECT_NAME_OFFSET + ESP_APP_DESC_PROJECT_NAME_LEN];
        let name = extract_cstr_ascii_printable(raw_name)
            .ok_or(ImageClassificationError::UnrecognizedFormat)?;
        if is_rodie_project_name(name) {
            return Ok(OtaImageFormat::RodieEsp32App);
        }
        if is_stock_opendisplay_project_name(name) {
            return Ok(OtaImageFormat::StockEsp32App);
        }
        return Err(ImageClassificationError::UnrecognizedFormat);
    }

    // 6. Rodie Cortex-M raw application binary (`embassy-boot`, nRF52840 / nRF54L15).
    // Requires BOTH a valid nRF Cortex-M vector table AND the positive Rodie `.rodata`
    // identity marker (`RODIE_NRF_IMAGE_MARKER`) after the 64-byte vector table so
    // generic/foreign Cortex-M binaries fail closed.
    if bytes.len() >= 8 {
        let initial_sp = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let reset_pc = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let valid_sp =
            initial_sp > NRF_SRAM_BASE && initial_sp <= NRF_SRAM_END && (initial_sp & 0x3) == 0;
        let valid_reset =
            (reset_pc & 0x1) == 1 && (NRF_APP_FLASH_MIN..NRF_APP_FLASH_MAX).contains(&reset_pc);
        if valid_sp && valid_reset {
            if bytes.len() < CORTEX_M_VECTOR_TABLE_MIN_LEN {
                return Err(ImageClassificationError::TruncatedHeader);
            }
            if contains_bytes(
                &bytes[CORTEX_M_VECTOR_TABLE_MIN_LEN..],
                RODIE_NRF_IMAGE_MARKER,
            ) {
                return Ok(OtaImageFormat::RodieNrfRawApp);
            }
            return Err(ImageClassificationError::UnrecognizedFormat);
        }
    }

    Err(ImageClassificationError::UnrecognizedFormat)
}

/// Returns `true` if `bytes` classifies as an official Stock OpenDisplay OTA image.
///
/// Intended for both host preflight checks and `#![no_std]` Rodie firmware receivers
/// enforcing strict stock-format rejection.
pub fn is_stock_ota_image(bytes: &[u8]) -> bool {
    match classify_ota_image(bytes) {
        Ok(fmt) => fmt.family() == FirmwareFamily::StockOpenDisplay,
        Err(_) => false,
    }
}

fn trim_ascii_whitespace(mut s: &[u8]) -> &[u8] {
    while let Some(&first) = s.first() {
        if first.is_ascii_whitespace() {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = s.last() {
        if last.is_ascii_whitespace() {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    s
}

fn eq_ascii_ignore_case(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if !a[i].eq_ignore_ascii_case(&b[i]) {
            return false;
        }
        i += 1;
    }
    true
}

fn starts_with_ascii_ignore_case(haystack: &[u8], prefix: &[u8]) -> bool {
    if haystack.len() < prefix.len() {
        return false;
    }
    eq_ascii_ignore_case(&haystack[..prefix.len()], prefix)
}

fn is_rodie_identifier(bytes: &[u8]) -> bool {
    eq_ascii_ignore_case(bytes, b"rodie")
        || (starts_with_ascii_ignore_case(bytes, b"rodie-") && bytes.len() > b"rodie-".len())
}

fn is_stock_opendisplay_project_name(bytes: &[u8]) -> bool {
    eq_ascii_ignore_case(bytes, b"opendisplay")
        || (starts_with_ascii_ignore_case(bytes, b"opendisplay-")
            && bytes.len() > b"opendisplay-".len())
}

fn is_stock_opendisplay_identifier(bytes: &[u8]) -> bool {
    if is_stock_opendisplay_project_name(bytes) {
        return true;
    }
    let sha = if bytes.len() > b"-dirty".len()
        && eq_ascii_ignore_case(&bytes[bytes.len() - b"-dirty".len()..], b"-dirty")
    {
        &bytes[..bytes.len() - b"-dirty".len()]
    } else {
        bytes
    };
    if sha.len() < 7 || sha.len() > 40 {
        return false;
    }
    let mut i = 0;
    while i < sha.len() {
        if !sha[i].is_ascii_hexdigit() {
            return false;
        }
        i += 1;
    }
    true
}

fn is_rodie_project_name(bytes: &[u8]) -> bool {
    is_rodie_identifier(bytes)
        || (starts_with_ascii_ignore_case(bytes, b"od-device-")
            && bytes.len() > b"od-device-".len())
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    let limit = haystack.len() - needle.len();
    let mut i = 0;
    while i <= limit {
        let mut j = 0;
        let mut matched = true;
        while j < needle.len() {
            if haystack[i + j] != needle[j] {
                matched = false;
                break;
            }
            j += 1;
        }
        if matched {
            return true;
        }
        i += 1;
    }
    false
}

fn extract_cstr_ascii_printable(field: &[u8]) -> Option<&[u8]> {
    let mut end = 0;
    while end < field.len() && field[end] != 0 {
        let b = field[end];
        if !(b.is_ascii_graphic() || b == b' ') {
            return None;
        }
        end += 1;
    }
    if end == 0 {
        return None;
    }
    Some(&field[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_rodie_nrf_image() -> [u8; RODIE_NRF_RAW_MIN_LEN] {
        let mut buf = [0u8; RODIE_NRF_RAW_MIN_LEN];
        buf[0..4].copy_from_slice(&0x2004_0000u32.to_le_bytes());
        buf[4..8].copy_from_slice(&0x0000_3101u32.to_le_bytes());
        buf[CORTEX_M_VECTOR_TABLE_MIN_LEN..RODIE_NRF_RAW_MIN_LEN]
            .copy_from_slice(RODIE_NRF_IMAGE_MARKER);
        buf
    }

    fn make_generic_cortex_m_image() -> [u8; RODIE_NRF_RAW_MIN_LEN] {
        let mut buf = [0u8; RODIE_NRF_RAW_MIN_LEN];
        buf[0..4].copy_from_slice(&0x2004_0000u32.to_le_bytes());
        buf[4..8].copy_from_slice(&0x0000_3101u32.to_le_bytes());
        buf
    }

    fn make_esp32_image(project_name: &[u8]) -> [u8; ESP_APP_DESC_MIN_IMAGE_LEN] {
        let mut buf = [0u8; ESP_APP_DESC_MIN_IMAGE_LEN];
        buf[0] = ESP32_IMAGE_HEADER_MAGIC;
        buf[1] = 3;
        buf[ESP_APP_DESC_OFFSET..ESP_APP_DESC_OFFSET + 4].copy_from_slice(&ESP_APP_DESC_MAGIC_LE);
        let n = project_name.len().min(ESP_APP_DESC_PROJECT_NAME_LEN - 1);
        buf[ESP_APP_DESC_PROJECT_NAME_OFFSET..ESP_APP_DESC_PROJECT_NAME_OFFSET + n]
            .copy_from_slice(&project_name[..n]);
        buf
    }

    fn make_mcuboot_image() -> [u8; MCUBOOT_HEADER_MIN_LEN] {
        let mut buf = [0u8; MCUBOOT_HEADER_MIN_LEN];
        buf[0..4].copy_from_slice(&MCUBOOT_MAGIC_LE);
        buf[8..10].copy_from_slice(&32u16.to_le_bytes());
        buf
    }

    fn make_gbl_image() -> [u8; SILABS_GBL_MIN_LEN] {
        let mut buf = [0u8; SILABS_GBL_MIN_LEN];
        buf[0..4].copy_from_slice(&SILABS_GBL_MAGIC_LE);
        buf
    }

    fn make_zip_image() -> [u8; PKZIP_LOCAL_HEADER_MIN_LEN] {
        let mut buf = [0u8; PKZIP_LOCAL_HEADER_MIN_LEN];
        buf[0..4].copy_from_slice(&PKZIP_LOCAL_HEADER_MAGIC);
        buf
    }

    #[test]
    fn classify_rodie_and_stock_images() {
        let nrf = make_rodie_nrf_image();
        assert_eq!(classify_ota_image(&nrf), Ok(OtaImageFormat::RodieNrfRawApp));
        assert!(!is_stock_ota_image(&nrf));

        // Generic Cortex-M vector table without positive Rodie marker must fail closed.
        let generic_cm = make_generic_cortex_m_image();
        assert_eq!(
            classify_ota_image(&generic_cm),
            Err(ImageClassificationError::UnrecognizedFormat)
        );
        assert_eq!(
            classify_ota_image(&generic_cm[..CORTEX_M_VECTOR_TABLE_MIN_LEN]),
            Err(ImageClassificationError::UnrecognizedFormat)
        );
        assert_eq!(
            classify_ota_image(&generic_cm[..16]),
            Err(ImageClassificationError::TruncatedHeader)
        );

        let rodie_esp = make_esp32_image(b"od-device-xteink-x4");
        assert_eq!(
            classify_ota_image(&rodie_esp),
            Ok(OtaImageFormat::RodieEsp32App)
        );
        assert!(!is_stock_ota_image(&rodie_esp));

        let rodie_esp_alt = make_esp32_image(b"rodie-esp32c3");
        assert_eq!(
            classify_ota_image(&rodie_esp_alt),
            Ok(OtaImageFormat::RodieEsp32App)
        );

        let stock_esp = make_esp32_image(b"OpenDisplay");
        assert_eq!(
            classify_ota_image(&stock_esp),
            Ok(OtaImageFormat::StockEsp32App)
        );
        assert!(is_stock_ota_image(&stock_esp));

        let stock_esp_tagged = make_esp32_image(b"OpenDisplay-esp32c3");
        assert_eq!(
            classify_ota_image(&stock_esp_tagged),
            Ok(OtaImageFormat::StockEsp32App)
        );

        // Foreign ESP-IDF binary lacking positive Rodie or OpenDisplay identity fails closed.
        let foreign_esp = make_esp32_image(b"esp-idf-blink");
        assert_eq!(
            classify_ota_image(&foreign_esp),
            Err(ImageClassificationError::UnrecognizedFormat)
        );

        let mcuboot = make_mcuboot_image();
        assert_eq!(
            classify_ota_image(&mcuboot),
            Ok(OtaImageFormat::StockMcuboot)
        );
        assert!(is_stock_ota_image(&mcuboot));

        let gbl = make_gbl_image();
        assert_eq!(classify_ota_image(&gbl), Ok(OtaImageFormat::StockSilabsGbl));
        assert!(is_stock_ota_image(&gbl));

        let zip = make_zip_image();
        assert_eq!(
            classify_ota_image(&zip),
            Ok(OtaImageFormat::StockNordicLegacyDfuZip)
        );
        assert!(is_stock_ota_image(&zip));
    }

    #[test]
    fn classify_rejects_empty_truncated_containers_and_corrupt_headers() {
        assert_eq!(
            classify_ota_image(&[]),
            Err(ImageClassificationError::Empty)
        );
        assert_eq!(
            classify_ota_image(&MCUBOOT_MAGIC_LE),
            Err(ImageClassificationError::TruncatedHeader)
        );
        assert_eq!(
            classify_ota_image(&SILABS_GBL_MAGIC_LE),
            Err(ImageClassificationError::TruncatedHeader)
        );
        assert_eq!(
            classify_ota_image(&PKZIP_LOCAL_HEADER_MAGIC),
            Err(ImageClassificationError::TruncatedHeader)
        );
        assert_eq!(
            classify_ota_image(&[ESP32_IMAGE_HEADER_MAGIC, 2, 0, 0]),
            Err(ImageClassificationError::TruncatedHeader)
        );

        let mut bad_mcuboot = make_mcuboot_image();
        bad_mcuboot[8..10].copy_from_slice(&16u16.to_le_bytes());
        assert_eq!(
            classify_ota_image(&bad_mcuboot),
            Err(ImageClassificationError::UnrecognizedFormat)
        );

        let mut uf2 = [0u8; 64];
        uf2[0..4].copy_from_slice(&UF2_MAGIC_START0_LE);
        uf2[4..8].copy_from_slice(&UF2_MAGIC_START1_LE);
        assert_eq!(
            classify_ota_image(&uf2),
            Err(ImageClassificationError::UnsupportedContainer)
        );

        let mut elf = [0u8; 64];
        elf[0..4].copy_from_slice(&ELF_MAGIC);
        assert_eq!(
            classify_ota_image(&elf),
            Err(ImageClassificationError::UnsupportedContainer)
        );

        let mut empty_esp_name = make_esp32_image(b"");
        empty_esp_name[ESP_APP_DESC_PROJECT_NAME_OFFSET] = 0;
        assert_eq!(
            classify_ota_image(&empty_esp_name),
            Err(ImageClassificationError::UnrecognizedFormat)
        );

        let garbage = [0xA5u8; 128];
        assert_eq!(
            classify_ota_image(&garbage),
            Err(ImageClassificationError::UnrecognizedFormat)
        );
    }

    #[test]
    fn classify_device_family_from_version_and_commit() {
        let rodie = FirmwareVersion {
            major: 0,
            minor: 1,
            patch: 0,
            commit: "rodie-0.1.0",
        };
        assert_eq!(
            classify_device_family_from_version(&rodie),
            Ok(FirmwareFamily::Rodie)
        );
        assert_eq!(
            classify_device_family_from_commit("RODIE-2026"),
            Ok(FirmwareFamily::Rodie)
        );
        assert_eq!(
            classify_device_family_from_commit("rodie"),
            Ok(FirmwareFamily::Rodie)
        );

        let stock = FirmwareVersion {
            major: 3,
            minor: 7,
            patch: 1,
            commit: "a1b2c3d4",
        };
        assert_eq!(
            classify_device_family_from_version(&stock),
            Ok(FirmwareFamily::StockOpenDisplay)
        );
        assert_eq!(
            classify_device_family_from_commit("deadbeef-dirty"),
            Ok(FirmwareFamily::StockOpenDisplay)
        );
        assert_eq!(
            classify_device_family_from_commit("OpenDisplay-3.7.1"),
            Ok(FirmwareFamily::StockOpenDisplay)
        );

        assert_eq!(
            classify_device_family_from_commit(""),
            Err(FamilyDetectionError::MissingVersionTag)
        );
        assert_eq!(
            classify_device_family_from_commit("   "),
            Err(FamilyDetectionError::MissingVersionTag)
        );

        // Ambiguous or unrecognized identifiers must fail closed rather than defaulting to Stock.
        for bad in [
            "unknown",
            "custom-fw",
            "v1.2.3",
            "1234",
            "rodie-",
            "opendisplay-",
            "deadbeef-custom",
            "0123456789abcdef0123456789abcdef012345678", // 41 hex chars (> 40)
        ] {
            assert_eq!(
                classify_device_family_from_commit(bad),
                Err(FamilyDetectionError::UnrecognizedVersionTag),
                "expected UnrecognizedVersionTag for {bad:?}"
            );
        }
    }

    #[test]
    fn compatibility_matrix_enforces_strict_family_isolation() {
        // Rodie -> Rodie OK
        let p1 = validate_ota_compatibility(FirmwareFamily::Rodie, OtaImageFormat::RodieNrfRawApp)
            .expect("Rodie nRF -> Rodie OK");
        assert_eq!(p1.channel(), OtaChannel::RodieUnified);

        let p2 = validate_ota_compatibility(FirmwareFamily::Rodie, OtaImageFormat::RodieEsp32App)
            .expect("Rodie ESP32 -> Rodie OK");
        assert_eq!(p2.channel(), OtaChannel::RodieUnified);

        // Stock -> Stock OK
        let p3 = validate_ota_compatibility(
            FirmwareFamily::StockOpenDisplay,
            OtaImageFormat::StockMcuboot,
        )
        .expect("Stock MCUboot -> Stock OK");
        assert_eq!(p3.channel(), OtaChannel::StockMcubootSmp);

        let p4 = validate_ota_compatibility(
            FirmwareFamily::StockOpenDisplay,
            OtaImageFormat::StockSilabsGbl,
        )
        .expect("Stock GBL -> Stock OK");
        assert_eq!(p4.channel(), OtaChannel::StockSilabsAppLoader);

        let p5 = validate_ota_compatibility(
            FirmwareFamily::StockOpenDisplay,
            OtaImageFormat::StockNordicLegacyDfuZip,
        )
        .expect("Stock ZIP -> Stock OK");
        assert_eq!(p5.channel(), OtaChannel::StockNordicLegacyDfu);

        let p6 = validate_ota_compatibility(
            FirmwareFamily::StockOpenDisplay,
            OtaImageFormat::StockEsp32App,
        )
        .expect("Stock ESP32 -> Stock OK");
        assert_eq!(p6.channel(), OtaChannel::StockEsp32Ota);

        // Stock -> Rodie REJECTED
        for fmt in [
            OtaImageFormat::StockMcuboot,
            OtaImageFormat::StockSilabsGbl,
            OtaImageFormat::StockNordicLegacyDfuZip,
            OtaImageFormat::StockEsp32App,
        ] {
            assert_eq!(
                validate_ota_compatibility(FirmwareFamily::Rodie, fmt),
                Err(OtaCompatibilityError::StockImageForRodieDevice { image_format: fmt })
            );
        }

        // Rodie -> Stock REJECTED
        for fmt in [
            OtaImageFormat::RodieNrfRawApp,
            OtaImageFormat::RodieEsp32App,
        ] {
            assert_eq!(
                validate_ota_compatibility(FirmwareFamily::StockOpenDisplay, fmt),
                Err(OtaCompatibilityError::RodieImageForStockDevice { image_format: fmt })
            );
        }
    }

    #[test]
    fn rodie_target_architecture_validation() {
        assert_eq!(
            validate_rodie_target_architecture(OtaTarget::Nrf52840, OtaImageFormat::RodieNrfRawApp),
            Ok(())
        );
        assert_eq!(
            validate_rodie_target_architecture(OtaTarget::Esp32C3, OtaImageFormat::RodieEsp32App),
            Ok(())
        );
        assert_eq!(
            validate_rodie_target_architecture(OtaTarget::Nrf52840, OtaImageFormat::RodieEsp32App),
            Err(OtaTargetArchitectureError::ArchitectureMismatch {
                target: OtaTarget::Nrf52840,
                image_format: OtaImageFormat::RodieEsp32App,
            })
        );
        assert_eq!(
            validate_rodie_target_architecture(OtaTarget::Esp32C3, OtaImageFormat::StockMcuboot),
            Err(OtaTargetArchitectureError::ArchitectureMismatch {
                target: OtaTarget::Esp32C3,
                image_format: OtaImageFormat::StockMcuboot,
            })
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn any_firmware_family() -> FirmwareFamily {
        if kani::any() {
            FirmwareFamily::Rodie
        } else {
            FirmwareFamily::StockOpenDisplay
        }
    }

    fn any_image_format() -> OtaImageFormat {
        let idx: u8 = kani::any();
        kani::assume(idx < 6);
        match idx {
            0 => OtaImageFormat::RodieNrfRawApp,
            1 => OtaImageFormat::RodieEsp32App,
            2 => OtaImageFormat::StockMcuboot,
            3 => OtaImageFormat::StockSilabsGbl,
            4 => OtaImageFormat::StockNordicLegacyDfuZip,
            _ => OtaImageFormat::StockEsp32App,
        }
    }

    /// Proves that `FirmwareFamily::Rodie` and `FirmwareFamily::StockOpenDisplay`
    /// can NEVER cross-flash under `validate_ota_compatibility`, and that stock
    /// binary magic headers (MCUboot `0x96F3B83D`, Silabs GBL `0x03A617EB`,
    /// Nordic Legacy DFU `PK\x03\x04`) can NEVER classify as Rodie or obtain a
    /// Rodie compatibility permit.
    #[kani::proof]
    fn proof_ota_family_isolation_never_cross_flashes() {
        let target_family = any_firmware_family();
        let image_format = any_image_format();
        let image_family = image_format.family();

        match validate_ota_compatibility(target_family, image_format) {
            Ok(permit) => {
                assert!(target_family == image_family);
                assert!(permit.target_family() == target_family);
                assert!(permit.image_format() == image_format);
                assert!(permit.channel().family() == target_family);
                kani::cover!(target_family == FirmwareFamily::Rodie);
                kani::cover!(target_family == FirmwareFamily::StockOpenDisplay);
            }
            Err(OtaCompatibilityError::StockImageForRodieDevice { image_format: got }) => {
                assert!(target_family == FirmwareFamily::Rodie);
                assert!(image_family == FirmwareFamily::StockOpenDisplay);
                assert!(got == image_format);
                kani::cover!(true);
            }
            Err(OtaCompatibilityError::RodieImageForStockDevice { image_format: got }) => {
                assert!(target_family == FirmwareFamily::StockOpenDisplay);
                assert!(image_family == FirmwareFamily::Rodie);
                assert!(got == image_format);
                kani::cover!(true);
            }
        }

        // Verify pinned stock magic headers never classify as Rodie and are always
        // rejected for Rodie targets.
        let mut mcuboot = [0u8; MCUBOOT_HEADER_MIN_LEN];
        mcuboot[0] = 0x3D;
        mcuboot[1] = 0xB8;
        mcuboot[2] = 0xF3;
        mcuboot[3] = 0x96;
        let hdr_lo: u8 = kani::any();
        let hdr_hi: u8 = kani::any();
        kani::assume(u16::from_le_bytes([hdr_lo, hdr_hi]) >= 32);
        mcuboot[8] = hdr_lo;
        mcuboot[9] = hdr_hi;
        let Ok(mcuboot_fmt) = classify_ota_image(&mcuboot) else {
            panic!("valid MCUboot header must classify");
        };
        assert!(mcuboot_fmt == OtaImageFormat::StockMcuboot);
        assert!(
            validate_ota_compatibility(FirmwareFamily::Rodie, mcuboot_fmt)
                == Err(OtaCompatibilityError::StockImageForRodieDevice {
                    image_format: OtaImageFormat::StockMcuboot,
                })
        );

        let mut gbl = [0u8; SILABS_GBL_MIN_LEN];
        gbl[0] = 0xEB;
        gbl[1] = 0x17;
        gbl[2] = 0xA6;
        gbl[3] = 0x03;
        let Ok(gbl_fmt) = classify_ota_image(&gbl) else {
            panic!("valid Silabs GBL header must classify");
        };
        assert!(gbl_fmt == OtaImageFormat::StockSilabsGbl);
        assert!(validate_ota_compatibility(FirmwareFamily::Rodie, gbl_fmt).is_err());

        let mut zip = [0u8; PKZIP_LOCAL_HEADER_MIN_LEN];
        zip[0] = 0x50;
        zip[1] = 0x4B;
        zip[2] = 0x03;
        zip[3] = 0x04;
        let Ok(zip_fmt) = classify_ota_image(&zip) else {
            panic!("valid PKZIP header must classify");
        };
        assert!(zip_fmt == OtaImageFormat::StockNordicLegacyDfuZip);
        assert!(validate_ota_compatibility(FirmwareFamily::Rodie, zip_fmt).is_err());

        // Verify valid Rodie Cortex-M header (vector table + positive Rodie marker)
        // never classifies as Stock and is always rejected for StockOpenDisplay targets,
        // while a generic Cortex-M vector table without the Rodie marker fails closed.
        let mut nrf = [0u8; RODIE_NRF_RAW_MIN_LEN];
        let sp: u32 = kani::any();
        kani::assume(sp > NRF_SRAM_BASE && sp <= NRF_SRAM_END && (sp & 0x3) == 0);
        let pc: u32 = kani::any();
        kani::assume((pc & 0x1) == 1 && pc >= NRF_APP_FLASH_MIN && pc < NRF_APP_FLASH_MAX);
        let sp_b = sp.to_le_bytes();
        let pc_b = pc.to_le_bytes();
        nrf[0] = sp_b[0];
        nrf[1] = sp_b[1];
        nrf[2] = sp_b[2];
        nrf[3] = sp_b[3];
        nrf[4] = pc_b[0];
        nrf[5] = pc_b[1];
        nrf[6] = pc_b[2];
        nrf[7] = pc_b[3];
        // Without positive Rodie marker: must fail closed as UnrecognizedFormat.
        assert!(classify_ota_image(&nrf) == Err(ImageClassificationError::UnrecognizedFormat));
        // With positive Rodie marker: classifies as RodieNrfRawApp.
        let mut m = 0;
        while m < RODIE_NRF_IMAGE_MARKER.len() {
            nrf[CORTEX_M_VECTOR_TABLE_MIN_LEN + m] = RODIE_NRF_IMAGE_MARKER[m];
            m += 1;
        }
        let Ok(nrf_fmt) = classify_ota_image(&nrf) else {
            panic!("valid Rodie nRF header must classify");
        };
        assert!(nrf_fmt == OtaImageFormat::RodieNrfRawApp);
        assert!(
            validate_ota_compatibility(FirmwareFamily::StockOpenDisplay, nrf_fmt)
                == Err(OtaCompatibilityError::RodieImageForStockDevice {
                    image_format: OtaImageFormat::RodieNrfRawApp,
                })
        );

        // Verify ESP-IDF `0xE9` + `esp_app_desc_t` (`0xABCD5432`) separation:
        // Stock project_name -> StockEsp32App (rejected on Rodie);
        // Rodie project_name (`od-device-*` / `rodie-*`) -> RodieEsp32App (rejected on Stock);
        // bad seg_count / bad app_desc magic / empty project_name -> UnrecognizedFormat.
        let mut esp_stock = [0u8; ESP_APP_DESC_MIN_IMAGE_LEN];
        esp_stock[0] = 0xE9;
        let seg: u8 = kani::any();
        kani::assume(seg >= 1 && seg <= ESP32_MAX_SEGMENTS);
        esp_stock[1] = seg;
        esp_stock[ESP_APP_DESC_OFFSET] = 0x32;
        esp_stock[ESP_APP_DESC_OFFSET + 1] = 0x54;
        esp_stock[ESP_APP_DESC_OFFSET + 2] = 0xCD;
        esp_stock[ESP_APP_DESC_OFFSET + 3] = 0xAB;
        let stock_name = b"OpenDisplay";
        let mut i = 0;
        while i < stock_name.len() {
            esp_stock[ESP_APP_DESC_PROJECT_NAME_OFFSET + i] = stock_name[i];
            i += 1;
        }
        let Ok(esp_stock_fmt) = classify_ota_image(&esp_stock) else {
            panic!("valid Stock ESP32 header must classify");
        };
        assert!(esp_stock_fmt == OtaImageFormat::StockEsp32App);
        assert!(
            validate_ota_compatibility(FirmwareFamily::Rodie, esp_stock_fmt)
                == Err(OtaCompatibilityError::StockImageForRodieDevice {
                    image_format: OtaImageFormat::StockEsp32App,
                })
        );

        let mut esp_rodie = [0u8; ESP_APP_DESC_MIN_IMAGE_LEN];
        esp_rodie[0] = 0xE9;
        esp_rodie[1] = seg;
        esp_rodie[ESP_APP_DESC_OFFSET] = 0x32;
        esp_rodie[ESP_APP_DESC_OFFSET + 1] = 0x54;
        esp_rodie[ESP_APP_DESC_OFFSET + 2] = 0xCD;
        esp_rodie[ESP_APP_DESC_OFFSET + 3] = 0xAB;
        let use_od_prefix: bool = kani::any();
        let rodie_name: &[u8] = if use_od_prefix {
            b"od-device-x4"
        } else {
            b"rodie-esp32"
        };
        let mut j = 0;
        while j < rodie_name.len() {
            esp_rodie[ESP_APP_DESC_PROJECT_NAME_OFFSET + j] = rodie_name[j];
            j += 1;
        }
        let Ok(esp_rodie_fmt) = classify_ota_image(&esp_rodie) else {
            panic!("valid Rodie ESP32 header must classify");
        };
        assert!(esp_rodie_fmt == OtaImageFormat::RodieEsp32App);
        assert!(
            validate_ota_compatibility(FirmwareFamily::StockOpenDisplay, esp_rodie_fmt)
                == Err(OtaCompatibilityError::RodieImageForStockDevice {
                    image_format: OtaImageFormat::RodieEsp32App,
                })
        );
        kani::cover!(use_od_prefix);
        kani::cover!(!use_od_prefix);

        // Corrupt ESP32 variants fail closed.
        let mut esp_bad_seg = esp_stock;
        let bad_seg: u8 = kani::any();
        kani::assume(bad_seg == 0 || bad_seg > ESP32_MAX_SEGMENTS);
        esp_bad_seg[1] = bad_seg;
        assert!(
            classify_ota_image(&esp_bad_seg) == Err(ImageClassificationError::UnrecognizedFormat)
        );

        let mut esp_bad_magic = esp_stock;
        let bad_m0: u8 = kani::any();
        kani::assume(bad_m0 != 0x32);
        esp_bad_magic[ESP_APP_DESC_OFFSET] = bad_m0;
        assert!(
            classify_ota_image(&esp_bad_magic) == Err(ImageClassificationError::UnrecognizedFormat)
        );

        let mut esp_empty_name = esp_stock;
        esp_empty_name[ESP_APP_DESC_PROJECT_NAME_OFFSET] = 0;
        assert!(
            classify_ota_image(&esp_empty_name)
                == Err(ImageClassificationError::UnrecognizedFormat)
        );

        // Exhaustive Rodie silicon-target architecture isolation check.
        let target_wire: u8 = kani::any();
        kani::assume(target_wire >= 1 && target_wire <= 5);
        let Some(target) = OtaTarget::from_wire(target_wire) else {
            panic!("1..=5 must decode to OtaTarget");
        };
        let expected_arch_ok = match (target, image_format) {
            (OtaTarget::Nrf52840 | OtaTarget::Nrf54L15, OtaImageFormat::RodieNrfRawApp)
            | (
                OtaTarget::Esp32C3 | OtaTarget::Esp32S3 | OtaTarget::Esp32C6,
                OtaImageFormat::RodieEsp32App,
            ) => true,
            _ => false,
        };
        assert!(
            validate_rodie_target_architecture(target, image_format).is_ok() == expected_arch_ok
        );
        kani::cover!(expected_arch_ok);
        kani::cover!(!expected_arch_ok);

        // Empty input always fails closed.
        assert!(classify_ota_image(&[]) == Err(ImageClassificationError::Empty));
    }
}
