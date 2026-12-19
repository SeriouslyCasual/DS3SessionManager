//! The two short sounds for alerts: made here as plain tones, so there is
//! no sound file, and played by Windows (`PlaySoundW`, from memory, without
//! waiting). Off unless switched on (Settings, Alerts).

use std::sync::OnceLock;
use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
use windows::core::PCWSTR;

/// Which sound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sound {
    /// A safety alert: two notes, falling.
    Safety,
    /// A lag alert: one low note.
    Lag,
}

/// Samples per second.
const RATE: u32 = 22_050;
/// The loudest sample, of 1: quiet beside a game.
const LEVEL: f32 = 0.22;
/// How long a note swells before it fades, seconds.
const ATTACK_S: f32 = 0.008;

/// The notes of a sound: (frequency in Hz, length in seconds).
const fn notes(sound: Sound) -> &'static [(f32, f32)] {
    match sound {
        Sound::Safety => &[(659.26, 0.11), (493.88, 0.16)],
        Sound::Lag => &[(440.0, 0.16)],
    }
}

/// The samples of a sound: each note a sine that swells quickly and fades
/// to nothing, so there is no click at either end.
fn samples(sound: Sound) -> Vec<i16> {
    let mut out = Vec::new();
    for &(hz, secs) in notes(sound) {
        let n = (secs * RATE as f32) as usize;
        for i in 0..n {
            let t = i as f32 / RATE as f32;
            let swell = (t / ATTACK_S).min(1.0);
            let fade = 1.0 - i as f32 / n as f32;
            let wave = (std::f32::consts::TAU * hz * t).sin();
            out.push((wave * swell * fade * fade * LEVEL * f32::from(i16::MAX)) as i16);
        }
    }
    out
}

/// A WAV file (16 bits, one channel) of these samples.
fn wav(samples: &[i16]) -> Vec<u8> {
    let data = samples.len() as u32 * 2;
    let mut out = Vec::with_capacity(44 + data as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    // PCM, one channel.
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&RATE.to_le_bytes());
    // Bytes per second, bytes per sample, bits per sample.
    out.extend_from_slice(&(RATE * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// The sound's file, made once and kept for the life of the program
/// (Windows plays from this memory after the call has returned).
fn file(sound: Sound) -> &'static [u8] {
    static SAFETY: OnceLock<Vec<u8>> = OnceLock::new();
    static LAG: OnceLock<Vec<u8>> = OnceLock::new();
    let cell = match sound {
        Sound::Safety => &SAFETY,
        Sound::Lag => &LAG,
    };
    cell.get_or_init(|| wav(&samples(sound)))
}

/// Play a sound without waiting for it. One that is still playing is cut
/// off by the next.
pub fn play(sound: Sound) {
    let file = file(sound);
    // SAFETY: with `SND_MEMORY` the first argument is the address of a WAV
    // file in memory, not a name; the file is a static that is never freed
    // or changed, as playing without waiting requires.
    unsafe {
        let _ = PlaySoundW(
            PCWSTR(file.as_ptr().cast()),
            None,
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_sound_is_a_short_quiet_wav_file() {
        for sound in [Sound::Safety, Sound::Lag] {
            let s = samples(sound);
            let secs = s.len() as f32 / RATE as f32;
            assert!((0.1..0.5).contains(&secs), "{sound:?}: {secs} s");
            // No click: it starts and ends at nothing, and stays quiet.
            assert_eq!(s[0], 0);
            assert!(s.last().unwrap().abs() < 40);
            let peak = s.iter().map(|v| v.unsigned_abs()).max().unwrap();
            assert!(peak > 2000 && f32::from(peak) <= LEVEL * 32768.0);

            let f = file(sound);
            assert_eq!(&f[..4], b"RIFF");
            assert_eq!(&f[8..16], b"WAVEfmt ");
            assert_eq!(&f[36..40], b"data");
            let riff = u32::from_le_bytes(f[4..8].try_into().unwrap()) as usize;
            let data = u32::from_le_bytes(f[40..44].try_into().unwrap()) as usize;
            assert_eq!(riff + 8, f.len());
            assert_eq!(data, s.len() * 2);
            assert_eq!(f.len(), 44 + data);
        }
    }
}
