//! Media Foundation playback scoped to one Peek session.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use gpui_kit::{Bounds, Pixels, Window};
use std::time::Duration;

pub const VIDEO_SIZE_WAIT: Duration = Duration::from_millis(1500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Audio,
    Video,
}

impl Kind {
    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext {
            "aac" | "flac" | "m4a" | "mp3" | "oga" | "ogg" | "opus" | "wav" | "wma" => {
                Some(Self::Audio)
            }
            "3gp" | "avi" | "m4v" | "mkv" | "mov" | "mp4" | "mpeg" | "mpg" | "webm" | "wmv" => {
                Some(Self::Video)
            }
            _ => None,
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct Status {
    pub ready: bool,
    pub playing: bool,
    pub muted: bool,
    pub volume: u8,
    pub repeating: bool,
    pub position: f64,
    pub duration: f64,
    pub has_video: Option<bool>,
    pub video_size: Option<(u32, u32)>,
    pub video_size_settled: bool,
    pub error: Option<String>,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            ready: false,
            playing: false,
            muted: false,
            volume: 100,
            repeating: false,
            position: 0.,
            duration: 0.,
            has_video: None,
            video_size: None,
            video_size_settled: false,
            error: None,
        }
    }
}

/// How playback starts (from the Peek settings).
#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub autoplay: bool,
    pub muted: bool,
    pub repeat: bool,
    pub volume: u8,
}

pub enum Command {
    Toggle,
    Seek(f64),
    Mute,
    Repeat,
    Volume(u8),
    /// Re-check placement or cancellation immediately.
    Wake,
}

#[derive(Default)]
pub struct Surface(Mutex<Option<VideoPlacement>>, Mutex<Option<mpsc::Sender<Command>>>);

#[derive(Clone, Copy, PartialEq)]
struct VideoPlacement {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

impl Surface {
    pub fn layout(&self, bounds: Bounds<Pixels>, window: &Window) {
        let (left, top) = crate::win::client_to_screen(window, bounds.origin);
        let (right, bottom) =
            crate::win::client_to_screen(window, gpui_kit::point(bounds.right(), bounds.bottom()));
        let placement = Some(VideoPlacement {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        });
        let changed = std::mem::replace(&mut *self.0.lock().unwrap(), placement) != placement;
        if changed {
            // Place the video now instead of on the player's next poll, so Peek never shows
            // an empty body.
            if let Some(wake) = &*self.1.lock().unwrap() {
                let _ = wake.send(Command::Wake);
            }
        }
    }
}

pub struct Playback {
    commands: mpsc::Sender<Command>,
    status: Arc<Mutex<Status>>,
    cancelled: Arc<AtomicBool>,
    pub surface: Arc<Surface>,
    kind: Kind,
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        // The surface holds a sender too, so wake the player rather than wait for its poll.
        let _ = self.commands.send(Command::Wake);
    }
}

impl Playback {
    pub fn start(path: PathBuf, kind: Kind, window: &Window, options: Options) -> Result<Self, String> {
        #[cfg(windows)]
        let parent =
            native::parent_handle(window).ok_or("Can't find the window for media playback.")?;
        #[cfg(not(windows))]
        let _ = (path, kind, window, options);
        #[cfg(not(windows))]
        return Err("Peek playback requires Windows.".into());

        #[cfg(windows)]
        {
            let (commands, rx) = mpsc::channel();
            let status = Arc::new(Mutex::new(Status::default()));
            let surface = Arc::new(Surface::default());
            *surface.1.lock().unwrap() = Some(commands.clone());
            let cancelled = Arc::new(AtomicBool::new(false));
            let worker_cancelled = cancelled.clone();
            let (worker_status, worker_surface) = (status.clone(), surface.clone());
            std::thread::Builder::new()
                .name("peek-playback".into())
                .spawn(move || {
                    if let Err(error) = native::play(
                        &path,
                        kind,
                        parent,
                        rx,
                        &worker_status,
                        &worker_surface,
                        &worker_cancelled,
                        options,
                    ) {
                        *worker_status.lock().unwrap() = Status {
                            error: Some(error),
                            ..Status::default()
                        };
                    }
                })
                .map_err(|e| format!("Can't start media playback: {e}"))?;
            Ok(Self {
                commands,
                status,
                surface,
                cancelled,
                kind,
            })
        }
    }

    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    pub fn waiting_for_video_size(&self) -> bool {
        if self.kind != Kind::Video { return false; }
        let status = self.status.lock().unwrap();
        !status.video_size_settled && status.error.is_none()
    }

