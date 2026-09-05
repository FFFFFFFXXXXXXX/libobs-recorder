#[cfg_attr(feature = "specta", derive(specta::Type))]
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq)]
pub enum AudioSource {
    /// no audio
    NONE,
    /// only the audio of the window that is being captured
    APPLICATION,
    /// the default audio output of the pc
    SYSTEM,
    /// the default audio input and output of the pc
    ALL,
}

/// One capturable audio stream.
///
/// ninja-recorder fork: added alongside the legacy `AudioSource` above so a
/// recording can carry several *separate* audio tracks rather than one
/// mixdown. `AudioSource` still works and still means what it did; a caller
/// that sets `audio_tracks` opts into the multi-track path instead.
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub enum AudioTrackSource {
    /// Per-application audio (`wasapi_process_output_capture`). `None`
    /// targets the window being captured; `Some(exe)` targets another
    /// process by executable name — which is how Discord is captured, since
    /// its window title follows whatever channel is open.
    Application { exe: Option<String> },
    /// An output device's loopback (`wasapi_output_capture`). `None` =
    /// the default output.
    Output { device_id: Option<String> },
    /// An input device (`wasapi_input_capture`). `None` = the default input,
    /// which libobs resolves as the default *communications* device.
    Input { device_id: Option<String> },
}

/// One audio track in the output file, mixing one or more sources.
///
/// Order is significant: track 0 is written as the file's default audio
/// track. `name` becomes the stream's `title` metadata in the mp4.
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct AudioTrack {
    pub name: String,
    pub sources: Vec<AudioTrackSource>,
}
