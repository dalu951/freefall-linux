//! Frames of a portal ScreenCast stream from PipeWire (Linux, `pipewire`
//! feature). The PipeWire loop runs on its own thread and keeps the newest
//! frame; capture takes a copy when it needs one.
//!
//! Only shared-memory buffers in 32-bit RGB layouts are asked for (no DMA-BUF
//! modifiers), so the compositor falls back to buffers the CPU can read.
//!
//! Never run on real Linux by its author; it needs libpipewire-0.3 and clang
//! to build, so it is compiled only where those exist (the Linux CI job).

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use pw::spa::param::video::VideoFormat;
use pw::spa::pod::Pod;
use pw::stream::StreamState;

use crate::pixels::PixelFormat;
use crate::portal_dbus::{FrameSource, RawFrame};

/// Maximum time to wait for the compositor to link the PipeWire stream and
/// deliver the very first video frame after the portal dialog completes.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

struct FrameState {
    latest: Option<RawFrame>,
    /// Frames delivered so far: the compositor sends one per redraw, so a
    /// newer serial means the screen changed (crate::settle in the core).
    serial: u64,
    error: Option<String>,
    stream_state: String,
    negotiated: Option<String>,
    last_data_type: Option<String>,
}

impl FrameState {
    fn new() -> Self {
        Self {
            latest: None,
            serial: 0,
            error: None,
            stream_state: "unconnected".into(),
            negotiated: None,
            last_data_type: None,
        }
    }
}

type Shared = Arc<(Mutex<FrameState>, Condvar)>;

pub struct PipeWireFrames {
    shared: Shared,
    stop: pw::channel::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl FrameSource for PipeWireFrames {
    fn latest(&self) -> Option<RawFrame> {
        self.shared.0.lock().ok()?.latest.clone()
    }

    fn serial(&self) -> Option<u64> {
        Some(self.shared.0.lock().ok()?.serial)
    }

    fn wait_newer(&self, after: u64, timeout: Duration) -> Option<u64> {
        wait_newer(&self.shared, after, timeout)
    }
}

/// Block until the serial passes `after` (Some(newest)), the stream fails or
/// `timeout` passes (None).
fn wait_newer(shared: &Shared, after: u64, timeout: Duration) -> Option<u64> {
    let (lock, cvar) = &**shared;
    let deadline = Instant::now() + timeout;
    let mut st = lock.lock().ok()?;
    while st.serial <= after && st.error.is_none() {
        let remaining = deadline.checked_duration_since(Instant::now())?;
        let (guard, res) = cvar.wait_timeout(st, remaining).ok()?;
        st = guard;
        if res.timed_out() && st.serial <= after {
            return None;
        }
    }
    (st.serial > after).then_some(st.serial)
}

impl Drop for PipeWireFrames {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Ensures `wait_for_frame` wakes immediately if the PipeWire thread exits
/// early or unwinds before delivering a frame.
struct LoopExitGuard(Shared);

impl Drop for LoopExitGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        if let Ok(mut st) = lock.lock()
            && st.latest.is_none()
        {
            st.error
                .get_or_insert_with(|| "pipewire loop exited before first frame".into());
            cvar.notify_all();
        }
    }
}

fn layout(f: VideoFormat) -> Option<PixelFormat> {
    // Little-endian 32-bit words: BGRx bytes are B, G, R, x.
    match f {
        VideoFormat::BGRx | VideoFormat::BGRA => Some(PixelFormat::BGRX),
        VideoFormat::RGBx | VideoFormat::RGBA => Some(PixelFormat::RGBX),
        _ => None,
    }
}

fn shm_buffers_pod() -> Option<Vec<u8>> {
    let data_types = (1i32 << spa::buffer::DataType::MemFd.as_raw()) | (1i32 << spa::buffer::DataType::MemPtr.as_raw());
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamBuffers.as_raw(),
        id: spa::param::ParamType::Buffers.as_raw(),
        properties: vec![
            spa::pod::Property::new(
                spa::sys::SPA_PARAM_BUFFERS_buffers,
                spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
                    spa::utils::ChoiceFlags::empty(),
                    spa::utils::ChoiceEnum::Range {
                        default: 4,
                        min: 1,
                        max: 32,
                    },
                ))),
            ),
            spa::pod::Property::new(spa::sys::SPA_PARAM_BUFFERS_blocks, spa::pod::Value::Int(1)),
            // SPA_CHOICE_Flags ensures spa_pod_filter_prop intersects bitmasks
            // instead of requiring exact integer equality with the producer.
            spa::pod::Property::new(
                spa::sys::SPA_PARAM_BUFFERS_dataType,
                spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
                    spa::utils::ChoiceFlags::empty(),
                    spa::utils::ChoiceEnum::Flags {
                        default: data_types,
                        flags: vec![data_types],
                    },
                ))),
            ),
        ],
    };
    spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &spa::pod::Value::Object(obj))
        .ok()
        .map(|(v, _)| v.into_inner())
}

