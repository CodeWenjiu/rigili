use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    path::Path,
    ptr::{NonNull, null_mut},
};

use crate::{OsdOverlay, VideoSize, playback::BufferedRange};

use super::{
    error::{MpvError, c_string, check},
    ffi::{
        MPV_FORMAT_DOUBLE, MPV_FORMAT_FLAG, MPV_FORMAT_INT64, MPV_FORMAT_NODE,
        MPV_FORMAT_NODE_ARRAY, MPV_FORMAT_NODE_MAP, MPV_FORMAT_STRING, MpvEvent, MpvHandle,
        MpvNode, MpvNodeList, MpvNodeValue, mpv_abort_async_command, mpv_command,
        mpv_command_async, mpv_command_node, mpv_create, mpv_free, mpv_free_node_contents,
        mpv_get_property, mpv_initialize, mpv_request_log_messages, mpv_set_option_string,
        mpv_set_property,
        mpv_set_property_async, mpv_terminate_destroy, mpv_wait_event,
    },
};

const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const OPTIONS: &[(&str, &str)] = &[
    ("vo", "libmpv"),
    ("hwdec", "auto-safe"),
    ("idle", "yes"),
    ("keep-open", "yes"),
    ("cache", "yes"),
    // Bilibili streams are a few Mbit/s, so a smaller read-ahead bounds a
    // player's cache without touching normal playback.
    ("demuxer-max-bytes", "64MiB"),
    ("demuxer-max-back-bytes", "16MiB"),
    // The curl stream backend spins at 100% CPU once a paused transfer's
    // connection is gone; lavf's HTTP backend stays idle in the same state.
    // Re-test before enabling it again, see "网络传输" in roadmap.md.
    ("curl-enabled", "no"),
    // Software output scales on the CPU; mpv's lanczos default is too costly.
    ("zimg-scaler", "bilinear"),
    ("terminal", "no"),
    // Playback URLs are direct DASH/FLV streams; the hook only adds a failed
    // subprocess to every network load.
    ("ytdl", "no"),
    ("audio-display", "no"),
    ("osc", "no"),
    ("osd-level", "0"),
    // With "audio" sync mpv otherwise sleeps inside the render call until the
    // next video frame is due, which pins every OSD redraw to the frame rate.
    ("video-timing-offset", "0"),
    ("input-default-bindings", "no"),
    ("input-vo-keyboard", "no"),
    // `load-scripts=no` only stops scripts loaded from disk; the bundled ones
    // (stats, console, select, ...) still cost a thread and a VM per player and
    // are unused here, so each needs its own switch.
    ("load-scripts", "no"),
    ("load-commands", "no"),
    ("load-console", "no"),
    ("load-context-menu", "no"),
    ("load-positioning", "no"),
    ("load-select", "no"),
    ("load-stats-overlay", "no"),
    ("user-agent", USER_AGENT),
    ("referrer", "https://www.bilibili.com/"),
];

pub(crate) struct Mpv {
    handle: NonNull<MpvHandle>,
}

impl Mpv {
    pub(crate) fn new(cache: &[(&str, &str)], fonts: Option<&Path>) -> Result<Self, MpvError> {
        let handle = NonNull::new(unsafe { mpv_create() })
            .ok_or_else(|| MpvError::invalid_argument("mpv_create returned null"))?;
        let mpv = Self { handle };

        for (name, value) in OPTIONS.iter().chain(cache) {
            if let Err(error) = mpv.set_option_string(name, value) {
                if error.is_unknown_option() {
                    rigili_monitor::monitor!(
                        "mpv",
                        "ignoring unsupported option {name}={value}: {error}"
                    );
                } else {
                    return Err(error.with_context(format!("option {name}={value}")));
                }
            }
        }
        if let Some(dir) = fonts.and_then(Path::to_str) {
            mpv.set_option_string("osd-fonts-dir", dir)?;
        }
        let log_level = crate::monitor::log_level();
        mpv.set_option_string(
            "msg-level",
            &format!("all={}", log_level.as_deref().unwrap_or("warn")),
        )?;

        check(unsafe { mpv_initialize(mpv.handle.as_ptr()) })?;

        if let Some(level) = &log_level {
            if let Err(error) = mpv.request_log_messages(level) {
                rigili_monitor::monitor!("mpv", "cannot enable mpv logging: {error}");
            }
            rigili_monitor::monitor!(
                "mpv",
                "libmpv {} (log level {level})",
                mpv.get_property_string("mpv-version")
                    .unwrap_or_else(|| "unknown".to_owned())
            );
        }
        Ok(mpv)
    }

    pub(crate) fn request_log_messages(&self, level: &str) -> Result<(), MpvError> {
        let level = c_string(level)?;
        check(unsafe { mpv_request_log_messages(self.handle.as_ptr(), level.as_ptr()) })
    }

