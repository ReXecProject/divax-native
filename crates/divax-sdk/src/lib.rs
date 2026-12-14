//! `divax-sdk`: modular clean-room SDK for DivaX Native supporting custom songs (WAV, FLAC, Opus),
//! deep gameplay/audio/VFS hooks, dynamic Rust `cdylib` plugins, custom 2D scenes, and replacing
//! the in-game Cross-Save menu with a playable Custom Songs menu.

pub mod audio;
pub mod canvas;
pub mod custom_songs;
pub mod gameplay;
pub mod manager;
pub mod manifest;
pub mod plugin;
pub mod scene;
pub mod song;
pub mod vfs;

use thiserror::Error;

pub use audio::{AudioClip, AudioFormat, AudioPlayer, TARGET_SAMPLE_RATE};
pub use canvas::{Canvas2D, Color};
pub use custom_songs::{CustomGameplayScene, CustomSongsScene};
pub use gameplay::{GameplayEvent, GameplaySnapshot, Judgement};
pub use manager::ModManager;
pub use manifest::{ModEntryInfo, ModKind, ModManifest};
pub use plugin::{DivaXMod, ModContext, DIVAX_SDK_ABI_VERSION};
pub use scene::{Scene, SceneAction, SceneInput, SceneManager};
pub use song::{Chart, Difficulty, LoadedSong, Note, NoteKind, SongManifest};
pub use vfs::{VfsOverlay, VfsOverride, VfsPatch, VirtualFile};

/// Errors returned by `divax-sdk` decoders, loaders, and plugin management.
#[derive(Debug, Error)]
pub enum SdkError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("TOML parse error: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("manifest error: {0}")]
    Manifest(String),
    #[error("audio error: {0}")]
    Audio(String),
    #[error("invalid path: {0}")]
    InvalidPath(String),
    #[error("plugin load error: {0}")]
    Plugin(String),
}

pub type Result<T> = std::result::Result<T, SdkError>;

#[cfg(test)]
mod tests {
    use super::audio::{
        decode_bytes, encode_wav_pcm16, AudioFormat, AudioPlayer, TARGET_SAMPLE_RATE,
    };
    use super::custom_songs::{CustomGameplayScene, CustomSongsScene};
    use super::gameplay::{judge_timing_error, Judgement};
    use super::manager::ModManager;
    use super::scene::{Scene, SceneAction, SceneInput, SceneManager};
    use super::song::{load_song_dir, Chart, Difficulty, NoteKind, SongManifest};
    use super::vfs::{apply_cross_save_text_patch, normalize_guest_path, VfsOverlay, VfsOverride};
    use std::sync::Arc;

    fn ogg_crc(data: &[u8]) -> u32 {
        let mut crc: u32 = 0;
        for &b in data {
            crc ^= u32::from(b) << 24;
            for _ in 0..8 {
                crc = if crc & 0x8000_0000 != 0 {
                    (crc << 1) ^ 0x04C1_1DB7
                } else {
                    crc << 1
                };
            }
        }
        crc
    }

    fn build_ogg_page(header_type: u8, granule: u64, serial: u32, seq: u32, packets: &[&[u8]]) -> Vec<u8> {
        let mut segs = Vec::new();
        let mut payload = Vec::new();
        for pkt in packets {
            let mut remaining = pkt.len();
            while remaining >= 255 {
                segs.push(255u8);
                remaining -= 255;
            }
            segs.push(remaining as u8);
            payload.extend_from_slice(pkt);
        }
        let mut page = Vec::with_capacity(27 + segs.len() + payload.len());
        page.extend_from_slice(b"OggS");
        page.push(0); // stream version
        page.push(header_type);
        page.extend_from_slice(&granule.to_le_bytes());
        page.extend_from_slice(&serial.to_le_bytes());
        page.extend_from_slice(&seq.to_le_bytes());
        page.extend_from_slice(&0u32.to_le_bytes()); // CRC placeholder
        page.push(segs.len() as u8);
        page.extend_from_slice(&segs);
        page.extend_from_slice(&payload);
        let crc = ogg_crc(&page);
        page[22..26].copy_from_slice(&crc.to_le_bytes());
        page
    }

