//! Audio files a reader attaches to a prompt: which formats are accepted, and reading one for a model that takes audio input.

use base64::Engine as _;

/// Largest audio file handed to a model, in bytes. Base64 makes it a third larger, and the providers that take audio inline cap a whole request at about 20 MB (Gemini's inline data limit; OpenAI's Responses API allows 50 MiB data URLs, its Chat Completions API documents no figure), so ten MiB, about thirteen once encoded, leaves room for the rest of the request.
pub const MAX_AUDIO_BYTES: usize = 10 << 20;

/// An audio format a prompt may carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFormat {
    /// The file extension, in lower case and without the dot.
    pub extension: &'static str,
    /// The MIME type.
    pub media_type: &'static str,
}

/// The audio formats accepted, which every provider wire that takes audio takes: the Chat Completions wire names only WAV and MP3.
pub const AUDIO_FORMATS: &[AudioFormat] = &[
    AudioFormat {
        extension: "wav",
        media_type: "audio/wav",
    },
    AudioFormat {
        extension: "mp3",
        media_type: "audio/mpeg",
    },
];

/// Audio handed to a model to listen to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Audio {
    /// The MIME type, one of [`AUDIO_FORMATS`].
    pub media_type: String,
    /// The file's bytes, base64-encoded.
    pub data: String,
}

/// The MIME type of audio files with the extension `extension`, compared without regard to case and with or without a leading dot, when it is one of [`AUDIO_FORMATS`].
pub fn audio_media_type(extension: &str) -> Option<&'static str> {
    let extension = extension.trim_start_matches('.');
    AUDIO_FORMATS
        .iter()
        .find(|format| format.extension.eq_ignore_ascii_case(extension))
        .map(|format| format.media_type)
}

/// Whether `bytes` start as a file of the audio type `media_type`: a RIFF container of WAVE data, or an MP3 stream, with or without an ID3 tag in front.
fn looks_like(bytes: &[u8], media_type: &str) -> bool {
    match media_type {
        "audio/wav" => bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WAVE",
        _ => {
            bytes.starts_with(b"ID3")
                || (bytes.len() >= 2 && bytes[0] == 0xff && bytes[1] & 0xe0 == 0xe0)
        }
    }
}

/// The audio in the file at `path`, with the line that says what it is; nothing when the file's extension is not one of [`AUDIO_FORMATS`].
///
/// # Errors
///
/// Returns the reason when the file cannot be read, is larger than [`MAX_AUDIO_BYTES`] or does not hold audio of the type its extension says.
pub fn attached_audio(path: &std::path::Path) -> Option<Result<(Audio, String), String>> {
    let media_type = audio_media_type(path.extension()?.to_str()?)?;
    let label = path.display().to_string();
    let loaded = std::fs::metadata(path)
        .map_err(|error| error.to_string())
        .and_then(|metadata| {
            if metadata.len() > MAX_AUDIO_BYTES as u64 {
                Err(format!(
                    "{label} is {} bytes, more than the {MAX_AUDIO_BYTES} bytes of audio that are sent",
                    metadata.len()
                ))
            } else {
                Ok(())
            }
        })
        .and_then(|()| std::fs::read(path).map_err(|error| error.to_string()))
        .and_then(|bytes| {
            if looks_like(&bytes, media_type) {
                Ok(bytes)
            } else {
                Err(format!("{label} does not hold {media_type} audio"))
            }
        })
        .map(|bytes| {
            let line = format!("[audio {label}, {media_type}, {} bytes]", bytes.len());
            let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
            (
                Audio {
                    media_type: media_type.to_owned(),
                    data,
                },
                line,
            )
        });
    Some(loaded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::scratch;

    /// A WAV file of `samples` silent 16-bit mono samples at 8 kHz.
    fn wav(samples: u32) -> Vec<u8> {
        let data = samples * 2;
        let mut bytes = Vec::new();
        bytes.extend(b"RIFF");
        bytes.extend((36 + data).to_le_bytes());
        bytes.extend(b"WAVEfmt ");
        bytes.extend(16u32.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(8000u32.to_le_bytes());
        bytes.extend(16000u32.to_le_bytes());
        bytes.extend(2u16.to_le_bytes());
        bytes.extend(16u16.to_le_bytes());
        bytes.extend(b"data");
        bytes.extend(data.to_le_bytes());
        bytes.extend(vec![0u8; data as usize]);
        bytes
    }

    /// The extensions and types are those of the accepted formats, in any case and with or without a dot.
    #[test]
    fn formats_are_found_by_extension() {
        assert_eq!(audio_media_type("wav"), Some("audio/wav"));
        assert_eq!(audio_media_type(".MP3"), Some("audio/mpeg"));
        assert_eq!(audio_media_type("ogg"), None);
        assert_eq!(audio_media_type("png"), None);
    }

    /// A WAV or MP3 file is read as base64 under a line naming it; a file of another kind is left to the other readers.
    #[test]
    fn audio_files_are_read() {
        let dir = scratch("audio-read");
        std::fs::write(dir.join("a.wav"), wav(10)).unwrap();
        std::fs::write(dir.join("b.MP3"), b"ID3\x03\0\0\0\0\0\0frame").unwrap();
        std::fs::write(dir.join("c.txt"), b"words").unwrap();
        let (audio, line) = attached_audio(&dir.join("a.wav")).unwrap().unwrap();
        assert_eq!(audio.media_type, "audio/wav");
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&audio.data)
                .unwrap(),
            wav(10)
        );
        assert!(line.starts_with("[audio ") && line.ends_with("audio/wav, 64 bytes]"));
        let (mp3, _) = attached_audio(&dir.join("b.MP3")).unwrap().unwrap();
        assert_eq!(mp3.media_type, "audio/mpeg");
        assert!(attached_audio(&dir.join("c.txt")).is_none());
        assert!(attached_audio(&dir.join("missing")).is_none());
    }

    /// A missing file, one that is not what its extension says and one over the limit are refused with a reason.
    #[test]
    fn bad_audio_gives_a_reason() {
        let dir = scratch("audio-bad");
        std::fs::write(dir.join("fake.wav"), b"not audio at all").unwrap();
        std::fs::write(dir.join("big.wav"), vec![0u8; MAX_AUDIO_BYTES + 1]).unwrap();
        let fake = attached_audio(&dir.join("fake.wav")).unwrap().unwrap_err();
        assert!(fake.contains("does not hold audio/wav"));
        let big = attached_audio(&dir.join("big.wav")).unwrap().unwrap_err();
        assert!(big.contains("more than"));
        assert!(attached_audio(&dir.join("none.wav")).unwrap().is_err());
    }
}
