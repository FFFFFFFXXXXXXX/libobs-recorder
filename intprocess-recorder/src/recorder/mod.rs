use std::cell::Cell;
use std::ffi::CStr;
use std::os::raw::{c_char, c_int};
use std::ptr::{null_mut, NonNull};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::thread::{self, ThreadId};
use std::time::Duration;

use crate::settings::{
    Adapter, AdapterId, AudioTrackSource, Encoder, Framerate, RateControl, RecorderSettings,
    Resolution,
};
use get::Get;
use obs_data::ObsData;

// Diagnostics go to stdout, which in the worker is the IPC pipe: the master logs any line that isn't a response.
// `println!` panics when that write fails, and it fails whenever the master has gone away (an installer closing
// the app, say) - so a line of logging could turn a clean shutdown into a crash. These drop the error instead.
macro_rules! out {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}
macro_rules! err_out {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

mod get;
pub(crate) mod obs_data;

#[cfg(target_os = "windows")]
const GRAPHICS_MODULE: &str = "libobs-d3d11.dll";
#[cfg(not(target_os = "windows"))]
const GRAPHICS_MODULE: &str = "libobs-opengl.dll";

// default asset paths
const DEFAULT_LIBOBS_DATA_PATH: &str = "./data/libobs/";
const DEFAULT_PLUGIN_BIN_PATH: &str = "./obs-plugins/64bit/";
const DEFAULT_PLUGIN_DATA_PATH: &str = "./data/obs-plugins/%module%/";

// define null terminated libobs object names for ffi
const OUTPUT: *const i8 = c"output".as_ptr().cast();
const VIDEO_ENCODER: *const i8 = c"video_encoder".as_ptr().cast();
const VIDEO_SOURCE: *const i8 = c"video_source".as_ptr().cast();

// ninja-recorder fork: one AAC encoder per output track, and a fourth audio
// source for capturing a *named* application (Discord) separately from the
// captured window's own audio.
//
// `obs_audio_encoder_create` takes its mixer index at creation and there is
// no setter, so encoder `i` permanently reads mix `i`. That fixes the whole
// scheme: encoder i <-> mix i <-> output track i, and what varies per
// recording is which sources feed which mix (a bitmask), not the wiring.
const MAX_TRACKS: usize = 4;
const AUDIO_ENCODER_NAMES: [*const i8; MAX_TRACKS] = [
    c"audio_encoder0".as_ptr().cast(),
    c"audio_encoder1".as_ptr().cast(),
    c"audio_encoder2".as_ptr().cast(),
    c"audio_encoder3".as_ptr().cast(),
];

/// Index into `InpRecorder::audio_sources`, and the offset from
/// `AUDIO_CHANNEL_FIRST` for each one's libobs output channel.
const SOURCE_WINDOW_APP: usize = 0;
const SOURCE_OUTPUT: usize = 1;
const SOURCE_INPUT: usize = 2;
const SOURCE_NAMED_APP: usize = 3;
const NUM_AUDIO_SOURCES: usize = 4;

const AUDIO_SOURCE_NAMES: [*const i8; NUM_AUDIO_SOURCES] = [
    c"audio_source1".as_ptr().cast(),
    c"audio_source2".as_ptr().cast(),
    c"audio_source3".as_ptr().cast(),
    c"audio_source4".as_ptr().cast(),
];

// libobs output channel assignments
const VIDEO_CHANNEL: u32 = 0;
const AUDIO_CHANNEL_FIRST: u32 = 1;

static LIBOBS_THREAD: OnceLock<ThreadId> = OnceLock::new();
static LIBOBS_SHUTDOWN: AtomicBool = AtomicBool::new(false);

// stores how many instances of Recorder exist in each thread
// it is only possible to create instances of Recorder on one thread due to LIBOBS_THREAD
//
// these are thread local so I don't have to make them thread-safe
thread_local! {
    static REF_COUNT: Cell<u32> = const { Cell::new(0) };
    static CURRENT_ENCODER: Cell<Encoder> = const { Cell::new(Encoder::OBS_X264) };
}

type PhantomUnsync = std::marker::PhantomData<Cell<()>>;
type PhantomUnsend = std::marker::PhantomData<*mut ()>;

pub struct InpRecorder {
    output: NonNull<libobs_sys::obs_output>,
    video_encoder: Cell<NonNull<libobs_sys::obs_encoder>>,
    audio_encoders: [NonNull<libobs_sys::obs_encoder>; MAX_TRACKS],
    video_source: NonNull<libobs_sys::obs_source>,
    audio_sources: [NonNull<libobs_sys::obs_source>; NUM_AUDIO_SOURCES],

    _phantom: std::marker::PhantomData<(PhantomUnsend, PhantomUnsync)>,
}

// implement associated functions
impl InpRecorder {
    /// # Panics
    /// Panics if the libobs initialization sequence fails.
    ///
    /// This can happen because the necessary DLLs are missing or some other necessary files can not be found.
    /// If the `initialize` function runs once without panicking for a certain environment (DLLs, config files, ...)
    /// it is garuanteed to never panic as long as the environment stays the same. If it does it is a bug.
    pub fn initialize(
        libobs_data_path: Option<&str>,
        plugin_bin_path: Option<&str>,
        plugin_data_path: Option<&str>,
    ) -> Result<(), &'static str> {
        // libobs currently cant be reinitialized after being shutdown
        // I assume this is a limitation of libobs
        if LIBOBS_SHUTDOWN.load(Ordering::Acquire) {
            return Err("libobs has already been shut down");
        }

        if LIBOBS_THREAD.get().is_some() {
            return Err("libobs has already been initialized");
        }

        LIBOBS_THREAD.get_or_init(|| {
            if let Err(e) = Self::init_internal(libobs_data_path, plugin_bin_path, plugin_data_path) {
                out!("Error initializing libobs: {e}");
                panic!("Error initializing libobs: {e}");
            }

            thread::current().id()
        });

        out!("libobs {} initialized", libobs_sys::VERSION);

        Ok(())
    }

    fn init_internal(
        libobs_data_path: Option<&str>,
        plugin_bin_path: Option<&str>,
        plugin_data_path: Option<&str>,
    ) -> Result<(), &'static str> {
        // set defaults in case no arguments were provided
        let libobs_data_path = libobs_data_path.unwrap_or(DEFAULT_LIBOBS_DATA_PATH);
        let plugin_bin_path = plugin_bin_path.unwrap_or(DEFAULT_PLUGIN_BIN_PATH);
        let plugin_data_path = plugin_data_path.unwrap_or(DEFAULT_PLUGIN_DATA_PATH);

        // INITIALIZE
        let mut get = Get::new();

        if unsafe { !libobs_sys::obs_startup(get.c_str("en-US"), null_mut(), null_mut()) } {
            return Err("libobs startup failed");
        }

        let default_fps = Framerate::new(30, 1);
        let default_size = Resolution::new(1920, 1080);
        unsafe { libobs_sys::obs_add_data_path(get.c_str(libobs_data_path)) };
        Self::reset_video(default_size, default_size, default_fps).expect("unable to initialize video");
        Self::reset_audio().expect("unable to initialize audio");

        unsafe {
            libobs_sys::obs_add_module_path(get.c_str(plugin_bin_path), get.c_str(plugin_data_path));
            libobs_sys::obs_load_all_modules();
            libobs_sys::obs_post_load_modules();
            libobs_sys::obs_log_loaded_modules();
        }

        // CREATE OUTPUT
        //
        // `muxer_settings` enables fragmented MP4 (moov atom written up
        // front instead of finalized at stop time) so a crash mid-recording
        // still leaves a playable file instead of a truncated, unreadable
        // one. ninja-recorder fork: see DEVELOPMENT.md §2.2.
        let mut data = ObsData::new();
        data.set_string("path", "./recording.mp4");
        data.set_string("muxer_settings", "movflags=frag_keyframe+empty_moov+default_base_moof");
        let output =
            unsafe { libobs_sys::obs_output_create(get.c_str("ffmpeg_muxer"), OUTPUT, data.as_ptr(), null_mut()) };

        // choose 'best' encoder
        let encoders = Self::get_available_encoders_internal();
        if encoders.is_empty() {
            return Err("no encoder available");
        }
        let current_encoder = *encoders.first().unwrap();
        Self::set_current_encoder(current_encoder);

        // CREATE VIDEO ENCODER
        let mut get = Get::new();
        let data: ObsData = current_encoder.settings(RateControl::default());
        let video_encoder = unsafe {
            libobs_sys::obs_video_encoder_create(
                get.c_str(current_encoder.id()),
                VIDEO_ENCODER,
                data.as_ptr(),
                null_mut(),
            )
        };
        unsafe {
            libobs_sys::obs_encoder_set_video(video_encoder, libobs_sys::obs_get_video());
            libobs_sys::obs_output_set_video_encoder(output, video_encoder);
        }

        // CREATE VIDEO SOURCE
        //
        // ninja-recorder fork: upstream uses `game_capture`, which hooks
        // (DLL-injects) the target process to read its swapchain. That is
        // exactly the behavior Riot Vanguard's kernel anti-cheat exists to
        // detect and can flag accounts for. We use `window_capture` forced
        // to method=2 (Windows.Graphics.Capture) instead: DWM composited-
        // frame capture, no injection, no hooks. See DEVELOPMENT.md §1.1/§2.2.
        let mut data = ObsData::new();
        data.set_string("window", "");
        data.set_int("method", 2i64); // METHOD_WGC (obs-studio plugins/win-capture/window-capture.c)
        data.set_int("priority", 2i64); // WINDOW_PRIORITY_EXE — match by process name, locale-independent
        data.set_bool("cursor", true);
        data.set_bool("client_area", true);
        let video_source = unsafe {
            libobs_sys::obs_source_create(
                get.c_str("window_capture"),
                VIDEO_SOURCE,
                data.as_ptr(),
                std::ptr::null_mut(),
            )
        };
        unsafe { libobs_sys::obs_set_output_source(VIDEO_CHANNEL, video_source) };

        // CREATE AUDIO ENCODERS
        //
        // ninja-recorder fork: one per output track instead of one shared
        // mixdown. The 4th argument is the mixer index, and libobs offers no
        // setter for it — so this binding is permanent and encoder `i` is
        // track `i` for the life of the process. Which sources reach a given
        // track is decided per-recording in `configure` by bitmask instead.
        for (i, name) in AUDIO_ENCODER_NAMES.iter().enumerate() {
            let mut data = ObsData::new();
            data.set_int("bitrate", 160);
            let encoder = unsafe {
                libobs_sys::obs_audio_encoder_create(
                    get.c_str("ffmpeg_aac"),
                    *name,
                    data.as_ptr(),
                    i, // mixer index == output track index
                    null_mut(),
                )
            };
            if encoder.is_null() {
                return Err("failed to create an audio encoder");
            }
            unsafe { libobs_sys::obs_encoder_set_audio(encoder, libobs_sys::obs_get_audio()) };
        }

        // Bind track 0 up front so a caller that never calls `configure`
        // still records audio, as it did before multi-track existed.
        unsafe {
            let encoder = libobs_sys::obs_get_encoder_by_name(AUDIO_ENCODER_NAMES[0]);
            libobs_sys::obs_output_set_audio_encoder(output, encoder, 0);
        }

        // CREATE AUDIO SOURCES
        //
        // Four, in `SOURCE_*` order: the captured window's own audio, desktop
        // loopback, an input device, and a *named* application (Discord).
        // The last is the fork's addition — one process-capture source can
        // only follow one target, so capturing game and Discord separately
        // needs two.
        //
        // `priority = 2` is WINDOW_PRIORITY_EXE: match by executable, not by
        // window title. Upstream left this unset on the process-capture
        // source while setting it on the *video* source, which means game
        // audio silently failed to match on a non-English client. Discord
        // needs it for a different reason — it retitles itself to whatever
        // channel is open.
        //
        // A null here is not fatal on its own: `wasapi_process_output_capture`
        // needs Win10 2004+ and is still flagged beta in OBS 30.x, and a
        // machine without it should lose per-app audio, not all recording.
        // `get_handle` is what turns a missing source into a hard error, so
        // report it here where the reason is still known.
        for (i, name) in AUDIO_SOURCE_NAMES.iter().enumerate() {
            let mut data = ObsData::new();
            let id = match i {
                SOURCE_WINDOW_APP | SOURCE_NAMED_APP => {
                    data.set_int("priority", 2i64);
                    "wasapi_process_output_capture"
                }
                SOURCE_OUTPUT => {
                    data.set_string("device_id", "default");
                    "wasapi_output_capture"
                }
                _ => {
                    data.set_string("device_id", "default");
                    "wasapi_input_capture"
                }
            };
            let source = unsafe {
                libobs_sys::obs_source_create(get.c_str(id), *name, data.as_ptr(), null_mut())
            };
            if source.is_null() {
                err_out!("[libobs] audio source '{id}' is unavailable on this system");
                return Err("failed to create an audio source");
            }
            // libobs defaults `audio_mixers` to 0xFF — every mix. Left
            // alone, each source would land on every track and all four
            // tracks would be identical. `configure` sets the real masks;
            // silence them until it does.
            unsafe { libobs_sys::obs_source_set_audio_mixers(source, 0) };
        }

        Ok(())
    }

    pub fn get_handle() -> Result<Self, &'static str> {
        Self::check_thread_initialized()?;

        unsafe {
            let output =
                NonNull::new(libobs_sys::obs_get_output_by_name(OUTPUT)).ok_or("got nullpointer instead of output")?;
            let video_encoder = Cell::new(
                NonNull::new(libobs_sys::obs_get_encoder_by_name(VIDEO_ENCODER))
                    .ok_or("got nullpointer instead of video encoder")?,
            );
            let mut audio_encoders = [NonNull::dangling(); MAX_TRACKS];
            for (i, name) in AUDIO_ENCODER_NAMES.iter().enumerate() {
                audio_encoders[i] = NonNull::new(libobs_sys::obs_get_encoder_by_name(*name))
                    .ok_or("got nullpointer instead of an audio encoder")?;
            }
            let video_source = NonNull::new(libobs_sys::obs_get_source_by_name(VIDEO_SOURCE))
                .ok_or("got nullpointer instead of video source")?;
            let mut audio_sources = [NonNull::dangling(); NUM_AUDIO_SOURCES];
            for (i, name) in AUDIO_SOURCE_NAMES.iter().enumerate() {
                audio_sources[i] = NonNull::new(libobs_sys::obs_get_source_by_name(*name))
                    .ok_or("got nullpointer instead of an audio source")?;
            }

            Self::increment_refcount();

            Ok(Self {
                output,
                video_encoder,
                audio_encoders,
                video_source,
                audio_sources,
                _phantom: std::marker::PhantomData,
            })
        }
    }

    pub fn shutdown() -> Result<(), &'static str> {
        Self::check_thread_initialized()?;

        if LIBOBS_SHUTDOWN.load(Ordering::Acquire) {
            return Ok(());
        }

        if REF_COUNT.get() > 0 {
            return Err("libobs can't be shut down due to existing Recorder instances");
        }

        unsafe { libobs_sys::obs_shutdown() };
        LIBOBS_SHUTDOWN.store(true, Ordering::Release);

        Ok(())
    }

    fn get_video_info() -> Result<libobs_sys::obs_video_info, &'static str> {
        let mut ovi = libobs_sys::obs_video_info::default();
        if unsafe { libobs_sys::obs_get_video_info(&mut ovi) } {
            Ok(ovi)
        } else {
            Err("Error video was not set! Maybe Recorder was not initialized?")
        }
    }

    fn reset_video(input_size: Resolution, output_size: Resolution, framerate: Framerate) -> Result<(), &'static str> {
        unsafe {
            let mut get = Get::new();
            let mut ovi = libobs_sys::obs_video_info {
                adapter: AdapterId::default(),
                graphics_module: get.c_str(GRAPHICS_MODULE),
                fps_num: framerate.num(),
                fps_den: framerate.den(),
                base_width: input_size.width(),
                base_height: input_size.height(),
                output_width: output_size.width(),
                output_height: output_size.height(),
                output_format: libobs_sys::video_format_VIDEO_FORMAT_NV12,
                gpu_conversion: true,
                colorspace: libobs_sys::video_colorspace_VIDEO_CS_709,
                range: libobs_sys::video_range_type_VIDEO_RANGE_DEFAULT,
                scale_type: libobs_sys::obs_scale_type_OBS_SCALE_LANCZOS,
            };

            // OBS_VIDEO_SUCCESS is 0, so casting it to c_int should be fine
            if libobs_sys::obs_reset_video(&mut ovi) != libobs_sys::OBS_VIDEO_SUCCESS as c_int {
                return Err("error on libobs reset video");
            }
        }

        Ok(())
    }

    /// only call this function once on startup
    /// resetting audio after initialisation crashes libobs
    fn reset_audio() -> Result<(), String> {
        let ai = libobs_sys::obs_audio_info {
            samples_per_sec: 44100,
            speakers: libobs_sys::speaker_layout_SPEAKERS_STEREO,
        };
        let ok = unsafe { libobs_sys::obs_reset_audio(&ai) };
        if !ok {
            return Err(String::from("error on libobs reset audio"));
        }
        Ok(())
    }

    fn get_available_encoders_internal() -> Vec<Encoder> {
        let adapter = Self::get_adapters_internal()
            .into_iter()
            .find(|e| e.id() == AdapterId::default())
            .expect("no adapters found?");

        // GET AVAILABLE ENCODERS
        let mut n = 0;
        let mut encoders = Vec::new();
        let mut ptr: *const c_char = unsafe { std::mem::zeroed() };
        while unsafe { libobs_sys::obs_enum_encoder_types(n, &mut ptr) } {
            n += 1;
            let cstring = unsafe { CStr::from_ptr(ptr) };
            if let Ok(enc) = cstring.to_str() {
                let Ok(enc) = Encoder::try_from(enc) else { continue };

                if enc.matches_adapter(&adapter) {
                    encoders.push(enc);
                }
            }
        }
        encoders.sort();
        encoders
    }

    fn get_adapters_internal() -> Vec<Adapter> {
        let mut adapters: Vec<Adapter> = Vec::new();

        unsafe extern "C" fn callback(
            vec: *mut ::std::os::raw::c_void,
            name: *const ::std::os::raw::c_char,
            id: u32,
        ) -> bool {
            let adapters = &mut *(vec as *mut Vec<Adapter>);
            adapters.push(Adapter::new(id, CStr::from_ptr(name).to_string_lossy().to_string()));

            true
        }

        unsafe {
            libobs_sys::obs_enter_graphics();
            libobs_sys::gs_enum_adapters(
                Some(callback),
                &mut adapters as *mut Vec<Adapter> as *mut ::std::os::raw::c_void,
            );
            libobs_sys::obs_leave_graphics();
        }

        adapters
    }

    fn check_thread_initialized() -> Result<(), &'static str> {
        match LIBOBS_THREAD.get() {
            Some(thread_id) if thread_id == &thread::current().id() => Ok(()),
            Some(_) => Err("wrong thread - libobs was initialized in another thread"),
            None => Err("libos has not been initialized yet"),
        }
    }

    fn set_current_encoder(encoder: Encoder) {
        CURRENT_ENCODER.set(encoder);
    }

    fn get_current_encoder() -> Encoder {
        CURRENT_ENCODER.with(Cell::get)
    }

    fn increment_refcount() {
        REF_COUNT.with(|cell| cell.set(cell.get() + 1));
    }

    fn decrement_refcount() {
        REF_COUNT.with(|cell| cell.set(cell.get() - 1));
    }
}

