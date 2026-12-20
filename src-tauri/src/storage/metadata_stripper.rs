// src-tauri/src/storage/metadata_stripper.rs
// Lossless privacy metadata stripping for JPEG (EXIF/XMP/APPn/COM) and PNG (eXIf/tEXt/zTXt/iTXt/tIME).

use std::path::Path;

/// Minimum number of leading bytes required to reliably detect all supported strippable image
/// formats (JPEG = 2, PNG = 8, WebP = 12).
pub const IMAGE_MAGIC_HEADER_LEN: usize = 12;

/// Maximum payload size (100 MB) that may be buffered in memory for strict image metadata stripping.
pub const MAX_STRIPPABLE_IMAGE_BYTES: u64 = 100 * 1024 * 1024;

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
/// Returns `Err` if the payload has JPEG/PNG/WebP magic bytes but is malformed or truncated, preventing
/// silent fail-open metadata leaks. Other payloads are returned unchanged.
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
/// from JPEG, PNG, and WebP payloads while preserving pixel data losslessly.
/// Dispatches by magic bytes first (AUDIT-17, AUDIT-58) so renamed images are still stripped.
pub fn strip_metadata_if_image(_file_name_or_path: &Path, data: &[u8]) -> Vec<u8> {
    if data.len() >= 2 && data[0] == 0xFF && data[1] == 0xD8 {
        strip_jpeg_metadata(data).unwrap_or_else(|| data.to_vec())
    } else if data.len() >= 8 && &data[0..8] == b"\x89PNG\r\n\x1a\n" {
        strip_png_metadata(data).unwrap_or_else(|| data.to_vec())
    } else if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        strip_webp_metadata(data).unwrap_or_else(|| data.to_vec())
    } else {
        data.to_vec()
    }
}

/// Strip APP1..APP15 (EXIF, XMP, IPTC, Adobe) and COM segments from a JPEG stream.
/// Keeps SOI, APP0 (JFIF), SOF*, DHT, DQT, DRI, SOS + entropy-coded scan data.
/// Returns `None` if the input is not a valid JPEG or appears truncated.
pub fn strip_jpeg_metadata(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }

    let mut out = Vec::with_capacity(data.len());
    out.extend_from_slice(&data[0..2]); // SOI
    let mut i = 2;

    while i < data.len() {
        // Skip any fill 0xFF bytes before marker
        if i < data.len() && data[i] != 0xFF {
            return None;
        }
        while i + 1 < data.len() && data[i + 1] == 0xFF {
            i += 1;
        }
        if i + 1 >= data.len() {
            return None;
        }

        let marker = data[i + 1];

        // Standalone markers (no length field)
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            out.extend_from_slice(&data[i..i + 2]);
            i += 2;
            continue;
        }

        // EOI (End of Image)
        if marker == 0xD9 {
            out.extend_from_slice(&data[i..i + 2]);
            return Some(out);
        }

        // SOS (Start of Scan): copy SOS header + scan entropy-coded data until the next
        // real marker (handles multi-scan / progressive JPEGs and strips inter-scan COM/APPn
        // as well as any trailing XMP/Motion Photo data after EOI — AUDIT-17).
        if marker == 0xDA {
            if i + 4 > data.len() {
                return None;
            }
            let seg_len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
            if seg_len < 2 || i + 2 + seg_len > data.len() {
                return None;
            }
            out.extend_from_slice(&data[i..i + 2 + seg_len]);
            i += 2 + seg_len;

            // Scan entropy-coded segment until a non-stuffed, non-RST marker (0xFF followed by
            // anything other than 0x00, 0xFF, or 0xD0..=0xD7).
            let ecs_start = i;
            let mut found_next_marker = false;
            while i < data.len() {
                if data[i] == 0xFF {
                    // Find first non-0xFF byte after 0xFF fill sequence
                    let mut next = i + 1;
                    while next < data.len() && data[next] == 0xFF {
                        next += 1;
                    }
                    if next >= data.len() {
                        return None;
                    }
                    let code = data[next];
                    if code == 0x00 || (0xD0..=0xD7).contains(&code) {
                        // Byte-stuffed 0xFF or RST0..RST7 restart marker: stay in entropy data
                        i = next + 1;
                        continue;
                    }
                    // Found real marker at `next - 1` (0xFF, code)
                    out.extend_from_slice(&data[ecs_start..i]);
                    i = next - 1;
                    found_next_marker = true;
                    break;
                }
                i += 1;
            }
            if !found_next_marker {
                return None; // Truncated scan without EOI
            }
            continue;
        }

        // Segment with 2-byte big-endian length (length includes the 2 length bytes)
        if i + 4 > data.len() {
            return None;
        }
        let seg_len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
        if seg_len < 2 || i + 2 + seg_len > data.len() {
            return None;
        }

        // Strip APP1..APP15 (0xE1..=0xEF) and COM (0xFE)
        let should_strip = (0xE1..=0xEF).contains(&marker) || marker == 0xFE;
        if !should_strip {
            out.extend_from_slice(&data[i..i + 2 + seg_len]);
        }

        i += 2 + seg_len;
    }

    // Valid JPEG must terminate with EOI (0xFF 0xD9)
    None
}