    pub(super) fn raw_handle(&self) -> *mut MpvHandle {
        self.handle.as_ptr()
    }

    fn set_option_string(&self, name: &str, value: &str) -> Result<(), MpvError> {
        let name = c_string(name)?;
        let value = c_string(value)?;
        check(unsafe { mpv_set_option_string(self.handle.as_ptr(), name.as_ptr(), value.as_ptr()) })
    }

    pub(crate) fn command(&self, args: &[&str]) -> Result<(), MpvError> {
        let (_args, pointers) = command_pointers(args)?;
        check(unsafe { mpv_command(self.handle.as_ptr(), pointers.as_ptr()) })
    }

    pub(crate) fn command_async(&self, args: &[&str], userdata: u64) -> Result<(), MpvError> {
        let (_args, pointers) = command_pointers(args)?;
        check(unsafe { mpv_command_async(self.handle.as_ptr(), userdata, pointers.as_ptr()) })
    }

    pub(crate) fn abort_async_command(&self, userdata: u64) {
        unsafe { mpv_abort_async_command(self.handle.as_ptr(), userdata) };
    }

    pub(crate) fn set_osd_overlay(&self, overlay: Option<&OsdOverlay>) -> Result<(), MpvError> {
        let (format, data, res_x, res_y) = match overlay {
            Some(overlay) => (
                Arg::Text("ass-events"),
                Arg::Text(overlay.data.as_str()),
                Arg::Int(i64::from(overlay.width)),
                Arg::Int(i64::from(overlay.height)),
            ),
            None => (Arg::Text("none"), Arg::Text(""), Arg::Int(0), Arg::Int(0)),
        };
        self.command_map(&[
            ("name", Arg::Text("osd-overlay")),
            ("id", Arg::Int(0)),
            ("format", format),
            ("data", data),
            ("res_x", res_x),
            ("res_y", res_y),
            ("z", Arg::Int(0)),
        ])
    }