    pub fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }
}

#[cfg(windows)]
mod native {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::sync::OnceLock;
    use std::time::Instant;

    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, SIZE, WPARAM};
    use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, PAINTSTRUCT};
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::{BOOL, HRESULT, PCWSTR, implement, s, w};

    pub fn parent_handle(window: &Window) -> Option<isize> {
        match HasWindowHandle::window_handle(window).ok()?.as_raw() {
            RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
            _ => None,
        }
    }

    // Resolve on first playback so Windows editions missing Media Foundation can still open Ferrule.
    type CreatePlayer = unsafe extern "system" fn(
        PCWSTR,
        BOOL,
        MFP_CREATION_OPTIONS,
        *mut core::ffi::c_void,
        HWND,
        *mut Option<IMFPMediaPlayer>,
    ) -> HRESULT;

    fn create_player() -> Option<CreatePlayer> {
        static CREATE: OnceLock<Option<CreatePlayer>> = OnceLock::new();
        *CREATE.get_or_init(|| unsafe {
            let library =
                LoadLibraryExW(w!("mfplay.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            let create = GetProcAddress(library, s!("MFPCreateMediaPlayer"))?;
            // The module stays loaded for the process lifetime.
            Some(std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                CreatePlayer,
            >(create))
        })
    }

    enum Event {
        Ended,
        Failed(HRESULT),
    }

    #[implement(IMFPMediaPlayerCallback)]
    struct Callback(mpsc::Sender<Event>);

    impl IMFPMediaPlayerCallback_Impl for Callback_Impl {
        fn OnMediaPlayerEvent(&self, header: *const MFP_EVENT_HEADER) {
            let Some(header) = (unsafe { header.as_ref() }) else {
                return;
            };
            if header.hrEvent.is_err() {
                let _ = self.0.send(Event::Failed(header.hrEvent));
            } else if header.eEventType == MFP_EVENT_TYPE_PLAYBACK_ENDED {
                let _ = self.0.send(Event::Ended);
            }
        }
    }

    struct Com;

    impl Drop for Com {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    struct VideoWindow(HWND);

    impl Drop for VideoWindow {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }
    }

    impl VideoWindow {
        fn place(&self, target: VideoPlacement, video_size: Option<(u32, u32)>, layer: HWND, player: &IMFPMediaPlayer) {
            let VideoPlacement {
                x,
                y,
                width,
                height,
            } = target;
            unsafe {
                let _ = SetWindowPos(
                    self.0,
                    Some(layer),
                    x,
                    y,
                    width,
                    height,
                    SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
                );
                // Fill instead of leaving a pixel-wide letterbox from rounding.
                let [left, top, right, bottom] = video_size
                    .and_then(|(w, h)| crate::preview::zoom::snug_crop((w as f32, h as f32), (width as f32, height as f32)))
                    .unwrap_or([0., 0., 1., 1.]);
                let _ = player.SetVideoSourceRect(&MFVideoNormalizedRect { left, top, right, bottom });
                let _ = player.UpdateVideo();
            }
        }
    }

    struct Player(IMFPMediaPlayer, HWND);

    unsafe extern "system" fn video_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _: usize,
        player: usize,
    ) -> LRESULT {
        if message == WM_PAINT {
            // The playback thread installs this subclass with a live Player and removes it before shutdown.
            let player = unsafe { &*(player as *const IMFPMediaPlayer) };
            let mut paint = PAINTSTRUCT::default();
            unsafe {
                BeginPaint(hwnd, &mut paint);
                let _ = player.UpdateVideo();
                let _ = EndPaint(hwnd, &paint);
            }
            return LRESULT(0);
        }
        unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
    }

    impl Drop for Player {
        fn drop(&mut self) {
            unsafe {
                if !self.1.is_invalid() {
                    let _ = RemoveWindowSubclass(self.1, Some(video_proc), 1);
                    let _ = ShowWindow(self.1, SW_HIDE);
                }
                let _ = self.0.Shutdown();
            }
        }
    }

    fn seconds(value: windows::core::Result<PROPVARIANT>) -> f64 {
        value.ok().and_then(|v| i64::try_from(&v).ok()).unwrap_or(0) as f64 / 10_000_000.0
    }

    pub fn play(
        path: &Path,
        kind: Kind,
        parent: isize,
        commands: mpsc::Receiver<Command>,
        status: &Mutex<Status>,
        surface: &Surface,
        cancelled: &AtomicBool,
        options: Options,
    ) -> Result<(), String> {
        use windows::core::Interface;

        let failure =
            |e| format!("Windows couldn't play this file ({e}). Its codec may be unavailable.");
        let create = create_player().ok_or("Windows Media Foundation is unavailable.")?;
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() }.map_err(failure)?;
        let _com = Com;
        let metadata = std::fs::metadata(path).map_err(|e| format!("Can't read this file: {e}"))?;
        if !metadata.is_file() || crate::fs::content_unavailable(crate::fs::attributes(&metadata)) {
            return Err("This file is unavailable for playback.".into());
        }
        if cancelled.load(Ordering::Relaxed) {
            return Ok(());
        }
        let layer = HWND(parent as *mut _);
        let hwnd = if kind == Kind::Video {
            unsafe {
                // Sibling windows let the desktop compositor blend Peek's controls with video.
                let owner = GetWindow(layer, GW_OWNER).unwrap_or(layer);
                CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    w!("STATIC"),
                    PCWSTR::null(),
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    Some(owner),
                    None,
                    None,
                    None,
                )
            }
            .map_err(failure)
            .inspect(|&hwnd| crate::win::round_peek_hwnd(hwnd))?
        } else {
            HWND::default()
        };
        let video = VideoWindow(hwnd);
        let (events, event_rx) = mpsc::channel();
        let callback: IMFPMediaPlayerCallback = Callback(events).into();
        let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut player = None;
        unsafe {
            create(
                PCWSTR(path.as_ptr()),
                options.autoplay.into(),
                MFP_OPTION_FREE_THREADED_CALLBACK,
                callback.as_raw(),
                video.0,
                &mut player,
            )
            .ok()
        }
        .map_err(failure)?;
        let player = Player(
            player.ok_or("Windows did not create a media player.")?,
            video.0,
        );
        let mp = &player.0;
        if !video.0.is_invalid() {
            unsafe {
                let _ = SetWindowSubclass(
                    video.0,
                    Some(video_proc),
                    1,
                    std::ptr::from_ref(mp) as usize,
                );
            }
        }
        let mut state = Status::default();
        let mut ended = false;
        let mut rect = (None, None);
        let started = Instant::now();
        let mut video_size_deadline = None;

        loop {
            // Poll fast until the file is open and sized: Peek stays hidden until then.
            let loading = !state.ready || (kind == Kind::Video && !state.video_size_settled);
            let poll = Duration::from_millis(if loading { 5 } else { 50 });
            let command = match commands.recv_timeout(poll) {
                Ok(command) => Some(command),
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
            };
            if cancelled.load(Ordering::Relaxed) {
                return Ok(());
            }
            unsafe {
                let mut message = MSG::default();
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&message);
                }
                for event in event_rx.try_iter() {
                    match event {
                        Event::Ended => ended = true,
                        Event::Failed(error) => return Err(failure(error.into())),
                    }
                }
                if !state.ready {
                    if let Ok(item) = mp.GetMediaItem() {
                        state.ready = true;
                        state.repeating = options.repeat;
                        if mp.SetVolume(f32::from(options.volume) / 100.).is_ok() {
                            state.volume = options.volume;
                        }
                        if options.muted && mp.SetMute(true).is_ok() {
                            state.muted = true;
                        }
                        if kind == Kind::Video {
                            let (mut has_video, mut selected) = (BOOL::default(), BOOL::default());
                            if item.HasVideo(Some(&mut has_video), Some(&mut selected)).is_ok() {
                                state.has_video = Some(has_video.as_bool() && selected.as_bool());
                            }
                            state.video_size_settled = state.has_video == Some(false);
                            video_size_deadline = Some(Instant::now() + VIDEO_SIZE_WAIT);
                        }
                    }
                }
                if !state.ready && started.elapsed() > Duration::from_secs(15) {
                    return Err("Windows couldn't load this media file in time.".into());
                }
                state.playing = mp
                    .GetState()
                    .is_ok_and(|s| s == MFP_MEDIAPLAYER_STATE_PLAYING)
                    && !ended;
                if state.ready && state.duration == 0.0 {
                    state.duration = seconds(mp.GetDuration(&MFP_POSITIONTYPE_100NS));
                }
                if state.ready && kind == Kind::Video && !state.video_size_settled {
                    let (mut native, mut aspect) = (SIZE::default(), SIZE::default());
                    if mp
                        .GetNativeVideoSize(Some(&mut native), Some(&mut aspect))
                        .is_ok()
                        && native.cx > 0
                        && native.cy > 0
                    {
                        // The second SIZE is a ratio. Keep the native height when applying it.
                        let width = if aspect.cx > 0 && aspect.cy > 0 {
                            (f64::from(native.cy) * f64::from(aspect.cx) / f64::from(aspect.cy))
                                .round()
                                .max(1.) as u32
                        } else {
                            native.cx as u32
                        };
                        state.video_size = Some((width, native.cy as u32));
                        state.has_video = Some(true);
                        state.video_size_settled = true;
                    } else if video_size_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                        state.video_size_settled = true;
                    }
                }
                match command {
                    Some(Command::Toggle) if state.ready => {
                        if state.playing {
                            mp.Pause().map_err(failure)?;
                        } else {
                            if ended {
                                let _ = mp
                                    .SetPosition(&MFP_POSITIONTYPE_100NS, &PROPVARIANT::from(0i64));
                                ended = false;
                            }
                            mp.Play().map_err(failure)?;
                        }
                    }
                    Some(Command::Seek(time)) if state.duration > 0.0 => {
                        let ticks = (time.clamp(0.0, state.duration) * 10_000_000.0) as i64;
                        if mp
                            .SetPosition(&MFP_POSITIONTYPE_100NS, &PROPVARIANT::from(ticks))
                            .is_ok()
                        {
                            ended = false;
                        }
                    }
                    Some(Command::Mute) => {
                        if mp.SetMute(!state.muted).is_ok() {
                            state.muted = !state.muted;
                        }
                    }
                    Some(Command::Repeat) => state.repeating = !state.repeating,
                    Some(Command::Volume(volume)) => {
                        if mp.SetVolume(f32::from(volume) / 100.).is_ok() {
                            state.volume = volume;
                        }
                    }
                    _ => {}
                }
                if ended && state.repeating {
                    mp.SetPosition(&MFP_POSITIONTYPE_100NS, &PROPVARIANT::from(0i64))
                        .map_err(failure)?;
                    mp.Play().map_err(failure)?;
                    ended = false;
                }
                state.position = if ended {
                    state.duration
                } else {
                    seconds(mp.GetPosition(&MFP_POSITIONTYPE_100NS))
                };
                if state.ready && state.has_video != Some(false) && !video.0.is_invalid() {
                    let target = (*surface.0.lock().unwrap(), state.video_size);
                    if target != rect {
                        if let Some(placement) = target.0 {
                            video.place(placement, target.1, layer, mp);
                        }
                        rect = target;
                    }
                }
            }
            *status.lock().unwrap() = state.clone();
        }
    }
}
