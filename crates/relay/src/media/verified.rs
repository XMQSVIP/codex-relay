//! Successful, content-only checks shared by the two transports. Never put a
//! URL, file ID, provider result, permission decision or media buffer here.
use sha2::{Digest, Sha256};
use std::{collections::VecDeque, sync::Mutex};

pub(crate) type Key = [u8; 32];

pub(crate) fn key(url: &str) -> Key {
    // Cover MIME, encoding, padding and the entire payload, not just its header.
    Sha256::digest(url.as_bytes()).into()
}

const LIMIT: usize = 128;
pub(crate) struct Checks<T>(Mutex<VecDeque<(Key, T)>>);

impl<T: Copy> Checks<T> {
    pub(crate) const fn new() -> Self {
        Self(Mutex::new(VecDeque::new()))
    }

    pub(crate) fn get(&self, key: &Key) -> Option<T> {
        let entries = self.0.lock().ok()?;
        entries
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, value)| *value)
    }

    pub(crate) fn insert(&self, key: Key, value: T) {
        if let Ok(mut entries) = self.0.lock() {
            if entries.len() == LIMIT {
                entries.pop_front();
            }
            entries.push_back((key, value));
        }
    }
}

// Decoded byte count, format and pixel dimensions. A strict check may serve
// Responses as well, but the reverse must never bypass allocation limits.
type Image = (usize, image::ImageFormat, (u32, u32));
pub(crate) static IMAGES: Checks<Image> = Checks::new();
pub(super) static STRICT_IMAGES: Checks<Image> = Checks::new();
pub(super) static AUDIO: Checks<usize> = Checks::new();

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{budget, inline_audio, inline_image, response_image};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde_json::json;

    fn png(width: u32) -> String {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(width, 2)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        format!(
            "data:image/png;base64,{}",
            STANDARD.encode(bytes.into_inner())
        )
    }

    #[test]
    fn only_successful_pixel_decodes_and_strict_checks_are_reusable() {
        let wide = png(8193);
        response_image(&wide).unwrap();
        assert!(inline_image(&wide).is_err());
        assert!(STRICT_IMAGES.get(&key(&wide)).is_none());
        let normal = png(127);
        let bytes = inline_image(&normal).unwrap();
        assert_eq!(
            IMAGES.get(&key(&normal)),
            Some((bytes, image::ImageFormat::Png, (127, 2)))
        );
        assert_eq!(response_image(&normal).unwrap(), bytes);
        assert!(response_image(&normal.replace("png", "jpeg")).is_err());
        let corrupt = format!("{normal}!");
        assert!(response_image(&corrupt).is_err());
        assert!(IMAGES.get(&key(&corrupt)).is_none());
        // Count every occurrence even when only one decode was necessary.
        let images = vec![json!({"type":"image","url":normal}); 33];
        assert_eq!(
            budget(&json!(images), 4096).unwrap_err().code,
            "PAYLOAD_TOO_LARGE"
        );
    }

    #[test]
    fn audio_memo_covers_the_full_url_and_does_not_store_failures() {
        let audio = format!(
            "data:audio/ogg;base64,{}",
            STANDARD.encode(b"OggS-check-content")
        );
        assert_eq!(inline_audio(&audio).unwrap(), 18);
        assert_eq!(AUDIO.get(&key(&audio)), Some(18));
        assert_eq!(inline_audio(&audio).unwrap(), 18);
        for invalid in [format!("{audio}!"), audio.replace("ogg", "wav")] {
            assert!(inline_audio(&invalid).is_err());
            assert!(AUDIO.get(&key(&invalid)).is_none());
        }
    }

    #[test]
    fn audio_checks_the_middle_padding_and_canonical_tail_without_decoding_the_recording() {
        let mut bytes = b"OggS01234567".to_vec();
        for len in 12..=41 {
            bytes.resize(len, 0xff);
            let url = format!("data:audio/ogg;base64,{}", STANDARD.encode(&bytes));
            if len == 12 {
                assert!(inline_audio(&url).is_err());
            } else {
                assert_eq!(inline_audio(&url).unwrap(), len);
            }
        }
        let head = format!("data:audio/ogg;base64,{}", STANDARD.encode(&bytes[..12]));
        for suffix in [
            "A===", "AB==", "AAB=", "AA==AAAA", "A/ !AAAA", "😶AAAA", "AA", "==AA",
        ] {
            let url = format!("{head}{suffix}");
            assert!(inline_audio(&url).is_err(), "{suffix}");
            assert!(AUDIO.get(&key(&url)).is_none());
        }
    }

    #[test]
    fn upload_checks_original_bytes_and_caches_only_the_canonical_url() {
        use crate::media::upload_url;
        let image = png(37);
        let raw = STANDARD.decode(image.split_once(',').unwrap().1).unwrap();
        assert!(upload_url("image/jpeg", &raw).is_err());
        assert!(upload_url("image/png", &raw[..26]).is_err());
        assert_eq!(upload_url("image/png", &raw).unwrap(), image);
        assert_eq!(STRICT_IMAGES.get(&key(&image)).unwrap().0, raw.len());
        assert_eq!(response_image(&image).unwrap(), raw.len());
        let ogg = b"OggS-original-audio-bytes";
        assert!(upload_url("audio/ogg", &ogg[..12]).is_err());
        assert!(upload_url("audio/ogg;base64,AAAA", ogg).is_err());
        assert!(upload_url("audio/wav", ogg).is_err());
        let audio = upload_url("audio/ogg", ogg).unwrap();
        assert_eq!(
            audio,
            format!("data:audio/ogg;base64,{}", STANDARD.encode(ogg))
        );
        assert_eq!(AUDIO.get(&key(&audio)), Some(ogg.len()));
    }

    #[test]
    fn checks_are_bounded() {
        let checks = Checks::new();
        for i in 0..=LIMIT {
            checks.insert(key(&i.to_string()), i);
        }
        assert_eq!(checks.get(&key("0")), None);
        assert_eq!(checks.get(&key("1")), Some(1));
    }
}
