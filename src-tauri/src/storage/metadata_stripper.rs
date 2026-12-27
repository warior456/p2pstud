// src-tauri/src/storage/metadata_stripper.rs
// Lossless container-level privacy metadata stripping for JPEG, PNG, and WebP using `img-parts`
// and `crc32fast`.
//
// Orientation note: This module operates strictly at the container level without decoding or
// re-encoding pixel data. For JPEG payloads, the entire `APP1` EXIF segment (including any EXIF
// Orientation tag) is stripped to prevent GPS/camera/serial metadata leakage; automatic pixel
// rotation / orientation normalization is intentionally out of scope.

use std::path::Path;

use bytes::{Bytes, BytesMut};
use img_parts::jpeg::{markers, Jpeg, JpegSegment};
use img_parts::png::{Png, PngChunk};
use img_parts::riff::RiffContent;
use img_parts::webp::{WebP, CHUNK_EXIF, CHUNK_VP8X, CHUNK_XMP};

/// Minimum number of leading bytes required to reliably detect all supported strippable image
/// formats (JPEG = 2, PNG = 8, WebP = 12).
pub const IMAGE_MAGIC_HEADER_LEN: usize = 12;

/// Maximum payload size (100 MB) that may be buffered in memory for strict image metadata stripping.
pub const MAX_STRIPPABLE_IMAGE_BYTES: u64 = 100 * 1024 * 1024;

/// JPEG `APP2` ICC profile header prefix (`ICC_PROFILE\0`).
const JPEG_ICC_PROFILE_PREFIX: &[u8] = b"ICC_PROFILE\0";

/// JPEG `APP14` Adobe color transform header prefix (`Adobe\0`, matching Adobe version 100/101
/// `0x0064`/`0x0065` as well as NUL-terminated Adobe markers).
const JPEG_ADOBE_APP14_PREFIX: &[u8] = b"Adobe\0";

/// VP8X flags bitmask for EXIF (`0x08`) and XMP (`0x04`) metadata chunks.
const WEBP_VP8X_METADATA_FLAGS_MASK: u8 = 0x08 | 0x04;

/// Detect if `data` starts with JPEG (`FF D8`), PNG (`89 50 4E 47 0D 0A 1A 0A`), or WebP (`RIFF....WEBP`) magic bytes.
pub fn is_strippable_image_magic(data: &[u8]) -> bool {
    let is_jpeg = data.len() >= 2 && data[0] == 0xFF && data[1] == 0xD8;
    let is_png = data.len() >= 8 && &data[0..8] == b"\x89PNG\r\n\x1a\n";
    let is_webp =
        data.len() >= IMAGE_MAGIC_HEADER_LEN && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP";
    is_jpeg || is_png || is_webp
}

/// Strictly strip privacy-sensitive metadata from JPEG, PNG, and WebP payloads, dispatched by magic bytes
/// rather than file extension (AUDIT-17, AUDIT-58).
/// Returns `Err` if the payload has JPEG/PNG/WebP magic bytes but is malformed, truncated, or fails
/// PNG CRC-32 verification, preventing silent fail-open metadata leaks. Other payloads are returned unchanged.
pub fn strip_metadata_strict(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() >= 2 && data[0] == 0xFF && data[1] == 0xD8 {
        strip_jpeg_metadata(data)
            .ok_or_else(|| "Malformed or truncated JPEG image could not be safely stripped of EXIF metadata".to_string())
    } else if data.len() >= 8 && &data[0..8] == b"\x89PNG\r\n\x1a\n" {
        strip_png_metadata(data)
            .ok_or_else(|| "Malformed or truncated PNG image could not be safely stripped of metadata".to_string())
    } else if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        strip_webp_metadata(data)
            .ok_or_else(|| "Malformed or truncated WebP image could not be safely stripped of EXIF/XMP metadata".to_string())
    } else {
        Ok(data.to_vec())
    }
}

/// Strip privacy-sensitive metadata (GPS, camera serial, author, software, timestamps)
/// from JPEG, PNG, and WebP payloads while preserving pixel data and color profiles losslessly.
/// Dispatches by magic bytes first (AUDIT-17, AUDIT-58, F-07) and fails closed (`Err`)
/// on malformed, truncated, or CRC-corrupted image payloads so raw EXIF/GPS metadata can never leak.
pub fn strip_metadata_if_image(_file_name_or_path: &Path, data: &[u8]) -> Result<Vec<u8>, String> {
    strip_metadata_strict(data)
}

