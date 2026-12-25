//! The transcript that `agy` writes of a conversation. Only it holds what the model thinks.

use std::fs::File;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::Value;

pub fn transcript_file_path(brain_dir: &Path, conv_id: &str) -> PathBuf {
    brain_dir.join(conv_id).join(".system_generated").join("logs").join("transcript_full.jsonl")
}

#[cfg(windows)]
fn transcript_identity(file: &File) -> Option<(u64, u128)> {
    use std::os::windows::io::{AsRawHandle, RawHandle};
    #[repr(C)]
    struct FileIdInfo {
        volume: u64,
        id: [u8; 16],
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(handle: RawHandle, class: i32, info: *mut FileIdInfo, size: u32) -> i32;
    }
    let mut info = FileIdInfo { volume: 0, id: [0; 16] };
    // SAFETY: the file handle remains open and info has the FILE_ID_INFO layout.
    let ok =
        unsafe { GetFileInformationByHandleEx(file.as_raw_handle(), 18, &mut info, size_of::<FileIdInfo>() as u32) };
    (ok != 0).then(|| (info.volume, u128::from_ne_bytes(info.id)))
}

#[cfg(unix)]
fn transcript_identity(file: &File) -> Option<(u64, u128)> {
    use std::os::unix::fs::MetadataExt;
    let m = file.metadata().ok()?;
    Some((m.dev(), m.ino().into()))
}

#[cfg(not(any(unix, windows)))]
fn transcript_identity(_: &File) -> Option<(u64, u128)> {
    None
}

/// Reads what a turn adds to the transcript of its conversation.
#[derive(Default)]
pub(super) struct IncrementalTranscriptReader {
    /// The file and its length at the last look. None as long as there is none.
    file: Option<((u64, u128), u64)>,
    offset: u64,
    /// Nobody knows which steps are new, so none is read: old thinking must not look new.
    pub(super) lost: bool,
    pub(super) steps: Vec<Value>,
}

impl IncrementalTranscriptReader {
    /// Goes behind everything that is there: a turn that starts now has not thought it. If the last line is still being
    /// written, its rest is not JSON, so it is skipped too.
    pub(super) fn skip_old_steps(&mut self, brain_dir: &Path, conv_id: &str, is_new: bool) {
        let end = || -> io::Result<_> {
            let file = File::open(transcript_file_path(brain_dir, conv_id))?;
            let identity = transcript_identity(&file).ok_or_else(io::Error::last_os_error)?;
            Ok((identity, file.metadata()?.len()))
        };
        match end() {
            Ok(end) => (self.file, self.offset) = (Some(end), end.1),
            // An old conversation has old steps, wherever they are.
            Err(error) => self.lost = !(is_new && error.kind() == ErrorKind::NotFound),
        }
    }

    /// Adds the steps that are new. Fails without a trace when the file cannot be read: the next look may succeed.
    pub(super) fn refresh(&mut self, brain_dir: &Path, conv_id: &str) {
        if self.lost || conv_id.trim().is_empty() {
            return;
        }
        let mut file = match File::open(transcript_file_path(brain_dir, conv_id)) {
            Ok(file) => file,
            Err(error) => {
                // If the transcript turns up again, it is another one.
                self.lost = self.file.is_some() && error.kind() == ErrorKind::NotFound;
                return;
            }
        };
        let (Some(identity), Ok(metadata)) = (transcript_identity(&file), file.metadata()) else { return };
        let len = metadata.len();
        if self.file.is_some_and(|(known, known_len)| identity != known || len < known_len) {
            self.lost = true;
            return;
        }
        self.file = Some((identity, len));
        let mut added = Vec::new();
        if len == self.offset
            || file.seek(SeekFrom::Start(self.offset)).is_err()
            || file.read_to_end(&mut added).is_err()
        {
            return;
        }
        for line in added.split_inclusive(|&byte| byte == b'\n') {
            let step = serde_json::from_slice(line).ok();
            // Without a line break it may be half a line.
            if line.ends_with(b"\n") || step.is_some() {
                self.offset += line.len() as u64;
                self.steps.extend(step);
            }
        }
    }
}

fn is_user_input(step: &Value) -> bool {
    step.get("type").and_then(Value::as_str) == Some("USER_INPUT")
}

fn is_submitted_prompt(content: &str, prompt: &str) -> bool {
    if content == prompt {
        return true;
    }
    // The CLI wraps the full user request and appends its own metadata; do
    // not use substring matching (including inside another prompt or metadata).
    content
        .strip_prefix("<USER_REQUEST>\n")
        .and_then(|rest| rest.strip_prefix(prompt))
        .and_then(|rest| rest.strip_prefix("\n</USER_REQUEST>"))
        .is_some_and(|tail| tail.is_empty() || tail.starts_with("\n<ADDITIONAL_METADATA>\n"))
}

