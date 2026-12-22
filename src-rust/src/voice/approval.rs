//! Only microphone packets received during the current read review reach
//! Whisper. Never interpret Gemini transcripts, tool arguments or output.
use super::Runtime;
use base64::{engine::general_purpose::STANDARD, Engine};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{io::AsyncWriteExt, process::Command, task::JoinHandle};
use tokio_util::sync::CancellationToken;

fn installation() -> Option<(&'static Path, PathBuf)> {
    let cli = [
        "/opt/homebrew/bin/whisper-cli",
        "/usr/local/bin/whisper-cli",
    ]
    .into_iter()
    .map(Path::new)
    .find(|p| p.is_file())?;
    let model = dirs::home_dir()?.join(".cache/whisper-models/ggml-base.en.bin");
    model.is_file().then_some((cli, model))
}

pub(crate) fn available() -> bool {
    installation().is_some()
}

/// The microphone cannot tell the user from a video, a call or another person,
/// so speech can only refuse a card. Approval takes a click.
fn declines(text: &str) -> bool {
    matches!(
        text.trim()
            .trim_end_matches(['.', '!'])
            .to_ascii_lowercase()
            .as_str(),
        "no" | "stop"
            | "hover no"
            | "hover, no"
            | "hover stop"
            | "hover, stop"
            | "hover cancel"
            | "hover, cancel"
    )
}

/// Act on one transcribed utterance for the card it was heard under.
pub(crate) fn hear(rt: &Runtime, session: &str, nonce: &str, said: &str) {
    if declines(said) && rt.voice_review(session).as_deref() == Some(nonce) {
        let _ = rt.respond(nonce, false);
    }
}

async fn recognize(pcm: Vec<u8>) -> Option<String> {
    let (cli, model) = installation()?;
    // 16 kHz mono PCM16 WAV on stdin. No audio or transcript files.
    let size = pcm.len() as u32;
    let mut wav = b"RIFF".to_vec();
    wav.extend((size + 36).to_le_bytes());
    wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\x00\x7d\0\0\x02\0\x10\0data");
    wav.extend(size.to_le_bytes());
    wav.extend(pcm);
    let mut child = Command::new(cli)
        .env_clear()
        .arg("-m")
        .arg(model)
        .args(["-f", "-", "-otxt", "-of", "-", "-np", "-nt", "-ng"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    child.stdin.take()?.write_all(&wav).await.ok()?;
    let out = child.wait_with_output().await.ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

#[derive(Default)]
pub(super) struct Capture {
    nonce: String,
    last: Option<Instant>,
    audio: Utterance,
    task: Option<JoinHandle<()>>,
}

impl Capture {
    pub(super) fn reset(&mut self) {
        if !self.nonce.is_empty() {
            *self = Self::default();
        }
    }
    pub(super) fn start(&mut self, nonce: &str) -> bool {
        if self.nonce == nonce {
            return false;
        }
        self.reset();
        self.nonce = nonce.to_owned();
        self.audio.skip = 15;
        true
    }
    pub(super) fn feed(
        &mut self,
        packet: &str,
        rt: &Arc<Runtime>,
        session: &str,
        life: &CancellationToken,
    ) {
        if self.task.as_ref().is_some_and(|t| !t.is_finished()) {
            return;
        }
        if self
            .last
            .is_some_and(|at| at.elapsed() > Duration::from_millis(300))
        {
            self.audio = Utterance::default();
        }
        self.last = Some(Instant::now());
        let Ok(frame) = STANDARD.decode(packet) else {
            return;
        };
        let Some(pcm) = self.audio.push(&frame) else {
            return;
        };
        let (rt, session, nonce, life) = (
            rt.clone(),
            session.to_owned(),
            self.nonce.clone(),
            life.clone(),
        );
        self.task = Some(tokio::spawn(async move {
            let result = tokio::select! {
                _ = life.cancelled() => return,
                result = tokio::time::timeout(Duration::from_secs(6), recognize(pcm)) => result,
            };
            if let Ok(Some(said)) = result {
                if !life.is_cancelled() {
                    hear(&rt, &session, &nonce, &said);
                }
            }
        }));
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[derive(Default)]
struct Utterance {
    pcm: Vec<u8>,
    voiced: usize,
    quiet: usize,
    skip: usize,
}

impl Utterance {
    fn push(&mut self, frame: &[u8]) -> Option<Vec<u8>> {
        // 20 ms packets from input-worklet. Discard long speech in full,
        // so the tail of a sentence cannot become a standalone approval.
        const FRAME: usize = 640;
        if frame.len() != FRAME {
            *self = Self::default();
            return None;
        }
        if self.skip > 0 {
            self.skip -= 1;
            return None;
        }
        let energy: i64 = frame
            .as_chunks::<2>()
            .0
            .iter()
            .map(|s| i64::from(i16::from_le_bytes(*s)).pow(2))
            .sum();
        if energy > 320 * 200 * 200 {
            self.voiced += 1;
            self.quiet = 0;
        } else if self.voiced == 0 {
            if self.pcm.len() >= FRAME * 8 {
                self.pcm.drain(..FRAME);
            }
        } else {
            self.quiet += 1;
        }
        if self.pcm.len() <= FRAME * 200 {
            self.pcm.extend(frame);
        }
        if self.quiet < 25 {
            return None;
        }
        let segment = std::mem::take(self);
        (segment.voiced >= 8 && segment.pcm.len() <= FRAME * 200).then_some(segment.pcm)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_complete_refusal_is_a_command() {
        for text in ["Hover cancel!", "Hover, stop.", "No.", "Stop", " hover no "] {
            assert!(declines(text), "{text}");
        }
        for text in [
            "Hover, approve.",
            "yes",
            "approve",
            "no problem",
            "don't stop",
            "say Hover cancel",
            "Hover approve or cancel",
        ] {
            assert!(!declines(text), "{text}");
        }
    }

    #[test]
    fn discards_long_speech_and_resets_for_new_cards() {
        let mut c = Capture::default();
        assert!(c.start("one"));
        for _ in 0..240 {
            assert!(c.audio.push(&[42; 640]).is_none());
        }
        for _ in 0..26 {
            assert!(c.audio.push(&[0; 640]).is_none());
        }
        for _ in 0..15 {
            c.audio.push(&[42; 640]);
        }
        assert!(!c.start("one"));
        assert!(c.start("two"));
        assert!(c.audio.pcm.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires local Whisper and synthetic mono 16k PCM fixtures"]
    async fn local_spoken_answers() {
        let dir = PathBuf::from(std::env::var_os("HOVER_SYNTHETIC_PCM").unwrap());
        for (file, expected) in [("approve", false), ("cancel", true), ("negative", false)] {
            let mut pcm = std::fs::read(dir.join(file)).unwrap();
            pcm.extend(vec![0; 32000]);
            let mut audio = Utterance::default();
            let segment = pcm.chunks(640).find_map(|frame| audio.push(frame)).unwrap();
            let said = recognize(segment).await.unwrap();
            assert_eq!(declines(&said), expected, "{file}: {said}");
        }
    }
}
