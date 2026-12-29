use std::{
    fs::File,
    io::Write,
    os::fd::{AsFd, FromRawFd},
    ptr::NonNull,
    time::Duration,
};

use cpui::raw_window_handle::{
    HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop,
    globals::GlobalList,
    protocol::{
        wl_buffer::WlBuffer,
        wl_compositor::WlCompositor,
        wl_pointer::{self, WlPointer},
        wl_seat::{self, WlSeat},
        wl_shm::{Format, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1::{Shape, WpCursorShapeDeviceV1},
    wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
};
use x11_dl::xlib;

// CPUI 0.4.3 exposes cursor shapes but not visibility. Only override the player
// window's cursor while idle, leaving normal hover changes to CPUI.
pub(crate) struct Cursor {
    backend: Backend,
    idle_frame: Option<Duration>,
}

enum Backend {
    Wayland(EventQueue<Pointer>, Box<Pointer>),
    X11(Box<XCursor>),
}

impl Cursor {
    pub(crate) fn wayland(
        connection: &Connection,
        globals: &GlobalList,
        parent: &WlSurface,
        scale: f32,
    ) -> Option<Self> {
        let queue = connection.new_event_queue();
        let qh = queue.handle();
        let arrow = Arrow::new(globals, &qh, scale)?;
        let seat = globals.bind(&qh, 5..=5, ()).ok()?;
        let pointer = Pointer {
            parent: parent.id().protocol_id(),
            seat,
            arrow,
            device: None,
            serial: None,
            hidden: false,
        };
        Some(Self {
            backend: Backend::Wayland(queue, Box::new(pointer)),
            idle_frame: None,
        })
    }

    pub(crate) fn x11(ui: &cpui::Ui<'_>) -> Option<Self> {
        let RawDisplayHandle::Xlib(display) = ui.display_handle().ok()?.as_raw() else {
            return None;
        };
        let RawWindowHandle::Xlib(window) = ui.window_handle().ok()?.as_raw() else {
            return None;
        };
        let cursor = XCursor {
            x: xlib::Xlib::open().ok()?,
            display: display.display?.cast(),
            window: window.window,
            hidden: false,
        };
        Some(Self {
            backend: Backend::X11(Box::new(cursor)),
            idle_frame: None,
        })
    }

    pub(crate) fn update(&mut self, ui: &mut cpui::Ui<'_>, idle: bool) {
        if !idle {
            self.restore();
            return;
        }
        // CPUI applies hover cursor changes after layout. Let it clear a
        // caption's grab icon before setting the native cursor to hidden.
        ui.set_cursor(cpui::CursorIcon::Default);
        let frame = ui.elapsed();
        if *self.idle_frame.get_or_insert(frame) == frame {
            ui.request_repaint();
            return;
        }
        self.set_hidden(true);
    }

    pub(crate) fn restore(&mut self) {
        self.idle_frame = None;
        self.set_hidden(false);
    }

    fn set_hidden(&mut self, hidden: bool) {
        match &mut self.backend {
            Backend::Wayland(queue, pointer) => {
                if queue.dispatch_pending(pointer).is_ok()
                    && pointer.hidden != hidden
                    && pointer.set_hidden(hidden, &queue.handle())
                {
                    let _ = queue.flush();
                }
            }
            Backend::X11(cursor) => cursor.set_hidden(hidden),
        }
    }
}

impl Drop for Cursor {
    fn drop(&mut self) {
        self.restore();
        if let Backend::Wayland(queue, pointer) = &mut self.backend {
            pointer.release();
            pointer.seat.release();
            let _ = queue.flush();
        }
    }
}

struct Pointer {
    parent: u32,
    seat: WlSeat,
    arrow: Arrow,
    device: Option<WlPointer>,
    serial: Option<u32>,
    hidden: bool,
}

impl Pointer {
    fn set_hidden(&mut self, hidden: bool, qh: &QueueHandle<Self>) -> bool {
        let (Some(pointer), Some(serial)) = (&self.device, self.serial) else {
            return false;
        };
        if hidden {
            pointer.set_cursor(serial, None, 0, 0);
        } else {
            self.arrow.show(pointer, serial, qh);
        }
        self.hidden = hidden;
        true
    }

    fn release(&mut self) {
        if let Some(pointer) = self.device.take() {
            pointer.release();
        }
        self.serial = None;
        self.hidden = false;
    }
}

impl Dispatch<WlSeat, ()> for Pointer {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if !caps.contains(wl_seat::Capability::Pointer) {
                state.release();
            } else if state.device.is_none() {
                state.device = Some(seat.get_pointer(qh, ()));
            }
        }
    }
}

impl Dispatch<WlPointer, ()> for Pointer {
    fn event(
        state: &mut Self,
        pointer: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if state.device.as_ref() != Some(pointer) {
            return;
        }
        match event {
            wl_pointer::Event::Enter {
                surface, serial, ..
            } => {
                state.serial = (surface.id().protocol_id() == state.parent).then_some(serial);
                state.hidden = false;
            }
            wl_pointer::Event::Leave { .. } => {
                state.serial = None;
                state.hidden = false;
            }
            _ => {}
        }
    }
}