impl InpRecorder {
    pub fn start_recording(&mut self) -> Result<(), String> {
        out!("Recording Start: {}", unsafe { libobs_sys::bnum_allocs() });
        if self.is_recording() {
            Ok(()) // already recording
        } else {
            if unsafe { libobs_sys::obs_output_start(self.output.as_ptr()) } {
                return Ok(());
            }

            let error = unsafe {
                let err = libobs_sys::obs_output_get_last_error(self.output.as_ptr());
                if err.is_null() {
                    c"no error message"
                } else {
                    CStr::from_ptr(err)
                }
            };
            Err(error.to_str().unwrap_or("error message is invalid UTF-8").to_string())
        }
    }

    pub fn stop_recording(&mut self) {
        if self.is_recording() {
            unsafe { libobs_sys::obs_output_stop(self.output.as_ptr()) }
            out!("Recording Stop: {}", unsafe { libobs_sys::bnum_allocs() });
        }

        let now = std::time::Instant::now();
        loop {
            thread::sleep(Duration::from_millis(100));
            if !self.is_recording() {
                return;
            } else if now.elapsed().as_millis() > 3000 {
                unsafe { libobs_sys::obs_output_force_stop(self.output.as_ptr()) };
                return;
            }
        }
    }

    pub fn configure(&self, settings: &RecorderSettings) -> Result<(), &'static str> {
        if self.is_recording() {
            return Err("can't change settings while recording");
        }