/// Strip ancillary privacy-sensitive chunks (`eXIf`, `tEXt`, `zTXt`, `iTXt`, `tIME`) from a PNG.
/// Returns `None` if the input is not a valid PNG or appears truncated.
pub fn strip_png_metadata(data: &[u8]) -> Option<Vec<u8>> {
    const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if data.len() < 8 || &data[0..8] != PNG_SIG {
        return None;
    }

    let mut out = Vec::with_capacity(data.len());
    out.extend_from_slice(PNG_SIG);
    let mut i = 8;
    let mut saw_iend = false;

    while i < data.len() {
        if i + 12 > data.len() {
            return None;
        }
        let chunk_len = u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]) as usize;
        let total_chunk_bytes = 4usize.checked_add(4)?.checked_add(chunk_len)?.checked_add(4)?;
        if i.checked_add(total_chunk_bytes)? > data.len() {
            return None;
        }

        let chunk_type = &data[i + 4..i + 8];
        let should_strip = matches!(
            chunk_type,
            b"eXIf" | b"tEXt" | b"zTXt" | b"iTXt" | b"tIME"
        );

        if !should_strip {
            out.extend_from_slice(&data[i..i + total_chunk_bytes]);
        }

        if chunk_type == b"IEND" {
            saw_iend = true;
            break;
        }

        i += total_chunk_bytes;
    }

    if saw_iend {
        Some(out)
    } else {
        None
    }
}

