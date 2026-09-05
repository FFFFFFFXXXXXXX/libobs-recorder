pub use adapter::{Adapter, AdapterId, AdapterType};
pub use audio::{AudioSource, AudioTrack, AudioTrackSource};
pub use encoders::Encoder;
pub use framerate::Framerate;
pub use rate_control::RateControl;
pub use resolution::{Resolution, StdResolution};
pub use window::Window;

mod adapter;
mod audio;
mod encoders;
mod framerate;
mod rate_control;
mod resolution;
mod window;

#[cfg_attr(feature = "specta", derive(specta::Type))]
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct RecorderSettings {
    /// ID of GPU
    pub(crate) window: Window,
    pub(crate) input_resolution: Resolution,
    pub(crate) output_resolution: Resolution,
    pub(crate) output_path: String,
    pub(crate) framerate: Option<Framerate>,
    pub(crate) rate_control: Option<RateControl>,
    pub(crate) audio_source: Option<AudioSource>,
    /// ninja-recorder fork: multi-track audio. When set, this wins over
    /// `audio_source` — each entry becomes its own track in the output file.
    /// `#[serde(default)]` so an older `extprocess_recorder.exe` can still
    /// parse settings from a newer host (it will fall back to
    /// `audio_source`), which matters because the worker binary is staged
    /// out-of-band from the app that talks to it.
    #[serde(default)]
    pub(crate) audio_tracks: Option<Vec<AudioTrack>>,
    pub(crate) encoder: Option<Encoder>,
}

impl RecorderSettings {
    pub fn new(
        window: Window,
        input_resolution: impl Into<Resolution>,
        output_resolution: impl Into<Resolution>,
        output_path: impl AsRef<std::path::Path>,
    ) -> Self {
        let input_resolution = input_resolution.into();
        let output_resolution = output_resolution.into();
        let output_path = output_path
            .as_ref()
            .to_str()
            .expect("expected unicode path")
            .to_string();

        Self {
            window,
            input_resolution,
            output_resolution,
            output_path,
            framerate: None,
            rate_control: None,
            audio_source: None,
            audio_tracks: None,
            encoder: None,
        }
    }

    pub fn set_window(&mut self, window: Window) {
        self.window = window;
    }

    pub fn get_window(&self) -> &Window {
        &self.window
    }

    pub fn set_input_resolution(&mut self, size: impl Into<Resolution>) {
        self.input_resolution = size.into();
    }

    pub fn get_input_resolution(&self) -> &Resolution {
        &self.input_resolution
    }

    pub fn set_output_resolution(&mut self, resolution: impl Into<Resolution>) {
        self.output_resolution = resolution.into();
    }

    pub fn get_output_resolution(&self) -> &Resolution {
        &self.output_resolution
    }

    pub fn set_output_path(&mut self, output_path: impl Into<String>) {
        self.output_path = output_path.into();
    }

    pub fn get_output_path(&self) -> &str {
        self.output_path.as_str()
    }

    pub fn set_framerate(&mut self, framerate: Framerate) {
        self.framerate = Some(framerate);
    }

    pub fn get_framerate(&self) -> Option<&Framerate> {
        self.framerate.as_ref()
    }

    pub fn set_rate_control(&mut self, rate_control: RateControl) {
        self.rate_control = Some(rate_control);
    }

    pub fn get_rate_control(&self) -> Option<&RateControl> {
        self.rate_control.as_ref()
    }

    pub fn set_audio_source(&mut self, record_audio: AudioSource) {
        self.audio_source = Some(record_audio);
    }

    pub fn get_audio_source(&self) -> Option<&AudioSource> {
        self.audio_source.as_ref()
    }

    pub fn set_audio_tracks(&mut self, tracks: Vec<AudioTrack>) {
        self.audio_tracks = Some(tracks);
    }

    pub fn get_audio_tracks(&self) -> Option<&[AudioTrack]> {
        self.audio_tracks.as_deref()
    }

    /// The tracks to record, resolving the legacy `audio_source` field for
    /// callers that haven't moved to `audio_tracks`. One place so the
    /// recorder never has to know which of the two the caller used.
    pub(crate) fn resolved_audio_tracks(&self) -> Vec<AudioTrack> {
        if let Some(tracks) = &self.audio_tracks {
            return tracks.clone();
        }
        let one = |name: &str, source| AudioTrack {
            name: name.to_string(),
            sources: vec![source],
        };
        match self.audio_source.unwrap_or(AudioSource::APPLICATION) {
            AudioSource::NONE => Vec::new(),
            AudioSource::APPLICATION => {
                vec![one("Application", AudioTrackSource::Application { exe: None })]
            }
            AudioSource::SYSTEM => vec![one("Desktop", AudioTrackSource::Output { device_id: None })],
            // Historically a single mixdown of desktop + mic, so it stays
            // one track rather than silently becoming two.
            AudioSource::ALL => vec![AudioTrack {
                name: "All".to_string(),
                sources: vec![
                    AudioTrackSource::Output { device_id: None },
                    AudioTrackSource::Input { device_id: None },
                ],
            }],
        }
    }

    pub fn set_encoder(&mut self, encoder: Encoder) {
        self.encoder = Some(encoder);
    }

    pub fn get_encoder(&self) -> Option<&Encoder> {
        self.encoder.as_ref()
    }
}