        // set adapter, input_resolution, output_resolution, framerate
        let ovi = Self::get_video_info()?;

        let framerate = settings.framerate.unwrap_or(Framerate::new(30, 1));

        let video_reset_necessary = settings.input_resolution.width() != ovi.base_width
            || settings.input_resolution.height() != ovi.base_height
            || settings.output_resolution.width() != ovi.output_width
            || settings.output_resolution.height() != ovi.output_height
            || framerate.num() != ovi.fps_num
            || framerate.den() != ovi.fps_den;
        if video_reset_necessary {
            Self::reset_video(settings.input_resolution, settings.output_resolution, framerate)?;

            unsafe {
                // reconfigure video output pipeline after resetting the video backend
                libobs_sys::obs_encoder_set_video(self.video_encoder.get().as_ptr(), libobs_sys::obs_get_video());
                libobs_sys::obs_output_set_video_encoder(self.output.as_ptr(), self.video_encoder.get().as_ptr());
                libobs_sys::obs_set_output_source(VIDEO_CHANNEL, self.video_source.as_ptr());
            }
        }

        let available_encoders = Self::get_available_encoders_internal();
        if let Some(encoder) = settings.encoder {
            // check if the given encoder is available on the current adapter
            if !available_encoders.contains(&encoder) {
                return Err("encoder not available");
            }
        }