/// Return `true` if a JPEG marker segment should be preserved.
///
/// Keeps `APP0` (`JFIF`), `APP2` segments carrying `ICC_PROFILE\0`, `APP14` segments carrying
/// `Adobe\0`, and all structural/coding markers (`SOF*`, `DHT`, `DQT`, `DRI`, `DNL`, `SOS`, etc.).
/// Strips all other `APP1..=APP15` segments (EXIF, XMP, IPTC, MPF, etc.) and all `COM` segments.
fn should_keep_jpeg_segment(marker: u8, contents: &[u8]) -> bool {
    if marker == markers::COM {
        return false;
    }
    if (markers::APP1..=markers::APP15).contains(&marker) {
        if marker == markers::APP2 && contents.starts_with(JPEG_ICC_PROFILE_PREFIX) {
            return true;
        }
        if marker == markers::APP14
            && contents.starts_with(JPEG_ADOBE_APP14_PREFIX)
            && contents.len() == 12
        {
            return true;
        }
        return false;
    }
    true
}

/// Sanitize the raw byte stream following the first JPEG `SOS` header.
///
/// `img-parts` stops segment parsing at the first `SOS` and stores everything after the first
/// `SOS` header verbatim in `JpegSegment::entropy`, including subsequent progressive scans,
/// inter-scan `COM`/`APPn` metadata, the `EOI` marker, and any trailing post-`EOI` bytes
/// (such as Motion Photo / XMP trailers). This helper scans entropy-coded segments, strips any
/// inter-scan metadata rejected by [`should_keep_jpeg_segment`], truncates everything after
/// `EOI` (`0xFF 0xD9`), and returns `None` if the stream is truncated or lacks `EOI`.
fn sanitize_jpeg_post_sos(entropy: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(entropy.len());
    let mut i = 0usize;
    let mut in_entropy_scan = true;

    while i < entropy.len() {
        if in_entropy_scan {
            let ecs_start = i;
            let mut found_next_marker = false;
            while i < entropy.len() {
                if entropy[i] == 0xFF {
                    let mut next = i + 1;
                    while next < entropy.len() && entropy[next] == 0xFF {
                        next += 1;
                    }
                    if next >= entropy.len() {
                        return None;
                    }
                    let code = entropy[next];
                    if code == 0x00 || (0xD0..=0xD7).contains(&code) {
                        // Byte-stuffed 0xFF or RST0..RST7 restart marker: stay in entropy data.
                        i = next + 1;
                        continue;
                    }
                    // Found real marker at `next - 1` (0xFF, code).
                    out.extend_from_slice(&entropy[ecs_start..i]);
                    i = next - 1;
                    found_next_marker = true;
                    break;
                }
                i += 1;
            }
            if !found_next_marker {
                return None; // Truncated scan without EOI
            }
            in_entropy_scan = false;
            continue;
        }

        // Between scans: expect a 0xFF marker prefix.
        if entropy[i] != 0xFF {
            return None;
        }
        while i + 1 < entropy.len() && entropy[i + 1] == 0xFF {
            i += 1;
        }
        if i + 1 >= entropy.len() {
            return None;
        }

        let marker = entropy[i + 1];

        // Standalone markers (no length field).
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            out.extend_from_slice(&entropy[i..i + 2]);
            i += 2;
            continue;
        }

        // EOI (End of Image): emit EOI and drop any trailing post-EOI bytes.
        if marker == markers::EOI {
            out.extend_from_slice(&entropy[i..i + 2]);
            return Some(out);
        }

        // Segment with 2-byte big-endian length (includes the 2 length bytes).
        if i + 4 > entropy.len() {
            return None;
        }
        let seg_len = u16::from_be_bytes([entropy[i + 2], entropy[i + 3]]) as usize;
        if seg_len < 2 || i + 2 + seg_len > entropy.len() {
            return None;
        }

        if marker == markers::SOS {
            out.extend_from_slice(&entropy[i..i + 2 + seg_len]);
            i += 2 + seg_len;
            in_entropy_scan = true;
            continue;
        }

        let payload = &entropy[i + 4..i + 2 + seg_len];
        if should_keep_jpeg_segment(marker, payload) {
            out.extend_from_slice(&entropy[i..i + 2 + seg_len]);
        }
        i += 2 + seg_len;
    }

    // Valid JPEG must terminate with EOI (0xFF 0xD9).
    None
}