    fn command_map(&self, args: &[(&str, Arg<'_>)]) -> Result<(), MpvError> {
        let keys = args
            .iter()
            .map(|(key, _)| c_string(key))
            .collect::<Result<Vec<_>, _>>()?;
        let texts = args
            .iter()
            .map(|(_, arg)| match arg {
                Arg::Text(text) => c_string(text).map(Some),
                Arg::Int(_) => Ok(None),
            })
            .collect::<Result<Vec<_>, _>>()?;

        let mut key_pointers = keys
            .iter()
            .map(|key| key.as_ptr().cast_mut())
            .collect::<Vec<_>>();
        let mut values = args
            .iter()
            .zip(&texts)
            .map(|((_, arg), text)| match arg {
                Arg::Text(_) => MpvNode {
                    value: MpvNodeValue {
                        string: text
                            .as_ref()
                            .map(|text| text.as_ptr().cast_mut())
                            .unwrap_or(std::ptr::null_mut()),
                    },
                    format: MPV_FORMAT_STRING,
                },
                Arg::Int(value) => MpvNode {
                    value: MpvNodeValue { int64: *value },
                    format: MPV_FORMAT_INT64,
                },
            })
            .collect::<Vec<_>>();

        let mut list = MpvNodeList {
            num: values.len() as c_int,
            values: values.as_mut_ptr(),
            keys: key_pointers.as_mut_ptr(),
        };
        let mut root = MpvNode {
            value: MpvNodeValue { list: &mut list },
            format: MPV_FORMAT_NODE_MAP,
        };
        let mut result = MpvNode {
            value: MpvNodeValue { int64: 0 },
            format: 0,
        };
        let code = unsafe { mpv_command_node(self.handle.as_ptr(), &mut root, &mut result) };
        unsafe { mpv_free_node_contents(&mut result) };
        check(code)
    }

    pub(crate) fn set_property_double(&self, name: &str, value: f64) -> Result<(), MpvError> {
        let name = c_string(name)?;
        let mut value = value;
        check(unsafe {
            mpv_set_property(
                self.handle.as_ptr(),
                name.as_ptr(),
                MPV_FORMAT_DOUBLE,
                &mut value as *mut f64 as *mut c_void,
            )
        })
    }

    pub(crate) fn set_property_flag(&self, name: &str, value: bool) -> Result<(), MpvError> {
        let name = c_string(name)?;
        let mut value = c_int::from(value);
        check(unsafe {
            mpv_set_property(
                self.handle.as_ptr(),
                name.as_ptr(),
                MPV_FORMAT_FLAG,
                &mut value as *mut c_int as *mut c_void,
            )
        })
    }

    pub(crate) fn set_property_string_async(
        &self,
        name: &str,
        value: &str,
        tag: u64,
    ) -> Result<(), MpvError> {
        let name = c_string(name)?;
        let value = c_string(value)?;
        let mut pointer = value.as_ptr() as *mut c_char;
        check(unsafe {
            mpv_set_property_async(
                self.handle.as_ptr(),
                tag,
                name.as_ptr(),
                MPV_FORMAT_STRING,
                &mut pointer as *mut *mut c_char as *mut c_void,
            )
        })
    }

    pub(crate) fn set_property_double_async(
        &self,
        name: &str,
        value: f64,
        tag: u64,
    ) -> Result<(), MpvError> {
        let name = c_string(name)?;
        let mut value = value;
        check(unsafe {
            mpv_set_property_async(
                self.handle.as_ptr(),
                tag,
                name.as_ptr(),
                MPV_FORMAT_DOUBLE,
                &mut value as *mut f64 as *mut c_void,
            )
        })
    }

    pub(crate) fn get_property_double(&self, name: &str) -> Option<f64> {
        let name = c_string(name).ok()?;
        let mut value = 0.0f64;
        let code = unsafe {
            mpv_get_property(
                self.handle.as_ptr(),
                name.as_ptr(),
                MPV_FORMAT_DOUBLE,
                &mut value as *mut f64 as *mut c_void,
            )
        };
        (code >= 0).then_some(value)
    }

    pub(crate) fn get_property_i64(&self, name: &str) -> Option<i64> {
        let name = c_string(name).ok()?;
        let mut value = 0i64;
        let code = unsafe {
            mpv_get_property(
                self.handle.as_ptr(),
                name.as_ptr(),
                MPV_FORMAT_INT64,
                &mut value as *mut i64 as *mut c_void,
            )
        };
        (code >= 0).then_some(value)
    }

    pub(crate) fn get_property_flag(&self, name: &str) -> Option<bool> {
        let name = c_string(name).ok()?;
        let mut value = 0 as c_int;
        let code = unsafe {
            mpv_get_property(
                self.handle.as_ptr(),
                name.as_ptr(),
                MPV_FORMAT_FLAG,
                &mut value as *mut c_int as *mut c_void,
            )
        };
        (code >= 0).then_some(value != 0)
    }

    pub(crate) fn get_property_string(&self, name: &str) -> Option<String> {
        let name = c_string(name).ok()?;
        let mut value: *mut c_char = null_mut();
        let code = unsafe {
            mpv_get_property(
                self.handle.as_ptr(),
                name.as_ptr(),
                MPV_FORMAT_STRING,
                &mut value as *mut *mut c_char as *mut c_void,
            )
        };
        if code < 0 || value.is_null() {
            return None;
        }

        let result = unsafe { CStr::from_ptr(value) }
            .to_string_lossy()
            .into_owned();
        unsafe { mpv_free(value as *mut c_void) };
        Some(result)
    }

    pub(crate) fn buffered_ranges(&self) -> Vec<BufferedRange> {
        let Some(mut node) = self.property_node("demuxer-cache-state") else {
            return Vec::new();
        };
        let ranges = seekable_ranges(&node);
        unsafe { mpv_free_node_contents(&mut node) };
        ranges
    }

    pub(crate) fn cache_state(&self) -> Option<CacheState> {
        let mut node = self.property_node("demuxer-cache-state")?;
        let state = CacheState {
            duration: map_f64(&node, b"cache-duration").unwrap_or_default(),
            raw_input_rate: map_f64(&node, b"raw-input-rate").unwrap_or_default(),
            video_duration: stream_cache_duration(&node, b"video").unwrap_or_default(),
            audio_duration: stream_cache_duration(&node, b"audio").unwrap_or_default(),
            underrun: map_get(&node, b"underrun")
                .and_then(node_flag)
                .unwrap_or_default(),
            idle: map_get(&node, b"idle")
                .and_then(node_flag)
                .unwrap_or_default(),
        };
        unsafe { mpv_free_node_contents(&mut node) };
        Some(state)
    }

    fn property_node(&self, name: &str) -> Option<MpvNode> {
        let name = c_string(name).ok()?;
        let mut node = MpvNode {
            value: MpvNodeValue { int64: 0 },
            format: 0,
        };
        let code = unsafe {
            mpv_get_property(
                self.handle.as_ptr(),
                name.as_ptr(),
                MPV_FORMAT_NODE,
                &mut node as *mut MpvNode as *mut c_void,
            )
        };
        (code >= 0).then_some(node)
    }

    pub(crate) fn video_size(&self) -> Option<VideoSize> {
        let width = self.get_property_i64("video-params/w")?;
        let height = self.get_property_i64("video-params/h")?;
        (width > 0 && height > 0).then_some(VideoSize::new(width as u32, height as u32))
    }

    pub(crate) fn wait_event(&self, timeout: f64) -> MpvEvent {
        unsafe { *mpv_wait_event(self.handle.as_ptr(), timeout) }
    }
}

fn command_pointers(args: &[&str]) -> Result<(Vec<CString>, Vec<*const c_char>), MpvError> {
    let strings = args
        .iter()
        .map(|arg| c_string(arg))
        .collect::<Result<Vec<_>, _>>()?;
    let mut pointers = strings.iter().map(|arg| arg.as_ptr()).collect::<Vec<_>>();
    pointers.push(std::ptr::null());
    Ok((strings, pointers))
}

enum Arg<'a> {
    Text(&'a str),
    Int(i64),
}

fn seekable_ranges(node: &MpvNode) -> Vec<BufferedRange> {
    let Some(ranges) = map_get(node, b"seekable-ranges") else {
        return Vec::new();
    };
    node_values(ranges).iter().filter_map(range_entry).collect()
}

fn stream_cache_duration(node: &MpvNode, kind: &[u8]) -> Option<f64> {
    node_values(map_get(node, b"ts-per-stream")?)
        .iter()
        .find(|entry| map_get(entry, b"type").and_then(node_string) == Some(kind))
        .and_then(|entry| map_f64(entry, b"cache-duration"))
}

fn range_entry(node: &MpvNode) -> Option<BufferedRange> {
    let start = node_f64(map_get(node, b"start")?)?;
    let end = node_f64(map_get(node, b"end")?)?;
    (end > start).then_some(BufferedRange { start, end })
}

fn map_get<'a>(node: &'a MpvNode, name: &[u8]) -> Option<&'a MpvNode> {
    if node.format != MPV_FORMAT_NODE_MAP {
        return None;
    }
    let list = unsafe { node.value.list.as_ref() }?;
    if list.num <= 0 || list.keys.is_null() || list.values.is_null() {
        return None;
    }

