//! Live camera frames for the code scanner, through the camera portal: the
//! only way a Flatpak app reaches the camera without broad device access.
//! The portal hands over a PipeWire connection that `pipewiresrc` uses.
//!
//! State changes block while the camera starts, so they run on worker
//! threads. Stopping the pipeline from its streaming thread deadlocks.

use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd};

use futures_util::StreamExt;
use gst::prelude::*;
use gtk::gio;
use gtk::gio::prelude::*;
use gtk::glib;

const PORTAL_BUS: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const CAMERA: &str = "org.freedesktop.portal.Camera";

pub enum Source {
    Portal(OwnedFd),
    /// A GStreamer source description in `SANCTUM_CAMERA_SOURCE`, which
    /// replaces the camera for testing on machines without one.
    Override(String),
}

/// Asks for camera access, which the portal remembers once granted, and
/// returns a PipeWire connection limited to the cameras. The portal's
/// `IsCameraPresent` is not consulted: it reads false on FuriOS although
/// portal-using apps there do get the camera.
pub async fn open() -> Result<Source, String> {
    if let Some(source) = std::env::var("SANCTUM_CAMERA_SOURCE")
        .ok()
        .filter(|value| !value.trim().is_empty())
    {
        return Ok(Source::Override(source));
    }
    let connection = gio::bus_get_future(gio::BusType::Session)
        .await
        .map_err(|err| err.to_string())?;
    let sender = connection
        .unique_name()
        .map(|name| name.trim_start_matches(':').replace('.', "_"))
        .unwrap_or_default();
    let token = format!("sanctum{}", glib::random_int_range(0, i32::MAX));
    let handle = format!("{PORTAL_PATH}/request/{sender}/{token}");
    // Subscribed before the call so a fast response is not missed.
    let mut responses = connection
        .receive_signal_parameters::<(u32, HashMap<String, glib::Variant>)>(
            Some(PORTAL_BUS),
            Some("org.freedesktop.portal.Request"),
            Some("Response"),
            Some(&handle),
            None,
            gio::DBusSignalFlags::NONE,
        );
    let options = glib::VariantDict::new(None);
    options.insert("handle_token", &token);
    connection
        .call_future(
            Some(PORTAL_BUS),
            PORTAL_PATH,
            CAMERA,
            "AccessCamera",
            Some(&glib::Variant::tuple_from_iter([options.end()])),
            None,
            gio::DBusCallFlags::NONE,
            -1,
        )
        .await
        .map_err(|err| err.to_string())?;
    match responses.next().await {
        Some(Ok((0, _))) => {}
        Some(Ok(_)) => return Err("camera access was not allowed".to_owned()),
        _ => return Err("no answer from the camera portal".to_owned()),
    }
    let (reply, fds) = connection
        .call_with_unix_fd_list_future(
            Some(PORTAL_BUS),
            PORTAL_PATH,
            CAMERA,
            "OpenPipeWireRemote",
            Some(&glib::Variant::tuple_from_iter([glib::VariantDict::new(
                None,
            )
            .end()])),
            None,
            gio::DBusCallFlags::NONE,
            -1,
            gio::UnixFDList::NONE,
        )
        .await
        .map_err(|err| err.to_string())?;
    let index = reply
        .child_value(0)
        .get::<glib::variant::Handle>()
        .ok_or("no PipeWire connection")?
        .0;
    let fds = fds.ok_or("no PipeWire connection")?;
    fds.get(index)
        .map(Source::Portal)
        .map_err(|err| err.to_string())
}

/// The preview goes to `preview`, a `gtk4paintablesink`, and greyscale
/// frames for decoding to the `scan` appsink. The camera's formats are
/// listed in order of preference, since a modest size keeps conversion
/// cheap on a phone. Without a pixel aspect ratio, `pipewiresrc` can
/// report a nonsense one that squashes the picture. Frames are scaled down
/// to 640 pixels at most, never up.
fn description(source: &str) -> String {
    format!(
        "{source} ! capsfilter caps=\"\
         video/x-raw,width=[320,1280],height=[240,1280],pixel-aspect-ratio=1/1;\
         video/x-raw,pixel-aspect-ratio=1/1;video/x-raw\" ! \
         videoconvert ! videocrop name=zoom ! tee name=t \
         t. ! queue leaky=downstream max-size-buffers=2 ! videoscale ! \
         video/x-raw,width=[1,640],pixel-aspect-ratio=1/1 ! gtk4paintablesink name=preview \
         t. ! queue leaky=downstream max-size-buffers=1 ! videoconvert ! videoscale ! \
         video/x-raw,format=GRAY8,width=[1,640],height=[1,640],pixel-aspect-ratio=1/1 ! \
         appsink name=scan max-buffers=1 drop=true sync=false"
    )
}

/// The crop for showing the middle half of a frame at twice the size.
/// Offsets stay even, since odd ones misalign the colour planes.
fn zoom_margins(width: u32, height: u32) -> (i32, i32) {
    ((width / 4) as i32 & !1, (height / 4) as i32 & !1)
}