    fn build_minimal_ogg_opus() -> Vec<u8> {
        let opus_head: [u8; 19] = [
            b'O', b'p', b'u', b's', b'H', b'e', b'a', b'd', // magic
            1,    // version
            2,    // channels
            0, 0, // pre-skip = 0 so decoded frames stay intact
            0x80, 0xBB, 0x00, 0x00, // 48000 Hz
            0, 0, // output gain
            0, // mapping family
        ];
        let mut opus_tags = Vec::new();
        opus_tags.extend_from_slice(b"OpusTags");
        opus_tags.extend_from_slice(&5u32.to_le_bytes());
        opus_tags.extend_from_slice(b"divax");
        opus_tags.extend_from_slice(&0u32.to_le_bytes());

        // 20 ms CELT Fullband stereo silent frame (RFC 6716: 960 samples @ 48 kHz)
        let celt_frame = [0xFCu8, 0xFF, 0xFE];

        let mut ogg = Vec::new();
        ogg.extend_from_slice(&build_ogg_page(0x02, 0, 1, 0, &[&opus_head]));
        ogg.extend_from_slice(&build_ogg_page(0x00, 0, 1, 1, &[&opus_tags]));
        ogg.extend_from_slice(&build_ogg_page(0x04, 960, 1, 2, &[&celt_frame]));
        ogg
    }

    #[test]
    fn wav_decode_and_44100_to_48000_resample_and_player_mix() {
        let src_frames: Vec<[f32; 2]> = (0..441)
            .map(|i| {
                let s = (i as f32 / 441.0 * std::f32::consts::TAU).sin() * 0.5;
                [s, -s]
            })
            .collect();
        let wav = encode_wav_pcm16(&src_frames, 44_100);
        let clip = decode_bytes(wav, Some("wav")).expect("decode wav");
        assert_eq!(clip.format, AudioFormat::Wav);
        assert_eq!(clip.source_rate, 44_100);
        assert_eq!(clip.sample_rate, TARGET_SAMPLE_RATE);
        // ~480 frames after resampling 10 ms from 44.1 kHz to 48 kHz
        assert!((478..=482).contains(&clip.frames.len()), "got {}", clip.frames.len());

        let player = AudioPlayer::new();
        player.play(Arc::new(clip), false);
        let mut mix = vec![0i16; 200];
        player.mix_i16(&mut mix, 2);
        assert!(mix.iter().any(|&s| s != 0));
    }

    #[test]
    fn opus_decode_end_to_end_via_pure_rust_symphonia_opus() {
        let ogg_opus = build_minimal_ogg_opus();
        let clip = decode_bytes(ogg_opus, Some("opus")).expect("decode ogg opus");
        assert_eq!(clip.format, AudioFormat::Opus);
        assert_eq!(clip.sample_rate, TARGET_SAMPLE_RATE);
        assert_eq!(clip.frames.len(), 960);
    }

    #[test]
    fn format_detection_covers_wav_flac_and_opus() {
        assert_eq!(AudioFormat::from_extension("wav"), Some(AudioFormat::Wav));
        assert_eq!(AudioFormat::from_extension("FLAC"), Some(AudioFormat::Flac));
        assert_eq!(AudioFormat::from_extension("opus"), Some(AudioFormat::Opus));
        assert_eq!(AudioFormat::from_extension("ogg"), Some(AudioFormat::Opus));
        assert_eq!(AudioFormat::from_extension("mp3"), None);
    }