        // if no encoder was explicitly set, choose an available encoder
        let encoder = match settings.encoder {
            Some(encoder) => encoder,
            None => *available_encoders.first().ok_or("no encoders available")?,
        };

        let mut get = Get::new();

        // set output_path
        let mut data = ObsData::new();
        data.set_string("path", &settings.output_path);
        data.set_string("muxer_settings", "movflags=frag_keyframe+empty_moov+default_base_moof");
        unsafe { libobs_sys::obs_output_update(self.output.as_ptr(), data.as_ptr()) };

        // set video encoder
        Self::set_current_encoder(encoder);

        let data = encoder.settings(settings.rate_control.unwrap_or_default());
        let new_video_encoder = NonNull::new(unsafe {
            libobs_sys::obs_video_encoder_create(
                get.c_str(encoder.id()),
                get.c_str("video_encoder"),
                data.as_ptr(),
                null_mut(),
            )
        })
        .ok_or("unable to create video encoder")?;

        unsafe {
            libobs_sys::obs_encoder_set_video(new_video_encoder.as_ptr(), libobs_sys::obs_get_video());
            libobs_sys::obs_output_set_video_encoder(self.output.as_ptr(), new_video_encoder.as_ptr());
        }

        // replace and release old encoder
        let old_encoder = self.video_encoder.replace(new_video_encoder);
        unsafe { libobs_sys::obs_encoder_release(old_encoder.as_ptr()) };