pub(super) fn submitted_steps<'a>(steps: &'a [Value], prompt: &str) -> &'a [Value] {
    let Some(start) = steps.iter().position(|step| {
        is_user_input(step)
            && step.get("content").and_then(Value::as_str).is_some_and(|content| is_submitted_prompt(content, prompt))
    }) else {
        return &[];
    };
    let rest = &steps[start..];
    let end = rest.iter().skip(1).position(is_user_input).map_or(rest.len(), |i| i + 1);
    &rest[..end]
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;
    use crate::temp_dir::TempDir;

    fn append(brain: &Path, text: &str) {
        let path = transcript_file_path(brain, "c");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = File::options().create(true).append(true).open(path).unwrap();
        file.write_all(text.as_bytes()).unwrap();
    }

    /// A reader at the start of a turn.
    fn reader(brain: &Path, is_new: bool) -> IncrementalTranscriptReader {
        let mut reader = IncrementalTranscriptReader::default();
        reader.skip_old_steps(brain, "c", is_new);
        reader
    }

    /// The indexes of the steps that one look finds.
    fn new_steps(reader: &mut IncrementalTranscriptReader, brain: &Path) -> Vec<u64> {
        reader.refresh(brain, "c");
        reader.steps.drain(..).map(|step| step["step_index"].as_u64().unwrap()).collect()
    }

    const STEP: [&str; 4] =
        ["{\"step_index\":0}\n", "{\"step_index\":1}\n", "{\"step_index\":2}\n", "{\"step_index\":3}\n"];

    #[test]
    fn a_turn_reads_only_what_comes_after_its_start() {
        let whole = STEP[2].trim_end();
        let (half, other_half) = STEP[2].split_at(7);
        // The last old line may lack its line break, may be half written, or may be no step at all.
        for (last, rest) in [("", ""), (whole, "\n"), (whole, ""), (half, other_half), ("no step\n", "")] {
            let brain = TempDir::new();
            append(&brain, &format!("{}{last}", STEP[1]));
            let mut reader = reader(&brain, false);
            assert!(new_steps(&mut reader, &brain).is_empty(), "{last}");
            append(&brain, &format!("{rest}{}", STEP[3]));
            assert_eq!(new_steps(&mut reader, &brain), [3], "{last}");
            assert!(new_steps(&mut reader, &brain).is_empty(), "{last}: read twice");
        }
    }

    #[test]
    fn a_step_is_read_as_soon_as_it_is_whole() {
        let brain = TempDir::new();
        let mut reader = reader(&brain, true);
        for (text, steps) in [
            (&STEP[0][..5], vec![]),
            (STEP[0][5..].trim_end(), vec![0]),
            ("\n", vec![]),
            (&format!("this is no step, just a line\n\n{}{}", STEP[1], &STEP[2][..9]), vec![1]),
            (&format!("{}{}", &STEP[2][9..], STEP[3]), vec![2, 3]),
        ] {
            append(&brain, text);
            assert_eq!(new_steps(&mut reader, &brain), steps, "after {text}");
        }
    }

    #[test]
    fn nothing_is_read_when_nobody_knows_which_steps_are_new() {
        let brain = TempDir::new();
        let path = transcript_file_path(&brain, "c");
        let (mut old, mut new) = (reader(&brain, false), reader(&brain, true));
        append(&brain, STEP[0]);
        assert!(new_steps(&mut old, &brain).is_empty(), "the steps of an old conversation may be old");
        assert_eq!(new_steps(&mut new, &brain), [0]);
        // The transcript gets shorter.
        std::fs::write(&path, "").unwrap();
        assert!(new_steps(&mut new, &brain).is_empty());
        append(&brain, &format!("{}{}", STEP[1], STEP[2]));
        assert!(new_steps(&mut new, &brain).is_empty());
        // Another file takes its place, at once or after a while.
        for at_once in [true, false] {
            let mut reader = reader(&brain, false);
            let other = path.with_extension("other");
            std::fs::write(&other, STEP.concat().repeat(3)).unwrap();
            if !at_once {
                std::fs::remove_file(&path).unwrap();
                assert!(new_steps(&mut reader, &brain).is_empty());
            }
            std::fs::rename(other, &path).unwrap();
            assert!(new_steps(&mut reader, &brain).is_empty(), "at once: {at_once}");
        }
    }

    /// A virus scanner, for example, may hold the file.
    #[cfg(windows)]
    #[test]
    fn a_transcript_that_is_locked_for_a_moment() {
        use std::os::windows::fs::OpenOptionsExt;
        let brain = TempDir::new();
        append(&brain, STEP[0]);
        let lock = || File::options().read(true).share_mode(0).open(transcript_file_path(&brain, "c")).unwrap();
        let mut running = reader(&brain, false);
        append(&brain, STEP[1]);
        let held = lock();
        assert!(new_steps(&mut running, &brain).is_empty());
        let mut starting = reader(&brain, true);
        drop(held);
        assert_eq!(new_steps(&mut running, &brain), [1], "it only had to wait");
        assert!(new_steps(&mut starting, &brain).is_empty(), "nobody knows what was there at the start");
    }
}