    #[test]
    fn song_manifest_and_chart_parse_and_sort_notes() {
        let dir = std::env::temp_dir().join(format!("divax-sdk-song-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let song_toml = r#"
id = "test_song"
title = "Electric Test"
artist = "DivaX"
charter = "Community"
bpm = 140.0
audio = "track.opus"

[[charts]]
difficulty = "extreme"
path = "extreme.toml"
level = 9
"#;
        let chart_toml = r#"
difficulty = "extreme"
level = 9.0
offset_secs = 0.0

[[notes]]
time_secs = 2.0
kind = "circle"

[[notes]]
time_secs = 1.0
kind = "triangle"
"#;
        std::fs::write(dir.join("song.toml"), song_toml).unwrap();
        std::fs::write(dir.join("extreme.toml"), chart_toml).unwrap();
        std::fs::write(dir.join("track.opus"), build_minimal_ogg_opus()).unwrap();

        let loaded = load_song_dir(&dir, "test_mod").expect("load song dir");
        assert_eq!(loaded.audio_format, AudioFormat::Opus);
        assert_eq!(loaded.charts.len(), 1);
        assert_eq!(loaded.charts[0].notes[0].kind, NoteKind::Triangle);
        assert_eq!(loaded.charts[0].notes[1].kind, NoteKind::Circle);

        let chart_json = Chart::parse_json(
            r#"{"difficulty":"hard","notes":[{"time_secs":1.5,"kind":"star"}]}"#,
        )
        .expect("parse json chart");
        assert_eq!(chart_json.difficulty, Difficulty::Hard);
        assert_eq!(chart_json.notes[0].kind, NoteKind::Star);

        let _ = SongManifest::parse_toml(song_toml).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vfs_overlay_and_cross_save_text_patch_preserve_lengths() {
        assert_eq!(normalize_guest_path("app0:\\rom\\str_en.bin"), "rom/str_en.bin");

        let mut overlay = VfsOverlay::new();
        overlay.enable_cross_save_menu_patch(true);
        overlay.insert_virtual_file("app0:/mods/hello.txt", b"hi".to_vec());
        assert_eq!(
            overlay.resolve("app0:/mods/hello.txt"),
            Some(VfsOverride::Bytes(b"hi".to_vec()))
        );

        let mut ascii = b"Menu: Cross-Save | CROSS-SAVE | Done".to_vec();
        let orig_len = ascii.len();
        let edits = overlay.patch_bytes("app0:/menu_strings.str", &mut ascii);
        assert_eq!(edits, 2);
        assert_eq!(ascii.len(), orig_len);
        assert_eq!(
            String::from_utf8(ascii).unwrap(),
            "Menu: CustomSong | CUSTOMSONG | Done"
        );

        let mut u16: Vec<u8> = "Cross-Save".encode_utf16().flat_map(|c| c.to_le_bytes()).collect();
        assert_eq!(apply_cross_save_text_patch(&mut u16), 1);
        let decoded: String = u16
            .chunks_exact(2)
            .map(|c| char::from_u32(u32::from(u16::from_le_bytes([c[0], c[1]]))).unwrap())
            .collect();
        assert_eq!(decoded, "CustomSong");
    }

    #[test]
    fn mod_manager_filters_disabled_and_orders_priority() {
        let root = std::env::temp_dir().join(format!("divax-sdk-mods-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mod_a = root.join("mod_a");
        let mod_b = root.join("mod_b");
        std::fs::create_dir_all(&mod_a).unwrap();
        std::fs::create_dir_all(&mod_b).unwrap();
        std::fs::write(mod_a.join("mod.toml"), "id = \"a\"\nname = \"Alpha\"\n").unwrap();
        std::fs::write(mod_b.join("mod.toml"), "id = \"b\"\nname = \"Beta\"\n").unwrap();

        let entries = ModManager::discover_entries(
            &root,
            &["a".into()],
            &["b".into(), "a".into()],
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, "b");
        assert!(entries[0].enabled);
        assert_eq!(entries[1].id, "a");
        assert!(!entries[1].enabled);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn scene_manager_custom_songs_and_gameplay_judging() {
        assert_eq!(judge_timing_error(0.015), Some(Judgement::Cool));
        assert_eq!(judge_timing_error(0.060), Some(Judgement::Good));
        assert_eq!(judge_timing_error(0.110), Some(Judgement::Safe));

        let dir = std::env::temp_dir().join(format!("divax-sdk-scene-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let wav = encode_wav_pcm16(&[[0.1, 0.1]; 48_000], 48_000);
        std::fs::write(dir.join("song.wav"), &wav).unwrap();
        std::fs::write(
            dir.join("song.toml"),
            "id=\"s1\"\ntitle=\"Stage\"\naudio=\"song.wav\"\n[[charts]]\ndifficulty=\"normal\"\npath=\"c.toml\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("c.toml"),
            "difficulty=\"normal\"\n[[notes]]\ntime_secs=0.5\nkind=\"cross\"\n",
        )
        .unwrap();

        let loaded = load_song_dir(&dir, "s1").unwrap();
        let clip = Arc::new(decode_bytes(wav, Some("wav")).unwrap());
        let mut gameplay = CustomGameplayScene::new(loaded.clone(), loaded.charts[0].clone(), clip);
        let hit = gameplay.try_hit_note(NoteKind::Cross, 0.505);
        assert_eq!(hit.map(|h| h.0), Some(Judgement::Cool));
        assert_eq!(gameplay.combo, 1);
        assert!(gameplay.score >= 500);

        let audio = AudioPlayer::new();
        let mut mgr = SceneManager::new();
        mgr.push(Box::new(CustomSongsScene::new(vec![loaded])), &audio);
        assert_eq!(mgr.active_id(), Some("custom-songs"));
        let overlay = mgr.overlay(320, 180).expect("overlay");
        assert_eq!(overlay.pixels.len(), 320 * 180 * 4);
        assert!(matches!(
            Scene::update(
                &mut CustomSongsScene::new(Vec::new()),
                &SceneInput {
                    cancel: true,
                    ..SceneInput::default()
                },
                &audio
            ),
            SceneAction::Pop
        ));
        mgr.clear(&audio);
        assert!(mgr.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