/// Strip privacy-sensitive metadata from a JPEG stream using `img-parts`.
///
/// Preserves `SOI`, `APP0` (`JFIF`), `APP2` (`ICC_PROFILE\0`), `APP14` (`Adobe\0`), and all
/// structural/coding segments (`SOF*`, `DHT`, `DQT`, `DRI`, `DNL`, `SOS`, scan data, `EOI`).
/// Strips all other `APP1..=APP15` segments (including `APP1` EXIF, XMP, IPTC, and non-ICC `APP2`),
/// all `COM` segments, inter-scan metadata, and trailing bytes after `EOI`.
///
/// Because `APP1` EXIF is removed completely at the container level, any EXIF Orientation tag is
/// also stripped; automatic pixel rotation is out of scope for this lossless stripper.
/// Returns `None` if the input is not a valid JPEG, is truncated, or lacks `EOI`.
pub fn strip_jpeg_metadata(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }

    let mut jpeg = Jpeg::from_bytes(Bytes::copy_from_slice(data)).ok()?;

    jpeg.segments_mut()
        .retain(|segment| should_keep_jpeg_segment(segment.marker(), segment.contents()));

    // `img-parts` packs everything after the first SOS header into the SOS segment's entropy
    // buffer, so sanitize that tail to strip inter-scan metadata, truncate post-EOI bytes,
    // and enforce presence of EOI.
    if let Some(last) = jpeg.segments_mut().last_mut() {
        if last.marker() == markers::SOS {
            let encoded_sos = last.clone().encoder().bytes();
            let entropy_offset = 4usize.checked_add(last.contents().len())?;
            let raw_entropy = encoded_sos.get(entropy_offset..)?;
            let sanitized_entropy = sanitize_jpeg_post_sos(raw_entropy)?;
            *last = JpegSegment::new_with_entropy(
                markers::SOS,
                last.contents().clone(),
                Bytes::from(sanitized_entropy),
            );
        }
    }

    let mut out = Vec::with_capacity(data.len());
    jpeg.encoder().write_to(&mut out).ok()?;
    Some(out)
}

/// Strip ancillary privacy-sensitive chunks (`eXIf`, `tEXt`, `zTXt`, `iTXt`, `tIME`) from a PNG
/// using `img-parts` with `crc32fast` CRC-32 validation.
///
/// Every chunk's CRC-32 checksum (over chunk type + payload) is verified via `crc32fast` during
/// parsing; any checksum mismatch, truncation, or missing `IEND` chunk fails closed (`None`).
/// Preserves critical and color-management chunks (`IHDR`, `iCCP`, `sRGB`, `gAMA`, `cHRM`,
/// `PLTE`, `tRNS`, `IDAT`, `IEND`, etc.) and drops trailing bytes after `IEND`.
pub fn strip_png_metadata(data: &[u8]) -> Option<Vec<u8>> {
    let mut png = Png::from_bytes(Bytes::copy_from_slice(data)).ok()?;

    // `img-parts` stops parsing upon encountering `IEND`, so the last chunk must be `IEND`.
    if png.chunks().last().map(PngChunk::kind) != Some(*b"IEND") {
        return None;
    }

    png.chunks_mut().retain(|chunk| {
        !matches!(
            &chunk.kind(),
            b"eXIf" | b"tEXt" | b"zTXt" | b"iTXt" | b"tIME"
        )
    });

    let mut out = Vec::with_capacity(data.len());
    png.encoder().write_to(&mut out).ok()?;
    Some(out)
}