        // set video source (window) — ninja-recorder fork: keep forcing WGC
        // (method=2) and cursor/client_area on every reconfigure, same as
        // `init_internal`. See the CREATE VIDEO SOURCE comment above.
        let mut data = ObsData::new();
        data.set_string("window", settings.window.get_libobs_window_id());
        data.set_int("method", 2i64);
        data.set_int("priority", 2i64);
        data.set_bool("cursor", true);
        data.set_bool("client_area", true);
        unsafe { libobs_sys::obs_source_update(self.video_source.as_ptr(), data.as_ptr()) };

        // SET AUDIO SOURCES AND TRACKS
        //
        // ninja-recorder fork: this used to route one `AudioSource` onto one
        // mixed-down track. It now walks the requested track list and builds
        // a per-source mixer bitmask — bit N set means "feed track N".
        //
        // A source can feed several mixes at once, which is what makes the
        // combined-mix-plus-stems layout cheap: game audio on both track 0
        // and track 1 is one extra bit, not a second capture.
        let tracks = settings.resolved_audio_tracks();
        let tracks = &tracks[..tracks.len().min(MAX_TRACKS)];

        let mut mixers = [0u32; NUM_AUDIO_SOURCES];
        for (track_idx, track) in tracks.iter().enumerate() {
            let bit = 1u32 << track_idx;
            for source in &track.sources {
                let source_idx = match source {
                    AudioTrackSource::Application { exe } => {
                        // `None` follows the window being captured; `Some`
                        // targets another process (Discord). They are
                        // different source objects because one process
                        // capture can only follow one target.
                        let (idx, window) = match exe {
                            None => (
                                SOURCE_WINDOW_APP,
                                settings.window.get_libobs_window_id().to_string(),
                            ),
                            // The process-capture source matches on the
                            // executable field of libobs' title:class:exe
                            // window id, and `priority = 2` (set at
                            // creation) makes that the field it uses.
                            Some(exe) => (SOURCE_NAMED_APP, format!("::{exe}")),
                        };
                        let mut data = ObsData::new();
                        data.set_string("window", &window);
                        data.set_int("priority", 2i64);
                        unsafe {
                            libobs_sys::obs_source_update(
                                self.audio_sources[idx].as_ptr(),
                                data.as_ptr(),
                            )
                        };
                        idx
                    }
                    AudioTrackSource::Output { device_id } => {
                        let mut data = ObsData::new();
                        data.set_string("device_id", device_id.as_deref().unwrap_or("default"));
                        unsafe {
                            libobs_sys::obs_source_update(
                                self.audio_sources[SOURCE_OUTPUT].as_ptr(),
                                data.as_ptr(),
                            )
                        };
                        SOURCE_OUTPUT
                    }
                    AudioTrackSource::Input { device_id } => {
                        let mut data = ObsData::new();
                        data.set_string("device_id", device_id.as_deref().unwrap_or("default"));
                        unsafe {
                            libobs_sys::obs_source_update(
                                self.audio_sources[SOURCE_INPUT].as_ptr(),
                                data.as_ptr(),
                            )
                        };
                        SOURCE_INPUT
                    }
                };
                mixers[source_idx] |= bit;
            }

            // Becomes the stream's `title` metadata in the mp4, so the
            // tracks are labelled for anyone opening the file in a normal
            // player rather than only inside our own review UI.
            unsafe {
                libobs_sys::obs_encoder_set_name(
                    self.audio_encoders[track_idx].as_ptr(),
                    get.c_str(track.name.as_str()),
                )
            };
        }

