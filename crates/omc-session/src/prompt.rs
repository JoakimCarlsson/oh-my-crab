//! Turning what the reader wrote and attached into the text, images and audio a turn starts with.

use std::path::Path;

use omc_providers::{Attachments, Audio, Image};

/// The largest file whose text goes into a prompt whole, in bytes.
const EMBEDDED: u64 = 256 * 1024;

/// `text` followed by what each of `files` holds, or where it is when it is not small text, the images among `files`, which the model is shown with the prompt rather than told the path of, and the audio among them, which a model that takes audio, `plays_audio`, is played with it; for any other the text says the audio is attached at its path and could not be played to the model.
pub(crate) fn compose(
    text: &str,
    files: &[impl AsRef<Path>],
    plays_audio: bool,
) -> (String, Attachments) {
    let mut prompt = text.to_owned();
    let mut attached = Attachments::default();
    for file in files {
        let file = file.as_ref();
        prompt.push_str("\n\n");
        match omc_tools::attached_image(file) {
            Some(Ok((image, line))) => {
                prompt.push_str(&format!(
                    "Attached image {}, shown below: {line}",
                    file.display()
                ));
                attached.images.push(Image {
                    media_type: image.media_type,
                    data: image.data,
                });
            }
            Some(Err(reason)) => prompt.push_str(&format!(
                "Attached image {}, which could not be shown: {reason}",
                file.display()
            )),
            None => match audio_note(file, plays_audio, &mut attached) {
                Some(note) => prompt.push_str(&note),
                None => match small_text(file) {
                    Some(held) => prompt.push_str(&format!(
                        "Attached file {}:\n```\n{held}\n```",
                        file.display()
                    )),
                    None => prompt.push_str(&format!("Attached file: {}", file.display())),
                },
            },
        }
    }
    (prompt, attached)
}

/// The sentence for the audio file at `file`, nothing when it is not an audio file the reader attaches. A file read to be played is added to `attached`; when the model does not take audio, `plays_audio` unset, the file is not read at all.
fn audio_note(file: &Path, plays_audio: bool, attached: &mut Attachments) -> Option<String> {
    let kind = file
        .extension()
        .and_then(|extension| extension.to_str())
        .and_then(omc_tools::audio_media_type)?;
    let path = file.display();
    if !plays_audio {
        return Some(format!(
            "Attached audio {path}, which could not be played to the model: the model does not take audio input ({kind})."
        ));
    }
    Some(match omc_tools::attached_audio(file)? {
        Ok((audio, line)) => {
            attached.audio.push(Audio {
                media_type: audio.media_type,
                data: audio.data,
                path: path.to_string(),
            });
            format!("Attached audio {path}, played to the model with this prompt: {line}")
        }
        Err(reason) => {
            format!("Attached audio {path}, which could not be played to the model: {reason}")
        }
    })
}

/// The text of the file at `path`, when it is text and small enough to send whole.
fn small_text(path: &Path) -> Option<String> {
    (std::fs::metadata(path).ok()?.len() <= EMBEDDED)
        .then(|| std::fs::read_to_string(path).ok())
        .flatten()
}

#[cfg(test)]
/// Tests for composing prompts.
mod tests {
    use super::compose;
    use std::path::PathBuf;

    /// A prompt without files is just the text.
    #[test]
    fn plain() {
        assert_eq!(
            compose("hi", &[] as &[PathBuf], false),
            ("hi".to_owned(), Default::default())
        );
    }

    /// A file that cannot be read is named instead of embedded.
    #[test]
    fn missing_file_is_named() {
        let (composed, _) = compose("hi", &[PathBuf::from("/no/such/file")], false);
        assert!(composed.ends_with("Attached file: /no/such/file"));
    }

    /// A PNG of one pixel.
    const DOT: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6,
        0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 218, 99, 100, 96, 248, 95, 15,
        0, 2, 135, 1, 128, 235, 71, 186, 146, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];

    /// A scratch folder named `name` for the prompt tests.
    fn folder(name: &str) -> PathBuf {
        let folder = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../build/tests/omc-session/prompt")
            .join(name);
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    /// An attached image is shown to the model with the prompt, and the text says so instead of giving only its path.
    #[test]
    fn an_attached_image_is_shown() {
        let path = folder("image").join("dot.png");
        std::fs::write(&path, DOT).unwrap();
        let (composed, attached) = compose("look", &[path], false);
        assert!(composed.contains("shown below"));
        assert_eq!(attached.images.len(), 1);
        assert_eq!(attached.images[0].media_type, "image/png");
        assert!(attached.audio.is_empty());
    }

    /// A WAV file of a few silent samples.
    fn wav() -> Vec<u8> {
        let mut bytes = b"RIFF".to_vec();
        bytes.extend(40u32.to_le_bytes());
        bytes.extend(b"WAVEfmt ");
        bytes.extend(16u32.to_le_bytes());
        bytes.extend([1, 0, 1, 0, 0x40, 0x1f, 0, 0, 0x80, 0x3e, 0, 0, 2, 0, 16, 0]);
        bytes.extend(b"data");
        bytes.extend(4u32.to_le_bytes());
        bytes.extend([0u8; 4]);
        bytes
    }

    /// Audio is played to a model that takes it, carried with the path the reader attached it at.
    #[test]
    fn attached_audio_is_played_to_a_model_that_takes_it() {
        let path = folder("audio-played").join("hello.wav");
        std::fs::write(&path, wav()).unwrap();
        let (composed, attached) = compose("listen", std::slice::from_ref(&path), true);
        assert!(composed.contains("played to the model with this prompt"));
        assert_eq!(attached.audio.len(), 1);
        assert_eq!(attached.audio[0].media_type, "audio/wav");
        assert_eq!(attached.audio[0].path, path.display().to_string());
    }

    /// For a model that does not take audio, the text says the file is attached at its path and could not be played, and the file is not sent; so does the text for a file that is not audio after all.
    #[test]
    fn audio_that_cannot_be_played_is_named() {
        let dir = folder("audio-unplayed");
        let path = dir.join("hello.wav");
        std::fs::write(&path, wav()).unwrap();
        let (composed, attached) = compose("listen", std::slice::from_ref(&path), false);
        assert!(composed.contains(&format!(
            "Attached audio {}, which could not be played to the model",
            path.display()
        )));
        assert!(attached.is_empty());
        let fake = dir.join("fake.mp3");
        std::fs::write(&fake, b"not audio").unwrap();
        let (composed, attached) = compose("listen", &[fake], true);
        assert!(composed.contains("which could not be played to the model: "));
        assert!(composed.contains("does not hold audio/mpeg"));
        assert!(attached.is_empty());
    }
}