/// Strip `EXIF` and `XMP ` RIFF chunks from a WebP container using `img-parts` and clear
/// `VP8X` EXIF (`0x08`) and XMP (`0x04`) header flags while preserving `ICCP` color profiles
/// (AUDIT-58). Returns `None` if the WebP container is malformed or truncated.
pub fn strip_webp_metadata(data: &[u8]) -> Option<Vec<u8>> {
    let mut webp = WebP::from_bytes(Bytes::copy_from_slice(data)).ok()?;

    webp.remove_chunks_by_id(CHUNK_EXIF);
    webp.remove_chunks_by_id(CHUNK_XMP);

    for chunk in webp.chunks_mut() {
        if chunk.id() == CHUNK_VP8X {
            if let RiffContent::Data(vp8x_data) = chunk.content_mut() {
                if vp8x_data.len() < 10 {
                    return None;
                }
                let mut updated = BytesMut::from(&vp8x_data[..]);
                updated[0] &= !WEBP_VP8X_METADATA_FLAGS_MASK;
                *vp8x_data = updated.freeze();
            } else {
                return None;
            }
        }
    }

    let mut out = Vec::with_capacity(data.len());
    webp.encoder().write_to(&mut out).ok()?;
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_jpeg_segment(marker: u8, payload: &[u8]) -> Vec<u8> {
        let mut seg = Vec::with_capacity(4 + payload.len());
        seg.extend_from_slice(&[0xFF, marker]);
        seg.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        seg.extend_from_slice(payload);
        seg
    }

    fn make_png_chunk(ctype: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut hasher = crc32fast::Hasher::new();
        hasher.update(ctype);
        hasher.update(payload);
        let crc = hasher.finalize();

        let mut c = Vec::with_capacity(12 + payload.len());
        c.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        c.extend_from_slice(ctype);
        c.extend_from_slice(payload);
        c.extend_from_slice(&crc.to_be_bytes());
        c
    }

    #[test]
    fn test_strip_jpeg_exif_and_com_preserves_image_data() {
        let mut jpeg = Vec::new();
        // SOI
        jpeg.extend_from_slice(&[0xFF, 0xD8]);
        // APP0 (JFIF) - should be kept
        jpeg.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x06, b'J', b'F', b'I', b'F']);
        // APP1 (EXIF with GPS) - should be stripped
        jpeg.extend_from_slice(&[0xFF, 0xE1, 0x00, 0x08, b'E', b'x', b'i', b'f', 0x00, 0x00]);
        // COM (Comment) - should be stripped
        jpeg.extend_from_slice(&[0xFF, 0xFE, 0x00, 0x06, b'u', b's', b'e', b'r']);
        // SOS + dummy scan + EOI - should be kept verbatim
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x04, 0x01, 0x00, 0xAA, 0xBB, 0xFF, 0xD9]);

        let stripped = strip_metadata_if_image(Path::new("lecture_board.jpg"), &jpeg).unwrap();
        assert!(stripped.len() < jpeg.len());
        // Must still start with SOI and contain APP0 + SOS
        assert_eq!(&stripped[0..2], &[0xFF, 0xD8]);
        assert!(stripped.windows(4).any(|w| w == b"JFIF"));
        assert!(!stripped.windows(4).any(|w| w == b"Exif"));
        assert!(!stripped.windows(4).any(|w| w == b"user"));
        assert!(stripped.ends_with(&[0xAA, 0xBB, 0xFF, 0xD9]));
    }

    #[test]
    fn test_strip_jpeg_preserves_color_profiles_and_strips_sensitive_app_segments() {
        let mut jpeg = Vec::new();
        jpeg.extend_from_slice(&[0xFF, 0xD8]); // SOI
        // APP0 (JFIF) - kept
        jpeg.extend_from_slice(&make_jpeg_segment(markers::APP0, b"JFIF\0\x01\x01"));
        // APP1 (EXIF with orientation/GPS) - stripped
        jpeg.extend_from_slice(&make_jpeg_segment(markers::APP1, b"Exif\0\0GPS_TAG_DATA"));
        // APP1 (XMP) - stripped
        jpeg.extend_from_slice(&make_jpeg_segment(
            markers::APP1,
            b"http://ns.adobe.com/xap/1.0/\0<x:xmpmeta>SECRET_XMP</x:xmpmeta>",
        ));
        // APP2 (ICC_PROFILE\0) - kept
        jpeg.extend_from_slice(&make_jpeg_segment(
            markers::APP2,
            b"ICC_PROFILE\0\x01\x01DISPLAY_P3_ICC",
        ));
        // APP2 (non-ICC, e.g. MPF\0) - stripped
        jpeg.extend_from_slice(&make_jpeg_segment(markers::APP2, b"MPF\0NON_ICC_APP2"));
        // APP13 (IPTC / Photoshop) - stripped
        jpeg.extend_from_slice(&make_jpeg_segment(
            markers::APP13,
            b"Photoshop 3.0\0IPTC_AUTHOR",
        ));
        // APP14 (Adobe\0 color transform, version 100 = 0x0064) - kept
        jpeg.extend_from_slice(&make_jpeg_segment(
            markers::APP14,
            b"Adobe\0\x64\x00\x00\x00\x00\x02",
        ));
        // APP14 (non-Adobe payload) - stripped
        jpeg.extend_from_slice(&make_jpeg_segment(markers::APP14, b"OTHER_APP14_TAG"));
        // COM - stripped
        jpeg.extend_from_slice(&make_jpeg_segment(markers::COM, b"CAMERA_COMMENT"));
        // SOS + scan + EOI
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x04, 0x01, 0x00, 0x11, 0x22, 0xFF, 0xD9]);
        // Trailing post-EOI payload - stripped
        jpeg.extend_from_slice(b"MOTION_PHOTO_TRAILING");

        let stripped = strip_metadata_strict(&jpeg).expect("valid jpeg with color profiles");
        assert!(stripped.windows(4).any(|w| w == b"JFIF"));
        assert!(stripped.windows(14).any(|w| w == b"DISPLAY_P3_ICC"));
        assert!(stripped.windows(6).any(|w| w == b"Adobe\0"));

        assert!(!stripped.windows(12).any(|w| w == b"GPS_TAG_DATA"));
        assert!(!stripped.windows(10).any(|w| w == b"SECRET_XMP"));
        assert!(!stripped.windows(12).any(|w| w == b"NON_ICC_APP2"));
        assert!(!stripped.windows(11).any(|w| w == b"IPTC_AUTHOR"));
        assert!(!stripped.windows(15).any(|w| w == b"OTHER_APP14_TAG"));
        assert!(!stripped.windows(14).any(|w| w == b"CAMERA_COMMENT"));
        assert!(!stripped.windows(21).any(|w| w == b"MOTION_PHOTO_TRAILING"));
        assert!(stripped.ends_with(&[0x11, 0x22, 0xFF, 0xD9]));
    }

    #[test]
    fn test_strip_jpeg_truncated_scan_without_eoi_fails_closed() {
        let truncated_scan = vec![0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x04, 0x01, 0x00, 0xAA, 0xBB];
        assert!(strip_metadata_strict(&truncated_scan).is_err());

        // Truncated header-only JPEG with neither SOS nor EOI must also fail closed.
        let truncated_header = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x01, 0x02];
        assert!(strip_metadata_strict(&truncated_header).is_err());

        // Oversized APP14 ("Adobe\0" + smuggled trailing bytes beyond 12-byte spec) must be stripped.
        let mut smuggled_app14 = Vec::new();
        smuggled_app14.extend_from_slice(&[0xFF, 0xD8]);
        smuggled_app14.extend_from_slice(&make_jpeg_segment(
            markers::APP14,
            b"Adobe\0\x64\x00\x00\x00\x00\x02SMUGGLED_SECRET",
        ));
        smuggled_app14.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x04, 0x01, 0x00, 0x11, 0x22, 0xFF, 0xD9]);
        let stripped = strip_metadata_strict(&smuggled_app14).unwrap();
        assert!(!stripped.windows(15).any(|w| w == b"SMUGGLED_SECRET"));
    }

    #[test]
    fn test_strip_png_exif_and_text_chunks_preserves_idat() {
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&make_png_chunk(b"IHDR", &[1, 2, 3, 4]));
        png.extend_from_slice(&make_png_chunk(b"iCCP", b"sRGB\0\x00ICC_DATA"));
        png.extend_from_slice(&make_png_chunk(b"sRGB", &[0]));
        png.extend_from_slice(&make_png_chunk(b"gAMA", &45455u32.to_be_bytes()));
        png.extend_from_slice(&make_png_chunk(b"cHRM", &[0; 32]));
        png.extend_from_slice(&make_png_chunk(b"tEXt", b"Author\0StudentName"));
        png.extend_from_slice(&make_png_chunk(b"zTXt", b"Comment\0\x00ZLIBTEXT"));
        png.extend_from_slice(&make_png_chunk(b"eXIf", b"GPSCoordsHere"));
        png.extend_from_slice(&make_png_chunk(b"iTXt", b"XML:com.adobe.xmp"));
        png.extend_from_slice(&make_png_chunk(b"tIME", &[0x07, 0xEA, 1, 1, 0, 0, 0]));
        png.extend_from_slice(&make_png_chunk(b"IDAT", b"PIXELDATA"));
        png.extend_from_slice(&make_png_chunk(b"IEND", b""));

        let stripped = strip_metadata_if_image(Path::new("diagram.png"), &png).unwrap();
        assert!(stripped.windows(4).any(|w| w == b"IHDR"));
        assert!(stripped.windows(4).any(|w| w == b"iCCP"));
        assert!(stripped.windows(8).any(|w| w == b"ICC_DATA"));
        assert!(stripped.windows(4).any(|w| w == b"sRGB"));
        assert!(stripped.windows(4).any(|w| w == b"gAMA"));
        assert!(stripped.windows(4).any(|w| w == b"cHRM"));
        assert!(stripped.windows(9).any(|w| w == b"PIXELDATA"));
        assert!(stripped.windows(4).any(|w| w == b"IEND"));
        assert!(!stripped.windows(11).any(|w| w == b"StudentName"));
        assert!(!stripped.windows(8).any(|w| w == b"ZLIBTEXT"));
        assert!(!stripped.windows(13).any(|w| w == b"GPSCoordsHere"));
        assert!(!stripped.windows(4).any(|w| w == b"iTXt"));
        assert!(!stripped.windows(4).any(|w| w == b"tIME"));
    }

    #[test]
    fn test_strip_png_corrupted_crc_and_missing_iend_fail_closed() {
        // 1. Corrupted CRC on IDAT chunk must return Err.
        let mut bad_crc_png = Vec::new();
        bad_crc_png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        bad_crc_png.extend_from_slice(&make_png_chunk(b"IHDR", &[1, 2, 3, 4]));
        let mut corrupted_idat = make_png_chunk(b"IDAT", b"PIXELDATA");
        let last = corrupted_idat.len() - 1;
        corrupted_idat[last] ^= 0xFF;
        bad_crc_png.extend_from_slice(&corrupted_idat);
        bad_crc_png.extend_from_slice(&make_png_chunk(b"IEND", b""));
        assert!(strip_metadata_strict(&bad_crc_png).is_err());

        // 2. Missing IEND chunk must return Err.
        let mut missing_iend_png = Vec::new();
        missing_iend_png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        missing_iend_png.extend_from_slice(&make_png_chunk(b"IHDR", &[1, 2, 3, 4]));
        missing_iend_png.extend_from_slice(&make_png_chunk(b"IDAT", b"PIXELDATA"));
        assert!(strip_metadata_strict(&missing_iend_png).is_err());
    }

    #[test]
    fn test_malformed_image_fails_closed_and_non_image_returns_original() {
        let malformed = vec![0xFF, 0xD8, 0xFF, 0xE1, 0x00, 0xFF]; // truncated length
        // F-07 + AUDIT-17: both helpers must fail closed on malformed JPEG/PNG/WebP
        assert!(strip_metadata_if_image(Path::new("broken.jpg"), &malformed).is_err());
        assert!(strip_metadata_strict(&malformed).is_err());

        let pdf = b"%PDF-1.7\n";
        assert_eq!(strip_metadata_if_image(Path::new("notes.pdf"), pdf).unwrap(), pdf);
        assert_eq!(strip_metadata_strict(pdf).unwrap(), pdf);
    }

    #[test]
    fn audit_17_magic_byte_dispatch_multiscan_and_post_eoi_truncation() {
        // Multi-scan progressive JPEG with inter-scan COM + APP1 and trailing Motion Photo XMP after EOI
        let mut jpeg = Vec::new();
        jpeg.extend_from_slice(&[0xFF, 0xD8]); // SOI
        jpeg.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x06, b'J', b'F', b'I', b'F']); // APP0 kept
        // First scan (SOS + byte-stuffed 0xFF 0x00 + RST0 0xFF 0xD0)
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x04, 0x01, 0x00, 0xAA, 0xFF, 0x00, 0xFF, 0xD0, 0xBB]);
        // Inter-scan COM & APP1 (must be stripped!)
        jpeg.extend_from_slice(&[0xFF, 0xFE, 0x00, 0x08, b'S', b'E', b'C', b'R', b'E', b'T']);
        jpeg.extend_from_slice(&[0xFF, 0xE1, 0x00, 0x08, b'G', b'P', b'S', b'1', b'2', b'3']);
        // Second scan + EOI
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x04, 0x01, 0x00, 0xCC, 0xDD, 0xFF, 0xD9]);
        // Trailing post-EOI XMP / Motion Photo payload (must be truncated!)
        jpeg.extend_from_slice(b"TRAILING_XMP_GPS_PAYLOAD");

        // Renamed to .bin — magic-byte dispatch must still strip it
        let stripped = strip_metadata_strict(&jpeg).expect("valid multi-scan jpeg");
        assert!(stripped.windows(4).any(|w| w == b"JFIF"));
        assert!(!stripped.windows(6).any(|w| w == b"SECRET"));
        assert!(!stripped.windows(6).any(|w| w == b"GPS123"));
        assert!(!stripped.windows(8).any(|w| w == b"TRAILING"));
        assert!(stripped.ends_with(&[0xCC, 0xDD, 0xFF, 0xD9]));
    }

    #[test]
    fn audit_58_strip_webp_exif_and_xmp_chunks() {
        let mut body = Vec::new();
        body.extend_from_slice(b"WEBP");
        // VP8X chunk (10 bytes, ICC=0x20 + EXIF=0x08 + XMP=0x04 flags set)
        body.extend_from_slice(b"VP8X");
        body.extend_from_slice(&10u32.to_le_bytes());
        body.extend_from_slice(&[0x2C, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        // ICCP color profile chunk (must be kept)
        body.extend_from_slice(b"ICCP");
        body.extend_from_slice(&8u32.to_le_bytes());
        body.extend_from_slice(b"ICCDATA!");
        // EXIF chunk (must be stripped)
        body.extend_from_slice(b"EXIF");
        body.extend_from_slice(&8u32.to_le_bytes());
        body.extend_from_slice(b"GPSDATA!");
        // XMP  chunk (must be stripped)
        body.extend_from_slice(b"XMP ");
        body.extend_from_slice(&8u32.to_le_bytes());
        body.extend_from_slice(b"XMPDATA!");
        // VP8  pixel chunk (must be kept)
        body.extend_from_slice(b"VP8 ");
        body.extend_from_slice(&4u32.to_le_bytes());
        body.extend_from_slice(b"PIXL");

        let mut webp = Vec::new();
        webp.extend_from_slice(b"RIFF");
        webp.extend_from_slice(&(body.len() as u32).to_le_bytes());
        webp.extend_from_slice(&body);

        let stripped = strip_metadata_strict(&webp).expect("valid webp");
        assert!(stripped.windows(4).any(|w| w == b"ICCP"));
        assert!(stripped.windows(8).any(|w| w == b"ICCDATA!"));
        assert!(stripped.windows(4).any(|w| w == b"PIXL"));
        assert!(!stripped.windows(8).any(|w| w == b"GPSDATA!"));
        assert!(!stripped.windows(8).any(|w| w == b"XMPDATA!"));
        // VP8X EXIF/XMP flags cleared while ICCP flag (0x20) is preserved
        assert_eq!(stripped[20] & 0x0C, 0);
        assert_eq!(stripped[20] & 0x20, 0x20);
    }

    #[test]
    fn test_is_strippable_image_magic_header_len_and_edge_cases() {
        assert_eq!(IMAGE_MAGIC_HEADER_LEN, 12);

        // Short and non-image inputs never panic and return false
        assert!(!is_strippable_image_magic(&[]));
        assert!(!is_strippable_image_magic(&[0xFF]));
        assert!(!is_strippable_image_magic(b"RIFF\x24\x00\x00\x00")); // 8-byte WebP prefix is insufficient
        assert!(!is_strippable_image_magic(b"RIFF\x24\x00\x00\x00WAVE"));
        assert!(!is_strippable_image_magic(b"hello"));

        // Supported image magic headers
        assert!(is_strippable_image_magic(&[0xFF, 0xD8]));
        assert!(is_strippable_image_magic(b"\x89PNG\r\n\x1a\n"));
        assert!(is_strippable_image_magic(b"RIFF\x24\x00\x00\x00WEBP"));

        // Malformed WebP with valid 12-byte magic header fails closed in strip_metadata_strict
        let malformed_webp = b"RIFF\xFF\x00\x00\x00WEBPtruncated";
        assert!(is_strippable_image_magic(&malformed_webp[..IMAGE_MAGIC_HEADER_LEN]));
        assert!(strip_metadata_strict(malformed_webp).is_err());
    }
}
