//! A leading ID3v2 tag, skipped during probing without parsing its frames.
//!
//! Symphonia's probe scans byte by byte for a format marker. Without a
//! metadata reader for ID3v2, a leading tag is scanned as junk, and tag bytes
//! can look like MPEG audio: a UTF-16 byte-order mark `FF FE` is also an
//! MPEG-1 Layer I sync word. Symphonia's own ID3v2 reader parses every frame,
//! keeps embedded pictures for the life of the format reader, and fails the
//! whole probe on a malformed header. This reader only checks the 10-byte
//! header and skips the tag; a header that is not valid is left to the scan.
use symphonia::core::{
    errors::Result,
    formats::probe::{
        Anchors, ProbeDataMatchSpec, ProbeMetadataData, ProbeableMetadata, Score, Scoreable,
    },
    io::{MediaSource, MediaSourceStream, ReadBytes, ScopedStream},
    meta::{
        well_known::METADATA_ID_ID3V2, MetadataBuffer, MetadataBuilder, MetadataInfo,
        MetadataOptions, MetadataReader,
    },
};

const INFO: MetadataInfo = MetadataInfo {
    metadata: METADATA_ID_ID3V2,
    short_name: "id3v2-skip",
    long_name: "ID3v2 tag (skipped)",
};
const HEADER_LEN: u64 = 10;
/// ID3v2.4 footer flag: a 10-byte footer follows the tag body.
const FOOTER: u8 = 0x10;

/// Bytes after the 10-byte header (body plus footer), or `None` when `header`
/// is not an ID3v2.2–2.4 tag header (ID3v2 §3.1: version below 0xFF,
/// synchsafe size bytes below 0x80).
fn body_len(header: &[u8; 10]) -> Option<u64> {
    if header[0] != b'I' || header[1] != b'D' || header[2] != b'3' {
        return None;
    }
    let major = header[3];
    let revision = header[4];
    let flags = header[5];
    let size = [header[6], header[7], header[8], header[9]];
    if !(2..=4).contains(&major) || revision == 0xff || size.iter().any(|b| b & 0x80 != 0) {
        return None;
    }
    let body = size
        .iter()
        .fold(0u64, |acc, byte| (acc << 7) | u64::from(*byte));
    let footer = if major == 4 && flags & FOOTER != 0 {
        HEADER_LEN
    } else {
        0
    };
    Some(body + footer)
}

pub(super) struct Skip<'s> {
    stream: MediaSourceStream<'s>,
}

impl Scoreable for Skip<'_> {
    fn score(mut src: ScopedStream<&mut MediaSourceStream<'_>>) -> Result<Score> {
        let mut header = [0; HEADER_LEN as usize];
        src.read_buf_exact(&mut header)?;
        Ok(match body_len(&header) {
            Some(_) => Score::Supported(255),
            None => Score::Unsupported,
        })
    }
}

impl ProbeableMetadata<'_> for Skip<'_> {
    fn try_probe_new(
        stream: MediaSourceStream<'_>,
        _: MetadataOptions,
    ) -> Result<Box<dyn MetadataReader + '_>> {
        Ok(Box::new(Skip { stream }))
    }
    fn probe_data() -> &'static [ProbeMetadataData] {
        &[ProbeMetadataData {
            spec: ProbeDataMatchSpec {
                extensions: &[],
                mime_types: &[],
                markers: &[b"ID3"],
            },
            info: INFO,
            anchors: Anchors::None,
        }]
    }
}

impl MetadataReader for Skip<'_> {
    fn metadata_info(&self) -> &MetadataInfo {
        &INFO
    }
    fn read_all(&mut self) -> Result<MetadataBuffer> {
        let mut header = [0; HEADER_LEN as usize];
        self.stream.read_buf_exact(&mut header)?;
        // The probe scored this header before handing the stream over. A tag
        // that claims to run past the known end of the media is left to the
        // scan; with no known length, skipping past the end fails the probe.
        let end = self.stream.byte_len();
        if let Some(len) = body_len(&header)
            .filter(|len| end.is_none_or(|end| self.stream.pos().saturating_add(*len) <= end))
        {
            self.stream.ignore_bytes(len)?;
        }
        // An empty revision: nothing reads container metadata.
        Ok(MetadataBuffer {
            revision: MetadataBuilder::new(INFO).build(),
            side_data: Vec::new(),
        })
    }
    fn into_inner<'s>(self: Box<Self>) -> MediaSourceStream<'s>
    where
        Self: 's,
    {
        self.stream
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_validation_and_length_follow_the_id3v2_header() {
        let header = |major, revision, flags, size: [u8; 4]| {
            let mut h = *b"ID3\0\0\0\0\0\0\0";
            h[3] = major;
            h[4] = revision;
            h[5] = flags;
            h[6..].copy_from_slice(&size);
            h
        };
        assert_eq!(body_len(&header(3, 0, 0, [0, 0, 2, 1])), Some(257));
        assert_eq!(body_len(&header(2, 0, 0, [0x7f; 4])), Some((1 << 28) - 1));
        // Only ID3v2.4 has a footer.
        assert_eq!(body_len(&header(4, 0, FOOTER, [0, 0, 0, 5])), Some(15));
        assert_eq!(body_len(&header(3, 0, FOOTER, [0, 0, 0, 5])), Some(5));
        assert_eq!(body_len(&header(5, 0, 0, [0; 4])), None);
        assert_eq!(body_len(&header(1, 0, 0, [0; 4])), None);
        assert_eq!(body_len(&header(3, 0xff, 0, [0; 4])), None);
        assert_eq!(body_len(&header(3, 0, 0, [0, 0, 0x80, 0])), None);
        assert_eq!(body_len(b"ID4\x03\0\0\0\0\0\0"), None);
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// `body_len` accepts only ID3v2.2-2.4 headers with synchsafe size bytes, and
    /// the length it returns is at most 2^28 - 1 plus a 10-byte footer.
    #[kani::proof]
    #[kani::unwind(6)]
    fn body_len_is_bounded_and_strict() {
        let header: [u8; 10] = kani::any();
        if let Some(len) = body_len(&header) {
            assert!(&header[..3] == b"ID3");
            assert!((2..=4).contains(&header[3]));
            assert!(header[4] != 0xff);
            assert!(header[6..].iter().all(|b| b & 0x80 == 0));
            assert!(len < (1 << 28) + HEADER_LEN);
        }
        kani::cover!(body_len(&header) == Some((1 << 28) - 1 + HEADER_LEN));
    }
}