/// Crops to the middle half of the picture. Phone cameras cannot focus up
/// close, and the zoom lets a code fill the frame from a distance where
/// they can. The frame size is known once the camera's format arrives.
fn zoom_to_centre(crop: &gst::Element) {
    let Some(pad) = crop.static_pad("sink") else {
        return;
    };
    let crop = crop.downgrade();
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        if let (Some(crop), Some(gst::EventView::Caps(caps))) =
            (crop.upgrade(), info.event().map(|event| event.view()))
            && let Ok(video) = gst_video::VideoInfo::from_caps(caps.caps())
        {
            let (x, y) = zoom_margins(video.width(), video.height());
            crop.set_properties(&[("left", &x), ("right", &x), ("top", &y), ("bottom", &y)]);
        }
        gst::PadProbeReturn::Ok
    });
}

/// Builds and starts the pipeline. Blocks while the camera starts, so it
/// runs on a worker thread.
pub fn start(source: Source) -> Result<gst::Pipeline, String> {
    gst::init().map_err(|err| err.to_string())?;
    // pipewiresrc duplicates the descriptor, so `source` keeps ownership and
    // closes it when this returns.
    let element = match &source {
        Source::Portal(fd) => format!("pipewiresrc fd={} always-copy=true", fd.as_raw_fd()),
        Source::Override(description) => description.clone(),
    };
    let pipeline = gst::parse::launch(&description(&element))
        .map_err(|err| err.to_string())?
        .downcast::<gst::Pipeline>()
        .map_err(|_| "unexpected pipeline type".to_owned())?;
    if let Some(crop) = pipeline.by_name("zoom") {
        zoom_to_centre(&crop);
    }
    if pipeline.set_state(gst::State::Playing).is_ok()
        && pipeline.state(gst::ClockTime::from_seconds(10)).0.is_ok()
    {
        return Ok(pipeline);
    }
    let _ = pipeline.set_state(gst::State::Null);
    Err("the camera could not be started".to_owned())
}

/// Stops the pipeline on a separate thread, since stopping waits for the
/// camera and must not run on the pipeline's streaming threads.
pub fn stop(pipeline: gst::Pipeline) {
    std::thread::spawn(move || {
        let _ = pipeline.set_state(gst::State::Null);
    });
}

/// Calls `on_frame` with greyscale frames on GStreamer's streaming thread.
/// Frames that arrive while one is handled are dropped.
pub fn on_frames(
    pipeline: &gst::Pipeline,
    on_frame: impl Fn(&[u8], u32, u32) + Send + Sync + 'static,
) -> bool {
    let Some(sink) = pipeline
        .by_name("scan")
        .and_then(|element| element.downcast::<gst_app::AppSink>().ok())
    else {
        return false;
    };
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let info = sample
                    .caps()
                    .and_then(|caps| gst_video::VideoInfo::from_caps(caps).ok());
                if let (Some(buffer), Some(info)) = (sample.buffer(), info)
                    && let Ok(map) = buffer.map_readable()
                {
                    let (width, height) = (info.width(), info.height());
                    let stride = info.stride()[0].unsigned_abs();
                    let data = map.as_slice();
                    if stride == width {
                        on_frame(data, width, height);
                    } else {
                        let packed: Vec<u8> = data
                            .chunks(stride as usize)
                            .take(height as usize)
                            .flat_map(|row| &row[..(width as usize).min(row.len())])
                            .copied()
                            .collect();
                        on_frame(&packed, width, height);
                    }
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    true
}

pub fn paintable(pipeline: &gst::Pipeline) -> Option<gtk::gdk::Paintable> {
    pipeline
        .by_name("preview")
        .map(|sink| sink.property::<gtk::gdk::Paintable>("paintable"))
}

/// Restarts a paused pipeline on a separate thread, like `pause`.
pub fn play(pipeline: gst::Pipeline) {
    std::thread::spawn(move || {
        let _ = pipeline.set_state(gst::State::Playing);
    });
}

/// Freezes the preview on its last frame, on a separate thread for the
/// same reason as `stop`.
pub fn pause(pipeline: gst::Pipeline) {
    std::thread::spawn(move || {
        let _ = pipeline.set_state(gst::State::Paused);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_pipelines() {
        let pipeline = description("pipewiresrc fd=7");
        assert!(pipeline.starts_with("pipewiresrc fd=7 ! "));
        assert!(pipeline.contains("width=[320,1280],height=[240,1280],pixel-aspect-ratio=1/1;"));
        assert!(pipeline.contains("videocrop name=zoom ! tee"));
    }

    #[test]
    fn zooms_to_the_middle_half() {
        assert_eq!(zoom_margins(1280, 720), (320, 180));
        assert_eq!(zoom_margins(1278, 718), (318, 178));
    }
}
