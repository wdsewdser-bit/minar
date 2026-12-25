//! Media type and size of an image, read from its first bytes.

/// Names and extensions lie now and then, so everything that stores or shows an image asks this.
pub(crate) fn sniff_image(bytes: &[u8]) -> Option<(&'static str, u32, u32)> {
    let (media_type, width, height) = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let side = |at: usize| Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
        ("image/png", side(16)?, side(20)?)
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        let (width, height) = jpeg_size(bytes)?;
        ("image/jpeg", width, height)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        ("image/gif", u16_le(bytes, 6)?, u16_le(bytes, 8)?)
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        let (width, height) = webp_size(bytes)?;
        ("image/webp", width, height)
    } else {
        return None;
    };
    (width > 0 && height > 0).then_some((media_type, width, height))
}

fn u16_le(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?).into())
}

fn jpeg_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let u16_be = |at: usize| Some(u32::from(u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?)));
    let mut at = 2;
    loop {
        if *bytes.get(at)? != 0xff {
            return None;
        }
        match *bytes.get(at + 1)? {
            // Fill byte before a marker.
            0xff => at += 1,
            // Markers without a length.
            0x01 | 0xd0..=0xd7 => at += 2,
            // The picture data or the end: no frame header came.
            0xd9 | 0xda => return None,
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => return Some((u16_be(at + 7)?, u16_be(at + 5)?)),
            _ => at += 2 + usize::try_from(u16_be(at + 2)?).ok()?,
        }
    }
}

fn webp_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let u24 = |at: usize| Some(u16_le(bytes, at)? | u32::from(*bytes.get(at + 2)?) << 16);
    match bytes.get(12..16)? {
        b"VP8 " => Some((u16_le(bytes, 26)? & 0x3fff, u16_le(bytes, 28)? & 0x3fff)),
        b"VP8L" => {
            let bits = u32::from_le_bytes(bytes.get(21..25)?.try_into().ok()?);
            Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
        }
        b"VP8X" => Some((u24(24)? + 1, u24(27)? + 1)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::sniff_image;

    #[test]
    fn type_and_size_come_from_the_bytes_and_a_cut_header_gives_nothing() {
        let webp = |kind: &[u8], rest: &[u8]| [b"RIFF\0\0\0\0WEBP", kind, b"\0\0\0\0", rest].concat();
        let images: [(&str, Vec<u8>); 6] = [
            ("image/png", b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x01\x02\0\0\0\x03".to_vec()),
            // An application segment, a fill byte, a marker without a length, then the frame header.
            ("image/jpeg", b"\xff\xd8\xff\xe0\0\x04ab\xff\xff\x01\xff\xc2\0\x11\x08\0\x03\x01\x02".to_vec()),
            ("image/gif", b"GIF89a\x02\x01\x03\0".to_vec()),
            ("image/webp", webp(b"VP8 ", b"\0\0\0\x9d\x01\x2a\x02\x01\x03\0")),
            ("image/webp", webp(b"VP8L", &[&[0x2f][..], &(257u32 | 2 << 14).to_le_bytes()].concat())),
            ("image/webp", webp(b"VP8X", b"\0\0\0\0\x01\x01\0\x02\0\0")),
        ];
        for (media_type, bytes) in images {
            assert_eq!(sniff_image(&bytes), Some((media_type, 258, 3)));
            for end in 0..bytes.len() {
                assert_eq!(sniff_image(&bytes[..end]), None, "{media_type} cut at {end}");
            }
        }
        assert_eq!(sniff_image(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\0\0\0\0\x03"), None);
        assert_eq!(sniff_image(b"<svg width='258' height='3'/>"), None);
    }
}