/// Strip `EXIF` and `XMP ` RIFF chunks from a WebP container and clear VP8X EXIF/XMP flags (AUDIT-58).
/// Returns `None` if the WebP container is malformed or truncated.
pub fn strip_webp_metadata(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 12 || &data[0..4] != b"RIFF" || &data[8..12] != b"WEBP" {
        return None;
    }
    let riff_size = u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as usize;
    let total_expected = riff_size.checked_add(8)?;
    if total_expected > data.len() || total_expected < 12 {
        return None;
    }

    let mut body = Vec::with_capacity(total_expected - 8);
    body.extend_from_slice(b"WEBP");
    let mut i = 12usize;

    while i < total_expected {
        if i + 8 > total_expected {
            return None;
        }
        let fourcc = &data[i..i + 4];
        let chunk_len = u32::from_le_bytes([data[i + 4], data[i + 5], data[i + 6], data[i + 7]]) as usize;
        let padded_len = chunk_len.checked_add(chunk_len & 1)?;
        let chunk_end = i.checked_add(8)?.checked_add(padded_len)?;
        if chunk_end > total_expected {
            return None;
        }

        if fourcc == b"EXIF" || fourcc == b"XMP " {
            i = chunk_end;
            continue;
        }

        let start_pos = body.len();
        body.extend_from_slice(&data[i..chunk_end]);
        // Clear VP8X EXIF (bit 3 = 0x08) and XMP (bit 2 = 0x04) flags if present
        if fourcc == b"VP8X" && chunk_len >= 10 {
            body[start_pos + 8] &= !(0x08 | 0x04);
        }
        i = chunk_end;
    }

    let new_riff_size = u32::try_from(body.len()).ok()?;
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&new_riff_size.to_le_bytes());
    out.extend_from_slice(&body);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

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

        let stripped = strip_metadata_if_image(Path::new("lecture_board.jpg"), &jpeg);
        assert!(stripped.len() < jpeg.len());
        // Must still start with SOI and contain APP0 + SOS
        assert_eq!(&stripped[0..2], &[0xFF, 0xD8]);
        assert!(stripped.windows(4).any(|w| w == b"JFIF"));
        assert!(!stripped.windows(4).any(|w| w == b"Exif"));
        assert!(!stripped.windows(4).any(|w| w == b"user"));
        assert!(stripped.ends_with(&[0xAA, 0xBB, 0xFF, 0xD9]));
    }

    #[test]
    fn test_strip_png_exif_and_text_chunks_preserves_idat() {
        fn make_chunk(ctype: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let mut c = Vec::new();
            c.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            c.extend_from_slice(ctype);
            c.extend_from_slice(payload);
            c.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]); // dummy CRC
            c
        }

        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&make_chunk(b"IHDR", &[1, 2, 3, 4]));
        png.extend_from_slice(&make_chunk(b"tEXt", b"Author\0StudentName"));
        png.extend_from_slice(&make_chunk(b"eXIf", b"GPSCoordsHere"));
        png.extend_from_slice(&make_chunk(b"iTXt", b"XML:com.adobe.xmp"));
        png.extend_from_slice(&make_chunk(b"IDAT", b"PIXELDATA"));
        png.extend_from_slice(&make_chunk(b"IEND", b""));

        let stripped = strip_metadata_if_image(Path::new("diagram.png"), &png);
        assert!(stripped.windows(4).any(|w| w == b"IHDR"));
        assert!(stripped.windows(9).any(|w| w == b"PIXELDATA"));
        assert!(stripped.windows(4).any(|w| w == b"IEND"));
        assert!(!stripped.windows(11).any(|w| w == b"StudentName"));
        assert!(!stripped.windows(13).any(|w| w == b"GPSCoordsHere"));
        assert!(!stripped.windows(4).any(|w| w == b"iTXt"));
    }

    #[test]
    fn test_malformed_or_non_image_returns_original() {
        let malformed = vec![0xFF, 0xD8, 0xFF, 0xE1, 0x00, 0xFF]; // truncated length
        assert_eq!(strip_metadata_if_image(Path::new("broken.jpg"), &malformed), malformed);
        // AUDIT-17: strip_metadata_strict must fail closed on malformed JPEG/PNG
        assert!(strip_metadata_strict(&malformed).is_err());

        let pdf = b"%PDF-1.7\n";
        assert_eq!(strip_metadata_if_image(Path::new("notes.pdf"), pdf), pdf);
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
        // VP8X chunk (10 bytes, EXIF=0x08 + XMP=0x04 flags set)
        body.extend_from_slice(b"VP8X");
        body.extend_from_slice(&10u32.to_le_bytes());
        body.extend_from_slice(&[0x0C, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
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
        assert!(stripped.windows(4).any(|w| w == b"PIXL"));
        assert!(!stripped.windows(8).any(|w| w == b"GPSDATA!"));
        assert!(!stripped.windows(8).any(|w| w == b"XMPDATA!"));
        // VP8X EXIF/XMP flags cleared
        assert_eq!(stripped[20] & 0x0C, 0);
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