struct Negotiated {
    format: Option<PixelFormat>,
    size: [u32; 2],
}

impl PipeWireFrames {
    pub fn start(fd: zbus::zvariant::OwnedFd, node: u32) -> Result<PipeWireFrames, String> {
        let fd: std::os::fd::OwnedFd = fd.into();
        let shared: Shared = Arc::new((Mutex::new(FrameState::new()), Condvar::new()));
        let (stop, stop_rx) = pw::channel::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let shared_guard = shared.clone();
        let shared_state = shared.clone();
        let shared_param = shared.clone();
        let shared_proc = shared.clone();
        let thread = std::thread::Builder::new()
            .name("freefall-pipewire".into())
            .spawn(move || {
                let _exit_guard = LoopExitGuard(shared_guard);
                let fail = |tx: &std::sync::mpsc::Sender<Result<(), String>>, e: pw::Error| {
                    let _ = tx.send(Err(format!("pipewire: {e}")));
                };
                pw::init();
                let mainloop = match pw::main_loop::MainLoopRc::new(None) {
                    Ok(m) => m,
                    Err(e) => return fail(&ready_tx, e),
                };
                let context = match pw::context::ContextRc::new(&mainloop, None) {
                    Ok(c) => c,
                    Err(e) => return fail(&ready_tx, e),
                };
                let core = match context.connect_fd_rc(fd, None) {
                    Ok(c) => c,
                    Err(e) => return fail(&ready_tx, e),
                };
                let stream = match pw::stream::StreamBox::new(
                    &core,
                    "freefall-capture",
                    properties! {
                        *pw::keys::MEDIA_TYPE => "Video",
                        *pw::keys::MEDIA_CATEGORY => "Capture",
                        *pw::keys::MEDIA_ROLE => "Screen",
                    },
                ) {
                    Ok(s) => s,
                    Err(e) => return fail(&ready_tx, e),
                };
                let listener = stream
                    .add_local_listener_with_user_data(Negotiated {
                        format: None,
                        size: [0, 0],
                    })
                    .state_changed(move |_, _, old, new| {
                        let (lock, cvar) = &*shared_state;
                        if let Ok(mut st) = lock.lock() {
                            st.stream_state = format!("{new:?}");
                            if let StreamState::Error(msg) = new {
                                st.error = Some(msg.to_string());
                                cvar.notify_all();
                            } else if !matches!(old, StreamState::Unconnected)
                                && matches!(new, StreamState::Unconnected)
                                && st.latest.is_none()
                            {
                                st.error
                                    .get_or_insert_with(|| "stream disconnected before first frame".into());
                                cvar.notify_all();
                            }
                        }
                    })
                    .param_changed(move |stream, n, id, param| {
                        let Some(param) = param else { return };
                        if id != spa::param::ParamType::Format.as_raw() {
                            return;
                        }
                        let mut info = spa::param::video::VideoInfoRaw::default();
                        if info.parse(param).is_ok() {
                            let raw_fmt = info.format();
                            n.format = layout(raw_fmt);
                            n.size = [info.size().width, info.size().height];
                            if let Ok(mut st) = shared_param.0.lock() {
                                st.negotiated = Some(format!(
                                    "{raw_fmt:?} {}x{} (supported={})",
                                    n.size[0],
                                    n.size[1],
                                    n.format.is_some()
                                ));
                            }
                            if let Some(bytes) = shm_buffers_pod()
                                && let Some(pod) = Pod::from_bytes(&bytes)
                                && let Err(err) = stream.update_params(&mut [pod])
                            {
                                let (lock, cvar) = &*shared_param;
                                if let Ok(mut st) = lock.lock() {
                                    st.error = Some(format!("update_params failed: {err}"));
                                    cvar.notify_all();
                                }
                            }
                        }
                    })
                    .process(move |stream, n| {
                        let Some(format) = n.format else { return };
                        let Some(mut buffer) = stream.dequeue_buffer() else {
                            return;
                        };
                        let datas = buffer.datas_mut();
                        let Some(d) = datas.first_mut() else { return };
                        let dtype = d.type_();
                        let (offset, size, stride, corrupted) = {
                            let c = d.chunk();
                            (
                                c.offset() as usize,
                                c.size() as usize,
                                c.stride(),
                                c.flags().contains(spa::buffer::ChunkFlags::CORRUPTED),
                            )
                        };
                        if corrupted {
                            return;
                        }
                        let Some(bytes) = d.data() else {
                            if let Ok(mut st) = shared_proc.0.lock() {
                                st.last_data_type = Some(format!("{dtype:?} (unmapped)"));
                            }
                            return;
                        };
                        let [w, h] = n.size;
                        let row_bytes = (w as usize).saturating_mul(4);
                        let stride = if stride > 0 { stride as usize } else { row_bytes };
                        let end = offset.saturating_add(size).min(bytes.len());
                        if w == 0
                            || h == 0
                            || stride < row_bytes
                            || end <= offset
                            || end - offset < stride * (h as usize - 1) + row_bytes
                        {
                            return;
                        }
                        let frame = RawFrame {
                            width: w,
                            height: h,
                            stride,
                            format,
                            data: bytes[offset..end].to_vec(),
                        };
                        let (lock, cvar) = &*shared_proc;
                        if let Ok(mut st) = lock.lock() {
                            st.latest = Some(frame);
                            st.serial += 1;
                            cvar.notify_all();
                        }
                    })
                    .register();
                let _listener = match listener {
                    Ok(l) => l,
                    Err(e) => return fail(&ready_tx, e),
                };
                let obj = spa::pod::object!(
                    spa::utils::SpaTypes::ObjectParamFormat,
                    spa::param::ParamType::EnumFormat,
                    spa::pod::property!(
                        spa::param::format::FormatProperties::MediaType,
                        Id,
                        spa::param::format::MediaType::Video
                    ),
                    spa::pod::property!(
                        spa::param::format::FormatProperties::MediaSubtype,
                        Id,
                        spa::param::format::MediaSubtype::Raw
                    ),
                    spa::pod::property!(
                        spa::param::format::FormatProperties::VideoFormat,
                        Choice,
                        Enum,
                        Id,
                        VideoFormat::BGRx,
                        VideoFormat::BGRx,
                        VideoFormat::BGRA,
                        VideoFormat::RGBx,
                        VideoFormat::RGBA
                    ),
                    spa::pod::property!(
                        spa::param::format::FormatProperties::VideoSize,
                        Choice,
                        Range,
                        Rectangle,
                        spa::utils::Rectangle {
                            width: 1920,
                            height: 1080
                        },
                        spa::utils::Rectangle { width: 1, height: 1 },
                        spa::utils::Rectangle {
                            width: 8192,
                            height: 8192
                        }
                    ),
                    spa::pod::property!(
                        spa::param::format::FormatProperties::VideoFramerate,
                        Choice,
                        Range,
                        Fraction,
                        spa::utils::Fraction { num: 5, denom: 1 },
                        spa::utils::Fraction { num: 0, denom: 1 },
                        spa::utils::Fraction { num: 240, denom: 1 }
                    ),
                );
                let values: Vec<u8> = match spa::pod::serialize::PodSerializer::serialize(
                    std::io::Cursor::new(Vec::new()),
                    &spa::pod::Value::Object(obj),
                ) {
                    Ok(v) => v.0.into_inner(),
                    Err(_) => {
                        let _ = ready_tx.send(Err("pipewire: format pod".into()));
                        return;
                    }
                };
                let Some(pod) = Pod::from_bytes(&values) else {
                    let _ = ready_tx.send(Err("pipewire: format pod".into()));
                    return;
                };
                let mut params = [pod];
                if let Err(e) = stream.connect(
                    spa::utils::Direction::Input,
                    Some(node),
                    pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
                    &mut params,
                ) {
                    return fail(&ready_tx, e);
                }
                let quit = mainloop.clone();
                let _stop = stop_rx.attach(mainloop.loop_(), move |_| quit.quit());
                let _ = ready_tx.send(Ok(()));
                mainloop.run();
            })
            .map_err(|e| format!("pipewire thread: {e}"))?;
        ready_rx.recv().map_err(|_| "pipewire thread ended".to_string())??;
        let frames = PipeWireFrames {
            shared,
            stop,
            thread: Some(thread),
        };
        frames.wait_for_first_frame(FIRST_FRAME_TIMEOUT)?;
        Ok(frames)
    }