delegate_noop!(Pointer: WpCursorShapeManagerV1);
delegate_noop!(Pointer: WpCursorShapeDeviceV1);
delegate_noop!(Pointer: WlCompositor);
delegate_noop!(Pointer: ignore WlSurface);
delegate_noop!(Pointer: ignore WlShm);
delegate_noop!(Pointer: WlShmPool);
delegate_noop!(Pointer: ignore WlBuffer);

enum Arrow {
    Shape(WpCursorShapeManagerV1),
    Theme {
        surface: WlSurface,
        buffer: WlBuffer,
        hotspot: (i32, i32),
    },
}

impl Arrow {
    fn new(globals: &GlobalList, qh: &QueueHandle<Pointer>, scale: f32) -> Option<Self> {
        if let Ok(manager) = globals.bind(qh, 1..=1, ()) {
            return Some(Self::Shape(manager));
        }

        let theme = std::env::var("XCURSOR_THEME").unwrap_or_else(|_| "default".into());
        let theme = xcursor::CursorTheme::load(&theme);
        let path = theme
            .load_icon("default")
            .or_else(|| theme.load_icon("left_ptr"))?;
        let scale = scale.ceil().clamp(1., 4.) as u32;
        let size = std::env::var("XCURSOR_SIZE")
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(24)
            .saturating_mul(scale);
        let image = xcursor::parser::parse_xcursor_stream(&mut File::open(path).ok()?)
            .ok()?
            .into_iter()
            .min_by_key(|image| image.size.abs_diff(size))?;
        let len = i32::try_from(image.pixels_rgba.len()).ok()?;
        let (width, height) = (image.width as i32, image.height as i32);
        if width <= 0 || height <= 0 || width.checked_mul(height)?.checked_mul(4)? != len {
            return None;
        }
        // SAFETY: the name is NUL-terminated and a successful call returns a new owned fd.
        let mut file = unsafe {
            let fd = libc::memfd_create(c"rigili-cursor".as_ptr(), libc::MFD_CLOEXEC);
            if fd < 0 {
                return None;
            }
            File::from_raw_fd(fd)
        };
        file.write_all(&image.pixels_rgba).ok()?;
        let compositor: WlCompositor = globals.bind(qh, 3..=6, ()).ok()?;
        let shm: WlShm = globals.bind(qh, 1..=2, ()).ok()?;
        let pool = shm.create_pool(file.as_fd(), len, qh, ());
        let buffer = pool.create_buffer(0, width, height, width * 4, Format::Argb8888, qh, ());
        pool.destroy();
        if shm.version() >= 2 {
            shm.release();
        }
        let surface = compositor.create_surface(qh, ());
        let scale = if image.width.is_multiple_of(scale) && image.height.is_multiple_of(scale) {
            scale
        } else {
            1
        };
        surface.set_buffer_scale(scale as i32);
        let hotspot = ((image.xhot / scale) as i32, (image.yhot / scale) as i32);
        Some(Self::Theme {
            surface,
            buffer,
            hotspot,
        })
    }

    fn show(&self, pointer: &WlPointer, serial: u32, qh: &QueueHandle<Pointer>) {
        match self {
            Self::Shape(manager) => {
                let device = manager.get_pointer(pointer, qh, ());
                device.set_shape(serial, Shape::Default);
                device.destroy();
            }
            Self::Theme {
                surface,
                buffer,
                hotspot: (x, y),
            } => {
                pointer.set_cursor(serial, Some(surface), *x, *y);
                surface.attach(Some(buffer), 0, 0);
                surface.damage(0, 0, i32::MAX, i32::MAX);
                surface.commit();
            }
        }
    }
}

impl Drop for Arrow {
    fn drop(&mut self) {
        match self {
            Self::Shape(manager) => manager.destroy(),
            Self::Theme {
                surface, buffer, ..
            } => {
                surface.destroy();
                buffer.destroy();
            }
        }
    }
}

struct XCursor {
    x: xlib::Xlib,
    display: NonNull<xlib::Display>,
    window: xlib::Window,
    hidden: bool,
}

impl XCursor {
    fn set_hidden(&mut self, hidden: bool) {
        if self.hidden == hidden {
            return;
        }
        let display = self.display.as_ptr();
        // SAFETY: Video detaches on the UI thread before CPUI destroys the
        // window. A 1x1 bitmap needs one byte, used here as an empty mask.
        unsafe {
            if hidden {
                let mask = (self.x.XCreateBitmapFromData)(display, self.window, &0, 1, 1);
                if mask == 0 {
                    return;
                }
                let mut black: xlib::XColor = std::mem::zeroed();
                let mut white = black;
                let cursor =
                    (self.x.XCreatePixmapCursor)(display, mask, mask, &mut black, &mut white, 0, 0);
                (self.x.XFreePixmap)(display, mask);
                if cursor == 0 {
                    return;
                }
                (self.x.XDefineCursor)(display, self.window, cursor);
                (self.x.XFreeCursor)(display, cursor);
            } else {
                (self.x.XUndefineCursor)(display, self.window);
            }
            (self.x.XFlush)(display);
        }
        self.hidden = hidden;
    }
}