        for (i, mask) in mixers.iter().enumerate() {
            let source = self.audio_sources[i].as_ptr();
            unsafe { libobs_sys::obs_source_set_audio_mixers(source, *mask) };
            // Detach unused sources from their channel entirely — a source
            // with an empty mixer mask still runs (and holds its device)
            // otherwise.
            let attached = if *mask != 0 { source } else { null_mut() };
            unsafe {
                libobs_sys::obs_set_output_source(AUDIO_CHANNEL_FIRST + i as u32, attached)
            };
        }

        // Bind encoders densely from track 0 and null the tail. This is not
        // cosmetic: libobs' `num_audio_mixes` walks the output's encoder
        // array and stops at the first null, so a gap silently truncates the
        // recording to one track.
        for i in 0..MAX_TRACKS {
            let encoder = if i < tracks.len() {
                self.audio_encoders[i].as_ptr()
            } else {
                null_mut()
            };
            unsafe { libobs_sys::obs_output_set_audio_encoder(self.output.as_ptr(), encoder, i) };
        }

        out!("configured");

        Ok(())
    }

    pub fn is_recording(&self) -> bool {
        unsafe { libobs_sys::obs_output_active(self.output.as_ptr()) }
    }

    pub fn get_adapter_info(&self) -> Adapter {
        // public version of internal function that is only available after libobs is initialized
        // due to requiring &self
        Self::get_adapters_internal()
            .into_iter()
            .find(|e| e.id() == AdapterId::default())
            .expect("no adapters found?")
    }

    pub fn get_available_encoders(&self) -> Vec<Encoder> {
        // public version of internal function that is only available after libobs is initialized
        // due to requiring &self
        Self::get_available_encoders_internal()
    }

    // re-export function as only available through a reference to a Recorder
    pub fn selected_encoder(&self) -> Encoder {
        Self::get_current_encoder()
    }
}

impl Drop for InpRecorder {
    fn drop(&mut self) {
        unsafe {
            // output
            libobs_sys::obs_output_release(self.output.as_ptr());
            // video
            libobs_sys::obs_encoder_release(self.video_encoder.get().as_ptr());
            libobs_sys::obs_source_release(self.video_source.as_ptr());
            // audio
            for encoder in self.audio_encoders {
                libobs_sys::obs_encoder_release(encoder.as_ptr());
            }
            for source in self.audio_sources {
                libobs_sys::obs_source_release(source.as_ptr());
            }

            out!("drop bnum_allocs: {}", libobs_sys::bnum_allocs());
        }

        Self::decrement_refcount();
    }
}