    fn wait_for_first_frame(&self, timeout: Duration) -> Result<(), String> {
        wait_for_frame(&self.shared, timeout)
    }
}

fn wait_for_frame(shared: &Shared, timeout: Duration) -> Result<(), String> {
    let (lock, cvar) = &**shared;
    let deadline = Instant::now() + timeout;
    let mut st = lock.lock().map_err(|_| "pipewire state poisoned".to_string())?;
    while st.latest.is_none() && st.error.is_none() {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        let (guard, res) = cvar
            .wait_timeout(st, remaining)
            .map_err(|_| "pipewire state poisoned".to_string())?;
        st = guard;
        if res.timed_out() {
            break;
        }
    }
    if let Some(err) = &st.error {
        return Err(format!("pipewire stream error: {err}"));
    }
    if st.latest.is_none() {
        return Err(format!(
            "no frame from the compositor within {} s (pipewire state={}, format={:?}, data={:?})",
            timeout.as_secs(),
            st.stream_state,
            st.negotiated,
            st.last_data_type
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shm_buffers_pod_serializes_valid_pod() {
        let bytes = shm_buffers_pod().expect("shm_buffers_pod should serialize");
        let pod = Pod::from_bytes(&bytes).expect("serialized bytes must form a valid SPA pod");
        assert!(pod.is_object());
    }

    #[test]
    fn wait_for_frame_wakes_on_frame_error_or_timeout() {
        let shared: Shared = Arc::new((Mutex::new(FrameState::new()), Condvar::new()));
        let err = wait_for_frame(&shared, Duration::from_millis(10)).unwrap_err();
        assert!(err.contains("no frame from the compositor"));

        let shared_ok: Shared = Arc::new((Mutex::new(FrameState::new()), Condvar::new()));
        let s = shared_ok.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            let mut st = s.0.lock().unwrap();
            st.latest = Some(RawFrame {
                width: 2,
                height: 2,
                stride: 8,
                format: PixelFormat::BGRX,
                data: vec![0; 16],
            });
            s.1.notify_all();
        });
        assert!(wait_for_frame(&shared_ok, Duration::from_secs(1)).is_ok());

        let shared_err: Shared = Arc::new((Mutex::new(FrameState::new()), Condvar::new()));
        {
            let mut st = shared_err.0.lock().unwrap();
            st.error = Some("negotiation failed".into());
        }
        assert!(
            wait_for_frame(&shared_err, Duration::from_secs(1))
                .unwrap_err()
                .contains("negotiation failed")
        );
    }

    #[test]
    fn wait_newer_wakes_on_a_newer_frame_only() {
        let shared: Shared = Arc::new((Mutex::new(FrameState::new()), Condvar::new()));
        assert_eq!(wait_newer(&shared, 0, Duration::from_millis(10)), None);
        let s = shared.clone();
        let t = std::thread::spawn(move || {
            for _ in 0..3 {
                std::thread::sleep(Duration::from_millis(5));
                let mut st = s.0.lock().unwrap();
                st.serial += 1;
                s.1.notify_all();
            }
        });
        let got = wait_newer(&shared, 0, Duration::from_secs(2)).expect("a frame arrives");
        assert!(got >= 1);
        t.join().unwrap();
        assert_eq!(
            wait_newer(&shared, 3, Duration::from_millis(10)),
            None,
            "nothing newer than 3"
        );
        assert_eq!(wait_newer(&shared, 1, Duration::from_millis(10)), Some(3));
    }

    #[test]
    fn wait_newer_returns_on_stream_error() {
        let shared_err: Shared = Arc::new((Mutex::new(FrameState::new()), Condvar::new()));
        {
            let mut st = shared_err.0.lock().unwrap();
            st.error = Some("negotiation failed".into());
        }
        let t0 = Instant::now();
        assert_eq!(wait_newer(&shared_err, 0, Duration::from_secs(5)), None);
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "a failed stream does not wait out the timeout"
        );
    }
}