    let count = list.num as usize;
    let keys = unsafe { std::slice::from_raw_parts(list.keys, count) };
    let values = unsafe { std::slice::from_raw_parts(list.values, count) };
    keys.iter().zip(values).find_map(|(key, value)| {
        let key = unsafe { key.as_ref() }?;
        (unsafe { CStr::from_ptr(key) }.to_bytes() == name).then_some(value)
    })
}

fn node_values(node: &MpvNode) -> &[MpvNode] {
    if node.format != MPV_FORMAT_NODE_ARRAY {
        return &[];
    }
    let Some(list) = (unsafe { node.value.list.as_ref() }) else {
        return &[];
    };
    if list.num <= 0 || list.values.is_null() {
        return &[];
    }
    unsafe { std::slice::from_raw_parts(list.values, list.num as usize) }
}

fn node_f64(node: &MpvNode) -> Option<f64> {
    match node.format {
        MPV_FORMAT_DOUBLE => Some(unsafe { node.value.double }),
        MPV_FORMAT_INT64 => Some(unsafe { node.value.int64 } as f64),
        _ => None,
    }
}

fn node_string(node: &MpvNode) -> Option<&[u8]> {
    if node.format != MPV_FORMAT_STRING {
        return None;
    }
    let pointer = unsafe { node.value.string };
    if pointer.is_null() {
        return None;
    }
    Some(unsafe { CStr::from_ptr(pointer) }.to_bytes())
}

fn node_flag(node: &MpvNode) -> Option<bool> {
    match node.format {
        MPV_FORMAT_FLAG => Some(unsafe { node.value.flag } != 0),
        _ => node_f64(node).map(|value| value != 0.),
    }
}

fn map_f64(node: &MpvNode, name: &[u8]) -> Option<f64> {
    map_get(node, name).and_then(node_f64)
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CacheState {
    pub(crate) duration: f64,
    pub(crate) raw_input_rate: f64,
    pub(crate) video_duration: f64,
    pub(crate) audio_duration: f64,
    pub(crate) underrun: bool,
    pub(crate) idle: bool,
}

impl Drop for Mpv {
    fn drop(&mut self) {
        unsafe { mpv_terminate_destroy(self.handle.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use super::Mpv;
    use crate::OsdOverlay;

    #[test]
    fn accepts_an_external_ass_overlay() {
        let mpv = Mpv::new(&[], None).expect("mpv");
        let overlay = OsdOverlay {
            data: "{\\an7\\pos(10,10)}hello".to_owned(),
            width: 1280,
            height: 720,
        };
        mpv.set_osd_overlay(Some(&overlay)).expect("set overlay");
        mpv.set_osd_overlay(None).expect("clear overlay");
    }

    #[test]
    fn ignores_options_the_running_mpv_does_not_know() {
        Mpv::new(&[("rigili-definitely-not-an-option", "1")], None)
            .expect("unknown options must not block startup");
    }
}
