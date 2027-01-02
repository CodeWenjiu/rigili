use std::{
    fs::File,
    io::{self, Write},
    os::fd::{AsRawFd, OwnedFd},
    sync::Arc,
    thread,
    time::Duration,
};

use cpui::ClipboardImage;
use tokio::sync::{Semaphore, oneshot};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, delegate_noop, event_created_child,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_registry::WlRegistry, wl_seat::WlSeat},
};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self as device, ExtDataControlDeviceV1 as Device},
    ext_data_control_manager_v1::ExtDataControlManagerV1 as Manager,
    ext_data_control_offer_v1::ExtDataControlOfferV1 as Offer,
    ext_data_control_source_v1::{self as source, ExtDataControlSourceV1 as Source},
};

const GIF: &str = "image/gif";
const PNG: &str = "image/png";

pub(super) async fn offer(gif: Arc<[u8]>, png: Arc<ClipboardImage>) -> bool {
    let (ready, result) = oneshot::channel();
    let owner = thread::Builder::new().name("rigili-clipboard".into());
    if owner.spawn(move || serve(ready, gif, png)).is_err() {
        return false;
    }
    matches!(
        tokio::time::timeout(Duration::from_secs(3), result).await,
        Ok(Ok(()))
    )
}

struct Selection {
    gif: Arc<[u8]>,
    png: Arc<ClipboardImage>,
    finished: bool,
}

fn serve(ready: oneshot::Sender<()>, gif: Arc<[u8]>, png: Arc<ClipboardImage>) -> Option<()> {
    let connection = Connection::connect_to_env().ok()?;
    let (globals, mut queue) = registry_queue_init::<Selection>(&connection).ok()?;
    let handle = queue.handle();
    let manager: Manager = globals.bind(&handle, 1..=1, ()).ok()?;
    let seat: WlSeat = globals.bind(&handle, 1..=1, ()).ok()?;
    globals.destroy();
    let device = manager.get_data_device(&seat, &handle, ());
    let mut selection = Selection {
        gif,
        png,
        finished: false,
    };
    queue.roundtrip(&mut selection).ok()?;
    if selection.finished || ready.is_closed() {
        return None;
    }
    let source = manager.create_data_source(&handle, ());
    source.offer(GIF.into());
    source.offer(PNG.into());
    device.set_selection(Some(&source));
    queue.flush().ok()?;
    ready.send(()).ok()?;
    while !selection.finished {
        queue.blocking_dispatch(&mut selection).ok()?;
    }
    Some(())
}

impl Dispatch<Source, ()> for Selection {
    fn event(
        selection: &mut Self,
        source: &Source,
        event: source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            source::Event::Send { mime_type, fd } => selection.send(&mime_type, fd),
            source::Event::Cancelled => {
                source.destroy();
                selection.finished = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<Device, ()> for Selection {
    fn event(
        selection: &mut Self,
        device: &Device,
        event: device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            device::Event::Selection { id: Some(offer) }
            | device::Event::PrimarySelection { id: Some(offer) } => offer.destroy(),
            device::Event::Finished => {
                device.destroy();
                selection.finished = true;
            }
            _ => {}
        }
    }

    event_created_child!(Selection, Device, [
        device::EVT_DATA_OFFER_OPCODE => (Offer, ()),
    ]);
}

impl Dispatch<WlRegistry, GlobalListContents> for Selection {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Selection: ignore Manager);
delegate_noop!(Selection: ignore WlSeat);
delegate_noop!(Selection: ignore Offer);

impl Selection {
    fn send(&self, mime: &str, fd: OwnedFd) {
        enum Payload {
            Gif(Arc<[u8]>),
            Png(Arc<ClipboardImage>),
        }
        static TRANSFERS: Semaphore = Semaphore::const_new(8);
        let Ok(permit) = TRANSFERS.try_acquire() else {
            return;
        };
        let payload = match mime {
            GIF => Payload::Gif(self.gif.clone()),
            PNG => Payload::Png(self.png.clone()),
            _ => return,
        };
        let _ = thread::Builder::new()
            .name("rigili-paste".into())
            .spawn(move || {
                let _permit = permit;
                let bytes = match &payload {
                    Payload::Gif(gif) => gif.as_ref(),
                    Payload::Png(png) => png.png(),
                };
                let _ = write_data(fd, bytes);
            });
    }
}

fn write_data(fd: OwnedFd, mut bytes: &[u8]) -> io::Result<()> {
    let mut file = File::from(fd);
    let mut poll = libc::pollfd {
        fd: file.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: file owns the descriptor and FIONBIO reads one initialized integer.
    if unsafe { libc::ioctl(poll.fd, libc::FIONBIO, &1_i32) } < 0 {
        return Err(io::Error::last_os_error());
    }
    while !bytes.is_empty() {
        match file.write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(count) => bytes = &bytes[count..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                // SAFETY: poll points to one valid descriptor for this call.
                match unsafe { libc::poll(&mut poll, 1, 5000) } {
                    0 => return Err(io::ErrorKind::TimedOut.into()),
                    -1 => {
                        let error = io::Error::last_os_error();
                        if error.kind() != io::ErrorKind::Interrupted {
                            return Err(error);
                        }
                    }
                    _ => {}
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn concurrent_requests_receive_only_the_selected_format() -> anyhow::Result<()> {
        let bitmap = cpui::Bitmap::from_rgba(1, 1, vec![1, 2, 3, 255])
            .ok_or_else(|| anyhow::anyhow!("invalid bitmap"))?;
        let png = Arc::new(
            ClipboardImage::from_bitmap(&bitmap)
                .ok_or_else(|| anyhow::anyhow!("encoding failed"))?,
        );
        let gif: Arc<[u8]> = (0..=255u8).cycle().take(512 * 1024).collect();
        let selection = Selection {
            gif: gif.clone(),
            png: png.clone(),
            finished: false,
        };
        let request = |mime| -> io::Result<_> {
            let (reader, writer) = io::pipe()?;
            selection.send(mime, writer.into());
            Ok(reader)
        };
        let large = request(GIF)?;
        let mut output = Vec::new();
        request("text/plain")?.read_to_end(&mut output)?;
        assert!(output.is_empty());
        request(PNG)?.read_to_end(&mut output)?;
        assert_eq!(output, png.png());
        let repeated = request(GIF)?;
        drop(selection);
        for mut reader in [large, repeated] {
            output.clear();
            reader.read_to_end(&mut output)?;
            assert_eq!(output.as_slice(), gif.as_ref());
        }
        Ok(())
    }

    #[test]
    fn cancelled_reader_ends_the_transfer() -> io::Result<()> {
        let (reader, writer) = io::pipe()?;
        drop(reader);
        assert!(matches!(
            write_data(writer.into(), b"data"),
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe
        ));
        Ok(())
    }
}
